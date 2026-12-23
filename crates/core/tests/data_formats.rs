//! Integration: scrubbed fixtures shaped like the real Python files
//! load through the public API and round-trip. All values invented.

use std::path::PathBuf;
use wallpaper_core::config::{load_config, save_config};
use wallpaper_core::data::*;
use wallpaper_core::models::Verdict;
use wallpaper_core::AppPaths;

fn fixture_paths() -> (tempfile::TempDir, AppPaths) {
    let tmp = tempfile::tempdir().unwrap();
    let paths = AppPaths::new(tmp.path());
    paths.ensure_dirs().unwrap();
    let fixtures = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    std::fs::copy(fixtures.join("config.json"), paths.config()).unwrap();
    for name in [
        "queue.json",
        "current.json",
        "history.json",
        "state.json",
        "blocklist.json",
        "feedback-queue.json",
        "feedback-history.json",
        "update-state.json",
    ] {
        std::fs::copy(fixtures.join(name), paths.data_dir().join(name)).unwrap();
    }
    (tmp, paths)
}

#[test]
fn python_shaped_fixtures_load_and_round_trip() {
    let (_tmp, paths) = fixture_paths();

    let cfg = load_config(&paths.config());
    assert!(cfg.feed_is_configured());
    assert_eq!(cfg.keywords, vec!["anime", "cars"]);
    assert!(!cfg.extra.contains_key("boards"), "legacy key ignored");
    save_config(&paths.config(), &cfg).unwrap();
    assert_eq!(load_config(&paths.config()), cfg);

    let queue = load_queue(&paths);
    assert_eq!(queue.len(), 2);
    assert_eq!(queue[0].luminance, Some(0.2841));
    save_queue(&paths, &queue).unwrap();
    assert_eq!(load_queue(&paths), queue);

    let current = load_current(&paths).unwrap();
    assert_eq!(current.set_at, "2026-12-23 07:00:05");
    assert_eq!(load_history(&paths), vec!["wp-example-00", "wp-older-99"]);
    assert!(!load_state(&paths).paused);
    assert_eq!(load_blocklist(&paths).ids, vec!["wp-blocked-1"]);

    let feedback = load_feedback_queue(&paths);
    assert_eq!(feedback.len(), 2);
    assert_eq!(feedback[0].verdict, Some(Verdict::Like));
    assert_eq!(feedback[0].attempts, 1);
    assert!(feedback[1].local_only);
    save_feedback_queue(&paths, &feedback).unwrap();
    assert_eq!(load_feedback_queue(&paths), feedback);
    assert_eq!(load_feedback_history(&paths)[0].sent, Some(true));

    let update = load_update_state(&paths);
    assert_eq!(update.snoozed_version.as_deref(), Some("1.1.0"));
    assert_eq!(update.available.unwrap().version, "1.2.0");
}
