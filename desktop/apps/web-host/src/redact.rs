//! Secret redaction for logs, errors, and diagnostic strings.
//!
//! Mirrors `MyPowerTools.Abstractions.MptLogRedactor` and additionally redacts
//! provider cookie tokens (`__puus`, `BDUSS`, `STOKEN`), credential JSON fields,
//! OAuth URL fragments, and `mpt://pair|cloud/...` links.

use url::Url;

const MASK: &str = "****";

const CREDENTIAL_KEY_SUFFIXES: &[&str] = &[
    "confirmationtoken",
    "refreshtoken",
    "peertoken",
    "accesstoken",
    "credential",
    "apikey",
    "accesskey",
    "secretkey",
    "authorization",
    "setcookie",
    "cookie",
    "password",
    "passwd",
    "secret",
    "token",
    "puus",
    "bduss",
    "stoken",
    "ptoken",
];

/// Redact secret values from arbitrary log or error text.
pub fn redact_secrets(input: &str) -> String {
    let step1 = redact_json_string_secrets(input);
    let step2 = redact_kv_secrets(&step1);
    let step3 = redact_oplist_fragment(&step2);
    redact_pairing_links(&step3)
}

/// Format a URL safely for logs: strips userinfo, query parameters, and fragments.
pub fn sanitize_url_for_log(raw: &str) -> String {
    match Url::parse(raw.trim()) {
        Ok(url) => match url.scheme() {
            "http" | "https" => {
                let mut out = format!("{}://", url.scheme());
                if let Some(host) = url.host_str() {
                    out.push_str(host);
                }
                if let Some(port) = url.port() {
                    out.push(':');
                    out.push_str(&port.to_string());
                }
                out.push_str(url.path());
                out
            }
            "file" => "file:///<redacted-path>".to_owned(),
            scheme => format!("{scheme}:<redacted>"),
        },
        Err(_) => "<invalid-url>".to_owned(),
    }
}

fn is_credential_key(raw_key: &str) -> bool {
    let normalized: String = raw_key
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .map(|ch| ch.to_ascii_lowercase())
        .collect();
    if normalized.is_empty() {
        return false;
    }
    CREDENTIAL_KEY_SUFFIXES
        .iter()
        .any(|suffix| normalized.ends_with(suffix))
}

fn is_key_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_' || ch == '-'
}

fn is_value_terminator(ch: char) -> bool {
    ch.is_whitespace() || matches!(ch, ';' | ',' | '&' | '"' | '\'' | '}' | ']')
}

fn redact_json_string_secrets(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == b'"' {
            let key_start = i + 1;
            let mut key_end = key_start;
            while key_end < bytes.len() && is_key_char(bytes[key_end] as char) {
                key_end += 1;
            }
            if key_end > key_start && key_end < bytes.len() && bytes[key_end] == b'"' {
                let key = &input[key_start..key_end];
                if is_credential_key(key) {
                    let mut p = key_end + 1;
                    while p < bytes.len() && bytes[p].is_ascii_whitespace() {
                        p += 1;
                    }
                    if p < bytes.len() && bytes[p] == b':' {
                        p += 1;
                        while p < bytes.len() && bytes[p].is_ascii_whitespace() {
                            p += 1;
                        }
                        if p < bytes.len() && bytes[p] == b'"' {
                            out.push_str(&input[i..=p]);
                            out.push_str(MASK);
                            let mut val = p + 1;
                            while val < bytes.len() {
                                if bytes[val] == b'\\' && val + 1 < bytes.len() {
                                    val += 2;
                                    continue;
                                }
                                if bytes[val] == b'"' {
                                    out.push('"');
                                    val += 1;
                                    break;
                                }
                                val += 1;
                            }
                            i = val;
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
        let ch = input[i..].chars().next().unwrap();
        if is_key_char(ch) {
            let start = i;
            while i < bytes.len() && is_key_char(bytes[i] as char) {
                i += 1;
            }
            let key = &input[start..i];
            let key_looks_secret = is_credential_key(key);

            let mut look = i;
            let mut has_closing_quote = false;
            if key_looks_secret && look < bytes.len() && bytes[look] == b'"' {
                has_closing_quote = true;
                look += 1;
            }
            while look < bytes.len() && matches!(bytes[look], b' ' | b'\t') {
                look += 1;
            }
            if key_looks_secret && look < bytes.len() && matches!(bytes[look], b'=' | b':') {
                let sep = bytes[look];
                look += 1;
                while look < bytes.len() && matches!(bytes[look], b' ' | b'\t') {
                    look += 1;
                }
                if matches!(sep, b':' | b'=')
                    && look < bytes.len()
                    && matches!(bytes[look], b'"' | b'\'')
                {
                    let quote = bytes[look];
                    out.push_str(key);
                    if has_closing_quote {
                        out.push('"');
                    }
                    out.push_str(&input[i + usize::from(has_closing_quote)..=look]);
                    out.push_str(MASK);
                    let mut val = look + 1;
                    while val < bytes.len() {
                        if bytes[val] == b'\\' && val + 1 < bytes.len() {
                            val += 2;
                            continue;
                        }
                        if bytes[val] == quote {
                            out.push(quote as char);
                            val += 1;
                            break;
                        }
                        val += 1;
                    }
                    i = val;
                    continue;
                }
                // Preserve optional "Bearer " prefix before redacting token value.
                let prefix_end = if look + 7 <= bytes.len()
                    && bytes[look..look + 7].eq_ignore_ascii_case(b"bearer ")
                {
                    look + 7
                } else {
                    look
                };
                // Skip if this is already a URL scheme separator (e.g. "token://").
                let is_scheme = sep == b':'
                    && look + 1 < bytes.len()
                    && bytes[look] == b'/'
                    && bytes[look + 1] == b'/';
                if !is_scheme && prefix_end < bytes.len() {
                    let first = input[prefix_end..].chars().next().unwrap();
                    if !is_value_terminator(first) {
                        out.push_str(key);
                        out.push_str(&input[i..prefix_end]);
                        out.push_str(MASK);
                        let mut val = prefix_end;
                        while val < bytes.len() {
                            let vc = input[val..].chars().next().unwrap();
                            if is_value_terminator(vc) {
                                break;
                            }
                            val += vc.len_utf8();
                        }
                        i = val;
                        continue;
                    }
                }
            }
            out.push_str(key);
            continue;
        }
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

fn redact_oplist_fragment(input: &str) -> String {
    const PREFIX: &str = "https://api.oplist.org/#";
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(pos) = rest.find(PREFIX) {
        out.push_str(&rest[..pos + PREFIX.len()]);
        out.push_str(MASK);
        let after = &rest[pos + PREFIX.len()..];
        let mut end = 0;
        for (idx, ch) in after.char_indices() {
            if is_value_terminator(ch) {
                end = idx;
                break;
            }
            end = idx + ch.len_utf8();
        }
        rest = &after[end..];
    }
    out.push_str(rest);
    out
}

fn redact_pairing_links(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    loop {
        let pair_pos = rest.find("mpt://pair/");
        let cloud_pos = rest.find("mpt://cloud/");
        let next = match (pair_pos, cloud_pos) {
            (Some(a), Some(b)) => {
                if a <= b {
                    Some((a, "mpt://pair/".len()))
                } else {
                    Some((b, "mpt://cloud/".len()))
                }
            }
            (Some(a), None) => Some((a, "mpt://pair/".len())),
            (None, Some(b)) => Some((b, "mpt://cloud/".len())),
            (None, None) => None,
        };
        let Some((pos, prefix_len)) = next else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..pos]);
        out.push_str("mpt://connection/");
        out.push_str(MASK);
        let after = &rest[pos + prefix_len..];
        let mut end = 0;
        for (idx, ch) in after.char_indices() {
            if !(ch.is_ascii_alphanumeric() || ch == '_' || ch == '-') {
                end = idx;
                break;
            }
            end = idx + ch.len_utf8();
        }
        rest = &after[end..];
    }
    out
}
