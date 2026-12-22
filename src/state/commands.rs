//! Command implementations for undo/redo
//!
//! Commands mutate through [`SharedPif::write`], so every execute/undo/redo
//! bumps the document revision.

use super::document::SharedPif;
use super::history::{Command, CommandError, CommandResult};
use pulsar_image_format::model::Layer;
use std::collections::HashMap;

// Others may edit the same layers, so an undo puts back only what its command
// changed and that is still as the command left it.

fn layer_id(layer: &Layer) -> &str {
    match layer {
        Layer::Raster { id, .. } | Layer::Vector { id, .. } => id,
    }
}

fn position(layers: &[Layer], id: &str) -> Option<usize> {
    layers.iter().position(|layer| layer_id(layer) == id)
}

/// Paint stroke command — stores full before/after tile snapshots so the
/// stroke can be undone/redone without re-rasterizing.
pub struct PaintStrokeCommand {
    pif: SharedPif,
    /// (layer_id, tile_x, tile_y) → pixel data
    tiles_before: HashMap<(String, u32, u32), Vec<u8>>,
    tiles_after: HashMap<(String, u32, u32), Vec<u8>>,
}

impl PaintStrokeCommand {
    /// Construct from already-applied tile snapshots.
    /// The caller is responsible for having already written `tiles_after`
    /// to PIF via `commit_changes`; this command only handles undo/redo.
    pub fn from_tiles(
        pif: SharedPif,
        tiles_before: HashMap<(String, u32, u32), Vec<u8>>,
        tiles_after: HashMap<(String, u32, u32), Vec<u8>>,
    ) -> Self {
        Self {
            pif,
            tiles_before,
            tiles_after,
        }
    }
}

impl std::fmt::Debug for PaintStrokeCommand {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PaintStrokeCommand")
            .field("tile_count", &self.tiles_after.len())
            .finish()
    }
}

impl Command for PaintStrokeCommand {
    fn execute(&mut self) -> CommandResult<()> {
        self.pif
            .write()
            .commit_changes(self.tiles_after.clone())
            .map_err(|e| CommandError::ExecutionFailed(e.to_string()))
    }

    fn undo(&mut self) -> CommandResult<()> {
        self.pif
            .write()
            .commit_changes(self.tiles_before.clone())
            .map_err(|e| CommandError::UndoFailed(e.to_string()))
    }

    fn description(&self) -> String {
        rust_i18n::t!("Matter.Command.PaintStroke").to_string()
    }
}

/// Create layer command
pub struct CreateLayerCommand {
    pif: SharedPif,
    layer_id: String,
    layer_name: String,
}

impl CreateLayerCommand {
    pub fn new(pif: SharedPif, layer_id: String, layer_name: String) -> Self {
        Self {
            pif,
            layer_id,
            layer_name,
        }
    }
}

impl std::fmt::Debug for CreateLayerCommand {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CreateLayerCommand")
            .field("layer_id", &self.layer_id)
            .field("layer_name", &self.layer_name)
            .finish()
    }
}

impl Command for CreateLayerCommand {
    fn execute(&mut self) -> CommandResult<()> {
        let mut pif = self.pif.write();

        let new_layer = Layer::Raster {
            id: self.layer_id.clone(),
            name: self.layer_name.clone(),
            visible: true,
            opacity: 1.0,
            blend_mode: "normal".to_string(),
            tile_size: 256,
            tiles: HashMap::new(),
        };

        pif.manifest_mut().layers.push(new_layer);
        Ok(())
    }

    fn undo(&mut self) -> CommandResult<()> {
        let mut pif = self.pif.write();
        let manifest = pif.manifest_mut();

        if let Some(pos) = manifest.layers.iter().position(|l| match l {
            Layer::Raster { id, .. } | Layer::Vector { id, .. } => id == &self.layer_id,
        }) {
            manifest.layers.remove(pos);
            Ok(())
        } else {
            Err(CommandError::UndoFailed("Layer not found".to_string()))
        }
    }

    fn description(&self) -> String {
        rust_i18n::t!("Matter.Command.CreateLayer").to_string()
    }
}

/// Delete layer command
pub struct DeleteLayerCommand {
    pif: SharedPif,
    layer_id: String,
    layer_backup: Option<Layer>,
    layer_index: Option<usize>,
}

impl DeleteLayerCommand {
    pub fn new(pif: SharedPif, layer_id: String) -> Self {
        Self {
            pif,
            layer_id,
            layer_backup: None,
            layer_index: None,
        }
    }
}

impl std::fmt::Debug for DeleteLayerCommand {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeleteLayerCommand")
            .field("layer_id", &self.layer_id)
            .finish()
    }
}

impl Command for DeleteLayerCommand {
    fn execute(&mut self) -> CommandResult<()> {
        let mut pif = self.pif.write();
        let manifest = pif.manifest_mut();

        if let Some(pos) = manifest.layers.iter().position(|l| match l {
            Layer::Raster { id, .. } | Layer::Vector { id, .. } => id == &self.layer_id,
        }) {
            self.layer_backup = Some(manifest.layers.remove(pos));
            self.layer_index = Some(pos);
            Ok(())
        } else {
            Err(CommandError::ExecutionFailed("Layer not found".to_string()))
        }
    }

    fn undo(&mut self) -> CommandResult<()> {
        if let (Some(layer), Some(index)) = (self.layer_backup.take(), self.layer_index) {
            let mut pif = self.pif.write();
            let layers = &mut pif.manifest_mut().layers;
            if position(layers, &self.layer_id).is_none() {
                let index = index.min(layers.len());
                layers.insert(index, layer);
            }
            Ok(())
        } else {
            Err(CommandError::UndoFailed("No backup layer".to_string()))
        }
    }

    fn description(&self) -> String {
        rust_i18n::t!("Matter.Command.DeleteLayer").to_string()
    }
}

/// Toggle layer visibility command
pub struct ToggleLayerVisibilityCommand {
    pif: SharedPif,
    layer_id: String,
    /// What the last toggle set.
    set: Option<bool>,
}

impl ToggleLayerVisibilityCommand {
    pub fn new(pif: SharedPif, layer_id: String) -> Self {
        Self {
            pif,
            layer_id,
            set: None,
        }
    }
}

impl std::fmt::Debug for ToggleLayerVisibilityCommand {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToggleLayerVisibilityCommand")
            .field("layer_id", &self.layer_id)
            .finish()
    }
}

impl Command for ToggleLayerVisibilityCommand {
    fn execute(&mut self) -> CommandResult<()> {
        let mut pif = self.pif.write();
        let manifest = pif.manifest_mut();

        for layer in &mut manifest.layers {
            match layer {
                Layer::Raster { id, visible, .. } | Layer::Vector { id, visible, .. } => {
                    if id == &self.layer_id {
                        *visible = !*visible;
                        self.set = Some(*visible);
                        return Ok(());
                    }
                }
            }
        }

        Err(CommandError::ExecutionFailed("Layer not found".to_string()))
    }

    fn undo(&mut self) -> CommandResult<()> {
        let mut pif = self.pif.write();
        for layer in &mut pif.manifest_mut().layers {
            match layer {
                Layer::Raster { id, visible, .. } | Layer::Vector { id, visible, .. } => {
                    if id == &self.layer_id && self.set == Some(*visible) {
                        *visible = !*visible;
                    }
                }
            }
        }
        Ok(())
    }

    fn description(&self) -> String {
        rust_i18n::t!("Matter.Command.ToggleLayerVisibility").to_string()
    }
}

/// Set layer opacity command
pub struct SetLayerOpacityCommand {
    pif: SharedPif,
    layer_id: String,
    new_opacity: f32,
    old_opacity: Option<f32>,
}

impl SetLayerOpacityCommand {
    pub fn new(pif: SharedPif, layer_id: String, opacity: f32) -> Self {
        Self {
            pif,
            layer_id,
            new_opacity: opacity,
            old_opacity: None,
        }
    }
}

impl std::fmt::Debug for SetLayerOpacityCommand {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SetLayerOpacityCommand")
            .field("layer_id", &self.layer_id)
            .field("opacity", &self.new_opacity)
            .finish()
    }
}

impl Command for SetLayerOpacityCommand {
    fn execute(&mut self) -> CommandResult<()> {
        let mut pif = self.pif.write();
        let manifest = pif.manifest_mut();

        for layer in &mut manifest.layers {
            match layer {
                Layer::Raster { id, opacity, .. } | Layer::Vector { id, opacity, .. } => {
                    if id == &self.layer_id {
                        self.old_opacity = Some(*opacity);
                        *opacity = self.new_opacity;
                        return Ok(());
                    }
                }
            }
        }

        Err(CommandError::ExecutionFailed("Layer not found".to_string()))
    }

    fn undo(&mut self) -> CommandResult<()> {
        if let Some(old) = self.old_opacity {
            let mut pif = self.pif.write();
            let manifest = pif.manifest_mut();

            for layer in &mut manifest.layers {
                match layer {
                    Layer::Raster { id, opacity, .. } | Layer::Vector { id, opacity, .. } => {
                        if id == &self.layer_id {
                            if *opacity == self.new_opacity {
                                *opacity = old;
                            }
                            return Ok(());
                        }
                    }
                }
            }
        }

        Err(CommandError::UndoFailed(
            "No old opacity stored".to_string(),
        ))
    }

    fn description(&self) -> String {
        rust_i18n::t!("Matter.Command.SetLayerOpacity").to_string()
    }
}

/// Reorder layers command
pub struct ReorderLayersCommand {
    pif: SharedPif,
    from_index: usize,
    to_index: usize,
    /// The moved layer and what it followed before and after the move.
    moved: Option<(String, Option<String>, Option<String>)>,
}

impl ReorderLayersCommand {
    pub fn new(pif: SharedPif, from: usize, to: usize) -> Self {
        Self {
            pif,
            from_index: from,
            to_index: to,
            moved: None,
        }
    }
}

impl std::fmt::Debug for ReorderLayersCommand {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReorderLayersCommand")
            .field("from", &self.from_index)
            .field("to", &self.to_index)
            .finish()
    }
}

impl Command for ReorderLayersCommand {
    fn execute(&mut self) -> CommandResult<()> {
        let mut pif = self.pif.write();
        let layers = &mut pif.manifest_mut().layers;

        if self.from_index >= layers.len() || self.to_index >= layers.len() {
            return Err(CommandError::ExecutionFailed(
                "Invalid layer index".to_string(),
            ));
        }

        let before = |layers: &[Layer], at: usize| {
            at.checked_sub(1).map(|i| layer_id(&layers[i]).to_string())
        };
        let old = before(layers, self.from_index);
        let layer = layers.remove(self.from_index);
        let id = layer_id(&layer).to_string();
        layers.insert(self.to_index, layer);
        self.moved = Some((id, old, before(layers, self.to_index)));
        Ok(())
    }

    fn undo(&mut self) -> CommandResult<()> {
        let Some((id, old, new)) = self.moved.clone() else {
            return Err(CommandError::UndoFailed("Nothing was moved".to_string()));
        };
        let mut pif = self.pif.write();
        let layers = &mut pif.manifest_mut().layers;
        let Some(at) = position(layers, &id) else {
            return Ok(());
        };
        // Someone else has moved it since: their place stands.
        let follows = at.checked_sub(1).map(|i| layer_id(&layers[i]));
        if follows != new.as_deref() {
            return Ok(());
        }
        let layer = layers.remove(at);
        let back = match &old {
            None => 0,
            Some(old) => position(layers, old).map_or(self.from_index.min(layers.len()), |i| i + 1),
        };
        layers.insert(back, layer);
        Ok(())
    }

    fn description(&self) -> String {
        rust_i18n::t!("Matter.Command.ReorderLayers").to_string()
    }
}
