//! Tauri tray (plan 1.4): full menu from the pure core spec,
//! tooltip, left-click opens the window, every action dispatched
//! off the UI thread with a tray notification + menu/tooltip
//! refresh, update watcher (check-only, Step 9 installs), Exit
//! stops only the tray (scheduled apply/refill keep running).
//!
//! NOT run on Windows yet: type-checked against Tauri 2.x from
//! Linux (stub harness), behaviour verifies on the user's PC.

use crate::runtime::{now, Runtime};
use crate::window;
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tauri::menu::{CheckMenuItemBuilder, Menu, MenuBuilder, MenuItemBuilder};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::AppHandle;
use tauri_plugin_notification::NotificationExt;
use wallpaper_core::apply::is_paused;
use wallpaper_core::data::load_queue;
use wallpaper_core::dispatch::{dispatch, DispatchDeps};
use wallpaper_core::feedback::pending_feedback_count;
use wallpaper_core::http::ReqwestClient;
use wallpaper_core::names;
use wallpaper_core::tray_spec::{menu_spec_with_error, tooltip, TrayAction};
use wallpaper_core::update_check;
use wallpaper_win::ShellOpener;

pub const TRAY_ID: &str = "main-tray";

/// Managed Tauri state shared by tray, window commands and the
/// single-instance callback.
pub struct AppState {
    pub runtime: Arc<Runtime>,
    /// Set only by the explicit tray Exit; window close / last
    /// window closed must never exit while the tray is alive.
    pub exit_requested: AtomicBool,
}

impl AppState {
    pub fn new(runtime: Arc<Runtime>) -> Self {
        Self {
            runtime,
            exit_requested: AtomicBool::new(false),
        }
    }
}

fn tooltip_text(runtime: &Runtime) -> String {
    tooltip(
        load_queue(&runtime.paths).len(),
        is_paused(&runtime.paths),
        pending_feedback_count(&runtime.paths),
    )
}

fn build_menu(app: &AppHandle, runtime: &Runtime) -> tauri::Result<Menu<tauri::Wry>> {
    let paused = is_paused(&runtime.paths);
    let (pending, update_error, rollback_available) =
        wallpaper_core::update_install::banner_state(&runtime.paths, runtime.version);
    let spec = menu_spec_with_error(
        paused,
        pending.as_deref(),
        update_error.is_some(),
        rollback_available,
        wallpaper_core::data::has_previous(&runtime.paths),
    );
    let mut builder = MenuBuilder::new(app);
    for entry in &spec {
        match entry.action {
            None => builder = builder.separator(),
            // Keep is the one checkable item (checked when paused).
            Some(TrayAction::Keep) => {
                let item = CheckMenuItemBuilder::with_id(TrayAction::Keep.id(), &entry.label)
                    .checked(entry.checked)
                    .enabled(entry.enabled)
                    .build(app)?;
                builder = builder.item(&item);
            }
            Some(action) => {
                let item = MenuItemBuilder::with_id(action.id(), &entry.label)
                    .enabled(entry.enabled)
                    .build(app)?;
                builder = builder.item(&item);
            }
        }
    }
    builder.build()
}

/// Rebuild menu + tooltip from current state (after every action,
/// Python icon.update_menu parity). Main thread only.
pub fn refresh_tray(app: &AppHandle, state: &AppState) {
    if let Some(tray) = app.tray_by_id(TRAY_ID) {
        match build_menu(app, &state.runtime) {
            Ok(menu) => {
                let _ = tray.set_menu(Some(menu));
            }
            Err(e) => state
                .runtime
                .log
                .warning(&format!("Tray menu refresh failed: {e}")),
        }
        let _ = tray.set_tooltip(Some(tooltip_text(&state.runtime)));
    }
}

fn notify(app: &AppHandle, state: &AppState, message: &str) {
    let result = app
        .notification()
        .builder()
        .title(names::PRODUCT_NAME)
        .body(message)
        .show();
    if let Err(e) = result {
        state
            .runtime
            .log
            .warning(&format!("Tray notification failed: {e}"));
    }
}

/// Menu click handler (main thread). Exit/OpenApp are lifecycle;
/// everything else dispatches on a worker thread so the tray never
/// freezes (fetch-on-empty can take seconds).
fn on_action(app: AppHandle, state: Arc<AppState>, action: TrayAction) {
    match action {
        TrayAction::Exit => {
            state
                .runtime
                .log
                .info("Exit chosen from tray; scheduled tasks keep running.");
            state.exit_requested.store(true, Ordering::SeqCst);
            app.exit(0);
        }
        TrayAction::OpenApp => window::open_or_focus(&app, &state.runtime.log),
        _ => {
            std::thread::Builder::new()
                .name(format!("tray-{}", action.id()))
                .spawn(move || {
                    let runtime = &state.runtime;
                    // Step 9: Update / Roll Back go through the
                    // official updater / cached-installer rollback,
                    // not core dispatch (which only reports).
                    if matches!(action, TrayAction::Update | TrayAction::RollbackUpdate) {
                        let (ok, message) = if action == TrayAction::Update {
                            crate::updater::update_now(&app, runtime)
                        } else {
                            crate::updater::rollback_now(runtime)
                        };
                        runtime
                            .log
                            .info(&format!("Tray action {} -> ok={ok} {message}", action.id()));
                        let app_for_ui = app.clone();
                        let state_for_ui = Arc::clone(&state);
                        let _ = app.run_on_main_thread(move || {
                            notify(&app_for_ui, &state_for_ui, &message);
                            refresh_tray(&app_for_ui, &state_for_ui);
                        });
                        return;
                    }
                    let cfg = runtime.config();
                    let outcome = runtime.with_action_ctx(&cfg, |ctx| {
                        let opener = ShellOpener;
                        let deps = DispatchDeps {
                            ctx,
                            opener: &opener,
                            log: &runtime.log,
                            version: runtime.version,
                            now_epoch: now().timestamp() as f64,
                        };
                        let mut rng = rand::thread_rng();
                        dispatch(action, &deps, &mut rng)
                    });
                    runtime.log.info(&format!(
                        "Tray action {} -> ok={} {}",
                        action.id(),
                        outcome.ok,
                        outcome.message
                    ));
                    if outcome.refill_needed {
                        runtime.spawn_refill();
                    }
                    if outcome.feedback_send_needed {
                        runtime.spawn_feedback_send();
                    }
                    let message = outcome.message.clone();
                    let app_for_ui = app.clone();
                    let state_for_ui = Arc::clone(&state);
                    let _ = app.run_on_main_thread(move || {
                        notify(&app_for_ui, &state_for_ui, &message);
                        refresh_tray(&app_for_ui, &state_for_ui);
                    });
                })
                .ok();
        }
    }
}

pub fn build_tray(app: &AppHandle, state: Arc<AppState>) -> tauri::Result<()> {
    let menu = build_menu(app, &state.runtime)?;
    // Own purple artwork, embedded so the tray never depends on
    // bundle icon resolution (Python make_icon_image parity).
    let icon = tauri::image::Image::from_bytes(include_bytes!("../icons/app-icon.png"))?;
    let state_for_menu = Arc::clone(&state);
    let state_for_click = Arc::clone(&state);
    TrayIconBuilder::with_id(TRAY_ID)
        .icon(icon)
        .tooltip(tooltip_text(&state.runtime))
        .menu(&menu)
        // Left-click opens the app; right-click shows the menu.
        .show_menu_on_left_click(false)
        .on_menu_event(move |app, event| {
            if let Some(action) = TrayAction::from_id(event.id().as_ref()) {
                on_action(app.clone(), Arc::clone(&state_for_menu), action);
            }
        })
        .on_tray_icon_event(move |tray, event| {
            let open = matches!(
                event,
                TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                } | TrayIconEvent::DoubleClick {
                    button: MouseButton::Left,
                    ..
                }
            );
            if open {
                window::open_or_focus(tray.app_handle(), &state_for_click.runtime.log);
            }
        })
        .build(app)?;
    state.runtime.log.info("Tray icon is running.");
    Ok(())
}

/// Post-update verification at tray startup (Step 9): notify the
/// SUCCESS / FAILURE (+ rollback offer) verdict, refresh the menu
/// so a rollback entry appears when needed.
pub fn verify_pending_and_notify(app: &AppHandle, state: Arc<AppState>) {
    if let Some(message) = crate::updater::verify_pending_on_startup(&state.runtime) {
        state.runtime.log.info(&message);
        notify(app, &state, &message);
        refresh_tray(app, &state);
    }
}

/// Update watcher (Python update_watch parity): check at startup,
/// then hourly wake-ups with the daily throttle inside core; one
/// notification per new version; snoozed versions never announced
/// (filtered by pending_version). Installing is Step 9 (tray/banner).
pub fn spawn_update_watcher(app: AppHandle, state: Arc<AppState>) {
    std::thread::Builder::new()
        .name("update-watch".into())
        .spawn(move || {
            let mut announced: HashSet<String> = HashSet::new();
            loop {
                let runtime = &state.runtime;
                let http = ReqwestClient;
                let pending = update_check::check_for_update(
                    &runtime.paths,
                    &http,
                    runtime.version,
                    now().timestamp() as f64,
                    false,
                );
                if let Some(version) = pending {
                    if update_check::should_announce(&version, &announced) {
                        announced.insert(version.clone());
                        let message = format!(
                            "Update available: v{version} (installed v{}). \
                             Right-click the tray icon to install it.",
                            runtime.version
                        );
                        runtime.log.info(&message);
                        let app_for_ui = app.clone();
                        let state_for_ui = Arc::clone(&state);
                        let _ = app.run_on_main_thread(move || {
                            notify(&app_for_ui, &state_for_ui, &message);
                            refresh_tray(&app_for_ui, &state_for_ui);
                        });
                    }
                }
                std::thread::sleep(std::time::Duration::from_secs(3600));
            }
        })
        .ok();
}
