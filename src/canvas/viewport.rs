//! CanvasViewport — GPUI entity that owns the WgpuSurface and drives the
//! canvas renderer each frame. Follows the same pattern as HelioViewport in
//! the Pulsar level editor.

use rust_i18n::t;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use editor_task_queue::{TaskDescription, TaskDuration};
use gpui::*;
use parking_lot::RwLock;
use ui::ActiveTheme;
use ui_common::in_task::InTask as _;

use super::preload::{read_tiles, Tiles};
use super::renderer::{CanvasRenderInput, CanvasRenderer};
use crate::brush_engine::{stamp_into_wet, sweep, BrushMask, BrushRegistry, Dab, Sweep};
use crate::state::{commands::PaintStrokeCommand, ActiveTool, Document};

const SURFACE_FMT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8UnormSrgb;
const ZOOM_MIN: f32 = 0.05;
const ZOOM_MAX: f32 = 32.0;
const TILE_SIZE: u32 = 256;

// ── Active stroke state ───────────────────────────────────────────────────────

struct ActiveStroke {
    color: [u8; 4],
    brush_size: f32,
    brush_opacity: f32,
    is_eraser: bool,
    layer_id: String,
    /// Brush mask locked in at stroke start.
    brush_mask: Arc<BrushMask>,
    /// Base spacing from brush config (`0..1` of brush size).
    brush_spacing: f32,

    /// Heading, speed and dab spacing carried between pointer samples.
    sweep: Sweep,

    // ── Wet-buffer model ──────────────────────────────────────────────────────
    /// Snapshot of each tile *before* this stroke began.  Never modified.
    tiles_before: HashMap<(String, u32, u32), Vec<u8>>,
    /// Accumulated stroke stamps for this stroke.
    wet_tiles: HashMap<(String, u32, u32), Vec<u8>>,
    /// Composited result (tiles_before + wet).  This is
    /// what gets written to PIF and shown as live tile data during the stroke.
    tiles_current: HashMap<(String, u32, u32), Vec<u8>>,

    /// Last canvas-space point stamped (for interpolation).
    last_pos: Option<Point<f32>>,
}

// ── CanvasViewport entity ─────────────────────────────────────────────────────

pub struct CanvasViewport {
    focus_handle: FocusHandle,
    document: Arc<RwLock<Document>>,
    brush_registry: Arc<BrushRegistry>,
    renderer: Arc<Mutex<CanvasRenderer>>,
    surface: Option<WgpuSurfaceHandle>,

    /// Canvas origin in element-local pixels (pan offset).
    pan: Point<f32>,
    zoom: f32,

    // Pan via right-click or middle-click drag
    is_panning: bool,
    pan_win_start: Option<Point<f32>>,
    pan_offset_at_start: Point<f32>,

    is_mid_panning: bool,
    mid_win_start: Option<Point<f32>>,
    mid_offset_at_start: Point<f32>,

    // Active stroke (Paint/Erase)
    active_stroke: Option<ActiveStroke>,

    /// Last confirmed stroke direction (unit vector).
    /// Persists between strokes so the first stamp of a new stroke continues
    /// in the same orientation rather than defaulting to an arbitrary angle —
    /// matches the behaviour of Photoshop, Procreate, and Clip Studio Paint.
    last_dir: [f32; 2],

    // Raw window-space cursor position
    cursor_win: Option<Point<f32>>,

    // Element origin and size tracked by cursor overlay's paint callback.
    // Logical pixel values from GPUI's layout — used to convert mouse events
    // (also logical) into element-local / canvas-space coordinates.
    element_origin: Rc<RefCell<Point<f32>>>,
    element_size: Rc<RefCell<[f32; 2]>>,

    /// Bumped whenever the live stroke overlay changes.
    stroke_rev: u64,
    /// Inputs of the last frame drawn into the surface; the GPU pass is
    /// skipped while they are unchanged.
    last_frame: Option<FrameKey>,

    /// Whether the renderer's layer textures have been filled. Painting waits
    /// for it.
    filled: bool,
    /// Layer tiles read off the UI thread, until the textures take them.
    preload: Option<Preload>,
    /// The read under way, and the document revision it reads.
    loading: Option<(u64, Task<()>)>,
    /// Tiles that could not be read. Painting stays off while there are any,
    /// so nothing is written over them.
    unreadable: usize,
}

struct Preload {
    revision: u64,
    tiles: Tiles,
}

/// Everything the surface contents depend on. The document part is its
/// revision: every edit bumps it, and every editing site notifies this view,
/// so an unchanged key means the surface already shows the right frame.
/// Cursor and brush preview are drawn by the GPUI overlay, not the renderer,
/// so hovering does not redraw the surface.
#[derive(Clone, Copy, PartialEq)]
struct FrameKey {
    revision: u64,
    stroke_rev: u64,
    pan: [f32; 2],
    zoom: f32,
    viewport_size: [f32; 2],
    surface_size: (u32, u32),
}

impl CanvasViewport {
    pub fn new(
        document: Arc<RwLock<Document>>,
        brush_registry: Arc<BrushRegistry>,
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            focus_handle: cx.focus_handle(),
            document,
            brush_registry,
            renderer: Arc::new(Mutex::new(CanvasRenderer::new())),
            surface: None,
            pan: Point::new(32.0, 32.0),
            zoom: 1.0,
            last_dir: [1.0, 0.0],
            is_panning: false,
            pan_win_start: None,
            pan_offset_at_start: Point::default(),
            is_mid_panning: false,
            mid_win_start: None,
            mid_offset_at_start: Point::default(),
            active_stroke: None,
            cursor_win: None,
            element_origin: Rc::new(RefCell::new(Point::default())),
            element_size: Rc::new(RefCell::new([0.0, 0.0])),
            stroke_rev: 0,
            last_frame: None,
            filled: false,
            preload: None,
            loading: None,
            unreadable: 0,
        }
    }

    /// Read the layers in a task before the textures are first filled.
    /// Returns whether the renderer has to wait for it.
    fn read_layers(&mut self, cx: &mut Context<Self>) -> bool {
        if self.filled {
            return false;
        }
        let (revision, pif) = {
            let doc = self.document.read();
            (doc.revision(), doc.pif_handle())
        };
        if self
            .preload
            .as_ref()
            .is_some_and(|p| p.revision == revision)
        {
            return false;
        }
        if self.loading.as_ref().is_none_or(|l| l.0 != revision) {
            // Replacing the task drops a read of an older revision.
            self.preload = None;
            let task = cx.in_task(
                TaskDescription::new(
                    t!("Matter.ReadingLayersTask").to_string(),
                    "matter",
                    TaskDuration::Short,
                ),
                move |ctx| {
                    ctx.set_phase(t!("Matter.ReadingTiles").to_string());
                    read_tiles(&pif)
                },
                move |this: &mut Self, (tiles, failed), cx| {
                    this.preload = Some(Preload { revision, tiles });
                    this.unreadable = failed;
                    cx.notify();
                },
            );
            self.loading = Some((revision, task));
        }
        true
    }

    // ── Coordinate helpers ────────────────────────────────────────────────────

    fn to_local(&self, win: Point<f32>) -> Point<f32> {
        let o = *self.element_origin.borrow();
        Point::new(win.x - o.x, win.y - o.y)
    }

    fn canvas_of_local(&self, local: Point<f32>) -> Point<f32> {
        Point::new(
            (local.x - self.pan.x) / self.zoom,
            (local.y - self.pan.y) / self.zoom,
        )
    }

    /// How large the canvas is shown: 1 is one logical pixel for each of its own.
    pub fn zoom(&self) -> f32 {
        self.zoom
    }

    /// Show the canvas in its own size, around the middle of the view.
    pub fn reset_zoom(&mut self, cx: &mut Context<Self>) {
        let [width, height] = *self.element_size.borrow();
        self.zoom_around(Point::new(width / 2.0, height / 2.0), 1.0);
        cx.notify();
    }

    /// Change the zoom so that what is at `local` stays there.
    fn zoom_around(&mut self, local: Point<f32>, zoom: f32) {
        let focus = self.canvas_of_local(local);
        self.zoom = zoom.clamp(ZOOM_MIN, ZOOM_MAX);
        self.pan.x = local.x - focus.x * self.zoom;
        self.pan.y = local.y - focus.y * self.zoom;
    }

    fn win_f32(p: Point<Pixels>) -> Point<f32> {
        Point::new(f32::from(p.x), f32::from(p.y))
    }

    // ── Drawing helpers ───────────────────────────────────────────────────────

    /// Ensure a tile is initialised in all stroke buffers.
    fn ensure_tile(
        layer_id: &str,
        tx: u32,
        ty: u32,
        doc: &Document,
        tiles_before: &mut HashMap<(String, u32, u32), Vec<u8>>,
        wet_tiles: &mut HashMap<(String, u32, u32), Vec<u8>>,
        tiles_current: &mut HashMap<(String, u32, u32), Vec<u8>>,
    ) {
        let key = (layer_id.to_string(), tx, ty);
        if tiles_before.contains_key(&key) {
            return;
        }

        let raw = doc.load_tile(layer_id, tx, ty).unwrap_or_default();
        let base = if raw.is_empty() {
            vec![0u8; (TILE_SIZE * TILE_SIZE * 4) as usize]
        } else {
            raw
        };
        wet_tiles.insert(key.clone(), vec![0u8; (TILE_SIZE * TILE_SIZE * 4) as usize]);
        tiles_current.insert(key.clone(), base.clone());
        tiles_before.insert(key, base);
    }

    fn apply_wet_over_current(cur: &mut [u8], wet: &[u8]) {
        for i in (0..cur.len()).step_by(4) {
            let sa = wet[i + 3] as f32 / 255.0;
            if sa <= 0.0 {
                continue;
            }
            let da = cur[i + 3] as f32 / 255.0;
            let out_a = sa + da * (1.0 - sa);
            if out_a <= 0.0 {
                continue;
            }
            let sr = wet[i] as f32 / 255.0;
            let sg = wet[i + 1] as f32 / 255.0;
            let sb = wet[i + 2] as f32 / 255.0;
            let dr = cur[i] as f32 / 255.0;
            let dg = cur[i + 1] as f32 / 255.0;
            let db = cur[i + 2] as f32 / 255.0;
            let out_r = (sr * sa + dr * da * (1.0 - sa)) / out_a;
            let out_g = (sg * sa + dg * da * (1.0 - sa)) / out_a;
            let out_b = (sb * sa + db * da * (1.0 - sa)) / out_a;
            cur[i] = (out_r * 255.0).round().clamp(0.0, 255.0) as u8;
            cur[i + 1] = (out_g * 255.0).round().clamp(0.0, 255.0) as u8;
            cur[i + 2] = (out_b * 255.0).round().clamp(0.0, 255.0) as u8;
            cur[i + 3] = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
        }
    }

    fn apply_wet_erase_over_current(cur: &mut [u8], wet: &[u8]) {
        for i in (0..cur.len()).step_by(4) {
            let erase = wet[i + 3] as f32 / 255.0;
            if erase <= 0.0 {
                continue;
            }
            let ca = cur[i + 3] as f32 / 255.0;
            cur[i + 3] = (ca * (1.0 - erase) * 255.0).round().clamp(0.0, 255.0) as u8;
        }
    }

    fn recomposite_tile(stroke: &mut ActiveStroke, key: &(String, u32, u32)) {
        let (Some(before), Some(cur)) = (
            stroke.tiles_before.get(key),
            stroke.tiles_current.get_mut(key),
        ) else {
            return;
        };
        cur.clone_from_slice(before);
        if stroke.is_eraser {
            if let Some(w) = stroke.wet_tiles.get(key) {
                Self::apply_wet_erase_over_current(cur, w);
            }
        } else {
            if let Some(w) = stroke.wet_tiles.get(key) {
                Self::apply_wet_over_current(cur, w);
            }
        }
    }

    /// Paint `dabs` into the stroke's wet tiles, then composite each touched
    /// tile once. Nothing outside the `canvas` is touched.
    fn stamp_dabs(stroke: &mut ActiveStroke, dabs: &[Dab], canvas: (u32, u32), doc: &Document) {
        let size = stroke.brush_size;
        let reach = sweep::reach(size);
        let mut touched = HashSet::new();

        for dab in dabs {
            let max_x = dab.pos.x + reach;
            let max_y = dab.pos.y + reach;
            let min_x = (dab.pos.x - reach).floor().max(0.0) as u32;
            let min_y = (dab.pos.y - reach).floor().max(0.0) as u32;
            if max_x <= 0.0 || max_y <= 0.0 || min_x >= canvas.0 || min_y >= canvas.1 {
                continue;
            }
            let max_x = (max_x.ceil() as u32).min(canvas.0 - 1);
            let max_y = (max_y.ceil() as u32).min(canvas.1 - 1);

            for ty in min_y / TILE_SIZE..=max_y / TILE_SIZE {
                for tx in min_x / TILE_SIZE..=max_x / TILE_SIZE {
                    Self::ensure_tile(
                        &stroke.layer_id,
                        tx,
                        ty,
                        doc,
                        &mut stroke.tiles_before,
                        &mut stroke.wet_tiles,
                        &mut stroke.tiles_current,
                    );
                    let key = (stroke.layer_id.clone(), tx, ty);
                    if let Some(wet) = stroke.wet_tiles.get_mut(&key) {
                        stamp_into_wet(
                            wet,
                            &stroke.brush_mask,
                            dab.pos,
                            size,
                            size.max(1.0),
                            dab.angle,
                            stroke.brush_opacity.clamp(0.01, 1.0),
                            stroke.brush_opacity,
                            stroke.color,
                            tx * TILE_SIZE,
                            ty * TILE_SIZE,
                        );
                    }
                    touched.insert(key);
                }
            }
        }

        for key in &touched {
            Self::recomposite_tile(stroke, key);
        }
    }

    /// Begin a paint stroke from a canvas-space position.
    fn start_stroke(&mut self, canvas_pos: Point<f32>) {
        if !self.filled || self.unreadable > 0 {
            return;
        }
        let doc = self.document.read();
        let layer_id = match doc.active_layer() {
            Some(id) => id.to_string(),
            None => return,
        };
        let color = doc.tool_state.foreground_bytes();
        let (color, is_eraser) = match doc.tool_state.active_tool {
            ActiveTool::Erase => ([0u8, 0, 0, 0], true),
            _ => (color, false),
        };

        // Lock active brush params for the duration of this stroke.
        let (brush_mask, brush_spacing) = self
            .brush_registry
            .get(&doc.tool_state.active_brush_id)
            .map(|e| (e.mask.clone(), e.config.spacing.clamp(0.05, 0.75)))
            .unwrap_or_else(|| (Arc::new(BrushMask::default_round()), 0.20));

        let mut stroke = ActiveStroke {
            color,
            brush_size: doc.tool_state.brush_size,
            brush_opacity: doc.tool_state.brush_opacity,
            is_eraser,
            layer_id,
            brush_mask,
            brush_spacing,
            // Inherit last stroke's direction — first stamp of a new stroke
            // stays oriented correctly rather than snapping to a fixed default.
            sweep: Sweep::new(self.last_dir),
            tiles_before: HashMap::new(),
            wet_tiles: HashMap::new(),
            tiles_current: HashMap::new(),
            last_pos: Some(canvas_pos),
        };
        let seed = stroke.sweep.seed(canvas_pos);
        Self::stamp_dabs(&mut stroke, &[seed], doc.dimensions(), &doc);
        self.active_stroke = Some(stroke);
        self.stroke_rev += 1;
    }

    /// Continue an active stroke to `canvas_pos`.
    fn continue_stroke(&mut self, canvas_pos: Point<f32>) {
        let doc = self.document.read();
        if let Some(stroke) = &mut self.active_stroke {
            let from = stroke.last_pos.unwrap_or(canvas_pos);
            let smooth_alpha =
                (0.20 + (stroke.sweep.speed() * 0.25).clamp(0.0, 0.40)).clamp(0.20, 0.60);
            let smooth_pos = Point::new(
                from.x + (canvas_pos.x - from.x) * smooth_alpha,
                from.y + (canvas_pos.y - from.y) * smooth_alpha,
            );
            let canvas = doc.dimensions();
            let dabs = stroke.sweep.segment(
                from,
                smooth_pos,
                stroke.brush_size,
                stroke.brush_spacing,
                [canvas.0 as f32, canvas.1 as f32],
            );
            Self::stamp_dabs(stroke, &dabs, canvas, &doc);
            stroke.last_pos = Some(smooth_pos);
            self.stroke_rev += 1;
        }
    }

    /// Finish the stroke: persist direction, commit to PIF, push undo entry.
    fn finish_stroke(&mut self) {
        let Some(stroke) = self.active_stroke.take() else {
            return;
        };
        self.stroke_rev += 1;

        // Persist the stroke's final direction so the next stroke starts
        // oriented the same way (matches professional app behaviour).
        self.last_dir = stroke.sweep.direction();

        if stroke.tiles_current.is_empty() {
            return;
        }

        let mut doc = self.document.write();
        // Write live tiles to PIF (bumps the document revision).
        let written = doc.pif.write().commit_changes(stroke.tiles_current.clone());
        doc.mark_dirty();
        if written.is_ok() {
            doc.note_written();
        }

        // Register for undo — the changes are already applied so we use push_executed.
        let cmd = PaintStrokeCommand::from_tiles(
            doc.pif_handle(),
            stroke.tiles_before,
            stroke.tiles_current,
        );
        doc.history.push_executed(Box::new(cmd));
    }

    // ── Stroke input ──────────────────────────────────────────────────────────

    /// The pointer moved while a stroke is active.
    fn drag_stroke(&mut self, ev: &MouseMoveEvent, cx: &mut Context<Self>) {
        if self.active_stroke.is_none() {
            return;
        }
        // The release never arrived. Painting from here to wherever the pointer
        // turns up next would smear across the canvas.
        if ev.pressed_button.is_none() {
            self.finish_stroke();
        } else if !self.is_panning && !self.is_mid_panning {
            let local = self.to_local(Self::win_f32(ev.position));
            let canvas_pos = self.canvas_of_local(local);
            self.continue_stroke(canvas_pos);
        }
        cx.notify();
    }

    fn end_stroke(&mut self, cx: &mut Context<Self>) {
        if self.active_stroke.is_some() {
            // Commits to PIF and pushes history: the toolbar's undo state
            // changes, so rebuild.
            self.finish_stroke();
            cx.notify();
        }
    }

    // ── Cursor overlay ────────────────────────────────────────────────────────

    fn render_cursor_overlay(&self, cx: &Context<Self>) -> impl IntoElement {
        let cursor_win = self.cursor_win;
        let origin_rc = self.element_origin.clone();
        let size_rc = self.element_size.clone();
        let brush_radius = {
            let doc = self.document.read();
            (doc.tool_state.brush_size * 0.5 * self.zoom).max(2.0)
        };
        let painting = self.active_stroke.is_some();
        let theme = cx.theme().clone();
        let view_id = cx.entity_id();
        let view = cx.entity();

        gpui::canvas(
            |_bounds, _win, _cx| {},
            move |bounds, _pre, window, _cx| {
                let ox = f32::from(bounds.origin.x);
                let oy = f32::from(bounds.origin.y);
                let sw = f32::from(bounds.size.width);
                let sh = f32::from(bounds.size.height);
                *origin_rc.borrow_mut() = Point::new(ox, oy);
                // Window-wide, not element listeners: a stroke that leaves the
                // canvas keeps its true path, instead of jumping from where it
                // left to where it came back.
                window.on_mouse_event({
                    let view = view.clone();
                    move |ev: &MouseMoveEvent, phase, _, cx| {
                        if phase == DispatchPhase::Bubble {
                            view.update(cx, |this, cx| this.drag_stroke(ev, cx));
                        }
                    }
                });
                window.on_mouse_event({
                    let view = view.clone();
                    move |ev: &MouseUpEvent, phase, _, cx| {
                        if phase == DispatchPhase::Bubble && ev.button == MouseButton::Left {
                            view.update(cx, |this, cx| this.end_stroke(cx));
                        }
                    }
                });
                // The surface frame was drawn with last frame's size; redraw
                // next frame at the size layout just settled on.
                if std::mem::replace(&mut *size_rc.borrow_mut(), [sw, sh]) != [sw, sh] {
                    window.on_next_frame(move |_, cx| cx.notify(view_id));
                }

                let Some(cw) = cursor_win else { return };
                let wx = cw.x;
                let wy = cw.y;

                let ring = if painting {
                    Hsla {
                        h: 0.58,
                        s: 0.8,
                        l: 0.7,
                        a: 0.9,
                    }
                } else {
                    theme.foreground.opacity(0.85)
                };

                let segs = 32usize;
                let mut b = gpui::PathBuilder::stroke(px(1.5));
                b.move_to(point(px(wx + brush_radius), px(wy)));
                for i in 1..=segs {
                    let t = std::f32::consts::TAU * i as f32 / segs as f32;
                    b.line_to(point(
                        px(wx + brush_radius * t.cos()),
                        px(wy + brush_radius * t.sin()),
                    ));
                }
                b.close();
                if let Ok(p) = b.build() {
                    window.paint_path(p, ring);
                }

                let ch = 4.0f32;
                for (ax, ay, bx2, by2) in [(wx - ch, wy, wx + ch, wy), (wx, wy - ch, wx, wy + ch)] {
                    let mut line = gpui::PathBuilder::stroke(px(1.0));
                    line.move_to(point(px(ax), px(ay)));
                    line.line_to(point(px(bx2), px(by2)));
                    if let Ok(p) = line.build() {
                        window.paint_path(p, ring);
                    }
                }
            },
        )
        .absolute()
        .inset_0()
    }
}

impl Focusable for CanvasViewport {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<()> for CanvasViewport {}

impl Render for CanvasViewport {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // ── Lazy WgpuSurface creation ──────────────────────────────────────
        // The GPU device was lost: the surface and the renderer's resources
        // are on it. Start over on the window's new device.
        if self
            .surface
            .as_ref()
            .is_some_and(gpui::WgpuSurfaceHandle::is_device_lost)
        {
            tracing::warn!("[CanvasViewport] GPU device lost; rebuilding on the new device");
            self.surface = None;
            self.renderer = Arc::new(Mutex::new(CanvasRenderer::new()));
            self.filled = false;
            self.loading = None;
            self.preload = None;
        }
        if self.surface.is_none() {
            match window.create_wgpu_surface(1600, 900, SURFACE_FMT) {
                // Until the window has a new device, a new surface is on the
                // lost one too; the window renders every view again once it has.
                Some(s) if s.is_device_lost() => {}
                Some(s) => {
                    tracing::info!("[CanvasViewport] WgpuSurface created");
                    self.surface = Some(s);
                }
                None => tracing::warn!("[CanvasViewport] create_wgpu_surface returned None"),
            }
        }

        let waiting = self.read_layers(cx);

        // ── Render frame into back buffer ──────────────────────────────────
        // Only when something the frame depends on changed: this runs on every
        // rebuild of the enclosing panel (hover, pickers, sliders, ...), and an
        // unchanged frame is already on screen.
        if let Some(surface) = self.surface.as_ref().filter(|_| !waiting) {
            if surface.is_resize_pending() {
                // Buffers are reallocated off-thread and nothing wakes us when
                // they are ready, so keep checking until the new size lands.
                // The new buffers start blank even if the size ends up where
                // it was, so the next frame must draw.
                self.last_frame = None;
                window.request_animation_frame();
            } else if let Some((view, (w, h))) = surface.back_view_with_size() {
                let doc = self.document.read();
                // Read before any document data so a racing edit can only
                // cause an extra frame, never a missed one.
                let revision = doc.revision();
                let (canvas_w, canvas_h) = doc.dimensions();

                // Logical display size from GPUI layout bounds.
                // This is the same coordinate space as mouse events and pan
                // offsets — critical for correct brush position calculation.
                let viewport_size = *self.element_size.borrow();

                let key = FrameKey {
                    revision,
                    stroke_rev: self.stroke_rev,
                    pan: [self.pan.x, self.pan.y],
                    zoom: self.zoom,
                    viewport_size,
                    surface_size: (w, h),
                };

                if self.last_frame != Some(key) {
                    let input = CanvasRenderInput {
                        pan_offset: key.pan,
                        zoom: self.zoom,
                        canvas_size: [canvas_w as f32, canvas_h as f32],
                        viewport_size,
                    };
                    let live = self.active_stroke.as_ref().map(|s| &s.tiles_current);
                    let read = self.preload.as_ref().map(|p| &p.tiles);

                    if let Ok(mut renderer) = self.renderer.try_lock() {
                        profiling::profile_scope!("matter: canvas render_frame");
                        renderer.render_frame(
                            surface.device(),
                            surface.queue(),
                            &view,
                            w,
                            h,
                            surface.format(),
                            &input,
                            &doc,
                            revision,
                            live,
                            read,
                        );
                        drop(view);
                        surface.swap_buffers();
                        self.last_frame = Some(key);
                        self.filled = true;
                        self.preload = None;
                        self.loading = None;
                    } else {
                        window.request_animation_frame();
                    }
                }
            }
        }

        // ── Build elements ─────────────────────────────────────────────────
        let shown = self.surface.as_ref().filter(|_| self.filled);
        let wgpu_elem: AnyElement = if let Some(surface) = shown {
            wgpu_surface(surface.clone())
                .defer_resize_until_mouse_up(true)
                .absolute()
                .inset_0()
                .into_any_element()
        } else {
            div()
                .absolute()
                .inset_0()
                .bg(rgba(0x1e1e23ff))
                .flex()
                .items_center()
                .justify_center()
                .child(
                    div()
                        .text_color(rgba(0x888899ff))
                        .text_sm()
                        .child(t!("Matter.InitialisingCanvas").to_string()),
                )
                .into_any_element()
        };

        let cursor_overlay = self.render_cursor_overlay(cx);
        let unreadable = (self.unreadable > 0).then(|| {
            div()
                .absolute()
                .top_2()
                .left_2()
                .px_2()
                .py_1()
                .bg(cx.theme().danger)
                .text_sm()
                .text_color(gpui::white())
                .child(t!("Matter.UnreadableTiles", count = self.unreadable).to_string())
        });

        div()
            .size_full()
            .relative()
            .overflow_hidden()
            .track_focus(&self.focus_handle)
            .key_context("CanvasViewport")
            // Right-click drag → pan
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, ev: &MouseDownEvent, _win, _cx| {
                    let w = Self::win_f32(ev.position);
                    this.is_panning = true;
                    this.pan_win_start = Some(w);
                    this.pan_offset_at_start = this.pan;
                }),
            )
            .on_mouse_up(
                MouseButton::Right,
                cx.listener(|this, _ev: &MouseUpEvent, _win, _cx| {
                    this.is_panning = false;
                    this.pan_win_start = None;
                }),
            )
            // Middle-click drag → pan
            .on_mouse_down(
                MouseButton::Middle,
                cx.listener(|this, ev: &MouseDownEvent, _win, _cx| {
                    let w = Self::win_f32(ev.position);
                    this.is_mid_panning = true;
                    this.mid_win_start = Some(w);
                    this.mid_offset_at_start = this.pan;
                }),
            )
            .on_mouse_up(
                MouseButton::Middle,
                cx.listener(|this, _ev: &MouseUpEvent, _win, _cx| {
                    this.is_mid_panning = false;
                    this.mid_win_start = None;
                }),
            )
            // Left-click → paint / erase / pan (Hand tool)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, ev: &MouseDownEvent, _win, cx| {
                    let w = Self::win_f32(ev.position);
                    let tool = this.document.read().tool_state.active_tool;
                    match tool {
                        ActiveTool::Pan => {
                            this.is_panning = true;
                            this.pan_win_start = Some(w);
                            this.pan_offset_at_start = this.pan;
                        }
                        ActiveTool::Paint | ActiveTool::Erase => {
                            let local = this.to_local(w);
                            let canvas_pos = this.canvas_of_local(local);
                            this.start_stroke(canvas_pos);
                            cx.notify();
                        }
                        _ => {}
                    }
                }),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _ev: &MouseUpEvent, _win, _cx| {
                    this.is_panning = false;
                    this.pan_win_start = None;
                }),
            )
            // Mouse move: cursor tracking + panning
            .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, _win, cx| {
                let w = Self::win_f32(ev.position);
                this.cursor_win = Some(w);

                if this.is_panning {
                    if let Some(start) = this.pan_win_start {
                        this.pan.x = this.pan_offset_at_start.x + (w.x - start.x);
                        this.pan.y = this.pan_offset_at_start.y + (w.y - start.y);
                    }
                } else if this.is_mid_panning {
                    if let Some(start) = this.mid_win_start {
                        this.pan.x = this.mid_offset_at_start.x + (w.x - start.x);
                        this.pan.y = this.mid_offset_at_start.y + (w.y - start.y);
                    }
                }

                cx.notify();
            }))
            // Scroll → zoom around cursor
            .on_scroll_wheel(cx.listener(|this, ev: &ScrollWheelEvent, _win, cx| {
                let w = Self::win_f32(ev.position);
                let local = this.to_local(w);

                let raw: f32 = match ev.delta {
                    ScrollDelta::Pixels(p) => p.y.into(),
                    ScrollDelta::Lines(l) => l.y * 32.0,
                };
                let factor = if raw < 0.0 { 1.1f32 } else { 0.9f32 };
                this.zoom_around(local, this.zoom * factor);
                cx.notify();
            }))
            .child(wgpu_elem)
            .child(cursor_overlay)
            .children(unreadable)
    }
}
