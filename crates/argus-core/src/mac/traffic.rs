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
//! It runs in a terminal of its own, which `/usr/bin/script` opens for it.
//! Writing to anything else it holds its output back; and without any input
//! left it would spin. `script` ends when Argus does, however that happens,
//! and the kernel then hangs up on `nettop`. A `script` that ends before the
//! terminal is handed over leaves nobody to hang up on, so a shell makes sure
//! of it first and then becomes `nettop`. Argus does not open the terminal
//! itself: handing it over takes a `fork`, and a copy of a program with this
//! many threads sometimes crashes before it becomes the other program.

use std::{
    collections::HashMap,
    ffi::c_int,
    io::{BufRead, BufReader},
    process::{Child, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use super::{
    foreign::{Stop, keep_running, tool},
    lock,
};
use crate::process::ProcessRow;

/// `struct sigaction`.
#[repr(C)]
struct SignalAction {
    handler: usize,
    mask: u32,
    flags: c_int,
}

unsafe extern "C" {
    fn signal(number: c_int, handler: usize) -> usize;
    fn sigaction(number: c_int, new: *const SignalAction, old: *mut SignalAction) -> c_int;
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
    /// Includes late lines the sampler may have missed in the last report.
    before_report: Bytes,
    /// The time of the last report that had it, and of the one before the
    /// first that did.
    at: Instant,
    since: Instant,
    /// Wall time of the first report that listed this PID. A process
    /// born later cannot own the entire total.
    first_ms: i64,
    /// Wall time of the heading for this PID's latest line.
    at_ms: i64,
    report: u64,
}

#[derive(Default)]
struct Reports {
    /// How many have begun, the last of them at this time.
    count: u64,
    at: Option<Instant>,
    at_ms: i64,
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
            self.at_ms = super::now_ms();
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
            before_report: (0, 0),
            at,
            since: self.before.unwrap_or(at),
            first_ms: self.at_ms,
            at_ms: self.at_ms,
            report: self.count,
        });
        if total.report != self.count {
            total.before_report = total.bytes;
        }
        // A process that took another name in between has a line for each.
        total.bytes.0 += more.0;
        total.bytes.1 += more.1;
        total.at = at;
        total.at_ms = self.at_ms;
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
    /// Start of the interval even when a later line adds to the same report.
    from: Instant,
    rates: Bytes,
}

#[derive(Default)]
struct State {
    reports: Mutex<Reports>,
    child: Mutex<Option<Child>>,
    stopped: Stop,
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
                let_hang_up();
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
        self.state.stopped.ask();
        if let Some(child) = lock(&self.state.child).as_mut() {
            // Its reader sees the output end, and collects it.
            let _ = child.kill();
        }
    }
}

fn fill(reports: &Reports, known: &mut HashMap<u32, Known>, rows: &mut [ProcessRow]) {
    // Keep the cursor through a missed process sample, until nettop itself
    // retires the PID. Otherwise its next appearance replays all its bytes.
    known.retain(|pid, _| reports.totals.contains_key(pid));
    for row in rows {
        let Some(total) = reports.totals.get(&row.pid) else {
            continue;
        };
        let birth_ms = row.create_time.raw();
        let before = known
            .get(&row.pid)
            .filter(|last| last.total.since == total.since);
        let (bytes, from) = match before {
            // The roster can change after a heading but before its lines.
            // Keep advancing the baseline until the report covers this PID.
            _ if birth_ms > total.at_ms => (total.bytes, total.at),
            // A fresh report immediately following the old instance can
            // already contain the new one's first traffic.
            Some(last) if last.total.at_ms < birth_ms => {
                if total.report == last.total.report + 1 {
                    (total.before_report, last.total.at)
                } else {
                    (total.bytes, total.at)
                }
            }
            Some(last) if last.birth_ms != birth_ms => (total.bytes, total.at),
            Some(last) if last.total.report == total.report => {
                if last.total.bytes == total.bytes {
                    (row.net_received, row.net_sent) = last.rates;
                    row.sampled.traffic_over = Some(Duration::ZERO);
                    continue;
                }
                // An exec can leave more than one line for this PID.
                // Deliver the remainder now, even if this is the last report.
                (last.total.bytes, last.from)
            }
            Some(last) => (last.total.bytes, last.total.at),
            None if birth_ms > total.first_ms => (total.bytes, total.at),
            None => ((0, 0), total.since),
        };
        let (rates, over) = rate(bytes, total.bytes, from, total.at);
        (row.net_received, row.net_sent) = rates;
        row.sampled.traffic_over = Some(over);
        known.insert(
            row.pid,
            Known {
                birth_ms,
                total: *total,
                from,
                rates,
            },
        );
    }
}

/// The bytes a second, and the time they are over.
fn rate(before: Bytes, after: Bytes, from: Instant, to: Instant) -> (Bytes, Duration) {
    let over = to.saturating_duration_since(from);
    if over.is_zero() {
        return ((0, 0), over);
    }
    let per_second =
        |before: u64, after: u64| (after.saturating_sub(before) as f64 / over.as_secs_f64()) as u64;
    let rates = (per_second(before.0, after.0), per_second(before.1, after.1));
    (rates, over)
}

/// Becomes the program it is given if `script`, its parent, still runs. The
/// terminal is its own by then: from here on the kernel ends it with it.
const WHILE_SCRIPT_RUNS: &str = r#"kill -0 "$PPID" 2>/dev/null && exec "$@""#;

/// `nettop` in a terminal, its reports to be read from the output.
fn start() -> std::io::Result<Child> {
    tool("/usr/bin/script")
        .args(["-q", "/dev/null", "/bin/sh", "-c", WHILE_SCRIPT_RUNS, "sh"])
        .arg("/usr/bin/nettop")
        .args(["-P", "-x", "-n", "-L", "0", "-s", "1"])
        .args(["-J", "bytes_in,bytes_out"])
        // Held open: the end of its input is passed on to `nettop`.
        .stdin(Stdio::piped())
        .spawn()
}

/// One `nettop`, from its start to its end.
fn run(state: &State) -> std::io::Result<()> {
    let mut child = start()?;
    let Some(output) = child.stdout.take() else {
        return Ok(());
    };
    *lock(&state.child) = Some(child);
    let mut read = Ok(());
    // Told to end before there was a child to end: no line is waited for.
    let output = (!state.stopped.asked()).then_some(output);
    for line in output.into_iter().flat_map(|o| BufReader::new(o).lines()) {
        if state.stopped.asked() {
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

/// Argus may have been started with the hang-up signal ignored (`nohup`),
/// which the programs it starts would inherit, and `nettop` would not end
/// with its terminal. A signal that is handled is at its default in them, so
/// Argus goes on ignoring it by a handler that does nothing.
fn let_hang_up() {
    const HANG_UP: c_int = 1;
    const IGNORE: usize = 1;
    extern "C" fn nothing(_: c_int) {}
    let mut now = std::mem::MaybeUninit::<SignalAction>::zeroed();
    // SAFETY: the structure is the system's, and the handler touches nothing.
    unsafe {
        // Only asked: ignoring it even for a moment would be passed on to
        // what another thread starts in that moment.
        if sigaction(HANG_UP, std::ptr::null(), now.as_mut_ptr()) == 0
            && now.assume_init().handler == IGNORE
        {
            signal(HANG_UP, nothing as extern "C" fn(c_int) as usize);
        }
    }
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

    /// The `nettop`s nobody waits for any more.
    fn abandoned() -> Vec<u32> {
        crate::mac_proc::process_lineage()
            .into_iter()
            .filter(|process| process.ppid == 1 && process.name == "nettop")
            .map(|process| process.pid)
            .collect()
    }

    /// Whether no other is left soon: what has been hung up on takes a moment
    /// to end.
    fn all_end(before: &[u32]) -> bool {
        (0..60).any(|_| {
            std::thread::sleep(Duration::from_millis(50));
            abandoned().iter().all(|pid| before.contains(pid))
        })
    }

    #[test]
    fn none_is_left_running_however_early_its_terminal_goes() {
        let before = abandoned();
        for tenths in 0..60 {
            let mut child = start().unwrap();
            std::thread::sleep(Duration::from_micros(tenths * 100));
            child.kill().unwrap();
            child.wait().unwrap();
        }
        assert!(all_end(&before), "{:?}, before {before:?}", abandoned());
    }

    #[test]
    fn none_is_left_running_where_several_start_at_once() {
        let before = abandoned();
        for _ in 0..12 {
            std::thread::scope(|scope| {
                for _ in 0..8 {
                    scope.spawn(|| {
                        let traffic = Traffic::start();
                        std::thread::sleep(Duration::from_millis(40));
                        drop(traffic);
                    });
                }
            });
        }
        assert!(all_end(&before), "{:?}, before {before:?}", abandoned());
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
    fn one_pid_does_not_give_a_later_process_its_traffic() {
        let start = Instant::now();
        let at = |sec| start + Duration::from_secs(sec);
        let (mut reports, mut known) = (Reports::default(), HashMap::new());
        feed(&mut reports, at(0), &["old.49,0,0,"]);
        feed(&mut reports, at(1), &["old.49,500,0,"]);
        feed(&mut reports, at(2), &["old.49,1000,0,"]);
        let mut read = |reports: &Reports, born: i64| {
            let mut row = ProcessRow {
                pid: 49,
                create_time: born.into(),
                ..Default::default()
            };
            fill(reports, &mut known, std::slice::from_mut(&mut row));
            (row.net_received, row.sampled.traffic_over)
        };
        assert_eq!(read(&reports, 1000), (500, Some(Duration::from_secs(2))));
        assert_eq!(read(&reports, 12000), (0, Some(Duration::ZERO)));
        assert_eq!(read(&reports, 12000), (0, Some(Duration::ZERO)));
        feed(&mut reports, at(3), &["new.49,90,0,"]);
        assert_eq!(read(&reports, 12000), (90, Some(Duration::from_secs(1))));
        // No previous roster entry, but the report predates this instance.
        let born = reports.totals[&49].first_ms + 1;
        assert_eq!(
            rates(&reports, &mut HashMap::new(), &[(49, born)]),
            [(0, 0)]
        );
    }

    #[test]
    fn reusing_a_pid_during_a_report_never_credits_its_late_rows() {
        let (mut reports, mut known) = (Reports::default(), HashMap::new());
        let start = Instant::now();
        let at = |t| start + Duration::from_secs(t);
        feed(&mut reports, at(0), &["old.42,0,0,"]);
        feed(&mut reports, at(1), &["old.42,500,0,"]);
        assert_eq!(rates(&reports, &mut known, &[(42, 1)]), [(500, 0)]);
        reports.take(HEADING, at(2));
        let born = reports.at_ms + 1;
        let new = [(42, born)];
        assert_eq!(rates(&reports, &mut known, &new), [(0, 0)]);
        reports.take("old.42,1200,50,", at(2));
        assert_eq!(rates(&reports, &mut known, &new), [(0, 0)]);
        // One more line for the old program arrives after the roster poll.
        reports.take("late.42,880,32,", at(2));
        // The next report really is the new instance's first second.
        reports.take(HEADING, at(3));
        reports.at_ms = born + 999;
        reports.take("new.42,90,25,", at(3));
        assert_eq!(rates(&reports, &mut known, &new), [(90, 25)]);
    }

    #[test]
    fn a_pid_reused_between_reports_keeps_its_first_fresh_bytes() {
        let (mut reports, mut known) = (Reports::default(), HashMap::new());
        let start = Instant::now();
        let at = |t| start + Duration::from_secs(t);
        feed(&mut reports, at(0), &["old.42,0,0,"]);
        feed(&mut reports, at(1), &["old.42,500,0,"]);
        assert_eq!(rates(&reports, &mut known, &[(42, 1)]), [(500, 0)]);
        let born = reports.at_ms + 1;
        reports.take(HEADING, at(2));
        reports.at_ms = born + 999;
        reports.take("new.42,70,24,", at(2));
        assert_eq!(rates(&reports, &mut known, &[(42, born)]), [(70, 24)]);
    }

    #[test]
    fn reading_between_lines_of_the_same_pid_loses_no_bytes() {
        for split in [false, true] {
            let start = Instant::now();
            let at = |sec| start + Duration::from_secs(sec);
            let (mut reports, mut known) = (Reports::default(), HashMap::new());
            let mut read = |reports: &Reports| {
                let mut row = ProcessRow {
                    pid: 49,
                    create_time: 1.into(),
                    ..Default::default()
                };
                fill(reports, &mut known, std::slice::from_mut(&mut row));
                let over = row.sampled.traffic_over.unwrap_or_default().as_secs();
                (row.net_received * over, row.net_sent * over)
            };
            for t in 0..2 {
                feed(&mut reports, at(t), &["old.49,0,0,"]);
                assert_eq!(read(&reports), (0, 0));
            }
            feed(&mut reports, at(2), &["old.49,100,15,"]);
            let first = if split { read(&reports) } else { (0, 0) };
            reports.take("new.49,900,87,", at(2));
            let last = read(&reports);
            assert_eq!((first.0 + last.0, first.1 + last.1), (1000, 102));
            assert_eq!(read(&reports), (0, 0));
            feed(&mut reports, at(3), &["old.49,100,15,", "new.49,900,87,"]);
            assert_eq!(read(&reports), (0, 0));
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
    fn a_rate_tells_the_time_it_is_over() {
        let start = Instant::now();
        let at = |seconds: u64| start + Duration::from_secs(seconds);
        let (mut reports, mut known) = (Reports::default(), HashMap::new());
        let mut over = |reports: &Reports| {
            let mut rows = [1, 2].map(|pid| ProcessRow {
                pid,
                create_time: 5.into(),
                ..ProcessRow::default()
            });
            fill(reports, &mut known, &mut rows);
            rows.map(|row| row.sampled.traffic_over.map(|over| over.as_secs()))
        };
        feed(&mut reports, at(0), &["a.1,0,0,"]);
        feed(&mut reports, at(1), &["a.1,0,0,"]);
        // `nettop` says nothing of the other.
        assert_eq!(over(&reports), [Some(1), None]);
        feed(&mut reports, at(2), &["a.1,0,0,"]);
        feed(&mut reports, at(4), &["a.1,0,0,"]);
        assert_eq!(over(&reports), [Some(3), None]);
        // No report since: what it repeats is not to be counted again.
        assert_eq!(over(&reports), [Some(0), None]);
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
