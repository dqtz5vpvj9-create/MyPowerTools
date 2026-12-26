use std::future::Future;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use tokio::io::{AsyncRead, AsyncReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio_util::sync::CancellationToken;

use crate::model::{
    DEFAULT_CONDA_EXE, DEFAULT_SSH_TIMEOUT_SECS, ERR_COMMAND_CANCELLED, ERR_COMMAND_TIMEOUT,
    ERR_RUNTIME_UNAVAILABLE, ERR_VALIDATION_FAILED, MAX_SHELL_OUTPUT_BYTES_PER_STREAM,
    MAX_SHELL_OUTPUT_LINE_BYTES, MAX_SSH_OUTPUT_BYTES, is_valid_host,
};
use crate::redact::redact_secrets;
use crate::store::unique_token_hex;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
pub type OutputCallback = Arc<dyn Fn(&str) + Send + Sync>;

/// Injectable process runner so SSH upload/execute/cleanup flows are deterministically testable
/// without spawning real OpenSSH processes or making live connections.
pub trait ProcessRunner: Send + Sync {
    fn run<'a>(
        &'a self,
        program: &'a str,
        args: &'a [String],
        on_output: Option<OutputCallback>,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<i32>>;
}

#[derive(Debug, Clone)]
pub struct BoundedOutput {
    buffer: String,
    max_bytes: usize,
    captured_bytes: usize,
    pub truncated: bool,
    pub total_bytes: usize,
    pub line_count: usize,
}

impl BoundedOutput {
    pub fn new(max_bytes: usize) -> Self {
        Self {
            buffer: String::new(),
            max_bytes,
            captured_bytes: 0,
            truncated: false,
            total_bytes: 0,
            line_count: 0,
        }
    }

    pub fn append_line(&mut self, line: &str, max_line_bytes: usize) -> (String, bool) {
        self.line_count += 1;
        self.total_bytes += line.len() + 1;
        let (limited, line_truncated) = limit_utf8(line, max_line_bytes);
        if line_truncated {
            self.truncated = true;
        }
        self.append_raw(&format!("{limited}\n"));
        (limited, line_truncated)
    }

    pub fn append_ssh_line(&mut self, line: &str) {
        self.line_count += 1;
        self.total_bytes += line.len() + 1;
        let addition = format!("{line}\n");
        if self.buffer.len() + addition.len() <= self.max_bytes {
            self.buffer.push_str(&addition);
            self.captured_bytes = self.buffer.len();
            return;
        }

        self.truncated = true;
        let mut combined = String::with_capacity(self.buffer.len() + addition.len());
        combined.push_str(&self.buffer);
        combined.push_str(&addition);
        let tail_start = tail_char_boundary(&combined, self.max_bytes);
        let mut truncated_buf = String::from("... (output truncated) ...\n");
        truncated_buf.push_str(&combined[tail_start..]);
        self.buffer = truncated_buf;
        self.captured_bytes = self.buffer.len();
    }

    fn append_raw(&mut self, value: &str) {
        if self.captured_bytes >= self.max_bytes {
            self.truncated = true;
            return;
        }
        let bytes = value.len();
        if self.captured_bytes + bytes <= self.max_bytes {
            self.buffer.push_str(value);
            self.captured_bytes += bytes;
            return;
        }
        let remaining = self.max_bytes - self.captured_bytes;
        if remaining > 0 {
            let (slice, _) = limit_utf8(value, remaining);
            self.buffer.push_str(&slice);
            self.captured_bytes = self.max_bytes;
        }
        self.truncated = true;
    }

    pub fn text(&self) -> &str {
        &self.buffer
    }

    pub fn trimmed_summary(&self, max_chars: usize) -> String {
        let trimmed = self.buffer.trim();
        if trimmed.chars().count() <= max_chars {
            trimmed.to_owned()
        } else {
            let prefix: String = trimmed.chars().take(max_chars).collect();
            format!("{prefix}...")
        }
    }
}

fn limit_utf8(value: &str, max_bytes: usize) -> (String, bool) {
    if value.len() <= max_bytes {
        return (value.to_owned(), false);
    }
    let budget = max_bytes.saturating_sub(16);
    let mut out = String::new();
    let mut used = 0usize;
    for ch in value.chars() {
        let len = ch.len_utf8();
        if used + len > budget {
            break;
        }
        out.push(ch);
        used += len;
    }
    out.push_str("...[truncated]");
    (out, true)
}

fn tail_char_boundary(s: &str, keep_bytes: usize) -> usize {
    if s.len() <= keep_bytes {
        return 0;
    }
    let mut idx = s.len() - keep_bytes;
    while idx < s.len() && !s.is_char_boundary(idx) {
        idx += 1;
    }
    idx
}

#[derive(Debug, Clone)]
pub struct SshExecutionResult {
    pub exit_code: i32,
    pub output: String,
    pub truncated: bool,
    pub duration_ms: u64,
}

#[derive(Debug, Clone)]
pub struct ShellRunResult {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub duration_ms: u64,
    pub output_truncated: bool,
    pub stdout_bytes: usize,
    pub stderr_bytes: usize,
    pub stdout_lines: usize,
    pub stderr_lines: usize,
}

#[derive(Default)]
pub struct OpenSshProcessRunner;

impl OpenSshProcessRunner {
    pub fn ssh_executable() -> String {
        resolve_openssh_executable(if cfg!(windows) { "ssh.exe" } else { "ssh" })
    }

    pub fn scp_executable() -> String {
        resolve_openssh_executable(if cfg!(windows) { "scp.exe" } else { "scp" })
    }
}

impl ProcessRunner for OpenSshProcessRunner {
    fn run<'a>(
        &'a self,
        program: &'a str,
        args: &'a [String],
        on_output: Option<OutputCallback>,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<i32>> {
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err(anyhow!("{ERR_COMMAND_CANCELLED}: Cancelled"));
            }

            let mut cmd = Command::new(program);
            cmd.stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            #[cfg(windows)]
            cmd.creation_flags(CREATE_NO_WINDOW);

            for option in [
                "BatchMode=yes",
                "ConnectTimeout=10",
                "ServerAliveInterval=15",
                "ServerAliveCountMax=2",
            ] {
                cmd.arg("-o").arg(option);
            }
            for arg in args {
                cmd.arg(arg);
            }

            let mut child = cmd
                .spawn()
                .with_context(|| format!("{ERR_RUNTIME_UNAVAILABLE}: Failed to start '{program}'"))?;
            let pid = child.id();
            let stdout = child.stdout.take();
            let stderr = child.stderr.take();

            let out_cb = on_output.clone();
            let stdout_fut = async move {
                if let Some(stream) = stdout {
                    drain_lines(stream, out_cb).await;
                }
            };
            let err_cb = on_output;
            let stderr_fut = async move {
                if let Some(stream) = stderr {
                    drain_lines(stream, err_cb).await;
                }
            };

            let result = {
                let work = async {
                    let (wait_res, (), ()) = tokio::join!(child.wait(), stdout_fut, stderr_fut);
                    wait_res
                };
                tokio::select! {
                    () = cancel.cancelled() => None,
                    res = work => Some(res),
                }
            };
            let status = match result {
                Some(res) => {
                    res.with_context(|| format!("{ERR_RUNTIME_UNAVAILABLE}: Process wait failed"))?
                }
                None => {
                    kill_process_tree(pid, &mut child).await;
                    return Err(anyhow!("{ERR_COMMAND_CANCELLED}: Cancelled"));
                }
            };

            Ok(status.code().unwrap_or(-1))
        })
    }
}

pub struct SshCommandExecutor {
    runner: Arc<dyn ProcessRunner>,
    conda_exe: String,
    timeout: Duration,
}

impl Default for SshCommandExecutor {
    fn default() -> Self {
        Self::new(Arc::new(OpenSshProcessRunner))
    }
}

impl SshCommandExecutor {
    pub fn new(runner: Arc<dyn ProcessRunner>) -> Self {
        Self {
            runner,
            conda_exe: DEFAULT_CONDA_EXE.to_owned(),
            timeout: Duration::from_secs(DEFAULT_SSH_TIMEOUT_SECS),
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout.max(Duration::from_secs(1));
        self
    }

    pub async fn run(
        &self,
        host: &str,
        command: &str,
        input1: &str,
        input2: &str,
        on_output: Option<OutputCallback>,
        user_cancel: CancellationToken,
    ) -> Result<SshExecutionResult> {
        if !is_valid_host(host) {
            return Err(anyhow!("{ERR_VALIDATION_FAILED}: Invalid SSH host."));
        }
        if user_cancel.is_cancelled() {
            return Err(anyhow!("{ERR_COMMAND_CANCELLED}: Cancelled"));
        }
        let host = host.trim().to_owned();
        let started = Instant::now();

        let file1 = format!("mpt-remote-commands-{}.input1", unique_token_hex());
        let file2 = format!("mpt-remote-commands-{}.input2", unique_token_hex());
        let temp1 = std::env::temp_dir().join(&file1);
        let temp2 = std::env::temp_dir().join(&file2);

        let output_buf = Arc::new(Mutex::new(BoundedOutput::new(MAX_SSH_OUTPUT_BYTES)));
        let emit = {
            let output_buf = Arc::clone(&output_buf);
            let on_output = on_output.clone();
            Arc::new(move |line: &str| {
                let redacted = redact_secrets(line);
                output_buf
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .append_ssh_line(&redacted);
                if let Some(ref cb) = on_output {
                    cb(&redacted);
                }
            })
        };

        let exec_cancel = user_cancel.child_token();
        let mut upload_attempted = false;
        let execution_result: Result<i32> = async {
            tokio::fs::write(&temp1, input1.as_bytes())
                .await
                .with_context(|| format!("Failed to write temp input '{}'", temp1.display()))?;
            tokio::fs::write(&temp2, input2.as_bytes())
                .await
                .with_context(|| format!("Failed to write temp input '{}'", temp2.display()))?;

            emit("Uploading input files...");
            upload_attempted = true;
            let scp_args = vec![
                temp1.to_string_lossy().into_owned(),
                temp2.to_string_lossy().into_owned(),
                format!("{host}:/tmp/"),
            ];
            let upload_code = tokio::time::timeout(
                self.timeout,
                self.runner.run(
                    &OpenSshProcessRunner::scp_executable(),
                    &scp_args,
                    Some(emit.clone()),
                    exec_cancel.clone(),
                ),
            )
            .await
            .map_err(|_| {
                exec_cancel.cancel();
                anyhow!("{ERR_COMMAND_TIMEOUT}: Remote command exceeded the execution timeout.")
            })??;

            if upload_code != 0 {
                return Err(anyhow!(
                    "{ERR_RUNTIME_UNAVAILABLE}: Input upload failed (exit code {upload_code})."
                ));
            }

            if user_cancel.is_cancelled() {
                return Err(anyhow!("{ERR_COMMAND_CANCELLED}: Cancelled"));
            }

            emit("Executing remote command...");
            let remote_command = format!(
                "CONDA_EXE={} {} --file1 /tmp/{file1} --file2 /tmp/{file2}",
                self.conda_exe, command
            );
            let ssh_args = vec![host.clone(), remote_command];
            let exit_code = tokio::time::timeout(
                self.timeout,
                self.runner.run(
                    &OpenSshProcessRunner::ssh_executable(),
                    &ssh_args,
                    Some(emit.clone()),
                    exec_cancel.clone(),
                ),
            )
            .await
            .map_err(|_| {
                exec_cancel.cancel();
                anyhow!("{ERR_COMMAND_TIMEOUT}: Remote command exceeded the execution timeout.")
            })??;

            emit(if exit_code == 0 {
                "Execution complete"
            } else {
                "Execution failed"
            });
            Ok(exit_code)
        }
        .await;

        // Best-effort local cleanup.
        let _ = tokio::fs::remove_file(&temp1).await;
        let _ = tokio::fs::remove_file(&temp2).await;

        // Best-effort remote cleanup using a fresh uncancelled token bounded to 5 seconds.
        if upload_attempted {
            let cleanup_cancel = CancellationToken::new();
            let cleanup_args = vec![host, format!("rm -f /tmp/{file1} /tmp/{file2}")];
            let executable = OpenSshProcessRunner::ssh_executable();
            let mut cleanup_fut = self.runner.run(
                &executable,
                &cleanup_args,
                None,
                cleanup_cancel.clone(),
            );
            tokio::select! {
                _ = &mut cleanup_fut => {}
                () = tokio::time::sleep(Duration::from_secs(5)) => {
                    cleanup_cancel.cancel();
                    let _ = tokio::time::timeout(Duration::from_millis(250), cleanup_fut).await;
                }
            }
        }

        let (output, truncated) = {
            let guard = output_buf.lock().unwrap_or_else(|e| e.into_inner());
            (guard.text().to_owned(), guard.truncated)
        };

        let exit_code = execution_result?;
        Ok(SshExecutionResult {
            exit_code,
            output,
            truncated,
            duration_ms: started.elapsed().as_millis() as u64,
        })
    }
}

pub fn is_unix_absolute_command(command: &str) -> bool {
    command.trim_start().starts_with('/')
}

pub async fn run_local_shell_command(
    command_text: &str,
    timeout: Duration,
    user_cancel: CancellationToken,
) -> ShellRunResult {
    let started = Instant::now();
    let stdout_buf = Arc::new(Mutex::new(BoundedOutput::new(
        MAX_SHELL_OUTPUT_BYTES_PER_STREAM,
    )));
    let stderr_buf = Arc::new(Mutex::new(BoundedOutput::new(
        MAX_SHELL_OUTPUT_BYTES_PER_STREAM,
    )));

    let program = if cfg!(windows) { "pwsh.exe" } else { "/bin/sh" };
    let mut cmd = Command::new(program);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    #[cfg(windows)]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
        cmd.args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command", command_text]);
    }
    #[cfg(not(windows))]
    {
        cmd.args(["-lc", command_text]);
    }

    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) => {
            let message = if err.kind() == std::io::ErrorKind::NotFound {
                format!("{program} executable was not found on PATH.")
            } else {
                redact_secrets(&err.to_string())
            };
            return ShellRunResult {
                exit_code: -1,
                stdout: String::new(),
                stderr: message,
                duration_ms: started.elapsed().as_millis() as u64,
                output_truncated: false,
                stdout_bytes: 0,
                stderr_bytes: 0,
                stdout_lines: 0,
                stderr_lines: 0,
            };
        }
    };

    let pid = child.id();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();

    let out_sink = Arc::clone(&stdout_buf);
    let err_sink = Arc::clone(&stderr_buf);

    let out_fut = async move {
        if let Some(stream) = stdout {
            let cb: OutputCallback = Arc::new(move |line: &str| {
                let mut guard = out_sink.lock().unwrap_or_else(|e| e.into_inner());
                let _ = guard.append_line(line, MAX_SHELL_OUTPUT_LINE_BYTES);
            });
            drain_lines(stream, Some(cb)).await;
        }
    };
    let err_fut = async move {
        if let Some(stream) = stderr {
            let cb: OutputCallback = Arc::new(move |line: &str| {
                let mut guard = err_sink.lock().unwrap_or_else(|e| e.into_inner());
                let _ = guard.append_line(line, MAX_SHELL_OUTPUT_LINE_BYTES);
            });
            drain_lines(stream, Some(cb)).await;
        }
    };

    let outcome = {
        let work = tokio::time::timeout(timeout, async {
            let (wait_res, (), ()) = tokio::join!(child.wait(), out_fut, err_fut);
            wait_res
        });
        tokio::select! {
            () = user_cancel.cancelled() => None,
            res = work => Some(res),
        }
    };

    let Some(outcome) = outcome else {
        kill_process_tree(pid, &mut child).await;
        return ShellRunResult {
            exit_code: -1,
            stdout: String::new(),
            stderr: "Shell command was cancelled.".to_owned(),
            duration_ms: started.elapsed().as_millis() as u64,
            output_truncated: false,
            stdout_bytes: 0,
            stderr_bytes: 0,
            stdout_lines: 0,
            stderr_lines: 0,
        };
    };

    let exit_code = match outcome {
        Ok(Ok(status)) => status.code().unwrap_or(-1),
        Ok(Err(err)) => {
            return ShellRunResult {
                exit_code: -1,
                stdout: String::new(),
                stderr: redact_secrets(&err.to_string()),
                duration_ms: started.elapsed().as_millis() as u64,
                output_truncated: false,
                stdout_bytes: 0,
                stderr_bytes: 0,
                stdout_lines: 0,
                stderr_lines: 0,
            };
        }
        Err(_) => {
            kill_process_tree(pid, &mut child).await;
            return ShellRunResult {
                exit_code: -1,
                stdout: String::new(),
                stderr: format!("Shell command timed out after {}s.", timeout.as_secs()),
                duration_ms: started.elapsed().as_millis() as u64,
                output_truncated: false,
                stdout_bytes: 0,
                stderr_bytes: 0,
                stdout_lines: 0,
                stderr_lines: 0,
            };
        }
    };

    let out = stdout_buf.lock().unwrap_or_else(|e| e.into_inner());
    let err = stderr_buf.lock().unwrap_or_else(|e| e.into_inner());
    ShellRunResult {
        exit_code,
        stdout: out.trimmed_summary(4000),
        stderr: err.trimmed_summary(4000),
        duration_ms: started.elapsed().as_millis() as u64,
        output_truncated: out.truncated || err.truncated,
        stdout_bytes: out.total_bytes,
        stderr_bytes: err.total_bytes,
        stdout_lines: out.line_count,
        stderr_lines: err.line_count,
    }
}

const MAX_STREAM_LINE_READ_BYTES: usize = 64 * 1024;

async fn drain_lines<R: AsyncRead + Unpin>(stream: R, on_output: Option<OutputCallback>) {
    let mut reader = BufReader::new(stream);
    let mut buf = Vec::new();
    let mut read_buf = [0u8; 4096];

    loop {
        let read = match reader.read(&mut read_buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        if on_output.is_none() {
            continue;
        }

        for &byte in &read_buf[..read] {
            if byte == b'\n' {
                if buf.last() == Some(&b'\r') {
                    buf.pop();
                }
                emit_stream_bytes(&buf, &on_output);
                buf.clear();
            } else {
                buf.push(byte);
                if buf.len() >= MAX_STREAM_LINE_READ_BYTES {
                    // Flush oversized newline-less chunks without splitting a UTF-8 sequence.
                    let split = safe_utf8_flush_len(&buf);
                    emit_stream_bytes(&buf[..split], &on_output);
                    buf.drain(..split);
                }
            }
        }
    }

    if on_output.is_some() && !buf.is_empty() {
        if buf.last() == Some(&b'\r') {
            buf.pop();
        }
        emit_stream_bytes(&buf, &on_output);
    }
}

fn emit_stream_bytes(bytes: &[u8], on_output: &Option<OutputCallback>) {
    if let Some(callback) = on_output {
        let line = String::from_utf8_lossy(bytes);
        let redacted = redact_secrets(&line);
        callback(&redacted);
    }
}

fn safe_utf8_flush_len(bytes: &[u8]) -> usize {
    match std::str::from_utf8(bytes) {
        Ok(_) => bytes.len(),
        Err(err) => {
            let valid = err.valid_up_to();
            // Keep a trailing incomplete UTF-8 sequence (at most 3 bytes) for the next read.
            if err.error_len().is_none() && valid > 0 {
                valid
            } else {
                bytes.len()
            }
        }
    }
}

async fn kill_process_tree(pid: Option<u32>, child: &mut Child) {
    #[cfg(windows)]
    if let Some(pid) = pid {
        let mut kill_cmd = Command::new("taskkill.exe");
        kill_cmd
            .args(["/T", "/F", "/PID", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW);
        let _ = tokio::time::timeout(Duration::from_secs(2), kill_cmd.status()).await;
    }
    #[cfg(not(windows))]
    let _ = pid;
    let _ = child.kill().await;
}

fn resolve_openssh_executable(file_name: &str) -> String {
    #[cfg(windows)]
    {
        if let Some(root) = std::env::var_os("SystemRoot").or_else(|| std::env::var_os("WINDIR")) {
            let base = std::path::PathBuf::from(root).join("System32");
            for sub in ["OpenSSH-Win64", "OpenSSH"] {
                let candidate = base.join(sub).join(file_name);
                if candidate.is_file() {
                    return candidate.to_string_lossy().into_owned();
                }
            }
        }
    }
    file_name.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    struct FakeRunner {
        calls: Arc<Mutex<Vec<Vec<String>>>>,
        upload_code: i32,
        exec_code: i32,
        cancel_during_upload: Option<CancellationToken>,
        stall_cleanup: bool,
        cleanup_cancelled: Arc<Mutex<bool>>,
    }

    impl FakeRunner {
        fn new() -> Self {
            Self {
                calls: Arc::new(Mutex::new(Vec::new())),
                upload_code: 0,
                exec_code: 0,
                cancel_during_upload: None,
                stall_cleanup: false,
                cleanup_cancelled: Arc::new(Mutex::new(false)),
            }
        }
    }

    impl ProcessRunner for FakeRunner {
        fn run<'a>(
            &'a self,
            _program: &'a str,
            args: &'a [String],
            on_output: Option<OutputCallback>,
            cancel: CancellationToken,
        ) -> BoxFuture<'a, Result<i32>> {
            let owned = args.to_vec();
            let calls = Arc::clone(&self.calls);
            let upload_code = self.upload_code;
            let exec_code = self.exec_code;
            let cancel_trigger = self.cancel_during_upload.clone();
            let stall_cleanup = self.stall_cleanup;
            let cleanup_cancelled = Arc::clone(&self.cleanup_cancelled);
            Box::pin(async move {
                calls.lock().unwrap().push(owned.clone());
                if owned.len() == 3 {
                    let c1 = tokio::fs::read_to_string(&owned[0]).await?;
                    let c2 = tokio::fs::read_to_string(&owned[1]).await?;
                    assert_eq!(c1, "first\n中文");
                    assert_eq!(c2, "second");
                    assert_eq!(owned[2], "test-host:/tmp/");
                    if let Some(trigger) = cancel_trigger {
                        trigger.cancel();
                    }
                    return Ok(upload_code);
                }
                if owned.len() == 2 && owned[1].starts_with("rm -f") {
                    assert!(!cancel.is_cancelled());
                    if stall_cleanup {
                        cancel.cancelled().await;
                        *cleanup_cancelled.lock().unwrap() = true;
                    }
                    return Ok(0);
                }
                if let Some(cb) = on_output {
                    cb("command output token=supersecret123");
                }
                Ok(exec_code)
            })
        }
    }

    #[tokio::test]
    async fn upload_protocol_streams_redacted_output_and_cleans_files() {
        let runner = Arc::new(FakeRunner::new());
        let calls = Arc::clone(&runner.calls);
        let executor = SshCommandExecutor::new(runner);

        let result = executor
            .run(
                "test-host",
                "safe-command",
                "first\n中文",
                "second",
                None,
                CancellationToken::new(),
            )
            .await
            .unwrap();

        assert_eq!(result.exit_code, 0);
        assert!(result.output.contains("command output token=****"));
        assert!(!result.output.contains("supersecret123"));

        let recorded = calls.lock().unwrap().clone();
        assert_eq!(recorded.len(), 3);
        assert!(recorded[1][1].contains("safe-command --file1 /tmp/"));
        assert!(recorded[1][1].contains(" --file2 /tmp/"));
        assert!(recorded[2][1].starts_with("rm -f /tmp/"));
        assert!(!Path::new(&recorded[0][0]).exists());
        assert!(!Path::new(&recorded[0][1]).exists());
    }

    #[tokio::test]
    async fn upload_failure_stops_command_and_cleans_temp_files() {
        let mut fake = FakeRunner::new();
        fake.upload_code = 9;
        let calls = Arc::clone(&fake.calls);
        let executor = SshCommandExecutor::new(Arc::new(fake));

        let err = executor
            .run(
                "test-host",
                "safe-command",
                "first\n中文",
                "second",
                None,
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("exit code 9"));

        let recorded = calls.lock().unwrap().clone();
        assert_eq!(recorded.len(), 2);
        assert!(recorded[1][1].starts_with("rm -f /tmp/"));
        assert!(!Path::new(&recorded[0][0]).exists());
        assert!(!Path::new(&recorded[0][1]).exists());
    }

    #[tokio::test]
    async fn invalid_host_never_invokes_runner() {
        let fake = Arc::new(FakeRunner::new());
        let calls = Arc::clone(&fake.calls);
        let executor = SshCommandExecutor::new(fake);

        for host in ["-oProxyCommand=unsafe", "host with space", ""] {
            assert!(
                executor
                    .run(host, "safe-command", "", "", None, CancellationToken::new())
                    .await
                    .is_err()
            );
        }
        assert!(calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn cancellation_cleans_temp_inputs_with_uncancelled_cleanup_token() {
        let cancel = CancellationToken::new();
        let mut fake = FakeRunner::new();
        fake.cancel_during_upload = Some(cancel.clone());
        let calls = Arc::clone(&fake.calls);
        let executor = SshCommandExecutor::new(Arc::new(fake));

        let err = executor
            .run("test-host", "safe-command", "first\n中文", "second", None, cancel)
            .await
            .unwrap_err();
        assert!(err.to_string().contains(ERR_COMMAND_CANCELLED));

        let recorded = calls.lock().unwrap().clone();
        assert_eq!(recorded.len(), 2);
        assert!(recorded[1][1].starts_with("rm -f /tmp/"));
        assert!(!Path::new(&recorded[0][0]).exists());
        assert!(!Path::new(&recorded[0][1]).exists());
    }

    #[tokio::test]
    async fn stalled_remote_cleanup_releases_successful_command() {
        let mut fake = FakeRunner::new();
        fake.stall_cleanup = true;
        let cleanup_cancelled = Arc::clone(&fake.cleanup_cancelled);
        let executor = SshCommandExecutor::new(Arc::new(fake));

        let result = tokio::time::timeout(
            Duration::from_secs(10),
            executor.run(
                "test-host",
                "safe-command",
                "first\n中文",
                "second",
                None,
                CancellationToken::new(),
            ),
        )
        .await
        .unwrap()
        .unwrap();

        assert_eq!(result.exit_code, 0);
        assert!(*cleanup_cancelled.lock().unwrap());
    }

    #[test]
    fn bounded_output_truncates_utf8_safely() {
        let mut out = BoundedOutput::new(32);
        let (line, truncated) = out.append_line("中文测试很长的字符串内容", 24);
        assert!(truncated);
        assert!(line.ends_with("...[truncated]"));
        assert!(out.truncated);
    }

    struct ChunkedReader {
        chunks: Vec<Vec<u8>>,
        index: usize,
    }

    impl AsyncRead for ChunkedReader {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            if self.index >= self.chunks.len() {
                return std::task::Poll::Ready(Ok(()));
            }
            let chunk = &self.chunks[self.index];
            let to_copy = chunk.len().min(buf.remaining());
            buf.put_slice(&chunk[..to_copy]);
            if to_copy == chunk.len() {
                self.index += 1;
            } else {
                let index = self.index;
                self.chunks[index].drain(..to_copy);
            }
            std::task::Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn drain_lines_handles_invalid_utf8_crlf_split_multibyte_and_tail() {
        let reader = ChunkedReader {
            chunks: vec![
                b"bad \xff line\r\n\xe4\xb8".to_vec(),
                b"\xad\xe6\x96\x87 token=secret99\nlast-without-newline".to_vec(),
            ],
            index: 0,
        };
        let collected = Arc::new(Mutex::new(Vec::<String>::new()));
        let sink = Arc::clone(&collected);
        let cb: OutputCallback = Arc::new(move |line: &str| {
            sink.lock().unwrap().push(line.to_owned());
        });

        drain_lines(reader, Some(cb)).await;

        let lines = collected.lock().unwrap().clone();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0], "bad \u{FFFD} line");
        assert_eq!(lines[1], "中文 token=****");
        assert_eq!(lines[2], "last-without-newline");
    }

    #[tokio::test]
    async fn drain_lines_flushes_oversized_newline_less_chunk_on_utf8_boundary() {
        let mut payload = "a".repeat(MAX_STREAM_LINE_READ_BYTES - 1);
        payload.push('中');
        payload.push_str("tail");
        let reader = ChunkedReader {
            chunks: vec![payload.into_bytes()],
            index: 0,
        };
        let collected = Arc::new(Mutex::new(Vec::<String>::new()));
        let sink = Arc::clone(&collected);
        let cb: OutputCallback = Arc::new(move |line: &str| {
            sink.lock().unwrap().push(line.to_owned());
        });

        drain_lines(reader, Some(cb)).await;

        let lines = collected.lock().unwrap().clone();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].len(), MAX_STREAM_LINE_READ_BYTES - 1);
        assert_eq!(lines[1], "中tail");
    }

    #[tokio::test]
    async fn pre_cancelled_executor_skips_runner_completely() {
        let cancel = CancellationToken::new();
        cancel.cancel();
        let fake = Arc::new(FakeRunner::new());
        let calls = Arc::clone(&fake.calls);
        let executor = SshCommandExecutor::new(fake);

        let err = executor
            .run("test-host", "safe-command", "a", "b", None, cancel)
            .await
            .unwrap_err();
        assert!(err.to_string().contains(ERR_COMMAND_CANCELLED));
        assert!(calls.lock().unwrap().is_empty());
    }

    struct StallExecRunner {
        started: Arc<tokio::sync::Notify>,
        calls: Arc<Mutex<Vec<Vec<String>>>>,
    }

    impl ProcessRunner for StallExecRunner {
        fn run<'a>(
            &'a self,
            _program: &'a str,
            args: &'a [String],
            on_output: Option<OutputCallback>,
            cancel: CancellationToken,
        ) -> BoxFuture<'a, Result<i32>> {
            let owned = args.to_vec();
            let calls = Arc::clone(&self.calls);
            let started = Arc::clone(&self.started);
            Box::pin(async move {
                calls.lock().unwrap().push(owned.clone());
                if owned.len() == 3 {
                    return Ok(0);
                }
                if owned.len() == 2 && owned[1].starts_with("rm -f") {
                    assert!(!cancel.is_cancelled());
                    return Ok(0);
                }
                if let Some(cb) = on_output {
                    cb("partial line before stop");
                }
                started.notify_one();
                cancel.cancelled().await;
                Err(anyhow!("{ERR_COMMAND_CANCELLED}: Cancelled"))
            })
        }
    }

    #[tokio::test]
    async fn timeout_cancels_remote_command_and_cleans_up() {
        let started = Arc::new(tokio::sync::Notify::new());
        let calls = Arc::new(Mutex::new(Vec::new()));
        let runner = Arc::new(StallExecRunner {
            started,
            calls: Arc::clone(&calls),
        });
        let executor = SshCommandExecutor::new(runner).with_timeout(Duration::from_secs(1));

        let err = executor
            .run(
                "test-host",
                "slow-command",
                "first",
                "second",
                None,
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains(ERR_COMMAND_TIMEOUT));

        let recorded = calls.lock().unwrap().clone();
        assert_eq!(recorded.len(), 3);
        assert!(recorded[2][1].starts_with("rm -f /tmp/"));
    }
}
