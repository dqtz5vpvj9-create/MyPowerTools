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

/// Returns only coarse key-bucket labels so malformed or legacy snapshots can never
/// surface raw typed characters or virtual-key codes in the UI.
pub fn key_display_label(raw: &str) -> String {
    match raw.trim() {
        "字母" => "字母",
        "数字" => "数字",
        "符号" => "符号",
        "空格与换行" => "空格与换行",
        "编辑键" => "编辑键",
        "导航键" => "导航键",
        "修饰键" => "修饰键",
        "功能键" => "功能键",
        _ => "其他按键",
    }
    .to_string()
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
