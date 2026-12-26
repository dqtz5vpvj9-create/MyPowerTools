use std::path::{Path, PathBuf};
use std::sync::Arc;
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
    ServiceSettings, ServiceSettingsReader, load_tool_settings, resolve_platform_heartbeat_path,
    resolve_settings_path, resolve_tool_data_root, update_tool_settings,
    validate_http_url_redacted,
};
use crate::time_util::{format_iso_utc, redact_sensitive};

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
    let publisher = PublisherClient::new(settings.timeout(), overrides.router_token)?;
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
            let ui_quota_root = ctx
                .ui_quota_state_root
                .or_else(|| {
                    std::env::var_os("XBRD_UI_QUOTA_STATE_ROOT")
                        .map(PathBuf::from)
                        .filter(|p| !p.as_os_str().is_empty())
                });
            Ok(json!({
                "ok": true,
                "observedAt": format_iso_utc(now),
                "units": {
                    MEM_UNIT_ID: inspect_local_unit_status(&tool_data_root, MEM_UNIT_ID, now),
                    CODEX_UNIT_ID: inspect_local_unit_status(&tool_data_root, CODEX_UNIT_ID, now),
                },
                "uiQuotaWorker": inspect_ui_quota_logs(ui_quota_root.as_deref()),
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
            let allow_app_server = args
                .get("allowAppServer")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let codex_home_arg = args
                .get("codexHome")
                .and_then(Value::as_str)
                .map(PathBuf::from)
                .or(ctx.codex_home);
            let tz_owned = ctx
                .display_tz
                .or_else(|| std::env::var("XBRD_CODEX_QUOTA_TZ").ok());
            let owned_cancel = cancel_ref.cloned().unwrap_or_default();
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
                "settings": settings.to_diagnostics_json(),
            });
            // User-initiated opt-in only: never probe local quota sources automatically.
            if args
                .get("includeLocalQuota")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                let owned_cancel = cancel_ref.cloned().unwrap_or_default();
                let mem_val = read_mem_readonly_snapshot(ctx.mem_collector.as_ref());
                let codex_val = read_codex_readonly_snapshot(
                    ctx.codex_reader.as_ref(),
                    ctx.codex_home.as_deref(),
                    ctx.display_tz.as_deref(),
                    false,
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
            "Unknown XBRD command '{other}'. Known commands: xbrd.health, xbrd.sources.reload, xbrd.panel.read, xbrd.open.panel, xbrd.open.sources, xbrd.source.refresh, xbrd.source.disable, xbrd.source.enable, xbrd.source.delete, xbrd.source.log, xbrd.unit.publish-now, xbrd.unit.state, xbrd.local.status, xbrd.quota.read, xbrd.settings.get, xbrd.settings.set, xbrd.snapshot."
        ),
    }
}

pub async fn run_unit(root: PathBuf, unit: String, cancel: CancellationToken) -> Result<()> {
    let tool_data_root = resolve_tool_data_root(&root);
    let settings_path = resolve_settings_path(&root);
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
                router_token: None,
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
                router_token: None,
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

/// Inspects an explicitly configured UI Quota Worker directory using pure filesystem reads.
/// Never invokes `schtasks.exe`, PowerShell, Python, or `.NET`.
fn inspect_ui_quota_logs(state_root: Option<&Path>) -> Value {
    let Some(root) = state_root else {
        return json!({
            "configured": false,
            "status": "not-configured",
            "note": "External scheduler queries are disabled in native Rust mode; set uiQuotaStateRoot/XBRD_UI_QUOTA_STATE_ROOT to inspect log files.",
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
