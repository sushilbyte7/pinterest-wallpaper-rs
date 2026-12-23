//! Step 9 silent-mode contract tests: the NSIS hooks and Tauri
//! bundle/updater config must never reintroduce the Python
//! updater's prompt/pause hang class (plan section 0/4), must keep
//! config/data/Favorites, and must stay -RS isolated.
//!
//! These read the real repo files (not copies), so editing the
//! hooks/config in a way that breaks the contract fails CI here,
//! long before a Windows installer is built.

use std::path::PathBuf;

fn repo_file(rel: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(rel);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("could not read {}: {e}", path.display()))
}

#[test]
fn hooks_have_no_prompt_or_pause_anywhere() {
    let hooks = repo_file("installer/hooks.nsh");
    let lower = hooks.to_lowercase();
    for forbidden in [
        "messagebox",
        "pause",
        "press any key",
        "readline",
        "getch",
        "nsdialogs",
        "installoptions",
    ] {
        assert!(
            !lower.contains(forbidden),
            "hooks.nsh must never prompt/wait: found '{forbidden}'"
        );
    }
}

#[test]
fn hooks_register_preload_launch_and_verify() {
    let hooks = repo_file("installer/hooks.nsh");
    for required in [
        "NSIS_HOOK_PREINSTALL",
        "NSIS_HOOK_POSTINSTALL",
        "NSIS_HOOK_PREUNINSTALL",
        "NSIS_HOOK_POSTUNINSTALL",
        "--register-tasks",
        "--unregister-tasks",
        "--refill --limit 15",
        "--self-check",
        "SUCCESS:",
        "FAILURE:",
        "install.log",
        // True-uninstall gate: PREUNINSTALL also runs on update.
        "$UpdateMode",
        "$EXEDIR = $INSTDIR",
        // No desktop shortcuts ever.
        "Delete \"$DESKTOP\\Pinterest Wallpaper RS.lnk\"",
        // UAC-decline degradation is explained, not silent.
        "declining is OK",
        "WARNING:",
    ] {
        assert!(hooks.contains(required), "hooks.nsh missing: {required}");
    }
}

#[test]
fn hooks_never_delete_preserved_data() {
    let hooks = repo_file("installer/hooks.nsh");
    for line in hooks.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with(';') {
            continue;
        }
        let lower = trimmed.to_lowercase();
        if lower.starts_with("delete") || lower.starts_with("rmdir") {
            for preserved in ["config.json", "data", "favorites"] {
                assert!(
                    !lower.contains(preserved),
                    "hook deletes preserved path: {line}"
                );
            }
        }
    }
    // Existing config is seeded only when absent.
    assert!(hooks.contains("config.example.json"));
    assert!(hooks.contains("never overwritten") || hooks.contains("preserved"));
}

#[test]
fn tauri_config_is_per_user_quiet_with_real_pubkey() {
    let text = repo_file("src-tauri/tauri.conf.json");
    let config: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(config["version"], "0.1.0");
    assert_eq!(config["productName"], "Pinterest Wallpaper RS");
    assert_eq!(config["identifier"], "app.pinterestwallpaper.rs");
    let bundle = &config["bundle"];
    assert_eq!(bundle["createUpdaterArtifacts"], true);
    assert_eq!(
        bundle["windows"]["webviewInstallMode"]["type"],
        "downloadBootstrapper"
    );
    let nsis = &bundle["windows"]["nsis"];
    assert_eq!(nsis["installMode"], "currentUser");
    assert_eq!(nsis["installerHooks"], "../installer/hooks.nsh");
    let updater = &config["plugins"]["updater"];
    assert_eq!(updater["windows"]["installMode"], "quiet");
    let pubkey = updater["pubkey"].as_str().unwrap();
    assert!(
        !pubkey.contains("REPLACE") && pubkey.len() > 100,
        "updater pubkey must be the real minisign pubkey, not a placeholder"
    );
    // No GitHub repo exists yet (gate): endpoint stays an honest
    // placeholder and the app reports updates as not configured.
    let endpoint = updater["endpoints"][0].as_str().unwrap();
    assert!(endpoint.contains("example.invalid"), "{endpoint}");
    assert!(endpoint.ends_with("/latest.json"));
}
