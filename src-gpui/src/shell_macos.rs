//! The shell surface the interface uses on macOS.
//!
//! The menu bar item stands in for the Windows tray: it shows the processor
//! load, brings the main window forward and hides it again, as the hotkey
//! does (`hotkey`). The desktop monitor (`desk`) and the cards beside it
//! (`flyout`) are windows of their own (`panel`). There is no taskbar to show
//! readings on, and the menu bar item has no flyouts: the functions the
//! interface shares with the Windows host exist so the interface compiles and
//! runs, and those that would change something outside the main window do
//! nothing rather than pretending to have worked.
use std::sync::{
    Mutex, OnceLock,
    atomic::{AtomicBool, AtomicU8, Ordering},
};
use std::time::{Duration, Instant};

use crate::macos_native;
use crate::native_runtime::{HWND, Host, HostEvent, RestoredInfo};
use crate::sampler::WindowState;
use crate::settings::{Settings, TaskbarMonitor, Theme, Thresholds, ValueFormat};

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
/// The last reading, kept so the menu bar item can be rewritten when the
/// language or the update notice changes without waiting for a sample.
static TRAY_CPU: AtomicU8 = AtomicU8::new(0);
static TRAY_MEMORY: AtomicU8 = AtomicU8::new(0);
static TRAY_READY: AtomicBool = AtomicBool::new(false);
/// Whether the interface holds its readings.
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
        away.get_or_insert(Self {
            since: now,
            first_show,
        });
    }

    fn end(away: &mut Option<Self>, now: Instant) -> Option<RestoredInfo> {
        let stay = away.take()?;
        Some(RestoredInfo {
            from: "tray".into(),
            away_ms: now.saturating_duration_since(stay.since).as_millis() as u64,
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
    Away::begin(&mut away(), Instant::now(), false);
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
    // The interface rebuilds its palette from the event, as on Windows.
    app.emit(HostEvent::ThemeChanged { dark: is_dark });
}

/// Re-applies the system theme after AppKit reported a new appearance,
/// skipping the wakeup when the interface already draws it.
pub(crate) fn sync_system_theme(app: &Host) {
    if app.settings().get().theme != Theme::System {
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

/// The menu bar item's text: the processor load, and a tooltip with the same
/// readings the Windows tray shows.
fn refresh_tray_text() {
    let cpu = TRAY_CPU.load(Ordering::Acquire);
    let memory = TRAY_MEMORY.load(Ordering::Acquire);
    let title = tray_title(cpu);
    let mut tooltip = if TRAY_READY.load(Ordering::Acquire) {
        format!(
            "{}\n{}",
            app_title(),
            argus_core::tr!("tray.tooltip", cpu = cpu, memory = memory)
        )
    } else {
        app_title()
    };
    if let Some(version) = TRAY_UPDATE.lock().unwrap().clone() {
        tooltip.push('\n');
        tooltip.push_str(&argus_core::tr!("tray.update", version = version));
    }
    macos_native::update_status_item(&title, &tooltip);
}

/// The reading, as wide with one digit as with two.
fn tray_title(cpu: u8) -> String {
    argus_core::tr!("tray.title", cpu = format!("{cpu:\u{2007}>2}"))
}

/// Notes whether the interface holds its readings, for the menu to offer the
/// other.
pub(crate) fn note_paused(paused: bool) {
    PAUSED.store(paused, Ordering::Release);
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
    let title = tray_title(TRAY_CPU.load(Ordering::Acquire));
    macos_native::install_status_item(clicked, Box::new(tray_menu), &title, &app_title())?;
    refresh_tray_text();
    Ok(())
}

pub fn shutdown(_app: &Host) {
    macos_native::remove_status_item();
}

pub fn apply_taskbar_monitor(_app: &Host, _monitor: &TaskbarMonitor) {}

pub fn apply_tray(_settings: &Settings) {}

pub fn apply_thresholds(_thresholds: &Thresholds) {}

pub fn set_tray_reading(cpu: f64, memory: f64) {
    let cpu = cpu.round().clamp(0., 100.) as u8;
    let memory = memory.round().clamp(0., 100.) as u8;
    TRAY_CPU.store(cpu, Ordering::Release);
    TRAY_MEMORY.store(memory, Ordering::Release);
    TRAY_READY.store(true, Ordering::Release);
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

pub mod hotkey {
    //! The show/hide hotkey, registered through Carbon (`crate::hotkey::mac`).
    //! Everything here runs on the main thread, which Carbon's events belong
    //! to; synchronous commands run there.

    use std::time::Duration;

    use crate::hotkey::{Accelerator, HotkeyError, RegisterError, Registrar, Staged, mac, parse};
    use crate::native_runtime::{Host, HostEvent};
    use crate::settings::Unsaved;

    const SUSPEND_LIMIT: Duration = Duration::from_secs(60);

    struct System;

    impl Registrar for System {
        fn register(&mut self, a: &Accelerator) -> Result<(), RegisterError> {
            mac::register(a)
        }

        fn unregister(&mut self, a: &Accelerator) {
            mac::unregister(a);
        }
    }

    /// A hotkey change checked and staged; completing it after the save is
    /// the caller's next step.
    pub struct HotkeyChange {
        pub unsaved: Unsaved,
        pub finish: HotkeyFinish,
    }

    pub struct HotkeyFinish {
        staged: Staged,
        before: (String, bool),
        after: (String, bool),
        what: &'static str,
    }

    impl HotkeyChange {
        fn new(app: &Host, staged: Staged, after: (String, bool), what: &'static str) -> Self {
            let store = app.settings();
            let settings = store.get();
            let before = (settings.hotkey, settings.hotkey_enabled);
            let value = after.clone();
            let unsaved = store.change(move |s| {
                s.hotkey.clone_from(&value.0);
                s.hotkey_enabled = value.1;
            });
            Self {
                unsaved,
                finish: HotkeyFinish {
                    staged,
                    before,
                    after,
                    what,
                },
            }
        }
    }

    impl HotkeyFinish {
        pub fn run(
            self,
            app: &Host,
            saved: std::io::Result<()>,
        ) -> (Result<(), HotkeyError>, Option<Unsaved>) {
            let result =
                app.hotkey()
                    .0
                    .lock()
                    .unwrap()
                    .finish(&mut System, self.staged, saved.is_ok());
            let Err(e) = &result else {
                return (result, None);
            };
            log::warn!("hotkey not {}: {}", self.what, e.summary());
            let (before, after) = (self.before, self.after);
            let undo = app.settings().change(move |s| {
                if s.hotkey == after.0 && s.hotkey_enabled == after.1 {
                    s.hotkey.clone_from(&before.0);
                    s.hotkey_enabled = before.1;
                }
            });
            (result, Some(undo))
        }
    }

    /// Registers the saved hotkey; called once, as the main window opens.
    pub(crate) fn init(app: &Host) {
        let host = app.clone();
        mac::on_press(move || super::toggle_main(&host));
        let store = app.settings();
        // A hand-written value reads the same from now on; it is written back
        // with the next change.
        if let Ok(a) = parse(&store.get().hotkey) {
            store.amend(move |settings| settings.hotkey = a.canonical());
        }
        let mut hotkey = app.hotkey().0.lock().unwrap();
        hotkey.restore(&mut System, saved_hotkey(app).as_deref());
        if let Some(e) = hotkey.error() {
            log::warn!("hotkey not registered: {}", e.summary());
        }
    }

    pub fn error(app: &Host) -> Option<HotkeyError> {
        app.hotkey().0.lock().unwrap().error().cloned()
    }

    fn refuse_unread(app: &Host, what: &str) -> Result<(), HotkeyError> {
        if app.settings().unread() {
            log::warn!("hotkey not {what}: the saved settings could not be read at start");
            return Err(HotkeyError::SaveFailed);
        }
        Ok(())
    }

    pub fn set(app: &Host, text: &str) -> Result<HotkeyChange, HotkeyError> {
        refuse_unread(app, "changed")?;
        let staged = app
            .hotkey()
            .0
            .lock()
            .unwrap()
            .stage_change(&mut System, text);
        let (staged, canonical) =
            staged.inspect_err(|e| log::warn!("hotkey not changed: {}", e.summary()))?;
        Ok(HotkeyChange::new(app, staged, (canonical, true), "changed"))
    }

    pub fn set_enabled(app: &Host, enabled: bool) -> Result<HotkeyChange, HotkeyError> {
        refuse_unread(app, "turned on or off")?;
        let saved = app.settings().get().hotkey;
        let staged = app
            .hotkey()
            .0
            .lock()
            .unwrap()
            .stage_enabled(&mut System, enabled, &saved);
        let staged =
            staged.inspect_err(|e| log::warn!("hotkey not turned on or off: {}", e.summary()))?;
        Ok(HotkeyChange::new(
            app,
            staged,
            (saved, enabled),
            "turned on or off",
        ))
    }

    pub fn suspend(app: &Host) {
        let generation = {
            let mut hotkey = app.hotkey().0.lock().unwrap();
            hotkey.suspend(&mut System);
            hotkey.generation()
        };
        let app = app.clone();
        std::thread::spawn(move || {
            std::thread::sleep(SUSPEND_LIMIT);
            let handle = app.clone();
            let _ = app.run_on_main_thread(move || {
                let stale = {
                    let hotkey = handle.hotkey().0.lock().unwrap();
                    !hotkey.suspended() || hotkey.generation() != generation
                };
                if !stale && resume(&handle) {
                    handle.emit(HostEvent::HotkeyChanged);
                }
            });
        });
    }

    fn saved_hotkey(app: &Host) -> Option<String> {
        let settings = app.settings().get();
        (settings.hotkey_enabled && !app.settings().unread()).then_some(settings.hotkey)
    }

    pub fn resume(app: &Host) -> bool {
        let saved = saved_hotkey(app);
        app.hotkey()
            .0
            .lock()
            .unwrap()
            .restore(&mut System, saved.as_deref())
    }

    pub fn resume_if_suspended(app: &Host) {
        let suspended = app.hotkey().0.lock().unwrap().suspended();
        if suspended && resume(app) {
            app.emit(HostEvent::HotkeyChanged);
        }
    }

    pub fn retry_failed(app: &Host) {
        let failed = {
            let hotkey = app.hotkey().0.lock().unwrap();
            !hotkey.suspended()
                && matches!(
                    hotkey.error(),
                    Some(HotkeyError::Taken { .. } | HotkeyError::Failed { .. })
                )
        };
        if failed && resume(app) {
            app.emit(HostEvent::HotkeyChanged);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
