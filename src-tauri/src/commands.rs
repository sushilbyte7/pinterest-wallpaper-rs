//! Tauri IPC commands (plan 3.3): 1:1 with the Python WallpaperApi.
//! Every action command returns `{ok, message, state}` exactly like
//! pywebview did, so the reused UI logic is untouched. Work runs on
//! blocking threads (fetch-on-empty can take seconds); the tray
//! menu/tooltip refresh afterwards so tray and window never disagree.

use crate::runtime::{now, Runtime};
use crate::tray::{refresh_tray, AppState};
use serde_json::{json, Value};
use std::sync::Arc;
use tauri::{AppHandle, Manager};
use wallpaper_core::dispatch::{dispatch, DispatchDeps};
use wallpaper_core::http::ReqwestClient;
use wallpaper_core::settings;
use wallpaper_core::tray_spec::TrayAction;
use wallpaper_core::ui_state::build_state;
use wallpaper_core::update_check;
use wallpaper_win::ShellOpener;

fn app_state(app: &AppHandle) -> Arc<AppState> {
    Arc::clone(app.state::<Arc<AppState>>().inner())
}

fn fresh_state(runtime: &Runtime) -> Value {
    build_state(&runtime.paths, &runtime.config(), runtime.version, now())
}

fn result(runtime: &Runtime, ok: bool, message: &str) -> Value {
    json!({
        "ok": ok,
        "message": message,
        "state": fresh_state(runtime),
    })
}

/// Run a closure on a blocking thread; a panic becomes an honest
/// error result instead of a hung UI (panic hook already logged it).
async fn blocking<R: Send + 'static>(
    state: Arc<AppState>,
    work: impl FnOnce(&Arc<Runtime>) -> R + Send + 'static,
) -> Result<R, String> {
    let runtime = Arc::clone(&state.runtime);
    tauri::async_runtime::spawn_blocking(move || work(&runtime))
        .await
        .map_err(|e| {
            state
                .runtime
                .log
                .error(&format!("Command worker failed: {e}"));
            format!("Something went wrong: {e}")
        })
}

fn refresh_tray_soon(app: &AppHandle, state: &Arc<AppState>) {
    let app_for_ui = app.clone();
    let state_for_ui = Arc::clone(state);
    let _ = app.run_on_main_thread(move || refresh_tray(&app_for_ui, &state_for_ui));
}

/// Shared path for all dispatch-backed commands.
async fn dispatch_command(app: AppHandle, state: Arc<AppState>, action: TrayAction) -> Value {
    let outcome = blocking(Arc::clone(&state), move |runtime| {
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
        if outcome.refill_needed {
            runtime.spawn_refill();
        }
        if outcome.feedback_send_needed {
            runtime.spawn_feedback_send();
        }
        outcome
    })
    .await;
    refresh_tray_soon(&app, &state);
    match outcome {
        Ok(outcome) => result(&state.runtime, outcome.ok, &outcome.message),
        Err(message) => result(&state.runtime, false, &message),
    }
}

#[tauri::command]
pub async fn get_state(app: AppHandle) -> Result<Value, String> {
    let state = Arc::clone(app.state::<Arc<AppState>>().inner());
    // Kick a throttled background update check (at most daily);
    // the banner appears on the next state refresh if one lands.
    let runtime = Arc::clone(&state.runtime);
    std::thread::Builder::new()
        .name("app-update-check".into())
        .spawn(move || {
            let http = ReqwestClient;
            update_check::check_for_update(
                &runtime.paths,
                &http,
                runtime.version,
                now().timestamp() as f64,
                false,
            );
        })
        .ok();
    blocking(state, |runtime| fresh_state(runtime)).await
}

#[tauri::command]
pub async fn check_update(app: AppHandle) -> Value {
    dispatch_command(app.clone(), app_state(&app), TrayAction::CheckUpdate).await
}

#[tauri::command]
pub async fn update_now(app: AppHandle) -> Value {
    // Official updater plugin (Step 9), on a dedicated thread:
    // plugin futures are block_on'd there, never on the UI thread.
    let state = app_state(&app);
    let app_for_thread = app.clone();
    let runtime = Arc::clone(&state.runtime);
    let (ok, message) = tauri::async_runtime::spawn_blocking(move || {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("update-now".into())
            .spawn(move || {
                let _ = tx.send(crate::updater::update_now(&app_for_thread, &runtime));
            })
            .ok();
        rx.recv()
            .unwrap_or_else(|_| (false, "Update worker failed; see data\\update.log".into()))
    })
    .await
    .unwrap_or_else(|e| (false, format!("Something went wrong: {e}")));
    refresh_tray_soon(&app, &state);
    result(&state.runtime, ok, &message)
}

#[tauri::command]
pub async fn rollback_update(app: AppHandle) -> Value {
    let state = app_state(&app);
    let outcome = blocking(Arc::clone(&state), |runtime| {
        crate::updater::rollback_now(runtime)
    })
    .await;
    refresh_tray_soon(&app, &state);
    match outcome {
        Ok((ok, message)) => result(&state.runtime, ok, &message),
        Err(message) => result(&state.runtime, false, &message),
    }
}

#[tauri::command]
pub async fn dismiss_update_error(app: AppHandle) -> Value {
    let state = app_state(&app);
    let outcome = blocking(Arc::clone(&state), |runtime| {
        wallpaper_core::update_install::dismiss_update_error(&runtime.paths);
    })
    .await;
    refresh_tray_soon(&app, &state);
    match outcome {
        Ok(()) => result(
            &state.runtime,
            true,
            "Update error dismissed. Log: data\\update.log",
        ),
        Err(message) => result(&state.runtime, false, &message),
    }
}

#[tauri::command]
pub async fn dismiss_whats_new(app: AppHandle) -> Value {
    let state = app_state(&app);
    let outcome = blocking(Arc::clone(&state), |runtime| {
        wallpaper_core::update_check::dismiss_whats_new(&runtime.paths, runtime.version);
    })
    .await;
    match outcome {
        Ok(()) => result(&state.runtime, true, "What's new dismissed."),
        Err(message) => result(&state.runtime, false, &message),
    }
}

#[tauri::command]
pub async fn snooze_update(app: AppHandle) -> Value {
    dispatch_command(app.clone(), app_state(&app), TrayAction::SnoozeUpdate).await
}

#[tauri::command]
pub async fn like(app: AppHandle) -> Value {
    dispatch_command(app.clone(), app_state(&app), TrayAction::Like).await
}

#[tauri::command]
pub async fn not_for_me(app: AppHandle) -> Value {
    dispatch_command(app.clone(), app_state(&app), TrayAction::NotForMe).await
}

#[tauri::command]
pub async fn keep(app: AppHandle) -> Value {
    dispatch_command(app.clone(), app_state(&app), TrayAction::Keep).await
}

#[tauri::command]
pub async fn change_now(app: AppHandle) -> Value {
    dispatch_command(app.clone(), app_state(&app), TrayAction::Change).await
}

#[tauri::command]
pub async fn previous(app: AppHandle) -> Value {
    dispatch_command(app.clone(), app_state(&app), TrayAction::Previous).await
}

/// Thumbnail click: set that queued wallpaper immediately.
#[tauri::command]
pub async fn set_from_queue(app: AppHandle, id: String) -> Value {
    let state = app_state(&app);
    let outcome = blocking(Arc::clone(&state), move |runtime| {
        let cfg = runtime.config();
        let outcome = runtime.with_action_ctx(&cfg, |ctx| {
            wallpaper_core::actions::set_from_queue(ctx, &id)
        });
        if outcome.refill_needed {
            runtime.spawn_refill();
        }
        outcome
    })
    .await;
    refresh_tray_soon(&app, &state);
    match outcome {
        Ok(outcome) => result(&state.runtime, outcome.ok, &outcome.message),
        Err(message) => result(&state.runtime, false, &message),
    }
}

#[tauri::command]
pub async fn resume(app: AppHandle) -> Value {
    dispatch_command(app.clone(), app_state(&app), TrayAction::Resume).await
}

#[tauri::command]
pub async fn open_pin(app: AppHandle) -> Value {
    dispatch_command(app.clone(), app_state(&app), TrayAction::OpenPin).await
}

#[tauri::command]
pub async fn open_favorites(app: AppHandle) -> Value {
    dispatch_command(app.clone(), app_state(&app), TrayAction::Favorites).await
}

#[tauri::command]
pub async fn save_settings(app: AppHandle, payload: Value) -> Value {
    let state = app_state(&app);
    let outcome = blocking(Arc::clone(&state), move |runtime| {
        let outcome = settings::save_settings(&runtime.paths, &payload, now(), &runtime.log);
        if outcome.feedback_send_needed {
            runtime.spawn_feedback_send();
        }
        outcome
    })
    .await;
    refresh_tray_soon(&app, &state);
    match outcome {
        Ok(outcome) => result(&state.runtime, outcome.ok, &outcome.message),
        Err(message) => result(&state.runtime, false, &message),
    }
}

#[tauri::command]
pub async fn add_keyword(app: AppHandle, word: String) -> Value {
    let state = app_state(&app);
    let outcome = blocking(Arc::clone(&state), move |runtime| {
        let outcome = settings::add_keyword(&runtime.paths, &word, now(), &runtime.log);
        if outcome.feedback_send_needed {
            runtime.spawn_feedback_send();
        }
        outcome
    })
    .await;
    match outcome {
        Ok(outcome) => result(&state.runtime, outcome.ok, &outcome.message),
        Err(message) => result(&state.runtime, false, &message),
    }
}

#[tauri::command]
pub async fn remove_keyword(app: AppHandle, word: String) -> Value {
    let state = app_state(&app);
    let outcome = blocking(Arc::clone(&state), move |runtime| {
        let outcome = settings::remove_keyword(&runtime.paths, &word, now(), &runtime.log);
        if outcome.feedback_send_needed {
            runtime.spawn_feedback_send();
        }
        outcome
    })
    .await;
    match outcome {
        Ok(outcome) => result(&state.runtime, outcome.ok, &outcome.message),
        Err(message) => result(&state.runtime, false, &message),
    }
}
