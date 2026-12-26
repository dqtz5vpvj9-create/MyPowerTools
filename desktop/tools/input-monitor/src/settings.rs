//! Persistent settings, clamping, corrupt-file recovery, and JSON schema.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use anyhow::{Context, Result};
use chrono::{DateTime, FixedOffset};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};

use crate::models::AppCategory;

pub const DEFAULT_REMIND_INTERVAL_MINUTES: f64 = 20.0;
pub const DEFAULT_REST_DURATION_SECONDS: i64 = 300;
pub const DEFAULT_DATA_RETENTION_DAYS: i64 = 365;
pub const DEFAULT_TRACK_SAMPLE_DISTANCE: f64 = 30.0;
pub const DEFAULT_APP_HEARTBEAT_SECONDS: f64 = 30.0;
pub const DEFAULT_SOUND_VOLUME: f64 = 0.8;
pub const ALLOWED_SOUND_NAMES: [&str; 5] =
    ["Asterisk", "Exclamation", "Hand", "Question", "Default"];

fn default_true() -> bool {
    true
}
fn default_remind_interval() -> f64 {
    DEFAULT_REMIND_INTERVAL_MINUTES
}
fn default_rest_duration() -> i64 {
    DEFAULT_REST_DURATION_SECONDS
}
fn default_sound_volume() -> f64 {
    DEFAULT_SOUND_VOLUME
}
fn default_sound_name() -> String {
    "Asterisk".to_string()
}
fn default_track_distance() -> f64 {
    DEFAULT_TRACK_SAMPLE_DISTANCE
}
fn default_app_heartbeat() -> f64 {
    DEFAULT_APP_HEARTBEAT_SECONDS
}
fn default_retention_days() -> i64 {
    DEFAULT_DATA_RETENTION_DAYS
}
fn default_fatigue_threshold() -> f64 {
    100.0
}

fn deserialize_null_map<'de, D>(
    deserializer: D,
) -> std::result::Result<BTreeMap<String, AppCategory>, D::Error>
where
    D: Deserializer<'de>,
{
    let opt = Option::<BTreeMap<String, AppCategory>>::deserialize(deserializer)?;
    let mut normalized = BTreeMap::new();
    if let Some(map) = opt {
        for (key, category) in map {
            let k = key.trim().to_lowercase();
            if !k.is_empty() {
                normalized.insert(k, category);
            }
        }
    }
    Ok(normalized)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MonitorSettings {
    #[serde(default = "default_remind_interval")]
    pub remind_interval_minutes: f64,
    #[serde(default = "default_rest_duration")]
    pub rest_duration_seconds: i64,
    #[serde(default = "default_true")]
    pub fatigue_from_keyboard: bool,
    #[serde(default = "default_true")]
    pub fatigue_from_mouse: bool,
    #[serde(default)]
    pub fatigue_from_app: bool,
    #[serde(default = "default_true")]
    pub sound_enabled: bool,
    #[serde(default = "default_sound_volume")]
    pub sound_volume: f64,
    #[serde(default = "default_sound_name")]
    pub sound_name: String,
    #[serde(default = "default_true")]
    pub privacy_mode: bool,
    #[serde(default = "default_track_distance")]
    pub track_sample_distance: f64,
    #[serde(default = "default_app_heartbeat")]
    pub app_heartbeat_seconds: f64,
    #[serde(default)]
    pub remind_after_resume: bool,
    #[serde(default)]
    pub launch_at_login: bool,
    #[serde(default = "default_retention_days")]
    pub data_retention_days: i64,
    #[serde(default)]
    pub fatigue_value: f64,
    #[serde(default = "default_fatigue_threshold")]
    pub fatigue_threshold: f64,
    #[serde(default)]
    pub fatigue_last_activity: Option<DateTime<FixedOffset>>,
    #[serde(default)]
    pub fatigue_pending_idle_points: f64,
    #[serde(default)]
    pub fatigue_is_paused: bool,
    #[serde(default, deserialize_with = "deserialize_null_map")]
    pub category_overrides: BTreeMap<String, AppCategory>,
    /// Explicit user opt-in for background OS capture in `input-monitor.service`.
    /// Defaults to false so installing or querying stats never enables live capture.
    #[serde(default)]
    pub capture_enabled: bool,
}

impl Default for MonitorSettings {
    fn default() -> Self {
        Self {
            remind_interval_minutes: DEFAULT_REMIND_INTERVAL_MINUTES,
            rest_duration_seconds: DEFAULT_REST_DURATION_SECONDS,
            fatigue_from_keyboard: true,
            fatigue_from_mouse: true,
            fatigue_from_app: false,
            sound_enabled: true,
            sound_volume: DEFAULT_SOUND_VOLUME,
            sound_name: default_sound_name(),
            privacy_mode: true,
            track_sample_distance: DEFAULT_TRACK_SAMPLE_DISTANCE,
            app_heartbeat_seconds: DEFAULT_APP_HEARTBEAT_SECONDS,
            remind_after_resume: false,
            launch_at_login: false,
            data_retention_days: DEFAULT_DATA_RETENTION_DAYS,
            fatigue_value: 0.0,
            fatigue_threshold: 100.0,
            fatigue_last_activity: None,
            fatigue_pending_idle_points: 0.0,
            fatigue_is_paused: false,
            category_overrides: BTreeMap::new(),
            capture_enabled: false,
        }
    }
}

impl MonitorSettings {
    pub fn clamp(&mut self) {
        if !self.remind_interval_minutes.is_finite() {
            self.remind_interval_minutes = DEFAULT_REMIND_INTERVAL_MINUTES;
        }
        self.remind_interval_minutes = self.remind_interval_minutes.clamp(5.0, 120.0);
        self.rest_duration_seconds = self.rest_duration_seconds.clamp(10, 7200);
        if !self.sound_volume.is_finite() {
            self.sound_volume = DEFAULT_SOUND_VOLUME;
        }
        self.sound_volume = self.sound_volume.clamp(0.0, 1.0);
        if !self.track_sample_distance.is_finite() {
            self.track_sample_distance = DEFAULT_TRACK_SAMPLE_DISTANCE;
        }
        self.track_sample_distance = self.track_sample_distance.clamp(5.0, 200.0);
        if !self.app_heartbeat_seconds.is_finite() {
            self.app_heartbeat_seconds = DEFAULT_APP_HEARTBEAT_SECONDS;
        }
        self.app_heartbeat_seconds = self.app_heartbeat_seconds.clamp(5.0, 120.0);
        self.data_retention_days = self.data_retention_days.clamp(1, 36500);
        if !self.fatigue_threshold.is_finite() || self.fatigue_threshold <= 0.0 {
            self.fatigue_threshold = 100.0;
        }
        if !self.fatigue_value.is_finite() || self.fatigue_value < 0.0 {
            self.fatigue_value = 0.0;
        }
        if !self.fatigue_pending_idle_points.is_finite() || self.fatigue_pending_idle_points < 0.0 {
            self.fatigue_pending_idle_points = 0.0;
        }
        if self.sound_name.trim().is_empty()
            || !ALLOWED_SOUND_NAMES
                .iter()
                .any(|allowed| allowed.eq_ignore_ascii_case(self.sound_name.trim()))
        {
            self.sound_name = default_sound_name();
        }
        // Hard privacy & no-autostart invariants: never allow disabling privacy or enabling autostart.
        self.privacy_mode = true;
        self.launch_at_login = false;
    }

    pub fn load_from_path(path: &Path) -> Self {
        Self::load_from_path_with_status(path).0
    }

    /// Loads settings and returns `(settings, sanitized)` so callers can persist
    /// forced privacy/no-autostart sanitization when legacy files had unsafe flags.
    pub fn load_from_path_with_status(path: &Path) -> (Self, bool) {
        if !path.exists() {
            return (Self::default(), false);
        }
        let Ok(raw) = fs::read_to_string(path) else {
            return (Self::default(), false);
        };
        match serde_json::from_str::<MonitorSettings>(&raw) {
            Ok(mut loaded) => {
                let unsafe_flags = !loaded.privacy_mode || loaded.launch_at_login;
                loaded.clamp();
                (loaded, unsafe_flags)
            }
            Err(error) => {
                let mut corrupt = path.as_os_str().to_os_string();
                corrupt.push(".corrupt");
                let corrupt_path = std::path::PathBuf::from(corrupt);
                let _ = fs::rename(path, &corrupt_path);
                eprintln!(
                    "InputMonitor: settings file '{}' could not be parsed ({error}). Kept as '{}'.",
                    path.display(),
                    corrupt_path.display()
                );
                (Self::default(), true)
            }
        }
    }

    pub fn save_to_path(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("create settings directory '{}'", parent.display()))?;
        }
        let mut tmp_name = path.as_os_str().to_os_string();
        tmp_name.push(".tmp");
        let tmp_path = std::path::PathBuf::from(tmp_name);
        let json = serde_json::to_string_pretty(self).context("serialize settings")?;
        fs::write(&tmp_path, json)
            .with_context(|| format!("write temporary settings '{}'", tmp_path.display()))?;
        fs::rename(&tmp_path, path)
            .with_context(|| format!("replace settings file '{}'", path.display()))?;
        Ok(())
    }

    pub fn apply_patch(&mut self, patch: &Value) {
        let Some(obj) = patch.as_object() else {
            return;
        };
        let target = obj
            .get("values")
            .and_then(Value::as_object)
            .unwrap_or(obj);

        if let Some(v) = read_f64(target, "remindIntervalMinutes") {
            self.remind_interval_minutes = v;
        }
        if let Some(v) = read_i64(target, "restDurationSeconds") {
            self.rest_duration_seconds = v;
        }
        if let Some(v) = read_bool(target, "fatigueFromKeyboard") {
            self.fatigue_from_keyboard = v;
        }
        if let Some(v) = read_bool(target, "fatigueFromMouse") {
            self.fatigue_from_mouse = v;
        }
        if let Some(v) = read_bool(target, "fatigueFromApp") {
            self.fatigue_from_app = v;
        }
        if let Some(v) = read_bool(target, "soundEnabled") {
            self.sound_enabled = v;
        }
        if let Some(v) = read_f64(target, "soundVolume") {
            self.sound_volume = v;
        }
        if let Some(v) = target.get("soundName").and_then(Value::as_str) {
            self.sound_name = v.trim().to_string();
        }
        if let Some(v) = read_f64(target, "trackSampleDistance") {
            self.track_sample_distance = v;
        }
        if let Some(v) = read_f64(target, "appHeartbeatSeconds") {
            self.app_heartbeat_seconds = v;
        }
        if let Some(v) = read_bool(target, "remindAfterResume") {
            self.remind_after_resume = v;
        }
        if let Some(v) = read_i64(target, "dataRetentionDays") {
            self.data_retention_days = v;
        }
        if let Some(v) = read_bool(target, "captureEnabled") {
            self.capture_enabled = v;
        }
        // `privacyMode` and `launchAtLogin` are never mutable; clamp forces safe invariants.
        self.clamp();
    }

    /// Validates a settings patch against privacy, no-autostart, type, and range rules.
    pub fn validate_patch(patch: &Value) -> Vec<Value> {
        let mut errors = Vec::new();
        let Some(obj) = patch.as_object() else {
            errors.push(json!({
                "field": "",
                "message": "设置补丁必须是 JSON 对象。"
            }));
            return errors;
        };
        let target = obj
            .get("values")
            .and_then(Value::as_object)
            .unwrap_or(obj);

        if get_case_insensitive(target, "privacyMode").is_some() {
            match read_bool(target, "privacyMode") {
                Some(true) => {}
                _ => errors.push(json!({
                    "field": "privacyMode",
                    "message": "隐私保护已强制启用，不允许关闭 privacyMode。"
                })),
            }
        }
        if get_case_insensitive(target, "launchAtLogin").is_some() {
            match read_bool(target, "launchAtLogin") {
                Some(false) => {}
                _ => errors.push(json!({
                    "field": "launchAtLogin",
                    "message": "本工具不安装或注册开机自启，不允许启用 launchAtLogin。"
                })),
            }
        }

        check_f64_range(target, "remindIntervalMinutes", 5.0, 120.0, &mut errors);
        check_i64_range(target, "restDurationSeconds", 10, 7200, &mut errors);
        check_f64_range(target, "soundVolume", 0.0, 1.0, &mut errors);
        check_f64_range(target, "trackSampleDistance", 5.0, 200.0, &mut errors);
        check_f64_range(target, "appHeartbeatSeconds", 5.0, 120.0, &mut errors);
        check_i64_range(target, "dataRetentionDays", 1, 36500, &mut errors);

        if let Some(val) = get_case_insensitive(target, "soundName") {
            let valid = val.as_str().is_some_and(|s| {
                ALLOWED_SOUND_NAMES
                    .iter()
                    .any(|allowed| allowed.eq_ignore_ascii_case(s.trim()))
            });
            if !valid {
                errors.push(json!({
                    "field": "soundName",
                    "message": "soundName 必须是 Asterisk、Exclamation、Hand、Question 或 Default。"
                }));
            }
        }

        for bool_field in [
            "fatigueFromKeyboard",
            "fatigueFromMouse",
            "fatigueFromApp",
            "soundEnabled",
            "remindAfterResume",
            "captureEnabled",
        ] {
            if get_case_insensitive(target, bool_field).is_some()
                && read_bool(target, bool_field).is_none()
            {
                errors.push(json!({
                    "field": bool_field,
                    "message": format!("{bool_field} 必须是布尔值。")
                }));
            }
        }

        errors
    }

    pub fn values_json(&self) -> Value {
        json!({
            "remindIntervalMinutes": self.remind_interval_minutes,
            "restDurationSeconds": self.rest_duration_seconds,
            "fatigueFromKeyboard": self.fatigue_from_keyboard,
            "fatigueFromMouse": self.fatigue_from_mouse,
            "fatigueFromApp": self.fatigue_from_app,
            "soundEnabled": self.sound_enabled,
            "soundVolume": self.sound_volume,
            "soundName": self.sound_name,
            "privacyMode": true,
            "trackSampleDistance": self.track_sample_distance,
            "appHeartbeatSeconds": self.app_heartbeat_seconds,
            "remindAfterResume": self.remind_after_resume,
            "dataRetentionDays": self.data_retention_days,
            "captureEnabled": self.capture_enabled,
            "categoryOverrides": self.category_overrides,
        })
    }

    pub fn schema_json() -> Value {
        json!({
            "type": "object",
            "properties": {
                "remindIntervalMinutes": { "type": "number", "title": "疲劳提醒间隔（分钟）", "minimum": 5, "maximum": 120, "default": 20 },
                "restDurationSeconds": { "type": "integer", "title": "休息时长（秒）", "minimum": 10, "maximum": 7200, "default": 300 },
                "fatigueFromKeyboard": { "type": "boolean", "title": "键盘计入疲劳", "default": true },
                "fatigueFromMouse": { "type": "boolean", "title": "鼠标计入疲劳", "default": true },
                "fatigueFromApp": { "type": "boolean", "title": "应用切换参与设置（静置不触发提醒）", "default": false },
                "soundEnabled": { "type": "boolean", "title": "休息结束提示音", "default": true },
                "soundVolume": { "type": "number", "title": "提示音音量", "minimum": 0, "maximum": 1, "default": 0.8 },
                "soundName": { "type": "string", "title": "提示音类型", "enum": ALLOWED_SOUND_NAMES, "default": "Asterisk" },
                "privacyMode": { "type": "boolean", "title": "隐私保护（强制启用：仅聚合计数与空闲时长，不采集输入内容或窗口标题）", "default": true, "readOnly": true, "const": true },
                "trackSampleDistance": { "type": "number", "title": "轨迹采样最小距离（像素）", "minimum": 5, "maximum": 200, "default": 30 },
                "appHeartbeatSeconds": { "type": "number", "title": "前台窗口心跳（秒）", "minimum": 5, "maximum": 120, "default": 30 },
                "remindAfterResume": { "type": "boolean", "title": "系统唤醒后重新计时提醒", "default": false },
                "dataRetentionDays": { "type": "integer", "title": "数据保留天数", "minimum": 1, "maximum": 36500, "default": 365 },
                "captureEnabled": { "type": "boolean", "title": "允许后台采集键鼠与前台窗口", "default": false }
            }
        })
    }
}

fn check_f64_range(
    target: &serde_json::Map<String, Value>,
    field: &str,
    min: f64,
    max: f64,
    errors: &mut Vec<Value>,
) {
    if get_case_insensitive(target, field).is_none() {
        return;
    }
    match read_f64(target, field) {
        Some(v) if v.is_finite() && v >= min && v <= max => {}
        _ => errors.push(json!({
            "field": field,
            "message": format!("{field} 必须是 {min} 到 {max} 之间的有限数值。")
        })),
    }
}

fn check_i64_range(
    target: &serde_json::Map<String, Value>,
    field: &str,
    min: i64,
    max: i64,
    errors: &mut Vec<Value>,
) {
    let Some(val) = get_case_insensitive(target, field) else {
        return;
    };
    let parsed = match val {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    };
    match parsed {
        Some(v) if v >= min && v <= max => {}
        _ => errors.push(json!({
            "field": field,
            "message": format!("{field} 必须是 {min} 到 {max} 之间的整数。")
        })),
    }
}

pub fn read_bool(obj: &serde_json::Map<String, Value>, key: &str) -> Option<bool> {
    let val = get_case_insensitive(obj, key)?;
    match val {
        Value::Bool(b) => Some(*b),
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" => Some(true),
            "false" | "0" | "no" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

pub fn read_f64(obj: &serde_json::Map<String, Value>, key: &str) -> Option<f64> {
    let val = get_case_insensitive(obj, key)?;
    match val {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok().filter(|v| v.is_finite()),
        _ => None,
    }
}

pub fn read_i64(obj: &serde_json::Map<String, Value>, key: &str) -> Option<i64> {
    let val = get_case_insensitive(obj, key)?;
    match val {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f.round() as i64)),
        Value::String(s) => s
            .trim()
            .parse::<i64>()
            .ok()
            .or_else(|| s.trim().parse::<f64>().ok().map(|f| f.round() as i64)),
        _ => None,
    }
}

pub fn read_string(obj: &serde_json::Map<String, Value>, key: &str) -> Option<String> {
    let val = get_case_insensitive(obj, key)?;
    val.as_str().map(ToOwned::to_owned)
}

fn get_case_insensitive<'a>(
    obj: &'a serde_json::Map<String, Value>,
    key: &str,
) -> Option<&'a Value> {
    if let Some(v) = obj.get(key) {
        return Some(v);
    }
    obj.iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v)
}
