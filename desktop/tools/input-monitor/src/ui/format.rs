//! Display formatting helpers matching DashboardFormat and KeyDisplay in InputMonitor.Surface.

pub fn format_count(value: i64) -> String {
    let negative = value < 0;
    let digits = value.unsigned_abs().to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3 + usize::from(negative));
    if negative {
        out.push('-');
    }
    let len = digits.len();
    for (idx, ch) in digits.chars().enumerate() {
        if idx > 0 && (len - idx) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

pub fn format_duration(seconds: f64) -> String {
    let total = seconds.max(0.0) as i64;
    let hours = total / 3600;
    let minutes = (total % 3600) / 60;
    let rest = total % 60;
    if hours > 0 {
        format!("{hours} 小时 {minutes} 分")
    } else if minutes == 0 {
        format!("{rest} 秒")
    } else if rest == 0 {
        format!("{minutes} 分钟")
    } else {
        format!("{minutes} 分 {rest} 秒")
    }
}

pub fn format_compact_duration(seconds: f64) -> String {
    let total = seconds.max(0.0) as i64;
    let hours = total / 3600;
    let minutes = (total % 3600) / 60;
    if hours >= 1 {
        format!("{hours}小时{minutes}分")
    } else {
        format!("{minutes}分钟")
    }
}

pub fn format_hold(milliseconds: i64) -> String {
    let seconds = (milliseconds / 1000).max(0);
    if seconds < 60 {
        format!("{seconds}秒")
    } else {
        format!("{}分{}秒", seconds / 60, seconds % 60)
    }
}

pub fn format_distance(pixels: f64) -> String {
    if pixels < 1_000.0 {
        format!("{pixels:.0}px")
    } else if pixels < 1_000_000.0 {
        format!("{:.1}k px", pixels / 1_000.0)
    } else {
        format!("{:.2}M px", pixels / 1_000_000.0)
    }
}

pub fn format_mm_ss(seconds: i64) -> String {
    let s = seconds.max(0);
    format!("{:02}:{:02}", s / 60, s % 60)
}

/// Formats a key-heat label for display, supporting both per-key labels / VK codes
/// and coarse privacy-mode bucket labels.
pub fn key_display_label(raw: &str) -> String {
    match raw {
        " " => return "空格".to_string(),
        "\t" => return "Tab".to_string(),
        "\r" | "\n" | "\r\n" => return "回车".to_string(),
        _ => {}
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "其他按键".to_string();
    }
    if let Some(code_str) = trimmed.strip_prefix("key:")
        && let Ok(code) = code_str.parse::<i64>()
    {
        return vk_display_name(code);
    }
    trimmed.to_string()
}

fn vk_display_name(code: i64) -> String {
    match code {
        0x08 => "退格".to_string(),
        0x09 => "Tab".to_string(),
        0x0D => "回车".to_string(),
        0x10 | 0xA0 | 0xA1 => "Shift".to_string(),
        0x11 | 0xA2 | 0xA3 => "Ctrl".to_string(),
        0x12 | 0xA4 | 0xA5 => "Alt".to_string(),
        0x14 => "CapsLock".to_string(),
        0x1B => "Esc".to_string(),
        0x20 => "空格".to_string(),
        0x21 => "PgUp".to_string(),
        0x22 => "PgDn".to_string(),
        0x23 => "End".to_string(),
        0x24 => "Home".to_string(),
        0x25 => "←".to_string(),
        0x26 => "↑".to_string(),
        0x27 => "→".to_string(),
        0x28 => "↓".to_string(),
        0x2D => "Insert".to_string(),
        0x2E => "Delete".to_string(),
        0x30..=0x39 | 0x41..=0x5A => ((code as u8) as char).to_string(),
        0x5B | 0x5C => "Win".to_string(),
        0x60..=0x69 => format!("Num {}", code - 0x60),
        0x70..=0x87 => format!("F{}", code - 0x6F),
        _ => format!("Key {code}"),
    }
}

pub fn category_display_name(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "development" | "开发" => "开发",
        "browser" | "浏览器" => "浏览器",
        "office" | "办公" => "办公",
        "design" | "设计" => "设计",
        "social" | "社交" => "社交",
        "media" | "影音" => "影音",
        _ => "其他",
    }
}
