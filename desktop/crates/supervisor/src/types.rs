use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

/// Default maximum number of log entries retained per unit.
pub const DEFAULT_LOG_CAPACITY: usize = 500;
/// Default maximum byte length of a single captured log line.
pub const DEFAULT_MAX_LOG_LINE_BYTES: usize = 16 * 1024;
/// Default number of log lines returned when `tail_lines == 0`.
pub const DEFAULT_TAIL_LINES: usize = 200;
/// Default maximum number of events retained in the supervisor event bus.
pub const DEFAULT_EVENT_CAPACITY: usize = 1000;
/// Default bounded capacity of each subscriber's replay/live stream delivery buffer.
pub const DEFAULT_STREAM_BUFFER: usize = 256;
/// Default graceful stop timeout when a unit spec leaves `stop_timeout` zero.
pub const DEFAULT_STOP_TIMEOUT: Duration = Duration::from_secs(5);
/// Default readiness probe timeout when a probe leaves `timeout` zero.
pub const DEFAULT_READINESS_TIMEOUT: Duration = Duration::from_secs(5);
/// Minimum healthy uptime before accumulated crash restarts are forgiven.
pub const MINIMUM_HEALTHY_WINDOW: Duration = Duration::from_secs(60);
/// Default ceiling for exponential restart backoff.
pub const MAXIMUM_RESTART_BACKOFF: Duration = Duration::from_secs(120);
/// Default restart attempts allowed before a unit transitions to [`UnitState::Failed`].
pub const DEFAULT_MAX_RESTARTS: u32 = 3;
/// Default initial restart backoff duration.
pub const DEFAULT_RESTART_BACKOFF: Duration = Duration::from_secs(2);

/// Boxed future returned by an embedded unit factory.
pub type UnitFuture = Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send + 'static>>;

/// Type-erased factory that produces a fresh future for each embedded unit launch/restart.
pub type UnitFactory = Arc<dyn Fn(String, CancellationToken) -> UnitFuture + Send + Sync + 'static>;

/// Distinguishes in-process embedded Tokio tasks from external worker executables.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum UnitKind {
    #[default]
    Embedded,
    External,
}

/// Lifecycle state of a supervised unit (mirrors `mypowertools.servicemanager.v1.UnitState`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum UnitState {
    Inactive,
    Activating,
    Active,
    Degraded,
    Failed,
    Deactivating,
}

impl UnitState {
    /// Returns the lowercase wire label matching legacy `UnitSupervisor` events.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Inactive => "inactive",
            Self::Activating => "activating",
            Self::Active => "active",
            Self::Degraded => "degraded",
            Self::Failed => "failed",
            Self::Deactivating => "deactivating",
        }
    }

    /// Returns `true` when the unit is actively starting, serving, or degraded.
    pub fn is_live(self) -> bool {
        matches!(self, Self::Activating | Self::Active | Self::Degraded)
    }
}

impl fmt::Display for UnitState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Automatic recovery policy for unexpected unit exits and panics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RestartPolicy {
    #[serde(default = "default_max_restarts")]
    pub max_restarts: u32,
    #[serde(
        default = "default_restart_backoff",
        rename = "backoffMs",
        with = "duration_ms"
    )]
    pub backoff: Duration,
    #[serde(default, rename = "maxBackoffMs", with = "opt_duration_ms")]
    pub max_backoff: Option<Duration>,
    #[serde(default, rename = "healthyWindowMs", with = "opt_duration_ms")]
    pub healthy_window: Option<Duration>,
}

impl Default for RestartPolicy {
    fn default() -> Self {
        Self {
            max_restarts: DEFAULT_MAX_RESTARTS,
            backoff: DEFAULT_RESTART_BACKOFF,
            max_backoff: None,
            healthy_window: None,
        }
    }
}

impl RestartPolicy {
    /// Creates a policy with explicit `max_restarts` and initial `backoff`.
    pub fn new(max_restarts: u32, backoff: Duration) -> Self {
        Self {
            max_restarts,
            backoff,
            max_backoff: None,
            healthy_window: None,
        }
    }

    /// Disables automatic restarts.
    pub fn never() -> Self {
        Self {
            max_restarts: 0,
            backoff: Duration::ZERO,
            max_backoff: Some(Duration::ZERO),
            healthy_window: None,
        }
    }

    /// Sets an explicit maximum backoff ceiling.
    pub fn with_max_backoff(mut self, max_backoff: Duration) -> Self {
        self.max_backoff = Some(max_backoff);
        self
    }

    /// Sets an explicit healthy-uptime window after which `restart_count` resets to zero.
    pub fn with_healthy_window(mut self, healthy_window: Duration) -> Self {
        self.healthy_window = Some(healthy_window);
        self
    }

    /// Effective healthy window matching legacy `UnitSupervisor.HealthyWindowFor`.
    pub fn effective_healthy_window(&self) -> Duration {
        if let Some(window) = self.healthy_window {
            return window;
        }
        let scaled = if self.backoff.is_zero() {
            Duration::ZERO
        } else {
            self.backoff.saturating_mul(10)
        };
        scaled.max(MINIMUM_HEALTHY_WINDOW)
    }

    /// Effective backoff ceiling (defaults to [`MAXIMUM_RESTART_BACKOFF`]).
    pub fn effective_max_backoff(&self) -> Duration {
        self.max_backoff.unwrap_or(MAXIMUM_RESTART_BACKOFF)
    }

    /// Exponential backoff delay for restart attempt `restart_count` (0-based),
    /// matching legacy `UnitSupervisor.BackoffFor`.
    pub fn backoff_for(&self, restart_count: u32) -> Duration {
        if self.backoff.is_zero() {
            return Duration::ZERO;
        }
        let shift = restart_count.min(8);
        let factor = 1u32 << shift;
        let scaled = self.backoff.saturating_mul(factor);
        scaled.min(self.effective_max_backoff())
    }

    /// Human-readable summary matching legacy proto `restart_policy` formatting.
    pub fn summary(&self) -> String {
        format!("{}/{}ms", self.max_restarts, self.backoff.as_millis())
    }
}

/// Supported readiness probe kinds.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ReadinessKind {
    #[default]
    None,
    Pipe,
    UnixSocket,
    Tcp,
    Other(String),
}

impl ReadinessKind {
    pub fn parse(raw: &str) -> Self {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") {
            Self::None
        } else if trimmed.eq_ignore_ascii_case("pipe") {
            Self::Pipe
        } else if trimmed.eq_ignore_ascii_case("unix-socket") {
            Self::UnixSocket
        } else if trimmed.eq_ignore_ascii_case("tcp") {
            Self::Tcp
        } else {
            Self::Other(trimmed.to_owned())
        }
    }

    pub fn as_str(&self) -> &str {
        match self {
            Self::None => "none",
            Self::Pipe => "pipe",
            Self::UnixSocket => "unix-socket",
            Self::Tcp => "tcp",
            Self::Other(other) => other.as_str(),
        }
    }

    pub fn is_none(&self) -> bool {
        matches!(self, Self::None)
    }
}

impl Serialize for ReadinessKind {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for ReadinessKind {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Ok(Self::parse(&raw))
    }
}

/// Static readiness probe configuration for a unit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReadinessProbe {
    #[serde(default)]
    pub kind: ReadinessKind,
    #[serde(default)]
    pub address: String,
    #[serde(default, rename = "timeoutMs", with = "duration_ms")]
    pub timeout: Duration,
}

impl Default for ReadinessProbe {
    fn default() -> Self {
        Self::none()
    }
}

impl ReadinessProbe {
    pub fn none() -> Self {
        Self {
            kind: ReadinessKind::None,
            address: String::new(),
            timeout: Duration::ZERO,
        }
    }

    pub fn pipe(address: impl Into<String>, timeout: Duration) -> Self {
        Self {
            kind: ReadinessKind::Pipe,
            address: address.into(),
            timeout,
        }
    }

    pub fn unix_socket(address: impl Into<String>, timeout: Duration) -> Self {
        Self {
            kind: ReadinessKind::UnixSocket,
            address: address.into(),
            timeout,
        }
    }

    pub fn tcp(address: impl Into<String>, timeout: Duration) -> Self {
        Self {
            kind: ReadinessKind::Tcp,
            address: address.into(),
            timeout,
        }
    }

    /// Returns the probe timeout, defaulting to [`DEFAULT_READINESS_TIMEOUT`] when zero.
    pub fn effective_timeout(&self) -> Duration {
        if self.timeout.is_zero() {
            DEFAULT_READINESS_TIMEOUT
        } else {
            self.timeout
        }
    }
}

/// Runtime readiness status exposed inside [`Snapshot`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReadinessStatus {
    pub ok: bool,
    pub message: String,
    pub kind: ReadinessKind,
    pub address: String,
    #[serde(rename = "timeoutMs", with = "duration_ms")]
    pub timeout: Duration,
}

impl ReadinessStatus {
    pub fn inactive() -> Self {
        Self {
            ok: false,
            message: "none".to_owned(),
            kind: ReadinessKind::None,
            address: String::new(),
            timeout: Duration::ZERO,
        }
    }
}

/// Static definition of a supervised unit (embedded task or external worker).
///
/// Mirrors `mypowertools.servicemanager.v1.UnitSpec` and the legacy JSON manifest schema.
/// Deserializing a legacy manifest without an explicit `"kind"` field automatically infers
/// [`UnitKind::External`] when `exec` is non-empty and [`UnitKind::Embedded`] otherwise.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UnitSpec {
    pub id: String,
    pub tool_id: String,
    pub display_name: String,
    pub kind: UnitKind,
    pub exec: String,
    pub arguments: Vec<String>,
    pub working_directory: Option<String>,
    pub environment: BTreeMap<String, String>,
    pub autostart: bool,
    pub enabled: bool,
    pub restart_policy: RestartPolicy,
    pub readiness: ReadinessProbe,
    #[serde(rename = "stopTimeoutMs", with = "duration_ms")]
    pub stop_timeout: Duration,
    pub data_roots: Vec<String>,
    pub depends_on: Vec<String>,
    pub instance_token: String,
    pub version: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UnitSpecWire {
    #[serde(alias = "unitId")]
    id: String,
    #[serde(default)]
    tool_id: String,
    #[serde(default)]
    display_name: String,
    #[serde(default)]
    kind: Option<UnitKind>,
    #[serde(default)]
    exec: String,
    #[serde(default)]
    arguments: Vec<String>,
    #[serde(default)]
    working_directory: Option<String>,
    #[serde(default)]
    environment: BTreeMap<String, String>,
    #[serde(default)]
    autostart: bool,
    #[serde(default = "default_true")]
    enabled: bool,
    #[serde(default)]
    restart_policy: RestartPolicy,
    #[serde(default)]
    readiness: ReadinessProbe,
    #[serde(
        default = "default_stop_timeout",
        rename = "stopTimeoutMs",
        with = "duration_ms"
    )]
    stop_timeout: Duration,
    #[serde(default)]
    data_roots: Vec<String>,
    #[serde(default)]
    depends_on: Vec<String>,
    #[serde(default)]
    instance_token: String,
    #[serde(default)]
    version: String,
}

impl<'de> Deserialize<'de> for UnitSpec {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let wire = UnitSpecWire::deserialize(deserializer)?;
        let kind = wire.kind.unwrap_or_else(|| {
            if wire.exec.trim().is_empty() {
                UnitKind::Embedded
            } else {
                UnitKind::External
            }
        });
        let display_name = if wire.display_name.is_empty() {
            wire.id.clone()
        } else {
            wire.display_name
        };
        let working_directory = wire.working_directory.filter(|dir| !dir.trim().is_empty());
        Ok(Self {
            id: wire.id,
            tool_id: wire.tool_id,
            display_name,
            kind,
            exec: wire.exec,
            arguments: wire.arguments,
            working_directory,
            environment: wire.environment,
            autostart: wire.autostart,
            enabled: wire.enabled,
            restart_policy: wire.restart_policy,
            readiness: wire.readiness,
            stop_timeout: wire.stop_timeout,
            data_roots: wire.data_roots,
            depends_on: wire.depends_on,
            instance_token: wire.instance_token,
            version: wire.version,
        })
    }
}

impl UnitSpec {
    /// Creates an in-process embedded task unit specification (`pid` is always `0`).
    pub fn embedded(
        id: impl Into<String>,
        tool_id: impl Into<String>,
        display_name: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            tool_id: tool_id.into(),
            display_name: display_name.into(),
            kind: UnitKind::Embedded,
            exec: String::new(),
            arguments: Vec::new(),
            working_directory: None,
            environment: BTreeMap::new(),
            autostart: false,
            enabled: true,
            restart_policy: RestartPolicy::default(),
            readiness: ReadinessProbe::none(),
            stop_timeout: DEFAULT_STOP_TIMEOUT,
            data_roots: Vec::new(),
            depends_on: Vec::new(),
            instance_token: String::new(),
            version: String::new(),
        }
    }

    /// Creates an external worker executable unit specification.
    pub fn external(
        id: impl Into<String>,
        tool_id: impl Into<String>,
        display_name: impl Into<String>,
        exec: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            tool_id: tool_id.into(),
            display_name: display_name.into(),
            kind: UnitKind::External,
            exec: exec.into(),
            arguments: Vec::new(),
            working_directory: None,
            environment: BTreeMap::new(),
            autostart: false,
            enabled: true,
            restart_policy: RestartPolicy::default(),
            readiness: ReadinessProbe::none(),
            stop_timeout: DEFAULT_STOP_TIMEOUT,
            data_roots: Vec::new(),
            depends_on: Vec::new(),
            instance_token: String::new(),
            version: String::new(),
        }
    }

    pub fn with_arguments<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.arguments = args.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_working_directory(mut self, dir: impl Into<String>) -> Self {
        self.working_directory = Some(dir.into());
        self
    }

    pub fn with_env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.environment.insert(key.into(), value.into());
        self
    }

    pub fn with_autostart(mut self, autostart: bool) -> Self {
        self.autostart = autostart;
        self
    }

    pub fn with_enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }

    pub fn with_restart_policy(mut self, policy: RestartPolicy) -> Self {
        self.restart_policy = policy;
        self
    }

    pub fn with_readiness(mut self, probe: ReadinessProbe) -> Self {
        self.readiness = probe;
        self
    }

    pub fn with_stop_timeout(mut self, timeout: Duration) -> Self {
        self.stop_timeout = timeout;
        self
    }

    pub fn with_data_roots<I, S>(mut self, roots: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.data_roots = roots.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_depends_on<I, S>(mut self, deps: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.depends_on = deps.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_instance_token(mut self, token: impl Into<String>) -> Self {
        self.instance_token = token.into();
        self
    }

    pub fn with_version(mut self, version: impl Into<String>) -> Self {
        self.version = version.into();
        self
    }

    /// Returns the effective graceful stop timeout, defaulting to [`DEFAULT_STOP_TIMEOUT`].
    pub fn effective_stop_timeout(&self) -> Duration {
        if self.stop_timeout.is_zero() {
            DEFAULT_STOP_TIMEOUT
        } else {
            self.stop_timeout
        }
    }

    /// Returns `true` when two specs are semantically equal (matching legacy `ManifestEquals`,
    /// with case-insensitive unit/tool/dependency IDs and Windows path comparison).
    pub fn equivalent(&self, other: &Self) -> bool {
        self.id.eq_ignore_ascii_case(&other.id)
            && self.tool_id.eq_ignore_ascii_case(&other.tool_id)
            && self.display_name == other.display_name
            && self.kind == other.kind
            && path_eq(&self.exec, &other.exec)
            && self.arguments == other.arguments
            && opt_path_eq(&self.working_directory, &other.working_directory)
            && env_eq(&self.environment, &other.environment)
            && self.autostart == other.autostart
            && self.enabled == other.enabled
            && self.restart_policy == other.restart_policy
            && self.readiness == other.readiness
            && self.stop_timeout == other.stop_timeout
            && self.data_roots.len() == other.data_roots.len()
            && self
                .data_roots
                .iter()
                .zip(&other.data_roots)
                .all(|(a, b)| path_eq(a, b))
            && self.depends_on.len() == other.depends_on.len()
            && self
                .depends_on
                .iter()
                .zip(&other.depends_on)
                .all(|(a, b)| a.eq_ignore_ascii_case(b))
            && self.instance_token == other.instance_token
            && self.version == other.version
    }
}

/// Point-in-time view of a unit's runtime state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    pub unit_id: String,
    pub tool_id: String,
    pub display_name: String,
    pub kind: UnitKind,
    pub state: UnitState,
    /// OS process ID for running external units; always `0` for embedded units or inactive units.
    pub pid: u32,
    /// Monotonically increasing launch generation for this unit (incremented on every start/restart).
    pub generation: u64,
    pub started_at: Option<String>,
    pub uptime_ms: Option<u64>,
    pub version: String,
    pub autostart: bool,
    pub enabled: bool,
    pub restart_policy: RestartPolicy,
    pub restart_count: u32,
    pub last_error: Option<String>,
    pub readiness: ReadinessStatus,
    pub exit_code: Option<i32>,
    pub event_seq: u64,
}

impl Snapshot {
    /// Returns the unit uptime as a [`Duration`] when running.
    pub fn uptime(&self) -> Option<Duration> {
        self.uptime_ms.map(Duration::from_millis)
    }
}

/// Event kind emitted by [`Supervisor`] onto its bounded event bus.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EventKind {
    StateChange,
    Restart,
    Exit,
    Readiness,
    ConfigReload,
    Other(String),
}

impl EventKind {
    pub fn as_str(&self) -> &str {
        match self {
            Self::StateChange => "state-change",
            Self::Restart => "restart",
            Self::Exit => "exit",
            Self::Readiness => "readiness",
            Self::ConfigReload => "config-reload",
            Self::Other(s) => s.as_str(),
        }
    }
}

/// Monotonically sequenced lifecycle event (mirrors `mypowertools.servicemanager.v1.UnitEvent`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UnitEvent {
    pub seq: u64,
    pub unit_id: String,
    pub tool_id: String,
    #[serde(rename = "type")]
    pub event_type: EventKind,
    pub time: String,
    pub payload: Value,
}

/// Result of a cursor-based event replay query.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EventsPage {
    pub events: Vec<UnitEvent>,
    pub current_seq: u64,
    /// Number of events after the requested cursor that had already been evicted from the bounded buffer.
    pub dropped: u64,
}

/// Severity level for a captured log entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogLevel {
    Debug,
    Info,
    Warn,
    Error,
}

impl LogLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Debug => "debug",
            Self::Info => "info",
            Self::Warn => "warn",
            Self::Error => "error",
        }
    }
}

/// Source stream for a captured log entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogStream {
    Stdout,
    Stderr,
    Embedded,
    Supervisor,
}

impl LogStream {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stdout => "stdout",
            Self::Stderr => "stderr",
            Self::Embedded => "embedded",
            Self::Supervisor => "supervisor",
        }
    }
}

/// Bounded log record captured for a single unit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LogEntry {
    pub seq: u64,
    pub time: String,
    pub level: LogLevel,
    pub category: String,
    pub message: String,
    pub stream: LogStream,
    /// True when the source line exceeded the bounded line-length cap and was truncated.
    #[serde(default)]
    pub truncated: bool,
}

/// Result of a cursor-based log replay query.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LogsPage {
    pub entries: Vec<LogEntry>,
    pub current_seq: u64,
    /// Number of log entries after the requested cursor that had already been evicted.
    pub dropped: u64,
}

/// Persisted per-unit runtime state compatible with legacy `UnitRuntimeState.cs` JSON files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct UnitRuntimeState {
    pub unit_id: String,
    pub pid: u32,
    #[serde(default)]
    pub instance_token: String,
    pub started_at: String,
    #[serde(default)]
    pub restart_count: u32,
    #[serde(default)]
    pub process_start_time_iso: String,
    #[serde(default)]
    pub generation: u64,
    #[serde(default)]
    pub kind: Option<UnitKind>,
}

/// Configuration controlling supervisor persistence, capacities, and shutdown policy.
#[derive(Debug, Clone)]
pub struct SupervisorConfig {
    /// Directory containing `units/<id>.json` manifests (optional).
    pub deploy_root: Option<PathBuf>,
    /// Directory containing shipped `<unitId>/unit-manifest.json` templates (optional).
    pub payload_root: Option<PathBuf>,
    /// Directory containing `units/<id>.json` runtime state and `modules.enabled.json` (optional).
    pub state_root: Option<PathBuf>,
    /// Data root stamped into synced payload manifests as `MPT_DATA_ROOT` (optional).
    pub data_root: Option<PathBuf>,
    /// Install root stamped into synced payload manifests as `MPT_INSTALL_ROOT` (optional).
    pub install_root: Option<PathBuf>,
    /// Modules root used to resolve `ownerModuleId` for `modules.enabled.json` (optional).
    pub modules_root: Option<PathBuf>,
    /// Maximum log entries retained per unit.
    pub log_capacity: usize,
    /// Maximum bytes retained per log line.
    pub max_log_line_bytes: usize,
    /// Maximum lifecycle events retained in the supervisor event bus.
    pub event_capacity: usize,
    /// When `false` (default, matching the ServiceManager proto contract), [`crate::Supervisor::shutdown`]
    /// stops embedded units and detaches external workers so a replacement supervisor can re-adopt them.
    /// When `true`, `shutdown()` also stops running external workers.
    pub shutdown_stops_external: bool,
    /// Wait for the initial readiness probe before `start()` returns (default `true`).
    /// When `false`, `start()` returns as soon as the unit launches in `Activating` while
    /// readiness probing runs asynchronously in the background.
    pub wait_for_readiness_on_start: bool,
}

impl Default for SupervisorConfig {
    fn default() -> Self {
        Self {
            deploy_root: None,
            payload_root: None,
            state_root: None,
            data_root: None,
            install_root: None,
            modules_root: None,
            log_capacity: DEFAULT_LOG_CAPACITY,
            max_log_line_bytes: DEFAULT_MAX_LOG_LINE_BYTES,
            event_capacity: DEFAULT_EVENT_CAPACITY,
            shutdown_stops_external: false,
            wait_for_readiness_on_start: true,
        }
    }
}

/// Errors returned by [`crate::Supervisor`] and persistence helpers.
#[derive(Debug)]
pub enum SupervisorError {
    UnitNotFound {
        unit_id: String,
    },
    ScopeDenied {
        unit_id: String,
        owner_tool_id: String,
        caller_tool_id: String,
    },
    InvalidUnitId {
        unit_id: String,
        reason: String,
    },
    UnitIdMismatch {
        expected: String,
        actual: String,
    },
    ShuttingDown,
    MissingFactory {
        unit_id: String,
    },
    InvalidSpec {
        unit_id: String,
        reason: String,
    },
    Io {
        context: String,
        source: std::io::Error,
    },
    Json {
        context: String,
        source: serde_json::Error,
    },
}

impl fmt::Display for SupervisorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnitNotFound { unit_id } => {
                write!(f, "service unit '{unit_id}' is not registered")
            }
            Self::ScopeDenied {
                unit_id,
                owner_tool_id,
                caller_tool_id,
            } => write!(
                f,
                "scope denied: unit '{unit_id}' belongs to tool '{owner_tool_id}', caller is '{caller_tool_id}'"
            ),
            Self::InvalidUnitId { unit_id, reason } => {
                write!(f, "invalid unit id '{unit_id}': {reason}")
            }
            Self::UnitIdMismatch { expected, actual } => {
                write!(
                    f,
                    "manifest '{actual}' cannot replace supervisor unit '{expected}'"
                )
            }
            Self::ShuttingDown => f.write_str("supervisor is shutting down"),
            Self::MissingFactory { unit_id } => {
                write!(f, "embedded unit '{unit_id}' has no registered factory")
            }
            Self::InvalidSpec { unit_id, reason } => {
                write!(f, "invalid unit spec '{unit_id}': {reason}")
            }
            Self::Io { context, source } => write!(f, "{context}: {source}"),
            Self::Json { context, source } => write!(f, "{context}: {source}"),
        }
    }
}

impl std::error::Error for SupervisorError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Json { source, .. } => Some(source),
            _ => None,
        }
    }
}

fn default_true() -> bool {
    true
}

fn default_max_restarts() -> u32 {
    DEFAULT_MAX_RESTARTS
}

fn default_restart_backoff() -> Duration {
    DEFAULT_RESTART_BACKOFF
}

fn default_stop_timeout() -> Duration {
    DEFAULT_STOP_TIMEOUT
}

pub(crate) fn path_eq(left: &str, right: &str) -> bool {
    if cfg!(windows) {
        left.eq_ignore_ascii_case(right)
    } else {
        left == right
    }
}

fn opt_path_eq(left: &Option<String>, right: &Option<String>) -> bool {
    match (left, right) {
        (None, None) => true,
        (Some(a), Some(b)) => path_eq(a, b),
        (None, Some(b)) => b.is_empty(),
        (Some(a), None) => a.is_empty(),
    }
}

fn env_eq(left: &BTreeMap<String, String>, right: &BTreeMap<String, String>) -> bool {
    if left.len() != right.len() {
        return false;
    }
    if cfg!(windows) {
        left.iter().all(|(k, v)| {
            right
                .iter()
                .find(|(rk, _)| rk.eq_ignore_ascii_case(k))
                .is_some_and(|(_, rv)| rv == v)
        })
    } else {
        left == right
    }
}

mod duration_ms {
    use std::time::Duration;

    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(duration: &Duration, serializer: S) -> Result<S::Ok, S::Error> {
        let millis = u64::try_from(duration.as_millis()).unwrap_or(u64::MAX);
        serializer.serialize_u64(millis)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Duration, D::Error> {
        let millis = i64::deserialize(deserializer)?;
        Ok(Duration::from_millis(millis.max(0) as u64))
    }
}

mod opt_duration_ms {
    use std::time::Duration;

    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(
        duration: &Option<Duration>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match duration {
            Some(d) => {
                let millis = u64::try_from(d.as_millis()).unwrap_or(u64::MAX);
                serializer.serialize_some(&millis)
            }
            None => serializer.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<Duration>, D::Error> {
        let millis = Option::<i64>::deserialize(deserializer)?;
        Ok(millis.map(|m| Duration::from_millis(m.max(0) as u64)))
    }
}
