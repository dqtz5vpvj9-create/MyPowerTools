//! UTF-16 conversion helpers shared across Win32 calls and deterministic tests.

/// Returns `true` if `value` contains an embedded NUL character.
pub fn has_interior_nul(value: &str) -> bool {
    value.contains('\0')
}

/// Encodes `value` as NUL-terminated UTF-16 code units.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn to_wide_null(value: &str) -> Vec<u16> {
    let mut wide: Vec<u16> = value.encode_utf16().collect();
    wide.push(0);
    wide
}

/// Encodes `value` as NUL-terminated UTF-16LE bytes (suitable for `REG_SZ`).
#[cfg_attr(not(windows), allow(dead_code))]
pub fn encode_wide_bytes(value: &str) -> Vec<u8> {
    let wide = to_wide_null(value);
    let mut bytes = Vec::with_capacity(wide.len() * 2);
    for unit in wide {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes
}

/// Copies `value` into a fixed-size UTF-16 buffer, always keeping a trailing NUL
/// and never splitting a UTF-16 surrogate pair.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn to_wide_fixed<const N: usize>(value: &str) -> [u16; N] {
    let mut buffer = [0u16; N];
    if N == 0 {
        return buffer;
    }

    let max_units = N - 1;
    let mut index = 0usize;
    let mut scratch = [0u16; 2];
    for ch in value.chars() {
        let encoded = ch.encode_utf16(&mut scratch);
        if index + encoded.len() > max_units {
            break;
        }
        buffer[index..index + encoded.len()].copy_from_slice(encoded);
        index += encoded.len();
    }
    buffer
}

/// Decodes a UTF-16 slice up to the first NUL terminator.
pub fn from_wide_slice(units: &[u16]) -> String {
    let end = units.iter().position(|&unit| unit == 0).unwrap_or(units.len());
    String::from_utf16_lossy(&units[..end])
}

/// Decodes raw UTF-16LE bytes (such as a `REG_SZ` buffer) up to the first NUL terminator.
pub fn from_wide_bytes(bytes: &[u8]) -> String {
    let mut units = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks_exact(2) {
        let unit = u16::from_le_bytes([pair[0], pair[1]]);
        if unit == 0 {
            break;
        }
        units.push(unit);
    }
    String::from_utf16_lossy(&units)
}

/// Truncates `value` to at most `max_utf16_units` UTF-16 code units without splitting
/// surrogate pairs. Matches the character limits enforced by `NOTIFYICONDATAW`.
pub fn truncate_utf16(value: &str, max_utf16_units: usize) -> String {
    let mut result = String::with_capacity(value.len().min(max_utf16_units));
    let mut used = 0usize;
    for ch in value.chars() {
        let len = ch.len_utf16();
        if used + len > max_utf16_units {
            break;
        }
        result.push(ch);
        used += len;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wide_fixed_preserves_nul_and_surrogate_pairs() {
        // '😀' requires 2 UTF-16 code units; buffer of 4 holds at most 3 content units.
        let buf: [u16; 4] = to_wide_fixed("A😀B");
        assert_eq!(buf[3], 0);
        assert_eq!(from_wide_slice(&buf), "A😀");

        let exact: [u16; 3] = to_wide_fixed("A😀");
        assert_eq!(exact[2], 0);
        assert_eq!(from_wide_slice(&exact), "A");
    }

    #[test]
    fn wide_bytes_round_trip_unicode() {
        let original = "MyPowerTools 托盘 😀";
        let bytes = encode_wide_bytes(original);
        assert_eq!(bytes.len() % 2, 0);
        assert_eq!(&bytes[bytes.len() - 2..], &[0, 0]);
        assert_eq!(from_wide_bytes(&bytes), original);
    }

    #[test]
    fn truncate_utf16_respects_code_unit_limit() {
        assert_eq!(truncate_utf16("hello", 3), "hel");
        assert_eq!(truncate_utf16("A😀B", 2), "A");
        assert_eq!(truncate_utf16("A😀B", 3), "A😀");
    }

    #[test]
    fn from_wide_slice_stops_at_first_nul() {
        let wide = [b'o' as u16, b'k' as u16, 0, b'x' as u16];
        assert_eq!(from_wide_slice(&wide), "ok");
    }
}
