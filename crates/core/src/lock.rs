//! Cross-process file lock (data/.lock), Python FileLock parity:
//! O_EXCL create, pid recorded, stale after 10 minutes (crashed run),
//! 15 s default timeout. Scheduled --apply/--refill/--preapply
//! processes and the tray serialise queue/state mutations with it.

use crate::error::{CoreError, Result};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(15);
pub const STALE_AFTER: Duration = Duration::from_secs(600);
const POLL: Duration = Duration::from_millis(25);

/// RAII guard: dropping releases the lock.
#[derive(Debug)]
pub struct FileLockGuard {
    path: PathBuf,
}

impl Drop for FileLockGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Acquire the lock at `path`, waiting up to `timeout`.
pub fn acquire(path: &Path, timeout: Duration) -> Result<FileLockGuard> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|e| CoreError::io(parent, e))?;
        }
    }
    let deadline = Instant::now() + timeout;
    loop {
        match OpenOptions::new().write(true).create_new(true).open(path) {
            Ok(mut file) => {
                let _ = write!(file, "{}", std::process::id());
                return Ok(FileLockGuard {
                    path: path.to_path_buf(),
                });
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                if is_stale(path) {
                    let _ = std::fs::remove_file(path);
                    continue;
                }
                if Instant::now() >= deadline {
                    return Err(CoreError::LockTimeout {
                        path: path.to_path_buf(),
                        timeout,
                    });
                }
                std::thread::sleep(POLL);
            }
            Err(e) => return Err(CoreError::io(path, e)),
        }
    }
}

fn is_stale(path: &Path) -> bool {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .map(|modified| {
            SystemTime::now()
                .duration_since(modified)
                .map(|age| age > STALE_AFTER)
                .unwrap_or(false)
        })
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acquire_release_reacquire() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("data/.lock");
        {
            let _guard = acquire(&path, Duration::from_secs(1)).unwrap();
            assert!(path.exists());
            // Pid recorded like the Python lock.
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                std::process::id().to_string()
            );
        }
        assert!(!path.exists(), "drop releases the lock");
        let _guard = acquire(&path, Duration::from_secs(1)).unwrap();
    }

    #[test]
    fn second_acquire_times_out() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(".lock");
        let _held = acquire(&path, Duration::from_secs(1)).unwrap();
        let start = Instant::now();
        let err = acquire(&path, Duration::from_millis(200)).unwrap_err();
        assert!(matches!(err, CoreError::LockTimeout { .. }));
        assert!(start.elapsed() >= Duration::from_millis(200));
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn stale_lock_is_stolen() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(".lock");
        std::fs::write(&path, "999999").unwrap();
        assert!(!is_stale(&path));
        // Backdate beyond the 10-minute stale threshold (crashed run).
        let file = OpenOptions::new().write(true).open(&path).unwrap();
        file.set_modified(SystemTime::now() - STALE_AFTER - Duration::from_secs(60))
            .unwrap();
        drop(file);
        assert!(is_stale(&path));
        let _guard = acquire(&path, Duration::from_millis(500)).unwrap();
    }
}
