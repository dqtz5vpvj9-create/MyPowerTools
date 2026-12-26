//! Pure-Rust ISO-8601 / RFC 3339 timestamp formatting and parsing.
//!
//! Avoids extra crate dependencies while matching .NET `DateTimeOffset` `"O"` roundtrip strings.

use std::time::{SystemTime, UNIX_EPOCH};

pub fn now_unix_ms() -> i64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_millis()).unwrap_or(i64::MAX),
        Err(e) => {
            let ms = i64::try_from(e.duration().as_millis()).unwrap_or(i64::MAX);
            ms.saturating_neg()
        }
    }
}

pub fn now_iso_utc() -> String {
    format_unix_ms_utc(now_unix_ms())
}

/// Formats Unix milliseconds as `YYYY-MM-DDTHH:MM:SS.mmmZ`.
pub fn format_unix_ms_utc(unix_ms: i64) -> String {
    let total_secs = unix_ms.div_euclid(1000);
    let millis = unix_ms.rem_euclid(1000) as u32;
    let days = total_secs.div_euclid(86_400);
    let secs_of_day = total_secs.rem_euclid(86_400) as u32;
    let (year, month, day) = civil_from_days(days);
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

/// Parses an ISO-8601 / RFC 3339 timestamp (`YYYY-MM-DDTHH:MM:SS[.frac](Z|±HH:MM)`) into Unix milliseconds.
pub fn parse_iso8601_to_unix_ms(input: &str) -> Result<i64, String> {
    let s = input.trim();
    let bytes = s.as_bytes();
    if bytes.len() < 20 {
        return Err("Timestamp is too short.".to_string());
    }
    if bytes[4] != b'-'
        || bytes[7] != b'-'
        || (bytes[10] != b'T' && bytes[10] != b't' && bytes[10] != b' ')
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return Err("Timestamp separator format is invalid.".to_string());
    }
    let year: i64 = parse_digits(&s[0..4])? as i64;
    let month: u32 = parse_digits(&s[5..7])?;
    let day: u32 = parse_digits(&s[8..10])?;
    let hour: u32 = parse_digits(&s[11..13])?;
    let minute: u32 = parse_digits(&s[14..16])?;
    let second: u32 = parse_digits(&s[17..19])?;

    if !(1..=12).contains(&month) {
        return Err("Month out of range.".to_string());
    }
    let max_day = days_in_month(year, month);
    if day == 0 || day > max_day {
        return Err("Day out of range.".to_string());
    }
    if hour > 23 || minute > 59 || second > 59 {
        return Err("Time component out of range.".to_string());
    }

    let mut pos = 19usize;
    let mut millis = 0i64;
    if pos < bytes.len() && bytes[pos] == b'.' {
        pos += 1;
        let frac_start = pos;
        while pos < bytes.len() && bytes[pos].is_ascii_digit() {
            pos += 1;
        }
        let frac = &s[frac_start..pos];
        if frac.is_empty() || frac.len() > 9 {
            return Err("Fractional seconds format is invalid.".to_string());
        }
        let mut scale = 100i64;
        for b in frac.bytes().take(3) {
            millis += i64::from(b - b'0') * scale;
            scale /= 10;
        }
    }

    let tz_part = &s[pos..];
    let offset_secs: i64 = if tz_part == "Z" || tz_part == "z" {
        0
    } else if tz_part.len() == 6
        && (tz_part.starts_with('+') || tz_part.starts_with('-'))
        && tz_part.as_bytes()[3] == b':'
    {
        let sign = if tz_part.starts_with('-') { -1i64 } else { 1i64 };
        let oh = parse_digits(&tz_part[1..3])? as i64;
        let om = parse_digits(&tz_part[4..6])? as i64;
        if oh > 23 || om > 59 {
            return Err("Timezone offset out of range.".to_string());
        }
        sign * (oh * 3600 + om * 60)
    } else {
        return Err("Timezone designator is invalid.".to_string());
    };

    let days = days_from_civil(year, month, day);
    let local_secs = days
        .checked_mul(86_400)
        .and_then(|v| v.checked_add(i64::from(hour) * 3600 + i64::from(minute) * 60 + i64::from(second)))
        .ok_or_else(|| "Timestamp overflow.".to_string())?;
    let utc_secs = local_secs
        .checked_sub(offset_secs)
        .ok_or_else(|| "Timestamp overflow.".to_string())?;
    utc_secs
        .checked_mul(1000)
        .and_then(|v| v.checked_add(millis))
        .ok_or_else(|| "Timestamp overflow.".to_string())
}

fn parse_digits(s: &str) -> Result<u32, String> {
    if !s.bytes().all(|b| b.is_ascii_digit()) {
        return Err("Expected ASCII digits in timestamp.".to_string());
    }
    s.parse::<u32>()
        .map_err(|_| "Invalid numeric component in timestamp.".to_string())
}

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// Howard Hinnant's `days_from_civil`: returns days since 1970-01-01.
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = (y - era * 400) as u64;
    let m = u64::from(month);
    let d = u64::from(day);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

/// Howard Hinnant's `civil_from_days`: converts days since 1970-01-01 to (year, month, day).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    (year, m as u32, d as u32)
}
