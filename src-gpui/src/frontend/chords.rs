//! The modifier in-app shortcuts are bound to, Command on macOS and Ctrl
//! elsewhere, and how the shortcuts are written. Ctrl+Tab is not among them:
//! it switches pages under that name on both platforms. Neither is the global
//! hotkey, which names the keys it was recorded with.
use gpui_kit::gpui::Modifiers;

const MAC: bool = cfg!(target_os = "macos");

/// Whether the shortcut modifier is down.
pub(super) fn held(m: &Modifiers) -> bool {
    if MAC { m.platform } else { m.control }
}

/// Whether the modifier that belongs to the system is down (Ctrl on macOS,
/// the Windows key elsewhere): no in-app shortcut includes it.
pub(super) fn foreign(m: &Modifiers) -> bool {
    if MAC { m.control } else { m.platform }
}

/// Whether the key removes the selection: macOS's keyboards have no Delete key
/// of their own, and its programs take Command with the one that is there.
pub(super) fn removes(key: &str, m: &Modifiers) -> bool {
    key == "delete" || (MAC && key == "backspace" && m.platform)
}

/// A shortcut as the menus and the search box write it: the order and the
/// symbols of macOS's menus there, `shortcut` itself elsewhere.
pub(super) fn written(shortcut: &'static str) -> &'static str {
    if !MAC {
        return shortcut;
    }
    match shortcut {
        "Ctrl+C" => "⌘C",
        "Ctrl+F" => "⌘F",
        "Ctrl+N" => "⌘N",
        "Ctrl+Shift+C" => "⇧⌘C",
        "Del" => "⌘⌫",
        "Enter" => "↩",
        other => other,
    }
}

/// The keys of a shortcut, as the settings page draws them one by one.
pub(super) fn keys(shortcut: &str) -> String {
    if MAC {
        shortcut
            .replace("Ctrl", "⌘")
            .replace("Alt", "⌥")
            .replace("Delete", "⌘+⌫")
    } else {
        shortcut.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_shortcut_modifier_is_the_platforms_own() {
        let command = Modifiers {
            platform: true,
            ..Default::default()
        };
        let control = Modifiers {
            control: true,
            ..Default::default()
        };
        assert_eq!((held(&command), foreign(&command)), (MAC, !MAC));
        assert_eq!((held(&control), foreign(&control)), (!MAC, MAC));
    }

    #[test]
    fn shortcuts_are_written_as_the_platform_writes_them() {
        assert_eq!(written("Del"), if MAC { "⌘⌫" } else { "Del" });
        assert_eq!(written("Enter"), if MAC { "↩" } else { "Enter" });
        for shortcut in ["Ctrl+C", "Ctrl+F", "Ctrl+N", "Ctrl+Shift+C"] {
            assert_eq!(written(shortcut).contains("Ctrl"), !MAC);
            assert_eq!(keys(shortcut).contains("Ctrl"), !MAC);
        }
        assert_eq!(written("Tab"), "Tab");
        assert_eq!(keys("Delete"), if MAC { "⌘+⌫" } else { "Delete" });
    }

    #[test]
    fn the_key_that_removes_is_the_platforms_own() {
        let command = Modifiers {
            platform: true,
            ..Default::default()
        };
        assert!(removes("delete", &Modifiers::default()));
        assert_eq!(removes("backspace", &command), MAC);
        assert!(!removes("backspace", &Modifiers::default()));
    }
}
