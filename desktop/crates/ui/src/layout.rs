//! Structural components: tool header, section headings, toolbar, cards, simple rows,
//! key-value rows, and confirm/cancel action pairs.

use std::fmt::Display;

use cpui::{Color, CursorIcon, IconName, Response, Style, Ui};

use crate::status::{StatusKind, StatusTone, status_badge, status_badge_with_label, tone_badge};
use crate::tokens::{palette_of, radius};

/// Header descriptor for a tool view.
#[derive(Debug, Clone, Copy)]
pub struct ToolHeader<'a> {
    /// Tool title.
    pub title: &'a str,
    /// Optional concise description beneath the title.
    pub subtitle: Option<&'a str>,
    /// Optional leading tool icon.
    pub icon: Option<IconName>,
    /// Optional status badge shown beside the title.
    pub status: Option<StatusKind>,
    /// Optional override text for the status badge.
    pub status_label: Option<&'a str>,
}

impl<'a> ToolHeader<'a> {
    /// Creates a tool header descriptor with the given title.
    pub const fn new(title: &'a str) -> Self {
        Self {
            title,
            subtitle: None,
            icon: None,
            status: None,
            status_label: None,
        }
    }

    /// Sets the subtitle line shown beneath the title.
    pub const fn subtitle(mut self, subtitle: &'a str) -> Self {
        self.subtitle = Some(subtitle);
        self
    }

    /// Sets the leading tool icon rendered in a subtle framed tile.
    pub const fn icon(mut self, icon: IconName) -> Self {
        self.icon = Some(icon);
        self
    }

    /// Sets the optional status badge displayed beside the title.
    pub const fn status(mut self, status: StatusKind) -> Self {
        self.status = Some(status);
        self
    }

    /// Overrides the text label shown on the status badge.
    pub const fn status_label(mut self, label: &'a str) -> Self {
        self.status_label = Some(label);
        self
    }
}

/// Renders a compact tool header with an icon tile, title, optional status badge, subtitle,
/// trailing action slot, and a bottom hairline divider.
pub fn tool_header<R>(
    ui: &mut Ui<'_>,
    header: ToolHeader<'_>,
    actions: impl FnOnce(&mut Ui<'_>) -> R,
) -> R {
    let t = ui.theme();
    let pal = palette_of(&t);
    ui.column().w_fill().gap(0).children(|ui| {
        let out = ui
            .row()
            .w_fill()
            .px(16)
            .py(11)
            .gap(12)
            .items_center()
            .bg(pal.bg_surface)
            .children(|ui| {
                if let Some(icon) = header.icon {
                    let tile = Style::row()
                        .size(32, 32)
                        .center()
                        .bg(pal.accent_soft)
                        .border(1, pal.accent.alpha(if pal.is_dark { 0.30 } else { 0.18 }))
                        .rounded(radius::CONTROL);
                    ui.container(tile).children(|ui| {
                        ui.icon(icon).size(16).text_color(pal.accent);
                    });
                }
                ui.column().w_fill().gap(2).children(|ui| {
                    ui.row().w_fill().gap(8).items_center().children(|ui| {
                        ui.text(header.title)
                            .text_size(t.font_size_heading)
                            .font_semibold()
                            .text_color(t.foreground)
                            .truncate();
                        if let Some(status) = header.status {
                            match header.status_label {
                                Some(label) => status_badge_with_label(ui, status, label),
                                None => status_badge(ui, status),
                            };
                        }
                    });
                    if let Some(subtitle) = header.subtitle {
                        ui.text(subtitle)
                            .text_sm()
                            .text_color(t.muted_foreground)
                            .truncate();
                    }
                });
                ui.row().gap(6).items_center().children(actions)
            });
        ui.container(Style::default().w_fill().h(1).bg(pal.border));
        out
    })
}

/// Convenience wrapper for a [`tool_header`] with no trailing actions.
pub fn tool_header_simple(ui: &mut Ui<'_>, header: ToolHeader<'_>) {
    tool_header(ui, header, |_| {});
}

/// Renders a section heading with an optional quiet description line.
pub fn section_heading(ui: &mut Ui<'_>, title: impl Display, description: Option<&str>) {
    section_heading_with_action(ui, title, description, |_| {});
}

/// Renders a section heading with an optional description and right-aligned action slot.
pub fn section_heading_with_action<R>(
    ui: &mut Ui<'_>,
    title: impl Display,
    description: Option<&str>,
    action: impl FnOnce(&mut Ui<'_>) -> R,
) -> R {
    let t = ui.theme();
    ui.row()
        .w_fill()
        .gap(12)
        .items_center()
        .justify_between()
        .children(|ui| {
            ui.column().w_fill().gap(1).children(|ui| {
                ui.text(title)
                    .text_size(14)
                    .font_semibold()
                    .text_color(t.foreground)
                    .truncate();
                if let Some(description) = description {
                    ui.text(description)
                        .text_sm()
                        .text_color(t.muted_foreground);
                }
            });
            ui.row().gap(6).items_center().children(action)
        })
}

/// Renders a tight framed horizontal toolbar for filters, segmented controls, and actions.
pub fn toolbar<R>(ui: &mut Ui<'_>, f: impl FnOnce(&mut Ui<'_>) -> R) -> R {
    let t = ui.theme();
    let pal = palette_of(&t);
    let style = Style::row()
        .w_fill()
        .min_h(t.control_height + 10.0)
        .px(8)
        .py(5)
        .gap(6)
        .items_center()
        .bg(pal.bg_surface)
        .border(1, pal.border)
        .rounded(radius::CONTROL);
    ui.container(style).children(f)
}

/// Groups closely related controls inside a [`toolbar`].
pub fn toolbar_group<R>(ui: &mut Ui<'_>, f: impl FnOnce(&mut Ui<'_>) -> R) -> R {
    ui.row().gap(4).items_center().children(f)
}

/// Pushes subsequent items to the far end of a [`toolbar`].
pub fn toolbar_spacer(ui: &mut Ui<'_>) {
    ui.spacer();
}

/// Visual emphasis variant for [`card`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CardStyle {
    /// Crisp elevated-by-contrast surface card with a 1 px hairline border.
    #[default]
    Default,
    /// Quieter muted card for nested metadata or secondary panels.
    Subtle,
    /// Clickable card with subtle hover border and surface feedback.
    Interactive,
}

/// Renders a compact bordered card container and returns `(closure_result, response)`.
pub fn card<R>(
    ui: &mut Ui<'_>,
    style_kind: CardStyle,
    f: impl FnOnce(&mut Ui<'_>) -> R,
) -> (R, Response) {
    let t = ui.theme();
    let pal = palette_of(&t);
    let base_bg = match style_kind {
        CardStyle::Default | CardStyle::Interactive => pal.bg_card,
        CardStyle::Subtle => pal.bg_muted,
    };
    let mut c = ui
        .column()
        .w_fill()
        .p(12)
        .gap(10)
        .bg(base_bg)
        .border(1, pal.border)
        .rounded(radius::CARD);

    if matches!(style_kind, CardStyle::Default | CardStyle::Interactive) {
        c = c.shadow(8, 1, t.shadow);
    }

    let (result, resp) = match style_kind {
        CardStyle::Interactive => c
            .hover(|s| s.bg(pal.bg_card_hover).border(1, pal.border_strong))
            .active(|s| s.bg(pal.bg_muted))
            .children_with_response(f),
        CardStyle::Default | CardStyle::Subtle => c.children_with_response(f),
    };

    if matches!(style_kind, CardStyle::Interactive) && resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    (result, resp)
}

/// Convenience wrapper for a non-interactive [`CardStyle::Default`] card.
pub fn surface_card<R>(ui: &mut Ui<'_>, f: impl FnOnce(&mut Ui<'_>) -> R) -> R {
    card(ui, CardStyle::Default, f).0
}

/// Descriptor for a compact list/settings row.
#[derive(Debug, Clone, Copy)]
pub struct SimpleRow<'a> {
    /// Primary row title.
    pub title: &'a str,
    /// Optional secondary description line.
    pub description: Option<&'a str>,
    /// Optional leading icon.
    pub icon: Option<IconName>,
    /// Optional inline pill label rendered after the title.
    pub badge: Option<(&'a str, StatusTone)>,
    /// Disables hover/click feedback and dims the row.
    pub disabled: bool,
}

impl<'a> SimpleRow<'a> {
    /// Creates a simple row descriptor.
    pub const fn new(title: &'a str) -> Self {
        Self {
            title,
            description: None,
            icon: None,
            badge: None,
            disabled: false,
        }
    }

    /// Sets the muted description displayed beneath the title.
    pub const fn description(mut self, description: &'a str) -> Self {
        self.description = Some(description);
        self
    }

    /// Sets the leading icon.
    pub const fn icon(mut self, icon: IconName) -> Self {
        self.icon = Some(icon);
        self
    }

    /// Sets an inline semantic badge rendered next to the title.
    pub const fn badge(mut self, label: &'a str, tone: StatusTone) -> Self {
        self.badge = Some((label, tone));
        self
    }

    /// Disables interaction and dims the row.
    pub const fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }
}

/// Renders a tight hover-responsive row with icon, title, optional badge, description, and
/// trailing control slot.
pub fn simple_row<R>(
    ui: &mut Ui<'_>,
    row: SimpleRow<'_>,
    trailing: impl FnOnce(&mut Ui<'_>) -> R,
) -> (R, Response) {
    let t = ui.theme();
    let pal = palette_of(&t);
    let clear = Color::hex(0).alpha(0.0);

    ui.row()
        .w_fill()
        .min_h(t.row_height + 6.0)
        .px(10)
        .py(7)
        .gap(10)
        .items_center()
        .rounded(radius::CONTROL)
        .bg(clear)
        .disabled(row.disabled)
        .hover(|s| s.bg(pal.bg_muted))
        .active(|s| s.bg(pal.sidebar_hover_bg))
        .children_with_response(|ui| {
            if let Some(icon) = row.icon {
                ui.icon(icon).size(15).text_color(t.muted_foreground);
            }
            ui.column().w_fill().gap(1).children(|ui| {
                ui.row().w_fill().gap(6).items_center().children(|ui| {
                    ui.text(row.title)
                        .font_medium()
                        .text_color(t.foreground)
                        .truncate();
                    if let Some((badge_label, tone)) = row.badge {
                        tone_badge(ui, badge_label, tone, None);
                    }
                });
                if let Some(description) = row.description {
                    ui.text(description)
                        .text_sm()
                        .text_color(t.muted_foreground)
                        .truncate();
                }
            });
            ui.row().gap(6).items_center().children(trailing)
        })
}

/// Renders a compact key-value metadata row.
pub fn key_value_row(ui: &mut Ui<'_>, key: impl Display, value: impl Display, mono: bool) {
    let t = ui.theme();
    ui.row()
        .w_fill()
        .py(3)
        .gap(12)
        .items_center()
        .justify_between()
        .children(|ui| {
            ui.text(key).text_sm().text_color(t.muted_foreground);
            ui.text(value)
                .text_sm()
                .text_color(t.foreground)
                .selectable()
                .when(mono, |el| el.mono());
        });
}

/// Configuration for a [`confirm_cancel`] button pair.
#[derive(Debug, Clone, Copy)]
pub struct ConfirmCancel<'a> {
    /// Confirm button label.
    pub confirm_label: &'a str,
    /// Cancel button label.
    pub cancel_label: &'a str,
    /// Renders the confirm button in the destructive danger style when `true`.
    pub danger: bool,
    /// Shows a loading spinner on the confirm button and blocks activation.
    pub loading: bool,
    /// Disables the confirm button (cancel stays enabled unless the enclosing scope is disabled).
    pub disabled: bool,
    /// Optional leading icon on the confirm button.
    pub confirm_icon: Option<IconName>,
    /// Aligns the pair to the trailing edge when `true`.
    pub align_end: bool,
}

impl<'a> ConfirmCancel<'a> {
    /// Creates a standard Confirm / Cancel action pair.
    pub const fn new(confirm_label: &'a str, cancel_label: &'a str) -> Self {
        Self {
            confirm_label,
            cancel_label,
            danger: false,
            loading: false,
            disabled: false,
            confirm_icon: None,
            align_end: true,
        }
    }

    /// Marks the confirm action as destructive.
    pub const fn danger(mut self) -> Self {
        self.danger = true;
        self
    }

    /// Shows a loading indicator on the confirm button.
    pub const fn loading(mut self, loading: bool) -> Self {
        self.loading = loading;
        self
    }

    /// Disables the confirm button without disabling cancel.
    pub const fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    /// Adds a leading icon to the confirm button.
    pub const fn confirm_icon(mut self, icon: IconName) -> Self {
        self.confirm_icon = Some(icon);
        self
    }

    /// Aligns buttons to the leading edge instead of the trailing edge.
    pub const fn align_start(mut self) -> Self {
        self.align_end = false;
        self
    }
}

/// Interaction result of [`confirm_cancel`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ConfirmOutcome {
    /// `true` when the confirm button was clicked or activated this frame.
    pub confirmed: bool,
    /// `true` when the cancel button was clicked or activated this frame.
    pub cancelled: bool,
}

impl ConfirmOutcome {
    /// Returns `true` if either button fired this frame.
    pub const fn is_any(self) -> bool {
        self.confirmed || self.cancelled
    }
}

/// Renders a compact Cancel / Confirm button pair with proper visual hierarchy and danger state.
pub fn confirm_cancel(ui: &mut Ui<'_>, spec: ConfirmCancel<'_>) -> ConfirmOutcome {
    let mut row = ui.row().w_fill().gap(8).items_center();
    if spec.align_end {
        row = row.justify_end();
    } else {
        row = row.justify_start();
    }
    row.children(|ui| {
        let cancelled = ui.button(spec.cancel_label).outline().clicked();
        let mut confirm = ui.button(spec.confirm_label);
        if spec.danger {
            confirm = confirm.danger();
        } else {
            confirm = confirm.primary();
        }
        if let Some(icon) = spec.confirm_icon {
            confirm = confirm.icon(icon);
        }
        let confirmed = confirm
            .loading(spec.loading)
            .disabled(spec.disabled)
            .clicked();
        ConfirmOutcome {
            confirmed,
            cancelled,
        }
    })
}
