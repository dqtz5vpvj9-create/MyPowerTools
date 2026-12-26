//! Shared per-data-root ScreenEase runtime, command dispatcher, and event-driven service loop.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Local, Utc};
use serde_json::{Map, Value, json};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::display::{
    BrokerOperationResult, DisplayProfileIntent, DisplayService, DisplaySnapshot,
    DisplayWriterStatus, OverlayService, create_platform_display_service,
    create_platform_overlay_service, display_list_json,
};
use crate::integration::{
    HotkeyDiagnostic, HotkeyService, HotkeySyncItem, LogicalHotkeyService, LogicalTrayService,
    TrayService, TraySnapshot, build_hotkey_diagnostics, build_hotkey_sync_items,
    build_tray_snapshot, create_platform_hotkey_service, is_reminder_phase_running,
    parse_hotkey_gesture, resolve_hotkey_command, resolve_tray_action,
};
use crate::legacy::import_ini_file;
use crate::shared::{
    BRIGHTNESS_STEP, MAX_BRIGHTNESS, MAX_KELVIN, MIN_BRIGHTNESS, MIN_KELVIN, MODULE_ID,
    SERVICE_UNIT_ID, TEMPERATURE_STEP, normalize_profile_id,
};
use crate::state::{
    OverlaySettings, OverlayState, ScreenEaseDisplayEffect, ScreenEaseHotkeyBinding,
    ScreenEaseNativeHostState, ScreenEaseProfile, ScreenEaseReminderRuntime,
    ScreenEaseReminderSettings, ScreenEaseScheduleSettings, ScreenEaseState, ScreenEaseStore,
    SettingsRevisionStore, merge_json_values, now_fixed, read_bool, read_i32, read_str, read_u64,
    settings_schema, validate_settings_patch,
};

static RUNTIMES: OnceLock<Mutex<HashMap<PathBuf, Arc<ScreenEaseRuntime>>>> = OnceLock::new();

fn runtime_key(root: &Path) -> PathBuf {
    std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf())
}

/// Returns the shared [`ScreenEaseRuntime`] instance for `root`.
pub fn get_or_create_runtime(root: &Path) -> Result<Arc<ScreenEaseRuntime>> {
    std::fs::create_dir_all(root)
        .with_context(|| format!("Failed to create ScreenEase data root '{}'", root.display()))?;
    let key = runtime_key(root);
    let registry = RUNTIMES.get_or_init(|| Mutex::new(HashMap::new()));
    let mut map = registry.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(existing) = map.get(&key) {
        return Ok(Arc::clone(existing));
    }
    let runtime = ScreenEaseRuntime::new(key.clone())?;
    map.insert(key, Arc::clone(&runtime));
    Ok(runtime)
}

/// Executes a ScreenEase command against the shared runtime for `root`.
pub async fn execute(root: &Path, command: &str, args: Value) -> Result<Value> {
    let runtime = get_or_create_runtime(root)?;
    runtime.execute(command, args).await
}

/// Runs the event-driven `screenease.service` lifecycle until `cancel` is triggered.
///
/// Sleeps indefinitely when no reminder timer or day/night schedule transition is active,
/// waking immediately on OS display/power changes, command-driven state mutations, exact
/// schedule/timer deadlines, or cancellation.
pub async fn run(root: PathBuf, unit: String, cancel: CancellationToken) -> Result<()> {
    if !unit.eq_ignore_ascii_case(SERVICE_UNIT_ID) {
        bail!("Unsupported ScreenEase service unit '{unit}'. Expected '{SERVICE_UNIT_ID}'.");
    }
    let runtime = get_or_create_runtime(&root)?;
    runtime.run_service(cancel).await
}

pub struct ScreenEaseRuntime {
    root: PathBuf,
    store: ScreenEaseStore,
    revisions: SettingsRevisionStore,
    display: Arc<dyn DisplayService>,
    overlay: Arc<dyn OverlayService>,
    hotkeys: Arc<dyn HotkeyService>,
    tray: Arc<dyn TrayService>,
    gate: tokio::sync::Mutex<()>,
    initialized: AtomicBool,
    hardware_reset_required: AtomicBool,
    dispose_reset_completed: AtomicBool,
    service_active: AtomicBool,
    overlay_inventory_fingerprint: Mutex<Option<String>>,
    display_change_notify: Arc<Notify>,
    state_change_notify: Arc<Notify>,
    session_end_notify: Arc<Notify>,
}

impl ScreenEaseRuntime {
    pub fn new(root: PathBuf) -> Result<Arc<Self>> {
        Self::new_with_native_hotkeys(root)
    }

    /// Creates a runtime wired to the platform's lazy native global hotkey registrar in
    /// addition to native display gamma and overlay drivers.
    pub fn new_with_native_hotkeys(root: PathBuf) -> Result<Arc<Self>> {
        let display = create_platform_display_service();
        let overlay = create_platform_overlay_service();
        let hotkeys = create_platform_hotkey_service();
        let tray = Arc::new(LogicalTrayService::new());
        Self::with_full_adapters(root, display, overlay, hotkeys, tray)
    }

    /// Constructs a runtime with caller-provided display and overlay adapters (used by tests
    /// and hosts that supply custom platform bridges). Uses safe logical-only hotkey and tray
    /// adapters so no global hotkeys are registered unexpectedly.
    pub fn with_adapters(
        root: PathBuf,
        display: Arc<dyn DisplayService>,
        overlay: Arc<dyn OverlayService>,
    ) -> Result<Arc<Self>> {
        Self::with_full_adapters(
            root,
            display,
            overlay,
            Arc::new(LogicalHotkeyService::new()),
            Arc::new(LogicalTrayService::new()),
        )
    }

    /// Constructs a runtime with explicit display, overlay, hotkey, and tray adapters.
    pub fn with_full_adapters(
        root: PathBuf,
        display: Arc<dyn DisplayService>,
        overlay: Arc<dyn OverlayService>,
        hotkeys: Arc<dyn HotkeyService>,
        tray: Arc<dyn TrayService>,
    ) -> Result<Arc<Self>> {
        std::fs::create_dir_all(&root)?;
        std::fs::create_dir_all(root.join("cache"))?;
        std::fs::create_dir_all(root.join("logs"))?;
        let store = ScreenEaseStore::new(&root);
        store.ensure_defaults()?;
        let revisions = SettingsRevisionStore::new(&root);
        Ok(Arc::new(Self {
            root,
            store,
            revisions,
            display,
            overlay,
            hotkeys,
            tray,
            gate: tokio::sync::Mutex::new(()),
            initialized: AtomicBool::new(false),
            hardware_reset_required: AtomicBool::new(false),
            dispose_reset_completed: AtomicBool::new(false),
            service_active: AtomicBool::new(false),
            overlay_inventory_fingerprint: Mutex::new(None),
            display_change_notify: Arc::new(Notify::new()),
            state_change_notify: Arc::new(Notify::new()),
            session_end_notify: Arc::new(Notify::new()),
        }))
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn notify_display_changed(&self) {
        self.display_change_notify.notify_one();
    }

    pub fn settings_revision(&self) -> u64 {
        self.revisions.current()
    }

    pub fn hotkeys_need_sync(&self) -> bool {
        self.store.load().hotkeys_need_sync
    }

    pub fn hotkey_diagnostics(&self) -> Vec<HotkeyDiagnostic> {
        build_hotkey_diagnostics(&self.store.load(), self.hotkeys.as_ref())
    }

    pub fn tray_snapshot(&self) -> TraySnapshot {
        build_tray_snapshot(&self.store.load(), &self.overlay.get_state())
    }

    pub async fn initialize(&self) -> Result<()> {
        let _guard = self.gate.lock().await;
        self.initialize_locked()
    }

    fn initialize_locked(&self) -> Result<()> {
        self.dispose_reset_completed.store(false, Ordering::SeqCst);
        self.store.ensure_defaults()?;
        self.reapply_persisted_effect_locked()?;
        let state = self.store.load();
        let overlay = self.refresh_overlay_locked(&state, true);
        self.sync_tray_locked(&state, &overlay);
        self.sync_pending_hotkeys_locked()?;
        self.initialized.store(true, Ordering::SeqCst);
        Ok(())
    }

    pub async fn shutdown(&self) {
        let _guard = self.gate.lock().await;
        self.initialized.store(false, Ordering::SeqCst);
        self.hotkeys.set_press_handler(None);
        self.hotkeys.unregister_all();
        self.tray.clear();
        self.overlay.unwatch_displays();
        self.overlay.set_session_end_handler(None);
        self.overlay.shutdown();
        *self
            .overlay_inventory_fingerprint
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = None;
        if !self.dispose_reset_completed.load(Ordering::SeqCst)
            && self.hardware_reset_required.load(Ordering::SeqCst)
        {
            self.dispose_reset_completed.store(true, Ordering::SeqCst);
            if let Some(reset) = self.display.reset()
                && reset.success
            {
                self.hardware_reset_required.store(false, Ordering::SeqCst);
            }
        }
    }

    /// Handles a display topology change or power-resume notification.
    pub async fn on_display_changed(&self) -> Result<()> {
        let _guard = self.gate.lock().await;
        let state = self.store.load();
        let effect = state.effect();
        if effect.enabled && effect.hardware_write {
            self.reapply_persisted_effect_locked()?;
        }
        let refreshed = self.store.load();
        let overlay = self.refresh_overlay_locked(&refreshed, true);
        self.sync_tray_locked(&refreshed, &overlay);
        Ok(())
    }

    pub(crate) async fn run_service(self: &Arc<Self>, cancel: CancellationToken) -> Result<()> {
        if cancel.is_cancelled() {
            return Ok(());
        }
        if self.service_active.swap(true, Ordering::SeqCst) {
            // Another runner already owns this root; wait passively until cancelled.
            cancel.cancelled().await;
            return Ok(());
        }

        let _active_guard = ServiceActiveGuard(&self.service_active);

        let notify = Arc::clone(&self.display_change_notify);
        let _ = self
            .overlay
            .watch_displays(Arc::new(move || notify.notify_one()));

        let session_end_flag = Arc::new(AtomicBool::new(false));
        let session_end_flag_cb = Arc::clone(&session_end_flag);
        let session_end_notify = Arc::clone(&self.session_end_notify);
        self.overlay.set_session_end_handler(Some(Arc::new(move || {
            session_end_flag_cb.store(true, Ordering::SeqCst);
            session_end_notify.notify_one();
        })));

        let (hotkey_tx, mut hotkey_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        self.hotkeys.set_press_handler(Some(Arc::new(move |id| {
            let _ = hotkey_tx.send(id);
        })));

        if let Err(err) = self.initialize().await {
            self.shutdown().await;
            return Err(err);
        }

        if !cancel.is_cancelled() && !session_end_flag.load(Ordering::SeqCst) {
            loop {
                if session_end_flag.load(Ordering::SeqCst) {
                    break;
                }
                let next_deadline = {
                    let _guard = self.gate.lock().await;
                    let state = self.refresh_dynamic_state_locked()?;
                    compute_next_wake_deadline(&state, Local::now())
                };

                match next_deadline {
                    Some(target_utc) => {
                        let wait = target_utc
                            .signed_duration_since(Utc::now())
                            .to_std()
                            .unwrap_or(Duration::ZERO);
                        tokio::select! {
                            biased;
                            _ = cancel.cancelled() => break,
                            _ = self.session_end_notify.notified() => {
                                if session_end_flag.load(Ordering::SeqCst) {
                                    break;
                                }
                            }
                            Some(hotkey_id) = hotkey_rx.recv() => {
                                let _guard = self.gate.lock().await;
                                if let Some(cmd_id) = resolve_hotkey_command(&hotkey_id) {
                                    let _ = self.execute_locked(cmd_id, &Map::new());
                                }
                            }
                            _ = self.display_change_notify.notified() => {
                                let _ = self.on_display_changed().await;
                            }
                            _ = self.state_change_notify.notified() => {}
                            _ = tokio::time::sleep(wait) => {}
                        }
                    }
                    None => {
                        tokio::select! {
                            biased;
                            _ = cancel.cancelled() => break,
                            _ = self.session_end_notify.notified() => {
                                if session_end_flag.load(Ordering::SeqCst) {
                                    break;
                                }
                            }
                            Some(hotkey_id) = hotkey_rx.recv() => {
                                let _guard = self.gate.lock().await;
                                if let Some(cmd_id) = resolve_hotkey_command(&hotkey_id) {
                                    let _ = self.execute_locked(cmd_id, &Map::new());
                                }
                            }
                            _ = self.display_change_notify.notified() => {
                                let _ = self.on_display_changed().await;
                            }
                            _ = self.state_change_notify.notified() => {}
                        }
                    }
                }
            }
        }

        self.shutdown().await;
        Ok(())
    }

    pub async fn execute(&self, command: &str, args: Value) -> Result<Value> {
        let obj = args.as_object().cloned().unwrap_or_default();
        let _guard = self.gate.lock().await;
        if !self.initialized.load(Ordering::SeqCst)
            && !matches!(
                command,
                "screenease.status.summary"
                    | "screenease.hotkeys.configure"
                    | "screenease.settings.read"
                    | "screenease.settings.update"
            )
        {
            self.initialize_locked()?;
        }
        self.execute_locked(command, &obj)
    }

    fn execute_locked(&self, command: &str, obj: &Map<String, Value>) -> Result<Value> {
        match command {
            "screenease.status.summary" => self.build_status_payload_locked(),
            "screenease.displays.list" => Ok(display_list_json(&self.display.list_displays())),
            "screenease.effect.status" => Ok(self.store.load().effect().to_json()),
            "screenease.effect.apply" => self.apply_effect_core_locked(obj, true),
            "screenease.effect.disable" => self.disable_effect_locked(),
            "screenease.effect.toggle" => self.toggle_effect_locked(),
            "screenease.effect.brightness.increase" => {
                self.adjust_effect_locked(BRIGHTNESS_STEP, 0)
            }
            "screenease.effect.brightness.decrease" => {
                self.adjust_effect_locked(-BRIGHTNESS_STEP, 0)
            }
            "screenease.effect.temperature.increase" => {
                self.adjust_effect_locked(0, TEMPERATURE_STEP)
            }
            "screenease.effect.temperature.decrease" => {
                self.adjust_effect_locked(0, -TEMPERATURE_STEP)
            }
            "screenease.profile.apply-long-read" => {
                self.apply_fixed_profile_locked("long-read")
            }
            "screenease.profile.apply-low-blue-evening" => {
                self.apply_fixed_profile_locked("low-blue-evening")
            }
            "screenease.profile.list" => Ok(self.store.load().profiles_json()),
            "screenease.profile.plan" => self.plan_profile_locked(obj),
            "screenease.profile.apply" => self.apply_effect_core_locked(obj, false),
            "screenease.profile.save" => self.save_profile_locked(obj),
            "screenease.profile.open" => Ok(json!({
                "moduleId": MODULE_ID,
                "toolId": MODULE_ID,
                "routeId": "profiles",
            })),
            "screenease.schedule.configure" => self.configure_schedule_locked(obj),
            "screenease.reminder.configure" => self.configure_reminder_locked(obj),
            "screenease.reminder.status" => self.reminder_status_locked(),
            "screenease.reminder.start" => self.reminder_start_locked(),
            "screenease.reminder.pause" => self.reminder_pause_locked(),
            "screenease.reminder.resume" => self.reminder_resume_locked(),
            "screenease.reminder.reset" => self.reminder_reset_locked(),
            "screenease.overlay.status" => {
                let state = self.store.load();
                Ok(build_overlay_payload(&state.overlay(), &self.overlay.get_state()))
            }
            "screenease.overlay.configure" => self.configure_overlay_locked(obj),
            "screenease.overlay.toggle" => self.toggle_overlay_locked(),
            "screenease.hotkeys.status" => Ok(self.build_hotkeys_payload_locked()),
            "screenease.hotkeys.sync" => self.sync_hotkeys_command_locked(),
            "screenease.hotkeys.configure" => self.configure_hotkeys_locked(obj),
            "screenease.hotkeys.trigger" => self.trigger_hotkey_locked(obj),
            "screenease.tray.status" => Ok(self.build_tray_payload_locked()),
            "screenease.tray.invoke" => self.invoke_tray_action_locked(obj),
            "screenease.legacy.import" => self.import_legacy_ini_locked(obj),
            "screenease.rules.status" => Ok(self.store.load().rules_json()),
            "screenease.native-writer.status" => Ok(self.build_native_writer_payload_locked()),
            "screenease.display.reset" => self.reset_display_locked(),
            "screenease.settings.read" | "screenease.settings.get" | "getSettings" => {
                Ok(self
                    .store
                    .load()
                    .to_settings_snapshot(self.revisions.current()))
            }
            "screenease.settings.update" | "updateSettings" => {
                self.update_settings_locked(obj)
            }
            "screenease.settings.schema" => Ok(json!({
                "moduleId": MODULE_ID,
                "schema": settings_schema(),
            })),
            "screenease.settings.validate" => {
                let patch = obj
                    .get("patch")
                    .and_then(Value::as_object)
                    .unwrap_or(obj);
                let messages = validate_settings_patch(patch);
                Ok(json!({
                    "ok": messages.is_empty(),
                    "messages": messages,
                }))
            }
            "screenease.module.status" | "moduleStatus" => self.build_module_status_locked(),
            "screenease.commands.list" | "listCommands" => Ok(json!({
                "commands": command_descriptors(),
            })),
            "screenease.ping" | "ping" => Ok(json!({ "pong": true })),
            "screenease.service.state" | "state" | "get_state" => Ok(json!({
                "pid": std::process::id(),
                "unit": SERVICE_UNIT_ID,
                "state": if self.service_active.load(Ordering::SeqCst) { "active" } else { "idle" },
            })),
            _ => bail!("Command '{command}' is not implemented by ScreenEase."),
        }
    }

    fn build_status_payload_locked(&self) -> Result<Value> {
        let state = self.refresh_dynamic_state_locked()?;
        let displays = self.display.list_displays();
        let writer = self.display.writer_status();
        let overlay = self.overlay.get_state();
        let active_profile = state
            .find_profile(&state.active_profile_id)
            .map(ScreenEaseProfile::to_json);
        let display_array = display_list_json(&displays)["displays"].clone();
        let profiles_array = state.profiles_json()["profiles"].clone();
        let rules_array = state.rules_json()["rules"].clone();
        let hotkeys_array: Vec<Value> = build_hotkey_diagnostics(&state, self.hotkeys.as_ref())
            .iter()
            .map(HotkeyDiagnostic::to_json)
            .collect();
        let tray_snapshot = build_tray_snapshot(&state, &overlay);
        Ok(json!({
            "moduleId": MODULE_ID,
            "activeProfileId": state.active_profile_id,
            "activeProfile": active_profile,
            "displayCount": displays.len(),
            "displays": display_array,
            "profiles": profiles_array,
            "rules": rules_array,
            "effect": state.effect().to_json(),
            "nativeHost": build_native_host_json(&state.native_host, &writer, None, false),
            "reminder": state.reminder().to_json(),
            "reminderState": state.reminder_state().to_json(Utc::now()),
            "schedule": state.schedule().to_json(),
            "isNight": state.schedule().is_night(Local::now()),
            "advanced": state.advanced().to_json(),
            "overlay": build_overlay_payload(&state.overlay(), &overlay),
            "hotkeys": hotkeys_array,
            "hotkeysNeedSync": state.hotkeys_need_sync,
            "tray": tray_snapshot.to_json(),
            "settingsRevision": self.revisions.current(),
            "serviceActive": self.service_active.load(Ordering::SeqCst),
            "stateRecovery": self.store.last_recovery_message(),
        }))
    }

    fn build_module_status_locked(&self) -> Result<Value> {
        let state = self.refresh_dynamic_state_locked()?;
        let displays = self.display.list_displays();
        let writer = self.display.writer_status();
        let overlay = self.overlay.get_state();
        let usable_count = displays.iter().filter(|d| d.is_connected()).count();
        let native_ready = writer.available && !state.native_host.last_write_failed;
        let recovery = self.store.last_recovery_message();
        let effect = state.effect();
        let overlay_cfg = state.overlay();
        let checks = json!([
            {
                "id": "display.enumeration",
                "name": "Display enumeration",
                "ok": usable_count > 0,
                "message": if usable_count > 0 {
                    format!("{usable_count} display(s) detected.")
                } else {
                    "No usable display provider was detected.".to_owned()
                }
            },
            {
                "id": "profile.store",
                "name": "Profile store",
                "ok": !state.profiles.is_empty() && recovery.is_empty(),
                "message": if recovery.is_empty() {
                    format!("{} profile(s) available; active profile is '{}'.", state.profiles.len(), state.active_profile_id)
                } else {
                    recovery.clone()
                }
            },
            {
                "id": "rule.store",
                "name": "Rule store",
                "ok": true,
                "message": format!("{} rule(s) configured.", state.rules.len())
            },
            {
                "id": "native-host",
                "name": "Native display writer",
                "ok": native_ready,
                "message": native_writer_message(&state.native_host, &writer)
            },
            {
                "id": "overlay",
                "name": "Display overlay",
                "ok": !overlay_cfg.enabled || overlay.enabled,
                "message": if overlay_cfg.enabled {
                    overlay.message
                } else {
                    "Screen overlay is disabled.".to_owned()
                }
            }
        ]);
        let module_state = if usable_count == 0 || !recovery.is_empty() {
            "degraded"
        } else {
            "running"
        };
        let summary = if native_ready {
            format!(
                "ScreenEase effect is {} with profile '{}' across {usable_count} display(s).",
                if effect.enabled { "enabled" } else { "disabled" },
                effect.profile_id
            )
        } else {
            format!(
                "Profile '{}' is managed in logical state; display hardware is read-only in this session ({}).",
                effect.profile_id,
                format_readonly_writer_reason(&writer)
            )
        };
        Ok(json!({
            "moduleId": MODULE_ID,
            "state": module_state,
            "summary": summary,
            "updatedAt": Utc::now().to_rfc3339(),
            "checks": checks,
            "errorCount": 0,
        }))
    }

    fn build_native_writer_payload_locked(&self) -> Value {
        let state = self.store.load();
        let writer = self.display.writer_status();
        build_native_host_json(&state.native_host, &writer, None, false)
    }

    fn plan_profile_locked(&self, args: &Map<String, Value>) -> Result<Value> {
        let state = self.store.load();
        let profile_id =
            read_str(args, "profileId").unwrap_or_else(|| state.active_profile_id.clone());
        let display_id = read_str(args, "displayId").unwrap_or_else(|| "all".to_owned());
        let Some(profile) = state.find_profile(&profile_id) else {
            bail!("ScreenEase profile '{profile_id}' was not found.");
        };
        let displays = self.display.list_displays();
        Ok(build_plan(&state, profile, &displays, &display_id))
    }

    fn apply_fixed_profile_locked(&self, profile_id: &str) -> Result<Value> {
        let mut args = Map::new();
        args.insert("profileId".to_owned(), Value::String(profile_id.to_owned()));
        self.apply_effect_core_locked(&args, false)
    }

    fn apply_effect_core_locked(
        &self,
        args: &Map<String, Value>,
        allow_manual_values: bool,
    ) -> Result<Value> {
        let mut state = self.store.load();
        let requested_profile_id = read_str(args, "profileId");
        let requested_temp = if allow_manual_values {
            read_i32(args, "colorTemperatureKelvin")
        } else {
            None
        };
        let requested_brightness = if allow_manual_values {
            read_i32(args, "brightnessPercent")
        } else {
            None
        };
        let profile_id = requested_profile_id
            .clone()
            .unwrap_or_else(|| state.active_profile_id.clone());
        let Some(base_profile) = state.find_profile(&profile_id).cloned() else {
            bail!("ScreenEase profile '{profile_id}' was not found.");
        };

        let has_manual = requested_temp.is_some() || requested_brightness.is_some();
        let use_manual_profile = has_manual
            && requested_profile_id.as_deref().is_none_or(|id| {
                normalize_profile_id(Some(id)).eq_ignore_ascii_case("manual-adjustment")
            });

        let profile = if use_manual_profile {
            let temperature = requested_temp
                .unwrap_or(base_profile.color_temperature)
                .clamp(MIN_KELVIN, MAX_KELVIN);
            let brightness = requested_brightness
                .unwrap_or(base_profile.brightness)
                .clamp(MIN_BRIGHTNESS, MAX_BRIGHTNESS);
            let manual = ScreenEaseProfile {
                id: "manual-adjustment".to_owned(),
                name: "自定义调节".to_owned(),
                brightness,
                color_temperature: temperature,
                night_brightness: brightness,
                night_color_temperature: temperature,
            };
            state
                .profiles
                .retain(|p| !p.id.eq_ignore_ascii_case(&manual.id));
            state.profiles.push(manual.clone());
            manual
        } else {
            base_profile
        };

        let displays = self.display.list_displays();
        let writer = self.display.writer_status();
        let hardware_write = read_bool(args, "hardwareWrite").unwrap_or(writer.available);
        let display_id = read_str(args, "displayId").unwrap_or_else(|| "all".to_owned());
        let resolved = profile.resolve_values(&state.schedule(), Local::now());
        let (brightness, temperature, is_night_value) = if has_manual {
            (
                requested_brightness
                    .unwrap_or(resolved.brightness)
                    .clamp(MIN_BRIGHTNESS, MAX_BRIGHTNESS),
                requested_temp
                    .unwrap_or(resolved.color_temperature)
                    .clamp(MIN_KELVIN, MAX_KELVIN),
                false,
            )
        } else {
            (
                resolved.brightness,
                resolved.color_temperature,
                resolved.is_night_value,
            )
        };
        let applied_at = now_fixed();
        let native_result = if hardware_write {
            self.display.apply_profile(&DisplayProfileIntent {
                profile_id: profile.id.clone(),
                display_id: display_id.clone(),
                brightness: Some(brightness),
                color_temperature: Some(temperature),
                reason: "ScreenEase profile apply".to_owned(),
            })
        } else {
            BrokerOperationResult {
                success: true,
                state: "logical-only".to_owned(),
                message: "ScreenEase effect state was applied; no display hardware write was requested.".to_owned(),
            }
        };

        if hardware_write && !native_result.success {
            bail!("{}", native_result.message);
        }

        if hardware_write {
            self.hardware_reset_required.store(true, Ordering::SeqCst);
            self.dispose_reset_completed.store(false, Ordering::SeqCst);
        }

        state.active_profile_id = profile.id.clone();
        state.effect = Some(ScreenEaseDisplayEffect {
            enabled: true,
            profile_id: profile.id.clone(),
            color_temperature_kelvin: temperature,
            brightness_percent: brightness,
            is_night_value,
            applied_at,
            hardware_write,
            display_id: display_id.clone(),
        });
        state.native_host = ScreenEaseNativeHostState {
            enabled: true,
            available: writer.available,
            message: native_result.message.clone(),
            last_write_failed: false,
        };
        state.updated_at = applied_at;
        self.store.save(&state)?;
        self.sync_tray_locked(&state, &self.overlay.get_state());
        self.state_change_notify.notify_one();

        let mut payload = build_plan(&state, &profile, &displays, &display_id);
        if let Some(map) = payload.as_object_mut() {
            map.insert("effect".to_owned(), state.effect().to_json());
            map.insert(
                "nativeHost".to_owned(),
                build_native_host_json(&state.native_host, &writer, Some(&native_result), hardware_write),
            );
        }
        Ok(payload)
    }

    fn disable_effect_locked(&self) -> Result<Value> {
        let applied_at = now_fixed();
        let mut state = self.store.load();
        let mut effect = state.effect();
        effect.enabled = false;
        effect.applied_at = applied_at;
        state.effect = Some(effect.clone());
        state.updated_at = applied_at;
        self.store.save(&state)?;
        self.sync_tray_locked(&state, &self.overlay.get_state());
        self.state_change_notify.notify_one();

        let mut payload = effect.to_json();
        let display_reset = if let Some(reset) = self.display.reset() {
            if reset.success {
                self.hardware_reset_required.store(false, Ordering::SeqCst);
                self.dispose_reset_completed.store(true, Ordering::SeqCst);
            }
            json!({
                "attempted": true,
                "success": reset.success,
                "state": reset.state,
                "message": reset.message,
            })
        } else {
            json!({
                "attempted": false,
                "success": true,
                "state": "logical-only",
                "message": "The logical ScreenEase effect was disabled; this display provider exposes no gamma-ramp reset operation.",
            })
        };
        if let Some(map) = payload.as_object_mut() {
            map.insert("displayReset".to_owned(), display_reset);
        }
        Ok(payload)
    }

    fn reset_display_locked(&self) -> Result<Value> {
        if let Some(reset) = self.display.reset() {
            if reset.success {
                self.hardware_reset_required.store(false, Ordering::SeqCst);
                self.dispose_reset_completed.store(true, Ordering::SeqCst);
            }
            Ok(json!({
                "attempted": true,
                "success": reset.success,
                "state": reset.state,
                "message": reset.message,
            }))
        } else {
            Ok(json!({
                "attempted": false,
                "success": true,
                "state": "logical-only",
                "message": "This display provider exposes no gamma-ramp reset operation.",
            }))
        }
    }

    fn toggle_effect_locked(&self) -> Result<Value> {
        let effect = self.store.load().effect();
        if effect.enabled {
            return self.disable_effect_locked();
        }
        let mut args = Map::new();
        args.insert("profileId".to_owned(), Value::String(effect.profile_id));
        args.insert(
            "colorTemperatureKelvin".to_owned(),
            json!(effect.color_temperature_kelvin),
        );
        args.insert(
            "brightnessPercent".to_owned(),
            json!(effect.brightness_percent),
        );
        self.apply_effect_core_locked(&args, true)
    }

    fn adjust_effect_locked(&self, brightness_delta: i32, temperature_delta: i32) -> Result<Value> {
        let effect = self.store.load().effect();
        let mut args = Map::new();
        args.insert("profileId".to_owned(), Value::String(effect.profile_id));
        args.insert(
            "colorTemperatureKelvin".to_owned(),
            json!((effect.color_temperature_kelvin + temperature_delta).clamp(MIN_KELVIN, MAX_KELVIN)),
        );
        args.insert(
            "brightnessPercent".to_owned(),
            json!((effect.brightness_percent + brightness_delta).clamp(MIN_BRIGHTNESS, MAX_BRIGHTNESS)),
        );
        self.apply_effect_core_locked(&args, true)
    }

    fn save_profile_locked(&self, args: &Map<String, Value>) -> Result<Value> {
        let profile = ScreenEaseProfile::from_json(args);
        let validation = profile.validate();
        if !validation.is_empty() {
            bail!("{}", validation.join("; "));
        }
        let mut state = self.store.load();
        state
            .profiles
            .retain(|p| !p.id.eq_ignore_ascii_case(&profile.id));
        state.profiles.push(profile.clone());
        state
            .profiles
            .sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
        state.updated_at = now_fixed();
        self.store.save(&state)?;
        self.sync_tray_locked(&state, &self.overlay.get_state());
        Ok(profile.to_json())
    }

    fn configure_schedule_locked(&self, args: &Map<String, Value>) -> Result<Value> {
        let mut state = self.store.load();
        let schedule = ScreenEaseScheduleSettings::from_json(args);
        state.schedule = Some(schedule.clone());
        state.updated_at = now_fixed();
        self.store.save(&state)?;
        self.state_change_notify.notify_one();
        let refreshed = self.refresh_dynamic_state_locked()?;
        let mut payload = schedule.to_json();
        if let Some(map) = payload.as_object_mut() {
            map.insert("effect".to_owned(), refreshed.effect().to_json());
        }
        Ok(payload)
    }

    fn configure_reminder_locked(&self, args: &Map<String, Value>) -> Result<Value> {
        let now = Utc::now();
        let mut state = self.store.load();
        let reminder = ScreenEaseReminderSettings::from_json(args);
        let runtime = if reminder.enabled {
            state.reminder_state().tick(&reminder, now)
        } else {
            ScreenEaseReminderRuntime::stopped()
        };
        state.reminder = Some(reminder.clone());
        state.reminder_state = Some(runtime.clone());
        state.updated_at = now.fixed_offset();
        self.store.save(&state)?;
        self.sync_tray_locked(&state, &self.overlay.get_state());
        self.state_change_notify.notify_one();
        Ok(json!({
            "settings": reminder.to_json(),
            "state": runtime.to_json(now),
        }))
    }

    fn reminder_status_locked(&self) -> Result<Value> {
        let now = Utc::now();
        let mut state = self.store.load();
        let changed = state.advance_reminder(now);
        if changed {
            self.store.save(&state)?;
        }
        Ok(state.reminder_state().to_json(now))
    }

    fn reminder_start_locked(&self) -> Result<Value> {
        let now = Utc::now();
        let mut state = self.store.load();
        let next = ScreenEaseReminderRuntime::start(&state.reminder(), now);
        state.reminder_state = Some(next.clone());
        state.updated_at = now.fixed_offset();
        self.store.save(&state)?;
        self.sync_tray_locked(&state, &self.overlay.get_state());
        self.state_change_notify.notify_one();
        Ok(next.to_json(now))
    }

    fn reminder_pause_locked(&self) -> Result<Value> {
        let now = Utc::now();
        let mut state = self.store.load();
        state.advance_reminder(now);
        let next = state.reminder_state().pause(now);
        state.reminder_state = Some(next.clone());
        state.updated_at = now.fixed_offset();
        self.store.save(&state)?;
        self.sync_tray_locked(&state, &self.overlay.get_state());
        self.state_change_notify.notify_one();
        Ok(next.to_json(now))
    }

    fn reminder_resume_locked(&self) -> Result<Value> {
        let now = Utc::now();
        let mut state = self.store.load();
        let next = state.reminder_state().resume(now);
        state.reminder_state = Some(next.clone());
        state.updated_at = now.fixed_offset();
        self.store.save(&state)?;
        self.sync_tray_locked(&state, &self.overlay.get_state());
        self.state_change_notify.notify_one();
        Ok(next.to_json(now))
    }

    fn reminder_reset_locked(&self) -> Result<Value> {
        let now = Utc::now();
        let mut state = self.store.load();
        let next = ScreenEaseReminderRuntime::stopped();
        state.reminder_state = Some(next.clone());
        state.updated_at = now.fixed_offset();
        self.store.save(&state)?;
        self.sync_tray_locked(&state, &self.overlay.get_state());
        self.state_change_notify.notify_one();
        Ok(next.to_json(now))
    }

    fn configure_overlay_locked(&self, args: &Map<String, Value>) -> Result<Value> {
        let mut state = self.store.load();
        let current = state.overlay();
        let overlay = OverlaySettings {
            enabled: read_bool(args, "enabled").unwrap_or(current.enabled),
            opacity_percent: read_i32(args, "opacityPercent").unwrap_or(current.opacity_percent),
            color_hex: read_str(args, "colorHex").unwrap_or(current.color_hex),
        }
        .normalized();
        state.overlay = Some(overlay.clone());
        state.updated_at = now_fixed();
        self.store.save(&state)?;
        let runtime = self.refresh_overlay_locked(&state, true);
        self.sync_tray_locked(&state, &runtime);
        Ok(build_overlay_payload(&overlay, &runtime))
    }

    fn toggle_overlay_locked(&self) -> Result<Value> {
        let current = self.store.load().overlay();
        let mut args = Map::new();
        args.insert("enabled".to_owned(), Value::Bool(!current.enabled));
        self.configure_overlay_locked(&args)
    }

    fn build_hotkeys_payload_locked(&self) -> Value {
        let state = self.store.load();
        let diagnostics: Vec<Value> = build_hotkey_diagnostics(&state, self.hotkeys.as_ref())
            .iter()
            .map(HotkeyDiagnostic::to_json)
            .collect();
        json!({
            "hotkeys": diagnostics,
            "needsSync": state.hotkeys_need_sync,
            "hostBacked": self.hotkeys.is_host_backed(),
        })
    }

    fn sync_hotkeys_command_locked(&self) -> Result<Value> {
        let mut state = self.store.load();
        let (synced, diagnostics) = self.sync_hotkeys_locked(&state);
        if self.hotkeys.is_host_backed() {
            let next_needs_sync = !synced;
            if next_needs_sync != state.hotkeys_need_sync {
                state.hotkeys_need_sync = next_needs_sync;
                state.updated_at = now_fixed();
                self.store.save(&state)?;
            }
        }
        Ok(json!({
            "hotkeys": diagnostics.iter().map(HotkeyDiagnostic::to_json).collect::<Vec<_>>(),
            "needsSync": state.hotkeys_need_sync,
            "hostBacked": self.hotkeys.is_host_backed(),
        }))
    }

    fn configure_hotkeys_locked(&self, args: &Map<String, Value>) -> Result<Value> {
        let mut state = self.store.load();
        let patch_hotkeys: Value = if let Some(list) = args.get("hotkeys") {
            list.clone()
        } else {
            let id = read_str(args, "id").unwrap_or_default();
            let mut merged = state.hotkeys();
            let existing = merged
                .iter_mut()
                .find(|h| h.id.eq_ignore_ascii_case(id.trim()));
            let Some(slot) = existing else {
                bail!("Unsupported ScreenEase hotkey id '{id}'.");
            };
            if let Some(gesture) = read_str(args, "gesture") {
                slot.gesture = gesture;
            }
            if let Some(enabled) = read_bool(args, "enabled") {
                slot.enabled = enabled;
            }
            Value::Array(merged.iter().map(ScreenEaseHotkeyBinding::to_json).collect())
        };
        let mut patch = Map::new();
        patch.insert("hotkeys".to_owned(), patch_hotkeys.clone());
        let validation = validate_settings_patch(&patch);
        if !validation.is_empty() {
            bail!("{}", validation.join("; "));
        }
        let parsed: Vec<ScreenEaseHotkeyBinding> = patch_hotkeys
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_object)
            .map(ScreenEaseHotkeyBinding::from_json)
            .collect();
        let normalized = ScreenEaseHotkeyBinding::normalize(&parsed);
        let changed = state.hotkeys() != normalized;
        state.hotkeys = Some(normalized);
        state.hotkeys_need_sync = state.hotkeys_need_sync || changed;
        state.updated_at = now_fixed();
        self.store.save(&state)?;
        let diagnostics = if state.hotkeys_need_sync {
            let (synced, diags) = self.sync_hotkeys_locked(&state);
            if self.hotkeys.is_host_backed() && synced {
                state.hotkeys_need_sync = false;
                state.updated_at = now_fixed();
                self.store.save(&state)?;
            }
            diags
        } else {
            build_hotkey_diagnostics(&state, self.hotkeys.as_ref())
        };
        let next_rev = self
            .revisions
            .current()
            .checked_add(1)
            .unwrap_or(self.revisions.current());
        self.revisions.commit(next_rev)?;
        self.state_change_notify.notify_one();
        Ok(json!({
            "hotkeys": diagnostics.iter().map(HotkeyDiagnostic::to_json).collect::<Vec<_>>(),
            "needsSync": state.hotkeys_need_sync,
            "hostBacked": self.hotkeys.is_host_backed(),
            "revision": next_rev,
        }))
    }

    fn trigger_hotkey_locked(&self, args: &Map<String, Value>) -> Result<Value> {
        let target = read_str(args, "id")
            .or_else(|| read_str(args, "commandId"))
            .unwrap_or_default();
        let Some(command_id) = resolve_hotkey_command(&target) else {
            bail!("Unknown ScreenEase hotkey '{target}'.");
        };
        self.execute_locked(command_id, &Map::new())
    }

    fn build_tray_payload_locked(&self) -> Value {
        let state = self.store.load();
        let overlay = self.overlay.get_state();
        let snapshot = build_tray_snapshot(&state, &overlay);
        let mut payload = snapshot.to_json();
        if let Some(map) = payload.as_object_mut() {
            map.insert(
                "runtime".to_owned(),
                serde_json::to_value(self.tray.status()).unwrap_or(Value::Null),
            );
        }
        payload
    }

    fn invoke_tray_action_locked(&self, args: &Map<String, Value>) -> Result<Value> {
        let action_id = read_str(args, "actionId")
            .or_else(|| read_str(args, "id"))
            .unwrap_or_default();
        let state = self.store.load();
        let overlay = self.overlay.get_state();
        let snapshot = build_tray_snapshot(&state, &overlay);
        let Some((command_id, cmd_args)) = resolve_tray_action(&snapshot, &action_id) else {
            bail!("Unknown ScreenEase tray action '{action_id}'.");
        };
        let obj = cmd_args.as_object().cloned().unwrap_or_default();
        self.execute_locked(&command_id, &obj)
    }

    fn import_legacy_ini_locked(&self, args: &Map<String, Value>) -> Result<Value> {
        let path = read_str(args, "path").unwrap_or_default();
        let imported = import_ini_file(&path)?;
        self.store.save(&imported)?;
        self.reapply_persisted_effect_locked()?;
        let mut latest = self.store.load();
        let overlay_runtime = self.refresh_overlay_locked(&latest, true);
        let (synced, _) = self.sync_hotkeys_locked(&latest);
        if self.hotkeys.is_host_backed() && synced {
            latest.hotkeys_need_sync = false;
            latest.updated_at = now_fixed();
            self.store.save(&latest)?;
        }
        self.sync_tray_locked(&latest, &overlay_runtime);
        let next_rev = self.revisions.current().saturating_add(1);
        self.revisions.commit(next_rev)?;
        self.state_change_notify.notify_one();
        let mut payload = latest.to_settings_values();
        if let Some(map) = payload.as_object_mut() {
            map.insert("overlayRuntime".to_owned(), overlay_runtime.to_json());
            map.insert("revision".to_owned(), json!(next_rev));
        }
        Ok(payload)
    }

    fn update_settings_locked(&self, args: &Map<String, Value>) -> Result<Value> {
        let current_rev = self.revisions.current();
        let expected_rev = match args.get("expectedRevision") {
            None | Some(Value::Null) => current_rev,
            Some(Value::String(s)) if !s.trim().bytes().all(|b| b.is_ascii_digit()) => {
                bail!("Invalid expectedRevision: expected a non-negative integer.");
            }
            Some(_) => read_u64(args, "expectedRevision")
                .context("Invalid expectedRevision: expected a non-negative integer.")?,
        };
        if expected_rev != current_rev {
            bail!(
                "Settings revision conflict: expected {expected_rev}, current {current_rev}."
            );
        }
        let patch_val = if let Some(patch) = args.get("patch") {
            patch.clone()
        } else {
            let mut filtered = args.clone();
            filtered.remove("expectedRevision");
            Value::Object(filtered)
        };
        let Some(patch_obj) = patch_val.as_object() else {
            bail!("Settings patch must be a JSON object.");
        };
        let validation = validate_settings_patch(patch_obj);
        if !validation.is_empty() {
            bail!("{}", validation.join("; "));
        }
        let current = self.store.load();
        let merged = merge_json_values(&current.to_settings_values(), &patch_val);
        let Some(merged_obj) = merged.as_object() else {
            bail!("Merged settings must be a JSON object.");
        };
        let mut next = ScreenEaseState::from_settings(
            merged_obj,
            Some(current.reminder_state()),
            Some(current.effect()),
        );
        let hotkeys_changed = current.hotkeys_need_sync || current.hotkeys() != next.hotkeys();
        next.hotkeys_need_sync = hotkeys_changed;
        let effect_inputs_changed = !current
            .active_profile_id
            .eq_ignore_ascii_case(&next.active_profile_id)
            || current.profiles != next.profiles
            || current.schedule() != next.schedule();
        if !patch_obj.contains_key("effect")
            && effect_inputs_changed
            && let Some(profile) = next.find_profile(&next.active_profile_id).cloned()
        {
            let values = profile.resolve_values(&next.schedule(), Local::now());
            let mut effect = current.effect();
            effect.profile_id = profile.id;
            effect.color_temperature_kelvin = values.color_temperature;
            effect.brightness_percent = values.brightness;
            effect.is_night_value = values.is_night_value;
            effect.applied_at = now_fixed();
            next.effect = Some(effect);
        }
        if current.reminder().enabled && !next.reminder().enabled {
            next.reminder_state = Some(ScreenEaseReminderRuntime::stopped());
        } else {
            next.advance_reminder(Utc::now());
        }
        self.store.save(&next)?;
        self.reapply_persisted_effect_locked()?;
        let mut after = self.store.load();
        let overlay_runtime = self.refresh_overlay_locked(&after, true);
        if hotkeys_changed {
            let (synced, _) = self.sync_hotkeys_locked(&after);
            if self.hotkeys.is_host_backed() && synced {
                after.hotkeys_need_sync = false;
                after.updated_at = now_fixed();
                self.store.save(&after)?;
            }
        }
        self.sync_tray_locked(&after, &overlay_runtime);
        let next_rev = current_rev.checked_add(1).unwrap_or(current_rev);
        self.revisions.commit(next_rev)?;
        self.state_change_notify.notify_one();
        Ok(after.to_settings_snapshot(next_rev))
    }

    fn refresh_dynamic_state_locked(&self) -> Result<ScreenEaseState> {
        let now_local = Local::now();
        let now_utc = now_local.to_utc();
        let mut state = self.store.load();
        let original = state.clone();
        state.advance_reminder(now_utc);
        let mut effect = state.effect();
        if effect.enabled
            && let Some(profile) = state.find_profile(&effect.profile_id).cloned()
        {
            let values = profile.resolve_values(&state.schedule(), now_local);
            if values.is_night_value != effect.is_night_value {
                effect.brightness_percent = values.brightness;
                effect.color_temperature_kelvin = values.color_temperature;
                effect.is_night_value = values.is_night_value;
                effect.applied_at = now_local.fixed_offset();
                state.effect = Some(effect.clone());
                state.updated_at = now_local.fixed_offset();

                let writer = self.display.writer_status();
                if effect.hardware_write && writer.available {
                    let apply = self.display.apply_profile(&DisplayProfileIntent {
                        profile_id: profile.id,
                        display_id: effect.display_id,
                        brightness: Some(values.brightness),
                        color_temperature: Some(values.color_temperature),
                        reason: "ScreenEase scheduled day/night transition".to_owned(),
                    });
                    self.hardware_reset_required.store(true, Ordering::SeqCst);
                    self.dispose_reset_completed.store(false, Ordering::SeqCst);
                    state.native_host.available = writer.available;
                    state.native_host.message = apply.message;
                    state.native_host.last_write_failed = !apply.success;
                }
            }
        }
        let state_changed = state != original;
        if state_changed {
            self.store.save(&state)?;
        }
        let overlay_runtime = self.refresh_overlay_locked(&state, false);
        if state_changed {
            self.sync_tray_locked(&state, &overlay_runtime);
        }
        Ok(state)
    }

    fn sync_hotkeys_locked(&self, state: &ScreenEaseState) -> (bool, Vec<HotkeyDiagnostic>) {
        let items = build_hotkey_sync_items(state);
        let diagnostics = self.hotkeys.apply(&items);
        let synced = hotkeys_synced_cleanly(&items, &diagnostics);
        (synced, diagnostics)
    }

    fn sync_pending_hotkeys_locked(&self) -> Result<()> {
        let mut state = self.store.load();
        if !state.hotkeys_need_sync && !self.hotkeys.is_host_backed() {
            return Ok(());
        }
        let (synced, _) = self.sync_hotkeys_locked(&state);
        if self.hotkeys.is_host_backed() {
            let next_needs_sync = !synced;
            if next_needs_sync != state.hotkeys_need_sync {
                state.hotkeys_need_sync = next_needs_sync;
                state.updated_at = now_fixed();
                self.store.save(&state)?;
            }
        }
        Ok(())
    }

    fn sync_tray_locked(&self, state: &ScreenEaseState, overlay_runtime: &OverlayState) {
        let snapshot = build_tray_snapshot(state, overlay_runtime);
        let _ = self.tray.sync_menu(&snapshot);
    }

    fn refresh_overlay_locked(&self, state: &ScreenEaseState, force: bool) -> OverlayState {
        let settings = state.overlay();
        let displays = self.display.list_displays();
        let display_fp = displays
            .iter()
            .map(|d| format!("{}:{}:{}", d.id, d.state, d.detail))
            .collect::<Vec<_>>()
            .join(";");
        let fingerprint = format!(
            "{}:{}:{}|{display_fp}",
            settings.enabled, settings.opacity_percent, settings.color_hex
        );
        if !force {
            let existing = self
                .overlay_inventory_fingerprint
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if existing.as_deref() == Some(fingerprint.as_str()) {
                return self.overlay.get_state();
            }
        }
        *self
            .overlay_inventory_fingerprint
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = None;

        let outcome = if settings.enabled {
            self.overlay.apply(&settings)
        } else {
            self.overlay.hide()
        };
        match outcome {
            Ok(runtime) => {
                if !settings.enabled
                    || settings.opacity_percent == 0
                    || (runtime.enabled && runtime.state != "partial")
                {
                    *self
                        .overlay_inventory_fingerprint
                        .lock()
                        .unwrap_or_else(|p| p.into_inner()) = Some(fingerprint);
                }
                runtime
            }
            Err(error) => OverlayState {
                enabled: settings.enabled,
                opacity_percent: settings.opacity_percent,
                color_hex: settings.color_hex,
                window_count: 0,
                state: "failed".to_owned(),
                message: error.to_string(),
            },
        }
    }

    fn reapply_persisted_effect_locked(&self) -> Result<()> {
        let mut state = self.store.load();
        let mut effect = state.effect();
        let writer = self.display.writer_status();
        if !effect.enabled {
            if writer.available
                && let Some(reset) = self.display.reset()
            {
                state.native_host.available = writer.available;
                state.native_host.message = reset.message;
                state.native_host.last_write_failed = !reset.success;
                state.updated_at = now_fixed();
                self.store.save(&state)?;
            }
            return Ok(());
        }
        if !writer.available {
            if !effect.profile_id.eq_ignore_ascii_case("manual-adjustment")
                && let Some(profile) = state.find_profile(&effect.profile_id).cloned()
            {
                let values = profile.resolve_values(&state.schedule(), Local::now());
                if values.is_night_value != effect.is_night_value {
                    effect.brightness_percent = values.brightness;
                    effect.color_temperature_kelvin = values.color_temperature;
                    effect.is_night_value = values.is_night_value;
                    effect.applied_at = now_fixed();
                    state.effect = Some(effect);
                }
            }
            state.native_host.enabled = true;
            state.native_host.available = false;
            state.native_host.message = writer.message;
            state.updated_at = now_fixed();
            self.store.save(&state)?;
            return Ok(());
        }
        // Resolve current day/night schedule before applying so startup performs a single write.
        if !effect.profile_id.eq_ignore_ascii_case("manual-adjustment")
            && let Some(profile) = state.find_profile(&effect.profile_id).cloned()
        {
            let values = profile.resolve_values(&state.schedule(), Local::now());
            if values.is_night_value != effect.is_night_value {
                effect.brightness_percent = values.brightness;
                effect.color_temperature_kelvin = values.color_temperature;
                effect.is_night_value = values.is_night_value;
                effect.applied_at = now_fixed();
            }
        }
        let apply = self.display.apply_profile(&DisplayProfileIntent {
            profile_id: effect.profile_id.clone(),
            display_id: effect.display_id.clone(),
            brightness: Some(effect.brightness_percent),
            color_temperature: Some(effect.color_temperature_kelvin),
            reason: "Restore persisted ScreenEase effect".to_owned(),
        });
        self.hardware_reset_required.store(true, Ordering::SeqCst);
        self.dispose_reset_completed.store(false, Ordering::SeqCst);
        effect.hardware_write = apply.success || effect.hardware_write;
        state.effect = Some(effect);
        state.native_host.available = writer.available;
        state.native_host.message = apply.message;
        state.native_host.last_write_failed = !apply.success;
        state.updated_at = now_fixed();
        self.store.save(&state)?;
        Ok(())
    }
}

struct ServiceActiveGuard<'a>(&'a AtomicBool);
impl Drop for ServiceActiveGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

fn hotkeys_synced_cleanly(items: &[HotkeySyncItem], diagnostics: &[HotkeyDiagnostic]) -> bool {
    items.iter().all(|item| {
        if !item.enabled {
            return true;
        }
        let Ok(expected) = parse_hotkey_gesture(&item.gesture, true) else {
            return false;
        };
        let mut matched = false;
        for diag in diagnostics {
            if diag.id.eq_ignore_ascii_case(&item.id) {
                if !diag.enabled
                    || diag.state != "registered"
                    || (!diag.gesture.eq_ignore_ascii_case(&expected.normalized)
                        && !diag.gesture.eq_ignore_ascii_case(&item.gesture))
                {
                    return false;
                }
                matched = true;
            }
        }
        matched
    })
}

fn compute_next_wake_deadline(
    state: &ScreenEaseState,
    now_local: DateTime<Local>,
) -> Option<DateTime<Utc>> {
    let mut earliest: Option<DateTime<Utc>> = None;
    let rem_state = state.reminder_state();
    if is_reminder_phase_running(&rem_state.phase)
        && let Some(ends_at) = rem_state.ends_at
    {
        let utc = ends_at.to_utc();
        earliest = Some(utc);
    }
    if state.effect().enabled
        && let Some(next_switch) = state.schedule().next_transition(now_local)
    {
        earliest = match earliest {
            Some(prev) => Some(prev.min(next_switch)),
            None => Some(next_switch),
        };
    }
    earliest
}

fn build_overlay_payload(settings: &OverlaySettings, runtime: &OverlayState) -> Value {
    json!({
        "settings": settings.to_json(),
        "runtime": runtime.to_json(),
    })
}

fn build_native_host_json(
    configured: &ScreenEaseNativeHostState,
    writer: &DisplayWriterStatus,
    apply_result: Option<&BrokerOperationResult>,
    hardware_write_requested: bool,
) -> Value {
    let state = if let Some(apply) = apply_result {
        apply.state.as_str()
    } else if configured.last_write_failed && writer.available {
        "write-failed"
    } else {
        writer.state.as_str()
    };
    let message = apply_result
        .map(|r| r.message.clone())
        .unwrap_or_else(|| native_writer_message(configured, writer));
    json!({
        "enabled": true,
        "available": writer.available,
        "state": state,
        "success": apply_result.map(|r| r.success),
        "hardwareWriteRequested": hardware_write_requested,
        "message": message,
    })
}

fn native_writer_message(
    configured: &ScreenEaseNativeHostState,
    writer: &DisplayWriterStatus,
) -> String {
    if writer.available && configured.last_write_failed {
        configured.message.clone()
    } else if writer.available {
        writer.message.clone()
    } else {
        format!("Native display writer is unavailable: {}", writer.message)
    }
}

fn format_readonly_writer_reason(writer: &DisplayWriterStatus) -> String {
    let state = writer.state.trim();
    let message = writer.message.trim();
    if !state.is_empty() && !message.is_empty() {
        format!("{state}: {message}")
    } else if !message.is_empty() {
        message.to_owned()
    } else if !state.is_empty() {
        state.to_owned()
    } else {
        "unavailable".to_owned()
    }
}

fn build_plan(
    state: &ScreenEaseState,
    profile: &ScreenEaseProfile,
    displays: &[DisplaySnapshot],
    display_id: &str,
) -> Value {
    let values = profile.resolve_values(&state.schedule(), Local::now());
    let actions: Vec<Value> = displays
        .iter()
        .filter(|d| {
            d.is_connected()
                && (display_id.eq_ignore_ascii_case("all")
                    || d.id.eq_ignore_ascii_case(display_id))
        })
        .map(|d| {
            json!({
                "displayId": d.id,
                "displayName": d.name,
                "profileId": profile.id,
                "brightness": values.brightness,
                "colorTemperature": values.color_temperature,
                "isNightValue": values.is_night_value,
                "nativeAction": "screen-profile.apply",
            })
        })
        .collect();
    json!({
        "activeProfileId": state.active_profile_id,
        "profile": profile.to_json(),
        "targetDisplayId": display_id,
        "isNightValue": values.is_night_value,
        "displayCount": displays.len(),
        "expectedChange": {
            "actions": actions,
        },
        "rules": state.rules_json()["rules"].clone(),
    })
}

pub fn command_descriptors() -> Vec<Value> {
    let spec = |id: &str, title: &str, subtitle: &str| {
        json!({
            "id": id,
            "moduleId": MODULE_ID,
            "title": title,
            "subtitle": subtitle,
            "kind": "action",
            "category": "ScreenEase",
            "execution": { "type": "module.execute" },
        })
    };
    vec![
        spec("screenease.status.summary", "Summarize ScreenEase status", "Display state, active profile, rules, and native host readiness"),
        spec("screenease.displays.list", "List displays", "Enumerate displays through the platform display provider"),
        spec("screenease.settings.read", "Read ScreenEase settings", "Loads settings snapshot with revision"),
        spec("screenease.settings.update", "Update ScreenEase settings", "Applies a validated settings patch with optimistic revision check"),
        spec("screenease.effect.status", "Show ScreenEase effect", "Read the persisted logical eye-care state"),
        spec("screenease.effect.apply", "Apply manual ScreenEase values", "Apply manual color temperature and brightness"),
        spec("screenease.effect.disable", "Disable ScreenEase effect", "Disable eye care while retaining the selected profile"),
        spec("screenease.effect.toggle", "Toggle ScreenEase effect", "Enable the current effect or disable it and reset gamma"),
        spec("screenease.effect.brightness.increase", "Increase ScreenEase brightness", "Increase active brightness by five percentage points"),
        spec("screenease.effect.brightness.decrease", "Decrease ScreenEase brightness", "Decrease active brightness by five percentage points"),
        spec("screenease.effect.temperature.increase", "Increase ScreenEase color temperature", "Increase active color temperature by 250 K"),
        spec("screenease.effect.temperature.decrease", "Decrease ScreenEase color temperature", "Decrease active color temperature by 250 K"),
        spec("screenease.profile.apply-long-read", "Apply ScreenEase long-read profile", "Enable the original long-read profile"),
        spec("screenease.profile.apply-low-blue-evening", "Apply ScreenEase low-blue evening profile", "Enable the original low-blue evening profile"),
        spec("screenease.profile.list", "List ScreenEase profiles", "Show brightness and color temperature profiles"),
        spec("screenease.profile.plan", "Plan profile application", "Preview display changes for a selected profile"),
        spec("screenease.profile.apply", "Apply ScreenEase profile", "Switch active profile and request hardware apply when native host is ready"),
        spec("screenease.profile.save", "Save ScreenEase profile", "Persist a profile into ScreenEase shared state"),
        spec("screenease.schedule.configure", "Configure ScreenEase day/night schedule", "Save day/night value selection, sunrise, and sunset"),
        spec("screenease.reminder.configure", "Configure ScreenEase rest timer", "Persist work, break, auto-start, and enabled settings"),
        spec("screenease.reminder.status", "Show ScreenEase rest timer", "Read the persisted work and break timer state"),
        spec("screenease.reminder.start", "Start ScreenEase rest timer", "Start a persisted focus session"),
        spec("screenease.reminder.pause", "Pause ScreenEase rest timer", "Pause the current persisted focus or break session"),
        spec("screenease.reminder.resume", "Resume ScreenEase rest timer", "Resume the persisted paused session"),
        spec("screenease.reminder.reset", "Reset ScreenEase rest timer", "Reset the persisted timer and completed session count"),
        spec("screenease.overlay.status", "Show ScreenEase overlay", "Read overlay settings and native window state"),
        spec("screenease.overlay.configure", "Configure ScreenEase overlay", "Set overlay enabled state, opacity, and color"),
        spec("screenease.overlay.toggle", "Toggle ScreenEase overlay", "Toggle the click-through display overlay"),
        spec("screenease.hotkeys.status", "Show ScreenEase hotkey status", "Inspect configured bindings and registration diagnostics"),
        spec("screenease.hotkeys.sync", "Sync ScreenEase hotkeys", "Re-register ScreenEase global hotkeys with the active hotkey service"),
        spec("screenease.hotkeys.configure", "Configure ScreenEase hotkeys", "Update and validate ScreenEase global hotkey bindings"),
        spec("screenease.hotkeys.trigger", "Trigger ScreenEase hotkey", "Dispatch a ScreenEase global hotkey binding command"),
        spec("screenease.tray.status", "Show ScreenEase tray menu", "Inspect the generated tray menu snapshot and runtime status"),
        spec("screenease.tray.invoke", "Invoke ScreenEase tray action", "Execute a tray menu action through the runtime command handler"),
        spec("screenease.legacy.import", "Import CareUEyes settings", "Import profiles, schedule, transition, and rest settings from INI"),
        spec("screenease.rules.status", "Show ScreenEase rules", "Inspect schedule and ambient rule status"),
        spec("screenease.native-writer.status", "Show ScreenEase native writer status", "Probe display gamma-ramp write readiness"),
        spec("screenease.display.reset", "Reset display gamma ramp", "Restore the identity gamma ramp / ColorSync settings"),
    ]
}

#[cfg(test)]
mod reminder_regression_tests {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use serde_json::json;

    use super::ScreenEaseRuntime;
    use crate::display::{LogicalOverlayService, UnsupportedDisplayService};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(prefix: &str) -> Self {
            static SEQ: AtomicUsize = AtomicUsize::new(1);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "mpt-screenease-{prefix}-{}-{n}",
                std::process::id()
            ));
            std::fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn intentional_pause_survives_refresh_and_stale_revision_is_rejected() {
        let dir = TempDir::new("pause-survives-refresh");
        let display = Arc::new(UnsupportedDisplayService::new(
            "test-readonly",
            "No physical display in regression test.",
        ));
        let overlay = Arc::new(LogicalOverlayService::default());
        let rt = ScreenEaseRuntime::with_adapters(dir.path().to_path_buf(), display, overlay)
            .unwrap();
        rt.initialize().await.unwrap();

        // Default reminder.enabled is false; explicit start/pause must still work.
        let started = rt
            .execute("screenease.reminder.start", json!({}))
            .await
            .unwrap();
        assert_eq!(started["phase"], "work");

        let paused = rt
            .execute("screenease.reminder.pause", json!({}))
            .await
            .unwrap();
        assert_eq!(paused["phase"], "paused");
        let remaining = paused["pausedRemainingSeconds"].as_i64().unwrap();
        assert!(remaining > 0);
        assert_eq!(paused["pausedFrom"], "work");

        // Refresh commands must preserve the intentional pause without enabling reminders.
        let status = rt
            .execute("screenease.reminder.status", json!({}))
            .await
            .unwrap();
        assert_eq!(status["phase"], "paused");
        assert_eq!(status["pausedRemainingSeconds"].as_i64(), Some(remaining));
        assert_eq!(status["pausedFrom"], "work");

        let summary = rt
            .execute("screenease.status.summary", json!({}))
            .await
            .unwrap();
        assert_eq!(summary["reminder"]["enabled"], false);
        assert_eq!(summary["reminderState"]["phase"], "paused");
        assert_eq!(
            summary["reminderState"]["pausedRemainingSeconds"].as_i64(),
            Some(remaining)
        );

        // An unrelated settings update advances revision and preserves the pause.
        let rev = summary["settingsRevision"].as_u64().unwrap();
        let updated = rt
            .execute(
                "screenease.settings.update",
                json!({
                    "expectedRevision": rev,
                    "patch": { "advanced": { "smoothTransitions": false } }
                }),
            )
            .await
            .unwrap();
        assert_eq!(updated["revision"], rev + 1);
        assert_eq!(updated["values"]["reminder"]["enabled"], false);

        let after_update = rt
            .execute("screenease.reminder.status", json!({}))
            .await
            .unwrap();
        assert_eq!(after_update["phase"], "paused");
        assert_eq!(
            after_update["pausedRemainingSeconds"].as_i64(),
            Some(remaining)
        );

        // Stale revision must be rejected without mutating settings or reminder state.
        let conflict = rt
            .execute(
                "screenease.settings.update",
                json!({
                    "expectedRevision": rev,
                    "patch": { "advanced": { "smoothTransitions": true } }
                }),
            )
            .await;
        assert!(conflict.is_err());
        assert!(
            conflict
                .unwrap_err()
                .to_string()
                .contains("revision conflict")
        );
        assert_eq!(rt.settings_revision(), rev + 1);
        let after_conflict = rt
            .execute("screenease.settings.read", json!({}))
            .await
            .unwrap();
        assert_eq!(
            after_conflict["values"]["advanced"]["smoothTransitions"],
            false
        );
        let status_after_conflict = rt
            .execute("screenease.reminder.status", json!({}))
            .await
            .unwrap();
        assert_eq!(status_after_conflict["phase"], "paused");

        // Enabling reminders keeps pause; explicitly disabling via settings stops it.
        let enabled = rt
            .execute(
                "screenease.settings.update",
                json!({
                    "expectedRevision": rev + 1,
                    "patch": { "reminder": { "enabled": true } }
                }),
            )
            .await
            .unwrap();
        assert_eq!(enabled["revision"], rev + 2);
        let paused_when_enabled = rt
            .execute("screenease.reminder.status", json!({}))
            .await
            .unwrap();
        assert_eq!(paused_when_enabled["phase"], "paused");

        let disabled = rt
            .execute(
                "screenease.settings.update",
                json!({
                    "expectedRevision": rev + 2,
                    "patch": { "reminder": { "enabled": false } }
                }),
            )
            .await
            .unwrap();
        assert_eq!(disabled["revision"], rev + 3);
        let stopped = rt
            .execute("screenease.reminder.status", json!({}))
            .await
            .unwrap();
        assert_eq!(stopped["phase"], "stopped");

        // Reset with autoStartNext=true while disabled must stay stopped on refresh.
        rt.execute(
            "screenease.settings.update",
            json!({
                "expectedRevision": rev + 3,
                "patch": { "reminder": { "enabled": false, "autoStartNext": true } }
            }),
        )
        .await
        .unwrap();
        rt.execute("screenease.reminder.start", json!({}))
            .await
            .unwrap();
        let reset = rt
            .execute("screenease.reminder.reset", json!({}))
            .await
            .unwrap();
        assert_eq!(reset["phase"], "stopped");
        let after_reset = rt
            .execute("screenease.reminder.status", json!({}))
            .await
            .unwrap();
        assert_eq!(after_reset["phase"], "stopped");

        rt.shutdown().await;
    }

    #[tokio::test]
    async fn malformed_revision_is_rejected_without_mutation() {
        let dir = TempDir::new("malformed-revision");
        let display = Arc::new(UnsupportedDisplayService::new(
            "test-readonly",
            "No physical display in regression test.",
        ));
        let overlay = Arc::new(LogicalOverlayService::default());
        let rt = ScreenEaseRuntime::with_adapters(dir.path().to_path_buf(), display, overlay)
            .unwrap();
        rt.initialize().await.unwrap();

        let initial = rt
            .execute("screenease.settings.read", json!({}))
            .await
            .unwrap();
        let initial_rev = initial["revision"].as_u64().unwrap();
        assert_eq!(initial["values"]["advanced"]["smoothTransitions"], true);

        // Omitted and null expectedRevision remain compatible.
        let omitted = rt
            .execute(
                "screenease.settings.update",
                json!({
                    "patch": { "advanced": { "smoothTransitions": false } }
                }),
            )
            .await
            .unwrap();
        assert_eq!(omitted["revision"], initial_rev + 1);
        assert_eq!(omitted["values"]["advanced"]["smoothTransitions"], false);

        let null_rev = rt
            .execute(
                "screenease.settings.update",
                json!({
                    "expectedRevision": null,
                    "patch": { "advanced": { "smoothTransitions": true } }
                }),
            )
            .await
            .unwrap();
        let current_rev = initial_rev + 2;
        assert_eq!(null_rev["revision"], current_rev);
        assert_eq!(null_rev["values"]["advanced"]["smoothTransitions"], true);

        let state_path = dir.path().join("screenease-state.json");
        let rev_path = dir.path().join("settings.revision");
        let state_bytes = std::fs::read(&state_path).unwrap();
        let rev_bytes = std::fs::read(&rev_path).unwrap();

        let malformed_values = [
            json!(-1),
            json!(1.5),
            json!(1.0),
            json!("-1"),
            json!("+1"),
            json!("1.5"),
            json!("junk"),
            json!(""),
            json!("   "),
            json!(true),
            json!([current_rev]),
            json!({ "revision": current_rev }),
            json!("99999999999999999999999999"),
        ];
        for bad in malformed_values {
            let err = rt
                .execute(
                    "screenease.settings.update",
                    json!({
                        "expectedRevision": bad.clone(),
                        "patch": { "advanced": { "smoothTransitions": false } }
                    }),
                )
                .await
                .expect_err("malformed expectedRevision must fail");
            let msg = err.to_string();
            assert!(
                msg.contains("Invalid expectedRevision"),
                "unexpected error for {bad}: {msg}"
            );
            assert_eq!(rt.settings_revision(), current_rev);
            assert_eq!(std::fs::read(&state_path).unwrap(), state_bytes);
            assert_eq!(std::fs::read(&rev_path).unwrap(), rev_bytes);
        }

        // Valid zero revision still takes the revision conflict path.
        let zero_conflict = rt
            .execute(
                "screenease.settings.update",
                json!({
                    "expectedRevision": 0,
                    "patch": { "advanced": { "smoothTransitions": false } }
                }),
            )
            .await
            .expect_err("zero revision must conflict");
        assert!(zero_conflict.to_string().contains("revision conflict"));
        assert_eq!(rt.settings_revision(), current_rev);
        assert_eq!(std::fs::read(&state_path).unwrap(), state_bytes);
        assert_eq!(std::fs::read(&rev_path).unwrap(), rev_bytes);

        // Valid numeric string revision succeeds and advances revision.
        let updated = rt
            .execute(
                "screenease.settings.update",
                json!({
                    "expectedRevision": current_rev.to_string(),
                    "patch": { "advanced": { "smoothTransitions": false } }
                }),
            )
            .await
            .unwrap();
        assert_eq!(updated["revision"], current_rev + 1);
        assert_eq!(updated["values"]["advanced"]["smoothTransitions"], false);

        // Stale numeric and string revisions still fail with revision conflict without mutation.
        for stale in [json!(current_rev), json!(current_rev.to_string())] {
            let conflict = rt
                .execute(
                    "screenease.settings.update",
                    json!({
                        "expectedRevision": stale,
                        "patch": { "advanced": { "smoothTransitions": true } }
                    }),
                )
                .await
                .expect_err("stale revision must conflict");
            assert!(conflict.to_string().contains("revision conflict"));
            assert_eq!(rt.settings_revision(), current_rev + 1);
        }
        let after = rt
            .execute("screenease.settings.read", json!({}))
            .await
            .unwrap();
        assert_eq!(after["values"]["advanced"]["smoothTransitions"], false);

        rt.shutdown().await;
    }

    #[tokio::test]
    async fn startup_restores_configured_hotkeys() {
        use std::sync::Mutex;
        use std::time::Duration;

        use serde_json::Value;
        use tokio_util::sync::CancellationToken;

        use crate::display::{
            BrokerOperationResult, DisplayProfileIntent, DisplayService, DisplaySnapshot,
            DisplayWriterStatus,
        };
        use crate::integration::{
            HotkeyDiagnostic, HotkeyService, HotkeySyncItem, LogicalTrayService,
            create_platform_hotkey_service, validate_and_plan_hotkeys,
        };
        use crate::state::{ScreenEaseHotkeyBinding, ScreenEaseState, ScreenEaseStore};

        struct MockDisplay {
            writes: AtomicUsize,
            resets: AtomicUsize,
        }

        impl MockDisplay {
            fn new() -> Arc<Self> {
                Arc::new(Self {
                    writes: AtomicUsize::new(0),
                    resets: AtomicUsize::new(0),
                })
            }
        }

        impl DisplayService for MockDisplay {
            fn list_displays(&self) -> Vec<DisplaySnapshot> {
                vec![DisplaySnapshot {
                    id: "primary".to_owned(),
                    name: "Primary".to_owned(),
                    state: "connected".to_owned(),
                    width: 1920,
                    height: 1080,
                    refresh_rate_hz: 60,
                    orientation: "landscape".to_owned(),
                    primary: true,
                    detail: "Mock display for hotkey startup regression test.".to_owned(),
                }]
            }

            fn writer_status(&self) -> DisplayWriterStatus {
                DisplayWriterStatus {
                    available: true,
                    state: "ready".to_owned(),
                    message: "Mock writer ready.".to_owned(),
                }
            }

            fn apply_profile(&self, _intent: &DisplayProfileIntent) -> BrokerOperationResult {
                self.writes.fetch_add(1, Ordering::SeqCst);
                BrokerOperationResult {
                    success: true,
                    state: "applied".to_owned(),
                    message: "Mock apply.".to_owned(),
                }
            }

            fn reset(&self) -> Option<BrokerOperationResult> {
                self.resets.fetch_add(1, Ordering::SeqCst);
                Some(BrokerOperationResult {
                    success: true,
                    state: "reset".to_owned(),
                    message: "Mock reset.".to_owned(),
                })
            }
        }

        struct MockHotkeyService {
            host_backed: bool,
            conflicted_gesture: Mutex<Option<String>>,
            apply_calls: AtomicUsize,
            unregister_calls: AtomicUsize,
            applied_snapshots: Mutex<Vec<Vec<HotkeySyncItem>>>,
            diagnostics: Mutex<Vec<HotkeyDiagnostic>>,
        }

        impl MockHotkeyService {
            fn new(host_backed: bool, conflicted_gesture: Option<&str>) -> Arc<Self> {
                Arc::new(Self {
                    host_backed,
                    conflicted_gesture: Mutex::new(conflicted_gesture.map(str::to_owned)),
                    apply_calls: AtomicUsize::new(0),
                    unregister_calls: AtomicUsize::new(0),
                    applied_snapshots: Mutex::new(Vec::new()),
                    diagnostics: Mutex::new(Vec::new()),
                })
            }

            fn set_conflict(&self, gesture: Option<&str>) {
                *self
                    .conflicted_gesture
                    .lock()
                    .unwrap_or_else(|p| p.into_inner()) = gesture.map(str::to_owned);
            }
        }

        impl HotkeyService for MockHotkeyService {
            fn is_host_backed(&self) -> bool {
                self.host_backed
            }

            fn apply(&self, bindings: &[HotkeySyncItem]) -> Vec<HotkeyDiagnostic> {
                self.applied_snapshots
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .push(bindings.to_vec());
                let mut diags = validate_and_plan_hotkeys(
                    bindings,
                    if self.host_backed {
                        "registered"
                    } else {
                        "pending"
                    },
                    if self.host_backed {
                        "Registered in mock service."
                    } else {
                        "Awaiting host hotkey registration."
                    },
                );
                if self.host_backed
                    && let Some(conflict) = self
                        .conflicted_gesture
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .clone()
                {
                    for diag in &mut diags {
                        if diag.enabled
                            && diag.state == "registered"
                            && diag.gesture.eq_ignore_ascii_case(&conflict)
                        {
                            diag.state = "conflict".to_owned();
                            diag.message = format!(
                                "Simulated conflict: '{}' is already registered.",
                                diag.gesture
                            );
                        }
                    }
                }
                *self.diagnostics.lock().unwrap_or_else(|p| p.into_inner()) = diags.clone();
                self.apply_calls.fetch_add(1, Ordering::SeqCst);
                diags
            }

            fn diagnostics(&self) -> Vec<HotkeyDiagnostic> {
                self.diagnostics
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clone()
            }

            fn unregister_all(&self) {
                self.unregister_calls.fetch_add(1, Ordering::SeqCst);
                let mut guard = self.diagnostics.lock().unwrap_or_else(|p| p.into_inner());
                for item in guard.iter_mut() {
                    if item.enabled {
                        item.state = "disabled".to_owned();
                        item.message = "Unregistered.".to_owned();
                    }
                }
            }
        }

        fn migrated_state(enabled_bindings: &[(&str, &str)]) -> ScreenEaseState {
            let mut state = ScreenEaseState::default();
            let mut bindings = ScreenEaseHotkeyBinding::defaults();
            for binding in &mut bindings {
                if let Some((_, gesture)) = enabled_bindings
                    .iter()
                    .find(|(id, _)| id.eq_ignore_ascii_case(&binding.id))
                {
                    binding.gesture = (*gesture).to_owned();
                    binding.enabled = true;
                }
            }
            state.hotkeys = Some(bindings);
            state.hotkeys_need_sync = true;
            state
        }

        fn find_hotkey<'a>(payload: &'a Value, id: &str) -> &'a Value {
            payload["hotkeys"]
                .as_array()
                .expect("hotkeys array")
                .iter()
                .find(|item| item["id"].as_str() == Some(id))
                .unwrap_or_else(|| panic!("missing hotkey diagnostic for '{id}'"))
        }

        async fn wait_for_apply(hotkeys: &MockHotkeyService, expected: usize) {
            tokio::time::timeout(Duration::from_secs(2), async {
                while hotkeys.apply_calls.load(Ordering::SeqCst) < expected {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("timed out waiting for hotkey sync");
        }

        // Platform factory must be host-backed on Windows and macOS only.
        assert_eq!(
            create_platform_hotkey_service().is_host_backed(),
            cfg!(any(windows, target_os = "macos"))
        );

        let enabled = [
            ("toggle-enabled", "Ctrl+Alt+F9"),
            ("toggle-overlay", "Ctrl+Alt+D"),
        ];

        // 1. Logical-only fallback never silently clears hotkeysNeedSync on startup.
        let logical_dir = TempDir::new("startup-hotkeys-logical");
        let logical_store = ScreenEaseStore::new(logical_dir.path());
        logical_store.save(&migrated_state(&enabled)).unwrap();
        let logical_hk = MockHotkeyService::new(false, None);
        let logical_rt = ScreenEaseRuntime::with_full_adapters(
            logical_dir.path().to_path_buf(),
            Arc::new(UnsupportedDisplayService::new(
                "test-readonly",
                "No physical display in regression test.",
            )),
            Arc::new(LogicalOverlayService::default()),
            logical_hk.clone(),
            Arc::new(LogicalTrayService::new()),
        )
        .unwrap();
        let logical_cancel = CancellationToken::new();
        let logical_runner = Arc::clone(&logical_rt);
        let logical_token = logical_cancel.clone();
        let logical_task =
            tokio::spawn(async move { logical_runner.run_service(logical_token).await });
        wait_for_apply(&logical_hk, 1).await;
        let logical_status = logical_rt
            .execute("screenease.status.summary", json!({}))
            .await
            .unwrap();
        assert_eq!(logical_status["serviceActive"], true);
        assert_eq!(logical_status["hotkeysNeedSync"], true);
        assert!(logical_store.load().hotkeys_need_sync);
        logical_cancel.cancel();
        logical_task.await.unwrap().unwrap();

        // 2. Seed migrated state with two enabled bindings and hotkeysNeedSync=true.
        let dir = TempDir::new("startup-hotkeys-restore");
        let store = ScreenEaseStore::new(dir.path());
        store.save(&migrated_state(&enabled)).unwrap();

        // Status reads before service start must not register hotkeys, clear the flag,
        // or write display settings.
        let display1 = MockDisplay::new();
        let hotkeys1 = MockHotkeyService::new(true, Some("Ctrl+Alt+D"));
        let rt1 = ScreenEaseRuntime::with_full_adapters(
            dir.path().to_path_buf(),
            display1.clone(),
            Arc::new(LogicalOverlayService::default()),
            hotkeys1.clone(),
            Arc::new(LogicalTrayService::new()),
        )
        .unwrap();
        let pre_status = rt1
            .execute("screenease.status.summary", json!({}))
            .await
            .unwrap();
        assert_eq!(pre_status["serviceActive"], false);
        assert_eq!(pre_status["hotkeysNeedSync"], true);
        assert_eq!(hotkeys1.apply_calls.load(Ordering::SeqCst), 0);
        assert_eq!(display1.writes.load(Ordering::SeqCst), 0);
        assert_eq!(display1.resets.load(Ordering::SeqCst), 0);
        assert!(store.load().hotkeys_need_sync);

        // 3. Startup with a conflict registers the non-conflicting binding once, reports
        // the conflict honestly, and never silently clears hotkeysNeedSync.
        let cancel1 = CancellationToken::new();
        let runner1 = Arc::clone(&rt1);
        let token1 = cancel1.clone();
        let task1 = tokio::spawn(async move { runner1.run_service(token1).await });
        wait_for_apply(&hotkeys1, 1).await;
        let resets_after_start1 = display1.resets.load(Ordering::SeqCst);
        let conflict_status = rt1
            .execute("screenease.status.summary", json!({}))
            .await
            .unwrap();
        assert_eq!(conflict_status["serviceActive"], true);
        assert_eq!(conflict_status["hotkeysNeedSync"], true);
        assert_eq!(
            find_hotkey(&conflict_status, "toggle-enabled")["state"],
            "registered"
        );
        assert_eq!(
            find_hotkey(&conflict_status, "toggle-overlay")["state"],
            "conflict"
        );
        assert!(store.load().hotkeys_need_sync);

        // Repeated status reads must not re-register hotkeys or write display settings.
        let _ = rt1
            .execute("screenease.hotkeys.status", json!({}))
            .await
            .unwrap();
        let _ = rt1
            .execute("screenease.status.summary", json!({}))
            .await
            .unwrap();
        assert_eq!(hotkeys1.apply_calls.load(Ordering::SeqCst), 1);
        assert_eq!(display1.writes.load(Ordering::SeqCst), 0);
        assert_eq!(display1.resets.load(Ordering::SeqCst), resets_after_start1);
        cancel1.cancel();
        task1.await.unwrap().unwrap();
        assert!(hotkeys1.unregister_calls.load(Ordering::SeqCst) >= 1);

        // 4. Restart after conflict clears restores both enabled bindings once and sets
        // hotkeysNeedSync=false.
        let display2 = MockDisplay::new();
        let hotkeys2 = MockHotkeyService::new(true, None);
        let rt2 = ScreenEaseRuntime::with_full_adapters(
            dir.path().to_path_buf(),
            display2.clone(),
            Arc::new(LogicalOverlayService::default()),
            hotkeys2.clone(),
            Arc::new(LogicalTrayService::new()),
        )
        .unwrap();
        let cancel2 = CancellationToken::new();
        let runner2 = Arc::clone(&rt2);
        let token2 = cancel2.clone();
        let task2 = tokio::spawn(async move { runner2.run_service(token2).await });
        wait_for_apply(&hotkeys2, 1).await;
        let resets_after_start2 = display2.resets.load(Ordering::SeqCst);
        let ok_status = rt2
            .execute("screenease.status.summary", json!({}))
            .await
            .unwrap();
        assert_eq!(ok_status["serviceActive"], true);
        assert_eq!(ok_status["hotkeysNeedSync"], false);
        assert_eq!(hotkeys2.apply_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            find_hotkey(&ok_status, "toggle-enabled")["state"],
            "registered"
        );
        assert_eq!(
            find_hotkey(&ok_status, "toggle-overlay")["state"],
            "registered"
        );
        assert!(!store.load().hotkeys_need_sync);
        {
            let snapshots = hotkeys2.applied_snapshots.lock().unwrap();
            assert_eq!(snapshots.len(), 1);
            assert_eq!(snapshots[0].len(), 8);
            assert_eq!(snapshots[0].iter().filter(|i| i.enabled).count(), 2);
        }
        assert_eq!(display2.writes.load(Ordering::SeqCst), 0);
        assert_eq!(display2.resets.load(Ordering::SeqCst), resets_after_start2);
        cancel2.cancel();
        task2.await.unwrap().unwrap();
        assert!(hotkeys2.unregister_calls.load(Ordering::SeqCst) >= 1);

        // 5. Restart when hotkeysNeedSync is already false still restores enabled bindings once.
        let display3 = MockDisplay::new();
        let hotkeys3 = MockHotkeyService::new(true, None);
        let rt3 = ScreenEaseRuntime::with_full_adapters(
            dir.path().to_path_buf(),
            display3.clone(),
            Arc::new(LogicalOverlayService::default()),
            hotkeys3.clone(),
            Arc::new(LogicalTrayService::new()),
        )
        .unwrap();
        let cancel3 = CancellationToken::new();
        let runner3 = Arc::clone(&rt3);
        let token3 = cancel3.clone();
        let task3 = tokio::spawn(async move { runner3.run_service(token3).await });
        wait_for_apply(&hotkeys3, 1).await;
        let restart_status = rt3
            .execute("screenease.status.summary", json!({}))
            .await
            .unwrap();
        assert_eq!(restart_status["serviceActive"], true);
        assert_eq!(restart_status["hotkeysNeedSync"], false);
        assert_eq!(hotkeys3.apply_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            find_hotkey(&restart_status, "toggle-enabled")["state"],
            "registered"
        );
        assert_eq!(
            find_hotkey(&restart_status, "toggle-overlay")["state"],
            "registered"
        );
        assert_eq!(display3.writes.load(Ordering::SeqCst), 0);
        cancel3.cancel();
        task3.await.unwrap().unwrap();
        assert!(hotkeys3.unregister_calls.load(Ordering::SeqCst) >= 1);

        // 6. Restart encountering a new conflict sets hotkeysNeedSync=true honestly and recovers
        // cleanly via screenease.hotkeys.sync once the conflict is gone.
        let display4 = MockDisplay::new();
        let hotkeys4 = MockHotkeyService::new(true, Some("Ctrl+Alt+F9"));
        let rt4 = ScreenEaseRuntime::with_full_adapters(
            dir.path().to_path_buf(),
            display4.clone(),
            Arc::new(LogicalOverlayService::default()),
            hotkeys4.clone(),
            Arc::new(LogicalTrayService::new()),
        )
        .unwrap();
        let cancel4 = CancellationToken::new();
        let runner4 = Arc::clone(&rt4);
        let token4 = cancel4.clone();
        let task4 = tokio::spawn(async move { runner4.run_service(token4).await });
        wait_for_apply(&hotkeys4, 1).await;
        let relapsed = rt4
            .execute("screenease.status.summary", json!({}))
            .await
            .unwrap();
        assert_eq!(relapsed["serviceActive"], true);
        assert_eq!(relapsed["hotkeysNeedSync"], true);
        assert_eq!(find_hotkey(&relapsed, "toggle-enabled")["state"], "conflict");
        assert_eq!(
            find_hotkey(&relapsed, "toggle-overlay")["state"],
            "registered"
        );
        assert!(store.load().hotkeys_need_sync);

        hotkeys4.set_conflict(None);
        let recovered = rt4
            .execute("screenease.hotkeys.sync", json!({}))
            .await
            .unwrap();
        assert_eq!(recovered["needsSync"], false);
        assert_eq!(hotkeys4.apply_calls.load(Ordering::SeqCst), 2);
        assert_eq!(
            find_hotkey(&recovered, "toggle-enabled")["state"],
            "registered"
        );
        assert_eq!(
            find_hotkey(&recovered, "toggle-overlay")["state"],
            "registered"
        );
        assert!(!store.load().hotkeys_need_sync);
        assert_eq!(display4.writes.load(Ordering::SeqCst), 0);
        cancel4.cancel();
        task4.await.unwrap().unwrap();

        // 7. Migrated state with no enabled bindings clears hotkeysNeedSync cleanly on a
        // host-backed runtime without registering any enabled hotkey.
        let disabled_dir = TempDir::new("startup-hotkeys-disabled");
        let disabled_store = ScreenEaseStore::new(disabled_dir.path());
        disabled_store.save(&migrated_state(&[])).unwrap();
        let disabled_hk = MockHotkeyService::new(true, None);
        let disabled_rt = ScreenEaseRuntime::with_full_adapters(
            disabled_dir.path().to_path_buf(),
            MockDisplay::new(),
            Arc::new(LogicalOverlayService::default()),
            disabled_hk.clone(),
            Arc::new(LogicalTrayService::new()),
        )
        .unwrap();
        let disabled_cancel = CancellationToken::new();
        let disabled_runner = Arc::clone(&disabled_rt);
        let disabled_token = disabled_cancel.clone();
        let disabled_task =
            tokio::spawn(async move { disabled_runner.run_service(disabled_token).await });
        wait_for_apply(&disabled_hk, 1).await;
        let disabled_status = disabled_rt
            .execute("screenease.status.summary", json!({}))
            .await
            .unwrap();
        assert_eq!(disabled_status["serviceActive"], true);
        assert_eq!(disabled_status["hotkeysNeedSync"], false);
        assert!(!disabled_store.load().hotkeys_need_sync);
        {
            let snapshots = disabled_hk.applied_snapshots.lock().unwrap();
            assert_eq!(snapshots.len(), 1);
            assert_eq!(snapshots[0].iter().filter(|i| i.enabled).count(), 0);
        }
        disabled_cancel.cancel();
        disabled_task.await.unwrap().unwrap();
    }
}
