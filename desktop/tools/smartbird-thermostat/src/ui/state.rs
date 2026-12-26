//! UI view state, snapshot synchronization, draft validation, and pure formatting helpers.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use serde_json::{Map, Value, json};

use crate::common::{
    CANONICAL_BASE_URL, CANONICAL_SCHEDULED_TASK_NAME, DEFAULT_ADB_PATH,
    DEFAULT_ENERGY_SERVER_URL, DEFAULT_ENERGY_STATUS_PATH, DEFAULT_EVENTS_PATH,
    DEFAULT_STATUS_PATH, is_supported_dashboard_url, is_valid_local_energy_url,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Tab {
    #[default]
    Overview,
    Charts,
    Events,
    Config,
    Logs,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ConfigSection {
    #[default]
    Runtime,
    Facade,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LogViewMode {
    #[default]
    Service,
    Module,
}

#[derive(Debug, Clone)]
pub struct PendingConfirm {
    pub command: String,
    pub args: Value,
    pub title: String,
    pub description: String,
    pub confirm_label: String,
    pub danger: bool,
}

#[derive(Debug, Clone, Default)]
pub struct TelemetryView {
    pub online: bool,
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
    pub energy_online: Option<bool>,
    pub energy_url: String,
    pub checked_at: String,
}

#[derive(Debug, Clone)]
pub struct SamplePoint {
    pub timestamp: String,
    pub surface_c: Option<f64>,
    pub dew_point_c: Option<f64>,
    pub off_threshold_c: Option<f64>,
    pub on_threshold_c: Option<f64>,
    pub cooling_enabled: Option<bool>,
    pub client_count: i32,
    pub mode: String,
}

#[derive(Debug, Clone)]
pub struct CheckItem {
    pub id: String,
    pub label: String,
    pub ok: bool,
    pub message: String,
    pub uri: String,
    pub required: bool,
}

#[derive(Debug, Clone)]
pub struct EventRow {
    pub time: String,
    pub level: String,
    pub kind: String,
    pub summary: String,
    pub raw_pretty: String,
}

#[derive(Debug, Clone)]
pub struct LogFileItem {
    pub name: String,
    pub length: u64,
    pub updated_at: String,
}

#[derive(Debug, Clone, Default)]
pub struct LogsView {
    pub state: String,
    pub log_directory: String,
    pub file_count: usize,
    pub files: Vec<LogFileItem>,
    pub module_log_tail: String,
    pub service_log_path: String,
    pub service_log_exists: bool,
    pub service_log_length: u64,
    pub service_log_updated_at: String,
    pub service_log_tail: String,
    pub next_action: String,
}

#[derive(Debug, Clone, Default)]
pub struct SourceRuntimeView {
    pub dashboard: String,
    pub status: String,
    pub events: String,
    pub energy_status: String,
    pub energy_server: String,
    pub scheduled_task_name: String,
    pub service_log_path: String,
}

#[derive(Debug, Clone, Default)]
pub struct RuntimeView {
    pub known: bool,
    pub ready: bool,
    pub smart_bird_ready: bool,
    pub python_ready: bool,
    pub scripts_ready: bool,
    pub adb_bundled: bool,
    pub adb_path: String,
    pub smart_bird_path: String,
    pub python_path: String,
    pub summary: String,
}

#[derive(Debug, Clone)]
pub struct FacadeDraft {
    pub base_url: String,
    pub scheduled_task_name: String,
    pub status_path: String,
    pub events_path: String,
    pub service_log_path: String,
    pub energy_server_base_url: String,
    pub energy_status_path: String,
    pub adb_path: String,
    pub target_temperature_c: String,
    pub poll_interval_seconds: String,
    pub event_limit: String,
    pub notify_on_alarm: bool,
}

impl Default for FacadeDraft {
    fn default() -> Self {
        Self {
            base_url: CANONICAL_BASE_URL.to_string(),
            scheduled_task_name: CANONICAL_SCHEDULED_TASK_NAME.to_string(),
            status_path: DEFAULT_STATUS_PATH.to_string(),
            events_path: DEFAULT_EVENTS_PATH.to_string(),
            service_log_path: String::new(),
            energy_server_base_url: DEFAULT_ENERGY_SERVER_URL.to_string(),
            energy_status_path: DEFAULT_ENERGY_STATUS_PATH.to_string(),
            adb_path: DEFAULT_ADB_PATH.to_string(),
            target_temperature_c: "45".to_string(),
            poll_interval_seconds: "30".to_string(),
            event_limit: "25".to_string(),
            notify_on_alarm: true,
        }
    }
}

#[derive(Debug, Clone)]
pub struct RuntimeDraft {
    pub service_host: String,
    pub service_port: String,
    pub smart_bird_host: String,
    pub smart_bird_port: String,
    pub adb_serials: String,
    pub loop_sec: String,
    pub min_on_sec: String,
    pub min_off_sec: String,
    pub margin_c: String,
    pub condensation_guard_c: String,
    pub min_surface_c: String,
    pub on_surface_c: String,
    pub hysteresis_c: String,
    pub default_ambient_c: String,
    pub default_rh: String,
    pub amap_city: String,
    pub amap_timeout_sec: String,
    pub weather_refresh_sec: String,
    pub energy_server_enabled: bool,
    pub energy_server_url: String,
    pub energy_backend: String,
    pub usb_meter_selector_mode: String,
    pub usb_meter_selector: String,
    pub energy_allow_unsafe_control: bool,
    pub notifications_enabled: bool,
    pub smtp_host: String,
    pub smtp_port: String,
    pub smtp_ssl: bool,
    pub smtp_start_tls: bool,
    pub smtp_username: String,
    pub smtp_sender: String,
    pub smtp_recipients: String,
    pub notification_monitor_sec: String,
    pub notification_cooldown_sec: String,
    pub notification_send_recovery: bool,
    pub notification_expected_min_devices: String,
}

impl Default for RuntimeDraft {
    fn default() -> Self {
        Self {
            service_host: "127.0.0.1".to_string(),
            service_port: "19002".to_string(),
            smart_bird_host: "0.0.0.0".to_string(),
            smart_bird_port: "19001".to_string(),
            adb_serials: String::new(),
            loop_sec: "10".to_string(),
            min_on_sec: "60".to_string(),
            min_off_sec: "60".to_string(),
            margin_c: "5".to_string(),
            condensation_guard_c: "3".to_string(),
            min_surface_c: "30".to_string(),
            on_surface_c: "35".to_string(),
            hysteresis_c: "4".to_string(),
            default_ambient_c: "28".to_string(),
            default_rh: "95".to_string(),
            amap_city: "310112".to_string(),
            amap_timeout_sec: "3".to_string(),
            weather_refresh_sec: "300".to_string(),
            energy_server_enabled: false,
            energy_server_url: DEFAULT_ENERGY_SERVER_URL.to_string(),
            energy_backend: "hid".to_string(),
            usb_meter_selector_mode: "auto".to_string(),
            usb_meter_selector: String::new(),
            energy_allow_unsafe_control: false,
            notifications_enabled: false,
            smtp_host: "smtp.163.com".to_string(),
            smtp_port: "465".to_string(),
            smtp_ssl: true,
            smtp_start_tls: false,
            smtp_username: String::new(),
            smtp_sender: String::new(),
            smtp_recipients: String::new(),
            notification_monitor_sec: "30".to_string(),
            notification_cooldown_sec: "1800".to_string(),
            notification_send_recovery: true,
            notification_expected_min_devices: "0".to_string(),
        }
    }
}

pub struct PageState {
    pub tab: Tab,
    pub config_section: ConfigSection,
    pub log_view_mode: LogViewMode,
    pub initial_query_sent: bool,
    last_route: String,
    last_snapshot_hash: u64,
    last_command: String,

    pub local_notice: Option<String>,
    pub local_notice_is_error: bool,
    pub pending_confirm: Option<PendingConfirm>,

    pub dashboard_url: String,
    pub settings_path: String,
    pub notification_config_path: String,
    pub has_amap_key: bool,
    pub has_smtp_password: bool,
    pub amap_key_input: String,
    pub remove_amap_key: bool,
    pub smtp_password_input: String,
    pub remove_smtp_password: bool,

    pub host_stale: bool,
    pub has_snapshot: bool,
    pub has_status: bool,
    pub status_state: String,
    pub status_summary: String,
    pub status_next_action: String,
    pub telemetry: TelemetryView,
    pub checks: Vec<CheckItem>,
    pub source_runtime: SourceRuntimeView,
    pub runtime: RuntimeView,
    pub history: Vec<SamplePoint>,

    pub show_surface: bool,
    pub show_dew_point: bool,
    pub show_off_threshold: bool,
    pub show_on_threshold: bool,
    pub show_cooling: bool,
    pub chart_rect: (f32, f32, f32, f32),
    pub chart_hovered: bool,

    pub has_events: bool,
    pub events_state: String,
    pub events_source_ok: bool,
    pub events_source_code: u16,
    pub events_source_uri: String,
    pub events_source_message: String,
    pub events_next_action: String,
    pub events_total: usize,
    pub events_limit: usize,
    pub events_truncated: bool,
    pub events_filter: String,
    pub events: Vec<EventRow>,
    pub selected_event: Option<usize>,

    pub logs: LogsView,
    pub log_filter: String,
    pub diagnostics_state: String,
    pub diagnostics: Vec<CheckItem>,
    pub self_test: Option<Value>,
    pub test_summary: String,
    pub test_checks: Vec<CheckItem>,
    pub settings_status: String,

    pub restart_reason: String,
    pub facade_draft: FacadeDraft,
    pub facade_dirty: bool,
    pub runtime_draft: RuntimeDraft,
    pub runtime_dirty: bool,
}

impl Default for PageState {
    fn default() -> Self {
        Self {
            tab: Tab::Overview,
            config_section: ConfigSection::Runtime,
            log_view_mode: LogViewMode::Service,
            initial_query_sent: false,
            last_route: String::new(),
            last_snapshot_hash: 0,
            last_command: String::new(),
            local_notice: None,
            local_notice_is_error: false,
            pending_confirm: None,
            dashboard_url: format!("{CANONICAL_BASE_URL}/"),
            settings_path: String::new(),
            notification_config_path: String::new(),
            has_amap_key: false,
            has_smtp_password: false,
            amap_key_input: String::new(),
            remove_amap_key: false,
            smtp_password_input: String::new(),
            remove_smtp_password: false,
            host_stale: false,
            has_snapshot: false,
            has_status: false,
            status_state: String::new(),
            status_summary: String::new(),
            status_next_action: String::new(),
            telemetry: TelemetryView::default(),
            checks: Vec::new(),
            source_runtime: SourceRuntimeView::default(),
            runtime: RuntimeView::default(),
            history: Vec::new(),
            show_surface: true,
            show_dew_point: true,
            show_off_threshold: true,
            show_on_threshold: true,
            show_cooling: true,
            chart_rect: (0.0, 0.0, 0.0, 0.0),
            chart_hovered: false,
            has_events: false,
            events_state: String::new(),
            events_source_ok: false,
            events_source_code: 0,
            events_source_uri: String::new(),
            events_source_message: String::new(),
            events_next_action: String::new(),
            events_total: 0,
            events_limit: 25,
            events_truncated: false,
            events_filter: String::new(),
            events: Vec::new(),
            selected_event: None,
            logs: LogsView::default(),
            log_filter: String::new(),
            diagnostics_state: String::new(),
            diagnostics: Vec::new(),
            self_test: None,
            test_summary: String::new(),
            test_checks: Vec::new(),
            settings_status: String::new(),
            restart_reason: "Restart SmartBird thermostat service after degraded diagnostics."
                .to_string(),
            facade_draft: FacadeDraft::default(),
            facade_dirty: false,
            runtime_draft: RuntimeDraft::default(),
            runtime_dirty: false,
        }
    }
}

impl PageState {
    pub fn clear_notice(&mut self) {
        self.local_notice = None;
        self.local_notice_is_error = false;
    }

    pub fn set_notice(&mut self, msg: impl Into<String>, is_error: bool) {
        self.local_notice = Some(msg.into());
        self.local_notice_is_error = is_error;
    }

    pub fn is_stale(&self) -> bool {
        self.host_stale
    }

    pub fn sync_snapshot(&mut self, snapshot: &Value) {
        if let Some(stale) = snapshot.get("_stale").and_then(Value::as_bool) {
            self.host_stale = stale;
        }
        if let Some(route) = snapshot.get("_route").and_then(Value::as_str)
            && !route.is_empty()
            && route != self.last_route
        {
            self.last_route = route.to_string();
            match route {
                "overview" | "dashboard" | "console" => self.tab = Tab::Overview,
                "charts" | "chart" | "history" => self.tab = Tab::Charts,
                "events" => self.tab = Tab::Events,
                "settings" | "config" => self.tab = Tab::Config,
                "logs" | "diagnostics" => self.tab = Tab::Logs,
                _ => {}
            }
        }

        let Some(obj) = snapshot.as_object() else {
            return;
        };
        if obj.is_empty() {
            return;
        }

        let mut hasher = DefaultHasher::new();
        hash_json_without_host_ephemera(snapshot, &mut hasher);
        let hash = hasher.finish();
        let command = obj
            .get("_command")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();

        if hash == self.last_snapshot_hash && command == self.last_command {
            return;
        }
        self.last_snapshot_hash = hash;
        self.last_command = command.clone();

        if obj.get("localConfig").is_some()
            || obj.get("settings").is_some()
            || obj.get("runtime").is_some()
            || obj.get("status").is_some()
        {
            self.has_snapshot = true;
        }

        if let Some(url) = obj.get("dashboardUrl").and_then(Value::as_str)
            && !url.is_empty()
        {
            self.dashboard_url = url.to_string();
        }
        if let Some(p) = obj.get("settingsPath").and_then(Value::as_str) {
            self.settings_path = p.to_string();
        }
        if let Some(p) = obj.get("notificationConfigPath").and_then(Value::as_str) {
            self.notification_config_path = p.to_string();
        }
        if let Some(b) = obj.get("hasAmapKey").and_then(Value::as_bool) {
            self.has_amap_key = b;
        }
        if let Some(b) = obj.get("hasSmtpPassword").and_then(Value::as_bool) {
            self.has_smtp_password = b;
        }
        if let Some(msg) = obj.get("message").and_then(Value::as_str)
            && !msg.is_empty()
        {
            self.settings_status = msg.to_string();
        }
        if let Some(src) = obj.get("sourceRuntime") {
            self.source_runtime = parse_source_runtime(src);
        }
        if let Some(rt) = obj.get("runtime").filter(|v| v.is_object()) {
            self.runtime = parse_runtime_view(rt);
        }

        if let Some(local) = obj.get("localConfig").or_else(|| obj.get("config"))
            && (!self.facade_dirty
                || command == "smartbird-thermostat.config.save"
                || command == "smartbird-thermostat.config.get")
        {
            self.facade_draft = parse_facade_draft(local);
            self.facade_dirty = false;
        }
        if let Some(rt) = obj.get("settings")
            && (!self.runtime_dirty
                || command == "smartbird-thermostat.settings.save"
                || command == "smartbird-thermostat.settings.apply"
                || command == "smartbird-thermostat.settings.get")
        {
            self.runtime_draft = parse_runtime_draft(rt);
            self.runtime_dirty = false;
        }

        if command == "smartbird-thermostat.settings.save"
            || command == "smartbird-thermostat.settings.apply"
        {
            self.amap_key_input.clear();
            self.smtp_password_input.clear();
            self.remove_amap_key = false;
            self.remove_smtp_password = false;
        }

        if command == "smartbird-thermostat.config.save" {
            self.set_notice("门面策略已保存。", false);
        }

        if let Some(status) = obj.get("status").filter(|v| v.is_object()) {
            self.apply_status(status);
        } else if command == "smartbird-thermostat.status.fetch"
            || command == "smartbird-thermostat.status.summary"
        {
            self.apply_status(snapshot);
        }

        if let Some(events) = obj.get("events").filter(|v| v.is_object()) {
            self.apply_events(events);
        } else if command == "smartbird-thermostat.events.list" {
            self.apply_events(snapshot);
        }

        if let Some(logs) = obj.get("logs").filter(|v| v.is_object()) {
            self.logs = parse_logs(logs);
        } else if command == "smartbird-thermostat.logs.summary" {
            self.logs = parse_logs(snapshot);
        }

        if let Some(diag) = obj.get("diagnostics").filter(|v| v.is_object()) {
            self.apply_diagnostics(diag);
        } else if command == "smartbird-thermostat.hardware.diagnostics" {
            self.apply_diagnostics(snapshot);
        }

        if let Some(st) = obj.get("selfTest").filter(|v| v.is_object()) {
            self.self_test = Some(st.clone());
        } else if command == "smartbird-thermostat.self-test" {
            self.self_test = Some(snapshot.clone());
        }

        if let Some(tr) = obj.get("testResult").filter(|v| v.is_object()) {
            self.apply_test_result(tr);
        } else if command == "smartbird-thermostat.settings.test" {
            self.apply_test_result(snapshot);
        }

        if let Some(hist) = obj.get("history").and_then(Value::as_array) {
            self.history = parse_history(hist);
        }
    }

    fn apply_status(&mut self, value: &Value) {
        self.has_status = true;
        self.status_state = get_str(value, "state");
        self.status_summary = get_str(value, "summary");
        self.status_next_action = get_str(value, "nextAction");
        if let Some(tel) = value.get("telemetry").filter(|v| v.is_object()) {
            self.telemetry = parse_telemetry(tel);
        }
        if let Some(checks) = value.get("checks").and_then(Value::as_array) {
            self.checks = parse_checks(checks);
        }
        if let Some(hist) = value.get("history").and_then(Value::as_array) {
            self.history = parse_history(hist);
        }
    }

    fn apply_events(&mut self, value: &Value) {
        self.has_events = true;
        self.events_state = get_str(value, "state");
        self.events_next_action = get_str(value, "nextAction");
        self.events_total = value
            .get("totalEvents")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize;
        self.events_limit = value
            .get("eventLimit")
            .and_then(Value::as_u64)
            .unwrap_or(25) as usize;
        self.events_truncated = value
            .get("truncated")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if let Some(src) = value.get("source") {
            self.events_source_ok = src.get("ok").and_then(Value::as_bool).unwrap_or(false);
            self.events_source_code = src
                .get("statusCode")
                .and_then(Value::as_u64)
                .unwrap_or(0) as u16;
            self.events_source_uri = get_str(src, "uri");
            self.events_source_message = get_str(src, "message");
        }
        if let Some(arr) = value.get("events").and_then(Value::as_array) {
            self.events = arr.iter().map(parse_event_row).collect();
            if self
                .selected_event
                .is_some_and(|idx| idx >= self.events.len())
            {
                self.selected_event = None;
            }
        }
    }

    fn apply_diagnostics(&mut self, value: &Value) {
        self.diagnostics_state = get_str(value, "state");
        if let Some(deps) = value.get("dependencies").and_then(Value::as_array) {
            self.diagnostics = parse_checks(deps);
        }
    }

    fn apply_test_result(&mut self, value: &Value) {
        self.test_summary = get_str(value, "summary");
        if !self.test_summary.is_empty() {
            self.settings_status = self.test_summary.clone();
        }
        if let Some(checks) = value.get("checks").and_then(Value::as_array) {
            self.test_checks = parse_checks(checks);
        }
    }

    pub fn build_facade_save_args(&self) -> Result<Value, String> {
        let d = &self.facade_draft;
        for (label, path) in [
            ("状态路径", &d.status_path),
            ("事件路径", &d.events_path),
            ("Energy 状态路径", &d.energy_status_path),
        ] {
            if !path.trim().starts_with('/') {
                return Err(format!("{label} 必须以 '/' 开头。"));
            }
        }
        if !is_valid_loopback_url_loose(&d.energy_server_base_url) {
            return Err("Energy Server 基础地址必须是无凭据的回环 HTTP URL。".to_string());
        }
        let target_temp: f64 = d
            .target_temperature_c
            .trim()
            .parse()
            .map_err(|_| "目标温度必须是数字。".to_string())?;
        if !target_temp.is_finite() || !(0.0..=120.0).contains(&target_temp) {
            return Err("目标温度必须位于 0 到 120 °C。".to_string());
        }
        let poll: i32 = d
            .poll_interval_seconds
            .trim()
            .parse()
            .map_err(|_| "轮询周期必须是整数。".to_string())?;
        if !(5..=3600).contains(&poll) {
            return Err("轮询周期必须位于 5 到 3600 秒。".to_string());
        }
        let event_limit: i32 = d
            .event_limit
            .trim()
            .parse()
            .map_err(|_| "事件数量上限必须是整数。".to_string())?;
        if !(1..=500).contains(&event_limit) {
            return Err("事件数量上限必须位于 1 到 500。".to_string());
        }

        Ok(json!({
            "baseUrl": CANONICAL_BASE_URL,
            "scheduledTaskName": CANONICAL_SCHEDULED_TASK_NAME,
            "statusPath": d.status_path.trim(),
            "eventsPath": d.events_path.trim(),
            "serviceLogPath": d.service_log_path.trim(),
            "energyServerBaseUrl": d.energy_server_base_url.trim(),
            "energyStatusPath": d.energy_status_path.trim(),
            "adbPath": d.adb_path.trim(),
            "targetTemperatureC": target_temp,
            "pollIntervalSeconds": poll,
            "eventLimit": event_limit,
            "notifyOnAlarm": d.notify_on_alarm
        }))
    }

    pub fn build_runtime_save_args(&self) -> Result<Value, String> {
        let d = &self.runtime_draft;
        let service_host = d.service_host.trim();
        let smart_bird_host = d.smart_bird_host.trim();
        if service_host.is_empty() || smart_bird_host.is_empty() {
            return Err("服务地址和 SmartBird TCP 地址不能为空。".to_string());
        }
        if !matches!(service_host, "127.0.0.1" | "0.0.0.0") {
            return Err("控制台监听地址只允许 127.0.0.1 或 0.0.0.0。".to_string());
        }
        let service_port = parse_port(&d.service_port, "控制台端口")?;
        let smart_bird_port = parse_port(&d.smart_bird_port, "SmartBird TCP 端口")?;
        let smtp_port = parse_port(&d.smtp_port, "SMTP 端口")?;

        let loop_sec = parse_finite(&d.loop_sec, "循环周期")?;
        let min_on_sec = parse_finite(&d.min_on_sec, "最短开启时间")?;
        let min_off_sec = parse_finite(&d.min_off_sec, "最短关闭时间")?;
        let margin_c = parse_finite(&d.margin_c, "露点余量")?;
        let condensation_guard_c = parse_finite(&d.condensation_guard_c, "冷凝保护差值")?;
        let min_surface_c = parse_finite(&d.min_surface_c, "最低表面温度")?;
        let on_surface_c = parse_finite(&d.on_surface_c, "开启表面温度")?;
        let hysteresis_c = parse_finite(&d.hysteresis_c, "温控滞回")?;
        let default_ambient_c = parse_finite(&d.default_ambient_c, "备用温度")?;
        let default_rh = parse_finite(&d.default_rh, "备用湿度")?;
        let amap_timeout_sec = parse_finite(&d.amap_timeout_sec, "高德超时")?;
        let weather_refresh_sec = parse_finite(&d.weather_refresh_sec, "天气刷新周期")?;
        let notification_monitor_sec = parse_finite(&d.notification_monitor_sec, "通知检查周期")?;
        let notification_cooldown_sec =
            parse_finite(&d.notification_cooldown_sec, "通知冷却时间")?;
        let expected_min_devices: i32 = d
            .notification_expected_min_devices
            .trim()
            .parse()
            .map_err(|_| "期望最少设备数必须是整数。".to_string())?;

        if loop_sec <= 0.0
            || min_on_sec < 0.0
            || min_off_sec < 0.0
            || condensation_guard_c < 0.0
            || hysteresis_c < 0.0
            || !(0.0..=100.0).contains(&default_rh)
        {
            return Err("温控周期、最短运行时间、滞回或湿度参数无效。".to_string());
        }
        if amap_timeout_sec <= 0.0
            || weather_refresh_sec <= 0.0
            || notification_monitor_sec <= 0.0
            || notification_cooldown_sec < 0.0
            || expected_min_devices < 0
        {
            return Err(
                "天气超时、刷新和通知检查周期必须大于零；冷却时间和期望设备数不能为负数。"
                    .to_string(),
            );
        }

        let energy_url = d.energy_server_url.trim();
        let lower = energy_url.to_ascii_lowercase();
        if !(lower.starts_with("http://") || lower.starts_with("https://")) {
            return Err("Energy Server URL 必须是有效的 HTTP 或 HTTPS 地址。".to_string());
        }
        if d.energy_server_enabled && !is_valid_local_energy_url(energy_url) {
            return Err(
                "启用本机 Energy Server 任务时，URL 必须是 http://127.0.0.1:<port>/ 形式。"
                    .to_string(),
            );
        }
        if !matches!(d.energy_backend.as_str(), "hid" | "uia") {
            return Err("Energy Server 后端必须是 hid 或 uia。".to_string());
        }
        if !matches!(
            d.usb_meter_selector_mode.as_str(),
            "auto" | "serial" | "path" | "title"
        ) {
            return Err("USB Meter 选择方式无效。".to_string());
        }

        let mut payload = Map::new();
        payload.insert(
            "settings".to_string(),
            json!({
                "serviceHost": service_host,
                "servicePort": service_port,
                "smartBirdHost": smart_bird_host,
                "smartBirdPort": smart_bird_port,
                "adbSerials": d.adb_serials.trim(),
                "loopSec": loop_sec,
                "minOnSec": min_on_sec,
                "minOffSec": min_off_sec,
                "marginC": margin_c,
                "condensationGuardC": condensation_guard_c,
                "minSurfaceC": min_surface_c,
                "onSurfaceC": on_surface_c,
                "hysteresisC": hysteresis_c,
                "defaultAmbientC": default_ambient_c,
                "defaultRh": default_rh,
                "amapCity": d.amap_city.trim(),
                "amapTimeoutSec": amap_timeout_sec,
                "weatherRefreshSec": weather_refresh_sec,
                "energyServerEnabled": d.energy_server_enabled,
                "energyServerUrl": energy_url,
                "energyBackend": d.energy_backend,
                "usbMeterSelectorMode": d.usb_meter_selector_mode,
                "usbMeterSelector": d.usb_meter_selector.trim(),
                "energyAllowUnsafeControl": d.energy_allow_unsafe_control,
                "notificationsEnabled": d.notifications_enabled,
                "smtpHost": d.smtp_host.trim(),
                "smtpPort": smtp_port,
                "smtpSsl": d.smtp_ssl,
                "smtpStartTls": d.smtp_start_tls,
                "smtpUsername": d.smtp_username.trim(),
                "smtpSender": d.smtp_sender.trim(),
                "smtpRecipients": d.smtp_recipients.trim(),
                "notificationMonitorSec": notification_monitor_sec,
                "notificationCooldownSec": notification_cooldown_sec,
                "notificationSendRecovery": d.notification_send_recovery,
                "notificationExpectedMinDevices": expected_min_devices
            }),
        );

        if self.remove_amap_key {
            payload.insert("amapKey".to_string(), Value::String(String::new()));
        } else if !self.amap_key_input.is_empty() {
            payload.insert(
                "amapKey".to_string(),
                Value::String(self.amap_key_input.clone()),
            );
        }

        if self.remove_smtp_password {
            payload.insert("smtpPassword".to_string(), Value::String(String::new()));
        } else if !self.smtp_password_input.is_empty() {
            payload.insert(
                "smtpPassword".to_string(),
                Value::String(self.smtp_password_input.clone()),
            );
        }

        Ok(Value::Object(payload))
    }

    pub fn secret_change_summary(&self) -> String {
        let mut notes = Vec::new();
        if self.remove_amap_key {
            notes.push("删除高德密钥");
        } else if !self.amap_key_input.is_empty() {
            notes.push("更新高德密钥");
        }
        if self.remove_smtp_password {
            notes.push("删除 SMTP 密码");
        } else if !self.smtp_password_input.is_empty() {
            notes.push("更新 SMTP 密码");
        }
        if notes.is_empty() {
            "密钥保持不变".to_string()
        } else {
            notes.join("，")
        }
    }

    pub fn validate_browser_url(&self) -> Option<String> {
        let raw = if !self.dashboard_url.is_empty() {
            self.dashboard_url.as_str()
        } else {
            CANONICAL_BASE_URL
        };
        is_supported_dashboard_url(raw).then(|| crate::common::normalize_dashboard_url(raw))
    }
}

fn is_valid_loopback_url_loose(raw: &str) -> bool {
    let trimmed = raw.trim();
    let Some(rest) = trimmed
        .get(..7)
        .filter(|s| s.eq_ignore_ascii_case("http://"))
        .map(|_| &trimmed[7..])
    else {
        return false;
    };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..end];
    if authority.contains('@') {
        return false;
    }
    let host = if authority.starts_with("[::1]") {
        "[::1]"
    } else {
        authority.split(':').next().unwrap_or("")
    };
    host == "127.0.0.1" || host.eq_ignore_ascii_case("localhost") || host == "[::1]"
}

fn parse_port(raw: &str, label: &str) -> Result<i32, String> {
    let p: i32 = raw
        .trim()
        .parse()
        .map_err(|_| format!("{label}必须是整数。"))?;
    if !(1..=65535).contains(&p) {
        return Err(format!("{label}必须位于 1 到 65535。"));
    }
    Ok(p)
}

fn parse_finite(raw: &str, label: &str) -> Result<f64, String> {
    let v: f64 = raw
        .trim()
        .parse()
        .map_err(|_| format!("{label}必须是数字。"))?;
    if !v.is_finite() {
        return Err(format!("{label}必须是有限数字。"));
    }
    Ok(v)
}

fn hash_json_without_host_ephemera(val: &Value, hasher: &mut DefaultHasher) {
    match val {
        Value::Null => 0u8.hash(hasher),
        Value::Bool(b) => {
            1u8.hash(hasher);
            b.hash(hasher);
        }
        Value::Number(n) => {
            2u8.hash(hasher);
            n.to_string().hash(hasher);
        }
        Value::String(s) => {
            3u8.hash(hasher);
            s.hash(hasher);
        }
        Value::Array(items) => {
            4u8.hash(hasher);
            items.len().hash(hasher);
            for item in items {
                hash_json_without_host_ephemera(item, hasher);
            }
        }
        Value::Object(map) => {
            5u8.hash(hasher);
            for (k, v) in map {
                if matches!(k.as_str(), "_busy" | "_error") {
                    continue;
                }
                k.hash(hasher);
                hash_json_without_host_ephemera(v, hasher);
            }
        }
    }
}

fn parse_telemetry(v: &Value) -> TelemetryView {
    TelemetryView {
        online: v.get("online").and_then(Value::as_bool).unwrap_or(false),
        mode: get_str(v, "mode"),
        enabled: v.get("enabled").and_then(Value::as_bool),
        cooling_enabled: v.get("coolingEnabled").and_then(Value::as_bool),
        surface_c: v.get("surfaceC").and_then(Value::as_f64),
        dew_point_c: v.get("dewPointC").and_then(Value::as_f64),
        off_threshold_c: v.get("offThresholdC").and_then(Value::as_f64),
        on_threshold_c: v.get("onThresholdC").and_then(Value::as_f64),
        ambient_c: v.get("ambientC").and_then(Value::as_f64),
        humidity_rh: v.get("humidityRh").and_then(Value::as_f64),
        client_count: v.get("clientCount").and_then(Value::as_i64).unwrap_or(0) as i32,
        uptime_sec: v.get("uptimeSec").and_then(Value::as_f64),
        energy_online: v.get("energyOnline").and_then(Value::as_bool),
        energy_url: get_str(v, "energyUrl"),
        checked_at: get_str(v, "checkedAt"),
    }
}

fn parse_checks(items: &[Value]) -> Vec<CheckItem> {
    items
        .iter()
        .map(|v| CheckItem {
            id: get_str(v, "id"),
            label: get_str(v, "label"),
            ok: v.get("ok").and_then(Value::as_bool).unwrap_or(false),
            message: get_str(v, "message"),
            uri: get_str(v, "uri"),
            required: v.get("required").and_then(Value::as_bool).unwrap_or(true),
        })
        .collect()
}

fn parse_history(items: &[Value]) -> Vec<SamplePoint> {
    items
        .iter()
        .map(|v| SamplePoint {
            timestamp: get_str(v, "timestamp"),
            surface_c: v.get("surfaceC").and_then(Value::as_f64),
            dew_point_c: v.get("dewPointC").and_then(Value::as_f64),
            off_threshold_c: v.get("offThresholdC").and_then(Value::as_f64),
            on_threshold_c: v.get("onThresholdC").and_then(Value::as_f64),
            cooling_enabled: v.get("coolingEnabled").and_then(Value::as_bool),
            client_count: v.get("clientCount").and_then(Value::as_i64).unwrap_or(0) as i32,
            mode: get_str(v, "mode"),
        })
        .collect()
}

fn parse_event_row(v: &Value) -> EventRow {
    let time = first_non_empty(v, &["timestamp", "ts", "time", "createdAt"]);
    let level = first_non_empty(v, &["level", "severity"]);
    let kind = first_non_empty(v, &["type", "event", "kind", "action"]);
    let summary = first_non_empty(v, &["message", "summary", "reason", "text"]);
    let summary = if summary.is_empty() {
        v.to_string()
    } else {
        summary
    };
    let raw_pretty = serde_json::to_string_pretty(v).unwrap_or_else(|_| v.to_string());
    EventRow {
        time: short_timestamp(&time),
        level: if level.is_empty() {
            "info".to_string()
        } else {
            level
        },
        kind,
        summary,
        raw_pretty,
    }
}

fn parse_logs(v: &Value) -> LogsView {
    let files = v
        .get("files")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|f| LogFileItem {
                    name: get_str(f, "name"),
                    length: f.get("length").and_then(Value::as_u64).unwrap_or(0),
                    updated_at: get_str(f, "updatedAt"),
                })
                .collect()
        })
        .unwrap_or_default();
    let src = v.get("sourceServiceLog").unwrap_or(&Value::Null);
    LogsView {
        state: get_str(v, "state"),
        log_directory: get_str(v, "logDirectory"),
        file_count: v.get("fileCount").and_then(Value::as_u64).unwrap_or(0) as usize,
        files,
        module_log_tail: get_str(v, "moduleLogTail"),
        service_log_path: get_str(src, "path"),
        service_log_exists: src.get("exists").and_then(Value::as_bool).unwrap_or(false),
        service_log_length: src.get("length").and_then(Value::as_u64).unwrap_or(0),
        service_log_updated_at: get_str(src, "updatedAt"),
        service_log_tail: get_str(src, "tail"),
        next_action: get_str(v, "nextAction"),
    }
}

fn parse_source_runtime(v: &Value) -> SourceRuntimeView {
    SourceRuntimeView {
        dashboard: get_str(v, "dashboard"),
        status: get_str(v, "status"),
        events: get_str(v, "events"),
        energy_status: get_str(v, "energyStatus"),
        energy_server: get_str(v, "energyServer"),
        scheduled_task_name: get_str(v, "scheduledTaskName"),
        service_log_path: get_str(v, "serviceLogPath"),
    }
}

fn parse_runtime_view(v: &Value) -> RuntimeView {
    RuntimeView {
        known: true,
        ready: v.get("ready").and_then(Value::as_bool).unwrap_or(false),
        smart_bird_ready: v
            .get("smartBirdReady")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        python_ready: v
            .get("pythonReady")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        scripts_ready: v
            .get("scriptsReady")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        adb_bundled: v
            .get("adbBundled")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        adb_path: get_str(v, "adbPath"),
        smart_bird_path: get_str(v, "smartBirdPath"),
        python_path: get_str(v, "pythonPath"),
        summary: get_str(v, "summary"),
    }
}

fn looks_like_missing_dependency(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    [
        "not found",
        "was not found",
        "not installed",
        "missing",
        "enoent",
        "on path",
        "未安装",
        "未找到",
        "找不到",
        "缺失",
        "不存在",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn looks_like_raw_status_issue(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    looks_like_missing_dependency(text)
        || lower.contains("error sending request")
        || lower.contains("connection refused")
        || lower.contains("connect smartbird")
}

/// Converts raw missing-dependency host errors into calm, actionable Chinese guidance
/// while preserving non-dependency error messages verbatim.
pub fn present_host_error(raw: &str) -> (String, bool) {
    if looks_like_missing_dependency(raw) {
        (
            "部分本机运行组件暂未就绪，您仍可查看和保存温控计划与环境设置，准备完成后点击“重试连接”。"
                .to_string(),
            true,
        )
    } else {
        (raw.to_string(), false)
    }
}

/// Formats offline/degraded status banners in plain concise Chinese without dumping
/// raw missing-dependency or low-level network error strings on the first view.
pub fn present_status_banner(summary: &str, next_action: &str) -> String {
    let head = if summary.trim().is_empty() || looks_like_raw_status_issue(summary) {
        "当前尚未连接到本机 SmartBird 实时服务，已保留您的温控计划与环境设置。"
    } else {
        summary.trim()
    };
    let tail = if next_action.trim().is_empty() || looks_like_raw_status_issue(next_action) {
        "请确认本机服务与设备已就绪，或前往“环境与配置”检查设置后点击“重试连接”。"
    } else {
        next_action.trim()
    };
    format!("{head}\n{tail}")
}

fn parse_facade_draft(v: &Value) -> FacadeDraft {
    let d = FacadeDraft::default();
    FacadeDraft {
        base_url: CANONICAL_BASE_URL.to_string(),
        scheduled_task_name: CANONICAL_SCHEDULED_TASK_NAME.to_string(),
        status_path: get_str_or(v, "statusPath", &d.status_path),
        events_path: get_str_or(v, "eventsPath", &d.events_path),
        service_log_path: get_str_or(v, "serviceLogPath", &d.service_log_path),
        energy_server_base_url: get_str_or(v, "energyServerBaseUrl", &d.energy_server_base_url),
        energy_status_path: get_str_or(v, "energyStatusPath", &d.energy_status_path),
        adb_path: get_str_or(v, "adbPath", &d.adb_path),
        target_temperature_c: get_num_str(v, "targetTemperatureC", &d.target_temperature_c),
        poll_interval_seconds: get_num_str(v, "pollIntervalSeconds", &d.poll_interval_seconds),
        event_limit: get_num_str(v, "eventLimit", &d.event_limit),
        notify_on_alarm: v
            .get("notifyOnAlarm")
            .and_then(Value::as_bool)
            .unwrap_or(d.notify_on_alarm),
    }
}

fn parse_runtime_draft(v: &Value) -> RuntimeDraft {
    let d = RuntimeDraft::default();
    RuntimeDraft {
        service_host: get_str_or(v, "serviceHost", &d.service_host),
        service_port: get_num_str(v, "servicePort", &d.service_port),
        smart_bird_host: get_str_or(v, "smartBirdHost", &d.smart_bird_host),
        smart_bird_port: get_num_str(v, "smartBirdPort", &d.smart_bird_port),
        adb_serials: get_str_or(v, "adbSerials", &d.adb_serials),
        loop_sec: get_num_str(v, "loopSec", &d.loop_sec),
        min_on_sec: get_num_str(v, "minOnSec", &d.min_on_sec),
        min_off_sec: get_num_str(v, "minOffSec", &d.min_off_sec),
        margin_c: get_num_str(v, "marginC", &d.margin_c),
        condensation_guard_c: get_num_str(v, "condensationGuardC", &d.condensation_guard_c),
        min_surface_c: get_num_str(v, "minSurfaceC", &d.min_surface_c),
        on_surface_c: get_num_str(v, "onSurfaceC", &d.on_surface_c),
        hysteresis_c: get_num_str(v, "hysteresisC", &d.hysteresis_c),
        default_ambient_c: get_num_str(v, "defaultAmbientC", &d.default_ambient_c),
        default_rh: get_num_str(v, "defaultRh", &d.default_rh),
        amap_city: get_str_or(v, "amapCity", &d.amap_city),
        amap_timeout_sec: get_num_str(v, "amapTimeoutSec", &d.amap_timeout_sec),
        weather_refresh_sec: get_num_str(v, "weatherRefreshSec", &d.weather_refresh_sec),
        energy_server_enabled: v
            .get("energyServerEnabled")
            .and_then(Value::as_bool)
            .unwrap_or(d.energy_server_enabled),
        energy_server_url: get_str_or(v, "energyServerUrl", &d.energy_server_url),
        energy_backend: get_str_or(v, "energyBackend", &d.energy_backend),
        usb_meter_selector_mode: get_str_or(v, "usbMeterSelectorMode", &d.usb_meter_selector_mode),
        usb_meter_selector: get_str_or(v, "usbMeterSelector", &d.usb_meter_selector),
        energy_allow_unsafe_control: v
            .get("energyAllowUnsafeControl")
            .and_then(Value::as_bool)
            .unwrap_or(d.energy_allow_unsafe_control),
        notifications_enabled: v
            .get("notificationsEnabled")
            .and_then(Value::as_bool)
            .unwrap_or(d.notifications_enabled),
        smtp_host: get_str_or(v, "smtpHost", &d.smtp_host),
        smtp_port: get_num_str(v, "smtpPort", &d.smtp_port),
        smtp_ssl: v.get("smtpSsl").and_then(Value::as_bool).unwrap_or(d.smtp_ssl),
        smtp_start_tls: v
            .get("smtpStartTls")
            .and_then(Value::as_bool)
            .unwrap_or(d.smtp_start_tls),
        smtp_username: get_str_or(v, "smtpUsername", &d.smtp_username),
        smtp_sender: get_str_or(v, "smtpSender", &d.smtp_sender),
        smtp_recipients: get_str_or(v, "smtpRecipients", &d.smtp_recipients),
        notification_monitor_sec: get_num_str(
            v,
            "notificationMonitorSec",
            &d.notification_monitor_sec,
        ),
        notification_cooldown_sec: get_num_str(
            v,
            "notificationCooldownSec",
            &d.notification_cooldown_sec,
        ),
        notification_send_recovery: v
            .get("notificationSendRecovery")
            .and_then(Value::as_bool)
            .unwrap_or(d.notification_send_recovery),
        notification_expected_min_devices: get_num_str(
            v,
            "notificationExpectedMinDevices",
            &d.notification_expected_min_devices,
        ),
    }
}

fn get_str(v: &Value, key: &str) -> String {
    v.get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

fn get_str_or(v: &Value, key: &str, fallback: &str) -> String {
    v.get(key)
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| fallback.to_string())
}

fn get_num_str(v: &Value, key: &str, fallback: &str) -> String {
    match v.get(key) {
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::String(s)) => s.clone(),
        _ => fallback.to_string(),
    }
}

fn first_non_empty(v: &Value, keys: &[&str]) -> String {
    for k in keys {
        if let Some(s) = v.get(*k).and_then(Value::as_str)
            && !s.trim().is_empty()
        {
            return s.to_string();
        }
    }
    String::new()
}

pub fn short_timestamp(raw: &str) -> String {
    if let Some((_, rest)) = raw.split_once('T') {
        rest.chars().take(8).collect()
    } else {
        raw.to_string()
    }
}

pub fn format_uptime(secs: f64) -> String {
    let total = secs.max(0.0) as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        format!("{h} 小时 {m} 分")
    } else if m > 0 {
        format!("{m} 分 {s} 秒")
    } else {
        format!("{s} 秒")
    }
}
