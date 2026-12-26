//! Neutral slate + cobalt accent design tokens matching MyPowerTools desktop themes.

use cpui::{BaseColor, Color, Theme};

/// Builds a high-contrast neutral slate theme with cobalt accent derived from `base`.
///
/// Preserves the host theme's light/dark polarity, text scale, font scale, and motion settings
/// (respecting low-power / reduced-motion configurations on macOS and Windows).
pub fn palette_theme(base: &Theme) -> Theme {
    let dark = base.is_dark();
    let themed = if dark {
        Theme::dark()
            .with_base_color(BaseColor::Slate)
            .with_accent(Color::hex(0x3b82f6))
    } else {
        Theme::light()
            .with_base_color(BaseColor::Slate)
            .with_accent(Color::hex(0x2563eb))
    };

    let (background, surface, muted, muted_foreground, border, border_strong, foreground) = if dark
    {
        (
            Color::hex(0x141518),
            Color::hex(0x1f2126),
            Color::hex(0x262930),
            Color::hex(0x9aa2b1),
            Color::hex(0x2c2f36),
            Color::hex(0x3f444f),
            Color::hex(0xf3f4f6),
        )
    } else {
        (
            Color::hex(0xf4f5f7),
            Color::hex(0xffffff),
            Color::hex(0xf1f3f6),
            Color::hex(0x4b5563),
            Color::hex(0xe2e5eb),
            Color::hex(0xcbd2dc),
            Color::hex(0x111827),
        )
    };

    let (secondary, secondary_fg, danger, warning, success, scrim, shadow) = if dark {
        (
            Color::hex(0x2d3139),
            Color::hex(0xf3f4f6),
            Color::hex(0xf87171),
            Color::hex(0xfbbf24),
            Color::hex(0x4ade80),
            Color::hex(0x000000).alpha(0.62),
            Color::hex(0x000000).alpha(0.42),
        )
    } else {
        (
            Color::hex(0xeaeef3),
            Color::hex(0x111827),
            Color::hex(0xdc2626),
            Color::hex(0xb45309),
            Color::hex(0x15803d),
            Color::hex(0x0f172a).alpha(0.28),
            Color::hex(0x0f172a).alpha(0.08),
        )
    };

    Theme {
        background,
        foreground,
        surface,
        muted,
        muted_foreground,
        border,
        border_strong,
        secondary,
        secondary_foreground: secondary_fg,
        danger,
        warning,
        success,
        scrim,
        shadow,
        radius_sm: base.radius_sm,
        radius: base.radius,
        radius_lg: base.radius_lg,
        control_height_sm: base.control_height_sm,
        control_height: base.control_height,
        control_height_lg: base.control_height_lg,
        row_height: base.row_height,
        spacing: base.spacing,
        font_size: base.font_size,
        font_size_sm: base.font_size_sm,
        font_size_heading: base.font_size_heading,
        font_size_title: base.font_size_title,
        text_scale: base.text_scale,
        motion: base.motion,
        motion_effects: base.motion_effects,
        ..themed
    }
}

/// Subtle selected-row background color matched to the cobalt accent and polarity.
pub fn selected_row_bg(theme: &Theme) -> Color {
    if theme.is_dark() {
        Color::hex(0x1e2b45)
    } else {
        Color::hex(0xeaf1fe)
    }
}

/// Subtle hover background for list rows.
pub fn hover_row_bg(theme: &Theme) -> Color {
    if theme.is_dark() {
        Color::hex(0x282c34)
    } else {
        Color::hex(0xf0f2f5)
    }
}

/// Subtle inset panel surface used for previews and code blocks.
pub fn inset_bg(theme: &Theme) -> Color {
    if theme.is_dark() {
        Color::hex(0x17191d)
    } else {
        Color::hex(0xf6f7f9)
    }
}

/// Border color for an active/selected row.
pub fn selected_row_border(theme: &Theme) -> Color {
    if theme.is_dark() {
        Color::hex(0x3b82f6).alpha(0.55)
    } else {
        Color::hex(0x2563eb).alpha(0.45)
    }
}
