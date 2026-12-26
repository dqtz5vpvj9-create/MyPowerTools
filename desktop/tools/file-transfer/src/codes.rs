use std::fmt;
use std::net::IpAddr;

use anyhow::bail;
use serde::{Deserialize, Serialize};

use crate::encoding::{base64_url_decode, base64_url_encode, is_hex_str, is_lower_hex_str, random_hex};
use crate::files::{is_private_direct_address, validate_device_id};
use crate::url_policy::validate_webdav_url;

pub const PAIR_PREFIX: &str = "mpt://pair/";
pub const CLOUD_PREFIX: &str = "mpt://cloud/";
pub const LINK_PREFIX: &str = "mpt://assistant/";
pub const LEGACY_LINK_PREFIX: &str = "mpt://link/";
pub const INBOX_CODE_PREFIX: &str = "mpt://inbox/";

pub const KEY_HEX_LEN: usize = 64;
pub const ITEM_ID_HEX_LEN: usize = 32;

pub fn is_key_hex(value: &str) -> bool {
    value.len() == KEY_HEX_LEN && is_hex_str(value)
}

pub fn is_item_id(value: &str) -> bool {
    value.len() == ITEM_ID_HEX_LEN && is_lower_hex_str(value)
}

pub fn is_inbox_id(value: &str) -> bool {
    (1..=64).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub fn new_key_hex() -> anyhow::Result<String> {
    random_hex::<32>()
}

pub fn new_inbox_id() -> anyhow::Result<String> {
    Ok(format!("inbox-{}", random_hex::<16>()?))
}

fn is_valid_pairing_token(token: &str) -> bool {
    (24..=512).contains(&token.len()) && token.bytes().all(|b| b > b' ' && b < 0x7f)
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PublicInboxPairing {
    pub inbox_id: String,
    pub deposit_key: String,
}

impl fmt::Debug for PublicInboxPairing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PublicInboxPairing")
            .field("inbox_id", &self.inbox_id)
            .field("deposit_key", &"<hidden>")
            .finish()
    }
}

impl PublicInboxPairing {
    pub fn encode(&self) -> anyhow::Result<String> {
        let json = serde_json::to_vec(self)?;
        Ok(format!("{INBOX_CODE_PREFIX}{}", base64_url_encode(&json)))
    }

    pub fn try_parse(code: &str) -> Option<Self> {
        let rest = code.strip_prefix(INBOX_CODE_PREFIX)?;
        let bytes = base64_url_decode(rest).ok()?;
        let parsed: Self = serde_json::from_slice(&bytes).ok()?;
        if !is_inbox_id(&parsed.inbox_id) || !is_key_hex(&parsed.deposit_key) {
            return None;
        }
        Some(Self {
            inbox_id: parsed.inbox_id,
            deposit_key: parsed.deposit_key.to_ascii_lowercase(),
        })
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PublicInboxIdentity {
    pub inbox_id: String,
    pub owner_key: String,
    pub deposit_key: String,
}

impl fmt::Debug for PublicInboxIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PublicInboxIdentity")
            .field("inbox_id", &self.inbox_id)
            .field("owner_key", &"<hidden>")
            .field("deposit_key", &"<hidden>")
            .finish()
    }
}

impl PublicInboxIdentity {
    pub fn create_new(inbox_id: Option<String>) -> anyhow::Result<Self> {
        let id = match inbox_id {
            Some(v) => v,
            None => new_inbox_id()?,
        };
        Ok(Self {
            inbox_id: id,
            owner_key: new_key_hex()?,
            deposit_key: new_key_hex()?,
        })
    }

    pub fn pairing(&self) -> PublicInboxPairing {
        PublicInboxPairing {
            inbox_id: self.inbox_id.clone(),
            deposit_key: self.deposit_key.clone(),
        }
    }

    pub fn to_json(&self) -> anyhow::Result<String> {
        Ok(serde_json::to_string(self)?)
    }

    pub fn try_parse_json(json: &str) -> Option<Self> {
        let parsed: Self = serde_json::from_str(json).ok()?;
        if !is_inbox_id(&parsed.inbox_id)
            || !is_key_hex(&parsed.owner_key)
            || !is_key_hex(&parsed.deposit_key)
        {
            return None;
        }
        Some(parsed)
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Pairing {
    pub device_id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub address: String,
    pub token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inbox: Option<PublicInboxPairing>,
}

impl fmt::Debug for Pairing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Pairing")
            .field("device_id", &self.device_id)
            .field("name", &self.name)
            .field("address", &self.address)
            .field("token", &"<hidden>")
            .field("inbox", &self.inbox)
            .finish()
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawPairing {
    device_id: Option<String>,
    name: Option<String>,
    address: Option<String>,
    token: Option<String>,
    inbox: Option<RawInboxPairing>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawInboxPairing {
    inbox_id: Option<String>,
    deposit_key: Option<String>,
}

impl Pairing {
    pub fn encode(&self) -> anyhow::Result<String> {
        let bytes = serde_json::to_vec(self)?;
        Ok(format!("{PAIR_PREFIX}{}", base64_url_encode(&bytes)))
    }

    pub fn decode(code: &str) -> anyhow::Result<Self> {
        let trimmed = code.trim();
        if trimmed.starts_with(LINK_PREFIX) {
            bail!(
                "这是文件助手连接码，请用 file-transfer.assistant.link.preview 预览、file-transfer.assistant.link.import 导入。"
            );
        }
        if !trimmed.starts_with(PAIR_PREFIX) || code.len() > 4096 {
            bail!("请粘贴对方 MPT 中复制的设备连接码。");
        }
        let body = &trimmed[PAIR_PREFIX.len()..];
        let bytes = base64_url_decode(body)
            .map_err(|_| anyhow::anyhow!("设备连接码无效：内容无法识别。"))?;
        let raw: RawPairing = serde_json::from_slice(&bytes)
            .map_err(|_| anyhow::anyhow!("设备连接码无效：内容无法识别。"))?;

        let device_id = raw
            .device_id
            .filter(|v| !v.trim().is_empty())
            .ok_or_else(|| anyhow::anyhow!("设备连接码无效：缺少设备标识。"))?;
        let token = raw
            .token
            .filter(|v| !v.trim().is_empty())
            .ok_or_else(|| anyhow::anyhow!("设备连接码无效：缺少配对密钥。"))?;
        validate_device_id(&device_id)?;
        if !is_valid_pairing_token(&token) {
            bail!("设备连接码无效：配对密钥不正确。");
        }
        let name = raw.name.unwrap_or_default();
        if name.chars().count() > 100 || name.chars().any(char::is_control) {
            bail!("设备连接码无效：设备名称不正确。");
        }
        let address = raw.address.unwrap_or_default().trim().to_string();
        if !address.is_empty() {
            let ip: IpAddr = address
                .parse()
                .map_err(|_| anyhow::anyhow!("设备连接码无效：直连地址必须是局域网或 Tailscale 私网地址。"))?;
            if !is_private_direct_address(ip) {
                bail!("设备连接码无效：直连地址必须是局域网或 Tailscale 私网地址。");
            }
        }
        let inbox = match raw.inbox {
            Some(raw_inbox) => {
                let inbox_id = raw_inbox.inbox_id.unwrap_or_default();
                let deposit_key = raw_inbox.deposit_key.unwrap_or_default();
                if !is_inbox_id(&inbox_id) || !is_key_hex(&deposit_key) {
                    bail!("设备连接码无效：收件箱信息不正确。");
                }
                Some(PublicInboxPairing {
                    inbox_id,
                    deposit_key,
                })
            }
            None => None,
        };

        Ok(Self {
            device_id,
            name,
            address,
            token,
            inbox,
        })
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CloudConnection {
    pub url: String,
    pub username: String,
    pub password: String,
}

impl fmt::Debug for CloudConnection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CloudConnection")
            .field("url", &self.url)
            .field("username", &self.username)
            .field("password", &"<hidden>")
            .finish()
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawCloudConnection {
    url: Option<String>,
    username: Option<String>,
    password: Option<String>,
}

impl CloudConnection {
    pub fn validate(&self) -> anyhow::Result<()> {
        validate_webdav_url(&self.url)?;
        if self.username.trim().is_empty() || self.password.is_empty() {
            bail!("请先连接网盘。");
        }
        Ok(())
    }

    pub fn encode(&self) -> anyhow::Result<String> {
        self.validate()?;
        let bytes = serde_json::to_vec(self)?;
        Ok(format!("{CLOUD_PREFIX}{}", base64_url_encode(&bytes)))
    }

    pub fn decode(code: &str) -> anyhow::Result<Self> {
        let trimmed = code.trim();
        if !trimmed.starts_with(CLOUD_PREFIX) || code.len() > 16_384 {
            bail!("请粘贴网盘连接码。");
        }
        let body = &trimmed[CLOUD_PREFIX.len()..];
        let bytes = base64_url_decode(body)
            .map_err(|_| anyhow::anyhow!("网盘连接码无效：内容无法识别。"))?;
        let raw: RawCloudConnection = serde_json::from_slice(&bytes)
            .map_err(|_| anyhow::anyhow!("网盘连接码无效：内容无法识别。"))?;

        let url = raw
            .url
            .filter(|v| !v.trim().is_empty())
            .ok_or_else(|| anyhow::anyhow!("网盘连接码无效：缺少地址。"))?;
        let username = raw
            .username
            .filter(|v| !v.trim().is_empty())
            .ok_or_else(|| anyhow::anyhow!("网盘连接码无效：缺少账号。"))?;
        let password = raw
            .password
            .filter(|v| !v.is_empty())
            .ok_or_else(|| anyhow::anyhow!("网盘连接码无效：缺少密码。"))?;

        let conn = Self {
            url,
            username,
            password,
        };
        conn.validate()?;
        Ok(conn)
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LinkPayload {
    pub version: i32,
    pub conversation_id: String,
    pub key: String,
    pub device_id: String,
    pub name: String,
    pub address: String,
    pub port: u16,
    pub platform: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cloud: Option<String>,
}

impl fmt::Debug for LinkPayload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LinkPayload")
            .field("version", &self.version)
            .field("conversation_id", &self.conversation_id)
            .field("key", &"<hidden>")
            .field("device_id", &self.device_id)
            .field("name", &self.name)
            .field("address", &self.address)
            .field("port", &self.port)
            .field("platform", &self.platform)
            .field("cloud", &self.cloud.as_ref().map(|_| "<hidden>"))
            .finish()
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawLinkPayload {
    version: Option<i32>,
    conversation_id: Option<String>,
    key: Option<String>,
    device_id: Option<String>,
    name: Option<String>,
    address: Option<String>,
    port: Option<i32>,
    platform: Option<String>,
    cloud: Option<String>,
}

impl LinkPayload {
    pub fn encode(&self) -> anyhow::Result<String> {
        let bytes = serde_json::to_vec(self)?;
        Ok(format!("{LINK_PREFIX}{}", base64_url_encode(&bytes)))
    }

    pub fn decode(code: &str) -> anyhow::Result<Self> {
        let trimmed = code.trim();
        if trimmed.is_empty() || trimmed.len() > 16_384 {
            bail!("请粘贴或扫描“连接我的设备”里的连接码。");
        }
        if trimmed.starts_with(PAIR_PREFIX) {
            bail!("这是设备连接码，请在“更多设置”的“添加设备”中导入。");
        }
        if trimmed.starts_with(CLOUD_PREFIX) {
            bail!("这是网盘连接码，请在“更多设置”的“网盘中转”中导入。");
        }
        let body = if let Some(rest) = trimmed.strip_prefix(LINK_PREFIX) {
            rest
        } else if let Some(rest) = trimmed.strip_prefix(LEGACY_LINK_PREFIX) {
            rest
        } else {
            bail!("请粘贴或扫描“连接我的设备”里的连接码。");
        };
        let bytes = base64_url_decode(body)
            .map_err(|_| anyhow::anyhow!("连接码无效：内容无法识别。"))?;
        let raw: RawLinkPayload = serde_json::from_slice(&bytes)
            .map_err(|_| anyhow::anyhow!("连接码无效：内容无法识别。"))?;

        let version = raw
            .version
            .ok_or_else(|| anyhow::anyhow!("连接码无效：不支持的版本 0。"))?;
        if version != 1 {
            bail!("连接码无效：不支持的版本 {version}。");
        }
        let conversation_id = raw
            .conversation_id
            .filter(|v| !v.trim().is_empty())
            .ok_or_else(|| anyhow::anyhow!("连接码无效：缺少会话标识。"))?;
        let device_id = raw
            .device_id
            .filter(|v| !v.trim().is_empty())
            .ok_or_else(|| anyhow::anyhow!("连接码无效：缺少设备标识。"))?;
        let key = raw
            .key
            .filter(|v| !v.trim().is_empty())
            .ok_or_else(|| anyhow::anyhow!("连接码无效：缺少会话密钥。"))?;

        validate_device_id(&conversation_id)?;
        validate_device_id(&device_id)?;
        if !is_key_hex(&key) {
            bail!("连接码无效：会话密钥格式不正确。");
        }
        let name = raw.name.unwrap_or_default();
        if name.chars().count() > 100 || name.chars().any(char::is_control) {
            bail!("连接码无效：设备名称不正确。");
        }
        let address = raw.address.unwrap_or_default();
        if !address.is_empty() && address.parse::<IpAddr>().is_err() {
            bail!("连接码无效：地址格式不正确。");
        }
        let port_raw = raw.port.unwrap_or(crate::files::PORT as i32);
        let port = if (0..=65535).contains(&port_raw) {
            port_raw as u16
        } else {
            bail!("连接码无效：端口格式不正确。");
        };
        let cloud = match raw.cloud {
            Some(c) if !c.is_empty() => {
                let conn = CloudConnection::decode(&c)
                    .map_err(|e| anyhow::anyhow!("连接码无效：网盘配置无法识别。{e}"))?;
                Some(conn.encode()?)
            }
            _ => None,
        };

        Ok(Self {
            version,
            conversation_id,
            key,
            device_id,
            name,
            address,
            port,
            platform: raw.platform.unwrap_or_default(),
            cloud,
        })
    }
}
