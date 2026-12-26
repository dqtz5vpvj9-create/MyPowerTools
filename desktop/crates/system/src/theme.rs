//! High-contrast neutral slate palette with cobalt accent for light and dark appearances.

use cpui::{BaseColor, Color, Theme};

/// Cobalt accent tuned for WCAG AA contrast on light surfaces.
const COBALT_LIGHT: u32 = 0x2563eb;
/// Cobalt accent tuned for WCAG AA contrast on dark slate surfaces.
const COBALT_DARK: u32 = 0x3b82f6;
/// Slightly darker slate muted text so labels maintain >= 4.5:1 contrast over muted fills.
const SLATE_MUTED_TEXT_LIGHT: u32 = 0x526074;

/// Resolves whether the page should render in dark appearance from the snapshot theme preference
/// and the host window's current theme.
pub(crate) fn is_dark_mode(base: &Theme, theme_pref: &str) -> bool {
    match theme_pref.trim().to_ascii_lowercase().as_str() {
        "dark" => true,
        "light" => false,
        _ => base.is_dark(),
    }
}

/// Builds a compact, high-contrast neutral slate theme with cobalt accent while preserving the
/// host theme's motion preferences (important for macOS low-power mode) and text scale.
pub(crate) fn page_theme(base: Theme, theme_pref: &str) -> Theme {
    let dark = is_dark_mode(&base, theme_pref);
    let template = if dark { Theme::dark() } else { Theme::light() };
    let accent = Color::hex(if dark { COBALT_DARK } else { COBALT_LIGHT });
    let mut themed = template
        .with_base_color(BaseColor::Slate)
        .with_accent(accent)
        .compact();

    if !dark {
        themed.muted_foreground = Color::hex(SLATE_MUTED_TEXT_LIGHT);
        themed.ring = accent.alpha(0.28);
        themed.selection = accent.alpha(0.2);
    } else {
        themed.ring = accent.alpha(0.42);
        themed.selection = accent.alpha(0.36);
    }

    // Preserve host preferences so low-power motion settings and accessibility text scaling apply.
    themed.motion = base.motion;
    themed.motion_effects = base.motion_effects;
    themed.with_text_scale(base.text_scale)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_theme_preference_overrides_host_appearance() {
        let dark = page_theme(Theme::light(), "dark");
        let light = page_theme(Theme::dark(), "light");
        assert!(dark.is_dark());
        assert!(!light.is_dark());
        assert_eq!(dark.accent, Color::hex(COBALT_DARK));
        assert_eq!(light.accent, Color::hex(COBALT_LIGHT));
    }

    #[test]
    fn system_theme_follows_host_and_preserves_motion_off() {
        let host = Theme::dark().with_motion_effects(cpui::MotionEffects::all());
        let host_static = Theme { motion: 0.0, ..host };
        let resolved = page_theme(host_static, "system");
        assert!(resolved.is_dark());
        assert_eq!(resolved.motion, 0.0);
        assert_eq!(resolved.background, Color::hex(0x0f172a));
    }
}
