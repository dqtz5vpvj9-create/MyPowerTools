/// Redacts credentials, tokens, passwords and `mpt://` connection codes from logs and error text.
/// Matches legacy `MyPowerTools.Abstractions.MptLogRedactor`.
pub fn redact_log(input: &str) -> String {
    let step1 = redact_json_secrets(input);
    let step2 = redact_kv_secrets(&step1);
    redact_connection_links(&step2)
}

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

fn ends_with_credential_word(ident: &str) -> bool {
    let lower = ident.to_ascii_lowercase();
    CREDENTIAL_WORDS.iter().any(|word| {
        if let Some(prefix) = lower.strip_suffix(word) {
            if prefix.is_empty() {
                return true;
            }
            // Match legacy `([A-Za-z0-9_-]*<word>\b)`: any preceding identifier chars are valid.
            prefix
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        } else {
            false
        }
    })
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

fn is_value_stop(b: u8) -> bool {
    b.is_ascii_whitespace() || matches!(b, b';' | b',' | b'&' | b'"' | b'\'' | b'}' | b']')
}

/// Redacts `"<prefix><credential>": "<escaped-value>"` JSON string properties.
fn redact_json_secrets(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == b'"' {
            let key_start = i + 1;
            let mut key_end = key_start;
            while key_end < bytes.len() && is_ident_byte(bytes[key_end]) {
                key_end += 1;
            }
            if key_end > key_start
                && key_end < bytes.len()
                && bytes[key_end] == b'"'
                && ends_with_credential_word(&input[key_start..key_end])
            {
                let mut pos = key_end + 1;
                while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
                    pos += 1;
                }
                if pos < bytes.len() && bytes[pos] == b':' {
                    pos += 1;
                    while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
                        pos += 1;
                    }
                    if pos < bytes.len() && bytes[pos] == b'"' {
                        let val_open = pos;
                        let mut val_pos = pos + 1;
                        let mut closed = false;
                        while val_pos < bytes.len() {
                            if bytes[val_pos] == b'\\' && val_pos + 1 < bytes.len() {
                                val_pos += 2;
                                continue;
                            }
                            if bytes[val_pos] == b'"' {
                                closed = true;
                                break;
                            }
                            val_pos += 1;
                        }
                        if closed {
                            out.push_str(&input[i..=val_open]);
                            out.push_str("****\"");
                            i = val_pos + 1;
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

/// Redacts `<prefix><credential>["] [=:] [Bearer ] <value>` shapes (including numeric JSON values).
fn redact_kv_secrets(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;

    while i < bytes.len() {
        if is_ident_byte(bytes[i]) && (i == 0 || !is_ident_byte(bytes[i - 1])) {
            let mut end = i;
            while end < bytes.len() && is_ident_byte(bytes[end]) {
                end += 1;
            }
            if ends_with_credential_word(&input[i..end]) {
                let mut pos = end;
                if pos < bytes.len() && bytes[pos] == b'"' {
                    pos += 1;
                }
                let sep_prefix_start = pos;
                while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
                    pos += 1;
                }
                if pos < bytes.len() && (bytes[pos] == b'=' || bytes[pos] == b':') {
                    pos += 1;
                    while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
                        pos += 1;
                    }
                    let mut after_bearer = pos;
                    if bytes[pos..].len() >= 7
                        && bytes[pos..pos + 6].eq_ignore_ascii_case(b"bearer")
                        && bytes[pos + 6].is_ascii_whitespace()
                    {
                        after_bearer = pos + 6;
                        while after_bearer < bytes.len() && bytes[after_bearer].is_ascii_whitespace()
                        {
                            after_bearer += 1;
                        }
                    }
                    if after_bearer < bytes.len() && !is_value_stop(bytes[after_bearer]) {
                        let mut val_end = after_bearer;
                        while val_end < bytes.len() && !is_value_stop(bytes[val_end]) {
                            val_end += 1;
                        }
                        if val_end > after_bearer {
                            out.push_str(&input[i..sep_prefix_start]);
                            out.push_str(&input[sep_prefix_start..after_bearer]);
                            out.push_str("****");
                            i = val_end;
                            continue;
                        }
                    }
                }
            }
            out.push_str(&input[i..end]);
            i = end;
            continue;
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

/// Redacts `mpt://pair/...`, `mpt://cloud/...`, `mpt://assistant/...`, `mpt://link/...`, `mpt://inbox/...`.
fn redact_connection_links(input: &str) -> String {
    const PREFIXES: &[&str] = &[
        "mpt://pair/",
        "mpt://cloud/",
        "mpt://assistant/",
        "mpt://link/",
        "mpt://inbox/",
    ];
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;

    while i < bytes.len() {
        let mut matched_len = 0usize;
        for prefix in PREFIXES {
            if input[i..].starts_with(prefix) {
                matched_len = prefix.len();
                break;
            }
        }
        if matched_len > 0 {
            let mut end = i + matched_len;
            while end < bytes.len()
                && (bytes[end].is_ascii_alphanumeric()
                    || bytes[end] == b'_'
                    || bytes[end] == b'-')
            {
                end += 1;
            }
            if end > i + matched_len {
                out.push_str("mpt://connection/****");
                i = end;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}
