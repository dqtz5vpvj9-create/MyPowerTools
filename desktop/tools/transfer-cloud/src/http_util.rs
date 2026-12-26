//! Shared HTTP client builders, bounded readers, and streaming upload with progress & idle timeout.

use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use chrono::{DateTime, Utc};
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderValue, RETRY_AFTER};
use reqwest::{Body, Client, Response};
use tokio::io::{AsyncRead, AsyncWriteExt, ReadBuf};
use tokio_util::io::ReaderStream;
use tokio_util::sync::CancellationToken;

use crate::redact::base64_standard_encode;

pub const COPY_BUFFER_BYTES: usize = 128 * 1024;

pub fn build_no_redirect_client(connect_timeout: Duration, no_proxy: bool) -> Result<Client> {
    let mut builder = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(connect_timeout);
    if no_proxy {
        builder = builder.no_proxy();
    }
    Ok(builder.build()?)
}

pub fn basic_auth_header(username: &str, password: &str) -> Result<HeaderValue> {
    let encoded = base64_standard_encode(format!("{username}:{password}").as_bytes());
    HeaderValue::from_str(&format!("Basic {encoded}"))
        .map_err(|_| anyhow::anyhow!("无法构造 Basic 认证头。"))
}

pub fn set_basic_auth(headers: &mut HeaderMap, username: &str, password: &str) -> Result<()> {
    headers.insert(AUTHORIZATION, basic_auth_header(username, password)?);
    Ok(())
}

/// Parses HTTP `Retry-After` as delta seconds or HTTP-date.
pub fn parse_retry_after(response: &Response) -> Option<Duration> {
    let raw = response.headers().get(RETRY_AFTER)?.to_str().ok()?.trim();
    if let Ok(secs) = raw.parse::<u64>() {
        return Some(Duration::from_secs(secs));
    }
    if let Some(target) = crate::redact::parse_http_date(raw) {
        let diff = target.signed_duration_since(Utc::now());
        if diff.num_milliseconds() <= 0 {
            return Some(Duration::ZERO);
        }
        return Some(Duration::from_millis(diff.num_milliseconds() as u64));
    }
    None
}

/// Reads at most `max_bytes` from a response body with a deadline and cancellation.
pub async fn read_bytes_bounded(
    mut response: Response,
    max_bytes: usize,
    timeout: Duration,
    cancel: &CancellationToken,
    too_large_message: &str,
) -> Result<Vec<u8>> {
    if let Some(len) = response.content_length() {
        if len > max_bytes as u64 {
            bail!("{too_large_message}");
        }
    }
    let mut out = Vec::new();
    let deadline = tokio::time::sleep(timeout);
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _ = cancel.cancelled() => bail!("操作已取消。"),
            _ = &mut deadline => bail!("读取响应超时。"),
            chunk = response.chunk() => {
                match chunk? {
                    Some(bytes) => {
                        if out.len().saturating_add(bytes.len()) > max_bytes {
                            bail!("{too_large_message}");
                        }
                        out.extend_from_slice(&bytes);
                    }
                    None => break,
                }
            }
        }
    }
    Ok(out)
}

/// Streams a response body into `writer` with exact-size/idle-timeout checks and throttled progress.
pub async fn download_to_writer<W: tokio::io::AsyncWrite + Unpin>(
    mut response: Response,
    writer: &mut W,
    expected_size: Option<i64>,
    idle_timeout: Duration,
    progress: Option<&(dyn Fn(i64, i64) + Send + Sync)>,
    cancel: &CancellationToken,
) -> Result<i64> {
    let mut done: i64 = 0;
    let total = expected_size
        .or_else(|| response.content_length().map(|l| l as i64))
        .unwrap_or(0);
    let mut last_update = Instant::now();
    loop {
        let next = tokio::select! {
            _ = cancel.cancelled() => bail!("操作已取消。"),
            res = tokio::time::timeout(idle_timeout, response.chunk()) => {
                match res {
                    Ok(Ok(chunk)) => chunk,
                    Ok(Err(e)) => return Err(e.into()),
                    Err(_) => bail!("传输长时间没有进展，请检查网络连接。"),
                }
            }
        };
        let Some(bytes) = next else {
            break;
        };
        if let Some(exp) = expected_size {
            if done.saturating_add(bytes.len() as i64) > exp {
                bail!("网盘文件长度与收件记录不符。");
            }
        }
        match tokio::time::timeout(idle_timeout, writer.write_all(&bytes)).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => return Err(e.into()),
            Err(_) => bail!("传输长时间没有进展，请检查网络连接。"),
        }
        done += bytes.len() as i64;
        if let Some(cb) = progress {
            if last_update.elapsed() >= Duration::from_millis(250) {
                cb(done, total);
                last_update = Instant::now();
            }
        }
    }
    if let Some(exp) = expected_size {
        if done != exp {
            bail!("传输中断，文件尚未接收完整。");
        }
    }
    if let Some(cb) = progress {
        cb(done, if total > 0 { total } else { done });
    }
    Ok(done)
}

/// Async reader wrapper that reports throttled upload progress and renews a shared idle-activity clock.
pub struct ProgressIdleReader<R> {
    inner: R,
    total: Option<i64>,
    sent: Arc<AtomicI64>,
    last_activity_ms: Arc<AtomicU64>,
    epoch: Instant,
    last_report: Instant,
    progress: Option<Arc<dyn Fn(i64, i64) + Send + Sync>>,
}

impl<R> ProgressIdleReader<R> {
    pub fn new(
        inner: R,
        total: Option<i64>,
        progress: Option<Arc<dyn Fn(i64, i64) + Send + Sync>>,
        epoch: Instant,
        last_activity_ms: Arc<AtomicU64>,
    ) -> Self {
        Self {
            inner,
            total,
            sent: Arc::new(AtomicI64::new(0)),
            last_activity_ms,
            epoch,
            last_report: epoch,
            progress,
        }
    }

    pub fn into_body(self) -> Body
    where
        R: AsyncRead + Unpin + Send + 'static,
    {
        Body::wrap_stream(ReaderStream::with_capacity(self, COPY_BUFFER_BYTES))
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for ProgressIdleReader<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let res = Pin::new(&mut self.inner).poll_read(cx, buf);
        if let Poll::Ready(Ok(())) = &res {
            let delta = buf.filled().len() - before;
            let now_ms = self.epoch.elapsed().as_millis() as u64;
            self.last_activity_ms.store(now_ms, Ordering::Relaxed);
            if delta > 0 {
                let done = self.sent.fetch_add(delta as i64, Ordering::Relaxed) + delta as i64;
                if let Some(ref cb) = self.progress {
                    if self.last_report.elapsed() >= Duration::from_millis(250)
                        || self.total == Some(done)
                    {
                        cb(done, self.total.unwrap_or(done));
                        self.last_report = Instant::now();
                    }
                }
            } else if let Some(ref cb) = self.progress {
                let done = self.sent.load(Ordering::Relaxed);
                cb(done, self.total.unwrap_or(done));
            }
        }
        res
    }
}

/// Executes an HTTP request with a renewable inactivity timeout tied to `last_activity_ms` and `cancel`.
pub async fn send_with_idle_timeout(
    req_fut: impl std::future::Future<Output = Result<Response, reqwest::Error>>,
    idle_timeout: Duration,
    epoch: Instant,
    last_activity_ms: Arc<AtomicU64>,
    cancel: &CancellationToken,
) -> Result<Response> {
    tokio::pin!(req_fut);
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = cancel.cancelled() => bail!("操作已取消。"),
            res = &mut req_fut => return Ok(res?),
            _ = tick.tick() => {
                let last = last_activity_ms.load(Ordering::Relaxed);
                let elapsed = epoch.elapsed().as_millis() as u64;
                if elapsed.saturating_sub(last) >= idle_timeout.as_millis() as u64 {
                    bail!("传输长时间没有进展，请检查连接。");
                }
            }
        }
    }
}

/// Helper to send a streaming upload file with progress & idle timeout.
pub async fn send_streaming_request<R: AsyncRead + Unpin + Send + 'static>(
    builder: reqwest::RequestBuilder,
    reader: R,
    length: Option<i64>,
    idle_timeout: Duration,
    progress: Option<Arc<dyn Fn(i64, i64) + Send + Sync>>,
    cancel: &CancellationToken,
) -> Result<Response> {
    let epoch = Instant::now();
    let last_activity = Arc::new(AtomicU64::new(0));
    let body = ProgressIdleReader::new(reader, length, progress, epoch, Arc::clone(&last_activity))
        .into_body();
    let mut req = builder.body(body);
    if let Some(len) = length {
        req = req.header(reqwest::header::CONTENT_LENGTH, len.to_string());
    }
    send_with_idle_timeout(req.send(), idle_timeout, epoch, last_activity, cancel).await
}

/// Sends a non-streaming request bounded by `timeout` and `cancel`.
pub async fn send_bounded(
    builder: reqwest::RequestBuilder,
    timeout: Duration,
    cancel: &CancellationToken,
    timeout_message: &str,
) -> Result<Response> {
    tokio::select! {
        _ = cancel.cancelled() => bail!("操作已取消。"),
        res = tokio::time::timeout(timeout, builder.send()) => {
            match res {
                Ok(Ok(resp)) => Ok(resp),
                Ok(Err(e)) => Err(e.into()),
                Err(_) => bail!("{timeout_message}"),
            }
        }
    }
}

pub fn align_request_expiry(
    server_expiry: DateTime<Utc>,
    server_time: DateTime<Utc>,
    local_time: DateTime<Utc>,
) -> DateTime<Utc> {
    server_expiry + (local_time - server_time)
}
