//! Native Chinese CPUI (`=0.4.3`) dashboard page for Input Monitor.
//!
//! Host calls `Page::show(ui, snapshot)` each frame and executes any returned `(command, args)`.
//! `snapshot` holds the latest successful JSON object plus host-supplied `_command`, `_route`,
//! `_error`, `_busy`, and `_externalRestWindow` metadata keys.

pub mod calendar;
pub mod charts;
pub mod format;
pub mod palette;
pub mod rest_overlay;
pub mod settings_panel;

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::time::Instant;

use cpui::{Align, Color, IconName, Key, Place, Shortcut, Tone, Ui};
use serde_json::{Value, json};

use self::calendar::CivilDate;
use self::charts::{
    CategorySlice, TrackScreenView, activity_bar_chart, category_strip, frequency_chart,
    hourly_heatmap, ratio_bar, track_heatmap, week_grid_heatmap,
};
use self::format::{
    category_display_name, format_compact_duration, format_count, format_distance, format_duration,
    format_hold, key_display_label,
};
use self::palette::{ACCENT_GREEN, category_color};
use self::rest_overlay::{RestReminderAction, render_rest_reminder};
use self::settings_panel::{SettingsDraft, show_settings_panel};

const FILTER_CATEGORIES: [(&str, &str); 8] = [
    ("", "全部类型"),
    ("development", "开发"),
    ("browser", "浏览器"),
    ("office", "办公"),
    ("design", "设计"),
    ("social", "社交"),
    ("media", "影音"),
    ("other", "其他"),
];

const OVERRIDE_CATEGORIES: [(&str, &str); 7] = [
    ("development", "开发"),
    ("browser", "浏览器"),
    ("office", "办公"),
    ("design", "设计"),
    ("social", "社交"),
    ("media", "影音"),
    ("other", "其他"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum PageTab {
    #[default]
    Overview,
    Settings,
}

#[derive(Debug, Clone, Default)]
struct AppRowView {
    name: String,
    bundle_id: String,
    category: String,
    category_label: String,
    seconds: f64,
}

#[derive(Debug, Clone, Default)]
struct KeyHeatRowView {
    label: String,
    count: i64,
}

#[derive(Debug, Clone, Default)]
struct CachedView {
    has_live_snapshot: bool,
    has_stats: bool,
    today_day: Option<CivilDate>,
    selected_day: Option<CivilDate>,
    front_app: Option<String>,
    capture_running: bool,
    is_paused: bool,
    is_resting: bool,
    rest_manual: bool,
    fatigue_pct: i64,
    rest_remaining_seconds: i64,
    rest_total_seconds: i64,
    storage_notice: Option<String>,
    key_count: i64,
    key_duration_ms: i64,
    click_count: i64,
    scroll_count: i64,
    move_distance: f64,
    window_seconds: f64,
    interaction_seconds: f64,
    hourly_activity: Vec<f64>,
    per_day_labels: Vec<String>,
    per_day_activity: Vec<f64>,
    per_minute_buckets: Vec<f64>,
    per_day_freq_labels: Vec<String>,
    per_day_freq_values: Vec<f64>,
    heat_day_labels: Vec<String>,
    heat_values: Vec<f64>,
    week_values: Vec<f64>,
    week_aligned_start: String,
    track_screens: Vec<TrackScreenView>,
    key_heat: Vec<KeyHeatRowView>,
    apps: Vec<AppRowView>,
}

/// Immediate-mode page state for `mpt-input-monitor`.
pub struct Page {
    initialized: bool,
    last_route: String,
    last_snapshot_hash: u64,
    last_mutated_refresh_hash: u64,
    tab: PageTab,
    grain: &'static str,
    dimension: &'static str,
    category: &'static str,
    selected_date: Option<CivilDate>,
    cached: CachedView,
    settings: SettingsDraft,
    override_bundle: String,
    override_category: &'static str,
    show_clear_confirm: bool,
    rest_received_at: Option<Instant>,
    pending_capture: Option<bool>,
    capture_request_hash: Option<u64>,
    capture_saw_busy: bool,
}

impl Default for Page {
    fn default() -> Self {
        Self {
            initialized: false,
            last_route: String::new(),
            last_snapshot_hash: 0,
            last_mutated_refresh_hash: 0,
            tab: PageTab::Overview,
            grain: "day",
            dimension: "mouse",
            category: "",
            selected_date: None,
            cached: CachedView::default(),
            settings: SettingsDraft::default(),
            override_bundle: String::new(),
            override_category: "office",
            show_clear_confirm: false,
            rest_received_at: None,
            pending_capture: None,
            capture_request_hash: None,
            capture_saw_busy: false,
        }
    }
}

impl Page {
    pub fn has_stats(&self) -> bool {
        self.cached.has_stats
    }

    pub fn is_resting(&self) -> bool {
        self.cached.is_resting
    }

    pub fn is_paused(&self) -> bool {
        self.cached.is_paused
    }

    pub fn capture_enabled(&self) -> bool {
        self.settings.capture_enabled
    }

    pub fn capture_running(&self) -> bool {
        self.cached.capture_running
    }

    pub fn rest_remaining_seconds(&self) -> i64 {
        self.cached.rest_remaining_seconds
    }

    pub fn rest_total_seconds(&self) -> i64 {
        self.cached.rest_total_seconds
    }

    pub fn is_settings_tab(&self) -> bool {
        self.tab == PageTab::Settings
    }

    pub fn open_clear_confirm(&mut self) {
        self.show_clear_confirm = true;
    }

    /// Applies a typed local UI event JSON envelope emitted by `mpt_input_monitor::subscribe`.
    pub fn handle_ui_event(&mut self, event: &Value) {
        let Some(obj) = event.as_object() else {
            return;
        };
        let Some(event_type) = obj.get("type").and_then(Value::as_str) else {
            return;
        };
        match event_type {
            "restReminderRequested" => {
                self.cached.is_resting = true;
                self.cached.rest_manual = obj.get("manual").and_then(Value::as_bool).unwrap_or(false);
                if let Some(total) = obj.get("totalSeconds").and_then(Value::as_i64) {
                    self.cached.rest_total_seconds = total.max(1);
                }
                let rem = obj
                    .get("remainingSeconds")
                    .and_then(Value::as_i64)
                    .unwrap_or(self.cached.rest_total_seconds);
                self.cached.rest_remaining_seconds = rem.max(0);
                self.rest_received_at = Some(Instant::now());
            }
            "restCountdownUpdated" => {
                if let Some(total) = obj.get("totalSeconds").and_then(Value::as_i64) {
                    self.cached.rest_total_seconds = total.max(1);
                }
                if let Some(rem) = obj.get("remainingSeconds").and_then(Value::as_i64) {
                    self.cached.rest_remaining_seconds = rem.max(0);
                    self.rest_received_at = Some(Instant::now());
                }
            }
            "restReminderDismissed" => {
                self.cached.is_resting = false;
                self.cached.rest_manual = false;
                self.cached.rest_remaining_seconds = 0;
                self.rest_received_at = None;
            }
            "remindersPausedChanged" => {
                if let Some(paused) = obj.get("paused").and_then(Value::as_bool) {
                    self.cached.is_paused = paused;
                }
            }
            "captureStateChanged" => {
                if let Some(enabled) = obj.get("enabled").and_then(Value::as_bool) {
                    self.settings.capture_enabled = enabled;
                }
                if let Some(running) = obj.get("running").and_then(Value::as_bool) {
                    self.cached.capture_running = running;
                }
                self.clear_capture_pending();
            }
            "dataCleared" => {
                self.cached.key_count = 0;
                self.cached.key_duration_ms = 0;
                self.cached.click_count = 0;
                self.cached.scroll_count = 0;
                self.cached.move_distance = 0.0;
                self.cached.window_seconds = 0.0;
                self.cached.interaction_seconds = 0.0;
                self.cached.hourly_activity = vec![0.0; 24];
                self.cached.per_day_activity.clear();
                self.cached.per_minute_buckets = vec![0.0; 144];
                self.cached.key_heat.clear();
                self.cached.apps.clear();
            }
            _ => {}
        }
    }

    pub fn show(&mut self, ui: &mut Ui<'_>, snapshot: &Value) -> Option<(String, Value)> {
        let busy = snapshot
            .get("_busy")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let error = snapshot
            .get("_error")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let command = snapshot
            .get("_command")
            .and_then(Value::as_str)
            .unwrap_or("");
        let route = snapshot
            .get("_route")
            .and_then(Value::as_str)
            .unwrap_or("");
        let external_rest_window = snapshot
            .get("_externalRestWindow")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        if !route.is_empty() && route != self.last_route {
            self.last_route = route.to_string();
            self.tab = if route.eq_ignore_ascii_case("settings") {
                PageTab::Settings
            } else {
                PageTab::Overview
            };
        }

        let snap_hash = hash_value(snapshot);
        if self.pending_capture.is_some() && busy {
            self.capture_saw_busy = true;
        }
        let capture_settled = self.pending_capture.is_some()
            && !busy
            && command == "input-monitor.capture"
            && (self.capture_saw_busy || self.capture_request_hash != Some(snap_hash));
        if capture_settled {
            self.clear_capture_pending();
        }
        if snap_hash != self.last_snapshot_hash {
            self.last_snapshot_hash = snap_hash;
            if self.settings.pending_save && command == "input-monitor.settings.apply" {
                self.settings.pending_save = false;
                if error.is_some() {
                    self.settings.dirty = true;
                } else {
                    self.settings.dirty = false;
                }
            }
            self.ingest_snapshot(snapshot, command, error.is_some());
        }

        let mut emitted: Option<(String, Value)> = None;

        // First call with `{}` emits a single safe read-only query while still rendering UI.
        if !self.initialized && !busy {
            self.initialized = true;
            if !self.cached.has_stats && error.is_none() {
                emitted = Some(("input-monitor.stats".to_string(), self.stats_args()));
            }
        }

        // Refresh stats once after a mutation command finishes returning a partial payload.
        if !busy
            && error.is_none()
            && matches!(
                command,
                "input-monitor.set-category"
                    | "input-monitor.data.clear"
                    | "input-monitor.settings.apply"
            )
            && self.last_mutated_refresh_hash != snap_hash
        {
            self.last_mutated_refresh_hash = snap_hash;
            emitted = Some(("input-monitor.stats".to_string(), self.stats_args()));
        }

        // Keyboard shortcuts mirroring ui/tool.json.
        if !self.cached.is_resting && !self.show_clear_confirm && !busy {
            if ui.shortcut_pressed(Shortcut::new(Key::F5)) {
                emitted = Some(("input-monitor.stats".to_string(), self.stats_args()));
            } else if let Some(sc) = Shortcut::parse("alt-pageup")
                && ui.shortcut_pressed(sc)
            {
                self.shift_period(-1);
                emitted = Some(("input-monitor.stats".to_string(), self.stats_args()));
            } else if let Some(sc) = Shortcut::parse("alt-pagedown")
                && ui.shortcut_pressed(sc)
                && self.can_go_forward()
            {
                self.shift_period(1);
                emitted = Some(("input-monitor.stats".to_string(), self.stats_args()));
            } else if let Some(sc) = Shortcut::parse("alt-home")
                && ui.shortcut_pressed(sc)
                && self.show_back_to_today()
            {
                self.selected_date = self.cached.today_day;
                emitted = Some(("input-monitor.stats".to_string(), self.stats_args()));
            }
        }

        ui.scroll().fill().p(14).gap(10).children(|ui| {
            // Compact status & action toolbar (no global app title/navigation).
            if let Some(cmd) = self.render_toolbar(ui, busy, snap_hash) {
                emitted = Some(cmd);
            }

            if let Some(err_msg) = error {
                let is_capture_err = command == "input-monitor.capture";
                let err_title = if is_capture_err {
                    "切换状态失败"
                } else {
                    "读取失败"
                };
                let err_body = if is_capture_err {
                    format!("{err_msg}（{}）", self.settled_capture_state_label())
                } else {
                    err_msg.to_string()
                };
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    ui.alert(err_body).danger().title(err_title);
                    if ui
                        .button(if is_capture_err { "刷新状态" } else { "重试" })
                        .small()
                        .outline()
                        .disabled(busy)
                        .clicked()
                    {
                        emitted = Some(if is_capture_err {
                            ("input-monitor.snapshot".to_string(), json!({}))
                        } else {
                            ("input-monitor.stats".to_string(), self.stats_args())
                        });
                    }
                });
            }

            if let Some(notice) = &self.cached.storage_notice {
                ui.alert(notice).warning().title("存储恢复提示");
            }

            match self.tab {
                PageTab::Overview => {
                    if !self.cached.has_stats {
                        if let Some(cmd) = self.render_initial_overview(ui, busy, snap_hash) {
                            emitted = Some(cmd);
                        }
                    } else if let Some(cmd) = self.render_overview(ui, busy, snap_hash) {
                        emitted = Some(cmd);
                    }
                }
                PageTab::Settings => {
                    if let Some(cmd) = show_settings_panel(
                        ui,
                        &mut self.settings,
                        &mut self.override_bundle,
                        &mut self.override_category,
                        busy,
                    ) {
                        emitted = Some(cmd);
                    }
                }
            }
        });

        // Clear-data confirmation overlay (only when rest overlay is not on top).
        if self.show_clear_confirm && !self.cached.is_resting {
            if let Some(cmd) = self.render_clear_confirm(ui, busy) {
                emitted = Some(cmd);
            }
        }

        // Full-screen rest break overlay via CPUI unless the host owns a separate rest window.
        if self.cached.is_resting && !external_rest_window {
            let elapsed = self
                .rest_received_at
                .map_or(0, |t| t.elapsed().as_secs() as i64);
            let remaining = (self.cached.rest_remaining_seconds - elapsed).max(0);
            match render_rest_reminder(
                ui,
                remaining,
                self.cached.rest_total_seconds.max(1),
                self.cached.rest_manual,
            ) {
                RestReminderAction::None => {}
                RestReminderAction::Skip => {
                    self.cached.is_resting = false;
                    self.cached.rest_manual = false;
                    self.rest_received_at = None;
                    emitted = Some(("input-monitor.skip".to_string(), json!({})));
                }
                RestReminderAction::PauseReminders => {
                    self.cached.is_resting = false;
                    self.cached.rest_manual = false;
                    self.cached.is_paused = true;
                    self.rest_received_at = None;
                    emitted = Some(("input-monitor.pause".to_string(), json!({ "paused": true })));
                }
                RestReminderAction::Completed => {
                    self.cached.is_resting = false;
                    self.cached.rest_manual = false;
                    self.rest_received_at = None;
                    emitted = Some(("input-monitor.rest-done".to_string(), json!({})));
                }
            }
        }

        emitted
    }

    pub fn stats_args(&self) -> Value {
        let mut obj = serde_json::Map::new();
        if let Some(day) = self.selected_date.or(self.cached.selected_day) {
            obj.insert("day".to_string(), Value::String(day.format()));
        }
        obj.insert("grain".to_string(), Value::String(self.grain.to_string()));
        obj.insert(
            "dimension".to_string(),
            Value::String(self.dimension.to_string()),
        );
        if !self.category.is_empty() {
            obj.insert(
                "category".to_string(),
                Value::String(self.category.to_string()),
            );
        }
        Value::Object(obj)
    }

    fn ingest_snapshot(&mut self, value: &Value, command: &str, has_error: bool) {
        let Some(obj) = value.as_object() else {
            return;
        };

        // Parse live snapshot from either top-level `snapshot` key or direct LiveSnapshot payload.
        let live_opt = obj
            .get("snapshot")
            .and_then(Value::as_object)
            .or_else(|| {
                if obj.contains_key("metrics") && obj.contains_key("fatigue") {
                    Some(obj)
                } else {
                    None
                }
            });

        if let Some(live) = live_opt {
            self.cached.has_live_snapshot = true;
            self.cached.front_app = live
                .get("frontAppName")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            if let Some(running) = live.get("captureRunning").and_then(Value::as_bool) {
                self.cached.capture_running = running;
            }
            if let Some(notice) = live.get("storageNotice") {
                self.cached.storage_notice = notice.as_str().map(ToOwned::to_owned);
            }
            if let Some(rem) = live.get("restRemainingSeconds").and_then(Value::as_i64) {
                self.cached.rest_remaining_seconds = rem;
            }
            if let Some(total) = live.get("restTotalSeconds").and_then(Value::as_i64) {
                self.cached.rest_total_seconds = total;
            }
            if let Some(fatigue) = live.get("fatigue").and_then(Value::as_object) {
                if let Some(pct) = fatigue.get("percentage").and_then(Value::as_i64) {
                    self.cached.fatigue_pct = pct;
                }
                if let Some(paused) = fatigue.get("isPaused").and_then(Value::as_bool) {
                    self.cached.is_paused = paused;
                }
                if let Some(resting) = fatigue.get("isResting").and_then(Value::as_bool) {
                    self.cached.is_resting = resting;
                    if resting {
                        self.rest_received_at = Some(Instant::now());
                    } else {
                        self.cached.rest_manual = false;
                        self.rest_received_at = None;
                    }
                }
            }
            if let Some(metrics) = live.get("metrics").and_then(Value::as_object) {
                if let Some(day_str) = metrics.get("day").and_then(Value::as_str)
                    && let Some(parsed) = CivilDate::parse(day_str)
                {
                    self.cached.today_day = Some(parsed);
                    if self.selected_date.is_none() {
                        self.selected_date = Some(parsed);
                    }
                }
                if !self.cached.has_stats {
                    self.cached.key_count = read_i64(metrics, "keyCount");
                    self.cached.key_duration_ms = read_i64(metrics, "keyDurationMs");
                    self.cached.click_count = read_i64(metrics, "clickCount");
                    self.cached.scroll_count = read_i64(metrics, "scrollCount");
                    self.cached.move_distance = read_f64(metrics, "moveDistance");
                    self.cached.window_seconds = read_f64(metrics, "activeAppSeconds");
                    self.cached.interaction_seconds = read_f64(metrics, "interactionSeconds");
                }
            }
        }

        if let Some(paused) = obj.get("paused").and_then(Value::as_bool) {
            self.cached.is_paused = paused;
        }
        if !(command == "input-monitor.capture" && has_error) {
            if let Some(enabled) = obj.get("enabled").and_then(Value::as_bool) {
                self.settings.capture_enabled = enabled;
            }
            if live_opt.is_none()
                && command == "input-monitor.capture"
                && let Some(running) = obj.get("running").and_then(Value::as_bool)
            {
                self.cached.capture_running = running;
            }
        }

        // Settings payloads (`settings.get`, `settings.apply`, or embedded in `stats`).
        if !self.settings.dirty && !self.settings.pending_save {
            if let Some(values) = obj.get("values").and_then(|v| v.as_object()) {
                self.settings.load_from_value(&Value::Object(values.clone()));
            } else if let Some(settings) = obj.get("settings") {
                self.settings.load_from_value(settings);
            }
        }

        if command == "input-monitor.stats"
            || (obj.contains_key("hourlyActivity") && obj.contains_key("recent7Hourly"))
        {
            self.ingest_stats_payload(obj);
        }
    }

    fn ingest_stats_payload(&mut self, obj: &serde_json::Map<String, Value>) {
        self.cached.has_stats = true;
        if let Some(day_str) = obj.get("selectedDay").and_then(Value::as_str)
            && let Some(parsed) = CivilDate::parse(day_str)
        {
            self.cached.selected_day = Some(parsed);
            if self.selected_date.is_none() {
                self.selected_date = Some(parsed);
            }
        }
        if let Some(grain) = obj.get("grain").and_then(Value::as_str) {
            self.grain = match grain {
                "month" => "month",
                "quarter" => "quarter",
                "year" => "year",
                _ => "day",
            };
        }
        if let Some(dim) = obj.get("dimension").and_then(Value::as_str) {
            self.dimension = match dim {
                "keyboard" => "keyboard",
                "mouse" => "mouse",
                "app" => "app",
                _ => "all",
            };
        }
        if let Some(cat_val) = obj.get("category") {
            self.category = match cat_val.as_str().unwrap_or("") {
                "development" => "development",
                "browser" => "browser",
                "office" => "office",
                "design" => "design",
                "social" => "social",
                "media" => "media",
                "other" => "other",
                _ => "",
            };
        }

        let overview = obj
            .get("overview")
            .and_then(Value::as_object)
            .or_else(|| {
                obj.get("snapshot")
                    .and_then(|s| s.get("metrics"))
                    .and_then(Value::as_object)
            });
        if let Some(ov) = overview {
            self.cached.key_count = read_i64(ov, "keyCount");
            self.cached.key_duration_ms = read_i64(ov, "keyDurationMs");
            self.cached.click_count = read_i64(ov, "clickCount");
            self.cached.scroll_count = read_i64(ov, "scrollCount");
            self.cached.move_distance = read_f64(ov, "moveDistance");
            let live_inter = read_f64(ov, "interactionSeconds");
            let stored_inter = obj
                .get("selectedDayInteraction")
                .and_then(Value::as_f64)
                .unwrap_or(live_inter);
            let use_live = self.grain != "day" || self.is_selected_today();
            self.cached.interaction_seconds = if use_live { live_inter } else { stored_inter };
            self.cached.window_seconds = obj
                .get("selectedDayAppSeconds")
                .and_then(Value::as_f64)
                .unwrap_or_else(|| read_f64(ov, "activeAppSeconds"));
        }

        self.cached.hourly_activity = read_f64_vec(obj.get("hourlyActivity"), 24);
        self.cached.per_day_labels.clear();
        self.cached.per_day_activity.clear();
        if let Some(arr) = obj.get("perDayActivity").and_then(Value::as_array) {
            for item in arr {
                self.cached.per_day_labels.push(
                    item.get("day")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                );
                self.cached.per_day_activity.push(
                    item.get("seconds").and_then(Value::as_f64).unwrap_or(0.0),
                );
            }
        }

        let mut buckets = vec![0.0_f64; 144];
        if let Some(arr) = obj.get("perMinute").and_then(Value::as_array) {
            for item in arr {
                let minute = item.get("minute").and_then(Value::as_i64).unwrap_or(0);
                let count = item.get("count").and_then(Value::as_f64).unwrap_or(0.0);
                let idx = (minute / 10).clamp(0, 143) as usize;
                buckets[idx] += count;
            }
        }
        self.cached.per_minute_buckets = buckets;

        self.cached.per_day_freq_labels.clear();
        self.cached.per_day_freq_values.clear();
        if let Some(arr) = obj.get("perDayFrequency").and_then(Value::as_array) {
            for item in arr {
                self.cached.per_day_freq_labels.push(
                    item.get("day")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                );
                self.cached
                    .per_day_freq_values
                    .push(item.get("count").and_then(Value::as_f64).unwrap_or(0.0));
            }
        }

        self.cached.heat_day_labels.clear();
        self.cached.heat_values.clear();
        if let Some(arr) = obj.get("recent7Hourly").and_then(Value::as_array) {
            for row in arr {
                let day_raw = row.get("day").and_then(Value::as_str).unwrap_or("");
                let label = CivilDate::parse(day_raw)
                    .map(|d| d.heat_day_label(self.cached.today_day))
                    .unwrap_or_else(|| day_raw.to_string());
                self.cached.heat_day_labels.push(label);
                self.cached
                    .heat_values
                    .extend(read_f64_vec(row.get("hourly"), 24));
            }
        }

        let week_days = obj.get("weekDays").and_then(Value::as_i64).unwrap_or(0) as usize;
        self.cached.week_aligned_start = obj
            .get("weekAlignedStart")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        self.cached.week_values.clear();
        if week_days > 0
            && let Some(start) = CivilDate::parse(&self.cached.week_aligned_start)
            && let Some(map) = obj.get("heatDayValues").and_then(Value::as_object)
        {
            for offset in 0..week_days {
                let key = start.add_days(offset as i64).format();
                let val = map.get(&key).and_then(Value::as_f64).unwrap_or(0.0);
                self.cached.week_values.push(val);
            }
        }

        self.cached.track_screens.clear();
        if let Some(arr) = obj.get("trackScreens").and_then(Value::as_array) {
            for screen in arr {
                let name = screen
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("显示器")
                    .to_string();
                let sample_count = screen
                    .get("sampleCount")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let cols = screen.get("cols").and_then(Value::as_i64).unwrap_or(48).max(1) as usize;
                let rows = screen.get("rows").and_then(Value::as_i64).unwrap_or(27).max(1) as usize;
                let width = screen.get("width").and_then(Value::as_i64).unwrap_or(1920) as i32;
                let height = screen.get("height").and_then(Value::as_i64).unwrap_or(1080) as i32;
                let counts = screen
                    .get("counts")
                    .and_then(Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .map(|v| v.as_i64().unwrap_or(0) as i32)
                            .collect()
                    })
                    .unwrap_or_default();
                self.cached.track_screens.push(TrackScreenView {
                    name,
                    sample_count,
                    counts,
                    cols,
                    rows,
                    width,
                    height,
                });
            }
        }

        self.cached.key_heat.clear();
        if let Some(arr) = obj.get("keyHeat").and_then(Value::as_array) {
            for item in arr {
                let raw = item.get("label").and_then(Value::as_str).unwrap_or("");
                let count = item.get("count").and_then(Value::as_i64).unwrap_or(0);
                self.cached.key_heat.push(KeyHeatRowView {
                    label: key_display_label(raw),
                    count,
                });
            }
        }

        self.cached.apps.clear();
        if let Some(arr) = obj.get("apps").and_then(Value::as_array) {
            for item in arr {
                self.cached.apps.push(AppRowView {
                    name: item
                        .get("appName")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    bundle_id: item
                        .get("bundleId")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    category: item
                        .get("category")
                        .and_then(Value::as_str)
                        .unwrap_or("other")
                        .to_string(),
                    category_label: item
                        .get("categoryLabel")
                        .and_then(Value::as_str)
                        .unwrap_or("其他")
                        .to_string(),
                    seconds: item
                        .get("totalSeconds")
                        .and_then(Value::as_f64)
                        .unwrap_or(0.0),
                });
            }
        }
    }

    fn request_capture(
        &mut self,
        running: bool,
        busy: bool,
        snap_hash: u64,
    ) -> Option<(String, Value)> {
        if busy || self.pending_capture.is_some() {
            return None;
        }
        self.pending_capture = Some(running);
        self.capture_request_hash = Some(snap_hash);
        self.capture_saw_busy = false;
        Some((
            "input-monitor.capture".to_string(),
            json!({ "running": running }),
        ))
    }

    fn clear_capture_pending(&mut self) {
        self.pending_capture = None;
        self.capture_request_hash = None;
        self.capture_saw_busy = false;
    }

    fn capture_status_label(&self) -> (&'static str, Tone) {
        if self.cached.is_resting {
            ("休息中", Tone::Warning)
        } else if self.pending_capture == Some(true) {
            ("正在开启记录…", Tone::Accent)
        } else if self.pending_capture == Some(false) {
            ("正在暂停记录…", Tone::Accent)
        } else if self.cached.capture_running && self.cached.is_paused {
            ("正在记录 · 提醒已暂停", Tone::Warning)
        } else if self.cached.capture_running {
            ("正在记录", Tone::Success)
        } else if self.settings.capture_enabled && self.cached.is_paused {
            ("已开启，暂未运行 · 提醒已暂停", Tone::Warning)
        } else if self.settings.capture_enabled {
            ("已开启，暂未运行", Tone::Warning)
        } else if self.cached.is_paused {
            ("记录已暂停 · 提醒已暂停", Tone::Neutral)
        } else {
            ("记录已暂停", Tone::Neutral)
        }
    }

    fn settled_capture_state_label(&self) -> &'static str {
        if self.cached.capture_running {
            "当前仍在记录"
        } else if self.settings.capture_enabled {
            "当前已开启开关，但暂未开始统计"
        } else {
            "当前记录已暂停"
        }
    }

    fn render_capture_notice(
        &mut self,
        ui: &mut Ui<'_>,
        busy: bool,
        snap_hash: u64,
    ) -> Option<(String, Value)> {
        if self.cached.capture_running && self.pending_capture.is_none() {
            return None;
        }
        let mut emitted = None;
        let privacy_note = if self.settings.privacy_mode {
            "隐私模式已开启：仅统计按键次数，不记录具体打字内容和窗口标题。"
        } else {
            "当前为完整统计模式，可在设置中随时切换为隐私模式。"
        };
        let (tone, title, body, target_running, btn_label, btn_icon, primary) =
            match self.pending_capture {
                Some(true) => (
                    Tone::Accent,
                    "正在开启统计…",
                    format!("正在开启本机使用统计，请稍候。{privacy_note}"),
                    true,
                    "正在开启…",
                    IconName::Play,
                    true,
                ),
                Some(false) => (
                    Tone::Accent,
                    "正在暂停统计…",
                    "正在暂停统计，已保存的历史记录不会丢失，随时可以重新开启。".to_string(),
                    false,
                    "正在暂停…",
                    IconName::Pause,
                    false,
                ),
                None if self.settings.capture_enabled => (
                    Tone::Warning,
                    "统计已开启，等待操作记录",
                    format!("暂未检测到新的键鼠操作，你可以点击“刷新”查看，或随时点击“暂停记录”。{privacy_note}"),
                    false,
                    "暂停记录",
                    IconName::Pause,
                    false,
                ),
                None => (
                    Tone::Neutral,
                    "使用统计已暂停",
                    format!("点击“开始记录”恢复统计键盘、鼠标和软件使用时长。{privacy_note}"),
                    true,
                    "开始记录",
                    IconName::Play,
                    true,
                ),
            };
        let disabled = busy || self.pending_capture.is_some();
        ui.row().w_fill().gap(8).items_center().children(|ui| {
            ui.alert(body).tone(tone).title(title);
            if ui
                .button(btn_label)
                .small()
                .when(primary, |b| b.primary())
                .when(!primary, |b| b.outline())
                .icon(btn_icon)
                .disabled(disabled)
                .clicked()
            {
                emitted = self.request_capture(target_running, busy, snap_hash);
            }
        });
        emitted
    }

    fn render_fatigue_card(&self, ui: &mut Ui<'_>) {
        // Fatigue & break reminder status card.
        ui.card().children(|ui| {
            ui.row().w_fill().gap(12).items_center().children(|ui| {
                ui.text(format!("疲劳进度 {}%", self.cached.fatigue_pct))
                    .text_sm()
                    .font_semibold()
                    .tabular_nums(true);
                ui.progress(self.cached.fatigue_pct.clamp(0, 100) as f64 / 100.0)
                    .w_fill();
                let interval_note = if self.cached.is_paused {
                    "提醒已暂停".to_string()
                } else {
                    format!(
                        "间隔 {:.0} 分钟 · 休息 {}",
                        self.settings.remind_interval_minutes,
                        format_duration(self.settings.rest_duration_seconds as f64)
                    )
                };
                ui.text(interval_note).text_sm().muted();
            });
        });
    }

    fn render_kpi_grid(&self, ui: &mut Ui<'_>) {
        // KPI row.
        let mouse_ops = self.cached.click_count + self.cached.scroll_count;
        ui.grid(165).gap(10).children(|ui| {
            metric_card(
                ui,
                "键",
                "键盘",
                &format_count(self.cached.key_count),
                &format!("次按键 · 按住 {}", format_hold(self.cached.key_duration_ms)),
            );
            metric_card(
                ui,
                "鼠",
                "鼠标",
                &format_count(mouse_ops),
                &format!(
                    "次操作 · 移动 {}",
                    format_distance(self.cached.move_distance)
                ),
            );
            metric_card(
                ui,
                "窗",
                "窗口活动",
                &format_compact_duration(self.cached.window_seconds),
                "软件使用总时长",
            );
            metric_card(
                ui,
                "时",
                "互动时长",
                &format_compact_duration(self.cached.interaction_seconds),
                "实际操作时长",
            );
        });
    }

    fn render_initial_overview(
        &mut self,
        ui: &mut Ui<'_>,
        busy: bool,
        snap_hash: u64,
    ) -> Option<(String, Value)> {
        let mut emitted = None;
        if let Some(cmd) = self.render_capture_notice(ui, busy, snap_hash) {
            emitted = Some(cmd);
        }
        if self.cached.has_live_snapshot {
            self.render_fatigue_card(ui);
            self.render_kpi_grid(ui);
        }
        let (title, description) = if self.cached.has_live_snapshot {
            (
                if busy {
                    "正在加载详细图表…"
                } else {
                    "历史图表尚未加载"
                },
                "当前已显示本机实时汇总；点击刷新加载时段图表与软件分类。",
            )
        } else {
            (
                if busy {
                    "正在加载统计数据…"
                } else {
                    "暂无统计数据"
                },
                "点击刷新查看使用统计与疲劳状态。",
            )
        };
        ui.card().children(|ui| {
            ui.empty(title)
                .icon(IconName::Clock)
                .description(description)
                .children(|ui| {
                    if ui
                        .button("刷新")
                        .small()
                        .primary()
                        .icon(IconName::Refresh)
                        .disabled(busy)
                        .clicked()
                    {
                        emitted = Some(("input-monitor.stats".to_string(), self.stats_args()));
                    }
                });
        });
        emitted
    }

    fn render_toolbar(
        &mut self,
        ui: &mut Ui<'_>,
        busy: bool,
        snap_hash: u64,
    ) -> Option<(String, Value)> {
        let mut emitted = None;
        ui.flow().w_fill().gap(8).items_center().children(|ui| {
            let (status_label, tone) = self.capture_status_label();
            ui.badge(status_label).tone(tone);
            ui.badge(format!("疲劳 {}%", self.cached.fatigue_pct))
                .tone(if self.cached.fatigue_pct >= 80 {
                    Tone::Danger
                } else {
                    Tone::Accent
                });
            let front = self.cached.front_app.as_deref().unwrap_or("—");
            ui.text(format!("前台：{front}")).text_sm().muted();

            ui.spacer();

            ui.segmented(&mut self.tab).small().children(|g| {
                g.item(PageTab::Overview, "概览");
                g.item(PageTab::Settings, "设置");
            });

            if ui
                .button("开始休息")
                .small()
                .outline()
                .disabled(busy)
                .clicked()
            {
                emitted = Some(("input-monitor.rest".to_string(), json!({})));
            }

            let pause_label = if self.cached.is_paused {
                "恢复提醒"
            } else {
                "暂停提醒"
            };
            if ui
                .button(pause_label)
                .small()
                .when(self.cached.is_paused, |b| b.primary())
                .when(!self.cached.is_paused, |b| b.outline())
                .icon(if self.cached.is_paused {
                    IconName::Play
                } else {
                    IconName::Pause
                })
                .disabled(busy)
                .clicked()
            {
                emitted = Some((
                    "input-monitor.pause".to_string(),
                    json!({ "paused": !self.cached.is_paused }),
                ));
            }

            let cap_enabled = self.settings.capture_enabled || self.cached.capture_running;
            let cap_pending = self.pending_capture.is_some();
            let (cap_label, cap_icon, cap_target) = match self.pending_capture {
                Some(true) => ("正在开启…", IconName::Play, true),
                Some(false) => ("正在暂停…", IconName::Pause, false),
                None if cap_enabled => ("暂停记录", IconName::Pause, false),
                None => ("开始记录", IconName::Play, true),
            };
            if ui
                .button(cap_label)
                .small()
                .outline()
                .icon(cap_icon)
                .disabled(busy || cap_pending)
                .clicked()
            {
                emitted = self.request_capture(cap_target, busy, snap_hash);
            }

            if ui
                .button("刷新")
                .small()
                .outline()
                .icon(IconName::Refresh)
                .disabled(busy)
                .clicked()
            {
                emitted = Some(("input-monitor.stats".to_string(), self.stats_args()));
            }

            if ui
                .button("清除数据")
                .small()
                .outline()
                .icon(IconName::Trash)
                .disabled(busy)
                .clicked()
            {
                self.show_clear_confirm = true;
            }
        });
        emitted
    }

    fn render_overview(
        &mut self,
        ui: &mut Ui<'_>,
        busy: bool,
        snap_hash: u64,
    ) -> Option<(String, Value)> {
        let mut emitted = None;

        // Opt-in privacy notice strip and honest collection control whenever capture is not active.
        if let Some(cmd) = self.render_capture_notice(ui, busy, snap_hash) {
            emitted = Some(cmd);
        }

        self.render_fatigue_card(ui);
        self.render_kpi_grid(ui);

        // Filter & date navigation toolbar.
        ui.card().children(|ui| {
            ui.flow().w_fill().gap(12).items_center().children(|ui| {
                ui.row().gap(6).items_center().children(|ui| {
                    ui.text("周期").text_sm().muted();
                    let changed = ui.segmented(&mut self.grain).small().children(|g| {
                        g.item("day", "日");
                        g.item("month", "月");
                        g.item("quarter", "季");
                        g.item("year", "年");
                    });
                    if changed && !busy {
                        emitted = Some(("input-monitor.stats".to_string(), self.stats_args()));
                    }
                });

                ui.row().gap(6).items_center().children(|ui| {
                    ui.text("内容").text_sm().muted();
                    let changed = ui.segmented(&mut self.dimension).small().children(|g| {
                        g.item("all", "所有");
                        g.item("keyboard", "键盘");
                        g.item("mouse", "鼠标");
                        g.item("app", "应用");
                    });
                    if changed && !busy {
                        emitted = Some(("input-monitor.stats".to_string(), self.stats_args()));
                    }
                });

                ui.row().gap(6).items_center().children(|ui| {
                    ui.text("应用类型").text_sm().muted();
                    if ui
                        .select(&mut self.category, &FILTER_CATEGORIES)
                        .small()
                        .w(110)
                        .changed()
                        && !busy
                    {
                        emitted = Some(("input-monitor.stats".to_string(), self.stats_args()));
                    }
                });

                ui.spacer();

                ui.row().gap(6).items_center().children(|ui| {
                    if ui
                        .button("上一周期")
                        .icon(IconName::ChevronLeft)
                        .icon_only()
                        .small()
                        .outline()
                        .tooltip(self.previous_period_label())
                        .disabled(busy)
                        .clicked()
                    {
                        self.shift_period(-1);
                        emitted = Some(("input-monitor.stats".to_string(), self.stats_args()));
                    }
                    let period_text = self
                        .selected_date
                        .or(self.cached.selected_day)
                        .map(|d| d.period_label(self.grain))
                        .unwrap_or_else(|| "—".to_string());
                    ui.text(period_text).text_sm().font_semibold().tabular_nums(true);
                    if ui
                        .button("下一周期")
                        .icon(IconName::ChevronRight)
                        .icon_only()
                        .small()
                        .outline()
                        .tooltip(self.next_period_label())
                        .disabled(busy || !self.can_go_forward())
                        .clicked()
                    {
                        self.shift_period(1);
                        emitted = Some(("input-monitor.stats".to_string(), self.stats_args()));
                    }
                    if self.show_back_to_today()
                        && ui
                            .button(self.current_period_label())
                            .small()
                            .outline()
                            .disabled(busy)
                            .clicked()
                    {
                        self.selected_date = self.cached.today_day;
                        emitted = Some(("input-monitor.stats".to_string(), self.stats_args()));
                    }
                });
            });
        });

        let is_day = self.grain == "day";
        let dim_label = match self.dimension {
            "keyboard" => "键盘",
            "mouse" => "鼠标",
            "app" => "应用",
            _ => "所有",
        };
        let duration_heat = matches!(self.dimension, "app" | "all");
        let freq_unit = match self.dimension {
            "keyboard" => "次按键",
            "app" => "次窗口切换",
            _ => "次操作",
        };

        // Activity bar chart.
        ui.card().children(|ui| {
            ui.text("活动时长").font_semibold();
            if is_day {
                activity_bar_chart(ui, &self.cached.hourly_activity, &[], false);
            } else {
                activity_bar_chart(
                    ui,
                    &self.cached.per_day_activity,
                    &self.cached.per_day_labels,
                    true,
                );
            }
        });

        // Frequency area/line chart.
        ui.card().children(|ui| {
            ui.text("操作频次").font_semibold();
            if is_day {
                frequency_chart(ui, &self.cached.per_minute_buckets, &[], freq_unit);
            } else {
                frequency_chart(
                    ui,
                    &self.cached.per_day_freq_values,
                    &self.cached.per_day_freq_labels,
                    freq_unit,
                );
            }
        });

        // Heatmap card.
        let heat_title = if is_day {
            format!("近 7 天分小时热力 · {dim_label}")
        } else {
            let g_label = match self.grain {
                "month" => "月",
                "quarter" => "季",
                "year" => "年",
                _ => "日",
            };
            format!("{g_label}度热力 · {dim_label}")
        };
        ui.card().children(|ui| {
            ui.text(heat_title).font_semibold();
            if is_day {
                hourly_heatmap(
                    ui,
                    &self.cached.heat_day_labels,
                    &self.cached.heat_values,
                    duration_heat,
                );
            } else {
                week_grid_heatmap(
                    ui,
                    &self.cached.week_values,
                    &self.cached.week_aligned_start,
                    duration_heat,
                );
            }
        });

        // Multi-screen mouse track heatmap (day view).
        if is_day {
            let track_prefix = if self.is_selected_today() {
                "今日".to_string()
            } else if let Some(d) = self.selected_date {
                format!("{}月{}日", d.month, d.day)
            } else {
                "".to_string()
            };
            ui.card().children(|ui| {
                ui.text(format!("{track_prefix}鼠标轨迹热力")).font_semibold();
                if self.cached.track_screens.is_empty() {
                    ui.text("暂无轨迹数据").text_sm().muted();
                } else {
                    ui.flow().w_fill().gap(14).children(|ui| {
                        for screen in &self.cached.track_screens {
                            ui.column().gap(4).children(|ui| {
                                ui.text(format!("{} · {}×{}", screen.name, screen.width, screen.height))
                                    .text_sm()
                                    .font_semibold();
                                track_heatmap(ui, screen);
                                let caption = if screen.sample_count > 0 {
                                    format!(
                                        "共记录 {} 个位置 · 颜色越深表示停留越频繁",
                                        format_count(screen.sample_count)
                                    )
                                } else {
                                    "暂无轨迹数据".to_string()
                                };
                                ui.text(caption).text_sm().muted();
                            });
                        }
                    });
                }
            });
        }

        // Key heat (day + keyboard).
        if is_day && self.dimension == "keyboard" {
            ui.card().children(|ui| {
                ui.text("常用按键").font_semibold();
                if self.cached.key_heat.is_empty() {
                    ui.text("暂无按键统计").text_sm().muted();
                } else {
                    let max_c = self
                        .cached
                        .key_heat
                        .iter()
                        .map(|k| k.count)
                        .max()
                        .unwrap_or(1)
                        .max(1) as f64;
                    let accent = ui.theme().accent;
                    for item in &self.cached.key_heat {
                        ui.row().w_fill().gap(10).items_center().children(|ui| {
                            ui.text(&item.label).text_sm().mono().w(84).truncate();
                            ratio_bar(ui, item.count as f64 / max_c, accent);
                            ui.text(format_count(item.count))
                                .text_sm()
                                .muted()
                                .tabular_nums(true)
                                .w(56)
                                .text_align(Align::End);
                        });
                    }
                }
            });
        }

        // App category distribution & usage list.
        if matches!(self.dimension, "app" | "all") || !is_day {
            let mut grouped: Vec<(String, f64)> = Vec::new();
            for app in &self.cached.apps {
                if let Some(entry) = grouped.iter_mut().find(|(lbl, _)| lbl == &app.category_label)
                {
                    entry.1 += app.seconds;
                } else {
                    grouped.push((app.category_label.clone(), app.seconds));
                }
            }
            grouped.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
            let total_secs: f64 = grouped.iter().map(|(_, s)| *s).sum::<f64>().max(1.0);
            let slices: Vec<CategorySlice> = grouped
                .iter()
                .map(|(lbl, s)| CategorySlice {
                    label: lbl.clone(),
                    seconds: *s,
                })
                .collect();

            ui.card().children(|ui| {
                ui.text("应用类型分布").font_semibold();
                category_strip(ui, &slices);
                if grouped.is_empty() {
                    ui.text("暂无软件使用记录").text_sm().muted();
                } else {
                    for (lbl, secs) in &grouped {
                        let color = category_color(lbl);
                        ui.row().w_fill().gap(8).items_center().children(|ui| {
                            ui.canvas(8, 8).paint(|p| {
                                p.rounded(cpui::Rect::new(0.0, 0.0, 8.0, 8.0), 4.0, color);
                            });
                            ui.text(lbl).text_sm().w_fill();
                            ui.text(format_compact_duration(*secs)).text_sm().muted();
                            ui.text(format!("{:.0}%", secs / total_secs * 100.0))
                                .text_sm()
                                .muted()
                                .tabular_nums(true)
                                .w(42)
                                .text_align(Align::End);
                        });
                    }
                }
            });

            ui.card().children(|ui| {
                ui.text("应用使用时长").font_semibold();
                if self.cached.apps.is_empty() {
                    ui.text("暂无应用使用记录").text_sm().muted();
                } else {
                    let max_app = self
                        .cached
                        .apps
                        .iter()
                        .map(|a| a.seconds)
                        .fold(1.0_f64, f64::max);
                    let app_bar = Color::hex(ACCENT_GREEN).alpha(0.75);
                    for (idx, app) in self.cached.apps.iter().take(15).enumerate() {
                        let mut chosen_cat = OVERRIDE_CATEGORIES
                            .iter()
                            .find(|(id, _)| id.eq_ignore_ascii_case(&app.category))
                            .map(|(id, _)| *id)
                            .unwrap_or("other");
                        ui.key(idx, |ui| {
                            ui.row().w_fill().gap(8).items_center().children(|ui| {
                                ui.text(&app.name).text_sm().font_medium().w(140).truncate();
                                ui.badge(category_display_name(&app.category_label));
                                ratio_bar(ui, app.seconds / max_app, app_bar);
                                ui.text(format_compact_duration(app.seconds))
                                    .text_sm()
                                    .muted()
                                    .tabular_nums(true)
                                    .w(68)
                                    .text_align(Align::End);
                                if ui
                                    .select(&mut chosen_cat, &OVERRIDE_CATEGORIES)
                                    .small()
                                    .w(88)
                                    .changed()
                                    && !busy
                                {
                                    emitted = Some((
                                        "input-monitor.set-category".to_string(),
                                        json!({
                                            "bundleId": app.bundle_id,
                                            "category": chosen_cat,
                                        }),
                                    ));
                                }
                            });
                        });
                    }
                }
            });
        }

        emitted
    }

    fn render_clear_confirm(&mut self, ui: &mut Ui<'_>, busy: bool) -> Option<(String, Value)> {
        if ui.take_key(Key::Escape) {
            self.show_clear_confirm = false;
            return None;
        }
        let mut emitted = None;
        let scrim = ui.theme().scrim;
        ui.overlay(Place::Fill)
            .fill()
            .center()
            .bg(scrim)
            .p(20)
            .children(|ui| {
                ui.card().max_w(400).children(|ui| {
                    ui.heading("确认清除全部统计数据？");
                    ui.text("将清空所有历史键鼠统计、鼠标轨迹和软件使用记录，清除后无法恢复。")
                        .text_sm()
                        .muted();
                    ui.row().w_fill().gap(8).justify_end().children(|ui| {
                        if ui.button("取消").small().outline().clicked() {
                            self.show_clear_confirm = false;
                        }
                        if ui
                            .button("确认清除")
                            .small()
                            .danger()
                            .disabled(busy)
                            .clicked()
                        {
                            self.show_clear_confirm = false;
                            emitted = Some(("input-monitor.data.clear".to_string(), json!({})));
                        }
                    });
                });
            });
        emitted
    }

    fn is_selected_today(&self) -> bool {
        match (self.selected_date, self.cached.today_day) {
            (Some(s), Some(t)) => s == t,
            _ => true,
        }
    }

    fn can_go_forward(&self) -> bool {
        match (self.selected_date, self.cached.today_day) {
            (Some(s), Some(t)) => s.period_start(self.grain) < t.period_start(self.grain),
            _ => false,
        }
    }

    fn show_back_to_today(&self) -> bool {
        match (self.selected_date, self.cached.today_day) {
            (Some(s), Some(t)) => s.period_start(self.grain) != t.period_start(self.grain),
            _ => false,
        }
    }

    fn shift_period(&mut self, delta: i32) {
        if delta > 0 && !self.can_go_forward() {
            return;
        }
        let anchor = self
            .selected_date
            .or(self.cached.selected_day)
            .or(self.cached.today_day);
        if let Some(date) = anchor {
            let mut next = date.shift_period(self.grain, delta);
            if let Some(today) = self.cached.today_day
                && next > today
            {
                next = today;
            }
            self.selected_date = Some(next);
        }
    }

    fn current_period_label(&self) -> &'static str {
        match self.grain {
            "month" => "回到本月",
            "quarter" => "回到本季度",
            "year" => "回到今年",
            _ => "回到今天",
        }
    }

    fn previous_period_label(&self) -> &'static str {
        match self.grain {
            "month" => "上个月",
            "quarter" => "上一季度",
            "year" => "上一年",
            _ => "前一天",
        }
    }

    fn next_period_label(&self) -> &'static str {
        match self.grain {
            "month" => "下个月",
            "quarter" => "下一季度",
            "year" => "下一年",
            _ => "后一天",
        }
    }
}

fn metric_card(ui: &mut Ui<'_>, glyph: &str, title: &str, primary: &str, secondary: &str) {
    let accent = ui.theme().accent;
    let accent_fg = ui.theme().accent_foreground;
    ui.card().children(|ui| {
        ui.row().gap(10).items_center().children(|ui| {
            ui.row()
                .size(36, 36)
                .center()
                .rounded_md()
                .bg(accent)
                .children(|ui| {
                    ui.text(glyph).font_semibold().text_color(accent_fg);
                });
            ui.column().gap(2).w_fill().children(|ui| {
                ui.text(title).text_sm().muted();
                ui.text(primary)
                    .text_size(20)
                    .font_semibold()
                    .tabular_nums(true)
                    .truncate();
                ui.text(secondary).text_sm().muted().truncate();
            });
        });
    });
}

fn read_i64(obj: &serde_json::Map<String, Value>, key: &str) -> i64 {
    obj.get(key)
        .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f.round() as i64)))
        .unwrap_or(0)
}

fn read_f64(obj: &serde_json::Map<String, Value>, key: &str) -> f64 {
    obj.get(key).and_then(Value::as_f64).unwrap_or(0.0)
}

fn read_f64_vec(value: Option<&Value>, expected_len: usize) -> Vec<f64> {
    let mut out = vec![0.0_f64; expected_len];
    let Some(val) = value else {
        return out;
    };
    if let Some(arr) = val.as_array() {
        for (idx, item) in arr.iter().take(expected_len).enumerate() {
            out[idx] = item.as_f64().unwrap_or(0.0);
        }
    } else if let Some(map) = val.as_object() {
        for (k, v) in map {
            if let Ok(idx) = k.parse::<usize>()
                && idx < expected_len
            {
                out[idx] = v.as_f64().unwrap_or(0.0);
            }
        }
    }
    out
}

fn hash_value(value: &Value) -> u64 {
    let mut hasher = DefaultHasher::new();
    value.to_string().hash(&mut hasher);
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use cpui::accesskit::{Action, ActionRequest, NodeId, Role, TreeId};
    use cpui::{App, Context, Offscreen, Theme};

    struct Harness {
        page: Page,
        snapshot: Value,
        commands: Vec<(String, Value)>,
    }

    impl Harness {
        fn new(snapshot: Value) -> Self {
            Self {
                page: Page::default(),
                snapshot,
                commands: Vec::new(),
            }
        }
    }

    impl App for Harness {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            if let Some(cmd) = self.page.show(ui, &self.snapshot) {
                self.commands.push(cmd);
            }
        }
    }

    fn live_snapshot() -> Value {
        json!({
            "metrics": {
                "day": "2026-08-18",
                "keyCount": 12,
                "clickCount": 5,
                "scrollCount": 3,
                "moveDistance": 420.0,
                "keyDurationMs": 1500,
                "activeInputSeconds": 30.0,
                "activeAppSeconds": 120.0,
                "interactionSeconds": 45.0
            },
            "fatigue": {
                "value": 15.0,
                "threshold": 100.0,
                "isResting": false,
                "isPaused": false,
                "percentage": 15
            },
            "frontAppName": "记事本",
            "captureRunning": false,
            "screenLocked": false,
            "storageNotice": null,
            "restRemainingSeconds": 0,
            "restTotalSeconds": 300
        })
    }

    fn first_snapshot_payload() -> Value {
        let mut snap = live_snapshot();
        snap["_command"] = json!("input-monitor.snapshot");
        snap["_busy"] = json!(false);
        snap["enabled"] = json!(false);
        snap
    }

    fn buttons_by_label(ctx: &Context, label: &str) -> Vec<NodeId> {
        ctx.accessibility()
            .nodes
            .into_iter()
            .filter(|(_, node)| node.role() == Role::Button && node.label() == Some(label))
            .map(|(id, _)| id)
            .collect()
    }

    fn click_request(node: NodeId) -> ActionRequest {
        ActionRequest {
            action: Action::Click,
            target_tree: TreeId::ROOT,
            target_node: node,
            data: None,
        }
    }

    #[test]
    fn capture_action_from_first_snapshot() {
        let mut target = Offscreen::new(1024.0, 768.0, 1.0).expect("create offscreen target");
        let mut ctx = Context::new(Theme::light());
        let mut app = Harness::new(first_snapshot_payload());

        // First read is input-monitor.snapshot (no stats payload yet, captureRunning=false).
        // Must never auto-enable capture and must expose live counters and Start controls.
        ctx.frame(&mut target, &mut app);
        assert!(!app.page.has_stats());
        assert!(app.page.cached.has_live_snapshot);
        assert!(!app.page.capture_enabled());
        assert!(!app.page.capture_running());
        assert_eq!(app.page.cached.key_count, 12);
        assert_eq!(app.page.cached.click_count, 5);
        assert_eq!(app.page.cached.scroll_count, 3);
        assert_eq!(app.page.capture_status_label().0, "记录已暂停");
        assert_eq!(
            app.commands,
            vec![(
                "input-monitor.stats".to_string(),
                json!({ "day": "2026-08-18", "grain": "day", "dimension": "mouse" })
            )]
        );
        app.commands.clear();

        // Trigger the one-click Start collection button inside the initial overview.
        let start_buttons = buttons_by_label(&ctx, "开始记录");
        assert!(
            start_buttons.len() >= 2,
            "expected Start control in both toolbar and initial overview"
        );
        assert!(ctx.accessibility_action(click_request(start_buttons[1])));
        ctx.frame(&mut target, &mut app);
        assert_eq!(
            app.commands,
            vec![(
                "input-monitor.capture".to_string(),
                json!({ "running": true })
            )]
        );
        // Never optimistically claim capture is enabled or running before host confirmation.
        assert!(!app.page.capture_enabled());
        assert!(!app.page.capture_running());
        assert_eq!(app.page.pending_capture, Some(true));
        assert_eq!(app.page.capture_status_label().0, "正在开启记录…");
        app.commands.clear();

        // While pending (even before host flips _busy=true), controls stay disabled and ignore clicks.
        let pending_buttons = buttons_by_label(&ctx, "正在开启…");
        assert!(pending_buttons.len() >= 2);
        for btn in pending_buttons {
            assert!(!ctx.accessibility_action(click_request(btn)));
        }
        ctx.frame(&mut target, &mut app);
        assert!(app.commands.is_empty());

        // Host marks _busy=true; controls remain disabled with no repeated capture request.
        app.snapshot = json!({
            "_command": "input-monitor.capture",
            "_busy": true,
            "snapshot": live_snapshot()
        });
        ctx.frame(&mut target, &mut app);
        let busy_buttons = buttons_by_label(&ctx, "正在开启…");
        assert!(busy_buttons.len() >= 2);
        assert!(!ctx.accessibility_action(click_request(busy_buttons[0])));
        ctx.frame(&mut target, &mut app);
        assert!(app.commands.is_empty());

        // Capture error clears pending, ignores stale echoed enabled=true, and shows honest failure.
        let same_err = json!({
            "_command": "input-monitor.capture",
            "_busy": false,
            "_error": "后台未响应",
            "enabled": true,
            "snapshot": live_snapshot()
        });
        app.snapshot = same_err.clone();
        ctx.frame(&mut target, &mut app);
        assert_eq!(app.page.pending_capture, None);
        assert!(!app.page.capture_enabled());
        assert!(!app.page.capture_running());
        assert!(ctx.accessibility().nodes.iter().any(|(_, node)| {
            node.role() == Role::Alert && node.label() == Some("切换状态失败")
        }));

        // Retrying with the exact same error payload after a _busy=true cycle still clears pending.
        let retry_buttons = buttons_by_label(&ctx, "开始记录");
        assert!(!retry_buttons.is_empty());
        assert!(ctx.accessibility_action(click_request(retry_buttons[0])));
        ctx.frame(&mut target, &mut app);
        assert_eq!(
            app.commands,
            vec![(
                "input-monitor.capture".to_string(),
                json!({ "running": true })
            )]
        );
        app.commands.clear();
        // Unchanged error snapshot before _busy=true must keep pending locked.
        ctx.frame(&mut target, &mut app);
        assert_eq!(app.page.pending_capture, Some(true));
        let retry_pending = buttons_by_label(&ctx, "正在开启…");
        assert!(!retry_pending.is_empty());
        assert!(!ctx.accessibility_action(click_request(retry_pending[0])));
        assert!(app.commands.is_empty());
        app.snapshot = json!({
            "_command": "input-monitor.capture",
            "_busy": true,
            "snapshot": live_snapshot()
        });
        ctx.frame(&mut target, &mut app);
        app.snapshot = same_err;
        ctx.frame(&mut target, &mut app);
        assert_eq!(app.page.pending_capture, None);

        // Retry succeeds with host.rs's honest enabled=true, running=false response.
        let start_again = buttons_by_label(&ctx, "开始记录");
        assert!(start_again.len() >= 2);
        assert!(ctx.accessibility_action(click_request(start_again[1])));
        ctx.frame(&mut target, &mut app);
        app.commands.clear();
        app.snapshot = json!({
            "_command": "input-monitor.capture",
            "_busy": false,
            "enabled": true,
            "running": false,
            "snapshot": live_snapshot()
        });
        ctx.frame(&mut target, &mut app);
        assert_eq!(app.page.pending_capture, None);
        assert!(app.page.capture_enabled());
        assert!(!app.page.capture_running());
        assert_eq!(app.page.capture_status_label().0, "已开启，暂未运行");

        // One-click Pause sends exact { "running": false } request and waits honestly.
        let pause_buttons = buttons_by_label(&ctx, "暂停记录");
        assert!(pause_buttons.len() >= 2);
        assert!(ctx.accessibility_action(click_request(pause_buttons[1])));
        ctx.frame(&mut target, &mut app);
        assert_eq!(
            app.commands,
            vec![(
                "input-monitor.capture".to_string(),
                json!({ "running": false })
            )]
        );
        assert_eq!(app.page.pending_capture, Some(false));
        assert!(app.page.capture_enabled());
        app.commands.clear();

        // Confirm stopped response updates status honestly back to default-off.
        app.snapshot = json!({
            "_command": "input-monitor.capture",
            "_busy": false,
            "enabled": false,
            "running": false,
            "snapshot": live_snapshot()
        });
        ctx.frame(&mut target, &mut app);
        assert_eq!(app.page.pending_capture, None);
        assert!(!app.page.capture_enabled());
        assert!(!app.page.capture_running());
        assert_eq!(app.page.capture_status_label().0, "记录已暂停");
    }
}
