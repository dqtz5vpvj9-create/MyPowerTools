//! Pure-std timestamp, unique ID, and ordinal case-insensitive comparison helpers.

use std::cmp::Ordering;
use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::time::{SystemTime, UNIX_EPOCH};

const NANOS_PER_SEC: i128 = 1_000_000_000;
const SECS_PER_DAY: i64 = 86_400;

static UNIQUE_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Return current UTC wall-clock time as Unix nanoseconds.
pub fn now_unix_nanos() -> i128 {
    system_time_to_unix_nanos(SystemTime::now())
}

/// Convert a [`SystemTime`] to signed Unix nanoseconds.
pub fn system_time_to_unix_nanos(time: SystemTime) -> i128 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(d) => (d.as_secs() as i128) * NANOS_PER_SEC + (d.subsec_nanos() as i128),
        Err(err) => {
            let d = err.duration();
            -((d.as_secs() as i128) * NANOS_PER_SEC + (d.subsec_nanos() as i128))
        }
    }
}

/// Format current UTC time in `.NET` `"O"` round-trip format (`YYYY-MM-DDTHH:MM:SS.fffffff+00:00`).
pub fn now_utc_rfc3339() -> String {
    format_unix_nanos_rfc3339(now_unix_nanos())
}

/// Format current UTC time as `YYYYMMDDHHMMSS`, matching `SettingsStore.Export`.
pub fn now_compact_utc() -> String {
    format_unix_nanos_compact_utc(now_unix_nanos())
}

/// Format signed Unix nanoseconds as `YYYYMMDDHHMMSS` in UTC.
pub fn format_unix_nanos_compact_utc(nanos: i128) -> String {
    let secs = nanos.div_euclid(NANOS_PER_SEC) as i64;
    let days = secs.div_euclid(SECS_PER_DAY);
    let secs_of_day = secs.rem_euclid(SECS_PER_DAY);
    let (year, month, day) = civil_from_days(days);
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;
    format!("{year:04}{month:02}{day:02}{hour:02}{minute:02}{second:02}")
}

/// Format signed Unix nanoseconds in `.NET` `DateTimeOffset` `"O"` UTC format
/// (`YYYY-MM-DDTHH:MM:SS.fffffff+00:00`).
pub fn format_unix_nanos_rfc3339(nanos: i128) -> String {
    let secs = nanos.div_euclid(NANOS_PER_SEC) as i64;
    let subsec_nanos = nanos.rem_euclid(NANOS_PER_SEC) as u32;
    let ticks_frac = subsec_nanos / 100; // 7 fractional digits (100ns ticks, matching .NET)
    let days = secs.div_euclid(SECS_PER_DAY);
    let secs_of_day = secs.rem_euclid(SECS_PER_DAY);
    let (year, month, day) = civil_from_days(days);
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{ticks_frac:07}+00:00")
}

/// Parse an RFC 3339 / ISO-8601 timestamp (including `.NET` `DateTimeOffset` `"O"` format)
/// into signed Unix nanoseconds.
pub fn parse_rfc3339_to_unix_nanos(input: &str) -> Option<i128> {
    let s = input.trim();
    let bytes = s.as_bytes();
    if bytes.len() < 19 {
        return None;
    }

    let year = parse_fixed_digits(&bytes[0..4])? as i64;
    if bytes[4] != b'-' {
        return None;
    }
    let month = parse_fixed_digits(&bytes[5..7])?;
    if bytes[7] != b'-' {
        return None;
    }
    let day = parse_fixed_digits(&bytes[8..10])?;
    if !matches!(bytes[10], b'T' | b't' | b' ') {
        return None;
    }
    let hour = parse_fixed_digits(&bytes[11..13])?;
    if bytes[13] != b':' {
        return None;
    }
    let minute = parse_fixed_digits(&bytes[14..16])?;
    if bytes[16] != b':' {
        return None;
    }
    let second = parse_fixed_digits(&bytes[17..19])?;

    if !(1..=12).contains(&month) {
        return None;
    }
    let max_day = days_in_month(year, month);
    if day < 1 || day > max_day {
        return None;
    }
    if hour > 23 || minute > 59 || second > 59 {
        return None;
    }

    let mut pos = 19;
    let mut subsec_nanos: u32 = 0;
    if pos < bytes.len() && bytes[pos] == b'.' {
        pos += 1;
        let frac_start = pos;
        let mut digits_used = 0u32;
        let mut place = 100_000_000u32;
        while pos < bytes.len() && bytes[pos].is_ascii_digit() {
            if digits_used < 9 {
                subsec_nanos += (bytes[pos] - b'0') as u32 * place;
                place /= 10;
                digits_used += 1;
            }
            pos += 1;
        }
        if pos == frac_start {
            return None;
        }
    }

    let offset_secs: i64 = if pos == bytes.len() {
        return None;
    } else if matches!(bytes[pos], b'Z' | b'z') {
        pos += 1;
        if pos != bytes.len() {
            return None;
        }
        0
    } else if matches!(bytes[pos], b'+' | b'-') {
        let sign = if bytes[pos] == b'+' { 1i64 } else { -1i64 };
        pos += 1;
        let rem = &bytes[pos..];
        let (off_h, off_m) = if rem.len() == 5 && rem[2] == b':' {
            (
                parse_fixed_digits(&rem[0..2])?,
                parse_fixed_digits(&rem[3..5])?,
            )
        } else if rem.len() == 4 {
            (
                parse_fixed_digits(&rem[0..2])?,
                parse_fixed_digits(&rem[2..4])?,
            )
        } else if rem.len() == 2 {
            (parse_fixed_digits(&rem[0..2])?, 0)
        } else {
            return None;
        };
        if off_h > 23 || off_m > 59 {
            return None;
        }
        sign * ((off_h as i64) * 3600 + (off_m as i64) * 60)
    } else {
        return None;
    };

    let days = days_from_civil(year, month, day);
    let local_secs = days
        .checked_mul(SECS_PER_DAY)?
        .checked_add((hour as i64) * 3600 + (minute as i64) * 60 + (second as i64))?;
    let utc_secs = local_secs.checked_sub(offset_secs)?;
    Some((utc_secs as i128) * NANOS_PER_SEC + (subsec_nanos as i128))
}

/// Normalize an RFC 3339 timestamp string to UTC (`+00:00`).
pub fn normalize_to_utc_rfc3339(input: &str) -> Option<String> {
    parse_rfc3339_to_unix_nanos(input).map(format_unix_nanos_rfc3339)
}

/// Generate a collision-resistant 32-character lowercase hex identifier
/// (matching the shape of `.NET` `Guid.NewGuid().ToString("N")`).
pub fn unique_hex_id() -> String {
    let seq = UNIQUE_COUNTER.fetch_add(1, AtomicOrdering::Relaxed);
    let pid = u64::from(std::process::id());
    let nanos = now_unix_nanos() as u64;

    let mut h1 = RandomState::new().build_hasher();
    h1.write_u64(pid);
    h1.write_u64(seq);
    h1.write_u64(nanos);
    let hi = h1.finish() ^ nanos.rotate_left(17) ^ seq;

    let mut h2 = RandomState::new().build_hasher();
    h2.write_u64(hi);
    h2.write_u64(seq.wrapping_mul(0x9E37_79B9_7F4A_7C15));
    h2.write_u64(pid.rotate_left(29));
    let lo = h2.finish() ^ seq.rotate_left(31);

    format!("{hi:016x}{lo:016x}")
}

/// Ordinal case-insensitive equality for identifiers (matching .NET `StringComparer.OrdinalIgnoreCase`).
pub(crate) fn eq_ignore_case(a: &str, b: &str) -> bool {
    if a.is_ascii() && b.is_ascii() {
        return a.eq_ignore_ascii_case(b);
    }
    cmp_ignore_case(a, b) == Ordering::Equal
}

/// Ordinal case-insensitive ordering for identifiers (matching .NET `StringComparer.OrdinalIgnoreCase`).
pub(crate) fn cmp_ignore_case(a: &str, b: &str) -> Ordering {
    if a.is_ascii() && b.is_ascii() {
        let ab = a.as_bytes();
        let bb = b.as_bytes();
        let len = ab.len().min(bb.len());
        for i in 0..len {
            let ord = ab[i].to_ascii_uppercase().cmp(&bb[i].to_ascii_uppercase());
            if ord != Ordering::Equal {
                return ord;
            }
        }
        return ab.len().cmp(&bb.len());
    }

    let mut ai = a.chars().flat_map(|c| {
        if c.is_ascii() {
            Either::Left(std::iter::once(c.to_ascii_uppercase()))
        } else {
            Either::Right(c.to_uppercase())
        }
    });
    let mut bi = b.chars().flat_map(|c| {
        if c.is_ascii() {
            Either::Left(std::iter::once(c.to_ascii_uppercase()))
        } else {
            Either::Right(c.to_uppercase())
        }
    });
    loop {
        match (ai.next(), bi.next()) {
            (Some(ac), Some(bc)) => {
                let ord = ac.cmp(&bc);
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (None, None) => return Ordering::Equal,
        }
    }
}

/// Case-insensitive key wrapper for deterministic sorted maps/sets.
#[derive(Debug, Clone)]
pub(crate) struct CiString(pub(crate) String);

impl PartialEq for CiString {
    fn eq(&self, other: &Self) -> bool {
        eq_ignore_case(&self.0, &other.0)
    }
}

impl Eq for CiString {}

impl PartialOrd for CiString {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for CiString {
    fn cmp(&self, other: &Self) -> Ordering {
        cmp_ignore_case(&self.0, &other.0)
    }
}

enum Either<L, R> {
    Left(L),
    Right(R),
}

impl<T, L: Iterator<Item = T>, R: Iterator<Item = T>> Iterator for Either<L, R> {
    type Item = T;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Left(l) => l.next(),
            Self::Right(r) => r.next(),
        }
    }
}

fn parse_fixed_digits(bytes: &[u8]) -> Option<u32> {
    let mut value = 0u32;
    for &b in bytes {
        if !b.is_ascii_digit() {
            return None;
        }
        value = value * 10 + (b - b'0') as u32;
    }
    Some(value)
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

// Howard Hinnant's civil calendar algorithms (public domain).
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64; // [0, 399]
    let m = month as u64;
    let d = day as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1; // [0, 365]
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy; // [0, 146096]
    era * 146_097 + (doe as i64) - 719_468
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365; // [0, 399]
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    let year = if m <= 2 { y + 1 } else { y };
    (year, m as u32, d as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_rfc3339_and_offsets() {
        let nanos = parse_rfc3339_to_unix_nanos("2026-12-26T11:53:25.1234567+08:00").unwrap();
        assert_eq!(
            format_unix_nanos_rfc3339(nanos),
            "2026-12-26T03:53:25.1234567+00:00"
        );
        assert_eq!(format_unix_nanos_compact_utc(nanos), "20261226035325");

        let z_nanos = parse_rfc3339_to_unix_nanos("2026-12-26T03:53:25.1234567Z").unwrap();
        assert_eq!(nanos, z_nanos);

        let neg_nanos = parse_rfc3339_to_unix_nanos("2024-02-29T23:59:59-05:00").unwrap();
        assert_eq!(
            format_unix_nanos_rfc3339(neg_nanos),
            "2024-03-01T04:59:59.0000000+00:00"
        );

        assert!(parse_rfc3339_to_unix_nanos("2025-02-29T00:00:00Z").is_none());
        assert!(parse_rfc3339_to_unix_nanos("2026-13-01T00:00:00Z").is_none());
        assert!(parse_rfc3339_to_unix_nanos("2026-01-01T00:00:00").is_none());
    }

    #[test]
    fn epoch_and_pre_epoch() {
        let epoch = parse_rfc3339_to_unix_nanos("1970-01-01T00:00:00Z").unwrap();
        assert_eq!(epoch, 0);
        assert_eq!(
            format_unix_nanos_rfc3339(0),
            "1970-01-01T00:00:00.0000000+00:00"
        );

        let pre = parse_rfc3339_to_unix_nanos("1969-12-31T23:59:59.5Z").unwrap();
        assert_eq!(pre, -500_000_000);
        assert_eq!(
            format_unix_nanos_rfc3339(pre),
            "1969-12-31T23:59:59.5000000+00:00"
        );
    }

    #[test]
    fn unique_ids_are_32_hex_and_distinct() {
        let a = unique_hex_id();
        let b = unique_hex_id();
        assert_eq!(a.len(), 32);
        assert_eq!(b.len(), 32);
        assert_ne!(a, b);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
    }

    #[test]
    fn case_insensitive_ordering_matches_ordinal() {
        assert!(eq_ignore_case("PasteImage", "pasteimage"));
        assert_eq!(cmp_ignore_case("alpha", "BETA"), Ordering::Less);
        assert_eq!(cmp_ignore_case("a", "a"), Ordering::Equal);
        assert_eq!(cmp_ignore_case("ab", "a"), Ordering::Greater);
    }
}
