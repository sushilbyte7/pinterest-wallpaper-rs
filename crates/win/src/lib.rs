//! Windows integration (plan 1.6): wallpaper setting via
//! `SystemParametersInfoW`, shell open (pin / Favorites / config),
//! AppUserModelID, parent-console attach for CLI modes.
//!
//! Real FFI is `cfg(windows)` only; off Windows every function is a
//! compiling stub returning an honest error, so the workspace tests
//! on Linux and core logic runs against mocks. Step 7 adds scheduled-task
//! registration support (core logic + COM shortcut here); Step 8
//! adds the pre-logon SYSTEM FFI (hive/WTS/privileges/elevation).
//!
//! NOT verified on Windows yet: this crate is type-checked for the
//! Windows target from Linux, but the calls themselves only prove
//! out on a real Windows PC (plan Step 4 verification).

pub mod preapply;
pub mod shortcut;

use std::path::Path;
use wallpaper_core::apply::WallpaperSetter;
use wallpaper_core::cli::Opener;

/// True when compiled for Windows (real implementations available).
pub const IS_WINDOWS: bool = cfg!(windows);

/// UTF-16 NUL-terminated string for Win32 `PCWSTR` parameters.
/// Pure and unit-tested on every platform.
pub fn to_wide_null(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(windows)]
mod imp {
    use super::to_wide_null;

    use std::path::Path;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::HWND;
    use windows::Win32::System::Console::{AttachConsole, ATTACH_PARENT_PROCESS};
    use windows::Win32::UI::Shell::{SetCurrentProcessExplicitAppUserModelID, ShellExecuteW};
    use windows::Win32::UI::WindowsAndMessaging::{
        SystemParametersInfoW, SPIF_SENDCHANGE, SPIF_UPDATEINIFILE, SPI_SETDESKWALLPAPER,
        SW_SHOWNORMAL,
    };

    /// `SystemParametersInfoW(SPI_SETDESKWALLPAPER)` with
    /// UPDATEINIFILE | SENDCHANGE (Python set_wallpaper parity).
    /// The path is made absolute first: a relative path would be
    /// resolved against whatever the caller's cwd happens to be.
    pub fn set_wallpaper(path: &Path) -> Result<(), String> {
        let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
        if !absolute.exists() {
            return Err(format!("wallpaper file not found: {}", absolute.display()));
        }
        let wide = to_wide_null(&absolute.to_string_lossy());
        // SAFETY: `wide` is a valid NUL-terminated UTF-16 buffer that
        // outlives the call; pvParam is only read by the API for
        // SPI_SETDESKWALLPAPER.
        unsafe {
            SystemParametersInfoW(
                SPI_SETDESKWALLPAPER,
                0,
                Some(wide.as_ptr() as *mut core::ffi::c_void),
                SPIF_UPDATEINIFILE | SPIF_SENDCHANGE,
            )
        }
        .map_err(|e| {
            format!(
                "SystemParametersInfoW failed for {}: {e}",
                absolute.display()
            )
        })
    }

    /// Open a URL or local path with the shell default handler
    /// (Python `os.startfile` / `webbrowser.open` parity).
    /// Callers validate URLs first (core only allows HTTPS pins).
    pub fn open_target(target: &str) -> Result<(), String> {
        let verb = to_wide_null("open");
        let file = to_wide_null(target);
        // SAFETY: both buffers are valid NUL-terminated UTF-16 and
        // outlive the call; no window handle / parameters / directory.
        let result = unsafe {
            ShellExecuteW(
                None::<HWND>,
                PCWSTR(verb.as_ptr()),
                PCWSTR(file.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                SW_SHOWNORMAL,
            )
        };
        // ShellExecuteW returns > 32 on success (legacy HINSTANCE).
        if result.0 as usize > 32 {
            Ok(())
        } else {
            Err(format!(
                "ShellExecuteW failed for {target} (code {})",
                result.0 as usize
            ))
        }
    }

    /// Give this process its own taskbar/toast identity. Must run
    /// before any window exists (Python tray.set_app_user_model_id).
    pub fn set_app_user_model_id(id: &str) -> Result<(), String> {
        let wide = to_wide_null(id);
        // SAFETY: `wide` is valid NUL-terminated UTF-16, outlives call.
        unsafe { SetCurrentProcessExplicitAppUserModelID(PCWSTR(wide.as_ptr())) }
            .map_err(|e| format!("SetCurrentProcessExplicitAppUserModelID failed: {e}"))
    }

    /// The exe is a GUI-subsystem binary (no console of its own, so
    /// the tray never flashes a console window). CLI modes run from a
    /// terminal attach to the parent console so `--status` etc. can
    /// print. Failure (no parent console, e.g. scheduled task) is
    /// fine: output then goes only to the log file.
    pub fn attach_parent_console() -> bool {
        // SAFETY: AttachConsole takes a process id constant only.
        unsafe { AttachConsole(ATTACH_PARENT_PROCESS) }.is_ok()
    }
}

#[cfg(not(windows))]
mod imp {

    use std::path::Path;

    const ONLY_WINDOWS: &str = "Windows-only operation (stub build)";

    pub fn set_wallpaper(_path: &Path) -> Result<(), String> {
        Err(ONLY_WINDOWS.to_string())
    }

    pub fn open_target(_target: &str) -> Result<(), String> {
        Err(ONLY_WINDOWS.to_string())
    }

    pub fn set_app_user_model_id(_id: &str) -> Result<(), String> {
        Err(ONLY_WINDOWS.to_string())
    }

    pub fn attach_parent_console() -> bool {
        false
    }
}

pub use imp::{attach_parent_console, open_target, set_app_user_model_id, set_wallpaper};
pub use preapply::{
    current_user_identity, UserIdentity, WindowsElevation, WindowsPrelogonSetter, WindowsRegistry,
    WindowsSessionChecker,
};
pub use shortcut::{startup_dir, ComShortcutWriter};

/// Core `WallpaperSetter` backed by `SystemParametersInfoW`
/// (mock/false off Windows, so Linux runs keep the current wallpaper).
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemWallpaperSetter;

impl WallpaperSetter for SystemWallpaperSetter {
    fn set_wallpaper(&self, path: &Path) -> bool {
        set_wallpaper(path).is_ok()
    }
}

/// Core `Opener` backed by `ShellExecuteW` (pin / Favorites / config).
#[derive(Debug, Default, Clone, Copy)]
pub struct ShellOpener;

impl Opener for ShellOpener {
    fn open(&self, target: &str) -> bool {
        open_target(target).is_ok()
    }
}

/// Scheduled-task names this crate will register (Step 7), sourced from
/// core so the -RS isolation suffix lives in exactly one place.
pub fn task_names() -> [&'static str; 3] {
    [
        wallpaper_core::names::TASK_APPLY,
        wallpaper_core::names::TASK_REFILL,
        wallpaper_core::names::TASK_PREAPPLY,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(not(windows))]
    use std::path::Path;

    #[test]
    fn wide_null_encoding() {
        assert_eq!(to_wide_null(""), vec![0]);
        assert_eq!(to_wide_null("ab"), vec![0x61, 0x62, 0]);
        // Non-BMP characters become a surrogate pair + NUL.
        assert_eq!(to_wide_null("\u{1F600}").len(), 3);
        assert_eq!(*to_wide_null("x").last().unwrap(), 0);
    }

    #[test]
    fn stub_reports_platform_honestly() {
        assert_eq!(IS_WINDOWS, cfg!(windows));
        #[cfg(not(windows))]
        {
            assert!(set_wallpaper(Path::new("x.jpg")).is_err());
            assert!(open_target("https://example.invalid").is_err());
            assert!(set_app_user_model_id("PinterestWallpaper.App-RS").is_err());
            assert!(!attach_parent_console());
            assert!(!SystemWallpaperSetter.set_wallpaper(Path::new("x.jpg")));
            assert!(!ShellOpener.open("https://example.invalid"));
        }
    }

    #[test]
    fn task_names_carry_rs_suffix() {
        for name in task_names() {
            assert!(name.contains("-RS"), "{name}");
        }
    }
}
