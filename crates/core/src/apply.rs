//! Apply logic (plan 1.1, Python apply_next / change_due /
//! pick_queue_index parity). Wallpaper setting sits behind the
//! `WallpaperSetter` trait (mock in tests, SystemParametersInfoW on
//! Windows in Step 4).
//!
//! Rules: automatic change only at startup, minimum interval
//! (default 6 h) between automatic changes, paused wins over
//! everything unless forced, day/night brightness preference with
//! fallback (never blocks), the replaced wallpaper is kept as the
//! single Previous (older Previous deleted) only AFTER the new
//! wallpaper is set successfully, history prevents repeats.

use crate::config::Config;
use crate::data::{
    clear_previous, load_current, load_history, load_previous, load_queue, load_state,
    save_current, save_history, save_previous, save_queue, save_state,
};
use crate::image_ops::average_luminance;
use crate::lock;
use crate::models::{Current, QueueItem, State};
use crate::paths::AppPaths;
use crate::queue::trim_queue;
use chrono::{DateTime, FixedOffset, NaiveDateTime, TimeZone, Timelike};
use std::path::Path;

/// Sets the desktop wallpaper to `path`. True on success.
pub trait WallpaperSetter {
    fn set_wallpaper(&self, path: &Path) -> bool;
}

impl<F: Fn(&Path) -> bool> WallpaperSetter for F {
    fn set_wallpaper(&self, path: &Path) -> bool {
        self(path)
    }
}

pub fn is_paused(paths: &AppPaths) -> bool {
    load_state(paths).paused
}

/// Persist paused/resumed with a timestamp (survives restarts).
pub fn set_paused(paths: &AppPaths, paused: bool, now: DateTime<FixedOffset>) {
    if let Ok(_guard) = lock::acquire(&paths.lock(), lock::DEFAULT_TIMEOUT) {
        let mut state = load_state(paths);
        state.paused = paused;
        let stamp = now.format("%Y-%m-%d %H:%M:%S").to_string();
        if paused {
            state.paused_at = Some(stamp);
        } else {
            state.resumed_at = Some(stamp);
        }
        let _ = save_state(paths, &state);
    }
}

/// Parse an ISO timestamp (with offset) or the legacy naive
/// 'YYYY-MM-DD HH:MM:SS' set_at format. Corrupt -> None.
pub fn parse_timestamp(value: &str, now: DateTime<FixedOffset>) -> Option<DateTime<FixedOffset>> {
    let text = value.trim();
    if text.is_empty() {
        return None;
    }
    if let Ok(parsed) = DateTime::parse_from_rfc3339(&text.replace('Z', "+00:00")) {
        return Some(parsed);
    }
    // Python fromisoformat also accepts "YYYY-MM-DD HH:MM:SS+05:30".
    if let Ok(parsed) = DateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S%:z") {
        return Some(parsed);
    }
    let naive = NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S").ok()?;
    // Interpret naive as local time (offset of `now`).
    now.offset().from_local_datetime(&naive).single()
}

/// When the wallpaper last actually changed (state.json, falling
/// back to current.json set_at). None on first run / corrupt data,
/// which means a change is allowed.
pub fn last_changed_at(
    paths: &AppPaths,
    now: DateTime<FixedOffset>,
) -> Option<DateTime<FixedOffset>> {
    if let Some(raw) = load_state(paths).last_changed_at {
        if let Some(parsed) = parse_timestamp(&raw, now) {
            return Some(parsed);
        }
    }
    let current = load_current(paths)?;
    parse_timestamp(&current.set_at, now)
}

/// Earliest time a startup change is allowed again, or None if a
/// change is already due (interval disabled, first run, corrupt or
/// future/clock-skewed timestamp, or interval already passed).
/// Boundary: exactly at last+interval IS due.
pub fn next_eligible_at(
    cfg: &Config,
    last: Option<DateTime<FixedOffset>>,
    now: DateTime<FixedOffset>,
) -> Option<DateTime<FixedOffset>> {
    let interval_hours = cfg.min_change_interval_hours.max(0.0);
    if interval_hours <= 0.0 {
        return None;
    }
    let last = last?;
    if last > now {
        return None; // clock moved backwards; do not lock the user out
    }
    let eligible = last + chrono::Duration::milliseconds((interval_hours * 3_600_000.0) as i64);
    if eligible > now {
        Some(eligible)
    } else {
        None
    }
}

pub fn change_due(paths: &AppPaths, cfg: &Config, now: DateTime<FixedOffset>) -> bool {
    next_eligible_at(cfg, last_changed_at(paths, now), now).is_none()
}

/// Night (dark preferred) for `hour` given day/night start hours.
/// Handles inverted ranges (day start after night start).
pub fn prefers_dark(cfg: &Config, hour: u32) -> bool {
    let (day, night) = (cfg.day_start_hour as u32, cfg.night_start_hour as u32);
    if day <= night {
        !(day <= hour && hour < night)
    } else {
        night <= hour && hour < day
    }
}

/// Day: prefer light wallpapers. Night: prefer dark ones (manifest
/// luminance stored at queue time, computed from the image as
/// fallback and cached back into the item). Falls back to the front
/// of the queue if none match, so day/night never blocks a change.
pub fn pick_queue_index(
    paths: &AppPaths,
    queue: &mut [QueueItem],
    cfg: &Config,
    hour: u32,
) -> usize {
    if !cfg.day_night_enabled || queue.is_empty() {
        return 0;
    }
    let dark = prefers_dark(cfg, hour);
    let threshold = cfg.luminance_threshold;
    for (i, item) in queue.iter_mut().enumerate() {
        if item.luminance.is_none() {
            if let Some(lum) = average_luminance(&paths.queue_dir().join(&item.file)) {
                item.luminance = Some((lum * 10_000.0).round() / 10_000.0);
            }
        }
        let Some(lum) = item.luminance else {
            continue;
        };
        if dark && lum < threshold {
            return i;
        }
        if !dark && lum >= threshold {
            return i;
        }
    }
    0
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ApplyOptions {
    /// Manual action: bypass pause + interval, reset the timer.
    pub force: bool,
    /// Startup/logon path: respect the minimum interval.
    pub respect_interval: bool,
    /// Keep the replaced wallpaper as the one Previous can bring
    /// back. False only for Not For Me: a blocked wallpaper must
    /// never come back, not even via Previous.
    pub keep_previous: bool,
}

impl ApplyOptions {
    pub fn startup() -> Self {
        Self {
            force: false,
            respect_interval: true,
            keep_previous: true,
        }
    }
    pub fn manual() -> Self {
        Self {
            force: true,
            respect_interval: false,
            keep_previous: true,
        }
    }
    /// Not For Me replacement: the blocked wallpaper is deleted,
    /// never kept as Previous.
    pub fn manual_without_previous() -> Self {
        Self {
            keep_previous: false,
            ..Self::manual()
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApplyOutcome {
    /// New wallpaper set; replaced one kept as Previous, history recorded.
    Changed { file: String, id: String },
    /// Kept wallpaper: rotation paused.
    Paused,
    /// Quick restart: interval not yet due, nothing consumed.
    IntervalNotDue { eligible_at: String },
    /// Queue empty: current wallpaper left untouched.
    QueueEmpty,
    /// Setter failed: item put back, current kept.
    SetterFailed,
    /// Could not take the file lock.
    LockFailed,
}

impl ApplyOutcome {
    pub fn changed(&self) -> bool {
        matches!(self, ApplyOutcome::Changed { .. })
    }
}

pub(crate) fn record_last_changed(paths: &AppPaths, now: DateTime<FixedOffset>) {
    // Caller holds the lock.
    let mut state: State = load_state(paths);
    state.last_changed_at = Some(now.to_rfc3339_opts(chrono::SecondsFormat::Secs, false));
    let _ = save_state(paths, &state);
}

fn plain_file_name(file: &str) -> String {
    Path::new(file)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Rotate the replaced wallpaper into the single Previous slot
/// (caller holds the lock). The older Previous file is deleted;
/// the replaced file is kept. With `keep_previous` false (Not For
/// Me) the replaced file is deleted instead and a Previous entry
/// pointing at that same wallpaper is cleared, so a blocked
/// wallpaper can never come back via Previous.
fn rotate_previous(
    paths: &AppPaths,
    replaced: Option<Current>,
    new_file: &str,
    keep_previous: bool,
) {
    let Some(replaced) = replaced else { return };
    let replaced_name = plain_file_name(&replaced.file);
    if replaced_name.is_empty() || replaced_name == plain_file_name(new_file) {
        return;
    }
    let old_previous = load_previous(paths);
    if keep_previous && paths.queue_dir().join(&replaced_name).exists() {
        if let Some(old) = &old_previous {
            let old_name = plain_file_name(&old.file);
            if !old_name.is_empty() && old_name != replaced_name {
                let _ = std::fs::remove_file(paths.queue_dir().join(old_name));
            }
        }
        let _ = save_previous(paths, &replaced);
    } else {
        let _ = std::fs::remove_file(paths.queue_dir().join(&replaced_name));
        if let Some(old) = &old_previous {
            if plain_file_name(&old.file) == replaced_name
                || (!replaced.id.is_empty() && old.id == replaced.id)
            {
                clear_previous(paths);
            }
        }
    }
}

/// Bookkeeping after the setter succeeded (shared by apply_next and
/// apply_queue_item): current, timer, history, Previous rotation.
fn finish_change(
    paths: &AppPaths,
    cfg: &Config,
    item: &QueueItem,
    replaced: Option<Current>,
    keep_previous: bool,
    now: DateTime<FixedOffset>,
) {
    if let Ok(_guard) = lock::acquire(&paths.lock(), lock::DEFAULT_TIMEOUT) {
        let pin_url = if !item.pin_url.is_empty() {
            item.pin_url.clone()
        } else if !item.pin_id.is_empty() {
            format!("https://www.pinterest.com/pin/{}/", item.pin_id)
        } else {
            String::new()
        };
        let current = Current {
            file: item.file.clone(),
            id: if item.id.is_empty() {
                item.key.clone()
            } else {
                item.id.clone()
            },
            key: item.key.clone(),
            pin_id: item.pin_id.clone(),
            pin_url,
            category: item.category.clone(),
            tags: item.tags.iter().take(20).cloned().collect(),
            luminance: item.luminance,
            source: item.source.clone(),
            set_at: now.format("%Y-%m-%d %H:%M:%S").to_string(),
            extra: Default::default(),
        };
        let _ = save_current(paths, &current);
        record_last_changed(paths, now);
        let mut history = load_history(paths);
        if !history.contains(&item.key) {
            history.push(item.key.clone());
        }
        let limit = cfg.history_limit.max(1) as usize;
        if history.len() > limit {
            let excess = history.len() - limit;
            history.drain(..excess);
        }
        let _ = save_history(paths, &history);
        rotate_previous(paths, replaced, &item.file, keep_previous);
    }
}

/// Set one specific queued wallpaper right now (thumbnail click in
/// the app window). Removes exactly that item from the queue, the
/// replaced current becomes Previous, timer resets. Manual action:
/// pause/interval do not block it. Unknown id / vanished file /
/// setter failure leave current and queue untouched (the item is
/// put back where it was on setter failure).
pub fn apply_queue_item(
    paths: &AppPaths,
    cfg: &Config,
    setter: &dyn WallpaperSetter,
    item_id: &str,
    now: DateTime<FixedOffset>,
) -> ApplyOutcome {
    let (item, index, replaced) = {
        let Ok(_guard) = lock::acquire(&paths.lock(), lock::DEFAULT_TIMEOUT) else {
            return ApplyOutcome::LockFailed;
        };
        let mut queue = load_queue(paths);
        let Some(index) = queue
            .iter()
            .position(|i| i.id == item_id || i.key == item_id)
        else {
            return ApplyOutcome::QueueEmpty;
        };
        let item = queue.remove(index);
        if save_queue(paths, &queue).is_err() {
            return ApplyOutcome::LockFailed;
        }
        (item, index, load_current(paths))
    };
    let new_file = paths.queue_dir().join(&item.file);
    if !new_file.exists() || !setter.set_wallpaper(&new_file) {
        if let Ok(_guard) = lock::acquire(&paths.lock(), lock::DEFAULT_TIMEOUT) {
            let mut queue = load_queue(paths);
            if !queue.iter().any(|i| i.key == item.key) {
                queue.insert(index.min(queue.len()), item);
                let _ = save_queue(paths, &queue);
            }
        }
        return ApplyOutcome::SetterFailed;
    }
    finish_change(paths, cfg, &item, replaced, true, now);
    ApplyOutcome::Changed {
        file: item.file.clone(),
        id: item.id.clone(),
    }
}

/// Set the next queued wallpaper. See module docs for the rules.
/// `now` is injected for deterministic interval/day-night tests.
pub fn apply_next(
    paths: &AppPaths,
    cfg: &Config,
    setter: &dyn WallpaperSetter,
    options: ApplyOptions,
    now: DateTime<FixedOffset>,
) -> ApplyOutcome {
    if is_paused(paths) && !options.force {
        return ApplyOutcome::Paused;
    }
    if options.respect_interval && !options.force {
        if let Some(eligible) = next_eligible_at(cfg, last_changed_at(paths, now), now) {
            return ApplyOutcome::IntervalNotDue {
                eligible_at: eligible.to_rfc3339_opts(chrono::SecondsFormat::Secs, false),
            };
        }
    }

    // Loop (not recursion) over vanished queue files.
    loop {
        let (item, previous) = {
            let Ok(_guard) = lock::acquire(&paths.lock(), lock::DEFAULT_TIMEOUT) else {
                return ApplyOutcome::LockFailed;
            };
            // Re-check under the lock: a racing apply may have just
            // changed the wallpaper (resetting the interval) or the
            // user may have paused in between.
            if is_paused(paths) && !options.force {
                return ApplyOutcome::Paused;
            }
            if options.respect_interval && !options.force {
                if let Some(eligible) = next_eligible_at(cfg, last_changed_at(paths, now), now) {
                    return ApplyOutcome::IntervalNotDue {
                        eligible_at: eligible.to_rfc3339_opts(chrono::SecondsFormat::Secs, false),
                    };
                }
            }
            let mut queue = trim_queue(paths, cfg);
            if queue.is_empty() {
                return ApplyOutcome::QueueEmpty;
            }
            let idx = pick_queue_index(paths, &mut queue, cfg, now.hour());
            let item = queue.remove(idx);
            if save_queue(paths, &queue).is_err() {
                return ApplyOutcome::LockFailed;
            }
            (item, load_current(paths))
        };

        let new_file = paths.queue_dir().join(&item.file);
        if !new_file.exists() {
            // Vanished between trim and set: try the next one.
            if load_queue(paths).is_empty() {
                return ApplyOutcome::QueueEmpty;
            }
            continue;
        }

        if !setter.set_wallpaper(&new_file) {
            // Put it back at the front; current wallpaper stays.
            if let Ok(_guard) = lock::acquire(&paths.lock(), lock::DEFAULT_TIMEOUT) {
                let mut queue = load_queue(paths);
                queue.insert(0, item);
                let _ = save_queue(paths, &queue);
            }
            return ApplyOutcome::SetterFailed;
        }

        // Success: only now record current/history/timer and
        // rotate the replaced wallpaper into Previous.
        finish_change(paths, cfg, &item, previous, options.keep_previous, now);
        return ApplyOutcome::Changed {
            file: item.file.clone(),
            id: item.id.clone(),
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::{save_current, save_queue, save_state};
    use std::cell::RefCell;

    fn at(text: &str) -> DateTime<FixedOffset> {
        DateTime::parse_from_rfc3339(text).unwrap()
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
            // The file must exist at set time (real contract).
            assert!(path.exists(), "setter called with missing file");
            self.ok
        }
    }
    fn setter(ok: bool) -> FakeSetter {
        FakeSetter {
            ok,
            calls: RefCell::new(Vec::new()),
        }
    }

    fn setup(queue_specs: &[(&str, Option<f64>)]) -> (tempfile::TempDir, AppPaths) {
        let tmp = tempfile::tempdir().unwrap();
        let paths = AppPaths::new(tmp.path());
        paths.ensure_dirs().unwrap();
        let mut queue = Vec::new();
        for (id, lum) in queue_specs {
            let file = format!("{id}.jpg");
            std::fs::write(paths.queue_dir().join(&file), b"jpeg-bytes").unwrap();
            queue.push(QueueItem {
                id: id.to_string(),
                key: id.to_string(),
                file,
                category: "anime".into(),
                luminance: *lum,
                ..Default::default()
            });
        }
        save_queue(&paths, &queue).unwrap();
        (tmp, paths)
    }

    fn set_current(paths: &AppPaths, id: &str, set_at: &str) {
        let file = format!("{id}.jpg");
        std::fs::write(paths.queue_dir().join(&file), b"old").unwrap();
        save_current(
            paths,
            &Current {
                file,
                id: id.into(),
                key: id.into(),
                set_at: set_at.into(),
                ..Default::default()
            },
        )
        .unwrap();
    }

    #[test]
    fn interval_matrix() {
        let cfg = Config::default(); // 6 h
        let last = at("2026-12-23T04:00:00+05:30");
        // Quick restart 10 min later: not due.
        assert!(next_eligible_at(&cfg, Some(last), at("2026-12-23T04:10:00+05:30")).is_some());
        // 5h59m: still not due.
        assert!(next_eligible_at(&cfg, Some(last), at("2026-12-23T09:59:00+05:30")).is_some());
        // Exactly 6h boundary: due.
        assert!(next_eligible_at(&cfg, Some(last), at("2026-12-23T10:00:00+05:30")).is_none());
        // After: due.
        assert!(next_eligible_at(&cfg, Some(last), at("2026-12-24T04:00:00+05:30")).is_none());
        // First run (no last): due.
        assert!(next_eligible_at(&cfg, None, at("2026-12-23T04:00:00+05:30")).is_none());
        // Clock skew (last in future): due, never locked out.
        assert!(next_eligible_at(&cfg, Some(last), at("2026-12-23T03:00:00+05:30")).is_none());
        // Interval 0 = every startup.
        let cfg0 = Config {
            min_change_interval_hours: 0.0,
            ..Config::default()
        };
        assert!(next_eligible_at(&cfg0, Some(last), at("2026-12-23T04:01:00+05:30")).is_none());
    }

    #[test]
    fn startup_apply_quick_restart_consumes_nothing() {
        let (_tmp, paths) = setup(&[("next", Some(0.5))]);
        set_current(&paths, "cur", "2026-12-23 09:00:00");
        save_state(
            &paths,
            &State {
                last_changed_at: Some("2026-12-23T09:00:00+05:30".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let s = setter(true);
        let out = apply_next(
            &paths,
            &Config::default(),
            &s,
            ApplyOptions::startup(),
            at("2026-12-23T10:00:00+05:30"), // 1 h later
        );
        assert!(matches!(out, ApplyOutcome::IntervalNotDue { .. }));
        assert!(s.calls.borrow().is_empty(), "setter never called");
        assert_eq!(load_queue(&paths).len(), 1, "queue untouched");
        assert!(paths.queue_dir().join("cur.jpg").exists());
    }

    #[test]
    fn startup_apply_after_interval_changes_and_keeps_previous() {
        let (_tmp, paths) = setup(&[("next", Some(0.5)), ("later", Some(0.5))]);
        set_current(&paths, "cur", "2026-12-23 03:00:00");
        save_state(
            &paths,
            &State {
                last_changed_at: Some("2026-12-23T03:00:00+05:30".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let s = setter(true);
        let out = apply_next(
            &paths,
            &Config::default(),
            &s,
            ApplyOptions::startup(),
            at("2026-12-23T10:00:00+05:30"), // 7 h later
        );
        assert!(out.changed());
        assert_eq!(load_current(&paths).unwrap().id, "next");
        assert!(
            paths.queue_dir().join("cur.jpg").exists(),
            "replaced wallpaper kept as Previous"
        );
        assert_eq!(load_previous(&paths).unwrap().id, "cur");
        assert!(
            paths.queue_dir().join("next.jpg").exists(),
            "current file kept"
        );
        assert_eq!(load_queue(&paths).len(), 1);
        assert_eq!(crate::data::load_history(&paths), vec!["next"]);
        // Timer reset: an immediate second startup apply is not due.
        assert!(!change_due(
            &paths,
            &Config::default(),
            at("2026-12-23T10:05:00+05:30")
        ));
    }

    #[test]
    fn paused_blocks_startup_but_force_bypasses() {
        let (_tmp, paths) = setup(&[("next", Some(0.5))]);
        set_current(&paths, "cur", "2026-12-20 03:00:00");
        set_paused(&paths, true, at("2026-12-23T10:00:00+05:30"));
        assert!(is_paused(&paths));
        let s = setter(true);
        let out = apply_next(
            &paths,
            &Config::default(),
            &s,
            ApplyOptions::startup(),
            at("2026-12-23T10:00:00+05:30"),
        );
        assert_eq!(out, ApplyOutcome::Paused);
        assert_eq!(load_queue(&paths).len(), 1);
        // Force (manual) bypasses pause.
        let out = apply_next(
            &paths,
            &Config::default(),
            &s,
            ApplyOptions::manual(),
            at("2026-12-23T10:00:00+05:30"),
        );
        assert!(out.changed());
    }

    #[test]
    fn empty_queue_keeps_current() {
        let (_tmp, paths) = setup(&[]);
        set_current(&paths, "cur", "2026-12-20 03:00:00");
        let s = setter(true);
        let out = apply_next(
            &paths,
            &Config::default(),
            &s,
            ApplyOptions::manual(),
            at("2026-12-23T10:00:00+05:30"),
        );
        assert_eq!(out, ApplyOutcome::QueueEmpty);
        assert!(
            paths.queue_dir().join("cur.jpg").exists(),
            "current untouched"
        );
        assert!(s.calls.borrow().is_empty());
    }

    #[test]
    fn setter_failure_restores_item_and_keeps_previous() {
        let (_tmp, paths) = setup(&[("next", Some(0.5))]);
        set_current(&paths, "cur", "2026-12-20 03:00:00");
        let s = setter(false);
        let out = apply_next(
            &paths,
            &Config::default(),
            &s,
            ApplyOptions::manual(),
            at("2026-12-23T10:00:00+05:30"),
        );
        assert_eq!(out, ApplyOutcome::SetterFailed);
        let queue = load_queue(&paths);
        assert_eq!(queue.len(), 1, "item put back");
        assert_eq!(queue[0].id, "next");
        assert!(
            paths.queue_dir().join("cur.jpg").exists(),
            "previous NOT deleted"
        );
        assert_eq!(load_current(&paths).unwrap().id, "cur");
        assert!(crate::data::load_history(&paths).is_empty());
    }

    #[test]
    fn day_prefers_light_night_prefers_dark_with_fallback() {
        let cfg = Config::default(); // day 07, night 19, threshold 0.45
        assert!(!prefers_dark(&cfg, 7));
        assert!(!prefers_dark(&cfg, 18));
        assert!(prefers_dark(&cfg, 19));
        assert!(prefers_dark(&cfg, 23));
        assert!(prefers_dark(&cfg, 0));
        assert!(prefers_dark(&cfg, 6));

        // Day (10:00): light item picked even though dark is first.
        let (_tmp, paths) = setup(&[("dark", Some(0.1)), ("light", Some(0.9))]);
        let s = setter(true);
        apply_next(
            &paths,
            &cfg,
            &s,
            ApplyOptions::manual(),
            at("2026-12-23T10:00:00+05:30"),
        );
        assert_eq!(load_current(&paths).unwrap().id, "light");

        // Night (22:00): dark item picked.
        let (_tmp, paths) = setup(&[("light", Some(0.9)), ("dark", Some(0.1))]);
        let s = setter(true);
        apply_next(
            &paths,
            &cfg,
            &s,
            ApplyOptions::manual(),
            at("2026-12-23T22:00:00+05:30"),
        );
        assert_eq!(load_current(&paths).unwrap().id, "dark");

        // Fallback: night but only light queued -> change still happens.
        let (_tmp, paths) = setup(&[("light", Some(0.9))]);
        let s = setter(true);
        let out = apply_next(
            &paths,
            &cfg,
            &s,
            ApplyOptions::manual(),
            at("2026-12-23T22:00:00+05:30"),
        );
        assert!(out.changed(), "brightness never blocks a change");

        // Disabled day/night: front of queue.
        let cfg_off = Config {
            day_night_enabled: false,
            ..Config::default()
        };
        let (_tmp, paths) = setup(&[("dark", Some(0.1)), ("light", Some(0.9))]);
        let s = setter(true);
        apply_next(
            &paths,
            &cfg_off,
            &s,
            ApplyOptions::manual(),
            at("2026-12-23T10:00:00+05:30"),
        );
        assert_eq!(load_current(&paths).unwrap().id, "dark");
    }

    #[test]
    fn history_no_repeat_and_limit_trimmed() {
        let (_tmp, paths) = setup(&[("a", Some(0.5)), ("b", Some(0.5))]);
        let cfg = Config {
            history_limit: 2,
            ..Config::default()
        };
        crate::data::save_history(&paths, &["old1".into(), "old2".into()]).unwrap();
        let s = setter(true);
        apply_next(
            &paths,
            &cfg,
            &s,
            ApplyOptions::manual(),
            at("2026-12-23T10:00:00+05:30"),
        );
        apply_next(
            &paths,
            &cfg,
            &s,
            ApplyOptions::manual(),
            at("2026-12-23T11:00:00+05:30"),
        );
        assert_eq!(
            crate::data::load_history(&paths),
            vec!["a", "b"],
            "history capped at limit, oldest dropped"
        );
    }

    #[test]
    fn parse_timestamp_formats() {
        let now = at("2026-12-23T10:00:00+05:30");
        assert!(parse_timestamp("2026-12-23T04:00:00+05:30", now).is_some());
        assert!(parse_timestamp("2026-12-23T04:00:00Z", now).is_some());
        assert!(parse_timestamp("2026-12-23 04:00:00", now).is_some());
        assert!(parse_timestamp("garbage", now).is_none());
        assert!(parse_timestamp("", now).is_none());
    }
}
