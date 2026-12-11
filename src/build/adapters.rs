use std::{collections::BTreeMap, fs, path::Path};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Adapter {
    Make,
    Cmake,
    Meson,
    Autotools,
    Ninja,
    Cargo,
    Go,
    Node,
}

const ADAPTERS: &[Adapter] = &[
    Adapter::Make,
    Adapter::Cmake,
    Adapter::Meson,
    Adapter::Autotools,
    Adapter::Ninja,
    Adapter::Cargo,
    Adapter::Go,
    Adapter::Node,
];

impl Adapter {
    fn markers(self) -> &'static [&'static str] {
        match self {
            Self::Make => &["Makefile", "makefile", "GNUmakefile", "dh_auto_build"],
            Self::Cmake => &["CMakeLists.txt", "cmake"],
            Self::Meson => &["meson.build", "meson"],
            Self::Autotools => &[
                "configure.ac",
                "configure.in",
                "configure",
                "autoconf",
                "autoreconf",
            ],
            Self::Ninja => &["build.ninja", "ninja"],
            Self::Cargo => &["Cargo.toml", "dh-cargo", "cargo"],
            Self::Go => &["go.mod", "go.work", "dh-golang", "golang"],
            Self::Node => &[
                "package.json",
                "binding.gyp",
                "node-gyp",
                "dh-sequence-nodejs",
            ],
        }
    }

    pub fn configure(self, env: &mut BTreeMap<String, String>, jobs: usize) {
        let setting = match self {
            Self::Cmake => ("CMAKE_BUILD_PARALLEL_LEVEL", jobs.to_string()),
            Self::Cargo => ("CARGO_BUILD_JOBS", jobs.to_string()),
            Self::Go => ("GOMAXPROCS", jobs.to_string()),
            Self::Node => ("JOBS", jobs.to_string()),
            Self::Make | Self::Autotools | Self::Meson | Self::Ninja => return,
        };
        env.insert(setting.0.to_owned(), setting.1);
    }
}

pub fn uses_debian_cargo(tree: &Path) -> bool {
    let rules = fs::read_to_string(tree.join("debian/rules")).unwrap_or_default();
    let control = fs::read_to_string(tree.join("debian/control")).unwrap_or_default();
    rules.contains("--buildsystem cargo")
        || rules.contains("--buildsystem=cargo")
        || control
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '-')
            .any(|word| matches!(word, "dh-cargo" | "dh-sequence-cargo"))
}

pub fn detect(tree: &Path) -> Vec<Adapter> {
    let packaging = ["debian/rules", "debian/control"]
        .into_iter()
        .filter_map(|path| fs::read_to_string(tree.join(path)).ok())
        .collect::<Vec<_>>()
        .join("\n");
    let words: Vec<_> = packaging
        .split(|c: char| !c.is_ascii_alphanumeric() && !".-_".contains(c))
        .collect();
    let mut directories = vec![(tree.to_owned(), 0)];
    let mut found = Vec::new();
    while let Some((directory, depth)) = directories.pop() {
        let Ok(entries) = fs::read_dir(directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir()
                && depth < 3
                && !matches!(
                    entry.file_name().to_str(),
                    Some(".git" | ".pc" | "vendor" | "node_modules" | "target")
                )
            {
                directories.push((entry.path(), depth + 1));
            }
            for adapter in ADAPTERS {
                if !found.contains(adapter)
                    && adapter
                        .markers()
                        .iter()
                        .any(|marker| entry.file_name() == *marker || words.contains(marker))
                {
                    found.push(*adapter);
                }
            }
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_mixed_builds() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("component")).unwrap();
        for marker in [
            "CMakeLists.txt",
            "component/Cargo.toml",
            "component/binding.gyp",
            "build.ninja",
        ] {
            fs::write(root.path().join(marker), "").unwrap();
        }
        let adapters = detect(root.path());
        for adapter in [
            Adapter::Cmake,
            Adapter::Cargo,
            Adapter::Node,
            Adapter::Ninja,
        ] {
            assert!(adapters.contains(&adapter));
        }
    }
}
