//! Self-restart helper used after configuration import.
//!
//! Spawns a fresh copy of `current_exe()` carrying only identity arguments
//! (`--test`, `--identifier`) plus `--after-exit <pid>` (and `--hidden` when the
//! main window is hidden), inheriting the current process's privilege level.
//! On startup, `--after-exit <pid>` waits up to 20 seconds for the previous
//! process to finish flushing and release single-instance ownership before
//! calling `instance::acquire`.

use std::sync::OnceLock;
use std::time::Duration;

use crate::native_runtime::Host;

pub const AFTER_EXIT_ARG: &str = "--after-exit";
const WAIT_PREVIOUS_EXIT: Duration = Duration::from_secs(20);

struct LaunchIdentity {
    test: bool,
    identifier: String,
}

static LAUNCH_IDENTITY: OnceLock<LaunchIdentity> = OnceLock::new();

/// Records the identity flags parsed at startup so a later restart forwards
/// only those and drops one-shot flags (`--page`, `--fixture`, `--stop-after`,
/// `--control-stdin`, task manager arguments, etc.).
pub fn record_identity(options: &crate::Options) {
    let _ = LAUNCH_IDENTITY.set(LaunchIdentity {
        test: options.test,
        identifier: options.identifier.clone(),
    });
}

/// Builds the command-line arguments passed to the restarted process.
pub fn restart_args(
    test: bool,
    identifier: &str,
    default_identifier: &str,
    hidden: bool,
    after_exit_pid: u32,
) -> Vec<String> {
    let mut args = Vec::new();
    if test {
        args.push("--test".into());
    }
    if test || identifier != default_identifier {
        args.push("--identifier".into());
        args.push(identifier.to_owned());
    }
    if hidden {
        args.push("--hidden".into());
    }
    args.push(AFTER_EXIT_ARG.into());
    args.push(after_exit_pid.to_string());
    args
}

/// Extracts `<pid>` from `--after-exit <pid>` when valid and non-zero.
pub fn parse_after_exit(args: &[String]) -> Option<u32> {
    args.iter()
        .position(|arg| arg == AFTER_EXIT_ARG)
        .and_then(|index| args.get(index + 1))
        .and_then(|raw| raw.parse::<u32>().ok())
        .filter(|&pid| pid != 0)
}

/// Whether `args` came from an in-place self-restart (`--after-exit`).
pub fn has_after_exit(args: &[String]) -> bool {
    args.iter().any(|arg| arg == AFTER_EXIT_ARG)
}

/// Waits for the exiting predecessor named by `--after-exit <pid>` before
/// acquiring single-instance ownership.
pub fn wait_for_previous(args: &[String]) {
    if let Some(pid) = parse_after_exit(args) {
        wait_for_pid_exit(pid, WAIT_PREVIOUS_EXIT);
    }
}

pub fn wait_for_pid_exit(pid: u32, timeout: Duration) {
    if pid == 0 || pid == std::process::id() {
        return;
    }
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::{CloseHandle, HANDLE};
        use windows::Win32::System::Threading::{
            OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
        };
        struct ProcessHandle(HANDLE);
        impl Drop for ProcessHandle {
            fn drop(&mut self) {
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
        let Ok(raw) = (unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid) }) else {
            return;
        };
        let handle = ProcessHandle(raw);
        let ms = timeout.as_millis().min(u128::from(u32::MAX)) as u32;
        unsafe {
            WaitForSingleObject(handle.0, ms);
        }
    }
    #[cfg(not(windows))]
    {
        unsafe extern "C" {
            fn kill(pid: i32, signal: i32) -> i32;
        }
        let Ok(pid) = i32::try_from(pid) else {
            return;
        };
        let until = std::time::Instant::now() + timeout;
        // SAFETY: signal 0 sends nothing, it only tells whether the process
        // is there.
        while unsafe { kill(pid, 0) } == 0 && std::time::Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// The application the program `exe` is in: `Argus.app` for
/// `Argus.app/Contents/MacOS/argus`.
#[cfg(target_os = "macos")]
pub fn application(exe: &std::path::Path) -> Option<&std::path::Path> {
    exe.ancestors()
        .nth(3)
        .filter(|app| app.extension().is_some_and(|extension| extension == "app"))
}

/// What starts `exe` again with `args`.
fn command(exe: &std::path::Path, args: &[String], hidden: bool) -> std::process::Command {
    // On macOS a program another one starts stays behind the windows of the
    // others. Opened by the system, the application comes to the front.
    #[cfg(target_os = "macos")]
    if let Some(app) = application(exe) {
        let mut open = std::process::Command::new("/usr/bin/open");
        open.arg(if hidden { "-gn" } else { "-n" })
            .arg(app)
            .arg("--args")
            .args(args);
        return open;
    }
    let _ = hidden;
    let mut command = std::process::Command::new(exe);
    command.args(args);
    command
}

/// What starts `exe` as the instance after this one, with `extra` besides
/// the arguments every restart has.
fn next(app: &Host, exe: &std::path::Path, extra: &[&str]) -> std::process::Command {
    let (test, identifier) = match LAUNCH_IDENTITY.get() {
        Some(id) => (id.test, id.identifier.as_str()),
        None => (false, app.config().identifier.as_str()),
    };
    let hidden = app
        .get_window("main")
        .is_some_and(|w| !w.is_visible().unwrap_or(false));
    let mut args = restart_args(
        test,
        identifier,
        &crate::default_identifier(),
        hidden,
        std::process::id(),
    );
    args.extend(extra.iter().map(|arg| (*arg).to_owned()));
    let mut command = command(exe, &args, hidden);
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    command
}

/// Has the system open what has taken the place of the running application,
/// with `extra` among its arguments, and waits until it says it has. The new
/// instance waits for this one to exit.
#[cfg(target_os = "macos")]
pub fn open_replaced(app: &Host, extra: &[&str]) -> std::io::Result<()> {
    let status = next(app, &std::env::current_exe()?, extra).status()?;
    if status.success() {
        Ok(())
    } else {
        Err(std::io::Error::other(format!("open: {status}")))
    }
}

/// Spawns the replacement Argus process with the current privilege level and
/// requests a clean shutdown (`app.exit(0)`) once the child starts.
pub fn relaunch(app: &Host) -> std::io::Result<()> {
    let exe = std::env::current_exe().inspect_err(|error| {
        argus_core::diagnostics::warn(
            "resolve executable for restart",
            argus_core::diagnostics::io(error),
        );
    })?;
    next(app, &exe, &[])
        .spawn()
        .map(|_| ())
        .inspect_err(|error| {
            argus_core::diagnostics::warn(
                "spawn restarted process",
                argus_core::diagnostics::io(error),
            );
        })?;
    app.exit(0);
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::{
        AFTER_EXIT_ARG, has_after_exit, parse_after_exit, restart_args, wait_for_pid_exit,
    };

    #[test]
    fn restart_args_keep_only_identity_visibility_and_predecessor_pid() {
        assert_eq!(
            restart_args(
                false,
                "dev.argus.taskmanager",
                "dev.argus.taskmanager",
                false,
                4242
            ),
            vec![AFTER_EXIT_ARG, "4242"]
        );
        assert_eq!(
            restart_args(
                false,
                "dev.argus.taskmanager.custom",
                "dev.argus.taskmanager",
                true,
                99
            ),
            vec![
                "--identifier",
                "dev.argus.taskmanager.custom",
                "--hidden",
                AFTER_EXIT_ARG,
                "99"
            ]
        );
        assert_eq!(
            restart_args(
                true,
                "dev.argus.taskmanager.test.transfer",
                "dev.argus.taskmanager",
                false,
                1234
            ),
            vec![
                "--test",
                "--identifier",
                "dev.argus.taskmanager.test.transfer",
                AFTER_EXIT_ARG,
                "1234"
            ]
        );
    }

    #[test]
    fn parse_after_exit_reads_valid_pid_and_ignores_missing_or_malformed_values() {
        let vec_str = |items: &[&str]| items.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        assert_eq!(
            parse_after_exit(&vec_str(&["argus.exe", "--after-exit", "7890"])),
            Some(7890)
        );
        assert!(has_after_exit(&vec_str(&[
            "argus.exe",
            "--after-exit",
            "7890"
        ])));
        for invalid in [
            &["argus.exe"][..],
            &["argus.exe", "--after-exit"][..],
            &["argus.exe", "--after-exit", "0"][..],
            &["argus.exe", "--after-exit", "abc"][..],
        ] {
            assert_eq!(parse_after_exit(&vec_str(invalid)), None);
        }
    }

    #[test]
    fn wait_for_pid_exit_returns_immediately_for_exited_or_own_pid() {
        let start = Instant::now();
        wait_for_pid_exit(0, Duration::from_secs(5));
        wait_for_pid_exit(std::process::id(), Duration::from_secs(5));
        wait_for_pid_exit(u32::MAX, Duration::from_secs(5));
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn an_application_is_opened_and_a_plain_executable_started() {
        let args = ["--after-exit".to_owned(), "42".to_owned()];
        let told = |exe: &str, hidden| {
            let command = super::command(std::path::Path::new(exe), &args, hidden);
            std::iter::once(command.get_program())
                .chain(command.get_args())
                .map(|part| part.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join(" ")
        };
        let app = "/Applications/Argus.app/Contents/MacOS/argus";
        assert_eq!(
            told(app, false),
            "/usr/bin/open -n /Applications/Argus.app --args --after-exit 42"
        );
        assert_eq!(
            told(app, true),
            "/usr/bin/open -gn /Applications/Argus.app --args --after-exit 42"
        );
        assert_eq!(
            told("/src/argus/target/release/argus", false),
            "/src/argus/target/release/argus --after-exit 42"
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn a_running_predecessor_is_waited_for_until_it_ends_or_time_is_up() {
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("0.5")
            .spawn()
            .unwrap();
        let pid = child.id();
        let start = Instant::now();
        wait_for_pid_exit(pid, Duration::from_millis(100));
        let given_up = start.elapsed();
        // A process that ended stays listed until its parent has asked.
        let parent = std::thread::spawn(move || child.wait().unwrap());
        wait_for_pid_exit(pid, Duration::from_secs(20));
        let ended = start.elapsed();
        assert!(parent.join().unwrap().success());
        assert!((100..400).contains(&given_up.as_millis()), "{given_up:?}");
        assert!((450..5000).contains(&ended.as_millis()), "{ended:?}");
    }
}
