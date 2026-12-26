//! Persistent ScreenEase state model, atomic file store with corruption recovery,
//! settings revision store, schema, validation, and reminder/schedule engines.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::Duration;

use chrono::{DateTime, FixedOffset, Local, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Timelike, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::shared::{
    DEFAULT_OVERLAY_COLOR, HOTKEY_DEFINITIONS, MAX_BRIGHTNESS, MAX_KELVIN, MAX_OVERLAY_OPACITY,
    MAX_TRANSITION_MS, MIN_BRIGHTNESS, MIN_KELVIN, MODULE_ID, hotkey_definition_by_id,
    is_night_minutes, normalize_color_hex, normalize_gesture, normalize_profile_id,
    normalize_time_hhmm, parse_hhmm,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct ScreenEaseProfile {
    #[serde(alias = "id")]
    pub id: String,
    #[serde(alias = "name")]
    pub name: String,
    #[serde(alias = "brightness")]
    pub brightness: i32,
    #[serde(alias = "colorTemperature")]
    pub color_temperature: i32,
    #[serde(default = "neg_one", alias = "nightBrightness")]
    pub night_brightness: i32,
    #[serde(default = "neg_one", alias = "nightColorTemperature")]
    pub night_color_temperature: i32,
}

fn neg_one() -> i32 {
    -1
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolvedProfileValues {
    pub brightness: i32,
    pub color_temperature: i32,
    pub is_night_value: bool,
}

impl ScreenEaseProfile {
    pub fn effective_night_brightness(&self) -> i32 {
        if self.night_brightness < 0 {
            self.brightness
        } else {
            self.night_brightness
        }
    }

    pub fn effective_night_color_temperature(&self) -> i32 {
        if self.night_color_temperature < 0 {
            self.color_temperature
        } else {
            self.night_color_temperature
        }
    }

    pub fn validate(&self) -> Vec<String> {
        let mut messages = Vec::new();
        if self.id.trim().is_empty() {
            messages.push("profile id is required.".to_owned());
        }
        if self.name.trim().is_empty() {
            messages.push("profile name is required.".to_owned());
        }
        if !(MIN_BRIGHTNESS..=MAX_BRIGHTNESS).contains(&self.brightness) {
            messages.push("brightness must be between 1 and 150.".to_owned());
        }
        if !(MIN_KELVIN..=MAX_KELVIN).contains(&self.color_temperature) {
            messages.push("colorTemperature must be between 1000 and 10000.".to_owned());
        }
        if !(MIN_BRIGHTNESS..=MAX_BRIGHTNESS).contains(&self.effective_night_brightness()) {
            messages.push("nightBrightness must be between 1 and 150.".to_owned());
        }
        if !(MIN_KELVIN..=MAX_KELVIN).contains(&self.effective_night_color_temperature()) {
            messages.push("nightColorTemperature must be between 1000 and 10000.".to_owned());
        }
        messages
    }

    pub fn resolve_values(
        &self,
        schedule: &ScreenEaseScheduleSettings,
        now: DateTime<Local>,
    ) -> ResolvedProfileValues {
        let use_night = schedule.use_night_values && schedule.use_schedule && schedule.is_night(now);
        if use_night {
            ResolvedProfileValues {
                brightness: self.effective_night_brightness(),
                color_temperature: self.effective_night_color_temperature(),
                is_night_value: true,
            }
        } else {
            ResolvedProfileValues {
                brightness: self.brightness,
                color_temperature: self.color_temperature,
                is_night_value: false,
            }
        }
    }

    pub fn from_json(obj: &Map<String, Value>) -> Self {
        let id = normalize_profile_id(read_str(obj, "id").as_deref());
        let name = read_str(obj, "name")
            .or_else(|| read_str(obj, "id"))
            .unwrap_or_default();
        let brightness = read_i32(obj, "brightness").unwrap_or(70);
        let color_temperature = read_i32(obj, "colorTemperature").unwrap_or(5200);
        let night_brightness = read_i32(obj, "nightBrightness").unwrap_or(brightness);
        let night_color_temperature =
            read_i32(obj, "nightColorTemperature").unwrap_or(color_temperature);
        Self {
            id,
            name,
            brightness,
            color_temperature,
            night_brightness,
            night_color_temperature,
        }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "name": self.name,
            "brightness": self.brightness,
            "colorTemperature": self.color_temperature,
            "nightBrightness": self.effective_night_brightness(),
            "nightColorTemperature": self.effective_night_color_temperature(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct ScreenEaseRule {
    #[serde(alias = "id")]
    pub id: String,
    #[serde(alias = "profileId")]
    pub profile_id: String,
    #[serde(default = "default_true", alias = "enabled")]
    pub enabled: bool,
    #[serde(default, alias = "condition")]
    pub condition: String,
}

fn default_true() -> bool {
    true
}

impl ScreenEaseRule {
    pub fn from_json(obj: &Map<String, Value>) -> Self {
        Self {
            id: read_str(obj, "id").unwrap_or_default(),
            profile_id: normalize_profile_id(read_str(obj, "profileId").as_deref()),
            enabled: read_bool(obj, "enabled").unwrap_or(true),
            condition: read_str(obj, "condition").unwrap_or_default(),
        }
    }

    pub fn to_json(&self, profile_name: &str) -> Value {
        json!({
            "id": self.id,
            "profileId": self.profile_id,
            "profileName": profile_name,
            "enabled": self.enabled,
            "condition": self.condition,
            "state": if self.enabled { "ready" } else { "disabled" },
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct ScreenEaseNativeHostState {
    #[serde(default = "default_true", alias = "enabled")]
    pub enabled: bool,
    #[serde(default, alias = "available")]
    pub available: bool,
    #[serde(default, alias = "message")]
    pub message: String,
    #[serde(default, alias = "lastWriteFailed")]
    pub last_write_failed: bool,
}

impl ScreenEaseNativeHostState {
    pub fn default_state() -> Self {
        Self {
            enabled: true,
            available: false,
            message: "ScreenEase gamma-ramp hardware writes are enabled when the local display session supports them.".to_owned(),
            last_write_failed: false,
        }
    }

    pub fn from_json(obj: &Map<String, Value>) -> Self {
        Self {
            enabled: read_bool(obj, "enabled").unwrap_or(true),
            available: read_bool(obj, "available").unwrap_or(false),
            message: read_str(obj, "message").unwrap_or_else(|| {
                "ScreenEase native host is pending; state/profile management is available."
                    .to_owned()
            }),
            last_write_failed: read_bool(obj, "lastWriteFailed").unwrap_or(false),
        }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "enabled": self.enabled,
            "available": self.available,
            "state": if self.available { "ready" } else { "native-host-required" },
            "message": self.message,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct ScreenEaseDisplayEffect {
    #[serde(default, alias = "enabled")]
    pub enabled: bool,
    #[serde(default = "default_active_profile", alias = "profileId")]
    pub profile_id: String,
    #[serde(default = "default_evening_kelvin", alias = "colorTemperatureKelvin")]
    pub color_temperature_kelvin: i32,
    #[serde(default = "default_evening_brightness", alias = "brightnessPercent")]
    pub brightness_percent: i32,
    #[serde(default, alias = "isNightValue")]
    pub is_night_value: bool,
    #[serde(default = "now_fixed", alias = "appliedAt")]
    pub applied_at: DateTime<FixedOffset>,
    #[serde(default = "default_true", alias = "hardwareWrite")]
    pub hardware_write: bool,
    #[serde(default = "default_all_displays", alias = "displayId")]
    pub display_id: String,
}

fn default_active_profile() -> String {
    "low-blue-evening".to_owned()
}
fn default_evening_kelvin() -> i32 {
    3700
}
fn default_evening_brightness() -> i32 {
    75
}
fn default_all_displays() -> String {
    "all".to_owned()
}
pub fn now_fixed() -> DateTime<FixedOffset> {
    Local::now().fixed_offset()
}

impl ScreenEaseDisplayEffect {
    pub fn from_json(obj: &Map<String, Value>) -> Self {
        let applied_at = read_str(obj, "appliedAt")
            .and_then(|s| DateTime::parse_from_rfc3339(&s).ok())
            .unwrap_or_else(now_fixed);
        Self {
            enabled: read_bool(obj, "enabled").unwrap_or(false),
            profile_id: normalize_profile_id(
                read_str(obj, "profileId")
                    .as_deref()
                    .or(Some("low-blue-evening")),
            ),
            color_temperature_kelvin: read_i32(obj, "colorTemperatureKelvin")
                .unwrap_or(3700)
                .clamp(MIN_KELVIN, MAX_KELVIN),
            brightness_percent: read_i32(obj, "brightnessPercent")
                .unwrap_or(75)
                .clamp(MIN_BRIGHTNESS, MAX_BRIGHTNESS),
            is_night_value: read_bool(obj, "isNightValue").unwrap_or(false),
            applied_at,
            hardware_write: read_bool(obj, "hardwareWrite").unwrap_or(true),
            display_id: read_str(obj, "displayId").unwrap_or_else(default_all_displays),
        }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "enabled": self.enabled,
            "profileId": self.profile_id,
            "colorTemperatureKelvin": self.color_temperature_kelvin,
            "brightnessPercent": self.brightness_percent,
            "isNightValue": self.is_night_value,
            "appliedAt": self.applied_at.to_rfc3339(),
            "hardwareWrite": self.hardware_write,
            "displayId": self.display_id,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct ScreenEaseReminderSettings {
    #[serde(default, alias = "enabled")]
    pub enabled: bool,
    #[serde(default, alias = "autoStartNext")]
    pub auto_start_next: bool,
    #[serde(default = "default_focus_min", alias = "focusMinutes")]
    pub focus_minutes: i32,
    #[serde(default = "default_short_break_min", alias = "shortBreakMinutes")]
    pub short_break_minutes: i32,
    #[serde(default = "default_long_break_min", alias = "longBreakMinutes")]
    pub long_break_minutes: i32,
    #[serde(default = "default_long_break_interval", alias = "longBreakInterval")]
    pub long_break_interval: i32,
}

fn default_focus_min() -> i32 {
    25
}
fn default_short_break_min() -> i32 {
    5
}
fn default_long_break_min() -> i32 {
    15
}
fn default_long_break_interval() -> i32 {
    4
}

impl Default for ScreenEaseReminderSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            auto_start_next: false,
            focus_minutes: 25,
            short_break_minutes: 5,
            long_break_minutes: 15,
            long_break_interval: 4,
        }
    }
}

impl ScreenEaseReminderSettings {
    pub fn from_json(obj: &Map<String, Value>) -> Self {
        let d = Self::default();
        Self {
            enabled: read_bool(obj, "enabled").unwrap_or(d.enabled),
            auto_start_next: read_bool(obj, "autoStartNext").unwrap_or(d.auto_start_next),
            focus_minutes: read_i32(obj, "focusMinutes")
                .unwrap_or(d.focus_minutes)
                .clamp(1, 240),
            short_break_minutes: read_i32(obj, "shortBreakMinutes")
                .unwrap_or(d.short_break_minutes)
                .clamp(1, 120),
            long_break_minutes: read_i32(obj, "longBreakMinutes")
                .unwrap_or(d.long_break_minutes)
                .clamp(1, 240),
            long_break_interval: read_i32(obj, "longBreakInterval")
                .unwrap_or(d.long_break_interval)
                .clamp(1, 12),
        }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "enabled": self.enabled,
            "autoStartNext": self.auto_start_next,
            "focusMinutes": self.focus_minutes,
            "shortBreakMinutes": self.short_break_minutes,
            "longBreakMinutes": self.long_break_minutes,
            "longBreakInterval": self.long_break_interval,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct ScreenEaseScheduleSettings {
    #[serde(default = "default_true", alias = "useNightValues")]
    pub use_night_values: bool,
    #[serde(default, alias = "useSchedule")]
    pub use_schedule: bool,
    #[serde(default = "default_sunrise", alias = "sunrise")]
    pub sunrise: String,
    #[serde(default = "default_sunset", alias = "sunset")]
    pub sunset: String,
}

fn default_sunrise() -> String {
    "07:00".to_owned()
}
fn default_sunset() -> String {
    "19:00".to_owned()
}

impl Default for ScreenEaseScheduleSettings {
    fn default() -> Self {
        Self {
            use_night_values: true,
            use_schedule: false,
            sunrise: default_sunrise(),
            sunset: default_sunset(),
        }
    }
}

impl ScreenEaseScheduleSettings {
    pub fn from_json(obj: &Map<String, Value>) -> Self {
        let d = Self::default();
        Self {
            use_night_values: read_bool(obj, "useNightValues").unwrap_or(d.use_night_values),
            use_schedule: read_bool(obj, "useSchedule").unwrap_or(d.use_schedule),
            sunrise: normalize_time_hhmm(read_str(obj, "sunrise").as_deref(), &d.sunrise),
            sunset: normalize_time_hhmm(read_str(obj, "sunset").as_deref(), &d.sunset),
        }
    }

    pub fn is_night(&self, now: DateTime<Local>) -> bool {
        self.is_night_in_tz(now)
    }

    /// Evaluates whether `now` falls inside the night window for any `TimeZone`.
    pub fn is_night_in_tz<Tz: TimeZone>(&self, now: DateTime<Tz>) -> bool {
        let (sr_h, sr_m) = parse_hhmm(&self.sunrise).unwrap_or((7, 0));
        let (ss_h, ss_m) = parse_hhmm(&self.sunset).unwrap_or((19, 0));
        let now_min = now.hour() * 60 + now.minute();
        is_night_minutes(now_min, sr_h * 60 + sr_m, ss_h * 60 + ss_m)
    }

    /// Computes the next local sunrise or sunset strictly after `now` for event-driven scheduling.
    pub fn next_transition(&self, now: DateTime<Local>) -> Option<DateTime<Utc>> {
        self.next_transition_in_tz(now, &Local)
    }

    /// Timezone-parameterized next sunrise/sunset transition strictly after `now`.
    /// Handles DST spring-forward gaps by advancing to the first valid local minute after the gap
    /// and checking up to two days ahead.
    pub fn next_transition_in_tz<Tz: TimeZone>(
        &self,
        now: DateTime<Tz>,
        tz: &Tz,
    ) -> Option<DateTime<Utc>> {
        if !self.use_night_values || !self.use_schedule {
            return None;
        }
        let (sr_h, sr_m) = parse_hhmm(&self.sunrise)?;
        let (ss_h, ss_m) = parse_hhmm(&self.sunset)?;
        if sr_h == ss_h && sr_m == ss_m {
            return None;
        }
        let now_utc = now.to_utc();
        let today = now.date_naive();
        let mut candidates = Vec::with_capacity(6);
        for offset in 0_u64..=2 {
            let Some(date) = today.checked_add_days(chrono::Days::new(offset)) else {
                continue;
            };
            for (h, m) in [(sr_h, sr_m), (ss_h, ss_m)] {
                if let Some(utc) = tz_datetime_to_utc(tz, date, h, m)
                    && utc > now_utc
                {
                    candidates.push(utc);
                }
            }
        }
        candidates.into_iter().min()
    }

    pub fn to_json(&self) -> Value {
        json!({
            "useNightValues": self.use_night_values,
            "useSchedule": self.use_schedule,
            "sunrise": self.sunrise,
            "sunset": self.sunset,
        })
    }
}

fn tz_datetime_to_utc<Tz: TimeZone>(
    tz: &Tz,
    date: NaiveDate,
    hour: u32,
    minute: u32,
) -> Option<DateTime<Utc>> {
    let time = NaiveTime::from_hms_opt(hour, minute, 0)?;
    let start = NaiveDateTime::new(date, time);
    if let Some(dt) = tz
        .from_local_datetime(&start)
        .earliest()
        .or_else(|| tz.from_local_datetime(&start).latest())
    {
        return Some(dt.to_utc());
    }
    // DST spring-forward gap: find the first valid instant after the skipped window.
    for extra_min in 1_i64..=180 {
        let candidate = start + chrono::Duration::minutes(extra_min);
        if let Some(dt) = tz
            .from_local_datetime(&candidate)
            .earliest()
            .or_else(|| tz.from_local_datetime(&candidate).latest())
        {
            return Some(dt.to_utc());
        }
    }
    None
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct ScreenEaseReminderRuntime {
    #[serde(default = "default_stopped", alias = "phase")]
    pub phase: String,
    #[serde(default, alias = "startedAt")]
    pub started_at: Option<DateTime<FixedOffset>>,
    #[serde(default, alias = "endsAt")]
    pub ends_at: Option<DateTime<FixedOffset>>,
    #[serde(default, alias = "pausedRemainingSeconds")]
    pub paused_remaining_seconds: Option<i32>,
    #[serde(default, alias = "pausedFrom")]
    pub paused_from: Option<String>,
    #[serde(default, alias = "completedWorkSessions")]
    pub completed_work_sessions: i32,
}

pub const PHASE_STOPPED: &str = "stopped";
pub const PHASE_WORK: &str = "work";
pub const PHASE_SHORT_BREAK: &str = "short-break";
pub const PHASE_LONG_BREAK: &str = "long-break";
pub const PHASE_PAUSED: &str = "paused";

fn default_stopped() -> String {
    PHASE_STOPPED.to_owned()
}

impl Default for ScreenEaseReminderRuntime {
    fn default() -> Self {
        Self::stopped()
    }
}

impl ScreenEaseReminderRuntime {
    pub fn stopped() -> Self {
        Self {
            phase: PHASE_STOPPED.to_owned(),
            started_at: None,
            ends_at: None,
            paused_remaining_seconds: None,
            paused_from: None,
            completed_work_sessions: 0,
        }
    }

    pub fn start(settings: &ScreenEaseReminderSettings, now: DateTime<Utc>) -> Self {
        let now_fixed = now.fixed_offset();
        let ends = (now + chrono::Duration::minutes(i64::from(settings.focus_minutes))).fixed_offset();
        Self {
            phase: PHASE_WORK.to_owned(),
            started_at: Some(now_fixed),
            ends_at: Some(ends),
            paused_remaining_seconds: None,
            paused_from: None,
            completed_work_sessions: 0,
        }
    }

    pub fn pause(&self, now: DateTime<Utc>) -> Self {
        if self.phase == PHASE_STOPPED || self.phase == PHASE_PAUSED {
            return self.clone();
        }
        let remaining = self
            .ends_at
            .map(|end| remaining_ceil_seconds(end, now))
            .unwrap_or(0)
            .clamp(0, i32::MAX as i64) as i32;
        Self {
            phase: PHASE_PAUSED.to_owned(),
            started_at: self.started_at,
            ends_at: None,
            paused_remaining_seconds: Some(remaining),
            paused_from: Some(self.phase.clone()),
            completed_work_sessions: self.completed_work_sessions,
        }
    }

    pub fn resume(&self, now: DateTime<Utc>) -> Self {
        if self.phase != PHASE_PAUSED {
            return self.clone();
        }
        let remaining = self.paused_remaining_seconds.unwrap_or(0).max(0);
        let phase = match self.paused_from.as_deref() {
            Some(PHASE_WORK) | Some(PHASE_SHORT_BREAK) | Some(PHASE_LONG_BREAK) => {
                self.paused_from.clone().unwrap()
            }
            _ => PHASE_WORK.to_owned(),
        };
        Self {
            phase,
            started_at: Some(now.fixed_offset()),
            ends_at: Some((now + chrono::Duration::seconds(i64::from(remaining))).fixed_offset()),
            paused_remaining_seconds: None,
            paused_from: None,
            completed_work_sessions: self.completed_work_sessions,
        }
    }

    pub fn tick(&self, settings: &ScreenEaseReminderSettings, now: DateTime<Utc>) -> Self {
        if !settings.enabled {
            return Self::stopped();
        }
        if self.phase == PHASE_STOPPED {
            return if settings.auto_start_next {
                Self::start(settings, now)
            } else {
                self.clone()
            };
        }
        if self.phase == PHASE_PAUSED {
            return self.clone();
        }
        let Some(ends_at) = self.ends_at else {
            return self.clone();
        };
        if now < ends_at.to_utc() {
            return self.clone();
        }
        if self.phase == PHASE_WORK {
            let completed = self.completed_work_sessions + 1;
            let interval = settings.long_break_interval.max(1);
            let long_break = completed % interval == 0;
            let minutes = if long_break {
                settings.long_break_minutes
            } else {
                settings.short_break_minutes
            };
            return Self {
                phase: if long_break {
                    PHASE_LONG_BREAK.to_owned()
                } else {
                    PHASE_SHORT_BREAK.to_owned()
                },
                started_at: Some(now.fixed_offset()),
                ends_at: Some((now + chrono::Duration::minutes(i64::from(minutes))).fixed_offset()),
                paused_remaining_seconds: None,
                paused_from: None,
                completed_work_sessions: completed,
            };
        }
        if self.phase == PHASE_SHORT_BREAK || self.phase == PHASE_LONG_BREAK {
            return Self {
                phase: PHASE_WORK.to_owned(),
                started_at: Some(now.fixed_offset()),
                ends_at: Some(
                    (now + chrono::Duration::minutes(i64::from(settings.focus_minutes)))
                        .fixed_offset(),
                ),
                paused_remaining_seconds: None,
                paused_from: None,
                completed_work_sessions: self.completed_work_sessions,
            };
        }
        self.clone()
    }

    /// Advances a reminder timer without cancelling an explicitly started or paused session
    /// when automatic reminders are disabled in settings.
    pub(crate) fn advance(&self, settings: &ScreenEaseReminderSettings, now: DateTime<Utc>) -> Self {
        if self.phase == PHASE_STOPPED {
            return if settings.enabled && settings.auto_start_next {
                Self::start(settings, now)
            } else {
                self.clone()
            };
        }
        if self.phase == PHASE_PAUSED {
            return self.clone();
        }
        let mut active_settings = settings.clone();
        active_settings.enabled = true;
        self.tick(&active_settings, now)
    }

    pub fn to_json(&self, now: DateTime<Utc>) -> Value {
        let remaining_seconds = if self.phase == PHASE_PAUSED {
            i64::from(self.paused_remaining_seconds.unwrap_or(0).max(0))
        } else if let Some(ends_at) = self.ends_at {
            remaining_ceil_seconds(ends_at, now)
        } else {
            0
        };
        json!({
            "phase": self.phase,
            "startedAt": self.started_at.map(|t| t.to_rfc3339()),
            "endsAt": self.ends_at.map(|t| t.to_rfc3339()),
            "pausedRemainingSeconds": self.paused_remaining_seconds,
            "pausedFrom": self.paused_from,
            "completedWorkSessions": self.completed_work_sessions,
            "remainingSeconds": remaining_seconds,
        })
    }
}

fn remaining_ceil_seconds(ends_at: DateTime<FixedOffset>, now: DateTime<Utc>) -> i64 {
    let millis = ends_at.to_utc().signed_duration_since(now).num_milliseconds();
    if millis <= 0 {
        0
    } else {
        (millis + 999) / 1000
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct ScreenEaseAdvancedSettings {
    #[serde(default = "default_true", alias = "smoothTransitions")]
    pub smooth_transitions: bool,
    #[serde(default = "default_transition_ms", alias = "transitionDurationMs")]
    pub transition_duration_ms: i32,
}

fn default_transition_ms() -> i32 {
    2000
}

impl Default for ScreenEaseAdvancedSettings {
    fn default() -> Self {
        Self {
            smooth_transitions: true,
            transition_duration_ms: 2000,
        }
    }
}

impl ScreenEaseAdvancedSettings {
    pub fn from_json(obj: &Map<String, Value>) -> Self {
        Self {
            smooth_transitions: read_bool(obj, "smoothTransitions").unwrap_or(true),
            transition_duration_ms: read_i32(obj, "transitionDurationMs")
                .unwrap_or(2000)
                .clamp(0, MAX_TRANSITION_MS),
        }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "smoothTransitions": self.smooth_transitions,
            "transitionDurationMs": self.transition_duration_ms,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct OverlaySettings {
    #[serde(default, alias = "enabled")]
    pub enabled: bool,
    #[serde(default = "default_overlay_opacity", alias = "opacityPercent")]
    pub opacity_percent: i32,
    #[serde(default = "default_overlay_color", alias = "colorHex")]
    pub color_hex: String,
}

fn default_overlay_opacity() -> i32 {
    18
}
fn default_overlay_color() -> String {
    DEFAULT_OVERLAY_COLOR.to_owned()
}

impl Default for OverlaySettings {
    fn default() -> Self {
        Self {
            enabled: false,
            opacity_percent: 18,
            color_hex: default_overlay_color(),
        }
    }
}

impl OverlaySettings {
    pub fn normalized(&self) -> Self {
        Self {
            enabled: self.enabled,
            opacity_percent: self.opacity_percent.clamp(0, MAX_OVERLAY_OPACITY),
            color_hex: normalize_color_hex(Some(&self.color_hex)),
        }
    }

    pub fn from_json(obj: &Map<String, Value>) -> Self {
        Self {
            enabled: read_bool(obj, "enabled").unwrap_or(false),
            opacity_percent: read_i32(obj, "opacityPercent").unwrap_or(18),
            color_hex: read_str(obj, "colorHex").unwrap_or_else(default_overlay_color),
        }
        .normalized()
    }

    pub fn to_json(&self) -> Value {
        json!({
            "enabled": self.enabled,
            "opacityPercent": self.opacity_percent,
            "colorHex": self.color_hex,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverlayState {
    pub enabled: bool,
    pub opacity_percent: i32,
    pub color_hex: String,
    pub window_count: i32,
    pub state: String,
    pub message: String,
}

impl OverlayState {
    pub fn hidden(color_hex: &str, message: &str) -> Self {
        Self {
            enabled: false,
            opacity_percent: 0,
            color_hex: normalize_color_hex(Some(color_hex)),
            window_count: 0,
            state: "hidden".to_owned(),
            message: message.to_owned(),
        }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "enabled": self.enabled,
            "opacityPercent": self.opacity_percent,
            "colorHex": self.color_hex,
            "windowCount": self.window_count,
            "state": self.state,
            "message": self.message,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct ScreenEaseHotkeyBinding {
    #[serde(alias = "id")]
    pub id: String,
    #[serde(default, alias = "gesture")]
    pub gesture: String,
    #[serde(default, alias = "enabled")]
    pub enabled: bool,
}

impl ScreenEaseHotkeyBinding {
    pub fn defaults() -> Vec<Self> {
        HOTKEY_DEFINITIONS
            .iter()
            .map(|def| Self {
                id: def.id.to_owned(),
                gesture: def.default_gesture.to_owned(),
                enabled: false,
            })
            .collect()
    }

    pub fn normalize(bindings: &[Self]) -> Vec<Self> {
        let mut map: HashMap<String, &Self> = HashMap::new();
        for binding in bindings {
            let trimmed = binding.id.trim();
            if !trimmed.is_empty() {
                map.insert(trimmed.to_ascii_lowercase(), binding);
            }
        }
        Self::defaults()
            .into_iter()
            .map(|fallback| {
                let key = fallback.id.to_ascii_lowercase();
                if let Some(supplied) = map.get(&key) {
                    let gesture = normalize_gesture(&supplied.gesture);
                    Self {
                        id: fallback.id,
                        enabled: supplied.enabled && !gesture.is_empty(),
                        gesture,
                    }
                } else {
                    fallback
                }
            })
            .collect()
    }

    pub fn from_json(obj: &Map<String, Value>) -> Self {
        Self {
            id: read_str(obj, "id").unwrap_or_default(),
            gesture: read_str(obj, "gesture").unwrap_or_default(),
            enabled: read_bool(obj, "enabled").unwrap_or(false),
        }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "gesture": self.gesture,
            "enabled": self.enabled,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct ScreenEaseState {
    #[serde(alias = "activeProfileId")]
    pub active_profile_id: String,
    #[serde(alias = "profiles")]
    pub profiles: Vec<ScreenEaseProfile>,
    #[serde(alias = "rules")]
    pub rules: Vec<ScreenEaseRule>,
    #[serde(alias = "nativeHost")]
    pub native_host: ScreenEaseNativeHostState,
    #[serde(alias = "updatedAt")]
    pub updated_at: DateTime<FixedOffset>,
    #[serde(default, alias = "reminder")]
    pub reminder: Option<ScreenEaseReminderSettings>,
    #[serde(default, alias = "schedule")]
    pub schedule: Option<ScreenEaseScheduleSettings>,
    #[serde(default, alias = "reminderState")]
    pub reminder_state: Option<ScreenEaseReminderRuntime>,
    #[serde(default, alias = "effect")]
    pub effect: Option<ScreenEaseDisplayEffect>,
    #[serde(default, alias = "advanced")]
    pub advanced: Option<ScreenEaseAdvancedSettings>,
    #[serde(default, alias = "overlay")]
    pub overlay: Option<OverlaySettings>,
    #[serde(default, alias = "hotkeys")]
    pub hotkeys: Option<Vec<ScreenEaseHotkeyBinding>>,
    #[serde(default, alias = "hotkeysNeedSync")]
    pub hotkeys_need_sync: bool,
}

impl Default for ScreenEaseState {
    fn default() -> Self {
        let now = now_fixed();
        Self {
            active_profile_id: "low-blue-evening".to_owned(),
            profiles: default_profiles(),
            rules: vec![
                ScreenEaseRule {
                    id: "evening".to_owned(),
                    profile_id: "low-blue-evening".to_owned(),
                    enabled: true,
                    condition: "local-time >= sunset".to_owned(),
                },
                ScreenEaseRule {
                    id: "morning".to_owned(),
                    profile_id: "day-office".to_owned(),
                    enabled: true,
                    condition: "local-time >= sunrise".to_owned(),
                },
            ],
            native_host: ScreenEaseNativeHostState::default_state(),
            updated_at: now,
            reminder: Some(ScreenEaseReminderSettings::default()),
            schedule: Some(ScreenEaseScheduleSettings::default()),
            reminder_state: Some(ScreenEaseReminderRuntime::stopped()),
            effect: Some(ScreenEaseDisplayEffect {
                enabled: false,
                profile_id: "low-blue-evening".to_owned(),
                color_temperature_kelvin: 3700,
                brightness_percent: 75,
                is_night_value: false,
                applied_at: now,
                hardware_write: true,
                display_id: "all".to_owned(),
            }),
            advanced: Some(ScreenEaseAdvancedSettings::default()),
            overlay: Some(OverlaySettings::default()),
            hotkeys: Some(ScreenEaseHotkeyBinding::defaults()),
            hotkeys_need_sync: false,
        }
    }
}

pub fn default_profiles() -> Vec<ScreenEaseProfile> {
    vec![
        ScreenEaseProfile {
            id: "day-office".to_owned(),
            name: "日间办公".to_owned(),
            brightness: 100,
            color_temperature: 6500,
            night_brightness: 90,
            night_color_temperature: 5000,
        },
        ScreenEaseProfile {
            id: "long-read".to_owned(),
            name: "长读柔光".to_owned(),
            brightness: 85,
            color_temperature: 5000,
            night_brightness: 75,
            night_color_temperature: 4200,
        },
        ScreenEaseProfile {
            id: "detail-work".to_owned(),
            name: "细节清晰".to_owned(),
            brightness: 90,
            color_temperature: 6500,
            night_brightness: 85,
            night_color_temperature: 5000,
        },
        ScreenEaseProfile {
            id: "warm-video".to_owned(),
            name: "影音暖光".to_owned(),
            brightness: 85,
            color_temperature: 4500,
            night_brightness: 75,
            night_color_temperature: 3700,
        },
        ScreenEaseProfile {
            id: "bright-focus".to_owned(),
            name: "高亮专注".to_owned(),
            brightness: 95,
            color_temperature: 6500,
            night_brightness: 85,
            night_color_temperature: 5000,
        },
        ScreenEaseProfile {
            id: "low-blue-evening".to_owned(),
            name: "夜间低蓝".to_owned(),
            brightness: 75,
            color_temperature: 3700,
            night_brightness: 65,
            night_color_temperature: 3200,
        },
        ScreenEaseProfile {
            id: "personal".to_owned(),
            name: "我的方案".to_owned(),
            brightness: 85,
            color_temperature: 5000,
            night_brightness: 75,
            night_color_temperature: 4200,
        },
    ]
}

impl ScreenEaseState {
    pub fn find_profile(&self, id: &str) -> Option<&ScreenEaseProfile> {
        let normalized = normalize_profile_id(Some(id));
        self.profiles
            .iter()
            .find(|p| p.id.eq_ignore_ascii_case(&normalized))
    }

    pub fn reminder(&self) -> ScreenEaseReminderSettings {
        self.reminder.clone().unwrap_or_default()
    }

    pub fn schedule(&self) -> ScreenEaseScheduleSettings {
        self.schedule.clone().unwrap_or_default()
    }

    pub fn reminder_state(&self) -> ScreenEaseReminderRuntime {
        self.reminder_state.clone().unwrap_or_default()
    }

    pub fn effect(&self) -> ScreenEaseDisplayEffect {
        if let Some(effect) = &self.effect {
            return effect.clone();
        }
        let profile = self
            .find_profile(&self.active_profile_id)
            .or_else(|| self.profiles.first());
        let (profile_id, values) = if let Some(p) = profile {
            (p.id.clone(), p.resolve_values(&self.schedule(), Local::now()))
        } else {
            (
                "low-blue-evening".to_owned(),
                ResolvedProfileValues {
                    brightness: 75,
                    color_temperature: 3700,
                    is_night_value: false,
                },
            )
        };
        ScreenEaseDisplayEffect {
            enabled: false,
            profile_id,
            color_temperature_kelvin: values.color_temperature,
            brightness_percent: values.brightness,
            is_night_value: values.is_night_value,
            applied_at: self.updated_at,
            hardware_write: true,
            display_id: "all".to_owned(),
        }
    }

    pub fn advanced(&self) -> ScreenEaseAdvancedSettings {
        self.advanced.clone().unwrap_or_default()
    }

    pub fn overlay(&self) -> OverlaySettings {
        self.overlay
            .clone()
            .unwrap_or_default()
            .normalized()
    }

    pub fn hotkeys(&self) -> Vec<ScreenEaseHotkeyBinding> {
        match &self.hotkeys {
            Some(list) => ScreenEaseHotkeyBinding::normalize(list),
            None => ScreenEaseHotkeyBinding::defaults(),
        }
    }

    pub fn advance_reminder(&mut self, now: DateTime<Utc>) -> bool {
        let current = self.reminder_state();
        let next = current.advance(&self.reminder(), now);
        if next != current {
            self.reminder_state = Some(next);
            self.updated_at = now.fixed_offset();
            true
        } else {
            false
        }
    }

    pub fn profiles_json(&self) -> Value {
        json!({
            "activeProfileId": self.active_profile_id,
            "profiles": self.profiles.iter().map(ScreenEaseProfile::to_json).collect::<Vec<_>>(),
        })
    }

    pub fn rules_json(&self) -> Value {
        let rules: Vec<Value> = self
            .rules
            .iter()
            .map(|rule| {
                let name = self
                    .find_profile(&rule.profile_id)
                    .map(|p| p.name.as_str())
                    .unwrap_or("");
                rule.to_json(name)
            })
            .collect();
        json!({ "rules": rules })
    }

    pub fn to_settings_values(&self) -> Value {
        json!({
            "activeProfileId": self.active_profile_id,
            "profiles": self.profiles.iter().map(ScreenEaseProfile::to_json).collect::<Vec<_>>(),
            "rules": self.rules.iter().map(|rule| {
                let name = self.find_profile(&rule.profile_id).map(|p| p.name.as_str()).unwrap_or("");
                rule.to_json(name)
            }).collect::<Vec<_>>(),
            "nativeHost": self.native_host.to_json(),
            "effect": self.effect().to_json(),
            "reminder": self.reminder().to_json(),
            "schedule": self.schedule().to_json(),
            "advanced": self.advanced().to_json(),
            "overlay": self.overlay().to_json(),
            "hotkeys": self.hotkeys().iter().map(ScreenEaseHotkeyBinding::to_json).collect::<Vec<_>>(),
        })
    }

    pub fn to_settings_snapshot(&self, revision: u64) -> Value {
        json!({
            "moduleId": MODULE_ID,
            "revision": revision,
            "values": self.to_settings_values(),
            "updatedAt": self.updated_at.to_rfc3339(),
        })
    }

    pub fn from_settings(
        values: &Map<String, Value>,
        reminder_state: Option<ScreenEaseReminderRuntime>,
        current_effect: Option<ScreenEaseDisplayEffect>,
    ) -> Self {
        let defaults = Self::default();
        let mut profiles: Vec<ScreenEaseProfile> = match values.get("profiles") {
            Some(Value::Array(items)) => {
                let mut dedup: Vec<ScreenEaseProfile> = Vec::new();
                for item in items.iter().filter_map(Value::as_object) {
                    let parsed = ScreenEaseProfile::from_json(item);
                    if parsed.validate().is_empty() {
                        dedup.retain(|existing| !existing.id.eq_ignore_ascii_case(&parsed.id));
                        dedup.push(parsed);
                    }
                }
                dedup
            }
            _ => defaults.profiles.clone(),
        };
        if profiles.is_empty() {
            profiles = defaults.profiles.clone();
        }
        let rules = match values.get("rules") {
            Some(Value::Array(items)) => items
                .iter()
                .filter_map(Value::as_object)
                .map(ScreenEaseRule::from_json)
                .collect(),
            _ => defaults.rules.clone(),
        };
        let mut active_profile_id = normalize_profile_id(
            read_str(values, "activeProfileId")
                .as_deref()
                .or(Some(&defaults.active_profile_id)),
        );
        if !profiles
            .iter()
            .any(|p| p.id.eq_ignore_ascii_case(&active_profile_id))
        {
            active_profile_id = profiles[0].id.clone();
        }
        let native_host = values
            .get("nativeHost")
            .and_then(Value::as_object)
            .map(ScreenEaseNativeHostState::from_json)
            .unwrap_or_else(|| defaults.native_host.clone());
        let reminder = values
            .get("reminder")
            .and_then(Value::as_object)
            .map(ScreenEaseReminderSettings::from_json)
            .unwrap_or_else(|| defaults.reminder());
        let schedule = values
            .get("schedule")
            .and_then(Value::as_object)
            .map(ScreenEaseScheduleSettings::from_json)
            .unwrap_or_else(|| defaults.schedule());
        let mut effect = values
            .get("effect")
            .and_then(Value::as_object)
            .map(ScreenEaseDisplayEffect::from_json)
            .or(current_effect)
            .unwrap_or_else(|| defaults.effect());
        effect.profile_id = normalize_profile_id(Some(&effect.profile_id));
        if !profiles
            .iter()
            .any(|p| p.id.eq_ignore_ascii_case(&effect.profile_id))
        {
            effect.profile_id = active_profile_id.clone();
        }
        let advanced = values
            .get("advanced")
            .and_then(Value::as_object)
            .map(ScreenEaseAdvancedSettings::from_json)
            .unwrap_or_else(|| defaults.advanced());
        let overlay = values
            .get("overlay")
            .and_then(Value::as_object)
            .map(OverlaySettings::from_json)
            .unwrap_or_else(|| defaults.overlay());
        let hotkeys = match values.get("hotkeys") {
            Some(Value::Array(items)) => {
                let parsed: Vec<ScreenEaseHotkeyBinding> = items
                    .iter()
                    .filter_map(Value::as_object)
                    .map(ScreenEaseHotkeyBinding::from_json)
                    .collect();
                ScreenEaseHotkeyBinding::normalize(&parsed)
            }
            _ => defaults.hotkeys(),
        };
        Self {
            active_profile_id,
            profiles,
            rules,
            native_host,
            updated_at: now_fixed(),
            reminder: Some(reminder),
            schedule: Some(schedule),
            reminder_state: Some(reminder_state.unwrap_or_else(ScreenEaseReminderRuntime::stopped)),
            effect: Some(effect),
            advanced: Some(advanced),
            overlay: Some(overlay),
            hotkeys: Some(hotkeys),
            hotkeys_need_sync: false,
        }
    }
}

pub fn validate_settings_patch(patch: &Map<String, Value>) -> Vec<String> {
    let mut messages = Vec::new();
    if let Some(active) = patch.get("activeProfileId")
        && !active.is_null()
    {
        match active.as_str() {
            Some(s) if !s.trim().is_empty() => {}
            Some(_) => messages.push("activeProfileId cannot be empty.".to_owned()),
            None => messages.push("activeProfileId must be a string.".to_owned()),
        }
    }
    if let Some(Value::Array(profiles)) = patch.get("profiles") {
        for obj in profiles.iter().filter_map(Value::as_object) {
            messages.extend(ScreenEaseProfile::from_json(obj).validate());
        }
    }
    if let Some(Value::Object(native_host)) = patch.get("nativeHost")
        && let Some(enabled) = native_host.get("enabled")
        && !enabled.is_null()
        && !enabled.is_boolean()
    {
        messages.push("nativeHost.enabled must be a boolean.".to_owned());
    }
    if let Some(hotkeys_val) = patch.get("hotkeys")
        && !hotkeys_val.is_null()
    {
        match hotkeys_val.as_array() {
            None => messages.push("hotkeys must be an array.".to_owned()),
            Some(items) => {
                let mut seen_enabled: HashMap<String, String> = HashMap::new();
                for (idx, item) in items.iter().enumerate() {
                    let Some(obj) = item.as_object() else {
                        messages.push(format!("hotkeys[{idx}] must be an object."));
                        continue;
                    };
                    let id = read_str(obj, "id").unwrap_or_default();
                    if hotkey_definition_by_id(&id).is_none() {
                        messages.push(format!("hotkeys[{idx}].id '{id}' is unsupported."));
                    }
                    if let Some(enabled_node) = obj.get("enabled")
                        && !enabled_node.is_null()
                        && !enabled_node.is_boolean()
                    {
                        messages.push(format!("hotkeys[{idx}].enabled must be a boolean."));
                    }
                    let enabled = read_bool(obj, "enabled").unwrap_or(false);
                    let gesture = read_str(obj, "gesture").unwrap_or_default();
                    let normalized = normalize_gesture(&gesture);
                    if enabled {
                        if normalized.is_empty() {
                            messages.push(format!(
                                "hotkeys[{idx}].gesture is required when enabled."
                            ));
                        } else if let Err(err) =
                            crate::integration::parse_hotkey_gesture(&normalized, true)
                        {
                            messages.push(format!("hotkeys[{idx}].gesture: {err}"));
                        } else if let Ok(parsed) =
                            crate::integration::parse_hotkey_gesture(&normalized, true)
                        {
                            let key = parsed.normalized.to_ascii_lowercase();
                            if let Some(other) = seen_enabled.get(&key) {
                                messages.push(format!(
                                    "hotkeys[{idx}].gesture '{}' conflicts with '{other}'.",
                                    parsed.normalized
                                ));
                            } else {
                                seen_enabled.insert(key, id);
                            }
                        }
                    }
                }
            }
        }
    }
    messages
}

pub fn settings_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "activeProfileId": { "type": "string", "default": "low-blue-evening" },
            "profiles": {
                "type": "array",
                "items": {
                    "type": "object",
                    "required": ["id", "name"],
                    "properties": {
                        "id": { "type": "string" },
                        "name": { "type": "string" },
                        "brightness": { "type": "integer", "minimum": 1, "maximum": 150 },
                        "colorTemperature": { "type": "integer", "minimum": 1000, "maximum": 10000 },
                        "nightBrightness": { "type": "integer", "minimum": 1, "maximum": 150 },
                        "nightColorTemperature": { "type": "integer", "minimum": 1000, "maximum": 10000 }
                    }
                }
            },
            "rules": {
                "type": "array",
                "items": {
                    "type": "object",
                    "required": ["id", "profileId", "enabled"],
                    "properties": {
                        "id": { "type": "string" },
                        "profileId": { "type": "string" },
                        "enabled": { "type": "boolean" },
                        "condition": { "type": "string" }
                    }
                }
            },
            "nativeHost": {
                "type": "object",
                "properties": {
                    "available": { "type": "boolean", "default": false },
                    "state": { "type": "string" },
                    "message": { "type": "string" }
                }
            },
            "effect": {
                "type": "object",
                "properties": {
                    "enabled": { "type": "boolean", "default": false },
                    "profileId": { "type": "string", "default": "low-blue-evening" },
                    "colorTemperatureKelvin": { "type": "integer", "minimum": 1000, "maximum": 10000, "default": 3700 },
                    "brightnessPercent": { "type": "integer", "minimum": 1, "maximum": 150, "default": 75 },
                    "isNightValue": { "type": "boolean", "default": false },
                    "appliedAt": { "type": "string", "format": "date-time" }
                }
            },
            "reminder": {
                "type": "object",
                "properties": {
                    "enabled": { "type": "boolean", "default": false },
                    "autoStartNext": { "type": "boolean", "default": false },
                    "focusMinutes": { "type": "integer", "minimum": 1, "maximum": 240, "default": 25 },
                    "shortBreakMinutes": { "type": "integer", "minimum": 1, "maximum": 120, "default": 5 },
                    "longBreakMinutes": { "type": "integer", "minimum": 1, "maximum": 240, "default": 15 },
                    "longBreakInterval": { "type": "integer", "minimum": 1, "maximum": 12, "default": 4 }
                }
            },
            "schedule": {
                "type": "object",
                "properties": {
                    "useNightValues": { "type": "boolean", "default": true },
                    "useSchedule": { "type": "boolean", "default": false },
                    "sunrise": { "type": "string", "default": "07:00" },
                    "sunset": { "type": "string", "default": "19:00" }
                }
            },
            "advanced": {
                "type": "object",
                "properties": {
                    "smoothTransitions": { "type": "boolean", "default": true },
                    "transitionDurationMs": { "type": "integer", "minimum": 0, "maximum": 120000, "default": 2000 }
                }
            },
            "overlay": {
                "type": "object",
                "properties": {
                    "enabled": { "type": "boolean", "default": false },
                    "opacityPercent": { "type": "integer", "minimum": 0, "maximum": 95, "default": 18 },
                    "colorHex": { "type": "string", "default": "#FFC98A" }
                }
            },
            "hotkeys": {
                "type": "array",
                "items": {
                    "type": "object",
                    "required": ["id", "gesture", "enabled"],
                    "properties": {
                        "id": {
                            "type": "string",
                            "enum": [
                                "toggle-enabled",
                                "brightness-up",
                                "brightness-down",
                                "temperature-up",
                                "temperature-down",
                                "long-read-profile",
                                "low-blue-evening-profile",
                                "toggle-overlay"
                            ]
                        },
                        "gesture": { "type": "string", "minLength": 1 },
                        "enabled": { "type": "boolean", "default": false }
                    },
                    "additionalProperties": false
                }
            }
        }
    })
}

pub fn merge_json_values(base: &Value, patch: &Value) -> Value {
    match (base, patch) {
        (Value::Object(base_map), Value::Object(patch_map)) => {
            let mut merged = base_map.clone();
            for (key, value) in patch_map {
                let next = match merged.get(key) {
                    Some(existing) if existing.is_object() && value.is_object() => {
                        merge_json_values(existing, value)
                    }
                    _ => value.clone(),
                };
                merged.insert(key.clone(), next);
            }
            Value::Object(merged)
        }
        _ => patch.clone(),
    }
}

/// Thread-safe JSON store with atomic temp-file writes, backup recovery, and corrupt quarantine.
pub struct ScreenEaseStore {
    path: PathBuf,
    legacy_settings_path: Option<PathBuf>,
    recovery_log_path: PathBuf,
    gate: Mutex<()>,
    last_recovery_message: Mutex<String>,
}

static QUARANTINE_SEQ: OnceLock<AtomicU64> = OnceLock::new();

impl ScreenEaseStore {
    pub fn new(root: &Path) -> Self {
        Self::with_legacy_settings_path(root, default_legacy_settings_path(root))
    }

    /// Creates a store that optionally imports a standalone legacy ScreenEase `settings.json`
    /// on first run or when migrating generated profile IDs.
    pub fn with_legacy_settings_path(root: &Path, legacy_settings_path: Option<PathBuf>) -> Self {
        Self {
            path: root.join("screenease-state.json"),
            legacy_settings_path,
            recovery_log_path: root.join("logs").join("screenease-state-recovery.log"),
            gate: Mutex::new(()),
            last_recovery_message: Mutex::new(String::new()),
        }
    }

    pub fn state_path(&self) -> &Path {
        &self.path
    }

    pub fn last_recovery_message(&self) -> String {
        self.last_recovery_message
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    pub fn ensure_defaults(&self) -> anyhow::Result<()> {
        if !self.path.exists() {
            if let Some(legacy_path) = &self.legacy_settings_path
                && let Some(imported) = crate::legacy::import_legacy_settings_file(legacy_path)
            {
                self.save(&imported)?;
                return Ok(());
            }
            self.save(&ScreenEaseState::default())?;
            return Ok(());
        }

        let mut state = self.load();
        let uses_generated_ids = state.profiles.iter().any(|p| {
            matches!(
                p.id.as_str(),
                "day" | "reading" | "clarity" | "media" | "focus" | "night" | "custom"
            )
        });
        if uses_generated_ids
            && let Some(legacy_path) = &self.legacy_settings_path
            && let Some(imported) = crate::legacy::import_legacy_settings_file(legacy_path)
        {
            self.save(&imported)?;
            return Ok(());
        }
        let defaults = ScreenEaseState::default();
        let source_profiles = state.profiles.clone();
        let migrate_legacy_active = source_profiles.len() == 3
            && source_profiles.iter().all(is_legacy_default)
            && state.active_profile_id.eq_ignore_ascii_case("day");

        let mut profiles: Vec<ScreenEaseProfile> = Vec::new();
        for profile in &source_profiles {
            let normalized = ScreenEaseProfile {
                id: normalize_profile_id(Some(&profile.id)),
                ..profile.clone()
            };
            profiles.retain(|existing| !existing.id.eq_ignore_ascii_case(&normalized.id));
            profiles.push(normalized);
        }

        let mut changed = source_profiles.len() != profiles.len()
            || source_profiles
                .iter()
                .zip(profiles.iter())
                .any(|(src, norm)| !src.id.eq_ignore_ascii_case(&norm.id));

        for built_in in &defaults.profiles {
            if let Some(pos) = profiles
                .iter()
                .position(|p| p.id.eq_ignore_ascii_case(&built_in.id))
            {
                if is_legacy_default(&profiles[pos]) {
                    profiles[pos] = built_in.clone();
                    changed = true;
                } else if profiles[pos].night_brightness < 0
                    || profiles[pos].night_color_temperature < 0
                {
                    profiles[pos].night_brightness = built_in.effective_night_brightness();
                    profiles[pos].night_color_temperature =
                        built_in.effective_night_color_temperature();
                    changed = true;
                }
            } else {
                profiles.push(built_in.clone());
                changed = true;
            }
        }

        let migrate_effect = state.effect.is_none();
        let migrate_extended =
            state.advanced.is_none() || state.overlay.is_none() || state.hotkeys.is_none();
        let migrate_writer = !state.native_host.enabled;

        if changed || migrate_legacy_active || migrate_effect || migrate_writer || migrate_extended {
            state.active_profile_id = if migrate_legacy_active {
                defaults.active_profile_id
            } else {
                normalize_profile_id(Some(&state.active_profile_id))
            };
            state.profiles = profiles;
            for rule in &mut state.rules {
                rule.profile_id = normalize_profile_id(Some(&rule.profile_id));
            }
            let mut effect = state.effect();
            effect.profile_id = normalize_profile_id(Some(&effect.profile_id));
            state.effect = Some(effect);
            state.advanced = Some(state.advanced());
            state.overlay = Some(state.overlay());
            state.hotkeys = Some(state.hotkeys());
            if migrate_writer {
                state.native_host.enabled = true;
                state.native_host.message = "ScreenEase gamma-ramp hardware writes are enabled when the local display session supports them.".to_owned();
            }
            state.updated_at = now_fixed();
            self.save(&state)?;
        }
        Ok(())
    }

    pub fn load(&self) -> ScreenEaseState {
        let _guard = self.gate.lock().unwrap_or_else(|p| p.into_inner());
        if !self.path.exists() {
            return ScreenEaseState::default();
        }
        match try_read_state(&self.path) {
            Ok(state) => state,
            Err(error) => {
                let quarantine_path = self.quarantine_corrupt_state();
                let quarantine_name = quarantine_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("corrupt.json");
                let backup_path = backup_path_for(&self.path);
                if let Ok(recovered) = try_read_state(&backup_path) {
                    let _ = fs::copy(&backup_path, &self.path);
                    let message = format!(
                        "Recovered ScreenEase settings from backup after quarantining a damaged state file as '{quarantine_name}'."
                    );
                    *self
                        .last_recovery_message
                        .lock()
                        .unwrap_or_else(|p| p.into_inner()) = message.clone();
                    self.log_recovery(&message, &error);
                    return recovered;
                }
                let defaults = ScreenEaseState::default();
                let _ = self.write_state_core(&defaults, false);
                let message = format!(
                    "ScreenEase settings were damaged and no valid backup existed. The damaged file was preserved as '{quarantine_name}' and source defaults were restored."
                );
                *self
                    .last_recovery_message
                    .lock()
                    .unwrap_or_else(|p| p.into_inner()) = message.clone();
                self.log_recovery(&message, &error);
                defaults
            }
        }
    }

    pub fn save(&self, state: &ScreenEaseState) -> anyhow::Result<()> {
        let _guard = self.gate.lock().unwrap_or_else(|p| p.into_inner());
        self.write_state_core(state, true)
    }

    fn write_state_core(&self, state: &ScreenEaseState, create_backup: bool) -> anyhow::Result<()> {
        use std::io::Write as _;

        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        if create_backup && try_read_state(&self.path).is_ok() {
            let _ = fs::copy(&self.path, backup_path_for(&self.path));
        }
        let tmp = tmp_path_for(&self.path);
        let serialized = serde_json::to_vec_pretty(state)?;
        {
            let mut file = fs::File::create(&tmp)?;
            file.write_all(&serialized)?;
            let _ = file.sync_all();
        }
        // Rust's std `fs::rename` replaces existing files atomically on both POSIX and Windows
        // (never remove the live target before knowing the rename succeeded).
        let mut last_err = None;
        for attempt in 0..5 {
            match fs::rename(&tmp, &self.path) {
                Ok(()) => return Ok(()),
                Err(err) => {
                    last_err = Some(err);
                    if attempt < 4 {
                        thread::sleep(Duration::from_millis(25 * (attempt + 1)));
                    }
                }
            }
        }
        let _ = fs::remove_file(&tmp);
        Err(last_err
            .map(Into::into)
            .unwrap_or_else(|| anyhow::anyhow!("Failed to replace ScreenEase state file.")))
    }

    fn quarantine_corrupt_state(&self) -> PathBuf {
        let seq = QUARANTINE_SEQ
            .get_or_init(|| AtomicU64::new(1))
            .fetch_add(1, Ordering::Relaxed);
        let stamp = Utc::now().format("%Y%m%d%H%M%S%3f");
        let file_name = format!(
            "{}.corrupt-{stamp}-{:x}-{seq}.json",
            self.path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("screenease-state.json"),
            std::process::id()
        );
        let quarantine_path = self
            .path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(file_name);
        if fs::rename(&self.path, &quarantine_path).is_err() {
            let _ = fs::copy(&self.path, &quarantine_path);
        }
        quarantine_path
    }

    fn log_recovery(&self, message: &str, error: &str) {
        if let Some(parent) = self.recovery_log_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let line = format!("{} {message}\n{error}\n", Utc::now().to_rfc3339());
        if let Ok(existing) = fs::read_to_string(&self.recovery_log_path) {
            let _ = fs::write(&self.recovery_log_path, format!("{existing}{line}"));
        } else {
            let _ = fs::write(&self.recovery_log_path, line);
        }
    }
}

fn backup_path_for(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(".bak");
    PathBuf::from(name)
}

fn is_temporary_data_directory(root: &Path) -> bool {
    let temp = std::env::temp_dir();
    let norm = |p: &Path| {
        std::fs::canonicalize(p)
            .unwrap_or_else(|_| p.to_path_buf())
            .to_string_lossy()
            .replace('/', "\\")
            .trim_end_matches('\\')
            .to_ascii_lowercase()
    };
    let root_norm = norm(root);
    let temp_norm = norm(&temp);
    !temp_norm.is_empty()
        && (root_norm == temp_norm || root_norm.starts_with(&format!("{temp_norm}\\")))
}

fn default_legacy_settings_path(root: &Path) -> Option<PathBuf> {
    if is_temporary_data_directory(root) {
        return None;
    }
    #[cfg(windows)]
    {
        std::env::var_os("LOCALAPPDATA")
            .filter(|v| !v.is_empty())
            .map(|local| PathBuf::from(local).join("ScreenEase").join("settings.json"))
    }
    #[cfg(not(windows))]
    {
        let _ = root;
        None
    }
}

fn tmp_path_for(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(".tmp");
    PathBuf::from(name)
}

fn try_read_state(path: &Path) -> Result<ScreenEaseState, String> {
    let content = fs::read_to_string(path).map_err(|e| format!("io: {e}"))?;
    let trimmed = content.trim_start_matches('\u{FEFF}');
    serde_json::from_str::<ScreenEaseState>(trimmed).map_err(|e| format!("json: {e}"))
}

fn is_legacy_default(profile: &ScreenEaseProfile) -> bool {
    matches!(
        (
            profile.id.as_str(),
            profile.name.as_str(),
            profile.brightness,
            profile.color_temperature
        ),
        ("day", "Day", 85, 6500)
            | ("day-office", "Day", 85, 6500)
            | ("night", "Night", 45, 4200)
            | ("low-blue-evening", "Night", 45, 4200)
            | ("focus", "Focus", 70, 5200)
            | ("bright-focus", "Focus", 70, 5200)
    )
}

/// Persisted monotonically increasing settings revision counter (`settings.revision`).
pub struct SettingsRevisionStore {
    path: PathBuf,
    current: AtomicU64,
    write_gate: Mutex<()>,
}

impl SettingsRevisionStore {
    pub fn new(root: &Path) -> Self {
        let path = root.join("settings.revision");
        let current = read_revision(&path);
        Self {
            path,
            current: AtomicU64::new(current),
            write_gate: Mutex::new(()),
        }
    }

    pub fn current(&self) -> u64 {
        self.current.load(Ordering::SeqCst)
    }

    pub fn commit(&self, revision: u64) -> anyhow::Result<()> {
        use std::io::Write as _;

        let _guard = self.write_gate.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let tmp = tmp_path_for(&self.path);
        {
            let mut file = fs::File::create(&tmp)?;
            file.write_all(revision.to_string().as_bytes())?;
            let _ = file.sync_all();
        }
        let mut last_err = None;
        for attempt in 0..5 {
            match fs::rename(&tmp, &self.path) {
                Ok(()) => {
                    self.current.store(revision, Ordering::SeqCst);
                    return Ok(());
                }
                Err(err) => {
                    last_err = Some(err);
                    if attempt < 4 {
                        thread::sleep(Duration::from_millis(25 * (attempt + 1)));
                    }
                }
            }
        }
        let _ = fs::remove_file(&tmp);
        Err(last_err
            .map(Into::into)
            .unwrap_or_else(|| anyhow::anyhow!("Failed to commit ScreenEase settings revision.")))
    }
}

fn read_revision(path: &Path) -> u64 {
    fs::read_to_string(path)
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(1)
}

pub fn read_str(obj: &Map<String, Value>, key: &str) -> Option<String> {
    match obj.get(key)? {
        Value::String(s) => Some(s.clone()),
        Value::Null => None,
        other => Some(other.to_string().trim_matches('"').to_owned()),
    }
}

pub fn read_bool(obj: &Map<String, Value>, key: &str) -> Option<bool> {
    match obj.get(key)? {
        Value::Bool(b) => Some(*b),
        Value::String(s) => s.trim().parse::<bool>().ok(),
        _ => None,
    }
}

pub fn read_i32(obj: &Map<String, Value>, key: &str) -> Option<i32> {
    match obj.get(key)? {
        Value::Number(n) => n
            .as_i64()
            .and_then(|v| i32::try_from(v).ok())
            .or_else(|| n.as_f64().map(|v| v.round() as i32)),
        Value::String(s) => s.trim().parse::<i32>().ok(),
        _ => None,
    }
}

pub fn read_u64(obj: &Map<String, Value>, key: &str) -> Option<u64> {
    match obj.get(key)? {
        Value::Number(n) => n.as_u64(),
        Value::String(s) => s.trim().parse::<u64>().ok(),
        _ => None,
    }
}
