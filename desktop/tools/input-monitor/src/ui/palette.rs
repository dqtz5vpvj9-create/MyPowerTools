//! Color tokens matching DashboardPalette.cs and the low-luminance rest overlay.

use cpui::Color;

pub const HEAT_EMPTY: u32 = 0xE9EBEF;
pub const HEAT_LOW: u32 = 0xDCE9FF;
pub const HEAT_HIGH: u32 = 0x5E5CE6;
pub const ACCENT_BLUE: u32 = 0x0A85FF;
pub const ACCENT_INDIGO: u32 = 0x5E5CE6;
pub const ACCENT_GREEN: u32 = 0x29C24F;
pub const ACCENT_ORANGE: u32 = 0xFF9E0A;
pub const SOCIAL_RED: u32 = 0xFF453A;
pub const MEDIA_PURPLE: u32 = 0xB051DE;
pub const NEUTRAL_GRAY: u32 = 0xB3B3B3;

// Low-luminance rest overlay palette (converted from Win32 COLORREF 0x00BBGGRR).
pub const OVERLAY_BG: u32 = 0x161616;
pub const OVERLAY_ICON_BG: u32 = 0xB08048;
pub const OVERLAY_TITLE: u32 = 0xE6E6E6;
pub const OVERLAY_TIME: u32 = 0xF5F5F5;
pub const OVERLAY_SUBTITLE: u32 = 0x9E9E9E;
pub const OVERLAY_BTN_FILL: u32 = 0x262626;
pub const OVERLAY_BTN_BORDER: u32 = 0x454545;
pub const OVERLAY_BTN_TEXT: u32 = 0xD6D6D6;

pub fn category_color(category: &str) -> Color {
    let hex = match category.trim().to_ascii_lowercase().as_str() {
        "development" | "开发" => ACCENT_BLUE,
        "browser" | "浏览器" => ACCENT_INDIGO,
        "office" | "办公" => ACCENT_GREEN,
        "design" | "设计" => ACCENT_ORANGE,
        "social" | "社交" => SOCIAL_RED,
        "media" | "影音" => MEDIA_PURPLE,
        _ => NEUTRAL_GRAY,
    };
    Color::hex(hex)
}

pub fn heat_color(value: f64, max: f64, dark: bool) -> Color {
    if max <= 0.0 || value <= 0.0 {
        return if dark {
            Color::hex(0x27272A)
        } else {
            Color::hex(HEAT_EMPTY)
        };
    }
    let t = (value / max).clamp(0.0, 1.0) as f32;
    let low = if dark {
        Color::hex(0x1E293B)
    } else {
        Color::hex(HEAT_LOW)
    };
    low.mix(Color::hex(HEAT_HIGH), t)
}
