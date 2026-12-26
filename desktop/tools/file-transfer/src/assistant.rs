use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use anyhow::{Context, bail};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Mutex;

use crate::encoding::{new_uuid_n, now_rfc3339, parse_rfc3339_ms};
use crate::files::{
    COPY_BUFFER_BYTES, PARTIAL_PREFIX, PARTIAL_SUFFIX, is_reparse_or_symlink, partial_path,
    sweep_partials_recursive, validate_device_id, validate_file_name, write_atomic,
};

pub const MAX_KNOWN_REMOTE_IDS: usize = 2000;
pub const MAX_TEXT_CHARACTERS: usize = 8192;
pub const MAX_SENDER_NAME_LENGTH: usize = 100;
pub const MAX_PAYLOAD_BYTES: u64 = 16u64 << 30;
pub const AUTOMATIC_DOWNLOAD_LIMIT: u64 = 15 * 1024 * 1024;
pub const MAX_ATTACHMENT_PATHS: usize = 1000;

pub const IMAGE_EXTENSIONS: &[&str] = &[
    ".png", ".jpg", ".jpeg", ".gif", ".webp", ".bmp", ".heic", ".heif", ".avif", ".tif", ".tiff",
];

pub const CONV_HISTORY: &str = "history";
pub const PROV_LOCAL_SHARED: &str = "local-shared";
pub const PROV_LOCAL_DEVICE: &str = "local-device";
pub const PROV_SHARED_RELAY: &str = "shared-relay";
pub const PROV_PAIRED_INBOX: &str = "paired-inbox";
pub const PROV_DIRECT_SHARED: &str = "direct-shared";
pub const PROV_DIRECT_DEVICE: &str = "direct-device";

const STATE_FILE_NAME: &str = "assistant.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssistantItemKind {
    Text,
    Image,
    File,
}

impl AssistantItemKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Image => "image",
            Self::File => "file",
        }
    }

    pub fn from_wire(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "text" => Some(Self::Text),
            "image" => Some(Self::Image),
            "file" => Some(Self::File),
            _ => None,
        }
    }
}

impl Serialize for AssistantItemKind {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for AssistantItemKind {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let v = serde_json::Value::deserialize(deserializer)?;
        match v {
            serde_json::Value::String(s) => Self::from_wire(&s)
                .ok_or_else(|| serde::de::Error::custom(format!("无法识别的助手字段值：{s}。"))),
            serde_json::Value::Number(n) => match n.as_i64() {
                Some(0) => Ok(Self::Text),
                Some(1) => Ok(Self::Image),
                Some(2) => Ok(Self::File),
                _ => Err(serde::de::Error::custom(format!("无法识别的助手字段值：{n}。"))),
            },
            other => Err(serde::de::Error::custom(format!(
                "无法识别的助手字段值：{other}。"
            ))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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

    pub fn from_wire(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "queued" => Some(Self::Queued),
            "sending" => Some(Self::Sending),
            "stored" => Some(Self::Stored),
            "delivered" => Some(Self::Delivered),
            "downloading" => Some(Self::Downloading),
            "available" => Some(Self::Available),
            "failed" => Some(Self::Failed),
            "cancelled" => Some(Self::Cancelled),
            _ => None,
        }
    }
}

impl Serialize for AssistantItemState {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for AssistantItemState {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let v = serde_json::Value::deserialize(deserializer)?;
        match v {
            serde_json::Value::String(s) => Self::from_wire(&s)
                .ok_or_else(|| serde::de::Error::custom(format!("无法识别的助手字段值：{s}。"))),
            serde_json::Value::Number(n) => match n.as_i64() {
                Some(0) => Ok(Self::Queued),
                Some(1) => Ok(Self::Sending),
                Some(2) => Ok(Self::Stored),
                Some(3) => Ok(Self::Delivered),
                Some(4) => Ok(Self::Downloading),
                Some(5) => Ok(Self::Available),
                Some(6) => Ok(Self::Failed),
                Some(7) => Ok(Self::Cancelled),
                _ => Err(serde::de::Error::custom(format!("无法识别的助手字段值：{n}。"))),
            },
            other => Err(serde::de::Error::custom(format!(
                "无法识别的助手字段值：{other}。"
            ))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssistantIdentity {
    pub device_id: String,
    pub name: String,
    pub conversation_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssistantDepositRoute {
    pub relay_id: String,
    pub attempted_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stored_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SharedPublishResult {
    pub locator_published: bool,
    pub public_stored: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tail_stored: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssistantReceipt {
    #[serde(default)]
    pub item_id: String,
    #[serde(default)]
    pub device_id: String,
    #[serde(default)]
    pub device_name: String,
    #[serde(default)]
    pub saved_at: String,
    #[serde(default)]
    pub bytes: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssistantManifest {
    pub version: i32,
    pub id: String,
    pub kind: AssistantItemKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub size: i64,
    pub created_at: String,
    pub sender_device_id: String,
    pub sender_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_device_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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
    #[serde(default)]
    pub created_at: String,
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
    pub shared_request_checked_at: Option<String>,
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
    pub receipt_at: Option<String>,
    #[serde(default)]
    pub receipt_checked_at: Option<String>,
}

fn default_item_state() -> AssistantItemState {
    AssistantItemState::Queued
}

impl AssistantItem {
    pub fn allows_automatic_download(&self) -> bool {
        !self.manual_download_only && self.size >= 0 && (self.size as u64) <= AUTOMATIC_DOWNLOAD_LIMIT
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

    pub fn to_manifest(&self) -> AssistantManifest {
        AssistantManifest {
            version: 1,
            id: self.id.clone(),
            kind: self.kind,
            text: self.text.clone(),
            name: self.name.clone(),
            size: self.size,
            created_at: self.created_at.clone(),
            sender_device_id: self.sender_device_id.clone(),
            sender_name: self.sender_name.clone(),
            target_device_id: self.target_device_id.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssistantOpenTarget {
    pub path: Option<String>,
    pub text: Option<String>,
    pub needs_download: bool,
}

#[derive(Debug, Clone, Default)]
pub struct AssistantDraft {
    pub text: Option<String>,
    pub paths: Vec<String>,
    pub target_device_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct AssistantPreferences {
    #[serde(default)]
    pub draft_text: Option<String>,
    #[serde(default)]
    pub attachment_paths: Vec<String>,
    #[serde(default)]
    pub target_device_id: Option<String>,
    #[serde(default)]
    pub saved_at: Option<String>,
    #[serde(default)]
    pub scroll_offset: f64,
    #[serde(default)]
    pub last_read_at: Option<String>,
}

impl AssistantPreferences {
    pub fn same_values(&self, other: &Self) -> bool {
        self.draft_text == other.draft_text
            && self.target_device_id == other.target_device_id
            && self.scroll_offset == other.scroll_offset
            && self.last_read_at == other.last_read_at
            && self.attachment_paths.len() == other.attachment_paths.len()
            && self
                .attachment_paths
                .iter()
                .zip(other.attachment_paths.iter())
                .all(|(a, b)| path_eq(a, b))
    }

    pub fn is_empty_default(&self) -> bool {
        self.draft_text.is_none()
            && self.target_device_id.is_none()
            && self.attachment_paths.is_empty()
            && self.scroll_offset == 0.0
            && self.last_read_at.is_none()
    }
}

pub fn path_eq(a: &str, b: &str) -> bool {
    if cfg!(windows) {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

pub fn path_key(p: &str) -> String {
    if cfg!(windows) {
        p.to_ascii_lowercase()
    } else {
        p.to_string()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssistantState {
    #[serde(default = "default_state_version")]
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

fn default_state_version() -> i32 {
    1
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
    pub fn find(&self, item_id: &str) -> Option<&AssistantItem> {
        self.items.iter().find(|i| i.id == item_id)
    }

    pub fn find_mut(&mut self, item_id: &str) -> Option<&mut AssistantItem> {
        self.items.iter_mut().find(|i| i.id == item_id)
    }

    pub fn remember(&mut self, item_id: String) {
        self.remember_all(vec![item_id]);
    }

    /// Remembers discovered remote ids (feed oldest-first so newest stay at front of the cap).
    pub fn remember_all(&mut self, oldest_first: Vec<String>) {
        let mut ordered = Vec::new();
        let mut fresh = HashSet::new();
        for id in oldest_first {
            if fresh.insert(id.clone()) {
                ordered.push(id);
            }
        }
        if ordered.is_empty() {
            return;
        }
        ordered.reverse();
        for existing in &self.known_remote_ids {
            if !fresh.contains(existing) {
                ordered.push(existing.clone());
            }
        }
        if ordered.len() > MAX_KNOWN_REMOTE_IDS {
            ordered.truncate(MAX_KNOWN_REMOTE_IDS);
        }
        self.known_remote_ids = ordered;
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
}

pub fn is_external_content_uri(path: Option<&str>) -> bool {
    match path {
        Some(p) if !p.is_empty() => p.len() >= 10 && p[..10].eq_ignore_ascii_case("content://"),
        _ => false,
    }
}

pub fn has_local_content(item: &AssistantItem) -> bool {
    if item.kind == AssistantItemKind::Text {
        item.text.is_some()
    } else if let Some(ref path) = item.local_path {
        !path.is_empty() && (is_external_content_uri(Some(path)) || Path::new(path).exists())
    } else {
        false
    }
}

pub fn open_target(item: &AssistantItem) -> AssistantOpenTarget {
    if item.kind == AssistantItemKind::Text {
        match item.text {
            Some(ref t) => AssistantOpenTarget {
                path: None,
                text: Some(t.clone()),
                needs_download: false,
            },
            None => AssistantOpenTarget {
                path: None,
                text: None,
                needs_download: true,
            },
        }
    } else if has_local_content(item) {
        AssistantOpenTarget {
            path: item.local_path.clone(),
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

pub mod conversations {
    use super::*;

    pub fn shared(id: &str) -> anyhow::Result<String> {
        Ok(format!("shared:{}", validate_device_id(id)?))
    }

    pub fn device(id: &str) -> anyhow::Result<String> {
        Ok(format!("device:{}", validate_device_id(id)?))
    }

    pub fn is_shared(item: &AssistantItem, conversation_id: &str) -> bool {
        item.conversation_id.as_deref() == Some(conversation_id)
            && matches!(
                item.provenance.as_deref(),
                Some(PROV_LOCAL_SHARED) | Some(PROV_SHARED_RELAY) | Some(PROV_DIRECT_SHARED)
            )
    }

    pub fn is_private(item: &AssistantItem) -> bool {
        matches!(
            item.provenance.as_deref(),
            Some(PROV_LOCAL_DEVICE) | Some(PROV_PAIRED_INBOX) | Some(PROV_DIRECT_DEVICE)
        )
    }

    pub fn key(item: &AssistantItem, local_device_id: &str) -> String {
        if let Some(ref conv_id) = item.conversation_id {
            if !conv_id.is_empty() && is_shared(item, conv_id) {
                return format!("shared:{conv_id}");
            }
        }
        if is_private(item) {
            let peer = if item.sender_device_id == local_device_id {
                item.target_device_id.as_deref()
            } else {
                Some(item.sender_device_id.as_str())
            };
            if let Some(p) = peer {
                if !p.is_empty() && p != local_device_id {
                    return format!("device:{p}");
                }
            }
        }
        CONV_HISTORY.to_string()
    }

    pub fn draft_key(identity: &AssistantIdentity, draft: Option<&AssistantPreferences>) -> String {
        if let Some(d) = draft {
            if let Some(ref target) = d.target_device_id {
                if !target.is_empty() && target != &identity.device_id {
                    return format!("device:{target}");
                }
            }
        }
        format!("shared:{}", identity.conversation_id)
    }

    pub fn migrate_drafts(state: &mut AssistantState) {
        if state.active_conversation_key.is_some() {
            return;
        }
        let Some(ref identity) = state.identity else {
            return;
        };
        let key = draft_key(identity, state.preferences.as_ref());
        if let Some(ref prefs) = state.preferences {
            if !state.drafts.contains_key(&key) {
                state.drafts.insert(key.clone(), prefs.clone());
            }
        }
        state.active_conversation_key = Some(key);
    }

    pub fn validate_key(key: &str) -> anyhow::Result<String> {
        if key == CONV_HISTORY {
            return Ok(CONV_HISTORY.to_string());
        }
        if let Some(rest) = key.strip_prefix("shared:") {
            return shared(rest);
        }
        if let Some(rest) = key.strip_prefix("device:") {
            return device(rest);
        }
        bail!("会话标识无效。");
    }
}

pub mod preference_rules {
    use super::*;

    pub fn validate_text(value: Option<&str>) -> anyhow::Result<Option<String>> {
        let Some(v) = value else {
            return Ok(None);
        };
        if v.is_empty() {
            return Ok(None);
        }
        if v.chars().count() > MAX_TEXT_CHARACTERS {
            bail!("草稿不能超过 {MAX_TEXT_CHARACTERS} 个字符。");
        }
        if v.chars()
            .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
        {
            bail!("草稿包含不支持的控制字符。");
        }
        Ok(Some(v.to_string()))
    }

    pub fn validate_target(value: Option<&str>) -> anyhow::Result<Option<String>> {
        let Some(v) = value else {
            return Ok(None);
        };
        if v.is_empty() {
            return Ok(None);
        }
        Ok(Some(validate_device_id(v)?))
    }

    pub fn validate_attachments(paths: &[String]) -> anyhow::Result<Vec<String>> {
        let mut result = Vec::new();
        let mut seen = HashSet::new();
        for p in paths {
            if p.trim().is_empty() {
                continue;
            }
            if !Path::new(p).is_absolute() {
                bail!("附件路径必须是绝对路径。");
            }
            if seen.insert(path_key(p)) {
                result.push(p.clone());
            }
        }
        if result.len() > MAX_ATTACHMENT_PATHS {
            bail!("待发送附件最多 {MAX_ATTACHMENT_PATHS} 个。");
        }
        Ok(result)
    }

    pub fn normalize(prefs: Option<AssistantPreferences>) -> Option<AssistantPreferences> {
        let p = prefs?;
        let draft_text = validate_text(p.draft_text.as_deref()).unwrap_or(None);
        let target_device_id = validate_target(p.target_device_id.as_deref()).unwrap_or(None);
        let mut kept = Vec::new();
        let mut seen = HashSet::new();
        for path in p.attachment_paths {
            if path.trim().is_empty() || !Path::new(&path).is_absolute() {
                continue;
            }
            if kept.len() >= MAX_ATTACHMENT_PATHS {
                break;
            }
            if seen.insert(path_key(&path)) {
                kept.push(path);
            }
        }
        let scroll_offset = if p.scroll_offset.is_finite() && p.scroll_offset >= 0.0 {
            p.scroll_offset
        } else {
            0.0
        };
        Some(AssistantPreferences {
            draft_text,
            attachment_paths: kept,
            target_device_id,
            saved_at: p.saved_at,
            scroll_offset,
            last_read_at: p.last_read_at,
        })
    }
}

pub mod validation {
    use super::*;

    pub fn item_id(value: &str) -> anyhow::Result<String> {
        if crate::codes::is_item_id(value) || is_hex_32(value) {
            Ok(value.to_string())
        } else {
            bail!("助手条目 id 无效。");
        }
    }

    fn is_hex_32(value: &str) -> bool {
        value.len() == 32 && value.bytes().all(|b| b.is_ascii_hexdigit())
    }

    pub fn name(value: &str) -> anyhow::Result<String> {
        let len = value.chars().count();
        if !(1..=MAX_SENDER_NAME_LENGTH).contains(&len) || value.chars().any(char::is_control) {
            bail!("助手设备名称无效。");
        }
        Ok(value.to_string())
    }

    pub fn identity(id: &AssistantIdentity) -> anyhow::Result<()> {
        validate_device_id(&id.device_id)?;
        validate_device_id(&id.conversation_id)?;
        name(&id.name)?;
        Ok(())
    }

    pub fn text(value: &str) -> anyhow::Result<String> {
        if value.trim().is_empty() {
            bail!("要发送的文字不能为空。");
        }
        if value.chars().count() > MAX_TEXT_CHARACTERS {
            bail!("文字不能超过 {MAX_TEXT_CHARACTERS} 个字符。");
        }
        if value
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
        {
            bail!("文字包含不支持的控制字符。");
        }
        Ok(value.to_string())
    }

    pub fn manifest(m: &AssistantManifest) -> anyhow::Result<AssistantManifest> {
        item_id(&m.id)?;
        if m.version != 1 {
            bail!("助手条目记录无效：不支持的助手条目版本：{}。", m.version);
        }
        validate_device_id(&m.sender_device_id)?;
        name(&m.sender_name)?;
        if let Some(ref target) = m.target_device_id {
            validate_device_id(target)?;
        }
        if m.size < 0 || (m.size as u64) > MAX_PAYLOAD_BYTES {
            bail!("助手条目长度无效。");
        }
        if m.created_at.trim().is_empty() || parse_rfc3339_ms(&m.created_at).is_none() {
            bail!("助手条目时间无效。");
        }
        if m.kind == AssistantItemKind::Text {
            if m.name.is_some() {
                bail!("文本条目不应带文件名。");
            }
            let Some(ref body) = m.text else {
                bail!("助手文本条目内容无效。");
            };
            let len = body.chars().count();
            if len == 0 || len > MAX_TEXT_CHARACTERS {
                bail!("助手文本条目内容无效。");
            }
            if body
                .chars()
                .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
            {
                bail!("助手文本条目包含控制字符。");
            }
            if m.size as usize != body.len() {
                bail!("助手文本条目长度与内容不符。");
            }
            Ok(m.clone())
        } else {
            if m.text.is_some() {
                bail!("非文本条目不应带正文。");
            }
            let valid_name = validate_file_name(m.name.as_deref().unwrap_or(""))?;
            let mut out = m.clone();
            out.name = Some(valid_name);
            Ok(out)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssistantStoredFile {
    pub item_id: String,
    pub name: String,
    pub bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssistantCleanupResult {
    pub freed_bytes: u64,
    pub removed: Vec<String>,
    pub errors: Vec<String>,
}

/// Durable local store for the assistant timeline, drafts, outgoing payloads and downloaded inbox.
/// Mirrors legacy `FileTransfer.Core.Assistant.AssistantStore`.
pub struct AssistantStore {
    directory: PathBuf,
    path: PathBuf,
    payload_root: PathBuf,
    inbox_root: PathBuf,
    gate: Arc<Mutex<()>>,
    sync_gate: Arc<Mutex<()>>,
    bypass_cache: bool,
    swept: AtomicBool,
    cache: Arc<StdMutex<Option<AssistantState>>>,
}

impl AssistantStore {
    pub fn new(directory: &Path) -> Self {
        Self {
            directory: directory.to_path_buf(),
            path: directory.join(STATE_FILE_NAME),
            payload_root: directory.join("payload"),
            inbox_root: directory.join("inbox"),
            gate: Arc::new(Mutex::new(())),
            sync_gate: Arc::new(Mutex::new(())),
            bypass_cache: false,
            swept: AtomicBool::new(false),
            cache: Arc::new(StdMutex::new(None)),
        }
    }

    /// Configures shared cross-crate mutexes guarding `assistant.json` and forces fresh disk reads
    /// inside the lock so sibling crates never overwrite each other's committed changes.
    pub fn with_shared_gates(
        mut self,
        state_gate: Arc<Mutex<()>>,
        sync_gate: Arc<Mutex<()>>,
        bypass_cache: bool,
    ) -> Self {
        self.gate = state_gate;
        self.sync_gate = sync_gate;
        self.bypass_cache = bypass_cache;
        self
    }

    pub fn invalidate_cache(&self) {
        let mut guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        *guard = None;
    }

    pub fn directory(&self) -> &Path {
        &self.directory
    }

    pub fn payload_root(&self) -> &Path {
        &self.payload_root
    }

    pub fn inbox_root(&self) -> &Path {
        &self.inbox_root
    }

    pub fn sync_gate(&self) -> &Mutex<()> {
        &self.sync_gate
    }

    pub fn get_payload_path(&self, item: &AssistantItem) -> anyhow::Result<Option<PathBuf>> {
        if item.kind == AssistantItemKind::Text {
            return Ok(None);
        }
        let id = validation::item_id(&item.id)?;
        let name = validate_file_name(item.name.as_deref().unwrap_or(""))?;
        Ok(Some(self.payload_root.join(id).join(name)))
    }

    pub fn get_inbox_directory(&self, item: &AssistantItem) -> anyhow::Result<PathBuf> {
        let id = validation::item_id(&item.id)?;
        Ok(self.inbox_root.join(id))
    }

    pub fn get_inbox_path(&self, item: &AssistantItem) -> anyhow::Result<PathBuf> {
        let dir = self.get_inbox_directory(item)?;
        let name = validate_file_name(item.name.as_deref().unwrap_or(""))?;
        Ok(dir.join(name))
    }

    pub fn sweep_partials(&self) -> usize {
        sweep_partials_recursive(&self.payload_root) + sweep_partials_recursive(&self.inbox_root)
    }

    pub async fn load(&self) -> anyhow::Result<AssistantState> {
        let _guard = self.gate.lock().await;
        let state = self.load_core()?;
        Ok(state)
    }

    /// Returns a detached committed snapshot for UI/command serialization.
    pub async fn snapshot(&self) -> anyhow::Result<AssistantState> {
        let _guard = self.gate.lock().await;
        self.load_core()
    }

    pub async fn configure(&self, identity: AssistantIdentity) -> anyhow::Result<AssistantState> {
        validation::identity(&identity)?;
        let _guard = self.gate.lock().await;
        let mut state = self.load_core()?;
        if state.identity.as_ref() != Some(&identity) || state.active_conversation_key.is_none() {
            let backup = state.clone();
            conversations::migrate_drafts(&mut state);
            state.identity = Some(identity);
            conversations::migrate_drafts(&mut state);
            if let Err(err) = self.write_state(&state) {
                self.set_cache(backup);
                return Err(err);
            }
            self.set_cache(state.clone());
        }
        Ok(state)
    }

    /// Atomically copies attachments into `payload/<itemId>/` and commits the whole send batch.
    /// Any failure removes created staging directories and rolls back memory and disk state.
    pub async fn enqueue(
        &self,
        identity: &AssistantIdentity,
        draft: &AssistantDraft,
    ) -> anyhow::Result<Vec<AssistantItem>> {
        validation::identity(identity)?;
        let target = match draft.target_device_id.as_deref() {
            Some(t) if !t.is_empty() => Some(validate_device_id(t)?),
            _ => None,
        };
        if draft.text.is_none() && draft.paths.is_empty() {
            bail!("请提供要发送的文字或文件。");
        }

        let mut created = Vec::new();
        let mut created_dirs = Vec::new();

        let _guard = self.gate.lock().await;
        let mut state = self.load_core()?;
        let backup = state.clone();

        let res: anyhow::Result<Vec<AssistantItem>> = async {
            if let Some(ref raw_text) = draft.text {
                let text = validation::text(raw_text)?;
                let size = text.len() as i64;
                created.push(new_item(
                    identity,
                    target.clone(),
                    AssistantItemKind::Text,
                    Some(text),
                    None,
                    size,
                    None,
                )?);
            }
            for path in &draft.paths {
                let item = self
                    .copy_payload_async(identity, target.clone(), path, &mut created_dirs)
                    .await?;
                created.push(item);
            }
            state.identity = Some(identity.clone());
            for item in &created {
                state.items.push(item.clone());
            }
            self.write_state(&state)?;
            self.set_cache(state.clone());
            Ok(created)
        }
        .await;

        if res.is_err() {
            self.set_cache(backup);
            for dir in created_dirs {
                let _ = std::fs::remove_dir_all(&dir);
            }
        }
        res
    }

    /// Adopts an item received over direct transport or deposit inbox into the durable timeline.
    pub async fn adopt(
        &self,
        identity: &AssistantIdentity,
        item: AssistantItem,
    ) -> anyhow::Result<AssistantItem> {
        validation::identity(identity)?;
        let manifest = validation::manifest(&item.to_manifest())?;
        if manifest.sender_device_id == identity.device_id {
            bail!("本机发送的条目请使用 enqueue。");
        }
        let has_content = if manifest.kind == AssistantItemKind::Text {
            manifest.text.is_some()
        } else {
            item.local_path
                .as_deref()
                .is_some_and(|p| !p.is_empty() && (is_external_content_uri(Some(p)) || Path::new(p).exists()))
        };

        let _guard = self.gate.lock().await;
        let mut state = self.load_core()?;
        if let Some(existing) = state.find(&manifest.id) {
            if has_local_content(existing) || existing.kind == AssistantItemKind::Text {
                return Ok(existing.clone());
            }
        }
        if !has_content {
            bail!("直接接收的附件必须已经保存到本地，只有中转记录不算已保存。");
        }

        let backup = state.clone();
        if let Some(existing) = state.find_mut(&manifest.id) {
            if existing.state == AssistantItemState::Cancelled {
                return Ok(existing.clone());
            }
            existing.local_path = item.local_path;
            existing.transport_route = item.transport_route;
            existing.state = AssistantItemState::Available;
            existing.bytes_done = existing.size;
            existing.error = None;
            existing.attempts = 0;
            let updated = existing.clone();
            if let Err(err) = self.write_state(&state) {
                self.set_cache(backup);
                return Err(err);
            }
            self.set_cache(state);
            return Ok(updated);
        }

        let adopted = AssistantItem {
            id: manifest.id,
            kind: manifest.kind,
            text: manifest.text,
            name: manifest.name,
            size: manifest.size,
            created_at: manifest.created_at,
            sender_device_id: manifest.sender_device_id,
            sender_name: manifest.sender_name,
            target_device_id: manifest.target_device_id,
            conversation_id: item.conversation_id,
            provenance: item.provenance,
            source_relay: item.source_relay,
            deposit_routes: Vec::new(),
            shared_storage: None,
            shared_request_checked_at: None,
            shared_request_revision: None,
            state: AssistantItemState::Available,
            transport_route: item.transport_route,
            bytes_done: manifest.size,
            local_path: item.local_path,
            manual_download_only: false,
            error: None,
            receipts: Vec::new(),
            attempts: 0,
            receipt_at: None,
            receipt_checked_at: None,
        };
        state.items.push(adopted.clone());
        if let Err(err) = self.write_state(&state) {
            self.set_cache(backup);
            return Err(err);
        }
        self.set_cache(state);
        Ok(adopted)
    }

    pub async fn mutate<F>(&self, change: F) -> anyhow::Result<AssistantState>
    where
        F: FnOnce(&mut AssistantState) -> anyhow::Result<()>,
    {
        let _guard = self.gate.lock().await;
        let mut state = self.load_core()?;
        let backup = state.clone();
        change(&mut state)?;
        if let Err(err) = self.write_state(&state) {
            self.set_cache(backup);
            return Err(err);
        }
        self.set_cache(state.clone());
        Ok(state)
    }

    pub async fn mutate_if_changed<F>(&self, change: F) -> anyhow::Result<(AssistantState, bool)>
    where
        F: FnOnce(&mut AssistantState) -> anyhow::Result<bool>,
    {
        let _guard = self.gate.lock().await;
        let mut state = self.load_core()?;
        let backup = state.clone();
        let changed = change(&mut state)?;
        if changed {
            if let Err(err) = self.write_state(&state) {
                self.set_cache(backup);
                return Err(err);
            }
            self.set_cache(state.clone());
        }
        Ok((state, changed))
    }

    pub async fn save(&self, state: &AssistantState) -> anyhow::Result<()> {
        let _guard = self.gate.lock().await;
        self.write_state(state)?;
        self.set_cache(state.clone());
        Ok(())
    }

    /// Non-blocking display-only progress tick. Never blocks or fails a transfer.
    pub fn report_progress(&self, item_id: &str, bytes_done: i64) -> bool {
        let Ok(mut guard) = self.cache.try_lock() else {
            return false;
        };
        let Some(ref mut state) = *guard else {
            return false;
        };
        let Some(item) = state.find_mut(item_id) else {
            return false;
        };
        if !matches!(
            item.state,
            AssistantItemState::Sending | AssistantItemState::Downloading
        ) || item.bytes_done == bytes_done
        {
            return false;
        }
        item.bytes_done = bytes_done;
        true
    }

    pub async fn inspect_storage(&self) -> anyhow::Result<Vec<AssistantStoredFile>> {
        let state = self.snapshot().await?;
        let my_id = state
            .identity
            .as_ref()
            .map(|i| i.device_id.as_str())
            .unwrap_or("");
        let mut files = Vec::new();
        for item in &state.items {
            if item.sender_device_id == my_id
                || item.kind == AssistantItemKind::Text
                || item.state != AssistantItemState::Available
                || !has_local_content(item)
                || !self.owns_downloaded_file(item)
            {
                continue;
            }
            if let Some(ref path) = item.local_path {
                if let Ok(meta) = std::fs::metadata(path) {
                    files.push(AssistantStoredFile {
                        item_id: item.id.clone(),
                        name: item.name.clone().unwrap_or_else(|| "文件".to_string()),
                        bytes: meta.len(),
                    });
                }
            }
        }
        files.sort_by(|a, b| b.bytes.cmp(&a.bytes));
        Ok(files)
    }

    pub async fn clean_storage(&self, ids: &[String]) -> anyhow::Result<AssistantCleanupResult> {
        let _sync_guard = self.sync_gate.lock().await;
        let _guard = self.gate.lock().await;
        let mut state = self.load_core()?;
        let my_id = state
            .identity
            .as_ref()
            .map(|i| i.device_id.clone())
            .unwrap_or_default();

        let mut removed = Vec::new();
        let mut errors = Vec::new();
        let mut freed = 0u64;
        let mut seen = HashSet::new();

        for id in ids {
            if !seen.insert(id.clone()) {
                continue;
            }
            let Some(item_snapshot) = state.find(id).cloned() else {
                errors.push(format!("{id}：文件正在使用或不是已接收的附件。"));
                continue;
            };
            if item_snapshot.sender_device_id == my_id
                || item_snapshot.kind == AssistantItemKind::Text
                || item_snapshot.state != AssistantItemState::Available
            {
                errors.push(format!("{id}：文件正在使用或不是已接收的附件。"));
                continue;
            }
            let display = item_snapshot
                .name
                .clone()
                .unwrap_or_else(|| id.clone());
            if has_local_content(&item_snapshot) {
                if !self.owns_downloaded_file(&item_snapshot) {
                    errors.push(format!("{display}：文件不在下载管理目录内。"));
                    continue;
                }
                let local_path = item_snapshot.local_path.clone().unwrap_or_default();
                let bytes = match std::fs::metadata(&local_path) {
                    Ok(m) => m.len(),
                    Err(e) => {
                        errors.push(format!("{display}：{e}"));
                        continue;
                    }
                };
                // Persist opt-out BEFORE deleting the file so a crash never causes re-download.
                let backup = state.clone();
                if let Some(live) = state.find_mut(id) {
                    live.manual_download_only = true;
                }
                if let Err(err) = self.write_state(&state) {
                    self.set_cache(backup);
                    errors.push(format!("{display}：{err}"));
                    continue;
                }
                self.set_cache(state.clone());

                if let Err(err) = std::fs::remove_file(&local_path) {
                    errors.push(format!("{display}：{err}"));
                    continue;
                }
                freed = freed.saturating_add(bytes);
            }

            let backup = state.clone();
            if let Some(live) = state.find_mut(id) {
                live.manual_download_only = true;
                live.local_path = None;
                live.bytes_done = 0;
                live.error = None;
            }
            if let Err(err) = self.write_state(&state) {
                self.set_cache(backup);
                errors.push(format!("{display}：{err}"));
                continue;
            }
            self.set_cache(state.clone());
            removed.push(id.clone());
        }

        Ok(AssistantCleanupResult {
            freed_bytes: freed,
            removed,
            errors,
        })
    }

    fn owns_downloaded_file(&self, item: &AssistantItem) -> bool {
        let Some(ref raw_path) = item.local_path else {
            return false;
        };
        if raw_path.is_empty() || is_external_content_uri(Some(raw_path)) {
            return false;
        }
        let target = Path::new(raw_path);
        if !target.is_absolute() {
            return false;
        }
        let root_full = std::fs::canonicalize(&self.inbox_root)
            .unwrap_or_else(|_| self.inbox_root.clone());
        let Ok(target_meta_exists) = target.try_exists() else {
            return false;
        };
        if !target_meta_exists {
            return false;
        }
        // Check symlink/reparse points BEFORE canonicalizing so substituted links are refused.
        let mut cursor = target;
        while cursor != self.inbox_root && cursor != root_full {
            if is_reparse_or_symlink(cursor) {
                return false;
            }
            match cursor.parent() {
                Some(parent) => cursor = parent,
                None => break,
            }
        }
        let Ok(target_canon) = std::fs::canonicalize(target) else {
            return false;
        };
        target_canon.starts_with(&root_full)
    }

    fn set_cache(&self, state: AssistantState) {
        let mut guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some(state);
    }

    fn load_core(&self) -> anyhow::Result<AssistantState> {
        if !self.bypass_cache {
            let guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ref cached) = *guard {
                return Ok(cached.clone());
            }
        }
        let recover_in_flight = !self.swept.load(Ordering::SeqCst);
        if recover_in_flight {
            self.sweep_partials();
        }
        let (state, recovered) = self.read_state(recover_in_flight)?;
        if recovered {
            self.write_state(&state)?;
        }
        if recover_in_flight {
            self.swept.store(true, Ordering::SeqCst);
        }
        self.set_cache(state.clone());
        Ok(state)
    }

    fn read_state(&self, recover_in_flight: bool) -> anyhow::Result<(AssistantState, bool)> {
        if !self.path.exists() {
            return Ok((AssistantState::default(), false));
        }
        let raw = std::fs::read_to_string(&self.path)
            .with_context(|| format!("无法读取助手会话文件：{}", self.path.display()))?;
        let mut state: AssistantState = serde_json::from_str(&raw).map_err(|_| {
            anyhow::anyhow!(
                "助手会话文件已损坏，未做任何修改：{}。请修复或重命名该文件后重新加载工具。",
                self.path.display()
            )
        })?;
        if let Some(ref identity) = state.identity {
            validation::identity(identity).map_err(|_| {
                anyhow::anyhow!(
                    "助手会话文件已损坏，未做任何修改：{}。请修复或重命名该文件后重新加载工具。",
                    self.path.display()
                )
            })?;
        }
        let mut recovered = false;
        for item in &mut state.items {
            recovered |= self.normalize_item(item, recover_in_flight)?;
        }
        state.preferences = preference_rules::normalize(state.preferences);
        let drafts = std::mem::take(&mut state.drafts);
        state.drafts = drafts
            .into_iter()
            .map(|(k, v)| (k, preference_rules::normalize(Some(v)).unwrap_or_default()))
            .collect();
        conversations::migrate_drafts(&mut state);
        Ok((state, recovered))
    }

    fn normalize_item(
        &self,
        item: &mut AssistantItem,
        recover_in_flight: bool,
    ) -> anyhow::Result<bool> {
        let valid = (|| -> anyhow::Result<()> {
            validation::item_id(&item.id)?;
            validate_device_id(&item.sender_device_id)?;
            if let Some(ref target) = item.target_device_id {
                validate_device_id(target)?;
            }
            if item.created_at.trim().is_empty() || parse_rfc3339_ms(&item.created_at).is_none() {
                bail!("助手条目时间无效。");
            }
            if item.kind == AssistantItemKind::Text {
                if item.text.as_deref().is_none_or(|t| t.is_empty()) {
                    bail!("文本条目缺少正文。");
                }
            } else if let Some(ref name) = item.name {
                if name.is_empty() {
                    bail!("附件条目缺少文件名。");
                }
                validate_file_name(name)?;
            } else {
                bail!("附件条目缺少文件名。");
            }
            Ok(())
        })();
        if valid.is_err() {
            bail!(
                "助手会话文件中存在无法识别的条目：{}。请修复或重命名该文件后重新加载工具。",
                self.path.display()
            );
        }
        item.receipts.retain(|r| !r.device_id.is_empty());
        if !recover_in_flight {
            return Ok(false);
        }
        // Restart recovery: in-flight transfers return to retryable states.
        if item.state == AssistantItemState::Sending {
            item.state = AssistantItemState::Queued;
            return Ok(true);
        }
        if item.state == AssistantItemState::Downloading {
            item.state = AssistantItemState::Stored;
            return Ok(true);
        }
        Ok(false)
    }

    async fn copy_payload_async(
        &self,
        identity: &AssistantIdentity,
        target: Option<String>,
        path: &str,
        created_dirs: &mut Vec<PathBuf>,
    ) -> anyhow::Result<AssistantItem> {
        let source = Path::new(path);
        if path.trim().is_empty() || !source.exists() {
            bail!("找不到要发送的文件：{path}");
        }
        let file_name_raw = source
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("");
        let name = validate_file_name(file_name_raw)?;
        let length = std::fs::metadata(source)
            .with_context(|| format!("找不到要发送的文件：{path}"))?
            .len();
        if length > MAX_PAYLOAD_BYTES {
            bail!("文件超过 {} GiB，无法发送。", MAX_PAYLOAD_BYTES >> 30);
        }

        let id = new_uuid_n()?;
        let dir = self.payload_root.join(&id);
        std::fs::create_dir_all(&dir)?;
        created_dirs.push(dir.clone());

        let temp = partial_path(&dir)?;
        let final_path = dir.join(&name);

        let copy_res: anyhow::Result<()> = async {
            let mut input = tokio::fs::File::open(source).await?;
            let mut output = tokio::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temp)
                .await?;
            let mut buf = vec![0u8; COPY_BUFFER_BYTES];
            let mut copied = 0u64;
            loop {
                let n = input.read(&mut buf).await?;
                if n == 0 {
                    break;
                }
                output.write_all(&buf[..n]).await?;
                copied += n as u64;
            }
            output.flush().await?;
            let _ = output.sync_all().await;
            drop(output);
            if copied != length {
                bail!("文件在复制过程中被修改，请重试：{name}。");
            }
            std::fs::rename(&temp, &final_path)?;
            Ok(())
        }
        .await;

        if copy_res.is_err() && temp.exists() {
            let _ = std::fs::remove_file(&temp);
        }
        copy_res?;

        let kind = detect_kind(&name);
        new_item(
            identity,
            target,
            kind,
            None,
            Some(name),
            length as i64,
            Some(final_path.to_string_lossy().to_string()),
        )
        .map(|mut item| {
            item.id = id;
            item
        })
    }

    fn write_state(&self, state: &AssistantState) -> anyhow::Result<()> {
        std::fs::create_dir_all(&self.directory)?;
        let bytes = serde_json::to_vec(state)?;
        write_atomic(&self.path, &bytes)
    }
}

fn new_item(
    identity: &AssistantIdentity,
    target: Option<String>,
    kind: AssistantItemKind,
    text: Option<String>,
    name: Option<String>,
    size: i64,
    local_path: Option<String>,
) -> anyhow::Result<AssistantItem> {
    let is_shared = target.is_none();
    Ok(AssistantItem {
        id: new_uuid_n()?,
        kind,
        text,
        name,
        size,
        created_at: now_rfc3339(),
        sender_device_id: identity.device_id.clone(),
        sender_name: identity.name.clone(),
        target_device_id: target,
        conversation_id: if is_shared {
            Some(identity.conversation_id.clone())
        } else {
            None
        },
        provenance: Some(if is_shared {
            PROV_LOCAL_SHARED.to_string()
        } else {
            PROV_LOCAL_DEVICE.to_string()
        }),
        source_relay: None,
        deposit_routes: Vec::new(),
        shared_storage: None,
        shared_request_checked_at: None,
        shared_request_revision: None,
        state: AssistantItemState::Queued,
        transport_route: None,
        bytes_done: 0,
        local_path,
        manual_download_only: false,
        error: None,
        receipts: Vec::new(),
        attempts: 0,
        receipt_at: None,
        receipt_checked_at: None,
    })
}

fn detect_kind(name: &str) -> AssistantItemKind {
    let lower = name.to_ascii_lowercase();
    if IMAGE_EXTENSIONS.iter().any(|ext| lower.ends_with(ext)) {
        AssistantItemKind::Image
    } else {
        AssistantItemKind::File
    }
}

/// Ensures partial filename prefix/suffix are kept in sync with `files`.
#[allow(dead_code)]
pub fn is_assistant_partial_name(file_name: &str) -> bool {
    file_name.starts_with(PARTIAL_PREFIX) && file_name.ends_with(PARTIAL_SUFFIX)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let id = new_uuid_n().unwrap();
            let path = std::env::temp_dir().join(format!("mpt-ft-assistant-{label}-{}", &id[..12]));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn live_bypass_cache_preserves_sending_and_downloading_until_restart() {
        let dir = TempDir::new("live-inflight");
        let assistant_dir = dir.0.join("assistant");
        let state_gate = Arc::new(Mutex::new(()));
        let sync_gate = Arc::new(Mutex::new(()));
        let store = AssistantStore::new(&assistant_dir).with_shared_gates(
            Arc::clone(&state_gate),
            Arc::clone(&sync_gate),
            true,
        );
        let identity = AssistantIdentity {
            device_id: "pc-local".to_string(),
            name: "Local PC".to_string(),
            conversation_id: "self-b3e8cc6d".to_string(),
        };
        let payload = dir.0.join("sample.bin");
        std::fs::write(&payload, b"payload").unwrap();
        let created = store
            .enqueue(
                &identity,
                &AssistantDraft {
                    text: Some("hello".to_string()),
                    paths: vec![payload.to_string_lossy().to_string()],
                    target_device_id: None,
                },
            )
            .await
            .unwrap();
        let text_id = created[0].id.clone();
        let file_id = created[1].id.clone();

        store
            .mutate(|s| {
                s.find_mut(&text_id).unwrap().state = AssistantItemState::Sending;
                s.find_mut(&file_id).unwrap().state = AssistantItemState::Downloading;
                Ok(())
            })
            .await
            .unwrap();

        // Ordinary live reloads and mutates with bypass_cache=true must preserve in-flight states.
        let live = store.load().await.unwrap();
        assert_eq!(live.find(&text_id).unwrap().state, AssistantItemState::Sending);
        assert_eq!(live.find(&file_id).unwrap().state, AssistantItemState::Downloading);
        store.invalidate_cache();
        let after_mutate = store
            .mutate(|s| {
                s.find_mut(&file_id).unwrap().transport_route = Some("direct".to_string());
                Ok(())
            })
            .await
            .unwrap();
        assert_eq!(
            after_mutate.find(&text_id).unwrap().state,
            AssistantItemState::Sending
        );
        assert_eq!(
            after_mutate.find(&file_id).unwrap().state,
            AssistantItemState::Downloading
        );

        // Fresh store (process restart) recovers and persists retryable states to disk.
        let restarted = AssistantStore::new(&assistant_dir).with_shared_gates(
            Arc::new(Mutex::new(())),
            Arc::new(Mutex::new(())),
            true,
        );
        let recovered = restarted.load().await.unwrap();
        assert_eq!(
            recovered.find(&text_id).unwrap().state,
            AssistantItemState::Queued
        );
        assert_eq!(
            recovered.find(&file_id).unwrap().state,
            AssistantItemState::Stored
        );
        let reloaded = restarted.mutate(|_| Ok(())).await.unwrap();
        assert_eq!(
            reloaded.find(&text_id).unwrap().state,
            AssistantItemState::Queued
        );
        assert_eq!(
            reloaded.find(&file_id).unwrap().state,
            AssistantItemState::Stored
        );
    }
}
