use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::{Instant, sleep_until};
use tokio_util::sync::CancellationToken;

use crate::types::{ReadinessKind, ReadinessProbe};

const PING_REQUEST: &[u8] = br#"{"command":"ping"}"#;
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
const PROBE_RETRY_INTERVAL: Duration = Duration::from_millis(100);
const SINGLE_ATTEMPT_TIMEOUT: Duration = Duration::from_millis(300);

/// Result of a readiness probe execution.
#[derive(Debug, Clone)]
pub struct ProbeOutcome {
    pub ready: bool,
    pub cancelled: bool,
    pub message: String,
}

/// Runs a nonblocking, cancellable readiness probe until ready, timed out, or cancelled.
///
/// When `single_attempt` is `true`, performs one bounded 300ms probe attempt (matching legacy
/// `RefreshReadinessIfDegradedAsync`).
pub async fn wait_for_readiness(
    probe: &ReadinessProbe,
    cancel: &CancellationToken,
    single_attempt: bool,
) -> ProbeOutcome {
    match &probe.kind {
        ReadinessKind::None => {
            return ProbeOutcome {
                ready: true,
                cancelled: false,
                message: "process readiness".to_owned(),
            };
        }
        ReadinessKind::Other(kind) => {
            return ProbeOutcome {
                ready: false,
                cancelled: false,
                message: format!("unsupported readiness kind '{kind}'"),
            };
        }
        ReadinessKind::Pipe | ReadinessKind::UnixSocket | ReadinessKind::Tcp => {}
    }

    if probe.address.trim().is_empty() {
        return ProbeOutcome {
            ready: false,
            cancelled: false,
            message: format!("{} readiness address is empty", probe.kind.as_str()),
        };
    }

    let timeout = if single_attempt {
        SINGLE_ATTEMPT_TIMEOUT
    } else {
        probe.effective_timeout()
    };
    let deadline = Instant::now() + timeout;
    let mut last_error: Option<String> = None;

    while !cancel.is_cancelled() {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let attempt_fut = probe_once(&probe.kind, &probe.address);
        let attempt_res = tokio::select! {
            _ = cancel.cancelled() => {
                return ProbeOutcome {
                    ready: false,
                    cancelled: true,
                    message: "readiness cancelled".to_owned(),
                };
            }
            res = tokio::time::timeout_at(deadline, attempt_fut) => res,
        };

        match attempt_res {
            Ok(Ok(())) => {
                return ProbeOutcome {
                    ready: true,
                    cancelled: false,
                    message: format!("{} '{}' ready", probe.kind.as_str(), probe.address),
                };
            }
            Ok(Err(err)) => {
                last_error = Some(err);
                if single_attempt {
                    break;
                }
                let next_try = (Instant::now() + PROBE_RETRY_INTERVAL).min(deadline);
                if next_try <= Instant::now() {
                    break;
                }
                tokio::select! {
                    _ = cancel.cancelled() => {
                        return ProbeOutcome {
                            ready: false,
                            cancelled: true,
                            message: "readiness cancelled".to_owned(),
                        };
                    }
                    _ = sleep_until(next_try) => {}
                }
            }
            Err(_) => break,
        }
    }

    if cancel.is_cancelled() {
        return ProbeOutcome {
            ready: false,
            cancelled: true,
            message: "readiness cancelled".to_owned(),
        };
    }

    ProbeOutcome {
        ready: false,
        cancelled: false,
        message: format!(
            "{} '{}' readiness timed out after {} ms: {}",
            probe.kind.as_str(),
            probe.address,
            timeout.as_millis(),
            last_error.as_deref().unwrap_or("no response")
        ),
    }
}

async fn probe_once(kind: &ReadinessKind, address: &str) -> Result<(), String> {
    match kind {
        ReadinessKind::Tcp => TcpStream::connect(address)
            .await
            .map(|_| ())
            .map_err(|e| e.to_string()),
        ReadinessKind::UnixSocket => probe_unix_socket(address).await,
        ReadinessKind::Pipe => probe_named_pipe(address).await,
        ReadinessKind::None => Ok(()),
        ReadinessKind::Other(k) => Err(format!("unsupported readiness kind '{k}'")),
    }
}

#[cfg(unix)]
async fn probe_unix_socket(address: &str) -> Result<(), String> {
    let mut stream = tokio::net::UnixStream::connect(address)
        .await
        .map_err(|e| e.to_string())?;
    send_framed_ping(&mut stream).await
}

#[cfg(not(unix))]
async fn probe_unix_socket(_address: &str) -> Result<(), String> {
    Err("unix-socket readiness probe is not supported on this platform".to_owned())
}

#[cfg(windows)]
async fn probe_named_pipe(address: &str) -> Result<(), String> {
    use tokio::net::windows::named_pipe::ClientOptions;

    let pipe_path = if address.starts_with(r"\\.\pipe\") || address.starts_with(r"\\") {
        address.to_owned()
    } else {
        format!(r"\\.\pipe\{address}")
    };
    let mut client = ClientOptions::new()
        .open(&pipe_path)
        .map_err(|e| e.to_string())?;
    send_framed_ping(&mut client).await
}

#[cfg(not(windows))]
async fn probe_named_pipe(_address: &str) -> Result<(), String> {
    Err("named pipe readiness probe is only supported on Windows".to_owned())
}

/// Sends a legacy 4-byte little-endian length-prefixed JSON `{"command":"ping"}` frame
/// and requires an `{"ok": true}` response frame.
async fn send_framed_ping<S>(stream: &mut S) -> Result<(), String>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let len = u32::try_from(PING_REQUEST.len()).map_err(|_| "ping payload too large".to_owned())?;
    stream
        .write_all(&len.to_le_bytes())
        .await
        .map_err(|e| e.to_string())?;
    stream
        .write_all(PING_REQUEST)
        .await
        .map_err(|e| e.to_string())?;
    stream.flush().await.map_err(|e| e.to_string())?;

    let mut header = [0u8; 4];
    stream
        .read_exact(&mut header)
        .await
        .map_err(|e| e.to_string())?;
    let response_len = u32::from_le_bytes(header) as usize;
    if response_len == 0 || response_len > MAX_RESPONSE_BYTES {
        return Err(format!(
            "readiness response length {response_len} is invalid"
        ));
    }

    let mut payload = vec![0u8; response_len];
    stream
        .read_exact(&mut payload)
        .await
        .map_err(|e| e.to_string())?;
    let json: serde_json::Value = serde_json::from_slice(&payload).map_err(|e| e.to_string())?;
    if json.get("ok").and_then(|v| v.as_bool()) == Some(true) {
        Ok(())
    } else {
        Err("readiness response did not report ok=true".to_owned())
    }
}
