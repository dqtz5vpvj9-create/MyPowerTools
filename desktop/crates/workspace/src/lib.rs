//! Native CPUI shell chrome, workbench home dashboard, and tool catalog for MyPowerTools.

mod catalog;
mod chrome;
mod home;
mod snapshot;
mod theme;
mod widgets;

#[cfg(test)]
mod tests;

use cpui::{Shortcut, Ui};
use serde_json::{Value, json};

use crate::snapshot::SnapshotView;
use crate::theme::palette_for;

pub use crate::theme::{dark_theme, light_theme};

/// Emitted shell event `(name, payload)`.
pub(crate) type WorkspaceEvent = (String, Value);

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum SidebarMode {
    #[default]
    Auto,
    Expanded,
    Collapsed,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum CatalogFilter {
    #[default]
    All,
    Favorites,
    Enabled,
}

/// Top-level workspace chrome and built-in `home` / `tools` views.
#[derive(Debug, Default)]
pub struct Workspace {
    sidebar_mode: SidebarMode,
    home_query: String,
    home_category: Option<String>,
    catalog_query: String,
    catalog_filter: CatalogFilter,
    catalog_category: Option<String>,
    pinned_quick_tools: Vec<String>,
}

impl Workspace {
    /// Draws the shell chrome, handles `"home"` and `"tools"` internally, and delegates other
    /// routes (`"notifications"`, `"settings"`, `"system"`, or a tool id) to `render_page`.
    pub fn show(
        &mut self,
        ui: &mut Ui<'_>,
        route: &str,
        snapshot: &Value,
        render_page: impl FnOnce(&mut Ui<'_>),
    ) -> Option<(String, Value)> {
        let view = SnapshotView::parse(snapshot);
        let palette = palette_for(&ui.theme());
        let active_route = if route.is_empty() { "home" } else { route };
        let mut event: Option<WorkspaceEvent> = None;

        if ui.shortcut_pressed(Shortcut::command('k')) {
            emit(&mut event, "palette", json!({}));
        }

        ui.with_theme(palette.theme, |ui| {
            chrome::render_shell(
                self,
                ui,
                active_route,
                &view,
                &palette,
                &mut event,
                |ws, ui, event| match active_route {
                    "home" => home::render_home(ws, ui, &view, &palette, event),
                    "tools" => catalog::render_catalog(ws, ui, &view, &palette, event),
                    _ => {
                        ui.column()
                            .fill()
                            .bg(palette.theme.background)
                            .children(|ui| render_page(ui));
                    }
                },
            );
        });

        event
    }

    /// Returns the ordered list of tool ids pinned to the workbench quick actions section.
    pub fn pinned_quick_tools(&self) -> &[String] {
        &self.pinned_quick_tools
    }

    /// Replaces the workbench quick action pin list, trimming blanks and deduplicating by id.
    pub fn set_pinned_quick_tools(&mut self, ids: impl IntoIterator<Item = String>) {
        let mut next = Vec::new();
        for raw in ids {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            if !next
                .iter()
                .any(|existing: &String| existing.eq_ignore_ascii_case(trimmed))
            {
                next.push(trimmed.to_string());
            }
        }
        self.pinned_quick_tools = next;
    }

    pub(crate) fn is_quick_pinned(&self, id: &str) -> bool {
        self.pinned_quick_tools
            .iter()
            .any(|pinned| pinned.eq_ignore_ascii_case(id))
    }

    pub(crate) fn toggle_quick_pin(&mut self, id: &str) {
        let trimmed = id.trim();
        if trimmed.is_empty() {
            return;
        }
        if let Some(pos) = self
            .pinned_quick_tools
            .iter()
            .position(|pinned| pinned.eq_ignore_ascii_case(trimmed))
        {
            self.pinned_quick_tools.remove(pos);
        } else {
            self.pinned_quick_tools.push(trimmed.to_string());
        }
    }

    pub(crate) fn clear_quick_pins(&mut self) {
        self.pinned_quick_tools.clear();
    }

    pub(crate) fn sidebar_collapsed(&self, window_width: f32) -> bool {
        match self.sidebar_mode {
            SidebarMode::Auto => window_width < chrome::AUTO_COLLAPSE_WIDTH,
            SidebarMode::Expanded => window_width < chrome::HARD_COLLAPSE_WIDTH,
            SidebarMode::Collapsed => true,
        }
    }

    pub(crate) fn toggle_sidebar(&mut self, window_width: f32) {
        let currently_collapsed = self.sidebar_collapsed(window_width);
        self.sidebar_mode = if currently_collapsed {
            SidebarMode::Expanded
        } else {
            SidebarMode::Collapsed
        };
    }
}

pub(crate) fn emit(target: &mut Option<WorkspaceEvent>, name: &str, payload: Value) {
    if target.is_none() {
        *target = Some((name.to_string(), payload));
    }
}
