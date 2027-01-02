//! Document state wrapping PIF asset manager

#![cfg_attr(test, expect(clippy::disallowed_methods))]

use parking_lot::{Mutex, MutexGuard};
use pulsar_image_format::model::Layer;
use pulsar_image_format::{PifAssetManager, SaveMode};
use std::collections::HashMap;
use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use thiserror::Error;

use super::history::History;
use super::tool_state::ToolState;
use super::viewport::ViewportState;

#[derive(Error, Debug)]
pub enum DocumentError {
    #[error("PIF error: {0}")]
    Pif(#[from] pulsar_image_format::PifError),
    #[error("Layer not found: {0}")]
    LayerNotFound(String),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, DocumentError>;

// ── Shared PIF handle ─────────────────────────────────────────────────────────

/// PIF asset manager shared by the document and its undo commands, paired
/// with the document revision.
///
/// [`read`](Self::read) gives shared access only; the sole way to mutate is
/// [`write`](Self::write), whose guard bumps the revision when it drops. Any
/// edit, direct or through a history command, therefore moves the revision.
#[derive(Clone)]
pub struct SharedPif(Arc<PifCell>);

struct PifCell {
    manager: Mutex<PifAssetManager>,
    revision: AtomicU64,
}

impl SharedPif {
    pub fn new(manager: PifAssetManager) -> Self {
        Self(Arc::new(PifCell {
            manager: Mutex::new(manager),
            revision: AtomicU64::new(0),
        }))
    }

    /// Lock for reading. Does not move the revision.
    pub fn read(&self) -> PifRead<'_> {
        PifRead(self.0.manager.lock())
    }

    /// Lock for writing. The revision is bumped when the guard drops.
    pub fn write(&self) -> PifWrite<'_> {
        PifWrite {
            guard: self.0.manager.lock(),
            revision: &self.0.revision,
        }
    }

    /// Monotonic count of writes (and other document edits) so far.
    pub fn revision(&self) -> u64 {
        self.0.revision.load(Ordering::Acquire)
    }

    /// Record an edit to document state held outside the PIF manager.
    fn bump(&self) {
        self.0.revision.fetch_add(1, Ordering::AcqRel);
    }
}

/// Shared access to the PIF manager.
pub struct PifRead<'a>(MutexGuard<'a, PifAssetManager>);

impl Deref for PifRead<'_> {
    type Target = PifAssetManager;
    fn deref(&self) -> &PifAssetManager {
        &self.0
    }
}

/// Exclusive access to the PIF manager; bumps the revision on drop.
pub struct PifWrite<'a> {
    guard: MutexGuard<'a, PifAssetManager>,
    revision: &'a AtomicU64,
}

impl Deref for PifWrite<'_> {
    type Target = PifAssetManager;
    fn deref(&self) -> &PifAssetManager {
        &self.guard
    }
}

impl DerefMut for PifWrite<'_> {
    fn deref_mut(&mut self) -> &mut PifAssetManager {
        &mut self.guard
    }
}

impl Drop for PifWrite<'_> {
    fn drop(&mut self) {
        // Runs before `guard` unlocks, so a reader that sees the new revision
        // also sees the new content.
        self.revision.fetch_add(1, Ordering::AcqRel);
    }
}

/// Main document state
pub struct Document {
    /// Path to the PIF file
    path: Option<PathBuf>,

    /// PIF asset manager, shared with commands; carries the document revision
    pub pif: SharedPif,

    /// Active layer ID
    active_layer: Option<String>,

    /// Document has unsaved changes
    is_dirty: bool,

    /// Undo/redo history
    pub history: History,

    /// Tool state
    pub tool_state: ToolState,

    /// Viewport state
    pub viewport: ViewportState,

    /// The layers as the bundle on disk lists them. Strokes write the bundle
    /// as they are made; changes to the layers themselves wait for a save.
    written: serde_json::Value,

    /// [`Self::has_unwritten_layers`] as of a revision.
    checked: parking_lot::Mutex<Option<(u64, bool)>>,
}

fn json(layers: &[Layer]) -> serde_json::Value {
    serde_json::to_value(layers).unwrap_or_default()
}

impl Document {
    /// Create a new empty document
    pub fn new(width: u32, height: u32) -> Result<Self> {
        let temp_path =
            std::env::temp_dir().join(format!("matter_temp_{}.pif", uuid::Uuid::new_v4()));
        let pif = PifAssetManager::create_new(&temp_path, width, height, SaveMode::Directory)?;

        let (_width, _height) = (width, height);

        let mut doc = Self {
            path: None,
            pif: SharedPif::new(pif),
            active_layer: None,
            is_dirty: false,
            history: History::default(),
            tool_state: ToolState::default(),
            viewport: ViewportState::new(),
            written: serde_json::Value::Null,
            checked: Default::default(),
        };

        // Add a default background layer
        let layer_id = doc.add_raster_layer("Background".to_string());
        doc.active_layer = Some(layer_id);
        // Nothing of it is the person's yet.
        doc.written = json(&doc.layers());

        Ok(doc)
    }

    /// Open an existing document from a file
    pub fn open(path: PathBuf) -> Result<Self> {
        let pif = PifAssetManager::open(&path)?;
        let active_layer = pif.manifest().layers.first().map(|l| l.id().to_string());
        let (_width, _height) = {
            let canvas = &pif.manifest().canvas;
            (canvas.width, canvas.height)
        };
        let written = json(&pif.manifest().layers);

        Ok(Self {
            written,
            checked: Default::default(),
            path: Some(path),
            pif: SharedPif::new(pif),
            active_layer,
            is_dirty: false,
            history: History::default(),
            tool_state: ToolState::default(),
            viewport: ViewportState::new(),
        })
    }

    /// Get a clone of the PIF handle for commands
    pub fn pif_handle(&self) -> SharedPif {
        self.pif.clone()
    }

    /// Content revision: bumped by every change to pixels, layers or the
    /// active layer, whether made here or by a command through the PIF
    /// handle. Save bookkeeping (path, dirty flag) and editor state
    /// (`tool_state`, `viewport`) are not content and leave it alone.
    pub fn revision(&self) -> u64 {
        self.pif.revision()
    }

    /// Get canvas dimensions
    pub fn dimensions(&self) -> (u32, u32) {
        let pif = self.pif.read();
        let canvas = &pif.manifest().canvas;
        (canvas.width, canvas.height)
    }

    /// Get the list of layers (cloned for rendering)
    pub fn layers(&self) -> Vec<Layer> {
        let pif = self.pif.read();
        pif.manifest().layers.clone()
    }

    /// Get active layer ID
    pub fn active_layer(&self) -> Option<&str> {
        self.active_layer.as_deref()
    }

    /// Set active layer
    pub fn set_active_layer(&mut self, layer_id: String) {
        if self.active_layer.as_deref() != Some(layer_id.as_str()) {
            self.active_layer = Some(layer_id);
            self.pif.bump();
        }
    }

    /// Add a new raster layer (direct, without command)
    /// Use CreateLayerCommand for undoable version
    pub fn add_raster_layer(&mut self, name: String) -> String {
        let id = format!("layer_{}", uuid::Uuid::new_v4());

        let mut pif = self.pif.write();
        pif.manifest_mut().layers.push(Layer::Raster {
            id: id.clone(),
            name,
            visible: true,
            opacity: 1.0,
            blend_mode: "normal".to_string(),
            tile_size: 256,
            tiles: HashMap::new(),
        });

        self.is_dirty = true;
        id
    }

    /// Load a tile from a layer
    pub fn load_tile(&self, layer_id: &str, tile_x: u32, tile_y: u32) -> Result<Vec<u8>> {
        let pif = self.pif.read();
        Ok(pif.load_raster_tile(layer_id, tile_x, tile_y)?)
    }

    /// Whether the layers differ from what the bundle on disk lists.
    pub fn has_unwritten_layers(&self) -> bool {
        let revision = self.revision();
        let mut checked = self.checked.lock();
        match *checked {
            Some((at, differs)) if at == revision => differs,
            _ => {
                let differs = json(&self.layers()) != self.written;
                *checked = Some((revision, differs));
                differs
            }
        }
    }

    /// The bundle on disk now lists the layers held here. A document without
    /// a file of its own stays as it is: its bundle is a temporary one.
    pub fn note_written(&mut self) {
        if self.path.is_some() {
            self.written = json(&self.layers());
            *self.checked.lock() = None;
        }
    }

    /// Whether [`Self::save`] can write: a document with a file. Tiles that
    /// are not committed again stay, in a folder and in an archive alike.
    pub fn can_save(&self) -> bool {
        self.path.is_some()
    }

    /// Write the layers into the bundle. Layers someone else wrote there are
    /// not replaced.
    pub fn save(&mut self) -> std::result::Result<(), String> {
        let Some(path) = self.path.clone().filter(|_| self.can_save()) else {
            return Err("this image cannot be saved".to_owned());
        };
        let on_disk = PifAssetManager::open(&path).map_err(|error| error.to_string())?;
        let on_disk = json(&on_disk.manifest().layers);
        if on_disk != self.written && on_disk != json(&self.layers()) {
            return Err(ui_common::document_io::changed_on_disk());
        }
        self.pif
            .write()
            .commit_changes(HashMap::new())
            .map_err(|error| error.to_string())?;
        self.note_written();
        self.is_dirty = false;
        Ok(())
    }

    /// Check if document has unsaved changes
    pub fn is_dirty(&self) -> bool {
        self.is_dirty
    }

    /// Mark document as dirty
    pub fn mark_dirty(&mut self) {
        self.is_dirty = true;
    }

    /// Get file path
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Get filename for display
    pub fn filename(&self) -> String {
        self.path
            .as_ref()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .unwrap_or("Untitled")
            .to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::commands::*;
    use crate::state::history::Command;

    #[test]
    fn a_layer_added_to_an_archive_is_saved() {
        let dir =
            std::env::temp_dir().join(format!("matter_archive_test_{}", uuid::Uuid::new_v4()));
        let path = dir.join("doc.pif");
        std::fs::create_dir_all(&dir).unwrap();
        PifAssetManager::create_new(&path, 64, 64, SaveMode::Archive)
            .unwrap()
            .commit_changes(HashMap::new())
            .unwrap();
        let mut doc = Document::open(path.clone()).unwrap();
        doc.add_raster_layer("Ink".to_owned());
        assert!(doc.can_save());
        doc.save().unwrap();
        assert_eq!(Document::open(path).unwrap().layers().len(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_renamed_layer_is_unsaved_until_the_bundle_lists_it() {
        let dir = std::env::temp_dir().join(format!("matter_save_test_{}", uuid::Uuid::new_v4()));
        let path = dir.join("doc.pif");
        PifAssetManager::create_new(&path, 64, 64, SaveMode::Directory)
            .unwrap()
            .commit_changes(HashMap::new())
            .unwrap();
        let mut doc = Document::open(path.clone()).unwrap();
        assert!(!doc.has_unwritten_layers());
        doc.add_raster_layer("Ink".to_owned());
        assert!(doc.has_unwritten_layers());
        doc.save().unwrap();
        assert!(!doc.has_unwritten_layers());
        assert_eq!(Document::open(path).unwrap().layers().len(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Document backed by a PIF bundle in a scratch directory removed on drop.
    struct TestDoc {
        doc: Document,
        dir: PathBuf,
    }

    impl TestDoc {
        fn new() -> Self {
            let dir =
                std::env::temp_dir().join(format!("matter_rev_test_{}", uuid::Uuid::new_v4()));
            let pif =
                PifAssetManager::create_new(dir.join("doc.pif"), 512, 512, SaveMode::Directory)
                    .unwrap();
            let mut doc = Document {
                path: None,
                pif: SharedPif::new(pif),
                active_layer: None,
                is_dirty: false,
                history: History::default(),
                written: serde_json::Value::Null,
                checked: Default::default(),
                tool_state: ToolState::default(),
                viewport: ViewportState::new(),
            };
            let id = doc.add_raster_layer("Background".to_string());
            doc.set_active_layer(id);
            Self { doc, dir }
        }
    }

    impl Drop for TestDoc {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// Asserts `f` moves the revision forward.
    fn bumps(doc: &mut Document, f: impl FnOnce(&mut Document)) {
        let before = doc.revision();
        f(doc);
        assert!(doc.revision() > before, "revision did not move");
    }

    /// Asserts `f` leaves the revision alone.
    fn keeps(doc: &mut Document, f: impl FnOnce(&mut Document)) {
        let before = doc.revision();
        f(doc);
        assert_eq!(doc.revision(), before, "revision moved");
    }

    #[test]
    fn test_pif_write_guard_bumps_on_drop() {
        let t = TestDoc::new();
        let pif = t.doc.pif_handle();
        let before = pif.revision();

        drop(pif.read());
        assert_eq!(pif.revision(), before);

        let guard = pif.write();
        drop(guard);
        assert_eq!(pif.revision(), before + 1);
        // Clones share one counter.
        assert_eq!(t.doc.revision(), before + 1);
    }

    #[test]
    fn test_document_mutations_bump_revision() {
        let mut t = TestDoc::new();
        let doc = &mut t.doc;

        let mut second = String::new();
        bumps(doc, |d| second = d.add_raster_layer("Second".to_string()));
        bumps(doc, |d| d.set_active_layer(second.clone()));
        // Re-selecting the active layer is not a change.
        keeps(doc, |d| d.set_active_layer(second.clone()));
        bumps(doc, |d| {
            let mut tiles = HashMap::new();
            tiles.insert((second.clone(), 0, 0), vec![255u8; 256 * 256 * 4]);
            d.pif.write().commit_changes(tiles).unwrap();
        });
    }

    #[test]
    fn test_reads_and_bookkeeping_keep_revision() {
        let mut t = TestDoc::new();
        let doc = &mut t.doc;
        let id = doc.active_layer().unwrap().to_string();

        keeps(doc, |d| {
            let _ = d.dimensions();
            let _ = d.layers();
            let _ = d.active_layer();
            let _ = d.load_tile(&id, 0, 0);
            let _ = d.pif.read().manifest().layers.len();
            let _ = d.is_dirty();
            let _ = d.path();
            let _ = d.filename();
            let _ = d.history.can_undo();
        });
        // Save bookkeeping and editor state are not document content.
        keeps(doc, |d| {
            d.mark_dirty();
            d.tool_state.brush_size = 42.0;
            d.viewport.zoom = 2.0;
        });
    }

    #[test]
    fn test_commands_bump_revision_on_execute_undo_redo() {
        let mut t = TestDoc::new();
        let doc = &mut t.doc;
        let base = doc.active_layer().unwrap().to_string();
        let pif = doc.pif_handle();

        let tile = |v: u8| {
            let mut m = HashMap::new();
            m.insert((base.clone(), 0, 0), vec![v; 256 * 256 * 4]);
            m
        };
        let commands: Vec<Box<dyn Command>> = vec![
            Box::new(CreateLayerCommand::new(
                pif.clone(),
                "extra".into(),
                "Extra".into(),
            )),
            Box::new(ToggleLayerVisibilityCommand::new(pif.clone(), base.clone())),
            Box::new(SetLayerOpacityCommand::new(pif.clone(), base.clone(), 0.5)),
            Box::new(ReorderLayersCommand::new(pif.clone(), 0, 1)),
            Box::new(PaintStrokeCommand::from_tiles(
                pif.clone(),
                tile(0),
                tile(255),
            )),
            Box::new(DeleteLayerCommand::new(pif.clone(), "extra".into())),
        ];
        for cmd in commands {
            bumps(doc, |d| d.history.execute(cmd).unwrap());
            bumps(doc, |d| d.history.undo().unwrap());
            bumps(doc, |d| d.history.redo().unwrap());
        }
    }

    /// An archive is rewritten whole on every commit. What the commit was not
    /// handed must be carried over: untouched tiles and the other layer's.
    #[test]
    fn an_archive_keeps_the_tiles_a_commit_does_not_touch() {
        let t = TestDoc::new();
        let path = t.dir.join("archive.pif");
        std::fs::create_dir_all(&t.dir).unwrap();
        let mut pif = PifAssetManager::create_new(&path, 512, 512, SaveMode::Archive).unwrap();
        for id in ["under", "over"] {
            pif.manifest_mut().layers.push(Layer::Raster {
                id: id.to_owned(),
                name: id.to_owned(),
                visible: true,
                opacity: 1.0,
                blend_mode: "normal".to_owned(),
                tile_size: 256,
                tiles: HashMap::new(),
            });
        }
        let tile = |value: u8| vec![value; 256 * 256 * 4];
        let key = |layer: &str, x, y| (layer.to_owned(), x, y);
        let mut expected = HashMap::new();
        for (value, layer) in [(10, "under"), (20, "over")] {
            for (n, (x, y)) in [(0, 0), (1, 0), (0, 1), (1, 1)].into_iter().enumerate() {
                expected.insert(key(layer, x, y), tile(value + n as u8));
            }
        }
        pif.commit_changes(expected.clone()).unwrap();

        let check = |expected: &HashMap<(String, u32, u32), Vec<u8>>| {
            let doc = Document::open(path.clone()).unwrap();
            for ((layer, x, y), pixels) in expected {
                let read = doc.load_tile(layer, *x, *y).unwrap();
                assert!(read == *pixels, "tile {x},{y} of layer {layer} changed");
            }
        };

        // A stroke on one tile, committed and registered as the canvas does.
        let mut doc = Document::open(path.clone()).unwrap();
        let before = HashMap::from([(key("over", 1, 0), tile(21))]);
        let after = HashMap::from([(key("over", 1, 0), tile(200))]);
        doc.pif.write().commit_changes(after.clone()).unwrap();
        let stroke = PaintStrokeCommand::from_tiles(doc.pif_handle(), before, after);
        doc.history.push_executed(Box::new(stroke));
        let mut painted = expected.clone();
        painted.insert(key("over", 1, 0), tile(200));
        check(&painted);

        doc.history.undo().unwrap();
        check(&expected);
        doc.history.redo().unwrap();
        check(&painted);

        // A commit of no tiles, which is how layer changes are written.
        doc.pif.write().manifest_mut().layers.reverse();
        doc.pif.write().commit_changes(HashMap::new()).unwrap();
        check(&painted);
        assert_eq!(
            Document::open(path.clone()).unwrap().layers()[0].id(),
            "over"
        );
    }

    #[test]
    fn undo_leaves_what_others_changed() {
        let mut t = TestDoc::new();
        let background = t.doc.active_layer.clone().unwrap();
        let top = t.doc.add_raster_layer("Top".to_string());
        let pif = t.doc.pif.clone();
        let ids = || -> Vec<String> {
            pif.read()
                .manifest()
                .layers
                .iter()
                .map(|l| l.id().to_string())
                .collect()
        };
        let set_opacity = |value: f32| {
            for layer in &mut pif.write().manifest_mut().layers {
                if let Layer::Raster { id, opacity, .. } = layer {
                    if *id == background {
                        *opacity = value;
                    }
                }
            }
        };
        let read_opacity = || {
            pif.read()
                .manifest()
                .layers
                .iter()
                .find_map(|layer| match layer {
                    Layer::Raster { id, opacity, .. } if *id == background => Some(*opacity),
                    _ => None,
                })
        };

        // Their later value stays.
        let edit = SetLayerOpacityCommand::new(pif.clone(), background.clone(), 0.5);
        t.doc.history.execute(Box::new(edit)).unwrap();
        set_opacity(0.25);
        t.doc.history.undo().unwrap();
        assert_eq!(read_opacity(), Some(0.25));

        // A move is undone by the layer, not by its old index.
        let edit = ReorderLayersCommand::new(pif.clone(), 1, 0);
        t.doc.history.execute(Box::new(edit)).unwrap();
        let theirs = t.doc.add_raster_layer("Theirs".to_string());
        t.doc.history.undo().unwrap();
        assert_eq!(ids(), vec![background.clone(), top, theirs]);
    }
}
