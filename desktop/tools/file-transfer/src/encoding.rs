use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, bail};

const BASE64_STD: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const BASE64_URL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

pub fn random_bytes<const N: usize>() -> anyhow::Result<[u8; N]> {
    let mut buf = [0u8; N];
    getrandom::getrandom(&mut buf).context("failed to read OS cryptographic random bytes")?;
    Ok(buf)
}

pub fn random_hex<const N: usize>() -> anyhow::Result<String> {
    Ok(hex_encode_lower(&random_bytes::<N>()?))
}

pub fn new_uuid_n() -> anyhow::Result<String> {
    random_hex::<16>()
}

pub fn hex_encode_lower(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(DIGITS[(b >> 4) as usize] as char);
        out.push(DIGITS[(b & 0x0f) as usize] as char);
    }
    out
}

pub fn is_hex_str(value: &str) -> bool {
    value.bytes().all(|b| b.is_ascii_hexdigit())
}

pub fn is_lower_hex_str(value: &str) -> bool {
    value
        .bytes()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub fn base64_std_encode(input: &[u8]) -> String {
    encode_with_alphabet(input, BASE64_STD, true)
}

pub fn base64_url_encode(input: &[u8]) -> String {
    encode_with_alphabet(input, BASE64_URL, false)
}

fn encode_with_alphabet(input: &[u8], alphabet: &[u8; 64], pad: bool) -> String {
    if input.is_empty() {
        return String::new();
    }
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    let mut i = 0;
    while i < input.len() {
        let b0 = input[i] as u32;
        let b1 = if i + 1 < input.len() {
            input[i + 1] as u32
        } else {
            0
        };
        let b2 = if i + 2 < input.len() {
            input[i + 2] as u32
        } else {
            0
        };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(alphabet[((triple >> 18) & 0x3f) as usize] as char);
        out.push(alphabet[((triple >> 12) & 0x3f) as usize] as char);
        if i + 1 < input.len() {
            out.push(alphabet[((triple >> 6) & 0x3f) as usize] as char);
        } else if pad {
            out.push('=');
        }
        if i + 2 < input.len() {
            out.push(alphabet[(triple & 0x3f) as usize] as char);
        } else if pad {
            out.push('=');
        }
        i += 3;
    }
    out
}

/// Strict Base64Url decoder matching legacy `UrlSafeBase64.DecodeFromChars`.
pub fn base64_url_decode(input: &str) -> anyhow::Result<Vec<u8>> {
    if input.is_empty() {
        return Ok(Vec::new());
    }
    let raw = input.as_bytes();
    let unpadded = if let Some(eq_idx) = raw.iter().position(|&b| b == b'=') {
        if raw.len() % 4 != 0 {
            bail!("Padded Base64Url input length must be a multiple of 4.");
        }
        let pad_len = raw.len() - eq_idx;
        if !(1..=2).contains(&pad_len) {
            bail!("Base64Url padding may contain at most two '=' characters.");
        }
        if raw[eq_idx..].iter().any(|&b| b != b'=') {
            bail!("Base64Url padding '=' may only appear at the end.");
        }
        &raw[..eq_idx]
    } else {
        raw
    };

    let mut out = Vec::with_capacity(unpadded.len() * 3 / 4);
    let mut vals = [0u8; 4];
    let mut count = 0usize;

    for &b in unpadded {
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'-' => 62,
            b'_' => 63,
            _ => bail!("Input contains characters outside the Base64Url alphabet."),
        };
        vals[count] = v;
        count += 1;
        if count == 4 {
            out.push((vals[0] << 2) | (vals[1] >> 4));
            out.push((vals[1] << 4) | (vals[2] >> 2));
            out.push((vals[2] << 6) | vals[3]);
            count = 0;
        }
    }

    match count {
        0 => {}
        1 => bail!("Invalid Base64Url length."),
        2 => {
            out.push((vals[0] << 2) | (vals[1] >> 4));
        }
        3 => {
            out.push((vals[0] << 2) | (vals[1] >> 4));
            out.push((vals[1] << 4) | (vals[2] >> 2));
        }
        _ => unreachable!(),
    }

    Ok(out)
}

/// Constant-time comparison for pairing tokens and WebDrop tokens.
pub fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    let mut diff = left.len() ^ right.len();
    let max_len = left.len().max(right.len());
    for i in 0..max_len {
        let a = if i < left.len() { left[i] } else { 0 };
        let b = if i < right.len() { right[i] } else { 0 };
        diff |= (a ^ b) as usize;
    }
    diff == 0
}

/// Percent-encode UTF-8 metadata (matching RFC 3986 unreserved `A-Za-z0-9-_.~`).
pub fn percent_encode_unreserved(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for &b in value.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            const HEX: &[u8; 16] = b"0123456789ABCDEF";
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
    out
}

/// Strict inverse of `percent_encode_unreserved` matching `PublicInboxHeader.Decode`.
pub fn percent_decode_strict(value: &str) -> anyhow::Result<String> {
    let raw = value.as_bytes();
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        let b = raw[i];
        if b == b'%' {
            if i + 2 >= raw.len() {
                bail!("收件箱元信息头不是合法的百分号编码。");
            }
            let hi = hex_nibble(raw[i + 1])?;
            let lo = hex_nibble(raw[i + 2])?;
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        if b > 0x7f {
            bail!("收件箱元信息头包含未编码的非 ASCII 字符。");
        }
        out.push(b);
        i += 1;
    }
    String::from_utf8(out).context("收件箱元信息头不是合法的 UTF-8。")
}

fn hex_nibble(b: u8) -> anyhow::Result<u8> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => bail!("收件箱元信息头不是合法的百分号编码。"),
    }
}

pub fn now_unix_ms() -> i64 {
    system_time_to_unix_ms(SystemTime::now())
}

pub fn system_time_to_unix_ms(time: SystemTime) -> i64 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(d) => {
            let secs = d.as_secs().min(i64::MAX as u64 / 1000);
            (secs as i64)
                .saturating_mul(1000)
                .saturating_add(d.subsec_millis() as i64)
        }
        Err(err) => {
            let d = err.duration();
            -((d.as_secs() as i64)
                .saturating_mul(1000)
                .saturating_add(d.subsec_millis() as i64))
        }
    }
}

pub fn unix_ms_to_system_time(ms: i64) -> SystemTime {
    if ms >= 0 {
        UNIX_EPOCH + Duration::from_millis(ms as u64)
    } else {
        UNIX_EPOCH - Duration::from_millis(ms.unsigned_abs())
    }
}

pub fn now_rfc3339() -> String {
    format_rfc3339_ms(now_unix_ms())
}

pub fn system_time_to_rfc3339(time: SystemTime) -> String {
    format_rfc3339_ms(system_time_to_unix_ms(time))
}

/// Format Unix milliseconds as UTC ISO-8601 / RFC 3339 (`YYYY-MM-DDTHH:MM:SS.fffZ`).
pub fn format_rfc3339_ms(unix_ms: i64) -> String {
    let total_secs = unix_ms.div_euclid(1000);
    let millis = unix_ms.rem_euclid(1000);
    let days = total_secs.div_euclid(86_400);
    let secs_of_day = total_secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

/// Format Unix milliseconds as human-readable `YYYY-MM-DD HH:MM:SS +00:00`.
pub fn format_display_timestamp(unix_ms: i64) -> String {
    let total_secs = unix_ms.div_euclid(1000);
    let days = total_secs.div_euclid(86_400);
    let secs_of_day = total_secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02} +00:00")
}

/// Parse ISO-8601 / RFC 3339 timestamp with `Z` or `±HH:MM` offset into Unix milliseconds.
pub fn parse_rfc3339_ms(input: &str) -> Option<i64> {
    let s = input.trim();
    if s.len() < 19 {
        return None;
    }
    let bytes = s.as_bytes();
    if bytes[4] != b'-' || bytes[7] != b'-' || (bytes[10] != b'T' && bytes[10] != b't') {
        return None;
    }
    if bytes[13] != b':' || bytes[16] != b':' {
        return None;
    }
    let year: i64 = s[0..4].parse().ok()?;
    let month: u32 = s[5..7].parse().ok()?;
    let day: u32 = s[8..10].parse().ok()?;
    let hour: i64 = s[11..13].parse().ok()?;
    let minute: i64 = s[14..16].parse().ok()?;
    let second: i64 = s[17..19].parse().ok()?;

    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    if day > days_in_month(year, month) {
        return None;
    }
    if !(0..=23).contains(&hour) || !(0..=59).contains(&minute) || !(0..=60).contains(&second) {
        return None;
    }

    let mut rest = &s[19..];
    let mut millis: i64 = 0;
    if let Some(after_dot) = rest.strip_prefix('.') {
        let frac_end = after_dot
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(after_dot.len());
        let frac = &after_dot[..frac_end];
        if frac.is_empty() {
            return None;
        }
        let mut scale = 100i64;
        for ch in frac.bytes().take(3) {
            millis += (ch - b'0') as i64 * scale;
            scale /= 10;
        }
        rest = &after_dot[frac_end..];
    }

    let offset_secs: i64 = if rest.is_empty() || rest == "Z" || rest == "z" {
        0
    } else if rest.len() == 6 && (rest.starts_with('+') || rest.starts_with('-')) {
        let sign = if rest.starts_with('+') { 1i64 } else { -1i64 };
        if rest.as_bytes()[3] != b':' {
            return None;
        }
        let oh: i64 = rest[1..3].parse().ok()?;
        let om: i64 = rest[4..6].parse().ok()?;
        if oh > 23 || om > 59 {
            return None;
        }
        sign * (oh * 3600 + om * 60)
    } else if rest.len() == 5 && (rest.starts_with('+') || rest.starts_with('-')) {
        let sign = if rest.starts_with('+') { 1i64 } else { -1i64 };
        let oh: i64 = rest[1..3].parse().ok()?;
        let om: i64 = rest[3..5].parse().ok()?;
        if oh > 23 || om > 59 {
            return None;
        }
        sign * (oh * 3600 + om * 60)
    } else {
        return None;
    };

    let days = days_from_civil(year, month, day);
    let secs = days
        .checked_mul(86_400)?
        .checked_add(hour * 3600 + minute * 60 + second)?
        .checked_sub(offset_secs)?;
    secs.checked_mul(1000)?.checked_add(millis)
}

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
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

/// Howard Hinnant's civil-to-days conversion (days since 1970-01-01).
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = year - if month <= 2 { 1 } else { 0 };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = month as i64;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + day as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Howard Hinnant's days-to-civil conversion (days since 1970-01-01).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    (year, m as u32, d as u32)
}
