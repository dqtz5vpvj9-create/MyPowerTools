//! Strict, zero-dependency RFC 8259 JSON parser and deterministic serializer.

use std::collections::BTreeMap;
use std::fmt;

const MAX_NESTING_DEPTH: usize = 128;

/// Owned JSON value with deterministic sorted object keys (`BTreeMap`).
#[derive(Clone, Debug, PartialEq)]
pub enum JsonValue {
    Null,
    Bool(bool),
    Number(f64),
    String(String),
    Array(Vec<JsonValue>),
    Object(BTreeMap<String, JsonValue>),
}

/// JSON parse failure with byte offset.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JsonError {
    pub offset: usize,
    pub message: String,
}

impl fmt::Display for JsonError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "JSON error at byte {}: {}", self.offset, self.message)
    }
}

impl std::error::Error for JsonError {}

impl JsonValue {
    /// Parses a complete UTF-8 JSON document, rejecting trailing tokens and UTF-8 BOM only if stripped explicitly.
    pub fn parse(input: &str) -> Result<Self, JsonError> {
        let stripped = input.strip_prefix('\u{feff}').unwrap_or(input);
        let mut parser = Parser {
            bytes: stripped.as_bytes(),
            pos: 0,
            depth: 0,
        };
        parser.skip_ws();
        let value = parser.parse_value()?;
        parser.skip_ws();
        if parser.pos != parser.bytes.len() {
            return Err(parser.err("unexpected trailing content"));
        }
        Ok(value)
    }

    /// Parses a JSON document strictly without stripping a UTF-8 BOM.
    pub fn parse_strict(input: &str) -> Result<Self, JsonError> {
        let mut parser = Parser {
            bytes: input.as_bytes(),
            pos: 0,
            depth: 0,
        };
        parser.skip_ws();
        let value = parser.parse_value()?;
        parser.skip_ws();
        if parser.pos != parser.bytes.len() {
            return Err(parser.err("unexpected trailing content"));
        }
        Ok(value)
    }

    /// Renders compact canonical JSON.
    pub fn to_json_compact(&self) -> String {
        let mut out = String::new();
        write_value(self, &mut out, None, 0);
        out
    }

    /// Renders 2-space indented canonical JSON with trailing newline omitted.
    pub fn to_json_pretty(&self) -> String {
        let mut out = String::new();
        write_value(self, &mut out, Some(2), 0);
        out
    }

    pub fn as_object(&self) -> Option<&BTreeMap<String, JsonValue>> {
        match self {
            Self::Object(map) => Some(map),
            _ => None,
        }
    }

    pub fn as_array(&self) -> Option<&[JsonValue]> {
        match self {
            Self::Array(items) => Some(items),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(b) => Some(*b),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Number(n) if n.is_finite() => Some(*n),
            _ => None,
        }
    }

    pub fn as_u64(&self) -> Option<u64> {
        match self {
            Self::Number(n) if n.is_finite() && *n >= 0.0 && n.fract() == 0.0 && *n < u64::MAX as f64 => {
                // Note: numbers above 2^53 may lose precision in f64; callers requiring exact
                // 64-bit integers should prefer integer fields stored within safe range or strings.
                Some(*n as u64)
            }
            _ => None,
        }
    }

    pub fn as_u32(&self) -> Option<u32> {
        self.as_u64().and_then(|v| u32::try_from(v).ok())
    }

    pub fn get(&self, key: &str) -> Option<&JsonValue> {
        self.as_object().and_then(|m| m.get(key))
    }

    pub fn from_u64(v: u64) -> Self {
        Self::Number(v as f64)
    }

    pub fn from_usize(v: usize) -> Self {
        Self::Number(v as f64)
    }

    pub fn from_f64(v: f64) -> Self {
        if v.is_finite() {
            Self::Number(v)
        } else {
            Self::Null
        }
    }

    pub fn from_opt_f64(v: Option<f64>) -> Self {
        match v {
            Some(n) if n.is_finite() => Self::Number(n),
            _ => Self::Null,
        }
    }

    pub fn from_opt_u64(v: Option<u64>) -> Self {
        match v {
            Some(n) => Self::Number(n as f64),
            None => Self::Null,
        }
    }

    pub fn from_opt_i64(v: Option<i64>) -> Self {
        match v {
            Some(n) => Self::Number(n as f64),
            None => Self::Null,
        }
    }

    pub fn from_opt_str(v: Option<&str>) -> Self {
        match v {
            Some(s) => Self::String(s.to_owned()),
            None => Self::Null,
        }
    }
}

/// Convenience helper for building JSON objects cleanly.
pub struct JsonObj(BTreeMap<String, JsonValue>);

impl JsonObj {
    pub fn new() -> Self {
        Self(BTreeMap::new())
    }

    pub fn insert(mut self, key: impl Into<String>, value: JsonValue) -> Self {
        self.0.insert(key.into(), value);
        self
    }

    pub fn build(self) -> JsonValue {
        JsonValue::Object(self.0)
    }
}

impl Default for JsonObj {
    fn default() -> Self {
        Self::new()
    }
}

struct Parser<'a> {
    bytes: &'a [u8],
    pos: usize,
    depth: usize,
}

impl<'a> Parser<'a> {
    fn err(&self, message: impl Into<String>) -> JsonError {
        JsonError {
            offset: self.pos,
            message: message.into(),
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn next(&mut self) -> Option<u8> {
        let b = self.peek()?;
        self.pos += 1;
        Some(b)
    }

    fn skip_ws(&mut self) {
        while let Some(b) = self.peek() {
            if matches!(b, b' ' | b'\t' | b'\n' | b'\r') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn parse_value(&mut self) -> Result<JsonValue, JsonError> {
        self.skip_ws();
        let Some(b) = self.peek() else {
            return Err(self.err("unexpected end of input"));
        };
        match b {
            b'n' => {
                self.expect_bytes(b"null")?;
                Ok(JsonValue::Null)
            }
            b't' => {
                self.expect_bytes(b"true")?;
                Ok(JsonValue::Bool(true))
            }
            b'f' => {
                self.expect_bytes(b"false")?;
                Ok(JsonValue::Bool(false))
            }
            b'"' => self.parse_string().map(JsonValue::String),
            b'[' => self.parse_array(),
            b'{' => self.parse_object(),
            b'-' | b'0'..=b'9' => self.parse_number(),
            _ => Err(self.err(format!("unexpected byte 0x{b:02x}"))),
        }
    }

    fn expect_bytes(&mut self, expected: &[u8]) -> Result<(), JsonError> {
        let end = self.pos + expected.len();
        if self.bytes.get(self.pos..end) == Some(expected) {
            self.pos = end;
            Ok(())
        } else {
            Err(self.err(format!(
                "expected literal '{}'",
                String::from_utf8_lossy(expected)
            )))
        }
    }

    fn parse_array(&mut self) -> Result<JsonValue, JsonError> {
        self.depth += 1;
        if self.depth > MAX_NESTING_DEPTH {
            return Err(self.err("maximum nesting depth exceeded"));
        }
        self.pos += 1; // '['
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.pos += 1;
            self.depth -= 1;
            return Ok(JsonValue::Array(items));
        }
        loop {
            items.push(self.parse_value()?);
            self.skip_ws();
            match self.next() {
                Some(b',') => continue,
                Some(b']') => {
                    self.depth -= 1;
                    return Ok(JsonValue::Array(items));
                }
                _ => return Err(self.err("expected ',' or ']' in array")),
            }
        }
    }

    fn parse_object(&mut self) -> Result<JsonValue, JsonError> {
        self.depth += 1;
        if self.depth > MAX_NESTING_DEPTH {
            return Err(self.err("maximum nesting depth exceeded"));
        }
        self.pos += 1; // '{'
        let mut map = BTreeMap::new();
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            self.depth -= 1;
            return Ok(JsonValue::Object(map));
        }
        loop {
            self.skip_ws();
            if self.peek() != Some(b'"') {
                return Err(self.err("expected string object key"));
            }
            let key = self.parse_string()?;
            self.skip_ws();
            if self.next() != Some(b':') {
                return Err(self.err("expected ':' after object key"));
            }
            let val = self.parse_value()?;
            map.insert(key, val);
            self.skip_ws();
            match self.next() {
                Some(b',') => continue,
                Some(b'}') => {
                    self.depth -= 1;
                    return Ok(JsonValue::Object(map));
                }
                _ => return Err(self.err("expected ',' or '}' in object")),
            }
        }
    }

    fn parse_string(&mut self) -> Result<String, JsonError> {
        self.pos += 1; // '"'
        let mut buf = Vec::new();
        while let Some(b) = self.next() {
            match b {
                b'"' => {
                    return String::from_utf8(buf)
                        .map_err(|_| self.err("invalid UTF-8 sequence in string"));
                }
                0x00..=0x1f => return Err(self.err("unescaped control character in string")),
                b'\\' => {
                    let esc = self
                        .next()
                        .ok_or_else(|| self.err("unterminated escape sequence"))?;
                    match esc {
                        b'"' => buf.push(b'"'),
                        b'\\' => buf.push(b'\\'),
                        b'/' => buf.push(b'/'),
                        b'b' => buf.push(0x08),
                        b'f' => buf.push(0x0c),
                        b'n' => buf.push(b'\n'),
                        b'r' => buf.push(b'\r'),
                        b't' => buf.push(b'\t'),
                        b'u' => {
                            let code = self.parse_hex4()?;
                            let ch = if (0xd800..=0xdbff).contains(&code) {
                                if self.next() != Some(b'\\') || self.next() != Some(b'u') {
                                    return Err(self.err("missing low surrogate pair"));
                                }
                                let low = self.parse_hex4()?;
                                if !(0xdc00..=0xdfff).contains(&low) {
                                    return Err(self.err("invalid low surrogate code unit"));
                                }
                                let high_bits = u32::from(code - 0xd800) << 10;
                                let low_bits = u32::from(low - 0xdc00);
                                let combined = 0x1_0000 + high_bits + low_bits;
                                char::from_u32(combined)
                                    .ok_or_else(|| self.err("invalid unicode scalar value"))?
                            } else if (0xdc00..=0xdfff).contains(&code) {
                                return Err(self.err("unexpected lone low surrogate"));
                            } else {
                                char::from_u32(u32::from(code))
                                    .ok_or_else(|| self.err("invalid unicode scalar value"))?
                            };
                            let mut enc = [0u8; 4];
                            buf.extend_from_slice(ch.encode_utf8(&mut enc).as_bytes());
                        }
                        _ => return Err(self.err(format!("invalid escape '\\{}'", esc as char))),
                    }
                }
                _ => buf.push(b),
            }
        }
        Err(self.err("unterminated string"))
    }

    fn parse_hex4(&mut self) -> Result<u16, JsonError> {
        let mut val = 0u16;
        for _ in 0..4 {
            let b = self
                .next()
                .ok_or_else(|| self.err("truncated \\uXXXX escape"))?;
            let digit = match b {
                b'0'..=b'9' => u16::from(b - b'0'),
                b'a'..=b'f' => u16::from(b - b'a' + 10),
                b'A'..=b'F' => u16::from(b - b'A' + 10),
                _ => return Err(self.err("invalid hex digit in \\uXXXX escape")),
            };
            val = (val << 4) | digit;
        }
        Ok(val)
    }

    fn parse_number(&mut self) -> Result<JsonValue, JsonError> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.next() {
            Some(b'0') => {
                if matches!(self.peek(), Some(b'0'..=b'9')) {
                    return Err(self.err("leading zero in number"));
                }
            }
            Some(b'1'..=b'9') => {
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => return Err(self.err("invalid number")),
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            let frac_start = self.pos;
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
            if self.pos == frac_start {
                return Err(self.err("expected digit after decimal point"));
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
                return Err(self.err("expected digit in exponent"));
            }
        }
        let text = std::str::from_utf8(&self.bytes[start..self.pos])
            .map_err(|_| self.err("invalid UTF-8 in number"))?;
        let number = text
            .parse::<f64>()
            .map_err(|_| self.err("number out of range"))?;
        if !number.is_finite() {
            return Err(self.err("non-finite JSON number"));
        }
        Ok(JsonValue::Number(number))
    }
}

fn write_value(value: &JsonValue, out: &mut String, indent: Option<usize>, depth: usize) {
    match value {
        JsonValue::Null => out.push_str("null"),
        JsonValue::Bool(true) => out.push_str("true"),
        JsonValue::Bool(false) => out.push_str("false"),
        JsonValue::Number(n) => {
            if !n.is_finite() {
                out.push_str("null");
            } else if *n == 0.0 {
                out.push('0');
            } else if n.fract() == 0.0 && n.abs() < 9_007_199_254_740_992.0 {
                out.push_str(&format!("{n:.0}"));
            } else {
                out.push_str(&format!("{n}"));
            }
        }
        JsonValue::String(s) => write_escaped_string(s, out),
        JsonValue::Array(items) => {
            if items.is_empty() {
                out.push_str("[]");
                return;
            }
            out.push('[');
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                if let Some(step) = indent {
                    out.push('\n');
                    push_spaces(out, (depth + 1) * step);
                }
                write_value(item, out, indent, depth + 1);
            }
            if let Some(step) = indent {
                out.push('\n');
                push_spaces(out, depth * step);
            }
            out.push(']');
        }
        JsonValue::Object(map) => {
            if map.is_empty() {
                out.push_str("{}");
                return;
            }
            out.push('{');
            for (idx, (key, val)) in map.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                if let Some(step) = indent {
                    out.push('\n');
                    push_spaces(out, (depth + 1) * step);
                }
                write_escaped_string(key, out);
                out.push(':');
                if indent.is_some() {
                    out.push(' ');
                }
                write_value(val, out, indent, depth + 1);
            }
            if let Some(step) = indent {
                out.push('\n');
                push_spaces(out, depth * step);
            }
            out.push('}');
        }
    }
}

fn push_spaces(out: &mut String, count: usize) {
    for _ in 0..count {
        out.push(' ');
    }
}

fn write_escaped_string(s: &str, out: &mut String) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Parses a JSON Lines stream, ignoring blank lines and returning line numbers on errors.
pub fn parse_jsonl(input: &str) -> Result<Vec<JsonValue>, JsonError> {
    let mut values = Vec::new();
    let stripped = input.strip_prefix('\u{feff}').unwrap_or(input);
    for (idx, line) in stripped.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let val = JsonValue::parse_strict(trimmed).map_err(|e| JsonError {
            offset: e.offset,
            message: format!("line {}: {}", idx + 1, e.message),
        })?;
        values.push(val);
    }
    Ok(values)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_nested_objects_and_escapes() {
        let src = "{\"b\":[1,-2.5,true,false,null],\"a\":\"hi\\n\\\"\\u4e2d\\uD83D\\uDE00\"}";
        let parsed = JsonValue::parse(src).expect("valid json");
        let reparsed = JsonValue::parse(&parsed.to_json_pretty()).expect("pretty round trip");
        assert_eq!(parsed, reparsed);
        assert_eq!(parsed.get("a").and_then(JsonValue::as_str), Some("hi\n\"中😀"));
    }

    #[test]
    fn rejects_invalid_json_forms() {
        for bad in ["", "{", "01", "1.", "1e", "\"\\u12\"", "true false", "\"\n\""] {
            assert!(JsonValue::parse_strict(bad).is_err(), "should reject {bad:?}");
        }
    }

    #[test]
    fn parses_jsonl_skipping_blank_lines() {
        let lines = "\n{\"n\":1}\n\n{\"n\":2}\n";
        let values = parse_jsonl(lines).expect("valid jsonl");
        assert_eq!(values.len(), 2);
        assert_eq!(values[0].get("n").and_then(JsonValue::as_u64), Some(1));
        assert_eq!(values[1].get("n").and_then(JsonValue::as_u64), Some(2));
    }
}
