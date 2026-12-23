//! Atomic JSON file IO. Every data file is written tmp + rename so a
//! crash mid-write can never leave a half-written manifest (Python
//! parity: write_json_atomic / os.replace).

use crate::error::{CoreError, Result};
use serde::Serialize;
use serde_json::Value;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Serialize `data` as pretty JSON and atomically replace `path`.
/// The tmp name is unique per process+call so two processes writing
/// different files (or racing the same one under the file lock) never
/// share a tmp file.
pub fn write_json_atomic<T: Serialize>(path: &Path, data: &T) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|e| CoreError::io(parent, e))?;
        }
    }
    let text = serde_json::to_string_pretty(data).map_err(|e| CoreError::Json {
        path: path.to_path_buf(),
        source: e,
    })?;
    let n = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let file_name = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tmp = path.with_file_name(format!(".{file_name}.tmp-{}-{n}", std::process::id()));
    let write_tmp = |tmp: &Path| -> Result<()> {
        let mut f = std::fs::File::create(tmp).map_err(|e| CoreError::io(tmp, e))?;
        f.write_all(text.as_bytes())
            .map_err(|e| CoreError::io(tmp, e))?;
        f.sync_all().map_err(|e| CoreError::io(tmp, e))?;
        Ok(())
    };
    if let Err(e) = write_tmp(&tmp) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    // std::fs::rename replaces the destination on Unix and Windows.
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(CoreError::io(path, e));
    }
    Ok(())
}

/// Read + parse a JSON file, tolerating a UTF-8 BOM (Notepad/PowerShell
/// edits). Missing, unreadable or corrupt -> None (callers substitute
/// their default, matching Python read_json).
pub fn read_json_value(path: &Path) -> Option<Value> {
    let bytes = std::fs::read(path).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    serde_json::from_str(text).ok()
}

/// Normalise a JSON value to a list of non-empty trimmed strings.
/// A single string becomes a one-item list (common hand-edit mistake);
/// anything else -> empty. Python parity: _str_list.
pub fn str_list(value: Option<&Value>) -> Vec<String> {
    match value {
        Some(Value::String(s)) => {
            let s = s.trim();
            if s.is_empty() {
                Vec::new()
            } else {
                vec![s.to_string()]
            }
        }
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|v| match v {
                Value::String(s) => Some(s.trim().to_string()),
                Value::Number(n) => Some(n.to_string()),
                Value::Bool(b) => Some(b.to_string()),
                _ => None,
            })
            .filter(|s| !s.is_empty())
            .collect(),
        _ => Vec::new(),
    }
}

/// serde helper: deserialize a string list with str_list tolerance.
pub fn de_str_list<'de, D>(deserializer: D) -> std::result::Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<Value>::deserialize(deserializer)?;
    Ok(str_list(value.as_ref()))
}

use serde::Deserialize as _;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn atomic_write_round_trip_and_no_tmp_left() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("data/state.json");
        write_json_atomic(&path, &json!({"paused": true})).unwrap();
        assert_eq!(read_json_value(&path), Some(json!({"paused": true})));
        // Overwrite replaces cleanly.
        write_json_atomic(&path, &json!({"paused": false})).unwrap();
        assert_eq!(read_json_value(&path), Some(json!({"paused": false})));
        let leftovers: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty(), "tmp files left behind: {leftovers:?}");
    }

    #[test]
    fn read_tolerates_bom_and_corruption() {
        let tmp = tempfile::tempdir().unwrap();
        let bom = tmp.path().join("bom.json");
        std::fs::write(&bom, "\u{feff}{\"a\": 1}").unwrap();
        assert_eq!(read_json_value(&bom), Some(json!({"a": 1})));
        let bad = tmp.path().join("bad.json");
        std::fs::write(&bad, "{not json").unwrap();
        assert_eq!(read_json_value(&bad), None);
        assert_eq!(read_json_value(&tmp.path().join("missing.json")), None);
    }

    #[test]
    fn str_list_normalisation() {
        assert_eq!(str_list(Some(&json!("cars"))), vec!["cars"]);
        assert_eq!(
            str_list(Some(&json!([" anime ", "", "cars"]))),
            vec!["anime", "cars"]
        );
        assert_eq!(str_list(Some(&json!(42))), Vec::<String>::new());
        assert_eq!(str_list(None), Vec::<String>::new());
    }
}
