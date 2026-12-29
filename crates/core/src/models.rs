//! Serde models for the data files (plan section 1.9), field-for-field
//! with what the Python app writes. Unknown fields are captured in
//! `extra` and re-emitted, so a file written by a newer version (or by
//! the Python app with legacy fields) round-trips without data loss.

use crate::store::de_str_list;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// One entry of data/queue.json (image file lives in data/queue/).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct QueueItem {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub key: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub pin_id: String,
    #[serde(default)]
    pub pin_url: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub category: String,
    #[serde(default, deserialize_with = "de_str_list")]
    pub tags: Vec<String>,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub width: Option<u64>,
    #[serde(default)]
    pub height: Option<u64>,
    #[serde(default)]
    pub luminance: Option<f64>,
    #[serde(default)]
    pub file: String,
    #[serde(default)]
    pub added: String,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// data/current.json - the wallpaper currently on the desktop.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Current {
    #[serde(default)]
    pub file: String,
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub key: String,
    #[serde(default)]
    pub pin_id: String,
    #[serde(default)]
    pub pin_url: String,
    #[serde(default)]
    pub category: String,
    #[serde(default, deserialize_with = "de_str_list")]
    pub tags: Vec<String>,
    #[serde(default)]
    pub luminance: Option<f64>,
    #[serde(default)]
    pub source: String,
    /// "YYYY-MM-DD HH:MM:SS" local time (Python format).
    #[serde(default)]
    pub set_at: String,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// data/state.json - paused flag + interval timer.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct State {
    #[serde(default)]
    pub paused: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paused_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resumed_at: Option<String>,
    /// ISO 8601 with offset (Python _record_last_changed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_changed_at: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// data/blocklist.json - Not For Me identities, never re-queued.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Blocklist {
    #[serde(default, deserialize_with = "de_str_list")]
    pub ids: Vec<String>,
    #[serde(default, deserialize_with = "de_str_list")]
    pub pin_ids: Vec<String>,
    #[serde(default, deserialize_with = "de_str_list")]
    pub keys: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Verdict {
    Like,
    Dislike,
}

/// Unknown verdict strings deserialize to None (entry then fails
/// validity and is dropped, like Python _feedback_entries).
fn de_verdict<'de, D>(deserializer: D) -> Result<Option<Verdict>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<Value>::deserialize(deserializer)?;
    Ok(match value.as_ref().and_then(Value::as_str) {
        Some("like") => Some(Verdict::Like),
        Some("dislike") => Some(Verdict::Dislike),
        _ => None,
    })
}

/// One entry of feedback-queue.json / feedback-history.json.
/// Wire payload is exactly {id, category, tags, pin_url, verdict, ts};
/// the underscore/local fields are stripped before sending (Step 3).
/// Keyword updates are local-only entries with type="keywords".
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct FeedbackEntry {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub category: String,
    #[serde(
        default,
        deserialize_with = "de_str_list",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub pin_url: String,
    #[serde(
        default,
        deserialize_with = "de_verdict",
        skip_serializing_if = "Option::is_none"
    )]
    pub verdict: Option<Verdict>,
    #[serde(default)]
    pub ts: String,
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub entry_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keywords: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub local_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sent: Option<bool>,
    #[serde(rename = "_qid", default, skip_serializing_if = "String::is_empty")]
    pub qid: String,
    #[serde(rename = "_attempts", default, skip_serializing_if = "is_zero_u64")]
    pub attempts: u64,
    #[serde(rename = "_next_try_at", default, skip_serializing_if = "is_zero_f64")]
    pub next_try_at: f64,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

fn is_zero_u64(v: &u64) -> bool {
    *v == 0
}
fn is_zero_f64(v: &f64) -> bool {
    *v == 0.0
}

impl FeedbackEntry {
    /// Python _feedback_entries validity: a like/dislike with an id, or
    /// a keywords entry carrying a keyword list.
    pub fn is_valid(&self) -> bool {
        (!self.id.is_empty() && self.verdict.is_some())
            || (self.entry_type.as_deref() == Some("keywords") && self.keywords.is_some())
    }
}

/// data/update-state.json (updater.py state).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UpdateState {
    /// Epoch seconds of the last update check.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_check: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snoozed_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub available: Option<AvailableUpdate>,
    /// Step 9: last update failure, shown as tray notification +
    /// app banner until dismissed or a later update succeeds.
    /// Extra keys next to the Python shape; older readers ignore them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update_error_stage: Option<String>,
    /// File name (only) of the cached previous installer under
    /// `data/update-backup/`, when a rollback can be offered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rollback_installer: Option<String>,
    /// Version whose categorized What's-new card was dismissed
    /// after updating, so it shows once per version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub whats_new_seen_version: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AvailableUpdate {
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub zip_url: String,
    #[serde(default)]
    pub sha256_url: String,
    #[serde(default)]
    pub notes: String,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn queue_item_round_trip_preserves_unknown_fields() {
        let raw = json!({"id":"wp-1","key":"wp-1","pin_url":"https://example.invalid/pin/1",
            "url":"https://example.invalid/img.jpg","category":"anime","tags":["night"],
            "source":"anime","width":1920,"height":1080,"luminance":0.31,
            "file":"abc.jpg","added":"2026-12-23 10:00:00","legacy_field":true});
        let item: QueueItem = serde_json::from_value(raw.clone()).unwrap();
        assert_eq!(item.width, Some(1920));
        assert_eq!(serde_json::to_value(&item).unwrap(), raw);
    }

    #[test]
    fn feedback_validity_rules() {
        let like: FeedbackEntry = serde_json::from_value(
            json!({"id":"wp-1","verdict":"like","ts":"2026-12-23T10:00:00+05:30"}),
        )
        .unwrap();
        assert!(like.is_valid());
        assert_eq!(like.verdict, Some(Verdict::Like));

        let bad_verdict: FeedbackEntry =
            serde_json::from_value(json!({"id":"wp-1","verdict":"meh","ts":"x"})).unwrap();
        assert!(!bad_verdict.is_valid());

        let keywords: FeedbackEntry = serde_json::from_value(
            json!({"type":"keywords","keywords":["anime"],"ts":"x","local_only":true}),
        )
        .unwrap();
        assert!(keywords.is_valid());
        assert!(keywords.local_only);
    }

    #[test]
    fn update_state_round_trip() {
        let raw = json!({"last_check": 1766500000.0, "snoozed_version": "1.2.0",
            "available": {"version":"1.3.0","zip_url":"https://example.invalid/a.zip",
                          "sha256_url":"https://example.invalid/a.zip.sha256","notes":"hi"}});
        let state: UpdateState = serde_json::from_value(raw.clone()).unwrap();
        assert_eq!(state.available.as_ref().unwrap().version, "1.3.0");
        assert_eq!(serde_json::to_value(&state).unwrap(), raw);
    }
}
