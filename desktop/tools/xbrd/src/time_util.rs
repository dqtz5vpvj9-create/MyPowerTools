use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};

pub const DEFAULT_MAX_BACKOFF: Duration = Duration::from_secs(3600);

static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Howard Hinnant's civil-from-days conversion for UTC Unix timestamps.
pub fn civil_from_unix_secs(unix_secs: i64) -> (i32, u32, u32, u32, u32, u32) {
    let days = unix_secs.div_euclid(86_400);
    let secs_of_day = unix_secs.rem_euclid(86_400) as u32;
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = (y + i64::from(m <= 2)) as i32;
    (year, m, d, hour, minute, second)
}

fn days_from_civil(year: i32, month: u32, day: u32) -> Option<i64> {
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let max_day = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            let leap = (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0);
            if leap { 29 } else { 28 }
        }
        _ => return None,
    };
    if day > max_day {
        return None;
    }
    let y = i64::from(year) - i64::from(month <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = u64::from(month);
    let d = u64::from(day);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + doe as i64 - 719_468)
}

pub fn unix_secs(time: SystemTime) -> i64 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_secs() as i64,
        Err(e) => -(e.duration().as_secs() as i64) - i64::from(e.duration().subsec_nanos() > 0),
    }
}

pub fn unix_nanos(time: SystemTime) -> (i64, u32) {
    match time.duration_since(UNIX_EPOCH) {
        Ok(d) => (d.as_secs() as i64, d.subsec_nanos()),
        Err(e) => {
            let d = e.duration();
            if d.subsec_nanos() == 0 {
                (-(d.as_secs() as i64), 0)
            } else {
                (-(d.as_secs() as i64) - 1, 1_000_000_000 - d.subsec_nanos())
            }
        }
    }
}

pub fn format_iso_utc(time: SystemTime) -> String {
    let secs = unix_secs(time);
    let (y, m, d, hh, mm, ss) = civil_from_unix_secs(secs);
    format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}Z")
}

pub fn format_iso_utc_micros_offset(time: SystemTime) -> String {
    let (secs, nanos) = unix_nanos(time);
    let micros = nanos / 1000;
    let (y, m, d, hh, mm, ss) = civil_from_unix_secs(secs);
    format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}.{micros:06}+00:00")
}

pub fn format_beijing_datetime(time: SystemTime) -> String {
    let secs = unix_secs(time) + 8 * 3600;
    let (y, m, d, hh, mm, ss) = civil_from_unix_secs(secs);
    format!("{y:04}-{m:02}-{d:02} {hh:02}:{mm:02}:{ss:02}")
}

/// Parses an RFC 3339 / ISO-8601 timestamp into `SystemTime` (supports `Z`, `+HH:MM`, `-HH:MM`,
/// fractional seconds, and treats timezone-less timestamps as UTC matching `DateTimeStyles.AssumeUniversal`).
pub fn parse_rfc3339(raw: &str) -> Option<SystemTime> {
    let s = raw.trim();
    if !s.is_ascii() || s.len() < 19 {
        return None;
    }
    let bytes = s.as_bytes();
    if bytes[4] != b'-' || bytes[7] != b'-' || !matches!(bytes[10], b'T' | b't' | b' ') {
        return None;
    }
    if bytes[13] != b':' || bytes[16] != b':' {
        return None;
    }
    let year: i32 = s[0..4].parse().ok()?;
    let month: u32 = s[5..7].parse().ok()?;
    let day: u32 = s[8..10].parse().ok()?;
    let hour: i64 = s[11..13].parse().ok()?;
    let minute: i64 = s[14..16].parse().ok()?;
    let second: i64 = s[17..19].parse().ok()?;
    if !(0..=23).contains(&hour) || !(0..=59).contains(&minute) || !(0..=60).contains(&second) {
        return None;
    }

    let mut rest = &s[19..];
    let mut nanos: u32 = 0;
    if let Some(after_dot) = rest.strip_prefix('.') {
        let digits_len = after_dot.bytes().take_while(|b| b.is_ascii_digit()).count();
        if digits_len == 0 {
            return None;
        }
        let frac = &after_dot[..digits_len];
        let mut scale = 100_000_000u32;
        for b in frac.bytes().take(9) {
            nanos += u32::from(b - b'0') * scale;
            scale /= 10;
        }
        rest = &after_dot[digits_len..];
    }

    let offset_secs: i64 = if rest.is_empty() || rest.eq_ignore_ascii_case("Z") {
        0
    } else if rest.starts_with('+') || rest.starts_with('-') {
        let sign = if rest.starts_with('-') { -1i64 } else { 1i64 };
        let body = &rest[1..];
        let (hh_str, mm_str) = if let Some((h, m)) = body.split_once(':') {
            (h, m)
        } else if body.len() == 4 {
            (&body[..2], &body[2..4])
        } else {
            return None;
        };
        let oh: i64 = hh_str.parse().ok()?;
        let om: i64 = mm_str.parse().ok()?;
        if !(0..=23).contains(&oh) || !(0..=59).contains(&om) {
            return None;
        }
        sign * (oh * 3600 + om * 60)
    } else {
        return None;
    };

    let days = days_from_civil(year, month, day)?;
    let total_secs = days * 86_400 + hour * 3600 + minute * 60 + second - offset_secs;
    if total_secs >= 0 {
        Some(UNIX_EPOCH + Duration::new(total_secs as u64, nanos))
    } else {
        let abs = (-total_secs) as u64;
        if nanos == 0 {
            UNIX_EPOCH.checked_sub(Duration::from_secs(abs))
        } else {
            UNIX_EPOCH.checked_sub(Duration::new(abs - 1, 1_000_000_000 - nanos))
        }
    }
}

/// Truncates a string to at most `max_bytes` UTF-8 bytes without breaking any Unicode scalar value.
pub fn truncate_utf8_bytes(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let mut end = 0;
    for (idx, ch) in text.char_indices() {
        let next = idx + ch.len_utf8();
        if next > max_bytes {
            break;
        }
        end = next;
    }
    text[..end].to_string()
}

pub fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    text.chars().take(max_chars).collect()
}

/// Keeps stdout lines ASCII-only so redirected ServiceManager streams never suffer mojibake.
pub fn ascii_safe(text: &str) -> String {
    if text.bytes().all(|b| matches!(b, b' '..=b'~')) {
        return text.to_string();
    }
    text.chars()
        .map(|ch| if (' '..='~').contains(&ch) { ch } else { '?' })
        .collect()
}

pub fn sanitize_revision(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut last_dash = false;
    for ch in text.chars() {
        let safe = ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '-');
        if safe {
            out.push(ch);
            last_dash = false;
        } else if !last_dash {
            out.push('-');
            last_dash = true;
        }
    }
    out.trim_matches('-').to_string()
}

pub fn write_atomic(path: &Path, content: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("Failed to create directory {}", parent.display()))?;
    }
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file.tmp");
    let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_file_name(format!(".{name}.{}.{seq}.tmp", std::process::id()));
    {
        use std::io::Write;
        let mut file = std::fs::File::create(&tmp)
            .with_context(|| format!("Failed to create temp file {}", tmp.display()))?;
        file.write_all(content)
            .with_context(|| format!("Failed to write temp file {}", tmp.display()))?;
        file.sync_all()
            .with_context(|| format!("Failed to flush temp file {}", tmp.display()))?;
    }
    if let Err(err) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err).with_context(|| format!("Failed to replace {}", path.display()));
    }
    Ok(())
}

/// Resolves an offset in seconds for `XBRD_CODEX_QUOTA_TZ`. Defaults to UTC+08:00 (`Asia/Shanghai`).
pub fn resolve_tz_offset_seconds(tz_name: Option<&str>) -> i64 {
    let raw = tz_name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Asia/Shanghai");
    let lower = raw.to_ascii_lowercase();
    match lower.as_str() {
        "asia/shanghai" | "asia/chongqing" | "asia/hong_kong" | "asia/taipei" | "cst" => 8 * 3600,
        "utc" | "z" | "gmt" => 0,
        "asia/tokyo" | "asia/seoul" | "jst" => 9 * 3600,
        _ => parse_fixed_offset(raw).unwrap_or(0),
    }
}

fn parse_fixed_offset(raw: &str) -> Option<i64> {
    let stripped = raw
        .strip_prefix("UTC")
        .or_else(|| raw.strip_prefix("utc"))
        .or_else(|| raw.strip_prefix("GMT"))
        .or_else(|| raw.strip_prefix("gmt"))
        .unwrap_or(raw);
    if stripped.is_empty() {
        return Some(0);
    }
    let sign = if stripped.starts_with('-') {
        -1i64
    } else if stripped.starts_with('+') {
        1i64
    } else {
        return None;
    };
    let rest = &stripped[1..];
    let (h, m) = if let Some((hh, mm)) = rest.split_once(':') {
        (hh.parse::<i64>().ok()?, mm.parse::<i64>().ok()?)
    } else if rest.len() == 4 {
        (
            rest[..2].parse::<i64>().ok()?,
            rest[2..4].parse::<i64>().ok()?,
        )
    } else {
        (rest.parse::<i64>().ok()?, 0)
    };
    if !(0..=14).contains(&h) || !(0..=59).contains(&m) {
        return None;
    }
    Some(sign * (h * 3600 + m * 60))
}

/// Computes bounded exponential backoff for service unit retries.
/// `consecutive_failures == 0` returns `base` unchanged.
/// Never shortens a configured `base` larger than `max_backoff`.
pub fn compute_backoff_duration(
    base: Duration,
    consecutive_failures: u32,
    max_backoff: Duration,
) -> Duration {
    let effective_max = max_backoff.max(base);
    if consecutive_failures == 0 {
        return base;
    }
    let shift = consecutive_failures.saturating_sub(1).min(20);
    let factor = 1u32.checked_shl(shift).unwrap_or(u32::MAX);
    base.saturating_mul(factor).min(effective_max)
}

/// Scrubs explicit secrets (including percent-encoded forms) plus common credential
/// patterns (`Bearer ...`, `login_token=`, `api_key=`, `password=`, `token=`, URL userinfo).
pub fn redact_sensitive(text: &str, extra_secrets: &[&str]) -> String {
    let mut out = text.to_string();
    for secret in extra_secrets {
        let trimmed = secret.trim();
        if trimmed.is_empty() {
            continue;
        }
        out = out.replace(trimmed, "<redacted>");
        let encoded = percent_encode_basic(trimmed);
        if !encoded.is_empty() && encoded != trimmed {
            out = out.replace(&encoded, "<redacted>");
        }
    }
    for key in [
        "login_token=",
        "secret_token=",
        "secretToken=",
        "routerToken=",
        "api_key=",
        "password=",
        "token=",
    ] {
        out = scrub_key_value(&out, key);
    }
    out = scrub_bearer(&out);
    scrub_url_userinfo(&out)
}

fn percent_encode_basic(input: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            b => {
                out.push('%');
                out.push(HEX[(b >> 4) as usize] as char);
                out.push(HEX[(b & 0x0f) as usize] as char);
            }
        }
    }
    out
}

fn scrub_key_value(input: &str, key_eq: &str) -> String {
    let lower = input.to_ascii_lowercase();
    let needle = key_eq.to_ascii_lowercase();
    if !lower.contains(&needle) {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0;
    while let Some(rel) = lower[cursor..].find(&needle) {
        let start = cursor + rel;
        let val_start = start + needle.len();
        out.push_str(&input[cursor..val_start]);
        let rest = &input[val_start..];
        let val_end = rest
            .find(|c: char| {
                matches!(
                    c,
                    '&' | ' ' | '\t' | '\r' | '\n' | '"' | '\'' | ';' | ',' | ')' | ']' | '}'
                )
            })
            .unwrap_or(rest.len());
        if val_end == 0 {
            cursor = val_start;
            continue;
        }
        let end = if needle == "login_token=" && rest.as_bytes().get(val_end) == Some(&b',') {
            let after_comma = &rest[val_end + 1..];
            let second_end = after_comma
                .find(|c: char| {
                    matches!(
                        c,
                        '&' | ' ' | '\t' | '\r' | '\n' | '"' | '\'' | ';' | ')' | ']' | '}'
                    )
                })
                .unwrap_or(after_comma.len());
            val_end + 1 + second_end
        } else {
            val_end
        };
        out.push_str("<redacted>");
        cursor = val_start + end;
    }
    out.push_str(&input[cursor..]);
    out
}

fn scrub_bearer(input: &str) -> String {
    let lower = input.to_ascii_lowercase();
    let needle = "bearer ";
    if !lower.contains(needle) {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0;
    while let Some(rel) = lower[cursor..].find(needle) {
        let start = cursor + rel;
        let val_start = start + needle.len();
        out.push_str(&input[cursor..val_start]);
        let rest = &input[val_start..];
        let val_end = rest
            .find(|c: char| matches!(c, ' ' | '\t' | '\r' | '\n' | '"' | '\'' | ';' | ')' | '}'))
            .unwrap_or(rest.len());
        if val_end > 0 {
            out.push_str("<redacted>");
            cursor = val_start + val_end;
        } else {
            cursor = val_start;
        }
    }
    out.push_str(&input[cursor..]);
    out
}

fn scrub_url_userinfo(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0;
    while let Some(rel) = input[cursor..].find("://") {
        let scheme_end = cursor + rel + 3;
        out.push_str(&input[cursor..scheme_end]);
        let rest = &input[scheme_end..];
        let authority_end = rest
            .find(|c: char| matches!(c, '/' | '?' | '#' | ' ' | '\t' | '\r' | '\n' | '"' | '\''))
            .unwrap_or(rest.len());
        let authority = &rest[..authority_end];
        if let Some(at_pos) = authority.rfind('@') {
            out.push_str("<redacted>@");
            out.push_str(&authority[at_pos + 1..]);
        } else {
            out.push_str(authority);
        }
        cursor = scheme_end + authority_end;
    }
    out.push_str(&input[cursor..]);
    out
}
