//! Public typed callback and trait boundary for dispatching gateway operations into core.
//!
//! The default implementation ([`FailClosedDispatcher`]) fails closed: it reports an empty
//! catalog, refuses all executions with `host-unavailable`, rejects all cancellations, and
//! reports `ping() == false`.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use serde_json::{Map, Value};
use tokio_util::sync::CancellationToken;

use crate::wire::{ControlCommandParameter, ControlInvocationResult, error_codes};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Typed error returned by a [`CoreDispatcher`] or callback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatewayError {
    pub code: String,
    pub message: String,
    pub retryable: bool,
}

impl GatewayError {
    pub fn new(code: impl Into<String>, message: impl Into<String>, retryable: bool) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            retryable,
        }
    }

    pub fn host_unavailable(message: impl Into<String>) -> Self {
        Self::new(error_codes::HOST_UNAVAILABLE, message, true)
    }
}

impl std::fmt::Display for GatewayError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for GatewayError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostToolDescriptor {
    pub tool_id: String,
    pub module_id: String,
    pub title: String,
    pub description: String,
    pub category: String,
    pub state: String,
    pub availability: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostCommandDescriptor {
    pub command_id: String,
    pub module_id: String,
    pub title: String,
    pub subtitle: String,
    pub danger_level: String,
    pub requires_elevation: bool,
    pub supports_progress: bool,
    pub supports_cancellation: bool,
    pub parameters: Vec<ControlCommandParameter>,
    pub constraints: Vec<String>,
    pub execution: Option<Map<String, Value>>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HostCatalog {
    pub tools: Vec<HostToolDescriptor>,
    pub commands: Vec<HostCommandDescriptor>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostExecutionEvent {
    pub invocation_id: String,
    pub command_id: String,
    pub state: String,
    pub message: String,
    pub terminal: bool,
    pub final_response: Option<ControlInvocationResult>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostCancellation {
    pub accepted: bool,
    pub invocation_id: String,
    pub state: String,
    pub message: String,
}

/// Sink for intermediate execution progress events emitted before termination.
#[derive(Clone)]
pub struct EventSink {
    tx: tokio::sync::mpsc::UnboundedSender<HostExecutionEvent>,
}

impl EventSink {
    pub fn new(tx: tokio::sync::mpsc::UnboundedSender<HostExecutionEvent>) -> Self {
        Self { tx }
    }

    /// Sends a progress or state-transition event. Returns `false` if the gateway stopped listening.
    pub fn emit(&self, event: HostExecutionEvent) -> bool {
        self.tx.send(event).is_ok()
    }
}

/// Unified typed request enum for callback-based core dispatch.
#[derive(Debug, Clone)]
pub enum CoreDispatchRequest {
    GetCatalog,
    Execute {
        invocation_id: String,
        command_id: String,
        args: Map<String, Value>,
    },
    Cancel {
        invocation_id: String,
    },
    Ping,
}

/// Unified typed response enum for callback-based core dispatch.
#[derive(Debug, Clone)]
pub enum CoreDispatchResponse {
    Catalog(HostCatalog),
    Execution(Vec<HostExecutionEvent>),
    Cancellation(HostCancellation),
    Ping(bool),
}

/// Typed callback signature for hosts that prefer a single closure over implementing [`CoreDispatcher`].
pub type CoreDispatchCallback = Arc<
    dyn Fn(CoreDispatchRequest, CancellationToken) -> BoxFuture<'static, Result<CoreDispatchResponse, GatewayError>>
        + Send
        + Sync,
>;

/// Narrow boundary between the remote-tool gateway and the local host core.
///
/// Production hosts inject their real core implementation; when none is registered,
/// [`FailClosedDispatcher`] is used so no request can ever execute implicitly.
pub trait CoreDispatcher: Send + Sync + 'static {
    fn get_catalog(
        &self,
        cancel: CancellationToken,
    ) -> BoxFuture<'static, Result<HostCatalog, GatewayError>>;

    fn execute_stream(
        &self,
        invocation_id: String,
        command_id: String,
        args: Map<String, Value>,
        events: EventSink,
        cancel: CancellationToken,
    ) -> BoxFuture<'static, Result<(), GatewayError>>;

    fn cancel(
        &self,
        invocation_id: String,
        cancel: CancellationToken,
    ) -> BoxFuture<'static, Result<HostCancellation, GatewayError>>;

    fn ping(&self, cancel: CancellationToken) -> BoxFuture<'static, bool>;
}

/// Default fail-closed dispatcher used when no host callback has been wired.
#[derive(Debug, Default)]
pub struct FailClosedDispatcher;

impl CoreDispatcher for FailClosedDispatcher {
    fn get_catalog(
        &self,
        _cancel: CancellationToken,
    ) -> BoxFuture<'static, Result<HostCatalog, GatewayError>> {
        Box::pin(async { Err(GatewayError::host_unavailable("核心调度器未连接，默认拒绝。")) })
    }

    fn execute_stream(
        &self,
        _invocation_id: String,
        _command_id: String,
        _args: Map<String, Value>,
        _events: EventSink,
        _cancel: CancellationToken,
    ) -> BoxFuture<'static, Result<(), GatewayError>> {
        Box::pin(async { Err(GatewayError::host_unavailable("核心调度器未连接，拒绝执行。")) })
    }

    fn cancel(
        &self,
        invocation_id: String,
        _cancel: CancellationToken,
    ) -> BoxFuture<'static, Result<HostCancellation, GatewayError>> {
        Box::pin(async move {
            Ok(HostCancellation {
                accepted: false,
                invocation_id,
                state: String::new(),
                message: "核心调度器未连接，无法取消。".to_owned(),
            })
        })
    }

    fn ping(&self, _cancel: CancellationToken) -> BoxFuture<'static, bool> {
        Box::pin(async { false })
    }
}

/// Adapts a [`CoreDispatchCallback`] closure into a [`CoreDispatcher`].
pub struct CallbackDispatcher {
    callback: CoreDispatchCallback,
}

impl CallbackDispatcher {
    pub fn new(callback: CoreDispatchCallback) -> Self {
        Self { callback }
    }
}

impl CoreDispatcher for CallbackDispatcher {
    fn get_catalog(
        &self,
        cancel: CancellationToken,
    ) -> BoxFuture<'static, Result<HostCatalog, GatewayError>> {
        let cb = Arc::clone(&self.callback);
        Box::pin(async move {
            match cb(CoreDispatchRequest::GetCatalog, cancel).await? {
                CoreDispatchResponse::Catalog(catalog) => Ok(catalog),
                _ => Err(GatewayError::host_unavailable("核心调度器返回了不匹配的响应类型。")),
            }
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
        let cb = Arc::clone(&self.callback);
        Box::pin(async move {
            let req = CoreDispatchRequest::Execute {
                invocation_id,
                command_id,
                args,
            };
            match cb(req, cancel).await? {
                CoreDispatchResponse::Execution(items) => {
                    for item in items {
                        if !events.emit(item) {
                            break;
                        }
                    }
                    Ok(())
                }
                _ => Err(GatewayError::host_unavailable("核心调度器返回了不匹配的响应类型。")),
            }
        })
    }

    fn cancel(
        &self,
        invocation_id: String,
        cancel: CancellationToken,
    ) -> BoxFuture<'static, Result<HostCancellation, GatewayError>> {
        let cb = Arc::clone(&self.callback);
        Box::pin(async move {
            match cb(CoreDispatchRequest::Cancel { invocation_id }, cancel).await? {
                CoreDispatchResponse::Cancellation(cancellation) => Ok(cancellation),
                _ => Err(GatewayError::host_unavailable("核心调度器返回了不匹配的响应类型。")),
            }
        })
    }

    fn ping(&self, cancel: CancellationToken) -> BoxFuture<'static, bool> {
        let cb = Arc::clone(&self.callback);
        Box::pin(async move {
            matches!(
                cb(CoreDispatchRequest::Ping, cancel).await,
                Ok(CoreDispatchResponse::Ping(true))
            )
        })
    }
}
