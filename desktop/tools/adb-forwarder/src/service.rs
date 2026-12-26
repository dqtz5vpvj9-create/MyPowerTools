//! Shared per-data-root runtime state, USB/device event tracking, and background maintenance service.
//!
//! When no auto-maintenance devices are configured, `run()` blocks on `notify` / `cancel` with
//! zero periodic polling and zero `adb` spawns.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::{Mutex as AsyncMutex, Notify};
use tokio_util::sync::CancellationToken;

use crate::broker::{
    BrokerLaunchResolver, BrokerLauncher, InstalledBrokerLaunchResolver, SystemBrokerLauncher,
    probe_broker_availability,
};
use crate::config::{
    DeviceConfiguration, ToolPaths, WifiDeviceConfig, has_reparse_point_below_root,
    is_reparse_point_or_symlink, list_broker_requests, read_adb_path, write_atomic_replace,
};
use crate::model::{
    AdbDevice, AdbForwardDeviceState, AdbModuleEvent, AdbServiceState, AdbSocketRule,
    AdbWifiDeviceState, ERR_COMMAND_CANCELLED, INTERNAL_PORT_OFFSET, MODULE_ID,
    PortProxyRuleSnapshot, SERVICE_UNIT_ID, compact_first_line, normalize_device_state,
    parse_adb_devices_detailed, parse_adb_socket_rules, parse_portproxy_output,
};
use crate::process::{
    Clock, ProcessRequest, ProcessRunner, SystemClock, SystemProcessRunner, SystemTcpProber,
    TcpProber, read_portproxy_readonly, resolve_adb_path,
};
use crate::redact::redact_secrets;
use crate::time_util::format_unix_ms;

pub const DEFAULT_MAX_LOG_BYTES: u64 = 4 * 1024 * 1024;
pub const DEFAULT_MAX_LOG_BACKUPS: usize = 3;
const MAX_READ_LOG_FILE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_ACTIVITY_ENTRIES: usize = 100;
const MAX_ACTIVITY_SNAPSHOT: usize = 50;
const MAX_EVENT_ENTRIES: usize = 200;
const DEFAULT_INTERVAL_MS: u64 = 5_000;
const WAKEUP_THROTTLE_MS: u64 = 30_000;

/// Configurable JSONL log rotation policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LogRotationPolicy {
    pub max_bytes: u64,
    pub max_backups: usize,
}

impl Default for LogRotationPolicy {
    fn default() -> Self {
        Self {
            max_bytes: DEFAULT_MAX_LOG_BYTES,
            max_backups: DEFAULT_MAX_LOG_BACKUPS,
        }
    }
}

/// Snapshot of service log storage health and rotation counters.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LogStats {
    pub bytes: u64,
    pub rotated_files: usize,
    pub rotation_count: u64,
    pub last_error: String,
}

/// Injectable per-root hooks (real OS implementations by default; mocks in deterministic tests).
#[derive(Clone)]
pub struct RuntimeHooks {
    pub runner: Arc<dyn ProcessRunner>,
    pub tcp: Arc<dyn TcpProber>,
    pub clock: Arc<dyn Clock>,
    pub broker_launch_resolver: Arc<dyn BrokerLaunchResolver>,
    pub broker_launcher: Arc<dyn BrokerLauncher>,
    pub log_policy: LogRotationPolicy,
    pub is_windows: bool,
    pub is_macos: bool,
    pub ssh_path: String,
    pub ssh_forward_path: String,
    pub interval: Duration,
    pub workflow_state_key: Option<[u8; 32]>,
}

impl Default for RuntimeHooks {
    fn default() -> Self {
        let resolved_ssh = crate::process::resolve_ssh_path("ssh", cfg!(windows));
        Self {
            runner: Arc::new(SystemProcessRunner),
            tcp: Arc::new(SystemTcpProber),
            clock: Arc::new(SystemClock::default()),
            broker_launch_resolver: Arc::new(InstalledBrokerLaunchResolver),
            broker_launcher: Arc::new(SystemBrokerLauncher),
            log_policy: LogRotationPolicy::default(),
            is_windows: cfg!(windows),
            is_macos: cfg!(target_os = "macos"),
            ssh_path: resolved_ssh.clone(),
            ssh_forward_path: resolved_ssh,
            interval: Duration::from_millis(DEFAULT_INTERVAL_MS),
            workflow_state_key: None,
        }
    }
}

#[derive(Clone)]
struct WifiRefreshCache {
    completed_at_ms: u64,
    usb_state: Option<String>,
    network_state: Option<String>,
    state: AdbWifiDeviceState,
}

#[derive(Default)]
struct EventTracker {
    seq: u64,
    initialized: bool,
    devices: HashMap<String, String>,
    portproxy_rules: Vec<PortProxyRuleSnapshot>,
    forward_rules: Vec<AdbSocketRule>,
    reverse_rules: Vec<AdbSocketRule>,
    history: VecDeque<AdbModuleEvent>,
}

impl EventTracker {
    fn push(&mut self, event_type: &str, now_ms: i64, payload: serde_json::Value) {
        self.seq = self.seq.saturating_add(1);
        let event = AdbModuleEvent {
            module_id: MODULE_ID.to_string(),
            seq: self.seq,
            event_type: event_type.to_string(),
            timestamp: format_unix_ms(now_ms),
            payload,
        };
        self.history.push_back(event);
        while self.history.len() > MAX_EVENT_ENTRIES {
            self.history.pop_front();
        }
    }

    fn record_snapshot(
        &mut self,
        now_ms: i64,
        devices: &[AdbDevice],
        portproxy_rules: &[PortProxyRuleSnapshot],
        portproxy_available: bool,
        forward_rules: &[AdbSocketRule],
        reverse_rules: &[AdbSocketRule],
    ) -> usize {
        let before_seq = self.seq;
        let next_map: HashMap<String, String> = devices
            .iter()
            .map(|d| (d.id.clone(), d.state.clone()))
            .collect();

        if !self.initialized {
            self.initialized = true;
            self.devices = next_map;
            self.portproxy_rules = portproxy_rules.to_vec();
            self.forward_rules = forward_rules.to_vec();
            self.reverse_rules = reverse_rules.to_vec();

            let online_count = devices.iter().filter(|d| d.authorized).count();
            let unauthorized_count = devices
                .iter()
                .filter(|d| d.state.eq_ignore_ascii_case("unauthorized"))
                .count();
            let initial_type = if online_count > 0 {
                "device.connected"
            } else if unauthorized_count > 0 {
                "device.unauthorized"
            } else {
                "device.disconnected"
            };
            self.push(
                initial_type,
                now_ms,
                json!({
                    "title": "ADB device state",
                    "message": format!("{online_count} ADB device(s) detected."),
                    "deviceCount": online_count,
                    "unauthorizedCount": unauthorized_count,
                    "totalDetected": devices.len(),
                }),
            );
            self.push(
                "portproxy.changed",
                now_ms,
                json!({
                    "title": "Portproxy state",
                    "message": if portproxy_available {
                        format!("{} Windows portproxy rule(s) detected.", portproxy_rules.len())
                    } else {
                        "Windows portproxy is unavailable on this platform.".to_string()
                    },
                    "ruleCount": portproxy_rules.len(),
                    "available": portproxy_available,
                }),
            );
            return (self.seq - before_seq) as usize;
        }

        // Device attach / detach / authorization transitions (USB & wireless)
        for (serial, next_state) in &next_map {
            match self.devices.get(serial) {
                None => {
                    let event_type = if next_state.eq_ignore_ascii_case("unauthorized") {
                        "device.unauthorized"
                    } else if next_state.eq_ignore_ascii_case("device") {
                        "device.connected"
                    } else {
                        "device.offline"
                    };
                    self.push(
                        event_type,
                        now_ms,
                        json!({
                            "title": "ADB device attached",
                            "deviceId": crate::redact::display_device_id(serial),
                            "state": next_state,
                            "authorized": next_state.eq_ignore_ascii_case("device"),
                        }),
                    );
                }
                Some(prev_state) if !prev_state.eq_ignore_ascii_case(next_state) => {
                    let event_type = if next_state.eq_ignore_ascii_case("device") {
                        "device.authorized"
                    } else if next_state.eq_ignore_ascii_case("unauthorized") {
                        "device.unauthorized"
                    } else {
                        "device.offline"
                    };
                    self.push(
                        event_type,
                        now_ms,
                        json!({
                            "title": "ADB device state changed",
                            "deviceId": crate::redact::display_device_id(serial),
                            "previousState": prev_state,
                            "state": next_state,
                            "authorized": next_state.eq_ignore_ascii_case("device"),
                        }),
                    );
                }
                _ => {}
            }
        }
        let previous: Vec<_> = self.devices.keys().cloned().collect();
        for serial in &previous {
            if !next_map.contains_key(serial) {
                self.push(
                    "device.disconnected",
                    now_ms,
                    json!({
                        "title": "ADB device detached",
                        "deviceId": crate::redact::display_device_id(serial),
                    }),
                );
            }
        }

        if self.portproxy_rules != portproxy_rules {
            self.push(
                "portproxy.changed",
                now_ms,
                json!({
                    "title": "Portproxy rules changed",
                    "ruleCount": portproxy_rules.len(),
                    "available": portproxy_available,
                }),
            );
        }
        if self.forward_rules != forward_rules {
            self.push(
                "forward.changed",
                now_ms,
                json!({
                    "title": "ADB forward rules changed",
                    "ruleCount": forward_rules.len(),
                }),
            );
        }
        if self.reverse_rules != reverse_rules {
            self.push(
                "reverse.changed",
                now_ms,
                json!({
                    "title": "ADB reverse rules changed",
                    "ruleCount": reverse_rules.len(),
                }),
            );
        }

        self.devices = next_map;
        self.portproxy_rules = portproxy_rules.to_vec();
        self.forward_rules = forward_rules.to_vec();
        self.reverse_rules = reverse_rules.to_vec();
        (self.seq - before_seq) as usize
    }

    fn events_since(&self, since_seq: u64) -> Vec<AdbModuleEvent> {
        self.history
            .iter()
            .filter(|e| e.seq > since_seq)
            .cloned()
            .collect()
    }
}

/// Shared runtime instance bound to one `MPT_DATA_ROOT`.
pub struct RootRuntime {
    pub paths: ToolPaths,
    pub notify: Arc<Notify>,
    refresh_gate: AsyncMutex<()>,
    log_gate: AsyncMutex<()>,
    state: Mutex<AdbServiceState>,
    activity: Mutex<VecDeque<String>>,
    events: Mutex<EventTracker>,
    last_seen_online: Mutex<HashMap<String, String>>,
    wifi_refreshes: Mutex<HashMap<WifiDeviceConfig, WifiRefreshCache>>,
    wifi_adb_path: Mutex<Option<String>>,
    last_wakeup_ms: Mutex<Option<u64>>,
    active_workflows: Mutex<HashMap<u64, CancellationToken>>,
    next_workflow_id: AtomicU64,
    active_commands: Mutex<HashMap<String, (u64, CancellationToken)>>,
    next_command_id: AtomicU64,
    log_rotation_count: AtomicU64,
    last_log_error: Mutex<String>,
    refresh_count: AtomicU64,
    last_health: Mutex<String>,
    last_idle_config_error: Mutex<String>,
    hooks: Mutex<RuntimeHooks>,
}

/// RAII guard unregistering an active workflow token on normal exit, error, or drop.
pub struct WorkflowGuard<'a> {
    rt: &'a RootRuntime,
    id: u64,
    pub cancel: CancellationToken,
}

impl Drop for WorkflowGuard<'_> {
    fn drop(&mut self) {
        self.rt
            .active_workflows
            .lock()
            .expect("workflows mutex poisoned")
            .remove(&self.id);
    }
}

/// RAII guard unregistering an in-flight command cancellation token on exit or drop.
pub struct CommandCancelGuard<'a> {
    rt: &'a RootRuntime,
    invocation_id: String,
    token_id: u64,
}

impl Drop for CommandCancelGuard<'_> {
    fn drop(&mut self) {
        let mut map = self
            .rt
            .active_commands
            .lock()
            .expect("commands cancel mutex poisoned");
        if map
            .get(&self.invocation_id)
            .is_some_and(|(id, _)| *id == self.token_id)
        {
            map.remove(&self.invocation_id);
        }
    }
}

static REGISTRY: OnceLock<Mutex<HashMap<PathBuf, Arc<RootRuntime>>>> = OnceLock::new();

fn registry() -> &'static Mutex<HashMap<PathBuf, Arc<RootRuntime>>> {
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

fn normalize_root_key(root: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for comp in root.components() {
        normalized.push(comp);
    }
    normalized
}

/// Gets or creates the shared `RootRuntime` for `root`.
pub fn runtime_for(root: &Path) -> Arc<RootRuntime> {
    let key = normalize_root_key(root);
    let mut map = registry().lock().expect("runtime registry poisoned");
    if let Some(existing) = map.get(&key) {
        return Arc::clone(existing);
    }
    let paths = ToolPaths::from_root(&key);
    let initial = load_persisted_state(&paths).unwrap_or_else(|| {
        AdbServiceState::starting(std::process::id(), &paths.config_path.to_string_lossy())
    });
    let rt = Arc::new(RootRuntime {
        paths,
        notify: Arc::new(Notify::new()),
        refresh_gate: AsyncMutex::new(()),
        log_gate: AsyncMutex::new(()),
        state: Mutex::new(initial),
        activity: Mutex::new(VecDeque::new()),
        events: Mutex::new(EventTracker::default()),
        last_seen_online: Mutex::new(HashMap::new()),
        wifi_refreshes: Mutex::new(HashMap::new()),
        wifi_adb_path: Mutex::new(None),
        last_wakeup_ms: Mutex::new(None),
        active_workflows: Mutex::new(HashMap::new()),
        next_workflow_id: AtomicU64::new(1),
        active_commands: Mutex::new(HashMap::new()),
        next_command_id: AtomicU64::new(1),
        log_rotation_count: AtomicU64::new(0),
        last_log_error: Mutex::new(String::new()),
        refresh_count: AtomicU64::new(0),
        last_health: Mutex::new(String::new()),
        last_idle_config_error: Mutex::new(String::new()),
        hooks: Mutex::new(RuntimeHooks::default()),
    });
    map.insert(key, Arc::clone(&rt));
    rt
}

/// Installs custom backend hooks (process runner, TCP prober, clock, platform flags) for `root`.
/// Intended for deterministic integration tests without side effects.
pub fn install_hooks(root: &Path, hooks: RuntimeHooks) {
    let rt = runtime_for(root);
    *rt.hooks.lock().expect("hooks mutex poisoned") = hooks;
}

/// Removes a root's cached runtime entry (for clean test teardown).
pub fn remove_runtime(root: &Path) {
    let key = normalize_root_key(root);
    registry().lock().expect("runtime registry poisoned").remove(&key);
}

impl RootRuntime {
    pub fn hooks(&self) -> RuntimeHooks {
        self.hooks.lock().expect("hooks mutex poisoned").clone()
    }

    pub fn snapshot(&self) -> AdbServiceState {
        self.state.lock().expect("state mutex poisoned").clone()
    }

    pub fn notify_settings_changed(&self) {
        self.notify.notify_one();
    }

    pub fn events_since(&self, since_seq: u64) -> (u64, Vec<AdbModuleEvent>) {
        let tracker = self.events.lock().expect("events mutex poisoned");
        (tracker.seq, tracker.events_since(since_seq))
    }

    /// Atomically starts tracking a workflow cancellation token if none is already active.
    pub fn try_begin_workflow(&self, parent: &CancellationToken) -> Option<WorkflowGuard<'_>> {
        let mut map = self
            .active_workflows
            .lock()
            .expect("workflows mutex poisoned");
        if !map.is_empty() {
            return None;
        }
        let id = self.next_workflow_id.fetch_add(1, Ordering::Relaxed);
        let cancel = parent.child_token();
        map.insert(id, cancel.clone());
        Some(WorkflowGuard {
            rt: self,
            id,
            cancel,
        })
    }

    pub fn workflow_active(&self) -> bool {
        !self
            .active_workflows
            .lock()
            .expect("workflows mutex poisoned")
            .is_empty()
    }

    pub fn register_workflow_cancel(&self, token: CancellationToken) {
        let id = self.next_workflow_id.fetch_add(1, Ordering::Relaxed);
        let mut map = self
            .active_workflows
            .lock()
            .expect("workflows mutex poisoned");
        map.clear();
        map.insert(id, token);
    }

    pub fn clear_workflow_cancel(&self) {
        self.active_workflows
            .lock()
            .expect("workflows mutex poisoned")
            .clear();
    }

    pub fn cancel_active_workflow(&self) -> bool {
        let tokens: Vec<CancellationToken> = self
            .active_workflows
            .lock()
            .expect("workflows mutex poisoned")
            .values()
            .cloned()
            .collect();
        if tokens.is_empty() {
            return false;
        }
        for token in tokens {
            token.cancel();
        }
        true
    }

    pub fn register_command_cancel(
        &self,
        invocation_id: &str,
        cancel: CancellationToken,
    ) -> CommandCancelGuard<'_> {
        let token_id = self.next_command_id.fetch_add(1, Ordering::Relaxed);
        self.active_commands
            .lock()
            .expect("commands cancel mutex poisoned")
            .insert(invocation_id.to_string(), (token_id, cancel));
        CommandCancelGuard {
            rt: self,
            invocation_id: invocation_id.to_string(),
            token_id,
        }
    }

    pub fn cancel_command(&self, invocation_id: &str) -> bool {
        if let Some((_, tok)) = self
            .active_commands
            .lock()
            .expect("commands cancel mutex poisoned")
            .get(invocation_id)
            .cloned()
        {
            tok.cancel();
            true
        } else {
            false
        }
    }

    pub fn log_stats(&self) -> LogStats {
        let policy = self.hooks().log_policy;
        let bytes = if is_reparse_point_or_symlink(&self.paths.service_log_path) {
            0
        } else {
            fs::metadata(&self.paths.service_log_path)
                .map(|m| m.len())
                .unwrap_or(0)
        };
        let mut rotated_files = 0usize;
        for idx in 1..=policy.max_backups {
            let p = rotated_log_path(&self.paths.service_log_path, idx);
            if p.is_file() && !is_reparse_point_or_symlink(&p) {
                rotated_files += 1;
            }
        }
        let last_error = self
            .last_log_error
            .lock()
            .expect("last_log_error mutex poisoned")
            .clone();
        LogStats {
            bytes,
            rotated_files,
            rotation_count: self.log_rotation_count.load(Ordering::Relaxed),
            last_error,
        }
    }

    fn set_state(&self, mut next: AdbServiceState) {
        next.recent_activity = self.activity_snapshot();
        next.last_event_seq = self.events.lock().expect("events mutex poisoned").seq;
        next.workflow_active = self.workflow_active();
        let stats = self.log_stats();
        next.log_file_bytes = stats.bytes;
        next.rotated_log_count = stats.rotated_files;
        next.log_rotation_count = stats.rotation_count;
        next.last_log_error = stats.last_error;
        *self.state.lock().expect("state mutex poisoned") = next;
    }

    fn activity_snapshot(&self) -> Vec<String> {
        self.activity
            .lock()
            .expect("activity mutex poisoned")
            .iter()
            .rev()
            .take(MAX_ACTIVITY_SNAPSHOT)
            .cloned()
            .collect()
    }

    pub async fn record_activity(&self, level: &str, message: &str) {
        let hooks = self.hooks();
        let ts = format_unix_ms(hooks.clock.now_unix_ms());
        let safe_msg = redact_secrets(message);
        let line = format!("{ts} [{level}] {safe_msg}");
        {
            let mut act = self.activity.lock().expect("activity mutex poisoned");
            act.push_back(line);
            while act.len() > MAX_ACTIVITY_ENTRIES {
                act.pop_front();
            }
        }
        let _guard = self.log_gate.lock().await;
        match append_rotated_jsonl_with_policy(
            &self.paths.root,
            &self.paths.service_log_path,
            &ts,
            level,
            &safe_msg,
            hooks.log_policy,
        ) {
            Ok(rotated) => {
                if rotated {
                    self.log_rotation_count.fetch_add(1, Ordering::Relaxed);
                }
                self.last_log_error
                    .lock()
                    .expect("last_log_error mutex poisoned")
                    .clear();
            }
            Err(err) => {
                let mut slot = self
                    .last_log_error
                    .lock()
                    .expect("last_log_error mutex poisoned");
                *slot = redact_secrets(&err.to_string());
            }
        }
    }

    pub fn read_logs(&self, limit: usize) -> Vec<serde_json::Value> {
        let policy = self.hooks().log_policy;
        read_rotated_logs(
            &self.paths.root,
            &self.paths.service_log_path,
            limit,
            policy.max_backups,
        )
    }

    pub fn compute_refresh_delay(&self, config: &DeviceConfiguration) -> Duration {
        let hooks = self.hooks();
        let mut delay = hooks.interval.clamp(Duration::from_secs(1), Duration::from_secs(60));
        let now_mono = hooks.clock.monotonic_ms();
        let caches = self.wifi_refreshes.lock().expect("wifi cache poisoned");
        for entry in &config.wifi_devices {
            if !entry.enabled {
                continue;
            }
            if let Some(cache) = caches.get(entry) {
                let interval_ms = (entry.interval_seconds.clamp(5, 86_400) as u64) * 1_000;
                let elapsed = now_mono.saturating_sub(cache.completed_at_ms);
                let remaining = Duration::from_millis(interval_ms.saturating_sub(elapsed));
                if remaining < delay {
                    delay = remaining;
                }
            }
        }
        delay
    }

    /// Runs a single maintenance refresh cycle (live `adb` scan, forward/reverse list,
    /// read-only portproxy check, wired forward maintenance, Wi-Fi TCP probe/recovery,
    /// WakeupPad 30s throttle, event tracking, and state persistence).
    pub async fn refresh_once(
        &self,
        force_wifi_refresh: bool,
        cancel: &CancellationToken,
    ) -> Result<AdbServiceState> {
        let _gate = self.refresh_gate.lock().await;
        if cancel.is_cancelled() {
            return Err(anyhow!("{ERR_COMMAND_CANCELLED}: 刷新操作已取消。"));
        }
        let hooks = self.hooks();
        let started_mono = hooks.clock.monotonic_ms();
        let loaded = DeviceConfiguration::load_from_path(&self.paths.config_path);
        let config = loaded.configuration;
        let configured_adb = read_adb_path(&self.paths);
        let adb_path = resolve_adb_path(&configured_adb, hooks.is_macos);

        // Invalidate Wi-Fi refresh cache when adb path or configuration entries change.
        {
            let mut prev_adb = self.wifi_adb_path.lock().expect("wifi adb mutex poisoned");
            let mut caches = self.wifi_refreshes.lock().expect("wifi cache poisoned");
            if prev_adb.as_deref() != Some(&adb_path) {
                caches.clear();
                *prev_adb = Some(adb_path.clone());
            }
            let enabled_set: HashSet<WifiDeviceConfig> = config
                .wifi_devices
                .iter()
                .filter(|w| w.enabled)
                .cloned()
                .collect();
            caches.retain(|entry, _| enabled_set.contains(entry));
        }

        let devices_res = hooks
            .runner
            .run(
                ProcessRequest {
                    program: adb_path.clone(),
                    args: vec!["devices".to_string(), "-l".to_string()],
                    timeout: Duration::from_secs(8),
                    stdin: None,
                },
                cancel,
            )
            .await;
        if cancel.is_cancelled() {
            return Err(anyhow!("{ERR_COMMAND_CANCELLED}: 刷新操作已取消。"));
        }
        let device_details = if devices_res.success() {
            parse_adb_devices_detailed(&devices_res.stdout)
        } else {
            Vec::new()
        };
        let detected_devices: HashMap<String, String> = device_details
            .iter()
            .map(|d| (d.id.clone(), d.state.clone()))
            .collect();

        let (forward_rules, reverse_rules) = if devices_res.success() {
            let fwd = hooks
                .runner
                .run(
                    ProcessRequest {
                        program: adb_path.clone(),
                        args: vec!["forward".to_string(), "--list".to_string()],
                        timeout: Duration::from_secs(5),
                        stdin: None,
                    },
                    cancel,
                )
                .await;
            if cancel.is_cancelled() {
                return Err(anyhow!("{ERR_COMMAND_CANCELLED}: 刷新操作已取消。"));
            }
            let rev = hooks
                .runner
                .run(
                    ProcessRequest {
                        program: adb_path.clone(),
                        args: vec!["reverse".to_string(), "--list".to_string()],
                        timeout: Duration::from_secs(5),
                        stdin: None,
                    },
                    cancel,
                )
                .await;
            if cancel.is_cancelled() {
                return Err(anyhow!("{ERR_COMMAND_CANCELLED}: 刷新操作已取消。"));
            }
            let fwd_list = if fwd.success() {
                parse_adb_socket_rules(&fwd.stdout, None)
            } else {
                Vec::new()
            };
            let rev_list = if rev.success() {
                parse_adb_socket_rules(&rev.stdout, None)
            } else {
                Vec::new()
            };
            (fwd_list, rev_list)
        } else {
            (Vec::new(), Vec::new())
        };

        let pp_res = read_portproxy_readonly(hooks.runner.as_ref(), hooks.is_windows, cancel).await;
        if cancel.is_cancelled() {
            return Err(anyhow!("{ERR_COMMAND_CANCELLED}: 刷新操作已取消。"));
        }
        let portproxy_rules = if pp_res.success() {
            parse_portproxy_output(&pp_res.stdout)
        } else {
            Vec::new()
        };

        let now_ms = hooks.clock.now_unix_ms();
        let now_ts = format_unix_ms(now_ms);

        // Maintain configured wired devices
        let mut forward_devices = Vec::new();
        for entry in &config.forward_devices {
            if cancel.is_cancelled() {
                return Err(anyhow!("{ERR_COMMAND_CANCELLED}: 刷新操作已取消。"));
            }
            let raw_state = detected_devices
                .get(&entry.device_id)
                .map(String::as_str)
                .unwrap_or("disconnected");
            let is_online = raw_state.eq_ignore_ascii_case("device");
            if is_online {
                self.last_seen_online
                    .lock()
                    .expect("last_seen mutex poisoned")
                    .insert(entry.device_id.clone(), now_ts.clone());
            }
            let last_seen = self
                .last_seen_online
                .lock()
                .expect("last_seen mutex poisoned")
                .get(&entry.device_id)
                .cloned()
                .unwrap_or_default();
            let internal_port = entry.port.saturating_add(INTERNAL_PORT_OFFSET);
            let proxy_ready = portproxy_rules.iter().any(|r| {
                r.listen_address == "0.0.0.0"
                    && r.listen_port == entry.port
                    && r.connect_port == internal_port
                    && r.connect_address.eq_ignore_ascii_case("127.0.0.1")
            });
            let mut forward_ready = false;
            let mut last_action = if raw_state.eq_ignore_ascii_case("unauthorized") {
                "设备未授权，请在手机上确认 USB 调试授权".to_string()
            } else if raw_state.eq_ignore_ascii_case("offline") {
                "设备离线，请重新插拔或检查 ADB 连接".to_string()
            } else {
                "等待设备连接".to_string()
            };
            if is_online {
                let fwd = hooks
                    .runner
                    .run(
                        ProcessRequest {
                            program: adb_path.clone(),
                            args: vec![
                                "-s".to_string(),
                                entry.device_id.clone(),
                                "forward".to_string(),
                                format!("tcp:{internal_port}"),
                                "tcp:5555".to_string(),
                            ],
                            timeout: Duration::from_secs(8),
                            stdin: None,
                        },
                        cancel,
                    )
                    .await;
                if cancel.is_cancelled() {
                    return Err(anyhow!("{ERR_COMMAND_CANCELLED}: 刷新操作已取消。"));
                }
                forward_ready = fwd.success();
                last_action = if forward_ready {
                    format!("USB 5555 → 本机 {internal_port} 已保持")
                } else {
                    compact_first_line(fwd.error_text())
                };
            }
            forward_devices.push(AdbForwardDeviceState {
                device_id: entry.device_id.clone(),
                public_port: entry.port,
                internal_port,
                status: normalize_device_state(raw_state).to_string(),
                authorized: is_online,
                last_seen_online: last_seen,
                port_proxy_ready: proxy_ready,
                adb_forward_ready: forward_ready,
                last_action,
            });
        }

        // Maintain configured Wi-Fi devices with monotonic interval caching
        let mut wifi_devices = Vec::new();
        for entry in &config.wifi_devices {
            if cancel.is_cancelled() {
                return Err(anyhow!("{ERR_COMMAND_CANCELLED}: 刷新操作已取消。"));
            }
            let usb_state = detected_devices.get(&entry.usb_serial).cloned();
            let network_key = format!("{}:{}", entry.host, entry.port);
            let network_state = detected_devices.get(&network_key).cloned();
            let now_mono = hooks.clock.monotonic_ms();
            let interval_ms = (entry.interval_seconds.clamp(5, 86_400) as u64) * 1_000;

            if entry.enabled && !force_wifi_refresh {
                let cached = self
                    .wifi_refreshes
                    .lock()
                    .expect("wifi cache poisoned")
                    .get(entry)
                    .cloned();
                if let Some(prev) = cached {
                    if prev.usb_state == usb_state
                        && prev.network_state == network_state
                        && now_mono.saturating_sub(prev.completed_at_ms) < interval_ms
                    {
                        wifi_devices.push(prev.state);
                        continue;
                    }
                }
            }

            let wifi_state =
                refresh_wifi_device(&hooks, &adb_path, entry, &detected_devices, cancel).await;
            if cancel.is_cancelled() {
                return Err(anyhow!("{ERR_COMMAND_CANCELLED}: 刷新操作已取消。"));
            }
            wifi_devices.push(wifi_state.clone());
            if entry.enabled {
                self.wifi_refreshes
                    .lock()
                    .expect("wifi cache poisoned")
                    .insert(
                        entry.clone(),
                        WifiRefreshCache {
                            completed_at_ms: hooks.clock.monotonic_ms(),
                            usb_state,
                            network_state,
                            state: wifi_state,
                        },
                    );
            }
        }

        // WakeupPad throttled at 30 seconds
        if !config.wakeup_pad_device_id.trim().is_empty() && !cancel.is_cancelled() {
            let pad_id = config.wakeup_pad_device_id.trim();
            let pad_online = detected_devices
                .get(pad_id)
                .is_some_and(|s| s.eq_ignore_ascii_case("device"));
            if pad_online {
                let now_mono = hooks.clock.monotonic_ms();
                let should_wake = {
                    let mut last = self
                        .last_wakeup_ms
                        .lock()
                        .expect("wakeup mutex poisoned");
                    match *last {
                        Some(prev) if now_mono.saturating_sub(prev) < WAKEUP_THROTTLE_MS => false,
                        _ => {
                            *last = Some(now_mono);
                            true
                        }
                    }
                };
                if should_wake {
                    let _ = hooks
                        .runner
                        .run(
                            ProcessRequest {
                                program: adb_path.clone(),
                                args: vec![
                                    "-s".to_string(),
                                    pad_id.to_string(),
                                    "shell".to_string(),
                                    "input".to_string(),
                                    "keyevent".to_string(),
                                    "KEYCODE_ENTER".to_string(),
                                ],
                                timeout: Duration::from_secs(8),
                                stdin: None,
                            },
                            cancel,
                        )
                        .await;
                }
            }
        }
        if cancel.is_cancelled() {
            return Err(anyhow!("{ERR_COMMAND_CANCELLED}: 刷新操作已取消。"));
        }

        // Emit USB / device / portproxy / forward / reverse transition events
        let emitted_events = {
            let mut tracker = self.events.lock().expect("events poisoned");
            tracker.record_snapshot(
                now_ms,
                &device_details,
                &portproxy_rules,
                pp_res.success(),
                &forward_rules,
                &reverse_rules,
            )
        };

        let online_count = forward_devices.iter().filter(|d| d.status == "online").count();
        let reachable_wifi = wifi_devices.iter().filter(|d| d.status == "reachable").count();
        let config_error = if loaded.exists {
            loaded.error
        } else {
            String::new()
        };
        let last_error = if !config_error.is_empty() {
            config_error.clone()
        } else if !devices_res.success() {
            compact_first_line(&devices_res.message())
        } else if hooks.is_windows && !pp_res.success() {
            compact_first_line(&pp_res.message())
        } else {
            String::new()
        };
        let health = if devices_res.success()
            && config_error.is_empty()
            && (!hooks.is_windows || pp_res.success())
        {
            "active"
        } else {
            "degraded"
        };
        let summary = if !config_error.is_empty() {
            config_error.clone()
        } else if !devices_res.success() {
            compact_first_line(&devices_res.message())
        } else {
            format!(
                "{online_count}/{} 台有线设备在线，{reachable_wifi}/{} 台无线设备可连接",
                forward_devices.len(),
                wifi_devices.len()
            )
        };

        let refresh_count = self.refresh_count.fetch_add(1, Ordering::Relaxed) + 1;
        let duration_ms = hooks.clock.monotonic_ms().saturating_sub(started_mono);
        let broker_avail = probe_broker_availability(hooks.broker_launch_resolver.as_ref());
        let pending_broker_count = list_broker_requests(&self.paths, now_ms)
            .iter()
            .filter(|r| !r.expired)
            .count();

        let prev_health = {
            let mut slot = self.last_health.lock().expect("last_health mutex poisoned");
            std::mem::replace(&mut *slot, health.to_string())
        };
        if prev_health != health {
            let lvl = if health == "degraded" { "warning" } else { "info" };
            self.record_activity(lvl, &format!("service health -> {health}: {summary}"))
                .await;
        } else if emitted_events > 0 {
            self.record_activity(
                "info",
                &format!("state changed: {emitted_events} event(s), {summary}"),
            )
            .await;
        }

        let next = AdbServiceState {
            pid: std::process::id(),
            updated_at: now_ts,
            health: health.to_string(),
            summary,
            adb_path,
            configuration_path: self.paths.config_path.to_string_lossy().to_string(),
            wakeup_pad_device_id: config.wakeup_pad_device_id,
            forward_devices,
            wifi_devices,
            port_proxy_rules: portproxy_rules,
            adb_forward_rules: forward_rules,
            adb_reverse_rules: reverse_rules,
            recent_activity: Vec::new(),
            detected_devices,
            device_details,
            last_event_seq: 0,
            config_error,
            last_error,
            last_refresh_duration_ms: duration_ms,
            refresh_count,
            workflow_active: false,
            broker_available: broker_avail.available,
            broker_message: broker_avail.message,
            pending_broker_count,
            log_file_bytes: 0,
            rotated_log_count: 0,
            log_rotation_count: 0,
            last_log_error: String::new(),
        };
        self.set_state(next);
        let final_snapshot = self.snapshot();
        persist_state(&self.paths, &final_snapshot);
        Ok(final_snapshot)
    }
}

async fn refresh_wifi_device(
    hooks: &RuntimeHooks,
    adb_path: &str,
    entry: &WifiDeviceConfig,
    detected_devices: &HashMap<String, String>,
    cancel: &CancellationToken,
) -> AdbWifiDeviceState {
    if !entry.enabled {
        return AdbWifiDeviceState {
            name: entry.name.clone(),
            enabled: false,
            usb_serial: entry.usb_serial.clone(),
            host: entry.host.clone(),
            port: entry.port,
            interval_seconds: entry.interval_seconds,
            status: "disabled".to_string(),
            last_action: "配置中已停用".to_string(),
        };
    }

    let reachable = hooks
        .tcp
        .can_connect(entry.host.clone(), entry.port, Duration::from_secs(2), cancel)
        .await;
    let endpoint = format!("{}:{}", entry.host, entry.port);
    if reachable {
        let connect = hooks
            .runner
            .run(
                ProcessRequest {
                    program: adb_path.to_string(),
                    args: vec!["connect".to_string(), endpoint],
                    timeout: Duration::from_secs(5),
                    stdin: None,
                },
                cancel,
            )
            .await;
        let out_lower = connect.stdout.to_ascii_lowercase();
        let failed = !connect.success()
            || out_lower.contains("failed")
            || out_lower.contains("cannot connect")
            || out_lower.contains("unable to connect");
        if failed {
            return AdbWifiDeviceState {
                name: entry.name.clone(),
                enabled: true,
                usb_serial: entry.usb_serial.clone(),
                host: entry.host.clone(),
                port: entry.port,
                interval_seconds: entry.interval_seconds,
                status: "error".to_string(),
                last_action: compact_first_line(connect.error_text()),
            };
        }
        return AdbWifiDeviceState {
            name: entry.name.clone(),
            enabled: true,
            usb_serial: entry.usb_serial.clone(),
            host: entry.host.clone(),
            port: entry.port,
            interval_seconds: entry.interval_seconds,
            status: "reachable".to_string(),
            last_action: "网络 ADB 可连接".to_string(),
        };
    }

    let usb_online = detected_devices
        .get(&entry.usb_serial)
        .is_some_and(|s| s.eq_ignore_ascii_case("device"));
    if !usb_online {
        return AdbWifiDeviceState {
            name: entry.name.clone(),
            enabled: true,
            usb_serial: entry.usb_serial.clone(),
            host: entry.host.clone(),
            port: entry.port,
            interval_seconds: entry.interval_seconds,
            status: "waiting-usb".to_string(),
            last_action: "等待恢复用 USB 设备".to_string(),
        };
    }

    let tcpip = hooks
        .runner
        .run(
            ProcessRequest {
                program: adb_path.to_string(),
                args: vec![
                    "-s".to_string(),
                    entry.usb_serial.clone(),
                    "tcpip".to_string(),
                    entry.port.to_string(),
                ],
                timeout: Duration::from_secs(8),
                stdin: None,
            },
            cancel,
        )
        .await;
    if tcpip.success() {
        let _ = hooks
            .runner
            .run(
                ProcessRequest {
                    program: adb_path.to_string(),
                    args: vec!["connect".to_string(), endpoint],
                    timeout: Duration::from_secs(8),
                    stdin: None,
                },
                cancel,
            )
            .await;
    }
    let detail = if tcpip.success() {
        "已通过 USB 请求开启网络 ADB".to_string()
    } else {
        compact_first_line(tcpip.error_text())
    };
    AdbWifiDeviceState {
        name: entry.name.clone(),
        enabled: true,
        usb_serial: entry.usb_serial.clone(),
        host: entry.host.clone(),
        port: entry.port,
        interval_seconds: entry.interval_seconds,
        status: "recovering".to_string(),
        last_action: detail,
    }
}

/// Runs the `adb-forwarder.service` background maintenance loop.
///
/// Zero polling when idle: if no devices are configured, the task parks on `cancel` / `notify`
/// without spawning `adb` or waking on a timer.
pub async fn run(root: PathBuf, unit: String, cancel: CancellationToken) -> Result<()> {
    if !unit.eq_ignore_ascii_case(SERVICE_UNIT_ID) {
        bail!("Unsupported service unit '{unit}'; expected '{SERVICE_UNIT_ID}'.");
    }
    let rt = runtime_for(&root);
    rt.paths.ensure_data_dirs()?;

    loop {
        if cancel.is_cancelled() {
            break;
        }
        let loaded = DeviceConfiguration::load_from_path(&rt.paths.config_path);
        if loaded.configuration.is_idle() {
            {
                let mut caches = rt.wifi_refreshes.lock().expect("wifi cache poisoned");
                caches.clear();
            }
            let hooks = rt.hooks();
            let now_ms = hooks.clock.now_unix_ms();
            let config_error = if loaded.exists {
                loaded.error
            } else {
                String::new()
            };
            let prev_idle_err = {
                let mut slot = rt
                    .last_idle_config_error
                    .lock()
                    .expect("idle config error mutex poisoned");
                std::mem::replace(&mut *slot, config_error.clone())
            };
            if prev_idle_err != config_error && !config_error.is_empty() {
                rt.record_activity("warning", &format!("config error: {config_error}"))
                    .await;
            }
            let broker_avail = probe_broker_availability(hooks.broker_launch_resolver.as_ref());
            let pending_broker_count = list_broker_requests(&rt.paths, now_ms)
                .iter()
                .filter(|r| !r.expired)
                .count();
            let health = if config_error.is_empty() {
                "idle".to_string()
            } else {
                "degraded".to_string()
            };
            let prev = rt.snapshot();
            let next = AdbServiceState {
                updated_at: format_unix_ms(now_ms),
                forward_devices: Vec::new(),
                wifi_devices: Vec::new(),
                wakeup_pad_device_id: String::new(),
                health: health.clone(),
                summary: if config_error.is_empty() {
                    "未配置自动维护设备，后台待机。可在页面手动扫描设备。".to_string()
                } else {
                    config_error.clone()
                },
                config_error: config_error.clone(),
                last_error: config_error,
                broker_available: broker_avail.available,
                broker_message: broker_avail.message,
                pending_broker_count,
                ..prev
            };
            {
                let mut slot = rt.last_health.lock().expect("last_health mutex poisoned");
                *slot = health;
            }
            rt.set_state(next);
            persist_state(&rt.paths, &rt.snapshot());
            // Block purely on cancel or settings change notification — zero idle polling.
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = rt.notify.notified() => continue,
            }
        }

        let refreshed = match rt.refresh_once(false, &cancel).await {
            Ok(_) => true,
            Err(err) => {
                if cancel.is_cancelled() {
                    break;
                }
                let msg = err.to_string();
                rt.record_activity("error", &format!("refresh failed: {msg}")).await;
                let hooks = rt.hooks();
                let prev = rt.snapshot();
                rt.set_state(AdbServiceState {
                    updated_at: format_unix_ms(hooks.clock.now_unix_ms()),
                    health: "degraded".to_string(),
                    summary: msg.clone(),
                    last_error: msg,
                    ..prev
                });
                persist_state(&rt.paths, &rt.snapshot());
                false
            }
        };

        let delay = if refreshed {
            rt.compute_refresh_delay(&loaded.configuration)
        } else {
            rt.hooks()
                .interval
                .clamp(Duration::from_secs(1), Duration::from_secs(60))
        };
        let hooks = rt.hooks();
        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = rt.notify.notified() => continue,
            _ = hooks.clock.sleep(delay, &cancel) => {}
        }
    }

    Ok(())
}

fn load_persisted_state(paths: &ToolPaths) -> Option<AdbServiceState> {
    let raw = fs::read_to_string(&paths.service_state_path).ok()?;
    serde_json::from_str(&raw).ok()
}

fn persist_state(paths: &ToolPaths, state: &AdbServiceState) {
    if let Ok(bytes) = serde_json::to_vec_pretty(state) {
        let _ = write_atomic_replace(&paths.service_state_path, &bytes);
    }
}

fn rotated_log_path(base: &Path, index: usize) -> PathBuf {
    let name = base
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("service.jsonl");
    base.with_file_name(format!("{name}.{index}"))
}

/// Appends a single redacted JSONL entry with size-bounded multi-backup rotation.
/// Returns `Ok(true)` if log rotation occurred before appending.
pub fn append_rotated_jsonl_with_policy(
    root: &Path,
    path: &Path,
    ts: &str,
    level: &str,
    message: &str,
    policy: LogRotationPolicy,
) -> Result<bool> {
    if has_reparse_point_below_root(root, path) || is_reparse_point_or_symlink(path) {
        bail!("日志路径包含符号链接或重解析点，已拒绝写入。");
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
        if has_reparse_point_below_root(root, parent) || is_reparse_point_or_symlink(parent) {
            bail!("日志目录包含符号链接或重解析点，已拒绝写入。");
        }
    }
    let line = serde_json::to_string(&json!({
        "timestamp": ts,
        "level": level,
        "message": message,
    }))?;
    let incoming_bytes = (line.len() + 1) as u64;
    let max_bytes = policy.max_bytes.max(128);
    let mut rotated = false;

    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            bail!("日志文件是符号链接，已拒绝写入。");
        }
        let current_len = meta.len();
        if current_len > 0 && current_len.saturating_add(incoming_bytes) > max_bytes {
            if policy.max_backups == 0 {
                let _ = fs::remove_file(path);
                rotated = true;
            } else {
                let oldest = rotated_log_path(path, policy.max_backups);
                if is_reparse_point_or_symlink(&oldest) {
                    bail!("轮转日志文件包含符号链接，已拒绝轮转。");
                }
                if oldest.exists() {
                    fs::remove_file(&oldest)?;
                }
                for idx in (1..policy.max_backups).rev() {
                    let src = rotated_log_path(path, idx);
                    let dst = rotated_log_path(path, idx + 1);
                    if is_reparse_point_or_symlink(&src) || is_reparse_point_or_symlink(&dst) {
                        bail!("轮转日志文件包含符号链接，已拒绝轮转。");
                    }
                    if src.exists() {
                        if dst.exists() {
                            fs::remove_file(&dst)?;
                        }
                        fs::rename(&src, &dst)?;
                    }
                }
                let first = rotated_log_path(path, 1);
                if is_reparse_point_or_symlink(&first) {
                    bail!("轮转日志文件包含符号链接，已拒绝轮转。");
                }
                if first.exists() {
                    fs::remove_file(&first)?;
                }
                fs::rename(path, &first)?;
                rotated = true;
            }
        }
    }

    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    writeln!(file, "{line}")?;
    file.flush()?;
    Ok(rotated)
}

/// Reads up to `limit` newest JSONL log entries across `path` and rotated backups `.1..=.max_backups`.
/// Skips symlinks, oversized files, and corrupt lines, redacting secrets before returning.
pub fn read_rotated_logs(
    root: &Path,
    path: &Path,
    limit: usize,
    max_backups: usize,
) -> Vec<serde_json::Value> {
    if limit == 0 {
        return Vec::new();
    }
    let mut results = Vec::with_capacity(limit.min(256));
    let mut candidates = Vec::with_capacity(max_backups + 1);
    candidates.push(path.to_path_buf());
    for idx in 1..=max_backups {
        candidates.push(rotated_log_path(path, idx));
    }

    for candidate in candidates {
        if results.len() >= limit {
            break;
        }
        if !candidate.is_file()
            || has_reparse_point_below_root(root, &candidate)
            || is_reparse_point_or_symlink(&candidate)
        {
            continue;
        }
        if fs::metadata(&candidate)
            .map(|m| m.len() > MAX_READ_LOG_FILE_BYTES)
            .unwrap_or(true)
        {
            continue;
        }
        let Ok(raw) = fs::read_to_string(&candidate) else {
            continue;
        };
        for line in raw.lines().rev() {
            if results.len() >= limit {
                break;
            }
            if line.trim().is_empty() {
                continue;
            }
            let redacted = redact_secrets(line);
            if let Ok(entry) = serde_json::from_str::<serde_json::Value>(&redacted) {
                results.push(entry);
            }
        }
    }
    results
}
