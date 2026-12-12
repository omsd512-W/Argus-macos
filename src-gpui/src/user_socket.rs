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
//! One client at a time: a second one waits while the first is answered.

use std::ffi::{c_int, c_void};
use std::io::{ErrorKind, Read, Write};
use std::os::fd::AsRawFd;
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
    crate::native_runtime::Paths::new(identifier.to_owned())
        .app_local_data_dir()
        .ok()
        .and_then(|folder| {
            folder
                .join("ai-access.sock")
                .into_os_string()
                .into_string()
                .ok()
        })
        .ok_or(ABSENT)
}

/// The listening end.
pub struct Listener {
    socket: UnixListener,
    path: PathBuf,
    /// The file's device and index, to remove only this socket's.
    file: Option<(u64, u64)>,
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
        let path = PathBuf::from(name);
        if let Some(folder) = path.parent() {
            std::fs::create_dir_all(folder).map_err(|e| code(&e))?;
        }
        match UnixStream::connect(&path) {
            Ok(_) => return Err(TAKEN),
            // Left by an instance that ended without removing it.
            Err(e) if e.kind() == ErrorKind::ConnectionRefused => {
                std::fs::remove_file(&path).map_err(|e| code(&e))?;
            }
            Err(_) => {}
        }
        let socket = UnixListener::bind(&path).map_err(|e| match e.raw_os_error() {
            Some(_) => code(&e),
            // Longer than a socket's address holds (`ENAMETOOLONG`).
            None => 63,
        })?;
        let file = std::fs::metadata(&path)
            .map(|file| (file.dev(), file.ino()))
            .ok();
        let (stop, stopped) = UnixStream::pair().map_err(|e| code(&e))?;
        let listener = Self {
            socket,
            path,
            file,
            stop: Arc::new(stop),
            stopped,
        };
        std::fs::set_permissions(&listener.path, std::fs::Permissions::from_mode(0o600))
            .and_then(|()| listener.socket.set_nonblocking(true))
            .map_err(|e| code(&e))?;
        Ok(listener)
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
            match wait(&self.socket, READABLE, Some(&self.stopped), None) {
                Ok(()) => {}
                Err(STOPPED) => return Ok(()),
                Err(code) => return Err(code),
            }
            match self.socket.accept() {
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

impl Drop for Listener {
    fn drop(&mut self) {
        let there = std::fs::metadata(&self.path).map(|file| (file.dev(), file.ino()));
        if self.file.is_some() && there.ok() == self.file {
            let _ = std::fs::remove_file(&self.path);
        }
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
fn own_peer(stream: &UnixStream) -> Result<()> {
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
        // A socket whose process ended keeps its file.
        drop(UnixListener::bind(&name).unwrap());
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
