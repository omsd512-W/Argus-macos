//! The show/hide hotkey's keys on macOS: Carbon's hotkeys, which work in
//! every program without a permission of their own, and the key that a window
//! event is about.
//!
//! The settings name keys by their place on the keyboard, which is what
//! macOS's virtual key codes stand for too, so a saved combination stays on
//! the same keys in another layout; only its label follows the layout.
use std::{
    cell::RefCell,
    collections::HashMap,
    ffi::{c_int, c_void},
    sync::{
        OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};

use objc2::{MainThreadMarker, msg_send, runtime::AnyObject};
use objc2_app_kit::NSApplication;
use objc2_foundation::NSString;

use super::{ALT, Accelerator, CTRL, RegisterError, SHIFT, WIN};

/// The keys of `hotkey-table.json` that Mac keyboards have, with their
/// virtual key codes (`kVK_*` in HIToolbox's `Events.h`).
const KEYS: [(&str, u16); 98] = [
    ("KeyA", 0x00),
    ("KeyB", 0x0B),
    ("KeyC", 0x08),
    ("KeyD", 0x02),
    ("KeyE", 0x0E),
    ("KeyF", 0x03),
    ("KeyG", 0x05),
    ("KeyH", 0x04),
    ("KeyI", 0x22),
    ("KeyJ", 0x26),
    ("KeyK", 0x28),
    ("KeyL", 0x25),
    ("KeyM", 0x2E),
    ("KeyN", 0x2D),
    ("KeyO", 0x1F),
    ("KeyP", 0x23),
    ("KeyQ", 0x0C),
    ("KeyR", 0x0F),
    ("KeyS", 0x01),
    ("KeyT", 0x11),
    ("KeyU", 0x20),
    ("KeyV", 0x09),
    ("KeyW", 0x0D),
    ("KeyX", 0x07),
    ("KeyY", 0x10),
    ("KeyZ", 0x06),
    ("Digit0", 0x1D),
    ("Digit1", 0x12),
    ("Digit2", 0x13),
    ("Digit3", 0x14),
    ("Digit4", 0x15),
    ("Digit5", 0x17),
    ("Digit6", 0x16),
    ("Digit7", 0x1A),
    ("Digit8", 0x1C),
    ("Digit9", 0x19),
    ("Backquote", 0x32),
    ("Minus", 0x1B),
    ("Equal", 0x18),
    ("BracketLeft", 0x21),
    ("BracketRight", 0x1E),
    ("Backslash", 0x2A),
    ("Semicolon", 0x29),
    ("Quote", 0x27),
    ("Comma", 0x2B),
    ("Period", 0x2F),
    ("Slash", 0x2C),
    ("IntlBackslash", 0x0A),
    ("F1", 0x7A),
    ("F2", 0x78),
    ("F3", 0x63),
    ("F4", 0x76),
    ("F5", 0x60),
    ("F6", 0x61),
    ("F7", 0x62),
    ("F8", 0x64),
    ("F9", 0x65),
    ("F10", 0x6D),
    ("F11", 0x67),
    ("F12", 0x6F),
    ("F13", 0x69),
    ("F14", 0x6B),
    ("F15", 0x71),
    ("F16", 0x6A),
    ("F17", 0x40),
    ("F18", 0x4F),
    ("F19", 0x50),
    ("F20", 0x5A),
    ("Escape", 0x35),
    ("Tab", 0x30),
    ("Space", 0x31),
    ("Enter", 0x24),
    ("NumpadEnter", 0x4C),
    ("Backspace", 0x33),
    ("Delete", 0x75),
    ("Home", 0x73),
    ("End", 0x77),
    ("PageUp", 0x74),
    ("PageDown", 0x79),
    ("ArrowLeft", 0x7B),
    ("ArrowUp", 0x7E),
    ("ArrowRight", 0x7C),
    ("ArrowDown", 0x7D),
    ("Numpad0", 0x52),
    ("Numpad1", 0x53),
    ("Numpad2", 0x54),
    ("Numpad3", 0x55),
    ("Numpad4", 0x56),
    ("Numpad5", 0x57),
    ("Numpad6", 0x58),
    ("Numpad7", 0x59),
    ("Numpad8", 0x5B),
    ("Numpad9", 0x5C),
    ("NumpadDecimal", 0x41),
    ("NumpadMultiply", 0x43),
    ("NumpadAdd", 0x45),
    ("NumpadSubtract", 0x4E),
    ("NumpadDivide", 0x4B),
];

/// The keys whose events say that the Fn key is held whether it is or not: F1
/// to F20, the arrows, and the keys above them.
const FUNCTION_KEYS: [u16; 29] = [
    0x7A, 0x78, 0x63, 0x76, 0x60, 0x61, 0x62, 0x64, 0x65, 0x6D, 0x67, 0x6F, 0x69, 0x6B, 0x71, 0x6A,
    0x40, 0x4F, 0x50, 0x5A, 0x7B, 0x7C, 0x7D, 0x7E, 0x73, 0x77, 0x74, 0x79, 0x75,
];

/// Carbon's modifier bits.
const COMMAND: u32 = 1 << 8;
const SHIFTED: u32 = 1 << 9;
const OPTION: u32 = 1 << 11;
const CONTROL: u32 = 1 << 12;
const FUNCTION: u32 = 1 << 17;

/// `'keyb'`, and its events for a hotkey going down and coming up.
const KEYBOARD: u32 = u32::from_be_bytes(*b"keyb");
const PRESSED: u32 = 5;
const RELEASED: u32 = 6;
/// Names this program's hotkeys among the process's.
const SIGNATURE: u32 = u32::from_be_bytes(*b"Argu");
const ALREADY_REGISTERED: c_int = -9878;
/// For the next handler to look at.
const NOT_HANDLED: c_int = -9874;

#[derive(Default)]
#[repr(C)]
struct HotkeyId {
    signature: u32,
    id: u32,
}

#[repr(C)]
struct EventType {
    class: u32,
    kind: u32,
}

type Handler = unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void) -> c_int;

#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
    static kTISPropertyUnicodeKeyLayoutData: *const c_void;

    fn GetApplicationEventTarget() -> *mut c_void;
    fn GetEventKind(event: *mut c_void) -> u32;
    fn GetEventParameter(
        event: *mut c_void,
        name: u32,
        wanted: u32,
        actual: *mut u32,
        size: usize,
        written: *mut usize,
        value: *mut c_void,
    ) -> c_int;
    fn InstallEventHandler(
        target: *mut c_void,
        handler: Handler,
        count: usize,
        types: *const EventType,
        data: *mut c_void,
        installed: *mut *mut c_void,
    ) -> c_int;
    fn RegisterEventHotKey(
        key: u32,
        modifiers: u32,
        id: HotkeyId,
        target: *mut c_void,
        options: u32,
        hotkey: *mut *mut c_void,
    ) -> c_int;
    fn UnregisterEventHotKey(hotkey: *mut c_void) -> c_int;
    fn CopySymbolicHotKeys(hotkeys: *mut *mut AnyObject) -> c_int;
    fn TISCopyCurrentASCIICapableKeyboardLayoutInputSource() -> *mut c_void;
    fn TISGetInputSourceProperty(source: *mut c_void, key: *const c_void) -> *const c_void;
    fn LMGetKbdType() -> u8;
    fn UCKeyTranslate(
        layout: *const c_void,
        key: u16,
        action: u16,
        modifiers: u32,
        keyboard: u32,
        options: u32,
        dead_keys: *mut u32,
        capacity: usize,
        length: *mut usize,
        characters: *mut u16,
    ) -> c_int;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFDataGetBytePtr(data: *const c_void) -> *const c_void;
    fn CFRelease(value: *const c_void);
}

thread_local! {
    /// The registered hotkeys by `Accelerator::id`. Carbon's event target
    /// belongs to the main thread, as does everything here.
    static REGISTERED: RefCell<HashMap<i32, *mut c_void>> = RefCell::new(HashMap::new());
}
/// What a press does; set with the handler, once.
static ON_PRESS: OnceLock<Box<dyn Fn() + Send + Sync>> = OnceLock::new();
/// Held down: whatever repeats, one press is one press.
static DOWN: AtomicBool = AtomicBool::new(false);

/// The virtual key code of a key named as in `hotkey-table.json`.
pub(crate) fn key_code(code: &str) -> Option<u16> {
    KEYS.iter()
        .find(|(name, _)| *name == code)
        .map(|(_, key)| *key)
}

/// Read the physical key before GPUI folds both Enter keys into "enter".
pub(crate) fn recording_code(key: u16) -> Option<&'static str> {
    KEYS.iter()
        .find(|(_, code)| *code == key)
        .map(|&(name, _)| name)
}

/// The key and the modifiers (Ctrl, Alt, Shift, Command) of the event the
/// application is handling, if that is a key going `down` or coming up.
pub(super) fn current(down: bool) -> Option<(&'static str, [bool; 4])> {
    const KEY_DOWN: usize = 10;
    const KEY_UP: usize = 11;
    let app = NSApplication::sharedApplication(MainThreadMarker::new()?);
    let (key, flags): (u16, usize) = unsafe {
        let event: *mut AnyObject = msg_send![&app, currentEvent];
        if event.is_null() {
            return None;
        }
        // Only a key event may be asked for its key.
        let kind: usize = msg_send![event, type];
        if kind != if down { KEY_DOWN } else { KEY_UP } {
            return None;
        }
        (msg_send![event, keyCode], msg_send![event, modifierFlags])
    };
    let name = recording_code(key)?;
    let held = |bit: u32| flags & (1 << bit) != 0;
    Some((name, [held(18), held(19), held(17), held(20)]))
}

/// What the current layout prints on a key, in capitals as keyboards show it.
pub(super) fn label(code: &str) -> Option<String> {
    // Text Input Sources answers on the main thread alone.
    MainThreadMarker::new()?;
    const DISPLAY: u16 = 3;
    const NO_DEAD_KEYS: u32 = 1;
    let key = key_code(code)?;
    let mut characters = [0u16; 4];
    let mut length = 0;
    let status = unsafe {
        let source = TISCopyCurrentASCIICapableKeyboardLayoutInputSource();
        if source.is_null() {
            return None;
        }
        let layout = TISGetInputSourceProperty(source, kTISPropertyUnicodeKeyLayoutData);
        let status = if layout.is_null() {
            -1
        } else {
            UCKeyTranslate(
                CFDataGetBytePtr(layout),
                key,
                DISPLAY,
                0,
                u32::from(LMGetKbdType()),
                NO_DEAD_KEYS,
                &mut 0,
                characters.len(),
                &mut length,
                characters.as_mut_ptr(),
            )
        };
        CFRelease(source);
        status
    };
    let text = String::from_utf16(characters.get(..length)?).ok()?;
    (status == 0 && !text.trim().is_empty() && !text.chars().any(char::is_control))
        .then(|| text.to_uppercase())
}

/// Calls `pressed` on the main thread for every press of a registered hotkey.
pub(crate) fn on_press(pressed: impl Fn() + Send + Sync + 'static) {
    if ON_PRESS.set(Box::new(pressed)).is_err() {
        return;
    }
    let types = [PRESSED, RELEASED].map(|kind| EventType {
        class: KEYBOARD,
        kind,
    });
    let status = unsafe {
        InstallEventHandler(
            GetApplicationEventTarget(),
            handle,
            types.len(),
            types.as_ptr(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if status != 0 {
        log::warn!("hotkey events not received: os error {status}");
    }
}

/// Whether the event is about a hotkey registered here, and not about one of
/// a library or an input method in the same process.
fn own(event: *mut c_void) -> bool {
    const DIRECT_OBJECT: u32 = u32::from_be_bytes(*b"----");
    const HOTKEY_ID: u32 = u32::from_be_bytes(*b"hkid");
    let mut id = HotkeyId::default();
    let status = unsafe {
        GetEventParameter(
            event,
            DIRECT_OBJECT,
            HOTKEY_ID,
            std::ptr::null_mut(),
            size_of::<HotkeyId>(),
            std::ptr::null_mut(),
            (&raw mut id).cast(),
        )
    };
    status == 0 && id.signature == SIGNATURE
}

unsafe extern "C" fn handle(_call: *mut c_void, event: *mut c_void, _data: *mut c_void) -> c_int {
    if !own(event) {
        return NOT_HANDLED;
    }
    let pressed = unsafe { GetEventKind(event) } == PRESSED;
    if !DOWN.swap(pressed, Ordering::Relaxed)
        && pressed
        && let Some(act) = ON_PRESS.get()
    {
        act();
    }
    0
}

fn modifiers(a: &Accelerator) -> u32 {
    [
        (CTRL, CONTROL),
        (ALT, OPTION),
        (SHIFT, SHIFTED),
        (WIN, COMMAND),
    ]
    .into_iter()
    .filter(|(ours, _)| a.mods & ours != 0)
    .fold(0, |bits, (_, theirs)| bits | theirs)
}

/// Whether a combination of the system's own, as it is listed, is pressed with
/// these keys. The list has the Fn key with every key that counts as a
/// function key, such as an arrow, held or not; with any other it has to be
/// held, which no hotkey here asks for.
fn same_keys(listed: (i64, i64), key: u16, modifiers: u32) -> bool {
    let function = FUNCTION_KEYS.contains(&key);
    let held = listed.1 & !i64::from(if function { FUNCTION } else { 0 });
    listed.0 == i64::from(key) && held == i64::from(modifiers)
}

/// Whether System Settings has the combination for something of the system's
/// own. Those win over a program's hotkey, which Carbon registers all the
/// same.
fn system_shortcut(key: u16, modifiers: u32) -> bool {
    let mut list: *mut AnyObject = std::ptr::null_mut();
    if unsafe { CopySymbolicHotKeys(&mut list) } != 0 || list.is_null() {
        return false;
    }
    let [enabled, code, held] = ["Enabled", "Code", "Modifiers"]
        .map(|name| NSString::from_str(&format!("kHISymbolicHotKey{name}")));
    let number = |entry: *mut AnyObject, name: &NSString| -> i64 {
        unsafe {
            let value: *mut AnyObject = msg_send![entry, objectForKey: name];
            if value.is_null() {
                -1
            } else {
                msg_send![value, longLongValue]
            }
        }
    };
    unsafe {
        let count: usize = msg_send![list, count];
        let found = (0..count).any(|index| {
            let entry: *mut AnyObject = msg_send![list, objectAtIndex: index];
            number(entry, &enabled) == 1
                && same_keys((number(entry, &code), number(entry, &held)), key, modifiers)
        });
        CFRelease(list.cast());
        found
    }
}

pub(crate) fn register(a: &Accelerator) -> Result<(), RegisterError> {
    if MainThreadMarker::new().is_none() {
        return Err(RegisterError::Os(0));
    }
    let key = key_code(&a.key().code).ok_or(RegisterError::Os(0))?;
    let modifiers = modifiers(a);
    if system_shortcut(key, modifiers) {
        return Err(RegisterError::Taken);
    }
    let mut hotkey = std::ptr::null_mut();
    let status = unsafe {
        RegisterEventHotKey(
            u32::from(key),
            modifiers,
            HotkeyId {
                signature: SIGNATURE,
                id: a.id() as u32,
            },
            GetApplicationEventTarget(),
            0,
            &mut hotkey,
        )
    };
    match status {
        0 => {
            REGISTERED.with_borrow_mut(|all| all.insert(a.id(), hotkey));
            Ok(())
        }
        ALREADY_REGISTERED => Err(RegisterError::Taken),
        status => Err(RegisterError::Os(status.unsigned_abs())),
    }
}

pub(crate) fn unregister(a: &Accelerator) {
    if let Some(hotkey) = REGISTERED.with_borrow_mut(|all| all.remove(&a.id())) {
        unsafe { UnregisterEventHotKey(hotkey) };
        // Its release will not be told.
        DOWN.store(false, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::super::{TABLE, parse};
    use super::*;

    #[test]
    fn every_key_is_one_of_the_tables_and_has_a_code_of_its_own() {
        let mut codes = std::collections::HashSet::new();
        for (name, code) in &KEYS {
            assert!(TABLE.keys.iter().any(|key| key.code == *name), "{name}");
            assert!(codes.insert(code), "{name}");
        }
        for missing in ["Insert", "PrintScreen", "Pause", "F21", "CapsLock"] {
            assert_eq!(key_code(missing), None);
        }
    }

    #[test]
    fn modifiers_stand_for_the_keys_in_the_same_place_of_a_name() {
        let bits = |text| modifiers(&parse(text).unwrap());
        assert_eq!(bits("Ctrl+Alt+Escape"), CONTROL | OPTION);
        assert_eq!(bits("Shift+Cmd+KeyA"), SHIFTED | COMMAND);
        assert_eq!(bits("F13"), 0);
    }

    /// As macOS 27 lists them: Control and an arrow with the Fn key, and
    /// Control and F the same only for the combination that needs it held.
    #[test]
    fn a_combination_of_the_systems_is_known_whatever_it_says_of_the_fn_key() {
        let same = |listed, text: &str| {
            let a = parse(text).unwrap();
            same_keys(listed, key_code(&a.key().code).unwrap(), modifiers(&a))
        };
        assert!(same((0x7B, 0x21000), "Ctrl+ArrowLeft"));
        assert!(same((0x7B, 0x1000), "Ctrl+ArrowLeft"));
        assert!(!same((0x7B, 0x21800), "Ctrl+ArrowLeft"));
        assert!(same((0x67, 0x20000), "F11"));
        assert!(!same((0x03, 0x21000), "Ctrl+KeyF"));
        assert!(same((0x31, 0x100), "Cmd+Space"));
        for name in ["F1", "F20", "ArrowUp", "Home", "PageDown", "Delete"] {
            assert!(FUNCTION_KEYS.contains(&key_code(name).unwrap()), "{name}");
        }
        assert!(
            FUNCTION_KEYS
                .iter()
                .all(|key| KEYS.iter().any(|(_, code)| code == key))
        );
    }

    #[test]
    fn off_the_main_thread_nothing_is_registered_or_read() {
        std::thread::spawn(|| {
            assert!(register(&parse("Ctrl+Alt+Escape").unwrap()).is_err());
            assert_eq!(label("KeyA"), None);
            assert!(current(true).is_none());
        })
        .join()
        .unwrap();
    }
}
