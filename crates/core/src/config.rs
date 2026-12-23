//! config.json model (plan section 1.9).
//!
//! Compatibility rules ported from the Python app:
//! - merged over defaults; missing/corrupt/non-object file -> defaults
//!   (loading never writes, so a corrupt file is left untouched);
//! - legacy pre-feed keys are ignored (dropped, not an error);
//! - unknown keys are preserved across a save;
//! - values are normalised/clamped exactly like Python load_config
//!   (string numbers tolerated, hours 0-23, luminance 0-1, ...);
//! - saving over a corrupt existing config is REFUSED.
//!
//! Privacy: shipped defaults are blank placeholders (bring your own
//! feed). No feed URL, feedback URL or key is baked into the binary.

use crate::error::{CoreError, Result};
use crate::store::{read_json_value, str_list, write_json_atomic};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::path::Path;

pub const FEED_URL_PLACEHOLDER: &str = "FEED_URL_TO_BE_SET";
pub const FEEDBACK_URL_PLACEHOLDER: &str = "FEEDBACK_URL_TO_BE_SET";

/// Keys from the old Pinterest-fetching design; ignored on load.
pub const LEGACY_KEYS: &[&str] = &[
    "boards",
    "board_weight",
    "keyword_weight",
    "candidates_per_source",
    "candidate_offset_max",
    "max_sources_per_refill",
    "cookies_from_browser",
];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Config {
    pub feed_url: String,
    pub feedback_url: String,
    pub feedback_key: String,
    pub min_change_interval_hours: f64,
    pub keywords: Vec<String>,
    pub queue_size: u64,
    pub max_queue_mb: f64,
    pub min_width: u64,
    pub min_height: u64,
    pub fallback_min_width: u64,
    pub fallback_min_height: u64,
    pub refill_max_per_run: u64,
    pub download_pause_seconds: f64,
    pub history_limit: u64,
    pub day_night_enabled: bool,
    pub day_start_hour: u64,
    pub night_start_hour: u64,
    pub luminance_threshold: f64,
    /// Unknown (future / hand-added) keys, preserved across saves.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            feed_url: FEED_URL_PLACEHOLDER.to_string(),
            feedback_url: FEEDBACK_URL_PLACEHOLDER.to_string(),
            feedback_key: String::new(),
            min_change_interval_hours: 6.0,
            keywords: Vec::new(),
            queue_size: 15,
            max_queue_mb: 300.0,
            min_width: 1920,
            min_height: 1080,
            fallback_min_width: 1024,
            fallback_min_height: 576,
            refill_max_per_run: 5,
            download_pause_seconds: 1.0,
            history_limit: 1000,
            day_night_enabled: true,
            day_start_hour: 7,
            night_start_hour: 19,
            luminance_threshold: 0.45,
            extra: Map::new(),
        }
    }
}

fn as_f64(value: Option<&Value>) -> Option<f64> {
    match value {
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) => s.trim().parse().ok(),
        Some(Value::Bool(b)) => Some(if *b { 1.0 } else { 0.0 }),
        _ => None,
    }
}

fn clamp_f64(value: Option<&Value>, default: f64, lo: f64, hi: f64) -> f64 {
    as_f64(value).map(|v| v.clamp(lo, hi)).unwrap_or(default)
}

fn clamp_u64(value: Option<&Value>, default: u64, lo: u64, hi: u64) -> u64 {
    as_f64(value)
        .map(|v| (v as i64).clamp(lo as i64, hi as i64) as u64)
        .unwrap_or(default)
}

fn trimmed_string(value: Option<&Value>, default: &str) -> String {
    match value {
        Some(Value::String(s)) => s.trim().to_string(),
        _ => default.to_string(),
    }
}

fn truthy(value: Option<&Value>, default: bool) -> bool {
    match value {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().map(|v| v != 0.0).unwrap_or(default),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Null) | None => default,
        Some(_) => true,
    }
}

impl Config {
    /// Build from a parsed JSON value with Python normalisation.
    /// Non-object -> defaults.
    pub fn from_value(value: &Value) -> Self {
        let d = Config::default();
        let Some(obj) = value.as_object() else {
            return d;
        };
        let get = |k: &str| obj.get(k);
        let mut extra = obj.clone();
        for key in KNOWN_KEYS.iter().chain(LEGACY_KEYS.iter()) {
            extra.remove(*key);
        }
        Self {
            feed_url: trimmed_string(get("feed_url"), FEED_URL_PLACEHOLDER),
            feedback_url: trimmed_string(get("feedback_url"), FEEDBACK_URL_PLACEHOLDER),
            feedback_key: trimmed_string(get("feedback_key"), ""),
            min_change_interval_hours: clamp_f64(
                get("min_change_interval_hours"),
                d.min_change_interval_hours,
                0.0,
                24.0 * 30.0,
            ),
            keywords: str_list(get("keywords")),
            queue_size: clamp_u64(get("queue_size"), d.queue_size, 1, u64::MAX / 2),
            max_queue_mb: clamp_f64(get("max_queue_mb"), d.max_queue_mb, 0.0, f64::MAX),
            min_width: clamp_u64(get("min_width"), d.min_width, 1, u64::MAX / 2),
            min_height: clamp_u64(get("min_height"), d.min_height, 1, u64::MAX / 2),
            fallback_min_width: clamp_u64(
                get("fallback_min_width"),
                d.fallback_min_width,
                1,
                u64::MAX / 2,
            ),
            fallback_min_height: clamp_u64(
                get("fallback_min_height"),
                d.fallback_min_height,
                1,
                u64::MAX / 2,
            ),
            refill_max_per_run: clamp_u64(
                get("refill_max_per_run"),
                d.refill_max_per_run,
                1,
                u64::MAX / 2,
            ),
            download_pause_seconds: clamp_f64(
                get("download_pause_seconds"),
                d.download_pause_seconds,
                0.0,
                f64::MAX,
            ),
            history_limit: clamp_u64(get("history_limit"), d.history_limit, 1, u64::MAX / 2),
            day_night_enabled: truthy(get("day_night_enabled"), true),
            day_start_hour: clamp_u64(get("day_start_hour"), d.day_start_hour, 0, 23),
            night_start_hour: clamp_u64(get("night_start_hour"), d.night_start_hour, 0, 23),
            luminance_threshold: clamp_f64(
                get("luminance_threshold"),
                d.luminance_threshold,
                0.0,
                1.0,
            ),
            extra,
        }
    }

    pub fn feed_is_configured(&self) -> bool {
        !self.feed_url.is_empty() && self.feed_url != FEED_URL_PLACEHOLDER
    }
    pub fn feedback_is_configured(&self) -> bool {
        !self.feedback_url.is_empty() && self.feedback_url != FEEDBACK_URL_PLACEHOLDER
    }
}

/// The 18 known config keys (plan section 1.9 lists 18 names).
pub const KNOWN_KEYS: &[&str] = &[
    "feed_url",
    "feedback_url",
    "feedback_key",
    "min_change_interval_hours",
    "keywords",
    "queue_size",
    "max_queue_mb",
    "min_width",
    "min_height",
    "fallback_min_width",
    "fallback_min_height",
    "refill_max_per_run",
    "download_pause_seconds",
    "history_limit",
    "day_night_enabled",
    "day_start_hour",
    "night_start_hour",
    "luminance_threshold",
];

/// Load config merged over defaults. Missing/corrupt/non-object ->
/// defaults. Never writes to the file.
pub fn load_config(path: &Path) -> Config {
    match read_json_value(path) {
        Some(value) => Config::from_value(&value),
        None => Config::default(),
    }
}

/// Refuse-to-overwrite-corrupt guard shared by both save paths.
fn ensure_existing_config_parseable(path: &Path) -> Result<()> {
    if path.exists() {
        match read_json_value(path) {
            Some(Value::Object(_)) => Ok(()),
            _ => Err(CoreError::CorruptConfig {
                path: path.to_path_buf(),
            }),
        }
    } else {
        Ok(())
    }
}

/// Atomically save the whole config. Refuses to overwrite a corrupt
/// existing config.json (the file is left byte-for-byte untouched).
pub fn save_config(path: &Path, config: &Config) -> Result<()> {
    ensure_existing_config_parseable(path)?;
    write_json_atomic(path, config)
}

/// Merge `updates` (a JSON object) into the existing config file,
/// preserving every other key exactly as stored (Python save_settings
/// parity). Refuses over a corrupt existing config.
pub fn update_config_keys(path: &Path, updates: &Map<String, Value>) -> Result<Config> {
    ensure_existing_config_parseable(path)?;
    let mut raw = match read_json_value(path) {
        Some(Value::Object(map)) => map,
        _ => Map::new(),
    };
    for (k, v) in updates {
        raw.insert(k.clone(), v.clone());
    }
    write_json_atomic(path, &Value::Object(raw.clone()))?;
    Ok(Config::from_value(&Value::Object(raw)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn defaults_are_blank_placeholders() {
        let c = Config::default();
        assert!(!c.feed_is_configured());
        assert!(!c.feedback_is_configured());
        assert_eq!(c.feedback_key, "");
        assert_eq!(c.queue_size, 15);
        assert_eq!(c.min_change_interval_hours, 6.0);
        assert_eq!(c.luminance_threshold, 0.45);
        assert!(c.keywords.is_empty());
    }

    #[test]
    fn round_trip_through_json() {
        let c = Config {
            feed_url: "https://example.invalid/manifest.json".into(),
            keywords: vec!["anime".into(), "cars".into()],
            min_change_interval_hours: 4.5,
            ..Config::default()
        };
        let value = serde_json::to_value(&c).unwrap();
        assert_eq!(Config::from_value(&value), c);
        // Serialized form carries exactly the known keys (no extras here).
        let keys: Vec<_> = value.as_object().unwrap().keys().cloned().collect();
        assert_eq!(keys.len(), KNOWN_KEYS.len());
    }

    #[test]
    fn legacy_keys_ignored_unknown_keys_preserved() {
        let c = Config::from_value(&json!({
            "boards": ["x"], "cookies_from_browser": "chrome",
            "future_option": 42, "queue_size": 20
        }));
        assert_eq!(c.queue_size, 20);
        assert!(!c.extra.contains_key("boards"));
        assert!(!c.extra.contains_key("cookies_from_browser"));
        assert_eq!(c.extra.get("future_option"), Some(&json!(42)));
        let out = serde_json::to_value(&c).unwrap();
        assert!(out.get("boards").is_none());
        assert_eq!(out.get("future_option"), Some(&json!(42)));
    }

    #[test]
    fn normalisation_matches_python() {
        let c = Config::from_value(&json!({
            "feed_url": "  https://example.invalid/m.json  ",
            "min_change_interval_hours": "99999",
            "keywords": "cars",
            "queue_size": 0,
            "day_start_hour": 99,
            "night_start_hour": -3,
            "luminance_threshold": 7,
            "max_queue_mb": "nope",
            "day_night_enabled": false
        }));
        assert_eq!(c.feed_url, "https://example.invalid/m.json");
        assert_eq!(c.min_change_interval_hours, 720.0);
        assert_eq!(c.keywords, vec!["cars"]);
        assert_eq!(c.queue_size, 1);
        assert_eq!(c.day_start_hour, 23);
        assert_eq!(c.night_start_hour, 0);
        assert_eq!(c.luminance_threshold, 1.0);
        assert_eq!(c.max_queue_mb, 300.0);
        assert!(!c.day_night_enabled);
    }

    #[test]
    fn missing_and_corrupt_load_as_defaults_without_writing() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("config.json");
        assert_eq!(load_config(&missing), Config::default());
        assert!(!missing.exists(), "load must not create the file");

        let corrupt = tmp.path().join("corrupt.json");
        std::fs::write(&corrupt, "{broken").unwrap();
        assert_eq!(load_config(&corrupt), Config::default());
        assert_eq!(std::fs::read_to_string(&corrupt).unwrap(), "{broken");

        let non_object = tmp.path().join("list.json");
        std::fs::write(&non_object, "[1,2]").unwrap();
        assert_eq!(load_config(&non_object), Config::default());
    }

    #[test]
    fn save_refuses_to_overwrite_corrupt_config() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.json");
        std::fs::write(&path, "{broken json").unwrap();
        let err = save_config(&path, &Config::default()).unwrap_err();
        assert!(matches!(err, CoreError::CorruptConfig { .. }));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{broken json");
        let updates = json!({"queue_size": 9}).as_object().unwrap().clone();
        assert!(update_config_keys(&path, &updates).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{broken json");
    }

    #[test]
    fn save_and_update_preserve_other_keys() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.json");
        std::fs::write(&path, r#"{"queue_size": 15, "custom": "keep-me"}"#).unwrap();
        let updates = json!({"min_change_interval_hours": 2})
            .as_object()
            .unwrap()
            .clone();
        let cfg = update_config_keys(&path, &updates).unwrap();
        assert_eq!(cfg.min_change_interval_hours, 2.0);
        let raw = read_json_value(&path).unwrap();
        assert_eq!(raw.get("custom"), Some(&json!("keep-me")));
        assert_eq!(raw.get("queue_size"), Some(&json!(15)));

        let mut c = load_config(&path);
        c.queue_size = 12;
        save_config(&path, &c).unwrap();
        assert_eq!(load_config(&path).queue_size, 12);
    }
}
