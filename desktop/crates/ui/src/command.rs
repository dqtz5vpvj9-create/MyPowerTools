//! Command palette / quick-search result row component.

use cpui::{Color, CursorIcon, IconName, Response, Style, Ui};

use crate::status::{StatusTone, tone_badge};
use crate::tokens::{palette_of, radius};

/// Data for a single command palette or quick-launcher result row.
#[derive(Debug, Clone, Copy)]
pub struct CommandResult<'a> {
    /// Command title.
    pub title: &'a str,
    /// Optional concise secondary description or path.
    pub subtitle: Option<&'a str>,
    /// Optional leading icon.
    pub icon: Option<IconName>,
    /// Optional category pill (e.g. `"Clipboard"`, `"Window"`).
    pub category: Option<&'a str>,
    /// Optional inline badge with tone.
    pub badge: Option<(&'a str, StatusTone)>,
    /// Optional keyboard shortcut hint rendered as a key cap.
    pub shortcut: Option<&'a str>,
    /// Highlights the row as keyboard-selected when `true`.
    pub selected: bool,
    /// Disables interaction and dims the row when `true`.
    pub disabled: bool,
}

impl<'a> CommandResult<'a> {
    /// Creates a command result descriptor with the given title.
    pub const fn new(title: &'a str) -> Self {
        Self {
            title,
            subtitle: None,
            icon: None,
            category: None,
            badge: None,
            shortcut: None,
            selected: false,
            disabled: false,
        }
    }

    /// Sets the secondary description line.
    pub const fn subtitle(mut self, subtitle: &'a str) -> Self {
        self.subtitle = Some(subtitle);
        self
    }

    /// Sets the leading icon.
    pub const fn icon(mut self, icon: IconName) -> Self {
        self.icon = Some(icon);
        self
    }

    /// Sets a muted category label displayed near the shortcut.
    pub const fn category(mut self, category: &'a str) -> Self {
        self.category = Some(category);
        self
    }

    /// Sets an inline status/kind badge beside the title.
    pub const fn badge(mut self, label: &'a str, tone: StatusTone) -> Self {
        self.badge = Some((label, tone));
        self
    }

    /// Sets a trailing keyboard shortcut key cap (e.g. `"Ctrl+K"`).
    pub const fn shortcut(mut self, shortcut: &'a str) -> Self {
        self.shortcut = Some(shortcut);
        self
    }

    /// Marks this result row as currently selected.
    pub const fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }

    /// Disables interaction on this row.
    pub const fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }
}

/// Renders a compact command result row with active cobalt highlight, icon tile, title, optional
/// subtitle, category label, badge, and shortcut key cap.
pub fn command_result_row(ui: &mut Ui<'_>, item: CommandResult<'_>) -> Response {
    let t = ui.theme();
    let pal = palette_of(&t);
    let clear = Color::hex(0).alpha(0.0);

    let bg = if item.selected {
        pal.accent_soft
    } else {
        clear
    };
    let border = if item.selected {
        pal.accent.alpha(if pal.is_dark { 0.42 } else { 0.28 })
    } else {
        clear
    };
    let bar = if item.selected { t.accent } else { clear };
    let hover_bg = if item.selected {
        pal.accent_soft
    } else {
        pal.bg_muted
    };

    let (_, resp) = ui
        .row()
        .w_fill()
        .min_h(38)
        .px(8)
        .py(6)
        .gap(9)
        .items_center()
        .bg(bg)
        .border(1, border)
        .rounded(radius::CONTROL)
        .disabled(item.disabled)
        .hover(|s| s.bg(hover_bg))
        .active(|s| s.bg(pal.sidebar_hover_bg))
        .children_with_response(|ui| {
            ui.container(Style::default().w(3).h(18).rounded(2).bg(bar));
            if let Some(icon) = item.icon {
                let tile_bg = if item.selected {
                    pal.bg_surface
                } else {
                    pal.bg_muted
                };
                let tile_color = if item.selected {
                    pal.accent
                } else {
                    t.muted_foreground
                };
                let tile = Style::row()
                    .size(26, 26)
                    .center()
                    .bg(tile_bg)
                    .border(1, pal.border)
                    .rounded(radius::CONTROL);
                ui.container(tile).children(|ui| {
                    ui.icon(icon).size(14).text_color(tile_color);
                });
            }
            ui.column().w_fill().gap(1).children(|ui| {
                ui.row().w_fill().gap(6).items_center().children(|ui| {
                    let title = ui.text(item.title).text_color(t.foreground).truncate();
                    if item.selected {
                        title.font_semibold();
                    } else {
                        title.font_medium();
                    }
                    if let Some((label, tone)) = item.badge {
                        tone_badge(ui, label, tone, None);
                    }
                });
                if let Some(subtitle) = item.subtitle {
                    ui.text(subtitle)
                        .text_sm()
                        .text_color(t.muted_foreground)
                        .truncate();
                }
            });
            ui.row().gap(6).items_center().children(|ui| {
                if let Some(category) = item.category {
                    ui.text(category).text_sm().text_color(t.muted_foreground);
                }
                if let Some(shortcut) = item.shortcut {
                    ui.kbd(shortcut);
                }
            });
        });

    if resp.hovered() && !item.disabled {
        ui.set_cursor(CursorIcon::Pointer);
    }
    resp
}
