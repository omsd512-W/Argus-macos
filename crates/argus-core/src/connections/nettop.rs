//! macOS's list, as `nettop` prints it. `netstat` has the same one, but the
//! system hands it an empty table when a program signed ad hoc, as a copy
//! built from source is, has started it. What `nettop` leaves out are the
//! closed connections that only wait for their port to be free again.

use std::{collections::HashSet, process::Command, time::Duration};

use super::Connection;

/// It answers within a fraction of a second.
const PATIENCE: Duration = Duration::from_secs(10);

pub fn list() -> Vec<Connection> {
    // One report, numbers rather than names, and no column but the state.
    let output = crate::mac_tools::output(
        Command::new("/usr/bin/nettop")
            .args(["-L", "1", "-n", "-x", "-J", "state"])
            .env("LC_ALL", "C"),
        PATIENCE,
    );
    match output {
        Ok(output) if output.status.success() => parse(&String::from_utf8_lossy(&output.stdout)),
        Ok(output) => {
            crate::diagnostics::warn("connections table", output.status.to_string());
            Vec::new()
        }
        Err(error) => {
            crate::diagnostics::warn("connections table", error.to_string());
            Vec::new()
        }
    }
}

/// A line for each process, `name.pid,,`, and after it one for each of its
/// sockets, `tcp4 10.0.0.2:50000<->192.0.2.1:443,Established,`.
fn parse(text: &str) -> Vec<Connection> {
    let mut pid = None;
    let mut seen = HashSet::new();
    let mut connections = Vec::new();
    for line in text.lines().skip(1) {
        // A process may have commas in its name.
        let Some((label, state)) = line.strip_suffix(',').and_then(|row| row.rsplit_once(','))
        else {
            continue;
        };
        // Nor is an arrow in its name a connection.
        if let Some((kind, endpoints)) = label.split_once(' ').filter(|(kind, endpoints)| {
            matches!(*kind, "tcp4" | "tcp6" | "udp4" | "udp6") && endpoints.contains("<->")
        }) {
            if let Some(connection) = pid.and_then(|pid| connection(kind, endpoints, state, pid))
                // A port shared by several sockets of one process, as for
                // mDNS, is one.
                && seen.insert(connection.clone())
            {
                connections.push(connection);
            }
        } else {
            pid = label.rsplit_once('.').and_then(|(_, pid)| pid.parse().ok());
        }
    }
    connections
}

fn connection(kind: &str, endpoints: &str, state: &str, pid: u32) -> Option<Connection> {
    let (protocol, ipv6) = match kind {
        "tcp4" => ("tcp", false),
        "tcp6" => ("tcp", true),
        "udp4" => ("udp", false),
        "udp6" => ("udp", true),
        _ => return None,
    };
    let (local, remote) = endpoints.split_once("<->")?;
    // One that is not bound to a port yet has no place in the list.
    let (local_address, local_port) = endpoint(local, ipv6)?;
    let remote = endpoint(remote, ipv6);
    Some(Connection {
        protocol,
        ipv6,
        local_address,
        local_port,
        remote_port: remote.as_ref().map(|(_, port)| *port),
        remote_address: remote.map(|(address, _)| address),
        state: (protocol == "tcp").then(|| tcp_state(state)),
        pid,
    })
}

/// `10.0.0.2:443`, `fe80::1%en0.443`, `*:443` or `*.443`; none for a port
/// that is not given.
fn endpoint(text: &str, ipv6: bool) -> Option<(String, u16)> {
    let (address, port) = text.rsplit_once(if ipv6 { '.' } else { ':' })?;
    let address = match address {
        "*" if ipv6 => "::",
        "*" => "0.0.0.0",
        address => address,
    };
    Some((address.to_owned(), port.parse().ok()?))
}

fn tcp_state(state: &str) -> &'static str {
    match state {
        "Listen" => "listen",
        "SynSent" => "synSent",
        "SynReceived" => "synReceived",
        "Established" => "established",
        "CloseWait" => "closeWait",
        "FinWait1" => "finWait1",
        "Closing" => "closing",
        "LastAck" => "lastAck",
        "FinWait2" => "finWait2",
        "TimeWait" => "timeWait",
        _ => "closed",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shown(
        c: &Connection,
    ) -> (
        &str,
        bool,
        String,
        Option<String>,
        Option<&'static str>,
        u32,
    ) {
        let remote = c.remote_address.as_deref().zip(c.remote_port);
        (
            c.protocol,
            c.ipv6,
            format!("{} {}", c.local_address, c.local_port),
            remote.map(|(address, port)| format!("{address} {port}")),
            c.state,
            c.pid,
        )
    }

    #[test]
    fn sockets_go_with_the_process_listed_before_them() {
        let list = parse(
            ",state,\n\
             launchd.1,,\n\
             tcp4 *:22<->*:*,Listen,\n\
             tcp6 fe80::1%en0.22<->2001:db8::5.60000,CloseWait,\n\
             Web, Helper v1.2.1043,,\n\
             tcp4 10.0.0.2:50000<->192.0.2.1:443,Established,\n\
             udp6 *.5353<->*.*,,\n\
             udp6 *.5353<->*.*,,\n\
             udp4 *:*<->*:*,,\n\
             udp4 10.0.0.2:50001<->192.0.2.1:443,,\n",
        );
        assert_eq!(
            list.iter().map(shown).collect::<Vec<_>>(),
            [
                ("tcp", false, "0.0.0.0 22".into(), None, Some("listen"), 1),
                (
                    "tcp",
                    true,
                    "fe80::1%en0 22".into(),
                    Some("2001:db8::5 60000".into()),
                    Some("closeWait"),
                    1
                ),
                (
                    "tcp",
                    false,
                    "10.0.0.2 50000".into(),
                    Some("192.0.2.1 443".into()),
                    Some("established"),
                    1043
                ),
                ("udp", true, ":: 5353".into(), None, None, 1043),
                (
                    "udp",
                    false,
                    "10.0.0.2 50001".into(),
                    Some("192.0.2.1 443".into()),
                    None,
                    1043
                ),
            ]
        );
        assert!(parse("").is_empty());
    }

    #[test]
    fn an_arrow_in_a_processes_name_is_no_connection() {
        let list = parse(
            ",state,\n\
             launchd.1,,\n\
             a <-> b.77,,\n\
             tcp4 *:22<->*:*,Listen,\n",
        );
        assert_eq!(list.iter().map(|c| c.pid).collect::<Vec<_>>(), [77]);
    }

    #[test]
    fn a_socket_opened_here_is_listed() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let stream = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        let accepted = listener.accept().unwrap();
        let list = list();
        let own = |state| {
            list.iter()
                .find(|c| {
                    c.pid == std::process::id() && c.local_port == port && c.state == Some(state)
                })
                .unwrap()
        };
        assert_eq!(own("listen").local_address, "127.0.0.1");
        assert_eq!(
            own("established").remote_port,
            Some(stream.local_addr().unwrap().port())
        );
        // Other accounts' sockets are there too: launchd, say, is root's.
        assert!(list.iter().any(|c| c.pid == 1));
        drop(accepted);
    }
}
