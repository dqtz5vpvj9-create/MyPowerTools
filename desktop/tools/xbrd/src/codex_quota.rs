use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncSeekExt, AsyncWriteExt, BufReader};
use tokio_util::sync::CancellationToken;

use crate::control::{
    CODEX_SOURCE_ID, CODEX_TRIGGER_ALIAS, CODEX_TRIGGER_FILE, CODEX_UNIT_ID, ControlPlane,
    DEFAULT_CODEX_CONTROL_PORT, PublishOutcome,
};
use crate::reset_mail::QuotaResetMail;
use crate::settings::{ServiceSettingsReader, read_router_token_env};
use crate::time_util::{
    DEFAULT_MAX_BACKOFF, ascii_safe, civil_from_unix_secs, compute_backoff_duration,
    format_iso_utc, format_iso_utc_micros_offset, redact_sensitive, resolve_tz_offset_seconds,
    sanitize_revision, truncate_chars, truncate_utf8_bytes, unix_secs, write_atomic,
};

pub const PANEL_KEY: &str = "codex";
pub const LABEL: &str = "CDX";
pub const FIELD_KIND: &str = "double";
pub const TTL_SECONDS: u64 = 300;
pub const PUBLISH_TIMEOUT: Duration = Duration::from_secs(8);
pub const APP_SERVER_TIMEOUT: Duration = Duration::from_secs(8);
pub const SESSION_TAIL_BYTES: u64 = 4 * 1024 * 1024;
pub const MAX_SESSION_FILES: usize = 32;
pub const REVISION_MAX_LEN: usize = 64;
pub const ERROR_MAX_UTF8_BYTES: usize = 127;

const APP_SERVER_SOURCE_TAG: &str = "app-server-rateLimits-read";
const SESSIONS_SOURCE_TAG: &str = "sessions-tail";
const READ_FAILED_SOURCE_TAG: &str = "read-failed";
const NO_RECENT_EVENT_ERROR: &str = "no recent codex rate-limit event";
const QUOTA_FIELD_NAMES: [&str; 4] = ["h5_left", "h5_reset", "d7_left", "d7_reset"];

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct CodexQuotaWindow {
    #[serde(alias = "usedPercent", alias = "used_percent")]
    pub used_percent: f64,
    #[serde(default, alias = "windowMinutes", alias = "window_minutes")]
    pub window_minutes: Option<i32>,
    #[serde(default, alias = "resetsAt", alias = "resets_at")]
    pub resets_at_epoch: Option<i64>,
}

impl CodexQuotaWindow {
    /// Matches C# `(int)Math.Round(Math.Clamp(100d - UsedPercent, 0d, 100d), MidpointRounding.ToEven)`.
    pub fn remaining_percent(&self) -> i32 {
        (100.0 - self.used_percent)
            .clamp(0.0, 100.0)
            .round_ties_even() as i32
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct CodexQuotaSnapshot {
    #[serde(default, alias = "shortWindow", alias = "short_window")]
    pub short_window: Option<CodexQuotaWindow>,
    #[serde(default, alias = "weeklyWindow", alias = "weekly_window")]
    pub weekly_window: Option<CodexQuotaWindow>,
    #[serde(alias = "source")]
    pub source: String,
}

impl CodexQuotaSnapshot {
    pub fn display_window(&self) -> Option<&CodexQuotaWindow> {
        self.weekly_window.as_ref().or(self.short_window.as_ref())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionFreshness {
    pub applicable: bool,
    pub known: bool,
    pub stale: bool,
    pub newest_utc: Option<SystemTime>,
}

impl SessionFreshness {
    pub fn not_applicable() -> Self {
        Self {
            applicable: false,
            known: false,
            stale: false,
            newest_utc: None,
        }
    }

    pub fn unknown() -> Self {
        Self {
            applicable: true,
            known: false,
            stale: false,
            newest_utc: None,
        }
    }

    pub fn label(&self) -> &'static str {
        if !self.applicable {
            "n/a-live-rpc"
        } else if !self.known {
            "unknown"
        } else if self.stale {
            "stale"
        } else {
            "fresh"
        }
    }
}

#[derive(Clone, Debug)]
pub struct BuiltCodexSnapshot {
    pub payload: Value,
    pub status: String,
    pub error: String,
    pub revision: String,
    pub source_tag: String,
    pub freshness_label: String,
    pub fields: [Option<String>; 4],
    pub quota: Option<CodexQuotaSnapshot>,
}

pub fn parse_app_server_response(json_text: &str) -> Result<CodexQuotaSnapshot> {
    let root: Value =
        serde_json::from_str(json_text).context("Invalid Codex app-server JSON response")?;
    let result = root
        .get("result")
        .and_then(Value::as_object)
        .context("Codex rate-limit response has no result object.")?;

    let rate_limits = if let Some(by_limit_id) = result
        .get("rateLimitsByLimitId")
        .or_else(|| result.get("rate_limits_by_limit_id"))
        && let Some(codex) = find_codex_limit(by_limit_id)
    {
        codex
    } else if let Some(default_limits) = result
        .get("rateLimits")
        .or_else(|| result.get("rate_limits"))
        .and_then(Value::as_object)
    {
        default_limits
    } else {
        bail!("Codex rate-limit response has no total quota bucket.");
    };

    parse_rate_limits(rate_limits, "app-server")
}

pub fn parse_session_event(json_text: &str) -> Result<CodexQuotaSnapshot> {
    let root: Value =
        serde_json::from_str(json_text).context("Invalid Codex session event JSON")?;
    let payload = root
        .get("payload")
        .and_then(Value::as_object)
        .context("Session event has no Codex token-count rate limits.")?;
    let event_type = read_string(payload, "type");
    if !matches!(event_type.as_deref(), Some("token_count" | "tokenCount")) {
        bail!("Session event has no Codex token-count rate limits.");
    }
    let rate_limits = payload
        .get("rate_limits")
        .or_else(|| payload.get("rateLimits"))
        .and_then(Value::as_object)
        .context("Session event has no Codex token-count rate limits.")?;

    parse_rate_limits(rate_limits, "sessions")
}

fn find_codex_limit(value: &Value) -> Option<&Map<String, Value>> {
    match value {
        Value::Object(map) => {
            if let Some(codex) = map.get("codex").and_then(Value::as_object) {
                return Some(codex);
            }
            for v in map.values() {
                if let Some(obj) = v.as_object()
                    && is_codex_limit(obj)
                {
                    return Some(obj);
                }
            }
            None
        }
        Value::Array(arr) => arr
            .iter()
            .filter_map(Value::as_object)
            .find(|obj| is_codex_limit(obj)),
        _ => None,
    }
}

fn is_codex_limit(obj: &Map<String, Value>) -> bool {
    read_string(obj, "limit_id")
        .or_else(|| read_string(obj, "limitId"))
        .is_some_and(|s| s == "codex")
}

fn parse_rate_limits(rate_limits: &Map<String, Value>, source: &str) -> Result<CodexQuotaSnapshot> {
    let limit_id =
        read_string(rate_limits, "limit_id").or_else(|| read_string(rate_limits, "limitId"));
    if limit_id.as_deref() != Some("codex") {
        bail!("Rate-limit payload is not the Codex total quota bucket.");
    }

    let primary = parse_window(rate_limits, "primary");
    let secondary = parse_window(rate_limits, "secondary");
    let mut short_window: Option<CodexQuotaWindow> = None;
    let mut weekly_window: Option<CodexQuotaWindow> = None;

    for window in [primary.clone(), secondary.clone()].into_iter().flatten() {
        if let Some(mins) = window.window_minutes {
            if mins >= 24 * 60 {
                weekly_window = Some(window);
            } else {
                short_window = Some(window);
            }
        }
    }

    if let Some(p) = primary
        && p.window_minutes.is_none()
        && short_window.is_none()
    {
        short_window = Some(p);
    }
    if let Some(s) = secondary
        && s.window_minutes.is_none()
        && weekly_window.is_none()
    {
        weekly_window = Some(s);
    }

    if short_window.is_none() && weekly_window.is_none() {
        bail!("Codex total quota has no usable windows.");
    }

    Ok(CodexQuotaSnapshot {
        short_window,
        weekly_window,
        source: source.to_string(),
    })
}

fn parse_window(parent: &Map<String, Value>, name: &str) -> Option<CodexQuotaWindow> {
    let obj = parent.get(name)?.as_object()?;
    let used = read_f64(obj, "used_percent").or_else(|| read_f64(obj, "usedPercent"))?;
    if !used.is_finite() {
        return None;
    }
    let minutes = read_i64(obj, "window_minutes")
        .or_else(|| read_i64(obj, "windowMinutes"))
        .or_else(|| read_i64(obj, "windowDurationMins"))
        .or_else(|| read_i64(obj, "window_duration_mins"))
        .and_then(|v| i32::try_from(v).ok());
    let reset_epoch = read_i64(obj, "resets_at")
        .or_else(|| read_i64(obj, "resetsAt"))
        .filter(|&v| v > 0);

    Some(CodexQuotaWindow {
        used_percent: used,
        window_minutes: minutes,
        resets_at_epoch: reset_epoch,
    })
}

pub async fn read_from_sessions(
    codex_home: &Path,
    cancel: &CancellationToken,
) -> Result<CodexQuotaSnapshot> {
    let sessions_root = codex_home.join("sessions");
    if !sessions_root.is_dir() {
        bail!(
            "Codex sessions directory was not found: {}",
            sessions_root.display()
        );
    }

    let mut files = collect_jsonl_files(&sessions_root);
    files.sort_by(|a, b| b.1.cmp(&a.1));
    files.truncate(MAX_SESSION_FILES);

    for (path, _) in files {
        if cancel.is_cancelled() {
            bail!("Codex session read cancelled.");
        }
        let Ok(text) = read_tail_utf8(&path, SESSION_TAIL_BYTES).await else {
            continue;
        };
        for line in text.lines().rev() {
            let trimmed = line.trim_end_matches('\r');
            let has_token =
                trimmed.contains("\"token_count\"") || trimmed.contains("\"tokenCount\"");
            let has_limits =
                trimmed.contains("\"rate_limits\"") || trimmed.contains("\"rateLimits\"");
            if !has_token || !has_limits {
                continue;
            }
            if let Ok(snap) = parse_session_event(trimmed) {
                return Ok(snap);
            }
        }
    }

    bail!("No Codex total rate-limit event was found in recent sessions.")
}

pub fn detect_session_freshness(
    codex_home: Option<&Path>,
    observed_at: SystemTime,
) -> SessionFreshness {
    let Some(home) = codex_home else {
        return SessionFreshness::unknown();
    };
    let sessions_root = home.join("sessions");
    if !sessions_root.is_dir() {
        return SessionFreshness::unknown();
    }

    let mut newest: Option<SystemTime> = None;
    for (_, modified) in collect_jsonl_files(&sessions_root) {
        if newest.is_none_or(|prev| modified > prev) {
            newest = Some(modified);
        }
    }

    let Some(newest_utc) = newest else {
        return SessionFreshness::unknown();
    };

    let stale = match observed_at.duration_since(newest_utc) {
        Ok(age) => age > Duration::from_secs(TTL_SECONDS),
        Err(_) => false,
    };

    SessionFreshness {
        applicable: true,
        known: true,
        stale,
        newest_utc: Some(newest_utc),
    }
}

fn collect_jsonl_files(root: &Path) -> Vec<(PathBuf, SystemTime)> {
    let mut results = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.is_dir() {
                stack.push(path);
            } else if meta.is_file()
                && path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("jsonl"))
            {
                let modified = meta.modified().unwrap_or(UNIX_EPOCH);
                results.push((path, modified));
            }
        }
    }
    results
}

async fn read_tail_utf8(path: &Path, max_bytes: u64) -> Result<String> {
    let mut file = tokio::fs::File::open(path).await?;
    let len = file.metadata().await?.len();
    let offset = len.saturating_sub(max_bytes);
    if offset > 0 {
        file.seek(std::io::SeekFrom::Start(offset)).await?;
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).await?;
    let text = String::from_utf8_lossy(&bytes);
    if offset == 0 {
        return Ok(text.into_owned());
    }
    Ok(match text.find('\n') {
        Some(idx) => text[idx + 1..].to_string(),
        None => String::new(),
    })
}

pub async fn read_from_app_server(
    executable: &Path,
    cancel: &CancellationToken,
) -> Result<CodexQuotaSnapshot> {
    let mut cmd = tokio::process::Command::new(executable);
    cmd.args(["app-server", "--stdio"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW

    let mut child = cmd
        .spawn()
        .context("Codex app-server could not be started.")?;
    let mut stdin = child
        .stdin
        .take()
        .context("Codex app-server stdin unavailable.")?;
    let stdout = child
        .stdout
        .take()
        .context("Codex app-server stdout unavailable.")?;
    if let Some(mut stderr) = child.stderr.take() {
        tokio::spawn(async move {
            let mut sink = Vec::new();
            let _ = stderr.read_to_end(&mut sink).await;
        });
    }

    let mut reader = BufReader::new(stdout);
    let rpc = async {
        stdin
            .write_all(
                br#"{"jsonrpc":"2.0","id":"mpt-init","method":"initialize","params":{"clientInfo":{"name":"mypowertools-quota","title":"MyPowerTools Quota","version":"0.1.0"},"capabilities":{"experimentalApi":true,"optOutNotificationMethods":[]}}}"#,
            )
            .await?;
        stdin.write_all(b"\n").await?;
        stdin.flush().await?;
        read_rpc_response(&mut reader, "mpt-init").await?;

        stdin
            .write_all(br#"{"jsonrpc":"2.0","method":"initialized"}"#)
            .await?;
        stdin.write_all(b"\n").await?;
        stdin
            .write_all(
                br#"{"jsonrpc":"2.0","id":"mpt-rate-limits","method":"account/rateLimits/read"}"#,
            )
            .await?;
        stdin.write_all(b"\n").await?;
        stdin.flush().await?;
        let line = read_rpc_response(&mut reader, "mpt-rate-limits").await?;
        parse_app_server_response(&line)
    };

    let result = tokio::select! {
        _ = cancel.cancelled() => Err(anyhow::anyhow!("Codex app-server read cancelled.")),
        res = tokio::time::timeout(APP_SERVER_TIMEOUT, rpc) => match res {
            Ok(inner) => inner,
            Err(_) => Err(anyhow::anyhow!("Codex app-server quota request timed out.")),
        }
    };

    drop(stdin);
    let _ = child.kill().await;
    result
}

async fn read_rpc_response<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    response_id: &str,
) -> Result<String> {
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line).await?;
        if n == 0 {
            bail!("Codex app-server closed before returning response {response_id}.");
        }
        let Ok(parsed) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let Some(obj) = parsed.as_object() else {
            continue;
        };
        if read_string(obj, "id").as_deref() != Some(response_id) {
            continue;
        }
        if let Some(err) = obj.get("error") {
            let safe = truncate_utf8_bytes(&redact_sensitive(&err.to_string(), &[]), ERROR_MAX_UTF8_BYTES);
            bail!("Codex app-server rejected request {response_id}: {safe}");
        }
        return Ok(line);
    }
}

pub fn find_codex_executable() -> Option<PathBuf> {
    for var in ["MPT_CODEX_APP_SERVER_EXE", "XBRD_CODEX_APP_SERVER_EXE"] {
        if let Some(raw) = std::env::var_os(var) {
            let p = PathBuf::from(raw);
            if p.is_file() {
                return Some(p);
            }
        }
    }

    let exe_name = if cfg!(windows) { "codex.exe" } else { "codex" };
    let path_var = std::env::var_os("PATH")?;
    let mut candidates = Vec::new();
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(exe_name);
        if candidate.is_file() {
            let modified = std::fs::metadata(&candidate)
                .and_then(|m| m.modified())
                .unwrap_or(UNIX_EPOCH);
            candidates.push((candidate, modified));
        }
    }
    candidates.sort_by(|a, b| b.1.cmp(&a.1));
    candidates.into_iter().next().map(|(p, _)| p)
}

pub fn resolve_codex_home_env() -> Option<PathBuf> {
    if let Some(home) = std::env::var_os("CODEX_HOME") {
        let s = home.to_string_lossy();
        if !s.trim().is_empty() {
            return Some(PathBuf::from(s.trim()));
        }
    }
    #[cfg(windows)]
    if let Some(profile) = std::env::var_os("USERPROFILE") {
        return Some(PathBuf::from(profile).join(".codex"));
    }
    #[cfg(not(windows))]
    if let Some(home) = std::env::var_os("HOME") {
        return Some(PathBuf::from(home).join(".codex"));
    }
    None
}

pub async fn read_codex_quota(cancel: &CancellationToken) -> Result<CodexQuotaSnapshot> {
    read_codex_quota_with_home(None, cancel).await
}

pub async fn read_codex_quota_with_home(
    codex_home_override: Option<&Path>,
    cancel: &CancellationToken,
) -> Result<CodexQuotaSnapshot> {
    let mut app_err = None;
    if let Some(exe) = find_codex_executable() {
        match read_from_app_server(&exe, cancel).await {
            Ok(snap) => return Ok(snap),
            Err(err) => {
                if cancel.is_cancelled() {
                    return Err(err);
                }
                app_err = Some(err.to_string());
            }
        }
    } else {
        app_err = Some("Codex app-server executable was not found.".to_string());
    }

    let Some(codex_home) = codex_home_override
        .map(PathBuf::from)
        .or_else(resolve_codex_home_env)
    else {
        bail!(
            "Codex quota is unavailable. App server: {}; sessions: CODEX_HOME not set.",
            app_err.unwrap_or_default()
        );
    };

    read_from_sessions(&codex_home, cancel)
        .await
        .map_err(|err| {
            anyhow::anyhow!(
                "Codex quota is unavailable. App server: {}; sessions: {err}",
                app_err.unwrap_or_default()
            )
        })
}

/// Builds the exact `quota.codex` `xbrd.source.snapshot.v1` payload matching `Xbrd.CodexQuota.Service`.
pub fn build_codex_snapshot(
    read: Option<CodexQuotaSnapshot>,
    read_error: Option<&str>,
    observed_at: SystemTime,
    freshness: SessionFreshness,
    tz_name: Option<&str>,
) -> BuiltCodexSnapshot {
    let mut freshness_degraded = false;
    let status: &str;
    let mut error: String;
    let fields: [Option<String>; 4];

    match &read {
        None => {
            status = "degraded";
            error = read_error.unwrap_or("Codex quota read failed.").to_string();
            fields = [None, None, None, None];
        }
        Some(snap) => {
            let stale = stale_reason(snap, observed_at);
            if !stale.is_empty() {
                status = "stale";
                error = stale;
                fields = [None, None, None, None];
            } else {
                let formatted = codex_quota_fields(snap, observed_at, tz_name);
                if !quota_fields_complete(&formatted) {
                    status = "degraded";
                    error = "Codex quota event did not contain a complete displayable quota"
                        .to_string();
                    fields = [None, None, None, None];
                } else if freshness.applicable && freshness.stale {
                    status = "degraded";
                    error = NO_RECENT_EVENT_ERROR.to_string();
                    freshness_degraded = true;
                    fields = formatted;
                } else {
                    status = "ok";
                    error = String::new();
                    fields = formatted;
                }
            }
        }
    }

    let publish_values = status == "ok" || freshness_degraded;
    let source_tag = match &read {
        None => READ_FAILED_SOURCE_TAG,
        Some(s) if s.source == "app-server" => APP_SERVER_SOURCE_TAG,
        Some(_) => SESSIONS_SOURCE_TAG,
    };

    let changed_fields = if status == "ok" {
        QUOTA_FIELD_NAMES
            .iter()
            .map(|name| Value::String(format!("quota.{PANEL_KEY}.{name}")))
            .collect::<Vec<_>>()
    } else if freshness_degraded {
        vec![Value::String(format!("quota.{PANEL_KEY}.status"))]
    } else {
        Vec::new()
    };

    let panel_patch = if publish_values {
        let mut panel = Map::new();
        panel.insert("label".to_string(), Value::String(LABEL.to_string()));
        panel.insert("kind".to_string(), Value::String(FIELD_KIND.to_string()));
        for (i, name) in QUOTA_FIELD_NAMES.iter().enumerate() {
            panel.insert(
                (*name).to_string(),
                fields[i].clone().map(Value::String).unwrap_or(Value::Null),
            );
        }
        let mut quota = Map::new();
        quota.insert(PANEL_KEY.to_string(), Value::Object(panel));
        let mut patch = Map::new();
        patch.insert("quota".to_string(), Value::Object(quota));
        Value::Object(patch)
    } else {
        Value::Object(Map::new())
    };

    error = truncate_utf8_bytes(&redact_sensitive(&error, &[]), ERROR_MAX_UTF8_BYTES);
    let revision = build_revision(
        observed_at,
        source_tag,
        if publish_values { Some(&fields) } else { None },
    );

    let payload = json!({
        "schema": "xbrd.source.snapshot.v1",
        "schema_version": 1,
        "source_id": CODEX_SOURCE_ID,
        "kind": "quota",
        "generated_at": format_iso_utc_micros_offset(observed_at),
        "ttl_s": TTL_SECONDS,
        "status": status,
        "error": error,
        "revision": revision,
        "changed_fields": changed_fields,
        "panel_patch": panel_patch,
    });

    BuiltCodexSnapshot {
        payload,
        status: status.to_string(),
        error,
        revision,
        source_tag: source_tag.to_string(),
        freshness_label: freshness.label().to_string(),
        fields,
        quota: read,
    }
}

fn codex_quota_fields(
    snapshot: &CodexQuotaSnapshot,
    observed_at: SystemTime,
    tz_name: Option<&str>,
) -> [Option<String>; 4] {
    let h5_left = snapshot
        .short_window
        .as_ref()
        .map(|w| format!("{}%", w.remaining_percent()));
    let h5_reset = snapshot
        .short_window
        .as_ref()
        .map(|w| format_clock_reset(w.resets_at_epoch, tz_name));
    let d7_left = snapshot
        .weekly_window
        .as_ref()
        .map(|w| format!("{}%", w.remaining_percent()));
    let d7_reset = snapshot
        .weekly_window
        .as_ref()
        .map(|w| format_duration_reset(w.resets_at_epoch, observed_at));
    [h5_left, h5_reset, d7_left, d7_reset]
}

pub fn quota_fields_complete(fields: &[Option<String>; 4]) -> bool {
    let mut complete_pairs = 0;
    for (left_idx, reset_idx) in [(0, 1), (2, 3)] {
        let left = fields[left_idx].as_deref().unwrap_or("");
        let reset = fields[reset_idx].as_deref().unwrap_or("");
        let left_present = !left.is_empty();
        let reset_present = !reset.is_empty();
        if (left_present || reset_present) && !(left_present && reset_present) {
            return false;
        }
        if left_present && reset_present {
            if left == "--" || reset == "--" {
                return false;
            }
            complete_pairs += 1;
        }
    }
    complete_pairs > 0
}

pub fn stale_reason(snapshot: &CodexQuotaSnapshot, observed_at: SystemTime) -> String {
    let mut reset_epochs = Vec::new();
    if let Some(short) = &snapshot.short_window {
        reset_epochs.push(short.resets_at_epoch);
    }
    if let Some(weekly) = &snapshot.weekly_window {
        reset_epochs.push(weekly.resets_at_epoch);
    }
    if reset_epochs.is_empty() {
        return String::new();
    }
    let now_epoch = unix_secs(observed_at);
    if reset_epochs
        .iter()
        .all(|epoch| epoch.is_some_and(|e| e <= now_epoch))
    {
        "Codex quota reset time has passed without a newer total event".to_string()
    } else {
        String::new()
    }
}

pub fn format_clock_reset(resets_at_epoch: Option<i64>, tz_name: Option<&str>) -> String {
    let Some(epoch) = resets_at_epoch else {
        return "--".to_string();
    };
    let offset = resolve_tz_offset_seconds(tz_name);
    let (_, _, _, hh, mm, _) = civil_from_unix_secs(epoch + offset);
    format!("{hh:02}:{mm:02}")
}

pub fn format_duration_reset(resets_at_epoch: Option<i64>, observed_at: SystemTime) -> String {
    let Some(epoch) = resets_at_epoch else {
        return "--".to_string();
    };
    let now_epoch = unix_secs(observed_at);
    let remaining_secs = (epoch - now_epoch).max(0) as u64;
    if remaining_secs < 60 {
        return "0m".to_string();
    }
    if remaining_secs < 24 * 3600 {
        let hours = remaining_secs / 3600;
        let minutes = (remaining_secs % 3600) / 60;
        return format!("{hours}h{minutes:02}");
    }
    let days = remaining_secs / (24 * 3600);
    let rem_hours = (remaining_secs % (24 * 3600)) / 3600;
    format!("{days}d{rem_hours:02}")
}

pub fn build_revision(
    observed_at: SystemTime,
    source_tag: &str,
    fields: Option<&[Option<String>; 4]>,
) -> String {
    let mut parts = vec![
        format_iso_utc_micros_offset(observed_at),
        source_tag.to_string(),
    ];
    if let Some(f) = fields {
        for item in f {
            parts.push(item.clone().unwrap_or_default());
        }
    }
    let safe = sanitize_revision(&parts.join("|"));
    if safe.is_empty() {
        return format!("codex-{}", unix_secs(observed_at));
    }
    let full = format!("codex-{safe}");
    if full.len() <= REVISION_MAX_LEN {
        full
    } else {
        full[..REVISION_MAX_LEN].to_string()
    }
}

pub fn codex_body_rejects_snapshot(body: &str) -> bool {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return false;
    }
    let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(trimmed) else {
        return false;
    };
    for key in ["accepted", "ok"] {
        if matches!(obj.get(key), Some(Value::Bool(false))) {
            return true;
        }
    }
    false
}

pub type QuotaReaderFn = Arc<
    dyn Fn(CancellationToken) -> Pin<Box<dyn Future<Output = Result<CodexQuotaSnapshot>> + Send>>
        + Send
        + Sync,
>;

pub struct CodexRunConfig {
    pub tool_data_root: PathBuf,
    pub platform_heartbeat_file: PathBuf,
    pub control_port: u16,
    pub once: bool,
    pub dry_run: bool,
    pub router_token: Option<String>,
    pub codex_home: Option<PathBuf>,
    pub display_tz: Option<String>,
    pub reader: Option<QuotaReaderFn>,
}

pub async fn run_codex_service(
    settings_reader: ServiceSettingsReader,
    config: CodexRunConfig,
    cancel: CancellationToken,
) -> Result<()> {
    run_codex_service_with_backoff(settings_reader, config, cancel, None, DEFAULT_MAX_BACKOFF).await
}

pub async fn run_codex_service_with_backoff(
    mut settings_reader: ServiceSettingsReader,
    config: CodexRunConfig,
    cancel: CancellationToken,
    min_backoff: Option<Duration>,
    max_backoff: Duration,
) -> Result<()> {
    let settings = settings_reader.read();
    std::fs::create_dir_all(&config.tool_data_root).with_context(|| {
        format!(
            "Failed to create tool data root {}",
            config.tool_data_root.display()
        )
    })?;
    let heartbeat_file = config
        .tool_data_root
        .join(format!("{CODEX_UNIT_ID}.heartbeat"));
    let reset_mail = QuotaResetMail::new(config.tool_data_root.clone());

    let tz_owned = config
        .display_tz
        .clone()
        .or_else(|| std::env::var("XBRD_CODEX_QUOTA_TZ").ok());

    if config.dry_run {
        let build = read_and_build_snapshot(
            &config.reader,
            config.codex_home.as_deref(),
            tz_owned.as_deref(),
            &CancellationToken::new(),
        )
        .await?;
        println!("{}", build.payload);
        return Ok(());
    }

    if !settings.enabled {
        println!(
            "{}",
            ascii_safe(&format!(
                "[{CODEX_UNIT_ID}] source is disabled; staying resident without collecting or publishing"
            ))
        );
    }

    println!(
        "{}",
        ascii_safe(&format!(
            "[{CODEX_UNIT_ID}] started pid={} publisher={} interval={}s dataRoot={} ttl={}s",
            std::process::id(),
            settings.publisher,
            settings.interval_seconds,
            config.tool_data_root.display(),
            TTL_SECONDS
        ))
    );

    let http = Client::builder()
        .use_rustls_tls()
        .build()
        .context("Failed to build HTTP client")?;
    let router_token = config.router_token.clone().or_else(read_router_token_env);

    let control = if config.once {
        None
    } else {
        let cp = ControlPlane::new(
            CODEX_UNIT_ID,
            CODEX_SOURCE_ID,
            config.control_port,
            &config.tool_data_root,
            CODEX_TRIGGER_FILE,
            CODEX_TRIGGER_ALIAS,
        );
        let handle = cp.start().await;
        Some((cp, handle))
    };

    let mut tick = 0u64;
    let mut consecutive_failures = 0u64;
    let mut last_good_revision = String::new();
    let mut failed_ticks = 0u64;

    while !cancel.is_cancelled() {
        let settings = settings_reader.read();
        let interval = Duration::from_secs(settings.interval_seconds);
        tick += 1;
        let started = Instant::now();
        let mut status: String;
        let mut revision = String::new();
        let mut error = String::new();
        let mut source_tag = String::new();
        let mut freshness_label = "-".to_string();
        let mut http_status: Option<u16> = None;
        let mut fields: [Option<String>; 4] = [None, None, None, None];

        if let Some((cp, _)) = &control {
            cp.begin_publish();
        }

        if !settings.enabled {
            status = "disabled".to_string();
            consecutive_failures = 0;
            if let Some((cp, _)) = &control {
                cp.set_retry_state(0, None);
            }
        } else {
            let build = match read_and_build_snapshot(
                &config.reader,
                config.codex_home.as_deref(),
                tz_owned.as_deref(),
                &cancel,
            )
            .await
            {
                Ok(b) => b,
                Err(_) if cancel.is_cancelled() => {
                    if let Some((cp, _)) = &control {
                        cp.end_publish(PublishOutcome::aborted());
                    }
                    break;
                }
                Err(e) => build_codex_snapshot(
                    None,
                    Some(&e.to_string()),
                    SystemTime::now(),
                    SessionFreshness::not_applicable(),
                    tz_owned.as_deref(),
                ),
            };

            if cancel.is_cancelled() {
                if let Some((cp, _)) = &control {
                    cp.end_publish(PublishOutcome::aborted());
                }
                break;
            }

            status = build.status.clone();
            revision = build.revision.clone();
            error = build.error.clone();
            source_tag = build.source_tag.clone();
            freshness_label = build.freshness_label.clone();
            fields = build.fields.clone();

            // Only live app-server RPC readings can advance the reset-email baseline.
            if status == "ok"
                && let Some(ref quota) = build.quota
                && quota.source == "app-server"
            {
                if let Err(err) = reset_mail
                    .observe_async(quota, SystemTime::now(), &cancel)
                    .await
                {
                    if cancel.is_cancelled() {
                        if let Some((cp, _)) = &control {
                            cp.end_publish(PublishOutcome::aborted());
                        }
                        break;
                    }
                    println!(
                        "{}",
                        ascii_safe(&format!(
                            "[{CODEX_UNIT_ID}] reset email failed: {}",
                            truncate_chars(&redact_sensitive(&err.to_string(), &[]), 200)
                        ))
                    );
                }
            }

            match post_codex_snapshot(
                &http,
                &settings.publisher,
                router_token.as_deref(),
                &build.payload,
                &cancel,
            )
            .await
            {
                Ok(code) => {
                    http_status = Some(code);
                    consecutive_failures = 0;
                    if status == "ok" {
                        last_good_revision = revision.clone();
                    }
                    if let Some((cp, _)) = &control {
                        cp.set_retry_state(0, None);
                    }
                }
                Err(CodexPostError::Cancelled) => {
                    if let Some((cp, _)) = &control {
                        cp.end_publish(PublishOutcome::aborted());
                    }
                    break;
                }
                Err(CodexPostError::Failed { code, message }) => {
                    consecutive_failures += 1;
                    failed_ticks += 1;
                    status = "publish-error".to_string();
                    http_status = code;
                    error = truncate_chars(
                        &redact_token(&message, router_token.as_deref()),
                        200,
                    );
                    revision = last_good_revision.clone();
                }
            }
        }

        let wait_delay = if consecutive_failures > 0 {
            let base = min_backoff.unwrap_or(interval);
            compute_backoff_duration(
                base,
                consecutive_failures.min(u32::MAX as u64) as u32,
                max_backoff,
            )
        } else {
            interval
        };
        let next_retry_time = if consecutive_failures > 0 {
            Some(SystemTime::now() + wait_delay)
        } else {
            None
        };
        let backoff_seconds = if consecutive_failures > 0 {
            wait_delay.as_secs()
        } else {
            0
        };
        let backoff_ms = if consecutive_failures > 0 {
            wait_delay.as_millis() as u64
        } else {
            0
        };
        let next_retry_at = next_retry_time.map(format_iso_utc).unwrap_or_default();
        if let Some((cp, _)) = &control {
            cp.set_retry_state(
                consecutive_failures.min(u32::MAX as u64) as u32,
                next_retry_time,
            );
        }

        let elapsed_ms = started.elapsed().as_millis() as u64;
        let control_mode = control
            .as_ref()
            .map(|(cp, _)| cp.mode())
            .unwrap_or_else(|| "off".to_string());
        let observed_at = SystemTime::now();

        let heartbeat = json!({
            "unit": CODEX_UNIT_ID,
            "pid": std::process::id(),
            "observedAt": format_iso_utc(observed_at),
            "status": status,
            "source": source_tag,
            "freshness": freshness_label,
            "httpStatus": http_status,
            "revision": revision,
            "lastGoodRevision": last_good_revision,
            "h5_left": fields[0],
            "h5_reset": fields[1],
            "d7_left": fields[2],
            "d7_reset": fields[3],
            "consecutiveFailures": consecutive_failures,
            "backoffSeconds": backoff_seconds,
            "backoffMs": backoff_ms,
            "nextRetryAt": next_retry_at,
            "error": error,
            "publisher": redact_token(&settings.publisher, router_token.as_deref()),
            "intervalSeconds": settings.interval_seconds,
            "control": control_mode,
        });

        if let Err(err) = write_atomic(&heartbeat_file, heartbeat.to_string().as_bytes()) {
            error = truncate_chars(&format!("heartbeat write failed: {err}"), 200);
        }

        let platform_line = format!(
            "{} {CODEX_UNIT_ID} tick={tick} status={status} pid={}\n",
            format_iso_utc(observed_at),
            std::process::id()
        );
        if let Err(err) = write_atomic(&config.platform_heartbeat_file, platform_line.as_bytes()) {
            eprintln!(
                "{}",
                ascii_safe(&format!(
                    "[{CODEX_UNIT_ID}] platform heartbeat write failed ({}): {err}",
                    config.platform_heartbeat_file.display()
                ))
            );
        }

        let http_text = http_status
            .map(|c| c.to_string())
            .unwrap_or_else(|| "-".to_string());
        let src_text = if source_tag.is_empty() {
            "-"
        } else {
            &source_tag
        };
        let rev_text = if revision.is_empty() { "-" } else { &revision };
        let err_suffix = if error.is_empty() {
            String::new()
        } else {
            format!(" error={error}")
        };
        println!(
            "{}",
            ascii_safe(&format!(
                "[{CODEX_UNIT_ID}] tick={tick} status={status} source={src_text} freshness={freshness_label} http={http_text} revision={rev_text} h5_left={} h5_reset={} d7_left={} d7_reset={} elapsed_ms={elapsed_ms}{err_suffix}",
                fields[0].as_deref().unwrap_or("-"),
                fields[1].as_deref().unwrap_or("-"),
                fields[2].as_deref().unwrap_or("-"),
                fields[3].as_deref().unwrap_or("-"),
            ))
        );

        let outcome = PublishOutcome::from_status(status, revision, http_status, elapsed_ms, error);
        if let Some((cp, _)) = &control {
            cp.end_publish(outcome);
        }

        if config.once {
            break;
        }

        if let Some((cp, _)) = &control {
            cp.wait(wait_delay, &cancel).await;
        } else {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = tokio::time::sleep(wait_delay) => {}
            }
        }
    }

    if let Some((cp, handle)) = control {
        cp.stop();
        if let Some(task) = handle {
            let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
        }
    }

    println!(
        "{}",
        ascii_safe(&format!(
            "[{CODEX_UNIT_ID}] stopped ticks={tick} failed={failed_ticks}"
        ))
    );

    if config.once && failed_ticks > 0 {
        anyhow::bail!("xbrd.codex-quota.service --once failed ({failed_ticks} failed tick(s)).");
    }
    Ok(())
}

async fn read_and_build_snapshot(
    reader: &Option<QuotaReaderFn>,
    codex_home: Option<&Path>,
    tz_name: Option<&str>,
    cancel: &CancellationToken,
) -> Result<BuiltCodexSnapshot> {
    let observed_at = SystemTime::now();
    let res = match reader {
        Some(f) => f(cancel.clone()).await,
        None => read_codex_quota(cancel).await,
    };

    let (read, read_error) = match res {
        Ok(snap) => (Some(snap), None),
        Err(err) => {
            if cancel.is_cancelled() {
                return Err(err);
            }
            (None, Some(err.to_string()))
        }
    };

    let freshness = if read.as_ref().is_some_and(|s| s.source == "sessions") {
        let home = codex_home
            .map(PathBuf::from)
            .or_else(resolve_codex_home_env);
        detect_session_freshness(home.as_deref(), observed_at)
    } else {
        SessionFreshness::not_applicable()
    };

    Ok(build_codex_snapshot(
        read,
        read_error.as_deref(),
        observed_at,
        freshness,
        tz_name,
    ))
}

enum CodexPostError {
    Cancelled,
    Failed { code: Option<u16>, message: String },
}

async fn post_codex_snapshot(
    http: &Client,
    publisher: &str,
    router_token: Option<&str>,
    payload: &Value,
    cancel: &CancellationToken,
) -> std::result::Result<u16, CodexPostError> {
    let url = format!(
        "{}/api/v1/sources/{CODEX_SOURCE_ID}/snapshot",
        publisher.trim_end_matches('/')
    );
    let body_text = payload.to_string();
    let send = async {
        let mut req = http
            .post(&url)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body_text);
        if let Some(tok) = router_token.filter(|s| !s.is_empty()) {
            req = req.bearer_auth(tok);
        }
        let resp = req.send().await.map_err(|e| CodexPostError::Failed {
            code: None,
            message: redact_token(&e.to_string(), router_token),
        })?;
        let status = resp.status();
        let code = status.as_u16();
        let body = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(CodexPostError::Failed {
                code: Some(code),
                message: format!(
                    "publisher returned HTTP {code}: {}",
                    truncate_chars(&redact_token(&body, router_token), 200)
                ),
            });
        }
        if codex_body_rejects_snapshot(&body) {
            return Err(CodexPostError::Failed {
                code: Some(code),
                message: format!(
                    "publisher rejected the snapshot: {}",
                    truncate_chars(&redact_token(&body, router_token), 200)
                ),
            });
        }
        Ok(code)
    };

    tokio::select! {
        _ = cancel.cancelled() => Err(CodexPostError::Cancelled),
        res = tokio::time::timeout(PUBLISH_TIMEOUT, send) => match res {
            Ok(inner) => inner,
            Err(_) => Err(CodexPostError::Failed {
                code: None,
                message: format!("publish timed out after {PUBLISH_TIMEOUT:?}"),
            }),
        }
    }
}

pub fn default_codex_control_port() -> u16 {
    ControlPlane::read_port_from_env(DEFAULT_CODEX_CONTROL_PORT, CODEX_UNIT_ID)
}

fn read_string(obj: &Map<String, Value>, key: &str) -> Option<String> {
    match obj.get(key)? {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn read_f64(obj: &Map<String, Value>, key: &str) -> Option<f64> {
    match obj.get(key)? {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
}

fn read_i64(obj: &Map<String, Value>, key: &str) -> Option<i64> {
    match obj.get(key)? {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn redact_token(text: &str, token: Option<&str>) -> String {
    match token.filter(|s| !s.is_empty()) {
        Some(t) => redact_sensitive(text, &[t]),
        None => redact_sensitive(text, &[]),
    }
}

/// Strictly read-only local Codex quota snapshot for user-initiated UI/API display.
/// Never publishes to the router, never writes heartbeats, and never touches reset-mail state.
/// When `allow_app_server` is true (default in `xbrd.quota.read`), queries live `codex app-server`
/// first and falls back to local session JSONL files.
pub async fn read_codex_readonly_snapshot(
    reader: Option<&QuotaReaderFn>,
    codex_home: Option<&Path>,
    tz_name: Option<&str>,
    allow_app_server: bool,
    cancel: &CancellationToken,
) -> Value {
    let observed_at = SystemTime::now();
    if cancel.is_cancelled() {
        return json!({
            "ok": false,
            "readOnly": true,
            "status": "cancelled",
            "label": LABEL,
            "kind": FIELD_KIND,
            "source": "cancelled",
            "freshness": "unknown",
            "h5_left": Value::Null,
            "h5_reset": Value::Null,
            "d7_left": Value::Null,
            "d7_reset": Value::Null,
            "observedAt": format_iso_utc(observed_at),
            "error": "Codex quota read cancelled.",
        });
    }

    let read_res = if let Some(f) = reader {
        f(cancel.clone()).await
    } else if allow_app_server {
        read_codex_quota_with_home(codex_home, cancel).await
    } else {
        let home = codex_home
            .map(PathBuf::from)
            .or_else(resolve_codex_home_env);
        match home {
            Some(path) => read_from_sessions(&path, cancel).await,
            None => Err(anyhow::anyhow!(
                "CODEX_HOME is not configured; provide codexHome to inspect local session quotas."
            )),
        }
    };

    if cancel.is_cancelled() {
        return json!({
            "ok": false,
            "readOnly": true,
            "status": "cancelled",
            "label": LABEL,
            "kind": FIELD_KIND,
            "source": "cancelled",
            "freshness": "unknown",
            "h5_left": Value::Null,
            "h5_reset": Value::Null,
            "d7_left": Value::Null,
            "d7_reset": Value::Null,
            "observedAt": format_iso_utc(observed_at),
            "error": "Codex quota read cancelled.",
        });
    }

    let (read, read_error) = match read_res {
        Ok(snap) => (Some(snap), None),
        Err(err) => (None, Some(err.to_string())),
    };
    let freshness = if read.as_ref().is_some_and(|s| s.source == "sessions") {
        let home = codex_home
            .map(PathBuf::from)
            .or_else(resolve_codex_home_env);
        detect_session_freshness(home.as_deref(), observed_at)
    } else {
        SessionFreshness::not_applicable()
    };
    let built = build_codex_snapshot(
        read,
        read_error.as_deref(),
        observed_at,
        freshness,
        tz_name,
    );
    let ok = built.status == "ok" || (built.fields.iter().any(Option::is_some));
    json!({
        "ok": ok,
        "readOnly": true,
        "status": built.status,
        "label": LABEL,
        "kind": FIELD_KIND,
        "source": built.source_tag,
        "freshness": built.freshness_label,
        "h5_left": built.fields[0],
        "h5_reset": built.fields[1],
        "d7_left": built.fields[2],
        "d7_reset": built.fields[3],
        "revision": built.revision,
        "observedAt": format_iso_utc(observed_at),
        "error": built.error,
    })
}
