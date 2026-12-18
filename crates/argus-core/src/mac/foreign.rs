//! Counters of the processes other accounts own, root's above all.
//!
//! The kernel answers `libproc`'s counters only for the caller's own
//! processes, about two thirds of those running. `/bin/ps` and `/usr/bin/top`
//! ship with macOS as setuid root and read everyone's, so nothing of Argus
//! has to run with more rights:
//!
//! - `ps` gives CPU time in 10 ms steps and takes about 10 ms, so it runs for
//!   every sample. Its memory is the resident size, which leaves out what was
//!   compressed and counts pages shared with others: WindowServer reads
//!   199 MB where Activity Monitor says 1.3 GB.
//! - `top` gives the physical footprint, Activity Monitor's "Memory". One run
//!   costs 0.3 s of CPU time, nearly all of it starting up, and each further
//!   report about 0.06 s. It therefore keeps running and reports every few
//!   seconds. It ends by itself once nobody reads its output.

use std::{
    collections::HashMap,
    io::{BufRead, BufReader},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Condvar, Mutex, MutexGuard,
        mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel},
    },
    time::{Duration, Instant},
};

use super::lock;
use crate::mac_proc::{ProcessInfo, process_lineage};

/// How long a sample waits for `ps`. Past that the sample keeps the previous
/// readings, and takes these the next time.
const TIMES_WAIT: Duration = Duration::from_millis(250);
/// A `ps` that took this long hangs: another is asked instead, so many times.
/// It runs as root, so that it cannot be ended.
const TIMES_HUNG: Duration = Duration::from_secs(30);
const TIMES_AGAIN: u32 = 3;
/// Foreground and minimum interval for the expensive footprint walk.
const FOOTPRINT_SECONDS: u64 = 5;
/// Waits before a tool that keeps running is started again after it ended,
/// then no more. One that had run for `STEADY` starts the count over.
const STEADY: Duration = Duration::from_secs(600);
const RESTARTS: [Duration; 3] = [
    Duration::from_secs(5),
    Duration::from_secs(30),
    Duration::from_secs(120),
];

/// What `ps` says of one process.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Times {
    pub(super) user_ms: u64,
    /// User and system together.
    pub(super) total_ms: u64,
    pub(super) resident: u64,
    pub(super) virtual_size: u64,
}

/// A reply can arrive several samples late. Only its original roster can
/// identify the counters, even if a later roster lists the same PID.
pub(super) struct TimesTable {
    requested: Instant,
    pub(super) at: Instant,
    rows: HashMap<(u32, i64), Times>,
}

impl TimesTable {
    fn checked(
        requested: Instant,
        before: &HashMap<u32, i64>,
        mut times: HashMap<u32, Times>,
        after: &[ProcessInfo],
    ) -> Self {
        // A PID reused while ps was running belongs to neither sample.
        let rows = after
            .iter()
            .filter(|p| before.get(&p.pid) == Some(&p.birth_ms))
            .filter_map(|p| Some(((p.pid, p.birth_ms), times.remove(&p.pid)?)))
            .collect();
        Self {
            requested,
            at: Instant::now(),
            rows,
        }
    }

    pub(super) fn get(&self, process: &ProcessInfo) -> Option<&Times> {
        self.rows.get(&(process.pid, process.birth_ms))
    }
}

/// What `top` says of one process.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Footprint {
    pub(super) bytes: u64,
    /// Percent of one processor, over the report's interval.
    pub(super) cpu: f32,
    pub(super) threads: u32,
    pub(super) total_ms: u64,
    /// The report it came with, to drop processes the later ones leave out.
    report: u64,
    /// When it was read, Unix milliseconds: an instance started later is
    /// another process under the same PID.
    pub(super) at_ms: i64,
}

/// Tells the thread of a tool to end, also while it waits to start it again.
#[derive(Default)]
pub(super) struct Stop {
    asked: Mutex<bool>,
    told: Condvar,
}

impl Stop {
    pub(super) fn ask(&self) {
        *lock(&self.asked) = true;
        self.told.notify_all();
    }

    pub(super) fn asked(&self) -> bool {
        *lock(&self.asked)
    }

    /// Waits; true as soon as it is asked to end.
    pub(super) fn within(&self, wait: Duration) -> bool {
        let asked = lock(&self.asked);
        let waited = self.told.wait_timeout_while(asked, wait, |asked| !*asked);
        *waited.unwrap_or_else(|error| error.into_inner()).0
    }
}

/// The tools write decimal points and no translated words in this locale.
pub(super) fn tool(path: &str) -> Command {
    let mut command = Command::new(path);
    command
        .env_clear()
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    command
}

// ---------------------------------------------------------------------------
// ps

/// Runs `ps` on a thread of its own, so that a run which hangs holds up one
/// sample rather than the sampling.
pub(super) struct Ps {
    ask: SyncSender<(Instant, HashMap<u32, i64>)>,
    answers: Receiver<TimesTable>,
    /// Since when an answer is due.
    asked: Option<Instant>,
    latest: Option<TimesTable>,
    /// How many hung.
    hung: u32,
}

impl Ps {
    pub(super) fn start() -> Self {
        let (ask, asks) = sync_channel(1);
        let (answer, answers) = sync_channel(1);
        let _ = std::thread::Builder::new()
            .name("argus-ps".into())
            .spawn(move || {
                while let Ok((requested, before)) = asks.recv() {
                    let times = read_times();
                    let table = TimesTable::checked(requested, &before, times, &process_lineage());
                    if answer.send(table).is_err() {
                        return;
                    }
                }
            });
        Self {
            ask,
            answers,
            asked: None,
            latest: None,
            hung: 0,
        }
    }

    /// The readings as of now, or the last ones when `ps` takes too long.
    pub(super) fn read(&mut self, processes: &[ProcessInfo]) -> Option<&TimesTable> {
        if self.hangs(Instant::now()) {
            // Its thread ends with it, should it ever: nobody is left to ask.
            *self = Self {
                latest: self.latest.take(),
                hung: self.hung + 1,
                ..Self::start()
            };
        }
        if self.asked.is_none() {
            let now = Instant::now();
            let before = processes.iter().map(|p| (p.pid, p.birth_ms)).collect();
            if self.ask.try_send((now, before)).is_ok() {
                self.asked = Some(now);
            }
        }
        if self.asked.is_some() {
            match self.answers.recv_timeout(TIMES_WAIT) {
                Ok(table) => {
                    self.asked = None;
                    // A run that failed leaves the previous readings.
                    if !table.rows.is_empty() {
                        self.latest = Some(table);
                    }
                }
                Err(RecvTimeoutError::Timeout) => {
                    crate::diagnostics::warn("process times", "ps did not answer in time");
                }
                Err(RecvTimeoutError::Disconnected) => {}
            }
        }
        self.latest.as_ref()
    }

    fn hangs(&self, now: Instant) -> bool {
        self.hung < TIMES_AGAIN
            && self
                .asked
                .is_some_and(|asked| now.saturating_duration_since(asked) >= TIMES_HUNG)
    }

    /// A delayed reply cannot tell whether a process on a newer roster ended.
    pub(super) fn answered_since(&self, started: Instant) -> bool {
        self.latest
            .as_ref()
            .is_some_and(|table| table.requested >= started)
    }
}

fn read_times() -> HashMap<u32, Times> {
    let output = tool("/bin/ps")
        .args(["-axo", "pid=,rss=,vsz=,utime=,time="])
        .output();
    match output {
        Ok(output) => String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(parse_times)
            .collect(),
        Err(error) => {
            crate::diagnostics::warn("process times", crate::diagnostics::io(&error));
            HashMap::new()
        }
    }
}

fn parse_times(line: &str) -> Option<(u32, Times)> {
    let mut fields = line.split_whitespace();
    let mut number = || fields.next()?.parse::<u64>().ok();
    let (pid, resident, virtual_size) = (number()?, number()?, number()?);
    Some((
        u32::try_from(pid).ok()?,
        Times {
            resident: resident * 1024,
            virtual_size: virtual_size * 1024,
            user_ms: milliseconds(fields.next()?)?,
            total_ms: milliseconds(fields.next()?)?,
        },
    ))
}

/// A duration as the tools write it: `[days-][hours:]minutes:seconds`, with
/// hundredths while there is room for them. Minutes are not limited to 59.
fn milliseconds(text: &str) -> Option<u64> {
    let (days, clock) = match text.split_once('-') {
        Some((days, clock)) => (days.parse::<u64>().ok()?, clock),
        None => (0, text),
    };
    let (whole, fraction) = clock.split_once('.').unwrap_or((clock, ""));
    let mut seconds = 0u64;
    for part in whole.split(':') {
        seconds = seconds
            .checked_mul(60)?
            .checked_add(part.parse::<u64>().ok()?)?;
    }
    let fraction = match fraction.len() {
        0 => 0,
        1 => fraction.parse::<u64>().ok()? * 100,
        2 => fraction.parse::<u64>().ok()? * 10,
        _ => fraction.get(..3)?.parse::<u64>().ok()?,
    };
    Some((days * 86_400 + seconds) * 1000 + fraction)
}

// ---------------------------------------------------------------------------
// top

#[derive(Default)]
struct TopState {
    seconds: u64,
    rows: Mutex<HashMap<u32, Footprint>>,
    child: Mutex<Option<Child>>,
    stopped: Stop,
}

/// A `top` that keeps reporting, and the last report of every process.
pub(super) struct Top(Arc<TopState>);

impl Top {
    pub(super) fn start() -> Self {
        Self::with_interval(FOOTPRINT_SECONDS, HashMap::new())
    }

    pub(super) fn set_interval(&mut self, seconds: u64) {
        let seconds = seconds.max(FOOTPRINT_SECONDS);
        if seconds == self.0.seconds {
            return;
        }
        // Keep the last report through startup. The old reader can no
        // longer change these rows and the new one retires missing PIDs.
        let mut rows = self.rows().clone();
        for row in rows.values_mut() {
            row.report = 0;
        }
        *self = Self::with_interval(seconds, rows);
    }

    fn with_interval(seconds: u64, rows: HashMap<u32, Footprint>) -> Self {
        let state = Arc::new(TopState {
            seconds,
            rows: Mutex::new(rows),
            ..Default::default()
        });
        let reader = state.clone();
        let _ = std::thread::Builder::new()
            .name("argus-top".into())
            .spawn(move || {
                let mut report = 0;
                keep_running("process footprints", &reader.stopped, || {
                    let ended = run(&reader, &mut report);
                    // The last report grows old with nothing to replace it.
                    lock(&reader.rows).clear();
                    ended
                });
            });
        Self(state)
    }

    pub(super) fn rows(&self) -> MutexGuard<'_, HashMap<u32, Footprint>> {
        lock(&self.0.rows)
    }
}

impl Drop for Top {
    fn drop(&mut self) {
        self.0.stopped.ask();
        if let Some(child) = lock(&self.0.child).as_mut() {
            // Its reader sees the output end, and collects it. The kernel
            // refuses the signal where `top` still runs as root; it then ends
            // at its next report, for which nobody is left to read.
            let _ = child.kill();
        }
    }
}

/// Runs a tool until it ends, and again a few times, until `stopped`.
pub(super) fn keep_running(
    what: &'static str,
    stopped: &Stop,
    mut run: impl FnMut() -> std::io::Result<()>,
) {
    let mut failures = 0;
    loop {
        let started = Instant::now();
        if let Err(error) = run() {
            crate::diagnostics::warn(what, crate::diagnostics::io(&error));
        }
        if stopped.asked() {
            return;
        }
        if started.elapsed() >= STEADY {
            failures = 0;
        }
        let Some(wait) = RESTARTS.get(failures) else {
            crate::diagnostics::warn(what, "the tool keeps ending; given up");
            return;
        };
        failures += 1;
        if stopped.within(*wait) {
            return;
        }
    }
}

/// One `top`, from its start to its end.
fn run(state: &TopState, report: &mut u64) -> std::io::Result<()> {
    let mut child = tool("/usr/bin/top")
        .args(["-l", "0", "-s", &state.seconds.to_string(), "-F", "-R"])
        .args(["-stats", "pid,mem,cpu,th,time"])
        .spawn()?;
    let output = child.stdout.take();
    *lock(&state.child) = Some(child);
    // Told to end before there was a child to end: without its output it does.
    let output = output.filter(|_| !state.stopped.asked());
    let mut read = Ok(());
    if let Some(output) = output {
        for line in BufReader::new(output).lines() {
            match line {
                Ok(line) => take(&line, report, &mut lock(&state.rows)),
                Err(error) => {
                    read = Err(error);
                    break;
                }
            }
            if state.stopped.asked() {
                break;
            }
        }
    }
    // The output is closed by now, which ends `top` if it still runs.
    let ended = lock(&state.child).take();
    if let Some(mut child) = ended {
        child.wait()?;
    }
    read
}

/// One line of `top`'s output: the first of a report's header starts the next
/// report, a process's row replaces what was known of it, and the rest of the
/// header is passed over.
fn take(line: &str, report: &mut u64, rows: &mut HashMap<u32, Footprint>) {
    if line.starts_with("Processes:") {
        // The report before this one is complete: what it left out is gone.
        let complete = *report;
        rows.retain(|_, row| row.report == complete);
        *report += 1;
    } else if let Some((pid, row)) = parse_footprint(line, *report) {
        // The first CPU percentage of a new top is always zero. The kernel
        // persists across the change and can keep its last valid percentage.
        let mut row = row;
        if pid == 0
            && *report == 1
            && let Some(previous) = rows.get(&pid)
        {
            row.cpu = previous.cpu;
        }
        rows.insert(pid, row);
    }
}

fn parse_footprint(line: &str, report: u64) -> Option<(u32, Footprint)> {
    let mut fields = line.split_whitespace();
    // `*` marks a process `top` cannot fully read.
    let pid = fields.next()?.trim_end_matches('*').parse().ok()?;
    let bytes = size(fields.next()?)?;
    let cpu = fields.next()?.parse().ok()?;
    // `941/18`: all of them, and those running.
    let threads = digits(fields.next()?)?;
    Some((
        pid,
        Footprint {
            bytes,
            cpu,
            threads,
            // Past a hundred hours it is written in words.
            total_ms: match (fields.next(), fields.next()) {
                (Some(clock), None) => milliseconds(clock).unwrap_or(0),
                (Some(hours), Some("hrs")) => hours.parse::<u64>().unwrap_or(0) * 3_600_000,
                _ => 0,
            },
            report,
            at_ms: super::now_ms(),
        },
    ))
}

fn digits(text: &str) -> Option<u32> {
    let end = text
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(text.len());
    text[..end].parse().ok()
}

/// A size such as `5712K` or `1360M+`, whose sign says how it moved since
/// the report before.
fn size(text: &str) -> Option<u64> {
    let text = text.trim_end_matches(['+', '-']);
    let end = text
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(text.len());
    let unit: u64 = match &text[end..] {
        "" | "B" => 1,
        "K" => 1 << 10,
        "M" => 1 << 20,
        "G" => 1 << 30,
        "T" => 1 << 40,
        _ => return None,
    };
    Some((text[..end].parse::<f64>().ok()? * unit as f64) as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn instance(birth_ms: i64) -> ProcessInfo {
        ProcessInfo {
            pid: 42,
            ppid: 1,
            uid: 0,
            nice: 0,
            birth_ms,
            suspended: false,
            translated: false,
            name: "example".into(),
        }
    }

    #[test]
    fn a_reused_pid_cannot_inherit_cached_or_late_ps_counters() {
        let (ask, _requests) = sync_channel(1);
        let (answer, answers) = sync_channel(1);
        let (old, new) = (instance(100), instance(200));
        let counters = Times {
            total_ms: 90_000,
            resident: 512 << 20,
            ..Times::default()
        };
        let prior = Instant::now() - Duration::from_secs(2);
        let start = Instant::now();
        let table = |at, p: &ProcessInfo, times| {
            TimesTable::checked(
                at,
                &HashMap::from([(p.pid, p.birth_ms)]),
                HashMap::from([(p.pid, times)]),
                std::slice::from_ref(p),
            )
        };
        let mut ps = Ps {
            ask,
            answers,
            asked: Some(prior),
            latest: Some(table(prior, &old, counters)),
            hung: 0,
        };
        let roster = std::slice::from_ref(&new);
        // Timeout, then the original request finally answers. Its completion
        // time is after the new roster, its contents still predate it.
        let cached = ps.read(roster).unwrap();
        assert_eq!(cached.get(&old), Some(&counters));
        assert_eq!(cached.get(&new), None);
        answer.send(table(prior, &old, counters)).unwrap();
        assert_eq!(ps.read(roster).unwrap().get(&new), None);
        assert!(!ps.answered_since(start));

        let current = Times {
            total_ms: 50,
            resident: 24 << 20,
            ..Times::default()
        };
        answer.send(table(start, &new, current)).unwrap();
        let fresh = ps.read(roster).unwrap();
        assert_eq!(fresh.get(&new), Some(&current));
        assert_eq!(fresh.get(&old), None);
        assert!(ps.answered_since(start));
    }

    #[test]
    fn pid_reuse_during_ps_discards_the_ambiguous_reading() {
        let (old, new) = (instance(100), instance(200));
        let table = TimesTable::checked(
            Instant::now(),
            &HashMap::from([(old.pid, old.birth_ms)]),
            HashMap::from([(old.pid, Times::default())]),
            std::slice::from_ref(&new),
        );
        assert_eq!(table.get(&old), None);
        assert_eq!(table.get(&new), None);
    }

    #[test]
    fn a_tool_that_waits_to_be_started_again_is_told_to_end() {
        let stop = Arc::new(Stop::default());
        let (waits, waiting) = sync_channel(1);
        let thread = {
            let stop = stop.clone();
            std::thread::spawn(move || {
                keep_running("test", &stop, || {
                    waits.send(()).unwrap();
                    Ok(())
                });
            })
        };
        waiting.recv().unwrap();
        let since = Instant::now();
        stop.ask();
        thread.join().unwrap();
        assert!(since.elapsed() < RESTARTS[0] / 2);
        assert!(stop.within(STEADY));
    }

    #[test]
    fn a_tool_that_hangs_is_asked_anew_a_few_times() {
        let mut ps = Ps::start();
        let now = Instant::now();
        assert!(!ps.hangs(now + TIMES_HUNG));
        ps.asked = Some(now);
        assert!(!ps.hangs(now + TIMES_WAIT));
        assert!(ps.hangs(now + TIMES_HUNG));
        ps.hung = TIMES_AGAIN;
        assert!(!ps.hangs(now + TIMES_HUNG));
    }

    #[test]
    fn durations_read_in_every_form_the_tools_write() {
        assert_eq!(milliseconds("0:00.03"), Some(30));
        assert_eq!(milliseconds("3335:30.67"), Some(200_130_670));
        assert_eq!(milliseconds("55:35:30"), Some(200_130_000));
        assert_eq!(milliseconds("2-01:00:00"), Some(176_400_000));
        assert_eq!(milliseconds("1:02.5"), Some(62_500));
        assert_eq!(milliseconds("-"), None);
        assert_eq!(milliseconds(""), None);
    }

    #[test]
    fn a_line_of_ps_gives_sizes_in_bytes_and_times_in_milliseconds() {
        let line = "  164 203984 489000448 1200:00.50 3335:30.67";
        assert_eq!(
            parse_times(line),
            Some((
                164,
                Times {
                    user_ms: 72_000_500,
                    total_ms: 200_130_670,
                    resident: 203_984 * 1024,
                    virtual_size: 489_000_448 * 1024,
                }
            ))
        );
        assert_eq!(parse_times(""), None);
        assert_eq!(parse_times("164 203984"), None);
    }

    #[test]
    fn sizes_read_with_their_unit_and_without_the_direction() {
        assert_eq!(size("0B"), Some(0));
        assert_eq!(size("5712K"), Some(5712 << 10));
        assert_eq!(size("1360M+"), Some(1360 << 20));
        assert_eq!(size("18M-"), Some(18 << 20));
        assert_eq!(size("1.5G"), Some(3 << 29));
        assert_eq!(size("N/A"), None);
    }

    #[test]
    fn switching_top_keeps_kernel_cpu_until_the_second_report() {
        let mut rows = HashMap::new();
        let mut report = 0;
        take("0 18M 12.5 941 01:00.00", &mut report, &mut rows);
        take("Processes: 1 total", &mut report, &mut rows);
        take("0 19M 0.0 942 01:00.01", &mut report, &mut rows);
        assert_eq!((rows[&0].cpu, rows[&0].threads), (12.5, 942));
        take("Processes: 1 total", &mut report, &mut rows);
        take("0 19M 0.0 942 01:00.01", &mut report, &mut rows);
        assert_eq!(rows[&0].cpu, 0.);
    }

    #[test]
    fn reports_replace_each_other_and_drop_ended_processes() {
        let (_, zero) = parse_footprint("2200 1M 0.0 0 00:01.00", 1).unwrap();
        assert_eq!(zero.threads, 0);
        let (mut report, mut rows) = (0, HashMap::new());
        let mut feed = |text: &str| {
            for line in text.lines() {
                take(line, &mut report, &mut rows);
            }
            rows.clone()
        };
        let first = feed(
            "Processes: 2 total, 1 running, 1 sleeping, 9 threads\n\
             2026/12/12 05:59:48\n\
             Load Avg: 3.84, 7.03, 6.04\n\
             PhysMem: 29G used (7372M wired, 3626M compressor), 6190M unused.\n\
             \n\
             PID    MEM   %CPU TIME     #TH\n\
             0      18M   0.0  941/18   17:47:17\n\
             164    1360M 12.5 29/1     123 hrs\n",
        );
        assert_eq!(first.len(), 2);
        assert_eq!((first[&0].bytes, first[&0].threads), (18 << 20, 941));
        assert_eq!(first[&0].total_ms, 64_037_000);
        assert_eq!((first[&164].cpu, first[&164].total_ms), (12.5, 442_800_000));
        // 164 ended: the next report leaves it out, and the one after it
        // knows that report to be complete.
        feed("Processes: 1 total\n0 19M+ 1.0 941/18 17:47:18\n");
        let last = feed("Processes: 1 total\n");
        assert_eq!(last.keys().collect::<Vec<_>>(), [&0]);
        assert_eq!(last[&0].bytes, 19 << 20);
    }
}
