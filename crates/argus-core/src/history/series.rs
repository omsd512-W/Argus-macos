//! Chart series: frames, summaries and live samples in buckets aligned to
//! absolute time, and the gaps between recordings.
use super::*;

/// Bucket widths accepted by the history reader, in ascending milliseconds.
pub const SERIES_BUCKETS_MS: [i64; 16] = [
    1_000, 2_000, 5_000, 10_000, 15_000, 30_000, 60_000, 120_000, 300_000, 600_000, 900_000,
    1_800_000, 3_600_000, 7_200_000, 10_800_000, 21_600_000,
];

#[derive(Debug, Clone, Default, Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Column {
    pub mean: Vec<Option<f64>>,
    pub low: Vec<Option<f64>>,
    pub high: Vec<Option<f64>>,
}
#[derive(Debug, Clone, Default, Serialize, serde::Deserialize)]
#[serde(default)]
pub struct HistorySeries {
    /// UTC midnight of each sealed day contributing to this query, independent of bucket width.
    #[serde(rename = "mergedDays")]
    pub merged_days: Vec<i64>,
    pub bucket: i64,
    pub ts: Vec<i64>,
    pub span: Vec<i64>,
    /// Whether each point is one sample of the last ten minutes, asked for
    /// at one-second buckets: its `span` is the time since the sample
    /// before, a frame or more at a background cadence of 5 s or longer,
    /// yet it averages nothing. Empty while no point is one.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub sample: Vec<bool>,
    pub frame: Vec<i64>,
    pub series: BTreeMap<String, Column>,
    pub peak: Vec<i64>,
    pub gaps: Vec<Gap>,
    pub settled: i64,
}
#[derive(Clone, Copy)]
pub(super) struct Band<N = u32> {
    pub(super) sum: f64,
    pub(super) low: f64,
    pub(super) high: f64,
    pub(super) n: N,
}
impl<N: Default> Default for Band<N> {
    fn default() -> Self {
        Self {
            sum: 0.,
            low: f64::INFINITY,
            high: f64::NEG_INFINITY,
            n: N::default(),
        }
    }
}
impl<N: From<u32> + std::ops::AddAssign> Band<N> {
    pub(super) fn add(&mut self, v: f64) {
        self.add_over(v, 1);
    }

    pub(super) fn add_over(&mut self, v: f64, weight: u32) {
        if weight > 0 && v.is_finite() {
            self.n += N::from(weight);
            self.sum += v * f64::from(weight);
            self.low = self.low.min(v);
            self.high = self.high.max(v);
        }
    }
}
impl Band {
    /// The mean as one value: `-inf` when the channel was not recorded,
    /// NaN when it was but had no finite value.
    pub(super) fn value(&self) -> f64 {
        if self.n > 0 {
            self.sum / f64::from(self.n)
        } else if self.low == f64::NEG_INFINITY {
            f64::NEG_INFINITY
        } else {
            f64::NAN
        }
    }
}
// A stored minute or roll always fits a u32. A query can span 400 days
// (34,560,000,000 ms) and part of a minute's valid coverage.
impl Band<f64> {
    fn fold(&mut self, v: &Band, scale: f64) {
        if v.n > 0 {
            self.n += f64::from(v.n) * scale;
            self.sum += v.sum * scale;
            self.low = self.low.min(v.low);
            self.high = self.high.max(v.high);
        }
    }
}
struct Bucket {
    ts: i64,
    span: i64,
    /// One sample, not a frame or an aggregate (`HistorySeries::sample`).
    sample: bool,
    frame: i64,
    peak: i64,
    max: f64,
    bands: Vec<Band<f64>>,
}
impl Bucket {
    fn new(ts: i64, span: i64, n: usize) -> Self {
        Self {
            ts,
            span,
            sample: false,
            frame: 0,
            peak: 0,
            max: f64::NEG_INFINITY,
            bands: vec![Band::default(); n],
        }
    }
    fn update(&mut self, frame: i64, peak: f64, values: impl Iterator<Item = f64>, weight: u32) {
        if self.frame == 0 {
            self.frame = frame;
        }
        if peak > self.max {
            self.max = peak;
            self.peak = frame;
        }
        for (b, v) in self.bands.iter_mut().zip(values) {
            b.add_over(v, weight);
        }
    }
    fn emit(self, out: &mut HistorySeries, extrema: bool) {
        // Raw samples and clock changes can produce more timestamps than aligned bins.
        if out.ts.len() >= MAX_BUCKETS || (out.ts.len() + 1) * self.bands.len() > MAX_QUERY_CELLS {
            return;
        }
        out.ts.push(self.ts);
        out.span.push(self.span);
        if self.sample || !out.sample.is_empty() {
            out.sample.resize(out.ts.len() - 1, false);
            out.sample.push(self.sample);
        }
        out.frame.push(self.frame);
        out.peak.push(self.peak);
        for (b, (key, col)) in self.bands.into_iter().zip(&mut out.series) {
            // As in minute records, the peak of several intervals is the
            // highest of their peaks.
            col.mean.push((b.n > 0.).then(|| {
                if cfg!(target_os = "macos") && key == "cpuPeak" {
                    b.high
                } else {
                    b.sum / b.n
                }
            }));
            if extrema
                || out.bucket >= 10_000
                || self.span >= MINUTE_MS
                || !col.low.is_empty()
                || (cfg!(target_os = "macos") && out.bucket >= FRAME_MS)
            {
                if col.low.len() + 1 < col.mean.len() {
                    col.low.resize(col.mean.len() - 1, None);
                    col.high.resize(col.mean.len() - 1, None);
                }
                col.low.push(finite(b.low));
                col.high.push(finite(b.high));
            }
        }
    }
}

impl Bucket {
    #[cfg(target_os = "macos")]
    fn include(&mut self, r: &Reading<'_>, ids: &[usize], peak: usize, ms: u32, covered: i64) {
        if let Reading::Minute(_, bands) = r {
            self.update(r.ts(), r.get(peak), std::iter::empty(), 1);
            // Every frame has a CPU peak. Its count is the minute's full
            // weight, in frames in older files and milliseconds in newer
            // ones. Preserve each channel's share in either unit.
            let units = bands
                .get(peak)
                .filter(|b| b.n > 0)
                .map_or(covered as f64, |b| f64::from(b.n));
            let scale = f64::from(ms) / units;
            for (b, &j) in self.bands.iter_mut().zip(ids) {
                if let Some(v) = bands.get(j) {
                    b.fold(v, scale);
                }
            }
        } else {
            self.update(r.ts(), r.get(peak), ids.iter().map(|&j| r.get(j)), ms);
        }
    }

    fn add_minute(
        &mut self,
        m: &minute_v6::V6DecodedSysMinute,
        ids: &[usize],
        peak: usize,
        scale: f64,
    ) {
        let pk = m.bands.get(peak).map_or(f64::NEG_INFINITY, Band::value);
        self.update(m.ts, pk, std::iter::empty(), 1);
        for (band, &id) in self.bands.iter_mut().zip(ids) {
            if let Some(b) = m.bands.get(id) {
                band.fold(b, scale);
            }
        }
    }

    fn fold_roll(&mut self, r: &RollRef, ids: &[usize], sealed: bool) {
        if self.frame == 0 {
            self.frame = r.start_ts;
        }
        if r.max > self.max {
            self.max = r.max;
            self.peak = r.peak;
        }
        for (band, &id) in self.bands.iter_mut().zip(ids) {
            if let Some(b) = r.bands.get(id) {
                band.fold(
                    &b,
                    if cfg!(target_os = "macos") && !sealed {
                        FRAME_MS as f64
                    } else {
                        1.
                    },
                );
            }
        }
    }
}

/// Divide the recorded part of a frame (or an interval in a sealed minute)
/// at the query's boundaries. The query need not start on a five-second tick.
#[cfg(target_os = "macos")]
fn distribute(
    acc: &mut Option<Bucket>,
    out: &mut HistorySeries,
    origin: i64,
    interval: std::ops::Range<i64>,
    mut add: impl FnMut(&mut Bucket, u32),
) {
    let mut at = interval.start;
    let width = out.bucket;
    while at < interval.end {
        let slot = align(at, origin, width);
        let end = interval.end.min(slot.saturating_add(width));
        let bin = bucket_at(acc, out, slot, width, out.series.len());
        add(bin, (end - at) as u32);
        at = end;
    }
}

/// Buckets of `bucket` ms aligned to `origin`, of `bands` channels.
#[derive(Clone, Copy)]
struct Grid {
    bucket: i64,
    origin: i64,
    bands: usize,
}
impl Grid {
    /// The bucket of a frame or minute of `resolution` ms at `ts`: its own
    /// when buckets are finer than that.
    fn bin<'a>(
        self,
        acc: &'a mut Option<Bucket>,
        out: &mut HistorySeries,
        ts: i64,
        resolution: i64,
    ) -> &'a mut Bucket {
        if self.bucket < resolution {
            bucket_at(acc, out, ts, resolution, self.bands)
        } else {
            let ts = align(ts, self.origin, self.bucket);
            bucket_at(acc, out, ts, self.bucket, self.bands)
        }
    }
}

fn bucket_at<'a>(
    acc: &'a mut Option<Bucket>,
    out: &mut HistorySeries,
    ts: i64,
    span: i64,
    n: usize,
) -> &'a mut Bucket {
    if acc.as_ref().is_some_and(|b| b.ts != ts)
        && let Some(b) = acc.take()
    {
        b.emit(out, false);
    }
    acc.get_or_insert_with(|| Bucket::new(ts, span, n))
}

pub(super) fn align(ts: i64, origin: i64, bucket: i64) -> i64 {
    ts.saturating_sub((ts.rem_euclid(bucket) - origin.rem_euclid(bucket)).rem_euclid(bucket))
}

#[cfg(test)]
pub(super) fn gaps(dir: &Path, from: i64, to: i64) -> Vec<Gap> {
    let mut out = Vec::new();
    visit_gaps(dir, &days(dir), from, to, |g| {
        out.push(g);
        out.len() < MAX_BUCKETS
    });
    out
}

pub(super) fn visit_gaps(
    dir: &Path,
    all: &[i64],
    from: i64,
    to: i64,
    mut visit: impl FnMut(Gap) -> bool,
) {
    let first = all.partition_point(|&d| d < from.div_euclid(DAY_MS));
    let end = all.partition_point(|&d| d <= to.div_euclid(DAY_MS));
    let in_range: Vec<(i64, PathBuf, Arc<Index>)> = all
        .get(first..end)
        .unwrap_or_default()
        .iter()
        .filter_map(|&d| {
            let p = day_path(dir, d);
            Some((d, p.clone(), index(&p)?))
        })
        .collect();
    let older = || {
        all[..first]
            .iter()
            .rev()
            .find_map(|&d| index(&day_path(dir, d))?.gap_end())
    };
    let newer = || {
        all[end..]
            .iter()
            .find_map(|&d| index(&day_path(dir, d))?.gap_start())
    };
    visit_gaps_core(dir, &in_range, older, newer, from, to, &mut visit);
}

/// Visits the gaps from `from` to `to`. `loaded` holds the days of the
/// range already loaded, in order; the folder is listed into `entries` (at
/// most once) only for the days they leave out and for the neighbouring
/// days.
fn visit_gaps_loaded(
    dir: &Path,
    entries: &std::cell::OnceCell<Vec<DayEntry>>,
    loaded: &[(i64, PathBuf, Arc<Index>)],
    from: i64,
    to: i64,
    visit: impl FnMut(Gap) -> bool,
) {
    let lo_day = from.div_euclid(DAY_MS);
    let hi_day = to.div_euclid(DAY_MS);
    let listed = || entries.get_or_init(|| day_entries_in(dir, i64::MIN, i64::MAX));
    let within = loaded.first().is_some_and(|x| x.0 >= lo_day)
        && loaded.last().is_some_and(|x| x.0 <= hi_day);
    let has = |day| loaded.binary_search_by_key(&day, |x| x.0).is_ok();
    let reloaded: Vec<(i64, PathBuf, Arc<Index>)>;
    let in_range = if within && hi_day.saturating_sub(lo_day) <= 1 && (lo_day..=hi_day).all(has) {
        loaded
    } else {
        let all = listed();
        let first = all.partition_point(|e| e.day < lo_day);
        let end = all.partition_point(|e| e.day <= hi_day);
        if within && all[first..end].iter().all(|e| has(e.day)) {
            loaded
        } else {
            reloaded = all[first..end]
                .iter()
                .filter_map(|e| match loaded.binary_search_by_key(&e.day, |x| x.0) {
                    Ok(pos) => Some(loaded[pos].clone()),
                    Err(_) => Some((e.day, e.path.clone(), index_entry(e)?)),
                })
                .collect();
            &reloaded
        }
    };
    let older = || {
        let all = listed();
        all[..all.partition_point(|e| e.day < lo_day)]
            .iter()
            .rev()
            .find_map(|e| index_entry(e)?.gap_end())
    };
    let newer = || {
        let all = listed();
        all[all.partition_point(|e| e.day <= hi_day)..]
            .iter()
            .find_map(|e| index_entry(e)?.gap_start())
    };
    visit_gaps_core(dir, in_range, older, newer, from, to, visit);
}

fn visit_gaps_core(
    dir: &Path,
    in_range: &[(i64, PathBuf, Arc<Index>)],
    older: impl Fn() -> Option<Stamp>,
    newer: impl FnOnce() -> Option<Stamp>,
    from: i64,
    to: i64,
    mut visit: impl FnMut(Gap) -> bool,
) {
    let mut prev = None;
    let crossing =
        |a: Option<Stamp>, b: Option<Stamp>| gap(a?, b?).filter(|g| g.from <= to && g.to >= from);
    for (_, _, idx) in in_range {
        if let Some(s) = idx.gap_start() {
            if prev.is_none() && s.ts >= from {
                prev = older();
            }
            if let Some(g) = crossing(prev, Some(s))
                && !visit(g)
            {
                return;
            }
            prev = idx.gap_end();
        }
        let begin = idx.gaps.partition_point(|g| g.to < from);
        for &g in idx.gaps[begin..].iter().take_while(|g| g.from <= to) {
            if !visit(g) {
                return;
            }
        }
    }
    if let Some(a) = prev.or_else(&older).filter(|s| s.ts + s.span <= to) {
        let next = newer();
        let session = live(dir).first.filter(|s| s.ts > a.ts);
        let next = session
            .filter(|s| next.is_none_or(|b| s.ts < b.ts))
            .or(next);
        if let Some(g) = crossing(Some(a), next) {
            visit(g);
        } else if next.is_none() && a.stop == 2 && a.ts + a.span < to {
            visit(Gap {
                from: a.ts + a.span,
                to,
                reason: "off",
            });
        }
    }
}

pub fn series(
    dir: &Path,
    from: i64,
    to: i64,
    bucket: i64,
    origin: i64,
    keys: &[String],
) -> HistorySeries {
    if !SERIES_BUCKETS_MS.contains(&bucket) {
        return HistorySeries {
            bucket,
            settled: from,
            ..Default::default()
        };
    }
    read_series(dir, from, to, bucket, origin, keys)
}

/// A point-limited query uses the final width while the valid time of each
/// channel is still known. A chart's six-hour preset is not a limit here.
pub fn series_for_points(
    dir: &Path,
    from: i64,
    to: i64,
    points: usize,
    keys: &[String],
) -> HistorySeries {
    if !(1..=MAX_BUCKETS).contains(&points) || from >= to || to.abs_diff(from) > 400 * DAY_MS as u64
    {
        return HistorySeries::default();
    }
    let wanted = to.abs_diff(from).div_ceil(points as u64);
    let widths = &SERIES_BUCKETS_MS;
    let index = widths.partition_point(|&ms| ms < wanted as i64);
    let preset = widths[index.min(widths.len() - 1)];
    let width = wanted.div_ceil(preset as u64) as i64 * preset;
    let timed = cfg!(target_os = "macos") && preset >= FRAME_MS;
    let bucket = if timed { width } else { preset };
    let result = read_series(dir, from, to - i64::from(timed), bucket, from, keys);
    if result.ts.len() <= points {
        return result;
    }
    // Raw, subsecond samples can outnumber their bins. The end point
    // belongs to the final group. Windows keeps its sample-count means.
    let mut out = HistorySeries {
        bucket: width,
        series: keys
            .iter()
            .cloned()
            .map(|k| (k, Column::default()))
            .collect(),
        gaps: result.gaps,
        settled: result.settled,
        merged_days: result.merged_days,
        ..Default::default()
    };
    let mut acc: Option<Bucket> = None;
    for (i, &ts) in result.ts.iter().enumerate() {
        let group = ts.max(from).abs_diff(from) / width as u64;
        let at = from + (group.min(points as u64 - 1) as i64) * width;
        if acc.as_ref().is_some_and(|b| b.ts != at)
            && let Some(b) = acc.take()
        {
            b.emit(&mut out, true);
        }
        let bin = acc.get_or_insert_with(|| Bucket::new(at, width, result.series.len()));
        let peak = result
            .series
            .get("cpuPeak")
            .and_then(|col| col.mean[i])
            .unwrap_or(0.);
        bin.update(
            result.frame[i],
            peak,
            result
                .series
                .values()
                .map(|c| c.mean[i].unwrap_or(f64::NAN)),
            1,
        );
        for (b, c) in bin.bands.iter_mut().zip(result.series.values()) {
            if let Some(high) = c.high.get(i).copied().flatten() {
                b.high = b.high.max(high);
            }
            if let Some(low) = c.low.get(i).copied().flatten() {
                b.low = b.low.min(low);
            }
        }
    }
    if let Some(b) = acc {
        b.emit(&mut out, true);
    }
    out
}

fn read_series(
    dir: &Path,
    from: i64,
    to: i64,
    bucket: i64,
    origin: i64,
    keys: &[String],
) -> HistorySeries {
    let _read = maintenance::PUBLICATION
        .read()
        .unwrap_or_else(|e| e.into_inner());
    if keys.len() > MAX_CHANNELS || keys.iter().any(|k| k.len() > MAX_METADATA_BYTES) {
        return HistorySeries {
            bucket,
            settled: from,
            ..Default::default()
        };
    }
    let mut out = HistorySeries {
        bucket,
        settled: from,
        series: keys
            .iter()
            .cloned()
            .map(|k| (k, Column::default()))
            .collect(),
        ..Default::default()
    };
    if to < from {
        return out;
    }
    let first = align(from, origin, bucket);
    let buckets = align(to, origin, bucket).abs_diff(first) / bucket as u64 + 1;
    if buckets > MAX_BUCKETS as u64 || buckets * out.series.len() as u64 > MAX_QUERY_CELLS as u64 {
        return out;
    }
    let live = live(dir);
    // A sample may cover several completed frames on macOS. Use the exact
    // same source as the moment query for those, even in the last ten minutes.
    let settled = live.open_frame.filter(|_| bucket >= FRAME_MS);
    let cut = settled.unwrap_or_else(|| {
        live.samples
            .front()
            .map(|s| {
                if !live.evicted && bucket <= FRAME_MS {
                    return s.ts;
                }
                let width = if bucket == 2_000 {
                    10_000
                } else {
                    bucket.max(FRAME_MS)
                };
                align(s.ts.saturating_add(width - 1), origin, width)
            })
            .unwrap_or(i64::MAX)
    });
    let need_gaps = !live.samples.front().is_some_and(|s| s.ts < from);
    // Windows of up to two days (an hour, a day) load those days by name:
    // the folder, with up to months of days, is listed only when the gaps
    // need the days around them.
    let lazy_entries: std::cell::OnceCell<Vec<DayEntry>> = std::cell::OnceCell::new();
    let range_days: Vec<(i64, PathBuf, Arc<Index>)> = if first < cut {
        let limit = to.min(cut.saturating_sub(1));
        let lo_day = first.div_euclid(DAY_MS);
        let hi_day = limit.div_euclid(DAY_MS);
        if hi_day.saturating_sub(lo_day) <= 1
            && let Some(warm) = try_load_warm_sealed_days(dir, lo_day, hi_day)
        {
            warm
        } else if need_gaps || hi_day.saturating_sub(lo_day) <= 1 {
            let entries = lazy_entries.get_or_init(|| day_entries_in(dir, i64::MIN, i64::MAX));
            let s = entries.partition_point(|e| e.day < lo_day);
            let e = entries.partition_point(|e| e.day <= hi_day);
            load_day_entries(&entries[s..e])
        } else {
            indexes_in(dir, lo_day, hi_day)
        }
    } else {
        Vec::new()
    };

    let keys: Vec<_> = out.series.keys().cloned().collect();
    let grid = Grid {
        bucket,
        origin,
        bands: keys.len(),
    };
    let mut acc: Option<Bucket> = None;
    let indices = |catalog: &Catalog| {
        keys.iter()
            .map(|k| catalog.by_key.get(k).copied().unwrap_or(usize::MAX))
            .collect::<Vec<_>>()
    };
    if first < cut {
        let limit = to.min(cut.saturating_sub(1));
        for (day, path, idx) in &range_days {
            let day = *day;
            let sealed = idx.is_sealed();
            let resolution = if sealed { MINUTE_MS } else { FRAME_MS };
            let raw = bucket < resolution;
            let first_ts = if sealed && bucket < MINUTE_MS {
                align(first, 0, MINUTE_MS)
            } else if cfg!(target_os = "macos") && !raw {
                first.saturating_sub(resolution - 1)
            } else {
                first
            };
            let range = idx.range(day, first_ts, limit);
            if range.is_empty() {
                continue;
            }
            if sealed {
                out.merged_days.push(day * DAY_MS);
            }
            let ids = indices(&idx.catalog);
            let peak = idx
                .catalog
                .by_key
                .get("cpuPeak")
                .copied()
                .unwrap_or(usize::MAX);
            // Raw frames' values come in this order: the keys, then the peak.
            let want: Vec<usize> = ids.iter().copied().chain([peak]).collect();
            let raw_frames = |range: std::ops::Range<usize>,
                              acc: &mut Option<Bucket>,
                              out: &mut HistorySeries| {
                let read = || DayRead::by_frames(path, idx.clone(), range.clone(), false);
                if idx.version == VERSION {
                    let mut visit = |ts: i64, span: i64, values: &[f64]| {
                        if bucket < FRAME_MS && ts < from {
                            return;
                        }
                        let (vals, pk) = values.split_at(ids.len());
                        #[cfg(target_os = "macos")]
                        if !raw {
                            let interval = ts.max(first)..(ts + span).min(limit.saturating_add(1));
                            distribute(acc, out, origin, interval, |bin, ms| {
                                bin.update(ts, pk[0], vals.iter().copied(), ms);
                            });
                            return;
                        }
                        let bin = grid.bin(acc, out, ts, FRAME_MS);
                        if cfg!(target_os = "macos") {
                            bin.span = span;
                        }
                        bin.update(ts, pk[0], vals.iter().copied(), 1);
                    };
                    if !idx.try_visit_cached_v5_system_frames(range.clone(), &want, &mut visit)
                        && let Some(d) = read()
                    {
                        d.visit_v5_system_frames(&want, visit);
                    }
                    return;
                }
                if idx.version == MINUTE_VERSION {
                    let mut visit = |m: &minute_v6::V6DecodedSysMinute| {
                        #[cfg(target_os = "macos")]
                        if !raw {
                            let covered = m.coverage.iter().map(|&(a, b)| b - a).sum::<i64>();
                            let units = m
                                .bands
                                .get(peak)
                                .filter(|b| b.n > 0)
                                .map_or(covered as f64, |b| f64::from(b.n));
                            for &(a, b) in &m.coverage {
                                let interval = a.max(first)..b.min(limit.saturating_add(1));
                                distribute(acc, out, origin, interval, |bin, ms| {
                                    bin.add_minute(m, &ids, peak, f64::from(ms) / units);
                                });
                            }
                            return;
                        }
                        grid.bin(acc, out, m.ts, MINUTE_MS)
                            .add_minute(m, &ids, peak, 1.);
                    };
                    if !idx.try_visit_cached_v6_system_minutes(range.clone(), &mut visit)
                        && let Some(d) = read()
                    {
                        d.visit_v6_system_minutes(visit);
                    }
                    return;
                }
                let Some(d) = read() else {
                    return;
                };
                let resolution = if sealed { MINUTE_MS } else { FRAME_MS };
                for i in d.range.clone() {
                    let Some(r) = d.row(i) else { continue };
                    let ts = r.ts();
                    if raw && ts < from && !sealed {
                        continue;
                    }
                    #[cfg(target_os = "macos")]
                    if !raw {
                        let mut add = |a: i64, b: i64, covered: i64| {
                            let span = a.max(first)..b.min(limit.saturating_add(1));
                            distribute(acc, out, origin, span, |bin, ms| {
                                bin.include(&r, &ids, peak, ms, covered)
                            });
                        };
                        if sealed {
                            let Some(minute) = d.minute(i) else { continue };
                            let covered = minute.intervals().map(|(a, b)| b - a).sum();
                            for (a, b) in minute.intervals() {
                                add(a, b, covered);
                            }
                        } else {
                            add(ts, ts + r.span(), r.span());
                        }
                        continue;
                    }
                    let bin = bucket_at(
                        acc,
                        out,
                        if raw { ts } else { align(ts, origin, bucket) },
                        if !raw {
                            bucket
                        } else if cfg!(target_os = "macos") {
                            r.span()
                        } else {
                            resolution
                        },
                        keys.len(),
                    );
                    if let Reading::Minute(_, bands) = &r {
                        bin.update(ts, r.get(peak), std::iter::empty(), 1);
                        for (b, j) in bin.bands.iter_mut().zip(&ids) {
                            if let Some(v) = bands.get(*j) {
                                b.fold(v, 1.);
                            }
                        }
                    } else {
                        bin.update(ts, r.get(peak), ids.iter().map(|&j| r.get(j)), 1);
                    }
                }
            };
            let mut cursor = range.start;
            if bucket >= ROLL_MS {
                for summary in &idx.summaries {
                    if summary.first < cursor || summary.last > range.end {
                        continue;
                    }
                    let ts = align(summary.start_ts, origin, bucket);
                    if align(summary.last_ts, origin, bucket) != ts {
                        continue;
                    }
                    // The on-disk roll is a sum over frames, not milliseconds.
                    // It is exact only for complete, equally long frames.
                    if cfg!(target_os = "macos")
                        && (summary.start_ts < first
                            || summary.last_ts + resolution > limit.saturating_add(1)
                            || summary.last_ts + resolution > ts.saturating_add(bucket)
                            || (!sealed
                                && (summary.last_ts - summary.start_ts + FRAME_MS
                                    != (summary.last - summary.first) as i64 * FRAME_MS
                                    || summary.start_ts.rem_euclid(FRAME_MS) != 0
                                    || idx.gaps.iter().any(|g| {
                                        g.from < summary.last_ts + FRAME_MS
                                            && g.to > summary.start_ts
                                    })
                                    || (summary.last == idx.frame_len()
                                        && idx.last.is_none_or(|s| s.span != FRAME_MS)))))
                    {
                        continue;
                    }
                    raw_frames(cursor..summary.first, &mut acc, &mut out);
                    bucket_at(&mut acc, &mut out, ts, bucket, keys.len())
                        .fold_roll(summary, &ids, sealed);
                    cursor = summary.last;
                }
            }
            raw_frames(cursor..range.end, &mut acc, &mut out);
        }
    }
    let mut last_catalog = None;
    let mut ids = Vec::new();
    let mut peak = usize::MAX;
    for s in live.samples.iter().filter(|s| {
        let start = if settled.is_some() {
            s.ts.saturating_sub(s.span).max(s.slot)
        } else {
            s.ts
        };
        s.ts >= first.max(cut) && start <= to
    }) {
        if bucket == 1000 && s.ts < from {
            continue;
        }
        if last_catalog.is_none_or(|c| !Arc::ptr_eq(c, s.catalog)) {
            let lookup = |key: &str| {
                s.catalog
                    .iter()
                    .position(|c| c.key == key)
                    .unwrap_or(usize::MAX)
            };
            ids = keys.iter().map(|k| lookup(k)).collect();
            peak = lookup("cpuPeak");
            last_catalog = Some(s.catalog);
        }
        let raw = bucket == 1000;
        let frame = if live.frames.binary_search(&s.slot).is_ok() {
            s.slot
        } else {
            0
        };
        let get = |i| s.get(i).unwrap_or(f64::NAN);
        #[cfg(target_os = "macos")]
        if settled.is_some() {
            // Only the time in the open frame is not yet on disk.
            let begin = s.ts.saturating_sub(s.span).max(s.slot).max(first);
            let end = s.ts.min(to.saturating_add(1));
            distribute(&mut acc, &mut out, origin, begin..end, |bin, ms| {
                bin.update(frame, get(peak), ids.iter().map(|&j| get(j)), ms);
            });
            continue;
        }
        let bin = bucket_at(
            &mut acc,
            &mut out,
            if raw {
                s.ts
            } else {
                align(s.ts, origin, bucket)
            },
            if raw { s.span } else { bucket },
            keys.len(),
        );
        bin.sample = raw;
        bin.update(frame, get(peak), ids.iter().map(|&j| get(j)), 1);
    }
    if let Some(b) = acc {
        b.emit(&mut out, false);
    }
    if need_gaps {
        visit_gaps_loaded(dir, &lazy_entries, &range_days, from, to, |g| {
            out.gaps.push(g);
            out.gaps.len() < MAX_BUCKETS
        });
    }
    for g in live.gaps.iter().filter(|g| g.from <= to && g.to >= from) {
        if out.gaps.last().is_none_or(|last| last.to < g.to) {
            out.gaps.push(*g);
        }
    }
    let latest = live.samples.back().map(|s| s.slot).unwrap_or(to);
    out.settled = align(latest.min(to), origin, bucket).max(first);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::tests::{snapshot, temp_dir};

    #[test]
    fn a_bucket_holds_four_hundred_days_of_milliseconds() {
        let mut bucket = Bucket::new(0, 400 * DAY_MS, 1);
        for day in 0..400 {
            bucket.update(
                day * DAY_MS,
                80.,
                [if day < 300 { 10. } else { 50. }].into_iter(),
                DAY_MS as u32,
            );
        }
        let mut result = HistorySeries {
            series: [("cpu".to_string(), Column::default())].into(),
            ..Default::default()
        };
        bucket.emit(&mut result, true);
        assert_eq!(result.series["cpu"].mean, [Some(20.)]);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn minutes_counted_in_frames_and_in_milliseconds_keep_their_relative_time() {
        let band = |n: u32, v: f64| Band {
            n,
            sum: f64::from(n) * v,
            low: v,
            high: v,
        };
        // A full legacy minute of twelve frames at 10 percent; the
        // second channel was measured for just half of those frames.
        let old = Reading::Minute(0, vec![band(12, 10.), band(12, 10.), band(6, 10.)]);
        let new = Reading::Minute(MINUTE_MS, vec![band(60_000, 70.); 3]);
        let mut b = Bucket::new(0, 2 * MINUTE_MS, 2);
        for r in [old, new] {
            b.include(&r, &[1, 2], 0, 60_000, MINUTE_MS);
        }
        let means: Vec<_> = b.bands.iter().map(|v| v.sum / v.n).collect();
        assert_eq!(means, [40., 50.]);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_sparse_channel_keeps_its_weight_across_minutes() {
        let dir = temp_dir("series-sparse");
        let start = 20_737 * DAY_MS;
        let mut rec = HistoryRecorder::new(dir.clone());
        for frame in 0..=24 {
            let mut s = snapshot(start + frame * FRAME_MS, 10., vec![]);
            s.hardware.cpu_mhz = match frame {
                0..6 => Some(1000),
                12..24 => Some(2500),
                _ => None,
            };
            rec.record(&s);
        }
        rec.stop(false);
        let check = || {
            let out = series_for_points(&dir, start, start + 120_000, 1, &["cpuClock".to_string()]);
            assert_eq!(out.series["cpuClock"].mean, [Some(2000.)]);
            assert_eq!(out.series["cpuClock"].high, [Some(2500.)]);
        };
        check();
        minute::merge(&dir, start / DAY_MS, 20).unwrap();
        check();
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn aggregate_queries_take_the_overlap_of_the_last_live_reading() {
        let base = 20_737 * DAY_MS;
        let dir = temp_dir("live-edge");
        let mut rec = HistoryRecorder::new(dir.clone());
        rec.awake_all_along = true;
        rec.clock_is_live = true;
        rec.ends_at = Some(base + 4_000);
        for (at, cpu) in [(0, 0.), (2_000, 0.), (4_000, 80.)] {
            rec.record(&snapshot(base + at, cpu, vec![]));
        }
        let query =
            |end| series_for_points(&dir, base, base + end, 1, &["cpu".into(), "cpuPeak".into()]);
        // The final sample describes [2s, 4s). At 3s use only its first second.
        assert_eq!(query(3_000).series["cpu"].mean, [Some(80. / 3.)]);
        let live = query(4_000);
        assert_eq!(live.series["cpu"].mean, [Some(40.)]);
        assert_eq!(live.series["cpuPeak"].mean, [Some(80.)]);
        // A one-second query asks for the samples themselves.
        let raw = series(&dir, base, base + 3_999, 1_000, base, &["cpu".into()]);
        assert_eq!(raw.ts, [base, base + 2_000]);
        rec.stop(false);
        assert_eq!(query(4_000).series["cpu"].mean, live.series["cpu"].mean);
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn long_queries_skip_gaps_in_the_denominator() {
        let base = 20_737 * DAY_MS;
        let dir = temp_dir("long-gap");
        let mut rec = HistoryRecorder::new(dir.clone());
        for (at, cpu) in [
            (0, 10.),
            (5_000, 10.),
            (10_000, 10.),
            (399 * DAY_MS, 90.),
            (399 * DAY_MS + 5_000, 90.),
        ] {
            rec.record(&snapshot(base + at, cpu, vec![]));
        }
        rec.stop(false);
        let out = series_for_points(
            &dir,
            base,
            base + 399 * DAY_MS + 5_000,
            1,
            &["cpu".into(), "cpuPeak".into()],
        );
        assert_eq!(out.series["cpu"].mean, [Some(30.)]);
        assert_eq!(out.series["cpuPeak"].mean, [Some(90.)]);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn live_cutover_owns_whole_buckets_and_alignment_survives_panning() {
        let dir = temp_dir("live-cut");
        let base = 20_737 * DAY_MS;
        let mut rec = HistoryRecorder::new(dir.clone());
        for i in 0..618 {
            rec.record(&snapshot(base + i * 1000, i as f32, vec![]));
        }
        let keys = ["cpu".into()];
        let a = series(&dir, base, base + 40_999, 1000, base, &keys);
        assert_eq!(
            &a.ts[..5],
            &[
                base,
                base + 5000,
                base + 10_000,
                base + 15_000,
                base + 20_000
            ]
        );
        assert_eq!(&a.span[..5], &[5000, 5000, 5000, 5000, 1000]);
        // Recorded frames before the cut, the samples themselves after it.
        assert_eq!(&a.sample[..5], &[false, false, false, false, true]);
        assert_eq!(
            &a.series["cpu"].mean[..5],
            &[Some(2.), Some(7.), Some(12.), Some(17.), Some(20.)]
        );
        assert_eq!(a.ts[5], base + 21000);
        let a = series(&dir, base + 31_400, base + 59_999, 10_000, base, &keys);
        let b = series(&dir, base + 38_000, base + 59_999, 10_000, base, &keys);
        assert!(a.sample.is_empty());
        assert_eq!(a.ts, b.ts);
        assert_eq!(a.series["cpu"].mean, b.series["cpu"].mean);
        assert_eq!(a.series["cpu"].low[0], Some(30.));
        assert_eq!(a.series["cpu"].high[0], Some(39.));
        let fresh = series(&dir, base + 615_000, base + 617_000, 1000, base, &keys);
        assert_eq!(fresh.frame, vec![0; 3]);
        assert_eq!(fresh.settled, base + 615_000);
        rec.clear().unwrap();
        assert!(
            series(&dir, base, base + 617_000, 1000, base, &keys)
                .ts
                .is_empty()
        );
        drop(rec);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn samples_a_background_cadence_apart_stay_samples() {
        let dir = temp_dir("slow-samples");
        let base = 20_737 * DAY_MS;
        let mut rec = HistoryRecorder::new(dir.clone());
        // Minimized at 5 s: the sampler wakes a little early or late.
        let mut at = base;
        for (i, step) in [0, 5003, 4998, 5003, 4998].into_iter().enumerate() {
            at += step;
            rec.record(&snapshot(at, i as f32, vec![]));
        }
        let keys = ["cpu".into()];
        // Each spans the time since the one before, a frame or more, and
        // stays one sample rather than reading as an average.
        let raw = series(&dir, base, at + 999, 1000, base, &keys);
        assert_eq!(raw.span, vec![1000, 5003, 4998, 5003, 4998]);
        assert_eq!(raw.sample, vec![true; 5]);
        let frames = series(&dir, base, at + 4999, 5000, base, &keys);
        assert!(frames.sample.is_empty());
        drop(rec);
        fs::remove_dir_all(dir).unwrap();
    }
}
