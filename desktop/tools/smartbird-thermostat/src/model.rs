//! Data layout, settings models, telemetry records, and strict validation rules.

use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use url::Url;

use crate::common::{
    CANONICAL_BASE_URL, CANONICAL_SCHEDULED_TASK_NAME, DEFAULT_ADB_PATH,
    DEFAULT_ENERGY_SERVER_URL, DEFAULT_ENERGY_STATUS_PATH, DEFAULT_EVENTS_PATH,
    DEFAULT_STATUS_PATH, MODULE_ID,
};

pub const AMAP_SECRET_NAME: &str = "amap-key";
pub const SMTP_SECRET_NAME: &str = "smtp-password";

/// Storage paths derived strictly from `root = MPT_DATA_ROOT`.
#[derive(Debug, Clone)]
pub struct Layout {
    pub root: PathBuf,
    pub data_dir: PathBuf,
    pub cache_dir: PathBuf,
    pub log_dir: PathBuf,
    pub facade_settings_path: PathBuf,
    pub secrets_path: PathBuf,
    pub runtime_dir: PathBuf,
    pub runtime_settings_path: PathBuf,
    pub notification_config_path: PathBuf,
}

impl Layout {
    pub fn from_root(root: &Path) -> Self {
        let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        let data_dir = root.join("state").join(MODULE_ID).join("data");
        let cache_dir = root.join("state").join(MODULE_ID).join("cache");
        let log_dir = root.join("logs").join(MODULE_ID);
        let runtime_dir = root.join("SmartBird");
        Self {
            facade_settings_path: data_dir.join("smartbird-settings.json"),
            secrets_path: data_dir.join("secrets.json"),
            runtime_settings_path: runtime_dir.join("settings.json"),
            notification_config_path: runtime_dir.join("notification_config.json"),
            root,
            data_dir,
            cache_dir,
            log_dir,
            runtime_dir,
        }
    }

    pub fn ensure_module_dirs(&self) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.data_dir)?;
        std::fs::create_dir_all(&self.cache_dir)?;
        std::fs::create_dir_all(&self.log_dir)?;
        Ok(())
    }

    /// Resolves the original service log path without touching home directories unless
    /// running from an installed MyPowerTools user data root.
    pub fn resolve_service_log_path(&self, configured: &str) -> PathBuf {
        if !configured.trim().is_empty() {
            let expanded = expand_env_vars(configured.trim());
            return PathBuf::from(expanded);
        }

        let local_candidates = [
            self.log_dir.join("smartbird_thermostat_service.log"),
            self.runtime_dir
                .join("logs")
                .join("smartbird_thermostat_service.log"),
        ];
        if let Some(found) = local_candidates.iter().find(|p| p.is_file()) {
            return found.clone();
        }

        if is_installed_user_data_dir(&self.data_dir)
            && let Ok(profile) = std::env::var("USERPROFILE")
            && !profile.trim().is_empty()
        {
            return PathBuf::from(profile)
                .join("repo")
                .join("androidtools")
                .join("logs")
                .join("smartbird_thermostat_service.log");
        }

        local_candidates[0].clone()
    }
}

/// Checks whether `data_dir` resides under `%LOCALAPPDATA%\MyPowerTools\`.
pub fn is_installed_user_data_dir(data_dir: &Path) -> bool {
    let Ok(local_app_data) = std::env::var("LOCALAPPDATA") else {
        return false;
    };
    if local_app_data.trim().is_empty() {
        return false;
    }
    let expected_root = PathBuf::from(local_app_data).join("MyPowerTools");
    let expected_norm = normalize_path_for_compare(&expected_root);
    let data_norm = normalize_path_for_compare(data_dir);
    let prefix = if expected_norm.ends_with('/') {
        expected_norm
    } else {
        format!("{expected_norm}/")
    };
    data_norm.starts_with(&prefix)
}

fn normalize_path_for_compare(path: &Path) -> String {
    let s = path.to_string_lossy().replace('\\', "/");
    if cfg!(windows) {
        s.to_ascii_lowercase()
    } else {
        s
    }
}

pub fn expand_env_vars(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        if let Some(end) = after.find('%') {
            let name = &after[..end];
            if !name.is_empty()
                && let Ok(val) = std::env::var(name)
            {
                out.push_str(&val);
            } else {
                out.push('%');
                out.push_str(name);
                out.push('%');
            }
            rest = &after[end + 1..];
        } else {
            out.push_str(&rest[start..]);
            rest = "";
        }
    }
    out.push_str(rest);
    out
}

/// Facade policy settings matching `SmartBirdThermostatModule.SmartBirdSettings`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct FacadeSettings {
    #[serde(default = "default_base_url")]
    pub base_url: String,
    #[serde(default = "default_status_path")]
    pub status_path: String,
    #[serde(default = "default_events_path")]
    pub events_path: String,
    #[serde(default)]
    pub service_log_path: String,
    #[serde(default = "default_task_name")]
    pub scheduled_task_name: String,
    #[serde(default = "default_energy_url")]
    pub energy_server_base_url: String,
    #[serde(default = "default_energy_status_path")]
    pub energy_status_path: String,
    #[serde(default = "default_adb_path")]
    pub adb_path: String,
    #[serde(default = "default_target_temp")]
    pub target_temperature_c: f64,
    #[serde(default = "default_poll_interval")]
    pub poll_interval_seconds: i32,
    #[serde(default = "default_event_limit")]
    pub event_limit: i32,
    #[serde(default = "default_true")]
    pub notify_on_alarm: bool,
    #[serde(default = "Utc::now")]
    pub updated_at: DateTime<Utc>,
}

impl Default for FacadeSettings {
    fn default() -> Self {
        Self {
            base_url: default_base_url(),
            status_path: default_status_path(),
            events_path: default_events_path(),
            service_log_path: String::new(),
            scheduled_task_name: default_task_name(),
            energy_server_base_url: default_energy_url(),
            energy_status_path: default_energy_status_path(),
            adb_path: default_adb_path(),
            target_temperature_c: default_target_temp(),
            poll_interval_seconds: default_poll_interval(),
            event_limit: default_event_limit(),
            notify_on_alarm: true,
            updated_at: Utc::now(),
        }
    }
}

impl FacadeSettings {
    /// Applies a JSON patch and normalizes canonical read-only values and bounds.
    pub fn apply_patch(&self, patch: &Value) -> Self {
        let obj = patch.as_object();
        let mut next = self.clone();
        if let Some(o) = obj {
            if let Some(v) = read_str(o, "statusPath") {
                next.status_path = v;
            }
            if let Some(v) = read_str(o, "eventsPath") {
                next.events_path = v;
            }
            if let Some(v) = read_str(o, "serviceLogPath") {
                next.service_log_path = v;
            }
            if let Some(v) = read_str(o, "energyServerBaseUrl") {
                next.energy_server_base_url = v;
            }
            if let Some(v) = read_str(o, "energyStatusPath") {
                next.energy_status_path = v;
            }
            if let Some(v) = read_str(o, "adbPath") {
                next.adb_path = v;
            }
            if let Some(v) = read_f64(o, "targetTemperatureC") {
                next.target_temperature_c = v;
            }
            if let Some(v) = read_i32(o, "pollIntervalSeconds") {
                next.poll_interval_seconds = v;
            }
            if let Some(v) = read_i32(o, "eventLimit") {
                next.event_limit = v;
            }
            if let Some(v) = read_bool(o, "notifyOnAlarm") {
                next.notify_on_alarm = v;
            }
        }
        next.normalize()
    }

    pub fn normalize(mut self) -> Self {
        self.base_url = CANONICAL_BASE_URL.to_string();
        self.scheduled_task_name = CANONICAL_SCHEDULED_TASK_NAME.to_string();
        self.status_path = normalize_path(&self.status_path, DEFAULT_STATUS_PATH);
        self.events_path = normalize_path(&self.events_path, DEFAULT_EVENTS_PATH);
        self.energy_status_path =
            normalize_path(&self.energy_status_path, DEFAULT_ENERGY_STATUS_PATH);
        self.energy_server_base_url =
            normalize_loopback_http_url(&self.energy_server_base_url, DEFAULT_ENERGY_SERVER_URL);
        if self.adb_path.trim().is_empty() {
            self.adb_path = DEFAULT_ADB_PATH.to_string();
        }
        if !self.target_temperature_c.is_finite()
            || !(0.0..=120.0).contains(&self.target_temperature_c)
        {
            self.target_temperature_c = default_target_temp();
        }
        if !(5..=3600).contains(&self.poll_interval_seconds) {
            self.poll_interval_seconds = default_poll_interval();
        }
        if !(1..=500).contains(&self.event_limit) {
            self.event_limit = default_event_limit();
        }
        self
    }

    pub fn to_json(&self) -> Value {
        serde_json::to_value(self).unwrap_or_else(|_| json!({}))
    }
}

/// Validates a facade settings patch using exact legacy rules.
pub fn validate_facade_patch(patch: &Value) -> Vec<String> {
    let mut messages = Vec::new();
    let Some(obj) = patch.as_object() else {
        if !patch.is_null() {
            messages.push("Settings patch must be a JSON object.".to_string());
        }
        return messages;
    };

    validate_canonical_string(obj, "baseUrl", CANONICAL_BASE_URL, &mut messages);
    validate_canonical_string(
        obj,
        "scheduledTaskName",
        CANONICAL_SCHEDULED_TASK_NAME,
        &mut messages,
    );

    if let Some(node) = obj.get("energyServerBaseUrl")
        && !node.is_null()
    {
        match node.as_str() {
            Some(s) => {
                if parse_loopback_http_url(s).is_none() {
                    messages.push(
                        "energyServerBaseUrl must be a loopback HTTP URL without credentials."
                            .to_string(),
                    );
                }
            }
            None => messages.push("energyServerBaseUrl must be a string.".to_string()),
        }
    }

    for key in ["statusPath", "eventsPath", "energyStatusPath"] {
        if let Some(node) = obj.get(key)
            && !node.is_null()
        {
            match node.as_str() {
                Some(path) => {
                    if !path.starts_with('/') {
                        messages.push(format!("{key} must start with '/'."));
                    }
                }
                None => messages.push(format!("{key} must be a string.")),
            }
        }
    }

    if let Some(node) = obj.get("targetTemperatureC")
        && !node.is_null()
    {
        match node.as_f64() {
            Some(target) if target.is_finite() && (0.0..=120.0).contains(&target) => {}
            Some(_) => messages.push("targetTemperatureC must be between 0 and 120.".to_string()),
            None => messages.push("targetTemperatureC must be a number.".to_string()),
        }
    }

    if let Some(node) = obj.get("pollIntervalSeconds")
        && !node.is_null()
    {
        match read_i32(obj, "pollIntervalSeconds") {
            Some(interval) if (5..=3600).contains(&interval) => {}
            Some(_) => messages.push("pollIntervalSeconds must be between 5 and 3600.".to_string()),
            None => messages.push("pollIntervalSeconds must be an integer.".to_string()),
        }
    }

    if let Some(node) = obj.get("eventLimit")
        && !node.is_null()
    {
        match read_i32(obj, "eventLimit") {
            Some(limit) if (1..=500).contains(&limit) => {}
            Some(_) => messages.push("eventLimit must be between 1 and 500.".to_string()),
            None => messages.push("eventLimit must be an integer.".to_string()),
        }
    }

    messages
}

fn validate_canonical_string(
    obj: &Map<String, Value>,
    key: &str,
    expected: &str,
    messages: &mut Vec<String>,
) {
    let Some(node) = obj.get(key) else {
        return;
    };
    if node.as_str() != Some(expected) {
        messages.push(format!("{key} is fixed and must equal '{expected}'."));
    }
}

/// Returns the JSON schema document matching `SmartBirdThermostatModule.GetSettingsSchemaAsync`.
pub fn settings_schema_json() -> Value {
    json!({
        "type": "object",
        "properties": {
            "baseUrl": {
                "type": "string",
                "const": CANONICAL_BASE_URL,
                "default": CANONICAL_BASE_URL,
                "readOnly": true
            },
            "statusPath": { "type": "string", "default": DEFAULT_STATUS_PATH },
            "eventsPath": { "type": "string", "default": DEFAULT_EVENTS_PATH },
            "serviceLogPath": { "type": "string", "default": "" },
            "scheduledTaskName": {
                "type": "string",
                "const": CANONICAL_SCHEDULED_TASK_NAME,
                "default": CANONICAL_SCHEDULED_TASK_NAME,
                "readOnly": true
            },
            "energyServerBaseUrl": { "type": "string", "default": DEFAULT_ENERGY_SERVER_URL },
            "energyStatusPath": { "type": "string", "default": DEFAULT_ENERGY_STATUS_PATH },
            "adbPath": { "type": "string", "default": DEFAULT_ADB_PATH },
            "targetTemperatureC": { "type": "number", "minimum": 0, "maximum": 120, "default": 45 },
            "pollIntervalSeconds": { "type": "integer", "minimum": 5, "maximum": 3600, "default": 30 },
            "eventLimit": { "type": "integer", "minimum": 1, "maximum": 500, "default": 25 },
            "notifyOnAlarm": { "type": "boolean", "default": true }
        }
    })
}

/// Runtime environment settings matching `SmartBirdThermostatSettings` (`SmartBird/settings.json`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct RuntimeSettings {
    pub service_host: String,
    pub service_port: i32,
    pub smart_bird_host: String,
    pub smart_bird_port: i32,
    pub adb_serials: String,
    pub loop_sec: f64,
    pub min_on_sec: f64,
    pub min_off_sec: f64,
    pub margin_c: f64,
    pub condensation_guard_c: f64,
    pub min_surface_c: f64,
    pub on_surface_c: f64,
    pub hysteresis_c: f64,
    pub default_ambient_c: f64,
    pub default_rh: f64,
    pub amap_city: String,
    pub amap_timeout_sec: f64,
    pub weather_refresh_sec: f64,
    pub energy_server_enabled: bool,
    pub energy_server_url: String,
    pub energy_backend: String,
    pub usb_meter_selector_mode: String,
    pub usb_meter_selector: String,
    pub energy_allow_unsafe_control: bool,
    pub notifications_enabled: bool,
    pub smtp_host: String,
    pub smtp_port: i32,
    pub smtp_ssl: bool,
    pub smtp_start_tls: bool,
    pub smtp_username: String,
    pub smtp_sender: String,
    pub smtp_recipients: String,
    pub notification_monitor_sec: f64,
    pub notification_cooldown_sec: f64,
    pub notification_send_recovery: bool,
    pub notification_expected_min_devices: i32,
}

impl Default for RuntimeSettings {
    fn default() -> Self {
        Self {
            service_host: "127.0.0.1".to_string(),
            service_port: 19002,
            smart_bird_host: "0.0.0.0".to_string(),
            smart_bird_port: 19001,
            adb_serials: String::new(),
            loop_sec: 10.0,
            min_on_sec: 60.0,
            min_off_sec: 60.0,
            margin_c: 5.0,
            condensation_guard_c: 3.0,
            min_surface_c: 30.0,
            on_surface_c: 35.0,
            hysteresis_c: 4.0,
            default_ambient_c: 28.0,
            default_rh: 95.0,
            amap_city: "310112".to_string(),
            amap_timeout_sec: 3.0,
            weather_refresh_sec: 300.0,
            energy_server_enabled: false,
            energy_server_url: DEFAULT_ENERGY_SERVER_URL.to_string(),
            energy_backend: "hid".to_string(),
            usb_meter_selector_mode: "auto".to_string(),
            usb_meter_selector: String::new(),
            energy_allow_unsafe_control: false,
            notifications_enabled: false,
            smtp_host: "smtp.163.com".to_string(),
            smtp_port: 465,
            smtp_ssl: true,
            smtp_start_tls: false,
            smtp_username: String::new(),
            smtp_sender: String::new(),
            smtp_recipients: String::new(),
            notification_monitor_sec: 30.0,
            notification_cooldown_sec: 1800.0,
            notification_send_recovery: true,
            notification_expected_min_devices: 0,
        }
    }
}

impl RuntimeSettings {
    pub fn dashboard_base_url(&self) -> String {
        let host = if self.service_host == "0.0.0.0" {
            "127.0.0.1"
        } else {
            self.service_host.as_str()
        };
        format!("http://{host}:{}/", self.service_port)
    }

    pub fn to_notification_config_json(&self) -> Value {
        let recipients: Vec<String> = self
            .smtp_recipients
            .split([',', ';', '\r', '\n'])
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .collect();
        json!({
            "enabled": self.notifications_enabled,
            "smtp_host": self.smtp_host,
            "smtp_port": self.smtp_port,
            "smtp_ssl": self.smtp_ssl,
            "smtp_starttls": self.smtp_start_tls,
            "username": self.smtp_username,
            "password": "",
            "sender": self.smtp_sender,
            "recipients": recipients,
            "monitor_interval_sec": self.notification_monitor_sec,
            "cooldown_sec": self.notification_cooldown_sec,
            "send_recovery": self.notification_send_recovery,
            "expected_min_devices": self.notification_expected_min_devices
        })
    }
}

/// Validates runtime settings identically to `SmartBirdThermostatSettingsService.Validate`.
pub fn validate_runtime_settings(settings: &RuntimeSettings) -> Result<(), String> {
    let numeric_values = [
        settings.loop_sec,
        settings.min_on_sec,
        settings.min_off_sec,
        settings.margin_c,
        settings.condensation_guard_c,
        settings.min_surface_c,
        settings.on_surface_c,
        settings.hysteresis_c,
        settings.default_ambient_c,
        settings.default_rh,
        settings.amap_timeout_sec,
        settings.weather_refresh_sec,
        settings.notification_monitor_sec,
        settings.notification_cooldown_sec,
    ];
    if numeric_values.iter().any(|v| !v.is_finite()) {
        return Err("温控、天气与通知参数必须是有限数字。".to_string());
    }
    if settings.amap_timeout_sec <= 0.0
        || settings.weather_refresh_sec <= 0.0
        || settings.notification_monitor_sec <= 0.0
        || settings.notification_cooldown_sec < 0.0
        || settings.notification_expected_min_devices < 0
    {
        return Err(
            "天气超时、刷新和通知检查周期必须大于零；通知冷却时间和期望设备数必须大于或等于零。"
                .to_string(),
        );
    }
    if !(1..=65535).contains(&settings.service_port)
        || !(1..=65535).contains(&settings.smart_bird_port)
        || !(1..=65535).contains(&settings.smtp_port)
    {
        return Err("端口必须位于 1 到 65535。".to_string());
    }
    if settings.service_host.trim().is_empty() || settings.smart_bird_host.trim().is_empty() {
        return Err("服务地址和 SmartBird TCP 地址不能为空。".to_string());
    }
    if !matches!(settings.service_host.as_str(), "127.0.0.1" | "0.0.0.0") {
        return Err(
            "控制台监听地址只允许 127.0.0.1 或 0.0.0.0；控制台始终通过本机回环地址连接。"
                .to_string(),
        );
    }
    if settings.loop_sec <= 0.0
        || settings.min_on_sec < 0.0
        || settings.min_off_sec < 0.0
        || settings.condensation_guard_c < 0.0
        || settings.hysteresis_c < 0.0
        || !(0.0..=100.0).contains(&settings.default_rh)
    {
        return Err("温控周期、最短运行时间、滞回和湿度参数无效。".to_string());
    }

    let Ok(energy_uri) = Url::parse(&settings.energy_server_url) else {
        return Err("Energy Server URL 必须是有效的 HTTP 或 HTTPS 地址。".to_string());
    };
    if !matches!(energy_uri.scheme(), "http" | "https") {
        return Err("Energy Server URL 必须是有效的 HTTP 或 HTTPS 地址。".to_string());
    }
    if settings.energy_server_enabled
        && (energy_uri.scheme() != "http"
            || energy_uri.host_str() != Some("127.0.0.1")
            || !energy_uri.username().is_empty()
            || energy_uri.password().is_some()
            || energy_uri.query().is_some()
            || energy_uri.fragment().is_some()
            || energy_uri.path() != "/")
    {
        return Err(
            "启用本机 Energy Server 任务时，URL 必须是 http://127.0.0.1:<port>/ 形式。".to_string(),
        );
    }
    if !matches!(settings.energy_backend.as_str(), "hid" | "uia") {
        return Err("Energy Server 后端必须是 hid 或 uia。".to_string());
    }
    if !matches!(
        settings.usb_meter_selector_mode.as_str(),
        "auto" | "serial" | "path" | "title"
    ) {
        return Err("USB Meter 选择方式无效。".to_string());
    }
    Ok(())
}

/// Checks non-finite values in raw JSON settings before deserialization.
pub fn check_raw_runtime_settings_json(raw: &Value) -> Result<(), String> {
    if let Some(obj) = raw.as_object() {
        for key in [
            "loopSec",
            "minOnSec",
            "minOffSec",
            "marginC",
            "condensationGuardC",
            "minSurfaceC",
            "onSurfaceC",
            "hysteresisC",
            "defaultAmbientC",
            "defaultRh",
            "amapTimeoutSec",
            "weatherRefreshSec",
            "notificationMonitorSec",
            "notificationCooldownSec",
        ] {
            if let Some(v) = obj.get(key) {
                match v {
                    Value::Number(n) if n.as_f64().is_some_and(f64::is_finite) => {}
                    Value::Null => {}
                    _ => return Err("温控、天气与通知参数必须是有限数字。".to_string()),
                }
            }
        }
    }
    Ok(())
}

/// One recorded telemetry sample collected from a real SmartBird status response.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TelemetryPoint {
    pub timestamp: DateTime<Utc>,
    pub surface_c: Option<f64>,
    pub dew_point_c: Option<f64>,
    pub off_threshold_c: Option<f64>,
    pub on_threshold_c: Option<f64>,
    pub cooling_enabled: Option<bool>,
    pub client_count: i32,
    pub mode: String,
    pub energy_online: Option<bool>,
    pub ambient_c: Option<f64>,
    pub humidity_rh: Option<f64>,
}

/// Structured live status summary derived from `/api/status` and `/api/energy/status`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ParsedStatus {
    pub mode: String,
    pub enabled: Option<bool>,
    pub cooling_enabled: Option<bool>,
    pub surface_c: Option<f64>,
    pub dew_point_c: Option<f64>,
    pub off_threshold_c: Option<f64>,
    pub on_threshold_c: Option<f64>,
    pub ambient_c: Option<f64>,
    pub humidity_rh: Option<f64>,
    pub client_count: i32,
    pub uptime_sec: Option<f64>,
}

impl ParsedStatus {
    pub fn from_status_json(status: &Value) -> Option<Self> {
        let obj = status.as_object()?;
        let decision = obj.get("last_decision").and_then(Value::as_object);
        let switch = obj.get("switch").and_then(Value::as_object);
        let service = obj.get("service").and_then(Value::as_object);
        let weather = obj.get("weather").and_then(Value::as_object);

        let mode = read_str(obj, "mode").unwrap_or_else(|| "unknown".to_string());
        let last_key = read_i32(obj, "last_key")
            .or_else(|| switch.and_then(|s| read_i32(s, "reported_key")))
            .or_else(|| switch.and_then(|s| read_i32(s, "desired_key")));
        let cooling_enabled = match last_key {
            Some(1) => Some(true),
            Some(0) => Some(false),
            _ => None,
        };
        let surface_c = decision.and_then(|d| read_f64(d, "surface_c"));
        let dew_point_c = decision.and_then(|d| read_f64(d, "dew_point_c"));
        let off_threshold_c = decision.and_then(|d| read_f64(d, "off_threshold_c"));
        let on_threshold_c = decision.and_then(|d| read_f64(d, "on_threshold_c"));
        let ambient_c = decision
            .and_then(|d| read_f64(d, "ambient_c"))
            .or_else(|| weather.and_then(|w| read_f64(w, "temperature_c")));
        let humidity_rh = decision
            .and_then(|d| read_f64(d, "rh"))
            .or_else(|| decision.and_then(|d| read_f64(d, "humidity")))
            .or_else(|| weather.and_then(|w| read_f64(w, "humidity")));
        let client_count = switch
            .and_then(|s| read_i32(s, "client_count"))
            .unwrap_or(0);
        let uptime_sec = service.and_then(|s| read_f64(s, "uptime_sec"));
        let enabled = read_bool(obj, "enabled");

        Some(Self {
            mode,
            enabled,
            cooling_enabled,
            surface_c,
            dew_point_c,
            off_threshold_c,
            on_threshold_c,
            ambient_c,
            humidity_rh,
            client_count,
            uptime_sec,
        })
    }

    pub fn to_point(&self, timestamp: DateTime<Utc>, energy_online: Option<bool>) -> TelemetryPoint {
        TelemetryPoint {
            timestamp,
            surface_c: self.surface_c,
            dew_point_c: self.dew_point_c,
            off_threshold_c: self.off_threshold_c,
            on_threshold_c: self.on_threshold_c,
            cooling_enabled: self.cooling_enabled,
            client_count: self.client_count,
            mode: self.mode.clone(),
            energy_online,
            ambient_c: self.ambient_c,
            humidity_rh: self.humidity_rh,
        }
    }
}

/// Builds a URI by joining `base_url` and `path`, matching `BuildUri` in C#.
pub fn build_uri(base_url: &str, path: &str) -> anyhow::Result<Url> {
    let normalized_base = format!("{}/", base_url.trim().trim_end_matches('/'));
    let base = Url::parse(&normalized_base)?;
    let joined = base.join(path.trim_start_matches('/'))?;
    Ok(joined)
}

pub fn safe_uri_string(base_url: &str, path: &str) -> String {
    match build_uri(base_url, path) {
        Ok(uri) => uri.to_string(),
        Err(_) => crate::redaction::redact_mpt(&format!("{base_url}{path}")),
    }
}

pub fn parse_loopback_http_url(raw: &str) -> Option<Url> {
    let parsed = Url::parse(raw.trim()).ok()?;
    if parsed.scheme() != "http" || !parsed.username().is_empty() || parsed.password().is_some() {
        return None;
    }
    let is_loopback = match parsed.host()? {
        url::Host::Ipv4(ip) => ip.is_loopback(),
        url::Host::Ipv6(ip) => ip.is_loopback(),
        url::Host::Domain(domain) => domain.eq_ignore_ascii_case("localhost"),
    };
    is_loopback.then_some(parsed)
}

pub fn normalize_loopback_http_url(raw: &str, fallback: &str) -> String {
    match parse_loopback_http_url(raw) {
        Some(uri) => uri.as_str().trim_end_matches('/').to_string(),
        None => fallback.to_string(),
    }
}

fn normalize_path(value: &str, fallback: &str) -> String {
    if value.trim().is_empty() || !value.starts_with('/') {
        fallback.to_string()
    } else {
        value.to_string()
    }
}

fn default_base_url() -> String {
    CANONICAL_BASE_URL.to_string()
}
fn default_status_path() -> String {
    DEFAULT_STATUS_PATH.to_string()
}
fn default_events_path() -> String {
    DEFAULT_EVENTS_PATH.to_string()
}
fn default_task_name() -> String {
    CANONICAL_SCHEDULED_TASK_NAME.to_string()
}
fn default_energy_url() -> String {
    DEFAULT_ENERGY_SERVER_URL.to_string()
}
fn default_energy_status_path() -> String {
    DEFAULT_ENERGY_STATUS_PATH.to_string()
}
fn default_adb_path() -> String {
    DEFAULT_ADB_PATH.to_string()
}
fn default_target_temp() -> f64 {
    45.0
}
fn default_poll_interval() -> i32 {
    30
}
fn default_event_limit() -> i32 {
    25
}
fn default_true() -> bool {
    true
}

pub fn read_str(map: &Map<String, Value>, key: &str) -> Option<String> {
    map.get(key).and_then(Value::as_str).map(ToOwned::to_owned)
}

pub fn read_bool(map: &Map<String, Value>, key: &str) -> Option<bool> {
    map.get(key).and_then(Value::as_bool)
}

pub fn read_i32(map: &Map<String, Value>, key: &str) -> Option<i32> {
    let val = map.get(key)?.as_i64()?;
    i32::try_from(val).ok()
}

pub fn read_f64(map: &Map<String, Value>, key: &str) -> Option<f64> {
    map.get(key).and_then(Value::as_f64)
}
