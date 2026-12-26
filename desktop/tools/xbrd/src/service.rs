use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
#[cfg(windows)]
use std::time::Duration;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Result, bail};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::codex_quota::{
    CodexRunConfig, QuotaReaderFn, default_codex_control_port, read_codex_readonly_snapshot,
    run_codex_service,
};
use crate::control::{
    CODEX_SOURCE_ID, CODEX_UNIT_ID, MEM_SOURCE_ID, MEM_UNIT_ID, UnitControlClient,
    inspect_local_unit_status,
};
use crate::mem::{
    MemRunConfig, default_mem_control_port, read_mem_readonly_snapshot, run_mem_service,
};
use crate::publisher::PublisherClient;
use crate::settings::{
    ServiceSettings, ServiceSettingsReader, load_tool_settings, read_router_token,
    resolve_platform_heartbeat_path, resolve_settings_path, resolve_tool_data_root,
    update_tool_settings, validate_http_url_redacted,
};
use crate::time_util::{format_iso_utc, redact_sensitive};
#[cfg(windows)]
use crate::time_util::truncate_chars;

const UI_QUOTA_TASK_NAME: &str = r"\XBRD\XBRD UI Quota Worker";

static ACTIVE_QUOTA_CANCEL: LazyLock<Mutex<Option<CancellationToken>>> =
    LazyLock::new(|| Mutex::new(None));

struct ActiveQuotaGuard;
impl Drop for ActiveQuotaGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = ACTIVE_QUOTA_CANCEL.lock() {
            *guard = None;
        }
    }
}

#[derive(Clone, Debug)]
pub struct ExecuteOverrides {
    pub settings_file: Option<PathBuf>,
    pub tool_data_root: Option<PathBuf>,
    pub mem_control_port: Option<u16>,
    pub codex_control_port: Option<u16>,
    pub router_token: Option<String>,
}

impl Default for ExecuteOverrides {
    fn default() -> Self {
        Self {
            settings_file: None,
            tool_data_root: None,
            mem_control_port: None,
            codex_control_port: None,
            router_token: None,
        }
    }
}

/// Extended execution context supporting cancellation and isolated test fixtures
/// without changing the frozen `ExecuteOverrides` struct layout.
#[derive(Default)]
pub struct ExecuteContext {
    pub overrides: ExecuteOverrides,
    pub cancel: Option<CancellationToken>,
    pub mem_collector: Option<Arc<dyn Fn() -> Result<Value> + Send + Sync>>,
    pub codex_reader: Option<QuotaReaderFn>,
    pub codex_home: Option<PathBuf>,
    pub display_tz: Option<String>,
    pub ui_quota_state_root: Option<PathBuf>,
}

pub async fn execute_with(
    root: &Path,
    command: &str,
    args: Value,
    overrides: ExecuteOverrides,
) -> Result<Value> {
    execute_with_context(
        root,
        command,
        args,
        ExecuteContext {
            overrides,
            ..Default::default()
        },
    )
    .await
}

pub async fn execute_with_context(
    root: &Path,
    command: &str,
    args: Value,
    ctx: ExecuteContext,
) -> Result<Value> {
    let overrides = ctx.overrides;
    let cancel_ref = ctx.cancel.as_ref();
    let settings = load_tool_settings(root, overrides.settings_file.as_deref());
    let tool_data_root = overrides
        .tool_data_root
        .unwrap_or_else(|| resolve_tool_data_root(root));
    let resolved_token = overrides.router_token.or_else(|| {
        read_router_token(
            overrides
                .settings_file
                .as_deref()
                .or(settings.values_path.as_deref()),
            Some(root),
        )
    });
    let publisher = PublisherClient::new(settings.timeout(), resolved_token)?;
    let mut unit_client = UnitControlClient::try_new(tool_data_root.clone(), settings.timeout())?;
    if let (Some(mp), Some(cp)) = (overrides.mem_control_port, overrides.codex_control_port) {
        unit_client = unit_client.with_ports(mp, cp);
    }

    let normalized = command.trim().to_ascii_lowercase();
    match normalized.as_str() {
        "xbrd.health" | "health" => {
            Ok(publisher
                .get_health_with_cancel(&settings.publisher_url, cancel_ref)
                .await)
        }
        "xbrd.sources.reload" | "sources.reload" | "sources" => {
            Ok(publisher
                .get_sources_with_cancel(&settings.publisher_url, cancel_ref)
                .await)
        }
        "xbrd.panel.read" | "panel.read" | "panel" => {
            Ok(publisher
                .get_panel_with_cancel(&settings.publisher_url, cancel_ref)
                .await)
        }
        "xbrd.open.panel" | "open.panel" => {
            if let Some(err) = &settings.publisher_url_error {
                bail!("Cannot open panel: {}", redact_sensitive(err, &[]));
            }
            let app_url = format!("{}/panel-app/", settings.publisher_url.trim_end_matches('/'));
            let validated_app_url = validate_http_url_redacted(&app_url)
                .map_err(|e| anyhow::anyhow!("Cannot open panel: {e}"))?;
            let wants_raw = args.get("raw").and_then(Value::as_bool).unwrap_or(false)
                || args
                    .get("target")
                    .and_then(Value::as_str)
                    .is_some_and(|t| t.eq_ignore_ascii_case("raw"));
            let validated_panel_url = if settings.panel_url_error.is_none() {
                validate_http_url_redacted(&settings.panel_url).ok()
            } else {
                None
            };
            let target_url = if wants_raw {
                if let Some(err) = &settings.panel_url_error {
                    bail!("Cannot open raw panel URL: {}", redact_sensitive(err, &[]));
                }
                validated_panel_url.clone().ok_or_else(|| {
                    anyhow::anyhow!("Cannot open raw panel URL: configured panelUrl is invalid.")
                })?
            } else {
                validated_app_url
            };
            // Return the validated http(s) URL for the parent host without launching any browser.
            Ok(json!({
                "ok": true,
                "kind": "navigation",
                "toolId": "xbrd",
                "routeId": "panel",
                "url": target_url,
                "panelUrl": validated_panel_url,
                "openExternal": false,
                "launchHandledByHost": true,
            }))
        }
        "xbrd.open.sources" | "open.sources" => Ok(json!({
            "ok": true,
            "kind": "navigation",
            "toolId": "xbrd",
            "routeId": "sources",
        })),
        "xbrd.source.refresh" => {
            let source_id = require_source_id(&args)?;
            publisher
                .refresh_source_with_cancel(&settings.publisher_url, &source_id, cancel_ref)
                .await
        }
        "xbrd.source.disable" => {
            let source_id = require_source_id(&args)?;
            publisher
                .set_source_enabled_with_cancel(
                    &settings.publisher_url,
                    &source_id,
                    false,
                    cancel_ref,
                )
                .await
        }
        "xbrd.source.enable" => {
            let source_id = require_source_id(&args)?;
            publisher
                .set_source_enabled_with_cancel(
                    &settings.publisher_url,
                    &source_id,
                    true,
                    cancel_ref,
                )
                .await
        }
        "xbrd.source.delete" => {
            let source_id = require_source_id(&args)?;
            publisher
                .delete_source_with_cancel(&settings.publisher_url, &source_id, cancel_ref)
                .await
        }
        "xbrd.source.log" => {
            let source_id = require_source_id(&args)?;
            let lines = args.get("lines").and_then(Value::as_u64).unwrap_or(200);
            publisher
                .get_source_log_with_cancel(&settings.publisher_url, &source_id, lines, cancel_ref)
                .await
        }
        "xbrd.unit.publish-now" => {
            let source_id = resolve_unit_source_id(&args)?;
            let result = unit_client.publish_now(&source_id, cancel_ref).await;
            Ok(serde_json::to_value(result)?)
        }
        "xbrd.unit.state" => {
            let source_id = resolve_unit_source_id(&args)?;
            unit_client.get_state_with_cancel(&source_id, cancel_ref).await
        }
        "xbrd.local.status" | "local.status" => {
            let now = SystemTime::now();
            let query_scheduler = ctx.ui_quota_state_root.is_none();
            let ui_quota_root = resolve_ui_quota_state_root(ctx.ui_quota_state_root);
            let ui_quota = inspect_ui_quota_status(ui_quota_root.as_deref(), query_scheduler).await;
            Ok(json!({
                "ok": true,
                "observedAt": format_iso_utc(now),
                "units": {
                    MEM_UNIT_ID: inspect_local_unit_status(&tool_data_root, MEM_UNIT_ID, now),
                    CODEX_UNIT_ID: inspect_local_unit_status(&tool_data_root, CODEX_UNIT_ID, now),
                },
                "uiQuotaWorker": ui_quota,
            }))
        }
        "xbrd.ui-quota.collect" => {
            let ui_quota_root = resolve_ui_quota_state_root(ctx.ui_quota_state_root);
            run_ui_quota_collect(ui_quota_root.as_deref(), &settings.xbrd_repo_root, cancel_ref)
                .await
        }
        "xbrd.ui-quota.open-verification" => {
            open_ui_quota_verification(&settings.xbrd_repo_root, cancel_ref).await
        }
        "xbrd.ui-quota.open-logs" => {
            let ui_quota_root = resolve_ui_quota_state_root(ctx.ui_quota_state_root);
            open_ui_quota_logs(ui_quota_root.as_deref()).await
        }
        "xbrd.quota.cancel" | "quota.cancel" => {
            let was_running = if let Ok(mut guard) = ACTIVE_QUOTA_CANCEL.lock() {
                if let Some(tok) = guard.take() {
                    tok.cancel();
                    true
                } else {
                    false
                }
            } else {
                false
            };
            Ok(json!({
                "ok": true,
                "cancelled": true,
                "wasRunning": was_running,
            }))
        }
        "xbrd.quota.read" | "quota.read" => {
            let scope = args
                .get("scope")
                .and_then(Value::as_str)
                .unwrap_or("all")
                .trim()
                .to_ascii_lowercase();
            if !matches!(scope.as_str(), "all" | "mem" | "codex") {
                bail!("Invalid quota scope '{scope}'; expected 'all', 'mem', or 'codex'.");
            }
            let codex_home_arg = args
                .get("codexHome")
                .and_then(Value::as_str)
                .map(PathBuf::from)
                .or(ctx.codex_home);
            let allow_app_server = args
                .get("allowAppServer")
                .and_then(Value::as_bool)
                .unwrap_or(codex_home_arg.is_none());
            let tz_owned = ctx
                .display_tz
                .or_else(|| std::env::var("XBRD_CODEX_QUOTA_TZ").ok());
            let owned_cancel = cancel_ref
                .map(CancellationToken::child_token)
                .unwrap_or_default();
            if let Ok(mut guard) = ACTIVE_QUOTA_CANCEL.lock() {
                *guard = Some(owned_cancel.clone());
            }
            let _quota_guard = ActiveQuotaGuard;
            let now = SystemTime::now();
            let mem_val = if matches!(scope.as_str(), "all" | "mem") {
                read_mem_readonly_snapshot(ctx.mem_collector.as_ref())
            } else {
                Value::Null
            };
            let codex_val = if matches!(scope.as_str(), "all" | "codex") {
                read_codex_readonly_snapshot(
                    ctx.codex_reader.as_ref(),
                    codex_home_arg.as_deref(),
                    tz_owned.as_deref(),
                    allow_app_server,
                    &owned_cancel,
                )
                .await
            } else {
                Value::Null
            };
            let cancelled = owned_cancel.is_cancelled()
                || codex_val.get("status").and_then(Value::as_str) == Some("cancelled");
            Ok(json!({
                "ok": !cancelled,
                "cancelled": cancelled,
                "readOnly": true,
                "scope": scope,
                "observedAt": format_iso_utc(now),
                "mem": mem_val,
                "codex": codex_val,
                "localUnits": {
                    MEM_UNIT_ID: inspect_local_unit_status(&tool_data_root, MEM_UNIT_ID, now),
                    CODEX_UNIT_ID: inspect_local_unit_status(&tool_data_root, CODEX_UNIT_ID, now),
                },
            }))
        }
        "xbrd.settings.get" | "settings.get" => Ok(settings.to_diagnostics_json()),
        "xbrd.settings.set" | "settings.set" => {
            let target_path = overrides
                .settings_file
                .or_else(|| settings.values_path.clone())
                .unwrap_or_else(|| {
                    root.join("modules").join("xbrd").join("settings.json")
                });
            let patch = args.get("values").unwrap_or(&args);
            let updated = update_tool_settings(&target_path, patch)?;
            Ok(updated.to_diagnostics_json())
        }
        "xbrd.snapshot" => {
            let (health, sources, panel) = tokio::join!(
                publisher.get_health_with_cancel(&settings.publisher_url, cancel_ref),
                publisher.get_sources_with_cancel(&settings.publisher_url, cancel_ref),
                publisher.get_panel_with_cancel(&settings.publisher_url, cancel_ref),
            );
            let now = SystemTime::now();
            let query_scheduler = ctx.ui_quota_state_root.is_none();
            let ui_quota_root = resolve_ui_quota_state_root(ctx.ui_quota_state_root);
            let ui_quota = inspect_ui_quota_status(ui_quota_root.as_deref(), query_scheduler).await;
            let units = json!({
                MEM_UNIT_ID: inspect_local_unit_status(&tool_data_root, MEM_UNIT_ID, now),
                CODEX_UNIT_ID: inspect_local_unit_status(&tool_data_root, CODEX_UNIT_ID, now),
            });
            let mut out = json!({
                "ok": health.get("ok").and_then(Value::as_bool).unwrap_or(false),
                "health": health,
                "sources": sources,
                "panel": panel,
                "units": units,
                "uiQuotaWorker": ui_quota,
                "settings": settings.to_diagnostics_json(),
            });
            // User-initiated opt-in only: never probe local quota sources automatically.
            if args
                .get("includeLocalQuota")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                let owned_cancel = cancel_ref.cloned().unwrap_or_default();
                let allow_app_server = args
                    .get("allowAppServer")
                    .and_then(Value::as_bool)
                    .unwrap_or(ctx.codex_home.is_none());
                let mem_val = read_mem_readonly_snapshot(ctx.mem_collector.as_ref());
                let codex_val = read_codex_readonly_snapshot(
                    ctx.codex_reader.as_ref(),
                    ctx.codex_home.as_deref(),
                    ctx.display_tz.as_deref(),
                    allow_app_server,
                    &owned_cancel,
                )
                .await;
                out["localQuota"] = json!({
                    "readOnly": true,
                    "observedAt": format_iso_utc(now),
                    "mem": mem_val,
                    "codex": codex_val,
                });
            }
            Ok(out)
        }
        other => bail!(
            "Unknown XBRD command '{other}'. Known commands: xbrd.health, xbrd.sources.reload, xbrd.panel.read, xbrd.open.panel, xbrd.open.sources, xbrd.source.refresh, xbrd.source.disable, xbrd.source.enable, xbrd.source.delete, xbrd.source.log, xbrd.unit.publish-now, xbrd.unit.state, xbrd.local.status, xbrd.ui-quota.collect, xbrd.ui-quota.open-verification, xbrd.ui-quota.open-logs, xbrd.quota.read, xbrd.quota.cancel, xbrd.settings.get, xbrd.settings.set, xbrd.snapshot."
        ),
    }
}

pub async fn run_unit(root: PathBuf, unit: String, cancel: CancellationToken) -> Result<()> {
    let tool_data_root = resolve_tool_data_root(&root);
    let settings_path = resolve_settings_path(&root);
    let router_token = read_router_token(settings_path.as_deref(), Some(&root));
    let platform_heartbeat_file = resolve_platform_heartbeat_path(&root, &unit);

    match unit.as_str() {
        MEM_UNIT_ID => {
            let defaults = ServiceSettings::from_env("mem");
            let reader = ServiceSettingsReader::new("mem", settings_path, defaults);
            let config = MemRunConfig {
                tool_data_root,
                platform_heartbeat_file,
                control_port: default_mem_control_port(),
                once: false,
                dry_run: false,
                router_token,
                collector: None,
            };
            run_mem_service(reader, config, cancel).await
        }
        CODEX_UNIT_ID => {
            let defaults = ServiceSettings::from_env("codex");
            let reader = ServiceSettingsReader::new("codex", settings_path, defaults);
            let config = CodexRunConfig {
                tool_data_root,
                platform_heartbeat_file,
                control_port: default_codex_control_port(),
                once: false,
                dry_run: false,
                router_token,
                codex_home: None,
                display_tz: None,
                reader: None,
            };
            run_codex_service(reader, config, cancel).await
        }
        other => bail!(
            "Unknown XBRD service unit '{other}'; expected '{MEM_UNIT_ID}' or '{CODEX_UNIT_ID}'."
        ),
    }
}

fn require_source_id(args: &Value) -> Result<String> {
    args.get("sourceId")
        .or_else(|| args.get("source_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .ok_or_else(|| anyhow::anyhow!("Missing required 'sourceId' argument."))
}

fn resolve_unit_source_id(args: &Value) -> Result<String> {
    if let Some(source_id) = args
        .get("sourceId")
        .or_else(|| args.get("source_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Ok(source_id.to_string());
    }
    if let Some(unit) = args
        .get("unit")
        .or_else(|| args.get("unitId"))
        .and_then(Value::as_str)
        .map(str::trim)
    {
        return match unit {
            MEM_UNIT_ID => Ok(MEM_SOURCE_ID.to_string()),
            CODEX_UNIT_ID => Ok(CODEX_SOURCE_ID.to_string()),
            other => bail!("Unknown XBRD service unit '{other}'."),
        };
    }
    bail!("Missing required 'sourceId' or 'unit' argument.")
}

fn resolve_ui_quota_state_root(explicit: Option<PathBuf>) -> Option<PathBuf> {
    if let Some(path) = explicit {
        return Some(path);
    }
    if let Some(env_path) = std::env::var_os("XBRD_UI_QUOTA_STATE_ROOT")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
    {
        return Some(env_path);
    }
    #[cfg(windows)]
    {
        std::env::var_os("LOCALAPPDATA")
            .filter(|v| !v.is_empty())
            .map(|local| PathBuf::from(local).join("XBRD").join("ui-quota-worker"))
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// Inspects the UI Quota Worker directory and (on Windows) queries `\XBRD\XBRD UI Quota Worker`
/// via `schtasks /Query`.
async fn inspect_ui_quota_status(state_root: Option<&Path>, query_scheduler: bool) -> Value {
    let mut base = inspect_ui_quota_logs(state_root);
    if let Some(root) = state_root {
        let runner_script = root.join("run-ui-quota-worker.ps1");
        let venv_python = root.join(".venv").join("Scripts").join("python.exe");
        let collector_installed = runner_script.is_file() || venv_python.is_file();
        if let Some(obj) = base.as_object_mut() {
            obj.insert(
                "stateRoot".to_string(),
                Value::String(root.display().to_string()),
            );
            obj.insert(
                "collectorInstalled".to_string(),
                Value::Bool(collector_installed),
            );
            obj.insert(
                "runnerScriptPath".to_string(),
                Value::String(runner_script.display().to_string()),
            );
        }
    }
    if query_scheduler {
        let task_status = query_ui_quota_scheduled_task().await;
        if let Some(obj) = base.as_object_mut() {
            obj.insert("scheduledTask".to_string(), task_status);
        }
    }
    base
}

fn inspect_ui_quota_logs(state_root: Option<&Path>) -> Value {
    let Some(root) = state_root else {
        return json!({
            "configured": false,
            "status": "not-configured",
            "note": "未找到 UI Quota Worker 状态目录；可配置 XBRD_UI_QUOTA_STATE_ROOT 或在 %LOCALAPPDATA%\\XBRD\\ui-quota-worker 安装采集器。",
            "logFiles": [],
        });
    };
    let logs_dir = root.join("logs");
    if !logs_dir.is_dir() {
        return json!({
            "configured": true,
            "status": "missing-logs",
            "logDirectory": logs_dir.display().to_string(),
            "logFiles": [],
        });
    }
    let mut entries: Vec<(SystemTime, Value)> = std::fs::read_dir(&logs_dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let meta = entry.metadata().ok()?;
            if !meta.is_file() {
                return None;
            }
            let modified = meta.modified().unwrap_or(UNIX_EPOCH);
            let name = entry.file_name().to_string_lossy().into_owned();
            Some((
                modified,
                json!({
                    "name": name,
                    "writtenAt": format_iso_utc(modified),
                    "sizeBytes": meta.len(),
                }),
            ))
        })
        .collect();
    entries.sort_by(|a, b| b.0.cmp(&a.0));
    entries.truncate(12);
    let log_files: Vec<Value> = entries.into_iter().map(|(_, v)| v).collect();
    json!({
        "configured": true,
        "status": "ok",
        "logDirectory": logs_dir.display().to_string(),
        "logFiles": log_files,
    })
}

async fn query_ui_quota_scheduled_task() -> Value {
    #[cfg(not(windows))]
    {
        json!({
            "queried": false,
            "taskName": UI_QUOTA_TASK_NAME,
            "note": "Windows 计划任务仅在 Windows 上可用。",
        })
    }
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let schtasks = std::env::var_os("SystemRoot")
            .map(|r| PathBuf::from(r).join("System32").join("schtasks.exe"))
            .filter(|p| p.is_file())
            .unwrap_or_else(|| PathBuf::from("schtasks.exe"));
        let mut cmd = tokio::process::Command::new(schtasks);
        cmd.args(["/Query", "/TN", UI_QUOTA_TASK_NAME, "/FO", "LIST", "/V"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .creation_flags(CREATE_NO_WINDOW);
        let output = match tokio::time::timeout(Duration::from_secs(10), cmd.output()).await {
            Ok(Ok(out)) => out,
            Ok(Err(e)) => {
                return json!({
                    "queried": false,
                    "taskName": UI_QUOTA_TASK_NAME,
                    "note": format!("schtasks 无法启动：{e}"),
                });
            }
            Err(_) => {
                return json!({
                    "queried": false,
                    "taskName": UI_QUOTA_TASK_NAME,
                    "note": "schtasks 查询超时。",
                });
            }
        };
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let combined = format!("{stdout}\n{stderr}");
        let read_label = |labels: &[&str]| -> String {
            for line in combined.lines() {
                if let Some((k, v)) = line.split_once(':') {
                    let key = k.trim();
                    if labels.iter().any(|cand| key.eq_ignore_ascii_case(cand)) {
                        return v.trim().to_string();
                    }
                }
            }
            String::new()
        };
        let state = read_label(&["Status", "状态"]);
        let task_state = read_label(&["Scheduled Task State", "计划任务状态"]);
        let last_run = read_label(&["Last Run Time", "上次运行时间"]);
        let last_result = read_label(&["Last Result", "上次结果"]);
        let next_run = read_label(&["Next Run Time", "下次运行时间"]);
        let task_to_run = read_label(&["Task To Run", "要运行的任务"]);
        let parsed = !state.is_empty() || !last_run.is_empty() || !task_state.is_empty();
        if !parsed {
            let first = combined
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .unwrap_or("未找到该计划任务");
            return json!({
                "queried": false,
                "taskName": UI_QUOTA_TASK_NAME,
                "note": truncate_chars(&redact_sensitive(first, &[]), 200),
            });
        }
        json!({
            "queried": true,
            "taskName": UI_QUOTA_TASK_NAME,
            "state": if !task_state.is_empty() { task_state } else { state },
            "lastRunTime": if last_run.is_empty() { "—" } else { &last_run },
            "lastResult": if last_result.is_empty() { "—" } else { &last_result },
            "nextRunTime": if next_run.is_empty() { "—" } else { &next_run },
            "taskToRun": task_to_run,
            "note": "schtasks /Query",
        })
    }
}

#[cfg(windows)]
fn resolve_powershell_exe() -> PathBuf {
    std::env::var_os("SystemRoot")
        .map(|r| {
            PathBuf::from(r)
                .join("System32")
                .join("WindowsPowerShell")
                .join("v1.0")
                .join("powershell.exe")
        })
        .filter(|p| p.is_file())
        .unwrap_or_else(|| PathBuf::from("powershell.exe"))
}

async fn run_ui_quota_collect(
    state_root: Option<&Path>,
    repo_root: &str,
    cancel: Option<&CancellationToken>,
) -> Result<Value> {
    #[cfg(not(windows))]
    {
        let _ = (state_root, repo_root, cancel);
        bail!("UI Quota Worker 仅在 Windows 上可用。");
    }
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let root = state_root.ok_or_else(|| anyhow::anyhow!("未找到 UI Quota Worker 状态目录。"))?;
        let runner = root.join("run-ui-quota-worker.ps1");
        let venv_python = root.join(".venv").join("Scripts").join("python.exe");
        let (program, args, work_dir): (PathBuf, Vec<String>, PathBuf) = if runner.is_file() {
            (
                resolve_powershell_exe(),
                vec![
                    "-NoProfile".into(),
                    "-ExecutionPolicy".into(),
                    "Bypass".into(),
                    "-File".into(),
                    runner.display().to_string(),
                ],
                root.to_path_buf(),
            )
        } else {
            let repo = Path::new(repo_root.trim());
            let worker = repo.join("tools").join("xbrd_ui_quota_worker.py");
            let env_file = repo.join("secrets").join("xbrd_ui_quota_worker.env");
            if !venv_python.is_file() {
                bail!(
                    "未找到采集入口。期望 {} 或 {}。",
                    runner.display(),
                    venv_python.display()
                );
            }
            if !worker.is_file() {
                bail!(
                    "采集脚本不存在：{}（检查设置 xbrdRepoRoot）。",
                    worker.display()
                );
            }
            (
                venv_python,
                vec![
                    "-u".into(),
                    worker.display().to_string(),
                    "--env-file".into(),
                    env_file.display().to_string(),
                ],
                repo.to_path_buf(),
            )
        };

        let mut cmd = tokio::process::Command::new(&program);
        cmd.args(&args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .creation_flags(CREATE_NO_WINDOW);
        if work_dir.is_dir() {
            cmd.current_dir(&work_dir);
        }
        let child = cmd
            .spawn()
            .map_err(|e| anyhow::anyhow!("无法启动 UI Quota 采集器：{e}"))?;
        let wait_fut = tokio::time::timeout(Duration::from_secs(180), child.wait_with_output());
        let output = if let Some(tok) = cancel {
            tokio::select! {
                biased;
                () = tok.cancelled() => bail!("UI Quota 采集已取消。"),
                res = wait_fut => res.map_err(|_| anyhow::anyhow!("UI Quota 采集超时。"))??,
            }
        } else {
            wait_fut
                .await
                .map_err(|_| anyhow::anyhow!("UI Quota 采集超时。"))??
        };
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let combined = format!("{}\n{}", stdout.trim(), stderr.trim())
            .trim()
            .to_string();
        let redacted = truncate_chars(&redact_sensitive(&combined, &[]), 2000);
        let code = output.status.code().unwrap_or(-1);
        Ok(json!({
            "ok": output.status.success(),
            "exitCode": code,
            "summary": if output.status.success() { "UI 配额采集完成（exit 0）".to_string() } else { format!("UI 配额采集失败（exit {code}）") },
            "output": redacted,
        }))
    }
}

async fn open_ui_quota_verification(
    repo_root: &str,
    cancel: Option<&CancellationToken>,
) -> Result<Value> {
    #[cfg(not(windows))]
    {
        let _ = (repo_root, cancel);
        bail!("打开配额验证窗口仅在 Windows 上可用。");
    }
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let repo = Path::new(repo_root.trim());
        let candidates = [
            repo.join("scripts").join("xbrd-start-ui-quota-edge.ps1"),
            repo.join("xbrd-start-ui-quota-edge.ps1"),
        ];
        let Some(script) = candidates.into_iter().find(|p| p.is_file()) else {
            bail!(
                "未找到 xbrd-start-ui-quota-edge.ps1（请先在设置中配置 xbrdRepoRoot）。"
            );
        };
        let mut cmd = tokio::process::Command::new(resolve_powershell_exe());
        cmd.args([
            "-NoProfile",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
            &script.display().to_string(),
            "-Visible",
        ])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .creation_flags(CREATE_NO_WINDOW);
        if repo.is_dir() {
            cmd.current_dir(repo);
        }
        let child = cmd
            .spawn()
            .map_err(|e| anyhow::anyhow!("无法启动验证窗口脚本：{e}"))?;
        let wait_fut = tokio::time::timeout(Duration::from_secs(180), child.wait_with_output());
        let output = if let Some(tok) = cancel {
            tokio::select! {
                biased;
                () = tok.cancelled() => bail!("操作已取消。"),
                res = wait_fut => res.map_err(|_| anyhow::anyhow!("打开验证窗口超时。"))??,
            }
        } else {
            wait_fut
                .await
                .map_err(|_| anyhow::anyhow!("打开验证窗口超时。"))??
        };
        let code = output.status.code().unwrap_or(-1);
        let combined = format!(
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout).trim(),
            String::from_utf8_lossy(&output.stderr).trim()
        )
        .trim()
        .to_string();
        Ok(json!({
            "ok": output.status.success(),
            "exitCode": code,
            "path": script.display().to_string(),
            "summary": if output.status.success() { "已启动配额验证窗口".to_string() } else { format!("验证窗口脚本退出码 {code}") },
            "output": truncate_chars(&redact_sensitive(&combined, &[]), 2000),
        }))
    }
}

async fn open_ui_quota_logs(state_root: Option<&Path>) -> Result<Value> {
    #[cfg(not(windows))]
    {
        let _ = state_root;
        bail!("打开日志目录仅在 Windows 上可用。");
    }
    #[cfg(windows)]
    {
        let root = state_root.ok_or_else(|| anyhow::anyhow!("未找到 UI Quota Worker 状态目录。"))?;
        let logs_dir = root.join("logs");
        let target = if logs_dir.is_dir() {
            logs_dir
        } else if root.is_dir() {
            root.to_path_buf()
        } else {
            bail!("日志目录不存在：{}", logs_dir.display());
        };
        let explorer = std::env::var_os("SystemRoot")
            .map(|r| PathBuf::from(r).join("explorer.exe"))
            .filter(|p| p.is_file())
            .unwrap_or_else(|| PathBuf::from("explorer.exe"));
        std::process::Command::new(explorer)
            .arg(&target)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map_err(|e| anyhow::anyhow!("无法打开资源管理器：{e}"))?;
        Ok(json!({
            "ok": true,
            "path": target.display().to_string(),
            "summary": format!("已打开目录：{}", target.display()),
        }))
    }
}
