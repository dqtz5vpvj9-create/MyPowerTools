//! Secret redaction, path redaction, text bounding, and screenshot sanitization.

use crate::constants::{MAX_SCREENSHOT_ENCODED_CHARS, MAX_TRACE_RAW_CHARS};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use regex::Regex;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::sync::OnceLock;

const CREDENTIAL_WORDS: &str = "(?:confirmation[-_]?token|refresh[-_]?token|peer[-_]?token|token|secret|password|passwd|cookie|authorization|api[-_]?key|access[-_]?key|secret[-_]?key)";

fn json_secret_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        let pattern = format!(
            r#"(?i)("[A-Za-z0-9_-]*{CREDENTIAL_WORDS}"\s*:\s*")((?:\\.|[^"\\])*)(")"#
        );
        Regex::new(&pattern).expect("valid json secret regex")
    })
}

fn kv_secret_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        let pattern = format!(
            r#"(?i)([A-Za-z0-9_-]*{CREDENTIAL_WORDS}\b"?)(\s*[=:]\s*)(?:(?:bearer|basic)\s+)?([^\s;,&"'\}}\]]+)"#
        );
        Regex::new(&pattern).expect("valid kv secret regex")
    })
}

fn bearer_token_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\bbearer\s+[A-Za-z0-9._~+/=-]+").expect("valid bearer regex")
    })
}

fn pairing_link_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"mpt://(?:pair|cloud)/[A-Za-z0-9_-]+").expect("valid pairing regex")
    })
}

fn embedded_image_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#"(?i)"(?:screenshot|image|image_base64|screenshot_base64|base64_screenshot)"\s*:\s*"(?:\\.|[^"])*""#,
        )
        .expect("valid embedded image regex")
    })
}

/// Port of `MptLogRedactor.Redact`.
pub fn redact_sensitive(value: &str) -> String {
    let pass1 = json_secret_regex().replace_all(value, "${1}****${3}");
    let pass2 = kv_secret_regex().replace_all(&pass1, "${1}${2}****");
    let pass3 = bearer_token_regex().replace_all(&pass2, "Bearer ****");
    pairing_link_regex()
        .replace_all(&pass3, "mpt://connection/****")
        .into_owned()
}

/// Applies `redact_sensitive` and additionally scrubs exact occurrences of known secret values.
pub fn redact_with_known_secrets(value: &str, secrets: &[String]) -> String {
    let mut out = redact_sensitive(value);
    for secret in secrets {
        let trimmed = secret.trim();
        if trimmed.chars().count() >= 4 && out.contains(trimmed) {
            out = out.replace(trimmed, "****");
        }
    }
    out
}

/// Overwrites string bytes in-place with zeroes before clearing to reduce secret lifetime in memory.
pub fn zeroize_string(secret: &mut String) {
    // SAFETY: Replacing initialized UTF-8 bytes with 0x00 keeps the buffer valid UTF-8
    // immediately before clearing its length to zero.
    unsafe {
        let bytes = secret.as_bytes_mut();
        for byte in bytes {
            core::ptr::write_volatile(byte, 0);
        }
        core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
    }
    secret.clear();
}

/// Replaces embedded screenshot fields in invalid JSON event payloads.
pub fn redact_potential_image_payload(value: &str) -> String {
    embedded_image_regex()
        .replace_all(value, r#""image_payload":"[redacted-invalid-json]""#)
        .into_owned()
}

/// Redacts `%LOCALAPPDATA%` (Windows) or `$HOME` (Unix) when present in the environment.
pub fn redact_path(path: &str) -> String {
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        let local_str = local.to_string_lossy();
        if !local_str.is_empty() {
            let lower_path = path.to_ascii_lowercase();
            let lower_local = local_str.to_ascii_lowercase();
            if let Some(pos) = lower_path.find(&lower_local) {
                let mut out = String::with_capacity(path.len());
                out.push_str(&path[..pos]);
                out.push_str("%LOCALAPPDATA%");
                out.push_str(&path[pos + local_str.len()..]);
                return out;
            }
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        let home_str = home.to_string_lossy();
        if home_str.len() > 1 && path.starts_with(home_str.as_ref()) {
            let mut out = String::with_capacity(path.len());
            out.push_str("$HOME");
            out.push_str(&path[home_str.len()..]);
            return out;
        }
    }
    path.to_string()
}

/// Truncates a string to at most `max_chars` Unicode scalar values, appending a Chinese marker.
pub fn limit_text(value: &str, max_chars: usize) -> String {
    let total = value.chars().count();
    if total <= max_chars {
        return value.to_string();
    }
    let prefix: String = value.chars().take(max_chars).collect();
    let omitted = total - max_chars;
    format!("{prefix}…（已截断 {omitted} 个字符）")
}

/// Single-line trim capped at `max_chars` characters.
pub fn trim_single_line(value: &str, max_chars: usize) -> String {
    let collapsed = value.replace("\r\n", " ").replace(['\r', '\n'], " ");
    let trimmed = collapsed.trim();
    let total = trimmed.chars().count();
    if total <= max_chars {
        trimmed.to_string()
    } else {
        let prefix: String = trimmed.chars().take(max_chars).collect();
        format!("{prefix}...")
    }
}

/// Splits a data URL or bare base64 string into `(mime_type, encoded_payload)`.
pub fn split_screenshot(value: &str) -> (String, String) {
    if !value
        .get(..5)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("data:"))
    {
        return ("image/png".to_string(), value.trim().to_string());
    }
    let Some(comma) = value.find(',') else {
        return ("image/unknown".to_string(), String::new());
    };
    let descriptor = &value[5..comma];
    let mime = descriptor
        .split(';')
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("image/unknown");
    (mime.to_string(), value[comma + 1..].trim().to_string())
}

/// Validates and normalizes a screenshot base64 payload into a `data:image/...` URL.
pub fn normalize_screenshot(value: Option<&str>) -> String {
    let Some(raw) = value.map(str::trim).filter(|s| !s.is_empty()) else {
        return String::new();
    };
    let (_, encoded) = split_screenshot(raw);
    if encoded.is_empty() || encoded.len() > MAX_SCREENSHOT_ENCODED_CHARS {
        return String::new();
    }
    if STANDARD.decode(encoded.as_bytes()).is_err() {
        return String::new();
    }
    if raw
        .get(..11)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("data:image/"))
    {
        raw.to_string()
    } else {
        format!("data:image/png;base64,{raw}")
    }
}

/// Removes raw screenshot fields recursively from a JSON value.
pub fn remove_screenshot_payloads(node: &mut Value) {
    match node {
        Value::Object(map) => {
            map.retain(|key, _| !is_screenshot_payload_name(key));
            for child in map.values_mut() {
                remove_screenshot_payloads(child);
            }
        }
        Value::Array(items) => {
            for item in items {
                remove_screenshot_payloads(item);
            }
        }
        _ => {}
    }
}

fn is_screenshot_payload_name(name: &str) -> bool {
    name.eq_ignore_ascii_case("screenshot")
        || name.eq_ignore_ascii_case("image")
        || name.eq_ignore_ascii_case("image_base64")
        || name.eq_ignore_ascii_case("screenshot_base64")
        || name.eq_ignore_ascii_case("base64_screenshot")
}

/// Computes metadata (`mimeType`, `encodedCharacters`, `byteLength`, `sha256`) for a screenshot.
pub fn screenshot_metadata(screenshot: &str) -> Value {
    let (mime_type, encoded) = split_screenshot(screenshot);
    let mut meta = Map::new();
    meta.insert("mimeType".to_string(), Value::String(mime_type));
    meta.insert(
        "encodedCharacters".to_string(),
        json!(encoded.chars().count()),
    );
    if encoded.len() > MAX_SCREENSHOT_ENCODED_CHARS {
        meta.insert("error".to_string(), json!("payload-too-large"));
        return Value::Object(meta);
    }
    match STANDARD.decode(encoded.as_bytes()) {
        Ok(bytes) => {
            let digest = Sha256::digest(&bytes);
            meta.insert("byteLength".to_string(), json!(bytes.len()));
            meta.insert("sha256".to_string(), Value::String(hex_lower(&digest)));
        }
        Err(_) => {
            meta.insert("error".to_string(), json!("invalid-base64"));
        }
    }
    Value::Object(meta)
}

/// Sanitizes an event JSON object by stripping embedded image bytes, attaching
/// `screenshot_metadata`, and capping total length to `MAX_TRACE_RAW_CHARS`.
pub fn sanitize_event_json(root: &Value, screenshot: Option<&str>) -> String {
    let mut sanitized = root.clone();
    remove_screenshot_payloads(&mut sanitized);
    let metadata = screenshot
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(screenshot_metadata);
    if let (Some(map), Some(meta)) = (sanitized.as_object_mut(), metadata.as_ref()) {
        map.insert("screenshot_metadata".to_string(), meta.clone());
    }
    let raw = serde_json::to_string_pretty(&sanitized).unwrap_or_else(|_| "{}".to_string());
    let char_len = raw.chars().count();
    if char_len <= MAX_TRACE_RAW_CHARS {
        return raw;
    }
    let preview: String = raw.chars().take(MAX_TRACE_RAW_CHARS / 2).collect();
    let mut truncated = Map::new();
    truncated.insert("truncated".to_string(), json!(true));
    truncated.insert("originalCharacters".to_string(), json!(char_len));
    truncated.insert("preview".to_string(), Value::String(preview));
    if let Some(meta) = metadata {
        truncated.insert("screenshot_metadata".to_string(), meta);
    }
    serde_json::to_string_pretty(&Value::Object(truncated)).unwrap_or_else(|_| "{}".to_string())
}

fn hex_lower(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(DIGITS[(byte >> 4) as usize] as char);
        out.push(DIGITS[(byte & 0x0f) as usize] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_tokens_secrets_json_fields_and_pairing_links() {
        let input = "token=abc123 secret=hidden password=hunter2 mpt://pair/xyz123";
        let redacted = redact_sensitive(input);
        assert!(!redacted.contains("abc123"));
        assert!(!redacted.contains("hidden"));
        assert!(!redacted.contains("hunter2"));
        assert!(!redacted.contains("xyz123"));
        assert!(redacted.contains("token=****"));
        assert!(redacted.contains("mpt://connection/****"));

        let json_in = r#"{"adminPassword":"secret-value","X-Api-Key":"k123"}"#;
        let json_out = redact_sensitive(json_in);
        assert!(!json_out.contains("secret-value"));
        assert!(!json_out.contains("k123"));

        let bearer_out = redact_sensitive("upstream rejected Bearer sk-live-987654");
        assert!(!bearer_out.contains("sk-live-987654"));
        assert!(bearer_out.contains("Bearer ****"));

        let literal_out = redact_with_known_secrets(
            "echoed raw-private-value-xyz in body",
            &["raw-private-value-xyz".to_string()],
        );
        assert!(!literal_out.contains("raw-private-value-xyz"));
        assert!(literal_out.contains("****"));
    }

    #[test]
    fn zeroize_string_clears_buffer() {
        let mut secret = "super-secret-token".to_string();
        zeroize_string(&mut secret);
        assert!(secret.is_empty());
    }

    #[test]
    fn sanitize_event_json_strips_screenshot_and_adds_metadata() {
        let event = json!({
            "event": "screenshot",
            "screen": { "width": 1920, "height": 1080 },
            "screenshot": "iVBORw0KGgo="
        });
        let raw = sanitize_event_json(&event, Some("iVBORw0KGgo="));
        assert!(!raw.contains("\"screenshot\":"));
        assert!(!raw.contains("iVBORw0KGgo="));
        let parsed: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed["screenshot_metadata"]["encodedCharacters"], 12);
        assert_eq!(parsed["screenshot_metadata"]["byteLength"], 8);
        assert_eq!(
            parsed["screenshot_metadata"]["sha256"]
                .as_str()
                .unwrap()
                .len(),
            64
        );
        assert_eq!(parsed["screen"]["width"], 1920);
        assert_eq!(parsed["screen"]["height"], 1080);
    }

    #[test]
    fn sanitize_event_json_truncates_large_payloads() {
        let event = json!({
            "event": "message",
            "message": "x".repeat(MAX_TRACE_RAW_CHARS * 2)
        });
        let raw = sanitize_event_json(&event, None);
        assert!(raw.chars().count() < MAX_TRACE_RAW_CHARS);
        let parsed: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed["truncated"], true);
    }
}
