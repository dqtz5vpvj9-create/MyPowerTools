//! Instance lifecycle manager with 60-second idle suspend/release that preserves
//! pinned panels and panels with active operations.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;
use url::Url;

use crate::cloud_auth::{CloudAuthorizationResult, CloudProvider};
use crate::error::HostError;
use crate::policy::{
    OriginPolicy, PrivacyBoundary, SurfaceKind, WebPrivileges, is_supported_route_id,
    is_supported_tool_id, parse_supported_web_uri,
};
use crate::protocol::{HostBounds, HostEvent, SurfaceState};
use crate::quick_panel::{ExternalFallbackPolicy, ExternalUrlLauncher};
use crate::redact::redact_secrets;

pub const DEFAULT_IDLE_SUSPEND_AFTER: Duration = Duration::from_secs(60);

/// Abstract monotonic clock enabling deterministic, zero-sleep idle tests.
pub trait Clock: Send + Sync {
    fn now(&self) -> Instant;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
}

/// Thread-safe manual clock for deterministic tests.
#[derive(Debug, Clone)]
pub struct ManualClock {
    inner: Arc<Mutex<Instant>>,
}

impl ManualClock {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(Instant::now())),
        }
    }

    pub fn advance(&self, delta: Duration) {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        *guard += delta;
    }
}

impl Default for ManualClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock for ManualClock {
    fn now(&self) -> Instant {
        *self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }
}

/// Unique key identifying a managed web surface instance.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct InstanceKey {
    pub tool_id: String,
    pub route_id: String,
}

impl InstanceKey {
    pub fn new(tool_id: impl Into<String>, route_id: impl Into<String>) -> Result<Self, HostError> {
        let tool_id = tool_id.into();
        let route_id = route_id.into();
        if !is_supported_tool_id(&tool_id) {
            return Err(HostError::invalid_argument("Invalid tool id."));
        }
        if !is_supported_route_id(&route_id) {
            return Err(HostError::invalid_argument("Invalid route id."));
        }
        Ok(Self { tool_id, route_id })
    }
}

/// Request used to open or recreate a managed web surface instance.
#[derive(Debug, Clone)]
pub struct SurfaceRequest {
    pub key: InstanceKey,
    pub surface_kind: SurfaceKind,
    pub source: Url,
    pub origin_policy: OriginPolicy,
    pub privileges: WebPrivileges,
    pub open_external: bool,
    pub pinned: bool,
    pub initial_active: bool,
    pub privacy: PrivacyBoundary,
}

impl SurfaceRequest {
    /// Builds a normalized request matching `WebSurfaceNavigationPolicy.Normalize`
    /// (ensuring the source origin is included in the allowlist and defaulting to
    /// zero privileges and `open_external = false`).
    pub fn new_tool_surface(
        tool_id: impl Into<String>,
        route_id: impl Into<String>,
        source: Url,
        extra_origins: &[Url],
        data_root: &std::path::Path,
        engine_folder: &str,
    ) -> Result<Self, HostError> {
        let key = InstanceKey::new(tool_id, route_id)?;
        let origin_policy = OriginPolicy::normalize_with_source(&source, extra_origins)?;
        let privacy = PrivacyBoundary::for_tool(
            data_root,
            engine_folder,
            &key.tool_id,
            SurfaceKind::ToolSurface,
        )?;
        Ok(Self {
            key,
            surface_kind: SurfaceKind::ToolSurface,
            source,
            origin_policy,
            privileges: WebPrivileges::none(),
            open_external: false,
            pinned: false,
            initial_active: true,
            privacy,
        })
    }

    pub fn new_quick_panel(
        tool_id: impl Into<String>,
        route_id: impl Into<String>,
        source: Url,
        extra_origins: &[Url],
        open_external: bool,
        data_root: &std::path::Path,
        engine_folder: &str,
    ) -> Result<Self, HostError> {
        let key = InstanceKey::new(tool_id, route_id)?;
        let origin_policy = OriginPolicy::normalize_with_source(&source, extra_origins)?;
        let privacy = PrivacyBoundary::for_tool(
            data_root,
            engine_folder,
            &key.tool_id,
            SurfaceKind::QuickPanel,
        )?;
        Ok(Self {
            key,
            surface_kind: SurfaceKind::QuickPanel,
            source,
            origin_policy,
            privileges: WebPrivileges::none(),
            open_external,
            pinned: false,
            initial_active: true,
            privacy,
        })
    }

    pub fn with_privileges(mut self, privileges: WebPrivileges) -> Self {
        self.privileges = privileges.effective_for(self.surface_kind);
        self
    }

    pub fn with_pinned(mut self, pinned: bool) -> Self {
        self.pinned = pinned;
        self
    }

    pub fn with_initial_active(mut self, active: bool) -> Self {
        self.initial_active = active;
        self
    }
}

/// Configuration passed to a `WebBackendFactory` when creating or resuming a live surface.
#[derive(Debug, Clone)]
pub struct BackendLaunchConfig {
    pub key: InstanceKey,
    pub surface_kind: SurfaceKind,
    pub source: Url,
    pub origin_policy: OriginPolicy,
    pub privileges: WebPrivileges,
    pub privacy: PrivacyBoundary,
    pub active: bool,
    pub bounds: Option<HostBounds>,
}

/// Live platform web backend owned by a managed instance.
pub trait WebBackend: Send {
    fn navigate(&mut self, source: &Url) -> Result<(), HostError>;
    fn reload(&mut self) -> Result<(), HostError>;
    fn apply_bounds(&mut self, bounds: HostBounds) -> Result<(), HostError>;
    fn set_active(&mut self, active: bool) -> Result<(), HostError>;
    fn focus(&mut self, direction: &str) -> Result<(), HostError>;
    fn send_bridge_response(&mut self, payload: &Value) -> Result<(), HostError>;
    /// Releases renderer/controller resources to reclaim memory during idle suspend.
    fn suspend_and_release(&mut self);
    /// Closes the backend permanently.
    fn close(&mut self);
}

/// Factory creating platform `WebBackend` instances on demand.
pub trait WebBackendFactory: Send + Sync {
    fn create(&self, config: BackendLaunchConfig) -> Result<Box<dyn WebBackend>, HostError>;
}

/// Host abstraction for protected cloud sign-in (injected for side-effect-free tests).
pub trait CloudLoginHost: Send + Sync {
    fn authorize(&self, provider: CloudProvider)
        -> Result<Option<CloudAuthorizationResult>, HostError>;
}

/// Read-only snapshot describing a managed instance's current state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstanceSnapshot {
    pub key: InstanceKey,
    pub surface_kind: SurfaceKind,
    pub state: SurfaceState,
    pub source: Url,
    pub active: bool,
    pub pinned: bool,
    pub active_operations: Vec<String>,
    pub has_live_backend: bool,
    pub open_external: bool,
    pub privileges: WebPrivileges,
    pub suspend_count: u64,
    pub resume_count: u64,
    pub last_message: String,
}

impl InstanceSnapshot {
    /// Returns true if this instance is preserved from idle suspension.
    pub fn is_retained(&self) -> bool {
        self.active || self.pinned || !self.active_operations.is_empty()
    }
}

struct ManagedInstance {
    key: InstanceKey,
    surface_kind: SurfaceKind,
    source: Url,
    origin_policy: OriginPolicy,
    privileges: WebPrivileges,
    open_external: bool,
    privacy: PrivacyBoundary,
    state: SurfaceState,
    active: bool,
    pinned: bool,
    active_operations: BTreeSet<String>,
    bounds: Option<HostBounds>,
    backend: Option<Box<dyn WebBackend>>,
    idle_since: Option<Instant>,
    manual_navigation_enabled: bool,
    suspend_count: u64,
    resume_count: u64,
    last_message: String,
}

impl ManagedInstance {
    fn is_retained(&self) -> bool {
        self.active || self.pinned || !self.active_operations.is_empty()
    }

    fn update_idle_clock(&mut self, now: Instant) {
        if self.is_retained() || self.backend.is_none() {
            self.idle_since = None;
        } else if self.idle_since.is_none() {
            self.idle_since = Some(now);
        }
    }

    fn snapshot(&self) -> InstanceSnapshot {
        InstanceSnapshot {
            key: self.key.clone(),
            surface_kind: self.surface_kind,
            state: self.state,
            source: self.source.clone(),
            active: self.active,
            pinned: self.pinned,
            active_operations: self.active_operations.iter().cloned().collect(),
            has_live_backend: self.backend.is_some(),
            open_external: self.open_external,
            privileges: self.privileges,
            suspend_count: self.suspend_count,
            resume_count: self.resume_count,
            last_message: self.last_message.clone(),
        }
    }

    fn launch_config(&self) -> BackendLaunchConfig {
        BackendLaunchConfig {
            key: self.key.clone(),
            surface_kind: self.surface_kind,
            source: self.source.clone(),
            origin_policy: self.origin_policy.clone(),
            privileges: self.privileges,
            privacy: self.privacy.clone(),
            active: self.active,
            bounds: self.bounds,
        }
    }
}

/// Manages on-demand web panel instances, privilege enforcement, quick-panel external fallback,
/// safe teardown, and 60-second idle suspend/release.
pub struct WebHostManager<F, L, C = SystemClock> {
    factory: F,
    launcher: L,
    clock: C,
    idle_suspend_after: Duration,
    pid: u32,
    instances: BTreeMap<InstanceKey, ManagedInstance>,
    events: Vec<(InstanceKey, HostEvent)>,
}

impl<F, L, C> WebHostManager<F, L, C>
where
    F: WebBackendFactory,
    L: ExternalUrlLauncher,
    C: Clock,
{
    pub fn new(factory: F, launcher: L, clock: C) -> Self {
        Self::with_idle_timeout(factory, launcher, clock, DEFAULT_IDLE_SUSPEND_AFTER)
    }

    pub fn with_idle_timeout(
        factory: F,
        launcher: L,
        clock: C,
        idle_suspend_after: Duration,
    ) -> Self {
        Self {
            factory,
            launcher,
            clock,
            idle_suspend_after,
            pid: std::process::id(),
            instances: BTreeMap::new(),
            events: Vec::new(),
        }
    }

    pub fn idle_suspend_after(&self) -> Duration {
        self.idle_suspend_after
    }

    /// Opens a new web surface instance (or returns the existing snapshot if already open).
    pub fn open(&mut self, request: SurfaceRequest) -> Result<InstanceSnapshot, HostError> {
        let key = request.key.clone();
        if let Some(existing) = self.instances.get(&key) {
            return Ok(existing.snapshot());
        }
        let privileges = request.privileges.effective_for(request.surface_kind);
        if !request
            .origin_policy
            .is_navigation_allowed(&request.source, false)
        {
            return Err(request.origin_policy.reject_error(request.source.as_str()));
        }

        let now = self.clock.now();
        let mut instance = ManagedInstance {
            key: key.clone(),
            surface_kind: request.surface_kind,
            source: request.source,
            origin_policy: request.origin_policy,
            privileges,
            open_external: request.open_external,
            privacy: request.privacy,
            state: SurfaceState::Loading,
            active: request.initial_active,
            pinned: request.pinned,
            active_operations: BTreeSet::new(),
            bounds: None,
            backend: None,
            idle_since: None,
            manual_navigation_enabled: false,
            suspend_count: 0,
            resume_count: 0,
            last_message: String::new(),
        };

        if instance.active || instance.pinned {
            match self.factory.create(instance.launch_config()) {
                Ok(backend) => {
                    instance.backend = Some(backend);
                    instance.state = SurfaceState::Loading;
                    self.push_state(&key, SurfaceState::Loading, "", "backend-created");
                }
                Err(err) => {
                    let state = if matches!(err, HostError::Unavailable(_)) {
                        SurfaceState::Unavailable
                    } else {
                        SurfaceState::Failed
                    };
                    instance.state = state;
                    instance.last_message = err.message();
                    self.push_state(&key, state, &err.message(), err.phase());
                    let snap = instance.snapshot();
                    self.instances.insert(key, instance);
                    return Ok(snap);
                }
            }
        } else {
            instance.state = SurfaceState::Suspended;
            instance.last_message = "Deferred until activated.".to_owned();
            self.push_state(&key, SurfaceState::Suspended, &instance.last_message, "deferred");
        }

        instance.update_idle_clock(now);
        let snap = instance.snapshot();
        self.instances.insert(key, instance);
        Ok(snap)
    }

    pub fn get(&self, key: &InstanceKey) -> Option<InstanceSnapshot> {
        self.instances.get(key).map(ManagedInstance::snapshot)
    }

    pub fn list(&self) -> Vec<InstanceSnapshot> {
        self.instances
            .values()
            .map(ManagedInstance::snapshot)
            .collect()
    }

    pub fn report_backend_state(
        &mut self,
        key: &InstanceKey,
        state: SurfaceState,
        message: &str,
        phase: &str,
    ) -> Result<InstanceSnapshot, HostError> {
        let safe = redact_secrets(message);
        let inst = self.instance_mut(key)?;
        inst.state = state;
        inst.last_message = safe.clone();
        let snap = inst.snapshot();
        self.push_state(key, state, &safe, phase);
        Ok(snap)
    }

    pub fn set_active(
        &mut self,
        key: &InstanceKey,
        active: bool,
    ) -> Result<InstanceSnapshot, HostError> {
        let now = self.clock.now();
        let needs_resume = {
            let inst = self.instance_mut(key)?;
            if inst.active == active {
                return Ok(inst.snapshot());
            }
            inst.active = active;
            if active {
                inst.idle_since = None;
                inst.backend.is_none()
            } else {
                if let Some(backend) = inst.backend.as_mut() {
                    let _ = backend.set_active(false);
                }
                inst.update_idle_clock(now);
                false
            }
        };

        if needs_resume {
            self.resume_backend(key)?;
        } else if active {
            let inst = self.instance_mut(key)?;
            if let Some(backend) = inst.backend.as_mut() {
                backend.set_active(true)?;
            }
        }
        Ok(self.instances[key].snapshot())
    }

    pub fn set_pinned(
        &mut self,
        key: &InstanceKey,
        pinned: bool,
    ) -> Result<InstanceSnapshot, HostError> {
        let now = self.clock.now();
        let inst = self.instance_mut(key)?;
        inst.pinned = pinned;
        if pinned {
            inst.idle_since = None;
        } else {
            inst.update_idle_clock(now);
        }
        Ok(inst.snapshot())
    }

    pub fn set_operation_active(
        &mut self,
        key: &InstanceKey,
        operation_id: &str,
        active: bool,
    ) -> Result<InstanceSnapshot, HostError> {
        if operation_id.trim().is_empty() {
            return Err(HostError::invalid_argument("operationId must not be empty."));
        }
        let now = self.clock.now();
        let inst = self.instance_mut(key)?;
        if active {
            inst.active_operations.insert(operation_id.to_owned());
            inst.idle_since = None;
        } else {
            inst.active_operations.remove(operation_id);
            inst.update_idle_clock(now);
        }
        Ok(inst.snapshot())
    }

    pub fn record_activity(&mut self, key: &InstanceKey) -> Result<(), HostError> {
        let now = self.clock.now();
        let inst = self.instance_mut(key)?;
        if inst.backend.is_some() && !inst.is_retained() {
            inst.idle_since = Some(now);
        }
        Ok(())
    }

    pub fn navigate(
        &mut self,
        key: &InstanceKey,
        raw_source: &str,
    ) -> Result<InstanceSnapshot, HostError> {
        let target = parse_supported_web_uri(raw_source)?;
        let (manual_allowed, in_allowlist) = {
            let inst = self.instance_mut(key)?;
            let in_allowlist = inst.origin_policy.is_bridge_origin_allowed(&target);
            let manual_allowed = inst.privileges.manual_navigation
                && matches!(target.scheme(), "http" | "https");
            if !in_allowlist && !manual_allowed {
                return Err(inst.origin_policy.reject_error(target.as_str()));
            }
            (manual_allowed, in_allowlist)
        };

        let needs_resume = {
            let inst = self.instance_mut(key)?;
            inst.source = target.clone();
            inst.manual_navigation_enabled = !in_allowlist && manual_allowed;
            inst.backend.is_none()
        };

        if needs_resume {
            self.resume_backend(key)?;
        } else {
            let inst = self.instance_mut(key)?;
            inst.state = SurfaceState::Loading;
            if let Some(backend) = inst.backend.as_mut() {
                backend.navigate(&target)?;
            }
            self.push_state(key, SurfaceState::Loading, "", "navigate");
        }
        Ok(self.instances[key].snapshot())
    }

    pub fn reload(&mut self, key: &InstanceKey) -> Result<InstanceSnapshot, HostError> {
        let needs_resume = self.instance_mut(key)?.backend.is_none();
        if needs_resume {
            self.resume_backend(key)?;
        } else {
            let inst = self.instance_mut(key)?;
            inst.state = SurfaceState::Loading;
            if let Some(backend) = inst.backend.as_mut() {
                backend.reload()?;
            }
            self.push_state(key, SurfaceState::Loading, "", "reload");
        }
        Ok(self.instances[key].snapshot())
    }

    pub fn apply_bounds(
        &mut self,
        key: &InstanceKey,
        bounds: HostBounds,
    ) -> Result<(), HostError> {
        let clamped = bounds.clamped();
        let inst = self.instance_mut(key)?;
        inst.bounds = Some(clamped);
        if let Some(backend) = inst.backend.as_mut() {
            backend.apply_bounds(clamped)?;
        }
        Ok(())
    }

    pub fn focus(&mut self, key: &InstanceKey, direction: &str) -> Result<(), HostError> {
        let inst = self.instance_mut(key)?;
        if let Some(backend) = inst.backend.as_mut() {
            backend.focus(direction)?;
        }
        Ok(())
    }

    pub fn send_bridge_response(
        &mut self,
        key: &InstanceKey,
        payload: &Value,
    ) -> Result<(), HostError> {
        let inst = self.instance_mut(key)?;
        if !inst.privileges.bridge {
            return Err(HostError::privilege_denied(
                "Bridge privilege is not opted in for this web surface.",
            ));
        }
        if let Some(backend) = inst.backend.as_mut() {
            backend.send_bridge_response(payload)?;
        }
        Ok(())
    }

    /// Manually suspends and releases an instance unless it is pinned or has active operations.
    pub fn suspend(&mut self, key: &InstanceKey) -> Result<bool, HostError> {
        let (should_suspend, reason) = {
            let inst = self.instance_mut(key)?;
            if inst.backend.is_none() {
                return Ok(false);
            }
            if inst.pinned {
                (false, "pinned")
            } else if !inst.active_operations.is_empty() {
                (false, "active-operation")
            } else if inst.active {
                (false, "active-foreground")
            } else {
                (true, "manual-suspend")
            }
        };
        if !should_suspend {
            return Err(HostError::policy_violation(format!(
                "Cannot suspend instance while retained ({reason})."
            )));
        }
        self.suspend_inner(key, reason);
        Ok(true)
    }

    /// Forces backend recreation for a previously suspended instance.
    pub fn resume(&mut self, key: &InstanceKey) -> Result<InstanceSnapshot, HostError> {
        let needs_resume = self.instance_mut(key)?.backend.is_none();
        if needs_resume {
            self.resume_backend(key)?;
        }
        Ok(self.instances[key].snapshot())
    }

    /// Opens the panel's current URL in the OS browser — permitted ONLY for quick panels
    /// with `open_external == true` and credential-free HTTP(S) URLs.
    pub fn open_external_fallback(&mut self, key: &InstanceKey) -> Result<Url, HostError> {
        let target = {
            let inst = self.instance_mut(key)?;
            ExternalFallbackPolicy::evaluate(inst.surface_kind, inst.open_external, &inst.source)?
        };
        self.launcher.open(&target)?;
        Ok(target)
    }

    /// Suspends and releases every idle, unpinned, operation-free instance whose idle duration
    /// has reached `idle_suspend_after` (default: 60 seconds).
    pub fn sweep_idle(&mut self) -> Vec<InstanceKey> {
        let now = self.clock.now();
        let due: Vec<InstanceKey> = self
            .instances
            .iter()
            .filter_map(|(key, inst)| {
                if inst.backend.is_none() || inst.is_retained() {
                    return None;
                }
                let idle_since = inst.idle_since?;
                if now.saturating_duration_since(idle_since) >= self.idle_suspend_after {
                    Some(key.clone())
                } else {
                    None
                }
            })
            .collect();

        for key in &due {
            self.suspend_inner(key, "idle-suspended");
        }
        due
    }

    /// Returns how long until the next idle suspension is due so callers can sleep with
    /// zero polling CPU usage.
    pub fn next_idle_deadline(&self) -> Option<Duration> {
        let now = self.clock.now();
        self.instances
            .values()
            .filter_map(|inst| {
                if inst.backend.is_none() || inst.is_retained() {
                    return None;
                }
                let idle_since = inst.idle_since?;
                let elapsed = now.saturating_duration_since(idle_since);
                Some(self.idle_suspend_after.saturating_sub(elapsed))
            })
            .min()
    }

    pub fn close(&mut self, key: &InstanceKey) -> Result<(), HostError> {
        let Some(mut inst) = self.instances.remove(key) else {
            return Err(HostError::instance_not_found("Web surface instance not found."));
        };
        if let Some(mut backend) = inst.backend.take() {
            backend.close();
        }
        Ok(())
    }

    pub fn close_all(&mut self) {
        let mut drained = std::mem::take(&mut self.instances);
        for inst in drained.values_mut() {
            if let Some(mut backend) = inst.backend.take() {
                backend.close();
            }
        }
    }

    pub fn drain_events(&mut self) -> Vec<(InstanceKey, HostEvent)> {
        std::mem::take(&mut self.events)
    }

    pub fn authorize_cloud<H: CloudLoginHost>(
        &self,
        host: &H,
        provider: CloudProvider,
    ) -> Result<Option<CloudAuthorizationResult>, HostError> {
        let result = host.authorize(provider)?;
        if let Some(ref res) = result {
            res.validate_for(provider)?;
        }
        Ok(result)
    }

    fn suspend_inner(&mut self, key: &InstanceKey, phase: &str) {
        if let Some(inst) = self.instances.get_mut(key) {
            if let Some(mut backend) = inst.backend.take() {
                backend.suspend_and_release();
            }
            inst.idle_since = None;
            inst.state = SurfaceState::Suspended;
            inst.suspend_count += 1;
            inst.last_message = "Suspended after idle period to release resources.".to_owned();
            let msg = inst.last_message.clone();
            self.push_state(key, SurfaceState::Suspended, &msg, phase);
        }
    }

    fn resume_backend(&mut self, key: &InstanceKey) -> Result<(), HostError> {
        let config = self.instance_mut(key)?.launch_config();
        match self.factory.create(config) {
            Ok(backend) => {
                let now = self.clock.now();
                let inst = self.instance_mut(key)?;
                inst.backend = Some(backend);
                inst.state = SurfaceState::Loading;
                inst.resume_count += 1;
                inst.last_message.clear();
                inst.update_idle_clock(now);
                self.push_state(key, SurfaceState::Loading, "", "resumed");
                Ok(())
            }
            Err(err) => {
                let state = if matches!(err, HostError::Unavailable(_)) {
                    SurfaceState::Unavailable
                } else {
                    SurfaceState::Failed
                };
                let msg = err.message();
                let phase = err.phase();
                let inst = self.instance_mut(key)?;
                inst.state = state;
                inst.last_message = msg.clone();
                self.push_state(key, state, &msg, phase);
                Err(err)
            }
        }
    }

    fn instance_mut(&mut self, key: &InstanceKey) -> Result<&mut ManagedInstance, HostError> {
        self.instances
            .get_mut(key)
            .ok_or_else(|| HostError::instance_not_found("Web surface instance not found."))
    }

    fn push_state(&mut self, key: &InstanceKey, state: SurfaceState, message: &str, phase: &str) {
        self.events
            .push((key.clone(), HostEvent::state(self.pid, state, message, phase)));
    }
}

impl<F, L, C> Drop for WebHostManager<F, L, C> {
    fn drop(&mut self) {
        let mut drained = std::mem::take(&mut self.instances);
        for inst in drained.values_mut() {
            if let Some(mut backend) = inst.backend.take() {
                backend.close();
            }
        }
    }
}
