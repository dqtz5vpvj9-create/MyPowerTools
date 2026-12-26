//! Signed HTTP polling client using OpenSSH Ed25519 keys (`ssh-key` +
//! `ed25519-dalek` + URL-safe Base64) and `reqwest` 0.12 (`rustls-tls`).
//!
//! Preserves exact protocol parity with `RemoteNotificationHttpPoller.cs`:
//! - Signs literal ASCII `"hello"` with the configured unencrypted OpenSSH Ed25519 key.
//! - Encodes signature as URL-safe Base64 WITH `=` padding (`+` -> `-`, `/` -> `_`).
//! - Caches only the deterministic signature by `(path, modified, len)`, never private key bytes.
//! - Sends `GET {endpoint}/pull?channel=...&sig=...&limit=...[&since=...]` with
//!   `User-Agent: MyPowerTools/RemoteNotifications`.
//! - Retries up to 3 attempts (15s timeout each, 300ms * attempt backoff) and redacts `sig=`.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{Ordering, compiler_fence};
use std::sync::{Mutex, OnceLock, RwLock};
use std::time::{Duration, SystemTime};

use base64::{Engine as _, engine::general_purpose::URL_SAFE};
use ed25519_dalek::{Signer as _, SigningKey};
use serde::Deserialize;
use ssh_key::PrivateKey;
use ssh_key::private::KeypairData;
use tokio_util::sync::CancellationToken;

use crate::model::{
    PullResult, RemoteNotificationRecord, RemoteNotificationSettings, sanitize_signature,
    url_encode,
};
use crate::settings::expand_path;

pub const PULL_LIMIT: usize = 20;
pub const MAXIMUM_ATTEMPTS: usize = 3;
pub const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
pub const USER_AGENT: &str = "MyPowerTools/RemoteNotifications";
const HANDSHAKE_MESSAGE: &[u8] = b"hello";

fn zeroize_bytes(buf: &mut [u8]) {
    for b in buf.iter_mut() {
        unsafe { std::ptr::write_volatile(b, 0) };
    }
    compiler_fence(Ordering::SeqCst);
}

/// Clears the cached deterministic handshake signature (e.g., after a key change or settings reload).
pub fn invalidate_handshake_cache() {
    if let Some(gate) = HANDSHAKE_CACHE.get()
        && let Ok(mut guard) = gate.lock()
    {
        *guard = None;
    }
}

#[derive(Debug, Clone)]
struct CachedHandshake {
    path: PathBuf,
    modified: Option<SystemTime>,
    len: u64,
    signature: String,
}

static HANDSHAKE_CACHE: OnceLock<Mutex<Option<CachedHandshake>>> = OnceLock::new();
static SHARED_CLIENT: OnceLock<RwLock<reqwest::Client>> = OnceLock::new();

fn build_http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .pool_idle_timeout(Duration::from_secs(600))
        .pool_max_idle_per_host(2)
        .gzip(true)
        .deflate(true)
        .connect_timeout(REQUEST_TIMEOUT)
        .user_agent(USER_AGENT)
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

fn shared_client() -> reqwest::Client {
    let lock = SHARED_CLIENT.get_or_init(|| RwLock::new(build_http_client()));
    lock.read()
        .map(|guard| guard.clone())
        .unwrap_or_else(|_| build_http_client())
}

/// Drops pooled sockets after a network route change so DNS/TLS re-resolve.
pub fn reset_connections_after_network_change() {
    let lock = SHARED_CLIENT.get_or_init(|| RwLock::new(build_http_client()));
    if let Ok(mut guard) = lock.write() {
        *guard = build_http_client();
    }
}

/// Signs the fixed handshake string `"hello"` using an unencrypted OpenSSH Ed25519 key.
pub fn sign_handshake(private_key_path: &Path) -> Result<String, String> {
    let meta = fs::metadata(private_key_path).map_err(|_| {
        format!(
            "The SSH signing key was not found at the configured path: {}",
            private_key_path.display()
        )
    })?;
    if !meta.is_file() {
        return Err(format!(
            "The SSH signing key was not found at the configured path: {}",
            private_key_path.display()
        ));
    }

    let canonical = fs::canonicalize(private_key_path)
        .unwrap_or_else(|_| private_key_path.to_path_buf());
    let modified = meta.modified().ok();
    let len = meta.len();

    let cache_gate = HANDSHAKE_CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(guard) = cache_gate.lock()
        && let Some(cached) = guard.as_ref()
        && cached.path == canonical
        && cached.modified == modified
        && cached.len == len
    {
        return Ok(cached.signature.clone());
    }

    let signature = sign_handshake_uncached(private_key_path)?;
    if let Ok(mut guard) = cache_gate.lock() {
        *guard = Some(CachedHandshake {
            path: canonical,
            modified,
            len,
            signature: signature.clone(),
        });
    }
    Ok(signature)
}

fn sign_handshake_uncached(private_key_path: &Path) -> Result<String, String> {
    let mut raw = fs::read(private_key_path).map_err(|_| {
        format!(
            "The SSH signing key was not found at the configured path: {}",
            private_key_path.display()
        )
    })?;

    let parsed = (|| -> Result<PrivateKey, String> {
        let text = std::str::from_utf8(&raw).map_err(|_| {
            "The SSH signing key is not an OpenSSH private key.".to_owned()
        })?;
        if !text.contains("BEGIN OPENSSH PRIVATE KEY") {
            return Err("The SSH signing key is not an OpenSSH private key.".to_owned());
        }
        PrivateKey::from_openssh(text).map_err(|e| {
            format!(
                "The SSH signing key could not be read. Use an unencrypted OpenSSH Ed25519 key. ({e})"
            )
        })
    })();

    zeroize_bytes(&mut raw);

    let key = parsed?;
    if key.is_encrypted() {
        return Err(
            "The SSH signing key could not be read. Use an unencrypted OpenSSH Ed25519 key."
                .to_owned(),
        );
    }

    let KeypairData::Ed25519(keypair) = key.key_data() else {
        return Err("The SSH signing key must use Ed25519.".to_owned());
    };

    let mut secret_bytes = keypair.private.to_bytes();
    let signing_key = SigningKey::from_bytes(&secret_bytes);
    zeroize_bytes(&mut secret_bytes);

    let sig = signing_key.sign(HANDSHAKE_MESSAGE);
    // C# uses Convert.ToBase64String(signature).Replace('+', '-').Replace('/', '_'),
    // which preserves standard '=' padding.
    Ok(URL_SAFE.encode(sig.to_bytes()))
}

/// Builds the exact `/pull` URL preserving legacy parameter order and encoding.
pub fn build_pull_url(
    endpoint: &str,
    channel: &str,
    signature: &str,
    since: &str,
    limit: usize,
) -> String {
    let clamped_limit = limit.clamp(1, 2000);
    let mut query = format!(
        "channel={}&sig={}&limit={}",
        url_encode(channel),
        url_encode(signature),
        clamped_limit,
    );
    if !since.trim().is_empty() {
        query.push_str("&since=");
        query.push_str(&url_encode(since));
    }
    format!("{}/pull?{query}", endpoint.trim_end_matches('/'))
}

#[derive(Debug, Deserialize)]
struct PullEnvelope {
    notifications: Option<Vec<PullNotification>>,
}

#[derive(Debug, Deserialize)]
struct PullNotification {
    id: Option<String>,
    message_id: Option<String>,
    channel: Option<String>,
    message: Option<String>,
    icon: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::model::deserialize_opt_string_or_number"
    )]
    timestamp: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::model::deserialize_opt_string_or_number"
    )]
    server_timestamp: Option<String>,
    session_id: Option<String>,
    session_name: Option<String>,
    source_client: Option<String>,
    source_event_id: Option<String>,
    source_message_id: Option<String>,
    content_kind: Option<String>,
    stop_reason: Option<String>,
}

/// Performs signed pulls against a configured notification server endpoint.
pub struct HttpPoller {
    client: reqwest::Client,
    endpoint: String,
    channel: String,
    private_key_path: PathBuf,
}

impl HttpPoller {
    pub fn from_settings(settings: &RemoteNotificationSettings) -> Result<Self, String> {
        let validated = settings.validate()?;
        let key_path = expand_path(&validated.private_key_path)?;
        Ok(Self {
            client: shared_client(),
            endpoint: validated.endpoint(),
            channel: validated.channel,
            private_key_path: key_path,
        })
    }

    pub fn with_client(
        client: reqwest::Client,
        endpoint: String,
        channel: String,
        private_key_path: PathBuf,
    ) -> Self {
        Self {
            client,
            endpoint,
            channel,
            private_key_path,
        }
    }

    /// Pulls notifications with retry/backoff and cooperative cancellation.
    /// Returns `None` if `cancel` fired.
    pub async fn pull(
        &self,
        since: &str,
        limit: Option<usize>,
        cancel: &CancellationToken,
    ) -> Option<PullResult> {
        let signature = match sign_handshake(&self.private_key_path) {
            Ok(sig) => sig,
            Err(err) => {
                return Some(PullResult {
                    state: "error".to_owned(),
                    notifications: Vec::new(),
                    error: sanitize_signature(&err),
                });
            }
        };

        let url = build_pull_url(
            &self.endpoint,
            &self.channel,
            &signature,
            since,
            limit.unwrap_or(PULL_LIMIT),
        );

        let mut last_error = "Connection failed".to_owned();
        for attempt in 0..MAXIMUM_ATTEMPTS {
            if cancel.is_cancelled() {
                return None;
            }
            if attempt > 0 {
                let backoff = Duration::from_millis((300 * attempt) as u64);
                tokio::select! {
                    _ = cancel.cancelled() => return None,
                    _ = tokio::time::sleep(backoff) => {}
                }
            }

            match self.send_once(&url, cancel).await {
                SendOutcome::Cancelled => return None,
                SendOutcome::Done(result) => return Some(result),
                SendOutcome::RetryableError(err) => last_error = err,
            }
        }

        Some(PullResult {
            state: "error".to_owned(),
            notifications: Vec::new(),
            error: last_error,
        })
    }

    /// Single-attempt probe used by "Test connection and signing" in Settings.
    pub async fn test_once(&self, cancel: &CancellationToken) -> Option<PullResult> {
        let signature = match sign_handshake(&self.private_key_path) {
            Ok(sig) => sig,
            Err(err) => {
                return Some(PullResult {
                    state: "error".to_owned(),
                    notifications: Vec::new(),
                    error: sanitize_signature(&err),
                });
            }
        };
        let url = build_pull_url(&self.endpoint, &self.channel, &signature, "", 1);
        match self.send_once(&url, cancel).await {
            SendOutcome::Cancelled => None,
            SendOutcome::Done(result) => Some(result),
            SendOutcome::RetryableError(err) => Some(PullResult {
                state: "error".to_owned(),
                notifications: Vec::new(),
                error: err,
            }),
        }
    }

    async fn send_once(&self, url: &str, cancel: &CancellationToken) -> SendOutcome {
        let req_fut = self.client.get(url).timeout(REQUEST_TIMEOUT).send();
        let response = tokio::select! {
            _ = cancel.cancelled() => return SendOutcome::Cancelled,
            res = req_fut => match res {
                Ok(resp) => resp,
                Err(err) => {
                    return SendOutcome::RetryableError(if err.is_timeout() {
                        "Request timed out".to_owned()
                    } else {
                        summarize_request_error(&err.to_string())
                    });
                }
            }
        };

        let status = response.status();
        if let Some(cl) = response.content_length()
            && cl > MAX_RESPONSE_BYTES as u64
        {
            return SendOutcome::Done(PullResult {
                state: "error".to_owned(),
                notifications: Vec::new(),
                error: format!("Notification response exceeded maximum size ({MAX_RESPONSE_BYTES} bytes)."),
            });
        }
        let mut resp = response;
        let mut body_bytes = Vec::new();
        loop {
            let chunk = tokio::select! {
                _ = cancel.cancelled() => return SendOutcome::Cancelled,
                res = resp.chunk() => match res {
                    Ok(Some(bytes)) => bytes,
                    Ok(None) => break,
                    Err(err) => {
                        return SendOutcome::RetryableError(if err.is_timeout() {
                            "Request timed out".to_owned()
                        } else {
                            summarize_request_error(&err.to_string())
                        });
                    }
                }
            };
            if body_bytes.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
                return SendOutcome::Done(PullResult {
                    state: "error".to_owned(),
                    notifications: Vec::new(),
                    error: format!("Notification response exceeded maximum size ({MAX_RESPONSE_BYTES} bytes)."),
                });
            }
            body_bytes.extend_from_slice(&chunk);
        }
        let body = String::from_utf8_lossy(&body_bytes);

        if !status.is_success() {
            let detail: String = body.chars().take(200).collect();
            let state = if status == reqwest::StatusCode::UNAUTHORIZED {
                "auth"
            } else {
                "error"
            };
            return SendOutcome::Done(PullResult {
                state: state.to_owned(),
                notifications: Vec::new(),
                error: sanitize_signature(&format!("HTTP {}: {detail}", status.as_u16())),
            });
        }

        let envelope: PullEnvelope = match serde_json::from_str(&body) {
            Ok(env) => env,
            Err(err) => {
                return SendOutcome::Done(PullResult {
                    state: "error".to_owned(),
                    notifications: Vec::new(),
                    error: format!("Notification response was invalid: {err}"),
                });
            }
        };

        let notifications: Vec<RemoteNotificationRecord> = envelope
            .notifications
            .unwrap_or_default()
            .into_iter()
            .filter_map(|item| {
                let message = item.message.unwrap_or_default();
                if message.trim().is_empty() {
                    return None;
                }
                let id = item.id.or(item.message_id).unwrap_or_default();
                let channel = match item.channel {
                    Some(c) if !c.trim().is_empty() => c,
                    _ => self.channel.clone(),
                };
                let icon = match item.icon {
                    Some(ic) if !ic.trim().is_empty() => ic,
                    _ => "info".to_owned(),
                };
                Some(RemoteNotificationRecord {
                    id,
                    channel,
                    message,
                    icon,
                    timestamp: item.timestamp.unwrap_or_default(),
                    server_timestamp: item.server_timestamp.unwrap_or_default(),
                    session_id: item.session_id.unwrap_or_default(),
                    session_name: item.session_name.unwrap_or_default(),
                    source_client: item.source_client.unwrap_or_default(),
                    source_event_id: item.source_event_id.unwrap_or_default(),
                    source_message_id: item.source_message_id.unwrap_or_default(),
                    content_kind: item.content_kind.unwrap_or_default(),
                    stop_reason: item.stop_reason.unwrap_or_default(),
                })
            })
            .collect();

        let state = if notifications.is_empty() {
            "idle"
        } else {
            "ok"
        };
        SendOutcome::Done(PullResult {
            state: state.to_owned(),
            notifications,
            error: String::new(),
        })
    }
}

enum SendOutcome {
    Cancelled,
    Done(PullResult),
    RetryableError(String),
}

fn summarize_request_error(value: &str) -> String {
    let sanitized = sanitize_signature(value);
    if sanitized
        .to_ascii_lowercase()
        .contains("unexpected_eof_while_reading")
    {
        return "TLS connection closed early by server".to_owned();
    }
    if sanitized.chars().count() <= 300 {
        sanitized
    } else {
        sanitized.chars().take(300).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signature, Verifier as _, VerifyingKey};
    use ssh_key::{Algorithm, LineEnding};
    use std::sync::atomic::AtomicU64;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let id = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "mpt_rn_poller_{}_{}_{}",
                tag,
                std::process::id(),
                id
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write_test_ed25519_key(dir: &Path) -> (PathBuf, VerifyingKey) {
        let seed = [7u8; 32];
        let dalek = SigningKey::from_bytes(&seed);
        let ssh_priv = ssh_key::private::Ed25519PrivateKey::from_bytes(&seed);
        let ssh_pub = ssh_key::public::Ed25519PublicKey::try_from(
            dalek.verifying_key().as_bytes().as_slice(),
        )
        .unwrap();
        let kp = ssh_key::private::Ed25519Keypair {
            public: ssh_pub,
            private: ssh_priv,
        };
        let key = PrivateKey::new(KeypairData::Ed25519(kp), "test@mpt").unwrap();
        let openssh = key.to_openssh(LineEnding::LF).unwrap();
        let path = dir.join("id_ed25519");
        fs::write(&path, openssh.as_bytes()).unwrap();
        assert_eq!(key.algorithm(), Algorithm::Ed25519);
        (path, dalek.verifying_key())
    }

    #[test]
    fn signs_hello_with_url_safe_padded_base64() {
        let tmp = TempDir::new("sign");
        let (key_path, verifying_key) = write_test_ed25519_key(tmp.path());
        let sig_b64 = sign_handshake(&key_path).unwrap();
        assert!(sig_b64.ends_with("=="), "must keep '=' padding: {sig_b64}");
        assert!(!sig_b64.contains('+'));
        assert!(!sig_b64.contains('/'));

        let sig_bytes = URL_SAFE.decode(&sig_b64).unwrap();
        let sig = Signature::from_slice(&sig_bytes).unwrap();
        assert!(verifying_key.verify(b"hello", &sig).is_ok());
    }

    #[test]
    fn build_pull_url_clamps_limit_and_encodes_params() {
        let url = build_pull_url("https://example.com:8888/", "a b", "x+y/z==", "2026-01-01T00:00:00+08:00", 9999);
        assert!(url.starts_with("https://example.com:8888/pull?"));
        assert!(url.contains("channel=a%20b"));
        assert!(url.contains("sig=x%2By%2Fz%3D%3D"));
        assert!(url.contains("limit=2000"));
        assert!(url.contains("since=2026-01-01T00%3A00%3A00%2B08%3A00"));

        let no_since = build_pull_url("http://127.0.0.1:8080", "default", "sig", "  ", 0);
        assert!(no_since.contains("limit=1"));
        assert!(!no_since.contains("since="));
    }

    #[tokio::test]
    async fn pulls_notifications_from_local_loopback_server() {
        let tmp = TempDir::new("http");
        let (key_path, verifying_key) = write_test_ed25519_key(tmp.path());

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let n = socket.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).into_owned();
            let first_line = req.lines().next().unwrap_or("").to_owned();
            let payload = r#"{"notifications":[{"id":"m1","message":"[Codex] local ok","icon":"codex","timestamp":"2026-01-01T10:00:00Z","server_timestamp":"2026-01-01T10:00:01Z"},{"id":"blank","message":"   "}]}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                payload.len()
            );
            socket.write_all(resp.as_bytes()).await.unwrap();
            first_line
        });

        let poller = HttpPoller::with_client(
            build_http_client(),
            format!("http://{}", addr),
            "default".into(),
            key_path,
        );
        let cancel = CancellationToken::new();
        let result = poller.pull("2026-01-01T09:00:00Z", Some(20), &cancel).await.unwrap();
        let req_line = server.await.unwrap();

        assert!(req_line.starts_with("GET /pull?"));
        let query = req_line
            .split_whitespace()
            .nth(1)
            .unwrap()
            .split_once('?')
            .unwrap()
            .1;
        let sig_encoded = query
            .split('&')
            .find_map(|kv| kv.strip_prefix("sig="))
            .unwrap();
        let sig_b64 = crate::model::url_decode(sig_encoded);
        let sig_bytes = URL_SAFE.decode(&sig_b64).unwrap();
        let sig = Signature::from_slice(&sig_bytes).unwrap();
        assert!(verifying_key.verify(b"hello", &sig).is_ok());

        assert_eq!(result.state, "ok");
        assert_eq!(result.notifications.len(), 1);
        assert_eq!(result.notifications[0].id, "m1");
        assert_eq!(result.notifications[0].channel, "default");
        assert_eq!(result.notifications[0].icon, "codex");
    }

    #[tokio::test]
    async fn handles_401_as_auth_and_redacts_signature() {
        let tmp = TempDir::new("auth");
        let (key_path, _) = write_test_ed25519_key(tmp.path());

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 2048];
            let _ = socket.read(&mut buf).await;
            let body = "bad sig=abc123";
            let resp = format!(
                "HTTP/1.1 401 Unauthorized\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(resp.as_bytes()).await.unwrap();
        });

        let poller = HttpPoller::with_client(
            build_http_client(),
            format!("http://{}", addr),
            "default".into(),
            key_path,
        );
        let cancel = CancellationToken::new();
        let result = poller.test_once(&cancel).await.unwrap();
        server.await.unwrap();

        assert_eq!(result.state, "auth");
        assert!(!result.error.contains("abc123"));
        assert!(result.error.contains("sig=<redacted>"));
    }

    #[tokio::test]
    async fn retries_transient_closes_and_handles_idle_and_invalid_json() {
        let tmp = TempDir::new("retry");
        let (key_path, _) = write_test_ed25519_key(tmp.path());

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for attempt in 0..3 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 2048];
                let _ = sock.read(&mut buf).await;
                if attempt < 2 {
                    // Abrupt close triggers retryable transport error.
                    drop(sock);
                    continue;
                }
                let payload = r#"{"notifications":[]}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let poller = HttpPoller::with_client(
            build_http_client(),
            format!("http://{}", addr),
            "default".into(),
            key_path.clone(),
        );
        let cancel = CancellationToken::new();
        let res = poller.pull("", None, &cancel).await.unwrap();
        server.await.unwrap();
        assert_eq!(res.state, "idle");
        assert!(res.is_success());

        // Invalid JSON response must return error state cleanly.
        let bad_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let bad_addr = bad_listener.local_addr().unwrap();
        let bad_server = tokio::spawn(async move {
            let (mut sock, _) = bad_listener.accept().await.unwrap();
            let mut buf = [0u8; 2048];
            let _ = sock.read(&mut buf).await;
            let payload = "{ not json";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                payload.len()
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        });
        let bad_poller = HttpPoller::with_client(
            build_http_client(),
            format!("http://{}", bad_addr),
            "default".into(),
            key_path,
        );
        let bad_res = bad_poller.test_once(&cancel).await.unwrap();
        bad_server.await.unwrap();
        assert_eq!(bad_res.state, "error");
        assert!(bad_res.error.to_ascii_lowercase().contains("invalid"));
    }

    #[tokio::test]
    async fn missing_and_non_openssh_keys_fail_without_network() {
        let tmp = TempDir::new("badkey");
        let missing = tmp.path().join("missing_key");
        let poller = HttpPoller::with_client(
            build_http_client(),
            "http://127.0.0.1:1".into(),
            "default".into(),
            missing,
        );
        let cancel = CancellationToken::new();
        let res = poller.pull("", None, &cancel).await.unwrap();
        assert_eq!(res.state, "error");
        assert!(res.error.contains("was not found"));

        let bogus = tmp.path().join("bogus_key");
        fs::write(&bogus, "SECRET-MATERIAL-NOT-PEM").unwrap();
        let err = sign_handshake(&bogus).unwrap_err();
        assert!(!err.contains("SECRET-MATERIAL"));
        assert!(err.contains("not an OpenSSH private key"));
        invalidate_handshake_cache();
    }

    #[tokio::test]
    async fn rejects_oversized_response_by_content_length() {
        let tmp = TempDir::new("oversized");
        let (key_path, _) = write_test_ed25519_key(tmp.path());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 2048];
            let _ = sock.read(&mut buf).await;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                MAX_RESPONSE_BYTES + 1
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        });

        let poller = HttpPoller::with_client(
            build_http_client(),
            format!("http://{}", addr),
            "default".into(),
            key_path,
        );
        let res = poller.test_once(&CancellationToken::new()).await.unwrap();
        server.await.unwrap();
        assert_eq!(res.state, "error");
        assert!(res.error.contains("maximum size"));
    }

    #[tokio::test]
    async fn pulls_android_server_sync_fixture_with_numeric_timestamps_and_nulls() {
        let tmp = TempDir::new("android_sync_fixture");
        let (key_path, _) = write_test_ed25519_key(tmp.path());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await;
            let payload = r#"{
                "notifications": [
                    {
                        "id": "srv-1",
                        "channel": "",
                        "message": "[Claude] full body replacing truncated push",
                        "icon": null,
                        "timestamp": 1767261600000,
                        "server_timestamp": 1767261601,
                        "session_id": "sess-99",
                        "session_name": "Sync Parity",
                        "source_client": "claude",
                        "source_event_id": "evt-99",
                        "source_message_id": "msg-99",
                        "content_kind": null,
                        "stop_reason": "end_turn"
                    },
                    {
                        "id": "blank-1",
                        "message": "   "
                    }
                ]
            }"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                payload.len()
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        });

        let poller = HttpPoller::with_client(
            build_http_client(),
            format!("http://{}", addr),
            "ops".into(),
            key_path,
        );
        let res = poller.pull("", Some(50), &CancellationToken::new()).await.unwrap();
        server.await.unwrap();

        assert_eq!(res.state, "ok");
        assert_eq!(res.notifications.len(), 1);
        let rec = &res.notifications[0];
        assert_eq!(rec.id, "srv-1");
        assert_eq!(rec.channel, "ops");
        assert_eq!(rec.icon, "info");
        assert_eq!(rec.timestamp, "1767261600000");
        assert_eq!(rec.server_timestamp, "1767261601");
        assert_eq!(rec.session_id, "sess-99");
        assert_eq!(rec.session_name, "Sync Parity");
        assert_eq!(rec.source_client, "claude");
        assert_eq!(rec.source_event_id, "evt-99");
        assert_eq!(rec.source_message_id, "msg-99");
        assert_eq!(rec.content_kind, "");
        assert_eq!(rec.stop_reason, "end_turn");
    }
}
