//! Secret redaction aligned with `MptLogRedactor.cs` and `AuditRedactor`.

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

/// Redacts credential-bearing key/value pairs, JSON string values, and `mpt://pair|cloud/...` links.
pub fn redact(input: &str) -> String {
    let step1 = redact_json_secrets(input);
    let step2 = redact_kv_secrets(&step1);
    redact_pairing_links(&step2)
}

fn ends_with_credential_word(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    CREDENTIAL_WORDS.iter().any(|word| lower.ends_with(word))
}

fn is_key_char(b: u8) -> bool {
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
                            let val_end = find_json_string_end(bytes, k + 1);
                            out.push_str(&input[i..=k]);
                            out.push_str("****\"");
                            i = val_end;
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

fn find_json_string_end(bytes: &[u8], start: usize) -> usize {
    let mut i = start;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i = (i + 2).min(bytes.len());
            continue;
        }
        if bytes[i] == b'"' {
            return i + 1;
        }
        i += 1;
    }
    bytes.len()
}

fn redact_kv_secrets(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;

    while i < bytes.len() {
        if is_key_char(bytes[i]) {
            let key_start = i;
            let mut j = i;
            while j < bytes.len() && is_key_char(bytes[j]) {
                j += 1;
            }
            let key = &input[key_start..j];
            if ends_with_credential_word(key) {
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
                    // Preserve optional "Bearer " prefix.
                    if bytes.len() >= k + 7
                        && bytes[k..k + 6].eq_ignore_ascii_case(b"bearer")
                        && bytes[k + 6].is_ascii_whitespace()
                    {
                        k += 6;
                        while k < bytes.len() && bytes[k].is_ascii_whitespace() {
                            k += 1;
                        }
                    }
                    let val_start = k;
                    while k < bytes.len()
                        && !matches!(
                            bytes[k],
                            b' ' | b'\t' | b'\r' | b'\n' | b';' | b',' | b'&' | b'"' | b'\'' | b'}' | b']'
                        )
                    {
                        k += 1;
                    }
                    if k > val_start {
                        out.push_str(&input[key_start..val_start]);
                        out.push_str("****");
                        i = k;
                        continue;
                    }
                    let _ = sep_start;
                }
            }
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
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(pos) = rest.find("mpt://") {
        out.push_str(&rest[..pos]);
        let after = &rest[pos + 6..];
        let matched_prefix = if after.starts_with("pair/") {
            Some("pair/")
        } else if after.starts_with("cloud/") {
            Some("cloud/")
        } else {
            None
        };
        if let Some(prefix) = matched_prefix {
            let token_start = &after[prefix.len()..];
            let len = token_start
                .bytes()
                .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-')
                .count();
            if len > 0 {
                out.push_str("mpt://connection/****");
                rest = &token_start[len..];
                continue;
            }
        }
        out.push_str("mpt://");
        rest = after;
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_tokens_passwords_json_and_links() {
        assert_eq!(redact("token=abc123 ok"), "token=**** ok");
        assert_eq!(
            redact("Authorization: Bearer eyJabc.def"),
            "Authorization: Bearer ****"
        );
        assert_eq!(
            redact(r#"{"adminPassword":"super-secret","ok":true}"#),
            r#"{"adminPassword":"****","ok":true}"#
        );
        assert_eq!(
            redact(r#"{"api-key": "k_123\"456"}"#),
            r#"{"api-key": "****"}"#
        );
        assert_eq!(
            redact("join mpt://pair/AbCdEf_123-456 now"),
            "join mpt://connection/**** now"
        );
        assert_eq!(
            redact("link mpt://cloud/xyz987"),
            "link mpt://connection/****"
        );
    }
}
