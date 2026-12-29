//! Pinterest Wallpaper RS - one exe, modes by argv (plan 3.1):
//! no args = tray (+ window on demand); `--apply/--refill/...` =
//! headless CLI (no Tauri/WebView initialised - fast, small, safe
//! for scheduled tasks). CLI logic lives in wallpaper-core::cli and
//! is unit-tested there; this file only wires real dependencies.
//!
//! Step 4: CLI modes + logging + panic hook. Step 5: tray menu,
//! notifications, single instance, update watcher. Step 6: window
//! + reused UI over IPC commands, WebView destroyed on close.
//! Step 7: --register-tasks/--unregister-tasks self-registration.
//! Step 8: --preapply SYSTEM boot mode + elevated task registration.
//! Step 9: NSIS installer hooks + official tauri-plugin-updater.
//! NOT compiled on the Linux dev VM (no GTK/WebKit); built on
//! Windows CI / the user's PC. See README.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod commands;
mod runtime;
mod tray;
mod updater;
mod window;

use std::sync::Arc;
use wallpaper_core::child::RealRunner;
use wallpaper_core::cli::{parse_args, run_cli, CliDeps, Mode, ParseOutcome, USAGE};
use wallpaper_core::http::ReqwestClient;
use wallpaper_core::names;
use wallpaper_core::preapply::{PreapplyDeps, RegistryProfileResolver};
use wallpaper_core::queue::real_sleep;
use wallpaper_core::tasks::RegistrationDeps;
use wallpaper_win::{
    ComShortcutWriter, ShellOpener, SystemWallpaperSetter, WindowsElevation, WindowsPrelogonSetter,
    WindowsRegistry, WindowsSessionChecker,
};

use runtime::Runtime;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match parse_args(&args) {
        ParseOutcome::Help => {
            wallpaper_win::attach_parent_console();
            println!("{USAGE}");
        }
        ParseOutcome::Error(message) => {
            wallpaper_win::attach_parent_console();
            eprintln!("error: {message}\n\n{USAGE}");
            std::process::exit(2);
        }
        ParseOutcome::Run(cli) if cli.mode == Mode::Tray => {
            std::process::exit(run_tray(cli.verbose));
        }
        ParseOutcome::Run(cli) => {
            std::process::exit(run_cli_mode(&cli));
        }
    }
}

/// Headless CLI mode: attach to the parent console (GUI-subsystem
/// exe), run core logic, print lines, honour exit codes. Logon/boot
/// modes exit 0 even on panic - never fail a logon/boot.
fn run_cli_mode(cli: &wallpaper_core::cli::Cli) -> i32 {
    wallpaper_win::attach_parent_console();
    let runtime = Runtime::new(cli.verbose);
    runtime::install_panic_hook(Arc::clone(&runtime.log));
    runtime.log.info(&format!(
        "CLI mode {:?} starting (version {}).",
        cli.mode, runtime.version
    ));

    let never_fails = cli.mode.never_fails();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let cfg = runtime.config();
        let http = ReqwestClient;
        let setter = SystemWallpaperSetter;
        let opener = ShellOpener;
        let runner = RealRunner;
        let shortcut = ComShortcutWriter;
        let registration = RegistrationDeps {
            runner: &runner,
            shortcut: &shortcut,
            spec: runtime.registration_spec(),
        };
        let session = WindowsSessionChecker;
        let prelogon_setter = WindowsPrelogonSetter {
            log: Arc::clone(&runtime.log),
        };
        let registry = WindowsRegistry;
        let profile_resolver = RegistryProfileResolver {
            registry: &registry,
        };
        let preapply = PreapplyDeps {
            session: &session,
            setter: &prelogon_setter,
            profile_resolver: &profile_resolver,
            runner: &runner,
        };
        let elevation = WindowsElevation {
            log: Arc::clone(&runtime.log),
        };
        let deps = CliDeps {
            paths: &runtime.paths,
            cfg: &cfg,
            http: &http,
            setter: &setter,
            opener: &opener,
            gate: &runtime.gate,
            sleeper: &real_sleep,
            log: &runtime.log,
            version: runtime.version,
            now: runtime::now(),
            registration: Some(&registration),
            preapply: Some(&preapply),
            elevation: Some(&elevation),
        };
        let mut rng = rand::thread_rng();
        run_cli(cli, &deps, &mut rng)
    }));

    match result {
        Ok(result) => {
            for line in &result.lines {
                println!("{line}");
            }
            runtime
                .log
                .info(&format!("CLI mode finished, exit {}.", result.exit_code));
            result.exit_code
        }
        Err(_) => {
            // Panic already logged by the hook.
            runtime
                .log
                .error("CLI mode panicked; see PANIC line above.");
            if never_fails {
                0
            } else {
                1
            }
        }
    }
}

/// Tray mode: single-instance (bundle identifier
/// app.pinterestwallpaper.rs carries the -RS isolation), tray icon
/// + menu, notifications, update watcher. Closing the app window
/// destroys its WebView and must NOT exit the process while the
/// tray is alive; only the explicit tray Exit does.
fn run_tray(verbose: bool) -> i32 {
    let runtime = Arc::new(Runtime::new(verbose));
    runtime::install_panic_hook(Arc::clone(&runtime.log));
    // Taskbar/toast identity before any window exists.
    if let Err(e) = wallpaper_win::set_app_user_model_id(names::APP_USER_MODEL_ID) {
        runtime.log.warning(&format!("AUMID not set: {e}"));
    }
    runtime.log.info(&format!(
        "Tray starting (version {}, base {}).",
        runtime.version,
        runtime.paths.base().display()
    ));

    let state = Arc::new(tray::AppState::new(Arc::clone(&runtime)));
    let state_for_setup = Arc::clone(&state);
    let state_for_run = Arc::clone(&state);

    let built = tauri::Builder::default()
        // Second launch: forward to this instance, open/focus the
        // window, exit quietly (no second tray icon).
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            use tauri::Manager;
            let state = app.state::<Arc<tray::AppState>>();
            state
                .runtime
                .log
                .info("Second launch; opening the app window.");
            window::open_or_focus(app, &state.runtime.log);
        }))
        .plugin(tauri_plugin_notification::init())
        // Official updater (Step 9): minisign pubkey in
        // tauri.conf.json is real; the endpoint is still an
        // example.invalid placeholder until a GitHub repo exists,
        // and update actions report that honestly. JS gets no
        // updater permission (capabilities stay core:default);
        // only Rust commands drive check/download/install.
        .plugin(tauri_plugin_updater::Builder::new().build())
        .manage(Arc::clone(&state))
        .invoke_handler(tauri::generate_handler![
            commands::get_state,
            commands::check_update,
            commands::update_now,
            commands::rollback_update,
            commands::dismiss_update_error,
            commands::snooze_update,
            commands::dismiss_whats_new,
            commands::like,
            commands::not_for_me,
            commands::keep,
            commands::change_now,
            commands::previous,
            commands::set_from_queue,
            commands::resume,
            commands::open_pin,
            commands::open_favorites,
            commands::save_settings,
            commands::add_keyword,
            commands::remove_keyword,
        ])
        .setup(move |app| {
            tray::build_tray(app.handle(), Arc::clone(&state_for_setup))?;
            // Finish a pending update's verification (Step 9):
            // notify SUCCESS, or FAILURE + rollback offer.
            tray::verify_pending_and_notify(app.handle(), Arc::clone(&state_for_setup));
            tray::spawn_update_watcher(app.handle().clone(), Arc::clone(&state_for_setup));
            Ok(())
        })
        .build(tauri::generate_context!());

    match built {
        Ok(app) => {
            app.run(move |_app, event| {
                if let tauri::RunEvent::ExitRequested { code, api, .. } = event {
                    // code None = last window closed. Tray stays
                    // alive; only explicit Exit (flag set, code
                    // Some) lets the process end.
                    let explicit = state_for_run
                        .exit_requested
                        .load(std::sync::atomic::Ordering::SeqCst);
                    if code.is_none() && !explicit {
                        api.prevent_exit();
                    }
                }
            });
            runtime.log.info("Tray stopped.");
            0
        }
        Err(e) => {
            runtime.log.error(&format!("Tray failed to start: {e}"));
            1
        }
    }
}
