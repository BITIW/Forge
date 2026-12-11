mod records;

use crate::process::Runner;
use anyhow::{Context, Result, bail, ensure};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    process::Command,
};

#[cfg(test)]
pub use records::source_spec;
pub use records::{Binary, Key, Source, valid_name};
use records::{parse_deb822, parse_simulation};

#[derive(Clone)]
pub struct Apt {
    pub runner: Runner,
    pub arch: String,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Change {
    pub package: Key,
    pub version: String,
}

#[derive(Clone, Copy)]
pub enum BuildScope {
    Architecture,
    Independent,
    Both,
}

#[derive(Debug, Clone)]
pub struct Deb {
    pub path: PathBuf,
    pub binary: Binary,
}

const STATUS_FORMAT: &str = "Package: ${Package}\\nArchitecture: ${Architecture}\\nVersion: ${Version}\\nSource: ${source:Package} (${source:Version})\\nStatus: ${Status}\\nSection: ${Section}\\nPriority: ${Priority}\\nEssential: ${Essential}\\nProtected: ${Protected}\\nDepends: ${Depends}\\nPre-Depends: ${Pre-Depends}\\nProvides: ${Provides}\\n\\n";

impl Apt {
    pub fn new(runner: Runner) -> Result<Self> {
        let arch = runner.output(Command::new("dpkg").arg("--print-architecture"), false)?;
        let arch = arch.trim().to_owned();
        ensure!(
            valid_name(&arch),
            "dpkg returned an invalid host architecture"
        );
        Ok(Self { runner, arch })
    }

    pub fn verify_sources(&self) -> Result<()> {
        let indices = self.runner.output(
            apt_get().args(["indextargets", "--format", "$(IDENTIFIER) $(FILENAME)"]),
            false,
        )?;
        ensure!(
            indices.lines().any(|line| line
                .strip_prefix("Sources ")
                .is_some_and(|path| Path::new(path).is_file())),
            "no APT source indexes available. Enable deb-src (or Types: deb deb-src), then run sudo apt-get update"
        );
        Ok(())
    }

    pub fn installed(&self) -> Result<BTreeMap<Key, Binary>> {
        let status = self.runner.output(
            Command::new("dpkg-query").args(["-W", "-f", STATUS_FORMAT]),
            false,
        )?;
        parse_deb822(&status)
            .into_iter()
            .filter(|record| {
                record
                    .get("Status")
                    .and_then(|value| value.split_ascii_whitespace().nth(2))
                    == Some("installed")
            })
            .map(|record| Binary::parse(&record, &self.arch).map(|pkg| (pkg.key.clone(), pkg)))
            .collect()
    }

    pub fn candidate(&self, key: &Key) -> Result<Binary> {
        let policy = self.runner.output(
            Command::new("apt-cache").args(["policy", &key.to_string()]),
            false,
        )?;
        let version = policy
            .lines()
            .find_map(|line| line.trim().strip_prefix("Candidate: "))
            .filter(|version| *version != "(none)")
            .with_context(|| format!("no APT candidate for {key}"))?;
        self.binary(key, version)
    }

    pub fn binary(&self, key: &Key, version: &str) -> Result<Binary> {
        let spec = format!("{key}={version}");
        let binary = self
            .runner
            .progress
            .phase(&spec, "Read package metadata", || {
                let output = self
                    .runner
                    .output(Command::new("apt-cache").args(["show", &spec]), false)?;
                for record in parse_deb822(&output) {
                    let binary = Binary::parse(&record, &self.arch)?;
                    if &binary.key == key && binary.version == version {
                        return Ok(binary);
                    }
                }
                bail!("no binary metadata for {spec}");
            })?;
        self.runner.progress.log(
            &spec,
            format_args!("Found package, source {}", binary.source),
        );
        Ok(binary)
    }

    pub fn source_exists(&self, source: &Source) -> Result<()> {
        self.source_record(source).map(|_| ())
    }

    fn source_record(&self, source: &Source) -> Result<records::Record> {
        let output = self.runner.output(
            Command::new("apt-cache").args(["--only-source", "showsrc", &source.name]),
            false,
        )?;
        parse_deb822(&output)
            .into_iter()
            .find(|record| {
                record.get("Package") == Some(&source.name)
                    && record.get("Version") == Some(&source.version)
            })
            .with_context(|| format!("source unavailable: {source}"))
    }

    pub fn dev_build_plan(&self, source: &Source, scope: BuildScope) -> Result<Vec<Change>> {
        let record = self.source_record(source)?;
        let fields = match scope {
            BuildScope::Architecture => &["Build-Depends", "Build-Depends-Arch"][..],
            BuildScope::Independent => &["Build-Depends", "Build-Depends-Indep"],
            BuildScope::Both => &["Build-Depends", "Build-Depends-Arch", "Build-Depends-Indep"],
        };
        let names: BTreeSet<_> = fields
            .iter()
            .filter_map(|field| record.get(*field))
            .flat_map(|value| value.split([',', '|']))
            .filter_map(|part| {
                part.trim_start()
                    .split(|c: char| c.is_ascii_whitespace() || ":([<".contains(c))
                    .next()
            })
            .filter(|name| name.ends_with("-dev"))
            .collect();
        if names.is_empty() {
            return Ok(Vec::new());
        }
        Ok(self
            .build_plan(source, scope)?
            .into_iter()
            .filter(|change| names.contains(change.package.name.as_str()))
            .collect())
    }

    pub fn runtime_plan(&self, bin: &Binary) -> Result<Vec<Change>> {
        let spec = bin.spec();
        self.runner
            .progress
            .phase(&spec, "Resolve runtime dependencies", || {
                self.simulate(["--no-remove", "install", &spec])
            })
    }

    pub fn virtual_plan(&self, key: &Key) -> Result<Vec<Change>> {
        self.simulate(["--no-remove", "install", &key.to_string()])
    }

    pub fn build_plan(&self, source: &Source, scope: BuildScope) -> Result<Vec<Change>> {
        let flags = match scope {
            BuildScope::Architecture => &["--arch-only"][..],
            BuildScope::Independent => &["--indep-only"],
            BuildScope::Both => &[],
        };
        self.runner
            .progress
            .phase(source, "Resolve build dependencies", || {
                self.simulate(flags.iter().copied().chain([
                    "--no-remove",
                    "--only-source",
                    "build-dep",
                    &source.to_string(),
                ]))
            })
    }

    pub fn upgrade_plan(&self) -> Result<Vec<Change>> {
        self.simulate(["--no-remove", "--with-new-pkgs", "upgrade"])
    }

    fn simulate<'a>(&self, arguments: impl IntoIterator<Item = &'a str>) -> Result<Vec<Change>> {
        let output = self
            .runner
            .output(apt_get().arg("-s").args(arguments), false)?;
        parse_simulation(&output, &self.arch)
    }

    pub fn fetch(&self, source: &Source, directory: &Path) -> Result<PathBuf> {
        self.runner
            .run_live(
                source,
                apt_get()
                    .args(["--only-source", "source", &source.to_string()])
                    .current_dir(directory),
                false,
            )
            .with_context(|| format!("could not fetch {source}"))?;
        let mut trees = Vec::new();
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() && entry.path().join("debian/control").is_file() {
                trees.push(entry.path());
            }
        }
        ensure!(
            trees.len() == 1,
            "expected one Debian source tree for {source}, found {}",
            trees.len()
        );
        Ok(trees.remove(0))
    }

    pub fn read_deb(&self, path: PathBuf) -> Result<Deb> {
        ensure!(
            path.symlink_metadata()?.file_type().is_file(),
            "invalid DEB artifact: {}",
            path.display()
        );
        let output = self
            .runner
            .output(Command::new("dpkg-deb").arg("--field").arg(&path), false)?;
        let records = parse_deb822(&output);
        ensure!(
            records.len() == 1,
            "invalid DEB metadata in {}",
            path.display()
        );
        Ok(Deb {
            path,
            binary: Binary::parse(&records[0], &self.arch)?,
        })
    }

    pub fn authorize(&self) -> Result<()> {
        self.runner
            .progress
            .phase("APT", "Authorize package transactions", || {
                self.runner.check()?;
                let status = Command::new("sudo")
                    .arg("-v")
                    .status()
                    .context("start sudo -v")?;
                ensure!(status.success(), "sudo authorization failed: {status}");
                self.runner.check()
            })
    }

    pub fn install_build_dependencies(&self, changes: &[Change]) -> Result<()> {
        if changes.is_empty() {
            return Ok(());
        }
        let specs: Vec<String> = changes
            .iter()
            .map(|change| format!("{}={}", change.package, change.version))
            .collect();
        let plan = self.simulate(
            ["--no-remove", "install"]
                .into_iter()
                .chain(specs.iter().map(String::as_str)),
        )?;
        require_allowed(&plan, changes, "build dependencies")?;
        if plan.is_empty() {
            return Ok(());
        }
        let workspace = tempfile::Builder::new()
            .prefix("forge-build-deps-")
            .tempdir_in("/tmp")?;
        let mut debs = Vec::new();
        for (index, change) in plan.iter().enumerate() {
            let directory = workspace.path().join(index.to_string());
            fs::create_dir(&directory)?;
            debs.push(self.download_deb(change, &directory, "Download build dependency DEB")?);
        }
        self.install_local(&debs, &[])?;
        Ok(())
    }

    pub fn download_deb(&self, change: &Change, directory: &Path, activity: &str) -> Result<Deb> {
        let spec = format!("{}={}", change.package, change.version);
        self.runner.progress.phase(&spec, activity, || {
            self.runner.run_live(
                &spec,
                apt_get().args(["download", &spec]).current_dir(directory),
                false,
            )?;
            let files = fs::read_dir(directory)?.collect::<std::io::Result<Vec<_>>>()?;
            ensure!(
                files.len() == 1,
                "expected one authenticated DEB for {spec}"
            );
            let deb = self.read_deb(files[0].path())?;
            ensure!(
                deb.binary.key == change.package && deb.binary.version == change.version,
                "downloaded DEB does not match {spec}"
            );
            Ok(deb)
        })
    }

    pub fn install_local(&self, debs: &[Deb], manual: &[Key]) -> Result<()> {
        ensure!(!debs.is_empty(), "no local DEBs to install");
        let archives = tempfile::Builder::new()
            .prefix("forge-archives-")
            .tempdir_in("/tmp")?;
        let args = local_install_arguments(archives.path())?;
        let paths: Vec<&str> = debs
            .iter()
            .map(|deb| deb.path.to_str().context("non-UTF-8 DEB path"))
            .collect::<Result<_>>()?;
        let allow: Vec<_> = debs
            .iter()
            .map(|deb| Change {
                package: deb.binary.key.clone(),
                version: deb.binary.version.clone(),
            })
            .collect();
        let plan = self.simulate(args.iter().map(String::as_str).chain(paths.iter().copied()))?;
        require_allowed(&plan, &allow, "local installation")?;
        ensure!(
            allow.iter().all(|change| plan.contains(change)),
            "APT did not select every local DEB for installation"
        );
        // Explicit new DEBs become manual by default. Preserve auto status and mark only install roots manual.
        let existing = self.installed()?;
        let auto = self.auto_packages()?;
        let mark_auto: Vec<_> = allow
            .iter()
            .filter(|change| {
                !manual.contains(&change.package)
                    && (!existing.contains_key(&change.package) || auto.contains(&change.package))
            })
            .map(|change| change.package.to_string())
            .collect();
        let packages = allow
            .iter()
            .map(|change| format!("{}={}", change.package, change.version))
            .collect::<Vec<_>>()
            .join(", ");
        let installation = self
            .runner
            .progress
            .phase(&packages, "Install local DEBs", || {
                self.mutate(
                    &packages,
                    args.iter().map(String::as_str).chain(paths.iter().copied()),
                )
            });
        let cleanup = remove_apt_partial(archives.path());
        installation?;
        if !mark_auto.is_empty() {
            self.runner
                .output(privileged("apt-mark").arg("auto").args(mark_auto), true)
                .context("local DEBs installed, but apt-mark auto failed")?;
        }
        cleanup
            .context("local DEBs installed, but the APT archive directory could not be cleaned")?;
        Ok(())
    }

    fn auto_packages(&self) -> Result<BTreeSet<Key>> {
        let output = self
            .runner
            .output(Command::new("apt-mark").arg("showauto"), false)?;
        output
            .lines()
            .map(|line| Key::parse(line, &self.arch))
            .collect()
    }

    pub fn remove(&self, key: &Key) -> Result<()> {
        let args = ["remove", &key.to_string()];
        let mut simulation = apt_get();
        let output = self.runner.output(simulation.arg("-s").args(args), false)?;
        let removals = records::removals(&output, &self.arch)?;
        ensure!(
            removals.contains(key),
            "APT did not select {key} for removal"
        );
        ensure!(
            removals.iter().all(|package| package == key),
            "APT would also remove: {}",
            removals
                .iter()
                .filter(|package| *package != key)
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        );
        ensure!(
            !output.lines().any(|line| line.starts_with("Inst ")),
            "APT would install additional packages during removal"
        );
        // DPKG checks reverse dependencies under its lock and receives only the requested package.
        self.runner.run_live(
            key,
            privileged("dpkg").args([
                "--refuse-depends",
                "--refuse-remove-essential",
                "--refuse-remove-protected",
                "--refuse-hold",
                "--remove",
                &key.to_string(),
            ]),
            true,
        )?;
        Ok(())
    }

    fn mutate<'a>(&self, subject: &str, args: impl IntoIterator<Item = &'a str>) -> Result<()> {
        self.runner.run_live(
            subject,
            privileged("apt-get")
                .args(COMMON)
                .args([
                    "-y",
                    "-o",
                    "DPkg::Lock::Timeout=60",
                    "-o",
                    "Dpkg::Options::=--force-confold",
                    "-o",
                    "APT::Get::allow-downgrades=false",
                    "-o",
                    "APT::Get::allow-remove-essential=false",
                    "-o",
                    "APT::Get::allow-change-held-packages=false",
                ])
                .args(args),
            true,
        )?;
        Ok(())
    }
}

fn remove_apt_partial(archives: &Path) -> std::io::Result<()> {
    // APT creates this empty directory with mode 0700 owned by _apt. Its
    // parent is ours, so rmdir works without first trying to list its contents.
    match fs::remove_dir(archives.join("partial")) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn local_install_arguments(archives: &Path) -> Result<Vec<String>> {
    let source_parts = archives.join("sources.list.d");
    let source_list = archives.join("sources.list");
    fs::create_dir(&source_parts)?;
    fs::File::create(&source_list)?;
    // APT's acquisition step resolves local DEBs to absolute filenames for DPKG.
    // The empty sources and private cache restrict that step to the supplied DEBs.
    Ok(vec![
        "--no-remove".into(),
        "--reinstall".into(),
        "-o".into(),
        "APT::Get::Download=true".into(),
        "-o".into(),
        "APT::Default-Release=".into(),
        "-o".into(),
        format!("Dir::Cache::archives={}", archives.display()),
        "-o".into(),
        format!("Dir::Etc::sourcelist={}", source_list.display()),
        "-o".into(),
        format!("Dir::Etc::sourceparts={}", source_parts.display()),
        "-o".into(),
        "Dir::Cache::pkgcache=".into(),
        "-o".into(),
        "Dir::Cache::srcpkgcache=".into(),
        "install".into(),
    ])
}

const COMMON: &[&str] = &[
    "--no-install-recommends",
    "-o",
    "APT::Get::AllowUnauthenticated=false",
    "-o",
    "APT::Get::AutomaticRemove=false",
    "-o",
    "APT::Get::HideAutoRemove=true",
    "-o",
    "APT::Get::Purge=false",
];

fn apt_get() -> Command {
    let mut command = Command::new("apt-get");
    command.args(COMMON);
    command
}

fn privileged(program: &str) -> Command {
    let mut command = Command::new("sudo");
    command.args([
        "-n",
        "--",
        "/usr/bin/env",
        "LC_ALL=C",
        "DEBIAN_FRONTEND=noninteractive",
        program,
    ]);
    command
}

fn require_allowed(actual: &[Change], allowed: &[Change], operation: &str) -> Result<()> {
    for change in actual {
        ensure!(
            allowed.contains(change),
            "{operation} would install an unplanned binary: {}={}",
            change.package,
            change.version
        );
    }
    Ok(())
}

#[cfg(test)]
mod local_install_tests {
    use super::*;
    use std::{os::unix::fs::PermissionsExt, process::Output};

    #[test]
    fn cleans_empty_unreadable_apt_partial_directory() -> Result<()> {
        let root = tempfile::tempdir()?;
        let partial = root.path().join("partial");
        fs::create_dir(&partial)?;
        fs::set_permissions(&partial, fs::Permissions::from_mode(0o000))?;
        remove_apt_partial(root.path())?;
        assert!(!partial.exists());
        remove_apt_partial(root.path())?;
        Ok(())
    }

    #[test]
    fn real_apt_passes_local_archives_to_dpkg_without_access_to_repositories() -> Result<()> {
        if !Path::new("/usr/bin/apt-get").is_file() || !Path::new("/usr/bin/dpkg-deb").is_file() {
            return Ok(());
        }
        let root = tempfile::tempdir()?;
        let path = root.path();
        for directory in [
            "archives",
            "state/lists",
            "log",
            "etc/preferences.d",
            "etc/apt.conf.d",
        ] {
            fs::create_dir_all(path.join(directory))?;
        }
        fs::File::create(path.join("state/status"))?;
        let mock = path.join("dpkg");
        fs::write(
            &mock,
            "#!/bin/sh\nset -eu\nfor path do\n case $path in\n  /*.deb) test -f \"$path\"; printf '%s\\n' \"$path\" >> \"$FORGE_APT_TEST_LOG\" ;;\n  *.deb) exit 45 ;;\n esac\ndone\n",
        )?;
        fs::set_permissions(&mock, fs::Permissions::from_mode(0o700))?;
        let config = path.join("apt.conf");
        let root_name = path.display();
        fs::write(
            &config,
            format!(
                r#"
Dir::Etc "{root_name}/etc";
Dir::State "{root_name}/state";
Dir::State::status "{root_name}/state/status";
Dir::Log "{root_name}/log";
Dir::Cache "{root_name}/archives";
Dir::Bin::dpkg "{root_name}/dpkg";
APT::Default-Release "nonexistent-fixture-release";
Debug::NoLocking "true";
DPkg::Options {{"--root={root_name}";}};
"#
            ),
        )?;
        let trace = path.join("dpkg-trace");
        let arguments = local_install_arguments(&path.join("archives"))?;
        let apt = |deb: &Path| -> Result<Output> {
            Ok(Command::new("/usr/bin/apt-get")
                .env("APT_CONFIG", &config)
                .env("LC_ALL", "C")
                .env("FORGE_APT_TEST_LOG", &trace)
                .args(COMMON)
                .arg("-y")
                .args(&arguments)
                .arg(deb)
                .output()?)
        };
        let deb = create_package(path, "forge-local-fixture", "")?;
        let result = apt(&deb)?;
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let handed_off = fs::read_to_string(&trace)?;
        assert_eq!(handed_off.trim(), deb.to_str().context("fixture path")?);

        let deb = create_package(path, "forge-unsatisfied-fixture", "Depends: bash\n")?;
        let result = apt(&deb)?;
        assert!(!result.status.success());
        assert!(String::from_utf8_lossy(&result.stdout).contains("Depends: bash"));
        assert_eq!(fs::read_to_string(&trace)?, handed_off);
        Ok(())
    }

    fn create_package(directory: &Path, name: &str, extra: &str) -> Result<PathBuf> {
        let metadata = directory.join(name).join("DEBIAN");
        fs::create_dir_all(&metadata)?;
        fs::write(
            metadata.join("control"),
            format!(
                "Package: {name}\nVersion: 1.0\nArchitecture: all\nMaintainer: Forge test <test@example.invalid>\nDescription: APT handoff test\n{extra}"
            ),
        )?;
        let deb = directory.join(format!("{name}_1.0_all.deb"));
        let result = Command::new("/usr/bin/dpkg-deb")
            .args(["--root-owner-group", "--build"])
            .arg(directory.join(name))
            .arg(&deb)
            .output()?;
        ensure!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        Ok(deb)
    }
}
