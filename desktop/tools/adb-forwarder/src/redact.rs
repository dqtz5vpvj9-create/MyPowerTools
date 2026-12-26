//! Log, credential, endpoint, and ADB serial redaction matching legacy MyPowerTools rules.

use crate::encoding::sha256_hex;

const CREDENTIAL_WORDS: &[&str] = &[
    "confirmation-token",
    "confirmation_token",
    "confirmationtoken",
    "refresh-token",
    "refresh_token",
    "refreshtoken",
    "peer-token",
    "peer_token",
    "peertoken",
    "secret-key",
    "secret_key",
    "secretkey",
    "access-key",
    "access_key",
    "accesskey",
    "api-key",
    "api_key",
    "apikey",
    "authorization",
    "password",
    "passwd",
    "secret",
    "cookie",
    "token",
];

/// Redacts credential key/value pairs, JSON secret values, and `mpt://pair|cloud/...` links.
pub fn redact_secrets(input: &str) -> String {
    let json_redacted = redact_json_secrets(input);
    let kv_redacted = redact_kv_secrets(&json_redacted);
    redact_pairing_links(&kv_redacted)
}

/// Redacts stdout of `adb` commands depending on subcommand arguments.
pub fn redact_tool_output(arguments: &[String], value: &str) -> String {
    let redacted = redact_secrets(value);
    if arguments.iter().any(|a| a.eq_ignore_ascii_case("devices")) {
        return redact_adb_devices(&redacted);
    }
    if arguments.iter().any(|a| a.eq_ignore_ascii_case("version")) {
        return redact_adb_version(&redacted);
    }
    redacted
}

/// Redacts `Installed as <path>` lines from `adb version`.
pub fn redact_adb_version(value: &str) -> String {
    let normalized = value.replace("\r\n", "\n");
    normalized
        .split('\n')
        .map(|line| {
            if starts_with_ignore_ascii_case(line, "Installed as ") {
                "Installed as <adb-path>".to_string()
            } else {
                line.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Replaces device serials in `adb devices` output with `<adb-device-N>`.
pub fn redact_adb_devices(value: &str) -> String {
    let normalized = value.replace("\r\n", "\n");
    let mut device_index = 1usize;
    normalized
        .split('\n')
        .map(|line| {
            if line.trim().is_empty()
                || starts_with_ignore_ascii_case(line, "List of devices")
                || line.starts_with('*')
            {
                return line.to_string();
            }
            if let Some(pos) = line.find(|c: char| c == ' ' || c == '\t') {
                if pos > 0 {
                    let rest = &line[pos..];
                    let placeholder = format!("<adb-device-{device_index}>{rest}");
                    device_index += 1;
                    return placeholder;
                }
            }
            line.to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Produces a stable redacted device identifier `<adb-device-XXXXXXXX>`.
pub fn display_device_id(value: &str) -> String {
    if value.starts_with("<adb-device-") || starts_with_ignore_ascii_case(value, "127.0.0.1:") {
        return value.to_string();
    }
    let hex = sha256_hex(value.as_bytes());
    format!("<adb-device-{}>", &hex[..8])
}

/// Redacts device serial and loopback/public bridge addresses in user-facing text.
pub fn display_text(value: &str, device_id: Option<&str>) -> String {
    let mut out = if let Some(id) = device_id.filter(|s| !s.is_empty()) {
        replace_ignore_ascii_case(value, id, &display_device_id(id))
    } else {
        value.to_string()
    };
    out = redact_public_bridges(&out);
    out = redact_loopback_bridges(&out);
    out
}

/// Replaces `device_serial` case-insensitively with `<adb-device-XXXXXXXX>`.
pub fn redact_sensitive(value: &str, device_serial: &str) -> String {
    if value.is_empty() || device_serial.is_empty() {
        return value.to_string();
    }
    replace_ignore_ascii_case(value, device_serial, &display_device_id(device_serial))
}

fn redact_json_secrets(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'"' {
            let key_start = i + 1;
            let mut j = key_start;
            while j < bytes.len() && is_key_char(bytes[j]) {
                j += 1;
            }
            if j > key_start && j < bytes.len() && bytes[j] == b'"' {
                let key = &input[key_start..j];
                if ends_with_credential_word(key) {
                    let mut k = j + 1;
                    while k < bytes.len() && bytes[k].is_ascii_whitespace() {
                        k += 1;
                    }
                    if k < bytes.len() && bytes[k] == b':' {
                        k += 1;
                        while k < bytes.len() && bytes[k].is_ascii_whitespace() {
                            k += 1;
                        }
                        if k < bytes.len() && bytes[k] == b'"' {
                            out.push_str(&input[i..=k]);
                            out.push_str("****\"");
                            let mut v = k + 1;
                            while v < bytes.len() {
                                if bytes[v] == b'\\' && v + 1 < bytes.len() {
                                    v += 2;
                                    continue;
                                }
                                if bytes[v] == b'"' {
                                    v += 1;
                                    break;
                                }
                                v += 1;
                            }
                            i = v;
                            continue;
                        }
                    }
                }
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn redact_kv_secrets(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        if is_key_char(bytes[i]) {
            let start = i;
            while i < bytes.len() && is_key_char(bytes[i]) {
                i += 1;
            }
            let key = &input[start..i];
            let mut end_key = i;
            if end_key < bytes.len() && bytes[end_key] == b'"' {
                end_key += 1;
            }
            if ends_with_credential_word(key) {
                let mut k = end_key;
                while k < bytes.len() && matches!(bytes[k], b' ' | b'\t') {
                    k += 1;
                }
                if k < bytes.len() && (bytes[k] == b'=' || bytes[k] == b':') {
                    k += 1;
                    while k < bytes.len() && matches!(bytes[k], b' ' | b'\t') {
                        k += 1;
                    }
                    if bytes[k..].len() >= 7
                        && input[k..k + 7].eq_ignore_ascii_case("bearer ")
                    {
                        k += 7;
                    }
                    let val_start = k;
                    while k < bytes.len()
                        && !bytes[k].is_ascii_whitespace()
                        && !matches!(bytes[k], b';' | b',' | b'&' | b'"' | b'\'' | b'}' | b']')
                    {
                        k += 1;
                    }
                    if k > val_start {
                        out.push_str(&input[start..val_start]);
                        out.push_str("****");
                        i = k;
                        continue;
                    }
                }
            }
            out.push_str(key);
            continue;
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn redact_pairing_links(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while !rest.is_empty() {
        let next_pair = rest.find("mpt://pair/");
        let next_cloud = rest.find("mpt://cloud/");
        let found = match (next_pair, next_cloud) {
            (Some(a), Some(b)) => Some(if a <= b { (a, 11) } else { (b, 12) }),
            (Some(a), None) => Some((a, 11)),
            (None, Some(b)) => Some((b, 12)),
            (None, None) => None,
        };
        let Some((pos, prefix_len)) = found else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..pos]);
        let after_prefix = &rest[pos + prefix_len..];
        let token_len = after_prefix
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-')
            .count();
        if token_len > 0 {
            out.push_str("mpt://connection/****");
            rest = &after_prefix[token_len..];
        } else {
            out.push_str(&rest[pos..pos + prefix_len]);
            rest = after_prefix;
        }
    }
    out
}

fn redact_public_bridges(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    let needle = "0.0.0.0:";
    while let Some(pos) = rest.find(needle) {
        out.push_str(&rest[..pos]);
        let after_addr = &rest[pos + needle.len()..];
        let port_len = after_addr.bytes().take_while(|b| b.is_ascii_digit()).count();
        if port_len == 0 {
            out.push_str(needle);
            rest = after_addr;
            continue;
        }
        let port = &after_addr[..port_len];
        let after_port = &after_addr[port_len..];
        let trimmed = after_port.trim_start_matches(|c: char| c == ' ' || c == '\t');
        let arrow_rest = trimmed
            .strip_prefix('→')
            .or_else(|| trimmed.strip_prefix("->"));
        if let Some(after_arrow) = arrow_rest {
            let after_arrow_ws = after_arrow.trim_start_matches(|c: char| c == ' ' || c == '\t');
            if let Some(after_loop) = after_arrow_ws.strip_prefix("127.0.0.1:") {
                let dport_len = after_loop.bytes().take_while(|b| b.is_ascii_digit()).count();
                if dport_len > 0 {
                    out.push_str("共享端口 ");
                    out.push_str(port);
                    out.push_str(" → 内部连接");
                    rest = &after_loop[dport_len..];
                    continue;
                }
            }
        }
        out.push_str(needle);
        out.push_str(port);
        rest = after_port;
    }
    out.push_str(rest);
    out
}

fn redact_loopback_bridges(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    let needle = "127.0.0.1:";
    while let Some(pos) = rest.find(needle) {
        out.push_str(&rest[..pos]);
        let after = &rest[pos + needle.len()..];
        let digits = after.bytes().take_while(|b| b.is_ascii_digit()).count();
        if digits > 0 {
            out.push_str("内部连接");
            rest = &after[digits..];
        } else {
            out.push_str(needle);
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

fn is_key_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

fn ends_with_credential_word(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    CREDENTIAL_WORDS.iter().any(|word| lower.ends_with(word))
}

fn starts_with_ignore_ascii_case(haystack: &str, prefix: &str) -> bool {
    haystack.len() >= prefix.len()
        && haystack.is_char_boundary(prefix.len())
        && haystack[..prefix.len()].eq_ignore_ascii_case(prefix)
}

fn replace_ignore_ascii_case(haystack: &str, needle: &str, replacement: &str) -> String {
    if needle.is_empty() {
        return haystack.to_string();
    }
    let needle_lower = needle.to_ascii_lowercase();
    let haystack_lower = haystack.to_ascii_lowercase();
    if haystack_lower.len() != haystack.len() || needle_lower.len() != needle.len() {
        return haystack.replace(needle, replacement);
    }
    let mut out = String::with_capacity(haystack.len());
    let mut idx = 0;
    while let Some(rel) = haystack_lower[idx..].find(&needle_lower) {
        let abs = idx + rel;
        out.push_str(&haystack[idx..abs]);
        out.push_str(replacement);
        idx = abs + needle.len();
    }
    out.push_str(&haystack[idx..]);
    out
}
