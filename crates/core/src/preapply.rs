//! Pre-logon apply (plan 1.6 item 44, Step 8): the SYSTEM boot
//! task `--preapply --user-sid --user-name [--profile-path]`.
//!
//! Nobody is signed in yet, so there is no desktop for
//! `SystemParametersInfoW`. Instead we write what Explorer reads at
//! sign-in (Python `preapply_next` / `set_wallpaper_prelogon`
//! parity):
//! 1. the user's registry hive `Control Panel\Desktop\Wallpaper`
//!    (+ style defaults only when missing), loaded from
//!    `NTUSER.DAT` if `HKU\<SID>` is not already loaded, flushed,
//!    then unloaded (RAII), and
//! 2. the rendered cache `...Themes\TranscodedWallpaper`
//!    overwritten + `CachedFiles` cleared, because Explorer may
//!    trust the cache over the registry path.
//!
//! Decision logic is pure core with mocked session/registry traits
//! (ported Python `test_preapply.py` cases). Windows FFI
//! (privileges, hive load, WTS sessions, elevation) lives in the
//! win crate behind these traits.
//!
//! **Honest label: untested-needs-Windows.** Logic is unit-tested
//! here; whether Explorer at sign-in shows the pre-set image with
//! no visible change, and whether boot/resume triggers fire before
//! sign-in, only a real Windows PC can prove (plan Step 8).
//!
//! Safety rules: paused wins, interval wins, signed-in (or unknown
//! sign-in state) does nothing, exit 0 always (CLI layer), heavy
//! logging at every stage, queue item re-queued on setter failure
//! so the logon `--apply` fallback applies visibly instead.

use crate::apply::{apply_next, is_paused, last_changed_at, next_eligible_at, ApplyOptions};
use crate::apply::{ApplyOutcome, WallpaperSetter};
use crate::child::{run_logged, ChildSpec, CommandRunner};
use crate::config::Config;
use crate::log::Logger;
use crate::names;
use crate::paths::AppPaths;
use crate::tasks::{
    create_task_from_xml, delete_task, quote_argument, settings_xml, xml_escape, EntryResult,
    RegistrationDeps, RegistrationSpec,
};
use chrono::{DateTime, FixedOffset};
use std::path::{Path, PathBuf};
use std::time::Duration;

// ---------------------------------------------------------------------------
// Traits (OS boundary; win crate implements, tests fake)
// ---------------------------------------------------------------------------

/// Signed-in guard. `None` = unknown; caller must then skip, so a
/// wallpaper is never changed in front of the user.
pub trait SessionChecker {
    fn signed_in(&self, user_name: &str) -> Option<bool>;
}

impl<F: Fn(&str) -> Option<bool>> SessionChecker for F {
    fn signed_in(&self, user_name: &str) -> Option<bool> {
        self(user_name)
    }
}

/// One open registry hive root (HKU\<SID> or a loaded NTUSER.DAT).
pub trait HiveRoot {
    fn get_string(&self, subkey: &str, name: &str) -> Option<String>;
    fn set_string(&self, subkey: &str, name: &str, value: &str) -> Result<(), String>;
    fn flush(&self) -> Result<(), String>;
}

/// Registry operations preapply needs. Implementations must enable
/// SeBackup/SeRestore privileges for hive loading (win crate, RAII).
pub trait RegistryHive {
    /// Open `HKU\<sid>`; `Err` when the hive is not loaded.
    fn open_user_hive(&self, sid: &str) -> Result<Box<dyn HiveRoot>, String>;
    /// `RegLoadKeyW(HKU, name, ntuser_dat)` + open the loaded root.
    fn load_hive(&self, name: &str, ntuser_dat: &Path) -> Result<Box<dyn HiveRoot>, String>;
    /// `RegUnLoadKeyW(HKU, name)`. Root must be dropped first.
    fn unload_hive(&self, name: &str) -> Result<(), String>;
    /// Raw `ProfileImagePath` from HKLM ProfileList (may contain
    /// `%SystemDrive%` etc.; expansion is core logic).
    fn profile_image_path(&self, sid: &str) -> Option<String>;
}

/// Sets the pre-logon wallpaper for one user. `false` = registry
/// failure; the queue item is put back for the logon fallback.
pub trait PrelogonSetter {
    fn set_prelogon(&self, image: &Path, sid: &str, profile_path: &Path) -> bool;
}

/// Resolves a SID to a profile folder when `--profile-path` was not
/// given (authoritative ProfileList, never guess `C:\Users\<name>`).
pub trait ProfileResolver {
    fn profile_path(&self, sid: &str) -> Option<PathBuf>;
}

impl<F: Fn(&str) -> Option<PathBuf>> ProfileResolver for F {
    fn profile_path(&self, sid: &str) -> Option<PathBuf> {
        self(sid)
    }
}

/// Core setter over a [`RegistryHive`] (the win crate wraps this
/// with privilege RAII; tests drive it with a fake registry).
pub struct RegistryPrelogonSetter<'a> {
    pub registry: &'a dyn RegistryHive,
    pub log: &'a Logger,
}

impl PrelogonSetter for RegistryPrelogonSetter<'_> {
    fn set_prelogon(&self, image: &Path, sid: &str, profile_path: &Path) -> bool {
        set_wallpaper_prelogon(image, sid, profile_path, self.registry, self.log)
    }
}

/// Profile resolver over a [`RegistryHive`] + environment expansion.
pub struct RegistryProfileResolver<'a> {
    pub registry: &'a dyn RegistryHive,
}

impl ProfileResolver for RegistryProfileResolver<'_> {
    fn profile_path(&self, sid: &str) -> Option<PathBuf> {
        profile_path_for_sid(self.registry, sid, |name| std::env::var(name).ok())
    }
}

/// Injected preapply dependencies for the CLI runner.
pub struct PreapplyDeps<'a> {
    pub session: &'a dyn SessionChecker,
    pub setter: &'a dyn PrelogonSetter,
    pub profile_resolver: &'a dyn ProfileResolver,
    pub runner: &'a dyn CommandRunner,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreapplyRequest {
    pub user_sid: String,
    pub user_name: String,
    pub profile_path: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreapplyOutcome {
    Changed {
        file: String,
        id: String,
    },
    Paused,
    IntervalNotDue {
        eligible_at: String,
    },
    /// User already has a live session (sleep wake / fast sign-in).
    SignedIn,
    /// Sign-in state unknown: do nothing (never change visibly).
    UnknownSession,
    NoProfilePath,
    QueueEmpty,
    SetterFailed,
    LockFailed,
}

impl PreapplyOutcome {
    pub fn changed(&self) -> bool {
        matches!(self, PreapplyOutcome::Changed { .. })
    }
}

// ---------------------------------------------------------------------------
// Pure helpers
// ---------------------------------------------------------------------------

/// Expand `%VAR%` references (REG_EXPAND_SZ ProfileImagePath).
/// Unknown variables are left as-is, like `ExpandEnvironmentStrings`.
pub fn expand_env_vars(text: &str, lookup: impl Fn(&str) -> Option<String>) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        match after.find('%') {
            Some(end) if end > 0 => {
                let name = &after[..end];
                match lookup(name) {
                    Some(value) => out.push_str(&value),
                    None => {
                        out.push('%');
                        out.push_str(name);
                        out.push('%');
                    }
                }
                rest = &after[end + 1..];
            }
            _ => {
                out.push('%');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

pub fn profile_path_for_sid(
    registry: &dyn RegistryHive,
    sid: &str,
    lookup: impl Fn(&str) -> Option<String>,
) -> Option<PathBuf> {
    let raw = registry.profile_image_path(sid)?;
    let expanded = expand_env_vars(raw.trim(), lookup);
    if expanded.is_empty() {
        None
    } else {
        Some(PathBuf::from(expanded))
    }
}

/// Themes cache folder inside a profile (pure path shape).
pub fn themes_dir(profile_path: &Path) -> PathBuf {
    profile_path
        .join("AppData")
        .join("Roaming")
        .join("Microsoft")
        .join("Windows")
        .join("Themes")
}

/// Overwrite Explorer's rendered cache + clear per-resolution
/// copies. Best effort: the registry is authoritative, so failure
/// only logs (Python parity).
pub fn replace_transcoded_cache(image: &Path, profile_path: &Path, log: &Logger) -> bool {
    let themes = themes_dir(profile_path);
    let result = (|| -> std::io::Result<()> {
        std::fs::create_dir_all(&themes)?;
        let tmp = themes.join("TranscodedWallpaper.tmp");
        std::fs::copy(image, &tmp)?;
        // os.replace parity: rename over the destination. On Windows
        // rename fails if the target exists, so remove first there;
        // the tiny gap is pre-logon (Explorer not running yet).
        let target = themes.join("TranscodedWallpaper");
        #[cfg(windows)]
        {
            let _ = std::fs::remove_file(&target);
        }
        std::fs::rename(&tmp, &target)?;
        let cached = themes.join("CachedFiles");
        if cached.is_dir() {
            if let Ok(entries) = std::fs::read_dir(&cached) {
                for entry in entries.flatten() {
                    if entry.path().is_file() {
                        let _ = std::fs::remove_file(entry.path());
                    }
                }
            }
        }
        Ok(())
    })();
    match result {
        Ok(()) => {
            log.info(&format!(
                "Preapply: TranscodedWallpaper cache refreshed in {}",
                themes.display()
            ));
            true
        }
        Err(e) => {
            log.warning(&format!(
                "Preapply: could not refresh TranscodedWallpaper cache in {}: {e}",
                themes.display()
            ));
            false
        }
    }
}

/// RAII hive unload: whatever path `set_wallpaper_prelogon` takes
/// (success, registry error, panic in a trait impl), a hive we
/// loaded is unloaded. Declared before the root so the root handle
/// drops first (unload with an open handle fails on Windows).
struct LoadedHiveGuard<'a> {
    registry: &'a dyn RegistryHive,
    name: Option<String>,
    log: &'a Logger,
}

impl Drop for LoadedHiveGuard<'_> {
    fn drop(&mut self) {
        if let Some(name) = self.name.take() {
            match self.registry.unload_hive(&name) {
                Ok(()) => self.log.info(&format!("Preapply: hive {name} unloaded.")),
                Err(e) => self
                    .log
                    .warning(&format!("Preapply: could not unload hive {name}: {e}")),
            }
        }
    }
}

/// Write `Control Panel\Desktop` values under an open hive root.
/// Existing style (fill/fit/...) is preserved; only missing values
/// get the fill default. Settings history is best-effort cosmetic.
fn write_wallpaper_values(
    root: &dyn HiveRoot,
    image_path: &Path,
    log: &Logger,
) -> Result<(), String> {
    let image = image_path.to_string_lossy().into_owned();
    root.set_string("Control Panel\\Desktop", "Wallpaper", &image)?;
    for (name, default) in [("WallpaperStyle", "10"), ("TileWallpaper", "0")] {
        if root.get_string("Control Panel\\Desktop", name).is_none() {
            root.set_string("Control Panel\\Desktop", name, default)?;
            log.info(&format!(
                "Preapply: {name} was missing, set default {default}."
            ));
        }
    }
    if let Err(e) = root.set_string(
        "Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\Wallpapers",
        "BackgroundHistoryPath0",
        &image,
    ) {
        log.warning(&format!(
            "Preapply: BackgroundHistoryPath0 not set (cosmetic): {e}"
        ));
    }
    Ok(())
}

/// Point the target user's desktop at `image` before sign-in.
/// `false` on any registry failure (logon fallback then applies
/// visibly; the queue item is re-queued by `apply_next`).
pub fn set_wallpaper_prelogon(
    image: &Path,
    sid: &str,
    profile_path: &Path,
    registry: &dyn RegistryHive,
    log: &Logger,
) -> bool {
    let absolute = std::path::absolute(image).unwrap_or_else(|_| image.to_path_buf());
    // Guard first (drops last): root handle must close before unload.
    let mut guard = LoadedHiveGuard {
        registry,
        name: None,
        log,
    };
    let root: Box<dyn HiveRoot> = match registry.open_user_hive(sid) {
        Ok(root) => {
            log.info(&format!(
                "Preapply: profile hive already loaded (HKU\\{sid})."
            ));
            root
        }
        Err(open_err) => {
            let ntuser = profile_path.join("NTUSER.DAT");
            if !ntuser.exists() {
                log.error(&format!(
                    "Preapply: {} not found (HKU\\{sid} not loaded: {open_err}); \
                     leaving it to the logon apply.",
                    ntuser.display()
                ));
                return false;
            }
            let loaded_name = format!("PinterestWallpaper-RS-{}", std::process::id());
            match registry.load_hive(&loaded_name, &ntuser) {
                Ok(root) => {
                    log.info(&format!("Preapply: loaded hive {}.", ntuser.display()));
                    guard.name = Some(loaded_name);
                    root
                }
                Err(e) => {
                    log.error(&format!(
                        "Preapply: could not load hive {}: {e}",
                        ntuser.display()
                    ));
                    return false;
                }
            }
        }
    };

    let written = write_wallpaper_values(root.as_ref(), &absolute, log).and_then(|()| root.flush());
    // Close the root, then unload (guard drop), before touching the
    // cache - Python order; cache stays untouched on registry failure.
    drop(root);
    drop(guard);
    if let Err(e) = written {
        log.error(&format!(
            "Preapply: registry write failed for {}: {e}",
            absolute.display()
        ));
        return false;
    }
    replace_transcoded_cache(&absolute, profile_path, log);
    log.info(&format!(
        "Preapply: wallpaper pre-set for sign-in: {}",
        absolute.display()
    ));
    true
}

/// Files the SYSTEM task writes in `data\` must stay writable by
/// the user's own tasks: inheritable Modify for the user SID.
/// Best effort; failure only logs (Python parity, section-4 child
/// rules via the runner).
pub fn grant_user_modify(paths: &AppPaths, sid: &str, runner: &dyn CommandRunner, log: &Logger) {
    if sid.trim().is_empty() {
        return;
    }
    let spec = ChildSpec::new(
        "icacls.exe",
        vec![
            paths.data_dir().to_string_lossy().into_owned(),
            "/grant".into(),
            format!("*{sid}:(OI)(CI)M"),
            "/T".into(),
            "/Q".into(),
        ],
        Duration::from_secs(30),
    );
    let outcome = run_logged(runner, &spec, log, "Preapply icacls grant");
    if !outcome.success() {
        log.warning("Preapply: icacls grant failed; user tasks may not be able to write data\\.");
    }
}

// ---------------------------------------------------------------------------
// Decision logic (Python preapply_next parity)
// ---------------------------------------------------------------------------

/// Boot-task entry: if a change is due and the user is not signed
/// in, pre-set the next wallpaper. Every skip leaves the queue
/// untouched; the logon `--apply` is the fallback and no-ops after
/// a successful preapply because the interval timer was reset.
pub fn preapply_next(
    paths: &AppPaths,
    cfg: &Config,
    request: &PreapplyRequest,
    deps: &PreapplyDeps,
    now: DateTime<FixedOffset>,
    log: &Logger,
) -> PreapplyOutcome {
    log.info(&format!(
        "Preapply: starting for user {} (SID {}).",
        request.user_name, request.user_sid
    ));
    if is_paused(paths) {
        log.info("Preapply: rotation paused; not changing wallpaper.");
        return PreapplyOutcome::Paused;
    }
    if let Some(eligible) = next_eligible_at(cfg, last_changed_at(paths, now), now) {
        log.info(&format!(
            "Preapply: minimum interval not reached (eligible {eligible}); \
             keeping current wallpaper."
        ));
        return PreapplyOutcome::IntervalNotDue {
            eligible_at: eligible.to_rfc3339_opts(chrono::SecondsFormat::Secs, false),
        };
    }
    match deps.session.signed_in(&request.user_name) {
        Some(true) => {
            log.info(&format!(
                "Preapply: user {} already signed in; leaving it to the \
                 logon apply so nothing changes in front of them.",
                request.user_name
            ));
            return PreapplyOutcome::SignedIn;
        }
        None => {
            log.warning(&format!(
                "Preapply: sign-in state for {} unknown; doing nothing \
                 (never change a wallpaper visibly).",
                request.user_name
            ));
            return PreapplyOutcome::UnknownSession;
        }
        Some(false) => {
            log.info("Preapply: user not signed in; safe to pre-set.");
        }
    }
    let profile_path = match &request.profile_path {
        Some(path) => Some(path.clone()),
        None => deps.profile_resolver.profile_path(&request.user_sid),
    };
    let Some(profile_path) = profile_path else {
        log.error(&format!(
            "Preapply: no profile path for SID {}; leaving it to the logon apply.",
            request.user_sid
        ));
        return PreapplyOutcome::NoProfilePath;
    };
    log.info(&format!(
        "Preapply: profile path {}.",
        profile_path.display()
    ));

    // Adapt the prelogon setter to apply_next's WallpaperSetter so
    // queue/history/delete-used/interval-reset behave exactly like
    // a logon apply (including re-queue on setter failure).
    let setter = |image: &Path| {
        deps.setter
            .set_prelogon(image, &request.user_sid, &profile_path)
    };
    let outcome = apply_next(
        paths,
        cfg,
        &setter as &dyn WallpaperSetter,
        ApplyOptions::startup(),
        now,
    );
    let mapped = match outcome {
        ApplyOutcome::Changed { file, id } => {
            log.info(&format!(
                "Preapply: wallpaper changed to {file} ({id}) before sign-in."
            ));
            grant_user_modify(paths, &request.user_sid, deps.runner, log);
            PreapplyOutcome::Changed { file, id }
        }
        ApplyOutcome::Paused => PreapplyOutcome::Paused,
        ApplyOutcome::IntervalNotDue { eligible_at } => {
            PreapplyOutcome::IntervalNotDue { eligible_at }
        }
        ApplyOutcome::QueueEmpty => {
            log.warning("Preapply: queue empty, current wallpaper kept.");
            PreapplyOutcome::QueueEmpty
        }
        ApplyOutcome::SetterFailed => {
            log.error("Preapply: could not pre-set wallpaper; item re-queued for logon apply.");
            PreapplyOutcome::SetterFailed
        }
        ApplyOutcome::LockFailed => {
            log.warning("Preapply: could not take the file lock, skipping.");
            PreapplyOutcome::LockFailed
        }
    };
    log.info(&format!("Preapply: finished ({mapped:?})."));
    mapped
}

// ---------------------------------------------------------------------------
// SYSTEM task XML + elevated registration (UAC-decline graceful)
// ---------------------------------------------------------------------------

/// Kernel-Power Event 107 subscription (Fast Startup resume),
/// Python install.ps1 parity.
pub const KERNEL_POWER_107_SUBSCRIPTION: &str = "<QueryList><Query Id=\"0\" Path=\"System\">\
<Select Path=\"System\">*[System[Provider[@Name='Microsoft-Windows-Kernel-Power'] \
and (EventID=107)]]</Select></Query></QueryList>";

/// Preapply task XML: SYSTEM principal, AtStartup + Kernel-Power
/// 107 event trigger, 5-minute limit, IgnoreNew. Arguments carry
/// the target user identity resolved at registration time.
pub fn preapply_task_xml(spec: &RegistrationSpec) -> String {
    let arguments = format!(
        "--preapply --user-sid {} --user-name {} --profile-path {}",
        quote_argument(&spec.user_sid),
        quote_argument(&spec.user_id),
        quote_argument(&spec.profile_path.to_string_lossy())
    );
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-16\"?>\n\
         <Task version=\"1.2\" xmlns=\"http://schemas.microsoft.com/windows/2004/02/mit/task\">\n\
         \x20 <RegistrationInfo>\n\
         \x20   <Description>{}</Description>\n\
         \x20 </RegistrationInfo>\n\
         \x20 <Triggers>\n\
         \x20   <BootTrigger>\n\
         \x20     <Enabled>true</Enabled>\n\
         \x20   </BootTrigger>\n\
         \x20   <EventTrigger>\n\
         \x20     <Enabled>true</Enabled>\n\
         \x20     <Subscription>{}</Subscription>\n\
         \x20   </EventTrigger>\n\
         \x20 </Triggers>\n\
         \x20 <Principals>\n\
         \x20   <Principal id=\"Author\">\n\
         \x20     <UserId>S-1-5-18</UserId>\n\
         \x20     <LogonType>ServiceAccount</LogonType>\n\
         \x20     <RunLevel>HighestAvailable</RunLevel>\n\
         \x20   </Principal>\n\
         \x20 </Principals>\n\
         {}\
         \x20 <Actions Context=\"Author\">\n\
         \x20   <Exec>\n\
         \x20     <Command>{}</Command>\n\
         \x20     <Arguments>{}</Arguments>\n\
         \x20     <WorkingDirectory>{}</WorkingDirectory>\n\
         \x20   </Exec>\n\
         \x20 </Actions>\n\
         </Task>\n",
        xml_escape(
            "Before logon (SYSTEM): pre-set the next queued wallpaper if the minimum \
             change interval passed, so it is already on the desktop at sign-in. \
             Does nothing while the user is signed in. (Rust test build, -RS)"
        ),
        xml_escape(KERNEL_POWER_107_SUBSCRIPTION),
        settings_xml("PT5M", false),
        xml_escape(&spec.exe_path.to_string_lossy()),
        xml_escape(&arguments),
        xml_escape(&spec.working_dir.to_string_lossy()),
    )
}

/// Result of launching this exe elevated (UAC `runas`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ElevationOutcome {
    /// Elevated helper ran and exited with this code.
    Completed(Option<i32>),
    /// User declined the UAC prompt (ERROR_CANCELLED).
    Declined,
    /// Launch/wait failure (not a decline).
    Failed(String),
}

/// Elevation boundary (win crate: ShellExecuteExW `runas` + wait
/// with timeout; tests fake decline/success/failure).
pub trait ElevationLauncher {
    fn is_elevated(&self) -> bool;
    fn run_elevated(&self, exe: &Path, args: &[String]) -> ElevationOutcome;
}

const PREAPPLY_OFF_DECLINED: &str = "pre-logon change is OFF (admin approval declined); \
    the wallpaper will change just after logon instead. Re-run --register-tasks \
    and approve the Windows prompt to turn pre-logon on";
const PREAPPLY_OFF_FAILED: &str = "pre-logon change is OFF (SYSTEM task could not be \
    created); the wallpaper will change just after logon instead";

/// Register the SYSTEM preapply task, elevating once if needed.
/// Declining/failing degrades gracefully: the entry is `ok` with a
/// clear OFF detail and the logon Apply task remains the fallback
/// (Python installer parity). Only a missing identity is a hard
/// failure entry (still non-fatal to the user tasks).
pub fn register_preapply_task(
    paths: &AppPaths,
    deps: &RegistrationDeps,
    elevation: &dyn ElevationLauncher,
    log: &Logger,
) -> EntryResult {
    let spec = &deps.spec;
    if spec.user_sid.trim().is_empty() || spec.profile_path.as_os_str().is_empty() {
        log.warning(
            "Preapply task not registered: user SID/profile unknown; \
             pre-logon change is OFF, logon apply remains.",
        );
        return EntryResult {
            name: names::TASK_PREAPPLY.to_string(),
            ok: true,
            detail: PREAPPLY_OFF_FAILED.to_string(),
        };
    }
    if elevation.is_elevated() {
        log.info("Registering SYSTEM preapply task directly (already elevated).");
        return register_preapply_task_direct(paths, deps, log);
    }
    log.info(
        "One Windows permission prompt (UAC) will appear to create the \
         pre-logon boot task. Declining is OK.",
    );
    let args = vec![
        "--register-preapply-task".to_string(),
        "--user-sid".to_string(),
        spec.user_sid.clone(),
        "--user-name".to_string(),
        spec.user_id.clone(),
        "--profile-path".to_string(),
        spec.profile_path.to_string_lossy().into_owned(),
    ];
    match elevation.run_elevated(&spec.exe_path, &args) {
        ElevationOutcome::Completed(Some(0)) => EntryResult {
            name: names::TASK_PREAPPLY.to_string(),
            ok: true,
            detail: "pre-logon change is ON (SYSTEM boot task registered)".to_string(),
        },
        ElevationOutcome::Declined => {
            log.warning(&format!("UAC declined: {PREAPPLY_OFF_DECLINED}"));
            EntryResult {
                name: names::TASK_PREAPPLY.to_string(),
                ok: true,
                detail: PREAPPLY_OFF_DECLINED.to_string(),
            }
        }
        ElevationOutcome::Completed(code) => {
            log.error(&format!(
                "Elevated preapply registration exited {code:?}: {PREAPPLY_OFF_FAILED}"
            ));
            EntryResult {
                name: names::TASK_PREAPPLY.to_string(),
                ok: true,
                detail: PREAPPLY_OFF_FAILED.to_string(),
            }
        }
        ElevationOutcome::Failed(e) => {
            log.error(&format!(
                "Elevated preapply registration failed: {e}: {PREAPPLY_OFF_FAILED}"
            ));
            EntryResult {
                name: names::TASK_PREAPPLY.to_string(),
                ok: true,
                detail: PREAPPLY_OFF_FAILED.to_string(),
            }
        }
    }
}

/// Elevated helper body (`--register-preapply-task`, run as admin):
/// create the SYSTEM task + grant the user Modify on `data\`
/// (Python `-ElevatedPreapply` parity).
pub fn register_preapply_task_direct(
    paths: &AppPaths,
    deps: &RegistrationDeps,
    log: &Logger,
) -> EntryResult {
    let entry = create_task_from_xml(
        paths,
        &deps.spec,
        deps.runner,
        log,
        names::TASK_PREAPPLY,
        &preapply_task_xml(&deps.spec),
    );
    if entry.ok {
        grant_user_modify(paths, &deps.spec.user_sid, deps.runner, log);
        EntryResult {
            name: entry.name,
            ok: true,
            detail: "pre-logon change is ON (SYSTEM boot task registered)".to_string(),
        }
    } else {
        entry
    }
}

/// Remove the SYSTEM preapply task, elevating once if the plain
/// delete is denied. Unlike registration, a declined removal is a
/// real failure entry: the task may still pre-set wallpapers, and
/// the user must be told plainly (Python uninstaller parity).
pub fn unregister_preapply_task(
    deps: &RegistrationDeps,
    elevation: &dyn ElevationLauncher,
    log: &Logger,
) -> EntryResult {
    let first = delete_task(&deps.spec, deps.runner, log, names::TASK_PREAPPLY);
    if first.ok {
        return first;
    }
    if elevation.is_elevated() {
        return first;
    }
    log.info(
        "One Windows permission prompt (UAC) will appear to remove \
         the pre-logon boot task.",
    );
    match elevation.run_elevated(
        &deps.spec.exe_path,
        &["--unregister-preapply-task".to_string()],
    ) {
        ElevationOutcome::Completed(Some(0)) => EntryResult {
            name: names::TASK_PREAPPLY.to_string(),
            ok: true,
            detail: "scheduled task removed (elevated)".to_string(),
        },
        ElevationOutcome::Declined => {
            log.error(
                "UAC declined: pre-logon boot task could NOT be removed; \
                 it may still pre-set a wallpaper at boot.",
            );
            EntryResult {
                name: names::TASK_PREAPPLY.to_string(),
                ok: false,
                detail: "could NOT be removed without admin approval; it may still \
                         pre-set a wallpaper at boot. Re-run --unregister-tasks and \
                         approve the Windows prompt, or delete the task in Task \
                         Scheduler as administrator"
                    .to_string(),
            }
        }
        ElevationOutcome::Completed(code) => EntryResult {
            name: names::TASK_PREAPPLY.to_string(),
            ok: false,
            detail: format!("elevated removal exited {code:?}; task may still exist"),
        },
        ElevationOutcome::Failed(e) => EntryResult {
            name: names::TASK_PREAPPLY.to_string(),
            ok: false,
            detail: format!("elevated removal failed: {e}; task may still exist"),
        },
    }
}

#[cfg(test)]
mod tests;
