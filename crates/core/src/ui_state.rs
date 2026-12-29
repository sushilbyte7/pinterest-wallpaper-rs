//! App-window state (plan 1.5, Python app_ui.build_state parity):
//! everything the window shows as plain JSON, same keys/shapes so
//! the reused ui/index.html renders unchanged. Preview is a 1280px
//! data URI, queue thumbnails 320px (first 8), stats, settings,
//! update banner data.

use crate::apply::{is_paused, last_changed_at, next_eligible_at};
use crate::config::Config;
use crate::data::{has_previous, load_current, load_queue, load_update_state};
use crate::feedback::feedback_counts;
use crate::image_ops::image_data_uri;
use crate::paths::AppPaths;
use crate::update_install::banner_state;
use chrono::{DateTime, FixedOffset};
use serde_json::{json, Value};
use std::path::Path;

pub const PREVIEW_MAX_WIDTH: u32 = 1280;
pub const THUMB_MAX_WIDTH: u32 = 320;
pub const MAX_THUMBS: usize = 8;

fn file_name_only(file: &str) -> String {
    Path::new(file)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn favorites_count(paths: &AppPaths) -> usize {
    std::fs::read_dir(paths.favorites_dir())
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
        .unwrap_or(0)
}

/// Build the full window state. `version` is the installed app
/// version (banner + version row).
pub fn build_state(
    paths: &AppPaths,
    cfg: &Config,
    version: &str,
    now: DateTime<FixedOffset>,
) -> Value {
    let current = load_current(paths);
    let preview = match &current {
        Some(current) if !current.file.is_empty() => image_data_uri(
            &paths.queue_dir().join(file_name_only(&current.file)),
            PREVIEW_MAX_WIDTH,
        ),
        _ => String::new(),
    };
    let queue = load_queue(paths);
    let thumbs: Vec<Value> = queue
        .iter()
        .take(MAX_THUMBS)
        .map(|item| {
            json!({
                "id": if !item.id.is_empty() { &item.id } else { &item.key },
                "category": if !item.category.is_empty() {
                    &item.category
                } else {
                    &item.source
                },
                "thumb": image_data_uri(
                    &paths.queue_dir().join(file_name_only(&item.file)),
                    THUMB_MAX_WIDTH,
                ),
            })
        })
        .collect();
    let last = last_changed_at(paths, now);
    let eligible = next_eligible_at(cfg, last, now);
    let counts = feedback_counts(paths);
    let (pending, update_error, rollback_available) = banner_state(paths, version);
    let update_state = load_update_state(paths);
    let notes = update_state
        .available
        .as_ref()
        .map(|a| a.notes.clone())
        .unwrap_or_default();
    let categories = |text: &str| -> Vec<Value> {
        crate::update_check::parse_release_notes(text)
            .into_iter()
            .map(|c| json!({"title": c.title, "count": c.items.len(), "items": c.items}))
            .collect()
    };
    let update = pending
        .map(|v| json!({"version": v, "notes": notes, "notes_categories": categories(&notes)}));
    // What's-new after updating: the stored notes belong to the
    // version now installed and the card was not dismissed yet.
    let whats_new = update_state.available.as_ref().and_then(|a| {
        let seen = update_state.whats_new_seen_version.as_deref() == Some(a.version.as_str());
        let cats = categories(&a.notes);
        if a.version == version && !seen && !cats.is_empty() {
            Some(json!({"version": a.version, "notes_categories": cats}))
        } else {
            None
        }
    });

    json!({
        "current": {
            "id": current.as_ref().map(|c| {
                if !c.id.is_empty() { c.id.clone() } else { c.key.clone() }
            }).unwrap_or_default(),
            "category": current.as_ref().map(|c| {
                if !c.category.is_empty() { c.category.clone() } else { c.source.clone() }
            }).unwrap_or_default(),
            "pin_url": current.as_ref().map(|c| c.pin_url.clone()).unwrap_or_default(),
            "preview": preview,
            "has_wallpaper": current.as_ref().map(|c| !c.file.is_empty()).unwrap_or(false),
        },
        "has_previous": has_previous(paths),
        "queue_count": queue.len(),
        "queue_size": cfg.queue_size,
        "queue": thumbs,
        "favorites_count": favorites_count(paths),
        "paused": is_paused(paths),
        "keywords": cfg.keywords,
        "min_change_interval_hours": cfg.min_change_interval_hours,
        "day_night_enabled": cfg.day_night_enabled,
        "day_start_hour": cfg.day_start_hour,
        "night_start_hour": cfg.night_start_hour,
        "pending_feedback": counts.pending,
        "liked": counts.liked,
        "disliked": counts.disliked,
        "last_changed": last.map(|t| t.format("%d %b, %H:%M").to_string()).unwrap_or_default(),
        "next_eligible": eligible.map(|t| t.format("%d %b, %H:%M").to_string()).unwrap_or_default(),
        "feed_configured": cfg.feed_is_configured(),
        "feedback_configured": cfg.feedback_is_configured(),
        "version": version,
        "update": update,
        "whats_new": whats_new,
        "update_error": update_error,
        "rollback_available": rollback_available,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::{save_current, save_queue, save_update_state};
    use crate::models::{AvailableUpdate, Current, QueueItem, UpdateState};
    use image::{DynamicImage, ImageBuffer, Rgb};
    use std::io::Cursor;

    fn now() -> DateTime<FixedOffset> {
        DateTime::parse_from_rfc3339("2026-12-23T10:00:00+05:30").unwrap()
    }

    fn write_jpeg(path: &Path, width: u32, height: u32) {
        let img: ImageBuffer<Rgb<u8>, Vec<u8>> =
            ImageBuffer::from_pixel(width, height, Rgb([40, 80, 120]));
        let mut out = Cursor::new(Vec::new());
        DynamicImage::ImageRgb8(img)
            .write_to(&mut out, image::ImageFormat::Jpeg)
            .unwrap();
        std::fs::write(path, out.into_inner()).unwrap();
    }

    /// Snapshot: exact key set + values for a populated state
    /// (preview/thumb payloads checked by prefix, not bytes).
    #[test]
    fn build_state_snapshot_shape() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = AppPaths::new(tmp.path());
        paths.ensure_dirs().unwrap();
        write_jpeg(&paths.queue_dir().join("cur.jpg"), 1920, 1080);
        save_current(
            &paths,
            &Current {
                file: "cur.jpg".into(),
                id: "wp-cur".into(),
                key: "wp-cur".into(),
                pin_url: "https://www.pinterest.com/pin/1/".into(),
                category: "anime".into(),
                set_at: "2026-12-23 09:00:00".into(),
                ..Default::default()
            },
        )
        .unwrap();
        let mut queue = Vec::new();
        for i in 0..10 {
            let file = format!("q{i}.jpg");
            write_jpeg(&paths.queue_dir().join(&file), 640, 360);
            queue.push(QueueItem {
                id: format!("wp-{i}"),
                key: format!("wp-{i}"),
                file,
                category: "cars".into(),
                ..Default::default()
            });
        }
        save_queue(&paths, &queue).unwrap();
        std::fs::write(paths.favorites_dir().join("fav1.jpg"), b"x").unwrap();
        std::fs::write(paths.favorites_dir().join("notes.txt"), b"x").unwrap();
        save_update_state(
            &paths,
            &UpdateState {
                available: Some(AvailableUpdate {
                    version: "0.2.0".into(),
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .unwrap();

        let cfg = Config {
            keywords: vec!["anime".into()],
            ..Config::default()
        };
        let state = build_state(&paths, &cfg, "0.1.0", now());

        let mut keys: Vec<&str> = state
            .as_object()
            .unwrap()
            .keys()
            .map(|k| k.as_str())
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "current",
                "day_night_enabled",
                "day_start_hour",
                "disliked",
                "favorites_count",
                "feed_configured",
                "feedback_configured",
                "has_previous",
                "keywords",
                "last_changed",
                "liked",
                "min_change_interval_hours",
                "next_eligible",
                "night_start_hour",
                "paused",
                "pending_feedback",
                "queue",
                "queue_count",
                "queue_size",
                "rollback_available",
                "update",
                "update_error",
                "version",
                "whats_new",
            ]
        );
        assert_eq!(state["current"]["id"], json!("wp-cur"));
        assert_eq!(state["current"]["category"], json!("anime"));
        assert_eq!(state["current"]["has_wallpaper"], json!(true));
        assert!(state["current"]["preview"]
            .as_str()
            .unwrap()
            .starts_with("data:image/jpeg;base64,"));
        assert_eq!(state["has_previous"], json!(false));
        assert_eq!(state["queue_count"], json!(10));
        assert_eq!(state["queue_size"], json!(15));
        assert_eq!(state["queue"].as_array().unwrap().len(), 8, "max 8 thumbs");
        assert_eq!(state["queue"][0]["id"], json!("wp-0"));
        assert_eq!(state["queue"][0]["category"], json!("cars"));
        assert!(state["queue"][0]["thumb"]
            .as_str()
            .unwrap()
            .starts_with("data:image/jpeg;base64,"));
        assert_eq!(state["favorites_count"], json!(1));
        assert_eq!(state["paused"], json!(false));
        assert_eq!(state["keywords"], json!(["anime"]));
        assert_eq!(state["min_change_interval_hours"], json!(6.0));
        assert_eq!(state["day_start_hour"], json!(7));
        assert_eq!(state["night_start_hour"], json!(19));
        assert_eq!(state["last_changed"], json!("23 Dec, 09:00"));
        assert_eq!(state["next_eligible"], json!("23 Dec, 15:00"));
        assert_eq!(state["feed_configured"], json!(false));
        assert_eq!(state["version"], json!("0.1.0"));
        assert_eq!(
            state["update"],
            json!({"version": "0.2.0", "notes": "", "notes_categories": []})
        );
        assert_eq!(state["whats_new"], Value::Null);
        assert_eq!(state["update_error"], Value::Null);
        assert_eq!(state["rollback_available"], json!(false));
    }

    #[test]
    fn build_state_empty_install() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = AppPaths::new(tmp.path());
        paths.ensure_dirs().unwrap();
        let state = build_state(&paths, &Config::default(), "0.1.0", now());
        assert_eq!(state["current"]["has_wallpaper"], json!(false));
        assert_eq!(state["current"]["preview"], json!(""));
        assert_eq!(state["queue_count"], json!(0));
        assert_eq!(state["queue"], json!([]));
        assert_eq!(state["favorites_count"], json!(0));
        assert_eq!(state["last_changed"], json!(""));
        assert_eq!(state["next_eligible"], json!(""));
        assert_eq!(state["update"], Value::Null);
    }

    #[test]
    fn build_state_paused_and_snoozed_update_hidden() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = AppPaths::new(tmp.path());
        paths.ensure_dirs().unwrap();
        crate::apply::set_paused(&paths, true, now());
        save_update_state(
            &paths,
            &UpdateState {
                snoozed_version: Some("0.2.0".into()),
                available: Some(AvailableUpdate {
                    version: "0.2.0".into(),
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .unwrap();
        let state = build_state(&paths, &Config::default(), "0.1.0", now());
        assert_eq!(state["paused"], json!(true));
        assert_eq!(state["update"], Value::Null, "snoozed update not bannered");
    }
}
