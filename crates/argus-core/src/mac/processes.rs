//! Processes: who runs comes from the process table (`mac_proc`), which lists
//! everyone's; the counters come from `libproc` for the caller's own
//! processes and from `foreign` for the rest.
//!
//! "Memory" is the physical footprint, as in Activity Monitor. It can include
//! compressed pages and shared mappings. The resident size is a different
//! measure; their difference says nothing about the pages that are shared.

mod browser;

use std::{
    collections::{HashMap, HashSet},
    ffi::{c_int, c_void},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use super::{
    Timebase, app_window_pids,
    applications::{Application, application_of},
    bytes_per_second,
    foreign::{Footprint, Ps, Times, Top},
    lock, now_ms,
    shared::SharedMappings,
    traffic::Traffic,
};
use crate::{
    ExtraCounters,
    app_windows::TaskbarWindow,
    collector::ProcessSource,
    details::Architecture,
    mac_launchd::command_line,
    mac_proc::{
        ProcessInfo, base_priority_of_nice, process_lineage, process_path, process_started,
        process_version,
    },
    meta::{FileMeta, MetaStore},
    process::{Coverage, Facts, ProcessCounters, ProcessExtra, ProcessRow, Sampled, count_lineage},
    system::CycleUsage,
};

const PROC_PIDTASKALLINFO: c_int = 2;
/// In `ProcBsdInfo::flags`: another program put the process in the background
/// (`PRIO_DARWIN_BG`), which is what efficiency mode does here.
const PUT_IN_BACKGROUND: u32 = 0x1_0000;
const RUSAGE_INFO_V6: c_int = 6;

/// macOS gives the accounts people log on to ids from 500 up. Those below are
/// the system's own (root, `_windowserver`), and so are the two at the very
/// end, `nobody` and "none".
const FIRST_ACCOUNT: u32 = 500;
const NOBODY: u32 = u32::MAX - 1;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct ProcTaskInfo {
    virtual_size: u64,
    resident_size: u64,
    total_user: u64,
    total_system: u64,
    threads_user: u64,
    threads_system: u64,
    policy: i32,
    faults: i32,
    /// `RusageInfoV6` has it in 64 bits.
    #[allow(dead_code)]
    pageins: i32,
    cow_faults: i32,
    messages_sent: i32,
    messages_received: i32,
    syscalls_mach: i32,
    syscalls_unix: i32,
    csw: i32,
    threadnum: i32,
    numrunning: i32,
    /// The scheduled priority; the interface shows the nice-based class
    /// instead, so this only keeps the struct's layout.
    #[allow(dead_code)]
    priority: i32,
}

/// `proc_bsdinfo`, as far as it is read.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct ProcBsdInfo {
    flags: u32,
    rest: [[u32; 11]; 3],
}

/// `proc_taskallinfo`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct ProcTaskAllInfo {
    bsd: ProcBsdInfo,
    task: ProcTaskInfo,
}

/// `rusage_info_v6`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct RusageInfoV6 {
    uuid: [u8; 16],
    /// Mach ticks, as the system time.
    user_time: u64,
    system_time: u64,
    pkg_idle_wkups: u64,
    interrupt_wkups: u64,
    pageins: u64,
    wired_size: u64,
    resident_size: u64,
    phys_footprint: u64,
    proc_start_abstime: u64,
    proc_exit_abstime: u64,
    child_times_and_counts: [u64; 6],
    diskio_bytesread: u64,
    diskio_byteswritten: u64,
    qos_times: [u64; 7],
    billed_and_serviced_system_time: [u64; 2],
    logical_writes: u64,
    lifetime_max_phys_footprint: u64,
    instructions_cycles_and_billed_energy: [u64; 4],
    interval_max_phys_footprint: u64,
    runnable_time: u64,
    flags: u64,
    /// Times, instructions and cycles.
    performance_cores: [u64; 4],
    /// What the processor drew for it, in nanojoules.
    energy: u64,
    performance_cores_energy: u64,
    secure_times: [u64; 2],
    neural_footprints: [u64; 3],
    reserved: [u64; 9],
}

#[link(name = "proc")]
unsafe extern "C" {
    fn proc_pid_rusage(pid: c_int, flavor: c_int, buffer: *mut RusageInfoV6) -> c_int;
    fn proc_pidinfo(
        pid: c_int,
        flavor: c_int,
        arg: u64,
        buffer: *mut c_void,
        buffersize: c_int,
    ) -> c_int;
}

/// `libproc`'s counters of one of the caller's own processes; none for
/// another account's, and for one that just ended.
fn own_counters(pid: u32) -> Option<(RusageInfoV6, ProcTaskAllInfo)> {
    let pid = c_int::try_from(pid).ok().filter(|pid| *pid > 0)?;
    let mut usage = RusageInfoV6::default();
    if unsafe { proc_pid_rusage(pid, RUSAGE_INFO_V6, &mut usage) } != 0 {
        return None;
    }
    let mut info = ProcTaskAllInfo::default();
    let size = std::mem::size_of::<ProcTaskAllInfo>() as c_int;
    let read = unsafe { proc_pidinfo(pid, PROC_PIDTASKALLINFO, 0, (&raw mut info).cast(), size) };
    (read == size).then_some((usage, info))
}

/// The session a process belongs to: its account's, or the system's. Users
/// are their own session, `uid + 1`, so that 0 stays the system's.
pub(super) fn session_id(uid: u32) -> u32 {
    if (FIRST_ACCOUNT..NOBODY).contains(&uid) {
        uid + 1
    } else {
        0
    }
}

/// Whether macOS itself ships the program, apart from the apps it comes with:
/// what hiding system processes hides. These folders are sealed or protected,
/// so nothing else is installed there.
pub(super) fn system_program(path: &str) -> bool {
    const FOLDERS: [&str; 6] = [
        "/System/",
        "/usr/libexec/",
        "/usr/sbin/",
        "/usr/bin/",
        "/sbin/",
        "/Library/Apple/",
    ];
    FOLDERS.iter().any(|folder| path.starts_with(folder))
        && !path.contains("/System/Applications/")
        && !path.contains("/Finder.app/")
}

/// What one process had used up when it was read.
#[derive(Clone, Copy)]
struct Reading {
    at: Instant,
    user_ns: u64,
    system_ns: u64,
    footprint: u64,
    resident: u64,
    virtual_size: u64,
    threads: Option<u32>,
    own: Option<OwnReading>,
}

/// What only `libproc` tells, for the caller's own processes.
#[derive(Clone, Copy, Default)]
struct OwnReading {
    disk_read: u64,
    disk_write: u64,
    faults: u64,
    pageins: u64,
    switches: u64,
    peak_footprint: u64,
    /// Zero on a Mac that does not measure it, as with an Intel processor.
    energy_nj: u64,
    in_background: bool,
}

impl Reading {
    /// What a process had used up before it was there.
    fn unborn(at: Instant) -> Self {
        Self {
            at,
            user_ns: 0,
            system_ns: 0,
            footprint: 0,
            resident: 0,
            virtual_size: 0,
            threads: None,
            own: Some(OwnReading::default()),
        }
    }

    fn own(timebase: Timebase, usage: &RusageInfoV6, info: &ProcTaskAllInfo) -> Self {
        let task = &info.task;
        // Counted in 32 bits; the sign is only the structure's.
        let count = |value: i32| u64::from(value.cast_unsigned());
        Self {
            at: Instant::now(),
            user_ns: timebase.nanos(usage.user_time),
            system_ns: timebase.nanos(usage.system_time),
            footprint: usage.phys_footprint,
            resident: task.resident_size,
            virtual_size: task.virtual_size,
            threads: u32::try_from(task.threadnum).ok(),
            own: Some(OwnReading {
                disk_read: usage.diskio_bytesread,
                disk_write: usage.diskio_byteswritten,
                faults: count(task.faults),
                pageins: usage.pageins,
                switches: count(task.csw),
                peak_footprint: usage.lifetime_max_phys_footprint,
                energy_nj: usage.energy,
                in_background: info.bsd.flags & PUT_IN_BACKGROUND != 0,
            }),
        }
    }

    /// Another account's process. `top` reports every few seconds, so one
    /// that just started has no footprint yet and shows its resident size.
    fn foreign(at: Instant, times: &Times, footprint: Option<&Footprint>) -> Self {
        Self {
            at,
            user_ns: times.user_ms * 1_000_000,
            system_ns: times.total_ms.saturating_sub(times.user_ms) * 1_000_000,
            footprint: footprint.map_or(times.resident, |row| row.bytes),
            resident: times.resident,
            virtual_size: times.virtual_size,
            threads: footprint.map(|row| row.threads),
            own: None,
        }
    }
}

/// The rates between two readings of a process.
#[derive(Clone, Copy, Default)]
struct Rates {
    /// The time between the readings; none for rates told once more.
    over: Duration,
    /// Percent of the whole machine.
    cpu: f64,
    cpu_kernel: f64,
    disk_read: Option<u64>,
    disk_write: Option<u64>,
    /// What the processor drew for it.
    watts: Option<f64>,
    faults: u64,
    pageins: u64,
    switches: u64,
}

impl Rates {
    fn between(before: &Reading, now: &Reading, logical_cpus: u32) -> Self {
        let over = now
            .at
            .duration_since(before.at)
            .max(Duration::from_millis(1));
        let seconds = over.as_secs_f64();
        let percent = |now: u64, before: u64| {
            let used = now.saturating_sub(before) as f64 / 1e9;
            (used / seconds / f64::from(logical_cpus) * 100.).min(100.)
        };
        let cpu_kernel = percent(now.system_ns, before.system_ns);
        let mut rates = Self {
            over,
            cpu: (percent(now.user_ns, before.user_ns) + cpu_kernel).min(100.),
            cpu_kernel,
            ..Self::default()
        };
        if let (Some(now), Some(before)) = (&now.own, &before.own) {
            let rate =
                |now: u64, before: u64| bytes_per_second(now.saturating_sub(before), seconds);
            rates.disk_read = Some(rate(now.disk_read, before.disk_read));
            rates.disk_write = Some(rate(now.disk_write, before.disk_write));
            rates.faults = rate(now.faults, before.faults);
            rates.pageins = rate(now.pageins, before.pageins);
            rates.switches = rate(now.switches, before.switches);
            rates.watts = (now.energy_nj > 0)
                .then(|| now.energy_nj.saturating_sub(before.energy_nj) as f64 / 1e9 / seconds);
        }
        rates
    }
}

/// An instance's last reading, and the rates it had then.
struct Known {
    birth_ms: i64,
    reading: Reading,
    rates: Option<Rates>,
}

struct Named {
    birth_ms: i64,
    /// Which program the instance ran: it can become another (`exec`), as
    /// `xpcproxy` does to become the service it starts. The kernel's short
    /// name may be the same then, and tells it where the version is not told.
    version: Option<i32>,
    comm: String,
    name: Arc<str>,
    path: Option<Arc<str>>,
    /// What is known of the program, once it was read. Held while the
    /// instance runs, so that the store keeps it.
    meta: Option<Arc<FileMeta>>,
    /// A newly started program must not inherit a signature from a previous
    /// installation at the same path. Replacing this Named on exec resets it.
    first_seen: Instant,
    signature: Option<Arc<crate::Signature>>,
    signature_asked: Option<u64>,
    /// The application it works for.
    application: Option<Application>,
    /// What it was started with, of this account's processes.
    command_line: Option<Arc<str>>,
    browser_role: Option<crate::WebViewRole>,
}

pub struct MacProcesses {
    meta: Arc<MetaStore>,
    pub(super) signatures: Option<Arc<crate::SignatureStore>>,
    logical_cpus: u32,
    timebase: Timebase,
    known: HashMap<u32, Known>,
    named: HashMap<u32, Named>,
    /// The accounts with processes running, for the system source's sessions.
    accounts: Arc<Mutex<HashSet<u32>>>,
    /// When the last sample began, by the clock the rates are over and by the
    /// one processes are born by.
    began: Option<(Instant, i64)>,
    extra: ExtraCounters,
    shared: SharedMappings,
    app_windows: HashSet<u32>,
    last_window_scan: Option<Instant>,
    background: bool,
    slow_since: Option<Instant>,
    ps: Ps,
    top: Top,
    traffic: Traffic,
    /// Whether the last rows have their traffic.
    traffic_known: bool,
}

impl MacProcesses {
    pub(super) fn new(meta: Arc<MetaStore>, accounts: Arc<Mutex<HashSet<u32>>>) -> Self {
        Self {
            meta,
            signatures: None,
            logical_cpus: 1,
            timebase: Timebase::new(),
            known: HashMap::new(),
            named: HashMap::new(),
            accounts,
            began: None,
            extra: ExtraCounters::Off,
            shared: SharedMappings::default(),
            app_windows: HashSet::new(),
            last_window_scan: None,
            background: false,
            slow_since: None,
            ps: Ps::start(),
            top: Top::start(),
            traffic: Traffic::start(),
            traffic_known: false,
        }
    }

    /// Counts the processes started since the last sample, which began at
    /// `last`, from nothing: all they have used up they used since, whichever
    /// sample gets to read it. Their first second is often their busiest.
    fn count_from_birth(&mut self, processes: &[ProcessInfo], last: Option<(Instant, i64)>) {
        let Some((at, ms)) = last else { return };
        for process in processes.iter().filter(|process| process.birth_ms >= ms) {
            let known = self
                .known
                .get(&process.pid)
                .is_some_and(|known| known.birth_ms == process.birth_ms);
            if !known {
                let nothing = Known {
                    birth_ms: process.birth_ms,
                    reading: Reading::unborn(at),
                    rates: None,
                };
                self.known.insert(process.pid, nothing);
            }
        }
    }

    /// The rates since the instance's last reading. A reading that was
    /// already seen (`ps` did not answer in time) keeps the rates it had.
    /// None for one that ran before it was first read.
    fn rates(&mut self, process: &ProcessInfo, reading: Reading) -> Option<Rates> {
        let before = self
            .known
            .get(&process.pid)
            .filter(|known| known.birth_ms == process.birth_ms);
        let rates = match before {
            Some(known) if reading.at <= known.reading.at => known.rates.map(|rates| Rates {
                over: Duration::ZERO,
                ..rates
            }),
            Some(known) => Some(Rates::between(&known.reading, &reading, self.logical_cpus)),
            None => None,
        };
        self.known.insert(
            process.pid,
            Known {
                birth_ms: process.birth_ms,
                reading,
                rates,
            },
        );
        rates
    }

    /// The row without counters: who the process is.
    fn identity(&mut self, process: &ProcessInfo) -> ProcessRow {
        let (pid, birth_ms) = (process.pid, process.birth_ms);
        let (name, path, meta) = self.names(process);
        let meta = meta.as_deref();
        let mut named = self.named.get_mut(&pid);
        if let Some(named) = named.as_deref_mut()
            && named.signature.is_none()
            && let Some((store, path)) = self.signatures.as_ref().zip(named.path.as_ref())
        {
            let told = store.told();
            if named.signature_asked != Some(told) {
                named.signature = store.get_or_request(path, named.first_seen);
                named.signature_asked = Some(told);
            }
        }
        let named = named.as_deref();
        let application = named.and_then(|named| named.application.as_ref());
        // What the system runs for an application goes with it: hiding one
        // leaves no half of the other.
        let program = application.map_or(path.as_deref(), |application| Some(&*application.path));
        // Keep the type column, section headings and the visibility filter
        // in agreement, including helpers running for a third-party app.
        let system = pid == 0 || program.is_some_and(system_program);
        ProcessRow {
            listed_by_roster: true,
            // The kernel numbers no processes in the order they start: their
            // PIDs begin again, and the start times tell it.
            sequence_number: None,
            instance_key: Some(format!("{pid}:{birth_ms}").into()),
            pid,
            ppid: process.ppid,
            create_time: birth_ms.into(),
            windows_process: system,
            windows_core: system,
            app_id: application.map(|application| application.id.clone()),
            listed_app: application.is_some_and(|application| application.main),
            name,
            path,
            description: meta.and_then(|meta| meta.description.clone()),
            company: meta.and_then(|meta| meta.company.clone()),
            version: meta.and_then(|meta| meta.version.clone()),
            signature: named.and_then(|named| named.signature.clone()),
            icon: meta.and_then(|meta| meta.icon),
            facts: Facts {
                // Only Apple silicon is supported: what is not translated
                // runs as it is.
                architecture: Some(
                    if process.translated {
                        Architecture::X64
                    } else {
                        Architecture::Arm64
                    }
                    .as_str(),
                ),
                elevated: Some(process.uid == 0),
                command_line: named.and_then(|named| named.command_line.clone()),
                browser_role: named.and_then(|named| named.browser_role),
            },
            session_id: session_id(process.uid),
            // The interface names classes by the Windows base priorities;
            // the BSD nice value stands for the same classes here.
            base_priority: base_priority_of_nice(process.nice),
            suspended: process.suspended,
            app_window: self.app_windows.contains(&pid),
            // Until its own counters are read.
            coverage: Coverage::MacOther,
            sampled: Sampled {
                program: named.and_then(|named| named.version),
                ..Sampled::default()
            },
            ..ProcessRow::default()
        }
    }

    fn row(&mut self, process: &ProcessInfo, reading: Reading) -> ProcessRow {
        let measured = self.rates(process, reading);
        let rates = measured.unwrap_or_default();
        let mut row = self.identity(process);
        // What it used since the last sample is not known, which is not zero.
        row.counters_pending = measured.is_none();
        row.sampled.counters_over = measured.map(|rates| rates.over);
        row.cpu = rates.cpu as f32;
        row.cpu_time = (reading.user_ns + reading.system_ns) / 1_000_000;
        row.counters = ProcessCounters {
            cpu_user_time: reading.user_ns / 1_000_000,
            cpu_kernel_time: reading.system_ns / 1_000_000,
            virtual_size: reading.virtual_size,
            page_faults: reading
                .own
                .map_or(0, |own| u32::try_from(own.faults).unwrap_or(u32::MAX)),
            io_read_total: reading.own.map_or(0, |own| own.disk_read),
            io_write_total: reading.own.map_or(0, |own| own.disk_write),
            ..ProcessCounters::default()
        };
        row.private_ws = reading.footprint;
        // Address space is free on macOS (WindowServer maps 460 GB): what a
        // process really commits is its footprint.
        row.commit = reading.footprint;
        row.working_set = reading.resident;
        row.io_read = rates.disk_read.unwrap_or(0);
        row.io_write = rates.disk_write.unwrap_or(0);
        row.disk_read = rates.disk_read;
        row.disk_write = rates.disk_write;
        row.power = rates.watts.map(|watts| watts as f32);
        row.set_thread_count(reading.threads);
        if reading.own.is_some() {
            row.coverage = Coverage::MacOwn;
        }
        row.efficiency = reading.own.is_some_and(|own| own.in_background);
        if measured.is_some() && self.extra.covers(process.pid) {
            row.extra = Some(Box::new(extra(&reading, &rates)));
        }
        row
    }

    /// The kernel itself, which only `top` tells anything about.
    fn kernel_row(&mut self, process: &ProcessInfo, report: Option<&Footprint>) -> ProcessRow {
        let mut row = self.identity(process);
        let Some(report) = report else {
            row.counters_pending = true;
            return row;
        };
        row.cpu = (report.cpu / self.logical_cpus as f32).clamp(0., 100.);
        row.cpu_time = report.total_ms;
        row.counters.cpu_kernel_time = report.total_ms;
        row.private_ws = report.bytes;
        row.commit = report.bytes;
        row.working_set = report.bytes;
        row.set_thread_count(Some(report.threads));
        if self.extra.covers(process.pid) {
            row.extra = Some(Box::new(ProcessExtra {
                cpu_kernel: row.cpu,
                ..ProcessExtra::default()
            }));
        }
        row
    }

    fn names(
        &mut self,
        process: &ProcessInfo,
    ) -> (Arc<str>, Option<Arc<str>>, Option<Arc<FileMeta>>) {
        // Read before the rest: a program that takes over in between is
        // another one at the next sample too.
        let version = process_version(process.pid);
        if let Some(named) = self.named.get_mut(&process.pid)
            && named.birth_ms == process.birth_ms
            && named.version == version
            && named.comm == process.name
        {
            if named.meta.is_none()
                && let Some(path) = &named.path
            {
                named.meta = self.meta.get_or_request(path);
            }
            return (named.name.clone(), named.path.clone(), named.meta.clone());
        }
        let started = crate::mac_proc::own_account(process)
            .then(|| process_started(process.pid))
            .flatten();
        let executable = process_path(process.pid);
        // A command-line fallback can name another file, especially after
        // an app update. Neither the sampler nor details may verify that.
        let signature = executable
            .is_none()
            .then(|| Arc::new(crate::Signature::unnamed(crate::signatures::State::Unknown)));
        let path: Option<Arc<str>> = executable
            .or_else(|| former_path(process, started.as_ref()?.program.as_str()))
            .map(Into::into);
        let name: Arc<str> = path
            .as_deref()
            .and_then(|path| path.rsplit('/').next())
            .filter(|name| !name.is_empty())
            .unwrap_or(&process.name)
            .into();
        let meta = path
            .as_deref()
            .and_then(|path| self.meta.get_or_request(path));
        // Recheck only a positive match. A PID may have been reused, or the
        // program replaced via exec, between the process table and argv.
        let browser_role = started
            .as_ref()
            .and_then(|s| browser::role(&name, &s.arguments))
            .filter(|_| {
                version.is_some()
                    && process_version(process.pid) == version
                    && crate::mac_proc::process_identity(process.pid)
                        .is_some_and(|p| p.birth_ms == process.birth_ms && p.uid == process.uid)
            });
        self.named.insert(
            process.pid,
            Named {
                birth_ms: process.birth_ms,
                version,
                comm: process.name.clone(),
                name: name.clone(),
                path: path.clone(),
                meta: meta.clone(),
                first_seen: self.began.map_or_else(Instant::now, |(at, _)| at),
                signature,
                signature_asked: None,
                application: path
                    .as_deref()
                    .and_then(|path| application_of(process.pid, process.birth_ms, path)),
                browser_role,
                command_line: started.map(|found| line(&found.arguments).into()),
            },
        );
        (name, path, meta)
    }

    fn scan_windows(&mut self, now: Instant) {
        // Out of sight, only the watch for leaks asks which have a window.
        let every = Duration::from_secs(if self.background { 15 } else { 2 });
        if self
            .last_window_scan
            .is_some_and(|last| now.duration_since(last) < every)
        {
            return;
        }
        self.last_window_scan = Some(now);
        self.app_windows = app_window_pids();
    }
}

/// The path a process was run by, where its program is there no more: an app
/// that updates itself while it runs leaves its helpers behind without one,
/// and the kernel's short name is all that is left of theirs. A process can
/// write over what it was started with, so the name has to agree.
fn former_path(process: &ProcessInfo, program: &str) -> Option<String> {
    let name = program.strip_prefix('/')?.rsplit('/').next()?;
    (!process.name.is_empty() && name.starts_with(&process.name)).then(|| program.to_owned())
}

/// The arguments as they would be typed, cut where Windows limits a command
/// line: some programs are started with whole documents.
fn line(arguments: &[String]) -> String {
    const LONGEST: usize = 32_767;
    let mut line = command_line(arguments);
    if let Some((end, _)) = line.char_indices().nth(LONGEST) {
        line.truncate(end);
        line.push('…');
    }
    line
}

/// All but what takes the other processes to tell (`count_lineage`).
fn extra(reading: &Reading, rates: &Rates) -> ProcessExtra {
    let mut extra = ProcessExtra {
        cpu_user: (rates.cpu - rates.cpu_kernel).max(0.) as f32,
        cpu_kernel: rates.cpu_kernel as f32,
        ..ProcessExtra::default()
    };
    if let Some(own) = &reading.own {
        extra.peak_commit = own.peak_footprint;
        extra.hard_faults = u32::try_from(own.pageins).unwrap_or(u32::MAX);
        extra.page_fault_rate = rates.faults;
        extra.hard_fault_rate = rates.pageins;
        extra.context_switch_rate = rates.switches;
        extra.context_switches = own.switches;
        extra.disk_read_total = Some(own.disk_read);
        extra.disk_write_total = Some(own.disk_write);
    }
    extra
}

/// Do not pay the startup cost of top for a quick trip to the menu bar.
/// A visible monitor or a fast background interval needs the usual rates.
fn tool_intervals(
    slow_since: &mut Option<Instant>,
    background: bool,
    period: Duration,
    now: Instant,
) -> (u64, u64) {
    if !background || period < Duration::from_secs(5) {
        *slow_since = None;
        return (5, 1);
    }
    let elapsed = now.duration_since(*slow_since.get_or_insert(now));
    let top = if elapsed >= Duration::from_secs(25) {
        period.as_secs().clamp(5, 30)
    } else {
        5
    };
    let nettop = if elapsed >= Duration::from_secs(4) {
        5
    } else {
        1
    };
    (top, nettop)
}

impl ProcessSource for MacProcesses {
    fn sample_started(&self) -> Option<Instant> {
        self.began.map(|(at, _)| at)
    }

    fn set_extra_counters(&mut self, rows: ExtraCounters) {
        self.extra = rows;
    }

    fn set_background(&mut self, background: bool) {
        self.background = background;
    }

    fn set_sampling_period(&mut self, period: Duration) {
        let (top, nettop) = tool_intervals(
            &mut self.slow_since,
            self.background,
            period,
            Instant::now(),
        );
        self.top.set_interval(top);
        self.traffic.set_interval(nettop);
    }

    fn prefetch(&mut self, logical_cpus: u32) {
        self.logical_cpus = logical_cpus.max(1);
    }

    fn sample(
        &mut self,
        logical_cpus: u32,
        _precise_idle_fraction: Option<f64>,
    ) -> Vec<ProcessRow> {
        self.logical_cpus = logical_cpus.max(1);
        let started = Instant::now();
        let last = self.began.replace((started, now_ms()));
        self.scan_windows(started);
        let processes = process_lineage();
        self.count_from_birth(&processes, last);
        let mut readings: Vec<_> = processes
            .iter()
            .map(|process| {
                let own = own_counters(process.pid)
                    .map(|(usage, info)| Reading::own(self.timebase, &usage, &info));
                (own, None)
            })
            .collect();
        // Read after the table, `ps` knows every process of it still running.
        // A thread count from `top` can precede the first reply from `ps`.
        let times = self.ps.read(&processes);
        let kernel = {
            let reports = self.top.rows();
            for (process, (reading, threads)) in processes.iter().zip(&mut readings) {
                if reading.is_some() {
                    continue;
                }
                let report = reports
                    .get(&process.pid)
                    .filter(|report| report.at_ms >= process.birth_ms);
                if let Some(table) = times
                    && let Some(time) = table.get(process)
                {
                    *reading = Some(Reading::foreign(table.at, time, report));
                } else {
                    *threads = report.map(|r| r.threads);
                }
            }
            reports.get(&0).copied()
        };
        let answered = self.ps.answered_since(started);
        let mut rows = Vec::with_capacity(processes.len());
        for (process, (reading, threads)) in processes.iter().zip(readings) {
            if process.pid == 0 {
                rows.push(self.kernel_row(process, kernel.as_ref()));
            } else if let Some(reading) = reading {
                rows.push(self.row(process, reading));
            } else if !answered {
                let mut row = self.identity(process);
                row.counters_pending = true;
                row.set_thread_count(threads);
                rows.push(row);
            }
            // Otherwise it ended while this sample was taken.
        }
        let seen: HashSet<u32> = rows.iter().map(|row| row.pid).collect();
        self.known.retain(|pid, _| seen.contains(pid));
        self.named.retain(|pid, _| seen.contains(pid));
        self.meta.sweep();
        if self.extra != ExtraCounters::Off {
            // The kernel itself has a time it was started, like the others.
            count_lineage(&mut rows, now_ms(), 0);
        }
        self.shared.fill(&mut rows, &self.extra, self.background);
        self.traffic_known = self.traffic.fill(&mut rows);
        *lock(&self.accounts) = processes
            .iter()
            .map(|process| process.uid)
            .filter(|uid| session_id(*uid) != 0)
            .collect();
        rows
    }

    fn cycle_usage(&self) -> Option<&CycleUsage> {
        None
    }

    fn network_known(&self) -> bool {
        self.traffic_known
    }

    /// None are listed: reading another application's window titles takes the
    /// screen recording permission, and rows without a title would name
    /// nothing. The owners are known without it.
    fn taskbar_windows(&self) -> Vec<TaskbarWindow> {
        Vec::new()
    }

    fn app_window_owners(&self, _windows: &[TaskbarWindow]) -> HashSet<u32> {
        self.app_windows.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mac_proc::process_identity;
    use std::path::Path;

    #[test]
    fn the_helpers_follow_only_sustained_slow_background_sampling() {
        let mut since = None;
        let start = Instant::now();
        let mut periods = |t, background, seconds| {
            tool_intervals(
                &mut since,
                background,
                Duration::from_secs(seconds),
                start + Duration::from_secs(t),
            )
        };
        assert_eq!(periods(0, true, 30), (5, 1));
        assert_eq!(periods(1, false, 1), (5, 1));
        assert_eq!(periods(5, true, 5), (5, 1));
        assert_eq!(periods(10, true, 5), (5, 5));
        assert_eq!(periods(20, true, 10), (5, 5));
        assert_eq!(periods(30, true, 10), (10, 5));
        assert_eq!(periods(60, true, 30), (30, 5));
        assert_eq!(periods(61, true, 1), (5, 1));
        assert_eq!(periods(62, true, 10), (5, 1));
        assert_eq!(periods(92, false, 5), (5, 1));
    }

    #[test]
    fn a_cpu_reading_does_not_imply_a_thread_count() {
        let times = Times {
            total_ms: 40,
            user_ms: 30,
            ..Default::default()
        };
        let read = Reading::foreign(Instant::now(), &times, None);
        assert_eq!(read.user_ns + read.system_ns, 40_000_000);
        assert_eq!(read.threads, None);
    }

    #[test]
    fn a_program_that_was_moved_away_keeps_the_path_it_was_run_by() {
        let named = |name: &str| ProcessInfo {
            name: name.to_owned(),
            ..process_identity(std::process::id()).unwrap()
        };
        let path = "/Applications/Example.app/Contents/MacOS/Example-macOSHelper";
        // The kernel cuts its name.
        assert_eq!(
            former_path(&named("Example-macOSHel"), path).as_deref(),
            Some(path)
        );
        // What the process wrote there itself, or a name without a path.
        assert_eq!(former_path(&named("Example-macOSHel"), "/bin/ls"), None);
        assert_eq!(former_path(&named("node"), "node"), None);
        assert_eq!(former_path(&named(""), path), None);
    }

    #[test]
    fn ffi_structs_match_the_sdk_layouts() {
        assert_eq!(std::mem::size_of::<ProcTaskInfo>(), 96);
        assert_eq!(std::mem::size_of::<ProcTaskAllInfo>(), 232);
        assert_eq!(std::mem::size_of::<RusageInfoV6>(), 464);
        assert_eq!(std::mem::offset_of!(RusageInfoV6, user_time), 16);
        assert_eq!(std::mem::offset_of!(RusageInfoV6, phys_footprint), 72);
        assert_eq!(std::mem::offset_of!(RusageInfoV6, diskio_bytesread), 144);
        assert_eq!(
            std::mem::offset_of!(RusageInfoV6, lifetime_max_phys_footprint),
            240
        );
        assert_eq!(std::mem::offset_of!(RusageInfoV6, energy), 336);
    }

    #[test]
    fn only_accounts_people_log_on_to_have_a_session() {
        assert_eq!(session_id(501), 502);
        // root, _windowserver, nobody and no account at all.
        for uid in [0, 88, NOBODY, u32::MAX] {
            assert_eq!(session_id(uid), 0);
        }
    }

    #[test]
    fn rows_claim_no_order_the_kernel_does_not_tell() {
        let mut processes = MacProcesses::new(MetaStore::new(), Default::default());
        let rows = processes.sample(1, None);
        assert!(!rows.is_empty());
        assert!(rows.iter().all(|row| row.sequence_number.is_none()));
        assert!(rows.iter().all(|row| row.create_time.is_known()));
        assert!(
            rows.iter()
                .all(|row| row.windows_core == row.windows_process)
        );
        assert!(rows.iter().any(|row| row.pid == 0 && row.windows_core));
    }

    fn at(pid: u32, birth_ms: i64) -> ProcessInfo {
        ProcessInfo {
            pid,
            birth_ms,
            ..process_identity(std::process::id()).unwrap()
        }
    }

    #[test]
    fn a_process_started_since_the_last_sample_is_counted_from_nothing() {
        let mut processes = MacProcesses::new(MetaStore::new(), Default::default());
        processes.logical_cpus = 4;
        let start = Instant::now();
        let after = |seconds: u64, used_ms: u64, written: u64| Reading {
            own: Some(OwnReading {
                disk_write: written,
                ..OwnReading::default()
            }),
            ..reading(start + Duration::from_secs(seconds), used_ms, 0)
        };
        let (older, new) = (at(1, 400), at(2, 1_000));
        // The first sample has none before it to have been started since.
        processes.count_from_birth(&[older.clone()], None);
        assert!(processes.rates(&older, after(0, 90_000, 5)).is_none());
        // The second, two seconds later, finds one more, and one that ran all
        // along but was not read: that has used it knows not when.
        let missed = at(3, 400);
        let all = [older.clone(), new.clone(), missed.clone()];
        processes.count_from_birth(&all, Some((start, 900)));
        let rates = processes.rates(&new, after(2, 2_000, 16 << 20)).unwrap();
        assert!((rates.cpu - 25.).abs() < 1e-9, "{}", rates.cpu);
        assert_eq!(rates.disk_write, Some(8 << 20));
        assert!(processes.row(&missed, after(2, 90_000, 5)).counters_pending);
        assert_eq!(
            processes.rates(&older, after(2, 90_000, 5)).unwrap().cpu,
            0.
        );
        // From then on they are like any other.
        let later = processes.rates(&new, after(3, 2_000, 17 << 20)).unwrap();
        assert_eq!((later.cpu, later.disk_write), (0., Some(1 << 20)));
        assert!(!processes.row(&missed, after(3, 90_000, 5)).counters_pending);
        // Another under the same PID has nothing to do with the one before.
        let next = at(2, 4_000);
        processes.count_from_birth(&[next.clone()], Some((after(3, 0, 0).at, 3_500)));
        let rates = processes.rates(&next, after(4, 1_000, 1 << 20)).unwrap();
        assert!((rates.cpu - 25.).abs() < 1e-9, "{}", rates.cpu);
        assert_eq!(rates.disk_write, Some(1 << 20));
    }

    /// Another account's, which `ps` may not tell of at once.
    #[test]
    fn a_new_process_read_late_is_counted_from_nothing_too() {
        let mut processes = MacProcesses::new(MetaStore::new(), Default::default());
        processes.logical_cpus = 1;
        let start = Instant::now();
        let new = at(2, 1_000);
        processes.count_from_birth(&[new.clone()], Some((start, 900)));
        // Listed again, with the first reading.
        let next = start + Duration::from_secs(1);
        processes.count_from_birth(&[new.clone()], Some((next, 1_900)));
        let late = reading(start + Duration::from_secs(2), 1_000, 0);
        let rates = processes.rates(&new, late).unwrap();
        assert!((rates.cpu - 50.).abs() < 1e-9, "{}", rates.cpu);
        assert_eq!(rates.disk_write, None);
        assert_eq!(rates.over, Duration::from_secs(2));
        // No answer since: the same once more, which is over no time. The next
        // has all that passed.
        let again = processes.row(&new, late);
        assert_eq!((again.cpu, again.counters_pending), (50., false));
        assert_eq!(again.sampled.counters_over, Some(Duration::ZERO));
        let next = reading(start + Duration::from_secs(5), 1_300, 0);
        let row = processes.row(&new, next);
        assert!((row.cpu - 10.).abs() < 1e-4, "{}", row.cpu);
        assert_eq!(row.sampled.counters_over, Some(Duration::from_secs(3)));
    }

    /// A shell that does `script`, its input held open.
    fn shell(script: &str, argument: &Path) -> std::process::Child {
        std::process::Command::new("/bin/sh")
            .args(["-c", script, "sh"])
            .arg(argument)
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap()
    }

    fn row_of(processes: &mut MacProcesses, pid: u32) -> ProcessRow {
        let rows = processes.sample(1, None);
        rows.into_iter().find(|row| row.pid == pid).unwrap()
    }

    #[test]
    fn a_process_that_becomes_another_program_is_shown_as_that_one() {
        use std::io::Write;
        // Of the same name, which is all the kernel's table has of either:
        // the shell again with something else to do, then another program.
        const SCRIPT: &str = "read x; exec /bin/sh -c 'read x; \
            ARGUS_TEST_PROGRAM_WAITS=1 exec \"$1\" \
            --exact mac_proc::own_program::waits_to_be_ended' again \"$1\" --type=renderer --renderer-client-id=2";
        let folder = std::env::temp_dir().join(format!("argus-becomes-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let other = folder.canonicalize().unwrap().join("sh");
        std::fs::copy(std::env::current_exe().unwrap(), &other).unwrap();
        let mut child = shell(SCRIPT, &other);
        let pid = child.id();
        let mut input = child.stdin.take().unwrap();
        let mut processes = MacProcesses::new(MetaStore::new(), Default::default());
        let mut shown = Vec::new();
        let mut told = Vec::new();
        // `/bin/sh` becomes the shell that stands for it as it starts.
        let settle = |before: Option<i32>| {
            let until = Instant::now() + Duration::from_secs(10);
            let (mut last, mut since) = (before, Instant::now());
            while Instant::now() < until {
                let now = process_version(pid);
                if now != last {
                    (last, since) = (now, Instant::now());
                } else if last != before && since.elapsed() > Duration::from_millis(200) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        settle(None);
        for step in 0..3 {
            if step > 0 {
                let before = process_version(pid);
                input.write_all(b"\n").unwrap();
                settle(before);
            }
            let row = row_of(&mut processes, pid);
            assert_eq!(row.sampled.program, process_version(pid));
            // Only the middle invocation has browser switches in its
            // argument vector. The first has them in quoted shell text.
            assert_eq!(
                row.facts.browser_role,
                (step == 1).then_some(crate::WebViewRole::Renderer)
            );
            shown.push((row.create_time, row.path.clone(), row.facts.command_line));
            told.push((
                row.create_time,
                process_path(pid).map(Into::into),
                process_started(pid).map(|found| line(&found.arguments).into()),
            ));
        }
        child.kill().unwrap();
        child.wait().unwrap();
        std::fs::remove_dir_all(&folder).unwrap();
        assert_eq!(shown, told);
        assert!(shown.iter().all(|(created, ..)| *created == shown[0].0));
        assert_eq!(shown[0].1, shown[1].1);
        assert_ne!(shown[0].2, shown[1].2);
        assert_eq!(shown[2].1.as_deref(), other.to_str());
    }

    #[test]
    fn the_children_are_counted_whichever_rows_carry_the_counters() {
        let mut child = shell(
            "/bin/sleep 30 & /bin/sleep 30 & read x; kill %1 %2",
            Path::new(""),
        );
        let pid = child.id();
        let mut processes = MacProcesses::new(MetaStore::new(), Default::default());
        let until = Instant::now() + Duration::from_secs(5);
        let started = |pid| process_lineage().iter().filter(|p| p.ppid == pid).count() == 2;
        while !started(pid) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
        processes.sample(1, None);
        let mut counted = Vec::new();
        for rows in [
            ExtraCounters::All,
            ExtraCounters::processes(vec![pid]),
            ExtraCounters::Off,
        ] {
            processes.set_extra_counters(rows);
            counted.push(
                row_of(&mut processes, pid)
                    .extra
                    .map(|extra| extra.children),
            );
        }
        processes.set_extra_counters(ExtraCounters::All);
        let rows = processes.sample(1, None);
        let own = rows.iter().find(|row| row.pid == pid).unwrap();
        let (runtime, children) = own
            .extra
            .as_deref()
            .map(|extra| (extra.runtime, extra.children))
            .unwrap();
        drop(child.stdin.take());
        child.wait().unwrap();
        assert_eq!(counted, [Some(2), Some(2), None]);
        assert_eq!(children, 2);
        assert!(runtime.is_some_and(|ms| ms < 60_000), "{runtime:?}");
    }

    #[test]
    fn extra_counters_cover_the_requested_rows() {
        assert!(!ExtraCounters::Off.covers(1));
        assert!(ExtraCounters::All.covers(1));
        assert!(ExtraCounters::processes(vec![2, 1]).covers(1));
        assert!(!ExtraCounters::processes(vec![2, 1]).covers(3));
        assert!(ExtraCounters::AllWithSharedFor(vec![2]).covers(1));
    }

    #[test]
    fn the_systems_own_programs_are_told_from_its_apps() {
        for path in [
            "/System/Library/PrivateFrameworks/SkyLight.framework/Resources/WindowServer",
            "/usr/libexec/logd",
            "/sbin/launchd",
        ] {
            assert!(system_program(path), "{path}");
        }
        for path in [
            "/System/Applications/Mail.app/Contents/MacOS/Mail",
            "/System/Cryptexes/App/System/Applications/Safari.app/Contents/MacOS/Safari",
            "/System/Library/CoreServices/Finder.app/Contents/MacOS/Finder",
            "/Applications/Example.app/Contents/MacOS/Example",
            "/usr/local/bin/tool",
            "/opt/homebrew/bin/tool",
        ] {
            assert!(!system_program(path), "{path}");
        }
    }

    fn reading(at: Instant, user_ms: u64, system_ms: u64) -> Reading {
        Reading {
            at,
            user_ns: user_ms * 1_000_000,
            system_ns: system_ms * 1_000_000,
            footprint: 0,
            resident: 0,
            virtual_size: 0,
            threads: None,
            own: None,
        }
    }

    #[test]
    fn cpu_is_a_share_of_the_whole_machine_split_by_mode() {
        let start = Instant::now();
        let before = reading(start, 1000, 1000);
        // Two seconds on four processors: 0.4 s in user and 1.2 s in kernel
        // mode, of the 8 s there were.
        let now = reading(start + Duration::from_secs(2), 1400, 2200);
        let rates = Rates::between(&before, &now, 4);
        assert!((rates.cpu - 20.).abs() < 1e-9, "{}", rates.cpu);
        assert!((rates.cpu_kernel - 15.).abs() < 1e-9);
        assert_eq!(rates.disk_read, None);
        // Counters that went backwards count as nothing used.
        assert_eq!(Rates::between(&now, &before, 4).cpu, 0.);
    }
}
