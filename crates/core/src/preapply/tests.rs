//! Ported Python `test_preapply.py` cases (fake registry/session),
//! plus task-XML and UAC-decline graceful-degradation tests.
//! What only a real Windows PC can prove: Explorer at sign-in shows
//! the pre-set image, and boot/resume triggers fire before sign-in.

use super::*;
use crate::apply::apply_next;
use crate::child::{ChildOutcome, ChildStatus};
use crate::data::{load_current, load_queue, save_queue};
use crate::models::QueueItem;
use crate::tasks::ShortcutWriter;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::time::Duration;

const SID: &str = "S-1-5-21-111-222-333-1001";
const USER: &str = r"DESKTOP-TEST\user";

fn at(text: &str) -> DateTime<FixedOffset> {
    DateTime::parse_from_rfc3339(text).unwrap()
}
fn t0() -> DateTime<FixedOffset> {
    at("2026-12-20T09:00:00+05:30")
}

/// In-memory winreg stand-in (Python FakeWinreg parity): values keyed
/// by (root, subkey, name); LoadKey records + makes the hive appear,
/// UnLoadKey removes it; values persist for assertions.
#[derive(Default)]
struct FakeRegistry {
    values: RefCell<HashMap<(String, String, String), String>>,
    loaded: RefCell<HashSet<String>>,
    load_calls: RefCell<Vec<(String, PathBuf)>>,
    unload_calls: RefCell<Vec<String>>,
    fail_writes: bool,
}

struct FakeRoot {
    registry: *const FakeRegistry,
    root: String,
}
// SAFETY: tests are single-threaded; the pointer only aliases the
// FakeRegistry that outlives every root created from it.
unsafe impl Send for FakeRoot {}

impl HiveRoot for FakeRoot {
    fn get_string(&self, subkey: &str, name: &str) -> Option<String> {
        let registry = unsafe { &*self.registry };
        registry
            .values
            .borrow()
            .get(&(self.root.clone(), subkey.to_string(), name.to_string()))
            .cloned()
    }
    fn set_string(&self, subkey: &str, name: &str, value: &str) -> Result<(), String> {
        let registry = unsafe { &*self.registry };
        if registry.fail_writes {
            return Err("simulated registry write failure".into());
        }
        registry.values.borrow_mut().insert(
            (self.root.clone(), subkey.to_string(), name.to_string()),
            value.to_string(),
        );
        Ok(())
    }
    fn flush(&self) -> Result<(), String> {
        Ok(())
    }
}

impl FakeRegistry {
    fn root(&self, name: &str) -> Box<dyn HiveRoot> {
        Box::new(FakeRoot {
            registry: self as *const Self,
            root: name.to_string(),
        })
    }
    fn desktop(&self, root: &str) -> HashMap<String, String> {
        self.values
            .borrow()
            .iter()
            .filter(|((r, sub, _), _)| r == root && sub == "Control Panel\\Desktop")
            .map(|((_, _, name), value)| (name.clone(), value.clone()))
            .collect()
    }
}

impl RegistryHive for FakeRegistry {
    fn open_user_hive(&self, sid: &str) -> Result<Box<dyn HiveRoot>, String> {
        if self.loaded.borrow().contains(sid) {
            Ok(self.root(sid))
        } else {
            Err(format!("hive not loaded: {sid}"))
        }
    }
    fn load_hive(&self, name: &str, ntuser_dat: &Path) -> Result<Box<dyn HiveRoot>, String> {
        self.load_calls
            .borrow_mut()
            .push((name.to_string(), ntuser_dat.to_path_buf()));
        self.loaded.borrow_mut().insert(name.to_string());
        Ok(self.root(name))
    }
    fn unload_hive(&self, name: &str) -> Result<(), String> {
        self.unload_calls.borrow_mut().push(name.to_string());
        self.loaded.borrow_mut().remove(name);
        Ok(())
    }
    fn profile_image_path(&self, sid: &str) -> Option<String> {
        self.values
            .borrow()
            .get(&(
                "HKLM".to_string(),
                format!("SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion\\ProfileList\\{sid}"),
                "ProfileImagePath".to_string(),
            ))
            .cloned()
    }
}

#[derive(Default)]
struct FakeRunner {
    calls: RefCell<Vec<ChildSpec>>,
    exit_code: i32,
}
impl CommandRunner for FakeRunner {
    fn run(&self, spec: &ChildSpec) -> ChildOutcome {
        self.calls.borrow_mut().push(spec.clone());
        ChildOutcome {
            status: ChildStatus::Exited(Some(self.exit_code)),
            stdout: if self.exit_code == 0 {
                "SUCCESS".into()
            } else {
                "ERROR: Access is denied.".into()
            },
            stderr: String::new(),
            elapsed: Duration::from_millis(1),
        }
    }
}

struct Harness {
    _tmp: tempfile::TempDir,
    paths: AppPaths,
    cfg: Config,
    profile: PathBuf,
    themes: PathBuf,
    log: Logger,
    runner: FakeRunner,
}

impl Harness {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let paths = AppPaths::new(tmp.path().join("app"));
        paths.ensure_dirs().unwrap();
        let profile = tmp.path().join("profile");
        let themes = themes_dir(&profile);
        std::fs::create_dir_all(themes.join("CachedFiles")).unwrap();
        std::fs::write(profile.join("NTUSER.DAT"), b"hive").unwrap();
        std::fs::write(themes.join("TranscodedWallpaper"), b"OLD").unwrap();
        std::fs::write(
            themes.join("CachedFiles").join("CachedImage_1920_1080.jpg"),
            b"OLD-CACHED",
        )
        .unwrap();
        let log = Logger::new(paths.log(), true, false);
        Self {
            _tmp: tmp,
            paths,
            cfg: Config::default(), // 6 h interval
            profile,
            themes,
            log,
            runner: FakeRunner::default(),
        }
    }

    fn queue_two(&self) {
        let mut queue = Vec::new();
        for id in ["aaa", "bbb"] {
            let file = format!("wp-{id}.jpg");
            std::fs::write(self.paths.queue_dir().join(&file), vec![b'x'; 1000]).unwrap();
            queue.push(QueueItem {
                id: id.into(),
                key: id.into(),
                file,
                category: "anime".into(),
                luminance: Some(0.5),
                ..Default::default()
            });
        }
        save_queue(&self.paths, &queue).unwrap();
    }

    fn logon_apply(&self, now: DateTime<FixedOffset>) -> bool {
        let setter = |_: &Path| true;
        apply_next(
            &self.paths,
            &self.cfg,
            &setter as &dyn WallpaperSetter,
            ApplyOptions::startup(),
            now,
        )
        .changed()
    }

    fn preapply(
        &self,
        now: DateTime<FixedOffset>,
        signed_in: Option<bool>,
        setter: &dyn PrelogonSetter,
    ) -> PreapplyOutcome {
        let session = move |_: &str| signed_in;
        let resolver = |_: &str| None;
        let deps = PreapplyDeps {
            session: &session,
            setter,
            profile_resolver: &resolver,
            runner: &self.runner,
        };
        let request = PreapplyRequest {
            user_sid: SID.into(),
            user_name: USER.into(),
            profile_path: Some(self.profile.clone()),
        };
        preapply_next(&self.paths, &self.cfg, &request, &deps, now, &self.log)
    }

    fn preapply_ok(&self, now: DateTime<FixedOffset>, signed_in: Option<bool>) -> PreapplyOutcome {
        struct OkSetter;
        impl PrelogonSetter for OkSetter {
            fn set_prelogon(&self, _: &Path, _: &str, _: &Path) -> bool {
                true
            }
        }
        self.preapply(now, signed_in, &OkSetter)
    }

    fn current_id(&self) -> String {
        load_current(&self.paths).map(|c| c.id).unwrap_or_default()
    }
}

// -- decision logic (ported) ---------------------------------------------

#[test]
fn due_and_signed_out_changes_and_logon_noops() {
    let h = Harness::new();
    h.queue_two();
    assert!(h.logon_apply(t0())); // aaa shown
    let boot = t0() + chrono::Duration::hours(7); // next morning
    assert!(h.preapply_ok(boot, Some(false)).changed()); // bbb pre-set
    assert_eq!(h.current_id(), "bbb");
    assert!(
        h.paths.queue_dir().join("wp-aaa.jpg").exists(),
        "replaced wallpaper kept as Previous after preapply"
    );
    assert_eq!(
        crate::data::load_previous(&h.paths).unwrap().id,
        "aaa",
        "Previous brings back the pre-preapply wallpaper"
    );
    assert!(load_queue(&h.paths).is_empty());
    // icacls re-grant ran after the change (SYSTEM-written data).
    assert!(h
        .runner
        .calls
        .borrow()
        .iter()
        .any(|c| c.program == "icacls.exe"
            && c.args.iter().any(|a| a == &format!("*{SID}:(OI)(CI)M"))));
    // Logon fallback a minute later: idempotent no-op.
    assert!(!h.logon_apply(boot + chrono::Duration::minutes(1)));
    assert_eq!(h.current_id(), "bbb");
}

#[test]
fn within_interval_boot_keeps_everything() {
    let h = Harness::new();
    h.queue_two();
    assert!(h.logon_apply(t0()));
    for minutes in [5, 359] {
        // quick restarts
        let outcome = h.preapply_ok(t0() + chrono::Duration::minutes(minutes), Some(false));
        assert!(matches!(outcome, PreapplyOutcome::IntervalNotDue { .. }));
        assert_eq!(h.current_id(), "aaa");
        assert_eq!(load_queue(&h.paths).len(), 1);
        assert!(h.paths.queue_dir().join("wp-bbb.jpg").exists());
    }
}

#[test]
fn signed_in_never_changes_sleep_wake() {
    // Slept 10 hours, wakes with session alive: interval passed but
    // the user would SEE the change -> must not happen.
    let h = Harness::new();
    h.queue_two();
    assert!(h.logon_apply(t0()));
    let outcome = h.preapply_ok(t0() + chrono::Duration::hours(10), Some(true));
    assert_eq!(outcome, PreapplyOutcome::SignedIn);
    assert_eq!(h.current_id(), "aaa");
    assert_eq!(load_queue(&h.paths).len(), 1);
}

#[test]
fn unknown_signin_state_skips() {
    let h = Harness::new();
    h.queue_two();
    assert_eq!(h.preapply_ok(t0(), None), PreapplyOutcome::UnknownSession);
    assert_eq!(load_queue(&h.paths).len(), 2);
}

#[test]
fn paused_never_preapplies() {
    let h = Harness::new();
    h.queue_two();
    assert!(h.logon_apply(t0()));
    crate::apply::set_paused(&h.paths, true, t0());
    assert_eq!(
        h.preapply_ok(t0() + chrono::Duration::days(2), Some(false)),
        PreapplyOutcome::Paused
    );
    assert_eq!(h.current_id(), "aaa");
}

#[test]
fn setter_failure_requeues_for_logon_fallback() {
    struct FailSetter;
    impl PrelogonSetter for FailSetter {
        fn set_prelogon(&self, _: &Path, _: &str, _: &Path) -> bool {
            false
        }
    }
    let h = Harness::new();
    h.queue_two();
    assert_eq!(
        h.preapply(t0(), Some(false), &FailSetter),
        PreapplyOutcome::SetterFailed
    );
    let ids: Vec<String> = load_queue(&h.paths).iter().map(|i| i.id.clone()).collect();
    assert_eq!(ids, ["aaa", "bbb"]);
    // Logon fallback then applies visibly, as before this feature.
    assert!(h.logon_apply(t0() + chrono::Duration::minutes(1)));
    assert_eq!(h.current_id(), "aaa");
}

#[test]
fn double_boot_trigger_applies_once() {
    // AtStartup + resume event both fire: second run no-ops.
    let h = Harness::new();
    h.queue_two();
    assert!(h.preapply_ok(t0(), Some(false)).changed());
    assert!(!h
        .preapply_ok(t0() + chrono::Duration::seconds(30), Some(false))
        .changed());
    assert_eq!(h.current_id(), "aaa");
    assert_eq!(load_queue(&h.paths).len(), 1);
}

#[test]
fn empty_queue_keeps_current() {
    let h = Harness::new();
    h.queue_two();
    assert!(h.logon_apply(t0()));
    save_queue(&h.paths, &[]).unwrap();
    assert_eq!(
        h.preapply_ok(t0() + chrono::Duration::hours(7), Some(false)),
        PreapplyOutcome::QueueEmpty
    );
    assert_eq!(h.current_id(), "aaa");
}

#[test]
fn no_profile_path_skips() {
    let h = Harness::new();
    h.queue_two();
    struct OkSetter;
    impl PrelogonSetter for OkSetter {
        fn set_prelogon(&self, _: &Path, _: &str, _: &Path) -> bool {
            true
        }
    }
    let session = |_: &str| Some(false);
    let resolver = |_: &str| None;
    let deps = PreapplyDeps {
        session: &session,
        setter: &OkSetter,
        profile_resolver: &resolver,
        runner: &h.runner,
    };
    let request = PreapplyRequest {
        user_sid: SID.into(),
        user_name: USER.into(),
        profile_path: None,
    };
    assert_eq!(
        preapply_next(&h.paths, &h.cfg, &request, &deps, t0(), &h.log),
        PreapplyOutcome::NoProfilePath
    );
    assert_eq!(load_queue(&h.paths).len(), 2);
}

// -- registry + cache setter (ported) ------------------------------------

#[test]
fn setter_loads_hive_writes_values_and_cache() {
    let h = Harness::new();
    let image = h.paths.queue_dir().join("wp-aaa.jpg");
    std::fs::write(&image, b"NEW-IMAGE-BYTES").unwrap();
    let registry = FakeRegistry::default();
    assert!(set_wallpaper_prelogon(
        &image, SID, &h.profile, &registry, &h.log
    ));
    assert_eq!(registry.load_calls.borrow().len(), 1);
    assert!(registry.load_calls.borrow()[0]
        .1
        .to_string_lossy()
        .ends_with("NTUSER.DAT"));
    let loaded_name = registry.load_calls.borrow()[0].0.clone();
    assert_eq!(
        registry.unload_calls.borrow().as_slice(),
        std::slice::from_ref(&loaded_name)
    );
    let desktop = registry.desktop(&loaded_name);
    assert_eq!(
        desktop["Wallpaper"],
        std::path::absolute(&image).unwrap().to_string_lossy()
    );
    assert_eq!(desktop["WallpaperStyle"], "10"); // fill default
    assert_eq!(desktop["TileWallpaper"], "0");
    // Cache now holds the new image; stale cached copies cleared.
    assert_eq!(
        std::fs::read(h.themes.join("TranscodedWallpaper")).unwrap(),
        b"NEW-IMAGE-BYTES"
    );
    assert_eq!(
        std::fs::read_dir(h.themes.join("CachedFiles"))
            .unwrap()
            .count(),
        0
    );
}

#[test]
fn setter_uses_loaded_hive_and_preserves_style() {
    let h = Harness::new();
    let image = h.paths.queue_dir().join("wp-aaa.jpg");
    std::fs::write(&image, b"NEW").unwrap();
    let registry = FakeRegistry::default();
    registry.loaded.borrow_mut().insert(SID.to_string());
    registry.values.borrow_mut().insert(
        (
            SID.to_string(),
            "Control Panel\\Desktop".into(),
            "WallpaperStyle".into(),
        ),
        "6".into(), // user chose Fit
    );
    registry.values.borrow_mut().insert(
        (
            SID.to_string(),
            "Control Panel\\Desktop".into(),
            "TileWallpaper".into(),
        ),
        "0".into(),
    );
    assert!(set_wallpaper_prelogon(
        &image, SID, &h.profile, &registry, &h.log
    ));
    assert!(registry.load_calls.borrow().is_empty(), "no hive load");
    assert!(registry.unload_calls.borrow().is_empty(), "and no unload");
    let desktop = registry.desktop(SID);
    assert!(desktop["Wallpaper"].ends_with("wp-aaa.jpg"));
    assert_eq!(desktop["WallpaperStyle"], "6", "preserved");
}

#[test]
fn setter_registry_failure_returns_false_and_unloads() {
    let h = Harness::new();
    let image = h.paths.queue_dir().join("wp-aaa.jpg");
    std::fs::write(&image, b"NEW").unwrap();
    let registry = FakeRegistry {
        fail_writes: true,
        ..Default::default()
    };
    assert!(!set_wallpaper_prelogon(
        &image, SID, &h.profile, &registry, &h.log
    ));
    assert_eq!(
        registry.unload_calls.borrow().len(),
        1,
        "hive unloaded even on failure (RAII)"
    );
    assert_eq!(
        std::fs::read(h.themes.join("TranscodedWallpaper")).unwrap(),
        b"OLD",
        "cache untouched when registry write failed"
    );
}

#[test]
fn setter_missing_ntuser_returns_false() {
    let h = Harness::new();
    std::fs::remove_file(h.profile.join("NTUSER.DAT")).unwrap();
    let image = h.paths.queue_dir().join("wp-aaa.jpg");
    std::fs::write(&image, b"NEW").unwrap();
    assert!(!set_wallpaper_prelogon(
        &image,
        SID,
        &h.profile,
        &FakeRegistry::default(),
        &h.log
    ));
}

#[test]
fn profile_path_from_registry_with_env_expansion() {
    let registry = FakeRegistry::default();
    registry.values.borrow_mut().insert(
        (
            "HKLM".into(),
            format!("SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion\\ProfileList\\{SID}"),
            "ProfileImagePath".into(),
        ),
        r"%SystemDrive%\Users\test".into(),
    );
    let resolved = profile_path_for_sid(&registry, SID, |name| {
        (name == "SystemDrive").then(|| "C:".to_string())
    });
    assert_eq!(resolved, Some(PathBuf::from(r"C:\Users\test")));
    assert_eq!(
        profile_path_for_sid(&registry, "S-1-5-21-x", |_| None),
        None
    );
    // Unknown variables stay literal (ExpandEnvironmentStrings parity).
    assert_eq!(expand_env_vars(r"%Nope%\x", |_| None), r"%Nope%\x");
}

#[test]
fn preapply_end_to_end_with_fake_registry() {
    // Full path: due + signed out -> hive + cache + state, then
    // logon fallback no-ops.
    let h = Harness::new();
    h.queue_two();
    assert!(h.logon_apply(t0()));
    let registry = FakeRegistry::default();
    let setter = RegistryPrelogonSetter {
        registry: &registry,
        log: &h.log,
    };
    let boot = t0() + chrono::Duration::hours(8);
    assert!(h.preapply(boot, Some(false), &setter).changed());
    let root = registry.load_calls.borrow()[0].0.clone();
    assert!(registry.desktop(&root)["Wallpaper"].ends_with("wp-bbb.jpg"));
    assert_eq!(
        std::fs::read(h.themes.join("TranscodedWallpaper")).unwrap(),
        vec![b'x'; 1000]
    );
    assert!(!h.logon_apply(boot + chrono::Duration::minutes(2)));
}

// -- task XML + elevated registration ------------------------------------

fn reg_spec() -> RegistrationSpec {
    RegistrationSpec {
        exe_path: PathBuf::from(
            r"C:\Users\test\AppData\Local\PinterestWallpaper-RS\pinterest-wallpaper-rs.exe",
        ),
        working_dir: PathBuf::from(r"C:\Users\test\AppData\Local\PinterestWallpaper-RS"),
        user_id: USER.into(),
        user_sid: SID.into(),
        profile_path: PathBuf::from(r"C:\Users\test"),
        startup_dir: None,
        icon_path: None,
        schtasks_path: r"C:\Windows\System32\schtasks.exe".into(),
    }
}

#[test]
fn preapply_xml_snapshot() {
    let xml = preapply_task_xml(&reg_spec());
    for expected in [
        "<BootTrigger>",
        "<EventTrigger>",
        "Microsoft-Windows-Kernel-Power",
        "(EventID=107)",
        "<UserId>S-1-5-18</UserId>", // SYSTEM
        "<LogonType>ServiceAccount</LogonType>",
        "<RunLevel>HighestAvailable</RunLevel>",
        "<ExecutionTimeLimit>PT5M</ExecutionTimeLimit>",
        "<MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>",
        "<StartWhenAvailable>false</StartWhenAvailable>",
    ] {
        assert!(xml.contains(expected), "missing {expected}\n{xml}");
    }
    // Arguments: identity carried, quoted where needed, XML-escaped.
    assert!(
        xml.contains(&format!(
            "--preapply --user-sid {SID} --user-name {USER} --profile-path C:\\Users\\test"
        )),
        "{xml}"
    );
    // Subscription is escaped, not raw nested XML.
    assert!(xml.contains("&lt;QueryList&gt;"), "{xml}");
}

struct FakeShortcut;
impl ShortcutWriter for FakeShortcut {
    fn create(&self, _: &crate::tasks::ShortcutSpec) -> Result<(), String> {
        Ok(())
    }
}

struct FakeElevation {
    elevated: bool,
    outcome: ElevationOutcome,
    calls: RefCell<Vec<Vec<String>>>,
}
impl ElevationLauncher for FakeElevation {
    fn is_elevated(&self) -> bool {
        self.elevated
    }
    fn run_elevated(&self, _exe: &Path, args: &[String]) -> ElevationOutcome {
        self.calls.borrow_mut().push(args.to_vec());
        self.outcome.clone()
    }
}

fn reg_deps<'a>(runner: &'a FakeRunner, shortcut: &'a FakeShortcut) -> RegistrationDeps<'a> {
    RegistrationDeps {
        runner,
        shortcut,
        spec: reg_spec(),
    }
}

#[test]
fn uac_decline_degrades_gracefully_to_logon_only() {
    let h = Harness::new();
    let runner = FakeRunner::default();
    let shortcut = FakeShortcut;
    let elevation = FakeElevation {
        elevated: false,
        outcome: ElevationOutcome::Declined,
        calls: RefCell::new(Vec::new()),
    };
    let entry = register_preapply_task(&h.paths, &reg_deps(&runner, &shortcut), &elevation, &h.log);
    // Graceful: ok entry, clear OFF message, no schtasks run by us.
    assert!(entry.ok, "{entry:?}");
    assert!(
        entry.detail.contains("pre-logon change is OFF"),
        "{entry:?}"
    );
    assert!(entry.detail.contains("declined"), "{entry:?}");
    assert_eq!(elevation.calls.borrow().len(), 1);
    assert_eq!(elevation.calls.borrow()[0][0], "--register-preapply-task");
    assert!(runner.calls.borrow().is_empty());
}

#[test]
fn elevated_registration_success_and_failure_paths() {
    let h = Harness::new();
    let runner = FakeRunner::default();
    let shortcut = FakeShortcut;
    // UAC approved, helper exits 0 -> ON.
    let elevation = FakeElevation {
        elevated: false,
        outcome: ElevationOutcome::Completed(Some(0)),
        calls: RefCell::new(Vec::new()),
    };
    let entry = register_preapply_task(&h.paths, &reg_deps(&runner, &shortcut), &elevation, &h.log);
    assert!(entry.ok && entry.detail.contains("is ON"), "{entry:?}");
    // Helper fails -> OFF but still graceful (logon fallback).
    let elevation = FakeElevation {
        elevated: false,
        outcome: ElevationOutcome::Completed(Some(1)),
        calls: RefCell::new(Vec::new()),
    };
    let entry = register_preapply_task(&h.paths, &reg_deps(&runner, &shortcut), &elevation, &h.log);
    assert!(entry.ok && entry.detail.contains("is OFF"), "{entry:?}");
    // Already elevated: direct schtasks create + icacls grant.
    let elevation = FakeElevation {
        elevated: true,
        outcome: ElevationOutcome::Declined,
        calls: RefCell::new(Vec::new()),
    };
    let entry = register_preapply_task(&h.paths, &reg_deps(&runner, &shortcut), &elevation, &h.log);
    assert!(entry.ok && entry.detail.contains("is ON"), "{entry:?}");
    assert!(elevation.calls.borrow().is_empty(), "no UAC when elevated");
    let programs: Vec<String> = runner
        .calls
        .borrow()
        .iter()
        .map(|c| c.program.clone())
        .collect();
    assert!(programs.iter().any(|p| p.ends_with("schtasks.exe")));
    assert!(programs.iter().any(|p| p == "icacls.exe"));
    // The created task is the -RS one, never the Python name.
    for call in runner.calls.borrow().iter() {
        assert!(!call.args.iter().any(|a| a == "PinterestWallpaper-PreApply"));
    }
}

#[test]
fn unregister_preapply_decline_is_reported_failure() {
    let h = Harness::new();
    // Plain delete denied (SYSTEM task, not elevated).
    let runner = FakeRunner {
        exit_code: 1,
        ..Default::default()
    };
    let shortcut = FakeShortcut;
    let elevation = FakeElevation {
        elevated: false,
        outcome: ElevationOutcome::Declined,
        calls: RefCell::new(Vec::new()),
    };
    let entry = unregister_preapply_task(&reg_deps(&runner, &shortcut), &elevation, &h.log);
    assert!(!entry.ok, "left-behind SYSTEM task must be reported");
    assert!(entry.detail.contains("could NOT be removed"), "{entry:?}");
    assert_eq!(elevation.calls.borrow()[0][0], "--unregister-preapply-task");
    // Approved removal succeeds.
    let elevation = FakeElevation {
        elevated: false,
        outcome: ElevationOutcome::Completed(Some(0)),
        calls: RefCell::new(Vec::new()),
    };
    let entry = unregister_preapply_task(&reg_deps(&runner, &shortcut), &elevation, &h.log);
    assert!(entry.ok, "{entry:?}");
    let _ = h;
}
