//! Privilege state of the Argus process itself.

#[cfg(windows)]
use windows::Win32::Foundation::{HANDLE, LUID};
#[cfg(windows)]
use windows::Win32::Security::{
    AdjustTokenPrivileges, GetTokenInformation, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW,
    SE_DEBUG_NAME, SE_PRIVILEGE_ENABLED, TOKEN_ADJUST_PRIVILEGES, TOKEN_ELEVATION,
    TOKEN_ELEVATION_TYPE, TOKEN_LINKED_TOKEN, TOKEN_PRIVILEGES, TOKEN_QUERY, TokenElevation,
    TokenElevationType, TokenElevationTypeFull, TokenLinkedToken,
};
#[cfg(windows)]
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThread, HIGH_PRIORITY_CLASS, OpenProcessToken, SetPriorityClass,
    SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
};
#[cfg(windows)]
use windows::core::PCWSTR;

#[cfg(windows)]
use crate::util::OwnedHandle;

/// Whether this process runs with an elevated (administrator) token.
#[cfg(windows)]
pub fn is_elevated() -> bool {
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let token = OwnedHandle(token);
        let mut elevation = TOKEN_ELEVATION::default();
        let mut len = 0u32;
        GetTokenInformation(
            token.0,
            TokenElevation,
            Some((&mut elevation as *mut TOKEN_ELEVATION).cast()),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut len,
        )
        .is_ok()
            && elevation.TokenIsElevated != 0
    }
}

/// The account's standard token while this process runs elevated with a split
/// token (an administrator who accepted UAC): what Argus started without
/// elevation would hold. Without `SeTcbPrivilege` Windows hands it out at the
/// identification level, enough for `AccessCheck` but not to act as. `None`
/// when the process is not elevated or has no linked token (UAC off, the
/// built-in Administrator, another account's credentials).
#[cfg(windows)]
pub(crate) fn standard_token() -> Option<OwnedHandle> {
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).ok()?;
        let token = OwnedHandle(token);
        let mut kind = TOKEN_ELEVATION_TYPE::default();
        let mut len = 0u32;
        GetTokenInformation(
            token.0,
            TokenElevationType,
            Some((&mut kind as *mut TOKEN_ELEVATION_TYPE).cast()),
            std::mem::size_of::<TOKEN_ELEVATION_TYPE>() as u32,
            &mut len,
        )
        .ok()?;
        if kind != TokenElevationTypeFull {
            return None;
        }
        let mut linked = TOKEN_LINKED_TOKEN::default();
        GetTokenInformation(
            token.0,
            TokenLinkedToken,
            Some((&mut linked as *mut TOKEN_LINKED_TOKEN).cast()),
            std::mem::size_of::<TOKEN_LINKED_TOKEN>() as u32,
            &mut len,
        )
        .ok()?;
        Some(OwnedHandle(linked.LinkedToken))
    }
}

/// Enables SeDebugPrivilege when the token holds it (i.e. when elevated), which
/// lets us open nearly every process. Returns whether it is now enabled.
#[cfg(windows)]
pub fn enable_debug_privilege() -> bool {
    enable_privilege(SE_DEBUG_NAME)
}

#[cfg(windows)]
fn enable_privilege(name: PCWSTR) -> bool {
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
            &mut token,
        )
        .is_err()
        {
            return false;
        }
        let token = OwnedHandle(token);
        let mut luid = LUID::default();
        if LookupPrivilegeValueW(PCWSTR::null(), name, &mut luid).is_err() {
            return false;
        }
        let tp = TOKEN_PRIVILEGES {
            PrivilegeCount: 1,
            Privileges: [LUID_AND_ATTRIBUTES {
                Luid: luid,
                Attributes: SE_PRIVILEGE_ENABLED,
            }],
        };
        // AdjustTokenPrivileges "succeeds" with ERROR_NOT_ALL_ASSIGNED when the
        // privilege is absent, so check the thread's last error as well.
        AdjustTokenPrivileges(token.0, false, Some(&tp), 0, None, None).is_ok()
            && windows::Win32::Foundation::GetLastError().is_ok()
    }
}

/// Runs Argus at high priority so it stays responsive when the machine is
/// saturated — exactly when people reach for a task manager.
#[cfg(windows)]
pub fn raise_self_priority() {
    unsafe {
        let _ = SetPriorityClass(GetCurrentProcess(), HIGH_PRIORITY_CLASS);
    }
}

/// Drops a background worker thread one notch below the UI thread inside a
/// `HIGH_PRIORITY_CLASS` process (base priority 12 vs 13): it still preempts
/// ordinary (`NORMAL` / `ABOVE_NORMAL`) processes under saturation, while
/// yielding immediately to Argus's own interactive UI thread.
#[cfg(windows)]
pub fn lower_current_thread_priority() {
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }
}
/// Whether this process runs as root. macOS has no elevated token: the
/// effective user is either root or an ordinary account.
#[cfg(not(windows))]
pub fn is_elevated() -> bool {
    unsafe extern "C" {
        fn geteuid() -> u32;
    }
    unsafe { geteuid() == 0 }
}

/// There is no SeDebugPrivilege here; nothing is enabled.
#[cfg(not(windows))]
pub fn enable_debug_privilege() -> bool {
    false
}

/// Running at a high priority is the scheduler's business on macOS; a task
/// manager does not ask for it.
#[cfg(not(windows))]
pub fn raise_self_priority() {}

/// The process keeps its ordinary priority on macOS, so its worker threads
/// have nothing to step down from.
#[cfg(not(windows))]
pub fn lower_current_thread_priority() {}
