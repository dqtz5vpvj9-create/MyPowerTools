//! Zero-dependency UTC timestamps (RFC 3339 / .NET `"O"` round-trip), cryptographic
//! random tokens, and zeroizing secret storage.

use std::fmt;
use std::ops::Deref;
use std::sync::atomic::{Ordering, compiler_fence};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Number of 100-nanosecond ticks between `0001-01-01T00:00:00Z` (.NET epoch) and
/// `1970-01-01T00:00:00Z` (Unix epoch).
pub const DOTNET_UNIX_EPOCH_TICKS: i64 = 621_355_968_000_000_000;
/// Number of 100-nanosecond ticks per second.
pub const TICKS_PER_SECOND: i64 = 10_000_000;

/// UTC timestamp with nanosecond precision suitable for RFC 3339 / .NET `"O"` wire parity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Timestamp {
    unix_secs: i64,
    nanos: u32,
}

impl Timestamp {
    /// Captures the current system wall-clock time in UTC.
    pub fn now_utc() -> Self {
        match SystemTime::now().duration_since(UNIX_EPOCH) {
            Ok(dur) => Self {
                unix_secs: dur.as_secs() as i64,
                nanos: dur.subsec_nanos(),
            },
            Err(err) => {
                let dur = err.duration();
                let mut secs = -(dur.as_secs() as i64);
                let nanos = dur.subsec_nanos();
                if nanos > 0 {
                    secs -= 1;
                    Self {
                        unix_secs: secs,
                        nanos: 1_000_000_000 - nanos,
                    }
                } else {
                    Self {
                        unix_secs: secs,
                        nanos: 0,
                    }
                }
            }
        }
    }

    /// Constructs a timestamp from Unix epoch seconds and sub-second nanoseconds (`< 1e9`).
    pub const fn from_unix(unix_secs: i64, nanos: u32) -> Option<Self> {
        if nanos >= 1_000_000_000 {
            return None;
        }
        Some(Self { unix_secs, nanos })
    }

    /// Constructs a timestamp from .NET `DateTimeOffset.UtcTicks`.
    pub fn from_dotnet_ticks(ticks: i64) -> Option<Self> {
        let rel = ticks.checked_sub(DOTNET_UNIX_EPOCH_TICKS)?;
        let secs = rel.div_euclid(TICKS_PER_SECOND);
        let rem_ticks = rel.rem_euclid(TICKS_PER_SECOND) as u32;
        Some(Self {
            unix_secs: secs,
            nanos: rem_ticks * 100,
        })
    }

    /// Converts this timestamp to .NET `DateTimeOffset.UtcTicks`.
    pub fn to_dotnet_ticks(self) -> Option<i64> {
        let sub_ticks = (self.nanos / 100) as i64;
        self.unix_secs
            .checked_mul(TICKS_PER_SECOND)?
            .checked_add(sub_ticks)?
            .checked_add(DOTNET_UNIX_EPOCH_TICKS)
    }

    pub const fn unix_secs(self) -> i64 {
        self.unix_secs
    }

    pub const fn nanos(self) -> u32 {
        self.nanos
    }

    /// Adds a signed duration (seconds + nanoseconds) with overflow checking.
    pub fn checked_add_seconds(self, delta_secs: i64) -> Option<Self> {
        self.unix_secs
            .checked_add(delta_secs)
            .map(|unix_secs| Self {
                unix_secs,
                nanos: self.nanos,
            })
    }

    /// Adds an unsigned [`Duration`] with overflow checking.
    pub fn checked_add_duration(self, duration: Duration) -> Option<Self> {
        let mut secs = self
            .unix_secs
            .checked_add(i64::try_from(duration.as_secs()).ok()?)?;
        let mut nanos = self.nanos + duration.subsec_nanos();
        if nanos >= 1_000_000_000 {
            nanos -= 1_000_000_000;
            secs = secs.checked_add(1)?;
        }
        Some(Self {
            unix_secs: secs,
            nanos,
        })
    }

    /// Returns `self - other` in signed nanoseconds (clamped to `i128` range).
    pub fn signed_diff_nanos(self, other: Self) -> i128 {
        let ds = i128::from(self.unix_secs) - i128::from(other.unix_secs);
        let dn = i128::from(self.nanos) - i128::from(other.nanos);
        ds * 1_000_000_000 + dn
    }

    /// Returns `true` if `self` is strictly after `other`.
    pub fn is_after(self, other: Self) -> bool {
        self > other
    }

    /// Formats as RFC 3339 / .NET `"O"` round-trip UTC string with 7 fractional digits.
    pub fn to_rfc3339(self) -> String {
        let days = self.unix_secs.div_euclid(86_400);
        let sod = self.unix_secs.rem_euclid(86_400);
        let (year, month, day) = civil_from_days(days);
        let hour = sod / 3_600;
        let minute = (sod % 3_600) / 60;
        let second = sod % 60;
        let ticks_frac = self.nanos / 100;
        format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{ticks_frac:07}Z")
    }

    /// Parses an RFC 3339 / ISO-8601 round-trip timestamp (`Z`, `+HH:MM`, or `-HH:MM`).
    /// Rejects bare local times without an explicit UTC offset to prevent timezone spoofing.
    pub fn parse_rfc3339(input: &str) -> Option<Self> {
        let s = input.trim();
        let b = s.as_bytes();
        if b.len() < 20 {
            return None;
        }
        let year = parse_digits(&b[0..4])? as i64;
        if b[4] != b'-' {
            return None;
        }
        let month = parse_digits(&b[5..7])? as u32;
        if b[7] != b'-' {
            return None;
        }
        let day = parse_digits(&b[8..10])? as u32;
        if b[10] != b'T' && b[10] != b't' {
            return None;
        }
        let hour = parse_digits(&b[11..13])? as i64;
        if b[13] != b':' {
            return None;
        }
        let minute = parse_digits(&b[14..16])? as i64;
        if b[16] != b':' {
            return None;
        }
        let second = parse_digits(&b[17..19])? as i64;

        if !(1..=12).contains(&month)
            || day < 1
            || day > days_in_month(year, month)
            || hour > 23
            || minute > 59
            || second > 59
        {
            return None;
        }

        let mut pos = 19usize;
        let mut nanos = 0u32;
        if pos < b.len() && b[pos] == b'.' {
            pos += 1;
            let frac_start = pos;
            let mut scale = 100_000_000u32;
            while pos < b.len() && b[pos].is_ascii_digit() {
                if scale > 0 {
                    nanos += u32::from(b[pos] - b'0') * scale;
                    scale /= 10;
                }
                pos += 1;
            }
            if pos == frac_start {
                return None;
            }
        }

        if pos >= b.len() {
            return None;
        }
        let offset_secs: i64 = match b[pos] {
            b'Z' | b'z' => {
                if pos + 1 != b.len() {
                    return None;
                }
                0
            }
            sign @ (b'+' | b'-') => {
                if pos + 6 != b.len() || b[pos + 3] != b':' {
                    return None;
                }
                let off_h = parse_digits(&b[pos + 1..pos + 3])? as i64;
                let off_m = parse_digits(&b[pos + 4..pos + 6])? as i64;
                if off_h > 23 || off_m > 59 {
                    return None;
                }
                let total = off_h * 3_600 + off_m * 60;
                if sign == b'+' { total } else { -total }
            }
            _ => return None,
        };

        let days = days_from_civil(year, month, day);
        let unix_secs = days
            .checked_mul(86_400)?
            .checked_add(hour * 3_600 + minute * 60 + second)?
            .checked_sub(offset_secs)?;
        Some(Self { unix_secs, nanos })
    }
}

impl fmt::Display for Timestamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_rfc3339())
    }
}

fn parse_digits(bytes: &[u8]) -> Option<u64> {
    let mut val = 0u64;
    for &ch in bytes {
        if !ch.is_ascii_digit() {
            return None;
        }
        val = val * 10 + u64::from(ch - b'0');
    }
    Some(val)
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

// Howard Hinnant's civil calendar algorithms (public domain, exact for all proleptic Gregorian years).
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400; // [0, 399]
    let m = i64::from(month);
    let d = i64::from(day);
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    (year, m as u32, d as u32)
}

/// Validates an approval request lifetime window against `now`.
pub fn validate_request_lifetime(
    created_at: Timestamp,
    expires_at: Timestamp,
    now: Timestamp,
    max_future_skew_secs: i64,
    max_age_secs: Option<i64>,
    max_lifetime_secs: i64,
) -> bool {
    let future_limit = match now.checked_add_seconds(max_future_skew_secs) {
        Some(ts) => ts,
        None => return false,
    };
    if created_at > future_limit {
        return false;
    }
    if let Some(max_age) = max_age_secs {
        let min_created = match now.checked_add_seconds(-max_age) {
            Some(ts) => ts,
            None => return false,
        };
        if created_at < min_created {
            return false;
        }
    }
    if expires_at <= now || expires_at <= created_at {
        return false;
    }
    let lifetime_nanos = expires_at.signed_diff_nanos(created_at);
    lifetime_nanos > 0 && lifetime_nanos <= i128::from(max_lifetime_secs) * 1_000_000_000
}

/// Fills `dest` with OS cryptographically strong random bytes.
pub fn fill_random_bytes(dest: &mut [u8]) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        crate::win_native::fill_random_bytes(dest)
    }
    #[cfg(not(windows))]
    {
        use std::fs::File;
        use std::io::Read;
        let mut f = File::open("/dev/urandom")?;
        f.read_exact(dest)
    }
}

/// Generates a lowercase hexadecimal token containing `num_bytes * 2` characters.
pub fn random_hex_token(num_bytes: usize) -> std::io::Result<String> {
    let mut bytes = vec![0u8; num_bytes];
    fill_random_bytes(&mut bytes)?;
    Ok(bytes_to_hex_lower(&bytes))
}

/// Generates an uppercase hexadecimal token containing `num_bytes * 2` characters.
pub fn random_upper_hex_token(num_bytes: usize) -> std::io::Result<String> {
    Ok(random_hex_token(num_bytes)?.to_ascii_uppercase())
}

/// Encodes `bytes` as lowercase hexadecimal.
pub fn bytes_to_hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Overwrites memory with zeros using volatile writes to prevent dead-store elimination.
pub fn zeroize_bytes(bytes: &mut [u8]) {
    for b in bytes.iter_mut() {
        // SAFETY: `b` is a valid mutable byte reference.
        unsafe {
            std::ptr::write_volatile(b, 0);
        }
    }
    compiler_fence(Ordering::SeqCst);
}

/// Zeroizing container for sensitive UTF-8 secret material (e.g., service passwords).
pub struct ZeroizingSecret(Vec<u8>);

impl ZeroizingSecret {
    pub fn from_utf8_bytes(bytes: Vec<u8>) -> Result<Self, std::string::FromUtf8Error> {
        // Validate UTF-8 without copying into an unzeroized String.
        match std::str::from_utf8(&bytes) {
            Ok(_) => Ok(Self(bytes)),
            Err(_) => {
                let mut owned = bytes;
                zeroize_bytes(&mut owned);
                // Re-trigger standard error cleanly on an empty-scrubbed copy? Better: construct error via Vec.
                let err = String::from_utf8(vec![0xff]).unwrap_err();
                Err(err)
            }
        }
    }

    pub fn from_str_copy(secret: &str) -> Self {
        Self(secret.as_bytes().to_vec())
    }

    pub fn as_str(&self) -> &str {
        // SAFETY: constructors validate UTF-8 invariant.
        unsafe { std::str::from_utf8_unchecked(&self.0) }
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Encodes secret as NUL-terminated UTF-16LE words inside a zeroizing buffer.
    pub fn to_wide_nul(&self) -> ZeroizingWide {
        let mut units: Vec<u16> = self.as_str().encode_utf16().collect();
        units.push(0);
        ZeroizingWide(units)
    }
}

impl Deref for ZeroizingSecret {
    type Target = str;
    fn deref(&self) -> &Self::Target {
        self.as_str()
    }
}

impl fmt::Debug for ZeroizingSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ZeroizingSecret(****)")
    }
}

impl Drop for ZeroizingSecret {
    fn drop(&mut self) {
        zeroize_bytes(&mut self.0);
    }
}

/// Zeroizing container for NUL-terminated UTF-16 secret buffers passed to Win32 APIs.
pub struct ZeroizingWide(Vec<u16>);

impl ZeroizingWide {
    pub fn as_ptr(&self) -> *const u16 {
        self.0.as_ptr()
    }
}

impl Drop for ZeroizingWide {
    fn drop(&mut self) {
        for u in self.0.iter_mut() {
            // SAFETY: `u` is a valid mutable u16 reference.
            unsafe {
                std::ptr::write_volatile(u, 0);
            }
        }
        compiler_fence(Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_rfc3339_and_dotnet_ticks() {
        let samples = [
            "1970-01-01T00:00:00.0000000Z",
            "2026-12-26T11:55:13.1234567Z",
            "2024-02-29T23:59:59.9999999Z",
            "2026-07-27T08:00:00Z",
        ];
        for sample in samples {
            let parsed = Timestamp::parse_rfc3339(sample).expect("parse valid timestamp");
            let formatted = parsed.to_rfc3339();
            let reparsed = Timestamp::parse_rfc3339(&formatted).expect("reparse");
            assert_eq!(parsed, reparsed);
            let ticks = parsed.to_dotnet_ticks().expect("ticks");
            assert_eq!(Timestamp::from_dotnet_ticks(ticks), Some(parsed));
        }

        let with_offset = Timestamp::parse_rfc3339("2026-12-26T19:55:13.5+08:00").unwrap();
        assert_eq!(with_offset.to_rfc3339(), "2026-12-26T11:55:13.5000000Z");

        assert!(Timestamp::parse_rfc3339("2025-02-29T00:00:00Z").is_none());
        assert!(Timestamp::parse_rfc3339("2026-12-26T11:55:13").is_none());
        assert!(Timestamp::parse_rfc3339("soon").is_none());
    }

    #[test]
    fn validates_request_lifetimes() {
        let now = Timestamp::parse_rfc3339("2026-12-26T12:00:00Z").unwrap();
        assert!(validate_request_lifetime(
            now,
            now.checked_add_seconds(300).unwrap(),
            now,
            30,
            Some(360),
            300
        ));
        assert!(!validate_request_lifetime(
            now.checked_add_seconds(31).unwrap(),
            now.checked_add_seconds(300).unwrap(),
            now,
            30,
            Some(360),
            300
        ));
        assert!(!validate_request_lifetime(
            now.checked_add_seconds(-361).unwrap(),
            now.checked_add_seconds(10).unwrap(),
            now,
            30,
            Some(360),
            300
        ));
        assert!(!validate_request_lifetime(
            now,
            now.checked_add_seconds(301).unwrap(),
            now,
            30,
            Some(360),
            300
        ));
        assert!(!validate_request_lifetime(
            now.checked_add_seconds(-60).unwrap(),
            now,
            now,
            30,
            Some(360),
            300
        ));
    }
}
