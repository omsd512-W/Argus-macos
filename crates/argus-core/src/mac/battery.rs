//! The battery of a portable Mac, as its power controller publishes it in the
//! I/O registry (`AppleSmartBattery`), open to any account.
//!
//! The controller counts charge, in mAh, where the shared model has energy,
//! in mWh. Both are converted with the cells' nominal voltage, the one a
//! battery's rated energy is given by: the voltage of the moment would make
//! the designed capacity rise while charging.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use super::{
    CFArrayGetCount, CFArrayGetTypeID, CFGetTypeID, IoObject, dictionary, dictionary_of, number,
    property_boolean, property_number, property_string, release, release_object, services, string,
};
use crate::hardware::{BatteryInfo, BatteryStats};

/// The nominal voltage of one cell, in mV: Apple rates 6,068 mAh in three
/// cells at 69.6 Wh, and the batteries of the other models alike within 1%.
const CELL_MILLIVOLTS: i64 = 3_820;
/// How often a Mac without a battery is asked for one.
const ABSENT_FOR: Duration = Duration::from_secs(60);
/// What the controller gives for a time it is still working out, in minutes.
const TIME_UNKNOWN: i64 = 0xFFFF;

#[derive(Default)]
pub(super) struct Batteries {
    absent_until: Option<Instant>,
    /// Shared between samples while nothing in it changes.
    info: Option<Arc<BatteryInfo>>,
}

/// The controller's own values: charge in mAh, current in mA, positive into
/// the battery, voltage in mV, temperature in hundredths of a degree.
#[derive(Clone, Default)]
struct Readings {
    /// The charge shown to the user and what a full one is counted as.
    level: Option<i64>,
    full_level: Option<i64>,
    charge: Option<i64>,
    /// What the battery holds when full now, as System Settings rates its
    /// maximum capacity, and what it was made to hold.
    full_charge: Option<i64>,
    designed_charge: Option<i64>,
    cells: Option<i64>,
    cycles: Option<i64>,
    millivolts: Option<i64>,
    milliamperes: Option<i64>,
    centidegrees: Option<i64>,
    minutes_left: Option<i64>,
    charging: bool,
    charged: bool,
    plugged_in: bool,
    critical: bool,
    model: String,
    manufacturer: String,
    serial: String,
}

impl Batteries {
    pub(super) fn sample(&mut self, now: Instant) -> Vec<BatteryStats> {
        if self.absent_until.is_some_and(|until| now < until) {
            return Vec::new();
        }
        let batteries: Vec<_> = services("AppleSmartBattery")
            .into_iter()
            .filter_map(|entry| {
                let found = Readings::of(entry).and_then(|readings| self.stats(&readings));
                release_object(entry);
                found
            })
            .collect();
        self.absent_until = batteries.is_empty().then(|| now + ABSENT_FOR);
        batteries
    }

    fn stats(&mut self, readings: &Readings) -> Option<BatteryStats> {
        let mut stats = readings.stats()?;
        if let Some(info) = self.info.as_ref().filter(|info| **info == stats.info) {
            stats.info = info.clone();
        } else {
            self.info = Some(stats.info.clone());
        }
        Some(stats)
    }
}

impl Readings {
    /// None for the controller of a Mac that has no battery: a desktop's
    /// publishes the entry too.
    fn of(entry: IoObject) -> Option<Self> {
        if property_boolean(entry, "BatteryInstalled") != Some(true) {
            return None;
        }
        let number_of = |name| property_number(entry, name);
        let flag = |name| property_boolean(entry, name) == Some(true);
        let text = |name| property_string(entry, name).unwrap_or_default();
        let mut readings = Self {
            level: number_of("CurrentCapacity"),
            full_level: number_of("MaxCapacity"),
            charge: number_of("AppleRawCurrentCapacity"),
            full_charge: number_of("NominalChargeCapacity")
                .or_else(|| number_of("AppleRawMaxCapacity")),
            designed_charge: number_of("DesignCapacity"),
            cells: None,
            cycles: number_of("CycleCount"),
            millivolts: number_of("Voltage"),
            milliamperes: number_of("Amperage"),
            centidegrees: number_of("Temperature"),
            minutes_left: number_of("TimeRemaining"),
            charging: flag("IsCharging"),
            charged: flag("FullyCharged"),
            plugged_in: flag("ExternalConnected"),
            critical: flag("AtCriticalLevel"),
            model: text("DeviceName"),
            manufacturer: text("Manufacturer"),
            serial: text("Serial"),
        };
        // Some models keep part of it only among the gauge's own data.
        if let Some(data) = dictionary_of(entry, "BatteryData") {
            readings.cells = dictionary(data, "CellVoltage").and_then(|cells| unsafe {
                (CFGetTypeID(cells) == CFArrayGetTypeID()).then(|| CFArrayGetCount(cells) as i64)
            });
            let gauge = |name| dictionary(data, name).and_then(number);
            readings.designed_charge = readings.designed_charge.or_else(|| gauge("DesignCapacity"));
            readings.cycles = readings.cycles.or_else(|| gauge("CycleCount"));
            if readings.serial.is_empty() {
                readings.serial = dictionary(data, "Serial")
                    .and_then(string)
                    .unwrap_or_default();
            }
            release(data);
        }
        Some(readings)
    }

    fn cells(&self) -> Option<i64> {
        self.cells.filter(|cells| *cells > 0).or_else(|| {
            // Charged or empty, a cell stays nearer its own nominal voltage
            // than to a battery's with one cell more or less.
            let millivolts = self.millivolts.filter(|value| *value > 0)?;
            Some(((millivolts as f64 / CELL_MILLIVOLTS as f64).round() as i64).max(1))
        })
    }

    /// mWh of `charge`.
    fn energy(&self, charge: Option<i64>) -> Option<u32> {
        let charge = charge.filter(|value| *value > 0)?;
        u32::try_from(charge * self.cells()? * CELL_MILLIVOLTS / 1000).ok()
    }

    fn stats(&self) -> Option<BatteryStats> {
        let full = self.full_level.filter(|value| *value > 0)?;
        let percent = (self.level? as f32 / full as f32 * 100.).clamp(0., 100.);
        let discharging = !self.plugged_in || self.milliamperes.is_some_and(|value| value < 0);
        let state = if self.charging {
            "charging"
        } else if discharging {
            "discharging"
        } else if self.charged || percent >= 99.5 {
            "full"
        } else {
            "idle"
        };
        let celsius = self.centidegrees.map(|value| value as f32 / 100.);
        Some(BatteryStats {
            info: Arc::new(BatteryInfo {
                id: "internal".into(),
                name: self.model.clone(),
                manufacturer: self.manufacturer.clone(),
                serial: self.serial.clone(),
                chemistry: String::new(),
                designed_capacity: self.energy(self.designed_charge),
                full_capacity: self.energy(self.full_charge),
                cycle_count: self.cycles.and_then(|value| u32::try_from(value).ok()),
                manufactured: None,
            }),
            percent,
            capacity: self.energy(self.charge),
            rate: self
                .milliamperes
                .zip(self.millivolts)
                .and_then(|(current, voltage)| i32::try_from(current * voltage / 1000).ok()),
            voltage: self
                .millivolts
                .and_then(|value| u32::try_from(value).ok())
                .filter(|value| *value > 0),
            state,
            plugged_in: self.plugged_in,
            critical: self.critical,
            remaining: self
                .minutes_left
                .filter(|minutes| state == "discharging" && (1..TIME_UNKNOWN).contains(minutes))
                .map(|minutes| minutes as u32 * 60),
            temperature: celsius.filter(|value| *value > 0. && *value < 100.),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 14-inch MacBook Pro's battery, used for a while.
    fn unplugged() -> Readings {
        Readings {
            level: Some(64),
            full_level: Some(100),
            charge: Some(3_630),
            full_charge: Some(5_704),
            designed_charge: Some(6_068),
            cells: Some(3),
            cycles: Some(112),
            millivolts: Some(11_610),
            milliamperes: Some(-1_250),
            centidegrees: Some(3_041),
            minutes_left: Some(174),
            model: "bq40z651".into(),
            ..Readings::default()
        }
    }

    #[test]
    fn charge_becomes_energy_at_the_rated_voltage() {
        let stats = unplugged().stats().unwrap();
        // Sold as 69.6 Wh.
        assert_eq!(stats.info.designed_capacity, Some(69_539));
        assert_eq!(stats.info.full_capacity, Some(65_367));
        assert_eq!(stats.capacity, Some(41_599));
        assert_eq!(stats.info.cycle_count, Some(112));
        assert_eq!(stats.percent, 64.);
    }

    #[test]
    fn on_battery_power_flows_out_and_the_time_left_is_known() {
        let stats = unplugged().stats().unwrap();
        assert_eq!(stats.state, "discharging");
        assert_eq!(stats.rate, Some(-14_512));
        assert_eq!(stats.remaining, Some(174 * 60));
        assert_eq!(stats.temperature, Some(30.41));
        let unsettled = Readings {
            minutes_left: Some(TIME_UNKNOWN),
            ..unplugged()
        };
        assert_eq!(unsettled.stats().unwrap().remaining, None);
    }

    #[test]
    fn plugged_in_it_charges_rests_or_is_full() {
        let plugged = Readings {
            plugged_in: true,
            milliamperes: Some(0),
            ..unplugged()
        };
        let state = |readings: Readings| readings.stats().unwrap().state;
        assert_eq!(state(plugged.clone()), "idle");
        assert_eq!(
            state(Readings {
                charging: true,
                milliamperes: Some(2_400),
                ..plugged.clone()
            }),
            "charging"
        );
        assert_eq!(
            state(Readings {
                charged: true,
                level: Some(100),
                ..plugged.clone()
            }),
            "full"
        );
        // A charger too weak for the load: the battery makes up the rest.
        assert_eq!(
            state(Readings {
                milliamperes: Some(-600),
                ..plugged
            }),
            "discharging"
        );
    }

    #[test]
    fn cells_are_told_from_the_voltage_where_they_are_not_listed() {
        for (millivolts, cells) in [(8_700, 2), (11_100, 3), (12_900, 3), (3_900, 1)] {
            let readings = Readings {
                cells: None,
                millivolts: Some(millivolts),
                ..unplugged()
            };
            assert_eq!(readings.cells(), Some(cells), "{millivolts}");
        }
    }

    #[test]
    fn unchanged_details_are_shared_between_samples() {
        let mut batteries = Batteries::default();
        let first = batteries.stats(&unplugged()).unwrap();
        let second = batteries.stats(&unplugged()).unwrap();
        assert!(Arc::ptr_eq(&first.info, &second.info));
    }

    #[test]
    fn a_mac_without_a_battery_reports_none_and_is_not_asked_again_at_once() {
        let mut batteries = Batteries::default();
        let now = Instant::now();
        if batteries.sample(now).is_empty() {
            assert!(batteries.absent_until.is_some_and(|until| until > now));
        }
    }
}
