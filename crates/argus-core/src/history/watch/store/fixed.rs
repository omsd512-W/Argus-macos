//! The original, exact process observation writer. A v1 recording stays v1,
//! even after compression is selected for the next observation.

use super::{
    super::chunks::ChunkedRing,
    legacy::{LEGACY_HEADER, LEGACY_RECORD, legacy_checksum},
    *,
};

pub(super) type Entries = ChunkedRing<Entry, 128>;

pub(in crate::history::watch) struct Fixed {
    file: Locked,
    pub meta: Metadata,
    pub entries: Entries,
    next: u64,
    pub damaged: bool,
    pub generation: u64,
}

impl Fixed {
    pub fn create(path: &Path, meta: Metadata) -> Result<Self, WatchError> {
        validate_meta(&meta)?;
        let encoded = serde_json::to_vec(&meta).map_err(|_| WatchError::Invalid)?;
        if encoded.len() as u64 > LEGACY_HEADER - 16 {
            return Err(WatchError::Invalid);
        }
        let mut opts = OpenOptions::new();
        opts.read(true).write(true).create_new(true);
        let mut file = lock(open_with_share(&mut opts, 1, path).map_err(|_| WatchError::Storage)?)
            .map_err(|_| WatchError::Storage)?;
        let written = (|| -> std::io::Result<()> {
            file.write_all(LEGACY_MAGIC)?;
            file.write_all(&(encoded.len() as u32).to_le_bytes())?;
            file.write_all(&legacy_checksum(&encoded).to_le_bytes())?;
            file.write_all(&encoded)?;
            file.set_len(LEGACY_HEADER)?;
            file.flush()
        })();
        if written.is_err() {
            drop(file);
            let _ = std::fs::remove_file(path);
            return Err(WatchError::Storage);
        }
        Ok(Self {
            file,
            meta,
            entries: Entries::new(),
            next: 1,
            damaged: false,
            generation: 0,
        })
    }

    pub fn open(mut file: Locked, now: i64) -> Result<Self, WatchError> {
        let parsed = Store::parse_legacy_v1(&mut file)?;
        // Scrub damaged or superseded slots on writer reopen, just as on expiry.
        for slot in parsed.invalid {
            write_zeros(
                &mut file,
                LEGACY_HEADER + slot as u64 * LEGACY_RECORD,
                LEGACY_RECORD as usize,
            )
            .map_err(|_| WatchError::Storage)?;
        }
        if !parsed.tail_len.is_multiple_of(LEGACY_RECORD) {
            file.set_len(LEGACY_HEADER + parsed.tail_len / LEGACY_RECORD * LEGACY_RECORD)
                .map_err(|_| WatchError::Storage)?;
        }
        let mut store = Self {
            file,
            meta: parsed.meta,
            entries: Entries::from_vec(parsed.entries),
            next: parsed.next,
            damaged: parsed.damaged,
            generation: 0,
        };
        store.prune(now)?;
        Ok(store)
    }

    pub fn read_only(path: &Path, now: i64) -> Result<Entries, WatchError> {
        let mut opts = OpenOptions::new();
        opts.read(true);
        let mut file = open_with_share(&mut opts, 1 | 2 | 4, path).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                WatchError::Missing
            } else {
                WatchError::Storage
            }
        })?;
        let mut parsed = Store::parse_legacy_v1(&mut file)?;
        parsed
            .entries
            .retain(|e| e.point.ts >= now.saturating_sub(RETENTION_MS));
        Ok(Entries::from_vec(parsed.entries))
    }

    fn offset(seq: u64) -> u64 {
        LEGACY_HEADER + ((seq - 1) % CAPACITY as u64) * LEGACY_RECORD
    }

    pub fn prune(&mut self, now: i64) -> Result<(), WatchError> {
        let cutoff = now.saturating_sub(RETENTION_MS);
        while let Some(old) = self.entries.front().filter(|e| e.point.ts < cutoff) {
            write_zeros(
                &mut self.file,
                Self::offset(old.seq),
                LEGACY_RECORD as usize,
            )
            .map_err(|_| WatchError::Storage)?;
            self.entries.pop_front();
            self.generation = self.generation.wrapping_add(1);
        }
        self.flush()
    }

    pub fn push(&mut self, pid: u32, created: i64, point: &WatchPoint) -> Result<(), WatchError> {
        if pid == 0
            || created <= 0
            || point.ts <= 0
            || self
                .entries
                .back()
                .is_some_and(|last| point.ts < last.point.ts)
            || (point.state != WatchState::Recording && point.has_any_metric())
            || point.cpu.is_some_and(|v| !v.is_finite() || v < 0.)
            || point.gpu.is_some_and(|v| !v.is_finite() || v < 0.)
        {
            return Err(WatchError::Invalid);
        }
        let next = self.next.checked_add(1).ok_or(WatchError::Invalid)?;
        self.prune(point.ts)?;
        let entry = Entry {
            seq: self.next,
            pid,
            created,
            point: CompactPoint::from_watch_point(point),
        };
        self.file
            .seek(SeekFrom::Start(Self::offset(entry.seq)))
            .and_then(|_| self.file.write_all(&entry.encode_legacy_v1()))
            .map_err(|_| WatchError::Storage)?;
        self.next = next;
        while self
            .entries
            .front()
            .is_some_and(|old| next - old.seq > CAPACITY as u64)
        {
            self.entries.pop_front();
        }
        self.entries.push_back(entry);
        self.generation = self.generation.wrapping_add(1);
        Ok(())
    }

    pub fn flush(&mut self) -> Result<(), WatchError> {
        self.file.flush().map_err(|_| WatchError::Storage)
    }
}
