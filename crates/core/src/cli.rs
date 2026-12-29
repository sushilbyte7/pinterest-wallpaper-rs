//! Headless CLI modes (plan 1.8, Python `wallpaper.py main()` parity).
//!
//! Parsing and mode logic live in core so they are unit-tested on
//! Linux with a mock setter/opener/HTTP; the app binary only wires
//! real dependencies (Windows setter + shell opener) and prints the
//! returned lines. No-args is tray mode, handled by the app, not here.
//!
//! Exit codes (Python parity): logon/boot modes (`--apply`,
//! `--refill`, `--preapply`) always exit 0 - they must never fail a
//! logon/boot; real errors go to the log. Manual modes exit 1 when
//! there was nothing to do (no wallpaper set yet, feed unconfigured).
//! Usage errors exit 2 (argparse parity). `--self-check` exits 0/1
//! for the post-install/update verification (plan section 4 item 7).

use crate::actions;
use crate::apply::{apply_next, is_paused, last_changed_at, next_eligible_at, set_paused};
use crate::apply::{ApplyOptions, ApplyOutcome, WallpaperSetter};
use crate::config::{Config, FEEDBACK_URL_PLACEHOLDER, FEED_URL_PLACEHOLDER};
use crate::data::{load_blocklist, load_current, load_queue};
use crate::feed::{fetch_feed, rank_candidates};
use crate::feedback::{feedback_counts, like_current, pending_feedback_count};
use crate::feedback::{send_pending_feedback, send_telemetry};
use crate::http::{url_allowed, HttpClient};
use crate::log::Logger;
use crate::paths::AppPaths;
use crate::preapply::{
    preapply_next, register_preapply_task, register_preapply_task_direct, unregister_preapply_task,
    ElevationLauncher, PreapplyDeps, PreapplyRequest,
};
use crate::queue::{refill, refill_threshold, RefillGate, Sleeper};
use crate::tasks::{delete_task, register_user_tasks, unregister_user_tasks, RegistrationDeps};
use chrono::{DateTime, FixedOffset};
use rand::Rng;
use std::collections::HashSet;

/// Opens a URL or local path in the shell (browser / Explorer).
/// Windows implementation lives in the win crate; tests record calls.
pub trait Opener {
    fn open(&self, target: &str) -> bool;
}

impl<F: Fn(&str) -> bool> Opener for F {
    fn open(&self, target: &str) -> bool {
        self(target)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mode {
    /// No CLI flag: tray (+ window on demand). App-handled.
    Tray,
    Apply {
        force: bool,
    },
    Refill {
        limit: Option<u64>,
    },
    DryRun,
    Like,
    Keep,
    Resume,
    NotForMe,
    OpenPin,
    Status,
    SelfCheck,
    /// Force an update check (Step 9; install via tray/app updater).
    CheckUpdate,
    /// Roll back from the cached previous installer (Step 9).
    RollbackUpdate,
    /// Register Apply/Refill tasks + Startup shortcut (Step 7);
    /// Step 8 adds the elevated SYSTEM preapply task attempt.
    RegisterTasks,
    /// Remove only the -RS tasks + shortcut (never Python entries).
    UnregisterTasks,
    /// Elevated helper: create only the SYSTEM preapply task
    /// (re-launched via UAC by --register-tasks; not for direct use).
    RegisterPreapplyTask {
        user_sid: String,
        user_name: String,
        profile_path: Option<String>,
    },
    /// Elevated helper: remove only the SYSTEM preapply task.
    UnregisterPreapplyTask,
    /// SYSTEM boot task (Step 8). Always exits 0.
    Preapply {
        user_sid: String,
        user_name: String,
        profile_path: Option<String>,
    },
}

impl Mode {
    /// Logon/boot modes must never fail the logon/boot (exit 0).
    pub fn never_fails(&self) -> bool {
        matches!(
            self,
            Mode::Apply { .. } | Mode::Refill { .. } | Mode::Preapply { .. }
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cli {
    pub mode: Mode,
    pub verbose: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParseOutcome {
    Run(Cli),
    /// `--help`/`-h`: print usage, exit 0.
    Help,
    /// Usage error: print message + usage, exit 2.
    Error(String),
}

pub const USAGE: &str = "\
Pinterest Wallpaper RS - curated-feed wallpaper changer

Usage: pinterest-wallpaper-rs [MODE] [OPTIONS]
  (no mode)            tray icon (+ app window on demand)
  --apply [--force]    startup apply: set next queued wallpaper if the
                       minimum change interval has passed (logon task)
  --refill [--limit N] top up the queue from the feed (background task)
  --dry-run            fetch the feed and show what would be queued
  --like               like the current wallpaper (feedback only)
  --keep               save current wallpaper to Favorites + pause
  --resume             resume rotation after --keep
  --not-for-me         block current wallpaper forever and replace it
  --open-pin           open the current wallpaper's original pin
  --status             show paused/current/queue/favorites status
  --self-check         verify install/data integrity (exit 0 = healthy);
                       also verifies a pending update after install
  --check-update       check for a newer release (install via tray/app)
  --rollback-update    reinstall the cached previous version (data kept)
  --register-tasks     register logon apply/refill tasks + tray shortcut
  --unregister-tasks   remove those tasks + shortcut (data kept)
  --preapply --user-sid <SID> --user-name <DOMAIN\\user>
                       boot task (SYSTEM, before logon; exit 0 always)
  --verbose            debug logging
  --help               this text";

/// Parse argv (without program name). Mode flags are mutually
/// exclusive (argparse parity); `--force` only affects `--apply`,
/// `--limit` only `--refill`, both are accepted and ignored elsewhere
/// exactly like the Python CLI.
pub fn parse_args(args: &[String]) -> ParseOutcome {
    let mut mode: Option<Mode> = None;
    let mut force = false;
    let mut limit: Option<u64> = None;
    let mut verbose = false;
    let mut user_sid = String::new();
    let mut user_name = String::new();
    let mut profile_path: Option<String> = None;

    let mut set_mode = |new: Mode, flag: &str| -> Result<(), String> {
        if mode.is_some() {
            return Err(format!("{flag} cannot be combined with another mode"));
        }
        mode = Some(new);
        Ok(())
    };

    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        // Support --flag=value for value options.
        let (flag, inline_value) = match arg.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f, Some(v.to_string())),
            _ => (arg, None),
        };
        let take_value = |i: &mut usize| -> Result<String, String> {
            if let Some(v) = &inline_value {
                return Ok(v.clone());
            }
            *i += 1;
            args.get(*i)
                .cloned()
                .ok_or_else(|| format!("{flag} needs a value"))
        };
        let result: Result<(), String> = (|| {
            match flag {
                "--help" | "-h" => return Err("\0help".to_string()),
                "--verbose" => verbose = true,
                "--force" => force = true,
                "--apply" => set_mode(Mode::Apply { force: false }, flag)?,
                "--refill" => set_mode(Mode::Refill { limit: None }, flag)?,
                "--dry-run" => set_mode(Mode::DryRun, flag)?,
                "--like" => set_mode(Mode::Like, flag)?,
                "--keep" => set_mode(Mode::Keep, flag)?,
                "--resume" => set_mode(Mode::Resume, flag)?,
                "--not-for-me" => set_mode(Mode::NotForMe, flag)?,
                "--open-pin" => set_mode(Mode::OpenPin, flag)?,
                "--status" => set_mode(Mode::Status, flag)?,
                "--self-check" => set_mode(Mode::SelfCheck, flag)?,
                "--check-update" => set_mode(Mode::CheckUpdate, flag)?,
                "--rollback-update" => set_mode(Mode::RollbackUpdate, flag)?,
                "--register-tasks" => set_mode(Mode::RegisterTasks, flag)?,
                "--register-preapply-task" => set_mode(
                    Mode::RegisterPreapplyTask {
                        user_sid: String::new(),
                        user_name: String::new(),
                        profile_path: None,
                    },
                    flag,
                )?,
                "--unregister-preapply-task" => set_mode(Mode::UnregisterPreapplyTask, flag)?,
                "--unregister-tasks" => set_mode(Mode::UnregisterTasks, flag)?,
                "--preapply" => set_mode(
                    Mode::Preapply {
                        user_sid: String::new(),
                        user_name: String::new(),
                        profile_path: None,
                    },
                    flag,
                )?,
                "--limit" => {
                    let raw = take_value(&mut i)?;
                    limit = Some(
                        raw.parse::<u64>()
                            .map_err(|_| format!("--limit must be a whole number, got '{raw}'"))?,
                    );
                }
                "--user-sid" => user_sid = take_value(&mut i)?,
                "--user-name" => user_name = take_value(&mut i)?,
                "--profile-path" => profile_path = Some(take_value(&mut i)?),
                other => return Err(format!("unknown argument: {other}")),
            }
            Ok(())
        })();
        if let Err(message) = result {
            if message == "\0help" {
                return ParseOutcome::Help;
            }
            return ParseOutcome::Error(message);
        }
        i += 1;
    }

    let mode = match mode {
        None => Mode::Tray,
        Some(Mode::Apply { .. }) => Mode::Apply { force },
        Some(Mode::Refill { .. }) => Mode::Refill { limit },
        Some(Mode::Preapply { .. }) => Mode::Preapply {
            user_sid,
            user_name,
            profile_path,
        },
        Some(Mode::RegisterPreapplyTask { .. }) => Mode::RegisterPreapplyTask {
            user_sid,
            user_name,
            profile_path,
        },
        Some(other) => other,
    };
    ParseOutcome::Run(Cli { mode, verbose })
}

/// Everything a CLI run needs, injected for tests.
pub struct CliDeps<'a> {
    pub paths: &'a AppPaths,
    pub cfg: &'a Config,
    pub http: &'a dyn HttpClient,
    pub setter: &'a dyn WallpaperSetter,
    pub opener: &'a dyn Opener,
    pub gate: &'a RefillGate,
    pub sleeper: Sleeper<'a>,
    pub log: &'a Logger,
    pub version: &'a str,
    pub now: DateTime<FixedOffset>,
    /// Registration wiring (Step 7/8); `None` off Windows / in tests
    /// that do not exercise registration.
    pub registration: Option<&'a RegistrationDeps<'a>>,
    /// Preapply wiring (Step 8); `None` off Windows.
    pub preapply: Option<&'a PreapplyDeps<'a>>,
    /// UAC elevation launcher (Step 8); `None` off Windows.
    pub elevation: Option<&'a dyn ElevationLauncher>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliResult {
    pub exit_code: i32,
    /// Lines for stdout (empty for scheduled modes under GUI subsystem).
    pub lines: Vec<String>,
}

impl CliResult {
    fn new(exit_code: i32, lines: Vec<String>) -> Self {
        Self { exit_code, lines }
    }
    fn ok(lines: Vec<String>) -> Self {
        Self::new(0, lines)
    }
}

/// Original pin URL for the current wallpaper (stored pin_url, else
/// built from pin_id), or "" when none is stored. Python parity.
pub fn current_pin_url(paths: &AppPaths) -> String {
    let Some(current) = load_current(paths) else {
        return String::new();
    };
    if !current.pin_url.is_empty() {
        current.pin_url
    } else if !current.pin_id.is_empty() {
        format!("https://www.pinterest.com/pin/{}/", current.pin_id)
    } else {
        String::new()
    }
}

/// Open the current pin in the browser. Only HTTPS (or localhost)
/// URLs are handed to the shell, so a tampered data file cannot make
/// the app launch arbitrary protocols/files.
pub fn open_original_pin(paths: &AppPaths, opener: &dyn Opener, log: &Logger) -> bool {
    let url = current_pin_url(paths);
    if url.is_empty() {
        log.warning("No original pin link is stored for the current wallpaper.");
        return false;
    }
    if !url_allowed(&url) {
        log.warning(&format!("Refusing to open non-HTTPS pin URL: {url}"));
        return false;
    }
    log.info(&format!("Opening original pin: {url}"));
    opener.open(&url)
}

fn action_ctx<'a>(deps: &'a CliDeps<'a>) -> actions::ActionContext<'a> {
    actions::ActionContext {
        paths: deps.paths,
        cfg: deps.cfg,
        http: deps.http,
        setter: deps.setter,
        gate: deps.gate,
        sleeper: deps.sleeper,
        now: deps.now,
    }
}

fn send_feedback(deps: &CliDeps) {
    let sent = send_pending_feedback(
        deps.paths,
        deps.cfg,
        deps.http,
        deps.now.timestamp() as f64,
        false,
    );
    if sent > 0 {
        deps.log.info(&format!("Sent {sent} feedback entr(ies)."));
    }
}

/// Run one parsed CLI mode. Tray mode is app-handled; passing it
/// here is a programming error reported as exit 2, never a panic.
pub fn run_cli(cli: &Cli, deps: &CliDeps, rng: &mut impl Rng) -> CliResult {
    let _ = deps.paths.ensure_dirs();
    match &cli.mode {
        Mode::Tray => CliResult::new(
            2,
            vec!["Tray mode is handled by the app, not the CLI runner.".into()],
        ),
        Mode::Apply { force } => run_apply(*force, deps, rng),
        Mode::Refill { limit } => {
            let added = refill(
                deps.paths,
                deps.cfg,
                deps.http,
                rng,
                deps.sleeper,
                *limit,
                deps.now,
            );
            let ready = load_queue(deps.paths).len();
            deps.log.info(&format!(
                "Refill done: added {added}, queue {ready}/{}.",
                deps.cfg.queue_size
            ));
            CliResult::ok(vec![format!(
                "Queue: {ready}/{} wallpapers ready (added {added}).",
                deps.cfg.queue_size
            )])
        }
        Mode::DryRun => run_dry_run(deps, rng),
        Mode::Like => run_like(deps),
        Mode::Keep => run_keep(deps),
        Mode::Resume => {
            set_paused(deps.paths, false, deps.now);
            deps.log.info("Rotation resumed via --resume.");
            CliResult::ok(vec![
                "Rotation resumed. A new wallpaper will be set at next PC startup.".into(),
                "To change it right now, run 'Change Wallpaper Now'.".into(),
            ])
        }
        Mode::NotForMe => run_not_for_me(deps, rng),
        Mode::OpenPin => {
            if open_original_pin(deps.paths, deps.opener, deps.log) {
                CliResult::ok(vec!["Opening the original pin in your browser...".into()])
            } else {
                CliResult::new(
                    1,
                    vec!["No original pin link is stored for the current wallpaper yet.".into()],
                )
            }
        }
        Mode::Status => CliResult::ok(status_lines(deps)),
        Mode::SelfCheck => run_self_check(deps),
        Mode::CheckUpdate => run_check_update(deps),
        Mode::RollbackUpdate => run_rollback_update(deps),
        Mode::RegisterTasks => run_register_tasks(deps),
        Mode::UnregisterTasks => run_unregister_tasks(deps),
        Mode::Preapply {
            user_sid,
            user_name,
            profile_path,
        } => {
            // Exit 0 ALWAYS (boot task must never fail boot), even
            // on missing identity or missing Windows wiring.
            if user_sid.is_empty() || user_name.is_empty() {
                deps.log
                    .error("--preapply needs --user-sid and --user-name; doing nothing.");
                return CliResult::ok(vec![]);
            }
            let Some(preapply) = deps.preapply else {
                deps.log
                    .warning("--preapply wiring unavailable (not Windows?); doing nothing.");
                return CliResult::ok(vec![]);
            };
            let request = PreapplyRequest {
                user_sid: user_sid.clone(),
                user_name: user_name.clone(),
                profile_path: profile_path.clone().map(std::path::PathBuf::from),
            };
            let outcome =
                preapply_next(deps.paths, deps.cfg, &request, preapply, deps.now, deps.log);
            deps.log
                .info(&format!("--preapply finished: {outcome:?} (exit 0)."));
            CliResult::ok(vec![])
        }
        Mode::RegisterPreapplyTask {
            user_sid,
            user_name,
            profile_path,
        } => {
            // Elevated helper: identity comes from the parent
            // process arguments (the elevated token may be an
            // admin's, not the target user's).
            let Some(registration) = deps.registration else {
                return CliResult::new(1, vec!["registration unavailable".into()]);
            };
            if user_sid.is_empty() || user_name.is_empty() {
                deps.log
                    .error("--register-preapply-task needs --user-sid and --user-name");
                return CliResult::new(1, vec!["missing user identity".into()]);
            }
            let mut spec = registration.spec.clone();
            spec.user_sid = user_sid.clone();
            spec.user_id = user_name.clone();
            if let Some(profile) = profile_path {
                spec.profile_path = std::path::PathBuf::from(profile);
            }
            let scoped = RegistrationDeps {
                runner: registration.runner,
                shortcut: registration.shortcut,
                spec,
            };
            let entry = register_preapply_task_direct(deps.paths, &scoped, deps.log);
            let code = if entry.ok { 0 } else { 1 };
            CliResult::new(code, vec![entry.line()])
        }
        Mode::UnregisterPreapplyTask => {
            let Some(registration) = deps.registration else {
                return CliResult::new(1, vec!["registration unavailable".into()]);
            };
            let entry = delete_task(
                &registration.spec,
                registration.runner,
                deps.log,
                crate::names::TASK_PREAPPLY,
            );
            let code = if entry.ok { 0 } else { 1 };
            CliResult::new(code, vec![entry.line()])
        }
    }
}

/// `--register-tasks`: Apply + Refill + Startup shortcut (Step 7).
/// Exit 0 only when every entry registered; per-entry lines say
/// exactly what failed (never a silent half-install).
fn run_register_tasks(deps: &CliDeps) -> CliResult {
    let Some(registration) = deps.registration else {
        deps.log
            .error("--register-tasks is not available in this build/platform.");
        return CliResult::new(
            1,
            vec!["Task registration is only available on Windows.".into()],
        );
    };
    let mut report = register_user_tasks(deps.paths, registration, deps.log);
    // Step 8: SYSTEM pre-logon task (one UAC prompt; declining
    // degrades gracefully to logon-only with a clear OFF line).
    match deps.elevation {
        Some(elevation) => report.push(register_preapply_task(
            deps.paths,
            registration,
            elevation,
            deps.log,
        )),
        None => report.push(crate::tasks::EntryResult {
            name: crate::names::TASK_PREAPPLY.to_string(),
            ok: true,
            detail: "pre-logon change is OFF (elevation unavailable in this build); \
                     the wallpaper will change just after logon instead"
                .to_string(),
        }),
    }
    let mut lines = report.lines();
    if report.all_ok() {
        lines.push(
            "Registered: wallpaper applies at logon, queue refills 2 min after logon then every 4 hours, tray starts at logon."
                .into(),
        );
        CliResult::ok(lines)
    } else {
        lines.push(
            "Some entries failed (see above and data\\wallpaper.log). Re-running --register-tasks is safe."
                .into(),
        );
        CliResult::new(1, lines)
    }
}

/// `--unregister-tasks`: remove only -RS entries; config/data/
/// Favorites untouched. Idempotent (already-absent is success).
fn run_unregister_tasks(deps: &CliDeps) -> CliResult {
    let Some(registration) = deps.registration else {
        deps.log
            .error("--unregister-tasks is not available in this build/platform.");
        return CliResult::new(
            1,
            vec!["Task registration is only available on Windows.".into()],
        );
    };
    let mut report = unregister_user_tasks(registration, deps.log);
    match deps.elevation {
        Some(elevation) => report.push(unregister_preapply_task(registration, elevation, deps.log)),
        None => report.push(delete_task(
            &registration.spec,
            registration.runner,
            deps.log,
            crate::names::TASK_PREAPPLY,
        )),
    }
    let mut lines = report.lines();
    if report.all_ok() {
        lines.push("Unregistered. Your config, queue and Favorites were not touched.".into());
        CliResult::ok(lines)
    } else {
        lines.push("Some entries could not be removed (see above and data\\wallpaper.log).".into());
        CliResult::new(1, lines)
    }
}

fn run_apply(force: bool, deps: &CliDeps, rng: &mut impl Rng) -> CliResult {
    if force && is_paused(deps.paths) {
        set_paused(deps.paths, false, deps.now);
    }
    let options = if force {
        ApplyOptions::manual()
    } else {
        ApplyOptions::startup()
    };
    let outcome = apply_next(deps.paths, deps.cfg, deps.setter, options, deps.now);
    match &outcome {
        ApplyOutcome::Changed { file, id } => deps.log.info(&format!(
            "Startup apply: wallpaper changed to {file} ({id})."
        )),
        ApplyOutcome::Paused => deps.log.info("Startup apply: paused, keeping wallpaper."),
        ApplyOutcome::IntervalNotDue { eligible_at } => deps.log.info(&format!(
            "Startup apply: interval not due until {eligible_at}, keeping wallpaper."
        )),
        ApplyOutcome::QueueEmpty => deps
            .log
            .warning("Startup apply: queue empty, current wallpaper kept."),
        ApplyOutcome::SetterFailed => deps
            .log
            .error("Startup apply: could not set wallpaper, current kept."),
        ApplyOutcome::LockFailed => deps
            .log
            .warning("Startup apply: could not take the file lock, skipping."),
    }
    if pending_feedback_count(deps.paths) > 0 {
        send_feedback(deps);
    }
    // A startup change (or a skipped one) must not leave a low queue
    // waiting hours for the scheduled refill (Python parity).
    if deps.cfg.feed_is_configured()
        && (load_queue(deps.paths).len() as u64) < refill_threshold(deps.cfg)
    {
        deps.log.info(&format!(
            "Queue low after startup apply ({}/{}); refilling now.",
            load_queue(deps.paths).len(),
            deps.cfg.queue_size
        ));
        refill(
            deps.paths,
            deps.cfg,
            deps.http,
            rng,
            deps.sleeper,
            None,
            deps.now,
        );
    }
    send_telemetry(deps.paths, deps.cfg, deps.http, "startup", deps.now);
    CliResult::ok(vec![]) // never fail logon
}

fn run_dry_run(deps: &CliDeps, rng: &mut impl Rng) -> CliResult {
    if !deps.cfg.feed_is_configured() {
        return CliResult::new(
            1,
            vec![format!(
                "feed_url is not set in config.json yet ({FEED_URL_PLACEHOLDER}), \
                 so there is no feed to check."
            )],
        );
    }
    let candidates = fetch_feed(deps.cfg, deps.http);
    let exclude: HashSet<String> = crate::data::load_history(deps.paths).into_iter().collect();
    let ranked = rank_candidates(candidates.clone(), deps.cfg, &exclude, rng);
    let mut lines = vec![format!(
        "Feed: {} wallpapers, {} usable (not seen before, landscape, big enough)",
        candidates.len(),
        ranked.len()
    )];
    for cand in ranked.iter().take(5) {
        let category = if cand.category.is_empty() {
            "feed"
        } else {
            &cand.category
        };
        lines.push(format!(
            "  {}x{}  [{}] {}  {}",
            cand.width, cand.height, category, cand.id, cand.url
        ));
    }
    CliResult::ok(lines)
}

fn run_like(deps: &CliDeps) -> CliResult {
    if like_current(deps.paths, deps.now).is_none() {
        return CliResult::new(
            1,
            vec!["No wallpaper has been set yet, so there is nothing to like.".into()],
        );
    }
    send_feedback(deps);
    if deps.cfg.feedback_is_configured() && pending_feedback_count(deps.paths) == 0 {
        CliResult::ok(vec![
            "Liked! Thanks - Muse will learn your taste. Rotation continues as normal.".into(),
        ])
    } else {
        CliResult::ok(vec![
            "Liked! Thanks - Muse will learn your taste. Feedback is saved and \
             will be sent when the feedback endpoint is set / you are online. \
             Rotation continues as normal."
                .into(),
        ])
    }
}

fn run_keep(deps: &CliDeps) -> CliResult {
    let (outcome, saved) = actions::keep(&action_ctx(deps));
    match saved {
        Some(path) => {
            send_feedback(deps);
            deps.log
                .info(&format!("Kept wallpaper: {}", path.display()));
            CliResult::ok(vec![
                format!("Saved: {}", path.display()),
                "The wallpaper will not change now. To start again, run \
                 'Resume Wallpaper Changes'."
                    .into(),
            ])
        }
        None => {
            let _ = outcome;
            CliResult::new(
                1,
                vec!["No wallpaper has been set yet, so nothing was saved.".into()],
            )
        }
    }
}

fn run_not_for_me(deps: &CliDeps, rng: &mut impl Rng) -> CliResult {
    let had_current = load_current(deps.paths)
        .map(|c| !c.file.is_empty())
        .unwrap_or(false);
    let outcome = actions::not_for_me(&action_ctx(deps), rng);
    send_feedback(deps);
    // Python parity: --not-for-me always exits 0.
    if outcome.ok {
        CliResult::ok(vec![
            "Blocked. That wallpaper will never come back, and a new one has \
             been set. Muse noted the dislike."
                .into(),
        ])
    } else if had_current {
        CliResult::ok(vec![
            "Blocked. That wallpaper will never come back. No fresh wallpaper \
             could be fetched right now (offline, or nothing new in the feed), \
             so it stays on screen until a refill replaces and deletes it. \
             Muse noted the dislike."
                .into(),
        ])
    } else {
        CliResult::ok(vec![
            "No wallpaper has been set yet, so nothing was blocked.".into(),
        ])
    }
}

/// Python `%g` formatting for the interval (6 -> "6", 4.5 -> "4.5").
fn format_g(value: f64) -> String {
    let text = format!("{value:.6}");
    let text = text.trim_end_matches('0').trim_end_matches('.');
    if text.is_empty() || text == "-" {
        "0".to_string()
    } else {
        text.to_string()
    }
}

/// `--status` lines, field-for-field with the Python CLI.
pub fn status_lines(deps: &CliDeps) -> Vec<String> {
    let paths = deps.paths;
    let cfg = deps.cfg;
    let current = load_current(paths);
    let favorites = std::fs::read_dir(paths.favorites_dir())
        .map(|entries| {
            entries
                .filter_map(|e| e.ok())
                .filter(|e| {
                    e.path()
                        .extension()
                        .map(|ext| ext.eq_ignore_ascii_case("jpg"))
                        .unwrap_or(false)
                })
                .count()
        })
        .unwrap_or(0);
    let blocked = load_blocklist(paths);
    let blocked_count = blocked
        .ids
        .iter()
        .chain(blocked.keys.iter())
        .collect::<HashSet<_>>()
        .len();
    let interval = cfg.min_change_interval_hours.max(0.0);
    let last = last_changed_at(paths, deps.now);
    let eligible = next_eligible_at(cfg, last, deps.now);
    let counts = feedback_counts(paths);

    let mut lines = vec![
        format!(
            "Feed URL set: {}",
            if cfg.feed_is_configured() {
                "yes".to_string()
            } else {
                "NO - feed_url in config.json still needs the real address".to_string()
            }
        ),
        format!(
            "Taste keywords (reference): {}",
            if cfg.keywords.is_empty() {
                "-".to_string()
            } else {
                cfg.keywords.join(", ")
            }
        ),
        format!(
            "Paused (keeping current): {}",
            if is_paused(paths) { "YES" } else { "no" }
        ),
        format!(
            "Current wallpaper: {}  ({})",
            current
                .as_ref()
                .map(|c| {
                    if c.file.is_empty() {
                        "-".to_string()
                    } else {
                        c.file.clone()
                    }
                })
                .unwrap_or_else(|| "-".to_string()),
            current
                .as_ref()
                .map(|c| c.source.clone())
                .unwrap_or_default()
        ),
        format!(
            "Ready in queue: {}/{}",
            load_queue(paths).len(),
            cfg.queue_size
        ),
        format!("Saved in Favorites: {favorites}"),
        format!("Blocked with 'Not For Me': {blocked_count}"),
    ];
    if interval > 0.0 {
        lines.push(format!(
            "Minimum change interval: {} hours (changes only at startup, \
             never while the PC is on)",
            format_g(interval)
        ));
    } else {
        lines.push(
            "Minimum change interval: off (changes at every startup, \
             never while the PC is on)"
                .into(),
        );
    }
    lines.push(format!(
        "Last wallpaper change: {}",
        last.map(|t| t.format("%Y-%m-%d %H:%M").to_string())
            .unwrap_or_else(|| "never yet".to_string())
    ));
    if is_paused(paths) {
        lines.push("Next change: none while paused (kept wallpaper)".into());
    } else if let Some(eligible) = eligible {
        lines.push(format!(
            "Next change eligible: at the first startup after {}",
            eligible.format("%Y-%m-%d %H:%M")
        ));
    } else {
        lines.push(
            "Next change eligible: at next startup (pre-set before sign-in \
             by the boot task)"
                .into(),
        );
    }
    lines.push(format!(
        "Feedback endpoint set: {}",
        if cfg.feedback_is_configured() {
            "yes".to_string()
        } else {
            "NO - feedback_url in config.json still needs the real address; \
             feedback is queued locally"
                .to_string()
        }
    ));
    lines.push(format!("Pending feedback to send: {}", counts.pending));
    lines.push(format!(
        "Feedback given: {} liked, {} disliked ({} sent)",
        counts.liked, counts.disliked, counts.sent
    ));
    if let Some(current) = &current {
        if !current.pin_url.is_empty() {
            lines.push(format!("Original pin: {}", current.pin_url));
        }
    }
    lines
}

fn run_check_update(deps: &CliDeps) -> CliResult {
    if !crate::update_check::endpoint_configured() {
        return CliResult::new(
            crate::update_install::UpdateStage::Check.exit_code(),
            vec![format!(
                "Update checking is not configured in this build yet \
                 (installed v{}). No release endpoint is set.",
                deps.version
            )],
        );
    }
    match crate::update_check::check_for_update(
        deps.paths,
        deps.http,
        deps.version,
        deps.now.timestamp() as f64,
        true,
    ) {
        Some(version) => CliResult::ok(vec![format!(
            "Update available: v{version} (installed v{}). Install it \
             from the tray menu or app banner.",
            deps.version
        )]),
        None => CliResult::ok(vec![format!(
            "You are on the latest version (v{}).",
            deps.version
        )]),
    }
}

fn run_rollback_update(deps: &CliDeps) -> CliResult {
    let runner = crate::child::RealRunner;
    let outcome = crate::update_install::rollback(
        deps.paths,
        &runner,
        crate::update_install::ROLLBACK_TIMEOUT,
    );
    CliResult::new(outcome.exit_code(), vec![outcome.message().to_string()])
}

/// Shared self-check core (CLI `--self-check`, tray startup
/// pending-update verification, NSIS POSTINSTALL hook).
pub fn self_check(
    paths: &AppPaths,
    cfg: &Config,
    version: &str,
    log: &Logger,
) -> (bool, Vec<String>) {
    self_check_inner(paths, cfg, version, log)
}

fn run_self_check(deps: &CliDeps) -> CliResult {
    let (healthy, mut lines) = self_check_inner(deps.paths, deps.cfg, deps.version, deps.log);
    // Post-update verification (Step 9): a pending marker means an
    // update install launched before this process started.
    match crate::update_install::verify_pending_update(
        deps.paths,
        deps.version,
        healthy,
        deps.now.timestamp() as f64,
    ) {
        crate::update_install::PendingVerdict::NoPending => {
            CliResult::new(if healthy { 0 } else { 1 }, lines)
        }
        crate::update_install::PendingVerdict::Verified { message, .. } => {
            lines.push(message);
            CliResult::new(if healthy { 0 } else { 1 }, lines)
        }
        crate::update_install::PendingVerdict::Failed { stage, message, .. } => {
            lines.push(message);
            CliResult::new(stage.exit_code(), lines)
        }
    }
}

/// Post-install / post-update verification (plan section 4 item 7).
/// Hard failures: base/data not writable, existing config.json
/// corrupt. Everything else is a warning line, so a fresh install
/// with an empty queue and unconfigured feed passes.
fn self_check_inner(
    paths: &AppPaths,
    cfg: &Config,
    version: &str,
    log: &Logger,
) -> (bool, Vec<String>) {
    let mut lines = vec![format!("Pinterest Wallpaper RS v{} self-check", version)];
    let mut healthy = true;

    match paths.ensure_dirs() {
        Ok(()) => lines.push(format!(
            "Base folder: {} (writable)",
            paths.base().display()
        )),
        Err(e) => {
            healthy = false;
            lines.push(format!("FAIL: cannot create data folders: {e}"));
        }
    }
    // Writability probe (ensure_dirs alone does not prove write access).
    let probe = paths.data_dir().join(".self-check-probe");
    match std::fs::write(&probe, b"ok") {
        Ok(()) => {
            let _ = std::fs::remove_file(&probe);
        }
        Err(e) => {
            healthy = false;
            lines.push(format!("FAIL: data folder is not writable: {e}"));
        }
    }

    if paths.config().exists() {
        match crate::store::read_json_value(&paths.config()) {
            Some(serde_json::Value::Object(_)) => {
                lines.push("config.json: present and valid".into())
            }
            _ => {
                healthy = false;
                lines.push("FAIL: config.json exists but is corrupt".into());
            }
        }
    } else {
        lines.push("config.json: not present yet (defaults will be used)".into());
    }
    lines.push(format!(
        "Feed configured: {}",
        if cfg.feed_is_configured() {
            "yes"
        } else {
            "no (bring your own feed)"
        }
    ));
    let queue = load_queue(paths);
    let missing = queue
        .iter()
        .filter(|item| !paths.queue_dir().join(&item.file).exists())
        .count();
    lines.push(format!(
        "Queue: {}/{} ready{}",
        queue.len(),
        cfg.queue_size,
        if missing > 0 {
            format!(" (warning: {missing} queued file(s) missing on disk)")
        } else {
            String::new()
        }
    ));
    lines.push(format!(
        "Feedback placeholders: feed={} feedback={}",
        if cfg.feed_url == FEED_URL_PLACEHOLDER {
            "unset"
        } else {
            "set"
        },
        if cfg.feedback_url == FEEDBACK_URL_PLACEHOLDER {
            "unset"
        } else {
            "set"
        }
    ));
    lines.push(if healthy {
        "Self-check: OK".into()
    } else {
        "Self-check: FAILED".into()
    });
    log.info(&format!(
        "Self-check {} (version {}).",
        if healthy { "OK" } else { "FAILED" },
        version
    ));
    (healthy, lines)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::{save_current, save_queue};
    use crate::http::{HttpError, HttpResponse};
    use crate::models::{Current, QueueItem};
    use rand::rngs::StdRng;
    use rand::SeedableRng;
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::path::Path;
    use std::time::Duration;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    fn parse(list: &[&str]) -> Cli {
        match parse_args(&args(list)) {
            ParseOutcome::Run(cli) => cli,
            other => panic!("expected Run, got {other:?}"),
        }
    }

    #[test]
    fn parse_no_args_is_tray() {
        assert_eq!(parse(&[]).mode, Mode::Tray);
        assert!(!parse(&[]).verbose);
    }

    #[test]
    fn parse_every_mode_and_option() {
        assert_eq!(parse(&["--apply"]).mode, Mode::Apply { force: false });
        assert_eq!(
            parse(&["--apply", "--force"]).mode,
            Mode::Apply { force: true }
        );
        assert_eq!(
            parse(&["--force", "--apply"]).mode,
            Mode::Apply { force: true }
        );
        assert_eq!(parse(&["--refill"]).mode, Mode::Refill { limit: None });
        assert_eq!(
            parse(&["--refill", "--limit", "15"]).mode,
            Mode::Refill { limit: Some(15) }
        );
        assert_eq!(
            parse(&["--refill", "--limit=3"]).mode,
            Mode::Refill { limit: Some(3) }
        );
        assert_eq!(parse(&["--dry-run"]).mode, Mode::DryRun);
        assert_eq!(parse(&["--like"]).mode, Mode::Like);
        assert_eq!(parse(&["--keep"]).mode, Mode::Keep);
        assert_eq!(parse(&["--resume"]).mode, Mode::Resume);
        assert_eq!(parse(&["--not-for-me"]).mode, Mode::NotForMe);
        assert_eq!(parse(&["--open-pin"]).mode, Mode::OpenPin);
        assert_eq!(parse(&["--status"]).mode, Mode::Status);
        assert_eq!(parse(&["--self-check"]).mode, Mode::SelfCheck);
        assert_eq!(parse(&["--check-update"]).mode, Mode::CheckUpdate);
        assert_eq!(parse(&["--rollback-update"]).mode, Mode::RollbackUpdate);
        assert_eq!(
            parse(&[
                "--preapply",
                "--user-sid",
                "S-1-5-21-1",
                "--user-name",
                "PC\\user",
                "--profile-path",
                "C:\\Users\\user"
            ])
            .mode,
            Mode::Preapply {
                user_sid: "S-1-5-21-1".into(),
                user_name: "PC\\user".into(),
                profile_path: Some("C:\\Users\\user".into()),
            }
        );
        assert!(parse(&["--status", "--verbose"]).verbose);
        // --force/--limit without their mode: accepted, ignored (Python).
        assert_eq!(parse(&["--status", "--force"]).mode, Mode::Status);
    }

    #[test]
    fn parse_errors_exit_2_and_help() {
        assert_eq!(parse_args(&args(&["--help"])), ParseOutcome::Help);
        assert_eq!(parse_args(&args(&["-h"])), ParseOutcome::Help);
        for bad in [
            vec!["--apply", "--refill"],
            vec!["--like", "--keep"],
            vec!["--bogus"],
            vec!["positional"],
            vec!["--refill", "--limit", "abc"],
            vec!["--refill", "--limit", "-1"],
            vec!["--refill", "--limit"],
            vec!["--preapply", "--user-sid"],
        ] {
            assert!(
                matches!(parse_args(&args(&bad)), ParseOutcome::Error(_)),
                "{bad:?} should be a usage error"
            );
        }
    }

    #[test]
    fn never_fails_modes() {
        assert!(Mode::Apply { force: false }.never_fails());
        assert!(Mode::Refill { limit: None }.never_fails());
        assert!(Mode::Preapply {
            user_sid: String::new(),
            user_name: String::new(),
            profile_path: None
        }
        .never_fails());
        assert!(!Mode::Like.never_fails());
        assert!(!Mode::Status.never_fails());
    }

    // ---- run logic with fakes ----

    #[derive(Default)]
    struct FakeHttp {
        routes: HashMap<String, Vec<u8>>,
    }
    impl HttpClient for FakeHttp {
        fn get(
            &self,
            url: &str,
            _h: &[(String, String)],
            _m: usize,
            _t: Duration,
        ) -> Result<HttpResponse, HttpError> {
            match self.routes.get(url) {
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
            Err(HttpError::Transport("offline".into()))
        }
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

    fn now() -> DateTime<FixedOffset> {
        DateTime::parse_from_rfc3339("2026-12-23T10:00:00+05:30").unwrap()
    }

    struct Harness {
        _tmp: tempfile::TempDir,
        paths: AppPaths,
        cfg: Config,
        http: FakeHttp,
        setter: FakeSetter,
        opened: RefCell<Vec<String>>,
        gate: RefillGate,
        log: Logger,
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
                http: FakeHttp::default(),
                setter: FakeSetter {
                    ok: true,
                    calls: RefCell::new(Vec::new()),
                },
                opened: RefCell::new(Vec::new()),
                gate: RefillGate::new(),
                log,
            }
        }

        fn run(&self, list: &[&str]) -> CliResult {
            let cli = parse(list);
            let opener = |target: &str| {
                self.opened.borrow_mut().push(target.to_string());
                true
            };
            let deps = CliDeps {
                paths: &self.paths,
                cfg: &self.cfg,
                http: &self.http,
                setter: &self.setter,
                opener: &opener,
                gate: &self.gate,
                sleeper: &|_| {},
                log: &self.log,
                version: "0.1.0",
                now: now(),
                registration: None,
                preapply: None,
                elevation: None,
            };
            let mut rng = StdRng::seed_from_u64(7);
            run_cli(&cli, &deps, &mut rng)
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
                    pin_id: format!("pin-{id}"),
                    pin_url: format!("https://www.pinterest.com/pin/pin-{id}/"),
                    category: "anime".into(),
                    source: "anime".into(),
                    set_at: "2026-12-23 09:00:00".into(),
                    ..Default::default()
                },
            )
            .unwrap();
        }

        fn add_queue(&self, ids: &[&str]) {
            let mut queue = Vec::new();
            for id in ids {
                let file = format!("{id}.jpg");
                std::fs::write(self.paths.queue_dir().join(&file), b"jpeg").unwrap();
                queue.push(QueueItem {
                    id: id.to_string(),
                    key: id.to_string(),
                    file,
                    category: "anime".into(),
                    luminance: Some(0.5),
                    ..Default::default()
                });
            }
            save_queue(&self.paths, &queue).unwrap();
        }
    }

    #[test]
    fn apply_respects_interval_and_always_exits_0() {
        let h = Harness::new();
        h.set_current("cur"); // set 09:00, now 10:00, interval 6h
        h.add_queue(&["next"]);
        let result = h.run(&["--apply"]);
        assert_eq!(result.exit_code, 0);
        assert!(h.setter.calls.borrow().is_empty(), "interval not due");
        assert_eq!(load_queue(&h.paths).len(), 1, "nothing consumed");

        // --force bypasses interval + pause.
        crate::apply::set_paused(&h.paths, true, now());
        let result = h.run(&["--apply", "--force"]);
        assert_eq!(result.exit_code, 0);
        assert_eq!(load_current(&h.paths).unwrap().id, "next");
        assert!(!is_paused(&h.paths), "force unpauses");
    }

    #[test]
    fn apply_empty_queue_and_setter_failure_still_exit_0() {
        let mut h = Harness::new();
        h.set_current("cur");
        assert_eq!(h.run(&["--apply", "--force"]).exit_code, 0);
        assert!(h.paths.queue_dir().join("cur.jpg").exists());

        h.add_queue(&["next"]);
        h.setter.ok = false;
        assert_eq!(h.run(&["--apply", "--force"]).exit_code, 0);
        assert_eq!(load_current(&h.paths).unwrap().id, "cur", "current kept");
    }

    #[test]
    fn refill_and_preapply_exit_0() {
        let h = Harness::new();
        let result = h.run(&["--refill", "--limit", "15"]);
        assert_eq!(result.exit_code, 0);
        assert!(result.lines[0].contains("0/15"));

        let result = h.run(&["--preapply", "--user-sid", "S-1", "--user-name", "PC\\u"]);
        assert_eq!(result.exit_code, 0, "boot mode never fails");
        let result = h.run(&["--preapply"]);
        assert_eq!(
            result.exit_code, 0,
            "boot mode exits 0 always, even misconfigured"
        );
    }

    #[test]
    fn dry_run_unconfigured_exits_1_configured_lists() {
        let mut h = Harness::new();
        let result = h.run(&["--dry-run"]);
        assert_eq!(result.exit_code, 1);
        assert!(result.lines[0].contains("feed_url is not set"));

        h.cfg.feed_url = "https://feed.example.invalid/manifest.json".into();
        let manifest = serde_json::json!({"items": [
            {"id": "a", "image_url": "https://img.example.invalid/a.jpg",
             "pin_url": "https://www.pinterest.com/pin/1/", "category": "anime",
             "width": 1920, "height": 1080},
            {"id": "b", "image_url": "https://img.example.invalid/b.jpg",
             "pin_url": "", "category": "", "width": 800, "height": 450}
        ]});
        h.http.routes.insert(
            h.cfg.feed_url.clone(),
            serde_json::to_vec(&manifest).unwrap(),
        );
        let result = h.run(&["--dry-run"]);
        assert_eq!(result.exit_code, 0);
        assert!(result.lines[0].contains("Feed: 2 wallpapers, 1 usable"));
        assert!(result.lines[1].contains("[anime] a"));
        // Dry run downloads/queues nothing.
        assert!(load_queue(&h.paths).is_empty());
    }

    #[test]
    fn like_keep_resume_exit_codes() {
        let h = Harness::new();
        assert_eq!(h.run(&["--like"]).exit_code, 1, "nothing set yet");
        assert_eq!(h.run(&["--keep"]).exit_code, 1);

        h.set_current("cur");
        let result = h.run(&["--like"]);
        assert_eq!(result.exit_code, 0);
        assert!(result.lines[0].contains("will be sent when"));
        assert_eq!(feedback_counts(&h.paths).liked, 1);

        let result = h.run(&["--keep"]);
        assert_eq!(result.exit_code, 0);
        assert!(result.lines[0].starts_with("Saved: "));
        assert!(is_paused(&h.paths));

        let result = h.run(&["--resume"]);
        assert_eq!(result.exit_code, 0);
        assert!(!is_paused(&h.paths));
    }

    #[test]
    fn not_for_me_always_exits_0() {
        let h = Harness::new();
        let result = h.run(&["--not-for-me"]);
        assert_eq!(result.exit_code, 0);
        assert!(result.lines[0].contains("nothing was blocked"));

        h.set_current("cur");
        h.add_queue(&["fresh"]);
        let result = h.run(&["--not-for-me"]);
        assert_eq!(result.exit_code, 0);
        assert!(result.lines[0].contains("new one has been set"));
        assert_eq!(load_current(&h.paths).unwrap().id, "fresh");
    }

    #[test]
    fn open_pin_uses_stored_url_and_rejects_bad_scheme() {
        let h = Harness::new();
        assert_eq!(h.run(&["--open-pin"]).exit_code, 1);
        h.set_current("cur");
        let result = h.run(&["--open-pin"]);
        assert_eq!(result.exit_code, 0);
        assert_eq!(
            h.opened.borrow().as_slice(),
            ["https://www.pinterest.com/pin/pin-cur/"]
        );

        // Tampered pin_url with a dangerous scheme is never opened.
        let mut current = load_current(&h.paths).unwrap();
        current.pin_url = "file:///etc/passwd".into();
        save_current(&h.paths, &current).unwrap();
        assert_eq!(h.run(&["--open-pin"]).exit_code, 1);
        assert_eq!(h.opened.borrow().len(), 1, "nothing else opened");
    }

    #[test]
    fn status_lines_match_python_shape() {
        let mut h = Harness::new();
        h.cfg.keywords = vec!["anime".into(), "cars".into()];
        h.set_current("cur");
        h.add_queue(&["n1", "n2"]);
        let result = h.run(&["--status"]);
        assert_eq!(result.exit_code, 0);
        let text = result.lines.join("\n");
        for expected in [
            "Feed URL set: NO",
            "Taste keywords (reference): anime, cars",
            "Paused (keeping current): no",
            "Current wallpaper: cur.jpg  (anime)",
            "Ready in queue: 2/15",
            "Saved in Favorites: 0",
            "Blocked with 'Not For Me': 0",
            "Minimum change interval: 6 hours",
            "Last wallpaper change: 2026-12-23 09:00",
            "Next change eligible: at the first startup after 2026-12-23 15:00",
            "Feedback endpoint set: NO",
            "Pending feedback to send: 0",
            "Feedback given: 0 liked, 0 disliked (0 sent)",
            "Original pin: https://www.pinterest.com/pin/pin-cur/",
        ] {
            assert!(text.contains(expected), "missing '{expected}' in:\n{text}");
        }
    }

    #[test]
    fn self_check_fresh_install_ok_corrupt_config_fails() {
        let h = Harness::new();
        let result = h.run(&["--self-check"]);
        assert_eq!(result.exit_code, 0, "{:?}", result.lines);
        assert!(result.lines.last().unwrap().contains("OK"));

        std::fs::write(h.paths.config(), "{broken").unwrap();
        let result = h.run(&["--self-check"]);
        assert_eq!(result.exit_code, 1);
        assert!(result.lines.iter().any(|l| l.contains("FAIL")));
    }

    #[test]
    fn log_file_written_by_modes() {
        let h = Harness::new();
        h.set_current("cur");
        h.run(&["--apply"]);
        let text = std::fs::read_to_string(h.paths.log()).unwrap();
        assert!(
            text.contains("INFO Startup apply: interval not due"),
            "{text}"
        );
    }
    #[test]
    fn register_modes_parse_and_fail_gracefully_without_wiring() {
        assert_eq!(parse(&["--register-tasks"]).mode, Mode::RegisterTasks);
        assert_eq!(parse(&["--unregister-tasks"]).mode, Mode::UnregisterTasks);
        // Mutually exclusive with other modes (argparse parity).
        assert!(matches!(
            parse_args(&args(&["--register-tasks", "--apply"])),
            ParseOutcome::Error(_)
        ));
        // No registration wiring (off Windows): clear failure, exit 1,
        // never a panic or silent success.
        let h = Harness::new();
        for flag in ["--register-tasks", "--unregister-tasks"] {
            let result = h.run(&[flag]);
            assert_eq!(result.exit_code, 1, "{flag}");
            assert!(result.lines[0].contains("only available on Windows"));
        }
    }
}
