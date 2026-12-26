//! Navigation sidebar panel, section labels, and rows with icons, counts, and status dots.

use std::fmt::Display;

use cpui::{Color, IconName, Response, Style, Theme, Ui};

use crate::status::{StatusKind, count_pill, status_dot};
use crate::tokens::{layout, palette_of, radius};

/// Configuration for a sidebar navigation row.
#[derive(Debug, Clone, Copy)]
pub struct SidebarRow<'a> {
    /// Primary navigation label.
    pub label: &'a str,
    /// Optional leading icon.
    pub icon: Option<IconName>,
    /// Optional trailing counter (displayed with tabular numerals).
    pub count: Option<usize>,
    /// Optional trailing status indicator dot.
    pub status: Option<StatusKind>,
    /// Disables interaction when `true`.
    pub disabled: bool,
}

impl<'a> SidebarRow<'a> {
    /// Creates a sidebar row with the given display label.
    pub const fn new(label: &'a str) -> Self {
        Self {
            label,
            icon: None,
            count: None,
            status: None,
            disabled: false,
        }
    }

    /// Sets the leading icon.
    pub const fn icon(mut self, icon: IconName) -> Self {
        self.icon = Some(icon);
        self
    }

    /// Sets the trailing numeric count.
    pub const fn count(mut self, count: usize) -> Self {
        self.count = Some(count);
        self
    }

    /// Sets an optional live status dot shown next to the label.
    pub const fn status(mut self, status: StatusKind) -> Self {
        self.status = Some(status);
        self
    }

    /// Marks the row disabled.
    pub const fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }
}

/// Renders a compact vertical sidebar container with a tinted gray/blue background and right border
/// feel provided via a thin hairline frame.
pub fn sidebar_panel<R>(ui: &mut Ui<'_>, width: f32, f: impl FnOnce(&mut Ui<'_>) -> R) -> R {
    let t = ui.theme();
    let pal = palette_of(&t);
    let w = if width > 0.0 {
        width
    } else {
        layout::SIDEBAR_WIDTH
    };
    ui.row().w(w).h_fill().gap(0).items_stretch().children(|ui| {
        let out = ui
            .column()
            .w_fill()
            .h_fill()
            .p(8)
            .gap(2)
            .bg(pal.sidebar_bg)
            .children(f);
        ui.container(Style::default().w(1).h_fill().bg(pal.border));
        out
    })
}

/// Renders a compact muted uppercase-style section heading inside a sidebar.
pub fn sidebar_section_label(ui: &mut Ui<'_>, label: impl Display) {
    let t = ui.theme();
    ui.row().w_fill().px(10).pt(10).pb(3).children(|ui| {
        ui.text(label)
            .text_size(11)
            .font_semibold()
            .letter_spacing(0.4)
            .text_color(t.muted_foreground)
            .truncate();
    });
}

/// Renders a keyboard-accessible sidebar navigation row bound to `current`.
///
/// Built on CPUI's native `sidebar_item` for full Tab order, focus ring, Space/Enter activation,
/// and screen-reader `Link`/`AriaCurrent::Page` semantics, enhanced with a restrained cobalt
/// active indicator bar and subtle tinted active surface.
pub fn sidebar_row<V: PartialEq>(
    ui: &mut Ui<'_>,
    current: &mut V,
    value: V,
    row: SidebarRow<'_>,
) -> Response {
    let t = ui.theme();
    let pal = palette_of(&t);
    let selected = *current == value;
    let bar_color = if selected {
        t.accent
    } else {
        Color::hex(0).alpha(0.0)
    };
    let scoped = Theme {
        muted: if selected {
            pal.sidebar_active_bg
        } else {
            pal.sidebar_hover_bg
        },
        muted_foreground: if selected {
            t.foreground
        } else {
            t.muted_foreground
        },
        radius_sm: radius::CONTROL,
        ..t
    };

    ui.row()
        .w_fill()
        .gap(2)
        .items_center()
        .disabled(row.disabled)
        .children(|ui| {
            ui.container(Style::default().w(3).h(14).rounded(2).bg(bar_color));
            let resp = ui.with_theme(scoped, |ui| {
                let mut item = ui.sidebar_item(current, value, row.label);
                if let Some(icon) = row.icon {
                    item = item.icon(icon);
                }
                if let Some(count) = row.count {
                    item = item.badge(count);
                }
                item.response()
            });
            if let Some(status) = row.status {
                status_dot(ui, status, 6.0);
            }
            resp
        })
}

/// Renders a compact stateless sidebar row (for custom routing or action triggers) with icon,
/// optional count pill, status dot, hover state, and active cobalt accent bar.
pub fn sidebar_action_row(ui: &mut Ui<'_>, active: bool, row: SidebarRow<'_>) -> Response {
    let t = ui.theme();
    let pal = palette_of(&t);
    let base_bg = if active {
        pal.sidebar_active_bg
    } else {
        Color::hex(0).alpha(0.0)
    };
    let hover_bg = if active {
        pal.sidebar_active_bg
    } else {
        pal.sidebar_hover_bg
    };
    let bar_color = if active {
        t.accent
    } else {
        Color::hex(0).alpha(0.0)
    };
    let icon_color = if active {
        t.accent
    } else {
        t.muted_foreground
    };

    let (_, resp) = ui
        .row()
        .w_fill()
        .min_h(t.row_height)
        .px(6)
        .py(3)
        .gap(6)
        .items_center()
        .rounded(radius::CONTROL)
        .bg(base_bg)
        .disabled(row.disabled)
        .hover(|s| s.bg(hover_bg))
        .active(|s| s.bg(pal.sidebar_active_bg))
        .children_with_response(|ui| {
            ui.container(Style::default().w(3).h(14).rounded(2).bg(bar_color));
            if let Some(icon) = row.icon {
                ui.icon(icon).size(15).text_color(icon_color);
            }
            let text = ui.text(row.label).w_fill().truncate();
            if active {
                text.font_semibold().text_color(t.foreground);
            } else {
                text.font_medium().text_color(t.foreground);
            }
            if let Some(status) = row.status {
                status_dot(ui, status, 6.0);
            }
            if let Some(count) = row.count {
                count_pill(ui, count, active);
            }
        });
    if resp.hovered() && !row.disabled {
        ui.set_cursor(cpui::CursorIcon::Pointer);
    }
    resp
}
