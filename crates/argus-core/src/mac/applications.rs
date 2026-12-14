//! Which application a process works for.
//!
//! An application is seldom one process: it starts helpers of its own, and
//! the system starts services for it (a page Safari shows is a process of
//! WebKit's). launchd is the parent of most of those, so the process tree
//! does not tell whose they are; macOS keeps that apart, as the process
//! responsible for another, to know whom to ask for permissions.

use std::{
    ffi::{CStr, c_char, c_int, c_void},
    sync::{Arc, LazyLock},
};

use crate::mac_proc::{process_identity, process_path};

type Responsible = unsafe extern "C" fn(c_int) -> c_int;

unsafe extern "C" {
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
}

/// Looked up rather than linked against: Apple documents it nowhere, and
/// without it the processes are only not grouped.
static RESPONSIBLE: LazyLock<Option<Responsible>> = LazyLock::new(|| {
    const RTLD_DEFAULT: *mut c_void = -2isize as *mut c_void;
    const NAME: &CStr = c"responsibility_get_pid_responsible_for_pid";
    // SAFETY: the symbol is looked up by name in what is already loaded, and
    // is a function of this signature.
    unsafe {
        let symbol = dlsym(RTLD_DEFAULT, NAME.as_ptr());
        (!symbol.is_null()).then(|| std::mem::transmute::<*mut c_void, Responsible>(symbol))
    }
});

/// The application instance a process belongs to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Application {
    /// Its process and when that started: one opened twice is two rows.
    pub(super) id: Arc<str>,
    /// Where its program is.
    pub(super) path: Arc<str>,
    /// The process is the application itself.
    pub(super) main: bool,
}

/// The application `pid`, running `path`, works for. None for a program of
/// its own, such as what a terminal runs, and for another account's process,
/// of which macOS does not tell.
pub(super) fn application_of(pid: u32, birth_ms: i64, path: &str) -> Option<Application> {
    let responsible = (*RESPONSIBLE)?;
    // SAFETY: it takes any number and answers with a process or an error.
    let lead = unsafe { responsible(c_int::try_from(pid).ok()?) };
    let lead = u32::try_from(lead).ok().filter(|lead| *lead > 0)?;
    let main = lead == pid;
    let (lead_birth, lead_path) = if main {
        (birth_ms, path.to_owned())
    } else {
        (process_identity(lead)?.birth_ms, process_path(lead)?)
    };
    let bundle = bundle(&lead_path)?;
    (main || works_for(path, bundle)).then(|| Application {
        id: format!("{lead}:{lead_birth}").into(),
        path: lead_path.as_str().into(),
        main,
    })
}

/// The outermost application a program is in, as its folder.
pub(super) fn bundle(path: &str) -> Option<&str> {
    path.find(".app/").map(|at| &path[..at + ".app".len()])
}

/// Whether a program is the application's own, or a service or extension the
/// system runs on its behalf, rather than another program it started.
fn works_for(path: &str, bundle: &str) -> bool {
    path.strip_prefix(bundle)
        .is_some_and(|rest| rest.starts_with('/'))
        || path.contains(".xpc/")
        || path.contains(".appex/")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_applications_helpers_and_services_are_told_from_what_it_runs() {
        let browser = bundle("/Applications/Browser.app/Contents/MacOS/Browser").unwrap();
        assert_eq!(browser, "/Applications/Browser.app");
        for path in [
            "/Applications/Browser.app/Contents/Frameworks/Helper.app/Contents/MacOS/Helper",
            "/System/Library/Frameworks/WebKit.framework/XPCServices/GPU.xpc/Contents/MacOS/GPU",
            "/Applications/Other.app/Contents/PlugIns/Share.appex/Contents/MacOS/Share",
        ] {
            assert!(works_for(path, browser), "{path}");
        }
        for path in [
            "/bin/zsh",
            "/Applications/Other.app/Contents/MacOS/Other",
            "/Applications/Browser.app.old/Contents/MacOS/Browser",
        ] {
            assert!(!works_for(path, browser), "{path}");
        }
        assert_eq!(bundle("/usr/libexec/logd"), None);
    }

    #[test]
    fn this_test_is_no_application() {
        let pid = std::process::id();
        let path = process_path(pid).unwrap();
        assert!(RESPONSIBLE.is_some());
        assert_eq!(application_of(pid, 1, &path), None);
    }
}
