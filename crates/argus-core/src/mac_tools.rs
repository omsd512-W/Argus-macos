//! Runs the tools of macOS that answer and end, with a limit to how long one
//! may take: a tool that hangs would hold up whoever asked for good.

use std::{
    io::{Error, ErrorKind, Read, Result},
    process::{Child, Command, ExitStatus, Output, Stdio},
    sync::mpsc,
    time::{Duration, Instant},
};

/// What `command` prints, ended when it takes longer than `limit`.
pub fn output(command: &mut Command, limit: Duration) -> Result<Output> {
    let until = Instant::now() + limit;
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    // Read beside each other: a tool waits for the pipe it fills.
    let (read, finished) = mpsc::channel();
    let pipes: [(bool, Option<Box<dyn Read + Send>>); 2] = [
        (true, child.stdout.take().map(|pipe| Box::new(pipe) as _)),
        (false, child.stderr.take().map(|pipe| Box::new(pipe) as _)),
    ];
    let mut waiting = 0;
    for (standard, pipe) in pipes {
        let Some(mut pipe) = pipe else { continue };
        let read = read.clone();
        waiting += 1;
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            let outcome = pipe.read_to_end(&mut bytes).map(|_| bytes);
            let _ = read.send((standard, outcome));
        });
    }
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let mut failed = None;
    for _ in 0..waiting {
        match finished.recv_timeout(until.saturating_duration_since(Instant::now())) {
            Ok((true, Ok(bytes))) => stdout = bytes,
            Ok((false, Ok(bytes))) => stderr = bytes,
            Ok((_, Err(error))) => failed = Some(error),
            Err(_) => {
                failed = Some(Error::from(ErrorKind::TimedOut));
                break;
            }
        }
    }
    // One that is done with its output may still go on.
    match failed.map_or_else(|| ended_by(&mut child, until), Err) {
        Ok(status) => Ok(Output {
            status,
            stdout,
            stderr,
        }),
        Err(error) => {
            let _ = child.kill();
            // Collected elsewhere: one that cannot be ended keeps nobody waiting.
            std::thread::spawn(move || child.wait());
            Err(error)
        }
    }
}

/// How `child` ended, unless it has not by `until`.
fn ended_by(child: &mut Child, until: Instant) -> Result<ExitStatus> {
    const LONGEST: Duration = Duration::from_millis(20);
    // It mostly has by the time its output is read.
    let mut pause = Duration::from_millis(1);
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(ErrorKind::TimedOut.into());
        }
        std::thread::sleep(pause.min(left));
        pause = (pause * 2).min(LONGEST);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shell(script: &str, limit: Duration) -> Result<Output> {
        output(Command::new("/bin/sh").args(["-c", script]), limit)
    }

    #[test]
    fn both_outputs_and_the_status_are_given() {
        let long = Duration::from_secs(20);
        // More than a pipe holds, on both at once.
        let script = "head -c 300000 /dev/zero; head -c 300000 /dev/zero >&2; exit 3";
        let output = shell(script, long).unwrap();
        assert_eq!(
            (output.stdout.len(), output.stderr.len()),
            (300_000, 300_000)
        );
        assert_eq!(output.status.code(), Some(3));
    }

    #[test]
    fn a_tool_that_hangs_is_given_up() {
        for script in ["exec sleep 20", "exec sleep 20 >&- 2>&-"] {
            let since = Instant::now();
            let error = shell(script, Duration::from_millis(100)).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::TimedOut, "{script}");
            assert!(since.elapsed() < Duration::from_secs(10), "{script}");
        }
    }

    #[test]
    fn a_tool_may_end_after_its_output() {
        let script = "echo said; exec >&- 2>&-; sleep 0.2; exit 4";
        let output = shell(script, Duration::from_secs(20)).unwrap();
        assert_eq!(output.stdout, b"said\n");
        assert_eq!(output.status.code(), Some(4));
    }
}
