//! Process inspection on macOS, read in the calling program itself: the
//! kernel names what a descriptor stands for without opening it, so nothing
//! of the process is touched.
//!
//! A name on a share that no longer answers can wait forever. The reading
//! runs on a thread of its own, and what it has found by the deadline is the
//! answer, marked incomplete.

use std::{
    ffi::c_int,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::mpsc,
    time::{Duration, Instant},
};

use super::{ACCESS, Entry, Kind, MAX_ENTRIES, Report, Request, ThreadState};
use crate::{
    actions::ActionError,
    mac_files::{
        Descriptor, Opened, PROX_FDTYPE_VNODE, descriptor_info, descriptors, list, mapped_files,
        open_vnode, process_info,
    },
    mac_proc::process_identity,
};

const DEADLINE: Duration = Duration::from_secs(5);

/// The threads of a process by the number the system's own tools give them
/// (in the kernel's headers but not the SDK's), and one of them by it.
const PROC_PIDLISTTHREADIDS: c_int = 28;
const PROC_PIDTHREADID64INFO: c_int = 15;

const PROC_PIDFDSOCKETINFO: c_int = 3;
const PROC_PIDFDPSEMINFO: c_int = 4;
const PROC_PIDFDPSHMINFO: c_int = 5;
const PROC_PIDFDPIPEINFO: c_int = 6;

/// `struct socket_fdinfo`, read by offset: most of it is of no interest.
type Socket = [u64; 99];
const SOCKET_FAMILY: usize = 184;
const SOCKET_KIND: usize = 256;
const SOCKET_DETAILS: usize = 264;
/// What the details are of: `SOCKINFO_IN`, `SOCKINFO_TCP`, `SOCKINFO_UN` and
/// `SOCKINFO_KERN_CTL`.
const KIND_IN: u32 = 1;
const KIND_TCP: u32 = 2;
const KIND_UNIX: u32 = 3;
const KIND_KERNEL_CONTROL: u32 = 6;
/// Of `struct in_sockinfo`: the ports, the version and the addresses.
const REMOTE_PORT: usize = SOCKET_DETAILS;
const LOCAL_PORT: usize = SOCKET_DETAILS + 4;
const VERSION: usize = SOCKET_DETAILS + 24;
const REMOTE_ADDRESS: usize = SOCKET_DETAILS + 32;
const LOCAL_ADDRESS: usize = SOCKET_DETAILS + 48;
const VERSION_4: u8 = 1;
/// Of `struct un_sockinfo`: the socket's own address and its peer's, each a
/// `struct sockaddr_un` with the path after two bytes.
const UNIX_OWN: usize = SOCKET_DETAILS + 16;
const UNIX_PEER: usize = SOCKET_DETAILS + 271;
const UNIX_PATH: usize = 104;
const CONTROL_NAME: usize = SOCKET_DETAILS + 24;

/// `struct pshm_fdinfo`, `struct psem_fdinfo` and `struct pipe_fdinfo`: how
/// the descriptor was opened comes first in each.
type SharedMemory = [u64; 149];
const SHARED_MEMORY_NAME: usize = 168;
type Semaphore = [u64; 148];
const SEMAPHORE_NAME: usize = 160;
type Pipe = [u64; 23];
const NAME: usize = 1024;

/// `struct proc_threadinfo`.
#[repr(C)]
#[derive(Clone, Copy)]
struct Thread {
    user_ns: u64,
    system_ns: u64,
    usage: i32,
    policy: i32,
    state: i32,
    flags: i32,
    sleep: i32,
    /// The priority it runs at, after what the system adds or takes away.
    priority: i32,
    base_priority: i32,
    max_priority: i32,
    name: [u8; 64],
}

/// What a reading thread sends: an entry, or that one could not be read.
enum Event {
    Entry(Entry),
    Partial,
}

pub fn query(request: Request) -> Report {
    let mut report = Report {
        request,
        ..Default::default()
    };
    if let Err(error) = read(request, &mut report) {
        report.error = Some(error);
        report.incomplete = true;
    }
    report
}

fn read(request: Request, report: &mut Report) -> Result<(), ActionError> {
    confirm(request)?;
    let deadline = Instant::now() + DEADLINE;
    let (events, received) = mpsc::channel();
    let reading = std::thread::Builder::new()
        .name("inspection".into())
        .spawn(move || scan(request, &events))
        .map_err(|_| ActionError::Failed)?;
    loop {
        match received.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(Event::Entry(entry)) if report.entries.len() < MAX_ENTRIES => {
                report.entries.push(entry);
            }
            Ok(Event::Entry(_)) => {
                report.incomplete = true;
                break;
            }
            Ok(Event::Partial) => report.incomplete = true,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                report.incomplete = true;
                break;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                let scanned = reading.join().map_err(|_| ActionError::Failed)?;
                if scanned.is_err() {
                    // One that ended meanwhile did not refuse.
                    confirm(request)?;
                }
                scanned?;
                break;
            }
        }
    }
    // What was read belongs to this process only while it still runs: its
    // number may have gone to another one.
    confirm(request).inspect_err(|_| report.entries.clear())
}

/// Whether the process asked about is the one now running under its number.
fn confirm(request: Request) -> Result<(), ActionError> {
    process_identity(request.pid)
        .filter(|process| process.birth_ms == request.create_time.raw())
        .map(|_| ())
        .ok_or(ActionError::NotFound)
}

fn scan(request: Request, events: &mpsc::Sender<Event>) -> Result<(), ActionError> {
    let pid = request.pid;
    // Nobody waits for the rest once the other end is gone.
    let send = |entry| events.send(Event::Entry(entry)).is_ok();
    match request.kind {
        Kind::Handles => {
            for descriptor in descriptors(pid).ok_or(ActionError::AccessDenied)? {
                if !send(describe(pid, descriptor)) {
                    break;
                }
            }
        }
        Kind::Files => {
            let files = descriptors(pid)
                .ok_or(ActionError::AccessDenied)?
                .into_iter()
                .filter(|descriptor| descriptor.kind == PROX_FDTYPE_VNODE);
            for descriptor in files {
                // Closed since it was listed.
                let Some(open) = open_vnode(pid, descriptor) else {
                    continue;
                };
                if !send(Entry::File {
                    value: descriptor.number as u64,
                    path: open.vnode.path().map(|path| path.display().to_string()),
                    access: Some(open.opened.flags & ACCESS),
                }) {
                    break;
                }
            }
        }
        Kind::Modules => {
            // Every program maps itself: none means the kernel refused.
            let files = mapped_files(pid);
            if files.is_empty() {
                return Err(ActionError::AccessDenied);
            }
            for file in files {
                if !send(Entry::Module {
                    base: file.address,
                    size: Some(file.size),
                    path: file.vnode.path().map(|path| path.display().to_string()),
                }) {
                    break;
                }
            }
        }
        Kind::Threads => {
            let threads: Vec<u64> =
                list(pid, PROC_PIDLISTTHREADIDS).ok_or(ActionError::AccessDenied)?;
            let mut read = 0;
            for &id in &threads {
                // Ended since it was listed.
                let Some(thread) = process_info::<Thread>(pid, PROC_PIDTHREADID64INFO, id) else {
                    continue;
                };
                read += 1;
                if !send(Entry::MacThread {
                    id,
                    name: text(&thread.name),
                    priority: thread.priority,
                    state: ThreadState::of(thread.state),
                    cpu_ms: thread.user_ns.saturating_add(thread.system_ns) / 1_000_000,
                }) {
                    break;
                }
            }
            if read == 0 {
                let _ = events.send(Event::Partial);
            }
        }
    }
    Ok(())
}

/// A descriptor with what it stands for, as far as the kernel tells.
fn describe(pid: u32, descriptor: Descriptor) -> Entry {
    let (object, name, flags) = match descriptor.kind {
        1 => match open_vnode(pid, descriptor) {
            Some(open) => (
                file_type(open.vnode.mode),
                open.vnode.path().map(|path| path.display().to_string()),
                open.opened.flags,
            ),
            None => ("file", None, 0),
        },
        2 => match descriptor_info::<Socket>(pid, descriptor, PROC_PIDFDSOCKETINFO) {
            Some(socket) => {
                let socket = bytes(&socket);
                let (object, name) = socket_name(socket);
                (object, name, opened(socket))
            }
            None => ("socket", None, 0),
        },
        3 => match descriptor_info::<SharedMemory>(pid, descriptor, PROC_PIDFDPSHMINFO) {
            Some(memory) => {
                let memory = bytes(&memory);
                let name = &memory[SHARED_MEMORY_NAME..SHARED_MEMORY_NAME + NAME];
                ("sharedMemory", text(name), opened(memory))
            }
            None => ("sharedMemory", None, 0),
        },
        4 => match descriptor_info::<Semaphore>(pid, descriptor, PROC_PIDFDPSEMINFO) {
            Some(semaphore) => {
                let semaphore = bytes(&semaphore);
                let name = &semaphore[SEMAPHORE_NAME..SEMAPHORE_NAME + NAME];
                ("semaphore", text(name), opened(semaphore))
            }
            None => ("semaphore", None, 0),
        },
        // No more than how it was opened: a pipe has no name.
        6 => (
            "pipe",
            None,
            descriptor_info::<Pipe>(pid, descriptor, PROC_PIDFDPIPEINFO)
                .map_or(0, |pipe| opened(bytes(&pipe))),
        ),
        5 => ("kqueue", None, 0),
        7 => ("FSEvents", None, 0),
        9 => ("Network policy", None, 0),
        10 => ("Channel", None, 0),
        11 => ("Nexus", None, 0),
        _ => ("other", None, 0),
    };
    Entry::Handle {
        value: descriptor.number as u64,
        object_type: Some(object.into()),
        name,
        access: flags & ACCESS,
    }
}

/// The type in a file's mode (`S_IFMT`).
fn file_type(mode: u16) -> &'static str {
    match mode & 0o170_000 {
        0o040_000 => "folder",
        0o020_000 | 0o060_000 => "device",
        0o010_000 => "pipe",
        _ => "file",
    }
}

/// The type and the ends of a connection, the local one first, or the path
/// of a Unix socket.
fn socket_name(socket: &[u8]) -> (&'static str, Option<String>) {
    let word = |at: usize| u32::from_ne_bytes(socket[at..at + 4].try_into().expect("4 bytes"));
    match word(SOCKET_KIND) {
        kind @ (KIND_IN | KIND_TCP) => {
            let end = |port: usize, address: usize| {
                // In network order, in the low half of an `int`.
                let port = u16::from_be(word(port) as u16);
                let octets: [u8; 16] = socket[address..address + 16].try_into().expect("16 bytes");
                let address = if socket[VERSION] & VERSION_4 != 0 {
                    let [.., a, b, c, d] = octets;
                    IpAddr::V4(Ipv4Addr::new(a, b, c, d))
                } else {
                    IpAddr::V6(Ipv6Addr::from(octets))
                };
                match (address.is_unspecified(), port) {
                    (true, 0) => None,
                    (true, port) => Some(format!("*:{port}")),
                    (false, port) => Some(SocketAddr::new(address, port).to_string()),
                }
            };
            let (local, remote) = (
                end(LOCAL_PORT, LOCAL_ADDRESS),
                end(REMOTE_PORT, REMOTE_ADDRESS),
            );
            let name = match (local, remote) {
                (Some(local), Some(remote)) => Some(format!("{local} → {remote}")),
                (local, remote) => local.or(remote),
            };
            (if kind == KIND_TCP { "TCP" } else { "UDP" }, name)
        }
        KIND_UNIX => {
            let path = |at: usize| text(&socket[at + 2..at + 2 + UNIX_PATH]);
            let name = path(UNIX_OWN).or_else(|| path(UNIX_PEER).map(|peer| format!("→ {peer}")));
            ("Unix", name)
        }
        KIND_KERNEL_CONTROL => ("socket", text(&socket[CONTROL_NAME..CONTROL_NAME + 96])),
        // A connected pair made by the process, or a raw socket.
        _ => (
            if word(SOCKET_FAMILY) == 1 {
                "Unix"
            } else {
                "socket"
            },
            None,
        ),
    }
}

fn bytes<const N: usize>(words: &[u64; N]) -> &[u8] {
    unsafe { std::slice::from_raw_parts(words.as_ptr().cast(), size_of_val(words)) }
}

/// How the descriptor behind one of these answers was opened.
fn opened(answer: &[u8]) -> u32 {
    const AT: usize = std::mem::offset_of!(Opened, flags);
    u32::from_ne_bytes(answer[AT..AT + 4].try_into().expect("4 bytes"))
}

/// Text up to the first zero byte; none where there is none.
fn text(bytes: &[u8]) -> Option<String> {
    let end = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
    (end > 0).then(|| String::from_utf8_lossy(&bytes[..end]).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{TcpListener, TcpStream};
    use std::os::unix::net::UnixListener;

    fn ask(pid: u32, kind: Kind) -> Report {
        let create_time =
            crate::ProcessBirthMs(process_identity(pid).map_or(-1, |process| process.birth_ms));
        query(Request {
            pid,
            create_time,
            kind,
        })
    }

    fn ours(kind: Kind) -> Vec<Entry> {
        let report = ask(std::process::id(), kind);
        assert_eq!(report.error, None);
        report.entries
    }

    #[test]
    fn the_structs_match_the_sdk_layouts() {
        assert_eq!(size_of::<Thread>(), 112);
        assert_eq!(std::mem::offset_of!(Thread, name), 48);
        assert_eq!(size_of::<Socket>(), 792);
        assert_eq!(size_of::<SharedMemory>(), 1192);
        assert_eq!(size_of::<Semaphore>(), 1184);
        assert_eq!(size_of::<Pipe>(), 184);
        assert_eq!(std::mem::offset_of!(Opened, flags), 0);
    }

    #[test]
    fn descriptors_tell_files_connections_and_sockets_apart() {
        let folder = std::env::temp_dir().join(format!("argus-inspect-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let folder = folder.canonicalize().unwrap();
        let path = folder.join("held.txt");
        let _file = std::fs::File::create(&path).unwrap();
        let _folder = std::fs::File::open(&folder).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let v6 = TcpListener::bind("[::]:0").unwrap();
        let socket = folder.join("s");
        let _unix = UnixListener::bind(&socket).unwrap();
        let _pipe = std::io::pipe().unwrap();

        let entries = ours(Kind::Handles);
        let has = |object: &str, name: Option<&str>, access: u32| {
            entries.iter().any(|entry| {
                matches!(entry, Entry::Handle { object_type, name: found, access: opened, .. }
                    if object_type.as_deref() == Some(object)
                        && found.as_deref() == name
                        && *opened == access)
            })
        };
        assert!(has("file", path.to_str(), super::super::WRITE));
        assert!(has("folder", folder.to_str(), super::super::READ));
        assert!(has("pipe", None, super::super::READ));
        assert!(has("pipe", None, super::super::WRITE));
        assert!(has("Unix", socket.to_str(), ACCESS));
        let (from, to) = (client.local_addr().unwrap(), client.peer_addr().unwrap());
        assert!(has("TCP", Some(&to.to_string()), ACCESS));
        assert!(has("TCP", Some(&format!("{from} → {to}")), ACCESS));
        let any = format!("*:{}", v6.local_addr().unwrap().port());
        assert!(has("TCP", Some(&any), ACCESS));

        assert!(ours(Kind::Files).iter().any(|entry| {
            matches!(entry, Entry::File { path: found, access, .. }
                if found.as_deref() == path.to_str() && *access == Some(super::super::WRITE))
        }));
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn threads_carry_their_names_and_the_program_is_mapped() {
        let (stop, wait) = mpsc::channel::<()>();
        let thread = std::thread::Builder::new()
            .name("inspected".into())
            .spawn(move || wait.recv())
            .unwrap();
        // The name is set by the thread itself, once it runs.
        let found = (0..50).any(|_| {
            std::thread::sleep(Duration::from_millis(10));
            ours(Kind::Threads).iter().any(|entry| {
                matches!(entry, Entry::MacThread { name, id, .. }
                    if name.as_deref() == Some("inspected") && *id > 0)
            })
        });
        drop(stop);
        let _ = thread.join();
        assert!(found);

        let program = std::env::current_exe().unwrap().canonicalize().unwrap();
        assert!(ours(Kind::Modules).iter().any(|entry| {
            matches!(entry, Entry::Module { path, size: Some(size), .. }
                if path.as_deref() == program.to_str() && *size > 0)
        }));
    }

    #[test]
    fn another_accounts_process_is_refused_and_a_reused_number_is_not_read() {
        for kind in Kind::ALL {
            let report = ask(1, kind);
            assert_eq!(report.error, Some(ActionError::AccessDenied), "{kind:?}");
            assert!(report.entries.is_empty() && report.incomplete);
        }
        let stale = query(Request {
            pid: std::process::id(),
            create_time: crate::ProcessBirthMs(1),
            kind: Kind::Threads,
        });
        assert_eq!(stale.error, Some(ActionError::NotFound));
        assert!(stale.entries.is_empty());
    }
}
