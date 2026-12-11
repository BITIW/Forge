mod adapters;
pub mod dev_cache;
mod native;

use crate::apt::{Apt, BuildScope, Change, Deb, Key, Source};
use crate::resolver::Node;
use anyhow::{Context, Result, bail, ensure};
use native::{Mechanism, Native};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Command,
};
use tempfile::TempDir;

pub struct Built {
    pub debs: Vec<Deb>,
    pub native_applied: Option<bool>,
    pub cached: bool,
    // Keep the DEBs alive until the scheduler finishes the local APT transaction.
    _workspace: TempDir,
}

pub struct NativeTracer {
    program: PathBuf,
    _workspace: Option<TempDir>,
}

impl NativeTracer {
    pub fn prepare(apt: &Apt) -> Result<Self> {
        apt.runner
            .progress
            .phase("Forge", "Prepare native tracing", || {
                let program = PathBuf::from("strace");
                match Self::check(apt, &program) {
                    Ok(()) => Ok(Self {
                        program,
                        _workspace: None,
                    }),
                    Err(error)
                        if error
                            .downcast_ref::<std::io::Error>()
                            .is_some_and(|cause| cause.kind() == std::io::ErrorKind::NotFound) =>
                    {
                        Self::from_apt(apt)
                            .context("Forge could not prepare its temporary strace tool")
                    }
                    Err(error) => Err(error)
                        .context("native compilation requires permission to trace child processes"),
                }
            })
    }

    fn from_apt(apt: &Apt) -> Result<Self> {
        let key = Key::parse("strace", &apt.arch)?;
        let candidate = apt.candidate(&key)?;
        ensure!(
            candidate.architecture == apt.arch,
            "unexpected strace package architecture"
        );
        let workspace = tempfile::Builder::new()
            .prefix("forge-strace-")
            .tempdir_in("/tmp")?;
        let deb = apt.download_deb(
            &Change {
                package: key,
                version: candidate.version,
            },
            workspace.path(),
            "Download Forge tracing tool DEB",
        )?;
        let unpacked = workspace.path().join("files");
        apt.runner
            .progress
            .phase("strace", "Extract tracing tool without installing", || {
                apt.runner.run_live(
                    "strace",
                    Command::new("dpkg-deb")
                        .arg("--extract")
                        .arg(deb.path)
                        .arg(&unpacked),
                    false,
                )
            })?;
        let program = unpacked.join("usr/bin/strace");
        let metadata = program.symlink_metadata()?;
        ensure!(
            metadata.is_file()
                && metadata.permissions().mode() & 0o111 != 0
                && program
                    .canonicalize()?
                    .starts_with(workspace.path().canonicalize()?),
            "downloaded package does not contain a usable strace executable"
        );
        Self::check(apt, &program).context("temporary strace could not trace a child process")?;
        Ok(Self {
            program,
            _workspace: Some(workspace),
        })
    }

    fn check(apt: &Apt, path: &Path) -> Result<()> {
        // Verify both executable availability and permission to trace a child.
        apt.runner.run_live(
            "strace",
            Command::new(path).args([
                "-qq",
                "-e",
                "trace=none",
                "-o",
                "/dev/null",
                "--",
                "/usr/bin/true",
            ]),
            false,
        )
    }
}

pub fn build(
    apt: &Apt,
    source: &Source,
    node: &Node,
    tracer: Option<&NativeTracer>,
    jobs: usize,
) -> Result<Built> {
    let Some(tracer) = tracer else {
        return attempt(apt, source, node, None, jobs)?.map_err(anyhow::Error::msg);
    };
    let source_workspace = tempfile::Builder::new()
        .prefix("forge-source-")
        .tempdir_in("/tmp")?;
    let pristine = apt
        .runner
        .progress
        .phase(source, "Download and unpack source", || {
            apt.fetch(source, source_workspace.path())
        })?;
    let mut failures = Vec::new();
    for (name, mechanism) in [
        ("Debian flags and build environment", Mechanism::Debian),
        ("debian/rules", Mechanism::Rules),
        ("Makefile", Mechanism::Makefile),
    ] {
        match attempt(
            apt,
            source,
            node,
            Some((mechanism, tracer, &pristine)),
            jobs,
        )? {
            Ok(built) => return Ok(built),
            Err(reason) => {
                apt.runner.progress.log(
                    source,
                    format_args!("Native attempt ({name}) failed: {reason}"),
                );
                failures.push(format!("{name}: {reason}"));
            }
        }
    }
    bail!("native policy not satisfied: {}", failures.join("; "))
}

// The inner result permits a clean retry of a native policy failure. Fetching and
// artifact identity errors are independent of policy and end the build immediately.
fn attempt(
    apt: &Apt,
    source: &Source,
    node: &Node,
    tracing: Option<(Mechanism, &NativeTracer, &Path)>,
    jobs: usize,
) -> Result<Result<Built, String>> {
    let progress = apt.runner.progress;
    let workspace = progress.phase(source, "Create build workspace", || {
        Ok(tempfile::Builder::new()
            .prefix("forge-build-")
            .tempdir_in("/tmp")?)
    })?;
    let tree = if let Some((_, _, pristine)) = tracing {
        progress.phase(source, "Prepare clean source copy", || {
            let name = pristine
                .file_name()
                .context("missing source directory name")?;
            let tree = workspace.path().join(name);
            apt.runner.run_live(
                source,
                Command::new("cp")
                    .args(["-a", "--"])
                    .arg(pristine)
                    .arg(&tree),
                false,
            )?;
            Ok(tree)
        })?
    } else {
        progress.phase(source, "Download and unpack source", || {
            apt.fetch(source, workspace.path())
        })?
    };
    let systems = adapters::detect(&tree);
    let autotools = systems.contains(&adapters::Adapter::Autotools);
    if progress.enabled() {
        if systems.is_empty() {
            progress.log(source, format_args!("Build system: custom Debian rules"));
        } else {
            progress.log(source, format_args!("Detected build systems: {systems:?}"));
        }
    }
    let mut flags = BTreeMap::new();
    let traces = workspace.path().join("forge-trace");
    let native = if let Some((mechanism, _, _)) = tracing {
        let native = match progress.phase(source, "Prepare native compiler settings", || {
            Native::prepare(&apt.runner, &tree, mechanism)
        }) {
            Ok(native) => native,
            Err(error) => return Ok(Err(format!("{error:#}"))),
        };
        flags.extend(native.env.clone());
        fs::create_dir(&traces)?;
        Some(native)
    } else {
        None
    };
    if progress.enabled() {
        let cflags = if let Some(flags) = flags.get("CFLAGS") {
            Some(flags.clone())
        } else {
            apt.runner
                .output(
                    Command::new("dpkg-buildflags")
                        .current_dir(&tree)
                        .args(["--get", "CFLAGS"]),
                    false,
                )
                .ok()
        };
        let optimization = cflags
            .as_deref()
            .and_then(|flags| {
                flags
                    .split_ascii_whitespace()
                    .rfind(|flag| flag.starts_with("-O"))
            })
            .unwrap_or("unspecified");
        progress.log(
            source,
            format_args!(
                "Debian C optimization setting: {optimization} (package rules may override)"
            ),
        );
        if native.is_some() {
            for key in ["CFLAGS", "CXXFLAGS", "LDFLAGS", "RUSTFLAGS", "GOAMD64"] {
                if let Some(value) = flags.get(key) {
                    progress.log(
                        source,
                        format_args!("Native build input {key}={}", value.trim()),
                    );
                }
            }
        }
    }
    for adapter in systems {
        adapter.configure(&mut flags, jobs);
    }
    if adapters::uses_debian_cargo(&tree) {
        for (variable, tool) in [("RUSTC", "/usr/bin/rustc"), ("RUSTDOC", "/usr/bin/rustdoc")] {
            if std::env::var_os(variable).is_none() && Path::new(tool).is_file() {
                apt.runner.output(Command::new(tool).arg("-V"), false)
                    .with_context(|| format!("Debian Cargo requires a working {tool}. Check the system toolchain or set {variable} explicitly"))?;
                flags.insert(variable.to_owned(), tool.to_owned());
                progress.log(source, format_args!("Use Debian Cargo with {tool}"));
            }
        }
        if native.is_some() {
            configure_native_debian_cargo(apt, source, &tree, workspace.path(), &mut flags)?;
        }
    }
    let options = std::env::var("DEB_BUILD_OPTIONS").unwrap_or_default();
    let parallel = format!("parallel={jobs}");
    let options = options
        .split_ascii_whitespace()
        .filter(|option| !option.starts_with("parallel="))
        .chain(std::iter::once(parallel.as_str()))
        .collect::<Vec<_>>()
        .join(" ");
    for (index, (mode, revision)) in build_variants(node, source)?.into_iter().enumerate() {
        if let Some(revision) = revision {
            add_binary_revision(apt, &tree, source, revision)?;
        }
        let mut command = if let Some((_, tracer, _)) = tracing {
            let mut trace = Command::new(&tracer.program);
            trace
                .args(["-ff", "-v", "-s", "131072", "-e", "trace=%process", "-o"])
                .arg(traces.join(format!("exec.{index}")))
                .args(["--", "dpkg-buildpackage"]);
            trace
        } else {
            Command::new("dpkg-buildpackage")
        };
        command
            .current_dir(&tree)
            .envs(&flags)
            .env("DEB_BUILD_OPTIONS", &options)
            .args([mode, "-us", "-uc", &format!("-j{jobs}")]);
        let activity = format!("Compile and package ({mode}, {jobs} build jobs)");
        if let Err(error) = progress.phase(source, &activity, || {
            apt.runner.run_live(source, &mut command, false)
        }) {
            apt.runner.check()?;
            return Err(error).context("Debian compilation or packaging failed");
        }
    }
    let debs = progress.phase(source, "Verify generated DEBs", || {
        verify_artifacts(apt, source, node, workspace.path())
    })?;
    let native_applied = if let Some(native) = native {
        match progress.phase(source, "Audit native compiler invocations", || {
            native.audit(&apt.runner, &traces, &debs, autotools)
        }) {
            Ok(applied) => Some(applied),
            Err(error) => return Ok(Err(format!("{error:#}"))),
        }
    } else {
        None
    };
    Ok(Ok(Built {
        debs,
        native_applied,
        cached: false,
        _workspace: workspace,
    }))
}

fn configure_native_debian_cargo(
    apt: &Apt,
    source: &Source,
    tree: &Path,
    workspace: &Path,
    flags: &mut BTreeMap<String, String>,
) -> Result<()> {
    let compiler = flags
        .get("RUSTC")
        .cloned()
        .or_else(|| std::env::var("RUSTC").ok())
        .or_else(|| std::env::var("CARGO_BUILD_RUSTC").ok())
        .unwrap_or_else(|| "rustc".to_owned());
    let version = apt
        .runner
        .output(Command::new(compiler).current_dir(tree).arg("-vV"), false)
        .context("identify the host target of the Debian Rust compiler")?;
    let target = version
        .lines()
        .find_map(|line| line.strip_prefix("host: "))
        .filter(|target| !target.is_empty())
        .context("rustc did not report its host target")?;
    let wrapper = workspace.join("forge-rustc");
    fs::write(&wrapper, include_str!("rustc-wrapper.sh"))?;
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700))?;
    let inner = std::env::var("RUSTC_WRAPPER")
        .or_else(|_| std::env::var("CARGO_BUILD_RUSTC_WRAPPER"))
        .unwrap_or_default();
    flags.insert("FORGE_RUSTC_INNER_WRAPPER".to_owned(), inner);
    flags.insert("FORGE_RUSTC_HOST".to_owned(), target.to_owned());
    flags.insert(
        "RUSTC_WRAPPER".to_owned(),
        wrapper.to_str().context("non-UTF-8 build path")?.to_owned(),
    );
    apt.runner.progress.log(
        source,
        format_args!("Apply native CPU flags to Debian Cargo compiler invocations for {target}"),
    );
    Ok(())
}

fn verify_artifacts(apt: &Apt, source: &Source, node: &Node, directory: &Path) -> Result<Vec<Deb>> {
    let mut debs = Vec::new();
    for entry in fs::read_dir(directory)? {
        let path = entry?.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("deb") {
            continue;
        }
        let deb = apt.read_deb(path).context("verify build artifact")?;
        if let Some(requested) = node.binaries.get(&deb.binary.key) {
            ensure!(
                deb.binary.source == *source
                    && deb.binary.version == requested.version
                    && deb.binary.architecture == requested.architecture,
                "build produced {}, expected {} from {source}",
                deb.binary.spec(),
                requested.spec()
            );
            ensure!(
                debs.iter()
                    .all(|other: &Deb| other.binary.key != deb.binary.key),
                "duplicate artifacts for {}",
                deb.binary.key
            );
            debs.push(deb);
        }
    }
    for key in node.binaries.keys() {
        ensure!(
            debs.iter().any(|deb| &deb.binary.key == key),
            "no local DEB produced for {key}"
        );
    }
    ensure!(
        !debs.is_empty(),
        "Debian build returned no requested DEB artifacts"
    );
    Ok(debs)
}

fn build_variants<'a>(
    node: &'a Node,
    source: &Source,
) -> Result<Vec<(&'static str, Option<&'a str>)>> {
    let mut base = false;
    let mut base_arch = false;
    let mut revisions = BTreeSet::new();
    for binary in node.binaries.values() {
        if binary.version == source.version {
            base = true;
            base_arch |= binary.architecture != "all";
        } else {
            let revision = binary
                .version
                .strip_prefix(&source.version)
                .and_then(|v| v.strip_prefix("+b"));
            ensure!(
                binary.architecture != "all"
                    && revision
                        .is_some_and(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit())),
                "unsupported binary revision {} for source {source}",
                binary.spec()
            );
            revisions.insert(binary.version.as_str());
        }
    }
    ensure!(
        revisions.len() <= 1 && (!base_arch || revisions.is_empty()),
        "incompatible architecture-specific revisions requested for {source}"
    );
    let mut variants = Vec::new();
    if base {
        let mode = match (node.build_scope(), revisions.is_empty()) {
            (BuildScope::Architecture, _) => "-B",
            (BuildScope::Both, true) => "-b",
            _ => "-A",
        };
        variants.push((mode, None));
    }
    if let Some(version) = revisions.into_iter().next() {
        variants.push(("-B", Some(version)));
    }
    Ok(variants)
}

fn add_binary_revision(apt: &Apt, tree: &Path, source: &Source, version: &str) -> Result<()> {
    let changelog = tree.join("debian/changelog");
    ensure_local_file(tree, &changelog)?;
    let read_field = |field: &str| -> Result<String> {
        let value = apt.runner.output(
            Command::new("dpkg-parsechangelog")
                .current_dir(tree)
                .args(["--show-field", field]),
            false,
        )?;
        Ok(value.trim().to_owned())
    };
    ensure!(
        read_field("Version")? == source.version && read_field("Source")? == source.name,
        "Debian changelog does not match {source}"
    );
    let date = read_field("Date")?;
    let distro = read_field("Distribution")?;
    ensure!(
        !date.is_empty() && !distro.is_empty() && !date.contains('\n') && !distro.contains('\n'),
        "invalid Debian changelog date or distribution"
    );
    let original = fs::read_to_string(&changelog)?;
    fs::write(
        changelog,
        format!(
            "{} ({version}) {distro}; urgency=medium, binary-only=yes\n\n  * Forge build of the requested Debian binary revision.\n\n -- Forge Local Build <forge@localhost>  {date}\n\n{original}",
            source.name
        ),
    )?;
    Ok(())
}

fn ensure_local_file(tree: &Path, file: &Path) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    ensure!(
        file.symlink_metadata()?.file_type().is_file()
            && file.canonicalize()?.starts_with(tree.canonicalize()?),
        "refusing to alter non-local build configuration {}",
        file.display()
    );
    ensure!(
        file.metadata()?.nlink() == 1,
        "refusing to alter a hard-linked build configuration"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn rustc_wrapper_passes_native_flags_only_to_host_compilations() -> anyhow::Result<()> {
        use std::{fs, os::unix::fs::PermissionsExt, process::Command};
        let root = tempfile::tempdir()?;
        let wrapper = root.path().join("wrapper.sh");
        let compiler = root.path().join("compiler");
        let inner = root.path().join("inner-wrapper");
        fs::write(&wrapper, include_str!("rustc-wrapper.sh"))?;
        fs::write(&compiler, "#!/bin/sh\nprintf '%s\\n' \"$@\"\n")?;
        fs::write(&inner, "#!/bin/sh\necho existing-wrapper\nexec \"$@\"\n")?;
        for path in [&compiler, &inner] {
            fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
        }
        let run = |arguments: &[&str]| -> anyhow::Result<String> {
            let output = Command::new("/bin/sh")
                .arg(&wrapper)
                .arg(&compiler)
                .args(arguments)
                .env("FORGE_RUSTC_HOST", "x86_64-unknown-linux-gnu")
                .env("FORGE_RUSTC_INNER_WRAPPER", &inner)
                .output()?;
            assert!(output.status.success());
            Ok(String::from_utf8(output.stdout)?)
        };
        let host = run(&["--crate-name", "helper", "-C", "target-cpu=generic"])?;
        assert_eq!(
            host,
            "existing-wrapper\n--crate-name\nhelper\n-C\ntarget-cpu=generic\n-C\ntarget-cpu=native\n"
        );
        let target = run(&["--crate-name=rg", "--target", "x86_64-unknown-linux-gnu"])?;
        assert!(target.ends_with("-C\ntarget-cpu=native\n"));
        assert!(
            !run(&["--crate-name=foreign", "--target=wasm32-unknown-unknown"])?
                .contains("target-cpu=native")
        );
        assert!(!run(&["--crate-name=query", "--print=cfg"])?.contains("target-cpu=native"));
        Ok(())
    }

    #[test]
    fn unwinding_cleans_temporary_workspaces() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().to_owned();
        let _ = std::panic::catch_unwind(move || {
            let _workspace = root;
            panic!("test build failure");
        });
        assert!(!path.exists());
    }
}
