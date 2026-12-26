//! Codec for `mpt://control/<base64url-json>` connection codes.
//!
//! `Debug` redacts `token` so accidental formatting cannot leak credentials into logs.

use std::fmt;
use std::net::IpAddr;

use serde_json::{Value, json};

use crate::crypto::{base64url_decode, base64url_encode};
use crate::redaction::bound_text;
use crate::tailnet::{format_endpoint, is_tailnet};
use crate::wire::{MAX_DEVICE_NAME_LENGTH, is_safe_id};

pub const SCHEME: &str = "mpt://control/";
pub const CURRENT_VERSION: i64 = 1;
pub const MINIMUM_TOKEN_LENGTH: usize = 32;
pub const MAXIMUM_CODE_LENGTH: usize = 4096;

#[derive(Clone, PartialEq, Eq)]
pub struct ControlConnection {
    pub version: i64,
    pub endpoint: String,
    pub grant_id: String,
    pub device_name: String,
    pub token: String,
}

impl fmt::Debug for ControlConnection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ControlConnection")
            .field("version", &self.version)
            .field("endpoint", &self.endpoint)
            .field("grant_id", &self.grant_id)
            .field("device_name", &self.device_name)
            .field("token", &"****")
            .finish()
    }
}

pub fn encode(connection: &ControlConnection) -> String {
    let payload = json!({
        "version": connection.version,
        "endpoint": connection.endpoint,
        "grantId": connection.grant_id,
        "deviceName": connection.device_name,
        "token": connection.token,
    });
    format!("{SCHEME}{}", base64url_encode(payload.to_string().as_bytes()))
}

/// Strictly decodes a version-1 control code. Rejects file-transfer/cloud codes, redirects/https,
/// host names, wildcards, LAN/public/loopback addresses, wrong versions, and short tokens.
pub fn try_decode(code: &str) -> Result<ControlConnection, String> {
    let text = code.trim();
    if text.is_empty() {
        return Err("连接码为空。".to_owned());
    }
    if text.len() > MAXIMUM_CODE_LENGTH {
        return Err("连接码过长。".to_owned());
    }
    let lower = text.to_ascii_lowercase();
    if lower.starts_with("mpt://pair/") || lower.starts_with("mpt://cloud/") {
        return Err(
            "这是文件互传的连接码，不能用于电脑工具授权；请在电脑上生成工具访问连接码。".to_owned(),
        );
    }
    if !lower.starts_with(SCHEME) {
        return Err("连接码格式不正确：应以 mpt://control/ 开头。".to_owned());
    }

    let raw = base64url_decode(&text[SCHEME.len()..])
        .map_err(|_| "连接码内容无法解析。".to_owned())?;
    let json_text = std::str::from_utf8(&raw).map_err(|_| "连接码内容无法解析。".to_owned())?;
    let root: Value =
        serde_json::from_str(json_text).map_err(|_| "连接码内容无法解析。".to_owned())?;
    let obj = root
        .as_object()
        .ok_or_else(|| "连接码内容无法解析。".to_owned())?;

    let version = read_i64(obj, "version");
    if version != CURRENT_VERSION {
        return Err(format!("不支持的连接码版本：{version}。"));
    }

    let endpoint_raw = read_str(obj, "endpoint");
    let (host, port) = try_parse_endpoint(&endpoint_raw)?;

    let grant_id = read_str(obj, "grantId");
    if !is_safe_id(&grant_id, 64) {
        return Err("连接码缺少有效的授权编号。".to_owned());
    }

    let token = read_str(obj, "token");
    if token.len() < MINIMUM_TOKEN_LENGTH {
        return Err("连接码缺少有效的访问凭据。".to_owned());
    }

    let mut device_name = bound_text(&read_str(obj, "deviceName"), MAX_DEVICE_NAME_LENGTH);
    if device_name.is_empty() {
        device_name = "电脑".to_owned();
    }

    Ok(ControlConnection {
        version,
        endpoint: format_endpoint(host, port),
        grant_id,
        device_name,
        token,
    })
}

/// Safe preview for import dialogs; never contains the token.
pub fn describe(code: &str) -> Option<String> {
    let conn = try_decode(code).ok()?;
    Some(format!("{} · {}", conn.device_name, conn.endpoint))
}

/// Parses an `http://<tailscale-ip>:<port>` endpoint strictly (literal IP only, no path/query/userinfo).
pub fn try_parse_endpoint(endpoint: &str) -> Result<(IpAddr, u16), String> {
    let trimmed = endpoint.trim();
    if trimmed.is_empty() {
        return Err("连接码缺少电脑地址。".to_owned());
    }
    let Some((scheme, rest)) = trimmed.split_once("://") else {
        return Err("连接码中的电脑地址无效。".to_owned());
    };
    if !scheme.eq_ignore_ascii_case("http") {
        return Err("连接码必须使用 http:// 的 Tailscale 地址；网关不跟随重定向。".to_owned());
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return Err("连接码中的电脑地址无效。".to_owned());
    }

    let (host_str, port_str) = if let Some(after_bracket) = authority.strip_prefix('[') {
        let Some((ipv6, tail)) = after_bracket.split_once(']') else {
            return Err("连接码中的电脑地址无效。".to_owned());
        };
        let Some(port_s) = tail.strip_prefix(':') else {
            return Err("连接码中的端口无效。".to_owned());
        };
        (ipv6, port_s)
    } else {
        let Some((host_s, port_s)) = authority.split_once(':') else {
            return Err("连接码中的端口无效。".to_owned());
        };
        (host_s, port_s)
    };

    let port: u16 = port_str
        .parse()
        .ok()
        .filter(|&p| p > 0)
        .ok_or_else(|| "连接码中的端口无效。".to_owned())?;

    let parsed: IpAddr = host_str
        .parse()
        .map_err(|_| "连接码中的电脑地址必须是 Tailscale IP。".to_owned())?;
    if !is_tailnet(parsed) {
        return Err("连接码中的电脑地址不是 Tailscale 地址。".to_owned());
    }
    Ok((parsed, port))
}

fn read_str(obj: &serde_json::Map<String, Value>, key: &str) -> String {
    match obj.get(key) {
        Some(Value::String(s)) => s.clone(),
        _ => String::new(),
    }
}

fn read_i64(obj: &serde_json::Map<String, Value>, key: &str) -> i64 {
    match obj.get(key) {
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0),
        _ => 0,
    }
}
