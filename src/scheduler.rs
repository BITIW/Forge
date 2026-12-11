use crate::{
    apt::{Apt, Change, Key},
    build::{
        self, Built, NativeTracer,
        dev_cache::{DevCache, is_dev},
    },
    report::Report,
    resolver::{Component, Plan},
    safety::Protected,
};
use anyhow::{Context, Result, ensure};
use std::{collections::BTreeMap, thread};

pub struct Capacity {
    workers: usize,
    jobs: usize,
}

impl Capacity {
    pub fn new(parallel: bool, cores: usize) -> Self {
        let cores = cores.max(1);
        let workers = if parallel { cores.min(4) } else { 1 };
        Self {
            workers,
            jobs: cores / workers,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Status {
    Pending,
    Installed,
    Failed,
}

pub struct BuildSettings {
    pub tracer: Option<NativeTracer>,
    pub capacity: Capacity,
    pub dev_cache: Option<DevCache>,
}

pub fn execute(
    apt: &Apt,
    plan: &Plan,
    manual: &[Key],
    settings: BuildSettings,
    report: &mut Report,
    protection: Option<&Protected>,
) -> Result<()> {
    let BuildSettings {
        tracer,
        capacity,
        dev_cache,
    } = settings;
    let tracer = tracer.as_ref();
    let groups = plan.components();
    let source_versions: BTreeMap<_, _> = plan
        .nodes
        .values()
        .flat_map(|node| &node.binaries)
        .map(|(key, binary)| (key, &binary.version))
        .collect();
    let mut statuses = vec![Status::Pending; groups.len()];
    for (index, group) in groups.iter().enumerate() {
        if let Some(failed) = group
            .sources
            .iter()
            .find(|source| plan.nodes[*source].error.is_some())
        {
            for source in &group.sources {
                let error = plan.nodes[source]
                    .error
                    .as_deref()
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("dependency failed: {failed}"));
                report.fail(&source.to_string(), &error);
            }
            statuses[index] = Status::Failed;
        }
    }
    let mut authorized = false;
    while statuses.contains(&Status::Pending) {
        // Propagate blocked components before launching workers. Each pass makes progress.
        for (index, group) in groups.iter().enumerate() {
            if statuses[index] != Status::Pending {
                continue;
            }
            if let Some(failure) = group
                .dependencies
                .iter()
                .find(|&&dependency| statuses[dependency] == Status::Failed)
            {
                let name = &groups[*failure].sources[0];
                mark_failed(
                    index,
                    &groups,
                    &mut statuses,
                    report,
                    &format!("dependency failed: {name}"),
                );
            } else if apt.runner.interrupted() {
                mark_failed(
                    index,
                    &groups,
                    &mut statuses,
                    report,
                    "interrupted by signal",
                );
            }
        }
        if !statuses.contains(&Status::Pending) {
            break;
        }
        let mut ready = Vec::new();
        for (index, group) in groups.iter().enumerate() {
            if statuses[index] != Status::Pending
                || !group
                    .dependencies
                    .iter()
                    .all(|&dependency| statuses[dependency] == Status::Installed)
            {
                continue;
            }
            let preparation = (|| -> Result<Vec<Option<Built>>> {
                let mut prepared = Vec::new();
                for source in &group.sources {
                    let node = &plan.nodes[source];
                    let mut runtime = Vec::new();
                    for key in &node.binary_runtime {
                        runtime.extend(apt.runtime_plan(&node.binaries[key])?);
                    }
                    runtime.retain(|change| {
                        !group.sources.iter().any(|member| {
                            plan.nodes[member]
                                .binaries
                                .get(&change.package)
                                .is_some_and(|binary| binary.version == change.version)
                        })
                    });
                    runtime.sort();
                    runtime.dedup();
                    if !runtime.is_empty() {
                        check_build_dependencies(apt, protection, &source_versions, &runtime)?;
                        report.event(
                            &source.to_string(),
                            &format!(
                                "binary runtime prerequisites: {}",
                                runtime
                                    .iter()
                                    .map(|change| format!("{}={}", change.package, change.version))
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            ),
                        );
                        if !authorized {
                            apt.authorize()?;
                            authorized = true;
                        }
                        apt.install_build_dependencies(&runtime)?;
                    }
                    let cached = if let Some(cache) = &dev_cache {
                        cache.lookup(apt, node)?
                    } else {
                        None
                    };
                    if cached.is_some() {
                        report.event(&source.to_string(), "using cached development DEBs");
                    } else {
                        let changes = apt.build_plan(source, node.build_scope())?;
                        if !changes.is_empty() {
                            check_build_dependencies(apt, protection, &source_versions, &changes)?;
                            report.event(
                                &source.to_string(),
                                &format!(
                                    "binary build dependencies: {}",
                                    changes
                                        .iter()
                                        .map(|change| format!(
                                            "{}={}",
                                            change.package, change.version
                                        ))
                                        .collect::<Vec<_>>()
                                        .join(", ")
                                ),
                            );
                        }
                        if !changes.is_empty() {
                            if !authorized {
                                apt.authorize()?;
                                authorized = true;
                            }
                            apt.install_build_dependencies(&changes)?;
                        }
                    }
                    prepared.push(cached);
                }
                if !authorized {
                    apt.authorize()?;
                    authorized = true;
                }
                Ok(prepared)
            })();
            match preparation {
                Ok(prepared) => ready.push((index, prepared)),
                Err(error) => mark_failed(
                    index,
                    &groups,
                    &mut statuses,
                    report,
                    &format!("build dependency preparation failed: {error:#}"),
                ),
            }
            if ready.len() == capacity.workers {
                break;
            }
        }
        if ready.is_empty() {
            // A failed component may have blocked components visited earlier in this pass.
            ensure!(
                groups
                    .iter()
                    .enumerate()
                    .any(|(index, group)| statuses[index] == Status::Pending
                        && group
                            .dependencies
                            .iter()
                            .any(|&dependency| statuses[dependency] == Status::Failed))
                    || !statuses.contains(&Status::Pending),
                "dependency graph has pending components with no runnable work"
            );
            continue;
        }
        let results = thread::scope(|scope| {
            let tasks: Vec<_> = ready
                .into_iter()
                .map(|(index, prepared)| {
                    let group = &groups[index];
                    for (source, cached) in group.sources.iter().zip(&prepared) {
                        if cached.is_none() {
                            eprintln!("[FORGE] building {source}");
                        }
                    }
                    (
                        index,
                        scope.spawn(move || -> Result<Vec<Built>> {
                            group
                                .sources
                                .iter()
                                .zip(prepared)
                                .map(|(source, cached)| {
                                    if let Some(built) = cached {
                                        return Ok(built);
                                    }
                                    build::build(
                                        apt,
                                        source,
                                        &plan.nodes[source],
                                        tracer,
                                        capacity.jobs,
                                    )
                                    .with_context(|| format!("build {source}"))
                                })
                                .collect()
                        }),
                    )
                })
                .collect();
            tasks
                .into_iter()
                .map(|(index, task)| {
                    (
                        index,
                        task.join()
                            .unwrap_or_else(|_| Err(anyhow::anyhow!("build worker panicked"))),
                    )
                })
                .collect::<Vec<_>>()
        });
        for (index, result) in results {
            let installation = result.and_then(|built| {
                let group = &groups[index];
                let debs: Vec<_> = built
                    .iter()
                    .flat_map(|build| build.debs.iter().cloned())
                    .collect();
                if let Some(cache) = &dev_cache {
                    for build in built.iter().filter(|build| !build.cached) {
                        for deb in build.debs.iter().filter(|deb| is_dev(&deb.binary)) {
                            let spec = deb.binary.spec();
                            if let Err(error) =
                                apt.runner
                                    .progress
                                    .phase(&spec, "Save development DEB", || {
                                        cache.store(deb, build.native_applied)
                                    })
                            {
                                report.fail(
                                    &spec,
                                    &format!("could not save development DEB: {error:#}"),
                                );
                            }
                        }
                    }
                }
                let mut manual = manual.to_vec();
                if dev_cache.is_some() {
                    manual.extend(
                        debs.iter()
                            .filter(|deb| is_dev(&deb.binary))
                            .map(|deb| deb.binary.key.clone()),
                    );
                }
                apt.install_local(&debs, &manual)
                    .context("local installation failed")?;
                for (source, build) in group.sources.iter().zip(built) {
                    let packages = build
                        .debs
                        .iter()
                        .map(|deb| deb.binary.spec())
                        .collect::<Vec<_>>()
                        .join(", ");
                    let detail = match (build.cached, build.native_applied) {
                        (true, _) => "installed from development DEB cache",
                        (false, Some(true)) => "installed with verified native compilation",
                        (false, Some(false)) => "installed; native compilation not applicable",
                        (false, None) => "installed from source",
                    };
                    report.success(&source.to_string(), &format!("{detail}: {packages}"));
                }
                Ok(())
            });
            match installation {
                Ok(()) => statuses[index] = Status::Installed,
                Err(error) => {
                    mark_failed(index, &groups, &mut statuses, report, &format!("{error:#}"))
                }
            }
        }
    }
    Ok(())
}

fn mark_failed(
    index: usize,
    groups: &[Component],
    statuses: &mut [Status],
    report: &mut Report,
    reason: &str,
) {
    statuses[index] = Status::Failed;
    for source in &groups[index].sources {
        report.fail(&source.to_string(), reason);
    }
}

fn check_build_dependencies(
    apt: &Apt,
    protection: Option<&Protected>,
    source_versions: &BTreeMap<&Key, &String>,
    changes: &[Change],
) -> Result<()> {
    let installed = protection.map(|_| apt.installed()).transpose()?;
    for change in changes {
        if let Some(version) = source_versions.get(&change.package) {
            ensure!(
                **version == change.version,
                "build dependency {}={} conflicts with planned source build version {version}",
                change.package,
                change.version
            );
        }
        if let Some(protected) = protection
            && let Some(current) = installed
                .as_ref()
                .and_then(|packages| packages.get(&change.package))
        {
            // Installing an absent, official build dependency cannot replace a
            // protected installed package. APT still forbids any removal.
            let candidate = apt.binary(&change.package, &change.version)?;
            ensure!(
                !protected.includes(current) && !protected.includes(&candidate),
                "build dependency would replace an installed protected package: {} ({} -> {})",
                change.package,
                current.version,
                change.version
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allocates_at_least_one_thread_per_worker() {
        for (cores, workers, jobs) in [
            (1, 1, 1),
            (2, 2, 1),
            (3, 3, 1),
            (4, 4, 1),
            (8, 4, 2),
            (16, 4, 4),
            (32, 4, 8),
        ] {
            let capacity = Capacity::new(true, cores);
            assert_eq!((capacity.workers, capacity.jobs), (workers, jobs));
        }
        assert_eq!(Capacity::new(false, 8).workers, 1);
    }
}
