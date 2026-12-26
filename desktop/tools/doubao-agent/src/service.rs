//! Command execution, loopback HTTP/SSE client, overlay validation, logs, and config workflows.

use crate::constants::{
    CANONICAL_MCP_SSE_URL, CANONICAL_PLANNER_BASE_URL, CANONICAL_TOOL_BASE_URL,
    CONTROLLER_INSTANCE_TOKEN, CONTROLLER_UNIT_ID, FALLBACK_MODELS, MAX_INSTRUCTION_CHARS,
    MAX_LOG_BYTES, MAX_MODEL_NAME_CHARS, MAX_OVERLAY_DURATION_MS, MAX_OVERLAY_RADIUS,
    MAX_SYSTEM_PROMPT_CHARS, MAX_TRACE_DETAIL_CHARS, MIN_OVERLAY_DURATION_MS, MIN_OVERLAY_RADIUS,
    MODULE_ID, START_READY_TIMEOUT_SECS, STOP_READY_TIMEOUT_SECS, TASK_IDLE_TIMEOUT_SECS,
};
use crate::models::{
    AgentModel, ConfigurationState, LogFileInfo, NotificationEnvelope, NotificationTestResult,
    OperationResult, OverlayStatus, RuntimeProcess, RuntimeSecurityState, RuntimeState,
    SecretUpdate, ServiceStatus, TaskEvent, TaskRequest,
};
use crate::platform::{
    NativeRuntimeController, RuntimeController, inspect_runtime_layout, runtime_files_available,
};
use crate::redact::{
    limit_text, normalize_screenshot, redact_path, redact_potential_image_payload, redact_sensitive,
    redact_with_known_secrets, sanitize_event_json, trim_single_line,
};
use crate::settings::{
    apply_module_settings_from_value, args_object, collect_known_secrets, explicit_approval_error,
    module_settings_schema, module_settings_snapshot_json, normalize_planner_api_base_url,
    parse_user_approval, persist_session, read_env_value, read_secret_configuration,
    read_tool_auth_key, save_module_settings, save_secrets_atomic,
    validate_effective_authentication, validate_module_settings_patch, validate_secret_update,
};
use crate::state::{RootState, shared_state};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write as _;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::TcpStream;
use tokio_util::sync::CancellationToken;

/// Endpoint configuration (canonical loopback in production; ephemeral loopback in tests).
#[derive(Debug, Clone)]
pub struct Endpoints {
    pub planner_base_url: String,
    pub tool_base_url: String,
    pub mcp_base_url: String,
    pub mcp_host: String,
    pub mcp_port: u16,
    pub tool_port: u16,
}

impl Default for Endpoints {
    fn default() -> Self {
        Self {
            planner_base_url: CANONICAL_PLANNER_BASE_URL.to_string(),
            tool_base_url: CANONICAL_TOOL_BASE_URL.to_string(),
            mcp_base_url: crate::constants::CANONICAL_MCP_BASE_URL.to_string(),
            mcp_host: "127.0.0.1".to_string(),
            mcp_port: crate::constants::MCP_SERVER_PORT,
            tool_port: crate::constants::TOOL_SERVER_PORT,
        }
    }
}

/// Service context combining shared per-root state, HTTP client, endpoints, and runtime controller.
pub struct ServiceEnv {
    pub state: Arc<RootState>,
    pub http: reqwest::Client,
    pub endpoints: Endpoints,
    pub controller: Arc<dyn RuntimeController>,
}

impl ServiceEnv {
    pub fn production(root: &Path) -> anyhow::Result<Self> {
        Ok(Self {
            state: shared_state(root),
            http: create_loopback_client(Duration::from_secs(2))?,
            endpoints: Endpoints::default(),
            controller: NativeRuntimeController::shared(),
        })
    }
}

pub fn create_loopback_client(connect_timeout: Duration) -> anyhow::Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(connect_timeout)
        .build()?)
}

/// Dispatches any supported `doubao-agent.*` command against the supplied `ServiceEnv`.
pub async fn execute_with_env(
    env: &ServiceEnv,
    command: &str,
    args: Value,
) -> anyhow::Result<Value> {
    execute_with_env_cancelable(env, command, args, CancellationToken::new()).await
}

/// Dispatches any supported `doubao-agent.*` command with a caller-supplied disconnect
/// cancellation token. Dropping the returned future or cancelling `disconnect_cancel`
/// triggers cancel-on-disconnect cleanup for active tasks and controller operations.
pub async fn execute_with_env_cancelable(
    env: &ServiceEnv,
    command: &str,
    args: Value,
    disconnect_cancel: CancellationToken,
) -> anyhow::Result<Value> {
    let map = args_object(&args)?;
    match command {
        // Legacy module commands
        "doubao-agent.status.summary" | "doubao-agent.health.check" => {
            status_summary(env).await
        }
        "doubao-agent.planner.health" => single_service_health(env, "planner").await,
        "doubao-agent.tool.health" => single_service_health(env, "tool").await,
        "doubao-agent.mcp.health" => single_service_health(env, "mcp").await,
        "doubao-agent.self-test" => self_test(env),
        "doubao-agent.logs.summary" => logs_summary(env),
        "doubao-agent.logs.tail" => logs_tail(env, &map),
        "doubao-agent.notification.test" => {
            let result = build_notification_test_event(env, &map);
            Ok(serde_json::to_value(result)?)
        }

        // Read-only zero-network initial paint snapshot
        "doubao-agent.snapshot.local" => Ok(build_ui_snapshot(env, false)),
        // User-initiated live status refresh
        "doubao-agent.refresh" => refresh(env).await,

        // Runtime controller lifecycle
        "doubao-agent.runtime.inspect" => {
            let security = inspect_runtime(env).await;
            {
                let mut inner = env.state.inner.lock().unwrap_or_else(|e| e.into_inner());
                inner.security = security.clone();
                inner.snapshot_revision += 1;
            }
            Ok(json!({
                "security": security,
                "snapshot": build_ui_snapshot(env, false),
            }))
        }
        "doubao-agent.runtime.start" => {
            if !parse_user_approval(&map) {
                return Ok(with_operation_and_snapshot(
                    env,
                    explicit_approval_error("启动豆包本地运行时"),
                ));
            }
            let result = runtime_start(env, &disconnect_cancel).await;
            Ok(with_operation_and_snapshot(env, result))
        }
        "doubao-agent.runtime.stop" => {
            if !parse_user_approval(&map) {
                return Ok(with_operation_and_snapshot(
                    env,
                    explicit_approval_error("停止豆包本地运行时"),
                ));
            }
            stop_active_task(env);
            let result = runtime_stop(env, &disconnect_cancel).await;
            Ok(with_operation_and_snapshot(env, result))
        }
        "doubao-agent.runtime.restart" => {
            if !parse_user_approval(&map) {
                return Ok(with_operation_and_snapshot(
                    env,
                    explicit_approval_error("重启豆包本地运行时"),
                ));
            }
            stop_active_task(env);
            let stop_res = runtime_stop(env, &disconnect_cancel).await;
            let result = if !stop_res.success {
                stop_res
            } else if disconnect_cancel.is_cancelled() {
                OperationResult::err("重启已取消。", "canceled")
            } else {
                runtime_start(env, &disconnect_cancel).await
            };
            Ok(with_operation_and_snapshot(env, result))
        }

        // Task execution, stop, trace & report
        "doubao-agent.task.run" => {
            let result = task_run(env, &map, &disconnect_cancel).await;
            Ok(with_operation_and_snapshot(env, result))
        }
        "doubao-agent.task.stop" => {
            let stopped = stop_active_task(env);
            let result = if stopped {
                OperationResult::ok("已请求停止任务。", "cancel-sent")
            } else {
                OperationResult::err("当前没有正在执行的任务。", "no-active-task")
            };
            Ok(with_operation_and_snapshot(env, result))
        }
        "doubao-agent.trace.clear" => {
            {
                let mut inner = env.state.inner.lock().unwrap_or_else(|e| e.into_inner());
                inner.clear_trace();
            }
            Ok(with_operation_and_snapshot(
                env,
                OperationResult::ok("运行记录已清空", "trace-cleared"),
            ))
        }
        "doubao-agent.report.get" => Ok(report_get(env)),

        // Overlay actions
        "doubao-agent.overlay.action" => {
            let result = overlay_action(env, &map).await;
            Ok(with_operation_and_snapshot(env, result))
        }

        // Session & configuration
        "doubao-agent.session.save" => {
            let result = session_save(env, &map);
            Ok(with_operation_and_snapshot(env, result))
        }
        "doubao-agent.config.save" => {
            let result = config_save(env, &map, &disconnect_cancel).await;
            Ok(with_operation_and_snapshot(env, result))
        }
        "doubao-agent.config.test" => {
            let result = config_test(env).await;
            Ok(with_operation_and_snapshot(env, result))
        }

        // Module fixed-endpoint settings
        "doubao-agent.module.settings.schema" => Ok(json!({
            "moduleId": MODULE_ID,
            "schema": module_settings_schema(),
        })),
        "doubao-agent.module.settings.get" => {
            let inner = env.state.inner.lock().unwrap_or_else(|e| e.into_inner());
            Ok(module_settings_snapshot_json(
                &inner.module_settings,
                inner.module_settings_revision,
            ))
        }
        "doubao-agent.module.settings.validate" => {
            let patch = map.get("patch").cloned().unwrap_or_else(|| Value::Object(map.clone()));
            let (ok, errors) = validate_module_settings_patch(&patch);
            Ok(json!({
                "ok": ok,
                "messages": errors,
            }))
        }
        "doubao-agent.module.settings.apply" => {
            let values = map.get("values").cloned().unwrap_or_else(|| Value::Object(map.clone()));
            let applied = apply_module_settings_from_value(&values);
            save_module_settings(&env.state.paths.module_settings_file, &applied)?;
            let rev = {
                let mut inner = env.state.inner.lock().unwrap_or_else(|e| e.into_inner());
                inner.module_settings = applied.clone();
                let next_rev = map
                    .get("revision")
                    .and_then(Value::as_u64)
                    .unwrap_or_else(|| inner.module_settings_revision.saturating_add(1));
                inner.module_settings_revision = next_rev;
                inner.snapshot_revision = inner.snapshot_revision.saturating_add(1);
                next_rev
            };
            Ok(module_settings_snapshot_json(&applied, rev))
        }

        // Controller unit status
        "doubao-agent.controller.status" => Ok(controller_status(env)),

        _ => anyhow::bail!("Command '{command}' is not implemented by Doubao Agent."),
    }
}

struct CancelOnDrop {
    token: CancellationToken,
    disarmed: bool,
}

impl CancelOnDrop {
    fn new(parent: &CancellationToken) -> Self {
        Self {
            token: parent.child_token(),
            disarmed: false,
        }
    }

    fn token(&self) -> CancellationToken {
        self.token.clone()
    }

    fn disarm(&mut self) {
        self.disarmed = true;
    }
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if !self.disarmed {
            self.token.cancel();
        }
    }
}

async fn inspect_runtime(env: &ServiceEnv) -> RuntimeSecurityState {
    let controller = Arc::clone(&env.controller);
    let paths = env.state.paths.clone();
    tokio::task::spawn_blocking(move || controller.inspect(&paths))
        .await
        .unwrap_or_else(|err| {
            RuntimeSecurityState::unverified(format!("运行时安全检查任务失败：{err}"))
        })
}

fn build_notification_test_event(
    env: &ServiceEnv,
    args: &Map<String, Value>,
) -> NotificationTestResult {
    let known = collect_known_secrets(&env.state.paths.secret_file, &env.state.paths.runtime_root);
    let raw_title = args
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("豆包 Computer Use 测试通知");
    let raw_body = args
        .get("message")
        .or_else(|| args.get("body"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("来自 Doubao Computer Use 的测试通知事件。");
    let severity = match args
        .get("severity")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("warning") => "warning",
        Some("error") => "error",
        Some("success") => "success",
        _ => "info",
    }
    .to_string();

    let title = limit_text(&redact_with_known_secrets(raw_title, &known), 256);
    let body = limit_text(&redact_with_known_secrets(raw_body, &known), 2_000);
    let created_at = chrono::Utc::now().to_rfc3339();
    let mut inner = env.state.inner.lock().unwrap_or_else(|e| e.into_inner());
    let sequence = inner.next_notification_sequence();
    let event_id = format!("{MODULE_ID}-notification-test-{sequence}");
    let message = format!("已生成待宿主 NotificationCenter 发布的测试事件（{event_id}）。");
    let result = NotificationTestResult {
        module_id: MODULE_ID.to_string(),
        command_id: "doubao-agent.notification.test".to_string(),
        event: "notification.test".to_string(),
        event_type: "notification.test".to_string(),
        execution_type: "host.notification.test".to_string(),
        published: false,
        requires_host_publication: true,
        title: title.clone(),
        message,
        severity: severity.clone(),
        created_at: created_at.clone(),
        event_id: event_id.clone(),
        sequence,
        notification: NotificationEnvelope {
            source_module_id: MODULE_ID.to_string(),
            topic: "notification.test".to_string(),
            severity,
            title,
            body,
            created_at,
            event_id,
            metadata: json!({
                "moduleId": MODULE_ID,
                "commandId": "doubao-agent.notification.test",
                "sequence": sequence,
            }),
        },
    };
    inner.last_notification_event = Some(result.clone());
    inner.snapshot_revision = inner.snapshot_revision.saturating_add(1);
    result
}

fn with_operation_and_snapshot(env: &ServiceEnv, result: OperationResult) -> Value {
    let mut snapshot = build_ui_snapshot(env, false);
    if let Some(map) = snapshot.as_object_mut() {
        map.insert("operation".to_string(), serde_json::to_value(&result).unwrap_or(Value::Null));
        map.insert("actionMessage".to_string(), Value::String(result.message));
        map.insert("hasActionError".to_string(), Value::Bool(!result.success));
    }
    snapshot
}

fn stop_active_task(env: &ServiceEnv) -> bool {
    let token = env
        .state
        .inner
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .task_cancel
        .clone();
    if let Some(cancel) = token {
        cancel.cancel();
        true
    } else {
        false
    }
}

async fn status_summary(env: &ServiceEnv) -> anyhow::Result<Value> {
    let (planner, tool, mcp) = check_module_services(env).await;
    let checks = [planner, tool, mcp];
    let running = checks.iter().filter(|c| c.is_online).count();
    let services_json: Vec<Value> = checks
        .iter()
        .map(|s| {
            json!({
                "id": s.id,
                "label": s.display_name,
                "ok": s.is_online,
                "message": s.detail,
            })
        })
        .collect();
    let extract_port = |base: &str| {
        url::Url::parse(base)
            .ok()
            .and_then(|u| u.port_or_known_default())
            .unwrap_or(0)
    };
    let summary = if running == checks.len() {
        "Planner, Tool Server, and MCP Server are reachable.".to_string()
    } else {
        format!("{running}/{} Doubao runtime service(s) are reachable.", checks.len())
    };
    Ok(json!({
        "moduleId": MODULE_ID,
        "state": if running == checks.len() { "running" } else { "degraded" },
        "summary": summary,
        "runningServices": running,
        "totalServices": checks.len(),
        "services": services_json,
        "ports": {
            "planner": extract_port(&env.endpoints.planner_base_url),
            "tool": extract_port(&env.endpoints.tool_base_url),
            "mcp": extract_port(&env.endpoints.mcp_base_url),
        }
    }))
}

async fn single_service_health(env: &ServiceEnv, service_id: &str) -> anyhow::Result<Value> {
    let check = match service_id {
        "planner" => {
            probe_module_http(
                env,
                "planner",
                "Agent Planner",
                &format!("{}/health", env.endpoints.planner_base_url.trim_end_matches('/')),
                false,
                true,
            )
            .await
        }
        "tool" => {
            probe_module_http(
                env,
                "tool",
                "Tool Server",
                &format!("{}/config", env.endpoints.tool_base_url.trim_end_matches('/')),
                false,
                false,
            )
            .await
        }
        "mcp" => {
            probe_module_http(
                env,
                "mcp",
                "MCP Server",
                &format!("{}/sse", env.endpoints.mcp_base_url.trim_end_matches('/')),
                true,
                false,
            )
            .await
        }
        _ => anyhow::bail!("Unknown service id '{service_id}'."),
    };
    let payload = json!({
        "id": check.id,
        "label": check.display_name,
        "ok": check.is_online,
        "message": check.detail,
    });
    if check.is_online {
        Ok(payload)
    } else {
        anyhow::bail!("{}", check.detail)
    }
}

async fn check_module_services(env: &ServiceEnv) -> (ServiceStatus, ServiceStatus, ServiceStatus) {
    let planner_url = format!("{}/health", env.endpoints.planner_base_url.trim_end_matches('/'));
    let tool_url = format!("{}/config", env.endpoints.tool_base_url.trim_end_matches('/'));
    let mcp_url = format!("{}/sse", env.endpoints.mcp_base_url.trim_end_matches('/'));
    tokio::join!(
        probe_module_http(env, "planner", "Agent Planner", &planner_url, false, true),
        probe_module_http(env, "tool", "Tool Server", &tool_url, false, false),
        probe_module_http(env, "mcp", "MCP Server", &mcp_url, true, false),
    )
}

async fn probe_module_http(
    env: &ServiceEnv,
    id: &str,
    label: &str,
    url: &str,
    headers_only: bool,
    include_success_body: bool,
) -> ServiceStatus {
    let start = Instant::now();
    let mut req = env.http.get(url).timeout(Duration::from_millis(1200));
    req = req.header(
        reqwest::header::ACCEPT,
        if headers_only {
            "text/event-stream"
        } else {
            "application/json"
        },
    );
    if id == "tool" {
        let key = read_tool_auth_key(&env.state.paths.runtime_root, &env.state.paths.secret_file);
        if !key.is_empty() {
            req = req.header("X-API-Key", key);
        }
    }

    let known_secrets =
        collect_known_secrets(&env.state.paths.secret_file, &env.state.paths.runtime_root);
    match req.send().await {
        Ok(resp) => {
            let status = resp.status();
            let code = status.as_u16();
            let elapsed = start.elapsed().as_millis() as u64;
            let content_type = resp
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .and_then(|ct| ct.split(';').next())
                .map(str::trim)
                .unwrap_or("")
                .to_string();
            if status.is_success()
                && headers_only
                && !content_type.is_empty()
                && !content_type.eq_ignore_ascii_case("text/event-stream")
            {
                let msg = format!(
                    "HTTP {code}: unexpected-content-type: {}",
                    trim_single_line(&redact_with_known_secrets(&content_type, &known_secrets), 120)
                );
                return ServiceStatus::new(id, label, url, false, msg, Some(code), elapsed);
            }
            let body = if status.is_success() && headers_only {
                "SSE endpoint ready".to_string()
            } else if status.is_success() && !include_success_body {
                "endpoint ready".to_string()
            } else {
                let text = resp.text().await.unwrap_or_default();
                redact_with_known_secrets(&text, &known_secrets)
            };
            let msg = format!("HTTP {code}: {}", trim_single_line(&body, 300));
            ServiceStatus::new(id, label, url, status.is_success(), msg, Some(code), elapsed)
        }
        Err(err) if err.is_timeout() => ServiceStatus::new(
            id,
            label,
            url,
            false,
            format!("Timed out while checking {url}."),
            None,
            start.elapsed().as_millis() as u64,
        ),
        Err(err) => ServiceStatus::new(
            id,
            label,
            url,
            false,
            redact_with_known_secrets(&err.to_string(), &known_secrets),
            None,
            start.elapsed().as_millis() as u64,
        ),
    }
}

fn self_test(env: &ServiceEnv) -> anyhow::Result<Value> {
    let paths = &env.state.paths;
    fs::create_dir_all(&paths.data_root)?;
    fs::create_dir_all(&paths.cache_dir)?;
    fs::create_dir_all(&paths.logs_dir)?;
    append_module_log(&paths.logs_dir, "self-test completed")?;

    let services = [
        json!({
            "id": "planner",
            "label": "Agent Planner",
            "baseUrl": redact_sensitive(&env.endpoints.planner_base_url),
            "healthPath": "/health"
        }),
        json!({
            "id": "tool",
            "label": "Tool Server",
            "baseUrl": redact_sensitive(&env.endpoints.tool_base_url),
            "healthPath": "/config"
        }),
        json!({
            "id": "mcp",
            "label": "MCP Server",
            "baseUrl": redact_sensitive(&env.endpoints.mcp_base_url),
            "healthPath": "/sse"
        }),
    ];

    Ok(json!({
        "moduleId": MODULE_ID,
        "settingsSchema": "available",
        "dataDirectory": redact_path(&paths.data_root.to_string_lossy()),
        "cacheDirectory": redact_path(&paths.cache_dir.to_string_lossy()),
        "logDirectory": redact_path(&paths.logs_dir.to_string_lossy()),
        "redaction": redact_sensitive("token=abc123 secret=hidden password=hunter2"),
        "services": services,
    }))
}

fn append_module_log(logs_dir: &Path, message: &str) -> anyhow::Result<()> {
    fs::create_dir_all(logs_dir)?;
    let log_path = logs_dir.join("doubao-agent.log");
    if let Ok(meta) = fs::metadata(&log_path)
        && meta.len() >= MAX_LOG_BYTES
    {
        let backup = logs_dir.join("doubao-agent.log.1");
        let _ = fs::rename(&log_path, backup);
    }
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)?;
    writeln!(file, "{} {}", chrono::Utc::now().to_rfc3339(), message)?;
    Ok(())
}

fn read_log_files(logs_dir: &Path) -> Vec<LogFileInfo> {
    let Ok(entries) = fs::read_dir(logs_dir) else {
        return Vec::new();
    };
    let mut files: Vec<(std::time::SystemTime, LogFileInfo)> = entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            if !path.is_file() || path.extension().and_then(|e| e.to_str()) != Some("log") {
                return None;
            }
            let meta = entry.metadata().ok()?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let modified = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
            let dt: chrono::DateTime<chrono::Local> = modified.into();
            let dt_utc: chrono::DateTime<chrono::Utc> = modified.into();
            let updated_at = dt.format("%m-%d %H:%M").to_string();
            Some((
                modified,
                LogFileInfo::with_utc(name, meta.len(), updated_at, dt_utc.to_rfc3339()),
            ))
        })
        .collect();
    files.sort_by(|a, b| b.0.cmp(&a.0));
    files.into_iter().take(6).map(|(_, info)| info).collect()
}

fn logs_summary(env: &ServiceEnv) -> anyhow::Result<Value> {
    let logs_dir = &env.state.paths.logs_dir;
    let files = read_log_files(logs_dir);
    Ok(json!({
        "moduleId": MODULE_ID,
        "logDirectory": redact_path(&logs_dir.to_string_lossy()),
        "fileCount": files.len(),
        "files": files,
    }))
}

fn logs_tail(env: &ServiceEnv, args: &Map<String, Value>) -> anyhow::Result<Value> {
    let max_lines = args
        .get("lines")
        .and_then(Value::as_u64)
        .unwrap_or(100)
        .clamp(1, 500) as usize;
    let logs_dir = &env.state.paths.logs_dir;
    let file_name = if let Some(name) = args.get("file").and_then(Value::as_str) {
        let trimmed = name.trim();
        if trimmed.is_empty()
            || trimmed.contains('/')
            || trimmed.contains('\\')
            || trimmed.contains("..")
            || Path::new(trimmed).extension().and_then(|e| e.to_str()) != Some("log")
        {
            anyhow::bail!("无效的日志文件名 '{trimmed}'。");
        }
        trimmed.to_string()
    } else {
        read_log_files(logs_dir)
            .into_iter()
            .next()
            .map(|f| f.name)
            .unwrap_or_else(|| "doubao-agent.log".to_string())
    };

    let target = logs_dir.join(&file_name);
    if !target.is_file() {
        return Ok(json!({
            "moduleId": MODULE_ID,
            "file": file_name,
            "lines": [],
            "content": "",
        }));
    }
    let canon_logs = fs::canonicalize(logs_dir)?;
    let canon_target = fs::canonicalize(&target)?;
    if !canon_target.starts_with(&canon_logs) {
        anyhow::bail!("无效的日志文件名 '{file_name}'。");
    }
    let known_secrets =
        collect_known_secrets(&env.state.paths.secret_file, &env.state.paths.runtime_root);
    let raw = fs::read_to_string(&canon_target)?;
    let all_lines: Vec<&str> = raw.lines().collect();
    let start = all_lines.len().saturating_sub(max_lines);
    let tail_lines: Vec<String> = all_lines[start..]
        .iter()
        .map(|line| redact_with_known_secrets(line, &known_secrets))
        .collect();
    let content = tail_lines.join("\n");
    Ok(json!({
        "moduleId": MODULE_ID,
        "file": file_name,
        "lines": tail_lines,
        "content": content,
    }))
}

async fn refresh(env: &ServiceEnv) -> anyhow::Result<Value> {
    let security_fut = inspect_runtime(env);
    let tool_url = format!("{}/config", env.endpoints.tool_base_url.trim_end_matches('/'));
    let planner_url = format!("{}/health", env.endpoints.planner_base_url.trim_end_matches('/'));
    let models_url = format!("{}/models", env.endpoints.planner_base_url.trim_end_matches('/'));
    let overlay_url = tool_action_uri(&env.endpoints.tool_base_url, "OverlayStatus", &[]);

    let (security, tool_probe, planner_probe, models_probe, mcp_probe, overlay_probe) = tokio::join!(
        security_fut,
        probe_json(env, &tool_url),
        probe_json(env, &planner_url),
        probe_json(env, &models_url),
        probe_tcp_status(&env.endpoints.mcp_host, env.endpoints.mcp_port),
        probe_json(env, &overlay_url)
    );

    let services = vec![
        to_service("planner", "Agent Planner", &env.endpoints.planner_base_url, &planner_probe),
        to_service("tool", "Tool Server", &env.endpoints.tool_base_url, &tool_probe),
        to_service("mcp", "MCP Server", CANONICAL_MCP_SSE_URL, &mcp_probe),
    ];
    let models = merge_models(&parse_models(&models_probe.body));
    let overlay = parse_overlay(&overlay_probe.body);
    let now = chrono::Utc::now().to_rfc3339();

    {
        let mut inner = env.state.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.security = security;
        inner.services = services;
        inner.models = models;
        inner.overlay = overlay;
        inner.checked_at = Some(now);
        inner.snapshot_revision += 1;
    }

    Ok(build_ui_snapshot(env, false))
}

async fn runtime_start(env: &ServiceEnv, cancel: &CancellationToken) -> OperationResult {
    let layout = inspect_runtime_layout(&env.state.paths);
    if !layout.runtime_installed {
        let message = if !layout.python_path_valid && !layout.python_path_detail.is_empty() {
            layout.python_path_detail
        } else {
            "本地运行环境尚未就绪，请点击“重新检查”确认随附运行组件与 Python 路径后重试。"
                .to_string()
        };
        return OperationResult::err(message, "runtime-missing");
    }

    let _ = refresh(env).await;
    if all_services_online(env) {
        return OperationResult::ok("豆包 Computer Use 已在运行。", "already-running");
    }

    let mut drop_guard = CancelOnDrop::new(cancel);
    let started = {
        let _gate = env.state.runtime_gate.lock().await;
        let controller = Arc::clone(&env.controller);
        let paths = env.state.paths.clone();
        let child_cancel = drop_guard.token();
        tokio::task::spawn_blocking(move || controller.start(&paths, &child_cancel))
            .await
            .unwrap_or_else(|err| OperationResult::err("启动运行时任务失败。", err.to_string()))
    };
    drop_guard.disarm();
    if !started.success {
        return started;
    }
    env.state.wake.notify_one();

    let deadline = Instant::now() + Duration::from_secs(START_READY_TIMEOUT_SECS);
    while Instant::now() < deadline {
        if cancel.is_cancelled() {
            return OperationResult::err("启动已取消。", "canceled");
        }
        let _ = refresh(env).await;
        if all_services_online(env) {
            return OperationResult::ok("豆包 Computer Use 已启动。", started.technical_details);
        }
        tokio::select! {
            _ = cancel.cancelled() => return OperationResult::err("启动已取消。", "canceled"),
            _ = tokio::time::sleep(Duration::from_millis(500)) => {}
        }
    }
    OperationResult::err(
        "服务启动超时，请查看运行时详情与日志。",
        started.technical_details,
    )
}

async fn runtime_stop(env: &ServiceEnv, cancel: &CancellationToken) -> OperationResult {
    let mut drop_guard = CancelOnDrop::new(cancel);
    let stopped = {
        let _gate = env.state.runtime_gate.lock().await;
        let controller = Arc::clone(&env.controller);
        let paths = env.state.paths.clone();
        let child_cancel = drop_guard.token();
        tokio::task::spawn_blocking(move || controller.stop(&paths, &child_cancel))
            .await
            .unwrap_or_else(|err| OperationResult::err("停止运行时任务失败。", err.to_string()))
    };
    drop_guard.disarm();
    if !stopped.success {
        return stopped;
    }
    env.state.wake.notify_one();

    let deadline = Instant::now() + Duration::from_secs(STOP_READY_TIMEOUT_SECS);
    loop {
        if cancel.is_cancelled() {
            return OperationResult::err("停止已取消。", "canceled");
        }
        let _ = refresh(env).await;
        if !any_service_online(env) {
            return stopped;
        }
        if Instant::now() >= deadline {
            let remaining = env
                .state
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .services
                .iter()
                .filter(|s| s.is_online)
                .map(|s| s.display_name.clone())
                .collect::<Vec<_>>()
                .join(", ");
            return OperationResult::err(
                "本地服务未完全停止，请查看进程与端口状态。",
                format!("仍在线: {remaining}; {}", stopped.technical_details),
            );
        }
        tokio::select! {
            _ = cancel.cancelled() => return OperationResult::err("停止已取消。", "canceled"),
            _ = tokio::time::sleep(Duration::from_millis(250)) => {}
        }
    }
}

fn all_services_online(env: &ServiceEnv) -> bool {
    let inner = env.state.inner.lock().unwrap_or_else(|e| e.into_inner());
    inner.security.is_safe && !inner.services.is_empty() && inner.services.iter().all(|s| s.is_online)
}

fn any_service_online(env: &ServiceEnv) -> bool {
    env.state
        .inner
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .services
        .iter()
        .any(|s| s.is_online)
}

struct TaskGuard {
    state: Arc<RootState>,
    cancel: CancellationToken,
    timer: Instant,
    task_id: u64,
    finished: bool,
}

impl TaskGuard {
    fn finish(
        mut self,
        report_status: &str,
        kind: &str,
        title: &str,
        detail: &str,
        is_error: bool,
    ) {
        self.finished = true;
        let mut inner = self.state.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.active_task_id == Some(self.task_id) {
            inner.task_duration_secs = self.timer.elapsed().as_secs();
            inner.task_running = false;
            inner.active_task_id = None;
            inner.task_cancel = None;
            inner.last_task_status = report_status.to_string();
        }
        inner.push_trace(message_event(kind, title, detail, is_error));
    }
}

impl Drop for TaskGuard {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        self.cancel.cancel();
        let mut inner = self.state.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.active_task_id == Some(self.task_id) {
            inner.task_duration_secs = self.timer.elapsed().as_secs();
            inner.task_running = false;
            inner.active_task_id = None;
            inner.task_cancel = None;
            inner.last_task_status = "Stopped".to_string();
            inner.push_trace(message_event(
                "stream_stopped",
                "任务已因连接断开取消",
                "调用方连接已断开，已触发取消策略。请确认桌面上的任务状态。",
                false,
            ));
        }
    }
}

async fn task_run(
    env: &ServiceEnv,
    args: &Map<String, Value>,
    disconnect_cancel: &CancellationToken,
) -> OperationResult {
    if !parse_user_approval(args) {
        return explicit_approval_error("执行电脑操作任务");
    }

    let security = inspect_runtime(env).await;
    if !security.is_safe {
        return OperationResult::err(
            format!("无法读取豆包服务端口状态：{}", security.detail),
            "security-unverified",
        );
    }

    let (default_instruction, default_model, default_system_prompt, auto_start_enabled) = {
        let inner = env.state.inner.lock().unwrap_or_else(|e| e.into_inner());
        (
            inner.session.instruction.clone(),
            inner.session.selected_model_name.clone(),
            inner.session.system_prompt.clone(),
            inner.session.auto_start_enabled,
        )
    };

    let instruction = args
        .get("instruction")
        .and_then(Value::as_str)
        .unwrap_or(&default_instruction)
        .trim()
        .to_string();
    let instruction_len = instruction.chars().count();
    if instruction_len == 0 || instruction_len > MAX_INSTRUCTION_CHARS {
        return OperationResult::err(
            "任务描述需要包含 1 到 10000 个字符。",
            "invalid-instruction",
        );
    }

    let model_name = args
        .get("modelName")
        .or_else(|| args.get("model_name"))
        .and_then(Value::as_str)
        .unwrap_or(&default_model)
        .trim()
        .to_string();
    if model_name.is_empty() || model_name.chars().count() > MAX_MODEL_NAME_CHARS {
        return OperationResult::err("请选择可用模型。", "invalid-model");
    }

    let system_prompt = args
        .get("systemPrompt")
        .or_else(|| args.get("system_prompt"))
        .and_then(Value::as_str)
        .unwrap_or(&default_system_prompt)
        .to_string();
    if system_prompt.chars().count() > MAX_SYSTEM_PROMPT_CHARS {
        return OperationResult::err(
            "系统提示词不能超过 20000 个字符。",
            "invalid-system-prompt",
        );
    }

    // Legacy parity: when the user has explicitly opted into auto-start AND approved this task,
    // ensure owned runtime services are ready before posting /run/task.
    if auto_start_enabled {
        let _ = refresh(env).await;
        if !all_services_online(env) {
            if any_service_online(env) {
                let has_owned = env
                    .state
                    .inner
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .security
                    .has_owned_processes;
                if !has_owned {
                    return OperationResult::err(
                        "部分服务已在线但由外部进程托管，无法自动重启。",
                        "external-runtime-not-restarted",
                    );
                }
                let stopped = runtime_stop(env, disconnect_cancel).await;
                if !stopped.success {
                    return stopped;
                }
                if disconnect_cancel.is_cancelled() {
                    return OperationResult::err("任务已取消。", "canceled");
                }
            }
            let started = runtime_start(env, disconnect_cancel).await;
            if !started.success {
                return started;
            }
        }
    }

    let request = TaskRequest {
        instruction: instruction.clone(),
        model_name: model_name.clone(),
        system_prompt: system_prompt.clone(),
    };
    let cancel = disconnect_cancel.child_token();
    let started_at = chrono::Utc::now().to_rfc3339();
    let timer = Instant::now();

    let task_id = {
        let mut inner = env.state.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.task_running {
            return OperationResult::err("已有任务正在运行，请先停止当前任务。", "task-busy");
        }
        let id = inner.next_task_id;
        inner.next_task_id = inner.next_task_id.saturating_add(1);
        inner.clear_trace();
        inner
            .run_report
            .reset(Some(request.clone()), Some(started_at));
        inner.task_running = true;
        inner.active_task_id = Some(id);
        inner.last_task_status = "Running".to_string();
        inner.task_cancel = Some(cancel.clone());
        inner.push_trace(message_event("request", "已提交任务", &instruction, false));
        id
    };
    let guard = TaskGuard {
        state: Arc::clone(&env.state),
        cancel: cancel.clone(),
        timer,
        task_id,
        finished: false,
    };

    let known_secrets =
        collect_known_secrets(&env.state.paths.secret_file, &env.state.paths.runtime_root);
    let run_url = format!("{}/run/task", env.endpoints.planner_base_url.trim_end_matches('/'));
    let response_res = tokio::select! {
        _ = cancel.cancelled() => {
            guard.finish(
                "Stopped",
                "stream_stopped",
                "任务已停止",
                "已停止接收任务事件。请确认桌面上的任务状态。",
                false,
            );
            return OperationResult::ok("任务已停止", "canceled");
        }
        res = env.http
            .post(&run_url)
            .header(reqwest::header::ACCEPT, "text/event-stream")
            .json(&json!({
                "user_prompt": instruction,
                "model_name": model_name,
                "system_prompt": system_prompt,
            }))
            .send() => res
    };

    let mut response = match response_res {
        Ok(resp) => resp,
        Err(err) => {
            let msg = format!(
                "无法连接到运行时服务：{}",
                redact_with_known_secrets(&err.to_string(), &known_secrets)
            );
            guard.finish("Error", "error", "任务执行失败", &msg, true);
            return OperationResult::err(msg, "planner-request-failed");
        }
    };

    if !response.status().is_success() {
        let code = response.status().as_u16();
        let msg = format!("Planner 拒绝了任务请求（HTTP {code}）。");
        guard.finish("Error", "error", "任务执行失败", &msg, true);
        return OperationResult::err(msg, format!("planner-http-{code}"));
    }

    let is_sse = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|ct| {
            ct.split(';')
                .next()
                .map(str::trim)
                .is_some_and(|media| media.eq_ignore_ascii_case("text/event-stream"))
        })
        .unwrap_or(false);
    if !is_sse {
        let msg = "Planner 未返回受支持的事件流响应。";
        guard.finish("Error", "error", "任务执行失败", msg, true);
        return OperationResult::err(msg, "unexpected-content-type");
    }

    let idle_limit = Duration::from_secs(TASK_IDLE_TIMEOUT_SECS);
    let stream_res = read_sse_stream(&mut response, &cancel, idle_limit, |mut event| {
        if !known_secrets.is_empty() {
            event.title = redact_with_known_secrets(&event.title, &known_secrets);
            event.detail = redact_with_known_secrets(&event.detail, &known_secrets);
            event.action = redact_with_known_secrets(&event.action, &known_secrets);
            event.raw_json = redact_with_known_secrets(&event.raw_json, &known_secrets);
        }
        let mut inner = env.state.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.task_duration_secs = timer.elapsed().as_secs();
        inner.push_trace(event);
    })
    .await;

    match stream_res {
        Ok(StreamOutcome::Completed) => {
            guard.finish(
                "Complete",
                "stream_closed",
                "任务流已完成",
                "Planner 已关闭本次任务事件流。",
                false,
            );
            OperationResult::ok("任务流已完成", "stream-closed")
        }
        Ok(StreamOutcome::Canceled) => {
            guard.finish(
                "Stopped",
                "stream_stopped",
                "任务已停止",
                "已停止接收任务事件。请确认桌面上的任务状态。",
                false,
            );
            OperationResult::ok("任务已停止", "canceled")
        }
        Err(err) => {
            let safe_err = redact_with_known_secrets(&err, &known_secrets);
            let msg = format!("任务失败：{safe_err}");
            guard.finish("Error", "error", "任务执行失败", &msg, true);
            OperationResult::err(msg, "stream-error")
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum StreamOutcome {
    Completed,
    Canceled,
}

const MAX_SSE_LINE_BYTES: usize = crate::constants::MAX_SCREENSHOT_ENCODED_CHARS + 1024 * 1024;

/// Reads an SSE byte stream with an idle-progress deadline. SSE comment lines (`: ping`)
/// do NOT extend the progress deadline; `data: [DONE]` finishes immediately even when bytes follow.
pub async fn read_sse_stream<F>(
    response: &mut reqwest::Response,
    cancel: &CancellationToken,
    idle_limit: Duration,
    mut on_event: F,
) -> Result<StreamOutcome, String>
where
    F: FnMut(TaskEvent),
{
    let mut line_buf = Vec::<u8>::new();
    let mut data_lines = Vec::<String>::new();
    let mut data_bytes: usize = 0;
    let mut deadline = tokio::time::Instant::now() + idle_limit;

    loop {
        let next = tokio::select! {
            _ = cancel.cancelled() => return Ok(StreamOutcome::Canceled),
            _ = tokio::time::sleep_until(deadline) => {
                return Err("Planner 超过两分钟没有响应。".to_string());
            }
            chunk = response.chunk() => chunk,
        };
        let chunk = match next {
            Ok(Some(bytes)) => bytes,
            Ok(None) => break,
            Err(err) => return Err(redact_sensitive(&err.to_string())),
        };

        for &byte in chunk.iter() {
            if byte == b'\n' {
                if line_buf.ends_with(b"\r") {
                    line_buf.pop();
                }
                let line = String::from_utf8_lossy(&line_buf).into_owned();
                line_buf.clear();
                let was_empty = data_lines.is_empty();
                let prev_len = data_lines.len();
                let (done, emitted) =
                    process_sse_line_with_flag(&line, &mut data_lines, &mut on_event);
                if data_lines.len() > prev_len {
                    data_bytes = data_bytes.saturating_add(data_lines.last().map_or(0, String::len));
                    if data_bytes > MAX_SSE_LINE_BYTES {
                        return Err("SSE 事件数据超过大小上限。".to_string());
                    }
                } else if !was_empty && data_lines.is_empty() {
                    data_bytes = 0;
                }
                if done {
                    return Ok(StreamOutcome::Completed);
                }
                if emitted {
                    deadline = tokio::time::Instant::now() + idle_limit;
                }
            } else {
                if line_buf.len() >= MAX_SSE_LINE_BYTES {
                    return Err("SSE 单行数据超过大小上限。".to_string());
                }
                line_buf.push(byte);
            }
        }
    }

    if !line_buf.is_empty() {
        if line_buf.ends_with(b"\r") {
            line_buf.pop();
        }
        let line = String::from_utf8_lossy(&line_buf).into_owned();
        if process_sse_line_with_flag(&line, &mut data_lines, &mut on_event).0 {
            return Ok(StreamOutcome::Completed);
        }
    }
    if !data_lines.is_empty() {
        let payload = data_lines.join("\n");
        if payload != "[DONE]" {
            on_event(parse_task_event(&payload));
        }
    }
    Ok(StreamOutcome::Completed)
}

/// Processes a single SSE line; returns `true` when `data: [DONE]` terminates the stream.
/// Returns emitted events separately via `on_event`.
pub fn process_sse_line_with_flag<F>(
    line: &str,
    data_lines: &mut Vec<String>,
    on_event: &mut F,
) -> (bool, bool)
where
    F: FnMut(TaskEvent),
{
    if line.is_empty() {
        if data_lines.is_empty() {
            return (false, false);
        }
        let payload = data_lines.join("\n");
        data_lines.clear();
        if payload == "[DONE]" {
            return (true, true);
        }
        on_event(parse_task_event(&payload));
        return (false, true);
    }

    if line
        .get(..5)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("data:"))
    {
        let content = line[5..].trim_start();
        data_lines.push(content.to_string());
    }
    (false, false)
}

/// Parses a single SSE JSON payload into a bounded, sanitized `TaskEvent`.
pub fn parse_task_event(payload: &str) -> TaskEvent {
    let now = chrono::Utc::now().to_rfc3339();
    let Ok(root) = serde_json::from_str::<Value>(payload) else {
        let safe = redact_potential_image_payload(payload);
        return TaskEvent {
            received_at: now,
            kind: "message".to_string(),
            title: "运行消息".to_string(),
            detail: limit_text(&safe, MAX_TRACE_DETAIL_CHARS),
            action: String::new(),
            screenshot_data_url: String::new(),
            is_error: false,
            raw_json: limit_text(&safe, crate::constants::MAX_TRACE_RAW_CHARS),
        };
    };

    let action = read_text(&root, &["action", "Action"]);
    let has_error = has_error_value(&root);
    let kind = read_text(&root, &["event", "status"]).unwrap_or_else(|| {
        if has_error {
            "error".to_string()
        } else if action.is_none() {
            "message".to_string()
        } else {
            "action".to_string()
        }
    });
    let title = action
        .clone()
        .unwrap_or_else(|| event_title(&kind).to_string());
    let detail = limit_text(&build_event_detail(&root), MAX_TRACE_DETAIL_CHARS);
    let screenshot = read_string(
        &root,
        &[
            "screenshot",
            "Screenshot",
            "image",
            "Image",
            "image_base64",
            "ImageBase64",
        ],
    );
    let is_error = has_error
        || kind.eq_ignore_ascii_case("error")
        || kind.eq_ignore_ascii_case("failed")
        || kind.eq_ignore_ascii_case("timeout");
    let raw_json = sanitize_event_json(&root, screenshot.as_deref());

    TaskEvent {
        received_at: now,
        kind: limit_text(&kind, 256),
        title: limit_text(&title, 2048),
        detail,
        action: limit_text(action.as_deref().unwrap_or(""), 2048),
        screenshot_data_url: normalize_screenshot(screenshot.as_deref()),
        is_error,
        raw_json,
    }
}

fn event_title(kind: &str) -> &'static str {
    match kind.to_ascii_lowercase().as_str() {
        "screenshot" => "已观察屏幕",
        "started" | "start" => "任务已开始",
        "agent_step" => "代理执行步骤",
        "agent_step_retry" => "模型动作重试",
        "tool_result" => "工具执行结果",
        "finished" | "complete" | "completed" => "任务已完成",
        "error" | "failed" => "执行失败",
        _ => "运行消息",
    }
}

fn has_error_value(root: &Value) -> bool {
    match root.get("error") {
        None | Some(Value::Null) => false,
        Some(Value::String(s)) => !s.trim().is_empty(),
        Some(_) => true,
    }
}

fn read_string(root: &Value, names: &[&str]) -> Option<String> {
    for name in names {
        if let Some(Value::String(s)) = root.get(*name) {
            return Some(s.clone());
        }
    }
    None
}

fn read_text(root: &Value, names: &[&str]) -> Option<String> {
    for name in names {
        match root.get(*name) {
            None | Some(Value::Null) => continue,
            Some(Value::String(s)) => return Some(s.clone()),
            Some(other) => return Some(other.to_string()),
        }
    }
    None
}

fn build_event_detail(root: &Value) -> String {
    let mut lines = Vec::new();
    let specs: &[(&str, &[&str])] = &[
        ("", &["parsed_summary", "summary"]),
        ("", &["message"]),
        ("错误", &["error"]),
        ("警告", &["warning"]),
        ("坐标转换错误", &["conversion_error"]),
        ("模型响应", &["model_response"]),
        ("解析动作", &["parsed_action"]),
        ("工具", &["tool_name"]),
        ("工具参数", &["tool_arguments"]),
        ("坐标转换", &["coordinate_transform"]),
        ("屏幕标记", &["overlay_result"]),
        ("工具结果", &["tool_result"]),
    ];
    for &(label, keys) in specs {
        if let Some(val) = read_text(root, keys)
            && !val.trim().is_empty()
        {
            if label.is_empty() {
                lines.push(val);
            } else {
                lines.push(format!("{label}: {val}"));
            }
        }
    }
    lines.join("\n")
}

fn message_event(kind: &str, title: &str, detail: &str, is_error: bool) -> TaskEvent {
    let raw = serde_json::to_string_pretty(&json!({
        "event_name": kind,
        "message": detail,
    }))
    .unwrap_or_else(|_| "{}".to_string());
    TaskEvent {
        received_at: chrono::Utc::now().to_rfc3339(),
        kind: kind.to_string(),
        title: title.to_string(),
        detail: detail.to_string(),
        action: String::new(),
        screenshot_data_url: String::new(),
        is_error,
        raw_json: raw,
    }
}

fn report_get(env: &ServiceEnv) -> Value {
    let inner = env.state.inner.lock().unwrap_or_else(|e| e.into_inner());
    let status = if inner.task_running {
        "Running"
    } else if inner.last_task_status.is_empty() {
        "Ready"
    } else {
        inner.last_task_status.as_str()
    };
    let duration = format!("{} 秒", inner.task_duration_secs);
    json!({
        "text": inner.run_report.create_text(status, &duration),
        "eventCount": inner.run_report.event_count,
        "truncated": inner.run_report.is_truncated,
        "status": status,
    })
}

async fn overlay_action(env: &ServiceEnv, args: &Map<String, Value>) -> OperationResult {
    let command = args
        .get("command")
        .and_then(Value::as_str)
        .unwrap_or("status")
        .trim();
    let action = match command {
        "show" => "ShowOverlay",
        "hide" => "HideOverlay",
        "self-test" => "OverlaySelfTest",
        "status" => "OverlayStatus",
        _ => {
            return OperationResult::err("不支持的 Overlay 操作。", format!("unknown: {command}"));
        }
    };

    if action != "OverlayStatus" {
        if !parse_user_approval(args) {
            return explicit_approval_error("桌面定位标记操作");
        }
        let security = inspect_runtime(env).await;
        if !security.is_safe {
            return OperationResult::err(
                "无法读取豆包服务端口状态，已阻止桌面操作。",
                security.detail,
            );
        }
    }

    let (sess_x, sess_y, sess_dur, sess_rad) = {
        let inner = env.state.inner.lock().unwrap_or_else(|e| e.into_inner());
        (
            inner.session.overlay_x,
            inner.session.overlay_y,
            inner.session.overlay_duration_ms,
            inner.session.overlay_radius,
        )
    };
    let x = args
        .get("x")
        .and_then(Value::as_i64)
        .map(|v| v as i32)
        .unwrap_or(sess_x)
        .max(0);
    let y = args
        .get("y")
        .and_then(Value::as_i64)
        .map(|v| v as i32)
        .unwrap_or(sess_y)
        .max(0);
    let duration_ms = args
        .get("durationMs")
        .and_then(Value::as_i64)
        .map(|v| v as i32)
        .unwrap_or(sess_dur)
        .clamp(MIN_OVERLAY_DURATION_MS, MAX_OVERLAY_DURATION_MS);
    let radius = args
        .get("radius")
        .and_then(Value::as_i64)
        .map(|v| v as i32)
        .unwrap_or(sess_rad)
        .clamp(MIN_OVERLAY_RADIUS, MAX_OVERLAY_RADIUS);

    let params: Vec<(&str, String)> = if action == "ShowOverlay" {
        vec![
            ("PositionX", x.to_string()),
            ("PositionY", y.to_string()),
            ("Label", "Doubao".to_string()),
            ("DurationMs", duration_ms.to_string()),
            ("Radius", radius.to_string()),
        ]
    } else {
        Vec::new()
    };
    let uri = tool_action_uri(&env.endpoints.tool_base_url, action, &params);
    let probe = probe_json(env, &uri).await;
    let success_msg = match command {
        "show" => "已显示桌面定位标记。",
        "hide" => "桌面定位标记已隐藏。",
        "self-test" => "桌面定位标记自检已完成。",
        _ => "桌面定位标记状态已刷新。",
    };

    let known_secrets =
        collect_known_secrets(&env.state.paths.secret_file, &env.state.paths.runtime_root);
    let safe_body = redact_with_known_secrets(&probe.body, &known_secrets);
    let result = if probe.ok {
        match tool_action_succeeded(action, &probe.body) {
            Ok(()) => OperationResult::ok(success_msg, safe_body.clone()),
            Err(detail) => OperationResult::err(
                "Tool Server 当前无法执行该操作。",
                redact_with_known_secrets(&detail, &known_secrets),
            ),
        }
    } else {
        let detail = if let Some(code) = probe.status_code {
            let reason = trim_single_line(&safe_body, 180);
            if reason.is_empty() {
                format!("Tool Server 返回 HTTP {code}。")
            } else {
                format!("Tool Server 返回 HTTP {code}：{reason}")
            }
        } else {
            redact_with_known_secrets(&probe.error, &known_secrets)
        };
        OperationResult::err("Tool Server 当前无法执行该操作。", detail)
    };

    {
        let mut inner = env.state.inner.lock().unwrap_or_else(|e| e.into_inner());
        if probe.ok && (action == "OverlayStatus" || result.success) {
            let parsed = parse_overlay(&safe_body);
            if action != "OverlayStatus"
                && parsed.exclusion_method.is_empty()
                && !inner.overlay.exclusion_method.is_empty()
            {
                inner.overlay.is_running = parsed.is_running;
                inner.overlay.is_visible = parsed.is_visible;
                inner.overlay.is_ready = parsed.is_ready;
                inner.overlay.raw_json = parsed.raw_json;
            } else {
                inner.overlay = parsed;
            }
        }
        inner.last_operation_diagnostic = result.technical_details.clone();
        let title = match command {
            "show" => "显示屏幕标记",
            "hide" => "隐藏屏幕标记",
            "self-test" => "屏幕标记自检",
            _ => "屏幕标记操作",
        };
        let raw = serde_json::to_string_pretty(&json!({
            "event": "overlay",
            "command": command,
            "ok": result.success,
            "data": result.technical_details,
        }))
        .unwrap_or_else(|_| "{}".to_string());
        inner.push_trace(TaskEvent {
            received_at: chrono::Utc::now().to_rfc3339(),
            kind: "overlay".to_string(),
            title: title.to_string(),
            detail: result.message.clone(),
            action: String::new(),
            screenshot_data_url: String::new(),
            is_error: !result.success,
            raw_json: raw,
        });
    }

    result
}

pub fn tool_action_succeeded(action: &str, body: &str) -> Result<(), String> {
    let root: Value = serde_json::from_str(body)
        .map_err(|_| "Tool Server 返回的数据格式无效，请检查服务版本。".to_string())?;
    let result = obj_field_ci(&root, "Result")
        .or_else(|| obj_field_ci(&root, "result"))
        .unwrap_or(&root);

    let err_node = field_ci(result, "error").or_else(|| field_ci(&root, "error"));
    if value_has_content(err_node) {
        let msg = err_node
            .map(|v| match v {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            })
            .unwrap_or_else(|| "unknown".to_string());
        return Err(format!("Tool Server 报告操作失败：{msg}"));
    }

    let ok = bool_field_ci(result, "ok").or_else(|| bool_field_ci(&root, "ok"));
    if ok == Some(false) {
        return Err("Tool Server 报告 ok=false。".to_string());
    }

    let running = bool_field_ci(result, "running");
    let ready = bool_field_ci(result, "ready");
    let visible = bool_field_ci(result, "visible");
    let valid = match action {
        "ShowOverlay" => running == Some(true) && ready == Some(true) && visible == Some(true),
        "OverlaySelfTest" => running == Some(true) && ready == Some(true),
        "HideOverlay" => running == Some(true) && ready == Some(true) && visible == Some(false),
        "OverlayStatus" => running.is_some() && ready.is_some(),
        _ => ok == Some(true),
    };
    if !valid {
        let fmt_opt = |v: Option<bool>| match v {
            Some(true) => "true",
            Some(false) => "false",
            None => "missing",
        };
        return Err(format!(
            "Tool Server 操作状态无效：running={}, ready={}, visible={}, ok={}。",
            fmt_opt(running),
            fmt_opt(ready),
            fmt_opt(visible),
            fmt_opt(ok)
        ));
    }
    Ok(())
}

fn session_save(env: &ServiceEnv, args: &Map<String, Value>) -> OperationResult {
    let mut session = {
        let inner = env.state.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.session.clone()
    };

    if let Some(v) = args.get("autoStartEnabled").and_then(Value::as_bool) {
        if v && !session.auto_start_enabled && !parse_user_approval(args) {
            return explicit_approval_error("启用自动启动本地服务");
        }
        session.auto_start_enabled = v;
    }
    if let Some(v) = args.get("selectedModelName").and_then(Value::as_str) {
        session.selected_model_name = v.to_string();
    }
    if let Some(v) = args.get("instruction").and_then(Value::as_str) {
        session.instruction = v.to_string();
    }
    if let Some(v) = args.get("systemPrompt").and_then(Value::as_str) {
        session.system_prompt = v.to_string();
    }
    if let Some(v) = args.get("showSystemPrompt").and_then(Value::as_bool) {
        session.show_system_prompt = v;
    }
    if let Some(v) = args.get("overlayX").and_then(Value::as_i64) {
        session.overlay_x = v as i32;
    }
    if let Some(v) = args.get("overlayY").and_then(Value::as_i64) {
        session.overlay_y = v as i32;
    }
    if let Some(v) = args.get("overlayDurationMs").and_then(Value::as_i64) {
        session.overlay_duration_ms = v as i32;
    }
    if let Some(v) = args.get("overlayRadius").and_then(Value::as_i64) {
        session.overlay_radius = v as i32;
    }
    if let Some(v) = args.get("plannerApiBaseUrl").and_then(Value::as_str) {
        session.planner_api_base_url = v.to_string();
    }

    match persist_session(&env.state.paths, &mut session) {
        Ok(()) => {
            let mut inner = env.state.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.session = session;
            inner.snapshot_revision = inner.snapshot_revision.saturating_add(1);
            OperationResult::ok("豆包偏好已保存。", "preferences-persisted")
        }
        Err(err) => OperationResult::err("豆包偏好保存失败。", err.to_string()),
    }
}

async fn config_save(
    env: &ServiceEnv,
    args: &Map<String, Value>,
    disconnect_cancel: &CancellationToken,
) -> OperationResult {
    let restart_if_owned = args
        .get("restartIfOwned")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if restart_if_owned && !parse_user_approval(args) {
        return explicit_approval_error("保存配置并重启本地运行时");
    }

    let base_url_input = args
        .get("plannerApiBaseUrl")
        .and_then(Value::as_str)
        .map(ToString::to_string)
        .unwrap_or_else(|| {
            env.state
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .session
                .planner_api_base_url
                .clone()
        });
    let normalized_url = match normalize_planner_api_base_url(&base_url_input) {
        Ok(url) => url,
        Err(msg) => return OperationResult::err(msg, "planner-api-base-url-invalid"),
    };

    let secrets = SecretUpdate {
        ark_api_key: args
            .get("arkApiKey")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        auth_key: args
            .get("authKey")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        auth_api_key: args
            .get("authApiKey")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
    };
    if let Some(msg) = validate_secret_update(&secrets) {
        return OperationResult::err(msg, "secret-input-invalid");
    }
    if let Some(msg) = validate_effective_authentication(&env.state.paths.secret_file, &secrets) {
        return OperationResult::err(msg, "auth-keys-mismatch");
    }

    if let Err(err) = save_secrets_atomic(&env.state.paths.secret_file, &secrets) {
        return OperationResult::err("保存豆包配置失败。", err.to_string());
    }
    drop(secrets);

    let mut session = {
        let inner = env.state.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut copy = inner.session.clone();
        copy.planner_api_base_url = normalized_url;
        copy
    };
    if let Err(err) = persist_session(&env.state.paths, &mut session) {
        return OperationResult::err("保存豆包配置失败。", err.to_string());
    }
    {
        let mut inner = env.state.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.session = session;
        inner.snapshot_revision = inner.snapshot_revision.saturating_add(1);
    }

    if !restart_if_owned {
        return OperationResult::ok(
            "豆包配置已安全保存。",
            "secrets-updated; preferences-persisted; planner-override-updated",
        );
    }

    let security = inspect_runtime(env).await;
    let runtime_installed = runtime_files_available(&env.state.paths.runtime_root);
    if security.has_owned_processes {
        let stop_res = runtime_stop(env, disconnect_cancel).await;
        if !stop_res.success {
            stop_res
        } else if disconnect_cancel.is_cancelled() {
            OperationResult::err("重启已取消。", "canceled")
        } else {
            runtime_start(env, disconnect_cancel).await
        }
    } else if !any_service_online(env) && runtime_installed {
        runtime_start(env, disconnect_cancel).await
    } else {
        OperationResult::err(
            "配置已保存，但当前服务由外部进程托管，尚未应用新配置。请停止外部服务后再从 MyPowerTools 启动。",
            "external-runtime-not-restarted",
        )
    }
}

async fn config_test(env: &ServiceEnv) -> OperationResult {
    if let Some(msg) =
        validate_effective_authentication(&env.state.paths.secret_file, &SecretUpdate::default())
    {
        return OperationResult::err(msg, "auth-keys-mismatch");
    }

    let known_secrets =
        collect_known_secrets(&env.state.paths.secret_file, &env.state.paths.runtime_root);

    let tool_url = format!("{}/config", env.endpoints.tool_base_url.trim_end_matches('/'));
    let tool = probe_json(env, &tool_url).await;
    if !tool.ok {
        return OperationResult::err(
            "Tool Server 连接或鉴权失败。",
            redact_with_known_secrets(&describe_probe_failure(&tool), &known_secrets),
        );
    }

    let planner_url = format!("{}/health", env.endpoints.planner_base_url.trim_end_matches('/'));
    let planner = probe_json(env, &planner_url).await;
    if !planner.ok {
        return OperationResult::err(
            "Planner 连接失败。",
            redact_with_known_secrets(&describe_probe_failure(&planner), &known_secrets),
        );
    }

    let mcp_url = format!("{}/sse", env.endpoints.mcp_base_url.trim_end_matches('/'));
    let mcp = probe_mcp_sse(env, &mcp_url).await;
    if !mcp.ok {
        return OperationResult::err(
            "MCP Server SSE 连接失败。",
            redact_with_known_secrets(&describe_probe_failure(&mcp), &known_secrets),
        );
    }

    let ark_key = read_env_value(&env.state.paths.secret_file, "ARK_API_KEY");
    if ark_key.is_empty() {
        return OperationResult::err(
            "Planner 已连接，ARK_API_KEY 尚未配置。",
            "ark-api-key-missing",
        );
    }

    let raw_base_url = env
        .state
        .inner
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .session
        .planner_api_base_url
        .clone();
    let base_url = match normalize_planner_api_base_url(&raw_base_url) {
        Ok(u) => u,
        Err(msg) => return OperationResult::err(msg, "planner-api-base-url-invalid"),
    };

    let models_url = format!("{base_url}/models");
    let res = env
        .http
        .get(&models_url)
        .timeout(Duration::from_secs(12))
        .bearer_auth(ark_key)
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .await;
    match res {
        Ok(resp) if resp.status().is_success() => OperationResult::ok(
            "Tool Server、Planner、MCP Server 与模型 API 均已连接。",
            "tool-auth-ok; planner-ok; mcp-sse-ok; model-api-ok",
        ),
        Ok(resp) => OperationResult::err(
            "Planner 已连接，模型密钥验证失败。",
            format!("model-api-http-{}", resp.status().as_u16()),
        ),
        Err(err) if err.is_timeout() => {
            OperationResult::err("Planner 已连接，模型 API 验证超时。", "model-api-timeout")
        }
        Err(err) => OperationResult::err(
            "Planner 已连接，模型 API 无法访问。",
            redact_with_known_secrets(&err.to_string(), &known_secrets),
        ),
    }
}

fn controller_status(env: &ServiceEnv) -> Value {
    let heartbeat = fs::read_to_string(&env.state.paths.heartbeat_file)
        .ok()
        .map(|s| s.trim().to_string());
    let inner = env.state.inner.lock().unwrap_or_else(|e| e.into_inner());
    json!({
        "unitId": CONTROLLER_UNIT_ID,
        "instanceToken": CONTROLLER_INSTANCE_TOKEN,
        "running": inner.controller_running,
        "endpoint": inner.controller_endpoint,
        "heartbeatFile": env.state.paths.heartbeat_file.to_string_lossy(),
        "heartbeat": heartbeat,
        "lastHeartbeatAt": inner.last_heartbeat_at,
        "restartAttempts": inner.restart_attempts,
        "restartExhausted": inner.restart_exhausted(),
        "lastError": inner.controller_last_error,
        "snapshot": inner.controller_snapshot,
    })
}

fn build_ui_snapshot(env: &ServiceEnv, _is_refreshing: bool) -> Value {
    let paths = &env.state.paths;
    let layout = inspect_runtime_layout(paths);
    let runtime_installed = layout.runtime_installed;
    let secrets = read_secret_configuration(&paths.secret_file);
    let logs = read_log_files(&paths.logs_dir);
    let configuration = ConfigurationState {
        tool_config_exists: paths.runtime_root.join("tool_server").join("config.toml").is_file(),
        planner_config_exists: paths.runtime_root.join("planner").join("config.toml").is_file(),
        secret_file_exists: paths.secret_file.is_file(),
        log_directory_exists: paths.logs_dir.is_dir(),
        secret_file_path: paths.secret_file.to_string_lossy().into_owned(),
        ark_api_key_configured: secrets.ark_api_key_configured,
        auth_key_configured: secrets.auth_key_configured,
        auth_api_key_configured: secrets.auth_api_key_configured,
        settings_file_path: paths.settings_file.to_string_lossy().into_owned(),
        planner_override_config_path: paths.planner_override_config.to_string_lossy().into_owned(),
    };

    let inner = env.state.inner.lock().unwrap_or_else(|e| e.into_inner());
    let runtime = build_runtime_state(&paths.secure_state_file, &inner.services, &inner.security);
    let online_count = inner.services.iter().filter(|s| s.is_online).count();
    let all_online = inner.security.is_safe
        && !inner.services.is_empty()
        && online_count == inner.services.len();
    let any_online = online_count > 0;
    let latest_screenshot = inner
        .trace
        .iter()
        .find(|ev| !ev.screenshot_data_url.is_empty())
        .map(|ev| ev.screenshot_data_url.clone())
        .unwrap_or_default();

    json!({
        "moduleId": MODULE_ID,
        "revision": inner.snapshot_revision,
        "runtimeRoot": paths.runtime_root.to_string_lossy(),
        "runtimeSource": paths.runtime_source(),
        "runtimeProtected": layout.runtime_protected,
        "bundledPythonHome": layout
            .bundled_python_home
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned()),
        "pythonExecutable": layout
            .python_executable
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default(),
        "pythonPathValid": layout.python_path_valid,
        "pythonPathMode": layout.python_path_mode,
        "pythonPathDetail": layout.python_path_detail,
        "runtimeInstalled": runtime_installed,
        "secretConfigured": secrets.ark_api_key_configured,
        "services": inner.services,
        "onlineServiceCount": online_count,
        "allServicesOnline": all_online,
        "anyServiceOnline": any_online,
        "models": inner.models,
        "overlay": inner.overlay,
        "logs": logs,
        "runtime": runtime,
        "configuration": configuration,
        "security": inner.security,
        "hasOwnedProcesses": inner.security.has_owned_processes,
        "restartExhausted": inner.restart_exhausted(),
        "checkedAt": inner.checked_at,
        "session": inner.session,
        "moduleSettings": inner.module_settings,
        "trace": inner.trace,
        "latestScreenshotDataUrl": latest_screenshot,
        "screenshotCount": inner.screenshot_count,
        "actionCount": inner.action_count,
        "groundingCount": inner.grounding_count,
        "taskDurationSecs": inner.task_duration_secs,
        "taskRunning": inner.task_running,
        "hasRunReport": inner.run_report.event_count > 0,
        "lastTaskStatus": inner.last_task_status,
        "lastOperationDiagnostic": inner.last_operation_diagnostic,
        "lastNotificationEvent": inner.last_notification_event,
        "controllerRunning": inner.controller_running,
        "controllerUnitId": CONTROLLER_UNIT_ID,
    })
}

fn build_runtime_state(
    secure_state_file: &Path,
    services: &[ServiceStatus],
    security: &RuntimeSecurityState,
) -> RuntimeState {
    let owned = security.verified_owned_processes();
    if owned.is_empty() {
        return RuntimeState {
            started_at: None,
            pid_file_exists: secure_state_file.is_file(),
            processes: Vec::new(),
        };
    }

    let mut processes: Vec<RuntimeProcess> = owned
        .iter()
        .map(|proc_state| {
            let endpoint_online = services
                .iter()
                .find(|s| s.id == proc_state.id)
                .map(|s| s.is_online)
                .unwrap_or(false);
            let display_name = match proc_state.id.as_str() {
                "planner" => "Agent Planner",
                "tool" => "Tool Server",
                "mcp" => "MCP Server",
                other => other,
            };
            RuntimeProcess {
                id: proc_state.id.clone(),
                display_name: display_name.to_string(),
                port: proc_state.port,
                process_id: Some(proc_state.process_id),
                process_is_running: true,
                endpoint_is_online: endpoint_online,
                state_text: if endpoint_online {
                    "正在监听"
                } else {
                    "进程存在，端口未就绪"
                }
                .to_string(),
            }
        })
        .collect();
    processes.sort_by(|a, b| a.id.cmp(&b.id));
    let started_at = owned
        .iter()
        .map(|p| p.started_at_utc.clone())
        .min();

    RuntimeState {
        started_at,
        pid_file_exists: true,
        processes,
    }
}

struct ProbeResult {
    ok: bool,
    status_code: Option<u16>,
    elapsed_ms: u64,
    body: String,
    error: String,
}

async fn probe_json(env: &ServiceEnv, url: &str) -> ProbeResult {
    let start = Instant::now();
    let mut req = env
        .http
        .get(url)
        .timeout(Duration::from_secs(2))
        .header(reqwest::header::ACCEPT, "application/json");
    if let Ok(parsed) = url::Url::parse(url)
        && parsed.port_or_known_default() == Some(env.endpoints.tool_port)
        && parsed
            .host_str()
            .is_some_and(|h| h.eq_ignore_ascii_case("127.0.0.1"))
    {
        let auth_key =
            read_tool_auth_key(&env.state.paths.runtime_root, &env.state.paths.secret_file);
        if !auth_key.is_empty() {
            req = req.header("X-API-Key", auth_key);
        }
    }

    match req.send().await {
        Ok(resp) => {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            ProbeResult {
                ok: status.is_success(),
                status_code: Some(status.as_u16()),
                elapsed_ms: start.elapsed().as_millis() as u64,
                body,
                error: String::new(),
            }
        }
        Err(err) if err.is_timeout() => ProbeResult {
            ok: false,
            status_code: None,
            elapsed_ms: start.elapsed().as_millis() as u64,
            body: String::new(),
            error: "连接超时".to_string(),
        },
        Err(_) => ProbeResult {
            ok: false,
            status_code: None,
            elapsed_ms: start.elapsed().as_millis() as u64,
            body: String::new(),
            error: "未连接".to_string(),
        },
    }
}

async fn probe_mcp_sse(env: &ServiceEnv, url: &str) -> ProbeResult {
    let start = Instant::now();
    let res = env
        .http
        .get(url)
        .timeout(Duration::from_secs(4))
        .header(reqwest::header::ACCEPT, "text/event-stream")
        .send()
        .await;
    match res {
        Ok(resp) => {
            let status = resp.status();
            let code = status.as_u16();
            if !status.is_success() {
                return ProbeResult {
                    ok: false,
                    status_code: Some(code),
                    elapsed_ms: start.elapsed().as_millis() as u64,
                    body: String::new(),
                    error: format!("HTTP {code}"),
                };
            }
            let media_type = resp
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .and_then(|ct| ct.split(';').next())
                .map(str::trim)
                .unwrap_or("");
            if !media_type.eq_ignore_ascii_case("text/event-stream") {
                return ProbeResult {
                    ok: false,
                    status_code: Some(code),
                    elapsed_ms: start.elapsed().as_millis() as u64,
                    body: String::new(),
                    error: format!("unexpected-content-type: {media_type}"),
                };
            }
            ProbeResult {
                ok: true,
                status_code: Some(code),
                elapsed_ms: start.elapsed().as_millis() as u64,
                body: String::new(),
                error: String::new(),
            }
        }
        Err(err) if err.is_timeout() => ProbeResult {
            ok: false,
            status_code: None,
            elapsed_ms: start.elapsed().as_millis() as u64,
            body: String::new(),
            error: "连接超时".to_string(),
        },
        Err(_) => ProbeResult {
            ok: false,
            status_code: None,
            elapsed_ms: start.elapsed().as_millis() as u64,
            body: String::new(),
            error: "未连接".to_string(),
        },
    }
}

pub async fn probe_tcp(host: &str, port: u16, timeout: Duration) -> bool {
    matches!(
        tokio::time::timeout(timeout, TcpStream::connect((host, port))).await,
        Ok(Ok(_))
    )
}

async fn probe_tcp_status(host: &str, port: u16) -> ProbeResult {
    let start = Instant::now();
    let ok = probe_tcp(host, port, Duration::from_secs(2)).await;
    ProbeResult {
        ok,
        status_code: None,
        elapsed_ms: start.elapsed().as_millis() as u64,
        body: if ok {
            format!("tcp://{host}:{port}")
        } else {
            String::new()
        },
        error: if ok {
            String::new()
        } else {
            "未连接".to_string()
        },
    }
}

fn describe_probe_failure(probe: &ProbeResult) -> String {
    if !probe.error.trim().is_empty() {
        probe.error.clone()
    } else if let Some(code) = probe.status_code {
        format!("HTTP {code}")
    } else {
        "未连接".to_string()
    }
}

fn to_service(id: &str, display_name: &str, endpoint: &str, probe: &ProbeResult) -> ServiceStatus {
    let detail = if probe.ok {
        if let Some(code) = probe.status_code {
            format!("HTTP {code} · {} ms", probe.elapsed_ms)
        } else {
            format!("TCP 已连接 · {} ms", probe.elapsed_ms)
        }
    } else {
        describe_probe_failure(probe)
    };
    ServiceStatus::new(
        id,
        display_name,
        endpoint,
        probe.ok,
        detail,
        probe.status_code,
        probe.elapsed_ms,
    )
}

fn parse_models(body: &str) -> Vec<AgentModel> {
    let Ok(root) = serde_json::from_str::<Value>(body) else {
        return Vec::new();
    };
    let Some(arr) = root.get("models").and_then(Value::as_array) else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|item| {
            let name = item.get("name").and_then(Value::as_str)?.trim();
            if name.is_empty() {
                return None;
            }
            let display = item
                .get("display_name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(name);
            Some(AgentModel {
                name: name.to_string(),
                display_name: display.to_string(),
            })
        })
        .collect()
}

fn merge_models(runtime_models: &[AgentModel]) -> Vec<AgentModel> {
    let mut map = BTreeMap::<String, AgentModel>::new();
    for (name, display) in FALLBACK_MODELS {
        map.insert(
            name.to_ascii_lowercase(),
            AgentModel {
                name: (*name).to_string(),
                display_name: (*display).to_string(),
            },
        );
    }
    for model in runtime_models {
        map.insert(model.name.to_ascii_lowercase(), model.clone());
    }
    let mut out: Vec<AgentModel> = map.into_values().collect();
    out.sort_by(|a, b| {
        a.display_name
            .to_ascii_lowercase()
            .cmp(&b.display_name.to_ascii_lowercase())
    });
    out
}

fn parse_overlay(body: &str) -> OverlayStatus {
    let Ok(root) = serde_json::from_str::<Value>(body) else {
        return OverlayStatus {
            raw_json: body.to_string(),
            ..OverlayStatus::default()
        };
    };
    let result = obj_field_ci(&root, "Result").unwrap_or(&root);
    let mut exclusion = str_field_ci(result, "exclude_method");
    if exclusion.trim().is_empty() {
        exclusion = str_field_ci(result, "affinity_mode");
    }
    OverlayStatus {
        is_running: bool_field_ci(result, "running").unwrap_or(false),
        is_visible: bool_field_ci(result, "visible").unwrap_or(false),
        is_ready: bool_field_ci(result, "ready").unwrap_or(false),
        exclusion_method: exclusion,
        capture_protection_ok: bool_field_ci(result, "affinity_ok"),
        raw_json: serde_json::to_string_pretty(&root).unwrap_or_else(|_| body.to_string()),
    }
}

fn tool_action_uri(base_url: &str, action: &str, params: &[(&str, String)]) -> String {
    let mut url = url::Url::parse(base_url).unwrap_or_else(|_| {
        url::Url::parse(CANONICAL_TOOL_BASE_URL).expect("valid canonical tool url")
    });
    {
        let mut query = url.query_pairs_mut();
        query.clear();
        query.append_pair("Action", action);
        query.append_pair("Version", "2020-04-01");
        for (name, value) in params {
            query.append_pair(name, value);
        }
    }
    url.into()
}

fn field_ci<'a>(value: &'a Value, name: &str) -> Option<&'a Value> {
    value.as_object().and_then(|map| {
        map.iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v)
    })
}

fn obj_field_ci<'a>(value: &'a Value, name: &str) -> Option<&'a Value> {
    field_ci(value, name).filter(|v| v.is_object())
}

fn bool_field_ci(value: &Value, name: &str) -> Option<bool> {
    match field_ci(value, name)? {
        Value::Bool(b) => Some(*b),
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "true" => Some(true),
            "false" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

fn str_field_ci(value: &Value, name: &str) -> String {
    field_ci(value, name)
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

fn value_has_content(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::String(s)) => !s.trim().is_empty(),
        Some(_) => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::{ResolvedPaths, path_starts_with_os, strip_windows_verbatim_prefix};

    struct TempDirGuard(std::path::PathBuf);

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn unique_temp_dir(label: &str) -> TempDirGuard {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "mpt-doubao-{label}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        TempDirGuard(dir)
    }

    fn write_file(path: &Path, content: &str) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create parent dir");
        }
        std::fs::write(path, content).expect("write fixture file");
    }

    fn snapshot_files(root: &Path, out: &mut Vec<std::path::PathBuf>) {
        let Ok(entries) = std::fs::read_dir(root) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                snapshot_files(&path, out);
            } else {
                out.push(path);
            }
        }
        out.sort();
    }

    #[tokio::test]
    async fn flat_release_runtime_ready_without_setup() {
        let temp = unique_temp_dir("flat-release");
        let other_cwd = temp.0.join("unrelated-cwd");
        let install_dir = temp.0.join("Programs").join("MyPowerTools");
        let data_root = temp.0.join("user-data").join("doubao-agent");
        let doubao_dir = install_dir.join("Runtimes").join("Doubao");
        let python_dir = install_dir.join("Runtimes").join("Python312");
        std::fs::create_dir_all(&other_cwd).unwrap();
        std::fs::create_dir_all(&data_root).unwrap();
        assert!(!path_starts_with_os(&other_cwd, &install_dir));
        assert!(!path_starts_with_os(&data_root, &install_dir));

        write_file(&install_dir.join("mpt-core.exe"), "stub-exe");
        let (venv_python, venv_mcp, site_packages, bundled_python) = if cfg!(windows) {
            (
                doubao_dir.join(".venv").join("Scripts").join("python.exe"),
                doubao_dir.join(".venv").join("Scripts").join("mcp-server.exe"),
                doubao_dir.join(".venv").join("Lib").join("site-packages"),
                python_dir.join("python.exe"),
            )
        } else {
            (
                doubao_dir.join(".venv").join("bin").join("python"),
                doubao_dir.join(".venv").join("bin").join("mcp-server"),
                doubao_dir
                    .join(".venv")
                    .join("lib")
                    .join("python3.12")
                    .join("site-packages"),
                python_dir.join("bin").join("python3"),
            )
        };
        let stale_pyvenv = if cfg!(windows) {
            "home = C:\\nonexistent-build-host\\Python312\ninclude-system-site-packages = false\n"
        } else {
            "home = /nonexistent-build-host/Python312\ninclude-system-site-packages = false\n"
        };
        let pyvenv_cfg = doubao_dir.join(".venv").join("pyvenv.cfg");
        write_file(&pyvenv_cfg, stale_pyvenv);
        write_file(&venv_python, "stub-venv-python");
        write_file(&venv_mcp, "stub-mcp");
        std::fs::create_dir_all(&site_packages).unwrap();
        write_file(&bundled_python, "stub-bundled-python");
        write_file(&doubao_dir.join("tool_server").join("main.py"), "# tool");
        write_file(&doubao_dir.join("tool_server").join("config.toml"), "port = 38102\n");
        write_file(
            &doubao_dir
                .join("mcp_server")
                .join("src")
                .join("mcp_server")
                .join("main.py"),
            "# mcp",
        );
        write_file(
            &doubao_dir
                .join("planner")
                .join("src")
                .join("planner")
                .join("app.py"),
            "# planner",
        );
        write_file(&doubao_dir.join("planner").join("config.toml"), "# planner");

        let mut install_files_before = Vec::new();
        let mut data_files_before = Vec::new();
        snapshot_files(&install_dir, &mut install_files_before);
        snapshot_files(&data_root, &mut data_files_before);

        // Simulate flat release layout with exe beside Runtimes/Doubao & Runtimes/Python312
        // and no DOUBAO_COMPUTER_USE_ROOT override regardless of cwd.
        let paths = ResolvedPaths::from_root_with_exe_dir_and_env(
            &data_root,
            Some(&install_dir),
            None,
        );
        assert_eq!(paths.runtime_root, doubao_dir);
        assert_eq!(paths.runtime_source(), "bundled");
        assert!(path_starts_with_os(&paths.secret_file, &data_root));
        assert!(!path_starts_with_os(&paths.secret_file, &install_dir));

        let custom_root_state = Arc::new(crate::state::RootState {
            paths: paths.clone(),
            runtime_gate: tokio::sync::Mutex::new(()),
            wake: tokio::sync::Notify::new(),
            inner: std::sync::Mutex::new(crate::state::RootInner {
                session: crate::models::SessionState::default(),
                module_settings: crate::models::ModuleSettings::default(),
                module_settings_revision: 1,
                snapshot_revision: 0,
                services: Vec::new(),
                models: Vec::new(),
                overlay: crate::models::OverlayStatus::default(),
                security: RuntimeSecurityState::unverified("尚未读取本机服务端口状态。"),
                checked_at: None,
                trace: Vec::new(),
                screenshot_count: 0,
                action_count: 0,
                grounding_count: 0,
                task_duration_secs: 0,
                task_running: false,
                active_task_id: None,
                next_task_id: 1,
                last_task_status: "Ready".to_string(),
                task_cancel: None,
                run_report: crate::models::RunReport::default(),
                last_operation_diagnostic: String::new(),
                notification_event_seq: 0,
                last_notification_event: None,
                controller_snapshot: None,
                controller_last_error: None,
                controller_running: false,
                controller_endpoint: None,
                restart_attempts: 0,
                last_restart_attempt: None,
                last_heartbeat_at: None,
                probe_interval: Duration::from_millis(crate::constants::DEFAULT_PROBE_INTERVAL_MS),
            }),
        });
        let env = ServiceEnv {
            state: custom_root_state,
            http: create_loopback_client(Duration::from_secs(1)).unwrap(),
            endpoints: Endpoints::default(),
            controller: NativeRuntimeController::shared(),
        };

        let snap = execute_with_env(&env, "doubao-agent.snapshot.local", json!({}))
            .await
            .expect("local snapshot succeeds");

        let expected_python_home =
            strip_windows_verbatim_prefix(&std::fs::canonicalize(&python_dir).unwrap());
        let expected_python_exe =
            strip_windows_verbatim_prefix(&std::fs::canonicalize(&bundled_python).unwrap());

        assert_eq!(snap["runtimeInstalled"], true);
        assert_eq!(snap["runtimeSource"], "bundled");
        assert_eq!(snap["runtimeProtected"], true);
        assert_eq!(snap["runtimeRoot"], doubao_dir.to_string_lossy().as_ref());
        assert_eq!(snap["pythonPathValid"], true);
        assert_eq!(snap["pythonPathMode"], "bundled-python");
        assert_eq!(
            snap["bundledPythonHome"],
            expected_python_home.to_string_lossy().as_ref()
        );
        assert_eq!(
            snap["pythonExecutable"],
            expected_python_exe.to_string_lossy().as_ref()
        );
        assert_eq!(snap["allServicesOnline"], false);
        assert_eq!(snap["taskRunning"], false);
        assert_eq!(snap["session"]["autoStartEnabled"], false);
        assert!(!snap["session"]["plannerApiBaseUrl"].as_str().unwrap_or("").is_empty());
        assert!(
            snap["configuration"]["settingsFilePath"]
                .as_str()
                .is_some_and(|p| path_starts_with_os(Path::new(p), &data_root))
        );

        // Ensure zero writes to protected/install folders and zero writes during local snapshot.
        let mut install_files_after = Vec::new();
        let mut data_files_after = Vec::new();
        snapshot_files(&install_dir, &mut install_files_after);
        snapshot_files(&data_root, &mut data_files_after);
        assert_eq!(install_files_before, install_files_after);
        assert_eq!(data_files_before, data_files_after);
        assert_eq!(std::fs::read_to_string(&pyvenv_cfg).unwrap(), stale_pyvenv);

        // Process specs must launch validated bundled Python with safe read-only env flags.
        let specs = crate::platform::build_process_specifications(&paths);
        assert_eq!(specs.len(), 3);
        for spec in &specs {
            assert_eq!(spec.executable_path, expected_python_exe);
            assert_eq!(
                spec.environment.get("PYTHONHOME").map(String::as_str),
                Some(expected_python_home.to_string_lossy().as_ref())
            );
            assert_eq!(
                spec.environment.get("PYTHONDONTWRITEBYTECODE").map(String::as_str),
                Some("1")
            );
            assert_eq!(
                spec.environment.get("PYTHONNOUSERSITE").map(String::as_str),
                Some("1")
            );
            assert!(
                spec.environment
                    .get("PYTHONPATH")
                    .is_some_and(|p| p.contains(&site_packages.to_string_lossy().into_owned()))
            );
            assert!(spec.removed_env_names.iter().any(|n| n == "PYTHONHOME"));
            assert!(spec.removed_env_names.iter().any(|n| n == "PYTHONPATH"));
        }

        // Invalid relative / NUL pyvenv.cfg paths without valid bundled Python must fail closed.
        let bad_dir = temp.0.join("bad-runtime");
        let bad_venv_py = if cfg!(windows) {
            bad_dir.join(".venv").join("Scripts").join("python.exe")
        } else {
            bad_dir.join(".venv").join("bin").join("python")
        };
        write_file(&bad_venv_py, "stub");
        write_file(&bad_dir.join(".venv").join("pyvenv.cfg"), "home = ..\\..\\evil\n");
        write_file(&bad_dir.join("tool_server").join("main.py"), "# tool");
        write_file(&bad_dir.join("tool_server").join("config.toml"), "port = 38102\n");
        write_file(
            &bad_dir
                .join("mcp_server")
                .join("src")
                .join("mcp_server")
                .join("main.py"),
            "# mcp",
        );
        write_file(
            &bad_dir.join("planner").join("src").join("planner").join("app.py"),
            "# planner",
        );
        write_file(&bad_dir.join("planner").join("config.toml"), "# planner");
        assert!(crate::platform::resolve_python_launch_with_exe_dir(&bad_dir, None).is_err());
        assert!(!crate::platform::runtime_files_available_with_exe_dir(&bad_dir, None));
        let bad_paths = ResolvedPaths::from_root_with_exe_dir_and_env(
            &data_root,
            None,
            Some(bad_dir.clone()),
        );
        let bad_layout = inspect_runtime_layout(&bad_paths);
        assert!(!bad_layout.python_path_valid);
        assert!(!bad_layout.runtime_installed);
    }
}
