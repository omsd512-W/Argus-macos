//! What the processes of a frame used, each reading counted for as long as it
//! covers. macOS only: the Windows build keeps upstream's means over the
//! samples.
//!
//! A rate is over the time since the reading before it, and a frame has no
//! fixed number of those: two or three at 2 s, others in between when a sample
//! is asked for, fewer once the window is out of sight, and the last frame ends
//! when Argus does. Taken for equal parts of their frame, they would make the
//! same 16 MiB 13 at one moment and 20 at another.
//!
//! - Bytes are recorded whole and once. A frame has all its samples read,
//!   divided by its own length, which the readers multiply by again. The frame
//!   in which the cadence changes can have less time sampled than it is long,
//!   or more, and then tells a lower or a higher rate than there was.
//! - Of the processor, the graphics and the power a frame has the mean, never
//!   above the highest reading. A process that was not listed did nothing; the
//!   time one was listed without being read is left out.
//! - A sample counts in the frame it was taken in, as it does for the system's
//!   readings. Where a frame's samples cover more than its length and the next
//!   one's will cover less, as every second one's do at 2 s, the surplus goes
//!   to the next: what goes on evenly is recorded evenly.
use super::*;
use std::time::Duration;

/// A surplus below this is left where it is. No cadence is kept to the
/// millisecond.
const LEAST_SURPLUS_MS: f64 = 100.;
/// Past this the time that passed says nothing of what a sample covers.
const LONGEST_STEP_MS: i64 = 60_000;
/// How far the time of day and the time awake may drift apart before the Mac
/// is taken to have slept, or its clock to have been set (`index::gap`).
const CLOCKS_APART_MS: u64 = 2_000;

/// The processor, the graphics and the power.
type Levels = [f64; 3];

/// Rates, each times the milliseconds it was over.
#[derive(Clone, Copy, Default)]
struct Amount {
    levels: Levels,
    /// I/O, network, disk reads and disk writes.
    bytes: [f64; 4],
    /// The time it was listed without being read.
    unread: f64,
}

impl Amount {
    fn add(&mut self, other: &Self, times: f64) {
        for (sum, more) in self.levels.iter_mut().zip(other.levels) {
            *sum += more * times;
        }
        for (sum, more) in self.bytes.iter_mut().zip(other.bytes) {
            *sum += more * times;
        }
        self.unread += other.unread * times;
    }
}

/// How long it is since the sample before.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Step {
    /// None for a recording's first sample, and for one that comes so late
    /// that the time in between says nothing.
    ms: Option<f64>,
    /// Argus ran all that time.
    pub(super) unbroken: bool,
}

/// Tells the steps from one sample to the next.
#[derive(Default)]
pub(super) struct Pace {
    /// The time awake at the last sample, for a recorder that the sampler
    /// feeds as it goes.
    awake: Option<i64>,
}

impl Pace {
    /// `awake` is the time awake now, where `ts` is now.
    pub(super) fn step(&mut self, ts: i64, before: Option<i64>, awake: Option<i64>) -> Step {
        let ran = awake.zip(self.awake).map(|(now, then)| now - then);
        self.awake = awake;
        let passed = before.map(|before| ts.saturating_sub(before));
        let ms = |ms: i64| Some(ms.max(0) as f64);
        match (passed, ran) {
            (None, _) => Step {
                ms: None,
                unbroken: false,
            },
            (Some(passed), Some(ran)) if passed.abs_diff(ran) > CLOCKS_APART_MS => Step {
                ms: ms(ran),
                unbroken: false,
            },
            (Some(passed), Some(_)) => Step {
                ms: ms(passed),
                unbroken: passed <= LONGEST_STEP_MS,
            },
            (Some(passed), None) => Step {
                ms: ms(passed).filter(|_| passed <= LONGEST_STEP_MS),
                unbroken: false,
            },
        }
    }
}

/// The time a window's samples cover.
#[derive(Default)]
pub(super) struct Covered {
    ms: f64,
    /// The part of the last one.
    last: f64,
    /// The window has the recording's first sample. What that covers was
    /// before: it stands for the time the others leave.
    first: bool,
    /// What goes to the next window.
    surplus: f64,
    settled: bool,
}

impl Covered {
    fn take(&mut self, step: Step) {
        self.last = step.ms.unwrap_or(0.);
        self.ms += self.last;
        self.first |= step.ms.is_none();
    }
}

/// One process's part in a window.
#[derive(Default)]
pub(super) struct Spent {
    /// What the recording's first sample read, as rates, and the milliseconds
    /// they were over.
    first: Option<Box<(Amount, f64)>>,
    earlier: Amount,
    /// What the last sample that listed it adds, and which of the window's
    /// that was.
    last: Amount,
    sample: u32,
    highest: Levels,
    /// The last two readings.
    now: Levels,
    before: Levels,
    /// It runs on into the next window, with this part of `last`.
    goes_on: Option<f64>,
}

/// What the sample that begins the next window tells of a process.
#[derive(Clone, Copy)]
enum Next {
    Read(Levels),
    /// It runs on, but was not read.
    Listed,
    Gone,
    /// There is no such sample: the window is the last.
    None,
}

fn ms(over: Option<Duration>) -> Option<f64> {
    over.map(|over| over.as_secs_f64() * 1000.)
}

/// The row has a reading of this sample.
fn read(p: &crate::ProcessRow) -> bool {
    !(p.stale || p.sample_reused || p.counters_pending)
        && p.sampled.counters_over != Some(Duration::ZERO)
}

fn levels(p: &crate::ProcessRow) -> Levels {
    [p.cpu, p.gpu, p.power.unwrap_or_default()]
        .map(|level| if level.is_finite() { level.into() } else { 0. })
}

impl Spent {
    /// Adds the window's sample number `sample`, `step` after the one before.
    fn take(&mut self, p: &crate::ProcessRow, step: Step, sample: u32, groups: RecordGroups) {
        let counters = ms(p.sampled.counters_over);
        let (read, levels) = (read(p), levels(p));
        // A recording's first sample is weighed when the window is complete.
        let time = step.ms.unwrap_or(1.);
        let over = step.ms.and(counters).unwrap_or(time);
        let network = step.ms.and(ms(p.sampled.traffic_over)).unwrap_or(time);
        let mut amount = Amount::default();
        if read {
            amount.levels = [levels[0] * over, levels[1] * time, levels[2] * over];
            let io = p.io_read as f64 + p.io_write as f64 + p.io_other as f64;
            amount.bytes[0] = io * over;
            if groups.process_disk {
                amount.bytes[2] = p.disk_read.unwrap_or_default() as f64 * over;
                amount.bytes[3] = p.disk_write.unwrap_or_default() as f64 * over;
            }
            self.before = self.now;
            self.now = levels;
            for (highest, level) in self.highest.iter_mut().zip(levels) {
                *highest = highest.max(level);
            }
        } else {
            amount.unread = time;
        }
        if groups.process_network {
            amount.bytes[1] = (p.net_sent as f64 + p.net_received as f64) * network;
        }
        self.sample = sample;
        if step.ms.is_none() {
            self.before = self.now;
            self.first = Some(Box::new((amount, counters.unwrap_or(f64::INFINITY))));
            return;
        }
        self.earlier
            .add(&std::mem::replace(&mut self.last, amount), 1.);
        if read {
            // Longer than since the last sample: it has what that missed.
            self.earlier.unread = (self.earlier.unread - (over - time).max(0.)).max(0.);
        }
    }

    /// Keeps only what the next window starts with; false where there is
    /// nothing to keep.
    fn start_over(&mut self) -> bool {
        let Some(part) = self.goes_on.take() else {
            return false;
        };
        let mut earlier = Amount::default();
        earlier.add(&self.last, part);
        *self = Self {
            earlier,
            highest: if part > 0. {
                self.now
            } else {
                Levels::default()
            },
            now: self.now,
            before: self.before,
            ..Self::default()
        };
        true
    }
}

impl ProcAcc {
    /// Adds the window's sample number `sample`.
    pub(super) fn spend(
        &mut self,
        p: &crate::ProcessRow,
        step: Step,
        sample: u32,
        groups: RecordGroups,
    ) {
        self.spent.take(p, step, sample, groups);
    }

    /// What it used in a window `length` milliseconds long that has `samples`,
    /// as the frame is written with: means, and bytes with the time they are
    /// over. `next` tells of the sample that begins the next window.
    fn settle(&mut self, length: f64, covered: &Covered, samples: u32, next: Next) {
        let spent = &mut self.spent;
        let listed_to_the_end = spent.sample == samples;
        let surplus = match next {
            Next::Read(_) if listed_to_the_end => covered.surplus,
            _ => 0.,
        };
        let part = if surplus > 0. {
            surplus / covered.last
        } else {
            0.
        };
        let goes_on = listed_to_the_end && matches!(next, Next::Read(_) | Next::Listed);
        spent.goes_on = goes_on.then_some(part);
        let mut total = spent.earlier;
        total.add(&spent.last, 1. - part);
        let mut time = covered.ms - surplus;
        let mut lacking = (length - time).max(0.);
        if covered.first {
            let standing_for = std::mem::take(&mut lacking);
            time += standing_for;
            if let Some((rates, over)) = spent.first.as_deref() {
                let counted = standing_for.min(*over);
                total.add(rates, counted);
                lacking = standing_for - counted;
            }
        }
        if listed_to_the_end && lacking > 0. {
            // The sample that covers this time counts elsewhere. What goes on
            // evenly did here as before and after; a burst did not.
            let other = match next {
                Next::Read(levels) => levels,
                Next::Listed | Next::Gone => Levels::default(),
                Next::None => spent.before,
            };
            for ((sum, now), other) in total.levels.iter_mut().zip(spent.now).zip(other) {
                *sum += lacking * now.min(other);
            }
        }
        let unread = if time > 0. { total.unread / time } else { 0. };
        let was_read = length * (1. - unread);
        let level = |i: usize| {
            if was_read < 1. {
                return spent.now[i];
            }
            (total.levels[i] / was_read).min(spent.highest[i])
        };
        let (cpu, gpu, power) = (level(0), level(1), level(2));
        if self.gpu > 0. {
            self.gpu_shares.scale(gpu / self.gpu);
        } else {
            self.gpu_shares = GpuShares::untold(gpu);
        }
        (self.cpu, self.gpu) = (cpu, gpu);
        if self.power.n > 0 {
            self.power = Mean { sum: power, n: 1 };
        }
        // Over whole seconds the numbers written stay short.
        let (times, over) = if length % 1000. == 0. {
            (1., length / 1000.)
        } else {
            (1000., length)
        };
        let [io, net, read, written] = total.bytes.map(|amount| (amount / 1000.).round() * times);
        (self.io, self.net) = (io, net);
        for (mean, sum) in [(&mut self.disk_read, read), (&mut self.disk_write, written)] {
            if mean.n > 0 {
                *mean = Mean {
                    sum,
                    n: over as u32,
                };
            }
        }
        self.bytes_over = Some(over);
    }

    /// Keeps of the process only what the next window starts with; false
    /// where it does not run on into that.
    pub(super) fn start_over(&mut self) -> bool {
        let mut spent = std::mem::take(&mut self.spent);
        let goes_on = spent.start_over();
        *self = Self {
            name: self.name.clone(),
            pid: self.pid,
            create_time: self.create_time,
            spent,
            ..Self::default()
        };
        goes_on
    }
}

impl Window {
    /// Takes in how long it is since the sample before.
    pub(super) fn cover(&mut self, step: Step) {
        self.covered.take(step);
    }

    /// Where Argus ran all the time, a window lasts until the next one, for
    /// several frames at 10 s; else no longer than its frame.
    fn length(&self) -> i64 {
        if self.unbroken {
            (self.last - self.start + self.interval).max(1)
        } else {
            self.span()
        }
    }

    /// How much of its last sample the window leaves to the next, which starts
    /// with the sample `next`: what that will lack if the cadence stays.
    fn surplus(&self, next: &Snapshot, step: Step) -> f64 {
        let begins = align(next.timestamp, 0, FRAME_MS);
        let Some(step) = step
            .ms
            .filter(|step| *step >= 1. && self.start + self.length() == begins)
        else {
            return 0.;
        };
        let left = (begins + FRAME_MS - 1 - next.timestamp) as f64;
        let coming = step * (1. + (left / step).floor());
        let spare = if self.covered.first {
            self.covered.last
        } else {
            self.covered.ms - self.length() as f64
        };
        let surplus = (FRAME_MS as f64 - coming).min(spare).min(self.covered.last);
        if surplus < LEAST_SURPLUS_MS {
            0.
        } else {
            surplus
        }
    }

    /// Turns what the samples read into what the window is written with, once.
    /// `next` is the sample that begins the next window, if one does.
    pub(super) fn settle(&mut self, next: Option<(&Snapshot, Step)>) {
        if std::mem::replace(&mut self.covered.settled, true) {
            return;
        }
        let length = self.length() as f64;
        self.covered.surplus = next.map_or(0., |(next, step)| self.surplus(next, step));
        let following: HashMap<_, _> = next
            .iter()
            .flat_map(|(next, _)| &next.processes)
            .map(|p| (instance(p), p))
            .collect();
        for (key, process) in &mut self.procs {
            let row = following.get(&**key).filter(|p| p.name == process.name);
            let of_next = match row {
                Some(p) if read(p) => Next::Read(levels(p)),
                Some(_) => Next::Listed,
                None if next.is_some() => Next::Gone,
                None => Next::None,
            };
            process.settle(length, &self.covered, self.samples, of_next);
        }
    }

    /// Starts the next window with what goes on from this one.
    pub(super) fn carry_on(&mut self) {
        self.procs.retain(|_, process| process.start_over());
        self.covered = Covered {
            ms: self.covered.surplus,
            ..Covered::default()
        };
    }

    /// A process that becomes another program (`exec`) stays the same
    /// instance. What it used up to then is the former program's.
    pub(super) fn part_programs(&mut self, instance: &str, name: &str) {
        if self
            .procs
            .get(instance)
            .is_none_or(|process| *process.name == *name)
        {
            return;
        }
        let Some((key, former)) = self.procs.remove_entry(instance) else {
            return;
        };
        let aside = |name: &str| -> Arc<str> { format!("{instance}\n{name}").into() };
        // It may have been this one before.
        let again = self.procs.remove(&aside(name));
        self.procs.insert(aside(&former.name), former);
        if let Some(again) = again {
            self.procs.insert(key, again);
        }
    }
}

/// What tells the instances apart: the key a row has, or else its PID and
/// start time.
fn instance(p: &crate::ProcessRow) -> std::borrow::Cow<'_, str> {
    match p.instance_key.as_deref() {
        Some(key) => key.into(),
        None => format!("{}:{}", p.pid, p.create_time).into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        ProcessRow,
        history::tests::{proc, snapshot, temp_dir},
        process::Sampled,
    };

    const BASE: i64 = 20_737 * DAY_MS;
    const WRITTEN: u64 = 16 << 20;

    /// All of `WRITTEN`, but for what a rate in whole bytes leaves out.
    fn whole(bytes: u64, step: i64) -> bool {
        bytes.abs_diff(WRITTEN) * 1_000 <= step as u64
    }

    /// A process that takes half of the processor and 10 W, and writes `bytes`
    /// a second.
    fn busy(pid: u32, name: &str, bytes: u64) -> ProcessRow {
        ProcessRow {
            io_write: bytes,
            disk_read: Some(0),
            disk_write: Some(bytes),
            power: Some(10.),
            ..proc(pid, name, 50., 1 << 20)
        }
    }

    fn idle(pid: u32, name: &str) -> ProcessRow {
        ProcessRow {
            cpu: 0.,
            power: Some(0.),
            ..busy(pid, name, 0)
        }
    }

    struct Recorded {
        dir: PathBuf,
        rec: HistoryRecorder,
        last: i64,
    }

    impl Recorded {
        fn new(tag: &str) -> Self {
            let dir = temp_dir(tag);
            let rec = HistoryRecorder::new(dir.clone());
            Self { dir, rec, last: 0 }
        }

        /// One sample, `at` milliseconds into the day.
        fn sample(&mut self, at: i64, processes: Vec<ProcessRow>) {
            self.rec.record(&snapshot(BASE + at, 10., processes));
            self.last = at;
        }

        fn close(&mut self) {
            self.rec.stop(false);
        }

        fn frames(&self) -> Vec<HistoryFrame> {
            (0..=self.last / FRAME_MS)
                .filter_map(|i| {
                    let slot = BASE + i * FRAME_MS;
                    frame(&self.dir, slot).filter(|f| align(f.ts, 0, FRAME_MS) == slot)
                })
                .collect()
        }

        /// What the program wrote from `from` to `to`.
        fn written(&self, name: &str, from: i64, to: i64) -> u64 {
            table(&self.dir, BASE + from, BASE + to, "cpu", 0)
                .processes
                .iter()
                .filter(|p| p.name == name)
                .map(|p| {
                    assert_eq!(Some(p.io), p.disk_write);
                    p.io
                })
                .sum()
        }
    }

    impl Drop for Recorded {
        fn drop(&mut self) {
            self.close();
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn of<'a>(frame: &'a HistoryFrame, name: &str) -> &'a FrameProcess {
        frame.processes.iter().find(|p| p.name == name).unwrap()
    }

    #[test]
    fn the_moment_of_the_samples_does_not_change_what_is_recorded() {
        // At 2 s a frame has three samples or two of them.
        let mut seen = Vec::new();
        for first in [1_200, 200] {
            let mut run = Recorded::new(&format!("moment-{first}"));
            for i in 0..8 {
                let at = first + i * 2_000;
                let mut processes = vec![busy(1, "steady", 1_000)];
                if (5_000..10_000).contains(&at) {
                    processes.push(if at < 7_000 {
                        busy(2, "brief", WRITTEN / 2)
                    } else {
                        idle(2, "brief")
                    });
                }
                run.sample(at, processes);
            }
            run.close();
            assert_eq!(run.written("brief", 5_000, 10_000), WRITTEN);
            assert_eq!(run.written("brief", 0, 20_000), WRITTEN);
            let frames = run.frames();
            let brief = of(&frames[1], "brief");
            seen.push((brief.cpu, brief.power, brief.disk_write));
            // What goes on evenly is recorded evenly.
            for frame in &frames {
                let steady = of(frame, "steady");
                assert_eq!((steady.cpu, steady.power), (50., Some(10.)));
                if frame.ts + frame.span < BASE + run.last {
                    assert_eq!(steady.disk_write, Some(1_000.), "at {}", frame.ts - BASE);
                }
            }
        }
        // Two seconds of the five.
        assert_eq!(seen[0], (20., Some(4.), Some(WRITTEN as f64 / 5.)));
        assert_eq!(seen[0], seen[1]);
    }

    #[test]
    fn a_change_of_cadence_neither_adds_nor_loses() {
        let every = |from: i64, step: i64, n: i64| (1..=n).map(move |i| (from + i * step, step));
        let cadences: [(&str, Vec<(i64, i64)>); 6] = [
            ("half", every(200, 500, 40).collect()),
            ("one", every(200, 1_000, 20).collect()),
            ("five", every(200, 5_000, 6).collect()),
            (
                "slower",
                every(200, 1_000, 10)
                    .chain(every(10_200, 5_000, 4))
                    .collect(),
            ),
            (
                "faster",
                every(200, 5_000, 2)
                    .chain(every(10_200, 1_000, 15))
                    .collect(),
            ),
            // Samples on demand, and some that came late.
            (
                "uneven",
                [
                    700, 300, 1_000, 1_000, 250, 750, 1_400, 600, 3_000, 1_000, 1_000,
                ]
                .into_iter()
                .scan(200, |at, step| {
                    *at += step;
                    Some((*at, step))
                })
                .collect(),
            ),
        ];
        for (name, steps) in cadences {
            // The burst is in each of the samples once.
            for burst in 0..steps.len() {
                let mut run = Recorded::new(&format!("cadence-{name}-{burst}"));
                run.sample(200, vec![busy(1, "steady", 0)]);
                let mut steady = 0;
                for (i, &(at, step)) in steps.iter().enumerate() {
                    let mut processes = vec![busy(1, "steady", 4_000)];
                    steady += 4 * step as u64;
                    if i == burst {
                        processes.push(busy(2, "brief", WRITTEN * 1_000 / step as u64));
                    }
                    run.sample(at, processes);
                }
                run.close();
                let written = run.written("brief", 0, 40_000);
                assert!(whole(written, steps[burst].1), "{name} {burst}: {written}");
                assert_eq!(run.written("steady", 0, 40_000), steady, "{name}");
                for frame in run.frames() {
                    let steady = of(&frame, "steady");
                    assert_eq!((steady.cpu, steady.power), (50., Some(10.)), "{name}");
                    if let Some(brief) = frame.processes.iter().find(|p| p.pid == 2) {
                        assert!(brief.cpu <= 50., "{name} {burst}: {}", brief.cpu);
                    }
                }
            }
        }
    }

    #[test]
    fn the_last_frame_has_all_that_was_read_before_argus_ended() {
        for (steps, since_last) in [
            (1_000, 5),
            (1_000, 700),
            (2_000, 300),
            (5_000, 1_500),
            // The next sample was not due before, as after the first two.
            (500, 4_000),
            (10_000, 8_000),
            (30_000, 17_000),
        ] {
            let dir = temp_dir(&format!("last-{steps}-{since_last}"));
            let mut rec = HistoryRecorder::new(dir.clone());
            (rec.clock_is_live, rec.awake_all_along) = (true, true);
            let last = unix_ms() - since_last;
            for i in (0..5).rev() {
                let mut processes = vec![busy(1, "steady", 1_000)];
                if i == 0 {
                    processes.push(busy(2, "brief", WRITTEN * 1_000 / steps as u64));
                }
                rec.record(&snapshot(last - i * steps, 10., processes));
            }
            rec.stop(false);
            let (from, to) = (last - 4 * steps, last + since_last + FRAME_MS);
            let table = table(&dir, from, to, "cpu", 0);
            let brief = table.processes.iter().find(|p| p.pid == 2).unwrap();
            assert!(whole(brief.io, steps), "{steps}: {}", brief.io);
            // It ends where the recording does.
            let now = unix_ms();
            let held = frame(&dir, now).unwrap();
            let ends = held.ts + held.span;
            assert!(
                (now - 1_000..=now).contains(&ends),
                "{steps}: {}",
                now - ends
            );
            assert_eq!(of(&held, "steady").cpu, 50.);
            assert!(gaps(&dir, from, now - 1_000).is_empty());
            let _ = fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn frames_without_a_sample_have_what_the_sample_before_them_read() {
        for step in [10_000, 30_000] {
            let mut run = Recorded::new(&format!("between-{step}"));
            run.rec.awake_all_along = true;
            for i in 0..5 {
                let mut processes = vec![busy(1, "steady", 1_000)];
                if i == 2 {
                    processes.push(busy(2, "brief", WRITTEN * 1_000 / step as u64));
                }
                run.sample(200 + i * step, processes);
            }
            let end = run.last - 200;
            run.close();
            let (frames, written) = (run.frames(), run.written("brief", 0, end + 60_000));
            assert!(whole(written, step), "{step}: {written}");
            assert_eq!(frames.len() as i64, end / FRAME_MS + 1);
            assert!(gaps(&run.dir, BASE, BASE + end).is_empty());
            // All but the first window, which has no more than its own second,
            // and the last, which nothing here tells how long to make.
            for frame in frames
                .iter()
                .filter(|f| (BASE + step..BASE + end).contains(&f.ts))
            {
                let steady = of(frame, "steady");
                assert_eq!((steady.cpu, steady.disk_write), (50., Some(1_000.)));
            }
        }
    }

    #[test]
    fn a_sleep_is_not_taken_for_time_that_was_sampled() {
        let mut run = Recorded::new("asleep");
        run.rec.clock_is_live = true;
        let mut pace = Pace::default();
        assert_eq!(pace.step(1_000, None, Some(50)).ms, None);
        // Half a minute asleep, and two seconds awake.
        let step = pace.step(33_000, Some(1_000), Some(2_050));
        assert_eq!((step.ms, step.unbroken), (Some(2_000.), false));
        let step = pace.step(38_000, Some(33_000), Some(7_060));
        assert_eq!((step.ms, step.unbroken), (Some(5_000.), true));
        // Handed over by a test, or too late to say anything.
        let step = pace.step(43_000, Some(38_000), None);
        assert_eq!((step.ms, step.unbroken), (Some(5_000.), false));
        assert_eq!(pace.step(143_000, Some(43_000), None).ms, None);
        // The recorder goes by the clock: these come without any time between.
        for i in 0..3 {
            run.sample(200 + i * 10_000, vec![busy(1, "steady", 1_000)]);
        }
        run.close();
        assert_eq!(gaps(&run.dir, BASE, BASE + 20_000).len(), 2);
    }

    #[test]
    fn a_reading_counts_for_the_time_it_covers() {
        let over = |ms: u64| Sampled {
            counters_over: Some(Duration::from_millis(ms)),
            traffic_over: Some(Duration::from_millis(ms)),
            program: None,
        };
        let row = |cpu: f32, bytes: u64, ms: u64| ProcessRow {
            cpu,
            net_received: bytes,
            sampled: over(ms),
            ..busy(1, "late", bytes)
        };
        let mut run = Recorded::new("covers");
        // What was before the recording counts no longer than it was.
        run.sample(200, vec![row(50., 1_000, 1_000)]);
        run.sample(1_200, vec![row(50., 1_000, 1_000)]);
        // No answer in time: the rates are told once more, and the next
        // reading is over both seconds.
        run.sample(2_200, vec![row(50., 1_000, 0)]);
        run.sample(3_200, vec![row(20., 4_000, 2_000)]);
        let mut pending = row(0., 0, 0);
        pending.counters_pending = true;
        run.sample(4_200, vec![pending.clone()]);
        run.sample(5_200, vec![pending]);
        run.sample(6_200, vec![row(30., 2_000, 1_000)]);
        run.close();
        let frames = run.frames();
        let first = of(&frames[0], "late");
        // 0.8 s and 1 s at 50 %, 2 s at 20 %; 1 s was not read.
        assert!((first.cpu - 130. / 3.8).abs() < 1e-3, "{}", first.cpu);
        let bytes = 800. + 1_000. + 8_000.;
        assert!((first.io - bytes / 4.8).abs() < 1e-6, "{}", first.io);
        assert!((first.net - bytes / 4.8).abs() < 1e-6, "{}", first.net);
        assert_eq!(of(&frames[1], "late").cpu, 30.);
    }

    #[test]
    fn a_program_run_by_another_has_its_own_row() {
        let mut run = Recorded::new("exec");
        let instance = |row: ProcessRow| ProcessRow {
            instance_key: Some("7:1".into()),
            ..row
        };
        for i in 0..5 {
            run.sample(200 + i * 1_000, vec![instance(idle(7, "alpha"))]);
        }
        // `alpha` waits, `bravo` writes, and `alpha` is run once more.
        let then = [
            idle(7, "alpha"),
            busy(7, "bravo", WRITTEN),
            idle(7, "bravo"),
            busy(7, "alpha", 5_000),
            idle(7, "alpha"),
            idle(7, "alpha"),
        ];
        for (i, row) in then.into_iter().enumerate() {
            run.sample(5_200 + i as i64 * 1_000, vec![instance(row)]);
        }
        run.close();
        let frames = run.frames();
        let mut held: Vec<_> = frames[1]
            .processes
            .iter()
            .map(|p| (&*p.name, p.pid, p.io * 5., p.cpu))
            .collect();
        held.sort_by_key(|row| row.0);
        assert_eq!(
            held,
            [("alpha", 7, 5_000., 10.), ("bravo", 7, WRITTEN as f64, 10.)]
        );
        assert_eq!(frames[2].processes.len(), 1);
        assert_eq!(run.written("bravo", 0, 20_000), WRITTEN);
    }
}
