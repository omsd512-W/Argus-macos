//! The answers to queries, from what the instance has measured already.
//!
//! Left out whatever the query: command lines and environments, account and
//! domain names, network connections and their addresses, adapters' MAC and
//! IP addresses, serial numbers, a service's command line and a startup
//! item's arguments. Paths write the user's folders as variables
//! (`format::path`). Disk details (SMART) and file handle scans are no
//! queries at all: the first sends commands to storage drivers, some of
//! which (Intel RST) have hung or crashed on them, and the second reads
//! which files every process holds.
//!
//! Quantities carry their unit in their name (`memoryMiB`, `readKiBps`);
//! what is not known is null, never 0.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use argus_core::Snapshot;
use argus_core::features::FEATURES;
use argus_core::history::{self, HistoryEvent, ResourceKind};
use argus_core::process::{Coverage, ProcessRow};
use argus_core::services::ServiceInfo;
use argus_core::startup::StartupItem;
use serde_json::{Map, Value, json};

use super::format::{iso, kibps, mib, path, round1};
use super::protocol::{HistorySort, ProcessSort, Query, Refusal, SeriesMetrics};

/// What answers are made of. The host gives the instance's own state.
pub trait Sources {
    /// The latest sample.
    fn snapshot(&self) -> Option<Arc<Snapshot>>;
    /// Runs `read` with the history folder, under the lock that keeps it
    /// from moving meanwhile.
    fn history(&self, read: &mut dyn FnMut(&Path));
    /// Whether history is being recorded now.
    fn recording(&self) -> bool;
    fn services(&self) -> Result<Vec<ServiceInfo>, String>;
    fn startup(&self) -> Vec<StartupItem>;
    /// Unix milliseconds.
    fn now(&self) -> i64;
    /// Seconds east of UTC in local time at that moment.
    fn offset_at(&self, ms: i64) -> i32;
    /// Folders written as their variables in paths, longest first.
    fn folders(&self) -> &[(String, &'static str)];
}

pub type Refused = (Refusal, String);

const MAC: bool = cfg!(target_os = "macos");

/// The programs that start a bridge for another without being the client.
const LAUNCHERS: &[&str] = &[
    "sh",
    "bash",
    "zsh",
    "fish",
    "cmd.exe",
    "powershell.exe",
    "pwsh.exe",
    "conhost.exe",
    "bash.exe",
    "sh.exe",
];

/// The AI client that started the bridge `bridge`, as the settings page names
/// it: its parent, past shells that only launched it, by its description or
/// else its name. None while the bridge is not in the sample yet.
pub fn client_of(snapshot: &Snapshot, bridge: u32) -> Option<String> {
    let find = |pid: u32| snapshot.processes.iter().find(|p| p.pid == pid);
    let mut child = find(bridge)?;
    for _ in 0..4 {
        // A parent started after its child is another process with a reused ID.
        let parent = find(child.ppid)
            .filter(|p| p.pid != child.pid && p.create_time.0 <= child.create_time.0)?;
        if !LAUNCHERS
            .iter()
            .any(|l| l.eq_ignore_ascii_case(&parent.name))
        {
            return parent
                .description
                .as_deref()
                .and_then(client_name)
                .or_else(|| client_name(&parent.name));
        }
        child = parent;
    }
    None
}

fn client_name(value: &str) -> Option<String> {
    let clean: String = value.chars().filter(|c| {
        !c.is_control() && !matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
    }).collect();
    let clean = clean.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = clean.chars();
    let mut name: String = chars.by_ref().take(64).collect();
    if chars.next().is_some() {
        name.pop();
        name.push('…');
    }
    (!name.is_empty()).then_some(name)
}

/// The longest range a history query reads, as the history page allows.
const MAX_RANGE_MS: i64 = 400 * 24 * 3600 * 1000;

pub fn answer(query: &Query, sources: &dyn Sources) -> Result<Value, Refused> {
    match query {
        Query::Overview => overview(sources),
        Query::Processes {
            sort,
            limit,
            name,
            by_name,
        } => processes(sources, *sort, *limit, name.as_deref(), *by_name),
        Query::Process { pid } => process(sources, *pid),
        Query::HistoryMetrics { from, to } => {
            range(*from, *to)?;
            let channels = with_history(sources, |dir| history::channels(dir, *from, *to))?;
            let time = Times(sources);
            Ok(json!({
                "metrics": channels.iter().map(|c| json!({
                    "key": c.key,
                    "label": c.label,
                    "unit": c.unit,
                    "group": c.group,
                    "device": c.device,
                    "first": time.at(c.first),
                    "last": time.at(c.last),
                })).collect::<Vec<_>>(),
            }))
        }
        Query::HistorySeries {
            metrics,
            from,
            to,
            points,
        } => series(sources, metrics, *from, *to, *points),
        Query::HistoryEvents { from, to, limit } => events(sources, *from, *to, *limit),
        Query::HistoryProcesses {
            from,
            to,
            sort,
            limit,
        } => history_processes(sources, *from, *to, *sort, *limit),
        Query::HistoryMoment { at, limit } => moment(sources, *at, *limit),
        Query::Services { state, name, limit } => {
            services(sources, state.as_deref(), name.as_deref(), *limit)
        }
        Query::Startup => Ok(startup(sources)),
    }
}

fn invalid(message: impl Into<String>) -> Refused {
    (Refusal::Invalid, message.into())
}

fn unavailable(message: impl Into<String>) -> Refused {
    (Refusal::Unavailable, message.into())
}

fn range(from: i64, to: i64) -> Result<(), Refused> {
    if from >= to {
        return Err(invalid("`from` must be before `to`."));
    }
    if to.abs_diff(from) > MAX_RANGE_MS as u64 {
        return Err(invalid("A range is at most 400 days."));
    }
    Ok(())
}

fn with_history<R>(sources: &dyn Sources, read: impl FnOnce(&Path) -> R) -> Result<R, Refused> {
    let mut read = Some(read);
    let mut out = None;
    sources.history(&mut |dir| {
        if let Some(read) = read.take() {
            out = Some(read(dir));
        }
    });
    out.ok_or_else(|| unavailable("History is not available."))
}

fn latest(sources: &dyn Sources) -> Result<Arc<Snapshot>, Refused> {
    sources
        .snapshot()
        .ok_or_else(|| unavailable("Argus has not taken its first sample yet. Try again shortly."))
}

struct Times<'a>(&'a dyn Sources);

impl Times<'_> {
    fn at(&self, ms: i64) -> String {
        iso(ms, self.0.offset_at(ms))
    }
}

fn round_opt(value: Option<f32>) -> Option<f64> {
    value.map(|v| round1(f64::from(v)))
}

fn overview(sources: &dyn Sources) -> Result<Value, Refused> {
    let snapshot = latest(sources)?;
    let time = Times(sources);
    let now = sources.now();
    let system = &snapshot.system;
    let hardware = &snapshot.hardware;
    let sensors = hardware.cpu_sensors.as_ref();
    let busiest = system
        .cores
        .iter()
        .flatten()
        .copied()
        .reduce(f32::max)
        .map(|v| round1(f64::from(v)));
    let used_percent = round1(system.mem_used as f64 / system.mem_total.max(1) as f64 * 100.);
    let disks: Vec<_> = hardware
        .disks
        .iter()
        .map(|d| {
            json!({
                "index": d.info.index,
                "model": d.info.model,
                "volumes": d.info.volumes,
                "ssd": d.info.ssd,
                "sizeGiB": round1(d.info.size as f64 / (1u64 << 30) as f64),
                "activePercent": round_opt(d.active),
                "readKiBps": d.read.map(|v| kibps(v as f64)),
                "writeKiBps": d.write.map(|v| kibps(v as f64)),
                "responseMs": round_opt(d.response_ms),
                "celsius": round_opt(d.temperature),
            })
        })
        .collect();
    let adapters: Vec<_> = hardware
        .nics
        .iter()
        .map(|n| {
            json!({
                "name": n.info.name,
                "description": n.info.description,
                "kind": n.info.kind,
                "linkMbps": n.info.link_speed / 1_000_000,
                "receiveKiBps": kibps(n.rx as f64),
                "sendKiBps": kibps(n.tx as f64),
            })
        })
        .collect();
    let gpus: Vec<_> = hardware
        .gpus
        .iter()
        .map(|g| {
            json!({
                "name": g.info.name,
                "usagePercent": round1(f64::from(g.util)),
                "dedicatedUsedMiB": FEATURES.dedicated_gpu_memory.then(|| mib(g.dedicated_used)),
                "dedicatedTotalMiB": FEATURES.dedicated_gpu_memory.then(|| mib(g.info.dedicated_total)),
                "sharedUsedMiB": g.shared_memory().map(mib),
                "celsius": round_opt(g.temperature),
                "watts": round_opt(g.board_power.or(g.power)),
            })
        })
        .collect();
    let batteries: Vec<_> = hardware
        .batteries
        .iter()
        .map(|b| {
            json!({
                "percent": round1(f64::from(b.percent)),
                "state": b.state,
                "pluggedIn": b.plugged_in,
            })
        })
        .collect();
    let leaks: Vec<_> = snapshot
        .leaks
        .iter()
        .map(|l| {
            json!({
                "pid": l.pid,
                "name": l.name,
                "kind": l.kind,
                "count": l.count,
                "growth": l.growth,
                "since": time.at(l.since),
            })
        })
        .collect();
    let recording = sources.recording();
    let recorded = with_history(sources, history::range).ok().flatten();
    let fans = sensors
        .into_iter()
        .flat_map(|s| &s.board_fans)
        .filter(|fan| fan.rpm.is_finite() && fan.rpm >= 0.)
        .map(|fan| json!({"channel": fan.channel, "rpm": fan.rpm.round() as u32}))
        .collect::<Vec<_>>();
    let mut overview = json!({
        "now": time.at(now),
        "sampledAt": time.at(snapshot.timestamp),
        "sampleAgeSeconds": round1((now - snapshot.timestamp).max(0) as f64 / 1000.),
        "uptimeHours": round1(system.uptime_ms as f64 / 3_600_000.),
        "cpu": {
            "name": hardware.cpu.name,
            "cores": hardware.cpu.cores,
            "logicalProcessors": system.logical_cpus,
            "usagePercent": round1(f64::from(system.cpu)),
            "kernelPercent": round1(f64::from(system.cpu_kernel)),
            "busiestLogicalProcessorPercent": busiest,
            "clockMHz": hardware.cpu_mhz,
            "packageCelsius": round_opt(sensors.and_then(|s| s.package_celsius)),
            "packageWatts": round_opt(hardware.power.package.or(sensors.and_then(|s| s.package_watts))),
            "thermalThrottling": sensors.and_then(|s| s.thermal_throttling),
            "boardFans": fans,
        },
        "memory": {
            "totalMiB": mib(system.mem_total),
            "usedMiB": mib(system.mem_used),
            "availableMiB": mib(system.mem_available),
            "usedPercent": used_percent,
            "committedMiB": mib(system.commit_used),
            "commitLimitMiB": mib(system.commit_limit),
            "cachedMiB": mib(system.cached),
        },
        "disks": disks,
        "networkAdapters": adapters,
        "gpus": gpus,
        "batteries": batteries,
        "processes": {
            "count": system.process_count,
            "threads": system.thread_count,
            "handles": FEATURES.handle_count.then_some(system.handle_count),
        },
        "perProcessNetwork": snapshot.process_network,
        "suspectedLeaks": leaks,
        "history": {
            "recording": recording,
            "from": recorded.map(|(from, _)| time.at(from)),
            "to": recorded.map(|(_, to)| time.at(to)),
        },
    });
    // Windows has no such reading.
    if let Some(pressure) = system.memory_pressure {
        overview["memory"]["pressure"] = json!(pressure);
    }
    Ok(overview)
}

/// Disk bytes per second, read and written; the process's I/O where disk
/// traffic is not measured.
fn disk_rates(p: &ProcessRow) -> (Option<u64>, Option<u64>) {
    (p.disk_read, p.disk_write)
}

/// Whether what the system counts of the process has been read. macOS lists a
/// process as soon as it is there and a zero until then is no reading; the
/// Windows build answers as upstream does.
fn counted(p: &ProcessRow) -> bool {
    !(MAC && p.counters_pending)
}

fn sort_value(p: &ProcessRow, sort: ProcessSort, network: bool) -> f64 {
    match sort {
        ProcessSort::Cpu => f64::from(p.cpu),
        ProcessSort::Memory => p.private_ws as f64,
        ProcessSort::Disk => {
            let (read, write) = disk_rates(p);
            (read.unwrap_or(0) + write.unwrap_or(0)) as f64
        }
        ProcessSort::Network if network => (p.net_received + p.net_sent) as f64,
        ProcessSort::Network => 0.,
        ProcessSort::Gpu => f64::from(p.gpu),
    }
}

fn matches(p: &ProcessRow, name: Option<&str>) -> bool {
    let Some(name) = name.map(str::to_lowercase).filter(|n| !n.is_empty()) else {
        return true;
    };
    p.name.to_lowercase().contains(&name)
        || p.description
            .as_deref()
            .is_some_and(|d| d.to_lowercase().contains(&name))
}

fn process_row(p: &ProcessRow, network: bool, time: &Times<'_>) -> Value {
    let (read, write) = disk_rates(p);
    let mut flags = Vec::new();
    if p.suspended {
        flags.push("suspended");
    }
    if p.efficiency {
        flags.push("efficiencyMode");
    }
    if p.facts.elevated == Some(true) {
        flags.push("elevated");
    }
    let mut row = json!({
        "pid": p.pid,
        "name": p.name,
        "description": p.description,
        "startedAt": (p.create_time.0 > 0).then(|| time.at(p.create_time.0)),
        "cpuPercent": counted(p).then(|| round1(f64::from(p.cpu))),
        "memoryMiB": counted(p).then(|| mib(p.private_ws)),
        "diskReadKiBps": read.map(|v| kibps(v as f64)),
        "diskWriteKiBps": write.map(|v| kibps(v as f64)),
        "networkKiBps": network.then(|| kibps((p.net_received + p.net_sent) as f64)),
        "gpuPercent": round1(f64::from(p.gpu)),
        "gpuMemoryMiB": p.gpu_dedicated.map(mib),
    });
    if !flags.is_empty() {
        row["flags"] = json!(flags);
    }
    row
}

/// Group and order by the same spelling as the rules and the history
/// recorder. The displayed name is stable even if the roster is reordered.
fn programs_by_name<'a>(
    rows: impl IntoIterator<Item = &'a ProcessRow>,
) -> Vec<(&'a str, Vec<&'a ProcessRow>)> {
    let mut groups: BTreeMap<String, Vec<&ProcessRow>> = BTreeMap::new();
    for p in rows {
        groups.entry(p.name.to_lowercase()).or_default().push(p);
    }
    groups
        .into_values()
        .map(|members| {
            let name = members.iter().map(|p| p.name.as_ref()).min().unwrap();
            (name, members)
        })
        .collect()
}

fn processes(
    sources: &dyn Sources,
    sort: ProcessSort,
    limit: usize,
    name: Option<&str>,
    by_name: bool,
) -> Result<Value, Refused> {
    let snapshot = latest(sources)?;
    let time = Times(sources);
    let network = snapshot.process_network;
    let mut rows: Vec<&ProcessRow> = snapshot
        .processes
        .iter()
        .filter(|p| matches(p, name))
        .collect();
    let matched = rows.len();
    let mut out = json!({
        "sampledAt": time.at(snapshot.timestamp),
        "sortedBy": sort,
        "matched": matched,
    });
    if by_name {
        let mut groups = programs_by_name(rows);
        let total = |members: &[&ProcessRow], f: &dyn Fn(&ProcessRow) -> f64| {
            members.iter().map(|p| f(p)).sum::<f64>()
        };
        groups.sort_by(|a, b| {
            let key = |m: &[&ProcessRow]| total(m, &|p| sort_value(p, sort, network));
            key(&b.1).total_cmp(&key(&a.1))
        });
        let programs: Vec<_> = groups
            .iter()
            .take(limit)
            .map(|(name, members)| {
                let sum_opt = |f: &dyn Fn(&ProcessRow) -> Option<u64>| {
                    let known: Vec<u64> = members.iter().filter_map(|p| f(p)).collect();
                    (!known.is_empty()).then(|| known.iter().sum::<u64>())
                };
                let counted = members.iter().any(|p| counted(p));
                json!({
                    "name": name,
                    "processes": members.len(),
                    "cpuPercent": counted.then(|| round1(total(members, &|p| f64::from(p.cpu)))),
                    "memoryMiB": counted.then(|| mib(members.iter().map(|p| p.private_ws).sum())),
                    "diskReadKiBps": sum_opt(&|p| p.disk_read).map(|v| kibps(v as f64)),
                    "diskWriteKiBps": sum_opt(&|p| p.disk_write).map(|v| kibps(v as f64)),
                    "networkKiBps": network.then(|| kibps(total(members, &|p| (p.net_received + p.net_sent) as f64))),
                    "gpuPercent": round1(total(members, &|p| f64::from(p.gpu))),
                    "gpuMemoryMiB": sum_opt(&|p| p.gpu_dedicated).map(mib),
                })
            })
            .collect();
        out["groups"] = json!(groups.len());
        out["shown"] = json!(programs.len());
        out["programs"] = json!(programs);
    } else {
        rows.sort_by(|a, b| sort_value(b, sort, network).total_cmp(&sort_value(a, sort, network)));
        let shown: Vec<_> = rows
            .iter()
            .take(limit)
            .map(|p| process_row(p, network, &time))
            .collect();
        out["shown"] = json!(shown.len());
        out["processes"] = json!(shown);
    }
    if !network {
        out["note"] = json!(if FEATURES.privileged_service {
            "Per-process network traffic is not measured: it needs administrator rights or the Argus privileged service."
        } else {
            "Per-process network traffic is not measured at the moment: its first readings come a few seconds after Argus starts."
        });
    }
    Ok(out)
}

fn process(sources: &dyn Sources, pid: u32) -> Result<Value, Refused> {
    let snapshot = latest(sources)?;
    let time = Times(sources);
    let folders = sources.folders();
    let Some(p) = snapshot.processes.iter().find(|p| p.pid == pid) else {
        return Err(unavailable(format!(
            "No process {pid} was running at the latest sample."
        )));
    };
    let network = snapshot.process_network;
    let parent = snapshot
        .processes
        .iter()
        // macOS lists the kernel, which is its own parent.
        .find(|q| q.pid != p.pid && q.pid == p.ppid && q.create_time.0 <= p.create_time.0)
        .map(|q| json!({"pid": q.pid, "name": q.name}));
    let children: Vec<&ProcessRow> = snapshot
        .processes
        .iter()
        .filter(|q| q.ppid == p.pid && q.create_time.0 >= p.create_time.0 && q.pid != p.pid)
        .collect();
    let child_names: Vec<_> = programs_by_name(children.iter().copied())
        .into_iter()
        .take(10)
        .map(|(name, _)| name)
        .collect();
    let windows: Vec<&str> = snapshot
        .windows
        .iter()
        .filter(|w| w.pid == p.pid && !w.title.is_empty())
        .map(|w| &*w.title)
        .collect();
    let (read, write) = disk_rates(p);
    let counted = counted(p);
    // Of another account's process, macOS tells neither.
    let told = counted && p.coverage != Coverage::MacOther;
    let leak = snapshot
        .leaks
        .iter()
        .find(|l| l.pid == p.pid)
        .map(|l| json!({"kind": l.kind, "count": l.count, "growth": l.growth, "since": time.at(l.since)}));
    Ok(json!({
        "sampledAt": time.at(snapshot.timestamp),
        "pid": p.pid,
        "name": p.name,
        "description": p.description,
        "company": p.company,
        "version": p.version,
        "path": p.path.as_deref().map(|v| path(v, folders)),
        "startedAt": (p.create_time.0 > 0).then(|| time.at(p.create_time.0)),
        "parent": parent,
        "children": {"count": children.len(), "names": child_names},
        "session": if p.session_id == 0 { "services" } else { "user" },
        "architecture": p.facts.architecture,
        "elevated": p.facts.elevated,
        "signature": p.signature.as_deref().map(|s| s.state),
        "signer": p.signature.as_deref().filter(|s| s.state.verified()).and_then(|s| s.signer.as_deref()),
        "ownsWindow": p.app_window,
        // macOS tells the titles of windows to programs that may record the
        // screen, which Argus does not ask for.
        "windows": FEATURES.app_windows.then_some(windows),
        if MAC { "macOSComponent" } else { "windowsComponent" }: p.windows_process,
        "suspended": p.suspended,
        "efficiencyMode": told.then_some(p.efficiency),
        "basePriority": p.base_priority,
        "cpuPercent": counted.then(|| round1(f64::from(p.cpu))),
        "cpuTimeSeconds": counted.then(|| round1(p.cpu_time as f64 / 1000.)),
        "privateMemoryMiB": counted.then(|| mib(p.private_ws)),
        "workingSetMiB": counted.then(|| mib(p.working_set)),
        "commitMiB": counted.then(|| mib(p.commit)),
        "ioReadKiBps": told.then(|| kibps(p.io_read as f64)),
        "ioWriteKiBps": told.then(|| kibps(p.io_write as f64)),
        "diskReadKiBps": read.map(|v| kibps(v as f64)),
        "diskWriteKiBps": write.map(|v| kibps(v as f64)),
        "networkReceiveKiBps": network.then(|| kibps(p.net_received as f64)),
        "networkSendKiBps": network.then(|| kibps(p.net_sent as f64)),
        "gpuPercent": round1(f64::from(p.gpu)),
        "gpuEngine": p.gpu_engine,
        "gpuDedicatedMiB": p.gpu_dedicated.map(mib),
        "gpuSharedMiB": p.gpu_shared.map(mib),
        "threads": p.thread_count(),
        "handles": FEATURES.handle_count.then_some(p.handles),
        "suspectedLeak": leak,
    }))
}

/// The catalog gives the last recorded label in the requested range. Two
/// directions for one device are expected, but never combine different IDs.
fn adapter_keys(channels: &[history::HistoryChannel], name: &str) -> Result<[String; 2], Refused> {
    let mut ids = channels
        .iter()
        .filter(|c| c.group == "network" && c.label == name)
        .filter_map(|c| c.device.as_deref());
    let Some(id) = ids.next() else {
        return Err(invalid(
            "No adapter with this label was recorded in this range. Check list_history_metrics.",
        ));
    };
    if ids.any(|other| other != id) {
        return Err(invalid(
            "Several adapters share this label. Use the keys from list_history_metrics.",
        ));
    }
    let keys = [format!("nic.{id}.receive"), format!("nic.{id}.send")];
    if keys
        .iter()
        .any(|key| !channels.iter().any(|c| &c.key == key))
    {
        return Err(unavailable(
            "Both directions are needed. Use the available key from list_history_metrics.",
        ));
    }
    Ok(keys)
}

fn series(
    sources: &dyn Sources,
    metrics: &SeriesMetrics,
    from: i64,
    to: i64,
    points: usize,
) -> Result<Value, Refused> {
    range(from, to)?;
    metrics.validate().map_err(invalid)?;
    if !(1..=200).contains(&points) {
        return Err(invalid("`points` is 1 to 200."));
    }
    let (series, channels, unknown) = with_history(sources, |dir| {
        let read = |keys: &[String]| history::series_for_points(dir, from, to, points, keys);
        let catalog = || {
            let channels = history::channels(dir, from, to);
            if channels.is_empty() {
                return Err(unavailable("Nothing was recorded in this range."));
            }
            Ok(channels)
        };
        match metrics {
            SeriesMetrics::Keys(keys) => {
                // Check the catalog after reading so expired keys count as unrecorded.
                let series = read(keys);
                let mut channels = catalog()?;
                // A new adapter can appear in the catalog after the sample read.
                // Unlike optional sensors, a recorded adapter always has numeric rates.
                channels.retain(|c| {
                    c.group != "network" || c.device.is_none() || has_rate(&series, &c.key)
                });
                let unknown: Vec<_> = keys
                    .iter()
                    .filter(|k| !channels.iter().any(|c| &c.key == *k))
                    .cloned()
                    .collect();
                if unknown.len() == keys.len() {
                    return Err(invalid(format!(
                        "No such metrics in this range: {}. list_history_metrics names them.",
                        unknown.join(", ")
                    )));
                }
                Ok((series, channels, unknown))
            }
            SeriesMetrics::Adapter(name) => {
                let channels = catalog()?;
                let keys = adapter_keys(&channels, name)?;
                let series = read(&keys);
                // Retention can remove the adapter's day while unrelated timestamps survive.
                if !keys.iter().all(|key| has_rate(&series, key)) {
                    return Err(unavailable(
                        "This range does not contain both adapter rates. Check list_history_metrics.",
                    ));
                }
                Ok((series, channels, Vec::new()))
            }
        }
    })??;
    if series.ts.is_empty() {
        return Err(unavailable("Nothing was recorded in this range."));
    }
    let time = Times(sources);
    let mut columns = Map::new();
    for (key, column) in &series.series {
        let Some(channel) = channels.iter().find(|c| &c.key == key) else {
            continue;
        };
        let (means, peaks): (Vec<_>, Vec<_>) = column
            .mean
            .iter()
            .enumerate()
            .map(|(i, &mean)| {
                let high = column.high.get(i).copied().flatten().or(mean);
                (mean.map(round1), high.map(round1))
            })
            .unzip();
        columns.insert(
            key.clone(),
            json!({"unit": channel.unit, "mean": means, "max": peaks}),
        );
    }
    let mut out = json!({
        "bucketSeconds": series.bucket / 1000,
        "at": series.ts.iter().map(|&ts| time.at(ts)).collect::<Vec<_>>(),
        "series": columns,
        "gaps": series.gaps.iter().map(|g| json!({"from": time.at(g.from), "to": time.at(g.to), "reason": g.reason})).collect::<Vec<_>>(),
    });
    if let SeriesMetrics::Adapter(name) = metrics {
        out["adapter"] = json!(name);
    }
    if !unknown.is_empty() {
        out["notRecorded"] = json!(unknown);
    }
    Ok(out)
}

fn has_rate(series: &history::HistorySeries, key: &str) -> bool {
    series
        .series
        .get(key)
        .is_some_and(|column| column.mean.iter().any(Option::is_some))
}

fn resource(kind: ResourceKind) -> (&'static str, &'static str) {
    match kind {
        ResourceKind::Cpu => ("cpu", "%"),
        ResourceKind::Temp => ("cpuTemperature", "°C"),
        ResourceKind::Mem => ("memory", "%"),
        ResourceKind::Gpu => ("gpu", "%"),
        ResourceKind::Net => ("network", "KiB/s"),
        ResourceKind::Disk => ("disk", "KiB/s"),
    }
}

fn events(sources: &dyn Sources, from: i64, to: i64, limit: usize) -> Result<Value, Refused> {
    range(from, to)?;
    let told = with_history(sources, |dir| history::events(dir, from, to))?
        .ok_or_else(|| invalid("The range could not be read."))?;
    let time = Times(sources);
    let shown: Vec<_> = told
        .events
        .iter()
        .take(limit)
        .map(|event| match event {
            HistoryEvent::Resource {
                kind,
                from,
                to,
                peak,
                peak_at,
                top,
                pressure,
            } => {
                let (name, unit) = resource(*kind);
                let scale = |v: f64| match kind {
                    ResourceKind::Net | ResourceKind::Disk => kibps(v),
                    _ => round1(v),
                };
                let mut event = json!({
                    "kind": "highUsage",
                    "resource": name,
                    "from": time.at(*from),
                    "to": time.at(*to),
                    "peak": scale(*peak),
                    "unit": unit,
                    "peakAt": time.at(*peak_at),
                    "topProgram": top.as_ref().map(|t| json!({
                        "name": t.name,
                        "sharePercent": round1(t.share * 100.),
                    })),
                });
                if let Some(pressure) = pressure {
                    event["memoryPressure"] = json!(pressure);
                }
                event
            }
            HistoryEvent::Gap { gap, .. } => json!({
                "kind": "notRecorded",
                "from": time.at(gap.from),
                "to": time.at(gap.to),
                "reason": gap.reason,
            }),
        })
        .collect();
    Ok(json!({
        "found": told.events.len(),
        "truncated": told.truncated || told.events.len() > shown.len(),
        "events": shown,
    }))
}

fn history_processes(
    sources: &dyn Sources,
    from: i64,
    to: i64,
    sort: HistorySort,
    limit: usize,
) -> Result<Value, Refused> {
    range(from, to)?;
    let table = with_history(sources, |dir| {
        history::table_sorted(dir, from, to, "cpu", 0, sort)
    })?;
    let time = Times(sources);
    let shown: Vec<_> = table
        .processes
        .iter()
        .take(limit)
        .map(|p| {
            json!({
                "name": p.name,
                "pid": p.pid,
                "startedAt": p.create_time.map(|t| time.at(t)),
                "cpuAveragePercent": round1(p.cpu),
                "cpuPeakPercent": round1(p.cpu_max),
                "memoryPeakMiB": mib(p.mem),
                "diskReadMiB": p.disk_read.map(mib),
                "diskWriteMiB": p.disk_write.map(mib),
                "networkMiB": p.net.map(mib),
                "gpuAveragePercent": round1(p.gpu),
                "gpuMemoryPeakMiB": p.gpu_mem.map(mib),
                "firstSeen": time.at(p.first),
                "lastSeen": time.at(p.last),
            })
        })
        .collect();
    Ok(json!({
        "recordedSeconds": table.recorded / 1000,
        "sortedBy": sort,
        "listed": table.processes.len(),
        "processes": shown,
        "note": "CPU and GPU are averaged over the recorded time; disk and network are totals over the range; memory is the peak.",
    }))
}

fn moment(sources: &dyn Sources, at: i64, limit: usize) -> Result<Value, Refused> {
    let frame = with_history(sources, |dir| history::frame(dir, at))?
        .ok_or_else(|| unavailable("Nothing was recorded at that time."))?;
    let time = Times(sources);
    let mut processes: Vec<_> = frame.processes.iter().collect();
    processes.sort_by(|a, b| b.cpu.total_cmp(&a.cpu));
    let system: Map<String, Value> = frame
        .system
        .iter()
        .map(|(k, v)| (k.clone(), json!(v.map(round1))))
        .collect();
    Ok(json!({
        "at": time.at(frame.ts),
        "spanSeconds": round1(frame.span as f64 / 1000.),
        "system": system,
        "processes": processes.iter().take(limit).map(|p| json!({
            "name": p.name,
            "pid": p.pid,
            "cpuPercent": round1(f64::from(p.cpu)),
            "memoryMiB": mib(p.mem),
            "gpuPercent": round1(f64::from(p.gpu)),
            "diskReadKiBps": p.disk_read.map(kibps),
            "diskWriteKiBps": p.disk_write.map(kibps),
            "networkKiBps": kibps(p.net),
        })).collect::<Vec<_>>(),
        "mostProcesses": frame.programs.iter().take(10).map(|p| json!({"name": p.name, "processes": p.count})).collect::<Vec<_>>(),
        "programCount": frame.program_count,
    }))
}

fn services(
    sources: &dyn Sources,
    state: Option<&str>,
    name: Option<&str>,
    limit: usize,
) -> Result<Value, Refused> {
    let all = sources.services().map_err(unavailable)?;
    let name = name.map(str::to_lowercase).filter(|n| !n.is_empty());
    let chosen: Vec<&ServiceInfo> = all
        .iter()
        .filter(|s| match state {
            Some("running") => s.state == "running",
            Some("stopped") => s.state == "stopped",
            _ => true,
        })
        .filter(|s| {
            name.as_ref().is_none_or(|n| {
                s.name.to_lowercase().contains(n) || s.display_name.to_lowercase().contains(n)
            })
        })
        .collect();
    let running = all.iter().filter(|s| s.state == "running").count();
    Ok(json!({
        "total": all.len(),
        "running": running,
        "matched": chosen.len(),
        "services": chosen.iter().take(limit).map(|s| json!({
            "name": s.name,
            "displayName": s.display_name,
            "state": s.state,
            "startType": s.start_type,
            "pid": (s.pid != 0).then_some(s.pid),
            "sharedProcess": s.shared,
        })).collect::<Vec<_>>(),
    }))
}

fn startup(sources: &dyn Sources) -> Value {
    let folders = sources.folders();
    let items = sources.startup();
    json!({
        "items": items.iter().map(|i| json!({
            "name": i.name,
            "publisher": i.publisher,
            "enabled": i.enabled,
            "location": i.location,
            "triggers": i.triggers,
            "needsAdmin": i.machine,
            "programExists": i.exists,
            "program": i.path.as_deref().map(|p| path(p, folders)),
        })).collect::<Vec<_>>(),
    })
}

#[cfg(test)]
#[path = "answers_tests.rs"]
mod tests;
