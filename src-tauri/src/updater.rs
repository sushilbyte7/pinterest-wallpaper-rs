//! Official tauri-plugin-updater wiring (Step 9).
//!
//! Check/snooze state, snapshot, caching, logging, error banner
//! state and rollback all live in `wallpaper_core::update_install`
//! (unit-tested on Linux with a fake backend). This module is only
//! the plugin adapter: `check()` -> `download()` (minisign
//! signature verified by the plugin) -> `install()` (quiet NSIS
//! `/S /UPDATE /R`; on Windows this launches the installer and
//! exits this process, the NSIS POSTINSTALL hook re-registers
//! tasks + runs `--self-check`, and the relaunched tray verifies
//! the pending marker — see `verify_pending_on_startup`).
//!
//! Until a GitHub repo exists the endpoint in tauri.conf.json is an
//! honest `example.invalid` placeholder: update actions report
//! "not configured" instead of pretending to check. The minisign
//! pubkey in tauri.conf.json is real; the private key is never in
//! the repo (see docs/UPDATER-KEYS.md).
//!
//! Honest label: untested-needs-Windows (plugin/NSIS/UAC/relaunch).

use crate::runtime::{now, Runtime};
use std::sync::Arc;
use tauri::{AppHandle, Emitter};
use tauri_plugin_updater::{Update, UpdaterExt};
use wallpaper_core::child::RealRunner;
use wallpaper_core::update_check::endpoint_configured;
use wallpaper_core::update_install::{
    classify_plugin_error, rollback, run_update, verify_pending_update, BackendError,
    PendingVerdict, RegisterOutcome, UpdateBackend, UpdateHooks, UpdateOffer, ROLLBACK_TIMEOUT,
    UPDATE_NETWORK_TIMEOUT,
};

struct PluginBackend {
    app: AppHandle,
    log: Arc<wallpaper_core::log::Logger>,
    update: Option<Update>,
}

impl UpdateBackend for PluginBackend {
    fn check(&mut self) -> Result<Option<UpdateOffer>, BackendError> {
        let app = self.app.clone();
        let result = tauri::async_runtime::block_on(async move {
            let updater = app
                .updater_builder()
                .timeout(UPDATE_NETWORK_TIMEOUT)
                .build()
                .map_err(|e| e.to_string())?;
            updater.check().await.map_err(|e| e.to_string())
        });
        match result {
            Ok(Some(update)) => {
                let offer = UpdateOffer {
                    version: update.version.clone(),
                    notes: update.body.clone().unwrap_or_default(),
                };
                self.update = Some(update);
                Ok(Some(offer))
            }
            Ok(None) => Ok(None),
            Err(message) => Err(classify_plugin_error(&message)),
        }
    }

    fn download(&mut self, _offer: &UpdateOffer) -> Result<Vec<u8>, BackendError> {
        let _ = self.app.emit(
            "update-progress",
            serde_json::json!({"stage": "downloading", "percent": 0}),
        );
        let Some(update) = self.update.clone() else {
            return Err(BackendError::Download(
                "no checked update to download".into(),
            ));
        };
        let log = Arc::clone(&self.log);
        let app = self.app.clone();
        let mut downloaded: usize = 0;
        let mut last_logged: usize = 0;
        let result = tauri::async_runtime::block_on(async move {
            update
                .download(
                    |chunk, total| {
                        downloaded += chunk;
                        let percent = total
                            .filter(|t| *t > 0)
                            .map(|t| downloaded as f64 * 100.0 / t as f64);
                        let _ = app.emit(
                            "update-progress",
                            serde_json::json!({
                                "stage": "downloading",
                                "percent": percent,
                                "downloaded": downloaded,
                                "total": total,
                            }),
                        );
                        if downloaded - last_logged >= 1024 * 1024 {
                            last_logged = downloaded;
                            log.info(&format!(
                                "Update download: {downloaded} bytes{}",
                                total.map(|t| format!(" of {t}")).unwrap_or_default()
                            ));
                        }
                    },
                    || {},
                )
                .await
                .map_err(|e| e.to_string())
        });
        // Plugin download() verifies the minisign signature before
        // returning bytes; a mismatch is classified Signature and
        // aborts before install (core orchestration).
        result.map_err(|message| classify_plugin_error(&message))
    }

    fn install(&mut self, _offer: &UpdateOffer, bytes: &[u8]) -> Result<(), BackendError> {
        let _ = self.app.emit(
            "update-progress",
            serde_json::json!({"stage": "installing", "percent": 100}),
        );
        let Some(update) = self.update.clone() else {
            return Err(BackendError::Install("no checked update to install".into()));
        };
        // Windows: launches NSIS quiet (/S /UPDATE /R) and exits
        // this process on success; everything needed afterwards
        // was persisted by core before this call.
        update
            .install(bytes)
            .map_err(|e| classify_plugin_error(&e.to_string()))
    }

    fn relaunch(&mut self) -> Result<(), BackendError> {
        // Non-Windows path only (Windows relaunches via NSIS /R).
        self.app.restart();
    }
}

/// "Update Now" (tray menu / app banner). Runs on a worker thread
/// (callers spawn it); returns (ok, user message) for the tray
/// notification / UI toast. Failures also land in update-state for
/// the error banner + rollback offer.
pub fn update_now(app: &AppHandle, runtime: &Arc<Runtime>) -> (bool, String) {
    if !endpoint_configured() {
        return (
            true,
            format!(
                "Update checking is not configured in this build yet \
                 (installed v{}).",
                runtime.version
            ),
        );
    }
    let _ = app.emit(
        "update-progress",
        serde_json::json!({"stage": "checking"}),
    );
    let mut backend = PluginBackend {
        app: app.clone(),
        log: Arc::clone(&runtime.log),
        update: None,
    };
    // Hooks run only in in-process verification (non-Windows);
    // on Windows the NSIS hook + startup verification do this.
    let register = || RegisterOutcome {
        ok: true,
        prelogon_on: true,
        detail: "registered by installer hook".into(),
    };
    let runtime_for_check = Arc::clone(runtime);
    let self_check = move || {
        wallpaper_core::cli::self_check(
            &runtime_for_check.paths,
            &runtime_for_check.config(),
            runtime_for_check.version,
            &runtime_for_check.log,
        )
        .0
    };
    let hooks = UpdateHooks {
        register: &register,
        self_check: &self_check,
    };
    let outcome = run_update(
        &runtime.paths,
        &mut backend,
        runtime.version,
        now().timestamp() as f64,
        &hooks,
        false, // Windows: install() exits; verify on next startup
    );
    runtime.log.info(&format!(
        "Update action finished (exit {}): {}",
        outcome.exit_code(),
        outcome.message()
    ));
    (outcome.ok(), outcome.message().to_string())
}

/// "Roll Back" (tray menu / error banner): reinstall the cached
/// previous version quietly via core::child (stdin closed, hard
/// timeout). Config/data/Favorites are kept.
pub fn rollback_now(runtime: &Runtime) -> (bool, String) {
    let outcome = rollback(&runtime.paths, &RealRunner, ROLLBACK_TIMEOUT);
    runtime.log.info(&format!(
        "Rollback action finished (exit {}): {}",
        outcome.exit_code(),
        outcome.message()
    ));
    (outcome.ok(), outcome.message().to_string())
}

/// Tray startup: finish a pending update's verification
/// (--self-check + running version). Returns a message to notify
/// (success or failure + rollback offer), or None when no update
/// was pending.
pub fn verify_pending_on_startup(runtime: &Runtime) -> Option<String> {
    let (healthy, _lines) = wallpaper_core::cli::self_check(
        &runtime.paths,
        &runtime.config(),
        runtime.version,
        &runtime.log,
    );
    match verify_pending_update(
        &runtime.paths,
        runtime.version,
        healthy,
        now().timestamp() as f64,
    ) {
        PendingVerdict::NoPending => None,
        PendingVerdict::Verified { message, .. } => Some(message),
        PendingVerdict::Failed { message, .. } => Some(message),
    }
}
