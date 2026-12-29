//! Shared action dispatch for tray menu + app-window commands
//! (plan 3.2; Python tray.dispatch parity - app_ui.py routes through
//! the exact same code paths, so tray notifications and UI toasts
//! carry identical messages).
//!
//! The app runs dispatch off the UI thread, shows `message` as a
//! tray notification / toast, refreshes menu+tooltip, and starts
//! the background refill / feedback send when the outcome asks.
//! OpenApp and Exit are intercepted by the app (window / process
//! lifecycle); dispatch still answers them so it stays total.

use crate::actions::{self, ActionContext};
use crate::cli::{open_original_pin, Opener};
use crate::config::save_config;
use crate::log::Logger;
use crate::tray_spec::TrayAction;
use crate::update_check;
use rand::Rng;

pub struct DispatchDeps<'a> {
    pub ctx: &'a ActionContext<'a>,
    pub opener: &'a dyn Opener,
    pub log: &'a Logger,
    /// Installed version, for update messages.
    pub version: &'a str,
    pub now_epoch: f64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchOutcome {
    pub ok: bool,
    pub message: String,
    /// Queue low: caller starts single-flight background refill.
    pub refill_needed: bool,
    /// Feedback queued: caller flushes it in the background.
    pub feedback_send_needed: bool,
}

impl DispatchOutcome {
    fn new(ok: bool, message: impl Into<String>) -> Self {
        Self {
            ok,
            message: message.into(),
            refill_needed: false,
            feedback_send_needed: false,
        }
    }
}

pub fn dispatch(action: TrayAction, deps: &DispatchDeps, rng: &mut impl Rng) -> DispatchOutcome {
    let ctx = deps.ctx;
    match action {
        TrayAction::OpenApp => DispatchOutcome::new(true, "Opening Wallpaper App..."),
        TrayAction::Exit => DispatchOutcome::new(true, "exit"),
        TrayAction::Change => {
            // change_now un-pauses and fetches on empty queue first.
            let outcome = actions::change_now(ctx, rng);
            if outcome.ok {
                let msg = if outcome.reused {
                    "Reusing an earlier wallpaper until the next pack arrives."
                } else {
                    "New wallpaper set."
                };
                let mut result = DispatchOutcome::new(true, msg);
                result.refill_needed = outcome.refill_needed;
                result
            } else {
                DispatchOutcome::new(
                    false,
                    "Couldn't fetch a fresh wallpaper - check your internet \
                     connection. Current wallpaper kept.",
                )
            }
        }
        TrayAction::Previous => {
            let outcome = actions::previous(ctx);
            let mut result = DispatchOutcome::new(outcome.ok, outcome.message);
            result.refill_needed = outcome.refill_needed;
            result
        }
        TrayAction::Like => {
            // Feedback only: no save, no pause, rotation continues.
            let outcome = actions::like(ctx);
            if outcome.ok {
                let mut result = DispatchOutcome::new(
                    true,
                    "Liked! Thanks - Muse will learn your taste. \
                     Rotation continues as normal.",
                );
                result.feedback_send_needed = true;
                result
            } else {
                DispatchOutcome::new(
                    false,
                    "No wallpaper has been set yet, so there is nothing to like.",
                )
            }
        }
        TrayAction::Keep => {
            let (outcome, _saved) = actions::keep(ctx);
            if outcome.ok {
                let mut result =
                    DispatchOutcome::new(true, "Saved to Favorites. Wallpaper changes are paused.");
                result.feedback_send_needed = true;
                result
            } else {
                DispatchOutcome::new(
                    false,
                    "No wallpaper has been set yet, so nothing was saved.",
                )
            }
        }
        TrayAction::Resume => {
            actions::resume(ctx);
            DispatchOutcome::new(
                true,
                "Rotation resumed. A new wallpaper will be set at next startup.",
            )
        }
        TrayAction::NotForMe => {
            let outcome = actions::not_for_me(ctx, rng);
            let mut result = if outcome.ok {
                let msg = if outcome.reused {
                    "Blocked. Reusing an earlier wallpaper until the next pack arrives."
                } else {
                    "Blocked. That wallpaper will never come back. Muse noted the dislike."
                };
                DispatchOutcome::new(true, msg)
            } else {
                DispatchOutcome::new(
                    false,
                    "Blocked, but no fresh wallpaper could be fetched \
                     (offline?), so it stays until a refill replaces it. \
                     Muse noted the dislike.",
                )
            };
            result.refill_needed = outcome.refill_needed;
            result.feedback_send_needed = true;
            result
        }
        TrayAction::OpenPin => {
            if open_original_pin(ctx.paths, deps.opener, deps.log) {
                DispatchOutcome::new(true, "Opening the original pin in your browser...")
            } else {
                DispatchOutcome::new(
                    false,
                    "No original pin link is stored for the current wallpaper yet.",
                )
            }
        }
        TrayAction::Favorites => {
            let dir = ctx.paths.favorites_dir();
            let _ = std::fs::create_dir_all(&dir);
            let ok = deps.opener.open(&dir.to_string_lossy());
            DispatchOutcome::new(ok, "Opening Favorites folder...")
        }
        TrayAction::Settings => {
            // Edit Settings opens config.json; create it from
            // defaults first so a fresh install has a file to edit
            // (the Python installer always created one). A corrupt
            // existing file is opened as-is so the user can fix it -
            // save_config refuses to overwrite it, which is exactly
            // the guard we want here.
            let path = ctx.paths.config();
            if !path.exists() {
                let _ = save_config(&path, ctx.cfg);
            }
            let ok = deps.opener.open(&path.to_string_lossy());
            DispatchOutcome::new(ok, "Opening config.json...")
        }
        TrayAction::CheckUpdate => check_update_message(deps, true),
        TrayAction::Update => {
            // Installing is the app layer's job (official Tauri
            // updater plugin, Step 9): tray/window intercept this
            // action before dispatch. This core fallback only
            // reports availability and never claims an install.
            match pending_or_check(deps) {
                Some(version) => DispatchOutcome::new(
                    true,
                    format!(
                        "Update v{version} is available (installed v{}). \
                         Use Update Now in the app window or the tray \
                         menu to install it quietly; your config, queue \
                         and Favorites are kept.",
                        deps.version
                    ),
                ),
                None => latest_message(deps),
            }
        }
        TrayAction::RollbackUpdate => {
            // App layer intercepts (runs the cached installer via
            // core::update_install::rollback). Core fallback is
            // honest about not having run anything.
            let (_pending, error, rollback_available) =
                crate::update_install::banner_state(ctx.paths, deps.version);
            if rollback_available {
                DispatchOutcome::new(
                    true,
                    "Rollback is available from the app banner or tray menu.",
                )
            } else if error.is_some() {
                DispatchOutcome::new(
                    false,
                    "No cached previous installer is available to roll back to. \
                     Log: data\\update.log",
                )
            } else {
                DispatchOutcome::new(true, "No failed update to roll back.")
            }
        }
        TrayAction::SnoozeUpdate => {
            // Later on an error banner dismisses the error; Later
            // on an update banner snoozes that version.
            let (_p, error, _r) = crate::update_install::banner_state(ctx.paths, deps.version);
            if error.is_some()
                && update_check::pending_version(
                    &crate::data::load_update_state(ctx.paths),
                    deps.version,
                )
                .is_none()
            {
                crate::update_install::dismiss_update_error(ctx.paths);
                return DispatchOutcome::new(true, "Update error dismissed. Log: data\\update.log");
            }
            match update_check::snooze_pending(ctx.paths, deps.version) {
                Some(version) => DispatchOutcome::new(
                    true,
                    format!(
                        "OK, v{version} will not be offered again. \
                         The next version will."
                    ),
                ),
                None => DispatchOutcome::new(true, "No update is pending."),
            }
        }
    }
}

fn pending_or_check(deps: &DispatchDeps) -> Option<String> {
    update_check::check_for_update(
        deps.ctx.paths,
        deps.ctx.http,
        deps.version,
        deps.now_epoch,
        true,
    )
}

fn latest_message(deps: &DispatchDeps) -> DispatchOutcome {
    if update_check::endpoint_configured() {
        DispatchOutcome::new(
            true,
            format!("You are on the latest version (v{}).", deps.version),
        )
    } else {
        // Honest placeholder: no release endpoint in this build yet.
        DispatchOutcome::new(
            true,
            format!(
                "Update checking is not configured in this build yet \
                 (installed v{}).",
                deps.version
            ),
        )
    }
}

fn check_update_message(deps: &DispatchDeps, _force: bool) -> DispatchOutcome {
    use update_check::CheckOutcome;
    match update_check::check_for_update_detailed(
        deps.ctx.paths,
        deps.ctx.http,
        deps.version,
        deps.now_epoch,
    ) {
        CheckOutcome::Available(version) => DispatchOutcome::new(
            true,
            format!(
                "Update available: v{version} (installed v{}). \
                 Open Settings > Updates and tap Update now to install it.",
                deps.version
            ),
        ),
        CheckOutcome::Latest => latest_message(deps),
        CheckOutcome::Failed => DispatchOutcome::new(
            false,
            "Could not check for updates. Check your internet connection.",
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apply::{is_paused, WallpaperSetter};
    use crate::config::Config;
    use crate::data::{load_current, save_current, save_queue, save_update_state};
    use crate::feedback::feedback_counts;
    use crate::http::{HttpError, HttpResponse};
    use crate::models::{AvailableUpdate, Current, QueueItem, UpdateState};
    use crate::paths::AppPaths;
    use crate::queue::RefillGate;
    use chrono::{DateTime, FixedOffset};
    use rand::rngs::StdRng;
    use rand::SeedableRng;
    use std::cell::RefCell;
    use std::path::Path;
    use std::time::Duration;

    struct FakeHttp;
    impl crate::http::HttpClient for FakeHttp {
        fn get(
            &self,
            _u: &str,
            _h: &[(String, String)],
            _m: usize,
            _t: Duration,
        ) -> Result<HttpResponse, HttpError> {
            Err(HttpError::Transport("offline".into()))
        }
        fn post_json(
            &self,
            _u: &str,
            _h: &[(String, String)],
            _b: &[u8],
            _t: Duration,
        ) -> Result<HttpResponse, HttpError> {
            Err(HttpError::Transport("offline".into()))
        }
    }

    struct FakeSetter;
    impl WallpaperSetter for FakeSetter {
        fn set_wallpaper(&self, _path: &Path) -> bool {
            true
        }
    }

    fn now() -> DateTime<FixedOffset> {
        DateTime::parse_from_rfc3339("2026-12-23T10:00:00+05:30").unwrap()
    }

    struct Harness {
        _tmp: tempfile::TempDir,
        paths: AppPaths,
        cfg: Config,
        http: FakeHttp,
        setter: FakeSetter,
        gate: RefillGate,
        log: Logger,
        opened: RefCell<Vec<String>>,
    }

    impl Harness {
        fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let paths = AppPaths::new(tmp.path());
            paths.ensure_dirs().unwrap();
            let log = Logger::new(paths.log(), false, false);
            Self {
                _tmp: tmp,
                paths,
                cfg: Config::default(),
                http: FakeHttp,
                setter: FakeSetter,
                gate: RefillGate::new(),
                log,
                opened: RefCell::new(Vec::new()),
            }
        }

        fn dispatch(&self, action: TrayAction) -> DispatchOutcome {
            let ctx = ActionContext {
                paths: &self.paths,
                cfg: &self.cfg,
                http: &self.http,
                setter: &self.setter,
                gate: &self.gate,
                sleeper: &|_| {},
                now: now(),
            };
            let opener = |target: &str| {
                self.opened.borrow_mut().push(target.to_string());
                true
            };
            let deps = DispatchDeps {
                ctx: &ctx,
                opener: &opener,
                log: &self.log,
                version: "0.1.0",
                now_epoch: now().timestamp() as f64,
            };
            let mut rng = StdRng::seed_from_u64(3);
            dispatch(action, &deps, &mut rng)
        }

        fn set_current(&self, id: &str) {
            let file = format!("{id}.jpg");
            std::fs::write(self.paths.queue_dir().join(&file), b"jpeg").unwrap();
            save_current(
                &self.paths,
                &Current {
                    file,
                    id: id.into(),
                    key: id.into(),
                    pin_url: format!("https://www.pinterest.com/pin/{id}/"),
                    category: "anime".into(),
                    ..Default::default()
                },
            )
            .unwrap();
        }

        fn add_queue(&self, ids: &[&str]) {
            let queue = ids
                .iter()
                .map(|id| {
                    let file = format!("{id}.jpg");
                    std::fs::write(self.paths.queue_dir().join(&file), b"jpeg").unwrap();
                    QueueItem {
                        id: id.to_string(),
                        key: id.to_string(),
                        file,
                        luminance: Some(0.5),
                        ..Default::default()
                    }
                })
                .collect::<Vec<_>>();
            save_queue(&self.paths, &queue).unwrap();
        }
    }

    #[test]
    fn change_like_keep_resume_messages() {
        let h = Harness::new();
        let out = h.dispatch(TrayAction::Like);
        assert!(!out.ok);
        assert!(out.message.contains("nothing to like"));

        h.set_current("cur");
        h.add_queue(&["next"]);
        let out = h.dispatch(TrayAction::Change);
        assert!(out.ok);
        assert_eq!(out.message, "New wallpaper set.");
        assert_eq!(load_current(&h.paths).unwrap().id, "next");

        let out = h.dispatch(TrayAction::Like);
        assert!(out.ok && out.feedback_send_needed);
        assert!(!is_paused(&h.paths), "Like never pauses");

        let out = h.dispatch(TrayAction::Keep);
        assert!(out.ok);
        assert_eq!(
            out.message,
            "Saved to Favorites. Wallpaper changes are paused."
        );
        assert!(is_paused(&h.paths));

        let out = h.dispatch(TrayAction::Resume);
        assert!(out.ok);
        assert!(!is_paused(&h.paths));
        assert_eq!(feedback_counts(&h.paths).liked, 2, "like + keep-like");
    }

    #[test]
    fn change_empty_queue_offline_message() {
        let h = Harness::new();
        h.set_current("cur");
        let out = h.dispatch(TrayAction::Change);
        assert!(!out.ok);
        assert!(out.message.contains("Current wallpaper kept"));
    }

    #[test]
    fn not_for_me_and_open_pin() {
        let h = Harness::new();
        h.set_current("cur");
        h.add_queue(&["fresh"]);
        let out = h.dispatch(TrayAction::OpenPin);
        assert!(out.ok);
        assert_eq!(
            h.opened.borrow().as_slice(),
            ["https://www.pinterest.com/pin/cur/"]
        );

        let out = h.dispatch(TrayAction::NotForMe);
        assert!(out.ok && out.feedback_send_needed);
        assert_eq!(load_current(&h.paths).unwrap().id, "fresh");
    }

    #[test]
    fn favorites_and_settings_open_paths() {
        let h = Harness::new();
        let out = h.dispatch(TrayAction::Favorites);
        assert!(out.ok);
        assert!(h.opened.borrow()[0].ends_with("Favorites"));

        assert!(!h.paths.config().exists());
        let out = h.dispatch(TrayAction::Settings);
        assert!(out.ok);
        assert!(h.paths.config().exists(), "config created for editing");
        assert!(h.opened.borrow()[1].ends_with("config.json"));
    }

    #[test]
    fn update_actions_with_pending_and_snooze() {
        let h = Harness::new();
        // Offline check must never claim "latest version".
        let out = h.dispatch(TrayAction::CheckUpdate);
        assert!(!out.ok);
        assert!(out.message.contains("Could not check"), "{}", out.message);

        save_update_state(
            &h.paths,
            &UpdateState {
                available: Some(AvailableUpdate {
                    version: "0.2.0".into(),
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .unwrap();
        // Still offline: honest failure, pending update kept in state.
        let out = h.dispatch(TrayAction::CheckUpdate);
        assert!(!out.ok);
        assert!(out.message.contains("Could not check"), "{}", out.message);

        let out = h.dispatch(TrayAction::Update);
        assert!(out.ok);
        assert!(
            out.message.contains("install it quietly"),
            "{}",
            out.message
        );

        let out = h.dispatch(TrayAction::SnoozeUpdate);
        assert!(out.ok);
        assert!(out.message.contains("will not be offered again"));
        let out = h.dispatch(TrayAction::SnoozeUpdate);
        assert_eq!(out.message, "No update is pending.");
    }

    #[test]
    fn open_app_and_exit_are_total() {
        let h = Harness::new();
        assert_eq!(
            h.dispatch(TrayAction::OpenApp).message,
            "Opening Wallpaper App..."
        );
        assert_eq!(h.dispatch(TrayAction::Exit).message, "exit");
    }
}
