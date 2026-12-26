//! Wire and persisted data models matching legacy `FileTransfer.Core`.

use std::collections::HashMap;
use std::fmt;

use anyhow::{Result, bail};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::redact::{base64_url_decode, base64_url_encode_nopad, new_hex_key};
use crate::validation::{
    MAX_SENDER_NAME_CHARS, is_any_hex_32, is_lower_hex_32, is_valid_token, validate_device_id,
    validate_file_name, validate_hex_key_64, validate_item_id, validate_message_text,
    validate_optional_sender_name, validate_sender_name, validate_webdav_url,
    is_private_direct_address,
};

pub const CLOUD_PENDING_REASON: &str = "已保留待发内容。仅经网盘需要完成网盘授权和指定文件领取能力；可恢复网盘，或在我的网盘中改为自动。";
pub const DEFAULT_TRANSFER_UNAVAILABLE_REASON: &str = "账号目录已接入后，还需完成指定文件领取通道；当前自动方式继续使用现有传输，仅经网盘会保留待发内容。";
pub const DEFAULT_CLEANUP_UNAVAILABLE_REASON: &str = "尚未建立专用副本的归属记录，暂不提供自动清理。";
pub const CLOUD_TRANSFER_AVAILABLE_REASON: &str = "共享附件可通过网盘领取；领取时发送设备需在线。私聊附件尚未接入此通道。";
pub const CLOUD_TRANSFER_UNAVAILABLE_REASON: &str = "网盘附件领取服务尚未确认可用；仅经网盘的附件会保留待发，文字仍正常发送。";

pub const PAIR_PREFIX: &str = "mpt://pair/";
pub const CLOUD_PREFIX: &str = "mpt://cloud/";
pub const LINK_PREFIX: &str = "mpt://assistant/";
pub const LEGACY_LINK_PREFIX: &str = "mpt://link/";
pub const INBOX_CODE_SCHEME: &str = "mpt://inbox/";

pub const CLOUD_STREAM_ROUTE: &str = "mpt-cloud-stream-v1";
pub const TAIL_PAYLOAD_ROUTE: &str = "mpt-tail-relay-v1";

pub const PROVENANCE_LOCAL_SHARED: &str = "local-shared";
pub const PROVENANCE_LOCAL_DEVICE: &str = "local-device";
pub const PROVENANCE_SHARED_RELAY: &str = "shared-relay";
pub const PROVENANCE_PAIRED_INBOX: &str = "paired-inbox";
pub const PROVENANCE_DIRECT_SHARED: &str = "direct-shared";
pub const PROVENANCE_DIRECT_DEVICE: &str = "direct-device";
pub const CONVERSATION_HISTORY: &str = "history";

/// Legacy relay inbox file manifest (`ready.json`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CloudFile {
    pub version: i32,
    pub id: String,
    pub name: String,
    pub size: i64,
    #[serde(default)]
    pub sender: String,
    pub created_at: DateTime<Utc>,
}

impl CloudFile {
    pub fn validate(&self) -> Result<()> {
        if self.version != 1 {
            bail!("网盘收件记录无效。");
        }
        if !is_any_hex_32(&self.id) {
            bail!("网盘收件记录无效。");
        }
        validate_file_name(&self.name).map_err(|_| anyhow::anyhow!("网盘收件记录无效。"))?;
        if self.size < 0 {
            bail!("网盘收件记录无效。");
        }
        if self.sender.chars().count() > MAX_SENDER_NAME_CHARS
            || self.sender.chars().any(char::is_control)
        {
            bail!("网盘收件记录无效。");
        }
        Ok(())
    }
}

/// Shareable WebDAV connection code (`mpt://cloud/...`).
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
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

impl CloudConnection {
    pub fn validate(&self) -> Result<()> {
        validate_webdav_url(&self.url)?;
        if self.username.trim().is_empty() || self.password.is_empty() {
            bail!("请先连接网盘。");
        }
        Ok(())
    }

    pub fn encode(&self) -> Result<String> {
        self.validate()?;
        let bytes = serde_json::to_vec(self)?;
        Ok(format!("{CLOUD_PREFIX}{}", base64_url_encode_nopad(&bytes)))
    }

    pub fn decode(code: &str) -> Result<Self> {
        let trimmed = code.trim();
        if !trimmed.starts_with(CLOUD_PREFIX) || code.len() > 16384 {
            bail!("请粘贴网盘连接码。");
        }
        let encoded = &trimmed[CLOUD_PREFIX.len()..];
        let raw = base64_url_decode(encoded)
            .map_err(|_| anyhow::anyhow!("网盘连接码无效：内容无法识别。"))?;
        let conn: Self = serde_json::from_slice(&raw)
            .map_err(|_| anyhow::anyhow!("网盘连接码无效：内容无法识别。"))?;
        if conn.url.trim().is_empty() {
            bail!("网盘连接码无效：缺少地址。");
        }
        if conn.username.trim().is_empty() {
            bail!("网盘连接码无效：缺少账号。");
        }
        if conn.password.is_empty() {
            bail!("网盘连接码无效：缺少密码。");
        }
        conn.validate()?;
        Ok(conn)
    }
}

/// Managed OpenList dedicated WebDAV account identity (`relay-account.json`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RelayAccount {
    pub id: i32,
    pub username: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CloudProvider {
    pub id: String,
    pub name: String,
    pub authorization_available: bool,
    pub unavailable_reason: Option<String>,
}

pub fn default_cloud_providers(native_available: bool) -> Vec<CloudProvider> {
    let base = [
        (
            "quark",
            "夸克网盘",
            "尚未接入可用于文件上传的同机授权。Cookie 驱动不能直接读取其他浏览器的登录；TV 扫码驱动不支持上传。",
        ),
        (
            "baidu",
            "百度网盘",
            "正在接入百度授权回调；当前版本没有可完成并验证的同机授权入口。",
        ),
    ];
    base.into_iter()
        .map(|(id, name, reason)| CloudProvider {
            id: id.to_string(),
            name: name.to_string(),
            authorization_available: native_available,
            unavailable_reason: if native_available {
                None
            } else {
                Some(reason.to_string())
            },
        })
        .collect()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CloudAccount {
    pub id: String,
    pub provider_id: String,
    pub display_name: String,
    pub status: String,
    pub folder_id: String,
    pub folder_name: String,
    #[serde(default)]
    pub storage_id: i32,
    #[serde(default)]
    pub mount_path: String,
    #[serde(default)]
    pub capacity: Option<i64>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub recovery: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CloudAuthorization {
    pub operation_id: String,
    pub provider_id: String,
    pub account_id: Option<String>,
    pub state: String,
    pub authorization_url: Option<String>,
    pub error: Option<String>,
    pub recovery: Option<String>,
}

fn default_mode() -> String {
    "auto".to_string()
}

fn default_transfer_unavailable_reason() -> String {
    DEFAULT_TRANSFER_UNAVAILABLE_REASON.to_string()
}

fn default_cleanup_unavailable_reason() -> String {
    DEFAULT_CLEANUP_UNAVAILABLE_REASON.to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CloudPreferences {
    #[serde(default)]
    pub default_account_id: Option<String>,
    #[serde(default = "default_mode")]
    pub mode: String,
    #[serde(default)]
    pub transfer_available: bool,
    #[serde(default = "default_transfer_unavailable_reason")]
    pub transfer_unavailable_reason: String,
    #[serde(default)]
    pub cleanup_available: bool,
    #[serde(default = "default_cleanup_unavailable_reason")]
    pub cleanup_unavailable_reason: String,
}

impl Default for CloudPreferences {
    fn default() -> Self {
        Self {
            default_account_id: None,
            mode: default_mode(),
            transfer_available: false,
            transfer_unavailable_reason: default_transfer_unavailable_reason(),
            cleanup_available: false,
            cleanup_unavailable_reason: default_cleanup_unavailable_reason(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CloudAccountState {
    #[serde(default)]
    pub accounts: Vec<CloudAccount>,
    #[serde(default)]
    pub preferences: CloudPreferences,
}

pub fn set_cloud_mode(mut prior: CloudPreferences, mode: &str) -> Result<CloudPreferences> {
    if !matches!(mode, "auto" | "cloudOnly" | "publicRelay") {
        bail!("传输方式必须是 auto、cloudOnly 或 publicRelay。");
    }
    prior.mode = mode.to_string();
    Ok(prior)
}

pub fn set_default_cloud_account(
    mut state: CloudAccountState,
    id: &str,
) -> Result<CloudAccountState> {
    let ok = state
        .accounts
        .iter()
        .any(|a| a.id == id && a.status == "ready");
    if !ok {
        bail!("请选择当前可用且未暂停的网盘。");
    }
    state.preferences.default_account_id = Some(id.to_string());
    Ok(state)
}

pub fn pause_cloud_account_pure(
    mut state: CloudAccountState,
    id: &str,
    paused: bool,
) -> Result<CloudAccountState> {
    let Some(account) = state.accounts.iter_mut().find(|a| a.id == id) else {
        bail!("网盘账号不存在。");
    };
    if paused {
        account.status = "paused".to_string();
    } else {
        // Resuming requires fresh verification; never invent readiness without probing.
        account.status = "blocked".to_string();
        account.error = Some("需要重新验证账号。".to_string());
        account.recovery = Some("请重新登录后检查目录读写权限。".to_string());
    }
    Ok(state)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CloudFolder {
    pub id: String,
    pub name: String,
    pub parent_id: Option<String>,
}

/// Capability descriptor for a single Quark share file; never holds cookies or signed CDN URLs.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct QuarkShareDescriptor {
    pub share_id: String,
    pub file_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub passcode: Option<String>,
}

fn default_one() -> i32 {
    1
}

fn default_cloud_stream_route() -> String {
    CLOUD_STREAM_ROUTE.to_string()
}

fn default_tail_payload_route() -> String {
    TAIL_PAYLOAD_ROUTE.to_string()
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum AssistantItemKind {
    Text,
    Image,
    File,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum AssistantItemState {
    Queued,
    Sending,
    Stored,
    Delivered,
    Downloading,
    Available,
    Failed,
    Cancelled,
}

impl AssistantItemState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Sending => "sending",
            Self::Stored => "stored",
            Self::Delivered => "delivered",
            Self::Downloading => "downloading",
            Self::Available => "available",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AssistantIdentity {
    pub device_id: String,
    pub name: String,
    pub conversation_id: String,
}

impl AssistantIdentity {
    pub fn validate(&self) -> Result<()> {
        validate_device_id(&self.device_id)?;
        validate_device_id(&self.conversation_id)?;
        validate_sender_name(&self.name)?;
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AssistantDepositRoute {
    pub relay_id: String,
    pub attempted_at: DateTime<Utc>,
    #[serde(default)]
    pub stored_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SharedPublishResult {
    #[serde(default)]
    pub tail_stored: bool,
    pub locator_published: bool,
    pub public_stored: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AssistantReceipt {
    #[serde(default)]
    pub item_id: String,
    #[serde(default)]
    pub device_id: String,
    #[serde(default)]
    pub device_name: String,
    pub saved_at: DateTime<Utc>,
    #[serde(default)]
    pub bytes: i64,
}

impl AssistantReceipt {
    pub fn validate(&self, expected_item_id: Option<&str>) -> Result<()> {
        validate_item_id(&self.item_id)?;
        if let Some(expected) = expected_item_id {
            if self.item_id != expected {
                bail!("助手回执与条目不一致。");
            }
        }
        validate_device_id(&self.device_id)?;
        validate_sender_name(&self.device_name)?;
        if self.bytes < 0 || self.bytes > crate::validation::MAX_PAYLOAD_BYTES {
            bail!("助手回执长度无效。");
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AssistantManifest {
    #[serde(default = "default_one")]
    pub version: i32,
    #[serde(default)]
    pub id: String,
    pub kind: AssistantItemKind,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub size: i64,
    pub created_at: DateTime<Utc>,
    #[serde(default)]
    pub sender_device_id: String,
    #[serde(default)]
    pub sender_name: String,
    #[serde(default)]
    pub target_device_id: Option<String>,
}

impl AssistantManifest {
    pub fn validate(&self) -> Result<Self> {
        validate_item_id(&self.id)?;
        if self.version != 1 {
            bail!("不支持的助手条目版本：{}。", self.version);
        }
        validate_device_id(&self.sender_device_id)?;
        validate_sender_name(&self.sender_name)?;
        if let Some(ref target) = self.target_device_id {
            validate_device_id(target)?;
        }
        if self.size < 0 || self.size > crate::validation::MAX_PAYLOAD_BYTES {
            bail!("助手条目长度无效。");
        }
        let mut out = self.clone();
        if self.kind == AssistantItemKind::Text {
            if self.name.is_some() {
                bail!("文本条目不应带文件名。");
            }
            let text = self
                .text
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("助手文本条目内容无效。"))?;
            if text.is_empty() || text.chars().count() > crate::validation::MAX_TEXT_CHARACTERS {
                bail!("助手文本条目内容无效。");
            }
            if text
                .chars()
                .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
            {
                bail!("助手文本条目包含控制字符。");
            }
            if self.size != text.len() as i64 {
                bail!("助手文本条目长度与内容不符。");
            }
        } else {
            if self.text.is_some() {
                bail!("非文本条目不应带正文。");
            }
            let name = self.name.as_deref().unwrap_or("");
            out.name = Some(validate_file_name(name)?);
        }
        Ok(out)
    }

    pub fn same_message(&self, other: &Self) -> bool {
        self.id == other.id
            && self.version == other.version
            && self.kind == other.kind
            && self.text == other.text
            && self.name == other.name
            && self.size == other.size
            && self.sender_device_id == other.sender_device_id
            && self.sender_name == other.sender_name
            && self.target_device_id == other.target_device_id
            && self.created_at == other.created_at
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AssistantItem {
    #[serde(default)]
    pub id: String,
    pub kind: AssistantItemKind,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub size: i64,
    pub created_at: DateTime<Utc>,
    #[serde(default)]
    pub sender_device_id: String,
    #[serde(default)]
    pub sender_name: String,
    #[serde(default)]
    pub target_device_id: Option<String>,
    #[serde(default)]
    pub conversation_id: Option<String>,
    #[serde(default)]
    pub provenance: Option<String>,
    #[serde(default)]
    pub source_relay: Option<String>,
    #[serde(default)]
    pub deposit_routes: Vec<AssistantDepositRoute>,
    #[serde(default)]
    pub shared_storage: Option<SharedPublishResult>,
    #[serde(default)]
    pub shared_request_checked_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub shared_request_revision: Option<i64>,
    #[serde(default = "default_item_state")]
    pub state: AssistantItemState,
    #[serde(default)]
    pub transport_route: Option<String>,
    #[serde(default)]
    pub bytes_done: i64,
    #[serde(default)]
    pub local_path: Option<String>,
    #[serde(default)]
    pub manual_download_only: bool,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub receipts: Vec<AssistantReceipt>,
    #[serde(default)]
    pub attempts: i32,
    #[serde(default)]
    pub receipt_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub receipt_checked_at: Option<DateTime<Utc>>,
}

fn default_item_state() -> AssistantItemState {
    AssistantItemState::Queued
}

impl AssistantItem {
    pub fn allows_automatic_download(&self) -> bool {
        !self.manual_download_only && self.size <= crate::validation::AUTOMATIC_DOWNLOAD_LIMIT
    }

    pub fn can_cancel(&self) -> bool {
        matches!(
            self.state,
            AssistantItemState::Queued
                | AssistantItemState::Sending
                | AssistantItemState::Stored
                | AssistantItemState::Failed
                | AssistantItemState::Downloading
        ) && self.receipts.is_empty()
    }

    pub fn is_external_content_uri(path: &str) -> bool {
        path.len() >= 10 && path[..10].eq_ignore_ascii_case("content://")
    }

    pub fn has_local_content(&self) -> bool {
        if self.kind == AssistantItemKind::Text {
            self.text.is_some()
        } else {
            match self.local_path.as_deref() {
                Some(p) if !p.is_empty() => {
                    Self::is_external_content_uri(p) || std::path::Path::new(p).exists()
                }
                _ => false,
            }
        }
    }

    pub fn open_target(&self) -> AssistantOpenTarget {
        if self.kind == AssistantItemKind::Text {
            return match &self.text {
                Some(text) => AssistantOpenTarget {
                    path: None,
                    text: Some(text.clone()),
                    needs_download: false,
                },
                None => AssistantOpenTarget {
                    path: None,
                    text: None,
                    needs_download: true,
                },
            };
        }
        if self.has_local_content() {
            AssistantOpenTarget {
                path: self.local_path.clone(),
                text: None,
                needs_download: false,
            }
        } else {
            AssistantOpenTarget {
                path: None,
                text: None,
                needs_download: true,
            }
        }
    }

    pub fn to_manifest(&self) -> AssistantManifest {
        AssistantManifest {
            version: 1,
            id: self.id.clone(),
            kind: self.kind,
            text: self.text.clone(),
            name: self.name.clone(),
            size: self.size,
            created_at: self.created_at,
            sender_device_id: self.sender_device_id.clone(),
            sender_name: self.sender_name.clone(),
            target_device_id: self.target_device_id.clone(),
        }
    }

    pub fn is_shared_for(&self, conversation_id: &str) -> bool {
        self.conversation_id.as_deref() == Some(conversation_id)
            && matches!(
                self.provenance.as_deref(),
                Some(PROVENANCE_LOCAL_SHARED | PROVENANCE_SHARED_RELAY | PROVENANCE_DIRECT_SHARED)
            )
    }

    pub fn is_private(&self) -> bool {
        matches!(
            self.provenance.as_deref(),
            Some(PROVENANCE_LOCAL_DEVICE | PROVENANCE_PAIRED_INBOX | PROVENANCE_DIRECT_DEVICE)
        )
    }

    pub fn conversation_key(&self, local_device_id: &str) -> String {
        if let Some(ref cid) = self.conversation_id {
            if !cid.is_empty() && self.is_shared_for(cid) {
                return format!("shared:{cid}");
            }
        }
        if self.is_private() {
            let peer = if self.sender_device_id == local_device_id {
                self.target_device_id.as_deref()
            } else {
                Some(self.sender_device_id.as_str())
            };
            if let Some(p) = peer {
                if !p.is_empty() && p != local_device_id {
                    return format!("device:{p}");
                }
            }
        }
        CONVERSATION_HISTORY.to_string()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AssistantOpenTarget {
    pub path: Option<String>,
    pub text: Option<String>,
    pub needs_download: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AssistantPreferences {
    #[serde(default)]
    pub draft_text: Option<String>,
    #[serde(default)]
    pub attachment_paths: Vec<String>,
    #[serde(default)]
    pub target_device_id: Option<String>,
    #[serde(default)]
    pub saved_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub scroll_offset: f64,
    #[serde(default)]
    pub last_read_at: Option<DateTime<Utc>>,
}

impl AssistantPreferences {
    pub fn same_value(&self, other: &Self) -> bool {
        self.draft_text == other.draft_text
            && self.target_device_id == other.target_device_id
            && self.scroll_offset == other.scroll_offset
            && self.last_read_at == other.last_read_at
            && paths_equal(&self.attachment_paths, &other.attachment_paths)
    }

    pub fn normalize(mut self) -> Self {
        if !self.scroll_offset.is_finite() || self.scroll_offset < 0.0 {
            self.scroll_offset = 0.0;
        }
        if let Some(ref t) = self.draft_text {
            match crate::validation::validate_draft_text(t) {
                Ok(v) => self.draft_text = v,
                Err(_) => self.draft_text = None,
            }
        }
        if let Some(ref target) = self.target_device_id {
            if validate_device_id(target).is_err() {
                self.target_device_id = None;
            }
        }
        let mut kept: Vec<String> = Vec::new();
        for p in self.attachment_paths {
            if p.trim().is_empty() || !crate::validation::is_absolute_path(&p) {
                continue;
            }
            if kept.len() >= crate::validation::MAX_ATTACHMENT_PATHS {
                break;
            }
            if !kept.iter().any(|existing| same_path(existing, &p)) {
                kept.push(p);
            }
        }
        self.attachment_paths = kept;
        self
    }
}

pub fn same_path(a: &str, b: &str) -> bool {
    if cfg!(windows) {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

fn paths_equal(a: &[String], b: &[String]) -> bool {
    a.len() == b.len() && a.iter().zip(b.iter()).all(|(x, y)| same_path(x, y))
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AssistantState {
    #[serde(default = "default_one")]
    pub version: i32,
    #[serde(default)]
    pub identity: Option<AssistantIdentity>,
    #[serde(default)]
    pub items: Vec<AssistantItem>,
    #[serde(default)]
    pub known_remote_ids: Vec<String>,
    #[serde(default)]
    pub preferences: Option<AssistantPreferences>,
    #[serde(default)]
    pub active_conversation_key: Option<String>,
    #[serde(default)]
    pub drafts: HashMap<String, AssistantPreferences>,
}

impl Default for AssistantState {
    fn default() -> Self {
        Self {
            version: 1,
            identity: None,
            items: Vec::new(),
            known_remote_ids: Vec::new(),
            preferences: None,
            active_conversation_key: None,
            drafts: HashMap::new(),
        }
    }
}

impl AssistantState {
    pub const MAX_KNOWN_REMOTE_IDS: usize = 2000;

    pub fn find(&self, item_id: &str) -> Option<&AssistantItem> {
        self.items.iter().find(|item| item.id == item_id)
    }

    pub fn find_mut(&mut self, item_id: &str) -> Option<&mut AssistantItem> {
        self.items.iter_mut().find(|item| item.id == item_id)
    }

    pub fn remember_all(&mut self, oldest_first: &[String]) {
        let mut fresh_set = std::collections::HashSet::new();
        let mut ordered = Vec::new();
        for id in oldest_first {
            if fresh_set.insert(id.clone()) {
                ordered.push(id.clone());
            }
        }
        if ordered.is_empty() {
            return;
        }
        ordered.reverse();
        for old in &self.known_remote_ids {
            if !fresh_set.contains(old) {
                ordered.push(old.clone());
            }
        }
        ordered.truncate(Self::MAX_KNOWN_REMOTE_IDS);
        self.known_remote_ids = ordered;
    }

    pub fn remember(&mut self, item_id: &str) {
        self.remember_all(&[item_id.to_string()]);
    }

    pub fn try_cancel(&mut self, item_id: &str) -> bool {
        let Some(item) = self.find_mut(item_id) else {
            return false;
        };
        if !item.can_cancel() {
            return false;
        }
        item.state = AssistantItemState::Cancelled;
        item.error = None;
        true
    }

    pub fn draft_key_for(identity: &AssistantIdentity, draft: Option<&AssistantPreferences>) -> String {
        if let Some(target) = draft.and_then(|d| d.target_device_id.as_deref()) {
            if !target.is_empty() && target != identity.device_id {
                return format!("device:{target}");
            }
        }
        format!("shared:{}", identity.conversation_id)
    }

    pub fn migrate_drafts(&mut self) {
        if self.active_conversation_key.is_some() {
            return;
        }
        let Some(ref identity) = self.identity else {
            return;
        };
        let key = Self::draft_key_for(identity, self.preferences.as_ref());
        if let Some(ref prefs) = self.preferences {
            self.drafts.entry(key.clone()).or_insert_with(|| prefs.clone());
        }
        self.active_conversation_key = Some(key);
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CloudAttachmentOffer {
    #[serde(default = "default_one")]
    pub version: i32,
    pub conversation_id: String,
    pub message: AssistantManifest,
    pub capability: String,
    pub sender_device_id: String,
    pub expires_at: DateTime<Utc>,
    #[serde(default = "default_cloud_stream_route")]
    pub route: String,
}

impl CloudAttachmentOffer {
    pub fn create(conversation_id: &str, message: &AssistantManifest) -> Result<Self> {
        let conversation = validate_device_id(conversation_id)?;
        let validated = message.validate()?;
        if validated.target_device_id.is_some() || validated.kind == AssistantItemKind::Text {
            bail!("网盘附件只支持共享附件消息。");
        }
        Ok(Self {
            version: 1,
            conversation_id: conversation,
            sender_device_id: validated.sender_device_id.clone(),
            message: validated,
            capability: new_hex_key()?,
            expires_at: Utc::now() + Duration::days(6),
            route: CLOUD_STREAM_ROUTE.to_string(),
        })
    }

    pub fn matches(
        &self,
        request: &CloudPayloadRequest,
        conversation_id: &str,
        now: DateTime<Utc>,
    ) -> bool {
        self.conversation_id == conversation_id
            && self.message.id == request.item_id
            && self.capability == request.capability
            && self.message.size == request.size
            && self.message.target_device_id.is_none()
            && self.message.kind != AssistantItemKind::Text
            && now < self.expires_at
            && now < request.expires_at
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CloudPayloadRequest {
    pub request_id: String,
    pub item_id: String,
    pub capability: String,
    pub size: i64,
    pub expires_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CloudPayloadMapping {
    pub offer: CloudAttachmentOffer,
    pub account_id: String,
    pub mount_path: String,
    pub object_path: String,
    pub uploaded: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub share: Option<QuarkShareDescriptor>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CloudShareLocator {
    #[serde(default = "default_one")]
    pub version: i32,
    pub conversation_id: String,
    pub message: AssistantManifest,
    pub expires_at: DateTime<Utc>,
    pub share: QuarkShareDescriptor,
}

impl CloudShareLocator {
    pub fn validate(&self, conversation: &str, expected: &AssistantManifest) -> Result<()> {
        if self.version != 1
            || self.conversation_id != conversation
            || expected.target_device_id.is_some()
            || expected.kind == AssistantItemKind::Text
            || self.expires_at <= Utc::now()
        {
            bail!("网盘分享已失效或不属于当前会话。");
        }
        if !expected.same_message(&self.message) {
            bail!("同一共享条目 id 对应了不同内容，已拒绝合并。");
        }
        if self.share.share_id.is_empty() || self.share.file_id.is_empty() {
            bail!("网盘分享信息不完整。");
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SharedLocator {
    #[serde(default = "default_one")]
    pub version: i32,
    pub message: AssistantManifest,
    #[serde(default = "default_tail_payload_route")]
    pub payload_route: String,
}

impl SharedLocator {
    pub fn validate(&self, expected_id: Option<&str>) -> Result<Self> {
        if self.version != 1 || self.payload_route != TAIL_PAYLOAD_ROUTE {
            bail!("共享附件使用了不支持的定位协议或路由。");
        }
        let msg = self.message.validate()?;
        if msg.target_device_id.is_some() {
            bail!("私聊条目不能发布到共享会话。");
        }
        if let Some(expected) = expected_id {
            if msg.id != expected {
                bail!("共享记录与目录不一致。");
            }
        }
        if msg.kind == AssistantItemKind::Text {
            bail!("文字消息不需要附件定位记录。");
        }
        Ok(Self {
            version: 1,
            message: msg,
            payload_route: TAIL_PAYLOAD_ROUTE.to_string(),
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SharedPublicCopyCompletion {
    pub version: i32,
    pub item_id: String,
    pub committed_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SharedPublicCopyRequest {
    #[serde(default = "default_one")]
    pub version: i32,
    pub item_id: String,
    pub device_id: String,
    pub requested_at: DateTime<Utc>,
    #[serde(default = "default_copy_reason")]
    pub reason: String,
}

fn default_copy_reason() -> String {
    "tail-unreachable".to_string()
}

impl SharedPublicCopyRequest {
    pub fn validate(&self, expected_id: &str, expected_device: &str) -> Result<()> {
        validate_item_id(&self.item_id)?;
        validate_device_id(&self.device_id)?;
        if self.version != 1
            || self.item_id != expected_id
            || self.device_id != expected_device
            || !matches!(self.reason.as_str(), "tail-unreachable" | "tail-unavailable")
        {
            bail!("共享附件请求与目录不一致或格式无效。");
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct OwnDevice {
    pub device_id: String,
    pub name: String,
    pub address: String,
    pub confirmed_at: DateTime<Utc>,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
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
    pub fn encode(&self) -> Result<String> {
        let bytes = serde_json::to_vec(self)?;
        Ok(format!("{INBOX_CODE_SCHEME}{}", base64_url_encode_nopad(&bytes)))
    }

    pub fn try_parse(code: &str) -> Option<Self> {
        let rest = code.trim().strip_prefix(INBOX_CODE_SCHEME)?;
        let raw = base64_url_decode(rest).ok()?;
        let parsed: Self = serde_json::from_slice(&raw).ok()?;
        if validate_device_id(&parsed.inbox_id).is_err() {
            return None;
        }
        if validate_hex_key_64(&parsed.deposit_key, "bad").is_err() {
            return None;
        }
        Some(Self {
            inbox_id: parsed.inbox_id,
            deposit_key: parsed.deposit_key.to_ascii_lowercase(),
        })
    }
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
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
    pub fn create_new(inbox_id: Option<String>) -> Result<Self> {
        let id = match inbox_id {
            Some(v) => validate_device_id(&v)?,
            None => crate::redact::new_inbox_id()?,
        };
        Ok(Self {
            inbox_id: id,
            owner_key: new_hex_key()?,
            deposit_key: new_hex_key()?,
        })
    }

    pub fn pairing(&self) -> PublicInboxPairing {
        PublicInboxPairing {
            inbox_id: self.inbox_id.clone(),
            deposit_key: self.deposit_key.clone(),
        }
    }

    pub fn to_json(&self) -> Result<String> {
        Ok(serde_json::to_string(self)?)
    }

    pub fn try_parse_json(raw: &str) -> Option<Self> {
        let parsed: Self = serde_json::from_str(raw).ok()?;
        if validate_device_id(&parsed.inbox_id).is_err() {
            return None;
        }
        if validate_hex_key_64(&parsed.owner_key, "bad").is_err() {
            return None;
        }
        if validate_hex_key_64(&parsed.deposit_key, "bad").is_err() {
            return None;
        }
        Some(parsed)
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum PublicInboxItemKind {
    Text,
    Image,
    File,
}

impl PublicInboxItemKind {
    pub fn to_wire(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Image => "image",
            Self::File => "file",
        }
    }

    pub fn parse_wire(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "text" => Some(Self::Text),
            "image" => Some(Self::Image),
            "file" => Some(Self::File),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PublicInboxItem {
    pub item_id: String,
    pub kind: PublicInboxItemKind,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub size: i64,
    #[serde(default)]
    pub created_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub sender_device_id: Option<String>,
    #[serde(default)]
    pub sender_name: Option<String>,
    #[serde(default)]
    pub target_device_id: Option<String>,
}

impl PublicInboxItem {
    pub fn validate(&self) -> Result<()> {
        if !is_lower_hex_32(&self.item_id) {
            bail!("收件箱条目的 itemId 不是 32 位小写十六进制：{}", self.item_id);
        }
        if self.size < 0 {
            bail!("收件箱条目长度不能为负数。");
        }
        if self.kind == PublicInboxItemKind::Text {
            if self.name.is_some() {
                bail!("收件箱响应给文本条目带了文件名。");
            }
        } else {
            let name = self.name.as_deref().unwrap_or("");
            validate_file_name(name).map_err(|e| anyhow::anyhow!("收件箱条目的文件名不可用：{e}"))?;
        }
        validate_optional_sender_name(self.sender_name.as_deref())?;
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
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

impl Pairing {
    pub fn decode(code: &str) -> Result<Self> {
        let trimmed = code.trim();
        if trimmed.starts_with(LINK_PREFIX) {
            bail!("这是文件助手连接码，请用 file-transfer.assistant.link.preview 预览、file-transfer.assistant.link.import 导入。");
        }
        if !trimmed.starts_with(PAIR_PREFIX) || code.len() > 4096 {
            bail!("请粘贴对方 MPT 中复制的设备连接码。");
        }
        let raw = base64_url_decode(&trimmed[PAIR_PREFIX.len()..])
            .map_err(|_| anyhow::anyhow!("设备连接码无效：内容无法识别。"))?;
        let mut parsed: Self = serde_json::from_slice(&raw)
            .map_err(|_| anyhow::anyhow!("设备连接码无效：内容无法识别。"))?;
        if parsed.device_id.trim().is_empty() {
            bail!("设备连接码无效：缺少设备标识。");
        }
        if parsed.token.trim().is_empty() {
            bail!("设备连接码无效：缺少配对密钥。");
        }
        validate_device_id(&parsed.device_id)?;
        if !is_valid_token(&parsed.token) {
            bail!("设备连接码无效：配对密钥不正确。");
        }
        if parsed.name.chars().count() > MAX_SENDER_NAME_CHARS
            || parsed.name.chars().any(char::is_control)
        {
            bail!("设备连接码无效：设备名称不正确。");
        }
        parsed.address = parsed.address.trim().to_string();
        if !parsed.address.is_empty() {
            let ip: std::net::IpAddr = parsed
                .address
                .parse()
                .map_err(|_| anyhow::anyhow!("设备连接码无效：直连地址必须是局域网或 Tailscale 私网地址。"))?;
            if !is_private_direct_address(ip) {
                bail!("设备连接码无效：直连地址必须是局域网或 Tailscale 私网地址。");
            }
        }
        if let Some(ref inbox) = parsed.inbox {
            if validate_device_id(&inbox.inbox_id).is_err()
                || validate_hex_key_64(&inbox.deposit_key, "bad").is_err()
            {
                bail!("设备连接码无效：收件箱信息不正确。");
            }
        }
        Ok(parsed)
    }
}

/// One-time assistant link code (`mpt://assistant/...`, decodes legacy `mpt://link/...`).
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct LinkCodePayload {
    pub version: i32,
    pub conversation_id: String,
    pub key: String,
    pub device_id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub address: String,
    pub port: u16,
    #[serde(default)]
    pub platform: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cloud: Option<String>,
}

impl std::fmt::Debug for LinkCodePayload {
    fn fmt(&self,f:&mut std::fmt::Formatter<'_>)->std::fmt::Result {f.debug_struct("LinkCodePayload").field("version",&self.version).finish_non_exhaustive()}
}
impl LinkCodePayload {
    pub fn encode(&self) -> Result<String> {
        let bytes = serde_json::to_vec(self)?;
        Ok(format!("{LINK_PREFIX}{}", base64_url_encode_nopad(&bytes)))
    }

    pub fn decode(code: &str) -> Result<Self> {
        let trimmed = code.trim();
        if trimmed.is_empty() || trimmed.len() > 16384 {
            bail!("请粘贴或扫描“连接我的设备”里的连接码。");
        }
        if trimmed.starts_with(PAIR_PREFIX) {
            bail!("这是设备连接码，请在“更多设置”的“添加设备”中导入。");
        }
        if trimmed.starts_with(CLOUD_PREFIX) {
            bail!("这是网盘连接码，请在“更多设置”的“网盘中转”中导入。");
        }
        let encoded = if let Some(rest) = trimmed.strip_prefix(LINK_PREFIX) {
            rest
        } else if let Some(rest) = trimmed.strip_prefix(LEGACY_LINK_PREFIX) {
            rest
        } else {
            bail!("请粘贴或扫描“连接我的设备”里的连接码。");
        };
        let raw = base64_url_decode(encoded)
            .map_err(|_| anyhow::anyhow!("连接码无效：内容无法识别。"))?;
        let mut payload: Self = serde_json::from_slice(&raw)
            .map_err(|_| anyhow::anyhow!("连接码无效：内容无法识别。"))?;
        if payload.version != 1 {
            bail!("连接码无效：不支持的版本 {}。", payload.version);
        }
        if payload.conversation_id.trim().is_empty() {
            bail!("连接码无效：缺少会话标识。");
        }
        if payload.device_id.trim().is_empty() {
            bail!("连接码无效：缺少设备标识。");
        }
        if payload.key.trim().is_empty() {
            bail!("连接码无效：缺少会话密钥。");
        }
        validate_device_id(&payload.conversation_id)?;
        validate_device_id(&payload.device_id)?;
        validate_hex_key_64(&payload.key, "连接码无效：会话密钥格式不正确。")?;
        if payload.name.chars().count() > MAX_SENDER_NAME_CHARS
            || payload.name.chars().any(char::is_control)
        {
            bail!("连接码无效：设备名称不正确。");
        }
        if !payload.address.is_empty() && payload.address.parse::<std::net::IpAddr>().is_err() {
            bail!("连接码无效：地址格式不正确。");
        }
        if let Some(ref cloud) = payload.cloud {
            if !cloud.is_empty() {
                let conn = CloudConnection::decode(cloud)
                    .map_err(|_| anyhow::anyhow!("连接码无效：网盘配置无法识别。"))?;
                payload.cloud = Some(conn.encode()?);
            }
        }
        Ok(payload)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PublishEntry {
    pub path: String,
    pub name: String,
    pub time: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct FileResult {
    pub path: String,
    pub name: String,
    pub state: String,
    pub delivery: String,
    pub peer: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BatchResult {
    pub id: String,
    pub outcomes: Vec<FileResult>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AssistantStoredFile {
    pub item_id: String,
    pub name: String,
    pub bytes: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AssistantCleanupResult {
    pub freed_bytes: i64,
    pub removed: Vec<String>,
    pub errors: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModuleEvent {
    pub module_id: String,
    pub seq: u64,
    pub event_type: String,
    pub timestamp: DateTime<Utc>,
    pub payload: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CommandDescriptor {
    pub id: String,
    pub module_id: String,
    pub name: String,
    pub subtitle: String,
    pub kind: String,
    pub timeout_ms: i64,
    pub supports_cancellation: bool,
}

/// Helper to build a text manifest from validated inputs.
pub fn validate_text_for_send(text: &str) -> Result<String> {
    validate_message_text(text)
}
