//! Shared runtime context for tray, window commands and CLI modes:
//! base-folder resolution, config reload, logging + panic hook,
//! background refill / feedback senders (single-flight, off the UI
//! thread - plan 3.4).

use std::path::PathBuf;
use std::sync::Arc;
use wallpaper_core::actions::ActionContext;
use wallpaper_core::config::{load_config, Config};
use wallpaper_core::http::ReqwestClient;
use wallpaper_core::log::Logger;
use wallpaper_core::paths::AppPaths;
use wallpaper_core::queue::{real_sleep, refill, RefillGate};
use wallpaper_core::tasks::{
    schtasks_path_from_system_root, startup_dir_from_appdata, RegistrationSpec,
};
use wallpaper_win::SystemWallpaperSetter;

/// Env override for the base folder (tests / dev / portable runs).
/// Production: the folder containing the exe, exactly like the
/// Python app (config.json, data/, Favorites/ next to the binary).
pub const BASE_ENV: &str = "PINTEREST_WALLPAPER_RS_HOME";

pub fn base_dir() -> PathBuf {
    if let Ok(dir) = std::env::var(BASE_ENV) {
        if !dir.trim().is_empty() {
            return PathBuf::from(dir);
        }
    }
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|p| p.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn now() -> chrono::DateTime<chrono::FixedOffset> {
    chrono::Local::now().fixed_offset()
}

/// Process-wide state. Config is deliberately NOT cached: every
/// action reloads config.json (Python dispatch parity), so hand
/// edits and UI settings saves take effect immediately.
pub struct Runtime {
    pub paths: AppPaths,
    pub gate: RefillGate,
    pub log: Arc<Logger>,
    pub version: &'static str,
}

impl Runtime {
    pub fn new(verbose: bool) -> Self {
        let paths = AppPaths::new(base_dir());
        let _ = paths.ensure_dirs();
        let log = Arc::new(Logger::new(paths.log(), verbose, false));
        Self {
            paths,
            gate: RefillGate::new(),
            log,
            version: env!("CARGO_PKG_VERSION"),
        }
    }

    /// Registration spec for --register-tasks/--unregister-tasks:
    /// this exe, base folder as working dir, current user identity
    /// from the token (SID + DOMAIN\\user + ProfileList profile,
    /// Step 8; environment fallback), Startup folder via the
    /// known-folder API with %APPDATA% fallback.
    pub fn registration_spec(&self) -> RegistrationSpec {
        let exe_path = std::env::current_exe()
            .unwrap_or_else(|_| self.paths.base().join("pinterest-wallpaper-rs.exe"));
        let identity = wallpaper_win::current_user_identity(&self.log);
        let (user_id, user_sid, profile_path) = match &identity {
            Some(id) => (
                id.user_name.clone(),
                id.sid.clone(),
                id.profile_path.clone(),
            ),
            None => {
                let username = std::env::var("USERNAME").unwrap_or_default();
                let user_id = match std::env::var("USERDOMAIN") {
                    Ok(domain) if !domain.trim().is_empty() && !username.is_empty() => {
                        format!("{domain}\\{username}")
                    }
                    _ => username,
                };
                (
                    user_id,
                    String::new(),
                    std::env::var_os("USERPROFILE")
                        .map(PathBuf::from)
                        .unwrap_or_default(),
                )
            }
        };
        let startup_dir = wallpaper_win::startup_dir().or_else(|| {
            std::env::var_os("APPDATA")
                .map(|appdata| startup_dir_from_appdata(&PathBuf::from(appdata)))
        });
        let icon = self.paths.base().join("assets").join("app-icon.ico");
        RegistrationSpec {
            exe_path,
            working_dir: self.paths.base().to_path_buf(),
            user_id,
            user_sid,
            profile_path,
            startup_dir,
            icon_path: icon.exists().then_some(icon),
            schtasks_path: schtasks_path_from_system_root(
                std::env::var("SystemRoot").ok().as_deref(),
            ),
        }
    }

    pub fn config(&self) -> Config {
        load_config(&self.paths.config())
    }

    /// Run `f` with a fully wired core ActionContext (real HTTP,
    /// Windows setter). Callers run this off the UI thread.
    pub fn with_action_ctx<R>(&self, cfg: &Config, f: impl FnOnce(&ActionContext) -> R) -> R {
        let http = ReqwestClient;
        let setter = SystemWallpaperSetter;
        let ctx = ActionContext {
            paths: &self.paths,
            cfg,
            http: &http,
            setter: &setter,
            gate: &self.gate,
            sleeper: &real_sleep,
            now: now(),
        };
        f(&ctx)
    }

    /// Background single-flight refill (plan 1.2 item 11): rapid
    /// clicks spawn at most one refill thread; the gate permit is
    /// held for the whole run and released on drop.
    pub fn spawn_refill(self: &Arc<Self>) {
        let Some(permit) = self.gate.try_begin() else {
            return;
        };
        let runtime = Arc::clone(self);
        std::thread::Builder::new()
            .name("refill".into())
            .spawn(move || {
                let _permit = permit;
                let cfg = runtime.config();
                let http = ReqwestClient;
                let mut rng = rand::thread_rng();
                let added = refill(
                    &runtime.paths,
                    &cfg,
                    &http,
                    &mut rng,
                    &real_sleep,
                    None,
                    now(),
                );
                if added > 0 {
                    runtime
                        .log
                        .info(&format!("Background refill added {added} wallpaper(s)."));
                }
            })
            .ok();
    }

    /// Background feedback flush (Python send_feedback_async): the
    /// queue is durable, so failure here only means "send later".
    pub fn spawn_feedback_send(self: &Arc<Self>) {
        let runtime = Arc::clone(self);
        std::thread::Builder::new()
            .name("feedback-send".into())
            .spawn(move || {
                let cfg = runtime.config();
                let http = ReqwestClient;
                let sent = wallpaper_core::feedback::send_pending_feedback(
                    &runtime.paths,
                    &cfg,
                    &http,
                    now().timestamp() as f64,
                    false,
                );
                if sent > 0 {
                    runtime
                        .log
                        .info(&format!("Sent {sent} feedback entr(ies)."));
                }
            })
            .ok();
    }
}

/// Panic hook: a background process must never die silently
/// (tested_software_delivery). Every panic lands in
/// data/wallpaper.log with location; backtrace included when
/// RUST_BACKTRACE is set.
pub fn install_panic_hook(log: Arc<Logger>) {
    std::panic::set_hook(Box::new(move |info| {
        let location = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "unknown location".to_string());
        let message = if let Some(s) = info.payload().downcast_ref::<&str>() {
            s.to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "unknown panic payload".to_string()
        };
        log.error(&format!("PANIC at {location}: {message}"));
        if std::env::var_os("RUST_BACKTRACE").is_some() {
            log.error(&format!(
                "backtrace:\n{}",
                std::backtrace::Backtrace::force_capture()
            ));
        }
    }));
}
