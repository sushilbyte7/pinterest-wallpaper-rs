//! Central naming constants.
//!
//! During the rewrite the Rust build runs side by side with the Python
//! app on the same PC, so every OS-visible name carries an `-RS` test
//! suffix and can never collide with (or unregister) the Python app's
//! scheduled tasks, shortcut, single-instance identity or folders.
//! The suffix is removed only at migration (plan Step 10), in this one
//! module.

/// Scheduled task: apply wallpaper at logon.
pub const TASK_APPLY: &str = "PinterestWallpaper-RS-Apply";
/// Scheduled task: refill queue after logon / every 4 hours.
pub const TASK_REFILL: &str = "PinterestWallpaper-RS-Refill";
/// Scheduled task: SYSTEM pre-logon apply.
pub const TASK_PREAPPLY: &str = "PinterestWallpaper-RS-PreApply";
/// Startup-folder shortcut that launches the tray.
pub const TRAY_SHORTCUT: &str = "Pinterest Wallpaper Tray-RS";
/// AppUserModelID / single-instance identity.
pub const APP_USER_MODEL_ID: &str = "PinterestWallpaper.App-RS";
/// Per-user install + data folder name under %LOCALAPPDATA%.
pub const INSTALL_FOLDER: &str = "PinterestWallpaper-RS";
/// Tauri bundle identifier (test build).
pub const BUNDLE_IDENTIFIER: &str = "app.pinterestwallpaper.rs";
/// Product / window / tray display name (test build).
pub const PRODUCT_NAME: &str = "Pinterest Wallpaper RS";

/// Every OS-visible name, for isolation audits.
pub const ALL: &[&str] = &[
    TASK_APPLY,
    TASK_REFILL,
    TASK_PREAPPLY,
    TRAY_SHORTCUT,
    APP_USER_MODEL_ID,
    INSTALL_FOLDER,
    BUNDLE_IDENTIFIER,
    PRODUCT_NAME,
];

#[cfg(test)]
mod tests {
    use super::*;

    /// Names used by the Python app; the RS build must never reuse them.
    const PYTHON_NAMES: &[&str] = &[
        "PinterestWallpaper-Apply",
        "PinterestWallpaper-Refill",
        "PinterestWallpaper-PreApply",
        "Pinterest Wallpaper Tray",
        "PinterestWallpaper.App",
        "PinterestWallpaper",
    ];

    #[test]
    fn every_name_carries_rs_suffix() {
        for name in ALL {
            assert!(
                name.contains("-RS") || name.ends_with(".rs") || name.ends_with(" RS"),
                "{name} lacks the RS test suffix"
            );
        }
    }

    #[test]
    fn no_name_collides_with_python_app() {
        for name in ALL {
            assert!(
                !PYTHON_NAMES.contains(name),
                "{name} collides with Python app"
            );
        }
    }

    #[test]
    fn task_names_are_distinct() {
        let tasks = [TASK_APPLY, TASK_REFILL, TASK_PREAPPLY];
        for (i, a) in tasks.iter().enumerate() {
            for b in &tasks[i + 1..] {
                assert_ne!(a, b);
            }
        }
    }
}
