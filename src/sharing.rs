//! Live multi-user editing of the texture document: the layers (names, visibility, opacity, blend mode, order
//! and which tiles exist) replicate field by field. The tiles' pixels are bulk data and travel with file sync;
//! the canvas redraws when one arrives. Tools, colours, the active layer and the view stay on this machine.

use std::path::PathBuf;

use gpui::*;
use pulsar_image_format::model::Layer;
use serde_json::{json, Value};
use ui::collab::SharedModel;

use crate::panel::MatterEditorPanel;

/// The fields that replicate.
pub(crate) const SHARED_FIELDS: &[&str] = &["layers/**"];

impl SharedModel for MatterEditorPanel {
    fn shared_file(&self, _cx: &App) -> Option<PathBuf> {
        self.document
            .read()
            .path()
            .map(|bundle| bundle.join("manifest.json"))
    }

    fn shared_snapshot(&self, cx: &App) -> Option<Value> {
        self.shared_file(cx)?;
        let layers = serde_json::to_value(self.document.read().layers()).ok()?;
        Some(json!({ "layers": layers }))
    }

    fn shared_apply(&mut self, model: Value, _window: &mut Window, cx: &mut Context<Self>) {
        let Some(items) = model.get("layers").and_then(Value::as_array) else {
            return;
        };
        {
            let mut doc = self.document.write();
            let current = doc.layers();
            let layers: Vec<Layer> = items
                .iter()
                .filter_map(|item| {
                    let id = item.get("id").and_then(Value::as_str)?;
                    serde_json::from_value::<Layer>(item.clone())
                        .ok()
                        .filter(stays_in_bundle)
                        .or_else(|| current.iter().find(|l| l.id() == id).cloned())
                })
                .collect();
            doc.pif.write().manifest_mut().layers = layers;
            doc.mark_dirty();
            let layers = doc.layers();
            if !layers.iter().any(|l| Some(l.id()) == doc.active_layer()) {
                if let Some(first) = layers.first() {
                    doc.set_active_layer(first.id().to_string());
                }
            }
        }
        self.canvas.update(cx, |_, cx| cx.notify());
        cx.notify();
    }
}

/// A layer's id and tile paths name files inside the bundle and nowhere else.
fn stays_in_bundle(layer: &Layer) -> bool {
    let id = layer.id();
    if id.contains(['/', '\\', ':']) || id.contains("..") {
        return false;
    }
    match layer {
        Layer::Raster { tiles, .. } => tiles.values().all(|path| {
            !path.contains("..") && !path.contains(':') && !path.starts_with(['/', '\\'])
        }),
        Layer::Vector { .. } => true,
    }
}
