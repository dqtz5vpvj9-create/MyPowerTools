//! Zero-dependency UTC / RFC 3339 timestamp formatting, parsing, and .NET UtcTicks conversion.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Difference between 0001-01-01T00:00:00Z (.NET DateTime ticks epoch) and 1970-01-01T00:00:00Z.
pub const DOTNET_EPOCH_UNIX_TICKS: i64 = 621_355_968_000_000_000;
/// Difference between 1601-01-01T00:00:00Z (Windows FILETIME epoch) and 0001-01-01T00:00:00Z.
#[cfg(windows)]
pub const FILETIME_TO_DOTNET_TICKS: i64 = 504_911_232_000_000_000;
pub const TICKS_PER_SECOND: i64 = 10_000_000;
pub const TICKS_PER_MINUTE: i64 = 60 * TICKS_PER_SECOND;
pub const TICKS_PER_DAY: i64 = 86_400 * TICKS_PER_SECOND;

/// Returns current wall-clock time as .NET UTC ticks (100ns units since 0001-01-01T00:00:00Z).
pub fn now_utc_ticks() -> i64 {
    system_time_to_utc_ticks(SystemTime::now())
}

/// Converts a `SystemTime` to .NET UTC ticks.
pub fn system_time_to_utc_ticks(time: SystemTime) -> i64 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(dur) => {
            let secs = i64::try_from(dur.as_secs()).unwrap_or(i64::MAX / TICKS_PER_SECOND);
            let sub_ticks = i64::from(dur.subsec_nanos() / 100);
            DOTNET_EPOCH_UNIX_TICKS
                .saturating_add(secs.saturating_mul(TICKS_PER_SECOND))
                .saturating_add(sub_ticks)
        }
        Err(err) => {
            let dur = err.duration();
            let secs = i64::try_from(dur.as_secs()).unwrap_or(0);
            let sub_ticks = i64::from(dur.subsec_nanos() / 100);
            DOTNET_EPOCH_UNIX_TICKS
                .saturating_sub(secs.saturating_mul(TICKS_PER_SECOND))
                .saturating_sub(sub_ticks)
        }
    }
}

/// Formats current UTC time as RFC 3339 with 7 fractional digits matching .NET `"O"`.
pub fn now_rfc3339() -> String {
    format_utc_ticks(now_utc_ticks())
}

/// Formats .NET UTC ticks as an RFC 3339 UTC timestamp (`YYYY-MM-DDTHH:MM:SS.fffffffZ`).
pub fn format_utc_ticks(ticks: i64) -> String {
    let unix_ticks = ticks.saturating_sub(DOTNET_EPOCH_UNIX_TICKS);
    let (unix_secs, sub_ticks) = div_rem_euclid(unix_ticks, TICKS_PER_SECOND);
    let (days, secs_of_day) = div_rem_euclid(unix_secs, 86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{sub_ticks:07}Z")
}

/// Formats .NET UTC ticks into a human-friendly UTC label (`YYYY-MM-DD HH:MM:SS UTC`).
pub fn format_utc_display(ticks: i64) -> String {
    let unix_ticks = ticks.saturating_sub(DOTNET_EPOCH_UNIX_TICKS);
    let (unix_secs, _) = div_rem_euclid(unix_ticks, TICKS_PER_SECOND);
    let (days, secs_of_day) = div_rem_euclid(unix_secs, 86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02} UTC")
}

/// Formats .NET UTC ticks for history filenames (`YYYYMMDD-HHMMSS-mmm`).
pub fn format_filename_stamp(ticks: i64) -> String {
    let unix_ticks = ticks.saturating_sub(DOTNET_EPOCH_UNIX_TICKS);
    let (unix_secs, sub_ticks) = div_rem_euclid(unix_ticks, TICKS_PER_SECOND);
    let (days, secs_of_day) = div_rem_euclid(unix_secs, 86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;
    let millis = sub_ticks / 10_000;
    format!("{year:04}{month:02}{day:02}-{hour:02}{minute:02}{second:02}-{millis:03}")
}

/// Formats a `Duration` added to `base_ticks`.
pub fn add_duration_ticks(base_ticks: i64, duration: Duration) -> i64 {
    let secs = i64::try_from(duration.as_secs()).unwrap_or(i64::MAX / TICKS_PER_SECOND);
    let sub = i64::from(duration.subsec_nanos() / 100);
    base_ticks
        .saturating_add(secs.saturating_mul(TICKS_PER_SECOND))
        .saturating_add(sub)
}

/// Parses an RFC 3339 / ISO 8601 timestamp string (supporting `Z`, `+HH:MM`, `-HH:MM`, and up to 9 fractional digits) into .NET UTC ticks.
pub fn parse_rfc3339_to_ticks(input: &str) -> Option<i64> {
    let s = input.trim();
    if s.len() < 19 {
        return None;
    }
    let bytes = s.as_bytes();
    let year: i64 = parse_ascii_digits(&bytes[0..4])? as i64;
    if bytes[4] != b'-' {
        return None;
    }
    let month: u32 = parse_ascii_digits(&bytes[5..7])?;
    if bytes[7] != b'-' {
        return None;
    }
    let day: u32 = parse_ascii_digits(&bytes[8..10])?;
    if !matches!(bytes[10], b'T' | b't' | b' ') {
        return None;
    }
    let hour: u32 = parse_ascii_digits(&bytes[11..13])?;
    if bytes[13] != b':' {
        return None;
    }
    let minute: u32 = parse_ascii_digits(&bytes[14..16])?;
    if bytes[16] != b':' {
        return None;
    }
    let second: u32 = parse_ascii_digits(&bytes[17..19])?;
    if !(1..=12).contains(&month)
        || day == 0
        || day > days_in_month(year, month)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    let second = second.min(59);

    let mut pos = 19;
    let mut frac_ticks: i64 = 0;
    if pos < bytes.len() && bytes[pos] == b'.' {
        pos += 1;
        let frac_start = pos;
        let mut weight: i64 = 1_000_000;
        while pos < bytes.len() && bytes[pos].is_ascii_digit() {
            if weight > 0 {
                frac_ticks += i64::from(bytes[pos] - b'0') * weight;
                weight /= 10;
            }
            pos += 1;
        }
        if pos == frac_start {
            return None;
        }
    }

    let offset_secs: i64 = if pos == bytes.len() {
        0
    } else if matches!(bytes[pos], b'Z' | b'z') {
        if pos + 1 != bytes.len() {
            return None;
        }
        0
    } else if matches!(bytes[pos], b'+' | b'-') {
        let sign: i64 = if bytes[pos] == b'+' { 1 } else { -1 };
        pos += 1;
        if pos + 5 != bytes.len() || bytes[pos + 2] != b':' {
            return None;
        }
        let oh = parse_ascii_digits(&bytes[pos..pos + 2])? as i64;
        let om = parse_ascii_digits(&bytes[pos + 3..pos + 5])? as i64;
        if oh > 23 || om > 59 {
            return None;
        }
        sign * (oh * 3_600 + om * 60)
    } else {
        return None;
    };

    let days = days_from_civil(year, month, day);
    let unix_secs = days
        .checked_mul(86_400)?
        .checked_add(i64::from(hour) * 3_600 + i64::from(minute) * 60 + i64::from(second))?
        .checked_sub(offset_secs)?;
    DOTNET_EPOCH_UNIX_TICKS
        .checked_add(unix_secs.checked_mul(TICKS_PER_SECOND)?)?
        .checked_add(frac_ticks)
}

fn parse_ascii_digits(bytes: &[u8]) -> Option<u32> {
    let mut acc: u32 = 0;
    for &b in bytes {
        if !b.is_ascii_digit() {
            return None;
        }
        acc = acc.checked_mul(10)?.checked_add(u32::from(b - b'0'))?;
    }
    Some(acc)
}

fn div_rem_euclid(value: i64, divisor: i64) -> (i64, i64) {
    (value.div_euclid(divisor), value.rem_euclid(divisor))
}

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(year) => 29,
        2 => 28,
        _ => 0,
    }
}

/// Howard Hinnant's civil-to-days algorithm (days since 1970-01-01).
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = m as u64;
    let d = d as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

/// Howard Hinnant's days-to-civil algorithm (days since 1970-01-01).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = if m <= 2 { y + 1 } else { y };
    (y, m, d)
}
