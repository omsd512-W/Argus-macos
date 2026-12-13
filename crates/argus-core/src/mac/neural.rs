//! The neural engine of the chip, which the interface lists as an NPU.
//!
//! No counter of the system tells how long the engine computed. What every
//! chip counts is its memory traffic, as a histogram of some four thousand
//! short samples a second (`ioreport::NeuralTraffic`): with more work than it
//! can do the engine moves data in all of them, and with less in a share of
//! them that goes with the work done. That share is given as its use.
//!
//! The histogram only runs while the engine has power, and asking for it
//! takes several milliseconds of processor time. So it is left alone while
//! the registry says that the engine has none, which takes 50 µs to ask.

use std::time::{Duration, Instant};

use super::{
    IoObject, dictionary, dictionary_of,
    ioreport::{ChannelList, NeuralTraffic},
    number, release, release_object, services,
};

/// The engine keeps its power for 5.5 s after the last work. One found
/// without it twice within less than that did nothing in between.
const POWER_HELD: Duration = Duration::from_secs(4);

/// The driver's services, one for each die that has an engine.
struct Drivers(Vec<IoObject>);

impl Drivers {
    fn find() -> Self {
        Self(services("H11ANEIn"))
    }

    /// Whether any of them has power; one that does not tell counts as if.
    fn powered(&self) -> bool {
        self.0.iter().any(|driver| {
            let Some(management) = dictionary_of(*driver, "IOPowerManagement") else {
                return true;
            };
            let state = dictionary(management, "CurrentPowerState").and_then(number);
            release(management);
            state != Some(0)
        })
    }
}

impl Drop for Drivers {
    fn drop(&mut self) {
        for driver in self.0.drain(..) {
            release_object(driver);
        }
    }
}

/// Whether this Mac has the engine; a virtual machine does not.
pub(super) fn present() -> bool {
    !Drivers::find().0.is_empty()
}

pub(super) struct Neural {
    drivers: Drivers,
    traffic: NeuralTraffic,
    /// When it was last asked, and whether it had power then.
    asked: (Instant, bool),
}

impl Neural {
    /// None without an engine or without counters of its traffic.
    pub(super) fn open(channels: &ChannelList) -> Option<Self> {
        let drivers = Drivers::find();
        if drivers.0.is_empty() {
            return None;
        }
        let asked = (Instant::now(), drivers.powered());
        Some(Self {
            drivers,
            traffic: NeuralTraffic::open(channels)?,
            asked,
        })
    }

    /// The share of the time since the last call it moved data, percent.
    pub(super) fn busy(&mut self) -> Option<f32> {
        let (now, powered) = (Instant::now(), self.drivers.powered());
        let (at, was_powered) = std::mem::replace(&mut self.asked, (now, powered));
        if !powered && rested(now - at, was_powered) {
            return Some(0.);
        }
        self.traffic.sample()
    }
}

/// Whether an engine without power now did nothing since it was asked
/// `elapsed` ago, when it had power or not.
fn rested(elapsed: Duration, powered: bool) -> bool {
    !powered && elapsed < POWER_HELD
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_short_interval_without_power_goes_unread() {
        let second = Duration::from_secs(1);
        assert!(rested(second, false));
        // It may have worked until just after the last call.
        assert!(!rested(second, true));
        // Long enough for power to have come and gone.
        assert!(!rested(10 * second, false));
    }
}
