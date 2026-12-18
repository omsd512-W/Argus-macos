//! Holds the macOS readings against what the system's own tools say at the
//! same moment, on the machine the test runs on: which processes there are,
//! their memory as `top` and Activity Monitor define it, and their CPU time.
#![cfg(target_os = "macos")]

use std::{
    collections::HashMap,
    process::Command,
    sync::{PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard},
    time::Duration,
};

use argus_core::{
    Collector, ExtraCounters, MetaStore, ProcessBirthMs,
    mac::process_details,
    process::{Coverage, ProcessRow},
};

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

/// The tools the other tests run end before they are listed, yet count towards
/// what the machine does: what compares the two runs by itself.
static TOOLS: RwLock<()> = RwLock::new(());

fn alone() -> RwLockWriteGuard<'static, ()> {
    TOOLS.write().unwrap_or_else(PoisonError::into_inner)
}

fn beside_others() -> RwLockReadGuard<'static, ()> {
    TOOLS.read().unwrap_or_else(PoisonError::into_inner)
}

#[test]
fn shared_mappings_are_read_asynchronously_for_the_selected_process_only() {
    let _guard = beside_others();
    let mut collector = Collector::new(MetaStore::inactive());
    let pid = std::process::id();
    let pane = ExtraCounters::processes(vec![pid]).with_all_basic();
    collector.set_extra_counters(pane);
    let shared = |p: &ProcessRow| p.extra.as_ref()?.shared_ws;
    let mut ready = false;
    for _ in 0..20 {
        let snapshot = collector.sample();
        assert!(
            snapshot
                .processes
                .iter()
                .filter(|p| p.pid != pid)
                .all(|p| shared(p).is_none())
        );
        let own = snapshot.processes.iter().find(|p| p.pid == pid).unwrap();
        if shared(own).is_some() {
            ready = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(ready);
    collector.set_extra_counters(ExtraCounters::Off.with_all_basic());
    let snapshot = collector.sample();
    let own = snapshot.processes.iter().find(|p| p.pid == pid).unwrap();
    assert!(own.extra.is_some());
    assert_eq!(shared(own), None);
}

#[test]
fn processes_memory_and_cpu_time_agree_with_the_systems_tools() {
    let _guard = beside_others();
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
    let _guard = alone();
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

#[test]
fn the_chips_sensors_are_in_range_and_its_parts_add_up() {
    let _guard = beside_others();
    let mut collector = Collector::new(MetaStore::inactive());
    // The sensors are read by a thread of their own, whose first interval
    // may begin later than that of the load.
    std::thread::sleep(Duration::from_secs(1));
    collector.sample();
    std::thread::sleep(Duration::from_secs(1));
    let snapshot = collector.sample();
    let hardware = &snapshot.hardware;
    let cpu = &hardware.cpu;
    // A virtual machine has neither the sensors nor the clocks.
    if !cpu.vendor.starts_with("Apple") || hardware.cpu_mhz.is_none() {
        return;
    }
    assert_eq!(hardware.core_mhz.len(), cpu.logical as usize);
    // Every core that worked has a clock. The two intervals are not quite the
    // same, so one that hardly did may have none.
    for (index, usage) in snapshot.system.cores.iter().enumerate() {
        let clock = hardware.core_mhz[index];
        assert!(clock <= 6000, "processor {index} at {clock} MHz");
        assert!(
            usage.unwrap_or(0.) < 10. || clock >= 500,
            "processor {index} at {clock} MHz with {usage:?} % load"
        );
    }
    let sensors = hardware.cpu_sensors.as_ref().unwrap();
    let celsius = sensors.package_celsius.unwrap();
    assert!((15. ..110.).contains(&celsius), "{celsius} °C");
    let power = &hardware.power;
    if let (Some(package), Some(cores)) = (power.package, power.cores) {
        assert!((0. ..500.).contains(&package), "{package} W");
        assert!(cores < package, "cores {cores} W of {package} W");
    }
    // Every Mac with Apple silicon has a neural engine.
    let [neural] = hardware.npus.as_slice() else {
        panic!("{:?}", hardware.npus);
    };
    let busy = neural.util.unwrap();
    assert!((0. ..=100.).contains(&busy), "neural engine {busy} %");
    let kinds = cpu.super_cores + cpu.performance_cores + cpu.efficiency_cores;
    assert_eq!(kinds, cpu.cores);
    println!(
        "{} at {:?} MHz, {celsius:.1} °C, {:?} W, neural engine {busy:.1} %; per core {:?}",
        cpu.name, hardware.cpu_mhz, power.package, hardware.core_mhz
    );
}

#[test]
fn the_processes_gpu_shares_stay_within_the_adapters() {
    let _guard = beside_others();
    let mut collector = Collector::new(MetaStore::inactive());
    std::thread::sleep(Duration::from_secs(2));
    let snapshot = collector.sample();
    let shares: Vec<(&str, f32)> = snapshot
        .processes
        .iter()
        .filter(|row| row.gpu > 0.)
        .map(|row| (row.name.as_ref(), row.gpu))
        .collect();
    assert!(shares.iter().all(|(_, share)| *share <= 100.));
    println!(
        "adapter {:.0} %, processes {shares:?}",
        snapshot.hardware.gpus.first().map_or(0., |gpu| gpu.util)
    );
}

/// Sends a known amount over the loopback interface, by connections that
/// close right away, and adds up what the samples say of this process.
#[test]
fn a_processs_traffic_is_what_it_sent_and_received() {
    let _guard = beside_others();
    const CONNECTIONS: usize = 16;
    const EACH: usize = 1_000_000;
    let interval = Duration::from_millis(1000);
    let mut collector = Collector::new(MetaStore::inactive());
    let mut sample = || {
        std::thread::sleep(interval);
        let snapshot = collector.sample();
        let own = snapshot
            .processes
            .iter()
            .find(|process| process.pid == std::process::id())
            .map(|process| (process.net_received as f64, process.net_sent as f64));
        (snapshot.process_network, own.unwrap())
    };
    let ready = (0..10).any(|_| sample().0);
    assert!(ready, "nettop did not report");

    let (sender, receiver) = loopback(CONNECTIONS, EACH);
    let (mut received, mut sent) = (0., 0.);
    for _ in 0..7 {
        let (_, rates) = sample();
        received += rates.0 * interval.as_secs_f64();
        sent += rates.1 * interval.as_secs_f64();
    }
    receiver.join().unwrap();
    sender.join().unwrap();
    let expected = (CONNECTIONS * EACH) as f64;
    for (way, bytes) in [("received", received), ("sent", sent)] {
        let share = bytes / expected;
        assert!((0.85..1.2).contains(&share), "{way} {bytes} of {expected}");
    }
}

fn loopback(
    count: usize,
    each: usize,
) -> (std::thread::JoinHandle<()>, std::thread::JoinHandle<()>) {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let address = listener.local_addr().unwrap();
    let receiver = std::thread::spawn(move || {
        for connection in listener.incoming().take(count) {
            std::io::copy(&mut connection.unwrap(), &mut std::io::sink()).unwrap();
        }
    });
    let sender = std::thread::spawn(move || {
        let bytes = vec![0; each];
        for _ in 0..count {
            let mut connection = std::net::TcpStream::connect(address).unwrap();
            std::io::Write::write_all(&mut connection, &bytes).unwrap();
            std::thread::sleep(Duration::from_millis(200));
        }
    });
    (sender, receiver)
}

/// Repeatedly close connections throughout both changes of cadence. A
/// restarted tool on its own would forget the bytes since the last report.
#[test]
fn short_connections_survive_background_and_foreground_handover() {
    let _guard = alone();
    let mut collector = Collector::new(MetaStore::inactive());
    std::thread::sleep(Duration::from_secs(2));
    assert!(collector.sample().process_network);
    let (sender, receiver) = loopback(120, 100_000);
    let (mut received, mut sent) = (0., 0.);
    let mut longest = 0.;
    for i in 0..30 {
        let hidden = (2..19).contains(&i);
        collector.set_background(hidden);
        collector.set_sampling_period(Duration::from_secs(if hidden { 5 } else { 1 }));
        std::thread::sleep(Duration::from_secs(1));
        let snapshot = collector.sample();
        assert!(snapshot.process_network);
        let own = snapshot
            .processes
            .iter()
            .find(|p| p.pid == std::process::id())
            .unwrap();
        let over = own.sampled.traffic_over.unwrap_or_default().as_secs_f64();
        longest = f64::max(longest, over);
        received += own.net_received as f64 * over;
        sent += own.net_sent as f64 * over;
    }
    receiver.join().unwrap();
    sender.join().unwrap();
    let expected = 12_000_000.;
    println!("handover: rx={received:.0} tx={sent:.0} expected={expected} longest={longest:.2}");
    assert!(longest >= 4.5);
    for (way, bytes) in [("received", received), ("sent", sent)] {
        assert!(
            (0.96..1.04).contains(&(bytes / expected)),
            "{way} {bytes} of {expected}"
        );
    }
}

#[test]
fn applications_come_with_their_icon_and_publisher() {
    let _guard = beside_others();
    let meta = MetaStore::new();
    let mut collector = Collector::new(meta.clone());
    // Programs are read in the background, some hundreds of them.
    let finder = (0..40).find_map(|_| {
        std::thread::sleep(Duration::from_millis(250));
        let snapshot = collector.sample();
        snapshot
            .processes
            .into_iter()
            .find(|process| process.name.as_ref() == "Finder" && process.icon.is_some())
    });
    let finder = finder.expect("the Finder's icon");
    assert_eq!(finder.company.as_deref(), Some("Apple"));
    let icon = meta.icon_png(finder.icon.unwrap()).unwrap();
    assert!(icon.starts_with(b"\x89PNG"));
}

#[test]
fn an_applications_helpers_name_the_application_they_work_for() {
    let _guard = beside_others();
    let mut collector = Collector::new(MetaStore::new());
    let rows = collector.sample().processes.clone();
    let mains: HashMap<&str, &ProcessRow> = rows
        .iter()
        .filter(|row| row.listed_app)
        .filter_map(|row| Some((row.app_id.as_deref()?, row)))
        .collect();
    let finder = rows.iter().find(|row| &*row.name == "Finder").unwrap();
    assert!(finder.listed_app && finder.app_id.is_some());
    let mut helpers = 0;
    for row in rows.iter().filter(|row| !row.listed_app) {
        let Some(main) = row.app_id.as_deref().and_then(|id| mains.get(id)) else {
            continue;
        };
        helpers += 1;
        eprintln!("{} works for {}", row.name, main.name);
        // Hidden together or not at all.
        assert_eq!(row.windows_process, main.windows_process);
    }
    eprintln!("{} applications, {helpers} helpers", mains.len());
}

/// One core kept busy here, against what the chip's own meter says the
/// processor draws at the same time.
#[test]
fn a_processs_watts_are_within_what_the_processor_draws() {
    let _guard = beside_others();
    let mut collector = Collector::new(MetaStore::inactive());
    let stop = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let mut value = 1u64;
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                value = std::hint::black_box(value.wrapping_mul(6364136223846793005) + 1);
            }
        });
        std::thread::sleep(Duration::from_millis(500));
        collector.sample();
        std::thread::sleep(Duration::from_secs(2));
        let snapshot = collector.sample();
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let own = |pid| {
            snapshot
                .processes
                .iter()
                .find(|row| row.pid == pid)
                .unwrap()
        };
        // A virtual machine and an Intel processor do not measure it.
        let Some(watts) = own(std::process::id()).power else {
            return;
        };
        assert!((0.2..40.).contains(&watts), "{watts} W");
        // Other accounts' processes have none rather than zero.
        assert_eq!(own(1).power, None);
        let sum: f32 = snapshot.processes.iter().filter_map(|row| row.power).sum();
        println!(
            "here {watts:.2} W, all own {sum:.2} W, processor {:?}",
            snapshot.hardware.power
        );
        if let Some(cores) = snapshot.hardware.power.cores {
            assert!(sum < cores * 1.3 + 1., "processes {sum} W, cores {cores} W");
        }
    });
}

#[test]
fn the_drives_come_with_their_temperature() {
    let _guard = beside_others();
    let mut collector = Collector::new(MetaStore::inactive());
    let started = std::time::Instant::now();
    let snapshot = collector.sample();
    println!("sampled in {:?}", started.elapsed());
    for disk in &snapshot.hardware.disks {
        println!(
            "{} ({}): {:?} °C, warns from {:?}",
            disk.info.model, disk.info.bus, disk.temperature, disk.temperature_warning
        );
        assert!(
            disk.temperature
                .is_none_or(|celsius| (10. ..90.).contains(&celsius))
        );
    }
}

/// The account of every process, another one's included, as `ps` names it.
#[test]
fn every_process_has_the_account_ps_tells() {
    let _guard = beside_others();
    let told = table("/bin/ps", &["-axo", "pid=,state=,user="]);
    let mut compared = 0;
    for (pid, fields) in &told {
        let Some(user) = process_details(*pid, ProcessBirthMs::PENDING).user else {
            // Ended since, or a zombie.
            continue;
        };
        // `ps` cuts a long name to its column.
        assert!(user.starts_with(&fields[1]), "{pid}: {user}, {fields:?}");
        compared += 1;
    }
    assert!(
        compared * 10 > told.len() * 9,
        "{compared} of {}",
        told.len()
    );
    // Another instance under the same number is not told about.
    let reused = process_details(std::process::id(), ProcessBirthMs::from_raw(1));
    assert_eq!(reused.user, None);
}

/// What the system tells of this account's processes only is there for them
/// and said to be missing for the others.
#[test]
fn command_lines_are_those_ps_tells_and_only_of_this_account() {
    let _guard = beside_others();
    let mut collector = Collector::new(MetaStore::inactive());
    let rows = collector.sample().processes;
    let told = table("/bin/ps", &["-axww", "-o", "pid=,args="]);
    let (mut same, mut compared) = (0, 0);
    for row in &rows {
        if row.coverage == Coverage::MacOther {
            assert_eq!(row.facts.command_line, None, "{}", row.name);
            assert_eq!(row.disk_read, None, "{}", row.name);
            continue;
        }
        assert_eq!(row.coverage, Coverage::MacOwn);
        let (Some(line), Some(words)) = (&row.facts.command_line, told.get(&row.pid)) else {
            continue;
        };
        // `ps` does not quote: the words are the same without them.
        let plain = |text: &str| {
            text.replace(['"', '\\'], "")
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        };
        compared += 1;
        // Some programs write over their arguments to show a state.
        same += usize::from(plain(line) == plain(&words.join(" ")));
    }
    assert!(
        compared > 20 && same * 100 >= compared * 95,
        "{same}/{compared}"
    );
    assert!(rows.iter().any(|row| row.coverage == Coverage::MacOther));
}
