//! Feed manifest parsing, validation and candidate ranking
//! (plan 1.2, Python parse_feed / fetch_feed / rank_candidates parity).
//!
//! Manifest shape: `{"items": [{"id", "image_url", "pin_url",
//! "category", "tags", "luminance", "width", "height"}, ...]}`
//! (a bare list of items is also accepted). Malformed entries are
//! skipped, duplicate IDs keep the first occurrence, relative
//! image_url values resolve against the manifest URL.

use crate::config::Config;
use crate::http::{url_allowed, HttpClient, MAX_MANIFEST_BYTES, USER_AGENT};
use crate::store::str_list;
use rand::Rng;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::time::Duration;

/// One wallpaper candidate from the feed. `key` == `id` (history /
/// blocklist identity is the feed ID, Python parity).
#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    pub id: String,
    pub key: String,
    pub url: String,
    pub pin_url: String,
    pub category: String,
    pub tags: Vec<String>,
    pub source: String,
    /// 0 = unknown (manifest omitted it); verified after download.
    pub width: u64,
    pub height: u64,
    pub luminance: Option<f64>,
}

/// Stable short hash for on-disk filenames, safe whatever characters
/// a feed ID contains (Python candidate_key: sha256 hex, first 16).
pub fn candidate_key(value: &str) -> String {
    let digest = Sha256::digest(value.as_bytes());
    digest.iter().take(8).map(|b| format!("{b:02x}")).collect()
}

/// Filesystem-safe slug (Python safe_slug).
pub fn safe_slug(value: &str, fallback: &str) -> String {
    let mut slug = String::new();
    let mut last_dash = false;
    for ch in value.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            slug.push(ch);
            last_dash = ch == '-';
        } else if !last_dash {
            slug.push('-');
            last_dash = true;
        }
    }
    let slug: String = slug.trim_matches(['-', '_']).chars().take(40).collect();
    let slug = slug.trim_matches(['-', '_']).to_string();
    if slug.is_empty() {
        fallback.to_string()
    } else {
        slug
    }
}

/// Manifest luminance is 0.0-1.0; tolerate a 0-255 value too.
fn parse_luminance(value: Option<&Value>) -> Option<f64> {
    let mut lum = match value {
        Some(Value::Number(n)) => n.as_f64()?,
        Some(Value::String(s)) => s.trim().parse().ok()?,
        _ => return None,
    };
    if lum > 1.0 && lum <= 255.0 {
        lum /= 255.0;
    }
    if (0.0..=1.0).contains(&lum) {
        Some((lum * 10_000.0).round() / 10_000.0)
    } else {
        None
    }
}

fn parse_dimension(value: Option<&Value>) -> u64 {
    match value {
        Some(Value::Number(n)) => n.as_f64().map(|v| v.max(0.0) as u64).unwrap_or(0),
        Some(Value::String(s)) => s
            .trim()
            .parse::<i64>()
            .map(|v| v.max(0) as u64)
            .unwrap_or(0),
        _ => 0,
    }
}

fn trimmed_str(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(s)) => s.trim().to_string(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

fn is_http_url(url: &str) -> bool {
    url::Url::parse(url)
        .map(|u| matches!(u.scheme(), "http" | "https") && u.host_str().is_some())
        .unwrap_or(false)
}

/// Extract candidates from a parsed manifest payload.
pub fn parse_feed(payload: &Value, base_url: &str) -> Vec<Candidate> {
    let items = match payload {
        Value::Object(map) => map.get("items"),
        Value::Array(_) => Some(payload),
        _ => None,
    };
    let Some(Value::Array(items)) = items else {
        return Vec::new();
    };
    let base = url::Url::parse(base_url).ok();
    let mut seen_ids: HashSet<String> = HashSet::new();
    let mut candidates = Vec::new();
    for entry in items {
        let Some(entry) = entry.as_object() else {
            continue;
        };
        let item_id = trimmed_str(entry.get("id"));
        if item_id.is_empty() || seen_ids.contains(&item_id) {
            continue;
        }
        let mut image_url = trimmed_str(entry.get("image_url"));
        if let (Some(base), false) = (&base, image_url.is_empty()) {
            if let Ok(joined) = base.join(&image_url) {
                image_url = joined.to_string();
            }
        }
        if !is_http_url(&image_url) {
            continue;
        }
        let mut pin_url = trimmed_str(entry.get("pin_url"));
        if !is_http_url(&pin_url) {
            pin_url = String::new();
        }
        let category = trimmed_str(entry.get("category"));
        seen_ids.insert(item_id.clone());
        candidates.push(Candidate {
            key: item_id.clone(),
            id: item_id,
            url: image_url,
            pin_url,
            source: if category.is_empty() {
                "feed".to_string()
            } else {
                category.clone()
            },
            category,
            tags: str_list(entry.get("tags")).into_iter().take(20).collect(),
            width: parse_dimension(entry.get("width")),
            height: parse_dimension(entry.get("height")),
            luminance: parse_luminance(entry.get("luminance")),
        });
    }
    candidates
}

/// Download + parse the feed manifest. Returns empty (never errors)
/// when unconfigured, non-HTTPS, offline, oversized or corrupt -
/// the local queue keeps working regardless (placeholder-safe).
pub fn fetch_feed(cfg: &Config, http: &dyn HttpClient) -> Vec<Candidate> {
    fetch_feed_full(cfg, http).2
}

/// Like fetch_feed, also returns manifest version + item count.
pub fn fetch_feed_full(cfg: &Config, http: &dyn HttpClient) -> (String, u64, Vec<Candidate>) {
    if !cfg.feed_is_configured() {
        return (String::new(), 0, Vec::new());
    }
    let url = cfg.feed_url.trim();
    if !url_allowed(url) {
        return (String::new(), 0, Vec::new());
    }
    let headers = vec![
        ("User-Agent".to_string(), USER_AGENT.to_string()),
        ("Accept".to_string(), "application/json".to_string()),
    ];
    let response = match http.get(url, &headers, MAX_MANIFEST_BYTES, Duration::from_secs(30)) {
        Ok(r) if r.is_success() => r,
        _ => return (String::new(), 0, Vec::new()),
    };
    if response.body.len() > MAX_MANIFEST_BYTES {
        return (String::new(), 0, Vec::new());
    }
    let text = String::from_utf8_lossy(&response.body);
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let Ok(payload) = serde_json::from_str::<Value>(text) else {
        return (String::new(), 0, Vec::new());
    };
    let version = payload
        .get("version")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let candidates = parse_feed(&payload, url);
    let total = candidates.len() as u64;
    (version, total, candidates)
}

/// Best-first size tiers; originals are often < 1920 wide, so prefer
/// the configured minimum (1920x1080) but fall back through
/// 1600x900 / 1280x720 to the fallback minimum (1024x576) instead
/// of failing. Duplicates removed, order preserved.
pub fn quality_tiers(cfg: &Config) -> Vec<(u64, u64)> {
    let tiers = [
        (cfg.min_width, cfg.min_height),
        (1600, 900),
        (1280, 720),
        (cfg.fallback_min_width, cfg.fallback_min_height),
    ];
    let mut out: Vec<(u64, u64)> = Vec::new();
    for tier in tiers {
        if !out.contains(&tier) {
            out.push(tier);
        }
    }
    out
}

/// Index of the best tier this candidate satisfies, else None.
/// Unknown dimensions (0) rank last instead of being rejected: the
/// feed is curated and the real size is verified after download.
/// Portrait/square is always rejected (landscape only).
pub fn tier_index(cand: &Candidate, tiers: &[(u64, u64)]) -> Option<usize> {
    if cand.width == 0 || cand.height == 0 {
        return Some(tiers.len());
    }
    if cand.width <= cand.height {
        return None;
    }
    tiers
        .iter()
        .position(|&(min_w, min_h)| cand.width >= min_w && cand.height >= min_h)
}

/// Pin id embedded in a pin_url (`.../pin/<id>/...`), if any. Lets a
/// pin_id blocklist entry exclude a feed candidate even when its
/// feed id differs (Python only checked id/key; this is a deliberate
/// strengthening, same intent).
pub fn pin_id_from_url(pin_url: &str) -> Option<String> {
    let parsed = url::Url::parse(pin_url).ok()?;
    let mut segments = parsed.path_segments()?;
    while let Some(seg) = segments.next() {
        if seg == "pin" {
            let id = segments.next()?.trim();
            if !id.is_empty() {
                return Some(id.to_string());
            }
        }
    }
    None
}

/// Unseen, landscape, big-enough candidates, best tier first,
/// shuffled within a tier so the queue stays varied. Exclusion is by
/// feed ID (history + blocklist + already queued/current) and by
/// pin id when the candidate carries one.
pub fn rank_candidates(
    candidates: Vec<Candidate>,
    cfg: &Config,
    exclude: &HashSet<String>,
    rng: &mut impl Rng,
) -> Vec<Candidate> {
    let tiers = quality_tiers(cfg);
    let mut ranked: Vec<(usize, f64, Candidate)> = Vec::new();
    for cand in candidates {
        if exclude.contains(&cand.key) || exclude.contains(&cand.id) {
            continue;
        }
        if let Some(pin_id) = pin_id_from_url(&cand.pin_url) {
            if exclude.contains(&pin_id) {
                continue;
            }
        }
        let Some(idx) = tier_index(&cand, &tiers) else {
            continue;
        };
        ranked.push((idx, rng.gen::<f64>(), cand));
    }
    ranked.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal))
    });
    ranked.into_iter().map(|(_, _, cand)| cand).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::{HttpError, HttpResponse};
    use rand::rngs::StdRng;
    use rand::SeedableRng;
    use serde_json::json;
    use std::cell::RefCell;

    fn cand(id: &str, width: u64, height: u64) -> Candidate {
        Candidate {
            id: id.into(),
            key: id.into(),
            url: format!("https://img.example.invalid/{id}.jpg"),
            pin_url: String::new(),
            category: "anime".into(),
            tags: vec![],
            source: "anime".into(),
            width,
            height,
            luminance: None,
        }
    }

    #[test]
    fn candidate_key_and_slug_match_python_shape() {
        // sha256("wp-1") first 16 hex chars.
        assert_eq!(candidate_key("wp-1").len(), 16);
        assert_eq!(candidate_key("wp-1"), candidate_key("wp-1"));
        assert_ne!(candidate_key("wp-1"), candidate_key("wp-2"));
        assert_eq!(safe_slug("hello world/x", "wallpaper"), "hello-world-x");
        assert_eq!(safe_slug("!!!", "wallpaper"), "wallpaper");
        assert_eq!(safe_slug("--a__b--", "wallpaper"), "a__b");
        assert!(safe_slug(&"x".repeat(100), "w").len() <= 40);
    }

    #[test]
    fn parse_feed_happy_and_malformed_entries() {
        let payload = json!({"items": [
            {"id": "a", "image_url": "https://img.example.invalid/a.jpg",
             "pin_url": "https://www.pinterest.com/pin/111/",
             "category": "anime", "tags": ["night", "city"],
             "width": 1920, "height": 1080, "luminance": 0.31},
            {"id": "a", "image_url": "https://img.example.invalid/dup.jpg"},
            {"id": "", "image_url": "https://img.example.invalid/x.jpg"},
            {"id": "no-url"},
            {"id": "bad-scheme", "image_url": "ftp://example.invalid/x.jpg"},
            "not-an-object",
            {"id": "rel", "image_url": "images/rel.jpg", "pin_url": "junk",
             "luminance": 200, "width": "2560", "height": 1440},
            {"id": "lum-out", "image_url": "https://img.example.invalid/l.jpg",
             "luminance": 999}
        ]});
        let out = parse_feed(&payload, "https://feed.example.invalid/dir/manifest.json");
        let ids: Vec<_> = out.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, vec!["a", "rel", "lum-out"]);
        assert_eq!(out[0].key, "a");
        assert_eq!(out[0].tags, vec!["night", "city"]);
        assert_eq!(out[0].luminance, Some(0.31));
        // Relative URL resolved against the manifest URL.
        assert_eq!(
            out[1].url,
            "https://feed.example.invalid/dir/images/rel.jpg"
        );
        assert_eq!(out[1].pin_url, "", "invalid pin_url blanked");
        assert_eq!(out[1].width, 2560, "string dimension tolerated");
        assert_eq!(out[1].luminance, Some(0.7843), "0-255 luminance scaled");
        assert_eq!(out[1].source, "feed", "no category -> source feed");
        assert_eq!(out[2].luminance, None, "out-of-range luminance dropped");
    }

    #[test]
    fn parse_feed_bare_list_and_garbage() {
        let bare = json!([{"id": "x", "image_url": "https://i.example.invalid/x.jpg"}]);
        assert_eq!(parse_feed(&bare, "").len(), 1);
        assert!(parse_feed(&json!({"nope": []}), "").is_empty());
        assert!(parse_feed(&json!("hello"), "").is_empty());
        assert!(parse_feed(&json!(null), "").is_empty());
        assert!(parse_feed(&json!({"items": "notalist"}), "").is_empty());
    }

    #[test]
    fn parse_feed_caps_tags_at_20() {
        let tags: Vec<String> = (0..30).map(|i| format!("t{i}")).collect();
        let payload = json!([{"id": "x", "image_url": "https://i.example.invalid/x.jpg",
                              "tags": tags}]);
        assert_eq!(parse_feed(&payload, "")[0].tags.len(), 20);
    }

    struct FakeHttp {
        response: RefCell<Option<Result<HttpResponse, String>>>,
        calls: RefCell<Vec<String>>,
    }
    impl HttpClient for FakeHttp {
        fn get(
            &self,
            url: &str,
            _headers: &[(String, String)],
            max_bytes: usize,
            _timeout: Duration,
        ) -> Result<HttpResponse, HttpError> {
            self.calls.borrow_mut().push(url.to_string());
            match self.response.borrow_mut().take() {
                // Enforce the real cap contract like ReqwestClient.
                Some(Ok(r)) if r.body.len() > max_bytes => {
                    Err(HttpError::TooLarge { max: max_bytes })
                }
                Some(Ok(r)) => Ok(r),
                Some(Err(e)) => Err(HttpError::Transport(e)),
                None => Err(HttpError::Transport("no fake response".into())),
            }
        }
        fn post_json(
            &self,
            _url: &str,
            _headers: &[(String, String)],
            _body: &[u8],
            _timeout: Duration,
        ) -> Result<HttpResponse, HttpError> {
            Err(HttpError::Transport("not used".into()))
        }
    }

    fn fake(result: Result<HttpResponse, String>) -> FakeHttp {
        FakeHttp {
            response: RefCell::new(Some(result)),
            calls: RefCell::new(Vec::new()),
        }
    }

    fn cfg_with_feed(url: &str) -> Config {
        Config {
            feed_url: url.into(),
            ..Config::default()
        }
    }

    #[test]
    fn fetch_feed_unconfigured_is_noop_without_network() {
        let http = fake(Err("must not be called".into()));
        assert!(fetch_feed(&Config::default(), &http).is_empty());
        assert!(http.calls.borrow().is_empty(), "placeholder = no network");
        let empty = cfg_with_feed("");
        assert!(fetch_feed(&empty, &http).is_empty());
        assert!(http.calls.borrow().is_empty());
    }

    #[test]
    fn fetch_feed_refuses_plain_http_non_localhost() {
        let http = fake(Err("must not be called".into()));
        let cfg = cfg_with_feed("http://example.invalid/manifest.json");
        assert!(fetch_feed(&cfg, &http).is_empty());
        assert!(http.calls.borrow().is_empty());
    }

    #[test]
    fn fetch_feed_offline_corrupt_and_oversized_all_empty() {
        let cfg = cfg_with_feed("https://feed.example.invalid/manifest.json");
        assert!(fetch_feed(&cfg, &fake(Err("offline".into()))).is_empty());
        let corrupt = fake(Ok(HttpResponse {
            status: 200,
            body: b"{broken json".to_vec(),
        }));
        assert!(fetch_feed(&cfg, &corrupt).is_empty());
        let not_found = fake(Ok(HttpResponse {
            status: 404,
            body: br#"{"items":[]}"#.to_vec(),
        }));
        assert!(fetch_feed(&cfg, &not_found).is_empty());
        let huge = fake(Ok(HttpResponse {
            status: 200,
            body: vec![b'x'; MAX_MANIFEST_BYTES + 1],
        }));
        assert!(fetch_feed(&cfg, &huge).is_empty(), "5 MB manifest cap");
    }

    #[test]
    fn fetch_feed_parses_manifest_with_bom() {
        let cfg = cfg_with_feed("https://feed.example.invalid/manifest.json");
        let body = "\u{feff}{\"items\":[{\"id\":\"a\",\"image_url\":\"https://i.example.invalid/a.jpg\"}]}";
        let http = fake(Ok(HttpResponse {
            status: 200,
            body: body.as_bytes().to_vec(),
        }));
        let out = fetch_feed(&cfg, &http);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].id, "a");
    }

    #[test]
    fn quality_tiers_default_and_dedup() {
        assert_eq!(
            quality_tiers(&Config::default()),
            vec![(1920, 1080), (1600, 900), (1280, 720), (1024, 576)]
        );
        let cfg = Config {
            min_width: 1280,
            min_height: 720,
            fallback_min_width: 1280,
            fallback_min_height: 720,
            ..Config::default()
        };
        assert_eq!(
            quality_tiers(&cfg),
            vec![(1280, 720), (1600, 900)],
            "duplicate tiers removed"
        );
    }

    #[test]
    fn tier_index_matrix() {
        let tiers = quality_tiers(&Config::default());
        assert_eq!(tier_index(&cand("a", 3840, 2160), &tiers), Some(0));
        assert_eq!(tier_index(&cand("a", 1920, 1080), &tiers), Some(0));
        assert_eq!(tier_index(&cand("a", 1919, 1080), &tiers), Some(1));
        assert_eq!(tier_index(&cand("a", 1600, 900), &tiers), Some(1));
        assert_eq!(tier_index(&cand("a", 1280, 720), &tiers), Some(2));
        assert_eq!(tier_index(&cand("a", 1024, 576), &tiers), Some(3));
        assert_eq!(
            tier_index(&cand("a", 1023, 576), &tiers),
            None,
            "below fallback"
        );
        assert_eq!(tier_index(&cand("a", 1080, 1920), &tiers), None, "portrait");
        assert_eq!(tier_index(&cand("a", 1000, 1000), &tiers), None, "square");
        assert_eq!(
            tier_index(&cand("a", 0, 0), &tiers),
            Some(4),
            "unknown dims rank last, not rejected"
        );
        assert_eq!(tier_index(&cand("a", 1920, 0), &tiers), Some(4));
    }

    #[test]
    fn rank_best_tier_first_shuffled_within_tier() {
        let cfg = Config::default();
        let mut pool = vec![
            cand("small", 1024, 576),
            cand("unknown", 0, 0),
            cand("portrait", 1080, 1920),
            cand("tiny", 800, 450),
        ];
        for i in 0..8 {
            pool.push(cand(&format!("big{i}"), 1920, 1080));
        }
        let mut rng = StdRng::seed_from_u64(42);
        let ranked = rank_candidates(pool, &cfg, &HashSet::new(), &mut rng);
        let ids: Vec<_> = ranked.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids.len(), 10, "portrait + tiny excluded");
        assert_eq!(ids[8], "small", "fallback tier after preferred");
        assert_eq!(ids[9], "unknown", "unknown dims last");
        let big: HashSet<_> = ids[..8].iter().collect();
        assert_eq!(big.len(), 8);
        // Shuffled within tier: not simply insertion order (seeded).
        assert_ne!(
            ids[..8],
            ["big0", "big1", "big2", "big3", "big4", "big5", "big6", "big7"]
        );
    }

    #[test]
    fn rank_excludes_history_blocklist_and_pin_ids() {
        let cfg = Config::default();
        let mut by_pin = cand("feed-id", 1920, 1080);
        by_pin.pin_url = "https://www.pinterest.com/pin/999/".into();
        let pool = vec![
            cand("seen", 1920, 1080),
            cand("blocked", 1920, 1080),
            by_pin,
            cand("fresh", 1920, 1080),
        ];
        let exclude: HashSet<String> = ["seen", "blocked", "999"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let mut rng = StdRng::seed_from_u64(1);
        let ranked = rank_candidates(pool, &cfg, &exclude, &mut rng);
        assert_eq!(
            ranked.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(),
            vec!["fresh"]
        );
    }

    #[test]
    fn pin_id_extraction() {
        assert_eq!(
            pin_id_from_url("https://www.pinterest.com/pin/12345/"),
            Some("12345".into())
        );
        assert_eq!(pin_id_from_url("https://example.invalid/other/1"), None);
        assert_eq!(pin_id_from_url(""), None);
        assert_eq!(pin_id_from_url("junk"), None);
    }
}
