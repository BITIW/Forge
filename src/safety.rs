use crate::apt::{Binary, Key};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

#[derive(Default)]
pub struct Protected {
    names: BTreeSet<String>,
    sources: BTreeSet<String>,
}

impl Protected {
    pub fn from_installed(packages: &BTreeMap<Key, Binary>) -> Self {
        let mut policy = Self::default();
        let mut providers: BTreeMap<&str, Vec<&Binary>> = BTreeMap::new();
        let mut roots = VecDeque::new();
        for package in packages.values() {
            providers
                .entry(&package.key.name)
                .or_default()
                .push(package);
            for name in relationship_names(&package.provides) {
                providers.entry(name).or_default().push(package);
            }
            if package.protected
                || matches!(package.priority.as_str(), "required" | "important")
                || infrastructure(package)
            {
                roots.push_back(package);
            }
        }
        let mut visited = BTreeSet::new();
        while let Some(package) = roots.pop_front() {
            if !visited.insert(&package.key) {
                continue;
            }
            policy.names.insert(package.key.name.clone());
            policy.sources.insert(package.source.name.clone());
            for name in relationship_names(&package.depends) {
                policy.names.insert(name.to_owned());
                roots.extend(providers.get(name).into_iter().flatten().copied());
            }
        }
        policy
    }

    pub fn includes(&self, package: &Binary) -> bool {
        package.protected
            || matches!(package.priority.as_str(), "required" | "important")
            || infrastructure(package)
            || self.names.contains(&package.key.name)
            || self.sources.contains(&package.source.name)
    }
}

pub fn library(package: &Binary) -> bool {
    matches!(package.section.as_str(), "libs" | "oldlibs" | "libdevel")
}

fn infrastructure(package: &Binary) -> bool {
    let name = package.key.name.as_str();
    matches!(
        package.section.as_str(),
        "kernel" | "boot" | "debian-installer"
    ) || matches!(
        package.source.name.as_str(),
        "apt"
            | "dpkg"
            | "glibc"
            | "systemd"
            | "util-linux"
            | "initramfs-tools"
            | "dracut"
            | "shim"
            | "grub2"
            | "sudo"
            | "polkitd"
            | "pam"
            | "cryptsetup"
            | "linux"
    ) || name.starts_with("linux-image")
        || name.starts_with("grub-")
}

fn relationship_names(value: &str) -> impl Iterator<Item = &str> {
    value.split([',', '|']).filter_map(|part| {
        let name = part
            .trim_start()
            .split(|c: char| c.is_ascii_whitespace() || c == ':' || c == '(')
            .next()?;
        (!name.is_empty()).then_some(name)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bin(name: &str, source: &str, depends: &str, provides: &str) -> Binary {
        Binary {
            key: Key::parse(name, "amd64").unwrap(),
            source: crate::apt::source_spec(source, name, "1").unwrap(),
            version: "1".into(),
            architecture: "amd64".into(),
            section: "libs".into(),
            priority: "optional".into(),
            protected: false,
            depends: depends.into(),
            provides: provides.into(),
        }
    }

    #[test]
    fn protects_providers_transitive_alternatives_and_sibling_sources() {
        let packages = [
            bin("apt", "apt", "virtual-api:any (>= 1) | libfallback", ""),
            bin("libimpl", "libsrc", "libinner", "virtual-api (= 1)"),
            bin("libfallback", "fallback", "", ""),
            bin("libinner", "inner", "", ""),
            bin("libimpl-dev", "libsrc", "", ""),
            bin("libother", "other", "", ""),
        ];
        let map = packages
            .iter()
            .map(|pkg| (pkg.key.clone(), pkg.clone()))
            .collect();
        let policy = Protected::from_installed(&map);
        assert!(packages[..5].iter().all(|pkg| policy.includes(pkg)));
        assert!(!policy.includes(&packages[5]));
    }
}
