use super::ensure_local_file;
use crate::{apt::Deb, process::Runner};
use anyhow::{Context, Result, bail, ensure};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{BufRead, BufReader, Read},
    path::{Path, PathBuf},
    process::Command,
};

const FLAGS: &[(&str, &str, &str)] = &[
    ("CFLAGS", "gcc", "c"),
    ("CXXFLAGS", "g++", "c++"),
    ("OBJCFLAGS", "gcc", "c"),
    ("OBJCXXFLAGS", "g++", "c++"),
    ("FFLAGS", "gfortran", "f95"),
    ("FCFLAGS", "gfortran", "f95"),
];

#[derive(Clone, Copy)]
pub enum Mechanism {
    Debian,
    Rules,
    Makefile,
}

pub struct Native {
    flag: Option<&'static str>,
    gcc_target: Option<String>,
    gcc_lto_wrapper: Option<PathBuf>,
    go_level: Option<&'static str>,
    go_arch: &'static str,
    pub env: BTreeMap<String, String>,
}

impl Native {
    pub fn prepare(runner: &Runner, tree: &Path, mechanism: Mechanism) -> Result<Self> {
        let mut env = BTreeMap::new();
        let flag = ["-march=native", "-mcpu=native"].into_iter().find(|flag| {
            ["gcc", "clang"]
                .into_iter()
                .any(|compiler| probe(runner, compiler, "c", flag))
        });
        if let Some(flag) = flag {
            for &(variable, compiler, language) in FLAGS {
                let supported = probe(runner, compiler, language, flag)
                    || match language {
                        "c" => probe(runner, "clang", language, flag),
                        "c++" => probe(runner, "clang++", language, flag),
                        _ => false,
                    };
                if supported {
                    let key = format!("DEB_{variable}_APPEND");
                    let mut value = std::env::var(&key).unwrap_or_default();
                    value.push(' ');
                    value.push_str(flag);
                    env.insert(key, value);
                    let value = runner.output(
                        Command::new("dpkg-buildflags")
                            .current_dir(tree)
                            .envs(&env)
                            .args(["--get", variable]),
                        false,
                    )?;
                    env.insert(variable.to_owned(), value.trim().to_owned());
                }
            }
        }
        let makefile = top_makefile(tree);
        let driver_lto = makefile
            .as_ref()
            .and_then(|path| fs::read_to_string(path).ok())
            .is_some_and(|text| makefile_lto_link(&text));
        if let Some(flag) = flag
            && driver_lto
        {
            let key = "DEB_LDFLAGS_APPEND";
            let previous = std::env::var(key).unwrap_or_default();
            env.insert(key.to_owned(), format!("{previous} {flag}"));
            let ldflags = runner.output(
                Command::new("dpkg-buildflags")
                    .current_dir(tree)
                    .envs(&env)
                    .args(["--get", "LDFLAGS"]),
                false,
            )?;
            env.insert("LDFLAGS".to_owned(), ldflags.trim().to_owned());
            runner.progress.log(
                "native",
                format_args!("Use {flag} when linking LTO through the compiler driver"),
            );
        }
        let gcc_target = flag.and_then(|flag| gcc_native_target(runner, flag));
        let gcc_lto_wrapper = gcc_target.as_ref().and_then(|_| {
            let output = runner
                .output(
                    Command::new("gcc").arg("-print-prog-name=lto-wrapper"),
                    false,
                )
                .ok()?;
            let path = PathBuf::from(output.trim());
            (path.is_absolute() && path.is_file()).then_some(path)
        });
        let append_rust = |mut flags: String, separator: char| {
            if !flags.is_empty() {
                flags.push(separator);
            }
            flags.push_str("-C");
            flags.push(separator);
            flags.push_str("target-cpu=native");
            flags
        };
        if let Ok(flags) = std::env::var("CARGO_ENCODED_RUSTFLAGS") {
            env.insert(
                "CARGO_ENCODED_RUSTFLAGS".to_owned(),
                append_rust(flags, '\x1f'),
            );
        }
        env.insert(
            "RUSTFLAGS".to_owned(),
            append_rust(std::env::var("RUSTFLAGS").unwrap_or_default(), ' '),
        );
        let go_arch = if cfg!(target_arch = "x86_64") {
            "GOAMD64"
        } else {
            ""
        };
        let go_level = amd64_level().and_then(|level| {
            // GOAMD64 was introduced in Go 1.18. Older releases do not recognize this key.
            let value = runner
                .output(
                    Command::new("go")
                        .env(go_arch, level)
                        .args(["env", go_arch]),
                    false,
                )
                .ok()?;
            (value.trim() == level).then_some(level)
        });
        if let Some(level) = go_level {
            env.insert(go_arch.to_owned(), level.to_owned());
        }
        match mechanism {
            Mechanism::Debian => {}
            Mechanism::Rules => {
                let rules = tree.join("debian/rules");
                ensure_local_file(tree, &rules)?;
                let recipe = fs::read_to_string(&rules)?;
                let (header, body) = recipe
                    .split_once('\n')
                    .context("missing debian/rules header")?;
                ensure!(
                    make_rules_interpreter(header),
                    "unsupported debian/rules interpreter"
                );
                let mut injected = String::new();
                if let Some(flag) = flag {
                    for &(variable, _, _) in FLAGS {
                        if env.contains_key(variable) {
                            injected.push_str(&format!("override export DEB_{variable}_APPEND += {flag}\noverride export {variable} += {flag}\n"));
                        }
                    }
                }
                injected.push_str("override export RUSTFLAGS += -C target-cpu=native\n");
                if let Some(level) = go_level {
                    injected.push_str(&format!("override export {go_arch} := {level}\n"));
                }
                fs::write(rules, format!("{header}\n{injected}{body}"))?;
            }
            Mechanism::Makefile => {
                let file = makefile.context("no top-level Makefile can be adapted")?;
                ensure_local_file(tree, &file)?;
                let flag = flag.context("no supported C compiler flags for Makefile adaptation")?;
                let mut content = fs::read_to_string(&file)?;
                content.push_str("\n# Forge native build\n");
                for &(variable, _, _) in FLAGS {
                    if env.contains_key(variable) {
                        content.push_str(&format!("override {variable} += {flag}\n"));
                    }
                }
                if driver_lto {
                    content.push_str(&format!("override LDFLAGS += {flag}\n"));
                }
                fs::write(file, content)?;
            }
        }
        runner.check()?;
        Ok(Self {
            flag,
            gcc_target,
            gcc_lto_wrapper,
            go_level,
            go_arch,
            env,
        })
    }

    pub fn audit(
        &self,
        runner: &Runner,
        traces: &Path,
        debs: &[Deb],
        autotools: bool,
    ) -> Result<bool> {
        let mut compiled = 0;
        let mut issues = BTreeSet::new();
        let mut files = 0;
        let mut lto_children = BTreeSet::new();
        let mut response_calls = BTreeSet::new();
        let mut verified_links = BTreeSet::new();
        let mut verified_workers = BTreeSet::new();
        for entry in fs::read_dir(traces)? {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if !name.starts_with("exec.") {
                continue;
            }
            let (build, pid) = name.rsplit_once('.').context("missing trace process id")?;
            let pid: u32 = pid.parse().context("invalid trace process id")?;
            files += 1;
            let mut lto_wrapper = false;
            for line in BufReader::new(fs::File::open(entry.path())?).lines() {
                let line = line?;
                if lto_wrapper && let Some(child) = spawned_process(&line) {
                    lto_children.insert((build.to_owned(), child));
                }
                if !line.ends_with(" = 0") {
                    continue;
                }
                let Some(call) = exec_call(&line)? else {
                    continue;
                };
                lto_wrapper = self.gcc_lto_wrapper.as_deref() == Some(Path::new(&call.program));
                let executable = call.program.rsplit('/').next().unwrap_or(&call.program);
                if driver(executable) && gcc_response_call(&call.arguments) {
                    response_calls.insert((build.to_owned(), pid));
                    continue;
                }
                if let Some(result) = self.verify_call(&call, autotools) {
                    compiled += 1;
                    match result {
                        Ok(()) if driver(executable) => {
                            if is_lto_link(&call.arguments) {
                                verified_links.insert(build.to_owned());
                            }
                            if is_lto_worker(&call.arguments) {
                                verified_workers.insert(build.to_owned());
                            }
                        }
                        Ok(()) => {}
                        Err(issue) => {
                            issues.insert(issue);
                        }
                    }
                }
            }
        }
        // GCC's LTO wrapper can pass an internal response file to its child driver.
        // Accept it only with traced provenance and independently verified LTO stages.
        if !response_calls.is_subset(&lto_children)
            || response_calls.iter().any(|(build, _)| {
                !verified_links.contains(build) || !verified_workers.contains(build)
            })
        {
            issues.insert(
                "compiler response file could not be tied to a verified GCC LTO job".to_owned(),
            );
        }
        ensure!(files > 0, "strace produced no executable trace");
        if !issues.is_empty() {
            let mut examples = issues.iter().take(6).cloned().collect::<Vec<_>>();
            if issues.len() > examples.len() {
                examples.push(format!(
                    "{} more compiler diagnostics",
                    issues.len() - examples.len()
                ));
            }
            bail!("native policy not satisfied: {}", examples.join("; "));
        }
        if compiled == 0 {
            for deb in debs {
                ensure!(
                    !contains_native_payload(runner, deb)?,
                    "native policy not verified: {} contains machine code without observed supported compilation",
                    deb.binary.key
                );
            }
        }
        Ok(compiled != 0)
    }

    fn verify_call(&self, call: &ExecCall, autotools: bool) -> Option<Result<(), String>> {
        let executable = call.program.rsplit('/').next().unwrap_or(&call.program);
        let args = call.arguments.as_slice();
        let error = |message: &str| Err(format!("{executable}: {message}"));
        if executable == "rustc" {
            if has_response(args) {
                return Some(error("compiler response file could obscure Rust CPU flags"));
            }
            if let Some(name) = rust_argument(args, "--crate-name")
                && !args.iter().any(|arg| arg.starts_with("--print"))
                && !is_cargo_build_script(call)
            {
                let target = rust_argument(args, "--target");
                if let Some(target) = target
                    && let Some(host) = call
                        .environment
                        .iter()
                        .find_map(|value| value.strip_prefix("FORGE_RUSTC_HOST="))
                    && target != host
                {
                    return Some(Err(format!(
                        "rustc: crate {name} targets {target}, expected native host {host}"
                    )));
                }
                let observed = last_rust_cpu(args);
                return Some(if observed == Some("native") {
                    Ok(())
                } else {
                    Err(format!(
                        "rustc: crate {name} ({}, target {}) expected target-cpu=native, effective value: {}",
                        rust_argument(args, "--crate-type").unwrap_or("default crate type"),
                        target.unwrap_or("compiler host"),
                        observed.unwrap_or("none")
                    ))
                });
            }
        }
        if executable == "compile" && args.iter().any(|arg| arg == "-goversion") {
            return Some(
                if let Some(level) = self.go_level
                    && call
                        .environment
                        .iter()
                        .rev()
                        .find_map(|s| s.strip_prefix(&format!("{}=", self.go_arch)))
                        == Some(level)
                    && !args.iter().any(|arg| arg == "-d" || arg.starts_with("-d="))
                {
                    Ok(())
                } else {
                    error("host Go architecture level is unsupported or unverified")
                },
            );
        }
        let lto_link = is_lto_link(args);
        if driver(executable)
            && !(autotools && is_autoconf_probe(args))
            && !args
                .iter()
                .any(|arg| matches!(arg.as_str(), "-E" | "-M" | "-MM"))
            && (lto_link
                || has_response(args)
                || args
                    .iter()
                    .any(|arg| arg == "-c" || arg == "-S" || source_argument(arg)))
        {
            let target = args
                .iter()
                .rev()
                .find(|arg| arg.starts_with("-march=") || arg.starts_with("-mcpu="));
            let target_override = args.iter().find(|arg| {
                arg.as_str() == "-target"
                    || arg.starts_with("--target")
                    || arg.starts_with("-mabi=")
                    || arg.as_str() == "-cc1"
            });
            let conflicting = args
                .iter()
                .rev()
                .find(|arg| matches!(arg.as_str(), "-m32" | "-m64" | "-mx32"))
                .filter(|arg| {
                    *arg != if cfg!(target_pointer_width = "64") {
                        "-m64"
                    } else {
                        "-m32"
                    }
                });
            let lto_worker = is_lto_worker(args);
            let observed = target.map(String::as_str);
            let expected = if lto_worker {
                self.gcc_target.as_deref().or(self.flag)
            } else {
                self.flag
            };
            let supported = expected.is_some()
                && (observed == expected || (lto_worker && observed == self.flag));
            return Some(
                if !has_response(args)
                    && target_override.is_none()
                    && conflicting.is_none()
                    && supported
                {
                    Ok(())
                } else if lto_link || lto_worker {
                    Err(format!(
                        "{executable}: {} requires {}, effective CPU flag: {}. If the build uses a different link variable, pass the host CPU flag to the compiler driver at link time",
                        if lto_link {
                            "LTO link"
                        } else {
                            "GCC LTO worker"
                        },
                        expected.unwrap_or("a supported native target"),
                        observed.unwrap_or("none")
                    ))
                } else {
                    let input = args
                        .iter()
                        .skip(1)
                        .find(|arg| source_argument(arg) && !arg.starts_with('-'))
                        .map_or("unknown input", String::as_str);
                    let problem = if has_response(args) {
                        "response file obscures compiler arguments".to_owned()
                    } else if let Some(option) = target_override.or(conflicting) {
                        format!("target option {option} prevents verification")
                    } else {
                        format!(
                            "expected {}, effective CPU flag: {}",
                            expected.unwrap_or("a supported native target"),
                            observed.unwrap_or("none")
                        )
                    };
                    Err(format!("{executable}: {input}: {problem}"))
                },
            );
        }
        None
    }
}

fn make_rules_interpreter(header: &str) -> bool {
    header
        .strip_prefix("#!")
        .and_then(|line| line.split_ascii_whitespace().next())
        .is_some_and(|interpreter| matches!(interpreter, "/usr/bin/make" | "/bin/make"))
}

fn top_makefile(tree: &Path) -> Option<PathBuf> {
    ["GNUmakefile", "makefile", "Makefile"]
        .into_iter()
        .map(|name| tree.join(name))
        .find(|path| path.is_file())
}

fn makefile_lto_link(text: &str) -> bool {
    let mut driver_link = false;
    for recipe in text.lines().filter_map(|line| line.strip_prefix('\t')) {
        let recipe = recipe.trim_start_matches(['@', '-', '+', ' ']);
        if !recipe.contains("$(LDFLAGS)") && !recipe.contains("${LDFLAGS}") {
            continue;
        }
        if ["$(LD)", "${LD}", "ld "]
            .iter()
            .any(|linker| recipe.starts_with(linker))
        {
            return false;
        }
        if ["$(CC) ", "$(CXX) ", "${CC} ", "${CXX} "]
            .iter()
            .any(|driver| recipe.starts_with(driver))
            && !recipe
                .split_ascii_whitespace()
                .any(|arg| matches!(arg, "-c" | "-S" | "-E"))
        {
            driver_link = true;
        }
    }
    driver_link && text.contains("-flto")
}

fn is_lto_link(args: &[String]) -> bool {
    uses_lto(args)
        && args
            .iter()
            .any(|arg| [".o", ".lo", ".a"].iter().any(|ext| arg.ends_with(ext)))
        && !args.iter().any(|arg| matches!(arg.as_str(), "-c" | "-S"))
}

fn is_lto_worker(args: &[String]) -> bool {
    args.iter().any(|arg| arg == "-xlto") && args.iter().any(|arg| arg == "-fltrans")
}

fn gcc_response_call(args: &[String]) -> bool {
    args.len() == 2
        && args[1].strip_prefix('@').is_some_and(|argument| {
            let path = Path::new(argument);
            path.is_absolute()
                && path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("cc"))
        })
}

fn spawned_process(line: &str) -> Option<u32> {
    let (call, result) = line.rsplit_once(" = ")?;
    ["clone", "clone3", "fork", "vfork"]
        .iter()
        .any(|name| {
            call.starts_with(&format!("{name}("))
                || call.starts_with(&format!("<... {name} resumed>"))
        })
        .then(|| result.trim().parse::<u32>().ok())
        .flatten()
        .filter(|pid| *pid != 0)
}

fn uses_lto(args: &[String]) -> bool {
    args.iter()
        .rev()
        .find(|arg| matches!(arg.as_str(), "-fno-lto" | "-flto") || arg.starts_with("-flto="))
        .is_some_and(|arg| arg != "-fno-lto")
}

fn gcc_native_target(runner: &Runner, flag: &str) -> Option<String> {
    let (option, _) = flag.split_once('=')?;
    let target_option = format!("{option}=");
    let output = runner
        .output(
            Command::new("gcc").args([flag, "-Q", "--help=target"]),
            false,
        )
        .ok()?;
    let value = output
        .lines()
        .find_map(|line| line.trim_start().strip_prefix(&target_option))?
        .split_ascii_whitespace()
        .next()?;
    Some(format!("{target_option}{value}"))
}

fn probe(runner: &Runner, compiler: &str, language: &str, flag: &str) -> bool {
    runner
        .output(
            Command::new(compiler).args([
                flag,
                "-Werror",
                "-x",
                language,
                "-c",
                "-o",
                "/dev/null",
                "-",
            ]),
            false,
        )
        .is_ok()
}

fn amd64_level() -> Option<&'static str> {
    if !cfg!(target_arch = "x86_64") {
        return None;
    }
    let cpuinfo = fs::read_to_string("/proc/cpuinfo").ok()?;
    let cpus: Vec<BTreeSet<&str>> = cpuinfo
        .lines()
        .filter_map(|line| {
            let (field, value) = line.split_once(':')?;
            (field.trim() == "flags").then(|| value.split_ascii_whitespace().collect())
        })
        .collect();
    if cpus.is_empty() {
        return None;
    }
    let supports = |required: &[&str]| {
        cpus.iter()
            .all(|cpu| required.iter().all(|flag| cpu.contains(flag)))
    };
    if !supports(&[
        "cx16", "lahf_lm", "popcnt", "pni", "sse4_1", "sse4_2", "ssse3",
    ]) {
        return Some("v1");
    }
    if !supports(&[
        "avx", "avx2", "bmi1", "bmi2", "f16c", "fma", "abm", "movbe", "xsave",
    ]) {
        return Some("v2");
    }
    if !supports(&["avx512f", "avx512bw", "avx512cd", "avx512dq", "avx512vl"]) {
        return Some("v3");
    }
    Some("v4")
}

fn has_response(args: &[String]) -> bool {
    args.iter().any(|arg| arg.starts_with('@'))
}

fn last_rust_cpu(args: &[String]) -> Option<&str> {
    args.iter()
        .enumerate()
        .filter_map(|(index, arg)| {
            if arg == "-C" || arg == "--codegen" {
                args.get(index + 1).map(String::as_str)
            } else {
                arg.strip_prefix("-C")
                    .or_else(|| arg.strip_prefix("--codegen="))
            }
        })
        .filter_map(|arg| arg.strip_prefix("target-cpu="))
        .next_back()
}

fn driver(name: &str) -> bool {
    let name = name
        .rsplit_once('-')
        .filter(|(_, suffix)| suffix.bytes().all(|b| b.is_ascii_digit() || b == b'.'))
        .map_or(name, |(stem, _)| stem);
    ["gcc", "g++", "gfortran", "clang", "clang++", "cc", "c++"]
        .iter()
        .any(|driver| {
            name == *driver
                || name
                    .strip_suffix(driver)
                    .is_some_and(|prefix| prefix.ends_with('-'))
        })
}

fn rust_argument<'a>(args: &'a [String], option: &str) -> Option<&'a str> {
    args.iter().enumerate().rev().find_map(|(index, arg)| {
        if arg == option {
            args.get(index + 1).map(String::as_str)
        } else {
            arg.strip_prefix(option)?.strip_prefix('=')
        }
    })
}

fn is_cargo_build_script(call: &ExecCall) -> bool {
    // Cargo compiles build.rs for the build host as a temporary helper executable.
    let args = &call.arguments;
    !has_response(args)
        && call
            .environment
            .iter()
            .any(|entry| entry.starts_with("CARGO="))
        && args
            .windows(2)
            .any(|pair| pair[0] == "--crate-name" && pair[1] == "build_script_build")
        && args
            .windows(2)
            .any(|pair| pair[0] == "--crate-type" && pair[1] == "bin")
        && args
            .windows(2)
            .any(|pair| pair[0] == "--out-dir" && pair[1].contains("/build/"))
        && args.iter().any(|arg| {
            Path::new(arg)
                .file_name()
                .is_some_and(|name| name == "build.rs")
        })
}

fn is_autoconf_probe(args: &[String]) -> bool {
    // Autoconf tests the compiler with temporary source and object files while
    // deliberately resetting CFLAGS. Keep ordinary inputs and outputs audited.
    if has_response(args) || args.iter().any(|arg| arg.starts_with("-o") && arg != "-o") {
        return false;
    }
    let mut inputs = args
        .iter()
        .enumerate()
        .skip(1)
        .filter(|(index, arg)| args[index - 1] != "-o" && source_argument(arg));
    let mut outputs = args
        .windows(2)
        .filter(|pair| pair[0] == "-o")
        .map(|pair| pair[1].as_str());
    let Some((_, input)) = inputs.next() else {
        return false;
    };
    if inputs.next().is_some() {
        return false;
    }
    let output = outputs.next();
    if outputs.next().is_some() {
        return false;
    }
    let compile = args.iter().any(|arg| arg == "-c");
    let assembly = args.iter().any(|arg| arg == "-S");
    // Automake's depcomp probe checks whether GCC emits dependencies for
    // generated files in a subdirectory, using its own scratch filenames.
    if matches!(input.as_str(), "sub/conftest.c" | "sub/conftest.cpp") {
        return compile
            && !assembly
            && output == Some("sub/conftest.o")
            && args
                .windows(2)
                .any(|pair| pair[0] == "-MF" && pair[1] == "sub/conftest.TPo");
    }
    if !matches!(input.as_str(), "conftest.c" | "conftest.cpp") {
        return false;
    }
    match (compile, assembly) {
        // Autoconf also tests -c/-o before discovering the object file suffix.
        (true, false) => output
            .is_none_or(|output| matches!(output, "conftest.o" | "conftest2.o" | "conftest2.")),
        (false, true) => output.is_none_or(|output| output == "conftest.s"),
        (false, false) => output.is_none_or(|output| output == "conftest"),
        (true, true) => false,
    }
}

fn source_argument(arg: &str) -> bool {
    arg.rsplit_once('.').is_some_and(|(_, ext)| {
        matches!(
            ext,
            "c" | "cc" | "C" | "cxx" | "cpp" | "m" | "mm" | "f" | "F" | "f90" | "F90" | "s" | "S"
        )
    })
}

struct ExecCall {
    program: String,
    arguments: Vec<String>,
    environment: Vec<String>,
}

fn exec_call(line: &str) -> Result<Option<ExecCall>> {
    let line = if let Some(line) = line.strip_prefix("execve(") {
        line
    } else if let Some(line) = line.strip_prefix("execveat(") {
        line.split_once(", ").context("truncated execveat")?.1
    } else {
        return Ok(None);
    };
    let mut index = 0;
    let program = quoted(line, &mut index)?;
    let arguments = array(line, &mut index)?;
    let environment = array(line, &mut index)?;
    ensure!(
        !program.is_empty(),
        "cannot audit descriptor-based executable"
    );
    Ok(Some(ExecCall {
        program,
        arguments,
        environment,
    }))
}

fn quoted(line: &str, index: &mut usize) -> Result<String> {
    let bytes = line.as_bytes();
    ensure!(
        bytes.get(*index) == Some(&b'"'),
        "incomplete executable trace"
    );
    *index += 1;
    let mut value = Vec::new();
    while let Some(&byte) = bytes.get(*index) {
        *index += 1;
        match byte {
            b'"' => return Ok(String::from_utf8_lossy(&value).into_owned()),
            b'\\' => {
                let escaped = *bytes
                    .get(*index)
                    .context("truncated escape in executable trace")?;
                *index += 1;
                if matches!(escaped, b'0'..=b'7') {
                    let mut octal = escaped - b'0';
                    for _ in 0..2 {
                        let Some(&digit @ b'0'..=b'7') = bytes.get(*index) else {
                            break;
                        };
                        octal = octal.wrapping_mul(8).wrapping_add(digit - b'0');
                        *index += 1;
                    }
                    value.push(octal);
                } else {
                    value.push(match escaped {
                        b'n' => b'\n',
                        b't' => b'\t',
                        b'r' => b'\r',
                        _ => escaped,
                    });
                }
            }
            _ => value.push(byte),
        }
    }
    bail!("unterminated string in executable trace")
}

fn array(line: &str, index: &mut usize) -> Result<Vec<String>> {
    ensure!(
        line[*index..].starts_with(", ["),
        "missing arguments or environment in executable trace"
    );
    *index += 3;
    let mut values = Vec::new();
    if line.as_bytes().get(*index) != Some(&b']') {
        loop {
            values.push(quoted(line, index)?);
            if line[*index..].starts_with(", ") {
                *index += 2;
            } else {
                break;
            }
        }
    }
    ensure!(
        line.as_bytes().get(*index) == Some(&b']'),
        "abbreviated executable trace"
    );
    *index += 1;
    Ok(values)
}

fn contains_native_payload(runner: &Runner, deb: &Deb) -> Result<bool> {
    let output = tempfile::tempdir()?;
    runner.output(
        Command::new("dpkg-deb")
            .arg("--extract")
            .arg(&deb.path)
            .arg(output.path()),
        false,
    )?;
    let mut paths = vec![output.path().to_owned()];
    while let Some(directory) = paths.pop() {
        runner.check()?;
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                paths.push(entry.path());
            } else if kind.is_file() {
                let mut header = [0; 8];
                let mut file = fs::File::open(entry.path())?;
                if file.metadata()?.len() >= 4 {
                    let count = file.metadata()?.len().min(8) as usize;
                    file.read_exact(&mut header[..count])?;
                    if header.starts_with(b"\x7fELF")
                        || header.starts_with(b"!<arch>\n")
                        || header.starts_with(b"!<thin>\n")
                        || header.starts_with(b"BC\xc0\xde")
                    {
                        return Ok(true);
                    }
                }
            }
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_automake_dependency_probe_by_its_scratch_paths() -> Result<()> {
        let probe = r#"execve("/usr/bin/gcc", ["gcc", "-MT", "sub/conftest.o", "-MD", "-MP", "-MF", "sub/conftest.TPo", "-c", "-o", "sub/conftest.o", "sub/conftest.c"], []) = 0"#;
        let mut call = exec_call(probe)?.context("probe execve")?;
        assert!(is_autoconf_probe(&call.arguments));
        call.arguments[6] = "production.d".to_owned();
        assert!(!is_autoconf_probe(&call.arguments));
        Ok(())
    }

    #[test]
    fn accepts_whitespace_after_make_rules_shebang() {
        assert!(make_rules_interpreter("#! /usr/bin/make -f"));
        assert!(make_rules_interpreter("#!/usr/bin/make -f"));
        assert!(!make_rules_interpreter("#!/usr/bin/make-other -f"));
        assert!(!make_rules_interpreter("#!/bin/sh"));
    }

    #[test]
    fn ignores_acl_assembly_probe_but_audits_real_assembly_outputs() {
        let native = Native {
            flag: Some("-march=native"),
            gcc_target: None,
            gcc_lto_wrapper: None,
            go_arch: "",
            go_level: None,
            env: BTreeMap::new(),
        };
        let check = |line: &str| native.verify_call(&exec_call(line).unwrap().unwrap(), true);
        assert!(check(r#"execve("/usr/bin/gcc", ["gcc", "-Werror", "-S", "conftest.c", "-o", "conftest.s"], []) = 0"#).is_none());
        let error = check(
            r#"execve("/usr/bin/gcc", ["gcc", "-S", "conftest.c", "-o", "installed.s"], []) = 0"#,
        )
        .unwrap()
        .unwrap_err();
        assert!(error.contains("conftest.c: expected -march=native, effective CPU flag: none"));
    }

    #[test]
    fn ignores_only_cargo_host_build_script_executables() -> Result<()> {
        let native = Native {
            flag: None,
            gcc_target: None,
            gcc_lto_wrapper: None,
            go_arch: "",
            go_level: None,
            env: BTreeMap::new(),
        };
        let log = r#"execve("/usr/bin/rustc", ["rustc", "--crate-name", "build_script_build", "--crate-type", "bin", "build.rs", "--out-dir", "/tmp/work/target/debug/build/pkg-id"], ["CARGO=/usr/bin/cargo"]) = 0"#;
        let mut call = exec_call(log)?.context("fixture execve")?;
        assert!(native.verify_call(&call, false).is_none());
        call.environment.clear();
        assert!(
            native
                .verify_call(&call, false)
                .is_some_and(|result| result.is_err())
        );
        Ok(())
    }

    #[test]
    fn accepts_only_response_files_spawned_by_the_gcc_lto_wrapper() -> Result<()> {
        let native = Native {
            flag: Some("-march=native"),
            gcc_target: Some("-march=znver5".into()),
            gcc_lto_wrapper: Some("/usr/lib/gcc/lto-wrapper".into()),
            go_arch: "GOAMD64",
            go_level: None,
            env: BTreeMap::new(),
        };
        let root = tempfile::tempdir()?;
        let write = |pid, text: &str| {
            fs::write(
                root.path().join(format!("exec.0.{pid}")),
                format!("{text}\n"),
            )
        };
        write(
            10,
            r#"execve("/usr/bin/g++", ["g++", "obj/btop.o", "-flto", "-march=native"], []) = 0"#,
        )?;
        write(
            11,
            r#"execve("/usr/lib/gcc/lto-wrapper", ["lto-wrapper"], []) = 0
<... vfork resumed>) = 12"#,
        )?;
        write(
            12,
            r#"execve("/usr/bin/g++", ["g++", "@/tmp/cc123"], []) = 0"#,
        )?;
        write(
            13,
            r#"execve("/usr/bin/g++", ["g++", "-c", "-xlto", "-fltrans", "-march=znver5"], []) = 0"#,
        )?;
        let runner = Runner::new(false);
        assert!(native.audit(&runner, root.path(), &[], false)?);
        write(
            11,
            r#"execve("/usr/bin/sh", ["sh"], []) = 0
vfork() = 12"#,
        )?;
        assert!(native.audit(&runner, root.path(), &[], false).is_err());
        Ok(())
    }

    #[test]
    fn audits_lto_links_and_the_cpu_selected_by_gcc_workers() {
        let native = Native {
            flag: Some("-march=native"),
            gcc_target: Some("-march=znver5".into()),
            gcc_lto_wrapper: None,
            go_arch: "GOAMD64",
            go_level: None,
            env: BTreeMap::new(),
        };
        let check = |line: &str| native.verify_call(&exec_call(line).unwrap().unwrap(), false);
        assert!(
            check(
                r#"execve("/usr/bin/g++", ["g++", "-o", "btop", "obj/btop.o", "-flto=8"], []) = 0"#
            )
            .unwrap()
            .unwrap_err()
            .contains("LTO link requires -march=native")
        );
        assert!(check(r#"execve("/usr/bin/g++", ["g++", "-o", "btop", "obj/btop.o", "-flto=8", "-march=native"], []) = 0"#).unwrap().is_ok());
        assert!(check(r#"execve("/usr/bin/g++", ["g++", "-o", "btop", "obj/btop.o", "-flto=8", "-fno-lto"], []) = 0"#).is_none());
        assert!(check(r#"execve("/usr/bin/g++", ["g++", "-xlto", "-c", "-fltrans", "-march=znver5", "-o", "out.o", "in.o"], []) = 0"#).unwrap().is_ok());
        assert!(check(r#"execve("/usr/bin/g++", ["g++", "-xlto", "-c", "-fltrans", "-march=znver5", "-march=x86-64", "-o", "out.o", "in.o"], []) = 0"#).unwrap().unwrap_err().contains("effective CPU flag: -march=x86-64"));
    }

    #[test]
    fn applies_lto_flags_only_to_detected_compiler_driver_linking() {
        assert!(makefile_lto_link(
            "OPTFLAGS := -O2 -flto=8\noutput: a.o\n\t@$(CXX) -o $@ $^ $(LDFLAGS) || exit 1\n"
        ));
        assert!(!makefile_lto_link(
            "OPTFLAGS := -flto\noutput: a.o\n\t$(LD) -o $@ $^ $(LDFLAGS)\n"
        ));
        assert!(!makefile_lto_link(
            "OPTFLAGS := -O2\noutput: a.o\n\t$(CXX) -o $@ $^ $(LDFLAGS)\n"
        ));
    }

    #[test]
    fn ignores_only_temporary_autoconf_compiler_probes() {
        let native = Native {
            flag: Some("-march=native"),
            gcc_target: Some("-march=znver5".into()),
            gcc_lto_wrapper: None,
            go_arch: "GOAMD64",
            go_level: None,
            env: BTreeMap::new(),
        };
        let check = |line: &str| exec_call(line).unwrap().unwrap();
        let probe = check(
            r#"execve("/usr/bin/gcc", ["gcc", "-c", "conftest.c", "-o", "conftest2.o"], []) = 0"#,
        );
        assert!(native.verify_call(&probe, true).is_none());
        assert!(native.verify_call(&probe, false).unwrap().is_err());
        for command in [
            r#"execve("/usr/bin/g++", ["g++", "-c", "-g", "-Wdate-time", "conftest.cpp"], []) = 0"#,
            r#"execve("/usr/bin/gcc", ["gcc", "-c", "conftest.c", "-o", "conftest2."], []) = 0"#,
            r#"execve("/usr/bin/gcc", ["gcc", "-Wl,-z,relro", "conftest.c"], []) = 0"#,
            r#"execve("/usr/bin/gcc", ["gcc", "-o", "conftest", "conftest.c"], []) = 0"#,
        ] {
            assert!(native.verify_call(&check(command), true).is_none());
        }
        for command in [
            r#"execve("/usr/bin/gcc", ["gcc", "-c", "conftest.c", "-o", "installed.o"], []) = 0"#,
            r#"execve("/usr/bin/g++", ["g++", "-c", "conftest.cpp", "-o", "installed.o"], []) = 0"#,
            r#"execve("/usr/bin/gcc", ["gcc", "-o", "installed", "conftest.c"], []) = 0"#,
        ] {
            assert!(native.verify_call(&check(command), true).unwrap().is_err());
        }
    }

    #[test]
    fn audits_real_argument_boundaries_and_last_options() {
        let native = Native {
            flag: Some("-march=native"),
            gcc_target: Some("-march=znver5".into()),
            gcc_lto_wrapper: None,
            go_arch: "GOAMD64",
            go_level: Some("v3"),
            env: BTreeMap::new(),
        };
        for (line, passes) in [
            (
                r#"execve("/usr/bin/gcc", ["gcc", "-march=native", "-c", "test.c"], ["HOME=/tmp"]) = 0"#,
                true,
            ),
            (
                r#"execve("/usr/bin/gcc", ["gcc", "-march=native", "-march=x86-64", "-c", "test.c"], []) = 0"#,
                false,
            ),
            (
                r#"execve("/usr/bin/gcc", ["gcc", "@resp", "-march=native"], []) = 0"#,
                false,
            ),
            (
                r#"execve("/usr/bin/rustc", ["rustc", "--crate-name", "foo", "-Ctarget-cpu=native", "--codegen=target-cpu=generic"], []) = 0"#,
                false,
            ),
            (
                r#"execve("/usr/lib/go/pkg/tool/linux_amd64/compile", ["compile", "-goversion", "go1.24"], ["GOAMD64=v3"]) = 0"#,
                true,
            ),
        ] {
            assert_eq!(
                native
                    .verify_call(&exec_call(line).unwrap().unwrap(), false)
                    .unwrap()
                    .is_ok(),
                passes
            );
        }
    }
}
