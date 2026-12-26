use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::sync::Mutex;

use crate::encoding::{now_rfc3339, random_hex};
use crate::files::{is_allowed_device_address, validate_device_id, write_atomic};
use crate::url_policy::validate_webdav_url;

pub const MAX_HISTORY_RECORDS: usize = 50;
pub const MAX_PUBLISH_ENTRIES: usize = 100;

pub const SETTING_KEYS: &[&str] = &[
    "deviceId",
    "receiveDirectory",
    "listenAddress",
    "peerAddress",
    "webDavUrl",
    "username",
    "recipient",
    "maxReceiveGiB",
];

pub const SECRET_KEYS: &[&str] = &["password", "peerToken"];

pub const CLOUD_PENDING_REASON: &str = "已保留待发内容。仅经网盘需要完成网盘授权和指定文件领取能力；可恢复网盘，或在我的网盘中改为自动。";

#[derive(Debug, Clone)]
pub struct TransferSnapshot {
    pub sequence: i64,
    pub records: Vec<Value>,
    pub active: Option<Value>,
}

/// Durable transfer history (`history.json`, max 50 records) matching legacy `TransferStore`.
pub struct TransferStore {
    path: PathBuf,
    sequence: AtomicI64,
    write_gate: Mutex<()>,
}

impl TransferStore {
    pub fn new(directory: &Path) -> Self {
        Self {
            path: directory.join("history.json"),
            sequence: AtomicI64::new(0),
            write_gate: Mutex::new(()),
        }
    }

    pub fn sequence(&self) -> i64 {
        self.sequence.load(Ordering::SeqCst)
    }

    pub fn next_sequence(&self) -> i64 {
        self.sequence.fetch_add(1, Ordering::SeqCst) + 1
    }

    pub fn load(&self) -> anyhow::Result<TransferSnapshot> {
        if !self.path.exists() {
            return Ok(TransferSnapshot {
                sequence: 0,
                records: Vec::new(),
                active: None,
            });
        }
        let raw = std::fs::read_to_string(&self.path)
            .with_context(|| format!("无法读取传输历史文件：{}", self.path.display()))?;
        let value: Value = serde_json::from_str(&raw).map_err(|_| {
            anyhow::anyhow!(
                "传输历史文件已损坏，未做任何修改：{}。请修复或重命名该文件后重新加载工具。",
                self.path.display()
            )
        })?;
        let Some(obj) = value.as_object() else {
            bail!(
                "传输历史文件已损坏，未做任何修改：{}。请修复或重命名该文件后重新加载工具。",
                self.path.display()
            );
        };
        let mut records = Vec::new();
        if let Some(rec_val) = obj.get("records") {
            if !rec_val.is_null() {
                let Some(arr) = rec_val.as_array() else {
                    bail!(
                        "传输历史文件格式无效：{}。请修复或重命名该文件后重新加载工具。",
                        self.path.display()
                    );
                };
                for item in arr {
                    let Some(rec_obj) = item.as_object() else {
                        bail!(
                            "传输历史文件中存在无法识别的记录：{}。请修复或重命名该文件后重新加载工具。",
                            self.path.display()
                        );
                    };
                    if rec_obj.get("name").is_none_or(Value::is_null)
                        || rec_obj.get("state").is_none_or(Value::is_null)
                    {
                        bail!(
                            "传输历史文件中存在无法识别的记录：{}。请修复或重命名该文件后重新加载工具。",
                            self.path.display()
                        );
                    }
                    records.push(item.clone());
                }
            }
        }
        trim_history(&mut records);
        let seq = obj.get("sequence").and_then(Value::as_i64).unwrap_or(0);
        let computed = seq.max(records.len() as i64);
        self.sequence.store(computed, Ordering::SeqCst);
        let active = obj
            .get("active")
            .filter(|v| v.is_object())
            .cloned();
        Ok(TransferSnapshot {
            sequence: computed,
            records,
            active,
        })
    }

    pub async fn save(&self, records: Vec<Value>, active: Option<Value>) -> anyhow::Result<()> {
        let _guard = self.write_gate.lock().await;
        let mut trimmed = records;
        trim_history(&mut trimmed);
        let payload = json!({
            "sequence": self.sequence(),
            "active": active,
            "records": trimmed,
        });
        let bytes = serde_json::to_vec(&payload)?;
        let path = self.path.clone();
        tokio::task::spawn_blocking(move || write_atomic(&path, &bytes))
            .await
            .context("history save task failed")??;
        Ok(())
    }
}

fn trim_history(records: &mut Vec<Value>) {
    if records.len() > MAX_HISTORY_RECORDS {
        let excess = records.len() - MAX_HISTORY_RECORDS;
        records.drain(0..excess);
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PublishEntry {
    pub path: String,
    pub name: String,
    pub time: String,
}

/// Queue of received files pending external downloads publication (`publish-pending.json`).
pub struct PublishQueue {
    path: PathBuf,
    gate: Mutex<()>,
}

impl PublishQueue {
    pub fn new(directory: &Path) -> Self {
        Self {
            path: directory.join("publish-pending.json"),
            gate: Mutex::new(()),
        }
    }

    pub async fn load(&self) -> anyhow::Result<Vec<PublishEntry>> {
        let _guard = self.gate.lock().await;
        self.read_sync()
    }

    pub async fn add(&self, path: &str, name: &str) -> anyhow::Result<()> {
        let _guard = self.gate.lock().await;
        let mut entries: Vec<PublishEntry> = self
            .read_sync()?
            .into_iter()
            .filter(|e| e.path != path)
            .collect();
        entries.push(PublishEntry {
            path: path.to_string(),
            name: name.to_string(),
            time: now_rfc3339(),
        });
        self.write_sync(&mut entries)
    }

    pub async fn remove(&self, path: &str) -> anyhow::Result<()> {
        let _guard = self.gate.lock().await;
        let mut entries: Vec<PublishEntry> = self
            .read_sync()?
            .into_iter()
            .filter(|e| e.path != path)
            .collect();
        self.write_sync(&mut entries)
    }

    fn read_sync(&self) -> anyhow::Result<Vec<PublishEntry>> {
        if !self.path.exists() {
            return Ok(Vec::new());
        }
        let raw = std::fs::read_to_string(&self.path)
            .with_context(|| format!("无法读取待发布记录：{}", self.path.display()))?;
        let entries: Vec<PublishEntry> = serde_json::from_str(&raw).map_err(|_| {
            anyhow::anyhow!(
                "待发布记录已损坏，未做任何修改：{}。请修复或重命名该文件后重试。",
                self.path.display()
            )
        })?;
        Ok(entries)
    }

    fn write_sync(&self, entries: &mut Vec<PublishEntry>) -> anyhow::Result<()> {
        if entries.is_empty() {
            if self.path.exists() {
                let _ = std::fs::remove_file(&self.path);
            }
            return Ok(());
        }
        if entries.len() > MAX_PUBLISH_ENTRIES {
            let excess = entries.len() - MAX_PUBLISH_ENTRIES;
            entries.drain(0..excess);
        }
        let bytes = serde_json::to_vec(entries)?;
        write_atomic(&self.path, &bytes)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OwnDevice {
    pub device_id: String,
    pub name: String,
    pub address: String,
    pub confirmed_at: String,
}

pub fn load_own_devices(data_root: &Path, local_device_id: &str) -> Vec<OwnDevice> {
    let path = data_root.join("own-devices.json");
    if !path.exists() {
        return Vec::new();
    }
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    let Ok(saved) = serde_json::from_str::<Vec<OwnDevice>>(&raw) else {
        return Vec::new();
    };
    saved
        .into_iter()
        .filter(|d| !d.device_id.is_empty() && d.device_id != local_device_id)
        .collect()
}

pub fn save_own_devices(data_root: &Path, devices: &[OwnDevice]) -> anyhow::Result<()> {
    let path = data_root.join("own-devices.json");
    let bytes = serde_json::to_vec(devices)?;
    write_atomic(&path, &bytes)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CloudProvider {
    pub id: String,
    pub name: String,
    pub authorization_available: bool,
    pub unavailable_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CloudPreferences {
    #[serde(default)]
    pub default_account_id: Option<String>,
    #[serde(default = "default_cloud_mode")]
    pub mode: String,
    #[serde(default)]
    pub transfer_available: bool,
    #[serde(default = "default_transfer_reason")]
    pub transfer_unavailable_reason: String,
    #[serde(default)]
    pub cleanup_available: bool,
    #[serde(default = "default_cleanup_reason")]
    pub cleanup_unavailable_reason: String,
}

fn default_cloud_mode() -> String {
    "auto".to_string()
}

fn default_transfer_reason() -> String {
    "账号目录已接入后，还需完成指定文件领取通道；当前自动方式继续使用现有传输，仅经网盘会保留待发内容。"
        .to_string()
}

fn default_cleanup_reason() -> String {
    "尚未建立专用副本的归属记录，暂不提供自动清理。".to_string()
}

impl Default for CloudPreferences {
    fn default() -> Self {
        Self {
            default_account_id: None,
            mode: default_cloud_mode(),
            transfer_available: false,
            transfer_unavailable_reason: default_transfer_reason(),
            cleanup_available: false,
            cleanup_unavailable_reason: default_cleanup_reason(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CloudAccountState {
    #[serde(default)]
    pub accounts: Vec<CloudAccount>,
    #[serde(default)]
    pub preferences: CloudPreferences,
}

pub fn load_cloud_accounts(data_root: &Path) -> anyhow::Result<CloudAccountState> {
    let path = data_root.join("cloud-accounts.json");
    if !path.exists() {
        return Ok(CloudAccountState::default());
    }
    let raw = std::fs::read_to_string(&path)
        .with_context(|| format!("网盘账号记录无法读取，原记录未修改：{}", path.display()))?;
    let state: CloudAccountState = serde_json::from_str(&raw).map_err(|_| {
        anyhow::anyhow!("网盘账号记录无法读取，原记录未修改：{}", path.display())
    })?;
    Ok(state)
}

pub fn save_cloud_accounts(data_root: &Path, state: &CloudAccountState) -> anyhow::Result<()> {
    let path = data_root.join("cloud-accounts.json");
    let bytes = serde_json::to_vec(state)?;
    write_atomic(&path, &bytes)
}

pub fn set_cloud_mode(prior: &CloudPreferences, mode: &str) -> anyhow::Result<CloudPreferences> {
    if !matches!(mode, "auto" | "cloudOnly" | "publicRelay") {
        bail!("传输方式必须是 auto、cloudOnly 或 publicRelay。");
    }
    let mut next = prior.clone();
    next.mode = mode.to_string();
    Ok(next)
}

pub fn set_cloud_default(state: &CloudAccountState, id: &str) -> anyhow::Result<CloudAccountState> {
    if !state
        .accounts
        .iter()
        .any(|a| a.id == id && a.status == "ready")
    {
        bail!("请选择当前可用且未暂停的网盘。");
    }
    let mut next = state.clone();
    next.preferences.default_account_id = Some(id.to_string());
    Ok(next)
}

pub fn default_settings(data_root: &Path) -> anyhow::Result<Map<String, Value>> {
    let prefix = if cfg!(target_os = "android") {
        "phone-"
    } else {
        "pc-"
    };
    let device_id = format!("{prefix}{}", random_hex::<4>()?);
    let receive_dir = data_root.join("incoming");
    let mut map = Map::new();
    map.insert("deviceId".to_string(), Value::String(device_id));
    map.insert(
        "receiveDirectory".to_string(),
        Value::String(receive_dir.to_string_lossy().to_string()),
    );
    map.insert("listenAddress".to_string(), Value::String(String::new()));
    map.insert("peerAddress".to_string(), Value::String(String::new()));
    map.insert("webDavUrl".to_string(), Value::String(String::new()));
    map.insert("username".to_string(), Value::String(String::new()));
    map.insert("recipient".to_string(), Value::String("android".to_string()));
    map.insert("maxReceiveGiB".to_string(), json!(20));
    map.insert("peers".to_string(), Value::Array(Vec::new()));
    Ok(map)
}

pub fn merge_settings(current: &Map<String, Value>, patch: &Map<String, Value>) -> Map<String, Value> {
    let mut merged = current.clone();
    for (k, v) in patch {
        merged.insert(k.clone(), v.clone());
    }
    merged
}

pub fn read_settings_file(path: &Path) -> anyhow::Result<Map<String, Value>> {
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("无法读取设置文件：{}", path.display()))?;
    let value: Value = serde_json::from_str(&raw).map_err(|_| {
        anyhow::anyhow!(
            "设置文件已损坏，未做任何修改：{}。请修复或重命名该文件后重新加载工具。",
            path.display()
        )
    })?;
    let Some(obj) = value.as_object() else {
        bail!(
            "设置文件已损坏，未做任何修改：{}。请修复或重命名该文件后重新加载工具。",
            path.display()
        );
    };
    if let Some(peers) = obj.get("peers") {
        if !peers.is_null() && !peers.is_array() {
            bail!(
                "设置文件中的设备列表格式无效：{}。请修复或重命名该文件后重新加载工具。",
                path.display()
            );
        }
    }
    Ok(obj.clone())
}

pub fn write_settings_file(path: &Path, settings: &Map<String, Value>) -> anyhow::Result<()> {
    let bytes = serde_json::to_vec(&Value::Object(settings.clone()))?;
    write_atomic(path, &bytes)
}

pub fn setting_text(settings: &Map<String, Value>, key: &str) -> anyhow::Result<String> {
    match settings.get(key) {
        None | Some(Value::Null) => Ok(String::new()),
        Some(Value::String(s)) => Ok(s.clone()),
        Some(_) => bail!("设置项 {key} 需要文本值。"),
    }
}

pub fn max_receive_gib(settings: &Map<String, Value>) -> anyhow::Result<i64> {
    let value = settings
        .get("maxReceiveGiB")
        .and_then(Value::as_i64)
        .ok_or_else(|| anyhow::anyhow!("接收大小上限请填写 1–1024 之间的整数。"))?;
    if !(1..=1024).contains(&value) {
        bail!("接收限制应在 1–1024 GiB 之间。");
    }
    Ok(value)
}

pub fn validate_settings(settings: &Map<String, Value>) -> anyhow::Result<()> {
    let device_id = setting_text(settings, "deviceId")?;
    validate_device_id(&device_id)?;
    let recipient = setting_text(settings, "recipient")?;
    validate_device_id(&recipient)?;

    let directory = setting_text(settings, "receiveDirectory")?;
    if !Path::new(&directory).is_absolute() {
        bail!("请选择绝对路径作为收件目录。");
    }
    if directory.chars().count() > 400 {
        bail!("收件目录路径过长。");
    }

    for key in ["listenAddress", "peerAddress"] {
        let addr = setting_text(settings, key)?;
        if !addr.is_empty() {
            let ip: IpAddr = addr
                .parse()
                .map_err(|_| anyhow::anyhow!("设备地址请填写局域网、Tailscale 或回环 IP 地址。"))?;
            if !is_allowed_device_address(ip) {
                bail!("设备地址请填写局域网、Tailscale 或回环 IP 地址。");
            }
        }
    }

    let webdav = setting_text(settings, "webDavUrl")?;
    if !webdav.is_empty() {
        validate_webdav_url(&webdav)?;
    }
    let username = setting_text(settings, "username")?;
    if username.chars().count() > 128 || username.chars().any(char::is_control) {
        bail!("OpenList 用户名无效。");
    }
    max_receive_gib(settings)?;
    Ok(())
}

pub fn local_machine_name() -> String {
    if cfg!(target_os = "android") {
        return "MPT 手机".to_string();
    }
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "MPT".to_string())
}

pub fn platform_name() -> &'static str {
    if cfg!(target_os = "android") {
        "android"
    } else if cfg!(target_os = "windows") {
        "windows"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(target_os = "linux") {
        "linux"
    } else {
        ""
    }
}
