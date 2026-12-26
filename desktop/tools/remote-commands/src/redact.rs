/// Exact Rust port of `MyPowerTools.Abstractions.MptLogRedactor.Redact`.
///
/// Redacts:
/// 1. JSON string values whose key ends in a known credential word.
/// 2. `key=value` / `key: value` pairs (including optional `bearer ` prefix).
/// 3. `mpt://pair/...` and `mpt://cloud/...` connection links.
pub fn redact_secrets(value: &str) -> String {
    let after_json = redact_json_secrets(value);
    let after_kv = redact_kv_secrets(&after_json);
    redact_pairing_links(&after_kv)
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

fn ends_with_credential_word(ident: &str) -> bool {
    let lower = ident.to_ascii_lowercase();
    for word in CREDENTIAL_WORDS {
        if lower.ends_with(word) {
            return true;
        }
    }
    false
}

fn is_ident_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

fn redact_json_secrets(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] != b'"' {
            let ch = input[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }

        let key_start = i + 1;
        let mut j = key_start;
        while j < bytes.len() && is_ident_char(bytes[j]) {
            j += 1;
        }
        let key_end = j;
        if key_end > key_start
            && key_end < bytes.len()
            && bytes[key_end] == b'"'
            && ends_with_credential_word(&input[key_start..key_end])
        {
            let mut k = key_end + 1;
            while k < bytes.len() && bytes[k].is_ascii_whitespace() {
                k += 1;
            }
            if k < bytes.len() && bytes[k] == b':' {
                k += 1;
                while k < bytes.len() && bytes[k].is_ascii_whitespace() {
                    k += 1;
                }
                if k < bytes.len() && bytes[k] == b'"' {
                    let val_start = k + 1;
                    let mut v = val_start;
                    while v < bytes.len() {
                        if bytes[v] == b'\\' && v + 1 < bytes.len() {
                            v += 2;
                            continue;
                        }
                        if bytes[v] == b'"' {
                            break;
                        }
                        v += 1;
                    }
                    if v < bytes.len() && bytes[v] == b'"' {
                        out.push_str(&input[i..=k]);
                        out.push_str("****\"");
                        i = v + 1;
                        continue;
                    }
                }
            }
        }

        out.push('"');
        i += 1;
    }

    out
}

fn redact_kv_secrets(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;

    while i < bytes.len() {
        if !is_ident_char(bytes[i]) {
            let ch = input[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }

        let key_start = i;
        while i < bytes.len() && is_ident_char(bytes[i]) {
            i += 1;
        }
        let key_end = i;
        if !ends_with_credential_word(&input[key_start..key_end]) {
            out.push_str(&input[key_start..key_end]);
            continue;
        }

        let mut k = key_end;
        if k < bytes.len() && bytes[k] == b'"' {
            k += 1;
        }
        let sep_start = k;
        while k < bytes.len() && bytes[k].is_ascii_whitespace() {
            k += 1;
        }
        if k >= bytes.len() || (bytes[k] != b'=' && bytes[k] != b':') {
            out.push_str(&input[key_start..key_end]);
            i = key_end;
            continue;
        }
        k += 1;
        while k < bytes.len() && bytes[k].is_ascii_whitespace() {
            k += 1;
        }
        let sep_end = k;

        let mut val_start = k;
        if val_start + 7 <= bytes.len()
            && bytes[val_start..val_start + 6].eq_ignore_ascii_case(b"bearer")
            && bytes[val_start + 6].is_ascii_whitespace()
        {
            val_start += 6;
            while val_start < bytes.len() && bytes[val_start].is_ascii_whitespace() {
                val_start += 1;
            }
        }

        let mut val_end = val_start;
        while val_end < bytes.len() {
            let b = bytes[val_end];
            if b.is_ascii_whitespace()
                || matches!(b, b';' | b',' | b'&' | b'"' | b'\'' | b'}' | b']')
            {
                break;
            }
            val_end += 1;
        }

        if val_end > val_start {
            out.push_str(&input[key_start..sep_start]);
            out.push_str(&input[sep_start..sep_end]);
            out.push_str("****");
            i = val_end;
        } else {
            out.push_str(&input[key_start..key_end]);
            i = key_end;
        }
    }

    out
}

fn redact_pairing_links(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(pos) = rest.find("mpt://") {
        out.push_str(&rest[..pos]);
        let tail = &rest[pos..];
        let after_prefix = if let Some(stripped) = tail.strip_prefix("mpt://pair/") {
            Some(stripped)
        } else {
            tail.strip_prefix("mpt://cloud/")
        };

        if let Some(code_start) = after_prefix {
            let code_len = code_start
                .bytes()
                .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-')
                .count();
            if code_len > 0 {
                out.push_str("mpt://connection/****");
                rest = &code_start[code_len..];
                continue;
            }
        }

        out.push_str("mpt://");
        rest = &tail["mpt://".len()..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_json_kv_bearer_and_pairing_links() {
        let json_line = r#"{"adminPassword":"super-secret","host":"r743"}"#;
        assert_eq!(
            redact_secrets(json_line),
            r#"{"adminPassword":"****","host":"r743"}"#
        );

        let kv = "Authorization: Bearer abc123.xyz; X-Auth-Token=tok987&api-key: key_42";
        assert_eq!(
            redact_secrets(kv),
            "Authorization: ****; X-Auth-Token=****&api-key: ****"
        );

        let link = "pair using mpt://pair/AbC_123-xyz and mpt://cloud/Z99_end!";
        assert_eq!(
            redact_secrets(link),
            "pair using mpt://connection/**** and mpt://connection/****!"
        );
    }

    #[test]
    fn leaves_non_secret_output_unchanged() {
        let line = "INFO connected to r743 exitCode=0 bytes=128";
        assert_eq!(redact_secrets(line), line);
    }

    #[test]
    fn handles_utf8_safely() {
        let line = "密码错误 password=my_pw 中文提示";
        assert_eq!(redact_secrets(line), "密码错误 password=**** 中文提示");
    }
}
