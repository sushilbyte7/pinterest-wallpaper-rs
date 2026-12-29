//! Shared actions API for tray + UI + CLI (plan 3.2: dispatch shared
//! by tray and UI commands, Python tray.py/app_ui.py parity).
//! Every action returns an outcome with a user-facing English
//! message; the caller shows it as tray notification / toast and
//! starts a background refill when `refill_needed` is set (via the
//! single-flight gate). Actions never panic on offline/corrupt data.

use crate::apply::{
    apply_next, apply_queue_item, is_paused, record_last_changed, set_paused, ApplyOptions,
    ApplyOutcome, WallpaperSetter,
};
use crate::config::Config;
use crate::data::{
    clear_previous, load_blocklist, load_current, load_previous, load_queue, save_blocklist,
    save_current, save_previous, save_queue,
};
use crate::feed::{candidate_key, safe_slug};
use crate::feedback::{like_current, record_feedback, send_telemetry};
use crate::http::HttpClient;
use crate::lock;
use crate::models::Verdict;
use crate::paths::AppPaths;
use crate::queue::{refill_needed, refill_one_sync, refill_reuse_one, RefillGate, Sleeper};
use chrono::{DateTime, FixedOffset};
use rand::Rng;
use std::path::PathBuf;

/// Everything an action needs, injected for tests (mock HTTP +
/// mock setter + seeded RNG + recording sleeper + fixed clock).
pub struct ActionContext<'a> {
    pub paths: &'a AppPaths,
    pub cfg: &'a Config,
    pub http: &'a dyn HttpClient,
    pub setter: &'a dyn WallpaperSetter,
    pub gate: &'a RefillGate,
    pub sleeper: Sleeper<'a>,
    pub now: DateTime<FixedOffset>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionOutcome {
    pub ok: bool,
    pub message: String,
    /// Queue dropped below threshold: caller should start a
    /// single-flight background refill.
    pub refill_needed: bool,
    /// A previously used wallpaper was reused (pack exhausted).
    pub reused: bool,
}

impl ActionOutcome {
    fn new(ok: bool, message: impl Into<String>) -> Self {
        Self {
            ok,
            message: message.into(),
            refill_needed: false,
            reused: false,
        }
    }
    fn with_refill(mut self, ctx: &ActionContext) -> Self {
        self.refill_needed = refill_needed(ctx.paths, ctx.cfg);
        self
    }
}

/// Manual Change Wallpaper Now. Un-pauses, bypasses the startup
/// interval, resets its timer. Empty queue is never a dead end:
/// one fresh wallpaper is fetched synchronously first.
pub fn change_now(ctx: &ActionContext, rng: &mut impl Rng) -> ActionOutcome {
    if is_paused(ctx.paths) {
        set_paused(ctx.paths, false, ctx.now);
    }
    let mut reused = false;
    if load_queue(ctx.paths).is_empty() {
        refill_one_sync(
            ctx.paths,
            ctx.cfg,
            ctx.http,
            rng,
            ctx.sleeper,
            ctx.gate,
            ctx.now,
        );
        if load_queue(ctx.paths).is_empty() {
            // Pack exhausted / nothing new: reuse an earlier one.
            reused = refill_reuse_one(ctx.paths, ctx.cfg, ctx.http, rng, ctx.sleeper, ctx.now) > 0;
        }
    }
    let outcome = match apply_next(
        ctx.paths,
        ctx.cfg,
        ctx.setter,
        ApplyOptions::manual(),
        ctx.now,
    ) {
        ApplyOutcome::Changed { .. } => {
            let msg = if reused {
                "Reusing an earlier wallpaper until the next pack arrives."
            } else {
                "Wallpaper changed."
            };
            let mut out = ActionOutcome::new(true, msg).with_refill(ctx);
            out.reused = reused;
            out
        }
        ApplyOutcome::QueueEmpty => ActionOutcome::new(
            false,
            "No wallpapers in the queue and none could be fetched. \
             Current wallpaper kept.",
        ),
        ApplyOutcome::SetterFailed => {
            ActionOutcome::new(false, "Could not set the wallpaper. Current one kept.")
        }
        _ => ActionOutcome::new(false, "Wallpaper was not changed."),
    };
    send_telemetry(ctx.paths, ctx.cfg, ctx.http, "change", ctx.now);
    outcome
}

/// "Previous": bring back the wallpaper that was just replaced.
/// Swaps current <-> previous, so pressing it again toggles back.
/// Manual change: un-pauses, resets the 6 h timer, sends the same
/// telemetry as Change Now. Never touches queue, history or the
/// blocklist, and never records feedback.
pub fn previous(ctx: &ActionContext) -> ActionOutcome {
    let Some(prev) = load_previous(ctx.paths) else {
        return ActionOutcome::new(false, "No previous wallpaper to go back to yet.");
    };
    let prev_name = std::path::Path::new(&prev.file)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let prev_path = ctx.paths.queue_dir().join(&prev_name);
    if prev_name.is_empty() || !prev_path.exists() {
        clear_previous(ctx.paths);
        return ActionOutcome::new(false, "No previous wallpaper to go back to yet.");
    }
    if !ctx.setter.set_wallpaper(&prev_path) {
        return ActionOutcome::new(false, "Could not set the wallpaper. Current one kept.");
    }
    if is_paused(ctx.paths) {
        set_paused(ctx.paths, false, ctx.now);
    }
    if let Ok(_guard) = lock::acquire(&ctx.paths.lock(), lock::DEFAULT_TIMEOUT) {
        let replaced = load_current(ctx.paths);
        let mut new_current = prev.clone();
        new_current.set_at = ctx.now.format("%Y-%m-%d %H:%M:%S").to_string();
        let _ = save_current(ctx.paths, &new_current);
        match replaced {
            Some(old) if !old.file.is_empty() && old.file != prev.file => {
                let _ = save_previous(ctx.paths, &old);
            }
            _ => clear_previous(ctx.paths),
        }
        record_last_changed(ctx.paths, ctx.now);
    }
    send_telemetry(ctx.paths, ctx.cfg, ctx.http, "change", ctx.now);
    ActionOutcome::new(true, "Previous wallpaper is back.").with_refill(ctx)
}

/// Thumbnail click in the app window: set that queued wallpaper
/// immediately. No confirmation. Replaced current becomes
/// Previous, timer resets, telemetry sent, background refill when
/// the queue drops low (caller starts it via `refill_needed`).
pub fn set_from_queue(ctx: &ActionContext, item_id: &str) -> ActionOutcome {
    if is_paused(ctx.paths) {
        set_paused(ctx.paths, false, ctx.now);
    }
    let outcome = match apply_queue_item(ctx.paths, ctx.cfg, ctx.setter, item_id, ctx.now) {
        ApplyOutcome::Changed { .. } => {
            ActionOutcome::new(true, "Wallpaper changed.").with_refill(ctx)
        }
        ApplyOutcome::QueueEmpty => {
            ActionOutcome::new(false, "That wallpaper is no longer in the queue.")
        }
        _ => ActionOutcome::new(false, "Could not set the wallpaper. Current one kept."),
    };
    if outcome.ok {
        send_telemetry(ctx.paths, ctx.cfg, ctx.http, "change", ctx.now);
    }
    outcome
}

/// "I Like This Wallpaper": feedback only.
pub fn like(ctx: &ActionContext) -> ActionOutcome {
    match like_current(ctx.paths, ctx.now) {
        Some(_) => ActionOutcome::new(true, "Thanks! Liked - more like this, please."),
        None => ActionOutcome::new(false, "No wallpaper has been set yet."),
    }
}

/// "Keep This Wallpaper": copy to Favorites (never auto-deleted),
/// pause rotation, record like feedback. Returns the saved path.
pub fn keep(ctx: &ActionContext) -> (ActionOutcome, Option<PathBuf>) {
    let Some(current) = load_current(ctx.paths) else {
        return (
            ActionOutcome::new(false, "No wallpaper has been set yet."),
            None,
        );
    };
    if current.file.is_empty() {
        return (
            ActionOutcome::new(false, "No wallpaper has been set yet."),
            None,
        );
    }
    let file_name = std::path::Path::new(&current.file)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let src = ctx.paths.queue_dir().join(&file_name);
    if file_name.is_empty() || !src.exists() {
        return (
            ActionOutcome::new(false, "Current wallpaper file not found."),
            None,
        );
    }
    if std::fs::create_dir_all(ctx.paths.favorites_dir()).is_err() {
        return (
            ActionOutcome::new(false, "Could not create the Favorites folder."),
            None,
        );
    }
    let ident = if !current.id.is_empty() {
        current.id.clone()
    } else if !current.key.is_empty() {
        current.key.clone()
    } else {
        "fav".to_string()
    };
    let dest = ctx.paths.favorites_dir().join(format!(
        "wallpaper-{}-{}-{}.jpg",
        ctx.now.format("%Y-%m-%d"),
        safe_slug(&ident, "fav"),
        &candidate_key(&ident)[..8]
    ));
    if !dest.exists() && std::fs::copy(&src, &dest).is_err() {
        return (
            ActionOutcome::new(false, "Could not copy to Favorites."),
            None,
        );
    }
    // Keep counts as a like; feedback failure never blocks the keep.
    let _ = record_feedback(ctx.paths, Verdict::Like, Some(&current), ctx.now);
    set_paused(ctx.paths, true, ctx.now);
    (
        ActionOutcome::new(true, "Kept! Saved to Favorites and rotation paused."),
        Some(dest),
    )
}

/// Resume rotation after Keep.
pub fn resume(ctx: &ActionContext) -> ActionOutcome {
    set_paused(ctx.paths, false, ctx.now);
    ActionOutcome::new(true, "Rotation resumed.")
}

/// Permanently block a wallpaper (id + pin_id + key) and remove any
/// queued copies of it (files deleted).
pub fn block_wallpaper(paths: &AppPaths, item_id: &str, pin_id: &str, key: &str) {
    if let Ok(_guard) = lock::acquire(&paths.lock(), lock::DEFAULT_TIMEOUT) {
        let mut blocked = load_blocklist(paths);
        for (list, value) in [
            (&mut blocked.ids, item_id),
            (&mut blocked.pin_ids, pin_id),
            (&mut blocked.keys, key),
        ] {
            if !value.is_empty() && !list.iter().any(|v| v == value) {
                list.push(value.to_string());
            }
        }
        let _ = save_blocklist(paths, &blocked);
        let queue = load_queue(paths);
        let mut kept = Vec::new();
        for item in queue {
            let blocked_item = (!item_id.is_empty() && item.id == item_id)
                || (!key.is_empty() && item.key == key)
                || (!pin_id.is_empty() && item.pin_id == pin_id);
            if blocked_item {
                // A queued copy can share the file name with the
                // current/previous wallpaper; those files stay.
                let protected = [load_current(paths), load_previous(paths)]
                    .into_iter()
                    .flatten()
                    .any(|c| c.file == item.file);
                if !protected {
                    let _ = std::fs::remove_file(paths.queue_dir().join(&item.file));
                }
            } else {
                kept.push(item);
            }
        }
        let _ = save_queue(paths, &kept);
    }
}

/// "Not For Me": blocklist forever (id + pin + key), record dislike,
/// un-pause, replace immediately (fetch-on-empty when needed).
/// Only if nothing fresh can be fetched does the blocked wallpaper
/// stay on screen for now (deleted when the next one is set).
pub fn not_for_me(ctx: &ActionContext, rng: &mut impl Rng) -> ActionOutcome {
    let Some(current) = load_current(ctx.paths) else {
        return ActionOutcome::new(false, "No wallpaper has been set yet.");
    };
    if current.file.is_empty() {
        return ActionOutcome::new(false, "No wallpaper has been set yet.");
    }
    let _ = record_feedback(ctx.paths, Verdict::Dislike, Some(&current), ctx.now);
    block_wallpaper(ctx.paths, &current.id, &current.pin_id, &current.key);
    if is_paused(ctx.paths) {
        set_paused(ctx.paths, false, ctx.now);
    }
    let mut reused = false;
    let changed = apply_next(
        ctx.paths,
        ctx.cfg,
        ctx.setter,
        ApplyOptions::manual_without_previous(),
        ctx.now,
    )
    .changed()
        || (refill_one_sync(
            ctx.paths,
            ctx.cfg,
            ctx.http,
            rng,
            ctx.sleeper,
            ctx.gate,
            ctx.now,
        ) > 0
            && apply_next(
                ctx.paths,
                ctx.cfg,
                ctx.setter,
                ApplyOptions::manual_without_previous(),
                ctx.now,
            )
            .changed())
        || {
            reused = refill_reuse_one(ctx.paths, ctx.cfg, ctx.http, rng, ctx.sleeper, ctx.now) > 0;
            reused
                && apply_next(
                    ctx.paths,
                    ctx.cfg,
                    ctx.setter,
                    ApplyOptions::manual_without_previous(),
                    ctx.now,
                )
                .changed()
        };
    send_telemetry(ctx.paths, ctx.cfg, ctx.http, "change", ctx.now);
    if changed {
        let msg = if reused {
            "Blocked. Reusing an earlier wallpaper until the next pack arrives."
        } else {
            "Blocked. Here is a different wallpaper."
        };
        let mut out = ActionOutcome::new(true, msg).with_refill(ctx);
        out.reused = reused;
        out
    } else {
        ActionOutcome::new(
            false,
            "Blocked - it will not come back. No fresh wallpaper could \
             be fetched yet, so it stays until the next refill.",
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apply::is_paused;
    use crate::data::{load_blocklist, save_current, save_queue};
    use crate::feedback::feedback_counts;
    use crate::http::{HttpError, HttpResponse};
    use crate::models::{Current, QueueItem};
    use rand::rngs::StdRng;
    use rand::SeedableRng;
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::path::Path;
    use std::time::Duration;

    fn now() -> DateTime<FixedOffset> {
        DateTime::parse_from_rfc3339("2026-12-23T10:00:00+05:30").unwrap()
    }

    struct FakeSetter {
        ok: bool,
        calls: RefCell<Vec<String>>,
    }
    impl WallpaperSetter for FakeSetter {
        fn set_wallpaper(&self, path: &Path) -> bool {
            self.calls
                .borrow_mut()
                .push(path.file_name().unwrap().to_string_lossy().into_owned());
            self.ok
        }
    }

    #[derive(Default)]
    struct FakeHttp {
        routes: HashMap<String, Vec<u8>>,
        calls: RefCell<Vec<String>>,
    }
    impl HttpClient for FakeHttp {
        fn get(
            &self,
            url: &str,
            _h: &[(String, String)],
            max_bytes: usize,
            _t: Duration,
        ) -> Result<HttpResponse, HttpError> {
            self.calls.borrow_mut().push(url.to_string());
            match self.routes.get(url) {
                Some(body) if body.len() > max_bytes => Err(HttpError::TooLarge { max: max_bytes }),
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
            Err(HttpError::Transport("not used".into()))
        }
    }

    fn setup() -> (tempfile::TempDir, AppPaths) {
        let tmp = tempfile::tempdir().unwrap();
        let paths = AppPaths::new(tmp.path());
        paths.ensure_dirs().unwrap();
        (tmp, paths)
    }

    fn add_queue(paths: &AppPaths, ids: &[&str]) {
        let mut queue = Vec::new();
        for id in ids {
            let file = format!("{id}.jpg");
            std::fs::write(paths.queue_dir().join(&file), b"jpeg").unwrap();
            queue.push(QueueItem {
                id: id.to_string(),
                key: id.to_string(),
                file,
                category: "anime".into(),
                luminance: Some(0.5),
                ..Default::default()
            });
        }
        save_queue(paths, &queue).unwrap();
    }

    fn set_current(paths: &AppPaths, id: &str) {
        let file = format!("{id}.jpg");
        std::fs::write(paths.queue_dir().join(&file), b"current-jpeg").unwrap();
        save_current(
            paths,
            &Current {
                file,
                id: id.into(),
                key: id.into(),
                pin_id: format!("pin-{id}"),
                pin_url: format!("https://www.pinterest.com/pin/pin-{id}/"),
                category: "anime".into(),
                set_at: "2026-12-23 09:00:00".into(),
                ..Default::default()
            },
        )
        .unwrap();
    }

    fn ctx<'a>(
        paths: &'a AppPaths,
        cfg: &'a Config,
        http: &'a FakeHttp,
        setter: &'a FakeSetter,
        gate: &'a RefillGate,
    ) -> ActionContext<'a> {
        ActionContext {
            paths,
            cfg,
            http,
            setter,
            gate,
            sleeper: &|_| {},
            now: now(),
        }
    }

    #[test]
    fn change_now_unpauses_and_resets_timer() {
        let (_tmp, paths) = setup();
        add_queue(&paths, &["next"]);
        set_current(&paths, "cur");
        crate::apply::set_paused(&paths, true, now());
        let cfg = Config::default();
        let http = FakeHttp::default();
        let setter = FakeSetter {
            ok: true,
            calls: RefCell::new(Vec::new()),
        };
        let gate = RefillGate::new();
        let mut rng = StdRng::seed_from_u64(1);
        let out = change_now(&ctx(&paths, &cfg, &http, &setter, &gate), &mut rng);
        assert!(out.ok);
        assert!(!is_paused(&paths), "Change Now un-pauses");
        assert_eq!(load_current(&paths).unwrap().id, "next");
        assert!(
            paths.queue_dir().join("cur.jpg").exists(),
            "kept as Previous"
        );
        assert_eq!(crate::data::load_previous(&paths).unwrap().id, "cur");
        // Timer reset: startup apply 5 min later is not due.
        assert!(!crate::apply::change_due(
            &paths,
            &cfg,
            DateTime::parse_from_rfc3339("2026-12-23T10:05:00+05:30").unwrap()
        ));
    }

    #[test]
    fn change_now_empty_queue_offline_keeps_current() {
        let (_tmp, paths) = setup();
        set_current(&paths, "cur");
        let cfg = Config {
            feed_url: "https://feed.example.invalid/manifest.json".into(),
            ..Config::default()
        };
        let http = FakeHttp::default(); // offline: no routes
        let setter = FakeSetter {
            ok: true,
            calls: RefCell::new(Vec::new()),
        };
        let gate = RefillGate::new();
        let mut rng = StdRng::seed_from_u64(1);
        let out = change_now(&ctx(&paths, &cfg, &http, &setter, &gate), &mut rng);
        assert!(!out.ok);
        assert!(paths.queue_dir().join("cur.jpg").exists(), "current kept");
        assert!(setter.calls.borrow().is_empty());
    }

    #[test]
    fn keep_copies_to_favorites_pauses_and_likes() {
        let (_tmp, paths) = setup();
        set_current(&paths, "cur");
        let cfg = Config::default();
        let http = FakeHttp::default();
        let setter = FakeSetter {
            ok: true,
            calls: RefCell::new(Vec::new()),
        };
        let gate = RefillGate::new();
        let (out, dest) = keep(&ctx(&paths, &cfg, &http, &setter, &gate));
        assert!(out.ok);
        let dest = dest.unwrap();
        assert!(dest.exists());
        assert_eq!(std::fs::read(&dest).unwrap(), b"current-jpeg");
        assert!(dest
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("wallpaper-2026-12-23-cur-"));
        assert!(is_paused(&paths), "Keep pauses rotation");
        assert_eq!(feedback_counts(&paths).liked, 1, "Keep records like");
        // Current file still in place (copy, not move).
        assert!(paths.queue_dir().join("cur.jpg").exists());
        // Resume re-enables.
        let out = resume(&ctx(&paths, &cfg, &http, &setter, &gate));
        assert!(out.ok);
        assert!(!is_paused(&paths));
    }

    #[test]
    fn keep_without_current_does_nothing() {
        let (_tmp, paths) = setup();
        let cfg = Config::default();
        let http = FakeHttp::default();
        let setter = FakeSetter {
            ok: true,
            calls: RefCell::new(Vec::new()),
        };
        let gate = RefillGate::new();
        let (out, dest) = keep(&ctx(&paths, &cfg, &http, &setter, &gate));
        assert!(!out.ok);
        assert!(dest.is_none());
        assert!(!is_paused(&paths));
    }

    #[test]
    fn like_is_feedback_only() {
        let (_tmp, paths) = setup();
        add_queue(&paths, &["next"]);
        set_current(&paths, "cur");
        let cfg = Config::default();
        let http = FakeHttp::default();
        let setter = FakeSetter {
            ok: true,
            calls: RefCell::new(Vec::new()),
        };
        let gate = RefillGate::new();
        let out = like(&ctx(&paths, &cfg, &http, &setter, &gate));
        assert!(out.ok);
        assert!(!is_paused(&paths), "Like does not pause");
        assert_eq!(
            load_queue(&paths).len(),
            1,
            "Like does not change wallpaper"
        );
        assert_eq!(feedback_counts(&paths).liked, 1);
        assert_eq!(
            std::fs::read_dir(paths.favorites_dir()).unwrap().count(),
            0,
            "Like does not save to Favorites"
        );
    }

    #[test]
    fn not_for_me_blocklists_all_identities_and_replaces() {
        let (_tmp, paths) = setup();
        // Queued copy of the current wallpaper + a fresh one.
        add_queue(&paths, &["cur", "fresh"]);
        set_current(&paths, "cur");
        crate::apply::set_paused(&paths, true, now());
        let cfg = Config::default();
        let http = FakeHttp::default();
        let setter = FakeSetter {
            ok: true,
            calls: RefCell::new(Vec::new()),
        };
        let gate = RefillGate::new();
        let mut rng = StdRng::seed_from_u64(1);
        let out = not_for_me(&ctx(&paths, &cfg, &http, &setter, &gate), &mut rng);
        assert!(out.ok);
        let blocked = load_blocklist(&paths);
        assert_eq!(blocked.ids, vec!["cur"]);
        assert_eq!(blocked.pin_ids, vec!["pin-cur"]);
        assert_eq!(blocked.keys, vec!["cur"]);
        assert_eq!(
            load_current(&paths).unwrap().id,
            "fresh",
            "replaced immediately"
        );
        assert!(!is_paused(&paths), "Not For Me un-pauses");
        assert_eq!(feedback_counts(&paths).disliked, 1);
        assert!(load_queue(&paths).is_empty(), "queued copy removed too");
    }

    #[test]
    fn not_for_me_empty_queue_offline_blocks_but_keeps_showing() {
        let (_tmp, paths) = setup();
        set_current(&paths, "cur");
        let cfg = Config {
            feed_url: "https://feed.example.invalid/manifest.json".into(),
            ..Config::default()
        };
        let http = FakeHttp::default(); // offline
        let setter = FakeSetter {
            ok: true,
            calls: RefCell::new(Vec::new()),
        };
        let gate = RefillGate::new();
        let mut rng = StdRng::seed_from_u64(1);
        let out = not_for_me(&ctx(&paths, &cfg, &http, &setter, &gate), &mut rng);
        assert!(!out.ok);
        assert_eq!(
            load_blocklist(&paths).ids,
            vec!["cur"],
            "still blocked forever"
        );
        assert!(
            paths.queue_dir().join("cur.jpg").exists(),
            "stays until refill replaces it"
        );
        assert_eq!(feedback_counts(&paths).disliked, 1);
    }
    #[test]
    fn previous_swaps_current_and_previous_and_resets_timer() {
        let (_tmp, paths) = setup();
        add_queue(&paths, &["next", "later"]);
        set_current(&paths, "cur");
        let cfg = Config::default();
        let http = FakeHttp::default();
        let setter = FakeSetter {
            ok: true,
            calls: RefCell::new(Vec::new()),
        };
        let gate = RefillGate::new();
        let mut rng = StdRng::seed_from_u64(1);
        // No previous yet.
        let out = previous(&ctx(&paths, &cfg, &http, &setter, &gate));
        assert!(!out.ok);
        // Change, then Previous brings "cur" back, queue untouched.
        assert!(change_now(&ctx(&paths, &cfg, &http, &setter, &gate), &mut rng).ok);
        assert_eq!(load_current(&paths).unwrap().id, "next");
        let queue_before = load_queue(&paths).len();
        let out = previous(&ctx(&paths, &cfg, &http, &setter, &gate));
        assert!(out.ok);
        assert_eq!(load_current(&paths).unwrap().id, "cur");
        assert_eq!(crate::data::load_previous(&paths).unwrap().id, "next");
        assert_eq!(load_queue(&paths).len(), queue_before, "queue not consumed");
        assert!(crate::data::load_blocklist(&paths).ids.is_empty());
        assert_eq!(
            feedback_counts(&paths).liked + feedback_counts(&paths).disliked,
            0
        );
        // Toggle back.
        assert!(previous(&ctx(&paths, &cfg, &http, &setter, &gate)).ok);
        assert_eq!(load_current(&paths).unwrap().id, "next");
        // Timer reset by the manual swap.
        assert!(!crate::apply::change_due(
            &paths,
            &cfg,
            DateTime::parse_from_rfc3339("2026-12-23T10:05:00+05:30").unwrap()
        ));
    }

    #[test]
    fn previous_older_file_cleaned_up_on_next_change() {
        let (_tmp, paths) = setup();
        add_queue(&paths, &["a", "b"]);
        set_current(&paths, "cur");
        let cfg = Config {
            day_night_enabled: false,
            ..Config::default()
        };
        let http = FakeHttp::default();
        let setter = FakeSetter {
            ok: true,
            calls: RefCell::new(Vec::new()),
        };
        let gate = RefillGate::new();
        let mut rng = StdRng::seed_from_u64(1);
        assert!(change_now(&ctx(&paths, &cfg, &http, &setter, &gate), &mut rng).ok);
        assert_eq!(crate::data::load_previous(&paths).unwrap().id, "cur");
        assert!(change_now(&ctx(&paths, &cfg, &http, &setter, &gate), &mut rng).ok);
        assert_eq!(crate::data::load_previous(&paths).unwrap().id, "a");
        assert!(
            !paths.queue_dir().join("cur.jpg").exists(),
            "older previous deleted"
        );
        assert!(paths.queue_dir().join("a.jpg").exists());
    }

    #[test]
    fn set_from_queue_sets_chosen_item_and_keeps_previous() {
        let (_tmp, paths) = setup();
        add_queue(&paths, &["first", "chosen", "third"]);
        set_current(&paths, "cur");
        crate::apply::set_paused(&paths, true, now());
        let cfg = Config::default();
        let http = FakeHttp::default();
        let setter = FakeSetter {
            ok: true,
            calls: RefCell::new(Vec::new()),
        };
        let gate = RefillGate::new();
        let out = set_from_queue(&ctx(&paths, &cfg, &http, &setter, &gate), "chosen");
        assert!(out.ok);
        assert_eq!(load_current(&paths).unwrap().id, "chosen");
        assert_eq!(crate::data::load_previous(&paths).unwrap().id, "cur");
        let ids: Vec<_> = load_queue(&paths).iter().map(|i| i.id.clone()).collect();
        assert_eq!(ids, vec!["first", "third"], "only chosen removed");
        assert!(!is_paused(&paths), "manual set un-pauses");
        assert!(
            !crate::apply::change_due(
                &paths,
                &cfg,
                DateTime::parse_from_rfc3339("2026-12-23T10:05:00+05:30").unwrap()
            ),
            "timer reset"
        );
        // Unknown id: nothing changes.
        let out = set_from_queue(&ctx(&paths, &cfg, &http, &setter, &gate), "nope");
        assert!(!out.ok);
        assert_eq!(load_current(&paths).unwrap().id, "chosen");
        assert_eq!(load_queue(&paths).len(), 2);
    }

    #[test]
    fn not_for_me_blocked_wallpaper_never_becomes_previous() {
        let (_tmp, paths) = setup();
        add_queue(&paths, &["fresh"]);
        set_current(&paths, "cur");
        let cfg = Config::default();
        let http = FakeHttp::default();
        let setter = FakeSetter {
            ok: true,
            calls: RefCell::new(Vec::new()),
        };
        let gate = RefillGate::new();
        let mut rng = StdRng::seed_from_u64(1);
        assert!(not_for_me(&ctx(&paths, &cfg, &http, &setter, &gate), &mut rng).ok);
        assert_eq!(load_current(&paths).unwrap().id, "fresh");
        assert!(
            crate::data::load_previous(&paths).is_none(),
            "blocked wallpaper is not kept as Previous"
        );
        assert!(
            !paths.queue_dir().join("cur.jpg").exists(),
            "blocked file deleted"
        );
    }
}
