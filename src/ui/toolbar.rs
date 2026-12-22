//! Toolbar rendering

use gpui::*;
use parking_lot::RwLock;
use rust_i18n::t;
use std::sync::Arc;
use ui::{
    button::{Button, ButtonVariants},
    IconName, Theme,
};

use crate::state::{ActiveTool, Document};

/// `canvas` is notified after undo/redo so it redraws (which also rebuilds
/// the panel around it).
pub fn render_toolbar(
    doc: &Document,
    document: Arc<RwLock<Document>>,
    canvas: EntityId,
    focus: FocusHandle,
    theme: &Theme,
) -> impl IntoElement {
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
        // ── Zoom label ─────────────────────────────────────────────────────
        .child(
            div()
                .text_xs()
                .text_color(theme.foreground.opacity(0.6))
                .px_2()
                .child(t!("Matter.Zoom100").to_string()), // TODO: bind to viewport zoom
        )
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
