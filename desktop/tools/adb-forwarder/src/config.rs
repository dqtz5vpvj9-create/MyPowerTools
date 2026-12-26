//! Configuration, settings, protected workflow state, and broker approval request stores.
//! All files are strictly scoped under the provided `root` (`MPT_DATA_ROOT`).

use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use aes_gcm::aead::{AeadInPlace, KeyInit, OsRng, rand_core::RngCore};
use aes_gcm::{Aes256Gcm, Nonce, Tag};
use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::broker::{
    BrokerLaunch, BrokerLaunchResolver, BrokerRequestMetadata, InstalledBrokerLaunchResolver,
    action_id_for, build_request_payload, canonical_action, capture_preconditions,
    hash_preconditions, is_hex, new_request_window, prune_stale_broker_metadata,
    read_bounded_request_file, read_broker_metadata, remove_request_and_meta,
    validate_broker_request_bytes, validate_broker_rules, write_broker_metadata,
};
use crate::encoding::{base64_decode, base64_encode, fixed_hex_eq, sha256_hex, to_hex_lower, to_hex_upper};
use crate::model::{
    AdbPortProxyPlan, MAX_FORWARD_PORT, MODULE_ID, PortProxyPrecondition, PortProxyRuleSnapshot,
    default_settings,
};
use crate::time_util::parse_rfc3339_ms;

const WORKFLOW_STATE_SCHEMA: u32 = 2;
const WINDOWS_PROTECTION: &str = "dpapi-current-user";
const PORTABLE_PROTECTION: &str = "user-bound-aes-gcm";
const WORKFLOW_ENTROPY: &[u8] = b"MyPowerTools/adb-forwarder/workflow-state/v2";
const BROKER_REQUEST_PRUNE_AGE_MS: i64 = 10 * 60 * 1_000;
const MAX_CONFIG_BYTES: u64 = 1024 * 1024;
const MAX_SETTINGS_BYTES: u64 = 256 * 1024;
const MAX_WORKFLOW_STATE_BYTES: u64 = 256 * 1024;

/// Derived layout under `MPT_DATA_ROOT`.
#[derive(Debug, Clone)]
pub struct ToolPaths {
    pub root: PathBuf,
    pub tool_data_dir: PathBuf,
    pub cache_dir: PathBuf,
    pub log_dir: PathBuf,
    pub settings_path: PathBuf,
    pub revision_path: PathBuf,
    pub service_state_path: PathBuf,
    pub service_log_path: PathBuf,
    pub config_path: PathBuf,
    pub workflow_state_path: PathBuf,
    pub broker_requests_dir: PathBuf,
}

impl ToolPaths {
    pub fn from_root(root: &Path) -> Self {
        let tool_data_dir = root.join("state").join("tools").join(MODULE_ID);
        let cache_dir = tool_data_dir.join("cache");
        let log_dir = tool_data_dir.join("logs");
        let settings_path = tool_data_dir.join("settings.json");
        let revision_path = tool_data_dir.join("settings.revision");
        let service_state_path = tool_data_dir.join("service-state.json");
        let service_log_path = log_dir.join("service.jsonl");
        let app_dir = root.join(MODULE_ID);
        let config_path = app_dir.join("devices.ini");
        let workflow_state_path = app_dir.join("workflow-state.json");
        let broker_requests_dir = root.join("broker-requests");
        Self {
            root: root.to_path_buf(),
            tool_data_dir,
            cache_dir,
            log_dir,
            settings_path,
            revision_path,
            service_state_path,
            service_log_path,
            config_path,
            workflow_state_path,
            broker_requests_dir,
        }
    }

    pub fn ensure_data_dirs(&self) -> Result<()> {
        fs::create_dir_all(&self.tool_data_dir)?;
        fs::create_dir_all(&self.cache_dir)?;
        fs::create_dir_all(&self.log_dir)?;
        Ok(())
    }
}

/// `[ForwardDevices]` entry in `devices.ini`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ForwardDeviceConfig {
    pub device_id: String,
    pub port: u16,
}

/// `[WifiAdb:<name>]` entry in `devices.ini`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WifiDeviceConfig {
    pub name: String,
    pub enabled: bool,
    pub usb_serial: String,
    pub host: String,
    pub port: u16,
    pub interval_seconds: u32,
}

/// Full parsed `devices.ini` configuration.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceConfiguration {
    pub forward_devices: Vec<ForwardDeviceConfig>,
    pub wakeup_pad_device_id: String,
    pub wifi_devices: Vec<WifiDeviceConfig>,
}

/// Result of reading `devices.ini` (non-fatal on missing/corrupt file, preserving error string).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoadedDeviceConfiguration {
    pub exists: bool,
    pub config_path: String,
    pub configuration: DeviceConfiguration,
    pub error: String,
}

impl DeviceConfiguration {
    pub fn is_idle(&self) -> bool {
        self.forward_devices.is_empty()
            && self.wifi_devices.is_empty()
            && self.wakeup_pad_device_id.trim().is_empty()
    }

    /// Loads `devices.ini` in legacy service mode (missing defaults to empty with message).
    pub fn load_from_path(path: &Path) -> LoadedDeviceConfiguration {
        let config_path = path.to_string_lossy().to_string();
        if is_reparse_point_or_symlink(path) {
            return LoadedDeviceConfiguration {
                exists: true,
                config_path,
                configuration: DeviceConfiguration::default(),
                error: "设备配置文件是符号链接或重解析点，已安全拒绝读取。".to_string(),
            };
        }
        if !path.exists() {
            return LoadedDeviceConfiguration {
                exists: false,
                config_path: config_path.clone(),
                configuration: DeviceConfiguration::default(),
                error: format!("设备配置不存在：{config_path}"),
            };
        }
        match fs::metadata(path) {
            Ok(meta) if meta.len() > MAX_CONFIG_BYTES => {
                return LoadedDeviceConfiguration {
                    exists: true,
                    config_path,
                    configuration: DeviceConfiguration::default(),
                    error: "设备配置文件超过 1 MiB 大小限制，已拒绝读取。".to_string(),
                };
            }
            Ok(_) => {}
            Err(err) => {
                return LoadedDeviceConfiguration {
                    exists: true,
                    config_path,
                    configuration: DeviceConfiguration::default(),
                    error: err.to_string(),
                };
            }
        }
        let raw = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(err) => {
                return LoadedDeviceConfiguration {
                    exists: true,
                    config_path,
                    configuration: DeviceConfiguration::default(),
                    error: err.to_string(),
                };
            }
        };
        match parse_devices_ini(&raw) {
            Ok(configuration) => LoadedDeviceConfiguration {
                exists: true,
                config_path,
                configuration,
                error: String::new(),
            },
            Err(err) => LoadedDeviceConfiguration {
                exists: true,
                config_path,
                configuration: DeviceConfiguration::default(),
                error: err.to_string(),
            },
        }
    }

    /// Validates all device entries before saving `devices.ini`.
    pub fn validate(&self) -> Result<()> {
        let mut errors = Vec::new();
        let mut seen_forward_ids = HashSet::new();
        let mut dup_forward_id: Option<String> = None;
        let mut seen_forward_ports = HashSet::new();
        let mut dup_forward_port: Option<u16> = None;
        let mut seen_wifi_names = HashSet::new();
        let mut dup_wifi_name: Option<String> = None;

        for (idx, device) in self.forward_devices.iter().enumerate() {
            if !is_safe_ini_token(&device.device_id, false) {
                errors.push(format!("有线设备 {} 的设备 ID 无效。", idx + 1));
            } else {
                let key = device.device_id.trim().to_ascii_lowercase();
                if !seen_forward_ids.insert(key) && dup_forward_id.is_none() {
                    dup_forward_id = Some(device.device_id.trim().to_string());
                }
            }
            if device.port == 0 || device.port > MAX_FORWARD_PORT {
                errors.push(format!(
                    "有线设备 {} 的共享端口需要在 1 到 {MAX_FORWARD_PORT} 之间。",
                    idx + 1
                ));
            } else if !seen_forward_ports.insert(device.port) && dup_forward_port.is_none() {
                dup_forward_port = Some(device.port);
            }
        }

        for (idx, device) in self.wifi_devices.iter().enumerate() {
            if !is_safe_ini_section_name(&device.name) {
                errors.push(format!("无线设备 {} 的名称无效。", idx + 1));
            } else {
                let key = device.name.trim().to_ascii_lowercase();
                if !seen_wifi_names.insert(key) && dup_wifi_name.is_none() {
                    dup_wifi_name = Some(device.name.trim().to_string());
                }
            }
            if !is_safe_ini_token(&device.usb_serial, true) {
                errors.push(format!("无线设备 {} 缺少恢复用 USB 序列号。", idx + 1));
            }
            if !is_safe_ini_token(&device.host, true) {
                errors.push(format!("无线设备 {} 缺少主机地址。", idx + 1));
            }
            if device.port == 0 {
                errors.push(format!(
                    "无线设备 {} 的端口需要在 1 到 65535 之间。",
                    idx + 1
                ));
            }
            if !(5..=86_400).contains(&device.interval_seconds) {
                errors.push(format!(
                    "无线设备 {} 的检查间隔需要在 5 到 86400 秒之间。",
                    idx + 1
                ));
            }
        }

        if !self.wakeup_pad_device_id.trim().is_empty()
            && !is_safe_ini_token(&self.wakeup_pad_device_id, true)
        {
            errors.push("WakeupPad 设备 ID 包含无效字符。".to_string());
        }
        if let Some(id) = dup_forward_id {
            errors.push(format!("有线设备 ID 重复：{id}。"));
        }
        if let Some(port) = dup_forward_port {
            errors.push(format!("有线共享端口重复：{port}。"));
        }
        if let Some(name) = dup_wifi_name {
            errors.push(format!("无线设备名称重复：{name}。"));
        }

        if !errors.is_empty() {
            bail!("{}", errors.join(" "));
        }
        Ok(())
    }

    pub fn to_ini_string(&self) -> String {
        let mut lines = vec![
            "; Managed by MyPowerTools ADB Forwarder".to_string(),
            "[ForwardDevices]".to_string(),
        ];
        for device in &self.forward_devices {
            lines.push(format!("{}={}", device.device_id.trim(), device.port));
        }
        lines.push(String::new());
        lines.push("[WakeupPad]".to_string());
        lines.push(format!("deviceId={}", self.wakeup_pad_device_id.trim()));
        for device in &self.wifi_devices {
            lines.push(String::new());
            lines.push(format!("[WifiAdb:{}]", device.name.trim()));
            lines.push(format!("enabled={}", device.enabled));
            lines.push(format!("usbSerial={}", device.usb_serial.trim()));
            lines.push(format!("host={}", device.host.trim()));
            lines.push(format!("port={}", device.port));
            lines.push(format!("intervalSeconds={}", device.interval_seconds));
        }
        let mut content = lines.join("\n");
        content.push('\n');
        content
    }

    /// Validates and atomically writes `devices.ini` (UTF-8 without BOM).
    pub fn save_to_path(&self, path: &Path) -> Result<()> {
        self.validate()?;
        let content = self.to_ini_string();
        write_atomic_replace(path, content.as_bytes())
    }
}

pub fn parse_devices_ini(raw: &str) -> Result<DeviceConfiguration> {
    let text = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut forward_devices = Vec::new();
    let mut wifi_devices = Vec::new();
    let mut wakeup_pad = String::new();
    let mut wakeup_seen = false;
    let mut section = String::new();
    let mut wifi_values: Option<HashMap<String, String>> = None;

    let complete_wifi = |section: &str,
                         values: &mut Option<HashMap<String, String>>,
                         out: &mut Vec<WifiDeviceConfig>|
     -> Result<()> {
        if !starts_with_ignore_ascii_case(section, "WifiAdb:") {
            return Ok(());
        }
        let Some(map) = values.take() else {
            return Ok(());
        };
        let name = section["WifiAdb:".len()..].trim().to_string();
        if !is_safe_ini_section_name(&name) {
            bail!("无线设备节名无效：{section}");
        }
        let enabled_str = map
            .get("enabled")
            .map(String::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("Wi-Fi ADB 配置 {name} 缺少 enabled。"))?;
        let enabled = parse_ini_bool(enabled_str)
            .ok_or_else(|| anyhow!("Wi-Fi ADB 配置 {name} 的 enabled 无效：{enabled_str}"))?;
        let usb_serial = map
            .get("usbserial")
            .map(String::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("Wi-Fi ADB 配置 {name} 缺少 usbSerial。"))?
            .to_string();
        let host = map
            .get("host")
            .map(String::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("Wi-Fi ADB 配置 {name} 缺少 host。"))?
            .to_string();
        let port_str = map
            .get("port")
            .map(String::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("Wi-Fi ADB 配置 {name} 缺少 port。"))?;
        let port: u16 = port_str
            .parse()
            .ok()
            .filter(|&p| p >= 1)
            .ok_or_else(|| anyhow!("Wi-Fi ADB 配置 {name} 的端口无效：{port_str}"))?;
        let interval_str = map
            .get("intervalseconds")
            .map(String::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("Wi-Fi ADB 配置 {name} 缺少 intervalSeconds。"))?;
        let interval_seconds: u32 = interval_str
            .parse()
            .ok()
            .filter(|&v| (5..=86_400).contains(&v))
            .ok_or_else(|| {
                anyhow!("Wi-Fi ADB 配置 {name} 的检查间隔需要在 5 到 86400 秒之间：{interval_str}")
            })?;
        out.push(WifiDeviceConfig {
            name,
            enabled,
            usb_serial,
            host,
            port,
            interval_seconds,
        });
        Ok(())
    };

    for raw_line in normalized.split('\n') {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with(';') || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            complete_wifi(&section, &mut wifi_values, &mut wifi_devices)?;
            section = line[1..line.len() - 1].trim().to_string();
            let is_forward = section.eq_ignore_ascii_case("ForwardDevices");
            let is_wakeup = section.eq_ignore_ascii_case("WakeupPad");
            let is_wifi = starts_with_ignore_ascii_case(&section, "WifiAdb:");
            if !is_forward && !is_wakeup && !is_wifi {
                bail!("未知配置节：[{section}]");
            }
            wifi_values = if is_wifi {
                let name = section["WifiAdb:".len()..].trim();
                if !is_safe_ini_section_name(name) {
                    bail!("无线设备节名无效：[{section}]");
                }
                Some(HashMap::new())
            } else {
                None
            };
            continue;
        }
        if section.is_empty() {
            bail!("配置行必须位于有效配置节内：{raw_line}");
        }
        let Some((k, v)) = line.split_once('=') else {
            bail!("无效配置行：{raw_line}");
        };
        let key = k.trim();
        let value = v.trim();
        if key.is_empty() {
            bail!("无效配置行：{raw_line}");
        }
        if section.eq_ignore_ascii_case("ForwardDevices") {
            let port: u16 = value
                .parse()
                .map_err(|_| anyhow!("{key} 的端口无效：{value}"))?;
            if port == 0 || port > MAX_FORWARD_PORT {
                bail!("{key} 的共享端口需要在 1 到 {MAX_FORWARD_PORT} 之间。");
            }
            forward_devices.push(ForwardDeviceConfig {
                device_id: key.to_string(),
                port,
            });
        } else if section.eq_ignore_ascii_case("WakeupPad") {
            if !key.eq_ignore_ascii_case("deviceId") {
                bail!("WakeupPad 配置节不支持键：{key}");
            }
            if wakeup_seen {
                bail!("WakeupPad 配置节存在重复键：{key}");
            }
            wakeup_seen = true;
            wakeup_pad = value.to_string();
        } else if let Some(map) = wifi_values.as_mut() {
            let lower = key.to_ascii_lowercase();
            if map.contains_key(&lower) {
                bail!("无线设备节 [{section}] 存在重复键：{key}");
            }
            map.insert(lower, value.to_string());
        }
    }
    complete_wifi(&section, &mut wifi_values, &mut wifi_devices)?;

    let config = DeviceConfiguration {
        forward_devices,
        wakeup_pad_device_id: wakeup_pad,
        wifi_devices,
    };
    config.validate()?;
    Ok(config)
}

fn parse_ini_bool(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" => Some(true),
        "false" | "0" | "no" => Some(false),
        _ => None,
    }
}

fn is_safe_ini_section_name(value: &str) -> bool {
    is_safe_ini_token(value, true) && !value.contains(']') && !value.contains(':')
}

fn is_safe_ini_token(value: &str, allow_equals: bool) -> bool {
    !value.trim().is_empty()
        && !value.contains('\r')
        && !value.contains('\n')
        && (allow_equals || !value.contains('='))
}

/// Settings snapshot loaded from `<root>/state/tools/adb-forwarder/settings.json` + `.revision`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingsSnapshot {
    pub module_id: String,
    pub revision: u64,
    pub values: Map<String, Value>,
    pub updated_at: String,
}

/// Non-fatal diagnostics describing corrupt/unreadable settings or revision files.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingsDiagnostics {
    pub settings_error: String,
    pub revision_error: String,
}

impl SettingsDiagnostics {
    pub fn combined_error(&self) -> String {
        match (
            self.settings_error.is_empty(),
            self.revision_error.is_empty(),
        ) {
            (true, true) => String::new(),
            (false, true) => self.settings_error.clone(),
            (true, false) => self.revision_error.clone(),
            (false, false) => format!("{}; {}", self.settings_error, self.revision_error),
        }
    }
}

/// Inspects `settings.json` and `settings.revision` without overwriting or throwing.
pub fn inspect_settings(paths: &ToolPaths) -> SettingsDiagnostics {
    let mut diag = SettingsDiagnostics::default();
    if is_reparse_point_or_symlink(&paths.settings_path) {
        diag.settings_error = "settings.json 是符号链接或重解析点，已拒绝读取。".to_string();
    } else if paths.settings_path.exists() {
        match fs::metadata(&paths.settings_path) {
            Ok(meta) if meta.len() > MAX_SETTINGS_BYTES => {
                diag.settings_error = "settings.json 超过 256 KiB 大小限制。".to_string();
            }
            Ok(_) => match fs::read_to_string(&paths.settings_path) {
                Ok(raw) => match serde_json::from_str::<Value>(&raw) {
                    Ok(Value::Object(_)) => {}
                    Ok(_) => {
                        diag.settings_error = "settings.json 根节点必须是 JSON 对象。".to_string();
                    }
                    Err(err) => {
                        diag.settings_error = format!("settings.json 解析失败：{err}");
                    }
                },
                Err(err) => {
                    diag.settings_error = format!("settings.json 读取失败：{err}");
                }
            },
            Err(err) => {
                diag.settings_error = format!("settings.json 元数据读取失败：{err}");
            }
        }
    }

    if is_reparse_point_or_symlink(&paths.revision_path) {
        diag.revision_error = "settings.revision 是符号链接或重解析点，已拒绝读取。".to_string();
    } else if paths.revision_path.exists() {
        match fs::read_to_string(&paths.revision_path) {
            Ok(raw) => {
                if raw.trim().parse::<u64>().ok().filter(|&v| v > 0).is_none() {
                    diag.revision_error = "settings.revision 格式无效，已回退为版本 1。".to_string();
                }
            }
            Err(err) => {
                diag.revision_error = format!("settings.revision 读取失败：{err}");
            }
        }
    }
    diag
}

pub fn read_settings_revision(paths: &ToolPaths) -> u64 {
    if is_reparse_point_or_symlink(&paths.revision_path) {
        return 1;
    }
    fs::read_to_string(&paths.revision_path)
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|&rev| rev > 0)
        .unwrap_or(1)
}

pub fn write_settings_revision(paths: &ToolPaths, revision: u64) -> Result<()> {
    write_atomic_replace(&paths.revision_path, revision.to_string().as_bytes())
}

pub fn load_settings(paths: &ToolPaths) -> SettingsSnapshot {
    let revision = read_settings_revision(paths);
    let mut values = default_settings();
    if !is_reparse_point_or_symlink(&paths.settings_path)
        && fs::metadata(&paths.settings_path)
            .map(|m| m.len() <= MAX_SETTINGS_BYTES)
            .unwrap_or(false)
    {
        if let Ok(raw) = fs::read_to_string(&paths.settings_path) {
            if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&raw) {
                for (k, v) in obj {
                    values.insert(k, v);
                }
            }
        }
    }
    let updated_at = fs::metadata(&paths.settings_path)
        .and_then(|m| m.modified())
        .map(crate::time_util::format_system_time)
        .unwrap_or_else(|_| crate::time_util::now_rfc3339());
    SettingsSnapshot {
        module_id: MODULE_ID.to_string(),
        revision,
        values,
        updated_at,
    }
}

pub fn save_settings(paths: &ToolPaths, revision: u64, values: &Map<String, Value>) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(&Value::Object(values.clone()))?;
    write_atomic_replace(&paths.settings_path, &bytes)?;
    write_settings_revision(paths, revision)
}

pub fn read_adb_path(paths: &ToolPaths) -> String {
    let snapshot = load_settings(paths);
    snapshot
        .values
        .get("adbPath")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("adb")
        .to_string()
}

/// Persisted workflow session state (schemaVersion 2 protected envelope).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersistedWorkflowState {
    pub request: Value,
    pub cleanup: Value,
    pub approval_required: bool,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProtectedStateEnvelope {
    schema_version: u32,
    protection: String,
    payload: String,
}

/// Loads `workflow-state.json` (migrating legacy plaintext format into protected envelope).
pub fn load_workflow_state(
    path: &Path,
    portable_key_override: Option<&[u8; 32]>,
) -> Option<PersistedWorkflowState> {
    if is_reparse_point_or_symlink(path) {
        return None;
    }
    if fs::metadata(path)
        .map(|m| m.len() == 0 || m.len() > MAX_WORKFLOW_STATE_BYTES)
        .unwrap_or(true)
    {
        return None;
    }
    let raw = fs::read_to_string(path).ok()?;
    if let Ok(envelope) = serde_json::from_str::<ProtectedStateEnvelope>(&raw) {
        if envelope.schema_version == WORKFLOW_STATE_SCHEMA && !envelope.payload.is_empty() {
            let protected = base64_decode(&envelope.payload)?;
            let plaintext = match envelope.protection.as_str() {
                WINDOWS_PROTECTION => unprotect_windows_dpapi(&protected).ok()?,
                PORTABLE_PROTECTION => {
                    let key = portable_key_override
                        .copied()
                        .unwrap_or_else(derive_portable_key);
                    unprotect_portable_aes_gcm(&protected, &key).ok()?
                }
                _ => return None,
            };
            return serde_json::from_slice::<PersistedWorkflowState>(&plaintext).ok();
        }
    }
    let legacy = serde_json::from_str::<PersistedWorkflowState>(&raw).ok()?;
    let _ = save_workflow_state(path, &legacy, portable_key_override);
    Some(legacy)
}

/// Saves `workflow-state.json` wrapped in schemaVersion 2 protected envelope.
pub fn save_workflow_state(
    path: &Path,
    state: &PersistedWorkflowState,
    portable_key_override: Option<&[u8; 32]>,
) -> Result<()> {
    let plaintext = serde_json::to_vec(state)?;
    let (protection, protected) = if let Some(key) = portable_key_override {
        (PORTABLE_PROTECTION, protect_portable_aes_gcm(&plaintext, key)?)
    } else if cfg!(windows) {
        (WINDOWS_PROTECTION, protect_windows_dpapi(&plaintext)?)
    } else {
        let key = derive_portable_key();
        (PORTABLE_PROTECTION, protect_portable_aes_gcm(&plaintext, &key)?)
    };
    let envelope = ProtectedStateEnvelope {
        schema_version: WORKFLOW_STATE_SCHEMA,
        protection: protection.to_string(),
        payload: base64_encode(&protected),
    };
    let bytes = serde_json::to_vec_pretty(&envelope)?;
    write_atomic_replace(path, &bytes)
}

pub fn clear_workflow_state(path: &Path) {
    let _ = fs::remove_file(path);
}

/// Derives the portable AES-256-GCM key matching legacy `AdbForwarderWorkflowStateStore.DerivePortableKey`.
/// Reads environment variables only (never reads files from home directory).
pub fn derive_portable_key() -> [u8; 32] {
    let user = std::env::var("USERNAME")
        .or_else(|_| std::env::var("USER"))
        .unwrap_or_default();
    let machine = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_default();
    let profile = std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .unwrap_or_default();
    derive_portable_key_from(&user, &machine, &profile)
}

pub fn derive_portable_key_from(user: &str, machine: &str, profile: &str) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    let identity = format!(
        "{user}\n{machine}\n{profile}\n{}",
        to_hex_upper(WORKFLOW_ENTROPY)
    );
    let digest = Sha256::digest(identity.as_bytes());
    let mut key = [0u8; 32];
    key.copy_from_slice(&digest);
    key
}

/// Wire format matches legacy C#: `nonce[12] || tag[16] || ciphertext`.
pub fn protect_portable_aes_gcm(plaintext: &[u8], key: &[u8; 32]) -> Result<Vec<u8>> {
    let cipher = Aes256Gcm::new_from_slice(key)
        .map_err(|_| anyhow!("AES-256-GCM 密钥初始化失败"))?;
    let mut nonce_bytes = [0u8; 12];
    OsRng.fill_bytes(&mut nonce_bytes);
    let nonce = Nonce::from_slice(&nonce_bytes);
    let mut buffer = plaintext.to_vec();
    let tag = cipher
        .encrypt_in_place_detached(nonce, WORKFLOW_ENTROPY, &mut buffer)
        .map_err(|_| anyhow!("ADB 工作流状态加密失败"))?;
    let mut out = Vec::with_capacity(12 + 16 + buffer.len());
    out.extend_from_slice(&nonce_bytes);
    out.extend_from_slice(tag.as_slice());
    out.extend_from_slice(&buffer);
    Ok(out)
}

pub fn unprotect_portable_aes_gcm(protected: &[u8], key: &[u8; 32]) -> Result<Vec<u8>> {
    if protected.len() < 28 {
        bail!("ADB 工作流状态密文长度无效。");
    }
    let cipher = Aes256Gcm::new_from_slice(key)
        .map_err(|_| anyhow!("AES-256-GCM 密钥初始化失败"))?;
    let nonce = Nonce::from_slice(&protected[..12]);
    let tag = Tag::from_slice(&protected[12..28]);
    let mut buffer = protected[28..].to_vec();
    cipher
        .decrypt_in_place_detached(nonce, WORKFLOW_ENTROPY, &mut buffer, tag)
        .map_err(|_| anyhow!("ADB 工作流状态解密或校验失败。"))?;
    Ok(buffer)
}

#[cfg(windows)]
fn protect_windows_dpapi(plaintext: &[u8]) -> Result<Vec<u8>> {
    windows_dpapi::transform(plaintext, true)
}

#[cfg(windows)]
fn unprotect_windows_dpapi(protected: &[u8]) -> Result<Vec<u8>> {
    windows_dpapi::transform(protected, false)
}

#[cfg(not(windows))]
fn protect_windows_dpapi(_plaintext: &[u8]) -> Result<Vec<u8>> {
    bail!("DPAPI protection is only available on Windows.")
}

#[cfg(not(windows))]
fn unprotect_windows_dpapi(_protected: &[u8]) -> Result<Vec<u8>> {
    bail!("DPAPI protection is only available on Windows.")
}

#[cfg(windows)]
mod windows_dpapi {
    use anyhow::Result;
    use std::ffi::c_void;
    use std::ptr;

    use super::WORKFLOW_ENTROPY;

    const CRYPTPROTECT_UI_FORBIDDEN: u32 = 0x1;

    #[repr(C)]
    struct DataBlob {
        cb_data: u32,
        pb_data: *mut u8,
    }

    #[link(name = "crypt32")]
    unsafe extern "system" {
        fn CryptProtectData(
            data_in: *const DataBlob,
            data_descr: *const u16,
            optional_entropy: *const DataBlob,
            reserved: *mut c_void,
            prompt_struct: *mut c_void,
            flags: u32,
            data_out: *mut DataBlob,
        ) -> i32;

        fn CryptUnprotectData(
            data_in: *const DataBlob,
            data_descr: *mut *mut u16,
            optional_entropy: *const DataBlob,
            reserved: *mut c_void,
            prompt_struct: *mut c_void,
            flags: u32,
            data_out: *mut DataBlob,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LocalFree(mem: *mut c_void) -> *mut c_void;
    }

    pub fn transform(input: &[u8], protect: bool) -> Result<Vec<u8>> {
        let cb_in = u32::try_from(input.len())
            .map_err(|_| anyhow::anyhow!("工作流状态过大，无法使用 DPAPI 处理。"))?;
        let cb_ent = u32::try_from(WORKFLOW_ENTROPY.len())
            .map_err(|_| anyhow::anyhow!("DPAPI entropy 长度无效。"))?;
        let input_blob = DataBlob {
            cb_data: cb_in,
            pb_data: input.as_ptr() as *mut u8,
        };
        let entropy_blob = DataBlob {
            cb_data: cb_ent,
            pb_data: WORKFLOW_ENTROPY.as_ptr() as *mut u8,
        };
        let mut output_blob = DataBlob {
            cb_data: 0,
            pb_data: ptr::null_mut(),
        };
        let mut desc_out: *mut u16 = ptr::null_mut();

        let ok = if protect {
            let desc_utf16: Vec<u16> = "MyPowerTools ADB forwarding workflow state\0"
                .encode_utf16()
                .collect();
            unsafe {
                CryptProtectData(
                    &input_blob,
                    desc_utf16.as_ptr(),
                    &entropy_blob,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    CRYPTPROTECT_UI_FORBIDDEN,
                    &mut output_blob,
                )
            }
        } else {
            unsafe {
                CryptUnprotectData(
                    &input_blob,
                    &mut desc_out,
                    &entropy_blob,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    CRYPTPROTECT_UI_FORBIDDEN,
                    &mut output_blob,
                )
            }
        };

        let result = if ok != 0 {
            if output_blob.cb_data == 0 || output_blob.pb_data.is_null() {
                Ok(Vec::new())
            } else {
                let slice = unsafe {
                    std::slice::from_raw_parts(output_blob.pb_data, output_blob.cb_data as usize)
                };
                Ok(slice.to_vec())
            }
        } else {
            let err = std::io::Error::last_os_error();
            Err(anyhow::anyhow!("DPAPI 操作失败：{err}"))
        };

        if !output_blob.pb_data.is_null() {
            unsafe {
                LocalFree(output_blob.pb_data as *mut c_void);
            }
        }
        if !desc_out.is_null() {
            unsafe {
                LocalFree(desc_out as *mut c_void);
            }
        }
        result
    }
}

/// Summary of a persisted one-shot `mpt-broker` approval request (schemaVersion 2).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrokerApprovalRequestRecord {
    pub schema_version: u32,
    pub token: String,
    pub module_id: String,
    pub action: String,
    pub action_id: String,
    pub created_at: String,
    pub expires_at: String,
    pub scope: String,
    pub reason: String,
    pub rules: Vec<PortProxyRuleSnapshot>,
    pub preconditions: Vec<PortProxyPrecondition>,
    pub pre_state_sha256: String,
    pub digest: String,
    pub request_file: String,
    pub expired: bool,
    #[serde(default)]
    pub broker_path: String,
    #[serde(default)]
    pub broker_sha256: String,
    #[serde(default)]
    pub valid_for_broker: bool,
    #[serde(default)]
    pub validation_error: String,
}

/// Creates a persisted one-shot `mpt-broker` v2 approval request under
/// `<root>/broker-requests/<token>.json` using the default read-only broker resolver.
/// Fails closed if `mpt-broker.exe` is missing, untrusted, or unsupported on the current OS.
pub fn create_broker_request(
    paths: &ToolPaths,
    action: &str,
    action_id: &str,
    rules: &[PortProxyRuleSnapshot],
    current_rules: &[PortProxyRuleSnapshot],
    plan: Option<&AdbPortProxyPlan>,
    reason: &str,
    now_ms: i64,
) -> Result<BrokerApprovalRequestRecord> {
    let broker = InstalledBrokerLaunchResolver
        .resolve()
        .map_err(|e| anyhow!("{e}"))?;
    create_broker_request_for_broker(
        paths,
        &broker,
        action,
        action_id,
        rules,
        current_rules,
        plan,
        reason,
        &[],
        now_ms,
    )
}

/// Creates a persisted one-shot `mpt-broker` v2 approval request bound to `broker`.
/// The JSON written to `<root>/broker-requests/<token>.json` strictly contains only the
/// 10 keys required by `desktop/apps/broker/src/portproxy.rs`; audit/UI details are stored
/// separately in `<root>/state/tools/adb-forwarder/broker-meta/<token>.json`.
#[allow(clippy::too_many_arguments)]
pub fn create_broker_request_for_broker(
    paths: &ToolPaths,
    broker: &BrokerLaunch,
    action: &str,
    action_id: &str,
    rules: &[PortProxyRuleSnapshot],
    current_rules: &[PortProxyRuleSnapshot],
    plan: Option<&AdbPortProxyPlan>,
    reason: &str,
    remaining_removals: &[PortProxyRuleSnapshot],
    now_ms: i64,
) -> Result<BrokerApprovalRequestRecord> {
    let canonical = canonical_action(action).map_err(|e| anyhow!("{e}"))?;
    validate_broker_rules(rules).map_err(|e| anyhow!("{e}"))?;
    broker.validate_identity().map_err(|e| anyhow!("{e}"))?;

    ensure_safe_directory_under_root(&paths.root, &paths.broker_requests_dir)?;
    prune_expired_broker_requests_for_paths(paths, now_ms);

    let preconditions = capture_preconditions(rules, current_rules).map_err(|e| anyhow!("{e}"))?;
    let pre_state_sha256 = hash_preconditions(&preconditions);
    let (token, created_at, expires_at) = new_request_window(now_ms);
    let file_path = paths.broker_requests_dir.join(format!("{token}.json"));
    let content = build_request_payload(
        &token,
        canonical,
        rules,
        &preconditions,
        &pre_state_sha256,
        broker,
        &created_at,
        &expires_at,
    )
    .map_err(|e| anyhow!("{e}"))?;

    write_atomic_no_overwrite(&file_path, content.as_bytes())?;
    let digest = sha256_hex(content.as_bytes());

    let scope = plan.map(AdbPortProxyPlan::scope).unwrap_or_else(|| {
        rules
            .iter()
            .map(PortProxyRuleSnapshot::scope)
            .collect::<Vec<_>>()
            .join(", ")
    });
    let resolved_action_id = if action_id.trim().is_empty() {
        action_id_for(canonical).to_string()
    } else {
        action_id.to_string()
    };
    let meta = BrokerRequestMetadata {
        action_id: resolved_action_id.clone(),
        scope: scope.clone(),
        reason: reason.to_string(),
        expected_change: plan.map(AdbPortProxyPlan::expected_change_json),
        rollback: plan.and_then(|p| serde_json::to_value(&p.rollback).ok()),
        desired_mappings: plan.and_then(|p| serde_json::to_value(&p.desired_mappings).ok()),
        current_rules: plan.and_then(|p| serde_json::to_value(&p.current_rules).ok()),
        warnings: plan.map(|p| p.warnings.clone()).unwrap_or_default(),
        remaining_removals: remaining_removals.to_vec(),
    };
    let _ = write_broker_metadata(paths, &token, &meta);

    Ok(BrokerApprovalRequestRecord {
        schema_version: 2,
        token,
        module_id: MODULE_ID.to_string(),
        action: canonical.to_string(),
        action_id: resolved_action_id,
        created_at,
        expires_at,
        scope,
        reason: reason.to_string(),
        rules: rules.to_vec(),
        preconditions,
        pre_state_sha256,
        digest,
        request_file: file_path.to_string_lossy().to_string(),
        expired: false,
        broker_path: broker.executable_path.to_string_lossy().to_string(),
        broker_sha256: broker.sha256.to_ascii_lowercase(),
        valid_for_broker: true,
        validation_error: String::new(),
    })
}

/// Lists persisted broker approval requests under `<root>/broker-requests/`.
/// Validates each file strictly against `mpt-broker` v2 schema invariants without executing it.
pub fn list_broker_requests(paths: &ToolPaths, now_ms: i64) -> Vec<BrokerApprovalRequestRecord> {
    if !paths.broker_requests_dir.exists() {
        return Vec::new();
    }
    if has_reparse_point_below_root(&paths.root, &paths.broker_requests_dir) {
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(&paths.broker_requests_dir) else {
        return Vec::new();
    };
    let mut records = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        if is_reparse_point_or_symlink(&path) {
            continue;
        }
        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        if !is_valid_hex_token(stem) {
            continue;
        }
        let Ok(bytes) = read_bounded_request_file(&path) else {
            continue;
        };
        let digest = sha256_hex(&bytes);
        let meta = read_broker_metadata(paths, stem);

        match validate_broker_request_bytes(&bytes, stem, now_ms, false) {
            Ok(env) => {
                let expired = env.expires_ms <= now_ms;
                let default_scope = env
                    .rules
                    .iter()
                    .map(PortProxyRuleSnapshot::scope)
                    .collect::<Vec<_>>()
                    .join(", ");
                let (action_id, scope, reason) = match meta {
                    Some(m) => (
                        if m.action_id.is_empty() {
                            action_id_for(&env.action).to_string()
                        } else {
                            m.action_id
                        },
                        if m.scope.is_empty() {
                            default_scope
                        } else {
                            m.scope
                        },
                        m.reason,
                    ),
                    None => (
                        action_id_for(&env.action).to_string(),
                        default_scope,
                        String::new(),
                    ),
                };
                records.push(BrokerApprovalRequestRecord {
                    schema_version: env.schema_version,
                    token: env.token,
                    module_id: env.module_id,
                    action: env.action,
                    action_id,
                    created_at: env.created_at,
                    expires_at: env.expires_at,
                    scope,
                    reason,
                    rules: env.rules,
                    preconditions: env.preconditions,
                    pre_state_sha256: env.pre_state_sha256,
                    digest,
                    request_file: path.to_string_lossy().to_string(),
                    expired,
                    broker_path: env.broker_path.to_string_lossy().to_string(),
                    broker_sha256: env.broker_sha256,
                    valid_for_broker: true,
                    validation_error: String::new(),
                });
            }
            Err(validation_err) => {
                // Only surface invalid entries that actually belong to this module so users
                // can inspect and cancel malformed/legacy requests instead of silently losing them.
                let Ok(val) = serde_json::from_slice::<Value>(&bytes) else {
                    continue;
                };
                if val.get("moduleId").and_then(Value::as_str) != Some(MODULE_ID) {
                    continue;
                }
                let expires_at = val
                    .get("expiresAt")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let expired = parse_rfc3339_ms(&expires_at)
                    .map(|ts| ts <= now_ms)
                    .unwrap_or(true);
                let action = val
                    .get("action")
                    .and_then(Value::as_str)
                    .unwrap_or("Ensure")
                    .to_string();
                let rules: Vec<PortProxyRuleSnapshot> = val
                    .get("rules")
                    .cloned()
                    .and_then(|v| serde_json::from_value(v).ok())
                    .unwrap_or_default();
                let preconditions: Vec<PortProxyPrecondition> = val
                    .get("preconditions")
                    .cloned()
                    .and_then(|v| serde_json::from_value(v).ok())
                    .unwrap_or_default();
                records.push(BrokerApprovalRequestRecord {
                    schema_version: val.get("schemaVersion").and_then(Value::as_u64).unwrap_or(0)
                        as u32,
                    token: stem.to_ascii_lowercase(),
                    module_id: MODULE_ID.to_string(),
                    action_id: meta
                        .as_ref()
                        .map(|m| m.action_id.clone())
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| action_id_for(&action).to_string()),
                    action,
                    created_at: val
                        .get("createdAt")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    expires_at,
                    scope: meta
                        .as_ref()
                        .map(|m| m.scope.clone())
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| {
                            val.get("scope")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string()
                        }),
                    reason: meta
                        .as_ref()
                        .map(|m| m.reason.clone())
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| {
                            val.get("reason")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string()
                        }),
                    rules,
                    preconditions,
                    pre_state_sha256: val
                        .get("preStateSha256")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    digest,
                    request_file: path.to_string_lossy().to_string(),
                    expired,
                    broker_path: val
                        .get("broker")
                        .and_then(|b| b.get("path"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    broker_sha256: val
                        .get("broker")
                        .and_then(|b| b.get("sha256"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    valid_for_broker: false,
                    validation_error: validation_err,
                });
            }
        }
    }
    records.sort_by(|a, b| b.created_at.cmp(&a.created_at));
    records
}

/// Deletes a pending broker request (and its sidecar metadata) identified by its 32-char hex token.
pub fn cancel_broker_request(paths: &ToolPaths, token: &str) -> Result<bool> {
    if !is_valid_hex_token(token) {
        bail!("无效的审批令牌格式。");
    }
    if !paths.broker_requests_dir.exists() {
        return Ok(false);
    }
    if has_reparse_point_below_root(&paths.root, &paths.broker_requests_dir) {
        bail!("管理员审批目录包含重解析点，操作已安全拒绝。");
    }
    let path = paths
        .broker_requests_dir
        .join(format!("{}.json", token.to_ascii_lowercase()));
    if is_reparse_point_or_symlink(&path) {
        bail!("管理员审批文件是符号链接或重解析点，已拒绝删除。");
    }
    let removed = remove_request_and_meta(paths, token)?;
    Ok(removed)
}

/// Verifies a broker request file digest in constant time without executing it.
/// Rejects symlinks/reparse points, empty/oversized (`> 64 KiB`) files, and malformed digests.
pub fn verify_broker_request_digest(path: &Path, expected_digest: &str) -> Result<bool> {
    if !is_hex(expected_digest, 64) {
        return Ok(false);
    }
    if is_reparse_point_or_symlink(path) {
        bail!("管理员审批文件是符号链接或重解析点，已拒绝校验。");
    }
    let raw = read_bounded_request_file(path)?;
    let actual = sha256_hex(&raw);
    Ok(fixed_hex_eq(&actual, expected_digest))
}

/// Prunes expired broker requests and any orphaned/stale sidecar metadata files.
pub fn prune_expired_broker_requests_for_paths(paths: &ToolPaths, now_ms: i64) {
    prune_expired_broker_requests(&paths.broker_requests_dir, now_ms);
    prune_stale_broker_metadata(paths, now_ms);
}

pub fn prune_expired_broker_requests(dir: &Path, now_ms: i64) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let cutoff_ms = now_ms - BROKER_REQUEST_PRUNE_AGE_MS;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        if is_reparse_point_or_symlink(&path) {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        let Ok(modified) = meta.modified() else {
            continue;
        };
        if crate::time_util::system_time_to_unix_ms(modified) < cutoff_ms {
            let _ = fs::remove_file(&path);
        }
    }
}

pub fn is_valid_hex_token(token: &str) -> bool {
    token.len() == 32 && token.bytes().all(|b| b.is_ascii_hexdigit())
}

pub fn random_hex_token_16bytes() -> String {
    let mut bytes = [0u8; 16];
    OsRng.fill_bytes(&mut bytes);
    to_hex_lower(&bytes)
}

pub fn ensure_safe_directory_under_root(root: &Path, dir: &Path) -> Result<()> {
    fs::create_dir_all(dir)?;
    if has_reparse_point_below_root(root, dir) {
        bail!("管理员审批目录包含重解析点，写操作已安全禁用。");
    }
    Ok(())
}

/// Checks symlink / Windows reparse point strictly for components strictly inside `root`.
/// Ancestors above `root` (such as `/var -> /private/var` on macOS temp dirs) are ignored.
pub fn has_reparse_point_below_root(root: &Path, target: &Path) -> bool {
    let Ok(rel) = target.strip_prefix(root) else {
        return is_reparse_point_or_symlink(target);
    };
    let mut current = root.to_path_buf();
    for component in rel.components() {
        current.push(component);
        if current.exists() || fs::symlink_metadata(&current).is_ok() {
            if is_reparse_point_or_symlink(&current) {
                return true;
            }
        }
    }
    false
}

pub fn is_reparse_point_or_symlink(path: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    false
}

pub fn write_atomic_replace(path: &Path, content: &[u8]) -> Result<()> {
    if is_reparse_point_or_symlink(path) {
        bail!("目标文件是符号链接或重解析点，已拒绝覆盖写入：{}", path.display());
    }
    let parent = path
        .parent()
        .ok_or_else(|| anyhow!("路径缺少父目录：{}", path.display()))?;
    fs::create_dir_all(parent)?;
    if is_reparse_point_or_symlink(parent) {
        bail!("目标父目录是符号链接或重解析点，已拒绝写入：{}", parent.display());
    }
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");
    let nonce = random_hex_token_16bytes();
    let temp_path = parent.join(format!(".{file_name}.{nonce}.tmp"));
    let write_res = (|| -> Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)?;
        file.write_all(content)?;
        file.flush()?;
        file.sync_all()?;
        drop(file);
        replace_file(&temp_path, path)?;
        Ok(())
    })();
    if write_res.is_err() {
        let _ = fs::remove_file(&temp_path);
    }
    write_res
}

fn write_atomic_no_overwrite(path: &Path, content: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow!("路径缺少父目录：{}", path.display()))?;
    fs::create_dir_all(parent)?;
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("request.json");
    let nonce = random_hex_token_16bytes();
    let temp_path = parent.join(format!(".{file_name}.{nonce}.tmp"));
    let write_res = (|| -> Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)
            .with_context(|| format!("创建临时文件失败：{}", temp_path.display()))?;
        file.write_all(content)?;
        file.flush()?;
        file.sync_all()?;
        drop(file);
        // Atomic no-overwrite: hard_link fails cleanly if target already exists.
        fs::hard_link(&temp_path, path)?;
        let _ = fs::remove_file(&temp_path);
        Ok(())
    })();
    if write_res.is_err() {
        let _ = fs::remove_file(&temp_path);
    }
    write_res
}

#[cfg(not(windows))]
fn replace_file(src: &Path, dst: &Path) -> Result<()> {
    fs::rename(src, dst)?;
    Ok(())
}

#[cfg(windows)]
fn replace_file(src: &Path, dst: &Path) -> Result<()> {
    // On Windows std::fs::rename overwrites the target using MoveFileExW(MOVEFILE_REPLACE_EXISTING)
    // in modern Rust stdlib; still handle fallback cleanly if needed.
    match fs::rename(src, dst) {
        Ok(()) => Ok(()),
        Err(first_err) => {
            if dst.exists() {
                fs::remove_file(dst).map_err(|_| first_err)?;
                fs::rename(src, dst)?;
                Ok(())
            } else {
                Err(first_err.into())
            }
        }
    }
}

fn starts_with_ignore_ascii_case(haystack: &str, prefix: &str) -> bool {
    haystack.len() >= prefix.len()
        && haystack.is_char_boundary(prefix.len())
        && haystack[..prefix.len()].eq_ignore_ascii_case(prefix)
}

/// Convenience helper returning a path relative-display safe representation.
pub fn safe_data_dir_label(path: &Path) -> String {
    if path.as_os_str().is_empty() {
        String::new()
    } else {
        "<module-data-dir>".to_string()
    }
}
