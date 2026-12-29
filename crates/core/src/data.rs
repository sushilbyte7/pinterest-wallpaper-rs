//! Load/save for every data file. Loads are corruption-tolerant
//! (missing/corrupt/wrong-type -> empty default, Python read_json
//! parity); saves are atomic. Callers hold the file lock around
//! read-modify-write sequences.

use crate::error::Result;
use crate::models::{Blocklist, Current, FeedbackEntry, QueueItem, State, UpdateState};
use crate::paths::AppPaths;
use crate::store::{read_json_value, str_list, write_json_atomic};
use serde_json::Value;
use std::path::Path;

fn load_typed<T: serde::de::DeserializeOwned + Default>(path: &Path) -> T {
    read_json_value(path)
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default()
}

/// Queue entries with corrupt entries dropped: an entry counts only if
/// it has a plain filename (no path separators / traversal) and an
/// id/key. Python load_queue parity.
pub fn load_queue(paths: &AppPaths) -> Vec<QueueItem> {
    let Some(Value::Array(items)) = read_json_value(&paths.queue_manifest()) else {
        return Vec::new();
    };
    let mut clean = Vec::new();
    for value in items {
        let Ok(mut item) = serde_json::from_value::<QueueItem>(value) else {
            continue;
        };
        let key = if !item.key.trim().is_empty() {
            item.key.trim().to_string()
        } else {
            item.id.trim().to_string()
        };
        if item.file.is_empty() || key.is_empty() {
            continue;
        }
        if Path::new(&item.file)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            != Some(item.file.clone())
        {
            continue; // directories / traversal
        }
        item.key = key;
        if item.id.is_empty() {
            item.id = item.key.clone();
        }
        clean.push(item);
    }
    clean
}

pub fn save_queue(paths: &AppPaths, queue: &[QueueItem]) -> Result<()> {
    write_json_atomic(&paths.queue_manifest(), &queue)
}

pub fn load_current(paths: &AppPaths) -> Option<Current> {
    let value = read_json_value(&paths.current())?;
    if !value.is_object() {
        return None;
    }
    serde_json::from_value(value).ok()
}

pub fn save_current(paths: &AppPaths, current: &Current) -> Result<()> {
    write_json_atomic(&paths.current(), current)
}

/// The one wallpaper replaced last (same shape as current.json).
/// None when there is nothing to go back to.
pub fn load_previous(paths: &AppPaths) -> Option<Current> {
    let value = read_json_value(&paths.previous())?;
    if !value.is_object() {
        return None;
    }
    serde_json::from_value(value)
        .ok()
        .filter(|c: &Current| !c.file.is_empty())
}

pub fn save_previous(paths: &AppPaths, previous: &Current) -> Result<()> {
    write_json_atomic(&paths.previous(), previous)
}

pub fn clear_previous(paths: &AppPaths) {
    let _ = std::fs::remove_file(paths.previous());
}

/// True when Previous can actually be pressed: metadata present
/// AND the kept image file still exists.
pub fn has_previous(paths: &AppPaths) -> bool {
    match load_previous(paths) {
        Some(prev) => {
            let name = Path::new(&prev.file)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            !name.is_empty() && paths.queue_dir().join(name).exists()
        }
        None => false,
    }
}

pub fn load_history(paths: &AppPaths) -> Vec<String> {
    str_list(read_json_value(&paths.history()).as_ref())
}

pub fn save_history(paths: &AppPaths, history: &[String]) -> Result<()> {
    write_json_atomic(&paths.history(), &history)
}

/// Last feed manifest seen: version + item count, for telemetry.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FeedState {
    pub version: String,
    pub total: u64,
}
pub fn load_feed_state(paths: &AppPaths) -> FeedState {
    let v = read_json_value(&paths.feed_state());
    FeedState {
        version: v
            .as_ref()
            .and_then(|v| v.get("version"))
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string(),
        total: v
            .as_ref()
            .and_then(|v| v.get("total"))
            .and_then(|v| v.as_u64())
            .unwrap_or(0),
    }
}
pub fn save_feed_state(paths: &AppPaths, version: &str, total: u64) -> Result<()> {
    write_json_atomic(
        &paths.feed_state(),
        &serde_json::json!({"version": version, "total": total}),
    )
}
pub fn load_state(paths: &AppPaths) -> State {
    load_typed(&paths.state())
}

pub fn save_state(paths: &AppPaths, state: &State) -> Result<()> {
    write_json_atomic(&paths.state(), state)
}

pub fn load_blocklist(paths: &AppPaths) -> Blocklist {
    load_typed(&paths.blocklist())
}

pub fn save_blocklist(paths: &AppPaths, blocklist: &Blocklist) -> Result<()> {
    write_json_atomic(&paths.blocklist(), blocklist)
}

fn load_feedback(path: &Path) -> Vec<FeedbackEntry> {
    let Some(Value::Array(items)) = read_json_value(path) else {
        return Vec::new();
    };
    items
        .into_iter()
        .filter_map(|v| serde_json::from_value::<FeedbackEntry>(v).ok())
        .filter(|e| e.is_valid())
        .collect()
}

pub fn load_feedback_queue(paths: &AppPaths) -> Vec<FeedbackEntry> {
    load_feedback(&paths.feedback_queue())
}

pub fn save_feedback_queue(paths: &AppPaths, entries: &[FeedbackEntry]) -> Result<()> {
    write_json_atomic(&paths.feedback_queue(), &entries)
}

pub fn load_feedback_history(paths: &AppPaths) -> Vec<FeedbackEntry> {
    load_feedback(&paths.feedback_history())
}

pub fn save_feedback_history(paths: &AppPaths, entries: &[FeedbackEntry]) -> Result<()> {
    write_json_atomic(&paths.feedback_history(), &entries)
}

pub fn load_update_state(paths: &AppPaths) -> UpdateState {
    load_typed(&paths.update_state())
}

pub fn save_update_state(paths: &AppPaths, state: &UpdateState) -> Result<()> {
    write_json_atomic(&paths.update_state(), state)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(tmp: &tempfile::TempDir) -> AppPaths {
        let p = AppPaths::new(tmp.path());
        p.ensure_dirs().unwrap();
        p
    }

    #[test]
    fn round_trip_every_file() {
        let tmp = tempfile::tempdir().unwrap();
        let p = paths(&tmp);

        let queue = vec![QueueItem {
            id: "wp-1".into(),
            key: "wp-1".into(),
            file: "a.jpg".into(),
            category: "anime".into(),
            luminance: Some(0.3),
            ..Default::default()
        }];
        save_queue(&p, &queue).unwrap();
        assert_eq!(load_queue(&p), queue);

        let current = Current {
            file: "a.jpg".into(),
            id: "wp-1".into(),
            key: "wp-1".into(),
            set_at: "2026-12-23 10:00:00".into(),
            ..Default::default()
        };
        save_current(&p, &current).unwrap();
        assert_eq!(load_current(&p), Some(current));

        save_history(&p, &["wp-1".to_string()]).unwrap();
        assert_eq!(load_history(&p), vec!["wp-1"]);

        let state = State {
            paused: true,
            last_changed_at: Some("2026-12-23T10:00:00+05:30".into()),
            ..Default::default()
        };
        save_state(&p, &state).unwrap();
        assert_eq!(load_state(&p), state);

        let blocked = Blocklist {
            ids: vec!["wp-9".into()],
            ..Default::default()
        };
        save_blocklist(&p, &blocked).unwrap();
        assert_eq!(load_blocklist(&p), blocked);

        let entry = FeedbackEntry {
            id: "wp-1".into(),
            verdict: Some(crate::models::Verdict::Like),
            ts: "2026-12-23T10:00:00+05:30".into(),
            ..Default::default()
        };
        save_feedback_queue(&p, std::slice::from_ref(&entry)).unwrap();
        assert_eq!(load_feedback_queue(&p), vec![entry.clone()]);
        save_feedback_history(&p, &[entry]).unwrap();
        assert_eq!(load_feedback_history(&p).len(), 1);

        let update = UpdateState {
            snoozed_version: Some("1.2.0".into()),
            ..Default::default()
        };
        save_update_state(&p, &update).unwrap();
        assert_eq!(load_update_state(&p), update);
    }

    #[test]
    fn corrupt_files_load_as_empty_defaults() {
        let tmp = tempfile::tempdir().unwrap();
        let p = paths(&tmp);
        for file in [
            p.queue_manifest(),
            p.current(),
            p.history(),
            p.state(),
            p.blocklist(),
            p.feedback_queue(),
            p.feedback_history(),
            p.update_state(),
        ] {
            std::fs::write(&file, "{corrupt!!").unwrap();
        }
        assert!(load_queue(&p).is_empty());
        assert_eq!(load_current(&p), None);
        assert!(load_history(&p).is_empty());
        assert_eq!(load_state(&p), State::default());
        assert_eq!(load_blocklist(&p), Blocklist::default());
        assert!(load_feedback_queue(&p).is_empty());
        assert_eq!(load_update_state(&p), UpdateState::default());
    }

    #[test]
    fn queue_cleaning_drops_traversal_and_idless_entries() {
        let tmp = tempfile::tempdir().unwrap();
        let p = paths(&tmp);
        std::fs::write(
            p.queue_manifest(),
            r#"[
            {"id":"ok","file":"ok.jpg"},
            {"id":"evil","file":"../evil.jpg"},
            {"file":"noid.jpg"},
            {"id":"nofile"},
            "not-an-object",
            {"key":"key-only","file":"k.jpg"}
        ]"#,
        )
        .unwrap();
        let queue = load_queue(&p);
        let ids: Vec<_> = queue.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(ids, vec!["ok", "key-only"]);
        assert_eq!(queue[0].key, "ok", "key falls back to id");
    }

    #[test]
    fn wrong_type_files_load_as_defaults() {
        let tmp = tempfile::tempdir().unwrap();
        let p = paths(&tmp);
        std::fs::write(p.queue_manifest(), r#"{"not":"a list"}"#).unwrap();
        std::fs::write(p.state(), "[1,2,3]").unwrap();
        std::fs::write(p.history(), r#"["a", "", " b "]"#).unwrap();
        assert!(load_queue(&p).is_empty());
        assert_eq!(load_state(&p), State::default());
        assert_eq!(load_history(&p), vec!["a", "b"]);
    }
}
