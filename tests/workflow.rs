use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    process::{Command, Output},
};

struct Fixture {
    root: tempfile::TempDir,
    bin: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let bin = root.path().join("bin");
        fs::create_dir(&bin).unwrap();
        fs::write(root.path().join("sources"), "").unwrap();
        for program in [
            "apt-get",
            "apt-cache",
            "apt-mark",
            "dpkg",
            "dpkg-query",
            "dpkg-deb",
            "dpkg-buildpackage",
            "dpkg-buildflags",
            "sudo",
            "strace",
        ] {
            let path = bin.join(program);
            fs::write(&path, include_bytes!("fixtures/package-tool.sh")).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        Self { root, bin }
    }

    fn execute(&self, arguments: &[&str], mode: &str) -> Output {
        self.command(arguments, mode).output().unwrap()
    }

    fn command(&self, arguments: &[&str], mode: &str) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_forge"));
        command
            .args(arguments)
            .env("PATH", format!("{}:/usr/bin:/bin", self.bin.display()))
            .env("XDG_STATE_HOME", self.root.path().join("state"))
            .env("XDG_CACHE_HOME", self.root.path().join("cache"))
            .env("FORGE_TEST_ROOT", self.root.path())
            .env("FORGE_TEST_MODE", mode);
        command
    }

    fn read(&self, name: &str) -> String {
        fs::read_to_string(self.root.path().join(name)).unwrap_or_default()
    }

    fn assert_cleaned(&self) {
        let builds = self.read("workspaces");
        assert!(!builds.is_empty());
        for path in builds.lines() {
            assert!(
                !std::path::Path::new(path).exists(),
                "workspace still exists: {path}"
            );
        }
    }
}

#[test]
fn cli_help_version_and_conflicts() {
    let fixture = Fixture::new();
    let help = fixture.execute(&["--help"], "normal");
    assert!(help.status.success());
    let help = String::from_utf8_lossy(&help.stdout);
    for flag in [
        "--all",
        "--rebuild",
        "--parallel",
        "--native",
        "-v, --verbose",
        "--version",
        "--dev",
    ] {
        assert!(help.contains(flag));
    }
    assert!(fixture.execute(&["-V"], "normal").status.success());
    for args in [
        &["--all", "upgrade"][..],
        &["remove", "demo-app", "--native"],
        &["remove", "demo-app", "--dev"],
        &["-p"],
        &["--rebuild", "demo-app", "--all"],
    ] {
        assert_eq!(fixture.execute(args, "normal").status.code(), Some(2));
    }
}

#[test]
fn builds_dependencies_then_installs_only_local_artifacts() {
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let fixture = Fixture::new();
    let result = fixture.execute(&["install", "demo-app", "-p"], "normal");
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(
        fixture.read("events"),
        "build libdemo\ninstall libdemo\nauto libdemo:amd64\nbuild demo-app\ninstall demo-app\n"
    );
    fixture.assert_cleaned();
}

#[test]
fn bootstrap_binary_is_replaced_when_the_source_build_succeeds() {
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let fixture = Fixture::new();
    let result = fixture.execute(&["install", "demo-app"], "self");
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(
        fixture.read("events"),
        "download demo-app\ninstall demo-app\nauto demo-app:amd64\nbuild demo-app\ninstall demo-app\n"
    );
    fixture.assert_cleaned();
}

#[test]
fn build_tools_and_their_dependencies_are_installed_as_binaries() {
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let fixture = Fixture::new();
    let result = fixture.execute(&["install", "demo-app"], "binary-tools");
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(fixture.read("build-plans"), "demo-app\n");
    assert_eq!(
        fixture.read("events"),
        "download libtoolchain\ndownload build-tool\ninstall libtoolchain\ninstall build-tool\nauto libtoolchain:amd64\nauto build-tool:amd64\nbuild demo-app\ninstall demo-app\n"
    );
    fixture.assert_cleaned();
}

#[test]
fn build_failure_blocks_dependents_and_cleans_workspace() {
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let fixture = Fixture::new();
    let result = fixture.execute(&["install", "demo-app"], "failure");
    assert_eq!(result.status.code(), Some(1));
    let report = String::from_utf8_lossy(&result.stdout);
    assert!(report.contains("dependency failed"));
    assert!(report.contains("compiler failure"));
    assert_eq!(fixture.read("events"), "build libdemo\n");
    fixture.assert_cleaned();
}

#[test]
fn native_policy_requires_observed_flags_and_never_installs_a_failed_build() {
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let good = Fixture::new();
    let result = good.execute(&["install", "demo-app", "--native"], "native");
    if cfg!(target_arch = "x86_64") {
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert!(
            good.read("state/forge/operations.log")
                .contains("verified native compilation")
        );
        good.assert_cleaned();
    }
    let bad = Fixture::new();
    let result = bad.execute(&["--native", "install", "demo-app"], "native-ignored");
    assert_eq!(result.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&result.stdout).contains("native policy not satisfied"));
    assert!(!bad.read("events").contains("install "));
    assert_eq!(bad.read("workspaces").lines().count(), 1);
    bad.assert_cleaned();
}

#[test]
fn upgrade_continues_after_an_independent_build_fails() {
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let fixture = Fixture::new();
    let result = fixture.execute(&["upgrade", "--parallel"], "independent");
    assert_eq!(result.status.code(), Some(1));
    let events = fixture.read("events");
    assert!(events.contains("build libdemo\n"), "{events}");
    assert!(events.contains("install demo-app\n"), "{events}");
    assert!(!events.contains("install libdemo\n"), "{events}");
    fixture.assert_cleaned();
}

#[test]
fn removal_is_limited_to_the_requested_package() {
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let fixture = Fixture::new();
    fs::write(fixture.root.path().join("installed-demo-app"), "").unwrap();
    let result = fixture.execute(&["remove", "demo-app"], "cascade");
    assert_eq!(result.status.code(), Some(1));
    assert!(fixture.read("events").is_empty());
    let result = fixture.execute(&["remove", "demo-app"], "normal");
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(fixture.read("events"), "remove demo-app\n");
}

#[test]
fn termination_interrupts_build_and_cleans_workspace() {
    use std::{
        process::Stdio,
        thread,
        time::{Duration, Instant},
    };
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let fixture = Fixture::new();
    let mut child = fixture
        .command(&["install", "demo-app"], "interrupt")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(8);
    while !fixture.read("events").contains("build libdemo") && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    let started = fixture.read("events").contains("build libdemo");
    // Signal Forge only. Its runner terminates the child build process group.
    unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
    assert_eq!(child.wait().unwrap().code(), Some(130));
    assert!(started);
    assert!(!fixture.read("events").contains("install "));
    fixture.assert_cleaned();
}

#[test]
fn verbose_streams_tagged_compiler_output_before_build_finishes() {
    use std::{
        process::Stdio,
        thread,
        time::{Duration, Instant},
    };
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let fixture = Fixture::new();
    let mut child = fixture
        .command(&["-v", "install", "demo-app", "--parallel"], "verbose")
        .stderr(fs::File::create(fixture.root.path().join("progress")).unwrap())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(8);
    let mut streamed_while_running = false;
    while Instant::now() < deadline {
        let progress = fixture.read("progress");
        if progress.contains("[libdemo=1.0]   libdemo: compiling fixture")
            && progress.contains("[libdemo=1.0]   libdemo: compiler diagnostic")
        {
            streamed_while_running = child.try_wait().unwrap().is_none()
                && !progress.lines().any(|line| {
                    line.contains("[libdemo=1.0] Compile and package") && line.contains(" done (")
                });
            break;
        }
        if child.try_wait().unwrap().is_some() {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    fs::write(fixture.root.path().join("continue"), "").unwrap();
    let result = child.wait_with_output().unwrap();
    let progress = fixture.read("progress");
    assert!(
        result.status.success() && streamed_while_running,
        "{progress}"
    );
    for event in [
        "Found package, source",
        "Download and unpack source done (",
        "Debian C optimization setting: -O2",
        "Verify generated DEBs done (",
        "Install local DEBs done (",
    ] {
        assert!(progress.contains(event), "missing {event}: {progress}");
    }
    assert!(
        progress
            .lines()
            .any(|line| line.starts_with("[FORGE +") && line.ends_with(" ms)"))
    );
    assert!(!String::from_utf8_lossy(&result.stdout).contains("Compile and package"));
    let normal = Fixture::new().execute(&["install", "demo-app"], "normal");
    assert!(normal.status.success());
    assert!(!String::from_utf8_lossy(&normal.stderr).contains("compiling fixture"));
    assert!(!String::from_utf8_lossy(&normal.stderr).contains("[FORGE +"));
}

#[test]
fn dev_builds_declared_development_dependencies_once_and_reuses_the_deb() {
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let fixture = Fixture::new();
    let args = ["install", "demo-app", "--dev"];
    let result = fixture.execute(&args, "dev-cache");
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let events = fixture.read("events");
    assert_eq!(
        events,
        "download libsupport-dev\ninstall libsupport-dev\nauto libsupport-dev:amd64\ndownload libnested-dev\ninstall libnested-dev\nauto libnested-dev:amd64\nbuild libsample-dev\ninstall libsample-dev\ndownload build-tool\ninstall build-tool\nauto build-tool:amd64\nbuild demo-app\ninstall demo-app\n"
    );
    let cache = fixture
        .root
        .path()
        .join("cache/forge/dev/v1/amd64/standard");
    let entries = fs::read_dir(cache)
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].file_name(), "libsample-dev_1.0_amd64.deb");
    fixture.assert_cleaned();

    fs::remove_file(fixture.root.path().join("installed-libsample-dev")).unwrap();
    fs::remove_file(fixture.root.path().join("installed-libnested-dev")).unwrap();
    let result = fixture.execute(&args, "dev-cache");
    let progress = String::from_utf8_lossy(&result.stderr);
    assert!(result.status.success(), "{progress}");
    assert!(
        progress.contains("using cached development DEBs"),
        "{progress}"
    );
    let all_events = fixture.read("events");
    assert_eq!(
        &all_events[events.len()..],
        "install libsample-dev\nbuild demo-app\ninstall demo-app\n"
    );
}

#[test]
fn native_dev_builds_do_not_reuse_standard_debs() {
    if unsafe { libc::geteuid() } == 0 || !cfg!(target_arch = "x86_64") {
        return;
    }
    let fixture = Fixture::new();
    let result = fixture.execute(&["install", "demo-app", "--dev"], "dev-cache");
    assert!(result.status.success());
    let cached = fixture.read("events");
    fs::remove_file(fixture.root.path().join("installed-libsample-dev")).unwrap();

    let args = ["install", "demo-app", "--native", "--dev"];
    let result = fixture.execute(&args, "dev-native");
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let built = fixture.read("events");
    assert!(built[cached.len()..].contains("build libsample-dev\n"));
    fs::remove_file(fixture.root.path().join("installed-libsample-dev")).unwrap();

    let result = fixture.execute(&args, "dev-native");
    let progress = String::from_utf8_lossy(&result.stderr);
    assert!(
        result.status.success() && progress.contains("using cached development DEBs"),
        "{progress}"
    );
    let reused = fixture.read("events");
    assert!(!reused[built.len()..].contains("build libsample-dev\n"));
}

#[test]
fn unavailable_strace_package_fails_before_privilege_escalation() {
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let fixture = Fixture::new();
    fs::write(
        fixture.bin.join("strace"),
        "#!/forge-test-missing-interpreter\n",
    )
    .unwrap();
    // Restrict lookup to the fixture even on hosts that already have a real strace.
    let mut command = fixture.command(&["install", "demo-app", "--native"], "unavailable-tracer");
    command.env("PATH", &fixture.bin);
    fs::write(
        fixture.bin.join("sudo"),
        format!(
            "#!/bin/sh\necho called > '{}'\n",
            fixture.root.path().join("sudo-called").display()
        ),
    )
    .unwrap();
    let result = command.output().unwrap();
    let output = String::from_utf8_lossy(&result.stderr);
    assert_eq!(result.status.code(), Some(1), "{output}");
    assert!(
        output.contains("could not prepare its temporary strace tool"),
        "{output}"
    );
    assert!(!fixture.root.path().join("sudo-called").exists());
    assert!(fixture.read("workspaces").is_empty());
    assert!(fixture.read("events").is_empty());
}

#[test]
fn missing_strace_is_downloaded_once_and_used_without_system_installation() {
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let fixture = Fixture::new();
    let tracer = fixture.bin.join("strace");
    fs::rename(&tracer, fixture.root.path().join("strace-fixture")).unwrap();
    for tool in ["cat", "cp", "ls", "mkdir", "rm", "touch"] {
        std::os::unix::fs::symlink(format!("/usr/bin/{tool}"), fixture.bin.join(tool)).unwrap();
    }
    let compiler = fixture.bin.join("gcc");
    fs::write(&compiler, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(compiler, fs::Permissions::from_mode(0o755)).unwrap();
    let mut command = fixture.command(&["install", "demo-app", "--native"], "normal");
    let result = command.env("PATH", &fixture.bin).output().unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let events = fixture.read("events");
    assert_eq!(events.matches("download strace\n").count(), 1, "{events}");
    assert!(!events.contains("install strace"), "{events}");
    assert!(events.contains("install demo-app"), "{events}");
    assert_eq!(fixture.read("tracer-paths").lines().count(), 1);
    assert!(!std::path::Path::new(fixture.read("tracer-paths").trim()).exists());
}

#[test]
fn install_shares_prerequisites_across_targets_and_continues_after_an_unknown_package() {
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let fixture = Fixture::new();
    let result = fixture.execute(
        &[
            "install",
            "demo-app,missing-demo",
            "demo-extra",
            "demo-app:amd64",
            "-p",
        ],
        "normal",
    );
    assert_eq!(
        result.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let report = String::from_utf8_lossy(&result.stdout);
    assert!(
        report.contains("missing-demo: could not resolve install target"),
        "{report}"
    );
    let events = fixture.read("events");
    assert!(
        events.starts_with("build libdemo\ninstall libdemo\nauto libdemo:amd64\n"),
        "{events}"
    );
    for name in ["demo-app", "demo-extra", "libdemo"] {
        assert_eq!(
            events
                .lines()
                .filter(|line| *line == format!("build {name}"))
                .count(),
            1,
            "{events}"
        );
        assert_eq!(
            events
                .lines()
                .filter(|line| *line == format!("install {name}"))
                .count(),
            1,
            "{events}"
        );
    }
}

#[test]
fn native_packaging_errors_do_not_restart_the_download_or_build() {
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let fixture = Fixture::new();
    let result = fixture.execute(&["install", "demo-app", "--native"], "native-build-failure");
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert_eq!(result.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("compiler failure"), "{stderr}");
    assert!(!stderr.contains("Native attempt"), "{stderr}");
    assert_eq!(fixture.read("workspaces").lines().count(), 1);
    assert_eq!(fixture.read("events"), "build libdemo\n");
    fixture.assert_cleaned();
}

#[test]
fn cargo_registry_packages_are_inputs_unless_explicitly_requested() {
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    for (mode, target) in [
        ("cargo-registry", "demo-app"),
        ("cargo-runtime", "demo-app"),
        ("cargo-runtime", "librust-sample-dev"),
    ] {
        let fixture = Fixture::new();
        let result = fixture.execute(&["install", target, "--dev"], mode);
        assert!(
            result.status.success(),
            "{mode}/{target}: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        let events = fixture.read("events");
        let builds: Vec<_> = events
            .lines()
            .filter_map(|line| line.strip_prefix("build "))
            .collect();
        assert_eq!(builds, [target], "{events}");
        assert!(events.contains("download librust-leaf-dev\n"), "{events}");
        assert_eq!(
            events.contains("download librust-sample-dev\n"),
            target == "demo-app",
            "{events}"
        );
        fixture.assert_cleaned();
    }
}

#[test]
fn mass_rebuild_protects_installed_packages_without_blocking_missing_tools() {
    use std::{io::Write, path::Path, process::Stdio};
    if unsafe { libc::geteuid() } == 0
        || !cfg!(target_arch = "x86_64")
        || !Path::new("/usr/bin/script").is_file()
    {
        return;
    }
    for installed_tool in [false, true] {
        let fixture = Fixture::new();
        fs::write(fixture.root.path().join("installed-demo-app"), "").unwrap();
        if installed_tool {
            fs::write(fixture.root.path().join("installed-build-tool"), "").unwrap();
        }
        let example = fixture.command(&[], "mass-safety");
        let mut command = Command::new("/usr/bin/script");
        command
            .args([
                "-q",
                "-e",
                "-c",
                "exec \"$FORGE_FIXTURE_BINARY\" --all --native -v",
                "/dev/null",
            ])
            .env("FORGE_FIXTURE_BINARY", env!("CARGO_BIN_EXE_forge"));
        for (key, value) in example.get_envs() {
            command.env(key, value.unwrap());
        }
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(b"y\n").unwrap();
        let result = child.wait_with_output().unwrap();
        let output = String::from_utf8_lossy(&result.stdout);
        assert_eq!(result.status.success(), !installed_tool, "{output}");
        if installed_tool {
            assert!(
                output.contains("would replace an installed protected package"),
                "{output}"
            );
            assert!(fixture.read("events").is_empty());
        } else {
            assert_eq!(
                fixture.read("events"),
                "download build-tool\ninstall build-tool\nauto build-tool:amd64\nbuild demo-app\ninstall demo-app\n"
            );
        }
    }
}
