//! The shell surface the interface uses on macOS.
//!
//! The menu bar item stands in for the Windows tray: it shows a selected
//! percentage, brings the main window forward and hides it again, as the hotkey
//! does (`hotkey`). The desktop monitor (`desk`) and the cards beside it
//! (`flyout`) are windows of their own (`panel`). There is no taskbar to show
//! readings on, and the menu bar item has no flyouts: the functions the
//! interface shares with the Windows host exist so the interface compiles and
//! runs, and those that would change something outside the main window do
//! nothing rather than pretending to have worked.
use std::sync::{
    Arc, LazyLock, Mutex, OnceLock,
    atomic::{AtomicBool, AtomicU8, Ordering},
};
use std::time::{Duration, Instant};

use crate::macos_native;
use crate::macos_runner;
use crate::native_runtime::{HWND, Host, HostEvent, RestoredInfo};
use crate::sampler::WindowState;
use crate::settings::{
    Decimals, MenuBarStyle, Reading, RunnerColor, Settings, TaskbarMonitor, Theme, Thresholds,
    TrayMetric, TrayNetworkDirection, ValueFormat,
};
use argus_view_logic::heat::{Heat, Level};
use argus_view_logic::units::{ByteUnit, KILO, TERA};
use argus_view_logic::value_format::{self, Figure, Unit};

pub(crate) use crate::tray_anchor::Anchor;
pub(crate) use argus_view_logic::taskbar_layout::{
    Group as TaskbarGroup, Look as TaskbarLook, Target as TaskbarTarget,
};

/// The main window, as the shell names it. macOS windows are owned by GPUI;
/// the value only tells "there is a window" from "there is none".
#[derive(Clone, Copy)]
pub(crate) struct WindowHandle(pub(crate) isize);

static FLYOUT_OPEN: AtomicBool = AtomicBool::new(false);
static DESK_SHOWN: AtomicBool = AtomicBool::new(false);
static MOTION: AtomicBool = AtomicBool::new(true);
/// The system appearance the main window last reported, for the host paths
/// that answer the theme without a window of their own.
static SYSTEM_DARK: AtomicBool = AtomicBool::new(false);
/// The appearance the interface last applied: 0 unknown, 1 light, 2 dark.
static APPLIED_DARK: AtomicU8 = AtomicU8::new(0);

#[derive(Default)]
struct TrayState {
    metric: TrayMetric,
    direction: TrayNetworkDirection,
    style: MenuBarStyle,
    color: RunnerColor,
    sample: Option<TraySample>,
    bits: bool,
    paused: bool,
    thresholds: Thresholds,
    heat: Heat,
}

impl TrayState {
    fn apply(&mut self, settings: &Settings) {
        if self.color != settings.runner_color
            || (self.style == MenuBarStyle::Text) != (settings.menu_bar_style == MenuBarStyle::Text)
        {
            self.reset_hold();
        }
        self.metric = settings.tray_metric;
        self.direction = settings.tray_network_direction;
        self.style = settings.menu_bar_style;
        self.color = settings.runner_color;
    }

    fn apply_limits(&mut self, thresholds: &Thresholds) {
        if let RunnerColor::Metric(metric) = self.color
            && self.thresholds.limit(metric) != thresholds.limit(metric)
        {
            self.reset_hold();
        }
        self.thresholds.clone_from(thresholds);
    }

    fn reset_hold(&mut self) {
        self.heat = Heat::default();
        if let Some(sample) = &mut self.sample {
            sample.at = Instant::now();
        }
    }

    fn set_paused(&mut self, paused: bool) {
        if self.paused && !paused {
            // The missing interval cannot count towards a sustained alert.
            self.reset_hold();
        }
        self.paused = paused;
    }

    fn interval(&self) -> Option<Duration> {
        (self.style != MenuBarStyle::Text && !self.paused).then(|| {
            Duration::from_millis(macos_runner::interval_ms(
                self.sample.as_ref().and_then(|s| s.cpu),
            ))
        })
    }
}

/// Keep the latest readings together so changing the choice, language or
/// update notice takes effect even between background samples.
static TRAY: LazyLock<Mutex<TrayState>> = LazyLock::new(Default::default);
/// The menu reflects the explicit toggle, even during a temporary key hold.
static PAUSED: AtomicBool = AtomicBool::new(false);
/// Set when the menu bar item exists, so the sampling thread hands text
/// updates to the main thread through the host.
static TRAY_HOST: OnceLock<Host> = OnceLock::new();
static TRAY_UPDATE: Mutex<Option<String>> = Mutex::new(None);
/// The main window's stay in the menu bar, until it is back.
static AWAY: Mutex<Option<Away>> = Mutex::new(None);

/// Since when the menu bar has been all there is of Argus. Minimized to the
/// Dock, or hidden with the application (⌘H), the window is not away like
/// that: it comes back as it was left.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Away {
    since: Instant,
    /// Argus started in the menu bar, and its window has not been shown yet.
    first_show: bool,
}

impl Away {
    /// The stay goes on when the window is put away once more.
    fn begin(away: &mut Option<Self>, now: Instant, first_show: bool) {
        away.get_or_insert_with(|| {
            crate::sampler::begin_away(WindowState::Hidden);
            Self {
                since: now,
                first_show,
            }
        });
    }

    fn end(away: &mut Option<Self>, now: Instant) -> Option<RestoredInfo> {
        let stay = away.take()?;
        Some(RestoredInfo {
            from: "tray".into(),
            away_ms: now.saturating_duration_since(stay.since).as_millis() as u64,
            background_interval_ms: crate::sampler::end_away(),
            first_show: Some(stay.first_show),
        })
    }
}

fn away() -> std::sync::MutexGuard<'static, Option<Away>> {
    AWAY.lock().unwrap_or_else(|stopped| stopped.into_inner())
}

pub mod displays {
    //! Displays, as far as the interface lists them. Reading the real ones
    //! needs AppKit; until then the list is empty rather than made up.

    #[derive(Clone, Debug, Default, PartialEq, serde::Deserialize)]
    #[serde(rename_all = "camelCase", default)]
    pub struct Display {
        pub key: String,
        pub name: String,
        pub primary: bool,
        pub rect: [i32; 4],
        #[serde(skip)]
        pub monitor: isize,
    }

    impl Display {
        pub fn width(&self) -> i32 {
            self.rect[2] - self.rect[0]
        }

        pub fn height(&self) -> i32 {
            self.rect[3] - self.rect[1]
        }
    }

    pub fn displays() -> Vec<Display> {
        Vec::new()
    }

    pub fn forget() {}

    pub fn changes() -> u64 {
        0
    }

    pub fn set_test(_displays: Option<Vec<Display>>) {}

    pub fn testing() -> bool {
        false
    }
}

#[path = "shell_macos/desk.rs"]
pub mod desk;
#[path = "shell_macos/flyout.rs"]
pub mod flyout;
#[path = "shell_macos/panel.rs"]
mod panel;

/// What the handlers of the system's events act on; none before the main
/// window is there.
static HOST: OnceLock<Host> = OnceLock::new();

pub(crate) fn attach(host: &Host) {
    let _ = HOST.set(host.clone());
}

fn host() -> Option<&'static Host> {
    HOST.get()
}

/// How many pixels, as the functions here take and give places, a logical
/// pixel of `window` is: AppKit places windows in logical pixels.
pub(crate) fn window_scale(_window: &gpui_kit::gpui::Window) -> f32 {
    1.
}

// ---- Foreground and visibility -------------------------------------------

/// Has the system open an address, a folder or a program, as the `open`
/// command does, without waiting for it. A thread does: an ended process
/// stays in the list, as a zombie of Argus, until it is asked how it went.
pub(crate) fn open<S: AsRef<std::ffi::OsStr>>(arguments: &[S]) -> std::io::Result<()> {
    let mut opening = std::process::Command::new("/usr/bin/open")
        .args(arguments)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()?;
    std::thread::spawn(move || opening.wait());
    Ok(())
}

pub fn open_url(url: &str) -> Result<(), String> {
    open(&["--", url]).map_err(|e| e.to_string())
}

pub fn show_main(app: &Host) {
    // The interface restores the window: only it can order the GPUI window
    // front on the main thread.
    app.emit(HostEvent::ShowMain);
}

pub fn hide_main(window: &crate::native_runtime::NativeWindow) {
    hotkey::resume_if_suspended(window.app_handle());
    macos_native::hide_main_window();
    leave_dock(window.app_handle());
    Away::begin(&mut away(), Instant::now(), false);
}

/// Takes the Dock icon away while the window is in the menu bar, when the
/// settings ask for it (`Settings::hides_dock_icon`); showing the window
/// brings it back.
pub(crate) fn leave_dock(app: &Host) {
    if app.settings().get().hides_dock_icon() {
        macos_native::leave_dock();
    }
}

/// Told once when the main window, about to be shown, was in the menu bar
/// until then (`Desktop::returns`).
pub(crate) fn returned() -> Option<RestoredInfo> {
    Away::end(&mut away(), Instant::now())
}

/// The hotkey, or a click on the menu bar item: hides the window when it is
/// in use in front, leaving the program used before it active, and brings it
/// forward otherwise.
pub fn toggle_main(app: &Host) {
    let (visible, minimized) = macos_native::main_window_state();
    if visible && !minimized && macos_native::app_active() {
        if let Some(window) = app.get_window("main") {
            hide_main(&window);
            macos_native::yield_active();
        }
    } else {
        show_main(app);
    }
}

pub fn window_state(_hwnd: HWND) -> WindowState {
    let (visible, minimized) = macos_native::main_window_state();
    if minimized {
        WindowState::Minimized
    } else if visible {
        WindowState::Shown
    } else {
        WindowState::Hidden
    }
}

pub fn started_hidden(_shown_when_ready: bool) {
    Away::begin(&mut away(), Instant::now(), true);
}

pub fn resync_visibility(_hwnd: HWND) {}

pub fn follow_visibility(_window: &crate::native_runtime::NativeWindow) {}

pub fn dismiss_on_foreground(_watch: Option<(HWND, HWND)>) {}

pub(crate) fn ignores_pointer(_message: u32) -> bool {
    false
}

// ---- Queries the interface makes -----------------------------------------

pub fn test_tray_delay() -> Option<Duration> {
    None
}

pub(crate) fn taskbar_light() -> bool {
    false
}

pub fn app_title() -> String {
    argus_app::config::app_title()
}

pub fn animations_enabled() -> bool {
    MOTION.load(Ordering::Acquire)
}

pub(crate) fn set_system_motion(enabled: bool) {
    MOTION.store(enabled, Ordering::Release);
}

pub fn supports_mica() -> bool {
    false
}

/// Records whether the system is in its dark appearance, as the main window
/// reports it through AppKit's effective appearance.
pub(crate) fn note_system_dark(dark: bool) {
    SYSTEM_DARK.store(dark, Ordering::Release);
}

pub fn dark(theme: Theme) -> bool {
    match theme {
        Theme::Light => false,
        Theme::Dark => true,
        // Light until a window reports the system's appearance.
        Theme::System => SYSTEM_DARK.load(Ordering::Acquire),
    }
}

pub fn apply_theme(app: &Host, theme: Theme) {
    let is_dark = dark(theme);
    APPLIED_DARK.store(if is_dark { 2 } else { 1 }, Ordering::Relaxed);
    if TRAY_HOST.get().is_some() {
        refresh_tray_text();
    }
    // The interface rebuilds its palette from the event, as on Windows.
    app.emit(HostEvent::ThemeChanged { dark: is_dark });
}

/// Re-applies the system theme after AppKit reported a new appearance,
/// skipping the wakeup when the interface already draws it.
pub(crate) fn sync_system_theme(app: &Host) {
    if app.settings().get().theme != Theme::System {
        // The status item follows the menu bar even with a fixed app theme.
        refresh_tray_text();
        return;
    }
    let is_dark = dark(Theme::System);
    let code = if is_dark { 2 } else { 1 };
    if APPLIED_DARK.load(Ordering::Relaxed) == code {
        return;
    }
    apply_theme(app, Theme::System);
}

pub fn apply_language(app: &Host) {
    // The menu bar item's reading and tooltip, and the app menu built by the
    // platform.
    refresh_tray_text();
    app.emit(HostEvent::LanguageChanged);
}

#[derive(Clone)]
struct TraySample {
    // Repainting the same sample must not advance the threshold hold.
    at: Instant,
    cpu: Option<u8>,
    memory: Option<u8>,
    gpu: Option<u8>,
    disk: Option<u8>,
    npu: Option<u8>,
    /// Host download and upload bytes a second.
    network: Option<[f64; 2]>,
    /// Kept so threshold-level readings can be recomputed when the runner's
    /// colour choice or thresholds change between samples.
    snapshot: Arc<argus_core::Snapshot>,
}

impl TraySample {
    fn from_snapshot(snapshot: Arc<argus_core::Snapshot>) -> Self {
        use argus_view_logic::monitor_projection::{busiest_npu, main_gpu};
        let system = &snapshot.system;
        let hw = &snapshot.hardware;
        let percent = |value: f64| {
            value
                .is_finite()
                .then(|| value.round().clamp(0., 100.) as u8)
        };
        Self {
            at: Instant::now(),
            cpu: percent(f64::from(system.cpu)),
            memory: percent(system.mem_used as f64 / system.mem_total as f64 * 100.),
            gpu: main_gpu(hw).and_then(|gpu| percent(f64::from(gpu.util))),
            disk: hw
                .disks
                .iter()
                .filter_map(|disk| disk.active)
                .filter_map(|v| percent(f64::from(v)))
                .max(),
            npu: busiest_npu(hw)
                .and_then(|npu| npu.util)
                .and_then(|v| percent(f64::from(v))),
            network: hw.network_rates(),
            snapshot,
        }
    }

    fn reading(&self, metric: TrayMetric) -> Option<u8> {
        match metric {
            TrayMetric::Cpu => self.cpu,
            TrayMetric::Memory => self.memory,
            TrayMetric::Gpu => self.gpu,
            TrayMetric::Npu => self.npu,
            TrayMetric::DiskActive => self.disk,
            TrayMetric::GpuMemory => None,
            TrayMetric::Network => None,
        }
    }
}

/// A rate as the monitors write it, or the missing marker.
fn tray_rate(bytes: Option<f64>, missing: &str, units: ByteUnit, bits: bool) -> String {
    let Some(bytes) = bytes.filter(|bytes| bytes.is_finite() && *bytes >= 0.) else {
        return missing.to_owned();
    };
    // Select precision in the displayed unit. Bit rates always use SI;
    // the shared formatter converts the original byte rate exactly once.
    let base = if bits { 1000. } else { units.multiple(KILO) };
    let mut amount = if bits { bytes * 8. } else { bytes / base };
    for _ in (if bits { 0 } else { KILO })..TERA {
        if amount < base {
            break;
        }
        amount /= base;
    }
    let format = ValueFormat {
        decimals: if amount < 100. {
            Decimals::One
        } else {
            Decimals::None
        },
        ..ValueFormat::default()
    };
    value_format::write(
        Figure {
            unit: Unit::Rate { bits },
            value: bytes,
        },
        &format,
        units,
    )
}

/// Network rates as the menu bar shows them: download above upload when both
/// directions are shown, or one line for a single direction.
fn network_title(
    direction: TrayNetworkDirection,
    rates: Option<[f64; 2]>,
    missing: &str,
    units: ByteUnit,
    bits: bool,
) -> String {
    let line = |arrow: char, at: usize| {
        format!(
            "{arrow} {}",
            tray_rate(rates.map(|rates| rates[at]), missing, units, bits)
        )
    };
    match direction {
        TrayNetworkDirection::Both => format!("{}\n{}", line('↓', 0), line('↑', 1)),
        TrayNetworkDirection::Download => line('↓', 0),
        TrayNetworkDirection::Upload => line('↑', 1),
    }
}

impl TrayState {
    fn runner_level(&mut self) -> (u8, Option<(String, String)>) {
        let RunnerColor::Metric(metric) = self.color else {
            return (0, None);
        };
        let sample = self.sample.as_ref();
        let readings = [Reading::from(metric)];
        let mut gauges = argus_view_logic::monitor_projection::gauges(
            sample.map(|sample| &*sample.snapshot),
            &readings,
            self.bits,
            &self.thresholds,
        );
        let Some(gauge) = gauges.first_mut() else {
            return (0, None);
        };
        let at = sample.map_or_else(Instant::now, |s| s.at);
        argus_view_logic::monitor_projection::settle(
            &mut self.heat,
            std::slice::from_mut(gauge),
            at,
        );
        let level = match gauge.level {
            Level::Normal => 0,
            Level::High => 1,
            Level::Critical => 2,
        };
        let key = argus_view_logic::monitor_projection::metric_key(metric);
        let name = argus_core::i18n::text(&format!("components.metric.{key}.name"));
        let value = gauge
            .parts
            .iter()
            .map(|part| {
                if part.mark.is_empty() {
                    part.text.clone()
                } else {
                    format!("{} {}", part.mark, part.text)
                }
            })
            .collect::<Vec<_>>()
            .join("  ");
        (level, Some((name, value)))
    }
}

fn tray_tooltip(sample: Option<&TraySample>) -> String {
    if let Some(TraySample {
        cpu: Some(cpu),
        memory: Some(memory),
        ..
    }) = sample
    {
        format!(
            "{}\n{}",
            app_title(),
            argus_core::tr!("tray.tooltip", cpu = cpu, memory = memory)
        )
    } else {
        app_title()
    }
}

fn append_tray_update(tooltip: &mut String) {
    if let Some(version) = TRAY_UPDATE.lock().unwrap().clone() {
        tooltip.push('\n');
        tooltip.push_str(&argus_core::tr!("tray.update", version = version));
    }
}

/// The menu bar item's text, running cat or both follow the setting. The
/// tooltip keeps the CPU and memory readings accessible alongside it, and
/// spells out network rates and the runner's colour basis.
fn refresh_tray_text() {
    if TRAY_HOST.get().is_none() {
        return;
    }
    let mut state = TRAY.lock().unwrap();
    let text_mode = state.style != MenuBarStyle::Runner;
    let runner_mode = state.style != MenuBarStyle::Text;
    let (level, info) = if runner_mode {
        state.runner_level()
    } else {
        (0, None)
    };
    let sample = state.sample.as_ref();
    let mut tooltip = tray_tooltip(sample);
    if runner_mode {
        let cpu = sample.and_then(|sample| sample.cpu).map_or_else(
            || argus_core::i18n::text("format.missing"),
            |cpu| format!("{cpu}%"),
        );
        tooltip.push('\n');
        match state.color {
            RunnerColor::Monochrome => {
                tooltip.push_str(&argus_core::tr!("tray.runnerMono", cpu = cpu));
            }
            RunnerColor::Metric(_) => {
                let (metric, value) = info.unwrap_or_else(|| {
                    (
                        argus_core::i18n::text("format.missing"),
                        argus_core::i18n::text("format.missing"),
                    )
                });
                tooltip.push_str(&argus_core::tr!(
                    "tray.runnerTooltip",
                    cpu = cpu,
                    metric = metric,
                    value = value
                ));
            }
        }
    }
    let title = text_mode.then(|| tray_title(state.metric, state.direction, sample, state.bits));
    let rate = state.metric == TrayMetric::Network;
    if text_mode && rate {
        let missing = argus_core::i18n::text("format.missing");
        let units = ByteUnit::current();
        let rates = sample.and_then(|sample| sample.network);
        tooltip.push('\n');
        tooltip.push_str(&argus_core::tr!(
            "tray.networkTooltip",
            download = tray_rate(rates.map(|rates| rates[0]), &missing, units, state.bits),
            upload = tray_rate(rates.map(|rates| rates[1]), &missing, units, state.bits)
        ));
    }
    let interval = state.interval();
    drop(state);
    append_tray_update(&mut tooltip);
    if runner_mode {
        let interval = interval.filter(|_| !macos_native::reduce_motion());
        macos_native::update_status_runner(title.as_deref(), &tooltip, rate, level, interval);
    } else {
        macos_native::update_status_item(title.as_deref().unwrap_or_default(), &tooltip, rate);
    }
}

/// The reading, as wide with one digit as with two.
fn tray_title(
    metric: TrayMetric,
    direction: TrayNetworkDirection,
    sample: Option<&TraySample>,
    bits: bool,
) -> String {
    if metric == TrayMetric::Network {
        return network_title(
            direction,
            sample.and_then(|sample| sample.network),
            &argus_core::i18n::text("format.missing"),
            ByteUnit::current(),
            bits,
        );
    }
    let reading = sample.and_then(|sample| sample.reading(metric));
    if let (TrayMetric::Cpu, Some(cpu)) = (metric, reading) {
        return argus_core::tr!("tray.title", cpu = format!("{cpu:\u{2007}>2}"));
    }
    let key = argus_view_logic::monitor_projection::metric_key(metric.metric());
    let name = argus_core::i18n::text(&format!("components.metric.{key}.short"));
    let value = reading.map_or_else(
        || argus_core::i18n::text("format.missing"),
        |value| format!("{value:\u{2007}>2}%"),
    );
    format!("{name} {value}")
}

/// An explicit pause and the temporary keyboard hold both stop animation.
pub(crate) fn note_paused(paused: bool, held: bool) {
    PAUSED.store(paused, Ordering::Release);
    TRAY.lock().unwrap().set_paused(paused || held);
    refresh_tray_text();
}

/// The preference is loaded before the status item exists. A later change
/// also reformats held readings, without waiting for another sample.
pub(crate) fn apply_tray_units(bits: bool) {
    TRAY.lock().unwrap().bits = bits;
    refresh_tray_text();
}

pub(crate) fn pause_label() -> String {
    if PAUSED.load(Ordering::Acquire) {
        argus_core::tr!("shell.resume")
    } else {
        argus_core::tr!("shell.pause")
    }
}

/// What a secondary click on the menu bar item offers: what there is to do
/// while the window is hidden.
fn tray_menu() -> Vec<macos_native::StatusMenuItem> {
    fn with(act: impl FnOnce(&Host)) {
        if let Some(app) = TRAY_HOST.get() {
            act(app);
        }
    }
    let (visible, minimized) = macos_native::main_window_state();
    let window = if visible && !minimized {
        argus_core::tr!("menu.hide", app = app_title())
    } else {
        argus_core::tr!("tray.show")
    };
    vec![
        Some((window, || {
            with(|app| {
                let (visible, minimized) = macos_native::main_window_state();
                match app.get_window("main") {
                    Some(window) if visible && !minimized => hide_main(&window),
                    _ => show_main(app),
                }
            });
        })),
        Some((pause_label(), || {
            with(|app| app.emit(HostEvent::TogglePause))
        })),
        Some((argus_core::tr!("menu.runTask"), || {
            with(|app| app.emit(HostEvent::RunTask));
        })),
        None,
        Some((argus_core::tr!("menu.settings"), || {
            with(|app| app.emit(HostEvent::ShowPage(argus_view_logic::page::Page::Settings)));
        })),
        None,
        Some((argus_core::tr!("menu.quit", app = app_title()), || {
            with(|app| app.exit(0));
        })),
    ]
}

pub fn build_tray(app: &Host) -> anyhow::Result<()> {
    if app.exit_code().is_some() {
        return Ok(());
    }
    let _ = TRAY_HOST.set(app.clone());
    let clicked = {
        let app = app.clone();
        Box::new(move || toggle_main(&app))
    };
    let settings = app.settings().get();
    {
        let mut state = TRAY.lock().unwrap();
        state.apply(&settings);
        state.apply_limits(&settings.thresholds);
    }
    macos_native::install_status_item(clicked, Box::new(tray_menu))?;
    refresh_tray_text();
    Ok(())
}

pub fn shutdown(_app: &Host) {
    macos_native::remove_status_item();
}

pub fn apply_taskbar_monitor(_app: &Host, _monitor: &TaskbarMonitor) {}

pub fn apply_tray(settings: &Settings) {
    TRAY.lock().unwrap().apply(settings);
    if let Some(app) = TRAY_HOST.get() {
        let _ = app.run_on_main_thread(refresh_tray_text);
    }
}

pub fn apply_thresholds(thresholds: &Thresholds) {
    TRAY.lock().unwrap().apply_limits(thresholds);
    if let Some(app) = TRAY_HOST.get() {
        let _ = app.run_on_main_thread(refresh_tray_text);
    }
}

pub fn set_tray_reading(snapshot: &Arc<argus_core::Snapshot>) {
    {
        let mut state = TRAY.lock().unwrap();
        if state.paused {
            return;
        }
        state.sample = Some(TraySample::from_snapshot(Arc::clone(snapshot)));
    }
    // The sample runs on the sampling thread; AppKit is touched only on the
    // main thread.
    if let Some(app) = TRAY_HOST.get() {
        let _ = app.run_on_main_thread(refresh_tray_text);
    }
}

pub fn set_tray_tooltip(_app: &Host, _text: &str) {}

pub fn set_tray_update(app: &Host, version: Option<&str>) {
    *TRAY_UPDATE.lock().unwrap() = version.map(str::to_owned);
    let _ = app.run_on_main_thread(refresh_tray_text);
}

pub fn notify_update(_title: &str, _text: &str) {}

pub fn set_flyout_open(open: bool) {
    FLYOUT_OPEN.store(open, Ordering::Release);
}

pub(crate) fn flyout_open() -> bool {
    FLYOUT_OPEN.load(Ordering::Acquire)
}

pub(crate) fn set_card_open(_open: bool) {}

pub(crate) fn mark_right_press() {}

pub(crate) fn right_press() -> Option<std::time::Instant> {
    None
}

pub(crate) fn tray_hover(_app: &Host, _resting: bool) {}

pub(crate) fn sample_anchor() -> Option<Anchor> {
    None
}

pub fn set_desktop_monitor_shown(shown: bool) {
    let before = DESK_SHOWN.swap(shown, Ordering::AcqRel);
    // Shown while the window is away: a fresh sample at the faster pace.
    if shown
        && !before
        && let Some(app) = host()
    {
        app.app().sampler.send(crate::sampler::Control::Refresh);
    }
}

/// The window's state as the sampler paces itself by it.
pub fn sampling_state(hwnd: HWND) -> WindowState {
    if FLYOUT_OPEN.load(Ordering::Acquire) || DESK_SHOWN.load(Ordering::Acquire) {
        WindowState::Shown
    } else {
        window_state(hwnd)
    }
}

/// Where the pointer is on screen.
pub fn cursor() -> [i32; 2] {
    panel::pointer()
}

/// The window's title, by which tests tell windows apart.
pub(crate) fn window_title(window: &gpui_kit::gpui::Window) -> String {
    window.window_title()
}

// ---- Taskbar monitor, which macOS does not have --------------------------

/// What the interface asks of the taskbar monitor being moved by hand.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TaskbarAdjust {
    Start,
    To(u16),
    By(i32),
    TestDrag(i32),
    End { keep: bool },
}

/// Where the taskbar monitor lies, as the settings page offers its offset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TaskbarReach {
    pub side: crate::settings::TaskbarPlace,
    pub vertical: bool,
    pub offset: u16,
    pub whole: Option<u16>,
    pub most: u16,
}

/// The taskbar monitor being moved, as last laid out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TaskbarAdjusted {
    pub reach: TaskbarReach,
    pub cut: usize,
    pub moved: bool,
    pub held: bool,
    pub taskbar: isize,
}

pub fn taskbar_reach() -> Option<TaskbarReach> {
    None
}

pub(crate) fn taskbar_adjust(_ask: TaskbarAdjust) {}

pub(crate) fn taskbar_adjusted() -> Option<TaskbarAdjusted> {
    None
}

pub fn test_taskbar_panel_anchor() -> Option<Anchor> {
    None
}

pub fn taskbar_cut() -> Vec<String> {
    Vec::new()
}

pub fn set_taskbar_readings(_groups: Vec<TaskbarGroup>, _format: ValueFormat) {}

pub fn taskbar_monitor_anchor() -> Option<Anchor> {
    None
}

pub fn taskbar_monitor_rect() -> Option<[i32; 4]> {
    None
}

pub fn taskbar_hovered() -> Option<(TaskbarTarget, Anchor)> {
    None
}

pub fn taskbar_lit() -> Option<(TaskbarTarget, [i32; 4], Vec<[i32; 4]>)> {
    None
}

pub fn taskbar_monitor_on() -> Option<(String, bool)> {
    None
}

pub fn rest_on_test_taskbar(_target: TaskbarTarget) -> Option<(TaskbarTarget, Anchor)> {
    None
}

pub fn set_test_taskbar_edge(_edge: &str) -> bool {
    false
}

pub fn set_test_taskbar_length(_length: Option<i32>) {}

pub fn set_test_taskbar_work(_height: Option<i32>) {}

pub fn set_test_taskbar_hover(_target: Option<TaskbarTarget>) {}

pub fn taskbar_color(light: bool) -> u32 {
    if light { 0x00f3_f3f3 } else { 0x0020_2020 }
}

pub fn taskbar_preview(
    _groups: &[TaskbarGroup],
    _look: TaskbarLook,
    _family: &str,
    _light: bool,
    _scale: f32,
) -> Option<(u32, u32, Vec<u8>)> {
    None
}

pub(crate) fn clear_preview_painter() {}

pub(crate) fn taskbar_default_family() -> &'static str {
    ".AppleSystemUIFont"
}

/// What the pointer rests on in the desktop monitor, and where the card for
/// it opens.
pub fn desk_hovered() -> Option<(String, Anchor)> {
    let hovered = desk::hovered()?;
    Some((hovered.reading.clone(), anchor_beside_desk(&hovered)?))
}

/// Where the card of the desktop monitor's group whose first reading is
/// `reading` opens while the monitor shows it: for tests.
pub fn desk_spot(reading: &str) -> Option<Anchor> {
    anchor_beside_desk(&desk::spot(reading)?)
}

/// The desktop monitor's window on screen, while it shows.
pub fn desk_monitor_rect() -> Option<[i32; 4]> {
    desk::shown_rect()
}

fn anchor_beside_desk(placed: &desk::Placed) -> Option<Anchor> {
    let [left, top, right, bottom] = placed.part;
    let screen = panel::nearest(&panel::screens(), (left + right) / 2, (top + bottom) / 2)?;
    Some(Anchor {
        icon: placed.part,
        work: screen.work,
        monitor: screen.frame,
        scale: screen.scale,
        overflow: None,
        aside: Some(placed.window),
    })
}

#[path = "shell/hotkey.rs"]
pub(crate) mod hotkey;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::{Limit, Metric};

    #[test]
    fn the_menu_bar_uses_the_latest_selected_reading_and_preserves_gaps() {
        use argus_core::hardware::{DiskStats, GpuStats, NpuStats};
        let initial = TraySample::from_snapshot(Arc::new(argus_core::Snapshot::default()));
        let mut sample = argus_core::Snapshot::default();
        for metric in [
            TrayMetric::Memory,
            TrayMetric::Gpu,
            TrayMetric::Npu,
            TrayMetric::DiskActive,
            TrayMetric::Network,
        ] {
            assert_eq!(initial.reading(metric), None);
        }
        sample.system.cpu = 42.5;
        sample.system.mem_used = 7;
        sample.system.mem_total = 8;
        sample.hardware.gpus.push(GpuStats {
            util: 16.,
            ..Default::default()
        });
        sample.hardware.npus.push(NpuStats {
            id: "neural-engine".into(),
            name: "Neural".into(),
            util: Some(0.),
        });
        sample.hardware.disks = [Some(61.), None, Some(f32::NAN), Some(8.)]
            .map(|active| DiskStats {
                active,
                ..Default::default()
            })
            .into();
        sample.hardware.nics = serde_json::from_value(serde_json::json!([
            {"info":{"id":"en0","kind":"wifi"}, "rx":100, "tx":20},
            {"info":{"id":"utun4","kind":"virtual"}, "rx":50, "tx":5},
            {"info":{"id":"vmenet0","kind":"virtual"}, "rx":20, "tx":100}
        ]))
        .unwrap();
        let readings = TraySample::from_snapshot(Arc::new(sample));
        assert_eq!(readings.reading(TrayMetric::Cpu), Some(43));
        assert_eq!(readings.reading(TrayMetric::Memory), Some(88));
        assert_eq!(readings.reading(TrayMetric::Npu), Some(0));
        assert_eq!(readings.reading(TrayMetric::DiskActive), Some(61));
        assert_eq!(readings.reading(TrayMetric::Gpu), Some(16));
        assert_eq!(readings.network, Some([150., 25.]));
        assert_eq!(readings.reading(TrayMetric::Network), None);
    }

    #[test]
    fn network_menu_bar_title_shows_the_selected_directions() {
        let rates = Some([1_048_576., 2048.]);
        let both = network_title(
            TrayNetworkDirection::Both,
            rates,
            "missing",
            ByteUnit::Traditional,
            false,
        );
        let lines: Vec<_> = both.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].starts_with("↓ "));
        assert!(lines[1].starts_with("↑ "));
        assert_ne!(lines[0], lines[1]);
        assert!(lines[0].ends_with("/s"));
        assert!(lines[1].ends_with("/s"));

        let download = network_title(
            TrayNetworkDirection::Download,
            rates,
            "missing",
            ByteUnit::Traditional,
            false,
        );
        let upload = network_title(
            TrayNetworkDirection::Upload,
            rates,
            "missing",
            ByteUnit::Traditional,
            false,
        );
        assert_eq!(download, lines[0]);
        assert_eq!(upload, lines[1]);
        assert!(!download.contains('\n'));
        assert!(!upload.contains('\n'));
    }

    #[test]
    fn network_menu_bar_title_marks_missing_rates_and_writes_zero() {
        let both = network_title(
            TrayNetworkDirection::Both,
            None,
            "missing",
            ByteUnit::Traditional,
            false,
        );
        assert_eq!(both, "↓ missing\n↑ missing");
        let rate = |bytes| tray_rate(Some(bytes), "missing", ByteUnit::Traditional, false);
        assert_eq!(rate(0.), "0.0 KB/s");
        assert_eq!(rate(2048.), "2.0 KB/s");
        assert_eq!(rate(29.7 * 1024.), "29.7 KB/s");
        assert_eq!(rate(300. * 1024.), "300 KB/s");
        assert_eq!(rate(1.5 * 1024. * 1024.), "1.5 MB/s");
        assert_eq!(rate(150. * 1024. * 1024.), "150 MB/s");
        assert_eq!(rate(f64::NAN), "missing");
    }

    #[test]
    fn bit_rates_use_decimal_units_in_both_directions_and_the_runner_tooltip() {
        let rates = Some([12_500_000., 125_000.]);
        for unit in ByteUnit::ALL {
            let both = network_title(TrayNetworkDirection::Both, rates, "missing", unit, true);
            assert_eq!(both, "↓ 100 Mbps\n↑ 1.0 Mbps");
            assert_eq!(tray_rate(None, "missing", unit, true), "missing");
        }
        let mut snapshot = argus_core::Snapshot::default();
        snapshot.hardware.nics.push(argus_core::hardware::NicStats {
            rx: 12_500_000,
            tx: 125_000,
            ..Default::default()
        });
        let mut state = TrayState {
            sample: Some(TraySample::from_snapshot(Arc::new(snapshot))),
            color: RunnerColor::Metric(Metric::Network),
            bits: true,
            ..Default::default()
        };
        let (_, value) = state.runner_level().1.unwrap();
        assert_eq!(value.matches("Mbps").count(), 2);
        state.bits = false;
        assert!(!state.runner_level().1.unwrap().1.contains("Mbps"));
    }

    #[test]
    fn the_window_returns_from_the_menu_bar_once() {
        let start = Instant::now();
        let later = |seconds| start + Duration::from_secs(seconds);
        let told = |restored: Option<RestoredInfo>| {
            restored.map(|info| (info.from, info.away_ms, info.first_show))
        };
        let mut away = None;
        // Shown from the start, and only brought forward.
        assert_eq!(told(Away::end(&mut away, later(1))), None);
        // Closed to the menu bar, and opened from there.
        Away::begin(&mut away, later(2), false);
        assert_eq!(
            told(Away::end(&mut away, later(9))),
            Some(("tray".into(), 7_000, Some(false)))
        );
        assert_eq!(told(Away::end(&mut away, later(9))), None);
        // Started there: the first show is told from the later ones, even if
        // the window is put away again before.
        Away::begin(&mut away, later(10), true);
        Away::begin(&mut away, later(11), false);
        assert_eq!(
            told(Away::end(&mut away, later(12))),
            Some(("tray".into(), 2_000, Some(true)))
        );
        Away::begin(&mut away, later(13), false);
        assert_eq!(
            told(Away::end(&mut away, later(14))),
            Some(("tray".into(), 1_000, Some(false)))
        );
    }

    #[test]
    fn no_taskbar_monitor_is_reported() {
        assert_eq!(taskbar_monitor_rect(), None);
        assert_eq!(taskbar_cut(), Vec::<String>::new());
    }

    /// This program's children that have ended and nobody has asked about.
    fn zombies() -> usize {
        let listed = std::process::Command::new("/bin/ps")
            .args(["-axo", "ppid=,stat="])
            .output()
            .unwrap();
        let own = std::process::id().to_string();
        String::from_utf8_lossy(&listed.stdout)
            .lines()
            .filter(|line| {
                let mut fields = line.split_whitespace();
                fields.next() == Some(&own)
                    && fields.next().is_some_and(|state| state.starts_with('Z'))
            })
            .count()
    }

    #[test]
    fn what_opens_something_leaves_no_zombie() {
        // Nothing there: `open` says so and ends, and nothing comes up.
        open(&["/nowhere/argus"]).unwrap();
        let begun = std::time::Instant::now();
        std::thread::sleep(Duration::from_millis(500));
        while zombies() > 0 {
            assert!(begun.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn cpu_sample(cpu: f32, at: Instant) -> TraySample {
        let mut snapshot = argus_core::Snapshot::default();
        snapshot.system.cpu = cpu;
        snapshot.system.mem_total = 100;
        snapshot.system.mem_used = 85;
        let mut sample = TraySample::from_snapshot(Arc::new(snapshot));
        sample.at = at;
        sample
    }

    #[test]
    fn runner_colour_follows_the_selected_readings_thresholds() {
        let mut state = TrayState {
            sample: Some(cpu_sample(12., Instant::now())),
            style: MenuBarStyle::Runner,
            ..Default::default()
        };
        let (level, info) = state.runner_level();
        assert_eq!(level, 1);
        assert!(info.is_some());
        state.color = RunnerColor::Monochrome;
        assert_eq!(state.runner_level(), (0, None));
        state.color = RunnerColor::Metric(Metric::Memory);
        state.apply_limits(&Thresholds(
            [(
                "memory".into(),
                Limit {
                    high: Some(90.),
                    critical: Some(95.),
                    ..Default::default()
                },
            )]
            .into(),
        ));
        assert_eq!(state.runner_level().0, 0);
        let sample = state.sample.as_mut().unwrap();
        Arc::make_mut(&mut sample.snapshot).system.mem_used = 96;
        assert_eq!(state.runner_level().0, 2);
    }

    #[test]
    fn an_interrupted_reading_cannot_satisfy_a_hold() {
        let now = Instant::now();
        let mut settings = Settings {
            menu_bar_style: MenuBarStyle::Runner,
            runner_color: RunnerColor::Metric(Metric::Cpu),
            ..Default::default()
        };
        let mut state = TrayState::default();
        state.apply(&settings);
        state.apply_limits(&Thresholds(
            [(
                "cpu".into(),
                Limit {
                    high: Some(80.),
                    hold: 5,
                    ..Default::default()
                },
            )]
            .into(),
        ));
        state.sample = Some(cpu_sample(90., now));
        assert_eq!(state.runner_level().0, 0);
        settings.runner_color = RunnerColor::Metric(Metric::Memory);
        state.apply(&settings);
        state.sample = Some(cpu_sample(10., now + Duration::from_secs(1)));
        assert_eq!(state.runner_level().0, 1);
        settings.runner_color = RunnerColor::Metric(Metric::Cpu);
        state.apply(&settings);
        for (sec, expected) in [(6, 0), (10, 0), (11, 1)] {
            state.sample = Some(cpu_sample(92., now + Duration::from_secs(sec)));
            assert_eq!(state.runner_level().0, expected);
        }
        settings.menu_bar_style = MenuBarStyle::Text;
        state.apply(&settings);
        settings.menu_bar_style = MenuBarStyle::Mixed;
        state.apply(&settings);
        assert_eq!(state.runner_level().0, 0);
    }

    #[test]
    fn pausing_stops_the_runner_and_resuming_uses_the_held_pace() {
        let mut state = TrayState {
            sample: Some(cpu_sample(50., Instant::now())),
            ..Default::default()
        };
        assert_eq!(state.interval(), None);
        for style in [MenuBarStyle::Runner, MenuBarStyle::Mixed] {
            state.style = style;
            let pace = Some(Duration::from_millis(50));
            assert_eq!(state.interval(), pace);
            state.set_paused(true);
            assert_eq!(state.interval(), None);
            state.set_paused(false);
            assert_eq!(state.interval(), pace);
        }
    }
}
