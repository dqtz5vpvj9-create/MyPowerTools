//! Legacy CareUEyes INI importer and original ScreenEase JSON settings importer.

use std::collections::HashMap;
use std::fs;
use std::path::Path;

use chrono::Local;
use serde_json::{Map, Value};

use crate::shared::{
    MAX_BRIGHTNESS, MAX_KELVIN, MAX_TRANSITION_MS, MIN_BRIGHTNESS, MIN_KELVIN,
    normalize_profile_id, normalize_time_hhmm,
};
use crate::state::{
    OverlaySettings, ScreenEaseAdvancedSettings, ScreenEaseDisplayEffect, ScreenEaseHotkeyBinding,
    ScreenEaseNativeHostState, ScreenEaseProfile, ScreenEaseReminderRuntime,
    ScreenEaseReminderSettings, ScreenEaseRule, ScreenEaseScheduleSettings, ScreenEaseState,
    now_fixed, read_bool, read_i32, read_str,
};

const INI_PROFILE_IDS: &[&str] = &["office", "read", "edit", "movie", "game", "health", "custom"];

pub fn import_ini_file(path: &str) -> anyhow::Result<ScreenEaseState> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        anyhow::bail!("A CareUEyes-compatible INI settings path is required.");
    }
    let full_path = Path::new(trimmed);
    if !full_path.exists() {
        anyhow::bail!("CareUEyes settings file was not found: {}", full_path.display());
    }
    let content = fs::read_to_string(full_path)?;
    let filename = full_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("settings.ini");
    Ok(import_ini_str(&content, filename))
}

pub fn import_ini_str(content: &str, source_name: &str) -> ScreenEaseState {
    let ini = parse_ini(content);
    let defaults = ScreenEaseState::default();
    let empty = HashMap::new();
    let screen = ini.get("screen").unwrap_or(&empty);

    let profiles: Vec<ScreenEaseProfile> = INI_PROFILE_IDS
        .iter()
        .map(|source_id| create_ini_profile(source_id, screen, &defaults))
        .collect();

    let active_profile_id = map_mode(read_ini_i32(screen, "mode", 0))
        .unwrap_or("low-blue-evening")
        .to_owned();

    let def_rem = defaults.reminder();
    let reminder = if let Some(rest) = ini.get("rest") {
        ScreenEaseReminderSettings {
            enabled: read_ini_bool(rest, "enable_rest_timer", def_rem.enabled),
            auto_start_next: read_ini_bool(rest, "auto_restart_timer", def_rem.auto_start_next),
            focus_minutes: read_ini_i32(rest, "work_duration", def_rem.focus_minutes).clamp(1, 240),
            short_break_minutes: read_ini_i32(rest, "short_duration", def_rem.short_break_minutes)
                .clamp(1, 120),
            long_break_minutes: read_ini_i32(rest, "long_duration", def_rem.long_break_minutes)
                .clamp(1, 240),
            long_break_interval: read_ini_i32(
                rest,
                "long_pause_interval",
                def_rem.long_break_interval,
            )
            .clamp(1, 12),
        }
    } else {
        def_rem
    };

    let mut schedule = defaults.schedule();
    schedule.use_schedule = read_ini_bool(screen, "enablesunset", schedule.use_schedule);

    let raw_transition = read_ini_i32(screen, "transition_duration", 2000);
    let advanced = ScreenEaseAdvancedSettings {
        smooth_transitions: read_ini_bool(
            screen,
            "smooth",
            defaults.advanced().smooth_transitions,
        ),
        transition_duration_ms: ((f64::from(raw_transition) / 65.536).round() as i32)
            .clamp(0, MAX_TRANSITION_MS),
    };

    let now_local = Local::now();
    let now = now_local.fixed_offset();
    let active = profiles
        .iter()
        .find(|p| p.id == active_profile_id)
        .unwrap_or(&profiles[0]);
    let values = active.resolve_values(&schedule, now_local);

    ScreenEaseState {
        active_profile_id: active_profile_id.clone(),
        profiles: profiles.clone(),
        rules: defaults.rules,
        native_host: ScreenEaseNativeHostState {
            enabled: true,
            available: false,
            message: format!("Imported from CareUEyes INI '{source_name}'."),
            last_write_failed: false,
        },
        updated_at: now,
        reminder: Some(reminder),
        schedule: Some(schedule),
        reminder_state: Some(ScreenEaseReminderRuntime::stopped()),
        effect: Some(ScreenEaseDisplayEffect {
            enabled: true,
            profile_id: active.id.clone(),
            color_temperature_kelvin: values.color_temperature,
            brightness_percent: values.brightness,
            is_night_value: values.is_night_value,
            applied_at: now,
            hardware_write: true,
            display_id: "all".to_owned(),
        }),
        advanced: Some(advanced),
        overlay: Some(OverlaySettings::default()),
        hotkeys: Some(ScreenEaseHotkeyBinding::defaults()),
        hotkeys_need_sync: true,
    }
}

pub fn parse_ini(content: &str) -> HashMap<String, HashMap<String, String>> {
    let mut result: HashMap<String, HashMap<String, String>> = HashMap::new();
    result.insert(String::new(), HashMap::new());
    let mut current = String::new();
    for raw in content.lines() {
        let line = raw.trim().trim_start_matches('\u{FEFF}');
        if line.is_empty() || line.starts_with(';') || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') && line.len() >= 2 {
            current = line[1..line.len() - 1].trim().to_ascii_lowercase();
            result.entry(current.clone()).or_default();
            continue;
        }
        if let Some((key, val)) = line.split_once('=') {
            let key = key.trim().to_ascii_lowercase();
            if !key.is_empty() {
                result
                    .entry(current.clone())
                    .or_default()
                    .insert(key, val.trim().to_owned());
            }
        }
    }
    result
}

fn create_ini_profile(
    source_id: &str,
    screen: &HashMap<String, String>,
    defaults: &ScreenEaseState,
) -> ScreenEaseProfile {
    let target_id = match source_id {
        "office" => "day-office",
        "read" => "long-read",
        "edit" => "detail-work",
        "movie" => "warm-video",
        "game" => "bright-focus",
        "health" => "low-blue-evening",
        "custom" => "personal",
        other => other,
    };
    let fallback = defaults.find_profile(target_id).unwrap();
    let brightness = read_ini_i32(screen, &format!("{source_id}_brightness"), fallback.brightness)
        .clamp(MIN_BRIGHTNESS, MAX_BRIGHTNESS);
    let color_temperature = read_ini_i32(
        screen,
        &format!("{source_id}_colortemp"),
        fallback.color_temperature,
    )
    .clamp(MIN_KELVIN, MAX_KELVIN);
    let night_brightness = read_ini_i32(
        screen,
        &format!("{source_id}_night_brightness"),
        fallback.effective_night_brightness(),
    )
    .clamp(MIN_BRIGHTNESS, MAX_BRIGHTNESS);
    let night_color_temperature = read_ini_i32(
        screen,
        &format!("{source_id}_night_colortemp"),
        fallback.effective_night_color_temperature(),
    )
    .clamp(MIN_KELVIN, MAX_KELVIN);
    ScreenEaseProfile {
        id: target_id.to_owned(),
        name: fallback.name.clone(),
        brightness,
        color_temperature,
        night_brightness,
        night_color_temperature,
    }
}

fn map_mode(mode: i32) -> Option<&'static str> {
    match mode {
        1 => Some("long-read"),
        2 => Some("detail-work"),
        3 => Some("warm-video"),
        4 => Some("bright-focus"),
        9 => Some("low-blue-evening"),
        10 => Some("day-office"),
        _ => None,
    }
}

fn read_ini_i32(map: &HashMap<String, String>, key: &str, fallback: i32) -> i32 {
    map.get(key)
        .and_then(|raw| raw.trim().parse::<i32>().ok())
        .unwrap_or(fallback)
}

fn read_ini_bool(map: &HashMap<String, String>, key: &str, fallback: bool) -> bool {
    let Some(raw) = map.get(key) else {
        return fallback;
    };
    match raw.trim() {
        "1" => true,
        "0" => false,
        other => other
            .to_ascii_lowercase()
            .parse::<bool>()
            .unwrap_or(fallback),
    }
}

/// Attempts to import an original standalone ScreenEase `settings.json` file.
/// Returns `None` if `path` is missing, unreadable, or invalid JSON.
pub fn import_legacy_settings_file(path: &Path) -> Option<ScreenEaseState> {
    if !path.is_file() {
        return None;
    }
    let content = fs::read_to_string(path).ok()?;
    let trimmed = content.trim_start_matches('\u{FEFF}');
    let Value::Object(root) = serde_json::from_str::<Value>(trimmed).ok()? else {
        return None;
    };
    Some(import_legacy_settings_json(&root))
}

/// Imports the original standalone ScreenEase `settings.json` schema into the unified state.
pub fn import_legacy_settings_json(root: &Map<String, Value>) -> ScreenEaseState {
    let defaults = ScreenEaseState::default();
    let mut profiles: Vec<ScreenEaseProfile> = match root.get("profiles") {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_object)
            .map(parse_legacy_profile)
            .filter(|p| p.validate().is_empty())
            .collect(),
        _ => Vec::new(),
    };
    if profiles.is_empty() {
        profiles = defaults.profiles.clone();
    }

    let mut active_profile_id = normalize_profile_id(
        read_str(root, "activeProfileId")
            .as_deref()
            .or_else(|| Some(profiles[0].id.as_str())),
    );
    if !profiles
        .iter()
        .any(|p| p.id.eq_ignore_ascii_case(&active_profile_id))
    {
        active_profile_id = profiles[0].id.clone();
    }

    let schedule = ScreenEaseScheduleSettings {
        use_night_values: read_bool(root, "useNightValues").unwrap_or(true),
        use_schedule: read_bool(root, "useSchedule").unwrap_or(false),
        sunrise: normalize_time_hhmm(read_str(root, "sunrise").as_deref(), "07:00"),
        sunset: normalize_time_hhmm(read_str(root, "sunset").as_deref(), "19:00"),
    };

    let empty = Map::new();
    let rem_obj = root
        .get("restTimer")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let reminder = ScreenEaseReminderSettings {
        enabled: read_bool(rem_obj, "enabled").unwrap_or(false),
        auto_start_next: read_bool(rem_obj, "autoStart").unwrap_or(false),
        focus_minutes: read_i32(rem_obj, "workMinutes").unwrap_or(25).clamp(1, 240),
        short_break_minutes: read_i32(rem_obj, "shortBreakMinutes")
            .unwrap_or(5)
            .clamp(1, 120),
        long_break_minutes: read_i32(rem_obj, "longBreakMinutes")
            .unwrap_or(15)
            .clamp(1, 240),
        long_break_interval: read_i32(rem_obj, "longBreakEveryWorkSessions")
            .unwrap_or(4)
            .clamp(1, 12),
    };

    let now_local = Local::now();
    let now = now_fixed();
    let profile = profiles
        .iter()
        .find(|p| p.id.eq_ignore_ascii_case(&active_profile_id))
        .unwrap_or(&profiles[0]);
    let values = profile.resolve_values(&schedule, now_local);
    let enabled = read_bool(root, "enabled").unwrap_or(false);

    let advanced = ScreenEaseAdvancedSettings {
        smooth_transitions: read_bool(root, "smoothTransitions").unwrap_or(true),
        transition_duration_ms: read_legacy_transition_ms(root),
    };
    let overlay = root
        .get("overlay")
        .and_then(Value::as_object)
        .map(OverlaySettings::from_json)
        .unwrap_or_default();
    let hotkeys = match root.get("hotkeys") {
        Some(Value::Array(items)) => {
            let parsed: Vec<ScreenEaseHotkeyBinding> = items
                .iter()
                .filter_map(Value::as_object)
                .map(parse_legacy_hotkey)
                .collect();
            ScreenEaseHotkeyBinding::normalize(&parsed)
        }
        _ => ScreenEaseHotkeyBinding::defaults(),
    };

    ScreenEaseState {
        active_profile_id: active_profile_id.clone(),
        profiles,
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
        native_host: ScreenEaseNativeHostState {
            enabled: true,
            available: false,
            message: "Imported from the original ScreenEase settings; gamma-ramp writes are enabled when the local display session supports them.".to_owned(),
            last_write_failed: false,
        },
        updated_at: now,
        reminder: Some(reminder),
        schedule: Some(schedule),
        reminder_state: Some(ScreenEaseReminderRuntime::stopped()),
        effect: Some(ScreenEaseDisplayEffect {
            enabled,
            profile_id: active_profile_id,
            color_temperature_kelvin: values.color_temperature,
            brightness_percent: values.brightness,
            is_night_value: values.is_night_value,
            applied_at: now,
            hardware_write: true,
            display_id: "all".to_owned(),
        }),
        advanced: Some(advanced),
        overlay: Some(overlay),
        hotkeys: Some(hotkeys),
        hotkeys_need_sync: true,
    }
}

fn parse_legacy_profile(obj: &Map<String, Value>) -> ScreenEaseProfile {
    let brightness = read_i32(obj, "brightnessPercent")
        .unwrap_or(85)
        .clamp(MIN_BRIGHTNESS, MAX_BRIGHTNESS);
    let color_temperature = read_i32(obj, "colorTemperatureKelvin")
        .unwrap_or(5000)
        .clamp(MIN_KELVIN, MAX_KELVIN);
    ScreenEaseProfile {
        id: normalize_profile_id(read_str(obj, "id").as_deref().or(Some("personal"))),
        name: read_str(obj, "name").unwrap_or_else(|| "我的方案".to_owned()),
        brightness,
        color_temperature,
        night_brightness: read_i32(obj, "nightBrightnessPercent")
            .unwrap_or(brightness)
            .clamp(MIN_BRIGHTNESS, MAX_BRIGHTNESS),
        night_color_temperature: read_i32(obj, "nightColorTemperatureKelvin")
            .unwrap_or(color_temperature)
            .clamp(MIN_KELVIN, MAX_KELVIN),
    }
}

fn read_legacy_transition_ms(root: &Map<String, Value>) -> i32 {
    if let Some(ms) = read_i32(root, "transitionDurationMs") {
        return ms.clamp(0, MAX_TRANSITION_MS);
    }
    if let Some(raw) = read_str(root, "transitionDuration") {
        let trimmed = raw.trim();
        let (negative, body) = match trimmed.strip_prefix('-') {
            Some(rest) => (true, rest),
            None => (false, trimmed),
        };
        let (days, time_part) = match body.split_once('.') {
            Some((prefix, rest)) if !prefix.contains(':') && rest.contains(':') => {
                (prefix.parse::<f64>().ok().unwrap_or(0.0), rest)
            }
            _ => (0.0, body),
        };
        let parts: Vec<&str> = time_part.split(':').collect();
        if parts.len() == 3
            && let (Ok(h), Ok(m)) = (parts[0].parse::<f64>(), parts[1].parse::<f64>())
            && let Ok(s) = parts[2].parse::<f64>()
        {
            let total_ms = ((days * 86_400.0 + h * 3600.0 + m * 60.0 + s) * 1000.0).round();
            let signed = if negative { -total_ms } else { total_ms };
            return (signed as i32).clamp(0, MAX_TRANSITION_MS);
        }
    }
    2000
}

fn parse_legacy_hotkey(obj: &Map<String, Value>) -> ScreenEaseHotkeyBinding {
    let id = obj
        .get("action")
        .and_then(resolve_hotkey_action)
        .map(str::to_owned)
        .or_else(|| read_str(obj, "id"))
        .unwrap_or_default();
    ScreenEaseHotkeyBinding {
        id,
        gesture: read_str(obj, "gesture").unwrap_or_default(),
        enabled: read_bool(obj, "enabled").unwrap_or(false),
    }
}

fn resolve_hotkey_action(action: &Value) -> Option<&'static str> {
    if let Some(n) = action.as_i64() {
        return resolve_hotkey_action_index(n);
    }
    let text = action.as_str()?.trim();
    if let Ok(n) = text.parse::<i64>() {
        return resolve_hotkey_action_index(n);
    }
    match text.to_ascii_lowercase().as_str() {
        "toggleenabled" => Some("toggle-enabled"),
        "increasebrightness" => Some("brightness-up"),
        "decreasebrightness" => Some("brightness-down"),
        "increasecolortemperature" => Some("temperature-up"),
        "decreasecolortemperature" => Some("temperature-down"),
        "applylongreadprofile" => Some("long-read-profile"),
        "applylowblueeveningprofile" => Some("low-blue-evening-profile"),
        "toggleoverlay" => Some("toggle-overlay"),
        _ => None,
    }
}

fn resolve_hotkey_action_index(index: i64) -> Option<&'static str> {
    match index {
        0 => Some("toggle-enabled"),
        1 => Some("brightness-up"),
        2 => Some("brightness-down"),
        3 => Some("temperature-up"),
        4 => Some("temperature-down"),
        5 => Some("long-read-profile"),
        6 => Some("low-blue-evening-profile"),
        7 => Some("toggle-overlay"),
        _ => None,
    }
}
