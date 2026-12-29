//! Like/dislike feedback (plan 1.3, Python record_feedback /
//! send_pending_feedback parity).
//!
//! Wire payload is EXACTLY {id, category, tags (<=20), pin_url,
//! verdict, ts}; local-only fields (_qid, _attempts, _next_try_at)
//! are stripped before sending. The queue is durable: feedback
//! survives restarts and offline periods, sends in the background
//! with exponential backoff, stops at the first failure (no
//! hammering), and the insert-only key goes as a header when
//! configured. Keyword updates are local-only entries, never POSTed.
//! Placeholder/unconfigured feedback URL = queue locally, no network.

use crate::config::Config;
use crate::data::{
    load_current, load_feed_state, load_feedback_history, load_feedback_queue, load_history,
    load_queue, save_feedback_history, save_feedback_queue,
};
use crate::http::{url_allowed, HttpClient, USER_AGENT};
use crate::lock;
use crate::models::{Current, FeedbackEntry, Verdict};
use crate::paths::AppPaths;
use chrono::{DateTime, FixedOffset};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

pub const FEEDBACK_MAX_PER_RUN: usize = 10;
pub const FEEDBACK_BACKOFF_BASE_SECS: f64 = 60.0;
pub const FEEDBACK_BACKOFF_CAP_SECS: f64 = 6.0 * 3600.0;
pub const FEEDBACK_HISTORY_LIMIT: usize = 1000;
pub const MAX_TAGS: usize = 20;

static QID_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Unique queue id (Python uuid4 hex shape: 32 hex chars).
fn new_qid(seed: &str) -> String {
    let n = QID_COUNTER.fetch_add(1, Ordering::Relaxed);
    let material = format!(
        "{seed}|{}|{}|{n}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    let digest = Sha256::digest(material.as_bytes());
    digest.iter().take(16).map(|b| format!("{b:02x}")).collect()
}

fn pin_url_of(current: &Current) -> String {
    if !current.pin_url.is_empty() {
        current.pin_url.clone()
    } else if !current.pin_id.is_empty() {
        format!("https://www.pinterest.com/pin/{}/", current.pin_id)
    } else {
        String::new()
    }
}

/// Queue like/dislike feedback for `current` (or the stored current
/// wallpaper) and log it in feedback-history. Returns the queued
/// entry, or None when no wallpaper has been set / it has no id.
/// Sending is the caller's job; the queue is durable either way.
pub fn record_feedback(
    paths: &AppPaths,
    verdict: Verdict,
    current: Option<&Current>,
    now: DateTime<FixedOffset>,
) -> Option<FeedbackEntry> {
    let stored;
    let current = match current {
        Some(c) => c,
        None => {
            stored = load_current(paths)?;
            &stored
        }
    };
    if current.file.is_empty() {
        return None;
    }
    let wallpaper_id = if !current.id.trim().is_empty() {
        current.id.trim().to_string()
    } else {
        current.key.trim().to_string()
    };
    if wallpaper_id.is_empty() {
        return None;
    }
    let category = if !current.category.is_empty() {
        current.category.clone()
    } else {
        current.source.clone()
    };
    let entry = FeedbackEntry {
        id: wallpaper_id.clone(),
        category,
        tags: current.tags.iter().take(MAX_TAGS).cloned().collect(),
        pin_url: pin_url_of(current),
        verdict: Some(verdict),
        ts: now.to_rfc3339_opts(chrono::SecondsFormat::Secs, false),
        qid: new_qid(&wallpaper_id),
        ..Default::default()
    };
    let _guard = lock::acquire(&paths.lock(), lock::DEFAULT_TIMEOUT).ok()?;
    let mut queue = load_feedback_queue(paths);
    queue.push(entry.clone());
    save_feedback_queue(paths, &queue).ok()?;
    let mut history = load_feedback_history(paths);
    let mut hist_entry = entry.clone();
    hist_entry.sent = Some(false);
    history.push(hist_entry);
    trim_history(&mut history);
    save_feedback_history(paths, &history).ok()?;
    Some(entry)
}

/// "I Like This Wallpaper": feedback only - no save, no pause, no
/// wallpaper change (that is what Keep is for).
pub fn like_current(paths: &AppPaths, now: DateTime<FixedOffset>) -> Option<FeedbackEntry> {
    record_feedback(paths, Verdict::Like, None, now)
}

/// Record a taste-keywords update locally. The feedback endpoint
/// only accepts like/dislike verdicts, so keywords entries are
/// local_only: kept for the record, never POSTed, never counted
/// as pending.
pub fn record_keywords_feedback(
    paths: &AppPaths,
    keywords: &[String],
    now: DateTime<FixedOffset>,
) -> Option<FeedbackEntry> {
    let entry = FeedbackEntry {
        ts: now.to_rfc3339_opts(chrono::SecondsFormat::Secs, false),
        entry_type: Some("keywords".to_string()),
        keywords: Some(keywords.to_vec()),
        local_only: true,
        qid: new_qid("keywords"),
        ..Default::default()
    };
    let _guard = lock::acquire(&paths.lock(), lock::DEFAULT_TIMEOUT).ok()?;
    let mut queue = load_feedback_queue(paths);
    queue.push(entry.clone());
    save_feedback_queue(paths, &queue).ok()?;
    let mut history = load_feedback_history(paths);
    let mut hist_entry = entry.clone();
    hist_entry.sent = Some(false);
    history.push(hist_entry);
    trim_history(&mut history);
    save_feedback_history(paths, &history).ok()?;
    Some(entry)
}

fn trim_history(history: &mut Vec<FeedbackEntry>) {
    if history.len() > FEEDBACK_HISTORY_LIMIT {
        let excess = history.len() - FEEDBACK_HISTORY_LIMIT;
        history.drain(..excess);
    }
}

/// Entries waiting to be POSTed (local-only keywords excluded).
pub fn pending_feedback_count(paths: &AppPaths) -> usize {
    load_feedback_queue(paths)
        .iter()
        .filter(|e| !e.local_only)
        .count()
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FeedbackCounts {
    pub liked: usize,
    pub disliked: usize,
    pub sent: usize,
    pub pending: usize,
}

pub fn feedback_counts(paths: &AppPaths) -> FeedbackCounts {
    let history = load_feedback_history(paths);
    FeedbackCounts {
        liked: history
            .iter()
            .filter(|e| e.verdict == Some(Verdict::Like))
            .count(),
        disliked: history
            .iter()
            .filter(|e| e.verdict == Some(Verdict::Dislike))
            .count(),
        sent: history.iter().filter(|e| e.sent == Some(true)).count(),
        pending: pending_feedback_count(paths),
    }
}

/// The exact wire payload: only these six keys, tags capped at 20.
pub fn feedback_payload(entry: &FeedbackEntry) -> Value {
    json!({
        "id": entry.id,
        "category": entry.category,
        "tags": entry.tags.iter().take(MAX_TAGS).collect::<Vec<_>>(),
        "pin_url": entry.pin_url,
        "verdict": match entry.verdict {
            Some(Verdict::Like) => "like",
            Some(Verdict::Dislike) => "dislike",
            None => "",
        },
        "ts": entry.ts,
    })
}

/// Queue telemetry payload: how much is left, so the curator can
/// publish the next pack before the queue runs dry. No personal
/// data: counts, feed version and current wallpaper id only.
pub fn telemetry_payload(
    paths: &AppPaths,
    cfg: &Config,
    event: &str,
    now: DateTime<FixedOffset>,
) -> Value {
    let feed = load_feed_state(paths);
    json!({
        "type": "telemetry",
        "event": event,
        "queue_count": load_queue(paths).len(),
        "queue_size": cfg.queue_size,
        "feed_version": feed.version,
        "feed_total": feed.total,
        "used_count": load_history(paths).len(),
        "current_id": load_current(paths).map(|c| c.id).unwrap_or_default(),
        "ts": now.to_rfc3339_opts(chrono::SecondsFormat::Secs, false),
    })
}

/// Best-effort telemetry POST on the feedback channel. Never queued
/// (stale counts are useless), never blocks or fails the caller.
pub fn send_telemetry(
    paths: &AppPaths,
    cfg: &Config,
    http: &dyn HttpClient,
    event: &str,
    now: DateTime<FixedOffset>,
) -> bool {
    if !cfg.feedback_is_configured() || !url_allowed(cfg.feedback_url.trim()) {
        return false;
    }
    let mut headers = vec![("User-Agent".to_string(), USER_AGENT.to_string())];
    let key = cfg.feedback_key.trim();
    if !key.is_empty() {
        headers.push(("X-Feedback-Key".to_string(), key.to_string()));
    }
    let body = telemetry_payload(paths, cfg, event, now).to_string();
    matches!(
        http.post_json(cfg.feedback_url.trim(), &headers, body.as_bytes(), Duration::from_secs(10)),
        Ok(r) if r.is_success()
    )
}

/// Backoff after `attempts` failed sends: 60s doubled per attempt,
/// capped at 6 hours (Python FEEDBACK_BACKOFF_*).
pub fn backoff_seconds(attempts: u64) -> f64 {
    let exp = attempts.saturating_sub(1).min(20) as i32;
    (FEEDBACK_BACKOFF_BASE_SECS * 2f64.powi(exp)).min(FEEDBACK_BACKOFF_CAP_SECS)
}

/// POST queued feedback, one JSON object per entry. Returns how many
/// were sent. Sent entries leave the queue and are marked sent in
/// history; on the first failure the run stops, that entry stays
/// queued with exponential backoff, the rest wait. Unconfigured /
/// non-HTTPS endpoint = no network, queue stays. Never panics.
/// `force` ignores backoff due-times (manual/test send).
pub fn send_pending_feedback(
    paths: &AppPaths,
    cfg: &Config,
    http: &dyn HttpClient,
    now_epoch: f64,
    force: bool,
) -> usize {
    send_pending_feedback_limited(paths, cfg, http, now_epoch, force, FEEDBACK_MAX_PER_RUN)
}

pub fn send_pending_feedback_limited(
    paths: &AppPaths,
    cfg: &Config,
    http: &dyn HttpClient,
    now_epoch: f64,
    force: bool,
    max_per_run: usize,
) -> usize {
    let queue: Vec<FeedbackEntry> = load_feedback_queue(paths)
        .into_iter()
        .filter(|e| !e.local_only)
        .collect();
    if queue.is_empty() {
        return 0;
    }
    if !cfg.feedback_is_configured() {
        return 0; // placeholder: queue locally only, no error spam
    }
    let url = cfg.feedback_url.trim();
    if !url_allowed(url) {
        return 0; // must be HTTPS (localhost excepted); stays queued
    }
    let due: Vec<&FeedbackEntry> = queue
        .iter()
        .filter(|e| force || e.next_try_at <= now_epoch)
        .collect();
    if due.is_empty() {
        return 0; // backed off
    }
    // One sender at a time across processes; if another is active,
    // leave it to them.
    let send_lock_path = paths.data_dir().join(".feedback-send.lock");
    let Ok(_send_guard) = lock::acquire(&send_lock_path, Duration::ZERO) else {
        return 0;
    };

    let mut headers = vec![("User-Agent".to_string(), USER_AGENT.to_string())];
    let key = cfg.feedback_key.trim();
    if !key.is_empty() {
        // Insert-only key, header only - never in the body or URL.
        headers.push(("X-Feedback-Key".to_string(), key.to_string()));
    }

    let mut sent_qids: Vec<String> = Vec::new();
    let mut failed: Option<(String, u64, f64)> = None;
    for entry in due.iter().take(max_per_run.max(1)) {
        let body = feedback_payload(entry).to_string();
        let result = http.post_json(url, &headers, body.as_bytes(), Duration::from_secs(10));
        match result {
            Ok(response) if response.is_success() => {
                sent_qids.push(entry.qid.clone());
            }
            _ => {
                let attempts = entry.attempts + 1;
                failed = Some((
                    entry.qid.clone(),
                    attempts,
                    now_epoch + backoff_seconds(attempts),
                ));
                break; // stop at first failure, no hammering
            }
        }
    }

    if !sent_qids.is_empty() || failed.is_some() {
        // Re-read under the main lock so entries recorded while we
        // were sending are not lost.
        if let Ok(_guard) = lock::acquire(&paths.lock(), lock::DEFAULT_TIMEOUT) {
            let fresh = load_feedback_queue(paths);
            let mut kept = Vec::new();
            for mut entry in fresh {
                if !entry.qid.is_empty() && sent_qids.contains(&entry.qid) {
                    continue;
                }
                if let Some((qid, attempts, next_try)) = &failed {
                    if &entry.qid == qid {
                        entry.attempts = *attempts;
                        entry.next_try_at = *next_try;
                    }
                }
                kept.push(entry);
            }
            let _ = save_feedback_queue(paths, &kept);
            if !sent_qids.is_empty() {
                let mut history = load_feedback_history(paths);
                for entry in history.iter_mut() {
                    if sent_qids.contains(&entry.qid) {
                        entry.sent = Some(true);
                        entry.extra.insert(
                            "sent_at".to_string(),
                            Value::String(
                                chrono::Local::now()
                                    .to_rfc3339_opts(chrono::SecondsFormat::Secs, false),
                            ),
                        );
                    }
                }
                let _ = save_feedback_history(paths, &history);
            }
        }
    }
    sent_qids.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::save_current;
    use crate::http::{HttpError, HttpResponse};
    use std::cell::RefCell;

    fn now() -> DateTime<FixedOffset> {
        DateTime::parse_from_rfc3339("2026-12-23T10:00:00+05:30").unwrap()
    }

    fn setup_current() -> (tempfile::TempDir, AppPaths) {
        let tmp = tempfile::tempdir().unwrap();
        let paths = AppPaths::new(tmp.path());
        paths.ensure_dirs().unwrap();
        save_current(
            &paths,
            &Current {
                file: "wp-a.jpg".into(),
                id: "wp-a".into(),
                key: "wp-a".into(),
                pin_url: "https://www.pinterest.com/pin/42/".into(),
                category: "anime".into(),
                tags: (0..25).map(|i| format!("t{i}")).collect(),
                ..Default::default()
            },
        )
        .unwrap();
        (tmp, paths)
    }

    type RecordedRequest = (String, Vec<(String, String)>, String);

    #[derive(Default)]
    struct FakePost {
        /// Queue of outcomes: Ok(status) or Err.
        outcomes: RefCell<Vec<Result<u16, String>>>,
        requests: RefCell<Vec<RecordedRequest>>,
    }
    impl HttpClient for FakePost {
        fn get(
            &self,
            _u: &str,
            _h: &[(String, String)],
            _m: usize,
            _t: Duration,
        ) -> Result<HttpResponse, HttpError> {
            Err(HttpError::Transport("not used".into()))
        }
        fn post_json(
            &self,
            url: &str,
            headers: &[(String, String)],
            body: &[u8],
            _t: Duration,
        ) -> Result<HttpResponse, HttpError> {
            self.requests.borrow_mut().push((
                url.to_string(),
                headers.to_vec(),
                String::from_utf8_lossy(body).into_owned(),
            ));
            let mut outcomes = self.outcomes.borrow_mut();
            let outcome = if outcomes.is_empty() {
                Ok(200)
            } else {
                outcomes.remove(0)
            };
            match outcome {
                Ok(status) => Ok(HttpResponse {
                    status,
                    body: Vec::new(),
                }),
                Err(e) => Err(HttpError::Transport(e)),
            }
        }
    }

    fn cfg_feedback() -> Config {
        Config {
            feedback_url: "https://feedback.example.invalid/insert".into(),
            feedback_key: "insert-only-test-key".into(),
            ..Config::default()
        }
    }

    #[test]
    fn record_like_queues_durable_payload_tags_capped() {
        let (_tmp, paths) = setup_current();
        let entry = like_current(&paths, now()).unwrap();
        assert_eq!(entry.verdict, Some(Verdict::Like));
        assert_eq!(entry.tags.len(), 20, "tags capped at 20");
        assert_eq!(entry.qid.len(), 32);
        // Durable on disk + history.
        assert_eq!(load_feedback_queue(&paths).len(), 1);
        assert_eq!(load_feedback_history(&paths).len(), 1);
        assert_eq!(pending_feedback_count(&paths), 1);
        let counts = feedback_counts(&paths);
        assert_eq!((counts.liked, counts.disliked, counts.pending), (1, 0, 1));
        // Wire payload: exactly six keys, no local fields.
        let payload = feedback_payload(&entry);
        let keys: Vec<_> = payload.as_object().unwrap().keys().cloned().collect();
        assert_eq!(keys.len(), 6);
        assert_eq!(payload["verdict"], "like");
        assert_eq!(payload["pin_url"], "https://www.pinterest.com/pin/42/");
        assert!(payload.get("_qid").is_none());
    }

    #[test]
    fn record_without_current_is_none() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = AppPaths::new(tmp.path());
        paths.ensure_dirs().unwrap();
        assert!(like_current(&paths, now()).is_none());
        assert_eq!(pending_feedback_count(&paths), 0);
    }

    #[test]
    fn keywords_feedback_local_only_never_sent_or_pending() {
        let (_tmp, paths) = setup_current();
        record_keywords_feedback(&paths, &["anime".into(), "cars".into()], now()).unwrap();
        assert_eq!(load_feedback_queue(&paths).len(), 1);
        assert_eq!(pending_feedback_count(&paths), 0, "local-only excluded");
        let http = FakePost::default();
        assert_eq!(
            send_pending_feedback(&paths, &cfg_feedback(), &http, 1_000_000.0, true),
            0
        );
        assert!(http.requests.borrow().is_empty(), "never POSTed");
        assert_eq!(load_feedback_queue(&paths).len(), 1, "kept for the record");
    }

    #[test]
    fn send_success_clears_queue_marks_history_sends_key_header() {
        let (_tmp, paths) = setup_current();
        like_current(&paths, now()).unwrap();
        record_feedback(&paths, Verdict::Dislike, None, now()).unwrap();
        let http = FakePost::default();
        let sent = send_pending_feedback(&paths, &cfg_feedback(), &http, 1_000_000.0, false);
        assert_eq!(sent, 2);
        assert_eq!(pending_feedback_count(&paths), 0);
        let counts = feedback_counts(&paths);
        assert_eq!((counts.liked, counts.disliked, counts.sent), (1, 1, 2));
        let requests = http.requests.borrow();
        assert_eq!(requests.len(), 2);
        let (url, headers, body) = &requests[0];
        assert_eq!(url, "https://feedback.example.invalid/insert");
        assert!(headers
            .iter()
            .any(|(n, v)| n == "X-Feedback-Key" && v == "insert-only-test-key"));
        assert!(!body.contains("insert-only-test-key"), "key never in body");
        let parsed: Value = serde_json::from_str(body).unwrap();
        assert_eq!(parsed.as_object().unwrap().len(), 6);
    }

    #[test]
    fn send_offline_keeps_queue_with_backoff_and_stops_at_first_failure() {
        let (_tmp, paths) = setup_current();
        like_current(&paths, now()).unwrap();
        record_feedback(&paths, Verdict::Dislike, None, now()).unwrap();
        let http = FakePost {
            outcomes: RefCell::new(vec![Err("offline".into()), Ok(200)]),
            ..Default::default()
        };
        let sent = send_pending_feedback(&paths, &cfg_feedback(), &http, 1_000_000.0, false);
        assert_eq!(sent, 0);
        assert_eq!(http.requests.borrow().len(), 1, "stops at first failure");
        let queue = load_feedback_queue(&paths);
        assert_eq!(queue.len(), 2, "nothing lost offline");
        assert_eq!(queue[0].attempts, 1);
        assert_eq!(queue[0].next_try_at, 1_000_000.0 + 60.0);
        assert_eq!(queue[1].attempts, 0, "second entry untouched");

        // Backed off: immediate retry sends nothing (entry 2 is due
        // though - it was never attempted - so it goes out alone).
        let http2 = FakePost::default();
        let sent = send_pending_feedback(&paths, &cfg_feedback(), &http2, 1_000_030.0, false);
        assert_eq!(sent, 1, "only the due entry is attempted");
        assert_eq!(pending_feedback_count(&paths), 1);

        // After backoff expires the failed entry sends.
        let http3 = FakePost::default();
        let sent = send_pending_feedback(&paths, &cfg_feedback(), &http3, 1_000_061.0, false);
        assert_eq!(sent, 1);
        assert_eq!(pending_feedback_count(&paths), 0);
    }

    #[test]
    fn send_http_error_status_counts_as_failure() {
        let (_tmp, paths) = setup_current();
        like_current(&paths, now()).unwrap();
        let http = FakePost {
            outcomes: RefCell::new(vec![Ok(500)]),
            ..Default::default()
        };
        assert_eq!(
            send_pending_feedback(&paths, &cfg_feedback(), &http, 100.0, false),
            0
        );
        assert_eq!(load_feedback_queue(&paths)[0].attempts, 1);
    }

    #[test]
    fn send_unconfigured_or_non_https_is_noop() {
        let (_tmp, paths) = setup_current();
        like_current(&paths, now()).unwrap();
        let http = FakePost::default();
        // Placeholder URL.
        assert_eq!(
            send_pending_feedback(&paths, &Config::default(), &http, 100.0, true),
            0
        );
        // Plain HTTP non-localhost refused.
        let cfg = Config {
            feedback_url: "http://example.invalid/insert".into(),
            ..Config::default()
        };
        assert_eq!(send_pending_feedback(&paths, &cfg, &http, 100.0, true), 0);
        assert!(http.requests.borrow().is_empty());
        assert_eq!(pending_feedback_count(&paths), 1, "stays queued");
    }

    #[test]
    fn telemetry_payload_and_send() {
        let (_tmp, paths) = setup_current();
        crate::data::save_feed_state(&paths, "2026-12-29-pack-003", 30).unwrap();
        crate::data::save_history(&paths, &["a".into(), "b".into()]).unwrap();
        let cfg = cfg_feedback();
        let payload = telemetry_payload(&paths, &cfg, "startup", now());
        assert_eq!(payload["type"], "telemetry");
        assert_eq!(payload["event"], "startup");
        assert_eq!(payload["queue_count"], 0);
        assert_eq!(payload["feed_version"], "2026-12-29-pack-003");
        assert_eq!(payload["feed_total"], 30);
        assert_eq!(payload["used_count"], 2);
        assert_eq!(payload["current_id"], "wp-a");
        let http = FakePost::default();
        assert!(send_telemetry(&paths, &cfg, &http, "change", now()));
        assert_eq!(http.requests.borrow().len(), 1);
        // Unconfigured: no network.
        let http2 = FakePost::default();
        assert!(!send_telemetry(
            &paths,
            &Config::default(),
            &http2,
            "change",
            now()
        ));
        assert!(http2.requests.borrow().is_empty());
    }

    #[test]
    fn backoff_doubles_and_caps() {
        assert_eq!(backoff_seconds(1), 60.0);
        assert_eq!(backoff_seconds(2), 120.0);
        assert_eq!(backoff_seconds(3), 240.0);
        assert_eq!(backoff_seconds(100), 6.0 * 3600.0);
    }

    #[test]
    fn send_respects_max_per_run() {
        let (_tmp, paths) = setup_current();
        for _ in 0..12 {
            like_current(&paths, now()).unwrap();
        }
        let http = FakePost::default();
        let sent = send_pending_feedback(&paths, &cfg_feedback(), &http, 100.0, false);
        assert_eq!(sent, FEEDBACK_MAX_PER_RUN);
        assert_eq!(pending_feedback_count(&paths), 2);
    }
}
