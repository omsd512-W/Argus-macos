//! macOS integration stays outside the GPUI view model.
//!
//! The window itself is GPUI's; this module binds it to the host, installs
//! the application menu and applies the settings that need the platform.
//! The menu bar item, the hotkey and the desktop monitor live in `shell`;
//! there is no taskbar monitor on macOS.
use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::{
    Options,
    native_runtime::{HWND, Host, HostEvent},
    sampler::Control,
};
use argus_view_logic::page::Page;
use gpui_kit::base::input;
use gpui_kit::gpui::{App, KeyBinding, Menu, MenuItem, OsAction, Subscription, Window};

thread_local! {
    /// The main window's appearance observer. GPUI cancels an observer when
    /// its subscription drops, so the handle stays alive for the window.
    static APPEARANCE: RefCell<Option<Subscription>> = const { RefCell::new(None) };
}

mod menu {
    //! Menu commands: the interface answers them through the host queue.
    use gpui_kit::gpui::actions;

    actions!(
        argus,
        [
            ShowAbout,
            ShowSettings,
            HideApp,
            HideOthers,
            ShowAll,
            QuitApp,
            CloseWindow,
            MinimizeWindow,
            ZoomWindow,
            RunTask,
            TogglePause,
        ]
    );

    /// A page by its place in the navigation, which is its number key too.
    #[derive(Clone, PartialEq, gpui_kit::gpui::Action)]
    #[action(namespace = argus, no_json)]
    pub struct OpenPage(pub usize);
}

use menu::{
    CloseWindow, HideApp, HideOthers, MinimizeWindow, OpenPage, QuitApp, RunTask, ShowAbout,
    ShowAll, ShowSettings, TogglePause, ZoomWindow,
};

/// Whether an appearance AppKit reports is one of its dark ones.
fn follows_dark(appearance: gpui_kit::gpui::WindowAppearance) -> bool {
    matches!(
        appearance,
        gpui_kit::gpui::WindowAppearance::Dark | gpui_kit::gpui::WindowAppearance::VibrantDark
    )
}

pub(crate) fn attach_window(host: &Host, options: &Options, window: &mut Window, cx: &mut App) {
    // The host's `NativeWindow` only needs a non-zero identity to report that
    // the main window exists. Nothing on macOS drives it through a handle.
    host.bind_window(HWND(1));
    crate::shell::attach(host);
    crate::macos_native::remember_main_window(window);
    install_app_integration(host, cx);
    crate::shell::note_system_dark(follows_dark(cx.window_appearance()));
    crate::shell::apply_theme(host, host.settings().get().theme);
    // AppKit reports the new appearance after the system's light or dark
    // setting changes: follow it while the theme is `System`.
    let follower = host.clone();
    let subscription = window.observe_window_appearance(move |_window, cx| {
        crate::shell::note_system_dark(follows_dark(cx.window_appearance()));
        crate::shell::sync_system_theme(&follower);
    });
    APPEARANCE.with(|slot| *slot.borrow_mut() = Some(subscription));
    // The highlight colour changes without a new appearance.
    let colors = host.clone();
    crate::macos_native::on_system_colors(Box::new(move || {
        crate::shell::apply_theme(&colors, colors.settings().get().theme);
    }));
    // A close hides to the menu bar item or leaves Argus, never destroys the
    // window: the platform never closes it on its own.
    let closer = host.clone();
    window.on_window_should_close(cx, move |_window, _cx| {
        close_main(&closer);
        false
    });
    if !options.test
        && let Ok(dir) = host.path().app_config_dir()
    {
        crate::window_state::install(window, cx, dir.join("preferences.json"));
    }
    host.app()
        .sampler
        .send(Control::SetWindowProbe(Box::new(|| {
            crate::shell::sampling_state(HWND(1))
        })));
    if !options.test {
        crate::shell::hotkey::init(host);
        let _ = crate::shell::build_tray(host);
    }
    if options.hidden {
        crate::shell::started_hidden(host.app().task_manager_start);
        // A test instance keeps its Dock icon: the probes show its window
        // without going through `show_main`.
        if !options.test {
            crate::shell::leave_dock(host);
        }
    }
}

/// The close button and Cmd+W follow the background setting. Explicit Quit
/// commands such as Cmd+Q go straight to `Host::exit`.
fn close_main(host: &Host) {
    let settings = host.settings().get();
    let takes = settings.closing_takes();
    if settings.close_to_tray {
        if let Some(window) = host.get_window("main") {
            crate::shell::hide_main(&window);
        } else {
            host.exit(0);
        }
    } else if takes.any() {
        host.emit(HostEvent::CloseQuits(takes));
    } else {
        host.exit(0);
    }
}

/// Installs the application menu, its key equivalents and their handlers,
/// once per application.
fn install_app_integration(host: &Host, cx: &mut App) {
    static BOUND: AtomicBool = AtomicBool::new(false);
    if BOUND.swap(true, Ordering::AcqRel) {
        return;
    }
    cx.bind_keys([
        KeyBinding::new("cmd-q", QuitApp, None),
        KeyBinding::new("cmd-,", ShowSettings, None),
        KeyBinding::new("cmd-w", CloseWindow, None),
        KeyBinding::new("cmd-m", MinimizeWindow, None),
        KeyBinding::new("cmd-h", HideApp, None),
        KeyBinding::new("cmd-alt-h", HideOthers, None),
        KeyBinding::new("cmd-n", RunTask, None),
    ]);
    const NUMBER_KEYS: [&str; Page::ALL.len()] = [
        "cmd-1", "cmd-2", "cmd-3", "cmd-4", "cmd-5", "cmd-6", "cmd-7", "cmd-8", "cmd-9",
    ];
    cx.bind_keys(
        (0..)
            .zip(NUMBER_KEYS)
            .map(|(index, keys)| KeyBinding::new(keys, OpenPage(index), None)),
    );
    let pages = host.clone();
    cx.on_action(move |OpenPage(index): &OpenPage, _cx| {
        if let Some(page) = Page::ALL.get(*index) {
            pages.emit(HostEvent::ShowPage(*page));
        }
    });
    let task = host.clone();
    cx.on_action(move |_: &RunTask, _cx| task.emit(HostEvent::RunTask));
    let pause = host.clone();
    cx.on_action(move |_: &TogglePause, _cx| pause.emit(HostEvent::TogglePause));
    let about = host.clone();
    cx.on_action(move |_: &ShowAbout, _cx| {
        about.emit(HostEvent::ShowPage(Page::About));
    });
    let settings = host.clone();
    cx.on_action(move |_: &ShowSettings, _cx| {
        settings.emit(HostEvent::ShowPage(Page::Settings));
    });
    cx.on_action(|_: &HideApp, cx| cx.hide());
    cx.on_action(|_: &HideOthers, cx| cx.hide_other_apps());
    cx.on_action(|_: &ShowAll, cx| cx.unhide_other_apps());
    let quit = host.clone();
    cx.on_action(move |_: &QuitApp, _cx| quit.exit(0));
    let close = host.clone();
    cx.on_action(move |_: &CloseWindow, _cx| close_main(&close));
    cx.on_action(|_: &MinimizeWindow, cx| {
        with_main_window(cx, |window, _cx| window.minimize_window());
    });
    cx.on_action(|_: &ZoomWindow, cx| {
        with_main_window(cx, |window, _cx| window.zoom_window());
    });
    rebuild_app_menu(cx);
}

/// Builds the menu bar, also again after the language changed.
pub(crate) fn rebuild_app_menu(cx: &App) {
    cx.set_menus(app_menus());
    crate::macos_native::name_windows_menu(&argus_core::tr!("menu.window"));
}

fn app_menus() -> Vec<Menu> {
    let title = argus_app::config::app_title();
    let app = Menu::new(title.clone()).items([
        MenuItem::action(
            argus_core::tr!("menu.about", app = title.as_str()),
            ShowAbout,
        ),
        MenuItem::separator(),
        MenuItem::action(argus_core::tr!("menu.settings"), ShowSettings),
        MenuItem::separator(),
        MenuItem::action(argus_core::tr!("menu.hide", app = title.as_str()), HideApp),
        MenuItem::action(argus_core::tr!("menu.hideOthers"), HideOthers),
        MenuItem::action(argus_core::tr!("menu.showAll"), ShowAll),
        MenuItem::separator(),
        MenuItem::action(argus_core::tr!("menu.quit", app = title.as_str()), QuitApp),
    ]);
    let file = Menu::new(argus_core::tr!("menu.file")).items([
        MenuItem::action(argus_core::tr!("menu.runTask"), RunTask),
        MenuItem::separator(),
        MenuItem::action(argus_core::tr!("menu.close"), CloseWindow),
    ]);
    let edit = Menu::new(argus_core::tr!("menu.edit")).items([
        MenuItem::os_action(argus_core::tr!("menu.undo"), input::Undo, OsAction::Undo),
        MenuItem::os_action(argus_core::tr!("menu.redo"), input::Redo, OsAction::Redo),
        MenuItem::separator(),
        MenuItem::os_action(
            argus_core::tr!("common.edit.cut"),
            input::Cut,
            OsAction::Cut,
        ),
        MenuItem::os_action(
            argus_core::tr!("common.edit.copy"),
            input::Copy,
            OsAction::Copy,
        ),
        MenuItem::os_action(
            argus_core::tr!("common.edit.paste"),
            input::Paste,
            OsAction::Paste,
        ),
        MenuItem::os_action(
            argus_core::tr!("common.edit.selectAll"),
            input::SelectAll,
            OsAction::SelectAll,
        ),
    ]);
    // Settings and About are in the application's own menu.
    let pages = Page::ALL
        .into_iter()
        .enumerate()
        .filter(|(_, page)| !matches!(page, Page::Settings | Page::About))
        .map(|(index, page)| {
            MenuItem::action(
                argus_core::i18n::text(&format!("shell.page.{page}")),
                OpenPage(index),
            )
        });
    let view = Menu::new(argus_core::tr!("menu.view")).items(pages.chain([
        MenuItem::separator(),
        MenuItem::action(crate::shell::pause_label(), TogglePause),
    ]));
    // By the literal name GPUI tells AppKit that this is its windows menu, to
    // list the open windows in. It is named in the user's language afterwards
    // (`name_windows_menu`).
    let window = Menu::new("Window").items([
        MenuItem::action(argus_core::tr!("menu.minimize"), MinimizeWindow),
        MenuItem::action(argus_core::tr!("menu.zoom"), ZoomWindow),
    ]);
    vec![app, file, edit, view, window]
}

/// Runs `f` with the active window, or the only one open.
fn with_main_window(cx: &mut App, f: impl FnOnce(&mut Window, &mut App)) {
    let handle = cx.active_window().or_else(|| cx.windows().first().copied());
    if let Some(handle) = handle {
        let _ = handle.update(cx, |_, window, cx| f(window, cx));
    }
}

pub(crate) fn keep_on_top(_host: &Host, on: bool) {
    crate::macos_native::set_keep_on_top(on);
}

pub(crate) fn supports_backdrop() -> bool {
    false
}

pub(crate) fn is_dark(theme: crate::settings::Theme, cx: &App) -> bool {
    // Keep the host's answer current for the paths that have no app handle.
    crate::shell::note_system_dark(follows_dark(cx.window_appearance()));
    crate::shell::dark(theme)
}

pub(crate) fn system_motion() -> bool {
    let reduced = crate::macos_native::reduce_motion();
    crate::shell::set_system_motion(!reduced);
    crate::shell::animations_enabled()
}

pub(crate) fn process_window(_pid: u32) -> Option<argus_core::app_windows::ProcessWindow> {
    None
}

/// No window is listed under its app here, so none is asked about.
pub(crate) fn window_state(_handle: isize) -> Option<argus_core::app_windows::WindowState> {
    None
}

pub(crate) fn start_window_picker(_host: &Host) {}

pub(crate) fn cancel_window_picker(_host: &Host) {}

/// The time between clicks the user has set the system to, as AppKit goes
/// by it to count them.
pub(crate) fn double_click_time() -> std::time::Duration {
    std::time::Duration::try_from_secs_f64(objc2_app_kit::NSEvent::doubleClickInterval())
        .ok()
        .filter(|time| !time.is_zero())
        .unwrap_or(std::time::Duration::from_millis(500))
}

/// A small tolerance in AppKit points for retaining the outgoing pane.
/// NSEvent's click count is authoritative for an actual second press.
pub(crate) fn double_click_distance() -> (i32, i32) {
    (4, 4)
}

pub(crate) const KERNEL_SENSORS_SUPPORTED: bool = false;
pub(crate) const INSTALLER_ARCH: &str = if cfg!(target_arch = "aarch64") {
    "arm64"
} else {
    "x64"
};

pub(crate) fn update_targets() -> [String; 2] {
    let platform = format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH);
    [platform.clone(), format!("{platform}-zip")]
}

/// Describes why the current process cannot display windows. macOS sessions
/// started over SSH have no window server connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NonInteractiveSession;

impl NonInteractiveSession {
    pub(crate) fn session_label(&self) -> String {
        "unavailable".into()
    }

    pub(crate) fn station_flags_label(&self) -> String {
        "unavailable".into()
    }
}

impl std::fmt::Display for NonInteractiveSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("cannot open a window without a connection to the window server")
    }
}

pub(crate) fn require_interactive_desktop() -> Result<(), NonInteractiveSession> {
    Ok(())
}
