//! Display-only connection code preview matching `ConnectionCodePreview.cs`
//! and `LinkCode.Decode` rules. Secrets (`token`, `key`, `password`, `inbox`)
//! are never returned or displayed.

use serde_json::Value;

pub const PAIR_PREFIX: &str = "mpt://pair/";
pub const CLOUD_PREFIX: &str = "mpt://cloud/";
pub const ASSISTANT_PREFIX: &str = "mpt://assistant/";
pub const ASSISTANT_LEGACY_PREFIX: &str = "mpt://link/";

const MAX_PAIR_LEN: usize = 4096;
const MAX_CLOUD_LEN: usize = 16384;
const MAX_ASSISTANT_LEN: usize = 16384;
const MAX_FIELD_LEN: usize = 120;

/// Kind of connection code recognized from user input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodeKind {
    Pair,
    AssistantLink,
    Cloud,
}

/// Safe, secret-free description of an external connection code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodePreview {
    pub kind: Option<CodeKind>,
    pub valid: bool,
    pub message: String,
}

/// Identifies a code prefix without exposing its payload.
pub fn detect_code_kind(code: &str) -> Option<CodeKind> {
    let trimmed = code.trim();
    if trimmed.starts_with(PAIR_PREFIX) {
        Some(CodeKind::Pair)
    } else if trimmed.starts_with(ASSISTANT_PREFIX) || trimmed.starts_with(ASSISTANT_LEGACY_PREFIX)
    {
        Some(CodeKind::AssistantLink)
    } else if trimmed.starts_with(CLOUD_PREFIX) {
        Some(CodeKind::Cloud)
    } else {
        None
    }
}

/// Returns a display-safe Chinese description for a pasted connection code.
/// Returns `None` when the input is empty or whitespace.
pub fn describe(code: &str) -> Option<CodePreview> {
    let trimmed = code.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with(PAIR_PREFIX) {
        return Some(describe_pair(trimmed));
    }
    if trimmed.starts_with(ASSISTANT_PREFIX) || trimmed.starts_with(ASSISTANT_LEGACY_PREFIX) {
        return Some(describe_assistant(trimmed));
    }
    if trimmed.starts_with(CLOUD_PREFIX) {
        return Some(describe_cloud(trimmed));
    }
    Some(CodePreview {
        kind: None,
        valid: false,
        message: "无法识别的连接码：请确认已复制完整。".to_owned(),
    })
}

fn describe_pair(code: &str) -> CodePreview {
    if code.len() > MAX_PAIR_LEN {
        return invalid(CodeKind::Pair, "设备连接码过长，无法识别。");
    }
    let Some(payload) = decode_json(&code[PAIR_PREFIX.len()..]) else {
        return invalid(CodeKind::Pair, "设备连接码无法解析。");
    };
    let name = clean_field(&payload, "name");
    let device_id = clean_field(&payload, "deviceId");
    let address = clean_field(&payload, "address");
    let (Some(name), Some(device_id)) = (name, device_id) else {
        return invalid(CodeKind::Pair, "设备连接码缺少名称或设备号。");
    };
    let has_inbox = payload.get("inbox").is_some_and(Value::is_object);
    let mut parts = vec![format!("将添加设备：{name}"), format!("设备号 {device_id}")];
    if let Some(addr) = address {
        parts.push(format!("地址 {addr}"));
    }
    if has_inbox {
        parts.push("支持公网投递".to_owned());
    }
    parts.push("密钥已隐藏".to_owned());
    CodePreview {
        kind: Some(CodeKind::Pair),
        valid: true,
        message: parts.join(" · "),
    }
}

fn describe_assistant(code: &str) -> CodePreview {
    if code.len() > MAX_ASSISTANT_LEN {
        return invalid(CodeKind::AssistantLink, "共享会话连接码过长，无法识别。");
    }
    let rest = code
        .strip_prefix(ASSISTANT_PREFIX)
        .or_else(|| code.strip_prefix(ASSISTANT_LEGACY_PREFIX))
        .unwrap_or("");
    let Some(payload) = decode_json(rest) else {
        return invalid(CodeKind::AssistantLink, "共享会话连接码无法解析。");
    };
    let version = payload.get("version").and_then(Value::as_i64);
    if version != Some(1) {
        return invalid(CodeKind::AssistantLink, "共享会话连接码版本不受支持。");
    }
    let device_id = clean_field(&payload, "deviceId");
    let conversation_id = clean_field(&payload, "conversationId");
    if device_id.is_none() || conversation_id.is_none() {
        return invalid(CodeKind::AssistantLink, "共享会话连接码缺少设备或会话标识。");
    }
    let name = clean_field(&payload, "name").unwrap_or_else(|| device_id.clone().unwrap_or_default());
    let has_cloud = payload
        .get("cloud")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty());
    let mut msg = format!("共享会话：{name} · 范围 own-devices · 密钥已隐藏");
    if has_cloud {
        msg.push_str(" · 含网盘配置");
    }
    CodePreview {
        kind: Some(CodeKind::AssistantLink),
        valid: true,
        message: msg,
    }
}

fn describe_cloud(code: &str) -> CodePreview {
    if code.len() > MAX_CLOUD_LEN {
        return invalid(CodeKind::Cloud, "网盘连接码过长，无法识别。");
    }
    let Some(payload) = decode_json(&code[CLOUD_PREFIX.len()..]) else {
        return invalid(CodeKind::Cloud, "网盘连接码无法解析。");
    };
    let url = clean_field(&payload, "url");
    let username = clean_field(&payload, "username");
    let (Some(url), Some(username)) = (url, username) else {
        return invalid(CodeKind::Cloud, "网盘连接码缺少地址或账号。");
    };
    CodePreview {
        kind: Some(CodeKind::Cloud),
        valid: true,
        message: format!("将导入网盘：{url} · 账号 {username} · 密码已隐藏"),
    }
}

fn invalid(kind: CodeKind, message: &str) -> CodePreview {
    CodePreview {
        kind: Some(kind),
        valid: false,
        message: message.to_owned(),
    }
}

fn clean_field(payload: &Value, key: &str) -> Option<String> {
    let raw = payload.get(key)?.as_str()?;
    let cleaned: String = raw.chars().filter(|c| !c.is_control()).collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.chars().count() > MAX_FIELD_LEN {
        let mut s: String = trimmed.chars().take(MAX_FIELD_LEN).collect();
        s.push('…');
        Some(s)
    } else {
        Some(trimmed.to_owned())
    }
}

fn decode_json(base64url: &str) -> Option<Value> {
    let bytes = decode_base64url(base64url)?;
    let value: Value = serde_json::from_slice(&bytes).ok()?;
    value.is_object().then_some(value)
}

/// Decodes unpadded or padded URL-safe (or standard) Base64 into raw bytes.
pub fn decode_base64url(input: &str) -> Option<Vec<u8>> {
    let trimmed = input.trim().trim_end_matches('=');
    let mut vals = Vec::with_capacity(trimmed.len());
    for b in trimmed.bytes() {
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            _ => return None,
        };
        vals.push(v);
    }
    if vals.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity((vals.len() * 3) / 4);
    let mut chunks = vals.chunks_exact(4);
    for chunk in &mut chunks {
        let n = (u32::from(chunk[0]) << 18)
            | (u32::from(chunk[1]) << 12)
            | (u32::from(chunk[2]) << 6)
            | u32::from(chunk[3]);
        out.push(((n >> 16) & 0xff) as u8);
        out.push(((n >> 8) & 0xff) as u8);
        out.push((n & 0xff) as u8);
    }
    match chunks.remainder() {
        [a, b] => {
            let n = (u32::from(*a) << 18) | (u32::from(*b) << 12);
            out.push(((n >> 16) & 0xff) as u8);
        }
        [a, b, c] => {
            let n = (u32::from(*a) << 18) | (u32::from(*b) << 12) | (u32::from(*c) << 6);
            out.push(((n >> 16) & 0xff) as u8);
            out.push(((n >> 8) & 0xff) as u8);
        }
        _ => {}
    }
    Some(out)
}

#[cfg(test)]
fn encode_base64url(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity((input.len() * 4).div_ceil(3));
    let mut chunks = input.chunks_exact(3);
    for c in &mut chunks {
        let n = (u32::from(c[0]) << 16) | (u32::from(c[1]) << 8) | u32::from(c[2]);
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
        out.push(TABLE[(n & 0x3f) as usize] as char);
    }
    match chunks.remainder() {
        [a] => {
            let n = u32::from(*a) << 16;
            out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
            out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        }
        [a, b] => {
            let n = (u32::from(*a) << 16) | (u32::from(*b) << 8);
            out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
            out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
            out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
        }
        _ => {}
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn previews_hide_secrets_across_all_code_kinds() {
        let pair_json = json!({
            "deviceId": "phone-1",
            "name": "Pixel 9",
            "address": "100.64.0.9",
            "token": "SUPER_SECRET_PAIR_TOKEN"
        })
        .to_string();
        let pair = describe(&format!("{PAIR_PREFIX}{}", encode_base64url(pair_json.as_bytes()))).unwrap();
        assert!(pair.valid);
        assert_eq!(pair.kind, Some(CodeKind::Pair));
        assert!(pair.message.contains("Pixel 9"));
        assert!(!pair.message.contains("SUPER_SECRET_PAIR_TOKEN"));

        let cloud_json = json!({
            "url": "http://100.64.0.2:15244/dav/quark",
            "username": "mpt-relay",
            "password": "SUPER_SECRET_PASSWORD"
        })
        .to_string();
        let cloud = describe(&format!("{CLOUD_PREFIX}{}", encode_base64url(cloud_json.as_bytes()))).unwrap();
        assert!(cloud.valid);
        assert_eq!(cloud.kind, Some(CodeKind::Cloud));
        assert!(cloud.message.contains("mpt-relay"));
        assert!(!cloud.message.contains("SUPER_SECRET_PASSWORD"));

        let link_json = json!({
            "version": 1,
            "conversationId": "self-abcd1234",
            "key": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            "deviceId": "desktop-1",
            "name": "Workstation"
        })
        .to_string();
        let link = describe(&format!("{ASSISTANT_PREFIX}{}", encode_base64url(link_json.as_bytes()))).unwrap();
        assert!(link.valid);
        assert_eq!(link.kind, Some(CodeKind::AssistantLink));
        assert!(link.message.contains("Workstation"));
        assert!(!link.message.contains("0123456789abcdef"));
    }

    #[test]
    fn rejects_empty_and_unknown_codes() {
        assert!(describe("   ").is_none());
        let bad = describe("https://example.com").unwrap();
        assert!(!bad.valid);
        assert_eq!(bad.kind, None);
    }
}
