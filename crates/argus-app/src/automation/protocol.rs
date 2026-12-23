//! What the bridge asks the running Argus over the local pipe, and what it
//! is told. One request and one reply per connection, each a JSON message.
//!
//! Both ends are normally the same build; a bridge and an instance of
//! different versions meet after an update the instance has not restarted
//! for, or when a portable copy and an installed one share an identifier.
//! `PROTOCOL` changes whenever a query or an answer changes shape (at most
//! once between releases). An instance refuses unknown protocols before
//! reading the query. A bridge still running after a Mac app update may
//! also send the previous, keys-only request format.

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const PROTOCOL: u32 = 2;
/// The longest request the instance reads.
pub const MAX_REQUEST: usize = 64 * 1024;
/// The longest reply the bridge reads.
pub const MAX_REPLY: usize = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Request {
    pub protocol: u32,
    pub query: Query,
}

/// What a tool call asks. Times are Unix milliseconds; the bridge has read
/// them from the client's words already.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum Query {
    Overview,
    Processes {
        sort: ProcessSort,
        limit: usize,
        /// Only processes whose name contains this, ignoring case.
        name: Option<String>,
        /// One row per executable name, adding up its processes.
        by_name: bool,
    },
    Process {
        pid: u32,
    },
    HistoryMetrics {
        from: i64,
        to: i64,
    },
    HistorySeries {
        metrics: SeriesMetrics,
        from: i64,
        to: i64,
        points: usize,
    },
    HistoryEvents {
        from: i64,
        to: i64,
        limit: usize,
    },
    HistoryProcesses {
        from: i64,
        to: i64,
        sort: HistorySort,
        limit: usize,
    },
    HistoryMoment {
        at: i64,
        limit: usize,
    },
    Services {
        /// `running` or `stopped`; every state without it.
        state: Option<String>,
        name: Option<String>,
        limit: usize,
    },
    Startup,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SeriesMetrics {
    Keys(Vec<String>),
    Adapter(String),
}

impl SeriesMetrics {
    // Both the bridge and the instance validate the selection before reading history.
    pub(super) fn validate(&self) -> Result<(), &'static str> {
        match self {
            Self::Keys(keys) if !(1..=8).contains(&keys.len()) => {
                Err("Ask for one to eight metric keys.")
            }
            Self::Adapter(name) if name.trim().is_empty() => Err("Provide an adapter name."),
            _ => Ok(()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ProcessSort {
    Cpu,
    Memory,
    Disk,
    Network,
    Gpu,
}

pub use argus_core::history::TableSort as HistorySort;

/// The instance's reply: the answer, or why there is none.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Reply {
    Answer(Value),
    Refused { reason: Refusal, message: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Refusal {
    /// The query does not make sense (an unknown metric, a reversed range).
    Invalid,
    /// What the query reads is not there: no sample yet, no history.
    Unavailable,
    /// The bridge speaks another protocol: the two are different versions.
    Protocol,
}

impl Reply {
    pub fn refused(reason: Refusal, message: impl Into<String>) -> Self {
        Self::Refused {
            reason,
            message: message.into(),
        }
    }
}

/// Reads a request, refusing an unknown protocol before its query: a
/// newer bridge may ask what this instance cannot parse.
pub fn read_request(bytes: &[u8]) -> Result<Request, Reply> {
    let mut value: Value = serde_json::from_slice(bytes)
        .map_err(|_| Reply::refused(Refusal::Invalid, "The request is not JSON."))?;
    match value.get("protocol").and_then(Value::as_u64) {
        Some(protocol) if protocol == u64::from(PROTOCOL) => {}
        Some(1) if cfg!(target_os = "macos") => {
            // The only changed request in v2 nests `keys` under `metrics`.
            // Keep the same strict field validation after translation.
            if let Some(query) = value.get_mut("query").and_then(Value::as_object_mut)
                && query.get("kind").and_then(Value::as_str) == Some("historySeries")
            {
                if query.contains_key("metrics") {
                    return Err(Reply::refused(
                        Refusal::Invalid,
                        "Expected v1 history keys.",
                    ));
                }
                if let Some(keys) = query.remove("keys") {
                    query.insert("metrics".into(), serde_json::json!({"keys": keys}));
                }
            }
        }
        _ => {
            return Err(Reply::refused(
                Refusal::Protocol,
                format!(
                    "This Argus speaks protocol {PROTOCOL}; the program the AI client started is another version. Restart Argus, or point the client at the Argus that is running."
                ),
            ));
        }
    }
    serde_json::from_value(value)
        .map_err(|e| Reply::refused(Refusal::Invalid, format!("Unreadable request: {e}")))
}

/// The state of AI access the settings page shows.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AccessStatus {
    /// The pipe is open for AI clients.
    pub listening: bool,
    /// Why it could not be opened: the system's error code.
    pub failure: Option<u32>,
    /// What an AI client starts: this program with these arguments.
    pub program: String,
    pub args: Vec<String>,
    /// The latest request answered since Argus started.
    pub last: Option<LastAccess>,
}

impl AccessStatus {
    /// The command as a command line: the program quoted where it has a
    /// space, as a client's "command" box or a shell takes it.
    pub fn command_line(&self) -> String {
        std::iter::once(self.program.as_str())
            .chain(self.args.iter().map(String::as_str))
            .map(|part| {
                if part.is_empty() || part.contains([' ', '\t']) {
                    format!("\"{part}\"")
                } else {
                    part.to_owned()
                }
            })
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// The entry most clients' configuration files take (`mcpServers`, a
    /// command started over standard input and output).
    pub fn client_config(&self) -> String {
        let config = serde_json::json!({
            "mcpServers": {
                "argus": {
                    "command": self.program,
                    "args": self.args,
                }
            }
        });
        serde_json::to_string_pretty(&config).unwrap_or_default()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LastAccess {
    /// Unix milliseconds.
    pub at: i64,
    /// The program that started the bridge, as Argus names it; None when
    /// it could not be told.
    pub client: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_request_of_another_protocol_is_refused_before_its_query_is_read() {
        let bytes =
            serde_json::to_vec(&json!({"protocol": 99, "query": {"kind": "teleport"}})).unwrap();
        let Err(Reply::Refused { reason, .. }) = read_request(&bytes) else {
            panic!("accepted");
        };
        assert_eq!(reason, Refusal::Protocol);
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn a_running_v1_bridge_can_still_read_metrics_after_an_update() {
        let mut request = json!({"protocol": 1, "query": {
            "kind": "historySeries", "keys": ["cpu"], "from": 0, "to": 10000, "points": 2
        }});
        let read = |value: &Value| read_request(&serde_json::to_vec(value).unwrap());
        assert_eq!(
            read(&request).unwrap().query,
            Query::HistorySeries {
                metrics: SeriesMetrics::Keys(vec!["cpu".into()]),
                from: 0,
                to: 10000,
                points: 2,
            }
        );
        request["query"]["metrics"] = json!({"adapter": "Wi-Fi"});
        assert!(matches!(
            read(&request),
            Err(Reply::Refused {
                reason: Refusal::Invalid,
                ..
            })
        ));
        request["query"] = json!({"kind": "overview"});
        assert_eq!(read(&request).unwrap().query, Query::Overview);
    }

    #[test]
    fn a_request_round_trips() {
        let request = Request {
            protocol: PROTOCOL,
            query: Query::Processes {
                sort: ProcessSort::Memory,
                limit: 5,
                name: Some("chrome".into()),
                by_name: true,
            },
        };
        let bytes = serde_json::to_vec(&request).unwrap();
        assert_eq!(read_request(&bytes).unwrap(), request);
    }

    #[test]
    fn a_client_is_told_the_program_and_its_arguments() {
        let status = AccessStatus {
            program: r"C:\Program Files\Argus\argus.exe".into(),
            args: vec!["--mcp".into()],
            ..Default::default()
        };
        assert_eq!(
            status.command_line(),
            r#""C:\Program Files\Argus\argus.exe" --mcp"#
        );
        let config: Value = serde_json::from_str(&status.client_config()).unwrap();
        assert_eq!(
            config,
            json!({"mcpServers": {"argus": {"command": r"C:\Program Files\Argus\argus.exe", "args": ["--mcp"]}}})
        );
    }

    #[test]
    fn unknown_fields_and_queries_are_invalid() {
        for value in [
            json!({"protocol": PROTOCOL, "query": {"kind": "overview"}, "extra": 1}),
            json!({"protocol": PROTOCOL, "query": {"kind": "killProcess", "pid": 4}}),
        ] {
            let bytes = serde_json::to_vec(&value).unwrap();
            let Err(Reply::Refused { reason, .. }) = read_request(&bytes) else {
                panic!("accepted {value}");
            };
            assert_eq!(reason, Refusal::Invalid);
        }
    }
}
