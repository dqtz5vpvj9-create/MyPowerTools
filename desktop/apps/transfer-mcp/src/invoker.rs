//! Per-request Runner HostControl IPC invocation, subscription accounting,
//! cancellation propagation, and MCP `CallToolResult` packaging.

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use mpt_protocol::host::host_control_client::HostControlClient;
use mpt_protocol::host::{ExecuteCommandRequest, HostEvent, HostEventsRequest};
use mpt_protocol::{
    AuthTokenStore, BearerTokenClientInterceptor, connect, default_host_control_endpoint,
    json_to_struct,
};
use serde_json::{Value, json};
use tokio::sync::watch;
use tonic::Streaming;
use tonic::transport::Channel;

use crate::cli;
use crate::config::ENDPOINT_ENV;

/// Default bounded grace window for already-dispatched mutating Runner commands.
pub const DEFAULT_MUTATING_GRACE_TIMEOUT: Duration = Duration::from_secs(60);

const READ_ONLY_COMMANDS: &[&str] = &[
    "file-transfer.inspect",
    "file-transfer.assistant.inspect",
    "file-transfer.assistant.devices",
    "file-transfer.cloud.accounts.inspect",
    "file-transfer.drop.list",
];

static INVOCATION_SEQ: AtomicU64 = AtomicU64::new(1);

/// Boxed `Send` future alias used to keep invoker traits object-safe without extra crates.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Cooperative cancellation signal backed by a `tokio::sync::watch` channel.
#[derive(Clone)]
pub struct CancelSignal {
    tx: Arc<watch::Sender<bool>>,
    rx: watch::Receiver<bool>,
}

impl Default for CancelSignal {
    fn default() -> Self {
        Self::new()
    }
}

impl CancelSignal {
    pub fn new() -> Self {
        let (tx, rx) = watch::channel(false);
        Self {
            tx: Arc::new(tx),
            rx,
        }
    }

    /// Creates a child signal that is cancelled when either `self` or the child is cancelled.
    ///
    /// Automatically stops waiting once all clones of the returned child signal are dropped.
    pub fn child(&self) -> Self {
        let child = Self::new();
        if self.is_cancelled() {
            child.cancel();
            return child;
        }
        let mut parent_rx = self.rx.clone();
        let child_tx = child.tx.clone();
        tokio::spawn(async move {
            tokio::select! {
                _ = parent_rx.wait_for(|v| *v) => {
                    let _ = child_tx.send(true);
                }
                () = child_tx.closed() => {}
            }
        });
        child
    }

    /// Creates a signal that automatically fires after `duration`.
    ///
    /// Automatically releases its timer once all clones of the returned signal are dropped.
    pub fn with_timeout(duration: Duration) -> Self {
        let signal = Self::new();
        let tx = signal.tx.clone();
        tokio::spawn(async move {
            tokio::select! {
                () = tokio::time::sleep(duration) => {
                    let _ = tx.send(true);
                }
                () = tx.closed() => {}
            }
        });
        signal
    }

    pub fn cancel(&self) {
        let _ = self.tx.send(true);
    }

    pub fn is_cancelled(&self) -> bool {
        *self.rx.borrow()
    }

    pub async fn cancelled(&self) {
        let mut rx = self.rx.clone();
        let _ = rx.wait_for(|v| *v).await;
    }
}

/// Errors produced by [`TransferInvoker`] implementations and [`TransferAccess`].
#[derive(Debug, Clone)]
pub enum InvokerError {
    Cancelled,
    Timeout(String),
    Command(String),
    Transport(String),
}

impl fmt::Display for InvokerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => f.write_str("Operation was cancelled."),
            Self::Timeout(msg) | Self::Command(msg) | Self::Transport(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for InvokerError {}

/// Active subscription yielding `true` whenever assistant state may have changed.
pub trait EventSubscription: Send {
    fn next_event<'a>(
        &'a mut self,
        cancel: CancelSignal,
    ) -> BoxFuture<'a, Result<Option<bool>, InvokerError>>;
}

/// Object-safe abstraction over Runner HostControl command execution and events.
pub trait TransferInvoker: Send + Sync {
    fn invoke<'a>(
        &'a self,
        command: &'a str,
        args: Value,
        cancel: CancelSignal,
    ) -> BoxFuture<'a, Result<Value, InvokerError>>;

    fn subscribe_events<'a>(
        &'a self,
        cancel: CancelSignal,
    ) -> BoxFuture<'a, Result<Box<dyn EventSubscription>, InvokerError>>;
}

/// Factory returning a request-scoped [`TransferInvoker`] per MCP tool invocation.
pub type InvokerFactory =
    Arc<dyn Fn() -> BoxFuture<'static, Result<Arc<dyn TransferInvoker>, InvokerError>> + Send + Sync>;

/// Structured MCP `tools/call` payload matching `ModelContextProtocol.Protocol.CallToolResult`.
#[derive(Debug, Clone, PartialEq)]
pub struct CallToolResult {
    pub is_error: bool,
    pub text: String,
    pub structured_content: Value,
}

impl CallToolResult {
    /// Builds a JSON-RPC `tools/call` result object.
    pub fn to_mcp_json(&self) -> Value {
        json!({
            "isError": self.is_error,
            "content": [{ "type": "text", "text": self.text }],
            "structuredContent": self.structured_content,
        })
    }

    /// Wraps a failure message into an `isError: true` structured payload.
    pub fn failure(code: &str, message: &str) -> Self {
        let payload = json!({
            "ok": false,
            "error": {
                "code": code,
                "message": message,
            }
        });
        Self {
            is_error: true,
            text: payload.to_string(),
            structured_content: payload,
        }
    }
}

/// Returns `true` for the exact read-only commands allowed to abort immediately on disconnect.
pub fn is_read_only_command(command: &str) -> bool {
    READ_ONLY_COMMANDS.contains(&command)
}

/// Request-scoped access facade tracking active calls and event subscriptions.
pub struct TransferAccess {
    active_calls: Arc<AtomicI64>,
    active_subscriptions: Arc<AtomicI64>,
    mutating_grace_timeout: Duration,
    factory: InvokerFactory,
}

impl TransferAccess {
    /// Constructs a production facade connecting to Runner HostControl per request.
    pub fn from_env() -> Self {
        let factory: InvokerFactory = Arc::new(|| {
            Box::pin(async {
                let auth = AuthTokenStore::host_control()
                    .try_read_token(None)
                    .filter(|t| !t.is_empty())
                    .ok_or_else(|| {
                        InvokerError::Transport("Runner authentication token is missing.".to_owned())
                    })?;
                let address = std::env::var(ENDPOINT_ENV)
                    .ok()
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(default_host_control_endpoint);
                let invoker = HostControlInvoker::connect(&address, auth).await?;
                Ok(Arc::new(invoker) as Arc<dyn TransferInvoker>)
            })
        });
        Self {
            active_calls: Arc::new(AtomicI64::new(0)),
            active_subscriptions: Arc::new(AtomicI64::new(0)),
            mutating_grace_timeout: DEFAULT_MUTATING_GRACE_TIMEOUT,
            factory,
        }
    }

    /// Constructs a facade backed by an explicit factory (used by deterministic tests).
    pub fn with_factory(factory: InvokerFactory) -> Self {
        Self {
            active_calls: Arc::new(AtomicI64::new(0)),
            active_subscriptions: Arc::new(AtomicI64::new(0)),
            mutating_grace_timeout: DEFAULT_MUTATING_GRACE_TIMEOUT,
            factory,
        }
    }

    /// Overrides the bounded grace timeout for mutating commands (used by tests).
    pub fn with_mutating_grace_timeout(mut self, timeout: Duration) -> Self {
        self.mutating_grace_timeout = timeout;
        self
    }

    pub fn active_calls(&self) -> i64 {
        self.active_calls.load(Ordering::Acquire)
    }

    pub fn active_subscriptions(&self) -> i64 {
        self.active_subscriptions.load(Ordering::Acquire)
    }

    /// Executes one transfer CLI invocation using a fresh request-owned IPC invoker.
    pub async fn call(
        &self,
        args: &[String],
        cancel: CancelSignal,
    ) -> Result<CallToolResult, InvokerError> {
        let _call_guard = CounterGuard::increment(self.active_calls.clone());
        if cancel.is_cancelled() {
            return Err(InvokerError::Cancelled);
        }

        let inner = (self.factory)().await?;
        let request_invoker = RequestInvoker {
            inner,
            active_subscriptions: self.active_subscriptions.clone(),
            mutating_grace_timeout: self.mutating_grace_timeout,
        };

        let outcome = cli::run_with_invoker(args, &request_invoker, cancel.clone()).await?;
        if cancel.is_cancelled() {
            return Err(InvokerError::Cancelled);
        }

        let raw_output = outcome.stdout.trim_end_matches(['\r', '\n']);
        if !raw_output.trim().is_empty()
            && let Ok(structured) = serde_json::from_str::<Value>(raw_output)
        {
            return Ok(CallToolResult {
                is_error: outcome.exit_code != 0,
                text: outcome.stdout,
                structured_content: structured,
            });
        }

        let diag = outcome.stderr.trim();
        let fallback_message = if !diag.is_empty() {
            diag
        } else if raw_output.trim().is_empty() {
            "Transfer command produced no output."
        } else {
            "Transfer command returned non-JSON output."
        };
        Ok(CallToolResult::failure("invalid_output", fallback_message))
    }
}

struct CounterGuard(Arc<AtomicI64>);

impl CounterGuard {
    fn increment(counter: Arc<AtomicI64>) -> Self {
        counter.fetch_add(1, Ordering::AcqRel);
        Self(counter)
    }
}

impl Drop for CounterGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

struct RequestInvoker {
    inner: Arc<dyn TransferInvoker>,
    active_subscriptions: Arc<AtomicI64>,
    mutating_grace_timeout: Duration,
}

impl TransferInvoker for RequestInvoker {
    fn invoke<'a>(
        &'a self,
        command: &'a str,
        args: Value,
        cancel: CancelSignal,
    ) -> BoxFuture<'a, Result<Value, InvokerError>> {
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err(InvokerError::Cancelled);
            }
            if is_read_only_command(command) {
                self.inner.invoke(command, args, cancel).await
            } else {
                // Once dispatched, a mutating Runner command should finish without abrupt
                // transport cancellation interrupting an accepted send, while staying bounded.
                let grace = CancelSignal::with_timeout(self.mutating_grace_timeout);
                self.inner.invoke(command, args, grace).await
            }
        })
    }

    fn subscribe_events<'a>(
        &'a self,
        cancel: CancelSignal,
    ) -> BoxFuture<'a, Result<Box<dyn EventSubscription>, InvokerError>> {
        Box::pin(async move {
            let guard = CounterGuard::increment(self.active_subscriptions.clone());
            let inner = self.inner.subscribe_events(cancel).await?;
            Ok(Box::new(CountingSubscription {
                inner,
                _guard: guard,
            }) as Box<dyn EventSubscription>)
        })
    }
}

struct CountingSubscription {
    inner: Box<dyn EventSubscription>,
    _guard: CounterGuard,
}

impl EventSubscription for CountingSubscription {
    fn next_event<'a>(
        &'a mut self,
        cancel: CancelSignal,
    ) -> BoxFuture<'a, Result<Option<bool>, InvokerError>> {
        self.inner.next_event(cancel)
    }
}

/// Real Runner HostControl gRPC client backed by [`mpt_protocol`] OS-native IPC.
pub struct HostControlInvoker {
    channel: Channel,
    auth: BearerTokenClientInterceptor,
}

impl HostControlInvoker {
    pub async fn connect(address: &str, auth_token: String) -> Result<Self, InvokerError> {
        let channel = connect(address)
            .await
            .map_err(|err| InvokerError::Transport(err.to_string()))?;
        let auth = BearerTokenClientInterceptor::host_control(auth_token);
        Ok(Self { channel, auth })
    }
}

fn next_invocation_id() -> String {
    let seq = INVOCATION_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("transfer-mcp-{}-{nanos}-{seq}", std::process::id())
}

impl TransferInvoker for HostControlInvoker {
    fn invoke<'a>(
        &'a self,
        command: &'a str,
        args: Value,
        cancel: CancelSignal,
    ) -> BoxFuture<'a, Result<Value, InvokerError>> {
        let mut client = HostControlClient::with_interceptor(self.channel.clone(), self.auth.clone());
        let command = command.to_owned();
        Box::pin(async move {
            let request = ExecuteCommandRequest {
                invocation_id: next_invocation_id(),
                command_id: command,
                args: Some(json_to_struct(&args)),
            };
            let rpc = client.execute_command(request);
            let response = tokio::select! {
                res = rpc => res.map_err(|status| InvokerError::Transport(status.to_string()))?,
                () = cancel.cancelled() => return Err(InvokerError::Cancelled),
            }
            .into_inner();

            if response.state != "succeeded" {
                let message = if response.error_message.is_empty() {
                    response.summary
                } else {
                    response.error_message
                };
                return Err(InvokerError::Command(message));
            }

            if response.summary.trim().is_empty() {
                return Ok(json!({}));
            }
            serde_json::from_str::<Value>(&response.summary)
                .map_err(|err| InvokerError::Command(format!("Invalid command JSON summary: {err}")))
        })
    }

    fn subscribe_events<'a>(
        &'a self,
        cancel: CancelSignal,
    ) -> BoxFuture<'a, Result<Box<dyn EventSubscription>, InvokerError>> {
        let mut client = HostControlClient::with_interceptor(self.channel.clone(), self.auth.clone());
        Box::pin(async move {
            let request = HostEventsRequest { last_event_seq: 0 };
            let rpc = client.subscribe_host_events(request);
            let stream = tokio::select! {
                res = rpc => res.map_err(|status| InvokerError::Transport(status.to_string()))?,
                () = cancel.cancelled() => return Err(InvokerError::Cancelled),
            }
            .into_inner();
            Ok(Box::new(HostEventSubscription { stream }) as Box<dyn EventSubscription>)
        })
    }
}

struct HostEventSubscription {
    stream: Streaming<HostEvent>,
}

impl EventSubscription for HostEventSubscription {
    fn next_event<'a>(
        &'a mut self,
        cancel: CancelSignal,
    ) -> BoxFuture<'a, Result<Option<bool>, InvokerError>> {
        Box::pin(async move {
            loop {
                let evt = tokio::select! {
                    res = self.stream.message() => {
                        res.map_err(|status| InvokerError::Transport(status.to_string()))?
                    }
                    () = cancel.cancelled() => return Err(InvokerError::Cancelled),
                };
                let Some(evt) = evt else {
                    return Ok(None);
                };
                // Ignore command lifecycle events triggered by our own inspect calls so
                // idle waits never enter an inspect/event feedback loop.
                if evt.source_id == "file-transfer" && evt.r#type == "file-transfer.assistant.changed"
                {
                    return Ok(Some(true));
                }
            }
        })
    }
}
