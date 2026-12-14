//! The power the chip's parts draw and the clocks they run at, from the
//! counters of IOReport, the private library behind `powermetrics`, which any
//! user may read.
//!
//! Energies come from three places. macOS 27 keeps its best ones in the
//! AppleCLPC driver (`clpc`); `Energy Model` is the one every version has,
//! but there its counters may stand still; and the `PMP` histograms tell how
//! long each processor cluster drew how much, which takes longer to read and
//! is only asked without the first. An energy that did not change
//! over an interval is no reading rather than zero watts, unless a counter
//! of the same source moved.
//!
//! The clocks come from how long each core was in each of its states, with
//! the tables of `cpu` telling what clock a state is.
//!
//! How busy the built-in drive is comes from its controller's links to the
//! flash storage, which are awake (`L0`) while it works.
//!
//! How busy the neural engine is comes from its memory traffic, which is read
//! apart from the rest (`NeuralTraffic`) as it is not read every time.

use std::{
    collections::BTreeMap,
    ffi::{c_char, c_int, c_void},
    sync::LazyLock,
    time::Instant,
};

use super::{
    CFArrayGetCount, CFArrayGetTypeID, CFArrayGetValueAtIndex, CFArrayRef, CFDictionaryRef,
    CFGetTypeID, CFMutableDictionaryRef, CFRelease, CFStringRef, CFTypeRef, IOObjectRelease,
    IORegistryEntryGetRegistryEntryID, cf_string, clpc, cpu, dictionary, is_dictionary,
    property_string, services, string, sysctl_string,
};
use crate::hardware::CpuPower;

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFTypeArrayCallBacks: c_void;
    static kCFTypeDictionaryKeyCallBacks: c_void;
    static kCFTypeDictionaryValueCallBacks: c_void;

    fn CFArrayCreateMutable(
        allocator: *const c_void,
        capacity: isize,
        callbacks: *const c_void,
    ) -> *mut c_void;
    fn CFArrayAppendValue(array: *mut c_void, value: CFTypeRef);
    fn CFDictionaryCreateMutable(
        allocator: *const c_void,
        capacity: isize,
        key_callbacks: *const c_void,
        value_callbacks: *const c_void,
    ) -> CFMutableDictionaryRef;
    fn CFDictionaryCreateMutableCopy(
        allocator: *const c_void,
        capacity: isize,
        dictionary: CFDictionaryRef,
    ) -> CFMutableDictionaryRef;
    fn CFDictionarySetValue(dictionary: CFMutableDictionaryRef, key: CFTypeRef, value: CFTypeRef);
    fn CFNumberCreate(allocator: *const c_void, kind: isize, value: *const c_void) -> CFTypeRef;
}

unsafe extern "C" {
    fn dlopen(path: *const c_char, mode: c_int) -> *mut c_void;
    fn dlsym(library: *mut c_void, name: *const c_char) -> *mut c_void;
}

/// The library's functions, looked up rather than linked against: Apple
/// documents it nowhere, and a macOS without it, or without one of them, would
/// not start Argus at all. Without it they answer with nothing.
macro_rules! library {
    ($(fn $name:ident($($argument:ident: $kind:ty),* $(,)?) -> $answer:ty;)*) => {
        #[allow(non_snake_case)]
        struct Library {
            $($name: unsafe extern "C" fn($($kind),*) -> $answer,)*
        }

        static LIBRARY: LazyLock<Option<Library>> = LazyLock::new(|| {
            const LAZILY: c_int = 1;
            // SAFETY: each symbol is looked up by name, and is a function of
            // the signature it is declared with below.
            unsafe {
                let library = dlopen(c"/usr/lib/libIOReport.dylib".as_ptr(), LAZILY);
                if library.is_null() {
                    return None;
                }
                Some(Library {
                    $($name: {
                        let symbol = dlsym(library, concat!(stringify!($name), "\0").as_ptr().cast());
                        if symbol.is_null() {
                            return None;
                        }
                        std::mem::transmute::<
                            *mut c_void,
                            unsafe extern "C" fn($($kind),*) -> $answer,
                        >(symbol)
                    },)*
                })
            }
        });

        $(#[allow(non_snake_case)]
        unsafe fn $name($($argument: $kind),*) -> $answer {
            match &*LIBRARY {
                Some(library) => unsafe { (library.$name)($($argument),*) },
                // SAFETY: a pointer or a number, for which zero is nothing.
                None => unsafe { std::mem::zeroed() },
            }
        })*
    };
}

library! {
    fn IOReportCopyAllChannels(a: u64, b: u64) -> CFDictionaryRef;
    fn IOReportCreateSubscription(
        a: CFTypeRef,
        channels: CFMutableDictionaryRef,
        subscribed: *mut CFMutableDictionaryRef,
        d: u64,
        e: CFTypeRef,
    ) -> CFTypeRef;
    fn IOReportCreateSamples(
        subscription: CFTypeRef,
        channels: CFMutableDictionaryRef,
        c: CFTypeRef,
    ) -> CFDictionaryRef;
    fn IOReportCreateSamplesDelta(
        before: CFDictionaryRef,
        now: CFDictionaryRef,
        c: CFTypeRef,
    ) -> CFDictionaryRef;
    fn IOReportChannelGetGroup(channel: CFDictionaryRef) -> CFStringRef;
    fn IOReportChannelGetSubGroup(channel: CFDictionaryRef) -> CFStringRef;
    fn IOReportChannelGetChannelName(channel: CFDictionaryRef) -> CFStringRef;
    fn IOReportChannelGetUnitLabel(channel: CFDictionaryRef) -> CFStringRef;
    fn IOReportSimpleGetIntegerValue(channel: CFDictionaryRef, index: c_int) -> i64;
    fn IOReportStateGetCount(channel: CFDictionaryRef) -> c_int;
    fn IOReportStateGetNameForIndex(channel: CFDictionaryRef, index: c_int) -> CFStringRef;
    fn IOReportStateGetResidency(channel: CFDictionaryRef, index: c_int) -> i64;
}

const SINT64: isize = 4;
const CHANNELS: &str = "IOReportChannels";
const CLPC: &str = "CLPC";
const ENERGY_MODEL: &str = "Energy Model";
const CORES: (&str, &str) = ("CPU Stats", "CPU Core Performance States");
const GRAPHICS: (&str, &str) = ("GPU Stats", "GPU Performance States");
/// The controller of the built-in drive, "Apple NAND Storage".
const STORAGE: &str = "ANS2";

/// A retained CoreFoundation object, released with its owner.
pub(super) struct Owned(pub(super) CFTypeRef);

impl Owned {
    pub(super) fn new(value: CFTypeRef) -> Option<Self> {
        // Not `then_some`: it would make, and release, one of nothing.
        (!value.is_null()).then(|| Self(value))
    }

    pub(super) fn string(text: &str) -> Option<Self> {
        Self::new(cf_string(text))
    }

    fn number(value: i64) -> Option<Self> {
        Self::new(unsafe { CFNumberCreate(std::ptr::null(), SINT64, (&raw const value).cast()) })
    }

    pub(super) fn array(values: &[&Self]) -> Option<Self> {
        let array = Self::new(unsafe {
            CFArrayCreateMutable(std::ptr::null(), 0, &raw const kCFTypeArrayCallBacks)
        })?;
        for value in values {
            array.push(value.0);
        }
        Some(array)
    }

    fn dictionary(entries: &[(&str, &Self)]) -> Option<Self> {
        let dictionary = Self::new(unsafe {
            CFDictionaryCreateMutable(
                std::ptr::null(),
                0,
                &raw const kCFTypeDictionaryKeyCallBacks,
                &raw const kCFTypeDictionaryValueCallBacks,
            )
        })?;
        for (key, value) in entries {
            dictionary.set(key, value)?;
        }
        Some(dictionary)
    }

    /// Appends to the array this is.
    fn push(&self, value: CFTypeRef) {
        unsafe { CFArrayAppendValue(self.0.cast_mut(), value) };
    }

    /// Sets an entry of the dictionary this is.
    fn set(&self, key: &str, value: &Self) -> Option<()> {
        let key = Self::string(key)?;
        unsafe { CFDictionarySetValue(self.0.cast_mut(), key.0, value.0) };
        Some(())
    }
}

// SAFETY: the objects are immutable once built, and their reference counts
// are atomic; only one thread holds each.
unsafe impl Send for Owned {}

impl Drop for Owned {
    fn drop(&mut self) {
        unsafe { CFRelease(self.0) };
    }
}

/// What an energy counter covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Domain {
    Cores,
    Graphics,
    Memory,
    Package,
}

/// The channel's name without the die it is of: `DIE_0_CPU Energy` and the
/// like on chips of several dies. None where it is the whole chip's.
fn of_die(channel: &str) -> Option<&str> {
    let (die, name) = channel.strip_prefix("DIE_")?.split_once('_')?;
    (!die.is_empty() && die.bytes().all(|b| b.is_ascii_digit())).then_some(name)
}

impl Domain {
    fn of(channel: &str) -> Option<Self> {
        let channel = of_die(channel).unwrap_or(channel);
        if channel.ends_with("CPU Energy") {
            Some(Self::Cores)
        } else if channel == "GPU Energy" {
            Some(Self::Graphics)
        } else if channel.starts_with("DRAM") {
            Some(Self::Memory)
        } else if channel == "Package Energy" {
            Some(Self::Package)
        } else {
            None
        }
    }

    fn channel(self) -> &'static str {
        match self {
            Self::Cores => "CPU Energy",
            Self::Graphics => "GPU Energy",
            Self::Memory => "DRAM",
            Self::Package => "Package Energy",
        }
    }

    fn slot(self, power: &mut CpuPower) -> &mut Option<f32> {
        match self {
            Self::Cores => &mut power.cores,
            Self::Graphics => &mut power.graphics,
            Self::Memory => &mut power.memory,
            Self::Package => &mut power.package,
        }
    }
}

/// One channel of a sample, as long as the sample lives.
#[derive(Clone, Copy)]
struct Channel(CFDictionaryRef);

impl Channel {
    fn group(self) -> String {
        string(unsafe { IOReportChannelGetGroup(self.0) }).unwrap_or_default()
    }

    fn subgroup(self) -> String {
        string(unsafe { IOReportChannelGetSubGroup(self.0) }).unwrap_or_default()
    }

    fn name(self) -> String {
        string(unsafe { IOReportChannelGetChannelName(self.0) }).unwrap_or_default()
    }

    fn unit(self) -> String {
        let unit = string(unsafe { IOReportChannelGetUnitLabel(self.0) }).unwrap_or_default();
        unit.trim().to_owned()
    }

    fn value(self) -> i64 {
        unsafe { IOReportSimpleGetIntegerValue(self.0, 0) }
    }

    /// How long the channel was in each of its states, by name.
    fn residencies(self) -> Vec<(String, i64)> {
        let count = unsafe { IOReportStateGetCount(self.0) };
        (0..count)
            .map(|index| {
                let name = string(unsafe { IOReportStateGetNameForIndex(self.0, index) });
                let residency = unsafe { IOReportStateGetResidency(self.0, index) };
                (name.unwrap_or_default(), residency)
            })
            .collect()
    }

    /// Whether this module reads it, the histograms only `without_clpc`.
    fn wanted(self, without_clpc: bool) -> bool {
        let (group, subgroup) = (self.group(), self.subgroup());
        match (group.as_str(), subgroup.as_str()) {
            (ENERGY_MODEL, _) => Domain::of(&self.name()).is_some(),
            CORES | GRAPHICS => true,
            (STORAGE, subgroup) => is_storage_link(subgroup, &self.name()),
            (group, subgroup) => without_clpc && is_cluster_power(group, subgroup, &self.name()),
        }
    }
}

/// The channels of a channel list or of a sample.
fn channels(list: &Owned) -> impl Iterator<Item = Channel> {
    let array: Option<CFArrayRef> = dictionary(list.0, CHANNELS)
        .filter(|array| unsafe { CFGetTypeID(*array) == CFArrayGetTypeID() });
    let count = array.map_or(0, |array| unsafe { CFArrayGetCount(array) });
    (0..count)
        .filter_map(move |index| Some(unsafe { CFArrayGetValueAtIndex(array?, index) }))
        .filter(|channel| is_dictionary(*channel))
        .map(Channel)
}

/// The channels of the AppleCLPC driver, which IOReport leaves out of its
/// list. A channel is described the way the list would describe it.
fn clpc_channels() -> Vec<Owned> {
    let macos = sysctl_string("kern.osproductversion").unwrap_or_default();
    let mut found = Vec::new();
    for service in services("AppleCLPC") {
        let mut driver = 0u64;
        let known = unsafe { IORegistryEntryGetRegistryEntryID(service, &mut driver) } == 0;
        let reports = property_string(service, "CFBundleIdentifier")
            .filter(|_| known)
            .and_then(|bundle| clpc::reports(&bundle, &macos));
        unsafe { IOObjectRelease(service) };
        for (report, domain) in reports.into_iter().flatten() {
            found.extend(clpc_channel(driver, report, domain.channel()));
        }
    }
    found
}

fn clpc_channel(driver: u64, report: u64, name: &str) -> Option<Owned> {
    // One element of a simple integer report about power, in nanojoules.
    const KIND: i64 = 1 | (2 << 16) | (1 << 32);
    const NANOJOULES: i64 = (3 << 56) | (118 << 32);
    let info = Owned::dictionary(&[("IOReportChannelUnit", &Owned::number(NANOJOULES)?)])?;
    let legend = Owned::array(&[
        &Owned::number(report.cast_signed())?,
        &Owned::number(KIND)?,
        &Owned::string(name)?,
    ])?;
    Owned::dictionary(&[
        ("DriverID", &Owned::number(driver.cast_signed())?),
        ("DriverName", &Owned::string("AppleCLPC")?),
        ("IOReportGroupName", &Owned::string(CLPC)?),
        ("IOReportSubGroupName", &Owned::string("Energy Counters")?),
        ("IOReportChannelInfo", &info),
        ("LegendChannel", &legend),
    ])
}

/// What the chip did between two samples.
#[derive(Debug, Clone, Default)]
pub(super) struct Activity {
    pub(super) power: CpuPower,
    /// By processor; those that did not run are left out.
    pub(super) cores: Vec<(u32, cpu::Clock)>,
    pub(super) graphics: Option<cpu::Clock>,
    /// The share of the time the built-in drive was at work, percent.
    pub(super) storage: Option<f32>,
}

/// What the states of the residency channels mean on this chip.
struct Clocks {
    /// The steps of each core's channel, with the processor it is.
    cores: BTreeMap<String, (u32, Vec<u32>)>,
    graphics: Vec<u32>,
}

impl Clocks {
    fn read(all: &Owned) -> Self {
        let names: Vec<String> = channels(all)
            .filter(|channel| channel.group() == CORES.0 && channel.subgroup() == CORES.1)
            .map(Channel::name)
            .collect();
        let (places, tables) = (cpu::places(), cpu::Tables::read());
        let cores = cpu::channel_processors(&names, &places)
            .into_iter()
            .filter_map(|(name, processor)| {
                let steps = tables.cluster(*places.get(&processor)?)?.to_vec();
                Some((name, (processor, steps)))
            })
            .collect();
        Self {
            cores,
            graphics: tables.graphics().unwrap_or_default().to_vec(),
        }
    }
}

/// The list of all channels, thousands of them and slow to make: read once,
/// for everything that looks for its own in it.
pub(super) struct ChannelList(Owned);

impl ChannelList {
    pub(super) fn read() -> Option<Self> {
        Owned::new(unsafe { IOReportCopyAllChannels(0, 0) }).map(Self)
    }
}

/// Some of the channels, with their last sample to compare the next one with.
struct Subscription {
    subscription: Owned,
    channels: Owned,
    before: Option<(Owned, Instant)>,
}

impl Subscription {
    /// To the `selected` ones of the channel list `all`; none for none.
    fn open(all: &Owned, selected: &Owned) -> Option<Self> {
        if unsafe { CFArrayGetCount(selected.0) } == 0 {
            return None;
        }
        let asked =
            Owned::new(unsafe { CFDictionaryCreateMutableCopy(std::ptr::null(), 0, all.0) })?;
        asked.set(CHANNELS, selected)?;
        let mut subscribed = std::ptr::null_mut();
        let subscription = Owned::new(unsafe {
            IOReportCreateSubscription(
                std::ptr::null(),
                asked.0.cast_mut(),
                &mut subscribed,
                0,
                std::ptr::null(),
            )
        })?;
        let mut opened = Self {
            subscription,
            channels: Owned::new(subscribed).unwrap_or(asked),
            before: None,
        };
        opened.before = opened.read();
        Some(opened)
    }

    fn read(&self) -> Option<(Owned, Instant)> {
        let at = Instant::now();
        let sample = unsafe {
            IOReportCreateSamples(
                self.subscription.0,
                self.channels.0.cast_mut(),
                std::ptr::null(),
            )
        };
        Some((Owned::new(sample)?, at))
    }

    /// What the channels counted since the last call, or since `open`, and
    /// the seconds it took them.
    fn sample(&mut self) -> Option<(Owned, f64)> {
        let now = self.read()?;
        let (before, at) = self.before.replace(now)?;
        let (now, now_at) = self.before.as_ref()?;
        let seconds = now_at.duration_since(at).as_secs_f64();
        let delta =
            Owned::new(unsafe { IOReportCreateSamplesDelta(before.0, now.0, std::ptr::null()) })?;
        (seconds > 0.).then_some((delta, seconds))
    }
}

/// The counters read every time.
pub(super) struct IoReport {
    subscription: Subscription,
    clocks: Clocks,
    /// While the AppleCLPC driver has yet to show that it counts: how many
    /// samples in a row told nothing of the cores.
    trial: Option<u32>,
}

/// The samples after which the driver's counters are given up. The cores are
/// never without any work that long.
const TRIAL: u32 = 5;

impl IoReport {
    /// None where IOReport has none of the channels, as in a virtual machine.
    pub(super) fn open(list: &ChannelList) -> Option<Self> {
        // A version of macOS whose driver counts under other numbers may
        // refuse the known ones, and the rest along with them.
        Some(clpc_channels())
            .filter(|clpc| !clpc.is_empty())
            .and_then(|clpc| Self::with(list, &clpc))
            .or_else(|| Self::with(list, &[]))
    }

    fn with(ChannelList(all): &ChannelList, clpc: &[Owned]) -> Option<Self> {
        let selected = Owned::array(&[])?;
        for channel in channels(all).filter(|channel| channel.wanted(clpc.is_empty())) {
            selected.push(channel.0);
        }
        for channel in clpc {
            selected.push(channel.0);
        }
        Some(Self {
            subscription: Subscription::open(all, &selected)?,
            clocks: Clocks::read(all),
            trial: (!clpc.is_empty()).then_some(0),
        })
    }

    /// The fastest step of the graphics cores, MHz.
    pub(super) fn graphics_max(&self) -> Option<u32> {
        self.clocks.graphics.last().copied()
    }

    /// The activity since the last call, or since `open`. `system_watts` is
    /// what the whole machine draws, to tell counters that catch up.
    pub(super) fn sample(&mut self, system_watts: Option<f32>) -> Activity {
        let Some((delta, seconds)) = self.subscription.sample() else {
            return Activity::default();
        };
        let activity = activity(&delta, seconds, system_watts, &self.clocks);
        self.trial = judge(self.trial, activity.power.cores.is_some());
        if self.trial.is_some_and(|silent| silent >= TRIAL) {
            // Nor did `Energy Model` say it: the histograms are left, which
            // were not asked along with the driver.
            self.trial = None;
            if let Some(other) = ChannelList::read().and_then(|list| Self::with(&list, &[])) {
                *self = other;
            }
        }
        activity
    }
}

/// The trial after another sample: over with the first one that tells of the
/// cores.
fn judge(trial: Option<u32>, told: bool) -> Option<u32> {
    trial.filter(|_| !told).map(|silent| silent + 1)
}

/// How much of the time the neural engine moved data: a histogram of its
/// memory traffic for each of its links, which goes on only while the engine
/// has power.
pub(super) struct NeuralTraffic(Subscription);

impl NeuralTraffic {
    pub(super) fn open(ChannelList(all): &ChannelList) -> Option<Self> {
        let selected = Owned::array(&[])?;
        for channel in channels(all).filter(|channel| {
            is_neural_traffic(&channel.group(), &channel.subgroup(), &channel.name())
        }) {
            selected.push(channel.0);
        }
        Subscription::open(all, &selected).map(Self)
    }

    /// The share since the last call, percent. The links work side by side:
    /// the engine is as busy as the busiest.
    pub(super) fn sample(&mut self) -> Option<f32> {
        let (delta, _) = self.0.sample()?;
        channels(&delta)
            .filter_map(|channel| moving(&channel.residencies()))
            .reduce(f32::max)
    }
}

fn activity(delta: &Owned, seconds: f64, system_watts: Option<f32>, clocks: &Clocks) -> Activity {
    let mut cores = Vec::new();
    let mut graphics = None;
    let (mut clpc, mut model) = (Meter::default(), Meter::default());
    let mut clusters: Vec<(String, Option<f32>)> = Vec::new();
    let mut storage: Option<f32> = None;
    for channel in channels(delta) {
        let (group, subgroup, name) = (channel.group(), channel.subgroup(), channel.name());
        match (group.as_str(), subgroup.as_str()) {
            CORES => {
                if let Some((processor, steps)) = clocks.cores.get(&name)
                    && let Some(clock) = cpu::clock(&channel.residencies(), steps)
                {
                    cores.push((*processor, clock));
                }
            }
            GRAPHICS => graphics = cpu::clock(&channel.residencies(), &clocks.graphics),
            // The links work side by side: the drive is as busy as the busiest.
            (STORAGE, _) => {
                if let Some(awake) = link_awake(&channel.residencies()) {
                    storage = Some(storage.unwrap_or(0.).max(awake));
                }
            }
            (CLPC, _) => clpc.add(&name, channel.value(), &channel.unit()),
            (ENERGY_MODEL, _) => model.add(&name, channel.value(), &channel.unit()),
            _ if is_cluster_power(&group, &subgroup, &name) => {
                clusters.push((group, histogram_watts(&channel.residencies())));
            }
            _ => {}
        }
    }
    let (clpc, model) = (
        clpc.power(seconds, system_watts),
        model.power(seconds, system_watts),
    );
    Activity {
        power: CpuPower {
            package: clpc.package.or(model.package),
            cores: clpc.cores.or(model.cores).or(cluster_total(&clusters)),
            graphics: clpc.graphics.or(model.graphics),
            memory: clpc.memory.or(model.memory),
        },
        cores,
        graphics,
        storage,
    }
}

/// Whether a channel of the storage controller is one of its links: `Link 0
/// states` in the group `PCIE0`.
fn is_storage_link(subgroup: &str, channel: &str) -> bool {
    subgroup.starts_with("PCIE") && channel.starts_with("Link") && channel.ends_with("states")
}

/// The share of the time a link was awake, percent. It sleeps within
/// microseconds of its last transfer. One without storage behind it was in
/// none of its states.
fn link_awake(residencies: &[(String, i64)]) -> Option<f32> {
    let (mut total, mut awake) = (0., None);
    for (name, residency) in residencies {
        let residency = u64::try_from(*residency).ok()? as f64;
        total += residency;
        if name.trim() == "L0" {
            awake = Some(residency);
        }
    }
    (total > 0.).then(|| Some((awake? / total * 100.) as f32))?
}

/// Whether a channel is the traffic of a link of the neural engine, both
/// ways: `ANE0 RD+WR` or `ANE L1 RD+WR` in the group `PMP` or `PMP0`.
fn is_neural_traffic(group: &str, subgroup: &str, channel: &str) -> bool {
    let channel = channel.trim();
    is_power_manager(group)
        && subgroup == "AF BW"
        && channel.starts_with("ANE")
        && channel.ends_with("RD+WR")
}

/// The share of a traffic histogram's samples that are above its lowest step,
/// percent: that one holds those without any traffic. Nothing is sampled
/// while the engine has no power.
fn moving(residencies: &[(String, i64)]) -> Option<f32> {
    let mut samples = residencies
        .iter()
        .map(|(_, samples)| u64::try_from(*samples).ok());
    let still = samples.next()?? as f64;
    let moving = samples.sum::<Option<u64>>()? as f64;
    Some(if moving > 0. {
        (moving / (still + moving) * 100.) as f32
    } else {
        0.
    })
}

/// The energies one source counted, in joules, and whether of one die alone.
#[derive(Default)]
struct Meter {
    joules: Vec<(Domain, f64, bool)>,
}

impl Meter {
    fn add(&mut self, channel: &str, value: i64, unit: &str) {
        let scale = match unit {
            "mJ" => 1e-3,
            "uJ" | "µJ" => 1e-6,
            "nJ" => 1e-9,
            _ => return,
        };
        if let Some(domain) = Domain::of(channel).filter(|_| value >= 0) {
            let die = of_die(channel).is_some();
            self.joules.push((domain, value as f64 * scale, die));
        }
    }

    /// The dies' counters of one domain add up, unless the chip has one for
    /// all of them too.
    fn power(&self, seconds: f64, system_watts: Option<f32>) -> CpuPower {
        let mut power = CpuPower::default();
        if !self.joules.iter().any(|(_, joules, _)| *joules > 0.) {
            return power;
        }
        let whole = |wanted: Domain| {
            self.joules
                .iter()
                .any(|(domain, joules, die)| *domain == wanted && !die && *joules > 0.)
        };
        for (domain, joules, die) in &self.joules {
            if *die && whole(*domain) {
                continue;
            }
            // Where the processor's own counters stand still, one that runs
            // says nothing about the others: zero is only believed of the
            // graphics cores, which do idle.
            if *joules == 0. && *domain != Domain::Graphics {
                continue;
            }
            let slot = domain.slot(&mut power);
            *slot = Some(slot.unwrap_or(0.) + (joules / seconds) as f32);
        }
        for domain in [
            Domain::Cores,
            Domain::Graphics,
            Domain::Memory,
            Domain::Package,
        ] {
            let slot = domain.slot(&mut power);
            *slot = slot.filter(|watts| !catches_up(*watts, system_watts));
        }
        power
    }
}

/// Whether a counter that stood still delivered it all at once: far more than
/// the whole machine draws. The margin is wide, as the machine's own meter
/// lags behind a sudden load.
fn catches_up(watts: f32, system_watts: Option<f32>) -> bool {
    system_watts.is_some_and(|system| system > 0. && watts > 10. * system + 100.)
}

/// Whether a group is that of the chip's power manager, or of one die's:
/// `PMP`, `PMP0`.
fn is_power_manager(group: &str) -> bool {
    let die = group.strip_prefix("PMP");
    die.is_some_and(|die| die.bytes().all(|b| b.is_ascii_digit()))
}

/// Whether a channel is a processor cluster's power histogram: `EACC0`,
/// `PACC`, `MACC1` in the group `PMP` or `PMP0`, and the same with ` SRAM`.
fn is_cluster_power(group: &str, subgroup: &str, channel: &str) -> bool {
    let cluster = channel.strip_suffix(" SRAM").unwrap_or(channel).as_bytes();
    is_power_manager(group)
        && subgroup == "Energy"
        && matches!(cluster, [b'A'..=b'Z', b'A', b'C', b'C', rest @ ..]
            if rest.iter().all(u8::is_ascii_digit))
}

/// The watts of a histogram whose states are named by them (`0.250W`, `1W`):
/// their average weighted by residency. The lowest is where an idle cluster
/// is, and counts as nothing.
fn histogram_watts(residencies: &[(String, i64)]) -> Option<f32> {
    let (mut total, mut sum) = (0., 0.);
    for (index, (name, residency)) in residencies.iter().enumerate() {
        let watts: f64 = name.trim().strip_suffix('W')?.parse().ok()?;
        let residency = u64::try_from(*residency).ok()? as f64;
        total += residency;
        if index > 0 {
            sum += watts * residency;
        }
    }
    (total > 0.).then(|| (sum / total) as f32)
}

/// The clusters' total, each of which has to have a reading. Some chips list
/// them twice, for the chip (`PMP`) and for each die (`PMP0`).
fn cluster_total(clusters: &[(String, Option<f32>)]) -> Option<f32> {
    let whole = clusters.iter().any(|(group, _)| group == "PMP");
    let counted: Vec<_> = clusters
        .iter()
        .filter(|(group, _)| !whole || group == "PMP")
        .collect();
    if counted.is_empty() {
        return None;
    }
    counted.iter().map(|(_, watts)| *watts).sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_is_not_released() {
        assert!(Owned::new(std::ptr::null()).is_none());
    }

    fn states(states: &[(&str, i64)]) -> Vec<(String, i64)> {
        states
            .iter()
            .map(|(name, residency)| ((*name).to_owned(), *residency))
            .collect()
    }

    #[test]
    fn energies_become_watts_by_their_unit() {
        let mut meter = Meter::default();
        meter.add("DIE_0_CPU Energy", 4_000, "mJ");
        meter.add("DIE_1_CPU Energy", 2_000_000, "uJ");
        meter.add("GPU Energy", 1_000_000_000, "nJ");
        meter.add("DRAM0", 5, "events");
        meter.add("ANE", 5, "mJ");
        let power = meter.power(2., None);
        assert_eq!(power.cores, Some(3.));
        assert_eq!(power.graphics, Some(0.5));
        assert_eq!((power.memory, power.package), (None, None));
    }

    #[test]
    fn the_dies_add_up_for_every_domain_and_count_once() {
        let mut meter = Meter::default();
        for die in 0..2 {
            for part in ["GPU Energy", "DRAM", "Package Energy"] {
                meter.add(&format!("DIE_{die}_{part}"), 1_000, "mJ");
            }
        }
        let power = meter.power(1., None);
        assert_eq!(power.graphics, Some(2.));
        assert_eq!((power.memory, power.package), (Some(2.), Some(2.)));
        meter.add("GPU Energy", 2_500, "mJ");
        assert_eq!(meter.power(1., None).graphics, Some(2.5));
        assert_eq!(Domain::of("DIE_X_GPU Energy"), None);
    }

    #[test]
    fn a_driver_that_never_counts_the_cores_is_given_up() {
        let after = |samples: &[bool]| {
            samples
                .iter()
                .fold(Some(0), |trial, told| judge(trial, *told))
        };
        assert_eq!(after(&[false; TRIAL as usize]), Some(TRIAL));
        // It counted once: what it leaves out later is no reason.
        assert_eq!(after(&[false, true, false, false]), None);
    }

    #[test]
    fn this_machines_library_is_found() {
        assert!(LIBRARY.is_some());
    }

    #[test]
    fn counters_that_stand_still_are_no_reading() {
        let mut meter = Meter::default();
        meter.add("CPU Energy", 0, "nJ");
        meter.add("GPU Energy", 0, "nJ");
        assert_eq!(meter.power(1., None).graphics, None);
        // The package counted, so the graphics cores did idle.
        meter.add("Package Energy", 3_000_000_000, "nJ");
        let power = meter.power(1., None);
        assert_eq!((power.graphics, power.package), (Some(0.), Some(3.)));
        assert_eq!(power.cores, None);
    }

    #[test]
    fn counters_that_catch_up_are_no_reading() {
        let mut meter = Meter::default();
        meter.add("CPU Energy", 300_000, "mJ");
        assert_eq!(meter.power(1., Some(16.)).cores, None);
        assert_eq!(meter.power(1., Some(30.)).cores, Some(300.));
        assert_eq!(meter.power(1., None).cores, Some(300.));
        assert_eq!(meter.power(1., Some(0.)).cores, Some(300.));
    }

    #[test]
    fn a_drive_is_busy_while_a_link_to_its_storage_is_awake() {
        let link = [("L0", 300), ("L1.0", 200), ("L1.1", 0), ("L1.2", 500)];
        assert_eq!(link_awake(&states(&link)), Some(30.));
        // Nothing behind the link, or states of another kind.
        assert_eq!(link_awake(&states(&[("L0", 0), ("L1.2", 0)])), None);
        assert_eq!(link_awake(&states(&[("ON", 10)])), None);
        assert!(is_storage_link("PCIE0", "Link 0 states"));
        assert!(!is_storage_link("Power", "Power state"));
    }

    #[test]
    fn the_neural_engine_is_busy_while_it_moves_data() {
        let samples = [("   1GB/s", 60), ("   2GB/s", 10), ("  32GB/s", 30)];
        assert_eq!(moving(&states(&samples)), Some(40.));
        assert_eq!(moving(&states(&[("1GB/s", 0), ("2GB/s", 9)])), Some(100.));
        // Without power, nothing is sampled.
        assert_eq!(moving(&states(&[("1GB/s", 0), ("2GB/s", 0)])), Some(0.));
        assert_eq!(moving(&states(&[("1GB/s", 5), ("2GB/s", -1)])), None);
        assert_eq!(moving(&[]), None);
        assert!(is_neural_traffic("PMP", "AF BW", "ANE0 RD+WR"));
        assert!(is_neural_traffic("PMP0", "AF BW", "ANE L1 RD+WR"));
        assert!(!is_neural_traffic("PMP0", "AF BW", "ANE L1 RD"));
        assert!(!is_neural_traffic("PMP0", "DCS BW", "ANE L1 RD+WR"));
        assert!(!is_neural_traffic("PMP0", "AF BW", "AMCC RD+WR"));
    }

    #[test]
    fn a_power_histogram_is_averaged_with_the_lowest_state_as_nothing() {
        let bins = [("  0.250W", 10), ("1W", 30), ("2W", 10)];
        assert_eq!(histogram_watts(&states(&bins)), Some(1.));
        assert_eq!(histogram_watts(&states(&[("IDLE", 3), ("1W", 3)])), None);
        assert_eq!(histogram_watts(&states(&[("1W", 3), ("2W", -1)])), None);
        assert_eq!(histogram_watts(&states(&[("1W", 0), ("2W", 0)])), None);
        assert_eq!(histogram_watts(&[]), None);
    }

    #[test]
    fn clusters_count_once_and_only_together() {
        let cluster = |group: &str, watts| (group.to_owned(), watts);
        let dies = [cluster("PMP0", Some(1.)), cluster("PMP1", Some(2.))];
        assert_eq!(cluster_total(&dies), Some(3.));
        let both = [cluster("PMP", Some(3.)), cluster("PMP0", Some(1.))];
        assert_eq!(cluster_total(&both), Some(3.));
        let part = [cluster("PMP", Some(3.)), cluster("PMP", None)];
        assert_eq!(cluster_total(&part), None);
        assert_eq!(cluster_total(&[]), None);
    }

    #[test]
    fn cluster_histograms_are_told_by_name() {
        for channel in ["EACC0", "PACC0", "MACC1", "PACC", "PACC0 SRAM"] {
            assert!(is_cluster_power("PMP", "Energy", channel), "{channel}");
            assert!(is_cluster_power("PMP1", "Energy", channel), "{channel}");
        }
        for channel in ["AGX", "AGX SRAM", "pACC0", "PACC0 DTL", "PACC0X", "ACC"] {
            assert!(!is_cluster_power("PMP", "Energy", channel), "{channel}");
        }
        assert!(!is_cluster_power("PMPX", "Energy", "PACC0"));
        assert!(!is_cluster_power("PMP", "Energy Counters", "PACC0"));
    }
}
