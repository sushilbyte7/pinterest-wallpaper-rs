//! Startup-folder shortcut creation (plan 1.6 item 45, Step 7):
//! COM `IShellLinkW` + `IPersistFile`, the same mechanism
//! WScript.Shell used in the Python installer. The pure spec lives
//! in `wallpaper_core::tasks`; this module only materialises it.
//! Off Windows it is an honest stub error.
//!
//! NOT verified on Windows yet: type-checked for the Windows target
//! from Linux; the `.lnk` itself only proves out on a real PC.

use std::path::PathBuf;
use wallpaper_core::tasks::{ShortcutSpec, ShortcutWriter};

/// Per-user Startup folder via the known-folder API (authoritative
/// even if the user moved it); the app falls back to `%APPDATA%`.
#[cfg(windows)]
pub fn startup_dir() -> Option<PathBuf> {
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::{FOLDERID_Startup, SHGetKnownFolderPath, KF_FLAG_DEFAULT};
    // SAFETY: FOLDERID_Startup is a static GUID; the returned PWSTR
    // is CoTaskMem-allocated and freed below after copying.
    let path = unsafe { SHGetKnownFolderPath(&FOLDERID_Startup, KF_FLAG_DEFAULT, None) }.ok()?;
    // SAFETY: `path` is a valid NUL-terminated UTF-16 string owned
    // by the COM allocator until CoTaskMemFree.
    let text = unsafe { path.to_string() }.ok();
    unsafe { CoTaskMemFree(Some(path.as_ptr() as *const core::ffi::c_void)) };
    text.filter(|t| !t.is_empty()).map(PathBuf::from)
}

#[cfg(not(windows))]
pub fn startup_dir() -> Option<PathBuf> {
    None
}

/// RAII COM apartment for the calling thread: initialises on
/// creation, uninitialises on drop (only if we initialised it;
/// `S_FALSE` = already initialised by someone else, still balanced
/// by one CoUninitialize per successful CoInitializeEx call).
#[cfg(windows)]
struct ComApartment {
    active: bool,
}

#[cfg(windows)]
impl ComApartment {
    fn init() -> Result<Self, String> {
        use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
        // SAFETY: no reserved pointer; apartment-threaded is what
        // shell link objects expect.
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        if hr.is_ok() {
            Ok(Self { active: true })
        } else {
            // RPC_E_CHANGED_MODE: another apartment model is already
            // active on this thread; COM objects still work, we just
            // must not uninitialise someone else's apartment.
            Ok(Self { active: false })
        }
    }
}

#[cfg(windows)]
impl Drop for ComApartment {
    fn drop(&mut self) {
        if self.active {
            // SAFETY: balances the successful CoInitializeEx above.
            unsafe { windows::Win32::System::Com::CoUninitialize() };
        }
    }
}

#[cfg(windows)]
fn create_shortcut_windows(spec: &ShortcutSpec) -> Result<(), String> {
    use crate::to_wide_null;
    use windows::core::{Interface, PCWSTR};
    use windows::Win32::System::Com::{CoCreateInstance, IPersistFile, CLSCTX_INPROC_SERVER};
    use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};

    if let Some(parent) = spec.link_path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("could not create {}: {e}", parent.display()))?;
    }
    let _apartment = ComApartment::init()?;
    // SAFETY: ShellLink CLSID + IShellLinkW IID are the documented
    // shell-link pair; in-process server, no aggregation.
    let link: IShellLinkW = unsafe { CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER) }
        .map_err(|e| format!("CoCreateInstance(ShellLink) failed: {e}"))?;

    let target = to_wide_null(&spec.target.to_string_lossy());
    let arguments = to_wide_null(&spec.arguments);
    let working_dir = to_wide_null(&spec.working_dir.to_string_lossy());
    let description = to_wide_null(&spec.description);
    // SAFETY: all buffers are valid NUL-terminated UTF-16 and
    // outlive each call; the COM object copies what it needs.
    unsafe {
        link.SetPath(PCWSTR(target.as_ptr()))
            .map_err(|e| format!("IShellLinkW::SetPath failed: {e}"))?;
        link.SetArguments(PCWSTR(arguments.as_ptr()))
            .map_err(|e| format!("IShellLinkW::SetArguments failed: {e}"))?;
        link.SetWorkingDirectory(PCWSTR(working_dir.as_ptr()))
            .map_err(|e| format!("IShellLinkW::SetWorkingDirectory failed: {e}"))?;
        link.SetDescription(PCWSTR(description.as_ptr()))
            .map_err(|e| format!("IShellLinkW::SetDescription failed: {e}"))?;
        if let Some(icon) = &spec.icon_path {
            let icon_wide = to_wide_null(&icon.to_string_lossy());
            link.SetIconLocation(PCWSTR(icon_wide.as_ptr()), spec.icon_index)
                .map_err(|e| format!("IShellLinkW::SetIconLocation failed: {e}"))?;
        }
        let persist: IPersistFile = link
            .cast()
            .map_err(|e| format!("IShellLinkW -> IPersistFile failed: {e}"))?;
        let link_path = to_wide_null(&spec.link_path.to_string_lossy());
        persist
            .Save(PCWSTR(link_path.as_ptr()), true)
            .map_err(|e| {
                format!(
                    "IPersistFile::Save({}) failed: {e}",
                    spec.link_path.display()
                )
            })?;
    }
    Ok(())
}

/// Core `ShortcutWriter` backed by COM (stub error off Windows).
#[derive(Debug, Default, Clone, Copy)]
pub struct ComShortcutWriter;

impl ShortcutWriter for ComShortcutWriter {
    fn create(&self, spec: &ShortcutSpec) -> Result<(), String> {
        #[cfg(windows)]
        {
            create_shortcut_windows(spec)
        }
        #[cfg(not(windows))]
        {
            let _ = spec;
            Err("Windows-only operation (stub build)".to_string())
        }
    }
    // remove(): core default (plain file delete) is correct here.
}

#[cfg(test)]
mod tests {
    #[cfg(not(windows))]
    use super::*;
    #[cfg(not(windows))]
    use std::path::Path;

    #[test]
    fn stub_is_honest_off_windows() {
        assert_eq!(crate::IS_WINDOWS, cfg!(windows));
        #[cfg(not(windows))]
        {
            assert!(startup_dir().is_none());
            let spec = ShortcutSpec {
                link_path: PathBuf::from("x.lnk"),
                target: PathBuf::from("app.exe"),
                arguments: String::new(),
                working_dir: PathBuf::from("."),
                description: "test".into(),
                icon_path: None,
                icon_index: 0,
            };
            assert!(ComShortcutWriter.create(&spec).is_err());
            // Removal of an absent shortcut is Ok(false) everywhere.
            assert_eq!(
                ComShortcutWriter.remove(Path::new("no-such-shortcut-rs.lnk")),
                Ok(false)
            );
        }
    }
}
