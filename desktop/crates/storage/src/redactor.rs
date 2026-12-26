//! Pure-std log secret redaction matching `MyPowerTools.Abstractions.MptLogRedactor`.

/// Credential words from `MptLogRedactor.cs` (lowercase, longest-first where overlapping).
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
    "authorization",
    "secret-key",
    "secret_key",
    "secretkey",
    "access-key",
    "access_key",
    "accesskey",
    "api-key",
    "api_key",
    "apikey",
    "password",
    "passwd",
    "secret",
    "cookie",
    "token",
];

/// Redact credentials and pairing tokens from log/history/notification text.
///
/// Matches the three passes in `MptLogRedactor.Redact`:
/// 1. JSON string secrets (`"adminPassword": "..."`, `"api-key": "..."`, etc.).
/// 2. Key-value secrets (`token=abc`, `X-Auth-Token: Bearer xyz`, etc.).
/// 3. Pairing links (`mpt://pair/...` and `mpt://cloud/...` -> `mpt://connection/****`).
pub fn redact_log_message(value: &str) -> String {
    let pass1 = redact_json_secrets(value);
    let pass2 = redact_sensitive_kv(&pass1);
    redact_pairing_links(&pass2)
}

fn is_key_prefix_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn is_kv_value_stop(ch: char) -> bool {
    ch.is_whitespace() || matches!(ch, ';' | ',' | '&' | '"' | '\'' | '}' | ']')
}

fn ends_with_credential_word(key: &str) -> bool {
    let key_bytes = key.as_bytes();
    CREDENTIAL_WORDS.iter().any(|word| {
        let w = word.as_bytes();
        key_bytes.len() >= w.len() && key_bytes[key_bytes.len() - w.len()..].eq_ignore_ascii_case(w)
    })
}

fn skip_unicode_whitespace(s: &str, mut pos: usize) -> usize {
    while pos < s.len() {
        let ch = s[pos..].chars().next().unwrap();
        if !ch.is_whitespace() {
            break;
        }
        pos += ch.len_utf8();
    }
    pos
}

fn redact_json_secrets(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;

    while i < bytes.len() {
        if bytes[i] == b'"' {
            let start = i;
            let mut j = i + 1;
            while j < bytes.len() && is_key_prefix_byte(bytes[j]) {
                j += 1;
            }
            if j > i + 1 && j < bytes.len() && bytes[j] == b'"' {
                let key = &input[i + 1..j];
                if ends_with_credential_word(key) {
                    let after_key_quote = j + 1;
                    let colon_pos = skip_unicode_whitespace(input, after_key_quote);
                    if colon_pos < bytes.len() && bytes[colon_pos] == b':' {
                        let val_quote_pos = skip_unicode_whitespace(input, colon_pos + 1);
                        if val_quote_pos < bytes.len() && bytes[val_quote_pos] == b'"' {
                            let mut val_end = val_quote_pos + 1;
                            let mut closed = false;
                            while val_end < bytes.len() {
                                if bytes[val_end] == b'\\' {
                                    if val_end + 1 < bytes.len() {
                                        let next_ch = input[val_end + 1..].chars().next().unwrap();
                                        if next_ch == '\n' {
                                            // Match regex `.` (does not match newline).
                                            break;
                                        }
                                        val_end += 1 + next_ch.len_utf8();
                                    } else {
                                        break;
                                    }
                                } else if bytes[val_end] == b'"' {
                                    closed = true;
                                    break;
                                } else {
                                    val_end += 1;
                                }
                            }
                            if closed {
                                out.push_str(&input[start..=val_quote_pos]);
                                out.push_str("****\"");
                                i = val_end + 1;
                                continue;
                            }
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

fn redact_sensitive_kv(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;

    while i < bytes.len() {
        if is_key_prefix_byte(bytes[i]) {
            let start = i;
            let mut j = i;
            while j < bytes.len() && is_key_prefix_byte(bytes[j]) {
                j += 1;
            }
            let key = &input[start..j];
            // Word boundary after credential word (next byte must not be [A-Za-z0-9_]).
            let at_boundary = j == bytes.len() || !is_word_byte(bytes[j]);
            if at_boundary && ends_with_credential_word(key) {
                let mut sep_start = j;
                if sep_start < bytes.len() && bytes[sep_start] == b'"' {
                    sep_start += 1;
                }
                let eq_pos = skip_unicode_whitespace(input, sep_start);
                if eq_pos < bytes.len() && matches!(bytes[eq_pos], b'=' | b':') {
                    let after_sep = skip_unicode_whitespace(input, eq_pos + 1);
                    let mut val_start = after_sep;
                    // Optional case-insensitive `bearer\s+` prefix.
                    if bytes.len() >= val_start + 7
                        && bytes[val_start..val_start + 6].eq_ignore_ascii_case(b"bearer")
                    {
                        let ch_after = input[val_start + 6..].chars().next().unwrap();
                        if ch_after.is_whitespace() {
                            val_start = skip_unicode_whitespace(input, val_start + 6);
                        }
                    }
                    let mut val_end = val_start;
                    while val_end < bytes.len() {
                        let ch = input[val_end..].chars().next().unwrap();
                        if is_kv_value_stop(ch) {
                            break;
                        }
                        val_end += ch.len_utf8();
                    }
                    if val_end > val_start {
                        out.push_str(&input[start..after_sep]);
                        out.push_str("****");
                        i = val_end;
                        continue;
                    }
                }
            }
            // No match here; check if a shorter suffix inside this run could start later
            // is impossible because the run ended at j with the same ending. Copy the whole run.
            out.push_str(key);
            i = j;
            continue;
        }

        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

fn redact_pairing_links(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;

    while i < bytes.len() {
        if bytes[i..].starts_with(b"mpt://pair/") || bytes[i..].starts_with(b"mpt://cloud/") {
            let prefix_len = if bytes[i..].starts_with(b"mpt://pair/") {
                b"mpt://pair/".len()
            } else {
                b"mpt://cloud/".len()
            };
            let tok_start = i + prefix_len;
            let mut tok_end = tok_start;
            while tok_end < bytes.len() && is_key_prefix_byte(bytes[tok_end]) {
                tok_end += 1;
            }
            if tok_end > tok_start {
                out.push_str("mpt://connection/****");
                i = tok_end;
                continue;
            }
        }

        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_json_kv_and_pairing_links() {
        assert_eq!(
            redact_log_message(r#"{"adminPassword":"s3\"cr3t","ok":true}"#),
            r#"{"adminPassword":"****","ok":true}"#
        );
        assert_eq!(
            redact_log_message(r#"{"api-key": "abc", "emptySecret": ""}"#),
            r#"{"api-key": "****", "emptySecret": "****"}"#
        );
        assert_eq!(
            redact_log_message("X-Auth-Token: Bearer eyJ.123.456; next=ok"),
            "X-Auth-Token: ****; next=ok"
        );
        assert_eq!(
            redact_log_message("refresh_token=r1&access-key=k2&peer-token=p3"),
            "refresh_token=****&access-key=****&peer-token=****"
        );
        assert_eq!(
            redact_log_message("connect mpt://pair/AbC_123-xy and mpt://cloud/room9"),
            "connect mpt://connection/**** and mpt://connection/****"
        );
        assert_eq!(redact_log_message("tokenized=keep"), "tokenized=keep");
        assert_eq!(
            redact_log_message("你好 password=中文秘密 end"),
            "你好 password=**** end"
        );
    }
}
