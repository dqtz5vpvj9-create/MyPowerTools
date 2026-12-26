//! Bounded, explicit opt-in execution contract for external `native` / `stdio-jsonrpc` tools.
//!
//! External stdio tool processes are disabled unless the caller explicitly sets `allow_exec = true`
//! (CLI flag `--allow-stdio-exec`). All invocations enforce timeout, argument count, request size,
//! stdout/stderr byte caps, minimal environment forwarding (no `MPT_*` secrets), and kill-on-drop.

use crate::paths::resolve_package_relative;
use crate::redact::redact;
use crate::tools::ToolRuntimeManifest;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::process::Command;

/// Minimum allowed timeout matching `schemas/tool.schema.json`.
pub const MIN_TIMEOUT_MS: u64 = 100;
/// Maximum allowed timeout matching `schemas/tool.schema.json`.
pub const MAX_TIMEOUT_MS: u64 = 120_000;
/// Default request payload cap (1 MiB).
pub const DEFAULT_MAX_REQUEST_BYTES: usize = 1024 * 1024;
/// Hard ceiling for request payloads (4 MiB).
pub const HARD_MAX_REQUEST_BYTES: usize = 4 * 1024 * 1024;
/// Default stdout capture cap (1 MiB).
pub const DEFAULT_MAX_STDOUT_BYTES: usize = 1024 * 1024;
/// Hard ceiling for stdout capture (16 MiB).
pub const HARD_MAX_STDOUT_BYTES: usize = 16 * 1024 * 1024;
/// Default stderr capture cap (256 KiB).
pub const DEFAULT_MAX_STDERR_BYTES: usize = 256 * 1024;
/// Hard ceiling for stderr capture (4 MiB).
pub const HARD_MAX_STDERR_BYTES: usize = 4 * 1024 * 1024;
/// Default maximum argument count.
pub const DEFAULT_MAX_ARGS: usize = 64;

/// Essential OS environment variables forwarded to opted-in external stdio tools.
/// Deliberately excludes `MPT_*` credentials and data-root overrides.
const SAFE_ENV_VARS: &[&str] = &[
    "PATH",
    "SYSTEMROOT",
    "COMSPEC",
    "TEMP",
    "TMP",
    "HOME",
    "USERPROFILE",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "LOCALAPPDATA",
    "APPDATA",
];

/// Security and resource bounds for executing an external `stdio-jsonrpc` tool command.
#[derive(Debug, Clone)]
pub struct StdioExecutionPolicy {
    /// Explicit caller opt-in; execution is refused when `false`.
    pub allow_exec: bool,
    pub timeout: Duration,
    pub max_request_bytes: usize,
    pub max_stdout_bytes: usize,
    pub max_stderr_bytes: usize,
    pub max_args: usize,
}

impl Default for StdioExecutionPolicy {
    fn default() -> Self {
        Self {
            allow_exec: false,
            timeout: Duration::from_millis(5_000),
            max_request_bytes: DEFAULT_MAX_REQUEST_BYTES,
            max_stdout_bytes: DEFAULT_MAX_STDOUT_BYTES,
            max_stderr_bytes: DEFAULT_MAX_STDERR_BYTES,
            max_args: DEFAULT_MAX_ARGS,
        }
    }
}

impl StdioExecutionPolicy {
    /// Builds a validated policy using the runtime manifest timeout (clamped only on check).
    pub fn from_runtime(allow_exec: bool, runtime: &ToolRuntimeManifest) -> Result<Self, StdioError> {
        let timeout_ms = u64::try_from(runtime.timeout_ms).map_err(|_| {
            StdioError::InvalidConfig(format!(
                "runtime.timeoutMs ({}) must be between {MIN_TIMEOUT_MS} and {MAX_TIMEOUT_MS}.",
                runtime.timeout_ms
            ))
        })?;
        let policy = Self {
            allow_exec,
            timeout: Duration::from_millis(timeout_ms),
            ..Self::default()
        };
        policy.validate()?;
        Ok(policy)
    }

    /// Validates that all policy bounds fall inside hard safety limits.
    pub fn validate(&self) -> Result<(), StdioError> {
        let ms = self.timeout.as_millis() as u64;
        if !(MIN_TIMEOUT_MS..=MAX_TIMEOUT_MS).contains(&ms) {
            return Err(StdioError::InvalidConfig(format!(
                "timeout ({ms}ms) must be between {MIN_TIMEOUT_MS}ms and {MAX_TIMEOUT_MS}ms."
            )));
        }
        if self.max_request_bytes == 0 || self.max_request_bytes > HARD_MAX_REQUEST_BYTES {
            return Err(StdioError::InvalidConfig(format!(
                "max_request_bytes must be between 1 and {HARD_MAX_REQUEST_BYTES}."
            )));
        }
        if self.max_stdout_bytes == 0 || self.max_stdout_bytes > HARD_MAX_STDOUT_BYTES {
            return Err(StdioError::InvalidConfig(format!(
                "max_stdout_bytes must be between 1 and {HARD_MAX_STDOUT_BYTES}."
            )));
        }
        if self.max_stderr_bytes == 0 || self.max_stderr_bytes > HARD_MAX_STDERR_BYTES {
            return Err(StdioError::InvalidConfig(format!(
                "max_stderr_bytes must be between 1 and {HARD_MAX_STDERR_BYTES}."
            )));
        }
        if self.max_args == 0 || self.max_args > 256 {
            return Err(StdioError::InvalidConfig(
                "max_args must be between 1 and 256.".to_owned(),
            ));
        }
        Ok(())
    }
}

/// Validated invocation request for an external `stdio-jsonrpc` tool.
#[derive(Debug, Clone)]
pub struct StdioInvocationPlan {
    pub command: PathBuf,
    pub args: Vec<String>,
    pub working_dir: PathBuf,
}

/// Result returned from a bounded `stdio-jsonrpc` command execution.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StdioExecutionResult {
    pub invocation_id: String,
    pub command_id: String,
    pub state: String,
    pub success: bool,
    pub output: String,
    pub stderr: String,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
}

/// Typed errors produced by stdio-jsonrpc validation and execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StdioError {
    OptInRequired,
    InvalidConfig(String),
    PayloadTooLarge(String),
    OutputLimitExceeded(String),
    TimedOut(u64),
    SpawnFailed(String),
    ProtocolError(String),
}

impl StdioError {
    /// Returns the legacy `MptErrorCodes` code corresponding to this error.
    pub fn code(&self) -> &'static str {
        match self {
            Self::OptInRequired => "MPT_RUNTIME_POLICY_BLOCKED",
            Self::InvalidConfig(_) => "MPT_VALIDATION_FAILED",
            Self::PayloadTooLarge(_) => "MPT_VALIDATION_FAILED",
            Self::OutputLimitExceeded(_) => "MPT_RUNTIME_UNAVAILABLE",
            Self::TimedOut(_) => "MPT_COMMAND_TIMEOUT",
            Self::SpawnFailed(_) => "MPT_RUNTIME_UNAVAILABLE",
            Self::ProtocolError(_) => "MPT_RUNTIME_UNAVAILABLE",
        }
    }
}

impl std::fmt::Display for StdioError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::OptInRequired => write!(
                f,
                "External stdio-jsonrpc execution is disabled by default. Pass --allow-stdio-exec to opt in."
            ),
            Self::InvalidConfig(msg)
            | Self::PayloadTooLarge(msg)
            | Self::OutputLimitExceeded(msg)
            | Self::SpawnFailed(msg)
            | Self::ProtocolError(msg) => f.write_str(msg),
            Self::TimedOut(ms) => write!(f, "External stdio-jsonrpc process timed out after {ms}ms."),
        }
    }
}

impl std::error::Error for StdioError {}

/// Validates opt-in, transport kind, argument bounds, and executable path safety.
pub fn prepare_stdio_invocation(
    tool_dir: &Path,
    runtime: &ToolRuntimeManifest,
    policy: &StdioExecutionPolicy,
) -> Result<StdioInvocationPlan, StdioError> {
    if !policy.allow_exec {
        return Err(StdioError::OptInRequired);
    }
    policy.validate()?;

    if !runtime.transport.eq_ignore_ascii_case("stdio-jsonrpc") {
        return Err(StdioError::InvalidConfig(format!(
            "Unsupported external runtime transport '{}'; expected 'stdio-jsonrpc'.",
            runtime.transport
        )));
    }

    let raw_cmd = runtime.command.trim();
    if raw_cmd.is_empty() || raw_cmd.contains('\0') {
        return Err(StdioError::InvalidConfig(
            "stdio-jsonrpc runtime command is missing or contains NUL bytes.".to_owned(),
        ));
    }

    if runtime.args.len() > policy.max_args {
        return Err(StdioError::InvalidConfig(format!(
            "stdio-jsonrpc args count ({}) exceeds limit ({}).",
            runtime.args.len(),
            policy.max_args
        )));
    }
    for arg in &runtime.args {
        if arg.contains('\0') {
            return Err(StdioError::InvalidConfig(
                "stdio-jsonrpc argument must not contain NUL bytes.".to_owned(),
            ));
        }
    }

    // If the command looks like a relative path (contains path separators or starts with '.'),
    // keep it strictly confined inside `tool_dir` without following symlinks.
    let command = if raw_cmd.contains('/') || raw_cmd.contains('\\') || raw_cmd.starts_with('.') {
        resolve_package_relative(tool_dir, raw_cmd).map_err(StdioError::InvalidConfig)?
    } else {
        PathBuf::from(raw_cmd)
    };

    Ok(StdioInvocationPlan {
        command,
        args: runtime.args.clone(),
        working_dir: tool_dir.to_path_buf(),
    })
}

/// Builds the single-line JSON-RPC 2.0 request matching `StdioCompatModuleHost.cs`.
pub fn encode_request_line(
    invocation_id: &str,
    command_id: &str,
    args: &Value,
    max_bytes: usize,
) -> Result<Vec<u8>, StdioError> {
    if !args.is_object() {
        return Err(StdioError::InvalidConfig(
            "Command arguments must be a JSON object.".to_owned(),
        ));
    }
    let payload = json!({
        "jsonrpc": "2.0",
        "id": invocation_id,
        "method": "executeCommand",
        "commandId": command_id,
        "args": args,
    });
    let mut bytes = serde_json::to_vec(&payload)
        .map_err(|err| StdioError::InvalidConfig(format!("Failed to serialize JSON-RPC request: {err}")))?;
    bytes.push(b'\n');
    if bytes.len() > max_bytes {
        return Err(StdioError::PayloadTooLarge(format!(
            "JSON-RPC request ({} bytes) exceeds limit ({max_bytes} bytes).",
            bytes.len()
        )));
    }
    Ok(bytes)
}

/// Reads from `reader` into a buffer capped at `max_bytes`.
/// If `fail_on_overflow` is true, returns `OutputLimitExceeded` as soon as more than `max_bytes`
/// are produced; otherwise drains and discards excess bytes so the child cannot deadlock.
pub async fn read_bounded<R: AsyncRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
    fail_on_overflow: bool,
) -> Result<(Vec<u8>, bool), StdioError> {
    let mut buf = Vec::with_capacity(max_bytes.min(8192));
    let mut chunk = [0u8; 4096];
    let mut truncated = false;
    loop {
        let n = reader
            .read(&mut chunk)
            .await
            .map_err(|err| StdioError::ProtocolError(format!("Pipe read error: {err}")))?;
        if n == 0 {
            break;
        }
        let remaining = max_bytes.saturating_sub(buf.len());
        if n <= remaining {
            buf.extend_from_slice(&chunk[..n]);
        } else if fail_on_overflow {
            return Err(StdioError::OutputLimitExceeded(format!(
                "External stdio-jsonrpc stdout exceeded limit ({max_bytes} bytes)."
            )));
        } else {
            if remaining > 0 {
                buf.extend_from_slice(&chunk[..remaining]);
            }
            truncated = true;
        }
    }
    Ok((buf, truncated))
}

/// Runs the JSON-RPC 2.0 request/response exchange over arbitrary async pipes with bounds.
pub async fn exchange_stdio_jsonrpc<W, R, E>(
    stdin: &mut W,
    stdout: &mut R,
    stderr: &mut E,
    invocation_id: &str,
    command_id: &str,
    args: &Value,
    policy: &StdioExecutionPolicy,
) -> Result<(String, String), StdioError>
where
    W: AsyncWrite + Unpin,
    R: AsyncRead + Unpin,
    E: AsyncRead + Unpin,
{
    let request_line = encode_request_line(invocation_id, command_id, args, policy.max_request_bytes)?;
    let timeout_ms = policy.timeout.as_millis() as u64;

    tokio::time::timeout(policy.timeout, async {
        stdin
            .write_all(&request_line)
            .await
            .map_err(|err| StdioError::ProtocolError(format!("Failed writing request: {err}")))?;
        stdin
            .flush()
            .await
            .map_err(|err| StdioError::ProtocolError(format!("Failed flushing request: {err}")))?;
        stdin
            .shutdown()
            .await
            .map_err(|err| StdioError::ProtocolError(format!("Failed closing stdin: {err}")))?;

        let ((out_bytes, _), (err_bytes, err_truncated)) = tokio::try_join!(
            read_bounded(stdout, policy.max_stdout_bytes, true),
            read_bounded(stderr, policy.max_stderr_bytes, false),
        )?;
        let out_text = String::from_utf8_lossy(&out_bytes).into_owned();
        let mut err_text = redact(&String::from_utf8_lossy(&err_bytes));
        if err_truncated {
            err_text.push_str("\n[stderr truncated]");
        }
        Ok((out_text, err_text))
    })
    .await
    .map_err(|_| StdioError::TimedOut(timeout_ms))?
}

/// Parses a JSON-RPC 2.0 response line if `stdout` is JSON-RPC shaped; otherwise returns raw text.
pub fn interpret_response(
    invocation_id: &str,
    command_id: &str,
    exit_success: bool,
    stdout: &str,
    stderr: &str,
) -> Result<StdioExecutionResult, StdioError> {
    if !exit_success {
        return Ok(StdioExecutionResult {
            invocation_id: invocation_id.to_owned(),
            command_id: command_id.to_owned(),
            state: "failed".to_owned(),
            success: false,
            output: stderr.to_owned(),
            stderr: stderr.to_owned(),
            error_code: Some("MPT_RUNTIME_UNAVAILABLE".to_owned()),
            error_message: Some(if stderr.is_empty() {
                "External stdio-jsonrpc process exited with non-zero status.".to_owned()
            } else {
                stderr.to_owned()
            }),
        });
    }

    let trimmed = stdout.trim();
    if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(trimmed) {
        if obj.get("jsonrpc").and_then(Value::as_str) == Some("2.0") {
            if let Some(resp_id) = obj.get("id").and_then(Value::as_str) {
                if resp_id != invocation_id {
                    return Err(StdioError::ProtocolError(format!(
                        "JSON-RPC response id mismatch: expected '{invocation_id}', got '{resp_id}'."
                    )));
                }
            }
            if let Some(err_obj) = obj.get("error") {
                let msg = err_obj
                    .get("message")
                    .and_then(Value::as_str)
                    .map(redact)
                    .unwrap_or_else(|| redact(&err_obj.to_string()));
                return Ok(StdioExecutionResult {
                    invocation_id: invocation_id.to_owned(),
                    command_id: command_id.to_owned(),
                    state: "failed".to_owned(),
                    success: false,
                    output: String::new(),
                    stderr: stderr.to_owned(),
                    error_code: Some("MPT_RUNTIME_UNAVAILABLE".to_owned()),
                    error_message: Some(msg),
                });
            }
            let result_text = match obj.get("result") {
                Some(Value::String(s)) => s.clone(),
                Some(other) => other.to_string(),
                None => String::new(),
            };
            return Ok(StdioExecutionResult {
                invocation_id: invocation_id.to_owned(),
                command_id: command_id.to_owned(),
                state: "succeeded".to_owned(),
                success: true,
                output: result_text,
                stderr: stderr.to_owned(),
                error_code: None,
                error_message: None,
            });
        }
    }

    Ok(StdioExecutionResult {
        invocation_id: invocation_id.to_owned(),
        command_id: command_id.to_owned(),
        state: "succeeded".to_owned(),
        success: true,
        output: stdout.to_owned(),
        stderr: stderr.to_owned(),
        error_code: None,
        error_message: None,
    })
}

/// Executes an opted-in external `stdio-jsonrpc` tool command with strict process bounds.
pub async fn execute_stdio_command(
    tool_dir: &Path,
    runtime: &ToolRuntimeManifest,
    invocation_id: &str,
    command_id: &str,
    args: &Value,
    policy: &StdioExecutionPolicy,
) -> Result<StdioExecutionResult, StdioError> {
    let plan = prepare_stdio_invocation(tool_dir, runtime, policy)?;

    let mut cmd = Command::new(&plan.command);
    cmd.args(&plan.args)
        .current_dir(&plan.working_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .env_clear();

    for key in SAFE_ENV_VARS {
        if let Some(val) = std::env::var_os(key) {
            cmd.env(key, val);
        }
    }

    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = cmd.spawn().map_err(|err| {
        StdioError::SpawnFailed(format!(
            "Could not start '{}': {err}",
            plan.command.display()
        ))
    })?;

    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| StdioError::SpawnFailed("Child stdin was not captured.".to_owned()))?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| StdioError::SpawnFailed("Child stdout was not captured.".to_owned()))?;
    let mut stderr = child
        .stderr
        .take()
        .ok_or_else(|| StdioError::SpawnFailed("Child stderr was not captured.".to_owned()))?;

    let io_result = exchange_stdio_jsonrpc(
        &mut stdin,
        &mut stdout,
        &mut stderr,
        invocation_id,
        command_id,
        args,
        policy,
    )
    .await;

    let (out_text, err_text) = match io_result {
        Ok(pair) => pair,
        Err(err) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            return Err(err);
        }
    };

    let status = tokio::time::timeout(policy.timeout, child.wait())
        .await
        .map_err(|_| StdioError::TimedOut(policy.timeout.as_millis() as u64));
    let status = match status {
        Ok(Ok(s)) => s,
        Ok(Err(err)) => {
            let _ = child.kill().await;
            return Err(StdioError::SpawnFailed(format!(
                "Failed waiting for child process: {err}"
            )));
        }
        Err(err) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            return Err(err);
        }
    };

    interpret_response(invocation_id, command_id, status.success(), &out_text, &err_text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn sample_runtime() -> ToolRuntimeManifest {
        ToolRuntimeManifest {
            transport: "stdio-jsonrpc".to_owned(),
            command: "runtime.sh".to_owned(),
            args: vec!["--serve".to_owned()],
            timeout_ms: 1000,
            ..ToolRuntimeManifest::default()
        }
    }

    #[test]
    fn refuses_execution_without_explicit_opt_in() {
        let dir = std::env::temp_dir();
        let runtime = sample_runtime();
        let err = prepare_stdio_invocation(&dir, &runtime, &StdioExecutionPolicy::default())
            .unwrap_err();
        assert_eq!(err, StdioError::OptInRequired);
        assert_eq!(err.code(), "MPT_RUNTIME_POLICY_BLOCKED");
    }

    #[test]
    fn rejects_invalid_bounds_and_escaping_relative_commands() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("mpt-cli-stdio-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        let mut bad_rt = sample_runtime();
        bad_rt.timeout_ms = 50;
        assert!(StdioExecutionPolicy::from_runtime(true, &bad_rt).is_err());

        let mut escape_rt = sample_runtime();
        escape_rt.command = "../evil.exe".to_owned();
        let policy = StdioExecutionPolicy {
            allow_exec: true,
            ..StdioExecutionPolicy::default()
        };
        assert!(prepare_stdio_invocation(&dir, &escape_rt, &policy).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn duplex_exchange_enforces_byte_cap_and_redacts_stderr() {
        let (mut client_in, mut server_in) = tokio::io::duplex(4096);
        let (mut server_out, mut client_out) = tokio::io::duplex(4096);
        let (mut server_err, mut client_err) = tokio::io::duplex(4096);

        let policy = StdioExecutionPolicy {
            allow_exec: true,
            timeout: Duration::from_millis(500),
            max_stdout_bytes: 256,
            max_stderr_bytes: 64,
            ..StdioExecutionPolicy::default()
        };

        let server = tokio::spawn(async move {
            let mut req_buf = Vec::new();
            server_in.read_to_end(&mut req_buf).await.unwrap();
            let req: Value = serde_json::from_slice(&req_buf).unwrap();
            assert_eq!(req["jsonrpc"], "2.0");
            assert_eq!(req["method"], "executeCommand");
            assert_eq!(req["commandId"], "demo.ping");
            server_out
                .write_all(br#"{"jsonrpc":"2.0","id":"inv-1","result":{"ok":true}}"#)
                .await
                .unwrap();
            server_out.shutdown().await.unwrap();
            server_err
                .write_all(b"debug token=secret1234567890")
                .await
                .unwrap();
            server_err.shutdown().await.unwrap();
        });

        let (out, err) = exchange_stdio_jsonrpc(
            &mut client_in,
            &mut client_out,
            &mut client_err,
            "inv-1",
            "demo.ping",
            &json!({ "x": 1 }),
            &policy,
        )
        .await
        .unwrap();
        server.await.unwrap();

        assert_eq!(err, "debug token=****");
        let parsed = interpret_response("inv-1", "demo.ping", true, &out, &err).unwrap();
        assert!(parsed.success);
        assert_eq!(parsed.output, r#"{"ok":true}"#);
    }

    #[tokio::test]
    async fn duplex_exchange_rejects_stdout_overflow_and_mismatched_id() {
        let (mut client_in, mut server_in) = tokio::io::duplex(1024);
        let (mut server_out, mut client_out) = tokio::io::duplex(1024);
        let (mut server_err, mut client_err) = tokio::io::duplex(1024);

        let policy = StdioExecutionPolicy {
            allow_exec: true,
            timeout: Duration::from_millis(500),
            max_stdout_bytes: 16,
            ..StdioExecutionPolicy::default()
        };

        tokio::spawn(async move {
            let mut drain = Vec::new();
            let _ = server_in.read_to_end(&mut drain).await;
            let _ = server_out.write_all(&[b'x'; 64]).await;
            let _ = server_out.shutdown().await;
            let _ = server_err.shutdown().await;
        });

        let err = exchange_stdio_jsonrpc(
            &mut client_in,
            &mut client_out,
            &mut client_err,
            "inv-2",
            "demo.big",
            &json!({}),
            &policy,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, StdioError::OutputLimitExceeded(_)));

        let mismatch = interpret_response(
            "expected",
            "demo.ping",
            true,
            r#"{"jsonrpc":"2.0","id":"wrong","result":"ok"}"#,
            "",
        )
        .unwrap_err();
        assert!(matches!(mismatch, StdioError::ProtocolError(_)));
    }
}
