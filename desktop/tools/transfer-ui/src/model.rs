//! Pure domain models and JSON snapshot parsers mirroring `AssistantModels.cs`,
//! `AssistantCore.cs`, `CloudAccountsModels.cs`, `TransferCore.cs`, and `WebDropRecords.cs`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde_json::Value;

use crate::commands;

/// Metadata keys attached by the CPUI host shell to the latest command snapshot.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SnapshotMeta {
    pub command: String,
    pub route: String,
    pub error: String,
    pub busy: bool,
}

impl SnapshotMeta {
    pub fn from_snapshot(snapshot: &Value) -> Self {
        Self {
            command: str_field(snapshot, "_command").to_owned(),
            route: str_field(snapshot, "_route").to_owned(),
            error: str_field(snapshot, "_error").to_owned(),
            busy: bool_field(snapshot, "_busy"),
        }
    }
}

/// Kind of entry inside an assistant conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssistantItemKind {
    Text,
    Image,
    File,
}

impl AssistantItemKind {
    pub fn from_wire(value: &str) -> Self {
        match value {
            "text" => Self::Text,
            "image" => Self::Image,
            _ => Self::File,
        }
    }
}

/// Lifecycle state of a conversation entry (`Stored` != `Delivered`).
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
    pub fn from_wire(value: &str) -> Self {
        match value {
            "queued" => Self::Queued,
            "sending" => Self::Sending,
            "stored" => Self::Stored,
            "delivered" => Self::Delivered,
            "downloading" => Self::Downloading,
            "available" => Self::Available,
            "failed" => Self::Failed,
            "cancelled" => Self::Cancelled,
            _ => Self::Queued,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssistantReceipt {
    pub device_id: String,
    pub device_name: String,
    pub at: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssistantItem {
    pub id: String,
    pub kind: AssistantItemKind,
    pub text: Option<String>,
    pub name: Option<String>,
    pub size: i64,
    pub created_at: String,
    pub sender_device_id: Option<String>,
    pub sender_name: String,
    pub target_device_id: Option<String>,
    pub state: AssistantItemState,
    pub bytes_done: i64,
    pub local_path: Option<String>,
    pub error: Option<String>,
    pub receipts: Vec<AssistantReceipt>,
    pub conversation_key: String,
    pub transport_route: Option<String>,
    pub is_incoming: bool,
}

impl AssistantItem {
    pub fn is_text(&self) -> bool {
        self.kind == AssistantItemKind::Text
    }

    pub fn is_image(&self) -> bool {
        self.kind == AssistantItemKind::Image
    }

    pub fn is_file(&self) -> bool {
        matches!(self.kind, AssistantItemKind::File | AssistantItemKind::Image)
    }

    pub fn display_name(&self) -> &str {
        if let Some(name) = self.name.as_deref().filter(|s| !s.is_empty()) {
            name
        } else if self.is_text() {
            self.text.as_deref().unwrap_or("")
        } else {
            "文件"
        }
    }

    pub fn size_text(&self) -> String {
        if self.is_file() && self.size > 0 {
            format_size(self.size)
        } else {
            String::new()
        }
    }

    pub fn progress_fraction(&self) -> Option<f64> {
        if self.size > 0 {
            Some((self.bytes_done as f64 / self.size as f64).clamp(0.0, 1.0))
        } else {
            None
        }
    }

    pub fn progress_percent(&self) -> f64 {
        self.progress_fraction().unwrap_or(0.0) * 100.0
    }

    pub fn can_retry(&self) -> bool {
        self.state == AssistantItemState::Failed
    }

    pub fn can_cancel(&self) -> bool {
        self.receipts.is_empty()
            && matches!(
                self.state,
                AssistantItemState::Queued
                    | AssistantItemState::Sending
                    | AssistantItemState::Downloading
                    | AssistantItemState::Failed
            )
    }

    pub fn can_open(&self) -> bool {
        self.local_path.as_deref().is_some_and(|p| !p.is_empty())
    }

    pub fn needs_download(&self) -> bool {
        self.is_file()
            && !self.can_open()
            && matches!(
                self.state,
                AssistantItemState::Available
                    | AssistantItemState::Stored
                    | AssistantItemState::Delivered
            )
    }

    pub fn transport_route_label(&self) -> &'static str {
        if !self.is_file() {
            return "";
        }
        match self.transport_route.as_deref() {
            Some("cloud-quark") => "夸克网盘",
            Some("cloud-baidu") => "百度网盘",
            Some("cloud") => "网盘中转",
            Some("direct") => "设备直传",
            Some("tail-relay") => "Tailscale 中转",
            Some("public-relay") => "公网中转",
            Some("webdav") => "WebDAV 中转",
            _ => "",
        }
    }

    pub fn confirmed_recipient_count(&self) -> usize {
        let mut seen = BTreeSet::new();
        for receipt in &self.receipts {
            let dev = receipt.device_id.trim();
            if dev.is_empty() {
                continue;
            }
            if self.sender_device_id.as_deref() == Some(dev) {
                continue;
            }
            if let Some(target) = self.target_device_id.as_deref().filter(|t| !t.is_empty())
                && dev != target
            {
                continue;
            }
            seen.insert(dev);
        }
        seen.len()
    }

    fn delivered_text(&self) -> String {
        let count = self.confirmed_recipient_count();
        if self.target_device_id.as_deref().is_none_or(str::is_empty) && count > 0 {
            format!("已送达 {count} 台设备")
        } else {
            "已送达".to_owned()
        }
    }

    pub fn state_text(&self) -> String {
        match self.state {
            AssistantItemState::Queued => {
                if self.is_incoming { "等待接收" } else { "等待发送" }.to_owned()
            }
            AssistantItemState::Sending => {
                let prefix = if self.is_incoming { "接收中" } else { "发送中" };
                if self.size > 0 {
                    format!("{prefix} {:.0}%", self.progress_percent())
                } else {
                    prefix.to_owned()
                }
            }
            AssistantItemState::Stored => {
                if self.is_incoming {
                    if self.needs_download() {
                        "待下载 · 点按接收".to_owned()
                    } else {
                        "等待接收".to_owned()
                    }
                } else if self.confirmed_recipient_count() > 0 {
                    self.delivered_text()
                } else {
                    "已发送，等待接收".to_owned()
                }
            }
            AssistantItemState::Delivered => {
                if self.is_incoming {
                    "已接收".to_owned()
                } else {
                    self.delivered_text()
                }
            }
            AssistantItemState::Downloading => {
                if self.size > 0 {
                    format!("接收中 {:.0}%", self.progress_percent())
                } else {
                    "接收中".to_owned()
                }
            }
            AssistantItemState::Available => {
                if self.is_text() || self.can_open() {
                    "已接收".to_owned()
                } else {
                    "待下载".to_owned()
                }
            }
            AssistantItemState::Failed => {
                if self.is_incoming {
                    "接收失败，可重试"
                } else {
                    "发送失败，可重试"
                }
                .to_owned()
            }
            AssistantItemState::Cancelled => "已取消".to_owned(),
        }
    }

    pub fn transfer_state_text(&self) -> String {
        let route = self.transport_route_label();
        let state = self.state_text();
        if route.is_empty() {
            state
        } else {
            format!("{route} · {state}")
        }
    }

    pub fn receipt_text(&self) -> String {
        self.receipts
            .iter()
            .map(|r| {
                if r.device_name.is_empty() {
                    r.device_id.as_str()
                } else {
                    r.device_name.as_str()
                }
            })
            .collect::<Vec<_>>()
            .join("、")
    }

    pub fn error_explanation(&self) -> &'static str {
        let Some(err) = self.error.as_deref().filter(|s| !s.is_empty()) else {
            return "";
        };
        if self.is_incoming {
            match err {
                "操作过于频繁（HTTP 429），请稍后重试。" => {
                    "接收请求过于频繁，请稍后重试接收。"
                }
                "中转服务暂时不可用（HTTP 503），请稍后重试。" => {
                    "中转服务暂时不可用，请稍后重试接收。"
                }
                _ => "接收未完成，可以重试接收或取消此条接收。若再次失败，请在连接诊断中检查服务配置。",
            }
        } else {
            match err {
                "配对码里的投递密钥与服务器不一致，请让收件设备重新出示配对码。"
                | "该收件箱已经用另一个投递密钥注册；旧配对码仍然有效，请让收件设备重新出示配对码。"
                | "对方是旧版配对码，没有公网投递权限；请让对方重新扫码后再发送。" => {
                    "这台设备的配对信息需要更新。请让对方重新出示连接码，再添加这台设备后重试。"
                }
                "文件超过中转单文件上限，无法投递。" => {
                    "文件超过单文件大小上限。请压缩或拆分文件后重新发送。"
                }
                "中转空间不足，请先在收件设备上清理已接收的文件。" => {
                    "中转空间不足。请在收件设备上清理已接收的文件，然后重试。"
                }
                "待发副本不存在。" => "待发送的文件副本已丢失。请取消此条记录，重新选择原文件发送。",
                "投递密钥只能投递和查询自己那一条回执，不能列出、读取内容或写回执。"
                | "该操作需要投递密钥，owner 凭据不能用于投递。" => {
                    "当前配对信息没有此次发送所需的权限。请重新添加收件设备后重试。"
                }
                "操作过于频繁（HTTP 429），请稍后重试。" => {
                    "发送过于频繁，正在等待重试。也可以取消此条发送。"
                }
                "收件端还没有注册这个收件箱（HTTP 503），稍后会自动重试。" => {
                    "对方尚未准备好接收。请让对方打开文件助手，本条会自动重试。"
                }
                "中转服务暂时不可用（HTTP 503），请稍后重试。" => {
                    "中转服务暂时不可用，内容已保留，稍后会自动重试。"
                }
                "同一条目 id 已经存在且内容不同，请换一个新的 itemId 重试。" => {
                    "此条记录与已暂存的内容冲突。请取消此条记录，重新选择内容发送。"
                }
                _ => "发送未完成，内容仍保留。可以重试或取消此条发送；若再次失败，请在连接诊断中检查服务配置。",
            }
        }
    }

    pub fn effective_conversation_key(&self, shared_key: &str) -> String {
        if !self.conversation_key.is_empty() {
            self.conversation_key.clone()
        } else if let Some(target) = self.target_device_id.as_deref().filter(|t| !t.is_empty()) {
            format!("{}{target}", commands::DEVICE_KEY_PREFIX)
        } else {
            shared_key.to_owned()
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AssistantIdentity {
    pub id: String,
    pub name: String,
    pub linked: bool,
    pub link_state: String,
    pub conversation_id: String,
    pub conversation_key: String,
    pub public_room_state: String,
    pub authorization_error: String,
    pub has_private_conversation: bool,
    pub own_devices: usize,
}

impl AssistantIdentity {
    pub fn display_name(&self) -> &str {
        if self.name.is_empty() {
            "本机"
        } else {
            &self.name
        }
    }

    pub fn public_state(&self) -> &str {
        if self.public_room_state.is_empty() {
            "private"
        } else {
            &self.public_room_state
        }
    }

    pub fn is_public_mode(&self) -> bool {
        self.public_state().starts_with("public")
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AssistantDevice {
    pub device_id: String,
    pub name: String,
    pub address: String,
    pub platform: String,
    pub paired: bool,
    pub available: bool,
    pub own: bool,
    pub can_private_message: bool,
    pub requires_pairing: bool,
    pub message: String,
}

impl AssistantDevice {
    pub fn platform_text(&self) -> &str {
        match self.platform.as_str() {
            "windows" => "Windows",
            "macos" => "macOS",
            "android" => "Android",
            "linux" => "Linux",
            "" => "未知平台",
            other => other,
        }
    }

    pub fn state_text(&self) -> &'static str {
        if self.available {
            "当前可连接"
        } else if self.paired {
            "已配对"
        } else {
            "需要对方确认"
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssistantPendingRequest {
    pub request_id: String,
    pub device_id: String,
    pub name: String,
    pub item_names: Vec<String>,
    pub expires_at: String,
}

impl AssistantPendingRequest {
    pub fn item_text(&self) -> String {
        match self.item_names.len() {
            0 => "一个文件".to_owned(),
            1 => self.item_names[0].clone(),
            n => format!("{n} 个文件"),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum AssistantRelayState {
    Unconfigured,
    #[default]
    Unknown,
    Available,
    Unavailable,
}

impl AssistantRelayState {
    pub fn from_wire(value: &str) -> Self {
        match value {
            "unconfigured" => Self::Unconfigured,
            "available" => Self::Available,
            "unavailable" => Self::Unavailable,
            _ => Self::Unknown,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum AssistantDiscoveryState {
    #[default]
    Idle,
    Searching,
    Completed,
    Partial,
    Unsupported,
    Failed,
}

#[derive(Debug, Clone, Default)]
pub struct AssistantSnapshot {
    pub loaded: bool,
    pub identity: AssistantIdentity,
    pub items: Vec<AssistantItem>,
    pub members: Vec<AssistantDevice>,
    pub pending_requests: Vec<AssistantPendingRequest>,
    pub relay: AssistantRelayState,
    pub relay_message: String,
    pub receiving: bool,
    pub tailnet_listener: bool,
    pub listen_address: String,
    pub listen_port: i64,
    pub discoverable: bool,
    pub receiving_note: String,
    pub devices: Vec<AssistantDevice>,
    pub discovery: AssistantDiscoveryState,
    pub discovery_message: String,
    pub last_sync_message: String,
}

impl AssistantSnapshot {
    pub fn relay_blocked(&self) -> bool {
        matches!(
            self.relay,
            AssistantRelayState::Unconfigured | AssistantRelayState::Unavailable
        )
    }

    pub fn relay_text(&self) -> String {
        match self.relay {
            AssistantRelayState::Unconfigured => {
                "同步服务尚未就绪，待发内容会保存在本机。".to_owned()
            }
            AssistantRelayState::Available => "同步服务可用。".to_owned(),
            AssistantRelayState::Unavailable => {
                if self.relay_message.is_empty() {
                    "中转暂时不可用，恢复后会自动继续。".to_owned()
                } else {
                    format!("中转暂时不可用：{}", self.relay_message)
                }
            }
            AssistantRelayState::Unknown => "等待同步。".to_owned(),
        }
    }

    pub fn shared_conversation_key(&self) -> &str {
        if self.identity.conversation_key.is_empty() {
            commands::SHARED_CONVERSATION_FALLBACK
        } else {
            &self.identity.conversation_key
        }
    }
}

/// Composer draft state for a single conversation.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DraftEntry {
    pub draft_text: String,
    pub attachment_paths: Vec<String>,
    pub missing_attachments: Vec<String>,
    pub target_device_id: Option<String>,
    pub target_name: String,
    pub target_usable: bool,
    pub scroll_offset: f64,
    pub last_read_at: String,
    pub saved_at: String,
}

impl DraftEntry {
    pub fn has_content(&self) -> bool {
        !self.draft_text.trim().is_empty() || !self.attachment_paths.is_empty()
    }
}

/// Sidebar entry derived from live snapshots and local drafts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConversationEntry {
    pub key: String,
    pub name: String,
    pub device_id: Option<String>,
    pub preview: String,
    pub updated_at: String,
    pub unread: usize,
    pub is_archive: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloudProvider {
    pub id: String,
    pub name: String,
    pub authorization_available: bool,
    pub unavailable_reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloudAccount {
    pub id: String,
    pub provider_id: String,
    pub display_name: String,
    pub status: String,
    pub folder_id: String,
    pub folder_name: String,
    pub used_bytes: Option<i64>,
    pub total_bytes: Option<i64>,
    pub status_message: String,
}

impl CloudAccount {
    pub fn is_ready(&self) -> bool {
        self.status == "ready"
    }

    pub fn status_label(&self) -> &'static str {
        match self.status.as_str() {
            "ready" => "已连接",
            "paused" => "已暂停",
            "authorizing" => "等待授权",
            "preparing" => "正在准备文件夹",
            "authExpired" => "需要重新登录",
            "noSpace" => "空间不足",
            "blocked" => "暂时无法连接",
            "failed" => "连接需要处理",
            _ => "正在确认状态",
        }
    }

    pub fn space_label(&self) -> String {
        match (self.used_bytes, self.total_bytes) {
            (Some(used), Some(total)) if total > 0 => {
                format!("已用 {} / {}", format_cloud_bytes(used), format_cloud_bytes(total))
            }
            (None, Some(total)) if total > 0 => {
                format!("容量 {}", format_cloud_bytes(total))
            }
            _ => "空间信息暂不可用".to_owned(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CloudOperation {
    pub operation_id: String,
    pub provider_id: String,
    pub account_id: Option<String>,
    pub state: String,
    pub authorization_url: Option<String>,
    pub error: Option<String>,
    pub recovery: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloudFolder {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, Default)]
pub struct CloudAccountsSnapshot {
    pub loaded: bool,
    pub providers: Vec<CloudProvider>,
    pub accounts: Vec<CloudAccount>,
    pub default_account_id: Option<String>,
    pub mode: String,
    pub cleanup_policy: String,
    pub cleanup_available: bool,
    pub cleanup_unavailable_reason: String,
    pub transfer_available: bool,
    pub transfer_unavailable_reason: String,
    pub active_operation: Option<CloudOperation>,
    pub folders_parent_id: Option<String>,
    pub folders: Vec<CloudFolder>,
    pub folders_available: bool,
    pub folders_unavailable_reason: String,
}

impl CloudAccountsSnapshot {
    pub fn mode_or_auto(&self) -> &str {
        if self.mode.is_empty() {
            "auto"
        } else {
            &self.mode
        }
    }

    pub fn mode_label(&self) -> &'static str {
        match self.mode_or_auto() {
            "cloudOnly" => "仅经网盘",
            "publicRelay" => "应用中转",
            _ => "自动",
        }
    }

    pub fn provider_name(&self, id: &str) -> &str {
        self.providers
            .iter()
            .find(|p| p.id == id)
            .map(|p| p.name.as_str())
            .unwrap_or("网盘")
    }

    pub fn default_account(&self) -> Option<&CloudAccount> {
        let target = self.default_account_id.as_deref()?;
        self.accounts.iter().find(|a| a.id == target)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferPeer {
    pub device_id: String,
    pub name: String,
    pub address: String,
    pub state: String,
    pub checked_at: Option<String>,
    pub message: String,
}

impl TransferPeer {
    pub fn is_online(&self) -> bool {
        self.state == "online"
    }

    pub fn state_label(&self) -> &'static str {
        match self.state.as_str() {
            "online" => "在线",
            "offline" => "离线",
            _ => "尚未检查",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferHistoryEntry {
    pub name: String,
    pub state: String,
    pub message: String,
    pub time: String,
    pub done: i64,
    pub total: i64,
    pub direction: String,
    pub peer: String,
    pub delivery: String,
}

impl TransferHistoryEntry {
    pub fn describe(&self) -> String {
        let status = match self.state.as_str() {
            "failed" => "失败",
            "cancelled" => "已取消",
            _ => match self.delivery.as_str() {
                "direct" => "已送达",
                "relay-uploaded" => "已上传 · 等待领取",
                "relay-downloaded" | "local" => "已接收",
                _ => "已完成",
            },
        };
        let mut parts = vec![self.name.clone(), status.to_owned()];
        if !self.peer.is_empty() {
            parts.push(self.peer.clone());
        }
        if !self.message.is_empty() {
            parts.push(self.message.clone());
        }
        let time = format_short_time(&self.time);
        if !time.is_empty() {
            parts.push(time);
        }
        parts.join(" · ")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferOutcome {
    pub name: String,
    pub state: String,
    pub delivery: String,
    pub peer: String,
    pub message: String,
}

impl TransferOutcome {
    pub fn state_text(&self) -> &'static str {
        match self.state.as_str() {
            "failed" => "失败",
            "cancelled" => "已取消",
            _ => match self.delivery.as_str() {
                "direct" => "已送达",
                "relay-uploaded" => "已上传 · 等待领取",
                "relay-downloaded" | "local" => "已接收",
                _ => "已完成",
            },
        }
    }
}

#[derive(Clone, Default)]
pub struct LegacyTransferSnapshot {
    pub loaded: bool,
    pub local_device_id: String,
    pub local_name: String,
    pub receive_directory: String,
    pub listen_address: String,
    pub web_dav_url: String,
    pub username: String,
    pub max_receive_gib: i64,
    pub receiving: bool,
    pub tailnet_listener: bool,
    pub open_list_running: bool,
    pub admin_url: String,
    pub busy: bool,
    pub progress_name: String,
    pub progress_done: i64,
    pub progress_total: i64,
    pub progress_state: String,
    pub peers: Vec<TransferPeer>,
    pub cloud_configured: bool,
    pub cloud_reachable: Option<bool>,
    pub cloud_message: String,
    pub history: Vec<TransferHistoryEntry>,
    pub last_batch_id: String,
    pub last_batch_outcomes: Vec<TransferOutcome>,
    pub cloud_inbox: Vec<Value>,
    pub open_list_password: Option<String>,
    pub last_pair_code: Option<String>,
    pub last_link_code: Option<String>,
    pub last_cloud_code: Option<String>,
    pub last_pair_preview: Option<String>,
    pub last_link_preview: Option<String>,
}

impl std::fmt::Debug for LegacyTransferSnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LegacyTransferSnapshot")
            .field("loaded", &self.loaded)
            .field("local_device_id", &self.local_device_id)
            .field("local_name", &self.local_name)
            .field("receiving", &self.receiving)
            .field("tailnet_listener", &self.tailnet_listener)
            .field("open_list_running", &self.open_list_running)
            .field("admin_url", &self.admin_url)
            .field("busy", &self.busy)
            .field("peers", &self.peers)
            .field("cloud_configured", &self.cloud_configured)
            .field("cloud_reachable", &self.cloud_reachable)
            .field("open_list_password", &self.open_list_password.as_ref().map(|_| "<redacted>"))
            .field("last_pair_code", &self.last_pair_code.as_ref().map(|_| "<redacted>"))
            .field("last_link_code", &self.last_link_code.as_ref().map(|_| "<redacted>"))
            .field("last_cloud_code", &self.last_cloud_code.as_ref().map(|_| "<redacted>"))
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageFileEntry {
    pub item_id: String,
    pub name: String,
    pub bytes: i64,
}

#[derive(Debug, Clone, Default)]
pub struct StorageSnapshot {
    pub loaded: bool,
    pub files: Vec<StorageFileEntry>,
    pub last_freed_bytes: Option<i64>,
    pub last_errors: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebDropEntry {
    pub id: String,
    pub file_name: String,
    pub file_path: String,
    pub size_bytes: i64,
    pub expires_at: String,
    pub max_downloads: i64,
    pub download_count: i64,
    pub revoked: bool,
    pub active: bool,
    pub primary_url: String,
    pub download_url: String,
    pub urls: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct WebDropSnapshot {
    pub loaded: bool,
    pub listening: bool,
    pub port: i64,
    pub drops: Vec<WebDropEntry>,
    pub last_created: Option<WebDropEntry>,
}

/// Complete host-driven view state assembled strictly from command snapshots.
#[derive(Debug, Clone, Default)]
pub struct AppState {
    pub meta: SnapshotMeta,
    pub assistant: AssistantSnapshot,
    pub legacy: LegacyTransferSnapshot,
    pub cloud: CloudAccountsSnapshot,
    pub storage: StorageSnapshot,
    pub webdrop: WebDropSnapshot,
    pub drafts: BTreeMap<String, DraftEntry>,
    pub saved_active_conversation: String,
    pub last_notice: String,
    pub last_notice_is_error: bool,
    pub last_opened_path: Option<String>,
    pub last_opened_text: Option<(String, String)>,
}

impl AppState {
    /// Applies a host command snapshot object (carrying optional `_command`, `_route`, `_error`, `_busy`).
    pub fn apply_snapshot(&mut self, snapshot: &Value) {
        let meta = SnapshotMeta::from_snapshot(snapshot);
        self.meta = meta.clone();

        if !meta.error.is_empty() {
            self.last_notice = commands::sanitize_error(&meta.command, &meta.error);
            self.last_notice_is_error = true;
            return;
        }

        if !snapshot.is_object() {
            if let Some(arr) = snapshot.as_array()
                && !arr.is_empty()
                && arr.iter().all(|item| {
                    item.get("version").and_then(Value::as_i64) == Some(1)
                        && item.get("id").and_then(Value::as_str).is_some()
                        && item.get("name").and_then(Value::as_str).is_some()
                        && item.get("size").and_then(Value::as_i64).is_some()
                        && item.get("createdAt").and_then(Value::as_str).is_some()
                })
            {
                self.legacy.cloud_inbox = arr.clone();
            }
            return;
        }

        let cmd = commands::normalize_command(&meta.command);
        match cmd {
            commands::ASSISTANT_INSPECT | commands::ASSISTANT_SYNC => {
                self.apply_assistant_inspect(snapshot);
                if let Some(sync) = snapshot.get("sync") {
                    let msg = str_field(sync, "message");
                    self.assistant.last_sync_message = msg.to_owned();
                }
            }
            commands::ASSISTANT_DEVICES => {
                self.apply_assistant_devices(snapshot);
            }
            commands::ASSISTANT_PREFERENCES_INSPECT | commands::ASSISTANT_PREFERENCES_UPDATE => {
                self.apply_preferences(snapshot);
            }
            commands::ASSISTANT_STORAGE_INSPECT => {
                self.apply_storage_inspect(snapshot);
            }
            commands::ASSISTANT_STORAGE_CLEAN => {
                self.storage.last_freed_bytes = Some(i64_field(snapshot, "freedBytes"));
                self.storage.last_errors = str_array(snapshot.get("errors"));
                if let Some(removed) = snapshot.get("removed").and_then(Value::as_array) {
                    let removed_ids: BTreeSet<&str> =
                        removed.iter().filter_map(Value::as_str).collect();
                    self.storage
                        .files
                        .retain(|f| !removed_ids.contains(f.item_id.as_str()));
                }
                self.last_notice = format!(
                    "已释放 {}",
                    format_storage_size(self.storage.last_freed_bytes.unwrap_or(0))
                );
                self.last_notice_is_error = false;
            }
            commands::ASSISTANT_OPEN => {
                let text = opt_str(snapshot, "text");
                let path = opt_str(snapshot, "path");
                let needs_download = bool_field(snapshot, "needsDownload");
                let item_id = str_field(snapshot, "itemId").to_owned();
                if let Some(t) = text.filter(|s| !s.is_empty()) {
                    self.last_opened_text = Some((item_id, t));
                } else if let Some(p) = path.filter(|s| !s.is_empty()) {
                    self.last_opened_path = Some(p.clone());
                    self.last_notice = format!("已就绪：{p}");
                    self.last_notice_is_error = false;
                } else if needs_download {
                    self.last_notice = "文件尚未下载到本地，请稍后重试。".to_owned();
                    self.last_notice_is_error = false;
                }
            }
            commands::ASSISTANT_LINK_EXPORT => {
                self.legacy.last_link_code = opt_str(snapshot, "code").filter(|s| !s.is_empty());
                if self.legacy.last_link_code.is_some() {
                    self.last_notice = "连接码已生成，可在另一台设备上扫码或粘贴。".to_owned();
                    self.last_notice_is_error = false;
                }
            }
            commands::ASSISTANT_LINK_PREVIEW => {
                let name = str_field(snapshot, "name");
                let device_id = str_field(snapshot, "deviceId");
                let scope = str_field(snapshot, "scope");
                let relay_included = bool_field(snapshot, "relayIncluded");
                let mut parts = Vec::new();
                if !name.is_empty() {
                    parts.push(format!("设备：{name}"));
                }
                if !device_id.is_empty() {
                    parts.push(format!("设备号：{device_id}"));
                }
                if !scope.is_empty() {
                    parts.push(format!("范围：{scope}"));
                }
                if relay_included {
                    parts.push("含网盘配置".to_owned());
                }
                self.legacy.last_link_preview = Some(if parts.is_empty() {
                    "连接码有效。".to_owned()
                } else {
                    parts.join(" · ")
                });
            }
            commands::ASSISTANT_LINK_IMPORT => {
                self.legacy.last_link_preview = None;
                let relay_imported = bool_field(snapshot, "relayImported");
                if let Some(linked) = snapshot.get("linked").and_then(Value::as_bool) {
                    self.assistant.identity.linked = linked;
                }
                if let Some(cid) = opt_str(snapshot, "conversationId").filter(|s| !s.is_empty()) {
                    self.assistant.identity.conversation_id = cid.clone();
                    self.assistant.identity.conversation_key = format!("shared:{cid}");
                }
                self.last_notice = if relay_imported {
                    "已加入共享会话，并同步导入中转配置。".to_owned()
                } else {
                    "已加入共享会话。".to_owned()
                };
                self.last_notice_is_error = false;
            }
            commands::ASSISTANT_SEND => {
                let accepted = bool_field(snapshot, "accepted");
                self.last_notice = if accepted {
                    "已加入发送队列。".to_owned()
                } else {
                    "发送没有被接受，请重试。".to_owned()
                };
                self.last_notice_is_error = !accepted;
            }
            commands::ASSISTANT_CANCEL => {
                let cancelled = bool_field(snapshot, "cancelled");
                self.last_notice = if cancelled {
                    "已请求取消。".to_owned()
                } else {
                    "该条目无法取消，可能已送达或已结束。".to_owned()
                };
                self.last_notice_is_error = !cancelled;
            }
            commands::ASSISTANT_RETRY => {
                let retried = bool_field(snapshot, "retried");
                self.last_notice = if retried {
                    "已重新加入队列。".to_owned()
                } else {
                    "该条目当前无需重试。".to_owned()
                };
                self.last_notice_is_error = !retried;
            }
            commands::ASSISTANT_RECEIVE_RESPOND => {
                let accepted = bool_field(snapshot, "accepted");
                let remembered = bool_field(snapshot, "remembered");
                self.last_notice = if accepted && remembered {
                    "已接受并记住该设备，正在接收文件。".to_owned()
                } else if accepted {
                    "已接受，正在接收文件。".to_owned()
                } else {
                    "已拒绝这次接收。".to_owned()
                };
                self.last_notice_is_error = false;
            }
            commands::ASSISTANT_PUBLIC_JOIN => {
                let joined = bool_field(snapshot, "joined");
                if joined {
                    self.assistant.identity.public_room_state = "public".to_owned();
                    self.assistant.identity.authorization_error.clear();
                    self.assistant.identity.linked = true;
                    self.last_notice = "已加入公屏。".to_owned();
                } else {
                    self.last_notice = "已提交公屏加入申请，等待授权。".to_owned();
                }
                self.last_notice_is_error = false;
            }
            commands::ASSISTANT_PUBLIC_LEAVE => {
                self.assistant.identity.public_room_state = "public-left".to_owned();
                self.assistant.identity.linked = false;
                self.last_notice = "已退出公屏。".to_owned();
                self.last_notice_is_error = false;
            }
            commands::ASSISTANT_PUBLIC_PRIVATE => {
                self.assistant.identity.public_room_state = "private".to_owned();
                self.last_notice = "已切换回原私人共享会话。".to_owned();
                self.last_notice_is_error = false;
            }
            commands::INSPECT => {
                self.apply_legacy_inspect(snapshot);
            }
            commands::PAIRING => {
                self.legacy.last_pair_code = opt_str(snapshot, "code").filter(|s| !s.is_empty());
                if self.legacy.last_pair_code.is_some() {
                    self.last_notice = "文件互传码已生成，可扫码或复制给对方。".to_owned();
                    self.last_notice_is_error = false;
                }
            }
            commands::PAIR_PREVIEW => {
                let name = opt_str(snapshot, "name")
                    .or_else(|| opt_str(snapshot, "deviceName"))
                    .unwrap_or_else(|| "另一台设备".to_owned());
                let device_id = str_field(snapshot, "deviceId");
                let address = str_field(snapshot, "address");
                let has_inbox = bool_field(snapshot, "hasInbox");
                let mut parts = vec![format!("已识别：{name}")];
                if !device_id.is_empty() {
                    parts.push(format!("设备号 {device_id}"));
                }
                if !address.is_empty() {
                    parts.push(format!("地址 {address}"));
                }
                if has_inbox {
                    parts.push("支持公网投递".to_owned());
                }
                parts.push("允许文件互传".to_owned());
                self.legacy.last_pair_preview = Some(parts.join(" · "));
            }
            commands::PAIR_IMPORT => {
                let name = str_field(snapshot, "paired");
                self.legacy.last_pair_preview = None;
                self.last_notice = if name.is_empty() {
                    "设备已添加，可在私聊或批量传输中选择。".to_owned()
                } else {
                    format!("设备 {name} 已添加。")
                };
                self.last_notice_is_error = false;
            }
            commands::PEER_CHECK => {
                let id = str_field(snapshot, "deviceId");
                let state = str_field(snapshot, "state");
                let message = str_field(snapshot, "message");
                if let Some(peer) = self.legacy.peers.iter_mut().find(|p| p.device_id == id) {
                    peer.state = state.to_owned();
                    peer.message = message.to_owned();
                    peer.checked_at = opt_str(snapshot, "checkedAt");
                }
                self.last_notice = if message.is_empty() {
                    format!("设备检测结果：{state}")
                } else {
                    message.to_owned()
                };
                self.last_notice_is_error = state == "offline";
            }
            commands::PEERS_REMOVE => {
                let removed = str_field(snapshot, "removed");
                self.legacy.peers.retain(|p| p.device_id != removed);
                self.last_notice = "已移除设备。".to_owned();
                self.last_notice_is_error = false;
            }
            commands::RECEIVE_START | commands::RECEIVE_STOP => {
                let receiving = bool_field(snapshot, "receiving");
                self.assistant.receiving = receiving;
                self.legacy.receiving = receiving;
                if let Some(listener) = snapshot.get("tailnetListener").and_then(Value::as_bool) {
                    self.legacy.tailnet_listener = listener;
                    self.assistant.tailnet_listener = listener;
                }
                if cmd == commands::RECEIVE_STOP {
                    self.assistant.receiving_note.clear();
                    self.legacy.tailnet_listener = false;
                    self.assistant.tailnet_listener = false;
                } else if let Some(note) = opt_str(snapshot, "note") {
                    self.assistant.receiving_note = note;
                }
                self.last_notice = if receiving {
                    "已开启自动接收。".to_owned()
                } else {
                    "已暂停接收。".to_owned()
                };
                self.last_notice_is_error = false;
            }
            commands::CONFIGURE => {
                if let Some(receiving) = snapshot.get("receiving").and_then(Value::as_bool) {
                    self.assistant.receiving = receiving;
                    self.legacy.receiving = receiving;
                }
                if let Some(listener) = snapshot.get("tailnetListener").and_then(Value::as_bool) {
                    self.legacy.tailnet_listener = listener;
                    self.assistant.tailnet_listener = listener;
                }
                if let Some(note) = opt_str(snapshot, "note") {
                    self.assistant.receiving_note = note;
                }
                self.last_notice = "设置已保存。".to_owned();
                self.last_notice_is_error = false;
            }
            commands::SEND_DIRECT | commands::SEND_CLOUD | commands::CLOUD_DOWNLOAD => {
                self.last_notice = "传输任务已启动。".to_owned();
                self.last_notice_is_error = false;
            }
            commands::CANCEL => {
                self.last_notice = "已请求取消当前传输。".to_owned();
                self.last_notice_is_error = false;
            }
            commands::CLOUD_CHECK => {
                self.legacy.cloud_reachable = Some(bool_field(snapshot, "connected"));
                self.last_notice = "网盘连接正常，可以中转文件。".to_owned();
                self.last_notice_is_error = false;
            }
            commands::CLOUD_LIST => {
                if let Some(arr) = snapshot.as_array() {
                    self.legacy.cloud_inbox = arr.clone();
                } else if let Some(arr) = snapshot
                    .get("files")
                    .or_else(|| snapshot.get("items"))
                    .or_else(|| snapshot.get("result"))
                    .or_else(|| snapshot.get("data"))
                    .and_then(Value::as_array)
                {
                    self.legacy.cloud_inbox = arr.clone();
                }
            }
            commands::CLOUD_EXPORT => {
                self.legacy.last_cloud_code = opt_str(snapshot, "code").filter(|s| !s.is_empty());
                if self.legacy.last_cloud_code.is_some() {
                    self.last_notice = "网盘连接码已生成，请只分享给自己的设备。".to_owned();
                    self.last_notice_is_error = false;
                }
            }
            commands::CLOUD_IMPORT => {
                self.last_notice = "网盘已连接，可以直接中转文件。".to_owned();
                self.last_notice_is_error = false;
            }
            commands::OPENLIST_START => {
                self.legacy.open_list_running = true;
                if let Some(url) = opt_str(snapshot, "adminUrl").filter(|s| !s.is_empty()) {
                    self.legacy.admin_url = url;
                }
                self.legacy.open_list_password =
                    opt_str(snapshot, "password").filter(|s| !s.is_empty());
                self.last_notice = "OpenList 已启动，请打开管理页挂载网盘。".to_owned();
                self.last_notice_is_error = false;
            }
            commands::OPENLIST_STOP => {
                self.legacy.open_list_running = false;
                self.legacy.open_list_password = None;
                self.last_notice = "OpenList 已停止。".to_owned();
                self.last_notice_is_error = false;
            }
            commands::OPENLIST_CONNECT => {
                self.last_notice = "已在本机 OpenList 建立专用中转账号并连接。".to_owned();
                self.last_notice_is_error = false;
            }
            commands::CLOUD_ACCOUNTS_INSPECT
            | commands::CLOUD_ACCOUNTS_DEFAULT
            | commands::CLOUD_ACCOUNTS_PAUSE
            | commands::CLOUD_ACCOUNTS_DISCONNECT
            | commands::CLOUD_ACCOUNTS_DIRECTORY
            | commands::CLOUD_ACCOUNTS_PREFERENCES => {
                self.apply_cloud_accounts(snapshot);
            }
            commands::CLOUD_ACCOUNTS_AUTHORIZE_BEGIN
            | commands::CLOUD_ACCOUNTS_AUTHORIZE_STATUS
            | commands::CLOUD_ACCOUNTS_AUTHORIZE_CANCEL
            | commands::CLOUD_ACCOUNTS_AUTHORIZE_COMPLETE => {
                self.cloud.active_operation = parse_cloud_operation(snapshot);
            }
            commands::CLOUD_ACCOUNTS_FOLDERS => {
                self.cloud.folders_available = bool_field(snapshot, "available");
                self.cloud.folders_unavailable_reason =
                    str_field(snapshot, "unavailableReason").to_owned();
                self.cloud.folders = snapshot
                    .get("folders")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|f| {
                                let id = str_field(f, "id");
                                if id.is_empty() {
                                    return None;
                                }
                                Some(CloudFolder {
                                    id: id.to_owned(),
                                    name: str_field(f, "name").to_owned(),
                                })
                            })
                            .collect()
                    })
                    .unwrap_or_default();
            }
            commands::DROP_LIST => {
                self.apply_drop_list(snapshot);
            }
            commands::DROP_CREATE => {
                if let Some(entry) = parse_drop_entry(snapshot) {
                    self.webdrop.port = i64_field(snapshot, "port");
                    self.webdrop.listening = true;
                    self.webdrop.last_created = Some(entry.clone());
                    self.webdrop.drops.retain(|d| d.id != entry.id);
                    self.webdrop.drops.insert(0, entry);
                    self.last_notice = "浏览器直下链接已创建。".to_owned();
                    self.last_notice_is_error = false;
                }
            }
            commands::DROP_REVOKE => {
                let id = str_field(snapshot, "id");
                let revoked = bool_field(snapshot, "revoked");
                if revoked {
                    for d in &mut self.webdrop.drops {
                        if d.id == id {
                            d.revoked = true;
                            d.active = false;
                        }
                    }
                    self.last_notice = "直下链接已撤销。".to_owned();
                } else {
                    self.last_notice = "该链接可能已过期或不存在。".to_owned();
                }
                self.last_notice_is_error = !revoked;
            }
            "" => {
                // Fallback shape inference when host passes raw snapshot without `_command`.
                if snapshot.get("identity").is_some() && snapshot.get("items").is_some() {
                    self.apply_assistant_inspect(snapshot);
                } else if snapshot.get("settings").is_some() && snapshot.get("peers").is_some() {
                    self.apply_legacy_inspect(snapshot);
                } else if snapshot.get("accounts").is_some() && snapshot.get("providers").is_some()
                {
                    self.apply_cloud_accounts(snapshot);
                } else if snapshot.get("drops").is_some() {
                    self.apply_drop_list(snapshot);
                }
            }
            _ => {}
        }
    }

    fn apply_assistant_inspect(&mut self, value: &Value) {
        let Some(identity) = value.get("identity").filter(|v| v.is_object()) else {
            return;
        };
        let local_id = str_field(identity, "id").to_owned();
        self.assistant.loaded = true;
        self.assistant.identity = AssistantIdentity {
            id: local_id.clone(),
            name: str_field(identity, "name").to_owned(),
            linked: bool_field(identity, "linked"),
            link_state: str_field(identity, "linkState").to_owned(),
            conversation_id: str_field(identity, "conversationId").to_owned(),
            conversation_key: str_field(identity, "conversationKey").to_owned(),
            public_room_state: {
                let s = str_field(identity, "publicRoomState");
                if s.is_empty() { "private" } else { s }.to_owned()
            },
            authorization_error: str_field(identity, "authorizationError").to_owned(),
            has_private_conversation: bool_field(identity, "hasPrivateConversation"),
            own_devices: i64_field(identity, "ownDevices").max(0) as usize,
        };

        if let Some(items_arr) = value.get("items").and_then(Value::as_array) {
            let mut items: Vec<AssistantItem> = items_arr
                .iter()
                .filter_map(|node| parse_assistant_item(node, &local_id))
                .collect();
            // Module returns newest first; render chronologically (oldest top, newest bottom).
            items.sort_by(|a, b| a.created_at.cmp(&b.created_at));
            self.assistant.items = items;
        }
        if let Some(members) = value.get("members").and_then(Value::as_array) {
            self.assistant.members = members.iter().filter_map(parse_assistant_device).collect();
        }
        if let Some(reqs) = value.get("pendingRequests").and_then(Value::as_array) {
            self.assistant.pending_requests = reqs
                .iter()
                .filter_map(|r| {
                    let id = str_field(r, "requestId");
                    if id.is_empty() {
                        return None;
                    }
                    Some(AssistantPendingRequest {
                        request_id: id.to_owned(),
                        device_id: str_field(r, "deviceId").to_owned(),
                        name: {
                            let n = str_field(r, "name");
                            if n.is_empty() { "另一台设备" } else { n }.to_owned()
                        },
                        item_names: str_array(r.get("itemNames")),
                        expires_at: str_field(r, "expiresAt").to_owned(),
                    })
                })
                .collect();
        }
        if let Some(relay) = value.get("relay") {
            self.assistant.relay = AssistantRelayState::from_wire(str_field(relay, "state"));
            self.assistant.relay_message = str_field(relay, "message").to_owned();
        }
        if let Some(recv) = value.get("receiving").and_then(Value::as_bool) {
            self.assistant.receiving = recv;
        }
        if let Some(details) = value.get("receivingDetails") {
            self.assistant.tailnet_listener = bool_field(details, "tailnetListener");
            self.assistant.listen_address = str_field(details, "address").to_owned();
            self.assistant.listen_port = i64_field(details, "port");
            self.assistant.discoverable = bool_field(details, "discoverable");
            self.assistant.receiving_note = str_field(details, "note").to_owned();
        }
    }

    fn apply_assistant_devices(&mut self, value: &Value) {
        self.assistant.devices = value
            .get("devices")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(parse_assistant_device).collect())
            .unwrap_or_default();
        let state = str_field(value, "discoveryState");
        let msg = str_field(value, "message");
        let count = self.assistant.devices.len();
        self.assistant.discovery = match state {
            "partial" => AssistantDiscoveryState::Partial,
            "unsupported" => AssistantDiscoveryState::Unsupported,
            "failed" => AssistantDiscoveryState::Failed,
            _ => AssistantDiscoveryState::Completed,
        };
        self.assistant.discovery_message = if !msg.is_empty() {
            msg.to_owned()
        } else {
            match self.assistant.discovery {
                AssistantDiscoveryState::Partial => {
                    if count == 0 {
                        "查找时间用完了，还没有设备应答。稍后可以再试一次。".to_owned()
                    } else {
                        format!("已找到 {count} 台可用设备，还有设备没有应答。")
                    }
                }
                AssistantDiscoveryState::Unsupported => {
                    "这台设备当前无法自动查找设备，请用连接码添加。".to_owned()
                }
                AssistantDiscoveryState::Failed => "查找设备失败，请检查网络后重试。".to_owned(),
                _ => {
                    if count == 0 {
                        "没有找到可用的设备。".to_owned()
                    } else {
                        format!("找到 {count} 台设备。")
                    }
                }
            }
        };
    }

    fn apply_preferences(&mut self, value: &Value) {
        if let Some(key) = opt_str(value, "conversationKey").filter(|s| !s.is_empty()) {
            self.saved_active_conversation = key.clone();
            if value.get("drafts").is_none() {
                self.drafts.insert(key, parse_draft(value));
            }
        }
        if let Some(map) = value.get("drafts").and_then(Value::as_object) {
            for (k, v) in map {
                self.drafts.insert(k.clone(), parse_draft(v));
            }
        }
    }

    fn apply_storage_inspect(&mut self, value: &Value) {
        self.storage.loaded = true;
        self.storage.files = value
            .get("files")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|node| {
                        let id = str_field(node, "itemId");
                        if id.is_empty() {
                            return None;
                        }
                        Some(StorageFileEntry {
                            item_id: id.to_owned(),
                            name: str_field(node, "name").to_owned(),
                            bytes: i64_field(node, "bytes"),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
    }

    fn apply_cloud_accounts(&mut self, value: &Value) {
        self.cloud.loaded = true;
        self.cloud.providers = value
            .get("providers")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|p| {
                        let id = str_field(p, "id");
                        if id.is_empty() {
                            return None;
                        }
                        Some(CloudProvider {
                            id: id.to_owned(),
                            name: str_field(p, "name").to_owned(),
                            authorization_available: bool_field(p, "authorizationAvailable"),
                            unavailable_reason: str_field(p, "unavailableReason").to_owned(),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        self.cloud.accounts = value
            .get("accounts")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|a| {
                        let id = str_field(a, "id");
                        if id.is_empty() {
                            return None;
                        }
                        let cap = a.get("capacity");
                        let (used, total) = match cap {
                            Some(Value::Number(n)) => (None, n.as_i64().filter(|&v| v >= 0)),
                            Some(obj @ Value::Object(_)) => (
                                obj.get("usedBytes").and_then(Value::as_i64).filter(|&v| v >= 0),
                                obj.get("totalBytes").and_then(Value::as_i64).filter(|&v| v >= 0),
                            ),
                            _ => (None, None),
                        };
                        let recovery = str_field(a, "recovery");
                        let error = str_field(a, "error");
                        Some(CloudAccount {
                            id: id.to_owned(),
                            provider_id: str_field(a, "providerId").to_owned(),
                            display_name: str_field(a, "displayName").to_owned(),
                            status: str_field(a, "status").to_owned(),
                            folder_id: str_field(a, "folderId").to_owned(),
                            folder_name: str_field(a, "folderName").to_owned(),
                            used_bytes: used,
                            total_bytes: total,
                            status_message: if !recovery.is_empty() {
                                recovery.to_owned()
                            } else {
                                error.to_owned()
                            },
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        if let Some(prefs) = value.get("preferences") {
            self.cloud.default_account_id =
                opt_str(prefs, "defaultAccountId").filter(|s| !s.is_empty());
            self.cloud.mode = {
                let m = str_field(prefs, "mode");
                if m.is_empty() { "auto" } else { m }.to_owned()
            };
            self.cloud.cleanup_policy = {
                let c = str_field(prefs, "cleanupPolicy");
                if c.is_empty() { "manual" } else { c }.to_owned()
            };
            self.cloud.cleanup_available = bool_field(prefs, "cleanupAvailable");
            self.cloud.cleanup_unavailable_reason =
                str_field(prefs, "cleanupUnavailableReason").to_owned();
            self.cloud.transfer_available = bool_field(prefs, "transferAvailable");
            self.cloud.transfer_unavailable_reason = {
                let r = str_field(prefs, "transferUnavailableReason");
                if r.is_empty() {
                    "当前版本尚未接入网盘发送。自动方式仍可传输；仅经网盘会保留待发内容。"
                } else {
                    r
                }
                .to_owned()
            };
        }
        if let Some(ops) = value.get("operations").and_then(Value::as_array) {
            let parsed_ops: Vec<CloudOperation> =
                ops.iter().filter_map(parse_cloud_operation).collect();
            if let Some(current_id) = self
                .cloud
                .active_operation
                .as_ref()
                .map(|o| o.operation_id.clone())
                && let Some(updated) = parsed_ops.iter().find(|o| o.operation_id == current_id)
            {
                self.cloud.active_operation = Some(updated.clone());
            } else if let Some(active) = parsed_ops
                .iter()
                .find(|o| matches!(o.state.as_str(), "waiting" | "preparing"))
            {
                self.cloud.active_operation = Some(active.clone());
            }
        }
    }

    fn apply_legacy_inspect(&mut self, value: &Value) {
        self.legacy.loaded = true;
        self.legacy.local_device_id = str_field(value, "localDeviceId").to_owned();
        self.legacy.local_name = str_field(value, "localName").to_owned();
        self.legacy.receiving = bool_field(value, "receiving");
        self.legacy.tailnet_listener = bool_field(value, "tailnetListener");
        self.legacy.open_list_running = bool_field(value, "openListRunning");
        self.legacy.admin_url = str_field(value, "adminUrl").to_owned();
        self.legacy.busy = bool_field(value, "busy");
        if let Some(settings) = value.get("settings") {
            self.legacy.receive_directory = str_field(settings, "receiveDirectory").to_owned();
            self.legacy.listen_address = str_field(settings, "listenAddress").to_owned();
            self.legacy.web_dav_url = str_field(settings, "webDavUrl").to_owned();
            self.legacy.username = str_field(settings, "username").to_owned();
            self.legacy.max_receive_gib = i64_field(settings, "maxReceiveGiB").max(1);
            self.legacy.cloud_configured = !self.legacy.web_dav_url.trim().is_empty();
        }
        if let Some(peers_arr) = value
            .get("peers")
            .or_else(|| value.get("settings").and_then(|s| s.get("peers")))
            .and_then(Value::as_array)
        {
            self.legacy.peers = peers_arr
                .iter()
                .filter_map(|p| {
                    let id = str_field(p, "deviceId");
                    if id.is_empty() {
                        return None;
                    }
                    let name = str_field(p, "name");
                    let state = str_field(p, "state");
                    Some(TransferPeer {
                        device_id: id.to_owned(),
                        name: if name.is_empty() { "未命名设备" } else { name }.to_owned(),
                        address: str_field(p, "address").to_owned(),
                        state: if state.is_empty() { "unknown" } else { state }.to_owned(),
                        checked_at: opt_str(p, "checkedAt").filter(|s| !s.is_empty()),
                        message: str_field(p, "message").to_owned(),
                    })
                })
                .collect();
        }
        if let Some(cloud) = value.get("cloud") {
            if let Some(cfg) = cloud.get("configured").and_then(Value::as_bool) {
                self.legacy.cloud_configured = cfg;
            }
            self.legacy.cloud_reachable = cloud.get("reachable").and_then(Value::as_bool);
            self.legacy.cloud_message = str_field(cloud, "message").to_owned();
        }
        if let Some(relay) = value.get("assistantRelay") {
            self.assistant.relay = AssistantRelayState::from_wire(str_field(relay, "state"));
            self.assistant.relay_message = str_field(relay, "message").to_owned();
        }
        if let Some(progress) = value.get("progress").filter(|v| v.is_object()) {
            self.legacy.progress_name = str_field(progress, "name").to_owned();
            self.legacy.progress_done = i64_field(progress, "done");
            self.legacy.progress_total = i64_field(progress, "total");
            self.legacy.progress_state = str_field(progress, "state").to_owned();
        }
        if let Some(history) = value.get("history").and_then(Value::as_array) {
            self.legacy.history = history
                .iter()
                .map(|h| TransferHistoryEntry {
                    name: str_field(h, "name").to_owned(),
                    state: str_field(h, "state").to_owned(),
                    message: str_field(h, "message").to_owned(),
                    time: str_field(h, "time").to_owned(),
                    done: i64_field(h, "done"),
                    total: i64_field(h, "total"),
                    direction: str_field(h, "direction").to_owned(),
                    peer: str_field(h, "peer").to_owned(),
                    delivery: str_field(h, "delivery").to_owned(),
                })
                .collect();
        }
        if let Some(batch) = value.get("batchResult").filter(|v| v.is_object()) {
            self.legacy.last_batch_id = str_field(batch, "id").to_owned();
            self.legacy.last_batch_outcomes = batch
                .get("outcomes")
                .and_then(Value::as_array)
                .map(|rows| {
                    rows.iter()
                        .map(|r| TransferOutcome {
                            name: str_field(r, "name").to_owned(),
                            state: str_field(r, "state").to_owned(),
                            delivery: str_field(r, "delivery").to_owned(),
                            peer: str_field(r, "peer").to_owned(),
                            message: str_field(r, "message").to_owned(),
                        })
                        .collect()
                })
                .unwrap_or_default();
        }
    }

    fn apply_drop_list(&mut self, value: &Value) {
        self.webdrop.loaded = true;
        self.webdrop.listening = bool_field(value, "listening");
        self.webdrop.port = i64_field(value, "port");
        self.webdrop.drops = value
            .get("drops")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(parse_drop_entry).collect())
            .unwrap_or_default();
    }

    /// Merges paired peers from `legacy.peers` and `assistant.devices` without duplicates.
    pub fn remembered_devices(&self) -> Vec<AssistantDevice> {
        let mut out = Vec::new();
        let mut seen = BTreeSet::new();
        for peer in &self.legacy.peers {
            if seen.insert(peer.device_id.clone()) {
                out.push(AssistantDevice {
                    device_id: peer.device_id.clone(),
                    name: peer.name.clone(),
                    address: peer.address.clone(),
                    platform: String::new(),
                    paired: true,
                    available: peer.is_online(),
                    own: false,
                    can_private_message: true,
                    requires_pairing: false,
                    message: peer.message.clone(),
                });
            }
        }
        for dev in &self.assistant.devices {
            if dev.paired && seen.insert(dev.device_id.clone()) {
                out.push(dev.clone());
            }
        }
        out
    }

    /// Builds sidebar conversation entries mirroring `AssistantView.Navigation.cs`.
    pub fn conversation_entries(&self, active_key: &str, active_draft: &str) -> Vec<ConversationEntry> {
        let shared_key = self.assistant.shared_conversation_key().to_owned();
        let items = &self.assistant.items;
        let peers = self.remembered_devices();
        let peer_map: BTreeMap<&str, &AssistantDevice> =
            peers.iter().map(|p| (p.device_id.as_str(), p)).collect();

        let make_entry = |key: String, name: String, device_id: Option<String>, is_archive: bool| {
            let msgs: Vec<&AssistantItem> = items
                .iter()
                .filter(|item| item.effective_conversation_key(&shared_key) == key)
                .collect();
            let latest = msgs.last().copied();
            let draft = if key == active_key {
                active_draft
            } else {
                self.drafts
                    .get(&key)
                    .map(|d| d.draft_text.as_str())
                    .unwrap_or("")
            };
            let preview = if !draft.trim().is_empty() {
                format!("[草稿] {}", draft.replace('\n', " "))
            } else if let Some(msg) = latest {
                if msg.is_text() {
                    msg.text.clone().unwrap_or_default()
                } else {
                    format!("[文件] {}", msg.display_name())
                }
            } else if device_id.is_none() && !is_archive {
                let pub_state = self.assistant.identity.public_state();
                if pub_state == "public" {
                    "本服务所有已授权用户可见".to_owned()
                } else if pub_state.starts_with("public") {
                    "正在加入公屏 · 无需连接码".to_owned()
                } else {
                    "私人共享会话 · 可在设置中加入公屏".to_owned()
                }
            } else if is_archive {
                "只读历史记录".to_owned()
            } else {
                "文字、照片和文件".to_owned()
            };
            let read_at = self
                .drafts
                .get(&key)
                .map(|d| d.last_read_at.as_str())
                .unwrap_or("");
            let unread = msgs
                .iter()
                .filter(|item| {
                    item.sender_device_id.as_deref() != Some(self.assistant.identity.id.as_str())
                        && !item.created_at.is_empty()
                        && (read_at.is_empty() || item.created_at.as_str() > read_at)
                })
                .count();
            ConversationEntry {
                key,
                name,
                device_id,
                preview,
                updated_at: latest.map(|m| m.created_at.clone()).unwrap_or_default(),
                unread,
                is_archive,
            }
        };

        let mut entries = vec![make_entry(shared_key.clone(), "文件传输助手".to_owned(), None, false)];

        let mut private_keys = BTreeSet::new();
        for item in items {
            let k = item.effective_conversation_key(&shared_key);
            if k.starts_with(commands::DEVICE_KEY_PREFIX) {
                private_keys.insert(k);
            }
        }
        for p in &peers {
            private_keys.insert(format!("{}{}", commands::DEVICE_KEY_PREFIX, p.device_id));
        }
        for k in self.drafts.keys() {
            if k.starts_with(commands::DEVICE_KEY_PREFIX) {
                private_keys.insert(k.clone());
            }
        }
        if active_key.starts_with(commands::DEVICE_KEY_PREFIX) {
            private_keys.insert(active_key.to_owned());
        }

        let mut private_entries: Vec<ConversationEntry> = private_keys
            .into_iter()
            .map(|key| {
                let id = key
                    .strip_prefix(commands::DEVICE_KEY_PREFIX)
                    .unwrap_or(&key)
                    .to_owned();
                let name = peer_map
                    .get(id.as_str())
                    .map(|p| p.name.clone())
                    .or_else(|| {
                        items
                            .iter()
                            .rev()
                            .find(|i| {
                                i.effective_conversation_key(&shared_key) == key
                                    && i.sender_device_id.as_deref() == Some(id.as_str())
                                    && !i.sender_name.is_empty()
                            })
                            .map(|i| i.sender_name.clone())
                    })
                    .or_else(|| {
                        self.drafts
                            .get(&key)
                            .map(|d| d.target_name.clone())
                            .filter(|n| !n.is_empty())
                    })
                    .unwrap_or_else(|| id.clone());
                make_entry(key, name, Some(id), false)
            })
            .collect();
        private_entries.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
        entries.extend(private_entries);

        let mut archive_keys = BTreeSet::new();
        for item in items {
            let k = item.effective_conversation_key(&shared_key);
            if k != shared_key && !k.starts_with(commands::DEVICE_KEY_PREFIX) {
                archive_keys.insert(k);
            }
        }
        for k in archive_keys {
            let label = if k == "history" {
                "历史记录"
            } else {
                "以前的共享会话"
            };
            entries.push(make_entry(k, label.to_owned(), None, true));
        }

        entries
    }
}

fn parse_assistant_item(node: &Value, local_id: &str) -> Option<AssistantItem> {
    let id = str_field(node, "id");
    if id.is_empty() {
        return None;
    }
    let sender_device_id = opt_str(node, "senderDeviceId").filter(|s| !s.is_empty());
    let is_incoming = sender_device_id
        .as_deref()
        .is_some_and(|sender| !sender.is_empty() && sender != local_id);
    let receipts = node
        .get("receipts")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|r| {
                    let dev = str_field(r, "deviceId");
                    if dev.is_empty() {
                        return None;
                    }
                    let name = opt_str(r, "deviceName")
                        .or_else(|| opt_str(r, "name"))
                        .unwrap_or_default();
                    let at = opt_str(r, "savedAt")
                        .or_else(|| opt_str(r, "at"))
                        .unwrap_or_default();
                    Some(AssistantReceipt {
                        device_id: dev.to_owned(),
                        device_name: name,
                        at,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Some(AssistantItem {
        id: id.to_owned(),
        kind: AssistantItemKind::from_wire(str_field(node, "kind")),
        text: opt_str(node, "text"),
        name: opt_str(node, "name"),
        size: i64_field(node, "size"),
        created_at: str_field(node, "createdAt").to_owned(),
        sender_device_id,
        sender_name: str_field(node, "senderName").to_owned(),
        target_device_id: opt_str(node, "targetDeviceId").filter(|s| !s.is_empty()),
        state: AssistantItemState::from_wire(str_field(node, "state")),
        bytes_done: i64_field(node, "bytesDone"),
        local_path: opt_str(node, "localPath").filter(|s| !s.is_empty()),
        error: opt_str(node, "error").filter(|s| !s.is_empty()),
        receipts,
        conversation_key: str_field(node, "conversationKey").to_owned(),
        transport_route: opt_str(node, "transportRoute").filter(|s| !s.is_empty()),
        is_incoming,
    })
}

fn parse_assistant_device(node: &Value) -> Option<AssistantDevice> {
    let device_id = opt_str(node, "deviceId")
        .or_else(|| opt_str(node, "id"))
        .filter(|s| !s.is_empty())?;
    let name = str_field(node, "name");
    let paired = bool_field(node, "paired");
    let can_private = node
        .get("canPrivateMessage")
        .and_then(Value::as_bool)
        .unwrap_or(paired);
    Some(AssistantDevice {
        device_id,
        name: if name.is_empty() { "未命名设备" } else { name }.to_owned(),
        address: str_field(node, "address").to_owned(),
        platform: str_field(node, "platform").to_owned(),
        paired,
        available: bool_field(node, "available"),
        own: bool_field(node, "own"),
        can_private_message: can_private,
        requires_pairing: bool_field(node, "requiresPairing"),
        message: str_field(node, "message").to_owned(),
    })
}

fn parse_draft(node: &Value) -> DraftEntry {
    let missing = node
        .get("missingAttachments")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|m| {
                    let name = str_field(m, "name");
                    if !name.is_empty() {
                        Some(name.to_owned())
                    } else {
                        opt_str(m, "path")
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    DraftEntry {
        draft_text: str_field(node, "draftText").to_owned(),
        attachment_paths: str_array(node.get("attachmentPaths")),
        missing_attachments: missing,
        target_device_id: opt_str(node, "targetDeviceId").filter(|s| !s.is_empty()),
        target_name: str_field(node, "targetName").to_owned(),
        target_usable: node
            .get("targetUsable")
            .and_then(Value::as_bool)
            .unwrap_or(true),
        scroll_offset: node
            .get("scrollOffset")
            .and_then(Value::as_f64)
            .unwrap_or(0.0),
        last_read_at: str_field(node, "lastReadAt").to_owned(),
        saved_at: str_field(node, "savedAt").to_owned(),
    }
}

fn parse_cloud_operation(node: &Value) -> Option<CloudOperation> {
    let op_id = str_field(node, "operationId");
    if op_id.is_empty() {
        return None;
    }
    let authorization_url = opt_str(node, "authorizationUrl").filter(|url| {
        !url.is_empty() && !url.contains('?') && !url.contains('#') && !url.contains('@')
    });
    Some(CloudOperation {
        operation_id: op_id.to_owned(),
        provider_id: str_field(node, "providerId").to_owned(),
        account_id: opt_str(node, "accountId").filter(|s| !s.is_empty()),
        state: str_field(node, "state").to_owned(),
        authorization_url,
        error: opt_str(node, "error").filter(|s| !s.is_empty()),
        recovery: opt_str(node, "recovery").filter(|s| !s.is_empty()),
    })
}

fn parse_drop_entry(node: &Value) -> Option<WebDropEntry> {
    let id = str_field(node, "id");
    if id.is_empty() {
        return None;
    }
    Some(WebDropEntry {
        id: id.to_owned(),
        file_name: str_field(node, "fileName").to_owned(),
        file_path: str_field(node, "filePath").to_owned(),
        size_bytes: i64_field(node, "sizeBytes"),
        expires_at: str_field(node, "expiresAt").to_owned(),
        max_downloads: i64_field(node, "maxDownloads"),
        download_count: i64_field(node, "downloadCount"),
        revoked: bool_field(node, "revoked"),
        active: bool_field(node, "active"),
        primary_url: str_field(node, "primaryUrl").to_owned(),
        download_url: str_field(node, "downloadUrl").to_owned(),
        urls: str_array(node.get("urls")),
    })
}

pub fn format_size(bytes: i64) -> String {
    if bytes >= 1_073_741_824 {
        format!("{:.2} GB", bytes as f64 / 1_073_741_824.0)
    } else if bytes >= 1_048_576 {
        format!("{:.1} MB", bytes as f64 / 1_048_576.0)
    } else if bytes >= 1024 {
        format!("{:.0} KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

pub fn format_storage_size(bytes: i64) -> String {
    if bytes >= 1_048_576 {
        format!("{:.1} MB", bytes as f64 / 1_048_576.0)
    } else {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    }
}

pub fn format_cloud_bytes(bytes: i64) -> String {
    if bytes >= 1i64 << 40 {
        format!("{:.1} TB", bytes as f64 / (1i64 << 40) as f64)
    } else if bytes >= 1i64 << 30 {
        format!("{:.1} GB", bytes as f64 / (1i64 << 30) as f64)
    } else if bytes >= 1i64 << 20 {
        format!("{:.1} MB", bytes as f64 / (1i64 << 20) as f64)
    } else if bytes >= 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

/// Extracts `HH:MM` from an RFC 3339 / ISO 8601 timestamp string without external crates.
pub fn format_short_time(iso: &str) -> String {
    if let Some((_, rest)) = iso.split_once('T')
        && rest.len() >= 5
    {
        return rest[..5].to_owned();
    }
    String::new()
}

/// Extracts `YYYY-MM-DD HH:MM` from an RFC 3339 / ISO 8601 timestamp string.
pub fn format_date_time(iso: &str) -> String {
    if let Some((date, rest)) = iso.split_once('T')
        && rest.len() >= 5
    {
        return format!("{date} {}", &rest[..5]);
    }
    iso.to_owned()
}

/// Cleans trailing generated device suffixes (matching `AssistantView.CleanDeviceLabel`).
pub fn clean_device_label(name: &str) -> String {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return "本机".to_owned();
    }
    for marker in [" phone-", " device-", " android-", " desktop-"] {
        if let Some(pos) = trimmed.rfind(marker) {
            let suffix = &trimmed[pos + marker.len()..];
            if suffix.len() >= 6 && suffix.bytes().all(|b| b.is_ascii_hexdigit()) {
                let prefix = trimmed[..pos].trim();
                if !prefix.is_empty() {
                    return prefix.to_owned();
                }
            }
        }
    }
    trimmed.to_owned()
}

/// Short uppercase extension tag for compact file cards.
pub fn file_extension_label(file_name: &str, is_image: bool) -> String {
    let ext = Path::new(file_name)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_uppercase();
    match ext.as_str() {
        "PNG" | "JPG" | "JPEG" | "WEBP" | "GIF" | "BMP" | "HEIC" => "IMG".to_owned(),
        "ZIP" | "7Z" | "RAR" | "TAR" | "GZ" => {
            if ext.len() <= 3 {
                ext
            } else {
                "ZIP".to_owned()
            }
        }
        "" if is_image => "IMG".to_owned(),
        "" => "FILE".to_owned(),
        other if other.len() <= 4 => other.to_owned(),
        other => other[..3].to_owned(),
    }
}

pub fn file_name_of(path: &str) -> &str {
    Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(path)
}

fn str_field<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or("")
}

fn opt_str(value: &Value, key: &str) -> Option<String> {
    value.get(key).and_then(Value::as_str).map(str::to_owned)
}

fn bool_field(value: &Value, key: &str) -> bool {
    value.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn i64_field(value: &Value, key: &str) -> i64 {
    value.get(key).and_then(Value::as_i64).unwrap_or(0)
}

fn str_array(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn stored_without_receipt_is_never_reported_as_delivered() {
        let mut state = AppState::default();
        state.apply_snapshot(&json!({
            "_command": commands::ASSISTANT_INSPECT,
            "identity": {
                "id": "desktop-1",
                "name": "Desktop",
                "linked": true,
                "conversationKey": "shared:s1",
                "publicRoomState": "private"
            },
            "items": [{
                "id": "item-1",
                "kind": "file",
                "name": "report.pdf",
                "size": 2048,
                "createdAt": "2026-12-26T10:00:00Z",
                "senderDeviceId": "desktop-1",
                "senderName": "Desktop",
                "state": "stored",
                "transportRoute": "cloud-quark",
                "receipts": []
            }],
            "relay": { "state": "available", "message": "" },
            "receiving": true
        }));

        let item = &state.assistant.items[0];
        assert_eq!(item.state_text(), "已发送，等待接收");
        assert_eq!(item.transfer_state_text(), "夸克网盘 · 已发送，等待接收");
        assert!(!item.can_cancel());
    }

    #[test]
    fn receipt_confirms_delivery_and_counts_distinct_recipients() {
        let mut state = AppState::default();
        state.apply_snapshot(&json!({
            "_command": commands::ASSISTANT_INSPECT,
            "identity": { "id": "desktop-1", "name": "Desktop", "linked": true, "conversationKey": "shared:s1" },
            "items": [{
                "id": "item-2",
                "kind": "text",
                "text": "hello",
                "createdAt": "2026-12-26T10:01:00Z",
                "senderDeviceId": "desktop-1",
                "state": "stored",
                "receipts": [
                    { "deviceId": "desktop-1", "deviceName": "Desktop", "savedAt": "2026-12-26T10:01:01Z" },
                    { "deviceId": "phone-1", "deviceName": "Pixel", "savedAt": "2026-12-26T10:01:02Z" },
                    { "deviceId": "phone-1", "deviceName": "Pixel", "savedAt": "2026-12-26T10:01:03Z" },
                    { "deviceId": "tablet-1", "deviceName": "Pad", "savedAt": "2026-12-26T10:01:04Z" }
                ]
            }]
        }));
        assert_eq!(state.assistant.items[0].confirmed_recipient_count(), 2);
        assert_eq!(state.assistant.items[0].state_text(), "已送达 2 台设备");
    }

    #[test]
    fn error_snapshot_sets_sanitized_notice_without_erasing_items() {
        let mut state = AppState::default();
        state.apply_snapshot(&json!({
            "_command": commands::ASSISTANT_INSPECT,
            "identity": { "id": "pc-1", "name": "PC", "conversationKey": "shared:x" },
            "items": [{ "id": "a", "kind": "text", "text": "keep me", "state": "delivered", "senderDeviceId": "pc-1" }]
        }));
        state.apply_snapshot(&json!({
            "_command": commands::PAIR_IMPORT,
            "_error": "invalid token mpt://pair/secret123",
            "_busy": false
        }));
        assert_eq!(state.assistant.items.len(), 1);
        assert!(state.last_notice_is_error);
        assert!(!state.last_notice.contains("secret123"));
    }

    #[test]
    fn conversation_entries_include_shared_private_drafts_and_archive() {
        let mut state = AppState::default();
        state.apply_snapshot(&json!({
            "_command": commands::ASSISTANT_INSPECT,
            "identity": { "id": "pc-1", "name": "PC", "conversationKey": "shared:main", "publicRoomState": "public" },
            "items": [
                { "id": "1", "kind": "text", "text": "public msg", "senderDeviceId": "other", "createdAt": "2026-12-26T10:00:00Z", "conversationKey": "shared:main" },
                { "id": "2", "kind": "file", "name": "a.zip", "senderDeviceId": "phone-9", "senderName": "Phone", "createdAt": "2026-12-26T10:05:00Z", "conversationKey": "device:phone-9" },
                { "id": "3", "kind": "text", "text": "old", "senderDeviceId": "pc-1", "createdAt": "2026-12-25T10:00:00Z", "conversationKey": "history" }
            ]
        }));
        let entries = state.conversation_entries("shared:main", "草稿内容");
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].name, "文件传输助手");
        assert!(entries[0].preview.starts_with("[草稿]"));
        assert_eq!(entries[1].name, "Phone");
        assert_eq!(entries[1].unread, 1);
        assert_eq!(entries[2].name, "历史记录");
        assert!(entries[2].is_archive);
    }

    #[test]
    fn cloud_accounts_and_drop_list_parse_accurately() {
        let mut state = AppState::default();
        state.apply_snapshot(&json!({
            "_command": commands::CLOUD_ACCOUNTS_INSPECT,
            "providers": [{ "id": "quark", "name": "夸克网盘", "authorizationAvailable": true }],
            "accounts": [{
                "id": "acc-1",
                "providerId": "quark",
                "displayName": "我的夸克",
                "status": "ready",
                "folderId": "/m/MPT-1",
                "folderName": "MPT-1",
                "capacity": { "usedBytes": 1073741824, "totalBytes": 10737418240u64 }
            }],
            "preferences": { "defaultAccountId": "acc-1", "mode": "cloudOnly", "transferAvailable": true }
        }));
        assert_eq!(state.cloud.mode_label(), "仅经网盘");
        assert_eq!(state.cloud.default_account().unwrap().display_name, "我的夸克");
        assert_eq!(state.cloud.accounts[0].space_label(), "已用 1.0 GB / 10.0 GB");

        state.apply_snapshot(&json!({
            "_command": commands::DROP_LIST,
            "listening": true,
            "port": 19900,
            "drops": [{
                "id": "drop-1",
                "fileName": "demo.bin",
                "filePath": "C:/demo.bin",
                "sizeBytes": 4096,
                "expiresAt": "2026-12-26T12:00:00Z",
                "maxDownloads": 3,
                "downloadCount": 1,
                "revoked": false,
                "active": true,
                "primaryUrl": "http://127.0.0.1:19900/d/abc",
                "downloadUrl": "http://127.0.0.1:19900/d/abc?dl=1",
                "urls": ["http://127.0.0.1:19900/d/abc"]
            }]
        }));
        assert!(state.webdrop.listening);
        assert_eq!(state.webdrop.drops[0].file_name, "demo.bin");
    }

    #[test]
    fn clean_device_label_and_extension_badge() {
        assert_eq!(clean_device_label("MPT 手机 phone-a1b2c3d4"), "MPT 手机");
        assert_eq!(clean_device_label("Studio"), "Studio");
        assert_eq!(file_extension_label("photo.JPG", true), "IMG");
        assert_eq!(file_extension_label("setup.apk", false), "APK");
        assert_eq!(file_extension_label("README", false), "FILE");
    }

    #[test]
    fn parses_rust_backend_capacity_operations_previews_and_redacts_debug() {
        let mut state = AppState::default();
        state.apply_snapshot(&json!({
            "_command": commands::CLOUD_ACCOUNTS_INSPECT,
            "providers": [{ "id": "quark", "name": "夸克网盘", "authorizationAvailable": false }],
            "accounts": [{
                "id": "acc-num",
                "providerId": "quark",
                "displayName": "夸克",
                "status": "ready",
                "folderId": "/m/MPT-1",
                "folderName": "MPT-1",
                "capacity": 2147483648i64
            }],
            "preferences": { "defaultAccountId": "acc-num", "mode": "auto", "transferAvailable": false },
            "operations": [{
                "operationId": "op-99",
                "providerId": "quark",
                "state": "waiting",
                "authorizationUrl": "https://pan.quark.cn/?token=SECRET_QUERY#SECRET_FRAG"
            }]
        }));
        assert_eq!(state.cloud.accounts[0].space_label(), "容量 2.0 GB");
        let op = state.cloud.active_operation.as_ref().expect("active op restored");
        assert_eq!(op.operation_id, "op-99");
        assert!(op.authorization_url.is_none());

        state.apply_snapshot(&json!({
            "_command": commands::OPENLIST_START,
            "adminUrl": "http://127.0.0.1:15244",
            "password": "SUPER_SECRET_ADMIN_PW"
        }));
        let debug = format!("{:?}", state.legacy);
        assert!(!debug.contains("SUPER_SECRET_ADMIN_PW"));
        assert!(debug.contains("<redacted>"));

        state.apply_snapshot(&json!({
            "_command": commands::PAIR_PREVIEW,
            "deviceId": "phone-1",
            "name": "Pixel",
            "address": "100.64.0.9",
            "hasInbox": true
        }));
        let pair_prev = state.legacy.last_pair_preview.as_deref().unwrap();
        assert!(pair_prev.contains("phone-1"));
        assert!(pair_prev.contains("支持公网投递"));

        state.apply_snapshot(&json!({
            "_command": commands::ASSISTANT_LINK_PREVIEW,
            "name": "Workstation",
            "deviceId": "pc-1",
            "scope": "own-devices",
            "relayIncluded": true
        }));
        let link_prev = state.legacy.last_link_preview.as_deref().unwrap();
        assert!(link_prev.contains("pc-1"));
        assert!(link_prev.contains("含网盘配置"));

        state.apply_snapshot(&json!({
            "_command": commands::ASSISTANT_PUBLIC_JOIN,
            "joined": true
        }));
        assert_eq!(state.assistant.identity.public_room_state, "public");
        assert_eq!(state.last_notice, "已加入公屏。");

        state.apply_snapshot(&json!({
            "_command": commands::CONFIGURE,
            "saved": true,
            "receiving": true,
            "tailnetListener": true,
            "note": ""
        }));
        assert!(state.assistant.receiving);
        assert!(state.legacy.tailnet_listener);
    }
}
