//! The chip's sensors: temperatures and fans from the system management
//! controller (`smc`), power and clocks from IOReport (`ioreport`), and how busy
//! the neural engine is (`neural`). The controller answers some hundred keys one by one, tens of milliseconds in all, so they
//! are read on a thread of their own.

use std::time::Instant;

use super::{
    ioreport::{ChannelList, IoReport},
    neural::Neural,
    smc::Smc,
};
use crate::{
    bounded_worker::{BoundedWorker, INIT_WAIT_BUDGET, STALE_AFTER, SampleOutcome, WAIT_BUDGET},
    hardware::{CpuFanReading, CpuPower, CpuSensors, SensorState},
};

/// One reading of all of them; what has no sensor stays unknown.
#[derive(Debug, Clone, Default)]
pub(super) struct Readings {
    pub(super) cpu: CpuSensors,
    pub(super) power: CpuPower,
    /// The average over all cores while they ran.
    pub(super) cpu_mhz: Option<u32>,
    /// By processor; zero for one that did not run.
    pub(super) core_mhz: Vec<u32>,
    pub(super) gpu_celsius: Option<f32>,
    pub(super) gpu_mhz: Option<f32>,
    pub(super) gpu_max_mhz: Option<f32>,
    /// How busy the built-in drive was, percent.
    pub(super) storage: Option<f32>,
    /// How busy the neural engine was, percent.
    pub(super) neural: Option<f32>,
    /// Whether this Mac counts what the engine does; not known before the
    /// sensors answered.
    pub(super) counts_neural: Option<bool>,
}

struct Sources {
    smc: Option<Smc>,
    report: Option<IoReport>,
    neural: Option<Neural>,
    processors: usize,
}

impl Sources {
    /// None where there is neither, as in a virtual machine.
    fn open() -> Option<Self> {
        let channels = ChannelList::read();
        let sources = Self {
            smc: Smc::open(),
            report: channels.as_ref().and_then(IoReport::open),
            neural: channels.as_ref().and_then(Neural::open),
            processors: std::thread::available_parallelism().map_or(0, usize::from),
        };
        (sources.smc.is_some() || sources.report.is_some()).then_some(sources)
    }

    fn read(&mut self) -> Readings {
        let smc = self.smc.as_ref();
        let activity = self
            .report
            .as_mut()
            .map(|report| report.sample(smc.and_then(Smc::system_watts)))
            .unwrap_or_default();
        let mut core_mhz = vec![0; self.processors];
        let (mut cycles, mut active) = (0., 0.);
        for (processor, clock) in &activity.cores {
            if let Some(mhz) = core_mhz.get_mut(*processor as usize) {
                *mhz = clock.mhz.round() as u32;
            }
            cycles += clock.mhz * clock.active;
            active += clock.active;
        }
        if activity.cores.is_empty() {
            core_mhz.clear();
        }
        let mut power = activity.power;
        power.memory = power.memory.or_else(|| smc?.memory_watts());
        Readings {
            cpu: CpuSensors {
                state: SensorState::Ready,
                package_celsius: smc.and_then(Smc::cpu_celsius),
                board_fans: (0..)
                    .zip(smc.map(Smc::fans).unwrap_or_default())
                    .map(|(channel, rpm)| CpuFanReading { channel, rpm })
                    .collect(),
                ..CpuSensors::default()
            },
            power,
            cpu_mhz: (active > 0.).then(|| (cycles / active).round() as u32),
            core_mhz,
            gpu_celsius: smc.and_then(Smc::gpu_celsius),
            gpu_mhz: activity.graphics.map(|clock| clock.mhz as f32),
            gpu_max_mhz: self
                .report
                .as_ref()
                .and_then(IoReport::graphics_max)
                .map(|mhz| mhz as f32),
            storage: activity.storage,
            counts_neural: Some(self.neural.is_some()),
            neural: self.neural.as_mut().and_then(Neural::busy),
        }
    }
}

pub(super) struct Sensors {
    worker: Option<BoundedWorker<(), Readings>>,
    started: Instant,
}

impl Sensors {
    pub(super) fn new() -> Self {
        Self {
            worker: BoundedWorker::spawn_with_context(
                "argus-sensors",
                "mac sensors",
                "smc and ioreport",
                INIT_WAIT_BUDGET,
                WAIT_BUDGET,
                STALE_AFTER,
                Sources::open,
                |sources, ()| SampleOutcome::keep(Some(sources.read())),
            ),
            started: Instant::now(),
        }
    }

    /// Begins a reading, to be collected by `finish`.
    pub(super) fn start(&mut self) {
        self.started = Instant::now();
        if let Some(worker) = &mut self.worker {
            worker.start_poll(());
        }
    }

    /// The reading begun, or the last one while it takes long.
    pub(super) fn finish(&mut self) -> Readings {
        let Some(worker) = &mut self.worker else {
            return Readings::without(SensorState::NoData);
        };
        if let Some(reading) = worker.finish_poll(self.started, || ()) {
            return reading.value.clone();
        }
        Readings::without(if worker.is_stopped() {
            SensorState::Unsupported
        } else {
            SensorState::Pending
        })
    }
}

impl Readings {
    fn without(state: SensorState) -> Self {
        Self {
            cpu: CpuSensors::unavailable(state),
            ..Self::default()
        }
    }
}
