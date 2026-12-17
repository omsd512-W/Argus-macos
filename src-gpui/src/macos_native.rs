//! AppKit bindings for the parts of the macOS host GPUI does not expose:
//! the menu bar item, the window level, hiding and restoring the main
//! window and the Dock icon, the window frame and the system's Reduce Motion
//! setting.
//!
//! This is a leaf module: it knows nothing about the shell or the host, so
//! the shell, the platform and the runtime may all reach it without making a
//! module cycle. Everything here runs on the application's main thread; the
//! cached window state is atomic so the sampling thread and background
//! workers can read it as well.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};

use gpui_kit::gpui::Window;
use objc2::rc::Retained;
use objc2::{AllocAnyThread, DefinedClass, define_class, msg_send, sel};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSColor, NSColorSpace, NSEvent, NSEventMask,
    NSEventModifierFlags, NSEventType, NSFloatingWindowLevel, NSFont, NSFontWeightRegular, NSMenu,
    NSMenuItem, NSNormalWindowLevel, NSScreen, NSStatusBar, NSStatusBarButton, NSStatusItem,
    NSSystemColorsDidChangeNotification, NSView, NSWindow, NSWindowStyleMask, NSWorkspace,
    NSWorkspaceDidWakeNotification, NSWorkspaceWillSleepNotification,
};
use objc2_foundation::{
    NSNotificationCenter, NSObject, NSObjectProtocol, NSPoint, NSRect, NSSize, NSString,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

static JUST_WOKE: AtomicBool = AtomicBool::new(false);

pub(crate) fn take_wake() -> bool {
    JUST_WOKE.swap(false, Ordering::Relaxed)
}

thread_local! {
    /// The main window, kept for its level, hiding it and its frame. GPUI
    /// retains it for as long as the window exists; this handle only lives
    /// for the application's lifetime and never outlives it.
    static MAIN_WINDOW: RefCell<Option<Retained<NSWindow>>> = const { RefCell::new(None) };
    static STATUS_ITEM: RefCell<Option<StatusItem>> = const { RefCell::new(None) };
}

/// What the main window last reported, for readers that are not on the
/// application's main thread. `is_visible` and `is_minimized` ask AppKit
/// directly when they can.
static MAIN_VISIBLE: AtomicBool = AtomicBool::new(false);
static MAIN_MINIMIZED: AtomicBool = AtomicBool::new(false);

struct StatusItem {
    item: Retained<NSStatusItem>,
    // AppKit stores targets weakly; the item must not outlive its target.
    _target: Retained<StatusTarget>,
}

struct StatusTargetIvars {
    clicked: Box<dyn Fn()>,
    /// The menu of a secondary click, asked for anew each time.
    menu: Box<dyn Fn() -> Vec<StatusMenuItem>>,
}

/// An entry of the menu bar item's menu; None stands for a separator.
pub(crate) type StatusMenuItem = Option<(String, fn())>;

define_class!(
    // SAFETY: `NSObject` has no subclassing requirements and `StatusTarget`
    // does not implement `Drop`.
    #[unsafe(super(NSObject))]
    #[ivars = StatusTargetIvars]
    struct StatusTarget;

    unsafe impl NSObjectProtocol for StatusTarget {}

    impl StatusTarget {
        #[unsafe(method(statusItemClicked:))]
        fn status_item_clicked(&self, _sender: &NSStatusBarButton) {
            if secondary_click() {
                show_status_menu((self.ivars().menu)());
            } else {
                (self.ivars().clicked)();
            }
        }

        /// The entry's tag is its place in the menu shown last.
        #[unsafe(method(statusMenuChosen:))]
        fn status_menu_chosen(&self, item: &NSMenuItem) {
            let chosen = usize::try_from(item.tag())
                .ok()
                .and_then(|index| STATUS_MENU.with(|menu| menu.borrow().get(index).copied()));
            if let Some(act) = chosen {
                act();
            }
        }

        #[unsafe(method(systemColorsChanged:))]
        fn system_colors_changed(&self, _notification: &NSObject) {
            COLORS_CHANGED.with(|changed| {
                if let Some(changed) = changed.borrow().as_ref() {
                    changed();
                }
            });
        }

        #[unsafe(method(workspaceSleeping:))]
        fn workspace_sleeping(&self, _notification: &NSObject) {
            log::info!("workspace will sleep");
        }

        #[unsafe(method(workspaceWoke:))]
        fn workspace_woke(&self, _notification: &NSObject) {
            JUST_WOKE.store(true, Ordering::Relaxed);
        }
    }
);

thread_local! {
    /// What the entries of the menu shown last do.
    static STATUS_MENU: RefCell<Vec<fn()>> = const { RefCell::new(Vec::new()) };
    static COLORS_CHANGED: RefCell<Option<Box<dyn Fn()>>> = const { RefCell::new(None) };
    /// Observes the system's colours for as long as Argus runs.
    static COLORS_OBSERVER: RefCell<Option<Retained<StatusTarget>>> = const { RefCell::new(None) };
}

/// Whether the click being handled is one with the right button, or with
/// Control held, which macOS takes for the same.
fn secondary_click() -> bool {
    let Some(marker) = objc2::MainThreadMarker::new() else {
        return false;
    };
    NSApplication::sharedApplication(marker)
        .currentEvent()
        .is_some_and(|event| {
            let kind = event.r#type();
            kind == NSEventType::RightMouseUp
                || (kind == NSEventType::LeftMouseUp
                    && event
                        .modifierFlags()
                        .contains(NSEventModifierFlags::Control))
        })
}

/// Opens the menu under the menu bar item. AppKit tracks it there, and has
/// the item look pressed meanwhile, only while the item has the menu.
fn show_status_menu(entries: Vec<StatusMenuItem>) {
    let Some(marker) = objc2::MainThreadMarker::new() else {
        return;
    };
    let Some((item, target)) = STATUS_ITEM.with(|slot| {
        let slot = slot.borrow();
        let status = slot.as_ref()?;
        Some((status.item.clone(), status._target.clone()))
    }) else {
        return;
    };
    let menu = NSMenu::new(marker);
    let mut actions = Vec::new();
    for entry in entries {
        let Some((title, act)) = entry else {
            menu.addItem(&NSMenuItem::separatorItem(marker));
            continue;
        };
        let item = NSMenuItem::new(marker);
        item.setTitle(&NSString::from_str(&title));
        item.setTag(actions.len() as isize);
        // SAFETY: the target implements the action, and outlives the menu.
        unsafe {
            item.setTarget(Some(&target));
            item.setAction(Some(sel!(statusMenuChosen:)));
        }
        menu.addItem(&item);
        actions.push(act);
    }
    STATUS_MENU.with(|slot| *slot.borrow_mut() = actions);
    item.setMenu(Some(&menu));
    if let Some(button) = item.button(marker) {
        // SAFETY: a button may be clicked without a sender.
        unsafe { button.performClick(None) };
    }
    item.setMenu(None);
}

/// The colour chosen in System Settings to highlight with, red, green and blue
/// from 0 to 1.
pub(crate) fn accent_color() -> Option<[f64; 3]> {
    objc2::MainThreadMarker::new()?;
    let color =
        NSColor::controlAccentColor().colorUsingColorSpace(&NSColorSpace::sRGBColorSpace())?;
    Some([
        color.redComponent(),
        color.greenComponent(),
        color.blueComponent(),
    ])
}

/// Calls `changed` on the main thread after the system's colours did.
pub(crate) fn on_system_colors(changed: Box<dyn Fn()>) {
    if objc2::MainThreadMarker::new().is_none() {
        return;
    }
    COLORS_CHANGED.with(|slot| *slot.borrow_mut() = Some(changed));
    COLORS_OBSERVER.with(|slot| {
        slot.borrow_mut().get_or_insert_with(|| {
            let observer = StatusTarget::new(Box::new(|| {}), Box::new(Vec::new));
            // SAFETY: the observer implements the method, and is never freed.
            unsafe {
                NSNotificationCenter::defaultCenter().addObserver_selector_name_object(
                    &observer,
                    sel!(systemColorsChanged:),
                    Some(NSSystemColorsDidChangeNotification),
                    None,
                );
                let center = NSWorkspace::sharedWorkspace().notificationCenter();
                center.addObserver_selector_name_object(
                    &observer,
                    sel!(workspaceSleeping:),
                    Some(NSWorkspaceWillSleepNotification),
                    None,
                );
                center.addObserver_selector_name_object(
                    &observer,
                    sel!(workspaceWoke:),
                    Some(NSWorkspaceDidWakeNotification),
                    None,
                );
            }
            observer
        });
    });
}

impl StatusTarget {
    fn new(clicked: Box<dyn Fn()>, menu: Box<dyn Fn() -> Vec<StatusMenuItem>>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(StatusTargetIvars { clicked, menu });
        // SAFETY: `NSObject`'s `init` is its designated initializer.
        unsafe { msg_send![super(this), init] }
    }
}

/// Remembers the main window so the shell can change its level, hide it or
/// read its frame without a GPUI window handle.
pub(crate) fn remember_main_window(window: &Window) {
    let Ok(handle) = HasWindowHandle::window_handle(window) else {
        return;
    };
    let RawWindowHandle::AppKit(handle) = handle.as_raw() else {
        return;
    };
    // SAFETY: GPUI gives a live NSView whose window is the main window.
    let view = unsafe { &*handle.ns_view.as_ptr().cast::<NSView>() };
    if let Some(native) = view.window() {
        MAIN_VISIBLE.store(native.isVisible(), Ordering::Release);
        MAIN_MINIMIZED.store(native.isMiniaturized(), Ordering::Release);
        MAIN_WINDOW.with(|slot| *slot.borrow_mut() = Some(native));
    }
}

/// Reads the window's visibility and minimized state from AppKit when
/// called on the main thread; other threads see the last reported state.
pub(crate) fn main_window_state() -> (bool, bool) {
    refresh_main_window();
    (
        MAIN_VISIBLE.load(Ordering::Acquire),
        MAIN_MINIMIZED.load(Ordering::Acquire),
    )
}

/// Updates the cached state from the live window; a no-op off the main
/// thread.
pub(crate) fn refresh_main_window() {
    if objc2::MainThreadMarker::new().is_none() {
        return;
    }
    MAIN_WINDOW.with(|slot| {
        if let Some(window) = slot.borrow().as_ref() {
            MAIN_VISIBLE.store(window.isVisible(), Ordering::Release);
            MAIN_MINIMIZED.store(window.isMiniaturized(), Ordering::Release);
        }
    });
}

/// `x`, `y`, width and height.
fn parts(frame: NSRect) -> [f64; 4] {
    [
        frame.origin.x,
        frame.origin.y,
        frame.size.width,
        frame.size.height,
    ]
}

/// The main window's frame in Cocoa screen coordinates (`x`, `y`, width,
/// height; y grows upward), as saved between runs. None in full screen, where
/// the frame is the display's and not one the window returns to.
pub(crate) fn main_window_frame() -> Option<[f64; 4]> {
    objc2::MainThreadMarker::new()?;
    MAIN_WINDOW.with(|slot| {
        let slot = slot.borrow();
        let window = slot.as_ref()?;
        (!window.styleMask().contains(NSWindowStyleMask::FullScreen)).then(|| parts(window.frame()))
    })
}

/// What the menu bar and the Dock leave of each display, the primary one
/// first, in the same coordinates.
pub(crate) fn work_areas() -> Vec<[f64; 4]> {
    let Some(marker) = objc2::MainThreadMarker::new() else {
        return Vec::new();
    };
    NSScreen::screens(marker)
        .iter()
        .map(|screen| parts(screen.visibleFrame()))
        .collect()
}

/// Moves and resizes the main window to a saved frame; returns whether
/// there was a window to place.
pub(crate) fn set_main_window_frame(frame: [f64; 4]) -> bool {
    if objc2::MainThreadMarker::new().is_none() {
        return false;
    }
    MAIN_WINDOW.with(|slot| {
        let slot = slot.borrow();
        let Some(window) = slot.as_ref() else {
            return false;
        };
        let [x, y, width, height] = frame;
        window.setFrame_display(
            NSRect::new(NSPoint::new(x, y), NSSize::new(width, height)),
            true,
        );
        true
    })
}

/// Whether the main window is zoomed (the green button's maximized state).
pub(crate) fn main_window_zoomed() -> bool {
    if objc2::MainThreadMarker::new().is_none() {
        return false;
    }
    MAIN_WINDOW.with(|slot| slot.borrow().as_ref().is_some_and(|w| w.isZoomed()))
}

/// Zooms the main window, as the green button does; only from a window that
/// is not zoomed yet.
pub(crate) fn zoom_main_window() {
    if objc2::MainThreadMarker::new().is_none() {
        return;
    }
    MAIN_WINDOW.with(|slot| {
        if let Some(window) = slot.borrow().as_ref()
            && !window.isZoomed()
        {
            window.zoom(None);
        }
    });
}

/// Sets the main window above other windows, or back to the normal level.
pub(crate) fn set_keep_on_top(on: bool) {
    MAIN_WINDOW.with(|slot| {
        if let Some(window) = slot.borrow().as_ref() {
            window.setLevel(if on {
                NSFloatingWindowLevel
            } else {
                NSNormalWindowLevel
            });
        }
    });
}

/// Orders the main window out without closing it; shown again through the
/// menu bar item or the Dock icon.
pub(crate) fn hide_main_window() {
    MAIN_WINDOW.with(|slot| {
        if let Some(window) = slot.borrow().as_ref() {
            window.orderOut(None);
            MAIN_VISIBLE.store(false, Ordering::Release);
        }
    });
}

/// Takes Argus out of the Dock and the ⌘Tab switcher while its window is in
/// the menu bar, as an application of the menu bar alone (`Accessory`).
/// Such an application shows no menus, so an active one gives the keyboard
/// back to the program used before it. Showing the main window puts it back
/// (`show_main_window`).
pub(crate) fn leave_dock() {
    let Some(marker) = objc2::MainThreadMarker::new() else {
        return;
    };
    // If AppKit couldn't create the menu bar button, keep a way back.
    if !STATUS_ITEM.with(|slot| slot.borrow().as_ref().is_some_and(|s| s.item.isVisible())) {
        return;
    }
    let app = NSApplication::sharedApplication(marker);
    if app.activationPolicy() == NSApplicationActivationPolicy::Accessory {
        return;
    }
    if app.setActivationPolicy(NSApplicationActivationPolicy::Accessory) && app.isActive() {
        app.hide(None);
    }
}

/// Unhides the application, restores the main window from the Dock and
/// brings it to the front. GPUI's `activate_window` covers the ordinary
/// case; this also handles a hidden application and a miniaturized window.
/// Argus comes back to the Dock first (`leave_dock`); the caller activates
/// it afterwards, which brings its menus back too.
pub(crate) fn show_main_window() {
    let Some(marker) = objc2::MainThreadMarker::new() else {
        return;
    };
    let app = NSApplication::sharedApplication(marker);
    if app.activationPolicy() != NSApplicationActivationPolicy::Regular {
        app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
    }
    app.unhide(None);
    MAIN_WINDOW.with(|slot| {
        if let Some(window) = slot.borrow().as_ref() {
            if window.isMiniaturized() {
                window.deminiaturize(None);
            }
            window.makeKeyAndOrderFront(None);
        }
    });
    MAIN_VISIBLE.store(true, Ordering::Release);
    MAIN_MINIMIZED.store(false, Ordering::Release);
}

/// Gives the keyboard back to the program used before this one. Windows that
/// stay when their program hides (`NSWindow.canHide`) stay.
pub(crate) fn yield_active() {
    if let Some(marker) = objc2::MainThreadMarker::new() {
        NSApplication::sharedApplication(marker).hide(None);
    }
}

/// Whether this application is the active one.
pub(crate) fn app_active() -> bool {
    objc2::MainThreadMarker::new()
        .is_some_and(|marker| NSApplication::sharedApplication(marker).isActive())
}

/// Tells the main window that no modifier key is held. A window that lost the
/// keyboard is not told when one is let go, and GPUI passes on only what
/// differs from the last it heard: after ⌘Tab the next press of ⌘ would be
/// taken for the one it still knows.
///
/// GPUI handles the event at once, so this is not for inside an update.
pub(crate) fn release_modifiers() {
    let Some(window) = MAIN_WINDOW.with(|slot| slot.borrow().clone()) else {
        return;
    };
    // Caps Lock is a state rather than a key held.
    let flags = NSEvent::modifierFlags_class() & NSEventModifierFlags::CapsLock;
    let none = NSString::new();
    let event = NSEvent::keyEventWithType_location_modifierFlags_timestamp_windowNumber_context_characters_charactersIgnoringModifiers_isARepeat_keyCode(
        NSEventType::FlagsChanged,
        NSPoint::ZERO,
        flags,
        0.,
        window.windowNumber(),
        None,
        &none,
        &none,
        false,
        0,
    );
    if let (Some(event), Some(view)) = (event, window.firstResponder()) {
        view.flagsChanged(&event);
    }
}

/// Names the menu AppKit lists the windows in, in the menu bar just set.
pub(crate) fn name_windows_menu(title: &str) {
    let Some(marker) = objc2::MainThreadMarker::new() else {
        return;
    };
    let app = NSApplication::sharedApplication(marker);
    let (Some(bar), Some(menu)) = (app.mainMenu(), app.windowsMenu()) else {
        return;
    };
    let title = NSString::from_str(title);
    menu.setTitle(&title);
    if let Some(item) = bar.itemAtIndex(bar.indexOfItemWithSubmenu(Some(&menu))) {
        item.setTitle(&title);
    }
}

/// Creates the menu bar item. `clicked` and `menu`, which tells what a
/// secondary click offers, run on the main thread.
pub(crate) fn install_status_item(
    clicked: Box<dyn Fn()>,
    menu: Box<dyn Fn() -> Vec<StatusMenuItem>>,
    title: &str,
    tooltip: &str,
) -> anyhow::Result<()> {
    if STATUS_ITEM.with(|slot| slot.borrow().is_some()) {
        return Ok(());
    }
    anyhow::ensure!(
        objc2::MainThreadMarker::new().is_some(),
        "the menu bar item is created on the main thread"
    );
    let marker = objc2::MainThreadMarker::new().expect("checked above");
    let bar = NSStatusBar::systemStatusBar();
    let item = bar.statusItemWithLength(-1.0);
    let button = item
        .button(marker)
        .ok_or_else(|| anyhow::anyhow!("the menu bar item has no button"))?;
    // Digits of one width: the items beside it stay where they are while the
    // reading changes.
    // SAFETY: reads a number the system has had since OS X 10.11.
    let weight = unsafe { NSFontWeightRegular };
    button.setFont(Some(&NSFont::monospacedDigitSystemFontOfSize_weight(
        NSFont::menuBarFontOfSize(0.).pointSize(),
        weight,
    )));
    button.setTitle(&NSString::from_str(title));
    button.setToolTip(Some(&NSString::from_str(tooltip)));
    let target = StatusTarget::new(clicked, menu);
    // The class's superclass chain ends at `AnyObject`; AppKit stores the
    // target weakly and the item keeps it alive beside this.
    let target_object = target.clone().into_super().into_super();
    // SAFETY: AppKit's target and action are the documented way to receive
    // the button's clicks; the item keeps the target alive (below).
    unsafe {
        button.setTarget(Some(&target_object));
        button.setAction(Some(sel!(statusItemClicked:)));
    }
    button.sendActionOn(NSEventMask::LeftMouseUp | NSEventMask::RightMouseUp);
    STATUS_ITEM.with(|slot| {
        *slot.borrow_mut() = Some(StatusItem {
            item,
            _target: target,
        })
    });
    Ok(())
}

/// Replaces the menu bar item's text and tooltip; called on the main thread.
pub(crate) fn update_status_item(title: &str, tooltip: &str) {
    let Some(marker) = objc2::MainThreadMarker::new() else {
        return;
    };
    STATUS_ITEM.with(|slot| {
        if let Some(status) = slot.borrow().as_ref()
            && let Some(button) = status.item.button(marker)
        {
            button.setTitle(&NSString::from_str(title));
            button.setToolTip(Some(&NSString::from_str(tooltip)));
        }
    });
}

/// Removes the menu bar item when the application quits.
pub(crate) fn remove_status_item() {
    if objc2::MainThreadMarker::new().is_none() {
        return;
    }
    STATUS_ITEM.with(|slot| {
        if let Some(status) = slot.borrow_mut().take() {
            NSStatusBar::systemStatusBar().removeStatusItem(&status.item);
        }
    });
}

/// Whether the system asks applications to reduce motion.
pub(crate) fn reduce_motion() -> bool {
    NSWorkspace::sharedWorkspace().accessibilityDisplayShouldReduceMotion()
}
