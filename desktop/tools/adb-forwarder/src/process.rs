//! Cross-platform process execution, TCP reachability probes, and clock abstractions.
//! Zero console windows are created on Windows (`CREATE_NO_WINDOW`).

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use crate::config::is_reparse_point_or_symlink;
use crate::model::trim_output;
use crate::redact::{redact_secrets, redact_tool_output};

pub const MAX_MODULE_OUTPUT_CHARS: usize = 4_000;
pub const MAX_WORKFLOW_OUTPUT_CHARS: usize = 64 * 1_024;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Request to execute a short-lived non-elevated child process.
#[derive(Debug, Clone)]
pub struct ProcessRequest {
    pub program: String,
    pub args: Vec<String>,
    pub timeout: Duration,
    pub stdin: Option<String>,
}

/// Outcome of executing a short-lived child process.
#[derive(Debug, Clone)]
pub struct ProcessResult {
    pub tool: String,
    pub available: bool,
    pub started: bool,
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    pub duration_ms: u64,
}

impl ProcessResult {
    pub fn success(&self) -> bool {
        self.available && self.started && !self.timed_out && self.exit_code == 0
    }

    pub fn missing(tool: &str, message: &str) -> Self {
        Self {
            tool: tool.to_string(),
            available: false,
            started: false,
            exit_code: -1,
            stdout: String::new(),
            stderr: message.to_string(),
            timed_out: false,
            duration_ms: 0,
        }
    }

    pub fn unsupported(tool: &str, message: &str) -> Self {
        Self::missing(tool, message)
    }

    pub fn failed(tool: &str, exit_code: i32, message: &str) -> Self {
        Self {
            tool: tool.to_string(),
            available: true,
            started: true,
            exit_code,
            stdout: String::new(),
            stderr: message.to_string(),
            timed_out: false,
            duration_ms: 0,
        }
    }

    pub fn message(&self) -> String {
        if !self.available {
            return self.stderr.clone();
        }
        if self.exit_code == 0 && !self.timed_out {
            if self.stdout.trim().is_empty() {
                "Command completed.".to_string()
            } else {
                self.stdout.clone()
            }
        } else if self.stderr.trim().is_empty() {
            format!("Exited with code {}.", self.exit_code)
        } else {
            self.stderr.clone()
        }
    }

    pub fn error_text(&self) -> &str {
        if !self.stderr.is_empty() {
            &self.stderr
        } else {
            &self.stdout
        }
    }

    pub fn redacted_for_module(&self, args: &[String]) -> Self {
        let mut out = self.clone();
        out.stdout = trim_output(&redact_tool_output(args, &out.stdout), MAX_MODULE_OUTPUT_CHARS);
        out.stderr = trim_output(&redact_secrets(&out.stderr), MAX_MODULE_OUTPUT_CHARS);
        out
    }

    pub fn to_module_json(&self, include_portproxy_rules: bool) -> serde_json::Value {
        let mut payload = serde_json::json!({
            "tool": self.tool,
            "available": self.available,
            "exitCode": self.exit_code,
            "stdout": self.stdout,
            "stderr": self.stderr,
            "durationMs": self.duration_ms,
        });
        let stem = Path::new(&self.tool)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        if include_portproxy_rules
            && stem.eq_ignore_ascii_case("netsh")
            && self.available
            && self.exit_code == 0
        {
            let rules = crate::model::parse_portproxy_output(&self.stdout);
            payload["rules"] = serde_json::to_value(rules).unwrap_or_default();
        }
        payload
    }
}

/// Verified ownership record for a long-running tunnel process started by the workflow.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OwnedProcess {
    pub process_id: u32,
    pub start_time_unix_ms: i64,
    pub executable_path: String,
    pub ownership_token: String,
}

#[derive(Debug, Clone)]
pub struct LongRunningRequest {
    pub program: String,
    pub args: Vec<String>,
    pub startup_timeout: Duration,
}

#[derive(Debug, Clone)]
pub struct LongRunningResult {
    pub started: bool,
    pub process_id: u32,
    pub error: String,
    pub ownership: Option<OwnedProcess>,
}

#[derive(Debug, Clone)]
pub struct ProcessStopResult {
    pub stopped_process_ids: Vec<u32>,
    pub remaining_process_ids: Vec<u32>,
}

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Abstraction for executing external non-elevated tools (`adb`, read-only `netsh`, `ssh`).
pub trait ProcessRunner: Send + Sync {
    fn run<'a>(
        &'a self,
        request: ProcessRequest,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, ProcessResult>;

    fn start_long_running<'a>(
        &'a self,
        request: LongRunningRequest,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, LongRunningResult>;

    fn get_process_identity<'a>(
        &'a self,
        pid: u32,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Option<OwnedProcess>>;

    fn find_process_ids<'a>(
        &'a self,
        process_name: String,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Vec<u32>>;

    fn stop_processes<'a>(
        &'a self,
        pids: Vec<u32>,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, ProcessStopResult>;
}

/// Abstraction for TCP connectivity checks (used for Wi-Fi ADB and endpoint preflight).
pub trait TcpProber: Send + Sync {
    fn can_connect<'a>(
        &'a self,
        host: String,
        port: u16,
        timeout: Duration,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, bool>;
}

/// Abstraction for UTC wall time and monotonic elapsed time (for deterministic tests).
pub trait Clock: Send + Sync {
    fn now_unix_ms(&self) -> i64;
    fn monotonic_ms(&self) -> u64;
    fn sleep<'a>(
        &'a self,
        duration: Duration,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, bool>;
}

/// Real system clock backed by `SystemTime`, `Instant`, and `tokio::time::sleep`.
pub struct SystemClock {
    origin: Instant,
}

impl Default for SystemClock {
    fn default() -> Self {
        Self {
            origin: Instant::now(),
        }
    }
}

impl Clock for SystemClock {
    fn now_unix_ms(&self) -> i64 {
        crate::time_util::now_unix_ms()
    }

    fn monotonic_ms(&self) -> u64 {
        self.origin.elapsed().as_millis() as u64
    }

    fn sleep<'a>(
        &'a self,
        duration: Duration,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, bool> {
        Box::pin(async move {
            tokio::select! {
                _ = cancel.cancelled() => false,
                _ = tokio::time::sleep(duration) => true,
            }
        })
    }
}

/// Real TCP reachability prober.
#[derive(Default)]
pub struct SystemTcpProber;

impl TcpProber for SystemTcpProber {
    fn can_connect<'a>(
        &'a self,
        host: String,
        port: u16,
        timeout: Duration,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, bool> {
        Box::pin(async move {
            let addr = format!("{host}:{port}");
            let connect = TcpStream::connect(addr);
            tokio::select! {
                _ = cancel.cancelled() => false,
                result = tokio::time::timeout(timeout, connect) => {
                    matches!(result, Ok(Ok(_)))
                }
            }
        })
    }
}

/// Result of polling an owned child process handle without blocking.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChildExitState {
    Running,
    Exited(Option<i32>),
}

/// Owned child process handle tracked by [`OwnedProcessRegistry`].
pub trait OwnedChild: Send {
    fn id(&self) -> Option<u32>;
    fn try_poll_exit(&mut self) -> std::io::Result<ChildExitState>;
    fn start_kill(&mut self) -> std::io::Result<()>;
    fn wait_exit(&mut self) -> BoxFuture<'_, std::io::Result<Option<i32>>>;
}

impl OwnedChild for tokio::process::Child {
    fn id(&self) -> Option<u32> {
        tokio::process::Child::id(self)
    }

    fn try_poll_exit(&mut self) -> std::io::Result<ChildExitState> {
        match tokio::process::Child::try_wait(self)? {
            Some(status) => Ok(ChildExitState::Exited(status.code())),
            None => Ok(ChildExitState::Running),
        }
    }

    fn start_kill(&mut self) -> std::io::Result<()> {
        tokio::process::Child::start_kill(self)
    }

    fn wait_exit(&mut self) -> BoxFuture<'_, std::io::Result<Option<i32>>> {
        Box::pin(async move {
            let status = tokio::process::Child::wait(self).await?;
            Ok(status.code())
        })
    }
}

/// Error returned when a child handle cannot be registered in [`OwnedProcessRegistry`].
/// Returns the handle so the caller retains responsibility for terminating and reaping it.
pub struct RegisterProcessError {
    pub message: String,
    pub child: Box<dyn OwnedChild>,
}

impl std::fmt::Debug for RegisterProcessError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RegisterProcessError")
            .field("message", &self.message)
            .finish_non_exhaustive()
    }
}

impl std::fmt::Display for RegisterProcessError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for RegisterProcessError {}

enum EntrySlot {
    Idle(Box<dyn OwnedChild>),
    Stopping,
}

struct RegistryEntry {
    ownership: OwnedProcess,
    launch_seq: u64,
    slot: EntrySlot,
}

#[derive(Default)]
struct RegistryInner {
    next_seq: u64,
    entries: HashMap<String, RegistryEntry>,
}

/// In-process registry of child handles launched and owned by [`SystemProcessRunner`].
///
/// Entries are keyed by a unique per-launch `ownership_token`. Exited handles are reaped
/// and released opportunistically. Operations never signal untrusted OS PIDs, never invoke
/// `kill`/`taskkill`, and never enumerate unrelated OS processes.
#[derive(Default)]
pub struct OwnedProcessRegistry {
    inner: Mutex<RegistryInner>,
}

struct RestoreChildGuard<'a> {
    registry: &'a OwnedProcessRegistry,
    token: String,
    child: Option<Box<dyn OwnedChild>>,
}

impl RestoreChildGuard<'_> {
    fn child_mut(&mut self) -> &mut dyn OwnedChild {
        self.child
            .as_deref_mut()
            .expect("owned child handle present while stopping")
    }

    fn commit_removed(mut self) {
        self.child = None;
        let mut inner = self.registry.lock_inner();
        inner.entries.remove(&self.token);
    }

    fn restore(mut self) {
        if let Some(child) = self.child.take() {
            let mut inner = self.registry.lock_inner();
            if let Some(entry) = inner.entries.get_mut(&self.token) {
                entry.slot = EntrySlot::Idle(child);
            }
        }
    }
}

impl Drop for RestoreChildGuard<'_> {
    fn drop(&mut self) {
        if let Some(child) = self.child.take() {
            let mut inner = self.registry.lock_inner();
            if let Some(entry) = inner.entries.get_mut(&self.token) {
                entry.slot = EntrySlot::Idle(child);
            }
        }
    }
}

impl OwnedProcessRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock_inner(&self) -> std::sync::MutexGuard<'_, RegistryInner> {
        self.inner.lock().unwrap_or_else(|err| err.into_inner())
    }

    /// Returns the number of handles currently retained in the registry without pruning.
    pub fn len(&self) -> usize {
        self.lock_inner().entries.len()
    }

    /// Returns whether no handles are currently retained in the registry without pruning.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Polls idle handles, releases any that have exited, and returns the count released.
    pub fn prune_exited(&self) -> usize {
        let mut inner = self.lock_inner();
        prune_exited_locked(&mut inner)
    }

    /// Registers a live owned child handle under a freshly generated per-launch token.
    pub fn register(
        &self,
        pid: u32,
        start_time_unix_ms: i64,
        executable_path: String,
        mut child: Box<dyn OwnedChild>,
    ) -> Result<OwnedProcess, RegisterProcessError> {
        let mut inner = self.lock_inner();
        prune_exited_locked(&mut inner);

        if pid == 0 {
            return Err(RegisterProcessError {
                message: "进程 PID 无效。".to_string(),
                child,
            });
        }
        match child.id() {
            Some(child_pid) if child_pid == pid => {}
            Some(child_pid) => {
                return Err(RegisterProcessError {
                    message: format!("子进程 PID 不匹配：期望 {pid}，实际 {child_pid}。"),
                    child,
                });
            }
            None => {
                return Err(RegisterProcessError {
                    message: "子进程已退出或缺少有效 PID。".to_string(),
                    child,
                });
            }
        }
        match child.try_poll_exit() {
            Ok(ChildExitState::Running) => {}
            Ok(ChildExitState::Exited(_)) => {
                return Err(RegisterProcessError {
                    message: "子进程在登记前已退出。".to_string(),
                    child,
                });
            }
            Err(err) => {
                return Err(RegisterProcessError {
                    message: format!("无法查询子进程状态：{err}"),
                    child,
                });
            }
        }
        if inner
            .entries
            .values()
            .any(|entry| entry.ownership.process_id == pid)
        {
            return Err(RegisterProcessError {
                message: format!("PID {pid} 已存在存活的受管进程记录。"),
                child,
            });
        }

        let mut ownership_token = crate::config::random_hex_token_16bytes();
        while inner.entries.contains_key(&ownership_token) {
            ownership_token = crate::config::random_hex_token_16bytes();
        }
        inner.next_seq = inner.next_seq.saturating_add(1);
        let launch_seq = inner.next_seq;
        let ownership = OwnedProcess {
            process_id: pid,
            start_time_unix_ms,
            executable_path,
            ownership_token: ownership_token.clone(),
        };
        inner.entries.insert(
            ownership_token,
            RegistryEntry {
                ownership: ownership.clone(),
                launch_seq,
                slot: EntrySlot::Idle(child),
            },
        );
        Ok(ownership)
    }

    /// Returns the ownership record matching `token` if its handle is still retained and alive.
    pub fn get_by_token(&self, token: &str) -> Option<OwnedProcess> {
        if token.is_empty() {
            return None;
        }
        let mut inner = self.lock_inner();
        prune_exited_locked(&mut inner);
        inner.entries.get(token).map(|entry| entry.ownership.clone())
    }

    /// Returns the ownership record for an owned live process matching `pid`.
    pub fn get_process_identity(
        &self,
        pid: u32,
        cancel: &CancellationToken,
    ) -> Option<OwnedProcess> {
        if cancel.is_cancelled() || pid == 0 {
            return None;
        }
        let mut inner = self.lock_inner();
        prune_exited_locked(&mut inner);
        let token = latest_token_for_pid(&inner, pid)?;
        inner
            .entries
            .get(&token)
            .map(|entry| entry.ownership.clone())
    }

    /// Returns sorted, deduplicated PIDs of owned live processes matching `process_name`.
    pub fn find_process_ids(&self, process_name: &str, cancel: &CancellationToken) -> Vec<u32> {
        if cancel.is_cancelled() || process_name.trim().is_empty() {
            return Vec::new();
        }
        let mut inner = self.lock_inner();
        prune_exited_locked(&mut inner);
        let mut pids: Vec<u32> = inner
            .entries
            .values()
            .filter(|entry| matches_process_name(&entry.ownership.executable_path, process_name))
            .map(|entry| entry.ownership.process_id)
            .collect();
        pids.sort_unstable();
        pids.dedup();
        pids
    }

    /// Stops and reaps the owned child matching the exact launch record (`token`, `pid`,
    /// `start_time_unix_ms`, and `executable_path`). Returns `false` without signaling if
    /// cancelled, unmatched, busy stopping, or termination fails.
    pub async fn stop_by_token(
        &self,
        ownership: &OwnedProcess,
        cancel: &CancellationToken,
    ) -> bool {
        if cancel.is_cancelled()
            || ownership.ownership_token.is_empty()
            || ownership.process_id == 0
            || ownership.executable_path.is_empty()
        {
            return false;
        }
        let mut guard = {
            let mut inner = self.lock_inner();
            let mut keep = HashSet::new();
            keep.insert(ownership.process_id);
            prune_exited_except_locked(&mut inner, &keep);

            let Some(entry) = inner.entries.get_mut(&ownership.ownership_token) else {
                return false;
            };
            let matches = entry.ownership.process_id == ownership.process_id
                && entry.ownership.start_time_unix_ms == ownership.start_time_unix_ms
                && entry
                    .ownership
                    .executable_path
                    .eq_ignore_ascii_case(&ownership.executable_path);
            if !matches {
                return false;
            }
            match &mut entry.slot {
                EntrySlot::Stopping => return false,
                EntrySlot::Idle(child) => {
                    if matches!(child.try_poll_exit(), Ok(ChildExitState::Exited(_))) {
                        inner.entries.remove(&ownership.ownership_token);
                        return true;
                    }
                }
            }
            let EntrySlot::Idle(child) = std::mem::replace(&mut entry.slot, EntrySlot::Stopping)
            else {
                unreachable!("entry slot verified Idle");
            };
            RestoreChildGuard {
                registry: self,
                token: ownership.ownership_token.clone(),
                child: Some(child),
            }
        };

        match kill_and_reap(guard.child_mut()).await {
            Ok(()) => {
                guard.commit_removed();
                true
            }
            Err(_) => {
                guard.restore();
                false
            }
        }
    }

    /// Stops and reaps only processes whose handles are currently retained in this registry.
    /// Untracked PIDs are never signaled and are returned in `remaining_process_ids`.
    pub async fn stop_processes(
        &self,
        pids: Vec<u32>,
        cancel: &CancellationToken,
    ) -> ProcessStopResult {
        let mut unique_pids = Vec::with_capacity(pids.len());
        let mut requested = HashSet::with_capacity(pids.len());
        for pid in pids {
            if requested.insert(pid) {
                unique_pids.push(pid);
            }
        }

        if unique_pids.is_empty() {
            if !cancel.is_cancelled() {
                let mut inner = self.lock_inner();
                prune_exited_locked(&mut inner);
            }
            return ProcessStopResult {
                stopped_process_ids: Vec::new(),
                remaining_process_ids: Vec::new(),
            };
        }

        let mut stopped = Vec::new();
        let mut remaining = Vec::new();
        let mut pruned_others = false;

        for pid in unique_pids {
            if cancel.is_cancelled() || pid == 0 {
                remaining.push(pid);
                continue;
            }
            let mut guard = {
                let mut inner = self.lock_inner();
                if !pruned_others {
                    prune_exited_except_locked(&mut inner, &requested);
                    pruned_others = true;
                }
                let Some(token) = latest_token_for_pid(&inner, pid) else {
                    remaining.push(pid);
                    continue;
                };
                let Some(entry) = inner.entries.get_mut(&token) else {
                    remaining.push(pid);
                    continue;
                };
                match &mut entry.slot {
                    EntrySlot::Stopping => {
                        remaining.push(pid);
                        continue;
                    }
                    EntrySlot::Idle(child) => {
                        if matches!(child.try_poll_exit(), Ok(ChildExitState::Exited(_))) {
                            inner.entries.remove(&token);
                            stopped.push(pid);
                            continue;
                        }
                    }
                }
                let EntrySlot::Idle(child) =
                    std::mem::replace(&mut entry.slot, EntrySlot::Stopping)
                else {
                    unreachable!("entry slot verified Idle");
                };
                RestoreChildGuard {
                    registry: self,
                    token,
                    child: Some(child),
                }
            };

            match kill_and_reap(guard.child_mut()).await {
                Ok(()) => {
                    guard.commit_removed();
                    stopped.push(pid);
                }
                Err(_) => {
                    guard.restore();
                    remaining.push(pid);
                }
            }
        }

        ProcessStopResult {
            stopped_process_ids: stopped,
            remaining_process_ids: remaining,
        }
    }
}

fn prune_exited_locked(inner: &mut RegistryInner) -> usize {
    let empty = HashSet::new();
    prune_exited_except_locked(inner, &empty)
}

fn prune_exited_except_locked(inner: &mut RegistryInner, keep_pids: &HashSet<u32>) -> usize {
    let mut exited_tokens = Vec::new();
    for (token, entry) in &mut inner.entries {
        if keep_pids.contains(&entry.ownership.process_id) {
            continue;
        }
        if let EntrySlot::Idle(child) = &mut entry.slot {
            if matches!(child.try_poll_exit(), Ok(ChildExitState::Exited(_))) {
                exited_tokens.push(token.clone());
            }
        }
    }
    let removed = exited_tokens.len();
    for token in exited_tokens {
        inner.entries.remove(&token);
    }
    removed
}

fn latest_token_for_pid(inner: &RegistryInner, pid: u32) -> Option<String> {
    inner
        .entries
        .iter()
        .filter(|(_, entry)| entry.ownership.process_id == pid)
        .max_by_key(|(_, entry)| entry.launch_seq)
        .map(|(token, _)| token.clone())
}

fn matches_process_name(executable_path: &str, query: &str) -> bool {
    let target = executable_path.trim();
    let needle = query.trim();
    if target.is_empty() || needle.is_empty() {
        return false;
    }
    if needle.contains('/') || needle.contains('\\') {
        let norm_target = target.replace('\\', "/");
        let norm_needle = needle.replace('\\', "/");
        return norm_target.eq_ignore_ascii_case(&norm_needle);
    }
    let target_name = file_name_any_sep(target);
    let target_stem = file_stem_name(target_name);
    target_name.eq_ignore_ascii_case(needle) || target_stem.eq_ignore_ascii_case(needle)
}

fn file_name_any_sep(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

fn file_stem_name(file_name: &str) -> &str {
    match file_name.rsplit_once('.') {
        Some((stem, _ext)) if !stem.is_empty() => stem,
        _ => file_name,
    }
}

async fn kill_and_reap(child: &mut dyn OwnedChild) -> std::io::Result<()> {
    if matches!(child.try_poll_exit(), Ok(ChildExitState::Exited(_))) {
        return Ok(());
    }
    match child.start_kill() {
        Ok(()) => {
            let _ = child.wait_exit().await?;
            Ok(())
        }
        Err(kill_err) => {
            // The child may have exited between try_poll_exit and start_kill.
            if matches!(child.try_poll_exit(), Ok(ChildExitState::Exited(_))) {
                Ok(())
            } else {
                Err(kill_err)
            }
        }
    }
}

fn cancelled_long_running() -> LongRunningResult {
    LongRunningResult {
        started: false,
        process_id: 0,
        error: "操作已取消。".to_string(),
        ownership: None,
    }
}

fn failed_long_running(error: String) -> LongRunningResult {
    LongRunningResult {
        started: false,
        process_id: 0,
        error,
        ownership: None,
    }
}

static SYSTEM_OWNED_PROCESSES: OnceLock<OwnedProcessRegistry> = OnceLock::new();

fn system_registry() -> &'static OwnedProcessRegistry {
    SYSTEM_OWNED_PROCESSES.get_or_init(OwnedProcessRegistry::new)
}

/// Real hidden child process runner. Never passes `runas` or executes elevated commands.
#[derive(Default)]
pub struct SystemProcessRunner;

impl SystemProcessRunner {
    fn configure_hidden(cmd: &mut Command) {
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(windows)]
        {
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
    }
}

impl ProcessRunner for SystemProcessRunner {
    fn run<'a>(
        &'a self,
        request: ProcessRequest,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, ProcessResult> {
        Box::pin(async move {
            if cancel.is_cancelled() {
                return ProcessResult::failed(&request.program, -1, "操作已取消。");
            }
            if request.program.trim().is_empty() {
                return ProcessResult::missing(&request.program, "可执行文件路径为空。");
            }
            let started_at = Instant::now();
            let mut cmd = Command::new(&request.program);
            cmd.args(&request.args);
            Self::configure_hidden(&mut cmd);
            if request.stdin.is_some() {
                cmd.stdin(Stdio::piped());
            }

            let mut child = match cmd.spawn() {
                Ok(child) => child,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    return ProcessResult::missing(
                        &request.program,
                        &format!("{} executable was not found on PATH.", request.program),
                    );
                }
                Err(err) => {
                    return ProcessResult::failed(
                        &request.program,
                        -1,
                        &redact_secrets(&err.to_string()),
                    );
                }
            };

            let stdout_pipe = child.stdout.take();
            let stderr_pipe = child.stderr.take();
            let stdin_payload = request.stdin.clone();
            let mut stdin_pipe = child.stdin.take();

            let io_fut = async {
                let write_fut = async {
                    if let (Some(mut pipe), Some(text)) = (stdin_pipe.take(), stdin_payload) {
                        let _ = pipe.write_all(text.as_bytes()).await;
                        let _ = pipe.flush().await;
                        drop(pipe);
                    }
                };
                let read_out = async {
                    let mut buf = Vec::new();
                    if let Some(mut pipe) = stdout_pipe {
                        let _ = pipe.read_to_end(&mut buf).await;
                    }
                    String::from_utf8_lossy(&buf).into_owned()
                };
                let read_err = async {
                    let mut buf = Vec::new();
                    if let Some(mut pipe) = stderr_pipe {
                        let _ = pipe.read_to_end(&mut buf).await;
                    }
                    String::from_utf8_lossy(&buf).into_owned()
                };
                let ((), stdout, stderr) = tokio::join!(write_fut, read_out, read_err);
                let status = child.wait().await;
                (status, stdout, stderr)
            };

            let outcome = tokio::select! {
                biased;
                _ = cancel.cancelled() => Err(true),
                res = tokio::time::timeout(request.timeout, io_fut) => match res {
                    Ok(val) => Ok(val),
                    Err(_) => Err(false),
                },
            };

            match outcome {
                Err(true) => {
                    let _ = kill_and_reap(&mut child).await;
                    ProcessResult::failed(&request.program, -1, "操作已取消。")
                }
                Err(false) => {
                    let _ = kill_and_reap(&mut child).await;
                    let msg = format!(
                        "{} timed out after {}s; its process tree was terminated.",
                        request.program,
                        request.timeout.as_secs().max(1)
                    );
                    ProcessResult {
                        tool: request.program,
                        available: true,
                        started: true,
                        exit_code: -1,
                        stdout: String::new(),
                        stderr: msg,
                        timed_out: true,
                        duration_ms: started_at.elapsed().as_millis() as u64,
                    }
                }
                Ok((Ok(status), stdout, stderr)) => ProcessResult {
                    tool: request.program,
                    available: true,
                    started: true,
                    exit_code: status.code().unwrap_or(-1),
                    stdout: trim_output(&stdout, MAX_WORKFLOW_OUTPUT_CHARS),
                    stderr: trim_output(&stderr, MAX_WORKFLOW_OUTPUT_CHARS),
                    timed_out: false,
                    duration_ms: started_at.elapsed().as_millis() as u64,
                },
                Ok((Err(err), stdout, stderr)) => ProcessResult {
                    tool: request.program,
                    available: true,
                    started: true,
                    exit_code: -1,
                    stdout: trim_output(&stdout, MAX_WORKFLOW_OUTPUT_CHARS),
                    stderr: trim_output(&format!("{stderr} {err}"), MAX_WORKFLOW_OUTPUT_CHARS),
                    timed_out: false,
                    duration_ms: started_at.elapsed().as_millis() as u64,
                },
            }
        })
    }

    fn start_long_running<'a>(
        &'a self,
        request: LongRunningRequest,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, LongRunningResult> {
        Box::pin(async move {
            if cancel.is_cancelled() {
                return cancelled_long_running();
            }
            if request.program.trim().is_empty() {
                return failed_long_running("可执行文件路径为空。".to_string());
            }
            let mut cmd = Command::new(&request.program);
            cmd.args(&request.args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true);
            #[cfg(windows)]
            {
                cmd.creation_flags(CREATE_NO_WINDOW);
            }
            let mut child = match cmd.spawn() {
                Ok(child) => child,
                Err(err) => {
                    return failed_long_running(format!("无法启动 {}：{err}", request.program));
                }
            };
            let pid = child.id().unwrap_or(0);
            let settle = request.startup_timeout.min(Duration::from_secs(1));
            let cancelled = tokio::select! {
                biased;
                _ = cancel.cancelled() => true,
                _ = tokio::time::sleep(settle) => cancel.is_cancelled(),
            };
            if cancelled {
                let _ = kill_and_reap(&mut child).await;
                return cancelled_long_running();
            }
            match child.try_wait() {
                Ok(Some(status)) => {
                    failed_long_running(format!("隧道进程提前退出，退出码 {:?}。", status.code()))
                }
                Ok(None) => {
                    if pid == 0 {
                        let _ = kill_and_reap(&mut child).await;
                        return failed_long_running("隧道进程缺少有效 PID，已终止。".to_string());
                    }
                    let start_time_unix_ms = crate::time_util::now_unix_ms();
                    match system_registry().register(
                        pid,
                        start_time_unix_ms,
                        request.program,
                        Box::new(child),
                    ) {
                        Ok(ownership) => LongRunningResult {
                            started: true,
                            process_id: pid,
                            error: String::new(),
                            ownership: Some(ownership),
                        },
                        Err(mut err) => {
                            let _ = kill_and_reap(err.child.as_mut()).await;
                            failed_long_running(err.message)
                        }
                    }
                }
                Err(err) => {
                    let _ = kill_and_reap(&mut child).await;
                    failed_long_running(format!("无法查询隧道进程状态：{err}"))
                }
            }
        })
    }

    fn get_process_identity<'a>(
        &'a self,
        pid: u32,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Option<OwnedProcess>> {
        Box::pin(async move { system_registry().get_process_identity(pid, cancel) })
    }

    fn find_process_ids<'a>(
        &'a self,
        process_name: String,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Vec<u32>> {
        Box::pin(async move { system_registry().find_process_ids(&process_name, cancel) })
    }

    fn stop_processes<'a>(
        &'a self,
        pids: Vec<u32>,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, ProcessStopResult> {
        Box::pin(async move { system_registry().stop_processes(pids, cancel).await })
    }
}

/// Resolves the ADB executable path, discovering bundled/SDK installs on Windows
/// and handling minimal launchd PATH on macOS.
pub fn resolve_adb_path(configured: &str, is_macos: bool) -> String {
    let trimmed = configured.trim();
    if is_macos {
        if trimmed.is_empty() {
            return resolve_adb_path("adb", true);
        }
        if trimmed != "adb" {
            return trimmed.to_string();
        }
        if let Ok(path_var) = std::env::var("PATH") {
            for dir in std::env::split_paths(&path_var) {
                let candidate = dir.join("adb");
                if candidate.is_file() {
                    return candidate.to_string_lossy().to_string();
                }
            }
        }
        for fixed in ["/opt/homebrew/bin/adb", "/usr/local/bin/adb"] {
            let p = Path::new(fixed);
            if p.is_file() {
                return fixed.to_string();
            }
        }
        return trimmed.to_string();
    }

    #[cfg(windows)]
    {
        if !is_default_windows_adb_name(trimmed) {
            return trimmed.to_string();
        }
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(Path::to_path_buf));
        let android_sdk_root = std::env::var_os("ANDROID_SDK_ROOT");
        let android_home = std::env::var_os("ANDROID_HOME");
        let local_app_data = std::env::var_os("LOCALAPPDATA");
        let path_var = std::env::var_os("PATH");
        return resolve_windows_adb_or_fallback(
            configured,
            exe_dir.as_deref(),
            android_sdk_root.as_deref(),
            android_home.as_deref(),
            local_app_data.as_deref(),
            path_var.as_deref(),
        );
    }

    #[cfg(not(windows))]
    {
        if trimmed.is_empty() {
            "adb".to_string()
        } else {
            trimmed.to_string()
        }
    }
}

#[cfg(any(windows, test))]
fn is_default_windows_adb_name(trimmed: &str) -> bool {
    trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("adb")
        || trimmed.eq_ignore_ascii_case("adb.exe")
}

#[cfg(any(windows, test))]
fn resolve_windows_adb_or_fallback(
    configured: &str,
    exe_dir: Option<&Path>,
    android_sdk_root: Option<&std::ffi::OsStr>,
    android_home: Option<&std::ffi::OsStr>,
    local_app_data: Option<&std::ffi::OsStr>,
    path_var: Option<&std::ffi::OsStr>,
) -> String {
    let trimmed = configured.trim();
    let fallback = if trimmed.is_empty() { "adb" } else { trimmed };
    if !is_default_windows_adb_name(trimmed) {
        return fallback.to_string();
    }
    resolve_windows_adb_path_from(
        exe_dir,
        android_sdk_root,
        android_home,
        local_app_data,
        path_var,
    )
    .unwrap_or_else(|| fallback.to_string())
}

#[cfg(any(windows, test))]
fn resolve_windows_adb_path_from(
    exe_dir: Option<&Path>,
    android_sdk_root: Option<&std::ffi::OsStr>,
    android_home: Option<&std::ffi::OsStr>,
    local_app_data: Option<&std::ffi::OsStr>,
    path_var: Option<&std::ffi::OsStr>,
) -> Option<String> {
    if let Some(dir) = exe_dir {
        if let Some(found) = probe_adb_candidate(dir, &["Tools", "AndroidPlatformTools", "adb.exe"])
        {
            return Some(found);
        }
    }

    for sdk_root in [android_sdk_root, android_home].into_iter().flatten() {
        if let Some(dir) = trim_os_str(sdk_root) {
            if let Some(found) = probe_adb_candidate(&dir, &["platform-tools", "adb.exe"]) {
                return Some(found);
            }
        }
    }

    if let Some(local_data) = local_app_data {
        if let Some(dir) = trim_os_str(local_data) {
            if let Some(found) =
                probe_adb_candidate(&dir, &["Android", "Sdk", "platform-tools", "adb.exe"])
            {
                return Some(found);
            }
        }
    }

    if let Some(path_entries) = path_var {
        for raw_dir in std::env::split_paths(path_entries) {
            if let Some(dir) = trim_os_str(raw_dir.as_os_str()) {
                if let Some(norm_dir) = validate_absolute_local_anchor(&dir) {
                    let is_platform_tools = norm_dir
                        .file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| name.eq_ignore_ascii_case("platform-tools"));
                    if is_platform_tools {
                        let candidate = norm_dir.join("adb.exe");
                        if is_real_adb_file_without_reparse(&norm_dir, &candidate) {
                            return Some(candidate.to_string_lossy().to_string());
                        }
                    }
                }
            }
        }
    }

    None
}

#[cfg(any(windows, test))]
fn trim_os_str(value: &std::ffi::OsStr) -> Option<PathBuf> {
    if let Some(text) = value.to_str() {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(PathBuf::from(trimmed))
        }
    } else if value.is_empty() {
        None
    } else {
        Some(PathBuf::from(value))
    }
}

#[cfg(any(windows, test))]
fn probe_adb_candidate(anchor: &Path, relative_parts: &[&str]) -> Option<String> {
    let norm_anchor = validate_absolute_local_anchor(anchor)?;
    let mut candidate = norm_anchor.clone();
    for part in relative_parts {
        candidate.push(part);
    }
    if is_real_adb_file_without_reparse(&norm_anchor, &candidate) {
        Some(candidate.to_string_lossy().to_string())
    } else {
        None
    }
}

#[cfg(any(windows, test))]
fn is_disallowed_network_or_device_path(raw: &str) -> bool {
    if raw.contains('\0') {
        return true;
    }
    let bytes = raw.as_bytes();
    if bytes.len() >= 2 && matches!(bytes[0], b'\\' | b'/') && matches!(bytes[1], b'\\' | b'/') {
        if let Some(rest) = raw.strip_prefix("\\\\?\\") {
            let rb = rest.as_bytes();
            let is_verbatim_disk = rb.len() >= 3
                && rb[0].is_ascii_alphabetic()
                && rb[1] == b':'
                && rb[2] == b'\\';
            return !is_verbatim_disk;
        }
        return true;
    }
    false
}

#[cfg(windows)]
fn is_local_non_remote_drive(path: &Path) -> bool {
    use std::path::{Component, Prefix};

    let drive_letter = match path.components().next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => letter,
            _ => return false,
        },
        _ => return false,
    };
    if !drive_letter.is_ascii_alphabetic() {
        return false;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetDriveTypeW(root_path_name: *const u16) -> u32;
    }
    const DRIVE_NO_ROOT_DIR: u32 = 1;
    const DRIVE_REMOTE: u32 = 4;
    let root_utf16: [u16; 4] = [u16::from(drive_letter), b':' as u16, b'\\' as u16, 0];
    let drive_type = unsafe { GetDriveTypeW(root_utf16.as_ptr()) };
    !matches!(drive_type, DRIVE_NO_ROOT_DIR | DRIVE_REMOTE)
}

#[cfg(any(windows, test))]
fn normalize_candidate_path(path: &Path) -> PathBuf {
    use std::path::Component;

    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                    out.pop();
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

#[cfg(any(windows, test))]
fn validate_absolute_local_anchor(anchor: &Path) -> Option<PathBuf> {
    let raw = anchor.to_string_lossy();
    if raw.is_empty() || is_disallowed_network_or_device_path(&raw) || !anchor.is_absolute() {
        return None;
    }
    if anchor
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return None;
    }
    #[cfg(windows)]
    {
        if !is_local_non_remote_drive(anchor) {
            return None;
        }
    }
    Some(normalize_candidate_path(anchor))
}

#[cfg(any(windows, test))]
fn is_reparse_metadata(meta: &std::fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    false
}

#[cfg(any(windows, test))]
fn is_real_adb_file_without_reparse(anchor: &Path, candidate: &Path) -> bool {
    use std::path::Component;

    #[cfg(windows)]
    {
        let _ = anchor;
        let mut current = PathBuf::new();
        let mut parts = Vec::new();
        for comp in candidate.components() {
            match comp {
                Component::Prefix(_) | Component::RootDir => {
                    if !parts.is_empty() {
                        return false;
                    }
                    current.push(comp.as_os_str());
                }
                Component::Normal(part) => parts.push(part),
                Component::CurDir | Component::ParentDir => return false,
            }
        }
        if parts.is_empty() {
            return false;
        }
        for (idx, part) in parts.iter().enumerate() {
            current.push(part);
            let Ok(meta) = std::fs::symlink_metadata(&current) else {
                return false;
            };
            if is_reparse_metadata(&meta) {
                return false;
            }
            let is_last = idx + 1 == parts.len();
            if is_last {
                if !meta.is_file() {
                    return false;
                }
            } else if !meta.is_dir() {
                return false;
            }
        }
        true
    }

    #[cfg(not(windows))]
    {
        let Ok(anchor_meta) = std::fs::symlink_metadata(anchor) else {
            return false;
        };
        if is_reparse_metadata(&anchor_meta) || !anchor_meta.is_dir() {
            return false;
        }
        let Ok(rel) = candidate.strip_prefix(anchor) else {
            return false;
        };
        let mut parts = Vec::new();
        for comp in rel.components() {
            match comp {
                Component::Normal(part) => parts.push(part),
                _ => return false,
            }
        }
        if parts.is_empty() {
            return false;
        }
        let mut current = anchor.to_path_buf();
        for (idx, part) in parts.iter().enumerate() {
            current.push(part);
            let Ok(meta) = std::fs::symlink_metadata(&current) else {
                return false;
            };
            if is_reparse_metadata(&meta) {
                return false;
            }
            let is_last = idx + 1 == parts.len();
            if is_last {
                if !meta.is_file() {
                    return false;
                }
            } else if !meta.is_dir() {
                return false;
            }
        }
        true
    }
}

/// Resolves trusted System32 `netsh.exe` on Windows (rejecting reparse points).
pub fn resolve_trusted_netsh_path(is_windows: bool) -> Result<String, ProcessResult> {
    if !is_windows {
        return Err(ProcessResult::unsupported(
            "netsh",
            "Windows portproxy diagnostics are only available on Windows.",
        ));
    }
    #[cfg(windows)]
    {
        let system_root = std::env::var("SystemRoot")
            .or_else(|_| std::env::var("WINDIR"))
            .unwrap_or_else(|_| "C:\\Windows".to_string());
        let netsh = PathBuf::from(system_root).join("System32").join("netsh.exe");
        if !netsh.is_file() || is_reparse_point_or_symlink(&netsh) {
            return Err(ProcessResult::missing(
                &netsh.to_string_lossy(),
                "Trusted System32 netsh.exe was not found.",
            ));
        }
        Ok(netsh.to_string_lossy().to_string())
    }
    #[cfg(not(windows))]
    {
        // Only reached in mock tests overriding `is_windows = true` on non-Windows hosts.
        let _ = is_reparse_point_or_symlink(Path::new(""));
        let _ = PathBuf::new();
        Ok("netsh".to_string())
    }
}

/// Runs read-only `netsh interface portproxy show v4tov4`. Never executes mutating subcommands.
pub async fn read_portproxy_readonly(
    runner: &dyn ProcessRunner,
    is_windows: bool,
    cancel: &CancellationToken,
) -> ProcessResult {
    let netsh = match resolve_trusted_netsh_path(is_windows) {
        Ok(path) => path,
        Err(result) => return result,
    };
    runner
        .run(
            ProcessRequest {
                program: netsh,
                args: vec![
                    "interface".to_string(),
                    "portproxy".to_string(),
                    "show".to_string(),
                    "v4tov4".to_string(),
                ],
                timeout: Duration::from_secs(5),
                stdin: None,
            },
            cancel,
        )
        .await
}

/// Resolves OpenSSH client executable without relying on shell execution.
pub fn resolve_ssh_path(configured: &str, is_windows: bool) -> String {
    let trimmed = configured.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("ssh") || trimmed.eq_ignore_ascii_case("ssh.exe") {
        if is_windows {
            let sys_root = std::env::var("SystemRoot")
                .or_else(|_| std::env::var("WINDIR"))
                .unwrap_or_else(|_| "C:\\Windows".to_string());
            let candidate = PathBuf::from(sys_root)
                .join("System32")
                .join("OpenSSH")
                .join("ssh.exe");
            if candidate.is_file() {
                return candidate.to_string_lossy().to_string();
            }
        }
        return "ssh".to_string();
    }
    trimmed.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::{OsStr, OsString};
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let id = SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "mpt_adb_proc_test_{tag}_{}_{id}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write_fake_adb(path: &Path) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, b"MZ-fake-adb").unwrap();
    }

    fn norm_string(path: &Path) -> String {
        normalize_candidate_path(path).to_string_lossy().to_string()
    }

    #[test]
    fn adb_windows_finds_bundled_or_sdk_without_manual_setup() {
        let tmp = TempDirGuard::new("bundled_sdk");
        let base = &tmp.0;

        let exe_dir = base.join("app");
        let bundled_adb = exe_dir
            .join("Tools")
            .join("AndroidPlatformTools")
            .join("adb.exe");
        let sdk_root_dir = base.join("sdk-root");
        let sdk_root_adb = sdk_root_dir.join("platform-tools").join("adb.exe");
        let android_home_dir = base.join("android-home");
        let android_home_adb = android_home_dir.join("platform-tools").join("adb.exe");
        let local_app_data_dir = base.join("local-app-data");
        let local_sdk_adb = local_app_data_dir
            .join("Android")
            .join("Sdk")
            .join("platform-tools")
            .join("adb.exe");
        let path_pt_dir = base.join("path-sdk").join("platform-tools");
        let path_pt_adb = path_pt_dir.join("adb.exe");
        let path_mixed_dir = base.join("path-mixed").join("Platform-Tools");
        let path_mixed_adb = path_mixed_dir.join("adb.exe");
        let path_other_dir = base.join("other-bin");
        let path_other_adb = path_other_dir.join("adb.exe");

        write_fake_adb(&bundled_adb);
        write_fake_adb(&sdk_root_adb);
        write_fake_adb(&android_home_adb);
        write_fake_adb(&local_sdk_adb);
        write_fake_adb(&path_pt_adb);
        write_fake_adb(&path_mixed_adb);
        write_fake_adb(&path_other_adb);

        let path_var = std::env::join_paths([
            Path::new(""),
            Path::new("."),
            Path::new("platform-tools"),
            path_other_dir.as_path(),
            path_pt_dir.as_path(),
        ])
        .unwrap();
        let padded_local = OsString::from(format!("  {}  ", local_app_data_dir.display()));

        // 1. Exact priority: sibling bundled > ANDROID_SDK_ROOT > ANDROID_HOME > LOCALAPPDATA > PATH.
        assert_eq!(
            resolve_windows_adb_path_from(
                Some(&exe_dir),
                Some(sdk_root_dir.as_os_str()),
                Some(android_home_dir.as_os_str()),
                Some(padded_local.as_os_str()),
                Some(path_var.as_os_str()),
            ),
            Some(norm_string(&bundled_adb))
        );
        assert_eq!(
            resolve_windows_adb_path_from(
                None,
                Some(sdk_root_dir.as_os_str()),
                Some(android_home_dir.as_os_str()),
                Some(padded_local.as_os_str()),
                Some(path_var.as_os_str()),
            ),
            Some(norm_string(&sdk_root_adb))
        );
        assert_eq!(
            resolve_windows_adb_path_from(
                None,
                Some(OsStr::new("   ")),
                Some(android_home_dir.as_os_str()),
                Some(padded_local.as_os_str()),
                Some(path_var.as_os_str()),
            ),
            Some(norm_string(&android_home_adb))
        );
        assert_eq!(
            resolve_windows_adb_path_from(
                None,
                None,
                None,
                Some(padded_local.as_os_str()),
                Some(path_var.as_os_str()),
            ),
            Some(norm_string(&local_sdk_adb))
        );
        assert_eq!(
            resolve_windows_adb_path_from(None, None, None, None, Some(path_var.as_os_str())),
            Some(norm_string(&path_pt_adb))
        );

        // 2. PATH accepts case-insensitive Platform-Tools and normalizes CurDir, ignores non-SDK dir.
        let non_sdk_path = std::env::join_paths([path_other_dir.as_path()]).unwrap();
        assert_eq!(
            resolve_windows_adb_path_from(None, None, None, None, Some(non_sdk_path.as_os_str())),
            None
        );
        let mixed_dot = path_mixed_dir.join(".");
        let mixed_path = std::env::join_paths([mixed_dot.as_path()]).unwrap();
        assert_eq!(
            resolve_windows_adb_path_from(None, None, None, None, Some(mixed_path.as_os_str())),
            Some(norm_string(&path_mixed_adb))
        );

        // 3. Configured defaults, explicit overrides, fallback strings, and macOS preservation.
        for default_name in ["", "   ", "adb", "ADB", "adb.exe", "ADB.EXE"] {
            assert_eq!(
                resolve_windows_adb_or_fallback(
                    default_name,
                    Some(&exe_dir),
                    None,
                    None,
                    None,
                    None,
                ),
                norm_string(&bundled_adb)
            );
        }
        assert_eq!(
            resolve_windows_adb_or_fallback("", None, None, None, None, None),
            "adb"
        );
        assert_eq!(
            resolve_windows_adb_or_fallback("   ", None, None, None, None, None),
            "adb"
        );
        assert_eq!(
            resolve_windows_adb_or_fallback("adb", None, None, None, None, None),
            "adb"
        );
        assert_eq!(
            resolve_windows_adb_or_fallback("adb.exe", None, None, None, None, None),
            "adb.exe"
        );
        assert_eq!(
            resolve_windows_adb_or_fallback("ADB.EXE", None, None, None, None, None),
            "ADB.EXE"
        );
        for explicit in [r"C:\custom\adb.exe", r".\adb.exe", r"tools\adb.exe"] {
            assert_eq!(
                resolve_windows_adb_or_fallback(explicit, Some(&exe_dir), None, None, None, None),
                explicit
            );
            assert_eq!(resolve_adb_path(explicit, false), explicit);
        }
        assert_eq!(resolve_adb_path("/custom/adb", true), "/custom/adb");
        assert_eq!(resolve_adb_path("adb.exe", true), "adb.exe");

        // 4. Reject directory named adb.exe and fall through to next valid candidate.
        let fake_dir_exe = base.join("dir-as-exe");
        fs::create_dir_all(
            fake_dir_exe
                .join("Tools")
                .join("AndroidPlatformTools")
                .join("adb.exe"),
        )
        .unwrap();
        assert_eq!(
            resolve_windows_adb_path_from(
                Some(&fake_dir_exe),
                Some(sdk_root_dir.as_os_str()),
                None,
                None,
                None,
            ),
            Some(norm_string(&sdk_root_adb))
        );

        // 5. Reject relative, CWD, parent-dir traversal, and network/device paths.
        let traversal_root = sdk_root_dir.join("sub").join("..");
        fs::create_dir_all(sdk_root_dir.join("sub")).unwrap();
        assert_eq!(
            resolve_windows_adb_path_from(
                Some(Path::new("relative/app")),
                Some(traversal_root.as_os_str()),
                Some(android_home_dir.as_os_str()),
                None,
                None,
            ),
            Some(norm_string(&android_home_adb))
        );
        for bad in [
            "",
            ".",
            "./sdk",
            "sdk/platform-tools",
            r"\\server\share\Sdk",
            "//server/share/Sdk",
            r"\/server/share/Sdk",
            r"/\server/share/Sdk",
            r"\\?\UNC\server\share\Sdk",
            r"\\.\C:\Sdk",
            r"\\?\GLOBALROOT\Device\HarddiskVolume1\Sdk",
            r"\\?\C:/Sdk",
            "C:\\Sdk\0\\evil",
        ] {
            assert_eq!(
                validate_absolute_local_anchor(Path::new(bad)),
                None,
                "expected rejection for {bad:?}"
            );
        }
        assert!(!is_disallowed_network_or_device_path(r"\\?\C:\Android\Sdk"));
        #[cfg(windows)]
        {
            for rel in [r"C:Android\Sdk", r"\Android\Sdk", r".\platform-tools"] {
                assert_eq!(
                    validate_absolute_local_anchor(Path::new(rel)),
                    None,
                    "expected relative Windows path rejection for {rel:?}"
                );
            }
        }

        // 6. Reject symlinked candidate dirs and files, falling through to real SDK.
        let real_pt_target = base.join("real-target-pt");
        let real_adb_target = real_pt_target.join("adb.exe");
        write_fake_adb(&real_adb_target);

        let link_exe_dir = base.join("link-exe-dir");
        let link_pt_sdk = base.join("link-pt-sdk");
        fs::create_dir_all(&link_pt_sdk).unwrap();
        let link_pt_dir = link_pt_sdk.join("platform-tools");
        let link_file_sdk = base.join("link-file-sdk");
        fs::create_dir_all(link_file_sdk.join("platform-tools")).unwrap();
        let link_file_adb = link_file_sdk.join("platform-tools").join("adb.exe");

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&exe_dir, &link_exe_dir).unwrap();
            std::os::unix::fs::symlink(&real_pt_target, &link_pt_dir).unwrap();
            std::os::unix::fs::symlink(&real_adb_target, &link_file_adb).unwrap();
            assert_eq!(
                resolve_windows_adb_path_from(
                    Some(&link_exe_dir),
                    Some(link_pt_sdk.as_os_str()),
                    Some(link_file_sdk.as_os_str()),
                    Some(local_app_data_dir.as_os_str()),
                    None,
                ),
                Some(norm_string(&local_sdk_adb))
            );
        }
        #[cfg(windows)]
        {
            let dir_link_exe = std::os::windows::fs::symlink_dir(&exe_dir, &link_exe_dir).is_ok();
            let dir_link_pt =
                std::os::windows::fs::symlink_dir(&real_pt_target, &link_pt_dir).is_ok();
            let file_link_adb =
                std::os::windows::fs::symlink_file(&real_adb_target, &link_file_adb).is_ok();
            if dir_link_exe || dir_link_pt || file_link_adb {
                assert_eq!(
                    resolve_windows_adb_path_from(
                        dir_link_exe.then_some(link_exe_dir.as_path()),
                        dir_link_pt.then_some(link_pt_sdk.as_os_str()),
                        file_link_adb.then_some(link_file_sdk.as_os_str()),
                        Some(local_app_data_dir.as_os_str()),
                        None,
                    ),
                    Some(norm_string(&local_sdk_adb))
                );
            }
        }
    }
}
