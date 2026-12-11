use anyhow::{Context, Result};
use std::{
    env,
    fs::{self, OpenOptions},
    io::Write,
    os::unix::fs::OpenOptionsExt,
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

pub struct Report {
    journal: Option<std::fs::File>,
    successful: usize,
    skipped: usize,
    failures: Vec<(String, String)>,
}

impl Report {
    pub fn new() -> Result<Self> {
        let directory = env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/state")))
            .context("set HOME or XDG_STATE_HOME for Forge operation records")?
            .join("forge");
        fs::create_dir_all(&directory)?;
        let journal = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(directory.join("operations.log"))?;
        Ok(Self {
            journal: Some(journal),
            successful: 0,
            skipped: 0,
            failures: Vec::new(),
        })
    }

    fn record(&mut self, status: &str, package: &str, detail: &str) {
        fn escape(text: &str) -> String {
            text.replace('\\', "\\\\")
                .replace('\t', "\\t")
                .replace('\r', "\\r")
                .replace('\n', "\\n")
        }
        let time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        if let Some(journal) = &mut self.journal {
            let line = format!(
                "{time}\t{status}\t{}\t{}\n",
                escape(package),
                escape(detail)
            );
            if let Err(error) = journal.write_all(line.as_bytes()) {
                self.failures
                    .push(("operation log".into(), error.to_string()));
                self.journal = None;
            }
        }
    }

    pub fn success(&mut self, package: &str, detail: &str) {
        self.successful += 1;
        self.record("success", package, detail);
        eprintln!("[FORGE] {package}: {detail}");
    }

    pub fn skip(&mut self, package: &str, detail: &str) {
        self.skipped += 1;
        self.record("skipped", package, detail);
        eprintln!("[FORGE] {package}: {detail}");
    }

    pub fn event(&mut self, package: &str, detail: &str) {
        self.record("event", package, detail);
        eprintln!("[FORGE] {package}: {detail}");
    }

    pub fn fail(&mut self, package: &str, detail: &str) {
        self.record("failed", package, detail);
        self.failures.push((package.to_owned(), detail.to_owned()));
        eprintln!("[FORGE] {package}: {detail}");
    }

    pub fn finish(self) -> bool {
        println!(
            "[FORGE] Build process completed\n\nProcessed:  {}\nSuccessful: {}\nSkipped:    {}\nFailed:     {}",
            self.successful + self.skipped + self.failures.len(),
            self.successful,
            self.skipped,
            self.failures.len()
        );
        if !self.failures.is_empty() {
            println!("\nFailed packages:\n");
            for (package, reason) in &self.failures {
                println!("  {package}: {reason}");
            }
        }
        self.failures.is_empty()
    }
}
