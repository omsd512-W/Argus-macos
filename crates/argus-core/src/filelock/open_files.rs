//! What holds a file or folder on macOS: each process is asked for the files
//! it has open, the folders it works from and the files mapped into its
//! memory, its program and libraries among them.
//!
//! The kernel answers only for processes of the same account, as it does to
//! `lsof` without root; the others are counted, not guessed at. A question
//! about a file on a share that no longer answers can wait forever, so the
//! reading runs on a thread of its own and what it has found by the deadline
//! is the answer.

use std::{
    collections::{HashMap, HashSet},
    ffi::{c_int, c_void},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::mpsc,
    time::{Duration, Instant},
};

use super::{LockReport, Locker};
use crate::{
    error::ActionError,
    handles::{HandleSummary, MAX_LOCKERS, MAX_PATH_BYTES, PathValidationError},
    identity::ProcessBirthMs,
    mac_proc::{ProcessInfo, process_lineage, process_path},
};

const DEADLINE: Duration = Duration::from_secs(12);
/// Paths asked about at once, as on Windows.
const MAX_PATHS: usize = 32;

const PROC_PIDLISTFDS: c_int = 1;
const PROC_PIDVNODEPATHINFO: c_int = 9;
/// The next region backed by a file, from an address on
/// (`PROC_PIDREGIONPATHINFO2`, in the kernel's headers but not the SDK's).
const PROC_PIDREGIONPATHINFO2: c_int = 22;
const PROC_PIDFDVNODEPATHINFO: c_int = 2;
const PROX_FDTYPE_VNODE: u32 = 1;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct FileDescriptor {
    number: i32,
    kind: u32,
}

/// `struct vnode_info_path`: the file's attributes, of which the device and
/// the inode, and its path.
#[repr(C)]
#[derive(Clone, Copy)]
struct VnodePath {
    device: u32,
    mode: u16,
    links: u16,
    inode: u64,
    attributes: [u8; 136],
    path: [u8; 1024],
}

/// `struct vnode_fdinfowithpath`.
#[repr(C)]
#[derive(Clone, Copy)]
struct OpenFile {
    file: [u8; 24],
    vnode: VnodePath,
}

/// `struct proc_vnodepathinfo`: the working folder and the root.
#[repr(C)]
#[derive(Clone, Copy)]
struct Folders {
    current: VnodePath,
    root: VnodePath,
}

/// `struct proc_regionwithpathinfo`.
#[repr(C)]
#[derive(Clone, Copy)]
struct MappedRegion {
    region: [u64; 10],
    address: u64,
    size: u64,
    vnode: VnodePath,
}

unsafe extern "C" {
    fn proc_pidinfo(
        pid: c_int,
        flavor: c_int,
        arg: u64,
        buffer: *mut c_void,
        buffersize: c_int,
    ) -> c_int;
    fn proc_pidfdinfo(
        pid: c_int,
        fd: c_int,
        flavor: c_int,
        buffer: *mut c_void,
        buffersize: c_int,
    ) -> c_int;
}

impl VnodePath {
    fn path(&self) -> Option<PathBuf> {
        let end = self.path.iter().position(|&byte| byte == 0)?;
        let path = std::str::from_utf8(&self.path[..end]).ok()?;
        (!path.is_empty()).then(|| path.into())
    }
}

/// A file or folder asked about.
#[derive(Clone)]
struct Target {
    path: PathBuf,
    folder: bool,
    device: u32,
    inode: u64,
}

impl Target {
    /// `path` as given, followed to what it names.
    fn new(path: &str) -> Result<Self, ActionError> {
        let failed = |error: std::io::Error| match error.kind() {
            std::io::ErrorKind::NotFound => ActionError::NotFound,
            std::io::ErrorKind::PermissionDenied => ActionError::AccessDenied,
            _ => ActionError::Failed,
        };
        let path = std::fs::canonicalize(path).map_err(failed)?;
        let found = std::fs::metadata(&path).map_err(failed)?;
        Ok(Self {
            folder: found.is_dir(),
            device: found.dev() as u32,
            inode: found.ino(),
            path,
        })
    }

    /// The file itself, under whichever of its names it was opened, or
    /// anything in the folder.
    fn holds(&self, vnode: &VnodePath, path: &Path) -> bool {
        (vnode.device == self.device && vnode.inode == self.inode)
            || (self.folder && path.starts_with(&self.path))
    }
}

/// One process's answer.
enum Answer {
    Files {
        process: ProcessInfo,
        /// The files and folders in question that it uses.
        held: HashSet<PathBuf>,
        asked: usize,
    },
    Refused,
}

/// The processes using `paths`, or anything in them where they are folders.
pub fn find_lockers(paths: &[String]) -> Result<LockReport, ActionError> {
    if paths.is_empty()
        || paths.len() > MAX_PATHS
        || paths.iter().map(String::len).sum::<usize>() > MAX_PATH_BYTES
    {
        return Err(PathValidationError::TooManyPaths.into());
    }
    let targets = paths
        .iter()
        .map(|path| Target::new(path))
        .collect::<Result<Vec<_>, _>>()?;
    let started = Instant::now();
    let (answers, received) = mpsc::channel();
    std::thread::Builder::new()
        .name("open files".into())
        .spawn(move || {
            for process in process_lineage() {
                // Nobody waits for the answer past the deadline.
                if answers.send(ask(process, &targets)).is_err() {
                    return;
                }
            }
        })
        .map_err(|_| ActionError::Failed)?;

    let mut report = LockReport::default();
    let mut summary = HandleSummary {
        available: true,
        ..Default::default()
    };
    loop {
        match received.recv_timeout(DEADLINE.saturating_sub(started.elapsed())) {
            Ok(Answer::Files {
                process,
                held,
                asked,
            }) => {
                report.files_checked += 1;
                summary.checked += asked;
                if held.is_empty() {
                    continue;
                }
                if report.lockers.len() == MAX_LOCKERS {
                    summary.truncated = true;
                    break;
                }
                report.lockers.push(locker(process, &held));
            }
            Ok(Answer::Refused) => summary.denied_processes += 1,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                summary.timeouts = 1;
                break;
            }
        }
    }
    report.lockers.sort_by_key(|l| (l.pid, l.create_time));
    report.handles = Some(summary);
    Ok(report)
}

fn locker(process: ProcessInfo, held: &HashSet<PathBuf>) -> Locker {
    Locker {
        pid: process.pid,
        create_time: ProcessBirthMs::from_raw(process.birth_ms),
        app_name: process_path(process.pid)
            .and_then(|path| Some(path.rsplit('/').next()?.to_owned()))
            .unwrap_or(process.name),
        service: None,
        kind: "other".into(),
        handle_count: held.len(),
        // The first by name, so that checking again shows the same one.
        handle_path: held.iter().min().map(|path| path.display().to_string()),
    }
}

/// What `process` uses of `targets`.
fn ask(process: ProcessInfo, targets: &[Target]) -> Answer {
    let pid = process.pid as c_int;
    let Some(descriptors) = descriptors(pid) else {
        return Answer::Refused;
    };
    let mut held = HashSet::new();
    let mut asked = 0;
    let mut check = |vnode: &VnodePath| {
        asked += 1;
        if let Some(path) = vnode.path()
            && targets.iter().any(|target| target.holds(vnode, &path))
        {
            held.insert(path);
        }
    };
    for descriptor in descriptors {
        if descriptor.kind == PROX_FDTYPE_VNODE
            && let Some(open) = answer::<OpenFile>(|buffer, size| unsafe {
                proc_pidfdinfo(
                    pid,
                    descriptor.number,
                    PROC_PIDFDVNODEPATHINFO,
                    buffer,
                    size,
                )
            })
        {
            check(&open.vnode);
        }
    }
    if let Some(folders) = answer::<Folders>(|buffer, size| unsafe {
        proc_pidinfo(pid, PROC_PIDVNODEPATHINFO, 0, buffer, size)
    }) {
        check(&folders.current);
        check(&folders.root);
    }
    // A library maps its parts one after another: each file once.
    let mut mapped = HashMap::new();
    let mut address = 0;
    while let Some(region) = answer::<MappedRegion>(|buffer, size| unsafe {
        proc_pidinfo(pid, PROC_PIDREGIONPATHINFO2, address, buffer, size)
    }) {
        let next = region.address.saturating_add(region.size);
        if next <= address {
            break;
        }
        address = next;
        mapped
            .entry((region.vnode.device, region.vnode.inode))
            .or_insert_with(|| check(&region.vnode));
    }
    Answer::Files {
        process,
        held,
        asked,
    }
}

/// The descriptors `pid` has open; none where the process is another
/// account's or has ended.
fn descriptors(pid: c_int) -> Option<Vec<FileDescriptor>> {
    const SIZE: usize = size_of::<FileDescriptor>();
    let list = |buffer: *mut c_void, size: usize| unsafe {
        proc_pidinfo(pid, PROC_PIDLISTFDS, 0, buffer, size as c_int)
    };
    let needed = list(std::ptr::null_mut(), 0);
    if needed <= 0 {
        return None;
    }
    // Room for those opened in between.
    let mut found = vec![FileDescriptor::default(); needed as usize / SIZE + 32];
    let filled = list(found.as_mut_ptr().cast(), found.len() * SIZE);
    if filled <= 0 {
        return None;
    }
    found.truncate(filled as usize / SIZE);
    Some(found)
}

/// A whole `T` from a call that fills one and returns its size.
fn answer<T: Copy>(call: impl FnOnce(*mut c_void, c_int) -> c_int) -> Option<T> {
    let mut value = std::mem::MaybeUninit::<T>::zeroed();
    let size = size_of::<T>() as c_int;
    let filled = call(value.as_mut_ptr().cast(), size);
    // Every field of the structs read here is a plain number.
    (filled == size).then(|| unsafe { value.assume_init() })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn folder(name: &str) -> PathBuf {
        let folder = std::env::temp_dir().join(format!("argus-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        folder
    }

    fn ours(report: &LockReport) -> Option<&Locker> {
        report.lockers.iter().find(|l| l.pid == std::process::id())
    }

    fn find(path: &Path) -> LockReport {
        find_lockers(&[path.display().to_string()]).unwrap()
    }

    #[test]
    fn the_structs_match_the_sdk_layouts() {
        assert_eq!(size_of::<VnodePath>(), 1176);
        assert_eq!(size_of::<OpenFile>(), 1200);
        assert_eq!(size_of::<Folders>(), 2352);
        assert_eq!(size_of::<MappedRegion>(), 1272);
        assert_eq!(std::mem::offset_of!(MappedRegion, address), 80);
        assert_eq!(std::mem::offset_of!(MappedRegion, vnode), 96);
    }

    #[test]
    fn an_open_file_is_found_by_its_name_its_folder_and_another_name() {
        let folder = folder("open-files");
        let (name, other) = (folder.join("held.txt"), folder.join("other.txt"));
        let mut file = std::fs::File::create(&name).unwrap();
        file.write_all(b"held").unwrap();
        let _ = std::fs::remove_file(&other);
        std::fs::hard_link(&name, &other).unwrap();
        for asked in [&name, &other, &folder] {
            let report = find(asked);
            let locker = ours(&report).expect("this process holds it");
            assert_eq!(locker.handle_count, 1);
            assert!(locker.create_time.raw() > 0);
        }
        drop(file);
        assert!(ours(&find(&folder)).is_none());
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn a_folder_does_not_stand_for_one_whose_name_begins_the_same() {
        let short = folder("prefix");
        let long = short.with_file_name(format!("{}-longer", short.file_name().unwrap().display()));
        std::fs::create_dir_all(&long).unwrap();
        let file = std::fs::File::create(long.join("held.txt")).unwrap();
        assert!(ours(&find(&short)).is_none());
        assert!(ours(&find(&long)).is_some());
        drop(file);
        std::fs::remove_dir_all(short).unwrap();
        std::fs::remove_dir_all(long).unwrap();
    }

    #[test]
    fn the_running_program_counts_as_in_use() {
        let report = find(&std::env::current_exe().unwrap());
        assert!(ours(&report).is_some());
        let summary = report.handles.unwrap();
        assert!(summary.available && summary.checked > 0 && report.files_checked > 0);
    }

    #[test]
    fn a_missing_path_is_told_apart_from_an_unused_one() {
        assert_eq!(
            find_lockers(&["/nowhere/at/all".into()]).unwrap_err(),
            ActionError::NotFound
        );
        assert!(find_lockers(&[]).is_err());
    }
}
