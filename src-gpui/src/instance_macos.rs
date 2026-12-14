//! One live instance per identifier on macOS.
//!
//! The platform's LaunchServices only forwards a second launch of a bundled
//! application; a plain executable launched from a terminal starts a second
//! process. A Unix domain socket in the data folder gives that case the same
//! behavior: the second launch hands its arguments to the first and ends, and
//! the first brings its main window forward unless the second was started
//! hidden.
//!
//! The socket is claimed, protected and removed as that of AI access is
//! (`user_socket`): the same path whatever started the process, for the user
//! alone, and one left by an instance that ended is taken over.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use crate::native_runtime::Host;
use crate::user_socket::{Claim, Claimed, claim, own_peer, path_of};

/// How long a launch may take to say what it was given: it says so at once.
/// The others wait meanwhile, and one that says nothing is no launch.
const PATIENCE: Duration = Duration::from_secs(1);
/// More than any launch has to say.
const LONGEST: u64 = 1 << 20;

/// The listening socket, whose file goes with it.
pub struct Owner(Claim);

/// The one this process has while it runs. AppKit ends the process without
/// returning to whoever held it otherwise, and its file would stay behind.
static OWNED: Mutex<Option<Owner>> = Mutex::new(None);

const FILE: &str = "instance.sock";

/// Becomes the one live instance, or hands `args` to the running one.
/// `Ok(None)` means another instance is running and this one should exit.
pub fn acquire(identifier: &str, args: &[String]) -> std::io::Result<Option<Owner>> {
    let path = path_of(identifier, FILE).ok_or(std::io::ErrorKind::NotFound)?;
    match claim(&path)? {
        Claimed::Taken(mut stream) => {
            // Only the user's own process is told what this one was given.
            if own_peer(&stream).is_ok()
                && let Ok(payload) = serde_json::to_vec(args)
            {
                let _ = stream.write_all(&payload);
                let _ = stream.write_all(b"\n");
                let _ = stream.flush();
            }
            Ok(None)
        }
        Claimed::Ours(claim) => Ok(Some(Owner(claim))),
    }
}

/// Whether an instance of `identifier` is running, asked without a word: the
/// instance takes an empty handoff for no launch.
pub fn running(identifier: &str) -> bool {
    path_of(identifier, FILE).is_some_and(|path| UnixStream::connect(path).is_ok())
}

/// Starts accepting launch handoffs, until `shutdown`. `show_main` reaches the
/// interface through the host's event queue, so this may run on its own
/// thread.
pub fn start(owner: Owner, host: Host) {
    let listener = owner.0.socket.try_clone();
    *OWNED.lock().unwrap_or_else(PoisonError::into_inner) = Some(owner);
    let Ok(listener) = listener else {
        return;
    };
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            if own_peer(&stream).is_err() {
                continue;
            }
            if handed_off(stream, PATIENCE)
                .is_some_and(|args| args.iter().all(|arg| arg != "--hidden"))
            {
                crate::shell::show_main(&host);
            }
        }
    });
}

/// Makes way for the next instance, once this one has written everything.
pub fn shutdown() {
    drop(OWNED.lock().unwrap_or_else(PoisonError::into_inner).take());
}

/// The arguments a second launch was given, or `None` where the other end
/// was no launch. One whose arguments cannot be read was given none.
fn handed_off(stream: UnixStream, patience: Duration) -> Option<Vec<String>> {
    // Without a limit, one that never ends would keep all others out. It is
    // refused where the other end has hung up, as a launch does at once:
    // reading what it said waits for nothing then.
    let _ = stream.set_read_timeout(Some(patience));
    let mut payload = String::new();
    stream.take(LONGEST).read_to_string(&mut payload).ok()?;
    (!payload.is_empty()).then(|| serde_json::from_str(payload.trim()).unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_connection_that_says_nothing_keeps_no_launch_waiting() {
        let patience = Duration::from_millis(50);
        let (silent, end) = UnixStream::pair().unwrap();
        assert_eq!(handed_off(end, patience), None);
        drop(silent);
        // Asked whether an instance runs: connected and gone.
        let (asked, end) = UnixStream::pair().unwrap();
        drop(asked);
        assert_eq!(handed_off(end, patience), None);
        let (mut launch, end) = UnixStream::pair().unwrap();
        launch.write_all(b"[\"argus\",\"--hidden\"]\n").unwrap();
        drop(launch);
        assert_eq!(
            handed_off(end, patience),
            Some(vec!["argus".to_owned(), "--hidden".to_owned()])
        );
    }

    #[test]
    fn a_second_acquire_hands_off_to_the_first() {
        let identifier = format!("dev.argus.taskmanager.test.instance.{}", std::process::id());
        let owner = acquire(&identifier, &[]).unwrap().expect("first instance");
        assert!(
            acquire(&identifier, &["--hidden".into()])
                .unwrap()
                .is_none()
        );
        assert!(running(&identifier));
        let path = path_of(&identifier, FILE).unwrap();
        let mode = std::os::unix::fs::MetadataExt::mode(&std::fs::metadata(&path).unwrap());
        assert_eq!(mode & 0o777, 0o600);
        drop(owner);
        assert!(!running(&identifier));
        let next = acquire(&identifier, &[]).unwrap().expect("next instance");
        // One that ended late leaves the socket of the next alone.
        std::fs::remove_file(&path).unwrap();
        let last = acquire(&identifier, &[]).unwrap().expect("last instance");
        drop(next);
        assert!(running(&identifier));
        drop(last);
        assert!(!path.exists());
        let _ = std::fs::remove_dir(path.parent().unwrap());
    }

    #[test]
    fn of_many_that_start_together_one_becomes_the_instance() {
        let identifier = format!("dev.argus.taskmanager.test.race.{}", std::process::id());
        // Left behind, so that each finds one to take over.
        let path = path_of(&identifier, FILE).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        drop(std::os::unix::net::UnixListener::bind(&path).unwrap());
        let started: Vec<_> = (0..8)
            .map(|_| {
                let identifier = identifier.clone();
                std::thread::spawn(move || acquire(&identifier, &[]).unwrap())
            })
            .collect();
        let owners: Vec<_> = started
            .into_iter()
            .filter_map(|thread| thread.join().unwrap())
            .collect();
        assert_eq!(owners.len(), 1);
        drop(owners);
        let _ = std::fs::remove_dir(path.parent().unwrap());
    }
}
