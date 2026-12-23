//! Windows FFI for Step 8 (pre-logon SYSTEM apply): WTS signed-in
//! guard, registry hive load/unload, SeBackup/SeRestore privilege
//! RAII, UAC elevation launcher, current-user identity.
//!
//! Decision logic lives in `wallpaper_core::preapply` behind
//! traits; this module is only the OS boundary. Off Windows every
//! entry point is an honest stub (unknown session / registry error
//! / not elevated), so core logic safely does nothing.
//!
//! **Honest label: untested-needs-Windows.** This code is
//! type-checked for `x86_64-pc-windows-msvc` from Linux
//! (`scripts/appcheck-windows.sh`); hive loading as SYSTEM, the WTS
//! guard at boot, and the UAC flow only prove out on a real PC
//! (plan Step 8 verification).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use wallpaper_core::log::Logger;
use wallpaper_core::preapply::{
    ElevationLauncher, ElevationOutcome, HiveRoot, PrelogonSetter, RegistryHive,
    RegistryPrelogonSetter, SessionChecker,
};

/// Signed-in guard via `WTSEnumerateSessionsW` (Python
/// `user_is_signed_in` parity: active/connected/disconnected
/// sessions count, session 0 and listen/reset/down/init do not;
/// unknown -> `None` -> caller does nothing).
#[derive(Debug, Default, Clone, Copy)]
pub struct WindowsSessionChecker;

impl SessionChecker for WindowsSessionChecker {
    fn signed_in(&self, user_name: &str) -> Option<bool> {
        #[cfg(windows)]
        {
            imp::user_is_signed_in(user_name)
        }
        #[cfg(not(windows))]
        {
            let _ = user_name;
            None
        }
    }
}

/// Registry hive access (`RegLoadKeyW` etc.). Privileges are
/// enabled by [`WindowsPrelogonSetter`] around the whole set.
#[derive(Debug, Default, Clone, Copy)]
pub struct WindowsRegistry;

impl RegistryHive for WindowsRegistry {
    fn open_user_hive(&self, sid: &str) -> Result<Box<dyn HiveRoot>, String> {
        #[cfg(windows)]
        {
            imp::open_user_hive(sid)
        }
        #[cfg(not(windows))]
        {
            let _ = sid;
            Err("Windows-only operation (stub build)".to_string())
        }
    }
    fn load_hive(&self, name: &str, ntuser_dat: &Path) -> Result<Box<dyn HiveRoot>, String> {
        #[cfg(windows)]
        {
            imp::load_hive(name, ntuser_dat)
        }
        #[cfg(not(windows))]
        {
            let _ = (name, ntuser_dat);
            Err("Windows-only operation (stub build)".to_string())
        }
    }
    fn unload_hive(&self, name: &str) -> Result<(), String> {
        #[cfg(windows)]
        {
            imp::unload_hive(name)
        }
        #[cfg(not(windows))]
        {
            let _ = name;
            Err("Windows-only operation (stub build)".to_string())
        }
    }
    fn profile_image_path(&self, sid: &str) -> Option<String> {
        #[cfg(windows)]
        {
            imp::profile_image_path(sid)
        }
        #[cfg(not(windows))]
        {
            let _ = sid;
            None
        }
    }
}

/// Prelogon setter: enable SeBackup/SeRestore (RAII, restored on
/// drop), then run the core registry/cache logic. Privilege
/// failure only logs and continues (Python parity: SYSTEM holds
/// them; if enabling fails the hive load error says so next).
pub struct WindowsPrelogonSetter {
    pub log: Arc<Logger>,
}

impl PrelogonSetter for WindowsPrelogonSetter {
    fn set_prelogon(&self, image: &Path, sid: &str, profile_path: &Path) -> bool {
        #[cfg(windows)]
        let _privileges = imp::enable_hive_privileges(&self.log);
        let registry = WindowsRegistry;
        let setter = RegistryPrelogonSetter {
            registry: &registry,
            log: &self.log,
        };
        setter.set_prelogon(image, sid, profile_path)
    }
}

/// UAC elevation via `ShellExecuteExW` verb `runas` + wait with a
/// hard timeout (section-4 rules; the elevated helper is this same
/// exe with `--register-preapply-task` / `--unregister-preapply-task`).
pub struct WindowsElevation {
    pub log: Arc<Logger>,
}

impl ElevationLauncher for WindowsElevation {
    fn is_elevated(&self) -> bool {
        #[cfg(windows)]
        {
            imp::is_elevated()
        }
        #[cfg(not(windows))]
        {
            false
        }
    }
    fn run_elevated(&self, exe: &Path, args: &[String]) -> ElevationOutcome {
        #[cfg(windows)]
        {
            imp::run_elevated(exe, args, &self.log)
        }
        #[cfg(not(windows))]
        {
            let _ = (exe, args);
            ElevationOutcome::Failed("Windows-only operation (stub build)".to_string())
        }
    }
}

/// Current user's identity for task registration: SID,
/// `DOMAIN\user`, profile folder (ProfileList, env fallback).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserIdentity {
    pub sid: String,
    pub user_name: String,
    pub profile_path: PathBuf,
}

pub fn current_user_identity(log: &Logger) -> Option<UserIdentity> {
    #[cfg(windows)]
    {
        imp::current_user_identity(log)
    }
    #[cfg(not(windows))]
    {
        let _ = log;
        None
    }
}

#[cfg(windows)]
mod imp {
    use super::{Logger, UserIdentity};
    use crate::to_wide_null;
    use std::path::{Path, PathBuf};
    use wallpaper_core::preapply::{HiveRoot, ProfileResolver, RegistryProfileResolver};
    use windows::core::{PCWSTR, PWSTR};
    use windows::Win32::Foundation::{
        CloseHandle, GetLastError, LocalFree, HANDLE, HLOCAL, WAIT_EVENT,
    };
    use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows::Win32::Security::{
        AdjustTokenPrivileges, GetTokenInformation, LookupAccountSidW, LookupPrivilegeValueW,
        TokenElevation, TokenUser, LUID_AND_ATTRIBUTES, PSID, SE_PRIVILEGE_ENABLED, SID_NAME_USE,
        TOKEN_ADJUST_PRIVILEGES, TOKEN_ELEVATION, TOKEN_PRIVILEGES, TOKEN_PRIVILEGES_ATTRIBUTES,
        TOKEN_QUERY, TOKEN_USER,
    };
    use windows::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegFlushKey, RegLoadKeyW, RegOpenKeyExW, RegQueryValueExW,
        RegSetValueExW, RegUnLoadKeyW, HKEY, HKEY_LOCAL_MACHINE, HKEY_USERS, KEY_QUERY_VALUE,
        KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ,
    };
    use windows::Win32::System::RemoteDesktop::{
        WTSEnumerateSessionsW, WTSFreeMemory, WTSQuerySessionInformationW, WTSUserName,
    };
    use windows::Win32::System::Threading::{
        GetCurrentProcess, GetExitCodeProcess, OpenProcessToken, TerminateProcess,
        WaitForSingleObject,
    };
    use windows::Win32::UI::Shell::{
        ShellExecuteExW, SEE_MASK_NOCLOSEPROCESS, SEE_MASK_NO_CONSOLE, SHELLEXECUTEINFOW,
    };
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    use super::ElevationOutcome;

    // ---------------------------------------------------------------
    // Privileges RAII
    // ---------------------------------------------------------------

    /// `TOKEN_PRIVILEGES` with room for two privileges (the windows
    /// crate type only models one).
    #[repr(C)]
    struct TokenPrivileges2 {
        count: u32,
        privileges: [LUID_AND_ATTRIBUTES; 2],
    }

    /// Enables SeBackup/SeRestore on creation, disables them and
    /// closes the token handle on drop.
    pub struct PrivilegeGuard {
        token: HANDLE,
        privileges: TokenPrivileges2,
    }

    impl Drop for PrivilegeGuard {
        fn drop(&mut self) {
            for privilege in &mut self.privileges.privileges {
                privilege.Attributes = TOKEN_PRIVILEGES_ATTRIBUTES(0);
            }
            // SAFETY: token handle owned by this guard; the struct
            // layout matches TOKEN_PRIVILEGES with count 2.
            unsafe {
                let _ = AdjustTokenPrivileges(
                    self.token,
                    false,
                    Some(&self.privileges as *const TokenPrivileges2 as *const TOKEN_PRIVILEGES),
                    0,
                    None,
                    None,
                );
                let _ = CloseHandle(self.token);
            }
        }
    }

    pub fn enable_hive_privileges(log: &Logger) -> Option<PrivilegeGuard> {
        // SAFETY: GetCurrentProcess returns a pseudo-handle that
        // must not be closed; OpenProcessToken writes a real handle
        // we own and close in the guard's Drop.
        unsafe {
            let mut token = HANDLE::default();
            if let Err(e) = OpenProcessToken(
                GetCurrentProcess(),
                TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
                &mut token,
            ) {
                log.warning(&format!(
                    "Preapply: OpenProcessToken failed, hive load may fail: {e}"
                ));
                return None;
            }
            let mut privileges = TokenPrivileges2 {
                count: 2,
                privileges: [LUID_AND_ATTRIBUTES::default(); 2],
            };
            for (slot, name) in privileges
                .privileges
                .iter_mut()
                .zip(["SeBackupPrivilege", "SeRestorePrivilege"])
            {
                let wide = to_wide_null(name);
                if let Err(e) =
                    LookupPrivilegeValueW(PCWSTR::null(), PCWSTR(wide.as_ptr()), &mut slot.Luid)
                {
                    log.warning(&format!(
                        "Preapply: LookupPrivilegeValueW({name}) failed: {e}"
                    ));
                    let _ = CloseHandle(token);
                    return None;
                }
                slot.Attributes = SE_PRIVILEGE_ENABLED;
            }
            let guard = PrivilegeGuard { token, privileges };
            // SAFETY: see Drop; buffer length 0 = no previous state.
            if let Err(e) = AdjustTokenPrivileges(
                guard.token,
                false,
                Some(&guard.privileges as *const TokenPrivileges2 as *const TOKEN_PRIVILEGES),
                0,
                None,
                None,
            ) {
                log.warning(&format!(
                    "Preapply: AdjustTokenPrivileges failed, hive load may fail: {e}"
                ));
                return None; // guard Drop closes the token
            }
            // AdjustTokenPrivileges returns TRUE even when a
            // privilege was not assigned; last-error tells the truth.
            let last = GetLastError();
            if last.0 == 1300 {
                // ERROR_NOT_ALL_ASSIGNED
                log.warning(
                    "Preapply: SeBackup/SeRestore not all assigned (not SYSTEM?); \
                     hive load may fail.",
                );
            } else {
                log.info("Preapply: SeBackup/SeRestore privileges enabled.");
            }
            Some(guard)
        }
    }

    // ---------------------------------------------------------------
    // Registry hive
    // ---------------------------------------------------------------

    /// RAII registry key handle (RegCloseKey on drop).
    struct RegKey(HKEY);

    impl Drop for RegKey {
        fn drop(&mut self) {
            // SAFETY: handle from RegOpen/CreateKeyExW, closed once.
            unsafe {
                let _ = RegCloseKey(self.0);
            }
        }
    }

    struct WindowsHiveRoot {
        root: RegKey,
    }

    fn query_string(key: HKEY, name: &str) -> Option<String> {
        let wide_name = to_wide_null(name);
        let mut size: u32 = 0;
        // SAFETY: size query first (null data), then a buffer of
        // exactly that size; both calls use the same name buffer.
        unsafe {
            let status = RegQueryValueExW(
                key,
                PCWSTR(wide_name.as_ptr()),
                None,
                None,
                None,
                Some(&mut size),
            );
            if status.0 != 0 || size == 0 {
                return None;
            }
            let mut buffer = vec![0u8; size as usize];
            let status = RegQueryValueExW(
                key,
                PCWSTR(wide_name.as_ptr()),
                None,
                None,
                Some(buffer.as_mut_ptr()),
                Some(&mut size),
            );
            if status.0 != 0 {
                return None;
            }
            buffer.truncate(size as usize);
            let units: Vec<u16> = buffer
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_le_bytes(*c))
                .collect();
            let text = String::from_utf16_lossy(&units);
            Some(text.trim_end_matches('\0').to_string())
        }
    }

    impl HiveRoot for WindowsHiveRoot {
        fn get_string(&self, subkey: &str, name: &str) -> Option<String> {
            let wide_subkey = to_wide_null(subkey);
            let mut key = HKEY::default();
            // SAFETY: wide_subkey outlives the call; key closed by RAII.
            let status = unsafe {
                RegOpenKeyExW(
                    self.root.0,
                    PCWSTR(wide_subkey.as_ptr()),
                    None,
                    KEY_QUERY_VALUE,
                    &mut key,
                )
            };
            if status.0 != 0 {
                return None;
            }
            let key = RegKey(key);
            query_string(key.0, name)
        }

        fn set_string(&self, subkey: &str, name: &str, value: &str) -> Result<(), String> {
            let wide_subkey = to_wide_null(subkey);
            let mut key = HKEY::default();
            // SAFETY: as above; CreateKeyEx creates or opens.
            let status = unsafe {
                RegCreateKeyExW(
                    self.root.0,
                    PCWSTR(wide_subkey.as_ptr()),
                    None,
                    PCWSTR::null(),
                    REG_OPTION_NON_VOLATILE,
                    KEY_SET_VALUE | KEY_QUERY_VALUE,
                    None,
                    &mut key,
                    None,
                )
            };
            if status.0 != 0 {
                return Err(format!(
                    "RegCreateKeyExW({subkey}) failed (error {})",
                    status.0
                ));
            }
            let key = RegKey(key);
            let wide_name = to_wide_null(name);
            let wide_value = to_wide_null(value);
            let bytes: Vec<u8> = wide_value
                .iter()
                .flat_map(|unit| unit.to_le_bytes())
                .collect();
            // SAFETY: name/value buffers outlive the call; byte
            // length includes the NUL terminator (REG_SZ contract).
            let status = unsafe {
                RegSetValueExW(
                    key.0,
                    PCWSTR(wide_name.as_ptr()),
                    None,
                    REG_SZ,
                    Some(&bytes),
                )
            };
            if status.0 != 0 {
                return Err(format!(
                    "RegSetValueExW({subkey}\\{name}) failed (error {})",
                    status.0
                ));
            }
            Ok(())
        }

        fn flush(&self) -> Result<(), String> {
            // SAFETY: root handle owned by this struct.
            let status = unsafe { RegFlushKey(self.root.0) };
            if status.0 != 0 {
                Err(format!("RegFlushKey failed (error {})", status.0))
            } else {
                Ok(())
            }
        }
    }

    fn open_hku(subkey: &str) -> Result<Box<dyn HiveRoot>, String> {
        let wide = to_wide_null(subkey);
        let mut key = HKEY::default();
        // SAFETY: wide outlives the call; handle owned by RegKey.
        let status = unsafe {
            RegOpenKeyExW(
                HKEY_USERS,
                PCWSTR(wide.as_ptr()),
                None,
                KEY_SET_VALUE | KEY_QUERY_VALUE,
                &mut key,
            )
        };
        if status.0 != 0 {
            return Err(format!(
                "RegOpenKeyExW(HKU\\{subkey}) failed (error {})",
                status.0
            ));
        }
        Ok(Box::new(WindowsHiveRoot { root: RegKey(key) }))
    }

    pub fn open_user_hive(sid: &str) -> Result<Box<dyn HiveRoot>, String> {
        open_hku(sid)
    }

    pub fn load_hive(name: &str, ntuser_dat: &Path) -> Result<Box<dyn HiveRoot>, String> {
        let wide_name = to_wide_null(name);
        let wide_file = to_wide_null(&ntuser_dat.to_string_lossy());
        // SAFETY: both buffers outlive the call. Requires
        // SeBackup/SeRestore (enabled by the setter guard).
        let status = unsafe {
            RegLoadKeyW(
                HKEY_USERS,
                PCWSTR(wide_name.as_ptr()),
                PCWSTR(wide_file.as_ptr()),
            )
        };
        if status.0 != 0 {
            return Err(format!(
                "RegLoadKeyW({}, {}) failed (error {})",
                name,
                ntuser_dat.display(),
                status.0
            ));
        }
        match open_hku(name) {
            Ok(root) => Ok(root),
            Err(e) => {
                // Do not leave a loaded hive behind on open failure.
                let _ = unload_hive(name);
                Err(e)
            }
        }
    }

    pub fn unload_hive(name: &str) -> Result<(), String> {
        let wide = to_wide_null(name);
        // SAFETY: wide outlives the call; caller dropped the root.
        let status = unsafe { RegUnLoadKeyW(HKEY_USERS, PCWSTR(wide.as_ptr())) };
        if status.0 != 0 {
            Err(format!(
                "RegUnLoadKeyW(HKU\\{name}) failed (error {})",
                status.0
            ))
        } else {
            Ok(())
        }
    }

    pub fn profile_image_path(sid: &str) -> Option<String> {
        let subkey = format!("SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion\\ProfileList\\{sid}");
        let wide = to_wide_null(&subkey);
        let mut key = HKEY::default();
        // SAFETY: wide outlives the call; handle owned by RegKey.
        let status = unsafe {
            RegOpenKeyExW(
                HKEY_LOCAL_MACHINE,
                PCWSTR(wide.as_ptr()),
                None,
                KEY_QUERY_VALUE,
                &mut key,
            )
        };
        if status.0 != 0 {
            return None;
        }
        let key = RegKey(key);
        query_string(key.0, "ProfileImagePath")
    }

    // ---------------------------------------------------------------
    // WTS signed-in guard
    // ---------------------------------------------------------------

    pub fn user_is_signed_in(user_name: &str) -> Option<bool> {
        let target = user_name
            .rsplit('\\')
            .next()
            .unwrap_or("")
            .trim()
            .to_lowercase();
        if target.is_empty() {
            return None;
        }
        // SAFETY: WTSEnumerateSessionsW allocates the session array;
        // freed with WTSFreeMemory on every path below. Session
        // info buffers likewise.
        unsafe {
            let mut sessions: *mut windows::Win32::System::RemoteDesktop::WTS_SESSION_INFOW =
                std::ptr::null_mut();
            let mut count: u32 = 0;
            if WTSEnumerateSessionsW(None, 0, 1, &mut sessions, &mut count).is_err() {
                return None; // unknown: caller does nothing
            }
            let slice = if sessions.is_null() {
                &[][..]
            } else {
                std::slice::from_raw_parts(sessions, count as usize)
            };
            let mut found = false;
            for info in slice {
                // WTSActive=0, Connected=1, ConnectQuery=2, Shadow=3,
                // Disconnected=4: the user session exists. Listen/
                // Reset/Down/Init and services session 0 do not count.
                if info.SessionId == 0 || !(0..=4).contains(&info.State.0) {
                    continue;
                }
                let mut buffer = PWSTR::null();
                let mut size: u32 = 0;
                if WTSQuerySessionInformationW(
                    None,
                    info.SessionId,
                    WTSUserName,
                    &mut buffer,
                    &mut size,
                )
                .is_err()
                {
                    continue;
                }
                let name = buffer.to_string().unwrap_or_default();
                WTSFreeMemory(buffer.as_ptr() as *mut core::ffi::c_void);
                if name.trim().to_lowercase() == target {
                    found = true;
                    break;
                }
            }
            if !sessions.is_null() {
                WTSFreeMemory(sessions as *mut core::ffi::c_void);
            }
            Some(found)
        }
    }

    // ---------------------------------------------------------------
    // Elevation + identity
    // ---------------------------------------------------------------

    pub fn is_elevated() -> bool {
        // SAFETY: token handle owned here, closed before return.
        unsafe {
            let mut token = HANDLE::default();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
                return false;
            }
            let mut elevation = TOKEN_ELEVATION::default();
            let mut returned: u32 = 0;
            let ok = GetTokenInformation(
                token,
                TokenElevation,
                Some(&mut elevation as *mut TOKEN_ELEVATION as *mut core::ffi::c_void),
                std::mem::size_of::<TOKEN_ELEVATION>() as u32,
                &mut returned,
            )
            .is_ok();
            let _ = CloseHandle(token);
            ok && elevation.TokenIsElevated != 0
        }
    }

    pub fn run_elevated(exe: &Path, args: &[String], log: &Logger) -> ElevationOutcome {
        let verb = to_wide_null("runas");
        let file = to_wide_null(&exe.to_string_lossy());
        let params_text = args
            .iter()
            .map(|a| wallpaper_core::tasks::quote_argument(a))
            .collect::<Vec<_>>()
            .join(" ");
        let params = to_wide_null(&params_text);
        let directory = exe
            .parent()
            .map(|p| to_wide_null(&p.to_string_lossy()))
            .unwrap_or_else(|| to_wide_null("."));
        let mut info = SHELLEXECUTEINFOW {
            cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NO_CONSOLE,
            lpVerb: PCWSTR(verb.as_ptr()),
            lpFile: PCWSTR(file.as_ptr()),
            lpParameters: PCWSTR(params.as_ptr()),
            lpDirectory: PCWSTR(directory.as_ptr()),
            nShow: SW_SHOWNORMAL.0,
            ..Default::default()
        };
        log.info(&format!(
            "Requesting elevation (UAC): {} {params_text}",
            exe.display()
        ));
        // SAFETY: all string buffers outlive the call; hProcess is
        // owned by us on success (NOCLOSEPROCESS) and closed below.
        let result = unsafe { ShellExecuteExW(&mut info) };
        if let Err(e) = result {
            // ERROR_CANCELLED (1223) as HRESULT 0x800704C7 = user
            // clicked "No" on the UAC prompt.
            if e.code().0 == 0x8007_04C7u32 as i32 {
                log.warning("UAC prompt declined by user.");
                return ElevationOutcome::Declined;
            }
            return ElevationOutcome::Failed(format!("ShellExecuteExW(runas) failed: {e}"));
        }
        let process = info.hProcess;
        if process.is_invalid() {
            return ElevationOutcome::Failed(
                "ShellExecuteExW returned no process handle".to_string(),
            );
        }
        // Hard timeout (section-4 rules): the helper is a quick
        // schtasks call; 5 minutes also covers a slow UAC decision
        // made before the process even started... the wait starts
        // after approval, so this is generous.
        // SAFETY: process handle owned by us.
        let wait = unsafe { WaitForSingleObject(process, 300_000) };
        if wait != WAIT_EVENT(0) {
            // WAIT_TIMEOUT or failure: kill, never hang forever.
            unsafe {
                let _ = TerminateProcess(process, 1);
                let _ = CloseHandle(process);
            }
            return ElevationOutcome::Failed(format!(
                "elevated helper timed out (wait result {})",
                wait.0
            ));
        }
        let mut exit_code: u32 = 0;
        // SAFETY: process handle owned by us, process has exited.
        let code = unsafe {
            let ok = GetExitCodeProcess(process, &mut exit_code).is_ok();
            let _ = CloseHandle(process);
            ok.then_some(exit_code as i32)
        };
        log.info(&format!("Elevated helper finished, exit {code:?}."));
        ElevationOutcome::Completed(code)
    }

    pub fn current_user_identity(log: &Logger) -> Option<UserIdentity> {
        // SAFETY: token handle owned here; buffers sized by the
        // documented two-call pattern; SID string LocalFree'd.
        unsafe {
            let mut token = HANDLE::default();
            if let Err(e) = OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) {
                log.warning(&format!("Identity: OpenProcessToken failed: {e}"));
                return None;
            }
            let mut size: u32 = 0;
            let _ = GetTokenInformation(token, TokenUser, None, 0, &mut size);
            if size == 0 {
                let _ = CloseHandle(token);
                log.warning("Identity: GetTokenInformation size query failed.");
                return None;
            }
            let mut buffer = vec![0u8; size as usize];
            let ok = GetTokenInformation(
                token,
                TokenUser,
                Some(buffer.as_mut_ptr() as *mut core::ffi::c_void),
                size,
                &mut size,
            )
            .is_ok();
            let _ = CloseHandle(token);
            if !ok {
                log.warning("Identity: GetTokenInformation(TokenUser) failed.");
                return None;
            }
            let token_user = &*(buffer.as_ptr() as *const TOKEN_USER);
            let sid: PSID = token_user.User.Sid;

            let mut sid_text = PWSTR::null();
            if ConvertSidToStringSidW(sid, &mut sid_text).is_err() {
                log.warning("Identity: ConvertSidToStringSidW failed.");
                return None;
            }
            let sid_string = sid_text.to_string().unwrap_or_default();
            LocalFree(Some(HLOCAL(sid_text.as_ptr() as *mut core::ffi::c_void)));
            if sid_string.is_empty() {
                return None;
            }

            // DOMAIN\user via LookupAccountSidW (two-call sizing).
            let mut name_len: u32 = 0;
            let mut domain_len: u32 = 0;
            let mut use_kind = SID_NAME_USE::default();
            let _ = LookupAccountSidW(
                PCWSTR::null(),
                sid,
                None,
                &mut name_len,
                None,
                &mut domain_len,
                &mut use_kind,
            );
            let mut name_buf = vec![0u16; name_len.max(1) as usize];
            let mut domain_buf = vec![0u16; domain_len.max(1) as usize];
            let user_name = if LookupAccountSidW(
                PCWSTR::null(),
                sid,
                Some(PWSTR(name_buf.as_mut_ptr())),
                &mut name_len,
                Some(PWSTR(domain_buf.as_mut_ptr())),
                &mut domain_len,
                &mut use_kind,
            )
            .is_ok()
            {
                let name = String::from_utf16_lossy(&name_buf)
                    .trim_end_matches('\0')
                    .to_string();
                let domain = String::from_utf16_lossy(&domain_buf)
                    .trim_end_matches('\0')
                    .to_string();
                if domain.is_empty() {
                    name
                } else {
                    format!("{domain}\\{name}")
                }
            } else {
                std::env::var("USERNAME").unwrap_or_default()
            };
            if user_name.is_empty() {
                log.warning("Identity: could not resolve user name.");
                return None;
            }

            let registry = super::WindowsRegistry;
            let resolver = RegistryProfileResolver {
                registry: &registry,
            };
            let profile_path = resolver
                .profile_path(&sid_string)
                .or_else(|| std::env::var_os("USERPROFILE").map(PathBuf::from))
                .unwrap_or_default();
            Some(UserIdentity {
                sid: sid_string,
                user_name,
                profile_path,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    #[cfg(not(windows))]
    use super::*;

    #[test]
    fn stubs_are_honest_off_windows() {
        #[cfg(not(windows))]
        {
            // Unknown session -> preapply does nothing (safe).
            assert_eq!(WindowsSessionChecker.signed_in("PC\\user"), None);
            assert!(WindowsRegistry.open_user_hive("S-1-5-21-1").is_err());
            assert_eq!(WindowsRegistry.profile_image_path("S-1-5-21-1"), None);
            let log = Arc::new(Logger::new(
                std::env::temp_dir().join("pw-rs-win-test.log"),
                false,
                false,
            ));
            let elevation = WindowsElevation {
                log: Arc::clone(&log),
            };
            assert!(!elevation.is_elevated());
            assert!(matches!(
                elevation.run_elevated(Path::new("app.exe"), &[]),
                ElevationOutcome::Failed(_)
            ));
            assert!(current_user_identity(&log).is_none());
        }
    }
}
