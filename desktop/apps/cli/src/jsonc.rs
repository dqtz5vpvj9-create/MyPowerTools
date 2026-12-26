//! JSONC preprocessing (comments + trailing commas) matching `PackageReader.cs` JSON options.

use serde_json::{Map, Value};

/// Parses JSON or JSONC (skipping `//` and `/* ... */` comments and trailing commas).
pub fn parse_jsonc(input: &str) -> Result<Value, serde_json::Error> {
    let trimmed = input.strip_prefix('\u{feff}').unwrap_or(input);
    let cleaned = strip_comments_and_trailing_commas(trimmed);
    serde_json::from_str(&cleaned)
}

/// Looks up a field in a JSON object using ASCII case-insensitive key matching.
pub fn get_ci<'a>(obj: &'a Map<String, Value>, key: &str) -> Option<&'a Value> {
    if let Some(val) = obj.get(key) {
        return Some(val);
    }
    obj.iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v)
}

/// Looks up a string field in a JSON object using ASCII case-insensitive key matching.
pub fn get_str_ci<'a>(obj: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    get_ci(obj, key).and_then(Value::as_str)
}

/// Returns true if an object contains a key matching `key` case-insensitively.
pub fn contains_key_ci(obj: &Map<String, Value>, key: &str) -> bool {
    get_ci(obj, key).is_some()
}

/// Removes a key matching `key` case-insensitively.
pub fn remove_key_ci(obj: &mut Map<String, Value>, key: &str) -> Option<Value> {
    let exact = obj
        .keys()
        .find(|k| k.eq_ignore_ascii_case(key))
        .cloned()?;
    obj.remove(&exact)
}

/// Strips `//` line comments, `/* ... */` block comments, and trailing commas before `}` or `]`,
/// preserving all characters inside quoted JSON strings.
pub fn strip_comments_and_trailing_commas(input: &str) -> String {
    let no_comments = strip_comments(input);
    strip_trailing_commas(&no_comments)
}

fn strip_comments(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    let mut in_string = false;

    while i < bytes.len() {
        let b = bytes[i];
        if in_string {
            if b == b'\\' && i + 1 < bytes.len() {
                out.push('\\');
                let ch = input[i + 1..].chars().next().unwrap();
                out.push(ch);
                i += 1 + ch.len_utf8();
                continue;
            }
            if b == b'"' {
                in_string = false;
            }
            let ch = input[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }

        if b == b'"' {
            in_string = true;
            out.push('"');
            i += 1;
            continue;
        }

        if b == b'/' && i + 1 < bytes.len() {
            if bytes[i + 1] == b'/' {
                i += 2;
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            if bytes[i + 1] == b'*' {
                i += 2;
                while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(bytes.len());
                continue;
            }
        }

        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

fn strip_trailing_commas(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    let mut in_string = false;

    while i < bytes.len() {
        let b = bytes[i];
        if in_string {
            if b == b'\\' && i + 1 < bytes.len() {
                out.push('\\');
                let ch = input[i + 1..].chars().next().unwrap();
                out.push(ch);
                i += 1 + ch.len_utf8();
                continue;
            }
            if b == b'"' {
                in_string = false;
            }
            let ch = input[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }

        if b == b'"' {
            in_string = true;
            out.push('"');
            i += 1;
            continue;
        }

        if b == b',' {
            let mut look = i + 1;
            while look < bytes.len() && bytes[look].is_ascii_whitespace() {
                look += 1;
            }
            if look < bytes.len() && (bytes[look] == b'}' || bytes[look] == b']') {
                i += 1;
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
    fn parses_jsonc_with_comments_bom_and_trailing_commas() {
        let raw = "\u{feff}{ /* header */ \"ID\": \"changed\", \"url\": \"http://127.0.0.1:8080/a//b\", // tail\n \"arr\": [1, 2,], }";
        let value = parse_jsonc(raw).unwrap();
        let obj = value.as_object().unwrap();
        assert_eq!(get_str_ci(obj, "id"), Some("changed"));
        assert_eq!(get_str_ci(obj, "url"), Some("http://127.0.0.1:8080/a//b"));
        assert_eq!(obj["arr"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn rejects_truncated_json() {
        assert!(parse_jsonc("{").is_err());
    }
}
