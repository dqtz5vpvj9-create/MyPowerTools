//! Strict JSON parser enforcing no comments, no trailing commas, no duplicate object keys,
//! and a bounded nesting depth (mirroring .NET `JsonDocumentOptions`).

use serde_json::{Map, Number, Value};

/// Errors produced by [`parse_strict_json`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StrictJsonError {
    Empty,
    TrailingContent,
    MaxDepthExceeded,
    DuplicateKey(String),
    InvalidSyntax(String),
}

impl std::fmt::Display for StrictJsonError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => f.write_str("JSON input is empty"),
            Self::TrailingContent => f.write_str("unexpected trailing content after JSON value"),
            Self::MaxDepthExceeded => f.write_str("JSON nesting depth exceeded maximum allowed"),
            Self::DuplicateKey(key) => write!(f, "duplicate JSON object key: {key}"),
            Self::InvalidSyntax(msg) => write!(f, "invalid JSON syntax: {msg}"),
        }
    }
}

impl std::error::Error for StrictJsonError {}

/// Parses strict RFC 8259 JSON, rejecting comments, trailing commas, duplicate object
/// keys, and nesting deeper than `max_depth`. Strips an optional leading UTF-8 BOM.
pub fn parse_strict_json(raw: &str, max_depth: usize) -> Result<Value, StrictJsonError> {
    let text = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let mut parser = Parser {
        bytes: text.as_bytes(),
        text,
        pos: 0,
        max_depth,
    };
    parser.skip_ws();
    if parser.pos >= parser.bytes.len() {
        return Err(StrictJsonError::Empty);
    }
    let value = parser.parse_value(0)?;
    parser.skip_ws();
    if parser.pos != parser.bytes.len() {
        return Err(StrictJsonError::TrailingContent);
    }
    Ok(value)
}

/// Parses strict JSON and requires the root value to be a JSON object.
pub fn parse_strict_object(
    raw: &str,
    max_depth: usize,
) -> Result<Map<String, Value>, StrictJsonError> {
    match parse_strict_json(raw, max_depth)? {
        Value::Object(map) => Ok(map),
        _ => Err(StrictJsonError::InvalidSyntax(
            "root must be a JSON object".to_owned(),
        )),
    }
}

/// Requires an object to contain the exact set of keys in `expected`.
pub fn has_exact_keys(map: &Map<String, Value>, expected: &[&str]) -> bool {
    map.len() == expected.len() && expected.iter().all(|k| map.contains_key(*k))
}

/// Returns `true` if every key in `map` is listed in `allowed`.
pub fn find_disallowed_key<'a>(map: &'a Map<String, Value>, allowed: &[&str]) -> Option<&'a str> {
    map.keys()
        .map(String::as_str)
        .find(|key| !allowed.contains(key))
}

struct Parser<'a> {
    bytes: &'a [u8],
    text: &'a str,
    pos: usize,
    max_depth: usize,
}

impl<'a> Parser<'a> {
    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() {
            match self.bytes[self.pos] {
                b' ' | b'\t' | b'\r' | b'\n' => self.pos += 1,
                _ => break,
            }
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn parse_value(&mut self, depth: usize) -> Result<Value, StrictJsonError> {
        self.skip_ws();
        let ch = self
            .peek()
            .ok_or_else(|| StrictJsonError::InvalidSyntax("unexpected EOF".to_owned()))?;
        match ch {
            b'{' => self.parse_object(depth + 1),
            b'[' => self.parse_array(depth + 1),
            b'"' => self.parse_string().map(Value::String),
            b't' => self.parse_literal(b"true", Value::Bool(true)),
            b'f' => self.parse_literal(b"false", Value::Bool(false)),
            b'n' => self.parse_literal(b"null", Value::Null),
            b'-' | b'0'..=b'9' => self.parse_number().map(Value::Number),
            _ => Err(StrictJsonError::InvalidSyntax(format!(
                "unexpected byte 0x{ch:02x} at offset {}",
                self.pos
            ))),
        }
    }

    fn parse_object(&mut self, depth: usize) -> Result<Value, StrictJsonError> {
        if depth > self.max_depth {
            return Err(StrictJsonError::MaxDepthExceeded);
        }
        self.pos += 1; // '{'
        self.skip_ws();
        let mut map = Map::new();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(Value::Object(map));
        }
        loop {
            self.skip_ws();
            if self.peek() != Some(b'"') {
                return Err(StrictJsonError::InvalidSyntax(
                    "expected object key string".to_owned(),
                ));
            }
            let key = self.parse_string()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err(StrictJsonError::InvalidSyntax("expected ':'".to_owned()));
            }
            self.pos += 1;
            let value = self.parse_value(depth)?;
            if map.contains_key(&key) {
                return Err(StrictJsonError::DuplicateKey(key));
            }
            map.insert(key, value);
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                    self.skip_ws();
                    if self.peek() == Some(b'}') {
                        return Err(StrictJsonError::InvalidSyntax(
                            "trailing comma in object".to_owned(),
                        ));
                    }
                }
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(Value::Object(map));
                }
                _ => {
                    return Err(StrictJsonError::InvalidSyntax(
                        "expected ',' or '}'".to_owned(),
                    ));
                }
            }
        }
    }

    fn parse_array(&mut self, depth: usize) -> Result<Value, StrictJsonError> {
        if depth > self.max_depth {
            return Err(StrictJsonError::MaxDepthExceeded);
        }
        self.pos += 1; // '['
        self.skip_ws();
        let mut items = Vec::new();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(Value::Array(items));
        }
        loop {
            items.push(self.parse_value(depth)?);
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                    self.skip_ws();
                    if self.peek() == Some(b']') {
                        return Err(StrictJsonError::InvalidSyntax(
                            "trailing comma in array".to_owned(),
                        ));
                    }
                }
                Some(b']') => {
                    self.pos += 1;
                    return Ok(Value::Array(items));
                }
                _ => {
                    return Err(StrictJsonError::InvalidSyntax(
                        "expected ',' or ']'".to_owned(),
                    ));
                }
            }
        }
    }

    fn parse_string(&mut self) -> Result<String, StrictJsonError> {
        let start = self.pos;
        self.pos += 1; // '"'
        while self.pos < self.bytes.len() {
            match self.bytes[self.pos] {
                b'"' => {
                    self.pos += 1;
                    let slice = &self.text[start..self.pos];
                    return serde_json::from_str::<String>(slice)
                        .map_err(|e| StrictJsonError::InvalidSyntax(e.to_string()));
                }
                b'\\' => {
                    if self.pos + 1 >= self.bytes.len() {
                        return Err(StrictJsonError::InvalidSyntax(
                            "unterminated escape sequence".to_owned(),
                        ));
                    }
                    let esc = self.bytes[self.pos + 1];
                    match esc {
                        b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => {
                            self.pos += 2;
                        }
                        b'u' => {
                            if self.pos + 6 > self.bytes.len()
                                || !self.bytes[self.pos + 2..self.pos + 6]
                                    .iter()
                                    .all(|b| b.is_ascii_hexdigit())
                            {
                                return Err(StrictJsonError::InvalidSyntax(
                                    "invalid unicode escape sequence".to_owned(),
                                ));
                            }
                            self.pos += 6;
                        }
                        _ => {
                            return Err(StrictJsonError::InvalidSyntax(
                                "invalid escape character".to_owned(),
                            ));
                        }
                    }
                }
                0x00..=0x1f => {
                    return Err(StrictJsonError::InvalidSyntax(
                        "unescaped control character in string".to_owned(),
                    ));
                }
                _ => self.pos += 1,
            }
        }
        Err(StrictJsonError::InvalidSyntax(
            "unterminated string".to_owned(),
        ))
    }

    fn parse_literal(&mut self, expected: &[u8], value: Value) -> Result<Value, StrictJsonError> {
        if self.bytes[self.pos..].starts_with(expected) {
            self.pos += expected.len();
            Ok(value)
        } else {
            Err(StrictJsonError::InvalidSyntax("invalid literal".to_owned()))
        }
    }

    fn parse_number(&mut self) -> Result<Number, StrictJsonError> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek() {
            Some(b'0') => self.pos += 1,
            Some(b'1'..=b'9') => {
                self.pos += 1;
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => return Err(StrictJsonError::InvalidSyntax("invalid number".to_owned())),
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            let frac_start = self.pos;
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
            if self.pos == frac_start {
                return Err(StrictJsonError::InvalidSyntax(
                    "invalid fraction".to_owned(),
                ));
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            let exp_start = self.pos;
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
            if self.pos == exp_start {
                return Err(StrictJsonError::InvalidSyntax(
                    "invalid exponent".to_owned(),
                ));
            }
        }
        let slice = &self.text[start..self.pos];
        serde_json::from_str::<Number>(slice)
            .map_err(|e| StrictJsonError::InvalidSyntax(e.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_duplicates_comments_trailing_commas_and_excess_depth() {
        assert!(parse_strict_object(r#"{"a":1,"b":{"c":true}}"#, 8).is_ok());
        assert_eq!(
            parse_strict_object(r#"{"a":1,"a":2}"#, 8),
            Err(StrictJsonError::DuplicateKey("a".to_owned()))
        );
        assert!(parse_strict_object(r#"{"a":1,}"#, 8).is_err());
        assert!(parse_strict_object(r#"{"a":1 /* comment */}"#, 8).is_err());
        assert!(parse_strict_object(r#"{"a":1} trailing"#, 8).is_err());
        assert_eq!(
            parse_strict_object(r#"{"a":{"b":{"c":1}}}"#, 2),
            Err(StrictJsonError::MaxDepthExceeded)
        );
        assert!(parse_strict_object("\u{feff}{\"ok\":true}", 4).is_ok());
        assert!(parse_strict_object(r#"{"a":"\"é"}"#, 4).is_ok());
        assert!(parse_strict_object(r#"{"a":"\é"}"#, 4).is_err());
        assert!(parse_strict_object(r#"{"a":"\"#, 4).is_err());
        assert!(parse_strict_object(r#"{"a":"\u12"}"#, 4).is_err());
        assert!(parse_strict_object(r#"{"a":"\u0041"}"#, 4).is_ok());
    }
}
