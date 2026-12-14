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
//! is filled.

use std::{
    collections::{HashMap, HashSet},
    time::Instant,
};

use super::{
    CFArrayGetCount, CFArrayGetTypeID, CFArrayGetValueAtIndex, CFGetTypeID,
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
    gpu_ns: u64,
}

/// The previous sample's reading for one client entry.
#[derive(Clone, Copy)]
struct PreviousClient {
    pid: u32,
    gpu_ns: u64,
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
    previous: HashMap<u64, PreviousClient>,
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
        source.keep(gpu_clients(), Instant::now());
        source
    }

    /// Takes the readings of a walk for what the next one is compared with.
    fn keep(&mut self, clients: Vec<ClientReading>, at: Instant) {
        let newest = clients.iter().map(|client| client.entry_id).max();
        self.newest = self.newest.max(newest.unwrap_or(0));
        self.previous = clients
            .into_iter()
            .map(|c| {
                (
                    c.entry_id,
                    PreviousClient {
                        pid: c.pid,
                        gpu_ns: c.gpu_ns,
                    },
                )
            })
            .collect();
        self.previous_at = Some(at);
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
        let clients = gpu_clients();
        let elapsed_ns = self
            .previous_at
            .map(|at| now.duration_since(at).as_nanos())
            .unwrap_or(0);
        let out = utils_from(&self.previous, self.newest, &clients, elapsed_ns);
        self.keep(clients, now);
        out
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

/// Utilizations for one sample from the previous and current client
/// readings. Entries after `newest`, the last one there was before, are
/// counted from zero. Older ones the previous walk did not have, entries
/// whose counter went backwards, and pids with no gain contribute nothing.
fn utils_from(
    previous: &HashMap<u64, PreviousClient>,
    newest: u64,
    current: &[ClientReading],
    elapsed_ns: u128,
) -> HashMap<u32, ProcessGpu> {
    let mut out = HashMap::new();
    if elapsed_ns == 0 {
        return out;
    }
    let mut delta_by_pid: HashMap<u32, u64> = HashMap::new();
    for client in current {
        let before = match previous.get(&client.entry_id) {
            Some(prev) if prev.pid == client.pid => prev.gpu_ns,
            None if client.entry_id > newest => 0,
            _ => continue,
        };
        let gained = client.gpu_ns.saturating_sub(before);
        if gained > 0 {
            *delta_by_pid.entry(client.pid).or_default() += gained;
        }
    }
    for (pid, delta_ns) in delta_by_pid {
        let percent = delta_ns as f64 / elapsed_ns as f64 * 100.0;
        if let Some(util) = utilization(percent) {
            out.insert(
                pid,
                ProcessGpu {
                    util,
                    ..Default::default()
                },
            );
        }
    }
    out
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
    let mut gpu_ns = 0u64;
    if !usage.is_null() && unsafe { CFGetTypeID(usage) == CFArrayGetTypeID() } {
        for index in 0..unsafe { CFArrayGetCount(usage) } {
            let queue = unsafe { CFArrayGetValueAtIndex(usage, index) };
            let used = dictionary(queue, "accumulatedGPUTime").and_then(number);
            gpu_ns = gpu_ns.saturating_add(used.and_then(|ns| u64::try_from(ns).ok()).unwrap_or(0));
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
            gpu_ns,
        }
    }

    #[test]
    fn a_client_opened_since_the_last_sample_counts_from_zero() {
        let mut source = MacGpuSource {
            unknown: HashSet::new(),
            previous: HashMap::new(),
            previous_at: None,
            newest: 0,
        };
        let second = 1_000_000_000u128;
        let start = Instant::now();
        // Two that ran before the first walk: what they used is no news.
        source.keep(
            vec![reading(10, 7, 90_000_000_000), reading(12, 8, 5)],
            start,
        );
        let utils = |source: &MacGpuSource, now: &[ClientReading]| {
            let found = utils_from(&source.previous, source.newest, now, second);
            let mut found: Vec<_> = found.iter().map(|(pid, gpu)| (*pid, gpu.util)).collect();
            found.sort_by_key(|(pid, _)| *pid);
            found
        };
        // A short task, done before it was first seen; and a program that
        // closed its client and opened another.
        let now = vec![reading(15, 9, 400_000_000), reading(16, 8, 250_000_000)];
        assert_eq!(utils(&source, &now), [(8, 25.), (9, 40.)]);
        // The walk missed the client 10, which is back in the next.
        source.keep(now, start);
        let now = vec![
            reading(10, 7, 90_000_000_000),
            reading(15, 9, 400_000_000),
            reading(16, 8, 350_000_000),
        ];
        assert_eq!(utils(&source, &now), [(8, 10.)]);
        // A walk that found none takes none of them for new later on.
        source.keep(Vec::new(), start);
        assert_eq!(utils(&source, &now), []);
    }

    #[test]
    fn deltas_sum_per_pid_skip_reset_and_cap_at_100() {
        let previous: HashMap<u64, PreviousClient> = HashMap::from([
            (
                1,
                PreviousClient {
                    pid: 7,
                    gpu_ns: 1_000_000_000,
                },
            ),
            (
                2,
                PreviousClient {
                    pid: 7,
                    gpu_ns: 500_000_000,
                },
            ),
            (
                3,
                PreviousClient {
                    pid: 8,
                    gpu_ns: 2_000_000_000,
                },
            ),
        ]);
        let one_second_ns = 1_000_000_000u128;
        let current = [
            // Entries 1+2 of pid 7 gain 0.5 s of GPU time in 1 s: 50%.
            reading(1, 7, 1_250_000_000),
            reading(2, 7, 750_000_000),
            // Entry 3 went backwards (reset): no reading this round.
            reading(3, 8, 10),
        ];
        let utils = utils_from(&previous, 3, &current, one_second_ns);
        assert_eq!(utils.len(), 1);
        assert_eq!(utils[&7].util, 50.0);
        assert!(utils[&7].dedicated.is_none() && utils[&7].shared.is_none());

        // A counter that gained more than the whole interval caps at 100,
        // the Windows `utilization` bound for one engine.
        let current = [reading(1, 7, 9_000_000_000)];
        let utils = utils_from(&previous, 3, &current, one_second_ns);
        assert_eq!(utils[&7].util, 100.0);

        // Entry ID reused by another pid never credits the old pid.
        let current = [reading(1, 42, 9_000_000_000)];
        assert!(utils_from(&previous, 3, &current, one_second_ns).is_empty());

        // No elapsed interval, no reading.
        assert!(utils_from(&previous, 3, &current, 0).is_empty());
    }

    #[test]
    fn creator_pid_parses_with_and_without_name() {
        assert_eq!(parse_creator("pid 1234, WindowServer"), Some(1234));
        assert_eq!(parse_creator("pid 42"), Some(42));
        assert_eq!(parse_creator("pid 7, name, with, commas"), Some(7));
        assert_eq!(parse_creator("something else"), None);
    }
}
