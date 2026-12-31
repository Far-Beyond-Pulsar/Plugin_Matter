//! Toolbar rendering

use gpui::*;
use parking_lot::RwLock;
use rust_i18n::t;
use std::sync::Arc;
use ui::{
    button::{Button, ButtonVariants},
    IconName, Sizable, Theme,
};

use crate::canvas::CanvasViewport;
use crate::state::{ActiveTool, Document};

/// `canvas_view` is notified after undo/redo so it redraws (which also rebuilds
/// the panel around it).
pub fn render_toolbar(
    doc: &Document,
    document: Arc<RwLock<Document>>,
    canvas_view: &Entity<CanvasViewport>,
    zoom: f32,
    focus: FocusHandle,
    theme: &Theme,
) -> impl IntoElement {
    let canvas = canvas_view.entity_id();
    let can_undo = !doc.history.is_empty_undo();
    let can_redo = !doc.history.is_empty_redo();
    let active_tool = doc.tool_state.active_tool;

    div()
        .flex()
        .w_full()
        .h(px(48.0))
        .bg(theme.sidebar.opacity(0.98))
        .border_b_1()
        .border_color(theme.border.opacity(0.8))
        .items_center()
        .px_2()
        .gap_1()
        // ── Edit menu (Pulsar-Native#1012): Undo/Redo, named for the step ──
        .child(
            plugin_editor_api::EditorMenuStrip::new("matter-editor-menus")
                .menu(
                    plugin_editor_api::EditorMenu::new(t!("Matter.Menu.Edit").to_string())
                        .undo_redo(
                            t!("Matter.Menu.Undo").to_string(),
                            t!("Matter.Menu.Redo").to_string(),
                            Some(doc.history.shared().clone() as _),
                        ),
                )
                .action_context(focus),
        )
        .child(separator(theme))
        // ── History ────────────────────────────────────────────────────────
        .child({
            let doc_undo = document.clone();
            let mut btn = Button::new("undo")
                .icon(IconName::Undo)
                .tooltip(t!("Matter.Undo").to_string());
            if can_undo {
                btn = btn.on_click(move |_, _, cx| {
                    let _ = doc_undo.write().history.undo();
                    cx.notify(canvas);
                });
            }
            btn
        })
        .child({
            let doc_redo = document.clone();
            let mut btn = Button::new("redo")
                .icon(IconName::Redo)
                .tooltip(t!("Matter.Redo").to_string());
            if can_redo {
                btn = btn.on_click(move |_, _, cx| {
                    let _ = doc_redo.write().history.redo();
                    cx.notify(canvas);
                });
            }
            btn
        })
        .child(separator(theme))
        // ── Tools ──────────────────────────────────────────────────────────
        .child(tool_button(
            document.clone(),
            IconName::EditPencil,
            t!("Matter.Tool.Paint").to_string(),
            ActiveTool::Paint,
            active_tool,
        ))
        .child(tool_button(
            document.clone(),
            IconName::Erase,
            t!("Matter.Tool.Eraser").to_string(),
            ActiveTool::Erase,
            active_tool,
        ))
        .child(tool_button(
            document.clone(),
            IconName::Droplet,
            t!("Matter.Tool.Fill").to_string(),
            ActiveTool::Fill,
            active_tool,
        ))
        .child(tool_button(
            document.clone(),
            IconName::Eye,
            t!("Matter.Tool.Eyedropper").to_string(),
            ActiveTool::Eyedropper,
            active_tool,
        ))
        .child(tool_button(
            document.clone(),
            IconName::DragHandGesture,
            t!("Matter.Tool.Pan").to_string(),
            ActiveTool::Pan,
            active_tool,
        ))
        .child(separator(theme))
        // ── Zoom ───────────────────────────────────────────────────────────
        .child({
            let canvas_view = canvas_view.clone();
            Button::new("zoom")
                .ghost()
                .xsmall()
                .label(zoom_label(zoom))
                .tooltip(t!("Matter.ZoomReset").to_string())
                .on_click(move |_, _, cx| canvas_view.update(cx, |view, cx| view.reset_zoom(cx)))
        })
}

fn zoom_label(zoom: f32) -> String {
    t!("Matter.Zoom", percent = (zoom * 100.0).round()).to_string()
}

fn tool_button(
    document: Arc<RwLock<Document>>,
    icon: IconName,
    tooltip_text: String,
    tool: ActiveTool,
    active_tool: ActiveTool,
) -> Button {
    let id = format!("tool_{:?}", icon);
    let mut btn = Button::new(id).icon(icon).tooltip(tooltip_text);

    if active_tool == tool {
        btn = btn.primary();
    }

    btn.on_click(move |_, _, _| {
        document.write().tool_state.active_tool = tool;
    })
}

fn separator(theme: &Theme) -> impl IntoElement {
    div()
        .w(px(1.0))
        .h(px(24.0))
        .bg(theme.border.opacity(0.5))
        .mx_1()
}

#[cfg(test)]
mod tests {
    use super::zoom_label;

    #[test]
    fn the_zoom_is_shown_in_percent() {
        assert_eq!(zoom_label(1.0), "100%");
        assert_eq!(zoom_label(0.729), "73%");
        assert_eq!(zoom_label(32.0), "3200%");
    }
}
