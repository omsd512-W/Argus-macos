//! Choose a format only for a new observation. Existing observations are
//! opened, pruned and moved in their original format on macOS.
use super::{fixed::Fixed, *};
use crate::history::watch::{
    SeriesQuery, WatchRun,
    series::{self, RecentRun},
};
use std::collections::BTreeMap;

type Key = (u32, i64);

pub(in crate::history::watch) enum Archive {
    Exact(Fixed),
    Compressed(Box<Store>),
}

#[derive(Clone)]
pub(in crate::history::watch) enum Saved {
    Exact(fixed::Entries),
    Compressed(WatchEntryRing),
}

impl Archive {
    pub fn create(dir: &Path, meta: Metadata, compression: bool) -> Result<Self, WatchError> {
        let _guard = OPEN.lock().unwrap_or_else(|e| e.into_inner());
        let old = dir.join(LEGACY_FILE_NAME);
        let new = dir.join(FILE_NAME);
        if old.try_exists().map_err(|_| WatchError::Storage)?
            || new.try_exists().map_err(|_| WatchError::Storage)?
        {
            return Err(WatchError::Existing);
        }
        if compression {
            Store::create(&new, meta)
                .map(Box::new)
                .map(Self::Compressed)
        } else {
            Fixed::create(&old, meta).map(Self::Exact)
        }
    }

    pub fn open_dir(dir: &Path, now: i64) -> Result<Option<Self>, WatchError> {
        if !cfg!(target_os = "macos") {
            return Store::open_dir(dir, now).map(|s| s.map(Box::new).map(Self::Compressed));
        }
        let _guard = OPEN.lock().unwrap_or_else(|e| e.into_inner());
        let new = dir.join(FILE_NAME);
        if new.try_exists().map_err(|_| WatchError::Storage)? {
            return Store::open_locked(&new, now)
                .map(Box::new)
                .map(Self::Compressed)
                .map(Some);
        }
        match Store::open_writer(&dir.join(LEGACY_FILE_NAME)) {
            Ok(file) => Fixed::open(file, now).map(Self::Exact).map(Some),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(_) => Err(WatchError::Storage),
        }
    }

    pub fn prune_saved(dir: &Path, now: i64) -> std::io::Result<()> {
        if !cfg!(target_os = "macos") {
            return Store::prune_saved_dir(dir, now);
        }
        let _guard = OPEN.lock().unwrap_or_else(|e| e.into_inner());
        for name in [LEGACY_FILE_NAME, FILE_NAME] {
            let path = dir.join(name);
            let file = match Store::open_writer(&path) {
                Ok(file) => file,
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::WouldBlock
                    ) =>
                {
                    continue;
                }
                Err(e) => return Err(e),
            };
            if name == LEGACY_FILE_NAME {
                Fixed::open(file, now).map_err(|_| std::io::ErrorKind::InvalidData)?;
            } else {
                let mut file = file;
                let cutoff = now.saturating_sub(RETENTION_MS);
                let AnyParsed::V2(parsed) = Store::parse_any(&mut file, cutoff)
                    .map_err(|_| std::io::ErrorKind::InvalidData)?
                else {
                    return Err(std::io::ErrorKind::InvalidData.into());
                };
                Store::finish_open_v2(file, path, parsed, now, false)
                    .map_err(|_| std::io::ErrorKind::InvalidData)?;
            }
        }
        Ok(())
    }

    pub fn saved(&self) -> Saved {
        match self {
            Self::Exact(s) => Saved::Exact(s.entries.clone()),
            Self::Compressed(s) => Saved::Compressed(s.entries.clone()),
        }
    }

    pub fn back(&self) -> Option<&Entry> {
        match self {
            Self::Exact(s) => s.entries.back(),
            Self::Compressed(s) => s.entries.back(),
        }
    }

    pub fn meta(&self) -> &Metadata {
        match self {
            Self::Exact(s) => &s.meta,
            Self::Compressed(s) => &s.meta,
        }
    }

    pub fn damaged(&self) -> bool {
        match self {
            Self::Exact(s) => s.damaged,
            Self::Compressed(s) => s.damaged,
        }
    }

    pub fn generation(&self) -> u64 {
        match self {
            Self::Exact(s) => s.generation,
            Self::Compressed(s) => s.generation,
        }
    }

    pub fn prune(&mut self, now: i64) -> Result<(), WatchError> {
        match self {
            Self::Exact(s) => s.prune(now),
            Self::Compressed(s) => s.prune(now),
        }
    }

    pub fn flush(&mut self) -> Result<(), WatchError> {
        match self {
            Self::Exact(s) => s.flush(),
            Self::Compressed(s) => s.flush(),
        }
    }

    pub fn push(&mut self, pid: u32, created: i64, p: &WatchPoint) -> Result<(), WatchError> {
        match self {
            Self::Exact(s) => s.push(pid, created, p),
            Self::Compressed(s) => s.push(pid, created, p),
        }
    }

    pub fn push_batch(&mut self, items: &[(u32, i64, WatchPoint)]) -> Result<(), WatchError> {
        match self {
            Self::Exact(s) => items.iter().try_for_each(|(p, t, v)| s.push(*p, *t, v)),
            Self::Compressed(s) => s.push_batch(items),
        }
    }

    #[cfg(all(test, windows))]
    pub fn compressed(&self) -> &WatchEntryRing {
        match self {
            Self::Compressed(s) => &s.entries,
            Self::Exact(_) => panic!("expected compressed watch"),
        }
    }
}

impl Saved {
    pub fn read(dir: &Path, now: i64) -> Result<Self, WatchError> {
        if !cfg!(target_os = "macos") {
            return Store::read_only_dir(dir, now).map(Self::Compressed);
        }
        match Store::read_only(&dir.join(FILE_NAME), now) {
            Err(WatchError::Missing) => {
                Fixed::read_only(&dir.join(LEGACY_FILE_NAME), now).map(Self::Exact)
            }
            r => r.map(Self::Compressed),
        }
    }

    pub fn series(
        &self,
        recent: Option<&RecentRun>,
        query: &SeriesQuery,
    ) -> crate::history::HistorySeries {
        let entries = match self {
            Self::Exact(entries) => entries,
            Self::Compressed(ring) => return series::series_from_watch_ring(ring, recent, query),
        };
        let key = (query.pid, query.create_time.raw());
        series::series(
            |from| {
                let at = entries.partition_point(|e| e.point.ts < from);
                let start = entries
                    .range(..at)
                    .enumerate()
                    .rev()
                    .filter(|(_, e)| (e.pid, e.created) == key && e.point.has_any_metric())
                    .nth(1)
                    .map_or(0, |(i, _)| i);
                entries
                    .range(start..)
                    .filter(move |e| (e.pid, e.created) == key)
                    .map(|e| &e.point)
            },
            recent,
            query,
        )
    }

    pub fn has_run(&self, key: Key) -> bool {
        match self {
            Self::Exact(entries) => entries.iter().any(|e| (e.pid, e.created) == key),
            Self::Compressed(entries) => entries.has_run(key),
        }
    }

    pub fn has_run_before(&self, key: Key, before: u64) -> bool {
        match self {
            Self::Exact(entries) => entries
                .iter()
                .any(|e| (e.pid, e.created) == key && e.seq < before),
            Self::Compressed(entries) => entries.has_run_before(key, before),
        }
    }

    pub fn collect_latest_for_run(
        &self,
        key: Key,
        before: Option<u64>,
        limit: usize,
    ) -> Vec<Entry> {
        match self {
            Self::Compressed(entries) => entries.collect_latest_for_run(key, before, limit),
            Self::Exact(entries) => {
                let mut out: Vec<_> = entries
                    .iter()
                    .rev()
                    .filter(|e| (e.pid, e.created) == key && before.is_none_or(|seq| e.seq < seq))
                    .take(limit)
                    .copied()
                    .collect();
                out.reverse();
                out
            }
        }
    }

    pub fn summarize_runs(&self, runs: &mut BTreeMap<Key, WatchRun>, active: bool) {
        match self {
            Self::Compressed(entries) => entries.summarize_runs(runs, active),
            Self::Exact(entries) => {
                for e in entries {
                    let run = runs.entry((e.pid, e.created)).or_insert(WatchRun {
                        pid: e.pid,
                        create_time: crate::identity::ProcessBirthMs::from_raw(e.created),
                        first_ts: e.point.ts,
                        last_ts: e.point.ts,
                        points: 0,
                        state: WatchState::Interrupted,
                    });
                    run.last_ts = e.point.ts;
                    run.points += 1;
                    run.state = if !active
                        && matches!(e.point.state, WatchState::Recording | WatchState::Gap)
                    {
                        WatchState::Interrupted
                    } else {
                        e.point.state
                    };
                }
            }
        }
    }
}
