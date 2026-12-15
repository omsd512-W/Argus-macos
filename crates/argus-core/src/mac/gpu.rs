//! Per-process GPU time on macOS from `IOAccelerator` user clients.
//!
//! Each user client child of an `IOAccelerator` service carries
//! `IOUserClientCreator` ("pid N, name") and `AppUsage`, an array of
//! dictionaries with cumulative `accumulatedGPUTime` in nanoseconds, for
//! every account's processes. `MacGpuSource` deltas that counter between
//! samples and reports the gain as a percentage of the interval, capped at
//! 100: a process driving several queues at once can sum past the wall time.
//!
//! The clients carry no memory reading, and the memory figures of
//! `PerformanceStatistics` are device-wide, so a process's GPU memory stays
//! unknown. There are no adapter LUIDs or engine names either: only `util`
//! and its interval are filled.

use std::{
    collections::{HashMap, HashSet},
    time::{Duration, Instant},
};

use super::{
    CFArrayGetCount, CFArrayGetTypeID, CFArrayGetValueAtIndex, CFGetTypeID, Counter,
    IORegistryEntryGetChildIterator, IORegistryEntryGetRegistryEntryID, IoObject, dictionary,
    iterate, number, property, property_string, release, release_object, services,
};
use crate::{
    collector::GpuSource,
    gpu_process::{GpuAdapters, ProcessGpu, utilization},
};

/// One `IOAccelerator` user client: registry entry, owning pid, and
/// the client's summed `accumulatedGPUTime` in nanoseconds.
struct ClientReading {
    entry_id: u64,
    pid: u32,
    gpu_ns: Option<u64>,
}

/// Per-process GPU source over the IOAccelerator user clients.
///
/// State is keyed by registry entry ID (the client object), not by
/// pid alone, so a client that exits stops contributing and a reused
/// pid starts as a new client under a new entry ID:
///
/// ```text
/// previous sample: entry ID -> (pid, accumulated ns)
/// current walk:    entry ID -> (pid, accumulated ns)
/// util(pid) = utilization(sum of entry deltas for pid / interval)
/// ```
///
/// `new` takes a baseline reading, so the first `sample` already covers
/// the interval since construction. A client opened since the previous
/// walk counts from zero: all its time was used in between, and a short
/// task may have no more than that. The registry numbers its entries in
/// the order they come, which tells such a client from one the previous
/// walk merely missed; that one, and an entry whose accumulated time
/// decreased (a reset counter), only set their baseline.
pub struct MacGpuSource {
    unknown: HashSet<u64>,
    previous: HashMap<(u64, u32), Counter>,
    previous_at: Option<Instant>,
    /// The highest entry ID of the walks so far.
    newest: u64,
}

impl MacGpuSource {
    pub fn new() -> Self {
        let mut source = Self {
            unknown: HashSet::new(),
            previous: HashMap::new(),
            previous_at: None,
            newest: 0,
        };
        source.measure(gpu_clients(), Instant::now());
        source
    }

    /// A missing property on a listed client preserves its baseline. A client
    /// that disappeared entirely is forgotten, even if the PID stays.
    fn measure(&mut self, clients: Vec<ClientReading>, at: Instant) -> HashMap<u32, ProcessGpu> {
        let previous_at = self.previous_at.replace(at);
        let newest = self.newest;
        let mut current = HashMap::with_capacity(clients.len());
        let mut totals: HashMap<u32, (u64, Duration)> = HashMap::new();
        for client in clients {
            let id = (client.entry_id, client.pid);
            self.newest = self.newest.max(client.entry_id);
            let mut counter = self.previous.remove(&id).unwrap_or_else(|| {
                if client.entry_id > newest {
                    Counter(previous_at.map(|t| (0, t)))
                } else {
                    Counter::default()
                }
            });
            let (time, over) = totals.entry(client.pid).or_default();
            if let Some((ns, elapsed)) = counter.advance(client.gpu_ns, at) {
                *time = time.saturating_add(ns);
                // Counters ending together cover the union of their intervals.
                *over = (*over).max(elapsed);
            }
            current.insert(id, counter);
        }
        self.previous = current;
        totals
            .into_iter()
            .map(|(pid, (ns, over))| {
                let util =
                    utilization(ns as f64 * 100. / over.as_nanos().max(1) as f64).unwrap_or(0.);
                (
                    pid,
                    ProcessGpu {
                        util,
                        measured_over: Some(over),
                        ..Default::default()
                    },
                )
            })
            .collect()
    }
}

impl Default for MacGpuSource {
    fn default() -> Self {
        Self::new()
    }
}

impl GpuSource for MacGpuSource {
    fn sample(&mut self) -> HashMap<u32, ProcessGpu> {
        let now = Instant::now();
        self.measure(gpu_clients(), now)
    }

    fn memory_available(&self) -> [bool; 2] {
        [false, false]
    }

    fn unknown_adapters(&self) -> &HashSet<u64> {
        &self.unknown
    }

    fn set_adapters(&mut self, _adapters: GpuAdapters) {
        // No adapter LUIDs on macOS: every IOAccelerator service's
        // clients count, and there is no listed/ignored split to
        // follow. The baseline stays, as on Windows.
    }
}

/// Every user client of every `IOAccelerator` service.
fn gpu_clients() -> Vec<ClientReading> {
    let mut out = Vec::new();
    for service in services("IOAccelerator") {
        let mut iterator: IoObject = 0;
        let rc = unsafe {
            IORegistryEntryGetChildIterator(service, c"IOService".as_ptr(), &mut iterator)
        };
        if rc == 0 {
            for child in iterate(iterator) {
                out.extend(client_of(child));
                release_object(child);
            }
        }
        release_object(service);
    }
    out
}

fn client_of(child: IoObject) -> Option<ClientReading> {
    let creator = property_string(child, "IOUserClientCreator")?;
    let pid = u32::try_from(parse_creator(&creator)?).ok()?;
    let mut entry_id = 0u64;
    if unsafe { IORegistryEntryGetRegistryEntryID(child, &mut entry_id) } != 0 {
        return None;
    }
    let usage = property(child, "AppUsage");
    let mut gpu_ns = None;
    if !usage.is_null() && unsafe { CFGetTypeID(usage) == CFArrayGetTypeID() } {
        let count = unsafe { CFArrayGetCount(usage) };
        if count > 0 {
            gpu_ns = (0..count).try_fold(0u64, |sum, i| {
                let queue = unsafe { CFArrayGetValueAtIndex(usage, i) };
                let ns = number(dictionary(queue, "accumulatedGPUTime")?)?;
                sum.checked_add(u64::try_from(ns).ok()?)
            });
        }
    }
    release(usage);
    Some(ClientReading {
        entry_id,
        pid,
        gpu_ns,
    })
}

/// `IOUserClientCreator` reads `pid 1234, procname` (the name may be
/// absent or carry commas of its own; only the pid is read).
fn parse_creator(text: &str) -> Option<i32> {
    let rest = text.strip_prefix("pid ")?;
    let pid = rest.split_once(',').map_or(rest, |(pid, _)| pid);
    pid.trim().parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reading(entry_id: u64, pid: u32, gpu_ns: u64) -> ClientReading {
        ClientReading {
            entry_id,
            pid,
            gpu_ns: Some(gpu_ns),
        }
    }

    fn test_source() -> MacGpuSource {
        MacGpuSource {
            unknown: HashSet::new(),
            previous: HashMap::new(),
            previous_at: None,
            newest: 0,
        }
    }

    #[test]
    fn a_client_opened_since_the_last_sample_counts_from_zero() {
        let mut source = test_source();
        let start = Instant::now();
        let mut sample = |t, rows| source.measure(rows, start + Duration::from_secs(t));
        // Two that ran before the first walk: what they used is no news.
        sample(0, vec![reading(10, 7, 90_000_000_000), reading(12, 8, 5)]);
        // A short task, done before it was first seen; and a program that
        // closed its client and opened another.
        let fresh = sample(
            1,
            vec![reading(15, 9, 400_000_000), reading(16, 8, 250_000_000)],
        );
        assert_eq!((fresh[&8].util, fresh[&9].util), (25., 40.));
        // The walk missed the client 10, which is back in the next.
        let now = || {
            vec![
                reading(10, 7, 90_000_000_000),
                reading(15, 9, 400_000_000),
                reading(16, 8, 350_000_000),
            ]
        };
        let next = sample(2, now());
        assert_eq!((next[&7].util, next[&8].util, next[&9].util), (0., 10., 0.));
        assert_eq!(next[&7].measured_over, Some(Duration::ZERO));
        assert_eq!(next[&9].measured_over, Some(Duration::from_secs(1)));
        // A walk that found none takes none of them for new later on.
        sample(3, vec![]);
        assert!(
            sample(4, now())
                .values()
                .all(|g| g.measured_over == Some(Duration::ZERO))
        );
    }

    #[test]
    fn a_missing_app_usage_keeps_the_clients_last_real_counter_and_time() {
        let mut source = test_source();
        let start = Instant::now();
        let mut sample = |t, gpu_ns| {
            source
                .measure(
                    vec![ClientReading {
                        entry_id: 91,
                        pid: 49,
                        gpu_ns,
                    }],
                    start + Duration::from_secs(t),
                )
                .remove(&49)
                .unwrap()
        };
        sample(0, Some(9_000_000_000));
        assert_eq!(sample(1, None).measured_over, Some(Duration::ZERO));
        let back = sample(2, Some(9_020_000_000));
        assert_eq!(back.measured_over, Some(Duration::from_secs(2)));
        assert_eq!(back.util, 1.);
        assert_eq!(sample(3, Some(0)).measured_over, Some(Duration::ZERO));
        assert_eq!(sample(4, Some(50_000_000)).util, 5.);
    }

    #[test]
    fn deltas_sum_per_pid_skip_reset_and_cap_at_100() {
        let mut source = test_source();
        let start = Instant::now();
        let mut sample = |t, rows| source.measure(rows, start + Duration::from_secs(t));
        sample(
            0,
            vec![
                reading(1, 7, 1_000_000_000),
                reading(2, 7, 500_000_000),
                reading(3, 8, 2_000_000_000),
            ],
        );
        let utils = sample(
            1,
            vec![
                // Entries 1+2 of pid 7 gain 0.5 s of GPU time in 1 s: 50%.
                reading(1, 7, 1_250_000_000),
                reading(2, 7, 750_000_000),
                // Entry 3 went backwards (reset): no reading this round.
                reading(3, 8, 10),
            ],
        );
        assert_eq!(utils[&8].measured_over, Some(Duration::ZERO));
        assert_eq!(utils[&7].util, 50.0);
        assert!(utils[&7].dedicated.is_none() && utils[&7].shared.is_none());

        // A counter that gained more than the whole interval caps at 100,
        // the Windows `utilization` bound for one engine.
        let utils = sample(2, vec![reading(1, 7, 9_000_000_000)]);
        assert_eq!(utils[&7].util, 100.0);

        // Entry ID reused by another pid never credits the old pid.
        let current = || vec![reading(1, 42, 9_000_000_000)];
        assert_eq!(
            sample(3, current())[&42].measured_over,
            Some(Duration::ZERO)
        );

        // No elapsed interval, no reading.
        assert_eq!(
            sample(3, current())[&42].measured_over,
            Some(Duration::ZERO)
        );
    }

    #[test]
    fn creator_pid_parses_with_and_without_name() {
        assert_eq!(parse_creator("pid 1234, WindowServer"), Some(1234));
        assert_eq!(parse_creator("pid 42"), Some(42));
        assert_eq!(parse_creator("pid 7, name, with, commas"), Some(7));
        assert_eq!(parse_creator("something else"), None);
    }
}
