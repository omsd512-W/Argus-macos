//! macOS's process table, read through the `KERN_PROC` sysctl: identities,
//! owners, start times, states and executable paths, shared by collection and
//! the process actions.
//!
//! The kernel answers this sysctl for every process, whoever owns it, while
//! `libproc`'s detailed flavors answer only for the caller's own.
//!
//! A module of its own rather than a part of `mac`: the actions verify what
//! they change here, and neither the collection nor this table may depend on
//! the operations.

use std::ffi::{c_int, c_void};

const CTL_KERN: c_int = 1;
const KERN_PROC: c_int = 14;
const KERN_PROC_ALL: c_int = 0;
const KERN_PROC_PID: c_int = 1;
const KERN_PROCARGS2: c_int = 49;

/// `sizeof(struct kinfo_proc)`, and the offsets of the fields read from it:
/// `extern_proc` first, `eproc` at 296 (probed against the SDK's headers).
const KINFO_SIZE: usize = 648;
const START_SECONDS: usize = 0;
const START_MICROS: usize = 8;
const FLAGS: usize = 32;
const STATE: usize = 36;
const PID: usize = 40;
const NICE: usize = 242;
const COMM: std::ops::Range<usize> = 243..260;
const EFFECTIVE_UID: usize = 420;
const PARENT: usize = 560;

/// `SSTOP` and `SZOMB`, from `sys/proc.h`: suspended, and ended but not yet
/// collected by its parent.
const STOPPED: u8 = 4;
const ZOMBIE: u8 = 5;

/// `P_TRANSLATED`, from `sys/proc.h`: an Intel program run through Rosetta.
const TRANSLATED: i32 = 0x0002_0000;

unsafe extern "C" {
    fn sysctl(
        name: *mut c_int,
        namelen: u32,
        oldp: *mut c_void,
        oldlenp: *mut usize,
        newp: *mut c_void,
        newlen: usize,
    ) -> c_int;
}

unsafe extern "C" {
    fn geteuid() -> u32;
}

/// `PROC_PIDUNIQIDENTIFIERINFO`, which the kernel answers for every process,
/// and the size of `struct proc_uniqidentifierinfo` with the place of its
/// `p_idversion`. Neither is in the SDK's headers.
const IDENTIFIERS: c_int = 17;
const IDENTIFIERS_SIZE: usize = 56;
const VERSION: usize = 32;

#[link(name = "proc")]
unsafe extern "C" {
    fn proc_pidpath(pid: c_int, buffer: *mut c_void, buffersize: u32) -> c_int;
    fn proc_pidinfo(
        pid: c_int,
        flavor: c_int,
        arg: u64,
        buffer: *mut c_void,
        buffersize: c_int,
    ) -> c_int;
}

/// A live process as BSD reports it: what an action verifies before it acts
/// on a PID, and what the desktop shell is found by.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcessInfo {
    pub pid: u32,
    pub ppid: u32,
    /// The effective user id the process runs as.
    pub uid: u32,
    /// The BSD nice value, -20 (highest) to 20 (lowest).
    pub nice: i32,
    /// The start time in Unix milliseconds, as snapshots carry it.
    pub birth_ms: i64,
    /// The process is stopped, as `SIGSTOP` leaves it.
    pub suspended: bool,
    /// The program is made for Intel processors and runs translated.
    pub translated: bool,
    /// The name the kernel keeps, cut after 16 bytes: the executable's file
    /// name (`process_path`) is the whole one.
    pub name: String,
}

/// The entries `mib` selects. The table can grow between the size query and
/// the read, which then fails for want of room: it is asked again.
pub(crate) fn entries(mib: &mut [c_int]) -> Vec<u8> {
    for _ in 0..4 {
        let mut size = 0usize;
        let asked = unsafe {
            sysctl(
                mib.as_mut_ptr(),
                mib.len() as u32,
                std::ptr::null_mut(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        if asked != 0 || size == 0 {
            return Vec::new();
        }
        size += 16 * KINFO_SIZE;
        let mut buffer = vec![0u8; size];
        let read = unsafe {
            sysctl(
                mib.as_mut_ptr(),
                mib.len() as u32,
                buffer.as_mut_ptr().cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        if read == 0 {
            buffer.truncate(size);
            return buffer;
        }
    }
    Vec::new()
}

/// One `kinfo_proc`; none for a zombie, which holds nothing but its exit
/// status and cannot be acted on.
fn process_info(entry: &[u8]) -> Option<ProcessInfo> {
    let int = |at: usize| i32::from_ne_bytes(entry[at..at + 4].try_into().expect("4 bytes"));
    if entry[STATE] == ZOMBIE {
        return None;
    }
    let seconds = i64::from_ne_bytes(
        entry[START_SECONDS..START_SECONDS + 8]
            .try_into()
            .expect("8 bytes"),
    );
    let comm = &entry[COMM];
    let end = comm.iter().position(|b| *b == 0).unwrap_or(comm.len());
    Some(ProcessInfo {
        pid: u32::try_from(int(PID)).ok()?,
        ppid: u32::try_from(int(PARENT)).unwrap_or(0),
        uid: int(EFFECTIVE_UID) as u32,
        nice: i32::from(entry[NICE] as i8),
        birth_ms: seconds
            .saturating_mul(1000)
            .saturating_add(i64::from(int(START_MICROS)) / 1000),
        suspended: entry[STATE] == STOPPED,
        translated: int(FLAGS) & TRANSLATED != 0,
        name: String::from_utf8_lossy(&comm[..end]).into_owned(),
    })
}

/// The identity of a live process, or `None` when it is gone.
pub fn process_identity(pid: u32) -> Option<ProcessInfo> {
    let mut mib = [
        CTL_KERN,
        KERN_PROC,
        KERN_PROC_PID,
        c_int::try_from(pid).ok()?,
    ];
    entries(&mut mib)
        .as_chunks::<KINFO_SIZE>()
        .0
        .iter()
        .filter_map(|entry| process_info(entry))
        .find(|process| process.pid == pid)
}

/// Whether the process is stopped (suspended), or `None` when it is gone.
pub fn process_suspended(pid: u32) -> Option<bool> {
    Some(process_identity(pid)?.suspended)
}

/// Every live process by PID, the kernel's own (`kernel_task`, PID 0) first.
pub fn process_lineage() -> Vec<ProcessInfo> {
    let mut processes: Vec<_> = entries(&mut [CTL_KERN, KERN_PROC, KERN_PROC_ALL])
        .as_chunks::<KINFO_SIZE>()
        .0
        .iter()
        .filter_map(|entry| process_info(entry))
        .collect();
    processes.sort_unstable_by_key(|process| process.pid);
    processes
}

/// The executable path of a process, or `None` when it cannot be read.
pub fn process_path(pid: u32) -> Option<String> {
    if pid == 0 {
        return None;
    }
    let mut buffer = vec![0u8; 4096];
    let len = unsafe {
        proc_pidpath(
            pid as c_int,
            buffer.as_mut_ptr().cast(),
            buffer.len() as u32,
        )
    };
    (len > 0).then(|| String::from_utf8_lossy(&buffer[..len as usize]).into_owned())
}

/// The number the kernel gives the program a process runs. A process that
/// becomes another program (`exec`), be it the same one over again, keeps its
/// PID and its start time but not this. `None` when it is gone.
pub fn process_version(pid: u32) -> Option<i32> {
    let mut answer = [0u8; IDENTIFIERS_SIZE];
    let read = unsafe {
        proc_pidinfo(
            c_int::try_from(pid).ok()?,
            IDENTIFIERS,
            0,
            answer.as_mut_ptr().cast(),
            IDENTIFIERS_SIZE as c_int,
        )
    };
    let version = answer[VERSION..VERSION + 4].try_into().expect("4 bytes");
    (read == IDENTIFIERS_SIZE as c_int).then(|| i32::from_ne_bytes(version))
}

/// What a process was started with.
#[derive(Debug, PartialEq)]
pub struct Started {
    /// The path the program was run by: where it was then, which is not where
    /// it is once an update has moved it away.
    pub program: String,
    /// Its name first.
    pub arguments: Vec<String>,
}

/// None where the system refuses, as it does for another account's process,
/// or the process has ended.
pub fn process_started(pid: u32) -> Option<Started> {
    let mut mib = [CTL_KERN, KERN_PROCARGS2, c_int::try_from(pid).ok()?];
    let mut read = |buffer: *mut c_void, size: &mut usize| unsafe {
        sysctl(
            mib.as_mut_ptr(),
            mib.len() as u32,
            buffer,
            size,
            std::ptr::null_mut(),
            0,
        ) == 0
    };
    let mut size = 0;
    if !read(std::ptr::null_mut(), &mut size) || size == 0 {
        return None;
    }
    let mut buffer = vec![0u8; size];
    if !read(buffer.as_mut_ptr().cast(), &mut size) {
        return None;
    }
    buffer.truncate(size);
    started(&buffer)
}

/// The parts of a `KERN_PROCARGS2` answer: their number, the program's
/// path with its padding, the arguments, and then the environment, which is
/// left alone. It can hold secrets, and nobody asks for it here.
fn started(answer: &[u8]) -> Option<Started> {
    let (count, rest) = answer.split_first_chunk::<4>()?;
    let count = usize::try_from(i32::from_ne_bytes(*count)).ok()?;
    let path = rest.iter().position(|byte| *byte == 0)?;
    let start = path + rest[path..].iter().position(|byte| *byte != 0)?;
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    let arguments: Vec<String> = rest[start..]
        .split(|byte| *byte == 0)
        .take(count)
        .map(text)
        .collect();
    (count > 0 && arguments.len() == count).then(|| Started {
        program: text(&rest[..path]),
        arguments,
    })
}

/// Whether a process is this account's: the system tells no more than its
/// identity, memory and processor time of the others.
pub fn own_account(process: &ProcessInfo) -> bool {
    process.uid == unsafe { geteuid() }
}

/// The base priority that stands for a BSD nice value: the numbers Task
/// Manager's priority classes use, so the interface names the same classes
/// on both platforms. The bands meet halfway between the nice values the
/// actions set for the classes.
pub fn base_priority_of_nice(nice: i32) -> i32 {
    match nice {
        i32::MIN..=-15 => 24,
        -14..=-8 => 13,
        -7..=-3 => 10,
        -2..=4 => 8,
        5..=14 => 6,
        _ => 4,
    }
}

/// A program of the tests' own, under a name and in a folder of its own. The
/// system's are of no use: macOS ends a copy of one as it starts.
#[cfg(test)]
pub(crate) mod own_program {
    use super::{process_identity, process_path};
    use crate::identity::ProcessBirthMs;
    use std::io::Read;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Stdio};
    use std::time::{Duration, Instant};

    /// Set for the copy, whose one test (`waits_to_be_ended`) then waits.
    const WAITS: &str = "ARGUS_TEST_PROGRAM_WAITS";

    pub(crate) struct OwnProgram {
        child: Child,
        path: PathBuf,
        created: ProcessBirthMs,
    }

    impl OwnProgram {
        /// Starts a copy of this test program named `name`.
        pub(crate) fn start(name: &str) -> Self {
            static STARTED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            let folder = std::env::temp_dir().join(format!(
                "argus-program-{}-{}",
                std::process::id(),
                STARTED.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&folder).unwrap();
            let path = folder.join(name);
            std::fs::copy(std::env::current_exe().unwrap(), &path).unwrap();
            Self::run(path)
        }

        /// Starts the same copy once more.
        pub(crate) fn again(&self) -> Self {
            Self::run(self.path.clone())
        }

        fn run(path: PathBuf) -> Self {
            let path = path.canonicalize().unwrap();
            let mut child = Command::new(&path)
                .args(["--exact", "mac_proc::own_program::waits_to_be_ended"])
                .arg("--nocapture")
                .env(WAITS, "1")
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            // Its first words: the program is loaded then. The system ends
            // one whose file goes before that.
            let mut said = [0];
            child
                .stdout
                .as_mut()
                .unwrap()
                .read_exact(&mut said)
                .unwrap();
            assert_eq!(process_path(child.id()).as_deref(), path.to_str());
            let created = process_identity(child.id()).unwrap().birth_ms.into();
            Self {
                child,
                path,
                created,
            }
        }

        pub(crate) fn pid(&self) -> u32 {
            self.child.id()
        }

        pub(crate) fn created(&self) -> ProcessBirthMs {
            self.created
        }

        pub(crate) fn path(&self) -> &Path {
            &self.path
        }

        pub(crate) fn ended_within(&mut self, wait: Duration) -> bool {
            let deadline = Instant::now() + wait;
            while self.child.try_wait().unwrap().is_none() {
                if Instant::now() >= deadline {
                    return false;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            true
        }
    }

    /// Ends the program however the test ends, and takes its folder away.
    impl Drop for OwnProgram {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
            let _ = std::fs::remove_file(&self.path);
            if let Some(folder) = self.path.parent() {
                let _ = std::fs::remove_dir(folder);
            }
        }
    }

    /// What the copy does; nothing in this program itself.
    #[test]
    fn waits_to_be_ended() {
        if std::env::var_os(WAITS).is_some() {
            std::thread::sleep(Duration::from_secs(60));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_table_holds_this_process_as_the_system_started_it() {
        let me = process_identity(std::process::id()).unwrap();
        assert_eq!(me.pid, std::process::id());
        assert_eq!(me.ppid, std::os::unix::process::parent_id());
        assert!(!me.suspended && !me.translated);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        assert!(me.birth_ms <= now && me.birth_ms > now - 24 * 3_600_000);
        let path = process_path(me.pid).unwrap();
        let file = path.rsplit('/').next().unwrap();
        assert!(!me.name.is_empty() && file.starts_with(&me.name));
    }

    #[test]
    fn the_table_lists_the_kernel_and_other_accounts_processes() {
        let all = process_lineage();
        let named = |pid: u32| all.iter().find(|process| process.pid == pid).unwrap();
        assert_eq!((named(0).name.as_str(), named(0).uid), ("kernel_task", 0));
        assert_eq!((named(1).name.as_str(), named(1).uid), ("launchd", 0));
        assert!(all.is_sorted_by_key(|process| process.pid));
    }

    #[test]
    fn a_translated_process_is_told_by_its_flag() {
        let mut entry = vec![0u8; KINFO_SIZE];
        entry[FLAGS..FLAGS + 4].copy_from_slice(&0x0000_4004_i32.to_ne_bytes());
        assert!(!process_info(&entry).unwrap().translated);
        entry[FLAGS..FLAGS + 4].copy_from_slice(&0x0002_4004_i32.to_ne_bytes());
        assert!(process_info(&entry).unwrap().translated);
    }

    #[test]
    fn arguments_end_where_the_environment_begins() {
        let mut answer = 3_i32.to_ne_bytes().to_vec();
        answer.extend(b"/bin/tool\0\0\0\0tool\0a b\0\0TOKEN=hidden\0");
        let found = started(&answer).unwrap();
        assert_eq!(found.program, "/bin/tool");
        assert_eq!(found.arguments, ["tool", "a b", ""]);
        // Cut short, it is no answer.
        assert_eq!(started(&answer[..19]), None);
        assert_eq!(started(&answer[..4]), None);
        assert_eq!(started(&[]), None);
    }

    #[test]
    fn the_arguments_of_a_process_are_those_it_was_started_with() {
        let mut child = std::process::Command::new("/bin/sleep")
            .args(["30"])
            .env("ARGUS_TEST_SECRET", "hidden")
            .spawn()
            .unwrap();
        let found = process_started(child.id());
        let info = process_identity(child.id()).unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
        let found = found.unwrap();
        assert_eq!(found.program, "/bin/sleep");
        assert_eq!(found.arguments, ["/bin/sleep", "30"]);
        assert!(own_account(&info));
        assert!(!own_account(&process_identity(1).unwrap()));
        assert_eq!(process_started(1), None);
    }

    #[test]
    fn a_process_that_does_not_exist_has_no_identity() {
        assert_eq!(process_identity(u32::MAX), None);
        assert_eq!(process_identity(i32::MAX as u32), None);
    }

    #[test]
    fn nice_values_name_the_priority_classes_the_interface_shows() {
        assert_eq!(base_priority_of_nice(-20), 24);
        assert_eq!(base_priority_of_nice(-10), 13);
        assert_eq!(base_priority_of_nice(-5), 10);
        assert_eq!(base_priority_of_nice(-1), 8);
        assert_eq!(base_priority_of_nice(0), 8);
        assert_eq!(base_priority_of_nice(5), 6);
        assert_eq!(base_priority_of_nice(10), 6);
        assert_eq!(base_priority_of_nice(19), 4);
    }
}
