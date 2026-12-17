//! Append-only system and process history, partitioned by UTC day. The live
//! sampler publishes ten minutes of unrounded system samples independently of
//! the five-second frames. Times and spans are milliseconds. System readings
//! average finite samples independently; CPU peak is their maximum. Process
//! working set, dedicated GPU memory, threads and handles are frame maxima.
//! The macOS build weighs the samples by the time each covers, and divides
//! that between the frames it lies in (`spent`).
//!
//! On macOS, raw v3 days (`encoding`, `checkpoints`) merge into v4
//! (`minute`). With compression enabled, new days use v5 (`v5`) and
//! merge into v6 (`minute_v6`). Reopening a day always retains its
//! existing format. Other platforms default to v5 and merge to v6.
//! Pre-0.6 v1/v2 day files are ignored and restarted if recorded today.
//! Wire layouts and quantization bounds live with their implementations.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::ffi::OsStr;
use std::fs;
#[cfg(not(test))]
use std::fs::{File, metadata};
#[cfg(test)]
mod test_files;
use std::fs::OpenOptions;
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
#[cfg(test)]
use test_files::{File, metadata};

use arc_swap::ArcSwap;
use serde::Serialize;

use crate::collector::Snapshot;

/// Length of one frame.
pub const FRAME_MS: i64 = 5_000;
/// Slowest background cadence plus one frame of slot alignment jitter.
pub const MAX_CADENCE_MS: i64 = 30_000 + FRAME_MS;
mod events;
pub use events::{HistoryEvent, HistoryEvents, HistoryTop, ResourceKind, events};
mod options;
pub use options::*;
mod directory;
pub(crate) use directory::owned_directory;
pub use directory::{prepare_directory, select_directory, validate_directory};
pub(crate) use maintenance::Locked;
mod maintenance;
pub use maintenance::{maintain, maintain_at, maintain_until};
mod migration;
pub use migration::{Moved, move_records};
mod standard_access;
pub use standard_access::{StandardRightsDenied, denied_to_standard_rights};
mod health;
pub use health::{
    WriteFailure, latest_write_failure, write_failure, write_failures_begun, write_failures_changed,
};
mod minute;
mod minute_v6;
use minute::{MINUTE_MAGIC, MINUTE_MS, MINUTE_VERSION, Minute, V4_MAGIC, V4_VERSION};

mod catalog;
mod checkpoints;
mod encoding;
mod files;
mod gpu_shares;
mod index;
mod lz;
mod quant;
mod reading;
mod recorder;
mod series;
#[cfg(target_os = "macos")]
mod spent;
mod summaries;
mod table;
mod usage;
mod v5;
/// The observation of chosen programs. Its file lives in the history folder
/// and falls under that folder's lease, retention and moves, so it is kept
/// here; other code names it as `crate::watch`.
pub mod watch;
mod writer;

pub use catalog::{HistoryChannel, channels};
pub use files::clear;
pub use gpu_shares::GpuAdapterUse;
pub use index::{Gap, sweep_index_cache};
pub use reading::{FrameProcess, HistoryFrame, ProgramCount, frame, range};
pub use recorder::{HistoryRecorder, recent_memory};
pub use series::{Column, HistorySeries, SERIES_BUCKETS_MS, series, series_for_points};
pub use table::{HistoryTable, TableProcess, TableSort, table, table_sorted};
pub use usage::{Breakdown, HistoryEstimate, HistoryUsage, usage, usage_with};
#[cfg(feature = "seal-breakdown")]
#[doc(hidden)]
pub use writer::{reset_seal_breakdown, seal_breakdown, stage_marks, worker_phase};

// The parts share their items with one another and with the modules above
// (`use super::*`) through this module.
use catalog::*;
use checkpoints::*;
use encoding::*;
use files::*;
use gpu_shares::*;
use index::*;
use reading::*;
use recorder::*;
use series::*;
#[cfg(target_os = "macos")]
use spent::*;
use summaries::*;
use table::*;
use usage::*;
use writer::*;

/// Legacy v3 raw day format (`0.8.0`), read seamlessly and continued if today's
/// file was already opened in v3 before upgrade.
const V3_MAGIC: &[u8; 5] = b"ARGH\x03";
const V3_VERSION: u8 = V3_MAGIC[4];
/// Current v5 raw day format (`ARGH\x05`, causal LZ77 + columnar sealed chunks
/// with process payloads in `.proc`, pre-seal frame WAL in `ARGT\x01` `.tail`,
/// checkpoints in `ARGI\x01` `.idx`, and quarter-hour / one-hour summaries in
/// `ARGR\x01` `.roll`).
/// Sealed days may be v6 (`minute::MINUTE_MAGIC`) or legacy v4 (`minute::V4_MAGIC`).
const MAGIC: &[u8; 5] = v5::V5_MAGIC;
/// The version byte of `MAGIC`, which also tells a current raw day (`Index::version`)
/// from legacy raw (`V3_VERSION`) or sealed days (`MINUTE_VERSION`, `V4_VERSION`).
const VERSION: u8 = MAGIC[4];
const DAY_MS: i64 = 86_400_000;
// A normal day holds 17,280 frames. Reject oversized files before allocating or repairing.
const MAX_FILE_BYTES: usize = 128 << 20;
const MAX_METADATA_BYTES: usize = 16 << 10;
const MAX_CHANNELS: usize = 512;
const MAX_INSTANCES: usize = 65_536;
const MAX_FRAME_ROWS: usize = MAX_INSTANCES;
// Ten minutes at the sampler's shortest supported cadence (250 ms), inclusive.
pub(crate) const MAX_RECENT: usize = 2401;
pub const RECENT_MS: i64 = 10 * 60_000;
const MAX_FRAMES: usize = 100_000;
const MAX_POINTS: usize = 4096;
const MAX_BUCKETS: usize = 100_000;
const MAX_QUERY_CELLS: usize = 2_000_000;

#[cfg(test)]
mod tests;
