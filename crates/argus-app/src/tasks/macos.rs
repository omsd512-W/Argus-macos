//! Starts what the user asks for on macOS, as the user: an address, a file or
//! a folder, an application by its name, or a command with its arguments.
//!
//! `open`, which comes with macOS, starts the first three as the Finder does.
//! A command goes to the user's own shell as it would from a Terminal window,
//! with the paths and the quoting the user is used to. It has no window of
//! its own: what it prints is not shown.

use super::{Existing, TaskError, split_command, valid};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

/// How long a command may take to turn out not to exist, the shell having to
/// read its files first.
const PATIENCE: Duration = Duration::from_secs(3);

pub(super) fn launch(command: &str) -> Result<(), TaskError> {
    let command = command.trim();
    if !valid(command) {
        return Err(TaskError::code("validate", 87));
    }
    if address(command) {
        return open(&[command]);
    }
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let full = |path: &str| full_path(path, home.as_deref());
    let (file, arguments) = split_command(command, |path| {
        let found = std::fs::metadata(full(path)).ok()?;
        Some(if found.is_file() {
            Existing::File
        } else {
            Existing::Other
        })
    })?;
    let path = full(file);
    let existing = || {
        let path = path.to_string_lossy();
        if arguments.is_empty() {
            open(&[&path])
        } else if path.ends_with(".app") {
            application(&path, arguments, home.as_deref())
        } else {
            shell(command, home.as_deref())
        }
    };
    if file.contains('/') || file.starts_with('~') {
        return if path.exists() {
            existing()
        } else {
            Err(TaskError::code("path", 2))
        };
    }
    // "Music" is the application before it is the folder in the home folder.
    // A name may have spaces of its own: "Visual Studio Code".
    let quoted = command.starts_with('"');
    let mut names = vec![(file, arguments)];
    if !quoted && !arguments.is_empty() {
        names.insert(0, (command, ""));
    }
    for &(name, arguments) in &names {
        // "mail" is the application, "mail -s …" the command: what follows
        // is for the one that takes arguments.
        if !arguments.is_empty() && is_command(file) {
            return shell(command, home.as_deref());
        }
        match application(name, arguments, home.as_deref()) {
            Err(error) if error.code == 2 => {}
            result => return result,
        }
    }
    for (name, arguments) in names {
        if let Some(found) = argus_core::mac_apps::shown_as(name) {
            return application(&found.to_string_lossy(), arguments, home.as_deref());
        }
    }
    if path.exists() {
        return existing();
    }
    shell(command, home.as_deref())
}

/// Whether it is an address rather than a path or a name: `https://…`, or
/// one without an authority the system has applications for.
fn address(text: &str) -> bool {
    text.split_once(':').is_some_and(|(scheme, rest)| {
        let known = ["mailto", "tel", "facetime", "x-apple.systempreferences"];
        (rest.starts_with("//") || known.contains(&scheme.to_lowercase().as_str()))
            && scheme.starts_with(|c: char| c.is_ascii_alphabetic())
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    })
}

/// Whether the user's shell has a command of this name, spelled like it.
/// Most volumes do not tell "Mail" from "mail", but a command is written in
/// small letters and an application is not.
fn is_command(name: &str) -> bool {
    let plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '+');
    if name.is_empty() || !name.chars().all(plain) {
        return false;
    }
    let Ok(answer) = Command::new(user_shell())
        .args(["-l", "-c", &format!("command -v {name}")])
        .stdin(Stdio::null())
        .output()
    else {
        return false;
    };
    // What the user's files print comes before it.
    let said = String::from_utf8_lossy(&answer.stdout);
    let Some(found) = said.lines().last().filter(|_| answer.status.success()) else {
        return false;
    };
    match Path::new(found).parent().filter(|_| found.starts_with('/')) {
        Some(folder) => std::fs::read_dir(folder)
            .is_ok_and(|mut entries| entries.any(|e| e.is_ok_and(|e| e.file_name() == name))),
        // Built into the shell.
        None => found == name,
    }
}

fn user_shell() -> std::ffi::OsString {
    std::env::var_os("SHELL")
        .filter(|shell| Path::new(shell).is_file())
        .unwrap_or_else(|| "/bin/zsh".into())
}

/// `~` is the home folder, which a path that is not whole starts from too.
fn full_path(path: &str, home: Option<&Path>) -> PathBuf {
    let Some(home) = home else {
        return path.into();
    };
    match path.strip_prefix('~') {
        Some("") => home.into(),
        Some(rest) if rest.starts_with('/') => home.join(&rest[1..]),
        _ => home.join(path),
    }
}

fn open(arguments: &[&str]) -> Result<(), TaskError> {
    let output = Command::new("/usr/bin/open")
        .args(arguments)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| failed("open", &error))?;
    outcome(&output)
}

/// Starts the application `name`, or the one at that path, with what the
/// command goes on with: documents and addresses for it to open, or its
/// arguments. The shell tells the words apart.
fn application(name: &str, arguments: &str, home: Option<&Path>) -> Result<(), TaskError> {
    if arguments.is_empty() {
        return open(&["-a", name]);
    }
    let documents =
        arguments.starts_with(['/', '~']) || address(arguments.trim_start_matches(['"', '\'']));
    let script = format!(
        r#"/usr/bin/open -a "$0" {} {arguments}"#,
        if documents { "" } else { "--args" }
    );
    let mut command = Command::new("/bin/sh");
    command.args(["-c", &script, name]).stdin(Stdio::null());
    if let Some(home) = home {
        command.current_dir(home);
    }
    outcome(&command.output().map_err(|error| failed("open", &error))?)
}

/// What `open` says went wrong; it says so in English whatever the language.
fn outcome(output: &Output) -> Result<(), TaskError> {
    if output.status.success() {
        return Ok(());
    }
    let said = String::from_utf8_lossy(&output.stderr);
    let code = if said.contains("Unable to find application") || said.contains("does not exist") {
        2
    } else if said.contains("No application knows how to open") {
        1155
    } else {
        output.status.code().unwrap_or_default() as u32
    };
    Err(TaskError::code("open", code))
}

/// Hands `command` to the user's shell, which goes on without Argus.
fn shell(command: &str, home: Option<&Path>) -> Result<(), TaskError> {
    let mut running = Command::new(user_shell());
    running
        .args(["-l", "-c", command])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        // Not ended with Argus.
        .process_group(0);
    if let Some(home) = home {
        running.current_dir(home);
    }
    let mut running = running.spawn().map_err(|error| failed("shell", &error))?;
    let until = Instant::now() + PATIENCE;
    loop {
        match running.try_wait() {
            // What shells end with for a command that is not there, or may
            // not be run.
            Ok(Some(status)) => {
                return match status.code() {
                    Some(127) => Err(TaskError::code("shell", 2)),
                    Some(126) => Err(TaskError::code("shell", 5)),
                    _ => Ok(()),
                };
            }
            Ok(None) if Instant::now() < until => std::thread::sleep(Duration::from_millis(20)),
            _ => break,
        }
    }
    // An ended process stays listed until it is asked how it went.
    std::thread::spawn(move || running.wait());
    Ok(())
}

fn failed(stage: &'static str, error: &std::io::Error) -> TaskError {
    TaskError::code(stage, error.raw_os_error().unwrap_or_default() as u32)
}

#[cfg(test)]
mod tests {
    use super::{address, full_path, is_command, launch};
    use crate::tasks::ErrorKind;
    use std::path::Path;
    use std::time::{Duration, Instant};

    #[test]
    fn addresses_are_told_from_paths_and_names() {
        for text in [
            "https://example.com/a b",
            "mailto:someone@example.com",
            "x-apple.systempreferences:com.apple.Network-Settings.extension",
        ] {
            assert!(address(text), "{text}");
        }
        for text in ["/tmp/a:b", "note: buy milk", "12:30", "://x", "Calculator"] {
            assert!(!address(text), "{text}");
        }
    }

    #[test]
    fn paths_start_from_the_home_folder() {
        let full = |path| full_path(path, Some(Path::new("/Users/me")));
        assert_eq!(full("~"), Path::new("/Users/me"));
        assert_eq!(full("~/Downloads"), Path::new("/Users/me/Downloads"));
        assert_eq!(full("Downloads"), Path::new("/Users/me/Downloads"));
        assert_eq!(full("/usr/bin/say"), Path::new("/usr/bin/say"));
        // Another account's home is the shell's to find.
        assert_eq!(full("~you/x"), Path::new("/Users/me/~you/x"));
    }

    #[test]
    fn a_command_runs_with_its_arguments() {
        let file = std::env::temp_dir().join(format!("argus task {}", std::process::id()));
        let _ = std::fs::remove_file(&file);
        launch(&format!("/usr/bin/touch '{}'", file.display())).unwrap();
        let until = Instant::now() + Duration::from_secs(5);
        while !file.exists() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(file.exists());
        std::fs::remove_file(&file).unwrap();
    }

    #[test]
    fn a_command_is_told_from_the_application_of_its_name() {
        // Both come with macOS, as an application too.
        for name in ["mail", "shortcuts", "automator", "installer"] {
            assert!(is_command(name), "{name}");
        }
        for name in [
            "Mail",
            "Shortcuts",
            "Visual Studio Code",
            "argus-no-such-thing",
            "mail;true",
            "$(true)",
            "",
        ] {
            assert!(!is_command(name), "{name}");
        }
    }

    #[test]
    fn what_is_not_there_is_told_as_such() {
        let kind = |command: &str| launch(command).unwrap_err().kind;
        assert_eq!(kind("argus-no-such-thing"), ErrorKind::NotFound);
        assert_eq!(kind("argus-no-such-thing --with that"), ErrorKind::NotFound);
        assert_eq!(kind("/argus/no/such/file"), ErrorKind::NotFound);
        assert_eq!(kind("\"/argus/no such file\" -x"), ErrorKind::NotFound);
        assert_eq!(kind("  "), ErrorKind::Invalid);
    }
}
