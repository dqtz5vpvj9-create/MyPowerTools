use cpui::{BaseColor, Color, Theme};

/// Semantic color tokens derived from the host's resolved light/dark theme.
///
/// Quiet slate surfaces pair with crisp hairline borders and cobalt accents.
#[derive(Debug, Clone, Copy)]
pub(crate) struct WorkspacePalette {
    pub(crate) theme: Theme,
    pub(crate) is_dark: bool,
    /// Recessed chrome background for the left sidebar and bottom status bar.
    pub(crate) rail_bg: Color,
    /// Flat top header background separated by a single bottom hairline.
    pub(crate) header_bg: Color,
    /// High-contrast cobalt used for text links, icons, and active indicators.
    pub(crate) cobalt_ink: Color,
    /// Soft cobalt tint used behind active navigation items and subtle chips.
    pub(crate) cobalt_soft: Color,
    /// Subtle row/card hover surface that avoids jarring contrast jumps.
    pub(crate) subtle_hover: Color,
    /// Tinted surface for warning/attention affordances.
    pub(crate) warning_soft: Color,
    /// Tinted surface for error/unavailable affordances.
    pub(crate) danger_soft: Color,
    /// Tinted surface for healthy/connected affordances.
    pub(crate) success_soft: Color,
    /// Active star/favorite indicator color.
    pub(crate) star_active: Color,
}

impl WorkspacePalette {
    /// Theme override for native `ui.sidebar_item` preserving slate-and-cobalt chrome.
    pub(crate) fn sidebar_theme(&self, selected: bool) -> Theme {
        let mut theme = self.theme;
        theme.muted = if selected {
            if self.is_dark {Color::hex(0x1c3459)} else {Color::hex(0xdbe8ff)}
        } else if self.is_dark {
            self.theme.foreground.alpha(0.08)
        } else {
            self.theme.foreground.alpha(0.07)
        };
        if selected {
            theme.foreground = self.cobalt_ink;
            theme.muted_foreground = self.cobalt_ink;
        }
        theme
    }

    /// Theme override for native `ui.toggle` filter chips.
    pub(crate) fn chip_theme(&self, active: bool) -> Theme {
        let mut theme = self.theme;
        theme.secondary = self.cobalt_soft;
        if active {
            theme.foreground = self.cobalt_ink;
            theme.muted_foreground = self.cobalt_ink;
            theme.border_strong = self.cobalt_ink.alpha(0.45);
        } else {
            theme.muted = self.subtle_hover;
            theme.border_strong = self.theme.border;
        }
        theme
    }

    /// Theme override for native `ui.toggle` favorite star button.
    pub(crate) fn star_theme(&self, favorite: bool) -> Theme {
        let mut theme = self.theme;
        theme.secondary = self
            .star_active
            .alpha(if self.is_dark { 0.16 } else { 0.12 });
        if favorite {
            theme.foreground = self.star_active;
            theme.muted_foreground = self.star_active;
        }
        theme
    }

    /// Theme override for native `ui.toggle` quick-action pin button.
    pub(crate) fn pin_theme(&self, pinned: bool) -> Theme {
        let mut theme = self.theme;
        theme.secondary = self.cobalt_soft;
        if pinned {
            theme.foreground = self.cobalt_ink;
            theme.muted_foreground = self.cobalt_ink;
        }
        theme
    }
}

/// Returns the light slate-and-cobalt theme for MyPowerTools desktop shell.
pub fn light_theme() -> Theme {
    let base = Theme::light().with_base_color(BaseColor::Slate);
    Theme {
        background: Color::hex(0xf5f7fa),
        foreground: Color::hex(0x0f172a),
        surface: Color::hex(0xffffff),
        muted: Color::hex(0xebeff5),
        muted_foreground: Color::hex(0x55657d),
        border: Color::hex(0xdce3ec),
        border_strong: Color::hex(0xc1ccdb),
        accent: Color::hex(0x2563eb),
        accent_hover: Color::hex(0x1d4ed8),
        accent_active: Color::hex(0x1e40af),
        accent_foreground: Color::hex(0xffffff),
        secondary: Color::hex(0xe5ebf3),
        secondary_foreground: Color::hex(0x0f172a),
        danger: Color::hex(0xdc2626),
        danger_hover: Color::hex(0xb91c1c),
        danger_active: Color::hex(0x991b1b),
        danger_foreground: Color::hex(0xffffff),
        success: Color::hex(0x16a34a),
        success_foreground: Color::hex(0x052e16),
        warning: Color::hex(0xd97706),
        warning_foreground: Color::hex(0x451a03),
        ring: Color::hex(0x2563eb).alpha(0.30),
        shadow: Color::hex(0x0f172a).alpha(0.05),
        scrim: Color::hex(0x0f172a).alpha(0.32),
        tooltip: Color::hex(0x0f172a),
        tooltip_foreground: Color::hex(0xf8fafc),
        selection: Color::hex(0x2563eb).alpha(0.18),
        font_size_heading: base.font_size + 3.0,
        font_size_title: base.font_size + 6.0,
        radius_sm: 4.0,
        radius: 6.0,
        radius_lg: 8.0,
        control_height_sm: 24.0,
        control_height: 30.0,
        control_height_lg: 36.0,
        row_height: 28.0,
        spacing: 6.0,
        motion: 0.0,
        ..base
    }
}

/// Returns the dark slate-and-cobalt theme for MyPowerTools desktop shell.
pub fn dark_theme() -> Theme {
    let base = Theme::dark().with_base_color(BaseColor::Slate);
    Theme {
        background: Color::hex(0x0e1420),
        foreground: Color::hex(0xe6ecf5),
        surface: Color::hex(0x141c2b),
        muted: Color::hex(0x1c2638),
        muted_foreground: Color::hex(0x8fa2bc),
        border: Color::hex(0x233044),
        border_strong: Color::hex(0x344662),
        // Cobalt 600 preserves crisp white button text (>= 5.1:1 contrast).
        accent: Color::hex(0x2563eb),
        accent_hover: Color::hex(0x3b82f6),
        accent_active: Color::hex(0x1d4ed8),
        accent_foreground: Color::hex(0xffffff),
        secondary: Color::hex(0x1f2b3f),
        secondary_foreground: Color::hex(0xe6ecf5),
        danger: Color::hex(0xef4444),
        danger_hover: Color::hex(0xf26363),
        danger_active: Color::hex(0xdc2626),
        danger_foreground: Color::hex(0xffffff),
        success: Color::hex(0x22c55e),
        success_foreground: Color::hex(0x052e16),
        warning: Color::hex(0xf59e0b),
        warning_foreground: Color::hex(0x451a03),
        ring: Color::hex(0x3b82f6).alpha(0.42),
        shadow: Color::hex(0x000000).alpha(0.28),
        scrim: Color::hex(0x000000).alpha(0.56),
        tooltip: Color::hex(0xe6ecf5),
        tooltip_foreground: Color::hex(0x0f172a),
        selection: Color::hex(0x3b82f6).alpha(0.32),
        font_size_heading: base.font_size + 3.0,
        font_size_title: base.font_size + 6.0,
        radius_sm: 4.0,
        radius: 6.0,
        radius_lg: 8.0,
        control_height_sm: 24.0,
        control_height: 30.0,
        control_height_lg: 36.0,
        row_height: 28.0,
        spacing: 6.0,
        motion: 0.0,
        ..base
    }
}

/// Builds the full palette respecting the host's dark/light appearance, text scale, and motion.
pub(crate) fn palette_for(host_theme: &Theme) -> WorkspacePalette {
    let is_dark = host_theme.is_dark();
    let mut theme = if is_dark { dark_theme() } else { light_theme() };
    theme.motion = host_theme.motion;
    theme.motion_effects = host_theme.motion_effects;
    if host_theme.text_scale.is_finite() && host_theme.text_scale != 1.0 {
        theme = theme.with_text_scale(host_theme.text_scale);
    }

    if is_dark {
        WorkspacePalette {
            theme,
            is_dark: true,
            rail_bg: Color::hex(0x0b101a),
            header_bg: Color::hex(0x111826),
            cobalt_ink: Color::hex(0x60a5fa),
            cobalt_soft: Color::hex(0x3b82f6).alpha(0.16),
            subtle_hover: Color::hex(0x1a2436),
            warning_soft: Color::hex(0xf59e0b).alpha(0.14),
            danger_soft: Color::hex(0xef4444).alpha(0.14),
            success_soft: Color::hex(0x22c55e).alpha(0.14),
            star_active: Color::hex(0xfbbf24),
        }
    } else {
        WorkspacePalette {
            theme,
            is_dark: false,
            rail_bg: Color::hex(0xedf1f6),
            header_bg: Color::hex(0xffffff),
            cobalt_ink: Color::hex(0x1d4ed8),
            cobalt_soft: Color::hex(0x2563eb).alpha(0.10),
            subtle_hover: Color::hex(0xf0f4f9),
            warning_soft: Color::hex(0xd97706).alpha(0.11),
            danger_soft: Color::hex(0xdc2626).alpha(0.10),
            success_soft: Color::hex(0x16a34a).alpha(0.10),
            star_active: Color::hex(0xd97706),
        }
    }
}
