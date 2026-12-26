//! Zero-dependency ISO-8601 / RFC 3339 timestamp formatting and parsing.

use prost_types::Timestamp;
use std::time::{SystemTime, UNIX_EPOCH};

/// Returns the current wall-clock time as UTC Unix seconds and nanoseconds.
pub fn now_utc() -> (i64, u32) {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(dur) => (dur.as_secs() as i64, dur.subsec_nanos()),
        Err(err) => {
            let dur = err.duration();
            let secs = dur.as_secs() as i64;
            let nanos = dur.subsec_nanos();
            if nanos == 0 {
                (-secs, 0)
            } else {
                (-secs - 1, 1_000_000_000 - nanos)
            }
        }
    }
}

/// Returns the current UTC timestamp formatted as RFC 3339 (`YYYY-MM-DDTHH:MM:SS.nnnnnnnZ`).
pub fn now_rfc3339() -> String {
    let (secs, nanos) = now_utc();
    format_rfc3339(secs, nanos)
}

/// Returns the current UTC timestamp as a `prost_types::Timestamp`.
pub fn now_proto_timestamp() -> Timestamp {
    let (seconds, nanos) = now_utc();
    Timestamp {
        seconds,
        nanos: nanos as i32,
    }
}

/// Converts a `prost_types::Timestamp` to an RFC 3339 UTC string.
pub fn format_proto_timestamp(ts: &Timestamp) -> String {
    let nanos = if ts.nanos >= 0 && ts.nanos < 1_000_000_000 {
        ts.nanos as u32
    } else {
        0
    };
    format_rfc3339(ts.seconds, nanos)
}

/// Formats UTC Unix seconds and nanoseconds as RFC 3339.
pub fn format_rfc3339(unix_seconds: i64, nanos: u32) -> String {
    let days = unix_seconds.div_euclid(86_400);
    let secs_of_day = unix_seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;
    let frac = nanos / 100; // 7 fractional digits to match .NET "O" format
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{frac:07}Z")
}

/// Parses an ISO-8601 / RFC 3339 date-time string into UTC `(seconds, nanos)`.
///
/// Requires an explicit timezone offset (`Z`, `z`, `+HH:MM`, `-HH:MM`, `+HHMM`, `-HHMM`,
/// or `+HH`/`-HH`) so policy expiration checks are unambiguous across machines.
pub fn parse_rfc3339(input: &str) -> Result<(i64, u32), String> {
    let s = input.trim();
    if !s.is_ascii() {
        return Err("--until must be an ISO-8601 date/time.".to_owned());
    }
    let bytes = s.as_bytes();
    if bytes.len() < 10 {
        return Err("--until must be an ISO-8601 date/time.".to_owned());
    }

    let year = parse_i64_digits(&s[0..4])
        .ok_or_else(|| "--until must be an ISO-8601 date/time.".to_owned())?;
    expect_byte(bytes, 4, b'-')?;
    let month = parse_u32_digits(&s[5..7])
        .ok_or_else(|| "--until must be an ISO-8601 date/time.".to_owned())?;
    expect_byte(bytes, 7, b'-')?;
    let day = parse_u32_digits(&s[8..10])
        .ok_or_else(|| "--until must be an ISO-8601 date/time.".to_owned())?;

    if !(1..=12).contains(&month) || day < 1 || day > days_in_month(year, month) {
        return Err("--until contains an invalid calendar date.".to_owned());
    }

    let rest = &s[10..];
    if rest.is_empty() {
        return Err("--until must include time and timezone offset (e.g. Z).".to_owned());
    }

    let sep = rest.as_bytes()[0];
    if sep != b'T' && sep != b't' && sep != b' ' {
        return Err("--until must be an ISO-8601 date/time.".to_owned());
    }
    let time_and_tz = &rest[1..];
    if time_and_tz.len() < 5 {
        return Err("--until must be an ISO-8601 date/time.".to_owned());
    }

    let hour = parse_u32_digits(&time_and_tz[0..2])
        .ok_or_else(|| "--until must be an ISO-8601 date/time.".to_owned())?;
    expect_byte(time_and_tz.as_bytes(), 2, b':')?;
    let minute = parse_u32_digits(&time_and_tz[3..5])
        .ok_or_else(|| "--until must be an ISO-8601 date/time.".to_owned())?;
    if hour > 23 || minute > 59 {
        return Err("--until contains an invalid clock time.".to_owned());
    }

    let mut idx = 5;
    let mut second = 0u32;
    let mut nanos = 0u32;
    let tb = time_and_tz.as_bytes();
    if idx < tb.len() && tb[idx] == b':' {
        if idx + 3 > tb.len() {
            return Err("--until must be an ISO-8601 date/time.".to_owned());
        }
        second = parse_u32_digits(&time_and_tz[idx + 1..idx + 3])
            .ok_or_else(|| "--until must be an ISO-8601 date/time.".to_owned())?;
        if second > 59 {
            return Err("--until contains an invalid second value.".to_owned());
        }
        idx += 3;

        if idx < tb.len() && tb[idx] == b'.' {
            idx += 1;
            let start = idx;
            while idx < tb.len() && tb[idx].is_ascii_digit() {
                idx += 1;
            }
            if idx == start {
                return Err("--until must be an ISO-8601 date/time.".to_owned());
            }
            let frac_str = &time_and_tz[start..idx];
            let mut scale = 100_000_000u32;
            for b in frac_str.bytes().take(9) {
                nanos += (b - b'0') as u32 * scale;
                scale /= 10;
            }
        }
    }

    let tz = &time_and_tz[idx..];
    let offset_seconds = parse_tz_offset(tz)?;
    let days = days_from_civil(year, month, day);
    let local_seconds = days * 86_400 + (hour as i64) * 3_600 + (minute as i64) * 60 + second as i64;
    Ok((local_seconds - offset_seconds, nanos))
}

/// Converts a UTC `(seconds, nanos)` pair into a `prost_types::Timestamp`.
pub fn to_proto_timestamp(seconds: i64, nanos: u32) -> Timestamp {
    Timestamp {
        seconds,
        nanos: nanos as i32,
    }
}

fn parse_tz_offset(tz: &str) -> Result<i64, String> {
    if tz == "Z" || tz == "z" {
        return Ok(0);
    }
    let bytes = tz.as_bytes();
    if bytes.is_empty() {
        return Err("--until must include an explicit timezone offset (Z or ±HH:MM).".to_owned());
    }
    let sign = match bytes[0] {
        b'+' => 1i64,
        b'-' => -1i64,
        _ => return Err("--until must be an ISO-8601 date/time.".to_owned()),
    };
    let rest = &tz[1..];
    let (oh, om) = if rest.len() == 5 && rest.as_bytes()[2] == b':' {
        (parse_u32_digits(&rest[0..2]), parse_u32_digits(&rest[3..5]))
    } else if rest.len() == 4 {
        (parse_u32_digits(&rest[0..2]), parse_u32_digits(&rest[2..4]))
    } else if rest.len() == 2 {
        (parse_u32_digits(&rest[0..2]), Some(0))
    } else {
        (None, None)
    };
    let (Some(oh), Some(om)) = (oh, om) else {
        return Err("--until contains an invalid timezone offset.".to_owned());
    };
    if oh > 23 || om > 59 {
        return Err("--until contains an invalid timezone offset.".to_owned());
    }
    Ok(sign * ((oh as i64) * 3_600 + (om as i64) * 60))
}

fn expect_byte(bytes: &[u8], idx: usize, expected: u8) -> Result<(), String> {
    if bytes.get(idx).copied() == Some(expected) {
        Ok(())
    } else {
        Err("--until must be an ISO-8601 date/time.".to_owned())
    }
}

fn parse_u32_digits(s: &str) -> Option<u32> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse::<u32>().ok()
}

fn parse_i64_digits(s: &str) -> Option<i64> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse::<i64>().ok()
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
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let m = month as i64;
    let d = day as i64;
    let y = year - if m <= 2 { 1 } else { 0 };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = m + if m > 2 { -3 } else { 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Howard Hinnant's days-to-civil algorithm (inverse of `days_from_civil`).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    (year, m as u32, d as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc3339_round_trips_and_handles_offsets() {
        let (secs, nanos) = parse_rfc3339("2026-02-28T23:59:59.1234567Z").unwrap();
        assert_eq!(format_rfc3339(secs, nanos), "2026-02-28T23:59:59.1234567Z");

        let (offset_secs, offset_nanos) = parse_rfc3339("2026-03-01T07:59:59.1234567+08:00").unwrap();
        assert_eq!((offset_secs, offset_nanos), (secs, nanos));

        assert_eq!(parse_rfc3339("1970-01-01T00:00:00Z").unwrap(), (0, 0));
        assert!(parse_rfc3339("2024-02-29T12:00:00Z").is_ok());
        assert!(parse_rfc3339("2025-02-29T12:00:00Z").is_err());
        assert!(parse_rfc3339("2026-01-01T12:00:00").is_err());
        assert!(parse_rfc3339("not-a-date").is_err());
    }
}
