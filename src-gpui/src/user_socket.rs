//! The socket the user's own programs ask a running Argus over on macOS: AI
//! access, where `argus --mcp` asks the instance. It stands where Windows has
//! `argus_service::user_pipe`, with the same calls, frames (a 32-bit
//! little-endian length, then the bytes) and one request and one reply per
//! connection.
//!
//! The socket lies in the application's data folder, which no other user may
//! enter, and takes the owner alone. Either end also asks the kernel whose
//! process the other is and hangs up on anyone else's. A sandboxed program
//! cannot connect: its sandbox keeps it from the folder.
//!
//! A socket's address holds 103 bytes. Where the data folder's path leaves too
//! few, the socket lies in the folder the system keeps for each user
//! (`path_of`), which is as private.
//!
//! The socket of the single instance (`instance_macos.rs`) is named, claimed
//! and left here too.
//!
//! One client at a time: a second one waits while the first is answered.

use std::ffi::{c_int, c_void};
use std::io::{ErrorKind, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use argus_core::ProcessBirthMs;

pub type Result<T> = std::result::Result<T, u32>;

/// Nothing listens (`ENOENT`).
pub const ABSENT: u32 = 2;
/// The other end is not the user's own process (`EACCES`).
pub const REFUSED: u32 = 13;
/// What was sent is empty or longer than agreed (`EMSGSIZE`).
const SIZE: u32 = 40;
/// Another process has the name (`EADDRINUSE`).
const TAKEN: u32 = 48;
/// The other end hung up (`ECONNRESET`).
pub const HUNG_UP: u32 = 54;
/// No answer in time (`ETIMEDOUT`).
pub const TIMED_OUT: u32 = 60;
/// `Stopper::stop` was called (`ECANCELED`).
const STOPPED: u32 = 89;

/// How long the listening end waits for the request once a client is
/// connected, and for the client to read the reply.
const EXCHANGE_TIMEOUT: Duration = Duration::from_secs(5);

const READABLE: i16 = 0x1;
const WRITABLE: i16 = 0x4;

#[repr(C)]
struct Poll {
    descriptor: c_int,
    events: i16,
    happened: i16,
}

unsafe extern "C" {
    fn confstr(name: c_int, text: *mut std::ffi::c_char, length: usize) -> usize;
    fn poll(list: *mut Poll, count: u32, milliseconds: c_int) -> c_int;
    fn geteuid() -> u32;
    fn getpeereid(socket: c_int, user: *mut u32, group: *mut u32) -> c_int;
    fn getsockopt(
        socket: c_int,
        level: c_int,
        name: c_int,
        value: *mut c_void,
        length: *mut u32,
    ) -> c_int;
}

fn code(error: &std::io::Error) -> u32 {
    error
        .raw_os_error()
        .and_then(|code| u32::try_from(code).ok())
        .unwrap_or(5)
}

/// The socket's path for an identifier, the same whichever process asks.
pub fn name(identifier: &str) -> Result<String> {
    path_of(identifier, "ai-access.sock")
        .and_then(|path| path.into_os_string().into_string().ok())
        .ok_or(ABSENT)
}

/// The most a socket's address holds (`sun_path`), but for the zero at its end.
const LONGEST_PATH: usize = 103;

/// Where the socket `file` of an identifier lies: in its data folder or, where
/// that makes too long a path, in the user's own folder of the system, under a
/// name that stands for the long one.
pub(crate) fn path_of(identifier: &str, file: &str) -> Option<PathBuf> {
    let path = crate::native_runtime::Paths::new(identifier.to_owned())
        .app_local_data_dir()
        .ok()?
        .join(file);
    if path.as_os_str().len() <= LONGEST_PATH {
        return Some(path);
    }
    // FNV-1a: any build of Argus has to come to the same name, which the
    // hasher of the standard library does not promise.
    let hash = path
        .as_os_str()
        .as_bytes()
        .iter()
        .fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
            (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
        });
    Some(user_folder()?.join(format!("argus-{hash:016x}.sock")))
}

/// The folder in `/var/folders` that macOS keeps for this user alone and,
/// unlike the one for temporary files beside it, does not tidy up. Asked of
/// the system: `TMPDIR` is not the same for every process of the user.
fn user_folder() -> Option<PathBuf> {
    const DARWIN_USER_DIR: c_int = 65536;
    let mut text = [0u8; 1024];
    let length = unsafe { confstr(DARWIN_USER_DIR, text.as_mut_ptr().cast(), text.len()) };
    // With the zero at its end.
    let path = text.get(..length.checked_sub(1)?)?;
    (!path.is_empty()).then(|| PathBuf::from(std::ffi::OsStr::from_bytes(path)))
}

/// A socket this process listens on, whose file goes with it.
pub(crate) struct Claim {
    pub(crate) socket: UnixListener,
    path: PathBuf,
    /// The file's device and index, to remove only this socket's.
    file: Option<(u64, u64)>,
}

/// What became of claiming a socket's name.
pub(crate) enum Claimed {
    Ours(Claim),
    /// Another process listens there, and this is the connection to it.
    Taken(UnixStream),
}

/// Claims the name at `path`, for the user alone, taking over what an
/// instance left that ended without removing it.
pub(crate) fn claim(path: &Path) -> std::io::Result<Claimed> {
    let folder = path.parent().ok_or(ErrorKind::InvalidInput)?;
    std::fs::create_dir_all(folder)?;
    // Two that start together would each take the other's socket for one
    // left behind: one at a time.
    let turn = std::fs::File::open(folder)?;
    let _ = turn.lock();
    match UnixStream::connect(path) {
        Ok(stream) => return Ok(Claimed::Taken(stream)),
        Err(e) if e.kind() == ErrorKind::ConnectionRefused => std::fs::remove_file(path)?,
        Err(_) => {}
    }
    let claim = Claim {
        socket: UnixListener::bind(path)?,
        path: path.to_owned(),
        file: std::fs::metadata(path).map(|f| (f.dev(), f.ino())).ok(),
    };
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    let _ = turn.unlock();
    Ok(Claimed::Ours(claim))
}

impl Drop for Claim {
    fn drop(&mut self) {
        let there = std::fs::metadata(&self.path).map(|file| (file.dev(), file.ino()));
        if self.file.is_some() && there.ok() == self.file {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// The listening end.
pub struct Listener {
    claim: Claim,
    stop: Arc<UnixStream>,
    /// Readable once `stop` is shut down.
    stopped: UnixStream,
}

/// The process asking, as `Listener::serve` gives it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Client {
    pub pid: u32,
    /// When it started, read while it was connected; None when it could not
    /// be. A process list sampled earlier may still show another process
    /// under the same PID.
    pub started: Option<ProcessBirthMs>,
}

/// When the process `pid` started, in the process list's terms.
fn started(pid: u32) -> Option<ProcessBirthMs> {
    argus_core::mac_proc::process_identity(pid).map(|process| process.birth_ms.into())
}

/// Ends `Listener::serve` from another thread.
#[derive(Clone)]
pub struct Stopper(Arc<UnixStream>);

impl Stopper {
    pub fn stop(&self) {
        let _ = self.0.shutdown(std::net::Shutdown::Both);
    }
}

impl Listener {
    /// Claims the name. Fails with the system's error code.
    pub fn open(name: &str) -> Result<Self> {
        let claim = match claim(Path::new(name)) {
            Ok(Claimed::Ours(claim)) => claim,
            Ok(Claimed::Taken(_)) => return Err(TAKEN),
            Err(e) if e.raw_os_error().is_some() => return Err(code(&e)),
            // Longer than a socket's address holds (`ENAMETOOLONG`).
            Err(_) => return Err(63),
        };
        claim.socket.set_nonblocking(true).map_err(|e| code(&e))?;
        let (stop, stopped) = UnixStream::pair().map_err(|e| code(&e))?;
        Ok(Self {
            claim,
            stop: Arc::new(stop),
            stopped,
        })
    }

    pub fn stopper(&self) -> Stopper {
        Stopper(self.stop.clone())
    }

    /// Answers one client at a time until stopped: `answer` is given the
    /// request and the asking process. A client that is refused, sends too
    /// much or too slowly is disconnected unanswered. Fails only when the
    /// socket does.
    pub fn serve(
        &self,
        max_request: usize,
        mut answer: impl FnMut(&[u8], Client) -> Vec<u8>,
    ) -> Result<()> {
        loop {
            match wait(&self.claim.socket, READABLE, Some(&self.stopped), None) {
                Ok(()) => {}
                Err(STOPPED) => return Ok(()),
                Err(code) => return Err(code),
            }
            match self.claim.socket.accept() {
                Ok((stream, _)) => {
                    let _ = self.exchange(stream, max_request, &mut answer);
                }
                // The client closed before it was accepted.
                Err(e)
                    if matches!(
                        e.kind(),
                        ErrorKind::WouldBlock
                            | ErrorKind::Interrupted
                            | ErrorKind::ConnectionAborted
                    ) => {}
                Err(e) => return Err(code(&e)),
            }
        }
    }

    fn exchange(
        &self,
        stream: UnixStream,
        max_request: usize,
        answer: &mut impl FnMut(&[u8], Client) -> Vec<u8>,
    ) -> Result<()> {
        own_peer(&stream)?;
        stream.set_nonblocking(true).map_err(|e| code(&e))?;
        let stop = Some(&self.stopped);
        let pid = peer_pid(&stream)?;
        // Read while the client waits for its answer, before its PID can pass
        // on to another process.
        let client = Client {
            pid,
            started: started(pid),
        };
        let request = read_frame(
            &stream,
            max_request,
            stop,
            Instant::now() + EXCHANGE_TIMEOUT,
        )?;
        let reply = answer(&request, client);
        write_frame(&stream, &reply, stop, Instant::now() + EXCHANGE_TIMEOUT)
    }
}

/// Asks the Argus listening on `name`, waiting up to `wait` while it answers
/// another client and up to `timeout` for the reply. Fails with one of this
/// module's codes or the system's.
pub fn ask(
    name: &str,
    request: &[u8],
    max_reply: usize,
    wait: Duration,
    timeout: Duration,
) -> Result<Vec<u8>> {
    let stream = UnixStream::connect(Path::new(name)).map_err(|e| match e.kind() {
        // The file of an instance that ended without removing it.
        ErrorKind::ConnectionRefused => ABSENT,
        _ => code(&e),
    })?;
    own_peer(&stream)?;
    stream.set_nonblocking(true).map_err(|e| code(&e))?;
    // The system takes the connection while another client is answered.
    let deadline = Instant::now() + wait + timeout;
    write_frame(&stream, request, None, deadline)?;
    read_frame(&stream, max_reply, None, deadline)
}

/// Whether the process at the other end is the user's own.
pub(crate) fn own_peer(stream: &UnixStream) -> Result<()> {
    let (mut user, mut group) = (0, 0);
    if unsafe { getpeereid(stream.as_raw_fd(), &mut user, &mut group) } != 0 {
        return Err(code(&std::io::Error::last_os_error()));
    }
    if user == unsafe { geteuid() } {
        Ok(())
    } else {
        Err(REFUSED)
    }
}

fn peer_pid(stream: &UnixStream) -> Result<u32> {
    const LOCAL: c_int = 0;
    const PEER_PID: c_int = 2;
    let mut pid: c_int = 0;
    let mut length = size_of::<c_int>() as u32;
    let asked = unsafe {
        getsockopt(
            stream.as_raw_fd(),
            LOCAL,
            PEER_PID,
            (&raw mut pid).cast(),
            &mut length,
        )
    };
    if asked != 0 {
        return Err(code(&std::io::Error::last_os_error()));
    }
    u32::try_from(pid).map_err(|_| REFUSED)
}

/// Waits until `socket` can be read or written, `stop` is stopped or the
/// deadline passes.
fn wait(
    socket: &impl AsRawFd,
    events: i16,
    stop: Option<&UnixStream>,
    deadline: Option<Instant>,
) -> Result<()> {
    loop {
        let mut list = [
            Poll {
                descriptor: socket.as_raw_fd(),
                events,
                happened: 0,
            },
            Poll {
                // A negative descriptor is passed over.
                descriptor: stop.map_or(-1, AsRawFd::as_raw_fd),
                events: READABLE,
                happened: 0,
            },
        ];
        let left = match deadline {
            None => -1,
            Some(at) => {
                let left = at.saturating_duration_since(Instant::now());
                // Rounded up: no turn without a wait just before the deadline.
                c_int::try_from(left.as_micros().div_ceil(1000)).unwrap_or(c_int::MAX)
            }
        };
        let ready = unsafe { poll(list.as_mut_ptr(), list.len() as u32, left) };
        if ready < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == ErrorKind::Interrupted {
                continue;
            }
            return Err(code(&error));
        }
        return if list[1].happened != 0 {
            Err(STOPPED)
        } else if ready == 0 {
            Err(TIMED_OUT)
        } else {
            Ok(())
        };
    }
}

/// Reads or writes a whole buffer, `step` a part at a time.
fn transfer(
    stream: &UnixStream,
    length: usize,
    events: i16,
    stop: Option<&UnixStream>,
    deadline: Instant,
    mut step: impl FnMut(usize) -> std::io::Result<usize>,
) -> Result<()> {
    let mut done = 0;
    while done < length {
        match step(done) {
            Ok(0) => return Err(HUNG_UP),
            Ok(count) => done += count,
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                wait(stream, events, stop, Some(deadline))?;
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) if e.kind() == ErrorKind::BrokenPipe => return Err(HUNG_UP),
            Err(e) => return Err(code(&e)),
        }
    }
    Ok(())
}

fn read_exactly(
    stream: &UnixStream,
    data: &mut [u8],
    stop: Option<&UnixStream>,
    deadline: Instant,
) -> Result<()> {
    let mut from = stream;
    transfer(stream, data.len(), READABLE, stop, deadline, |done| {
        from.read(&mut data[done..])
    })
}

fn read_frame(
    stream: &UnixStream,
    limit: usize,
    stop: Option<&UnixStream>,
    deadline: Instant,
) -> Result<Vec<u8>> {
    let mut header = [0; 4];
    read_exactly(stream, &mut header, stop, deadline)?;
    let length = u32::from_le_bytes(header) as usize;
    if length == 0 || length > limit {
        return Err(SIZE);
    }
    let mut data = vec![0; length];
    read_exactly(stream, &mut data, stop, deadline)?;
    Ok(data)
}

fn write_frame(
    stream: &UnixStream,
    data: &[u8],
    stop: Option<&UnixStream>,
    deadline: Instant,
) -> Result<()> {
    let length = u32::try_from(data.len())
        .ok()
        .filter(|length| *length > 0)
        .ok_or(SIZE)?;
    let mut frame = length.to_le_bytes().to_vec();
    frame.extend_from_slice(data);
    let mut to = stream;
    transfer(stream, frame.len(), WRITABLE, stop, deadline, |done| {
        to.write(&frame[done..])
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHORT: Duration = Duration::from_secs(5);

    fn test_name(tag: &str) -> String {
        std::env::temp_dir()
            .join(format!("argus-ai-{tag}-{}.sock", std::process::id()))
            .to_string_lossy()
            .into_owned()
    }

    #[test]
    fn the_owner_is_answered_one_request_per_connection() {
        let name = test_name("answer");
        let listener = Listener::open(&name).unwrap();
        let mode = std::fs::metadata(&name).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let stopper = listener.stopper();
        let server = std::thread::spawn(move || {
            listener.serve(1024, |request, client| {
                // This process, as it started.
                assert_eq!(client.pid, std::process::id());
                assert!(client.started.is_some());
                [b"re: ", request].concat()
            })
        });
        let ask = |request: &[u8]| ask(&name, request, 1024, SHORT, SHORT);
        assert_eq!(ask(b"one").unwrap(), b"re: one");
        // Too long: hung up unanswered, and the next is answered still.
        assert!(ask(&[0; 2048]).is_err());
        assert_eq!(ask(b"two").unwrap(), b"re: two");
        stopper.stop();
        server.join().unwrap().unwrap();
        assert!(!Path::new(&name).exists());
        assert_eq!(ask(b"three"), Err(ABSENT));
    }

    #[test]
    fn a_long_path_gives_way_to_a_short_one_that_is_always_the_same() {
        let short = path_of("dev.argus.taskmanager", "x.sock").unwrap();
        assert!(short.ends_with("dev.argus.taskmanager/x.sock"), "{short:?}");
        let label = "a-very-long-label-".repeat(6);
        let long = |file: &str| path_of(&format!("dev.argus.{label}"), file).unwrap();
        let path = long("x.sock");
        assert!(path.as_os_str().len() <= LONGEST_PATH, "{path:?}");
        assert_eq!(path, long("x.sock"));
        assert_ne!(path, long("y.sock"));
        // A folder of this user's that others may not enter.
        let folder = std::fs::metadata(path.parent().unwrap()).unwrap();
        assert_eq!(folder.uid(), unsafe { geteuid() });
        assert_eq!(folder.permissions().mode() & 0o077 & 0o022, 0);
        drop(Listener::open(path.to_str().unwrap()).unwrap());
    }

    #[test]
    fn long_replies_arrive_whole() {
        let name = test_name("long");
        let listener = Listener::open(&name).unwrap();
        let stopper = listener.stopper();
        let reply: Vec<u8> = (0..4_000_000u32).map(|n| n as u8).collect();
        let sent = reply.clone();
        let server = std::thread::spawn(move || listener.serve(16, |_, _| sent.clone()));
        assert!(ask(&name, b"all", reply.len(), SHORT, SHORT).unwrap() == reply);
        assert_eq!(ask(&name, b"all", reply.len() - 1, SHORT, SHORT), Err(SIZE));
        stopper.stop();
        server.join().unwrap().unwrap();
    }

    #[test]
    fn stopping_does_not_wait_for_a_silent_client() {
        let name = test_name("silent");
        let listener = Listener::open(&name).unwrap();
        let stopper = listener.stopper();
        let server = std::thread::spawn(move || listener.serve(16, |_, _| vec![1]));
        let _silent = UnixStream::connect(&name).unwrap();
        std::thread::sleep(Duration::from_millis(50));
        let since = Instant::now();
        stopper.stop();
        server.join().unwrap().unwrap();
        assert!(since.elapsed() < EXCHANGE_TIMEOUT / 2);
    }

    #[test]
    fn the_name_is_claimed_once_and_a_left_one_is_taken_over() {
        let name = test_name("claim");
        let listener = Listener::open(&name).unwrap();
        assert_eq!(Listener::open(&name).err(), Some(TAKEN));
        drop(listener);
        // A socket whose process ended keeps its file. Closed, it may take a
        // connection for a moment yet: a process that another test starts
        // holds it until its program runs.
        drop(UnixListener::bind(&name).unwrap());
        let closed = (0..200).any(|_| {
            let refused =
                UnixStream::connect(&name).is_err_and(|e| e.kind() == ErrorKind::ConnectionRefused);
            if !refused {
                std::thread::sleep(Duration::from_millis(5));
            }
            refused
        });
        assert!(closed);
        assert_eq!(ask(&name, b"x", 16, SHORT, SHORT), Err(ABSENT));
        drop(Listener::open(&name).unwrap());
        assert!(!Path::new(&name).exists());
    }

    #[test]
    fn an_unanswered_question_ends_in_time() {
        let name = test_name("late");
        let _listener = Listener::open(&name).unwrap();
        let moment = Duration::from_millis(30);
        assert_eq!(ask(&name, b"x", 16, moment, moment), Err(TIMED_OUT));
    }
}
