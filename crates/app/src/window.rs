//! App window lifecycle (plan 1.5 + section 2 destroy-on-close).
//!
//! Closing the window DESTROYS it and its WebView - there is
//! deliberately no `prevent_close` + hide anywhere, so tray-only
//! RAM stays small (WebView2 processes exit). Reopening builds a
//! fresh window; the UI re-fetches state via `get_state` on load,
//! exactly like the Python UI. The app itself keeps running while
//! the tray is alive (RunEvent::ExitRequested is prevented in
//! main.rs except for the explicit tray Exit).

use tauri::{AppHandle, Manager, WebviewUrl, WebviewWindowBuilder};
use wallpaper_core::log::Logger;
use wallpaper_core::names;

pub const WINDOW_LABEL: &str = "main";

/// Open the app window, or focus it if already open (tray
/// left-click, menu "Open Wallpaper App", second launch).
/// Must be called on the main thread (tray/menu/single-instance
/// handlers all are).
pub fn open_or_focus(app: &AppHandle, log: &Logger) {
    if let Some(window) = app.get_webview_window(WINDOW_LABEL) {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
        return;
    }
    let result = WebviewWindowBuilder::new(app, WINDOW_LABEL, WebviewUrl::App("index.html".into()))
        .title(names::PRODUCT_NAME)
        .inner_size(1100.0, 720.0)
        .min_inner_size(900.0, 600.0)
        .background_color(tauri::window::Color(0x07, 0x09, 0x0f, 0xff))
        .build();
    match result {
        Ok(window) => {
            let _ = window.set_focus();
            log.info("App window opened.");
        }
        Err(e) => log.error(&format!("Could not open app window: {e}")),
    }
}
