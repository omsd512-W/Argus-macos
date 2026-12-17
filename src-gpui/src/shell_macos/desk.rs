//! The desktop monitor's window, as the system sees it: never activated by
//! a click, dragged by any point unless locked and never past its display's
//! work area, a double click showing Argus and a right click opening its
//! menu; above other windows or among them, translucent or not, and passing
//! clicks through when asked. The interface draws its content
//! (`frontend::monitors`).
//!
//! The pointer is handled by a clear view over GPUI's: a drag moves the
//! window by the pointer's travel on the screen, and the menu runs its own
//! event loop outside GPUI's event handling. Resting on a group of readings
//! opens the card of its device beside the window.
use std::cell::{Cell, RefCell};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};

use argus_core::tr;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSApplicationDidChangeScreenParametersNotification, NSAutoresizingMaskOptions,
    NSControlStateValueOff, NSControlStateValueOn, NSEvent, NSFloatingWindowLevel, NSMenu,
    NSMenuItem, NSNormalWindowLevel, NSTrackingArea, NSTrackingAreaOptions, NSView,
    NSWindowOrderingMode,
};
use objc2_foundation::{NSNotification, NSNotificationCenter, NSRect, NSString};

use super::{WindowHandle, panel};
use crate::native_runtime::{DeskMenuAction, DesktopMonitorEvent, HostEvent};
use crate::settings::{DeskLayout, DeskStyle, DesktopMonitor};

/// How far the pointer travels before a press becomes a drag.
const DRAG: i32 = 3;
/// How long the pointer rests on a group before its card opens, seconds.
const REST: f64 = 0.4;

/// The window cannot be dragged.
static LOCKED: AtomicBool = AtomicBool::new(false);
/// The monitor's window while it exists (0 for none).
static WINDOW: AtomicIsize = AtomicIsize::new(0);
// Automatic relocation must not overwrite the last user-selected position.
static PREFERRED: Mutex<Option<[i32; 2]>> = Mutex::new(None);
/// Where the groups lie, as last drawn.
static SPOTS: Mutex<Vec<Spot>> = Mutex::new(Vec::new());
/// What the pointer rests on, while it stays on the window.
static HOVERED: Mutex<Option<Placed>> = Mutex::new(None);
/// A card was asked for since the last press, which sends it away.
static CARD: AtomicBool = AtomicBool::new(false);

/// A group of readings in the monitor's window: its first reading's key,
/// as saved, and where it lies in the window (left, top, right, bottom).
#[derive(Clone, Debug, PartialEq)]
pub struct Spot {
    pub reading: String,
    pub rect: [i32; 4],
}

/// A group on screen: its first reading's key, and where the group and the
/// monitor's window are.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Placed {
    pub reading: String,
    pub part: [i32; 4],
    pub window: [i32; 4],
}

/// A press on the window: where the pointer and the window were, and
/// whether it has moved the window yet.
#[derive(Clone, Copy)]
struct Press {
    pointer: [i32; 2],
    origin: [i32; 2],
    moved: bool,
}

#[derive(Default)]
struct Pointer {
    press: Cell<Option<Press>>,
    /// The pointer has rested on a group since it came over the window.
    resting: Cell<bool>,
    /// Where it last was, in the window.
    at: Cell<[i32; 2]>,
    /// The group whose card was last asked for, by its first reading.
    asked: RefCell<Option<String>>,
}

/// The menu's items, by their tag.
const MENU: [(isize, DeskMenuAction); 8] = [
    (2, DeskMenuAction::Topmost),
    (3, DeskMenuAction::Locked),
    (4, DeskMenuAction::Settings),
    (5, DeskMenuAction::Hide),
    (10, DeskMenuAction::LookPanel(DeskStyle::List)),
    (11, DeskMenuAction::LookPanel(DeskStyle::Curves)),
    (12, DeskMenuAction::LookPanel(DeskStyle::Gauges)),
    (13, DeskMenuAction::LookStrip),
];
const OPEN: isize = 1;

define_class!(
    // SAFETY: `NSView` may be subclassed; `PointerView` does not implement
    // `Drop`.
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[name = "ArgusDesktopMonitorPointer"]
    #[ivars = Pointer]
    struct PointerView;

    impl PointerView {
        /// y grows downward, as the interface counts.
        #[unsafe(method(isFlipped))]
        fn is_flipped(&self) -> bool {
            true
        }

        /// The first click already counts: the program is seldom active.
        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _event: Option<&NSEvent>) -> bool {
            true
        }

        /// The window is dragged here (`mouseDragged:`), not by AppKit.
        #[unsafe(method(mouseDownCanMoveWindow))]
        fn mouse_down_can_move_window(&self) -> bool {
            false
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            self.pressed();
            if let Some(window) = self.window() {
                let [x, y, ..] = panel::rect(&window);
                self.ivars().press.set(Some(Press {
                    pointer: panel::at(event),
                    origin: [x, y],
                    moved: false,
                }));
            }
        }

        #[unsafe(method(mouseDragged:))]
        fn mouse_dragged(&self, event: &NSEvent) {
            self.drag(panel::at(event));
        }

        #[unsafe(method(mouseUp:))]
        fn mouse_up(&self, event: &NSEvent) {
            match self.ivars().press.take() {
                Some(press) if press.moved => {
                    if let Some(window) = self.window() {
                        let [x, y, ..] = panel::rect(&window);
                        *PREFERRED.lock().unwrap() = Some([x, y]);
                        emit(DesktopMonitorEvent::Moved([x, y]));
                    }
                }
                Some(_) if event.clickCount() == 2 => {
                    if let Some(host) = super::host() {
                        super::show_main(host);
                    }
                }
                _ => {}
            }
        }

        /// What a right click, or a click with Control held, opens.
        #[unsafe(method_id(menuForEvent:))]
        fn menu_for_event(&self, _event: &NSEvent) -> Option<Retained<NSMenu>> {
            self.ivars().press.set(None);
            self.pressed();
            self.menu()
        }

        #[unsafe(method(chooseMenuItem:))]
        fn choose_menu_item(&self, item: &NSMenuItem) {
            let tag = item.tag();
            if tag == OPEN {
                if let Some(host) = super::host() {
                    super::show_main(host);
                }
            } else if let Some((_, action)) = MENU.iter().find(|(own, _)| *own == tag) {
                emit(DesktopMonitorEvent::Menu(action.clone()));
            }
        }

        #[unsafe(method(mouseEntered:))]
        fn mouse_entered(&self, event: &NSEvent) {
            self.moved(event);
        }

        #[unsafe(method(mouseMoved:))]
        fn mouse_moved(&self, event: &NSEvent) {
            self.moved(event);
        }

        /// A card the pointer opened stays while the pointer goes over to it.
        #[unsafe(method(mouseExited:))]
        fn mouse_exited(&self, _event: &NSEvent) {
            self.leave();
        }

        /// The pointer has stayed where it was for `REST`.
        #[unsafe(method(pointerRested))]
        fn pointer_rested(&self) {
            if self.ivars().press.get().is_none()
                && let Some(spot) = spot_at(self.ivars().at.get())
            {
                self.ivars().resting.set(true);
                self.ask(&spot);
            }
        }

        /// A display came, went or changed its size: the monitor stays whole
        /// on one.
        #[unsafe(method(displaysChanged:))]
        fn displays_changed(&self, _notification: &NSNotification) {
            let Some(window) = self.window().filter(|window| window.isVisible()) else {
                return;
            };
            let [left, top, right, bottom] = panel::rect(&window);
            let (width, height) = (right - left, bottom - top);
            let positions = panel::screens();
            let Some((x, y)) = restored_position(
                &positions, *PREFERRED.lock().unwrap(), [left, top], width, height,
            ) else {
                return;
            };
            if (x, y) != (left, top) {
                panel::move_to(&window, x, y);
            }
        }
    }
);

impl PointerView {
    fn new(marker: MainThreadMarker, frame: NSRect) -> Retained<Self> {
        let this = Self::alloc(marker).set_ivars(Pointer::default());
        // SAFETY: `initWithFrame:` is `NSView`'s designated initializer.
        unsafe { msg_send![super(this), initWithFrame: frame] }
    }

    /// The pointer went to (x, y) with the button down.
    fn drag(&self, [x, y]: [i32; 2]) {
        let Some(mut press) = self.ivars().press.get() else {
            return;
        };
        let Some(window) = self.window() else {
            return;
        };
        if LOCKED.load(Ordering::Relaxed) {
            return;
        }
        let (across, down) = (x - press.pointer[0], y - press.pointer[1]);
        if !press.moved && across.abs() < DRAG && down.abs() < DRAG {
            return;
        }
        press.moved = true;
        self.ivars().press.set(Some(press));
        // Inside the work area of the display under the pointer.
        let Some(screen) = panel::nearest(&panel::screens(), x, y) else {
            return;
        };
        let [left, top, right, bottom] = panel::rect(&window);
        let (x, y) = inside(
            press.origin[0] + across,
            press.origin[1] + down,
            right - left,
            bottom - top,
            screen.work,
        );
        panel::move_to(&window, x, y);
    }

    /// Asks to be told when the pointer rests from now on, or no longer.
    fn watch_rest(&self, on: bool) {
        // SAFETY: both are `NSObject`'s; the selector takes no argument, and
        // the request keeps the view alive until it runs or is cancelled.
        unsafe {
            let _: () = msg_send![
                objc2::class!(NSObject),
                cancelPreviousPerformRequestsWithTarget: self
            ];
            if on {
                let _: () = msg_send![
                    self,
                    performSelector: sel!(pointerRested),
                    withObject: None::<&AnyObject>,
                    afterDelay: REST
                ];
            }
        }
    }

    /// The pointer moved over the window; once it has rested on a group,
    /// coming to another asks for that one's card at once.
    fn moved(&self, event: &NSEvent) {
        let at = self.convertPoint_fromView(event.locationInWindow(), None);
        let at = [at.x.floor() as i32, at.y.floor() as i32];
        let state = self.ivars();
        state.at.set(at);
        if !state.resting.get() {
            self.watch_rest(true);
        } else if let Some(spot) = spot_at(at)
            && state.asked.borrow().as_ref() != Some(&spot.reading)
        {
            self.ask(&spot);
        }
    }

    fn leave(&self) {
        self.watch_rest(false);
        self.ivars().resting.set(false);
        *self.ivars().asked.borrow_mut() = None;
        *HOVERED.lock().unwrap() = None;
    }

    /// A button went down: the card goes, and the pointer has to rest again
    /// for another.
    fn pressed(&self) {
        self.leave();
        if CARD.swap(false, Ordering::Relaxed) {
            emit(DesktopMonitorEvent::Press);
        }
    }

    /// Notes what the pointer rests on and asks for its card.
    fn ask(&self, spot: &Spot) {
        let Some(window) = self.window() else {
            return;
        };
        *self.ivars().asked.borrow_mut() = Some(spot.reading.clone());
        *HOVERED.lock().unwrap() = Some(placed(panel::rect(&window), spot));
        CARD.store(true, Ordering::Relaxed);
        emit(DesktopMonitorEvent::Rest);
    }

    fn item(&self, title: &str, tag: isize, on: bool) -> Retained<NSMenuItem> {
        let marker = self.mtm();
        // SAFETY: the selector is this class's and takes the item.
        let item = unsafe {
            let item = NSMenuItem::initWithTitle_action_keyEquivalent(
                NSMenuItem::alloc(marker),
                &NSString::from_str(title),
                Some(sel!(chooseMenuItem:)),
                &NSString::new(),
            );
            item.setTarget(Some(self.as_ref()));
            item
        };
        item.setTag(tag);
        item.setState(if on {
            NSControlStateValueOn
        } else {
            NSControlStateValueOff
        });
        item
    }

    /// The monitor's menu. Showing Argus happens here; the interface changes
    /// the settings for the other items.
    fn menu(&self) -> Option<Retained<NSMenu>> {
        let marker = self.mtm();
        let monitor = super::host()?.settings().get().desktop_monitor;
        let chosen = match (monitor.layout, monitor.style) {
            (DeskLayout::Strip, _) => 13,
            (DeskLayout::Panel, DeskStyle::List) => 10,
            (DeskLayout::Panel, DeskStyle::Curves) => 11,
            (DeskLayout::Panel, DeskStyle::Gauges) => 12,
        };
        // How it looks: a panel in one of its styles, or a strip.
        let looks = NSMenu::new(marker);
        for (tag, title) in [
            (10, tr!("components.desktop.menu.list")),
            (11, tr!("components.desktop.menu.curves")),
            (12, tr!("components.desktop.menu.gauges")),
        ] {
            looks.addItem(&self.item(&title, tag, tag == chosen));
        }
        looks.addItem(&NSMenuItem::separatorItem(marker));
        looks.addItem(&self.item(&tr!("components.desktop.menu.strip"), 13, chosen == 13));

        let menu = NSMenu::new(marker);
        menu.addItem(&self.item(&tr!("components.desktop.menu.open"), OPEN, false));
        menu.addItem(&NSMenuItem::separatorItem(marker));
        let look = self.item(&tr!("components.desktop.menu.look"), 0, false);
        look.setSubmenu(Some(&looks));
        menu.addItem(&look);
        for (tag, title, on) in [
            (2, tr!("components.desktop.menu.topmost"), monitor.topmost),
            (3, tr!("components.desktop.menu.locked"), monitor.locked),
        ] {
            menu.addItem(&self.item(&title, tag, on));
        }
        menu.addItem(&NSMenuItem::separatorItem(marker));
        menu.addItem(&self.item(&tr!("components.desktop.menu.settings"), 4, false));
        menu.addItem(&self.item(&tr!("components.desktop.menu.hide"), 5, false));
        Some(menu)
    }
}

fn emit(event: DesktopMonitorEvent) {
    if let Some(host) = super::host() {
        host.emit(HostEvent::DesktopMonitor(event));
    }
}

/// Takes the monitor's window in and lays the view over it that handles the
/// pointer.
pub(crate) fn install(window: &gpui_kit::gpui::Window) -> WindowHandle {
    let Some((handle, native)) = panel::adopt(window) else {
        return WindowHandle(0);
    };
    WINDOW.store(handle.0, Ordering::Relaxed);
    SPOTS.lock().unwrap().clear();
    *HOVERED.lock().unwrap() = None;
    CARD.store(false, Ordering::Relaxed);
    let Some(content) = native.contentView() else {
        return handle;
    };
    let view = PointerView::new(content.mtm(), content.bounds());
    view.setAutoresizingMask(
        NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable,
    );
    content.addSubview_positioned_relativeTo(&view, NSWindowOrderingMode::Above, None);
    // SAFETY: the view is the area's owner and holds it; the system drops
    // the notification's observer with the view.
    unsafe {
        let area = NSTrackingArea::initWithRect_options_owner_userInfo(
            objc2::AllocAnyThread::alloc(),
            NSRect::ZERO,
            NSTrackingAreaOptions::MouseEnteredAndExited
                | NSTrackingAreaOptions::MouseMoved
                | NSTrackingAreaOptions::ActiveAlways
                | NSTrackingAreaOptions::InVisibleRect,
            Some(view.as_ref()),
            None,
        );
        view.addTrackingArea(&area);
        NSNotificationCenter::defaultCenter().addObserver_selector_name_object(
            &view,
            sel!(displaysChanged:),
            Some(NSApplicationDidChangeScreenParametersNotification),
            None,
        );
    }
    handle
}

/// Where the interface drew the groups.
pub(crate) fn set_spots(spots: Vec<Spot>) {
    let mut kept = SPOTS.lock().unwrap();
    if *kept != spots {
        *kept = spots;
    }
}

/// How many groups the pointer can rest on.
pub(crate) fn spot_count() -> usize {
    SPOTS.lock().unwrap().len()
}

/// What the pointer rests on, while it stays there.
pub(crate) fn hovered() -> Option<Placed> {
    HOVERED.lock().unwrap().clone()
}

/// Where the group whose first reading is `reading` is on screen, while the
/// monitor shows it: what a test's card opens beside.
pub(crate) fn spot(reading: &str) -> Option<Placed> {
    let window = shown_rect()?;
    let spots = SPOTS.lock().unwrap();
    let spot = spots.iter().find(|spot| spot.reading == reading)?;
    Some(placed(window, spot))
}

/// The monitor's window on screen, while it shows.
pub(crate) fn shown_rect() -> Option<[i32; 4]> {
    let window = panel::native(WindowHandle(WINDOW.load(Ordering::Relaxed)))?;
    window.isVisible().then(|| panel::rect(&window))
}

fn spot_at([x, y]: [i32; 2]) -> Option<Spot> {
    SPOTS
        .lock()
        .unwrap()
        .iter()
        .find(|spot| {
            let [left, top, right, bottom] = spot.rect;
            (left..right).contains(&x) && (top..bottom).contains(&y)
        })
        .cloned()
}

fn placed(window: [i32; 4], spot: &Spot) -> Placed {
    let [left, top, right, bottom] = spot.rect;
    Placed {
        reading: spot.reading.clone(),
        part: [
            window[0] + left,
            window[1] + top,
            window[0] + right,
            window[1] + bottom,
        ],
        window,
    }
}

/// Where the monitor opens: where it was left, if that is still on a
/// display, or else `margin` inside the top-right corner of the primary
/// display's work area.
pub fn origin(position: Option<[i32; 2]>, width: i32, height: i32, margin: i32) -> (i32, i32) {
    *PREFERRED.lock().unwrap() = position;
    let screens = panel::screens();
    if let Some([x, y]) = position
        && screens.iter().any(|screen| {
            let [left, top, right, bottom] = screen.frame;
            x < right
                && x.saturating_add(width.max(1)) > left
                && y < bottom
                && y.saturating_add(height.max(1)) > top
        })
    {
        return (x, y);
    }
    let [_, top, right, _] = screens.first().map_or([0; 4], |screen| screen.work);
    (right - width - margin, top + margin)
}

fn restored_position(
    screens: &[panel::Screen],
    preferred: Option<[i32; 2]>,
    current: [i32; 2],
    width: i32,
    height: i32,
) -> Option<(i32, i32)> {
    let on_screen = |[x, y]: [i32; 2]| {
        let center = (x.saturating_add(width / 2), y.saturating_add(height / 2));
        screens
            .iter()
            .find(|s| {
                (s.frame[0]..s.frame[2]).contains(&center.0)
                    && (s.frame[1]..s.frame[3]).contains(&center.1)
            })
            .map(|s| (x, y, s.work))
    };
    let (x, y, work) = preferred
        .and_then(on_screen)
        .or_else(|| on_screen(current))
        .or_else(|| {
            panel::nearest(screens, current[0], current[1])
                .map(|s| (current[0], current[1], s.work))
        })?;
    (work[0] < work[2] && work[1] < work[3]).then(|| inside(x, y, width, height, work))
}

/// The width of the work area of the display at `at`, or the primary
/// display's.
pub fn work_width(at: Option<(i32, i32)>) -> i32 {
    let screens = panel::screens();
    match at {
        Some((x, y)) => panel::nearest(&screens, x, y),
        None => screens.first().copied(),
    }
    .map_or(0, |screen| screen.work[2] - screen.work[0])
}

/// A window of `width` × `height` at (x, y) moved the least to lie inside
/// `work`; at its top-left corner when it is larger.
fn inside(x: i32, y: i32, width: i32, height: i32, work: [i32; 4]) -> (i32, i32) {
    let [left, top, right, bottom] = work;
    (
        x.min(right - width).max(left),
        y.min(bottom - height).max(top),
    )
}

/// Where a window at (x, y) goes as it turns from `old_width` wide to
/// `width` × `height`: it keeps its right edge when its middle is on the
/// right half of its display, its left edge otherwise, and stays inside
/// that display's work area.
pub fn resized(x: i32, y: i32, old_width: i32, width: i32, height: i32) -> (i32, i32) {
    let middle = x + old_width / 2;
    let Some(screen) = panel::nearest(&panel::screens(), middle, y) else {
        return (x, y);
    };
    let [left, _, right, _] = screen.work;
    let kept = if middle > left + (right - left) / 2 {
        x + old_width - width
    } else {
        x
    };
    inside(kept, y, width, height, screen.work)
}

/// The window lies inside its display's work area.
pub(crate) fn on_screen(window: WindowHandle) -> bool {
    panel::native(window).is_some_and(|window| {
        let [left, top, right, bottom] = panel::rect(&window);
        panel::nearest(&panel::screens(), (left + right) / 2, (top + bottom) / 2).is_some_and(
            |screen| inside(left, top, right - left, bottom - top, screen.work) == (left, top),
        )
    })
}

/// Gives the window `width` × `height` at (x, y) and the monitor's settings,
/// and shows it without activating it.
pub(crate) fn show(
    window: WindowHandle,
    monitor: &DesktopMonitor,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
) {
    LOCKED.store(monitor.locked, Ordering::Relaxed);
    let Some(window) = panel::native(window) else {
        return;
    };
    let level = if monitor.topmost {
        NSFloatingWindowLevel
    } else {
        NSNormalWindowLevel
    };
    panel::on_every_space(&window, monitor.topmost);
    window.setLevel(level);
    window.setIgnoresMouseEvents(monitor.click_through);
    window.setAlphaValue(f64::from(monitor.opacity.clamp(10, 100)) / 100.);
    panel::place(&window, x, y, width, height);
}

/// The window's top-left corner.
pub(crate) fn position(window: WindowHandle) -> (i32, i32) {
    panel::native(window).map_or((0, 0), |window| {
        let [x, y, ..] = panel::rect(&window);
        (x, y)
    })
}

pub(crate) fn visible(window: WindowHandle) -> bool {
    panel::native(window).is_some_and(|window| window.isVisible())
}

#[cfg(test)]
mod tests {
    use super::{Spot, inside, placed};

    #[test]
    fn a_reconnected_display_recovers_the_preferred_position_until_dragged() {
        use super::{panel::Screen, restored_position};
        let main = Screen {
            frame: [0, 0, 1440, 900],
            work: WORK,
            scale: 2.,
        };
        let other = Screen {
            frame: [-1200, 0, 0, 900],
            work: [-1200, 30, 0, 860],
            scale: 1.,
        };
        let saved = Some([-700, 80]);
        assert_eq!(restored_position(&[], saved, [0, 80], 300, 200), None);
        assert_eq!(
            restored_position(&[main], saved, [-700, 80], 300, 200),
            Some((0, 80))
        );
        assert_eq!(
            restored_position(&[main, other], saved, [0, 80], 300, 200),
            Some((-700, 80))
        );
        assert_eq!(
            restored_position(&[main, other], Some([20, 60]), [20, 60], 300, 200),
            Some((20, 60))
        );
    }

    const WORK: [i32; 4] = [0, 25, 1440, 820];

    #[test]
    fn the_monitor_stays_inside_the_work_area() {
        assert_eq!(inside(100, 100, 264, 300, WORK), (100, 100));
        // Past each edge, back to it: the menu bar and the Dock stay free.
        assert_eq!(inside(-40, -10, 264, 300, WORK), (0, 25));
        assert_eq!(inside(1400, 800, 264, 300, WORK), (1176, 520));
        // Larger than the work area: its top-left corner shows.
        assert_eq!(inside(50, 50, 2400, 300, WORK), (0, 50));
        // On another display, left of the primary one.
        assert_eq!(inside(-100, 20, 264, 300, [-1280, 0, 0, 984]), (-264, 20));
    }

    #[test]
    fn a_group_lies_in_its_window_on_screen() {
        let spot = Spot {
            reading: "cpu".into(),
            rect: [8, 8, 120, 40],
        };
        let at = placed([1000, 50, 1200, 90], &spot);
        assert_eq!(at.part, [1008, 58, 1120, 90]);
        assert_eq!(at.window, [1000, 50, 1200, 90]);
    }
}
