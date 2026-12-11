use crate::progress::{LiveOutput, Progress};
use anyhow::{Context, Result, bail};
use std::{
    io::Write,
    os::unix::process::CommandExt,
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

#[derive(Clone)]
pub struct Runner {
    stopped: Arc<AtomicBool>,
    pub progress: Progress,
}

impl Runner {
    pub fn new(verbose: bool) -> Self {
        Self {
            stopped: Arc::default(),
            progress: Progress::new(verbose),
        }
    }

    pub fn register_signals(&self) -> Result<()> {
        for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            signal_hook::flag::register(signal, self.stopped.clone())?;
        }
        Ok(())
    }

    pub fn interrupted(&self) -> bool {
        self.stopped.load(Ordering::Relaxed)
    }

    pub fn check(&self) -> Result<()> {
        if self.interrupted() {
            bail!("interrupted by signal");
        }
        Ok(())
    }

    pub fn output(&self, command: &mut Command, transaction: bool) -> Result<String> {
        self.execute(command, transaction, true, None)
    }

    pub fn run_live(
        &self,
        subject: impl std::fmt::Display,
        command: &mut Command,
        transaction: bool,
    ) -> Result<()> {
        let subject = self.progress.enabled().then(|| subject.to_string());
        self.execute(command, transaction, false, subject.as_deref())
            .map(|_| ())
    }

    fn execute(
        &self,
        command: &mut Command,
        transaction: bool,
        capture_stdout: bool,
        live_subject: Option<&str>,
    ) -> Result<String> {
        self.check()?;
        let description = format!("{:?}", command.get_program());
        let mut stdout = tempfile::tempfile()?;
        let mut stderr = tempfile::tempfile()?;
        let mut child = command
            .env("LC_ALL", "C")
            .stdin(Stdio::null())
            .stdout(stdout.try_clone()?)
            .stderr(stderr.try_clone()?)
            .process_group(0)
            .spawn()
            .with_context(|| format!("start {description}"))?;
        let started = live_subject.map(|_| Instant::now());
        let mut last_update = started;
        let mut cancelled = None;
        let [mut live_stdout, mut live_stderr] = [LiveOutput::default(), LiveOutput::default()];
        let status = loop {
            let status = child.try_wait()?;
            if let Some(subject) = live_subject {
                for (file, live) in [(&stdout, &mut live_stdout), (&stderr, &mut live_stderr)] {
                    // Diagnostics still come from the capture files if live display fails.
                    let _ = live.poll(file, status.is_some(), |line| {
                        self.progress.log(subject, format_args!("  {line}"));
                        last_update = Some(Instant::now());
                    });
                }
                if status.is_none()
                    && let (Some(started), Some(last)) = (started, last_update)
                    && last.elapsed() >= Duration::from_secs(5)
                {
                    self.progress.log(
                        subject,
                        format_args!(
                            "{description} still running ({} ms)",
                            started.elapsed().as_millis()
                        ),
                    );
                    last_update = Some(Instant::now());
                }
            }
            if let Some(status) = status {
                if cancelled.is_some() {
                    signal_group(child.id(), libc::SIGKILL);
                }
                break status;
            }
            if self.interrupted() && !transaction {
                match cancelled {
                    None => {
                        signal_group(child.id(), libc::SIGTERM);
                        cancelled = Some(Instant::now());
                    }
                    Some(start) if start.elapsed() >= Duration::from_secs(2) => {
                        signal_group(child.id(), libc::SIGKILL);
                    }
                    Some(_) => {}
                }
            }
            thread::sleep(Duration::from_millis(20));
        };
        if !transaction {
            self.check()?;
        }
        use std::io::{Read, Seek};
        if !status.success() {
            let mut diagnostic = Vec::new();
            for file in [&mut stdout, &mut stderr] {
                let size = file.metadata()?.len();
                file.seek(std::io::SeekFrom::Start(size.saturating_sub(8192)))?;
                file.read_to_end(&mut diagnostic)?;
                diagnostic.write_all(b"\n")?;
            }
            bail!(
                "{description} exited with {status}: {}",
                String::from_utf8_lossy(&diagnostic).trim()
            );
        }
        if !capture_stdout {
            return Ok(String::new());
        }
        stdout.rewind()?;
        let mut bytes = Vec::new();
        stdout.read_to_end(&mut bytes)?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }
}

fn signal_group(pid: u32, signal: libc::c_int) {
    // The child was started as the leader of its own process group.
    unsafe { libc::kill(-(pid as libc::pid_t), signal) };
}
