//! What Argus leaves when it quits: its history up to that moment, with the
//! mark of an orderly end, and neither of its sockets. The program itself
//! runs, hidden, as an instance of its own in a temporary folder.
#![cfg(target_os = "macos")]

use std::{
    io::Write,
    os::unix::{ffi::OsStrExt, net::UnixStream},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

fn now_ms() -> i64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    since.as_millis() as i64
}

fn wait_until(what: &str, limit: Duration, mut done: impl FnMut() -> bool) {
    let until = Instant::now() + limit;
    while !done() {
        assert!(Instant::now() < until, "{what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Where the socket `file` of the data folder `data` lies: there or, where the
/// path is longer than a socket's address, in the user's own folder of the
/// system under a name that stands for it (`user_socket::path_of`).
fn socket(data: &Path, file: &str) -> PathBuf {
    let path = data.join(file);
    if path.as_os_str().len() <= 103 {
        return path;
    }
    let hash = path
        .as_os_str()
        .as_bytes()
        .iter()
        .fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
            (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
        });
    let answer = Command::new("/usr/bin/getconf")
        .arg("DARWIN_USER_DIR")
        .output()
        .unwrap();
    let folder = String::from_utf8(answer.stdout).unwrap();
    Path::new(folder.trim()).join(format!("argus-{hash:016x}.sock"))
}

/// Why and when the recordings in the folder began (1) and ended (2 turned
/// off, 3 quit): the marker packets of the day files (`argus_core::history`).
/// None while there is no folder, or a packet that is being written.
fn marks(history: &Path) -> Option<Vec<(u8, i64)>> {
    let mut days: Vec<_> = std::fs::read_dir(history)
        .ok()?
        .filter_map(|entry| Some(entry.ok()?.path()))
        .filter(|path| path.extension().is_some_and(|kind| kind == "hist"))
        .collect();
    days.sort();
    let mut marks = Vec::new();
    for day in days {
        let bytes = std::fs::read(day).ok()?;
        let (&version, mut rest) = bytes.strip_prefix(b"ARGH")?.split_first()?;
        while !rest.is_empty() {
            let (marker, packet, tail) = match version {
                3 => {
                    let (head, tail) = rest.split_first_chunk::<5>()?;
                    let length = u32::from_le_bytes(head[1..].try_into().ok()?) as usize;
                    let (packet, tail) = tail.split_at_checked(length)?;
                    (head[0] == 5, packet, tail)
                }
                5 => {
                    let (&head, mut data) = rest.split_first()?;
                    let tag = head >> 4;
                    let mut length = usize::from(head & 15);
                    if length == 15 {
                        // A v5 day is at most 128 MiB, so four varint bytes suffice.
                        for shift in [0, 7, 14, 21] {
                            let (&part, more) = data.split_first()?;
                            data = more;
                            length += usize::from(part & 127) << shift;
                            if part & 128 == 0 {
                                break;
                            }
                            if shift == 21 {
                                return None;
                            }
                        }
                    }
                    let (packet, tail) = data.split_at_checked(length)?;
                    let crc_len = if tag == 15 { 2 } else { 4 };
                    (tag == 4, packet, tail.get(crc_len..)?)
                }
                _ => return None,
            };
            if marker {
                let at = i64::from_le_bytes(packet.get(1..9)?.try_into().ok()?);
                marks.push((packet[0], at));
            }
            rest = tail;
        }
    }
    Some(marks)
}

struct Instance(Child);

impl Instance {
    fn start(root: &Path, identifier: &str) -> Self {
        let child = Command::new(env!("CARGO_BIN_EXE_argus"))
            .args(["--test", "--hidden", "--control-stdin"])
            .args(["--identifier", identifier])
            .env("ARGUS_TEST_HISTORY", "1")
            .env("ARGUS_TEST_DATA_ROOT", root)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        Self(child)
    }

    /// Quits as the menu does, and answers when it was asked to.
    fn quit(mut self) -> i64 {
        let asked = now_ms();
        let mut input = self.0.stdin.take().unwrap();
        input.write_all(b"{\"exit\":true}\n").unwrap();
        wait_until("still running", Duration::from_secs(20), || {
            self.0.try_wait().unwrap().is_some()
        });
        assert!(self.0.wait().unwrap().success());
        asked
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Runs an instance with its data under `root` for as long as each of
/// `sessions` says, in seconds.
fn quits(root: &Path, in_data_folder: bool, compression: bool, sessions: &[u64]) {
    let identifier = format!("dev.argus.taskmanager.test.quit-{}", std::process::id());
    let settings = root.join("APPDATA").join(&identifier);
    let data = root.join("LOCALAPPDATA").join(&identifier);
    let history = data.join("history");
    std::fs::create_dir_all(&settings).unwrap();
    std::fs::write(
        settings.join("settings.json"),
        serde_json::json!({"onboarding":99,"updateCheck":false,"hotkeyEnabled":false,"trayInterval":1000,"history":true,"historyCompression":compression,"aiAccess":true}).to_string(),
    )
    .unwrap();
    let sockets = ["instance.sock", "ai-access.sock"].map(|file| socket(&data, file));
    for socket in &sockets {
        assert_eq!(socket.starts_with(&data), in_data_folder, "{socket:?}");
    }
    for (i, seconds) in sessions.iter().enumerate() {
        let instance = Instance::start(root, &identifier);
        wait_until("no socket", Duration::from_secs(30), || {
            sockets.iter().all(|path| UnixStream::connect(path).is_ok())
        });
        wait_until("no recording", Duration::from_secs(30), || {
            marks(&history).is_some_and(|marks| marks.len() == 2 * i + 1)
        });
        std::thread::sleep(Duration::from_secs(*seconds));
        let asked = instance.quit();
        for socket in &sockets {
            assert!(!socket.exists(), "{socket:?}");
        }
        // Each session is one that quit, and the last when it was asked to.
        let marks = marks(&history).expect("what is written is whole");
        assert_eq!(marks.len(), 2 * i + 2);
        assert!(marks.chunks(2).all(|s| (s[0].0, s[1].0) == (1, 3)));
        let (begun, quit) = (marks[2 * i].1, marks[2 * i + 1].1);
        assert!((asked - 5..asked + 5_000).contains(&quit), "{asked} {quit}");
        // The last frame lasts until then, whenever the last sample was.
        let last = argus_core::history::frame(&history, quit).expect("no frame at all");
        let end = last.ts + last.span;
        assert!(
            last.ts >= begun && (quit - 100..=quit).contains(&end),
            "{begun} {end} {quit}"
        );
    }
}

#[test]
fn quitting_keeps_the_last_samples_and_leaves_no_socket() {
    let id = std::process::id();
    // The address of a socket in the data folder has room in the first only.
    let short = PathBuf::from(format!("/tmp/argus-quit-{id}"));
    let long = std::env::temp_dir().join(format!("argus-{}-{id}", "quit".repeat(12)));
    // Shorter than the five seconds a frame covers, and into a second one.
    quits(&short, true, false, &[2, 6]);
    quits(&long, false, true, &[1, 6]);
    for root in [short, long] {
        std::fs::remove_dir_all(root).unwrap();
    }
}
