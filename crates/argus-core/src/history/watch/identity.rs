//! A watched program is identified from the validated process handle (on macOS
//! the PID with its start time), never a UI label.
use super::WatchError;
use crate::identity::UnixBirthMs;
#[cfg(windows)]
use crate::identity::{NtBirthTicks, ProcessBirthMs};
#[cfg(windows)]
use crate::util::{OwnedHandle, filetime_ticks};
use serde::{Deserialize, Serialize};
#[cfg(windows)]
use windows::{
    Win32::{
        Foundation::{FILETIME, WAIT_OBJECT_0, WAIT_TIMEOUT},
        System::Threading::{
            GetProcessTimes, OpenProcess, PROCESS_NAME_FORMAT, PROCESS_NAME_NATIVE,
            PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, QueryFullProcessImageNameW,
            WaitForSingleObject,
        },
    },
    core::PWSTR,
};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProgramIdentity {
    /// The native image path avoids conflating two executables with the same basename.
    pub native_path: String,
    pub display_path: String,
}

impl ProgramIdentity {
    pub fn valid(&self) -> bool {
        [&self.native_path, &self.display_path].iter().all(|path| {
            !path.is_empty() && path.encode_utf16().count() < 32768 && !path.contains('\0')
        })
    }

    /// Exact native identity is deliberately conservative around case-sensitive directories.
    pub fn same_program(&self, other: &Self) -> bool {
        self.native_path == other.native_path
    }
}

#[cfg(windows)]
pub(super) struct Instance {
    handle: OwnedHandle,
}

/// Nothing holds a PID here: the instance is asked for by its start time
/// each time, and for the program it ran when it was opened. It can become
/// another one (`exec`), which is then no longer watched under this.
#[cfg(target_os = "macos")]
pub(super) struct Instance {
    pid: u32,
    birth_ms: i64,
    version: Option<i32>,
    path: Option<String>,
}

#[cfg(not(any(windows, target_os = "macos")))]
pub(super) struct Instance;

/// Changes when the process becomes another program, as it can on macOS
/// alone: what was found out about the one before does not hold for it.
pub(super) fn program_version(pid: u32) -> Option<i32> {
    #[cfg(target_os = "macos")]
    return crate::mac_proc::process_version(pid);
    #[cfg(not(target_os = "macos"))]
    {
        let _ = pid;
        None
    }
}

#[cfg(windows)]
fn error(error: windows::core::Error) -> WatchError {
    match error.code().0 as u32 {
        0x80070005 => WatchError::Access,
        _ => WatchError::Identity,
    }
}

impl Instance {
    #[cfg(windows)]
    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) fn from_handle(handle: OwnedHandle) -> Self {
        Self { handle }
    }

    #[cfg(windows)]
    pub(super) fn open(pid: u32, created: UnixBirthMs) -> Result<Self, WatchError> {
        if pid == 0 {
            return Err(WatchError::Identity);
        }
        let handle = OwnedHandle(
            unsafe {
                OpenProcess(
                    PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                    false,
                    pid,
                )
            }
            .map_err(error)?,
        );
        let (mut birth, mut exited, mut kernel, mut user) = Default::default();
        unsafe { GetProcessTimes(handle.0, &mut birth, &mut exited, &mut kernel, &mut user) }
            .map_err(error)?;
        let birth: FILETIME = birth;
        if NtBirthTicks(filetime_ticks(birth)).to_birth_ms() != ProcessBirthMs::from(created)
            || unsafe { WaitForSingleObject(handle.0, 0) } != WAIT_TIMEOUT
        {
            return Err(WatchError::Identity);
        }
        Ok(Self { handle })
    }

    #[cfg(target_os = "macos")]
    pub(super) fn open(pid: u32, created: UnixBirthMs) -> Result<Self, WatchError> {
        let instance = Self {
            pid,
            birth_ms: created.get(),
            version: program_version(pid),
            path: crate::mac_proc::process_path(pid),
        };
        if pid == 0 || !instance.runs() {
            return Err(WatchError::Identity);
        }
        Ok(instance)
    }

    /// Still there, with the same program: started over in its place, or
    /// moved away under it, that is the same one.
    #[cfg(target_os = "macos")]
    fn runs(&self) -> bool {
        crate::mac_proc::process_identity(self.pid)
            .is_some_and(|process| process.birth_ms == self.birth_ms)
            && (program_version(self.pid) == self.version
                || crate::mac_proc::process_path(self.pid) == self.path)
    }

    #[cfg(not(any(windows, target_os = "macos")))]
    pub(super) fn open(_pid: u32, _created: UnixBirthMs) -> Result<Self, WatchError> {
        Err(WatchError::UnsupportedPlatform)
    }

    #[cfg(windows)]
    pub(super) fn program(&self) -> Result<ProgramIdentity, WatchError> {
        fn image(handle: &OwnedHandle, flags: PROCESS_NAME_FORMAT) -> Result<String, WatchError> {
            let mut buffer = vec![0u16; 32768];
            let mut length = buffer.len() as u32;
            unsafe {
                QueryFullProcessImageNameW(handle.0, flags, PWSTR(buffer.as_mut_ptr()), &mut length)
            }
            .map_err(error)?;
            String::from_utf16(&buffer[..length as usize]).map_err(|_| WatchError::Identity)
        }
        let identity = ProgramIdentity {
            native_path: image(&self.handle, PROCESS_NAME_NATIVE)?,
            display_path: image(&self.handle, PROCESS_NAME_FORMAT(0))?,
        };
        if !identity.valid() || unsafe { WaitForSingleObject(self.handle.0, 0) } != WAIT_TIMEOUT {
            return Err(WatchError::Identity);
        }
        Ok(identity)
    }

    /// The system knows one path of a program, every link in it resolved.
    #[cfg(target_os = "macos")]
    pub(super) fn program(&self) -> Result<ProgramIdentity, WatchError> {
        let path = crate::mac_proc::process_path(self.pid).ok_or(WatchError::Identity)?;
        let identity = ProgramIdentity {
            native_path: path.clone(),
            display_path: path,
        };
        // Asked last: the path is the instance's if it still runs.
        if !identity.valid() || !self.runs() {
            return Err(WatchError::Identity);
        }
        Ok(identity)
    }

    #[cfg(not(any(windows, target_os = "macos")))]
    pub(super) fn program(&self) -> Result<ProgramIdentity, WatchError> {
        Err(WatchError::UnsupportedPlatform)
    }

    #[cfg(windows)]
    pub(super) fn has_exited(&self) -> Option<bool> {
        match unsafe { WaitForSingleObject(self.handle.0, 0) } {
            WAIT_TIMEOUT => Some(false),
            WAIT_OBJECT_0 => Some(true),
            _ => None,
        }
    }

    #[cfg(target_os = "macos")]
    pub(super) fn has_exited(&self) -> Option<bool> {
        Some(!self.runs())
    }

    #[cfg(not(any(windows, target_os = "macos")))]
    pub(super) fn has_exited(&self) -> Option<bool> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn names_and_case_sensitive_paths_are_not_program_identity() {
        let identity = |path: &str| ProgramIdentity {
            native_path: path.into(),
            display_path: String::new(),
        };
        assert!(
            !identity("\\Device\\disk\\one\\same.exe")
                .same_program(&identity("\\Device\\disk\\two\\same.exe"))
        );
        assert!(
            !identity("\\Device\\disk\\Folder\\same.exe")
                .same_program(&identity("\\Device\\disk\\folder\\same.exe"))
        );
        assert!(UnixBirthMs::try_from(0_i64).is_err());
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "owned hidden child images in two temporary folders; run explicitly"]
    fn two_copies_stay_distinct_and_restarting_the_same_copy_keeps_program_identity() {
        use std::{
            os::windows::{io::AsRawHandle, process::CommandExt},
            process::{Child, Command, Stdio},
        };
        use windows::Win32::Foundation::HANDLE;
        fn birth(child: &Child) -> UnixBirthMs {
            let (mut created, mut exited, mut kernel, mut user) = Default::default();
            unsafe {
                GetProcessTimes(
                    HANDLE(child.as_raw_handle()),
                    &mut created,
                    &mut exited,
                    &mut kernel,
                    &mut user,
                )
            }
            .unwrap();
            UnixBirthMs::try_from(NtBirthTicks(filetime_ticks(created)).to_birth_ms()).unwrap()
        }
        fn start(path: &std::path::Path) -> Child {
            Command::new(path)
                .args(["--exact", "process::tests::liveness_child", "--ignored"])
                .creation_flags(0x08000000)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap()
        }
        fn exit(mut child: Child) {
            drop(child.stdin.take());
            assert!(child.wait().unwrap().success());
        }
        let suffix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "argus-program-identity-{}-{suffix}",
            std::process::id()
        ));
        std::fs::create_dir(&dir).unwrap();
        for name in ["one", "two"] {
            std::fs::create_dir(dir.join(name)).unwrap();
            std::fs::copy(
                std::env::current_exe().unwrap(),
                dir.join(name).join("same.exe"),
            )
            .unwrap();
        }
        let one = dir.join("one/same.exe");
        let two = dir.join("two/same.exe");
        let a = start(&one);
        let b = start(&two);
        let first = Instance::open(a.id(), birth(&a)).unwrap();
        let second = Instance::open(b.id(), birth(&b)).unwrap();
        let a_program = first.program().unwrap();
        assert!(!a_program.same_program(&second.program().unwrap()));
        let first_pid = a.id();
        exit(a);
        let again = start(&one);
        assert_ne!(again.id(), first_pid);
        let restarted = Instance::open(again.id(), birth(&again)).unwrap();
        assert!(a_program.same_program(&restarted.program().unwrap()));
        assert!(
            Instance::open(
                again.id(),
                UnixBirthMs::new(birth(&again).get() + 1000).unwrap()
            )
            .is_err()
        );
        exit(again);
        exit(b);
        drop((first, second, restarted));
        for path in [&one, &two] {
            std::fs::remove_file(path).unwrap();
        }
        for name in ["one", "two"] {
            std::fs::remove_dir(dir.join(name)).unwrap();
        }
        std::fs::remove_dir(dir).unwrap();
    }
}
