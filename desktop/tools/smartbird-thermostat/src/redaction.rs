//! Secret, device-endpoint, ADB-serial, and user-path redaction aligned with
//! `MptLogRedactor` and `SmartBirdThermostatModule.RedactSensitive`.

use std::net::Ipv4Addr;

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
    "cookie",
    "secret",
    "token",
];

/// Mirrors `MptLogRedactor.Redact`.
pub fn redact_mpt(input: &str) -> String {
    let json_redacted = redact_json_secrets(input);
    let kv_redacted = redact_kv_secrets(&json_redacted);
    redact_pairing_links(&kv_redacted)
}

/// Mirrors `SmartBirdThermostatModule.RedactSensitive`.
pub fn redact_sensitive(input: &str) -> String {
    let mut value = redact_mpt(input);
    value = redact_adb_serial_property(&value);
    value = redact_device_endpoints(&value);
    redact_user_paths(&value)
}

/// Redacts sensitive text and also scrubs any explicitly supplied secret values.
#[allow(dead_code)]
pub fn redact_with_secrets(input: &str, secrets: &[&str]) -> String {
    let mut value = redact_sensitive(input);
    for secret in secrets {
        if !secret.is_empty() {
            value = value.replace(secret, "****");
        }
    }
    value
}

pub fn redact_path(path: &str) -> String {
    redact_sensitive(path)
}

/// Mirrors `SmartBirdThermostatModule.RedactAdbOutput`.
#[allow(dead_code)]
pub fn redact_adb_output(input: &str) -> String {
    let redacted = redact_mpt(input);
    let normalized = redacted.replace("\r\n", "\n");
    let mut out = Vec::new();
    let mut device_index = 1usize;

    for line in normalized.split('\n') {
        if line.trim().is_empty()
            || line
                .get(..15)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("list of devices"))
        {
            out.push(line.to_string());
            continue;
        }
        match line.find([' ', '\t']) {
            Some(ws) if ws > 0 => {
                out.push(format!("<adb-device-{device_index}>{}", &line[ws..]));
                device_index += 1;
            }
            _ => out.push(line.to_string()),
        }
    }

    out.join("\n")
}

/// Replaces newlines with spaces, trims, and truncates safely on a char boundary.
pub fn trim_single_line(input: &str, max_chars: usize) -> String {
    let single = input
        .replace("\r\n", " ")
        .replace(['\r', '\n'], " ");
    let trimmed = single.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_string();
    }
    let mut result = String::with_capacity(max_chars + 3);
    for ch in trimmed.chars().take(max_chars) {
        result.push(ch);
    }
    result.push_str("...");
    result
}

/// Redacts only credential/secret fields inside parsed JSON payloads while preserving
/// live device endpoints and ADB serials for the local dashboard UI.
pub fn redact_json_credentials(value: &serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::String(s) => serde_json::Value::String(redact_mpt(s)),
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.iter().map(redact_json_credentials).collect())
        }
        serde_json::Value::Object(map) => {
            let mut out = serde_json::Map::with_capacity(map.len());
            for (k, v) in map {
                if is_credential_key(k) {
                    out.insert(k.clone(), serde_json::Value::String("****".to_string()));
                } else {
                    out.insert(k.clone(), redact_json_credentials(v));
                }
            }
            serde_json::Value::Object(out)
        }
        other => other.clone(),
    }
}

/// Redacts sensitive string values recursively inside parsed JSON payloads.
#[allow(dead_code)]
pub fn redact_json_value(value: &serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::String(s) => serde_json::Value::String(redact_sensitive(s)),
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.iter().map(redact_json_value).collect())
        }
        serde_json::Value::Object(map) => {
            let mut out = serde_json::Map::with_capacity(map.len());
            for (k, v) in map {
                if k.eq_ignore_ascii_case("adb_serial") || k.eq_ignore_ascii_case("adb_serials") {
                    out.insert(
                        k.clone(),
                        serde_json::Value::String("<adb-device-list>".to_string()),
                    );
                } else if is_credential_key(k) {
                    out.insert(k.clone(), serde_json::Value::String("****".to_string()));
                } else {
                    out.insert(k.clone(), redact_json_value(v));
                }
            }
            serde_json::Value::Object(out)
        }
        other => other.clone(),
    }
}

fn is_key_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

fn is_credential_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    CREDENTIAL_WORDS.iter().any(|word| lower.ends_with(word))
}

fn redact_json_secrets(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == b'"' {
            let key_start = i + 1;
            let mut key_end = key_start;
            while key_end < bytes.len() && is_key_char(bytes[key_end]) {
                key_end += 1;
            }
            if key_end > key_start
                && key_end < bytes.len()
                && bytes[key_end] == b'"'
                && is_credential_key(&input[key_start..key_end])
            {
                let mut cursor = key_end + 1;
                while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
                    cursor += 1;
                }
                if cursor < bytes.len() && bytes[cursor] == b':' {
                    cursor += 1;
                    while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
                        cursor += 1;
                    }
                    if cursor < bytes.len() && bytes[cursor] == b'"' {
                        let val_start = cursor + 1;
                        let mut val_end = val_start;
                        let mut escaped = false;
                        while val_end < bytes.len() {
                            if escaped {
                                escaped = false;
                            } else if bytes[val_end] == b'\\' {
                                escaped = true;
                            } else if bytes[val_end] == b'"' {
                                break;
                            }
                            val_end += 1;
                        }
                        if val_end < bytes.len() && bytes[val_end] == b'"' {
                            out.push_str(&input[i..val_start]);
                            out.push_str("****");
                            out.push('"');
                            i = val_end + 1;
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
            let key_start = i;
            let mut key_end = i;
            while key_end < bytes.len() && is_key_char(bytes[key_end]) {
                key_end += 1;
            }
            let key = &input[key_start..key_end];
            if is_credential_key(key) {
                let mut cursor = key_end;
                if cursor < bytes.len() && bytes[cursor] == b'"' {
                    cursor += 1;
                }
                let sep_start = cursor;
                while cursor < bytes.len() && matches!(bytes[cursor], b' ' | b'\t') {
                    cursor += 1;
                }
                if cursor < bytes.len() && matches!(bytes[cursor], b'=' | b':') {
                    cursor += 1;
                    while cursor < bytes.len() && matches!(bytes[cursor], b' ' | b'\t') {
                        cursor += 1;
                    }
                    let prefix_end = if input[cursor..]
                        .get(..7)
                        .is_some_and(|s| s.eq_ignore_ascii_case("bearer "))
                    {
                        let mut p = cursor + 7;
                        while p < bytes.len() && matches!(bytes[p], b' ' | b'\t') {
                            p += 1;
                        }
                        p
                    } else {
                        cursor
                    };
                    let mut val_end = prefix_end;
                    while val_end < bytes.len()
                        && !bytes[val_end].is_ascii_whitespace()
                        && !matches!(
                            bytes[val_end],
                            b';' | b',' | b'&' | b'"' | b'\'' | b'}' | b']'
                        )
                    {
                        val_end += 1;
                    }
                    if val_end > prefix_end {
                        out.push_str(&input[key_start..sep_start]);
                        out.push_str(&input[sep_start..prefix_end]);
                        out.push_str("****");
                        i = val_end;
                        continue;
                    }
                }
            }
            out.push_str(key);
            i = key_end;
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
    let mut i = 0;

    while i < input.len() {
        let rest = &input[i..];
        let matched_len = if rest.starts_with("mpt://pair/") {
            Some("mpt://pair/".len())
        } else if rest.starts_with("mpt://cloud/") {
            Some("mpt://cloud/".len())
        } else {
            None
        };
        if let Some(prefix_len) = matched_len {
            let token_start = i + prefix_len;
            let bytes = input.as_bytes();
            let mut token_end = token_start;
            while token_end < bytes.len()
                && (bytes[token_end].is_ascii_alphanumeric()
                    || matches!(bytes[token_end], b'_' | b'-'))
            {
                token_end += 1;
            }
            if token_end > token_start {
                out.push_str("mpt://connection/****");
                i = token_end;
                continue;
            }
        }
        let ch = rest.chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

fn redact_adb_serial_property(input: &str) -> String {
    const NEEDLE: &str = "\"adb_serial\"";
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;

    while i < bytes.len() {
        if let Some(slice) = input[i..].get(..NEEDLE.len())
            && slice.eq_ignore_ascii_case(NEEDLE)
        {
            let mut cursor = i + NEEDLE.len();
            while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
                cursor += 1;
            }
            if cursor < bytes.len() && bytes[cursor] == b':' {
                cursor += 1;
                while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
                    cursor += 1;
                }
                if cursor < bytes.len() && bytes[cursor] == b'"' {
                    let mut val_end = cursor + 1;
                    while val_end < bytes.len() && bytes[val_end] != b'"' {
                        val_end += 1;
                    }
                    if val_end < bytes.len() {
                        out.push_str("\"adb_serial\":\"<adb-device-list>\"");
                        i = val_end + 1;
                        continue;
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

fn redact_device_endpoints(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;

    while i < bytes.len() {
        let prev_is_blocked = i > 0 && (bytes[i - 1].is_ascii_digit() || bytes[i - 1] == b'.');
        if !prev_is_blocked
            && bytes[i].is_ascii_digit()
            && let Some((end, ip_str)) = parse_ipv4_port(&input[i..])
        {
            let next_is_digit = i + end < bytes.len() && bytes[i + end].is_ascii_digit();
            if !next_is_digit {
                if ip_str
                    .parse::<Ipv4Addr>()
                    .is_ok_and(|addr| addr.is_loopback())
                {
                    out.push_str(&input[i..i + end]);
                } else {
                    out.push_str("<device-endpoint>");
                }
                i += end;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

fn parse_ipv4_port(s: &str) -> Option<(usize, &str)> {
    let bytes = s.as_bytes();
    let mut pos = 0;
    for octet in 0..4 {
        let start = pos;
        while pos < bytes.len() && bytes[pos].is_ascii_digit() && pos - start < 3 {
            pos += 1;
        }
        if pos == start {
            return None;
        }
        if octet < 3 {
            if pos >= bytes.len() || bytes[pos] != b'.' {
                return None;
            }
            pos += 1;
        }
    }
    let ip_end = pos;
    if pos >= bytes.len() || bytes[pos] != b':' {
        return None;
    }
    pos += 1;
    let port_start = pos;
    while pos < bytes.len() && bytes[pos].is_ascii_digit() && pos - port_start < 5 {
        pos += 1;
    }
    if pos == port_start {
        return None;
    }
    Some((pos, &s[..ip_end]))
}

fn redact_user_paths(input: &str) -> String {
    let mut replacements: Vec<(String, &'static str)> = Vec::new();
    if let Ok(local) = std::env::var("LOCALAPPDATA")
        && !local.trim().is_empty()
    {
        replacements.push((local, "%LOCALAPPDATA%"));
    }
    if let Ok(profile) = std::env::var("USERPROFILE")
        && !profile.trim().is_empty()
    {
        replacements.push((profile, "%USERPROFILE%"));
    } else if let Ok(home) = std::env::var("HOME")
        && !home.trim().is_empty()
    {
        replacements.push((home, "%USERPROFILE%"));
    }
    replacements.sort_by_key(|(p, _)| std::cmp::Reverse(p.len()));

    let mut value = input.to_string();
    for (path, token) in replacements {
        value = replace_case_insensitive(&value, &path, token);
        let escaped = path.replace('\\', "\\\\");
        if escaped != path {
            value = replace_case_insensitive(&value, &escaped, token);
        }
    }
    value
}

fn replace_case_insensitive(haystack: &str, needle: &str, replacement: &str) -> String {
    if needle.is_empty() {
        return haystack.to_string();
    }
    let needle_lower = needle.to_lowercase();
    let hay_lower = haystack.to_lowercase();
    if !hay_lower.contains(&needle_lower) {
        return haystack.to_string();
    }
    // Fall back safely when lowercasing changes byte lengths (e.g. non-ASCII case folds).
    if hay_lower.len() != haystack.len() || needle_lower.len() != needle.len() {
        return haystack.replace(needle, replacement);
    }
    let mut out = String::with_capacity(haystack.len());
    let mut last = 0;
    for (idx, _) in hay_lower.match_indices(&needle_lower) {
        out.push_str(&haystack[last..idx]);
        out.push_str(replacement);
        last = idx + needle_lower.len();
    }
    out.push_str(&haystack[last..]);
    out
}
