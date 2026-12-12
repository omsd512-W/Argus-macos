//! Holds the macOS readings against what the system's own tools say at the
//! same moment, on the machine the test runs on: which processes there are,
//! their memory as `top` and Activity Monitor define it, and their CPU time.
#![cfg(target_os = "macos")]

use std::{collections::HashMap, process::Command, time::Duration};

use argus_core::{Collector, MetaStore, process::ProcessRow};

/// The columns `tool` prints, by the PID in the first one.
fn table(tool: &str, args: &[&str]) -> HashMap<u32, Vec<String>> {
    let output = Command::new(tool)
        .args(args)
        .env("LC_ALL", "C")
        .output()
        .unwrap();
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace().map(str::to_owned);
            let pid = fields.next()?.trim_end_matches('*').parse().ok()?;
            Some((pid, fields.collect()))
        })
        .collect()
}

/// Every process but the zombies, with its CPU time in seconds.
fn ps() -> HashMap<u32, f64> {
    table("/bin/ps", &["-axo", "pid=,state=,time="])
        .into_iter()
        .filter(|(_, fields)| !fields[0].starts_with('Z'))
        .map(|(pid, fields)| {
            let (minutes, seconds) = fields[1].rsplit_once(':').unwrap();
            let minutes = minutes
                .split(':')
                .fold(0., |sum, part| sum * 60. + part.parse::<f64>().unwrap());
            (pid, minutes * 60. + seconds.parse::<f64>().unwrap())
        })
        .collect()
}

/// Every process's physical footprint, in bytes.
fn footprints() -> HashMap<u32, f64> {
    table("/usr/bin/top", &["-l", "1", "-stats", "pid,mem"])
        .into_iter()
        .filter_map(|(pid, fields)| {
            let text = fields.first()?.trim_end_matches(['+', '-']);
            let unit = match text.chars().last()? {
                'K' => 1024.,
                'M' => 1024. * 1024.,
                'G' => 1024. * 1024. * 1024.,
                _ => 1.,
            };
            let number = text.trim_end_matches(|c: char| !c.is_ascii_digit());
            Some((pid, number.parse::<f64>().ok()? * unit))
        })
        .collect()
}

#[test]
fn processes_memory_and_cpu_time_agree_with_the_systems_tools() {
    let mut collector = Collector::new(MetaStore::inactive());
    // `top` has reported by then, which tells other accounts' footprints.
    std::thread::sleep(Duration::from_secs(2));
    let before = ps();
    let snapshot = collector.sample();
    let after = ps();
    let top = footprints();
    let rows: HashMap<u32, &ProcessRow> = snapshot.processes.iter().map(|p| (p.pid, p)).collect();

    // What ran both before and after the sample has to be in it.
    let lasting: Vec<u32> = before
        .keys()
        .filter(|pid| after.contains_key(pid))
        .copied()
        .collect();
    assert!(lasting.len() > 50, "{} processes", lasting.len());
    let missing: Vec<&u32> = lasting
        .iter()
        .filter(|pid| !rows.contains_key(pid))
        .collect();
    assert!(missing.is_empty(), "not listed: {missing:?}");
    assert_eq!(rows[&0].name.as_ref(), "kernel_task");
    let pending: Vec<&str> = rows
        .values()
        .filter(|p| p.counters_pending)
        .map(|p| p.name.as_ref())
        .collect();
    assert!(pending.is_empty(), "without counters: {pending:?}");

    // CPU time lies between what `ps` said right before and right after.
    let wrong: Vec<String> = lasting
        .iter()
        .filter_map(|pid| {
            let seconds = rows[pid].cpu_time as f64 / 1000.;
            (seconds < before[pid] - 0.05 || seconds > after[pid] + 0.05).then(|| {
                format!(
                    "{} {seconds} not in {}..{}",
                    rows[pid].name, before[pid], after[pid]
                )
            })
        })
        .collect();
    assert!(wrong.is_empty(), "CPU time: {wrong:#?}");

    // Memory moves between the two readings, other accounts' for up to five
    // seconds: a few processes may differ, a wrong measure would differ in
    // most of them.
    let compared: Vec<(&ProcessRow, f64)> = lasting
        .iter()
        .filter_map(|pid| Some((rows[pid], *top.get(pid)?)))
        .collect();
    let apart: Vec<String> = compared
        .iter()
        .filter(|(row, bytes)| {
            (row.private_ws as f64 - bytes).abs() > (bytes * 0.1).max(2. * 1024. * 1024.)
        })
        .map(|(row, bytes)| format!("{}: {} and {bytes}", row.name, row.private_ws))
        .collect();
    assert!(
        compared.len() * 10 > lasting.len() * 9,
        "{} of {} compared",
        compared.len(),
        lasting.len()
    );
    assert!(
        apart.len() * 20 <= compared.len(),
        "{} of {} apart: {apart:#?}",
        apart.len(),
        compared.len()
    );
    println!(
        "{} processes listed, {} compared, {} apart: {apart:?}",
        rows.len(),
        compared.len(),
        apart.len()
    );
}

#[test]
fn the_processes_together_use_what_the_machine_does() {
    let mut collector = Collector::new(MetaStore::inactive());
    std::thread::sleep(Duration::from_secs(2));
    let snapshot = collector.sample();
    let system = &snapshot.system;
    assert!(system.cpu_kernel <= system.cpu);
    assert!(
        system
            .cores
            .iter()
            .zip(&system.core_kernel)
            .all(|(all, kernel)| kernel <= all)
    );
    // Processes that ended in between and the kernel's idle work are missing
    // from the sum, so it only has to be in the same range.
    let sum: f32 = snapshot.processes.iter().map(|p| p.cpu).sum();
    assert!(
        (sum - system.cpu).abs() < 15.,
        "processes {sum}, machine {}",
        system.cpu
    );
    assert!(system.mem_used < system.mem_total);
    println!(
        "machine {:.1} % ({:.1} % kernel), processes {sum:.1} %",
        system.cpu, system.cpu_kernel
    );
}
