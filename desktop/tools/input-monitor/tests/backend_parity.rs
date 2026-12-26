//! Deterministic backend parity tests using temporary SQLite fixtures and synthetic events.
//! Never enables live keyboard/mouse capture or touches user home data.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use chrono::{DateTime, FixedOffset, Local, NaiveDate, NaiveTime, TimeZone};
use mpt_input_monitor::aggregator::MetricsAggregator;
use mpt_input_monitor::categories::{AppCategoryMap, key_buckets};
use mpt_input_monitor::db::{EventRepository, MonitorDatabase, day_range, day_string};
use mpt_input_monitor::fatigue::FatigueEngine;
use mpt_input_monitor::events::{
    InputMonitorEventKind, REST_WINDOW_ID, RestDismissReason,
};
use mpt_input_monitor::host::{
    InputMonitorHost, evict_host, execute, mount_headless_host, run, subscribe,
};
use mpt_input_monitor::models::{
    AppCategory, DaySummary, FatigueActivitySource, FrontAppSession, InputEventKind,
    InputEventRecord, SERVICE_UNIT_NAME, ScreenBounds, StatsQuery, TrackHeatMap,
};
use mpt_input_monitor::platform::PlatformEvent;
use mpt_input_monitor::sampler::EventSampler;
use mpt_input_monitor::settings::MonitorSettings;
use serde_json::json;
use tokio_util::sync::CancellationToken;

static COUNTER: AtomicU64 = AtomicU64::new(1);

struct TempFixture {
    path: PathBuf,
}

impl TempFixture {
    fn new(prefix: &str) -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "mpt-input-monitor-test-{prefix}-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp fixture dir");
        Self { path }
    }
}

impl Drop for TempFixture {
    fn drop(&mut self) {
        evict_host(&self.path);
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn local_time(y: i32, m: u32, d: u32, hh: u32, mm: u32, ss: u32) -> DateTime<FixedOffset> {
    let date = NaiveDate::from_ymd_opt(y, m, d).unwrap();
    let time = NaiveTime::from_hms_opt(hh, mm, ss).unwrap();
    let naive = date.and_time(time);
    Local
        .from_local_datetime(&naive)
        .earliest()
        .unwrap()
        .fixed_offset()
}

fn synth_event(kind: InputEventKind, wall_time: DateTime<FixedOffset>) -> InputEventRecord {
    InputEventRecord::new(kind, 0, wall_time)
}

#[test]
fn event_sampler_distance_interval_and_subpixel_idle() {
    let mut sampler = EventSampler::new(30.0, 50_000_000);
    let first = sampler.feed(0.0, 0.0, 0);
    let idle = sampler.feed(0.2, 0.0, 10_000_000);
    let far = sampler.feed(40.0, 0.0, 20_000_000);

    assert!(first.0);
    assert!(!idle.0);
    assert!(far.0);
    assert!(far.1 >= 30.0);

    sampler.reset();
    let _ = sampler.feed(0.0, 0.0, 0);
    let _ = sampler.feed(1.0, 0.0, 1_000_000);
    let timed = sampler.feed(1.2, 0.0, 51_000_000);
    assert!(timed.0);
}

#[test]
fn aggregator_drops_auto_repeat_and_long_holds() {
    let stamp = local_time(2026, 8, 18, 12, 0, 0);
    let mut agg = MetricsAggregator::new(Some(day_string(stamp)));

    let mut down1 = synth_event(InputEventKind::KeyDown, stamp);
    down1.key_code = Some(65);
    down1.timestamp_ns = 0;
    agg.process(&down1);

    let mut repeat = synth_event(
        InputEventKind::KeyDown,
        stamp + chrono::Duration::milliseconds(30),
    );
    repeat.key_code = Some(65);
    repeat.is_auto_repeat = true;
    repeat.timestamp_ns = 30_000_000;
    agg.process(&repeat);

    let mut up1 = synth_event(
        InputEventKind::KeyUp,
        stamp + chrono::Duration::milliseconds(150),
    );
    up1.key_code = Some(65);
    up1.timestamp_ns = 150_000_000;
    agg.process(&up1);

    let mut down2 = synth_event(InputEventKind::KeyDown, stamp + chrono::Duration::minutes(1));
    down2.key_code = Some(66);
    down2.timestamp_ns = 1_000_000_000;
    agg.process(&down2);

    let mut up2 = synth_event(InputEventKind::KeyUp, stamp + chrono::Duration::minutes(12));
    up2.key_code = Some(66);
    up2.timestamp_ns = 700_000_000_000;
    agg.process(&up2);

    agg.process(&synth_event(
        InputEventKind::LeftClick,
        stamp + chrono::Duration::seconds(61),
    ));
    let mut scroll = synth_event(
        InputEventKind::Scroll,
        stamp + chrono::Duration::seconds(62),
    );
    scroll.scroll_delta = 2;
    agg.process(&scroll);

    let snap = agg.snapshot();
    assert_eq!(snap.key_count, 2);
    assert_eq!(snap.key_duration_ms, 150);
    assert_eq!(snap.click_count, 1);
    assert_eq!(snap.scroll_count, 2);
    assert_eq!(snap.interaction_seconds, 180.0);
}

#[test]
fn aggregator_rotation_preserves_every_undrained_day_and_reset_clears_all() {
    let first = local_time(2026, 10, 16, 23, 59, 59);
    let mut agg = MetricsAggregator::new(Some(day_string(first)));
    agg.process(&synth_event(InputEventKind::KeyDown, first));
    agg.process_app_heartbeat(30.0, first, false);
    agg.process(&synth_event(
        InputEventKind::LeftClick,
        first + chrono::Duration::seconds(1),
    ));
    agg.process(&synth_event(
        InputEventKind::Scroll,
        first + chrono::Duration::days(2),
    ));

    let deltas = agg.drain_deltas();
    assert_eq!(deltas.len(), 3);
    assert_eq!(deltas[0].day, "2026-10-16");
    assert_eq!(deltas[0].key_count, 1);
    assert_eq!(deltas[0].active_app_seconds, 30.0);
    assert_eq!(deltas[1].day, "2026-10-17");
    assert_eq!(deltas[1].click_count, 1);
    assert_eq!(deltas[2].day, "2026-10-18");
    assert_eq!(deltas[2].scroll_count, 1);
    assert_eq!(agg.drain_delta().scroll_count, 0);

    agg.process(&synth_event(InputEventKind::KeyDown, first));
    agg.reset("2026-10-18".to_string());
    let after = agg.drain_delta();
    assert_eq!(after.day, "2026-10-18");
    assert_eq!(after.key_count, 0);
    assert_eq!(agg.snapshot().interaction_seconds, 0.0);
}

#[test]
fn category_map_builtin_rules_and_overrides() {
    let map = AppCategoryMap::new();
    assert_eq!(map.category_for("devenv.exe"), AppCategory::Development);
    assert_eq!(map.category_for("msedge"), AppCategory::Browser);
    assert_eq!(map.category_for("WeChat"), AppCategory::Social);
    assert_eq!(map.category_for("notepad"), AppCategory::Other);

    map.set_override("notepad", Some(AppCategory::Office));
    assert_eq!(map.category_for("NOTEPAD"), AppCategory::Office);
    map.set_override("notepad", None);
    assert_eq!(map.category_for("notepad"), AppCategory::Other);
}

#[test]
fn fatigue_app_heartbeats_and_idle_do_not_trigger_reminders() {
    let mut settings = MonitorSettings {
        remind_interval_minutes: 1.0,
        fatigue_from_app: true,
        ..Default::default()
    };
    let mut now = local_time(2026, 1, 1, 0, 0, 0);
    let mut engine = FatigueEngine::new(&mut settings, now);
    let mut reminders = 0;

    for second in 0..600 {
        if second % 30 == 0 {
            engine.notify_activity(FatigueActivitySource::App, &mut settings, now);
        }
        now = now + chrono::Duration::seconds(1);
        if engine.tick(&mut settings, now, false) {
            reminders += 1;
        }
    }
    assert_eq!(reminders, 0);
    assert_eq!(engine.value, 0.0);
}

#[test]
fn fatigue_skip_requires_another_full_interval() {
    let mut settings = MonitorSettings {
        remind_interval_minutes: 1.0,
        ..Default::default()
    };
    let mut now = local_time(2026, 1, 1, 0, 0, 0);
    let mut engine = FatigueEngine::new(&mut settings, now);
    let mut reminders = 0;

    let work = |eng: &mut FatigueEngine,
                s: &mut MonitorSettings,
                t: &mut DateTime<FixedOffset>,
                secs: i64,
                rem: &mut i32| {
        eng.notify_activity(FatigueActivitySource::Keyboard, s, *t);
        for _ in 0..secs {
            *t = *t + chrono::Duration::seconds(1);
            if eng.tick(s, *t, false) {
                *rem += 1;
            }
            eng.notify_activity(FatigueActivitySource::Keyboard, s, *t);
        }
    };

    work(&mut engine, &mut settings, &mut now, 60, &mut reminders);
    assert_eq!(reminders, 1);
    assert!(engine.is_resting);

    engine.skip(&mut settings, now);
    assert_eq!(engine.value, 0.0);
    assert!(!engine.is_resting);

    for _ in 0..120 {
        now = now + chrono::Duration::seconds(1);
        if engine.tick(&mut settings, now, false) {
            reminders += 1;
        }
    }
    assert_eq!(reminders, 1);

    work(&mut engine, &mut settings, &mut now, 59, &mut reminders);
    assert_eq!(reminders, 1);
    work(&mut engine, &mut settings, &mut now, 1, &mut reminders);
    assert_eq!(reminders, 2);
}

#[test]
fn fatigue_crossing_idle_and_lock_screen_and_stale_sanitization() {
    let mut settings = MonitorSettings {
        remind_interval_minutes: 1.0,
        rest_duration_seconds: 90,
        ..Default::default()
    };
    let mut now = local_time(2026, 1, 1, 0, 0, 0);
    let mut engine = FatigueEngine::new(&mut settings, now);
    let mut reminders = 0;
    engine.notify_activity(FatigueActivitySource::Keyboard, &mut settings, now);
    for _ in 0..58 {
        now = now + chrono::Duration::seconds(1);
        if engine.tick(&mut settings, now, false) {
            reminders += 1;
        }
        engine.notify_activity(FatigueActivitySource::Keyboard, &mut settings, now);
    }
    for _ in 0..10 {
        now = now + chrono::Duration::seconds(1);
        if engine.tick(&mut settings, now, false) {
            reminders += 1;
        }
    }
    assert_eq!(reminders, 0);
    assert!(!engine.is_resting);

    // Natural break & lock screen reset.
    let mut settings2 = MonitorSettings {
        remind_interval_minutes: 1.0,
        rest_duration_seconds: 90,
        ..Default::default()
    };
    let mut t2 = local_time(2026, 1, 1, 0, 0, 0);
    let mut eng2 = FatigueEngine::new(&mut settings2, t2);
    eng2.notify_activity(FatigueActivitySource::Keyboard, &mut settings2, t2);
    for _ in 0..20 {
        t2 = t2 + chrono::Duration::seconds(1);
        eng2.tick(&mut settings2, t2, false);
        eng2.notify_activity(FatigueActivitySource::Keyboard, &mut settings2, t2);
    }
    let before_idle = eng2.value;
    for _ in 0..60 {
        t2 = t2 + chrono::Duration::seconds(1);
        eng2.tick(&mut settings2, t2, false);
    }
    assert!((eng2.value - before_idle).abs() < 1e-6);
    for _ in 0..30 {
        t2 = t2 + chrono::Duration::seconds(1);
        eng2.tick(&mut settings2, t2, true);
    }
    assert_eq!(eng2.value, 0.0);

    // Legacy & stale persisted fatigue sanitized.
    let mut legacy = MonitorSettings {
        fatigue_value: 120.0,
        fatigue_threshold: 120.0,
        ..Default::default()
    };
    let legacy_eng = FatigueEngine::new(&mut legacy, now);
    assert!(legacy_eng.sanitized_persisted_value);
    assert_eq!(legacy_eng.value, 0.0);
    assert_eq!(legacy_eng.threshold, 100.0);

    let mut stale = MonitorSettings {
        fatigue_value: 95.0,
        fatigue_last_activity: Some(now - chrono::Duration::minutes(10)),
        ..Default::default()
    };
    assert_eq!(FatigueEngine::new(&mut stale, now).value, 0.0);
}

#[test]
fn event_repository_boundaries_and_inclusive_date_ranges() {
    let fixture = TempFixture::new("boundaries");
    let db = MonitorDatabase::open(&fixture.path.join("test.db")).unwrap();
    let repo = EventRepository::new(db, AppCategoryMap::new());
    let day = "2026-08-18";
    let next_day = "2026-08-19";
    let (start, end) = day_range(day);
    let midnight = DateTime::from_timestamp(end as i64, 0)
        .unwrap()
        .with_timezone(&Local)
        .fixed_offset();

    let mut kd = synth_event(InputEventKind::KeyDown, midnight);
    kd.key_code = Some(65);
    kd.key_bucket = Some(key_buckets::LETTER.to_string());
    repo.insert_events(&[kd]).unwrap();

    assert!(repo.hourly_counts(day, &["keyDown"]).unwrap().is_empty());
    assert!(repo.per_minute_counts(day, &["keyDown"]).unwrap().is_empty());
    assert!(repo.per_day_operation_counts(day, day, &["keyDown"]).unwrap().is_empty());
    assert!(repo.key_heat(day, 30).unwrap().is_empty());
    assert_eq!(repo.interaction_seconds(day).unwrap(), 0.0);
    assert_eq!(repo.hourly_counts(next_day, &["keyDown"]).unwrap()[&0], 1);
    assert_eq!(repo.interaction_seconds(next_day).unwrap(), 60.0);

    let mut tp = synth_event(InputEventKind::MouseMoveSample, midnight);
    tp.x = Some(10.0);
    tp.y = Some(20.0);
    tp.move_delta = 5.0;
    repo.insert_track_points(&[tp]).unwrap();
    assert!(repo.track_points(day).unwrap().is_empty());
    assert_eq!(repo.track_points(next_day).unwrap().len(), 1);

    repo.insert_app_session(&FrontAppSession {
        bundle_id: "test.app".to_string(),
        app_name: "Test".to_string(),
        window_title: None,
        start: midnight,
        end: Some(midnight + chrono::Duration::seconds(30)),
        category: AppCategory::Other,
    })
    .unwrap();
    assert!(repo.app_usage(start, end).unwrap().is_empty());
    assert_eq!(repo.hourly_app_seconds(next_day, None).unwrap()[&0], 30.0);

    repo.insert_app_session(&FrontAppSession {
        bundle_id: "test.app".to_string(),
        app_name: "Test".to_string(),
        window_title: None,
        start: midnight - chrono::Duration::seconds(30),
        end: Some(midnight),
        category: AppCategory::Other,
    })
    .unwrap();
    assert_eq!(repo.interaction_seconds(day).unwrap(), 60.0);

    repo.merge_daily_stats(
        day,
        &DaySummary {
            day: day.to_string(),
            key_count: 1,
            ..Default::default()
        },
    )
    .unwrap();
    repo.merge_daily_stats(
        next_day,
        &DaySummary {
            day: next_day.to_string(),
            key_count: 2,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(repo.day_summaries(day, next_day).unwrap().len(), 2);
    assert_eq!(repo.day_summaries(day, day).unwrap().len(), 1);
}

#[test]
fn mixed_batch_rollback_and_corrupt_recovery_and_settings_recovery() {
    let fixture = TempFixture::new("recovery");
    let now = Local::now().fixed_offset();
    let day = day_string(now);

    // Trigger error on track_points must roll back events in the same batch.
    {
        let host = InputMonitorHost::open(&fixture.path).unwrap();
        host.database()
            .execute_batch("CREATE TRIGGER offline BEFORE INSERT ON track_points BEGIN SELECT RAISE(ABORT, 'offline'); END;")
            .unwrap();
        let mut kd = synth_event(InputEventKind::KeyDown, now);
        kd.key_code = Some(65);
        let mut tp = synth_event(InputEventKind::MouseMoveSample, now);
        tp.x = Some(3.0);
        tp.y = Some(5.0);
        host.ingest_record(kd);
        host.ingest_record(tp);
        assert!(host.flush_and_drain().is_err());
        assert!(host.repository().key_heat(&day, 30).unwrap().is_empty());

        host.database().execute_batch("DROP TRIGGER offline;").unwrap();
        host.flush_and_drain().unwrap();
        assert_eq!(host.repository().key_heat(&day, 30).unwrap()[0].count, 1);
        assert_eq!(host.repository().track_points(&day).unwrap().len(), 1);
    }

    // Corrupt database preserved, recovered DB created.
    let corrupt_dir = TempFixture::new("corrupt-db");
    let original = corrupt_dir.path.join("input-monitor.db");
    let garbage = "x".repeat(512);
    fs::write(&original, &garbage).unwrap();
    {
        let host = InputMonitorHost::open(&corrupt_dir.path).unwrap();
        assert!(host.snapshot().storage_notice.is_some());
        let mut kd = synth_event(InputEventKind::KeyDown, now);
        kd.key_code = Some(65);
        host.repository().insert_events(&[kd]).unwrap();
    }
    let reopened = InputMonitorHost::open(&corrupt_dir.path).unwrap();
    assert_eq!(reopened.repository().key_heat(&day, 30).unwrap()[0].count, 1);
    assert_eq!(fs::read_to_string(&original).unwrap(), garbage);

    // Null categoryOverrides allowed.
    let null_dir = TempFixture::new("null-overrides");
    fs::write(
        null_dir.path.join("settings.json"),
        r#"{"categoryOverrides":null}"#,
    )
    .unwrap();
    let host = InputMonitorHost::open(&null_dir.path).unwrap();
    assert!(host.categories().overrides().is_empty());

    // Corrupt settings backed up as .corrupt.
    let bad_settings_dir = TempFixture::new("bad-settings");
    let sp = bad_settings_dir.path.join("settings.json");
    fs::write(&sp, "{not-valid-json").unwrap();
    let _host = InputMonitorHost::open(&bad_settings_dir.path).unwrap();
    assert!(bad_settings_dir.path.join("settings.json.corrupt").exists());
}

#[test]
fn privacy_mode_toggle_preserves_full_data_when_off_and_redacts_when_on() {
    let fixture = TempFixture::new("privacy");
    let host = InputMonitorHost::open(&fixture.path).unwrap();
    let now = Local::now().fixed_offset();
    let day = day_string(now);

    // Default privacy_mode is false: raw key code, characters, modifiers, click coords, and window title are preserved.
    assert!(!host.settings().privacy_mode);
    assert!(host.settings().capture_enabled);

    let mut kd = synth_event(InputEventKind::KeyDown, now);
    kd.key_code = Some(65);
    kd.characters = Some("a".to_string());
    kd.modifiers = 3;
    let mut click = synth_event(InputEventKind::LeftClick, now);
    click.x = Some(320.0);
    click.y = Some(240.0);
    host.ingest_record(kd);
    host.ingest_record(click);
    host.ingest_session(FrontAppSession {
        bundle_id: "code.exe".to_string(),
        app_name: "VS Code".to_string(),
        window_title: Some("main.rs - MyPowerTools".to_string()),
        start: now - chrono::Duration::seconds(10),
        end: Some(now),
        category: AppCategory::Development,
    });
    host.flush_and_drain().unwrap();

    let heat = host.repository().key_heat(&day, 30).unwrap();
    assert_eq!(heat.len(), 1);
    assert_eq!(heat[0].label, "a");

    let (raw_chars, raw_code, raw_mods): (Option<String>, Option<i64>, i64) = host
        .database()
        .run(|conn| {
            Ok(conn.query_row(
                "SELECT characters, key_code, modifiers FROM events WHERE kind = 'keyDown' LIMIT 1;",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?)
        })
        .unwrap();
    assert_eq!(raw_chars.as_deref(), Some("a"));
    assert_eq!(raw_code, Some(65));
    assert_eq!(raw_mods, 3);

    let (click_x, click_y): (Option<f64>, Option<f64>) = host
        .database()
        .run(|conn| {
            Ok(conn.query_row(
                "SELECT x, y FROM events WHERE kind = 'leftClick' LIMIT 1;",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?)
        })
        .unwrap();
    assert_eq!(click_x, Some(320.0));
    assert_eq!(click_y, Some(240.0));

    let raw_title: Option<String> = host
        .database()
        .run(|conn| {
            Ok(conn.query_row("SELECT window_title FROM app_usage LIMIT 1;", [], |r| r.get(0))?)
        })
        .unwrap();
    assert_eq!(raw_title.as_deref(), Some("main.rs - MyPowerTools"));

    // Enable privacy_mode: subsequent keystrokes and window titles are redacted into buckets / NULL.
    host.apply_settings_patch(&json!({ "values": { "privacyMode": true } }))
        .unwrap();
    assert!(host.settings().privacy_mode);

    let mut private_kd = synth_event(InputEventKind::KeyDown, now + chrono::Duration::seconds(2));
    private_kd.key_code = Some(66);
    private_kd.characters = Some("secret-char".to_string());
    private_kd.modifiers = 5;
    let mut private_click = synth_event(InputEventKind::LeftClick, now + chrono::Duration::seconds(3));
    private_click.x = Some(800.0);
    private_click.y = Some(600.0);
    host.ingest_record(private_kd);
    host.ingest_record(private_click);
    host.ingest_session(FrontAppSession {
        bundle_id: "notepad.exe".to_string(),
        app_name: "Notepad".to_string(),
        window_title: Some("private-document.txt".to_string()),
        start: now + chrono::Duration::seconds(1),
        end: Some(now + chrono::Duration::seconds(15)),
        category: AppCategory::Other,
    });
    host.flush_and_drain().unwrap();

    let (p_chars, p_code, p_bucket, p_mods): (Option<String>, Option<i64>, Option<String>, i64) = host
        .database()
        .run(|conn| {
            Ok(conn.query_row(
                "SELECT characters, key_code, key_bucket, modifiers FROM events WHERE kind = 'keyDown' ORDER BY id DESC LIMIT 1;",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )?)
        })
        .unwrap();
    assert!(p_chars.is_none());
    assert!(p_code.is_none());
    assert_eq!(p_bucket.as_deref(), Some(key_buckets::LETTER));
    assert_eq!(p_mods, 0);

    let (p_x, p_y): (Option<f64>, Option<f64>) = host
        .database()
        .run(|conn| {
            Ok(conn.query_row(
                "SELECT x, y FROM events WHERE kind = 'leftClick' ORDER BY id DESC LIMIT 1;",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?)
        })
        .unwrap();
    assert!(p_x.is_none());
    assert!(p_y.is_none());

    let p_title: Option<String> = host
        .database()
        .run(|conn| {
            Ok(conn.query_row(
                "SELECT window_title FROM app_usage ORDER BY id DESC LIMIT 1;",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert!(p_title.is_none());

    let heat_after = host.repository().key_heat(&day, 30).unwrap();
    let labels: Vec<&str> = heat_after.iter().map(|item| item.label.as_str()).collect();
    assert!(labels.contains(&"a"));
    assert!(labels.contains(&key_buckets::LETTER));
}

#[test]
fn track_heat_multi_screen_and_historical_grain_leap_year() {
    let left = ScreenBounds {
        origin_x: -864,
        origin_y: 0,
        width: 864,
        height: 2232,
        is_primary: false,
        name: "显示器 2".to_string(),
    };
    let primary = ScreenBounds {
        origin_x: 0,
        origin_y: 0,
        width: 1536,
        height: 1080,
        is_primary: true,
        name: "主屏".to_string(),
    };
    let points = [(-543.0, 100.0), (1200.0, 800.0)];
    let lm = TrackHeatMap::from_points(&points, &left);
    let pm = TrackHeatMap::from_points(&points, &primary);
    assert_eq!(lm.sample_count, 1);
    assert_eq!(pm.sample_count, 1);
    assert!(lm.rows > lm.cols);
    assert!(pm.cols > pm.rows);
    assert_eq!(TrackHeatMap::grid_size(1920, 1080), (48, 27));

    let fixture = TempFixture::new("grains");
    let host = InputMonitorHost::open(&fixture.path).unwrap();
    for (grain, first, last) in [
        ("month", "2024-02-01", "2024-02-29"),
        ("quarter", "2024-01-01", "2024-03-31"),
        ("year", "2024-01-01", "2024-12-31"),
    ] {
        let payload = host
            .build_stats(&StatsQuery {
                day: Some("2024-02-15".to_string()),
                grain: grain.to_string(),
                dimension: "keyboard".to_string(),
                ..Default::default()
            })
            .unwrap();
        let arr = payload["perDayActivity"].as_array().unwrap();
        assert_eq!(arr.first().unwrap()["day"], first);
        assert_eq!(arr.last().unwrap()["day"], last);
    }
}

#[tokio::test]
async fn execute_commands_validation_and_service_idle_cancel() {
    let fixture = TempFixture::new("execute");
    let root = &fixture.path;

    // Initial snapshot enables capture by default on real hosts.
    let snap = execute(root, "input-monitor.snapshot", json!({})).await.unwrap();
    assert_eq!(snap["captureRunning"], true);
    assert_eq!(snap["fatigue"]["isPaused"], false);
    assert_eq!(snap["fatigue"]["isResting"], false);

    // Pause / resume / rest / skip.
    let paused = execute(root, "input-monitor.pause", json!({ "paused": true }))
        .await
        .unwrap();
    assert_eq!(paused["paused"], true);
    let toggled = execute(root, "input-monitor.pause", json!({})).await.unwrap();
    assert_eq!(toggled["paused"], false);

    let resting = execute(root, "input-monitor.rest", json!({})).await.unwrap();
    assert_eq!(resting["fatigue"]["isResting"], true);
    assert!(resting["restRemainingSeconds"].as_i64().unwrap() > 0);
    let skipped = execute(root, "input-monitor.skip", json!({})).await.unwrap();
    assert_eq!(skipped["fatigue"]["isResting"], false);

    // Category override and validation.
    assert!(execute(root, "input-monitor.set-category", json!({})).await.is_err());
    let cat = execute(
        root,
        "input-monitor.set-category",
        json!({ "bundleId": "notepad.exe", "category": "office" }),
    )
    .await
    .unwrap();
    assert_eq!(cat["category"], "office");

    // Capture validation & toggle on real hosts.
    assert!(execute(root, "input-monitor.capture", json!({})).await.is_err());
    let cap = execute(root, "input-monitor.capture", json!({ "running": true }))
        .await
        .unwrap();
    assert_eq!(cap["enabled"], true);
    assert_eq!(cap["running"], true);

    // Disable again before idling service.
    let cap_off = execute(root, "input-monitor.capture", json!({ "running": false }))
        .await
        .unwrap();
    assert_eq!(cap_off["enabled"], false);
    assert_eq!(cap_off["running"], false);

    // Settings get/apply/schema.
    let applied = execute(
        root,
        "input-monitor.settings.apply",
        json!({ "values": { "remindIntervalMinutes": 500, "restDurationSeconds": 5 } }),
    )
    .await
    .unwrap();
    assert_eq!(applied["values"]["remindIntervalMinutes"], 120.0);
    assert_eq!(applied["values"]["restDurationSeconds"], 10);

    // Stats & clear.
    let stats = execute(
        root,
        "input-monitor.stats",
        json!({ "grain": "day", "dimension": "mouse" }),
    )
    .await
    .unwrap();
    assert_eq!(stats["dimension"], "mouse");
    assert_eq!(stats["hourlyActivity"].as_array().unwrap().len(), 24);
    assert_eq!(stats["recent7Hourly"].as_array().unwrap().len(), 7);

    let cleared = execute(root, "input-monitor.data.clear", json!({}))
        .await
        .unwrap();
    assert_eq!(cleared["cleared"], true);

    // Unknown command errors.
    assert!(execute(root, "input-monitor.does-not-exist", json!({})).await.is_err());

    // Service rejects unknown unit name and idles cleanly until cancelled.
    let cancel = CancellationToken::new();
    assert!(run(root.clone(), "wrong.service".to_string(), cancel.clone()).await.is_err());

    let svc_cancel = CancellationToken::new();
    let cancel_trigger = svc_cancel.clone();
    let svc_root = root.clone();
    let handle = tokio::spawn(async move {
        run(svc_root, SERVICE_UNIT_NAME.to_string(), cancel_trigger).await
    });
    tokio::time::sleep(std::time::Duration::from_millis(40)).await;
    svc_cancel.cancel();
    handle.await.unwrap().unwrap();
}

#[tokio::test]
async fn migration_preserves_existing_history_and_settings_are_user_mutable() {
    let fixture = TempFixture::new("mutable-settings-and-history");
    let root = &fixture.path;
    let now = Local::now().fixed_offset();
    let day = day_string(now);

    // Pre-seed a database containing existing key codes, typed chars, modifiers, coords, and window title.
    {
        let db = MonitorDatabase::open(&root.join("input-monitor.db")).unwrap();
        let ts = now.timestamp() as f64;
        db.run(|conn| {
            conn.execute(
                "INSERT INTO events (kind, ts, x, y, key_code, key_bucket, characters, modifiers, scroll_delta, is_auto_repeat)
                 VALUES ('keyDown', ?1, 100.0, 200.0, 65, NULL, 'a', 7, 0, 0);",
                [ts],
            )?;
            conn.execute(
                "INSERT INTO app_usage (bundle_id, app_name, window_title, category, start_ts, end_ts, duration)
                 VALUES ('code.exe', 'VS Code', 'project-notes.md', 'development', ?1, ?2, 30.0);",
                [ts - 30.0, ts],
            )?;
            Ok(())
        })
        .unwrap();
    }

    // Pre-seed saved settings with privacyMode=false and launchAtLogin=true.
    fs::write(
        root.join("settings.json"),
        r#"{"privacyMode":false,"launchAtLogin":true,"remindIntervalMinutes":25}"#,
    )
    .unwrap();

    let host = mount_headless_host(root).unwrap();
    assert!(!host.settings().privacy_mode);
    assert!(host.settings().launch_at_login);
    assert!(host.settings().capture_enabled);
    assert_eq!(host.settings().remind_interval_minutes, 25.0);

    // Existing history rows MUST NOT be wiped on database open/migration.
    let (preserved_char, preserved_code, preserved_mods): (Option<String>, Option<i64>, i64) = host
        .database()
        .run(|conn| {
            Ok(conn.query_row(
                "SELECT characters, key_code, modifiers FROM events LIMIT 1;",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?)
        })
        .unwrap();
    assert_eq!(preserved_char.as_deref(), Some("a"));
    assert_eq!(preserved_code, Some(65));
    assert_eq!(preserved_mods, 7);

    let preserved_title: Option<String> = host
        .database()
        .run(|conn| {
            Ok(conn.query_row("SELECT window_title FROM app_usage LIMIT 1;", [], |r| r.get(0))?)
        })
        .unwrap();
    assert_eq!(preserved_title.as_deref(), Some("project-notes.md"));

    let heat = host.repository().key_heat(&day, 30).unwrap();
    assert_eq!(heat.len(), 1);
    assert_eq!(heat[0].label, "a");

    // settings.validate must still reject invalid ranges, bad soundName, and non-boolean types.
    let validation = execute(
        root,
        "input-monitor.settings.validate",
        json!({
            "values": {
                "privacyMode": "not-a-bool",
                "launchAtLogin": 123,
                "remindIntervalMinutes": 2,
                "restDurationSeconds": 5,
                "soundVolume": 1.5,
                "soundName": "UnknownBell",
                "trackSampleDistance": 1,
                "appHeartbeatSeconds": 999,
                "dataRetentionDays": 0
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(validation["valid"], false);
    let fields: Vec<&str> = validation["errors"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["field"].as_str())
        .collect();
    for expected in [
        "privacyMode",
        "launchAtLogin",
        "remindIntervalMinutes",
        "restDurationSeconds",
        "soundVolume",
        "soundName",
        "trackSampleDistance",
        "appHeartbeatSeconds",
        "dataRetentionDays",
    ] {
        assert!(fields.contains(&expected), "missing validation error for {expected}");
    }

    // settings.validate accepts privacyMode=false and launchAtLogin=true.
    let ok_validation = execute(
        root,
        "input-monitor.settings.validate",
        json!({
            "values": {
                "privacyMode": false,
                "launchAtLogin": true,
                "remindIntervalMinutes": 30,
                "restDurationSeconds": 180,
                "soundVolume": 0.5,
                "soundName": "Default",
                "captureEnabled": true
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(ok_validation["valid"], true);
    assert!(ok_validation["errors"].as_array().unwrap().is_empty());

    // settings.apply freely toggles privacyMode and launchAtLogin.
    let applied_on = execute(
        root,
        "input-monitor.settings.apply",
        json!({ "values": { "privacyMode": true, "launchAtLogin": false } }),
    )
    .await
    .unwrap();
    assert_eq!(applied_on["values"]["privacyMode"], true);
    assert_eq!(applied_on["values"]["launchAtLogin"], false);

    let applied_off = execute(
        root,
        "input-monitor.settings.apply",
        json!({ "values": { "privacyMode": false, "launchAtLogin": true } }),
    )
    .await
    .unwrap();
    assert_eq!(applied_off["values"]["privacyMode"], false);
    assert_eq!(applied_off["values"]["launchAtLogin"], true);

    // schema exposes mutable privacyMode and launchAtLogin.
    let schema = execute(root, "input-monitor.settings.schema", json!({}))
        .await
        .unwrap();
    assert!(schema["properties"].get("launchAtLogin").is_some());
    assert!(schema["properties"]["privacyMode"].get("readOnly").is_none());
    assert!(schema["properties"]["privacyMode"].get("const").is_none());
}

#[test]
fn repository_persists_full_records_and_privacy_buckets_faithfully() {
    let fixture = TempFixture::new("repo-storage");
    let db = MonitorDatabase::open(&fixture.path.join("test.db")).unwrap();
    let repo = EventRepository::new(db.clone(), AppCategoryMap::new());
    let now = Local::now().fixed_offset();
    let day = day_string(now);

    let mut kd_full = synth_event(InputEventKind::KeyDown, now);
    kd_full.key_code = Some(0x41);
    kd_full.characters = Some("A".to_string());
    kd_full.modifiers = 2;

    let mut kd_vk_only = synth_event(InputEventKind::KeyDown, now);
    kd_vk_only.key_code = Some(0x0D);

    let mut kd_bucket = synth_event(InputEventKind::KeyDown, now);
    kd_bucket.key_code = Some(0x42);
    kd_bucket.key_bucket = Some(key_buckets::LETTER.to_string());

    let mut click = synth_event(InputEventKind::LeftClick, now);
    click.x = Some(500.0);
    click.y = Some(600.0);

    repo.insert_events(&[kd_full, kd_vk_only, kd_bucket, click]).unwrap();
    repo.insert_app_session(&FrontAppSession {
        bundle_id: "chrome.exe".to_string(),
        app_name: "Chrome".to_string(),
        window_title: Some("GitHub - Dashboard".to_string()),
        start: now - chrono::Duration::seconds(15),
        end: Some(now),
        category: AppCategory::Browser,
    })
    .unwrap();

    let rows: Vec<(String, Option<i64>, Option<String>, Option<String>, i64, Option<f64>, Option<f64>)> = db
        .run(|conn| {
            let mut stmt = conn.prepare(
                "SELECT kind, key_code, key_bucket, characters, modifiers, x, y FROM events ORDER BY id;",
            )?;
            let mapped = stmt.query_map([], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                ))
            })?;
            let mut out = Vec::new();
            for row in mapped {
                out.push(row?);
            }
            Ok(out)
        })
        .unwrap();

    assert_eq!(rows.len(), 4);
    // Full key event retains key_code, characters, and modifiers.
    assert_eq!(rows[0].0, "keyDown");
    assert_eq!(rows[0].1, Some(0x41));
    assert!(rows[0].2.is_none());
    assert_eq!(rows[0].3.as_deref(), Some("A"));
    assert_eq!(rows[0].4, 2);

    // Key with only VK code retains key_code.
    assert_eq!(rows[1].1, Some(0x0D));
    assert!(rows[1].2.is_none() && rows[1].3.is_none());

    // Privacy-bucketed key omits raw key_code and stores key_bucket.
    assert!(rows[2].1.is_none());
    assert_eq!(rows[2].2.as_deref(), Some(key_buckets::LETTER));

    // Click event preserves coordinates.
    assert_eq!(rows[3].0, "leftClick");
    assert_eq!(rows[3].5, Some(500.0));
    assert_eq!(rows[3].6, Some(600.0));

    let title: Option<String> = db
        .run(|conn| {
            Ok(conn.query_row("SELECT window_title FROM app_usage LIMIT 1;", [], |r| r.get(0))?)
        })
        .unwrap();
    assert_eq!(title.as_deref(), Some("GitHub - Dashboard"));

    let heat = repo.key_heat(&day, 30).unwrap();
    let labels: Vec<&str> = heat.iter().map(|h| h.label.as_str()).collect();
    assert!(labels.contains(&"A"));
    assert!(labels.contains(&"key:13"));
    assert!(labels.contains(&key_buckets::LETTER));
}

#[tokio::test]
async fn typed_ui_events_subscribe_independently_and_evict_closes_waiters() {
    let fixture = TempFixture::new("ui-events");
    let root = &fixture.path;
    let _host = mount_headless_host(root).unwrap();

    let mut sub_a = subscribe(root, 0).unwrap();
    let mut sub_b = subscribe(root, 0).unwrap();

    execute(root, "input-monitor.rest", json!({})).await.unwrap();
    let ev_a = tokio::time::timeout(std::time::Duration::from_secs(2), sub_a.recv())
        .await
        .unwrap()
        .unwrap();
    let ev_b = tokio::time::timeout(std::time::Duration::from_secs(2), sub_b.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ev_a.seq, ev_b.seq);
    match ev_a.kind {
        InputMonitorEventKind::RestReminderRequested {
            window_id, manual, ..
        } => {
            assert_eq!(window_id, REST_WINDOW_ID);
            assert!(manual);
        }
        other => panic!("unexpected event: {other:?}"),
    }
    let json_ev = ev_b.to_json();
    assert_eq!(json_ev["type"], "restReminderRequested");
    assert_eq!(json_ev["windowId"], REST_WINDOW_ID);

    // Pause during active rest must dismiss the rest overlay window.
    execute(root, "input-monitor.pause", json!({ "paused": true }))
        .await
        .unwrap();
    let mut saw_dismiss = false;
    let mut saw_pause = false;
    while let Some(ev) = sub_a.try_recv() {
        match ev.kind {
            InputMonitorEventKind::RestReminderDismissed { reason, .. } => {
                assert_eq!(reason, RestDismissReason::Paused);
                saw_dismiss = true;
            }
            InputMonitorEventKind::RemindersPausedChanged { paused } => {
                assert!(paused);
                saw_pause = true;
            }
            _ => {}
        }
    }
    assert!(saw_dismiss);
    assert!(saw_pause);

    // Resume, start rest, and complete via input-monitor.rest-done.
    execute(root, "input-monitor.pause", json!({ "paused": false }))
        .await
        .unwrap();
    execute(root, "input-monitor.rest", json!({})).await.unwrap();
    let done = execute(root, "input-monitor.rest-done", json!({}))
        .await
        .unwrap();
    assert_eq!(done["completed"], true);
    assert_eq!(done["snapshot"]["fatigue"]["isResting"], false);

    let mut saw_completed = false;
    while let Some(ev) = sub_a.try_recv() {
        if let InputMonitorEventKind::RestReminderDismissed {
            reason,
            completion_sound,
            ..
        } = ev.kind
            && reason == RestDismissReason::Completed
        {
            saw_completed = true;
            // Headless host must never claim it played an OS sound.
            assert_eq!(completion_sound.unwrap().already_played, false);
        }
    }
    assert!(saw_completed);

    // Drain sub_b so it waits idly, then evict_host must wake it with None.
    while sub_b.try_recv().is_some() {}
    let waiter = tokio::spawn(async move { sub_b.recv().await });
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    evict_host(root);
    let result = tokio::time::timeout(std::time::Duration::from_secs(2), waiter)
        .await
        .unwrap()
        .unwrap();
    assert!(result.is_none());
}

#[tokio::test]
async fn disable_capture_cancels_generation_and_rejects_late_platform_events() {
    let fixture = TempFixture::new("cancel-opt-in");
    let root = &fixture.path;
    let host = mount_headless_host(root).unwrap();
    let mut sub = subscribe(root, 0).unwrap();

    // Disable first (since default capture_enabled is true), then re-enable via command -> emits CaptureStateChanged { enabled: true }.
    let initial_off = execute(root, "input-monitor.capture", json!({ "running": false }))
        .await
        .unwrap();
    assert_eq!(initial_off["enabled"], false);
    assert_eq!(initial_off["running"], false);

    // Enable capture via command -> emits CaptureStateChanged { enabled: true }.
    let enabled = execute(root, "input-monitor.capture", json!({ "running": true }))
        .await
        .unwrap();
    assert_eq!(enabled["enabled"], true);
    assert_eq!(enabled["running"], false);

    let stale_gen = host.capture_generation();
    let now = Local::now().fixed_offset();
    // Late event sent while admission gate is closed must be rejected.
    assert!(!host.ingest_platform_event_if_current(
        stale_gen,
        PlatformEvent::Input(synth_event(InputEventKind::KeyDown, now)),
    ));
    assert_eq!(host.snapshot().metrics.key_count, 0);

    // Disable via settings.apply -> bumps generation, flushes, emits CaptureStateChanged { enabled: false }.
    let disabled = execute(
        root,
        "input-monitor.settings.apply",
        json!({ "values": { "captureEnabled": false } }),
    )
    .await
    .unwrap();
    assert_eq!(disabled["values"]["captureEnabled"], false);
    assert!(host.capture_generation() > stale_gen);
    assert!(!host.is_accepting_capture_events());

    let mut saw_enable = false;
    let mut saw_disable = false;
    while let Some(ev) = sub.try_recv() {
        if let InputMonitorEventKind::CaptureStateChanged { enabled, running, .. } = ev.kind {
            if enabled {
                saw_enable = true;
                assert!(!running);
            } else {
                saw_disable = true;
                assert!(!running);
            }
        }
    }
    assert!(saw_enable);
    assert!(saw_disable);

    // Also verify service cancel dismisses any active rest reminder cleanly.
    let cancel = CancellationToken::new();
    let svc_cancel = cancel.clone();
    let svc_root = root.clone();
    let handle =
        tokio::spawn(async move { run(svc_root, SERVICE_UNIT_NAME.to_string(), svc_cancel).await });
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    host.manual_rest();
    assert!(host.snapshot().fatigue.is_resting);
    cancel.cancel();
    handle.await.unwrap().unwrap();
    assert!(!host.snapshot().fatigue.is_resting);

    let mut saw_cancelled_rest = false;
    while let Some(ev) = sub.try_recv() {
        if let InputMonitorEventKind::RestReminderDismissed { reason, .. } = ev.kind
            && reason == RestDismissReason::Cancelled
        {
            saw_cancelled_rest = true;
        }
    }
    assert!(saw_cancelled_rest);
}

#[tokio::test]
async fn system_resume_category_removal_and_status_privacy_checks() {
    let fixture = TempFixture::new("resume-and-status");
    let root = &fixture.path;
    let host = mount_headless_host(root).unwrap();

    // Status reports privacy mode and healthy state on headless host.
    let status = execute(root, "input-monitor.status", json!({}))
        .await
        .unwrap();
    assert_eq!(status["state"], "running");
    let checks = status["checks"].as_array().unwrap();
    assert!(checks.iter().any(|c| c["id"] == "privacy.mode" && c["ok"] == true));
    assert!(checks.iter().any(|c| c["id"] == "capture.running" && c["ok"] == true));

    // Category override add & remove via both `remove: true` and `category: null`.
    execute(
        root,
        "input-monitor.set-category",
        json!({ "bundleId": "notepad.exe", "category": "office" }),
    )
    .await
    .unwrap();
    assert_eq!(host.categories().category_for("notepad.exe"), AppCategory::Office);
    execute(
        root,
        "input-monitor.set-category",
        json!({ "bundleId": "notepad.exe", "remove": true }),
    )
    .await
    .unwrap();
    assert_eq!(host.categories().category_for("notepad.exe"), AppCategory::Other);

    execute(
        root,
        "input-monitor.set-category",
        json!({ "bundleId": "notepad.exe", "category": "design" }),
    )
    .await
    .unwrap();
    assert_eq!(host.categories().category_for("notepad.exe"), AppCategory::Design);
    execute(
        root,
        "input-monitor.set-category",
        json!({ "bundleId": "notepad.exe", "category": null }),
    )
    .await
    .unwrap();
    assert_eq!(host.categories().category_for("notepad.exe"), AppCategory::Other);

    // System resume resets fatigue only when remindAfterResume is enabled.
    let mut now = local_time(2026, 8, 20, 10, 0, 0);
    let mut kd = synth_event(InputEventKind::KeyDown, now);
    kd.key_code = Some(65);
    host.ingest_record(kd.clone());
    for _ in 0..10 {
        now = now + chrono::Duration::seconds(1);
        host.tick_fatigue(now, false);
        let mut next = kd.clone();
        next.wall_time = now;
        host.ingest_record(next);
    }
    assert!(host.snapshot().fatigue.value > 0.0);
    assert!(!host.ingest_system_resume(now + chrono::Duration::seconds(2)));
    assert!(host.snapshot().fatigue.value > 0.0);

    execute(
        root,
        "input-monitor.settings.apply",
        json!({ "values": { "remindAfterResume": true } }),
    )
    .await
    .unwrap();
    assert!(host.ingest_system_resume(now + chrono::Duration::seconds(3)));
    assert_eq!(host.snapshot().fatigue.value, 0.0);
}
