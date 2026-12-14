//! The processor: what it is made of, and the clocks its cores run at.
//!
//! An Apple chip has two or three kinds of cores. `hw.perflevelN` names them
//! from the fastest down, with how many there are, but not which processor is
//! which: they are numbered by cluster, the slower clusters first. Each
//! processor's node in the device tree has its cluster and the cluster's
//! letter, `P` for the fastest, `E` for the efficiency cores, and `M` for the
//! cores in between: the slower kind on M5 Pro and Max, and a third one on M6,
//! where they are in one cluster with the fastest.

use std::collections::BTreeMap;

use super::{
    property_data, property_number, registry_name, release_object, services, sysctl_string,
    sysctl_u64,
};
use crate::hardware::{CpuInfo, CpuThread};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Super,
    Performance,
    Efficiency,
}

/// One kind of core, as the system names and counts it.
#[derive(Debug, Clone, Copy)]
struct Level {
    kind: Kind,
    cores: u32,
    processors: u32,
}

/// The kinds of cores, the fastest first; none on an Intel Mac.
fn levels() -> Vec<Level> {
    let count = sysctl_u64("hw.nperflevels").unwrap_or(0).min(8);
    (0..count)
        .map(|index| {
            let value =
                |name: &str| sysctl_u64(&format!("hw.perflevel{index}.{name}")).unwrap_or(0) as u32;
            let name = sysctl_string(&format!("hw.perflevel{index}.name"));
            Level {
                kind: match name.as_deref() {
                    Some("Super") => Kind::Super,
                    Some("Performance") => Kind::Performance,
                    Some("Efficiency") => Kind::Efficiency,
                    // macOS 12 does not name them, and has only these two.
                    _ if index == 0 => Kind::Performance,
                    _ => Kind::Efficiency,
                },
                cores: value("physicalcpu"),
                processors: value("logicalcpu"),
            }
        })
        .collect()
}

/// The clusters' letters, the fastest first.
const LETTERS: [u8; 3] = *b"PME";

/// Where a processor sits, from its node in the device tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Place {
    /// `P`, `M` or `E`.
    pub(super) letter: u8,
    pub(super) cluster: u32,
    /// The cluster's number on its die, where the chip has several: those of
    /// an M5 Ultra's second one are 16 to 18.
    pub(super) on_die: u32,
}

/// Every processor's place, by its number.
pub(super) fn places() -> BTreeMap<u32, Place> {
    let mut nodes = Vec::new();
    for node in services("IOPlatformDevice") {
        let id = |name: &str| {
            let bytes = property_data(node, name)?;
            Some(u32::from_le_bytes(bytes.get(..4)?.try_into().ok()?))
        };
        let place = registry_name(node)
            .and_then(|name| name.strip_prefix("cpu")?.parse().ok())
            .and_then(|node_number: u32| {
                let letter = *property_data(node, "cluster-type")?.first()?;
                let cluster = id("cluster-id")?;
                let on_die = id("die-cluster-id").unwrap_or(cluster);
                let number = property_number(node, "logical-cpu-id")
                    .and_then(|number| u32::try_from(number).ok());
                let place = Place {
                    letter,
                    cluster,
                    on_die,
                };
                Some((node_number, number, place))
            });
        nodes.extend(place);
        release_object(node);
    }
    numbered(nodes)
}

/// The places by the numbers the system counts its processors with. It counts
/// the nodes there are, so that a node's own number would be another one where
/// a core before it were left out.
fn numbered(mut nodes: Vec<(u32, Option<u32>, Place)>) -> BTreeMap<u32, Place> {
    nodes.sort_unstable_by_key(|(node, ..)| *node);
    (0..)
        .zip(nodes)
        .map(|(rank, (_, number, place))| (number.unwrap_or(rank), place))
        .collect()
}

/// Each processor's kind. The letters and the levels both go from the fastest
/// to the slowest; where they do not fit together, the processors are taken to
/// be numbered from the slowest level up, as on every chip so far.
fn kinds(levels: &[Level], places: &BTreeMap<u32, Place>, processors: u32) -> Vec<Kind> {
    let letters: Vec<u8> = LETTERS
        .into_iter()
        .filter(|letter| places.values().any(|place| place.letter == *letter))
        .collect();
    let of_letter = |letter: u8| {
        places
            .values()
            .filter(|place| place.letter == letter)
            .count() as u32
    };
    let fits = places.len() == processors as usize
        && letters.len() == levels.len()
        && letters
            .iter()
            .zip(levels)
            .all(|(letter, level)| of_letter(*letter) == level.processors);
    if fits {
        let kind = |place: &Place| {
            let level = letters.iter().position(|letter| *letter == place.letter)?;
            Some(levels[level].kind)
        };
        return places
            .values()
            .map(|place| kind(place).unwrap_or(Kind::Performance))
            .collect();
    }
    levels
        .iter()
        .rev()
        .flat_map(|level| std::iter::repeat_n(level.kind, level.processors as usize))
        .chain(std::iter::repeat(Kind::Performance))
        .take(processors as usize)
        .collect()
}

/// The caches of one kind of core, as the system tells them.
#[derive(Debug, Clone, Copy, Default)]
struct Caches {
    cores: u64,
    /// Each core's, for instructions and data.
    first: u64,
    /// The one `sharing` of these cores have together.
    second: u64,
    sharing: u64,
    /// The other kinds that use the same one, a bit for each.
    with: u64,
}

fn caches() -> Vec<Caches> {
    let count = sysctl_u64("hw.nperflevels").unwrap_or(0).min(8);
    (0..count)
        .map(|index| {
            let value =
                |name: &str| sysctl_u64(&format!("hw.perflevel{index}.{name}")).unwrap_or(0);
            Caches {
                cores: value("physicalcpu"),
                first: value("l1dcachesize") + value("l1icachesize"),
                second: value("l2cachesize"),
                sharing: value("cpusperl2"),
                with: value("sharesl2"),
            }
        })
        .collect()
}

/// The sizes of the first and the second level over the whole chip.
fn cache_sizes(kinds: &[Caches]) -> (u64, u64) {
    let first = kinds.iter().map(|kind| kind.first * kind.cores).sum();
    let second = (0..)
        .zip(kinds)
        // Counted with the kind before: the two fastest kinds of an M6 have
        // one cache between them, which each of them tells.
        .filter(|(index, kind)| kind.with & ((1 << index) - 1) == 0)
        .map(|(_, kind)| kind.second * kind.cores.div_ceil(kind.sharing.max(1)))
        .sum();
    (first, second)
}

pub(super) fn cpu_info() -> CpuInfo {
    let name = sysctl_string("machdep.cpu.brand_string")
        .or_else(|| sysctl_string("hw.model"))
        .unwrap_or_default();
    let apple = name.starts_with("Apple");
    let vendor = if apple {
        "Apple".to_owned()
    } else {
        sysctl_string("machdep.cpu.vendor").unwrap_or_default()
    };
    let logical = sysctl_u64("hw.logicalcpu").unwrap_or(1) as u32;
    let cores = sysctl_u64("hw.physicalcpu").unwrap_or(1) as u32;
    let levels = levels();
    let of = |kind: Kind| {
        levels
            .iter()
            .filter(|level| level.kind == kind)
            .map(|level| level.cores)
            .sum()
    };
    let threads = kinds(&levels, &places(), logical)
        .into_iter()
        .zip(0..)
        .map(|(kind, index): (Kind, u32)| CpuThread {
            group: 0,
            processor: u8::try_from(index).unwrap_or(0),
            core: if cores == 0 { index } else { index % cores },
            super_core: kind == Kind::Super,
            efficient: kind == Kind::Efficiency,
            low_power: false,
        })
        .collect();
    let of_one = |name: &str| sysctl_u64(name).unwrap_or(0);
    let (l1, l2) = cache_sizes(&caches());
    let total = |per_chip: u64, one: &str| {
        if per_chip > 0 { per_chip } else { of_one(one) }
    };
    CpuInfo {
        name,
        vendor,
        family: of_one("machdep.cpu.family") as u32,
        model: of_one("machdep.cpu.model") as u32,
        stepping: of_one("machdep.cpu.stepping") as u32,
        base_mhz: (of_one("hw.cpufrequency") / 1_000_000) as u32,
        hybrid: levels.len() > 1,
        sockets: 1,
        cores,
        super_cores: of(Kind::Super),
        performance_cores: of(Kind::Performance),
        efficiency_cores: of(Kind::Efficiency),
        logical,
        l1: total(l1, "hw.l1dcachesize"),
        l2: total(l2, "hw.l2cachesize"),
        l3: of_one("hw.l3cachesize"),
        threads,
        virtualization: sysctl_u64("kern.hv_support") == Some(1),
        ..CpuInfo::default()
    }
}

/// The clocks a cluster or the graphics cores step through, MHz, the slowest
/// first. The power manager keeps them as pairs of a frequency, in Hz up to
/// M3 and in kHz from M4 on, and a voltage.
fn steps(table: &[u8]) -> Option<Vec<u32>> {
    let raw: Vec<u32> = table
        .as_chunks::<8>()
        .0
        .iter()
        .map(|[a, b, c, d, ..]| u32::from_le_bytes([*a, *b, *c, *d]))
        .skip_while(|frequency| *frequency == 0)
        .collect();
    let unit = if raw.iter().any(|frequency| *frequency > 100_000_000) {
        1_000_000
    } else {
        1_000
    };
    let steps: Vec<u32> = raw.iter().map(|frequency| frequency / unit).collect();
    // The graphics cores of an M4 have steps slower than the one before
    // them, so that only the ends tell a table of clocks.
    let plausible = steps.iter().all(|mhz| (100..=12_000).contains(mhz))
        && steps.iter().min() == steps.first()
        && steps.iter().max() == steps.last();
    (plausible && !steps.is_empty()).then_some(steps)
}

/// The clock tables of the power manager's node.
pub(super) struct Tables {
    /// By cluster, the number of its table.
    clusters: BTreeMap<u32, u8>,
    tables: BTreeMap<String, Vec<u32>>,
}

impl Tables {
    pub(super) fn read() -> Self {
        let mut read = Self {
            clusters: BTreeMap::new(),
            tables: BTreeMap::new(),
        };
        for node in services("AppleARMIODevice") {
            // M6 moved the tables to a node of their own.
            if matches!(registry_name(node).as_deref(), Some("pmgr" | "pmgr-child")) {
                read.add(|name| property_data(node, name));
            }
            release_object(node);
        }
        read
    }

    fn add(&mut self, property: impl Fn(&str) -> Option<Vec<u8>>) {
        // M5 and later say which table a cluster has.
        for (number, cluster) in cluster_records(&property("acc-clusters").unwrap_or_default()) {
            self.clusters.entry(u32::from(cluster)).or_insert(number);
        }
        let numbers = self.clusters.values().map(|number| cluster_table(*number));
        let names: Vec<String> = numbers
            .chain([cluster_table(1), cluster_table(5), GRAPHICS.to_owned()])
            .collect();
        for name in names {
            if !self.tables.contains_key(&name)
                && let Some(steps) = property(&name).as_deref().and_then(steps)
            {
                self.tables.insert(name, steps);
            }
        }
    }

    /// The steps of the cluster at `place`.
    pub(super) fn cluster(&self, place: Place) -> Option<&[u32]> {
        let table = |number: u8| self.tables.get(&cluster_table(number));
        // These two have the same number on every chip; the records of an M5
        // and an M6 give the efficiency cores another one, not theirs.
        let usual = match place.letter {
            b'E' => table(1),
            b'P' => table(5),
            _ => None,
        };
        // The dies have the same clusters, and only the first one's are told.
        let own = || {
            [place.cluster, place.on_die]
                .iter()
                .find_map(|cluster| table(*self.clusters.get(cluster)?))
        };
        usual.or_else(own).map(Vec::as_slice)
    }

    pub(super) fn graphics(&self) -> Option<&[u32]> {
        self.tables.get(GRAPHICS).map(Vec::as_slice)
    }
}

/// The table's number and the cluster's of each record of `acc-clusters`. They
/// are the first two bytes of eight; from M6 on, flags and the cluster's name
/// (`EACC`, `PACC0`) in 16 bytes follow, which make it 28.
fn cluster_records(bytes: &[u8]) -> Vec<(u8, u8)> {
    if let (named, []) = bytes.as_chunks::<28>()
        && !named.is_empty()
        && named.iter().all(|record| &record[13..16] == b"ACC")
    {
        return named.iter().map(|record| (record[0], record[1])).collect();
    }
    let records = bytes.as_chunks::<8>().0;
    records
        .iter()
        .map(|record| (record[0], record[1]))
        .collect()
}

const GRAPHICS: &str = "voltage-states9";

fn cluster_table(number: u8) -> String {
    format!("voltage-states{number}-sram")
}

/// How long a core ran, and the clock it ran at on average.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Clock {
    pub(super) mhz: f64,
    pub(super) active: f64,
}

/// The clock over an interval, from how long a core was in each state: `DOWN`,
/// `IDLE` or `OFF`, then the steps in order. None for one that did not run,
/// and where the table does not cover the states it was in.
pub(super) fn clock(residencies: &[(String, i64)], steps: &[u32]) -> Option<Clock> {
    let running: Vec<f64> = residencies
        .iter()
        .skip_while(|(state, _)| matches!(state.as_str(), "DOWN" | "IDLE" | "OFF"))
        .map(|(_, residency)| (*residency).max(0) as f64)
        .collect();
    let (covered, beyond) = running.split_at_checked(steps.len())?;
    let active: f64 = covered.iter().sum();
    if steps.is_empty() || active <= 0. || beyond.iter().any(|residency| *residency > 0.) {
        return None;
    }
    let cycles: f64 = covered
        .iter()
        .zip(steps)
        .map(|(residency, mhz)| residency * f64::from(*mhz))
        .sum();
    Some(Clock {
        mhz: cycles / active,
        active,
    })
}

/// A core's residency channel: the letter of its kind, and its place among
/// them as (die, cluster, core). `ECPU0`, `MCPU12` (cluster 1, core 2),
/// `PACC1_PCPU0`, and `DIE_1_PCPU1_CPU0` on chips of two dies.
pub(super) fn core_channel(name: &str) -> Option<(u8, (u32, u32, u32))> {
    let number = |digits: &str| {
        if digits.is_empty() {
            Some(0)
        } else {
            digits.parse().ok()
        }
    };
    let at = name.find("CPU")?.checked_sub(1)?;
    let letter = *name.as_bytes().get(at)?;
    if !matches!(letter, b'P' | b'M' | b'E') {
        return None;
    }
    let before = &name[..at];
    let die = match before.strip_prefix("DIE_") {
        Some(rest) => number(rest.split('_').next()?)?,
        None => 0,
    };
    let named = before
        .split('_')
        .find_map(|part| part.strip_prefix(['P', 'M', 'E'])?.strip_prefix("ACC"));
    let rest = &name[at + 4..];
    let (cluster, core) = match rest.split_once("_CPU") {
        Some((cluster, core)) => (number(cluster)?, core.parse().ok()?),
        None => (number(named.unwrap_or_default())?, rest.parse().ok()?),
    };
    Some((letter, (die, cluster, core)))
}

/// Which processor each channel is about. The processors of one letter and
/// their channels are both numbered by cluster; a kind whose counts differ is
/// left out rather than guessed.
pub(super) fn channel_processors(
    channels: &[String],
    places: &BTreeMap<u32, Place>,
) -> BTreeMap<String, u32> {
    let mut processors = BTreeMap::new();
    for letter in LETTERS {
        let mut named: Vec<_> = channels
            .iter()
            .filter_map(|name| Some((core_channel(name)?, name)))
            .filter(|((kind, _), _)| *kind == letter)
            .collect();
        named.sort();
        let numbers: Vec<u32> = places
            .iter()
            .filter(|(_, place)| place.letter == letter)
            .map(|(number, _)| *number)
            .collect();
        if named.len() == numbers.len() {
            processors.extend(
                named
                    .into_iter()
                    .zip(numbers)
                    .map(|((_, name), number)| (name.clone(), number)),
            );
        }
    }
    processors
}

#[cfg(test)]
mod tests {
    use super::*;

    fn level(kind: Kind, cores: u32) -> Level {
        Level {
            kind,
            cores,
            processors: cores,
        }
    }

    /// Processors numbered cluster by cluster.
    fn chip(clusters: &[(u8, u32)]) -> BTreeMap<u32, Place> {
        (0..)
            .zip(clusters)
            .flat_map(|(cluster, (letter, cores))| {
                std::iter::repeat_n(
                    Place {
                        letter: *letter,
                        cluster,
                        on_die: cluster,
                    },
                    *cores as usize,
                )
            })
            .zip(0..)
            .map(|(place, number)| (number, place))
            .collect()
    }

    fn m5_max() -> BTreeMap<u32, Place> {
        chip(&[(b'M', 6), (b'M', 6), (b'P', 6)])
    }

    #[test]
    fn processors_take_the_kind_of_their_clusters_letter() {
        // M4: four performance cores after six efficiency cores.
        let levels = [level(Kind::Performance, 4), level(Kind::Efficiency, 6)];
        let m4 = kinds(&levels, &chip(&[(b'E', 6), (b'P', 4)]), 10);
        assert_eq!(m4[..6], [Kind::Efficiency; 6]);
        assert_eq!(m4[6..], [Kind::Performance; 4]);
        // M5 Max: its slower cores are no efficiency cores.
        let levels = [level(Kind::Super, 6), level(Kind::Performance, 12)];
        let m5_max = kinds(&levels, &m5_max(), 18);
        assert_eq!(m5_max[..12], [Kind::Performance; 12]);
        assert_eq!(m5_max[12..], [Kind::Super; 6]);
    }

    #[test]
    fn processors_without_a_place_count_up_from_the_slowest_level() {
        let levels = [level(Kind::Performance, 2), level(Kind::Efficiency, 1)];
        assert_eq!(
            kinds(&levels, &BTreeMap::new(), 3),
            [Kind::Efficiency, Kind::Performance, Kind::Performance]
        );
        // An Intel Mac has no levels.
        assert_eq!(kinds(&[], &BTreeMap::new(), 2), [Kind::Performance; 2]);
    }

    #[test]
    fn clock_tables_decode_in_either_unit() {
        let table = |frequencies: &[u32]| {
            frequencies
                .iter()
                .flat_map(|frequency| [frequency.to_le_bytes(), 800u32.to_le_bytes()])
                .flatten()
                .collect::<Vec<u8>>()
        };
        // M4 and later, M1 to M3, and graphics cores with their off step.
        for (frequencies, mhz) in [
            (vec![1_344_000, 4_380_000], vec![1344, 4380]),
            (vec![600_000_000, 3_228_000_000], vec![600, 3228]),
            (vec![0, 338_000_000, 1_620_000_000], vec![338, 1620]),
            // An M4's, abridged.
            (
                vec![
                    0,
                    338_000_000,
                    1_056_000_000,
                    1_053_000_000,
                    1_170_000_000,
                    1_152_000_000,
                    1_578_000_000,
                ],
                vec![338, 1056, 1053, 1170, 1152, 1578],
            ),
        ] {
            assert_eq!(steps(&table(&frequencies)), Some(mhz));
        }
        // Voltages, as the tables without `-sram` have in that place.
        assert_eq!(steps(&table(&[50_103, 40_454])), None);
        assert_eq!(steps(&table(&[4_380_000, 1_344_000])), None);
        assert_eq!(steps(&table(&[0, 0])), None);
        assert_eq!(steps(&[]), None);
    }

    /// A clock table of one step.
    fn step(mhz: u32) -> Vec<u8> {
        [(mhz * 1000).to_le_bytes(), [0; 4]].concat()
    }

    fn tables(properties: &[(&str, Vec<u8>)]) -> Tables {
        let mut tables = Tables {
            clusters: BTreeMap::new(),
            tables: BTreeMap::new(),
        };
        tables.add(|name| {
            let found = properties.iter().find(|(key, _)| *key == name);
            found.map(|(_, value)| value.clone())
        });
        tables
    }

    /// As an M5 Max has them, and an M5 Ultra for both of its dies.
    fn m5_tables() -> Tables {
        let clusters = [
            [22, 0, 0, 0, 0, 0, 0, 0],
            [23, 1, 0, 0, 0, 0, 0, 0],
            [5, 2, 0, 0, 0, 0, 0, 0],
        ];
        tables(&[
            ("acc-clusters", clusters.concat()),
            ("voltage-states22-sram", step(4380)),
            ("voltage-states23-sram", step(4381)),
            ("voltage-states5-sram", step(4608)),
        ])
    }

    #[test]
    fn a_cluster_finds_the_usual_table_and_else_its_own() {
        let place = |letter, cluster| Place {
            letter,
            cluster,
            on_die: cluster,
        };
        let m5_max = m5_tables();
        assert_eq!(m5_max.cluster(place(b'M', 0)), Some(&[4380][..]));
        assert_eq!(m5_max.cluster(place(b'M', 1)), Some(&[4381][..]));
        assert_eq!(m5_max.cluster(place(b'P', 2)), Some(&[4608][..]));
        let m4 = tables(&[
            ("voltage-states1-sram", step(2892)),
            ("voltage-states5-sram", step(4512)),
        ]);
        assert_eq!(m4.cluster(place(b'E', 0)), Some(&[2892][..]));
        assert_eq!(m4.cluster(place(b'P', 1)), Some(&[4512][..]));
        assert_eq!(m4.cluster(place(b'M', 1)), None);
        assert_eq!(m4.graphics(), None);
    }

    #[test]
    fn the_second_dies_clusters_have_the_firsts_tables() {
        let second = |letter, cluster, on_die| Place {
            letter,
            cluster,
            on_die,
        };
        let m5_ultra = m5_tables();
        assert_eq!(m5_ultra.cluster(second(b'M', 16, 0)), Some(&[4380][..]));
        assert_eq!(m5_ultra.cluster(second(b'M', 17, 1)), Some(&[4381][..]));
        assert_eq!(m5_ultra.cluster(second(b'P', 18, 2)), Some(&[4608][..]));
    }

    #[test]
    fn every_core_of_an_m6_has_a_table() {
        // Its records are longer, with the clusters' names.
        let record = |table: u8, cluster: u8, name: &str| {
            let mut record = vec![0; 28];
            record[..2].copy_from_slice(&[table, cluster]);
            record[12..12 + name.len()].copy_from_slice(name.as_bytes());
            record
        };
        let clusters = [record(2, 0, "EACC"), record(5, 1, "PACC0")].concat();
        assert_eq!(cluster_records(&clusters), [(2, 0), (5, 1)]);
        let tables = tables(&[
            ("acc-clusters", clusters),
            ("voltage-states1-sram", step(2940)),
            ("voltage-states2-sram", step(5328)),
            ("voltage-states5-sram", step(4788)),
        ]);
        // Both kinds of faster cores are in one cluster, the fastest first.
        let mut m6 = chip(&[(b'E', 6), (b'P', 6)]);
        for number in 8..12 {
            m6.get_mut(&number).unwrap().letter = b'M';
        }
        let levels = [
            level(Kind::Super, 2),
            level(Kind::Performance, 4),
            level(Kind::Efficiency, 6),
        ];
        let kinds = kinds(&levels, &m6, 12);
        assert_eq!(kinds[..6], [Kind::Efficiency; 6]);
        assert_eq!(kinds[6..8], [Kind::Super; 2]);
        assert_eq!(kinds[8..], [Kind::Performance; 4]);
        let channels: Vec<String> = (0..6)
            .map(|core| format!("EACC_ECPU{core}"))
            .chain((0..6).map(|core| {
                let letter = if core < 2 { 'P' } else { 'M' };
                format!("PACC0_{letter}CPU{core}")
            }))
            .collect();
        let placed = channel_processors(&channels, &m6);
        assert_eq!(placed.len(), 12);
        assert_eq!((placed["PACC0_PCPU0"], placed["PACC0_MCPU2"]), (6, 8));
        for (number, place) in &m6 {
            let mhz = if *number < 6 { 2940 } else { 4788 };
            assert_eq!(tables.cluster(*place), Some(&[mhz][..]), "cpu{number}");
        }
    }

    #[test]
    fn a_cache_two_kinds_of_cores_share_counts_once() {
        const MB: u64 = 1 << 20;
        let kind = |cores, second, sharing, with| Caches {
            cores,
            first: 1,
            second: second * MB,
            sharing,
            with,
        };
        let m6 = [kind(2, 20, 2, 0b10), kind(4, 20, 4, 0b01), kind(6, 8, 6, 0)];
        assert_eq!(cache_sizes(&m6), (12, 28 * MB));
        let m5_max = [kind(6, 16, 6, 0), kind(12, 8, 6, 0)];
        assert_eq!(cache_sizes(&m5_max), (18, 32 * MB));
        // One with eight of its ten performance cores, in clusters of five.
        let m4_pro = [kind(8, 16, 5, 0), kind(4, 4, 4, 0)];
        assert_eq!(cache_sizes(&m4_pro), (12, 36 * MB));
        assert_eq!(cache_sizes(&[]), (0, 0));
    }

    #[test]
    fn processors_count_the_nodes_there_are() {
        let place = |cluster| Place {
            letter: b'P',
            cluster,
            on_die: cluster,
        };
        // The fourth core is left out.
        let nodes = |number: fn(u32) -> Option<u32>| {
            [(4, 1), (0, 0), (1, 0), (2, 0), (5, 1)]
                .map(|(node, cluster)| (node, number(node), place(cluster)))
                .to_vec()
        };
        let counted = numbered(nodes(|_| None));
        assert_eq!(counted.keys().copied().collect::<Vec<_>>(), [0, 1, 2, 3, 4]);
        assert_eq!((counted[&2].cluster, counted[&3].cluster), (0, 1));
        // Newer systems say it.
        let told = numbered(nodes(|node| Some(if node > 3 { node - 1 } else { node })));
        assert_eq!(told, counted);
    }

    #[test]
    fn a_clock_is_the_average_of_the_time_a_core_ran() {
        let states = |residencies: &[i64]| -> Vec<(String, i64)> {
            ["DOWN", "IDLE", "V0P2", "V1P1", "V2P0"]
                .into_iter()
                .map(str::to_owned)
                .zip(residencies.iter().copied())
                .collect()
        };
        let clock = |residencies: &[i64], steps: &[u32]| {
            super::clock(&states(residencies), steps).map(|clock| clock.mhz)
        };
        let steps = [600, 1200, 2400];
        assert_eq!(clock(&[5, 45, 10, 30, 10], &steps), Some(1320.));
        assert_eq!(clock(&[0, 100, 0, 0, 0], &steps), None);
        assert_eq!(clock(&[0, 50, 10, 0, 0], &steps[..2]), Some(600.));
        // It ran at a step the table does not have.
        assert_eq!(clock(&[0, 50, 10, 0, 5], &steps[..2]), None);
        assert_eq!(clock(&[0, 50, 10], &steps), None);
        assert_eq!(clock(&[0, 50, 10], &[]), None);
    }

    #[test]
    fn channels_find_their_processors() {
        assert_eq!(core_channel("ECPU0"), Some((b'E', (0, 0, 0))));
        assert_eq!(core_channel("MCPU12"), Some((b'M', (0, 0, 12))));
        assert_eq!(core_channel("PACC0_PCPU1"), Some((b'P', (0, 0, 1))));
        assert_eq!(core_channel("PACC1_PCPU0"), Some((b'P', (0, 1, 0))));
        assert_eq!(core_channel("DIE_1_EACC2_ECPU3"), Some((b'E', (1, 2, 3))));
        assert_eq!(core_channel("DIE_1_PCPU1_CPU3"), Some((b'P', (1, 1, 3))));
        assert_eq!(core_channel("DIE_0_PCPU_CPU2"), Some((b'P', (0, 0, 2))));
        assert_eq!(core_channel("PCPM"), None);

        let names: Vec<String> = (0..2)
            .flat_map(|cluster| (0..6).map(move |core| format!("MCPU{cluster}{core}")))
            .chain((0..6).map(|core| format!("PCPU{core}")))
            .collect();
        let found = channel_processors(&names, &m5_max());
        assert_eq!(found.len(), 18);
        assert_eq!(found["MCPU05"], 5);
        assert_eq!(found["MCPU10"], 6);
        assert_eq!(found["MCPU15"], 11);
        assert_eq!(found["PCPU0"], 12);
        // The same cores under the names that have the cluster apart, in the
        // order of the list rather than of the clusters.
        let apart: Vec<String> = (0..6)
            .flat_map(|core| (0..2).map(move |cluster| format!("MACC{cluster}_MCPU{core}")))
            .collect();
        let placed = channel_processors(&apart, &m5_max());
        assert_eq!((placed["MACC0_MCPU5"], placed["MACC1_MCPU0"]), (5, 6));
        // A core less than there are processors: none of that kind is placed.
        let found = channel_processors(&names[1..], &m5_max());
        assert_eq!(found.len(), 6);
    }

    #[test]
    fn this_machines_processor_is_described() {
        let cpu = cpu_info();
        assert!(!cpu.name.is_empty());
        assert!(cpu.logical >= 1);
        assert!(cpu.cores >= 1 && cpu.cores <= cpu.logical);
        assert_eq!(cpu.threads.len(), cpu.logical as usize);
        assert!(cpu.l1 > 0 && cpu.l2 > cpu.l1);
        let efficient = cpu.threads.iter().filter(|thread| thread.efficient);
        assert_eq!(efficient.count() as u32, cpu.efficiency_cores);
        let fastest = cpu.threads.iter().filter(|thread| thread.super_core);
        assert_eq!(fastest.count() as u32, cpu.super_cores);
    }
}
