//! Controller Service Unit (`doubao-agent.controller.service`) IPC framing and supervision loop.
//!
//! Uses the exact 4-byte little-endian length-prefixed JSON wire format from the legacy
//! `DoubaoAgent.Controller.Service`. When no owned processes are active and no restart
//! recovery is pending, the loop blocks on cancellation / IPC / explicit wake with zero polling.

use crate::constants::{
    CANONICAL_PLANNER_BASE_URL, CANONICAL_TOOL_BASE_URL, CONTROLLER_PIPE_NAME,
    CONTROLLER_UNIT_ID, MAX_IPC_FRAME_BYTES, MAX_RESTART_ATTEMPTS, MCP_SERVER_PORT,
};
use crate::models::{CancelOnDisconnectPolicy, ControllerSnapshot, OperationResult};
use crate::platform::{NativeRuntimeController, RuntimeController};
use crate::redact::redact_with_known_secrets;
use crate::service::probe_tcp;
use crate::settings::{ResolvedPaths, collect_known_secrets, explicit_approval_error};
use crate::state::{RootState, shared_state, write_heartbeat};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

const MAX_PENDING_FRAMES: usize = 8;

/// Cancel-safe incremental reader for 4-byte LE length-prefixed JSON frames.
/// Safe to poll inside `tokio::select!` without losing partially read frame bytes.
#[derive(Default)]
struct FrameReader {
    header: [u8; 4],
    header_read: usize,
    payload: Vec<u8>,
    payload_read: usize,
    expected_len: Option<usize>,
}

impl FrameReader {
    async fn read_next<R: AsyncRead + Unpin>(
        &mut self,
        reader: &mut R,
    ) -> anyhow::Result<Option<Value>> {
        loop {
            if self.expected_len.is_none() {
                if self.header_read == 4 {
                    let length = u32::from_le_bytes(self.header) as usize;
                    if length == 0 || length > MAX_IPC_FRAME_BYTES {
                        anyhow::bail!("Invalid message length {length}");
                    }
                    self.header_read = 0;
                    self.payload = vec![0u8; length];
                    self.payload_read = 0;
                    self.expected_len = Some(length);
                    continue;
                }
                let n = reader.read(&mut self.header[self.header_read..]).await?;
                if n == 0 {
                    if self.header_read == 0 {
                        return Ok(None);
                    }
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "truncated IPC frame header",
                    )
                    .into());
                }
                self.header_read += n;
            } else {
                let target = self.expected_len.unwrap_or(0);
                if self.payload_read == target {
                    let payload = std::mem::take(&mut self.payload);
                    self.payload_read = 0;
                    self.expected_len = None;
                    let value = serde_json::from_slice::<Value>(&payload)?;
                    return Ok(Some(value));
                }
                let n = reader.read(&mut self.payload[self.payload_read..]).await?;
                if n == 0 {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "truncated IPC frame payload",
                    )
                    .into());
                }
                self.payload_read += n;
            }
        }
    }
}

/// Reads a single 4-byte LE length-prefixed JSON frame. Returns `Ok(None)` on clean EOF.
pub async fn read_framed_json<R: AsyncRead + Unpin>(reader: &mut R) -> anyhow::Result<Option<Value>> {
    let mut header = [0u8; 4];
    match reader.read_exact(&mut header).await {
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(err) => return Err(err.into()),
    }

    let length = u32::from_le_bytes(header) as usize;
    if length == 0 || length > MAX_IPC_FRAME_BYTES {
        anyhow::bail!("Invalid message length {length}");
    }

    let mut payload = vec![0u8; length];
    reader.read_exact(&mut payload).await?;
    let value = serde_json::from_slice::<Value>(&payload)?;
    Ok(Some(value))
}

/// Writes a single 4-byte LE length-prefixed JSON frame.
pub async fn write_framed_json<W: AsyncWrite + Unpin>(
    writer: &mut W,
    message: &Value,
) -> anyhow::Result<()> {
    let bytes = serde_json::to_vec(message)?;
    if bytes.is_empty() || bytes.len() > MAX_IPC_FRAME_BYTES {
        anyhow::bail!("Invalid outgoing message length {}", bytes.len());
    }
    let header = (bytes.len() as u32).to_le_bytes();
    writer.write_all(&header).await?;
    writer.write_all(&bytes).await?;
    writer.flush().await?;
    Ok(())
}

/// Runs the `doubao-agent.controller.service` supervision loop until `cancel` is triggered.
pub async fn run_controller(
    root: std::path::PathBuf,
    unit: String,
    cancel: CancellationToken,
) -> anyhow::Result<()> {
    if unit != CONTROLLER_UNIT_ID {
        anyhow::bail!("未知服务单元 '{unit}'，预期 '{CONTROLLER_UNIT_ID}'。");
    }

    let state = shared_state(&root);
    let controller: Arc<dyn RuntimeController> = NativeRuntimeController::shared();
    let endpoint = resolve_ipc_endpoint(&root);

    {
        let mut inner = state.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.controller_running = true;
        inner.controller_endpoint = Some(endpoint.clone());
        inner.controller_last_error = None;
    }

    let ipc_task = tokio::spawn(serve_ipc(
        endpoint.clone(),
        Arc::clone(&state),
        Arc::clone(&controller),
        cancel.clone(),
    ));

    let pid = std::process::id();
    let probe_client = crate::service::create_loopback_client(Duration::from_secs(2))?;

    // Check once on startup whether owned runtime state already exists on disk;
    // only activate periodic supervision when owned processes or recovery exist.
    let initial_security = {
        let _gate = state.runtime_gate.lock().await;
        inspect_blocking(&controller, &state.paths).await
    };
    let mut active_supervision = initial_security.has_owned_processes
        || state
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .recovery_pending();

    if active_supervision {
        refresh_and_watch(&state, &controller, &probe_client, pid, &cancel).await;
    } else {
        // Publish initial heartbeat without polling downstream ports while idle.
        let now = chrono::Utc::now().to_rfc3339();
        let _ = write_heartbeat(&state.paths.heartbeat_file, pid, &now);
        if let Ok(mut inner) = state.inner.lock() {
            inner.last_heartbeat_at = Some(now);
        }
    }

    loop {
        if cancel.is_cancelled() {
            break;
        }

        if active_supervision {
            let interval = state
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .probe_interval;
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = state.wake.notified() => {}
                _ = tokio::time::sleep(interval) => {}
            }
        } else {
            // Strictly idle: zero timers, zero polling, block until woken or canceled.
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = state.wake.notified() => {}
            }
        }

        if cancel.is_cancelled() {
            break;
        }

        let has_work = {
            let _gate = state.runtime_gate.lock().await;
            let security = inspect_blocking(&controller, &state.paths).await;
            security.has_owned_processes
                || state
                    .inner
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .recovery_pending()
        };
        active_supervision = has_work;
        if active_supervision {
            refresh_and_watch(&state, &controller, &probe_client, pid, &cancel).await;
        }
    }

    cancel.cancel();
    let _ = ipc_task.await;

    {
        let mut inner = state.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.controller_running = false;
    }

    #[cfg(unix)]
    {
        let _ = std::fs::remove_file(&endpoint);
    }

    Ok(())
}

async fn inspect_blocking(
    controller: &Arc<dyn RuntimeController>,
    paths: &ResolvedPaths,
) -> crate::models::RuntimeSecurityState {
    let controller = Arc::clone(controller);
    let paths = paths.clone();
    tokio::task::spawn_blocking(move || controller.inspect(&paths))
        .await
        .unwrap_or_else(|err| {
            crate::models::RuntimeSecurityState::unverified(format!("运行时检查任务失败：{err}"))
        })
}

async fn start_blocking(
    controller: &Arc<dyn RuntimeController>,
    paths: &ResolvedPaths,
    cancel: &CancellationToken,
) -> OperationResult {
    let controller = Arc::clone(controller);
    let paths = paths.clone();
    let cancel = cancel.clone();
    tokio::task::spawn_blocking(move || controller.start(&paths, &cancel))
        .await
        .unwrap_or_else(|err| OperationResult::err("启动运行时任务失败。", err.to_string()))
}

async fn stop_blocking(
    controller: &Arc<dyn RuntimeController>,
    paths: &ResolvedPaths,
    cancel: &CancellationToken,
) -> OperationResult {
    let controller = Arc::clone(controller);
    let paths = paths.clone();
    let cancel = cancel.clone();
    tokio::task::spawn_blocking(move || controller.stop(&paths, &cancel))
        .await
        .unwrap_or_else(|err| OperationResult::err("停止运行时任务失败。", err.to_string()))
}

async fn refresh_and_watch(
    state: &Arc<RootState>,
    controller: &Arc<dyn RuntimeController>,
    probe_client: &reqwest::Client,
    pid: u32,
    cancel: &CancellationToken,
) {
    let _gate = state.runtime_gate.lock().await;
    let security = inspect_blocking(controller, &state.paths).await;
    let tool_url = format!("{CANONICAL_TOOL_BASE_URL}/config");
    let planner_url = format!("{CANONICAL_PLANNER_BASE_URL}/health");
    let (tool_online, planner_online, mcp_online) = tokio::join!(
        probe_http_ok(probe_client, &tool_url),
        probe_http_ok(probe_client, &planner_url),
        probe_tcp("127.0.0.1", MCP_SERVER_PORT, Duration::from_secs(2))
    );

    let now = chrono::Utc::now().to_rfc3339();
    {
        let mut inner = state.inner.lock().unwrap_or_else(|e| e.into_inner());
        let snapshot = ControllerSnapshot {
            pid,
            security_safe: security.is_safe,
            security_detail: security.detail.clone(),
            listeners: security.listeners.clone(),
            owned_processes: security.owned_processes.clone(),
            tool_online,
            planner_online,
            mcp_online,
            runtime_root: state.paths.runtime_root.to_string_lossy().into_owned(),
            checked_at: now.clone(),
            restart_exhausted: inner.restart_exhausted(),
        };
        inner.controller_snapshot = Some(snapshot);
        inner.last_heartbeat_at = Some(now.clone());
    }
    let _ = write_heartbeat(&state.paths.heartbeat_file, pid, &now);

    let has_records = !security.owned_processes.is_empty();
    let recovery_pending = state
        .inner
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .recovery_pending();
    if !security.is_safe || (!has_records && !recovery_pending) {
        return;
    }

    if has_records
        && security.owned_processes.iter().all(|p| p.is_validated)
        && !recovery_pending
    {
        state
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear_restart_backoff();
        return;
    }

    let should_restart = {
        let mut inner = state.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !inner.should_attempt_restart(Instant::now()) {
            if inner.restart_attempts >= MAX_RESTART_ATTEMPTS {
                inner.controller_last_error =
                    Some("自动重启已耗尽，请手动重启。".to_string());
            }
            false
        } else {
            true
        }
    };
    if !should_restart || cancel.is_cancelled() {
        return;
    }

    let known_secrets =
        collect_known_secrets(&state.paths.secret_file, &state.paths.runtime_root);
    if has_records {
        let stopped = stop_blocking(controller, &state.paths, cancel).await;
        if !stopped.success {
            let safe_msg = redact_with_known_secrets(&stopped.message, &known_secrets);
            state
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .record_restart_attempt(false, &safe_msg, Instant::now());
            return;
        }
    }
    if cancel.is_cancelled() {
        return;
    }
    let started = start_blocking(controller, &state.paths, cancel).await;
    let safe_msg = redact_with_known_secrets(&started.message, &known_secrets);
    state
        .inner
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .record_restart_attempt(started.success, &safe_msg, Instant::now());
}

async fn probe_http_ok(client: &reqwest::Client, url: &str) -> bool {
    client
        .get(url)
        .timeout(Duration::from_secs(2))
        .send()
        .await
        .map(|resp| resp.status().is_success())
        .unwrap_or(false)
}

fn request_approved(request: &Value) -> bool {
    request.get("userApproved").and_then(Value::as_bool) == Some(true)
}

fn response_envelope(command: &str, data: Option<Value>) -> Value {
    let ok = data.is_some();
    let error = if ok {
        Value::Null
    } else {
        Value::String(format!("Unknown command '{command}'."))
    };
    json!({
        "ok": ok,
        "command": command,
        "data": data,
        "error": error,
    })
}

/// Dispatches a single controller IPC command (`ping`, `state`/`get_state`, `inspect`, `start`, `stop`, `restart`).
/// Mutating lifecycle commands (`start`, `stop`, `restart`) require explicit `"userApproved": true`.
pub async fn handle_controller_request(
    request: &Value,
    state: &Arc<RootState>,
    controller: &dyn RuntimeController,
    cancel: &CancellationToken,
) -> Value {
    let command = extract_command(request);
    let paths = override_paths(&state.paths, request);

    let data: Option<Value> = match command.as_str() {
        "ping" => Some(json!({ "pong": true })),
        "state" | "get_state" => {
            let inner = state.inner.lock().unwrap_or_else(|e| e.into_inner());
            Some(
                inner
                    .controller_snapshot
                    .as_ref()
                    .and_then(|snap| serde_json::to_value(snap).ok())
                    .unwrap_or_else(|| json!({ "idle": true })),
            )
        }
        "inspect" => {
            let _gate = state.runtime_gate.lock().await;
            let security = controller.inspect(&paths);
            Some(json!({
                "inspectionAvailable": security.inspection_available,
                "isSafe": security.is_safe,
                "detail": security.detail,
                "listeners": security.listeners,
                "ownedProcesses": security.owned_processes,
            }))
        }
        "start" => {
            if !request_approved(request) {
                return response_envelope(
                    &command,
                    Some(operation_json(&explicit_approval_error("启动豆包本地运行时"))),
                );
            }
            let _gate = state.runtime_gate.lock().await;
            state
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear_restart_backoff();
            let result = controller.start(&paths, cancel);
            if result.success {
                state.wake.notify_one();
            }
            Some(operation_json(&result))
        }
        "stop" => {
            if !request_approved(request) {
                return response_envelope(
                    &command,
                    Some(operation_json(&explicit_approval_error("停止豆包本地运行时"))),
                );
            }
            let _gate = state.runtime_gate.lock().await;
            state
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear_restart_backoff();
            let result = controller.stop(&paths, cancel);
            if result.success {
                state.wake.notify_one();
            }
            Some(operation_json(&result))
        }
        "restart" => {
            if !request_approved(request) {
                return response_envelope(
                    &command,
                    Some(operation_json(&explicit_approval_error("重启豆包本地运行时"))),
                );
            }
            let _gate = state.runtime_gate.lock().await;
            state
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear_restart_backoff();
            let stopped = controller.stop(&paths, cancel);
            let result = if !stopped.success {
                stopped
            } else if cancel.is_cancelled() {
                OperationResult::err("重启已取消。", "canceled")
            } else {
                let started = controller.start(&paths, cancel);
                if started.success {
                    state.wake.notify_one();
                }
                started
            };
            Some(operation_json(&result))
        }
        _ => None,
    };

    response_envelope(&command, data)
}

/// Async-safe variant of `handle_controller_request` that runs blocking controller calls on
/// `tokio::task::spawn_blocking` so disconnect detection remains immediately responsive.
pub async fn handle_controller_request_arc(
    request: &Value,
    state: &Arc<RootState>,
    controller: Arc<dyn RuntimeController>,
    cancel: &CancellationToken,
) -> Value {
    let command = extract_command(request);
    let paths = override_paths(&state.paths, request);

    let data: Option<Value> = match command.as_str() {
        "ping" => Some(json!({ "pong": true })),
        "state" | "get_state" => {
            let inner = state.inner.lock().unwrap_or_else(|e| e.into_inner());
            Some(
                inner
                    .controller_snapshot
                    .as_ref()
                    .and_then(|snap| serde_json::to_value(snap).ok())
                    .unwrap_or_else(|| json!({ "idle": true })),
            )
        }
        "inspect" => {
            let _gate = state.runtime_gate.lock().await;
            let security = inspect_blocking(&controller, &paths).await;
            Some(json!({
                "inspectionAvailable": security.inspection_available,
                "isSafe": security.is_safe,
                "detail": security.detail,
                "listeners": security.listeners,
                "ownedProcesses": security.owned_processes,
            }))
        }
        "start" => {
            if !request_approved(request) {
                return response_envelope(
                    &command,
                    Some(operation_json(&explicit_approval_error("启动豆包本地运行时"))),
                );
            }
            let _gate = state.runtime_gate.lock().await;
            state
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear_restart_backoff();
            let result = start_blocking(&controller, &paths, cancel).await;
            if result.success {
                state.wake.notify_one();
            }
            Some(operation_json(&result))
        }
        "stop" => {
            if !request_approved(request) {
                return response_envelope(
                    &command,
                    Some(operation_json(&explicit_approval_error("停止豆包本地运行时"))),
                );
            }
            let _gate = state.runtime_gate.lock().await;
            state
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear_restart_backoff();
            let result = stop_blocking(&controller, &paths, cancel).await;
            if result.success {
                state.wake.notify_one();
            }
            Some(operation_json(&result))
        }
        "restart" => {
            if !request_approved(request) {
                return response_envelope(
                    &command,
                    Some(operation_json(&explicit_approval_error("重启豆包本地运行时"))),
                );
            }
            let _gate = state.runtime_gate.lock().await;
            state
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear_restart_backoff();
            let stopped = stop_blocking(&controller, &paths, cancel).await;
            let result = if !stopped.success {
                stopped
            } else if cancel.is_cancelled() {
                OperationResult::err("重启已取消。", "canceled")
            } else {
                let started = start_blocking(&controller, &paths, cancel).await;
                if started.success {
                    state.wake.notify_one();
                }
                started
            };
            Some(operation_json(&result))
        }
        _ => None,
    };

    response_envelope(&command, data)
}

fn operation_json(result: &OperationResult) -> Value {
    json!({
        "success": result.success,
        "message": result.message,
        "technicalDetails": result.technical_details,
    })
}

fn extract_command(doc: &Value) -> String {
    for key in ["command", "type", "action"] {
        if let Some(value) = doc.get(key).and_then(Value::as_str) {
            return value.trim().to_ascii_lowercase();
        }
    }
    "state".to_string()
}

fn override_paths(base: &ResolvedPaths, request: &Value) -> ResolvedPaths {
    let mut paths = base.clone();
    if let Some(rr) = request
        .get("runtimeRoot")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty() && !s.contains('\0'))
    {
        paths.runtime_root = std::path::PathBuf::from(rr);
    }
    if let Some(sf) = request
        .get("secretFile")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty() && !s.contains('\0'))
    {
        paths.secret_file = std::path::PathBuf::from(sf);
    }
    paths
}

pub fn resolve_ipc_endpoint(root: &Path) -> String {
    #[cfg(windows)]
    {
        let _ = root;
        let name = std::env::var("DoubaoAgent__NamedPipe__Name")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| CONTROLLER_PIPE_NAME.to_string());
        if name.starts_with(r"\\.\pipe\") {
            name
        } else {
            format!(r"\\.\pipe\{name}")
        }
    }
    #[cfg(unix)]
    {
        let _ = CONTROLLER_PIPE_NAME;
        root.join("controller.sock").to_string_lossy().into_owned()
    }
    #[cfg(not(any(windows, unix)))]
    {
        root.join("controller.sock").to_string_lossy().into_owned()
    }
}

#[cfg(windows)]
async fn serve_ipc(
    pipe_path: String,
    state: Arc<RootState>,
    controller: Arc<dyn RuntimeController>,
    cancel: CancellationToken,
) {
    use tokio::net::windows::named_pipe::ServerOptions;
    let mut first = true;
    while !cancel.is_cancelled() {
        let server = ServerOptions::new()
            .first_pipe_instance(first)
            .reject_remote_clients(true)
            .create(&pipe_path);
        first = false;
        let mut server = match server {
            Ok(s) => s,
            Err(_) => {
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    _ = tokio::time::sleep(Duration::from_millis(250)) => continue,
                }
            }
        };

        let connected = tokio::select! {
            _ = cancel.cancelled() => break,
            res = server.connect() => res,
        };
        if connected.is_err() {
            continue;
        }

        let state_c = Arc::clone(&state);
        let controller_c = Arc::clone(&controller);
        let cancel_c = cancel.clone();
        tokio::spawn(async move {
            handle_stream_session_with_policy(
                &mut server,
                &state_c,
                controller_c,
                &cancel_c,
                CancelOnDisconnectPolicy::CancelInFlight,
            )
            .await;
        });
    }
}

#[cfg(unix)]
async fn serve_ipc(
    sock_path: String,
    state: Arc<RootState>,
    controller: Arc<dyn RuntimeController>,
    cancel: CancellationToken,
) {
    use std::os::unix::fs::PermissionsExt;
    let path = Path::new(&sock_path);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::remove_file(path);
    let Ok(listener) = tokio::net::UnixListener::bind(path) else {
        return;
    };
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));

    while !cancel.is_cancelled() {
        let accepted = tokio::select! {
            _ = cancel.cancelled() => break,
            res = listener.accept() => res,
        };
        let Ok((mut stream, _)) = accepted else {
            continue;
        };
        let state_c = Arc::clone(&state);
        let controller_c = Arc::clone(&controller);
        let cancel_c = cancel.clone();
        tokio::spawn(async move {
            handle_stream_session_with_policy(
                &mut stream,
                &state_c,
                controller_c,
                &cancel_c,
                CancelOnDisconnectPolicy::CancelInFlight,
            )
            .await;
        });
    }
}

#[cfg(not(any(windows, unix)))]
async fn serve_ipc(
    _endpoint: String,
    _state: Arc<RootState>,
    _controller: Arc<dyn RuntimeController>,
    cancel: CancellationToken,
) {
    cancel.cancelled().await;
}

/// Serves framed IPC commands on `stream` enforcing the specified disconnect policy.
///
/// Under `CancelOnDisconnectPolicy::CancelInFlight` (default), closing or breaking the peer
/// connection cancels the active request token immediately so in-flight `start`/`stop`/`restart`
/// operations abort and roll back instead of continuing unmanaged.
pub async fn handle_stream_session_with_policy<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    state: &Arc<RootState>,
    controller: Arc<dyn RuntimeController>,
    cancel: &CancellationToken,
    policy: CancelOnDisconnectPolicy,
) {
    let (mut read_half, mut write_half) = tokio::io::split(stream);
    let mut frame_reader = FrameReader::default();
    let mut pending = VecDeque::<Value>::new();
    let session_cancel = cancel.child_token();

    while !session_cancel.is_cancelled() {
        let request = if let Some(queued) = pending.pop_front() {
            queued
        } else {
            let read_res = tokio::select! {
                _ = session_cancel.cancelled() => break,
                res = tokio::time::timeout(
                    Duration::from_secs(5),
                    frame_reader.read_next(&mut read_half),
                ) => res,
            };
            match read_res {
                Ok(Ok(Some(req))) => req,
                _ => break,
            }
        };

        let req_cancel = session_cancel.child_token();
        let mut disconnected = false;
        let response = {
            let mut req_fut = std::pin::pin!(handle_controller_request_arc(
                &request,
                state,
                Arc::clone(&controller),
                &req_cancel,
            ));
            if policy == CancelOnDisconnectPolicy::CancelInFlight {
                loop {
                    tokio::select! {
                        resp = &mut req_fut => break resp,
                        next = frame_reader.read_next(&mut read_half), if !disconnected => {
                            match next {
                                Ok(Some(next_req)) => {
                                    if pending.len() < MAX_PENDING_FRAMES {
                                        pending.push_back(next_req);
                                    } else {
                                        disconnected = true;
                                        req_cancel.cancel();
                                    }
                                }
                                Ok(None) | Err(_) => {
                                    disconnected = true;
                                    req_cancel.cancel();
                                }
                            }
                        }
                    }
                }
            } else {
                req_fut.await
            }
        };

        if disconnected {
            session_cancel.cancel();
            break;
        }
        let write_res = tokio::time::timeout(
            Duration::from_secs(5),
            write_framed_json(&mut write_half, &response),
        )
        .await;
        if !matches!(write_res, Ok(Ok(()))) {
            session_cancel.cancel();
            break;
        }
    }

    session_cancel.cancel();
}
