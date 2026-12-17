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
        let mut rec = HistoryRecorder::new(dir.clone());
        rec.set_compression(false);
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
        for (burst, live) in (0..steps.len()).flat_map(|i| [(i, false), (i, true)]) {
            let mut run = Recorded::new(&format!("cadence-{name}-{burst}-{live}"));
            run.rec.awake_all_along = live;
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
            let frames = run.frames();
            for (i, frame) in frames.iter().enumerate() {
                let steady = of(frame, "steady");
                assert_eq!((steady.cpu, steady.power), (50., Some(10.)), "{name}");
                // Nothing is read after the last sample.
                if live && i + 1 < frames.len() {
                    assert_eq!(steady.disk_write, Some(4_000.), "{name} {i}");
                }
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
        rec.set_compression(false);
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
fn frames_without_a_sample_have_what_the_next_one_reads_of_them() {
    for step in [10_000, 30_000] {
        let mut run = Recorded::new(&format!("between-{step}"));
        run.rec.awake_all_along = true;
        for i in 0..5 {
            let mut steady = busy(1, "steady", 1_000);
            if i == 2 {
                steady.disk_read = Some(WRITTEN * 1_000 / step as u64);
            }
            run.sample(200 + i * step, vec![steady]);
        }
        let end = run.last - 200;
        run.close();
        let frames = run.frames();
        assert_eq!(frames.len() as i64, end / FRAME_MS + 1);
        assert!(gaps(&run.dir, BASE, BASE + end).is_empty());
        let mut read = 0.;
        // All but the last window, which nothing here tells how long to make.
        for frame in frames.iter().filter(|f| f.ts < BASE + end) {
            let steady = of(frame, "steady");
            assert_eq!((steady.cpu, steady.disk_write), (50., Some(1_000.)));
            let bytes = steady.disk_read.unwrap() * frame.span as f64 / 1_000.;
            // In the frames of the time the third sample's reading covers,
            // from the second sample on.
            let at = frame.ts - BASE;
            let covered = (step..2 * step + FRAME_MS).contains(&at);
            assert_eq!(bytes > 0., covered, "{step}: {at}");
            read += bytes;
        }
        assert!(whole(read.round() as u64, step), "{step}: {read}");
    }
}

#[test]
fn the_system_is_read_for_as_long_as_a_sample_covers() {
    for (first, step) in [
        (200, 500),
        (200, 1_000),
        (1_200, 2_000),
        (200, 2_000),
        (1_700, 5_000),
        (3_300, 10_000),
    ] {
        for burst in 1..8 {
            let mut run = Recorded::new(&format!("system-{first}-{step}-{burst}"));
            run.rec.awake_all_along = true;
            for i in 0..12 {
                let cpu = if i == burst { 80. } else { 0. };
                run.rec
                    .record(&snapshot(BASE + first + i * step, cpu, vec![]));
                run.last = first + i * step;
            }
            run.close();
            let used: f64 = run
                .frames()
                .iter()
                .map(|f| f.system["cpu"].unwrap() * f.span as f64)
                .sum();
            let expected = 80. * step as f64;
            assert!(
                (used / expected - 1.).abs() < 1e-3,
                "{first} {step}: {used}"
            );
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
        ..Sampled::default()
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
    // A second at 50 %, two at 20 %; the rest was not read.
    assert!((first.cpu - 30.).abs() < 1e-3, "{}", first.cpu);
    let bytes = 1_000. + 8_000.;
    assert!((first.io - bytes / 4.8).abs() < 1e-6, "{}", first.io);
    assert!((first.net - bytes / 4.8).abs() < 1e-6, "{}", first.net);
    // Nothing is read after the last sample, which had more than the one
    // before: that second counts as that did.
    assert_eq!(of(&frames[1], "late").cpu, 25.);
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

#[test]
fn what_began_before_the_frame_ended_is_in_it_from_then_on() {
    let mut run = Recorded::new("began");
    run.rec.awake_all_along = true;
    let born = |at: i64| ProcessRow {
        create_time: (BASE + at).into(),
        ..busy(2, "late", 4_000)
    };
    let older = |name: &str, bytes: u64| ProcessRow {
        instance_key: Some("7:1".into()),
        ..busy(7, name, bytes)
    };
    for i in 0..5 {
        run.sample(200 + i * 1_000, vec![older("alpha", 0)]);
    }
    // Out of sight, the next sample is a while after: `late` started at
    // 5.2 s and uses the same all the time, and `bravo` runs instead of
    // `alpha`, nothing tells since when.
    let late = ProcessRow {
        // Over the time since the last sample, as the sampler has it.
        disk_write: Some(3_600),
        io_write: 3_600,
        cpu: 45.,
        ..born(5_200)
    };
    run.sample(14_200, vec![late, older("bravo", 1_000)]);
    for i in 0..7 {
        run.sample(15_200 + i * 1_000, vec![born(5_200), older("bravo", 1_000)]);
    }
    run.close();
    assert_eq!(run.written("late", 0, 30_000), 36_000 + 28_000);
    assert_eq!(run.written("alpha", 0, 30_000), 0);
    assert_eq!(run.written("bravo", 0, 30_000), 10_000 + 7_000);
    // The window from 0.2 s to 10 s, and the frames after it. Not started
    // in the first of its frames, `late` has in the second all it used
    // before 10 s.
    let frames = run.frames();
    let at = |name: &str, i: usize| of(&frames[i], name).disk_write.unwrap();
    assert!(frames[0].processes.iter().all(|p| p.name != "late"));
    assert!(
        (at("late", 1) - 4_000. * 4.8 / 5.).abs() < 1.,
        "{}",
        at("late", 1)
    );
    for i in [2, 3] {
        assert_eq!((at("late", i), at("bravo", i)), (4_000., 1_000.), "{i}");
        assert_eq!(of(&frames[i], "late").cpu, 50.);
    }
    // What started after the frame is not in it.
    let mut run = Recorded::new("began-after");
    run.rec.awake_all_along = true;
    run.sample(4_200, vec![]);
    run.sample(5_200, vec![born(5_100)]);
    run.sample(6_200, vec![born(5_100)]);
    run.close();
    assert!(run.frames()[0].processes.is_empty());
    assert_eq!(run.written("late", 5_000, 10_000), 8_000);
}

#[test]
fn a_burst_across_a_sample_is_all_in_the_frame_it_was_in() {
    // A program started 0.3 s before a sample at 10 s, and used 0.78 s of
    // the processor; each reading is over the ten seconds before it.
    let mut run = Recorded::new("across");
    run.rec.awake_all_along = true;
    let late = |cpu: f32| ProcessRow {
        create_time: (BASE + 16_200).into(),
        ..ProcessRow {
            cpu,
            ..idle(2, "late")
        }
    };
    for (at, processes) in [
        (6_500, vec![]),
        (16_500, vec![late(3.)]),
        (26_500, vec![late(4.8)]),
        (36_500, vec![]),
    ] {
        run.sample(at, processes);
    }
    run.close();
    let used: f64 = run
        .frames()
        .iter()
        .filter_map(|f| {
            let late = f.processes.iter().find(|p| p.pid == 2)?;
            Some(f64::from(late.cpu) * f.span as f64)
        })
        .sum();
    assert!((used / 78_000. - 1.).abs() < 1e-6, "{used}");
}

/// The machine's one disk writes `bytes` a second.
fn writing(mut s: Snapshot, bytes: u64) -> Snapshot {
    s.hardware.disks = vec![crate::hardware::DiskStats {
        info: Arc::new(crate::hardware::DiskInfo {
            index: 0,
            history_id: "test".into(),
            model: "Test".into(),
            size: 1 << 40,
            bus: "nvme",
            ssd: Some(true),
            removable: false,
            volumes: Vec::new(),
        }),
        active: Some(0.),
        read: Some(0),
        write: Some(bytes),
        ..Default::default()
    }];
    s
}

/// Every frame from `from` to `to`, those that begin within a 5 s slot too.
fn every_frame(dir: &Path, from: i64, to: i64) -> Vec<HistoryFrame> {
    let mut frames: Vec<HistoryFrame> = Vec::new();
    for at in (from..to).step_by(100) {
        if let Some(found) = frame(dir, at)
            && frames.iter().all(|f| f.ts != found.ts)
        {
            frames.push(found);
        }
    }
    frames.sort_by_key(|f| f.ts);
    frames
}

/// What the machine wrote in the frames, as they tell it.
fn system_written(frames: &[HistoryFrame]) -> f64 {
    frames
        .iter()
        .map(|f| f.system["diskWrite"].unwrap_or(0.) * f.span as f64 / 1_000.)
        .sum()
}

/// What the process wrote in the frames that have it.
fn process_written(frames: &[HistoryFrame], pid: u32) -> f64 {
    frames
        .iter()
        .filter_map(|f| {
            let p = f.processes.iter().find(|p| p.pid == pid)?;
            Some(p.disk_write.unwrap_or(0.) * f.span as f64 / 1_000.)
        })
        .sum()
}

/// A program started at `born`, which writes `bytes` a second, as read over
/// the `over` milliseconds before.
fn started(pid: u32, born: i64, bytes: u64, over: u64) -> ProcessRow {
    ProcessRow {
        create_time: born.into(),
        io_write: bytes,
        disk_read: Some(0),
        disk_write: Some(bytes),
        sampled: Sampled {
            counters_over: Some(Duration::from_millis(over)),
            traffic_over: Some(Duration::from_millis(over)),
            ..Sampled::default()
        },
        ..proc(pid, "started", 0., 1 << 20)
    }
}

#[test]
fn settings_given_before_the_first_sample_change_none_of_the_amounts() {
    let network_off = RecordGroups {
        process_network: false,
        ..RecordGroups::default()
    };
    let settings = [
        Recording::default(),
        Recording {
            processes: 40,
            ..Recording::default()
        },
        Recording {
            processes: 0,
            ..Recording::default()
        },
        Recording {
            groups: network_off,
            ..Recording::default()
        },
    ];
    for (i, recording) in settings.into_iter().enumerate() {
        for (live, ends) in [(false, 12_500), (true, 12_500), (true, 2_500)] {
            let mut run = Recorded::new(&format!("configured-{i}-{live}-{ends}"));
            run.rec.awake_all_along = live;
            run.rec.configure(recording);
            // Each writes 16 MiB in its first second, then waits.
            for at in (500..=ends).step_by(1_000) {
                let processes = [(2, 1_600), (3, 6_600)]
                    .into_iter()
                    .filter(|&(_, born)| at > born)
                    .map(|(pid, born)| {
                        let first = at - born < 1_000;
                        started(pid, BASE + born, if first { WRITTEN } else { 0 }, 1_000)
                    })
                    .collect();
                run.sample(at, processes);
            }
            run.close();
            let table = table(&run.dir, BASE, BASE + 20_000, "cpu", 0);
            assert_eq!(table.processes.len(), if ends < 6_600 { 1 } else { 2 });
            for p in &table.processes {
                assert_eq!(Some(p.io), p.disk_write, "{i} {live} {ends}: {}", p.pid);
                assert!(whole(p.io, 1_000), "{i} {live} {ends}: {} {}", p.pid, p.io);
            }
        }
    }
}

#[test]
fn a_setting_changed_on_the_way_leaves_no_gap() {
    // The sample at `burst` reads 16 MiB over the time since the one before.
    for (step, burst, change) in [
        (2_000, 6_500, None),
        (2_000, 6_500, Some(4_500)),
        (2_000, 6_500, Some(6_500)),
        (2_000, 6_500, Some(8_500)),
        (10_000, 20_500, Some(20_500)),
        (10_000, 20_500, Some(30_500)),
    ] {
        let mut run = Recorded::new(&format!("changed-{step}-{change:?}"));
        run.rec.awake_all_along = true;
        let rate = WRITTEN * 1_000 / step as u64;
        let end = burst + 3 * step;
        for at in (500..=end).step_by(step as usize) {
            if Some(at) == change {
                run.rec.configure(Recording {
                    processes: 40,
                    ..Recording::default()
                });
            }
            let rate = if at == burst { rate } else { 0 };
            let s = snapshot(BASE + at, 10., vec![busy(1, "writer", rate)]);
            run.rec.record(&writing(s, rate));
            run.last = at;
        }
        run.close();
        let what = format!("{step} {change:?}");
        assert!(gaps(&run.dir, BASE, BASE + end).is_empty(), "{what}");
        let frames = every_frame(&run.dir, BASE, BASE + end + FRAME_MS);
        let system = system_written(&frames);
        assert!(
            (system / WRITTEN as f64 - 1.).abs() < 1e-3,
            "{what}: {system}"
        );
        let written = process_written(&frames, 1);
        assert!(
            (written / WRITTEN as f64 - 1.).abs() < 1e-3,
            "{what}: {written}"
        );
    }
}

#[test]
fn a_process_is_in_no_frame_from_before_it_started() {
    for (step, processes) in [(10_000, 20), (10_000, 0), (30_000, 20), (30_000, 0)] {
        let mut run = Recorded::new(&format!("unborn-{step}-{processes}"));
        run.rec.awake_all_along = true;
        run.rec.configure(Recording {
            processes,
            ..Recording::default()
        });
        // Started 1.25 s before the frame of the third sample, it writes
        // 16 MiB at once and waits.
        let third = BASE + 700 + 2 * step;
        let born = align(third, 0, FRAME_MS) - 1_250;
        for i in 0..5 {
            let mut listed = vec![idle(1, "steady")];
            if i >= 2 {
                let bytes = if i == 2 {
                    WRITTEN * 1_000 / step as u64
                } else {
                    0
                };
                listed.push(started(2, born, bytes, step as u64));
            }
            run.sample(700 + i * step, listed);
        }
        run.close();
        let frames = every_frame(&run.dir, BASE, BASE + 5 * step);
        for f in frames.iter() {
            let Some(p) = f.processes.iter().find(|p| p.pid == 2) else {
                continue;
            };
            let at = f.ts - BASE;
            assert!(f.ts + f.span > born, "{step} {processes}: at {at}");
            // Read by the third sample, it wrote nothing after.
            if f.ts >= align(third, 0, FRAME_MS) + FRAME_MS {
                assert_eq!(p.disk_write, Some(0.), "{step} {processes}: at {at}");
            }
        }
        let written = process_written(&frames, 2);
        assert!(
            whole(written.round() as u64, step),
            "{step} {processes}: {written}"
        );
    }
}

#[test]
fn the_machine_is_not_taken_to_have_gone_on_after_the_last_sample() {
    // The third sample reads 16 MiB and 80 % over the time since the one
    // before; Argus ends `after` the last.
    for (step, samples, after) in [
        (2_000, 3, 1_602),
        (2_000, 7, 0),
        (2_000, 7, 1_000),
        (10_000, 3, 8_000),
        (30_000, 3, 25_000),
        (30_000, 4, 2_000),
    ] {
        let what = format!("{step} {samples} {after}");
        let mut run = Recorded::new(&format!("ends-{step}-{samples}-{after}"));
        (run.rec.clock_is_live, run.rec.awake_all_along) = (true, true);
        let last = 1_200 + (samples - 1) * step;
        run.rec.ends_at = Some(BASE + last + after);
        for i in 0..samples {
            let (rate, cpu) = match i {
                2 => (WRITTEN * 1_000 / step as u64, 80.),
                _ => (0, 0.),
            };
            let s = snapshot(BASE + 1_200 + i * step, cpu, vec![busy(1, "writer", rate)]);
            run.rec.record(&writing(s, rate));
        }
        run.close();
        let frames = every_frame(&run.dir, BASE, BASE + last + after + FRAME_MS);
        let ends = frames.last().map(|f| f.ts + f.span - BASE);
        assert_eq!(ends, Some(last + after.max(1)), "{what}");
        let system = system_written(&frames);
        assert!(
            (system / WRITTEN as f64 - 1.).abs() < 1e-3,
            "{what}: {system}"
        );
        let written = process_written(&frames, 1);
        assert!(
            (written / WRITTEN as f64 - 1.).abs() < 1e-3,
            "{what}: {written}"
        );
        for f in &frames {
            let (cpu, peak) = (f.system["cpu"].unwrap(), f.system["cpuPeak"].unwrap());
            assert!(
                (0. ..=peak).contains(&cpu) && peak <= 100.,
                "{what}: {cpu} {peak}"
            );
        }
    }
}

#[test]
fn a_process_gone_before_the_next_sample_is_in_no_frame_after_it_was_listed() {
    let mut run = Recorded::new("gone");
    run.rec.awake_all_along = true;
    for i in 0..4 {
        let mut listed = vec![idle(1, "steady")];
        if i < 2 {
            listed.push(busy(2, "brief", 1_000));
        }
        run.sample(700 + i * 30_000, listed);
    }
    run.close();
    for f in every_frame(&run.dir, BASE, BASE + 95_000) {
        let at = f.ts - BASE;
        let listed = f.processes.iter().any(|p| p.pid == 2);
        // Listed at 0.7 s and at 30.7 s, it is not known to have run after.
        assert_eq!(listed, at < 35_000, "{at}");
    }
}

#[test]
fn no_frame_has_a_mean_above_its_peak() {
    for (first, step) in [
        (1_200, 2_000),
        (700, 10_000),
        (700, 30_000),
        (4_900, 10_000),
    ] {
        for burst in 1..6 {
            let mut run = Recorded::new(&format!("peak-{first}-{step}-{burst}"));
            run.rec.awake_all_along = true;
            for i in 0..8 {
                let cpu = if i == burst { 90. } else { 5. };
                run.rec
                    .record(&snapshot(BASE + first + i * step, cpu, vec![]));
                run.last = first + i * step;
            }
            run.close();
            for f in every_frame(&run.dir, BASE, BASE + first + 8 * step) {
                let (cpu, peak) = (f.system["cpu"].unwrap(), f.system["cpuPeak"].unwrap());
                let at = f.ts - BASE;
                assert!(
                    cpu <= peak + 1e-9 && peak <= 100.,
                    "{first} {step} {burst} at {at}: {cpu} {peak}"
                );
            }
        }
    }
}

#[test]
fn the_first_live_reading_is_never_extrapolated_into_the_tail() {
    for after in [150, 1_500, 6_000] {
        let mut run = Recorded::new(&format!("start-tail-{after}"));
        run.rec = HistoryRecorder::start(run.dir.clone());
        let at = unix_ms() + 100;
        run.rec.ends_at = Some(at + after);
        let early = started(1, at - 5_000, WRITTEN, 1_000);
        let new = started(2, at - 50, WRITTEN, 1_000);
        run.rec.record(&snapshot(at, 0., vec![early, new]));
        if after > 2_000 {
            for step in 1..=5 {
                run.rec.record(&snapshot(
                    at + step * 1_000,
                    0.,
                    vec![
                        started(1, at - 5_000, 0, 1_000),
                        started(2, at - 50, 0, 1_000),
                    ],
                ));
            }
        }
        run.close();
        let rows = table(&run.dir, at - 200, at + 10_000, "cpu", 0).processes;
        let amount = |pid| rows.iter().find(|p| p.pid == pid).unwrap().disk_write;
        assert_eq!(amount(1), Some(0), "{after}");
        assert_eq!(amount(2), Some(WRITTEN), "{after}");
    }
}

#[test]
fn a_cpu_reading_at_a_boundary_has_no_peak_in_the_next_frame() {
    for delta in [-1, 0, 1] {
        let mut run = Recorded::new(&format!("edge-{delta}"));
        run.rec.awake_all_along = true;
        for at in [3_000, 4_000, 5_000 + delta, 6_000, 7_000, 10_000] {
            let cpu = if at == 5_000 + delta { 80. } else { 0. };
            run.rec.record(&snapshot(BASE + at, cpu, vec![]));
        }
        run.close();
        let first = frame(&run.dir, BASE + 3_000).unwrap();
        let second = frame(&run.dir, BASE + 5_000).unwrap();
        assert_eq!(first.system["cpuPeak"], Some(80.));
        assert_eq!(
            second.system["cpuPeak"],
            Some(if delta > 0 { 80. } else { 0. })
        );
        assert_eq!(second.system["cpu"].unwrap() > 0., delta > 0);
    }
}

#[test]
fn a_disk_without_a_baseline_does_not_make_the_machine_idle() {
    let mut run = Recorded::new("unknown-drive");
    run.rec.awake_all_along = true;
    for at in [500, 10_500, 20_500] {
        let mut s = writing(snapshot(BASE + at, 0., vec![]), 4 << 20);
        if at >= 10_500 {
            let mut second = crate::hardware::DiskStats::default();
            if at > 10_500 {
                second.write = Some(0);
            }
            s.hardware.disks.push(second);
        }
        run.rec.record(&s);
    }
    run.close();
    let held = frame(&run.dir, BASE + 5_000).unwrap();
    assert_eq!(held.system["diskWrite"], None);
    assert!(
        held.system
            .iter()
            .any(|(k, v)| k.ends_with(".write") && *v == Some(4_194_304.))
    );
    assert_eq!(
        frame(&run.dir, BASE + 15_000).unwrap().system["diskWrite"],
        Some(4_194_304.)
    );
}

#[test]
fn an_unsampled_frame_does_not_repeat_a_critical_pressure_event() {
    use crate::system::MemoryPressure::{Critical, Normal};
    let mut run = Recorded::new("pressure-boundary");
    run.rec.awake_all_along = true;
    for at in [45_500, 55_500, 65_500, 75_500] {
        let mut s = snapshot(BASE + at, 0., vec![]);
        s.system.memory_pressure = Some(if at == 55_500 { Critical } else { Normal });
        run.rec.record(&s);
    }
    run.close();
    assert_eq!(
        frame(&run.dir, BASE + 55_000).unwrap().system["memPressure"],
        Some(2.)
    );
    assert_eq!(
        frame(&run.dir, BASE + 60_000).unwrap().system["memPressure"],
        None
    );
    let found = events(&run.dir, BASE, BASE + 120_000).unwrap();
    assert_eq!(found.events.len(), 1);
    assert!(matches!(found.events[0], HistoryEvent::Resource { to, .. } if to == BASE + 60_000));
}

#[test]
fn program_counts_follow_the_frame_before_the_busiest_are_picked() {
    let mut run = Recorded::new("program-counts");
    run.rec.awake_all_along = true;
    for at in [500, 10_500, 20_500, 30_500] {
        let mut rows = vec![idle(1, "steady")];
        if at == 10_500 {
            rows.extend((2..26).map(|pid| ProcessRow {
                create_time: (BASE + 8_500).into(),
                ..idle(pid, "brief")
            }));
        }
        run.sample(at, rows);
    }
    run.close();
    for f in run.frames() {
        let at = align(f.ts, 0, FRAME_MS) - BASE;
        let count = f
            .programs
            .iter()
            .find(|p| p.name == "brief")
            .map(|p| p.count);
        let present = matches!(at, 5_000 | 10_000);
        assert_eq!(count, present.then_some(24), "{at}");
        assert_eq!(f.program_count, if present { 2 } else { 1 });
    }
}

fn curve(dir: &Path, from: i64, to: i64, bucket: i64) -> HistorySeries {
    series(
        dir,
        BASE + from,
        BASE + to - 1,
        bucket,
        BASE + from,
        &["diskWrite".into(), "cpu".into(), "cpuPeak".into()],
    )
}

#[test]
fn completed_buckets_read_the_same_live_and_after_quit() {
    for step in [2_000, 10_000, 30_000] {
        let mut run = Recorded::new(&format!("live-bucket-{step}"));
        run.rec.awake_all_along = true;
        let burst = if step == 2_000 { 11_000 } else { 1_000 + step };
        for at in (1_000..=burst + step * 3).step_by(step as usize) {
            let rate = if at == burst {
                WRITTEN * 1_000 / step as u64
            } else {
                0
            };
            let cpu = if at == burst { 80. } else { 0. };
            run.rec
                .record(&writing(snapshot(BASE + at, cpu, vec![]), rate));
        }
        let end = if step == 2_000 { 15_000 } else { 30_000 };
        let live = curve(&run.dir, 5_000, end, FRAME_MS);
        let samples = curve(&run.dir, 0, end, 1_000);
        assert!(samples.sample.iter().all(|&s| s) && !samples.ts.is_empty());
        run.close();
        let disk = curve(&run.dir, 5_000, end, FRAME_MS);
        assert_eq!(live.ts.len() as i64, (end - 5_000) / FRAME_MS);
        assert_eq!(live.ts, disk.ts);
        for (key, col) in live.series {
            assert_eq!(col.mean, disk.series[&key].mean, "{step}: {key}");
        }
    }
}

#[test]
fn a_change_of_settings_does_not_reweight_the_chart() {
    let mut run = Recorded::new("chart-weights");
    run.rec.awake_all_along = true;
    for at in (1_000..=17_000).step_by(2_000) {
        if at == 7_000 {
            run.rec.configure(Recording {
                processes: 40,
                ..Recording::default()
            });
        }
        let rate = if at == 7_000 { WRITTEN / 2 } else { 0 };
        let cpu = if at == 7_000 { 80. } else { 0. };
        run.rec
            .record(&writing(snapshot(BASE + at, cpu, vec![]), rate));
    }
    run.close();
    let stored = curve(&run.dir, 5_000, 15_000, FRAME_MS);
    assert_eq!(
        stored.series["diskWrite"].mean,
        [Some(WRITTEN as f64 / 5.), Some(0.)]
    );
    assert_eq!(stored.series["cpu"].mean, [Some(32.), Some(0.)]);
    assert_eq!(stored.series["cpuPeak"].mean, [Some(80.), Some(0.)]);
    let raw = curve(&run.dir, 5_000, 15_000, 1_000);
    assert_eq!(raw.span, [2_000, 3_000, 5_000]);
    let shifted = curve(&run.dir, 6_000, 11_000, FRAME_MS);
    assert_eq!(
        shifted.series["diskWrite"].mean,
        [Some(WRITTEN as f64 / 10.)]
    );
}

#[test]
fn split_frames_keep_their_weight_in_a_roll_and_a_sealed_minute() {
    for compression in [false, true] {
        check_split_frames(compression);
    }
}

fn check_split_frames(compression: bool) {
    let mut run = Recorded::new("split-roll");
    run.rec.set_compression(compression);
    run.rec.awake_all_along = true;
    for at in (0..=ROLL_MS).step_by(1_000) {
        if at == 7_000 {
            run.rec.configure(Recording {
                processes: 40,
                ..Default::default()
            });
        }
        let rate = if at == 7_000 { WRITTEN } else { 0 };
        run.rec
            .record(&writing(snapshot(BASE + at, 0., vec![]), rate));
    }
    run.close();
    let check = || {
        for width in [MINUTE_MS, ROLL_MS] {
            let stored = curve(&run.dir, 0, width, width);
            assert_eq!(stored.ts, [BASE]);
            let bytes = stored.series["diskWrite"].mean[0].unwrap() * (width / 1000) as f64;
            assert!((bytes - WRITTEN as f64).abs() < 1., "{width}: {bytes}");
        }
    };
    check();
    minute::merge(&run.dir, BASE / DAY_MS, 20).unwrap();
    check();
}

#[test]
fn a_baseline_is_not_a_frame_and_keeps_no_rates_from_before_enabling() {
    for sampled in [false, true] {
        let mut run = Recorded::new(&format!("start-baseline-{sampled}"));
        run.rec = HistoryRecorder::start(run.dir.clone());
        let at = unix_ms();
        let earlier = started(2, at - 5_000, WRITTEN, 1_000);
        run.rec
            .set_baseline(writing(snapshot(at, 80., vec![earlier]), WRITTEN));
        if sampled {
            let idle = started(2, at - 5_000, 0, 1_000);
            let new = started(3, at + 100, WRITTEN, 1_000);
            run.rec
                .record(&writing(snapshot(at + 1_000, 0., vec![idle, new]), WRITTEN));
            run.rec.ends_at = Some(at + 1_100);
        }
        run.close();
        if !sampled {
            assert_eq!(range(&run.dir), None);
            continue;
        }
        let rows = table(&run.dir, at - 1_000, at + 2_000, "cpu", 0).processes;
        let read = |pid| rows.iter().find(|p| p.pid == pid).unwrap().disk_write;
        assert_eq!(read(2), Some(0));
        assert_eq!(read(3), Some(WRITTEN));
    }
}

/// A repeated CPU result has no bearing on a fresh GPU interval and vice versa.
#[test]
fn independent_counter_intervals_survive_a_frame_boundary() {
    for compression in [false, true] {
        check_counter_intervals(compression);
    }
}

fn check_counter_intervals(compression: bool) {
    for step in [500, 1_000, 2_000, 5_000, 10_000, 30_000] {
        for offset in [0, 200] {
            for rate in [0., 25., 100.] {
                for late in [false, true] {
                    let mut run = Recorded::new("counter-clock");
                    run.rec.set_compression(compression);
                    run.rec.awake_all_along = true;
                    let edge = step.max(5_000) * 2;
                    let end = edge * 2;
                    let mut expected = 0.;
                    for at in (0..=end).step_by(step as usize) {
                        let cpu = if at == 0 || at > edge + step {
                            0.
                        } else if at < edge {
                            50.
                        } else {
                            rate
                        };
                        expected += cpu as f64 * step as f64;
                        let (cpu, over) = if at == edge && late {
                            (50., 0)
                        } else if at == edge + step && late {
                            (rate, 2 * step)
                        } else {
                            (cpu, step)
                        };
                        let p = ProcessRow {
                            sampled: Sampled {
                                counters_over: Some(Duration::from_millis(over as u64)),
                                ..Default::default()
                            },
                            gpu: if at == edge { 50. } else { 0. },
                            ..proc(123, "worker", cpu, 1 << 20)
                        };
                        run.sample(at + offset, vec![p]);
                    }
                    run.close();
                    let held = table(&run.dir, BASE + offset, BASE + offset + end, "cpu", 0);
                    let row = held.processes.iter().find(|p| p.pid == 123).unwrap();
                    let label = format!("{step} {offset} {rate} {late}");
                    assert!(
                        (row.gpu - 50. * step as f64 / end as f64).abs() < 1e-3,
                        "{label} gpu {}",
                        row.gpu
                    );
                    assert!(
                        (row.cpu - expected / end as f64).abs() < 1e-3,
                        "{label} cpu {} expected {}",
                        row.cpu,
                        expected / end as f64
                    );
                }
            }
        }
    }
}

#[test]
fn gpu_has_its_own_clock_even_when_cpu_repeats_inside_a_frame() {
    for delayed in [false, true] {
        let mut run = Recorded::new("independent-gpu");
        run.rec.awake_all_along = true;
        for sec in 0..=10 {
            let mut p = proc(123, "other", 0., 1 << 20);
            p.coverage = crate::process::Coverage::MacOther;
            p.gpu = if sec == 2 { 50. } else { 0. };
            let over = match sec {
                2 if delayed => 0,
                3 if delayed => 2,
                _ => 1,
            };
            p.sampled.counters_over = Some(Duration::from_secs(over));
            run.sample(sec * 1_000, vec![p]);
        }
        run.close();
        let t = table(&run.dir, BASE, BASE + 10_000, "gpu", 0);
        assert_eq!(t.processes[0].gpu, 5.);
    }
}

#[test]
fn a_second_missed_boundary_cannot_charge_the_old_time_to_the_new_frame() {
    let mut run = Recorded::new("two-delays");
    run.rec.awake_all_along = true;
    for (t, dt, cpu) in [
        (0, 0, 0.),
        (5, 5, 50.),
        (10, 0, 50.),
        (15, 0, 50.),
        (20, 15, 25.),
        (25, 5, 0.),
    ] {
        let mut p = busy(123, "late", if t == 20 { 1_000 } else { 0 });
        p.cpu = cpu;
        p.gpu = cpu;
        p.sampled.counters_over = Some(Duration::from_secs(dt));
        p.sampled.gpu_over = p.sampled.counters_over;
        run.sample(t * 1000, vec![p]);
    }
    run.close();
    let current = frame(&run.dir, BASE + 15_000).unwrap();
    let held = of(&current, "late");
    // The previous frames are sealed. Only the last five seconds of the
    // fifteen-second sample still belong to this frame.
    assert_eq!(
        (held.cpu, held.gpu, held.disk_write),
        (25., 25., Some(1_000.))
    );
}

#[test]
fn a_late_gpu_does_not_change_cpu_or_traffic() {
    let mut run = Recorded::new("late-gpu");
    run.rec.awake_all_along = true;
    for t in [0, 5, 10, 15, 20] {
        let mut p = proc(123, "late", if t == 10 { 40. } else { 0. }, 1024);
        p.net_received = if t == 10 { 1024 } else { 0 };
        p.gpu = if t == 15 { 30. } else { 0. };
        p.sampled.counters_over = Some(Duration::from_secs(5));
        p.sampled.traffic_over = p.sampled.counters_over;
        p.sampled.gpu_over = Some(Duration::from_secs(match t {
            10 => 0,
            15 => 10,
            _ => 5,
        }));
        run.sample(t * 1000, vec![p]);
    }
    run.close();
    let frames = run.frames();
    let first = of(&frames[1], "late");
    let second = of(&frames[2], "late");
    assert_eq!((first.gpu, second.gpu), (30., 30.));
    assert_eq!((first.cpu, second.cpu), (40., 0.));
    assert_eq!((first.net, second.net), (1024., 0.));
}

#[test]
fn an_unmeasured_power_source_is_not_repeated_in_an_unobserved_frame() {
    let mut run = Recorded::new("watts-not-repeated");
    run.rec.awake_all_along = true;
    for at in [0, 1_000, 11_000] {
        let mut s = snapshot(BASE + at, 0., vec![]);
        s.hardware.power.package = (at == 1_000).then_some(3.);
        run.rec.record(&s);
    }
    run.close();
    assert_eq!(
        frame(&run.dir, BASE + 5_000).unwrap().system["cpuPower"],
        None
    );
}

#[test]
fn stop_does_not_repeat_a_delayed_counter_into_the_tail() {
    let mut run = Recorded::new("stop-delayed");
    run.rec.clock_is_live = true;
    run.rec.awake_all_along = true;
    run.rec.ends_at = Some(BASE + 12_000);
    for t in [0, 5, 10] {
        let mut p = busy(7, "held", 4_000);
        p.sampled.counters_over = Some(Duration::from_secs(if t == 10 { 0 } else { 5 }));
        run.sample(t * 1_000, vec![p]);
    }
    run.close();
    let f = frame(&run.dir, BASE + 10_000).unwrap();
    let last = of(&f, "held");
    assert_eq!((last.cpu, last.io), (0., 0.));
}

#[test]
fn a_new_program_cannot_pay_the_old_programs_missing_interval() {
    let mut run = Recorded::new("late-exec");
    run.rec.awake_all_along = true;
    for (at, version, dt) in [(0, 1, 5), (5, 1, 5), (10, 1, 0), (15, 2, 10), (20, 2, 5)] {
        let mut p = busy(123, "same", if version == 1 { 0 } else { 1_000 });
        p.sampled.counters_over = Some(Duration::from_secs(dt));
        p.sampled.program = Some(version);
        run.sample(at * 1_000, vec![p]);
    }
    run.close();
    let before = frame(&run.dir, BASE + 5_000).unwrap();
    assert_eq!(of(&before, "same").io, 0.);
}

#[test]
fn a_change_in_quota_does_not_cut_a_delayed_cpu_gpu_or_traffic_reading() {
    for (schedule, late) in [
        ([0, 5000, 10000, 15000, 20000, 25000], 2),
        ([0, 2000, 6000, 8000, 10000, 15000], 3),
        ([0, 1500, 6700, 10700, 11700, 24000], 3),
    ] {
        for mask in 0..8u8 {
            let mut run = Recorded::new("quota-and-clocks");
            let end = *schedule.last().unwrap();
            run.rec.clock_is_live = true;
            run.rec.ends_at = Some(BASE + end);
            run.rec.awake_all_along = true;
            for (i, &at) in schedule.iter().enumerate() {
                if i == late {
                    run.rec.configure(Recording {
                        processes: 40,
                        ..Default::default()
                    });
                }
                if i == late + 1 {
                    run.rec.configure(Recording::default());
                }
                let elapsed = |bit| {
                    let ms = match i {
                        0 => 1000,
                        _ if i == late && mask & bit != 0 => 0,
                        _ if i == late + 1 && mask & bit != 0 => at - schedule[i - 2],
                        _ => at - schedule[i - 1],
                    };
                    Some(Duration::from_millis(ms as u64))
                };
                let mut p = busy(727, "worker", 2_000);
                p.gpu = 30.;
                p.net_received = 1_000;
                p.sampled.counters_over = elapsed(1);
                p.sampled.gpu_over = elapsed(2);
                p.sampled.traffic_over = elapsed(4);
                run.sample(at, vec![p]);
            }
            run.close();
            let t = table(&run.dir, BASE, BASE + end + 1, "cpu", 0);
            let p = &t.processes[0];
            assert_eq!(
                (t.recorded, p.cpu, p.gpu, p.io, p.net, p.disk_write),
                (
                    end + 1,
                    50.,
                    30.,
                    2 * end as u64,
                    Some(end as u64),
                    Some(2 * end as u64)
                ),
                "{schedule:?} {mask}"
            );
        }
    }
}

#[test]
fn delayed_boundaries_use_the_settings_that_were_current_when_sampled() {
    let quota = |disk| Recording {
        groups: RecordGroups {
            process_disk: disk,
            ..RecordGroups::default()
        },
        ..Recording::default()
    };
    let sample = |at: i64, dt: u64| {
        let mut p = busy(700, "writer", 2_000);
        p.sampled.counters_over = Some(Duration::from_secs(dt));
        snapshot(BASE + at * 1_000, 0., vec![p])
    };
    for disk in [false, true] {
        for finish in ["resume", "stop", "clear"] {
            let mut run = Recorded::new("delayed-settings");
            run.rec.awake_all_along = true;
            run.rec.configure(quota(disk));
            run.rec.record(&sample(0, 1));
            run.rec.record(&sample(3, 3));
            run.rec.configure(quota(!disk));
            run.rec.record(&sample(6, 0));
            run.rec.configure(quota(disk));
            if finish == "clear" {
                run.rec.clear().unwrap();
            }
            if finish != "stop" {
                run.rec.record(&sample(12, 9));
                run.rec.record(&sample(15, 3));
            }
            run.close();
            let data = every_frame(&run.dir, BASE, BASE + 20_000);
            let intervals: Vec<_> = data
                .iter()
                .filter(|f| f.ts < BASE + 15_000)
                .map(|f| ((f.ts - BASE) / 1_000, of(f, "writer").disk_write.is_some()))
                .collect();
            let expected = match finish {
                "resume" => vec![(0, disk), (5, !disk), (10, disk)],
                "stop" => vec![(0, disk), (5, !disk)],
                _ => vec![(12, disk)],
            };
            assert_eq!(intervals, expected, "{finish} {disk}");
            if finish == "resume" {
                assert_eq!(
                    process_written(&data[..3], 700),
                    if disk { 20_000. } else { 10_000. }
                );
            }
        }
    }
}

#[test]
fn missing_disk_directions_are_recovered_before_summing_the_machine() {
    for gap in [None, Some(1), Some(2), Some(5)] {
        for count in [1, 2] {
            let mut run = Recorded::new("drive-clocks");
            run.rec.awake_all_along = true;
            run.rec.clock_is_live = true;
            run.rec.ends_at = Some(BASE + 10_000);
            for second in 0..=10 {
                let mut s = writing(snapshot(BASE + second * 1_000, 0., vec![]), 1_000);
                let drive = &mut s.hardware.disks[0];
                let tick = Some(Duration::from_secs(1));
                let missed = gap == Some(second);
                drive.read = (second != 0).then_some(2_000);
                drive.read_over = (second != 0).then_some(Duration::from_secs(1));
                drive.write = (second != 0 && !missed).then_some(1_000);
                drive.write_over = if second == 0 {
                    None
                } else if missed {
                    Some(Duration::ZERO)
                } else if gap == Some(second - 1) {
                    Some(Duration::from_secs(2))
                } else {
                    tick
                };
                if count == 2 {
                    let mut another = drive.clone();
                    let mut info = (*another.info).clone();
                    info.history_id = "second".into();
                    info.index = 1;
                    another.info = Arc::new(info);
                    another.write = Some(3_000);
                    another.write_over = tick;
                    another.read = Some(1_000);
                    another.read_over = tick;
                    s.hardware.disks.push(another);
                    if second % 2 == 0 {
                        s.hardware.disks.reverse();
                    }
                }
                run.rec.record(&s);
            }
            let dir = run.dir.clone();
            let query = || {
                curve(&dir, 0, 10_000, FRAME_MS).series["diskWrite"]
                    .mean
                    .clone()
            };
            let live = query();
            run.close();
            assert_eq!(live, query(), "{gap:?} {count}");
            let frames = every_frame(&run.dir, BASE, BASE + 10_000);
            let written = if count == 1 { 10_000. } else { 40_000. };
            assert_eq!(system_written(&frames), written, "{gap:?} {count}");
            for f in frames.iter().filter(|f| f.ts < BASE + 10_000) {
                assert_eq!(
                    f.system["diskRead"],
                    Some(if count == 1 { 2_000. } else { 3_000. })
                );
                let mut bytes: Vec<_> = f
                    .system
                    .iter()
                    .filter(|(k, _)| k.ends_with(".write"))
                    .map(|(_, v)| v.unwrap() as u64)
                    .collect();
                bytes.sort();
                assert_eq!(bytes, &[1000, 3000][..count]);
            }
        }
    }
}

#[test]
fn missing_disk_counters_are_not_inferred_from_another_drive_or_a_new_baseline() {
    for changed in [false, true] {
        let mut run = Recorded::new("drive-reset");
        run.rec.awake_all_along = true;
        for second in 0..=2 {
            let mut s = writing(snapshot(BASE + second * 1_000, 0., vec![]), 1_000);
            let d = &mut s.hardware.disks[0];
            match second {
                0 => d.write = None,
                1 => {
                    d.write = None;
                    d.write_over = Some(Duration::ZERO);
                }
                _ if changed => {
                    Arc::make_mut(&mut d.info).history_id = "other".into();
                    d.write_over = Some(Duration::from_secs(2));
                }
                _ => d.write_over = Some(Duration::from_secs(1)),
            }
            run.rec.record(&s);
        }
        run.close();
        let frames = every_frame(&run.dir, BASE, BASE + 3_000);
        assert!((system_written(&frames) - 1_000.).abs() < 0.01);
    }
}
