//! macOS collection: `libproc` for processes, Mach host statistics for CPU
//! and memory, IOKit for disks and the GPU, and the BSD interface list for
//! network adapters.
//!
//! What the platform does not expose is left absent rather than reported as
//! zero: handle counts and the Windows compression store have no macOS source
//! here.

mod adapters;
mod applications;
mod battery;
mod clpc;
mod cpu;
pub mod disk_health;
mod foreign;
mod gpu;
mod ioreport;
mod neural;
mod processes;
mod sensors;
mod shared;
mod smc;
mod traffic;
mod tunnels;
mod volumes;

use std::{
    collections::{HashMap, HashSet},
    ffi::{CStr, CString, c_char, c_int, c_void},
    sync::{Arc, LazyLock, Mutex, MutexGuard},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use adapters::{Adapter, Adapters};
use battery::Batteries;
use disk_health::Smart;
use sensors::Sensors;

use crate::{
    MetaStore, ProcessBirthMs,
    collector::{HardwareSource, ProcessSource as _, SystemSource},
    details::ProcessDetails,
    gpu_process::GpuAdapters,
    hardware::{
        CpuCoreSensors, CpuInfo, DiskInfo, DiskStats, GpuInfo, GpuPowerSource, GpuStats, Hardware,
        MemoryInfo, NicInfo, NicStats, NpuStats,
    },
    mac_proc::{own_account, process_identity},
    sessions::LogonSession,
    system::{CompressionStore, MemoryPressure, SystemStats},
};

// ---------------------------------------------------------------------------
// Mach and BSD FFI

const PROCESSOR_CPU_LOAD_INFO: c_int = 2;
const HOST_VM_INFO64: c_int = 4;

const CPU_STATE_MAX: usize = 4;
const CPU_STATE_SYSTEM: usize = 1;
const CPU_STATE_IDLE: usize = 2;

const MAX_STRING: usize = 512;

const IFF_LOOPBACK: u32 = 0x8;

const AF_INET: i32 = 2;
const AF_LINK: i32 = 18;
const AF_INET6: i32 = 30;

/// The fields of `vm_statistics64` this collector reads, at their offsets in
/// the SDK's struct; the rest is reserved. The SDK's struct is larger.
#[repr(C)]
#[derive(Clone, Copy)]
struct VmStatistics64 {
    free_count: u32,
    active_count: u32,
    inactive_count: u32,
    wire_count: u32,
    zero_fill: u64,
    reactivations: u64,
    pageins: u64,
    pageouts: u64,
    faults: u64,
    cow_faults: u64,
    lookups: u64,
    hits: u64,
    purges: u64,
    purgeable_count: u32,
    speculative_count: u32,
    decompressions: u64,
    compressions: u64,
    swapins: u64,
    swapouts: u64,
    compressor_page_count: u32,
    throttled_count: u32,
    external_page_count: u32,
    internal_page_count: u32,
    total_uncompressed_pages_in_compressor: u64,
    reserved: [u8; 416 - 152],
}

impl Default for VmStatistics64 {
    fn default() -> Self {
        // SAFETY: the struct is plain integers and byte arrays.
        unsafe { std::mem::zeroed() }
    }
}

#[repr(C)]
struct IfAddrs {
    next: *mut IfAddrs,
    name: *mut c_char,
    flags: u32,
    addr: *mut SockAddr,
    netmask: *mut SockAddr,
    dstaddr: *mut SockAddr,
    data: *mut c_void,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct SockAddr {
    len: u8,
    family: u8,
    data: [u8; 14],
}

/// `struct sockaddr_dl`, `AF_LINK`, up to its data: the interface name, then
/// its MAC address. The data goes on for as long as `len` says.
#[repr(C)]
#[derive(Clone, Copy)]
struct SockAddrDl {
    len: u8,
    family: u8,
    index: u16,
    kind: u8,
    namelen: u8,
    addrlen: u8,
    slen: u8,
}

/// The MAC address in a whole `sockaddr_dl`.
fn link_address(address: &[u8]) -> Option<String> {
    let (namelen, addrlen) = (*address.get(5)?, *address.get(6)?);
    let start = size_of::<SockAddrDl>() + usize::from(namelen);
    let bytes = address.get(start..start + usize::from(addrlen))?;
    (bytes.len() == 6).then(|| {
        let bytes: Vec<String> = bytes.iter().map(|byte| format!("{byte:02X}")).collect();
        bytes.join(":")
    })
}

#[repr(C)]
#[derive(Clone, Copy)]
struct SockAddrIn {
    len: u8,
    family: u8,
    port: u16,
    addr: [u8; 4],
    zero: [u8; 8],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct SockAddrIn6 {
    len: u8,
    family: u8,
    port: u16,
    flowinfo: u32,
    addr: [u8; 16],
    scope_id: u32,
}

/// `struct if_data`: what `getifaddrs` tells of an interface. Its counters of
/// 32 bits start again at 4 GiB (`interface_bytes`).
#[repr(C)]
#[derive(Clone, Copy)]
struct IfData {
    kind: u8,
    typelen: u8,
    physical: u8,
    addrlen: u8,
    hdrlen: u8,
    recvquota: u8,
    xmitquota: u8,
    unused: u8,
    mtu: u32,
    metric: u32,
    baudrate: u32,
    ipackets: u32,
    ierrors: u32,
    opackets: u32,
    oerrors: u32,
    collisions: u32,
    ibytes: u32,
    obytes: u32,
    imcasts: u32,
    omcasts: u32,
    iqdrops: u32,
    noproto: u32,
    reserved: [u8; 96 - 64],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct XswUsage {
    total: u64,
    avail: u64,
    used: u64,
    pagesize: u32,
    encrypted: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct TimeVal {
    tv_sec: i64,
    tv_usec: c_int,
    _pad: c_int,
}

#[repr(C)]
struct MachTimebaseInfo {
    numer: u32,
    denom: u32,
}

unsafe extern "C" {
    fn sysctlbyname(
        name: *const c_char,
        oldp: *mut c_void,
        oldlenp: *mut usize,
        newp: *mut c_void,
        newlen: usize,
    ) -> c_int;
    fn getifaddrs(ifap: *mut *mut IfAddrs) -> c_int;
    fn freeifaddrs(ifa: *mut IfAddrs);
    fn geteuid() -> u32;
    fn gethostname(name: *mut c_char, namelen: usize) -> c_int;
    fn mach_host_self() -> u32;
    fn mach_port_deallocate(task: u32, name: u32) -> c_int;
    fn mach_timebase_info(info: *mut MachTimebaseInfo) -> c_int;
    fn host_processor_info(
        host: u32,
        flavor: c_int,
        out_processor_count: *mut u32,
        out_processor_info: *mut *mut c_int,
        out_processor_info_count: *mut u32,
    ) -> c_int;
    fn host_statistics64(
        host: u32,
        flavor: c_int,
        info: *mut VmStatistics64,
        count: *mut u32,
    ) -> c_int;
    fn host_page_size(host: u32, page_size: *mut usize) -> c_int;
    fn vm_deallocate(target_task: u32, address: usize, size: usize) -> c_int;
    static mach_task_self_: u32;
}

#[repr(C)]
struct Passwd {
    name: *mut c_char,
    passwd: *mut c_char,
    uid: u32,
    gid: u32,
    change: i64,
    class: *mut c_char,
    gecos: *mut c_char,
    dir: *mut c_char,
    shell: *mut c_char,
    expire: i64,
}

unsafe extern "C" {
    fn getpwuid_r(
        uid: u32,
        entry: *mut Passwd,
        buffer: *mut c_char,
        size: usize,
        found: *mut *mut Passwd,
    ) -> c_int;
}

fn c_string(name: &str) -> CString {
    CString::new(name).expect("a name without a NUL")
}

fn sysctl_bytes(name: &str) -> Option<Vec<u8>> {
    let name = c_string(name);
    let mut size = 0usize;
    if unsafe {
        sysctlbyname(
            name.as_ptr(),
            std::ptr::null_mut(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    } != 0
        || size == 0
    {
        return None;
    }
    let mut bytes = vec![0u8; size];
    let ok = unsafe {
        sysctlbyname(
            name.as_ptr(),
            bytes.as_mut_ptr().cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    } == 0;
    ok.then(|| {
        bytes.truncate(size);
        bytes
    })
}

fn sysctl_u64(name: &str) -> Option<u64> {
    let bytes = sysctl_bytes(name)?;
    match bytes.len() {
        4 => Some(u64::from(u32::from_ne_bytes(bytes[..4].try_into().ok()?))),
        8 => Some(u64::from_ne_bytes(bytes[..8].try_into().ok()?)),
        _ => None,
    }
}

fn sysctl_string(name: &str) -> Option<String> {
    let bytes = sysctl_bytes(name)?;
    let end = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
    String::from_utf8(bytes[..end].to_vec()).ok()
}

fn sysctl<T: Copy>(name: &str) -> Option<T> {
    let bytes = sysctl_bytes(name)?;
    if bytes.len() < std::mem::size_of::<T>() {
        return None;
    }
    Some(unsafe { std::ptr::read_unaligned(bytes.as_ptr().cast::<T>()) })
}

fn c_array(bytes: &[u8]) -> Option<String> {
    let end = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
    (end > 0).then(|| String::from_utf8_lossy(&bytes[..end]).into_owned())
}

/// Converts Mach absolute time ticks to nanoseconds.
#[derive(Clone, Copy)]
struct Timebase {
    numer: u64,
    denom: u64,
}

impl Timebase {
    fn new() -> Self {
        let mut info = MachTimebaseInfo { numer: 1, denom: 1 };
        unsafe { mach_timebase_info(&mut info) };
        if info.numer == 0 || info.denom == 0 {
            return Self { numer: 1, denom: 1 };
        }
        Self {
            numer: u64::from(info.numer),
            denom: u64::from(info.denom),
        }
    }

    fn nanos(self, ticks: u64) -> u64 {
        // Both factors are small (24 MHz on Apple silicon), so a lifetime
        // counter's product fits in 64 bits by a wide margin.
        ticks.saturating_mul(self.numer) / self.denom
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// System: CPU and memory

pub struct MacSystem {
    logical_cpus: u32,
    page_size: u64,
    total_memory: u64,
    host: u32,
    base_cpu: Option<Vec<[u32; CPU_STATE_MAX]>>,
    boot_ms: i64,
    /// The accounts with processes running, as the process source lists them.
    uids: Arc<Mutex<HashSet<u32>>>,
    /// Account names, which do not change while Argus runs.
    names: HashMap<u32, Arc<str>>,
    /// The compressed memory of the last sample.
    compressor: Option<CompressionStore>,
}

impl MacSystem {
    pub fn new() -> Self {
        let host = unsafe { mach_host_self() };
        let logical_cpus = sysctl_u64("hw.logicalcpu").unwrap_or(1) as u32;
        let mut page_size = 0usize;
        if unsafe { host_page_size(host, &mut page_size) } != 0 || page_size == 0 {
            page_size = sysctl_u64("hw.pagesize").unwrap_or(4096) as usize;
        }
        let boot_ms = sysctl::<TimeVal>("kern.boottime")
            .map(|tv| tv.tv_sec.saturating_mul(1000) + i64::from(tv.tv_usec) / 1000)
            .unwrap_or(0);
        Self {
            logical_cpus,
            page_size: page_size as u64,
            total_memory: sysctl_u64("hw.memsize").unwrap_or(0),
            host,
            base_cpu: None,
            boot_ms,
            uids: Arc::default(),
            names: HashMap::new(),
            compressor: None,
        }
    }

    fn cpu_sample(&mut self) -> (f32, f32, Vec<Option<f32>>, Vec<Option<f32>>) {
        let mut count = 0u32;
        let mut info: *mut c_int = std::ptr::null_mut();
        let mut info_count = 0u32;
        let kr = unsafe {
            host_processor_info(
                self.host,
                PROCESSOR_CPU_LOAD_INFO,
                &mut count,
                &mut info,
                &mut info_count,
            )
        };
        if kr != 0 || info.is_null() {
            return (0., 0., Vec::new(), Vec::new());
        }
        let ticks = unsafe { std::slice::from_raw_parts(info as *const u32, info_count as usize) };
        let cpus = (ticks.len() / CPU_STATE_MAX).min(count as usize);
        let mut current = Vec::with_capacity(cpus);
        for cpu in 0..cpus {
            let base = cpu * CPU_STATE_MAX;
            current.push([
                ticks[base],
                ticks[base + 1],
                ticks[base + 2],
                ticks[base + 3],
            ]);
        }
        unsafe {
            vm_deallocate(
                mach_task_self_,
                info as usize,
                info_count as usize * std::mem::size_of::<c_int>(),
            );
        }
        let previous = self.base_cpu.replace(current.clone());
        let Some(previous) = previous.filter(|previous| previous.len() == current.len()) else {
            return (0., 0., vec![None; cpus], vec![None; cpus]);
        };
        cpu_usage(&previous, &current)
    }

    fn memory(&self) -> Option<Memory> {
        let mut stats = VmStatistics64::default();
        let mut count = (std::mem::size_of::<VmStatistics64>() / 4) as u32;
        let kr = unsafe {
            host_statistics64(
                self.host,
                HOST_VM_INFO64,
                &mut stats as *mut VmStatistics64,
                &mut count,
            )
        };
        (kr == 0).then(|| Memory::of(&stats, self.page_size, self.total_memory))
    }
}

impl Drop for MacSystem {
    fn drop(&mut self) {
        // Each `mach_host_self` adds a right to the port.
        unsafe { mach_port_deallocate(mach_task_self_, self.host) };
    }
}

/// The memory programs can still have, in bytes, or `None` without an answer.
pub fn available_memory() -> Option<u64> {
    static SYSTEM: LazyLock<MacSystem> = LazyLock::new(MacSystem::new);
    let memory = SYSTEM.memory()?;
    Some(headroom(
        memory_pressure(),
        SYSTEM.total_memory - memory.used,
    ))
}

fn memory_pressure() -> Option<MemoryPressure> {
    pressure_of(sysctl_u64("kern.memorystatus_vm_pressure_level")?)
}

/// By the numbers of `DISPATCH_MEMORYPRESSURE_NORMAL`, `_WARN` and
/// `_CRITICAL`.
fn pressure_of(level: u64) -> Option<MemoryPressure> {
    match level {
        1 => Some(MemoryPressure::Normal),
        2 => Some(MemoryPressure::Warning),
        4 => Some(MemoryPressure::Critical),
        _ => None,
    }
}

/// What is neither used nor needed by anyone, unless the system calls memory
/// critically short: it compresses, swaps and ends programs to keep some
/// pages free, so these never run out.
fn headroom(pressure: Option<MemoryPressure>, unused: u64) -> u64 {
    if pressure == Some(MemoryPressure::Critical) {
        0
    } else {
        unused
    }
}

/// The load between two readings of every processor's ticks, percent: the
/// machine's, the kernel's part of it, and both by processor. A processor
/// without a tick in between has no reading.
fn cpu_usage(
    previous: &[[u32; CPU_STATE_MAX]],
    current: &[[u32; CPU_STATE_MAX]],
) -> (f32, f32, Vec<Option<f32>>, Vec<Option<f32>>) {
    let mut cores = Vec::with_capacity(current.len());
    let mut kernel = Vec::with_capacity(current.len());
    let (mut all, mut all_busy, mut all_system) = (0u64, 0u64, 0u64);
    let percent = |part: u64, whole: u64| (part as f64 / whole as f64 * 100.) as f32;
    for (now, before) in current.iter().zip(previous) {
        let spent: [u64; CPU_STATE_MAX] =
            std::array::from_fn(|state| u64::from(now[state].wrapping_sub(before[state])));
        let total: u64 = spent.iter().sum();
        if total == 0 {
            cores.push(None);
            kernel.push(None);
            continue;
        }
        let busy = total - spent[CPU_STATE_IDLE];
        // Low-priority ("nice") time is spent in user mode.
        let system = spent[CPU_STATE_SYSTEM];
        cores.push(Some(percent(busy, total)));
        kernel.push(Some(percent(system, total)));
        all += total;
        all_busy += busy;
        all_system += system;
    }
    if all == 0 {
        return (0., 0., cores, kernel);
    }
    (
        percent(all_busy, all),
        percent(all_system, all),
        cores,
        kernel,
    )
}

/// How Activity Monitor divides memory, in bytes: what is neither used nor
/// cached is free.
struct Memory {
    /// "Memory Used". More than the app memory, the wired and the compressed
    /// listed beside it: what the firmware keeps for itself (0.6 of 36 GB on
    /// an M5 Max) is in no page count, but not free either.
    used: u64,
    /// "Cached Files": pages of files, and those their owners marked as
    /// disposable.
    cached: u64,
    wired: u64,
    /// "Compressed", and what it holds: pages swapped out since are in
    /// neither. No process has it.
    compressor: CompressionStore,
}

impl Memory {
    fn of(vm: &VmStatistics64, page: u64, total: u64) -> Self {
        let pages = |count: u32| u64::from(count) * page;
        let cached = pages(vm.external_page_count) + pages(vm.purgeable_count);
        // Pages read ahead of their use count both as free and as a file's.
        let free = pages(vm.free_count.saturating_sub(vm.speculative_count));
        let compressed = pages(vm.compressor_page_count);
        Self {
            used: total.saturating_sub(free).saturating_sub(cached),
            cached,
            wired: pages(vm.wire_count),
            compressor: CompressionStore {
                pid: 0,
                working_set: compressed,
                data: vm.total_uncompressed_pages_in_compressor * page,
                compressed,
            },
        }
    }
}

impl Default for MacSystem {
    fn default() -> Self {
        Self::new()
    }
}

impl SystemSource for MacSystem {
    fn sample(&mut self) -> SystemStats {
        let (cpu, cpu_kernel, cores, core_kernel) = self.cpu_sample();
        let mut stats = SystemStats {
            cpu,
            cpu_kernel,
            cores,
            core_kernel,
            logical_cpus: self.logical_cpus,
            mem_total: self.total_memory,
            uptime_ms: (now_ms() - self.boot_ms).max(0) as u64,
            ..SystemStats::default()
        };
        let memory = self.memory();
        self.compressor = memory.as_ref().map(|memory| memory.compressor);
        if let Some(memory) = memory {
            stats.mem_used = memory.used;
            stats.mem_available = self.total_memory - stats.mem_used;
            stats.cached = memory.cached;
            stats.mem_wired = Some(memory.wired);
        }
        stats.memory_pressure = memory_pressure();
        if let Some(swap) = sysctl::<XswUsage>("vm.swapusage") {
            stats.swap_used = Some(swap.used);
            stats.swap_total = Some(swap.total);
            stats.commit_used = stats.mem_used.saturating_add(swap.used);
            stats.commit_limit = self.total_memory.saturating_add(swap.total);
        }
        stats
    }

    fn logical_cpus(&self) -> u32 {
        self.logical_cpus
    }

    fn precise_idle_fraction(&self) -> Option<f64> {
        // The idle-cycle tracker is Windows-only; the time counters are used.
        None
    }

    fn compression_store(&self) -> Option<CompressionStore> {
        self.compressor
    }

    fn sessions(&mut self) -> Vec<LogonSession> {
        let current = unsafe { geteuid() };
        let uids: Vec<u32> = {
            let uids = self.uids.lock().unwrap_or_else(|e| e.into_inner());
            let mut uids: Vec<u32> = uids.iter().copied().collect();
            uids.sort_unstable();
            uids
        };
        let mut hostname = vec![0u8; 256];
        let domain: Arc<str> = if unsafe { gethostname(hostname.as_mut_ptr().cast(), 256) } == 0 {
            let end = hostname.iter().position(|b| *b == 0).unwrap_or(0);
            String::from_utf8_lossy(&hostname[..end]).into()
        } else {
            "localhost".into()
        };
        uids.into_iter()
            .map(|uid| LogonSession {
                id: processes::session_id(uid),
                user: self
                    .names
                    .entry(uid)
                    .or_insert_with(|| user_name(uid))
                    .clone(),
                domain: domain.clone(),
                current: uid == current,
                disconnected: false,
            })
            .collect()
    }
}

fn user_name(uid: u32) -> Arc<str> {
    // The strings of the entry are put in the buffer.
    let mut buffer = vec![0 as c_char; 4096];
    let mut entry = std::mem::MaybeUninit::<Passwd>::zeroed();
    let mut found = std::ptr::null_mut();
    let asked = unsafe {
        getpwuid_r(
            uid,
            entry.as_mut_ptr(),
            buffer.as_mut_ptr(),
            buffer.len(),
            &mut found,
        )
    };
    if asked == 0 && !found.is_null() {
        let name = unsafe { (*found).name };
        if !name.is_null() {
            return unsafe { CStr::from_ptr(name) }
                .to_string_lossy()
                .into_owned()
                .into();
        }
    }
    format!("uid {uid}").into()
}

/// What the interface asks about one process beyond its row: the account it
/// runs as, which the kernel tells of every process, and whether the rest is
/// told to this one.
pub fn process_details(pid: u32, create_time: ProcessBirthMs) -> ProcessDetails {
    let process = process_identity(pid)
        .filter(|process| !create_time.is_known() || process.birth_ms == create_time.raw());
    ProcessDetails {
        pid,
        accessible: process.as_ref().is_none_or(own_account),
        user: process.map(|process| user_name(process.uid).to_string()),
        ..ProcessDetails::default()
    }
}

fn bytes_per_second(bytes: u64, seconds: f64) -> u64 {
    if seconds > 0. {
        (bytes as f64 / seconds) as u64
    } else {
        0
    }
}

/// An interface that came back, as a VPN's does when it connects again, counts
/// from zero: nothing is known of the time in between.
fn counter_rate(now: u64, before: u64, seconds: f64) -> u64 {
    bytes_per_second(now.saturating_sub(before), seconds)
}

// ---------------------------------------------------------------------------
// Hardware: CPU identity, disks, network adapters and the GPU

pub struct MacHardware {
    cpu: Arc<CpuInfo>,
    memory: Arc<MemoryInfo>,
    /// By the number the registry gave the drive when it was attached.
    disks: HashMap<u64, DiskPrev>,
    nics: HashMap<String, NicPrev>,
    adapters: Adapters,
    sensors: Sensors,
    neural: bool,
    batteries: Batteries,
}

/// The drive reads its sensor for every query, and it warms slowly.
const DISK_TEMPERATURE_EVERY: Duration = Duration::from_secs(10);

/// What the registry tells of a drive itself.
struct Drive {
    /// The number the registry gave it when it was attached.
    attached: u64,
    model: String,
    serial: String,
    size: u64,
    bus: &'static str,
    ssd: Option<bool>,
    removable: bool,
    /// The Mac's own storage, rather than a drive attached to it.
    built_in: bool,
}

impl Drive {
    /// What the history knows the drive by, the same whenever it is attached
    /// and whatever else is. Of drives alike without a serial number, `alike`
    /// were attached before it. The Mac's own keeps the name it always had.
    fn history_id(&self, alike: usize) -> String {
        let (model, size) = (&self.model, self.size);
        if self.built_in || self.serial.is_empty() {
            format!("{alike}:{model}:{size}")
        } else {
            format!("{model}:{size}:{}", self.serial)
        }
    }
}

/// One cumulative counter of a single device or client. A missing reading
/// leaves the baseline alone. A reset starts a new one without a delta.
#[derive(Default)]
struct Counter(Option<(u64, Instant)>);

impl Counter {
    fn advance(&mut self, value: Option<u64>, now: Instant) -> Option<(u64, Duration)> {
        let value = value?;
        if self.0.is_some_and(|(_, at)| now <= at) {
            return None;
        }
        let (before, at) = self.0.replace((value, now))?;
        Some((value.checked_sub(before)?, now.duration_since(at)))
    }

    fn byte_rate(&mut self, value: Option<u64>, now: Instant) -> (Option<u64>, Option<Duration>) {
        match self.advance(value, now) {
            Some((bytes, dt)) => (Some(bytes_per_second(bytes, dt.as_secs_f64())), Some(dt)),
            None if value.is_none() && self.0.is_some() => (None, Some(Duration::ZERO)),
            None => (None, None),
        }
    }
}

/// A drive may publish some counters without the others.
#[derive(Default)]
struct DiskCounters {
    read: Counter,
    written: Counter,
    busy_ns: Counter,
    requests: Counter,
}

impl DiskCounters {
    fn sample(&mut self, driver: IoObject, now: Instant) -> DiskStats {
        let Some(statistics) = dictionary_of(driver, "Statistics") else {
            return self.measure(now, |_| None);
        };
        let stats = self.measure(now, |key| {
            u64::try_from(number(dictionary(statistics, key)?)?).ok()
        });
        release(statistics);
        stats
    }

    fn measure(&mut self, now: Instant, count: impl Fn(&str) -> Option<u64>) -> DiskStats {
        let both = |read, write| count(read)?.checked_add(count(write)?);
        let busy = self
            .busy_ns
            .advance(both("Total Time (Read)", "Total Time (Write)"), now);
        let requests = self
            .requests
            .advance(both("Operations (Read)", "Operations (Write)"), now);
        // A response time needs both counts over the very same interval.
        let response_ms = match (busy, requests) {
            (Some((ns, a)), Some((n, b))) if a == b => Some(if n == 0 {
                0.
            } else {
                (ns as f64 / n as f64 / 1e6) as f32
            }),
            _ => None,
        };
        let (read, read_over) = self.read.byte_rate(count("Bytes (Read)"), now);
        let (write, write_over) = self.written.byte_rate(count("Bytes (Write)"), now);
        DiskStats {
            read,
            read_over,
            write,
            write_over,
            active: busy.map(|(ns, dt)| (ns as f64 / dt.as_nanos() as f64 * 100.).min(100.) as f32),
            response_ms,
            ..Default::default()
        }
    }
}

struct DiskPrev {
    /// Its place in the last list.
    index: u32,
    counters: DiskCounters,
    volume_names: volumes::Names,
    built_in: bool,
    temperature: Option<f32>,
    temperature_warning: Option<f32>,
    /// Whether there is another query during this attachment, and when.
    temperature_due: Option<Instant>,
    /// Only initial refusals count. Once a drive has returned a temperature,
    /// even several transient failures should not permanently hide it.
    refusals: Option<u8>,
}

impl DiskPrev {
    fn new(built_in: bool, now: Instant) -> Self {
        Self {
            index: 0,
            counters: DiskCounters::default(),
            volume_names: volumes::Names::default(),
            built_in,
            temperature: None,
            temperature_warning: None,
            temperature_due: Some(now),
            refusals: Some(0),
        }
    }

    fn read_temperature(
        &mut self,
        now: Instant,
        active: bool,
        query: impl FnOnce(bool) -> Option<(Option<f32>, Option<f32>)>,
    ) {
        if self.temperature_due.is_none_or(|due| now < due) {
            return;
        }
        // Capacity comes from the I/O registry, but SMART can wake a drive.
        // A newly enumerated or idle external drive has no fresh I/O yet.
        self.temperature = None;
        if !self.built_in && !active {
            return;
        }
        let first = self.refusals == Some(0);
        let Some((temperature, warning)) = query(first) else {
            // No NVMe SMART plug-in on first open. A later failure to
            // reopen a known plug-in may be transient.
            self.temperature_due = (!first).then_some(now + DISK_TEMPERATURE_EVERY);
            return;
        };
        if first {
            self.temperature_warning = warning;
        }
        self.temperature = temperature;
        self.temperature_due = Some(now + DISK_TEMPERATURE_EVERY);
        if temperature.is_some() {
            self.refusals = None;
        } else if let Some(count) = &mut self.refusals {
            *count += 1;
            if *count == 3 {
                self.temperature_due = None;
                log::info!(
                    target: "argus_diagnostics",
                    "NVMe temperature unavailable until reattached; disk={}", self.index
                );
            }
        }
    }
}

struct NicPrev {
    counters: Option<((u64, u64), Instant)>,
}

impl MacHardware {
    pub fn new() -> Self {
        let cpu = Arc::new(cpu::cpu_info());
        let memory = Arc::new(MemoryInfo {
            installed: sysctl_u64("hw.memsize").unwrap_or(0),
            ..MemoryInfo::default()
        });
        Self {
            cpu,
            memory,
            disks: HashMap::new(),
            nics: HashMap::new(),
            adapters: Adapters::default(),
            sensors: Sensors::new(),
            neural: neural::present(),
            batteries: Batteries::default(),
        }
    }

    fn disks(&mut self, now: Instant) -> Vec<DiskStats> {
        let drives = drives();
        self.disks
            .retain(|known, _| drives.iter().any(|(_, drive)| drive.attached == *known));
        let mut stats = Vec::with_capacity(drives.len());
        let mut models: HashMap<(String, u64), usize> = HashMap::new();
        let mounted = volumes::mounted();
        for (index, (driver, drive)) in drives.into_iter().enumerate() {
            let alike = models.entry((drive.model.clone(), drive.size)).or_default();
            let history_id = drive.history_id(*alike);
            *alike += 1;
            let previous = self
                .disks
                .entry(drive.attached)
                .or_insert_with(|| DiskPrev::new(drive.built_in, now));
            previous.index = index as u32;
            let disk = previous.counters.sample(driver, now);
            let active = disk.read.is_some_and(|n| n > 0) || disk.write.is_some_and(|n| n > 0);
            previous.read_temperature(now, active, |first| {
                let smart = Smart::open(driver)?;
                Some((
                    smart.celsius(),
                    first.then(|| smart.warning_celsius()).flatten(),
                ))
            });
            let volumes =
                previous
                    .volume_names
                    .on_drive(driver, &mounted, drive.built_in || active);
            release_object(driver);
            let info = Arc::new(DiskInfo {
                index: index as u32,
                history_id,
                model: drive.model,
                size: drive.size,
                bus: drive.bus,
                ssd: drive.ssd,
                removable: drive.removable,
                volumes,
            });
            stats.push(DiskStats {
                info,
                temperature: previous.temperature,
                temperature_warning: previous.temperature_warning,
                ..disk
            });
        }
        stats
    }

    fn gpus(&mut self) -> Vec<GpuStats> {
        let entries = services("IOAccelerator");
        let mut stats = Vec::with_capacity(entries.len());
        for (index, accelerator) in entries.into_iter().enumerate() {
            let properties = dictionary_all(accelerator);
            let model = properties
                .and_then(|properties| dictionary(properties, "model"))
                .and_then(string)
                .unwrap_or_else(|| self.cpu.name.clone());
            let performance =
                properties.and_then(|properties| dictionary(properties, "PerformanceStatistics"));
            let utilization = performance
                .and_then(|performance| dictionary(performance, "Device Utilization %"))
                .and_then(number)
                .map(|value| value.clamp(0, 100) as f32)
                .unwrap_or(0.);
            // The two stages of drawing the driver reports apart.
            let (engines, loads): (Vec<String>, Vec<f32>) = GpuInfo::APPLE_STAGES
                .into_iter()
                .filter_map(|stage| {
                    let load = performance
                        .and_then(|performance| {
                            dictionary(performance, &format!("{stage} Utilization %"))
                        })
                        .and_then(number)?;
                    Some((stage.to_owned(), load.clamp(0, 100) as f32))
                })
                .unzip();
            let in_use = performance
                .and_then(|performance| dictionary(performance, "In use system memory"))
                .and_then(number)
                .and_then(|n| u64::try_from(n).ok());
            if let Some(properties) = properties {
                release(properties);
            }
            release_object(accelerator);
            let info = Arc::new(GpuInfo {
                id: index.to_string(),
                history_id: Some(format!("mac-gpu-{index}")),
                name: model,
                dedicated_total: 0,
                // All of the machine's memory is the graphics cores' too.
                shared_total: self.memory.installed,
                engines,
                ..GpuInfo::default()
            });
            stats.push(GpuStats {
                info,
                util: utilization,
                engines: loads,
                dedicated_used: 0,
                shared_used: in_use.unwrap_or_default(),
                shared_missing: in_use.is_none(),
                ..GpuStats::default()
            });
        }
        stats
    }

    fn nics(&mut self, now: Instant) -> Vec<NicStats> {
        let Some(interfaces) = interfaces() else {
            return Vec::new();
        };
        let mut stats = Vec::new();
        for interface in interfaces {
            if interface.flags & IFF_LOOPBACK != 0 {
                continue;
            }
            if internal_interface(&interface.name) {
                continue;
            }
            let Some(data) = interface.data else {
                continue;
            };
            // macOS lists every potential interface, including dormant
            // Thunderbolt ports and tunnels. An adapter without an address
            // and without traffic has never carried anything; showing it
            // only pads the adapter list.
            let addressed = !interface.ipv4.is_empty()
                || interface
                    .ipv6
                    .iter()
                    .any(|address| !address.starts_with("fe80:"));
            if !addressed && data.counters.0 == 0 && data.counters.1 == 0 {
                continue;
            }
            // Nor is a tunnel without one a VPN's: the system keeps several
            // for its own services, which say no more than a few packets.
            if !addressed && adapters::virtual_interface(&interface.name) {
                continue;
            }
            if self.adapters.unplugged(&interface.name) {
                continue;
            }
            let previous = self
                .nics
                .entry(interface.name.clone())
                .or_insert(NicPrev { counters: None });
            let (rx, tx) = match previous.counters.replace((data.counters, now)) {
                Some(((before_rx, before_tx), at)) => {
                    let dt = now.duration_since(at).as_secs_f64().max(0.001);
                    (
                        counter_rate(data.counters.0, before_rx, dt),
                        counter_rate(data.counters.1, before_tx, dt),
                    )
                }
                None => (0, 0),
            };
            let Adapter { name, kind } = self.adapters.get(&interface.name, now);
            // A guest link can carry host-to-guest traffic without an IP
            // address of its own. It is not one of the tunnels filtered above.
            let kind = if NicInfo::mac_vm_interface(&interface.name) {
                "virtual"
            } else {
                kind
            };
            let speed = adapters::speed(&interface.name, data.baudrate);
            let info = Arc::new(NicInfo {
                id: interface.name.clone(),
                history_guid: interface.name.clone(),
                name,
                description: interface.name,
                kind,
                // The interface reports one rate for both directions.
                link_speed: speed,
                receive_link_speed: speed,
                transmit_link_speed: speed,
                mac: data.mac,
                ipv4: interface.ipv4,
                ipv6: interface.ipv6,
            });
            stats.push(NicStats { info, rx, tx });
        }
        self.nics
            .retain(|name, _| stats.iter().any(|stats| stats.info.id == *name));
        stats
    }
}

/// System interfaces and bridges without a separate adapter view.
fn internal_interface(name: &str) -> bool {
    const INTERNAL: [&str; 8] = ["awdl", "llw", "anpi", "ap", "nan", "bridge", "gif", "stf"];
    INTERNAL.iter().any(|prefix| name.starts_with(prefix))
}

impl Default for MacHardware {
    fn default() -> Self {
        Self::new()
    }
}

impl HardwareSource for MacHardware {
    fn sample(&mut self, _busy_gpus: &[u64]) -> Hardware {
        let now = Instant::now();
        self.sensors.start();
        let mut disks = self.disks(now);
        let nics = self.nics(now);
        let mut gpus = self.gpus();
        let mut readings = self.sensors.finish();
        let mut built_in = disks.iter_mut().filter(|disk| {
            let index = disk.info.index;
            (self.disks.values()).any(|known| known.built_in && known.index == index)
        });
        // The controller asked is that of all the Mac's own storage.
        if let (Some(disk), None) = (built_in.next(), built_in.next()) {
            disk.active = readings.storage.or(disk.active);
        }
        readings.cpu.cores = self
            .cpu
            .threads
            .iter()
            .zip(&readings.core_mhz)
            .map(|(thread, mhz)| CpuCoreSensors {
                core: thread.core,
                processor: thread.processor,
                efficient: thread.efficient,
                clock_mhz: (*mhz > 0).then_some(*mhz as f32),
                ..CpuCoreSensors::default()
            })
            .collect();
        // The chip's graphics cores are the only ones its sensors cover.
        if let [gpu] = gpus.as_mut_slice() {
            gpu.temperature = readings.gpu_celsius;
            gpu.board_power = readings.power.graphics;
            gpu.power_source = gpu.board_power.map(|_| GpuPowerSource::IoReport);
            gpu.clock_mhz = readings.gpu_mhz;
            gpu.clock_max_mhz = readings.gpu_max_mhz;
        }
        // M1 to M3 have the engine, but not all of them count its work.
        self.neural &= readings.counts_neural.unwrap_or(true);
        // One, however many dies have a part of it: programs see one.
        let npus = self.neural.then(|| NpuStats {
            id: "neural-engine".into(),
            name: self.cpu.name.clone(),
            util: readings.neural,
        });
        Hardware {
            npus: npus.into_iter().collect(),
            cpu_mhz: readings.cpu_mhz,
            meter_power_origin: readings.power_origin(),
            core_mhz: readings.core_mhz,
            power: readings.power,
            cpu_sensors: Some(readings.cpu),
            cpu: self.cpu.clone(),
            memory: self.memory.clone(),
            disks,
            nics,
            gpus,
            batteries: self.batteries.sample(now),
            ..Hardware::default()
        }
    }

    fn gpu_node_engine(&self, _luid: u64, _node: u32) -> Option<usize> {
        None
    }

    fn refresh_gpus(&mut self, _unknown: &HashSet<u64>) {}

    fn gpu_adapters(&self) -> GpuAdapters {
        GpuAdapters::default()
    }
}

// ---------------------------------------------------------------------------
// IOKit and CoreFoundation

type CFTypeRef = *const c_void;
type CFStringRef = *const c_void;
type CFDictionaryRef = *const c_void;
type CFArrayRef = *const c_void;
type CFAllocatorRef = *const c_void;
type CFMutableDictionaryRef = *mut c_void;
type IoObject = u32;

const UTF8: u32 = 0x0800_0100;
/// `kCFNumberSInt64Type`. The type of a number is a `CFIndex`, not an `int`.
const SINT64: isize = 4;

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFStringCreateWithCString(
        allocator: CFAllocatorRef,
        text: *const c_char,
        encoding: u32,
    ) -> CFStringRef;
    fn CFStringGetCString(
        string: CFStringRef,
        buffer: *mut c_char,
        size: isize,
        encoding: u32,
    ) -> u8;
    fn CFStringGetLength(string: CFStringRef) -> isize;
    fn CFStringGetTypeID() -> usize;
    fn CFBooleanGetTypeID() -> usize;
    fn CFBooleanGetValue(value: CFTypeRef) -> u8;
    fn CFNumberGetTypeID() -> usize;
    fn CFGetTypeID(value: CFTypeRef) -> usize;
    fn CFNumberGetValue(number: CFTypeRef, kind: isize, value: *mut c_void) -> u8;
    fn CFDictionaryGetTypeID() -> usize;
    fn CFDictionaryGetValue(dictionary: CFDictionaryRef, key: *const c_void) -> CFTypeRef;
    fn CFArrayGetTypeID() -> usize;
    fn CFArrayGetCount(array: CFArrayRef) -> isize;
    fn CFArrayGetValueAtIndex(array: CFArrayRef, index: isize) -> CFTypeRef;
    fn CFDataGetTypeID() -> usize;
    fn CFDataGetLength(data: CFTypeRef) -> isize;
    fn CFDataGetBytePtr(data: CFTypeRef) -> *const u8;
    fn CFRelease(value: CFTypeRef);
}

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IOServiceMatching(name: *const c_char) -> CFMutableDictionaryRef;
    fn IOServiceGetMatchingServices(
        main_port: u32,
        matching: CFMutableDictionaryRef,
        existing: *mut IoObject,
    ) -> c_int;
    fn IOIteratorNext(iterator: IoObject) -> IoObject;
    fn IOObjectRelease(object: IoObject) -> c_int;
    fn IOObjectConformsTo(object: IoObject, class_name: *const c_char) -> c_int;
    fn IORegistryEntryCreateCFProperties(
        entry: IoObject,
        properties: *mut CFMutableDictionaryRef,
        allocator: CFAllocatorRef,
        options: u32,
    ) -> c_int;
    fn IORegistryEntryCreateCFProperty(
        entry: IoObject,
        key: CFStringRef,
        allocator: CFAllocatorRef,
        options: u32,
    ) -> CFTypeRef;
    fn IORegistryEntryGetParentEntry(
        entry: IoObject,
        plane: *const c_char,
        parent: *mut IoObject,
    ) -> c_int;
    fn IORegistryEntryGetName(entry: IoObject, name: *mut c_char) -> c_int;
    fn IORegistryEntryGetRegistryEntryID(entry: IoObject, id: *mut u64) -> c_int;
    fn IORegistryEntryGetChildIterator(
        entry: IoObject,
        plane: *const c_char,
        iterator: *mut IoObject,
    ) -> c_int;
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGWindowListCopyWindowInfo(option: u32, relative_to_window: u32) -> CFArrayRef;
}

fn cf_string(text: &str) -> CFStringRef {
    let text = c_string(text);
    unsafe { CFStringCreateWithCString(std::ptr::null(), text.as_ptr(), UTF8) }
}

fn release(value: CFTypeRef) {
    if !value.is_null() {
        unsafe { CFRelease(value) };
    }
}

fn release_object(object: IoObject) {
    if object != 0 {
        unsafe { IOObjectRelease(object) };
    }
}

fn services(class: &str) -> Vec<IoObject> {
    let class = c_string(class);
    let matching = unsafe { IOServiceMatching(class.as_ptr()) };
    if matching.is_null() {
        return Vec::new();
    }
    let mut iterator: IoObject = 0;
    if unsafe { IOServiceGetMatchingServices(0, matching, &mut iterator) } != 0 {
        return Vec::new();
    }
    iterate(iterator)
}

/// The iterator's entries, each to be released when done; releases the
/// iterator.
fn iterate(iterator: IoObject) -> Vec<IoObject> {
    let mut entries = Vec::new();
    loop {
        let entry = unsafe { IOIteratorNext(iterator) };
        if entry == 0 {
            break;
        }
        entries.push(entry);
    }
    release_object(iterator);
    entries
}

/// The entry's properties, retained; release them when done.
fn dictionary_all(entry: IoObject) -> Option<CFMutableDictionaryRef> {
    let mut dictionary: CFMutableDictionaryRef = std::ptr::null_mut();
    let kr =
        unsafe { IORegistryEntryCreateCFProperties(entry, &mut dictionary, std::ptr::null(), 0) };
    (kr == 0 && !dictionary.is_null()).then_some(dictionary)
}

/// A property of the entry, retained; release it when done.
fn property(entry: IoObject, name: &str) -> CFTypeRef {
    let key = cf_string(name);
    if key.is_null() {
        return std::ptr::null();
    }
    let value = unsafe { IORegistryEntryCreateCFProperty(entry, key, std::ptr::null(), 0) };
    release(key);
    value
}

/// A property of the entry that is a dictionary, retained.
fn dictionary_of(entry: IoObject, name: &str) -> Option<CFTypeRef> {
    let value = property(entry, name);
    if is_dictionary(value) {
        return Some(value);
    }
    release(value);
    None
}

fn is_dictionary(value: CFTypeRef) -> bool {
    !value.is_null() && unsafe { CFGetTypeID(value) == CFDictionaryGetTypeID() }
}

/// The dictionary's value for a key; none of what is no dictionary. Drivers
/// are free to publish something else under a known name.
fn dictionary(dictionary: CFDictionaryRef, name: &str) -> Option<CFTypeRef> {
    if !is_dictionary(dictionary) {
        return None;
    }
    let key = cf_string(name);
    if key.is_null() {
        return None;
    }
    let value = unsafe { CFDictionaryGetValue(dictionary, key) };
    release(key);
    (!value.is_null()).then_some(value)
}

fn string(value: CFTypeRef) -> Option<String> {
    if value.is_null() || unsafe { CFGetTypeID(value) } != unsafe { CFStringGetTypeID() } {
        return None;
    }
    let length = unsafe { CFStringGetLength(value) }.clamp(0, MAX_STRING as isize);
    let mut buffer = vec![0u8; length as usize * 4 + 1];
    let ok = unsafe {
        CFStringGetCString(
            value,
            buffer.as_mut_ptr().cast(),
            buffer.len() as isize,
            UTF8,
        )
    };
    if ok == 0 {
        return None;
    }
    let end = buffer.iter().position(|b| *b == 0).unwrap_or(buffer.len());
    String::from_utf8(buffer[..end].to_vec()).ok()
}

fn number(value: CFTypeRef) -> Option<i64> {
    if value.is_null() || unsafe { CFGetTypeID(value) } != unsafe { CFNumberGetTypeID() } {
        return None;
    }
    let mut result = 0i64;
    let ok = unsafe { CFNumberGetValue(value, SINT64, (&raw mut result).cast()) };
    (ok != 0).then_some(result)
}

fn boolean(value: CFTypeRef) -> Option<bool> {
    if value.is_null() || unsafe { CFGetTypeID(value) } != unsafe { CFBooleanGetTypeID() } {
        return None;
    }
    Some(unsafe { CFBooleanGetValue(value) } != 0)
}

fn property_number(entry: IoObject, name: &str) -> Option<i64> {
    let value = property(entry, name);
    if value.is_null() {
        return None;
    }
    let result = number(value);
    release(value);
    result
}

/// The bytes of a property of the device tree.
fn property_data(entry: IoObject, name: &str) -> Option<Vec<u8>> {
    let value = property(entry, name);
    if value.is_null() {
        return None;
    }
    let data = (unsafe { CFGetTypeID(value) == CFDataGetTypeID() }).then(|| {
        let length = usize::try_from(unsafe { CFDataGetLength(value) }).unwrap_or(0);
        let bytes = unsafe { CFDataGetBytePtr(value) };
        if bytes.is_null() {
            Vec::new()
        } else {
            unsafe { std::slice::from_raw_parts(bytes, length) }.to_vec()
        }
    });
    release(value);
    data
}

fn property_boolean(entry: IoObject, name: &str) -> Option<bool> {
    let value = property(entry, name);
    if value.is_null() {
        return None;
    }
    let result = boolean(value);
    release(value);
    result
}

fn property_string(entry: IoObject, name: &str) -> Option<String> {
    let value = property(entry, name);
    if value.is_null() {
        return None;
    }
    let result = string(value);
    release(value);
    result
}

fn registry_name(entry: IoObject) -> Option<String> {
    let mut buffer = [0u8; MAX_STRING];
    let kr = unsafe { IORegistryEntryGetName(entry, buffer.as_mut_ptr().cast()) };
    (kr == 0).then(|| c_array(&buffer)).flatten()
}

/// The drives in the order they are listed and counted in: the Mac's own
/// first, then as they were attached, so that one more or less leaves the
/// others where they are. Each driver is to be released when done.
fn drives() -> Vec<(IoObject, Drive)> {
    let mut drives = Vec::new();
    for driver in services("IOBlockStorageDriver") {
        match drive(driver) {
            Some(drive) => drives.push((driver, drive)),
            None => release_object(driver),
        }
    }
    drives.sort_by_key(|(_, drive)| (!drive.built_in, drive.attached));
    drives
}

/// Whether a drive is an attached disk image, by the controller it hangs
/// from: that of the system's own images, or the older one `hdiutil` and RAM
/// disks still use. What an image says of itself depends on who attached it.
fn is_image(driver: IoObject) -> bool {
    const CONTROLLERS: [&str; 2] = ["AppleDiskImagesController", "IOHDIXController"];
    let controllers = CONTROLLERS.map(c_string);
    let plane = c_string("IOService");
    let mut entry = driver;
    let mut found = false;
    while !found {
        let mut parent: IoObject = 0;
        let up = unsafe { IORegistryEntryGetParentEntry(entry, plane.as_ptr(), &mut parent) };
        if entry != driver {
            release_object(entry);
        }
        if up != 0 {
            return false;
        }
        entry = parent;
        found = controllers
            .iter()
            .any(|class| unsafe { IOObjectConformsTo(entry, class.as_ptr()) } != 0);
    }
    release_object(entry);
    true
}

/// Mounted disk images (DMGs) are not physical disks: the task manager lists
/// the hardware, so those drivers are skipped.
fn drive(driver: IoObject) -> Option<Drive> {
    if is_image(driver) {
        return None;
    }
    let plane = c_string("IOService");
    let mut model = String::new();
    let mut serial = String::new();
    let mut bus = "other";
    let mut built_in = false;
    let mut image = false;
    let mut ssd = None;
    let mut parent: IoObject = 0;
    if unsafe { IORegistryEntryGetParentEntry(driver, plane.as_ptr(), &mut parent) } == 0 {
        if let Some(characteristics) = dictionary_of(parent, "Device Characteristics") {
            model = dictionary(characteristics, "Product Name")
                .and_then(string)
                .unwrap_or_default();
            serial = dictionary(characteristics, "Serial Number")
                .and_then(string)
                .map(|serial| serial.trim().to_owned())
                .unwrap_or_default();
            ssd = dictionary(characteristics, "Medium Type")
                .and_then(string)
                .map(|medium| medium.eq_ignore_ascii_case("Solid State"));
            release(characteristics);
        }
        if let Some(protocol) = dictionary_of(parent, "Protocol Characteristics") {
            if let Some(interconnect) =
                dictionary(protocol, "Physical Interconnect").and_then(string)
            {
                built_in = interconnect == "Apple Fabric";
                bus = match interconnect.as_str() {
                    "Apple Fabric" | "PCI" | "NVMe" => "nvme",
                    "USB" => "usb",
                    "SATA" => "sata",
                    name if name.eq_ignore_ascii_case("iSCSI") => "iscsi",
                    _ => "other",
                };
            }
            image = dictionary(protocol, "Physical Interconnect Location")
                .and_then(string)
                .is_some_and(|location| matches!(location.as_str(), "File" | "RAM"));
            release(protocol);
        }
        release_object(parent);
    }
    if model.is_empty() {
        model = property_string(driver, "IOClass").unwrap_or_else(|| "Disk".into());
    }
    let mut size = 0u64;
    let mut removable = false;
    let mut iterator: IoObject = 0;
    if unsafe { IORegistryEntryGetChildIterator(driver, plane.as_ptr(), &mut iterator) } == 0 {
        loop {
            let child = unsafe { IOIteratorNext(iterator) };
            if child == 0 {
                break;
            }
            let media = c_string("IOMedia");
            let is_media = unsafe { IOObjectConformsTo(child, media.as_ptr()) } != 0;
            if is_media && property_boolean(child, "Whole").unwrap_or(false) {
                size = property_number(child, "Size").unwrap_or(0).max(0) as u64;
                removable = property_boolean(child, "Removable").unwrap_or(false)
                    || property_boolean(child, "Ejectable").unwrap_or(false);
            }
            release_object(child);
            if size > 0 {
                break;
            }
        }
        release_object(iterator);
    }
    // A card reader or an optical drive without a medium holds nothing to list.
    if image || size == 0 {
        return None;
    }
    let mut attached = 0;
    unsafe { IORegistryEntryGetRegistryEntryID(driver, &mut attached) };
    Some(Drive {
        attached,
        model,
        serial,
        size,
        bus,
        ssd,
        removable,
        built_in,
    })
}

/// The processes with a window of their own, as the window server lists them:
/// one on screen, or one that is minimized, hidden or on another desktop of a
/// program the Dock shows. Programs without an icon there keep windows nobody
/// ever sees, which the list cannot tell from a hidden one.
fn app_window_pids() -> HashSet<u32> {
    const ON_SCREEN_ONLY: u32 = 1;
    const EXCLUDE_DESKTOP_ELEMENTS: u32 = 1 << 4;
    let mut pids = window_owners(ON_SCREEN_ONLY | EXCLUDE_DESKTOP_ELEMENTS);
    let away: Vec<u32> = window_owners(EXCLUDE_DESKTOP_ELEMENTS)
        .difference(&pids)
        .copied()
        .collect();
    pids.extend(
        away.into_iter()
            .filter(|pid| crate::mac_programs::in_dock(*pid)),
    );
    pids
}

/// The owners of the normal windows among those `option` asks for.
fn window_owners(option: u32) -> HashSet<u32> {
    let array = unsafe { CGWindowListCopyWindowInfo(option, 0) };
    if array.is_null() {
        return HashSet::new();
    }
    let count = unsafe { CFArrayGetCount(array) };
    let mut pids = HashSet::new();
    for index in 0..count {
        let window = unsafe { CFArrayGetValueAtIndex(array, index) };
        if window.is_null() {
            continue;
        }
        if dictionary(window, "kCGWindowLayer")
            .and_then(number)
            .unwrap_or(1)
            != 0
        {
            continue;
        }
        if let Some(pid) = dictionary(window, "kCGWindowOwnerPID").and_then(number)
            && let Ok(pid) = u32::try_from(pid)
        {
            pids.insert(pid);
        }
    }
    release(array);
    pids
}

// ---------------------------------------------------------------------------
// Network interfaces

struct InterfaceData {
    counters: (u64, u64),
    baudrate: u32,
    mac: Option<String>,
}

struct Interface {
    name: String,
    flags: u32,
    data: Option<InterfaceData>,
    ipv4: Vec<String>,
    ipv6: Vec<String>,
}

/// The bytes the interface at `index` received and sent, as `struct ifmibdata`
/// counts them in 64 bits.
///
/// `NET_RT_IFLIST2` has counters of 64 bits too, but to a program without an
/// entitlement of Apple's it tells only their lower half: they still start
/// again at 4 GiB.
fn interface_bytes(index: u16) -> Option<(u64, u64)> {
    const CTL_NET: c_int = 4;
    const PF_LINK: c_int = 18;
    const NETLINK_GENERIC: c_int = 0;
    const IFMIB_IFDATA: c_int = 2;
    const IFDATA_GENERAL: c_int = 1;
    let answer = crate::mac_proc::entries(&mut [
        CTL_NET,
        PF_LINK,
        NETLINK_GENERIC,
        IFMIB_IFDATA,
        index.into(),
        IFDATA_GENERAL,
    ]);
    let counter = |at: usize| Some(u64::from_ne_bytes(*answer.get(at..)?.first_chunk()?));
    Some((counter(116)?, counter(124)?))
}

fn interfaces() -> Option<Vec<Interface>> {
    let mut head: *mut IfAddrs = std::ptr::null_mut();
    if unsafe { getifaddrs(&mut head) } != 0 || head.is_null() {
        return None;
    }
    let mut by_name: HashMap<String, Interface> = HashMap::new();
    let mut current = head;
    while !current.is_null() {
        let entry = unsafe { &*current };
        if !entry.name.is_null() {
            let name = unsafe { CStr::from_ptr(entry.name) }
                .to_string_lossy()
                .into_owned();
            let interface = by_name.entry(name.clone()).or_insert_with(|| Interface {
                name,
                flags: entry.flags,
                data: None,
                ipv4: Vec::new(),
                ipv6: Vec::new(),
            });
            interface.flags |= entry.flags;
            if !entry.addr.is_null() {
                let address = unsafe { &*entry.addr.cast::<SockAddr>() };
                match i32::from(address.family) {
                    AF_INET => {
                        let address = unsafe { *entry.addr.cast::<SockAddrIn>() };
                        push_unique(
                            &mut interface.ipv4,
                            std::net::Ipv4Addr::from(address.addr).to_string(),
                        );
                    }
                    AF_INET6 => {
                        let address = unsafe { *entry.addr.cast::<SockAddrIn6>() };
                        push_unique(
                            &mut interface.ipv6,
                            std::net::Ipv6Addr::from(address.addr).to_string(),
                        );
                    }
                    AF_LINK => {
                        let link = unsafe { *entry.addr.cast::<SockAddrDl>() };
                        let mac = link_address(unsafe {
                            std::slice::from_raw_parts(entry.addr.cast(), link.len.into())
                        });
                        // macOS redacts hardware addresses from user space
                        // (all zeros with the locally administered bit); an
                        // empty field is honest, that placeholder is not.
                        let mac = mac.filter(|mac| mac != "02:00:00:00:00:00");
                        if !entry.data.is_null() {
                            let counters = unsafe { &*entry.data.cast::<IfData>() };
                            // Never those of `counters` instead: the rate
                            // is the difference of two of the same kind.
                            interface.data =
                                interface_bytes(link.index).map(|bytes| InterfaceData {
                                    counters: bytes,
                                    baudrate: counters.baudrate,
                                    mac,
                                });
                        }
                    }
                    _ => {}
                }
            }
        }
        current = entry.next;
    }
    unsafe { freeifaddrs(head) };
    let mut interfaces: Vec<Interface> = by_name.into_values().collect();
    interfaces.sort_by(|a, b| a.name.cmp(&b.name));
    Some(interfaces)
}

fn push_unique(list: &mut Vec<String>, value: String) {
    if !list.contains(&value) {
        list.push(value);
    }
}

// ---------------------------------------------------------------------------
// The collector made of these sources

/// The macOS collector: the sources above, in the order the collector holds
/// them. Defined here rather than in `collector` so that the two modules do
/// not depend on each other.
pub use gpu::MacGpuSource;
pub use processes::MacProcesses;

pub type Collector =
    crate::collector::CollectorWith<MacSystem, MacProcesses, MacGpuSource, MacHardware>;

impl Collector {
    /// Creates the collector and takes a priming sample, so the first
    /// snapshot already has meaningful rates.
    pub fn new(meta: Arc<MetaStore>) -> Self {
        Self::with_signatures(meta, None)
    }

    /// The app supplies a store. Standalone collectors do not read executables.
    pub fn with_signatures(
        meta: Arc<MetaStore>,
        store: Option<Arc<crate::SignatureStore>>,
    ) -> Self {
        let system = MacSystem::new();
        let mut processes = MacProcesses::new(meta, system.uids.clone());
        processes.signatures = store;
        processes.prefetch(system.logical_cpus());
        processes.sample(system.logical_cpus(), None);
        let hardware = MacHardware::new();
        let mut collector =
            Self::with_sources(system, processes, hardware, Some(MacGpuSource::new()));
        let _ = collector.sample();
        collector
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn a_mac_address_is_found_behind_a_name_of_any_length() {
        let address = |name: &str, mac: &[u8]| {
            let length = (8 + name.len() + mac.len()).max(20) as u8;
            let mut bytes = vec![length, 18, 4, 0, 6, name.len() as u8, mac.len() as u8, 0];
            bytes.extend(name.bytes());
            bytes.extend(mac);
            bytes.resize(length.into(), 0);
            link_address(&bytes)
        };
        let mac = [0x02, 0xab, 3, 4, 5, 6];
        for name in ["en0", "bridge0", "vmenet10", "a-name-of-16-char"] {
            assert_eq!(address(name, &mac).as_deref(), Some("02:AB:03:04:05:06"));
        }
        assert_eq!(address("lo0", &[]), None);
        assert_eq!(link_address(&[20, 18, 0, 0, 0, 200, 6, 0]), None);
        assert_eq!(link_address(&[]), None);
    }

    #[test]
    fn guest_links_remain_visible_separately_from_the_bridge() {
        for name in ["awdl0", "bridge102", "gif0", "stf0"] {
            assert!(internal_interface(name), "{name}");
        }
        for name in ["vmenet0", "vmenet3", "vmnet1", "vboxnet0"] {
            assert!(!internal_interface(name), "{name}");
            assert!(!adapters::virtual_interface(name), "{name}");
            assert!(NicInfo::mac_vm_interface(name), "{name}");
        }
        for name in ["en0", "en1", "ppp0", "utun4"] {
            assert!(!internal_interface(name), "{name}");
            assert!(!NicInfo::mac_vm_interface(name), "{name}");
        }
    }

    #[test]
    fn a_drive_keeps_its_history_whatever_else_is_attached() {
        let drive = |built_in, serial: &str| Drive {
            attached: 1,
            model: "Model".into(),
            serial: serial.into(),
            size: 5,
            bus: "usb",
            ssd: None,
            removable: false,
            built_in,
        };
        assert_eq!(drive(true, "S1").history_id(0), "0:Model:5");
        assert_eq!(drive(false, "S1").history_id(0), "Model:5:S1");
        assert_eq!(drive(false, "S1").history_id(1), "Model:5:S1");
        assert_eq!(drive(false, "").history_id(1), "1:Model:5");
    }

    /// Both of the system's tools attach images, each through a driver of its
    /// own. None is listed, and no drive is taken for one.
    #[test]
    #[ignore = "attaches disk images"]
    fn disk_images_are_told_by_their_controller() {
        use std::process::Command;
        let images = || {
            let drivers = services("IOBlockStorageDriver");
            let count = drivers.iter().filter(|one| is_image(**one)).count();
            drivers.into_iter().for_each(release_object);
            count
        };
        let listed = || {
            let drives = drives();
            drives
                .iter()
                .for_each(|(driver, _)| release_object(*driver));
            drives.len()
        };
        let run = |tool: &str, arguments: &[&str]| {
            let output = Command::new(tool).args(arguments).output().unwrap();
            assert!(output.status.success(), "{tool} {arguments:?}: {output:?}");
            String::from_utf8(output.stdout).unwrap()
        };
        let file = std::env::temp_dir().join(format!("argus-image-{}.dmg", std::process::id()));
        let path = file.to_str().unwrap();
        run(
            "hdiutil",
            &["create", "-size", "2m", "-layout", "NONE", path],
        );
        let before = (images(), listed());
        assert!(before.1 > 0, "this Mac's own drive");
        for (tool, arguments) in [
            ("hdiutil", &["attach", "-nomount", path][..]),
            ("diskutil", &["image", "attach", "--noMount", path][..]),
        ] {
            let printed = run(tool, arguments);
            let disk = printed
                .split_whitespace()
                .find(|word| word.starts_with("/dev/disk"))
                .unwrap();
            let attached = (images(), listed());
            run("hdiutil", &["detach", disk]);
            assert_eq!(attached, (before.0 + 1, before.1), "{tool}");
        }
        std::fs::remove_file(file).unwrap();
    }

    #[test]
    fn an_external_drive_waits_for_io_and_stops_after_three_refusals() {
        let now = Instant::now();
        let mut disk = DiskPrev::new(false, now);
        disk.read_temperature(now, false, |_| panic!("idle"));
        for i in 0..3 {
            let at = now + DISK_TEMPERATURE_EVERY * i;
            disk.read_temperature(at, true, |first| {
                assert_eq!(first, i == 0);
                Some((None, first.then_some(75.)))
            });
            disk.read_temperature(at, true, |_| panic!("too soon"));
        }
        disk.read_temperature(now + DISK_TEMPERATURE_EVERY * 4, true, |_| {
            panic!("stopped")
        });
        assert_eq!(disk.temperature_warning, Some(75.));
        assert_eq!(disk.temperature, None);
        let mut reattached = DiskPrev::new(false, now);
        reattached.read_temperature(now, true, |_| Some((Some(43.), None)));
        assert_eq!(reattached.temperature, Some(43.));
        reattached.read_temperature(now + DISK_TEMPERATURE_EVERY, false, |_| panic!("idle"));
        assert_eq!(reattached.temperature, None);
    }

    #[test]
    fn known_temperature_sensors_recover_after_transient_failures() {
        let now = Instant::now();
        let mut disk = DiskPrev::new(true, now);
        for (i, reading) in [Some(44.), None, None, None, None, Some(46.)]
            .into_iter()
            .enumerate()
        {
            disk.read_temperature(now + DISK_TEMPERATURE_EVERY * i as u32, false, |_| {
                Some((reading, None))
            });
            assert_eq!(disk.temperature, reading);
        }
    }

    #[test]
    fn a_request_is_timed_on_the_average_of_those_since() {
        let mut disk = DiskCounters::default();
        let start = Instant::now();
        let mut sample = |t, busy_ns, requests| {
            disk.measure(start + Duration::from_secs(t), |name| match name {
                "Total Time (Read)" => Some(busy_ns),
                "Operations (Read)" => requests,
                _ => Some(0),
            })
        };
        assert_eq!(sample(0, 7_000_000, Some(40)).response_ms, None);
        assert_eq!(sample(1, 19_000_000, Some(44)).response_ms, Some(3.));
        assert_eq!(sample(2, 19_000_000, Some(44)).response_ms, Some(0.));
        assert_eq!(sample(3, 20_000_000, None).response_ms, None);
        assert_eq!(sample(4, 21_000_000, Some(46)).response_ms, None);
        assert_eq!(sample(5, 1_000_000, Some(2)).response_ms, None);
        assert_eq!(sample(6, 7_000_000, Some(5)).response_ms, Some(2.));
    }

    #[test]
    fn missing_disk_counters_never_turn_lifetime_bytes_into_a_rate() {
        let mut disk = DiskCounters::default();
        let start = Instant::now();
        let mut sample = |t, bytes| {
            disk.measure(start + Duration::from_secs(t), |name| match name {
                "Bytes (Write)" => bytes,
                "Bytes (Read)" => Some(t * 300),
                _ => None,
            })
        };
        let first = sample(0, Some(1_000_000_000));
        assert_eq!((first.write, first.write_over), (None, None));
        let partial = sample(1, None);
        assert_eq!((partial.read, partial.write), (Some(300), None));
        let second = Some(Duration::from_secs(1));
        assert_eq!(
            (partial.read_over, partial.write_over),
            (second, Some(Duration::ZERO))
        );
        let recovered = sample(2, Some(1_000_002_000));
        assert_eq!(recovered.write, Some(1_000));
        assert_eq!(
            (recovered.read_over, recovered.write_over),
            (second, Some(Duration::from_secs(2)))
        );
        assert_eq!(sample(3, Some(1_000_002_000)).write, Some(0));
        let reset = sample(4, Some(0));
        assert_eq!((reset.write, reset.write_over), (None, None));
        assert_eq!(sample(5, Some(12)).write, Some(12));
    }

    #[test]
    fn the_right_to_the_host_port_goes_with_the_source() {
        unsafe extern "C" {
            fn mach_port_get_refs(task: u32, name: u32, right: u32, refs: *mut u32) -> c_int;
        }
        const ROUNDS: u32 = 100;
        let first = MacSystem::new();
        let rights = || {
            let mut rights = 0;
            unsafe { mach_port_get_refs(mach_task_self_, first.host, 0, &mut rights) };
            rights
        };
        let before = rights();
        assert!(before > 0);
        for _ in 0..ROUNDS {
            drop(MacSystem::new());
        }
        // Other tests take some too while they run, but far fewer.
        assert!(rights() < before + ROUNDS / 2);
    }

    #[test]
    fn ffi_structs_match_the_sdk_layouts() {
        // Probed against the SDK headers on macOS; a changed layout fails
        // here rather than reading another field's bytes.
        assert_eq!(std::mem::size_of::<VmStatistics64>(), 416);
        assert_eq!(std::mem::size_of::<IfAddrs>(), 56);
        assert_eq!(std::mem::size_of::<IfData>(), 96);
        assert_eq!(std::mem::size_of::<XswUsage>(), 32);
        assert_eq!(std::mem::offset_of!(VmStatistics64, purgeable_count), 88);
        assert_eq!(
            std::mem::offset_of!(VmStatistics64, compressor_page_count),
            128
        );
        assert_eq!(
            std::mem::offset_of!(VmStatistics64, total_uncompressed_pages_in_compressor),
            144
        );
        assert_eq!(std::mem::offset_of!(IfData, ibytes), 40);
        assert_eq!(std::mem::offset_of!(IfData, obytes), 44);
    }

    #[test]
    fn mach_ticks_convert_to_nanoseconds() {
        // Apple silicon's timebase is 125/3: 24 MHz ticks.
        let timebase = Timebase {
            numer: 125,
            denom: 3,
        };
        assert_eq!(timebase.nanos(24_000_000), 1_000_000_000);
    }

    #[test]
    fn an_interface_that_counts_from_zero_again_has_no_rate() {
        assert_eq!(counter_rate(1000, 500, 1.0), 500);
        assert_eq!(counter_rate(5 << 32, (5 << 32) - 400, 2.0), 200);
        assert_eq!(counter_rate(100, 500_000_000, 1.0), 0);
        assert_eq!(counter_rate(100, 100, 0.0), 0);
    }

    #[test]
    fn interface_bytes_are_whole_past_4_gib() {
        // What comes with macOS may read them whole.
        let netstat = std::process::Command::new("/usr/sbin/netstat")
            .args(["-ibn"])
            .output()
            .unwrap();
        let netstat = String::from_utf8(netstat.stdout).unwrap();
        let mut compared = 0;
        for line in netstat.lines() {
            let columns: Vec<&str> = line.split_whitespace().collect();
            let Some(index) = columns
                .get(2)
                .and_then(|network| network.strip_prefix("<Link#")?.strip_suffix('>'))
            else {
                continue;
            };
            // An interface without an address has a column less, so from the
            // end: bytes received, packets and errors sent, bytes sent,
            // collisions.
            let from_end = |n: usize| columns[columns.len() - n].parse::<u64>().unwrap();
            let Some((received, sent)) = interface_bytes(index.parse().unwrap()) else {
                panic!("{line}");
            };
            for (here, there) in [(received, from_end(5)), (sent, from_end(2))] {
                // Read a moment later.
                assert!((there..there + (1 << 30)).contains(&here), "{here}: {line}");
            }
            compared += 1;
        }
        assert!(compared > 0, "{netstat}");
        assert_eq!(interface_bytes(u16::MAX), None);
    }

    #[test]
    fn the_kernels_load_is_a_part_of_the_machines() {
        // User, system, idle and nice ticks of three processors, the last of
        // which was parked; the first wrapped around.
        let before = [[u32::MAX - 9, 0, 0, 0], [100, 100, 100, 100], [7, 7, 7, 7]];
        let now = [[20, 10, 60, 0], [110, 130, 150, 110], [7, 7, 7, 7]];
        let (cpu, kernel, cores, core_kernel) = cpu_usage(&before, &now);
        assert_eq!(cores, [Some(40.), Some(50.), None]);
        assert_eq!(core_kernel, [Some(10.), Some(30.), None]);
        assert_eq!((cpu, kernel), (45., 20.));
        assert_eq!(cpu_usage(&now, &now).0, 0.);
    }

    #[test]
    fn memory_is_divided_as_activity_monitor_does() {
        // 100 pages: 25 free, 5 of them read ahead, 30 of files, 10 an app
        // would give up, and 8 that hold 20 more.
        let vm = VmStatistics64 {
            free_count: 25,
            speculative_count: 5,
            external_page_count: 30,
            purgeable_count: 10,
            wire_count: 12,
            compressor_page_count: 8,
            total_uncompressed_pages_in_compressor: 20,
            ..Default::default()
        };
        let memory = Memory::of(&vm, 4096, 100 * 4096);
        assert_eq!((memory.used, memory.cached), (40 * 4096, 40 * 4096));
        assert_eq!(memory.wired, 12 * 4096);
        let compressed = memory.compressor.memory(None);
        assert_eq!(
            (compressed.resident, compressed.stored),
            (8 * 4096, 20 * 4096)
        );
    }

    #[test]
    fn nothing_is_available_while_the_system_calls_memory_critically_short() {
        assert_eq!(headroom(pressure_of(1), 5 << 30), 5 << 30);
        assert_eq!(headroom(pressure_of(2), 5 << 30), 5 << 30);
        assert_eq!(headroom(pressure_of(4), 5 << 30), 0);
        assert_eq!(pressure_of(0), None);
        assert!(memory_pressure().is_some());
        assert_eq!(headroom(None, 5 << 30), 5 << 30);
        // The level is there to be read, and the rest is of this machine.
        assert!(matches!(
            sysctl_u64("kern.memorystatus_vm_pressure_level"),
            Some(1 | 2 | 4)
        ));
        assert!(available_memory().unwrap() < sysctl_u64("hw.memsize").unwrap());
    }

    #[test]
    fn the_system_sample_reports_memory_and_uptime() {
        let mut system = MacSystem::new();
        let stats = system.sample();
        assert!(stats.mem_total > 0);
        assert!(stats.mem_used <= stats.mem_total);
        assert!(
            stats
                .mem_wired
                .is_some_and(|wired| wired <= stats.mem_total)
        );
        assert_eq!(stats.swap_used.is_some(), stats.swap_total.is_some());
        if let (Some(used), Some(total)) = (stats.swap_used, stats.swap_total) {
            assert!(used <= total);
            assert_eq!(stats.commit_used, stats.mem_used + used);
            assert_eq!(stats.commit_limit, stats.mem_total + total);
        }
        assert!(system.compression_store().unwrap().working_set <= stats.mem_used);
        assert!(stats.logical_cpus > 0);
        assert!(stats.uptime_ms > 0);
        // The second interval has a CPU baseline.
        let stats = system.sample();
        assert_eq!(stats.cores.len(), stats.logical_cpus as usize);
    }

    #[test]
    fn a_live_sample_reports_processes_and_devices() {
        let uids = Arc::new(Mutex::new(HashSet::new()));
        let mut processes = MacProcesses::new(MetaStore::inactive(), uids);
        let first = processes.sample(4, None);
        assert!(first.len() > 10, "{} processes", first.len());
        assert!(first.iter().all(|row| !row.name.is_empty()));
        std::thread::sleep(Duration::from_millis(300));
        let second = processes.sample(4, None);
        // Every process has consumed CPU time since boot.
        assert!(
            second
                .iter()
                .any(|row| row.cpu_time > 0 && row.working_set > 0)
        );

        let mut hardware = MacHardware::new();
        let sampled = hardware.sample(&[]);
        assert!(!sampled.cpu.name.is_empty());
        assert!(!sampled.disks.is_empty());
        assert!(sampled.disks.iter().all(|disk| disk.info.size > 0));
        assert!(!sampled.gpus.is_empty());
        assert!(!sampled.nics.is_empty());
    }
}
