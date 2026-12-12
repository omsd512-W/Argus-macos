//! What the desktop monitor and the cards beside it have in common: windows
//! GPUI draws in (`WindowKind::PopUp`, an `NSPanel` that leaves the program
//! in use active), placed and shown through AppKit.
//!
//! The interface speaks of places in whole pixels with the primary display's
//! top-left corner as the origin and y growing downward. AppKit places
//! windows in points, the same on every display whatever its density, so a
//! pixel of the interface is a point here (`shell::window_scale`); y is
//! turned over. Everything runs on the main thread and does nothing on
//! another.
use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::c_void;

use objc2::MainThreadMarker;
use objc2::encode::{Encode, Encoding};
use objc2::rc::{Retained, Weak};
use objc2_app_kit::{
    NSEvent, NSScreen, NSView, NSWindow, NSWindowAnimationBehavior, NSWindowButton,
    NSWindowCollectionBehavior,
};
use objc2_foundation::{NSPoint, NSRect, NSSize};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

use super::WindowHandle;

thread_local! {
    /// The windows handles stand for. GPUI owns them: a handle of one that
    /// has closed stands for nothing.
    static WINDOWS: RefCell<HashMap<isize, Weak<NSWindow>>> = RefCell::new(HashMap::new());
}

/// Left of this, a window is meant to be off screen.
const AWAY: i32 = -16_000;

/// Takes `window` in for the calls below: no title bar buttons, no
/// animation of the system's, and it stays when the program hides or
/// another one comes to the front.
pub(super) fn adopt(window: &gpui_kit::gpui::Window) -> Option<(WindowHandle, Retained<NSWindow>)> {
    let handle = HasWindowHandle::window_handle(window).ok()?;
    let RawWindowHandle::AppKit(handle) = handle.as_raw() else {
        return None;
    };
    // SAFETY: GPUI gives the live view of the window it is drawing.
    let view = unsafe { &*handle.ns_view.as_ptr().cast::<NSView>() };
    let native = view.window()?;
    for button in [
        NSWindowButton::CloseButton,
        NSWindowButton::MiniaturizeButton,
        NSWindowButton::ZoomButton,
    ] {
        if let Some(button) = native.standardWindowButton(button) {
            button.setHidden(true);
        }
    }
    native.setAnimationBehavior(NSWindowAnimationBehavior::None);
    native.setHidesOnDeactivate(false);
    native.setCanHide(false);
    // SAFETY: a pop-up window of GPUI's is an `NSPanel`. A click leaves the
    // keyboard where it is.
    let _: () = unsafe { objc2::msg_send![&native, setBecomesKeyOnlyIfNeeded: true] };
    let key = Retained::as_ptr(&native) as isize;
    WINDOWS.with_borrow_mut(|windows| {
        windows.retain(|_, window| window.load().is_some());
        windows.insert(key, Weak::from_retained(&native));
    });
    Some((WindowHandle(key), native))
}

pub(super) fn native(window: WindowHandle) -> Option<Retained<NSWindow>> {
    MainThreadMarker::new()?;
    WINDOWS.with_borrow(|windows| windows.get(&window.0)?.load())
}

/// On every desktop, and over a program in full screen when `above`.
pub(super) fn on_every_space(window: &NSWindow, above: bool) {
    let mut behavior = NSWindowCollectionBehavior::CanJoinAllSpaces
        | NSWindowCollectionBehavior::Stationary
        | NSWindowCollectionBehavior::IgnoresCycle;
    if above {
        behavior |= NSWindowCollectionBehavior::FullScreenAuxiliary;
    }
    window.setCollectionBehavior(behavior);
}

/// The height AppKit's y is measured from the foot of: the primary
/// display's, the first in the list.
fn primary_height(marker: MainThreadMarker) -> f64 {
    NSScreen::screens(marker)
        .firstObject()
        .map_or(0., |screen| screen.frame().size.height)
}

fn turned(height: f64, frame: NSRect) -> [i32; 4] {
    let left = frame.origin.x.round() as i32;
    let top = (height - frame.origin.y - frame.size.height).round() as i32;
    [
        left,
        top,
        left + frame.size.width.round() as i32,
        top + frame.size.height.round() as i32,
    ]
}

/// A display: all of it, and what the menu bar and the Dock leave of it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Screen {
    pub frame: [i32; 4],
    pub work: [i32; 4],
    pub scale: f32,
}

/// The displays, the primary one first.
pub(super) fn screens() -> Vec<Screen> {
    let Some(marker) = MainThreadMarker::new() else {
        return Vec::new();
    };
    let height = primary_height(marker);
    NSScreen::screens(marker)
        .iter()
        .map(|screen| Screen {
            frame: turned(height, screen.frame()),
            work: turned(height, screen.visibleFrame()),
            scale: screen.backingScaleFactor() as f32,
        })
        .collect()
}

/// The one of `screens` nearest (x, y).
pub(super) fn nearest(screens: &[Screen], x: i32, y: i32) -> Option<Screen> {
    let off =
        |value: i32, low: i32, high: i32| i64::from((low - value).max(value - (high - 1)).max(0));
    screens.iter().copied().min_by_key(|screen| {
        let [left, top, right, bottom] = screen.frame;
        let (dx, dy) = (off(x, left, right), off(y, top, bottom));
        dx * dx + dy * dy
    })
}

/// Where the pointer is on screen.
pub(super) fn pointer() -> [i32; 2] {
    let Some(marker) = MainThreadMarker::new() else {
        return [0, 0];
    };
    let at = NSEvent::mouseLocation();
    [
        at.x.round() as i32,
        (primary_height(marker) - at.y).round() as i32,
    ]
}

/// `CGEventRef`, as the Objective-C runtime names it.
#[repr(transparent)]
#[derive(Clone, Copy)]
struct SourceEvent(*const c_void);

// SAFETY: transparent over the pointer it stands for.
unsafe impl Encode for SourceEvent {
    const ENCODING: Encoding = Encoding::Pointer(&Encoding::Struct("__CGEvent", &[]));
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGEventGetLocation(event: SourceEvent) -> NSPoint;
}

/// Where the pointer was on screen as `event` came. A window being dragged
/// has moved since, which `locationInWindow` does not know.
pub(super) fn at(event: &NSEvent) -> [i32; 2] {
    // SAFETY: the event holds its Core Graphics event while it lives, whose
    // location is measured as this module does.
    unsafe {
        let source: SourceEvent = objc2::msg_send![event, CGEvent];
        if source.0.is_null() {
            return pointer();
        }
        let at = CGEventGetLocation(source);
        [at.x.round() as i32, at.y.round() as i32]
    }
}

/// Where the window is on screen; all of it, as it has no title bar.
pub(super) fn rect(window: &NSWindow) -> [i32; 4] {
    MainThreadMarker::new().map_or([0; 4], |marker| {
        turned(primary_height(marker), window.frame())
    })
}

/// Gives the window its size at (x, y), and brings it on screen without
/// activating the program. Off screen it only gets the size: AppKit draws
/// nothing there.
pub(super) fn place(window: &NSWindow, x: i32, y: i32, width: i32, height: i32) {
    let Some(marker) = MainThreadMarker::new() else {
        return;
    };
    let size = NSSize::new(f64::from(width.max(1)), f64::from(height.max(1)));
    if x < AWAY {
        let frame = window.frame();
        window.setFrame_display(NSRect::new(frame.origin, size), false);
        return;
    }
    if rect(window) != [x, y, x + width, y + height] {
        let origin = NSPoint::new(
            f64::from(x),
            primary_height(marker) - f64::from(y) - size.height,
        );
        window.setFrame_display(NSRect::new(origin, size), false);
    }
    if !window.isVisible() {
        window.orderFrontRegardless();
    }
}

/// Moves the window to (x, y), its size kept.
pub(super) fn move_to(window: &NSWindow, x: i32, y: i32) {
    if let Some(marker) = MainThreadMarker::new() {
        window.setFrameTopLeftPoint(NSPoint::new(
            f64::from(x),
            primary_height(marker) - f64::from(y),
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen(frame: [i32; 4]) -> Screen {
        Screen {
            frame,
            work: frame,
            scale: 1.,
        }
    }

    #[test]
    fn places_grow_downward_from_the_primary_displays_top() {
        let at = |x, y, w, h| NSRect::new(NSPoint::new(x, y), NSSize::new(w, h));
        assert_eq!(turned(900., at(0., 0., 1440., 900.)), [0, 0, 1440, 900]);
        assert_eq!(turned(900., at(10., 800., 200., 50.)), [10, 50, 210, 100]);
        // A display over the primary one lies above its top.
        assert_eq!(
            turned(900., at(-200., 900., 1920., 1080.)),
            [-200, -1080, 1720, 0]
        );
    }

    #[test]
    fn the_nearest_display_holds_the_point_or_lies_closest() {
        let screens = [screen([0, 0, 1440, 900]), screen([1440, -180, 3360, 900])];
        let frame = |x, y| nearest(&screens, x, y).map(|screen| screen.frame);
        assert_eq!(frame(1439, 10), Some(screens[0].frame));
        assert_eq!(frame(1440, 10), Some(screens[1].frame));
        assert_eq!(frame(100, 2000), Some(screens[0].frame));
        assert_eq!(nearest(&[], 0, 0), None);
    }
}
