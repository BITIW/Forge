use super::Built;
use crate::{
    apt::{Apt, Binary, Deb},
    resolver::Node,
};
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::{
    env, fs, io,
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::PathBuf,
};

pub struct DevCache {
    root: PathBuf,
    native: bool,
}

pub fn is_dev(binary: &Binary) -> bool {
    binary.key.name.ends_with("-dev")
}

impl DevCache {
    pub fn new(arch: &str, native: bool) -> Result<Self> {
        let home = env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache")))
            .context("set HOME or XDG_CACHE_HOME for the development DEB cache")?;
        let mode = if native {
            let cpuinfo = fs::read_to_string("/proc/cpuinfo")
                .context("identify the host CPU for the native DEB cache")?;
            let cpu: std::collections::BTreeSet<_> = cpuinfo
                .lines()
                .filter_map(|line| {
                    let (key, value) = line.split_once(':')?;
                    matches!(
                        key.trim(),
                        "vendor_id"
                            | "model name"
                            | "cpu family"
                            | "model"
                            | "stepping"
                            | "flags"
                            | "CPU implementer"
                            | "CPU architecture"
                            | "CPU variant"
                            | "CPU part"
                            | "CPU revision"
                            | "Features"
                            | "isa"
                            | "uarch"
                    )
                    .then(|| (key.trim(), value.trim()))
                })
                .collect();
            ensure!(
                !cpu.is_empty(),
                "CPU information unavailable for the native DEB cache"
            );
            let mut fingerprint = Sha256::new();
            for (key, value) in cpu {
                fingerprint.update(key.as_bytes());
                fingerprint.update([0]);
                fingerprint.update(value.as_bytes());
                fingerprint.update([0]);
            }
            format!("native-{:x}", fingerprint.finalize())
        } else {
            "standard".to_owned()
        };
        let root = home.join("forge/dev/v1").join(arch).join(mode);
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&root)?;
        let metadata = root.symlink_metadata()?;
        ensure!(
            metadata.is_dir()
                && metadata.uid() == unsafe { libc::geteuid() }
                && metadata.mode() & 0o077 == 0,
            "development DEB cache must be a private directory owned by the current user: {}",
            root.display()
        );
        Ok(Self { root, native })
    }

    pub fn lookup(&self, apt: &Apt, node: &Node) -> Result<Option<Built>> {
        if node.explicit || node.binaries.is_empty() || !node.binaries.values().all(is_dev) {
            return Ok(None);
        }
        let workspace = tempfile::Builder::new()
            .prefix("forge-cached-dev-")
            .tempdir_in("/tmp")?;
        let mut debs = Vec::new();
        for binary in node.binaries.values() {
            let file = self.root.join(cache_filename(binary));
            match file.symlink_metadata() {
                Ok(metadata)
                    if metadata.is_file()
                        && metadata.uid() == unsafe { libc::geteuid() }
                        && metadata.mode() & 0o077 == 0 => {}
                Ok(_) => return Ok(None),
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(error) => return Err(error.into()),
            }
            let staged = workspace.path().join(cache_filename(binary));
            fs::copy(file, &staged)?;
            let deb = match apt.read_deb(staged) {
                Ok(deb) => deb,
                Err(_) => {
                    apt.runner.check()?;
                    return Ok(None);
                }
            };
            if deb.binary.key != binary.key
                || deb.binary.version != binary.version
                || deb.binary.architecture != binary.architecture
                || deb.binary.source != binary.source
            {
                return Ok(None);
            }
            debs.push(deb);
        }
        Ok(Some(Built {
            debs,
            native_applied: None,
            cached: true,
            _workspace: workspace,
        }))
    }

    pub fn store(&self, deb: &Deb, native_applied: Option<bool>) -> Result<()> {
        if !is_dev(&deb.binary) || (self.native && native_applied.is_none()) {
            return Ok(());
        }
        let mut temporary = tempfile::NamedTempFile::new_in(&self.root)?;
        io::copy(&mut fs::File::open(&deb.path)?, temporary.as_file_mut())?;
        temporary.as_file().sync_all()?;
        temporary.persist(self.root.join(cache_filename(&deb.binary)))?;
        Ok(())
    }
}

fn cache_filename(binary: &Binary) -> String {
    format!(
        "{}_{}_{}.deb",
        binary.key.name, binary.version, binary.architecture
    )
}
