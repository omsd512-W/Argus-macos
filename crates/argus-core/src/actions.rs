//! Operations that change process state.

#[cfg(any(windows, target_os = "macos"))]
use std::collections::{HashMap, HashSet};
#[cfg(windows)]
use std::time::{Duration, Instant};

#[cfg(target_os = "macos")]
use crate::identity::ProcessBirthMs;
use serde::{Deserialize, Serialize};
#[cfg(windows)]
use windows::Wdk::System::Threading::{NtQueryInformationProcess, ProcessIoPriority};
#[cfg(windows)]
use windows::Win32::Foundation::{FILETIME, HANDLE, STATUS_ACCESS_DENIED};
#[cfg(windows)]
use windows::Win32::System::Threading::{
    ABOVE_NORMAL_PRIORITY_CLASS, BELOW_NORMAL_PRIORITY_CLASS, GetCurrentProcessId,
    GetPriorityClass, GetProcessTimes, HIGH_PRIORITY_CLASS, IDLE_PRIORITY_CLASS, IsProcessCritical,
    MEMORY_PRIORITY, MEMORY_PRIORITY_INFORMATION, NORMAL_PRIORITY_CLASS, OpenProcess,
    PROCESS_ACCESS_RIGHTS, PROCESS_CREATION_FLAGS, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
    PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_STATE,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SET_INFORMATION, PROCESS_SUSPEND_RESUME,
    PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, ProcessMemoryPriority, ProcessPowerThrottling,
    REALTIME_PRIORITY_CLASS, SetPriorityClass, SetProcessInformation, TerminateProcess,
    WaitForSingleObject,
};

#[cfg(windows)]
use crate::identity::{BirthTime, NtBirthTicks, ProcessBirthMs, UnixBirthMs};
#[cfg(windows)]
use crate::process::{io_priority, list_lineage, memory_priority};
#[cfg(windows)]
use crate::util::{OwnedHandle, filetime_ticks};

pub use crate::error::ActionError;
pub use crate::process::{IoPriority, MemoryPriority};

/// Identity verification policy when opening a process handle.
#[cfg(windows)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum InstancePolicy {
    Verified(UnixBirthMs),
    KernelBoot,
}

#[cfg(windows)]
impl InstancePolicy {
    pub(crate) fn from_birth(birth: ProcessBirthMs) -> Result<Self, ActionError> {
        match birth.birth() {
            BirthTime::Pending => Err(ActionError::NotFound),
            BirthTime::KernelBoot => Ok(Self::KernelBoot),
            BirthTime::Verified(ms) => Ok(Self::Verified(ms)),
        }
    }

    fn matches(self, actual: ProcessBirthMs) -> bool {
        match self {
            Self::Verified(expected) => actual == ProcessBirthMs::from(expected),
            Self::KernelBoot => actual == ProcessBirthMs::KERNEL_BOOT,
        }
    }
}

/// Opens the process instance identified by `pid` + strictly positive `birth`
/// (Unix ms), always verifying `GetProcessTimes`.
#[cfg(windows)]
pub(crate) fn open_verified(
    pid: u32,
    birth: UnixBirthMs,
    access: PROCESS_ACCESS_RIGHTS,
) -> Result<OwnedHandle, ActionError> {
    open_with_policy(pid, InstancePolicy::Verified(birth), access)
}

/// Opens the process instance identified by `pid` + `policy`, always opening
/// `PROCESS_QUERY_LIMITED_INFORMATION` and calling `GetProcessTimes` so a
/// reused PID (including `KernelBoot`) is never acted on.
#[cfg(windows)]
pub(crate) fn open_with_policy(
    pid: u32,
    policy: InstancePolicy,
    access: PROCESS_ACCESS_RIGHTS,
) -> Result<OwnedHandle, ActionError> {
    open_with_policy_inner(pid, policy, access, false)
}

#[cfg(windows)]
fn open_with_policy_inner(
    pid: u32,
    policy: InstancePolicy,
    access: PROCESS_ACCESS_RIGHTS,
    quiet_denied: bool,
) -> Result<OwnedHandle, ActionError> {
    let handle = unsafe { OpenProcess(access | PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }
        .inspect_err(|error| {
            let code = error.code().0 as u32;
            let denied = code == windows::Win32::Foundation::ERROR_ACCESS_DENIED.0
                || code == windows::Win32::Foundation::E_ACCESSDENIED.0 as u32;
            if quiet_denied && denied {
                return;
            }
            crate::diagnostics::warn_with_detail(
                "process action OpenProcess",
                crate::diagnostics::code(code),
                format!(
                    "; pid={pid}; access=0x{:08x}",
                    (access | PROCESS_QUERY_LIMITED_INFORMATION).0
                ),
            )
        })?;
    let handle = OwnedHandle(handle);
    let (mut created, mut exited, mut kernel, mut user) = Default::default();
    unsafe { GetProcessTimes(handle.0, &mut created, &mut exited, &mut kernel, &mut user) }
        .inspect_err(|error| {
            crate::diagnostics::windows_failure("process action GetProcessTimes", error)
        })?;
    let created: FILETIME = created;
    let actual = NtBirthTicks(filetime_ticks(created)).to_birth_ms();
    if !policy.matches(actual) {
        return Err(ActionError::NotFound);
    }
    Ok(handle)
}

/// Terminates the process instance identified by `pid` + `create_time`.
#[cfg(windows)]
pub fn terminate(
    pid: u32,
    create_time: ProcessBirthMs,
    allow_critical: bool,
) -> Result<(), ActionError> {
    terminate_inner(pid, create_time, allow_critical, false)
}

/// Like [`terminate`], but suppresses `ERROR_ACCESS_DENIED` diagnostic warnings
/// for callers that will immediately escalate access-denied failures to the
/// privileged service.
#[cfg(windows)]
pub fn terminate_quiet_denied(
    pid: u32,
    create_time: ProcessBirthMs,
    allow_critical: bool,
) -> Result<(), ActionError> {
    terminate_inner(pid, create_time, allow_critical, true)
}

#[cfg(windows)]
fn terminate_inner(
    pid: u32,
    create_time: ProcessBirthMs,
    allow_critical: bool,
    quiet_denied: bool,
) -> Result<(), ActionError> {
    if pid == 0 || pid == 4 || pid == unsafe { GetCurrentProcessId() } {
        return Err(ActionError::Refused);
    }
    let policy = InstancePolicy::from_birth(create_time)?;
    let handle = open_with_policy_inner(pid, policy, PROCESS_TERMINATE, quiet_denied)?;
    permit_termination(criticality(&handle), allow_critical)?;
    unsafe { TerminateProcess(handle.0, 1) }?;
    Ok(())
}

/// Ends process instances (`pid`, `create_time`) and waits up to `wait` for
/// them to be gone; returns how many were ended. Each is raised to high
/// priority first: a process ended while starved of CPU (an idle-priority
/// WebView2 renderer on a busy machine, say) took half a minute to finish
/// exiting, keeping its files open all along; raised, about 0.1 s.
#[cfg(windows)]
pub fn end_and_wait(targets: &[(u32, ProcessBirthMs)], wait: Duration) -> usize {
    let me = unsafe { GetCurrentProcessId() };
    let access = PROCESS_TERMINATE | PROCESS_SET_INFORMATION | PROCESS_SYNCHRONIZE;
    let ended: Vec<OwnedHandle> = targets
        .iter()
        .filter(|&&(pid, _)| pid != 0 && pid != 4 && pid != me)
        .filter_map(|&(pid, create_time)| {
            let policy = InstancePolicy::from_birth(create_time).ok()?;
            let handle = open_with_policy(pid, policy, access).ok()?;
            permit_termination(criticality(&handle), false).ok()?;
            let _ = unsafe { SetPriorityClass(handle.0, HIGH_PRIORITY_CLASS) };
            unsafe { TerminateProcess(handle.0, 1) }.ok()?;
            Some(handle)
        })
        .collect();
    let deadline = Instant::now() + wait;
    for handle in &ended {
        let left = deadline.saturating_duration_since(Instant::now());
        let ms = left.as_millis().min(u32::MAX as u128 - 1) as u32;
        unsafe { WaitForSingleObject(handle.0, ms) };
    }
    ended.len()
}

/// Query the same instance handle used for termination. IsProcessCritical
/// requires only QUERY_LIMITED_INFORMATION, which open_instance already has.
/// A denied or failed check is distinct from a successful negative answer.
#[cfg(windows)]
pub(crate) fn criticality(handle: &OwnedHandle) -> Result<bool, ActionError> {
    let mut critical = windows::core::BOOL::default();
    unsafe { IsProcessCritical(handle.0, &mut critical) }
        .inspect_err(|error| {
            crate::diagnostics::windows_failure("process action IsProcessCritical", error)
        })
        .map_err(|_| ActionError::CriticalityUnknown)?;
    Ok(critical.as_bool())
}

#[cfg(any(windows, target_os = "macos"))]
fn permit_termination(critical: Result<bool, ActionError>, allow: bool) -> Result<(), ActionError> {
    match critical? {
        true if !allow => Err(ActionError::Critical),
        _ => Ok(()),
    }
}

/// A process priority class.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Priority {
    Idle,
    BelowNormal,
    Normal,
    AboveNormal,
    High,
    Realtime,
}

#[cfg(windows)]
impl Priority {
    fn class(self) -> PROCESS_CREATION_FLAGS {
        match self {
            Priority::Idle => IDLE_PRIORITY_CLASS,
            Priority::BelowNormal => BELOW_NORMAL_PRIORITY_CLASS,
            Priority::Normal => NORMAL_PRIORITY_CLASS,
            Priority::AboveNormal => ABOVE_NORMAL_PRIORITY_CLASS,
            Priority::High => HIGH_PRIORITY_CLASS,
            Priority::Realtime => REALTIME_PRIORITY_CLASS,
        }
    }

    fn from_class(class: u32) -> Option<Self> {
        [
            Priority::Idle,
            Priority::BelowNormal,
            Priority::Normal,
            Priority::AboveNormal,
            Priority::High,
            Priority::Realtime,
        ]
        .into_iter()
        .find(|p| p.class().0 == class)
    }
}

/// Sets the priority class of a process instance and returns the class it
/// ended up with: without the privilege to raise base priority (elevation),
/// Windows quietly turns "realtime" into "high".
#[cfg(windows)]
pub fn set_priority(
    pid: u32,
    create_time: ProcessBirthMs,
    priority: Priority,
) -> Result<Priority, ActionError> {
    let policy = InstancePolicy::from_birth(create_time)?;
    let handle = open_with_policy(pid, policy, PROCESS_SET_INFORMATION)?;
    unsafe { SetPriorityClass(handle.0, priority.class()) }?;
    Ok(Priority::from_class(unsafe { GetPriorityClass(handle.0) }).unwrap_or(priority))
}

/// Sets the I/O priority of a process instance and returns the one it ended
/// up with.
#[cfg(windows)]
pub fn set_io_priority(
    pid: u32,
    create_time: ProcessBirthMs,
    priority: IoPriority,
) -> Result<IoPriority, ActionError> {
    if !priority.settable() {
        return Err(ActionError::Refused);
    }
    let policy = InstancePolicy::from_birth(create_time)?;
    let handle = open_with_policy(pid, policy, PROCESS_SET_INFORMATION)?;
    let hint = priority.hint();
    let status = unsafe {
        crate::nt::NtSetInformationProcess(
            handle.0,
            ProcessIoPriority,
            (&hint as *const u32).cast(),
            size_of::<u32>() as u32,
        )
    };
    if status == STATUS_ACCESS_DENIED {
        return Err(ActionError::AccessDenied);
    }
    status.ok()?;
    Ok(io_priority(handle.0).unwrap_or(priority))
}

/// Sets the memory priority of a process instance and returns the one it
/// ended up with.
#[cfg(windows)]
pub fn set_memory_priority(
    pid: u32,
    create_time: ProcessBirthMs,
    priority: MemoryPriority,
) -> Result<MemoryPriority, ActionError> {
    let policy = InstancePolicy::from_birth(create_time)?;
    let handle = open_with_policy(pid, policy, PROCESS_SET_INFORMATION)?;
    let info = MEMORY_PRIORITY_INFORMATION {
        MemoryPriority: MEMORY_PRIORITY(priority.level()),
    };
    unsafe {
        SetProcessInformation(
            handle.0,
            ProcessMemoryPriority,
            (&info as *const MEMORY_PRIORITY_INFORMATION).cast(),
            size_of::<MEMORY_PRIORITY_INFORMATION>() as u32,
        )
    }?;
    Ok(memory_priority(handle.0).unwrap_or(priority))
}

/// Turns efficiency mode on or off the way Task Manager does: EcoQoS (the
/// scheduler prefers efficient cores and low clocks) plus the idle priority
/// class; turning it off hands QoS back to Windows and restores normal
/// priority if it is still idle.
#[cfg(windows)]
pub fn set_efficiency_mode(
    pid: u32,
    create_time: ProcessBirthMs,
    on: bool,
) -> Result<(), ActionError> {
    let policy = InstancePolicy::from_birth(create_time)?;
    let handle = open_with_policy(pid, policy, PROCESS_SET_INFORMATION)?;
    let mask = if on {
        PROCESS_POWER_THROTTLING_EXECUTION_SPEED
    } else {
        0
    };
    let state = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: mask,
        StateMask: mask,
    };
    unsafe {
        SetProcessInformation(
            handle.0,
            ProcessPowerThrottling,
            (&state as *const PROCESS_POWER_THROTTLING_STATE).cast(),
            size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        )
    }?;
    if on {
        unsafe { SetPriorityClass(handle.0, IDLE_PRIORITY_CLASS) }?;
    } else if unsafe { GetPriorityClass(handle.0) } == IDLE_PRIORITY_CLASS.0 {
        unsafe { SetPriorityClass(handle.0, NORMAL_PRIORITY_CLASS) }?;
    }
    Ok(())
}

/// How long a suspend or resume waits for the live thread states to show it:
/// the native calls return before every thread has stopped or started again,
/// and the refresh that follows an action would read the old state.
#[cfg(windows)]
const SETTLE: Duration = Duration::from_millis(250);

/// Image names whose stall cannot be undone from Argus, though Windows does
/// not mark them critical: the Desktop Window Manager (the whole screen,
/// Argus's window included, stops updating) and Argus's own privileged
/// service (`argus-service.exe`, or `argus-service-<pid>-<stamp>.exe` as
/// Argus 0.5 and earlier named it), which every Argus waits on.
#[cfg(windows)]
pub(crate) fn essential_image(name: &str) -> bool {
    let name = name.to_lowercase();
    name == "dwm.exe"
        || name == "argus-service.exe"
        || (name.starts_with("argus-service-") && name.ends_with(".exe"))
}

/// The file name of the process's image, from a handle with limited query rights.
#[cfg(windows)]
pub(crate) fn image_name(
    handle: windows::Win32::Foundation::HANDLE,
) -> Result<String, ActionError> {
    use windows::Win32::System::Threading::{PROCESS_NAME_WIN32, QueryFullProcessImageNameW};
    let mut buffer = [0u16; 1024];
    let mut length = buffer.len() as u32;
    unsafe {
        QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            windows::core::PWSTR(buffer.as_mut_ptr()),
            &mut length,
        )
    }?;
    let path = String::from_utf16_lossy(&buffer[..length as usize]);
    Ok(path.rsplit('\\').next().unwrap_or_default().to_owned())
}

#[cfg(windows)]
fn require_suspendable(handle: windows::Win32::Foundation::HANDLE) -> Result<(), ActionError> {
    // Query the already verified instance with limited query rights. A failed
    // query must stop the operation before any suspension.
    let mut critical = windows::core::BOOL::default();
    unsafe { windows::Win32::System::Threading::IsProcessCritical(handle, &mut critical) }?;
    if critical.as_bool() {
        return Err(ActionError::Critical);
    }
    if essential_image(&image_name(handle)?) {
        return Err(ActionError::Refused);
    }
    Ok(())
}

#[cfg(windows)]
fn process_exited(handle: HANDLE) -> bool {
    #[repr(C)]
    #[derive(Default)]
    struct BasicInformation {
        exit_status: i32,
        peb: usize,
        affinity_mask: usize,
        base_priority: i32,
        id: usize,
        parent: usize,
    }
    const STATUS_PENDING: i32 = 259;
    let mut info = BasicInformation::default();
    let status = unsafe {
        NtQueryInformationProcess(
            handle,
            windows::Wdk::System::Threading::ProcessBasicInformation,
            (&raw mut info).cast(),
            size_of::<BasicInformation>() as u32,
            std::ptr::null_mut(),
        )
    };
    status.is_ok() && info.exit_status != STATUS_PENDING
}

/// Waits up to `SETTLE` for the instance's suspension to satisfy the target
/// `suspend` state; an exited process (checked in O(1) via `ProcessBasicInformation`
/// or absent from the process list) settles immediately.
#[cfg(windows)]
fn settles(handle: HANDLE, pid: u32, birth: UnixBirthMs, suspend: bool) -> bool {
    use crate::process::Suspension;
    const BACKOFF_MS: [u64; 5] = [2, 4, 8, 12, 15];
    let done = |state: Option<Suspension>| {
        if suspend {
            matches!(state, None | Some(Suspension::All))
        } else {
            state != Some(Suspension::All)
        }
    };
    let start = Instant::now();
    let mut step = 0usize;
    loop {
        let delay_ms = BACKOFF_MS[step.min(BACKOFF_MS.len() - 1)];
        let remaining = SETTLE.saturating_sub(start.elapsed());
        if !remaining.is_zero() {
            std::thread::sleep(Duration::from_millis(delay_ms).min(remaining));
        }
        step = step.saturating_add(1);
        if process_exited(handle) {
            return true;
        }
        if crate::process::suspension(pid, birth).is_ok_and(done) {
            return true;
        }
        if start.elapsed() >= SETTLE {
            return false;
        }
    }
}

/// Suspends or resumes every thread of a process instance, the way Resource
/// Monitor's "Suspend process" does. Suspending is refused for the System
/// process, Argus itself, critical processes, whose stall hangs Windows, and
/// the images `essential_image` names. Processes Windows froze are left to
/// Windows in both directions: resuming does not thaw them.
///
/// Each native call moves every thread's suspend count by one, so a resume
/// undoes exactly one suspend: threads the program or a debugger suspended
/// on purpose stay suspended. A fully suspended process is not suspended
/// again, so suspending twice never needs two resumes. When another tool
/// suspended the process more than once, it stays suspended after a resume
/// (`StillSuspended`) and each further resume takes one more off.
#[cfg(windows)]
pub fn set_suspended(
    pid: u32,
    create_time: ProcessBirthMs,
    suspend: bool,
) -> Result<(), ActionError> {
    use crate::process::{Suspension, suspension};
    if pid == 0 || pid == 4 || pid == unsafe { GetCurrentProcessId() } {
        return Err(ActionError::Refused);
    }
    let BirthTime::Verified(birth) = create_time.birth() else {
        return Err(ActionError::NotFound);
    };
    let handle = open_verified(pid, birth, PROCESS_SUSPEND_RESUME)?;
    if crate::process::frozen(handle.0) {
        return Err(ActionError::Refused);
    }
    // The check before suspending and the polls confirming the new state read
    // the process list one after another: size its buffer once for them.
    let _queries = crate::nt::ProcessQueries::hold();
    let check = |status: windows::Win32::Foundation::NTSTATUS| {
        if status == STATUS_ACCESS_DENIED {
            return Err(ActionError::AccessDenied);
        }
        Ok(status.ok()?)
    };
    if suspend {
        require_suspendable(handle.0)?;
        // An unreadable state suspends anyway: skipping would leave the
        // process running unasked.
        if suspension(pid, birth) == Ok(Some(Suspension::All)) {
            return Ok(());
        }
        check(unsafe { crate::nt::NtSuspendProcess(handle.0) })?;
        // Best effort: the suspension holds either way, only the next
        // refresh might still list the process as running.
        settles(handle.0, pid, birth, true);
        return Ok(());
    }
    check(unsafe { crate::nt::NtResumeProcess(handle.0) })?;
    // Running, partly suspended by its own choice, or gone: resumed. Still
    // fully suspended, or unreadable throughout: not confirmed.
    if settles(handle.0, pid, birth, false) {
        Ok(())
    } else {
        Err(ActionError::StillSuspended)
    }
}

/// The process state changes BSD signals carry out: SIGKILL ends a process,
/// SIGSTOP and SIGCONT suspend and resume it, and `setpriority` sets the
/// priority. Without root only the same user's processes can be changed; a
/// refusal comes back as [`ActionError::AccessDenied`], as a denied handle
/// does on Windows.
#[cfg(target_os = "macos")]
mod signals {
    use super::{ActionError, Priority, ProcessBirthMs};
    use crate::identity::BirthTime;
    use crate::mac_proc::{ProcessInfo, process_identity, process_path};
    use std::ffi::c_int;

    const SIGKILL: c_int = 9;
    const SIGSTOP: c_int = 17;
    const SIGCONT: c_int = 19;
    const PRIO_PROCESS: c_int = 0;
    const PRIO_DARWIN_PROCESS: c_int = 4;
    const PRIO_DARWIN_BG: c_int = 0x1000;

    const EPERM: i32 = 1;
    const ESRCH: i32 = 3;
    const EACCES: i32 = 13;

    /// Programs whose end takes the login session with it or needs the machine
    /// restarted: the window server and the login window.
    const CRITICAL: [&str; 2] = ["WindowServer", "loginwindow"];

    unsafe extern "C" {
        fn kill(pid: c_int, signal: c_int) -> c_int;
        fn setpriority(which: c_int, who: u32, priority: c_int) -> c_int;
    }

    /// The error the failing call set, logged with the call that failed.
    fn failure(event: &'static str) -> ActionError {
        let code = std::io::Error::last_os_error().raw_os_error();
        let error = match code {
            Some(EPERM | EACCES) => ActionError::AccessDenied,
            Some(ESRCH) => ActionError::NotFound,
            _ => ActionError::Failed,
        };
        crate::diagnostics::warn(event, format!("{}; errno={code:?}", error.diagnostic()));
        error
    }

    /// The live process, once its PID is confirmed to be the instance the
    /// snapshot named.
    fn verified(pid: u32, create_time: ProcessBirthMs) -> Result<ProcessInfo, ActionError> {
        let BirthTime::Verified(birth) = create_time.birth() else {
            return Err(ActionError::NotFound);
        };
        let identity = process_identity(pid).ok_or(ActionError::NotFound)?;
        if identity.birth_ms != birth.get() {
            return Err(ActionError::NotFound);
        }
        Ok(identity)
    }

    /// A program whose file is gone, as an update leaves the ones it replaces
    /// while they run, has no path any more. The kernel's own name of it is
    /// cut after 16 bytes, which the names looked for fit in.
    fn critical(process: &ProcessInfo) -> bool {
        let path = process_path(process.pid);
        let name = path
            .as_deref()
            .and_then(|path| path.rsplit('/').next())
            .unwrap_or(&process.name);
        CRITICAL.contains(&name)
    }

    fn permitted(process: &ProcessInfo, allow_critical: bool) -> Result<(), ActionError> {
        super::permit_termination(Ok(critical(process)), allow_critical)
    }

    fn signal(pid: u32, signal: c_int) -> Result<(), ActionError> {
        if unsafe { kill(pid as c_int, signal) } == 0 {
            Ok(())
        } else {
            Err(failure("process action kill"))
        }
    }

    pub(super) fn terminate(
        pid: u32,
        create_time: ProcessBirthMs,
        allow_critical: bool,
    ) -> Result<(), ActionError> {
        if !super::acts_on(pid) {
            return Err(ActionError::Refused);
        }
        permitted(&verified(pid, create_time)?, allow_critical)?;
        signal(pid, SIGKILL)
    }

    /// Whether `terminate` would end the process, without ending it.
    pub(super) fn terminable(pid: u32, create_time: ProcessBirthMs) -> Result<(), ActionError> {
        if !super::acts_on(pid) {
            return Err(ActionError::Refused);
        }
        permitted(&verified(pid, create_time)?, false)?;
        // Signal 0 only checks the right to send one.
        signal(pid, 0)
    }

    pub(super) fn set_priority(
        pid: u32,
        create_time: ProcessBirthMs,
        priority: Priority,
    ) -> Result<Priority, ActionError> {
        if !super::acts_on(pid) {
            return Err(ActionError::Refused);
        }
        let process = verified(pid, create_time)?;
        // A class spans several nice values. Where the process has one of
        // them, setting the one that stands for the class could only lower it,
        // which takes root to undo.
        if class(process.nice) == Some(priority) {
            return Ok(priority);
        }
        if unsafe { setpriority(PRIO_PROCESS, pid, nice(priority)) } != 0 {
            return Err(failure("process action setpriority"));
        }
        Ok(process_identity(pid)
            .and_then(|identity| class(identity.nice))
            .unwrap_or(priority))
    }

    pub(super) fn set_efficiency(
        pid: u32,
        create_time: ProcessBirthMs,
        on: bool,
    ) -> Result<(), ActionError> {
        // To the call, 0 is the process asking.
        if !super::acts_on(pid) {
            return Err(ActionError::Refused);
        }
        verified(pid, create_time)?;
        let policy = if on { PRIO_DARWIN_BG } else { 0 };
        if unsafe { setpriority(PRIO_DARWIN_PROCESS, pid, policy) } != 0 {
            return Err(failure("process action background"));
        }
        Ok(())
    }

    pub(super) fn set_suspended(
        pid: u32,
        create_time: ProcessBirthMs,
        suspend: bool,
    ) -> Result<(), ActionError> {
        if !super::acts_on(pid) {
            return Err(ActionError::Refused);
        }
        let process = verified(pid, create_time)?;
        // Resuming must always be possible, including a critical process
        // some other tool suspended; suspending them is what needs the check.
        if suspend {
            permitted(&process, false)?;
        }
        signal(pid, if suspend { SIGSTOP } else { SIGCONT })
    }

    /// The nice value each class stands for: raising priority takes root, as
    /// raising a class takes elevation on Windows.
    fn nice(priority: Priority) -> c_int {
        match priority {
            Priority::Idle => 19,
            Priority::BelowNormal => 10,
            Priority::Normal => 0,
            Priority::AboveNormal => -5,
            Priority::High => -10,
            Priority::Realtime => -20,
        }
    }

    /// The class the process's nice value ended up in.
    fn class(nice: i32) -> Option<Priority> {
        match crate::mac_proc::base_priority_of_nice(nice) {
            4 => Some(Priority::Idle),
            6 => Some(Priority::BelowNormal),
            8 => Some(Priority::Normal),
            10 => Some(Priority::AboveNormal),
            13 => Some(Priority::High),
            24 => Some(Priority::Realtime),
            _ => None,
        }
    }
}

/// Whether the process can be ended, suspended or changed at all. The rest of
/// the system runs on the kernel and `launchd`, and Argus takes no action on
/// itself.
#[cfg(target_os = "macos")]
pub fn acts_on(pid: u32) -> bool {
    pid > 1 && pid != std::process::id()
}

/// Terminates the process instance identified by `pid` + `create_time`.
#[cfg(target_os = "macos")]
pub fn terminate(
    pid: u32,
    create_time: ProcessBirthMs,
    allow_critical: bool,
) -> Result<(), ActionError> {
    signals::terminate(pid, create_time, allow_critical)
}

/// Sets the priority class of a process instance and returns the class it
/// ended up with.
#[cfg(target_os = "macos")]
pub fn set_priority(
    pid: u32,
    create_time: ProcessBirthMs,
    priority: Priority,
) -> Result<Priority, ActionError> {
    signals::set_priority(pid, create_time, priority)
}

/// Turns efficiency mode on or off: the kernel's background policy, under
/// which a process runs on the slower cores at low clocks and its disk and
/// network access gives way to others'. Its priority stays as it is.
#[cfg(target_os = "macos")]
pub fn set_efficiency_mode(
    pid: u32,
    create_time: ProcessBirthMs,
    on: bool,
) -> Result<(), ActionError> {
    signals::set_efficiency(pid, create_time, on)
}

/// Suspends or resumes a process instance. A process is stopped and
/// continued as a whole, as `kill -STOP` and `kill -CONT` do; the suspend
/// count of Windows does not exist here.
#[cfg(target_os = "macos")]
pub fn set_suspended(
    pid: u32,
    create_time: ProcessBirthMs,
    suspend: bool,
) -> Result<(), ActionError> {
    signals::set_suspended(pid, create_time, suspend)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct TreeKillReport {
    pub terminated: u32,
    pub failed: u32,
    pub criticality_unknown: u32,
    /// A descendant was denied while the privileged service needs an update,
    /// so the UI offers it. The count alone would lose that; a denied root
    /// fails the whole call with the error.
    pub service_outdated: bool,
}

#[cfg(any(windows, target_os = "macos"))]
impl TreeKillReport {
    /// Counts how ending one descendant went.
    fn note_outcome(&mut self, ok: bool, criticality_unknown: bool, service_outdated: bool) {
        if ok {
            self.terminated += 1;
        } else {
            self.failed += 1;
            self.criticality_unknown += u32::from(criticality_unknown);
            self.service_outdated |= service_outdated;
        }
    }
}

/// Collects the lineage subtree rooted at `seeds` in DFS pre-order without
/// revisiting any `(pid, create_time)` instance (guarding against same-ms PPID
/// cycles and PID reuse across fork-bomb sweeps), including orphaned children
/// whose parent seed already exited or was killed in an earlier sweep.
#[cfg(any(windows, target_os = "macos"))]
fn collect_tree_order(
    procs: &[(u32, u32, ProcessBirthMs)],
    seeds: &[(u32, ProcessBirthMs)],
    visited: &mut HashSet<(u32, ProcessBirthMs)>,
) -> Vec<(u32, ProcessBirthMs)> {
    let mut children: HashMap<u32, Vec<(u32, ProcessBirthMs)>> = HashMap::new();
    let created: HashMap<u32, ProcessBirthMs> = procs.iter().map(|&(p, _, c)| (p, c)).collect();
    let mut seed_births: HashMap<u32, ProcessBirthMs> = HashMap::with_capacity(seeds.len());
    for &(seed_pid, seed_created) in seeds {
        if seed_created.is_known() {
            seed_births
                .entry(seed_pid)
                .and_modify(|existing| {
                    if seed_created < *existing {
                        *existing = seed_created;
                    }
                })
                .or_insert(seed_created);
        }
    }
    for &(p, parent, c) in procs {
        if !c.is_known() || p == parent {
            continue;
        }
        // A child must start at or after its parent; otherwise the parent PID
        // was reused. Also recognize orphaned children of an already-ended seed
        // whose PID is either gone or recycled by a younger process.
        let live_match = created
            .get(&parent)
            .is_some_and(|&pc| pc.is_known() && pc <= c);
        let dead_seed_match = seed_births.get(&parent).is_some_and(|&sc| {
            sc <= c
                && created
                    .get(&parent)
                    .is_none_or(|&live| live == sc || live > c)
        });
        if live_match || dead_seed_match {
            children.entry(parent).or_default().push((p, c));
        }
    }

    let mut order = Vec::new();
    let mut stack: Vec<(u32, ProcessBirthMs)> = Vec::new();
    for &(seed_pid, seed_created) in seeds {
        if !seed_created.is_known() {
            continue;
        }
        if let Some(kids) = children.get(&seed_pid) {
            for &(kid_pid, kid_created) in kids {
                if seed_created <= kid_created
                    && created
                        .get(&seed_pid)
                        .is_none_or(|&live| live == seed_created || live > kid_created)
                {
                    stack.push((kid_pid, kid_created));
                }
            }
        }
    }
    while let Some((p, c)) = stack.pop() {
        if !visited.insert((p, c)) {
            continue;
        }
        order.push((p, c));
        if let Some(kids) = children.get(&p) {
            stack.extend(kids.iter().copied());
        }
    }
    order
}

/// RAII guard that resumes a locally suspended process if dropped before
/// termination succeeds (including on panic unwind).
#[cfg(windows)]
struct SuspendGuard(Option<OwnedHandle>);

#[cfg(windows)]
impl SuspendGuard {
    fn disarm(&mut self) {
        self.0.take();
    }
}

#[cfg(windows)]
impl Drop for SuspendGuard {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            let _ = unsafe { crate::nt::NtResumeProcess(handle.0) };
        }
    }
}

/// Best-effort local suspend of a target about to be terminated so an active
/// fork bomb stops spawning children while its tree is swept.
#[cfg(windows)]
fn try_suspend_for_tree_kill(pid: u32, create_time: ProcessBirthMs) -> Option<SuspendGuard> {
    if pid == 0 || pid == 4 || pid == unsafe { GetCurrentProcessId() } {
        return None;
    }
    let BirthTime::Verified(birth) = create_time.birth() else {
        return None;
    };
    let handle = open_with_policy_inner(
        pid,
        InstancePolicy::Verified(birth),
        PROCESS_SUSPEND_RESUME,
        true,
    )
    .ok()?;
    if crate::process::frozen(handle.0) || require_suspendable(handle.0).is_err() {
        return None;
    }
    if unsafe { crate::nt::NtSuspendProcess(handle.0) }.is_ok() {
        Some(SuspendGuard(Some(handle)))
    } else {
        None
    }
}

/// Every live process as `(pid, parent, start time)`.
#[cfg(target_os = "macos")]
fn list_lineage() -> Vec<(u32, u32, ProcessBirthMs)> {
    crate::mac_proc::process_lineage()
        .into_iter()
        .map(|info| (info.pid, info.ppid, ProcessBirthMs::from_raw(info.birth_ms)))
        .collect()
}

/// RAII guard that continues a process stopped for a tree kill if it is
/// dropped before termination succeeds (including on panic unwind).
#[cfg(target_os = "macos")]
struct SuspendGuard(Option<(u32, ProcessBirthMs)>);

#[cfg(target_os = "macos")]
impl SuspendGuard {
    fn disarm(&mut self) {
        self.0.take();
    }
}

#[cfg(target_os = "macos")]
impl Drop for SuspendGuard {
    fn drop(&mut self) {
        if let Some((pid, create_time)) = self.0.take() {
            let _ = signals::set_suspended(pid, create_time, false);
        }
    }
}

/// Best-effort stop of a target about to be terminated so an active fork bomb
/// stops spawning children while its tree is swept. A process that was already
/// stopped is left alone: the guard must not continue it.
#[cfg(target_os = "macos")]
fn try_suspend_for_tree_kill(pid: u32, create_time: ProcessBirthMs) -> Option<SuspendGuard> {
    if crate::mac_proc::process_suspended(pid)? {
        return None;
    }
    signals::set_suspended(pid, create_time, true).ok()?;
    Some(SuspendGuard(Some((pid, create_time))))
}

/// Terminates a process and all of its descendants, deepest first.
/// Enumerates locally while allowing the host to route individual operations
/// through its privileged service. Every target retains its creation time.
/// Best-effort suspends the root and newly discovered descendants and sweeps
/// across bounded passes so an active fork bomb cannot escape mid-traversal.
#[cfg(any(windows, target_os = "macos"))]
pub fn terminate_tree_with<E: From<ActionError>>(
    pid: u32,
    create_time: ProcessBirthMs,
    mut terminate_one: impl FnMut(u32, ProcessBirthMs) -> Result<(), E>,
    classify_error: impl Fn(&E) -> (bool, bool),
) -> Result<TreeKillReport, E> {
    const MAX_SWEEPS: usize = 4;

    if create_time.is_pending() {
        return Err(ActionError::NotFound.into());
    }
    let initial = list_lineage();
    if !initial
        .iter()
        .any(|&(p, _, c)| p == pid && c == create_time)
    {
        return Err(ActionError::NotFound.into());
    }
    // The root ends last, and everything started at sign-in descends from
    // `launchd`: one that cannot be ended is refused before its descendants are.
    #[cfg(target_os = "macos")]
    signals::terminable(pid, create_time)?;

    // Halt spawning at the root first; RAII resumes automatically if root kill fails or unwinds.
    let mut root_suspended = try_suspend_for_tree_kill(pid, create_time);
    let mut visited = HashSet::from([(pid, create_time)]);
    let mut parents = vec![(pid, create_time)];
    let mut report = TreeKillReport::default();

    for sweep in 0..MAX_SWEEPS {
        let procs = if sweep == 0 && root_suspended.is_none() {
            initial.clone()
        } else {
            list_lineage()
        };
        let newly_found = collect_tree_order(&procs, &parents, &mut visited);
        if newly_found.is_empty() {
            break;
        }
        // Suspend discovered descendants top-down before terminating leaves-first
        // so intermediate nodes stop spawning while their children are ended.
        let mut suspended: HashMap<(u32, ProcessBirthMs), SuspendGuard> = HashMap::new();
        for &(p, c) in &newly_found {
            if let Some(guard) = try_suspend_for_tree_kill(p, c) {
                suspended.insert((p, c), guard);
            }
        }
        parents.extend(newly_found.iter().copied());
        for (p, c) in newly_found.into_iter().rev() {
            match terminate_one(p, c) {
                Ok(()) => {
                    if let Some(mut guard) = suspended.remove(&(p, c)) {
                        guard.disarm();
                    }
                    report.note_outcome(true, false, false);
                }
                Err(err) => {
                    // Dropping the guard resumes the process immediately.
                    suspended.remove(&(p, c));
                    let (criticality_unknown, service_outdated) = classify_error(&err);
                    report.note_outcome(false, criticality_unknown, service_outdated);
                }
            }
        }
    }

    match terminate_one(pid, create_time) {
        Ok(()) => {
            if let Some(guard) = root_suspended.as_mut() {
                guard.disarm();
            }
            report.terminated += 1;
            Ok(report)
        }
        Err(err) => Err(err),
    }
}

#[cfg(all(test, target_os = "macos"))]
mod mac_tests {
    use super::{Priority, ProcessBirthMs, set_priority, set_suspended, terminate};
    use crate::mac_proc::own_program::OwnProgram;
    use std::process::{Child, Command, Stdio};
    use std::time::{Duration, Instant};

    /// Ends the child however the test ends: a suspended one would never
    /// finish on its own.
    struct KillOnDrop(Child);

    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn spawn() -> (KillOnDrop, u32, ProcessBirthMs) {
        let child = KillOnDrop(
            Command::new("/bin/sleep")
                .arg("30")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let pid = child.0.id();
        let deadline = Instant::now() + Duration::from_secs(2);
        let info = loop {
            if let Some(info) = crate::mac_proc::process_identity(pid) {
                break info;
            }
            assert!(Instant::now() < deadline, "child {pid} did not appear");
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(info.ppid, std::process::id());
        (child, pid, ProcessBirthMs::from_raw(info.birth_ms))
    }

    fn wait_suspended(pid: u32, want: bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if crate::mac_proc::process_suspended(pid) == Some(want) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn the_instance_is_suspended_and_resumed_after_its_identity_is_verified() {
        let (_child, pid, created) = spawn();
        let wrong = ProcessBirthMs::from_raw(created.raw() + 1);
        assert!(matches!(
            set_suspended(pid, wrong, true),
            Err(super::ActionError::NotFound)
        ));
        assert!(matches!(
            set_suspended(std::process::id(), ProcessBirthMs::from_raw(1), true),
            Err(super::ActionError::Refused)
        ));
        set_suspended(pid, created, true).unwrap();
        assert!(wait_suspended(pid, true));
        set_suspended(pid, created, false).unwrap();
        assert!(wait_suspended(pid, false));
    }

    #[test]
    fn argus_itself_and_the_first_processes_are_left_alone() {
        let own = crate::mac_proc::process_identity(std::process::id()).unwrap();
        let born = ProcessBirthMs::from(own.birth_ms);
        for (pid, born) in [
            (std::process::id(), born),
            (0, ProcessBirthMs::KERNEL_BOOT),
            (1, ProcessBirthMs::KERNEL_BOOT),
        ] {
            let refused = |result| matches!(result, Err(super::ActionError::Refused));
            assert!(
                refused(super::set_efficiency_mode(pid, born, true)),
                "{pid}"
            );
            assert!(refused(set_suspended(pid, born, true)), "{pid}");
            assert!(!super::acts_on(pid), "{pid}");
        }
        assert!(super::acts_on(spawn().1));
    }

    #[test]
    fn the_instance_is_terminated_only_under_its_own_identity() {
        let (mut child, pid, created) = spawn();
        let wrong = ProcessBirthMs::from_raw(created.raw() - 1);
        assert!(matches!(
            terminate(pid, wrong, false),
            Err(super::ActionError::NotFound)
        ));
        terminate(pid, created, false).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if child.0.try_wait().unwrap().is_some() {
                break;
            }
            assert!(Instant::now() < deadline, "child {pid} survived SIGKILL");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn a_program_whose_file_is_gone_is_suspended_and_ended_like_any_other() {
        let mut program = OwnProgram::start("argus-replaced");
        let (pid, created) = (program.pid(), program.created());
        std::fs::remove_file(program.path()).unwrap();
        assert_eq!(crate::mac_proc::process_path(pid), None);
        set_suspended(pid, created, true).unwrap();
        assert!(wait_suspended(pid, true));
        terminate(pid, created, false).unwrap();
        assert!(program.ended_within(Duration::from_secs(2)));
    }

    #[test]
    fn the_login_window_is_critical_with_its_file_and_without() {
        // Never ended here: the check refuses before anything is sent.
        for name in ["loginwindow", "WindowServer"] {
            let program = OwnProgram::start(name);
            let (pid, created) = (program.pid(), program.created());
            let refused = || {
                matches!(
                    terminate(pid, created, false),
                    Err(super::ActionError::Critical)
                )
            };
            assert!(refused());
            std::fs::remove_file(program.path()).unwrap();
            assert!(refused());
        }
    }

    #[test]
    fn a_tree_whose_root_cannot_be_ended_is_left_alone() {
        use super::{ActionError, signals, terminate_tree_with};
        let launchd = crate::mac_proc::process_identity(1).unwrap();
        assert!(matches!(
            signals::terminable(1, ProcessBirthMs::from_raw(launchd.birth_ms)),
            Err(ActionError::Refused)
        ));
        // No more than its name makes it critical: nothing else is at stake.
        let program = OwnProgram::start("WindowServer");
        let (pid, created) = (program.pid(), program.created());
        let result = terminate_tree_with(
            pid,
            created,
            |pid, _| -> Result<(), ActionError> { panic!("{pid} was to be ended") },
            |_| (false, false),
        );
        assert!(matches!(result, Err(ActionError::Critical)));
        assert_eq!(crate::mac_proc::process_suspended(pid), Some(false));
        let me = crate::mac_proc::process_identity(std::process::id()).unwrap();
        if me.uid != 0
            && let Some(other) = crate::mac_proc::process_lineage()
                .into_iter()
                .find(|process| process.pid > 1 && process.uid == 0)
        {
            assert!(
                signals::terminable(other.pid, ProcessBirthMs::from_raw(other.birth_ms)).is_err()
            );
        }
    }

    #[test]
    fn the_priority_class_follows_the_nice_value_and_raising_it_needs_root() {
        let (_child, pid, created) = spawn();
        assert_eq!(
            set_priority(pid, created, Priority::BelowNormal).unwrap(),
            Priority::BelowNormal
        );
        assert_eq!(
            set_priority(pid, created, Priority::Idle).unwrap(),
            Priority::Idle
        );
        let me = crate::mac_proc::process_identity(std::process::id()).unwrap();
        if me.uid != 0 {
            // Raising priority takes root, as raising a class takes
            // elevation on Windows.
            assert!(matches!(
                set_priority(pid, created, Priority::High),
                Err(super::ActionError::AccessDenied)
            ));
        }
        assert!(matches!(
            set_priority(
                pid,
                ProcessBirthMs::from_raw(created.raw() + 1),
                Priority::Idle
            ),
            Err(super::ActionError::NotFound)
        ));
    }

    #[test]
    fn choosing_the_class_a_process_is_in_leaves_its_nice_value() {
        let nice = |pid| crate::mac_proc::process_identity(pid).unwrap().nice;
        let own = nice(std::process::id());
        // Between the values that stand for "normal" and "below normal".
        for (value, class) in [(3, Priority::Normal), (5, Priority::BelowNormal)] {
            if own > value {
                continue;
            }
            let child = KillOnDrop(
                Command::new("/usr/bin/nice")
                    .args(["-n", &(value - own).to_string(), "/bin/sleep", "30"])
                    .spawn()
                    .unwrap(),
            );
            let pid = child.0.id();
            let deadline = Instant::now() + Duration::from_secs(2);
            while nice(pid) != value && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            let created =
                ProcessBirthMs::from_raw(crate::mac_proc::process_identity(pid).unwrap().birth_ms);
            assert_eq!(set_priority(pid, created, class).unwrap(), class);
            assert_eq!(nice(pid), value);
            // A lower one is a change.
            assert_eq!(
                set_priority(pid, created, Priority::Idle).unwrap(),
                Priority::Idle
            );
            assert_eq!(nice(pid), 19);
        }
    }

    #[test]
    fn the_lineage_lists_this_process_with_its_identity() {
        let me = crate::mac_proc::process_identity(std::process::id()).unwrap();
        let found = crate::mac_proc::process_lineage()
            .into_iter()
            .find(|process| process.pid == std::process::id())
            .unwrap();
        assert_eq!(found, me);
        assert!(!found.name.is_empty());
        assert!(found.birth_ms > 0);
    }

    #[test]
    fn another_accounts_process_is_denied_rather_than_not_found() {
        let processes = crate::mac_proc::process_lineage();
        let me = crate::mac_proc::process_identity(std::process::id()).unwrap();
        if me.uid == 0 {
            return;
        }
        // The system's log daemon always runs; the kernel refuses the change.
        let logd = processes.iter().find(|process| process.name == "logd");
        let logd = logd.expect("logd runs");
        let created = ProcessBirthMs::from_raw(logd.birth_ms);
        assert!(matches!(
            set_priority(logd.pid, created, Priority::BelowNormal),
            Err(super::ActionError::AccessDenied)
        ));
    }
}

#[cfg(all(test, windows))]
mod tests {
    /// Waits up to two seconds for the suspend APCs to reach every thread.
    fn settles(pid: u32, created: crate::identity::UnixBirthMs, want: bool) -> bool {
        use crate::process::{Suspension, suspension};
        let want = if want {
            Suspension::All
        } else {
            Suspension::None
        };
        (0..40).any(|_| {
            let now = suspension(pid, created) == Ok(Some(want));
            if !now {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            now
        })
    }

    /// Ends the child however the test ends: `Child` doesn't on drop, and a
    /// suspended one would never finish on its own.
    struct KillOnDrop(std::process::Child);

    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[test]
    fn io_and_memory_priorities_are_set_on_the_instance_and_read_back() {
        use super::{IoPriority, MemoryPriority};
        use std::os::windows::process::CommandExt;
        let child = KillOnDrop(
            std::process::Command::new("ping")
                .args(["-n", "30", "127.0.0.1"])
                .stdout(std::process::Stdio::null())
                .creation_flags(windows::Win32::System::Threading::CREATE_NO_WINDOW.0)
                .spawn()
                .unwrap(),
        );
        let pid = child.0.id();
        let created = crate::process::list_lineage()
            .into_iter()
            .find(|&(p, ..)| p == pid)
            .unwrap()
            .2;
        let policy = super::InstancePolicy::from_birth(created).unwrap();
        let handle =
            super::open_with_policy(pid, policy, super::PROCESS_QUERY_LIMITED_INFORMATION).unwrap();
        // The child inherits its levels from whatever runs the tests (a CI
        // runner starts it at low I/O priority), so only readability is given.
        assert!(super::io_priority(handle.0).is_some());
        assert!(super::memory_priority(handle.0).is_some());
        for priority in [IoPriority::VeryLow, IoPriority::Low, IoPriority::Normal] {
            assert_eq!(
                super::set_io_priority(pid, created, priority).unwrap(),
                priority
            );
            assert_eq!(super::io_priority(handle.0), Some(priority));
        }
        for priority in [IoPriority::High, IoPriority::Critical] {
            assert!(matches!(
                super::set_io_priority(pid, created, priority),
                Err(super::ActionError::Refused)
            ));
        }
        for priority in [
            MemoryPriority::VeryLow,
            MemoryPriority::Low,
            MemoryPriority::Medium,
            MemoryPriority::BelowNormal,
            MemoryPriority::Normal,
        ] {
            assert_eq!(
                super::set_memory_priority(pid, created, priority).unwrap(),
                priority
            );
            assert_eq!(super::memory_priority(handle.0), Some(priority));
        }
        // Another instance under the same PID is never touched.
        let wrong = ProcessBirthMs::from_raw(created.raw() + 1);
        assert!(matches!(
            super::set_io_priority(pid, wrong, IoPriority::Low),
            Err(super::ActionError::NotFound)
        ));
        assert!(matches!(
            super::set_memory_priority(pid, wrong, MemoryPriority::Low),
            Err(super::ActionError::NotFound)
        ));
    }

    #[test]
    fn a_resume_undoes_one_suspend_and_keeps_the_programs_own() {
        use std::os::windows::process::CommandExt;
        let child = KillOnDrop(
            std::process::Command::new("ping")
                .args(["-n", "30", "127.0.0.1"])
                .stdout(std::process::Stdio::null())
                .creation_flags(windows::Win32::System::Threading::CREATE_NO_WINDOW.0)
                .spawn()
                .unwrap(),
        );
        let pid = child.0.id();
        let created = crate::process::list_lineage()
            .into_iter()
            .find(|&(p, ..)| p == pid)
            .unwrap()
            .2;
        let birth = UnixBirthMs::try_from(created).unwrap();
        for stale in [
            ProcessBirthMs::KERNEL_BOOT,
            ProcessBirthMs::PENDING,
            ProcessBirthMs::from_raw(created.raw() + 1),
        ] {
            assert!(matches!(
                super::set_suspended(pid, stale, true),
                Err(super::ActionError::NotFound)
            ));
        }
        // A running process is not frozen, and a suspended one only suspended.
        let handle = super::open_verified(pid, birth, super::PROCESS_SUSPEND_RESUME).unwrap();
        assert!(!crate::process::frozen(handle.0));
        super::set_suspended(pid, created, true).unwrap();
        // The call returns once the threads show it.
        assert_eq!(
            crate::process::suspension(pid, birth).unwrap(),
            Some(crate::process::Suspension::All)
        );
        assert!(!crate::process::frozen(handle.0));
        // Suspending an already suspended process leaves its count alone, so
        // one resume undoes both calls.
        super::set_suspended(pid, created, true).unwrap();
        super::set_suspended(pid, created, false).unwrap();
        assert!(settles(pid, birth, false));

        // Another tool's extra suspend survives one resume, and the next one clears it.
        super::set_suspended(pid, created, true).unwrap();
        assert!(unsafe { crate::nt::NtSuspendProcess(handle.0) }.is_ok());
        assert!(matches!(
            super::set_suspended(pid, created, false),
            Err(super::ActionError::StillSuspended)
        ));
        super::set_suspended(pid, created, false).unwrap();
        assert!(settles(pid, birth, false));

        // A thread the program suspended itself stays suspended after a
        // suspend and resume, while the rest run again.
        let mut buf = crate::util::AlignedBuf::with_capacity(512 * 1024);
        crate::nt::query_system_information(
            windows::Wdk::System::SystemInformation::SystemProcessInformation,
            &mut buf,
        )
        .unwrap();
        let threads: Vec<u32> = crate::nt::ProcessIter::new(&buf)
            .find(|e| e.info.unique_process_id.0 as usize as u32 == pid)
            .map(|e| {
                e.threads
                    .iter()
                    .map(|t| t.unique_thread.0 as usize as u32)
                    .collect()
            })
            .unwrap();
        if threads.len() < 2 {
            return; // Nothing would be left running to tell the cases apart.
        }
        use windows::Win32::System::Threading::{OpenThread, SuspendThread, THREAD_SUSPEND_RESUME};
        let own = super::OwnedHandle(
            unsafe { OpenThread(THREAD_SUSPEND_RESUME, false, threads[0]) }.unwrap(),
        );
        assert_ne!(unsafe { SuspendThread(own.0) }, u32::MAX);
        super::set_suspended(pid, created, true).unwrap();
        super::set_suspended(pid, created, false).unwrap();
        assert_eq!(
            crate::process::suspension(pid, birth).unwrap(),
            Some(crate::process::Suspension::Partial)
        );
    }

    #[test]
    fn the_desktop_window_manager_and_argus_service_are_essential() {
        for name in [
            "dwm.exe",
            "DWM.EXE",
            "argus-service.exe",
            "argus-service-123-456.exe",
        ] {
            assert!(super::essential_image(name), "{name}");
        }
        for name in [
            "explorer.exe",
            "argus.exe",
            "argus-service.txt",
            "notdwm.exe",
        ] {
            assert!(!super::essential_image(name), "{name}");
        }
        use windows::Win32::System::Threading::GetCurrentProcess;
        let own = super::image_name(unsafe { GetCurrentProcess() }).unwrap();
        assert!(own.to_lowercase().ends_with(".exe") && !own.contains('\\'));
    }

    #[test]
    fn suspension_requires_a_successful_critical_process_query() {
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::System::Threading::GetCurrentProcess;
        assert!(super::require_suspendable(HANDLE::default()).is_err());
        assert!(super::require_suspendable(unsafe { GetCurrentProcess() }).is_ok());
    }

    #[test]
    fn unresolved_identity_never_uses_the_legacy_pid_only_action_path() {
        assert!(matches!(
            super::InstancePolicy::from_birth(ProcessBirthMs::PENDING),
            Err(super::ActionError::NotFound)
        ));
        assert!(matches!(
            super::open_with_policy(
                std::process::id(),
                super::InstancePolicy::KernelBoot,
                super::PROCESS_QUERY_LIMITED_INFORMATION
            ),
            Err(super::ActionError::NotFound)
        ));
        let other_pid = std::process::id().max(5).wrapping_add(1);
        for birth in [ProcessBirthMs::PENDING, ProcessBirthMs::KERNEL_BOOT] {
            assert!(matches!(
                super::set_suspended(other_pid, birth, true),
                Err(super::ActionError::NotFound)
            ));
            assert!(matches!(
                crate::app_windows::control(
                    std::process::id(),
                    birth,
                    None,
                    crate::app_windows::WindowAction::Minimize
                ),
                Err(super::ActionError::NotFound)
            ));
            assert!(matches!(
                crate::debugger::attach(std::process::id(), birth),
                Err(super::ActionError::NotFound)
            ));
        }
    }

    #[test]
    fn settles_short_circuits_immediately_when_target_exits() {
        use std::os::windows::{io::AsRawHandle, process::CommandExt};
        let mut child = std::process::Command::new("cmd.exe")
            .args(["/d", "/c", "exit 0"])
            .stdout(std::process::Stdio::null())
            .creation_flags(windows::Win32::System::Threading::CREATE_NO_WINDOW.0)
            .spawn()
            .unwrap();
        let pid = child.id();
        let handle = HANDLE(child.as_raw_handle());
        let (mut created, mut exited, mut kernel, mut user) = Default::default();
        unsafe { GetProcessTimes(handle, &mut created, &mut exited, &mut kernel, &mut user) }
            .unwrap();
        let birth =
            UnixBirthMs::try_from(NtBirthTicks(filetime_ticks(created)).to_birth_ms()).unwrap();
        let _ = child.wait();
        let started = Instant::now();
        assert!(super::settles(handle, pid, birth, false));
        assert!(started.elapsed() < Duration::from_millis(100));
    }
    use super::*;

    #[test]
    fn criticality_unknown_never_authorizes_an_operation_even_when_forced() {
        for allow in [false, true] {
            let mut called = false;
            let result = permit_termination(Err(ActionError::CriticalityUnknown), allow)
                .map(|()| called = true);
            assert!(matches!(result, Err(ActionError::CriticalityUnknown)));
            assert!(!called);
            assert!(permit_termination(Ok(false), allow).is_ok());
        }
        assert!(matches!(
            permit_termination(Ok(true), false),
            Err(ActionError::Critical)
        ));
        assert!(permit_termination(Ok(true), true).is_ok());
        let mut report = TreeKillReport::default();
        report.note_outcome(false, true, false);
        assert_eq!((report.failed, report.criticality_unknown), (1, 1));
    }

    #[test]
    fn criticality_uses_limited_query_on_the_owned_dacl_fixture() {
        use std::ffi::c_void;
        use std::os::windows::{io::AsRawHandle, process::CommandExt};
        use std::process::{Command, Stdio};
        type Handle = *mut c_void;
        #[link(name = "advapi32")]
        unsafe extern "system" {
            fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
                s: *const u16,
                revision: u32,
                sd: *mut Handle,
                len: *mut u32,
            ) -> i32;
            fn SetKernelObjectSecurity(h: Handle, info: u32, sd: Handle) -> i32;
        }
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn LocalFree(h: Handle) -> Handle;
        }
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "actions::tests::criticality_child", "--ignored"])
            .creation_flags(0x08000000)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let sddl: Vec<u16> = "D:P(D;;0x0400;;;WD)(A;;0x00121001;;;WD)"
            .encode_utf16()
            .chain([0])
            .collect();
        let mut sd = std::ptr::null_mut();
        unsafe {
            assert_ne!(
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    sddl.as_ptr(),
                    1,
                    &mut sd,
                    std::ptr::null_mut()
                ),
                0
            );
            let result = SetKernelObjectSecurity(child.as_raw_handle(), 4, sd);
            LocalFree(sd);
            assert_ne!(result, 0);
        }
        let (mut child_created, mut exited, mut kernel, mut user) = Default::default();
        unsafe {
            GetProcessTimes(
                HANDLE(child.as_raw_handle()),
                &mut child_created,
                &mut exited,
                &mut kernel,
                &mut user,
            )
        }
        .unwrap();
        let child_birth =
            UnixBirthMs::try_from(NtBirthTicks(filetime_ticks(child_created)).to_birth_ms())
                .unwrap();
        // CI may enable SeDebugPrivilege on the process token. Limit only this
        // thread's access checks so parallel tests keep their original rights.
        use windows::Win32::Security::{
            CreateRestrictedToken, DISABLE_MAX_PRIVILEGE, ImpersonateLoggedOnUser, RevertToSelf,
            TOKEN_DUPLICATE, TOKEN_QUERY,
        };
        use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
        let mut token = windows::Win32::Foundation::HANDLE::default();
        unsafe {
            OpenProcessToken(
                GetCurrentProcess(),
                TOKEN_QUERY | TOKEN_DUPLICATE,
                &mut token,
            )
        }
        .unwrap();
        let token = OwnedHandle(token);
        let mut restricted = windows::Win32::Foundation::HANDLE::default();
        unsafe {
            CreateRestrictedToken(
                token.0,
                DISABLE_MAX_PRIVILEGE,
                None,
                None,
                None,
                &mut restricted,
            )
        }
        .unwrap();
        let restricted = OwnedHandle(restricted);
        struct Revert;
        impl Drop for Revert {
            fn drop(&mut self) {
                if unsafe { RevertToSelf() }.is_err() {
                    std::process::abort();
                }
            }
        }
        unsafe { ImpersonateLoggedOnUser(restricted.0) }.unwrap();
        let revert = Revert;
        let full = unsafe {
            OpenProcess(
                windows::Win32::System::Threading::PROCESS_QUERY_INFORMATION,
                false,
                child.id(),
            )
        };
        if let Ok(handle) = full {
            drop(OwnedHandle(handle));
            panic!("fixture must deny full query");
        }
        let handle = open_verified(child.id(), child_birth, PROCESS_TERMINATE).unwrap();
        assert!(matches!(criticality(&handle), Ok(false)));
        assert!(permit_termination(criticality(&handle), false).is_ok());
        drop(handle);
        drop(revert);
        // No termination request is issued. EOF lets only this helper exit itself.
        drop(child.stdin.take());
        assert!(child.wait().unwrap().success());
    }

    #[test]
    #[ignore = "owned subprocess fixture, called by the parent regression"]
    fn criticality_child() {
        use std::io::Read;
        let mut byte = [0u8];
        let _ = std::io::stdin().read(&mut byte);
    }

    #[test]
    fn errors_keep_their_wire_form() {
        // The UI (`actions.<action>.error.<kind>`) and the service protocol read these tags.
        let json = |e: ActionError| serde_json::to_string(&e).unwrap();
        assert_eq!(
            json(ActionError::AccessDenied),
            r#"{"kind":"accessDenied"}"#
        );
        assert_eq!(json(ActionError::NotFound), r#"{"kind":"notFound"}"#);
        assert_eq!(json(ActionError::Critical), r#"{"kind":"critical"}"#);
        assert_eq!(
            json(ActionError::CriticalityUnknown),
            r#"{"kind":"criticalityUnknown"}"#
        );
        assert_eq!(json(ActionError::Refused), r#"{"kind":"refused"}"#);
        assert_eq!(
            json(ActionError::StillSuspended),
            r#"{"kind":"stillSuspended"}"#
        );
        assert_eq!(json(ActionError::Ipv4Only), r#"{"kind":"ipv4Only"}"#);
        assert_eq!(
            json(ActionError::Os { code: 0x8007_0020 }),
            r#"{"kind":"os","message":{"code":2147942432}}"#
        );
        assert_eq!(
            json(ActionError::Shell { code: 0x7C }),
            r#"{"kind":"shell","message":{"code":124}}"#
        );
        assert_eq!(
            json(ActionError::Launchd { code: 5 }),
            r#"{"kind":"launchd","message":{"code":5}}"#
        );
        assert_eq!(json(ActionError::Failed), r#"{"kind":"failed"}"#);
        assert!(matches!(
            serde_json::from_str(r#"{"kind":"stillSuspended"}"#),
            Ok(ActionError::StillSuspended)
        ));
    }

    #[test]
    fn a_tree_report_keeps_whether_updating_the_service_would_help() {
        let mut report = TreeKillReport::default();
        report.note_outcome(true, false, false);
        report.note_outcome(false, false, false);
        report.note_outcome(false, true, false);
        // Gone or denied for good: an update would not help.
        assert!(!report.service_outdated);
        report.note_outcome(false, false, true);
        report.note_outcome(true, false, false);
        assert_eq!(
            (report.terminated, report.failed, report.criticality_unknown),
            (2, 3, 1)
        );
        assert!(report.service_outdated);
        // As the UI and the service protocol read it.
        assert_eq!(
            serde_json::to_string(&report).unwrap(),
            r#"{"terminated":2,"failed":3,"criticalityUnknown":1,"serviceOutdated":true}"#
        );
    }
}

#[cfg(all(test, any(windows, target_os = "macos")))]
mod tree_tests {
    use std::collections::HashSet;

    use crate::ProcessBirthMs;

    #[test]
    fn collect_tree_order_breaks_same_millisecond_ppid_cycles() {
        let birth = ProcessBirthMs::from_raw(1_700_000_000_000);
        // 10 -> 20 -> 30 -> 20 cycle sharing the same 1 ms birth timestamp.
        let procs = vec![
            (10, 1, birth),
            (20, 10, birth),
            (30, 20, birth),
            (20, 30, birth),
        ];
        let mut visited = HashSet::from([(10, birth)]);
        let order = super::collect_tree_order(&procs, &[(10, birth)], &mut visited);
        assert_eq!(order.len(), 2);
        assert!(order.contains(&(20, birth)));
        assert!(order.contains(&(30, birth)));
    }

    #[test]
    fn collect_tree_order_discovers_orphaned_descendants_of_exited_seeds() {
        let t0 = ProcessBirthMs::from_raw(1_700_000_000_000);
        let t1 = ProcessBirthMs::from_raw(1_700_000_000_010);
        let t2 = ProcessBirthMs::from_raw(1_700_000_000_020);
        let t3 = ProcessBirthMs::from_raw(1_700_000_000_050);
        // Intermediate seed 20 (t1) was already killed in sweep 0; its child 30 (t2)
        // survived, and PID 20 was even recycled later at t3 by an unrelated process.
        let procs = vec![(10, 1, t0), (30, 20, t2), (20, 1, t3)];
        let mut visited = HashSet::from([(10, t0), (20, t1)]);
        let order = super::collect_tree_order(&procs, &[(10, t0), (20, t1)], &mut visited);
        assert_eq!(order, vec![(30, t2)]);
    }
}
