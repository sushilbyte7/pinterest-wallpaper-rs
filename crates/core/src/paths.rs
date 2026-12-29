//! Filesystem layout abstraction (plan section 1.9 compatibility
//! contract). One base folder holds config.json, data/ and Favorites/,
//! exactly like the Python app, so migration is "point it at the folder".

use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppPaths {
    base: PathBuf,
}

impl AppPaths {
    pub fn new(base: impl Into<PathBuf>) -> Self {
        Self { base: base.into() }
    }

    pub fn base(&self) -> &Path {
        &self.base
    }
    pub fn config(&self) -> PathBuf {
        self.base.join("config.json")
    }
    pub fn data_dir(&self) -> PathBuf {
        self.base.join("data")
    }
    pub fn queue_dir(&self) -> PathBuf {
        self.data_dir().join("queue")
    }
    pub fn queue_manifest(&self) -> PathBuf {
        self.data_dir().join("queue.json")
    }
    pub fn current(&self) -> PathBuf {
        self.data_dir().join("current.json")
    }
    /// data/previous.json - the one wallpaper replaced last, kept
    /// (file stays in data/queue/) so Previous can bring it back.
    pub fn previous(&self) -> PathBuf {
        self.data_dir().join("previous.json")
    }
    pub fn history(&self) -> PathBuf {
        self.data_dir().join("history.json")
    }
    pub fn state(&self) -> PathBuf {
        self.data_dir().join("state.json")
    }
    pub fn blocklist(&self) -> PathBuf {
        self.data_dir().join("blocklist.json")
    }
    pub fn feedback_queue(&self) -> PathBuf {
        self.data_dir().join("feedback-queue.json")
    }
    pub fn feedback_history(&self) -> PathBuf {
        self.data_dir().join("feedback-history.json")
    }
    pub fn feed_state(&self) -> PathBuf {
        self.data_dir().join("feed-state.json")
    }
    pub fn update_state(&self) -> PathBuf {
        self.data_dir().join("update-state.json")
    }
    pub fn log(&self) -> PathBuf {
        self.data_dir().join("wallpaper.log")
    }
    /// Step 9: separate update log (plan section 4 rule 5).
    pub fn update_log(&self) -> PathBuf {
        self.data_dir().join("update.log")
    }
    /// Step 9: pre-update snapshot + cached installers for rollback.
    pub fn update_backup_dir(&self) -> PathBuf {
        self.data_dir().join("update-backup")
    }
    pub fn lock(&self) -> PathBuf {
        self.data_dir().join(".lock")
    }
    pub fn favorites_dir(&self) -> PathBuf {
        self.base.join("Favorites")
    }

    /// Create base/data/queue/Favorites if missing.
    pub fn ensure_dirs(&self) -> crate::error::Result<()> {
        for dir in [
            self.base.clone(),
            self.data_dir(),
            self.queue_dir(),
            self.favorites_dir(),
        ] {
            std::fs::create_dir_all(&dir).map_err(|e| crate::error::CoreError::io(&dir, e))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_matches_python_contract() {
        let p = AppPaths::new("/base");
        assert_eq!(p.config(), PathBuf::from("/base/config.json"));
        assert_eq!(p.queue_manifest(), PathBuf::from("/base/data/queue.json"));
        assert_eq!(p.current(), PathBuf::from("/base/data/current.json"));
        assert_eq!(p.previous(), PathBuf::from("/base/data/previous.json"));
        assert_eq!(p.history(), PathBuf::from("/base/data/history.json"));
        assert_eq!(p.state(), PathBuf::from("/base/data/state.json"));
        assert_eq!(p.blocklist(), PathBuf::from("/base/data/blocklist.json"));
        assert_eq!(
            p.feedback_queue(),
            PathBuf::from("/base/data/feedback-queue.json")
        );
        assert_eq!(
            p.feedback_history(),
            PathBuf::from("/base/data/feedback-history.json")
        );
        assert_eq!(
            p.update_state(),
            PathBuf::from("/base/data/update-state.json")
        );
        assert_eq!(p.lock(), PathBuf::from("/base/data/.lock"));
        assert_eq!(p.update_log(), PathBuf::from("/base/data/update.log"));
        assert_eq!(
            p.update_backup_dir(),
            PathBuf::from("/base/data/update-backup")
        );
        assert_eq!(p.favorites_dir(), PathBuf::from("/base/Favorites"));
    }

    #[test]
    fn ensure_dirs_creates_tree() {
        let tmp = tempfile::tempdir().unwrap();
        let p = AppPaths::new(tmp.path().join("app"));
        p.ensure_dirs().unwrap();
        assert!(p.queue_dir().is_dir());
        assert!(p.favorites_dir().is_dir());
    }
}
