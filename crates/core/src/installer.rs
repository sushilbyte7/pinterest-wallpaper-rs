//! Installer / uninstaller file contract (plan section 4, Step 9).
//!
//! The real installer is Tauri's NSIS bundler (per-user, silent `/S`,
//! WebView2 download bootstrapper) plus `installer/hooks.nsh`; the
//! real uninstaller is the NSIS uninstaller plus the exe's own
//! `--unregister-tasks`. Neither can run on this Linux VM, so the
//! *file contract* both must honour lives here as pure, tested logic:
//!
//! - what is preserved byte-for-byte across update AND uninstall
//!   (`config.json`, `data/`, `Favorites/` — minus the update
//!   machinery's own files, which legitimately change), and
//! - simulations of the update/uninstall file operations in temp
//!   dirs, so "uninstall keeps Favorites" is an automated test here
//!   and a verify-on-Windows item there, not a hope.
//!
//! Honest label: **untested-needs-Windows** for the NSIS hooks
//! themselves (macro names, `$UpdateMode`, tasklist verification);
//! the contract and simulations below are unit-tested on Linux.

use crate::names;
use crate::paths::AppPaths;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// NSIS silent install (plan section 4 rule 3). The updater plugin
/// adds `/UPDATE` (+ `/R` to relaunch) itself in quiet mode; these
/// constants are the contract the hooks/tests assert against.
pub const SILENT_INSTALL_ARGS: &[&str] = &["/S"];
/// Quiet update install as launched by tauri-plugin-updater
/// (`installMode: "quiet"` in tauri.conf.json) and by rollback.
pub const QUIET_UPDATE_ARGS: &[&str] = &["/S", "/UPDATE", "/R"];
/// NSIS silent uninstall.
pub const SILENT_UNINSTALL_ARGS: &[&str] = &["/S"];

/// Shown when the one UAC prompt (SYSTEM pre-logon task) is declined
/// during install/update: degradation is explicit, never silent.
pub const UAC_DECLINED_INSTALL_WARNING: &str =
    "Pre-logon change is OFF (admin approval declined); the wallpaper \
     will change just after logon instead. Everything else is installed. \
     Re-run --register-tasks and approve the Windows prompt to turn \
     pre-logon on.";

/// Shown when UAC is declined during uninstall: the SYSTEM task may
/// still exist, so this is a warning the user must act on.
pub const UAC_DECLINED_UNINSTALL_WARNING: &str =
    "WARNING: the pre-logon boot task could NOT be removed without admin \
     approval; it may still pre-set a wallpaper at boot. Re-run \
     --unregister-tasks and approve the Windows prompt, or delete the \
     PinterestWallpaper-RS-PreApply task in Task Scheduler as \
     administrator. Your config, data and Favorites were kept.";

/// Files under `data/` that belong to the update machinery / logs and
/// therefore legitimately change during an update. Everything else
/// under `config.json` + `data/` + `Favorites/` is preserved.
fn is_update_machinery(rel: &Path) -> bool {
    let text = rel.to_string_lossy().replace('\\', "/");
    text == "data/update-state.json"
        || text == "data/update.log"
        || text.starts_with("data/update.log.")
        || text == "data/wallpaper.log"
        || text.starts_with("data/wallpaper.log.")
        || text == "data/.lock"
        || text.starts_with("data/update-backup/")
        || text == "data/.self-check-probe"
}

/// SHA-256 hex of one file's bytes.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// Hash every preserved file: `config.json`, `data/**` (minus update
/// machinery), `Favorites/**`. Keys are base-relative paths with `/`
/// separators, sorted (BTreeMap) for stable manifests/diffs.
pub fn preserved_hashes(paths: &AppPaths) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let base = paths.base();
    let mut stack = vec![paths.data_dir(), paths.favorites_dir()];
    if paths.config().is_file() {
        if let Ok(bytes) = std::fs::read(paths.config()) {
            out.insert("config.json".to_string(), sha256_hex(&bytes));
        }
    }
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.filter_map(|e| e.ok()) {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.is_file() {
                let Ok(rel) = path.strip_prefix(base) else {
                    continue;
                };
                if is_update_machinery(rel) {
                    continue;
                }
                if let Ok(bytes) = std::fs::read(&path) {
                    out.insert(rel.to_string_lossy().replace('\\', "/"), sha256_hex(&bytes));
                }
            }
        }
    }
    out
}

/// Relative paths whose preserved hash changed / appeared / vanished
/// between two snapshots. Empty = preserved byte-for-byte.
pub fn preserved_diff(
    before: &BTreeMap<String, String>,
    after: &BTreeMap<String, String>,
) -> Vec<String> {
    let mut diff = Vec::new();
    for (rel, hash) in before {
        if after.get(rel) != Some(hash) {
            diff.push(rel.clone());
        }
    }
    for rel in after.keys() {
        if !before.contains_key(rel) {
            diff.push(rel.clone());
        }
    }
    diff.sort();
    diff.dedup();
    diff
}

/// Install verification verdict (tested_software_delivery: the
/// installer proves itself). The NSIS hook performs the same checks
/// on Windows (register exit code, `--self-check`, tray process via
/// tasklist) and prints/logs SUCCESS or FAILURE with the reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallVerdict {
    pub success: bool,
    pub lines: Vec<String>,
}

pub fn install_verdict(
    register_ok: bool,
    self_check_ok: bool,
    tray_running: bool,
    prelogon_on: bool,
) -> InstallVerdict {
    let mut lines = vec![
        format!(
            "[{}] scheduled tasks + Startup shortcut registered",
            if register_ok { "OK" } else { "FAILED" }
        ),
        format!(
            "[{}] --self-check (config/data integrity)",
            if self_check_ok { "OK" } else { "FAILED" }
        ),
        format!(
            "[{}] tray process running",
            if tray_running { "OK" } else { "FAILED" }
        ),
        if prelogon_on {
            "[OK] pre-logon change is ON (SYSTEM boot task)".to_string()
        } else {
            format!("[OFF] {UAC_DECLINED_INSTALL_WARNING}")
        },
    ];
    // Pre-logon OFF (UAC declined) is degradation, not failure.
    let success = register_ok && self_check_ok && tray_running;
    lines.push(if success {
        "SUCCESS: Pinterest Wallpaper RS is installed and running.".to_string()
    } else {
        "FAILURE: install did not verify; see data\\wallpaper.log and \
         data\\install.log, then re-run the installer (safe to re-run)."
            .to_string()
    });
    InstallVerdict { success, lines }
}

/// What a true uninstall removes — and only this. Everything is
/// `-RS`-named or inside the install folder; `config.json`, `data/`
/// and `Favorites/` are never in the list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UninstallPlan {
    /// Files to delete (exe, uninstaller, Startup shortcut).
    pub remove_files: Vec<PathBuf>,
    /// Scheduled tasks to delete (via `--unregister-tasks`).
    pub remove_tasks: Vec<&'static str>,
    /// Human lines for the uninstall log / UI.
    pub keep_lines: Vec<String>,
}

pub fn uninstall_plan(paths: &AppPaths, startup_dir: Option<&Path>) -> UninstallPlan {
    let mut remove_files = vec![
        paths.base().join("pinterest-wallpaper-rs.exe"),
        paths.base().join("uninstall.exe"),
    ];
    if let Some(startup) = startup_dir {
        remove_files.push(startup.join(format!("{}.lnk", names::TRAY_SHORTCUT)));
    }
    UninstallPlan {
        remove_files,
        remove_tasks: vec![names::TASK_APPLY, names::TASK_REFILL, names::TASK_PREAPPLY],
        keep_lines: vec![
            "Kept: config.json, data\\ (queue, history, feedback) and \
             Favorites\\ - delete the folder by hand if you want them gone."
                .to_string(),
            "Removed only -RS tasks/shortcut; the Python app (if present) \
             is untouched."
                .to_string(),
        ],
    }
}

/// Simulate the uninstaller's file operations in a temp dir (the
/// NSIS uninstaller + `--unregister-tasks` do the same on Windows):
/// delete exactly `plan.remove_files`, nothing else. Returns the
/// files actually removed. Refuses any path that is a preserved
/// file, as defense in depth.
pub fn simulate_uninstall_file_ops(
    paths: &AppPaths,
    plan: &UninstallPlan,
) -> Result<Vec<PathBuf>, String> {
    let preserved: Vec<PathBuf> = preserved_hashes(paths)
        .keys()
        .map(|rel| paths.base().join(rel))
        .collect();
    let mut removed = Vec::new();
    for file in &plan.remove_files {
        if preserved.contains(file) {
            return Err(format!(
                "refusing to remove preserved file {}",
                file.display()
            ));
        }
        match std::fs::remove_file(file) {
            Ok(()) => removed.push(file.clone()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("could not remove {}: {e}", file.display())),
        }
    }
    Ok(removed)
}

/// Simulate the update installer's file operation: replace the exe
/// (and only the exe) with the new version's bytes. NSIS does this
/// plus registry/shortcut refresh on Windows; config/data/Favorites
/// are not installer-owned files and are never overwritten.
pub fn simulate_update_replace_exe(paths: &AppPaths, new_exe_bytes: &[u8]) -> Result<(), String> {
    let exe = paths.base().join("pinterest-wallpaper-rs.exe");
    std::fs::write(&exe, new_exe_bytes)
        .map_err(|e| format!("could not replace {}: {e}", exe.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seed_install(tmp: &tempfile::TempDir) -> AppPaths {
        let paths = AppPaths::new(tmp.path().join("PinterestWallpaper-RS"));
        paths.ensure_dirs().unwrap();
        std::fs::write(
            paths.config(),
            br#"{"feed_url":"https://example.invalid/f.json"}"#,
        )
        .unwrap();
        std::fs::write(paths.state(), br#"{"paused":true}"#).unwrap();
        std::fs::write(paths.queue_dir().join("a.jpg"), b"fake-jpeg-a").unwrap();
        std::fs::write(paths.favorites_dir().join("keep.jpg"), b"fake-jpeg-keep").unwrap();
        std::fs::write(paths.base().join("pinterest-wallpaper-rs.exe"), b"exe-v1").unwrap();
        std::fs::write(paths.base().join("uninstall.exe"), b"uninst").unwrap();
        paths
    }

    #[test]
    fn preserved_hashes_cover_config_data_favorites_not_machinery() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = seed_install(&tmp);
        std::fs::write(paths.update_state(), b"{}").unwrap();
        std::fs::write(paths.update_log(), b"log").unwrap();
        std::fs::create_dir_all(paths.update_backup_dir()).unwrap();
        std::fs::write(paths.update_backup_dir().join("installer-0.1.0.exe"), b"x").unwrap();
        let hashes = preserved_hashes(&paths);
        for expected in [
            "config.json",
            "data/state.json",
            "data/queue/a.jpg",
            "Favorites/keep.jpg",
        ] {
            assert!(
                hashes.contains_key(expected),
                "missing {expected}: {hashes:?}"
            );
        }
        for excluded in [
            "data/update-state.json",
            "data/update.log",
            "data/update-backup/installer-0.1.0.exe",
            "pinterest-wallpaper-rs.exe",
        ] {
            assert!(
                !hashes.contains_key(excluded),
                "{excluded} must not be preserved-set"
            );
        }
    }

    /// Explicit task test: uninstall preserves config/data/Favorites
    /// byte-for-byte (simulated file ops in a temp dir).
    #[test]
    fn uninstall_preserves_config_data_favorites_byte_for_byte() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = seed_install(&tmp);
        let startup = tmp.path().join("Startup");
        std::fs::create_dir_all(&startup).unwrap();
        let shortcut = startup.join(format!("{}.lnk", names::TRAY_SHORTCUT));
        std::fs::write(&shortcut, b"lnk").unwrap();
        // A Python-app shortcut next to it must survive.
        let python_shortcut = startup.join("Pinterest Wallpaper Tray.lnk");
        std::fs::write(&python_shortcut, b"python-lnk").unwrap();

        let before = preserved_hashes(&paths);
        let plan = uninstall_plan(&paths, Some(&startup));
        assert_eq!(
            plan.remove_tasks,
            vec![
                "PinterestWallpaper-RS-Apply",
                "PinterestWallpaper-RS-Refill",
                "PinterestWallpaper-RS-PreApply"
            ]
        );
        let removed = simulate_uninstall_file_ops(&paths, &plan).unwrap();
        assert_eq!(removed.len(), 3, "exe + uninstaller + -RS shortcut");
        assert!(!paths.base().join("pinterest-wallpaper-rs.exe").exists());
        assert!(!shortcut.exists());
        assert!(python_shortcut.exists(), "Python shortcut untouched");
        assert_eq!(
            preserved_diff(&before, &preserved_hashes(&paths)),
            Vec::<String>::new(),
            "config/data/Favorites byte-for-byte after uninstall"
        );
        // Idempotent: second run removes nothing, still preserves.
        assert!(simulate_uninstall_file_ops(&paths, &plan)
            .unwrap()
            .is_empty());
        assert_eq!(
            preserved_diff(&before, &preserved_hashes(&paths)),
            Vec::<String>::new()
        );
    }

    /// Explicit task test: update preserves config/data/Favorites
    /// byte-for-byte (exe replaced, nothing else touched).
    #[test]
    fn update_replace_exe_preserves_everything_else() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = seed_install(&tmp);
        let before = preserved_hashes(&paths);
        simulate_update_replace_exe(&paths, b"exe-v2-bigger").unwrap();
        assert_eq!(
            std::fs::read(paths.base().join("pinterest-wallpaper-rs.exe")).unwrap(),
            b"exe-v2-bigger"
        );
        assert_eq!(
            preserved_diff(&before, &preserved_hashes(&paths)),
            Vec::<String>::new()
        );
    }

    #[test]
    fn verdict_success_failure_and_uac_degradation() {
        let ok = install_verdict(true, true, true, true);
        assert!(ok.success);
        assert!(ok.lines.last().unwrap().starts_with("SUCCESS"));
        // UAC declined: still SUCCESS, pre-logon clearly OFF.
        let degraded = install_verdict(true, true, true, false);
        assert!(degraded.success);
        assert!(degraded
            .lines
            .iter()
            .any(|l| l.contains("Pre-logon change is OFF")));
        // Tray not running: FAILURE with log pointers, never silent.
        let failed = install_verdict(true, true, false, true);
        assert!(!failed.success);
        assert!(failed.lines.last().unwrap().starts_with("FAILURE"));
        assert!(failed.lines.last().unwrap().contains("install.log"));
    }

    #[test]
    fn silent_args_contract() {
        assert_eq!(SILENT_INSTALL_ARGS, ["/S"]);
        assert_eq!(QUIET_UPDATE_ARGS, ["/S", "/UPDATE", "/R"]);
        assert_eq!(SILENT_UNINSTALL_ARGS, ["/S"]);
    }
}
