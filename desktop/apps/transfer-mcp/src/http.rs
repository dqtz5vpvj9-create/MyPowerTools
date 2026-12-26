//! Loopback HTTP/1.1 server enforcing strict `Origin`, `Host`, and constant-time
//! `Authorization: Bearer` checks on every route (`/health` and `/mcp`).

use std::convert::Infallible;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;

use anyhow::{Context, Result};
use http_body_util::{BodyExt, Full, LengthLimitError, Limited};
use hyper::body::{Bytes, Incoming};
use hyper::header::{ACCEPT, ALLOW, AUTHORIZATION, CONTENT_TYPE, HOST, ORIGIN};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use mpt_protocol::token_equals;
use serde_json::{Value, json};
use tokio::net::TcpListener;

use crate::invoker::{CancelSignal, TransferAccess};
use crate::mcp::{self, McpHttpOutcome};

/// Maximum accepted HTTP request body size for `/mcp` (4 MiB).
pub const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;

/// Binds strictly to `127.0.0.1:<port>`.
pub async fn bind_loopback(port: u16) -> Result<TcpListener> {
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    TcpListener::bind(addr)
        .await
        .with_context(|| format!("Failed to bind transfer MCP server on {addr}."))
}

/// Serves HTTP/1.1 requests on `listener` until `shutdown` fires.
pub async fn serve_listener(
    listener: TcpListener,
    secret: String,
    access: Arc<TransferAccess>,
    shutdown: CancelSignal,
) -> Result<()> {
    let expected_auth = Arc::<str>::from(format!("Bearer {secret}"));
    loop {
        let (stream, _peer) = tokio::select! {
            accepted = listener.accept() => accepted?,
            () = shutdown.cancelled() => return Ok(()),
        };
        let io = TokioIo::new(stream);
        let auth = expected_auth.clone();
        let access = access.clone();
        let service = service_fn(move |req: Request<Incoming>| {
            let auth = auth.clone();
            let access = access.clone();
            async move { Ok::<_, Infallible>(handle_request(req, &auth, &access).await) }
        });
        tokio::spawn(async move {
            let _ = http1::Builder::new().serve_connection(io, service).await;
        });
    }
}

/// Checks whether a `Host` header value strictly names `127.0.0.1` (optionally with a valid port).
pub fn is_valid_loopback_host(host: &str) -> bool {
    if host == "127.0.0.1" {
        return true;
    }
    let Some(port_str) = host.strip_prefix("127.0.0.1:") else {
        return false;
    };
    if port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    port_str.parse::<u16>().is_ok_and(|p| p > 0)
}

fn prefers_sse_only(req: &Request<Incoming>) -> bool {
    let Some(accept) = req.headers().get(ACCEPT).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let mut wants_sse = false;
    let mut accepts_json = false;
    for part in accept.split(',') {
        let media = part.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
        if media == "text/event-stream" {
            wants_sse = true;
        } else if media == "application/json" || media == "*/*" || media == "application/*" {
            accepts_json = true;
        }
    }
    wants_sse && !accepts_json
}

fn empty_status(status: StatusCode) -> Response<Full<Bytes>> {
    Response::builder()
        .status(status)
        .body(Full::new(Bytes::new()))
        .expect("valid empty response")
}

fn json_response(status: StatusCode, value: &Value) -> Response<Full<Bytes>> {
    let body = value.to_string();
    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, "application/json")
        .body(Full::new(Bytes::from(body)))
        .expect("valid JSON response")
}

fn sse_response(value: &Value) -> Response<Full<Bytes>> {
    let body = format!("event: message\ndata: {value}\n\n");
    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, "text/event-stream")
        .body(Full::new(Bytes::from(body)))
        .expect("valid SSE response")
}

struct CancelOnDrop(CancelSignal);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

async fn handle_request(
    req: Request<Incoming>,
    expected_auth: &str,
    access: &TransferAccess,
) -> Response<Full<Bytes>> {
    // Reject browser origins and DNS aliases even on loopback.
    if req.headers().contains_key(ORIGIN) {
        return empty_status(StatusCode::FORBIDDEN);
    }

    let mut host_values = req.headers().get_all(HOST).iter();
    let Some(host_header) = host_values.next() else {
        return empty_status(StatusCode::FORBIDDEN);
    };
    if host_values.next().is_some() {
        return empty_status(StatusCode::FORBIDDEN);
    }
    let Ok(host_str) = host_header.to_str() else {
        return empty_status(StatusCode::FORBIDDEN);
    };
    if !is_valid_loopback_host(host_str) {
        return empty_status(StatusCode::FORBIDDEN);
    }

    let mut auth_values = req.headers().get_all(AUTHORIZATION).iter();
    let supplied_auth = match (auth_values.next(), auth_values.next()) {
        (Some(val), None) => val.to_str().ok(),
        _ => None,
    };
    if !token_equals(expected_auth, supplied_auth) {
        return empty_status(StatusCode::UNAUTHORIZED);
    }

    let path = req.uri().path();
    match (req.method(), path) {
        (&Method::GET, "/health") => json_response(
            StatusCode::OK,
            &json!({
                "status": "ready",
                "activeCalls": access.active_calls(),
                "activeSubscriptions": access.active_subscriptions(),
                "sessions": 0,
                "processId": std::process::id(),
            }),
        ),
        (&Method::POST, "/mcp") => {
            let sse_only = prefers_sse_only(&req);
            let collected = match Limited::new(req.into_body(), MAX_BODY_BYTES).collect().await {
                Ok(c) => c.to_bytes(),
                Err(err) => {
                    let status = if err.downcast_ref::<LengthLimitError>().is_some() {
                        StatusCode::PAYLOAD_TOO_LARGE
                    } else {
                        StatusCode::BAD_REQUEST
                    };
                    return empty_status(status);
                }
            };

            let req_cancel = CancelSignal::new();
            let _cancel_guard = CancelOnDrop(req_cancel.clone());
            match mcp::handle_bytes(&collected, access, req_cancel).await {
                McpHttpOutcome::Accepted => empty_status(StatusCode::ACCEPTED),
                McpHttpOutcome::ParseError(err) => json_response(StatusCode::BAD_REQUEST, &err),
                McpHttpOutcome::Json(val) => {
                    if sse_only {
                        sse_response(&val)
                    } else {
                        json_response(StatusCode::OK, &val)
                    }
                }
            }
        }
        (&Method::GET | &Method::DELETE, "/mcp") => Response::builder()
            .status(StatusCode::METHOD_NOT_ALLOWED)
            .header(ALLOW, "POST")
            .body(Full::new(Bytes::new()))
            .expect("valid 405 response"),
        _ => empty_status(StatusCode::NOT_FOUND),
    }
}
