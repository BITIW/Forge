use super::Change;
use anyhow::{Context, Result, ensure};
use std::{collections::BTreeMap, fmt};

pub type Record = BTreeMap<String, String>;

pub fn parse_deb822(input: &str) -> Vec<Record> {
    let mut records = Vec::new();
    let mut record = Record::new();
    let mut field = String::new();
    for line in input.lines().chain(std::iter::once("")) {
        if line.is_empty() {
            if !record.is_empty() {
                records.push(std::mem::take(&mut record));
                field.clear();
            }
        } else if line.starts_with([' ', '\t']) {
            if let Some(value) = record.get_mut(&field) {
                value.push(' ');
                value.push_str(line.trim());
            }
        } else if let Some((name, value)) = line.split_once(':') {
            field = name.to_owned();
            record.insert(field.clone(), value.trim().to_owned());
        }
    }
    records
}

pub fn valid_name(input: &str) -> bool {
    input
        .starts_with(|character: char| character.is_ascii_lowercase() || character.is_ascii_digit())
        && input.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"+.-".contains(&byte)
        })
}

fn valid_version(input: &str) -> bool {
    input.starts_with(|character: char| character.is_ascii_digit())
        && input
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b".+:~-".contains(&byte))
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct Key {
    pub name: String,
    pub arch: String,
}

impl Key {
    pub fn parse(input: &str, host: &str) -> Result<Self> {
        let (name, arch) = input.split_once(':').unwrap_or((input, host));
        let arch = if matches!(arch, "all" | "native") {
            host
        } else {
            arch
        };
        ensure!(
            valid_name(name) && valid_name(arch),
            "invalid package name: {input}"
        );
        Ok(Self {
            name: name.to_owned(),
            arch: arch.to_owned(),
        })
    }
}

impl fmt::Display for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.name, self.arch)
    }
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct Source {
    pub name: String,
    pub version: String,
}

impl fmt::Display for Source {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}={}", self.name, self.version)
    }
}

pub fn source_spec(input: &str, binary_name: &str, binary_version: &str) -> Result<Source> {
    let (name, explicit_version) = input.split_once(' ').unwrap_or((input, ""));
    let name = if name.is_empty() { binary_name } else { name };
    let version = if explicit_version.is_empty() {
        binary_version
    } else {
        explicit_version
            .strip_prefix('(')
            .and_then(|s| s.strip_suffix(')'))
            .context("invalid Source field")?
    };
    ensure!(
        valid_name(name) && valid_version(version),
        "invalid source package identity: {name}={version}"
    );
    Ok(Source {
        name: name.to_owned(),
        version: version.to_owned(),
    })
}

#[derive(Clone, Debug)]
pub struct Binary {
    pub key: Key,
    pub source: Source,
    pub version: String,
    pub architecture: String,
    pub section: String,
    pub priority: String,
    pub protected: bool,
    pub depends: String,
    pub provides: String,
}

impl Binary {
    pub(super) fn parse(record: &Record, host: &str) -> Result<Self> {
        let get = |field: &str| record.get(field).map_or("", String::as_str);
        let name = get("Package");
        let architecture = get("Architecture");
        let version = get("Version");
        ensure!(
            valid_name(name) && valid_name(architecture) && valid_version(version),
            "invalid binary package identity: {name}:{architecture}={version}"
        );
        Ok(Self {
            key: Key::parse(&format!("{name}:{architecture}"), host)?,
            source: source_spec(get("Source"), name, version)?,
            version: version.to_owned(),
            architecture: architecture.to_owned(),
            section: get("Section")
                .rsplit('/')
                .next()
                .unwrap_or_default()
                .to_owned(),
            priority: get("Priority").to_owned(),
            protected: get("Essential") == "yes" || get("Protected") == "yes",
            depends: format!("{}, {}", get("Pre-Depends"), get("Depends")),
            provides: get("Provides").to_owned(),
        })
    }

    pub fn is_cargo_registry_package(&self) -> bool {
        self.section == "rust"
            && self.key.name.starts_with("librust-")
            && self.key.name.ends_with("-dev")
    }

    pub fn spec(&self) -> String {
        format!("{}={}", self.key, self.version)
    }
}

pub fn parse_simulation(text: &str, host: &str) -> Result<Vec<Change>> {
    let removed = removals(text, host)?;
    ensure!(
        removed.is_empty(),
        "APT would remove installed packages: {removed:?}"
    );
    text.lines()
        .filter_map(|line| line.strip_prefix("Inst "))
        .map(|line| {
            let (name, details) = line
                .split_once(' ')
                .context("malformed APT installation line")?;
            let details = details
                .split_once(" (")
                .map(|(_, details)| details)
                .or_else(|| details.strip_prefix('('))
                .context("APT simulation omitted the installation version")?;
            let version = details
                .split(|c: char| c.is_ascii_whitespace() || c == ')')
                .next()
                .unwrap_or_default();
            ensure!(
                valid_version(version),
                "invalid version in APT simulation: {version}"
            );
            Ok(Change {
                package: Key::parse(name, host)?,
                version: version.to_owned(),
            })
        })
        .collect()
}

pub fn removals(text: &str, host: &str) -> Result<Vec<Key>> {
    text.lines()
        .filter_map(|line| {
            line.strip_prefix("Remv ")
                .or_else(|| line.strip_prefix("Purg "))
        })
        .map(|line| {
            Key::parse(
                line.split_ascii_whitespace().next().unwrap_or_default(),
                host,
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apt_versions_and_multiarch() {
        let changes = parse_simulation("Inst pkg [1.0] (2:1.0-1 Debian [amd64])\nInst other:i386 (1.0+b2 Debian [i386])\nConf pkg (2:1.0-1 Debian [amd64])", "amd64").unwrap();
        assert_eq!(changes[0].version, "2:1.0-1");
        assert_eq!(changes[1].package.arch, "i386");
        assert!(parse_simulation("Remv libc6 [2.41]", "amd64").is_err());
        assert!(Key::parse("pkg=1", "amd64").is_err());
        assert_eq!(
            source_spec("upstream (1.2-3)", "binary", "1.2-3+b1")
                .unwrap()
                .version,
            "1.2-3"
        );
    }
}
