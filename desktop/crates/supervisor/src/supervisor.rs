use std::collections::BTreeMap;
use std::future::Future;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::json;
use tokio::sync::{Mutex as AsyncMutex, oneshot, watch};
use tokio::task::{AbortHandle, JoinHandle};
use tokio_util::sync::CancellationToken;

use crate::events::{EventBus, EventSubscription};
use crate::logs::{LogStore, LogSubscription, capture_stream};
use crate::process::{
    find_matching_pids, force_kill_tree, process_alive, process_identity_matches,
    query_process_start_time, request_graceful_stop, spawn_external, wait_pid_exit,
};
use crate::readiness::wait_for_readiness;
use crate::store::{
    ActivationPolicy, StateStore, UnitCatalog, order_by_dependencies, validate_unit_id,
};
use crate::time::now_rfc3339;
use crate::types::{
    EventKind, EventsPage, LogEntry, LogLevel, LogStream, LogsPage, ReadinessKind, ReadinessProbe,
    ReadinessStatus, RestartPolicy, Snapshot, SupervisorConfig, SupervisorError, UnitFactory, UnitFuture,
    UnitKind, UnitRuntimeState, UnitSpec, UnitState,
};

const FORCE_KILL_WAIT_TIMEOUT: Duration = Duration::from_secs(5);
const ABORT_JOIN_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy)]
enum ExternalControl {
    Run,
    Stop { timeout: Duration },
    Detach,
}

#[derive(Debug)]
struct ExitInfo {
    exit_code: Option<i32>,
    panicked: bool,
    reason: String,
    error_detail: Option<String>,
}

struct UnitInner {
    spec: UnitSpec,
    state: UnitState,
    pid: u32,
    generation: u64,
    started_at_iso: Option<String>,
    started_instant: Option<Instant>,
    restart_count: u32,
    last_error: Option<String>,
    exit_code: Option<i32>,
    readiness: ReadinessStatus,
    stopping: bool,
    removed: bool,
    has_live_runner: bool,
    restart_generation: u64,
    run_cancel: Option<CancellationToken>,
    readiness_cancel: Option<CancellationToken>,
    restart_cancel: Option<CancellationToken>,
    embedded_task: Option<JoinHandle<()>>,
    embedded_abort: Option<AbortHandle>,
    external_monitor: Option<JoinHandle<()>>,
    external_ctrl: Option<watch::Sender<ExternalControl>>,
    external_exit_code: Option<i32>,
    log_tasks: Vec<JoinHandle<()>>,
    readiness_task: Option<JoinHandle<()>>,
}

impl UnitInner {
    fn new(spec: UnitSpec) -> Self {
        Self {
            spec,
            state: UnitState::Inactive,
            pid: 0,
            generation: 0,
            started_at_iso: None,
            started_instant: None,
            restart_count: 0,
            last_error: None,
            exit_code: None,
            readiness: ReadinessStatus::inactive(),
            stopping: false,
            removed: false,
            has_live_runner: false,
            restart_generation: 0,
            run_cancel: None,
            readiness_cancel: None,
            restart_cancel: None,
            embedded_task: None,
            embedded_abort: None,
            external_monitor: None,
            external_ctrl: None,
            external_exit_code: None,
            log_tasks: Vec::new(),
            readiness_task: None,
        }
    }

    fn snapshot(&self, event_seq: u64) -> Snapshot {
        let uptime_ms = if self.has_live_runner || self.state.is_live() {
            self.started_instant
                .map(|inst| u64::try_from(inst.elapsed().as_millis()).unwrap_or(u64::MAX))
        } else {
            None
        };
        let pid = match self.spec.kind {
            UnitKind::Embedded => 0,
            UnitKind::External => {
                if self.has_live_runner {
                    self.pid
                } else {
                    0
                }
            }
        };
        Snapshot {
            unit_id: self.spec.id.clone(),
            tool_id: self.spec.tool_id.clone(),
            display_name: self.spec.display_name.clone(),
            kind: self.spec.kind,
            state: self.state,
            pid,
            generation: self.generation,
            started_at: self.started_at_iso.clone(),
            uptime_ms,
            version: self.spec.version.clone(),
            autostart: self.spec.autostart,
            enabled: self.spec.enabled,
            restart_policy: self.spec.restart_policy.clone(),
            restart_count: self.restart_count,
            last_error: self.last_error.clone(),
            readiness: self.readiness.clone(),
            exit_code: self.exit_code,
            event_seq,
        }
    }

    fn cancel_scheduled_restart(&mut self) -> bool {
        self.restart_generation = self.restart_generation.wrapping_add(1);
        if let Some(tok) = self.restart_cancel.take() {
            tok.cancel();
            true
        } else {
            false
        }
    }

    fn cancel_readiness(&mut self) {
        if let Some(tok) = self.readiness_cancel.take() {
            tok.cancel();
        }
    }
}

struct UnitSlot {
    /// Serializes lifecycle operations strictly for this unit (never blocks other units).
    lifecycle: AsyncMutex<()>,
    /// Short-lived lock protecting runtime state fields; never held across `.await`.
    inner: Mutex<UnitInner>,
    /// Independent bounded ring buffer of logs for this unit.
    logs: LogStore,
    /// Used by `refresh_readiness_if_degraded` for nonblocking `try_lock`.
    readiness_refresh_gate: AsyncMutex<()>,
}

impl UnitSlot {
    fn new(spec: UnitSpec, log_capacity: usize, max_log_line_bytes: usize) -> Self {
        Self {
            lifecycle: AsyncMutex::new(()),
            inner: Mutex::new(UnitInner::new(spec)),
            logs: LogStore::new(log_capacity, max_log_line_bytes),
            readiness_refresh_gate: AsyncMutex::new(()),
        }
    }

    fn lock_inner(&self) -> std::sync::MutexGuard<'_, UnitInner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }
}

struct SupervisorInner {
    config: SupervisorConfig,
    factory: Option<UnitFactory>,
    events: EventBus,
    catalog: Option<UnitCatalog>,
    state_store: Option<StateStore>,
    activation_policy: Option<ActivationPolicy>,
    units: Mutex<BTreeMap<String, Arc<UnitSlot>>>,
    reload_gate: AsyncMutex<()>,
    shutdown_cancel: CancellationToken,
    shutting_down: AtomicBool,
}

impl SupervisorInner {
    fn slot(&self, unit_id: &str) -> Result<Arc<UnitSlot>, SupervisorError> {
        let key = unit_id.to_ascii_lowercase();
        self.units
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
            .cloned()
            .ok_or_else(|| SupervisorError::UnitNotFound {
                unit_id: unit_id.to_owned(),
            })
    }

    fn all_slots(&self) -> Vec<Arc<UnitSlot>> {
        self.units
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect()
    }

    fn ensure_scope(slot: &UnitSlot, caller_tool_id: Option<&str>) -> Result<(), SupervisorError> {
        let Some(caller) = caller_tool_id.filter(|s| !s.is_empty()) else {
            return Ok(());
        };
        let (unit_id, owner_tool_id) = {
            let inner = slot.lock_inner();
            (inner.spec.id.clone(), inner.spec.tool_id.clone())
        };
        if owner_tool_id.eq_ignore_ascii_case(caller) {
            Ok(())
        } else {
            Err(SupervisorError::ScopeDenied {
                unit_id,
                owner_tool_id,
                caller_tool_id: caller.to_owned(),
            })
        }
    }

    fn activation_allowed(&self, spec: &UnitSpec) -> (bool, Option<String>) {
        if !spec.enabled {
            return (false, Some(format!("unit '{}' is disabled", spec.id)));
        }
        if let Some(policy) = &self.activation_policy
            && !spec.tool_id.is_empty()
            && !policy.allows(&spec.tool_id)
        {
            return (
                false,
                Some(format!(
                    "enable the component for {} before starting this service",
                    spec.tool_id
                )),
            );
        }
        (true, None)
    }

    fn transition(&self, slot: &UnitSlot, next: UnitState, reason: impl Into<String>) {
        let reason = reason.into();
        let (unit_id, tool_id, pid, generation) = {
            let mut inner = slot.lock_inner();
            inner.state = next;
            let pid = if matches!(inner.spec.kind, UnitKind::Embedded) || !inner.has_live_runner {
                0
            } else {
                inner.pid
            };
            (
                inner.spec.id.clone(),
                inner.spec.tool_id.clone(),
                pid,
                inner.generation,
            )
        };
        self.events.publish(
            unit_id,
            tool_id,
            EventKind::StateChange,
            json!({
                "state": next.as_str(),
                "reason": reason,
                "pid": pid,
                "generation": generation,
            }),
        );
    }

    fn persist_runtime(&self, slot: &UnitSlot) {
        let Some(store) = &self.state_store else {
            return;
        };
        let state = {
            let inner = slot.lock_inner();
            if !inner.has_live_runner {
                return;
            }
            let pid = match inner.spec.kind {
                UnitKind::Embedded => 0,
                UnitKind::External => inner.pid,
            };
            let started_at = inner.started_at_iso.clone().unwrap_or_else(now_rfc3339);
            let process_start_time_iso = if matches!(inner.spec.kind, UnitKind::External) && pid > 0
            {
                query_process_start_time(pid).unwrap_or_else(|| started_at.clone())
            } else {
                String::new()
            };
            UnitRuntimeState {
                unit_id: inner.spec.id.clone(),
                pid,
                instance_token: inner.spec.instance_token.clone(),
                started_at,
                restart_count: inner.restart_count,
                process_start_time_iso,
                generation: inner.generation,
                kind: Some(inner.spec.kind),
            }
        };
        if let Err(err) = store.save(&state) {
            let unit_id = state.unit_id.clone();
            slot.logs.append(
                LogLevel::Warn,
                unit_id,
                &format!("failed to persist runtime state: {err}"),
                LogStream::Supervisor,
            );
        }
    }

    fn clear_runtime(&self, unit_id: &str) {
        if let Some(store) = &self.state_store {
            store.delete(unit_id);
        }
    }
}

/// Unified Tokio service supervisor for embedded async tasks and external worker processes.
///
/// Guarantees:
/// - **Idempotent lifecycle**: Repeated or concurrent `start()` calls yield a single running
///   instance; repeated `stop()` calls succeed cleanly without restarting.
/// - **Unit isolation**: Stopping, restarting, crashing, or panicking in one unit never affects
///   any other unit.
/// - **Embedded identity**: Embedded units always report `pid == 0` and increment `generation`
///   on every launch/restart.
/// - **Crash & panic containment**: Both synchronous panics in the factory closure and async
///   panics while polling a unit future are caught, logged, and governed by [`RestartPolicy`].
/// - **Nonblocking observability**: Snapshots, lists, and log tails never hold lifecycle locks
///   or wait on readiness probes.
/// - **Bounded replay**: Logs and lifecycle events live in fixed-capacity ring buffers with
///   monotonic sequence cursors and explicit lag/drop notifications.
///
/// See the crate-level documentation for an end-to-end integration example.
#[derive(Clone)]
pub struct Supervisor {
    inner: Arc<SupervisorInner>,
}

impl Supervisor {
    /// Creates a supervisor with default configuration and an embedded-unit factory closure or fn.
    ///
    /// The factory receives `(unit_id, cancel_token)` and returns a future resolving to
    /// `anyhow::Result<()>`. Each launch or restart invokes the factory again with a fresh token.
    pub fn new<F, Fut>(specs: impl IntoIterator<Item = UnitSpec>, factory: F) -> Self
    where
        F: Fn(String, CancellationToken) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = anyhow::Result<()>> + Send + 'static,
    {
        let factory_arc = wrap_factory(factory);
        Self::build_unchecked(SupervisorConfig::default(), specs, Some(factory_arc))
    }

    /// Creates a supervisor configured for external worker executables only (no embedded factory).
    pub fn external_only(specs: impl IntoIterator<Item = UnitSpec>) -> Self {
        Self::build_unchecked(SupervisorConfig::default(), specs, None)
    }

    /// Creates a supervisor with explicit [`SupervisorConfig`] (persistence, capacities,
    /// activation policy, shutdown behavior) and validates all provided unit specs.
    pub fn with_config<F, Fut>(
        config: SupervisorConfig,
        specs: impl IntoIterator<Item = UnitSpec>,
        factory: F,
    ) -> Result<Self, SupervisorError>
    where
        F: Fn(String, CancellationToken) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = anyhow::Result<()>> + Send + 'static,
    {
        Self::build_checked(config, specs, Some(wrap_factory(factory)))
    }

    /// Creates an external-only supervisor with explicit [`SupervisorConfig`].
    pub fn external_with_config(
        config: SupervisorConfig,
        specs: impl IntoIterator<Item = UnitSpec>,
    ) -> Result<Self, SupervisorError> {
        Self::build_checked(config, specs, None)
    }

    /// Creates a supervisor whose initial unit specs are loaded from `<deploy_root>/units/*.json`.
    pub fn from_catalog<F, Fut>(
        config: SupervisorConfig,
        factory: F,
    ) -> Result<Self, SupervisorError>
    where
        F: Fn(String, CancellationToken) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = anyhow::Result<()>> + Send + 'static,
    {
        let sup = Self::build_checked(config, std::iter::empty(), Some(wrap_factory(factory)))?;
        if let Some(catalog) = &sup.inner.catalog {
            catalog.reload();
            let specs = catalog.manifests();
            let mut map = sup.inner.units.lock().unwrap_or_else(|e| e.into_inner());
            for spec in specs {
                let slot = Arc::new(UnitSlot::new(
                    spec.clone(),
                    sup.inner.config.log_capacity,
                    sup.inner.config.max_log_line_bytes,
                ));
                map.insert(spec.id.to_ascii_lowercase(), slot);
            }
        }
        Ok(sup)
    }

    fn build_unchecked(
        config: SupervisorConfig,
        specs: impl IntoIterator<Item = UnitSpec>,
        factory: Option<UnitFactory>,
    ) -> Self {
        let mut units = BTreeMap::new();
        for spec in specs {
            let slot = Arc::new(UnitSlot::new(
                spec.clone(),
                config.log_capacity,
                config.max_log_line_bytes,
            ));
            units.insert(spec.id.to_ascii_lowercase(), slot);
        }
        let events = EventBus::new(config.event_capacity);
        Self {
            inner: Arc::new(SupervisorInner {
                config,
                factory,
                events,
                catalog: None,
                state_store: None,
                activation_policy: None,
                units: Mutex::new(units),
                reload_gate: AsyncMutex::new(()),
                shutdown_cancel: CancellationToken::new(),
                shutting_down: AtomicBool::new(false),
            }),
        }
    }

    fn build_checked(
        config: SupervisorConfig,
        specs: impl IntoIterator<Item = UnitSpec>,
        factory: Option<UnitFactory>,
    ) -> Result<Self, SupervisorError> {
        let mut units = BTreeMap::new();
        for spec in specs {
            validate_unit_id(&spec.id)?;
            if matches!(spec.kind, UnitKind::External) && spec.exec.trim().is_empty() {
                return Err(SupervisorError::InvalidSpec {
                    unit_id: spec.id,
                    reason: "external unit requires a non-empty exec path".to_owned(),
                });
            }
            if matches!(spec.kind, UnitKind::Embedded) && factory.is_none() {
                return Err(SupervisorError::MissingFactory { unit_id: spec.id });
            }
            let slot = Arc::new(UnitSlot::new(
                spec.clone(),
                config.log_capacity,
                config.max_log_line_bytes,
            ));
            units.insert(spec.id.to_ascii_lowercase(), slot);
        }

        let catalog = config.deploy_root.as_ref().map(|deploy_root| {
            UnitCatalog::new(
                deploy_root.clone(),
                config.payload_root.clone(),
                config.data_root.clone(),
                config.install_root.clone(),
            )
        });
        let state_store = match &config.state_root {
            Some(root) => Some(StateStore::new(root)?),
            None => None,
        };
        let activation_policy = match (&config.modules_root, &config.state_root) {
            (Some(modules_root), Some(state_root)) => {
                Some(ActivationPolicy::new(modules_root.clone(), state_root))
            }
            _ => None,
        };
        let events = EventBus::new(config.event_capacity);

        Ok(Self {
            inner: Arc::new(SupervisorInner {
                config,
                factory,
                events,
                catalog,
                state_store,
                activation_policy,
                units: Mutex::new(units),
                reload_gate: AsyncMutex::new(()),
                shutdown_cancel: CancellationToken::new(),
                shutting_down: AtomicBool::new(false),
            }),
        })
    }

    /// Returns a scoped client restricted strictly to units owned by `tool_id`.
    pub fn scoped(&self, tool_id: impl Into<String>) -> ScopedSupervisor {
        ScopedSupervisor {
            supervisor: self.clone(),
            tool_id: tool_id.into(),
        }
    }

    /// Returns the most recently emitted global event sequence number.
    pub fn current_event_seq(&self) -> u64 {
        self.inner.events.current_seq()
    }

    /// Registers a new unit dynamically (or fails if shutting down or spec invalid).
    /// If a unit with the same id already exists, delegates to [`Self::apply_spec`].
    pub async fn register(&self, spec: UnitSpec) -> Result<Snapshot, SupervisorError> {
        self.ensure_not_shutting_down()?;
        validate_unit_id(&spec.id)?;
        if matches!(spec.kind, UnitKind::External) && spec.exec.trim().is_empty() {
            return Err(SupervisorError::InvalidSpec {
                unit_id: spec.id,
                reason: "external unit requires a non-empty exec path".to_owned(),
            });
        }
        if matches!(spec.kind, UnitKind::Embedded) && self.inner.factory.is_none() {
            return Err(SupervisorError::MissingFactory { unit_id: spec.id });
        }
        if matches!(spec.kind, UnitKind::Embedded) && self.inner.factory.is_none() {
            return Err(SupervisorError::MissingFactory { unit_id: spec.id });
        }
        let existing = {
            let mut map = self.inner.units.lock().unwrap_or_else(|e| e.into_inner());
            let key = spec.id.to_ascii_lowercase();
            if let Some(slot) = map.get(&key) {
                Some(slot.clone())
            } else {
                let slot = Arc::new(UnitSlot::new(
                    spec.clone(),
                    self.inner.config.log_capacity,
                    self.inner.config.max_log_line_bytes,
                ));
                map.insert(key, slot);
                None
            }
        };
        if let Some(slot) = existing {
            return self.apply_spec_slot(&slot, spec).await;
        }
        if let Some(catalog) = &self.inner.catalog {
            catalog.save_spec(&spec)?;
        }
        self.snapshot(&spec.id)
    }

    /// Removes a unit, stopping it cleanly first.
    pub async fn remove(&self, unit_id: &str) -> Result<(), SupervisorError> {
        let removed = self
            .inner
            .units
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&unit_id.to_ascii_lowercase())
            .ok_or_else(|| SupervisorError::UnitNotFound {
                unit_id: unit_id.to_owned(),
            })?;
        {
            let mut inner = removed.lock_inner();
            inner.removed = true;
            inner.cancel_scheduled_restart();
            inner.cancel_readiness();
        }
        let _gate = removed.lifecycle.lock().await;
        self.stop_core(&removed).await;
        removed.logs.close();
        Ok(())
    }

    /// Replaces a unit's definition under its lifecycle lock. If running, stops with the old
    /// spec and relaunches with the new spec.
    pub async fn apply_spec(&self, spec: UnitSpec) -> Result<Snapshot, SupervisorError> {
        self.ensure_not_shutting_down()?;
        let slot = self.inner.slot(&spec.id)?;
        self.apply_spec_slot(&slot, spec).await
    }

    async fn apply_spec_slot(
        &self,
        slot: &Arc<UnitSlot>,
        spec: UnitSpec,
    ) -> Result<Snapshot, SupervisorError> {
        validate_unit_id(&spec.id)?;
        if matches!(spec.kind, UnitKind::External) && spec.exec.trim().is_empty() {
            return Err(SupervisorError::InvalidSpec {
                unit_id: spec.id,
                reason: "external unit requires a non-empty exec path".to_owned(),
            });
        }
        if matches!(spec.kind, UnitKind::Embedded) && self.inner.factory.is_none() {
            return Err(SupervisorError::MissingFactory { unit_id: spec.id });
        }
        {
            let inner = slot.lock_inner();
            if !inner.spec.id.eq_ignore_ascii_case(&spec.id) {
                return Err(SupervisorError::UnitIdMismatch {
                    expected: inner.spec.id.clone(),
                    actual: spec.id,
                });
            }
        }
        {
            let mut inner = slot.lock_inner();
            inner.cancel_scheduled_restart();
            inner.cancel_readiness();
        }
        let gate = slot.lifecycle.lock().await;
        let was_running = {
            let inner = slot.lock_inner();
            inner.has_live_runner || inner.state.is_live()
        };
        if was_running {
            self.stop_core(slot).await;
        }
        {
            let mut inner = slot.lock_inner();
            inner.spec = spec.clone();
            inner.restart_count = 0;
            inner.last_error = None;
            inner.exit_code = None;
            inner.readiness = ReadinessStatus::inactive();
        }
        if let Some(catalog) = &self.inner.catalog {
            catalog.save_spec(&spec)?;
        }
        self.inner
            .transition(slot, UnitState::Inactive, "manifest updated");
        drop(gate);

        if was_running {
            self.start_slot(slot, true).await
        } else {
            Ok(slot.lock_inner().snapshot(self.inner.events.current_seq()))
        }
    }

    /// Starts a unit by id (idempotent: an already-live unit keeps its pid/generation).
    pub async fn start(&self, unit_id: &str) -> Result<Snapshot, SupervisorError> {
        self.start_scoped(unit_id, None).await
    }

    /// Starts a unit with optional tool scope enforcement (`None` / `""` means admin).
    pub async fn start_scoped(
        &self,
        unit_id: &str,
        caller_tool_id: Option<&str>,
    ) -> Result<Snapshot, SupervisorError> {
        self.ensure_not_shutting_down()?;
        let slot = self.inner.slot(unit_id)?;
        SupervisorInner::ensure_scope(&slot, caller_tool_id)?;
        {
            let mut inner = slot.lock_inner();
            inner.cancel_scheduled_restart();
        }
        self.start_slot(&slot, true).await
    }

    /// Stops a unit by id (idempotent; cancels pending crash restarts; never affects other units).
    pub async fn stop(&self, unit_id: &str) -> Result<Snapshot, SupervisorError> {
        self.stop_scoped(unit_id, None).await
    }

    /// Stops a unit with optional tool scope enforcement.
    pub async fn stop_scoped(
        &self,
        unit_id: &str,
        caller_tool_id: Option<&str>,
    ) -> Result<Snapshot, SupervisorError> {
        let slot = self.inner.slot(unit_id)?;
        SupervisorInner::ensure_scope(&slot, caller_tool_id)?;
        // Cancel pending restart and in-flight readiness immediately before acquiring lifecycle gate.
        let cancelled_restart = {
            let mut inner = slot.lock_inner();
            let cancelled = inner.cancel_scheduled_restart();
            inner.cancel_readiness();
            cancelled
        };
        let _gate = slot.lifecycle.lock().await;
        let snap = self.stop_core_with_flag(&slot, cancelled_restart).await;
        Ok(snap)
    }

    /// Restarts a unit by id (stops then starts, incrementing `generation` and resetting restart budget).
    pub async fn restart(&self, unit_id: &str) -> Result<Snapshot, SupervisorError> {
        self.restart_scoped(unit_id, None).await
    }

    /// Restarts a unit with optional tool scope enforcement.
    pub async fn restart_scoped(
        &self,
        unit_id: &str,
        caller_tool_id: Option<&str>,
    ) -> Result<Snapshot, SupervisorError> {
        self.ensure_not_shutting_down()?;
        let slot = self.inner.slot(unit_id)?;
        SupervisorInner::ensure_scope(&slot, caller_tool_id)?;
        let cancelled_restart = {
            let mut inner = slot.lock_inner();
            let cancelled = inner.cancel_scheduled_restart();
            inner.cancel_readiness();
            cancelled
        };
        let gate = slot.lifecycle.lock().await;
        self.stop_core_with_flag(&slot, cancelled_restart).await;
        drop(gate);
        self.start_slot(&slot, true).await
    }

    /// Enables or disables a unit, persisting the updated config if a catalog is configured.
    /// Disabling a running unit stops it immediately.
    pub async fn set_enabled(
        &self,
        unit_id: &str,
        enabled: bool,
        caller_tool_id: Option<&str>,
    ) -> Result<Snapshot, SupervisorError> {
        let slot = self.inner.slot(unit_id)?;
        SupervisorInner::ensure_scope(&slot, caller_tool_id)?;
        if !enabled {
            let mut inner = slot.lock_inner();
            inner.cancel_scheduled_restart();
            inner.cancel_readiness();
        }
        let _gate = slot.lifecycle.lock().await;
        let updated = {
            let mut inner = slot.lock_inner();
            inner.spec.enabled = enabled;
            inner.spec.clone()
        };
        if let Some(catalog) = &self.inner.catalog {
            catalog.save_spec(&updated)?;
        }
        if !enabled {
            let snap = self.stop_core(&slot).await;
            return Ok(snap);
        }
        Ok(slot.lock_inner().snapshot(self.inner.events.current_seq()))
    }

    /// Applies a live restart policy without restarting unrelated workers or interrupting
    /// work already in progress. If a restart was pending, a pause revokes its generation.
    pub async fn set_restart_policy(
        &self,
        unit_id: &str,
        policy: RestartPolicy,
    ) -> Result<Snapshot, SupervisorError> {
        let slot = self.inner.slot(unit_id)?;
        let _guard = slot.lifecycle.lock().await;
        let interrupted = {
            let mut inner = slot.lock_inner();
            let paused = policy.max_restarts == 0;
            inner.spec.restart_policy = policy;
            paused && inner.cancel_scheduled_restart()
        };
        if interrupted {
            self.inner.transition(&slot, UnitState::Failed, "automatic restart paused");
        }
        Ok(slot.lock_inner().snapshot(self.inner.events.current_seq()))
    }

    /// Updates a unit's `autostart` flag, persisting the config if a catalog is configured.
    pub async fn set_autostart(
        &self,
        unit_id: &str,
        autostart: bool,
        caller_tool_id: Option<&str>,
    ) -> Result<Snapshot, SupervisorError> {
        let slot = self.inner.slot(unit_id)?;
        SupervisorInner::ensure_scope(&slot, caller_tool_id)?;
        let _gate = slot.lifecycle.lock().await;
        let updated = {
            let mut inner = slot.lock_inner();
            inner.spec.autostart = autostart;
            inner.spec.clone()
        };
        if let Some(catalog) = &self.inner.catalog {
            catalog.save_spec(&updated)?;
        }
        Ok(slot.lock_inner().snapshot(self.inner.events.current_seq()))
    }

    /// Reloads manifests from the configured deploy catalog and reconciles unit definitions.
    /// Newly discovered autostart-enabled units are started in dependency order.
    pub async fn reload(&self) -> Result<usize, SupervisorError> {
        self.ensure_not_shutting_down()?;
        let _reload = self.inner.reload_gate.lock().await;
        self.reload_core(false).await
    }

    /// Startup reconciliation: attempts to re-adopt still-running external units from persisted
    /// state, stops any re-adopted unit whose activation is disabled, and autostarts the rest in
    /// dependency order.
    pub async fn reconcile(&self) -> Result<usize, SupervisorError> {
        self.ensure_not_shutting_down()?;
        let _reload = self.inner.reload_gate.lock().await;
        if self.inner.catalog.is_some() {
            self.reload_core(true).await
        } else {
            let specs: Vec<UnitSpec> = self
                .inner
                .all_slots()
                .into_iter()
                .map(|s| s.lock_inner().spec.clone())
                .collect();
            let (ordered, warnings) = order_by_dependencies(&specs);
            for w in warnings {
                self.inner.events.publish(
                    "supervisor",
                    "",
                    EventKind::ConfigReload,
                    json!({ "warning": w }),
                );
            }
            for spec in &ordered {
                if self.inner.shutting_down.load(Ordering::Acquire) {
                    return Err(SupervisorError::ShuttingDown);
                }
                let Ok(slot) = self.inner.slot(&spec.id) else {
                    continue;
                };
                self.reconcile_slot(&slot).await;
            }
            Ok(ordered.len())
        }
    }

    async fn reload_core(&self, reconcile_existing: bool) -> Result<usize, SupervisorError> {
        let Some(catalog) = &self.inner.catalog else {
            return Ok(self.inner.all_slots().len());
        };
        let count = catalog.reload();
        let manifests = catalog.manifests();
        let manifest_keys: BTreeMap<String, UnitSpec> = manifests
            .iter()
            .map(|m| (m.id.to_ascii_lowercase(), m.clone()))
            .collect();

        let removed_slots: Vec<Arc<UnitSlot>> = {
            let mut map = self.inner.units.lock().unwrap_or_else(|e| e.into_inner());
            let keys_to_remove: Vec<String> = map
                .keys()
                .filter(|k| !manifest_keys.contains_key(*k))
                .cloned()
                .collect();
            keys_to_remove
                .into_iter()
                .filter_map(|k| map.remove(&k))
                .collect()
        };

        for removed in removed_slots {
            {
                let mut inner = removed.lock_inner();
                inner.removed = true;
                inner.cancel_scheduled_restart();
                inner.cancel_readiness();
            }
            let _gate = removed.lifecycle.lock().await;
            self.stop_core(&removed).await;
            removed.logs.close();
        }

        let (ordered, warnings) = order_by_dependencies(&manifests);
        for w in warnings {
            self.inner.events.publish(
                "supervisor",
                "",
                EventKind::ConfigReload,
                json!({ "warning": w }),
            );
        }

        let mut to_activate = Vec::new();
        for spec in ordered {
            let existing = self
                .inner
                .units
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&spec.id.to_ascii_lowercase())
                .cloned();
            if let Some(slot) = existing {
                let changed = !slot.lock_inner().spec.equivalent(&spec);
                if changed {
                    let _ = self.apply_spec_slot(&slot, spec).await;
                }
                if reconcile_existing {
                    to_activate.push(slot);
                }
            } else {
                let slot = Arc::new(UnitSlot::new(
                    spec.clone(),
                    self.inner.config.log_capacity,
                    self.inner.config.max_log_line_bytes,
                ));
                self.inner
                    .units
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(spec.id.to_ascii_lowercase(), slot.clone());
                to_activate.push(slot);
            }
        }

        self.inner.events.publish(
            "supervisor",
            "",
            EventKind::ConfigReload,
            json!({ "unitCount": count }),
        );

        for slot in to_activate {
            if self.inner.shutting_down.load(Ordering::Acquire) {
                return Err(SupervisorError::ShuttingDown);
            }
            self.reconcile_slot(&slot).await;
        }
        Ok(count)
    }

    async fn reconcile_slot(&self, slot: &Arc<UnitSlot>) {
        let adopted = self.try_readopt_slot(slot).await;
        let (spec, allowed, _) = {
            let inner = slot.lock_inner();
            let (ok, err) = self.inner.activation_allowed(&inner.spec);
            (inner.spec.clone(), ok, err)
        };
        if !allowed {
            if adopted {
                let _gate = slot.lifecycle.lock().await;
                self.stop_core(slot).await;
            }
            return;
        }
        if !adopted && spec.autostart {
            let _ = self.start_slot(slot, true).await;
        }
    }

    /// Attempts to re-adopt a live external worker matching persisted runtime state or command identity.
    pub async fn try_readopt(&self, unit_id: &str) -> Result<bool, SupervisorError> {
        let slot = self.inner.slot(unit_id)?;
        Ok(self.try_readopt_slot(&slot).await)
    }

    async fn try_readopt_slot(&self, slot: &Arc<UnitSlot>) -> bool {
        let _gate = slot.lifecycle.lock().await;
        let spec = {
            let inner = slot.lock_inner();
            if inner.has_live_runner {
                return true;
            }
            if !matches!(inner.spec.kind, UnitKind::External) {
                return false;
            }
            inner.spec.clone()
        };

        let persisted = self
            .inner
            .state_store
            .as_ref()
            .and_then(|s| s.load(&spec.id));
        let matching = find_matching_pids(&spec);

        if let Some(ref state) = persisted
            && !state.instance_token.trim().is_empty()
            && state.instance_token != spec.instance_token
        {
            retire_duplicates(&matching, None, spec.effective_stop_timeout()).await;
            self.inner.clear_runtime(&spec.id);
            return false;
        }

        let mut candidate: Option<u32> = None;
        if let Some(ref state) = persisted
            && state.pid > 0
            && process_alive(state.pid)
            && process_identity_matches(state.pid, state, &spec)
        {
            candidate = Some(state.pid);
        }
        if candidate.is_none() {
            candidate = matching.iter().copied().find(|&pid| process_alive(pid));
        }

        let Some(keeper) = candidate else {
            return false;
        };

        retire_duplicates(&matching, Some(keeper), spec.effective_stop_timeout()).await;

        let generation = {
            let mut inner = slot.lock_inner();
            inner.generation = inner.generation.saturating_add(1);
            inner.pid = keeper;
            inner.has_live_runner = true;
            inner.stopping = false;
            inner.exit_code = None;
            if let Some(ref state) = persisted
                && state.pid == keeper
            {
                inner.started_at_iso = Some(state.started_at.clone());
                inner.restart_count = state.restart_count;
            } else {
                inner.started_at_iso =
                    query_process_start_time(keeper).or_else(|| Some(now_rfc3339()));
                inner.restart_count = 0;
            }
            inner.started_instant = Some(Instant::now());
            let run_cancel = CancellationToken::new();
            let readiness_cancel = CancellationToken::new();
            inner.run_cancel = Some(run_cancel);
            inner.readiness_cancel = Some(readiness_cancel.clone());
            let (ctrl_tx, ctrl_rx) = watch::channel(ExternalControl::Run);
            inner.external_ctrl = Some(ctrl_tx);
            let launch_gen = inner.generation;
            let sup = self.clone();
            let slot_bg = slot.clone();
            inner.external_monitor = Some(tokio::spawn(async move {
                monitor_adopted_external(sup, slot_bg, launch_gen, keeper, ctrl_rx).await;
            }));
            self.inner.events.publish(
                spec.id.clone(),
                spec.tool_id.clone(),
                EventKind::StateChange,
                json!({
                    "state": UnitState::Activating.as_str(),
                    "reason": format!("re-adopted pid {keeper}"),
                    "pid": keeper,
                    "generation": launch_gen,
                }),
            );
            inner.state = UnitState::Activating;
            launch_gen
        };
        self.inner.persist_runtime(slot);

        if spec.readiness.kind.is_none() {
            {
                let mut inner = slot.lock_inner();
                if inner.generation == generation && !inner.stopping && inner.has_live_runner {
                    inner.last_error = None;
                    inner.readiness = ReadinessStatus {
                        ok: true,
                        message: "process readiness".to_owned(),
                        kind: ReadinessKind::None,
                        address: String::new(),
                        timeout: Duration::ZERO,
                    };
                }
            }
            self.inner.transition(
                slot,
                UnitState::Active,
                format!("re-adopted pid {keeper}; process readiness"),
            );
        } else {
            let readiness_rx = self.spawn_readiness_task(slot, generation, &spec.readiness);
            if self.inner.config.wait_for_readiness_on_start {
                let _ = readiness_rx.await;
            }
        }
        true
    }

    /// Performs a single bounded nonblocking readiness probe if the unit is currently `Degraded`
    /// with a `unix-socket`, `pipe`, or `tcp` probe (matching legacy `RefreshReadinessIfDegradedAsync`).
    pub async fn refresh_readiness_if_degraded(
        &self,
        unit_id: &str,
    ) -> Result<Snapshot, SupervisorError> {
        let slot = self.inner.slot(unit_id)?;
        if let Ok(_guard) = slot.readiness_refresh_gate.try_lock() {
            let probe_info = {
                let inner = slot.lock_inner();
                if inner.stopping
                    || !inner.has_live_runner
                    || inner.state != UnitState::Degraded
                    || inner.spec.readiness.kind.is_none()
                {
                    None
                } else {
                    Some((
                        inner.generation,
                        inner.spec.readiness.clone(),
                        inner.spec.id.clone(),
                        inner.spec.tool_id.clone(),
                        inner.pid,
                    ))
                }
            };
            if let Some((run_gen, probe, id, tool_id, pid)) = probe_info {
                let cancel = self.inner.shutdown_cancel.child_token();
                let outcome = wait_for_readiness(&probe, &cancel, true).await;
                if outcome.ready {
                    let updated = {
                        let mut inner = slot.lock_inner();
                        if inner.generation == run_gen
                            && !inner.stopping
                            && inner.has_live_runner
                            && inner.state == UnitState::Degraded
                        {
                            inner.last_error = None;
                            inner.state = UnitState::Active;
                            inner.readiness = ReadinessStatus {
                                ok: true,
                                message: outcome.message.clone(),
                                kind: probe.kind.clone(),
                                address: probe.address.clone(),
                                timeout: probe.timeout,
                            };
                            true
                        } else {
                            false
                        }
                    };
                    if updated {
                        self.inner.events.publish(
                            id,
                            tool_id,
                            EventKind::Readiness,
                            json!({ "ok": true, "message": outcome.message, "generation": run_gen }),
                        );
                        self.inner.transition(
                            &slot,
                            UnitState::Active,
                            format!("ready after startup delay, pid {pid}"),
                        );
                    }
                }
            }
        }
        Ok(slot.lock_inner().snapshot(self.inner.events.current_seq()))
    }

    /// Returns a nonblocking point-in-time [`Snapshot`] of `unit_id`.
    pub fn snapshot(&self, unit_id: &str) -> Result<Snapshot, SupervisorError> {
        self.snapshot_scoped(unit_id, None)
    }

    /// Returns a nonblocking [`Snapshot`] enforcing tool scope.
    pub fn snapshot_scoped(
        &self,
        unit_id: &str,
        caller_tool_id: Option<&str>,
    ) -> Result<Snapshot, SupervisorError> {
        let slot = self.inner.slot(unit_id)?;
        SupervisorInner::ensure_scope(&slot, caller_tool_id)?;
        Ok(slot.lock_inner().snapshot(self.inner.events.current_seq()))
    }

    /// Returns nonblocking snapshots of all registered units in deterministic order.
    pub fn list(&self) -> Vec<Snapshot> {
        self.list_filtered(None, None)
    }

    /// Returns nonblocking snapshots filtered by optional `caller_tool_id` and [`UnitState`].
    pub fn list_filtered(
        &self,
        caller_tool_id: Option<&str>,
        state_filter: Option<UnitState>,
    ) -> Vec<Snapshot> {
        let scope = caller_tool_id.filter(|s| !s.is_empty());
        let event_seq = self.inner.events.current_seq();
        self.inner
            .all_slots()
            .into_iter()
            .filter_map(|slot| {
                let inner = slot.lock_inner();
                if let Some(caller) = scope
                    && !inner.spec.tool_id.eq_ignore_ascii_case(caller)
                {
                    return None;
                }
                if let Some(filter) = state_filter
                    && inner.state != filter
                {
                    return None;
                }
                Some(inner.snapshot(event_seq))
            })
            .collect()
    }

    /// Returns up to `tail_lines` most recent log entries for `unit_id` (`0` uses default 200).
    pub fn tail_logs(
        &self,
        unit_id: &str,
        tail_lines: usize,
        caller_tool_id: Option<&str>,
    ) -> Result<Vec<LogEntry>, SupervisorError> {
        let slot = self.inner.slot(unit_id)?;
        SupervisorInner::ensure_scope(&slot, caller_tool_id)?;
        Ok(slot.logs.tail(tail_lines))
    }

    /// Replays log entries strictly newer than `last_seq` with dropped-count reporting.
    pub fn logs_since(
        &self,
        unit_id: &str,
        last_seq: u64,
        caller_tool_id: Option<&str>,
    ) -> Result<LogsPage, SupervisorError> {
        let slot = self.inner.slot(unit_id)?;
        SupervisorInner::ensure_scope(&slot, caller_tool_id)?;
        Ok(slot.logs.since(last_seq))
    }

    /// Subscribes to a unit's bounded log stream with replay of the last `tail_lines` entries.
    pub fn subscribe_logs(
        &self,
        unit_id: &str,
        tail_lines: usize,
        caller_tool_id: Option<&str>,
        cancel: CancellationToken,
    ) -> Result<LogSubscription, SupervisorError> {
        let slot = self.inner.slot(unit_id)?;
        SupervisorInner::ensure_scope(&slot, caller_tool_id)?;
        Ok(slot.logs.subscribe(tail_lines, cancel))
    }

    /// Replays lifecycle events strictly after `last_event_seq` with optional filters.
    pub fn events_since(
        &self,
        last_event_seq: u64,
        unit_id: Option<&str>,
        caller_tool_id: Option<&str>,
    ) -> Result<EventsPage, SupervisorError> {
        if let Some(uid) = unit_id.filter(|s| !s.is_empty()) {
            let slot = self.inner.slot(uid)?;
            SupervisorInner::ensure_scope(&slot, caller_tool_id)?;
        }
        Ok(self
            .inner
            .events
            .since(last_event_seq, unit_id, caller_tool_id))
    }

    /// Subscribes to lifecycle events strictly after `last_event_seq` with optional filters.
    pub fn subscribe_events(
        &self,
        last_event_seq: u64,
        unit_id: Option<&str>,
        caller_tool_id: Option<&str>,
        cancel: CancellationToken,
    ) -> Result<EventSubscription, SupervisorError> {
        if let Some(uid) = unit_id.filter(|s| !s.is_empty()) {
            let slot = self.inner.slot(uid)?;
            SupervisorInner::ensure_scope(&slot, caller_tool_id)?;
        }
        Ok(self.inner.events.subscribe(
            last_event_seq,
            unit_id.map(str::to_owned),
            caller_tool_id.map(str::to_owned),
            cancel,
        ))
    }

    /// Appends a structured log line into an embedded unit's bounded log ring.
    pub fn append_log(
        &self,
        unit_id: &str,
        level: LogLevel,
        message: &str,
    ) -> Result<LogEntry, SupervisorError> {
        let slot = self.inner.slot(unit_id)?;
        let (id, stream) = {
            let inner = slot.lock_inner();
            let stream = match inner.spec.kind {
                UnitKind::Embedded => LogStream::Embedded,
                UnitKind::External => LogStream::Supervisor,
            };
            (inner.spec.id.clone(), stream)
        };
        Ok(slot.logs.append(level, id, message, stream))
    }

    /// Stops every supervised unit (both embedded and external) concurrently.
    /// Does NOT mark the supervisor as shut down.
    pub async fn stop_all(&self) -> Result<(), SupervisorError> {
        let slots = self.inner.all_slots();
        let mut handles = Vec::with_capacity(slots.len());
        for slot in slots {
            let sup = self.clone();
            handles.push(tokio::spawn(async move {
                let cancelled = {
                    let mut inner = slot.lock_inner();
                    let c = inner.cancel_scheduled_restart();
                    inner.cancel_readiness();
                    c
                };
                let _gate = slot.lifecycle.lock().await;
                sup.stop_core_with_flag(&slot, cancelled).await;
            }));
        }
        for handle in handles {
            let _ = handle.await;
        }
        Ok(())
    }

    /// Gracefully shuts down the supervisor (idempotent).
    ///
    /// - Cancels all pending restart timers and readiness probes.
    /// - Gracefully stops all **embedded** units concurrently within their `stop_timeout`
    ///   (aborting any task that ignores cancellation past timeout).
    /// - For **external** units: when `SupervisorConfig::shutdown_stops_external` is `false`
    ///   (default, matching the `ServiceManager` proto contract), detaches external processes
    ///   without stopping them so a replacement supervisor can re-adopt them. When `true`,
    ///   stops external workers gracefully too.
    /// - Closes the event bus and per-unit log streams after draining final events.
    pub async fn shutdown(&self) -> Result<(), SupervisorError> {
        let first = !self.inner.shutting_down.swap(true, Ordering::AcqRel);
        if !first {
            return Ok(());
        }
        self.inner.shutdown_cancel.cancel();
        let stop_external = self.inner.config.shutdown_stops_external;
        let slots = self.inner.all_slots();

        let mut handles = Vec::with_capacity(slots.len());
        for slot in slots {
            let sup = self.clone();
            handles.push(tokio::spawn(async move {
                let kind = {
                    let mut inner = slot.lock_inner();
                    inner.cancel_scheduled_restart();
                    inner.cancel_readiness();
                    inner.spec.kind
                };
                let _gate = slot.lifecycle.lock().await;
                match kind {
                    UnitKind::Embedded => {
                        sup.stop_core(&slot).await;
                    }
                    UnitKind::External if stop_external => {
                        sup.stop_core(&slot).await;
                    }
                    UnitKind::External => {
                        sup.detach_core(&slot).await;
                    }
                }
                slot.logs.close();
            }));
        }

        for handle in handles {
            let _ = handle.await;
        }
        self.inner.events.close();
        Ok(())
    }

    /// Stops all embedded AND external units and shuts down the supervisor.
    pub async fn shutdown_and_stop_all(&self) -> Result<(), SupervisorError> {
        let first = !self.inner.shutting_down.swap(true, Ordering::AcqRel);
        if !first {
            return Ok(());
        }
        self.inner.shutdown_cancel.cancel();
        let slots = self.inner.all_slots();
        let mut handles = Vec::with_capacity(slots.len());
        for slot in slots {
            let sup = self.clone();
            handles.push(tokio::spawn(async move {
                {
                    let mut inner = slot.lock_inner();
                    inner.cancel_scheduled_restart();
                    inner.cancel_readiness();
                }
                let _gate = slot.lifecycle.lock().await;
                sup.stop_core(&slot).await;
                slot.logs.close();
            }));
        }
        for handle in handles {
            let _ = handle.await;
        }
        self.inner.events.close();
        Ok(())
    }

    fn ensure_not_shutting_down(&self) -> Result<(), SupervisorError> {
        if self.inner.shutting_down.load(Ordering::Acquire) {
            Err(SupervisorError::ShuttingDown)
        } else {
            Ok(())
        }
    }

    async fn start_slot(
        &self,
        slot: &Arc<UnitSlot>,
        reset_restart_budget: bool,
    ) -> Result<Snapshot, SupervisorError> {
        self.start_slot_inner(slot, reset_restart_budget, None)
            .await
    }

    async fn start_slot_inner(
        &self,
        slot: &Arc<UnitSlot>,
        reset_restart_budget: bool,
        expected_restart_gen: Option<u64>,
    ) -> Result<Snapshot, SupervisorError> {
        let gate = slot.lifecycle.lock().await;
        if self.inner.shutting_down.load(Ordering::Acquire) {
            return Err(SupervisorError::ShuttingDown);
        }

        let (spec, already_running, should_skip_restart) = {
            let inner = slot.lock_inner();
            let skip = expected_restart_gen.is_some_and(|expected| {
                inner.restart_generation != expected || inner.stopping || inner.removed
            });
            (inner.spec.clone(), inner.has_live_runner, skip)
        };
        if should_skip_restart || already_running {
            return Ok(slot.lock_inner().snapshot(self.inner.events.current_seq()));
        }

        let (allowed, reason) = self.inner.activation_allowed(&spec);
        if !allowed {
            let msg = reason.unwrap_or_else(|| format!("unit '{}' is disabled", spec.id));
            {
                let mut inner = slot.lock_inner();
                inner.last_error = Some(msg.clone());
                inner.readiness = ReadinessStatus::inactive();
            }
            self.inner.transition(slot, UnitState::Inactive, msg);
            return Ok(slot.lock_inner().snapshot(self.inner.events.current_seq()));
        }

        if reset_restart_budget {
            let mut inner = slot.lock_inner();
            inner.restart_count = 0;
            inner.last_error = None;
        }

        let next_gen = {
            let mut inner = slot.lock_inner();
            inner.stopping = false;
            inner.exit_code = None;
            inner.generation = inner.generation.saturating_add(1);
            inner.readiness = ReadinessStatus::inactive();
            inner.generation
        };

        if expected_restart_gen.is_some() {
            let restart_count = slot.lock_inner().restart_count;
            self.inner.events.publish(
                spec.id.clone(),
                spec.tool_id.clone(),
                EventKind::Restart,
                json!({
                    "generation": next_gen,
                    "restartCount": restart_count,
                }),
            );
        }

        self.inner
            .transition(slot, UnitState::Activating, "start requested");

        let launch_res = match spec.kind {
            UnitKind::Embedded => self.launch_embedded(slot, &spec, next_gen),
            UnitKind::External => self.launch_external(slot, &spec, next_gen),
        };

        if let Err(err_msg) = launch_res {
            {
                let mut inner = slot.lock_inner();
                if inner.generation == next_gen {
                    inner.has_live_runner = false;
                    inner.pid = 0;
                    inner.started_at_iso = None;
                    inner.started_instant = None;
                    inner.last_error = Some(err_msg.clone());
                    inner.readiness = ReadinessStatus::inactive();
                }
            }
            slot.logs.append(
                LogLevel::Error,
                spec.id.clone(),
                &format!("failed to start: {err_msg}"),
                LogStream::Supervisor,
            );
            self.inner.transition(
                slot,
                UnitState::Failed,
                format!("failed to start: {err_msg}"),
            );
            return Ok(slot.lock_inner().snapshot(self.inner.events.current_seq()));
        }

        self.inner.persist_runtime(slot);

        let readiness_rx = if spec.readiness.kind.is_none() {
            let updated = {
                let mut inner = slot.lock_inner();
                if inner.generation == next_gen && !inner.stopping && inner.has_live_runner {
                    inner.last_error = None;
                    inner.readiness = ReadinessStatus {
                        ok: true,
                        message: "process readiness".to_owned(),
                        kind: ReadinessKind::None,
                        address: String::new(),
                        timeout: Duration::ZERO,
                    };
                    Some(inner.pid)
                } else {
                    None
                }
            };
            if let Some(pid) = updated {
                let label = match spec.kind {
                    UnitKind::Embedded => format!("started embedded generation {next_gen}"),
                    UnitKind::External => format!("started pid {pid}; process readiness"),
                };
                self.inner.transition(slot, UnitState::Active, label);
            }
            None
        } else {
            Some(self.spawn_readiness_task(slot, next_gen, &spec.readiness))
        };

        // Release the per-unit lifecycle gate before awaiting readiness so stop()/restart()
        // can cancel an in-flight probe immediately without stalling on probe timeout.
        drop(gate);

        if self.inner.config.wait_for_readiness_on_start
            && let Some(rx) = readiness_rx
        {
            let _ = rx.await;
        }

        Ok(slot.lock_inner().snapshot(self.inner.events.current_seq()))
    }

    fn launch_embedded(
        &self,
        slot: &Arc<UnitSlot>,
        spec: &UnitSpec,
        generation: u64,
    ) -> Result<(), String> {
        let Some(factory) = self.inner.factory.clone() else {
            return Err(format!(
                "embedded unit '{}' has no registered factory",
                spec.id
            ));
        };
        let run_cancel = CancellationToken::new();
        let readiness_cancel = CancellationToken::new();
        {
            let mut inner = slot.lock_inner();
            inner.pid = 0;
            inner.started_at_iso = Some(now_rfc3339());
            inner.started_instant = Some(Instant::now());
            inner.has_live_runner = true;
            inner.run_cancel = Some(run_cancel.clone());
            inner.readiness_cancel = Some(readiness_cancel);
            inner.embedded_abort = None;
        }

        let sup = self.clone();
        let slot_bg = slot.clone();
        let unit_id = spec.id.clone();
        let handle = tokio::spawn(async move {
            run_embedded_task(sup, slot_bg, generation, unit_id, factory, run_cancel).await;
        });
        slot.lock_inner().embedded_task = Some(handle);
        Ok(())
    }

    fn launch_external(
        &self,
        slot: &Arc<UnitSlot>,
        spec: &UnitSpec,
        generation: u64,
    ) -> Result<(), String> {
        let mut spawned = spawn_external(spec).map_err(|e| e.to_string())?;
        let pid = spawned.pid;
        let run_cancel = CancellationToken::new();
        let readiness_cancel = CancellationToken::new();
        let (ctrl_tx, ctrl_rx) = watch::channel(ExternalControl::Run);

        let mut log_tasks = Vec::new();
        if let Some(stdout) = spawned.stdout.take() {
            let store = slot.logs.clone();
            let id = spec.id.clone();
            let max_bytes = self.inner.config.max_log_line_bytes;
            let tok = run_cancel.clone();
            log_tasks.push(tokio::spawn(async move {
                capture_stream(stdout, LogStream::Stdout, id, store, max_bytes, tok).await;
            }));
        }
        if let Some(stderr) = spawned.stderr.take() {
            let store = slot.logs.clone();
            let id = spec.id.clone();
            let max_bytes = self.inner.config.max_log_line_bytes;
            let tok = run_cancel.clone();
            log_tasks.push(tokio::spawn(async move {
                capture_stream(stderr, LogStream::Stderr, id, store, max_bytes, tok).await;
            }));
        }

        let start_iso = spawned.start_time_iso.clone();
        let sup = self.clone();
        let slot_bg = slot.clone();
        let child = spawned.child;
        let monitor = tokio::spawn(async move {
            monitor_owned_external(sup, slot_bg, generation, pid, child, ctrl_rx).await;
        });

        let mut inner = slot.lock_inner();
        inner.pid = pid;
        inner.started_at_iso = Some(start_iso);
        inner.started_instant = Some(Instant::now());
        inner.has_live_runner = true;
        inner.run_cancel = Some(run_cancel);
        inner.readiness_cancel = Some(readiness_cancel);
        inner.external_ctrl = Some(ctrl_tx);
        inner.external_monitor = Some(monitor);
        inner.external_exit_code = None;
        inner.log_tasks = log_tasks;
        Ok(())
    }

    fn spawn_readiness_task(
        &self,
        slot: &Arc<UnitSlot>,
        generation: u64,
        probe: &ReadinessProbe,
    ) -> oneshot::Receiver<()> {
        let (done_tx, done_rx) = oneshot::channel();
        let probe = probe.clone();
        let cancel = slot
            .lock_inner()
            .readiness_cancel
            .clone()
            .unwrap_or_default();
        let sup = self.clone();
        let slot_bg = slot.clone();

        let task = tokio::spawn(async move {
            let outcome = wait_for_readiness(&probe, &cancel, false).await;
            let transition_info = {
                let mut inner = slot_bg.lock_inner();
                if outcome.cancelled
                    || inner.generation != generation
                    || inner.stopping
                    || inner.removed
                    || !inner.has_live_runner
                {
                    None
                } else {
                    let next_state = if outcome.ready {
                        inner.last_error = None;
                        UnitState::Active
                    } else {
                        inner.last_error = Some(outcome.message.clone());
                        UnitState::Degraded
                    };
                    inner.readiness = ReadinessStatus {
                        ok: outcome.ready,
                        message: outcome.message.clone(),
                        kind: probe.kind.clone(),
                        address: probe.address.clone(),
                        timeout: probe.timeout,
                    };
                    Some((
                        inner.spec.id.clone(),
                        inner.spec.tool_id.clone(),
                        inner.spec.kind,
                        inner.pid,
                        next_state,
                    ))
                }
            };
            if let Some((unit_id, tool_id, kind, pid, next_state)) = transition_info {
                sup.inner.events.publish(
                    unit_id,
                    tool_id,
                    EventKind::Readiness,
                    json!({
                        "ok": outcome.ready,
                        "message": outcome.message,
                        "generation": generation,
                    }),
                );
                let reason = match kind {
                    UnitKind::Embedded => format!("generation {generation}; {}", outcome.message),
                    UnitKind::External => format!("started pid {pid}; {}", outcome.message),
                };
                sup.inner.transition(&slot_bg, next_state, reason);
            }
            let _ = done_tx.send(());
        });

        slot.lock_inner().readiness_task = Some(task);
        done_rx
    }

    async fn stop_core(&self, slot: &Arc<UnitSlot>) -> Snapshot {
        self.stop_core_with_flag(slot, false).await
    }

    async fn stop_core_with_flag(&self, slot: &Arc<UnitSlot>, cancelled_restart: bool) -> Snapshot {
        let (
            spec,
            was_state,
            has_runner,
            run_cancel,
            readiness_task,
            embedded_task,
            external_monitor,
            external_ctrl,
            log_tasks,
        ) = {
            let mut inner = slot.lock_inner();
            inner.stopping = true;
            inner.cancel_scheduled_restart();
            inner.cancel_readiness();
            (
                inner.spec.clone(),
                inner.state,
                inner.has_live_runner,
                inner.run_cancel.take(),
                inner.readiness_task.take(),
                inner.embedded_task.take(),
                inner.external_monitor.take(),
                inner.external_ctrl.take(),
                std::mem::take(&mut inner.log_tasks),
            )
        };

        if !has_runner && embedded_task.is_none() && external_monitor.is_none() {
            self.inner.clear_runtime(&spec.id);
            let should_emit = was_state != UnitState::Inactive || cancelled_restart;
            {
                let mut inner = slot.lock_inner();
                inner.stopping = false;
                inner.pid = 0;
                inner.started_at_iso = None;
                inner.started_instant = None;
                inner.readiness = ReadinessStatus::inactive();
                inner.embedded_abort = None;
            }
            if should_emit {
                self.inner
                    .transition(slot, UnitState::Inactive, "already stopped");
            }
            return slot.lock_inner().snapshot(self.inner.events.current_seq());
        }

        self.inner
            .transition(slot, UnitState::Deactivating, "stop requested");

        if let Some(tok) = run_cancel {
            tok.cancel();
        }
        if let Some(task) = readiness_task {
            let _ = tokio::time::timeout(Duration::from_millis(500), task).await;
        }

        let stop_timeout = spec.effective_stop_timeout();
        let mut timed_out_msg: Option<String> = None;

        if let Some(mut task) = embedded_task {
            match tokio::time::timeout(stop_timeout, &mut task).await {
                Ok(_) => {}
                Err(_) => {
                    let msg = format!(
                        "stop timed out after {} ms; task aborted",
                        stop_timeout.as_millis()
                    );
                    timed_out_msg = Some(msg.clone());
                    slot.logs
                        .append(LogLevel::Warn, spec.id.clone(), &msg, LogStream::Supervisor);
                    let abort_handle = slot.lock_inner().embedded_abort.take();
                    if let Some(ah) = abort_handle {
                        ah.abort();
                    }
                    if tokio::time::timeout(ABORT_JOIN_TIMEOUT, &mut task)
                        .await
                        .is_err()
                    {
                        task.abort();
                        let _ = task.await;
                    }
                }
            }
        }

        if let Some(ctrl) = external_ctrl {
            let _ = ctrl.send(ExternalControl::Stop {
                timeout: stop_timeout,
            });
        }
        if let Some(mut monitor) = external_monitor {
            let wait_bound = stop_timeout
                .saturating_add(FORCE_KILL_WAIT_TIMEOUT)
                .saturating_add(Duration::from_secs(2));
            if tokio::time::timeout(wait_bound, &mut monitor)
                .await
                .is_err()
            {
                monitor.abort();
                let _ = monitor.await;
            }
        }

        for mut lt in log_tasks {
            if tokio::time::timeout(Duration::from_millis(250), &mut lt)
                .await
                .is_err()
            {
                lt.abort();
                let _ = lt.await;
            }
        }

        self.inner.clear_runtime(&spec.id);
        {
            let mut inner = slot.lock_inner();
            inner.has_live_runner = false;
            inner.pid = 0;
            inner.started_at_iso = None;
            inner.started_instant = None;
            inner.readiness = ReadinessStatus::inactive();
            inner.embedded_abort = None;
            inner.stopping = false;
            if let Some(msg) = timed_out_msg {
                inner.last_error = Some(msg);
            } else if matches!(inner.spec.kind, UnitKind::Embedded) {
                inner.exit_code = inner.exit_code.or(Some(0));
            } else if let Some(code) = inner.external_exit_code.take() {
                inner.exit_code = Some(code);
            }
        }
        self.inner.transition(slot, UnitState::Inactive, "stopped");
        slot.lock_inner().snapshot(self.inner.events.current_seq())
    }

    /// Detaches from a running external worker without terminating it so a future supervisor
    /// instance can re-adopt it (preserves persisted runtime state).
    async fn detach_core(&self, slot: &Arc<UnitSlot>) {
        let (external_ctrl, external_monitor, readiness_task, run_cancel, log_tasks) = {
            let mut inner = slot.lock_inner();
            inner.stopping = true;
            inner.cancel_scheduled_restart();
            inner.cancel_readiness();
            (
                inner.external_ctrl.take(),
                inner.external_monitor.take(),
                inner.readiness_task.take(),
                inner.run_cancel.take(),
                std::mem::take(&mut inner.log_tasks),
            )
        };
        if let Some(tok) = run_cancel {
            tok.cancel();
        }
        if let Some(ctrl) = external_ctrl {
            let _ = ctrl.send(ExternalControl::Detach);
        }
        if let Some(mut monitor) = external_monitor {
            let _ = tokio::time::timeout(Duration::from_secs(2), &mut monitor).await;
        }
        if let Some(mut task) = readiness_task {
            let _ = tokio::time::timeout(Duration::from_millis(500), &mut task).await;
        }
        for lt in log_tasks {
            lt.abort();
            let _ = lt.await;
        }
    }

    fn handle_unit_exit(&self, slot: &Arc<UnitSlot>, generation: u64, info: ExitInfo) {
        let schedule_info = {
            let mut inner = slot.lock_inner();
            if inner.generation != generation
                || inner.stopping
                || inner.removed
                || self.inner.shutting_down.load(Ordering::Acquire)
            {
                return;
            }
            inner.cancel_readiness();
            inner.has_live_runner = false;
            let exited_pid = inner.pid;
            inner.pid = 0;
            inner.exit_code = info.exit_code;
            inner.readiness = ReadinessStatus::inactive();
            inner.run_cancel = None;
            inner.embedded_abort = None;
            inner.external_ctrl = None;

            let policy = inner.spec.restart_policy.clone();
            if inner.restart_count > 0
                && inner
                    .started_instant
                    .is_some_and(|inst| inst.elapsed() >= policy.effective_healthy_window())
            {
                inner.restart_count = 0;
            }
            inner.started_at_iso = None;
            inner.started_instant = None;

            let unit_id = inner.spec.id.clone();
            let tool_id = inner.spec.tool_id.clone();
            let exit_event = (unit_id.clone(), tool_id.clone(), exited_pid);

            if inner.restart_count >= policy.max_restarts {
                let msg = format!(
                    "{}; restart limit reached ({})",
                    info.reason, policy.max_restarts
                );
                inner.last_error = Some(msg.clone());
                (exit_event, None, msg, UnitState::Failed, true)
            } else {
                let delay = policy.backoff_for(inner.restart_count);
                let attempt = inner.restart_count + 1;
                let msg = format!(
                    "{}; scheduling restart {attempt}/{}",
                    info.reason, policy.max_restarts
                );
                inner.last_error = Some(msg.clone());
                let restart_cancel = CancellationToken::new();
                inner.restart_cancel = Some(restart_cancel.clone());
                let restart_gen = inner.restart_generation;
                (
                    exit_event,
                    Some((delay, restart_gen, restart_cancel)),
                    msg,
                    UnitState::Degraded,
                    false,
                )
            }
        };

        let ((unit_id, tool_id, exited_pid), maybe_restart, msg, next_state, clear_state) =
            schedule_info;

        if let Some(detail) = info.error_detail {
            slot.logs.append(
                LogLevel::Error,
                unit_id.clone(),
                &detail,
                LogStream::Supervisor,
            );
        }

        self.inner.events.publish(
            unit_id.clone(),
            tool_id,
            EventKind::Exit,
            json!({
                "pid": exited_pid,
                "generation": generation,
                "exitCode": info.exit_code,
                "panicked": info.panicked,
                "reason": info.reason,
            }),
        );

        if clear_state {
            self.inner.clear_runtime(&unit_id);
        }
        self.inner.transition(slot, next_state, msg);

        if let Some((delay, restart_gen, restart_cancel)) = maybe_restart {
            let sup = self.clone();
            let slot_bg = slot.clone();
            tokio::spawn(async move {
                if !delay.is_zero() {
                    tokio::select! {
                        _ = restart_cancel.cancelled() => return,
                        _ = sup.inner.shutdown_cancel.cancelled() => return,
                        _ = tokio::time::sleep(delay) => {}
                    }
                }
                if restart_cancel.is_cancelled()
                    || sup.inner.shutdown_cancel.is_cancelled()
                    || sup.inner.shutting_down.load(Ordering::Acquire)
                {
                    return;
                }
                let should_proceed = {
                    let mut inner = slot_bg.lock_inner();
                    if inner.removed
                        || inner.stopping
                        || inner.restart_generation != restart_gen
                        || inner.has_live_runner
                    {
                        false
                    } else {
                        inner.restart_count = inner.restart_count.saturating_add(1);
                        inner.restart_cancel = None;
                        true
                    }
                };
                if should_proceed {
                    let _ = sup
                        .start_slot_inner(&slot_bg, false, Some(restart_gen))
                        .await;
                }
            });
        }
    }
}

impl Drop for SupervisorInner {
    fn drop(&mut self) {
        self.shutdown_cancel.cancel();
        let units = self.units.lock().unwrap_or_else(|e| e.into_inner());
        for slot in units.values() {
            let mut inner = slot.lock_inner();
            inner.cancel_scheduled_restart();
            inner.cancel_readiness();
            if let Some(tok) = inner.run_cancel.take() {
                tok.cancel();
            }
            if let Some(ctrl) = inner.external_ctrl.take() {
                if self.config.shutdown_stops_external {
                    let _ = ctrl.send(ExternalControl::Stop {
                        timeout: inner.spec.effective_stop_timeout(),
                    });
                } else {
                    let _ = ctrl.send(ExternalControl::Detach);
                }
            }
        }
    }
}

/// Scoped handle bound to a single `tool_id`, mirroring legacy `IServiceUnitClient`.
/// Operations targeting units owned by another tool fail with [`SupervisorError::ScopeDenied`].
#[derive(Clone)]
pub struct ScopedSupervisor {
    supervisor: Supervisor,
    tool_id: String,
}

impl ScopedSupervisor {
    pub fn tool_id(&self) -> &str {
        &self.tool_id
    }

    pub fn list(&self) -> Vec<Snapshot> {
        self.supervisor.list_filtered(Some(&self.tool_id), None)
    }

    pub fn list_filtered(&self, state: Option<UnitState>) -> Vec<Snapshot> {
        self.supervisor.list_filtered(Some(&self.tool_id), state)
    }

    pub fn snapshot(&self, unit_id: &str) -> Result<Snapshot, SupervisorError> {
        self.supervisor
            .snapshot_scoped(unit_id, Some(&self.tool_id))
    }

    pub async fn start(&self, unit_id: &str) -> Result<Snapshot, SupervisorError> {
        self.supervisor
            .start_scoped(unit_id, Some(&self.tool_id))
            .await
    }

    pub async fn stop(&self, unit_id: &str) -> Result<Snapshot, SupervisorError> {
        self.supervisor
            .stop_scoped(unit_id, Some(&self.tool_id))
            .await
    }

    pub async fn restart(&self, unit_id: &str) -> Result<Snapshot, SupervisorError> {
        self.supervisor
            .restart_scoped(unit_id, Some(&self.tool_id))
            .await
    }

    pub async fn set_enabled(
        &self,
        unit_id: &str,
        enabled: bool,
    ) -> Result<Snapshot, SupervisorError> {
        self.supervisor
            .set_enabled(unit_id, enabled, Some(&self.tool_id))
            .await
    }

    pub async fn set_autostart(
        &self,
        unit_id: &str,
        autostart: bool,
    ) -> Result<Snapshot, SupervisorError> {
        self.supervisor
            .set_autostart(unit_id, autostart, Some(&self.tool_id))
            .await
    }

    pub fn tail_logs(
        &self,
        unit_id: &str,
        tail_lines: usize,
    ) -> Result<Vec<LogEntry>, SupervisorError> {
        self.supervisor
            .tail_logs(unit_id, tail_lines, Some(&self.tool_id))
    }

    pub fn logs_since(&self, unit_id: &str, last_seq: u64) -> Result<LogsPage, SupervisorError> {
        self.supervisor
            .logs_since(unit_id, last_seq, Some(&self.tool_id))
    }

    pub fn subscribe_logs(
        &self,
        unit_id: &str,
        tail_lines: usize,
        cancel: CancellationToken,
    ) -> Result<LogSubscription, SupervisorError> {
        self.supervisor
            .subscribe_logs(unit_id, tail_lines, Some(&self.tool_id), cancel)
    }

    pub fn events_since(
        &self,
        last_event_seq: u64,
        unit_id: Option<&str>,
    ) -> Result<EventsPage, SupervisorError> {
        self.supervisor
            .events_since(last_event_seq, unit_id, Some(&self.tool_id))
    }

    pub fn subscribe_events(
        &self,
        last_event_seq: u64,
        unit_id: Option<&str>,
        cancel: CancellationToken,
    ) -> Result<EventSubscription, SupervisorError> {
        self.supervisor
            .subscribe_events(last_event_seq, unit_id, Some(&self.tool_id), cancel)
    }
}

fn wrap_factory<F, Fut>(factory: F) -> UnitFactory
where
    F: Fn(String, CancellationToken) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = anyhow::Result<()>> + Send + 'static,
{
    Arc::new(move |unit_id, cancel| -> UnitFuture { Box::pin(factory(unit_id, cancel)) })
}

async fn run_embedded_task(
    sup: Supervisor,
    slot: Arc<UnitSlot>,
    generation: u64,
    unit_id: String,
    factory: UnitFactory,
    run_cancel: CancellationToken,
) {
    let factory_res = catch_unwind(AssertUnwindSafe(|| {
        factory(unit_id.clone(), run_cancel.clone())
    }));
    let fut = match factory_res {
        Ok(fut) => fut,
        Err(payload) => {
            let msg = format!("unit factory panicked: {}", panic_message(payload));
            sup.handle_unit_exit(
                &slot,
                generation,
                ExitInfo {
                    exit_code: Some(101),
                    panicked: true,
                    reason: msg.clone(),
                    error_detail: Some(msg),
                },
            );
            return;
        }
    };

    let inner_handle = tokio::spawn(fut);
    let should_abort = {
        let mut inner = slot.lock_inner();
        if inner.generation != generation || inner.stopping || inner.removed {
            true
        } else {
            inner.embedded_abort = Some(inner_handle.abort_handle());
            false
        }
    };
    if should_abort {
        inner_handle.abort();
        let _ = inner_handle.await;
        return;
    }

    let info = match inner_handle.await {
        Ok(Ok(())) => {
            if run_cancel.is_cancelled() {
                return;
            }
            ExitInfo {
                exit_code: Some(0),
                panicked: false,
                reason: "unit exited (code 0)".to_owned(),
                error_detail: None,
            }
        }
        Ok(Err(err)) => {
            let msg = format!("{err:#}");
            ExitInfo {
                exit_code: Some(1),
                panicked: false,
                reason: format!("unit exited with error: {msg}"),
                error_detail: Some(msg),
            }
        }
        Err(join_err) if join_err.is_panic() => {
            let msg = format!("unit panicked: {}", panic_message(join_err.into_panic()));
            ExitInfo {
                exit_code: Some(101),
                panicked: true,
                reason: msg.clone(),
                error_detail: Some(msg),
            }
        }
        Err(_) => {
            // Cancelled/aborted externally by stop_core.
            return;
        }
    };

    sup.handle_unit_exit(&slot, generation, info);
}

async fn monitor_owned_external(
    sup: Supervisor,
    slot: Arc<UnitSlot>,
    generation: u64,
    pid: u32,
    mut child: tokio::process::Child,
    mut ctrl_rx: watch::Receiver<ExternalControl>,
) {
    loop {
        let current = *ctrl_rx.borrow_and_update();
        match current {
            ExternalControl::Detach => return,
            ExternalControl::Stop { timeout } => {
                request_graceful_stop(pid);
                let code = match tokio::time::timeout(timeout, child.wait()).await {
                    Ok(Ok(status)) => status.code(),
                    Ok(Err(_)) => None,
                    Err(_) => {
                        force_kill_tree(pid);
                        let _ = child.start_kill();
                        tokio::time::timeout(FORCE_KILL_WAIT_TIMEOUT, child.wait())
                            .await
                            .ok()
                            .and_then(Result::ok)
                            .and_then(|s| s.code())
                    }
                };
                slot.lock_inner().external_exit_code = code;
                return;
            }
            ExternalControl::Run => {}
        }

        tokio::select! {
            res = child.wait() => {
                let code = res.ok().and_then(|s| s.code());
                let code_label = code.map(|c| c.to_string()).unwrap_or_else(|| "unknown".to_owned());
                sup.handle_unit_exit(
                    &slot,
                    generation,
                    ExitInfo {
                        exit_code: code,
                        panicked: false,
                        reason: format!("process exited (code {code_label})"),
                        error_detail: None,
                    },
                );
                return;
            }
            changed = ctrl_rx.changed() => {
                if changed.is_err() {
                    return;
                }
            }
        }
    }
}

async fn monitor_adopted_external(
    sup: Supervisor,
    slot: Arc<UnitSlot>,
    generation: u64,
    pid: u32,
    mut ctrl_rx: watch::Receiver<ExternalControl>,
) {
    loop {
        let current = *ctrl_rx.borrow_and_update();
        match current {
            ExternalControl::Detach => return,
            ExternalControl::Stop { timeout } => {
                request_graceful_stop(pid);
                if !wait_pid_exit(pid, timeout).await {
                    force_kill_tree(pid);
                    let _ = wait_pid_exit(pid, FORCE_KILL_WAIT_TIMEOUT).await;
                }
                return;
            }
            ExternalControl::Run => {}
        }

        tokio::select! {
            exited = wait_pid_exit(pid, Duration::from_millis(500)) => {
                if exited && !process_alive(pid) {
                    sup.handle_unit_exit(
                        &slot,
                        generation,
                        ExitInfo {
                            exit_code: None,
                            panicked: false,
                            reason: "re-adopted process exited".to_owned(),
                            error_detail: None,
                        },
                    );
                    return;
                }
            }
            changed = ctrl_rx.changed() => {
                if changed.is_err() {
                    return;
                }
            }
        }
    }
}

async fn retire_duplicates(pids: &[u32], keeper: Option<u32>, timeout: Duration) {
    for &pid in pids {
        if Some(pid) == keeper || !process_alive(pid) {
            continue;
        }
        force_kill_tree(pid);
        let _ = wait_pid_exit(pid, timeout).await;
    }
}

fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_owned()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "non-string panic payload".to_owned()
    }
}
