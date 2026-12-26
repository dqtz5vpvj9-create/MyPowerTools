//! Native Chinese CPUI `=0.4.3` workspace for ScreenEase.
//!
//! Renders no global title or shell navigation. Syncs strictly from host-supplied command
//! snapshots (`_command`, `_route`, `_error`, `_busy`), emits at most one `(command, args)`
//! tuple per frame, and performs zero automatic writes on paint.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use cpui::{IconName, Key, Shortcut, Ui};
use serde_json::{Map, Value, json};

use crate::shared::{
    DEFAULT_MAX_UI_BRIGHTNESS, DEFAULT_MAX_UI_KELVIN, DEFAULT_MIN_UI_BRIGHTNESS,
    DEFAULT_MIN_UI_KELVIN, DEFAULT_OVERLAY_COLOR, HOTKEY_DEFINITIONS, MAX_OVERLAY_OPACITY,
    MAX_TRANSITION_MS, REMINDER_PRESETS, ReminderPreset, UI_SHORTCUT_HINTS, format_countdown,
    is_rgb_hex, normalize_color_hex, parse_hhmm, profile_sort_order,
};

#[derive(Debug, Clone, PartialEq, Eq)]
struct ProfileItem {
    id: String,
    name: String,
    brightness: i32,
    color_temperature: i32,
    night_brightness: i32,
    night_color_temperature: i32,
}

impl ProfileItem {
    fn from_value(v: &Value) -> Option<Self> {
        let obj = v.as_object()?;
        let id = read_str(obj, "id");
        if id.is_empty() {
            return None;
        }
        let name = {
            let n = read_str(obj, "name");
            if n.is_empty() { id.clone() } else { n }
        };
        let brightness = read_i32(obj, "brightness", 85).clamp(1, 150);
        let color_temperature = read_i32(obj, "colorTemperature", 5000).clamp(1000, 10_000);
        let night_brightness = read_i32(obj, "nightBrightness", brightness).clamp(1, 150);
        let night_color_temperature =
            read_i32(obj, "nightColorTemperature", color_temperature).clamp(1000, 10_000);
        Some(Self {
            id,
            name,
            brightness,
            color_temperature,
            night_brightness,
            night_color_temperature,
        })
    }

    fn values_text(&self, night: bool) -> String {
        if night {
            format!("{} K · {}%", self.night_color_temperature, self.night_brightness)
        } else {
            format!("{} K · {}%", self.color_temperature, self.brightness)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DisplayItem {
    id: String,
    name: String,
    state: String,
    width: i32,
    height: i32,
    refresh_rate_hz: i32,
    orientation: String,
    primary: bool,
    detail: String,
}

impl DisplayItem {
    fn from_value(v: &Value) -> Option<Self> {
        let obj = v.as_object()?;
        let id = read_str(obj, "id");
        let name = {
            let n = read_str(obj, "name");
            if n.is_empty() { id.clone() } else { n }
        };
        Some(Self {
            id,
            name,
            state: read_str(obj, "state"),
            width: read_i32(obj, "width", 0),
            height: read_i32(obj, "height", 0),
            refresh_rate_hz: read_i32(obj, "refreshRateHz", 0),
            orientation: read_str(obj, "orientation"),
            primary: read_bool(obj, "primary", false),
            detail: read_str(obj, "detail"),
        })
    }

    fn is_usable(&self) -> bool {
        self.width > 0
            && self.height > 0
            && matches!(
                self.state.trim().to_ascii_lowercase().as_str(),
                "connected" | "ready" | "available"
            )
    }

    fn detail_zh(&self) -> String {
        let first_segment = self.detail.split(';').next().unwrap_or("").trim();
        let orient = match self.orientation.trim().to_ascii_lowercase().as_str() {
            "landscape" => " · 横屏",
            "portrait" => " · 竖屏",
            _ => "",
        };
        if let Some(rest) = first_segment.strip_prefix("Bounds ") {
            format!("位置 {rest}{orient}")
        } else if self.width > 0 && self.height > 0 {
            let hz = if self.refresh_rate_hz > 0 {
                format!("{} Hz", self.refresh_rate_hz)
            } else {
                "刷新率未知".to_owned()
            };
            format!("尺寸 {} × {} · {hz}{orient}", self.width, self.height)
        } else {
            format!("{first_segment}{orient}")
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct NativeWriterView {
    available: bool,
    state: String,
    message: String,
}

impl Default for NativeWriterView {
    fn default() -> Self {
        Self {
            available: false,
            state: "unknown".to_owned(),
            message: String::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct EffectView {
    enabled: bool,
    profile_id: String,
    color_temperature_kelvin: i32,
    brightness_percent: i32,
    is_night_value: bool,
    hardware_write: bool,
    display_id: String,
}

impl Default for EffectView {
    fn default() -> Self {
        Self {
            enabled: false,
            profile_id: String::new(),
            color_temperature_kelvin: 5000,
            brightness_percent: 85,
            is_night_value: false,
            hardware_write: true,
            display_id: "all".to_owned(),
        }
    }
}

impl EffectView {
    fn from_obj(obj: &Map<String, Value>) -> Self {
        Self {
            enabled: read_bool(obj, "enabled", false),
            profile_id: read_str(obj, "profileId"),
            color_temperature_kelvin: read_i32(obj, "colorTemperatureKelvin", 5000).clamp(1000, 10_000),
            brightness_percent: read_i32(obj, "brightnessPercent", 85).clamp(1, 150),
            is_night_value: read_bool(obj, "isNightValue", false),
            hardware_write: read_bool(obj, "hardwareWrite", true),
            display_id: {
                let d = read_str(obj, "displayId");
                if d.is_empty() { "all".to_owned() } else { d }
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ReminderStateView {
    phase: String,
    ends_at: Option<String>,
    paused_remaining_seconds: Option<i32>,
    completed_work_sessions: i32,
    remaining_seconds: i64,
}

impl Default for ReminderStateView {
    fn default() -> Self {
        Self {
            phase: "stopped".to_owned(),
            ends_at: None,
            paused_remaining_seconds: None,
            completed_work_sessions: 0,
            remaining_seconds: 0,
        }
    }
}

impl ReminderStateView {
    fn from_obj(obj: &Map<String, Value>) -> Self {
        let phase = {
            let p = read_str(obj, "phase");
            if p.is_empty() { "stopped".to_owned() } else { p }
        };
        let ends_at = obj
            .get("endsAt")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let paused_remaining_seconds = obj
            .get("pausedRemainingSeconds")
            .and_then(Value::as_i64)
            .map(|v| v as i32);
        let completed_work_sessions = read_i32(obj, "completedWorkSessions", 0).max(0);
        let remaining_seconds = obj
            .get("remainingSeconds")
            .and_then(Value::as_i64)
            .unwrap_or(0)
            .max(0);
        Self {
            phase,
            ends_at,
            paused_remaining_seconds,
            completed_work_sessions,
            remaining_seconds,
        }
    }

    fn status_label(&self) -> &'static str {
        match self.phase.as_str() {
            "work" => "专注中",
            "short-break" => "短休中",
            "long-break" => "长休中",
            "paused" => "已暂停",
            _ => "未开始",
        }
    }

    fn is_running(&self) -> bool {
        matches!(self.phase.as_str(), "work" | "short-break" | "long-break")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct OverlayRuntimeView {
    enabled: bool,
    opacity_percent: i32,
    color_hex: String,
    window_count: i32,
    state: String,
    message: String,
}

impl Default for OverlayRuntimeView {
    fn default() -> Self {
        Self {
            enabled: false,
            opacity_percent: 0,
            color_hex: DEFAULT_OVERLAY_COLOR.to_owned(),
            window_count: 0,
            state: "hidden".to_owned(),
            message: String::new(),
        }
    }
}

impl OverlayRuntimeView {
    fn from_obj(obj: &Map<String, Value>) -> Self {
        Self {
            enabled: read_bool(obj, "enabled", false),
            opacity_percent: read_i32(obj, "opacityPercent", 0).clamp(0, MAX_OVERLAY_OPACITY),
            color_hex: normalize_color_hex(obj.get("colorHex").and_then(Value::as_str)),
            window_count: read_i32(obj, "windowCount", 0).max(0),
            state: {
                let s = read_str(obj, "state");
                if s.is_empty() { "unknown".to_owned() } else { s }
            },
            message: read_str(obj, "message"),
        }
    }

    fn status_text(&self, setting_enabled: bool) -> &'static str {
        match self.state.trim().to_ascii_lowercase().as_str() {
            "applied" => "遮罩正在显示",
            "logical-only" => "设置已启用 · 当前平台仅保存",
            "unavailable" => "已启用 · 当前没有可用显示窗口",
            "failed" => "遮罩启动失败",
            "hidden" => "遮罩已关闭",
            _ if setting_enabled => "等待遮罩运行状态",
            _ => "遮罩已关闭",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct HotkeyView {
    id: String,
    title: String,
    command_id: String,
    gesture: String,
    default_gesture: String,
    enabled: bool,
    state: String,
    message: String,
}

impl HotkeyView {
    fn status_text(&self) -> &'static str {
        if !self.enabled {
            "未启用"
        } else {
            match self.state.trim().to_ascii_lowercase().as_str() {
                "conflict" | "failed" | "error" => "需要处理",
                "registered" | "ok" => "已注册",
                _ => "等待注册",
            }
        }
    }

    fn has_attention(&self) -> bool {
        self.enabled
            && matches!(
                self.state.trim().to_ascii_lowercase().as_str(),
                "conflict" | "failed" | "error"
            )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RuleView {
    id: String,
    profile_id: String,
    profile_name: String,
    enabled: bool,
    condition: String,
}

/// Immediate-mode CPUI page for ScreenEase.
pub struct Page {
    // Snapshot synchronization
    last_snapshot: Option<Value>,
    initial_query_sent: bool,
    has_data: bool,
    last_error: String,
    state_recovery: String,
    settings_revision: u64,
    service_active: bool,

    // Cached backend state
    profiles: Vec<ProfileItem>,
    displays: Vec<DisplayItem>,
    rules: Vec<RuleView>,
    native_writer: NativeWriterView,
    effect: EffectView,
    target_display_id: String,
    reminder_state: ReminderStateView,
    reminder_recorded_at: Option<Duration>,
    refreshed_expired_ends_at: Option<String>,
    overlay_runtime: OverlayRuntimeView,
    hotkeys: Vec<HotkeyView>,
    hotkeys_need_sync: bool,
    hotkeys_dirty: bool,
    is_night: bool,
    plan_summary: String,

    // Mode editor & unsaved drafts
    selected_profile_id: String,
    mode_name: String,
    kelvin: f64,
    brightness: f64,
    editing_night: bool,
    drafts: HashMap<String, ProfileItem>,
    loading_draft: bool,

    // Schedule editor
    schedule_open: bool,
    use_night_values: bool,
    use_schedule: bool,
    sunrise: String,
    sunset: String,

    // Reminder editor
    reminder_enabled: bool,
    auto_start_next: bool,
    focus_minutes: String,
    short_break_minutes: String,
    long_break_minutes: String,
    long_break_interval: String,

    // Advanced editor
    advanced_open: bool,
    smooth_transitions: bool,
    transition_duration_ms: String,
    overlay_enabled: bool,
    overlay_opacity_percent: String,
    overlay_color_hex: String,
    legacy_ini_path: String,

    // Diagnostics panel
    diagnostics_open: bool,

    // Inline feedback messages
    operation_message: String,
    reminder_message: String,
    advanced_message: String,
    overlay_message: String,
    hotkey_message: String,
    legacy_message: String,
}

impl Default for Page {
    fn default() -> Self {
        Self {
            last_snapshot: None,
            initial_query_sent: false,
            has_data: false,
            last_error: String::new(),
            state_recovery: String::new(),
            settings_revision: 1,
            service_active: false,

            profiles: Vec::new(),
            displays: Vec::new(),
            rules: Vec::new(),
            native_writer: NativeWriterView::default(),
            effect: EffectView::default(),
            target_display_id: "all".to_owned(),
            reminder_state: ReminderStateView::default(),
            reminder_recorded_at: None,
            refreshed_expired_ends_at: None,
            overlay_runtime: OverlayRuntimeView::default(),
            hotkeys: Vec::new(),
            hotkeys_need_sync: false,
            hotkeys_dirty: false,
            is_night: false,
            plan_summary: String::new(),

            selected_profile_id: String::new(),
            mode_name: String::new(),
            kelvin: 5000.0,
            brightness: 85.0,
            editing_night: false,
            drafts: HashMap::new(),
            loading_draft: false,

            schedule_open: false,
            use_night_values: true,
            use_schedule: false,
            sunrise: String::new(),
            sunset: String::new(),

            reminder_enabled: false,
            auto_start_next: false,
            focus_minutes: String::new(),
            short_break_minutes: String::new(),
            long_break_minutes: String::new(),
            long_break_interval: String::new(),

            advanced_open: false,
            smooth_transitions: true,
            transition_duration_ms: String::new(),
            overlay_enabled: false,
            overlay_opacity_percent: String::new(),
            overlay_color_hex: String::new(),
            legacy_ini_path: String::new(),

            diagnostics_open: false,

            operation_message: String::new(),
            reminder_message: String::new(),
            advanced_message: String::new(),
            overlay_message: String::new(),
            hotkey_message: String::new(),
            legacy_message: String::new(),
        }
    }
}

impl Page {
    /// Renders the ScreenEase page and returns a `(command, args)` action when the user
    /// triggers an operation or on the single safe initial read.
    pub fn show(&mut self, ui: &mut Ui<'_>, snapshot: &Value) -> Option<(String, Value)> {
        let now_elapsed = ui.elapsed();
        let busy = snapshot
            .get("_busy")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let host_error = snapshot
            .get("_error")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();

        if self.last_snapshot.as_ref() != Some(snapshot) {
            self.apply_snapshot(snapshot, now_elapsed);
            self.last_snapshot = Some(snapshot.clone());
        }
        self.last_error = host_error;

        let mut emit: Option<(String, Value)> = None;

        // Safe single initial read when host opens with `{}` (no automatic writes).
        if !self.has_data && !self.initial_query_sent && !busy && self.last_error.is_empty() {
            self.initial_query_sent = true;
            emit = Some(("screenease.status.summary".to_owned(), json!({})));
        }

        // Ergonomic keyboard shortcuts (respect text-input claims inside CPUI).
        self.handle_keyboard_shortcuts(ui, busy, &mut emit);

        // Countdown repainting ONLY when a reminder timer session is actively running.
        let live_remaining = self.live_remaining_seconds(now_elapsed);
        if self.reminder_state.is_running() {
            if live_remaining > 0 {
                ui.request_repaint_after(Duration::from_secs(1));
            } else if emit.is_none()
                && !busy
                && let Some(ends_at) = self.reminder_state.ends_at.clone()
                && self.refreshed_expired_ends_at.as_deref() != Some(ends_at.as_str())
            {
                self.refreshed_expired_ends_at = Some(ends_at);
                emit = Some(("screenease.reminder.status".to_owned(), json!({})));
            }
        }

        let avail_w = ui.available_width();
        let narrow = avail_w < 680.0;
        let compact = avail_w < 960.0;

        ui.column().fill().gap(10).p(12).children(|ui| {
            self.render_status_bar(ui, busy, &mut emit);

            if !self.last_error.is_empty() {
                ui.alert(&self.last_error).title("操作未完成").danger();
            }
            if !self.state_recovery.is_empty() {
                ui.alert(&self.state_recovery).title("配置已恢复").warning();
            }

            if !self.has_data {
                self.render_empty_or_loading(ui, busy, &mut emit);
                return;
            }

            if narrow {
                ui.scroll().fill().children(|ui| {
                    ui.column().w_fill().gap(12).children(|ui| {
                        self.render_mode_sidebar(ui, busy, true, &mut emit);
                        self.render_eye_care_card(ui, busy, &mut emit);
                        self.render_reminder_card(ui, busy, live_remaining, &mut emit);
                        self.render_advanced_section(ui, busy, &mut emit);
                        self.render_diagnostics_section(ui, busy, &mut emit);
                    });
                });
            } else {
                let sidebar_w = if compact { 196.0 } else { 228.0 };
                ui.row().fill().gap(12).items_stretch().children(|ui| {
                    ui.column().w(sidebar_w).h_fill().children(|ui| {
                        self.render_mode_sidebar(ui, busy, false, &mut emit);
                    });
                    ui.scroll().w_fill().h_fill().children(|ui| {
                        ui.column().w_fill().gap(12).pb(8).children(|ui| {
                            self.render_hero_banner(ui, busy, &mut emit);
                            if compact {
                                ui.column().w_fill().gap(12).children(|ui| {
                                    self.render_eye_care_card(ui, busy, &mut emit);
                                    self.render_reminder_card(ui, busy, live_remaining, &mut emit);
                                });
                            } else {
                                ui.grid_cols(2).gap(12).items_start().children(|ui| {
                                    self.render_eye_care_card(ui, busy, &mut emit);
                                    self.render_reminder_card(ui, busy, live_remaining, &mut emit);
                                });
                            }
                            self.render_advanced_section(ui, busy, &mut emit);
                            self.render_diagnostics_section(ui, busy, &mut emit);
                        });
                    });
                });
            }
        });

        emit
    }

    fn apply_snapshot(&mut self, snapshot: &Value, now_elapsed: Duration) {
        let Some(obj) = snapshot.as_object() else {
            return;
        };
        let command = obj.get("_command").and_then(Value::as_str).unwrap_or("");
        let has_payload = obj.keys().any(|k| !k.starts_with('_'));
        if !has_payload
            || (command.is_empty()
                && !obj.contains_key("profiles")
                && !obj.contains_key("displays"))
        {
            return;
        }
        self.has_data = true;

        match command {
            "screenease.status.summary" | "" => {
                self.load_full_status(obj, now_elapsed);
            }
            "screenease.settings.read"
            | "screenease.settings.get"
            | "screenease.settings.update"
            | "getSettings"
            | "updateSettings" => {
                if let Some(rev) = obj.get("revision").and_then(Value::as_u64) {
                    self.settings_revision = rev;
                }
                if let Some(values) = obj.get("values").and_then(Value::as_object) {
                    self.load_settings_values(values);
                }
                if command == "screenease.settings.update" || command == "updateSettings" {
                    self.advanced_message = if self.smooth_transitions {
                        format!("平滑过渡已保存，时长 {} 毫秒。", self.transition_duration_ms)
                    } else {
                        "平滑过渡已关闭。".to_owned()
                    };
                }
            }
            "screenease.displays.list" => {
                self.displays = parse_displays(obj.get("displays"));
            }
            "screenease.profile.list" => {
                self.profiles = parse_profiles(obj.get("profiles"));
                self.ensure_selected_profile();
            }
            "screenease.profile.plan" => {
                self.update_plan_summary(obj);
                self.diagnostics_open = true;
            }
            "screenease.profile.save" => {
                if let Some(item) = ProfileItem::from_value(snapshot) {
                    self.drafts.remove(&item.id);
                    if let Some(existing) = self
                        .profiles
                        .iter_mut()
                        .find(|p| p.id.eq_ignore_ascii_case(&item.id))
                    {
                        *existing = item.clone();
                    } else {
                        self.profiles.push(item.clone());
                    }
                    self.sort_profiles();
                    self.selected_profile_id = item.id.clone();
                    self.load_selected_draft();
                    self.operation_message = format!("“{}”已保存。", item.name);
                }
            }
            "screenease.profile.apply"
            | "screenease.effect.apply"
            | "screenease.effect.brightness.increase"
            | "screenease.effect.brightness.decrease"
            | "screenease.effect.temperature.increase"
            | "screenease.effect.temperature.decrease"
            | "screenease.profile.apply-long-read"
            | "screenease.profile.apply-low-blue-evening" => {
                self.apply_effect_response(obj);
            }
            "screenease.effect.status" => {
                self.effect = EffectView::from_obj(obj);
                self.target_display_id = self.effect.display_id.clone();
            }
            "screenease.effect.disable" => {
                self.apply_disable_response(obj);
            }
            "screenease.effect.toggle" => {
                if obj.contains_key("displayReset") {
                    self.apply_disable_response(obj);
                } else {
                    self.apply_effect_response(obj);
                }
            }
            "screenease.schedule.configure" => {
                self.load_schedule(obj);
                if let Some(eff) = obj.get("effect").and_then(Value::as_object) {
                    self.effect = EffectView::from_obj(eff);
                }
                self.operation_message = "日夜值与自动切换时间已保存。".to_owned();
            }
            "screenease.reminder.configure" => {
                if let Some(settings) = obj.get("settings").and_then(Value::as_object) {
                    self.load_reminder_settings(settings);
                }
                if let Some(state) = obj.get("state").and_then(Value::as_object) {
                    self.load_reminder_state(state, now_elapsed);
                }
                self.reminder_message = "提醒设置已保存。".to_owned();
            }
            "screenease.reminder.status"
            | "screenease.reminder.start"
            | "screenease.reminder.pause"
            | "screenease.reminder.resume"
            | "screenease.reminder.reset" => {
                self.load_reminder_state(obj, now_elapsed);
                self.reminder_message = match command {
                    "screenease.reminder.start" => "本轮专注已开始。".to_owned(),
                    "screenease.reminder.pause" => "计时已暂停。".to_owned(),
                    "screenease.reminder.resume" => "计时已继续。".to_owned(),
                    "screenease.reminder.reset" => "计时已重置。".to_owned(),
                    _ => self.reminder_message.clone(),
                };
            }
            "screenease.overlay.status"
            | "screenease.overlay.configure"
            | "screenease.overlay.toggle" => {
                self.load_overlay(obj);
                if command != "screenease.overlay.status" {
                    let status_text = self.overlay_runtime.status_text(self.overlay_enabled);
                    self.overlay_message = if self.overlay_runtime.state.eq_ignore_ascii_case("failed")
                    {
                        format!("遮罩设置已保存；运行失败：{}", self.overlay_runtime.message)
                    } else {
                        format!("遮罩设置已应用：{status_text}。")
                    };
                }
            }
            "screenease.native-writer.status" => {
                self.load_native_writer(obj);
            }
            "screenease.rules.status" => {
                self.rules = parse_rules(obj.get("rules"));
            }
            "screenease.hotkeys.status"
            | "screenease.hotkeys.sync"
            | "screenease.hotkeys.configure" => {
                if let Some(hotkeys) = obj.get("hotkeys") {
                    self.hotkeys = parse_hotkeys(Some(hotkeys));
                }
                self.hotkeys_need_sync = read_bool(obj, "needsSync", false);
                if let Some(rev) = obj.get("revision").and_then(Value::as_u64) {
                    self.settings_revision = rev;
                }
                if command == "screenease.hotkeys.configure" {
                    self.hotkeys_dirty = false;
                    self.hotkey_message = if self.hotkeys_need_sync {
                        "快捷键已保存，等待宿主注册。".to_owned()
                    } else {
                        "快捷键已保存并同步。".to_owned()
                    };
                } else if command == "screenease.hotkeys.sync" {
                    self.hotkey_message = "快捷键状态已刷新。".to_owned();
                }
            }
            "screenease.legacy.import" => {
                if let Some(rev) = obj.get("revision").and_then(Value::as_u64) {
                    self.settings_revision = rev;
                }
                self.load_settings_values(obj);
                if let Some(rt) = obj.get("overlayRuntime").and_then(Value::as_object) {
                    self.overlay_runtime = OverlayRuntimeView::from_obj(rt);
                }
                self.drafts.clear();
                self.hotkeys_dirty = false;
                self.load_selected_draft();
                self.legacy_message = format!(
                    "已导入 {} 个模式，并刷新日夜计划、提醒和过渡设置。",
                    self.profiles.len()
                );
            }
            "screenease.display.reset" => {
                let success = read_bool(obj, "success", true);
                let message = read_str(obj, "message");
                self.operation_message = if success {
                    format!("显示器伽马已复位：{message}")
                } else {
                    format!("显示器伽马复位失败：{message}")
                };
            }
            _ => {}
        }
    }

    fn load_full_status(&mut self, obj: &Map<String, Value>, now_elapsed: Duration) {
        self.displays = parse_displays(obj.get("displays"));
        self.profiles = parse_profiles(obj.get("profiles"));
        self.sort_profiles();
        self.rules = parse_rules(obj.get("rules"));
        if let Some(nw) = obj.get("nativeHost").and_then(Value::as_object) {
            self.load_native_writer(nw);
        }
        if let Some(eff) = obj.get("effect").and_then(Value::as_object) {
            self.effect = EffectView::from_obj(eff);
            self.target_display_id = self.effect.display_id.clone();
        }
        if let Some(schedule) = obj.get("schedule").and_then(Value::as_object) {
            self.load_schedule(schedule);
        }
        if let Some(rem) = obj.get("reminder").and_then(Value::as_object) {
            self.load_reminder_settings(rem);
        }
        if let Some(rem_state) = obj.get("reminderState").and_then(Value::as_object) {
            self.load_reminder_state(rem_state, now_elapsed);
        }
        if let Some(adv) = obj.get("advanced").and_then(Value::as_object) {
            self.load_advanced(adv);
        }
        if let Some(ov) = obj.get("overlay").and_then(Value::as_object) {
            self.load_overlay(ov);
        }
        if let Some(hotkeys) = obj.get("hotkeys") {
            self.hotkeys = parse_hotkeys(Some(hotkeys));
            self.hotkeys_dirty = false;
        }
        self.hotkeys_need_sync = read_bool(obj, "hotkeysNeedSync", false);
        self.is_night = read_bool(obj, "isNight", false);
        if let Some(rev) = obj.get("settingsRevision").and_then(Value::as_u64) {
            self.settings_revision = rev;
        }
        self.service_active = read_bool(obj, "serviceActive", false);
        self.state_recovery = read_str(obj, "stateRecovery");

        let preferred = if !self.effect.profile_id.is_empty() {
            self.effect.profile_id.clone()
        } else {
            read_str(obj, "activeProfileId")
        };
        if self.selected_profile_id.is_empty()
            || !self
                .profiles
                .iter()
                .any(|p| p.id.eq_ignore_ascii_case(&self.selected_profile_id))
        {
            self.selected_profile_id = preferred;
        }
        self.ensure_selected_profile();
    }

    fn load_settings_values(&mut self, values: &Map<String, Value>) {
        if let Some(profiles) = values.get("profiles") {
            self.profiles = parse_profiles(Some(profiles));
            self.sort_profiles();
        }
        if let Some(rules) = values.get("rules") {
            self.rules = parse_rules(Some(rules));
        }
        if let Some(schedule) = values.get("schedule").and_then(Value::as_object) {
            self.load_schedule(schedule);
        }
        if let Some(reminder) = values.get("reminder").and_then(Value::as_object) {
            self.load_reminder_settings(reminder);
        }
        if let Some(adv) = values.get("advanced").and_then(Value::as_object) {
            self.load_advanced(adv);
        }
        if let Some(eff) = values.get("effect").and_then(Value::as_object) {
            self.effect = EffectView::from_obj(eff);
            self.target_display_id = self.effect.display_id.clone();
        }
        if let Some(ov) = values.get("overlay").and_then(Value::as_object) {
            self.overlay_enabled = read_bool(ov, "enabled", self.overlay_enabled);
            self.overlay_opacity_percent =
                read_i32(ov, "opacityPercent", 18).clamp(0, MAX_OVERLAY_OPACITY).to_string();
            self.overlay_color_hex = normalize_color_hex(ov.get("colorHex").and_then(Value::as_str));
        }
        if let Some(hotkeys) = values.get("hotkeys") {
            self.hotkeys = parse_hotkeys(Some(hotkeys));
        }
        let active = read_str(values, "activeProfileId");
        if !active.is_empty() {
            self.selected_profile_id = active;
        }
        self.ensure_selected_profile();
    }

    fn apply_effect_response(&mut self, obj: &Map<String, Value>) {
        if let Some(eff) = obj.get("effect").and_then(Value::as_object) {
            self.effect = EffectView::from_obj(eff);
            self.target_display_id = self.effect.display_id.clone();
        }
        if let Some(nw) = obj.get("nativeHost").and_then(Value::as_object) {
            self.load_native_writer(nw);
        }
        if let Some(prof) = obj.get("profile")
            && let Some(item) = ProfileItem::from_value(prof)
            && !self
                .profiles
                .iter()
                .any(|p| p.id.eq_ignore_ascii_case(&item.id))
        {
            self.profiles.push(item);
            self.sort_profiles();
        }
        self.update_plan_summary(obj);
        if !self.effect.profile_id.is_empty() {
            self.selected_profile_id = self.effect.profile_id.clone();
            self.load_selected_draft();
        }
        self.operation_message = if self.native_writer.available {
            format!(
                "已应用：{} K / {}%。",
                self.effect.color_temperature_kelvin, self.effect.brightness_percent
            )
        } else {
            "已应用逻辑状态；当前会话未写入显示器硬件。".to_owned()
        };
    }

    fn apply_disable_response(&mut self, obj: &Map<String, Value>) {
        self.effect = EffectView::from_obj(obj);
        let reset = obj.get("displayReset").and_then(Value::as_object);
        let attempted = reset.is_some_and(|r| read_bool(r, "attempted", false));
        let succeeded = reset.is_none_or(|r| read_bool(r, "success", true));
        let message = reset.map(|r| read_str(r, "message")).unwrap_or_default();
        self.operation_message = if attempted && !succeeded {
            format!("护眼逻辑已关闭；显示器硬件复位失败：{message}")
        } else if attempted {
            "护眼模式已关闭，显示器硬件已复位。".to_owned()
        } else {
            "护眼模式已关闭。".to_owned()
        };
    }

    fn load_native_writer(&mut self, obj: &Map<String, Value>) {
        self.native_writer = NativeWriterView {
            available: read_bool(obj, "available", false),
            state: {
                let s = read_str(obj, "state");
                if s.is_empty() { "unknown".to_owned() } else { s }
            },
            message: read_str(obj, "message"),
        };
    }

    fn load_schedule(&mut self, obj: &Map<String, Value>) {
        self.use_night_values = read_bool(obj, "useNightValues", true);
        self.use_schedule = read_bool(obj, "useSchedule", false);
        self.sunrise = {
            let s = read_str(obj, "sunrise");
            if s.is_empty() { "07:00".to_owned() } else { s }
        };
        self.sunset = {
            let s = read_str(obj, "sunset");
            if s.is_empty() { "19:00".to_owned() } else { s }
        };
        if !self.use_night_values {
            self.editing_night = false;
        }
    }

    fn load_reminder_settings(&mut self, obj: &Map<String, Value>) {
        self.reminder_enabled = read_bool(obj, "enabled", false);
        self.auto_start_next = read_bool(obj, "autoStartNext", false);
        self.focus_minutes = read_i32(obj, "focusMinutes", 25).clamp(1, 240).to_string();
        self.short_break_minutes = read_i32(obj, "shortBreakMinutes", 5).clamp(1, 120).to_string();
        self.long_break_minutes = read_i32(obj, "longBreakMinutes", 15).clamp(1, 240).to_string();
        self.long_break_interval = read_i32(obj, "longBreakInterval", 4).clamp(1, 12).to_string();
    }

    fn load_reminder_state(&mut self, obj: &Map<String, Value>, now_elapsed: Duration) {
        let next = ReminderStateView::from_obj(obj);
        if next.ends_at != self.reminder_state.ends_at || !next.is_running() {
            self.refreshed_expired_ends_at = None;
        }
        self.reminder_state = next;
        self.reminder_recorded_at = Some(now_elapsed);
    }

    fn load_advanced(&mut self, obj: &Map<String, Value>) {
        self.smooth_transitions = read_bool(obj, "smoothTransitions", true);
        self.transition_duration_ms = read_i32(obj, "transitionDurationMs", 2000)
            .clamp(0, MAX_TRANSITION_MS)
            .to_string();
    }

    fn load_overlay(&mut self, obj: &Map<String, Value>) {
        if let Some(settings) = obj.get("settings").and_then(Value::as_object) {
            self.overlay_enabled = read_bool(settings, "enabled", false);
            self.overlay_opacity_percent = read_i32(settings, "opacityPercent", 18)
                .clamp(0, MAX_OVERLAY_OPACITY)
                .to_string();
            self.overlay_color_hex =
                normalize_color_hex(settings.get("colorHex").and_then(Value::as_str));
        }
        if let Some(runtime) = obj.get("runtime").and_then(Value::as_object) {
            self.overlay_runtime = OverlayRuntimeView::from_obj(runtime);
        }
    }

    fn update_plan_summary(&mut self, obj: &Map<String, Value>) {
        let Some(actions) = obj
            .get("expectedChange")
            .and_then(|v| v.get("actions"))
            .and_then(Value::as_array)
        else {
            return;
        };
        let target = read_str(obj, "targetDisplayId");
        let is_night = read_bool(obj, "isNightValue", false);
        let period = if is_night { "夜间值" } else { "日间值" };
        if actions.is_empty() {
            self.plan_summary = format!("预览目标 {target}（{period}）：当前无匹配显示器。");
        } else {
            let lines: Vec<String> = actions
                .iter()
                .filter_map(Value::as_object)
                .map(|a| {
                    format!(
                        "{}: {} K / {}%",
                        read_str(a, "displayName"),
                        read_i32(a, "colorTemperature", 0),
                        read_i32(a, "brightness", 0)
                    )
                })
                .collect();
            self.plan_summary = format!("预览（{period}）：{}", lines.join("；"));
        }
    }

    fn sort_profiles(&mut self) {
        self.profiles.sort_by(|a, b| {
            profile_sort_order(&a.id)
                .cmp(&profile_sort_order(&b.id))
                .then_with(|| a.name.cmp(&b.name))
        });
    }

    fn ensure_selected_profile(&mut self) {
        if let Some(profile) = self
            .profiles
            .iter()
            .find(|p| p.id.eq_ignore_ascii_case(&self.selected_profile_id))
            .or_else(|| self.profiles.first())
        {
            self.selected_profile_id = profile.id.clone();
            self.load_selected_draft();
        }
    }

    fn selected_profile(&self) -> Option<&ProfileItem> {
        self.profiles
            .iter()
            .find(|p| p.id.eq_ignore_ascii_case(&self.selected_profile_id))
    }

    fn current_draft(&self) -> Option<ProfileItem> {
        let base = self.selected_profile()?;
        Some(self.drafts.get(&base.id).cloned().unwrap_or_else(|| base.clone()))
    }

    fn load_selected_draft(&mut self) {
        let Some(draft) = self.current_draft() else {
            return;
        };
        self.loading_draft = true;
        self.mode_name = draft.name;
        if self.editing_night {
            self.kelvin = f64::from(draft.night_color_temperature.clamp(2500, 6500));
            self.brightness = f64::from(draft.night_brightness.clamp(10, 100));
        } else {
            self.kelvin = f64::from(draft.color_temperature.clamp(2500, 6500));
            self.brightness = f64::from(draft.brightness.clamp(10, 100));
        }
        self.loading_draft = false;
    }

    fn capture_draft(&mut self) {
        if self.loading_draft {
            return;
        }
        let Some(original) = self.selected_profile().cloned() else {
            return;
        };
        let mut draft = self
            .drafts
            .get(&original.id)
            .cloned()
            .unwrap_or_else(|| original.clone());
        draft.name = self.mode_name.clone();
        let rounded_k = ((self.kelvin / 100.0).round() * 100.0).clamp(2500.0, 6500.0) as i32;
        let rounded_b = self.brightness.round().clamp(10.0, 100.0) as i32;
        if self.editing_night {
            draft.night_color_temperature = rounded_k;
            draft.night_brightness = rounded_b;
        } else {
            draft.color_temperature = rounded_k;
            draft.brightness = rounded_b;
        }
        if draft == original {
            self.drafts.remove(&original.id);
        } else {
            self.drafts.insert(original.id, draft);
        }
    }

    fn live_remaining_seconds(&self, now_elapsed: Duration) -> i64 {
        if self.reminder_state.phase == "paused" {
            return i64::from(self.reminder_state.paused_remaining_seconds.unwrap_or(0).max(0));
        }
        if !self.reminder_state.is_running() {
            return 0;
        }
        let elapsed_secs = self
            .reminder_recorded_at
            .map(|start| now_elapsed.saturating_sub(start).as_secs() as i64)
            .unwrap_or(0);
        (self.reminder_state.remaining_seconds - elapsed_secs).max(0)
    }

    fn connection_text(&self) -> &'static str {
        let has_usable = self.displays.iter().any(DisplayItem::is_usable);
        if !has_usable {
            "未检测到显示器"
        } else if self.native_writer.available {
            "已连接"
        } else {
            "已连接 · 当前会话只读"
        }
    }

    fn eye_care_status_text(&self) -> &'static str {
        if self.native_writer.available {
            if self.effect.enabled {
                "护眼已开启"
            } else {
                "护眼已关闭"
            }
        } else if self.effect.enabled {
            "护眼逻辑已开启 · 硬件当前只读"
        } else {
            "护眼已关闭 · 硬件当前只读"
        }
    }

    fn eye_care_action_label(&self) -> &'static str {
        if self.effect.enabled {
            "关闭护眼"
        } else {
            "开启护眼"
        }
    }

    fn schedule_status_text(&self) -> String {
        if !self.use_schedule {
            "自动切换已关闭".to_owned()
        } else if self.use_night_values {
            let period = if self.is_night {
                "当前为夜间时段"
            } else {
                "当前为日间时段"
            };
            format!("自动切换：{}–{} 使用夜间值（{period}）", self.sunset, self.sunrise)
        } else {
            "自动切换已启用；夜间值当前关闭".to_owned()
        }
    }

    fn apply_current_cmd(&self) -> (String, Value) {
        (
            "screenease.effect.apply".to_owned(),
            json!({
                "colorTemperatureKelvin": self.kelvin.round() as i32,
                "brightnessPercent": self.brightness.round() as i32,
                "displayId": self.target_display_id,
                "hardwareWrite": self.native_writer.available,
            }),
        )
    }

    fn build_hotkeys_payload(&self) -> Result<Value, String> {
        let mut items = Vec::with_capacity(self.hotkeys.len());
        let mut seen = HashSet::new();
        for hk in &self.hotkeys {
            let gesture = hk.gesture.trim();
            if hk.enabled {
                if gesture.is_empty() {
                    return Err(format!("“{}”启用时必须填写快捷键组合。", hk.title));
                }
                let lower = gesture.to_ascii_lowercase();
                if !seen.insert(lower) {
                    return Err(format!("快捷键“{gesture}”存在重复绑定。"));
                }
            }
            items.push(json!({
                "id": hk.id,
                "gesture": gesture,
                "enabled": hk.enabled,
            }));
        }
        Ok(json!({ "hotkeys": items }))
    }

    fn step_mode_selection(&mut self, delta: isize) -> Option<(String, Value)> {
        if self.profiles.is_empty() {
            return None;
        }
        let len = self.profiles.len() as isize;
        let current_idx = self
            .profiles
            .iter()
            .position(|p| p.id.eq_ignore_ascii_case(&self.selected_profile_id))
            .unwrap_or(0) as isize;
        let next_idx = (current_idx + delta).rem_euclid(len) as usize;
        let profile_id = self.profiles[next_idx].id.clone();
        self.selected_profile_id = profile_id.clone();
        self.load_selected_draft();
        Some((
            "screenease.profile.apply".to_owned(),
            json!({
                "profileId": profile_id,
                "displayId": self.target_display_id,
                "hardwareWrite": self.native_writer.available,
            }),
        ))
    }

    fn handle_keyboard_shortcuts(
        &mut self,
        ui: &mut Ui<'_>,
        busy: bool,
        emit: &mut Option<(String, Value)>,
    ) {
        if busy || emit.is_some() {
            return;
        }
        // F5 refreshes status even before initial data is loaded.
        if ui.shortcut_pressed(Shortcut::new(Key::F5)) {
            *emit = Some(("screenease.status.summary".to_owned(), json!({})));
            return;
        }
        // Escape collapses the topmost open optional section (unless a popup claimed Escape).
        if ui.key_pressed(Key::Escape) {
            if self.diagnostics_open {
                self.diagnostics_open = false;
                return;
            }
            if self.advanced_open {
                self.advanced_open = false;
                return;
            }
            if self.schedule_open {
                self.schedule_open = false;
                return;
            }
        }
        if !self.has_data {
            return;
        }
        // Match tool.json `allowInTextInput: true` for Mod+Enter apply.
        if ui.input().shortcuts.contains(&Shortcut::command(Key::Enter)) {
            *emit = Some(self.apply_current_cmd());
            return;
        }
        if ui.shortcut_pressed(Shortcut::command('s')) {
            let id = if self.selected_profile_id.is_empty() {
                self.next_custom_profile_id()
            } else {
                self.selected_profile_id.clone()
            };
            match self.build_save_profile_args(id) {
                Ok(args) => *emit = Some(("screenease.profile.save".to_owned(), args)),
                Err(msg) => self.operation_message = msg,
            }
            return;
        }
        if ui.shortcut_pressed(Shortcut::command('z')) {
            if self.drafts.remove(&self.selected_profile_id).is_some() {
                self.load_selected_draft();
                self.operation_message =
                    "已恢复当前模式的已保存值；显示器效果未改变。".to_owned();
            }
            return;
        }
        if ui.shortcut_pressed(Shortcut::command('e')) {
            *emit = Some(self.toggle_eye_care_cmd());
            return;
        }
        if ui.shortcut_pressed(Shortcut::command('n')) {
            let id = self.next_custom_profile_id();
            match self.build_save_profile_args(id) {
                Ok(args) => *emit = Some(("screenease.profile.save".to_owned(), args)),
                Err(msg) => self.operation_message = msg,
            }
            return;
        }
        if ui.shortcut_pressed(Shortcut::command('o').shift()) {
            *emit = Some(("screenease.overlay.toggle".to_owned(), json!({})));
            return;
        }
        if ui.shortcut_pressed(Shortcut::command('d').shift()) {
            self.diagnostics_open = !self.diagnostics_open;
            return;
        }
        if ui.shortcut_pressed(Shortcut::command('a').shift()) {
            self.advanced_open = !self.advanced_open;
            return;
        }
        if ui.shortcut_pressed(Shortcut::command('t').shift()) {
            self.schedule_open = !self.schedule_open;
            return;
        }
        if ui.shortcut_pressed(Shortcut::command('p').shift()) {
            let cmd = match self.reminder_state.phase.as_str() {
                "work" | "short-break" | "long-break" => "screenease.reminder.pause",
                "paused" => "screenease.reminder.resume",
                _ => "screenease.reminder.start",
            };
            *emit = Some((cmd.to_owned(), json!({})));
            return;
        }
        if ui.shortcut_pressed(Shortcut::new(Key::Up).alt().shift()) {
            *emit = Some((
                "screenease.effect.brightness.increase".to_owned(),
                json!({}),
            ));
            return;
        }
        if ui.shortcut_pressed(Shortcut::new(Key::Down).alt().shift()) {
            *emit = Some((
                "screenease.effect.brightness.decrease".to_owned(),
                json!({}),
            ));
            return;
        }
        if ui.shortcut_pressed(Shortcut::new(Key::Right).alt().shift()) {
            *emit = Some((
                "screenease.effect.temperature.increase".to_owned(),
                json!({}),
            ));
            return;
        }
        if ui.shortcut_pressed(Shortcut::new(Key::Left).alt().shift()) {
            *emit = Some((
                "screenease.effect.temperature.decrease".to_owned(),
                json!({}),
            ));
            return;
        }
        if ui.shortcut_pressed(Shortcut::command('[')) {
            *emit = self.step_mode_selection(-1);
            return;
        }
        if ui.shortcut_pressed(Shortcut::command(']')) {
            *emit = self.step_mode_selection(1);
        }
    }

    fn next_custom_profile_id(&self) -> String {
        for i in 1..u32::MAX {
            let candidate = format!("custom-{i}");
            if !self
                .profiles
                .iter()
                .any(|p| p.id.eq_ignore_ascii_case(&candidate))
            {
                return candidate;
            }
        }
        "custom-new".to_owned()
    }

    fn build_save_profile_args(&self, id: String) -> Result<Value, String> {
        let name = self.mode_name.trim();
        if name.is_empty() {
            return Err("模式名称不能为空。".to_owned());
        }
        let draft = self.current_draft().unwrap_or(ProfileItem {
            id: id.clone(),
            name: name.to_owned(),
            brightness: self.brightness.round().clamp(10.0, 100.0) as i32,
            color_temperature: ((self.kelvin / 100.0).round() * 100.0).clamp(2500.0, 6500.0) as i32,
            night_brightness: self.brightness.round().clamp(10.0, 100.0) as i32,
            night_color_temperature: ((self.kelvin / 100.0).round() * 100.0).clamp(2500.0, 6500.0)
                as i32,
        });
        Ok(json!({
            "id": id,
            "name": name,
            "brightness": draft.brightness,
            "colorTemperature": draft.color_temperature,
            "nightBrightness": draft.night_brightness,
            "nightColorTemperature": draft.night_color_temperature,
        }))
    }

    fn build_reminder_args(&self) -> Result<Value, String> {
        let focus = parse_bounded_i32(&self.focus_minutes, 1, 240);
        let short_break = parse_bounded_i32(&self.short_break_minutes, 1, 120);
        let long_break = parse_bounded_i32(&self.long_break_minutes, 1, 240);
        let interval = parse_bounded_i32(&self.long_break_interval, 1, 12);
        match (focus, short_break, long_break, interval) {
            (Some(f), Some(s), Some(l), Some(i)) => Ok(json!({
                "enabled": self.reminder_enabled,
                "autoStartNext": self.auto_start_next,
                "focusMinutes": f,
                "shortBreakMinutes": s,
                "longBreakMinutes": l,
                "longBreakInterval": i,
            })),
            _ => Err("请检查提醒范围：专注 1–240 分钟，短休 1–120 分钟，长休 1–240 分钟，长休间隔 1–12 轮。".to_owned()),
        }
    }

    fn toggle_eye_care_cmd(&self) -> (String, Value) {
        if self.effect.enabled {
            ("screenease.effect.disable".to_owned(), json!({}))
        } else {
            (
                "screenease.effect.apply".to_owned(),
                json!({
                    "colorTemperatureKelvin": self.kelvin.round() as i32,
                    "brightnessPercent": self.brightness.round() as i32,
                    "displayId": self.target_display_id,
                    "hardwareWrite": self.native_writer.available,
                }),
            )
        }
    }

    // =========================================================================
    // UI rendering sections
    // =========================================================================

    fn render_status_bar(
        &mut self,
        ui: &mut Ui<'_>,
        busy: bool,
        emit: &mut Option<(String, Value)>,
    ) {
        let t = ui.theme();
        let connected = self.displays.iter().any(DisplayItem::is_usable);
        let dot_color = if connected && self.native_writer.available {
            t.success
        } else if connected {
            t.warning
        } else {
            t.muted_foreground
        };
        let summary = if self.has_data {
            format!(
                "{} K / {}%",
                self.effect.color_temperature_kelvin, self.effect.brightness_percent
            )
        } else {
            "-".to_owned()
        };

        ui.row()
            .w_fill()
            .px(12)
            .py(8)
            .gap(10)
            .items_center()
            .bg_surface()
            .bordered()
            .rounded_md()
            .children(|ui| {
                ui.row().size(8, 8).rounded_full().bg(dot_color);
                ui.text(self.connection_text()).text_sm().muted();
                if self.service_active {
                    ui.badge("服务运行中").success();
                }
                if busy {
                    ui.spinner().size(14);
                    ui.text("处理中…").text_sm().muted();
                }
                ui.spacer();
                ui.text(summary).font_bold().tabular_nums(true);
                if ui
                    .button("刷新")
                    .icon(IconName::Refresh)
                    .outline()
                    .small()
                    .disabled(busy)
                    .clicked()
                {
                    *emit = Some(("screenease.status.summary".to_owned(), json!({})));
                }
            });
    }

    fn render_empty_or_loading(
        &mut self,
        ui: &mut Ui<'_>,
        busy: bool,
        emit: &mut Option<(String, Value)>,
    ) {
        ui.card().children(|ui| {
            ui.column().w_fill().items_center().py(28).gap(12).children(|ui| {
                if busy {
                    ui.spinner().size(20);
                    ui.text("正在加载显示与护眼配置…").muted();
                } else {
                    let muted = ui.theme().muted_foreground;
                    ui.icon(IconName::Monitor).size(28).text_color(muted);
                    ui.text("尚未加载 ScreenEase 状态").font_semibold();
                    ui.text("点击下方按钮读取当前显示器、护眼模式与提醒配置。")
                        .text_sm()
                        .muted();
                }
                if ui
                    .button("刷新状态")
                    .icon(IconName::Refresh)
                    .primary()
                    .disabled(busy)
                    .clicked()
                {
                    *emit = Some(("screenease.status.summary".to_owned(), json!({})));
                }
            });
        });
    }

    fn render_mode_sidebar(
        &mut self,
        ui: &mut Ui<'_>,
        busy: bool,
        compact_horizontal: bool,
        emit: &mut Option<(String, Value)>,
    ) {
        let status_text = self.eye_care_status_text();
        let action_label = self.eye_care_action_label();
        let editing_night = self.editing_night;
        let selected_id = self.selected_profile_id.clone();
        let target_display = self.target_display_id.clone();
        let hw_available = self.native_writer.available;
        let profiles = self.profiles.clone();

        ui.column()
            .w_fill()
            .when_fill(!compact_horizontal)
            .p(10)
            .gap(8)
            .bg_surface()
            .bordered()
            .rounded_lg()
            .children(|ui| {
                ui.column().w_fill().gap(2).children(|ui| {
                    ui.text("模式").font_bold();
                    ui.text(status_text).text_sm().muted();
                });

                let picked = if compact_horizontal {
                    render_mode_list(ui, &profiles, &selected_id, editing_night, true, busy)
                } else {
                    ui.scroll()
                        .w_fill()
                        .h_fill()
                        .children(|ui| {
                            render_mode_list(ui, &profiles, &selected_id, editing_night, false, busy)
                        })
                };

                if let Some(profile_id) = picked {
                    self.selected_profile_id = profile_id.clone();
                    self.load_selected_draft();
                    *emit = Some((
                        "screenease.profile.apply".to_owned(),
                        json!({
                            "profileId": profile_id,
                            "displayId": target_display,
                            "hardwareWrite": hw_available,
                        }),
                    ));
                }

                let toggle_btn = ui
                    .button(action_label)
                    .icon(if self.effect.enabled {
                        IconName::EyeOff
                    } else {
                        IconName::Eye
                    })
                    .w_fill()
                    .disabled(busy);
                let toggle_btn = if self.effect.enabled {
                    toggle_btn.outline()
                } else {
                    toggle_btn.primary()
                };
                if toggle_btn.clicked() {
                    *emit = Some(self.toggle_eye_care_cmd());
                }
            });
    }

    fn render_hero_banner(
        &mut self,
        ui: &mut Ui<'_>,
        busy: bool,
        emit: &mut Option<(String, Value)>,
    ) {
        let t = ui.theme();
        let mode_label = if !self.mode_name.trim().is_empty() {
            self.mode_name.clone()
        } else {
            self.selected_profile()
                .map(|p| p.name.clone())
                .unwrap_or_else(|| "护眼工作区".to_owned())
        };
        let status = self.eye_care_status_text();
        let action_label = self.eye_care_action_label();

        ui.row()
            .w_fill()
            .px(16)
            .py(12)
            .gap(12)
            .items_center()
            .bg(t.accent)
            .rounded_lg()
            .children(|ui| {
                ui.column().w_fill().gap(2).text_color(t.accent_foreground).children(|ui| {
                    ui.text(mode_label).text_size(16).font_bold().text_color(t.accent_foreground);
                    ui.text(status)
                        .text_sm()
                        .text_color(t.accent_foreground.alpha(0.85));
                });
                if ui
                    .button(action_label)
                    .outline()
                    .disabled(busy)
                    .clicked()
                {
                    *emit = Some(self.toggle_eye_care_cmd());
                }
            });
    }

    fn render_eye_care_card(
        &mut self,
        ui: &mut Ui<'_>,
        busy: bool,
        emit: &mut Option<(String, Value)>,
    ) {
        let has_draft = self.drafts.contains_key(&self.selected_profile_id);
        let period_label = if self.editing_night {
            "夜间值"
        } else {
            "日间值"
        };
        let kelvin_text = format!("{} K", self.kelvin.round() as i32);
        let brightness_text = format!("{}%", self.brightness.round() as i32);
        let schedule_summary = self.schedule_status_text();
        let displays = self.displays.clone();

        ui.card().children(|ui| {
            ui.row().w_fill().justify_between().items_center().children(|ui| {
                ui.row().gap(6).items_center().children(|ui| {
                    ui.icon(if self.editing_night {
                        IconName::Moon
                    } else {
                        IconName::Sun
                    })
                    .size(16);
                    ui.heading("护眼调节");
                });
                ui.badge(period_label).primary();
            });

            if has_draft {
                ui.row()
                    .w_fill()
                    .px(10)
                    .py(6)
                    .gap(8)
                    .items_center()
                    .bg_muted()
                    .rounded_md()
                    .children(|ui| {
                        ui.text("当前模式有未保存修改；切换模式或日夜编辑不会丢失。")
                            .text_sm()
                            .muted()
                            .w_fill();
                        if ui
                            .button("撤销")
                            .icon(IconName::Undo)
                            .outline()
                            .small()
                            .disabled(busy)
                            .clicked()
                        {
                            self.drafts.remove(&self.selected_profile_id);
                            self.load_selected_draft();
                            self.operation_message =
                                "已恢复当前模式的已保存值；显示器效果未改变。".to_owned();
                        }
                    });
            }

            // Target display selector when multiple monitors exist
            if displays.len() > 1 {
                ui.flow().w_fill().gap(6).items_center().children(|ui| {
                    ui.text("目标显示器").text_sm().muted();
                    let all_sel = self.target_display_id.eq_ignore_ascii_case("all");
                    let btn = ui.button("全部显示器").small().disabled(busy);
                    if (if all_sel { btn.primary() } else { btn.outline() }).clicked() {
                        self.target_display_id = "all".to_owned();
                    }
                    for d in displays.iter().filter(|d| d.is_usable()) {
                        let sel = self.target_display_id.eq_ignore_ascii_case(&d.id);
                        let label = if d.primary {
                            format!("{}（主）", d.name)
                        } else {
                            d.name.clone()
                        };
                        let btn = ui.button(label).small().disabled(busy);
                        if (if sel { btn.primary() } else { btn.outline() }).clicked() {
                            self.target_display_id = d.id.clone();
                        }
                    }
                });
            }

            // Color temperature slider + quick steps
            ui.row().w_fill().gap(8).items_center().children(|ui| {
                ui.text("色温").w(44);
                if ui
                    .slider(&mut self.kelvin, DEFAULT_MIN_UI_KELVIN..=DEFAULT_MAX_UI_KELVIN)
                    .step(100.0)
                    .w_fill()
                    .disabled(busy)
                    .changed()
                {
                    self.capture_draft();
                }
                ui.text(kelvin_text)
                    .w(60)
                    .font_semibold()
                    .tabular_nums(true);
            });
            ui.row().w_fill().gap(6).children(|ui| {
                ui.spacer();
                if ui
                    .button("-250 K")
                    .outline()
                    .small()
                    .disabled(busy)
                    .clicked()
                {
                    *emit = Some(("screenease.effect.temperature.decrease".to_owned(), json!({})));
                }
                if ui
                    .button("+250 K")
                    .outline()
                    .small()
                    .disabled(busy)
                    .clicked()
                {
                    *emit = Some(("screenease.effect.temperature.increase".to_owned(), json!({})));
                }
            });

            // Brightness slider + quick steps
            ui.row().w_fill().gap(8).items_center().children(|ui| {
                ui.text("亮度").w(44);
                if ui
                    .slider(
                        &mut self.brightness,
                        DEFAULT_MIN_UI_BRIGHTNESS..=DEFAULT_MAX_UI_BRIGHTNESS,
                    )
                    .step(1.0)
                    .w_fill()
                    .disabled(busy)
                    .changed()
                {
                    self.capture_draft();
                }
                ui.text(brightness_text)
                    .w(60)
                    .font_semibold()
                    .tabular_nums(true);
            });
            ui.row().w_fill().gap(6).children(|ui| {
                ui.spacer();
                if ui.button("-5%").outline().small().disabled(busy).clicked() {
                    *emit = Some(("screenease.effect.brightness.decrease".to_owned(), json!({})));
                }
                if ui.button("+5%").outline().small().disabled(busy).clicked() {
                    *emit = Some(("screenease.effect.brightness.increase".to_owned(), json!({})));
                }
            });

            ui.separator();

            // Collapsible day/night schedule
            let mut schedule_open = self.schedule_open;
            ui.collapsible("日夜自动切换")
                .open(&mut schedule_open)
                .children(|ui| {
                    ui.column()
                        .w_fill()
                        .p(10)
                        .gap(8)
                        .bg_muted()
                        .rounded_md()
                        .children(|ui| {
                            ui.flow().w_fill().gap(12).children(|ui| {
                                if ui
                                    .checkbox(&mut self.use_night_values, "启用夜间值")
                                    .disabled(busy)
                                    .changed()
                                    && !self.use_night_values
                                {
                                    self.editing_night = false;
                                    self.load_selected_draft();
                                }
                                if ui
                                    .checkbox(&mut self.editing_night, "编辑夜间值")
                                    .disabled(busy || !self.use_night_values)
                                    .changed()
                                {
                                    self.load_selected_draft();
                                }
                                ui.checkbox(&mut self.use_schedule, "按时间自动切换")
                                    .disabled(busy);
                            });
                            ui.row().w_fill().gap(8).items_end().children(|ui| {
                                ui.column().w_fill().gap(4).children(|ui| {
                                    ui.text("日出").text_sm().muted();
                                    ui.text_input(&mut self.sunrise)
                                        .placeholder("07:00")
                                        .small()
                                        .mono()
                                        .disabled(busy);
                                });
                                ui.column().w_fill().gap(4).children(|ui| {
                                    ui.text("日落").text_sm().muted();
                                    ui.text_input(&mut self.sunset)
                                        .placeholder("19:00")
                                        .small()
                                        .mono()
                                        .disabled(busy);
                                });
                                if ui
                                    .button("保存时间表")
                                    .outline()
                                    .small()
                                    .disabled(busy)
                                    .clicked()
                                {
                                    if let (Some((sr_h, sr_m)), Some((ss_h, ss_m))) =
                                        (parse_hhmm(&self.sunrise), parse_hhmm(&self.sunset))
                                    {
                                        let sr = format!("{sr_h:02}:{sr_m:02}");
                                        let ss = format!("{ss_h:02}:{ss_m:02}");
                                        self.sunrise = sr.clone();
                                        self.sunset = ss.clone();
                                        *emit = Some((
                                            "screenease.schedule.configure".to_owned(),
                                            json!({
                                                "useNightValues": self.use_night_values,
                                                "useSchedule": self.use_schedule,
                                                "sunrise": sr,
                                                "sunset": ss,
                                            }),
                                        ));
                                    } else {
                                        self.operation_message =
                                            "日出和日落时间须使用 HH:mm 格式。".to_owned();
                                    }
                                }
                            });
                            ui.text(schedule_summary).text_sm().muted();
                        });
                });
            self.schedule_open = schedule_open;

            // Mode name + save / new
            ui.column().w_fill().gap(4).children(|ui| {
                ui.text("模式名称").text_sm().muted();
                ui.row().w_fill().gap(6).items_center().children(|ui| {
                    if ui
                        .text_input(&mut self.mode_name)
                        .placeholder("输入模式名称")
                        .w_fill()
                        .small()
                        .disabled(busy)
                        .changed()
                    {
                        self.capture_draft();
                    }
                    if ui
                        .button("保存")
                        .icon(IconName::Save)
                        .primary()
                        .small()
                        .disabled(busy)
                        .clicked()
                    {
                        let id = if self.selected_profile_id.is_empty() {
                            self.next_custom_profile_id()
                        } else {
                            self.selected_profile_id.clone()
                        };
                        match self.build_save_profile_args(id) {
                            Ok(args) => *emit = Some(("screenease.profile.save".to_owned(), args)),
                            Err(msg) => self.operation_message = msg,
                        }
                    }
                    if ui
                        .button("新增")
                        .icon(IconName::Plus)
                        .outline()
                        .small()
                        .disabled(busy)
                        .clicked()
                    {
                        let id = self.next_custom_profile_id();
                        match self.build_save_profile_args(id) {
                            Ok(args) => *emit = Some(("screenease.profile.save".to_owned(), args)),
                            Err(msg) => self.operation_message = msg,
                        }
                    }
                });
            });

            // Primary apply button
            ui.row().w_fill().gap(8).items_center().children(|ui| {
                if ui
                    .button("应用当前调节")
                    .icon(IconName::Check)
                    .primary()
                    .disabled(busy)
                    .clicked()
                {
                    *emit = Some((
                        "screenease.effect.apply".to_owned(),
                        json!({
                            "colorTemperatureKelvin": self.kelvin.round() as i32,
                            "brightnessPercent": self.brightness.round() as i32,
                            "displayId": self.target_display_id,
                            "hardwareWrite": self.native_writer.available,
                        }),
                    ));
                }
                if ui
                    .button("切换护眼")
                    .outline()
                    .disabled(busy)
                    .clicked()
                {
                    *emit = Some(("screenease.effect.toggle".to_owned(), json!({})));
                }
            });

            if !self.operation_message.is_empty() {
                ui.text(&self.operation_message).text_sm().muted();
            }
        });
    }

    fn render_reminder_card(
        &mut self,
        ui: &mut Ui<'_>,
        busy: bool,
        live_remaining: i64,
        emit: &mut Option<(String, Value)>,
    ) {
        let phase = self.reminder_state.phase.clone();
        let status_label = self.reminder_state.status_label();
        let remaining_text = if phase == "stopped" {
            "-".to_owned()
        } else {
            format_countdown(live_remaining)
        };
        let rounds_text = self.reminder_state.completed_work_sessions.to_string();
        let can_start = !busy && phase == "stopped";
        let can_pause = !busy && matches!(phase.as_str(), "work" | "short-break" | "long-break");
        let can_resume = !busy && phase == "paused";
        let can_reset = !busy && phase != "stopped";

        ui.card().children(|ui| {
            ui.row().gap(6).items_center().children(|ui| {
                ui.icon(IconName::Timer).size(16);
                ui.heading("休息提醒");
            });

            // Metrics strip
            ui.grid_cols(3).gap(8).children(|ui| {
                ui.column().gap(2).children(|ui| {
                    ui.text("状态").text_sm().muted();
                    ui.text(status_label).text_size(16).font_bold();
                });
                ui.column().gap(2).children(|ui| {
                    ui.text("剩余").text_sm().muted();
                    ui.text(remaining_text)
                        .text_size(16)
                        .font_bold()
                        .tabular_nums(true);
                });
                ui.column().gap(2).children(|ui| {
                    ui.text("次数").text_sm().muted();
                    ui.text(rounds_text)
                        .text_size(16)
                        .font_bold()
                        .tabular_nums(true);
                });
            });

            // Quick presets
            ui.column().w_fill().gap(4).children(|ui| {
                ui.text("快捷方案").text_sm().muted();
                ui.flow().w_fill().gap(6).children(|ui| {
                    for preset in REMINDER_PRESETS {
                        if ui
                            .button(preset.name)
                            .outline()
                            .small()
                            .disabled(busy)
                            .tooltip("填写这一组时长并立即保存提醒设置")
                            .clicked()
                        {
                            self.apply_preset_fields(*preset);
                            if let Ok(args) = self.build_reminder_args() {
                                self.reminder_message =
                                    format!("已应用“{}”，正在保存提醒设置。", preset.name);
                                *emit = Some(("screenease.reminder.configure".to_owned(), args));
                            }
                        }
                    }
                });
            });

            // Timer controls
            ui.flow().w_fill().gap(6).children(|ui| {
                if ui
                    .button("开始")
                    .icon(IconName::Play)
                    .primary()
                    .small()
                    .disabled(!can_start)
                    .clicked()
                {
                    *emit = Some(("screenease.reminder.start".to_owned(), json!({})));
                }
                if ui
                    .button("暂停")
                    .icon(IconName::Pause)
                    .outline()
                    .small()
                    .disabled(!can_pause)
                    .clicked()
                {
                    *emit = Some(("screenease.reminder.pause".to_owned(), json!({})));
                }
                if ui
                    .button("继续")
                    .icon(IconName::Play)
                    .outline()
                    .small()
                    .disabled(!can_resume)
                    .clicked()
                {
                    *emit = Some(("screenease.reminder.resume".to_owned(), json!({})));
                }
                if ui
                    .button("重置")
                    .icon(IconName::RotateCcw)
                    .outline()
                    .small()
                    .disabled(!can_reset)
                    .clicked()
                {
                    *emit = Some(("screenease.reminder.reset".to_owned(), json!({})));
                }
            });

            ui.separator();

            ui.flow().w_fill().gap(14).children(|ui| {
                ui.checkbox(&mut self.reminder_enabled, "启用提醒")
                    .disabled(busy);
                ui.checkbox(&mut self.auto_start_next, "自动开始下一轮")
                    .disabled(busy);
            });

            ui.grid_cols(2).gap(8).children(|ui| {
                ui.column().gap(4).children(|ui| {
                    ui.text("专注分钟（1–240）").text_sm().muted();
                    ui.text_input(&mut self.focus_minutes)
                        .small()
                        .mono()
                        .disabled(busy);
                });
                ui.column().gap(4).children(|ui| {
                    ui.text("短休分钟（1–120）").text_sm().muted();
                    ui.text_input(&mut self.short_break_minutes)
                        .small()
                        .mono()
                        .disabled(busy);
                });
                ui.column().gap(4).children(|ui| {
                    ui.text("长休分钟（1–240）").text_sm().muted();
                    ui.text_input(&mut self.long_break_minutes)
                        .small()
                        .mono()
                        .disabled(busy);
                });
                ui.column().gap(4).children(|ui| {
                    ui.text("长休间隔（1–12）").text_sm().muted();
                    ui.text_input(&mut self.long_break_interval)
                        .small()
                        .mono()
                        .disabled(busy);
                });
            });

            ui.row().w_fill().gap(8).items_center().children(|ui| {
                if ui
                    .button("保存提醒设置")
                    .icon(IconName::Save)
                    .outline()
                    .small()
                    .disabled(busy)
                    .clicked()
                {
                    match self.build_reminder_args() {
                        Ok(args) => *emit = Some(("screenease.reminder.configure".to_owned(), args)),
                        Err(msg) => self.reminder_message = msg,
                    }
                }
            });

            if !self.reminder_message.is_empty() {
                ui.text(&self.reminder_message).text_sm().muted();
            }
        });
    }

    fn render_advanced_section(
        &mut self,
        ui: &mut Ui<'_>,
        busy: bool,
        emit: &mut Option<(String, Value)>,
    ) {
        let overlay_status = self.overlay_runtime.status_text(self.overlay_enabled);
        let overlay_windows = format!("{} 个显示窗口", self.overlay_runtime.window_count);
        let overlay_detail = if !self.overlay_runtime.message.is_empty() {
            if self.overlay_runtime.enabled {
                format!(
                    "{}（{}% · {}）",
                    self.overlay_runtime.message,
                    self.overlay_runtime.opacity_percent,
                    self.overlay_runtime.color_hex
                )
            } else {
                self.overlay_runtime.message.clone()
            }
        } else {
            format!(
                "当前设置：{}% · {}",
                self.overlay_opacity_percent, self.overlay_color_hex
            )
        };
        let hotkey_count = format!("{} 个快捷键动作", self.hotkeys.len());
        let hotkey_summary = {
            let attention = self.hotkeys.iter().filter(|h| h.has_attention()).count();
            let enabled = self.hotkeys.iter().filter(|h| h.enabled).count();
            if attention > 0 {
                format!("{attention} 个快捷键需要处理")
            } else if enabled == 0 {
                "快捷键均未启用".to_owned()
            } else {
                format!("{enabled} 个快捷键已启用")
            }
        };
        let hotkeys_empty = self.hotkeys.is_empty();

        let mut advanced_open = self.advanced_open;
        ui.collapsible("高级护眼设置")
            .open(&mut advanced_open)
            .children(|ui| {
                ui.grid(280).gap(12).items_start().children(|ui| {
                    // Smooth transitions
                    ui.card().children(|ui| {
                        ui.row().gap(6).items_center().children(|ui| {
                            ui.icon(IconName::Settings).size(15);
                            ui.text("平滑过渡").font_semibold();
                        });
                        ui.text("保留原 ScreenEase 的过渡参数；显示驱动按原实现立即应用。")
                            .text_sm()
                            .muted();
                        ui.checkbox(&mut self.smooth_transitions, "启用平滑过渡")
                            .disabled(busy);
                        ui.row().w_fill().gap(8).items_end().children(|ui| {
                            ui.column().w_fill().gap(4).children(|ui| {
                                ui.text("过渡时长（毫秒，0–120000）").text_sm().muted();
                                ui.text_input(&mut self.transition_duration_ms)
                                    .placeholder("2000")
                                    .small()
                                    .mono()
                                    .disabled(busy);
                            });
                            if ui
                                .button("保存过渡设置")
                                .outline()
                                .small()
                                .disabled(busy)
                                .clicked()
                            {
                                if let Some(ms) =
                                    parse_bounded_i32(&self.transition_duration_ms, 0, MAX_TRANSITION_MS)
                                {
                                    *emit = Some((
                                        "screenease.settings.update".to_owned(),
                                        json!({
                                            "expectedRevision": self.settings_revision,
                                            "patch": {
                                                "advanced": {
                                                    "smoothTransitions": self.smooth_transitions,
                                                    "transitionDurationMs": ms,
                                                }
                                            }
                                        }),
                                    ));
                                } else {
                                    self.advanced_message =
                                        "过渡时长须为 0–120000 毫秒。".to_owned();
                                }
                            }
                        });
                        if !self.advanced_message.is_empty() {
                            ui.text(&self.advanced_message).text_sm().muted();
                        }
                    });

                    // Soft overlay
                    ui.card().children(|ui| {
                        ui.text("柔光遮罩").font_semibold();
                        ui.text("在每台显示器上创建鼠标穿透的顶层暖色遮罩。")
                            .text_sm()
                            .muted();
                        ui.grid_cols(2).gap(8).children(|ui| {
                            ui.column().gap(2).children(|ui| {
                                ui.text("运行状态").text_sm().muted();
                                ui.text(overlay_status).font_semibold();
                            });
                            ui.column().gap(2).children(|ui| {
                                ui.text("窗口").text_sm().muted();
                                ui.text(overlay_windows).font_semibold();
                            });
                        });
                        ui.checkbox(&mut self.overlay_enabled, "启用柔光遮罩")
                            .disabled(busy);
                        ui.grid_cols(2).gap(8).children(|ui| {
                            ui.column().gap(4).children(|ui| {
                                ui.text("不透明度（0–95）").text_sm().muted();
                                ui.text_input(&mut self.overlay_opacity_percent)
                                    .placeholder("18")
                                    .small()
                                    .mono()
                                    .disabled(busy);
                            });
                            ui.column().gap(4).children(|ui| {
                                ui.text("颜色（#RRGGBB）").text_sm().muted();
                                ui.text_input(&mut self.overlay_color_hex)
                                    .placeholder("#FFC98A")
                                    .small()
                                    .mono()
                                    .disabled(busy);
                            });
                        });
                        ui.row().gap(6).children(|ui| {
                            if ui
                                .button("应用遮罩设置")
                                .outline()
                                .small()
                                .disabled(busy)
                                .clicked()
                            {
                                let color = self.overlay_color_hex.trim().to_ascii_uppercase();
                                match parse_bounded_i32(
                                    &self.overlay_opacity_percent,
                                    0,
                                    MAX_OVERLAY_OPACITY,
                                ) {
                                    None => {
                                        self.overlay_message =
                                            "遮罩不透明度须为 0–95。".to_owned();
                                    }
                                    Some(_) if !is_rgb_hex(&color) => {
                                        self.overlay_message =
                                            "遮罩颜色须使用 #RRGGBB 格式。".to_owned();
                                    }
                                    Some(opacity) => {
                                        self.overlay_color_hex = color.clone();
                                        *emit = Some((
                                            "screenease.overlay.configure".to_owned(),
                                            json!({
                                                "enabled": self.overlay_enabled,
                                                "opacityPercent": opacity,
                                                "colorHex": color,
                                            }),
                                        ));
                                    }
                                }
                            }
                            if ui
                                .button("切换遮罩")
                                .outline()
                                .small()
                                .disabled(busy)
                                .clicked()
                            {
                                *emit = Some(("screenease.overlay.toggle".to_owned(), json!({})));
                            }
                        });
                        ui.text(overlay_detail).text_sm().muted();
                        if !self.overlay_message.is_empty() {
                            ui.text(&self.overlay_message).text_sm().muted();
                        }
                    });

                    // Legacy CareUEyes INI import
                    ui.card().children(|ui| {
                        ui.row().gap(6).items_center().children(|ui| {
                            ui.icon(IconName::Upload).size(15);
                            ui.text("导入 CareUEyes").font_semibold();
                        });
                        ui.text("导入 INI 中的模式、日夜计划、休息提醒和过渡设置。")
                            .text_sm()
                            .muted();
                        ui.row().w_fill().gap(6).items_center().children(|ui| {
                            ui.text_input(&mut self.legacy_ini_path)
                                .placeholder("C:\\path\\to\\CareUEyes.ini")
                                .w_fill()
                                .small()
                                .mono()
                                .disabled(busy);
                            if ui
                                .button("导入")
                                .outline()
                                .small()
                                .disabled(busy)
                                .clicked()
                            {
                                let path = self.legacy_ini_path.trim().trim_matches('"').to_owned();
                                if path.is_empty() {
                                    self.legacy_message =
                                        "请输入 CareUEyes INI 文件路径。".to_owned();
                                } else {
                                    *emit = Some((
                                        "screenease.legacy.import".to_owned(),
                                        json!({ "path": path }),
                                    ));
                                }
                            }
                        });
                        ui.text("导入会替换 ScreenEase 当前模式和相关计划。")
                            .text_sm()
                            .muted();
                        if !self.legacy_message.is_empty() {
                            ui.text(&self.legacy_message).text_sm().muted();
                        }
                    });

                    // Hotkey configuration & runtime diagnostics
                    ui.card().children(|ui| {
                        ui.row().w_fill().gap(8).items_center().children(|ui| {
                            ui.row().gap(6).items_center().w_fill().children(|ui| {
                                ui.icon(IconName::Keyboard).size(15);
                                ui.text("快捷键").font_semibold();
                            });
                            if self.hotkeys_need_sync {
                                ui.badge("待同步").warning();
                            }
                        });
                        ui.text(hotkey_summary).text_sm().muted();
                        ui.text(hotkey_count).text_sm().muted();
                        if hotkeys_empty {
                            ui.text("点击刷新获取快捷键配置。").text_sm().muted();
                            if ui
                                .button("读取配置")
                                .outline()
                                .small()
                                .disabled(busy)
                                .clicked()
                            {
                                *emit = Some(("screenease.hotkeys.status".to_owned(), json!({})));
                            }
                        } else {
                            let mut changed = false;
                            ui.column().w_fill().gap(6).children(|ui| {
                                for hk in &mut self.hotkeys {
                                    let status = hk.status_text();
                                    let state_lower = hk.state.trim().to_ascii_lowercase();
                                    let enabled = hk.enabled;
                                    let title = hk.title.clone();
                                    let command_id = hk.command_id.clone();
                                    let default_gesture = hk.default_gesture.clone();
                                    let message = hk.message.clone();
                                    ui.key(&hk.id, |ui| {
                                        ui.row().w_fill().gap(6).items_center().children(|ui| {
                                            if ui
                                                .checkbox(&mut hk.enabled, title.as_str())
                                                .disabled(busy)
                                                .tooltip(command_id.as_str())
                                                .changed()
                                            {
                                                changed = true;
                                            }
                                            ui.spacer();
                                            if ui
                                                .text_input(&mut hk.gesture)
                                                .placeholder(default_gesture.as_str())
                                                .w(128)
                                                .small()
                                                .mono()
                                                .disabled(busy)
                                                .changed()
                                            {
                                                changed = true;
                                            }
                                            let badge = ui.badge(status);
                                            let badge = if !enabled {
                                                badge
                                            } else if matches!(
                                                state_lower.as_str(),
                                                "conflict" | "failed" | "error"
                                            ) {
                                                badge.danger()
                                            } else if matches!(
                                                state_lower.as_str(),
                                                "registered" | "ok"
                                            ) {
                                                badge.success()
                                            } else {
                                                badge.warning()
                                            };
                                            if !message.is_empty() {
                                                badge.tooltip(message.as_str());
                                            }
                                        });
                                    });
                                }
                            });
                            if changed {
                                self.hotkeys_dirty = true;
                            }
                            ui.flow().w_fill().gap(6).children(|ui| {
                                if ui
                                    .button("保存快捷键")
                                    .icon(IconName::Save)
                                    .primary()
                                    .small()
                                    .disabled(busy || !self.hotkeys_dirty)
                                    .clicked()
                                {
                                    match self.build_hotkeys_payload() {
                                        Ok(args) => {
                                            *emit = Some((
                                                "screenease.hotkeys.configure".to_owned(),
                                                args,
                                            ));
                                        }
                                        Err(msg) => self.hotkey_message = msg,
                                    }
                                }
                                if ui
                                    .button("重新同步")
                                    .icon(IconName::Refresh)
                                    .outline()
                                    .small()
                                    .disabled(busy)
                                    .clicked()
                                {
                                    *emit = Some(("screenease.hotkeys.sync".to_owned(), json!({})));
                                }
                            });
                            if !self.hotkey_message.is_empty() {
                                ui.text(&self.hotkey_message).text_sm().muted();
                            }
                        }
                    });
                });
            });
        self.advanced_open = advanced_open;
    }

    fn render_diagnostics_section(
        &mut self,
        ui: &mut Ui<'_>,
        busy: bool,
        emit: &mut Option<(String, Value)>,
    ) {
        let has_usable = self.displays.iter().any(DisplayItem::is_usable);
        let writer_label = if self.native_writer.available {
            "硬件调节可用"
        } else if has_usable {
            "当前会话无法访问显示器硬件"
        } else {
            "等待显示器连接"
        };
        let writer_detail = if self.native_writer.available {
            "色温和亮度调节会写入当前显示器。"
        } else if has_usable {
            "你仍可编辑和保存模式。返回本地桌面后，再尝试应用到显示器。"
        } else {
            "连接显示器后，ScreenEase 会重新检测可用的调节能力。"
        };
        let writer_code = format!("状态代码：{}", normalize_writer_state(&self.native_writer.state));
        let display_count_text = if self.displays.len() == 1 {
            "1 台显示器".to_owned()
        } else {
            format!("{} 台显示器", self.displays.len())
        };
        let displays = self.displays.clone();
        let rules = self.rules.clone();
        let active_profile_id = self.selected_profile_id.clone();

        let mut diagnostics_open = self.diagnostics_open;
        ui.collapsible("诊断")
            .open(&mut diagnostics_open)
            .children(|ui| {
                ui.card().children(|ui| {
                    ui.grid(280).gap(12).items_start().children(|ui| {
                        ui.column().w_fill().gap(6).children(|ui| {
                            ui.row().gap(6).items_center().children(|ui| {
                                ui.icon(if self.native_writer.available {
                                    IconName::ShieldCheck
                                } else {
                                    IconName::Info
                                })
                                .size(15);
                                ui.text("显示器硬件调节").font_semibold();
                            });
                            ui.text(writer_label).font_bold();
                            ui.text(writer_detail).text_sm().muted();
                            ui.text(writer_code).text_sm().mono().muted();
                            if !self.native_writer.message.is_empty() {
                                ui.text(&self.native_writer.message).text_sm().muted();
                            }
                            ui.flow().gap(6).children(|ui| {
                                if ui
                                    .button("检测写入能力")
                                    .outline()
                                    .small()
                                    .disabled(busy)
                                    .clicked()
                                {
                                    *emit = Some((
                                        "screenease.native-writer.status".to_owned(),
                                        json!({}),
                                    ));
                                }
                                if ui
                                    .button("恢复默认伽马")
                                    .outline()
                                    .small()
                                    .disabled(busy)
                                    .clicked()
                                {
                                    *emit =
                                        Some(("screenease.display.reset".to_owned(), json!({})));
                                }
                            });
                        });

                        ui.column().w_fill().gap(6).children(|ui| {
                            ui.row().gap(6).items_center().children(|ui| {
                                ui.icon(IconName::Monitor).size(15);
                                ui.text("显示器").font_semibold();
                            });
                            ui.text(display_count_text).font_bold();
                            if displays.is_empty() {
                                ui.text("暂未检测到可用显示器。").text_sm().muted();
                            } else {
                                for d in &displays {
                                    ui.key(&d.id, |ui| {
                                        ui.column()
                                            .w_fill()
                                            .p(8)
                                            .gap(4)
                                            .bg_muted()
                                            .rounded_md()
                                            .children(|ui| {
                                                ui.row().w_fill().gap(8).items_center().children(
                                                    |ui| {
                                                        ui.text(&d.name)
                                                            .font_semibold()
                                                            .w_fill()
                                                            .truncate();
                                                        ui.badge(if d.primary {
                                                            "主屏"
                                                        } else {
                                                            "副屏"
                                                        });
                                                    },
                                                );
                                                ui.text(d.detail_zh()).text_sm().mono().muted();
                                                if ui
                                                    .button("预览当前模式")
                                                    .outline()
                                                    .small()
                                                    .disabled(busy)
                                                    .clicked()
                                                {
                                                    *emit = Some((
                                                        "screenease.profile.plan".to_owned(),
                                                        json!({
                                                            "profileId": active_profile_id,
                                                            "displayId": d.id,
                                                        }),
                                                    ));
                                                }
                                            });
                                    });
                                }
                            }
                        });
                    });

                    if !self.plan_summary.is_empty() {
                        ui.separator();
                        ui.text(&self.plan_summary).text_sm().muted();
                    }

                    if !rules.is_empty() {
                        ui.separator();
                        ui.text("规则").font_semibold();
                        ui.flow().w_fill().gap(8).children(|ui| {
                            for r in &rules {
                                let label = format!(
                                    "{} -> {} ({})",
                                    r.id,
                                    if r.profile_name.is_empty() {
                                        &r.profile_id
                                    } else {
                                        &r.profile_name
                                    },
                                    r.condition
                                );
                                if r.enabled {
                                    ui.badge(label).success();
                                } else {
                                    ui.badge(label);
                                }
                            }
                        });
                    }

                    ui.separator();
                    ui.text("页面快捷键").font_semibold();
                    ui.flow().w_fill().gap(8).children(|ui| {
                        for hint in UI_SHORTCUT_HINTS {
                            ui.row().gap(4).items_center().children(|ui| {
                                ui.kbd(hint.display_key);
                                ui.text(hint.label).text_sm().muted();
                            });
                        }
                    });
                });
            });
        self.diagnostics_open = diagnostics_open;
    }

    fn apply_preset_fields(&mut self, preset: ReminderPreset) {
        self.focus_minutes = preset.focus_minutes.to_string();
        self.short_break_minutes = preset.short_break_minutes.to_string();
        self.long_break_minutes = preset.long_break_minutes.to_string();
        self.long_break_interval = preset.long_break_interval.to_string();
    }
}

// Helper trait to keep conditional sizing concise.
trait ContainerExt {
    fn when_fill(self, fill: bool) -> Self;
}

impl ContainerExt for cpui::Container<'_, '_> {
    fn when_fill(self, fill: bool) -> Self {
        if fill { self.h_fill() } else { self }
    }
}

fn render_mode_list(
    ui: &mut Ui<'_>,
    profiles: &[ProfileItem],
    selected_id: &str,
    editing_night: bool,
    compact_horizontal: bool,
    busy: bool,
) -> Option<String> {
    let mut picked: Option<String> = None;
    if compact_horizontal {
        ui.flow().w_fill().gap(6).children(|ui| {
            for profile in profiles {
                let is_sel = profile.id.eq_ignore_ascii_case(selected_id);
                let label = format!("{} · {}", profile.name, profile.values_text(editing_night));
                let btn = ui.button(label).small().disabled(busy);
                let btn = if is_sel { btn.primary() } else { btn.outline() };
                if btn.clicked() {
                    picked = Some(profile.id.clone());
                }
            }
        });
    } else {
        ui.column().w_fill().gap(2).children(|ui| {
            for profile in profiles {
                let mut next = selected_id.to_owned();
                let name = profile.name.clone();
                let vals = profile.values_text(editing_night);
                let resp = ui.key(&profile.id, |ui| {
                    ui.sidebar_item(&mut next, profile.id.clone(), name)
                        .badge(vals)
                        .disabled(busy)
                        .response()
                });
                if !busy && (resp.changed() || resp.clicked()) {
                    picked = Some(profile.id.clone());
                }
            }
        });
    }
    picked
}

fn parse_profiles(value: Option<&Value>) -> Vec<ProfileItem> {
    value
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(ProfileItem::from_value).collect())
        .unwrap_or_default()
}

fn parse_displays(value: Option<&Value>) -> Vec<DisplayItem> {
    value
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(DisplayItem::from_value).collect())
        .unwrap_or_default()
}

fn parse_rules(value: Option<&Value>) -> Vec<RuleView> {
    value
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_object)
                .map(|obj| RuleView {
                    id: read_str(obj, "id"),
                    profile_id: read_str(obj, "profileId"),
                    profile_name: read_str(obj, "profileName"),
                    enabled: read_bool(obj, "enabled", false),
                    condition: read_str(obj, "condition"),
                })
                .filter(|r| !r.id.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

fn parse_hotkeys(value: Option<&Value>) -> Vec<HotkeyView> {
    let mut saved: HashMap<String, &Map<String, Value>> = HashMap::new();
    if let Some(items) = value.and_then(Value::as_array) {
        for obj in items.iter().filter_map(Value::as_object) {
            let id = read_str(obj, "id");
            if !id.is_empty() {
                saved.insert(id.to_ascii_lowercase(), obj);
            }
        }
    }
    HOTKEY_DEFINITIONS
        .iter()
        .map(|def| {
            let key = def.id.to_ascii_lowercase();
            let (gesture, enabled, state, message) = if let Some(obj) = saved.get(&key) {
                let enabled = read_bool(obj, "enabled", false);
                let g = read_str(obj, "gesture");
                let state = {
                    let s = read_str(obj, "state");
                    if !s.is_empty() {
                        s
                    } else if enabled {
                        "pending".to_owned()
                    } else {
                        "disabled".to_owned()
                    }
                };
                let message = read_str(obj, "message");
                (
                    if g.is_empty() {
                        def.default_gesture.to_owned()
                    } else {
                        g
                    },
                    enabled,
                    state,
                    message,
                )
            } else {
                (
                    def.default_gesture.to_owned(),
                    false,
                    "disabled".to_owned(),
                    String::new(),
                )
            };
            HotkeyView {
                id: def.id.to_owned(),
                title: def.title.to_owned(),
                command_id: def.command_id.to_owned(),
                gesture,
                default_gesture: def.default_gesture.to_owned(),
                enabled,
                state,
                message,
            }
        })
        .collect()
}

fn normalize_writer_state(state: &str) -> &'static str {
    match state.trim().to_ascii_lowercase().as_str() {
        "ready" => "ready",
        "enabled" => "enabled",
        "disabled" => "disabled",
        "unsupported" => "unsupported",
        "unavailable" => "unavailable",
        "remote-session" => "remote-session",
        "write-failed" => "write-failed",
        _ => "unknown",
    }
}

fn parse_bounded_i32(raw: &str, min: i32, max: i32) -> Option<i32> {
    let val = raw.trim().parse::<i32>().ok()?;
    if (min..=max).contains(&val) {
        Some(val)
    } else {
        None
    }
}

fn read_str(obj: &Map<String, Value>, key: &str) -> String {
    match obj.get(key) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

fn read_i32(obj: &Map<String, Value>, key: &str, fallback: i32) -> i32 {
    match obj.get(key) {
        Some(Value::Number(n)) => n
            .as_i64()
            .and_then(|v| i32::try_from(v).ok())
            .or_else(|| n.as_f64().map(|v| v.round() as i32))
            .unwrap_or(fallback),
        Some(Value::String(s)) => s.trim().parse::<i32>().unwrap_or(fallback),
        _ => fallback,
    }
}

fn read_bool(obj: &Map<String, Value>, key: &str, fallback: bool) -> bool {
    match obj.get(key) {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => s.trim().parse::<bool>().unwrap_or(fallback),
        _ => fallback,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_initial_snapshot_triggers_single_read_without_writes() {
        let mut page = Page::default();
        assert!(!page.has_data);
        assert!(!page.initial_query_sent);
        page.apply_snapshot(&json!({}), Duration::ZERO);
        assert!(!page.has_data);
        assert!(page.profiles.is_empty());
    }

    #[test]
    fn page_syncs_status_and_preserves_mode_draft_across_period_toggle() {
        let mut page = Page::default();
        let snapshot = json!({
            "_command": "screenease.status.summary",
            "activeProfileId": "long-read",
            "settingsRevision": 4,
            "displays": [{
                "id": "DISP1",
                "name": "Primary",
                "state": "connected",
                "width": 1920,
                "height": 1080,
                "refreshRateHz": 60,
                "orientation": "landscape",
                "primary": true,
                "detail": "Bounds 0,0 1920x1080; test"
            }],
            "profiles": [{
                "id": "long-read",
                "name": "长读柔光",
                "brightness": 85,
                "colorTemperature": 5000,
                "nightBrightness": 75,
                "nightColorTemperature": 4200
            }],
            "nativeHost": { "available": false, "state": "remote-session", "message": "Remote" },
            "effect": {
                "enabled": true,
                "profileId": "long-read",
                "colorTemperatureKelvin": 5000,
                "brightnessPercent": 85,
                "isNightValue": false,
                "hardwareWrite": false,
                "displayId": "all"
            },
            "schedule": {
                "useNightValues": true,
                "useSchedule": false,
                "sunrise": "07:00",
                "sunset": "19:00"
            },
            "reminder": {
                "enabled": false,
                "autoStartNext": false,
                "focusMinutes": 25,
                "shortBreakMinutes": 5,
                "longBreakMinutes": 15,
                "longBreakInterval": 4
            },
            "reminderState": {
                "phase": "stopped",
                "completedWorkSessions": 0,
                "remainingSeconds": 0
            },
            "advanced": { "smoothTransitions": true, "transitionDurationMs": 2000 },
            "overlay": {
                "settings": { "enabled": false, "opacityPercent": 18, "colorHex": "#FFC98A" },
                "runtime": { "enabled": false, "opacityPercent": 0, "colorHex": "#FFC98A", "windowCount": 0, "state": "hidden", "message": "" }
            }
        });
        page.apply_snapshot(&snapshot, Duration::from_secs(10));
        assert!(page.has_data);
        assert_eq!(page.settings_revision, 4);
        assert_eq!(page.mode_name, "长读柔光");
        assert_eq!(page.kelvin as i32, 5000);
        assert_eq!(page.brightness as i32, 85);
        assert_eq!(page.connection_text(), "已连接 · 当前会话只读");

        // Edit day draft, switch to night preview, verify night values load without losing day draft.
        page.kelvin = 4600.0;
        page.capture_draft();
        assert!(page.drafts.contains_key("long-read"));
        page.editing_night = true;
        page.load_selected_draft();
        assert_eq!(page.kelvin as i32, 4200);
        assert_eq!(page.brightness as i32, 75);
        page.editing_night = false;
        page.load_selected_draft();
        assert_eq!(page.kelvin as i32, 4600);
    }

    #[test]
    fn reminder_validation_matches_legacy_bounds() {
        let mut page = Page::default();
        page.focus_minutes = "240".to_owned();
        page.short_break_minutes = "120".to_owned();
        page.long_break_minutes = "240".to_owned();
        page.long_break_interval = "12".to_owned();
        assert!(page.build_reminder_args().is_ok());

        page.focus_minutes = "241".to_owned();
        assert!(page.build_reminder_args().is_err());
    }

    #[test]
    fn reminder_countdown_ticks_without_polling_when_stopped() {
        let mut page = Page::default();
        page.apply_snapshot(
            &json!({
                "_command": "screenease.reminder.start",
                "phase": "work",
                "endsAt": "2026-12-26T05:00:00Z",
                "completedWorkSessions": 0,
                "remainingSeconds": 1500
            }),
            Duration::from_secs(10),
        );
        assert_eq!(page.live_remaining_seconds(Duration::from_secs(10)), 1500);
        assert_eq!(page.live_remaining_seconds(Duration::from_secs(22)), 1488);
    }

    #[test]
    fn offscreen_renders_empty_and_loaded_views() {
        struct Harness {
            page: Page,
            snapshot: Value,
            emitted: Vec<(String, Value)>,
        }
        impl cpui::App for Harness {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                if let Some(action) = self.page.show(ui, &self.snapshot) {
                    self.emitted.push(action);
                }
            }
        }
        let Ok(mut target) = cpui::Offscreen::new(1120.0, 720.0, 1.0) else {
            return;
        };
        let mut ctx = cpui::Context::new(cpui::Theme::light());
        let mut app = Harness {
            page: Page::default(),
            snapshot: json!({}),
            emitted: Vec::new(),
        };
        ctx.frame(&mut target, &mut app);
        let commands: Vec<&str> = app.emitted.iter().map(|(c, _)| c.as_str()).collect();
        assert_eq!(commands, ["screenease.status.summary"]);
        // Second frame with empty snapshot must not re-emit the initial read.
        app.emitted.clear();
        ctx.frame(&mut target, &mut app);
        assert!(app.emitted.is_empty());
    }

    #[test]
    fn initial_read_runs_once_with_busy_or_command_snapshots() {
        struct Harness {
            page: Page,
            snapshot: Value,
            emitted: Vec<(String, Value)>,
        }
        impl cpui::App for Harness {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                if let Some(action) = self.page.show(ui, &self.snapshot) {
                    self.emitted.push(action);
                }
            }
        }
        let Ok(mut target) = cpui::Offscreen::new(1120.0, 720.0, 1.0) else {
            return;
        };

        // Busy and metadata-only `_command` snapshots must not mark data loaded or emit while busy.
        let mut ctx = cpui::Context::new(cpui::Theme::light());
        let mut app = Harness {
            page: Page::default(),
            snapshot: json!({ "_busy": true }),
            emitted: Vec::new(),
        };
        ctx.frame(&mut target, &mut app);
        assert!(app.emitted.is_empty());
        assert!(!app.page.has_data);
        assert!(!app.page.initial_query_sent);

        app.snapshot = json!({
            "_command": "screenease.status.summary",
            "_busy": true,
        });
        ctx.frame(&mut target, &mut app);
        assert!(app.emitted.is_empty());
        assert!(!app.page.has_data);
        assert!(!app.page.initial_query_sent);

        // Once busy clears with no payload, the initial read fires exactly once.
        app.snapshot = json!({ "_busy": false });
        ctx.frame(&mut target, &mut app);
        let commands: Vec<&str> = app.emitted.iter().map(|(c, _)| c.as_str()).collect();
        assert_eq!(commands, ["screenease.status.summary"]);
        assert!(app.page.initial_query_sent);

        app.emitted.clear();
        ctx.frame(&mut target, &mut app);
        assert!(app.emitted.is_empty());

        // When shell completes its own in-flight summary, no duplicate read is emitted.
        let mut ctx = cpui::Context::new(cpui::Theme::light());
        let mut app = Harness {
            page: Page::default(),
            snapshot: json!({
                "_command": "screenease.status.summary",
                "_busy": true,
            }),
            emitted: Vec::new(),
        };
        ctx.frame(&mut target, &mut app);
        assert!(app.emitted.is_empty());
        assert!(!app.page.has_data);

        app.snapshot = loaded_status_snapshot();
        ctx.frame(&mut target, &mut app);
        assert!(app.emitted.is_empty());
        assert!(app.page.has_data);
        assert!(!app.page.initial_query_sent);

        // Metadata-only error snapshot does not mark data loaded; clearing error reads once.
        let mut ctx = cpui::Context::new(cpui::Theme::light());
        let mut app = Harness {
            page: Page::default(),
            snapshot: json!({
                "_command": "screenease.status.summary",
                "_error": "offline",
            }),
            emitted: Vec::new(),
        };
        ctx.frame(&mut target, &mut app);
        assert!(app.emitted.is_empty());
        assert!(!app.page.has_data);
        assert!(!app.page.initial_query_sent);

        app.snapshot = json!({});
        ctx.frame(&mut target, &mut app);
        let commands: Vec<&str> = app.emitted.iter().map(|(c, _)| c.as_str()).collect();
        assert_eq!(commands, ["screenease.status.summary"]);

        app.emitted.clear();
        ctx.frame(&mut target, &mut app);
        assert!(app.emitted.is_empty());
    }

    fn loaded_status_snapshot() -> Value {
        json!({
            "_command": "screenease.status.summary",
            "activeProfileId": "long-read",
            "settingsRevision": 4,
            "isNight": true,
            "hotkeysNeedSync": false,
            "serviceActive": true,
            "displays": [{
                "id": "DISP1",
                "name": "Primary",
                "state": "connected",
                "width": 1920,
                "height": 1080,
                "refreshRateHz": 60,
                "orientation": "landscape",
                "primary": true,
                "detail": "Bounds 0,0 1920x1080; test"
            }, {
                "id": "DISP2",
                "name": "External",
                "state": "connected",
                "width": 2560,
                "height": 1440,
                "refreshRateHz": 120,
                "orientation": "landscape",
                "primary": false,
                "detail": "Bounds 1920,0 2560x1440; test"
            }],
            "profiles": [
                {
                    "id": "day-office",
                    "name": "日间办公",
                    "brightness": 100,
                    "colorTemperature": 6500,
                    "nightBrightness": 90,
                    "nightColorTemperature": 5000
                },
                {
                    "id": "long-read",
                    "name": "长读柔光",
                    "brightness": 85,
                    "colorTemperature": 5000,
                    "nightBrightness": 75,
                    "nightColorTemperature": 4200
                },
                {
                    "id": "low-blue-evening",
                    "name": "夜间低蓝",
                    "brightness": 75,
                    "colorTemperature": 3700,
                    "nightBrightness": 65,
                    "nightColorTemperature": 3200
                }
            ],
            "rules": [{
                "id": "evening",
                "profileId": "low-blue-evening",
                "profileName": "夜间低蓝",
                "enabled": true,
                "condition": "local-time >= sunset"
            }],
            "nativeHost": { "available": true, "state": "ready", "message": "Ready" },
            "effect": {
                "enabled": true,
                "profileId": "long-read",
                "colorTemperatureKelvin": 4200,
                "brightnessPercent": 75,
                "isNightValue": true,
                "hardwareWrite": true,
                "displayId": "all"
            },
            "schedule": {
                "useNightValues": true,
                "useSchedule": true,
                "sunrise": "07:00",
                "sunset": "19:00"
            },
            "reminder": {
                "enabled": true,
                "autoStartNext": false,
                "focusMinutes": 25,
                "shortBreakMinutes": 5,
                "longBreakMinutes": 15,
                "longBreakInterval": 4
            },
            "reminderState": {
                "phase": "stopped",
                "completedWorkSessions": 1,
                "remainingSeconds": 0
            },
            "advanced": { "smoothTransitions": true, "transitionDurationMs": 2000 },
            "overlay": {
                "settings": { "enabled": false, "opacityPercent": 18, "colorHex": "#FFC98A" },
                "runtime": { "enabled": false, "opacityPercent": 0, "colorHex": "#FFC98A", "windowCount": 0, "state": "hidden", "message": "Hidden" }
            },
            "hotkeys": [{
                "id": "toggle-enabled",
                "title": "开关护眼",
                "commandId": "screenease.effect.toggle",
                "gesture": "Ctrl+Alt+F9",
                "defaultGesture": "Ctrl+Alt+F9",
                "enabled": true,
                "state": "registered",
                "message": "Registered"
            }, {
                "id": "toggle-overlay",
                "title": "开关柔光遮罩",
                "commandId": "screenease.overlay.toggle",
                "gesture": "Ctrl+Alt+D",
                "defaultGesture": "Ctrl+Alt+D",
                "enabled": false,
                "state": "disabled",
                "message": "Disabled"
            }]
        })
    }

    #[test]
    fn schedule_status_displays_current_day_or_night_period() {
        let mut page = Page::default();
        page.apply_snapshot(&loaded_status_snapshot(), Duration::ZERO);
        assert!(page.is_night);
        assert!(page.schedule_status_text().contains("当前为夜间时段"));
        page.is_night = false;
        assert!(page.schedule_status_text().contains("当前为日间时段"));
        page.use_schedule = false;
        assert_eq!(page.schedule_status_text(), "自动切换已关闭");
    }

    #[test]
    fn hotkey_editor_validates_empty_and_duplicate_gestures_and_syncs_response() {
        let mut page = Page::default();
        page.apply_snapshot(&loaded_status_snapshot(), Duration::ZERO);
        assert_eq!(page.hotkeys.len(), 8);
        assert!(page.build_hotkeys_payload().is_ok());

        // Empty enabled gesture rejected
        page.hotkeys[0].enabled = true;
        page.hotkeys[0].gesture = "   ".to_owned();
        assert!(page.build_hotkeys_payload().is_err());

        // Duplicate enabled gesture rejected
        page.hotkeys[0].gesture = "Ctrl+Alt+F9".to_owned();
        page.hotkeys[1].enabled = true;
        page.hotkeys[1].gesture = "ctrl+alt+f9".to_owned();
        assert!(page.build_hotkeys_payload().is_err());

        // Distinct valid gestures accepted and response clears dirty state
        page.hotkeys[1].gesture = "Ctrl+Alt+Up".to_owned();
        page.hotkeys_dirty = true;
        assert!(page.build_hotkeys_payload().is_ok());
        page.apply_snapshot(
            &json!({
                "_command": "screenease.hotkeys.configure",
                "revision": 5,
                "needsSync": false,
                "hotkeys": [{
                    "id": "toggle-enabled",
                    "gesture": "Ctrl+Alt+F9",
                    "enabled": true,
                    "state": "registered"
                }]
            }),
            Duration::from_secs(1),
        );
        assert!(!page.hotkeys_dirty);
        assert_eq!(page.settings_revision, 5);
        assert!(page.hotkey_message.contains("已保存并同步"));
    }

    #[test]
    fn loaded_page_renders_all_breakpoints_and_expanded_panels() {
        struct Harness {
            page: Page,
            snapshot: Value,
        }
        impl cpui::App for Harness {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                let _ = self.page.show(ui, &self.snapshot);
            }
        }
        let snapshot = loaded_status_snapshot();
        for (width, height) in [(1120.0, 720.0), (820.0, 720.0), (560.0, 720.0)] {
            let Ok(mut target) = cpui::Offscreen::new(width, height, 1.0) else {
                return;
            };
            let mut ctx = cpui::Context::new(cpui::Theme::light());
            let mut page = Page::default();
            page.schedule_open = true;
            page.advanced_open = true;
            page.diagnostics_open = true;
            let mut app = Harness {
                page,
                snapshot: snapshot.clone(),
            };
            ctx.frame(&mut target, &mut app);
            let shot = target.snapshot();
            assert_eq!(shot.width, width as u32);
            assert_eq!(shot.height, height as u32);
            assert!(shot.pixels.iter().any(|&px| px != 0xffff_ffff));
        }
    }

    #[test]
    fn keyboard_shortcuts_drive_save_apply_steps_panels_modes_and_reminder() {
        struct Harness {
            page: Page,
            snapshot: Value,
            emitted: Vec<(String, Value)>,
        }
        impl cpui::App for Harness {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                if let Some(action) = self.page.show(ui, &self.snapshot) {
                    self.emitted.push(action);
                }
            }
        }
        fn commands(emitted: &[(String, Value)]) -> Vec<&str> {
            emitted.iter().map(|(c, _)| c.as_str()).collect()
        }
        let Ok(mut target) = cpui::Offscreen::new(1120.0, 720.0, 1.0) else {
            return;
        };
        let mut ctx = cpui::Context::new(cpui::Theme::light());
        let mut app = Harness {
            page: Page::default(),
            snapshot: loaded_status_snapshot(),
            emitted: Vec::new(),
        };
        ctx.frame(&mut target, &mut app);
        assert!(app.emitted.is_empty());

        // F5 refreshes
        app.emitted.clear();
        ctx.input.push_shortcut(Shortcut::new(Key::F5));
        ctx.frame(&mut target, &mut app);
        assert_eq!(commands(&app.emitted), ["screenease.status.summary"]);

        // Mod+E toggles eye care off since loaded snapshot has effect.enabled = true
        app.emitted.clear();
        ctx.input.push_shortcut(Shortcut::command('e'));
        ctx.frame(&mut target, &mut app);
        assert_eq!(commands(&app.emitted), ["screenease.effect.disable"]);

        // Mod+Shift+O toggles overlay
        app.emitted.clear();
        ctx.input.push_shortcut(Shortcut::command('o').shift());
        ctx.frame(&mut target, &mut app);
        assert_eq!(commands(&app.emitted), ["screenease.overlay.toggle"]);

        // Alt+Shift arrows adjust brightness / color temperature
        app.emitted.clear();
        ctx.input.push_shortcut(Shortcut::new(Key::Up).alt().shift());
        ctx.frame(&mut target, &mut app);
        assert_eq!(
            commands(&app.emitted),
            ["screenease.effect.brightness.increase"]
        );
        app.emitted.clear();
        ctx.input
            .push_shortcut(Shortcut::new(Key::Left).alt().shift());
        ctx.frame(&mut target, &mut app);
        assert_eq!(
            commands(&app.emitted),
            ["screenease.effect.temperature.decrease"]
        );

        // Mod+Shift+P starts stopped reminder
        app.emitted.clear();
        ctx.input.push_shortcut(Shortcut::command('p').shift());
        ctx.frame(&mut target, &mut app);
        assert_eq!(commands(&app.emitted), ["screenease.reminder.start"]);

        // Mod+Enter applies current values
        app.emitted.clear();
        ctx.input.push_shortcut(Shortcut::command(Key::Enter));
        ctx.frame(&mut target, &mut app);
        assert_eq!(commands(&app.emitted), ["screenease.effect.apply"]);

        // Mod+S saves current profile
        app.page.kelvin = 4600.0;
        app.page.capture_draft();
        assert!(app.page.drafts.contains_key("long-read"));
        app.emitted.clear();
        ctx.input.push_shortcut(Shortcut::command('s'));
        ctx.frame(&mut target, &mut app);
        assert_eq!(commands(&app.emitted), ["screenease.profile.save"]);
        assert_eq!(app.emitted[0].1["colorTemperature"], 4600);

        // Mod+Z discards unsaved draft without emitting a write command
        app.emitted.clear();
        ctx.input.push_shortcut(Shortcut::command('z'));
        ctx.frame(&mut target, &mut app);
        assert!(app.emitted.is_empty());
        assert!(!app.page.drafts.contains_key("long-read"));
        assert_eq!(app.page.kelvin as i32, 5000);

        // Mod+] cycles to next profile and applies it
        app.emitted.clear();
        ctx.input.push_shortcut(Shortcut::command(']'));
        ctx.frame(&mut target, &mut app);
        assert_eq!(commands(&app.emitted), ["screenease.profile.apply"]);
        assert_eq!(app.emitted[0].1["profileId"], "low-blue-evening");

        // Mod+Shift+D / A / T toggle panels and Escape closes topmost first
        app.emitted.clear();
        ctx.input.push_shortcut(Shortcut::command('t').shift());
        ctx.frame(&mut target, &mut app);
        assert!(app.page.schedule_open);
        assert!(app.emitted.is_empty());
        app.emitted.clear();
        ctx.input.push_shortcut(Shortcut::command('a').shift());
        ctx.frame(&mut target, &mut app);
        assert!(app.page.advanced_open);
        assert!(app.emitted.is_empty());
        app.emitted.clear();
        ctx.input.push_shortcut(Shortcut::command('d').shift());
        ctx.frame(&mut target, &mut app);
        assert!(app.page.diagnostics_open);
        assert!(app.emitted.is_empty());

        app.emitted.clear();
        ctx.input.push_key(Key::Escape);
        ctx.frame(&mut target, &mut app);
        assert!(!app.page.diagnostics_open);
        assert!(app.page.advanced_open);
        assert!(app.emitted.is_empty());

        app.emitted.clear();
        ctx.input.push_key(Key::Escape);
        ctx.frame(&mut target, &mut app);
        assert!(!app.page.advanced_open);
        assert!(app.page.schedule_open);
        assert!(app.emitted.is_empty());

        app.emitted.clear();
        ctx.input.push_key(Key::Escape);
        ctx.frame(&mut target, &mut app);
        assert!(!app.page.schedule_open);
        assert!(app.emitted.is_empty());

        // Busy state suppresses shortcuts
        let mut busy_snapshot = loaded_status_snapshot();
        busy_snapshot["_busy"] = json!(true);
        app.snapshot = busy_snapshot;
        app.emitted.clear();
        ctx.input.push_shortcut(Shortcut::command('e'));
        ctx.frame(&mut target, &mut app);
        assert!(app.emitted.is_empty());
    }
}
