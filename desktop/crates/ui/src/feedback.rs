//! Inline status banners (info, success, warning, error), loading indicators,
//! empty states, and determinate/indeterminate progress rows.

use std::fmt::Display;

use cpui::{Color, IconName, Response, Style, Ui};

use crate::tokens::{palette_of, radius};

/// Semantic kind of an inline feedback banner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BannerKind {
    /// Informational notice.
    Info,
    /// Positive confirmation.
    Success,
    /// Non-fatal caution or degraded state.
    Warning,
    /// Error requiring user attention or action.
    Error,
}

impl BannerKind {
    /// Default icon for the banner kind.
    pub const fn icon(self) -> IconName {
        match self {
            BannerKind::Info => IconName::Info,
            BannerKind::Success => IconName::Success,
            BannerKind::Warning => IconName::Warning,
            BannerKind::Error => IconName::Error,
        }
    }

    fn colors(self, pal: &crate::tokens::Palette) -> (Color, Color, Color) {
        let alpha = if pal.is_dark { 0.36 } else { 0.28 };
        match self {
            BannerKind::Info => (pal.info_bg, pal.info_fg, pal.info.alpha(alpha)),
            BannerKind::Success => (pal.success_bg, pal.success_fg, pal.success.alpha(alpha)),
            BannerKind::Warning => (pal.warning_bg, pal.warning_fg, pal.warning.alpha(alpha)),
            BannerKind::Error => (pal.danger_bg, pal.danger_fg, pal.danger.alpha(alpha)),
        }
    }
}

/// Configuration for [`inline_banner`].
#[derive(Debug, Clone, Copy)]
pub struct BannerSpec<'a> {
    /// Semantic severity.
    pub kind: BannerKind,
    /// Optional bold heading line above the message.
    pub title: Option<&'a str>,
    /// Main body text.
    pub message: &'a str,
    /// Optional compact action button label (for example `"Retry"`).
    pub action_label: Option<&'a str>,
    /// Shows a dismiss close button when `true`.
    pub dismissible: bool,
}

impl<'a> BannerSpec<'a> {
    /// Creates an inline banner descriptor.
    pub const fn new(kind: BannerKind, message: &'a str) -> Self {
        Self {
            kind,
            title: None,
            message,
            action_label: None,
            dismissible: false,
        }
    }

    /// Adds a bold title above the message body.
    pub const fn title(mut self, title: &'a str) -> Self {
        self.title = Some(title);
        self
    }

    /// Adds an inline trailing action button.
    pub const fn action(mut self, label: &'a str) -> Self {
        self.action_label = Some(label);
        self
    }

    /// Shows a trailing dismiss icon button.
    pub const fn dismissible(mut self) -> Self {
        self.dismissible = true;
        self
    }
}

/// Interaction result of an inline banner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BannerOutcome {
    /// `true` if the optional action button was clicked this frame.
    pub action_clicked: bool,
    /// `true` if the optional dismiss button was clicked this frame.
    pub dismissed: bool,
}

/// Renders a crisp thin-bordered inline banner with high-contrast text, icon, optional action
/// button, and optional dismiss control.
pub fn inline_banner(ui: &mut Ui<'_>, spec: BannerSpec<'_>) -> BannerOutcome {
    let t = ui.theme();
    let pal = palette_of(&t);
    let (bg, fg, border) = spec.kind.colors(&pal);

    let style = Style::row()
        .w_fill()
        .px(10)
        .py(8)
        .gap(9)
        .items_start()
        .bg(bg)
        .border(1, border)
        .rounded(radius::CONTROL);

    ui.container(style).children(|ui| {
        ui.row().pt(1).children(|ui| {
            ui.icon(spec.kind.icon()).size(15).text_color(fg);
        });
        ui.column().w_fill().gap(2).children(|ui| {
            if let Some(title) = spec.title {
                ui.text(title).font_semibold().text_color(fg);
            }
            ui.text(spec.message).text_sm().text_color(fg);
        });
        let action_clicked = if let Some(label) = spec.action_label {
            ui.button(label).outline().small().clicked()
        } else {
            false
        };
        let dismissed = if spec.dismissible {
            ui.button("Dismiss")
                .icon(IconName::Close)
                .icon_only()
                .ghost()
                .small()
                .tooltip("Dismiss")
                .clicked()
        } else {
            false
        };
        BannerOutcome {
            action_clicked,
            dismissed,
        }
    })
}

/// Renders a compact inline warning notice.
pub fn inline_warning(
    ui: &mut Ui<'_>,
    title: Option<&str>,
    message: impl Display,
) -> BannerOutcome {
    let msg = message.to_string();
    let mut spec = BannerSpec::new(BannerKind::Warning, &msg);
    if let Some(title) = title {
        spec = spec.title(title);
    }
    inline_banner(ui, spec)
}

/// Renders a compact inline error notice.
pub fn inline_error(ui: &mut Ui<'_>, title: Option<&str>, message: impl Display) -> BannerOutcome {
    let msg = message.to_string();
    let mut spec = BannerSpec::new(BannerKind::Error, &msg);
    if let Some(title) = title {
        spec = spec.title(title);
    }
    inline_banner(ui, spec)
}

/// Renders a compact inline informational notice.
pub fn inline_info(ui: &mut Ui<'_>, title: Option<&str>, message: impl Display) -> BannerOutcome {
    let msg = message.to_string();
    let mut spec = BannerSpec::new(BannerKind::Info, &msg);
    if let Some(title) = title {
        spec = spec.title(title);
    }
    inline_banner(ui, spec)
}

/// Renders a compact inline success notice.
pub fn inline_success(
    ui: &mut Ui<'_>,
    title: Option<&str>,
    message: impl Display,
) -> BannerOutcome {
    let msg = message.to_string();
    let mut spec = BannerSpec::new(BannerKind::Success, &msg);
    if let Some(title) = title {
        spec = spec.title(title);
    }
    inline_banner(ui, spec)
}

/// Renders a centered loading state with spinner, primary label, and optional detail text.
pub fn loading_state(ui: &mut Ui<'_>, label: impl Display, detail: Option<&str>) {
    let t = ui.theme();
    ui.column()
        .w_fill()
        .py(28)
        .px(16)
        .gap(8)
        .center()
        .children(|ui| {
            ui.spinner().size(18);
            ui.text(label).font_medium().text_color(t.foreground);
            if let Some(detail) = detail {
                ui.text(detail).text_sm().text_color(t.muted_foreground);
            }
        });
}

/// Renders a compact inline spinner + label suitable for toolbars and footers.
pub fn loading_inline(ui: &mut Ui<'_>, label: impl Display) {
    let t = ui.theme();
    ui.row().gap(6).items_center().children(|ui| {
        ui.spinner().size(13);
        ui.text(label).text_sm().text_color(t.muted_foreground);
    });
}

/// Renders `rows` compact skeleton placeholder rows for lists and cards while loading.
pub fn loading_skeleton_rows(ui: &mut Ui<'_>, rows: usize) {
    ui.column().w_fill().gap(8).children(|ui| {
        for i in 0..rows {
            ui.key(i, |ui| {
                ui.row().w_fill().gap(10).items_center().children(|ui| {
                    ui.skeleton().w(24).h(24).rounded_md();
                    ui.column().w_fill().gap(4).children(|ui| {
                        ui.skeleton().w(if i % 2 == 0 { 160 } else { 128 }).h(12);
                        ui.skeleton().w_fill().h(10);
                    });
                });
            });
        }
    });
}

/// Configuration for [`empty_state`].
#[derive(Debug, Clone, Copy)]
pub struct EmptyState<'a> {
    /// Headline describing what is empty.
    pub title: &'a str,
    /// Optional concise guidance text.
    pub description: Option<&'a str>,
    /// Optional icon shown in a framed neutral tile.
    pub icon: Option<IconName>,
    /// Optional primary action button label.
    pub action_label: Option<&'a str>,
    /// Optional secondary outline button label.
    pub secondary_action_label: Option<&'a str>,
}

impl<'a> EmptyState<'a> {
    /// Creates an empty-state descriptor.
    pub const fn new(title: &'a str) -> Self {
        Self {
            title,
            description: None,
            icon: None,
            action_label: None,
            secondary_action_label: None,
        }
    }

    /// Sets the guidance description.
    pub const fn description(mut self, description: &'a str) -> Self {
        self.description = Some(description);
        self
    }

    /// Sets the framed icon displayed above the title.
    pub const fn icon(mut self, icon: IconName) -> Self {
        self.icon = Some(icon);
        self
    }

    /// Sets the primary action button label.
    pub const fn action(mut self, label: &'a str) -> Self {
        self.action_label = Some(label);
        self
    }

    /// Sets the secondary outline action button label.
    pub const fn secondary_action(mut self, label: &'a str) -> Self {
        self.secondary_action_label = Some(label);
        self
    }
}

/// Interaction result of [`empty_state`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct EmptyOutcome {
    /// `true` if the primary action button was clicked.
    pub primary_clicked: bool,
    /// `true` if the secondary action button was clicked.
    pub secondary_clicked: bool,
}

/// Renders a crisp centered empty state with framed icon, title, optional guidance, and actions.
pub fn empty_state(ui: &mut Ui<'_>, spec: EmptyState<'_>) -> EmptyOutcome {
    let t = ui.theme();
    let pal = palette_of(&t);
    let container = Style::column()
        .w_fill()
        .py(28)
        .px(20)
        .gap(8)
        .center()
        .bg(pal.bg_surface)
        .border(1, pal.border)
        .rounded(radius::CARD);

    ui.container(container).children(|ui| {
        if let Some(icon) = spec.icon {
            let tile = Style::row()
                .size(38, 38)
                .center()
                .bg(pal.bg_muted)
                .border(1, pal.border)
                .rounded(radius::CONTROL);
            ui.container(tile).children(|ui| {
                ui.icon(icon).size(18).text_color(t.muted_foreground);
            });
        }
        ui.text(spec.title)
            .text_size(14)
            .font_semibold()
            .text_color(t.foreground);
        if let Some(description) = spec.description {
            ui.text(description)
                .text_sm()
                .text_color(t.muted_foreground);
        }
        let mut out = EmptyOutcome::default();
        if spec.action_label.is_some() || spec.secondary_action_label.is_some() {
            ui.row().pt(6).gap(8).items_center().children(|ui| {
                if let Some(secondary) = spec.secondary_action_label {
                    out.secondary_clicked = ui.button(secondary).outline().small().clicked();
                }
                if let Some(primary) = spec.action_label {
                    out.primary_clicked = ui.button(primary).primary().small().clicked();
                }
            });
        }
        out
    })
}

/// Normalizes a progress fraction to `0.0..=1.0` (`NaN` / non-finite values become `0.0`).
pub fn clamp_progress(fraction: Option<f64>) -> Option<f64> {
    fraction.map(|value| {
        if value.is_finite() {
            value.clamp(0.0, 1.0)
        } else {
            0.0
        }
    })
}

/// Renders a compact full-width progress bar (`None` for indeterminate activity).
pub fn progress_bar(ui: &mut Ui<'_>, fraction: Option<f64>) -> Response {
    ui.progress(clamp_progress(fraction)).w_fill().response()
}

/// Renders a labelled progress row with optional detail text, percentage readout (for determinate
/// progress), and full-width progress bar.
pub fn progress_row(
    ui: &mut Ui<'_>,
    label: impl Display,
    detail: Option<&str>,
    fraction: Option<f64>,
) -> Response {
    let t = ui.theme();
    let clamped = clamp_progress(fraction);
    ui.column().w_fill().gap(5).children(|ui| {
        ui.row()
            .w_fill()
            .gap(8)
            .items_center()
            .justify_between()
            .children(|ui| {
                ui.text(label)
                    .text_sm()
                    .font_medium()
                    .text_color(t.foreground)
                    .truncate();
                if let Some(f) = clamped {
                    ui.text(format_args!("{:.0}%", f * 100.0))
                        .text_sm()
                        .tabular_nums(true)
                        .text_color(t.muted_foreground);
                } else {
                    ui.text("Working…")
                        .text_sm()
                        .text_color(t.muted_foreground);
                }
            });
        let resp = progress_bar(ui, clamped);
        if let Some(detail) = detail {
            ui.text(detail)
                .text_sm()
                .text_color(t.muted_foreground)
                .truncate();
        }
        resp
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_clamps_bounds_and_non_finite() {
        assert_eq!(clamp_progress(None), None);
        assert_eq!(clamp_progress(Some(-0.4)), Some(0.0));
        assert_eq!(clamp_progress(Some(0.42)), Some(0.42));
        assert_eq!(clamp_progress(Some(1.8)), Some(1.0));
        assert_eq!(clamp_progress(Some(f64::NAN)), Some(0.0));
        assert_eq!(clamp_progress(Some(f64::INFINITY)), Some(0.0));
    }
}
