//! Text bounding, credential redaction (`MptLogRedactor` parity), and redacted argument summaries.

use serde_json::{Map, Value};

use crate::wire::MAX_ERROR_DETAILS_CHARS;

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
    "api-key",
    "api_key",
    "apikey",
    "access-key",
    "access_key",
    "accesskey",
    "secret-key",
    "secret_key",
    "secretkey",
    "authorization",
    "password",
    "passwd",
    "secret",
    "cookie",
    "token",
];

const SENSITIVE_KEY_WORDS: &[&str] = &[
    "password",
    "passwd",
    "token",
    "secret",
    "credential",
    "cookie",
    "authorization",
    "apikey",
    "accesskey",
    "privatekey",
];

/// Trims whitespace and truncates cleanly on Unicode scalar boundaries to `max_chars`.
pub fn bound_text(value: &str, max_chars: usize) -> String {
    let trimmed = value.trim();
    if trimmed.is_empty() || max_chars == 0 {
        return String::new();
    }
    if trimmed.chars().count() <= max_chars {
        trimmed.to_owned()
    } else {
        trimmed.chars().take(max_chars).collect()
    }
}

/// Bounds an optional `errorDetails` JSON value so an oversized structure is replaced by a preview.
pub fn bound_details(details: Option<Value>) -> Option<Value> {
    let value = details?;
    let serialized = serde_json::to_string(&value).ok()?;
    if serialized.chars().count() <= MAX_ERROR_DETAILS_CHARS {
        Some(value)
    } else {
        let preview: String = serialized.chars().take(MAX_ERROR_DETAILS_CHARS).collect();
        Some(serde_json::json!({
            "truncated": true,
            "preview": preview,
        }))
    }
}

/// Returns `true` when an argument key looks like a credential or secret.
pub fn is_sensitive_key(key: &str) -> bool {
    let normalized: String = key
        .chars()
        .filter(|c| *c != '-' && *c != '_')
        .flat_map(char::to_lowercase)
        .collect();
    SENSITIVE_KEY_WORDS.iter().any(|word| normalized.contains(word))
}

/// Summarizes an invocation's arguments for the desktop confirmation list and audit trail.
/// Credential-shaped keys lose their values entirely, previews are bounded, and the final summary
/// passes through [`redact_text`].
pub fn summarize_args(args: &Map<String, Value>, max_chars: usize) -> String {
    if args.is_empty() {
        return String::new();
    }
    let mut parts = Vec::with_capacity(args.len());
    for (key, value) in args {
        let name = bound_text(key, 60);
        if is_sensitive_key(key) {
            parts.push(format!("{name}=****"));
            continue;
        }
        let preview = match value {
            Value::Null => "null".to_owned(),
            Value::Bool(flag) => {
                if *flag {
                    "true".to_owned()
                } else {
                    "false".to_owned()
                }
            }
            Value::Number(num) => num.to_string(),
            Value::String(s) => s.clone(),
            Value::Array(arr) => format!("[{} 项]", arr.len()),
            Value::Object(obj) => format!("{{{} 项}}", obj.len()),
        };
        parts.push(format!("{name}={}", bound_text(&preview, 80)));
    }
    let joined = redact_text(&parts.join(", "));
    bound_text(&joined, max_chars)
}

/// Redacts credential-bearing values and connection links in free-form text, matching
/// `MyPowerTools.Abstractions.MptLogRedactor` (plus `mpt://control/` links).
pub fn redact_text(input: &str) -> String {
    if input.is_empty() {
        return String::new();
    }
    let json_redacted = redact_json_secrets(input);
    let kv_redacted = redact_kv_secrets(&json_redacted);
    redact_connection_links(&kv_redacted)
}

fn ends_with_credential_word(ident: &str) -> bool {
    let lower = ident.to_ascii_lowercase();
    CREDENTIAL_WORDS.iter().any(|word| lower.ends_with(word))
}

fn is_ident_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

fn redact_json_secrets(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == b'"' {
            let key_start = i + 1;
            let mut j = key_start;
            while j < bytes.len() && is_ident_char(bytes[j]) {
                j += 1;
            }
            if j > key_start
                && j < bytes.len()
                && bytes[j] == b'"'
                && ends_with_credential_word(&input[key_start..j])
            {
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
        if is_ident_char(bytes[i]) {
            let start = i;
            let mut j = i;
            while j < bytes.len() && is_ident_char(bytes[j]) {
                j += 1;
            }
            let ident = &input[start..j];
            if ends_with_credential_word(ident) {
                let mut k = j;
                if k < bytes.len() && bytes[k] == b'"' {
                    k += 1;
                }
                let sep_start = k;
                while k < bytes.len() && bytes[k].is_ascii_whitespace() {
                    k += 1;
                }
                if k < bytes.len() && (bytes[k] == b'=' || bytes[k] == b':') {
                    k += 1;
                    while k < bytes.len() && bytes[k].is_ascii_whitespace() {
                        k += 1;
                    }
                    // Skip optional `Bearer ` prefix (case-insensitive).
                    let mut v = k;
                    if bytes.len() >= v + 7
                        && bytes[v..v + 6].eq_ignore_ascii_case(b"bearer")
                        && bytes[v + 6].is_ascii_whitespace()
                    {
                        v += 6;
                        while v < bytes.len() && bytes[v].is_ascii_whitespace() {
                            v += 1;
                        }
                    }
                    // Consume value up to delimiter.
                    let val_start = v;
                    while v < bytes.len()
                        && !matches!(
                            bytes[v],
                            b' ' | b'\t' | b'\r' | b'\n' | b';' | b',' | b'&' | b'"' | b'\'' | b'}' | b']'
                        )
                    {
                        v += 1;
                    }
                    if v > val_start {
                        out.push_str(&input[start..sep_start]);
                        out.push_str(&input[sep_start..k]);
                        out.push_str("****");
                        i = v;
                        continue;
                    }
                }
            }
            out.push_str(ident);
            i = j;
            continue;
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn redact_connection_links(input: &str) -> String {
    const PREFIXES: &[&str] = &["mpt://pair/", "mpt://cloud/", "mpt://control/"];
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        let rest = &input[i..];
        let mut matched = None;
        for prefix in PREFIXES {
            if rest.len() >= prefix.len()
                && rest.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
            {
                matched = Some(prefix.len());
                break;
            }
        }
        if let Some(plen) = matched {
            let mut end = i + plen;
            let bytes = input.as_bytes();
            while end < bytes.len()
                && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_' || bytes[end] == b'-')
            {
                end += 1;
            }
            if end > i + plen {
                out.push_str("mpt://connection/****");
                i = end;
                continue;
            }
        }
        let ch = rest.chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}
