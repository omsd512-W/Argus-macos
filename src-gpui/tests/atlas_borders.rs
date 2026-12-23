//! The Metal shaders filter images and icons without staying inside their tile:
//! the tile's own edge pixels have to surround it, not its neighbor's.
#![cfg(target_os = "macos")]

use gpui_kit::gpui::{
    AtlasBackend, AtlasState, AtlasTextureId, AtlasTextureKind, AtlasTile, Bounds, DevicePixels,
    RenderImage, RenderImageParams, Size, TileId, point, size,
};
use std::{borrow::Cow, sync::Arc};

/// Keeps what was uploaded, at 10 by 20 in the atlas.
#[derive(Default)]
struct Uploads(Vec<(Size<DevicePixels>, Vec<u8>)>);

impl AtlasBackend for Uploads {
    fn insert(
        &mut self,
        kind: AtlasTextureKind,
        is_image: bool,
        size: Size<DevicePixels>,
        bytes: &[u8],
    ) -> anyhow::Result<AtlasTile> {
        assert!(is_image);
        self.0.push((size, bytes.to_vec()));
        Ok(AtlasTile {
            texture_id: AtlasTextureId { index: 0, kind },
            tile_id: TileId(1),
            padding: 0,
            bounds: Bounds::new(point(DevicePixels(10), DevicePixels(20)), size),
        })
    }

    fn remove(&mut self, _: AtlasTile) {}

    fn texture_bytes(&self, _: AtlasTextureId) -> usize {
        self.0.iter().map(|(_, bytes)| bytes.len()).sum()
    }
}

#[test]
fn an_images_tile_is_surrounded_by_its_own_edges() {
    let pixels: Vec<u8> = (1..=2u8).flat_map(|value| [value; 4]).collect();
    let image = image::RgbaImage::from_raw(2, 1, pixels.clone()).unwrap();
    let image = Arc::new(RenderImage::new(vec![image::Frame::new(image)]));
    let key = RenderImageParams {
        image_id: image.id,
        frame_index: 0,
    };
    let mut atlas = AtlasState::new(Uploads::default());
    let raster = size(DevicePixels(2), DevicePixels(1));
    let mut tile = || {
        atlas
            .get_or_insert_with(key.clone().into(), &mut || {
                Ok(Some((raster, Cow::Borrowed(&pixels))))
            })
            .unwrap()
            .unwrap()
    };
    let first = tile();
    assert_eq!(
        first.bounds,
        Bounds::new(point(DevicePixels(11), DevicePixels(21)), raster)
    );
    // The same one again, not moved in once more.
    assert_eq!(tile().bounds, first.bounds);
    let [(uploaded, bytes)] = atlas.backend.0.as_slice() else {
        panic!("one upload");
    };
    assert_eq!(*uploaded, size(DevicePixels(4), DevicePixels(3)));
    let row: Vec<u8> = [1, 1, 2, 2u8]
        .iter()
        .flat_map(|value| [*value; 4])
        .collect();
    assert_eq!(*bytes, row.repeat(3));
}
