//! Bounded HTTP/1.1 TCP listener for `/mpt-control/v1`.
//!
//! Parity with `RemoteToolGateway.Core.ControlHttpListener`:
//! - One request per connection (`Connection: close`).
//! - Connection budget of 8 concurrent handlers (excess receive `503 busy`).
//! - 20-second request deadline; 5-second busy write timeout.
//! - Header cap 16 KiB / 64 headers; path cap 512 bytes (rejects `%` and `..`); body cap 64 KiB.
//! - Rejects `Transfer-Encoding` (chunked), handles `Expect: 100-continue`, preserves leftover
//!   body bytes sent in the same TCP segment as the headers.
//! - Peer gate rejects non-Tailnet peers with `403 forbidden-peer` before calling the handler.
//! - Graceful FIN + bounded drain after rejections so Windows clients never hit TCP RST first.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, Semaphore};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::dispatcher::BoxFuture;
use crate::tailnet::is_peer_allowed;
use crate::wire::{
    ControlRequest, ControlResponse, MAX_HEADER_BYTES, MAX_HEADER_COUNT, MAX_PATH_LENGTH,
    MAX_REQUEST_BYTES, error_codes,
};

const CONNECTION_BUDGET: usize = 8;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const BUSY_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const DRAIN_TIMEOUT: Duration = Duration::from_secs(1);

pub type RequestHandler =
    Arc<dyn Fn(ControlRequest, CancellationToken) -> BoxFuture<'static, ControlResponse> + Send + Sync>;

pub struct ControlHttpListener {
    local_addr: SocketAddr,
    running: Arc<AtomicBool>,
    fault: Arc<Mutex<Option<String>>>,
    cancel: CancellationToken,
    accept_task: Mutex<Option<JoinHandle<()>>>,
}

impl ControlHttpListener {
    /// Binds synchronously so bind conflicts fail immediately without disturbing an existing listener.
    pub async fn start(
        address: IpAddr,
        port: u16,
        allow_loopback_peers: bool,
        handler: RequestHandler,
    ) -> std::io::Result<Self> {
        let listener = TcpListener::bind(SocketAddr::new(address, port)).await?;
        let local_addr = listener.local_addr()?;
        let running = Arc::new(AtomicBool::new(true));
        let fault = Arc::new(Mutex::new(None));
        let cancel = CancellationToken::new();
        let slots = Arc::new(Semaphore::new(CONNECTION_BUDGET));

        let task_running = Arc::clone(&running);
        let task_fault = Arc::clone(&fault);
        let task_cancel = cancel.clone();

        let accept_task = tokio::spawn(async move {
            run_accept_loop(
                listener,
                allow_loopback_peers,
                handler,
                slots,
                task_cancel,
                task_running,
                task_fault,
            )
            .await;
        });

        Ok(Self {
            local_addr,
            running,
            fault,
            cancel,
            accept_task: Mutex::new(Some(accept_task)),
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Acquire)
    }

    pub async fn fault(&self) -> Option<String> {
        self.fault.lock().await.clone()
    }

    pub async fn stop(&self) {
        self.cancel.cancel();
        let handle = self.accept_task.lock().await.take();
        if let Some(task) = handle {
            let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
        }
        self.running.store(false, Ordering::Release);
    }
}

async fn run_accept_loop(
    listener: TcpListener,
    allow_loopback_peers: bool,
    handler: RequestHandler,
    slots: Arc<Semaphore>,
    cancel: CancellationToken,
    running: Arc<AtomicBool>,
    fault: Arc<Mutex<Option<String>>>,
) {
    loop {
        let accepted = tokio::select! {
            _ = cancel.cancelled() => break,
            res = listener.accept() => res,
        };
        let (stream, peer) = match accepted {
            Ok(pair) => pair,
            Err(err) => {
                if !cancel.is_cancelled() {
                    *fault.lock().await = Some(err.to_string());
                }
                break;
            }
        };

        let handler = Arc::clone(&handler);
        let slots = Arc::clone(&slots);
        let client_cancel = cancel.clone();
        tokio::spawn(async move {
            handle_client(stream, peer, allow_loopback_peers, handler, slots, client_cancel).await;
        });
    }
    running.store(false, Ordering::Release);
}

async fn handle_client(
    mut stream: TcpStream,
    peer: SocketAddr,
    allow_loopback_peers: bool,
    handler: RequestHandler,
    slots: Arc<Semaphore>,
    cancel: CancellationToken,
) {
    let permit = match slots.try_acquire() {
        Ok(permit) => permit,
        Err(_) => {
            let resp = ControlResponse::error(503, error_codes::BUSY, "网关正忙，请稍后重试。");
            let _ = tokio::time::timeout(BUSY_WRITE_TIMEOUT, write_response(&mut stream, &resp)).await;
            let _ = stream.shutdown().await;
            return;
        }
    };

    let _permit = permit;
    let deadline = cancel.child_token();
    let deadline_timer = deadline.clone();
    let timer_handle = tokio::spawn(async move {
        tokio::select! {
            _ = tokio::time::sleep(REQUEST_TIMEOUT) => deadline_timer.cancel(),
            _ = deadline_timer.cancelled() => {}
        }
    });

    let remote_ip = peer.ip();
    let outcome = tokio::select! {
        _ = deadline.cancelled() => {
            timer_handle.abort();
            if !cancel.is_cancelled() {
                let resp = ControlResponse::error(504, error_codes::INTERNAL_ERROR, "请求超时。");
                let _ = write_response(&mut stream, &resp).await;
            }
            let _ = stream.shutdown().await;
            return;
        }
        res = process_connection(&mut stream, remote_ip, allow_loopback_peers, handler, deadline.clone()) => res,
    };

    deadline.cancel();
    timer_handle.abort();
    let _ = outcome;
}

async fn process_connection(
    stream: &mut TcpStream,
    remote_ip: IpAddr,
    allow_loopback_peers: bool,
    handler: RequestHandler,
    deadline: CancellationToken,
) -> std::io::Result<()> {
    if !is_peer_allowed(remote_ip, allow_loopback_peers) {
        let resp = ControlResponse::error(
            403,
            error_codes::FORBIDDEN_PEER,
            "只接受 Tailscale 网络内的连接。",
        );
        write_response(stream, &resp).await?;
        finish_rejection(stream).await;
        return Ok(());
    }

    let _ = stream.set_nodelay(true);
    let parsed = match read_request(stream, remote_ip).await {
        Ok(Some(parsed)) => parsed,
        Ok(None) => return Ok(()),
        Err(resp) => {
            let _ = write_response(stream, &resp).await;
            finish_rejection(stream).await;
            return Ok(());
        }
    };

    match parsed {
        Ok(request) => {
            let response = tokio::select! {
                _ = deadline.cancelled() => ControlResponse::error(504, error_codes::INTERNAL_ERROR, "请求超时。"),
                resp = handler(request, deadline.clone()) => resp,
            };
            write_response(stream, &response).await?;
            let _ = stream.flush().await;
        }
        Err(resp) => {
            write_response(stream, &resp).await?;
            finish_rejection(stream).await;
        }
    }
    Ok(())
}

async fn read_request(
    stream: &mut TcpStream,
    remote_ip: IpAddr,
) -> Result<Option<Result<ControlRequest, ControlResponse>>, ControlResponse> {
    let Some((header_bytes, leftover)) = read_header_block(stream).await? else {
        return Ok(None);
    };

    let header_text = String::from_utf8_lossy(&header_bytes);
    let mut lines = header_text.split("\r\n");
    let Some(request_line) = lines.next().filter(|l| !l.is_empty()) else {
        return Ok(Some(Err(ControlResponse::error(
            400,
            error_codes::BAD_REQUEST,
            "请求行缺失。",
        ))));
    };

    let parts: Vec<&str> = request_line.split_whitespace().collect();
    if parts.len() != 3 {
        return Ok(Some(Err(ControlResponse::error(
            400,
            error_codes::BAD_REQUEST,
            "请求行无效。",
        ))));
    }

    let method = parts[0].to_ascii_uppercase();
    let target = parts[1];
    let version = parts[2];
    if version != "HTTP/1.1" && version != "HTTP/1.0" {
        return Ok(Some(Err(ControlResponse::error(
            400,
            error_codes::BAD_REQUEST,
            "只支持 HTTP/1.1。",
        ))));
    }
    if method != "GET" && method != "POST" {
        return Ok(Some(Err(ControlResponse::error(
            405,
            error_codes::METHOD_NOT_ALLOWED,
            "只支持 GET 和 POST。",
        ))));
    }
    if target.len() > MAX_PATH_LENGTH
        || target.contains('%')
        || target.contains("..")
        || target.contains('\\')
        || target.bytes().any(|b| b < 0x20 || b == 0x7f)
    {
        return Ok(Some(Err(ControlResponse::error(
            400,
            error_codes::BAD_REQUEST,
            "请求路径无效。",
        ))));
    }

    let path = target.split('?').next().unwrap_or(target).to_owned();
    let mut headers = HashMap::<String, String>::new();
    let mut count = 0usize;
    let mut declared_content_length: Option<usize> = None;
    for line in lines {
        if line.is_empty() {
            break;
        }
        count += 1;
        if count > MAX_HEADER_COUNT {
            return Ok(Some(Err(ControlResponse::error(
                400,
                error_codes::BAD_REQUEST,
                "请求头过多。",
            ))));
        }
        if let Some((name, value)) = line.split_once(':') {
            let key = name.trim().to_ascii_lowercase();
            let val = value.trim().to_owned();
            if key == "content-length" {
                if val.is_empty() || !val.bytes().all(|b| b.is_ascii_digit()) {
                    return Ok(Some(Err(ControlResponse::error(
                        400,
                        error_codes::BAD_REQUEST,
                        "Content-Length 无效。",
                    ))));
                }
                let len = match val.parse::<usize>() {
                    Ok(len) => len,
                    Err(_) => {
                        return Ok(Some(Err(ControlResponse::error(
                            400,
                            error_codes::BAD_REQUEST,
                            "Content-Length 无效。",
                        ))));
                    }
                };
                if let Some(prev) = declared_content_length
                    && prev != len
                {
                    return Ok(Some(Err(ControlResponse::error(
                        400,
                        error_codes::BAD_REQUEST,
                        "Content-Length 重复且不一致。",
                    ))));
                }
                declared_content_length = Some(len);
            }
            headers.insert(key, val);
        }
    }

    if headers.contains_key("transfer-encoding") {
        return Ok(Some(Err(ControlResponse::error(
            400,
            error_codes::BAD_REQUEST,
            "不支持分块传输。",
        ))));
    }

    let content_length = declared_content_length.unwrap_or(0);
    if content_length > MAX_REQUEST_BYTES {
        return Ok(Some(Err(ControlResponse::error(
            413,
            error_codes::PAYLOAD_TOO_LARGE,
            &format!("请求体超过 {MAX_REQUEST_BYTES} 字节上限。"),
        ))));
    }

    if let Some(expect) = headers.get("expect")
        && expect.to_ascii_lowercase().contains("100-continue")
    {
        let _ = stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").await;
        let _ = stream.flush().await;
    }

    let body = if content_length > 0 {
        let mut buf = vec![0u8; content_length];
        let copied = leftover.len().min(content_length);
        if copied > 0 {
            buf[..copied].copy_from_slice(&leftover[..copied]);
        }
        let mut read = copied;
        while read < content_length {
            match stream.read(&mut buf[read..]).await {
                Ok(0) | Err(_) => break,
                Ok(n) => read += n,
            }
        }
        if read != content_length {
            return Ok(Some(Err(ControlResponse::error(
                400,
                error_codes::BAD_REQUEST,
                "请求体不完整。",
            ))));
        }
        match String::from_utf8(buf) {
            Ok(s) => s,
            Err(_) => {
                return Ok(Some(Err(ControlResponse::error(
                    400,
                    error_codes::BAD_REQUEST,
                    "请求体必须是有效的 UTF-8。",
                ))));
            }
        }
    } else {
        String::new()
    };

    let authorization = headers.get("authorization").cloned().unwrap_or_default();
    Ok(Some(Ok(ControlRequest {
        method,
        path,
        authorization,
        body,
        remote_address: remote_ip,
    })))
}

async fn read_header_block(stream: &mut TcpStream) -> Result<Option<(Vec<u8>, Vec<u8>)>, ControlResponse> {
    let mut accumulated = Vec::with_capacity(1024);
    let mut chunk = [0u8; 4096];
    loop {
        let n = match stream.read(&mut chunk).await {
            Ok(0) => return Ok(None),
            Ok(n) => n,
            Err(_) => return Ok(None),
        };
        accumulated.extend_from_slice(&chunk[..n]);
        if let Some(pos) = find_header_terminator(&accumulated) {
            let header_end = pos + 4;
            let header = accumulated[..header_end].to_vec();
            let leftover = accumulated[header_end..].to_vec();
            return Ok(Some((header, leftover)));
        }
        if accumulated.len() > MAX_HEADER_BYTES {
            return Err(ControlResponse::error(
                400,
                error_codes::BAD_REQUEST,
                "请求头超出上限。",
            ));
        }
    }
}

fn find_header_terminator(data: &[u8]) -> Option<usize> {
    data.windows(4).position(|w| w == b"\r\n\r\n")
}

async fn write_response(stream: &mut TcpStream, response: &ControlResponse) -> std::io::Result<()> {
    let body = response.body.as_bytes();
    let head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: application/json; charset=utf-8\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        response.status_code,
        reason_phrase(response.status_code),
        body.len()
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(body).await?;
    stream.flush().await
}

async fn finish_rejection(stream: &mut TcpStream) {
    // Send FIN after the error body, then briefly drain unread client bytes to avoid TCP RST.
    let _ = stream.shutdown().await;
    let mut sink = [0u8; 4096];
    let _ = tokio::time::timeout(DRAIN_TIMEOUT, async {
        loop {
            match stream.read(&mut sink).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
        }
    })
    .await;
}

fn reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        202 => "Accepted",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        413 => "Payload Too Large",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "Error",
    }
}
