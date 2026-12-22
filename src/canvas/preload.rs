//! The tiles of every layer, read off the UI thread before the canvas is
//! first filled: reading them on the first render froze the editor.

use std::collections::HashMap;

use pulsar_image_format::model::Layer;

use crate::state::SharedPif;

/// Painted tiles by (layer id, x, y). A tile that is not here is transparent.
pub type Tiles = HashMap<(String, u32, u32), Vec<u8>>;

const TILE_SIZE: u32 = 256;

/// Read every painted tile, and count those that could not be read. The
/// document is locked one tile at a time.
pub fn read_tiles(pif: &SharedPif) -> (Tiles, usize) {
    let (width, height, layers) = {
        let pif = pif.read();
        let manifest = pif.manifest();
        let layers: Vec<String> = manifest
            .layers
            .iter()
            .filter_map(|layer| match layer {
                Layer::Raster { id, .. } => Some(id.clone()),
                Layer::Vector { .. } => None,
            })
            .collect();
        (manifest.canvas.width, manifest.canvas.height, layers)
    };
    let mut tiles = Tiles::new();
    let mut failed = 0;
    for id in layers {
        for ty in 0..height.div_ceil(TILE_SIZE) {
            for tx in 0..width.div_ceil(TILE_SIZE) {
                let read = pif.read().load_raster_tile(&id, tx, ty);
                match read {
                    Ok(data) if data.iter().any(|&b| b != 0) => {
                        tiles.insert((id.clone(), tx, ty), data);
                    }
                    Ok(_) => {}
                    Err(error) => {
                        tracing::warn!("[matter] tile {tx},{ty} of layer {id}: {error}");
                        failed += 1;
                    }
                }
            }
        }
    }
    (tiles, failed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::Document;

    #[test]
    fn only_painted_tiles_are_kept() {
        let document = Document::new(512, 512).unwrap();
        let layer = document.active_layer().unwrap().to_string();
        let mut painted = HashMap::new();
        painted.insert((layer.clone(), 1, 0), vec![255u8; 256 * 256 * 4]);
        document.pif.write().commit_changes(painted).unwrap();

        let (tiles, failed) = read_tiles(&document.pif_handle());
        assert_eq!(failed, 0);
        assert_eq!(tiles.keys().collect::<Vec<_>>(), [&(layer, 1, 0)]);
    }
}
