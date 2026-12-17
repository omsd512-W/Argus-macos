//! Temperatures, fans and power rails of the system management controller,
//! read over the `AppleSMC` user client, which a standard user may open.
//! Only read commands are sent.
//!
//! The protocol and the meaning of the keys follow macmon
//! (github.com/vladkens/macmon): `Tp*` and `Te*` are sensors on the
//! processor's cores, `Tg*` on the graphics cores. Which of them sits on which
//! core is not documented, so only their average is reported. `Ts*` are
//! elsewhere on the die and stay up to 27 degrees behind the cores under load
//! (an M4; 13 on an M5 Max), so they only count where there are no others, and
//! of them not the `Ts*P`, which do not follow the load at all.
//!
//! Cores without power have no temperature: their sensors read a few degrees,
//! or exactly 40 on the larger chips from M3 on. They are passed over while
//! they do, not for good, as any core may be without power when Argus starts.

use std::ffi::{c_int, c_void};

use super::{IOObjectRelease, IoObject, registry_name, services};

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn mach_task_self() -> u32;
    fn IOServiceOpen(service: IoObject, task: u32, kind: u32, connection: *mut u32) -> c_int;
    fn IOServiceClose(connection: u32) -> c_int;
    fn IOConnectCallStructMethod(
        connection: u32,
        selector: u32,
        input: *const c_void,
        input_size: usize,
        output: *mut c_void,
        output_size: *mut usize,
    ) -> c_int;
}

const SELECTOR: u32 = 2;
const READ_BYTES: u8 = 5;
const READ_INDEX: u8 = 8;
const READ_KEY_INFO: u8 = 9;
/// More keys than any controller has: an answer above it is garbage.
const MAX_KEYS: u32 = 100_000;

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct KeyInfo {
    data_size: u32,
    data_type: u32,
    attributes: u8,
}

/// `SMCKeyData`, both what is asked and what is answered.
#[repr(C)]
#[derive(Default, Clone, Copy)]
struct KeyData {
    key: u32,
    version: [u16; 3],
    limits: [u32; 4],
    key_info: KeyInfo,
    result: u8,
    status: u8,
    data8: u8,
    data32: u32,
    bytes: [u8; 32],
}

/// A key and how to read it, looked up once.
#[derive(Clone, Copy)]
struct Sensor {
    key: u32,
    info: KeyInfo,
}

pub(super) struct Smc {
    connection: u32,
    cpu: Vec<Sensor>,
    gpu: Vec<Sensor>,
    fans: Vec<Sensor>,
    memory_power: Vec<Sensor>,
    system_power: Vec<Sensor>,
}

impl Smc {
    /// Opens the controller and picks the sensors that answer. None on a Mac
    /// without one, such as a virtual machine.
    pub(super) fn open() -> Option<Self> {
        let mut smc = Self {
            connection: connect()?,
            cpu: Vec::new(),
            gpu: Vec::new(),
            fans: Vec::new(),
            memory_power: Vec::new(),
            system_power: Vec::new(),
        };
        // The total, then what comes in from the power supply.
        smc.system_power = [*b"PSTR", *b"PDTR", *b"PD0R"]
            .into_iter()
            .filter_map(|name| smc.sensor(name))
            .collect();
        let count = smc.sensor(*b"#KEY").and_then(|key| smc.read(key))?;
        let mut keys: Vec<[u8; 4]> = (0..u32_of(&count)?.min(MAX_KEYS))
            .filter_map(|index| smc.key_at(index))
            .collect();
        keys.sort_unstable();
        keys.dedup();
        let mut near = Vec::new();
        for name in keys {
            let Some(kind) = SensorKind::of(name) else {
                continue;
            };
            let Some(sensor) = smc.sensor(name) else {
                continue;
            };
            let answers = match kind {
                SensorKind::Cpu | SensorKind::NearCpu | SensorKind::Gpu => {
                    smc.celsius(sensor).is_some()
                }
                // A temporary read failure must not renumber the other fans.
                SensorKind::Fan => true,
                SensorKind::MemoryPower => smc.number(sensor).is_some(),
            };
            if !answers {
                continue;
            }
            match kind {
                SensorKind::Cpu => smc.cpu.push(sensor),
                SensorKind::NearCpu => near.push(sensor),
                SensorKind::Gpu => smc.gpu.push(sensor),
                SensorKind::Fan => smc.fans.push(sensor),
                SensorKind::MemoryPower => smc.memory_power.push(sensor),
            }
        }
        if smc.cpu.is_empty() {
            smc.cpu = near;
        }
        Some(smc)
    }

    /// The processor cores' average, °C.
    pub(super) fn cpu_celsius(&self) -> Option<f32> {
        self.average(&self.cpu)
    }

    /// The graphics cores' average, °C.
    pub(super) fn gpu_celsius(&self) -> Option<f32> {
        self.average(&self.gpu)
    }

    /// Each fan's speed in revolutions per minute, in the fans' order.
    pub(super) fn fans(&self) -> Vec<(u8, f32)> {
        self.fans
            .iter()
            .filter_map(|fan| {
                // SensorKind::Fan accepts only F0Ac through F9Ac.
                let channel = fan.key.to_be_bytes()[1] - b'0';
                self.number(*fan).map(|rpm| (channel, rpm))
            })
            .collect()
    }

    /// What the whole machine draws, watts.
    pub(super) fn system_watts(&self) -> Option<f32> {
        self.system_power
            .iter()
            .filter_map(|key| self.number(*key))
            .find(|watts| *watts > 0.)
    }

    /// What the memory draws, watts: the sum over the dies, each of which
    /// has to answer.
    pub(super) fn memory_watts(&self) -> Option<f32> {
        if self.memory_power.is_empty() {
            return None;
        }
        self.memory_power.iter().map(|key| self.number(*key)).sum()
    }

    fn average(&self, sensors: &[Sensor]) -> Option<f32> {
        let readings: Vec<f32> = sensors
            .iter()
            .filter_map(|sensor| self.celsius(*sensor).and_then(plausible))
            .collect();
        (!readings.is_empty()).then(|| readings.iter().sum::<f32>() / readings.len() as f32)
    }

    fn celsius(&self, sensor: Sensor) -> Option<f32> {
        let bytes = self.read(sensor)?;
        celsius(sensor.info.data_type.to_be_bytes(), &bytes)
    }

    fn number(&self, sensor: Sensor) -> Option<f32> {
        let bytes = self.read(sensor)?;
        number(sensor.info.data_type.to_be_bytes(), &bytes)
            .filter(|value| value.is_finite() && (0.0..=100_000.).contains(value))
    }

    fn read(&self, sensor: Sensor) -> Option<Vec<u8>> {
        let answer = self.call(&KeyData {
            key: sensor.key,
            key_info: sensor.info,
            data8: READ_BYTES,
            ..KeyData::default()
        })?;
        answer
            .bytes
            .get(..sensor.info.data_size as usize)
            .map(<[u8]>::to_vec)
    }

    fn sensor(&self, name: [u8; 4]) -> Option<Sensor> {
        let key = u32::from_be_bytes(name);
        let answer = self.call(&KeyData {
            key,
            data8: READ_KEY_INFO,
            ..KeyData::default()
        })?;
        Some(Sensor {
            key,
            info: answer.key_info,
        })
    }

    fn key_at(&self, index: u32) -> Option<[u8; 4]> {
        let answer = self.call(&KeyData {
            data8: READ_INDEX,
            data32: index,
            ..KeyData::default()
        })?;
        Some(answer.key.to_be_bytes())
    }

    fn call(&self, request: &KeyData) -> Option<KeyData> {
        let mut answer = KeyData::default();
        let mut size = std::mem::size_of::<KeyData>();
        let kr = unsafe {
            IOConnectCallStructMethod(
                self.connection,
                SELECTOR,
                (&raw const *request).cast(),
                size,
                (&raw mut answer).cast(),
                &mut size,
            )
        };
        (kr == 0 && answer.result == 0).then_some(answer)
    }
}

impl Drop for Smc {
    fn drop(&mut self) {
        unsafe { IOServiceClose(self.connection) };
    }
}

/// Apple silicon lists several `AppleSMC` services; the keys are behind the
/// one of this name.
fn connect() -> Option<u32> {
    let mut connection = None;
    for service in services("AppleSMC") {
        if connection.is_none() && registry_name(service).as_deref() == Some("AppleSMCKeysEndpoint")
        {
            let mut opened = 0;
            if unsafe { IOServiceOpen(service, mach_task_self(), 0, &mut opened) } == 0 {
                connection = Some(opened);
            }
        }
        unsafe { IOObjectRelease(service) };
    }
    connection
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SensorKind {
    Cpu,
    /// On the processor's die, but not at its cores.
    NearCpu,
    Gpu,
    Fan,
    MemoryPower,
}

impl SensorKind {
    fn of(name: [u8; 4]) -> Option<Self> {
        match &name {
            [b'P', b'Z', b'D', b'1'..=b'9'] => Some(Self::MemoryPower),
            [b'F', b'0'..=b'9', b'A', b'c'] => Some(Self::Fan),
            [b'T', b'p' | b'e', ..] => Some(Self::Cpu),
            [b'T', b's', _, last] if *last != b'P' => Some(Self::NearCpu),
            [b'T', b'g', ..] => Some(Self::Gpu),
            _ => None,
        }
    }
}

/// What a sensor without power reads is no temperature: from -9 to 8.4
/// degrees, or `PARKED`.
fn plausible(celsius: f32) -> Option<f32> {
    (celsius > 10. && celsius <= 150. && celsius != PARKED).then_some(celsius)
}

/// What every sensor of a cluster without power reads on M3 Max, M4 Pro and
/// M4 Max. They measure in 64ths of a degree and finer, so that leaving out a
/// true one of exactly this changes nothing.
const PARKED: f32 = 40.;

/// A temperature in one of the types its keys have: a little-endian float, or
/// big-endian fixed point with eight bits after the point (`sp78`) or two
/// (`fpe2`), as their names say.
fn celsius(kind: [u8; 4], bytes: &[u8]) -> Option<f32> {
    match (&kind, bytes) {
        (b"flt ", &[a, b, c, d]) => Some(f32::from_le_bytes([a, b, c, d])),
        (b"sp78", &[a, b]) => Some(f32::from(i16::from_be_bytes([a, b])) / 256.),
        (b"fpe2", &[a, b]) => Some(f32::from(u16::from_be_bytes([a, b])) / 4.),
        _ => None,
    }
}

/// Any other number; `fpe2` in whole ones, as fans use it.
fn number(kind: [u8; 4], bytes: &[u8]) -> Option<f32> {
    match (&kind, bytes) {
        (b"flt ", &[a, b, c, d]) => Some(f32::from_le_bytes([a, b, c, d])),
        (b"fpe2", &[a, b]) => Some(f32::from(u16::from_be_bytes([a, b]) >> 2)),
        (b"ui8 ", &[a]) => Some(f32::from(a)),
        (b"ui16", &[a, b]) => Some(f32::from(u16::from_be_bytes([a, b]))),
        _ => None,
    }
}

fn u32_of(bytes: &[u8]) -> Option<u32> {
    Some(u32::from_be_bytes(bytes.try_into().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_request_matches_the_drivers_layout() {
        assert_eq!(std::mem::size_of::<KeyData>(), 80);
        assert_eq!(std::mem::offset_of!(KeyData, key_info), 28);
        assert_eq!(std::mem::offset_of!(KeyData, result), 40);
        assert_eq!(std::mem::offset_of!(KeyData, data32), 44);
        assert_eq!(std::mem::offset_of!(KeyData, bytes), 48);
    }

    #[test]
    fn keys_are_told_apart_by_name() {
        for (name, kind) in [
            (b"Tp01", Some(SensorKind::Cpu)),
            (b"Te05", Some(SensorKind::Cpu)),
            (b"Ts0D", Some(SensorKind::NearCpu)),
            (b"Ts0P", None),
            (b"Tg0f", Some(SensorKind::Gpu)),
            (b"TB0T", None),
            (b"F0Ac", Some(SensorKind::Fan)),
            (b"F0Mx", None),
            (b"PSTR", None),
            (b"PZD1", Some(SensorKind::MemoryPower)),
            (b"PZD0", None),
            (b"PZDT", None),
        ] {
            assert_eq!(SensorKind::of(*name), kind, "{name:?}");
        }
    }

    #[test]
    fn readings_decode_by_their_type() {
        assert_eq!(celsius(*b"flt ", &50f32.to_le_bytes()), Some(50.));
        assert_eq!(celsius(*b"sp78", &[0x32, 0x80]), Some(50.5));
        assert_eq!(celsius(*b"sp78", &[0xfb, 0x00]), Some(-5.));
        assert_eq!(celsius(*b"fpe2", &[0x00, 0xca]), Some(50.5));
        assert_eq!(celsius(*b"ui16", &[0x32, 0x80]), None);
        assert_eq!(celsius(*b"sp78", &[0x32]), None);
        assert_eq!(number(*b"fpe2", &(1200u16 << 2).to_be_bytes()), Some(1200.));
        assert_eq!(number(*b"hex_", &[1]), None);
    }

    #[test]
    fn sensors_without_power_are_no_reading() {
        for value in [10.5, 39.984375, 40.015625, 50., 112.] {
            assert_eq!(plausible(value), Some(value));
        }
        for value in [-8.75, 0., 8.425, 10., 40., 150.1, f32::NAN] {
            assert_eq!(plausible(value), None);
        }
    }
}
