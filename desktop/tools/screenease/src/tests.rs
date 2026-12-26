//! Deterministic backend tests using temporary directories and recording adapters.
//! Never touches the user's real display, overlay windows, or home directory.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{Local, LocalResult, NaiveDateTime, NaiveTime, Offset, TimeZone, Utc};
use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::display::{
    BrokerOperationResult, DisplayChangeCallback, DisplayProfileIntent, DisplayService,
    DisplaySnapshot, DisplayWriterStatus, LogicalOverlayService, OverlayService,
};
use crate::gamma::{RAMP_LENGTH, build_gamma_ramp, build_identity_ramp, to_rgb_channels, to_transfer_table};
use crate::integration::{
    CARBON_CMD_KEY_MASK, CARBON_CONTROL_KEY_MASK, CARBON_OPTION_KEY_MASK, CARBON_SHIFT_KEY_MASK,
    HotkeyDiagnostic, HotkeyPressCallback, HotkeyService, HotkeySyncItem, LogicalHotkeyService,
    LogicalTrayService, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN, MacDispatchPolicy,
    ScreenFrame, TrayService, TraySnapshot, TrayStatus, WIN32_PBT_APMRESUMEAUTOMATIC,
    WIN32_PBT_APMRESUMESUSPEND, WIN32_WM_DISPLAYCHANGE, WIN32_WM_ENDSESSION,
    WIN32_WM_POWERBROADCAST, WIN32_WS_EX_LAYERED, WIN32_WS_EX_NOACTIVATE, WIN32_WS_EX_TOOLWINDOW,
    WIN32_WS_EX_TOPMOST, WIN32_WS_EX_TRANSPARENT, WIN32_WS_POPUP, build_tray_snapshot,
    decide_mac_dispatch_policy, is_session_ending_message, is_valid_overlay_rect, mac_key_code,
    parse_hotkey_gesture, plan_mac_overlay_windows, resolve_tray_action,
    should_handle_display_message, validate_and_plan_hotkeys, win32_overlay_create_style,
    win32_overlay_ex_style,
};
use crate::legacy::{import_ini_str, import_legacy_settings_json};
use crate::runtime::ScreenEaseRuntime;
use crate::shared::{
    HOTKEY_DEFINITIONS, is_night_minutes, normalize_color_hex, normalize_profile_id,
    overlay_alpha_byte, overlay_alpha_fraction, overlay_color_ref, parse_hhmm,
};
use crate::state::{
    OverlaySettings, OverlayState, ScreenEaseReminderRuntime, ScreenEaseReminderSettings,
    ScreenEaseScheduleSettings, ScreenEaseState, ScreenEaseStore, validate_settings_patch,
};

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        static SEQ: std::sync::OnceLock<AtomicUsize> = std::sync::OnceLock::new();
        let n = SEQ
            .get_or_init(|| AtomicUsize::new(1))
            .fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "mpt-screenease-{prefix}-{}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct RecordingDisplay {
    displays: Vec<DisplaySnapshot>,
    writer_available: AtomicBool,
    fail_write: AtomicBool,
    fail_reset: AtomicBool,
    writes: Mutex<Vec<DisplayProfileIntent>>,
    resets: AtomicUsize,
}

impl RecordingDisplay {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            displays: vec![DisplaySnapshot {
                id: "second".to_owned(),
                name: "Second".to_owned(),
                state: "connected".to_owned(),
                width: 1920,
                height: 1080,
                refresh_rate_hz: 60,
                orientation: "landscape".to_owned(),
                primary: true,
                detail: "Bounds 0,0 1920x1080; recording adapter".to_owned(),
            }],
            writer_available: AtomicBool::new(true),
            fail_write: AtomicBool::new(false),
            fail_reset: AtomicBool::new(false),
            writes: Mutex::new(Vec::new()),
            resets: AtomicUsize::new(0),
        })
    }

    fn write_count(&self) -> usize {
        self.writes.lock().unwrap().len()
    }

    fn writes(&self) -> Vec<DisplayProfileIntent> {
        self.writes.lock().unwrap().clone()
    }
}

impl DisplayService for RecordingDisplay {
    fn list_displays(&self) -> Vec<DisplaySnapshot> {
        self.displays.clone()
    }

    fn writer_status(&self) -> DisplayWriterStatus {
        let available = self.writer_available.load(Ordering::SeqCst);
        DisplayWriterStatus {
            available,
            state: if available {
                "ready".to_owned()
            } else {
                "remote-session".to_owned()
            },
            message: if available {
                "Recording writer ready.".to_owned()
            } else {
                "Read-only test session.".to_owned()
            },
        }
    }

    fn apply_profile(&self, intent: &DisplayProfileIntent) -> BrokerOperationResult {
        self.writes.lock().unwrap().push(intent.clone());
        if self.fail_write.load(Ordering::SeqCst) {
            BrokerOperationResult {
                success: false,
                state: "write-failed".to_owned(),
                message: "driver rejected the ramp".to_owned(),
            }
        } else {
            BrokerOperationResult {
                success: true,
                state: "applied".to_owned(),
                message: "applied to recording display".to_owned(),
            }
        }
    }

    fn reset(&self) -> Option<BrokerOperationResult> {
        self.resets.fetch_add(1, Ordering::SeqCst);
        if self.fail_reset.load(Ordering::SeqCst) {
            Some(BrokerOperationResult {
                success: false,
                state: "reset-failed".to_owned(),
                message: "SetDeviceGammaRamp failed".to_owned(),
            })
        } else {
            Some(BrokerOperationResult {
                success: true,
                state: "reset".to_owned(),
                message: "reset to identity".to_owned(),
            })
        }
    }
}

struct FailingOnceOverlay {
    attempts: AtomicUsize,
    inner: LogicalOverlayService,
}

impl FailingOnceOverlay {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            attempts: AtomicUsize::new(0),
            inner: LogicalOverlayService::default(),
        })
    }
}

impl OverlayService for FailingOnceOverlay {
    fn get_state(&self) -> OverlayState {
        self.inner.get_state()
    }

    fn apply(&self, settings: &OverlaySettings) -> anyhow::Result<OverlayState> {
        if self.attempts.fetch_add(1, Ordering::SeqCst) == 0 {
            anyhow::bail!("simulated display change");
        }
        self.inner.apply(settings)
    }

    fn hide(&self) -> anyhow::Result<OverlayState> {
        self.inner.hide()
    }
}

#[test]
fn gamma_ramp_identity_and_kelvin_math_match_legacy() {
    let identity = build_identity_ramp();
    assert_eq!(identity.red[0], 0);
    assert_eq!(identity.red[1], 257);
    assert_eq!(identity.red[RAMP_LENGTH - 1], 65_535);
    assert_eq!(identity.red, identity.green);
    assert_eq!(identity.red, identity.blue);

    let warm = to_rgb_channels(3200);
    assert_eq!(warm.red, 255);
    assert!(warm.green < 255 && warm.green > 150);
    assert!(warm.blue < warm.green);

    let cold = build_gamma_ramp(6500, 100, 2);
    assert_eq!(cold.red[0], 0);
    assert_eq!(cold.red[RAMP_LENGTH - 1], 255 * 255 + 2); // legacy step 255, then offset

    let dim = build_gamma_ramp(6500, 50, 0);
    assert!(dim.red[128] < identity.red[128]);

    let table = to_transfer_table(&identity.red, 256);
    assert_eq!(table.len(), 256);
    assert_eq!(table[0], 0.0);
    assert!((table[255] - 1.0).abs() < 1e-6);

    let scaled_table = to_transfer_table(&identity.red, 128);
    assert_eq!(scaled_table.len(), 128);
    assert!((scaled_table[127] - 1.0).abs() < 1e-6);
}

#[test]
fn profile_ids_colors_times_and_night_windows_match_legacy() {
    assert_eq!(normalize_profile_id(Some("day")), "day-office");
    assert_eq!(normalize_profile_id(Some("READING")), "long-read");
    assert_eq!(normalize_profile_id(Some("movie")), "warm-video");
    assert_eq!(normalize_profile_id(Some("health")), "low-blue-evening");
    assert_eq!(normalize_profile_id(Some("custom")), "personal");
    assert_eq!(normalize_profile_id(Some("manual")), "manual-adjustment");
    assert_eq!(normalize_profile_id(None), "personal");

    assert_eq!(normalize_color_hex(Some("ffcc88")), "#FFCC88");
    assert_eq!(normalize_color_hex(Some("invalid")), "#000000");
    assert_eq!(normalize_color_hex(Some("#abc")), "#000000");

    assert_eq!(parse_hhmm("07:00"), Some((7, 0)));
    assert_eq!(parse_hhmm("23:59"), Some((23, 59)));
    assert_eq!(parse_hhmm("24:00"), None);
    assert_eq!(parse_hhmm("7:00"), None);

    // Overnight 19:00 -> 07:00
    assert!(is_night_minutes(23 * 60 + 30, 7 * 60, 19 * 60));
    assert!(is_night_minutes(6 * 60 + 30, 7 * 60, 19 * 60));
    assert!(!is_night_minutes(12 * 60, 7 * 60, 19 * 60));
    // Same-day 01:00 -> 03:00
    assert!(is_night_minutes(2 * 60, 3 * 60, 1 * 60));
    assert!(!is_night_minutes(4 * 60, 3 * 60, 1 * 60));
    // Equal sunrise == sunset is always night (legacy contract)
    assert!(is_night_minutes(12 * 60, 7 * 60, 7 * 60));
    assert!(NaiveTime::from_hms_opt(12, 0, 0).is_some());
}

#[test]
fn reminder_state_machine_handles_work_pause_resume_short_and_long_breaks() {
    let settings = ScreenEaseReminderSettings {
        enabled: true,
        auto_start_next: false,
        focus_minutes: 25,
        short_break_minutes: 5,
        long_break_minutes: 15,
        long_break_interval: 2,
    };
    let t0 = Utc.with_ymd_and_hms(2026, 12, 26, 4, 0, 0).unwrap();
    let started = ScreenEaseReminderRuntime::start(&settings, t0);
    assert_eq!(started.phase, "work");
    assert_eq!(started.completed_work_sessions, 0);

    let paused = started.pause(t0 + chrono::Duration::minutes(10));
    assert_eq!(paused.phase, "paused");
    assert_eq!(paused.paused_remaining_seconds, Some(900));
    assert_eq!(paused.paused_from.as_deref(), Some("work"));

    let resumed = paused.resume(t0 + chrono::Duration::minutes(12));
    assert_eq!(resumed.phase, "work");
    let end = resumed.ends_at.unwrap().to_utc();
    assert_eq!(end, t0 + chrono::Duration::minutes(27));

    // Expire work #1 -> short break
    let short_break = resumed.tick(&settings, end);
    assert_eq!(short_break.phase, "short-break");
    assert_eq!(short_break.completed_work_sessions, 1);

    // Expire short break -> work #2
    let work2 = short_break.tick(&settings, short_break.ends_at.unwrap().to_utc());
    assert_eq!(work2.phase, "work");
    assert_eq!(work2.completed_work_sessions, 1);

    // Expire work #2 -> long break (interval = 2)
    let long_break = work2.tick(&settings, work2.ends_at.unwrap().to_utc());
    assert_eq!(long_break.phase, "long-break");
    assert_eq!(long_break.completed_work_sessions, 2);

    // Disabling stops timer
    let disabled = ScreenEaseReminderSettings {
        enabled: false,
        ..settings
    };
    assert_eq!(long_break.tick(&disabled, end).phase, "stopped");
}

#[test]
fn store_recovers_from_corrupt_state_using_backup_and_quarantine() {
    let dir = TempDir::new("recovery");
    let store = ScreenEaseStore::new(dir.path());
    store.ensure_defaults().unwrap();

    let mut state = store.load();
    state.active_profile_id = "long-read".to_owned();
    store.save(&state).unwrap();
    // Save again so `.bak` contains `long-read`.
    state.active_profile_id = "warm-video".to_owned();
    store.save(&state).unwrap();

    // Corrupt primary state file.
    fs::write(store.state_path(), "{broken json").unwrap();
    let recovered = store.load();
    assert_eq!(recovered.active_profile_id, "long-read");
    assert!(store.last_recovery_message().contains("backup"));
    assert!(dir.path().join("logs").join("screenease-state-recovery.log").exists());
}

#[test]
fn legacy_ini_and_json_importers_preserve_settings_contract() {
    let ini = "\
\u{FEFF}; CareUEyes sample
[screen]
mode = 1
read_brightness = 77
read_colortemp = 4800
read_night_brightness = 61
read_night_colortemp = 3900
enablesunset = 1
smooth = 0
transition_duration = 65536
[rest]
enable_rest_timer = 1
auto_restart_timer = true
work_duration = 45
short_duration = 8
long_duration = 20
long_pause_interval = 3
";
    let imported = import_ini_str(ini, "CareUEyes.ini");
    assert_eq!(imported.active_profile_id, "long-read");
    let read_prof = imported.find_profile("long-read").unwrap();
    assert_eq!(read_prof.brightness, 77);
    assert_eq!(read_prof.color_temperature, 4800);
    assert_eq!(read_prof.night_brightness, 61);
    assert_eq!(read_prof.night_color_temperature, 3900);
    assert!(imported.schedule().use_schedule);
    assert!(!imported.advanced().smooth_transitions);
    assert_eq!(imported.advanced().transition_duration_ms, 1000);
    assert_eq!(imported.reminder().focus_minutes, 45);
    assert_eq!(imported.reminder().long_break_interval, 3);
    assert!(imported.effect().enabled);

    let legacy_json = json!({
        "activeProfileId": "reading",
        "enabled": true,
        "useNightValues": true,
        "useSchedule": true,
        "sunrise": "06:30",
        "sunset": "18:30",
        "smoothTransitions": false,
        "transitionDuration": "00:00:01.500",
        "profiles": [{
            "id": "reading",
            "name": "长读柔光",
            "brightnessPercent": 80,
            "colorTemperatureKelvin": 4900,
            "nightBrightnessPercent": 70,
            "nightColorTemperatureKelvin": 4000
        }],
        "hotkeys": [{
            "action": "ToggleEnabled",
            "gesture": "Ctrl+Alt+F9",
            "enabled": true
        }]
    });
    let from_json = import_legacy_settings_json(legacy_json.as_object().unwrap());
    assert_eq!(from_json.active_profile_id, "long-read");
    assert_eq!(from_json.advanced().transition_duration_ms, 1500);
    assert_eq!(from_json.schedule().sunrise, "06:30");
    assert!(
        from_json
            .hotkeys()
            .iter()
            .any(|h| h.id == "toggle-enabled" && h.enabled)
    );
    let _ = Local::now();
}

#[tokio::test]
async fn display_change_respects_write_policy_and_restart_restores_target() {
    for hardware in [true, false] {
        let dir = TempDir::new(if hardware { "hw-true" } else { "hw-false" });
        let display = RecordingDisplay::new();
        let overlay = Arc::new(LogicalOverlayService::default());

        let rt = ScreenEaseRuntime::with_adapters(dir.path().to_path_buf(), display.clone(), overlay.clone())
            .unwrap();
        rt.initialize().await.unwrap();
        let applied = rt
            .execute(
                "screenease.profile.apply",
                json!({ "hardwareWrite": hardware, "displayId": "second" }),
            )
            .await
            .unwrap();
        assert_eq!(applied["effect"]["enabled"], true);
        rt.on_display_changed().await.unwrap();
        assert_eq!(display.write_count(), if hardware { 2 } else { 0 });
        rt.shutdown().await;

        let reopened = ScreenEaseRuntime::with_adapters(
            dir.path().to_path_buf(),
            display.clone(),
            overlay,
        )
        .unwrap();
        reopened.initialize().await.unwrap();
        reopened.shutdown().await;

        assert_eq!(display.write_count(), if hardware { 3 } else { 1 });
        assert!(display.writes().iter().all(|w| w.display_id == "second"));
    }
}

#[tokio::test]
async fn display_change_reports_rejected_write_and_clears_on_recovery() {
    let dir = TempDir::new("reject-write");
    let display = RecordingDisplay::new();
    let overlay = Arc::new(LogicalOverlayService::default());
    let rt = ScreenEaseRuntime::with_adapters(dir.path().to_path_buf(), display.clone(), overlay)
        .unwrap();
    rt.initialize().await.unwrap();
    rt.execute("screenease.profile.apply", json!({})).await.unwrap();

    display.fail_write.store(true, Ordering::SeqCst);
    rt.on_display_changed().await.unwrap();
    let failed = rt.execute("screenease.native-writer.status", json!({})).await.unwrap();
    assert_eq!(failed["state"], "write-failed");
    assert!(
        failed["message"]
            .as_str()
            .unwrap_or("")
            .contains("driver rejected the ramp")
    );

    display.fail_write.store(false, Ordering::SeqCst);
    rt.on_display_changed().await.unwrap();
    let recovered = rt.execute("screenease.native-writer.status", json!({})).await.unwrap();
    assert_ne!(recovered["state"], "write-failed");
    rt.shutdown().await;
}

#[tokio::test]
async fn failed_overlay_apply_does_not_cache_inventory_fingerprint() {
    let dir = TempDir::new("overlay-retry");
    let display = RecordingDisplay::new();
    let overlay = FailingOnceOverlay::new();
    let rt = ScreenEaseRuntime::with_adapters(
        dir.path().to_path_buf(),
        display,
        overlay.clone(),
    )
    .unwrap();
    rt.initialize().await.unwrap();
    let _ = rt
        .execute("screenease.overlay.configure", json!({ "enabled": true }))
        .await
        .unwrap();
    let _ = rt.execute("screenease.module.status", json!({})).await.unwrap();
    let _ = rt.execute("screenease.module.status", json!({})).await.unwrap();
    assert_eq!(overlay.attempts.load(Ordering::SeqCst), 2);
    rt.shutdown().await;
}

#[tokio::test]
async fn full_command_surface_and_settings_revision_conflict_work() {
    let dir = TempDir::new("commands");
    let display = RecordingDisplay::new();
    let overlay = Arc::new(LogicalOverlayService::default());
    let rt = ScreenEaseRuntime::with_adapters(dir.path().to_path_buf(), display.clone(), overlay)
        .unwrap();
    rt.initialize().await.unwrap();

    // Save custom profile + apply manual + step adjustments + disable
    let saved = rt
        .execute(
            "screenease.profile.save",
            json!({
                "id": "custom-1",
                "name": "测试方案",
                "brightness": 80,
                "colorTemperature": 4800,
                "nightBrightness": 65,
                "nightColorTemperature": 3800
            }),
        )
        .await
        .unwrap();
    assert_eq!(saved["id"], "custom-1");

    let applied = rt
        .execute(
            "screenease.effect.apply",
            json!({ "colorTemperatureKelvin": 4500, "brightnessPercent": 70 }),
        )
        .await
        .unwrap();
    assert_eq!(applied["effect"]["profileId"], "manual-adjustment");

    let brighter = rt
        .execute("screenease.effect.brightness.increase", json!({}))
        .await
        .unwrap();
    assert_eq!(brighter["effect"]["brightnessPercent"], 75);

    let warmer = rt
        .execute("screenease.effect.temperature.decrease", json!({}))
        .await
        .unwrap();
    assert_eq!(warmer["effect"]["colorTemperatureKelvin"], 4250);

    let disabled = rt.execute("screenease.effect.disable", json!({})).await.unwrap();
    assert_eq!(disabled["enabled"], false);
    assert_eq!(disabled["displayReset"]["attempted"], true);
    assert_eq!(disabled["displayReset"]["success"], true);

    // Settings read + optimistic concurrency check
    let s1 = rt.execute("screenease.settings.read", json!({})).await.unwrap();
    let rev = s1["revision"].as_u64().unwrap();
    let s2 = rt
        .execute(
            "screenease.settings.update",
            json!({
                "expectedRevision": rev,
                "patch": { "advanced": { "smoothTransitions": false, "transitionDurationMs": 1234 } }
            }),
        )
        .await
        .unwrap();
    assert_eq!(s2["revision"], rev + 1);
    assert_eq!(s2["values"]["advanced"]["smoothTransitions"], false);
    assert_eq!(s2["values"]["advanced"]["transitionDurationMs"], 1234);

    let conflict = rt
        .execute(
            "screenease.settings.update",
            json!({ "expectedRevision": rev, "patch": {} }),
        )
        .await;
    assert!(conflict.is_err());
    assert!(conflict.unwrap_err().to_string().contains("revision conflict"));

    // Reminder flow via commands
    let started = rt.execute("screenease.reminder.start", json!({})).await.unwrap();
    assert_eq!(started["phase"], "work");
    let paused = rt.execute("screenease.reminder.pause", json!({})).await.unwrap();
    assert_eq!(paused["phase"], "paused");
    let resumed = rt.execute("screenease.reminder.resume", json!({})).await.unwrap();
    assert_eq!(resumed["phase"], "work");
    let reset = rt.execute("screenease.reminder.reset", json!({})).await.unwrap();
    assert_eq!(reset["phase"], "stopped");

    // Overlay toggle
    let ov_on = rt.execute("screenease.overlay.toggle", json!({})).await.unwrap();
    assert_eq!(ov_on["settings"]["enabled"], true);
    let ov_off = rt.execute("screenease.overlay.toggle", json!({})).await.unwrap();
    assert_eq!(ov_off["settings"]["enabled"], false);

    // Status summary includes all expected keys
    let status = rt.execute("screenease.status.summary", json!({})).await.unwrap();
    assert_eq!(status["moduleId"], "screenease");
    assert!(status.get("profiles").is_some());
    assert!(status.get("displays").is_some());
    assert!(status.get("hotkeys").is_some());
    assert!(status.get("settingsRevision").is_some());

    // Service unit validation rejects unknown unit names
    let cancel = CancellationToken::new();
    let bad_unit = crate::run(dir.path().to_path_buf(), "other.service".to_owned(), cancel).await;
    assert!(bad_unit.is_err());

    rt.shutdown().await;
}

#[tokio::test]
async fn service_loop_is_event_driven_and_cancels_cleanly() {
    let dir = TempDir::new("service-loop");
    let display = RecordingDisplay::new();
    let overlay = Arc::new(LogicalOverlayService::default());
    let rt = ScreenEaseRuntime::with_adapters(dir.path().to_path_buf(), display.clone(), overlay)
        .unwrap();
    rt.execute(
        "screenease.profile.apply",
        json!({ "profileId": "long-read", "hardwareWrite": true }),
    )
    .await
    .unwrap();
    let writes_before = display.write_count();

    let cancel = CancellationToken::new();
    let runner_rt = Arc::clone(&rt);
    let runner_cancel = cancel.clone();
    let handle = tokio::spawn(async move { runner_rt.run_service(runner_cancel).await });

    // Wait briefly for initial reapply inside run_service.
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert_eq!(display.write_count(), writes_before + 1);

    // Display-change notification wakes the idle loop immediately without polling.
    rt.notify_display_changed();
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert_eq!(display.write_count(), writes_before + 2);

    // Service state reports active while running.
    let state = rt.execute("screenease.service.state", json!({})).await.unwrap();
    assert_eq!(state["state"], "active");

    // Cancellation stops cleanly and resets the display gamma ramp.
    cancel.cancel();
    handle.await.unwrap().unwrap();
    assert!(display.resets.load(Ordering::SeqCst) >= 1);

    let after = rt.execute("screenease.service.state", json!({})).await.unwrap();
    assert_eq!(after["state"], "idle");
}

struct RecordingHotkeyService {
    host_backed: bool,
    apply_calls: AtomicUsize,
    unregister_calls: AtomicUsize,
    last_items: Mutex<Vec<HotkeySyncItem>>,
    diagnostics: Mutex<Vec<HotkeyDiagnostic>>,
    handler: Mutex<Option<HotkeyPressCallback>>,
}

impl RecordingHotkeyService {
    fn new(host_backed: bool) -> Arc<Self> {
        Arc::new(Self {
            host_backed,
            apply_calls: AtomicUsize::new(0),
            unregister_calls: AtomicUsize::new(0),
            last_items: Mutex::new(Vec::new()),
            diagnostics: Mutex::new(Vec::new()),
            handler: Mutex::new(None),
        })
    }

    fn fire(&self, id: &str) {
        let cb = self.handler.lock().unwrap().clone();
        if let Some(cb) = cb {
            cb(id.to_owned());
        }
    }
}

impl HotkeyService for RecordingHotkeyService {
    fn is_host_backed(&self) -> bool {
        self.host_backed
    }

    fn apply(&self, bindings: &[HotkeySyncItem]) -> Vec<HotkeyDiagnostic> {
        self.apply_calls.fetch_add(1, Ordering::SeqCst);
        *self.last_items.lock().unwrap() = bindings.to_vec();
        let diags = validate_and_plan_hotkeys(
            bindings,
            if self.host_backed {
                "registered"
            } else {
                "pending"
            },
            "Recorded.",
        );
        *self.diagnostics.lock().unwrap() = diags.clone();
        diags
    }

    fn diagnostics(&self) -> Vec<HotkeyDiagnostic> {
        self.diagnostics.lock().unwrap().clone()
    }

    fn set_press_handler(&self, handler: Option<HotkeyPressCallback>) {
        *self.handler.lock().unwrap() = handler;
    }

    fn unregister_all(&self) {
        self.unregister_calls.fetch_add(1, Ordering::SeqCst);
    }
}

struct TrackingOverlay {
    inner: LogicalOverlayService,
    fail_hide: AtomicBool,
    watch_calls: AtomicUsize,
    unwatch_calls: AtomicUsize,
    shutdown_calls: AtomicUsize,
    session_end_cb: Mutex<Option<DisplayChangeCallback>>,
}

impl TrackingOverlay {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: LogicalOverlayService::default(),
            fail_hide: AtomicBool::new(false),
            watch_calls: AtomicUsize::new(0),
            unwatch_calls: AtomicUsize::new(0),
            shutdown_calls: AtomicUsize::new(0),
            session_end_cb: Mutex::new(None),
        })
    }

    fn trigger_session_end(&self) {
        let cb = self.session_end_cb.lock().unwrap().clone();
        if let Some(cb) = cb {
            cb();
        }
    }
}

impl OverlayService for TrackingOverlay {
    fn get_state(&self) -> OverlayState {
        self.inner.get_state()
    }

    fn apply(&self, settings: &OverlaySettings) -> anyhow::Result<OverlayState> {
        self.inner.apply(settings)
    }

    fn hide(&self) -> anyhow::Result<OverlayState> {
        if self.fail_hide.load(Ordering::SeqCst) {
            anyhow::bail!("simulated overlay hide error");
        }
        self.inner.hide()
    }

    fn watch_displays(&self, _callback: DisplayChangeCallback) -> anyhow::Result<()> {
        self.watch_calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn unwatch_displays(&self) {
        self.unwatch_calls.fetch_add(1, Ordering::SeqCst);
    }

    fn set_session_end_handler(&self, callback: Option<DisplayChangeCallback>) {
        *self.session_end_cb.lock().unwrap() = callback;
    }

    fn shutdown(&self) {
        self.shutdown_calls.fetch_add(1, Ordering::SeqCst);
        let _ = self.hide();
    }
}

struct RecordingTrayService {
    inner: LogicalTrayService,
    clear_calls: AtomicUsize,
}

impl RecordingTrayService {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: LogicalTrayService::new(),
            clear_calls: AtomicUsize::new(0),
        })
    }
}

impl TrayService for RecordingTrayService {
    fn sync_menu(&self, snapshot: &TraySnapshot) -> TrayStatus {
        self.inner.sync_menu(snapshot)
    }

    fn status(&self) -> TrayStatus {
        self.inner.status()
    }

    fn clear(&self) {
        self.clear_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.clear();
    }
}

#[derive(Clone, Copy)]
struct SyntheticDstTz;

impl TimeZone for SyntheticDstTz {
    type Offset = chrono::FixedOffset;

    fn from_offset(_offset: &Self::Offset) -> Self {
        SyntheticDstTz
    }

    fn offset_from_local_date(&self, local: &chrono::NaiveDate) -> LocalResult<Self::Offset> {
        let dt = local.and_hms_opt(12, 0, 0).unwrap();
        self.offset_from_local_datetime(&dt)
    }

    fn offset_from_local_datetime(
        &self,
        local: &NaiveDateTime,
    ) -> LocalResult<Self::Offset> {
        // Synthetic DST spring-forward on 2026-03-08: 02:00..03:00 does not exist,
        // before 02:00 is -05:00, from 03:00 onward is -04:00.
        let gap_start = chrono::NaiveDate::from_ymd_opt(2026, 3, 8)
            .unwrap()
            .and_hms_opt(2, 0, 0)
            .unwrap();
        let gap_end = chrono::NaiveDate::from_ymd_opt(2026, 3, 8)
            .unwrap()
            .and_hms_opt(3, 0, 0)
            .unwrap();
        let std_off = chrono::FixedOffset::west_opt(5 * 3600).unwrap();
        let dst_off = chrono::FixedOffset::west_opt(4 * 3600).unwrap();
        if *local < gap_start {
            LocalResult::Single(std_off)
        } else if *local < gap_end {
            LocalResult::None
        } else {
            LocalResult::Single(dst_off)
        }
    }

    fn offset_from_utc_date(&self, utc: &chrono::NaiveDate) -> Self::Offset {
        let dt = utc.and_hms_opt(12, 0, 0).unwrap();
        self.offset_from_utc_datetime(&dt)
    }

    fn offset_from_utc_datetime(&self, utc: &NaiveDateTime) -> Self::Offset {
        let switch_utc = chrono::NaiveDate::from_ymd_opt(2026, 3, 8)
            .unwrap()
            .and_hms_opt(7, 0, 0)
            .unwrap();
        if *utc < switch_utc {
            chrono::FixedOffset::west_opt(5 * 3600).unwrap()
        } else {
            chrono::FixedOffset::west_opt(4 * 3600).unwrap()
        }
    }
}

#[test]
fn hotkey_gesture_parser_and_cross_platform_key_mappings_match_legacy() {
    for def in HOTKEY_DEFINITIONS {
        let parsed = parse_hotkey_gesture(def.default_gesture, true)
            .unwrap_or_else(|e| panic!("default gesture '{}' failed: {e}", def.default_gesture));
        assert_eq!(parsed.normalized, def.default_gesture);
        assert!(parsed.mac_key_code().is_some());
        assert_eq!(parsed.windows_modifiers() & MOD_NOREPEAT, MOD_NOREPEAT);
    }

    let alias = parse_hotkey_gesture("command + option + shift + control + esc", true).unwrap();
    assert_eq!(alias.normalized, "Ctrl+Alt+Shift+Win+Escape");
    assert_eq!(
        alias.modifiers,
        MOD_CONTROL | MOD_ALT | MOD_SHIFT | MOD_WIN
    );
    assert_eq!(
        alias.carbon_modifiers(),
        CARBON_CONTROL_KEY_MASK | CARBON_OPTION_KEY_MASK | CARBON_SHIFT_KEY_MASK | CARBON_CMD_KEY_MASK
    );
    assert_eq!(mac_key_code(alias.virtual_key), Some(0x35));

    assert!(parse_hotkey_gesture("F9", true).is_err());
    assert!(parse_hotkey_gesture("F9", false).is_ok());
    assert!(parse_hotkey_gesture("Ctrl+Alt+A+B", true).is_err());
    assert!(parse_hotkey_gesture("Ctrl+Alt+", true).is_err());
    assert!(parse_hotkey_gesture("Ctrl+UnknownKey", true).is_err());
}

#[test]
fn night_schedule_handles_dst_spring_forward_gap_and_boundaries() {
    let tz = SyntheticDstTz;
    let schedule = ScreenEaseScheduleSettings {
        use_night_values: true,
        use_schedule: true,
        sunrise: "02:30".to_owned(), // falls inside spring-forward gap on 2026-03-08
        sunset: "19:00".to_owned(),
    };
    let before_gap_utc = Utc.with_ymd_and_hms(2026, 3, 8, 6, 30, 0).unwrap(); // 01:30 -05:00
    let before_gap = tz.from_utc_datetime(&before_gap_utc.naive_utc());
    assert!(schedule.is_night_in_tz(before_gap));
    let next = schedule.next_transition_in_tz(before_gap, &tz).unwrap();
    // First valid minute after 02:00..03:00 gap is 03:00 -04:00 == 07:00 UTC.
    assert_eq!(next, Utc.with_ymd_and_hms(2026, 3, 8, 7, 0, 0).unwrap());

    // Equal sunrise == sunset never schedules a transition and is always night.
    let always_night = ScreenEaseScheduleSettings {
        use_night_values: true,
        use_schedule: true,
        sunrise: "07:00".to_owned(),
        sunset: "07:00".to_owned(),
    };
    assert!(always_night.is_night_in_tz(before_gap));
    assert!(always_night.next_transition_in_tz(before_gap, &tz).is_none());

    // Disabled schedule never wakes.
    let off = ScreenEaseScheduleSettings {
        use_schedule: false,
        ..schedule
    };
    assert!(off.next_transition_in_tz(before_gap, &tz).is_none());
    assert_eq!(before_gap.offset().fix().local_minus_utc(), -5 * 3600);
}

#[test]
fn mac_and_win32_overlay_planning_helpers_enforce_click_through_and_safety() {
    assert_eq!(
        decide_mac_dispatch_policy(true, true, 1),
        MacDispatchPolicy::DirectMainThread
    );
    assert_eq!(
        decide_mac_dispatch_policy(false, true, 2),
        MacDispatchPolicy::DispatchToMainQueue
    );
    assert_eq!(
        decide_mac_dispatch_policy(false, false, 2),
        MacDispatchPolicy::UnavailableNoAppKit
    );
    assert_eq!(
        decide_mac_dispatch_policy(true, true, 0),
        MacDispatchPolicy::UnavailableNoDisplays
    );

    let settings = OverlaySettings {
        enabled: true,
        opacity_percent: 120, // clamps to 95
        color_hex: "ffc98a".to_owned(),
    };
    let screens = [
        ScreenFrame {
            x: 0.0,
            y: 0.0,
            width: 1728.0,
            height: 1117.0,
        },
        ScreenFrame {
            x: 1728.0,
            y: 0.0,
            width: 0.0,
            height: 1080.0, // filtered out
        },
    ];
    let specs = plan_mac_overlay_windows(&settings, &screens);
    assert_eq!(specs.len(), 1);
    let spec = &specs[0];
    assert!(spec.ignores_mouse_events);
    assert!(!spec.hides_on_deactivate);
    assert!(!spec.opaque);
    assert!(!spec.has_shadow);
    assert!(!spec.can_hide);
    assert!(spec.excluded_from_windows_menu);
    assert!((spec.alpha - overlay_alpha_fraction(95)).abs() < 1e-9);
    assert_eq!(overlay_alpha_byte(95), 242);
    assert_eq!(overlay_color_ref("#FF8800"), 0x0000_88FF);

    let ex = win32_overlay_ex_style();
    assert_ne!(ex & WIN32_WS_EX_LAYERED, 0);
    assert_ne!(ex & WIN32_WS_EX_TRANSPARENT, 0);
    assert_ne!(ex & WIN32_WS_EX_TOOLWINDOW, 0);
    assert_ne!(ex & WIN32_WS_EX_TOPMOST, 0);
    assert_ne!(ex & WIN32_WS_EX_NOACTIVATE, 0);
    // Created hidden without WS_VISIBLE so SetLayeredWindowAttributes executes before reveal.
    assert_eq!(win32_overlay_create_style(), WIN32_WS_POPUP);
    assert!(should_handle_display_message(WIN32_WM_DISPLAYCHANGE, 0));
    assert!(should_handle_display_message(
        WIN32_WM_POWERBROADCAST,
        WIN32_PBT_APMRESUMEAUTOMATIC
    ));
    assert!(should_handle_display_message(
        WIN32_WM_POWERBROADCAST,
        WIN32_PBT_APMRESUMESUSPEND
    ));
    assert!(!should_handle_display_message(WIN32_WM_POWERBROADCAST, 4));
    assert!(is_session_ending_message(WIN32_WM_ENDSESSION, 1));
    assert!(!is_session_ending_message(WIN32_WM_ENDSESSION, 0));
    assert!(is_valid_overlay_rect(1920, 1080));
    assert!(!is_valid_overlay_rect(0, 1080));
}

#[test]
fn validate_settings_patch_checks_hotkeys_while_preserving_value_clamping() {
    let clamped = json!({
        "advanced": { "transitionDurationMs": 999_999 },
        "overlay": { "opacityPercent": 125, "colorHex": "cc8844" },
        "reminder": { "focusMinutes": 999 }
    });
    assert!(validate_settings_patch(clamped.as_object().unwrap()).is_empty());

    let bad_hotkeys = json!({
        "hotkeys": [
            { "id": "unknown", "gesture": "Ctrl+Alt+A", "enabled": true },
            { "id": "toggle-enabled", "gesture": "F9", "enabled": true },
            { "id": "brightness-up", "gesture": "Ctrl+Alt+Up", "enabled": true },
            { "id": "brightness-down", "gesture": "ctrl+alt+up", "enabled": true }
        ]
    });
    let errors = validate_settings_patch(bad_hotkeys.as_object().unwrap());
    assert!(errors.iter().any(|e| e.contains("unsupported")));
    assert!(errors.iter().any(|e| e.contains("modifier")));
    assert!(errors.iter().any(|e| e.contains("conflicts")));
}

#[test]
fn store_imports_explicit_legacy_settings_file_on_first_run_and_generated_ids() {
    let dir = TempDir::new("legacy-store");
    let legacy_path = dir.path().join("legacy-settings.json");
    fs::write(
        &legacy_path,
        serde_json::to_vec_pretty(&json!({
            "enabled": true,
            "activeProfileId": "reading",
            "profiles": [{
                "id": "reading",
                "name": "长读柔光",
                "brightnessPercent": 82,
                "colorTemperatureKelvin": 4700
            }]
        }))
        .unwrap(),
    )
    .unwrap();
    let store = ScreenEaseStore::with_legacy_settings_path(dir.path(), Some(legacy_path));
    store.ensure_defaults().unwrap();
    let imported = store.load();
    assert_eq!(imported.active_profile_id, "long-read");
    assert!(imported.effect().enabled);
    assert_eq!(imported.find_profile("long-read").unwrap().color_temperature, 4700);

    // Generated profile ID replacement on an existing state file.
    let dir2 = TempDir::new("legacy-store-replace");
    let legacy_path2 = dir2.path().join("legacy-settings.json");
    fs::write(
        &legacy_path2,
        serde_json::to_vec_pretty(&json!({
            "enabled": true,
            "activeProfileId": "long-read",
            "profiles": [{
                "id": "long-read",
                "name": "长读柔光",
                "brightnessPercent": 80,
                "colorTemperatureKelvin": 4800
            }]
        }))
        .unwrap(),
    )
    .unwrap();
    let seed = ScreenEaseStore::new(dir2.path());
    let mut generated = ScreenEaseState::default();
    generated.active_profile_id = "reading".to_owned();
    generated.profiles = vec![crate::state::ScreenEaseProfile {
        id: "reading".to_owned(),
        name: "Reading".to_owned(),
        brightness: 85,
        color_temperature: 5000,
        night_brightness: 75,
        night_color_temperature: 4200,
    }];
    seed.save(&generated).unwrap();

    let migrating = ScreenEaseStore::with_legacy_settings_path(dir2.path(), Some(legacy_path2));
    migrating.ensure_defaults().unwrap();
    let replaced = migrating.load();
    assert_eq!(replaced.active_profile_id, "long-read");
    assert_eq!(replaced.find_profile("long-read").unwrap().color_temperature, 4800);
    assert!(!replaced.profiles.iter().any(|p| p.id == "reading"));
}

#[test]
fn tray_snapshot_tracks_reminder_phases_and_resolves_actions() {
    let mut state = ScreenEaseState::default();
    let hidden = OverlayState::hidden("#FFC98A", "Hidden");
    let stopped_tray = build_tray_snapshot(&state, &hidden);
    assert!(stopped_tray.items.iter().any(|i| i.id == "reminder-start"));
    assert_eq!(
        resolve_tray_action(&stopped_tray, "profile:long-read"),
        Some((
            "screenease.profile.apply".to_owned(),
            json!({ "profileId": "long-read" })
        ))
    );

    let t0 = Utc.with_ymd_and_hms(2026, 12, 26, 8, 0, 0).unwrap();
    let started = ScreenEaseReminderRuntime::start(&state.reminder(), t0);
    state.reminder_state = Some(started.clone());
    let work_tray = build_tray_snapshot(&state, &hidden);
    assert!(work_tray.items.iter().any(|i| i.id == "reminder-pause"));
    assert!(work_tray.items.iter().any(|i| i.id == "reminder-reset"));

    state.reminder_state = Some(started.pause(t0 + chrono::Duration::minutes(5)));
    let paused_tray = build_tray_snapshot(&state, &hidden);
    assert!(paused_tray.items.iter().any(|i| i.id == "reminder-resume"));
    assert_eq!(
        resolve_tray_action(&paused_tray, "reminder-resume").map(|(c, _)| c),
        Some("screenease.reminder.resume".to_owned())
    );
}

#[tokio::test]
async fn hotkeys_sync_only_on_change_clear_flag_and_dispatch_runtime_actions() {
    let dir = TempDir::new("hotkey-integration");
    let display = RecordingDisplay::new();
    let overlay = TrackingOverlay::new();
    let hotkeys = RecordingHotkeyService::new(true);
    let tray = RecordingTrayService::new();
    let rt = ScreenEaseRuntime::with_full_adapters(
        dir.path().to_path_buf(),
        display.clone(),
        overlay.clone(),
        hotkeys.clone(),
        tray.clone(),
    )
    .unwrap();

    // Configure one enabled hotkey via command and verify sync clears hotkeys_need_sync.
    let configured = rt
        .execute(
            "screenease.hotkeys.configure",
            json!({
                "id": "toggle-enabled",
                "gesture": "Ctrl+Alt+F9",
                "enabled": true
            }),
        )
        .await
        .unwrap();
    assert_eq!(configured["needsSync"], false);
    assert_eq!(configured["hostBacked"], true);
    assert_eq!(hotkeys.apply_calls.load(Ordering::SeqCst), 1);
    {
        let synced = hotkeys.last_items.lock().unwrap();
        assert_eq!(synced.len(), 8);
        assert!(
            synced
                .iter()
                .any(|item| item.id == "toggle-enabled" && item.enabled && item.gesture == "Ctrl+Alt+F9")
        );
        assert_eq!(synced.iter().filter(|item| item.enabled).count(), 1);
    }

    // Unrelated partial settings update must not re-sync hotkeys.
    let s1 = rt.execute("screenease.settings.read", json!({})).await.unwrap();
    let rev = s1["revision"].as_u64().unwrap();
    rt.execute(
        "screenease.settings.update",
        json!({
            "expectedRevision": rev,
            "patch": { "advanced": { "smoothTransitions": false, "transitionDurationMs": 500 } }
        }),
    )
    .await
    .unwrap();
    assert_eq!(hotkeys.apply_calls.load(Ordering::SeqCst), 1);

    // Logical-only fallback preserves hotkeys_need_sync when configuring.
    let logical_hk = Arc::new(LogicalHotkeyService::new());
    let dir2 = TempDir::new("hotkey-logical");
    let rt2 = ScreenEaseRuntime::with_full_adapters(
        dir2.path().to_path_buf(),
        display.clone(),
        Arc::new(LogicalOverlayService::default()),
        logical_hk,
        RecordingTrayService::new(),
    )
    .unwrap();
    let cfg2 = rt2
        .execute(
            "screenease.hotkeys.configure",
            json!({ "id": "toggle-overlay", "gesture": "Ctrl+Alt+D", "enabled": true }),
        )
        .await
        .unwrap();
    assert_eq!(cfg2["needsSync"], true);
    assert_eq!(cfg2["hostBacked"], false);

    // Hotkey press inside run_service executes command without deadlocking.
    let cancel = CancellationToken::new();
    let runner_rt = Arc::clone(&rt);
    let runner_cancel = cancel.clone();
    let handle = tokio::spawn(async move { runner_rt.run_service(runner_cancel).await });
    tokio::time::sleep(Duration::from_millis(40)).await;
    hotkeys.fire("toggle-enabled");
    tokio::time::sleep(Duration::from_millis(40)).await;
    let effect = rt.execute("screenease.effect.status", json!({})).await.unwrap();
    assert_eq!(effect["enabled"], true);

    // Tray invoke toggles overlay cleanly.
    let invoked = rt
        .execute("screenease.tray.invoke", json!({ "actionId": "toggle-overlay" }))
        .await
        .unwrap();
    assert_eq!(invoked["settings"]["enabled"], true);
    assert!(tray.inner.sync_count() >= 2);

    // Shutdown cleans up overlay, hotkeys, tray, and resets gamma even if overlay.hide fails.
    overlay.fail_hide.store(true, Ordering::SeqCst);
    let resets_before = display.resets.load(Ordering::SeqCst);
    cancel.cancel();
    handle.await.unwrap().unwrap();
    assert_eq!(overlay.watch_calls.load(Ordering::SeqCst), 1);
    assert_eq!(overlay.unwatch_calls.load(Ordering::SeqCst), 1);
    assert_eq!(overlay.shutdown_calls.load(Ordering::SeqCst), 1);
    assert!(hotkeys.unregister_calls.load(Ordering::SeqCst) >= 1);
    assert!(tray.clear_calls.load(Ordering::SeqCst) >= 1);
    assert_eq!(display.resets.load(Ordering::SeqCst), resets_before + 1);
}

#[tokio::test]
async fn pre_cancelled_service_and_session_end_restore_cleanly() {
    let dir = TempDir::new("pre-cancel");
    let display = RecordingDisplay::new();
    let overlay = TrackingOverlay::new();
    let hotkeys = RecordingHotkeyService::new(true);
    let tray = RecordingTrayService::new();
    let rt = ScreenEaseRuntime::with_full_adapters(
        dir.path().to_path_buf(),
        display.clone(),
        overlay.clone(),
        hotkeys.clone(),
        tray.clone(),
    )
    .unwrap();
    rt.execute(
        "screenease.profile.apply",
        json!({ "profileId": "long-read", "hardwareWrite": true }),
    )
    .await
    .unwrap();
    let writes_before = display.write_count();

    // Already-cancelled token performs no startup writes or watcher registration.
    let pre_cancel = CancellationToken::new();
    pre_cancel.cancel();
    rt.run_service(pre_cancel).await.unwrap();
    assert_eq!(display.write_count(), writes_before);
    assert_eq!(overlay.watch_calls.load(Ordering::SeqCst), 0);

    // Session-ending callback (WM_ENDSESSION) exits loop and resets gamma once.
    let cancel = CancellationToken::new();
    let runner_rt = Arc::clone(&rt);
    let runner_cancel = cancel.clone();
    let handle = tokio::spawn(async move { runner_rt.run_service(runner_cancel).await });
    tokio::time::sleep(Duration::from_millis(40)).await;
    let resets_before = display.resets.load(Ordering::SeqCst);
    overlay.trigger_session_end();
    handle.await.unwrap().unwrap();
    assert_eq!(display.resets.load(Ordering::SeqCst), resets_before + 1);

    // Calling shutdown a second time does not double-reset.
    rt.shutdown().await;
    assert_eq!(display.resets.load(Ordering::SeqCst), resets_before + 1);
}
