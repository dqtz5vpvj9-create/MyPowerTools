//! Design tokens and theme construction adapted from `ui/design-tokens.json`.
//!
//! The aesthetic favors calm neutral gray/blue backgrounds, crisp 1 px hairline borders,
//! a restrained cobalt accent, strong text contrast (>= 4.5:1 WCAG AA), clear typography
//! hierarchy, and compact native desktop density in both light and dark appearances.

use cpui::{Color, MotionEffects, Theme};

/// Design token schema version mirrored from `ui/design-tokens.json`.
pub const TOKENS_VERSION: &str = "1.0";

/// Spacing scale in logical pixels (adapted from `ui/design-tokens.json`).
pub mod spacing {
    /// 0 px.
    pub const S0: f32 = 0.0;
    /// 4 px.
    pub const S1: f32 = 4.0;
    /// 8 px.
    pub const S2: f32 = 8.0;
    /// 12 px.
    pub const S3: f32 = 12.0;
    /// 16 px.
    pub const S4: f32 = 16.0;
    /// 20 px.
    pub const S5: f32 = 20.0;
    /// 24 px.
    pub const S6: f32 = 24.0;
    /// 32 px.
    pub const S8: f32 = 32.0;
    /// 40 px.
    pub const S10: f32 = 40.0;
    /// 48 px.
    pub const S12: f32 = 48.0;
    /// Native CPUI base unit applied to `cpui::Theme::spacing`.
    pub const UNIT: f32 = 8.0;
}

/// Corner radius scale in logical pixels (adapted from `ui/design-tokens.json`).
pub mod radius {
    /// Small tags, inline code spans, and row highlights.
    pub const SM: f32 = 4.0;
    /// Buttons, inputs, and standard controls (`radius.control`).
    pub const CONTROL: f32 = 6.0;
    /// Cards and grouped sections (`radius.card`).
    pub const CARD: f32 = 10.0;
    /// Floating panels and popovers (`radius.panel`).
    pub const PANEL: f32 = 16.0;
    /// Top-level window chrome (`radius.window`).
    pub const WINDOW: f32 = 18.0;
    /// Fully rounded pill corners.
    pub const PILL: f32 = 9999.0;
}

/// Typography scale and weights (adapted from `ui/design-tokens.json`).
pub mod typography {
    /// Large hero display size (`typography.display.size`).
    pub const DISPLAY: f32 = 28.0;
    /// Page title size (aligned with CPUI native title scale).
    pub const TITLE: f32 = 24.0;
    /// Section / tool heading size (aligned with CPUI native heading scale).
    pub const SUBTITLE: f32 = 18.0;
    /// Native desktop body text size.
    pub const BODY: f32 = 14.0;
    /// Relaxed reading body text size (`typography.body.size`).
    pub const BODY_RELAXED: f32 = 15.0;
    /// Captions, metadata, badges, and helper copy (`typography.caption.size`).
    pub const CAPTION: f32 = 12.0;
    /// Monospace code size (`typography.code.size`).
    pub const CODE: f32 = 13.0;
    /// Secondary section labels and counters.
    pub const MICRO: f32 = 12.0;

    /// Regular font weight.
    pub const WEIGHT_NORMAL: u16 = 400;
    /// Medium font weight.
    pub const WEIGHT_MEDIUM: u16 = 500;
    /// Semibold font weight.
    pub const WEIGHT_SEMIBOLD: u16 = 600;
    /// Bold font weight.
    pub const WEIGHT_BOLD: u16 = 700;
}

/// Motion timings adapted from `ui/design-tokens.json`.
pub mod motion {
    /// Snappy micro-interaction duration in milliseconds (`motion.fast`).
    pub const FAST_MS: u32 = 100;
    /// Standard transition duration in milliseconds (`motion.normal`).
    pub const NORMAL_MS: u32 = 180;
    /// Slower layout transition duration in milliseconds (`motion.slow`).
    pub const SLOW_MS: u32 = 250;

    /// Snappy micro-interaction duration in seconds.
    pub const FAST_S: f32 = 0.10;
    /// Standard transition duration in seconds.
    pub const NORMAL_S: f32 = 0.18;
    /// Slower layout transition duration in seconds.
    pub const SLOW_S: f32 = 0.25;
}

/// Layout constants adapted from `ui/design-tokens.json` with compact desktop sizing.
pub mod layout {
    /// Minimum width of a dashboard card (`layout.dashboardCardMinWidth`).
    pub const DASHBOARD_CARD_MIN_WIDTH: f32 = 320.0;
    /// Maximum width of a dashboard card (`layout.dashboardCardMaxWidth`).
    pub const DASHBOARD_CARD_MAX_WIDTH: f32 = 420.0;
    /// Maximum main content width (`layout.contentMaxWidth`).
    pub const CONTENT_MAX_WIDTH: f32 = 1360.0;
    /// Width of a secondary detail pane (`layout.rightPanelWidth`).
    pub const RIGHT_PANEL_WIDTH: f32 = 360.0;
    /// Recommended navigation sidebar width.
    pub const SIDEBAR_WIDTH: f32 = 228.0;
    /// Small control height for compact icon buttons and secondary toolbar actions.
    pub const CONTROL_HEIGHT_SM: f32 = 24.0;
    /// Native CPUI default control height.
    pub const CONTROL_HEIGHT: f32 = 32.0;
    /// Native CPUI large control height.
    pub const CONTROL_HEIGHT_LG: f32 = 40.0;
    /// Native CPUI row height for sidebar items and list rows.
    pub const ROW_HEIGHT: f32 = 28.0;
}

/// Extended color palette matching `ui/design-tokens.json` roles for light and dark modes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Palette {
    /// Whether this palette represents a dark appearance.
    pub is_dark: bool,
    /// Outer window canvas (`color.bg.app`).
    pub bg_app: Color,
    /// Primary raised surface (`color.bg.surface`).
    pub bg_surface: Color,
    /// Card surface (`color.bg.card`).
    pub bg_card: Color,
    /// Hovered card surface (`color.bg.cardHover`).
    pub bg_card_hover: Color,
    /// Subtle fill for quiet groups, headers, and hover states.
    pub bg_muted: Color,
    /// Primary body text (`color.text.primary`).
    pub text_primary: Color,
    /// Secondary descriptive text (`color.text.secondary`).
    pub text_secondary: Color,
    /// Disabled text (`color.text.disabled`).
    pub text_disabled: Color,
    /// Standard hairline border (`color.border.default`).
    pub border: Color,
    /// Stronger border for hovered/focused chrome.
    pub border_strong: Color,
    /// Restrained cobalt accent (`color.accent.default`).
    pub accent: Color,
    /// Hovered cobalt accent.
    pub accent_hover: Color,
    /// Pressed cobalt accent.
    pub accent_active: Color,
    /// Subtle cobalt tint for active rows and highlights.
    pub accent_soft: Color,
    /// Foreground color rendered on solid `accent`.
    pub accent_foreground: Color,
    /// Navigation sidebar background.
    pub sidebar_bg: Color,
    /// Sidebar hover row background.
    pub sidebar_hover_bg: Color,
    /// Sidebar active row background.
    pub sidebar_active_bg: Color,
    /// Informational accent (`color.status.info`).
    pub info: Color,
    /// Informational tinted background (`color.status.infoBackground`).
    pub info_bg: Color,
    /// High-contrast text on `info_bg`.
    pub info_fg: Color,
    /// Success / running accent (`color.status.running`).
    pub success: Color,
    /// Success tinted background (`color.status.successBackground`).
    pub success_bg: Color,
    /// High-contrast text on `success_bg`.
    pub success_fg: Color,
    /// Warning / degraded accent (`color.status.degraded`).
    pub warning: Color,
    /// Warning tinted background (`color.status.warningBackground`).
    pub warning_bg: Color,
    /// High-contrast text on `warning_bg`.
    pub warning_fg: Color,
    /// Danger / error accent (`color.status.error`).
    pub danger: Color,
    /// Danger tinted background (`color.status.dangerBackground`).
    pub danger_bg: Color,
    /// High-contrast text on `danger_bg`.
    pub danger_fg: Color,
    /// Neutral status accent (`color.status.neutral`).
    pub neutral: Color,
    /// Neutral badge / row background.
    pub neutral_bg: Color,
    /// High-contrast text on `neutral_bg`.
    pub neutral_fg: Color,
    /// Code block background.
    pub code_bg: Color,
    /// Code block hairline border.
    pub code_border: Color,
    /// Code block text color.
    pub code_fg: Color,
    /// Markdown table header background.
    pub table_header_bg: Color,
    /// Markdown table alternating row background.
    pub table_stripe_bg: Color,
    /// Markdown table hovered row background.
    pub table_row_hover_bg: Color,
}

fn light_palette() -> Palette {
    Palette {
        is_dark: false,
        bg_app: Color::hex(0xf4f6f9),
        bg_surface: Color::hex(0xffffff),
        bg_card: Color::hex(0xffffff),
        bg_card_hover: Color::hex(0xf8fafc),
        bg_muted: Color::hex(0xebf0f5),
        text_primary: Color::hex(0x111827),
        text_secondary: Color::hex(0x526071),
        text_disabled: Color::hex(0x6e7b8c),
        border: Color::hex(0xd8dfe8),
        border_strong: Color::hex(0xb7c2d0),
        accent: Color::hex(0x2356b5),
        accent_hover: Color::hex(0x1c4696),
        accent_active: Color::hex(0x16387a),
        accent_soft: Color::hex(0xe8effb),
        accent_foreground: Color::hex(0xffffff),
        sidebar_bg: Color::hex(0xedf1f6),
        sidebar_hover_bg: Color::hex(0xe3e9f2),
        sidebar_active_bg: Color::hex(0xdce6f7),
        info: Color::hex(0x1d5ca8),
        info_bg: Color::hex(0xe9f1fc),
        info_fg: Color::hex(0x16447d),
        success: Color::hex(0x167c47),
        success_bg: Color::hex(0xe6f4ec),
        success_fg: Color::hex(0x115e35),
        warning: Color::hex(0xa34b07),
        warning_bg: Color::hex(0xfef3e2),
        warning_fg: Color::hex(0x7c3804),
        danger: Color::hex(0xb91c1c),
        danger_bg: Color::hex(0xfdecec),
        danger_fg: Color::hex(0x8e1919),
        neutral: Color::hex(0x526071),
        neutral_bg: Color::hex(0xeaeff5),
        neutral_fg: Color::hex(0x2d3848),
        code_bg: Color::hex(0xf1f4f8),
        code_border: Color::hex(0xd5dde7),
        code_fg: Color::hex(0x182230),
        table_header_bg: Color::hex(0xedf1f6),
        table_stripe_bg: Color::hex(0xf7f9fc),
        table_row_hover_bg: Color::hex(0xeaf0f7),
    }
}

fn dark_palette() -> Palette {
    Palette {
        is_dark: true,
        bg_app: Color::hex(0x10141b),
        bg_surface: Color::hex(0x161c25),
        bg_card: Color::hex(0x161c25),
        bg_card_hover: Color::hex(0x1c2431),
        bg_muted: Color::hex(0x1e2633),
        text_primary: Color::hex(0xe6ecf5),
        text_secondary: Color::hex(0x94a3b8),
        text_disabled: Color::hex(0x6b7a90),
        border: Color::hex(0x293342),
        border_strong: Color::hex(0x3e4c61),
        accent: Color::hex(0x6798f5),
        accent_hover: Color::hex(0x80aaf7),
        accent_active: Color::hex(0x4b7ce0),
        accent_soft: Color::hex(0x1b2a44),
        accent_foreground: Color::hex(0x0b1220),
        sidebar_bg: Color::hex(0x131822),
        sidebar_hover_bg: Color::hex(0x1b2330),
        sidebar_active_bg: Color::hex(0x1f2f4a),
        info: Color::hex(0x6ca9f0),
        info_bg: Color::hex(0x152538),
        info_fg: Color::hex(0x9ec8f8),
        success: Color::hex(0x34c37a),
        success_bg: Color::hex(0x122920),
        success_fg: Color::hex(0x7be0ad),
        warning: Color::hex(0xe6a23c),
        warning_bg: Color::hex(0x2e2313),
        warning_fg: Color::hex(0xf4c474),
        danger: Color::hex(0xf06464),
        danger_bg: Color::hex(0x331b1e),
        danger_fg: Color::hex(0xf99f9f),
        neutral: Color::hex(0x94a3b8),
        neutral_bg: Color::hex(0x222b38),
        neutral_fg: Color::hex(0xd3dce8),
        code_bg: Color::hex(0x0f141c),
        code_border: Color::hex(0x273242),
        code_fg: Color::hex(0xdce5f2),
        table_header_bg: Color::hex(0x1b222e),
        table_stripe_bg: Color::hex(0x141a23),
        table_row_hover_bg: Color::hex(0x1f2836),
    }
}

/// Returns the extended MyPowerTools color palette for light (`dark = false`) or dark mode.
pub fn palette(dark: bool) -> Palette {
    if dark {
        dark_palette()
    } else {
        light_palette()
    }
}

/// Returns the matching extended palette for an active [`cpui::Theme`].
pub fn palette_of(theme: &Theme) -> Palette {
    palette(theme.is_dark())
}

/// Builds the MyPowerTools CPUI theme with compact desktop density, neutral gray/blue surfaces,
/// hairline borders, and a restrained cobalt accent.
pub fn theme(dark: bool) -> Theme {
    let p = palette(dark);
    if dark {
        Theme {
            background: p.bg_app,
            foreground: p.text_primary,
            surface: p.bg_surface,
            muted: p.bg_muted,
            muted_foreground: p.text_secondary,
            border: p.border,
            border_strong: p.border_strong,
            accent: p.accent,
            accent_hover: p.accent_hover,
            accent_active: p.accent_active,
            accent_foreground: p.accent_foreground,
            switch_thumb_off: Color::hex(0xd4dce8),
            secondary: Color::hex(0x253041),
            secondary_foreground: p.text_primary,
            danger: p.danger,
            danger_hover: Color::hex(0xf47c7c),
            danger_active: Color::hex(0xdc4848),
            danger_foreground: Color::hex(0x1e0606),
            success: p.success,
            success_foreground: Color::hex(0x062415),
            warning: p.warning,
            warning_foreground: Color::hex(0x2b1803),
            ring: p.accent.alpha(0.42),
            shadow: Color::hex(0x000000).alpha(0.38),
            scrim: Color::hex(0x06090f).alpha(0.62),
            tooltip: Color::hex(0xe6ecf5),
            tooltip_foreground: Color::hex(0x10141b),
            selection: p.accent.alpha(0.34),
            ..shared_metrics()
        }
    } else {
        Theme {
            background: p.bg_app,
            foreground: p.text_primary,
            surface: p.bg_surface,
            muted: p.bg_muted,
            muted_foreground: p.text_secondary,
            border: p.border,
            border_strong: p.border_strong,
            accent: p.accent,
            accent_hover: p.accent_hover,
            accent_active: p.accent_active,
            accent_foreground: p.accent_foreground,
            switch_thumb_off: Color::hex(0xffffff),
            secondary: Color::hex(0xe4eaf2),
            secondary_foreground: Color::hex(0x16202e),
            danger: p.danger,
            danger_hover: Color::hex(0x991b1b),
            danger_active: Color::hex(0x7f1d1d),
            danger_foreground: Color::hex(0xffffff),
            success: p.success,
            success_foreground: Color::hex(0xffffff),
            warning: p.warning,
            warning_foreground: Color::hex(0xffffff),
            ring: p.accent.alpha(0.30),
            shadow: Color::hex(0x0f172a).alpha(0.06),
            scrim: Color::hex(0x0f172a).alpha(0.36),
            tooltip: Color::hex(0x18212f),
            tooltip_foreground: Color::hex(0xf4f7fb),
            selection: p.accent.alpha(0.20),
            ..shared_metrics()
        }
    }
}

fn shared_metrics() -> Theme {
    Theme {
        font_size: typography::BODY,
        font_size_sm: typography::CAPTION,
        font_size_heading: typography::SUBTITLE,
        font_size_title: typography::TITLE,
        text_scale: 1.0,
        radius_sm: radius::SM,
        radius: radius::CONTROL,
        radius_lg: radius::CARD,
        control_height_sm: layout::CONTROL_HEIGHT_SM,
        control_height: layout::CONTROL_HEIGHT,
        control_height_lg: layout::CONTROL_HEIGHT_LG,
        row_height: layout::ROW_HEIGHT,
        spacing: spacing::UNIT,
        motion: motion::FAST_S,
        motion_effects: MotionEffects::all(),
        disabled_opacity: 0.52,
        ..Theme::light()
    }
}

/// Computes WCAG 2.x relative luminance (0.0 to 1.0) for an sRGB [`Color`].
pub fn relative_luminance(c: Color) -> f32 {
    let to_linear = |v: f32| {
        let v = v.clamp(0.0, 1.0);
        if v <= 0.04045 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * to_linear(c.r) + 0.7152 * to_linear(c.g) + 0.0722 * to_linear(c.b)
}

/// Computes the WCAG contrast ratio (1.0 to 21.0) between two opaque colors.
pub fn contrast_ratio(a: Color, b: Color) -> f32 {
    let la = relative_luminance(a);
    let lb = relative_luminance(b);
    (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
}

/// Blends `preferred` toward `fallback` until it achieves at least 4.5:1 contrast on `background`.
pub fn readable_on(preferred: Color, background: Color, fallback: Color) -> Color {
    (0..=10)
        .map(|step| preferred.mix(fallback, step as f32 / 10.0))
        .find(|&candidate| contrast_ratio(candidate, background) >= 4.5)
        .unwrap_or(fallback)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_aa(fg: Color, bg: Color, label: &str) {
        let ratio = contrast_ratio(fg, bg);
        assert!(
            ratio >= 4.5,
            "contrast below WCAG AA (4.5:1) for {label}: {ratio:.2}"
        );
    }

    #[test]
    fn light_and_dark_themes_report_correct_appearance() {
        let light = theme(false);
        let dark = theme(true);
        assert!(!light.is_dark());
        assert!(dark.is_dark());
        assert_eq!(light.radius, radius::CONTROL);
        assert_eq!(light.radius_lg, radius::CARD);
        assert_eq!(light.font_size, typography::BODY);
        assert_eq!(light.font_size_sm, typography::CAPTION);
        assert_eq!(light.font_size_heading, typography::SUBTITLE);
        assert_eq!(light.font_size_title, typography::TITLE);
        assert_eq!(light.control_height, layout::CONTROL_HEIGHT);
        assert_eq!(light.row_height, layout::ROW_HEIGHT);
        assert_eq!(light.spacing, spacing::UNIT);
        assert_eq!(dark.spacing, spacing::UNIT);
    }

    #[test]
    fn all_theme_and_palette_pairs_meet_wcag_aa_contrast() {
        for dark in [false, true] {
            let mode = if dark { "dark" } else { "light" };
            let t = theme(dark);
            let p = palette(dark);

            for (name, bg) in [
                ("background", t.background),
                ("surface", t.surface),
                ("muted", t.muted),
                ("card_hover", p.bg_card_hover),
                ("sidebar_bg", p.sidebar_bg),
                ("sidebar_active_bg", p.sidebar_active_bg),
                ("table_header_bg", p.table_header_bg),
                ("table_stripe_bg", p.table_stripe_bg),
            ] {
                assert_aa(t.foreground, bg, &format!("{mode} foreground on {name}"));
                assert_aa(
                    t.muted_foreground,
                    bg,
                    &format!("{mode} muted_foreground on {name}"),
                );
            }

            assert_aa(t.accent_foreground, t.accent, &format!("{mode} accent"));
            assert_aa(
                t.accent_foreground,
                t.accent_hover,
                &format!("{mode} accent_hover"),
            );
            assert_aa(
                t.accent_foreground,
                t.accent_active,
                &format!("{mode} accent_active"),
            );
            assert_aa(
                t.accent,
                t.surface,
                &format!("{mode} accent link on surface"),
            );
            assert_aa(
                t.accent,
                t.background,
                &format!("{mode} accent link on background"),
            );
            assert_aa(t.accent, p.bg_muted, &format!("{mode} accent link on muted"));
            assert_aa(
                t.secondary_foreground,
                t.secondary,
                &format!("{mode} secondary"),
            );
            assert_aa(t.danger_foreground, t.danger, &format!("{mode} danger"));
            assert_aa(t.success_foreground, t.success, &format!("{mode} success"));
            assert_aa(t.warning_foreground, t.warning, &format!("{mode} warning"));
            assert_aa(t.tooltip_foreground, t.tooltip, &format!("{mode} tooltip"));

            assert_aa(p.info_fg, p.info_bg, &format!("{mode} info tint"));
            assert_aa(p.success_fg, p.success_bg, &format!("{mode} success tint"));
            assert_aa(p.warning_fg, p.warning_bg, &format!("{mode} warning tint"));
            assert_aa(p.danger_fg, p.danger_bg, &format!("{mode} danger tint"));
            assert_aa(p.neutral_fg, p.neutral_bg, &format!("{mode} neutral tint"));
            assert_aa(p.code_fg, p.code_bg, &format!("{mode} code block"));
            assert_aa(
                t.accent,
                p.code_bg,
                &format!("{mode} accent link on code_bg"),
            );
            assert_aa(
                p.text_primary,
                p.accent_soft,
                &format!("{mode} text on accent_soft"),
            );
        }
    }

    #[test]
    fn readable_on_improves_low_contrast_text() {
        let bg = Color::hex(0xffffff);
        let faint = Color::hex(0xd0d5dd);
        let fallback = Color::hex(0x111827);
        assert!(contrast_ratio(faint, bg) < 4.5);
        let adjusted = readable_on(faint, bg, fallback);
        assert!(contrast_ratio(adjusted, bg) >= 4.5);
    }
}
