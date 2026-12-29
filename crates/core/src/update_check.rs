//! Update checking (plan 1.4 item 27, 1.7 item 52): daily throttle,
//! per-version snooze, one announcement per new version. Check-only
//! in Step 5; downloading/installing is Step 9 (official Tauri
//! updater vs ported zip updater is decision Q6 in the plan).
//!
//! State lives in `data/update-state.json`, same shape the Python
//! updater writes (`last_check`, `snoozed_version`, `available`), so
//! a snooze recorded by either app is honoured by the other.

use crate::data::{load_update_state, save_update_state};
use crate::http::{url_allowed, HttpClient, USER_AGENT};
use crate::models::{AvailableUpdate, UpdateState};
use crate::paths::AppPaths;
use serde_json::Value;
use std::collections::HashSet;
use std::time::Duration;

/// At most one automatic check per day (manual checks force).
pub const CHECK_INTERVAL_SECS: f64 = 24.0 * 3600.0;

/// GitHub Releases "latest" endpoint. Placeholder until the public
/// repo exists (plan Steps 9-10): while unconfigured, checks are a
/// safe no-op and never claim "you are on the latest version".
/// No token: public repo, read-only (Python updater parity).
pub const RELEASES_API_URL: &str =
    "https://api.github.com/repos/sushilbyte7/pinterest-wallpaper-rs/releases/latest";

pub fn endpoint_configured() -> bool {
    !RELEASES_API_URL.contains("example.invalid")
}

/// One release-notes category: "Enhancements (2)" + its bullets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoteCategory {
    pub title: String,
    pub items: Vec<String>,
}

/// Parse categorized release notes for the Settings update card.
/// Accepted shape (GitHub release body / latest.json notes):
///
/// ```text
/// ## Enhancements
/// - Previous wallpaper button
/// - Click a thumbnail to set it now
///
/// ## Fixes
/// - Something real
/// ```
///
/// Headings may be `## Title`, `Title:`, or `Title (n)`; bullets
/// `-`, `*`, or `•`. Plain notes with no category headings return
/// an empty vec so the UI falls back to showing the raw text.
/// Empty categories are dropped; counts come from the bullets
/// actually present, never from a number written in the heading.
pub fn parse_release_notes(notes: &str) -> Vec<NoteCategory> {
    fn heading(line: &str) -> Option<String> {
        let text = line.trim();
        let title = if let Some(rest) = text.strip_prefix('#') {
            rest.trim_start_matches('#').trim()
        } else if let Some(rest) = text.strip_suffix(':') {
            // "Enhancements:" - only short, word-like headings.
            let rest = rest.trim();
            if rest.is_empty() || rest.split_whitespace().count() > 3 {
                return None;
            }
            rest
        } else if text.ends_with(')') {
            // "Enhancements (3)"
            let open = text.rfind('(')?;
            let inside = &text[open + 1..text.len() - 1];
            if inside.is_empty() || !inside.chars().all(|c| c.is_ascii_digit()) {
                return None;
            }
            text[..open].trim()
        } else {
            return None;
        };
        let title = title.trim().trim_end_matches(':').trim();
        if title.is_empty() || title.len() > 40 {
            None
        } else {
            Some(title.to_string())
        }
    }

    let mut categories: Vec<NoteCategory> = Vec::new();
    for line in notes.lines() {
        let text = line.trim();
        if text.is_empty() {
            continue;
        }
        if let Some(title) = heading(text) {
            // A repeated heading merges into the first category.
            if !categories.iter().any(|c| c.title == title) {
                categories.push(NoteCategory {
                    title,
                    items: Vec::new(),
                });
            }
            continue;
        }
        let bullet = text
            .strip_prefix("- ")
            .or_else(|| text.strip_prefix("* "))
            .or_else(|| text.strip_prefix("\u{2022} "))
            .map(str::trim);
        if let (Some(item), Some(current)) = (bullet, categories.last_mut()) {
            if !item.is_empty() {
                current.items.push(item.to_string());
            }
        }
        // Non-bullet lines (intro/footer text) are ignored here;
        // the UI still has the raw notes as fallback.
    }
    categories.retain(|c| !c.items.is_empty());
    categories
}

/// Mark the What's-new card for `version` as seen (dismissed).
pub fn dismiss_whats_new(paths: &AppPaths, version: &str) {
    let mut state = load_update_state(paths);
    state.whats_new_seen_version = Some(version.to_string());
    let _ = save_update_state(paths, &state);
}

/// Parse "v1.2.3" / "1.2" / "1.2.0-beta" into numeric components.
/// Non-numeric or empty input -> None (never treated as newer).
pub fn parse_version(version: &str) -> Option<Vec<u64>> {
    let text = version.trim().trim_start_matches(['v', 'V']);
    if text.is_empty() {
        return None;
    }
    let mut parts = Vec::new();
    for part in text.split('.') {
        let digits: String = part.chars().take_while(|c| c.is_ascii_digit()).collect();
        if digits.is_empty() {
            return None;
        }
        parts.push(digits.parse::<u64>().ok()?);
    }
    Some(parts)
}

/// Is `candidate` strictly newer than `current`? Component-wise,
/// missing components count as 0 (1.2 == 1.2.0, 1.2.1 > 1.2).
pub fn is_newer(candidate: &str, current: &str) -> bool {
    let (Some(candidate), Some(current)) = (parse_version(candidate), parse_version(current))
    else {
        return false;
    };
    let len = candidate.len().max(current.len());
    for i in 0..len {
        let a = candidate.get(i).copied().unwrap_or(0);
        let b = current.get(i).copied().unwrap_or(0);
        if a != b {
            return a > b;
        }
    }
    false
}

/// Daily throttle: due when forced, never checked, a day has passed,
/// or the clock moved backwards (never lock checking out forever).
pub fn should_check(state: &UpdateState, now_epoch: f64, force: bool) -> bool {
    if force {
        return true;
    }
    match state.last_check {
        None => true,
        Some(last) => last > now_epoch || now_epoch - last >= CHECK_INTERVAL_SECS,
    }
}

/// The update to offer right now: known, strictly newer than the
/// installed version, and not the snoozed version.
pub fn pending_version(state: &UpdateState, current_version: &str) -> Option<String> {
    let available = state.available.as_ref()?;
    if available.version.is_empty() || !is_newer(&available.version, current_version) {
        return None;
    }
    if state.snoozed_version.as_deref() == Some(available.version.as_str()) {
        return None;
    }
    Some(available.version.clone())
}

/// "Later": this version is never offered/announced again; the next
/// version still is.
pub fn snooze(state: &mut UpdateState, version: &str) {
    state.snoozed_version = Some(version.to_string());
}

/// Record a completed check (even a failed fetch counts, so a broken
/// network does not turn into a check every hour). `available: None`
/// clears any previously known update (e.g. release withdrawn).
pub fn record_check(state: &mut UpdateState, now_epoch: f64, available: Option<AvailableUpdate>) {
    state.last_check = Some(now_epoch);
    state.available = available;
}

/// One notification per new version per tray run; snoozed versions
/// are already filtered out by `pending_version`.
pub fn should_announce(version: &str, announced: &HashSet<String>) -> bool {
    !announced.contains(version)
}

/// Parse a GitHub Releases "latest" payload into the stored shape.
/// Only HTTPS asset URLs are kept (plan section 4: downloads only
/// from the repo's HTTPS release URLs - enforced again at install).
pub fn parse_release(payload: &Value) -> Option<AvailableUpdate> {
    let tag = payload.get("tag_name")?.as_str()?.trim();
    let version = tag.trim_start_matches(['v', 'V']).to_string();
    parse_version(&version)?;
    let mut zip_url = String::new();
    let mut sha256_url = String::new();
    if let Some(assets) = payload.get("assets").and_then(Value::as_array) {
        for asset in assets {
            let (Some(name), Some(url)) = (
                asset.get("name").and_then(Value::as_str),
                asset.get("browser_download_url").and_then(Value::as_str),
            ) else {
                continue;
            };
            if !url_allowed(url) {
                continue;
            }
            let lower = name.to_ascii_lowercase();
            if lower.ends_with(".zip") && zip_url.is_empty() {
                zip_url = url.to_string();
            } else if lower.ends_with(".sha256") && sha256_url.is_empty() {
                sha256_url = url.to_string();
            }
        }
    }
    Some(AvailableUpdate {
        version,
        zip_url,
        sha256_url,
        notes: payload
            .get("body")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        extra: Default::default(),
    })
}

/// Check for an update (throttled unless `force`), persist the
/// result, and return the version to offer, if any. Offline /
/// unconfigured / malformed responses never error: the previously
/// known pending update (if any) is returned unchanged.
pub fn check_for_update(
    paths: &AppPaths,
    http: &dyn HttpClient,
    current_version: &str,
    now_epoch: f64,
    force: bool,
) -> Option<String> {
    check_for_update_at(
        paths,
        http,
        RELEASES_API_URL,
        current_version,
        now_epoch,
        force,
    )
}

/// Endpoint-injectable variant (tests; Step 9 wires the real repo).
pub fn check_for_update_at(
    paths: &AppPaths,
    http: &dyn HttpClient,
    endpoint: &str,
    current_version: &str,
    now_epoch: f64,
    force: bool,
) -> Option<String> {
    let mut state = load_update_state(paths);
    if endpoint.contains("example.invalid") || !url_allowed(endpoint) {
        return pending_version(&state, current_version);
    }
    if !should_check(&state, now_epoch, force) {
        return pending_version(&state, current_version);
    }
    let headers = vec![
        ("User-Agent".to_string(), USER_AGENT.to_string()),
        (
            "Accept".to_string(),
            "application/vnd.github+json".to_string(),
        ),
    ];
    let fetched = http
        .get(endpoint, &headers, 1024 * 1024, Duration::from_secs(15))
        .ok()
        .filter(|r| r.is_success())
        .and_then(|r| serde_json::from_slice::<Value>(&r.body).ok())
        .and_then(|payload| parse_release(&payload));
    match fetched {
        Some(available) => {
            // Keep a newer release for the update offer, and also
            // keep the just-installed release's categorized notes
            // until its What's-new card is dismissed.
            let keep = if is_newer(&available.version, current_version)
                || (available.version == current_version
                    && state.whats_new_seen_version.as_deref() != Some(available.version.as_str())
                    && !parse_release_notes(&available.notes).is_empty())
            {
                Some(available)
            } else {
                None
            };
            record_check(&mut state, now_epoch, keep);
            let _ = save_update_state(paths, &state);
        }
        None => {
            // Failed fetch still stamps last_check (throttle), but
            // keeps any previously known available update.
            state.last_check = Some(now_epoch);
            let _ = save_update_state(paths, &state);
        }
    }
    pending_version(&state, current_version)
}

/// Detailed result of a manual check, so the UI can honestly show
/// "latest" vs "available" vs "could not check" (a failed fetch must
/// never read as "you are on the latest version").
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckOutcome {
    Available(String),
    Latest,
    Failed,
}

pub fn check_for_update_detailed(
    paths: &AppPaths,
    http: &dyn HttpClient,
    current_version: &str,
    now_epoch: f64,
) -> CheckOutcome {
    check_for_update_detailed_at(paths, http, RELEASES_API_URL, current_version, now_epoch)
}

pub fn check_for_update_detailed_at(
    paths: &AppPaths,
    http: &dyn HttpClient,
    endpoint: &str,
    current_version: &str,
    now_epoch: f64,
) -> CheckOutcome {
    let mut state = load_update_state(paths);
    if endpoint.contains("example.invalid") || !url_allowed(endpoint) {
        return CheckOutcome::Failed;
    }
    let headers = vec![
        ("User-Agent".to_string(), USER_AGENT.to_string()),
        (
            "Accept".to_string(),
            "application/vnd.github+json".to_string(),
        ),
    ];
    let fetched = http
        .get(endpoint, &headers, 1024 * 1024, Duration::from_secs(15))
        .ok()
        .filter(|r| r.is_success())
        .and_then(|r| serde_json::from_slice::<Value>(&r.body).ok())
        .and_then(|payload| parse_release(&payload));
    match fetched {
        Some(available) => {
            // Keep a newer release for the update offer, and also
            // keep the just-installed release's categorized notes
            // until its What's-new card is dismissed.
            let keep = if is_newer(&available.version, current_version)
                || (available.version == current_version
                    && state.whats_new_seen_version.as_deref() != Some(available.version.as_str())
                    && !parse_release_notes(&available.notes).is_empty())
            {
                Some(available)
            } else {
                None
            };
            record_check(&mut state, now_epoch, keep);
            let _ = save_update_state(paths, &state);
            match pending_version(&state, current_version) {
                Some(v) => CheckOutcome::Available(v),
                None => CheckOutcome::Latest,
            }
        }
        None => {
            state.last_check = Some(now_epoch);
            let _ = save_update_state(paths, &state);
            CheckOutcome::Failed
        }
    }
}

/// Snooze the currently pending version, if any. Returns it.
pub fn snooze_pending(paths: &AppPaths, current_version: &str) -> Option<String> {
    let mut state = load_update_state(paths);
    let version = pending_version(&state, current_version)?;
    snooze(&mut state, &version);
    let _ = save_update_state(paths, &state);
    Some(version)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::{HttpError, HttpResponse};
    use serde_json::json;
    use std::cell::RefCell;

    #[test]
    fn version_parsing_and_comparison() {
        assert_eq!(parse_version("v1.2.3"), Some(vec![1, 2, 3]));
        assert_eq!(parse_version("1.2"), Some(vec![1, 2]));
        assert_eq!(parse_version("1.2.0-beta"), Some(vec![1, 2, 0]));
        assert_eq!(parse_version(""), None);
        assert_eq!(parse_version("latest"), None);
        assert_eq!(parse_version("1..2"), None);

        assert!(is_newer("1.2.1", "1.2.0"));
        assert!(is_newer("v2.0.0", "1.9.9"));
        assert!(is_newer("1.2.1", "1.2"));
        assert!(!is_newer("1.2.0", "1.2"));
        assert!(!is_newer("1.2.0", "1.2.0"));
        assert!(!is_newer("1.1.9", "1.2.0"));
        assert!(!is_newer("garbage", "1.0.0"));
        assert!(!is_newer("9.9.9", "garbage"));
    }

    #[test]
    fn daily_throttle() {
        let mut state = UpdateState::default();
        assert!(should_check(&state, 1_000_000.0, false), "never checked");
        state.last_check = Some(1_000_000.0);
        assert!(!should_check(&state, 1_000_000.0 + 3600.0, false));
        assert!(!should_check(
            &state,
            1_000_000.0 + CHECK_INTERVAL_SECS - 1.0,
            false
        ));
        assert!(should_check(
            &state,
            1_000_000.0 + CHECK_INTERVAL_SECS,
            false
        ));
        assert!(should_check(&state, 1_000_100.0, true), "manual forces");
        assert!(
            should_check(&state, 500_000.0, false),
            "clock skew does not lock out"
        );
    }

    fn state_with(version: &str, snoozed: Option<&str>) -> UpdateState {
        UpdateState {
            last_check: Some(1.0),
            snoozed_version: snoozed.map(|s| s.to_string()),
            available: Some(AvailableUpdate {
                version: version.to_string(),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn pending_and_snooze_rules() {
        assert_eq!(
            pending_version(&state_with("1.2.0", None), "1.1.1").as_deref(),
            Some("1.2.0")
        );
        assert_eq!(pending_version(&state_with("1.1.1", None), "1.1.1"), None);
        assert_eq!(pending_version(&state_with("1.0.0", None), "1.1.1"), None);
        assert_eq!(
            pending_version(&state_with("1.2.0", Some("1.2.0")), "1.1.1"),
            None,
            "snoozed version never re-offered"
        );
        assert_eq!(
            pending_version(&state_with("1.3.0", Some("1.2.0")), "1.1.1").as_deref(),
            Some("1.3.0"),
            "next version after a snooze is offered"
        );
        assert_eq!(pending_version(&UpdateState::default(), "1.1.1"), None);

        let mut state = state_with("1.2.0", None);
        snooze(&mut state, "1.2.0");
        assert_eq!(pending_version(&state, "1.1.1"), None);
    }

    #[test]
    fn announce_once_per_version() {
        let mut announced = HashSet::new();
        assert!(should_announce("1.2.0", &announced));
        announced.insert("1.2.0".to_string());
        assert!(!should_announce("1.2.0", &announced));
        assert!(should_announce("1.3.0", &announced));
    }

    #[test]
    fn parse_release_payload() {
        let payload = json!({
            "tag_name": "v1.2.0",
            "body": "Bug fixes",
            "assets": [
                {"name": "PinterestWallpaper-1.2.0.zip",
                 "browser_download_url": "https://github.com/example/repo/releases/download/v1.2.0/app.zip"},
                {"name": "PinterestWallpaper-1.2.0.zip.sha256",
                 "browser_download_url": "https://github.com/example/repo/releases/download/v1.2.0/app.zip.sha256"},
                {"name": "evil.zip",
                 "browser_download_url": "http://insecure.example.invalid/evil.zip"}
            ]
        });
        let parsed = parse_release(&payload).unwrap();
        assert_eq!(parsed.version, "1.2.0");
        assert!(parsed.zip_url.ends_with("app.zip"));
        assert!(parsed.sha256_url.ends_with("app.zip.sha256"));
        assert_eq!(parsed.notes, "Bug fixes");

        assert!(parse_release(&json!({"tag_name": "nightly"})).is_none());
        assert!(parse_release(&json!({})).is_none());
    }

    struct FakeHttp {
        body: Option<Vec<u8>>,
        calls: RefCell<usize>,
    }
    impl HttpClient for FakeHttp {
        fn get(
            &self,
            _url: &str,
            _h: &[(String, String)],
            _m: usize,
            _t: Duration,
        ) -> Result<HttpResponse, HttpError> {
            *self.calls.borrow_mut() += 1;
            match &self.body {
                Some(body) => Ok(HttpResponse {
                    status: 200,
                    body: body.clone(),
                }),
                None => Err(HttpError::Transport("offline".into())),
            }
        }
        fn post_json(
            &self,
            _u: &str,
            _h: &[(String, String)],
            _b: &[u8],
            _t: Duration,
        ) -> Result<HttpResponse, HttpError> {
            Err(HttpError::Transport("unused".into()))
        }
    }

    const ENDPOINT: &str = "https://api.github.com/repos/example/repo/releases/latest";

    fn release_body(version: &str) -> Vec<u8> {
        serde_json::to_vec(&json!({
            "tag_name": format!("v{version}"),
            "assets": [{"name": "app.zip",
                        "browser_download_url": "https://example.com/app.zip"}]
        }))
        .unwrap()
    }

    #[test]
    fn check_throttles_persists_and_snoozes() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = AppPaths::new(tmp.path());
        paths.ensure_dirs().unwrap();
        let http = FakeHttp {
            body: Some(release_body("1.2.0")),
            calls: RefCell::new(0),
        };
        let now = 1_766_500_000.0;
        assert_eq!(
            check_for_update_at(&paths, &http, ENDPOINT, "1.1.1", now, false).as_deref(),
            Some("1.2.0")
        );
        assert_eq!(*http.calls.borrow(), 1);
        // Within a day: throttled, no second fetch, still pending.
        assert_eq!(
            check_for_update_at(&paths, &http, ENDPOINT, "1.1.1", now + 3600.0, false).as_deref(),
            Some("1.2.0")
        );
        assert_eq!(*http.calls.borrow(), 1);
        // Snooze persists and hides it even after a forced re-check.
        assert_eq!(snooze_pending(&paths, "1.1.1").as_deref(), Some("1.2.0"));
        assert_eq!(
            check_for_update_at(&paths, &http, ENDPOINT, "1.1.1", now + 7200.0, true),
            None
        );
        // Installed version catches up: nothing pending.
        assert_eq!(
            check_for_update_at(
                &paths,
                &http,
                ENDPOINT,
                "1.2.0",
                now + CHECK_INTERVAL_SECS + 1.0,
                false
            ),
            None
        );
    }

    #[test]
    fn check_offline_and_placeholder_are_safe_noops() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = AppPaths::new(tmp.path());
        paths.ensure_dirs().unwrap();
        let offline = FakeHttp {
            body: None,
            calls: RefCell::new(0),
        };
        assert_eq!(
            check_for_update_at(&paths, &offline, ENDPOINT, "1.1.1", 100.0, true),
            None
        );
        // Configured endpoint: check runs and reports the update.
        let http = FakeHttp {
            body: Some(release_body("9.9.9")),
            calls: RefCell::new(0),
        };
        assert!(endpoint_configured());
        let offer = check_for_update(&paths, &http, "1.1.1", 200.0, true);
        assert_eq!(offer, Some("9.9.9".to_string()));
        assert_eq!(*http.calls.borrow(), 1);
    }
    #[test]
    fn release_notes_categories_and_counts() {
        let notes = "## Enhancements\n\
            - Previous wallpaper button\n\
            - Click a thumbnail to set it now\n\
            - Categorized What's-new in updates\n\n\
            ## Fixes\n\
            - A real fix\n";
        let cats = parse_release_notes(notes);
        assert_eq!(cats.len(), 2);
        assert_eq!(cats[0].title, "Enhancements");
        assert_eq!(cats[0].items.len(), 3);
        assert_eq!(cats[1].title, "Fixes");
        assert_eq!(cats[1].items, vec!["A real fix"]);
    }

    #[test]
    fn release_notes_heading_variants_and_fallback() {
        // "Title (n)" and "Title:" headings; count from bullets,
        // not from the written number.
        let cats = parse_release_notes("Enhancements (9)\n- One\nFixes:\n* Two\n");
        assert_eq!(cats.len(), 2);
        assert_eq!(cats[0].items.len(), 1, "written count ignored");
        assert_eq!(cats[1].items, vec!["Two"]);
        // Plain notes: no categories, UI shows raw text instead.
        assert!(parse_release_notes("Pinterest Wallpaper RS v0.2.5").is_empty());
        assert!(parse_release_notes("").is_empty());
        // Empty category dropped; intro lines ignored.
        let cats = parse_release_notes("Hello!\n## Enhancements\n## Fixes\n- Fix\n");
        assert_eq!(cats.len(), 1);
        assert_eq!(cats[0].title, "Fixes");
    }
}
