//! Semantic status kinds, tones, compact badges, count pills, and status dots.

use std::fmt::Display;

use cpui::{Color, IconName, Rect, Response, Style, Ui};

use crate::tokens::{Palette, palette_of, radius};

/// Semantic lifecycle states adapted directly from `ui/design-tokens.json` (`state`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StatusKind {
    /// Healthy and active (`state.running = "success"`).
    Running,
    /// Running with reduced health or warnings (`state.degraded = "warning"`).
    Degraded,
    /// Failed or encountering errors (`state.error = "danger"`).
    Error,
    /// Cleanly stopped (`state.stopped = "neutral"`).
    Stopped,
    /// Explicitly disabled by user or policy (`state.disabled = "disabled"`).
    Disabled,
    /// Installed or present, pending configuration (`state.notConfigured = "info"`).
    NotConfigured,
    /// Transitioning or starting up (`state.starting = "progress"`).
    Starting,
}

impl StatusKind {
    /// All defined status variants in canonical order.
    pub const ALL: [StatusKind; 7] = [
        StatusKind::Running,
        StatusKind::Degraded,
        StatusKind::Error,
        StatusKind::Stopped,
        StatusKind::Disabled,
        StatusKind::NotConfigured,
        StatusKind::Starting,
    ];

    /// Short default human-readable label for the status.
    pub const fn label(self) -> &'static str {
        match self {
            StatusKind::Running => "Running",
            StatusKind::Degraded => "Degraded",
            StatusKind::Error => "Error",
            StatusKind::Stopped => "Stopped",
            StatusKind::Disabled => "Disabled",
            StatusKind::NotConfigured => "Not configured",
            StatusKind::Starting => "Starting",
        }
    }

    /// Maps the status state to its semantic visual tone.
    pub const fn tone(self) -> StatusTone {
        match self {
            StatusKind::Running => StatusTone::Success,
            StatusKind::Degraded => StatusTone::Warning,
            StatusKind::Error => StatusTone::Danger,
            StatusKind::Stopped => StatusTone::Neutral,
            StatusKind::Disabled => StatusTone::Disabled,
            StatusKind::NotConfigured => StatusTone::Info,
            StatusKind::Starting => StatusTone::Progress,
        }
    }

    /// Default icon representing this status.
    pub const fn icon(self) -> IconName {
        self.tone().icon()
    }

    /// Returns `true` when the status represents ongoing transitional activity.
    pub const fn is_busy(self) -> bool {
        matches!(self, StatusKind::Starting)
    }
}

/// Visual tone for badges, dots, and semantic accents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum StatusTone {
    /// Muted gray/blue neutral tone.
    #[default]
    Neutral,
    /// Informational blue tone.
    Info,
    /// Cobalt accent tone.
    Accent,
    /// Positive success tone.
    Success,
    /// Cautionary warning tone.
    Warning,
    /// Error / destructive tone.
    Danger,
    /// Muted disabled tone.
    Disabled,
    /// Active transitional progress tone.
    Progress,
}

impl StatusTone {
    /// Returns `(background, foreground, border)` colors tuned for strong contrast.
    pub fn colors(self, palette: &Palette) -> (Color, Color, Color) {
        match self {
            StatusTone::Neutral => (palette.neutral_bg, palette.neutral_fg, palette.border),
            StatusTone::Info => (
                palette.info_bg,
                palette.info_fg,
                palette.info.alpha(if palette.is_dark { 0.34 } else { 0.24 }),
            ),
            StatusTone::Accent | StatusTone::Progress => (
                palette.accent_soft,
                if palette.is_dark {
                    Color::hex(0x9ec0fa)
                } else {
                    palette.accent_active
                },
                palette
                    .accent
                    .alpha(if palette.is_dark { 0.36 } else { 0.24 }),
            ),
            StatusTone::Success => (
                palette.success_bg,
                palette.success_fg,
                palette
                    .success
                    .alpha(if palette.is_dark { 0.34 } else { 0.24 }),
            ),
            StatusTone::Warning => (
                palette.warning_bg,
                palette.warning_fg,
                palette
                    .warning
                    .alpha(if palette.is_dark { 0.34 } else { 0.26 }),
            ),
            StatusTone::Danger => (
                palette.danger_bg,
                palette.danger_fg,
                palette
                    .danger
                    .alpha(if palette.is_dark { 0.36 } else { 0.26 }),
            ),
            StatusTone::Disabled => (palette.bg_muted, palette.text_disabled, palette.border),
        }
    }

    /// Solid semantic dot/accent color.
    pub const fn accent(self, palette: &Palette) -> Color {
        match self {
            StatusTone::Neutral => palette.neutral,
            StatusTone::Info => palette.info,
            StatusTone::Accent | StatusTone::Progress => palette.accent,
            StatusTone::Success => palette.success,
            StatusTone::Warning => palette.warning,
            StatusTone::Danger => palette.danger,
            StatusTone::Disabled => palette.text_disabled,
        }
    }

    /// Default icon for this tone.
    pub const fn icon(self) -> IconName {
        match self {
            StatusTone::Neutral => IconName::Circle,
            StatusTone::Info => IconName::Info,
            StatusTone::Accent => IconName::Sparkle,
            StatusTone::Success => IconName::Success,
            StatusTone::Warning => IconName::Warning,
            StatusTone::Danger => IconName::Error,
            StatusTone::Disabled => IconName::Ban,
            StatusTone::Progress => IconName::Loader,
        }
    }
}

/// Renders a crisp status dot scaled to `size` logical pixels (clamped to >= 4 px).
pub fn status_dot(ui: &mut Ui<'_>, status: StatusKind, size: f32) -> Response {
    let t = ui.theme();
    let pal = palette_of(&t);
    let d = size.max(4.0);
    let color = status.tone().accent(&pal);
    ui.canvas(d, d).pointer_events_none().paint(|p| {
        p.rounded(Rect::new(0.0, 0.0, d, d), d / 2.0, color);
    })
}

/// Renders a compact bordered status badge using the status's default label.
pub fn status_badge(ui: &mut Ui<'_>, status: StatusKind) -> Response {
    status_badge_with_label(ui, status, status.label())
}

/// Renders a compact bordered status badge with a custom display label.
///
/// Transitional states (`StatusKind::Starting`) show an inline spinner; all others show a crisp
/// semantic dot for low visual noise in dense lists and headers.
pub fn status_badge_with_label(
    ui: &mut Ui<'_>,
    status: StatusKind,
    label: impl Display,
) -> Response {
    let t = ui.theme();
    let pal = palette_of(&t);
    let tone = status.tone();
    let (bg, fg, border) = tone.colors(&pal);
    let dot_color = tone.accent(&pal);
    let busy = status.is_busy();

    let style = Style::row()
        .px(7)
        .py(2)
        .gap(5)
        .items_center()
        .bg(bg)
        .border(1, border)
        .rounded(radius::PILL);

    let (_, resp) = ui.container(style).children_with_response(|ui| {
        if busy {
            ui.spinner().size(11);
        } else {
            ui.canvas(6, 6).pointer_events_none().paint(|p| {
                p.rounded(Rect::new(0.0, 0.0, 6.0, 6.0), 3.0, dot_color);
            });
        }
        ui.text(label).text_sm().font_medium().text_color(fg);
    });
    resp
}

/// Renders a compact tinted badge with an arbitrary semantic tone and optional leading icon.
pub fn tone_badge(
    ui: &mut Ui<'_>,
    label: impl Display,
    tone: StatusTone,
    icon: Option<IconName>,
) -> Response {
    let t = ui.theme();
    let pal = palette_of(&t);
    let (bg, fg, border) = tone.colors(&pal);
    let style = Style::row()
        .px(7)
        .py(2)
        .gap(4)
        .items_center()
        .bg(bg)
        .border(1, border)
        .rounded(radius::PILL);

    let (_, resp) = ui.container(style).children_with_response(|ui| {
        if let Some(icon) = icon {
            ui.icon(icon).size(12).text_color(fg);
        }
        ui.text(label).text_sm().font_medium().text_color(fg);
    });
    resp
}

/// Renders a tight tabular-numeral count pill suitable for sidebars, toolbars, and tabs.
pub fn count_pill(ui: &mut Ui<'_>, count: impl Display, active: bool) -> Response {
    let t = ui.theme();
    let pal = palette_of(&t);
    let (bg, fg) = if active {
        (
            pal.accent.alpha(if pal.is_dark { 0.24 } else { 0.14 }),
            if pal.is_dark {
                Color::hex(0xa8c7fb)
            } else {
                pal.accent_active
            },
        )
    } else {
        (pal.bg_muted, pal.text_secondary)
    };

    let style = Style::row()
        .min_w(18)
        .px(5)
        .py(1)
        .center()
        .bg(bg)
        .rounded(radius::PILL);

    let (_, resp) = ui.container(style).children_with_response(|ui| {
        ui.text(count)
            .text_size(11)
            .font_medium()
            .tabular_nums(true)
            .text_color(fg);
    });
    resp
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tokens::{contrast_ratio, palette};

    #[test]
    fn status_kind_mapping_matches_design_tokens() {
        assert_eq!(StatusKind::Running.tone(), StatusTone::Success);
        assert_eq!(StatusKind::Degraded.tone(), StatusTone::Warning);
        assert_eq!(StatusKind::Error.tone(), StatusTone::Danger);
        assert_eq!(StatusKind::Stopped.tone(), StatusTone::Neutral);
        assert_eq!(StatusKind::Disabled.tone(), StatusTone::Disabled);
        assert_eq!(StatusKind::NotConfigured.tone(), StatusTone::Info);
        assert_eq!(StatusKind::Starting.tone(), StatusTone::Progress);
        assert!(StatusKind::Starting.is_busy());
        assert!(!StatusKind::Running.is_busy());
    }

    #[test]
    fn all_status_badge_tones_are_readable_in_both_themes() {
        let tones = [
            StatusTone::Neutral,
            StatusTone::Info,
            StatusTone::Accent,
            StatusTone::Success,
            StatusTone::Warning,
            StatusTone::Danger,
            StatusTone::Progress,
        ];
        for dark in [false, true] {
            let p = palette(dark);
            for tone in tones {
                let (bg, fg, _) = tone.colors(&p);
                let ratio = contrast_ratio(fg, bg);
                assert!(
                    ratio >= 4.5,
                    "tone {tone:?} (dark={dark}) contrast too low: {ratio:.2}"
                );
            }
        }
    }
}
