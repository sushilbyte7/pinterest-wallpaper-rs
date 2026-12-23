//! Scheduled-task + Startup-shortcut registration (plan 1.6 items
//! 42/43/45, Step 7): `--register-tasks` / `--unregister-tasks`
//! self-registration via `schtasks.exe /Create /XML` child processes
//! (section-4 rules: stdin closed, timeout, exit code checked,
//! logged). The SYSTEM pre-logon task (item 44) is Step 8
//! (`crate::preapply` + elevated helper); this module owns the two
//! per-user tasks and the tray shortcut.
//!
//! Isolation (non-negotiable while the Python app still runs): every
//! name comes from `crate::names` and carries the `-RS` suffix.
//! Unregister refuses any name that is not one of ours, so this code
//! can never delete the Python app's tasks/shortcut. Removing the
//! Python entries is a Step-10 migration decision that needs the
//! user's explicit go-ahead first - see
//! [`python_cleanup_candidates`], which is a pure, tested list and
//! is deliberately NOT wired to any CLI mode or default path.

use crate::child::{run_logged, ChildSpec, CommandRunner, DEFAULT_CHILD_TIMEOUT};
use crate::log::Logger;
use crate::names;
use crate::paths::AppPaths;
use std::path::{Path, PathBuf};

/// Everything registration needs, resolved by the app layer
/// (current exe, current user identity, Startup folder).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistrationSpec {
    /// Absolute path of this exe (task action + shortcut target).
    pub exe_path: PathBuf,
    /// Working directory for tasks/shortcut (the base folder holding
    /// config.json/data/Favorites, Python parity).
    pub working_dir: PathBuf,
    /// `DOMAIN\user` (or bare username) for the interactive
    /// principal + logon trigger.
    pub user_id: String,
    /// User SID (Step 8 preapply task argument; may be empty until
    /// the win identity lookup fills it).
    pub user_sid: String,
    /// User profile folder (Step 8 preapply task argument).
    pub profile_path: PathBuf,
    /// Per-user Startup folder; `None` = could not resolve, the
    /// shortcut entry then reports a graceful failure.
    pub startup_dir: Option<PathBuf>,
    /// Shortcut icon (`.ico` next to the exe when present, else the
    /// exe's own embedded icon).
    pub icon_path: Option<PathBuf>,
    /// `schtasks.exe` (absolute System32 path when resolvable).
    pub schtasks_path: String,
}

/// Absolute `schtasks.exe` from `%SystemRoot%` when known, else the
/// bare name (System32 is on PATH, including for SYSTEM). Pure.
pub fn schtasks_path_from_system_root(system_root: Option<&str>) -> String {
    match system_root.map(str::trim).filter(|s| !s.is_empty()) {
        Some(root) => format!("{}\\System32\\schtasks.exe", root.trim_end_matches('\\')),
        None => "schtasks.exe".to_string(),
    }
}

/// Per-user Startup folder from `%APPDATA%` (Python install.ps1
/// fallback parity; the win crate tries the known-folder API first).
pub fn startup_dir_from_appdata(appdata: &Path) -> PathBuf {
    appdata
        .join("Microsoft")
        .join("Windows")
        .join("Start Menu")
        .join("Programs")
        .join("Startup")
}

/// Pure shortcut description; the win crate turns it into a real
/// `.lnk` via COM `IShellLinkW`. No desktop shortcut is ever
/// created (plan 1.6 item 45).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShortcutSpec {
    pub link_path: PathBuf,
    pub target: PathBuf,
    pub arguments: String,
    pub working_dir: PathBuf,
    pub description: String,
    pub icon_path: Option<PathBuf>,
    pub icon_index: i32,
}

pub fn tray_shortcut_spec(spec: &RegistrationSpec) -> Option<ShortcutSpec> {
    let startup = spec.startup_dir.as_ref()?;
    Some(ShortcutSpec {
        link_path: startup.join(format!("{}.lnk", names::TRAY_SHORTCUT)),
        target: spec.exe_path.clone(),
        arguments: String::new(), // no args = tray mode
        working_dir: spec.working_dir.clone(),
        description: "Pinterest Wallpaper RS tray icon".to_string(),
        icon_path: spec
            .icon_path
            .clone()
            .or_else(|| Some(spec.exe_path.clone())),
        icon_index: 0,
    })
}

/// Creates/removes the `.lnk`. Windows: COM in the win crate.
/// Tests: a fake recording the spec (the spec itself is the
/// contract; `.lnk` bytes only exist on Windows).
pub trait ShortcutWriter {
    fn create(&self, spec: &ShortcutSpec) -> Result<(), String>;
    /// Remove a shortcut file; `Ok(false)` = already absent.
    /// Default is a plain file delete (platform-independent).
    fn remove(&self, link_path: &Path) -> Result<bool, String> {
        match std::fs::remove_file(link_path) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(format!("could not remove {}: {e}", link_path.display())),
        }
    }
}

/// One registration entry's result (task or shortcut).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntryResult {
    pub name: String,
    pub ok: bool,
    pub detail: String,
}

impl EntryResult {
    fn ok(name: &str, detail: impl Into<String>) -> Self {
        Self {
            name: name.to_string(),
            ok: true,
            detail: detail.into(),
        }
    }
    fn failed(name: &str, detail: impl Into<String>) -> Self {
        Self {
            name: name.to_string(),
            ok: false,
            detail: detail.into(),
        }
    }
    pub fn line(&self) -> String {
        let mark = if self.ok { "OK" } else { "FAILED" };
        format!("[{mark}] {} - {}", self.name, self.detail)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RegisterReport {
    pub entries: Vec<EntryResult>,
}

impl RegisterReport {
    pub fn all_ok(&self) -> bool {
        self.entries.iter().all(|e| e.ok)
    }
    pub fn lines(&self) -> Vec<String> {
        self.entries.iter().map(|e| e.line()).collect()
    }
    pub fn push(&mut self, entry: EntryResult) {
        self.entries.push(entry);
    }
}

/// Injected registration dependencies for the CLI runner.
pub struct RegistrationDeps<'a> {
    pub runner: &'a dyn CommandRunner,
    pub shortcut: &'a dyn ShortcutWriter,
    pub spec: RegistrationSpec,
}

// ---------------------------------------------------------------------------
// Task XML generation (pure; snapshot-tested)
// ---------------------------------------------------------------------------

pub fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// Quote one argument for a task `<Arguments>` string (Windows
/// command-line rules for the simple cases we emit: paths and
/// `DOMAIN\user` names; embedded quotes are backslash-escaped).
pub fn quote_argument(arg: &str) -> String {
    if arg.is_empty() || arg.chars().any(|c| c.is_whitespace() || c == '"') {
        format!("\"{}\"", arg.replace('"', "\\\""))
    } else {
        arg.to_string()
    }
}

/// `schtasks /XML` expects UTF-16LE (the declaration says so);
/// writing UTF-8 bytes under a UTF-16 declaration is the classic
/// silent-failure trap, so encoding is explicit and tested.
pub fn encode_task_xml_utf16le(xml: &str) -> Vec<u8> {
    let mut bytes = vec![0xFF, 0xFE]; // BOM
    for unit in xml.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes
}

pub(crate) fn settings_xml(execution_limit: &str, start_when_available: bool) -> String {
    // Python install.ps1 parity: AllowStartIfOnBatteries,
    // DontStopIfGoingOnBatteries, StartWhenAvailable (user tasks),
    // ExecutionTimeLimit, MultipleInstances IgnoreNew (preapply).
    format!(
        "  <Settings>\n\
         \x20   <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>\n\
         \x20   <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>\n\
         \x20   <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>\n\
         \x20   <AllowHardTerminate>true</AllowHardTerminate>\n\
         \x20   <StartWhenAvailable>{}</StartWhenAvailable>\n\
         \x20   <RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable>\n\
         \x20   <IdleSettings>\n\
         \x20     <StopOnIdleEnd>true</StopOnIdleEnd>\n\
         \x20     <RestartOnIdle>false</RestartOnIdle>\n\
         \x20   </IdleSettings>\n\
         \x20   <AllowStartOnDemand>true</AllowStartOnDemand>\n\
         \x20   <Enabled>true</Enabled>\n\
         \x20   <Hidden>false</Hidden>\n\
         \x20   <RunOnlyIfIdle>false</RunOnlyIfIdle>\n\
         \x20   <WakeToRun>false</WakeToRun>\n\
         \x20   <ExecutionTimeLimit>{execution_limit}</ExecutionTimeLimit>\n\
         \x20   <Priority>7</Priority>\n\
         \x20 </Settings>\n",
        if start_when_available {
            "true"
        } else {
            "false"
        }
    )
}

fn user_task_xml(
    spec: &RegistrationSpec,
    description: &str,
    trigger_xml: &str,
    arguments: &str,
) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-16\"?>\n\
         <Task version=\"1.2\" xmlns=\"http://schemas.microsoft.com/windows/2004/02/mit/task\">\n\
         \x20 <RegistrationInfo>\n\
         \x20   <Description>{}</Description>\n\
         \x20 </RegistrationInfo>\n\
         \x20 <Triggers>\n\
         {trigger_xml}\
         \x20 </Triggers>\n\
         \x20 <Principals>\n\
         \x20   <Principal id=\"Author\">\n\
         \x20     <UserId>{}</UserId>\n\
         \x20     <LogonType>InteractiveToken</LogonType>\n\
         \x20     <RunLevel>LeastPrivilege</RunLevel>\n\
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
        xml_escape(description),
        xml_escape(&spec.user_id),
        settings_xml("PT10M", true),
        xml_escape(&spec.exe_path.to_string_lossy()),
        xml_escape(arguments),
        xml_escape(&spec.working_dir.to_string_lossy()),
    )
}

/// Apply task (plan 1.6 item 42): at logon, interactive principal,
/// `--apply` (interval-gated, idempotent fallback for preapply).
pub fn apply_task_xml(spec: &RegistrationSpec) -> String {
    let trigger = format!(
        "    <LogonTrigger>\n\
         \x20     <Enabled>true</Enabled>\n\
         \x20     <UserId>{}</UserId>\n\
         \x20   </LogonTrigger>\n",
        xml_escape(&spec.user_id)
    );
    user_task_xml(
        spec,
        "At logon only: set next queued wallpaper if the minimum change interval passed (offline, from local queue). Never changes while the PC is on. (Rust test build, -RS)",
        &trigger,
        "--apply",
    )
}

/// Refill task (plan 1.6 item 43): 2 min after logon, then every
/// 4 hours (repetition duration 3650 days, Python parity).
pub fn refill_task_xml(spec: &RegistrationSpec) -> String {
    let trigger = format!(
        "    <LogonTrigger>\n\
         \x20     <Enabled>true</Enabled>\n\
         \x20     <Repetition>\n\
         \x20       <Interval>PT4H</Interval>\n\
         \x20       <Duration>P3650D</Duration>\n\
         \x20       <StopAtDurationEnd>false</StopAtDurationEnd>\n\
         \x20     </Repetition>\n\
         \x20     <Delay>PT2M</Delay>\n\
         \x20     <UserId>{}</UserId>\n\
         \x20   </LogonTrigger>\n",
        xml_escape(&spec.user_id)
    );
    user_task_xml(
        spec,
        "Top up wallpaper queue from the curated feed and send queued feedback in background. Never changes the wallpaper. (Rust test build, -RS)",
        &trigger,
        "--refill",
    )
}

// ---------------------------------------------------------------------------
// Register / unregister (idempotent, graceful, -RS names only)
// ---------------------------------------------------------------------------

/// The only task names this build may create or delete.
pub fn is_rs_task_name(name: &str) -> bool {
    [names::TASK_APPLY, names::TASK_REFILL, names::TASK_PREAPPLY].contains(&name)
}

fn schtasks_spec(spec: &RegistrationSpec, args: Vec<String>) -> ChildSpec {
    ChildSpec::new(spec.schtasks_path.clone(), args, DEFAULT_CHILD_TIMEOUT)
}

/// Create/replace one task from generated XML (`/F` = idempotent
/// re-registration, Python `Register-ScheduledTask -Force` parity).
/// The XML file is kept under `data/tasks/` for diagnosis.
pub fn create_task_from_xml(
    paths: &AppPaths,
    spec: &RegistrationSpec,
    runner: &dyn CommandRunner,
    log: &Logger,
    task_name: &str,
    xml: &str,
) -> EntryResult {
    if !is_rs_task_name(task_name) {
        // Defense in depth: never touch a non-RS (e.g. Python) task.
        log.error(&format!(
            "Refusing to create non-RS task '{task_name}' (isolation rule)."
        ));
        return EntryResult::failed(task_name, "refused: not an -RS task name");
    }
    let xml_dir = paths.data_dir().join("tasks");
    if let Err(e) = std::fs::create_dir_all(&xml_dir) {
        return EntryResult::failed(
            task_name,
            format!("could not create {}: {e}", xml_dir.display()),
        );
    }
    let xml_path = xml_dir.join(format!("{task_name}.xml"));
    if let Err(e) = std::fs::write(&xml_path, encode_task_xml_utf16le(xml)) {
        return EntryResult::failed(
            task_name,
            format!("could not write {}: {e}", xml_path.display()),
        );
    }
    let outcome = run_logged(
        runner,
        &schtasks_spec(
            spec,
            vec![
                "/Create".into(),
                "/TN".into(),
                task_name.into(),
                "/XML".into(),
                xml_path.to_string_lossy().into_owned(),
                "/F".into(),
            ],
        ),
        log,
        &format!("Register {task_name}"),
    );
    if outcome.success() {
        EntryResult::ok(task_name, "scheduled task registered")
    } else {
        EntryResult::failed(
            task_name,
            format!(
                "schtasks {}: {}",
                outcome.describe(),
                first_line(&outcome.output_text())
            ),
        )
    }
}

/// Classify a `schtasks /Delete` outcome: already-absent is success
/// (idempotent unregister), anything else non-zero is a failure.
/// Pure, for tests.
pub fn delete_outcome_is_success(exit_ok: bool, output: &str) -> bool {
    if exit_ok {
        return true;
    }
    let lower = output.to_lowercase();
    lower.contains("cannot find")
        || lower.contains("does not exist")
        || lower.contains("the system cannot find the file specified")
}

/// Delete one -RS task. Refuses non-RS names outright.
pub fn delete_task(
    spec: &RegistrationSpec,
    runner: &dyn CommandRunner,
    log: &Logger,
    task_name: &str,
) -> EntryResult {
    if !is_rs_task_name(task_name) {
        log.error(&format!(
            "Refusing to delete non-RS task '{task_name}' (isolation rule)."
        ));
        return EntryResult::failed(task_name, "refused: not an -RS task name");
    }
    let outcome = run_logged(
        runner,
        &schtasks_spec(
            spec,
            vec![
                "/Delete".into(),
                "/TN".into(),
                task_name.into(),
                "/F".into(),
            ],
        ),
        log,
        &format!("Unregister {task_name}"),
    );
    if delete_outcome_is_success(outcome.success(), &outcome.output_text()) {
        let detail = if outcome.success() {
            "scheduled task removed"
        } else {
            "already absent"
        };
        EntryResult::ok(task_name, detail)
    } else {
        EntryResult::failed(
            task_name,
            format!(
                "schtasks {}: {}",
                outcome.describe(),
                first_line(&outcome.output_text())
            ),
        )
    }
}

fn first_line(text: &str) -> String {
    text.lines().next().unwrap_or("").trim().to_string()
}

/// Register Apply + Refill + Startup shortcut. Every entry is
/// attempted even if an earlier one fails (graceful degradation,
/// clear per-entry report - never a silent half-install).
pub fn register_user_tasks(
    paths: &AppPaths,
    deps: &RegistrationDeps,
    log: &Logger,
) -> RegisterReport {
    let mut report = RegisterReport::default();
    report.push(create_task_from_xml(
        paths,
        &deps.spec,
        deps.runner,
        log,
        names::TASK_APPLY,
        &apply_task_xml(&deps.spec),
    ));
    report.push(create_task_from_xml(
        paths,
        &deps.spec,
        deps.runner,
        log,
        names::TASK_REFILL,
        &refill_task_xml(&deps.spec),
    ));
    match tray_shortcut_spec(&deps.spec) {
        Some(shortcut) => match deps.shortcut.create(&shortcut) {
            Ok(()) => {
                log.info(&format!(
                    "Startup shortcut created: {}",
                    shortcut.link_path.display()
                ));
                report.push(EntryResult::ok(
                    names::TRAY_SHORTCUT,
                    format!(
                        "Startup shortcut created ({})",
                        shortcut.link_path.display()
                    ),
                ));
            }
            Err(e) => {
                log.error(&format!("Startup shortcut failed: {e}"));
                report.push(EntryResult::failed(
                    names::TRAY_SHORTCUT,
                    format!("could not create Startup shortcut: {e}"),
                ));
            }
        },
        None => {
            log.warning("Startup folder not resolved; tray autostart not set up.");
            report.push(EntryResult::failed(
                names::TRAY_SHORTCUT,
                "Startup folder not found; tray will not autostart",
            ));
        }
    }
    report
}

/// Remove Apply + Refill + Startup shortcut (only -RS entries).
/// Favorites/data/config are never touched.
pub fn unregister_user_tasks(deps: &RegistrationDeps, log: &Logger) -> RegisterReport {
    let mut report = RegisterReport::default();
    report.push(delete_task(&deps.spec, deps.runner, log, names::TASK_APPLY));
    report.push(delete_task(
        &deps.spec,
        deps.runner,
        log,
        names::TASK_REFILL,
    ));
    match tray_shortcut_spec(&deps.spec) {
        Some(shortcut) => match deps.shortcut.remove(&shortcut.link_path) {
            Ok(true) => report.push(EntryResult::ok(
                names::TRAY_SHORTCUT,
                "Startup shortcut removed",
            )),
            Ok(false) => report.push(EntryResult::ok(names::TRAY_SHORTCUT, "already absent")),
            Err(e) => report.push(EntryResult::failed(names::TRAY_SHORTCUT, e)),
        },
        None => report.push(EntryResult::ok(
            names::TRAY_SHORTCUT,
            "Startup folder not resolved; nothing to remove",
        )),
    }
    report
}

// ---------------------------------------------------------------------------
// Python migration cleanup: PURE LIST ONLY, ask-first, never a default
// ---------------------------------------------------------------------------

/// A Python-app OS entry that Step-10 migration *would* remove.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacyEntry {
    pub kind: &'static str, // "scheduled task" | "startup shortcut"
    pub name: &'static str,
}

/// Python entries eligible for cleanup at migration (Step 10).
///
/// **Ask-first rule:** this is a pure function returning a list for
/// display/confirmation. It is NOT called by `--register-tasks`,
/// `--unregister-tasks`, or any default path, and no code in this
/// build deletes these entries. Cleanup may only be implemented
/// behind an explicit future opt-in (user approves migration, Rust
/// tray verified running first - plan section 2/Step 10), which is
/// why `explicit_opt_in == false` (the only value any current
/// caller could pass) returns an empty plan.
pub fn python_cleanup_candidates(explicit_opt_in: bool) -> Vec<LegacyEntry> {
    if !explicit_opt_in {
        return Vec::new();
    }
    vec![
        LegacyEntry {
            kind: "scheduled task",
            name: "PinterestWallpaper-Apply",
        },
        LegacyEntry {
            kind: "scheduled task",
            name: "PinterestWallpaper-Refill",
        },
        LegacyEntry {
            kind: "scheduled task",
            name: "PinterestWallpaper-PreApply",
        },
        LegacyEntry {
            kind: "scheduled task",
            name: "PinterestWallpaper-Tray",
        },
        LegacyEntry {
            kind: "startup shortcut",
            name: "Pinterest Wallpaper Tray",
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::child::{ChildOutcome, ChildStatus};
    use std::cell::RefCell;
    use std::time::Duration;

    fn spec() -> RegistrationSpec {
        RegistrationSpec {
            exe_path: PathBuf::from(
                r"C:\Users\test\AppData\Local\PinterestWallpaper-RS\pinterest-wallpaper-rs.exe",
            ),
            working_dir: PathBuf::from(r"C:\Users\test\AppData\Local\PinterestWallpaper-RS"),
            user_id: r"DESKTOP-TEST\user".into(),
            user_sid: "S-1-5-21-111-222-333-1001".into(),
            profile_path: PathBuf::from(r"C:\Users\test"),
            startup_dir: Some(PathBuf::from(
                r"C:\Users\test\AppData\Roaming\Microsoft\Windows\Start Menu\Programs\Startup",
            )),
            icon_path: None,
            schtasks_path: r"C:\Windows\System32\schtasks.exe".into(),
        }
    }

    #[test]
    fn apply_xml_snapshot() {
        let xml = apply_task_xml(&spec());
        // Snapshot: exact trigger/principal/action shape (plan 1.6/42).
        for expected in [
            "<?xml version=\"1.0\" encoding=\"UTF-16\"?>",
            "<Task version=\"1.2\" xmlns=\"http://schemas.microsoft.com/windows/2004/02/mit/task\">",
            "<LogonTrigger>",
            r"<UserId>DESKTOP-TEST\user</UserId>",
            "<LogonType>InteractiveToken</LogonType>",
            "<RunLevel>LeastPrivilege</RunLevel>",
            "<DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>",
            "<StartWhenAvailable>true</StartWhenAvailable>",
            "<ExecutionTimeLimit>PT10M</ExecutionTimeLimit>",
            r"<Command>C:\Users\test\AppData\Local\PinterestWallpaper-RS\pinterest-wallpaper-rs.exe</Command>",
            "<Arguments>--apply</Arguments>",
            r"<WorkingDirectory>C:\Users\test\AppData\Local\PinterestWallpaper-RS</WorkingDirectory>",
        ] {
            assert!(xml.contains(expected), "missing {expected}\n{xml}");
        }
        // No delay/repetition on the apply trigger.
        assert!(!xml.contains("<Delay>"));
        assert!(!xml.contains("<Repetition>"));
        // Balanced root element.
        assert!(xml.trim_end().ends_with("</Task>"));
    }

    #[test]
    fn refill_xml_has_delay_and_4h_repetition() {
        let xml = refill_task_xml(&spec());
        for expected in [
            "<Delay>PT2M</Delay>",
            "<Interval>PT4H</Interval>",
            "<Duration>P3650D</Duration>",
            "<StopAtDurationEnd>false</StopAtDurationEnd>",
            "<Arguments>--refill</Arguments>",
            "<LogonType>InteractiveToken</LogonType>",
        ] {
            assert!(xml.contains(expected), "missing {expected}\n{xml}");
        }
    }

    #[test]
    fn xml_escapes_user_and_paths() {
        let mut s = spec();
        s.user_id = "A&B <x>".into();
        s.exe_path = PathBuf::from(r"C:\a&b\app.exe");
        let xml = apply_task_xml(&s);
        assert!(xml.contains("A&amp;B &lt;x&gt;"), "{xml}");
        assert!(xml.contains(r"C:\a&amp;b\app.exe"), "{xml}");
        assert!(!xml.contains("A&B"));
    }

    #[test]
    fn utf16le_encoding_has_bom_and_round_trips() {
        let bytes = encode_task_xml_utf16le("<Task/>");
        assert_eq!(&bytes[..2], &[0xFF, 0xFE]);
        let units: Vec<u16> = bytes[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect();
        assert_eq!(String::from_utf16(&units).unwrap(), "<Task/>");
    }

    #[test]
    fn schtasks_path_resolution() {
        assert_eq!(
            schtasks_path_from_system_root(Some(r"C:\Windows")),
            r"C:\Windows\System32\schtasks.exe"
        );
        assert_eq!(
            schtasks_path_from_system_root(Some(r"C:\Windows\")),
            r"C:\Windows\System32\schtasks.exe"
        );
        assert_eq!(schtasks_path_from_system_root(None), "schtasks.exe");
        assert_eq!(schtasks_path_from_system_root(Some("  ")), "schtasks.exe");
    }

    #[test]
    fn shortcut_spec_is_rs_startup_only() {
        let shortcut = tray_shortcut_spec(&spec()).unwrap();
        assert!(shortcut
            .link_path
            .to_string_lossy()
            .ends_with("Pinterest Wallpaper Tray-RS.lnk"));
        assert_eq!(shortcut.arguments, "");
        // Icon falls back to the exe's embedded icon.
        assert_eq!(shortcut.icon_path, Some(spec().exe_path));
        let mut no_startup = spec();
        no_startup.startup_dir = None;
        assert!(tray_shortcut_spec(&no_startup).is_none());
    }

    #[test]
    fn startup_dir_from_appdata_shape() {
        let dir = startup_dir_from_appdata(Path::new(r"C:\Users\test\AppData\Roaming"));
        let text = dir.to_string_lossy().replace('\\', "/");
        assert!(
            text.ends_with("Microsoft/Windows/Start Menu/Programs/Startup"),
            "{text}"
        );
    }

    struct FakeRunner {
        calls: RefCell<Vec<ChildSpec>>,
        fail_task: Option<String>,
        delete_missing: bool,
    }
    impl FakeRunner {
        fn new() -> Self {
            Self {
                calls: RefCell::new(Vec::new()),
                fail_task: None,
                delete_missing: false,
            }
        }
    }
    impl CommandRunner for FakeRunner {
        fn run(&self, spec: &ChildSpec) -> ChildOutcome {
            self.calls.borrow_mut().push(spec.clone());
            let joined = spec.args.join(" ");
            if let Some(fail) = &self.fail_task {
                if joined.contains(fail.as_str()) {
                    return ChildOutcome {
                        status: ChildStatus::Exited(Some(1)),
                        stdout: String::new(),
                        stderr: "ERROR: Access is denied.".into(),
                        elapsed: Duration::from_millis(1),
                    };
                }
            }
            if self.delete_missing && spec.args.first().map(|a| a.as_str()) == Some("/Delete") {
                return ChildOutcome {
                    status: ChildStatus::Exited(Some(1)),
                    stdout: String::new(),
                    stderr: "ERROR: The system cannot find the file specified.".into(),
                    elapsed: Duration::from_millis(1),
                };
            }
            ChildOutcome {
                status: ChildStatus::Exited(Some(0)),
                stdout: "SUCCESS".into(),
                stderr: String::new(),
                elapsed: Duration::from_millis(1),
            }
        }
    }

    #[derive(Default)]
    struct FakeShortcut {
        created: RefCell<Vec<ShortcutSpec>>,
        fail: bool,
    }
    impl ShortcutWriter for FakeShortcut {
        fn create(&self, spec: &ShortcutSpec) -> Result<(), String> {
            if self.fail {
                return Err("COM unavailable (fake)".into());
            }
            self.created.borrow_mut().push(spec.clone());
            Ok(())
        }
    }

    fn harness() -> (tempfile::TempDir, AppPaths, Logger) {
        let tmp = tempfile::tempdir().unwrap();
        let paths = AppPaths::new(tmp.path());
        paths.ensure_dirs().unwrap();
        let log = Logger::new(paths.log(), false, false);
        (tmp, paths, log)
    }

    #[test]
    fn register_creates_only_rs_tasks_and_shortcut() {
        let (_tmp, paths, log) = harness();
        let runner = FakeRunner::new();
        let shortcut = FakeShortcut::default();
        let deps = RegistrationDeps {
            runner: &runner,
            shortcut: &shortcut,
            spec: spec(),
        };
        let report = register_user_tasks(&paths, &deps, &log);
        assert!(report.all_ok(), "{:?}", report.lines());
        let calls = runner.calls.borrow();
        assert_eq!(calls.len(), 2);
        for call in calls.iter() {
            assert!(call.program.ends_with("schtasks.exe"));
            assert_eq!(call.args[0], "/Create");
            assert!(call.args.contains(&"/F".to_string()), "idempotent /F");
            // Only -RS task names, never the Python ones.
            let tn = &call.args[call.args.iter().position(|a| a == "/TN").unwrap() + 1];
            assert!(is_rs_task_name(tn), "{tn}");
            assert_ne!(tn, "PinterestWallpaper-Apply");
        }
        assert_eq!(shortcut.created.borrow().len(), 1);
        // XML files written UTF-16LE under data/tasks for diagnosis.
        let xml = std::fs::read(
            paths
                .data_dir()
                .join("tasks")
                .join(format!("{}.xml", names::TASK_APPLY)),
        )
        .unwrap();
        assert_eq!(&xml[..2], &[0xFF, 0xFE]);
    }

    #[test]
    fn register_is_idempotent_and_continues_past_failure() {
        let (_tmp, paths, log) = harness();
        let mut runner = FakeRunner::new();
        runner.fail_task = Some(names::TASK_APPLY.into());
        let shortcut = FakeShortcut::default();
        let deps = RegistrationDeps {
            runner: &runner,
            shortcut: &shortcut,
            spec: spec(),
        };
        // Run twice: same outcome, no panic, refill+shortcut still done.
        for _ in 0..2 {
            let report = register_user_tasks(&paths, &deps, &log);
            assert!(!report.all_ok());
            assert_eq!(report.entries.len(), 3);
            assert!(!report.entries[0].ok);
            assert!(report.entries[0].detail.contains("Access is denied"));
            assert!(report.entries[1].ok, "refill still registered");
            assert!(report.entries[2].ok, "shortcut still created");
        }
    }

    #[test]
    fn unregister_removes_only_rs_and_tolerates_absent() {
        let (_tmp, _paths, log) = harness();
        let mut runner = FakeRunner::new();
        runner.delete_missing = true; // tasks already gone
        let shortcut = FakeShortcut::default();
        let deps = RegistrationDeps {
            runner: &runner,
            shortcut: &shortcut,
            spec: spec(),
        };
        let report = unregister_user_tasks(&deps, &log);
        assert!(report.all_ok(), "{:?}", report.lines());
        for call in runner.calls.borrow().iter() {
            assert_eq!(call.args[0], "/Delete");
            let tn = &call.args[2];
            assert!(is_rs_task_name(tn), "{tn}");
        }
        // Second run: still OK (idempotent).
        assert!(unregister_user_tasks(&deps, &log).all_ok());
    }

    #[test]
    fn delete_refuses_python_task_names() {
        let (_tmp, paths, log) = harness();
        let runner = FakeRunner::new();
        for python_name in [
            "PinterestWallpaper-Apply",
            "PinterestWallpaper-Refill",
            "PinterestWallpaper-PreApply",
            "PinterestWallpaper-Tray",
        ] {
            let entry = delete_task(&spec(), &runner, &log, python_name);
            assert!(!entry.ok);
            assert!(entry.detail.contains("refused"));
            let entry = create_task_from_xml(&paths, &spec(), &runner, &log, python_name, "<x/>");
            assert!(!entry.ok);
        }
        assert!(runner.calls.borrow().is_empty(), "schtasks never invoked");
    }

    #[test]
    fn delete_classification() {
        assert!(delete_outcome_is_success(true, ""));
        assert!(delete_outcome_is_success(
            false,
            "ERROR: The system cannot find the file specified."
        ));
        assert!(!delete_outcome_is_success(
            false,
            "ERROR: Access is denied."
        ));
    }

    #[test]
    fn python_cleanup_is_opt_in_only_and_never_default() {
        // Default / no explicit approval: empty plan, nothing removed.
        assert!(python_cleanup_candidates(false).is_empty());
        // Explicit future opt-in: the known Python entries are listed
        // for confirmation (Step 10, ask-first).
        let candidates = python_cleanup_candidates(true);
        assert_eq!(candidates.len(), 5);
        assert!(candidates.iter().all(|c| !c.name.contains("-RS")));
    }

    #[test]
    fn quote_argument_rules() {
        assert_eq!(quote_argument("--apply"), "--apply");
        assert_eq!(
            quote_argument(r"DESKTOP\user name"),
            "\"DESKTOP\\user name\""
        );
        assert_eq!(quote_argument(""), "\"\"");
    }
}
