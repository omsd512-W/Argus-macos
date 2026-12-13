//! How macOS's memory pressure is told: its level's name, colour and meaning.

use argus_core::system::MemoryPressure;
use gpui_kit::gpui::Hsla;

use super::theme::{Palette, label};

fn key(pressure: MemoryPressure) -> &'static str {
    match pressure {
        MemoryPressure::Normal => "normal",
        MemoryPressure::Warning => "warning",
        MemoryPressure::Critical => "critical",
    }
}

pub(super) fn name(pressure: MemoryPressure) -> String {
    label(&format!("performance.memory.pressure.{}", key(pressure)))
}

/// What the level means for the programs running.
pub(super) fn hint(pressure: MemoryPressure) -> String {
    label(&format!(
        "performance.memory.pressure.{}Hint",
        key(pressure)
    ))
}

/// None while nothing is wrong.
pub(super) fn tint(pressure: MemoryPressure, p: &Palette) -> Option<Hsla> {
    match pressure {
        MemoryPressure::Normal => None,
        MemoryPressure::Warning => Some(p.io),
        MemoryPressure::Critical => Some(p.danger),
    }
}
