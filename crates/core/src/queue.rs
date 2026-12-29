//! Queue maintenance + refill (plan 1.1/1.2, Python trim_queue /
//! refill / refill_async parity).
//!
//! Refill tops the queue back to full `queue_size` (15) in one run:
//! `refill_max_per_run` is a FLOOR, not a cap (an explicit `limit`
//! overrides it, e.g. limit=1 for fetch-one-then-apply). Refill
//! never changes the wallpaper. Downloads are guarded (25 MB cap,
//! suspiciously-small rejection, browser UA, injectable pause
//! between downloads) and every image is verified/converted before
//! it enters the queue. Unconfigured feed = safe no-op.

use crate::config::Config;
use crate::data::{
    load_blocklist, load_current, load_feedback_history, load_history, load_previous, load_queue,
    save_feed_state, save_queue,
};
use crate::feed::{candidate_key, fetch_feed_full, rank_candidates};
use crate::http::{HttpClient, MAX_DOWNLOAD_BYTES, MIN_IMAGE_BYTES, USER_AGENT};
use crate::image_ops::{average_luminance, verify_and_convert_bytes};
use crate::lock;
use crate::models::QueueItem;
use crate::models::Verdict;
use crate::paths::AppPaths;
use chrono::{DateTime, FixedOffset};
use rand::Rng;
use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// Total bytes of queued image files that exist.
pub fn queue_bytes(paths: &AppPaths, queue: &[QueueItem]) -> u64 {
    queue
        .iter()
        .filter_map(|item| std::fs::metadata(paths.queue_dir().join(&item.file)).ok())
        .map(|m| m.len())
        .sum()
}

/// Enforce queue_size / max_queue_mb by dropping OLDEST queued files
/// first (never the currently displayed wallpaper - it is not in the
/// queue). Also drops manifest entries whose file vanished.
/// `max_queue_mb == 0` means no byte cap (Python parity).
/// Caller holds the file lock.
pub fn trim_queue(paths: &AppPaths, cfg: &Config) -> Vec<QueueItem> {
    let raw_len = crate::store::read_json_value(&paths.queue_manifest())
        .and_then(|v| v.as_array().map(|a| a.len()));
    let queue = load_queue(paths);
    let mut changed = raw_len != Some(queue.len());
    let mut queue: Vec<QueueItem> = queue
        .into_iter()
        .filter(|item| {
            let alive = paths.queue_dir().join(&item.file).exists();
            if !alive {
                changed = true;
            }
            alive
        })
        .collect();
    let max_bytes = (cfg.max_queue_mb * 1024.0 * 1024.0) as u64;
    while (queue.len() as u64) > cfg.queue_size
        || (!queue.is_empty() && max_bytes > 0 && queue_bytes(paths, &queue) > max_bytes)
    {
        let oldest = queue.remove(0);
        // Never delete the file the current/previous wallpaper is
        // using, even if a queued copy shares its name.
        let protected = [load_current(paths), load_previous(paths)]
            .into_iter()
            .flatten()
            .any(|c| c.file == oldest.file);
        if !protected {
            let _ = std::fs::remove_file(paths.queue_dir().join(&oldest.file));
        }
        changed = true;
    }
    if changed {
        let _ = save_queue(paths, &queue);
    }
    queue
}

/// Queue level below which a change triggers a background top-up
/// (10 for the default queue of 15).
pub fn refill_threshold(cfg: &Config) -> u64 {
    ((cfg.queue_size * 2) / 3).max(1)
}

/// True when a background refill should be started after a change:
/// feed configured and queue below threshold.
pub fn refill_needed(paths: &AppPaths, cfg: &Config) -> bool {
    cfg.feed_is_configured() && (load_queue(paths).len() as u64) < refill_threshold(cfg)
}

/// Injectable pause between downloads (tests record instead of sleep).
pub type Sleeper<'a> = &'a dyn Fn(Duration);

pub fn real_sleep(d: Duration) {
    std::thread::sleep(d);
}

/// Top the queue up from the feed. Returns how many were added.
/// `limit: None` fills to full; `Some(n)` adds at most n.
/// Never panics / never errors out: offline, unconfigured feed,
/// corrupt manifest and bad images all just add fewer (or zero).
pub fn refill(
    paths: &AppPaths,
    cfg: &Config,
    http: &dyn HttpClient,
    rng: &mut impl Rng,
    sleeper: Sleeper,
    limit: Option<u64>,
    now: DateTime<FixedOffset>,
) -> usize {
    let added = refill_inner(paths, cfg, http, rng, sleeper, limit, now, false);
    crate::feedback::send_telemetry(paths, cfg, http, "refill", now);
    added
}

/// Empty-queue fallback: re-download ONE previously used wallpaper
/// from the feed (history allowed; blocklisted/disliked/current/
/// queued still excluded, shuffled). Never a dead end while the
/// feed is reachable. Returns count added (0 or 1).
pub fn refill_reuse_one(
    paths: &AppPaths,
    cfg: &Config,
    http: &dyn HttpClient,
    rng: &mut impl Rng,
    sleeper: Sleeper,
    now: DateTime<FixedOffset>,
) -> usize {
    refill_inner(paths, cfg, http, rng, sleeper, Some(1), now, true)
}

#[allow(clippy::too_many_arguments)] // injected deps, like ActionContext
fn refill_inner(
    paths: &AppPaths,
    cfg: &Config,
    http: &dyn HttpClient,
    rng: &mut impl Rng,
    sleeper: Sleeper,
    limit: Option<u64>,
    now: DateTime<FixedOffset>,
    reuse: bool,
) -> usize {
    if paths.ensure_dirs().is_err() {
        return 0;
    }
    // Refill also flushes queued Like/Not-For-Me feedback (Python
    // parity); feedback failure must never break refill.
    let _ = crate::feedback::send_pending_feedback(paths, cfg, http, now.timestamp() as f64, false);
    let queue = {
        let Ok(_guard) = lock::acquire(&paths.lock(), lock::DEFAULT_TIMEOUT) else {
            return 0;
        };
        trim_queue(paths, cfg)
    };
    let needed = cfg.queue_size.saturating_sub(queue.len() as u64);
    if needed == 0 {
        return 0;
    }
    // Fill to full in one run; refill_max_per_run is only a floor.
    let cap = match limit {
        Some(n) => n,
        None => cfg.refill_max_per_run.max(needed),
    };
    let target = needed.min(cap);
    if target == 0 {
        return 0;
    }

    let blocked = load_blocklist(paths);
    let mut exclude: HashSet<String> = HashSet::new();
    if reuse {
        // Previously used is fine; disliked never comes back.
        for entry in load_feedback_history(paths) {
            if entry.verdict == Some(Verdict::Dislike) && !entry.id.is_empty() {
                exclude.insert(entry.id);
            }
        }
    } else {
        exclude.extend(load_history(paths));
    }
    for item in &queue {
        exclude.insert(item.key.clone());
        exclude.insert(item.id.clone());
        if !item.pin_id.is_empty() {
            exclude.insert(item.pin_id.clone());
        }
    }
    exclude.extend(blocked.ids);
    exclude.extend(blocked.keys);
    exclude.extend(blocked.pin_ids);
    if let Some(current) = load_current(paths) {
        for value in [current.key, current.id, current.pin_id] {
            if !value.is_empty() {
                exclude.insert(value);
            }
        }
    }

    let (feed_version, feed_total, pool) = fetch_feed_full(cfg, http);
    if !feed_version.is_empty() {
        let _ = save_feed_state(paths, &feed_version, feed_total);
    }
    if pool.is_empty() {
        return 0;
    }
    let ranked = rank_candidates(pool, cfg, &exclude, rng);
    if ranked.is_empty() {
        return 0;
    }

    let max_bytes = (cfg.max_queue_mb * 1024.0 * 1024.0) as u64;
    let headers = vec![("User-Agent".to_string(), USER_AGENT.to_string())];
    let mut added = 0usize;
    for (attempts, cand) in ranked.into_iter().enumerate() {
        if added as u64 >= target || attempts as u64 >= target * 4 {
            break;
        }
        let response = match http.get(
            &cand.url,
            &headers,
            MAX_DOWNLOAD_BYTES,
            Duration::from_secs(60),
        ) {
            Ok(r) if r.is_success() => r,
            _ => continue,
        };
        if response.body.len() > MAX_DOWNLOAD_BYTES || response.body.len() < MIN_IMAGE_BYTES {
            continue;
        }
        let Some((width, height, jpeg)) = verify_and_convert_bytes(&response.body, cfg) else {
            continue;
        };
        let final_name = format!("wp-{}.jpg", candidate_key(&cand.id));
        let final_file = paths.queue_dir().join(&final_name);
        if std::fs::write(&final_file, &jpeg).is_err() {
            continue;
        }
        // Append under the lock, re-checking duplicates and byte cap
        // against the freshest queue (a racing refill/apply may have
        // changed it while we downloaded).
        let mut stop = false;
        let mut appended = false;
        if let Ok(_guard) = lock::acquire(&paths.lock(), lock::DEFAULT_TIMEOUT) {
            let mut queue = load_queue(paths);
            if queue.iter().any(|i| i.key == cand.id || i.id == cand.id) {
                let _ = std::fs::remove_file(&final_file);
            } else if max_bytes > 0 && queue_bytes(paths, &queue) + jpeg.len() as u64 > max_bytes {
                let _ = std::fs::remove_file(&final_file);
                stop = true; // size cap reached; further adds only grow it
            } else {
                // Manifest luminance wins; compute only as fallback.
                let lum = cand.luminance.or_else(|| average_luminance(&final_file));
                queue.push(QueueItem {
                    id: cand.id.clone(),
                    key: cand.id.clone(),
                    pin_id: String::new(),
                    pin_url: cand.pin_url.clone(),
                    url: cand.url.clone(),
                    category: cand.category.clone(),
                    tags: cand.tags.iter().take(20).cloned().collect(),
                    source: cand.source.clone(),
                    width: Some(width as u64),
                    height: Some(height as u64),
                    luminance: lum.map(|l| (l * 10_000.0).round() / 10_000.0),
                    file: final_name.clone(),
                    added: now.format("%Y-%m-%d %H:%M:%S").to_string(),
                    extra: Default::default(),
                });
                if save_queue(paths, &queue).is_ok() {
                    appended = true;
                } else {
                    let _ = std::fs::remove_file(&final_file);
                }
            }
        } else {
            let _ = std::fs::remove_file(&final_file);
        }
        if stop {
            break;
        }
        if appended {
            added += 1;
            if cfg.download_pause_seconds > 0.0 && (added as u64) < target {
                sleeper(Duration::from_secs_f64(cfg.download_pause_seconds));
            }
        }
    }

    if let Ok(_guard) = lock::acquire(&paths.lock(), lock::DEFAULT_TIMEOUT) {
        trim_queue(paths, cfg);
    }
    added
}

/// Single-flight gate for background refill (Python _refill_lock):
/// however many rapid clicks ask, only one refill runs at a time.
/// The app layer spawns the thread; the permit releases on drop.
#[derive(Debug, Clone, Default)]
pub struct RefillGate {
    running: Arc<AtomicBool>,
}

/// RAII permit; dropping it frees the gate.
#[derive(Debug)]
pub struct RefillPermit {
    running: Arc<AtomicBool>,
}

impl Drop for RefillPermit {
    fn drop(&mut self) {
        self.running.store(false, Ordering::SeqCst);
    }
}

impl RefillGate {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    /// Non-blocking: Some(permit) if this caller won the flight.
    pub fn try_begin(&self) -> Option<RefillPermit> {
        self.running
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .ok()
            .map(|_| RefillPermit {
                running: Arc::clone(&self.running),
            })
    }

    /// Blocking with timeout (fetch-on-empty waits for a running
    /// background refill instead of racing it).
    pub fn begin_timeout(&self, timeout: Duration) -> Option<RefillPermit> {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            if let Some(permit) = self.try_begin() {
                return Some(permit);
            }
            if std::time::Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }
}

/// Fetch ONE fresh wallpaper synchronously (empty-queue Change Now /
/// Not For Me path). Waits for a running background refill; if that
/// refill already delivered, adds nothing. Returns count added.
pub fn refill_one_sync(
    paths: &AppPaths,
    cfg: &Config,
    http: &dyn HttpClient,
    rng: &mut impl Rng,
    sleeper: Sleeper,
    gate: &RefillGate,
    now: DateTime<FixedOffset>,
) -> usize {
    let Some(_permit) = gate.begin_timeout(Duration::from_secs(120)) else {
        return 0;
    };
    if !load_queue(paths).is_empty() {
        return 0; // background refill already delivered
    }
    refill(paths, cfg, http, rng, sleeper, Some(1), now)
}

/// Does a queued file exist on disk? (apply uses this to skip
/// vanished entries without consuming the change.)
pub fn queued_file_exists(paths: &AppPaths, file: &str) -> bool {
    !file.is_empty()
        && Path::new(file)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            == Some(file.to_string())
        && paths.queue_dir().join(file).exists()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::{save_blocklist, save_current, save_history};
    use crate::http::{HttpError, HttpResponse};
    use crate::models::{Blocklist, Current};
    use image::{DynamicImage, ImageBuffer, Rgb};
    use rand::rngs::StdRng;
    use rand::SeedableRng;
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::io::Cursor;

    fn now() -> DateTime<FixedOffset> {
        DateTime::parse_from_rfc3339("2026-12-23T10:00:00+05:30").unwrap()
    }

    fn jpeg_bytes(width: u32, height: u32, shade: u8) -> Vec<u8> {
        // Noise-ish gradient so JPEG clears the 10 KB minimum size.
        // Striped gradient: clears 10 KB after JPEG but encodes fast
        // (per-pixel noise at 1920x1080 made this test take >60 s).
        let img: ImageBuffer<Rgb<u8>, Vec<u8>> = ImageBuffer::from_fn(width, height, |x, y| {
            Rgb([((x / 8 + y / 8) % 256) as u8, shade, ((x / 16) % 256) as u8])
        });
        let mut out = Cursor::new(Vec::new());
        DynamicImage::ImageRgb8(img)
            .write_to(&mut out, image::ImageFormat::Jpeg)
            .unwrap();
        let bytes = out.into_inner();
        assert!(
            bytes.len() >= MIN_IMAGE_BYTES,
            "fixture too small: {}",
            bytes.len()
        );
        bytes
    }

    /// Fake HTTP enforcing the real contract: cap -> TooLarge,
    /// unknown URL -> transport error (offline), records UA + order.
    struct FakeHttp {
        routes: HashMap<String, Result<HttpResponse, String>>,
        calls: RefCell<Vec<String>>,
        user_agents: RefCell<Vec<String>>,
    }
    impl FakeHttp {
        fn new() -> Self {
            Self {
                routes: HashMap::new(),
                calls: RefCell::new(Vec::new()),
                user_agents: RefCell::new(Vec::new()),
            }
        }
        fn ok(&mut self, url: &str, body: Vec<u8>) {
            self.routes
                .insert(url.into(), Ok(HttpResponse { status: 200, body }));
        }
    }
    impl HttpClient for FakeHttp {
        fn get(
            &self,
            url: &str,
            headers: &[(String, String)],
            max_bytes: usize,
            _timeout: Duration,
        ) -> Result<HttpResponse, HttpError> {
            self.calls.borrow_mut().push(url.to_string());
            for (name, value) in headers {
                if name.eq_ignore_ascii_case("user-agent") {
                    self.user_agents.borrow_mut().push(value.clone());
                }
            }
            match self.routes.get(url) {
                Some(Ok(r)) if r.body.len() > max_bytes => {
                    Err(HttpError::TooLarge { max: max_bytes })
                }
                Some(Ok(r)) => Ok(r.clone()),
                Some(Err(e)) => Err(HttpError::Transport(e.clone())),
                None => Err(HttpError::Transport("offline / unknown url".into())),
            }
        }
        fn post_json(
            &self,
            _url: &str,
            _h: &[(String, String)],
            _b: &[u8],
            _t: Duration,
        ) -> Result<HttpResponse, HttpError> {
            Err(HttpError::Transport("not used".into()))
        }
    }

    const FEED: &str = "https://feed.example.invalid/manifest.json";

    fn cfg() -> Config {
        Config {
            feed_url: FEED.into(),
            download_pause_seconds: 1.0,
            ..Config::default()
        }
    }

    fn manifest(ids_dims: &[(&str, u64, u64)]) -> Vec<u8> {
        let items: Vec<String> = ids_dims
            .iter()
            .map(|(id, w, h)| {
                format!(
                    r#"{{"id":"{id}","image_url":"https://img.example.invalid/{id}.jpg","pin_url":"https://www.pinterest.com/pin/{id}/","category":"anime","width":{w},"height":{h}}}"#
                )
            })
            .collect();
        format!(r#"{{"items":[{}]}}"#, items.join(",")).into_bytes()
    }

    fn setup() -> (tempfile::TempDir, AppPaths) {
        let tmp = tempfile::tempdir().unwrap();
        let paths = AppPaths::new(tmp.path());
        paths.ensure_dirs().unwrap();
        (tmp, paths)
    }

    fn no_sleep() -> impl Fn(Duration) {
        |_| {}
    }

    #[test]
    fn refill_fills_to_15_despite_refill_max_floor_of_5() {
        let (_tmp, paths) = setup();
        let mut http = FakeHttp::new();
        let ids: Vec<String> = (0..20).map(|i| format!("wp{i}")).collect();
        let dims: Vec<(&str, u64, u64)> = ids.iter().map(|id| (id.as_str(), 1920, 1080)).collect();
        http.ok(FEED, manifest(&dims));
        for id in &ids {
            http.ok(
                &format!("https://img.example.invalid/{id}.jpg"),
                jpeg_bytes(1024, 576, 90),
            );
        }
        let pauses = RefCell::new(Vec::new());
        let sleeper = |d: Duration| pauses.borrow_mut().push(d);
        let mut rng = StdRng::seed_from_u64(7);
        let added = refill(&paths, &cfg(), &http, &mut rng, &sleeper, None, now());
        assert_eq!(added, 15, "top up to full 15 in one run");
        assert_eq!(load_queue(&paths).len(), 15);
        assert_eq!(
            pauses.borrow().len(),
            14,
            "pause between downloads, not after last"
        );
        assert!(pauses.borrow().iter().all(|d| *d == Duration::from_secs(1)));
        // Browser UA on manifest + every image request.
        assert_eq!(http.user_agents.borrow().len(), 16);
        assert!(http
            .user_agents
            .borrow()
            .iter()
            .all(|ua| ua.contains("Mozilla")));
        // Queue entries carry verified dims + computed luminance.
        let queue = load_queue(&paths);
        assert_eq!(queue[0].width, Some(1024), "real verified dims stored");
        assert!(queue[0].luminance.is_some());
        assert!(paths.queue_dir().join(&queue[0].file).exists());
    }

    #[test]
    fn refill_respects_explicit_limit_and_full_queue() {
        let (_tmp, paths) = setup();
        let mut http = FakeHttp::new();
        http.ok(FEED, manifest(&[("a", 1920, 1080), ("b", 1920, 1080)]));
        http.ok(
            "https://img.example.invalid/a.jpg",
            jpeg_bytes(1920, 1080, 1),
        );
        http.ok(
            "https://img.example.invalid/b.jpg",
            jpeg_bytes(1920, 1080, 2),
        );
        let mut rng = StdRng::seed_from_u64(1);
        assert_eq!(
            refill(&paths, &cfg(), &http, &mut rng, &no_sleep(), Some(1), now()),
            1,
            "fetch-on-empty adds exactly one"
        );
        // Full queue: no fetch at all.
        let small = Config {
            queue_size: 1,
            ..cfg()
        };
        let calls_before = http.calls.borrow().len();
        assert_eq!(
            refill(&paths, &small, &http, &mut rng, &no_sleep(), None, now()),
            0
        );
        assert_eq!(http.calls.borrow().len(), calls_before);
    }

    #[test]
    fn refill_unconfigured_feed_is_noop_local_queue_untouched() {
        let (_tmp, paths) = setup();
        let http = FakeHttp::new();
        let mut rng = StdRng::seed_from_u64(1);
        let added = refill(
            &paths,
            &Config::default(), // placeholder feed
            &http,
            &mut rng,
            &no_sleep(),
            None,
            now(),
        );
        assert_eq!(added, 0);
        assert!(
            http.calls.borrow().is_empty(),
            "no network when unconfigured"
        );
        assert!(load_queue(&paths).is_empty());
    }

    #[test]
    fn refill_excludes_history_blocklist_current_and_queued() {
        let (_tmp, paths) = setup();
        save_history(&paths, &["seen".to_string()]).unwrap();
        save_blocklist(
            &paths,
            &Blocklist {
                ids: vec!["blocked".into()],
                pin_ids: vec!["pinblocked".into()],
                keys: vec![],
            },
        )
        .unwrap();
        save_current(
            &paths,
            &Current {
                file: "cur.jpg".into(),
                id: "current".into(),
                key: "current".into(),
                ..Default::default()
            },
        )
        .unwrap();
        let mut http = FakeHttp::new();
        http.ok(
            FEED,
            manifest(&[
                ("seen", 1920, 1080),
                ("blocked", 1920, 1080),
                ("pinblocked", 1920, 1080), // pin_url .../pin/pinblocked/
                ("current", 1920, 1080),
                ("fresh", 1920, 1080),
            ]),
        );
        http.ok(
            "https://img.example.invalid/fresh.jpg",
            jpeg_bytes(1920, 1080, 3),
        );
        let mut rng = StdRng::seed_from_u64(1);
        assert_eq!(
            refill(&paths, &cfg(), &http, &mut rng, &no_sleep(), None, now()),
            1
        );
        assert_eq!(load_queue(&paths)[0].id, "fresh");
    }

    #[test]
    fn refill_skips_bad_downloads_and_keeps_trying() {
        let (_tmp, paths) = setup();
        let mut http = FakeHttp::new();
        http.ok(
            FEED,
            manifest(&[
                ("offline", 1920, 1080),
                ("tiny", 1920, 1080),
                ("portrait", 1920, 1080), // manifest lies; real image portrait
                ("corrupt", 1920, 1080),
                ("good", 1920, 1080),
            ]),
        );
        http.ok("https://img.example.invalid/tiny.jpg", vec![0xFF; 100]);
        // Portrait real pixels despite landscape manifest claim.
        let portrait = {
            let img: ImageBuffer<Rgb<u8>, Vec<u8>> =
                ImageBuffer::from_fn(600, 1200, |x, y| Rgb([(x % 251) as u8, 9, (y % 241) as u8]));
            let mut out = Cursor::new(Vec::new());
            DynamicImage::ImageRgb8(img)
                .write_to(&mut out, image::ImageFormat::Jpeg)
                .unwrap();
            out.into_inner()
        };
        assert!(portrait.len() >= MIN_IMAGE_BYTES);
        http.ok("https://img.example.invalid/portrait.jpg", portrait);
        http.ok(
            "https://img.example.invalid/corrupt.jpg",
            vec![b'x'; MIN_IMAGE_BYTES + 1],
        );
        http.ok(
            "https://img.example.invalid/good.jpg",
            jpeg_bytes(1920, 1080, 4),
        );
        let mut rng = StdRng::seed_from_u64(3);
        let added = refill(&paths, &cfg(), &http, &mut rng, &no_sleep(), Some(1), now());
        assert_eq!(added, 1);
        assert_eq!(load_queue(&paths)[0].id, "good");
    }

    #[test]
    fn refill_rejects_oversized_image_via_cap() {
        let (_tmp, paths) = setup();
        let mut http = FakeHttp::new();
        http.ok(FEED, manifest(&[("huge", 1920, 1080)]));
        http.ok(
            "https://img.example.invalid/huge.jpg",
            vec![0u8; MAX_DOWNLOAD_BYTES + 1],
        );
        let mut rng = StdRng::seed_from_u64(1);
        assert_eq!(
            refill(&paths, &cfg(), &http, &mut rng, &no_sleep(), None, now()),
            0,
            "25 MB download cap"
        );
        assert!(load_queue(&paths).is_empty());
    }

    #[test]
    fn trim_queue_drops_oldest_for_count_and_bytes_and_missing() {
        let (_tmp, paths) = setup();
        let mut queue = Vec::new();
        for i in 0..5 {
            let file = format!("f{i}.jpg");
            std::fs::write(paths.queue_dir().join(&file), vec![0u8; 1000]).unwrap();
            queue.push(QueueItem {
                id: format!("wp{i}"),
                key: format!("wp{i}"),
                file,
                ..Default::default()
            });
        }
        // One entry whose file vanished.
        queue.push(QueueItem {
            id: "ghost".into(),
            key: "ghost".into(),
            file: "ghost.jpg".into(),
            ..Default::default()
        });
        save_queue(&paths, &queue).unwrap();

        let cfg = Config {
            queue_size: 3,
            ..Config::default()
        };
        let trimmed = trim_queue(&paths, &cfg);
        let ids: Vec<_> = trimmed.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(ids, vec!["wp2", "wp3", "wp4"], "oldest trimmed first");
        assert!(!paths.queue_dir().join("f0.jpg").exists());
        assert!(paths.queue_dir().join("f4.jpg").exists());

        // Byte cap: 2500 bytes max, each file 1000 -> keep newest 2.
        let cfg = Config {
            queue_size: 15,
            max_queue_mb: 2500.0 / (1024.0 * 1024.0),
            ..Config::default()
        };
        let trimmed = trim_queue(&paths, &cfg);
        let ids: Vec<_> = trimmed.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(ids, vec!["wp3", "wp4"]);

        // max_queue_mb = 0 -> no byte cap.
        let cfg = Config {
            max_queue_mb: 0.0,
            ..Config::default()
        };
        assert_eq!(trim_queue(&paths, &cfg).len(), 2);
    }

    #[test]
    fn refill_stops_at_max_queue_mb() {
        let (_tmp, paths) = setup();
        let mut http = FakeHttp::new();
        http.ok(
            FEED,
            manifest(&[("a", 1920, 1080), ("b", 1920, 1080), ("c", 1920, 1080)]),
        );
        for id in ["a", "b", "c"] {
            http.ok(
                &format!("https://img.example.invalid/{id}.jpg"),
                jpeg_bytes(1920, 1080, 5),
            );
        }
        // Cap admits exactly one converted JPEG: probe its size.
        let probe = crate::image_ops::verify_and_convert_bytes(&jpeg_bytes(1920, 1080, 5), &cfg())
            .unwrap()
            .2
            .len();
        let cfg = Config {
            max_queue_mb: (probe + 1024) as f64 / (1024.0 * 1024.0),
            ..cfg()
        };
        let mut rng = StdRng::seed_from_u64(1);
        let added = refill(&paths, &cfg, &http, &mut rng, &no_sleep(), None, now());
        assert_eq!(added, 1, "byte cap stops refill");
        assert_eq!(load_queue(&paths).len(), 1);
    }

    #[test]
    fn single_flight_gate() {
        let gate = RefillGate::new();
        let first = gate.try_begin().expect("first wins");
        assert!(gate.is_running());
        assert!(gate.try_begin().is_none(), "second flight refused");
        assert!(
            gate.begin_timeout(Duration::from_millis(60)).is_none(),
            "timeout while running"
        );
        drop(first);
        assert!(!gate.is_running());
        assert!(gate.try_begin().is_some(), "gate frees on drop");
    }

    #[test]
    fn refill_one_sync_noop_when_queue_already_filled() {
        let (_tmp, paths) = setup();
        std::fs::write(paths.queue_dir().join("x.jpg"), b"x").unwrap();
        save_queue(
            &paths,
            &[QueueItem {
                id: "x".into(),
                key: "x".into(),
                file: "x.jpg".into(),
                ..Default::default()
            }],
        )
        .unwrap();
        let http = FakeHttp::new();
        let gate = RefillGate::new();
        let mut rng = StdRng::seed_from_u64(1);
        assert_eq!(
            refill_one_sync(&paths, &cfg(), &http, &mut rng, &no_sleep(), &gate, now()),
            0
        );
        assert!(http.calls.borrow().is_empty());
    }

    #[test]
    fn refill_reuse_one_allows_history_excludes_disliked() {
        let (_tmp, paths) = setup();
        save_history(&paths, &["old1".into(), "old2".into()]).unwrap();
        crate::data::save_feedback_history(
            &paths,
            &[crate::models::FeedbackEntry {
                id: "old2".into(),
                verdict: Some(Verdict::Dislike),
                ..Default::default()
            }],
        )
        .unwrap();
        let mut http = FakeHttp::new();
        http.ok(
            FEED,
            manifest(&[("old1", 1920, 1080), ("old2", 1920, 1080)]),
        );
        http.ok(
            "https://img.example.invalid/old1.jpg",
            jpeg_bytes(1920, 1080, 6),
        );
        http.ok(
            "https://img.example.invalid/old2.jpg",
            jpeg_bytes(1920, 1080, 7),
        );
        let mut rng = StdRng::seed_from_u64(1);
        // Normal refill: nothing new.
        assert_eq!(
            refill(&paths, &cfg(), &http, &mut rng, &no_sleep(), None, now()),
            0
        );
        // Reuse: old1 comes back, disliked old2 never.
        assert_eq!(
            refill_reuse_one(&paths, &cfg(), &http, &mut rng, &no_sleep(), now()),
            1
        );
        assert_eq!(load_queue(&paths)[0].id, "old1");
    }

    #[test]
    fn refill_threshold_and_needed() {
        assert_eq!(refill_threshold(&Config::default()), 10);
        let (_tmp, paths) = setup();
        assert!(refill_needed(&paths, &cfg()), "empty + configured");
        assert!(
            !refill_needed(&paths, &Config::default()),
            "unconfigured feed never triggers"
        );
    }
}
