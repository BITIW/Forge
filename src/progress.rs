use std::{fmt, fs::File, io, os::unix::fs::FileExt, time::Instant};

#[derive(Clone, Copy)]
pub struct Progress(Option<Instant>);

impl Progress {
    pub fn new(enabled: bool) -> Self {
        Self(enabled.then(Instant::now))
    }

    pub fn enabled(self) -> bool {
        self.0.is_some()
    }

    pub fn log(self, subject: impl fmt::Display, detail: fmt::Arguments<'_>) {
        if let Some(started) = self.0 {
            eprintln!(
                "[FORGE +{} ms] [{subject}] {detail}",
                started.elapsed().as_millis()
            );
        }
    }

    pub fn phase<T>(
        self,
        subject: impl fmt::Display,
        activity: &str,
        action: impl FnOnce() -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        if !self.enabled() {
            return action();
        }
        let started = Instant::now();
        self.log(&subject, format_args!("{activity}…"));
        let result = action();
        let elapsed = started.elapsed().as_millis();
        let status = if result.is_ok() { "done" } else { "failed" };
        self.log(&subject, format_args!("{activity} {status} ({elapsed} ms)"));
        result
    }
}

#[derive(Default)]
pub struct LiveOutput {
    offset: u64,
    line: Vec<u8>,
}

impl LiveOutput {
    /// Read the capture file without advancing the descriptor used by the child.
    pub fn poll(
        &mut self,
        file: &File,
        finished: bool,
        mut emit: impl FnMut(&str),
    ) -> io::Result<()> {
        let mut buffer = [0; 32 * 1024];
        loop {
            let count = file.read_at(&mut buffer, self.offset)?;
            if count == 0 {
                break;
            }
            self.offset += count as u64;
            for &byte in &buffer[..count] {
                if matches!(byte, b'\n' | b'\r') {
                    self.flush(&mut emit);
                } else {
                    self.line.push(byte);
                    if self.line.len() == 4096 {
                        self.flush(&mut emit);
                    }
                }
            }
            if !finished {
                break;
            }
        }
        if finished {
            self.flush(&mut emit);
        }
        Ok(())
    }

    fn flush(&mut self, emit: &mut impl FnMut(&str)) {
        if self.line.is_empty() {
            return;
        }
        let mut safe = String::new();
        for ch in String::from_utf8_lossy(&self.line).chars() {
            if ch.is_control() && ch != '\t' {
                safe.extend(ch.escape_default());
            } else {
                safe.push(ch);
            }
        }
        self.line.clear();
        emit(&safe);
    }
}
