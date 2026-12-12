//! The chip's sensors: temperatures and fans from the system management
//! controller (`smc`), power from IOReport (`ioreport`). The controller
//! answers some hundred keys one by one, tens of milliseconds in all, so they
//! are read on a thread of their own.

use std::time::Instant;

use super::{ioreport::IoReport, smc::Smc};
use crate::{
    bounded_worker::{BoundedWorker, INIT_WAIT_BUDGET, STALE_AFTER, SampleOutcome, WAIT_BUDGET},
    hardware::{CpuFanReading, CpuPower, CpuSensors, SensorState},
};

/// One reading of all of them; what has no sensor stays unknown.
#[derive(Debug, Clone, Default)]
pub(super) struct Readings {
    pub(super) cpu: CpuSensors,
    pub(super) power: CpuPower,
    pub(super) gpu_celsius: Option<f32>,
}

struct Sources {
    smc: Option<Smc>,
    report: Option<IoReport>,
}

impl Sources {
    /// None where there is neither, as in a virtual machine.
    fn open() -> Option<Self> {
        let sources = Self {
            smc: Smc::open(),
            report: IoReport::open(),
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
            gpu_celsius: smc.and_then(Smc::gpu_celsius),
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
