//! Read-only, on-demand process inspection. Native queries run in a disposable
//! helper: resolving a foreign handle's name (or closing it) can block forever.
//! On macOS descriptors stand in for handles, and `mac` reads them in place.
use crate::{ProcessBirthMs, actions::ActionError};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Kind {
    #[default]
    Handles,
    Files,
    Modules,
    Threads,
}

impl Kind {
    pub const ALL: [Self; 4] = [Self::Handles, Self::Files, Self::Modules, Self::Threads];
    pub const fn key(self) -> &'static str {
        match self {
            Self::Handles => "handles",
            Self::Files => "files",
            Self::Modules => "modules",
            Self::Threads => "threads",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct Request {
    pub pid: u32,
    pub create_time: ProcessBirthMs,
    pub kind: Kind,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum Entry {
    File {
        value: u64,
        path: Option<String>,
        access: Option<u32>,
    },
    Handle {
        value: u64,
        object_type: Option<String>,
        name: Option<String>,
        access: u32,
    },
    Module {
        base: u64,
        size: Option<u64>,
        path: Option<String>,
    },
    Thread {
        tid: u32,
        start: u64,
        priority: i32,
        state: u32,
        wait_reason: u32,
        cpu_ms: u64,
        switches: u32,
    },
    MacThread {
        id: u64,
        name: Option<String>,
        priority: i32,
        state: ThreadState,
        cpu_ms: u64,
    },
}

/// How a descriptor was opened on macOS (`FREAD` and `FWRITE`): the access of
/// a file or a handle there.
pub const READ: u32 = 1;
pub const WRITE: u32 = 2;
pub const ACCESS: u32 = READ | WRITE;

/// What a thread on macOS does (`TH_STATE_*`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ThreadState {
    Running,
    Stopped,
    Waiting,
    Uninterruptible,
    Halted,
    Unknown,
}

impl ThreadState {
    pub const fn of(state: i32) -> Self {
        match state {
            1 => Self::Running,
            2 => Self::Stopped,
            3 => Self::Waiting,
            4 => Self::Uninterruptible,
            5 => Self::Halted,
            _ => Self::Unknown,
        }
    }

    pub const fn key(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Stopped => "stopped",
            Self::Waiting => "waiting",
            Self::Uninterruptible => "uninterruptible",
            Self::Halted => "halted",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Report {
    pub request: Request,
    pub entries: Vec<Entry>,
    pub error: Option<ActionError>,
    pub incomplete: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Event {
    Entry(Entry),
    /// A name query is about to begin. The parent may skip it after a timeout.
    Progress(u64),
    Resolved(Entry),
    Partial,
    Done,
    Error(ActionError),
}

/// Bound output and memory even for a process leaking handles.
pub const MAX_ENTRIES: usize = 20_000;

#[cfg(windows)]
mod native;
#[cfg(windows)]
pub use native::{scan, scan_after};
#[cfg(target_os = "macos")]
mod mac;
#[cfg(target_os = "macos")]
pub use mac::query;
