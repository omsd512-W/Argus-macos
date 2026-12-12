//! The window of the cards that open beside the desktop monitor. The menu
//! bar item has no flyouts of its own on macOS.
use super::WindowHandle;
use super::panel;

pub(crate) fn install(window: &gpui_kit::gpui::Window) -> WindowHandle {
    let Some((handle, native)) = panel::adopt(window) else {
        return WindowHandle(0);
    };
    panel::on_every_space(&native, true);
    native.setAlphaValue(0.);
    handle
}

/// A click never activates the window (`panel::adopt`).
pub(crate) fn set_passive(_passive: bool) {}

/// Makes the window translucent to `alpha` (0–255), or opaque.
pub(crate) fn set_alpha(window: WindowHandle, alpha: Option<u8>) {
    if let Some(window) = panel::native(window) {
        window.setAlphaValue(f64::from(alpha.unwrap_or(u8::MAX)) / f64::from(u8::MAX));
    }
}

pub(crate) fn place(window: WindowHandle, x: i32, y: i32, width: i32, height: i32) {
    if let Some(window) = panel::native(window) {
        panel::place(&window, x, y, width, height);
    }
}

pub(crate) fn move_to(window: WindowHandle, x: i32, y: i32) {
    if let Some(window) = panel::native(window) {
        panel::move_to(&window, x, y);
    }
}

pub(crate) fn activate(window: WindowHandle) {
    if let Some(window) = panel::native(window) {
        window.makeKeyAndOrderFront(None);
    }
}

/// The cards go with the pointer (`Desktop::watch_monitor_card`).
pub(crate) fn dismiss_on_foreground(_pair: Option<(WindowHandle, isize)>) {}

pub(crate) fn hide(window: WindowHandle) {
    if let Some(window) = panel::native(window) {
        window.orderOut(None);
    }
}

pub(crate) fn visible(window: WindowHandle) -> bool {
    panel::native(window).is_some_and(|window| window.isVisible())
}

pub(crate) fn rect(window: WindowHandle) -> [i32; 4] {
    panel::native(window).map_or([0; 4], |window| panel::rect(&window))
}
