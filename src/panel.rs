//! Matter Editor Panel — main docking panel for the texture/material editor.

use gpui::*;
use parking_lot::RwLock;
use std::sync::Arc;
use ui::{
    color_picker::{ColorPickerEvent, ColorPickerState},
    dock::{Panel, PanelEvent},
    dropdown::{DropdownEvent, DropdownState},
    slider::{SliderEvent, SliderState},
    ActiveTheme, IconName,
};

use crate::brush_engine::{BrushDropdownItem, BrushRegistry};
use crate::canvas::CanvasViewport;
use crate::panels::{render_layers_panel, render_properties_panel};
use crate::state::Document;
use crate::ui::toolbar::render_toolbar;

pub struct MatterEditorPanel {
    focus_handle: FocusHandle,
    pub document: Arc<RwLock<Document>>,
    pub(crate) canvas: Entity<CanvasViewport>,
    fg_picker: Entity<ColorPickerState>,
    bg_picker: Entity<ColorPickerState>,
    brush_dropdown: Entity<DropdownState<Vec<BrushDropdownItem>>>,
    brush_size: Entity<SliderState>,
    _brush_registry: Arc<BrushRegistry>,
    _subs: Vec<Subscription>,
    /// Live sharing of the layers with others in the session.
    _share: ui::collab::ModelShare,
    /// Redraws when tiles written elsewhere arrive.
    _tile_events: Task<()>,
}

impl MatterEditorPanel {
    /// Construct the panel.  Call from inside a `cx.open_window` callback so
    /// that `window` is available for `ColorPickerState::new`.
    /// Construct the panel.
    ///
    /// `brush_dropdown` and `brush_registry` must be created in the enclosing
    /// `cx.open_window` callback where a `Window` reference is available.
    pub fn new(
        document: Document,
        fg_picker: Entity<ColorPickerState>,
        bg_picker: Entity<ColorPickerState>,
        brush_dropdown: Entity<DropdownState<Vec<BrushDropdownItem>>>,
        brush_registry: Arc<BrushRegistry>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let doc_arc = Arc::new(RwLock::new(document));

        let canvas = cx.new(|cx| CanvasViewport::new(doc_arc.clone(), brush_registry.clone(), cx));

        let mut subs = Vec::new();

        // Every edit notifies the canvas; the panel follows it, which also publishes the change.
        subs.push(cx.observe(&canvas, |_, _, cx| cx.notify()));

        let share = ui::collab::share_model(crate::sharing::SHARED_FIELDS, window, cx);
        let mut events = engine_fs::subscribe();
        let tile_events = cx.spawn(async move |this, cx| loop {
            // The bus outlives everyone, so an error means events were missed.
            let event = events.recv().await.ok();
            let alive = this.update(cx, |this: &mut Self, cx| {
                this.on_tiles_changed(event.as_ref(), cx)
            });
            if alive.is_err() {
                break;
            }
        });

        // Foreground colour picker → tool state
        {
            let doc = doc_arc.clone();
            subs.push(
                cx.subscribe(&fg_picker, move |_, _, ev: &ColorPickerEvent, cx| {
                    if let ColorPickerEvent::Change(Some(hsla)) = ev {
                        doc.write().tool_state.foreground_color = (*hsla).into();
                        cx.notify();
                    }
                }),
            );
        }

        // Background colour picker → tool state
        {
            let doc = doc_arc.clone();
            subs.push(
                cx.subscribe(&bg_picker, move |_, _, ev: &ColorPickerEvent, cx| {
                    if let ColorPickerEvent::Change(Some(hsla)) = ev {
                        doc.write().tool_state.background_color = (*hsla).into();
                        cx.notify();
                    }
                }),
            );
        }

        // Brush dropdown selection → tool state
        {
            let doc = doc_arc.clone();
            subs.push(cx.subscribe(
                &brush_dropdown,
                move |_, _, ev: &DropdownEvent<Vec<BrushDropdownItem>>, cx| {
                    if let DropdownEvent::Confirm(Some(id)) = ev {
                        doc.write().tool_state.active_brush_id = id.clone();
                        cx.notify();
                    }
                },
            ));
        }

        // Brush size slider (1–300 px, step 1)
        let brush_size = cx.new(|_| {
            SliderState::new()
                .min(1.0)
                .max(300.0)
                .step(1.0)
                .default_value(doc_arc.read().tool_state.brush_size)
        });
        {
            let doc = doc_arc.clone();
            subs.push(
                cx.subscribe(&brush_size, move |_, _, ev: &SliderEvent, cx| {
                    let SliderEvent::Change(v) = ev;
                    doc.write().tool_state.brush_size = v.end();
                    cx.notify();
                }),
            );
        }

        Self {
            focus_handle: cx.focus_handle(),
            document: doc_arc,
            canvas,
            fg_picker,
            bg_picker,
            brush_dropdown,
            brush_size,
            _brush_registry: brush_registry,
            _subs: subs,
            _share: share,
            _tile_events: tile_events,
        }
    }
}

impl Panel for MatterEditorPanel {
    fn panel_name(&self) -> &'static str {
        "matter_editor"
    }

    fn title(&self, _window: &Window, _cx: &App) -> AnyElement {
        rust_i18n::t!("Matter.Title").to_string().into_any_element()
    }

    fn tab_icon(&self, _cx: &App) -> Option<IconName> {
        Some(IconName::EditPencil)
    }

    fn tab_unsaved(&self, _cx: &App) -> bool {
        self.document.read().has_unwritten_layers()
    }

    fn can_save_tab(&self, _cx: &App) -> bool {
        self.document.read().can_save()
    }

    fn save_tab(&mut self, _: &mut Window, _cx: &mut App) -> ui::dock::SaveTab {
        Task::ready(self.document.write().save())
    }
}

impl EventEmitter<PanelEvent> for MatterEditorPanel {}

impl MatterEditorPanel {
    /// Register the document's history with the host's undo histories
    /// (Pulsar-Native#931), so the host's Edit menu and Undo/Redo reach it.
    pub fn set_undo_service(&mut self, service: plugin_editor_api::UndoService) {
        let doc = self.document.read();
        if let Some(path) = doc.path() {
            doc.history.register(&service, path);
        }
    }

    /// Redraws after a file of the bundle was written by someone else; `None`
    /// when events were missed.
    fn on_tiles_changed(
        &mut self,
        event: Option<&engine_fs::events::FsEvent>,
        cx: &mut Context<Self>,
    ) {
        {
            let doc = self.document.read();
            let Some(bundle) = doc.path() else { return };
            if event.is_some_and(|e| {
                e.source != engine_fs::events::FsEventSource::Remote || !e.path.starts_with(bundle)
            }) {
                return;
            }
            // Dropping the write guard moves the revision the canvas draws from.
            drop(doc.pif.write());
        }
        self.canvas.update(cx, |_, cx| cx.notify());
    }

    fn undo(&mut self, cx: &mut Context<Self>) {
        let _ = self.document.write().history.undo();
        self.canvas.update(cx, |_, cx| cx.notify());
        cx.notify();
    }

    fn redo(&mut self, cx: &mut Context<Self>) {
        let _ = self.document.write().history.redo();
        self.canvas.update(cx, |_, cx| cx.notify());
        cx.notify();
    }
}

impl Focusable for MatterEditorPanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for MatterEditorPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let canvas_id = self.canvas.entity_id();
        let zoom = self.canvas.read(cx).zoom();

        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(theme.background)
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                if event.keystroke.modifiers.secondary() && event.keystroke.key == "s" {
                    cx.stop_propagation();
                    if let Err(error) = this.document.write().save() {
                        tracing::warn!("matter editor: not saved: {error}");
                    }
                    cx.notify();
                }
            }))
            // The host's shared Undo/Redo (Ctrl/Cmd+Z, Ctrl/Cmd+Shift+Z,
            // Ctrl+Y) and the Edit menu, for this document (#931).
            .on_action(cx.listener(|this, _: &plugin_editor_api::Undo, _, cx| this.undo(cx)))
            .on_action(cx.listener(|this, _: &plugin_editor_api::Redo, _, cx| this.redo(cx)))
            .child({
                let doc = self.document.read();
                render_toolbar(
                    &doc,
                    self.document.clone(),
                    &self.canvas,
                    zoom,
                    self.focus_handle.clone(),
                    theme,
                )
            })
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .child(render_layers_panel(self.document.clone(), canvas_id, theme))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .relative()
                            .child(self.canvas.clone()),
                    )
                    .child(render_properties_panel(
                        &self.document.read(),
                        &self.fg_picker,
                        &self.bg_picker,
                        &self.brush_dropdown,
                        &self.brush_size,
                        theme,
                    )),
            )
    }
}
