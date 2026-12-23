//! Update install orchestration (plan section 4, Step 9).
//!
//! The download/verify/install itself is the official
//! `tauri-plugin-updater` (minisign-signed NSIS artifact, quiet
//! `/S /UPDATE /R` install). This module owns everything around it
//! that must never hang, never lose data and never fail silently:
//!
//! - check + snooze (existing `update_check` state honoured: a
//!   snoozed version is never downloaded),
//! - pre-update snapshot of `config.json` + `data/state.json` +
//!   task-registration XML into `data/update-backup/`, with hashes,
//! - caching the verified installer for a future rollback, and
//!   finding the previous version's cached installer to offer
//!   rollback from,
//! - `data/update.log` stage logging + `data/update-state.json`
//!   error state for the tray notification / app banner,
//! - distinct exit codes per failure stage,
//! - post-update verification on next startup (`--self-check` /
//!   tray start): on Windows the plugin's `install()` launches the
//!   NSIS installer and **exits this process**, so everything needed
//!   after that point is persisted *before* `install()` is called
//!   (snapshot, pending marker, cached installer, log). The NSIS
//!   POSTINSTALL hook re-registers tasks and runs `--self-check`;
//!   the relaunched tray then verifies the pending marker.
//!
//! Child processes (rollback installer) go through `core::child`:
//! stdin closed, hard timeout with kill, exit code checked — the
//! Python updater `pause` hang class (plan section 0) is designed
//! out and regression-tested.
//!
//! Honest label: orchestration + simulations are unit-tested on
//! Linux with a fake backend; the real plugin/NSIS/UAC behaviour is
//! **untested-needs-Windows** (CI runner + user's PC, Step 9 verify).

use crate::child::{run_logged, ChildSpec, CommandRunner};
use crate::data::{load_update_state, save_update_state};
use crate::installer::{preserved_diff, preserved_hashes, sha256_hex, QUIET_UPDATE_ARGS};
use crate::log::Logger;
use crate::paths::AppPaths;
use crate::store::{read_json_value, write_json_atomic};
use crate::update_check::{is_newer, pending_version};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

/// Rollback installer hard timeout (NSIS quiet install is seconds;
/// 10 minutes is generous and still bounded — never a hang).
pub const ROLLBACK_TIMEOUT: Duration = Duration::from_secs(600);
/// Plugin check/download timeout wired in the app layer.
pub const UPDATE_NETWORK_TIMEOUT: Duration = Duration::from_secs(120);

/// Update stages, each with a distinct non-zero exit code
/// (plan section 4 rule 4). 0 = success / no update / snoozed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateStage {
    Check,
    Download,
    Signature,
    Snapshot,
    Install,
    Register,
    Restart,
    SelfCheck,
    Rollback,
}

impl UpdateStage {
    pub fn as_str(&self) -> &'static str {
        match self {
            UpdateStage::Check => "check",
            UpdateStage::Download => "download",
            UpdateStage::Signature => "signature",
            UpdateStage::Snapshot => "snapshot",
            UpdateStage::Install => "install",
            UpdateStage::Register => "register",
            UpdateStage::Restart => "restart",
            UpdateStage::SelfCheck => "self-check",
            UpdateStage::Rollback => "rollback",
        }
    }
    pub fn exit_code(&self) -> i32 {
        match self {
            UpdateStage::Check => 10,
            UpdateStage::Download => 11,
            UpdateStage::Signature => 12,
            UpdateStage::Snapshot => 13,
            UpdateStage::Install => 14,
            UpdateStage::Register => 15,
            UpdateStage::Restart => 16,
            UpdateStage::SelfCheck => 17,
            UpdateStage::Rollback => 18,
        }
    }
}

/// A newer release offered by the backend (plugin `Update`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateOffer {
    pub version: String,
    pub notes: String,
}

/// Backend failure, already classified by stage. The app layer maps
/// plugin errors via [`classify_plugin_error`]; tests fake these.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackendError {
    Check(String),
    Download(String),
    Signature(String),
    Install(String),
    /// A stage exceeded its hard timeout (child killed / request
    /// aborted). Surfaced, never waited out.
    Timeout {
        stage: UpdateStage,
    },
}

impl BackendError {
    pub fn stage(&self) -> UpdateStage {
        match self {
            BackendError::Check(_) => UpdateStage::Check,
            BackendError::Download(_) => UpdateStage::Download,
            BackendError::Signature(_) => UpdateStage::Signature,
            BackendError::Install(_) => UpdateStage::Install,
            BackendError::Timeout { stage } => *stage,
        }
    }
    pub fn detail(&self) -> String {
        match self {
            BackendError::Check(m)
            | BackendError::Download(m)
            | BackendError::Signature(m)
            | BackendError::Install(m) => m.clone(),
            BackendError::Timeout { stage } => {
                format!("{} timed out and was stopped", stage.as_str())
            }
        }
    }
}

/// Classify a tauri-plugin-updater error message into a stage.
/// Signature failures must abort before install (the plugin already
/// guarantees that; classification drives the user message + code).
pub fn classify_plugin_error(message: &str) -> BackendError {
    let lower = message.to_lowercase();
    if lower.contains("signature")
        || lower.contains("minisign")
        || lower.contains("public key")
        || lower.contains("signed for version")
    {
        BackendError::Signature(message.to_string())
    } else if lower.contains("download")
        || lower.contains("network")
        || lower.contains("status:")
        || lower.contains("reqwest")
        || lower.contains("connection")
        || lower.contains("timed out")
        || lower.contains("timeout")
    {
        if lower.contains("timed out") || lower.contains("timeout") {
            BackendError::Timeout {
                stage: UpdateStage::Download,
            }
        } else {
            BackendError::Download(message.to_string())
        }
    } else if lower.contains("release")
        || lower.contains("endpoint")
        || lower.contains("platform")
        || lower.contains("json")
    {
        BackendError::Check(message.to_string())
    } else {
        BackendError::Install(message.to_string())
    }
}

/// The plugin boundary. `download` returns signature-verified bytes
/// (plugin verifies inside `download()` and again in `install()`);
/// `install` on Windows launches NSIS quiet and exits the process —
/// it may never return, which is why callers persist first.
pub trait UpdateBackend {
    fn check(&mut self) -> Result<Option<UpdateOffer>, BackendError>;
    fn download(&mut self, offer: &UpdateOffer) -> Result<Vec<u8>, BackendError>;
    fn install(&mut self, offer: &UpdateOffer, bytes: &[u8]) -> Result<(), BackendError>;
    /// Relaunch after install (non-Windows / simulation; on Windows
    /// the NSIS `/R` flag relaunches the tray).
    fn relaunch(&mut self) -> Result<(), BackendError> {
        Ok(())
    }
}

/// Result of re-registering tasks after install. UAC declined is
/// degradation (`ok: true, prelogon_on: false`), not update failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisterOutcome {
    pub ok: bool,
    pub prelogon_on: bool,
    pub detail: String,
}

/// Hooks the orchestration runs after install in simulation /
/// non-Windows. On Windows the NSIS hook + startup verification do
/// the equivalent (see module docs).
pub struct UpdateHooks<'a> {
    pub register: &'a dyn Fn() -> RegisterOutcome,
    pub self_check: &'a dyn Fn() -> bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateOutcome {
    NoUpdate {
        message: String,
    },
    Snoozed {
        version: String,
        message: String,
    },
    /// Installed + verified in-process (simulation / non-Windows).
    Installed {
        version: String,
        message: String,
    },
    /// Install launched; verification happens on next startup via
    /// the pending marker (the real Windows path, where `install()`
    /// exits the process — this variant is for backends that return
    /// after launching, and for tests of the pending flow).
    InstallLaunched {
        version: String,
        message: String,
    },
    Failed {
        stage: UpdateStage,
        message: String,
        rollback_available: bool,
    },
}

impl UpdateOutcome {
    pub fn exit_code(&self) -> i32 {
        match self {
            UpdateOutcome::Failed { stage, .. } => stage.exit_code(),
            _ => 0,
        }
    }
    pub fn message(&self) -> &str {
        match self {
            UpdateOutcome::NoUpdate { message }
            | UpdateOutcome::Snoozed { message, .. }
            | UpdateOutcome::Installed { message, .. }
            | UpdateOutcome::InstallLaunched { message, .. }
            | UpdateOutcome::Failed { message, .. } => message,
        }
    }
    pub fn ok(&self) -> bool {
        !matches!(self, UpdateOutcome::Failed { .. })
    }
}

fn update_logger(paths: &AppPaths) -> Logger {
    Logger::new(paths.update_log(), false, false)
}

fn user_failure_message(stage: UpdateStage, detail: &str, rollback_available: bool) -> String {
    let untouched = match stage {
        UpdateStage::Check | UpdateStage::Download | UpdateStage::Signature => {
            "Your current version is untouched."
        }
        UpdateStage::Snapshot => "Nothing was changed.",
        _ => "Your config, queue and Favorites are kept.",
    };
    let rollback = if rollback_available {
        " You can roll back to the previous version from the app banner."
    } else {
        ""
    };
    format!(
        "Update failed ({}): {detail} {untouched}{rollback} Log: data\\update.log",
        stage.as_str()
    )
}

fn record_error(
    paths: &AppPaths,
    stage: UpdateStage,
    message: &str,
    rollback_installer: Option<String>,
) {
    let mut state = load_update_state(paths);
    state.update_error = Some(message.to_string());
    state.update_error_stage = Some(stage.as_str().to_string());
    state.rollback_installer = rollback_installer;
    let _ = save_update_state(paths, &state);
}

fn clear_error(paths: &AppPaths) {
    let mut state = load_update_state(paths);
    state.update_error = None;
    state.update_error_stage = None;
    state.rollback_installer = None;
    let _ = save_update_state(paths, &state);
}

/// Dismiss the update-error banner (Later button). The error stays
/// in `data/update.log`; only the banner state is cleared.
pub fn dismiss_update_error(paths: &AppPaths) {
    clear_error(paths);
}

/// Cached installer file name for a version (plain name only).
pub fn cached_installer_name(version: &str) -> String {
    let safe: String = version
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!("installer-{safe}.exe")
}

fn cached_installer(paths: &AppPaths, version: &str) -> Option<PathBuf> {
    let path = paths
        .update_backup_dir()
        .join(cached_installer_name(version));
    path.is_file().then_some(path)
}

/// Pre-update snapshot manifest (`data/update-backup/snapshot-*/`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SnapshotManifest {
    pub from_version: String,
    pub to_version: String,
    pub created_at_epoch: f64,
    /// Preserved-file hashes at snapshot time (config/data/Favorites).
    pub preserved: BTreeMap<String, String>,
    /// Snapshot copies actually taken (relative names).
    pub copied: Vec<String>,
    /// Previous version's cached installer file name, if rollback
    /// can be offered.
    pub rollback_installer: Option<String>,
}

/// Snapshot config + state + task XML before updating, and record
/// preserved hashes + rollback availability. Never touches the
/// originals. Returns the manifest.
pub fn snapshot_before_update(
    paths: &AppPaths,
    from_version: &str,
    to_version: &str,
    now_epoch: f64,
) -> Result<SnapshotManifest, String> {
    let dir = paths.update_backup_dir().join(format!(
        "snapshot-{}-to-{}",
        cached_installer_name(from_version)
            .trim_start_matches("installer-")
            .trim_end_matches(".exe"),
        cached_installer_name(to_version)
            .trim_start_matches("installer-")
            .trim_end_matches(".exe")
    ));
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("could not create {}: {e}", dir.display()))?;
    let mut copied = Vec::new();
    for (src, name) in [
        (paths.config(), "config.json"),
        (paths.state(), "state.json"),
        (paths.update_state(), "update-state.json"),
    ] {
        if src.is_file() {
            std::fs::copy(&src, dir.join(name))
                .map_err(|e| format!("could not snapshot {}: {e}", src.display()))?;
            copied.push(name.to_string());
        }
    }
    // Task registrations: the generated XML kept under data/tasks/.
    let tasks_dir = paths.data_dir().join("tasks");
    if tasks_dir.is_dir() {
        let dest = dir.join("tasks");
        std::fs::create_dir_all(&dest)
            .map_err(|e| format!("could not create {}: {e}", dest.display()))?;
        if let Ok(entries) = std::fs::read_dir(&tasks_dir) {
            for entry in entries.filter_map(|e| e.ok()) {
                if entry.path().is_file() {
                    let name = entry.file_name();
                    std::fs::copy(entry.path(), dest.join(&name)).map_err(|e| {
                        format!("could not snapshot {}: {e}", entry.path().display())
                    })?;
                    copied.push(format!("tasks/{}", name.to_string_lossy()));
                }
            }
        }
    }
    let manifest = SnapshotManifest {
        from_version: from_version.to_string(),
        to_version: to_version.to_string(),
        created_at_epoch: now_epoch,
        preserved: preserved_hashes(paths),
        copied,
        rollback_installer: cached_installer(paths, from_version).map(|p| {
            p.file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned()
        }),
    };
    write_json_atomic(&dir.join("manifest.json"), &manifest)
        .map_err(|e| format!("could not write snapshot manifest: {e}"))?;
    Ok(manifest)
}

/// Pending-update marker, written before `install()` (which exits
/// the process on Windows) and verified on next startup.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PendingUpdate {
    pub from_version: String,
    pub to_version: String,
    pub started_at_epoch: f64,
    pub rollback_installer: Option<String>,
}

fn pending_path(paths: &AppPaths) -> PathBuf {
    paths.update_backup_dir().join("pending.json")
}

pub fn load_pending(paths: &AppPaths) -> Option<PendingUpdate> {
    read_json_value(&pending_path(paths)).and_then(|v| serde_json::from_value(v).ok())
}

fn save_pending(paths: &AppPaths, pending: &PendingUpdate) -> Result<(), String> {
    write_json_atomic(&pending_path(paths), pending)
        .map_err(|e| format!("could not write pending marker: {e}"))
}

fn clear_pending(paths: &AppPaths) {
    let _ = std::fs::remove_file(pending_path(paths));
}

/// Cache verified installer bytes for a future rollback
/// (tmp + rename, never a half-written installer).
fn cache_installer(paths: &AppPaths, version: &str, bytes: &[u8]) -> Result<PathBuf, String> {
    let dir = paths.update_backup_dir();
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("could not create {}: {e}", dir.display()))?;
    let dest = dir.join(cached_installer_name(version));
    let tmp = dir.join(format!(
        ".{}.tmp-{}",
        cached_installer_name(version),
        std::process::id()
    ));
    std::fs::write(&tmp, bytes).map_err(|e| format!("could not cache installer: {e}"))?;
    std::fs::rename(&tmp, &dest).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("could not cache installer: {e}")
    })?;
    Ok(dest)
}

/// Run one update attempt end to end. `verify_in_process` is true
/// for simulation/non-Windows (register + self-check + relaunch
/// hooks run here); on Windows pass false — `install()` exits the
/// process and startup verification finishes the job.
pub fn run_update(
    paths: &AppPaths,
    backend: &mut dyn UpdateBackend,
    current_version: &str,
    now_epoch: f64,
    hooks: &UpdateHooks,
    verify_in_process: bool,
) -> UpdateOutcome {
    let log = update_logger(paths);
    let _ = paths.ensure_dirs();
    log.info(&format!(
        "Update attempt starting (installed v{current_version})."
    ));

    // --- check (snooze honoured before any download) -------------
    let offer = match backend.check() {
        Ok(Some(offer)) => offer,
        Ok(None) => {
            log.info("Update check: no newer version offered.");
            return UpdateOutcome::NoUpdate {
                message: format!("You are on the latest version (v{current_version})."),
            };
        }
        Err(e) => return fail(paths, &log, &e, None),
    };
    if !is_newer(&offer.version, current_version) {
        log.info(&format!(
            "Update check: offered v{} is not newer than v{current_version}; ignoring.",
            offer.version
        ));
        return UpdateOutcome::NoUpdate {
            message: format!("You are on the latest version (v{current_version})."),
        };
    }
    let state = load_update_state(paths);
    if state.snoozed_version.as_deref() == Some(offer.version.as_str()) {
        log.info(&format!(
            "Update v{} is snoozed; not downloading.",
            offer.version
        ));
        return UpdateOutcome::Snoozed {
            version: offer.version.clone(),
            message: format!(
                "Update v{} is snoozed and will not be offered again. \
                 The next version will.",
                offer.version
            ),
        };
    }
    log.info(&format!(
        "Update available: v{} (installed v{current_version}).",
        offer.version
    ));

    // --- snapshot before touching anything -----------------------
    let manifest = match snapshot_before_update(paths, current_version, &offer.version, now_epoch) {
        Ok(m) => m,
        Err(detail) => {
            let e = BackendError::Install(detail);
            let message = user_failure_message(UpdateStage::Snapshot, &e.detail(), false);
            log.error(&message);
            record_error(paths, UpdateStage::Snapshot, &message, None);
            return UpdateOutcome::Failed {
                stage: UpdateStage::Snapshot,
                message,
                rollback_available: false,
            };
        }
    };
    let rollback_name = manifest.rollback_installer.clone();
    log.info(&format!(
        "Snapshot taken ({} file(s) copied, {} preserved hashes, rollback {}).",
        manifest.copied.len(),
        manifest.preserved.len(),
        if rollback_name.is_some() {
            "available"
        } else {
            "not available (no cached previous installer)"
        }
    ));

    // --- download (plugin verifies the minisign signature) -------
    let bytes = match backend.download(&offer) {
        Ok(bytes) => bytes,
        Err(e) => return fail(paths, &log, &e, rollback_name),
    };
    log.info(&format!(
        "Downloaded v{} installer ({} bytes, sha256 {}), signature verified by plugin.",
        offer.version,
        bytes.len(),
        sha256_hex(&bytes)
    ));
    if let Err(detail) = cache_installer(paths, &offer.version, &bytes) {
        // Caching is for future rollback; failure must not block
        // the update, but it is logged plainly.
        log.warning(&format!("Installer cache failed: {detail}"));
    }

    // --- persist pending marker BEFORE install (Windows exits) ---
    let pending = PendingUpdate {
        from_version: current_version.to_string(),
        to_version: offer.version.clone(),
        started_at_epoch: now_epoch,
        rollback_installer: rollback_name.clone(),
    };
    if let Err(detail) = save_pending(paths, &pending) {
        let message = user_failure_message(UpdateStage::Snapshot, &detail, false);
        log.error(&message);
        record_error(paths, UpdateStage::Snapshot, &message, rollback_name);
        return UpdateOutcome::Failed {
            stage: UpdateStage::Snapshot,
            message,
            rollback_available: false,
        };
    }
    log.info(&format!(
        "Installing v{} quietly ({}); pending marker written for \
         post-update verification.",
        offer.version,
        QUIET_UPDATE_ARGS.join(" ")
    ));

    // --- install --------------------------------------------------
    if let Err(e) = backend.install(&offer, &bytes) {
        clear_pending(paths);
        return fail(paths, &log, &e, rollback_name);
    }

    if !verify_in_process {
        // Real Windows path normally never reaches here (process
        // exited); a returning backend means verification is
        // deferred to next startup via the pending marker.
        log.info("Install launched; verification deferred to next startup.");
        return UpdateOutcome::InstallLaunched {
            version: offer.version.clone(),
            message: format!(
                "Update v{} is installing quietly; the app will restart.",
                offer.version
            ),
        };
    }

    // --- in-process verification (simulation / non-Windows) ------
    let register = (hooks.register)();
    log.info(&format!(
        "Post-install registration: ok={} prelogon_on={} {}",
        register.ok, register.prelogon_on, register.detail
    ));
    if !register.ok {
        let message = user_failure_message(
            UpdateStage::Register,
            &register.detail,
            rollback_name.is_some(),
        );
        log.error(&message);
        record_error(
            paths,
            UpdateStage::Register,
            &message,
            rollback_name.clone(),
        );
        return UpdateOutcome::Failed {
            stage: UpdateStage::Register,
            message,
            rollback_available: rollback_name.is_some(),
        };
    }
    if !(hooks.self_check)() {
        let message = user_failure_message(
            UpdateStage::SelfCheck,
            "--self-check failed after install",
            rollback_name.is_some(),
        );
        log.error(&message);
        record_error(
            paths,
            UpdateStage::SelfCheck,
            &message,
            rollback_name.clone(),
        );
        return UpdateOutcome::Failed {
            stage: UpdateStage::SelfCheck,
            message,
            rollback_available: rollback_name.is_some(),
        };
    }
    // Preserved files must be byte-for-byte; restore config/state
    // from the snapshot if an installer ever touched them.
    let diff = preserved_diff(&manifest.preserved, &preserved_hashes(paths));
    if !diff.is_empty() {
        log.warning(&format!(
            "Preserved files changed during update: {}; restoring \
             config/state from snapshot where possible.",
            diff.join(", ")
        ));
        restore_snapshot_config_state(paths, &manifest);
    }
    if let Err(e) = backend.relaunch() {
        let stage = UpdateStage::Restart;
        let message = user_failure_message(stage, &e.detail(), rollback_name.is_some());
        log.error(&message);
        record_error(paths, stage, &message, rollback_name.clone());
        return UpdateOutcome::Failed {
            stage,
            message,
            rollback_available: rollback_name.is_some(),
        };
    }
    clear_pending(paths);
    clear_error(paths);
    let mut state = load_update_state(paths);
    state.available = None;
    state.last_check = Some(now_epoch);
    let _ = save_update_state(paths, &state);
    let degraded = if register.prelogon_on {
        String::new()
    } else {
        format!(" {}", crate::installer::UAC_DECLINED_INSTALL_WARNING)
    };
    log.info(&format!(
        "SUCCESS: updated v{current_version} -> v{}.{}",
        offer.version, degraded
    ));
    UpdateOutcome::Installed {
        version: offer.version.clone(),
        message: format!("Updated to v{}.{}", offer.version, degraded),
    }
}

fn fail(
    paths: &AppPaths,
    log: &Logger,
    error: &BackendError,
    rollback_name: Option<String>,
) -> UpdateOutcome {
    let stage = error.stage();
    let rollback_available = rollback_name.is_some();
    let message = user_failure_message(stage, &error.detail(), rollback_available);
    log.error(&format!("FAILURE ({}): {}", stage.as_str(), error.detail()));
    record_error(paths, stage, &message, rollback_name);
    UpdateOutcome::Failed {
        stage,
        message,
        rollback_available,
    }
}

fn restore_snapshot_config_state(paths: &AppPaths, manifest: &SnapshotManifest) {
    let dir = paths.update_backup_dir().join(format!(
        "snapshot-{}-to-{}",
        manifest
            .from_version
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '.' {
                c
            } else {
                '_'
            })
            .collect::<String>(),
        manifest
            .to_version
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '.' {
                c
            } else {
                '_'
            })
            .collect::<String>()
    ));
    for (name, dest) in [
        ("config.json", paths.config()),
        ("state.json", paths.state()),
    ] {
        let src = dir.join(name);
        if src.is_file() {
            let _ = std::fs::copy(&src, &dest);
        }
    }
}

/// Post-update verification result (tray startup / `--self-check`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PendingVerdict {
    NoPending,
    Verified {
        version: String,
        message: String,
    },
    Failed {
        stage: UpdateStage,
        message: String,
        rollback_available: bool,
    },
}

/// Verify a pending update on startup: running version must be the
/// target and `--self-check` must pass. Failure records the banner
/// error + rollback offer; success clears pending + error.
pub fn verify_pending_update(
    paths: &AppPaths,
    current_version: &str,
    self_check_ok: bool,
    now_epoch: f64,
) -> PendingVerdict {
    let Some(pending) = load_pending(paths) else {
        return PendingVerdict::NoPending;
    };
    let log = update_logger(paths);
    let rollback_available = pending
        .rollback_installer
        .as_deref()
        .map(|name| paths.update_backup_dir().join(name).is_file())
        .unwrap_or(false);
    if current_version == pending.to_version && self_check_ok {
        clear_pending(paths);
        clear_error(paths);
        let mut state = load_update_state(paths);
        state.available = None;
        state.last_check = Some(now_epoch);
        let _ = save_update_state(paths, &state);
        let message = format!(
            "SUCCESS: updated v{} -> v{}; self-check OK.",
            pending.from_version, pending.to_version
        );
        log.info(&message);
        return PendingVerdict::Verified {
            version: pending.to_version,
            message,
        };
    }
    let (stage, detail) = if current_version == pending.to_version {
        (
            UpdateStage::SelfCheck,
            "--self-check failed after update".to_string(),
        )
    } else {
        (
            UpdateStage::Install,
            format!(
                "expected v{} after update but v{} is running",
                pending.to_version, current_version
            ),
        )
    };
    let message = user_failure_message(stage, &detail, rollback_available);
    log.error(&format!("FAILURE ({}): {detail}", stage.as_str()));
    record_error(paths, stage, &message, pending.rollback_installer.clone());
    PendingVerdict::Failed {
        stage,
        message,
        rollback_available,
    }
}

/// Roll back using the cached previous installer, through
/// `core::child` (stdin closed, hard timeout, exit code checked).
/// On Windows the quiet NSIS installer closes/relaunches the tray
/// (`/S /UPDATE /R`, same as an update); the POSTINSTALL hook
/// re-registers tasks. Config/data/Favorites are never touched.
pub fn rollback(paths: &AppPaths, runner: &dyn CommandRunner, timeout: Duration) -> UpdateOutcome {
    let log = update_logger(paths);
    let state = load_update_state(paths);
    let Some(name) = state
        .rollback_installer
        .clone()
        .or_else(|| load_pending(paths).and_then(|p| p.rollback_installer))
    else {
        let message = user_failure_message(
            UpdateStage::Rollback,
            "no cached previous installer is available",
            false,
        );
        log.error(&message);
        return UpdateOutcome::Failed {
            stage: UpdateStage::Rollback,
            message,
            rollback_available: false,
        };
    };
    // Plain file name only, inside update-backup (no traversal).
    if PathBuf::from(&name)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        != Some(name.clone())
    {
        let message = user_failure_message(
            UpdateStage::Rollback,
            "cached installer name is invalid",
            false,
        );
        log.error(&message);
        return UpdateOutcome::Failed {
            stage: UpdateStage::Rollback,
            message,
            rollback_available: false,
        };
    }
    let installer = paths.update_backup_dir().join(&name);
    if !installer.is_file() {
        let message = user_failure_message(
            UpdateStage::Rollback,
            &format!("cached installer {name} is missing"),
            false,
        );
        log.error(&message);
        return UpdateOutcome::Failed {
            stage: UpdateStage::Rollback,
            message,
            rollback_available: false,
        };
    }
    log.info(&format!(
        "Rollback starting from cached installer {name} ({}).",
        QUIET_UPDATE_ARGS.join(" ")
    ));
    let spec = ChildSpec::new(
        installer.to_string_lossy().into_owned(),
        QUIET_UPDATE_ARGS.iter().map(|s| s.to_string()).collect(),
        timeout,
    );
    let outcome = run_logged(runner, &spec, &log, "Rollback installer");
    if outcome.success() {
        clear_pending(paths);
        clear_error(paths);
        log.info("SUCCESS: rollback installer completed.");
        UpdateOutcome::Installed {
            version: name
                .trim_start_matches("installer-")
                .trim_end_matches(".exe")
                .to_string(),
            message: "Rolled back to the previous version. Your config, \
                      queue and Favorites were kept."
                .to_string(),
        }
    } else {
        let detail = format!(
            "rollback installer {}: {}",
            outcome.describe(),
            outcome.output_text().lines().next().unwrap_or("")
        );
        let message = user_failure_message(UpdateStage::Rollback, &detail, true);
        log.error(&message);
        record_error(paths, UpdateStage::Rollback, &message, Some(name));
        UpdateOutcome::Failed {
            stage: UpdateStage::Rollback,
            message,
            rollback_available: true,
        }
    }
}

/// Pending version to banner, or the recorded error. UI state uses
/// this so an error banner replaces (never hides behind) the
/// update-available banner.
pub fn banner_state(
    paths: &AppPaths,
    current_version: &str,
) -> (Option<String>, Option<String>, bool) {
    let state = load_update_state(paths);
    let pending = pending_version(&state, current_version);
    let rollback_available = state
        .rollback_installer
        .as_deref()
        .map(|name| paths.update_backup_dir().join(name).is_file())
        .unwrap_or(false);
    (pending, state.update_error, rollback_available)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::child::{ChildOutcome, ChildStatus};
    use crate::data::save_update_state;
    use crate::installer::simulate_update_replace_exe;
    use crate::models::UpdateState;
    use std::cell::RefCell;

    fn seed(tmp: &tempfile::TempDir) -> AppPaths {
        let paths = AppPaths::new(tmp.path().join("PinterestWallpaper-RS"));
        paths.ensure_dirs().unwrap();
        std::fs::write(
            paths.config(),
            br#"{"feed_url":"https://example.invalid/f"}"#,
        )
        .unwrap();
        std::fs::write(paths.state(), br#"{"paused":false}"#).unwrap();
        std::fs::write(paths.queue_dir().join("a.jpg"), b"jpeg-a").unwrap();
        std::fs::write(paths.favorites_dir().join("keep.jpg"), b"jpeg-keep").unwrap();
        std::fs::write(
            paths.base().join("pinterest-wallpaper-rs.exe"),
            b"exe-0.1.0",
        )
        .unwrap();
        std::fs::create_dir_all(paths.data_dir().join("tasks")).unwrap();
        std::fs::write(
            paths
                .data_dir()
                .join("tasks/PinterestWallpaper-RS-Apply.xml"),
            b"<Task/>",
        )
        .unwrap();
        paths
    }

    fn hooks_ok() -> (impl Fn() -> RegisterOutcome, impl Fn() -> bool) {
        (
            || RegisterOutcome {
                ok: true,
                prelogon_on: true,
                detail: "registered".into(),
            },
            || true,
        )
    }

    struct FakeBackend {
        offer: Option<UpdateOffer>,
        check_err: Option<BackendError>,
        download: Result<Vec<u8>, BackendError>,
        install_err: Option<BackendError>,
        paths: Option<AppPaths>,
        calls: RefCell<Vec<&'static str>>,
    }
    impl FakeBackend {
        fn ok(paths: AppPaths) -> Self {
            Self {
                offer: Some(UpdateOffer {
                    version: "0.2.0".into(),
                    notes: "fixes".into(),
                }),
                check_err: None,
                download: Ok(b"installer-0.2.0-bytes".to_vec()),
                install_err: None,
                paths: Some(paths),
                calls: RefCell::new(Vec::new()),
            }
        }
    }
    impl UpdateBackend for FakeBackend {
        fn check(&mut self) -> Result<Option<UpdateOffer>, BackendError> {
            self.calls.borrow_mut().push("check");
            if let Some(e) = &self.check_err {
                return Err(e.clone());
            }
            Ok(self.offer.clone())
        }
        fn download(&mut self, _offer: &UpdateOffer) -> Result<Vec<u8>, BackendError> {
            self.calls.borrow_mut().push("download");
            self.download.clone()
        }
        fn install(&mut self, _offer: &UpdateOffer, bytes: &[u8]) -> Result<(), BackendError> {
            self.calls.borrow_mut().push("install");
            if let Some(e) = &self.install_err {
                return Err(e.clone());
            }
            // Simulate NSIS: replace exe only.
            if let Some(paths) = &self.paths {
                simulate_update_replace_exe(paths, bytes).unwrap();
            }
            Ok(())
        }
        fn relaunch(&mut self) -> Result<(), BackendError> {
            self.calls.borrow_mut().push("relaunch");
            Ok(())
        }
    }

    fn run(paths: &AppPaths, backend: &mut FakeBackend) -> UpdateOutcome {
        let (register, self_check) = hooks_ok();
        let hooks = UpdateHooks {
            register: &register,
            self_check: &self_check,
        };
        run_update(paths, backend, "0.1.0", 1_000.0, &hooks, true)
    }

    /// Matrix: successful update sim + explicit preserved test.
    #[test]
    fn successful_update_preserves_config_data_favorites_byte_for_byte() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = seed(&tmp);
        // Previous installer cached => rollback would be available.
        std::fs::create_dir_all(paths.update_backup_dir()).unwrap();
        std::fs::write(
            paths.update_backup_dir().join("installer-0.1.0.exe"),
            b"old-installer",
        )
        .unwrap();
        let before = preserved_hashes(&paths);
        let mut backend = FakeBackend::ok(paths.clone());
        let outcome = run(&paths, &mut backend);
        assert!(outcome.ok(), "{outcome:?}");
        assert_eq!(outcome.exit_code(), 0);
        assert_eq!(
            *backend.calls.borrow(),
            vec!["check", "download", "install", "relaunch"]
        );
        assert_eq!(
            std::fs::read(paths.base().join("pinterest-wallpaper-rs.exe")).unwrap(),
            b"installer-0.2.0-bytes"
        );
        assert_eq!(
            preserved_diff(&before, &preserved_hashes(&paths)),
            Vec::<String>::new(),
            "config/data/Favorites byte-for-byte across update"
        );
        // Snapshot + cached new installer + log + cleared pending.
        assert!(paths
            .update_backup_dir()
            .join("snapshot-0.1.0-to-0.2.0/manifest.json")
            .is_file());
        assert!(paths
            .update_backup_dir()
            .join("snapshot-0.1.0-to-0.2.0/config.json")
            .is_file());
        assert!(paths
            .update_backup_dir()
            .join("installer-0.2.0.exe")
            .is_file());
        assert!(load_pending(&paths).is_none());
        let log = std::fs::read_to_string(paths.update_log()).unwrap();
        assert!(log.contains("SUCCESS: updated v0.1.0 -> v0.2.0"), "{log}");
        assert!(load_update_state(&paths).update_error.is_none());
    }

    /// Matrix: failed download -> error state, old version untouched.
    #[test]
    fn failed_download_aborts_with_stage_code_and_banner_error() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = seed(&tmp);
        let before = preserved_hashes(&paths);
        let mut backend = FakeBackend::ok(paths.clone());
        backend.download = Err(BackendError::Download("404 from release host".into()));
        let outcome = run(&paths, &mut backend);
        assert_eq!(outcome.exit_code(), UpdateStage::Download.exit_code());
        assert!(outcome.message().contains("current version is untouched"));
        assert!(outcome.message().contains("data\\update.log"));
        assert_eq!(
            std::fs::read(paths.base().join("pinterest-wallpaper-rs.exe")).unwrap(),
            b"exe-0.1.0"
        );
        assert_eq!(
            preserved_diff(&before, &preserved_hashes(&paths)),
            Vec::<String>::new()
        );
        let state = load_update_state(&paths);
        assert_eq!(state.update_error_stage.as_deref(), Some("download"));
        assert!(state.update_error.unwrap().contains("404"));
        assert!(!backend.calls.borrow().contains(&"install"));
    }

    /// Matrix: corrupt / signature mismatch aborts before install.
    #[test]
    fn signature_mismatch_aborts_before_install() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = seed(&tmp);
        let mut backend = FakeBackend::ok(paths.clone());
        backend.download = Err(classify_plugin_error(
            "Signature verification failed: minisign signature mismatch",
        ));
        let outcome = run(&paths, &mut backend);
        assert_eq!(outcome.exit_code(), UpdateStage::Signature.exit_code());
        assert!(
            !backend.calls.borrow().contains(&"install"),
            "never install unverified bytes"
        );
        assert_eq!(
            load_update_state(&paths).update_error_stage.as_deref(),
            Some("signature")
        );
        // Classifier sanity for the other stages.
        assert_eq!(
            classify_plugin_error("Download request failed with status: 404").stage(),
            UpdateStage::Download
        );
        assert_eq!(
            classify_plugin_error("Could not fetch a valid release JSON").stage(),
            UpdateStage::Check
        );
    }

    /// Matrix: installer non-zero -> rollback offer; rollback runs
    /// the cached installer quiet via child runner.
    #[test]
    fn installer_failure_offers_rollback_and_rollback_runs_quiet() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = seed(&tmp);
        std::fs::create_dir_all(paths.update_backup_dir()).unwrap();
        std::fs::write(
            paths.update_backup_dir().join("installer-0.1.0.exe"),
            b"old",
        )
        .unwrap();
        let before = preserved_hashes(&paths);
        let mut backend = FakeBackend::ok(paths.clone());
        backend.install_err = Some(BackendError::Install("installer exited 1".into()));
        let outcome = run(&paths, &mut backend);
        assert_eq!(outcome.exit_code(), UpdateStage::Install.exit_code());
        match &outcome {
            UpdateOutcome::Failed {
                rollback_available, ..
            } => assert!(*rollback_available),
            other => panic!("{other:?}"),
        }
        assert!(
            load_pending(&paths).is_none(),
            "pending cleared on install failure"
        );

        // Rollback: fake child runner records the quiet args.
        let seen: RefCell<Vec<ChildSpec>> = RefCell::new(Vec::new());
        let runner = |spec: &ChildSpec| {
            seen.borrow_mut().push(spec.clone());
            ChildOutcome {
                status: ChildStatus::Exited(Some(0)),
                stdout: String::new(),
                stderr: String::new(),
                elapsed: Duration::from_millis(5),
            }
        };
        let rolled = rollback(&paths, &runner, Duration::from_secs(5));
        assert!(rolled.ok(), "{rolled:?}");
        let spec = &seen.borrow()[0];
        assert_eq!(spec.args, vec!["/S", "/UPDATE", "/R"]);
        assert!(spec.program.ends_with("installer-0.1.0.exe"));
        assert_eq!(
            preserved_diff(&before, &preserved_hashes(&paths)),
            Vec::<String>::new()
        );
        assert!(load_update_state(&paths).update_error.is_none());
    }

    /// Matrix: installer timeout / hang child killed -> rollback
    /// path, bounded. Uses the real child runner with a sleeper
    /// standing in for a hung installer (pause-bug regression).
    #[cfg(unix)]
    #[test]
    fn hung_rollback_child_is_killed_at_timeout() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = seed(&tmp);
        std::fs::create_dir_all(paths.update_backup_dir()).unwrap();
        // Cached "installer" is a script that sleeps forever-ish.
        let fake = paths.update_backup_dir().join("installer-0.1.0.exe");
        std::fs::write(&fake, "#!/bin/sh\nsleep 30\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        save_update_state(
            &paths,
            &UpdateState {
                rollback_installer: Some("installer-0.1.0.exe".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let started = std::time::Instant::now();
        let outcome = rollback(
            &paths,
            &crate::child::RealRunner,
            Duration::from_millis(300),
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "hang must be killed, not waited out"
        );
        assert_eq!(outcome.exit_code(), UpdateStage::Rollback.exit_code());
        assert!(
            outcome.message().contains("timed out"),
            "{}",
            outcome.message()
        );
    }

    /// Matrix: UAC declined during re-registration degrades, update
    /// still succeeds with a clear pre-logon OFF message.
    #[test]
    fn uac_declined_registration_degrades_not_fails() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = seed(&tmp);
        let register = || RegisterOutcome {
            ok: true,
            prelogon_on: false,
            detail: "UAC declined".into(),
        };
        let self_check = || true;
        let hooks = UpdateHooks {
            register: &register,
            self_check: &self_check,
        };
        let mut backend = FakeBackend::ok(paths.clone());
        let outcome = run_update(&paths, &mut backend, "0.1.0", 1_000.0, &hooks, true);
        assert!(outcome.ok(), "{outcome:?}");
        assert!(outcome.message().contains("Pre-logon change is OFF"));
        assert!(outcome.message().contains("just after logon"));
    }

    /// Matrix: snooze -> never downloads; next version still offered
    /// (pending_version rules covered in update_check; here the
    /// orchestration must not call download for a snoozed offer).
    #[test]
    fn snoozed_version_is_never_downloaded() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = seed(&tmp);
        save_update_state(
            &paths,
            &UpdateState {
                snoozed_version: Some("0.2.0".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let mut backend = FakeBackend::ok(paths.clone());
        let outcome = run(&paths, &mut backend);
        assert!(
            matches!(outcome, UpdateOutcome::Snoozed { .. }),
            "{outcome:?}"
        );
        assert_eq!(*backend.calls.borrow(), vec!["check"]);
    }

    #[test]
    fn no_update_and_check_failure() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = seed(&tmp);
        let mut backend = FakeBackend::ok(paths.clone());
        backend.offer = None;
        assert!(matches!(
            run(&paths, &mut backend),
            UpdateOutcome::NoUpdate { .. }
        ));
        let mut backend = FakeBackend::ok(paths.clone());
        backend.check_err = Some(BackendError::Check("offline".into()));
        let outcome = run(&paths, &mut backend);
        assert_eq!(outcome.exit_code(), UpdateStage::Check.exit_code());
    }

    /// Pending-marker flow (real Windows shape): install launches,
    /// next startup verifies version + self-check; failure offers
    /// rollback and records the banner error.
    #[test]
    fn pending_verification_success_and_failure() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = seed(&tmp);
        std::fs::create_dir_all(paths.update_backup_dir()).unwrap();
        std::fs::write(
            paths.update_backup_dir().join("installer-0.1.0.exe"),
            b"old",
        )
        .unwrap();
        let (register, self_check) = hooks_ok();
        let hooks = UpdateHooks {
            register: &register,
            self_check: &self_check,
        };
        let mut backend = FakeBackend::ok(paths.clone());
        let outcome = run_update(&paths, &mut backend, "0.1.0", 1_000.0, &hooks, false);
        assert!(matches!(outcome, UpdateOutcome::InstallLaunched { .. }));
        assert!(load_pending(&paths).is_some());

        // Relaunched as the new version, self-check OK -> verified.
        match verify_pending_update(&paths, "0.2.0", true, 2_000.0) {
            PendingVerdict::Verified { version, .. } => assert_eq!(version, "0.2.0"),
            other => panic!("{other:?}"),
        }
        assert!(load_pending(&paths).is_none());
        assert_eq!(
            verify_pending_update(&paths, "0.2.0", true, 3_000.0),
            PendingVerdict::NoPending,
            "idempotent"
        );

        // Failure shape: still old version at startup.
        let mut backend = FakeBackend::ok(paths.clone());
        let _ = run_update(&paths, &mut backend, "0.1.0", 4_000.0, &hooks, false);
        match verify_pending_update(&paths, "0.1.0", true, 5_000.0) {
            PendingVerdict::Failed {
                stage,
                rollback_available,
                ..
            } => {
                assert_eq!(stage, UpdateStage::Install);
                assert!(rollback_available);
            }
            other => panic!("{other:?}"),
        }
        let (pending, error, rollback_available) = banner_state(&paths, "0.1.0");
        assert!(pending.is_none());
        assert!(error.unwrap().contains("Update failed"));
        assert!(rollback_available);
        dismiss_update_error(&paths);
        assert!(banner_state(&paths, "0.1.0").1.is_none());
    }

    #[test]
    fn exit_codes_distinct_per_stage() {
        let codes: Vec<i32> = [
            UpdateStage::Check,
            UpdateStage::Download,
            UpdateStage::Signature,
            UpdateStage::Snapshot,
            UpdateStage::Install,
            UpdateStage::Register,
            UpdateStage::Restart,
            UpdateStage::SelfCheck,
            UpdateStage::Rollback,
        ]
        .iter()
        .map(|s| s.exit_code())
        .collect();
        let mut sorted = codes.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted.len(), codes.len());
        assert!(codes.iter().all(|c| *c != 0));
    }

    #[test]
    fn rollback_without_cache_is_clear_failure() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = seed(&tmp);
        let runner = |_spec: &ChildSpec| panic!("must not spawn without a cached installer");
        let outcome = rollback(&paths, &runner, Duration::from_secs(1));
        assert_eq!(outcome.exit_code(), UpdateStage::Rollback.exit_code());
        assert!(outcome.message().contains("no cached previous installer"));
    }
}
