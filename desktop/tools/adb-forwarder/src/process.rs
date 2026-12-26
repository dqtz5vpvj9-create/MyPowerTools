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

/// Resolves the ADB executable path, handling minimal launchd PATH on macOS.
pub fn resolve_adb_path(configured: &str, is_macos: bool) -> String {
    let trimmed = configured.trim();
    if trimmed.is_empty() {
        return resolve_adb_path("adb", is_macos);
    }
    if !is_macos || trimmed != "adb" {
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
    trimmed.to_string()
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
