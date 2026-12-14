//! What Argus leaves when it quits: its history up to the last sample, and
//! none of its sockets. The program itself runs, hidden, as an instance of
//! its own in a temporary folder.
#![cfg(target_os = "macos")]

use std::{
    collections::HashSet,
    io::Write,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

fn now_ms() -> i64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    since.as_millis() as i64
}

/// The sockets of every instance of this user.
fn sockets() -> HashSet<PathBuf> {
    let answer = Command::new("/usr/bin/getconf")
        .arg("DARWIN_USER_DIR")
        .output()
        .unwrap();
    let folder = String::from_utf8(answer.stdout).unwrap();
    std::fs::read_dir(folder.trim())
        .unwrap()
        .filter_map(|entry| Some(entry.ok()?.path()))
        .filter(|path| {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            name.starts_with("argus-") && name.ends_with(".sock")
        })
        .collect()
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
        let until = Instant::now() + Duration::from_secs(20);
        while self.0.try_wait().unwrap().is_none() {
            assert!(Instant::now() < until, "still running");
            std::thread::sleep(Duration::from_millis(20));
        }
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

#[test]
#[ignore = "runs the program for some seconds; run explicitly"]
fn quitting_keeps_the_last_samples_and_leaves_no_socket() {
    let root = std::env::temp_dir().join(format!("argus-quit-{}", std::process::id()));
    let identifier = format!("dev.argus.taskmanager.test.quit-{}", std::process::id());
    let settings = root.join("APPDATA").join(&identifier);
    let history = root.join("LOCALAPPDATA").join(&identifier).join("history");
    std::fs::create_dir_all(&settings).unwrap();
    std::fs::write(
        settings.join("settings.json"),
        r#"{"onboarding":99,"updateCheck":false,"hotkeyEnabled":false,"trayInterval":1000,"history":true}"#,
    )
    .unwrap();
    let before = sockets();
    let mut kept = Vec::new();
    // Shorter than the five seconds a frame covers, and into a second one.
    for seconds in [2, 6] {
        let begun = now_ms();
        let instance = Instance::start(&root, &identifier);
        let recording = || {
            let recorded = argus_core::history::range(&history);
            let file = std::fs::read_dir(&history).is_ok_and(|mut files| files.next().is_some());
            file || recorded.is_some()
        };
        let until = Instant::now() + Duration::from_secs(30);
        while !recording() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(50));
        }
        std::thread::sleep(Duration::from_secs(seconds));
        let asked = instance.quit();
        let last = argus_core::history::frame(&history, asked);
        kept.push(last.map(|frame| (frame.ts + frame.span, begun, asked)));
    }
    let left: Vec<_> = sockets().difference(&before).cloned().collect();
    std::fs::remove_dir_all(&root).unwrap();
    for session in kept {
        let (recorded, begun, asked) = session.expect("no frame at all");
        // Sampled every second.
        assert!(
            recorded > begun && asked - recorded < 2_500,
            "{recorded} {asked}"
        );
    }
    assert!(left.is_empty(), "{left:?}");
}
