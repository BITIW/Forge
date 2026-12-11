use crate::{
    apt::{Apt, Binary, BuildScope, Change, Key, Source},
    safety::Protected,
};
use anyhow::{Result, ensure};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

#[derive(Default)]
pub struct Node {
    pub binaries: BTreeMap<Key, Binary>,
    pub dependencies: BTreeSet<Source>,
    pub error: Option<String>,
    pub explicit: bool,
    pub binary_runtime: BTreeSet<Key>,
}

impl Node {
    pub fn build_scope(&self) -> BuildScope {
        let arch = self
            .binaries
            .values()
            .any(|binary| binary.architecture != "all");
        let independent = self
            .binaries
            .values()
            .any(|binary| binary.architecture == "all");
        match (arch, independent) {
            (true, false) => BuildScope::Architecture,
            (false, true) => BuildScope::Independent,
            _ => BuildScope::Both,
        }
    }
}

enum DependencyOrigin<'a> {
    Runtime(&'a Key),
    Development,
}

#[derive(Default)]
pub struct Plan {
    pub nodes: BTreeMap<Source, Node>,
}

impl Plan {
    pub fn resolve(
        apt: &Apt,
        roots: Vec<Binary>,
        protection: Option<&Protected>,
        dev: bool,
    ) -> Self {
        let mut plan = Self::default();
        let mut pending = VecDeque::new();
        let mut versions: BTreeMap<Key, (String, Source)> = BTreeMap::new();
        let root_sources: BTreeSet<_> = roots.iter().map(|root| root.source.clone()).collect();
        for root in roots {
            plan.nodes.entry(root.source.clone()).or_default().explicit = true;
            plan.add(root, &mut versions, &mut pending);
        }
        let mut sources_checked = BTreeSet::new();
        plan.resolve_runtime(
            apt,
            protection,
            &mut versions,
            &mut pending,
            &mut sources_checked,
            false,
        );
        if dev {
            for source in root_sources {
                let node = &plan.nodes[&source];
                if node.error.is_some() {
                    continue;
                }
                match apt.dev_build_plan(&source, node.build_scope()) {
                    Ok(changes) => plan.add_dependencies(
                        apt,
                        &source,
                        changes,
                        &mut versions,
                        &mut pending,
                        DependencyOrigin::Development,
                    ),
                    Err(error) => plan.fail(
                        &source,
                        format!("development dependency planning failed: {error:#}"),
                    ),
                }
            }
            plan.resolve_runtime(
                apt,
                protection,
                &mut versions,
                &mut pending,
                &mut sources_checked,
                true,
            );
        }
        plan
    }

    fn resolve_runtime(
        &mut self,
        apt: &Apt,
        protection: Option<&Protected>,
        versions: &mut BTreeMap<Key, (String, Source)>,
        pending: &mut VecDeque<Binary>,
        sources_checked: &mut BTreeSet<Source>,
        use_binary_runtime: bool,
    ) {
        while let Some(binary) = pending.pop_front() {
            let source = &binary.source;
            let visit = || -> Result<Vec<Change>> {
                apt.runner.check()?;
                ensure!(
                    binary.key.arch == apt.arch,
                    "foreign architecture {} is not supported",
                    binary.key.arch
                );
                ensure!(
                    !protection.is_some_and(|policy| policy.includes(&binary)),
                    "excluded by critical package policy: {}",
                    binary.key
                );
                if sources_checked.insert(source.clone()) {
                    apt.source_exists(source)?;
                }
                apt.runtime_plan(&binary)
            };
            let mut visit = visit;
            match visit() {
                Ok(mut changes) => {
                    changes.retain(|change| {
                        change.package != binary.key || change.version != binary.version
                    });
                    if use_binary_runtime || binary.is_cargo_registry_package() {
                        self.nodes
                            .get_mut(source)
                            .unwrap()
                            .binary_runtime
                            .insert(binary.key.clone());
                        // Connect to source builds already selected for this run. Other
                        // prerequisites of an optional dev target come from APT binaries.
                        changes.retain(|change| versions.contains_key(&change.package));
                    }
                    self.add_dependencies(
                        apt,
                        source,
                        changes,
                        versions,
                        pending,
                        DependencyOrigin::Runtime(&binary.key),
                    );
                }
                Err(error) => self.fail(source, format!("{error:#}")),
            }
        }
    }

    fn add_dependencies(
        &mut self,
        apt: &Apt,
        source: &Source,
        changes: Vec<Change>,
        versions: &mut BTreeMap<Key, (String, Source)>,
        pending: &mut VecDeque<Binary>,
        origin: DependencyOrigin<'_>,
    ) {
        for change in changes {
            // Reuse already selected package metadata when APT repeats a dependency.
            if let Some((version, dependency)) = versions.get(&change.package)
                && version == &change.version
            {
                if dependency != source {
                    self.nodes
                        .get_mut(source)
                        .unwrap()
                        .dependencies
                        .insert(dependency.clone());
                }
                continue;
            }
            match apt.binary(&change.package, &change.version) {
                Ok(dependency)
                    if dependency.is_cargo_registry_package()
                        && !versions.contains_key(&change.package) =>
                {
                    apt.runner.progress.log(
                        source,
                        format_args!(
                            "Use APT package {} as Cargo registry input",
                            dependency.spec()
                        ),
                    );
                    if let DependencyOrigin::Runtime(key) = &origin {
                        self.nodes
                            .get_mut(source)
                            .unwrap()
                            .binary_runtime
                            .insert((*key).clone());
                    }
                }
                Ok(dependency) => {
                    if &dependency.source != source {
                        self.nodes
                            .get_mut(source)
                            .unwrap()
                            .dependencies
                            .insert(dependency.source.clone());
                    }
                    self.add(dependency, versions, pending);
                }
                Err(error) => self.fail(
                    source,
                    format!(
                        "dependency {} could not be resolved: {error:#}",
                        change.package
                    ),
                ),
            }
        }
    }

    fn add(
        &mut self,
        binary: Binary,
        versions: &mut BTreeMap<Key, (String, Source)>,
        pending: &mut VecDeque<Binary>,
    ) {
        let source = binary.source.clone();
        let key = binary.key.clone();
        let node = self.nodes.entry(source.clone()).or_default();
        if let Some((version, previous)) = versions.get(&key) {
            if version != &binary.version {
                let reason = format!(
                    "APT selected incompatible versions for {key}: {version} and {}",
                    binary.version
                );
                self.fail(&source, reason.clone());
                self.fail(previous, reason);
            }
            return;
        }
        versions.insert(key.clone(), (binary.version.clone(), source));
        node.binaries.insert(key, binary.clone());
        pending.push_back(binary);
    }

    fn fail(&mut self, source: &Source, reason: String) {
        self.nodes
            .get_mut(source)
            .unwrap()
            .error
            .get_or_insert(reason);
    }

    pub fn components(&self) -> Vec<Component> {
        let mut reverse = BTreeMap::<&Source, Vec<&Source>>::new();
        for (source, node) in &self.nodes {
            for dependency in &node.dependencies {
                reverse.entry(dependency).or_default().push(source);
            }
        }
        let mut seen = BTreeSet::new();
        let mut finished = Vec::new();
        for root in self.nodes.keys() {
            let mut stack = vec![(root, false)];
            while let Some((source, returning)) = stack.pop() {
                if returning {
                    finished.push(source);
                } else if seen.insert(source) {
                    stack.push((source, true));
                    stack.extend(
                        self.nodes[source]
                            .dependencies
                            .iter()
                            .map(|dependency| (dependency, false)),
                    );
                }
            }
        }
        let mut owner = BTreeMap::new();
        let mut components = Vec::new();
        for root in finished.into_iter().rev() {
            let group = components.len();
            let mut stack = vec![root];
            let mut sources = Vec::new();
            while let Some(source) = stack.pop() {
                if let std::collections::btree_map::Entry::Vacant(entry) = owner.entry(source) {
                    entry.insert(group);
                    sources.push(source.clone());
                    stack.extend(reverse.get(source).into_iter().flatten().copied());
                }
            }
            if !sources.is_empty() {
                sources.sort();
                components.push(Component {
                    sources,
                    dependencies: BTreeSet::new(),
                });
            }
        }
        for (index, group) in components.iter_mut().enumerate() {
            group.dependencies = group
                .sources
                .iter()
                .flat_map(|source| &self.nodes[source].dependencies)
                .map(|source| owner[source])
                .filter(|owner| *owner != index)
                .collect();
        }
        components
    }
}

pub struct Component {
    pub sources: Vec<Source>,
    pub dependencies: BTreeSet<usize>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_prerequisites_and_condenses_cycles() {
        let source = |name| crate::apt::source_spec(name, name, "1").unwrap();
        let [a, b, c, d] = ["aa", "bb", "cc", "dd"].map(source);
        let mut plan = Plan::default();
        for (pkg, deps) in [
            (&a, vec![b.clone()]),
            (&b, vec![a.clone(), c.clone()]),
            (&c, vec![]),
            (&d, vec![]),
        ] {
            plan.nodes
                .entry(pkg.clone())
                .or_default()
                .dependencies
                .extend(deps);
        }
        let groups = plan.components();
        let members = [a, b];
        let cycle = groups
            .iter()
            .find(|group| group.sources == members)
            .unwrap();
        let prerequisite = *cycle.dependencies.iter().next().unwrap();
        assert_eq!(groups[prerequisite].sources, [c]);
        assert_eq!(groups.len(), 3);
    }
}
