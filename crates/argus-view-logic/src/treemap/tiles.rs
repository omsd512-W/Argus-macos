//! What the distribution view draws: one block for each program's row of the
//! process list, and neutral blocks for the rest of the machine, so that the
//! areas add up to the whole.
//!
//! The rows are the ones `model::process_rows` builds for the view, so a block
//! has its row's key, name and members, and the search, the filters and the
//! grouping by user apply to it as they do to the list.

use argus_core::{ProcessRow, Snapshot};

use crate::columns::ProcessColumn;
use crate::model::Row;

/// How heavy a block must be, as a share of the heaviest, to be drawn on its
/// own; lighter ones are gathered in one.
const MIN_SHARE: f64 = 0.004;

/// What the blocks are measured in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Metric {
    /// Percent of the machine's processor time, 0–100.
    Cpu,
    /// The process list's memory column (physical footprint on macOS), in bytes.
    Memory,
}

impl Metric {
    /// One process's share, nothing for a reading that is not a number.
    fn weight(self, p: &ProcessRow) -> f64 {
        let column = match self {
            Metric::Cpu => ProcessColumn::Cpu,
            Metric::Memory => ProcessColumn::Mem,
        };
        column.process_metric(p).unwrap_or_default().max(0.)
    }
}

/// What a block stands for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Share {
    /// The program of the row at this index.
    Program(usize),
    /// The programs a search or a filter leaves out of the list.
    Filtered,
    /// Memory in use beyond the programs' reported footprints.
    Unattributed,
    /// Processor time no process used, or memory available.
    Idle,
    /// The blocks too light to draw on their own, and how many processes
    /// they gather.
    Other(usize),
}

/// One block: what it stands for and its share, in the metric's own unit.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Block {
    pub share: Share,
    /// Area in the layout, adjusted for overlaps between process readings.
    pub weight: f64,
    /// The measured value the process list shows, before scaling the area.
    pub reading: f64,
}

impl Block {
    fn new(share: Share, reading: f64) -> Self {
        Self {
            share,
            weight: reading,
            reading,
        }
    }
}

/// One sample's blocks and the row indices they expose. Both panels can
/// show the same program. Keyboard traversal visits it once, in list order.
#[derive(Default)]
pub struct Panels {
    panels: Vec<(Metric, Vec<Block>)>,
    visible: Vec<usize>,
}

impl Panels {
    pub fn new(rows: &[Row], snapshot: &Snapshot, metrics: &[Metric]) -> Self {
        let mut panels = Vec::with_capacity(metrics.len());
        let mut visible = Vec::new();
        for &metric in metrics {
            let panel = blocks(rows, snapshot, metric);
            for block in &panel {
                if let Share::Program(index) = block.share {
                    visible.push(index);
                }
            }
            panels.push((metric, panel));
        }
        visible.sort_unstable();
        visible.dedup();
        Self { panels, visible }
    }

    pub fn blocks(&self, metric: Metric) -> &[Block] {
        self.panels
            .iter()
            .find(|(shown, _)| *shown == metric)
            .map_or(&[], |(_, blocks)| blocks.as_slice())
    }

    pub fn visible_rows(&self) -> &[usize] {
        &self.visible
    }
}

/// The blocks of `rows` (`model::process_rows`, of the treemap) and of what
/// is left of the machine: programs from the heaviest down, neutral ones last.
pub fn blocks(rows: &[Row], snapshot: &Snapshot, metric: Metric) -> Vec<Block> {
    let mut left_out = vec![true; snapshot.processes.len()];
    let mut programs: Vec<(usize, f64)> = Vec::with_capacity(rows.len());
    for (index, row) in rows.iter().enumerate() {
        // Headings gather other rows; a search unfolds the processes and
        // windows it found below the program's own row.
        if row.section.is_some() || row.depth > 0 || row.window().is_some() {
            continue;
        }
        for &member in row.member_indices() {
            if let Some(left_out) = left_out.get_mut(member as usize) {
                *left_out = false;
            }
        }
        let weight: f64 = row.members().map(|p| metric.weight(p)).sum();
        if weight > 0. {
            programs.push((index, weight));
        }
    }
    programs.sort_by(|a, b| {
        b.1.total_cmp(&a.1)
            .then_with(|| rows[a.0].key.cmp(&rows[b.0].key))
    });
    let mut blocks: Vec<Block> = programs
        .into_iter()
        .map(|(index, weight)| Block::new(Share::Program(index), weight))
        .collect();
    // What the list leaves out is still in use: without a block of its own it
    // would pass for idle, or stretch the blocks that are left.
    let filtered: f64 = snapshot
        .processes
        .iter()
        .zip(&left_out)
        .filter(|(_, left_out)| **left_out)
        .map(|(p, _)| metric.weight(p))
        .sum();
    blocks.push(Block::new(Share::Filtered, filtered));

    let (in_use, idle) = match metric {
        Metric::Cpu => (100., None),
        Metric::Memory => {
            let total = snapshot.system.mem_total as f64;
            let available = (snapshot.system.mem_available as f64).min(total);
            (total - available, Some(available))
        }
    };
    let attributed: f64 = blocks.iter().map(|block| block.weight).sum();
    // Physical footprints can overlap and can include compressed pages.
    // Samples also span slightly different times. Scale only the areas.
    if attributed > in_use && (metric == Metric::Cpu || snapshot.system.mem_total > 0) {
        for block in &mut blocks {
            block.weight *= in_use / attributed;
        }
    }
    let rest = (in_use - attributed).max(0.);
    match idle {
        None => blocks.push(Block::new(Share::Idle, rest)),
        Some(available) => blocks.extend([
            Block::new(Share::Unattributed, rest),
            Block::new(Share::Idle, available),
        ]),
    }
    gather_light(blocks, rows)
}

/// Gathers the blocks too light to draw into one: dropping them would hand
/// their area to the others.
fn gather_light(mut blocks: Vec<Block>, rows: &[Row]) -> Vec<Block> {
    let heaviest = blocks.iter().map(|block| block.weight).fold(0., f64::max);
    let (mut weight, mut reading, mut members) = (0., 0., 0);
    blocks.retain(|block| {
        let light = block.weight < heaviest * MIN_SHARE;
        if light {
            weight += block.weight;
            reading += block.reading;
            if let Share::Program(index) = block.share {
                members += rows[index].member_count();
            }
        }
        !light && block.weight > 0.
    });
    if weight > 0. {
        blocks.push(Block {
            share: Share::Other(members),
            weight,
            reading,
        });
    }
    blocks
}

#[cfg(test)]
mod tests;
