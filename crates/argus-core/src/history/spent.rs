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
//!   sample: each with what lies in it of the time the reading covers, from
//!   the start of a process that began in between. What goes on evenly is
//!   recorded evenly, whatever the cadence.
//! - Bytes are recorded whole and once: what a frame has is divided by its own
//!   length, which the readers multiply by again. That is so of the machine's
//!   too: what no reading covers, as after the last, has none.
//! - Of the processor, the graphics and the power a frame has the mean. A
//!   process that was not listed did nothing; the time one was listed without
//!   being read is left out. The mean can be above every reading: each of them
//!   is over all the time since the one before, and a burst may be all within
//!   the frame. The machine's highest is of the readings a frame has a part of.
use super::*;
use std::time::Duration;

/// Past this the time that passed says nothing of what a sample covers.
const LONGEST_STEP_MS: i64 = 60_000;
/// How far the time of day and the time awake may drift apart before the Mac
/// is taken to have slept, or its clock to have been set (`index::gap`).
const CLOCKS_APART_MS: u64 = 2_000;

/// The processor, the graphics and the power.
type Levels = [f64; 3];

/// How long it is since the sample before.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Step {
    /// Recording start, only on the first live sample.
    pub(super) began: Option<i64>,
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
    // Only the first missing reading in a run can be recovered next tick.
    missing: Vec<(String, usize)>,
}

impl Pace {
    // The machine total is formed only when all disks reported in that
    // direction. Backfill the missing drive before the catalog takes the sum.
    fn disk_gap(&mut self, s: &Snapshot) -> bool {
        let mut missing = Vec::new();
        let mut wait = false;
        for disk in &s.hardware.disks {
            let id = &disk.info.history_id;
            for (direction, over) in [disk.read_over, disk.write_over].into_iter().enumerate() {
                if over == Some(Duration::ZERO) && !id.is_empty() {
                    let key = (id.clone(), direction);
                    wait |= !self.missing.contains(&key);
                    missing.push(key);
                }
            }
        }
        self.missing = missing;
        wait
    }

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
            began: None,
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
    last: f64,
    /// The window before has its part of the first sample of this one, which
    /// counts here for no more than the rest. Else it is all here.
    split: bool,
    /// Use milliseconds for the machine as well.
    live: bool,
    /// What the sample that begins the next window reads of the machine.
    reached: Option<Reached>,
    bounds: [i64; 2],
}

/// The machine as the sample that begins the next window reads it, and when
/// the time in this window that the reading covers begins.
pub(super) struct Reached {
    values: Vec<f64>,
    cpu: f32,
    since: i64,
}

/// One duration each for CPU (also I/O and power), GPU and traffic.
type Times = [f64; 3];

/// Rates multiplied by the milliseconds over which they were measured.
#[derive(Clone, Copy, Default)]
struct Amount {
    levels: Levels,
    bytes: [f64; 4],
    read: [f64; 2],
    listed: f64,
}
impl Amount {
    fn add(&mut self, other: &Self, share: f64) {
        self.listed += other.listed * share;
        for (a, b) in self
            .levels
            .iter_mut()
            .chain(&mut self.bytes)
            .chain(&mut self.read)
            .zip(other.levels.iter().chain(&other.bytes).chain(&other.read))
        {
            *a += b * share;
        }
    }
}

struct Reading {
    rates: [f64; 4],
    levels: Levels,
    over: Times,
}
fn ms(over: Option<Duration>) -> Option<f64> {
    over.map(|dt| dt.as_secs_f64() * 1000.)
}
fn timers(p: &crate::ProcessRow) -> [Option<Duration>; 3] {
    [
        p.sampled.counters_over,
        p.sampled.gpu_over,
        p.sampled.traffic_over,
    ]
}
impl Reading {
    fn new(p: &crate::ProcessRow, step: Option<f64>, groups: RecordGroups) -> Self {
        let mut over = timers(p).map(|t| {
            if t == Some(Duration::ZERO) {
                0.
            } else {
                step.and(ms(t)).or(step).unwrap_or(1.)
            }
        });
        if p.stale || p.sample_reused || p.counters_pending {
            over[0] = 0.;
            if p.sampled.gpu_over.is_none() && p.gpu == 0. {
                over[1] = 0.;
            }
        }
        let disk =
            |rate: Option<u64>| rate.filter(|_| groups.process_disk).unwrap_or_default() as f64;
        Self {
            rates: [
                p.io_read as f64 + p.io_write as f64 + p.io_other as f64,
                if groups.process_network {
                    p.net_sent as f64 + p.net_received as f64
                } else {
                    0.
                },
                disk(p.disk_read),
                disk(p.disk_write),
            ],
            levels: [p.cpu, p.gpu, p.power.unwrap_or_default()]
                .map(|v| if v.is_finite() { f64::from(v) } else { 0. }),
            over,
        }
    }
    /// A delayed reading can span already sealed frames. Only use its
    /// overlap with the still open window; do not relocate earlier use.
    fn trim(&mut self, prior: &Spent, open: f64, step: f64) {
        for (dt, clock) in self.over.iter_mut().zip(prior.clocks) {
            *dt = match clock {
                Clock::Repeated => dt.min(open),
                Clock::Split => dt.min(step),
                _ => *dt,
            };
        }
    }

    fn amount(&self, [cpu, gpu, net]: Times, listed: f64) -> Amount {
        Amount {
            levels: [
                self.levels[0] * cpu,
                self.levels[1] * gpu,
                self.levels[2] * cpu,
            ],
            bytes: [
                self.rates[0] * cpu,
                self.rates[1] * net,
                self.rates[2] * cpu,
                self.rates[3] * cpu,
            ],
            read: [cpu, gpu],
            listed,
        }
    }
}

#[derive(Default, Clone, Copy, PartialEq)]
enum Clock {
    #[default]
    Snapshot,
    Fresh,
    Repeated,
    // Part of the next observation already completed this window.
    Split,
}

/// A window has its own samples (all in its first frame) and, at most,
/// one reading extending into it from the following window. Only that
/// latter amount needs dividing among the frames as they are written.
#[derive(Default)]
pub(super) struct Spent {
    total: Amount,
    ending: Option<(Amount, i64)>,
    // The remaining duration of each source in the next window.
    carry: Option<Times>,
    // The first untimed sample of a recording stands for otherwise
    // unobserved time up to its duration.
    first: Option<Box<(Amount, f64)>>,
    sample: u32,
    now: Levels,
    before: Levels,
    clocks: [Clock; 3],
    available: bool,
    gpu: f64,
    shares: GpuShares,
    power: bool,
    disk: [bool; 2],
}
impl ProcAcc {
    /// Track availability and the adapter split without also running the
    /// sample-count accumulator. Only frame() writes the rates for the file.
    fn sources(&mut self, p: &crate::ProcessRow, groups: RecordGroups, adapters: &[(u64, u16)]) {
        let spent = &mut self.spent;
        spent.available = true;
        spent.power |= p.power.is_some();
        if groups.process_disk {
            spent.disk[0] |= p.disk_read.is_some();
            spent.disk[1] |= p.disk_write.is_some();
        }
        if !adapters.is_empty() && p.gpu > 0. {
            spent.gpu += f64::from(p.gpu);
            add_adapter_use(&mut spent.shares, adapters, &p.gpu_engines);
        }
    }

    pub(super) fn spend(
        &mut self,
        p: &crate::ProcessRow,
        step: Step,
        groups: RecordGroups,
        sample: u32,
        coverage: &Covered,
        adapters: &[(u64, u16)],
    ) {
        let mut read = Reading::new(p, step.ms, groups);
        if step.unbroken {
            read.trim(&self.spent, coverage.ms, step.ms.unwrap_or_default());
        }
        if !(p.stale || p.sample_reused || p.counters_pending)
            || p.gpu > 0.
            || p.net_received > 0
            || p.net_sent > 0
        {
            self.hold(p, groups);
            self.sources(p, groups, adapters);
        }
        let spent = &mut self.spent;
        spent.sample = sample;
        spent.clocks = timers(p).map(|t| match t {
            None => Clock::Snapshot,
            Some(Duration::ZERO) => Clock::Repeated,
            Some(_) => Clock::Fresh,
        });
        let over = spent.carry.take().unwrap_or(read.over);
        // Only actual readings can establish the level at an unsampled
        // stop. A repeated sample must not displace the last good one.
        for (i, axis) in [0, 1, 0].into_iter().enumerate() {
            if read.over[axis] > 0. {
                spent.before[i] = spent.now[i];
                spent.now[i] = read.levels[i];
            }
        }
        if let Some(start) = step.began {
            if p.create_time.raw() >= start {
                let first = Reading::new(p, Some(0.), groups);
                spent.total.add(&first.amount(first.over, 0.), 1.);
            } else {
                spent.now = Levels::default();
            }
        } else if step.ms.is_none() {
            spent.before = spent.now;
            let duration = ms(p.sampled.counters_over).unwrap_or(f64::INFINITY);
            spent.first = Some(Box::new((read.amount(over, 1.), duration)));
        } else {
            spent.total.add(&read.amount(over, coverage.last), 1.);
        }
    }

    /// Only the final unsampled tail can still lack a reading. Hold the
    /// sustained part of a level there, never extrapolate bytes.
    fn tail(&mut self, mut left: f64, first: bool, other: Levels, until: i64, continues: bool) {
        let spent = &mut self.spent;
        let mut fill = Amount::default();
        if first {
            let interval = std::mem::take(&mut left);
            if let Some((rates, over)) = spent.first.as_deref() {
                let n = interval.min(*over);
                fill.add(rates, n);
                left = interval - n;
            }
        }
        for (i, axis) in [0, 1, 0].into_iter().enumerate() {
            if spent.clocks[axis] != Clock::Repeated {
                fill.levels[i] += left * spent.now[i].min(other[i]);
            }
        }
        if continues {
            spent.ending = Some((fill, until));
        } else {
            spent.total.add(&fill, 1.);
        }
    }

    fn frame(&mut self, from: i64, to: i64, [begin, end]: [i64; 2]) {
        let spent = &self.spent;
        let first = from == begin;
        let mut total = if first {
            spent.total
        } else {
            Amount::default()
        };
        let mut there = first && spent.sample > 0;
        if let Some((ending, since)) = &spent.ending {
            let since = (*since).max(begin);
            let inside = to.min(end) - from.max(since);
            if inside > 0 {
                total.add(ending, inside as f64 / (end - since) as f64);
                there = true;
            }
        }
        self.measured = there && spent.available;
        let length = (to - from) as f64;
        let level = |i: usize, axis: usize| {
            let observed = length - (total.listed - total.read[axis]).max(0.);
            if observed < 1. {
                // An untimed recording can have a single valid reading
                // at its start, followed entirely by unavailable counters.
                spent
                    .first
                    .as_deref()
                    .map_or(0., |(rates, _)| rates.levels[i])
            } else {
                total.levels[i] / observed
            }
        };
        self.cpu = level(0, 0).min(100.);
        self.gpu = level(1, 1).min(100.);
        let shares = if spent.gpu > 0. {
            let mut shares = spent.shares;
            shares.scale(self.gpu / spent.gpu);
            shares
        } else {
            GpuShares::untold(self.gpu)
        };
        if shares.iter().next().is_some() {
            self.gpu_untold = 0.;
            self.gpu_shares = Some(Box::new(shares));
        } else {
            self.gpu_untold = shares.untold;
            self.gpu_shares = None;
        }
        if spent.power {
            self.power = Mean {
                sum: level(2, 0),
                n: 1,
            };
        }
        let (times, over) = if length % 1000. == 0. {
            (1., length / 1000.)
        } else {
            (1000., length)
        };
        let [io, net, read, written] = total.bytes.map(|amount| (amount / 1000.).round() * times);
        (self.io, self.net, self.bytes_over) = (io, net, over);
        for ((mean, sum), told) in [(&mut self.disk_read, read), (&mut self.disk_write, written)]
            .into_iter()
            .zip(spent.disk)
        {
            if told {
                *mean = Mean {
                    sum,
                    n: over as u32,
                };
            }
        }
    }

    fn start_over(&mut self) -> bool {
        let spent = std::mem::take(&mut self.spent);
        *self = Self {
            name: self.name.clone(),
            pid: self.pid,
            create_time: self.create_time,
            spent: Spent {
                now: spent.now,
                before: spent.before,
                carry: spent.carry,
                ..Default::default()
            },
            ..Default::default()
        };
        self.spent.carry.is_some()
    }
}

/// How far the sample that begins the next window reaches back into this one.
#[derive(Clone, Copy)]
pub(super) struct Reach {
    at: i64,
    /// The milliseconds it covers of this window, and of the next.
    before: f64,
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
        self.covered.live |= step.live;
        // As much as any other, where the clock does not tell.
        if step.live {
            self.covered.last as u32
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

    /// Keeps what the sample that begins the next window reads of the
    /// machine, for the frames of this one that it covers.
    pub(super) fn reached(&mut self, values: Vec<f64>, cpu: f32, reach: Reach) {
        let since = reach.at - (reach.after + reach.before) as i64;
        self.covered.reached = Some(Reached { values, cpu, since });
    }

    /// Turns what the samples read into what the window is written with, once.
    /// `next` is the sample that begins the next window, if one does.
    pub(super) fn settle(
        &mut self,
        next: Option<(&Snapshot, Step)>,
        groups: RecordGroups,
        adapters: &[(u64, u16)],
    ) {
        if self.samples == 0 {
            return;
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
        let end = self.start + self.length();
        let left = ((end - self.start) as f64 - self.covered.ms).max(0.);
        self.covered.bounds = [self.start, end];
        for (key, process) in &mut self.procs {
            if process.spent.ending.is_some() {
                continue;
            }
            let row = following.get(&**key).filter(|p| p.name == process.name);

            let last = process.spent.sample == self.samples;
            let other = match row.map(|p| Reading::new(p, None, groups)) {
                // Not listed by the last sample, it was gone before.
                _ if !last => Levels::default(),
                Some(reading) if reading.over[0] > 0. => reading.levels,
                None if next.is_none() => process.spent.before,
                _ => Levels::default(),
            };
            let goes_on = last && (next.is_none() || row.is_some());
            process.tail(
                left,
                self.covered.first,
                other,
                end - left.round() as i64,
                goes_on,
            );
        }
    }

    /// Sets what the frame that begins at `start` is written with, of the
    /// machine and of each process: what lies in it of each reading.
    pub(super) fn frame(&mut self, catalog: &Catalog) {
        let (from, to) = (self.start, self.start + self.span());
        let [begin, end] = self.covered.bounds;
        for process in self.procs.values_mut() {
            process.frame(from, to, self.covered.bounds);
        }
        let first = from == begin;
        let reached = self.covered.reached.as_ref();
        let inside = reached.map_or(0, |r| (to.min(end) - from.max(r.since.max(begin))).max(0));
        // The window's own samples belong to its first frame. Subsequent
        // frames need only the next reading and, for gauges, the last
        // observation. No second set of accumulators or copy at write time.
        for (i, (mean, channel)) in self.values.iter_mut().zip(&catalog.rows).enumerate() {
            let next = reached
                .and_then(|r| r.values.get(i).copied())
                .filter(|v| v.is_finite() && inside > 0);
            let bytes = self.covered.live && channel.unit == "bytesPerSecond";
            if !first && (bytes || channel.unit == "watts" || next.is_some()) {
                *mean = Mean::default();
            }
            if let Some(v) = next {
                mean.add_over(v, inside as u32);
            }
            if bytes && mean.n > 0 {
                mean.n = (to - from) as u32;
            }
        }
        if let Some(next) = reached.filter(|_| inside > 0) {
            self.cpu_peak = if first {
                self.cpu_peak.max(next.cpu)
            } else {
                next.cpu
            };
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
        let mut reading = Reading::new(p, step.ms, groups);
        let mut listed = reach.before;
        let key = instance(p);
        let prior = self.procs.get(&*key);
        let same = prior.is_some_and(|process| process.name == p.name);
        if let Some(process) = prior.filter(|_| same) {
            reading.trim(
                &process.spent,
                (reach.at - self.start) as f64,
                reach.before + reach.after,
            );
        }
        let mut shared = reading.over.map(|ms| (ms - reach.after).max(0.));
        if !same {
            // Only the clock tells whether it ran before this sample's window.
            if (reading.over[0] == 0. && p.gpu <= 0. && p.net_received == 0 && p.net_sent == 0)
                || !step.unbroken
                || self.procs.len() >= MAX_INSTANCES
            {
                return;
            }
            if prior.is_some() {
                self.part_programs(&key, &p.name);
            } else {
                // What it used, it used since it started.
                let (born, end) = (p.create_time.raw(), reach.at - reach.after as i64);
                if born <= self.last || born >= end {
                    return;
                }
                listed = (end - born) as f64;
                let part_of_all = listed / (reach.at - born) as f64;
                shared = reading.over.map(|t| t * part_of_all);
            }
        }
        let key = p.instance_key.clone().unwrap_or_else(|| (&*key).into());
        let process = self.procs.entry(key).or_insert_with(|| {
            let mut process = ProcAcc::new(p);
            process.hold(p, groups);
            process
        });
        if shared[0] > 0.
            || (shared[1] > 0. && p.gpu > 0.)
            || (shared[2] > 0. && (p.net_sent > 0 || p.net_received > 0))
        {
            process.sources(p, groups, adapters);
        }
        let since = reach.at - reach.after as i64 - listed as i64;
        process.spent.ending = Some((reading.amount(shared, listed), since));
        process.spent.carry = Some(std::array::from_fn(|i| reading.over[i] - shared[i]));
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

impl Window {
    /// A boundary with a repeated counter can still be completed by the
    /// next sample. A permanently unavailable source never holds up a frame.
    pub(super) fn awaits(&self, next: &Snapshot, changed: bool, pace: &mut Pace) -> bool {
        let drive = pace.disk_gap(next);
        if self.samples == 0
            || next.processes.len() > MAX_INSTANCES
            || !(1..=LONGEST_STEP_MS).contains(&(next.timestamp - self.last))
        {
            return false;
        }
        // Disk totals need every drive, even between frame boundaries.
        // Per-process readings can catch up in their own open accumulator.
        if drive {
            return true;
        }
        if !changed && align(next.timestamp, 0, FRAME_MS) == align(self.start, 0, FRAME_MS) {
            return false;
        }
        next.processes.iter().any(|p| {
            let clocks = timers(p);
            clocks.contains(&Some(Duration::ZERO))
                && self.procs.get(&*instance(p)).is_some_and(|prior| {
                    prior.name == p.name
                        && prior
                            .spent
                            .clocks
                            .into_iter()
                            .zip(clocks)
                            .any(|(seen, dt)| seen == Clock::Fresh && dt == Some(Duration::ZERO))
                })
        })
    }
}

/// Fill only a known hole on the same disk. The portion up to the
/// delayed sample is distributed over its interval, the rest is already
/// represented by the next sample. A new baseline contributes nothing.
fn recover_disks(old: &mut Snapshot, next: &Snapshot, last: i64, split: Duration) {
    let previous = (old.timestamp - last) as f64;
    for disk in &mut old.hardware.disks {
        let id = &disk.info.history_id;
        let missed = |dt| dt == Some(Duration::ZERO);
        if id.is_empty() || (!missed(disk.read_over) && !missed(disk.write_over)) {
            continue;
        }
        let Some(current) = next
            .hardware
            .disks
            .iter()
            .find(|d| d.info.history_id == *id)
        else {
            continue;
        };
        let restore = |dt: Option<Duration>, rate: Option<u64>| {
            let extra = ms(dt?.checked_sub(split))?;
            let rate = rate?;
            (extra > 0. && previous > 0.)
                .then(|| (rate as f64 * extra.min(previous) / previous).round() as u64)
        };
        if missed(disk.read_over) {
            disk.read = restore(current.read_over, current.read);
        }
        if missed(disk.write_over) {
            disk.write = restore(current.write_over, current.write);
        }
    }
}

/// An explicitly repeated counter at a boundary gets at most one extra
/// sample. Partition that next observation at the delayed sample's instant.
/// Nothing else changes, in particular the GPU has its own clock.
pub(super) fn recover(
    old: &mut Snapshot,
    next: &Snapshot,
    ran: i64,
    window: &Window,
) -> Vec<(usize, [bool; 3])> {
    let mut split_rows = Vec::new();
    let gap = next.timestamp - old.timestamp;
    if !(1..=LONGEST_STEP_MS).contains(&gap) || gap.abs_diff(ran) > CLOCKS_APART_MS {
        return split_rows;
    }
    let split = Duration::from_millis(gap as u64);
    recover_disks(old, next, window.last, split);
    let bound = Duration::from_millis((old.timestamp - window.start).max(0) as u64);
    let mut rows: HashMap<_, _> = old
        .processes
        .iter_mut()
        .enumerate()
        .filter(|(_, p)| timers(p).contains(&Some(Duration::ZERO)))
        .map(|(i, p)| (p.pid, (i, p)))
        .collect();
    for p in &next.processes {
        let Some((i, prior)) = rows.remove(&p.pid) else {
            continue;
        };
        if prior.instance_key != p.instance_key
            || prior.create_time != p.create_time
            || prior.sampled.program != p.sampled.program
            || prior.name != p.name
        {
            continue;
        }
        let divide = |first: &mut Option<Duration>, last: Option<Duration>| {
            if *first != Some(Duration::ZERO) {
                return false;
            }
            let Some(whole) = last.filter(|&t| t > split) else {
                return false;
            };
            *first = Some((whole - split).min(bound));
            true
        };
        let cpu = divide(&mut prior.sampled.counters_over, p.sampled.counters_over);
        let gpu = divide(&mut prior.sampled.gpu_over, p.sampled.gpu_over);
        let net = divide(&mut prior.sampled.traffic_over, p.sampled.traffic_over);
        if cpu || gpu || net {
            split_rows.push((i, [cpu, gpu, net]));
        }
        if cpu {
            prior.cpu = p.cpu;
            prior.power = p.power;
            prior.io_read = p.io_read;
            prior.io_write = p.io_write;
            prior.io_other = p.io_other;
            prior.disk_read = p.disk_read;
            prior.disk_write = p.disk_write;
        }
        if gpu {
            prior.gpu = p.gpu;
            prior.gpu_engines.clone_from(&p.gpu_engines);
        }
        if net {
            prior.net_received = p.net_received;
            prior.net_sent = p.net_sent;
        }
    }
    split_rows
}

impl Window {
    pub(super) fn carry_splits(&mut self, s: &Snapshot, rows: Vec<(usize, [bool; 3])>) {
        for (i, mask) in rows {
            if let Some(proc) = self.procs.get_mut(&*instance(&s.processes[i])) {
                for (clock, split) in proc.spent.clocks.iter_mut().zip(mask) {
                    if split {
                        *clock = Clock::Split;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
