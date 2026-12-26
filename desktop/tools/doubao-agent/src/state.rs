//! Per-data-root shared state registry, controller backoff, trace buffer, and heartbeat writer.

use crate::constants::{
    DEFAULT_PROBE_INTERVAL_MS, MAX_RESTART_ATTEMPTS, MAX_TRACE_ITEMS, RESTART_BACKOFF_SECS,
};
use crate::models::{
    AgentModel, ControllerSnapshot, ModuleSettings, NotificationTestResult, OverlayStatus, RunReport,
    RuntimeSecurityState, ServiceStatus, SessionState, TaskEvent,
};
use crate::settings::{ResolvedPaths, load_module_settings, load_session};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex as AsyncMutex, Notify};
use tokio_util::sync::CancellationToken;

/// Shared state isolated per normalized `MPT_DATA_ROOT`.
pub struct RootState {
    pub paths: ResolvedPaths,
    pub runtime_gate: AsyncMutex<()>,
    pub wake: Notify,
    pub inner: Mutex<RootInner>,
}

pub struct RootInner {
    pub session: SessionState,
    pub module_settings: ModuleSettings,
    pub module_settings_revision: u64,
    pub snapshot_revision: u64,
    pub services: Vec<ServiceStatus>,
    pub models: Vec<AgentModel>,
    pub overlay: OverlayStatus,
    pub security: RuntimeSecurityState,
    pub checked_at: Option<String>,
    pub trace: Vec<TaskEvent>,
    pub screenshot_count: usize,
    pub action_count: usize,
    pub grounding_count: usize,
    pub task_duration_secs: u64,
    pub task_running: bool,
    pub active_task_id: Option<u64>,
    pub next_task_id: u64,
    pub last_task_status: String,
    pub task_cancel: Option<CancellationToken>,
    pub run_report: RunReport,
    pub last_operation_diagnostic: String,
    pub notification_event_seq: u64,
    pub last_notification_event: Option<NotificationTestResult>,
    pub controller_snapshot: Option<ControllerSnapshot>,
    pub controller_last_error: Option<String>,
    pub controller_running: bool,
    pub controller_endpoint: Option<String>,
    pub restart_attempts: u32,
    pub last_restart_attempt: Option<Instant>,
    pub last_heartbeat_at: Option<String>,
    pub probe_interval: Duration,
}

impl RootState {
    fn new(root: &Path) -> Self {
        let paths = ResolvedPaths::from_root(root);
        let session = load_session(&paths.settings_file);
        let module_settings = load_module_settings(&paths.module_settings_file);
        let models = crate::constants::FALLBACK_MODELS
            .iter()
            .map(|(name, display)| AgentModel {
                name: (*name).to_string(),
                display_name: (*display).to_string(),
            })
            .collect();
        let services = vec![
            ServiceStatus::new(
                "planner",
                "Agent Planner",
                crate::constants::CANONICAL_PLANNER_BASE_URL,
                false,
                "尚未探测（点击刷新状态）",
                None,
                0,
            ),
            ServiceStatus::new(
                "tool",
                "Tool Server",
                crate::constants::CANONICAL_TOOL_BASE_URL,
                false,
                "尚未探测（点击刷新状态）",
                None,
                0,
            ),
            ServiceStatus::new(
                "mcp",
                "MCP Server",
                crate::constants::CANONICAL_MCP_SSE_URL,
                false,
                "尚未探测（点击刷新状态）",
                None,
                0,
            ),
        ];

        Self {
            paths,
            runtime_gate: AsyncMutex::new(()),
            wake: Notify::new(),
            inner: Mutex::new(RootInner {
                session,
                module_settings,
                module_settings_revision: 1,
                snapshot_revision: 0,
                services,
                models,
                overlay: OverlayStatus::default(),
                security: RuntimeSecurityState::unverified("尚未读取本机服务端口状态。"),
                checked_at: None,
                trace: Vec::new(),
                screenshot_count: 0,
                action_count: 0,
                grounding_count: 0,
                task_duration_secs: 0,
                task_running: false,
                active_task_id: None,
                next_task_id: 1,
                last_task_status: "Ready".to_string(),
                task_cancel: None,
                run_report: RunReport::default(),
                last_operation_diagnostic: String::new(),
                notification_event_seq: 0,
                last_notification_event: None,
                controller_snapshot: None,
                controller_last_error: None,
                controller_running: false,
                controller_endpoint: None,
                restart_attempts: 0,
                last_restart_attempt: None,
                last_heartbeat_at: None,
                probe_interval: Duration::from_millis(DEFAULT_PROBE_INTERVAL_MS),
            }),
        }
    }
}

impl RootInner {
    pub fn push_trace(&mut self, event: TaskEvent) {
        self.run_report.add(&event);
        if !event.screenshot_data_url.is_empty() {
            self.screenshot_count += 1;
        }
        if !event.action.is_empty() && event.action != "开始" {
            self.action_count += 1;
        }
        if matches!(event.kind.as_str(), "agent_step" | "agent_step_retry")
            || event.detail.to_ascii_lowercase().contains("grounding")
        {
            self.grounding_count += 1;
        }
        self.trace.insert(0, event);
        if self.trace.len() > MAX_TRACE_ITEMS {
            self.trace.truncate(MAX_TRACE_ITEMS);
        }
        self.snapshot_revision += 1;
    }

    pub fn clear_trace(&mut self) {
        self.run_report.reset(None, None);
        self.trace.clear();
        self.screenshot_count = 0;
        self.action_count = 0;
        self.grounding_count = 0;
        self.task_duration_secs = 0;
        self.last_task_status = "Ready".to_string();
        self.snapshot_revision += 1;
    }

    pub fn next_notification_sequence(&mut self) -> u64 {
        self.notification_event_seq = self.notification_event_seq.saturating_add(1);
        self.notification_event_seq
    }

    pub fn recovery_pending(&self) -> bool {
        self.restart_attempts > 0
    }

    pub fn restart_exhausted(&self) -> bool {
        self.restart_attempts >= MAX_RESTART_ATTEMPTS
    }

    pub fn should_attempt_restart(&self, now: Instant) -> bool {
        if self.restart_attempts >= MAX_RESTART_ATTEMPTS {
            return false;
        }
        match self.last_restart_attempt {
            None => true,
            Some(prev) => now.saturating_duration_since(prev) >= Duration::from_secs(RESTART_BACKOFF_SECS),
        }
    }

    pub fn record_restart_attempt(&mut self, success: bool, message: &str, now: Instant) {
        self.last_restart_attempt = Some(now);
        if success {
            self.restart_attempts = 0;
            self.controller_last_error = None;
        } else {
            self.restart_attempts = self.restart_attempts.saturating_add(1);
            self.controller_last_error = Some(message.to_string());
        }
    }

    pub fn clear_restart_backoff(&mut self) {
        self.restart_attempts = 0;
    }
}

fn registry() -> &'static Mutex<HashMap<PathBuf, Arc<RootState>>> {
    static REGISTRY: OnceLock<Mutex<HashMap<PathBuf, Arc<RootState>>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

fn normalize_key(root: &Path) -> PathBuf {
    std::fs::canonicalize(root).unwrap_or_else(|_| {
        if root.is_absolute() {
            root.to_path_buf()
        } else {
            std::env::current_dir()
                .map(|cwd| cwd.join(root))
                .unwrap_or_else(|_| root.to_path_buf())
        }
    })
}

/// Returns the shared state instance for `root`.
pub fn shared_state(root: &Path) -> Arc<RootState> {
    let key = normalize_key(root);
    let mut map = registry().lock().unwrap_or_else(|e| e.into_inner());
    Arc::clone(map.entry(key).or_insert_with(|| Arc::new(RootState::new(root))))
}

/// Writes the controller heartbeat file atomically.
pub fn write_heartbeat(path: &Path, pid: u32, timestamp: &str) -> anyhow::Result<()> {
    let line = format!("heartbeat pid={pid} ts={timestamp}\n");
    crate::settings::write_text_atomic(path, &line, false)
}
