//! Atlas tiles of scaled sprites, set apart on macOS.
use super::{AtlasKey, AtlasTextureKind, AtlasTile, DevicePixels, Size};
use crate::size;
use std::cell::Cell;

/// How far a linear filter reads past a tile.
const BORDER: i32 = 1;

thread_local! {
    /// Where the bordered copy is made, kept for the next one. A chart that
    /// grows is another size with every sample, and the allocator holds on to
    /// the large blocks it cannot use again.
    static SCRATCH: Cell<Vec<u8>> = const { Cell::new(Vec::new()) };
}

impl AtlasKey {
    /// Whether the tile is drawn through a linear filter that reads past it.
    /// Images and icons are drawn at other sizes and between device pixels than
    /// they were made for. The Metal shaders filter them without staying inside
    /// their tile, which shows a line of its neighbor along the edges. Glyphs
    /// are drawn pixel for pixel.
    pub(super) fn is_filtered(&self) -> bool {
        matches!(self, Self::Image(_) | Self::Svg(_))
    }
}

/// Inserts the raster with its edge pixels repeated around it, what a filter
/// clamped to the tile would read there, and gives the raster's own part of
/// the tile.
pub(super) fn bordered(
    raster: Size<DevicePixels>,
    bytes: &[u8],
    kind: AtlasTextureKind,
    insert: impl FnOnce(Size<DevicePixels>, &[u8]) -> anyhow::Result<AtlasTile>,
) -> anyhow::Result<AtlasTile> {
    let texel = match kind {
        AtlasTextureKind::Polychrome => 4,
        _ => 1,
    };
    let (width, height) = (
        raster.width.0.max(0) as usize,
        raster.height.0.max(0) as usize,
    );
    let row = width * texel;
    if row == 0 || height == 0 || bytes.len() < row * height {
        return insert(raster, bytes);
    }
    let border = BORDER as usize;
    let mut out = SCRATCH.take();
    out.clear();
    out.reserve((width + 2 * border) * texel * (height + 2 * border));
    for y in 0..height + 2 * border {
        let y = y.saturating_sub(border).min(height - 1);
        let line = &bytes[y * row..(y + 1) * row];
        (0..border).for_each(|_| out.extend_from_slice(&line[..texel]));
        out.extend_from_slice(line);
        (0..border).for_each(|_| out.extend_from_slice(&line[row - texel..]));
    }
    let grown = |length: DevicePixels| DevicePixels(length.0 + 2 * BORDER);
    let tile = insert(size(grown(raster.width), grown(raster.height)), &out);
    SCRATCH.set(out);
    let mut tile = tile?;
    tile.bounds.origin.x.0 += BORDER;
    tile.bounds.origin.y.0 += BORDER;
    tile.bounds.size = raster;
    Ok(tile)
}
