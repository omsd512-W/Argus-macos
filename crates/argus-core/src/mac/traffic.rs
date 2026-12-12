//! The network traffic of each process, as `/usr/bin/nettop` counts it.
//!
//! The kernel keeps the bytes of every connection, but tells a program
//! without Apple's entitlement only about those of its own account, which
//! leaves out what carries most of the traffic on many machines: the daemon
//! of a VPN or a proxy. `nettop` ships with macOS and has it. It keeps
//! running and reports each process's total every second, connections
//! since closed included, for about 0.7 % of one processor. Traffic on the
//! loopback interface counts too, as it does on Windows.
//!
//! It runs in a terminal of its own. Writing to anything else it holds its
//! output back; and as the terminal goes with Argus however that ends, the
//! kernel then hangs up on `nettop`, which without any input left would spin.

use std::{
    collections::HashMap,
    ffi::{c_char, c_int, c_ulong, c_void},
    fs::File,
    io::{BufRead, BufReader, Error},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::process::CommandExt,
    },
    process::{Child, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

use super::{
    foreign::{keep_running, tool},
    lock,
};
use crate::process::ProcessRow;

unsafe extern "C" {
    fn openpty(
        master: *mut c_int,
        slave: *mut c_int,
        name: *mut c_char,
        settings: *const c_void,
        size: *const c_void,
    ) -> c_int;
    fn fcntl(fd: c_int, command: c_int, ...) -> c_int;
    fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
    fn setsid() -> c_int;
    fn signal(number: c_int, handler: usize) -> usize;
}

/// The reports a new `nettop` takes to tell of every process there is. What
/// turns up first in a later one has had all its traffic since the last.
const SETTLED: u64 = 2;

/// Received and sent bytes.
type Bytes = (u64, u64);

/// One process's traffic since the first report that had it.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Total {
    bytes: Bytes,
    /// The time of the last report that had it, and of the one before the
    /// first that did.
    at: Instant,
    since: Instant,
    report: u64,
}

#[derive(Default)]
struct Reports {
    /// How many have begun, the last of them at this time.
    count: u64,
    at: Option<Instant>,
    before: Option<Instant>,
    /// By name and PID, what `nettop` last said, and in which report.
    said: HashMap<String, (Bytes, u64)>,
    totals: HashMap<u32, Total>,
}

impl Reports {
    /// One line of output: the heading starts a report, and each other line
    /// is a process, as `name.pid,received,sent,`.
    fn take(&mut self, line: &str, now: Instant) {
        if line.starts_with(",bytes_in") {
            // The report before this one is complete: what it left out ended.
            let complete = self.count;
            self.said.retain(|_, (_, report)| *report == complete);
            self.totals.retain(|_, total| total.report == complete);
            self.count += 1;
            self.before = self.at.replace(now);
            return;
        }
        let (Some(at), Some((label, pid, bytes))) = (self.at, parse(line)) else {
            return;
        };
        let more = match self.said.get(label) {
            Some(((received, sent), _)) if bytes.0 >= *received && bytes.1 >= *sent => {
                (bytes.0 - received, bytes.1 - sent)
            }
            // Counted from the start again.
            Some(_) => bytes,
            None if self.count > SETTLED => bytes,
            None => (0, 0),
        };
        match self.said.get_mut(label) {
            Some(said) => *said = (bytes, self.count),
            None => {
                self.said.insert(label.to_owned(), (bytes, self.count));
            }
        }
        let total = self.totals.entry(pid).or_insert(Total {
            bytes: (0, 0),
            at,
            since: self.before.unwrap_or(at),
            report: self.count,
        });
        // A process that took another name in between has a line for each.
        total.bytes.0 += more.0;
        total.bytes.1 += more.1;
        total.at = at;
        total.report = self.count;
    }
}

/// The name may have dots, commas and spaces of its own.
fn parse(line: &str) -> Option<(&str, u32, Bytes)> {
    let mut fields = line.trim_end().trim_end_matches(',').rsplitn(3, ',');
    let sent = fields.next()?.parse().ok()?;
    let received = fields.next()?.parse().ok()?;
    let label = fields.next()?;
    let (_, pid) = label.rsplit_once('.')?;
    Some((label, pid.parse().ok()?, (received, sent)))
}

/// An instance's total at the last sample, and the rates it had then.
struct Known {
    birth_ms: i64,
    total: Total,
    rates: Bytes,
}

#[derive(Default)]
struct State {
    reports: Mutex<Reports>,
    child: Mutex<Option<Child>>,
    stopped: AtomicBool,
}

/// A `nettop` that keeps reporting, and the rates from one sample to the next.
pub(super) struct Traffic {
    state: Arc<State>,
    known: HashMap<u32, Known>,
}

impl Traffic {
    pub(super) fn start() -> Self {
        let state = Arc::new(State::default());
        let reader = state.clone();
        let _ = std::thread::Builder::new()
            .name("argus-nettop".into())
            .spawn(move || {
                keep_running("process traffic", &reader.stopped, || {
                    let ended = run(&reader);
                    // A new one counts from the start.
                    *lock(&reader.reports) = Reports::default();
                    ended
                });
            });
        Self {
            state,
            known: HashMap::new(),
        }
    }

    /// Fills in the processes' rates; false while there are none to tell.
    pub(super) fn fill(&mut self, rows: &mut [ProcessRow]) -> bool {
        let reports = lock(&self.state.reports);
        if reports.count < SETTLED {
            self.known.clear();
            return false;
        }
        fill(&reports, &mut self.known, rows);
        true
    }
}

impl Drop for Traffic {
    fn drop(&mut self) {
        self.state.stopped.store(true, Ordering::Release);
        if let Some(child) = lock(&self.state.child).as_mut() {
            // Its reader sees the output end, and collects it.
            let _ = child.kill();
        }
    }
}

fn fill(reports: &Reports, known: &mut HashMap<u32, Known>, rows: &mut [ProcessRow]) {
    let mut now = HashMap::with_capacity(reports.totals.len());
    for row in rows {
        let Some(total) = reports.totals.get(&row.pid) else {
            continue;
        };
        let birth_ms = row.create_time.raw();
        let before = known
            .remove(&row.pid)
            .filter(|known| known.birth_ms == birth_ms && known.total.since == total.since);
        let rates = match before {
            // No report since: sampling is faster than `nettop`.
            Some(known) if known.total.at == total.at => known.rates,
            Some(known) => rate(known.total.bytes, total.bytes, known.total.at, total.at),
            None => rate((0, 0), total.bytes, total.since, total.at),
        };
        (row.net_received, row.net_sent) = rates;
        now.insert(
            row.pid,
            Known {
                birth_ms,
                total: *total,
                rates,
            },
        );
    }
    *known = now;
}

fn rate(before: Bytes, after: Bytes, from: Instant, to: Instant) -> Bytes {
    let seconds = to.saturating_duration_since(from).as_secs_f64();
    if seconds <= 0. {
        return (0, 0);
    }
    let per_second =
        |before: u64, after: u64| (after.saturating_sub(before) as f64 / seconds) as u64;
    (per_second(before.0, after.0), per_second(before.1, after.1))
}

/// One `nettop`, from its start to its end.
fn run(state: &State) -> std::io::Result<()> {
    let (master, slave) = terminal()?;
    let mut command = tool("/usr/bin/nettop");
    command
        .args(["-P", "-x", "-n", "-L", "0", "-s", "1"])
        .args(["-J", "bytes_in,bytes_out"])
        .stdin(Stdio::from(slave.try_clone()?))
        .stdout(Stdio::from(slave));
    // SAFETY: only system calls that are safe between `fork` and `exec`.
    unsafe { command.pre_exec(attach) };
    let child = command.spawn()?;
    // It holds the last other end of the terminal, whose end is then its own.
    drop(command);
    *lock(&state.child) = Some(child);
    let mut read = Ok(());
    for line in BufReader::new(File::from(master)).lines() {
        if state.stopped.load(Ordering::Acquire) {
            break;
        }
        match line {
            Ok(line) => lock(&state.reports).take(&line, Instant::now()),
            Err(error) => {
                read = Err(error);
                break;
            }
        }
    }
    let ended = lock(&state.child).take();
    if let Some(mut child) = ended {
        let _ = child.kill();
        child.wait()?;
    }
    read
}

/// The two ends of a new terminal: Argus's, and the one for `nettop`.
fn terminal() -> std::io::Result<(OwnedFd, OwnedFd)> {
    const SET_FLAGS: c_int = 2;
    const CLOSE_ON_EXEC: c_int = 1;
    let (mut master, mut slave) = (-1, -1);
    let (name, default) = (std::ptr::null_mut(), std::ptr::null());
    if unsafe { openpty(&mut master, &mut slave, name, default, default) } != 0 {
        return Err(Error::last_os_error());
    }
    let ends = unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
    for end in [&ends.0, &ends.1] {
        // Another program that kept Argus's end would keep the terminal.
        if unsafe { fcntl(end.as_raw_fd(), SET_FLAGS, CLOSE_ON_EXEC) } != 0 {
            return Err(Error::last_os_error());
        }
    }
    Ok(ends)
}

/// In the new process: makes the terminal at its input the one it is
/// controlled by, so that it is told when that hangs up.
fn attach() -> std::io::Result<()> {
    const HANG_UP: c_int = 1;
    const DEFAULT: usize = 0;
    const CONTROL_TERMINAL: c_ulong = 0x2000_7461;
    unsafe {
        // Argus may have been started with it ignored (`nohup`).
        signal(HANG_UP, DEFAULT);
        if setsid() < 0 || ioctl(0, CONTROL_TERMINAL, 0) != 0 {
            return Err(Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const HEADING: &str = ",bytes_in,bytes_out,";

    fn feed(reports: &mut Reports, at: Instant, lines: &[&str]) {
        reports.take(HEADING, at);
        for line in lines {
            reports.take(line, at);
        }
    }

    fn rates(
        reports: &Reports,
        known: &mut HashMap<u32, Known>,
        processes: &[(u32, i64)],
    ) -> Vec<Bytes> {
        let mut rows: Vec<ProcessRow> = processes
            .iter()
            .map(|(pid, birth)| ProcessRow {
                pid: *pid,
                create_time: (*birth).into(),
                ..ProcessRow::default()
            })
            .collect();
        fill(reports, known, &mut rows);
        rows.iter()
            .map(|row| (row.net_received, row.net_sent))
            .collect()
    }

    #[test]
    fn a_line_names_a_process_and_its_bytes() {
        assert_eq!(
            parse("proxy-core.1043,695784094,1619075788,"),
            Some(("proxy-core.1043", 1043, (695_784_094, 1_619_075_788)))
        );
        assert_eq!(parse("a, b.c d.7,1,2,\r"), Some(("a, b.c d.7", 7, (1, 2))));
        for line in [HEADING, "", "nettop: error", "a.b,1,2,", "a.1,,2,"] {
            assert_eq!(parse(line), None, "{line}");
        }
    }

    #[test]
    fn rates_come_from_the_time_between_reports() {
        let start = Instant::now();
        let at = |tenths: u64| start + Duration::from_millis(tenths * 100);
        let (mut reports, mut known) = (Reports::default(), HashMap::new());
        let processes = [(1, 5), (2, 6)];
        // What was sent before is no rate.
        feed(&mut reports, at(0), &["old.1,1000,9000,"]);
        feed(&mut reports, at(10), &["old.1,1000,9000,"]);
        assert_eq!(rates(&reports, &mut known, &processes), [(0, 0), (0, 0)]);
        // Two seconds for one process; the other's first second.
        feed(&mut reports, at(20), &["old.1,3000,9000,"]);
        feed(&mut reports, at(30), &["old.1,5000,9100,", "new.2,700,70,"]);
        let both = [(2000, 50), (700, 70)];
        assert_eq!(rates(&reports, &mut known, &processes), both);
        // A faster sample repeats them.
        assert_eq!(rates(&reports, &mut known, &processes), both);
        // One that was taken as a report came in leaves nothing out.
        reports.take(HEADING, at(40));
        reports.take("old.1,5500,9100,", at(40));
        assert_eq!(
            rates(&reports, &mut known, &processes),
            [(500, 0), (700, 70)]
        );
        reports.take("new.2,900,70,", at(40));
        feed(&mut reports, at(50), &["old.1,5500,9100,", "new.2,900,70,"]);
        assert_eq!(rates(&reports, &mut known, &processes), [(0, 0), (100, 0)]);
    }

    #[test]
    fn another_process_or_count_starts_over() {
        let start = Instant::now();
        let at = |seconds: u64| start + Duration::from_secs(seconds);
        let (mut reports, mut known) = (Reports::default(), HashMap::new());
        for second in 0..3 {
            feed(&mut reports, at(second), &["a.1,1000,0,"]);
        }
        assert_eq!(rates(&reports, &mut known, &[(1, 5)]), [(0, 0)]);
        feed(&mut reports, at(3), &["a.1,300,0,"]);
        assert_eq!(rates(&reports, &mut known, &[(1, 5)]), [(300, 0)]);
        // Its connections closed, and it opened others.
        feed(&mut reports, at(4), &[]);
        feed(&mut reports, at(5), &[]);
        assert!(reports.totals.is_empty() && reports.said.is_empty());
        assert_eq!(rates(&reports, &mut known, &[(1, 5)]), [(0, 0)]);
        feed(&mut reports, at(6), &["a.1,40,2,"]);
        assert_eq!(rates(&reports, &mut known, &[(1, 5)]), [(40, 2)]);
        // A program that became another keeps both lines.
        feed(&mut reports, at(7), &["a.1,40,2,", "b.1,7,0,"]);
        feed(&mut reports, at(8), &["a.1,40,2,", "b.1,9,0,"]);
        feed(&mut reports, at(9), &["a.1,40,2,", "b.1,9,0,"]);
        assert_eq!(rates(&reports, &mut known, &[(1, 5)]), [(3, 0)]);
    }
}
