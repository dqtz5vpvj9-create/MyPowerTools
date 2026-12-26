//! Native macOS global hotkey binding synchronizer over `mpt_macos::MacGlobalHotkeyService`.
//!
//! # Threading model & main-thread requirement
//! `mpt_macos::MacGlobalHotkeyService` spawns and owns a dedicated Carbon event-queue thread
//! (`"mpt-macos-hotkey-loop"`) that initializes its thread queue via `GetCurrentEventQueue()`,
//! installs the Carbon handler on `GetEventDispatcherTarget()`, registers hotkeys with
//! `RegisterEventHotKey`, and blocks in `ReceiveNextEvent`. It therefore does **not** require
//! calling [`sync`] on the process main thread; callers can spawn it directly with
//! `tokio::spawn(crate::mac_hotkeys::sync(core.clone()))` in both headless Core mode and
//! alongside `mpt_macos::run_tray_with_tokio`.
//!
//! All blocking service calls (`start`, `register`, `unregister`, `shutdown`/`drop`) are
//! executed inside `tokio::task::spawn_blocking` so they never stall Tokio worker threads.
//! The press callback executes on the Carbon event-queue thread, so it only resolves
//! `native_id -> logical_id` under a short `parking_lot::Mutex`, releases the lock, and
//! forwards the logical action ID to `core.tray_action`.
//!
//! # Carbon / AppKit caveat
//! Mirroring legacy `MyPowerTools.Platform.Mac/MacGlobalHotkeyService.cs`, `mpt-macos` targets
//! `GetEventDispatcherTarget()` from its dedicated queue thread. Real macOS hardware acceptance
//! must confirm Carbon hotkey delivery when `NSApplication` owns the main thread; if main-thread
//! dispatcher registration is ever required instead, that change belongs in `mpt-macos`.
//!
//! # Parent hookup notes
//! - In `desktop/apps/core/src/lib.rs`, declare `#[cfg(target_os = "macos")] mod mac_hotkeys;`
//!   (unconditional `mod mac_hotkeys;` also compiles cleanly on non-macOS hosts).
//! - In `desktop/apps/core/src/runtime.rs` (`Core::serve`), spawn
//!   `crate::mac_hotkeys::sync(self.clone())` under `#[cfg(target_os = "macos")]` when
//!   `self.native` is true. Cancelling `core.cancellation()` drains and releases all bindings.
//! - In `desktop/apps/core/src/persistence.rs` (`module_state`), notifying
//!   `self.bindings_changed.notify_one()` on module enable/disable lets global shortcuts
//!   unregister or rebind immediately without polling.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use mpt_protocol::host::RuntimeHotkeyDiagnostics;
use parking_lot::Mutex;
use serde_json::Value;

/// Synchronizes global macOS hotkeys with `core.store` and `core.catalog`.
///
/// Spawn with `tokio::spawn(crate::mac_hotkeys::sync(core.clone()))`.
///
/// - Does not require the process main thread (see module-level docs for the Carbon caveat).
/// - Performs an immediate initial sync, then waits on `core.bindings_changed` and
///   `core.shutdown` with zero polling.
/// - Disables/unregisters removed, disabled, unbound, and module-disabled bindings.
/// - Reports per-binding diagnostics into `core.hotkeys`.
/// - Releases all registered hotkeys and clears `core.hotkeys` on shutdown.
#[cfg(target_os = "macos")]
pub(crate) async fn sync(core: crate::Core) {
    if core.shutdown.is_cancelled() {
        return;
    }

    let dispatch = Arc::new(Mutex::new(HashMap::<String, String>::new()));
    let dispatch_cb = Arc::clone(&dispatch);
    let action_core = core.clone();
    let handle=tokio::runtime::Handle::current();

    let started = tokio::task::spawn_blocking(move || {
        mpt_macos::MacGlobalHotkeyService::start(move |invocation| {
            // Release the dispatch-map lock before invoking `tray_action` so the Carbon
            // event-queue thread never holds locks across event publishing or launches.
            let logical_id = dispatch_cb
                .lock()
                .get(&invocation.id.to_ascii_lowercase())
                .cloned();
            if let Some(id) = logical_id {
                action_core.handle_native_hotkey(&id,&handle);
            }
        })
    })
    .await;

    let service = match started {
        Ok(Ok(service)) => service,
        Ok(Err(err)) => {
            report_startup_failure(&core, &format!("macOS global hotkeys unavailable: {err}"))
                .await;
            return;
        }
        Err(join_err) => {
            report_startup_failure(
                &core,
                &format!("macOS global hotkey startup task failed: {join_err}"),
            )
            .await;
            return;
        }
    };

    let syncer = MacHotkeySync::new(macos_backend::MacosHotkeyBackend::new(service), dispatch);
    run_sync_loop(core, syncer, read_store_snapshot, "macos").await;
}

/// Non-macOS no-op so an unconditional `mod mac_hotkeys;` hookup compiles without touching
/// Windows/Linux hotkeys or `core.hotkeys`.
#[cfg(not(target_os = "macos"))]
pub(crate) async fn sync(core: crate::Core) {
    let _ = core;
}

#[cfg(target_os = "macos")]
async fn report_startup_failure(core: &crate::Core, message: &str) {
    core.logs.log("runner", "error", message);
    let core_read = core.clone();
    let msg = message.to_owned();
    let fallback_rows = tokio::task::spawn_blocking(move || {
        read_store_snapshot(&core_read)
            .ok()
            .map(|(config, disabled_modules)| {
                let desired = parse_desired_bindings(&config, &disabled_modules, "macos");
                startup_failure_diagnostics(desired, &msg)
            })
    })
    .await
    .ok()
    .flatten();
    if let Some(rows) = fallback_rows {
        *core.hotkeys.write() = rows;
    }
}

#[cfg(target_os = "macos")]
mod macos_backend {
    use mpt_macos::{HotkeyRegistration, MacGlobalHotkeyService, MacHotkeyGesture};

    use super::{HotkeyBackend, HotkeyOpResult};

    pub struct MacosHotkeyBackend {
        service: MacGlobalHotkeyService,
    }

    impl MacosHotkeyBackend {
        pub fn new(service: MacGlobalHotkeyService) -> Self {
            Self { service }
        }
    }

    impl HotkeyBackend for MacosHotkeyBackend {
        fn normalize_gesture(&self, gesture: &str) -> Result<String, String> {
            MacHotkeyGesture::parse(gesture)
                .map(|parsed| parsed.normalized)
                .map_err(|err| err.to_string())
        }

        fn register(
            &mut self,
            native_id: &str,
            gesture: &str,
            scope: &str,
            reason: &str,
        ) -> HotkeyOpResult {
            let res = self
                .service
                .register(HotkeyRegistration::new(native_id, gesture, scope, reason));
            HotkeyOpResult {
                success: res.success,
                state: res.state,
                message: res.message,
            }
        }

        fn unregister(&mut self, native_id: &str) -> HotkeyOpResult {
            let res = self.service.unregister(native_id);
            HotkeyOpResult {
                success: res.success,
                state: res.state,
                message: res.message,
            }
        }

        fn shutdown(&mut self) {
            self.service.shutdown();
        }
    }
}

#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
struct HotkeyOpResult {
    success: bool,
    state: String,
    message: String,
}

#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
trait HotkeyBackend {
    fn normalize_gesture(&self, gesture: &str) -> Result<String, String>;
    fn register(
        &mut self,
        native_id: &str,
        gesture: &str,
        scope: &str,
        reason: &str,
    ) -> HotkeyOpResult;
    fn unregister(&mut self, native_id: &str) -> HotkeyOpResult;
    fn shutdown(&mut self);
}

#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
struct DesiredBinding {
    id: String,
    module_id: String,
    command_id: String,
    gesture: String,
    default_gesture: String,
    is_default: bool,
    scope: String,
    reason: String,
    disabled: bool,
    disabled_reason: Option<String>,
}

#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
#[derive(Debug, Clone)]
struct PlannedBinding {
    id_key: String,
    binding: DesiredBinding,
    normalized_gesture: String,
    gesture_key: String,
}

#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
#[derive(Debug, Clone)]
struct ActiveBinding {
    binding: DesiredBinding,
    native_id: String,
    active_gesture: String,
    gesture_key: String,
    last_message: String,
}

#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
struct MacHotkeySync<B: HotkeyBackend> {
    backend: B,
    active: BTreeMap<String, ActiveBinding>,
    dispatch: Arc<Mutex<HashMap<String, String>>>,
    next_seq: u64,
    shut_down: bool,
}

#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
impl<B: HotkeyBackend> MacHotkeySync<B> {
    fn new(backend: B, dispatch: Arc<Mutex<HashMap<String, String>>>) -> Self {
        Self {
            backend,
            active: BTreeMap::new(),
            dispatch,
            next_seq: 0,
            shut_down: false,
        }
    }

    fn sync_bindings(&mut self, desired_rows: Vec<DesiredBinding>) -> Vec<RuntimeHotkeyDiagnostics> {
        if self.shut_down {
            return Vec::new();
        }

        let mut disabled_or_unbound = Vec::new();
        let mut valid_candidates = Vec::new();
        let mut invalid_candidates = Vec::new();

        for binding in desired_rows {
            if binding.disabled || binding.gesture.trim().is_empty() {
                disabled_or_unbound.push(binding);
                continue;
            }
            match self.backend.normalize_gesture(&binding.gesture) {
                Ok(normalized) => {
                    let gesture_key = normalized.to_ascii_lowercase();
                    valid_candidates.push(PlannedBinding {
                        id_key: binding.id.to_ascii_lowercase(),
                        binding,
                        normalized_gesture: normalized,
                        gesture_key,
                    });
                }
                Err(err) => invalid_candidates.push((binding, err)),
            }
        }

        // Explicit user overrides win over shipped defaults; ties break by lowercase action ID.
        valid_candidates.sort_by(|a, b| {
            a.binding
                .is_default
                .cmp(&b.binding.is_default)
                .then_with(|| a.id_key.cmp(&b.id_key))
        });

        let mut seen_ids = HashSet::new();
        let mut winners_by_gesture: HashMap<String, String> = HashMap::new();
        let mut desired_active = Vec::new();
        let mut losers: Vec<(DesiredBinding, String)> = Vec::new();
        let mut duplicate_id_diags: Vec<RuntimeHotkeyDiagnostics> = Vec::new();

        for candidate in valid_candidates {
            if seen_ids.contains(&candidate.id_key) {
                duplicate_id_diags.push(diagnostic(
                    &candidate.binding,
                    &candidate.normalized_gesture,
                    "conflict",
                    "Duplicate binding id; only the highest-priority entry is registered."
                        .to_owned(),
                ));
                continue;
            }
            seen_ids.insert(candidate.id_key.clone());

            if let Some(winner_id) = winners_by_gesture.get(&candidate.gesture_key) {
                losers.push((
                    candidate.binding,
                    format!("Same gesture as {winner_id}; only that binding is registered."),
                ));
                continue;
            }

            winners_by_gesture.insert(candidate.gesture_key.clone(), candidate.binding.id.clone());
            desired_active.push(candidate);
        }

        // Deduplicate invalid candidates against already-claimed IDs while preserving any
        // currently active binding for an invalid rebind (handled as `kept-previous` below).
        let mut unique_invalid = Vec::new();
        for (binding, err) in invalid_candidates {
            let id_key = binding.id.to_ascii_lowercase();
            if seen_ids.insert(id_key.clone()) {
                unique_invalid.push((id_key, binding, err));
            }
        }

        let mut desired_keys: HashSet<String> =
            desired_active.iter().map(|p| p.id_key.clone()).collect();
        for (id_key, _, _) in &unique_invalid {
            desired_keys.insert(id_key.clone());
        }

        // Phase 1: unregister removed, disabled, unbound, and conflict-loser bindings first
        // so their gestures are immediately available to remaining bindings.
        let mut to_remove: Vec<String> = self
            .active
            .keys()
            .filter(|id_key| !desired_keys.contains(*id_key))
            .cloned()
            .collect();
        to_remove.sort();

        let mut unregister_failed: HashMap<String, String> = HashMap::new();
        for old_key in to_remove {
            let Some(old_native_id) = self.active.get(&old_key).map(|a| a.native_id.clone()) else {
                continue;
            };
            let res = self.backend.unregister(&old_native_id);
            if res.success || res.state == "not-registered" {
                self.active.remove(&old_key);
                self.dispatch
                    .lock()
                    .remove(&old_native_id.to_ascii_lowercase());
            } else {
                unregister_failed.insert(old_key, res.message);
            }
        }

        // Phase 2: keep unchanged bindings active and queue new or changed bindings.
        let mut diag_by_id: BTreeMap<String, RuntimeHotkeyDiagnostics> = BTreeMap::new();
        let mut pending = Vec::new();
        for planned in desired_active {
            if let Some(existing) = self.active.get_mut(&planned.id_key)
                && existing.gesture_key == planned.gesture_key
            {
                existing.binding = planned.binding;
                diag_by_id.insert(
                    planned.id_key,
                    diagnostic(
                        &existing.binding,
                        &existing.active_gesture,
                        "active",
                        existing.last_message.clone(),
                    ),
                );
                continue;
            }
            pending.push(planned);
        }

        // Phase 3: apply new/changed bindings whose target gesture is currently free.
        // Repeating while progress is made resolves handoff chains with zero downtime.
        loop {
            let mut deferred = Vec::new();
            let mut made_progress = false;
            for item in pending {
                if self
                    .find_gesture_holder(&item.gesture_key, &item.id_key)
                    .is_some()
                {
                    deferred.push(item);
                    continue;
                }
                if self.apply_binding(item, &mut diag_by_id) {
                    made_progress = true;
                }
            }
            if deferred.is_empty() || !made_progress {
                pending = deferred;
                break;
            }
            pending = deferred;
        }

        // Phase 3b: peel off any binding blocked by a holder that is NOT itself changing
        // (for example, an `unregister-failed` entry or a failed chain head). Only pure
        // cycles of changing bindings (such as A: G1->G2, B: G2->G1) remain for swap.
        if !pending.is_empty() {
            loop {
                let pending_keys: HashSet<String> =
                    pending.iter().map(|p| p.id_key.clone()).collect();
                let mut blocked_externally = Vec::new();
                let mut cycle_candidates = Vec::new();
                for item in pending {
                    match self.find_gesture_holder(&item.gesture_key, &item.id_key) {
                        Some(holder) if !pending_keys.contains(&holder) => {
                            blocked_externally.push(item);
                        }
                        None => blocked_externally.push(item),
                        Some(_) => cycle_candidates.push(item),
                    }
                }
                if blocked_externally.is_empty() {
                    pending = cycle_candidates;
                    break;
                }
                for item in blocked_externally {
                    let _ = self.apply_binding(item, &mut diag_by_id);
                }
                pending = cycle_candidates;
            }
        }

        if !pending.is_empty() {
            self.resolve_cycle(pending, &mut diag_by_id);
        }

        // Phase 4: report invalid candidates (keeping any previous valid binding alive).
        for (id_key, binding, err) in unique_invalid {
            if let Some(existing) = self.active.get(&id_key) {
                diag_by_id.insert(
                    id_key,
                    diagnostic(
                        &binding,
                        &existing.active_gesture,
                        "kept-previous",
                        format!("{err} The previous gesture is still active."),
                    ),
                );
            } else {
                diag_by_id.insert(
                    id_key,
                    diagnostic(&binding, &binding.gesture, "validation-failed", err),
                );
            }
        }

        // Phase 5: report losers, disabled/unbound entries, and leftover unregister failures.
        for (loser, reason) in losers {
            let id_key = loser.id.to_ascii_lowercase();
            if let Some(err) = unregister_failed.remove(&id_key) {
                let gesture = self
                    .active
                    .get(&id_key)
                    .map(|a| a.active_gesture.as_str())
                    .unwrap_or(&loser.gesture);
                diag_by_id.insert(id_key, diagnostic(&loser, gesture, "unregister-failed", err));
            } else {
                diag_by_id
                    .entry(id_key)
                    .or_insert_with(|| diagnostic(&loser, &loser.gesture, "conflict", reason));
            }
        }

        for binding in disabled_or_unbound {
            let id_key = binding.id.to_ascii_lowercase();
            if let Some(err) = unregister_failed.remove(&id_key) {
                let gesture = self
                    .active
                    .get(&id_key)
                    .map(|a| a.active_gesture.as_str())
                    .unwrap_or(&binding.gesture);
                diag_by_id.insert(
                    id_key,
                    diagnostic(&binding, gesture, "unregister-failed", err),
                );
            } else if binding.disabled {
                let msg = binding
                    .disabled_reason
                    .clone()
                    .unwrap_or_else(|| "Shortcut is disabled.".to_owned());
                diag_by_id
                    .entry(id_key)
                    .or_insert_with(|| diagnostic(&binding, &binding.gesture, "disabled", msg));
            } else if !binding.is_default {
                diag_by_id.entry(id_key).or_insert_with(|| {
                    diagnostic(
                        &binding,
                        "",
                        "unbound",
                        "No gesture assigned for this platform.".to_owned(),
                    )
                });
            }
        }

        for (id_key, err) in unregister_failed {
            if let Some(old) = self.active.get(&id_key) {
                diag_by_id.insert(
                    id_key,
                    diagnostic(&old.binding, &old.active_gesture, "unregister-failed", err),
                );
            }
        }

        let mut rows: Vec<RuntimeHotkeyDiagnostics> = diag_by_id.into_values().collect();
        rows.extend(duplicate_id_diags);
        rows.sort_by(|a, b| {
            a.id.to_ascii_lowercase()
                .cmp(&b.id.to_ascii_lowercase())
                .then_with(|| a.state.cmp(&b.state))
        });
        rows
    }

    /// Releases all registered hotkeys and clears the dispatch map. Idempotent.
    fn shutdown(&mut self) {
        if self.shut_down {
            return;
        }
        self.shut_down = true;
        self.active.clear();
        self.dispatch.lock().clear();
        self.backend.shutdown();
    }

    fn allocate_native_id(&mut self, logical_id: &str) -> String {
        loop {
            self.next_seq = self.next_seq.wrapping_add(1).max(1);
            let candidate = format!("{logical_id}--r{}", self.next_seq);
            let key = candidate.to_ascii_lowercase();
            if !self.dispatch.lock().contains_key(&key) {
                return candidate;
            }
        }
    }

    fn find_gesture_holder(&self, gesture_key: &str, exclude_id_key: &str) -> Option<String> {
        self.active.iter().find_map(|(id_key, entry)| {
            if id_key != exclude_id_key && entry.gesture_key == gesture_key {
                Some(id_key.clone())
            } else {
                None
            }
        })
    }

    /// Registers the new binding before unregistering the previous handle so a failed rebind
    /// never drops the working hotkey.
    fn apply_binding(
        &mut self,
        planned: PlannedBinding,
        diag_by_id: &mut BTreeMap<String, RuntimeHotkeyDiagnostics>,
    ) -> bool {
        let existing = self.active.get(&planned.id_key).cloned();
        let new_native_id = self.allocate_native_id(&planned.binding.id);
        let new_dispatch_key = new_native_id.to_ascii_lowercase();

        // Populate dispatch before calling `register` so an immediate press after OS
        // registration resolves cleanly to the logical action ID.
        self.dispatch
            .lock()
            .insert(new_dispatch_key.clone(), planned.binding.id.clone());

        let registered = self.backend.register(
            &new_native_id,
            &planned.normalized_gesture,
            &planned.binding.scope,
            &planned.binding.reason,
        );
        if !registered.success {
            self.dispatch.lock().remove(&new_dispatch_key);
            if let Some(old) = existing {
                diag_by_id.insert(
                    planned.id_key,
                    diagnostic(
                        &planned.binding,
                        &old.active_gesture,
                        "kept-previous",
                        format!("{} The previous gesture is still active.", registered.message),
                    ),
                );
            } else {
                diag_by_id.insert(
                    planned.id_key,
                    diagnostic(
                        &planned.binding,
                        &planned.normalized_gesture,
                        &registered.state,
                        registered.message,
                    ),
                );
            }
            return false;
        }

        if let Some(old) = existing {
            let removed = self.backend.unregister(&old.native_id);
            if !removed.success && removed.state != "not-registered" {
                let rollback = self.backend.unregister(&new_native_id);
                let message = if rollback.success || rollback.state == "not-registered" {
                    self.dispatch.lock().remove(&new_dispatch_key);
                    format!("{} The previous gesture is still active.", removed.message)
                } else {
                    format!(
                        "{} Rollback also failed: {}",
                        removed.message, rollback.message
                    )
                };
                diag_by_id.insert(
                    planned.id_key,
                    diagnostic(&planned.binding, &old.active_gesture, "kept-previous", message),
                );
                return false;
            }
            self.dispatch
                .lock()
                .remove(&old.native_id.to_ascii_lowercase());
        }

        diag_by_id.insert(
            planned.id_key.clone(),
            diagnostic(
                &planned.binding,
                &planned.normalized_gesture,
                "active",
                registered.message.clone(),
            ),
        );
        self.active.insert(
            planned.id_key,
            ActiveBinding {
                binding: planned.binding,
                native_id: new_native_id,
                active_gesture: planned.normalized_gesture,
                gesture_key: planned.gesture_key,
                last_message: registered.message,
            },
        );
        true
    }

    fn resolve_cycle(
        &mut self,
        cycle: Vec<PlannedBinding>,
        diag_by_id: &mut BTreeMap<String, RuntimeHotkeyDiagnostics>,
    ) {
        let mut freed: Vec<(PlannedBinding, ActiveBinding)> = Vec::new();
        for item in cycle {
            let Some(old) = self.active.get(&item.id_key).cloned() else {
                continue;
            };
            let removed = self.backend.unregister(&old.native_id);
            if removed.success || removed.state == "not-registered" {
                self.active.remove(&item.id_key);
                self.dispatch
                    .lock()
                    .remove(&old.native_id.to_ascii_lowercase());
                freed.push((item, old));
            } else {
                diag_by_id.insert(
                    item.id_key,
                    diagnostic(
                        &old.binding,
                        &old.active_gesture,
                        "unregister-failed",
                        removed.message,
                    ),
                );
            }
        }

        // If any participant could not be unregistered, restore bindings whose targets stay
        // blocked before attempting to claim new gestures.
        loop {
            let mut remaining = Vec::new();
            let mut rolled_back_any = false;
            for (item, old) in freed {
                if self
                    .find_gesture_holder(&item.gesture_key, &item.id_key)
                    .is_some()
                {
                    let reason = format!(
                        "Unable to acquire '{}' because its previous owner could not be unregistered.",
                        item.normalized_gesture
                    );
                    self.restore_previous(item, old, reason, "failed", diag_by_id);
                    rolled_back_any = true;
                } else {
                    remaining.push((item, old));
                }
            }
            freed = remaining;
            if !rolled_back_any || freed.is_empty() {
                break;
            }
        }

        for (item, old) in freed {
            if self
                .find_gesture_holder(&item.gesture_key, &item.id_key)
                .is_some()
            {
                let reason = format!(
                    "Unable to acquire '{}' because another binding restored it.",
                    item.normalized_gesture
                );
                self.restore_previous(item, old, reason, "conflict", diag_by_id);
                continue;
            }

            let new_native_id = self.allocate_native_id(&item.binding.id);
            let new_dispatch_key = new_native_id.to_ascii_lowercase();
            self.dispatch
                .lock()
                .insert(new_dispatch_key.clone(), item.binding.id.clone());

            let registered = self.backend.register(
                &new_native_id,
                &item.normalized_gesture,
                &item.binding.scope,
                &item.binding.reason,
            );
            if registered.success {
                diag_by_id.insert(
                    item.id_key.clone(),
                    diagnostic(
                        &item.binding,
                        &item.normalized_gesture,
                        "active",
                        registered.message.clone(),
                    ),
                );
                self.active.insert(
                    item.id_key,
                    ActiveBinding {
                        binding: item.binding,
                        native_id: new_native_id,
                        active_gesture: item.normalized_gesture,
                        gesture_key: item.gesture_key,
                        last_message: registered.message,
                    },
                );
            } else {
                self.dispatch.lock().remove(&new_dispatch_key);
                self.restore_previous(
                    item,
                    old,
                    registered.message,
                    &registered.state,
                    diag_by_id,
                );
            }
        }
    }

    fn restore_previous(
        &mut self,
        item: PlannedBinding,
        old: ActiveBinding,
        failure_message: String,
        failure_state: &str,
        diag_by_id: &mut BTreeMap<String, RuntimeHotkeyDiagnostics>,
    ) {
        let restore_native_id = self.allocate_native_id(&old.binding.id);
        let restore_dispatch_key = restore_native_id.to_ascii_lowercase();
        self.dispatch
            .lock()
            .insert(restore_dispatch_key.clone(), old.binding.id.clone());

        let restored = self.backend.register(
            &restore_native_id,
            &old.active_gesture,
            &old.binding.scope,
            &old.binding.reason,
        );
        if restored.success {
            diag_by_id.insert(
                item.id_key.clone(),
                diagnostic(
                    &item.binding,
                    &old.active_gesture,
                    "kept-previous",
                    format!("{failure_message} The previous gesture is still active."),
                ),
            );
            self.active.insert(
                item.id_key,
                ActiveBinding {
                    binding: old.binding,
                    native_id: restore_native_id,
                    active_gesture: old.active_gesture,
                    gesture_key: old.gesture_key,
                    last_message: restored.message,
                },
            );
        } else {
            self.dispatch.lock().remove(&restore_dispatch_key);
            diag_by_id.insert(
                item.id_key,
                diagnostic(
                    &item.binding,
                    &item.normalized_gesture,
                    failure_state,
                    format!(
                        "{failure_message} Restoring previous gesture '{}' also failed: {}",
                        old.active_gesture, restored.message
                    ),
                ),
            );
        }
    }
}

impl<B: HotkeyBackend> Drop for MacHotkeySync<B> {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
fn read_store_snapshot(core: &crate::Core) -> Result<(Value, HashSet<String>), String> {
    let mut config = crate::desktop::shortcuts(&core.store).map_err(|err| err.to_string())?;
    if (std::env::var("MPT_DISABLE_GLOBAL_HOTKEYS").as_deref() == Ok("1")
        || std::env::var("MPT_SKIP_DEV_HOTKEYS").as_deref() == Ok("1"))
        && let Some(rows) = config["shortcuts"].as_array_mut() {
        rows.retain(|row|row["isUser"]==true);
    }
    let disabled_modules = core.catalog.read().disabled.clone();
    Ok((config, disabled_modules))
}

#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
fn parse_desired_bindings(
    config: &Value,
    disabled_modules: &HashSet<String>,
    platform: &str,
) -> Vec<DesiredBinding> {
    let mut rows = Vec::new();
    for v in config["shortcuts"].as_array().into_iter().flatten() {
        let scope = v["scope"].as_str().unwrap_or("tool").trim();
        if !scope.eq_ignore_ascii_case("global") {
            continue;
        }
        let Some(id) = v["id"].as_str().map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        let module_id = match v["toolId"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(tool_id) => crate::diagnostics::module(tool_id),
            None => "desktop".to_owned(),
        };
        let command_id = v["commandId"]
            .as_str()
            .or_else(|| v["command_id"].as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(id)
            .to_owned();
        let reason = v["title"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(id)
            .to_owned();
        let default_gesture = extract_platform_gesture(v.get("defaults"), None, platform);
        let gesture = extract_platform_gesture(v.get("bindings"), v.get("gesture"), platform);
        let is_disabled_flag = v["disabled"].as_bool().unwrap_or(false);
        let is_default = !is_disabled_flag
            && match (v.get("defaults"), v.get("bindings")) {
                (Some(defaults), Some(bindings)) => defaults == bindings,
                _ => true,
            };

        let (disabled, disabled_reason) = if disabled_modules.contains(&module_id) {
            (true, Some(format!("Module '{module_id}' is disabled.")))
        } else if is_disabled_flag {
            (true, Some("Shortcut is disabled.".to_owned()))
        } else {
            (false, None)
        };

        rows.push(DesiredBinding {
            id: id.to_owned(),
            module_id,
            command_id,
            gesture,
            default_gesture,
            is_default,
            scope: "global".to_owned(),
            reason,
            disabled,
            disabled_reason,
        });
    }
    rows
}

#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
fn extract_platform_gesture(
    bindings: Option<&Value>,
    fallback_gesture: Option<&Value>,
    platform: &str,
) -> String {
    if let Some(arr) = bindings.and_then(Value::as_array) {
        return arr
            .iter()
            .find(|b| match b.get("platform") {
                None | Some(Value::Null) => true,
                Some(Value::String(p)) => {
                    p.eq_ignore_ascii_case("all") || p.eq_ignore_ascii_case(platform)
                }
                _ => false,
            })
            .and_then(|b| b.get("gesture"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default()
            .to_owned();
    }
    fallback_gesture
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_owned()
}

#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
fn startup_failure_diagnostics(
    desired_rows: Vec<DesiredBinding>,
    startup_error: &str,
) -> Vec<RuntimeHotkeyDiagnostics> {
    let mut rows = Vec::new();
    for binding in desired_rows {
        if binding.disabled {
            let msg = binding
                .disabled_reason
                .clone()
                .unwrap_or_else(|| "Shortcut is disabled.".to_owned());
            rows.push(diagnostic(&binding, &binding.gesture, "disabled", msg));
        } else if binding.gesture.trim().is_empty() {
            if !binding.is_default {
                rows.push(diagnostic(
                    &binding,
                    "",
                    "unbound",
                    "No gesture assigned for this platform.".to_owned(),
                ));
            }
        } else {
            rows.push(diagnostic(
                &binding,
                &binding.gesture,
                "failed",
                startup_error.to_owned(),
            ));
        }
    }
    rows.sort_by(|a, b| a.id.to_ascii_lowercase().cmp(&b.id.to_ascii_lowercase()));
    rows
}

#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
fn diagnostic(
    binding: &DesiredBinding,
    gesture: &str,
    state: &str,
    message: String,
) -> RuntimeHotkeyDiagnostics {
    RuntimeHotkeyDiagnostics {
        id: binding.id.clone(),
        module_id: binding.module_id.clone(),
        command_id: binding.command_id.clone(),
        gesture: gesture.to_owned(),
        scope: binding.scope.clone(),
        state: state.to_owned(),
        message,
        is_default: binding.is_default,
        default_gesture: binding.default_gesture.clone(),
    }
}

#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
async fn run_sync_loop<B, F>(
    core: crate::Core,
    mut syncer: MacHotkeySync<B>,
    read_config: F,
    platform: &'static str,
) where
    B: HotkeyBackend + Send + 'static,
    F: Fn(&crate::Core) -> Result<(Value, HashSet<String>), String> + Send + 'static,
{
    if core.shutdown.is_cancelled() {
        let _ = tokio::task::spawn_blocking(move || syncer.shutdown()).await;
        core.hotkeys.write().clear();
        return;
    }

    let mut syncer_slot = Some(syncer);
    let mut reader_slot = Some(read_config);

    loop {
        let core_task = core.clone();
        let mut state = syncer_slot.take().expect("hotkey synchronizer present");
        let reader = reader_slot.take().expect("shortcut reader present");
        let result = tokio::task::spawn_blocking(move || {
            let outcome = match reader(&core_task) {
                Ok((config, disabled_modules)) => {
                    let desired = parse_desired_bindings(&config, &disabled_modules, platform);
                    Ok(state.sync_bindings(desired))
                }
                Err(err) => Err(err),
            };
            (state, reader, outcome)
        })
        .await;

        match result {
            Ok((state, reader, Ok(rows))) => {
                syncer_slot = Some(state);
                reader_slot = Some(reader);
                *core.hotkeys.write() = rows;
            }
            Ok((state, reader, Err(err))) => {
                syncer_slot = Some(state);
                reader_slot = Some(reader);
                core.logs.log(
                    "runner",
                    "error",
                    &format!("failed to read shortcuts: {err}"),
                );
            }
            Err(join_err) => {
                core.logs.log(
                    "runner",
                    "error",
                    &format!("macOS hotkey sync task failed: {join_err}"),
                );
                break;
            }
        }

        tokio::select! {
            biased;
            _ = core.shutdown.cancelled() => break,
            _ = core.bindings_changed.notified() => {}
        }
    }

    if let Some(mut state) = syncer_slot.take() {
        let _ = tokio::task::spawn_blocking(move || state.shutdown()).await;
    }
    core.hotkeys.write().clear();
}

#[cfg(test)]
mod tests {
    use super::*;
    use mpt_supervisor::Supervisor;
    use serde_json::json;
    use std::time::Duration;

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum Op {
        Register(String, String),
        Unregister(String),
        Shutdown,
    }

    #[derive(Default)]
    struct FakeState {
        ops: Vec<Op>,
        active_by_native: HashMap<String, String>,
        active_by_gesture: HashMap<String, String>,
        fail_register_gestures: HashMap<String, (String, String)>,
        fail_unregister_ids: HashMap<String, (String, String)>,
        accessibility_hint: Option<String>,
        shutdown_calls: usize,
    }

    #[derive(Clone, Default)]
    struct FakeBackend {
        state: Arc<Mutex<FakeState>>,
    }

    impl FakeBackend {
        fn state(&self) -> parking_lot::MutexGuard<'_, FakeState> {
            self.state.lock()
        }
    }

    fn fake_normalize(gesture: &str) -> Result<String, String> {
        let trimmed = gesture.trim();
        if trimmed.is_empty() {
            return Err("Keyboard shortcut is required.".to_owned());
        }
        let mut ctrl = false;
        let mut alt = false;
        let mut shift = false;
        let mut win = false;
        let mut key: Option<String> = None;
        for part in trimmed.split('+').map(str::trim).filter(|s| !s.is_empty()) {
            if part.eq_ignore_ascii_case("ctrl") || part.eq_ignore_ascii_case("control") {
                ctrl = true;
            } else if part.eq_ignore_ascii_case("alt") {
                alt = true;
            } else if part.eq_ignore_ascii_case("shift") {
                shift = true;
            } else if part.eq_ignore_ascii_case("cmd")
                || part.eq_ignore_ascii_case("command")
                || part.eq_ignore_ascii_case("win")
                || part.eq_ignore_ascii_case("meta")
            {
                win = true;
            } else if key.is_some() {
                return Err(format!("Keyboard shortcut '{gesture}' contains more than one key."));
            } else if part.eq_ignore_ascii_case("badkey") {
                return Err(format!("Keyboard shortcut key '{part}' is unsupported."));
            } else if part.len() == 1 {
                key = Some(part.to_ascii_uppercase());
            } else {
                let mut chars = part.chars();
                let normalized = match chars.next() {
                    Some(first) => {
                        first.to_ascii_uppercase().to_string()
                            + &chars.as_str().to_ascii_lowercase()
                    }
                    None => continue,
                };
                key = Some(normalized);
            }
        }
        if !(ctrl || alt || shift || win) {
            return Err("Hotkey gesture must include at least one modifier.".to_owned());
        }
        let Some(key) = key else {
            return Err("Keyboard shortcut must include a key.".to_owned());
        };
        let mut out = Vec::new();
        if ctrl {
            out.push("Ctrl");
        }
        if alt {
            out.push("Alt");
        }
        if shift {
            out.push("Shift");
        }
        if win {
            out.push("Win");
        }
        out.push(&key);
        Ok(out.join("+"))
    }

    impl HotkeyBackend for FakeBackend {
        fn normalize_gesture(&self, gesture: &str) -> Result<String, String> {
            fake_normalize(gesture)
        }

        fn register(
            &mut self,
            native_id: &str,
            gesture: &str,
            _scope: &str,
            _reason: &str,
        ) -> HotkeyOpResult {
            let mut st = self.state.lock();
            st.ops
                .push(Op::Register(native_id.to_owned(), gesture.to_owned()));
            let gesture_key = gesture.to_ascii_lowercase();
            if let Some((code, msg)) = st.fail_register_gestures.get(&gesture_key).cloned() {
                return HotkeyOpResult {
                    success: false,
                    state: code,
                    message: msg,
                };
            }
            if let Some(holder) = st.active_by_gesture.get(&gesture_key)
                && !holder.eq_ignore_ascii_case(native_id)
            {
                return HotkeyOpResult {
                    success: false,
                    state: "conflict".to_owned(),
                    message: format!("Hotkey '{gesture}' is already registered for '{holder}'."),
                };
            }
            if let Some(prev_gesture) = st.active_by_native.remove(&native_id.to_ascii_lowercase()) {
                st.active_by_gesture.remove(&prev_gesture);
            }
            st.active_by_native
                .insert(native_id.to_ascii_lowercase(), gesture_key.clone());
            st.active_by_gesture
                .insert(gesture_key, native_id.to_owned());

            let mut message = format!("Registered global hotkey '{gesture}' for '{native_id}'.");
            if let Some(hint) = &st.accessibility_hint {
                message.push(' ');
                message.push_str(hint);
            }
            HotkeyOpResult {
                success: true,
                state: "registered".to_owned(),
                message,
            }
        }

        fn unregister(&mut self, native_id: &str) -> HotkeyOpResult {
            let mut st = self.state.lock();
            st.ops.push(Op::Unregister(native_id.to_owned()));
            let key = native_id.to_ascii_lowercase();
            if let Some((code, msg)) = st.fail_unregister_ids.get(&key).cloned() {
                return HotkeyOpResult {
                    success: false,
                    state: code,
                    message: msg,
                };
            }
            let Some(gesture_key) = st.active_by_native.remove(&key) else {
                return HotkeyOpResult {
                    success: true,
                    state: "not-registered".to_owned(),
                    message: format!("Hotkey '{native_id}' was not registered."),
                };
            };
            st.active_by_gesture.remove(&gesture_key);
            HotkeyOpResult {
                success: true,
                state: "unregistered".to_owned(),
                message: format!("Unregistered '{native_id}'."),
            }
        }

        fn shutdown(&mut self) {
            let mut st = self.state.lock();
            st.ops.push(Op::Shutdown);
            st.shutdown_calls += 1;
            st.active_by_native.clear();
            st.active_by_gesture.clear();
        }
    }

    fn test_core(root: &std::path::Path) -> crate::Core {
        crate::Core::with_supervisor(root.to_path_buf(), |specs| {
            Supervisor::new(specs, |_unit, stop| async move {
                stop.cancelled().await;
                Ok(())
            })
        })
        .unwrap()
    }

    fn binding(id: &str, gesture: &str, is_default: bool, disabled: bool) -> DesiredBinding {
        DesiredBinding {
            id: id.to_owned(),
            module_id: "desktop".to_owned(),
            command_id: id.to_owned(),
            gesture: gesture.to_owned(),
            default_gesture: if is_default {
                gesture.to_owned()
            } else {
                String::new()
            },
            is_default,
            scope: "global".to_owned(),
            reason: id.to_owned(),
            disabled,
            disabled_reason: disabled.then(|| "Shortcut is disabled.".to_owned()),
        }
    }

    fn row<'a>(rows: &'a [RuntimeHotkeyDiagnostics], id: &str) -> &'a RuntimeHotkeyDiagnostics {
        rows.iter()
            .find(|r| r.id == id)
            .unwrap_or_else(|| panic!("missing diagnostic for {id}: {rows:?}"))
    }

    #[test]
    fn parses_global_macos_bindings_respects_disabled_modules_and_ignores_tool_scope() {
        let config = json!({
            "shortcuts": [
                {
                    "id": "desktop.palette",
                    "title": "命令面板",
                    "scope": "global",
                    "defaults": [
                        {"gesture": "Alt+Space", "platform": "windows"},
                        {"gesture": "Cmd+Shift+Space", "platform": "macos"}
                    ],
                    "bindings": [
                        {"gesture": "Alt+Space", "platform": "windows"},
                        {"gesture": "Cmd+Shift+Space", "platform": "macos"}
                    ]
                },
                {
                    "id": "desktop.show",
                    "title": "打开工作台",
                    "scope": "global",
                    "defaults": [],
                    "bindings": []
                },
                {
                    "id": "desktop.cleared",
                    "title": "Cleared",
                    "scope": "global",
                    "defaults": [{"gesture": "Cmd+O", "platform": "macos"}],
                    "bindings": []
                },
                {
                    "id": "desktop.disabled",
                    "title": "Disabled",
                    "scope": "global",
                    "defaults": [{"gesture": "Cmd+D", "platform": "macos"}],
                    "bindings": [{"gesture": "Cmd+D", "platform": "macos"}],
                    "disabled": true
                },
                {
                    "id": "tool.local",
                    "title": "Tool Only",
                    "scope": "tool",
                    "defaults": [{"gesture": "Cmd+L", "platform": "macos"}],
                    "bindings": [{"gesture": "Cmd+L", "platform": "macos"}]
                },
                {
                    "id": "tool.modoff",
                    "toolId": "screenshot",
                    "commandId": "screenshot.capture",
                    "title": "Capture",
                    "scope": "global",
                    "defaults": [{"gesture": "Cmd+Shift+4", "platform": "all"}],
                    "bindings": [{"gesture": "Cmd+Shift+4", "platform": "all"}]
                },
                {
                    "id": "desktop.winonly",
                    "title": "Win Only",
                    "scope": "global",
                    "defaults": [{"gesture": "Win+J", "platform": "windows"}],
                    "bindings": [{"gesture": "Win+J", "platform": "windows"}]
                },
                {
                    "id": "desktop.shared",
                    "title": "Shared",
                    "scope": "global",
                    "defaults": [{"gesture": "Ctrl+Alt+S", "platform": null}],
                    "bindings": [{"gesture": "Ctrl+Alt+S", "platform": null}]
                }
            ]
        });

        let mut disabled_modules = HashSet::new();
        disabled_modules.insert("screenshot".to_owned());

        let parsed = parse_desired_bindings(&config, &disabled_modules, "macos");
        let by_id: HashMap<&str, &DesiredBinding> =
            parsed.iter().map(|b| (b.id.as_str(), b)).collect();

        assert!(!by_id.contains_key("tool.local"));
        assert_eq!(by_id["desktop.palette"].gesture, "Cmd+Shift+Space");
        assert_eq!(by_id["desktop.palette"].default_gesture, "Cmd+Shift+Space");
        assert!(by_id["desktop.palette"].is_default);
        assert_eq!(by_id["desktop.palette"].module_id, "desktop");

        assert_eq!(by_id["desktop.show"].gesture, "");
        assert!(by_id["desktop.show"].is_default);

        assert_eq!(by_id["desktop.cleared"].gesture, "");
        assert!(!by_id["desktop.cleared"].is_default);

        assert!(by_id["desktop.disabled"].disabled);
        assert!(!by_id["desktop.disabled"].is_default);

        assert!(by_id["tool.modoff"].disabled);
        assert_eq!(by_id["tool.modoff"].module_id, "screenshot");
        assert_eq!(by_id["tool.modoff"].command_id, "screenshot.capture");
        assert!(
            by_id["tool.modoff"]
                .disabled_reason
                .as_deref()
                .unwrap()
                .contains("disabled")
        );

        assert_eq!(by_id["desktop.winonly"].gesture, "");
        assert_eq!(by_id["desktop.shared"].gesture, "Ctrl+Alt+S");
    }

    #[test]
    fn registers_keeps_unchanged_disables_and_unregisters_removed_bindings() {
        let backend = FakeBackend::default();
        backend.state().accessibility_hint = Some("需要辅助功能权限".to_owned());
        let dispatch = Arc::new(Mutex::new(HashMap::new()));
        let mut syncer = MacHotkeySync::new(backend.clone(), Arc::clone(&dispatch));

        let rows = syncer.sync_bindings(vec![
            binding("desktop.palette", "Cmd+Shift+Space", true, false),
            binding("desktop.show", "", true, false),
        ]);
        assert_eq!(rows.len(), 1);
        assert_eq!(row(&rows, "desktop.palette").state, "active");
        assert_eq!(row(&rows, "desktop.palette").gesture, "Shift+Win+Space");
        assert!(row(&rows, "desktop.palette").message.contains("辅助功能"));

        let first_native = dispatch.lock().keys().next().unwrap().clone();
        assert_eq!(
            dispatch.lock().get(&first_native).map(String::as_str),
            Some("desktop.palette")
        );

        // Re-sync with alias form of the same gesture: zero backend calls, hint preserved.
        let op_count = backend.state().ops.len();
        let rows = syncer.sync_bindings(vec![
            binding("desktop.palette", "win+shift+space", false, false),
            binding("desktop.show", "", true, false),
        ]);
        assert_eq!(backend.state().ops.len(), op_count);
        assert_eq!(row(&rows, "desktop.palette").state, "active");
        assert!(row(&rows, "desktop.palette").message.contains("辅助功能"));

        // Disable binding -> unregistered and reported as disabled.
        let rows = syncer.sync_bindings(vec![binding(
            "desktop.palette",
            "Cmd+Shift+Space",
            false,
            true,
        )]);
        assert_eq!(row(&rows, "desktop.palette").state, "disabled");
        assert!(backend.state().active_by_native.is_empty());
        assert!(dispatch.lock().is_empty());

        // Re-enable, then clear user override -> unregistered and reported as unbound.
        let _ = syncer.sync_bindings(vec![binding("desktop.palette", "Cmd+K", false, false)]);
        let rows = syncer.sync_bindings(vec![binding("desktop.palette", "", false, false)]);
        assert_eq!(row(&rows, "desktop.palette").state, "unbound");
        assert!(backend.state().active_by_native.is_empty());

        // Re-enable, then remove completely -> unregistered and dropped from diagnostics.
        let _ = syncer.sync_bindings(vec![binding("desktop.palette", "Cmd+K", false, false)]);
        let rows = syncer.sync_bindings(vec![]);
        assert!(rows.is_empty());
        assert!(backend.state().active_by_native.is_empty());
        assert!(dispatch.lock().is_empty());
    }

    #[test]
    fn user_override_wins_conflict_and_loser_promotes_when_winner_disables() {
        let backend = FakeBackend::default();
        let dispatch = Arc::new(Mutex::new(HashMap::new()));
        let mut syncer = MacHotkeySync::new(backend.clone(), Arc::clone(&dispatch));

        let rows = syncer.sync_bindings(vec![
            binding("alpha.default", "Cmd+Shift+K", true, false),
            binding("zeta.custom", "shift+win+k", false, false),
        ]);
        assert_eq!(row(&rows, "zeta.custom").state, "active");
        assert_eq!(row(&rows, "alpha.default").state, "conflict");
        assert!(row(&rows, "alpha.default").message.contains("zeta.custom"));
        assert_eq!(backend.state().active_by_native.len(), 1);

        // Disabling the winner frees the gesture so alpha.default becomes active immediately.
        let rows = syncer.sync_bindings(vec![
            binding("alpha.default", "Cmd+Shift+K", true, false),
            binding("zeta.custom", "shift+win+k", false, true),
        ]);
        assert_eq!(row(&rows, "zeta.custom").state, "disabled");
        assert_eq!(row(&rows, "alpha.default").state, "active");
        assert_eq!(backend.state().active_by_native.len(), 1);
    }

    #[test]
    fn rebind_registers_new_before_unregistering_old_and_keeps_previous_on_failure() {
        let backend = FakeBackend::default();
        let dispatch = Arc::new(Mutex::new(HashMap::new()));
        let mut syncer = MacHotkeySync::new(backend.clone(), Arc::clone(&dispatch));

        let _ = syncer.sync_bindings(vec![binding("desktop.palette", "Cmd+1", false, false)]);
        let old_native = dispatch.lock().keys().next().unwrap().clone();
        backend.state().ops.clear();

        // Successful rebind registers new native ID before unregistering the old one.
        let rows = syncer.sync_bindings(vec![binding("desktop.palette", "Cmd+2", false, false)]);
        assert_eq!(row(&rows, "desktop.palette").state, "active");
        assert_eq!(row(&rows, "desktop.palette").gesture, "Win+2");
        let ops = backend.state().ops.clone();
        assert_eq!(ops.len(), 2);
        assert!(matches!(&ops[0], Op::Register(id, g) if id != &old_native && g == "Win+2"));
        assert!(matches!(&ops[1], Op::Unregister(id) if id == &old_native));
        assert!(!dispatch.lock().contains_key(&old_native));
        let active_native = dispatch.lock().keys().next().unwrap().clone();

        // Failed rebind (OS conflict) preserves previous active binding.
        backend.state().fail_register_gestures.insert(
            "win+3".to_owned(),
            ("conflict".to_owned(), "Taken by OS.".to_owned()),
        );
        let rows = syncer.sync_bindings(vec![binding("desktop.palette", "Cmd+3", false, false)]);
        assert_eq!(row(&rows, "desktop.palette").state, "kept-previous");
        assert_eq!(row(&rows, "desktop.palette").gesture, "Win+2");
        assert!(row(&rows, "desktop.palette").message.contains("still active"));
        assert!(dispatch.lock().contains_key(&active_native));

        // Invalid rebind gesture also keeps previous binding active.
        let rows =
            syncer.sync_bindings(vec![binding("desktop.palette", "Cmd+BadKey", false, false)]);
        assert_eq!(row(&rows, "desktop.palette").state, "kept-previous");
        assert_eq!(row(&rows, "desktop.palette").gesture, "Win+2");

        // Unregister failure on old handle rolls back the newly registered handle.
        backend.state().fail_unregister_ids.insert(
            active_native.clone(),
            ("failed".to_owned(), "Carbon busy.".to_owned()),
        );
        let rows = syncer.sync_bindings(vec![binding("desktop.palette", "Cmd+4", false, false)]);
        assert_eq!(row(&rows, "desktop.palette").state, "kept-previous");
        assert_eq!(row(&rows, "desktop.palette").gesture, "Win+2");
        assert!(row(&rows, "desktop.palette").message.contains("Carbon busy."));
        assert_eq!(backend.state().active_by_native.len(), 1);
        assert!(backend.state().active_by_native.contains_key(&active_native));
        assert_eq!(dispatch.lock().len(), 1);
        assert!(dispatch.lock().contains_key(&active_native));
    }

    #[test]
    fn rebind_handles_chains_swaps_and_cycle_rollback() {
        let backend = FakeBackend::default();
        let dispatch = Arc::new(Mutex::new(HashMap::new()));
        let mut syncer = MacHotkeySync::new(backend.clone(), Arc::clone(&dispatch));

        // Handoff chain: A: Win+1 -> Win+2, B: Win+2 -> Win+3 (Win+3 is free).
        let _ = syncer.sync_bindings(vec![
            binding("a", "Cmd+1", false, false),
            binding("b", "Cmd+2", false, false),
        ]);
        let rows = syncer.sync_bindings(vec![
            binding("a", "Cmd+2", false, false),
            binding("b", "Cmd+3", false, false),
        ]);
        assert_eq!(row(&rows, "a").state, "active");
        assert_eq!(row(&rows, "a").gesture, "Win+2");
        assert_eq!(row(&rows, "b").state, "active");
        assert_eq!(row(&rows, "b").gesture, "Win+3");

        // Blocked chain: A: Win+2 -> Win+3, B: Win+3 -> Win+4 (Win+4 fails at OS).
        // Neither A nor B may lose its working binding.
        backend.state().fail_register_gestures.insert(
            "win+4".to_owned(),
            ("conflict".to_owned(), "Busy.".to_owned()),
        );
        let rows = syncer.sync_bindings(vec![
            binding("a", "Cmd+3", false, false),
            binding("b", "Cmd+4", false, false),
        ]);
        assert_eq!(row(&rows, "a").state, "kept-previous");
        assert_eq!(row(&rows, "a").gesture, "Win+2");
        assert_eq!(row(&rows, "b").state, "kept-previous");
        assert_eq!(row(&rows, "b").gesture, "Win+3");

        // Direct swap: A: Win+2 -> Win+3, B: Win+3 -> Win+2.
        let rows = syncer.sync_bindings(vec![
            binding("a", "Cmd+3", false, false),
            binding("b", "Cmd+2", false, false),
        ]);
        assert_eq!(row(&rows, "a").state, "active");
        assert_eq!(row(&rows, "a").gesture, "Win+3");
        assert_eq!(row(&rows, "b").state, "active");
        assert_eq!(row(&rows, "b").gesture, "Win+2");

        // Swap where B fails to unregister: A rolls back to Win+3 and B reports unregister-failed.
        let b_native = dispatch
            .lock()
            .iter()
            .find_map(|(native, logical)| (logical == "b").then(|| native.clone()))
            .unwrap();
        backend.state().fail_unregister_ids.insert(
            b_native.clone(),
            ("failed".to_owned(), "OS refused.".to_owned()),
        );
        let rows = syncer.sync_bindings(vec![
            binding("a", "Cmd+2", false, false),
            binding("b", "Cmd+3", false, false),
        ]);
        assert_eq!(row(&rows, "a").state, "kept-previous");
        assert_eq!(row(&rows, "a").gesture, "Win+3");
        assert_eq!(row(&rows, "b").state, "unregister-failed");
        assert_eq!(row(&rows, "b").gesture, "Win+2");
        assert_eq!(backend.state().active_by_native.len(), 2);
    }

    #[test]
    fn unregister_failure_on_removal_retains_tracking_and_retries() {
        let backend = FakeBackend::default();
        let dispatch = Arc::new(Mutex::new(HashMap::new()));
        let mut syncer = MacHotkeySync::new(backend.clone(), Arc::clone(&dispatch));

        let _ = syncer.sync_bindings(vec![binding("a", "Cmd+1", false, false)]);
        let a_native = dispatch.lock().keys().next().unwrap().clone();
        backend.state().fail_unregister_ids.insert(
            a_native.clone(),
            ("failed".to_owned(), "Stuck.".to_owned()),
        );

        // Removal fails: A stays tracked and blocks B from stealing Win+1.
        let rows = syncer.sync_bindings(vec![binding("b", "Cmd+1", false, false)]);
        assert_eq!(row(&rows, "a").state, "unregister-failed");
        assert_eq!(row(&rows, "b").state, "conflict");
        assert!(dispatch.lock().contains_key(&a_native));

        // Once unregister succeeds, A is removed and B claims Win+1.
        backend.state().fail_unregister_ids.clear();
        let rows = syncer.sync_bindings(vec![binding("b", "Cmd+1", false, false)]);
        assert!(rows.iter().all(|r| r.id != "a"));
        assert_eq!(row(&rows, "b").state, "active");
        assert!(!dispatch.lock().contains_key(&a_native));
    }

    #[test]
    fn startup_failure_diagnostics_reports_enabled_bindings_only() {
        let rows = startup_failure_diagnostics(
            vec![
                binding("desktop.palette", "Cmd+Shift+Space", true, false),
                binding("desktop.show", "", true, false),
                binding("desktop.cleared", "", false, false),
                binding("desktop.off", "Cmd+D", false, true),
            ],
            "InstallEventHandler failed",
        );
        assert_eq!(rows.len(), 3);
        assert_eq!(row(&rows, "desktop.palette").state, "failed");
        assert_eq!(
            row(&rows, "desktop.palette").message,
            "InstallEventHandler failed"
        );
        assert_eq!(row(&rows, "desktop.cleared").state, "unbound");
        assert_eq!(row(&rows, "desktop.off").state, "disabled");
    }

    #[test]
    fn shutdown_releases_all_bindings_and_is_idempotent() {
        let backend = FakeBackend::default();
        let dispatch = Arc::new(Mutex::new(HashMap::new()));
        let mut syncer = MacHotkeySync::new(backend.clone(), Arc::clone(&dispatch));
        let _ = syncer.sync_bindings(vec![binding("desktop.palette", "Cmd+K", false, false)]);
        syncer.shutdown();
        syncer.shutdown();
        assert_eq!(backend.state().shutdown_calls, 1);
        assert!(backend.state().active_by_native.is_empty());
        assert!(dispatch.lock().is_empty());
        drop(syncer);
        assert_eq!(backend.state().shutdown_calls, 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn async_sync_loop_rebinds_on_notify_and_releases_on_shutdown() {
        let temp = tempfile::tempdir().unwrap();
        let core = test_core(temp.path());
        let backend = FakeBackend::default();
        let dispatch = Arc::new(Mutex::new(HashMap::new()));
        let syncer = MacHotkeySync::new(backend.clone(), Arc::clone(&dispatch));

        let snapshot = Arc::new(Mutex::new(json!({
            "shortcuts": [
                {
                    "id": "desktop.palette",
                    "title": "命令面板",
                    "scope": "global",
                    "defaults": [{"gesture": "Cmd+Shift+Space", "platform": "macos"}],
                    "bindings": [{"gesture": "Cmd+Shift+Space", "platform": "macos"}]
                }
            ]
        })));
        let snapshot_reader = Arc::clone(&snapshot);
        let core_task = core.clone();
        let task = tokio::spawn(run_sync_loop(
            core_task,
            syncer,
            move |_core| Ok((snapshot_reader.lock().clone(), HashSet::new())),
            "macos",
        ));

        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if core
                    .hotkeys
                    .read()
                    .iter()
                    .any(|r| r.id == "desktop.palette" && r.state == "active")
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("initial hotkey sync");

        *snapshot.lock() = json!({
            "shortcuts": [
                {
                    "id": "desktop.palette",
                    "title": "命令面板",
                    "scope": "global",
                    "defaults": [{"gesture": "Cmd+Shift+Space", "platform": "macos"}],
                    "bindings": [{"gesture": "Cmd+K", "platform": "macos"}]
                },
                {
                    "id": "desktop.show",
                    "title": "打开工作台",
                    "scope": "global",
                    "defaults": [],
                    "bindings": [{"gesture": "Cmd+O", "platform": "macos"}],
                    "disabled": true
                }
            ]
        });
        core.bindings_changed.notify_one();

        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let rows = core.hotkeys.read().clone();
                if rows.iter().any(|r| {
                    r.id == "desktop.palette" && r.state == "active" && r.gesture == "Win+K"
                }) && rows
                    .iter()
                    .any(|r| r.id == "desktop.show" && r.state == "disabled")
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("event-driven rebind after bindings_changed");

        core.cancellation().cancel();
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("shutdown join")
            .unwrap();

        assert_eq!(backend.state().shutdown_calls, 1);
        assert!(backend.state().active_by_native.is_empty());
        assert!(dispatch.lock().is_empty());
        assert!(core.hotkeys.read().is_empty());
    }

    #[tokio::test]
    async fn async_sync_loop_skips_registration_when_already_cancelled() {
        let temp = tempfile::tempdir().unwrap();
        let core = test_core(temp.path());
        core.cancellation().cancel();

        let backend = FakeBackend::default();
        let dispatch = Arc::new(Mutex::new(HashMap::new()));
        let syncer = MacHotkeySync::new(backend.clone(), dispatch);

        run_sync_loop(
            core.clone(),
            syncer,
            |_core| Ok((json!({"shortcuts": []}), HashSet::new())),
            "macos",
        )
        .await;

        assert_eq!(backend.state().shutdown_calls, 1);
        assert!(
            backend
                .state()
                .ops
                .iter()
                .all(|op| matches!(op, Op::Shutdown))
        );
        assert!(core.hotkeys.read().is_empty());
    }

    #[test]
    fn reads_real_store_shortcuts_snapshot_for_macos() {
        let temp = tempfile::tempdir().unwrap();
        let core = test_core(temp.path());
        let (config, disabled_modules) = read_store_snapshot(&core).unwrap();
        let desired = parse_desired_bindings(&config, &disabled_modules, "macos");
        let palette = desired
            .iter()
            .find(|b| b.id == "desktop.palette")
            .expect("desktop.palette must be present");
        assert_eq!(palette.scope, "global");
        assert_eq!(palette.module_id, "desktop");
        assert_eq!(palette.gesture, "Cmd+Shift+Space");
        assert_eq!(palette.default_gesture, "Cmd+Shift+Space");
        assert!(palette.is_default);
        assert!(!palette.disabled);
    }
}
