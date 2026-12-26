//! Pure UI logic and real CPUI Offscreen tests (runnable with `--no-default-features --features ui`).

use cpui::{App, Context, Key, Offscreen, Theme, Ui};
use mpt_input_monitor::ui::Page;
use mpt_input_monitor::ui::calendar::CivilDate;
use mpt_input_monitor::ui::format::{
    format_compact_duration, format_count, format_distance, format_duration, format_hold,
    format_mm_ss, key_display_label,
};
use mpt_input_monitor::ui::palette::{category_color, heat_color};
use mpt_input_monitor::ui::rest_overlay::{
    REST_WINDOW_ID, RestReminderAction, RestReminderState, RestReminderWindow, rest_window_options,
};
use mpt_input_monitor::ui::settings_panel::SettingsDraft;
use serde_json::{Value, json};

struct PageHarness {
    page: Page,
    snapshot: Value,
    commands: Vec<(String, Value)>,
}

impl PageHarness {
    fn new(snapshot: Value) -> Self {
        Self {
            page: Page::default(),
            snapshot,
            commands: Vec::new(),
        }
    }
}

impl App for PageHarness {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        if let Some(cmd) = self.page.show(ui, &self.snapshot) {
            self.commands.push(cmd);
        }
    }
}

fn sample_stats_snapshot(resting: bool, remaining: i64, route: &str) -> Value {
    let zeros = vec![0; 24];
    json!({
        "_command": "input-monitor.stats",
        "_route": route,
        "_busy": false,
        "selectedDay": "2026-08-18",
        "grain": "day",
        "dimension": "mouse",
        "category": "",
        "selectedDayAppSeconds": 3600.0,
        "todayAppSeconds": 3600.0,
        "selectedDayInteraction": 1800.0,
        "overview": {
            "day": "2026-08-18",
            "keyCount": 1240,
            "clickCount": 320,
            "scrollCount": 88,
            "moveDistance": 12500.0,
            "keyDurationMs": 95000,
            "activeInputSeconds": 1400.0,
            "activeAppSeconds": 3600.0,
            "interactionSeconds": 1800.0
        },
        "snapshot": {
            "metrics": {
                "day": "2026-08-18",
                "keyCount": 1240,
                "clickCount": 320,
                "scrollCount": 88,
                "moveDistance": 12500.0,
                "keyDurationMs": 95000,
                "activeInputSeconds": 1400.0,
                "activeAppSeconds": 3600.0,
                "interactionSeconds": 1800.0
            },
            "fatigue": {
                "value": 65.0,
                "threshold": 100.0,
                "isResting": resting,
                "isPaused": false,
                "percentage": 65
            },
            "frontAppName": "VS Code",
            "captureRunning": false,
            "screenLocked": false,
            "storageNotice": null,
            "restRemainingSeconds": remaining,
            "restTotalSeconds": 300
        },
        "hourlyActivity": [0, 0, 0, 0, 0, 0, 0, 0, 120, 600, 900, 300, 0, 0, 480, 720, 600, 0, 0, 0, 0, 0, 0, 0],
        "perDayActivity": [],
        "recent7Hourly": [
            { "day": "2026-08-12", "hourly": zeros },
            { "day": "2026-08-13", "hourly": zeros },
            { "day": "2026-08-14", "hourly": zeros },
            { "day": "2026-08-15", "hourly": zeros },
            { "day": "2026-08-16", "hourly": zeros },
            { "day": "2026-08-17", "hourly": zeros },
            { "day": "2026-08-18", "hourly": [0, 0, 0, 0, 0, 0, 0, 0, 10, 40, 60, 20, 0, 0, 30, 50, 45, 0, 0, 0, 0, 0, 0, 0] }
        ],
        "keyHeat": [
            { "label": "字母", "count": 820 },
            { "label": "空格与换行", "count": 190 }
        ],
        "trackScreens": [
            {
                "name": "主屏",
                "isPrimary": true,
                "sampleCount": 3,
                "counts": [1, 0, 2, 0],
                "cols": 2,
                "rows": 2,
                "width": 1920,
                "height": 1080
            }
        ],
        "apps": [
            {
                "appName": "VS Code",
                "bundleId": "code.exe",
                "category": "development",
                "categoryLabel": "开发",
                "totalSeconds": 2400.0
            },
            {
                "appName": "Chrome",
                "bundleId": "chrome.exe",
                "category": "browser",
                "categoryLabel": "浏览器",
                "totalSeconds": 1200.0
            }
        ],
        "perMinute": [
            { "minute": 540, "count": 12 },
            { "minute": 600, "count": 40 }
        ],
        "perDayFrequency": [],
        "heatDayValues": {},
        "weekAlignedStart": "2026-08-18",
        "weekDays": 1,
        "settings": {
            "remindIntervalMinutes": 20.0,
            "restDurationSeconds": 300,
            "privacyMode": true,
            "captureEnabled": false,
            "categoryOverrides": {
                "notepad.exe": "office"
            }
        }
    })
}

fn avg_luminance(pixels: &[u32]) -> f64 {
    if pixels.is_empty() {
        return 0.0;
    }
    let sum: f64 = pixels
        .iter()
        .map(|&p| {
            let r = ((p >> 16) & 0xFF) as f64;
            let g = ((p >> 8) & 0xFF) as f64;
            let b = (p & 0xFF) as f64;
            0.299 * r + 0.587 * g + 0.114 * b
        })
        .sum();
    sum / pixels.len() as f64
}

#[test]
fn history_shifts_by_calendar_period_including_leap_days() {
    assert_eq!(
        CivilDate::parse("2024-03-01")
            .unwrap()
            .shift_period("day", -1)
            .format(),
        "2024-02-29"
    );
    assert_eq!(
        CivilDate::parse("2026-03-31")
            .unwrap()
            .shift_period("month", -1)
            .format(),
        "2026-02-01"
    );
    assert_eq!(
        CivilDate::parse("2026-01-31")
            .unwrap()
            .shift_period("quarter", -1)
            .format(),
        "2025-10-01"
    );
    assert_eq!(
        CivilDate::parse("2024-02-29")
            .unwrap()
            .shift_period("year", 1)
            .format(),
        "2025-01-01"
    );
}

#[test]
fn period_labels_and_heat_day_labels() {
    let d = CivilDate::parse("2026-08-18").unwrap();
    assert_eq!(d.period_label("day"), "2026/8/18");
    assert_eq!(d.period_label("month"), "2026年8月");
    assert_eq!(d.period_label("quarter"), "2026年第3季度");
    assert_eq!(d.period_label("year"), "2026年");

    assert_eq!(d.heat_day_label(Some(d)), "今天");
    assert_eq!(d.add_days(-1).heat_day_label(Some(d)), "昨天");
    assert_eq!(d.add_days(-2).heat_day_label(Some(d)), "08-16");
}

#[test]
fn format_helpers_match_legacy_surface_and_format_keys() {
    assert_eq!(format_count(12_345), "12,345");
    assert_eq!(format_duration(3720.0), "1 小时 2 分");
    assert_eq!(format_duration(45.0), "45 秒");
    assert_eq!(format_compact_duration(3660.0), "1小时1分");
    assert_eq!(format_compact_duration(125.0), "2分钟");
    assert_eq!(format_hold(65_000), "1分5秒");
    assert_eq!(format_distance(500.0), "500px");
    assert_eq!(format_distance(2_500.0), "2.5k px");
    assert_eq!(format_mm_ss(125), "02:05");
    assert_eq!(key_display_label("字母"), "字母");
    assert_eq!(key_display_label("空格与换行"), "空格与换行");
    assert_eq!(key_display_label("key:13"), "回车");
    assert_eq!(key_display_label(" "), "空格");
    assert_eq!(key_display_label("\t"), "Tab");
    assert_eq!(key_display_label("a"), "a");
    assert_eq!(key_display_label("key:116"), "F5");
}

#[test]
fn settings_draft_loads_and_clamps_patch_with_privacy_and_autostart() {
    let mut draft = SettingsDraft::default();
    assert!(!draft.privacy_mode);
    assert!(!draft.launch_at_login);
    assert!(draft.capture_enabled);

    draft.load_from_value(&json!({
        "remindIntervalMinutes": 25.0,
        "restDurationSeconds": 180,
        "privacyMode": true,
        "launchAtLogin": true,
        "captureEnabled": false,
        "categoryOverrides": {
            "notepad.exe": "office"
        }
    }));
    assert_eq!(draft.remind_interval_minutes, 25.0);
    assert_eq!(draft.rest_duration_seconds, 180);
    assert!(draft.privacy_mode);
    assert!(draft.launch_at_login);
    assert!(!draft.capture_enabled);
    assert_eq!(draft.category_overrides.len(), 1);
    assert!(!draft.dirty);
    assert!(!draft.pending_save);

    draft.remind_interval_minutes = 999.0;
    draft.rest_duration_seconds = 1;
    draft.privacy_mode = false;
    draft.launch_at_login = true;
    let patch = draft.to_patch_json();
    assert_eq!(patch["values"]["remindIntervalMinutes"], 120.0);
    assert_eq!(patch["values"]["restDurationSeconds"], 10);
    assert_eq!(patch["values"]["privacyMode"], false);
    assert_eq!(patch["values"]["launchAtLogin"], true);
}

#[test]
fn palette_colors_are_finite_and_distinct() {
    let empty = heat_color(0.0, 10.0, false);
    let high = heat_color(10.0, 10.0, false);
    assert_ne!(empty, high);
    assert_ne!(category_color("development"), category_color("social"));
}

#[test]
fn page_handle_ui_event_updates_rest_pause_and_capture_state() {
    let mut page = Page::default();
    page.handle_ui_event(&json!({
        "seq": 1,
        "type": "restReminderRequested",
        "windowId": REST_WINDOW_ID,
        "totalSeconds": 240,
        "remainingSeconds": 240,
        "manual": true
    }));
    assert!(page.is_resting());
    assert_eq!(page.rest_total_seconds(), 240);
    assert_eq!(page.rest_remaining_seconds(), 240);

    page.handle_ui_event(&json!({
        "seq": 2,
        "type": "restCountdownUpdated",
        "windowId": REST_WINDOW_ID,
        "totalSeconds": 240,
        "remainingSeconds": 180
    }));
    assert_eq!(page.rest_remaining_seconds(), 180);

    page.handle_ui_event(&json!({
        "seq": 3,
        "type": "captureStateChanged",
        "enabled": true,
        "running": false,
        "reason": "input-monitor.capture"
    }));
    assert!(page.capture_enabled());
    assert!(!page.capture_running());

    page.handle_ui_event(&json!({
        "seq": 4,
        "type": "remindersPausedChanged",
        "paused": true
    }));
    assert!(page.is_paused());

    page.handle_ui_event(&json!({
        "seq": 5,
        "type": "restReminderDismissed",
        "windowId": REST_WINDOW_ID,
        "reason": "paused"
    }));
    assert!(!page.is_resting());
    assert_eq!(page.rest_remaining_seconds(), 0);
}

#[test]
fn offscreen_page_first_frame_renders_and_emits_initial_stats_query() {
    let mut target = Offscreen::new(1024.0, 768.0, 1.0).expect("create offscreen target");
    let mut ctx = Context::new(Theme::light());
    let mut app = PageHarness::new(json!({}));

    let output = ctx.frame(&mut target, &mut app);
    assert!(output.drawn);
    assert!(output.damaged > 0.0);
    assert_eq!(
        app.commands,
        vec![("input-monitor.stats".to_string(), json!({ "grain": "day", "dimension": "mouse" }))]
    );

    let snap = target.snapshot();
    assert_eq!((snap.width, snap.height), (1024, 768));
    // First frame must draw actual UI elements instead of returning early to a blank sheet.
    assert!(snap.pixels.iter().any(|&px| (px & 0x00FF_FFFF) != 0x00FF_FFFF));
}

#[test]
fn offscreen_overview_and_settings_render_in_light_and_dark_themes() {
    let mut target = Offscreen::new(1024.0, 768.0, 1.0).expect("create offscreen target");
    let mut light_ctx = Context::new(Theme::light());
    let mut app = PageHarness::new(sample_stats_snapshot(false, 0, "overview"));

    let out1 = light_ctx.frame(&mut target, &mut app);
    assert!(out1.drawn);
    assert!(app.page.has_stats());
    assert!(!app.page.is_settings_tab());
    let light_pixels = target.snapshot().pixels.clone();

    // Switch route to settings dynamically via snapshot metadata.
    app.snapshot = sample_stats_snapshot(false, 0, "settings");
    let out2 = light_ctx.frame(&mut target, &mut app);
    assert!(out2.drawn);
    assert!(out2.damaged > 0.0);
    assert!(app.page.is_settings_tab());
    assert_ne!(light_pixels, target.snapshot().pixels);

    // Render overview in Dark theme and verify luminance is lower than Light theme.
    let mut dark_ctx = Context::new(Theme::dark());
    let mut dark_app = PageHarness::new(sample_stats_snapshot(false, 0, "overview"));
    let out3 = dark_ctx.frame(&mut target, &mut dark_app);
    assert!(out3.drawn);
    assert!(avg_luminance(&target.snapshot().pixels) < avg_luminance(&light_pixels));
}

#[test]
fn offscreen_rest_overlay_escape_skips_and_zero_remaining_completes() {
    let mut target = Offscreen::new(1024.0, 768.0, 1.0).expect("create offscreen target");
    let mut ctx = Context::new(Theme::light());
    let mut normal_app = PageHarness::new(sample_stats_snapshot(false, 0, "overview"));
    ctx.frame(&mut target, &mut normal_app);
    let normal_lum = avg_luminance(&target.snapshot().pixels);

    // Active break reminder draws low-luminance fullscreen overlay.
    let mut rest_ctx = Context::new(Theme::light());
    let mut rest_app = PageHarness::new(sample_stats_snapshot(true, 120, "overview"));
    let out = rest_ctx.frame(&mut target, &mut rest_app);
    assert!(out.drawn);
    assert!(rest_app.page.is_resting());
    assert!(rest_app.commands.is_empty());
    assert!(avg_luminance(&target.snapshot().pixels) < normal_lum);

    // Escape dismisses the overlay and emits input-monitor.skip.
    rest_ctx.input.push_key(Key::Escape);
    rest_ctx.frame(&mut target, &mut rest_app);
    assert!(!rest_app.page.is_resting());
    assert_eq!(
        rest_app.commands,
        vec![("input-monitor.skip".to_string(), json!({}))]
    );

    // Reaching 0 remaining seconds emits input-monitor.rest-done (not skip).
    let mut done_ctx = Context::new(Theme::light());
    let mut done_app = PageHarness::new(sample_stats_snapshot(true, 0, "overview"));
    done_ctx.frame(&mut target, &mut done_app);
    assert!(!done_app.page.is_resting());
    assert_eq!(
        done_app.commands,
        vec![("input-monitor.rest-done".to_string(), json!({}))]
    );
}

#[test]
fn offscreen_clear_confirm_escape_cancels_without_deleting() {
    let mut target = Offscreen::new(1024.0, 768.0, 1.0).expect("create offscreen target");
    let mut ctx = Context::new(Theme::light());
    let mut app = PageHarness::new(sample_stats_snapshot(false, 0, "overview"));
    ctx.frame(&mut target, &mut app);
    let before = target.snapshot().pixels.clone();

    app.page.open_clear_confirm();
    let out = ctx.frame(&mut target, &mut app);
    assert!(out.drawn);
    assert_ne!(before, target.snapshot().pixels);

    ctx.input.push_key(Key::Escape);
    ctx.frame(&mut target, &mut app);
    assert!(app.commands.is_empty());
}

#[test]
fn offscreen_standalone_rest_reminder_window_and_options() {
    let opts = rest_window_options();
    assert!(opts.fullscreen);
    assert!(opts.always_on_top);
    assert!(!opts.decorations);
    assert!(opts.skip_taskbar);
    assert!(!opts.resizable);

    let mut target = Offscreen::new(960.0, 600.0, 1.0).expect("create offscreen target");
    let mut ctx = Context::new(Theme::dark());
    let mut win = RestReminderWindow::new(RestReminderState {
        remaining_seconds: 180,
        total_seconds: 300,
        manual: false,
    });

    let out1 = ctx.frame(&mut target, &mut win);
    assert!(out1.drawn);
    assert!(!out1.close_window);
    assert!(!win.is_dismissed());

    win.update_remaining(120, 300);
    let out2 = ctx.frame(&mut target, &mut win);
    assert!(out2.drawn);
    assert!(out2.damaged > 0.0);

    ctx.input.push_key(Key::Escape);
    let out3 = ctx.frame(&mut target, &mut win);
    assert!(out3.close_window);
    assert!(win.is_dismissed());
    assert_eq!(win.take_action(), RestReminderAction::Skip);
}

#[test]
fn external_rest_window_owns_dismissal() {
    let mut target = Offscreen::new(1024.0, 768.0, 1.0).expect("create offscreen target");

    let mut normal_ctx = Context::new(Theme::light());
    let mut normal_app = PageHarness::new(sample_stats_snapshot(false, 0, "overview"));
    normal_ctx.frame(&mut target, &mut normal_app);
    let normal_lum = avg_luminance(&target.snapshot().pixels);

    let mut overlay_ctx = Context::new(Theme::light());
    let mut overlay_app = PageHarness::new(sample_stats_snapshot(true, 120, "overview"));
    overlay_ctx.frame(&mut target, &mut overlay_app);
    let overlay_lum = avg_luminance(&target.snapshot().pixels);
    assert!(overlay_lum < normal_lum);

    let mut ext_snap = sample_stats_snapshot(true, 120, "overview");
    ext_snap["_externalRestWindow"] = json!(true);
    let mut ext_ctx = Context::new(Theme::light());
    let mut ext_app = PageHarness::new(ext_snap);
    let out = ext_ctx.frame(&mut target, &mut ext_app);
    assert!(out.drawn);
    assert!(ext_app.page.has_stats());
    assert!(ext_app.page.is_resting());
    assert_eq!(ext_app.page.rest_remaining_seconds(), 120);
    assert_eq!(ext_app.page.rest_total_seconds(), 300);
    assert!(ext_app.commands.is_empty());
    let ext_lum = avg_luminance(&target.snapshot().pixels);
    assert!(ext_lum > overlay_lum);
    assert!((ext_lum - normal_lum).abs() < (normal_lum - overlay_lum) * 0.25);

    // Escape on the page must not dismiss rest or emit a duplicate skip.
    ext_ctx.input.push_key(Key::Escape);
    ext_ctx.frame(&mut target, &mut ext_app);
    assert!(ext_app.page.is_resting());
    assert!(ext_app.commands.is_empty());

    // Zero remaining seconds must not emit a duplicate rest-done from the page.
    let mut zero_snap = sample_stats_snapshot(true, 0, "overview");
    zero_snap["_externalRestWindow"] = json!(true);
    ext_app.snapshot = zero_snap;
    ext_ctx.frame(&mut target, &mut ext_app);
    assert!(ext_app.page.is_resting());
    assert_eq!(ext_app.page.rest_remaining_seconds(), 0);
    assert!(ext_app.commands.is_empty());

    // The standalone rest window owns dismissal and emits Skip once.
    let mut win = RestReminderWindow::new(RestReminderState {
        remaining_seconds: 120,
        total_seconds: 300,
        manual: false,
    });
    let mut win_ctx = Context::new(Theme::dark());
    win_ctx.input.push_key(Key::Escape);
    let win_out = win_ctx.frame(&mut target, &mut win);
    assert!(win_out.close_window);
    assert!(win.is_dismissed());
    assert_eq!(win.take_action(), RestReminderAction::Skip);

    // Once the host reflects dismissal, the page clears rest state without emitting commands.
    let mut dismissed_snap = sample_stats_snapshot(false, 0, "overview");
    dismissed_snap["_externalRestWindow"] = json!(true);
    ext_app.snapshot = dismissed_snap;
    ext_ctx.frame(&mut target, &mut ext_app);
    assert!(!ext_app.page.is_resting());
    assert!(ext_app.commands.is_empty());

    // Explicit false preserves standalone in-page overlay dismissal.
    let mut standalone_snap = sample_stats_snapshot(true, 120, "overview");
    standalone_snap["_externalRestWindow"] = json!(false);
    let mut standalone_ctx = Context::new(Theme::light());
    let mut standalone_app = PageHarness::new(standalone_snap);
    standalone_ctx.frame(&mut target, &mut standalone_app);
    assert!(standalone_app.page.is_resting());
    assert!(standalone_app.commands.is_empty());
    standalone_ctx.input.push_key(Key::Escape);
    standalone_ctx.frame(&mut target, &mut standalone_app);
    assert!(!standalone_app.page.is_resting());
    assert_eq!(
        standalone_app.commands,
        vec![("input-monitor.skip".to_string(), json!({}))]
    );
}
