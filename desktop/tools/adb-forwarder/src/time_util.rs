//! Compact pure-Rust UTC RFC 3339 timestamp formatting and parsing helpers.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Current UTC time formatted as RFC 3339 with millisecond precision (`YYYY-MM-DDTHH:MM:SS.mmmZ`).
pub fn now_rfc3339() -> String {
    format_system_time(SystemTime::now())
}

/// Current UTC time in milliseconds since the Unix epoch.
pub fn now_unix_ms() -> i64 {
    system_time_to_unix_ms(SystemTime::now())
}

/// Converts a `SystemTime` to milliseconds since the Unix epoch (clamped to `i64`).
pub fn system_time_to_unix_ms(time: SystemTime) -> i64 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(dur) => dur.as_millis().min(i64::MAX as u128) as i64,
        Err(err) => -(err.duration().as_millis().min(i64::MAX as u128) as i64),
    }
}

/// Converts milliseconds since the Unix epoch into a `SystemTime`.
pub fn unix_ms_to_system_time(ms: i64) -> SystemTime {
    if ms >= 0 {
        UNIX_EPOCH + Duration::from_millis(ms as u64)
    } else {
        UNIX_EPOCH
            .checked_sub(Duration::from_millis(ms.unsigned_abs()))
            .unwrap_or(UNIX_EPOCH)
    }
}

/// Formats a `SystemTime` as UTC RFC 3339 (`YYYY-MM-DDTHH:MM:SS.mmmZ`).
pub fn format_system_time(time: SystemTime) -> String {
    format_unix_ms(system_time_to_unix_ms(time))
}

/// Formats Unix epoch milliseconds as UTC RFC 3339 (`YYYY-MM-DDTHH:MM:SS.mmmZ`).
pub fn format_unix_ms(ms: i64) -> String {
    let total_secs = ms.div_euclid(1_000);
    let millis = ms.rem_euclid(1_000);
    let days = total_secs.div_euclid(86_400);
    let sec_of_day = total_secs.rem_euclid(86_400);
    let hour = sec_of_day / 3_600;
    let minute = (sec_of_day % 3_600) / 60;
    let second = sec_of_day % 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

/// Parses an RFC 3339 UTC timestamp (with `Z` or `±HH:MM` offset) into Unix epoch milliseconds.
pub fn parse_rfc3339_ms(input: &str) -> Option<i64> {
    let s = input.trim();
    if s.len() < 20 {
        return None;
    }
    let bytes = s.as_bytes();
    if bytes[4] != b'-' || bytes[7] != b'-' || (bytes[10] != b'T' && bytes[10] != b't' && bytes[10] != b' ')
        || bytes[13] != b':' || bytes[16] != b':'
    {
        return None;
    }
    let year: i64 = s[0..4].parse().ok()?;
    let month: u32 = s[5..7].parse().ok()?;
    let day: u32 = s[8..10].parse().ok()?;
    let hour: i64 = s[11..13].parse().ok()?;
    let minute: i64 = s[14..16].parse().ok()?;
    let second: i64 = s[17..19].parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=days_in_month(year, month)).contains(&day) {
        return None;
    }
    if !(0..=23).contains(&hour) || !(0..=59).contains(&minute) || !(0..=60).contains(&second) {
        return None;
    }

    let mut idx = 19;
    let mut millis: i64 = 0;
    if idx < bytes.len() && bytes[idx] == b'.' {
        idx += 1;
        let frac_start = idx;
        while idx < bytes.len() && bytes[idx].is_ascii_digit() {
            idx += 1;
        }
        if idx == frac_start {
            return None;
        }
        let frac = &s[frac_start..idx];
        let mut scale = 100i64;
        for b in frac.bytes().take(3) {
            millis += (b - b'0') as i64 * scale;
            scale /= 10;
        }
    }

    let tz = &s[idx..];
    let offset_secs: i64 = if tz == "Z" || tz == "z" {
        0
    } else if tz.len() == 6 && (tz.starts_with('+') || tz.starts_with('-')) && &tz[3..4] == ":" {
        let sign = if tz.starts_with('-') { -1i64 } else { 1i64 };
        let off_h: i64 = tz[1..3].parse().ok()?;
        let off_m: i64 = tz[4..6].parse().ok()?;
        if !(0..=23).contains(&off_h) || !(0..=59).contains(&off_m) {
            return None;
        }
        sign * (off_h * 3_600 + off_m * 60)
    } else {
        return None;
    };

    let days = days_from_civil(year, month, day);
    let secs = days
        .checked_mul(86_400)?
        .checked_add(hour * 3_600 + minute * 60 + second)?
        .checked_sub(offset_secs)?;
    secs.checked_mul(1_000)?.checked_add(millis)
}

/// Howard Hinnant's civil-from-days algorithm (days since 1970-01-01).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    (year, m as u32, d as u32)
}

/// Howard Hinnant's days-from-civil algorithm (days since 1970-01-01).
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = month as u64;
    let d = day as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}
