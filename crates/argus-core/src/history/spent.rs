//! What a frame's samples read, each reading counted for as long as it covers
//! and divided between the frames that time lies in. macOS only: the Windows
//! build keeps upstream's means over the samples.
//!
//! A rate is over the time since the reading before it, and a frame has no
//! fixed number of those: two or three at 2 s, others in between when a sample
//! is asked for, one in several frames once the window is out of sight, and
//! the last frame ends when Argus does. Taken for equal parts of their frame,
//! they would make the same 16 MiB 13 at one moment and 20 at another.
//!
//! - The sample that begins a frame reaches back into the one before, which is
//!   written with its part of it, as are the frames in between that have no
//!   sample. What goes on evenly is recorded evenly, whatever the cadence.
//! - Bytes are recorded whole and once: what a frame has is divided by its own
//!   length, which the readers multiply by again.
//! - Of the processor, the graphics and the power a frame has the mean. A
//!   process that was not listed did nothing; the time one was listed without
//!   being read is left out. The mean can be above every reading: each of them
//!   is over all the time since the one before, and a burst may be all within
//!   the frame.
use super::*;
use std::time::Duration;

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
    /// The time the readings cover.
    read: f64,
    /// The time it was listed, read or not.
    listed: f64,
}

impl Amount {
    fn add(&mut self, other: &Self) {
        for (sum, more) in self.levels.iter_mut().zip(other.levels) {
            *sum += more;
        }
        for (sum, more) in self.bytes.iter_mut().zip(other.bytes) {
            *sum += more;
        }
        self.read += other.read;
        self.listed += other.listed;
    }

    fn times(&self, n: f64) -> Self {
        Self {
            levels: self.levels.map(|level| level * n),
            bytes: self.bytes.map(|bytes| bytes * n),
            read: self.read * n,
            listed: self.listed * n,
        }
    }
}

/// How long it is since the sample before.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Step {
    /// None for a recording's first sample, and for one that comes so late
    /// that the time in between says nothing.
    ms: Option<f64>,
    /// The sampler hands the samples over as it takes them, so that the clock
    /// tells of the time in between.
    pub(super) live: bool,
    /// Argus ran all that time.
    pub(super) unbroken: bool,
}

/// Tells the steps from one sample to the next.
#[derive(Default)]
pub(super) struct Pace {
    /// The time awake at the last sample, for a recorder that is `live`.
    awake: Option<i64>,
}

impl Pace {
    /// `awake` is the time awake now, where `ts` is now.
    pub(super) fn step(&mut self, ts: i64, before: Option<i64>, awake: Option<i64>) -> Step {
        let ran = awake.zip(self.awake).map(|(now, then)| now - then);
        self.awake = awake;
        let passed = before.map(|before| ts.saturating_sub(before));
        let soon = |passed: &i64| *passed <= LONGEST_STEP_MS;
        let (ms, unbroken) = match (passed, ran) {
            (Some(passed), Some(ran)) if passed.abs_diff(ran) > CLOCKS_APART_MS => {
                (Some(ran), false)
            }
            (Some(_), Some(_)) => (passed, passed.as_ref().is_some_and(soon)),
            _ => (passed.filter(soon), false),
        };
        Step {
            ms: ms.map(|ms| ms.max(0) as f64),
            live: awake.is_some(),
            unbroken,
        }
    }
}

/// The time a window's samples cover.
#[derive(Default)]
pub(super) struct Covered {
    ms: f64,
    /// The window has the recording's first sample. What that covers was
    /// before: it stands for the time the others leave.
    first: bool,
    /// The part of the last one.
    pub(super) last: f64,
    /// The window before has its part of the first sample of this one, which
    /// counts here for no more than the rest. Else it is all here.
    split: bool,
    settled: bool,
}

/// What part of a reading is in the window before the one it is taken in.
#[derive(Clone, Copy, Default)]
struct Part {
    counters: f64,
    network: f64,
    /// Of the time since the sample before.
    step: f64,
}

/// One process's part in a window.
#[derive(Default)]
pub(super) struct Spent {
    /// What the recording's first sample read, as rates, and the milliseconds
    /// they were over.
    first: Option<Box<(Amount, f64)>>,
    total: Amount,
    /// The last of the window's samples that listed it.
    sample: u32,
    /// The last two readings.
    now: Levels,
    before: Levels,
    /// The sample that begins the next window lists it, and this part of what
    /// that reads is here.
    here: Option<Part>,
}

fn ms(over: Option<Duration>) -> Option<f64> {
    over.map(|over| over.as_secs_f64() * 1000.)
}

/// One row of a sample, and how long what it tells is over.
#[derive(Clone, Copy)]
struct Reading {
    /// The row has a reading of this sample.
    read: bool,
    levels: Levels,
    rates: [f64; 4],
    counters: f64,
    network: f64,
    step: f64,
}

impl Reading {
    /// `step` is the time since the sample before, where that is known.
    fn new(p: &crate::ProcessRow, step: Option<f64>, groups: RecordGroups) -> Self {
        let counters = ms(p.sampled.counters_over);
        let read = !(p.stale || p.sample_reused || p.counters_pending) && counters != Some(0.);
        let levels = [p.cpu, p.gpu, p.power.unwrap_or_default()];
        let disk = |rate: Option<u64>| {
            let recorded = rate.filter(|_| read && groups.process_disk);
            recorded.unwrap_or_default() as f64
        };
        let io = p.io_read as f64 + p.io_write as f64 + p.io_other as f64;
        let net = p.net_sent as f64 + p.net_received as f64;
        let time = step.unwrap_or(1.);
        Self {
            read,
            levels: levels.map(|level| if level.is_finite() { level.into() } else { 0. }),
            rates: [
                if read { io } else { 0. },
                if groups.process_network { net } else { 0. },
                disk(p.disk_read),
                disk(p.disk_write),
            ],
            counters: step.and(counters).unwrap_or(time),
            network: step.and(ms(p.sampled.traffic_over)).unwrap_or(time),
            step: time,
        }
    }

    /// The parts that lie before the last `after` milliseconds.
    fn before(&self, after: f64) -> Part {
        let part = |over: f64| {
            if over > after {
                (over - after) / over
            } else {
                0.
            }
        };
        Part {
            counters: part(self.counters),
            network: part(self.network),
            step: part(self.step),
        }
    }

    fn amount(&self, part: Part, listed: f64) -> Amount {
        let (counters, network) = (self.counters * part.counters, self.network * part.network);
        let levels = if self.read {
            self.levels
        } else {
            Levels::default()
        };
        Amount {
            levels: [
                levels[0] * counters,
                levels[1] * self.step * part.step,
                levels[2] * counters,
            ],
            bytes: [
                self.rates[0] * counters,
                self.rates[1] * network,
                self.rates[2] * counters,
                self.rates[3] * counters,
            ],
            read: if self.read { counters } else { 0. },
            listed,
        }
    }
}

impl Spent {
    /// Adds what the window's sample number `sample` reads, but for what the
    /// window before has of it. `inside` is the time that covers of this one.
    fn take(
        &mut self,
        p: &crate::ProcessRow,
        step: Step,
        groups: RecordGroups,
        sample: u32,
        inside: f64,
    ) {
        let reading = Reading::new(p, step.ms, groups);
        self.sample = sample;
        if reading.read {
            self.before = self.now;
            self.now = reading.levels;
        }
        let there = self.here.take().unwrap_or_default();
        let part = Part {
            counters: 1. - there.counters,
            network: 1. - there.network,
            step: 1. - there.step,
        };
        if step.ms.is_none() {
            // Weighed when the window is complete.
            self.before = self.now;
            let over = ms(p.sampled.counters_over).unwrap_or(f64::INFINITY);
            self.first = Some(Box::new((reading.amount(part, 1.), over)));
        } else {
            self.total.add(&reading.amount(part, inside));
        }
    }
}

impl ProcAcc {
    /// Adds the window's sample number `sample`.
    pub(super) fn spend(
        &mut self,
        p: &crate::ProcessRow,
        step: Step,
        groups: RecordGroups,
        sample: u32,
        inside: f64,
    ) {
        self.spent.take(p, step, groups, sample, inside);
    }

    /// What it used in a window `length` milliseconds long, as the frame is
    /// written with: means, and bytes with the time they are over. No reading
    /// covers the last `left` milliseconds. What goes on evenly did there as
    /// before and after (`other`); a burst did not. Or else the recording's
    /// `first` sample stands for them, if the window has that.
    fn settle(&mut self, length: f64, mut left: f64, first: bool, other: Levels) {
        let spent = &self.spent;
        let mut total = spent.total;
        if first {
            let standing_for = std::mem::take(&mut left);
            if let Some((rates, over)) = spent.first.as_deref() {
                let counted = standing_for.min(*over);
                total.add(&rates.times(counted));
                left = standing_for - counted;
            }
        }
        for ((sum, now), other) in total.levels.iter_mut().zip(spent.now).zip(other) {
            *sum += left * now.min(other);
        }
        let was_read = length - (total.listed - total.read).max(0.);
        let level = |i: usize| {
            if was_read < 1. {
                return spent.now[i];
            }
            total.levels[i] / was_read
        };
        // Of the whole machine and of the graphics, which nothing is above.
        let (cpu, gpu, power) = (level(0).min(100.), level(1).min(100.), level(2));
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
    fn start_over(&mut self) -> bool {
        let spent = std::mem::take(&mut self.spent);
        *self = Self {
            name: self.name.clone(),
            pid: self.pid,
            create_time: self.create_time,
            spent: Spent {
                now: spent.now,
                before: spent.before,
                here: spent.here,
                ..Spent::default()
            },
            ..Self::default()
        };
        self.spent.here.is_some()
    }
}

/// How far the sample that begins the next window reaches back into this one.
#[derive(Clone, Copy)]
pub(super) struct Reach {
    at: i64,
    /// The milliseconds it covers of this window, and of the next.
    pub(super) before: f64,
    after: f64,
}

impl Window {
    /// Takes in the time the window's newest sample covers, and answers what
    /// that counts for among its readings of the system.
    pub(super) fn cover(&mut self, step: Step) -> u32 {
        let since_start = (self.last - self.start) as f64;
        let ms = step.ms.unwrap_or(0.);
        self.covered.last = if self.covered.split {
            ms.min(since_start)
        } else {
            ms
        };
        self.covered.ms += self.covered.last;
        self.covered.first |= step.ms.is_none();
        // As much as any other, where the clock does not tell.
        if step.live {
            self.covered.last.max(1.) as u32
        } else {
            1
        }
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

    /// None where the next window does not go on from this one's end. Without
    /// the clock, nothing tells that it does where each frame has one sample,
    /// taken as it begins.
    pub(super) fn reach(&self, next: &Snapshot, step: Step) -> Option<Reach> {
        let (at, end) = (next.timestamp, self.start + self.length());
        let ms = step.ms?;
        let goes_on = step.unbroken || (!step.live && (ms < FRAME_MS as f64 || at > end));
        if !goes_on || (end != align(at, 0, FRAME_MS) && end != at) {
            return None;
        }
        let after = (at - end) as f64;
        (ms > after).then_some(Reach {
            at,
            before: ms - after,
            after,
        })
    }

    /// Turns what the samples read into what the window is written with, once.
    /// `next` is the sample that begins the next window, if one does.
    pub(super) fn settle(
        &mut self,
        next: Option<(&Snapshot, Step)>,
        groups: RecordGroups,
        adapters: &[(u64, u16)],
    ) {
        if self.samples == 0 || std::mem::replace(&mut self.covered.settled, true) {
            return;
        }
        for process in self.procs.values_mut() {
            process.spent.here = None;
        }
        let mut following = HashMap::new();
        // From here on, for the next window.
        self.covered.split = false;
        if let Some((next, step)) = next {
            if let Some(reach) = self.reach(next, step) {
                for p in &next.processes {
                    self.give(p, step, reach, groups, adapters);
                }
                self.covered.split = true;
            } else {
                following.extend(next.processes.iter().map(|p| (instance(p), p)));
            }
        }
        let length = self.length() as f64;
        let left = (length - self.covered.ms).max(0.);
        for (key, process) in &mut self.procs {
            if process.spent.here.is_some() {
                process.settle(length, 0., false, Levels::default());
                continue;
            }
            let row = following.get(&**key).filter(|p| p.name == process.name);
            process.spent.here = row.map(|_| Part::default());
            let other = match row.map(|p| Reading::new(p, None, groups)) {
                // Not listed by the last sample, it was gone before.
                _ if process.spent.sample != self.samples => Levels::default(),
                Some(reading) if reading.read => reading.levels,
                None if next.is_none() => process.spent.before,
                _ => Levels::default(),
            };
            process.settle(length, left, self.covered.first, other);
        }
    }

    /// Gives a process what the sample that begins the next window reads of
    /// the time it ran in this one.
    fn give(
        &mut self,
        p: &crate::ProcessRow,
        step: Step,
        reach: Reach,
        groups: RecordGroups,
        adapters: &[(u64, u16)],
    ) {
        let reading = Reading::new(p, step.ms, groups);
        let (mut part, mut listed) = (reading.before(reach.after), reach.before);
        let key = instance(p);
        let same = self.procs.get(&*key).map(|process| process.name == p.name);
        if same != Some(true) {
            // Only the clock tells whether it ran before this sample's window.
            if !reading.read || !step.unbroken || self.procs.len() >= MAX_INSTANCES {
                return;
            }
            if same.is_some() {
                self.part_programs(&key, &p.name);
            } else {
                // What it used, it used since it started.
                let (born, end) = (p.create_time.raw(), reach.at - reach.after as i64);
                if born <= self.last || born >= end {
                    return;
                }
                listed = (end - born) as f64;
                let part_of_all = listed / (reach.at - born) as f64;
                part = Part {
                    counters: part_of_all,
                    network: part_of_all,
                    step: part_of_all,
                };
            }
        }
        let key = p.instance_key.clone().unwrap_or_else(|| (&*key).into());
        let process = self.procs.entry(key).or_insert_with(|| {
            let mut process = ProcAcc::new(p);
            process.hold(p, groups);
            process
        });
        if reading.read && part.counters > 0. {
            process.tell(p, groups, adapters);
        } else if !process.measured {
            // Nothing is written of it here that could tell.
            part = Part::default();
        }
        process.spent.total.add(&reading.amount(part, listed));
        process.spent.here = Some(part);
    }

    /// Starts the next window with what goes on from this one.
    pub(super) fn carry_on(&mut self) {
        self.procs.retain(|_, process| process.start_over());
        self.covered = Covered {
            split: self.covered.split,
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
mod tests;
