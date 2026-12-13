//! Runs the tools of macOS that answer and end, with a limit to how long one
//! may take: a tool that hangs would hold up whoever asked for good.

use std::{
    io::{Error, ErrorKind, Read, Result},
    process::{Command, Output, Stdio},
    sync::mpsc,
    time::{Duration, Instant},
};

/// What `command` prints, ended when it takes longer than `limit`.
pub(crate) fn output(command: &mut Command, limit: Duration) -> Result<Output> {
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
    if let Some(error) = failed {
        let _ = child.kill();
        // Collected elsewhere: one that cannot be ended keeps nobody waiting.
        std::thread::spawn(move || child.wait());
        return Err(error);
    }
    Ok(Output {
        status: child.wait()?,
        stdout,
        stderr,
    })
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
        let since = Instant::now();
        let error = shell("exec sleep 20", Duration::from_millis(100)).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::TimedOut);
        assert!(since.elapsed() < Duration::from_secs(10));
    }
}
