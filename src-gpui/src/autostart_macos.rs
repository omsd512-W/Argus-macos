//! The sign-in entry on macOS: a LaunchAgent in the user's
//! `Library/LaunchAgents`, which starts the running program hidden at login.
//!
//! Windows' `Run` registry value has no per-user equivalent with the same
//! semantics; the agent file is the platform's own mechanism. Administrator
//! copies and interface copies do not exist on macOS, so only the entry for
//! the running program can be written.
use std::path::{Path, PathBuf};

use argus_core::{startup, tr};

/// The entry starts Argus hidden, as the Windows sign-in entry does.
const ARGS: &str = "--hidden";

fn folder() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|home| PathBuf::from(home).join("Library").join("LaunchAgents"))
}

fn label(product: &str) -> String {
    let name: String = product
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    format!("argus.{name}")
}

fn entry(product: &str) -> Option<PathBuf> {
    folder().map(|folder| folder.join(format!("{}.plist", label(product))))
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// The identifier of the bundle this program is in. With it, System Settings
/// lists the entry under the application's name and icon.
fn bundle() -> Option<String> {
    use objc2::{class, msg_send, rc::Retained, runtime::NSObject};
    use objc2_foundation::NSString;
    let identifier: Option<Retained<NSString>> = unsafe {
        let bundle: Retained<NSObject> = msg_send![class!(NSBundle), mainBundle];
        msg_send![&*bundle, bundleIdentifier]
    };
    identifier.map(|identifier| identifier.to_string())
}

fn contents(product: &str, exe: &Path, bundle: Option<&str>) -> String {
    let bundle = bundle.map_or(String::new(), |bundle| {
        format!(
            "  <key>AssociatedBundleIdentifiers</key><array><string>{}</string></array>\n",
            escape(bundle)
        )
    });
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n\
         <dict>\n\
           <key>Label</key><string>{label}</string>\n\
           <key>ProgramArguments</key><array><string>{exe}</string><string>{ARGS}</string></array>\n\
           <key>RunAtLoad</key><true/>\n\
         {bundle}\
         </dict>\n\
         </plist>\n",
        label = escape(&label(product)),
        exe = escape(&exe.to_string_lossy()),
    )
}

fn write(product: &str, exe: &Path) -> Result<(), String> {
    let path = entry(product).ok_or_else(|| tr!("host.noHomeFolder"))?;
    if let Some(folder) = path.parent() {
        std::fs::create_dir_all(folder).map_err(|e| argus_core::os_message::io_error(&e))?;
    }
    std::fs::write(&path, contents(product, exe, bundle().as_deref()))
        .map_err(|e| argus_core::os_message::io_error(&e))
}

/// The program an entry starts.
fn program(entry: &str) -> Option<PathBuf> {
    let (_, rest) = entry.split_once("<key>ProgramArguments</key>")?;
    let (_, rest) = rest.split_once("<string>")?;
    let (program, _) = rest.split_once("</string>")?;
    let program = program
        .replace("&quot;", "\"")
        .replace("&gt;", ">")
        .replace("&lt;", "<")
        .replace("&amp;", "&");
    Some(program.into())
}

/// Has the entry start this program where the one it names is gone: the
/// application was moved, or first opened from where it was downloaded to.
pub fn follow_move(product: &str) {
    let (Some(path), Ok(exe)) = (entry(product), std::env::current_exe()) else {
        return;
    };
    let gone = std::fs::read_to_string(&path)
        .ok()
        .and_then(|text| program(&text))
        .is_some_and(|program| program != exe && !program.exists());
    if gone && let Err(error) = write(product, &exe) {
        argus_core::diagnostics::warn("sign-in entry of a moved application", &error);
    }
}

/// The agent's place among the startup items.
fn item(product: &str) -> String {
    format!("userAgent|{}", label(product))
}

/// No installation exists on macOS, so there is no installed image to name.
pub(crate) fn installed(_product: &str) -> Option<PathBuf> {
    None
}

pub fn is_interface_copy(_path: &Path) -> bool {
    false
}

pub fn running_as_copy() -> bool {
    false
}

/// Whether the entry is there, and was not turned off beside it, as the
/// startup page does.
pub fn enabled(product: &str) -> bool {
    entry(product).is_some_and(|path| path.is_file()) && !startup::agent_turned_off(&label(product))
}

pub fn enable_current(product: &str) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| argus_core::os_message::io_error(&e))?;
    write(product, &exe)?;
    if startup::agent_turned_off(&label(product)) {
        startup::set_enabled(&item(product), true).map_err(|e| {
            crate::errors::format_action_error(&e).unwrap_or_else(|| e.diagnostic().into_owned())
        })?;
    }
    Ok(())
}

pub fn enable_installed(_product: &str) -> Result<(), String> {
    Err(tr!("host.autostartNotInstalled"))
}

pub fn enable_admin(_app: &crate::native_runtime::Host, _path: &Path) -> Result<(), String> {
    Err(tr!("host.autostartNotInstalled"))
}

pub fn follow_admin(_app: &crate::native_runtime::Host, _previous_source: Option<&Path>) {}

pub fn disable(product: &str) -> Result<(), String> {
    let Some(path) = entry(product) else {
        return Ok(());
    };
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(argus_core::os_message::io_error(&e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_entry_names_its_program_and_the_application_it_is_of() {
        let exe = Path::new("/Applications/A & \"B\" <1>.app/Contents/MacOS/argus");
        let entry = contents("Argus test", exe, Some("dev.argus.x"));
        assert_eq!(program(&entry).as_deref(), Some(exe));
        assert!(entry.contains("<array><string>dev.argus.x</string></array>"));
        let plain = contents("Argus test", exe, None);
        assert_eq!(program(&plain).as_deref(), Some(exe));
        assert!(!plain.contains("AssociatedBundleIdentifiers"));
        assert_eq!(program("<plist/>"), None);
    }
}
