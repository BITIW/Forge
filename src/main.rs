mod apt;
mod build;
mod cli;
mod process;
mod progress;
mod report;
mod resolver;
mod safety;
mod scheduler;

use anyhow::{Context, Result, bail, ensure};
use apt::{Apt, Binary, Key};
use cli::{Action, Cli};
use process::Runner;
use report::Report;
use resolver::Plan;
use safety::Protected;
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{self, IsTerminal, Write},
    process::ExitCode,
};

fn main() -> ExitCode {
    let cli = Cli::parse_checked();
    let runner = Runner::new(cli.verbose);
    let result = runner
        .register_signals()
        .and_then(|()| run(cli, runner.clone()));
    match result {
        Ok(_) | Err(_) if runner.interrupted() => ExitCode::from(130),
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(error) => {
            eprintln!("[FORGE] {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli, runner: Runner) -> Result<bool> {
    // Packaging rules execute as the caller, even before compilation can begin.
    ensure!(
        unsafe { libc::geteuid() } != 0,
        "run Forge as an unprivileged user; Forge invokes sudo for APT transactions"
    );
    let progress = runner.progress;
    let apt = progress.phase("APT", "Detect host architecture", || Apt::new(runner))?;
    progress.log("APT", format_args!("Host architecture: {}", apt.arch));
    let mut report = Report::new()?;
    if let Some(Action::Remove { package }) = cli.command {
        let key = Key::parse(&package, &apt.arch)?;
        ensure!(
            progress
                .phase(&key, "Find installed package", || apt.installed())?
                .contains_key(&key),
            "package is not installed: {key}"
        );
        apt.authorize()?;
        match progress.phase(&key, "Remove package", || apt.remove(&key)) {
            Ok(()) => report.success(&key.to_string(), "removed through DPKG"),
            Err(error) => report.fail(&key.to_string(), &format!("removal failed: {error:#}")),
        }
        return Ok(report.finish());
    }
    progress.phase("APT", "Check source indexes", || apt.verify_sources())?;
    let installed = progress.phase("DPKG", "Read installed packages", || apt.installed())?;
    let mut protection = None;
    let mut roots = Vec::new();
    let mut manual = Vec::new();
    if let Some(package) = cli.rebuild {
        let key = Key::parse(&package, &apt.arch)?;
        roots.push(
            installed
                .get(&key)
                .with_context(|| format!("package is not installed: {key}"))?
                .clone(),
        );
    } else if cli.all {
        let protected = Protected::from_installed(&installed);
        for package in installed
            .values()
            .filter(|package| safety::library(package))
        {
            if protected.includes(package) || package.key.arch != apt.arch {
                report.skip(
                    &package.key.to_string(),
                    "excluded by critical package or host architecture policy",
                );
            } else {
                roots.push(package.clone());
            }
        }
        protection = Some(protected);
    } else {
        match cli.command {
            Some(Action::Install { packages }) => {
                let mut requested = BTreeSet::new();
                let mut selected = BTreeSet::new();
                for package in packages {
                    apt.runner.check()?;
                    let result = Key::parse(&package, &apt.arch).and_then(|key| {
                        if !requested.insert(key.clone()) {
                            return Ok(None);
                        }
                        install_target(&apt, &key, &installed).map(Some)
                    });
                    match result {
                        Ok(Some(target)) => {
                            if selected.insert(target.key.clone()) {
                                manual.push(target.key.clone());
                                roots.push(target);
                            }
                        }
                        Ok(None) => {}
                        Err(error) => report.fail(
                            &package,
                            &format!("could not resolve install target: {error:#}"),
                        ),
                    }
                }
            }
            Some(Action::Upgrade) => {
                for change in
                    progress.phase("APT", "Find package upgrades", || apt.upgrade_plan())?
                {
                    match apt.binary(&change.package, &change.version) {
                        Ok(binary) => roots.push(binary),
                        Err(error) => report.fail(
                            &change.package.to_string(),
                            &format!("upgrade metadata unavailable: {error:#}"),
                        ),
                    }
                }
            }
            _ => bail!("missing action"),
        }
    }
    let plan = progress.phase("APT", "Build dependency graph", || {
        Ok(Plan::resolve(&apt, roots, protection.as_ref(), cli.dev))
    })?;
    let native = cli.native || cli.all;
    if cli.all {
        let count = plan
            .nodes
            .values()
            .filter(|node| node.error.is_none())
            .count();
        println!(
            "[FORGE] Native rebuild plan for {} source packages ({count} individually eligible)",
            plan.nodes.len()
        );
        for (source, node) in &plan.nodes {
            let binaries = node
                .binaries
                .keys()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            if let Some(error) = &node.error {
                println!("  {source} ({binaries}): {error}");
            } else {
                println!("  {source} ({binaries})");
            }
        }
        if count > 0 && !confirm()? {
            for (source, node) in &plan.nodes {
                if let Some(error) = &node.error {
                    report.fail(&source.to_string(), error);
                } else {
                    report.skip(&source.to_string(), "cancelled by user");
                }
            }
            return Ok(report.finish());
        }
    }
    let cores = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
    if let Err(error) = scheduler::execute(
        &apt,
        &plan,
        &manual,
        scheduler::BuildSettings {
            tracer: (native && plan.nodes.values().any(|node| node.error.is_none()))
                .then(|| build::NativeTracer::prepare(&apt))
                .transpose()?,
            capacity: scheduler::Capacity::new(cli.parallel, cores),
            dev_cache: cli
                .dev
                .then(|| build::dev_cache::DevCache::new(&apt.arch, native))
                .transpose()?,
        },
        &mut report,
        protection.as_ref(),
    ) {
        report.fail("scheduler", &format!("{error:#}"));
    }
    Ok(report.finish())
}

fn install_target(apt: &Apt, key: &Key, installed: &BTreeMap<Key, Binary>) -> Result<Binary> {
    let progress = apt.runner.progress;
    let primary = match progress.phase(key, "Find APT candidate", || apt.candidate(key)) {
        Ok(candidate) => return Ok(candidate),
        Err(error) => error,
    };
    let changes = progress
        .phase(key, "Find virtual provider", || apt.virtual_plan(key))
        .with_context(|| format!("{primary:#}"))?;
    let mut providers: Vec<Binary> = changes
        .iter()
        .map(|change| apt.binary(&change.package, &change.version))
        .collect::<Result<_>>()?;
    providers.extend(
        installed
            .values()
            .filter(|binary| provides(binary, key))
            .cloned(),
    );
    providers.retain(|binary| provides(binary, key));
    providers.sort_by_key(|binary| binary.key.clone());
    providers.dedup_by(|a, b| a.key == b.key);
    ensure!(
        providers.len() == 1,
        "APT did not select a unique provider for {key}; specify a concrete binary package"
    );
    Ok(providers.remove(0))
}

fn provides(binary: &Binary, key: &Key) -> bool {
    binary.key.arch == key.arch
        && binary
            .provides
            .split(',')
            .filter_map(|provide| provide.split_ascii_whitespace().next())
            .any(|name| name == key.name)
}

fn confirm() -> Result<bool> {
    ensure!(
        io::stdin().is_terminal() && io::stdout().is_terminal(),
        "--all requires an interactive terminal for confirmation"
    );
    print!("Start native rebuild? [y/N] ");
    io::stdout().flush()?;
    let mut answer = String::new();
    io::stdin().read_line(&mut answer)?;
    Ok(matches!(answer.trim(), "y" | "Y" | "yes" | "YES"))
}
