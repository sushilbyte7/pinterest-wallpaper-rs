//! Settings validation + save (plan 1.5 item 38, Python
//! app_ui.validate_settings / save_settings / add_keyword /
//! remove_keyword parity). Invalid values are rejected with a
//! friendly message and nothing is saved; a corrupt config.json is
//! never overwritten; every other key is preserved exactly.
//! Keyword changes are queued on the feedback channel
//! (type="keywords") so they reach the next wallpaper pack.

use crate::config::{load_config, update_config_keys};
use crate::feedback::record_keywords_feedback;
use crate::log::Logger;
use crate::paths::AppPaths;
use crate::store::{read_json_value, str_list};
use chrono::{DateTime, FixedOffset};
use serde_json::{Map, Value};

pub const MAX_KEYWORDS: usize = 30;
pub const MAX_KEYWORD_LENGTH: usize = 60;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsOutcome {
    pub ok: bool,
    pub message: String,
    /// Keywords changed: caller flushes feedback in the background.
    pub feedback_send_needed: bool,
}

impl SettingsOutcome {
    fn new(ok: bool, message: impl Into<String>) -> Self {
        Self {
            ok,
            message: message.into(),
            feedback_send_needed: false,
        }
    }
}

/// Clean a keyword list: trim, drop empties, dedup
/// case-insensitively (first spelling wins), enforce limits.
pub fn validate_keywords(value: &Value) -> Result<Vec<String>, String> {
    let items: Vec<Value> = match value {
        Value::String(_) => vec![value.clone()],
        Value::Array(items) => items.clone(),
        _ => return Err("Keywords must be a list of words.".to_string()),
    };
    let mut cleaned: Vec<String> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    for raw in &items {
        let word = match raw {
            Value::String(s) => s.trim().to_string(),
            Value::Number(n) => n.to_string(),
            _ => continue,
        };
        if word.is_empty() {
            continue;
        }
        if word.chars().count() > MAX_KEYWORD_LENGTH {
            let preview: String = word.chars().take(24).collect();
            return Err(format!(
                "Keyword '{preview}...' is too long (max {MAX_KEYWORD_LENGTH} characters)."
            ));
        }
        let lower = word.to_lowercase();
        if seen.contains(&lower) {
            continue;
        }
        seen.push(lower);
        cleaned.push(word);
    }
    if cleaned.len() > MAX_KEYWORDS {
        return Err(format!("Too many keywords (max {MAX_KEYWORDS})."));
    }
    Ok(cleaned)
}

fn parse_number(value: &Value) -> Option<f64> {
    match value {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
}

/// Validate a settings payload from the UI. On error nothing is
/// saved. Unknown keys in the payload are ignored (Python parity:
/// only the five known settings are read).
pub fn validate_settings(updates: &Value) -> Result<Map<String, Value>, String> {
    let Some(updates) = updates.as_object() else {
        return Err("Settings payload was not understood.".to_string());
    };
    let mut clean = Map::new();
    if let Some(keywords) = updates.get("keywords") {
        clean.insert(
            "keywords".to_string(),
            Value::Array(
                validate_keywords(keywords)?
                    .into_iter()
                    .map(Value::String)
                    .collect(),
            ),
        );
    }
    if let Some(raw) = updates.get("min_change_interval_hours") {
        let interval = parse_number(raw).ok_or(
            "Minimum change interval must be a number of hours \
             (for example 6, or 0 for every startup).",
        )?;
        if !(0.0..=720.0).contains(&interval) {
            return Err("Minimum change interval must be between 0 and 720 hours.".to_string());
        }
        // Store whole hours as an integer, like Python.
        clean.insert(
            "min_change_interval_hours".to_string(),
            if interval == interval.trunc() {
                Value::from(interval as i64)
            } else {
                Value::from(interval)
            },
        );
    }
    if let Some(raw) = updates.get("day_night_enabled") {
        let enabled = match raw {
            Value::Bool(b) => *b,
            Value::Number(n) => n.as_f64().map(|v| v != 0.0).unwrap_or(false),
            Value::String(s) => !s.is_empty(),
            _ => false,
        };
        clean.insert("day_night_enabled".to_string(), Value::Bool(enabled));
    }
    for key in ["day_start_hour", "night_start_hour"] {
        if let Some(raw) = updates.get(key) {
            let label = key.replace('_', " ");
            let hour = match raw {
                Value::Number(n) => {
                    let value = n
                        .as_f64()
                        .ok_or(format!("{label} must be an hour (0-23)."))?;
                    if value != value.trunc() {
                        return Err(format!("{label} must be a whole hour (0-23)."));
                    }
                    value as i64
                }
                Value::String(s) => s
                    .trim()
                    .parse::<i64>()
                    .map_err(|_| format!("{label} must be an hour (0-23)."))?,
                _ => return Err(format!("{label} must be an hour (0-23).")),
            };
            if !(0..=23).contains(&hour) {
                return Err(format!("{label} must be between 0 and 23."));
            }
            clean.insert(key.to_string(), Value::from(hour));
        }
    }
    Ok(clean)
}

/// Validate + atomically save settings to config.json, preserving
/// every other key. Keyword changes queue feedback for Muse.
pub fn save_settings(
    paths: &AppPaths,
    updates: &Value,
    now: DateTime<FixedOffset>,
    log: &Logger,
) -> SettingsOutcome {
    let clean = match validate_settings(updates) {
        Ok(clean) => clean,
        Err(message) => return SettingsOutcome::new(false, message),
    };
    let path = paths.config();
    if path.exists() {
        match read_json_value(&path) {
            Some(Value::Object(_)) => {}
            Some(_) => {
                return SettingsOutcome::new(
                    false,
                    "config.json is not in the expected format, so nothing was saved.",
                )
            }
            None => {
                return SettingsOutcome::new(
                    false,
                    "config.json could not be read, so nothing was saved. \
                     Fix or delete config.json, then try again.",
                )
            }
        }
    }
    let old_keywords = match read_json_value(&path) {
        Some(Value::Object(raw)) if raw.contains_key("keywords") => str_list(raw.get("keywords")),
        _ => Vec::new(),
    };
    if let Err(e) = update_config_keys(&path, &clean) {
        log.error(&format!("Settings save failed: {e}"));
        return SettingsOutcome::new(
            false,
            "config.json could not be read, so nothing was saved. \
             Fix or delete config.json, then try again.",
        );
    }
    let mut outcome = SettingsOutcome::new(true, "Settings saved.");
    if let Some(Value::Array(keywords)) = clean.get("keywords") {
        let keywords: Vec<String> = keywords
            .iter()
            .filter_map(|v| v.as_str().map(|s| s.to_string()))
            .collect();
        if keywords != old_keywords {
            record_keywords_feedback(paths, &keywords, now);
            outcome.feedback_send_needed = true;
        }
    }
    let mut keys: Vec<&str> = clean.keys().map(|k| k.as_str()).collect();
    keys.sort_unstable();
    log.info(&format!(
        "Settings saved from app window: {}",
        if keys.is_empty() {
            "nothing".to_string()
        } else {
            keys.join(", ")
        }
    ));
    outcome
}

pub fn add_keyword(
    paths: &AppPaths,
    word: &str,
    now: DateTime<FixedOffset>,
    log: &Logger,
) -> SettingsOutcome {
    let cfg = load_config(&paths.config());
    let mut combined: Vec<Value> = cfg.keywords.iter().cloned().map(Value::String).collect();
    combined.push(Value::String(word.to_string()));
    let cleaned = match validate_keywords(&Value::Array(combined)) {
        Ok(cleaned) => cleaned,
        Err(message) => return SettingsOutcome::new(false, message),
    };
    if cleaned == cfg.keywords {
        return SettingsOutcome::new(
            false,
            format!("'{}' is already in your keywords.", word.trim()),
        );
    }
    save_settings(paths, &serde_json::json!({"keywords": cleaned}), now, log)
}

pub fn remove_keyword(
    paths: &AppPaths,
    word: &str,
    now: DateTime<FixedOffset>,
    log: &Logger,
) -> SettingsOutcome {
    let cfg = load_config(&paths.config());
    let target = word.trim().to_lowercase();
    let keywords: Vec<String> = cfg
        .keywords
        .iter()
        .filter(|k| k.to_lowercase() != target)
        .cloned()
        .collect();
    if keywords == cfg.keywords {
        return SettingsOutcome::new(false, format!("'{}' is not in your keywords.", word.trim()));
    }
    save_settings(paths, &serde_json::json!({"keywords": keywords}), now, log)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn now() -> DateTime<FixedOffset> {
        DateTime::parse_from_rfc3339("2026-12-23T10:00:00+05:30").unwrap()
    }

    fn harness() -> (tempfile::TempDir, AppPaths, Logger) {
        let tmp = tempfile::tempdir().unwrap();
        let paths = AppPaths::new(tmp.path());
        paths.ensure_dirs().unwrap();
        let log = Logger::new(paths.log(), false, false);
        (tmp, paths, log)
    }

    #[test]
    fn keywords_cleaning_and_limits() {
        assert_eq!(
            validate_keywords(&json!([" Anime ", "anime", "", "cars"])).unwrap(),
            ["Anime", "cars"]
        );
        assert_eq!(validate_keywords(&json!("solo")).unwrap(), ["solo"]);
        assert!(validate_keywords(&json!(42)).is_err());
        let long = "x".repeat(61);
        let err = validate_keywords(&json!([long])).unwrap_err();
        assert!(err.contains("too long (max 60 characters)"), "{err}");
        let many: Vec<String> = (0..31).map(|i| format!("k{i}")).collect();
        let err = validate_keywords(&json!(many)).unwrap_err();
        assert!(err.contains("Too many keywords (max 30)"), "{err}");
        let exactly: Vec<String> = (0..30).map(|i| format!("k{i}")).collect();
        assert_eq!(validate_keywords(&json!(exactly)).unwrap().len(), 30);
    }

    #[test]
    fn settings_validation_matrix() {
        let clean = validate_settings(&json!({
            "min_change_interval_hours": "4.5",
            "day_night_enabled": true,
            "day_start_hour": "7",
            "night_start_hour": 19,
            "unknown_key": "ignored"
        }))
        .unwrap();
        assert_eq!(clean["min_change_interval_hours"], json!(4.5));
        assert_eq!(clean["day_start_hour"], json!(7));
        assert!(!clean.contains_key("unknown_key"));

        // Whole interval stored as integer.
        let clean = validate_settings(&json!({"min_change_interval_hours": 6.0})).unwrap();
        assert_eq!(clean["min_change_interval_hours"], json!(6));

        for (payload, fragment) in [
            (
                json!({"min_change_interval_hours": "abc"}),
                "must be a number",
            ),
            (
                json!({"min_change_interval_hours": -1}),
                "between 0 and 720",
            ),
            (
                json!({"min_change_interval_hours": 721}),
                "between 0 and 720",
            ),
            (json!({"day_start_hour": 24}), "between 0 and 23"),
            (json!({"day_start_hour": -1}), "between 0 and 23"),
            (json!({"night_start_hour": 19.5}), "whole hour"),
            (json!({"night_start_hour": "x"}), "must be an hour"),
        ] {
            let err = validate_settings(&payload).unwrap_err();
            assert!(err.contains(fragment), "{payload} -> {err}");
        }
        assert!(validate_settings(&json!("nope")).is_err());
        assert!(validate_settings(&json!(null)).is_err());
    }

    #[test]
    fn save_preserves_other_keys_and_queues_keyword_feedback() {
        let (_tmp, paths, log) = harness();
        std::fs::write(
            paths.config(),
            r#"{"feed_url": "https://feed.example.invalid/m.json", "custom": 1}"#,
        )
        .unwrap();
        let outcome = save_settings(
            &paths,
            &json!({"keywords": ["anime"], "min_change_interval_hours": 2}),
            now(),
            &log,
        );
        assert!(outcome.ok);
        assert!(
            outcome.feedback_send_needed,
            "keyword change queues feedback"
        );
        let raw = read_json_value(&paths.config()).unwrap();
        assert_eq!(raw["custom"], json!(1), "other keys preserved");
        assert_eq!(
            raw["feed_url"],
            json!("https://feed.example.invalid/m.json")
        );
        assert_eq!(raw["keywords"], json!(["anime"]));
        assert_eq!(raw["min_change_interval_hours"], json!(2));
        // Keywords feedback is local-only, never pending.
        assert_eq!(crate::feedback::pending_feedback_count(&paths), 0);
        assert_eq!(crate::data::load_feedback_queue(&paths).len(), 1);

        // Saving the same keywords again queues nothing new.
        let outcome = save_settings(&paths, &json!({"keywords": ["anime"]}), now(), &log);
        assert!(outcome.ok && !outcome.feedback_send_needed);
        assert_eq!(crate::data::load_feedback_queue(&paths).len(), 1);
    }

    #[test]
    fn save_refuses_corrupt_config_and_invalid_payload() {
        let (_tmp, paths, log) = harness();
        std::fs::write(paths.config(), "{broken").unwrap();
        let outcome = save_settings(&paths, &json!({"keywords": ["x"]}), now(), &log);
        assert!(!outcome.ok);
        assert!(outcome.message.contains("could not be read"));
        assert_eq!(
            std::fs::read_to_string(paths.config()).unwrap(),
            "{broken",
            "corrupt config untouched"
        );

        std::fs::write(paths.config(), "[1,2]").unwrap();
        let outcome = save_settings(&paths, &json!({"keywords": ["x"]}), now(), &log);
        assert!(!outcome.ok);
        assert!(outcome.message.contains("not in the expected format"));

        let outcome = save_settings(&paths, &json!({"day_start_hour": 99}), now(), &log);
        assert!(!outcome.ok, "validation runs before any write");
    }

    #[test]
    fn add_and_remove_keyword() {
        let (_tmp, paths, log) = harness();
        let outcome = add_keyword(&paths, " Anime ", now(), &log);
        assert!(outcome.ok);
        assert_eq!(load_config(&paths.config()).keywords, ["Anime"]);

        let outcome = add_keyword(&paths, "anime", now(), &log);
        assert!(!outcome.ok);
        assert!(outcome.message.contains("already in your keywords"));

        let outcome = remove_keyword(&paths, "ANIME", now(), &log);
        assert!(outcome.ok);
        assert!(load_config(&paths.config()).keywords.is_empty());

        let outcome = remove_keyword(&paths, "anime", now(), &log);
        assert!(!outcome.ok);
        assert!(outcome.message.contains("is not in your keywords"));
    }
}
