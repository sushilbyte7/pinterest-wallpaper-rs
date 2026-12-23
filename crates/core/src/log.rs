//! File logging to `data/wallpaper.log` (plan 1.8 item 56).
//!
//! The tray/CLI run with no console (Windows GUI subsystem, like
//! pythonw), so the log file is the only trace a failure leaves.
//! Format matches Python's `%(asctime)s %(levelname)s %(message)s`:
//! `2026-12-23 22:48:12,123 INFO message`. Rotation matches Python's
//! RotatingFileHandler: 200_000 bytes, 2 backups (`.1`, `.2`).
//! Logging never panics and never blocks the caller on I/O errors:
//! a failed write is dropped, not propagated.

use chrono::{DateTime, FixedOffset};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;

pub const MAX_LOG_BYTES: u64 = 200_000;
pub const LOG_BACKUPS: u32 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Debug,
    Info,
    Warning,
    Error,
}

impl Level {
    pub fn as_str(&self) -> &'static str {
        match self {
            Level::Debug => "DEBUG",
            Level::Info => "INFO",
            Level::Warning => "WARNING",
            Level::Error => "ERROR",
        }
    }
}

/// One formatted log line (no trailing newline). Pure, for tests.
pub fn format_line(now: DateTime<FixedOffset>, level: Level, message: &str) -> String {
    format!(
        "{}{:03} {} {}",
        now.format("%Y-%m-%d %H:%M:%S,"),
        now.timestamp_subsec_millis(),
        level.as_str(),
        message
    )
}

/// Thread-safe append-only logger with size rotation. `verbose`
/// lowers the threshold to DEBUG (Python `--verbose`); otherwise
/// DEBUG lines are dropped. `echo` also prints to stdout (CLI use
/// from a terminal; Python added a stream handler when stdout is a
/// TTY).
#[derive(Debug)]
pub struct Logger {
    path: PathBuf,
    verbose: bool,
    echo: bool,
    lock: Mutex<()>,
}

impl Logger {
    pub fn new(path: PathBuf, verbose: bool, echo: bool) -> Self {
        Self {
            path,
            verbose,
            echo,
            lock: Mutex::new(()),
        }
    }

    pub fn path(&self) -> &std::path::Path {
        &self.path
    }

    pub fn log(&self, level: Level, message: &str) {
        if level == Level::Debug && !self.verbose {
            return;
        }
        let now = chrono::Local::now().fixed_offset();
        self.log_at(now, level, message);
    }

    /// Same as `log` with an injected clock (tests, panic hook).
    pub fn log_at(&self, now: DateTime<FixedOffset>, level: Level, message: &str) {
        if level == Level::Debug && !self.verbose {
            return;
        }
        let line = format_line(now, level, message);
        if self.echo {
            println!("{line}");
        }
        let Ok(_guard) = self.lock.lock() else {
            return; // poisoned: another thread panicked mid-write
        };
        if let Some(parent) = self.path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        self.rotate_if_needed(line.len() as u64 + 1);
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
        {
            let _ = writeln!(file, "{line}");
        }
    }

    pub fn debug(&self, message: &str) {
        self.log(Level::Debug, message);
    }
    pub fn info(&self, message: &str) {
        self.log(Level::Info, message);
    }
    pub fn warning(&self, message: &str) {
        self.log(Level::Warning, message);
    }
    pub fn error(&self, message: &str) {
        self.log(Level::Error, message);
    }

    /// Python RotatingFileHandler rollover: `.1` -> `.2` (old `.2`
    /// dropped), current -> `.1`, when the next line would exceed
    /// the cap. Best-effort: failures just keep appending.
    fn rotate_if_needed(&self, incoming: u64) {
        let size = std::fs::metadata(&self.path).map(|m| m.len()).unwrap_or(0);
        if size == 0 || size + incoming <= MAX_LOG_BYTES {
            return;
        }
        for i in (1..LOG_BACKUPS).rev() {
            let from = self.backup_path(i);
            let to = self.backup_path(i + 1);
            let _ = std::fs::remove_file(&to);
            let _ = std::fs::rename(&from, &to);
        }
        let first = self.backup_path(1);
        let _ = std::fs::remove_file(&first);
        let _ = std::fs::rename(&self.path, &first);
    }

    fn backup_path(&self, index: u32) -> PathBuf {
        let mut name = self.path.clone().into_os_string();
        name.push(format!(".{index}"));
        PathBuf::from(name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now() -> DateTime<FixedOffset> {
        DateTime::parse_from_rfc3339("2026-12-23T22:48:12.123+05:30").unwrap()
    }

    #[test]
    fn line_format_matches_python() {
        assert_eq!(
            format_line(now(), Level::Info, "Tray starting."),
            "2026-12-23 22:48:12,123 INFO Tray starting."
        );
        assert_eq!(
            format_line(now(), Level::Warning, "careful"),
            "2026-12-23 22:48:12,123 WARNING careful"
        );
    }

    #[test]
    fn writes_appends_and_creates_parent() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("data/wallpaper.log");
        let logger = Logger::new(path.clone(), false, false);
        logger.log_at(now(), Level::Info, "first");
        logger.log_at(now(), Level::Error, "second");
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            text,
            "2026-12-23 22:48:12,123 INFO first\n\
             2026-12-23 22:48:12,123 ERROR second\n"
        );
    }

    #[test]
    fn debug_dropped_unless_verbose() {
        let tmp = tempfile::tempdir().unwrap();
        let quiet = Logger::new(tmp.path().join("quiet.log"), false, false);
        quiet.log_at(now(), Level::Debug, "hidden");
        assert!(!tmp.path().join("quiet.log").exists());

        let verbose = Logger::new(tmp.path().join("verbose.log"), true, false);
        verbose.log_at(now(), Level::Debug, "shown");
        assert!(std::fs::read_to_string(tmp.path().join("verbose.log"))
            .unwrap()
            .contains("DEBUG shown"));
    }

    #[test]
    fn rotates_at_cap_keeping_two_backups() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("wallpaper.log");
        let logger = Logger::new(path.clone(), false, false);
        // Pre-fill just under the cap, then write past it twice.
        std::fs::write(&path, vec![b'x'; (MAX_LOG_BYTES - 10) as usize]).unwrap();
        logger.log_at(now(), Level::Info, "rollover one");
        assert!(tmp.path().join("wallpaper.log.1").exists());
        assert!(std::fs::read_to_string(&path)
            .unwrap()
            .contains("rollover one"));

        std::fs::write(&path, vec![b'y'; (MAX_LOG_BYTES - 10) as usize]).unwrap();
        logger.log_at(now(), Level::Info, "rollover two");
        // Old .1 became .2, newest content is in the live file.
        assert!(tmp.path().join("wallpaper.log.2").exists());
        assert!(std::fs::read_to_string(&path)
            .unwrap()
            .contains("rollover two"));
        assert!(!tmp.path().join("wallpaper.log.3").exists());
    }
}
