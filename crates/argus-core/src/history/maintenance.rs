use super::*;

#[derive(Clone, Copy)]
pub(super) enum RenameMode {
    Exclusive,
    Replace,
}

/// Serializes publication/removal with queries that open a primary and its
/// sidecars separately. The recording thread never takes this lock.
pub(super) static PUBLICATION: std::sync::RwLock<()> = std::sync::RwLock::new(());

// DELETE_ON_CLOSE releases the cross-instance lease on normal exit or a killed
// worker. Exclusive sharing prevents another build from removing its scratch
// primary between flush and publication.
pub(super) fn directory_lease(dir: &Path) -> io::Result<(Locked, Locked)> {
    Ok((owned_directory(dir)?, lock_directory(dir)?))
}
#[cfg(windows)]
fn lock_directory(dir: &Path) -> io::Result<Locked> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows::Win32::Storage::FileSystem::FILE_FLAG_DELETE_ON_CLOSE;
    let path = dir.join(".argus-history-maintenance.lock");
    if let Ok(existing) = fs::symlink_metadata(&path)
        && (!existing.file_type().is_file() || existing.len() != 0)
    {
        return Err(invalid());
    }
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .share_mode(0)
        .custom_flags(FILE_FLAG_DELETE_ON_CLOSE.0)
        .open(path)
}
/// An open file nobody else may write to: the sharing mode it is opened with
/// on Windows, an advisory lock elsewhere. The kernel releases the lock when
/// the handle closes, including on abnormal exit.
#[cfg(not(unix))]
pub(crate) type Locked = fs::File;
#[cfg(unix)]
pub(crate) struct Locked(fs::File);

/// Locks the file without waiting.
#[cfg(not(unix))]
pub(super) fn lock(file: fs::File) -> io::Result<Locked> {
    Ok(file)
}
#[cfg(unix)]
pub(super) fn lock(file: fs::File) -> io::Result<Locked> {
    lock_as(file, true)
}
/// The same, or along with others that only keep it from being locked whole.
#[cfg(unix)]
pub(super) fn lock_as(file: fs::File, exclusive: bool) -> io::Result<Locked> {
    const LOCK_SH: std::os::raw::c_int = 1;
    const LOCK_EX: std::os::raw::c_int = 2;
    const LOCK_NB: std::os::raw::c_int = 4;
    flock(&file, if exclusive { LOCK_EX } else { LOCK_SH } | LOCK_NB)?;
    Ok(Locked(file))
}
#[cfg(unix)]
fn flock(file: &fs::File, operation: std::os::raw::c_int) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    unsafe extern "C" {
        fn flock(fd: std::os::raw::c_int, operation: std::os::raw::c_int) -> std::os::raw::c_int;
    }
    // SAFETY: `file` owns a valid descriptor for the duration of the call.
    if unsafe { flock(file.as_raw_fd(), operation) } == 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    // Some network volumes have no locks, and so none to wait for either.
    if error.kind() == io::ErrorKind::Unsupported {
        Ok(())
    } else {
        Err(error)
    }
}
/// The primary file of a day, locked for as long as it is written. Windows
/// denies the deletion of an open file; here only whoever asks for the lock
/// learns of the writer (`unwritten`).
#[cfg(unix)]
pub(super) struct Written(#[expect(dead_code, reason = "held, not used")] Option<Locked>);
#[cfg(not(unix))]
pub(super) struct Written;

#[cfg(unix)]
pub(super) fn written(path: &Path) -> io::Result<Written> {
    // Not the writer's own handle: it is dropped without a word to the lock.
    match fs::File::open(path) {
        Ok(file) => Ok(Written(Some(lock(file)?))),
        // Kept in memory, as some tests do.
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Written(None)),
        Err(e) => Err(e),
    }
}
#[cfg(not(unix))]
pub(super) fn written(_path: &Path) -> io::Result<Written> {
    Ok(Written)
}

/// Deletes a file of a day, unless the day is being written.
fn remove_unwritten(path: &Path) -> io::Result<()> {
    let _unwritten = written(path)?;
    fs::remove_file(path)
}
#[cfg(unix)]
impl std::ops::Deref for Locked {
    type Target = fs::File;
    fn deref(&self) -> &fs::File {
        &self.0
    }
}
#[cfg(unix)]
impl std::ops::DerefMut for Locked {
    fn deref_mut(&mut self) -> &mut fs::File {
        &mut self.0
    }
}
/// A process being started has this one's handles too until it runs its own
/// program, and the lock lasts as long as any of them: closing this one alone
/// would leave the file locked for that long.
#[cfg(unix)]
impl Drop for Locked {
    fn drop(&mut self) {
        const LOCK_UN: std::os::raw::c_int = 8;
        let _ = flock(&self.0, LOCK_UN);
    }
}
#[cfg(not(windows))]
fn lock_directory(dir: &Path) -> io::Result<Locked> {
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join(".argus-history-maintenance.lock"))?;
    lock(file)
}
pub(super) fn today() -> i64 {
    unix_ms().div_euclid(DAY_MS)
}

/// Retention includes observation storage in the byte budget. Only complete
/// day groups are eviction candidates. Temporary merge outputs are recoverable.
pub fn maintain(dir: &Path, options: HistoryOptions, active_day: i64) -> io::Result<()> {
    maintain_until(dir, options, active_day, || false)
}

pub fn maintain_until(
    dir: &Path,
    options: HistoryOptions,
    active: i64,
    cancelled: impl Fn() -> bool,
) -> io::Result<()> {
    maintain_at(dir, options, today(), active, cancelled)
}
pub fn maintain_at(
    dir: &Path,
    options: HistoryOptions,
    today: i64,
    active: i64,
    cancelled: impl Fn() -> bool,
) -> io::Result<()> {
    sweep_index_cache();
    let mut groups = BTreeMap::<i64, Vec<(PathBuf, u64)>>::new();
    let _lease = match directory_lease(dir) {
        Ok(lease) => lease,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if let Err(e) = super::watch::WatchRecorder::prune_saved(dir) {
        crate::diagnostics::file_failure(
            "observation retention",
            &dir.join(super::watch::FILE_NAME),
            &e,
        );
    }
    let age = match options.detail {
        HistoryDetail::Full => None,
        HistoryDetail::Minute7 => Some(7),
        HistoryDetail::Minute30 => Some(30),
    };
    let mut candidates = Vec::new();
    // Reclaim unpublished output and superseded sidecars before accounting.
    // A crash must not make an otherwise in-budget day an eviction candidate.
    for day in days(dir) {
        if cancelled() {
            return Ok(());
        }
        if day == active || day >= today.saturating_sub(1) {
            continue;
        }
        let path = day_path(dir, day);
        remove_if_exists(&path.with_extension("merge-tmp"))?;
        match minute::is_merged(&path) {
            Ok(true) => remove_sidecars(&path)?,
            Ok(false)
                if age.is_some_and(|n| day < today.saturating_sub(n))
                    && minute::is_current(&path) =>
            {
                candidates.push(day)
            }
            Ok(false) => (),
            Err(e) => crate::diagnostics::file_failure("history minute recovery", &path, &e),
        }
    }
    let entries = fs::read_dir(dir)?;
    let mut size = super::watch::WatchRecorder::storage_bytes(dir);
    for entry in entries {
        let entry = entry?;
        if let Some(day) = owned_day(&entry.file_name())
            && entry.file_type()?.is_file()
        {
            let len = entry.metadata()?.len();
            size = size.saturating_add(len);
            groups.entry(day).or_default().push((entry.path(), len));
        }
    }
    for (&day, files) in &groups {
        if cancelled() {
            return Ok(());
        }
        if day == active || day == today {
            continue;
        }
        let expired = options
            .limit
            .days
            .is_some_and(|n| day <= today.saturating_sub(i64::from(n)));
        if expired || options.limit.bytes.is_some_and(|limit| size > limit) {
            let _publish = PUBLICATION.write().unwrap_or_else(|e| e.into_inner());
            // Remove the primary first. A live writer denies deletion of its primary.
            let primary = day_path(dir, day);
            let ordered = files
                .iter()
                .filter(|f| f.0 == primary)
                .chain(files.iter().filter(|f| f.0 != primary));
            for (file, len) in ordered {
                if *file == primary {
                    remove_unwritten(file)?;
                } else {
                    fs::remove_file(file)?;
                }
                size = size.saturating_sub(*len);
            }
            forget(dir);
        }
    }
    let candidates: Vec<_> = candidates
        .into_iter()
        .map(|d| (d, day_path(dir, d)))
        .collect();
    Unmergeable::keep_only(dir, candidates.iter().map(|(_, path)| path));
    for (day, path) in candidates {
        if cancelled() {
            return Ok(());
        }
        let source = match fs::metadata(&path) {
            Ok(meta) => Unmergeable::new(path, &meta),
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        if source.known() {
            continue;
        }
        #[cfg(test)]
        MERGE_ATTEMPTS.with(|n| n.set(n.get() + 1));
        if let Err(e) = minute::merge(dir, day, options.recording.processes) {
            crate::diagnostics::file_failure("history minute merge", &source.path, &e);
            if e.kind() == io::ErrorKind::InvalidData {
                source.remember();
            }
        }
    }
    Ok(())
}

/// A raw day whose merge found its records invalid, with the primary's length
/// and modification time then. Unchanged, it fails the same way again, so later
/// runs in this process skip it rather than read it in full each time; it stays
/// readable and retention removes it in time. Failures of another kind, such as
/// a sharing violation, are tried again.
#[derive(PartialEq)]
struct Unmergeable {
    path: PathBuf,
    len: u64,
    modified: Option<SystemTime>,
}

static UNMERGEABLE: Mutex<Vec<Unmergeable>> = Mutex::new(Vec::new());

impl Unmergeable {
    fn new(path: PathBuf, meta: &fs::Metadata) -> Self {
        Self {
            path,
            len: meta.len(),
            modified: meta.modified().ok(),
        }
    }
    fn known(&self) -> bool {
        UNMERGEABLE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(self)
    }
    fn remember(self) {
        let mut days = UNMERGEABLE.lock().unwrap_or_else(|e| e.into_inner());
        days.retain(|day| day.path != self.path);
        days.push(self);
    }
    /// Forgets the days of `dir` that are no longer merge candidates.
    fn keep_only<'a>(dir: &Path, candidates: impl Iterator<Item = &'a PathBuf> + Clone) {
        UNMERGEABLE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|day| {
                day.path.parent() != Some(dir) || candidates.clone().any(|p| *p == day.path)
            });
    }
}

#[cfg(test)]
thread_local! {
    /// Merges `maintain_at` started on this thread.
    pub(super) static MERGE_ATTEMPTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(super) fn remove_if_exists(path: &Path) -> io::Result<()> {
    #[cfg(test)]
    if let Some(res) = test_files::remove(path) {
        return res;
    }
    #[cfg(all(test, windows))]
    if take_test_delete_without_posix_semantics(path) {
        return delete_without_posix_semantics(path);
    }
    match fs::remove_file(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

#[cfg(all(test, windows))]
static TEST_LEGACY_DELETES: LazyLock<Mutex<Vec<PathBuf>>> = LazyLock::new(Default::default);

/// Makes the next `remove_if_exists(path)` delete without POSIX semantics, as on FAT, exFAT
/// or SMB: while another handle to the file is open, its name stays taken (and cannot be
/// opened) until that handle closes.
#[cfg(all(test, windows))]
pub(super) fn delete_without_posix_semantics_for_test(path: PathBuf) {
    TEST_LEGACY_DELETES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(path);
}

#[cfg(all(test, windows))]
fn take_test_delete_without_posix_semantics(path: &Path) -> bool {
    let mut paths = TEST_LEGACY_DELETES
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let found = paths.iter().position(|p| p == path);
    found.map(|i| paths.swap_remove(i)).is_some()
}

#[cfg(all(test, windows))]
fn delete_without_posix_semantics(path: &Path) -> io::Result<()> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{
        DELETE, FILE_DISPOSITION_INFO, FILE_READ_ATTRIBUTES, FileDispositionInfo,
        SetFileInformationByHandle,
    };
    let file = fs::OpenOptions::new()
        .access_mode(DELETE.0 | FILE_READ_ATTRIBUTES.0)
        .share_mode(7)
        .open(path)?;
    let disposition = FILE_DISPOSITION_INFO { DeleteFile: 1 };
    unsafe {
        SetFileInformationByHandle(
            HANDLE(file.as_raw_handle()),
            FileDispositionInfo,
            (&raw const disposition).cast(),
            size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    }
    .map_err(|e| io::Error::from_raw_os_error(e.code().0 & 0xffff))
}
/// Removes the sidecars a merged or restarted day no longer needs. Quarantined tails
/// (`.tail.bad`) stay until retention removes the day: they are kept for inspection.
pub(super) fn remove_sidecars(path: &Path) -> io::Result<()> {
    for ext in ["proc", "idx", "roll", "tail", "tail1"] {
        remove_if_exists(&path.with_extension(ext))?;
    }
    Ok(())
}

/// Moves `source` aside to `bad` without losing what an earlier quarantine put there: the
/// first file is renamed, later ones are appended to it (each starts with its own header).
/// Past `MAX_FILE_BYTES` the newest replaces the rest.
pub(super) fn quarantine_file(source: &Path, bad: &Path) -> io::Result<()> {
    let existing = match metadata(bad) {
        Ok(m) => m.len(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return rename_file(source, bad, RenameMode::Exclusive);
        }
        Err(e) => return Err(e),
    };
    if existing.saturating_add(metadata(source)?.len()) > MAX_FILE_BYTES as u64 {
        return rename_file(source, bad, RenameMode::Replace);
    }
    {
        let mut src = File::open(source)?;
        let mut dst = open_writable(bad)?;
        dst.seek(SeekFrom::End(0))?;
        io::copy(&mut src, &mut dst)?;
        dst.flush()?;
        dst.sync_data()?;
    }
    remove_if_exists(source)
}

pub(super) fn rename_file(source: &Path, destination: &Path, mode: RenameMode) -> io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows::Win32::Storage::FileSystem::{
            MOVE_FILE_FLAGS, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
        };
        use windows::core::PCWSTR;
        let flags = match mode {
            RenameMode::Exclusive => MOVE_FILE_FLAGS(0),
            RenameMode::Replace => MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        };
        let wide = |p: &Path| {
            p.as_os_str()
                .encode_wide()
                .chain(Some(0))
                .collect::<Vec<_>>()
        };
        let a = wide(source);
        let b = wide(destination);
        unsafe { MoveFileExW(PCWSTR(a.as_ptr()), PCWSTR(b.as_ptr()), flags) }
            .map_err(io::Error::other)
    }
    #[cfg(not(windows))]
    {
        match mode {
            RenameMode::Exclusive => rename_new(source, destination),
            RenameMode::Replace => fs::rename(source, destination),
        }
    }
}

/// Renames a file or a folder to a name that is not taken.
#[cfg(target_os = "macos")]
fn rename_new(source: &Path, destination: &Path) -> io::Result<()> {
    use std::ffi::{CString, c_char, c_int, c_uint};
    use std::os::unix::ffi::OsStrExt;
    const RENAME_EXCL: c_uint = 0x4;
    unsafe extern "C" {
        fn renamex_np(from: *const c_char, to: *const c_char, flags: c_uint) -> c_int;
    }
    let text = |path: &Path| CString::new(path.as_os_str().as_bytes()).map_err(|_| invalid());
    let (from, to) = (text(source)?, text(destination)?);
    if unsafe { renamex_np(from.as_ptr(), to.as_ptr(), RENAME_EXCL) } == 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    if error.kind() != io::ErrorKind::Unsupported {
        return Err(error);
    }
    // Volumes of other systems, such as exFAT, cannot do both at once. The
    // folder is locked whole meanwhile, so no other Argus takes the name.
    rename_if_free(source, destination)
}
#[cfg(not(any(windows, target_os = "macos")))]
fn rename_new(source: &Path, destination: &Path) -> io::Result<()> {
    rename_if_free(source, destination)
}
#[cfg(not(windows))]
fn rename_if_free(source: &Path, destination: &Path) -> io::Result<()> {
    match fs::symlink_metadata(destination) {
        Ok(_) => Err(io::ErrorKind::AlreadyExists.into()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => fs::rename(source, destination),
        Err(e) => Err(e),
    }
}

#[cfg(all(test, not(windows)))]
mod tests {
    use super::*;
    use crate::history::tests::temp_dir;

    #[test]
    fn a_taken_name_is_not_replaced_by_a_file_or_a_folder() {
        let dir = temp_dir("rename-new");
        for rename in [rename_new, rename_if_free] {
            let (folder, file) = (dir.join("folder"), dir.join("file"));
            fs::create_dir(&folder).unwrap();
            fs::write(folder.join("in it"), b"x").unwrap();
            fs::write(&file, b"y").unwrap();
            for (from, to) in [(&folder, &file), (&file, &folder)] {
                let error = rename(from, to).unwrap_err();
                assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
            }
            rename(&folder, &dir.join("moved")).unwrap();
            assert_eq!(fs::read(dir.join("moved/in it")).unwrap(), b"x");
            fs::remove_dir_all(dir.join("moved")).unwrap();
            fs::remove_file(file).unwrap();
        }
        fs::remove_dir_all(dir).unwrap();
    }
}
