//! Resident pages of mappings that Darwin marks as shared. A shared mapping
//! can be charged to both RSS and physical footprint, so subtracting the two
//! can hide the whole mapping. Read each region's own residency instead.

use crate::{
    ExtraCounters, ProcessRow,
    mac_files::process_info,
    mac_proc::{process_identity, process_version},
    process::Coverage,
};
use std::{
    collections::HashMap,
    io,
    thread::{Builder, JoinHandle},
    time::{Duration, Instant},
};

const PROC_PIDREGIONINFO: i32 = 7;
const PROC_REGION_SUBMAP: u32 = 1;
const SM_EMPTY: u32 = 3;
const SM_SHARED: u32 = 4;
const SM_TRUESHARED: u32 = 5;
const SM_SHARED_ALIASED: u32 = 7;

/// `struct proc_regioninfo` from sys/proc_info.h. The resident count is
/// specific to this range. Object-wide counts can include backing objects
/// of copy-on-write regions and pages outside this mapping.
#[derive(Clone, Copy, Default)]
#[repr(C)]
struct Region {
    protection: [u32; 3],
    flags: u32,
    offset: u64,
    attributes: [u32; 3],
    pages_resident: u32,
    page_info: [u32; 5],
    share_mode: u32,
    object_info: [u32; 4],
    address: u64,
    size: u64,
}

fn shared_pages(mut next: impl FnMut(u64) -> io::Result<Region>) -> Option<u64> {
    let mut address = 0;
    let mut pages = 0u64;
    // A map can change underneath the walk. Never return an incomplete sum.
    for _ in 0..65_536 {
        let region = match next(address) {
            Ok(region) => region,
            // PROC_PIDREGIONINFO returns EINVAL beyond the last mapping.
            Err(error) if address != 0 && error.kind() == io::ErrorKind::InvalidInput => {
                return Some(pages);
            }
            Err(_) => return None,
        };
        // Darwin may put a zero-length SM_EMPTY entry after a gap. Walking
        // from that address reaches the following mapping. Reject a stuck
        // cursor or overlapping range rather than double-counting it.
        let end = region.address.checked_add(region.size)?;
        if region.address < address
            || end <= address
            || (region.size == 0 && region.share_mode != SM_EMPTY)
        {
            return None;
        }
        address = end;
        if region.flags & PROC_REGION_SUBMAP == 0
            && matches!(
                region.share_mode,
                SM_SHARED | SM_TRUESHARED | SM_SHARED_ALIASED
            )
        {
            pages += u64::from(region.pages_resident);
        }
    }
    None
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Program {
    pid: u32,
    birth: i64,
    version: i32,
}

impl Program {
    fn of(row: &ProcessRow) -> Option<Self> {
        if row.coverage != Coverage::MacOwn || row.counters_pending {
            return None;
        }
        Some(Self {
            pid: row.pid,
            birth: row.create_time.raw(),
            version: row.sampled.program?,
        })
    }

    fn bytes(self, page_size: u64) -> Option<u64> {
        let pages = shared_pages(|address| {
            process_info(self.pid, PROC_PIDREGIONINFO, address).ok_or_else(io::Error::last_os_error)
        })?;
        // The originating sample supplied the first identity check. A PID
        // reuse or exec during the walk invalidates every region of it.
        if process_version(self.pid)? != self.version
            || process_identity(self.pid)?.birth_ms != self.birth
        {
            return None;
        }
        pages.checked_mul(page_size)
    }
}

struct Reading {
    at: Instant,
    bytes: Option<u64>,
}

fn measure(due: Vec<Program>) -> Vec<(Program, Reading)> {
    let Some(size) = super::sysctl_u64("hw.pagesize").filter(|s| *s > 0) else {
        return Vec::new();
    };
    let mut measured = Vec::with_capacity(due.len());
    for program in due {
        let bytes = program.bytes(size);
        measured.push((
            program,
            Reading {
                at: Instant::now(),
                bytes,
            },
        ));
    }
    measured
}

/// At most one walk in flight, with no queue of superseded selections.
/// Walking all processes takes hundreds of milliseconds on a busy Mac.
#[derive(Default)]
pub(super) struct SharedMappings {
    pending: Option<JoinHandle<Vec<(Program, Reading)>>>,
    known: HashMap<Program, Reading>,
}

impl SharedMappings {
    pub(super) fn fill(
        &mut self,
        rows: &mut [ProcessRow],
        scope: &ExtraCounters,
        background: bool,
    ) {
        if let Some(job) = self.pending.take_if(|job| job.is_finished())
            && let Ok(readings) = job.join()
        {
            self.known.extend(readings);
        }
        let wanted = match scope {
            ExtraCounters::All => None,
            ExtraCounters::Processes(pids) | ExtraCounters::AllWithSharedFor(pids) => {
                Some(pids.as_slice())
            }
            ExtraCounters::Off => Some(&[][..]),
        };
        if background || matches!(wanted, Some([])) {
            if self.known.capacity() > 0 {
                self.known = HashMap::new();
            }
            return;
        }
        let period = if wanted.is_some_and(|pids| pids.len() <= 32) {
            Duration::from_secs(2)
        } else {
            Duration::from_secs(15)
        };
        let now = Instant::now();
        self.known
            .retain(|_, r| now.duration_since(r.at) < Duration::from_secs(30));
        let mut due = Vec::new();
        for row in rows {
            if wanted.is_some_and(|pids| pids.binary_search(&row.pid).is_err()) {
                continue;
            }
            let Some(program) = Program::of(row) else {
                continue;
            };
            let Some(extra) = row.extra.as_mut() else {
                continue;
            };
            let last = self.known.get(&program);
            extra.shared_ws = last.and_then(|r| r.bytes);
            if self.pending.is_none() && last.is_none_or(|r| now.duration_since(r.at) >= period) {
                due.push(program);
            }
        }
        if !due.is_empty() {
            self.pending = Builder::new()
                .name("argus-shared-mappings".into())
                .spawn(move || measure(due))
                .inspect_err(|error| {
                    crate::diagnostics::warn("shared mappings", crate::diagnostics::io(error))
                })
                .ok();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ProcessBirthMs, ProcessExtra, process::Sampled};

    #[test]
    fn region_matches_the_darwin_sdk() {
        use std::mem::offset_of;
        assert_eq!(size_of::<Region>(), 96);
        assert_eq!(offset_of!(Region, flags), 12);
        assert_eq!(offset_of!(Region, pages_resident), 36);
        assert_eq!(offset_of!(Region, share_mode), 60);
        assert_eq!(offset_of!(Region, address), 80);
        assert_eq!(offset_of!(Region, size), 88);
    }

    fn region(address: u64, mode: u32) -> Region {
        Region {
            address,
            size: 64 << 20,
            share_mode: mode,
            pages_resident: 4096,
            ..Default::default()
        }
    }

    #[test]
    fn shared_pages_follow_the_mapping_even_if_footprint_equals_rss() {
        const PRIVATE: u32 = 2;
        const COW: u32 = 1;
        for mode in [PRIVATE, COW, SM_SHARED, SM_TRUESHARED, SM_SHARED_ALIASED] {
            let pages = shared_pages(|at| match at {
                0 => Ok(region(0, mode)),
                n if n == 64 << 20 => Ok(Region {
                    flags: PROC_REGION_SUBMAP,
                    ..region(n, SM_SHARED)
                }),
                _ => Err(io::ErrorKind::InvalidInput.into()),
            });
            let expected = if matches!(mode, PRIVATE | COW) {
                0
            } else {
                4096
            };
            assert_eq!(pages, Some(expected));
        }
    }

    #[test]
    fn an_empty_marker_after_a_gap_does_not_hide_later_shared_pages() {
        let marker = Region {
            address: 65_536,
            share_mode: SM_EMPTY,
            ..Default::default()
        };
        let pages = shared_pages(|at| match at {
            0 => Ok(marker),
            65_536 => Ok(region(at, SM_SHARED)),
            _ => Err(io::ErrorKind::InvalidInput.into()),
        });
        assert_eq!(pages, Some(4096));
        assert_eq!(shared_pages(|_| Ok(marker)), None);
    }

    #[test]
    fn an_unreadable_or_changing_map_has_no_partial_result() {
        assert_eq!(
            shared_pages(|_| Err(io::ErrorKind::InvalidInput.into())),
            None
        );
        assert_eq!(
            shared_pages(|at| {
                if at == 0 {
                    Ok(region(0, SM_SHARED))
                } else {
                    Err(io::ErrorKind::PermissionDenied.into())
                }
            }),
            None
        );
        assert_eq!(shared_pages(|_| Ok(region(0, SM_SHARED))), None);
        assert_eq!(shared_pages(|_| Ok(region(u64::MAX, SM_SHARED))), None);
        assert_eq!(shared_pages(|_| Ok(Region::default())), None);
    }

    fn row(pid: u32, birth: i64, version: i32) -> ProcessRow {
        ProcessRow {
            pid,
            create_time: ProcessBirthMs::from_raw(birth),
            coverage: Coverage::MacOwn,
            sampled: Sampled {
                program: Some(version),
                ..Default::default()
            },
            extra: Some(Box::<ProcessExtra>::default()),
            ..Default::default()
        }
    }

    #[test]
    fn hidden_and_unrelated_columns_do_not_walk_maps() {
        let mut maps = SharedMappings::default();
        let mut rows = [row(17, 123, 1)];
        for (scope, hidden) in [
            (ExtraCounters::All, true),
            (ExtraCounters::Off, false),
            (ExtraCounters::AllWithSharedFor(vec![23]), false),
        ] {
            maps.fill(&mut rows, &scope, hidden);
            assert!(maps.pending.is_none());
        }
        rows[0].coverage = Coverage::MacOther;
        maps.fill(&mut rows, &ExtraCounters::All, false);
        assert!(maps.pending.is_none());
    }

    #[test]
    fn an_old_mapping_never_follows_pid_reuse_or_an_exec() {
        let original = row(17, 123, 1);
        let key = Program::of(&original).unwrap();
        let mut maps = SharedMappings::default();
        maps.known.insert(
            key,
            Reading {
                at: Instant::now(),
                bytes: Some(64 << 20),
            },
        );
        let mut rows = [original, row(17, 124, 1), row(17, 123, 2)];
        // Cache the missing measurements too, so the test makes no system queries.
        for r in &rows[1..] {
            maps.known.insert(
                Program::of(r).unwrap(),
                Reading {
                    at: Instant::now(),
                    bytes: None,
                },
            );
        }
        maps.fill(&mut rows, &ExtraCounters::All, false);
        assert_eq!(
            rows.map(|row| row.extra.unwrap().shared_ws),
            [Some(64 << 20), None, None]
        );
        assert!(maps.pending.is_none());
    }
}
