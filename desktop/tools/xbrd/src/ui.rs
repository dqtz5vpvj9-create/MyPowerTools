use cpui::Ui;
use serde_json::Value;

use crate::ui_model::{PageAction, PageNode, PageState};

/// Native CPUI 0.4.3 management surface for XBRD sources, read-only local quota display,
/// service units, panel preview, and redacted settings diagnostics.
///
/// Renders `ui_model::PageState::build` 1:1 through verified `cpui::Ui` primitives so the
/// exact same declarative tree is exercised by deterministic CPU offscreen layout tests.
#[derive(Default)]
pub struct Page {
    state: PageState,
}

impl Page {
    pub fn state(&self) -> &PageState {
        &self.state
    }

    pub fn state_mut(&mut self) -> &mut PageState {
        &mut self.state
    }

    pub fn show(&mut self, ui: &mut Ui<'_>, snapshot: &Value) -> Option<(String, Value)> {
        let tree = self.state.build(snapshot);
        let mut clicked: Option<PageAction> = None;
        render_node(ui, &tree, &mut clicked);
        clicked.and_then(|action| self.state.handle_button(action))
    }
}

fn render_node(ui: &mut Ui<'_>, node: &PageNode, clicked: &mut Option<PageAction>) {
    match node {
        PageNode::Heading(text) => {
            ui.heading(text.as_str());
        }
        PageNode::Text {
            content,
            muted: true,
        } => {
            ui.text(content.as_str()).muted();
        }
        PageNode::Text {
            content,
            muted: false,
        } => {
            ui.text(content.as_str());
        }
        PageNode::Button { label, action, .. } => {
            if ui.button(label.as_str()).clicked() {
                *clicked = Some(action.clone());
            }
        }
        PageNode::Separator => {
            ui.separator();
        }
        PageNode::Row { children, .. } => {
            ui.row().gap(8).children(|ui| {
                for child in children {
                    render_node(ui, child, clicked);
                }
            });
        }
        PageNode::Column {
            bordered: true,
            children,
            ..
        } => {
            ui.column().w_fill().gap(6).p(10).bordered().children(|ui| {
                for child in children {
                    render_node(ui, child, clicked);
                }
            });
        }
        PageNode::Column {
            bordered: false,
            children,
            ..
        } => {
            ui.column().w_fill().gap(6).children(|ui| {
                for child in children {
                    render_node(ui, child, clicked);
                }
            });
        }
    }
}
