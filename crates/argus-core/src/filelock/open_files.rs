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
    collections::HashSet,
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
    mac_files::{Vnode, descriptors, folders, mapped_files, open_vnode},
    mac_proc::{ProcessInfo, process_identity, process_lineage, process_path},
};

const DEADLINE: Duration = Duration::from_secs(12);
/// Paths asked about at once, as on Windows.
const MAX_PATHS: usize = 32;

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

    /// Where `vnode` is, if that is the file itself, under whichever of its
    /// names it was opened, or anything in the folder. The name it was opened
    /// by may be gone while the file has another.
    fn holds(&self, vnode: &Vnode, path: Option<&Path>) -> Option<PathBuf> {
        if vnode.device == self.device && vnode.inode == self.inode {
            return Some(path.unwrap_or(&self.path).to_owned());
        }
        let path = path.filter(|path| self.folder && path.starts_with(&self.path))?;
        Some(path.to_owned())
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
    /// It ended before it was asked, and holds nothing.
    Ended,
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
            Ok(Answer::Ended) => {}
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
    let pid = process.pid;
    let Some(descriptors) = descriptors(pid) else {
        let still = process_identity(pid).is_some_and(|now| now.birth_ms == process.birth_ms);
        return if still {
            Answer::Refused
        } else {
            Answer::Ended
        };
    };
    let mut held = HashSet::new();
    let mut asked = 0;
    let mut check = |vnode: &Vnode| {
        asked += 1;
        let path = vnode.path();
        held.extend(
            targets
                .iter()
                .find_map(|target| target.holds(vnode, path.as_deref())),
        );
    };
    for descriptor in descriptors {
        if let Some(open) = open_vnode(pid, descriptor) {
            check(&open.vnode);
        }
    }
    folders(pid).iter().for_each(&mut check);
    for file in mapped_files(pid) {
        check(&file.vnode);
    }
    Answer::Files {
        process,
        held,
        asked,
    }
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
    fn a_file_is_found_after_the_name_it_was_opened_by_is_gone() {
        let folder = folder("renamed");
        let (name, other) = (folder.join("held.txt"), folder.join("other.txt"));
        let file = std::fs::File::create(&name).unwrap();
        std::fs::hard_link(&name, &other).unwrap();
        std::fs::remove_file(&name).unwrap();
        assert!(ours(&find(&other)).is_some());
        drop(file);
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn a_process_that_ended_is_not_counted_as_refusing() {
        let mut child = std::process::Command::new("/usr/bin/true").spawn().unwrap();
        let process = process_identity(child.id());
        child.wait().unwrap();
        if let Some(process) = process {
            assert!(matches!(ask(process, &[]), Answer::Ended));
        }
        // launchd is root's, and refuses.
        let launchd = process_identity(1).unwrap();
        assert!(matches!(ask(launchd, &[]), Answer::Refused));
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
