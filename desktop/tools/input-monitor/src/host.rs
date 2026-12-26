//! Host runtime, shared per-root state registry, typed local UI event delivery,
//! cancellation-safe opt-in background service unit loop, and public
//! `execute` / `run` / `subscribe` entrypoints.

use std::collections::{HashMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use chrono::{DateTime, FixedOffset, Local};
use serde_json::{Value, json};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::aggregator::MetricsAggregator;
use crate::categories::{AppCategoryMap, key_buckets};
use crate::db::{EventRepository, MonitorDatabase, day_string};
use crate::events::{
    CompletionSoundInfo, EventHub, EventSubscription, InputMonitorEventKind, REST_WINDOW_ID,
    RestDismissReason,
};
use crate::fatigue::FatigueEngine;
use crate::models::{
    AppCategory, DaySummary, FatigueActivitySource, FrontAppSession, InputEventKind,
    InputEventRecord, LiveSnapshot, MODULE_ID, SERVICE_UNIT_NAME, ScreenBounds, StatsQuery,
};
use crate::platform::{
    PlatformBackend, PlatformEvent, RestCompletionSound, create_platform_backend,
    enumerate_displays, is_windows_platform, play_completion_sound, suppress_live_capture,
};
use crate::settings::{MonitorSettings, read_bool, read_i64, read_string};
use crate::stats::build_stats_payload;

pub const DEFAULT_BUFFER_CAPACITY: usize = 500;

const REST_TITLE: &str = "该休息了";
const REST_SUBTITLE: &str = "起身活动一下，看看远处";
const REST_SKIP_LABEL: &str = "跳过本次（Esc）";

struct CollectionState {
    aggregator: MetricsAggregator,
    buffer: Vec<InputEventRecord>,
    unwritten_days: VecDeque<DaySummary>,
    unwritten_sessions: VecDeque<FrontAppSession>,
    buffer_capacity: usize,
}

struct FatigueState {
    engine: FatigueEngine,
    dirty: bool,
    rest_started_at: Option<DateTime<FixedOffset>>,
    rest_total_seconds: i64,
    last_emitted_remaining: i64,
}

pub struct InputMonitorHost {
    settings_path: PathBuf,
    database: MonitorDatabase,
    repository: EventRepository,
    categories: AppCategoryMap,
    settings: Mutex<MonitorSettings>,
    collection: Mutex<CollectionState>,
    fatigue: Mutex<FatigueState>,
    backend_lifecycle: Mutex<()>,
    backend: Mutex<Option<Box<dyn PlatformBackend>>>,
    capture_cancel: Mutex<Option<CancellationToken>>,
    capture_generation: AtomicU64,
    accepting_capture_events: AtomicBool,
    capture_running: AtomicBool,
    service_active: AtomicBool,
    suppress_os_actions: bool,
    events: EventHub,
    service_wake: Notify,
}

impl InputMonitorHost {
    pub fn open(data_directory: &Path) -> Result<Self> {
        Self::open_internal(data_directory, suppress_live_capture())
    }

    /// Opens a host instance with all OS hooks, display probes, and audio playback suppressed.
    /// Intended for deterministic tests and headless environments.
    pub fn open_headless(data_directory: &Path) -> Result<Self> {
        Self::open_internal(data_directory, true)
    }

    fn open_internal(data_directory: &Path, suppress_os_actions: bool) -> Result<Self> {
        fs::create_dir_all(data_directory)?;
        let settings_path = data_directory.join("settings.json");
        let (mut settings, settings_sanitized) =
            MonitorSettings::load_from_path_with_status(&settings_path);
        let categories = AppCategoryMap::new();
        categories.replace_overrides(&settings.category_overrides);

        let database = MonitorDatabase::open_history(data_directory)?;
        let repository = EventRepository::new(database.clone(), categories.clone());
        let now = Local::now().fixed_offset();
        let today = day_string(now);
        let mut aggregator = MetricsAggregator::new(Some(today.clone()));
        let baseline = repository.interaction_minutes(&today)?;
        aggregator.restore_interaction_baseline(baseline);
        let _ = repository.purge_expired_data(settings.data_retention_days);

        let engine = FatigueEngine::new(&mut settings, now);
        let sanitized = settings_sanitized || engine.sanitized_persisted_value;
        let rest_total_seconds = settings.rest_duration_seconds.max(10);
        if sanitized {
            let _ = settings.save_to_path(&settings_path);
        }

        Ok(Self {
            settings_path,
            database,
            repository,
            categories,
            settings: Mutex::new(settings),
            collection: Mutex::new(CollectionState {
                aggregator,
                buffer: Vec::new(),
                unwritten_days: VecDeque::new(),
                unwritten_sessions: VecDeque::new(),
                buffer_capacity: DEFAULT_BUFFER_CAPACITY,
            }),
            fatigue: Mutex::new(FatigueState {
                engine,
                dirty: false,
                rest_started_at: None,
                rest_total_seconds,
                last_emitted_remaining: 0,
            }),
            backend_lifecycle: Mutex::new(()),
            backend: Mutex::new(None),
            capture_cancel: Mutex::new(None),
            capture_generation: AtomicU64::new(0),
            accepting_capture_events: AtomicBool::new(false),
            capture_running: AtomicBool::new(false),
            service_active: AtomicBool::new(false),
            suppress_os_actions,
            events: EventHub::default(),
            service_wake: Notify::new(),
        })
    }

    pub fn repository(&self) -> &EventRepository {
        &self.repository
    }

    pub fn database(&self) -> &MonitorDatabase {
        &self.database
    }

    pub fn categories(&self) -> &AppCategoryMap {
        &self.categories
    }

    pub fn settings(&self) -> MonitorSettings {
        self.settings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn subscribe_events(&self, after_seq: u64) -> EventSubscription {
        self.events.subscribe(after_seq)
    }

    pub fn latest_event_seq(&self) -> u64 {
        self.events.latest_seq()
    }

    pub fn close_events(&self) {
        self.events.close();
    }

    pub fn capture_generation(&self) -> u64 {
        self.capture_generation.load(Ordering::Acquire)
    }

    pub fn is_accepting_capture_events(&self) -> bool {
        self.accepting_capture_events.load(Ordering::Acquire)
    }

    pub fn capture_running(&self) -> bool {
        if self.capture_running.load(Ordering::Acquire) {
            return true;
        }
        self.backend
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|b| b.is_capture_running())
    }

    pub fn screen_locked(&self) -> bool {
        self.backend
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|b| b.is_screen_locked())
    }

    pub fn front_app_name(&self) -> Option<String> {
        self.backend
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .and_then(|b| b.current_app_name())
    }

    pub fn bump_event(&self) -> u64 {
        self.events
            .publish(InputMonitorEventKind::StatsChanged {
                reason: "manual".to_string(),
            })
            .seq
    }

    fn emit_stats_changed(&self, reason: impl Into<String>) -> u64 {
        self.events
            .publish(InputMonitorEventKind::StatsChanged {
                reason: reason.into(),
            })
            .seq
    }

    pub fn snapshot(&self) -> LiveSnapshot {
        self.snapshot_at(Local::now().fixed_offset())
    }

    pub fn snapshot_at(&self, now: DateTime<FixedOffset>) -> LiveSnapshot {
        let metrics = self
            .collection
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .aggregator
            .snapshot();
        let (fatigue_snap, rest_remaining, rest_total) = {
            let guard = self.fatigue.lock().unwrap_or_else(|e| e.into_inner());
            let remaining = if guard.engine.is_resting {
                remaining_seconds(guard.rest_started_at, guard.rest_total_seconds, now)
            } else {
                0
            };
            (guard.engine.snapshot(), remaining, guard.rest_total_seconds)
        };
        LiveSnapshot {
            metrics,
            fatigue: fatigue_snap,
            front_app_name: self.front_app_name(),
            capture_running: self.capture_running(),
            screen_locked: self.screen_locked(),
            storage_notice: self.database.recovery_notice.clone(),
            rest_remaining_seconds: rest_remaining,
            rest_total_seconds: rest_total,
        }
    }

    /// Records a synthetic or captured input event, respecting `settings.privacy_mode`.
    ///
    /// When `privacy_mode` is enabled, raw key codes are kept strictly in memory inside
    /// `MetricsAggregator` to pair `KeyDown`/`KeyUp` hold durations, and are cleared together
    /// with typed characters, modifier flags, and click/scroll coordinates before buffering.
    /// When `privacy_mode` is disabled, key codes, characters, modifiers, and coordinates are preserved.
    pub fn ingest_record(&self, mut record: InputEventRecord) {
        let privacy_mode = self
            .settings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .privacy_mode;
        if privacy_mode {
            record.characters = None;
            record.modifiers = 0;
            match record.kind {
                InputEventKind::KeyDown | InputEventKind::KeyUp => {
                    if record.key_bucket.is_none() {
                        record.key_bucket = Some(key_buckets::for_vk(record.key_code).to_string());
                    }
                }
                InputEventKind::FlagsChanged => {
                    record.key_bucket = Some(key_buckets::MODIFIER.to_string());
                }
                _ => {}
            }
        }

        let wall = record.wall_time;
        let source = match record.kind {
            InputEventKind::KeyDown | InputEventKind::KeyUp | InputEventKind::FlagsChanged => {
                FatigueActivitySource::Keyboard
            }
            _ => FatigueActivitySource::Mouse,
        };
        {
            let mut col = self.collection.lock().unwrap_or_else(|e| e.into_inner());
            col.aggregator.process(&record);
            if privacy_mode && record.kind != InputEventKind::MouseMoveSample {
                record.key_code = None;
                record.x = None;
                record.y = None;
            }
            col.buffer.push(record);
            if col.buffer.len() >= col.buffer_capacity {
                let _ = flush_buffer_locked(&self.repository, &mut col);
            }
        }
        let wake_for_fatigue = {
            let mut settings = self.settings.lock().unwrap_or_else(|e| e.into_inner());
            let mut f = self.fatigue.lock().unwrap_or_else(|e| e.into_inner());
            if f.engine.notify_activity(source, &mut settings, wall) {
                f.dirty = true;
                true
            } else {
                false
            }
        };
        if wake_for_fatigue {
            self.service_wake.notify_waiters();
        }
    }

    pub fn ingest_session(&self, mut session: FrontAppSession) {
        let privacy_mode = self
            .settings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .privacy_mode;
        if privacy_mode {
            session.window_title = None;
        }
        let mut col = self.collection.lock().unwrap_or_else(|e| e.into_inner());
        if self.repository.insert_app_session(&session).is_err() {
            col.unwritten_sessions.push_back(session);
        }
    }

    pub fn ingest_heartbeat(&self, now: DateTime<FixedOffset>, screen_locked: bool) {
        let interval = self
            .settings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .app_heartbeat_seconds;
        let mut col = self.collection.lock().unwrap_or_else(|e| e.into_inner());
        col.aggregator
            .process_app_heartbeat(interval, now, screen_locked);
    }

    /// Handles an OS resume notification, resetting fatigue only when `remind_after_resume` is on.
    pub fn ingest_system_resume(&self, now: DateTime<FixedOffset>) -> bool {
        let reset = {
            let mut settings = self.settings.lock().unwrap_or_else(|e| e.into_inner());
            let mut f = self.fatigue.lock().unwrap_or_else(|e| e.into_inner());
            let did_reset = f.engine.on_system_resume(&mut settings, now);
            if did_reset {
                f.dirty = true;
            }
            did_reset
        };
        if reset {
            let _ = self.flush_fatigue_settings();
        }
        self.events
            .publish(InputMonitorEventKind::SystemResumed { fatigue_reset: reset });
        if reset {
            self.emit_stats_changed("system.resume");
        }
        self.service_wake.notify_waiters();
        reset
    }

    /// Ingests a platform event only if it matches the active opt-in capture generation.
    pub fn ingest_platform_event_if_current(&self, generation: u64, event: PlatformEvent) -> bool {
        if !self.accepting_capture_events.load(Ordering::Acquire)
            || generation != self.capture_generation.load(Ordering::Acquire)
        {
            return false;
        }
        match event {
            PlatformEvent::Input(record) => self.ingest_record(record),
            PlatformEvent::SessionCompleted(session) => self.ingest_session(session),
            PlatformEvent::Heartbeat(now, locked) => self.ingest_heartbeat(now, locked),
            PlatformEvent::SystemResumed(now) => {
                self.ingest_system_resume(now);
            }
        }
        true
    }

    pub fn flush_and_drain(&self) -> Result<()> {
        {
            let mut col = self.collection.lock().unwrap_or_else(|e| e.into_inner());
            flush_buffer_locked(&self.repository, &mut col)?;
            while let Some(session) = col.unwritten_sessions.front() {
                self.repository.insert_app_session(session)?;
                col.unwritten_sessions.pop_front();
            }
            persist_pending_days_locked(&self.repository, &mut col)?;
            for delta in col.aggregator.drain_deltas() {
                if delta.is_empty() {
                    continue;
                }
                col.unwritten_days.push_back(delta);
            }
            persist_pending_days_locked(&self.repository, &mut col)?;
        }
        self.flush_fatigue_settings()?;
        Ok(())
    }

    pub fn flush_fatigue_settings(&self) -> Result<()> {
        let should_write = {
            let mut f = self.fatigue.lock().unwrap_or_else(|e| e.into_inner());
            if f.dirty {
                f.dirty = false;
                true
            } else {
                false
            }
        };
        if should_write {
            let res = self.persist_settings();
            if res.is_err() {
                self.fatigue.lock().unwrap_or_else(|e| e.into_inner()).dirty = true;
            }
            return res;
        }
        Ok(())
    }

    pub fn tick_fatigue(&self, now: DateTime<FixedOffset>, screen_locked: bool) -> bool {
        let (should_remind, countdown_update, completed_sound) = {
            let mut settings = self.settings.lock().unwrap_or_else(|e| e.into_inner());
            let mut f = self.fatigue.lock().unwrap_or_else(|e| e.into_inner());
            if f.engine.is_resting {
                let remaining = remaining_seconds(f.rest_started_at, f.rest_total_seconds, now);
                if remaining <= 0 {
                    f.engine.rest_done(&mut settings, now);
                    f.rest_started_at = None;
                    f.last_emitted_remaining = 0;
                    f.dirty = true;
                    (
                        false,
                        None,
                        Some(RestCompletionSound {
                            enabled: settings.sound_enabled,
                            name: settings.sound_name.clone(),
                            volume: settings.sound_volume,
                        }),
                    )
                } else {
                    let update = if remaining != f.last_emitted_remaining {
                        f.last_emitted_remaining = remaining;
                        Some((remaining, f.rest_total_seconds))
                    } else {
                        None
                    };
                    (false, update, None)
                }
            } else {
                let (remind, changed) = f.engine.tick_with_change(&mut settings, now, screen_locked);
                if remind {
                    let total = settings.rest_duration_seconds.max(10);
                    f.rest_started_at = Some(now);
                    f.rest_total_seconds = total;
                    f.last_emitted_remaining = total;
                }
                if changed {
                    f.dirty = true;
                }
                (remind, None, None)
            }
        };

        if let Some(sound) = completed_sound {
            let played = self.play_sound_if_allowed(&sound);
            let _ = self.flush_fatigue_settings();
            self.events
                .publish(InputMonitorEventKind::RestReminderDismissed {
                    window_id: REST_WINDOW_ID.to_string(),
                    reason: RestDismissReason::Completed,
                    completion_sound: Some(CompletionSoundInfo {
                        enabled: sound.enabled,
                        name: sound.name,
                        volume: sound.volume,
                        already_played: played,
                    }),
                });
            self.emit_stats_changed("fatigue.rest-done");
        } else if let Some((remaining, total)) = countdown_update {
            self.events
                .publish(InputMonitorEventKind::RestCountdownUpdated {
                    window_id: REST_WINDOW_ID.to_string(),
                    remaining_seconds: remaining,
                    total_seconds: total,
                });
        } else if should_remind {
            let total = self
                .fatigue
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .rest_total_seconds;
            let _ = self.flush_fatigue_settings();
            self.events
                .publish(InputMonitorEventKind::RestReminderRequested {
                    window_id: REST_WINDOW_ID.to_string(),
                    total_seconds: total,
                    remaining_seconds: total,
                    title: REST_TITLE.to_string(),
                    subtitle: REST_SUBTITLE.to_string(),
                    skip_label: REST_SKIP_LABEL.to_string(),
                    manual: false,
                });
            self.emit_stats_changed("fatigue.remind");
            self.service_wake.notify_waiters();
        }
        should_remind
    }

    pub fn manual_rest(&self) {
        let now = Local::now().fixed_offset();
        let duration = self
            .settings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .rest_duration_seconds
            .max(10);
        let started = {
            let mut f = self.fatigue.lock().unwrap_or_else(|e| e.into_inner());
            if f.engine.manual_rest() {
                f.rest_started_at = Some(now);
                f.rest_total_seconds = duration;
                f.last_emitted_remaining = duration;
                true
            } else {
                false
            }
        };
        if started {
            self.events
                .publish(InputMonitorEventKind::RestReminderRequested {
                    window_id: REST_WINDOW_ID.to_string(),
                    total_seconds: duration,
                    remaining_seconds: duration,
                    title: REST_TITLE.to_string(),
                    subtitle: REST_SUBTITLE.to_string(),
                    skip_label: REST_SKIP_LABEL.to_string(),
                    manual: true,
                });
            self.emit_stats_changed("input-monitor.rest");
            self.service_wake.notify_waiters();
        }
    }

    pub fn skip_rest(&self) -> Result<()> {
        let now = Local::now().fixed_offset();
        let was_resting = {
            let mut settings = self.settings.lock().unwrap_or_else(|e| e.into_inner());
            let mut f = self.fatigue.lock().unwrap_or_else(|e| e.into_inner());
            let prev = f.engine.is_resting;
            f.engine.skip(&mut settings, now);
            f.rest_started_at = None;
            f.last_emitted_remaining = 0;
            f.dirty = false;
            prev
        };
        self.persist_settings()?;
        if was_resting {
            self.events
                .publish(InputMonitorEventKind::RestReminderDismissed {
                    window_id: REST_WINDOW_ID.to_string(),
                    reason: RestDismissReason::Skipped,
                    completion_sound: None,
                });
        }
        self.emit_stats_changed("input-monitor.skip");
        self.service_wake.notify_waiters();
        Ok(())
    }

    /// Completes an active rest break naturally, playing the completion sound if configured.
    pub fn complete_rest(&self) -> Result<bool> {
        let now = Local::now().fixed_offset();
        let completed_sound = {
            let mut settings = self.settings.lock().unwrap_or_else(|e| e.into_inner());
            let mut f = self.fatigue.lock().unwrap_or_else(|e| e.into_inner());
            if !f.engine.is_resting {
                return Ok(false);
            }
            f.engine.rest_done(&mut settings, now);
            f.rest_started_at = None;
            f.last_emitted_remaining = 0;
            f.dirty = false;
            RestCompletionSound {
                enabled: settings.sound_enabled,
                name: settings.sound_name.clone(),
                volume: settings.sound_volume,
            }
        };
        let played = self.play_sound_if_allowed(&completed_sound);
        self.persist_settings()?;
        self.events
            .publish(InputMonitorEventKind::RestReminderDismissed {
                window_id: REST_WINDOW_ID.to_string(),
                reason: RestDismissReason::Completed,
                completion_sound: Some(CompletionSoundInfo {
                    enabled: completed_sound.enabled,
                    name: completed_sound.name,
                    volume: completed_sound.volume,
                    already_played: played,
                }),
            });
        self.emit_stats_changed("input-monitor.rest-done");
        self.service_wake.notify_waiters();
        Ok(true)
    }

    /// Dismisses any active rest reminder overlay when the service shuts down.
    pub fn dismiss_rest_for_cancel(&self) {
        let was_resting = {
            let mut settings = self.settings.lock().unwrap_or_else(|e| e.into_inner());
            let mut f = self.fatigue.lock().unwrap_or_else(|e| e.into_inner());
            let prev = f.engine.is_resting;
            if prev {
                f.engine.rest_done(&mut settings, Local::now().fixed_offset());
                f.rest_started_at = None;
                f.last_emitted_remaining = 0;
                f.dirty = true;
            }
            prev
        };
        if was_resting {
            let _ = self.flush_fatigue_settings();
            self.events
                .publish(InputMonitorEventKind::RestReminderDismissed {
                    window_id: REST_WINDOW_ID.to_string(),
                    reason: RestDismissReason::Cancelled,
                    completion_sound: None,
                });
        }
    }

    pub fn set_paused(&self, paused: bool) -> Result<bool> {
        let now = Local::now().fixed_offset();
        let (resulting, dismissed_rest) = {
            let mut settings = self.settings.lock().unwrap_or_else(|e| e.into_inner());
            let mut f = self.fatigue.lock().unwrap_or_else(|e| e.into_inner());
            let was_resting = f.engine.is_resting;
            f.engine.set_paused(paused, &mut settings, now);
            let dismissed = paused && was_resting;
            if dismissed {
                f.rest_started_at = None;
                f.last_emitted_remaining = 0;
            }
            f.dirty = false;
            (f.engine.is_paused, dismissed)
        };
        self.persist_settings()?;
        if dismissed_rest {
            self.events
                .publish(InputMonitorEventKind::RestReminderDismissed {
                    window_id: REST_WINDOW_ID.to_string(),
                    reason: RestDismissReason::Paused,
                    completion_sound: None,
                });
        }
        self.events
            .publish(InputMonitorEventKind::RemindersPausedChanged { paused: resulting });
        self.emit_stats_changed("input-monitor.pause");
        self.service_wake.notify_waiters();
        Ok(resulting)
    }

    pub fn set_category(&self, bundle_id: &str, category: AppCategory) -> Result<()> {
        self.set_category_optional(bundle_id, Some(category))
    }

    pub fn set_category_optional(
        &self,
        bundle_id: &str,
        category: Option<AppCategory>,
    ) -> Result<()> {
        self.categories.set_override(bundle_id, category);
        self.persist_settings()?;
        self.events.publish(InputMonitorEventKind::SettingsChanged);
        self.emit_stats_changed("input-monitor.set-category");
        Ok(())
    }

    pub fn set_capture_enabled(&self, enabled: bool) -> Result<()> {
        let prev = {
            let mut settings = self.settings.lock().unwrap_or_else(|e| e.into_inner());
            let old = settings.capture_enabled;
            settings.capture_enabled = enabled;
            old
        };
        if !enabled {
            self.stop_platform_backend();
            let _ = self.flush_and_drain();
        }
        self.persist_settings()?;
        if prev != enabled || !enabled {
            self.events
                .publish(InputMonitorEventKind::CaptureStateChanged {
                    enabled,
                    running: self.capture_running(),
                    reason: "input-monitor.capture".to_string(),
                });
        }
        self.emit_stats_changed("input-monitor.capture");
        self.service_wake.notify_waiters();
        Ok(())
    }

    pub fn clear_collected_data(&self) -> Result<()> {
        let today = day_string(Local::now().fixed_offset());
        {
            let mut col = self.collection.lock().unwrap_or_else(|e| e.into_inner());
            self.repository.clear_all_data()?;
            col.buffer.clear();
            col.unwritten_days.clear();
            col.unwritten_sessions.clear();
            col.aggregator.reset(today);
        }
        self.events.publish(InputMonitorEventKind::DataCleared);
        self.emit_stats_changed("input-monitor.data.clear");
        Ok(())
    }

    pub fn apply_settings_patch(&self, patch: &Value) -> Result<MonitorSettings> {
        let (prev_capture, snapshot, dist, hb, retention, capture_enabled) = {
            let mut settings = self.settings.lock().unwrap_or_else(|e| e.into_inner());
            let prev = settings.capture_enabled;
            settings.apply_patch(patch);
            (
                prev,
                settings.clone(),
                settings.track_sample_distance,
                settings.app_heartbeat_seconds,
                settings.data_retention_days,
                settings.capture_enabled,
            )
        };
        {
            let mut guard = self.backend.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(backend) = guard.as_mut() {
                backend.update_track_sample_distance(dist);
                backend.update_heartbeat_interval_secs(hb);
            }
        }
        if !capture_enabled {
            self.stop_platform_backend();
            let _ = self.flush_and_drain();
        }
        let _ = self.repository.purge_expired_data(retention);
        self.persist_settings()?;
        if prev_capture != capture_enabled {
            self.events
                .publish(InputMonitorEventKind::CaptureStateChanged {
                    enabled: capture_enabled,
                    running: self.capture_running(),
                    reason: "input-monitor.settings.apply".to_string(),
                });
        }
        self.events.publish(InputMonitorEventKind::SettingsChanged);
        self.emit_stats_changed("input-monitor.settings.apply");
        self.service_wake.notify_waiters();
        Ok(snapshot)
    }

    pub fn build_stats(&self, query: &StatsQuery) -> Result<Value> {
        if self.capture_running() {
            let _ = self.flush_and_drain();
        }
        let live = self.snapshot();
        let settings = self.settings();
        build_stats_payload(&self.repository, &live, &settings, query)
    }

    pub fn status_json(&self) -> Value {
        let snap = self.snapshot();
        let settings = self.settings();
        let windows = is_windows_platform();
        let capture_ok = !settings.capture_enabled || !windows || snap.capture_running || self.suppress_os_actions;
        let checks = json!([
            {
                "id": "privacy.mode",
                "title": "Privacy mode",
                "ok": true,
                "message": if settings.privacy_mode {
                    "隐私模式已开启：仅记录按键分类与计数，不记录输入字符、键码或窗口标题。"
                } else {
                    "完整统计模式：记录按键热区、点击坐标与前台窗口标题（可在设置中开启隐私模式）。"
                }
            },
            {
                "id": "platform.windows",
                "title": "Windows capture",
                "ok": windows,
                "message": if windows {
                    "Low-level hooks are available."
                } else {
                    "Input capture currently runs on Windows only."
                }
            },
            {
                "id": "capture.running",
                "title": "Collector",
                "ok": capture_ok,
                "message": if snap.capture_running {
                    "Collecting keyboard, mouse, and foreground app activity."
                } else if settings.capture_enabled {
                    "Capture is enabled, waiting for supported backend."
                } else {
                    "Collector is paused."
                }
            }
        ]);
        let summary = if snap.capture_running {
            format!(
                "疲劳 {}% · 今日互动 {}",
                snap.fatigue.percentage,
                format_duration(snap.metrics.interaction_seconds)
            )
        } else if settings.capture_enabled && !windows {
            "Input Monitor is installed, but live capture is Windows-only.".to_string()
        } else if settings.capture_enabled {
            format!(
                "采集已开启 · 疲劳 {}% · 今日互动 {}",
                snap.fatigue.percentage,
                format_duration(snap.metrics.interaction_seconds)
            )
        } else {
            format!(
                "采集已暂停 · 疲劳 {}% · 今日互动 {}",
                snap.fatigue.percentage,
                format_duration(snap.metrics.interaction_seconds)
            )
        };
        json!({
            "moduleId": MODULE_ID,
            "state": if capture_ok { "running" } else { "degraded" },
            "summary": summary,
            "timestamp": Local::now().to_rfc3339(),
            "checks": checks,
            "eventSequence": self.events.latest_seq(),
        })
    }

    fn persist_settings(&self) -> Result<()> {
        let mut settings = self.settings.lock().unwrap_or_else(|e| e.into_inner());
        settings.clamp();
        settings.category_overrides = self.categories.overrides();
        settings.save_to_path(&self.settings_path)
    }

    fn play_sound_if_allowed(&self, sound: &RestCompletionSound) -> bool {
        if self.suppress_os_actions || !sound.enabled || sound.volume <= 0.0 {
            return false;
        }
        play_completion_sound(sound);
        true
    }

    fn has_active_service_work(&self) -> bool {
        let capture_running = self.capture_running();
        let has_fatigue = self
            .fatigue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .engine
            .has_pending_timer();
        capture_running || has_fatigue
    }

    /// Ensures the platform capture backend and event consumer are running whenever
    /// `settings.capture_enabled` is true on a real (non-headless) host.
    /// Serialized by `backend_lifecycle` so concurrent calls from `execute()` and `run()`
    /// never install duplicate OS hooks.
    pub fn ensure_capture_running(self: &Arc<Self>) -> bool {
        let _lifecycle = self
            .backend_lifecycle
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let settings = self.settings();
        if !settings.capture_enabled || self.suppress_os_actions {
            return false;
        }
        let mut guard = self.backend.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(backend) = guard.as_ref()
            && backend.is_capture_running()
        {
            self.capture_running.store(true, Ordering::Release);
            self.accepting_capture_events.store(true, Ordering::Release);
            return true;
        }
        if guard.is_none() {
            *guard = create_platform_backend(
                self.categories.clone(),
                settings.track_sample_distance,
                settings.app_heartbeat_seconds,
            );
        }
        let Some(backend) = guard.as_mut() else {
            self.capture_running.store(false, Ordering::Release);
            self.accepting_capture_events.store(false, Ordering::Release);
            return false;
        };

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<PlatformEvent>();
        let generation = self.capture_generation.fetch_add(1, Ordering::AcqRel) + 1;
        let token = CancellationToken::new();
        *self
            .capture_cancel
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(token.clone());
        self.accepting_capture_events.store(true, Ordering::Release);
        if let Err(err) = backend.start(tx, token.clone()) {
            eprintln!("InputMonitor failed to start platform capture: {err}");
            self.accepting_capture_events.store(false, Ordering::Release);
            self.capture_running.store(false, Ordering::Release);
            *self
                .capture_cancel
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = None;
            self.events
                .publish(InputMonitorEventKind::CaptureStateChanged {
                    enabled: true,
                    running: false,
                    reason: "start-failed".to_string(),
                });
            return false;
        }
        let running = backend.is_capture_running();
        self.capture_running.store(running, Ordering::Release);
        if !running {
            self.accepting_capture_events.store(false, Ordering::Release);
            token.cancel();
            *self
                .capture_cancel
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = None;
            return false;
        }

        let weak = Arc::downgrade(self);
        let task_token = token;
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let mut last_drain = tokio::time::Instant::now();
                let mut tick = tokio::time::interval(Duration::from_secs(1));
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    tokio::select! {
                        _ = task_token.cancelled() => break,
                        maybe_ev = rx.recv() => {
                            let Some(ev) = maybe_ev else {
                                break;
                            };
                            let Some(host) = weak.upgrade() else {
                                break;
                            };
                            if !host.ingest_platform_event_if_current(generation, ev) {
                                break;
                            }
                        }
                        _ = tick.tick() => {
                            let Some(host) = weak.upgrade() else {
                                break;
                            };
                            if !host.capture_running() {
                                break;
                            }
                            if !host.service_active.load(Ordering::Acquire) {
                                let now = Local::now().fixed_offset();
                                host.tick_fatigue(now, host.screen_locked());
                                if last_drain.elapsed() >= Duration::from_secs(30) {
                                    last_drain = tokio::time::Instant::now();
                                    let _ = host.flush_and_drain();
                                }
                            }
                        }
                    }
                }
            });
        } else {
            let _ = std::thread::Builder::new()
                .name("InputMonitor.Consumer".into())
                .spawn(move || {
                    while let Some(ev) = rx.blocking_recv() {
                        let Some(host) = weak.upgrade() else {
                            break;
                        };
                        if !host.ingest_platform_event_if_current(generation, ev) {
                            break;
                        }
                    }
                });
        }

        self.events
            .publish(InputMonitorEventKind::CaptureStateChanged {
                enabled: true,
                running: true,
                reason: "started".to_string(),
            });
        true
    }

    pub(crate) fn stop_platform_backend(&self) {
        let _lifecycle = self
            .backend_lifecycle
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // Flip admission gate and bump generation before stopping hooks so late callbacks
        // are rejected immediately and never enter the buffer or SQLite.
        self.accepting_capture_events.store(false, Ordering::Release);
        self.capture_running.store(false, Ordering::Release);
        self.capture_generation.fetch_add(1, Ordering::AcqRel);
        if let Some(token) = self
            .capture_cancel
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            token.cancel();
        }
        let mut guard = self.backend.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(mut backend) = guard.take() {
            backend.stop();
        }
    }
}

fn remaining_seconds(
    started_at: Option<DateTime<FixedOffset>>,
    total_seconds: i64,
    now: DateTime<FixedOffset>,
) -> i64 {
    match started_at {
        Some(started) => {
            let elapsed = (now - started).num_seconds().max(0);
            (total_seconds - elapsed).max(0)
        }
        None => total_seconds.max(0),
    }
}

fn flush_buffer_locked(repo: &EventRepository, col: &mut CollectionState) -> Result<()> {
    if col.buffer.is_empty() {
        return Ok(());
    }
    repo.insert_batch(&col.buffer)?;
    col.buffer.clear();
    Ok(())
}

fn persist_pending_days_locked(repo: &EventRepository, col: &mut CollectionState) -> Result<()> {
    while let Some(delta) = col.unwritten_days.front() {
        repo.merge_daily_stats(&delta.day, delta)?;
        col.unwritten_days.pop_front();
    }
    Ok(())
}

fn format_duration(seconds: f64) -> String {
    let total = seconds.max(0.0) as i64;
    let hours = total / 3600;
    let minutes = (total % 3600) / 60;
    let secs = total % 60;
    if hours > 0 {
        format!("{hours}小时{minutes}分")
    } else {
        format!("{minutes}分{secs}秒")
    }
}

fn registry() -> &'static Mutex<HashMap<PathBuf, Arc<InputMonitorHost>>> {
    static REGISTRY: OnceLock<Mutex<HashMap<PathBuf, Arc<InputMonitorHost>>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn get_or_open_host(root: &Path) -> Result<Arc<InputMonitorHost>> {
    fs::create_dir_all(root)?;
    let key = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let mut map = registry().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(existing) = map.get(&key) {
        return Ok(Arc::clone(existing));
    }
    let host = Arc::new(InputMonitorHost::open(&key)?);
    map.insert(key, Arc::clone(&host));
    Ok(host)
}

/// Mounts a headless host (with all OS hooks, display probes, and audio playback suppressed)
/// at `root` in the shared registry. Returns the mounted host handle.
pub fn mount_headless_host(root: &Path) -> Result<Arc<InputMonitorHost>> {
    fs::create_dir_all(root)?;
    let key = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let host = Arc::new(InputMonitorHost::open_headless(&key)?);
    let previous = registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(key, Arc::clone(&host));
    if let Some(old) = previous {
        old.stop_platform_backend();
        old.dismiss_rest_for_cancel();
        let _ = old.flush_and_drain();
        old.close_events();
    }
    Ok(host)
}

/// Subscribes to typed local UI events for the given data root.
///
/// Pass `after_seq = 0` to receive retained events starting from sequence 1,
/// or pass a previously seen `event.seq` to resume cleanly without duplicates.
pub fn subscribe(root: &Path, after_seq: u64) -> Result<EventSubscription> {
    let host = get_or_open_host(root)?;
    Ok(host.subscribe_events(after_seq))
}

/// Drops a cached host handle, cancels active capture, flushes data, and closes
/// all event subscribers so waiting tasks wake up immediately.
pub fn evict_host(root: &Path) {
    let key = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let removed = registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&key);
    if let Some(host) = removed {
        host.stop_platform_backend();
        host.dismiss_rest_for_cancel();
        let _ = host.flush_and_drain();
        host.close_events();
    }
}

/// Executes an Input Monitor command against the data root without enabling OS capture on paint.
pub async fn execute(root: &Path, command: &str, args: Value) -> Result<Value> {
    let root_owned = root.to_path_buf();
    let command_owned = command.to_string();
    tokio::task::spawn_blocking(move || execute_blocking(&root_owned, &command_owned, args))
        .await
        .map_err(|err| anyhow!("input-monitor command task failed: {err}"))?
}

fn execute_blocking(root: &Path, command: &str, args: Value) -> Result<Value> {
    let host = get_or_open_host(root)?;
    let empty_obj = serde_json::Map::new();
    let obj = args.as_object().unwrap_or(&empty_obj);
    let cmd = command.trim().to_ascii_lowercase();

    match cmd.as_str() {
        "input-monitor.snapshot" => {
            if host.settings().capture_enabled {
                host.ensure_capture_running();
            }
            Ok(serde_json::to_value(host.snapshot())?)
        }
        "input-monitor.stats" => {
            if host.settings().capture_enabled {
                host.ensure_capture_running();
            }
            let screens = parse_screens_arg(obj).unwrap_or_else(|| {
                if host.suppress_os_actions {
                    vec![ScreenBounds::default_primary()]
                } else {
                    enumerate_displays()
                }
            });
            let primary = screens
                .iter()
                .find(|s| s.is_primary)
                .or_else(|| screens.first())
                .cloned()
                .unwrap_or_else(ScreenBounds::default_primary);
            let query = StatsQuery {
                day: read_string(obj, "day"),
                grain: read_string(obj, "grain").unwrap_or_else(|| "day".to_string()),
                dimension: read_string(obj, "dimension").unwrap_or_else(|| "keyboard".to_string()),
                category: read_string(obj, "category"),
                screen_width: read_i64(obj, "screenWidth")
                    .map(|v| v as i32)
                    .unwrap_or(primary.width),
                screen_height: read_i64(obj, "screenHeight")
                    .map(|v| v as i32)
                    .unwrap_or(primary.height),
                screen_origin_x: read_i64(obj, "screenOriginX")
                    .map(|v| v as i32)
                    .unwrap_or(primary.origin_x),
                screen_origin_y: read_i64(obj, "screenOriginY")
                    .map(|v| v as i32)
                    .unwrap_or(primary.origin_y),
                screens,
            };
            host.build_stats(&query)
        }
        "input-monitor.rest" => {
            host.manual_rest();
            Ok(serde_json::to_value(host.snapshot())?)
        }
        "input-monitor.rest-done" => {
            let completed = host.complete_rest()?;
            Ok(json!({
                "completed": completed,
                "snapshot": host.snapshot()
            }))
        }
        "input-monitor.pause" => {
            let next_paused =
                read_bool(obj, "paused").unwrap_or_else(|| !host.snapshot().fatigue.is_paused);
            let paused = host.set_paused(next_paused)?;
            Ok(json!({
                "paused": paused,
                "snapshot": host.snapshot()
            }))
        }
        "input-monitor.skip" => {
            host.skip_rest()?;
            Ok(serde_json::to_value(host.snapshot())?)
        }
        "input-monitor.set-category" => {
            let bundle_id = read_string(obj, "bundleId").unwrap_or_default();
            if bundle_id.trim().is_empty() {
                bail!("bundleId and a valid category are required.");
            }
            let remove = read_bool(obj, "remove").unwrap_or(false)
                || obj.get("category").is_some_and(Value::is_null)
                || read_string(obj, "category").is_some_and(|raw| {
                    matches!(
                        raw.trim().to_ascii_lowercase().as_str(),
                        "default" | "reset" | "none"
                    )
                });
            if remove {
                host.set_category_optional(&bundle_id, None)?;
                return Ok(json!({
                    "bundleId": bundle_id,
                    "removed": true,
                    "category": Value::Null
                }));
            }
            let category_raw = read_string(obj, "category").unwrap_or_default();
            let Some(category) = AppCategory::parse(&category_raw) else {
                bail!("bundleId and a valid category are required.");
            };
            host.set_category(&bundle_id, category)?;
            Ok(json!({
                "bundleId": bundle_id,
                "category": category.as_storage()
            }))
        }
        "input-monitor.capture" => {
            let Some(running) = read_bool(obj, "running") else {
                bail!("running (boolean) is required.");
            };
            host.set_capture_enabled(running)?;
            if running {
                host.ensure_capture_running();
            }
            Ok(json!({
                "running": host.capture_running(),
                "enabled": running,
                "snapshot": host.snapshot()
            }))
        }
        "input-monitor.data.clear" => {
            host.clear_collected_data()?;
            Ok(json!({
                "cleared": true,
                "snapshot": host.snapshot()
            }))
        }
        "input-monitor.status" => {
            if host.settings().capture_enabled {
                host.ensure_capture_running();
            }
            Ok(host.status_json())
        }
        "input-monitor.settings.schema" => Ok(MonitorSettings::schema_json()),
        "input-monitor.settings.get" => Ok(json!({
            "moduleId": MODULE_ID,
            "version": 1,
            "values": host.settings().values_json(),
            "schema": MonitorSettings::schema_json()
        })),
        "input-monitor.settings.validate" => {
            let errors = MonitorSettings::validate_patch(&args);
            Ok(json!({
                "valid": errors.is_empty(),
                "errors": errors
            }))
        }
        "input-monitor.settings.apply" => {
            let updated = host.apply_settings_patch(&args)?;
            if updated.capture_enabled {
                host.ensure_capture_running();
            }
            Ok(json!({
                "moduleId": MODULE_ID,
                "version": 1,
                "values": updated.values_json(),
                "snapshot": host.snapshot()
            }))
        }
        _ => bail!("Command '{command}' is not implemented by Input Monitor."),
    }
}

fn parse_screens_arg(obj: &serde_json::Map<String, Value>) -> Option<Vec<ScreenBounds>> {
    let arr = obj.get("screens")?.as_array()?;
    let screens: Vec<ScreenBounds> = arr
        .iter()
        .filter_map(|item| serde_json::from_value::<ScreenBounds>(item.clone()).ok())
        .collect();
    if screens.is_empty() {
        None
    } else {
        Some(screens)
    }
}

struct ServiceActiveGuard {
    host: Arc<InputMonitorHost>,
}

impl Drop for ServiceActiveGuard {
    fn drop(&mut self) {
        self.host.service_active.store(false, Ordering::Release);
    }
}

/// Runs background service unit `input-monitor.service`.
///
/// Starts capture immediately when `capture_enabled` is true on a supported host,
/// and idles with zero polling when monitoring is paused (or unavailable on this OS)
/// and no active fatigue timer or rest countdown is running.
pub async fn run(root: PathBuf, unit: String, cancel: CancellationToken) -> Result<()> {
    if unit != SERVICE_UNIT_NAME {
        bail!("unknown service unit '{unit}' for {MODULE_ID}");
    }
    let host = {
        let root_clone = root.clone();
        tokio::task::spawn_blocking(move || get_or_open_host(&root_clone))
            .await
            .map_err(|err| anyhow!("open input-monitor host task failed: {err}"))??
    };
    host.service_active.store(true, Ordering::Release);
    let _active_guard = ServiceActiveGuard {
        host: Arc::clone(&host),
    };

    let mut last_drain = tokio::time::Instant::now();

    loop {
        if cancel.is_cancelled() {
            break;
        }

        if host.settings().capture_enabled {
            host.ensure_capture_running();
        } else if host.capture_running() {
            host.stop_platform_backend();
            let _ = host.flush_and_drain();
        }

        if !host.has_active_service_work() {
            let _ = host.flush_and_drain();
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = host.service_wake.notified() => continue,
            }
        }

        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = host.service_wake.notified() => continue,
            _ = tokio::time::sleep(Duration::from_secs(1)) => {
                let now = Local::now().fixed_offset();
                host.tick_fatigue(now, host.screen_locked());
                if last_drain.elapsed() >= Duration::from_secs(30) {
                    last_drain = tokio::time::Instant::now();
                    let _ = host.flush_and_drain();
                }
            }
        }
    }

    let was_capturing = host.capture_running();
    host.stop_platform_backend();
    host.dismiss_rest_for_cancel();
    if was_capturing {
        host.events
            .publish(InputMonitorEventKind::CaptureStateChanged {
                enabled: host.settings().capture_enabled,
                running: false,
                reason: "service.cancelled".to_string(),
            });
    }
    let _ = host.flush_and_drain();
    Ok(())
}
