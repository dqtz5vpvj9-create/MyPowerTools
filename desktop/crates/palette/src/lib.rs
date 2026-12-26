//! Command palette overlay and keyboard shortcut configuration center for MyPowerTools.
//!
//! Renders purely inside a caller-supplied [`cpui::Ui`] with no window or event loop of its own.
//! All state transitions return `(command, json_args)` actions to the host shell.

pub mod gesture;
pub mod model;
pub mod search;
pub mod theme;

mod palette_view;
mod shortcuts_view;

use cpui::Ui;
use serde_json::Value;

use model::{Route, parse_snapshot};
use palette_view::PaletteState;
use shortcuts_view::ShortcutsState;

/// Reusable page state for both the `"palette"` and `"shortcuts"` routes.
///
/// The host workspace renders this inside its `render_page` closure by passing the current
/// JSON snapshot (containing `_route`, `_busy`, `_error`, `commands`, `tools`, `shortcuts`,
/// and `revision`) and dispatching any returned `(command, args)` pair.
#[derive(Debug, Default)]
pub struct Page {
    last_route: Option<Route>,
    palette: PaletteState,
    shortcuts: ShortcutsState,
}

impl Page {
    /// Draws the active route (`"palette"` or `"shortcuts"`) inside `ui` using `snapshot`.
    ///
    /// Returned commands follow the host contract:
    /// - `("navigate", {"id": toolId, "route": routeId})`
    /// - `("close", {})`
    /// - `(commandId, args)` after validated parameter/safety confirmation
    /// - `("shortcuts.apply", {"revision": n, "edits": [...]})`
    pub fn show(&mut self, ui: &mut Ui<'_>, snapshot: &Value) -> Option<(String, Value)> {
        let data = parse_snapshot(snapshot);
        if self.last_route != Some(data.route) {
            // Never carry armed key recording across route changes.
            if self.last_route.is_some() || data.route != Route::Shortcuts {
                self.shortcuts.cancel_recording();
            }
            self.last_route = Some(data.route);
        }

        let theme = theme::palette_theme(&ui.theme());
        ui.with_theme(theme, |ui| match data.route {
            Route::Palette => self.palette.show(ui, &data),
            Route::Shortcuts => self.shortcuts.show(ui, &data),
        })
    }

    /// Returns whether key recording is currently armed in the shortcut center.
    pub fn is_recording(&self) -> bool {
        self.shortcuts.recording
    }

    /// Pre-populates the palette search query (useful for tests or host focus handoff).
    pub fn set_palette_query(&mut self, query: impl Into<String>) {
        self.palette.query = query.into();
    }

    /// Pre-populates the shortcut center search filter.
    pub fn set_shortcut_query(&mut self, query: impl Into<String>) {
        self.shortcuts.query = query.into();
    }

    /// Selects a shortcut by action ID in the shortcut center.
    pub fn select_shortcut(&mut self, id: impl Into<String>) {
        self.shortcuts.selected_id = Some(id.into());
        self.shortcuts.cancel_recording();
    }

    /// Replaces the binding draft text for `(shortcut_id, platform)`.
    pub fn set_shortcut_draft(
        &mut self,
        shortcut_id: &str,
        platform: &str,
        text: impl Into<String>,
    ) {
        self.shortcuts.drafts.insert(
            (shortcut_id.to_ascii_lowercase(), platform.to_ascii_lowercase()),
            text.into(),
        );
    }

    /// Sets the target editing platform (`"windows"`, `"macos"`, or `"linux"`).
    pub fn set_editor_platform(&mut self, platform: impl Into<String>) {
        self.shortcuts.editor_platform = platform.into();
        self.shortcuts.platform_initialized = true;
    }

    /// Arms or cancels key recording in the shortcut center.
    pub fn set_recording(&mut self, armed: bool) {
        self.shortcuts.recording = armed;
        self.shortcuts.just_armed_recording = false;
    }

    /// Opens the command palette detail/confirmation view for a command ID, if present.
    pub fn open_command_detail(&mut self, snapshot: &Value, command_id: &str) -> bool {
        let data = parse_snapshot(snapshot);
        if let Some(cmd) = data
            .commands
            .iter()
            .find(|c| c.id.eq_ignore_ascii_case(command_id))
        {
            self.palette.open_detail(cmd);
            true
        } else {
            false
        }
    }

    /// Returns the currently highlighted palette row index.
    pub fn palette_selected(&self) -> usize {
        self.palette.selected
    }

    /// Returns the identifier of the currently highlighted palette item, if any.
    pub fn palette_selected_id(&self) -> Option<&str> {
        self.palette.selected_id()
    }

    /// Returns the current palette search query.
    pub fn palette_query(&self) -> &str {
        &self.palette.query
    }

    /// Returns the IDs of recently activated palette items, most recent first.
    pub fn palette_recent_ids(&self) -> Vec<String> {
        self.palette.recent_ids()
    }

    /// Returns whether the palette is currently showing a command's detail/confirm view.
    pub fn palette_in_detail(&self) -> bool {
        self.palette.active_command_id.is_some()
    }

    /// Returns the active command ID in the palette detail view, if open.
    pub fn palette_active_command_id(&self) -> Option<&str> {
        self.palette.active_command_id.as_deref()
    }

    /// Returns the current shortcut center search query.
    pub fn shortcut_query(&self) -> &str {
        &self.shortcuts.query
    }

    /// Returns the currently selected shortcut action ID in the shortcut center.
    pub fn selected_shortcut_id(&self) -> Option<&str> {
        self.shortcuts.selected_id.as_deref()
    }

    /// Returns the unsaved binding draft text for `(shortcut_id, platform)`, if present.
    pub fn shortcut_draft(&self, shortcut_id: &str, platform: &str) -> Option<&str> {
        self.shortcuts
            .drafts
            .get(&(
                shortcut_id.to_ascii_lowercase(),
                platform.to_ascii_lowercase(),
            ))
            .map(String::as_str)
    }

    /// Returns the latest status message shown in the shortcut center.
    pub fn shortcut_status(&self) -> &str {
        &self.shortcuts.status
    }
}
