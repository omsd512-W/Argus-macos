//! Whether the program files that processes run are digitally signed.
//!
//! Checked offline on a worker thread by path. A cache hit costs a metadata
//! lookup; validation may read the entire file. No network revocation checks.
//! The result is for display and does not authorize any operation.
//!
//! A result belongs to a file as it was (`Stamp`). It is kept in memory and
//! in a file between runs (`saved`), so only programs that are new or have
//! changed are read through.

#[cfg(target_os = "macos")]
mod macos;
mod saved;

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Once};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::identity::path_key;
use serde::{Deserialize, Serialize};

/// What checking a program file told.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum State {
    /// Verified by the signature in the file.
    Embedded,
    /// The executable is intact but its ad hoc signature has no certificate.
    AdHoc,
    /// Verified by a catalog installed in Windows, as Windows' own files are.
    Catalog,
    /// Installed with a signed app package. Windows verified the package;
    /// its files carry no signatures of their own.
    Package,
    /// Neither the file nor a catalog has a signature for it.
    Unsigned,
    /// The file is not what was signed.
    Modified,
    /// Signed with a certificate this computer does not trust.
    Untrusted,
    /// Signed with a certificate that has expired, without a time stamp from
    /// before.
    Expired,
    /// The signature does not verify for another reason.
    Invalid,
    /// A signature is present but the required chain could not be confirmed.
    Unconfirmed,
    /// Not a file that can be told about: it could not be read, it is on
    /// another computer, or it is not a program.
    Unknown,
}

impl State {
    pub fn verified(self) -> bool {
        matches!(self, Self::Embedded | Self::Catalog | Self::Package)
    }

    /// There is a signature, and it does not hold.
    pub fn invalid(self) -> bool {
        matches!(
            self,
            Self::Modified | Self::Untrusted | Self::Expired | Self::Invalid
        )
    }

    /// Holds for the file as it is, so that it can stand for days. The others
    /// change with what the computer trusts, can read or has installed, and
    /// are checked again in the next run.
    fn lasting(self) -> bool {
        matches!(
            self,
            Self::Embedded | Self::AdHoc | Self::Catalog | Self::Unsigned | Self::Modified
        )
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Embedded => "embedded",
            Self::AdHoc => "adHoc",
            Self::Catalog => "catalog",
            Self::Package => "package",
            Self::Unsigned => "unsigned",
            Self::Modified => "modified",
            Self::Untrusted => "untrusted",
            Self::Expired => "expired",
            Self::Invalid => "invalid",
            Self::Unconfirmed => "unconfirmed",
            Self::Unknown => "unknown",
        }
    }
}

/// A program file's signature.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Signature {
    pub state: State,
    /// Whom the certificate names, or the package's publisher. For a
    /// signature that does not verify this is only what it claims.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signer: Option<Arc<str>>,
}

impl Signature {
    pub const fn unnamed(state: State) -> Self {
        Self {
            state,
            signer: None,
        }
    }
}

/// What tells a file from its later self without reading it: writing to it
/// or putting another in its place changes one of these.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct Stamp {
    device: u64,
    inode: u64,
    size: u64,
    /// The last write and the last metadata change, in Unix nanoseconds.
    written: i64,
    changed: i64,
}

/// What a look at a file came to.
#[derive(Debug)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
enum Look {
    /// The file is still the one of the stamp given.
    Unchanged,
    Checked(Stamp, Signature),
    /// It carries a signature, and verifying that reads all its bytes.
    Whole(u64),
    /// Nothing can be told: `State::Unknown`.
    Unreadable,
}

/// Looks at the file at a path, which may have been checked with a stamp;
/// reads it through only when told to.
type Looks = dyn Fn(&str, Option<Stamp>, bool) -> Look + Send + Sync;

/// Files waiting to be looked at. More are asked for again with a later
/// sample.
const MOST_WAITING: usize = 1024;

/// Reading files through waits until Argus and what starts beside it are up.
const WHOLE_AFTER: Duration = Duration::from_secs(15);

/// How long a whole read is put off while the processors are busy.
const PATIENCE: Duration = Duration::from_secs(30);
const RECHECK_LOAD: Duration = Duration::from_secs(2);

/// The least time between two writes of the cache file.
const SAVE_EVERY: Duration = Duration::from_secs(60);

struct Known {
    stamp: Option<Stamp>,
    /// When the file was checked, in Unix ms.
    checked: i64,
    /// Since when the file is known to be the one checked, in this run. A
    /// process that started later may run another file under the same path.
    confirmed: Option<Instant>,
    signature: Arc<Signature>,
}

#[derive(Default)]
struct Files {
    /// By path, preserving case on macOS.
    known: HashMap<Box<str>, Known>,
    /// The keys of the files queued or being looked at.
    waiting: HashSet<Box<str>>,
    /// Paths to look at, then those to read through, the smallest first.
    quick: VecDeque<Box<str>>,
    whole: BTreeSet<(u64, Box<str>)>,
    /// The background thread checks what processes run.
    enabled: bool,
    running: bool,
    closed: bool,
    /// Checks already reading a file, including requests from the details pane.
    in_flight: usize,
    /// `known` has results the cache file does not.
    unsaved: bool,
    /// Invalidates outstanding checks on history deletion or shutdown timeout.
    era: u64,
}

struct Shared {
    files: Mutex<Files>,
    wake: Condvar,
    /// Counts the files told about, so that a sample asks again for those it
    /// waits for only when there may be an answer.
    told: AtomicU64,
    busy: AtomicBool,
    looks: Box<Looks>,
    /// Whether the thread gives way to everything else. With made-up files
    /// it need not, and on a saturated machine it would not get to run.
    aside: bool,
    /// Where results are kept between runs, and the lock around its writes.
    cache: Option<PathBuf>,
    disk: Mutex<()>,
    loaded: Once,
}

/// The signatures of the program files seen, and the thread that checks them.
pub struct SignatureStore {
    shared: Arc<Shared>,
}

fn unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |now| now.as_millis() as i64)
}

impl SignatureStore {
    /// A store that keeps its results in `cache` between runs. Nothing is
    /// read until something is checked.
    pub fn new(cache: Option<PathBuf>) -> Arc<Self> {
        #[cfg(target_os = "macos")]
        return Self::with(Box::new(macos::look), true, cache);
        #[cfg(not(target_os = "macos"))]
        {
            let _ = cache;
            Self::inactive()
        }
    }

    /// A store that checks nothing, for fixtures and tests.
    pub fn inactive() -> Arc<Self> {
        Self::with(Box::new(|_, _, _| Look::Unreadable), false, None)
    }

    fn with(looks: Box<Looks>, aside: bool, cache: Option<PathBuf>) -> Arc<Self> {
        Arc::new(Self {
            shared: Arc::new(Shared {
                files: Mutex::default(),
                wake: Condvar::new(),
                told: AtomicU64::new(0),
                busy: AtomicBool::new(false),
                looks,
                aside,
                cache,
                disk: Mutex::new(()),
                loaded: Once::new(),
            }),
        })
    }

    /// Has the programs processes run checked in the background, or no
    /// longer: what is known stays, and `check` still answers.
    pub fn set_enabled(&self, enabled: bool) {
        let mut files = self.shared.lock();
        if files.closed || files.enabled == enabled {
            return;
        }
        files.enabled = enabled;
        if enabled {
            self.start_worker(&mut files);
        } else {
            files.waiting.clear();
            files.quick.clear();
            files.whole.clear();
        }
        // Those waiting for an answer ask again.
        self.shared.told.fetch_add(1, Ordering::Release);
    }

    /// The worker also saves on-demand results when background checks are off.
    fn start_worker(&self, files: &mut Files) {
        if files.running || files.closed {
            return;
        }
        let shared = self.shared.clone();
        match std::thread::Builder::new()
            .name("argus-signatures".into())
            .spawn(move || shared.work())
        {
            Ok(_) => files.running = true,
            Err(error) => crate::diagnostics::warn(
                "signature worker creation",
                crate::diagnostics::io(&error),
            ),
        }
    }

    /// Reuse the sampler's readings, including when the UI is hidden.
    pub fn set_cpu_load(&self, percent: f32) {
        self.shared.busy.store(percent > 75., Ordering::Relaxed);
    }

    /// Changes whenever `get_or_request` may answer more than before.
    pub fn told(&self) -> u64 {
        self.shared.told.load(Ordering::Acquire)
    }

    /// The signature of the file at `path` as a process first seen at
    /// `since` runs it; has the file looked at when that is not known.
    pub fn get_or_request(&self, path: &str, since: Instant) -> Option<Arc<Signature>> {
        let key = path_key(path);
        let mut files = self.shared.lock();
        if let Some(known) = files.known.get(key.as_ref())
            && known.confirmed.is_some_and(|at| at >= since)
        {
            return Some(known.signature.clone());
        }
        if files.enabled && files.waiting.len() < MOST_WAITING && files.waiting.insert(key.into()) {
            files.quick.push_back(path.into());
            self.shared.wake.notify_one();
        }
        None
    }

    /// Checks the file at `path` now, on this thread: up to seconds for a
    /// large one that is not known.
    pub fn check(&self, path: &str) -> Arc<Signature> {
        self.shared.load();
        let Some(signature) = self.shared.look(path, true, false) else {
            return Arc::new(Signature::unnamed(State::Unknown));
        };
        if self.shared.cache.is_some() {
            let mut files = self.shared.lock();
            if files.unsaved {
                self.start_worker(&mut files);
                self.shared.wake.notify_one();
            }
        }
        signature
    }

    /// Stop accepting work and publish the last results before the host releases
    /// its instance lock. A slow system signature check must not hold up quit
    /// indefinitely. The disk lock in `save` serializes the final write with
    /// a periodic save or a request to clear history.
    pub fn shutdown(&self) {
        let mut files = self.shared.lock();
        files.closed = true;
        files.enabled = false;
        self.shared.wake.notify_all();
        let (mut files, _) = self
            .shared
            .wake
            .wait_timeout_while(files, Duration::from_secs(2), |files| {
                files.running || files.in_flight != 0
            })
            .unwrap_or_else(|e| e.into_inner());
        // Results that arrive after the final snapshot must not repopulate it.
        if files.in_flight != 0 {
            files.era = files.era.wrapping_add(1);
        }
        drop(files);
        self.shared.save();
    }

    /// Forgets the programs seen, in the cache file as well: what is being
    /// looked at or waits for it is dropped, and the processes that wait for
    /// an answer ask again. An error when the file, or a copy of it being
    /// written, could not be deleted.
    pub fn forget(&self) -> std::io::Result<()> {
        let _disk = self.shared.disk.lock().unwrap_or_else(|e| e.into_inner());
        // The file is not read after this: one being read is taken first.
        self.shared.loaded.call_once(|| {});
        {
            let mut files = self.shared.lock();
            files.known.clear();
            files.waiting.clear();
            files.quick.clear();
            files.whole.clear();
            files.unsaved = false;
            files.era = files.era.wrapping_add(1);
        }
        self.shared.told.fetch_add(1, Ordering::Release);
        let Some(path) = &self.shared.cache else {
            return Ok(());
        };
        let mut result = Ok(());
        for path in [saved::staged(path), path.clone()] {
            if let Err(error) = std::fs::remove_file(&path)
                && error.kind() != std::io::ErrorKind::NotFound
            {
                crate::diagnostics::file_failure("delete signature cache", &path, &error);
                result = result.and(Err(error));
            }
        }
        if result.is_err() {
            // Written over with what is checked from now on, if it can be.
            self.shared.lock().unsaved = true;
        }
        result
    }
}

impl Drop for SignatureStore {
    fn drop(&mut self) {
        if !self.shared.lock().closed {
            self.shutdown();
        }
    }
}

/// What the thread does next.
enum Job {
    Quick(Box<str>),
    Whole(Box<str>),
    Save,
    Close,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Files> {
        self.files.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Takes the results of earlier runs, once.
    fn load(&self) {
        self.loaded.call_once(|| {
            let Some(path) = &self.cache else { return };
            let entries = saved::read(path, unix_ms());
            let mut files = self.lock();
            for entry in entries {
                let known = Known {
                    stamp: Some(entry.stamp),
                    checked: entry.checked,
                    confirmed: None,
                    signature: Arc::new(entry.signature()),
                };
                files.known.entry(entry.path).or_insert(known);
            }
        });
    }

    /// Looks at a file and keeps what that told; None when it has to be read
    /// through, which it is only if `whole`.
    fn look(&self, path: &str, whole: bool, queued: bool) -> Option<Arc<Signature>> {
        let key: Box<str> = path_key(path).into();
        let now = unix_ms();
        let (held, era) = {
            let mut files = self.lock();
            // A job can leave the queue just as history is cleared or a
            // details request finishes verifying the same file.
            if files.closed || (queued && !files.waiting.contains(&key)) {
                return None;
            }
            files.in_flight += 1;
            let held = files
                .known
                .get(&key)
                .filter(|known| saved::stands(known.checked, now))
                .and_then(|known| Some((known.stamp?, known.signature.clone())));
            (held, files.era)
        };
        let started = Instant::now();
        let told = (self.looks)(path, held.as_ref().map(|(stamp, _)| *stamp), whole);
        let mut files = self.lock();
        files.in_flight -= 1;
        if files.closed {
            self.wake.notify_all();
        }
        // Forgotten meanwhile (`forget`): what was asked for then is not kept.
        let forgotten = files.era != era;
        let (stamp, signature) = match told {
            Look::Unchanged => {
                let (_, signature) = held.expect("only an existing stamp can match");
                if !forgotten {
                    if let Some(known) = files.known.get_mut(&key)
                        && Arc::ptr_eq(&known.signature, &signature)
                    {
                        known.confirmed = Some(started);
                    }
                    self.answered(&mut files, &key);
                }
                return Some(signature);
            }
            Look::Whole(size) => {
                if !forgotten && files.enabled && files.waiting.contains(&key) {
                    files.whole.insert((size, path.into()));
                }
                return None;
            }
            Look::Checked(stamp, signature) => (Some(stamp), signature),
            Look::Unreadable => (None, Signature::unnamed(State::Unknown)),
        };
        let signature = Arc::new(signature);
        if forgotten {
            // Told to whoever checks it now; a process that waits for it
            // asks again (`forget`).
            return Some(signature);
        }
        files.unsaved |= signature.state.lasting();
        files.known.insert(
            key.clone(),
            Known {
                stamp,
                checked: now,
                confirmed: Some(started),
                signature: signature.clone(),
            },
        );
        files.trim();
        self.answered(&mut files, &key);
        Some(signature)
    }

    fn answered(&self, files: &mut Files, key: &str) {
        files.waiting.remove(key);
        self.told.fetch_add(1, Ordering::Release);
    }

    fn save(&self) {
        let Some(path) = &self.cache else {
            self.lock().unsaved = false;
            return;
        };
        let _disk = self.disk.lock().unwrap_or_else(|e| e.into_inner());
        let entries = {
            let mut files = self.lock();
            if !std::mem::take(&mut files.unsaved) {
                return;
            }
            files.entries()
        };
        if let Err(error) = saved::write(path, entries) {
            self.lock().unsaved = true;
            crate::diagnostics::file_failure("write signature cache", path, &error);
        }
    }

    /// The next thing to do, waiting for it. Whole reads are due from
    /// `rested` on, the cache file from `save_from` on.
    fn next(&self, rested: Instant, save_from: Instant) -> Job {
        let mut files = self.lock();
        loop {
            if files.closed {
                files.running = false;
                self.wake.notify_all();
                return Job::Close;
            }
            if let Some(path) = files.quick.pop_front() {
                return Job::Quick(path);
            }
            let now = Instant::now();
            if files.unsaved && save_from <= now {
                return Job::Save;
            }
            if rested <= now
                && let Some((_, path)) = files.whole.pop_first()
            {
                return Job::Whole(path);
            }
            let due = [
                files.unsaved.then_some(save_from),
                (!files.whole.is_empty()).then_some(rested),
            ];
            files = match due.into_iter().flatten().min() {
                Some(due) => {
                    self.wake
                        .wait_timeout(files, due.saturating_duration_since(now))
                        .unwrap_or_else(|e| e.into_inner())
                        .0
                }
                None => self.wake.wait(files).unwrap_or_else(|e| e.into_inner()),
            };
        }
    }

    /// The thread: every file is looked at as it comes, and those that carry
    /// a signature are read through afterwards, one by one, with a pause as
    /// long as each took.
    fn work(&self) {
        #[cfg(target_os = "macos")]
        if self.aside {
            macos::lower_priority();
        }
        self.load();
        let mut rested = Instant::now() + WHOLE_AFTER;
        let mut save_from = Instant::now();
        let mut waited = None;
        loop {
            match self.next(rested, save_from) {
                Job::Quick(path) => {
                    self.look(&path, false, true);
                }
                Job::Whole(path) => {
                    let since = *waited.get_or_insert_with(Instant::now);
                    if self.busy.load(Ordering::Relaxed) && since.elapsed() < PATIENCE {
                        self.put_back(path);
                        rested = Instant::now() + RECHECK_LOAD;
                        continue;
                    }
                    waited = None;
                    let started = Instant::now();
                    self.look(&path, true, true);
                    rested = Instant::now() + started.elapsed();
                }
                Job::Save => {
                    self.save();
                    save_from = Instant::now() + SAVE_EVERY;
                }
                Job::Close => return,
            }
        }
    }

    /// Puts a file back at the front of those to read through.
    fn put_back(&self, path: Box<str>) {
        let mut files = self.lock();
        if files.enabled && files.waiting.contains(path_key(&path).as_ref()) {
            files.whole.insert((0, path));
        }
    }
}

impl Files {
    /// Drops the results checked longest ago once there are too many,
    /// sparing those a running process shows.
    fn trim(&mut self) {
        if self.known.len() <= saved::MOST {
            return;
        }
        let mut idle: Vec<(i64, Box<str>)> = self
            .known
            .iter()
            .filter(|(_, known)| Arc::strong_count(&known.signature) == 1)
            .map(|(path, known)| (known.checked, path.clone()))
            .collect();
        idle.sort();
        // Some more than are over, so that not every new file sorts them all.
        let over = self.known.len() - saved::MOST + saved::MOST / 16;
        for (_, path) in idle.into_iter().take(over) {
            self.known.remove(&path);
        }
    }

    /// The results worth keeping between runs.
    fn entries(&self) -> Vec<saved::Entry> {
        self.known
            .iter()
            .filter(|(_, known)| known.signature.state.lasting())
            .filter_map(|(path, known)| {
                Some(saved::Entry {
                    path: path.clone(),
                    stamp: known.stamp?,
                    checked: known.checked,
                    state: known.signature.state,
                    signer: known.signature.signer.clone(),
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A disk of made-up files: each path's stamp and state. Counts the
    /// whole reads.
    #[derive(Default)]
    struct Disk {
        files: Mutex<HashMap<String, (Stamp, State)>>,
        reads: AtomicU64,
    }

    impl Disk {
        fn put(&self, path: &str, size: u64, state: State) {
            let stamp = Stamp {
                size,
                written: 1,
                changed: 1,
                ..Stamp::default()
            };
            self.files
                .lock()
                .unwrap()
                .insert(path.into(), (stamp, state));
        }

        fn store(self: &Arc<Self>, cache: Option<PathBuf>) -> Arc<SignatureStore> {
            let disk = self.clone();
            SignatureStore::with(
                Box::new(move |path, held, whole| {
                    let Some(&(stamp, state)) = disk.files.lock().unwrap().get(path) else {
                        return Look::Unreadable;
                    };
                    if held == Some(stamp) {
                        return Look::Unchanged;
                    }
                    if state != State::Unsigned {
                        if !whole {
                            return Look::Whole(stamp.size);
                        }
                        disk.reads.fetch_add(1, Ordering::Relaxed);
                    }
                    Look::Checked(stamp, Signature::unnamed(state))
                }),
                false,
                cache,
            )
        }
    }

    /// How long a test waits for the thread, which a busy machine holds up.
    const PATIENT: Duration = Duration::from_secs(60);

    /// Asks as the samples do until the thread has told.
    fn told(store: &SignatureStore, path: &str, since: Instant) -> State {
        let deadline = Instant::now() + PATIENT;
        loop {
            if let Some(signature) = store.get_or_request(path, since) {
                return signature.state;
            }
            assert!(Instant::now() < deadline, "no answer for {path}");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn the_background_tells_unsigned_files_at_once_and_queues_the_signed() {
        let disk = Arc::new(Disk::default());
        disk.put("Tool.exe", 10, State::Unsigned);
        disk.put("App.exe", 20, State::Embedded);
        let store = disk.store(None);
        let since = Instant::now();
        assert!(store.get_or_request("Tool.exe", since).is_none());
        assert!(store.shared.lock().waiting.is_empty(), "turned off");

        store.set_enabled(true);
        let before = store.told();
        assert_eq!(told(&store, "Tool.exe", since), State::Unsigned);
        assert!(store.told() > before);
        assert_eq!(told(&store, "missing.exe", since), State::Unknown);
        assert!(store.get_or_request("App.exe", since).is_none());
        let deadline = Instant::now() + PATIENT;
        while store.shared.lock().whole.is_empty() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(2));
        }
        // Read through on request, without waiting for the thread's turn.
        assert_eq!(disk.reads.load(Ordering::Relaxed), 0);
        assert_eq!(store.check("App.exe").state, State::Embedded);
        assert_eq!(told(&store, "App.exe", since), State::Embedded);
        if cfg!(target_os = "macos") {
            assert_eq!(told(&store, "APP.EXE", since), State::Unknown);
        }

        store.set_enabled(false);
        let files = store.shared.lock();
        assert!(files.waiting.is_empty() && files.whole.is_empty());
    }

    #[test]
    fn a_process_started_later_waits_until_its_file_is_the_one_checked() {
        let disk = Arc::new(Disk::default());
        disk.put("app.exe", 20, State::Embedded);
        let store = disk.store(None);
        store.check("app.exe");
        let later = Instant::now();
        assert!(store.get_or_request("app.exe", later).is_none());
        store.set_enabled(true);
        assert_eq!(told(&store, "app.exe", later), State::Embedded);
        assert_eq!(disk.reads.load(Ordering::Relaxed), 1, "the same file");

        // Another file in its place.
        disk.put("app.exe", 21, State::Unsigned);
        assert_eq!(told(&store, "app.exe", Instant::now()), State::Unsigned);
    }

    #[test]
    fn results_outlive_the_run_until_they_are_forgotten() {
        let dir =
            std::env::temp_dir().join(format!("argus-signatures-runs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cache = dir.join("signatures.json");
        let disk = Arc::new(Disk::default());
        disk.put("app.exe", 20, State::Embedded);
        disk.put("own.exe", 30, State::Untrusted);
        let store = disk.store(Some(cache.clone()));
        store.check("app.exe");
        store.check("own.exe");
        store.shutdown();

        let next = disk.store(Some(cache.clone()));
        assert_eq!(next.check("app.exe").state, State::Embedded);
        assert_eq!(disk.reads.load(Ordering::Relaxed), 2, "not read again");
        // What rests on the computer's trust is checked anew.
        assert_eq!(next.check("own.exe").state, State::Untrusted);
        assert_eq!(disk.reads.load(Ordering::Relaxed), 3);

        next.forget().unwrap();
        assert!(!cache.exists());
        next.check("app.exe");
        assert_eq!(disk.reads.load(Ordering::Relaxed), 4);
        next.shutdown();
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn scratch(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("argus-signatures-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn details_and_background_results_survive_quit_between_saves() {
        let dir = scratch("quit");
        let cache = dir.join("signatures.json");
        let disk = Arc::new(Disk::default());
        disk.put("details", 20, State::Embedded);
        disk.put("background", 10, State::Unsigned);
        let store = disk.store(Some(cache.clone()));
        // The details pane can be the only caller, with all marks hidden.
        assert_eq!(store.check("details").state, State::Embedded);
        let deadline = Instant::now() + PATIENT;
        while !cache.is_file() {
            assert!(Instant::now() < deadline, "the first check was not saved");
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(!store.shared.lock().enabled);
        store.set_enabled(true);
        assert_eq!(told(&store, "background", Instant::now()), State::Unsigned);
        assert_eq!(saved::read(&cache, unix_ms()).len(), 1);
        store.shutdown();
        store.shutdown();
        assert!(!store.shared.lock().running);
        assert_eq!(saved::read(&cache, unix_ms()).len(), 2);
        assert!(!saved::staged(&cache).exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn quit_waits_for_the_current_check_but_does_not_drain_the_queue() {
        let dir = scratch("quit-race");
        let cache = dir.join("signatures.json");
        let (entered, looking) = std::sync::mpsc::channel();
        let (finish, finishing) = std::sync::mpsc::channel();
        let finishing = Mutex::new(finishing);
        let store = SignatureStore::with(
            Box::new(move |path, _, _| {
                assert_eq!(path, "current");
                entered.send(()).unwrap();
                finishing.lock().unwrap().recv_timeout(PATIENT).unwrap();
                Look::Checked(Stamp::default(), Signature::unnamed(State::Unsigned))
            }),
            false,
            Some(cache.clone()),
        );
        store.set_enabled(true);
        store.get_or_request("current", Instant::now());
        looking.recv_timeout(PATIENT).unwrap();
        store.get_or_request("queued", Instant::now());
        std::thread::scope(|scope| {
            scope.spawn(|| store.shutdown());
            let (files, _) = store
                .shared
                .wake
                .wait_timeout_while(store.shared.lock(), PATIENT, |files| !files.closed)
                .unwrap();
            assert!(files.closed);
            drop(files);
            finish.send(()).unwrap();
        });
        let entries = saved::read(&cache, unix_ms());
        assert_eq!(entries.len(), 1);
        assert_eq!(&*entries[0].path, "current");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_look_begun_before_forgetting_is_not_kept() {
        let dir = scratch("forget-race");
        let cache = dir.join("signatures.json");
        let stamp = Stamp {
            size: 20,
            written: 1,
            changed: 1,
            ..Stamp::default()
        };
        // Each look waits until the test lets it finish.
        let (entered, looking) = std::sync::mpsc::channel();
        let (finish, finishing) = std::sync::mpsc::channel::<()>();
        let (entered, finishing) = (Mutex::new(entered), Mutex::new(finishing));
        let store = SignatureStore::with(
            Box::new(move |_, _, _| {
                entered.lock().unwrap().send(()).unwrap();
                finishing.lock().unwrap().recv().unwrap();
                Look::Checked(stamp, Signature::unnamed(State::Embedded))
            }),
            false,
            Some(cache.clone()),
        );
        {
            let mut files = store.shared.lock();
            files.waiting.insert("queued.exe".into());
            files.quick.push_back("queued.exe".into());
            files.whole.insert((30, "large.exe".into()));
        }
        // A program that has exited is being read through.
        let reading = {
            let store = store.clone();
            std::thread::spawn(move || store.shared.look("Gone.exe", true, false))
        };
        looking.recv().unwrap();
        let before = store.told();
        store.forget().unwrap();
        assert!(store.told() > before, "the processes running ask again");
        finish.send(()).unwrap();
        // Told to whoever asked, but neither kept nor written.
        let told = reading.join().unwrap().unwrap();
        assert_eq!(told.state, State::Embedded);
        {
            let files = store.shared.lock();
            assert!(files.known.is_empty() && !files.unsaved);
            assert!(files.waiting.is_empty() && files.quick.is_empty() && files.whole.is_empty());
        }
        store.shared.save();
        assert!(!cache.exists());

        // What is looked at afterwards is kept.
        finish.send(()).unwrap();
        assert_eq!(store.check("Gone.exe").state, State::Embedded);
        assert!(
            store
                .shared
                .lock()
                .known
                .contains_key(path_key("Gone.exe").as_ref())
        );
        store.shared.save();
        assert!(cache.exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn forgetting_deletes_a_copy_being_written_and_tells_a_failure() {
        let dir = scratch("forget-files");
        let cache = dir.join("signatures.json");
        let staged = saved::staged(&cache);
        std::fs::write(&cache, b"{}").unwrap();
        std::fs::write(&staged, b"{").unwrap();
        let disk = Arc::new(Disk::default());
        disk.store(Some(cache.clone())).forget().unwrap();
        assert!(!cache.exists() && !staged.exists());

        // Something that cannot be deleted in its place.
        std::fs::create_dir(&cache).unwrap();
        let store = disk.store(Some(cache.clone()));
        assert!(store.forget().is_err());
        assert!(store.shared.lock().unsaved, "written over when it can be");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A cache file that could not be deleted is not read in the same run:
    /// its programs are looked at anew.
    #[cfg(windows)]
    #[test]
    fn a_file_that_could_not_be_forgotten_is_not_read_again() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = scratch("forget-held");
        let cache = dir.join("signatures.json");
        let disk = Arc::new(Disk::default());
        disk.put("app.exe", 20, State::Embedded);
        let first = disk.store(Some(cache.clone()));
        first.check("app.exe");
        first.shared.save();
        assert_eq!(disk.reads.load(Ordering::Relaxed), 1);

        // Held open without leave to delete it, as another program may.
        let held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1) // FILE_SHARE_READ
            .open(&cache)
            .unwrap();
        let next = disk.store(Some(cache.clone()));
        assert!(next.forget().is_err());
        next.check("app.exe");
        assert_eq!(disk.reads.load(Ordering::Relaxed), 2, "not taken from it");
        drop(held);
        next.forget().unwrap();
        assert!(!cache.exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_files_checked_longest_ago_go_first_unless_shown() {
        let mut files = Files::default();
        let shown = Arc::new(Signature::unnamed(State::Unsigned));
        for i in 0..=saved::MOST as i64 {
            files.known.insert(
                format!("file-{i}").into(),
                Known {
                    stamp: None,
                    checked: i,
                    confirmed: None,
                    signature: if i == 0 {
                        shown.clone()
                    } else {
                        Arc::new(Signature::unnamed(State::Unsigned))
                    },
                },
            );
        }
        files.trim();
        assert!(files.known.len() < saved::MOST);
        assert!(files.known.contains_key("file-0"));
        assert!(!files.known.contains_key("file-1"));
        assert!(files.known.contains_key(&*format!("file-{}", saved::MOST)));
    }

    #[test]
    fn busy_processors_put_off_whole_reads() {
        let store = SignatureStore::inactive();
        store.set_cpu_load(90.);
        assert!(store.shared.busy.load(Ordering::Relaxed));
        store.set_cpu_load(20.);
        assert!(!store.shared.busy.load(Ordering::Relaxed));
    }

    #[test]
    fn a_state_reads_as_it_is_written() {
        for state in [
            State::Embedded,
            State::AdHoc,
            State::Catalog,
            State::Package,
            State::Unsigned,
            State::Modified,
            State::Untrusted,
            State::Expired,
            State::Invalid,
            State::Unconfirmed,
            State::Unknown,
        ] {
            assert_eq!(serde_json::to_value(state).unwrap(), state.as_str());
            assert!(!(state.verified() && state.invalid()));
        }
    }
}
