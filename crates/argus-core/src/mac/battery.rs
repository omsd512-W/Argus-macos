//! The battery of a portable Mac, as its power controller publishes it in the
//! I/O registry (`AppleSmartBattery`), open to any account.
//!
//! The controller counts charge, in mAh, where the shared model has energy,
//! in mWh. Both are converted with the cells' nominal voltage, the one a
//! battery's rated energy is given by: the voltage of the moment would make
//! the designed capacity rise while charging.
//!
//! macOS 27 moved the charges and the temperature out of the entry itself,
//! into its `BatteryData` and that of the pack below it. Each is looked for
//! in all of these (`Readings::counted`).

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use super::{
    CFArrayGetCount, CFArrayGetTypeID, CFGetTypeID, CFTypeRef, IoObject, dictionary, dictionary_of,
    number, property_boolean, property_number, property_string, release, release_object, services,
    string,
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
    /// What the battery holds when full now, and what it was made to hold.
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

/// A number by its name in one of the places the controller keeps them.
type Numbers<'a> = dyn Fn(&str) -> Option<i64> + 'a;

/// The data of the pack, which macOS 27 lists below the battery: to be
/// released when done. No Mac has more than one.
fn pack_data() -> Option<CFTypeRef> {
    let mut found = None;
    for pack in services("AppleSmartBatteryPack") {
        if found.is_none() {
            found = dictionary_of(pack, "BatteryData");
        }
        release_object(pack);
    }
    found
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
        let flag = |name| property_boolean(entry, name) == Some(true);
        let text = |name| property_string(entry, name).unwrap_or_default();
        let data = dictionary_of(entry, "BatteryData");
        let pack = pack_data();
        let within = |data: Option<CFTypeRef>, name: &str| dictionary(data?, name).and_then(number);
        let mut readings = Self {
            charging: flag("IsCharging"),
            charged: flag("FullyCharged"),
            plugged_in: flag("ExternalConnected"),
            critical: flag("AtCriticalLevel"),
            model: text("DeviceName"),
            manufacturer: text("Manufacturer"),
            serial: text("Serial"),
            ..Self::counted(
                &|name| property_number(entry, name),
                &|name| within(data, name),
                &|name| within(pack, name),
            )
        };
        if let Some(data) = data {
            readings.cells = dictionary(data, "CellVoltage").and_then(|cells| unsafe {
                (CFGetTypeID(cells) == CFArrayGetTypeID()).then(|| CFArrayGetCount(cells) as i64)
            });
            if readings.serial.is_empty() {
                readings.serial = dictionary(data, "Serial")
                    .and_then(string)
                    .unwrap_or_default();
            }
        }
        data.into_iter().chain(pack).for_each(release);
        Some(readings)
    }

    /// The numbers alone, from those of the entry itself, of its
    /// `BatteryData` and of its pack's, by name. The same name means the same
    /// in each, but for the levels: `BatteryData` has a `CurrentCapacity` of
    /// its own, and no charge is ever told by that name.
    fn counted(entry: &Numbers, data: &Numbers, pack: &Numbers) -> Self {
        // A charge that is not kept where it is asked for may be there as 0.
        let charge = |name: &str| {
            [entry, data, pack]
                .iter()
                .find_map(|numbers| numbers(name).filter(|value| *value > 0))
        };
        // A missing reading may be published as zero. Validate each source
        // before letting it take precedence over the next one.
        let centidegrees = [entry, data, pack]
            .into_iter()
            .find_map(|numbers| numbers("Temperature").filter(|value| (1..10_000).contains(value)));
        Self {
            level: entry("CurrentCapacity"),
            full_level: entry("MaxCapacity"),
            charge: charge("AppleRawCurrentCapacity").or_else(|| charge("RemainingCapacity")),
            full_charge: charge("NominalChargeCapacity")
                .or_else(|| charge("AppleRawMaxCapacity"))
                .or_else(|| charge("FullChargeCapacity")),
            designed_charge: charge("DesignCapacity"),
            cycles: entry("CycleCount").or_else(|| data("CycleCount")),
            millivolts: entry("Voltage"),
            milliamperes: entry("Amperage"),
            centidegrees,
            minutes_left: entry("TimeRemaining"),
            ..Self::default()
        }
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
            temperature: self.centidegrees.map(|value| value as f32 / 100.),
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

    fn counted(
        entry: &[(&str, i64)],
        data: &[(&str, i64)],
        pack: &[(&str, i64)],
    ) -> Option<BatteryStats> {
        fn of<'a>(known: &'a [(&str, i64)]) -> impl Fn(&str) -> Option<i64> + 'a {
            move |name| Some(known.iter().find(|(key, _)| *key == name)?.1)
        }
        Readings::counted(&of(entry), &of(data), &of(pack)).stats()
    }

    #[test]
    fn the_first_valid_temperature_wins() {
        let temperature = |entry, data, pack| {
            counted(
                &[
                    ("CurrentCapacity", 80),
                    ("MaxCapacity", 100),
                    ("Temperature", entry),
                ],
                &[("Temperature", data)],
                &[("Temperature", pack)],
            )
            .unwrap()
            .temperature
        };
        assert_eq!(temperature(3_041, 2_765, 2_989), Some(30.41));
        assert_eq!(temperature(0, 2_765, 2_989), Some(27.65));
        assert_eq!(temperature(0, 0, 2_989), Some(29.89));
        assert_eq!(temperature(-1, 10_000, 2_989), Some(29.89));
        assert_eq!(temperature(0, 10_000, -1), None);
    }

    /// The same battery, by where each system keeps its numbers.
    #[test]
    fn charges_are_found_wherever_the_system_keeps_them() {
        const LEVEL: [(&str, i64); 4] = [
            ("CurrentCapacity", 81),
            ("MaxCapacity", 100),
            ("CycleCount", 0),
            ("Voltage", 11_900),
        ];
        let with = |more: &[(&'static str, i64)]| [&LEVEL, more].concat();
        // Until macOS 26, all on the entry; `BatteryData` repeats some.
        let before = counted(
            &with(&[
                ("AppleRawCurrentCapacity", 4_918),
                ("AppleRawMaxCapacity", 5_100),
                ("NominalChargeCapacity", 5_118),
                ("DesignCapacity", 6_075),
                ("Temperature", 3_092),
            ]),
            &[("CurrentCapacity", 81), ("DesignCapacity", 6_075)],
            &[],
        )
        .unwrap();
        assert_eq!(before.capacity, Some(56_360));
        assert_eq!(before.info.full_capacity, Some(58_652));
        assert_eq!(before.info.designed_capacity, Some(69_619));
        assert_eq!(before.info.cycle_count, Some(0));
        assert_eq!(before.temperature, Some(30.92));

        // macOS 27: the charges in `BatteryData`, the temperature in the pack.
        let data = [
            ("CurrentCapacity", 81),
            ("RemainingCapacity", 4_918),
            ("NominalChargeCapacity", 5_118),
            ("FullChargeCapacity", 5_100),
            ("DesignCapacity", 6_075),
        ];
        let pack = [
            ("AppleRawCurrentCapacity", 4_918),
            ("AppleRawMaxCapacity", 5_100),
            ("DesignCapacity", 6_075),
            ("Temperature", 3_092),
        ];
        let after = counted(&LEVEL, &data, &pack).unwrap();
        assert_eq!(after.info, before.info);
        assert_eq!(
            (after.percent, after.capacity, after.temperature),
            (before.percent, before.capacity, before.temperature)
        );

        // In the pack alone, and with places kept empty before it.
        let empty = data.map(|(name, _)| (name, 0));
        let pack_only = counted(&LEVEL, &empty, &pack).unwrap();
        assert_eq!(pack_only.capacity, before.capacity);
        assert_eq!(pack_only.info.full_capacity, Some(58_446));
        // A percentage is not taken for a charge.
        let none = counted(&LEVEL, &data[..1], &[]).unwrap();
        assert_eq!((none.capacity, none.info.full_capacity), (None, None));
        assert_eq!((none.percent, none.temperature), (81., None));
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
