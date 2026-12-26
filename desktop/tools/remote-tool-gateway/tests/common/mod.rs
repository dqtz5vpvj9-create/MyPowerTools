#![allow(dead_code)]

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mpt_remote_tool_gateway::{
    BoxFuture, CoreDispatcher, EventSink, GatewayError, HostCancellation, HostCatalog,
    HostCommandDescriptor, HostExecutionEvent, HostToolDescriptor, InMemorySecretStore,
    RemoteToolGatewayOptions, RemoteToolGatewayService, wire::ControlInvocationResult,
};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_util::sync::CancellationToken;

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

pub struct TempDir {
    path: PathBuf,
}

impl TempDir {
    pub fn new(prefix: &str) -> Self {
        let id = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("mpt-rtg-rust-{prefix}-{pid}-{id}"));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

pub type ExecFn = Arc<
    dyn Fn(String, String, Map<String, Value>, EventSink, CancellationToken) -> BoxFuture<'static, Result<(), GatewayError>>
        + Send
        + Sync,
>;

pub type CancelFn = Arc<dyn Fn(String) -> Result<HostCancellation, GatewayError> + Send + Sync>;

#[derive(Default)]
struct FakeInner {
    tools: Vec<HostToolDescriptor>,
    commands: Vec<HostCommandDescriptor>,
    exec_count: usize,
    cancellations: Vec<String>,
    exec_handler: Option<ExecFn>,
    cancel_handler: Option<CancelFn>,
    catalog_gate: Option<(CancellationToken, CancellationToken)>, // (entered, release)
    cancel_gate: Option<(CancellationToken, CancellationToken)>,  // (entered, release)
    ping_ok: bool,
}

#[derive(Clone)]
pub struct FakeDispatcher {
    inner: Arc<Mutex<FakeInner>>,
}

impl Default for FakeDispatcher {
    fn default() -> Self {
        Self::new()
    }
}

impl FakeDispatcher {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(FakeInner {
                ping_ok: true,
                ..FakeInner::default()
            })),
        }
    }

    pub fn with_tool(&self, tool_id: &str, module_id: &str, title: &str) -> &Self {
        let mut guard = self.inner.lock().unwrap();
        guard.tools.push(HostToolDescriptor {
            tool_id: tool_id.to_owned(),
            module_id: module_id.to_owned(),
            title: title.to_owned(),
            description: format!("{title} 描述"),
            category: "Tools".to_owned(),
            state: "ready".to_owned(),
            availability: "available".to_owned(),
        });
        self
    }

    pub fn with_command(&self, cmd: HostCommandDescriptor) -> &Self {
        self.inner.lock().unwrap().commands.push(cmd);
        self
    }

    pub fn with_simple_command(&self, command_id: &str, module_id: &str, title: &str) -> &Self {
        self.with_command(make_command(command_id, module_id, title, "", false, &[], None))
    }

    pub fn set_exec_handler(&self, handler: ExecFn) {
        self.inner.lock().unwrap().exec_handler = Some(handler);
    }

    pub fn set_cancel_handler(&self, handler: CancelFn) {
        self.inner.lock().unwrap().cancel_handler = Some(handler);
    }

    pub fn set_catalog_gate(&self) -> (CancellationToken, CancellationToken) {
        let entered = CancellationToken::new();
        let release = CancellationToken::new();
        self.inner.lock().unwrap().catalog_gate = Some((entered.clone(), release.clone()));
        (entered, release)
    }

    pub fn clear_catalog_gate(&self) {
        self.inner.lock().unwrap().catalog_gate = None;
    }

    pub fn set_cancel_gate(&self) -> (CancellationToken, CancellationToken) {
        let entered = CancellationToken::new();
        let release = CancellationToken::new();
        self.inner.lock().unwrap().cancel_gate = Some((entered.clone(), release.clone()));
        (entered, release)
    }

    pub fn clear_cancel_gate(&self) {
        self.inner.lock().unwrap().cancel_gate = None;
    }

    pub fn exec_count(&self) -> usize {
        self.inner.lock().unwrap().exec_count
    }

    pub fn cancellations(&self) -> Vec<String> {
        self.inner.lock().unwrap().cancellations.clone()
    }
}

impl CoreDispatcher for FakeDispatcher {
    fn get_catalog(
        &self,
        cancel: CancellationToken,
    ) -> BoxFuture<'static, Result<HostCatalog, GatewayError>> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move {
            let gate = inner.lock().unwrap().catalog_gate.clone();
            if let Some((entered, release)) = gate {
                entered.cancel();
                tokio::select! {
                    _ = release.cancelled() => {}
                    _ = cancel.cancelled() => {
                        return Err(GatewayError::host_unavailable("catalog cancelled"));
                    }
                }
            }
            let guard = inner.lock().unwrap();
            Ok(HostCatalog {
                tools: guard.tools.clone(),
                commands: guard.commands.clone(),
            })
        })
    }

    fn execute_stream(
        &self,
        invocation_id: String,
        command_id: String,
        args: Map<String, Value>,
        events: EventSink,
        cancel: CancellationToken,
    ) -> BoxFuture<'static, Result<(), GatewayError>> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move {
            let handler = {
                let mut guard = inner.lock().unwrap();
                guard.exec_count += 1;
                guard.exec_handler.clone()
            };
            if let Some(h) = handler {
                return h(invocation_id, command_id, args, events, cancel).await;
            }
            events.emit(HostExecutionEvent {
                invocation_id: invocation_id.clone(),
                command_id,
                state: "succeeded".to_owned(),
                message: "完成。".to_owned(),
                terminal: true,
                final_response: Some(ControlInvocationResult {
                    invocation_id,
                    state: "succeeded".to_owned(),
                    summary: "完成。".to_owned(),
                    log_cursor: String::new(),
                    error_code: String::new(),
                    error_message: String::new(),
                    retryable: false,
                    error_details: None,
                }),
            });
            Ok(())
        })
    }

    fn cancel(
        &self,
        invocation_id: String,
        _cancel: CancellationToken,
    ) -> BoxFuture<'static, Result<HostCancellation, GatewayError>> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move {
            let (gate, handler) = {
                let mut guard = inner.lock().unwrap();
                guard.cancellations.push(invocation_id.clone());
                (guard.cancel_gate.clone(), guard.cancel_handler.clone())
            };
            if let Some((entered, release)) = gate {
                entered.cancel();
                release.cancelled().await;
            }
            if let Some(h) = handler {
                return h(invocation_id);
            }
            Ok(HostCancellation {
                accepted: true,
                invocation_id,
                state: "cancelling".to_owned(),
                message: "运行时已接受取消。".to_owned(),
            })
        })
    }

    fn ping(&self, _cancel: CancellationToken) -> BoxFuture<'static, bool> {
        let ok = self.inner.lock().unwrap().ping_ok;
        Box::pin(async move { ok })
    }
}

pub fn make_command(
    command_id: &str,
    module_id: &str,
    title: &str,
    danger_level: &str,
    requires_elevation: bool,
    constraints: &[&str],
    execution: Option<Map<String, Value>>,
) -> HostCommandDescriptor {
    HostCommandDescriptor {
        command_id: command_id.to_owned(),
        module_id: module_id.to_owned(),
        title: title.to_owned(),
        subtitle: module_id.to_owned(),
        danger_level: danger_level.to_owned(),
        requires_elevation,
        supports_progress: false,
        supports_cancellation: true,
        parameters: Vec::new(),
        constraints: constraints.iter().map(|s| (*s).to_owned()).collect(),
        execution,
    }
}

pub struct GatewayHarness {
    pub temp: TempDir,
    pub bridge: FakeDispatcher,
    pub secrets: Arc<InMemorySecretStore>,
    pub service: Arc<RemoteToolGatewayService>,
}

impl GatewayHarness {
    pub async fn start(start_listener: bool) -> Self {
        Self::start_with_bridge(FakeDispatcher::new(), start_listener).await
    }

    pub async fn start_with_bridge(bridge: FakeDispatcher, start_listener: bool) -> Self {
        let temp = TempDir::new("gateway");
        let secrets = Arc::new(InMemorySecretStore::new());
        let service = Arc::new(RemoteToolGatewayService::new(
            temp.path(),
            secrets.clone(),
            Arc::new(bridge.clone()),
            RemoteToolGatewayOptions {
                module_id: "remote-tool-gateway".to_owned(),
                device_name: "测试电脑".to_owned(),
                platform: "windows".to_owned(),
                inspection_timeout: Duration::from_secs(8),
                default_port: 49541,
                allow_loopback_transport: true,
                local_addresses_override: None,
            },
        ));
        service.initialize().await.expect("init gateway");
        if start_listener {
            service
                .start_listener("127.0.0.1", 0)
                .await
                .expect("start loopback listener");
        }
        Self {
            temp,
            bridge,
            secrets,
            service,
        }
    }

    pub async fn port(&self) -> u16 {
        self.service.listener_port().await
    }

    pub async fn grant(
        &self,
        device_name: &str,
        command_ids: &[&str],
        allow_elevated: bool,
    ) -> (String, String, String) {
        let cmds: Vec<String> = command_ids.iter().map(|s| (*s).to_owned()).collect();
        let created = self
            .service
            .create_grant(device_name, &cmds, allow_elevated)
            .await
            .expect("create grant");
        let grant_id = created["grantId"].as_str().unwrap().to_owned();
        let code = created["code"].as_str().unwrap().to_owned();
        let token = self
            .service
            .grants
            .read_token(&grant_id)
            .await
            .unwrap()
            .unwrap();
        (grant_id, token, code)
    }

    pub async fn get(&self, token: &str, path: &str) -> HttpReply {
        let port = self.port().await;
        http_request(port, "GET", path, token, "").await
    }

    pub async fn post(&self, token: &str, path: &str, body: &str) -> HttpReply {
        let port = self.port().await;
        http_request(port, "POST", path, token, body).await
    }

    pub async fn submit(&self, token: &str, invocation_id: &str, command_id: &str, args: Value) -> HttpReply {
        let body = json!({
            "invocationId": invocation_id,
            "commandId": command_id,
            "args": args,
        })
        .to_string();
        self.post(token, "/mpt-control/v1/invocations", &body).await
    }

    pub async fn shutdown(&self) {
        self.service.shutdown().await;
    }
}

#[derive(Debug, Clone)]
pub struct HttpReply {
    pub status: u16,
    pub headers: HashMap<String, String>,
    pub body: String,
}

impl HttpReply {
    pub fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or_else(|e| {
            panic!("expected valid JSON (status={}): {e}\nbody={}", self.status, self.body)
        })
    }

    pub fn error_code(&self) -> String {
        self.json()["error"]["code"]
            .as_str()
            .unwrap_or("")
            .to_owned()
    }
}

pub async fn http_request(
    port: u16,
    method: &str,
    path: &str,
    token: &str,
    body: &str,
) -> HttpReply {
    let mut raw = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n",
        body.len()
    );
    if !token.is_empty() {
        raw.push_str(&format!("Authorization: Bearer {token}\r\n"));
    }
    raw.push_str("\r\n");
    raw.push_str(body);
    send_raw_http(port, raw.as_bytes()).await
}

pub async fn send_raw_http(port: u16, bytes: &[u8]) -> HttpReply {
    let mut stream = TcpStream::connect(("127.0.0.1", port))
        .await
        .expect("connect loopback");
    let _ = stream.write_all(bytes).await;
    let _ = stream.flush().await;
    let mut buf = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut buf))
        .await
        .expect("read http response timeout");
    let text = String::from_utf8_lossy(&buf);
    let Some((head, body)) = text.split_once("\r\n\r\n") else {
        panic!("malformed HTTP response: {text:?}");
    };
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
    }
    HttpReply {
        status,
        headers,
        body: body.to_owned(),
    }
}

pub fn long_running_exec() -> ExecFn {
    Arc::new(|invocation_id, command_id, _args, events, cancel| {
        Box::pin(async move {
            events.emit(HostExecutionEvent {
                invocation_id: invocation_id.clone(),
                command_id: command_id.clone(),
                state: "running".to_owned(),
                message: "正在执行。".to_owned(),
                terminal: false,
                final_response: None,
            });
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(30)) => {}
                _ = cancel.cancelled() => {
                    events.emit(HostExecutionEvent {
                        invocation_id: invocation_id.clone(),
                        command_id,
                        state: "cancelled".to_owned(),
                        message: "调用已取消。".to_owned(),
                        terminal: true,
                        final_response: Some(ControlInvocationResult {
                            invocation_id,
                            state: "cancelled".to_owned(),
                            summary: String::new(),
                            log_cursor: String::new(),
                            error_code: "cancelled".to_owned(),
                            error_message: "调用已取消。".to_owned(),
                            retryable: true,
                            error_details: None,
                        }),
                    });
                }
            }
            Ok(())
        })
    })
}

pub fn never_ending_no_terminal_exec() -> ExecFn {
    Arc::new(|invocation_id, command_id, _args, events, cancel| {
        Box::pin(async move {
            events.emit(HostExecutionEvent {
                invocation_id,
                command_id,
                state: "running".to_owned(),
                message: "正在执行。".to_owned(),
                terminal: false,
                final_response: None,
            });
            cancel.cancelled().await;
            Ok(())
        })
    })
}

pub async fn wait_for_terminal(
    harness: &GatewayHarness,
    token: &str,
    invocation_id: &str,
    timeout: Duration,
) -> Value {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut last = Value::Null;
    while tokio::time::Instant::now() < deadline {
        let reply = harness
            .get(token, &format!("/mpt-control/v1/invocations/{invocation_id}"))
            .await;
        if reply.status == 200 {
            last = reply.json();
            if last["terminal"].as_bool() == Some(true) {
                return last;
            }
        } else if reply.status == 401
            && let Some(rec) = harness.service.invocations.find(invocation_id)
            && rec.snapshot().terminal
        {
            return rec.to_wire().to_json();
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("invocation {invocation_id} never reached terminal state; last={last}");
}
