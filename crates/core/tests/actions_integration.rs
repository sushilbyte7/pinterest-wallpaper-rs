//! End-to-end core flows (Step 3): fetch-on-empty Change Now /
//! Not For Me against a fake feed, and refill flushing feedback.
//! All network/setter behaviour is faked with the real caps
//! contract; no personal feed/config is involved.

use chrono::{DateTime, FixedOffset};
use rand::rngs::StdRng;
use rand::SeedableRng;
use std::cell::RefCell;
use std::collections::HashMap;
use std::io::Cursor;
use std::path::Path;
use std::time::Duration;
use wallpaper_core::actions::{change_now, not_for_me, ActionContext};
use wallpaper_core::apply::WallpaperSetter;
use wallpaper_core::config::Config;
use wallpaper_core::data::{load_current, save_current};
use wallpaper_core::feedback::{like_current, pending_feedback_count};
use wallpaper_core::http::{HttpClient, HttpError, HttpResponse};
use wallpaper_core::models::Current;
use wallpaper_core::paths::AppPaths;
use wallpaper_core::queue::{refill, RefillGate};

fn now() -> DateTime<FixedOffset> {
    DateTime::parse_from_rfc3339("2026-12-23T10:00:00+05:30").unwrap()
}

fn jpeg_1024() -> Vec<u8> {
    let img: image::ImageBuffer<image::Rgb<u8>, Vec<u8>> =
        image::ImageBuffer::from_fn(1024, 576, |x, y| {
            image::Rgb([((x / 8 + y / 8) % 256) as u8, 80, ((x / 16) % 256) as u8])
        });
    let mut out = Cursor::new(Vec::new());
    image::DynamicImage::ImageRgb8(img)
        .write_to(&mut out, image::ImageFormat::Jpeg)
        .unwrap();
    out.into_inner()
}

#[derive(Default)]
struct FakeHttp {
    routes: HashMap<String, Vec<u8>>,
    posts: RefCell<Vec<String>>,
}
impl HttpClient for FakeHttp {
    fn get(
        &self,
        url: &str,
        _h: &[(String, String)],
        max_bytes: usize,
        _t: Duration,
    ) -> Result<HttpResponse, HttpError> {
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
        body: &[u8],
        _t: Duration,
    ) -> Result<HttpResponse, HttpError> {
        self.posts
            .borrow_mut()
            .push(String::from_utf8_lossy(body).into_owned());
        Ok(HttpResponse {
            status: 200,
            body: Vec::new(),
        })
    }
}

struct FakeSetter;
impl WallpaperSetter for FakeSetter {
    fn set_wallpaper(&self, path: &Path) -> bool {
        path.exists()
    }
}

const FEED: &str = "https://feed.example.invalid/manifest.json";

fn setup() -> (tempfile::TempDir, AppPaths, Config, FakeHttp) {
    let tmp = tempfile::tempdir().unwrap();
    let paths = AppPaths::new(tmp.path());
    paths.ensure_dirs().unwrap();
    std::fs::write(paths.queue_dir().join("cur.jpg"), b"cur").unwrap();
    save_current(
        &paths,
        &Current {
            file: "cur.jpg".into(),
            id: "cur".into(),
            key: "cur".into(),
            category: "anime".into(),
            set_at: "2026-12-23 09:00:00".into(),
            ..Default::default()
        },
    )
    .unwrap();
    let cfg = Config {
        feed_url: FEED.into(),
        feedback_url: "https://feedback.example.invalid/insert".into(),
        download_pause_seconds: 0.0,
        ..Config::default()
    };
    let mut http = FakeHttp::default();
    http.routes.insert(
        FEED.into(),
        br#"{"items":[{"id":"fresh","image_url":"https://img.example.invalid/fresh.jpg","pin_url":"https://www.pinterest.com/pin/7/","category":"cars","width":1920,"height":1080}]}"#
            .to_vec(),
    );
    http.routes
        .insert("https://img.example.invalid/fresh.jpg".into(), jpeg_1024());
    (tmp, paths, cfg, http)
}

#[test]
fn change_now_empty_queue_fetches_one_and_applies() {
    let (_tmp, paths, cfg, http) = setup();
    let setter = FakeSetter;
    let gate = RefillGate::new();
    let ctx = ActionContext {
        paths: &paths,
        cfg: &cfg,
        http: &http,
        setter: &setter,
        gate: &gate,
        sleeper: &|_| {},
        now: now(),
    };
    let mut rng = StdRng::seed_from_u64(1);
    let out = change_now(&ctx, &mut rng);
    assert!(out.ok, "fetch-on-empty must not dead-end: {}", out.message);
    assert_eq!(load_current(&paths).unwrap().id, "fresh");
    assert!(
        paths.queue_dir().join("cur.jpg").exists(),
        "replaced wallpaper kept as Previous"
    );
    assert!(
        out.refill_needed,
        "queue low after change -> background refill"
    );
}

#[test]
fn not_for_me_empty_queue_fetches_replacement() {
    let (_tmp, paths, cfg, http) = setup();
    let setter = FakeSetter;
    let gate = RefillGate::new();
    let ctx = ActionContext {
        paths: &paths,
        cfg: &cfg,
        http: &http,
        setter: &setter,
        gate: &gate,
        sleeper: &|_| {},
        now: now(),
    };
    let mut rng = StdRng::seed_from_u64(1);
    let out = not_for_me(&ctx, &mut rng);
    assert!(out.ok, "{}", out.message);
    assert_eq!(load_current(&paths).unwrap().id, "fresh");
}

#[test]
fn refill_flushes_pending_feedback() {
    let (_tmp, paths, cfg, http) = setup();
    like_current(&paths, now()).unwrap();
    assert_eq!(pending_feedback_count(&paths), 1);
    let mut rng = StdRng::seed_from_u64(1);
    let added = refill(&paths, &cfg, &http, &mut rng, &|_| {}, Some(1), now());
    assert_eq!(added, 1);
    assert_eq!(
        pending_feedback_count(&paths),
        0,
        "feedback sent during refill"
    );
    assert_eq!(http.posts.borrow().len(), 2, "feedback + telemetry");
    assert!(http.posts.borrow()[0].contains("\"verdict\":\"like\""));
    assert!(http.posts.borrow()[1].contains("\"type\":\"telemetry\""));
}
