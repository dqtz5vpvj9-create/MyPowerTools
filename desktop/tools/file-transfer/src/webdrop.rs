use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use anyhow::bail;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::encoding::{
    base64_url_encode, constant_time_eq, format_display_timestamp, format_rfc3339_ms, now_unix_ms,
    percent_encode_unreserved, random_bytes, random_hex,
};
use crate::files::{is_tail_address, split_stem_ext};

pub const DEFAULT_TTL: Duration = Duration::from_secs(30 * 60);
pub const MIN_TTL: Duration = Duration::from_secs(60);
pub const MAX_TTL: Duration = Duration::from_secs(24 * 60 * 60);
pub const DEFAULT_IDLE_STOP_DELAY: Duration = Duration::from_secs(30);

const MAX_HEADER_BYTES: usize = 16 * 1024;
const STREAM_CHUNK_BYTES: usize = 64 * 1024;
const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(10);

/// Injectable clock for deterministic TTL and idle auto-stop testing.
pub trait WebDropClock: Send + Sync + 'static {
    fn now_ms(&self) -> i64;
    fn is_fake(&self) -> bool {
        false
    }
    fn notify(&self) -> Option<Arc<Notify>> {
        None
    }
}

pub struct SystemWebDropClock;

impl WebDropClock for SystemWebDropClock {
    fn now_ms(&self) -> i64 {
        now_unix_ms()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WebDropInfo {
    pub id: String,
    pub token: String,
    pub file_path: String,
    pub file_name: String,
    pub size_bytes: u64,
    pub created_at: String,
    pub expires_at: String,
    pub max_downloads: i32,
    pub download_count: i32,
    pub revoked: bool,
    pub active: bool,
    pub port: u16,
    pub primary_url: String,
    pub download_url: String,
    pub urls: Vec<String>,
}

struct DropEntry {
    id: String,
    token: String,
    file_path: PathBuf,
    file_name: String,
    size_bytes: u64,
    created_at_ms: i64,
    expires_at_ms: i64,
    max_downloads: i32,
    download_count: i32,
    revoked: bool,
}

impl DropEntry {
    fn is_active(&self, now_ms: i64) -> bool {
        if self.revoked {
            return false;
        }
        if now_ms >= self.expires_at_ms {
            return false;
        }
        if self.max_downloads > 0 && self.download_count >= self.max_downloads {
            return false;
        }
        true
    }

    fn snapshot(&self, now_ms: i64) -> DropSnapshot {
        DropSnapshot {
            id: self.id.clone(),
            token: self.token.clone(),
            file_path: self.file_path.clone(),
            file_name: self.file_name.clone(),
            size_bytes: self.size_bytes,
            created_at_ms: self.created_at_ms,
            expires_at_ms: self.expires_at_ms,
            max_downloads: self.max_downloads,
            download_count: self.download_count,
            revoked: self.revoked,
            active: self.is_active(now_ms),
        }
    }
}

#[derive(Clone)]
struct DropSnapshot {
    id: String,
    token: String,
    file_path: PathBuf,
    file_name: String,
    size_bytes: u64,
    created_at_ms: i64,
    expires_at_ms: i64,
    max_downloads: i32,
    download_count: i32,
    revoked: bool,
    active: bool,
}

struct ServerState {
    drops: Vec<DropEntry>,
    bound_port: u16,
    listening: bool,
    idle_since_ms: Option<i64>,
    generation: u64,
    listener_cancel: Option<CancellationToken>,
    disposed: bool,
}

pub struct WebDropServer {
    requested_port: u16,
    idle_stop_delay: Duration,
    clock: Arc<dyn WebDropClock>,
    address_provider: Arc<dyn Fn() -> Vec<IpAddr> + Send + Sync>,
    state: Arc<StdMutex<ServerState>>,
    lifecycle_notify: Arc<Notify>,
}

impl Default for WebDropServer {
    fn default() -> Self {
        Self::new(0, Arc::new(SystemWebDropClock), DEFAULT_IDLE_STOP_DELAY, None)
    }
}

impl WebDropServer {
    pub fn new(
        port: u16,
        clock: Arc<dyn WebDropClock>,
        idle_stop_delay: Duration,
        address_provider: Option<Arc<dyn Fn() -> Vec<IpAddr> + Send + Sync>>,
    ) -> Self {
        Self {
            requested_port: port,
            idle_stop_delay,
            clock,
            address_provider: address_provider.unwrap_or_else(|| Arc::new(discover_candidate_addresses)),
            state: Arc::new(StdMutex::new(ServerState {
                drops: Vec::new(),
                bound_port: 0,
                listening: false,
                idle_since_ms: None,
                generation: 0,
                listener_cancel: None,
                disposed: false,
            })),
            lifecycle_notify: Arc::new(Notify::new()),
        }
    }

    pub fn is_listening(&self) -> bool {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.listening && !guard.disposed
    }

    pub fn port(&self) -> u16 {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.bound_port
    }

    pub fn create_drop(
        &self,
        file_path: &Path,
        ttl: Option<Duration>,
        max_downloads: i32,
    ) -> anyhow::Result<WebDropInfo> {
        let full_path = std::fs::canonicalize(file_path)
            .map_err(|_| anyhow::anyhow!("要共享的文件不存在：{}", file_path.display()))?;
        let meta = std::fs::metadata(&full_path)
            .map_err(|_| anyhow::anyhow!("要共享的文件不存在：{}", file_path.display()))?;
        if !meta.is_file() {
            bail!("要共享的文件不存在。");
        }
        let effective_ttl = ttl.unwrap_or(DEFAULT_TTL);
        if effective_ttl < MIN_TTL || effective_ttl > MAX_TTL {
            bail!(
                "有效期 ttlSeconds 必须在 {} 到 {} 秒之间。",
                MIN_TTL.as_secs(),
                MAX_TTL.as_secs()
            );
        }
        if max_downloads < 0 {
            bail!("maxDownloads 不能为负数（0 表示过期前不限次数）。");
        }

        let file_name = full_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("download")
            .to_string();
        let now = self.clock.now_ms();
        let id = format!("drop-{}", random_hex::<4>()?);
        let token = base64_url_encode(&random_bytes::<16>()?);
        let entry = DropEntry {
            id,
            token,
            file_path: full_path,
            file_name,
            size_bytes: meta.len(),
            created_at_ms: now,
            expires_at_ms: now.saturating_add(effective_ttl.as_millis() as i64),
            max_downloads,
            download_count: 0,
            revoked: false,
        };

        let (snapshot, port) = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if guard.disposed {
                bail!("WebDropServer has been disposed.");
            }
            guard.idle_since_ms = None;
            self.ensure_listening_locked(&mut guard)?;
            let snap = entry.snapshot(now);
            guard.drops.push(entry);
            let port = guard.bound_port;
            (snap, port)
        };
        self.lifecycle_notify.notify_waiters();
        Ok(self.build_info(&snapshot, port))
    }

    pub fn list_drops(&self, include_inactive: bool) -> Vec<WebDropInfo> {
        let now = self.clock.now_ms();
        let (snaps, port) = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            self.check_lifecycle_locked(&mut guard, now);
            let snaps: Vec<DropSnapshot> = guard.drops.iter().map(|d| d.snapshot(now)).collect();
            (snaps, guard.bound_port)
        };
        self.lifecycle_notify.notify_waiters();
        snaps
            .iter()
            .filter(|s| include_inactive || s.active)
            .map(|s| self.build_info(s, port))
            .collect()
    }

    pub fn revoke_drop(&self, drop_id: &str) -> bool {
        if drop_id.trim().is_empty() {
            return false;
        }
        let now = self.clock.now_ms();
        let revoked = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let mut changed = false;
            if let Some(entry) = guard.drops.iter_mut().find(|d| d.id == drop_id) {
                if !entry.revoked {
                    entry.revoked = true;
                    changed = true;
                }
            }
            if changed {
                self.check_lifecycle_locked(&mut guard, now);
            }
            changed
        };
        if revoked {
            self.lifecycle_notify.notify_waiters();
        }
        revoked
    }

    pub fn dispose(&self) {
        let cancel = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if guard.disposed {
                return;
            }
            guard.disposed = true;
            guard.listening = false;
            guard.bound_port = 0;
            guard.idle_since_ms = None;
            guard.generation += 1;
            guard.listener_cancel.take()
        };
        if let Some(c) = cancel {
            c.cancel();
        }
        self.lifecycle_notify.notify_waiters();
    }

    fn ensure_listening_locked(&self, guard: &mut ServerState) -> anyhow::Result<()> {
        if guard.listening {
            return Ok(());
        }
        let std_listener =
            std::net::TcpListener::bind(SocketAddr::from((Ipv4Addr::UNSPECIFIED, self.requested_port)))?;
        std_listener.set_nonblocking(true)?;
        let port = std_listener.local_addr()?.port();
        let listener = TcpListener::from_std(std_listener)?;
        let cancel = CancellationToken::new();
        guard.generation += 1;
        let current_gen = guard.generation;
        guard.bound_port = port;
        guard.listening = true;
        guard.listener_cancel = Some(cancel.clone());

        let state = Arc::clone(&self.state);
        let clock = Arc::clone(&self.clock);
        let idle_delay = self.idle_stop_delay;
        let notify = Arc::clone(&self.lifecycle_notify);
        let accept_cancel = cancel.clone();

        tokio::spawn(async move {
            accept_loop(listener, state, clock, idle_delay, notify, current_gen, accept_cancel).await;
        });

        let timer_state = Arc::clone(&self.state);
        let timer_clock = Arc::clone(&self.clock);
        let timer_notify = Arc::clone(&self.lifecycle_notify);
        let timer_cancel = cancel;
        tokio::spawn(async move {
            lifecycle_loop(
                timer_state,
                timer_clock,
                idle_delay,
                timer_notify,
                current_gen,
                timer_cancel,
            )
            .await;
        });

        Ok(())
    }

    fn check_lifecycle_locked(&self, guard: &mut ServerState, now_ms: i64) {
        if guard.disposed || !guard.listening {
            return;
        }
        let any_active = guard.drops.iter().any(|d| d.is_active(now_ms));
        if any_active {
            guard.idle_since_ms = None;
            return;
        }
        let idle_since = *guard.idle_since_ms.get_or_insert(now_ms);
        let grace_ms = self.idle_stop_delay.as_millis() as i64;
        if now_ms.saturating_sub(idle_since) >= grace_ms {
            stop_listener_locked(guard);
        }
    }

    fn build_info(&self, snap: &DropSnapshot, port: u16) -> WebDropInfo {
        let mut addrs = (self.address_provider)();
        if addrs.is_empty() {
            addrs.push(IpAddr::V4(Ipv4Addr::LOCALHOST));
        }
        let urls: Vec<String> = addrs
            .into_iter()
            .map(|ip| format!("http://{ip}:{port}/d/{}", snap.token))
            .collect();
        let primary_url = urls[0].clone();
        let download_url = format!("{primary_url}/download");
        WebDropInfo {
            id: snap.id.clone(),
            token: snap.token.clone(),
            file_path: snap.file_path.to_string_lossy().to_string(),
            file_name: snap.file_name.clone(),
            size_bytes: snap.size_bytes,
            created_at: format_rfc3339_ms(snap.created_at_ms),
            expires_at: format_rfc3339_ms(snap.expires_at_ms),
            max_downloads: snap.max_downloads,
            download_count: snap.download_count,
            revoked: snap.revoked,
            active: snap.active,
            port,
            primary_url,
            download_url,
            urls,
        }
    }
}

fn stop_listener_locked(guard: &mut ServerState) {
    guard.listening = false;
    guard.bound_port = 0;
    guard.idle_since_ms = None;
    guard.generation += 1;
    if let Some(cancel) = guard.listener_cancel.take() {
        cancel.cancel();
    }
}

async fn lifecycle_loop(
    state: Arc<StdMutex<ServerState>>,
    clock: Arc<dyn WebDropClock>,
    idle_delay: Duration,
    notify: Arc<Notify>,
    current_gen: u64,
    cancel: CancellationToken,
) {
    let clock_notify = clock.notify();
    loop {
        if cancel.is_cancelled() {
            return;
        }
        let wait_ms = {
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            if guard.disposed || !guard.listening || guard.generation != current_gen {
                return;
            }
            let now = clock.now_ms();
            let earliest_expiry = guard
                .drops
                .iter()
                .filter(|d| d.is_active(now))
                .map(|d| d.expires_at_ms)
                .min();
            if let Some(exp) = earliest_expiry {
                guard.idle_since_ms = None;
                Some((exp - now).max(1) as u64)
            } else {
                let idle_since = *guard.idle_since_ms.get_or_insert(now);
                let deadline = idle_since.saturating_add(idle_delay.as_millis() as i64);
                let remaining = deadline - now;
                if remaining <= 0 {
                    stop_listener_locked(&mut guard);
                    return;
                }
                Some(remaining as u64)
            }
        };

        if clock.is_fake() {
            match clock_notify {
                Some(ref cn) => {
                    tokio::select! {
                        _ = cancel.cancelled() => return,
                        _ = notify.notified() => {},
                        _ = cn.notified() => {},
                    }
                }
                None => {
                    tokio::select! {
                        _ = cancel.cancelled() => return,
                        _ = notify.notified() => {},
                    }
                }
            }
        } else if let Some(ms) = wait_ms {
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = notify.notified() => {},
                _ = tokio::time::sleep(Duration::from_millis(ms)) => {},
            }
        }
    }
}

async fn accept_loop(
    listener: TcpListener,
    state: Arc<StdMutex<ServerState>>,
    clock: Arc<dyn WebDropClock>,
    idle_delay: Duration,
    notify: Arc<Notify>,
    current_gen: u64,
    cancel: CancellationToken,
) {
    loop {
        let accepted = tokio::select! {
            _ = cancel.cancelled() => break,
            res = listener.accept() => res,
        };
        let Ok((stream, _)) = accepted else {
            break;
        };
        let conn_state = Arc::clone(&state);
        let conn_clock = Arc::clone(&clock);
        let conn_notify = Arc::clone(&notify);
        let conn_cancel = cancel.clone();
        tokio::spawn(async move {
            let _ = handle_http(
                stream,
                conn_state,
                conn_clock,
                idle_delay,
                conn_notify,
                conn_cancel,
            )
            .await;
        });
    }

    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
    if guard.generation == current_gen {
        guard.listening = false;
        guard.bound_port = 0;
        guard.idle_since_ms = None;
    }
}

struct HttpRequest {
    method: String,
    target: String,
    headers: HashMap<String, String>,
    malformed: bool,
}

async fn handle_http(
    mut stream: TcpStream,
    state: Arc<StdMutex<ServerState>>,
    clock: Arc<dyn WebDropClock>,
    idle_delay: Duration,
    notify: Arc<Notify>,
    cancel: CancellationToken,
) -> anyhow::Result<()> {
    let _ = stream.set_nodelay(true);
    let Some(req) = read_http_request(&mut stream, &cancel).await else {
        return Ok(());
    };
    if req.malformed {
        write_text_response(
            &mut stream,
            400,
            "Bad Request",
            "text/plain; charset=utf-8",
            "Bad Request",
            false,
            "",
        )
        .await?;
        return Ok(());
    }
    let is_head = req.method == "HEAD";
    let is_get = req.method == "GET";
    if !is_get && !is_head {
        write_text_response(
            &mut stream,
            405,
            "Method Not Allowed",
            "text/plain; charset=utf-8",
            "Method Not Allowed",
            false,
            "Allow: GET, HEAD\r\n",
        )
        .await?;
        return Ok(());
    }

    let path = req
        .target
        .split_once('?')
        .map(|(p, _)| p)
        .unwrap_or(&req.target);
    let Some((token, is_download)) = parse_drop_route(path) else {
        write_text_response(
            &mut stream,
            404,
            "Not Found",
            "text/plain; charset=utf-8",
            "Not Found",
            is_head,
            "",
        )
        .await?;
        return Ok(());
    };

    let now = clock.now_ms();
    let initial_snap = {
        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
        let found = find_by_token_locked(&guard, token).map(|idx| guard.drops[idx].snapshot(now));
        let any_active = guard.drops.iter().any(|d| d.is_active(now));
        if any_active {
            guard.idle_since_ms = None;
        } else if guard.idle_since_ms.is_none() {
            guard.idle_since_ms = Some(now);
        }
        let _ = idle_delay;
        found
    };
    notify.notify_waiters();

    let Some(snap) = initial_snap else {
        write_text_response(
            &mut stream,
            404,
            "Not Found",
            "text/plain; charset=utf-8",
            "Not Found",
            is_head,
            "",
        )
        .await?;
        return Ok(());
    };

    if !is_download {
        if !snap.active || !snap.file_path.exists() {
            let html = render_gone_html(&snap);
            write_text_response(
                &mut stream,
                410,
                "Gone",
                "text/html; charset=utf-8",
                &html,
                is_head,
                "",
            )
            .await?;
        } else {
            let html = render_landing_html(&snap, now);
            write_text_response(
                &mut stream,
                200,
                "OK",
                "text/html; charset=utf-8",
                &html,
                is_head,
                "",
            )
            .await?;
        }
        return Ok(());
    }

    if !snap.active || !snap.file_path.exists() {
        write_text_response(
            &mut stream,
            410,
            "Gone",
            "text/plain; charset=utf-8",
            "This download link has expired or been revoked.",
            is_head,
            "",
        )
        .await?;
        return Ok(());
    }

    let mut file = match tokio::fs::File::open(&snap.file_path).await {
        Ok(f) => f,
        Err(_) => {
            write_text_response(
                &mut stream,
                410,
                "Gone",
                "text/plain; charset=utf-8",
                "File is no longer available.",
                is_head,
                "",
            )
            .await?;
            return Ok(());
        }
    };
    let file_len = file.metadata().await?.len();

    let mut range_start = 0u64;
    let mut range_end = file_len.saturating_sub(1);
    let mut is_partial = false;
    if let Some(range_header) = req.headers.get("range") {
        match parse_single_byte_range(range_header, file_len) {
            RangeStatus::Unsatisfiable => {
                let extra = format!("Content-Range: bytes */{file_len}\r\nAccept-Ranges: bytes\r\n");
                write_text_response(
                    &mut stream,
                    416,
                    "Range Not Satisfiable",
                    "text/plain; charset=utf-8",
                    "Requested range not satisfiable.",
                    is_head,
                    &extra,
                )
                .await?;
                return Ok(());
            }
            RangeStatus::Valid(s, e) => {
                range_start = s;
                range_end = e;
                is_partial = true;
            }
            RangeStatus::Ignore => {}
        }
    }

    if !is_head {
        let allowed = {
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            let current_now = clock.now_ms();
            if let Some(idx) = find_by_token_locked(&guard, token) {
                if guard.drops[idx].is_active(current_now) {
                    guard.drops[idx].download_count += 1;
                    true
                } else {
                    false
                }
            } else {
                false
            }
        };
        notify.notify_waiters();
        if !allowed {
            write_text_response(
                &mut stream,
                410,
                "Gone",
                "text/plain; charset=utf-8",
                "This download link has expired or reached its download limit.",
                false,
                "",
            )
            .await?;
            return Ok(());
        }
    }

    let content_len = if file_len == 0 {
        0
    } else {
        range_end - range_start + 1
    };
    let (status_code, reason) = if is_partial {
        (206, "Partial Content")
    } else {
        (200, "OK")
    };
    let disposition = build_content_disposition(&snap.file_name);
    let mut header = format!(
        "HTTP/1.1 {status_code} {reason}\r\n\
         Content-Type: application/octet-stream\r\n\
         Content-Length: {content_len}\r\n\
         Accept-Ranges: bytes\r\n"
    );
    if is_partial {
        header.push_str(&format!(
            "Content-Range: bytes {range_start}-{range_end}/{file_len}\r\n"
        ));
    }
    header.push_str(&format!(
        "Content-Disposition: {disposition}\r\n\
         Cache-Control: no-store\r\n\
         X-Content-Type-Options: nosniff\r\n\
         Referrer-Policy: no-referrer\r\n\
         Connection: close\r\n\r\n"
    ));
    stream.write_all(header.as_bytes()).await?;

    if !is_head && content_len > 0 {
        if range_start > 0 {
            file.seek(std::io::SeekFrom::Start(range_start)).await?;
        }
        let mut buf = vec![0u8; STREAM_CHUNK_BYTES];
        let mut remaining = content_len;
        while remaining > 0 {
            let to_read = (remaining as usize).min(buf.len());
            let read = file.read(&mut buf[..to_read]).await?;
            if read == 0 {
                break;
            }
            stream.write_all(&buf[..read]).await?;
            remaining -= read as u64;
        }
    }
    stream.flush().await?;
    Ok(())
}

fn find_by_token_locked(guard: &ServerState, token: &str) -> Option<usize> {
    let candidate = token.as_bytes();
    let mut matched = None;
    for (idx, entry) in guard.drops.iter().enumerate() {
        if constant_time_eq(entry.token.as_bytes(), candidate) {
            matched = Some(idx);
        }
    }
    matched
}

async fn read_http_request(stream: &mut TcpStream, cancel: &CancellationToken) -> Option<HttpRequest> {
    let mut buf = vec![0u8; MAX_HEADER_BYTES];
    let mut total = 0usize;
    let header_end;
    loop {
        if total >= buf.len() {
            return Some(HttpRequest {
                method: String::new(),
                target: String::new(),
                headers: HashMap::new(),
                malformed: true,
            });
        }
        let n = tokio::select! {
            _ = cancel.cancelled() => return None,
            res = tokio::time::timeout(HEADER_READ_TIMEOUT, stream.read(&mut buf[total..])) => {
                match res {
                    Ok(Ok(0)) | Ok(Err(_)) | Err(_) => return None,
                    Ok(Ok(n)) => n,
                }
            }
        };
        total += n;
        if let Some(idx) = find_header_terminator(&buf[..total]) {
            header_end = idx;
            break;
        }
    }

    let Ok(header_text) = std::str::from_utf8(&buf[..header_end]) else {
        return Some(HttpRequest {
            method: String::new(),
            target: String::new(),
            headers: HashMap::new(),
            malformed: true,
        });
    };
    let mut lines = header_text.split("\r\n");
    let Some(req_line) = lines.next() else {
        return Some(HttpRequest {
            method: String::new(),
            target: String::new(),
            headers: HashMap::new(),
            malformed: true,
        });
    };
    let parts: Vec<&str> = req_line.split(' ').collect();
    if parts.len() != 3 || !parts[2].starts_with("HTTP/1.") {
        return Some(HttpRequest {
            method: String::new(),
            target: String::new(),
            headers: HashMap::new(),
            malformed: true,
        });
    }
    let mut headers = HashMap::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let Some((name, val)) = line.split_once(':') else {
            return Some(HttpRequest {
                method: String::new(),
                target: String::new(),
                headers,
                malformed: true,
            });
        };
        headers.insert(name.trim().to_ascii_lowercase(), val.trim().to_string());
    }

    Some(HttpRequest {
        method: parts[0].to_string(),
        target: parts[1].to_string(),
        headers,
        malformed: false,
    })
}

fn find_header_terminator(data: &[u8]) -> Option<usize> {
    data.windows(4).position(|w| w == b"\r\n\r\n")
}

fn parse_drop_route(path: &str) -> Option<(&str, bool)> {
    let rest = path.strip_prefix("/d/")?;
    if rest.is_empty() {
        return None;
    }
    match rest.split_once('/') {
        None => is_valid_token_format(rest).then_some((rest, false)),
        Some((tok, suffix)) if suffix == "download" && is_valid_token_format(tok) => {
            Some((tok, true))
        }
        _ => None,
    }
}

fn is_valid_token_format(token: &str) -> bool {
    (8..=128).contains(&token.len())
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

enum RangeStatus {
    Ignore,
    Valid(u64, u64),
    Unsatisfiable,
}

fn parse_single_byte_range(header: &str, file_len: u64) -> RangeStatus {
    let trimmed = header.trim();
    if trimmed.len() < 6 || !trimmed[..6].eq_ignore_ascii_case("bytes=") {
        return RangeStatus::Ignore;
    }
    let spec = trimmed[6..].trim();
    if spec.is_empty() || spec.contains(',') {
        return RangeStatus::Ignore;
    }
    let Some((start_str, end_str)) = spec.split_once('-') else {
        return RangeStatus::Ignore;
    };
    if file_len == 0 {
        return RangeStatus::Unsatisfiable;
    }
    let start_str = start_str.trim();
    let end_str = end_str.trim();

    if start_str.is_empty() {
        let Ok(suffix) = end_str.parse::<u64>() else {
            return RangeStatus::Unsatisfiable;
        };
        if suffix == 0 {
            return RangeStatus::Unsatisfiable;
        }
        let start = file_len.saturating_sub(suffix);
        return RangeStatus::Valid(start, file_len - 1);
    }

    let Ok(start) = start_str.parse::<u64>() else {
        return RangeStatus::Ignore;
    };
    if start >= file_len {
        return RangeStatus::Unsatisfiable;
    }
    if end_str.is_empty() {
        return RangeStatus::Valid(start, file_len - 1);
    }
    let Ok(end) = end_str.parse::<u64>() else {
        return RangeStatus::Ignore;
    };
    if end < start {
        return RangeStatus::Unsatisfiable;
    }
    RangeStatus::Valid(start, end.min(file_len - 1))
}

pub fn build_content_disposition(file_name: &str) -> String {
    let (_, ext) = split_stem_ext(file_name);
    let safe_ext = sanitize_ascii_ext(ext);
    let fallback = if safe_ext.is_empty() {
        "download".to_string()
    } else {
        format!("download{safe_ext}")
    };
    let encoded = percent_encode_unreserved(file_name);
    format!("attachment; filename=\"{fallback}\"; filename*=UTF-8''{encoded}")
}

fn sanitize_ascii_ext(ext: &str) -> String {
    if !ext.starts_with('.') || ext.len() < 2 {
        return String::new();
    }
    let mut out = String::from(".");
    for b in ext[1..].bytes().take(15) {
        if b.is_ascii_alphanumeric() || b == b'-' || b == b'_' {
            out.push(b as char);
        }
    }
    if out.len() > 1 {
        out
    } else {
        String::new()
    }
}

fn html_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

pub fn format_file_size(bytes: u64) -> String {
    const UNITS: &[&str] = &["B", "KB", "MB", "GB", "TB"];
    let mut size = bytes as f64;
    let mut idx = 0usize;
    while size >= 1024.0 && idx < UNITS.len() - 1 {
        size /= 1024.0;
        idx += 1;
    }
    if idx == 0 {
        format!("{bytes} B")
    } else {
        let formatted = format!("{size:.2}");
        let trimmed = formatted.trim_end_matches('0').trim_end_matches('.');
        format!("{trimmed} {}", UNITS[idx])
    }
}

fn format_remaining(remaining_ms: i64) -> String {
    if remaining_ms <= 0 {
        return "0 秒".to_string();
    }
    let total_secs = remaining_ms / 1000;
    if total_secs >= 3600 {
        let hours = total_secs / 3600;
        let mins = (total_secs % 3600) / 60;
        return format!("{hours} 小时 {mins} 分钟");
    }
    if total_secs >= 60 {
        let mins = total_secs / 60;
        let secs = total_secs % 60;
        return format!("{mins} 分钟 {secs} 秒");
    }
    let secs = ((remaining_ms + 999) / 1000).max(1);
    format!("{secs} 秒")
}

fn render_landing_html(drop: &DropSnapshot, now_ms: i64) -> String {
    let safe_name = html_encode(&drop.file_name);
    let size_text = html_encode(&format_file_size(drop.size_bytes));
    let count_text = if drop.max_downloads > 0 {
        format!("{} / {}", drop.download_count, drop.max_downloads)
    } else {
        format!("{} (不限次)", drop.download_count)
    };
    let expires_text = html_encode(&format_display_timestamp(drop.expires_at_ms));
    let remaining_text = html_encode(&format_remaining(drop.expires_at_ms - now_ms));
    let download_href = format!("/d/{}/download", drop.token);

    format!(
        "<!DOCTYPE html>\n\
         <html lang=\"zh-CN\">\n\
         <head>\n\
           <meta charset=\"utf-8\">\n\
           <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
           <title>{safe_name} - 文件下载</title>\n\
           <style>\n\
             :root {{ color-scheme: light dark; }}\n\
             body {{ margin: 0; min-height: 100vh; display: flex; align-items: center; justify-content: center; font-family: -apple-system, BlinkMacSystemFont, \"Segoe UI\", \"PingFang SC\", \"Microsoft YaHei\", sans-serif; background: #f5f7fb; color: #182230; padding: 20px; box-sizing: border-box; }}\n\
             @media (prefers-color-scheme: dark) {{ body {{ background: #10151c; color: #e6edf3; }} .card {{ background: #161d27 !important; border-color: #273244 !important; }} .meta {{ color: #9aa7b8 !important; }} }}\n\
             .card {{ width: 100%; max-width: 520px; background: #ffffff; border: 1px solid #e2e8f0; border-radius: 16px; padding: 28px; box-shadow: 0 12px 32px rgba(15, 23, 42, 0.08); }}\n\
             h1 {{ margin: 0 0 16px; font-size: 20px; line-height: 1.4; word-break: break-all; }}\n\
             .meta {{ margin: 0 0 24px; font-size: 14px; line-height: 1.8; color: #475467; }}\n\
             .btn {{ display: block; width: 100%; box-sizing: border-box; text-align: center; padding: 14px 20px; border-radius: 10px; background: #2563eb; color: #ffffff; text-decoration: none; font-size: 16px; font-weight: 600; }}\n\
             .btn:hover {{ background: #1d4ed8; }}\n\
           </style>\n\
         </head>\n\
         <body>\n\
           <main class=\"card\">\n\
             <h1>{safe_name}</h1>\n\
             <div class=\"meta\">\n\
               <div>文件大小：{size_text}</div>\n\
               <div>已下载次数：{}</div>\n\
               <div>有效期至：{expires_text}（剩余 {remaining_text}）</div>\n\
             </div>\n\
             <a class=\"btn\" href=\"{download_href}\" download>下载文件 / Download</a>\n\
           </main>\n\
         </body>\n\
         </html>",
        html_encode(&count_text)
    )
}

fn render_gone_html(drop: &DropSnapshot) -> String {
    let reason = if drop.revoked {
        "该下载链接已被发送方撤销。"
    } else if drop.max_downloads > 0 && drop.download_count >= drop.max_downloads {
        "该下载链接已达到最大下载次数。"
    } else {
        "该下载链接已过期或文件不可用。"
    };
    format!(
        "<!DOCTYPE html>\n\
         <html lang=\"zh-CN\">\n\
         <head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width, initial-scale=1\"><title>链接已失效</title></head>\n\
         <body style=\"font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', sans-serif; padding: 40px; text-align: center;\">\n\
         <h1>410 Gone</h1><p>{}</p></body></html>",
        html_encode(reason)
    )
}

async fn write_text_response(
    stream: &mut TcpStream,
    status_code: u16,
    reason: &str,
    content_type: &str,
    body: &str,
    is_head: bool,
    extra_headers: &str,
) -> anyhow::Result<()> {
    let bytes = body.as_bytes();
    let header = format!(
        "HTTP/1.1 {status_code} {reason}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         Cache-Control: no-store\r\n\
         X-Content-Type-Options: nosniff\r\n\
         Referrer-Policy: no-referrer\r\n\
         {extra_headers}Connection: close\r\n\r\n",
        bytes.len()
    );
    stream.write_all(header.as_bytes()).await?;
    if !is_head && !bytes.is_empty() {
        stream.write_all(bytes).await?;
    }
    stream.flush().await?;
    Ok(())
}

pub fn is_tailscale_ipv4(ip: IpAddr) -> bool {
    matches!(ip, IpAddr::V4(_)) && is_tail_address(ip)
}

pub fn is_private_lan_ipv4(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let b = v4.octets();
            b[0] == 10
                || (b[0] == 172 && (16..=31).contains(&b[1]))
                || (b[0] == 192 && b[1] == 168)
        }
        IpAddr::V6(_) => false,
    }
}

pub fn discover_candidate_addresses() -> Vec<IpAddr> {
    let mut tailscale = Vec::new();
    let mut lan = Vec::new();
    for s in crate::files::enumerate_local_addresses() {
        if let Ok(ip) = s.parse::<IpAddr>() {
            if is_tailscale_ipv4(ip) {
                tailscale.push(ip);
            } else if is_private_lan_ipv4(ip) {
                lan.push(ip);
            }
        }
    }
    tailscale.extend(lan);
    let loopback = IpAddr::V4(Ipv4Addr::LOCALHOST);
    if !tailscale.contains(&loopback) {
        tailscale.push(loopback);
    }
    tailscale
}
