//! Codex quota parsing, session JSONL tail reader, and tray tooltip formatting.
//!
//! Direct port of `src/MyPowerTools.Platform.Abstractions/CodexQuotaReader.cs` and
//! `MacStatusItemTrayService.BuildQuotaToolTip` / `MptQuotaAccentColor`.

use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::MacError;

/// Default interval between successful Codex quota refreshes (5 minutes).
pub const QUOTA_REFRESH_INTERVAL: Duration = Duration::from_secs(300);
/// Retry interval after an unavailable or failed quota refresh (1 minute).
pub const QUOTA_RETRY_INTERVAL: Duration = Duration::from_secs(60);
/// Tail byte budget per session JSONL file (4 MiB).
pub const SESSION_TAIL_BYTES: u64 = 4 * 1024 * 1024;
/// Maximum number of recent session JSONL files scanned per refresh.
pub const MAX_SESSION_FILES: usize = 32;

/// One quota rate-limit bucket window (e.g. 5-hour or 7-day window).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CodexQuotaWindow {
    pub used_percent: f64,
    pub window_minutes: Option<i32>,
    pub resets_at_unix: Option<i64>,
}

impl CodexQuotaWindow {
    /// Remaining percentage rounded with banker's rounding (`MidpointRounding.ToEven`).
    pub fn remaining_percent(&self) -> i32 {
        (100.0 - self.used_percent)
            .clamp(0.0, 100.0)
            .round_ties_even() as i32
    }
}

/// Snapshot of Codex total quota windows.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CodexQuotaSnapshot {
    pub short_window: Option<CodexQuotaWindow>,
    pub weekly_window: Option<CodexQuotaWindow>,
    pub source: String,
}

impl CodexQuotaSnapshot {
    /// Preferred display bucket: weekly window if present, otherwise short window.
    pub fn display_window(&self) -> Option<&CodexQuotaWindow> {
        self.weekly_window.as_ref().or(self.short_window.as_ref())
    }
}

/// Returns the refresh delay following a quota update (`5m` on success, `1m` retry otherwise).
pub const fn next_quota_refresh_delay(updated_ok: bool) -> Duration {
    if updated_ok {
        QUOTA_REFRESH_INTERVAL
    } else {
        QUOTA_RETRY_INTERVAL
    }
}

/// Returns the sRGB accent color `(r, g, b, a)` matching legacy `MptQuotaAccentColor`.
pub const fn quota_accent_color(remaining_percent: i32) -> (u8, u8, u8, u8) {
    if remaining_percent >= 50 {
        (25, 195, 125, 255)
    } else if remaining_percent >= 20 {
        (250, 170, 45, 255)
    } else {
        (245, 75, 85, 255)
    }
}

/// Parses a JSON-RPC `account/rateLimits/read` response from `codex app-server --stdio`.
pub fn parse_app_server_response(json: &str) -> Result<CodexQuotaSnapshot, MacError> {
    let root: Value = serde_json::from_str(json)?;
    let result = root
        .get("result")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            MacError::Serialization("Codex rate-limit response has no result object.".to_owned())
        })?;

    let rate_limits = result
        .get("rateLimitsByLimitId")
        .or_else(|| result.get("rate_limits_by_limit_id"))
        .and_then(find_codex_limit)
        .or_else(|| {
            result
                .get("rateLimits")
                .or_else(|| result.get("rate_limits"))
                .filter(|v| v.is_object())
        })
        .ok_or_else(|| {
            MacError::Serialization(
                "Codex rate-limit response has no total quota bucket.".to_owned(),
            )
        })?;

    parse_rate_limits(rate_limits, "app-server")
}

/// Parses a single `token_count` JSONL line from a Codex session log.
pub fn parse_session_event(json: &str) -> Result<CodexQuotaSnapshot, MacError> {
    let root: Value = serde_json::from_str(json)?;
    let payload = root
        .get("payload")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            MacError::Serialization(
                "Session event has no Codex token-count rate limits.".to_owned(),
            )
        })?;

    let event_type = read_string_from_map(payload, "type");
    if !matches!(event_type.as_deref(), Some("token_count" | "tokenCount")) {
        return Err(MacError::Serialization(
            "Session event is not a token_count record.".to_owned(),
        ));
    }

    let rate_limits = payload
        .get("rate_limits")
        .or_else(|| payload.get("rateLimits"))
        .filter(|v| v.is_object())
        .ok_or_else(|| {
            MacError::Serialization(
                "Session event has no Codex token-count rate limits.".to_owned(),
            )
        })?;

    parse_rate_limits(rate_limits, "sessions")
}

/// Scans the tail of the newest JSONL session files under `sessions_root`.
///
/// Always takes an explicit directory so callers and tests stay strictly isolated.
pub fn read_quota_from_sessions_dir(sessions_root: &Path) -> Result<CodexQuotaSnapshot, MacError> {
    if !sessions_root.is_dir() {
        return Err(MacError::Io(format!(
            "Codex sessions directory was not found: {}",
            sessions_root.display()
        )));
    }

    let mut files: Vec<(SystemTime, PathBuf)> = Vec::new();
    collect_jsonl_files(sessions_root, &mut files)?;
    files.sort_by(|a, b| b.0.cmp(&a.0));
    files.truncate(MAX_SESSION_FILES);

    for (_, path) in files {
        let text = read_tail_utf8(&path, SESSION_TAIL_BYTES)?;
        for raw_line in text.lines().rev() {
            let line = raw_line.trim_end_matches('\r');
            let has_token = line.contains("\"token_count\"") || line.contains("\"tokenCount\"");
            let has_limits = line.contains("\"rate_limits\"") || line.contains("\"rateLimits\"");
            if !has_token || !has_limits {
                continue;
            }
            if let Ok(snapshot) = parse_session_event(line) {
                return Ok(snapshot);
            }
        }
    }

    Err(MacError::Io(
        "No Codex total rate-limit event was found in recent sessions.".to_owned(),
    ))
}

/// Builds the status item tooltip text matching `MacStatusItemTrayService.BuildQuotaToolTip`.
pub fn build_quota_tooltip(
    base_tooltip: &str,
    snapshot: &CodexQuotaSnapshot,
    now_unix: i64,
) -> String {
    let mut parts = Vec::with_capacity(3);
    let trimmed = base_tooltip.trim();
    if !trimmed.is_empty() {
        parts.push(trimmed.to_owned());
    }
    if let Some(weekly) = &snapshot.weekly_window {
        parts.push(format!(
            "Codex 7d {}% left{}",
            weekly.remaining_percent(),
            format_reset_countdown(weekly.resets_at_unix, now_unix)
        ));
    }
    if let Some(short) = &snapshot.short_window {
        parts.push(format!(
            "Codex 5h {}% left{}",
            short.remaining_percent(),
            format_reset_countdown(short.resets_at_unix, now_unix)
        ));
    }
    parts.join(" | ")
}

/// Formats reset countdown matching `MacStatusItemTrayService.FormatReset`.
pub fn format_reset_countdown(resets_at_unix: Option<i64>, now_unix: i64) -> String {
    let Some(resets_at) = resets_at_unix else {
        return String::new();
    };
    let remaining_secs = resets_at - now_unix;
    if remaining_secs <= 0 {
        return " · resetting".to_owned();
    }
    if remaining_secs >= 86_400 {
        let days = remaining_secs / 86_400;
        let hours = (remaining_secs % 86_400) / 3_600;
        return format!(" · resets in {days}d {hours}h");
    }
    if remaining_secs >= 3_600 {
        let hours = remaining_secs / 3_600;
        let minutes = (remaining_secs % 3_600) / 60;
        return format!(" · resets in {hours}h {minutes}m");
    }
    let mins = ((remaining_secs as f64) / 60.0).ceil() as i64;
    format!(" · resets in {}m", mins.max(1))
}

/// Returns current UNIX timestamp in seconds.
pub fn current_unix_seconds() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs().min(i64::MAX as u64) as i64)
        .unwrap_or(0)
}

fn collect_jsonl_files(dir: &Path, out: &mut Vec<(SystemTime, PathBuf)>) -> Result<(), MacError> {
    let entries = fs::read_dir(dir)?;
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            let _ = collect_jsonl_files(&path, out);
        } else if file_type.is_file()
            && path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("jsonl"))
        {
            let modified = entry
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(UNIX_EPOCH);
            out.push((modified, path));
        }
    }
    Ok(())
}

fn read_tail_utf8(path: &Path, max_bytes: u64) -> Result<String, MacError> {
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    let offset = len.saturating_sub(max_bytes);
    file.seek(SeekFrom::Start(offset))?;
    let mut buf = Vec::new();
    file.read_to_end(&mut buf)?;
    let text = String::from_utf8_lossy(&buf);
    if offset == 0 {
        Ok(text.into_owned())
    } else {
        match text.find('\n') {
            Some(idx) => Ok(text[idx + 1..].to_owned()),
            None => Ok(String::new()),
        }
    }
}

fn find_codex_limit(value: &Value) -> Option<&Value> {
    match value {
        Value::Object(map) => {
            if let Some(codex) = map.get("codex").filter(|v| v.is_object()) {
                return Some(codex);
            }
            map.values().find(|candidate| is_codex_limit(candidate))
        }
        Value::Array(items) => items.iter().find(|candidate| is_codex_limit(candidate)),
        _ => None,
    }
}

fn is_codex_limit(candidate: &Value) -> bool {
    candidate
        .as_object()
        .and_then(|map| {
            read_string_from_map(map, "limit_id").or_else(|| read_string_from_map(map, "limitId"))
        })
        .is_some_and(|id| id == "codex")
}

fn parse_rate_limits(rate_limits: &Value, source: &str) -> Result<CodexQuotaSnapshot, MacError> {
    let map = rate_limits.as_object().ok_or_else(|| {
        MacError::Serialization("Rate-limit payload is not an object.".to_owned())
    })?;
    let limit_id =
        read_string_from_map(map, "limit_id").or_else(|| read_string_from_map(map, "limitId"));
    if limit_id.as_deref() != Some("codex") {
        return Err(MacError::Serialization(
            "Rate-limit payload is not the Codex total quota bucket.".to_owned(),
        ));
    }

    let primary = map.get("primary").and_then(parse_window);
    let secondary = map.get("secondary").and_then(parse_window);
    let mut short_window = None;
    let mut weekly_window = None;

    for window in [&primary, &secondary].into_iter().flatten() {
        if let Some(minutes) = window.window_minutes {
            if minutes >= 24 * 60 {
                weekly_window = Some(window.clone());
            } else {
                short_window = Some(window.clone());
            }
        }
    }

    if short_window.is_none()
        && let Some(p) = &primary
        && p.window_minutes.is_none()
    {
        short_window = Some(p.clone());
    }
    if weekly_window.is_none()
        && let Some(s) = &secondary
        && s.window_minutes.is_none()
    {
        weekly_window = Some(s.clone());
    }

    if short_window.is_none() && weekly_window.is_none() {
        return Err(MacError::Serialization(
            "Codex total quota has no usable windows.".to_owned(),
        ));
    }

    Ok(CodexQuotaSnapshot {
        short_window,
        weekly_window,
        source: source.to_owned(),
    })
}

fn parse_window(value: &Value) -> Option<CodexQuotaWindow> {
    let map = value.as_object()?;
    let used =
        read_f64_from_map(map, "used_percent").or_else(|| read_f64_from_map(map, "usedPercent"))?;
    if !used.is_finite() {
        return None;
    }
    let minutes = read_i64_from_map(map, "window_minutes")
        .or_else(|| read_i64_from_map(map, "windowMinutes"))
        .or_else(|| read_i64_from_map(map, "windowDurationMins"))
        .or_else(|| read_i64_from_map(map, "window_duration_mins"))
        .and_then(|v| i32::try_from(v).ok());
    let reset_epoch = read_i64_from_map(map, "resets_at")
        .or_else(|| read_i64_from_map(map, "resetsAt"))
        .filter(|&v| v > 0);
    Some(CodexQuotaWindow {
        used_percent: used,
        window_minutes: minutes,
        resets_at_unix: reset_epoch,
    })
}

fn read_string_from_map(map: &serde_json::Map<String, Value>, key: &str) -> Option<String> {
    match map.get(key)? {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn read_f64_from_map(map: &serde_json::Map<String, Value>, key: &str) -> Option<f64> {
    match map.get(key)? {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.parse::<f64>().ok(),
        _ => None,
    }
}

fn read_i64_from_map(map: &serde_json::Map<String, Value>, key: &str) -> Option<i64> {
    match map.get(key)? {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.parse::<i64>().ok(),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tooltip_matches_legacy_codex_quota_test_expectation() {
        // 2026-07-24T08:00:00Z
        let now = 1_784_880_000i64;
        let snapshot = CodexQuotaSnapshot {
            short_window: Some(CodexQuotaWindow {
                used_percent: 25.0,
                window_minutes: Some(300),
                resets_at_unix: Some(now + 2 * 3600 + 15 * 60),
            }),
            weekly_window: Some(CodexQuotaWindow {
                used_percent: 32.0,
                window_minutes: Some(10_080),
                resets_at_unix: Some(now + 2 * 86_400 + 3 * 3600),
            }),
            source: "app-server".to_owned(),
        };

        let tooltip = build_quota_tooltip("MyPowerTools", &snapshot, now);
        assert!(tooltip.contains("Codex 7d 68% left · resets in 2d 3h"));
        assert!(tooltip.contains("Codex 5h 75% left · resets in 2h 15m"));
        assert_eq!(format_reset_countdown(Some(now - 5), now), " · resetting");
        assert_eq!(
            format_reset_countdown(Some(now + 10), now),
            " · resets in 1m"
        );
        assert_eq!(format_reset_countdown(None, now), "");
    }

    #[test]
    fn parses_app_server_and_session_fixture_files() {
        let app_json = r#"{
            "jsonrpc": "2.0",
            "id": "mpt-rate-limits",
            "result": {
                "rateLimitsByLimitId": {
                    "other": { "limitId": "other", "primary": { "usedPercent": 99 } },
                    "codex": {
                        "limitId": "codex",
                        "primary": { "usedPercent": 42.5, "windowDurationMins": 300, "resetsAt": 1784900000 },
                        "secondary": { "usedPercent": 15.0, "windowDurationMins": 10080, "resetsAt": 1785000000 }
                    }
                }
            }
        }"#;
        let parsed = parse_app_server_response(app_json).unwrap();
        assert_eq!(parsed.source, "app-server");
        assert_eq!(parsed.display_window().unwrap().remaining_percent(), 85);
        assert_eq!(
            parsed.short_window.as_ref().unwrap().remaining_percent(),
            58
        ); // 57.5 rounds to even 58

        let temp = std::env::temp_dir().join(format!(
            "mpt-macos-quota-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let nested = temp.join("2026");
        fs::create_dir_all(&nested).unwrap();
        let file_path = nested.join("session.jsonl");
        let lines = concat!(
            "{\"payload\":{\"type\":\"other\"}}\n",
            "{\"payload\":{\"type\":\"token_count\",\"rate_limits\":{\"limit_id\":\"codex\",\"primary\":{\"used_percent\":10,\"window_minutes\":300},\"secondary\":{\"used_percent\":40,\"window_minutes\":10080}}}}\n",
            "{\"payload\":{\"type\":\"token_count\",\"rate_limits\":{\"limit_id\":\"not-codex\",\"primary\":{\"used_percent\":90}}}}\n"
        );
        fs::write(&file_path, lines).unwrap();
        let from_file = read_quota_from_sessions_dir(&temp).unwrap();
        let _ = fs::remove_dir_all(&temp);

        assert_eq!(from_file.source, "sessions");
        assert_eq!(from_file.weekly_window.unwrap().remaining_percent(), 60);
        assert_eq!(from_file.short_window.unwrap().remaining_percent(), 90);
    }

    #[test]
    fn accent_color_thresholds_match_native_renderer() {
        assert_eq!(quota_accent_color(50), (25, 195, 125, 255));
        assert_eq!(quota_accent_color(49), (250, 170, 45, 255));
        assert_eq!(quota_accent_color(20), (250, 170, 45, 255));
        assert_eq!(quota_accent_color(19), (245, 75, 85, 255));
        assert_eq!(next_quota_refresh_delay(true), Duration::from_secs(300));
        assert_eq!(next_quota_refresh_delay(false), Duration::from_secs(60));
    }
}
