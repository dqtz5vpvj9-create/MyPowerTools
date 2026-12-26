use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

pub use crate::{MEM_UNIT_ID,CODEX_UNIT_ID,MEM_SOURCE_ID,CODEX_SOURCE_ID};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, oneshot};
use tokio_util::sync::CancellationToken;

use crate::time_util::{
    ascii_safe, format_iso_utc, format_iso_utc_micros_offset, parse_rfc3339, redact_sensitive,
    unix_nanos,
};

pub const DEFAULT_MEM_CONTROL_PORT: u16 = 19225;
pub const DEFAULT_CODEX_CONTROL_PORT: u16 = 19226;




pub const MEM_TRIGGER_FILE: &str = "xbrd.mem.trigger";
pub const MEM_TRIGGER_ALIAS: &str = "xbrd.mem.service.trigger";
pub const CODEX_TRIGGER_FILE: &str = "xbrd.codex-quota.trigger";
pub const CODEX_TRIGGER_ALIAS: &str = "xbrd.codex-quota.service.trigger";

const MAX_DELAY_SLICE: Duration = Duration::from_millis((u32::MAX - 1) as u64);
const TRIGGER_POLL_INTERVAL: Duration = Duration::from_secs(1);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_HEARTBEAT_BYTES: u64 = 64 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublishOutcome {
    pub ok: bool,
    pub skipped: bool,
    pub status: String,
    pub revision: String,
    pub duration_ms: u64,
    pub error: String,
    pub http_status: Option<u16>,
}

impl PublishOutcome {
    pub fn aborted() -> Self {
        Self {
            ok: false,
            skipped: true,
            status: "aborted".to_string(),
            revision: String::new(),
            duration_ms: 0,
            error: "unit is shutting down".to_string(),
            http_status: None,
        }
    }

    pub fn idle() -> Self {
        Self {
            ok: false,
            skipped: false,
            status: "idle".to_string(),
            revision: String::new(),
            duration_ms: 0,
            error: String::new(),
            http_status: None,
        }
    }

    pub fn from_status(
        status: impl Into<String>,
        revision: impl Into<String>,
        http_status: Option<u16>,
        duration_ms: u64,
        error: impl Into<String>,
    ) -> Self {
        let status = status.into();
        let skipped = status == "disabled";
        let ok = status == "ok" || skipped;
        Self {
            ok,
            skipped,
            status,
            revision: revision.into(),
            duration_ms,
            error: error.into(),
            http_status,
        }
    }

    pub fn busy(revision: impl Into<String>, status: &str) -> Self {
        Self {
            ok: true,
            skipped: true,
            status: status.to_string(),
            revision: revision.into(),
            duration_ms: 0,
            error: String::new(),
            http_status: None,
        }
    }

    pub fn timed_out(revision: impl Into<String>) -> Self {
        Self {
            ok: false,
            skipped: true,
            status: "timeout".to_string(),
            revision: revision.into(),
            duration_ms: 0,
            error: "publish-now timed out waiting for the unit loop".to_string(),
            http_status: None,
        }
    }
}

struct ControlState {
    mode: String,
    port: Option<u16>,
    publishing: bool,
    requested: bool,
    pending: Option<oneshot::Sender<PublishOutcome>>,
    last: PublishOutcome,
    trigger_seen: bool,
    trigger_mtime: Option<SystemTime>,
    consecutive_failures: u32,
    next_retry_at: String,
}

/// Loopback-only control plane for a resident XBRD service unit (CONTRACT.md §5).
/// Falls back to trigger-file mtime watching if binding `127.0.0.1:<port>` fails.
#[derive(Clone)]
pub struct ControlPlane {
    unit_id: String,
    source_id: String,
    configured_port: u16,
    trigger_file: PathBuf,
    trigger_paths: [PathBuf; 2],
    started_at: Instant,
    publishing_flag: Arc<AtomicBool>,
    request_count: Arc<AtomicU64>,
    wake: Arc<Notify>,
    state: Arc<Mutex<ControlState>>,
    server_cancel: CancellationToken,
}

impl ControlPlane {
    pub fn new(
        unit_id: impl Into<String>,
        source_id: impl Into<String>,
        port: u16,
        tool_data_root: &Path,
        primary_trigger: &str,
        alias_trigger: &str,
    ) -> Self {
        let trigger_file = tool_data_root.join(primary_trigger);
        let trigger_paths = [trigger_file.clone(), tool_data_root.join(alias_trigger)];
        let initial_mtime = newest_mtime(&trigger_paths);
        Self {
            unit_id: unit_id.into(),
            source_id: source_id.into(),
            configured_port: port,
            trigger_file,
            trigger_paths,
            started_at: Instant::now(),
            publishing_flag: Arc::new(AtomicBool::new(false)),
            request_count: Arc::new(AtomicU64::new(0)),
            wake: Arc::new(Notify::new()),
            state: Arc::new(Mutex::new(ControlState {
                mode: "starting".to_string(),
                port: None,
                publishing: false,
                requested: false,
                pending: None,
                last: PublishOutcome::idle(),
                trigger_seen: initial_mtime.is_some(),
                trigger_mtime: initial_mtime,
                consecutive_failures: 0,
                next_retry_at: String::new(),
            })),
            server_cancel: CancellationToken::new(),
        }
    }

    pub fn read_port_from_env(default_port: u16, unit_id: &str) -> u16 {
        let Ok(raw) = std::env::var("XBRD_CONTROL_PORT") else {
            return default_port;
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return default_port;
        }
        match trimmed.parse::<u16>() {
            Ok(port) if port > 0 => port,
            _ => {
                eprintln!(
                    "{}",
                    ascii_safe(&format!(
                        "[{unit_id}] XBRD_CONTROL_PORT='{raw}' is not a valid port; using {default_port}"
                    ))
                );
                default_port
            }
        }
    }

    pub fn mode(&self) -> String {
        self.state.lock().unwrap().mode.clone()
    }

    pub fn bound_port(&self) -> Option<u16> {
        self.state.lock().unwrap().port
    }

    pub fn last_outcome(&self) -> PublishOutcome {
        self.state.lock().unwrap().last.clone()
    }

    pub fn force_mode_for_test(&self, mode: &str) {
        self.state.lock().unwrap().mode = mode.to_string();
    }

    pub fn set_retry_state(&self, consecutive_failures: u32, next_retry_at: Option<SystemTime>) {
        let mut st = self.state.lock().unwrap();
        st.consecutive_failures = consecutive_failures;
        st.next_retry_at = next_retry_at.map(format_iso_utc).unwrap_or_default();
    }

    /// Starts the loopback listener, degrading to `trigger-file` mode on bind failure.
    pub async fn start(&self) -> Option<tokio::task::JoinHandle<()>> {
        let addr = format!("127.0.0.1:{}", self.configured_port);
        match TcpListener::bind(&addr).await {
            Ok(listener) => {
                let bound = listener
                    .local_addr()
                    .map(|a| a.port())
                    .unwrap_or(self.configured_port);
                {
                    let mut st = self.state.lock().unwrap();
                    st.mode = "http".to_string();
                    st.port = Some(bound);
                }
                println!(
                    "{}",
                    ascii_safe(&format!(
                        "[{}] control endpoint listening on http://127.0.0.1:{bound} (POST /publish-now, GET /state)",
                        self.unit_id
                    ))
                );
                let this = self.clone();
                let cancel = self.server_cancel.clone();
                Some(tokio::spawn(async move {
                    this.accept_loop(listener, cancel).await;
                }))
            }
            Err(err) => {
                {
                    let mut st = self.state.lock().unwrap();
                    st.mode = "trigger-file".to_string();
                    st.port = None;
                }
                eprintln!(
                    "{}",
                    ascii_safe(&format!(
                        "[{}] control port {} unavailable ({err}); degraded to trigger file {}",
                        self.unit_id,
                        self.configured_port,
                        self.trigger_file.display()
                    ))
                );
                None
            }
        }
    }

    pub fn stop(&self) {
        self.server_cancel.cancel();
    }

    pub fn begin_publish(&self) {
        self.publishing_flag.store(true, Ordering::SeqCst);
        let mut st = self.state.lock().unwrap();
        st.publishing = true;
        st.requested = false;
    }

    pub fn end_publish(&self, outcome: PublishOutcome) {
        self.publishing_flag.store(false, Ordering::SeqCst);
        let sender = {
            let mut st = self.state.lock().unwrap();
            st.publishing = false;
            if outcome.status != "aborted" {
                st.last = outcome.clone();
            }
            st.pending.take()
        };
        if let Some(tx) = sender {
            let _ = tx.send(outcome);
        }
    }

    pub async fn wait(&self, interval: Duration, cancel: &CancellationToken) {
        let deadline = Instant::now() + interval;
        while !cancel.is_cancelled() {
            let mode = self.mode();
            if mode != "http" && self.trigger_file_changed() {
                return;
            }
            let now = Instant::now();
            if now >= deadline {
                return;
            }
            let remaining = deadline - now;
            let mut slice = remaining.min(MAX_DELAY_SLICE);
            if mode != "http" && TRIGGER_POLL_INTERVAL < slice {
                slice = TRIGGER_POLL_INTERVAL;
            }

            let notified = self.wake.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let st = self.state.lock().unwrap();
                if st.requested {
                    return;
                }
            }

            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = &mut notified => return,
                _ = tokio::time::sleep(slice) => {}
            }
        }
    }

    pub async fn request_publish(&self, cancel: &CancellationToken) -> PublishOutcome {
        let (rx, revision_fallback) = {
            let mut st = self.state.lock().unwrap();
            if st.publishing {
                return PublishOutcome::busy(st.last.revision.clone(), "in-progress");
            }
            if st.pending.is_some() {
                return PublishOutcome::busy(st.last.revision.clone(), "queued");
            }
            let (tx, rx) = oneshot::channel();
            let rev = st.last.revision.clone();
            st.pending = Some(tx);
            st.requested = true;
            (rx, rev)
        };
        self.request_count.fetch_add(1, Ordering::SeqCst);
        self.wake.notify_waiters();

        tokio::select! {
            _ = cancel.cancelled() => {
                let mut st = self.state.lock().unwrap();
                st.pending = None;
                st.requested = false;
                PublishOutcome::timed_out(st.last.revision.clone())
            }
            res = tokio::time::timeout(REQUEST_TIMEOUT, rx) => {
                match res {
                    Ok(Ok(outcome)) => outcome,
                    _ => {
                        let mut st = self.state.lock().unwrap();
                        st.pending = None;
                        st.requested = false;
                        PublishOutcome::timed_out(revision_fallback)
                    }
                }
            }
        }
    }

    fn trigger_file_changed(&self) -> bool {
        let newest = newest_mtime(&self.trigger_paths);
        let mut st = self.state.lock().unwrap();
        match newest {
            None => {
                st.trigger_seen = false;
                st.trigger_mtime = None;
                false
            }
            Some(ts) => {
                if !st.trigger_seen {
                    st.trigger_seen = true;
                    st.trigger_mtime = Some(ts);
                    return true;
                }
                if st.trigger_mtime.is_none_or(|prev| ts > prev) {
                    st.trigger_mtime = Some(ts);
                    return true;
                }
                false
            }
        }
    }

    async fn accept_loop(self, listener: TcpListener, cancel: CancellationToken) {
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                accepted = listener.accept() => {
                    let Ok((stream, peer)) = accepted else {
                        continue;
                    };
                    if !peer.ip().is_loopback() {
                        continue;
                    }
                    let this = self.clone();
                    let req_cancel = cancel.clone();
                    tokio::spawn(async move {
                        this.handle_client(stream, req_cancel).await;
                    });
                }
            }
        }
    }

    async fn handle_client(self, stream: TcpStream, cancel: CancellationToken) {
        let (reader, mut writer) = stream.into_split();
        let mut buf_reader = BufReader::new(reader);

        let read_headers = async {
            let mut request_line = String::new();
            let n = buf_reader.read_line(&mut request_line).await.ok()?;
            if n == 0 || request_line.trim().is_empty() {
                return None;
            }
            let mut line = String::new();
            loop {
                line.clear();
                let n = buf_reader.read_line(&mut line).await.ok()?;
                if n == 0 || line == "\r\n" || line == "\n" {
                    break;
                }
            }
            Some(request_line)
        };

        let request_line = tokio::select! {
            _ = cancel.cancelled() => return,
            res = tokio::time::timeout(HEADER_READ_TIMEOUT, read_headers) => match res {
                Ok(Some(line)) => line,
                _ => return,
            }
        };

        let parts: Vec<&str> = request_line.split_whitespace().collect();
        if parts.len() < 2 {
            let _ = write_http_response(
                &mut writer,
                400,
                r#"{"ok":false,"error":"malformed request line"}"#,
            )
            .await;
            return;
        }
        let method = parts[0];
        let raw_path = parts[1];
        let path = raw_path.split('?').next().unwrap_or(raw_path);

        if method.eq_ignore_ascii_case("POST") && path.eq_ignore_ascii_case("/publish-now") {
            let outcome = self.request_publish(&cancel).await;
            let body = self.build_publish_response(&outcome);
            let _ = write_http_response(&mut writer, 200, &body).await;
            return;
        }

        if method.eq_ignore_ascii_case("GET") && path.eq_ignore_ascii_case("/state") {
            let body = self.build_state_response();
            let _ = write_http_response(&mut writer, 200, &body).await;
            return;
        }

        let _ = write_http_response(
            &mut writer,
            404,
            r#"{"ok":false,"error":"not found","endpoints":["POST /publish-now","GET /state"]}"#,
        )
        .await;
    }

    fn build_publish_response(&self, outcome: &PublishOutcome) -> String {
        json!({
            "ok": outcome.ok,
            "skipped": outcome.skipped,
            "source_id": self.source_id,
            "revision": outcome.revision,
            "duration_ms": outcome.duration_ms,
            "status": outcome.status,
            "error": outcome.error,
            "http_status": outcome.http_status,
            "pid": std::process::id(),
        })
        .to_string()
    }

    fn build_state_response(&self) -> String {
        let st = self.state.lock().unwrap();
        let watched: Vec<String> = self
            .trigger_paths
            .iter()
            .map(|p| p.display().to_string())
            .collect();
        json!({
            "unit": self.unit_id,
            "pid": std::process::id(),
            "source_id": self.source_id,
            "control": st.mode,
            "port": if st.mode == "http" { st.port } else { None },
            "trigger_file": self.trigger_file.display().to_string(),
            "trigger_files_watched": watched,
            "publishing": self.publishing_flag.load(Ordering::SeqCst),
            "publish_requests": self.request_count.load(Ordering::SeqCst),
            "uptime_s": self.started_at.elapsed().as_secs(),
            "consecutive_failures": st.consecutive_failures,
            "next_retry_at": st.next_retry_at,
            "last": {
                "ok": st.last.ok,
                "status": st.last.status,
                "revision": st.last.revision,
                "duration_ms": st.last.duration_ms,
                "error": redact_sensitive(&st.last.error, &[]),
                "http_status": st.last.http_status,
            }
        })
        .to_string()
    }
}

async fn write_http_response(
    writer: &mut tokio::net::tcp::OwnedWriteHalf,
    status_code: u16,
    body: &str,
) -> std::io::Result<()> {
    let reason = match status_code {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        _ => "Error",
    };
    let payload = body.as_bytes();
    let header = format!(
        "HTTP/1.1 {status_code} {reason}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\n\r\n",
        payload.len()
    );
    writer.write_all(header.as_bytes()).await?;
    writer.write_all(payload).await?;
    writer.flush().await?;
    Ok(())
}

fn newest_mtime(paths: &[PathBuf]) -> Option<SystemTime> {
    let mut newest: Option<SystemTime> = None;
    for path in paths {
        let Ok(meta) = std::fs::metadata(path) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let Ok(modified) = meta.modified() else {
            continue;
        };
        if newest.is_none_or(|prev| modified > prev) {
            newest = Some(modified);
        }
    }
    newest
}

/// Result of `POST /publish-now` or trigger-file queuing from the Surface client.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PublishNowResult {
    pub ok: bool,
    pub source_id: String,
    pub revision: String,
    pub duration_ms: u64,
    pub status: String,
    pub error: String,
    pub endpoint: String,
    pub skipped: bool,
    pub message: String,
}

impl PublishNowResult {
    pub fn describe(
        ok: bool,
        source_id: &str,
        revision: &str,
        duration_ms: u64,
        status: &str,
        error: &str,
        skipped: bool,
    ) -> String {
        if !ok {
            return error.to_string();
        }
        match status {
            "trigger-queued" => {
                format!("{source_id} 触发请求已写入，等待 unit 处理；尚未确认发布。")
            }
            "disabled" => format!("{source_id} 已停用，未采集或发布。"),
            _ if skipped => format!(
                "{source_id} 已排队（unit 正在发布中）：revision={revision} · status={status}"
            ),
            _ => format!(
                "{source_id} 已发布：revision={revision} · {duration_ms}ms · status={status}"
            ),
        }
    }
}

/// Surface client for the local Service Unit control plane (CONTRACT.md §5).
/// Consults the unit's tool-root JSON heartbeat first when `control == "trigger-file"` so it
/// never sends HTTP requests to an occupied port owned by another process.
pub struct UnitControlClient {
    http: Client,
    tool_data_root: PathBuf,
    timeout: Duration,
    mem_port: u16,
    codex_port: u16,
}

impl UnitControlClient {
    pub fn new(tool_data_root: PathBuf, timeout: Duration) -> Self {
        Self::try_new(tool_data_root, timeout).expect("build reqwest client")
    }

    pub fn try_new(tool_data_root: PathBuf, timeout: Duration) -> anyhow::Result<Self> {
        let http = Client::builder().use_rustls_tls().build()?;
        Ok(Self {
            http,
            tool_data_root,
            timeout: if timeout.is_zero() {
                Duration::from_secs(15)
            } else {
                timeout
            },
            mem_port: read_override_port("XBRD_MEM_CONTROL_PORT", DEFAULT_MEM_CONTROL_PORT),
            codex_port: read_override_port("XBRD_CODEX_CONTROL_PORT", DEFAULT_CODEX_CONTROL_PORT),
        })
    }

    pub fn with_ports(mut self, mem_port: u16, codex_port: u16) -> Self {
        self.mem_port = mem_port;
        self.codex_port = codex_port;
        self
    }

    pub fn port_for_source(&self, source_id: &str) -> Option<u16> {
        match source_id {
            MEM_SOURCE_ID => Some(self.mem_port),
            CODEX_SOURCE_ID => Some(self.codex_port),
            _ => None,
        }
    }

    pub async fn publish_now(
        &self,
        source_id: &str,
        cancel: Option<&CancellationToken>,
    ) -> PublishNowResult {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return PublishNowResult {
                ok: false,
                source_id: source_id.to_string(),
                revision: String::new(),
                duration_ms: 0,
                status: "cancelled".to_string(),
                error: "请求已取消。".to_string(),
                endpoint: String::new(),
                skipped: false,
                message: "请求已取消。".to_string(),
            };
        }

        let Some(port) = self.port_for_source(source_id) else {
            let error = format!("{source_id} 不由本工具的 Service Unit 生产。");
            return PublishNowResult {
                ok: false,
                source_id: source_id.to_string(),
                revision: String::new(),
                duration_ms: 0,
                status: String::new(),
                message: error.clone(),
                error,
                endpoint: String::new(),
                skipped: false,
            };
        };

        if let Some(trigger_result) = self.try_queue_trigger(source_id, SystemTime::now(), cancel) {
            return trigger_result;
        }

        let endpoint = format!("http://127.0.0.1:{port}/publish-now");
        let send = async {
            let resp = self
                .http
                .post(&endpoint)
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body("{}")
                .send()
                .await
                .map_err(|_| format!("无法连接采集服务（{endpoint}），请确认服务已启动。"))?;
            let status_code = resp.status().as_u16();
            let body = resp
                .text()
                .await
                .map_err(|_| format!("读取 unit 控制端点响应失败（HTTP {status_code}）。"))?;
            Ok::<(u16, String), String>((status_code, body))
        };

        let result = match cancel {
            Some(tok) => tokio::select! {
                _ = tok.cancelled() => Err("请求已取消。".to_string()),
                r = tokio::time::timeout(self.timeout, send) => match r {
                    Ok(inner) => inner,
                    Err(_) => Err(format!("unit 控制端点超时（{endpoint}）。")),
                }
            },
            None => match tokio::time::timeout(self.timeout, send).await {
                Ok(inner) => inner,
                Err(_) => Err(format!("unit 控制端点超时（{endpoint}）。")),
            },
        };

        let (http_status, body) = match result {
            Ok(pair) => pair,
            Err(error) => {
                return PublishNowResult {
                    ok: false,
                    source_id: source_id.to_string(),
                    revision: String::new(),
                    duration_ms: 0,
                    status: String::new(),
                    message: error.clone(),
                    error,
                    endpoint,
                    skipped: false,
                };
            }
        };

        if http_status == 404 {
            let error =
                format!("unit 控制端点 404（{endpoint}）：unit 版本过旧，缺少 /publish-now。");
            return PublishNowResult {
                ok: false,
                source_id: source_id.to_string(),
                revision: String::new(),
                duration_ms: 0,
                status: String::new(),
                message: error.clone(),
                error,
                endpoint,
                skipped: false,
            };
        }

        let Ok(Value::Object(root)) = serde_json::from_str::<Value>(&body) else {
            let error = format!("unit 控制端点响应不是 JSON（HTTP {http_status}）。");
            return PublishNowResult {
                ok: false,
                source_id: source_id.to_string(),
                revision: String::new(),
                duration_ms: 0,
                status: String::new(),
                message: error.clone(),
                error,
                endpoint,
                skipped: false,
            };
        };

        let http_ok = (200..300).contains(&http_status);
        let json_ok = root.get("ok").and_then(Value::as_bool).unwrap_or(true);
        let revision = root
            .get("revision")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let duration_ms = root.get("duration_ms").and_then(Value::as_u64).unwrap_or(0);
        let status = root
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("published")
            .to_string();
        let skipped = root
            .get("skipped")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        if !(http_ok && json_ok) {
            let err_field = root
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let error = if !err_field.is_empty() {
                redact_sensitive(err_field, &[])
            } else if http_ok {
                format!("unit 报告 ok=false（HTTP {http_status}）。")
            } else {
                format!("unit 控制请求失败（HTTP {http_status}）。")
            };
            return PublishNowResult {
                ok: false,
                source_id: source_id.to_string(),
                revision,
                duration_ms,
                status,
                message: error.clone(),
                error,
                endpoint,
                skipped: false,
            };
        }

        let message = PublishNowResult::describe(
            true,
            source_id,
            &revision,
            duration_ms,
            &status,
            "",
            skipped,
        );
        PublishNowResult {
            ok: true,
            source_id: source_id.to_string(),
            revision,
            duration_ms,
            status,
            error: String::new(),
            endpoint,
            skipped,
            message,
        }
    }

    pub async fn get_state(&self, source_id: &str) -> anyhow::Result<Value> {
        self.get_state_with_cancel(source_id, None).await
    }

    pub async fn get_state_with_cancel(
        &self,
        source_id: &str,
        cancel: Option<&CancellationToken>,
    ) -> anyhow::Result<Value> {
        let Some(port) = self.port_for_source(source_id) else {
            anyhow::bail!("{source_id} is not managed by an XBRD service unit.");
        };
        let endpoint = format!("http://127.0.0.1:{port}/state");
        let send = async {
            let resp = self.http.get(&endpoint).send().await?;
            if !resp.status().is_success() {
                anyhow::bail!("HTTP {}", resp.status());
            }
            let text = resp.text().await?;
            let mut val: Value = serde_json::from_str(&text)?;
            redact_unit_json(&mut val);
            Ok(val)
        };
        let http_res = match cancel {
            Some(tok) => tokio::select! {
                _ = tok.cancelled() => anyhow::bail!("请求已取消。"),
                r = tokio::time::timeout(self.timeout, send) => r.unwrap_or_else(|_| Err(anyhow::anyhow!("timeout"))),
            },
            None => tokio::time::timeout(self.timeout, send)
                .await
                .unwrap_or_else(|_| Err(anyhow::anyhow!("timeout"))),
        };
        match http_res {
            Ok(val) => Ok(val),
            Err(_) if cancel.is_some_and(CancellationToken::is_cancelled) => {
                anyhow::bail!("请求已取消。")
            }
            Err(_) => {
                let unit = if source_id == MEM_SOURCE_ID {
                    MEM_UNIT_ID
                } else {
                    CODEX_UNIT_ID
                };
                Ok(inspect_local_unit_status(
                    &self.tool_data_root,
                    unit,
                    SystemTime::now(),
                ))
            }
        }
    }

    fn try_queue_trigger(
        &self,
        source_id: &str,
        now: SystemTime,
        cancel: Option<&CancellationToken>,
    ) -> Option<PublishNowResult> {
        let (unit, trigger_name) = if source_id == MEM_SOURCE_ID {
            (MEM_UNIT_ID, MEM_TRIGGER_FILE)
        } else {
            (CODEX_UNIT_ID, CODEX_TRIGGER_FILE)
        };
        let heartbeat_path = self.tool_data_root.join(format!("{unit}.heartbeat"));
        let trigger_path = self.tool_data_root.join(trigger_name);

        let meta = std::fs::metadata(&heartbeat_path).ok()?;
        if !meta.is_file() || meta.len() > MAX_HEARTBEAT_BYTES {
            return None;
        }
        let text = match std::fs::read_to_string(&heartbeat_path) {
            Ok(t) => t,
            Err(_) => {
                return Some(trigger_error(
                    source_id,
                    trigger_path,
                    "无法读取采集服务心跳或写入触发文件，请检查数据目录权限。",
                ));
            }
        };
        let Ok(Value::Object(hb)) =
            serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}'))
        else {
            return None;
        };
        if hb.get("unit").and_then(Value::as_str) != Some(unit)
            || hb.get("control").and_then(Value::as_str) != Some("trigger-file")
        {
            return None;
        }

        let interval = hb
            .get("intervalSeconds")
            .and_then(|v| v.as_i64())
            .unwrap_or(300)
            .clamp(5, 86_400) as u64;
        // Cap trigger liveness window to 24h + 30s even if heartbeat carries a corrupt huge interval.
        let allowed_age = Duration::from_secs(interval + 30);
        let observed = hb
            .get("observedAt")
            .and_then(Value::as_str)
            .and_then(parse_rfc3339);

        let fresh = match observed {
            Some(obs) => {
                let not_future = obs <= now + Duration::from_secs(30);
                let not_stale = match now.duration_since(obs) {
                    Ok(age) => age <= allowed_age,
                    Err(_) => true,
                };
                not_future && not_stale
            }
            None => false,
        };

        if !fresh {
            return Some(trigger_error(
                source_id,
                heartbeat_path,
                "unit 的触发文件心跳已过期或无效，请先确认服务正在运行。",
            ));
        }

        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Some(trigger_error(source_id, trigger_path, "请求已取消。"));
        }

        if let Err(_) = write_durable_trigger(&trigger_path, now) {
            return Some(trigger_error(
                source_id,
                trigger_path,
                "无法读取采集服务心跳或写入触发文件，请检查数据目录权限。",
            ));
        }

        let endpoint = trigger_path.display().to_string();
        let message =
            PublishNowResult::describe(true, source_id, "", 0, "trigger-queued", "", true);
        Some(PublishNowResult {
            ok: true,
            source_id: source_id.to_string(),
            revision: String::new(),
            duration_ms: 0,
            status: "trigger-queued".to_string(),
            error: String::new(),
            endpoint,
            skipped: true,
            message,
        })
    }
}

fn trigger_error(source_id: &str, path: PathBuf, error: &str) -> PublishNowResult {
    PublishNowResult {
        ok: false,
        source_id: source_id.to_string(),
        revision: String::new(),
        duration_ms: 0,
        status: "unreachable".to_string(),
        error: error.to_string(),
        endpoint: path.display().to_string(),
        skipped: false,
        message: error.to_string(),
    }
}

fn write_durable_trigger(path: &Path, now: SystemTime) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let previous = std::fs::metadata(path).and_then(|m| m.modified()).ok();
    let mut target_time = now;
    if let Some(prev) = previous {
        let min_next = prev + Duration::from_secs(1);
        if target_time <= min_next {
            target_time = min_next;
        }
    }

    let payload = format_iso_utc_micros_offset(target_time);
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(path)?;
    use std::io::Write;
    file.write_all(payload.as_bytes())?;
    file.sync_all()?;
    let (secs, nanos) = unix_nanos(target_time);
    let stamp = if secs >= 0 {
        std::time::UNIX_EPOCH + Duration::new(secs as u64, nanos)
    } else {
        target_time
    };
    file.set_modified(stamp)?;
    file.sync_all()?;
    Ok(())
}

fn read_override_port(env_name: &str, fallback: u16) -> u16 {
    std::env::var(env_name)
        .ok()
        .and_then(|s| s.trim().parse::<u16>().ok())
        .filter(|&p| p > 0)
        .unwrap_or(fallback)
}

fn redact_unit_json(val: &mut Value) {
    if let Some(obj) = val.as_object_mut() {
        for key in ["error", "publisher"] {
            let redacted = obj
                .get(key)
                .and_then(Value::as_str)
                .map(|s| redact_sensitive(s, &[]));
            if let Some(redacted) = redacted {
                obj.insert(key.to_string(), Value::String(redacted));
            }
        }
        if let Some(last) = obj.get_mut("last") {
            redact_unit_json(last);
        }
    }
}

/// Reads and evaluates a local XBRD service unit heartbeat file without spawning any
/// subprocess or touching the network. Computes staleness, pending trigger status,
/// backoff metadata, and redacts any credential-like strings.
pub fn inspect_local_unit_status(
    tool_data_root: &Path,
    unit_id: &str,
    now: SystemTime,
) -> Value {
    let (source_id, primary_trigger, alias_trigger) = match unit_id {
        MEM_UNIT_ID => (MEM_SOURCE_ID, MEM_TRIGGER_FILE, MEM_TRIGGER_ALIAS),
        CODEX_UNIT_ID => (CODEX_SOURCE_ID, CODEX_TRIGGER_FILE, CODEX_TRIGGER_ALIAS),
        _ => ("", "", ""),
    };
    let hb_path = tool_data_root.join(format!("{unit_id}.heartbeat"));
    let Ok(raw) = std::fs::read_to_string(&hb_path) else {
        return json!({
            "unit": unit_id,
            "sourceId": source_id,
            "installedHeartbeat": false,
            "status": "unknown",
            "control": "unknown",
            "stale": true,
            "triggerPending": false,
            "consecutiveFailures": 0,
            "backoffSeconds": 0,
            "nextRetryAt": "",
            "error": "",
        });
    };
    let Ok(Value::Object(mut obj)) =
        serde_json::from_str::<Value>(raw.trim_start_matches('\u{feff}'))
    else {
        return json!({
            "unit": unit_id,
            "sourceId": source_id,
            "installedHeartbeat": true,
            "status": "corrupt-heartbeat",
            "control": "unknown",
            "stale": true,
            "triggerPending": false,
            "consecutiveFailures": 0,
            "backoffSeconds": 0,
            "nextRetryAt": "",
            "error": "heartbeat file is not valid JSON",
        });
    };

    let interval = obj
        .get("intervalSeconds")
        .and_then(Value::as_i64)
        .unwrap_or(300)
        .clamp(5, 86_400) as u64;
    let observed = obj
        .get("observedAt")
        .and_then(Value::as_str)
        .and_then(parse_rfc3339);
    let (age_s, stale) = match observed {
        Some(obs) => match now.duration_since(obs) {
            Ok(age) => (age.as_secs() as i64, age.as_secs() > interval + 30),
            Err(_) => (0, obs > now + Duration::from_secs(30)),
        },
        None => (0, true),
    };
    let trigger_pending = if !primary_trigger.is_empty() {
        let newest = newest_mtime(&[
            tool_data_root.join(primary_trigger),
            tool_data_root.join(alias_trigger),
        ]);
        match (newest, observed) {
            (Some(t), Some(o)) => t > o,
            (Some(_), None) => true,
            _ => false,
        }
    } else {
        false
    };

    for key in ["error", "publisher"] {
        let redacted = obj
            .get(key)
            .and_then(Value::as_str)
            .map(|s| redact_sensitive(s, &[]));
        if let Some(redacted) = redacted {
            obj.insert(key.to_string(), Value::String(redacted));
        }
    }
    obj.entry("unit".to_string())
        .or_insert_with(|| Value::String(unit_id.to_string()));
    obj.insert("sourceId".to_string(), Value::String(source_id.to_string()));
    obj.insert("installedHeartbeat".to_string(), Value::Bool(true));
    obj.insert("ageSeconds".to_string(), json!(age_s));
    obj.insert("stale".to_string(), Value::Bool(stale));
    obj.insert("triggerPending".to_string(), Value::Bool(trigger_pending));
    obj.entry("consecutiveFailures".to_string())
        .or_insert_with(|| json!(0));
    obj.entry("backoffSeconds".to_string())
        .or_insert_with(|| json!(0));
    obj.entry("nextRetryAt".to_string())
        .or_insert_with(|| Value::String(String::new()));
    Value::Object(obj)
}
