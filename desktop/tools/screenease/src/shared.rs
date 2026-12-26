//! Dependency-free domain constants and helpers shared by both backend and UI.

pub const MODULE_ID: &str = "screenease";
pub const SERVICE_UNIT_ID: &str = "screenease.service";
pub const MODULE_VERSION: &str = "0.2.0";

pub const MIN_BRIGHTNESS: i32 = 1;
pub const MAX_BRIGHTNESS: i32 = 150;
pub const MIN_KELVIN: i32 = 1000;
pub const MAX_KELVIN: i32 = 10_000;
pub const MAX_TRANSITION_MS: i32 = 120_000;
pub const MAX_OVERLAY_OPACITY: i32 = 95;
pub const DEFAULT_OVERLAY_COLOR: &str = "#FFC98A";

pub const BRIGHTNESS_STEP: i32 = 5;
pub const TEMPERATURE_STEP: i32 = 250;

pub const DEFAULT_MIN_UI_KELVIN: f64 = 2500.0;
pub const DEFAULT_MAX_UI_KELVIN: f64 = 6500.0;
pub const DEFAULT_MIN_UI_BRIGHTNESS: f64 = 10.0;
pub const DEFAULT_MAX_UI_BRIGHTNESS: f64 = 100.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UiShortcutHint {
    pub command_id: &'static str,
    pub label: &'static str,
    pub display_key: &'static str,
}

pub const UI_SHORTCUT_HINTS: &[UiShortcutHint] = &[
    UiShortcutHint {
        command_id: "screenease.ui.refresh",
        label: "刷新状态",
        display_key: "F5",
    },
    UiShortcutHint {
        command_id: "screenease.ui.save-mode",
        label: "保存当前模式",
        display_key: "Mod+S",
    },
    UiShortcutHint {
        command_id: "screenease.ui.reset-mode-draft",
        label: "撤销模式草稿",
        display_key: "Mod+Z",
    },
    UiShortcutHint {
        command_id: "screenease.ui.apply-current",
        label: "应用当前调节",
        display_key: "Mod+Enter",
    },
    UiShortcutHint {
        command_id: "screenease.ui.toggle-eye-care",
        label: "开关护眼",
        display_key: "Mod+E",
    },
    UiShortcutHint {
        command_id: "screenease.ui.new-mode",
        label: "新增模式",
        display_key: "Mod+N",
    },
    UiShortcutHint {
        command_id: "screenease.ui.brightness-step",
        label: "亮度 ±5%",
        display_key: "Alt+Shift+↑/↓",
    },
    UiShortcutHint {
        command_id: "screenease.ui.temperature-step",
        label: "色温 ±250 K",
        display_key: "Alt+Shift+←/→",
    },
    UiShortcutHint {
        command_id: "screenease.ui.switch-mode",
        label: "切换上/下模式",
        display_key: "Mod+[/]",
    },
    UiShortcutHint {
        command_id: "screenease.ui.toggle-overlay",
        label: "开关柔光遮罩",
        display_key: "Mod+Shift+O",
    },
    UiShortcutHint {
        command_id: "screenease.ui.reminder-toggle",
        label: "开始/暂停/继续提醒",
        display_key: "Mod+Shift+P",
    },
    UiShortcutHint {
        command_id: "screenease.ui.toggle-schedule",
        label: "展开/收起日夜计划",
        display_key: "Mod+Shift+T",
    },
    UiShortcutHint {
        command_id: "screenease.ui.toggle-advanced",
        label: "展开/收起高级设置",
        display_key: "Mod+Shift+A",
    },
    UiShortcutHint {
        command_id: "screenease.ui.toggle-diagnostics",
        label: "展开/收起诊断",
        display_key: "Mod+Shift+D",
    },
];

pub const BUILT_IN_PROFILE_ORDER: &[&str] = &[
    "day-office",
    "day",
    "long-read",
    "reading",
    "detail-work",
    "clarity",
    "warm-video",
    "media",
    "bright-focus",
    "focus",
    "low-blue-evening",
    "night",
    "personal",
    "manual-adjustment",
    "custom",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HotkeyDefinition {
    pub id: &'static str,
    pub title: &'static str,
    pub command_id: &'static str,
    pub default_gesture: &'static str,
}

pub const HOTKEY_DEFINITIONS: &[HotkeyDefinition] = &[
    HotkeyDefinition {
        id: "toggle-enabled",
        title: "开关护眼",
        command_id: "screenease.effect.toggle",
        default_gesture: "Ctrl+Alt+F9",
    },
    HotkeyDefinition {
        id: "brightness-up",
        title: "提高亮度",
        command_id: "screenease.effect.brightness.increase",
        default_gesture: "Ctrl+Alt+Up",
    },
    HotkeyDefinition {
        id: "brightness-down",
        title: "降低亮度",
        command_id: "screenease.effect.brightness.decrease",
        default_gesture: "Ctrl+Alt+Down",
    },
    HotkeyDefinition {
        id: "temperature-up",
        title: "提高色温",
        command_id: "screenease.effect.temperature.increase",
        default_gesture: "Ctrl+Alt+Right",
    },
    HotkeyDefinition {
        id: "temperature-down",
        title: "降低色温",
        command_id: "screenease.effect.temperature.decrease",
        default_gesture: "Ctrl+Alt+Left",
    },
    HotkeyDefinition {
        id: "long-read-profile",
        title: "应用长读柔光",
        command_id: "screenease.profile.apply-long-read",
        default_gesture: "Ctrl+Alt+R",
    },
    HotkeyDefinition {
        id: "low-blue-evening-profile",
        title: "应用夜间低蓝",
        command_id: "screenease.profile.apply-low-blue-evening",
        default_gesture: "Ctrl+Alt+H",
    },
    HotkeyDefinition {
        id: "toggle-overlay",
        title: "开关柔光遮罩",
        command_id: "screenease.overlay.toggle",
        default_gesture: "Ctrl+Alt+D",
    },
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReminderPreset {
    pub id: &'static str,
    pub name: &'static str,
    pub focus_minutes: i32,
    pub short_break_minutes: i32,
    pub long_break_minutes: i32,
    pub long_break_interval: i32,
}

pub const REMINDER_PRESETS: &[ReminderPreset] = &[
    ReminderPreset {
        id: "pomodoro",
        name: "番茄钟 25 / 5",
        focus_minutes: 25,
        short_break_minutes: 5,
        long_break_minutes: 15,
        long_break_interval: 4,
    },
    ReminderPreset {
        id: "deep-work",
        name: "深度工作 50 / 10",
        focus_minutes: 50,
        short_break_minutes: 10,
        long_break_minutes: 20,
        long_break_interval: 2,
    },
];

/// Normalizes legacy and alias profile IDs to canonical ScreenEase IDs.
pub fn normalize_profile_id(value: Option<&str>) -> String {
    let Some(raw) = value else {
        return "personal".to_owned();
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "personal".to_owned();
    }
    let lower = trimmed.to_ascii_lowercase();
    match lower.as_str() {
        "day" | "office" => "day-office".to_owned(),
        "reading" | "read" => "long-read".to_owned(),
        "clarity" | "editing" | "edit" => "detail-work".to_owned(),
        "media" | "movie" => "warm-video".to_owned(),
        "focus" | "game" => "bright-focus".to_owned(),
        "night" | "health" => "low-blue-evening".to_owned(),
        "custom" => "personal".to_owned(),
        "manual" => "manual-adjustment".to_owned(),
        _ => lower,
    }
}

/// Returns sort rank matching the original desktop mode list ordering.
pub fn profile_sort_order(id: &str) -> usize {
    BUILT_IN_PROFILE_ORDER
        .iter()
        .position(|candidate| candidate.eq_ignore_ascii_case(id))
        .unwrap_or(usize::MAX)
}

/// Validates `#RRGGBB` format strictly (used by UI validation).
pub fn is_rgb_hex(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 7 && bytes[0] == b'#' && bytes[1..].iter().all(u8::is_ascii_hexdigit)
}

/// Normalizes an overlay hex color to uppercase `#RRGGBB`, falling back to `#000000`.
pub fn normalize_color_hex(value: Option<&str>) -> String {
    let Some(raw) = value else {
        return "#000000".to_owned();
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "#000000".to_owned();
    }
    let candidate = if trimmed.starts_with('#') {
        trimmed.to_owned()
    } else {
        format!("#{trimmed}")
    };
    if is_rgb_hex(&candidate) {
        candidate.to_ascii_uppercase()
    } else {
        "#000000".to_owned()
    }
}

/// Parses `HH:mm` strictly (24-hour clock) into `(hour, minute)`.
pub fn parse_hhmm(value: &str) -> Option<(u32, u32)> {
    let trimmed = value.trim();
    let (h_str, m_str) = trimmed.split_once(':')?;
    if h_str.len() != 2 || m_str.len() != 2 {
        return None;
    }
    if !h_str.bytes().all(|b| b.is_ascii_digit()) || !m_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let hour = h_str.parse::<u32>().ok()?;
    let minute = m_str.parse::<u32>().ok()?;
    if hour < 24 && minute < 60 {
        Some((hour, minute))
    } else {
        None
    }
}

/// Parses relaxed time formats (`H:mm`, `HH:mm`, `HH:mm:ss`) and formats as `HH:mm`.
pub fn normalize_time_hhmm(value: Option<&str>, fallback: &str) -> String {
    let Some(raw) = value else {
        return fallback.to_owned();
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return fallback.to_owned();
    }
    let parts: Vec<&str> = trimmed.split(':').collect();
    if parts.len() != 2 && parts.len() != 3 {
        return fallback.to_owned();
    }
    let Ok(hour) = parts[0].parse::<u32>() else {
        return fallback.to_owned();
    };
    let Ok(minute) = parts[1].parse::<u32>() else {
        return fallback.to_owned();
    };
    if parts.len() == 3 {
        let Ok(second) = parts[2].parse::<u32>() else {
            return fallback.to_owned();
        };
        if second >= 60 {
            return fallback.to_owned();
        }
    }
    if hour < 24 && minute < 60 {
        format!("{hour:02}:{minute:02}")
    } else {
        fallback.to_owned()
    }
}

/// Evaluates whether `now_minutes` (minutes since midnight) falls inside the night window.
///
/// Mirrors `ScreenEaseScheduleSettings.IsNight`:
/// - When `sunset < sunrise` (e.g. sunset `01:00`, sunrise `03:00`), night is `[sunset, sunrise)`.
/// - Otherwise (including `sunset == sunrise`), night is `[sunset, 24:00) ∪ [00:00, sunrise)`.
pub fn is_night_minutes(now_minutes: u32, sunrise_minutes: u32, sunset_minutes: u32) -> bool {
    if sunset_minutes < sunrise_minutes {
        now_minutes >= sunset_minutes && now_minutes < sunrise_minutes
    } else {
        now_minutes >= sunset_minutes || now_minutes < sunrise_minutes
    }
}

/// Normalizes a shortcut gesture by stripping whitespace around `+` segments.
pub fn normalize_gesture(gesture: &str) -> String {
    gesture
        .split('+')
        .map(str::trim)
        .filter(|segment| !segment.is_empty())
        .collect::<Vec<_>>()
        .join("+")
}

/// Looks up a built-in hotkey definition by ID (case-insensitive).
pub fn hotkey_definition_by_id(id: &str) -> Option<&'static HotkeyDefinition> {
    let trimmed = id.trim();
    HOTKEY_DEFINITIONS
        .iter()
        .find(|def| def.id.eq_ignore_ascii_case(trimmed))
}

/// Looks up a built-in hotkey definition by command ID (case-insensitive).
pub fn hotkey_definition_by_command(command_id: &str) -> Option<&'static HotkeyDefinition> {
    let trimmed = command_id.trim();
    HOTKEY_DEFINITIONS
        .iter()
        .find(|def| def.command_id.eq_ignore_ascii_case(trimmed))
}

/// Parses a normalized `#RRGGBB` (or unprefixed hex) color into `(r, g, b)`.
pub fn parse_overlay_rgb(color_hex: &str) -> (u8, u8, u8) {
    let normalized = normalize_color_hex(Some(color_hex));
    let r = u8::from_str_radix(&normalized[1..3], 16).unwrap_or(0);
    let g = u8::from_str_radix(&normalized[3..5], 16).unwrap_or(0);
    let b = u8::from_str_radix(&normalized[5..7], 16).unwrap_or(0);
    (r, g, b)
}

/// Converts overlay color hex into a Win32 `COLORREF` (`0x00BBGGRR`).
pub fn overlay_color_ref(color_hex: &str) -> u32 {
    let (r, g, b) = parse_overlay_rgb(color_hex);
    u32::from(r) | (u32::from(g) << 8) | (u32::from(b) << 16)
}

/// Converts overlay opacity percentage (`0..=95`) to layered-window alpha byte (`0..=242`).
pub fn overlay_alpha_byte(opacity_percent: i32) -> u8 {
    ((opacity_percent.clamp(0, MAX_OVERLAY_OPACITY) * 255) / 100).clamp(0, 242) as u8
}

/// Converts overlay opacity percentage (`0..=95`) to normalized AppKit alpha (`0.0..=242/255`).
pub fn overlay_alpha_fraction(opacity_percent: i32) -> f64 {
    f64::from(overlay_alpha_byte(opacity_percent)) / 255.0
}

/// Formats a countdown in seconds as `MM:SS` (or `HH:MM:SS` when >= 100 minutes if needed).
pub fn format_countdown(remaining_seconds: i64) -> String {
    let clamped = remaining_seconds.max(0);
    let minutes = clamped / 60;
    let seconds = clamped % 60;
    format!("{minutes:02}:{seconds:02}")
}
