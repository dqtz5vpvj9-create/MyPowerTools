//! In-memory daily metrics accumulator with midnight rotation and delta draining.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use chrono::{DateTime, FixedOffset, Local, Timelike};

use crate::db::day_string;
use crate::models::{DaySummary, InputEventKind, InputEventRecord, MetricsSnapshot};

#[derive(Debug, Clone)]
pub struct MetricsAggregator {
    pub active_gap_threshold_secs: f64,
    day: String,
    key_count: i32,
    click_count: i32,
    scroll_count: i32,
    move_distance: f64,
    key_duration_ms: i64,
    active_input_seconds: f64,
    active_app_seconds: f64,

    delta_key_count: i32,
    delta_click_count: i32,
    delta_scroll_count: i32,
    delta_move_distance: f64,
    delta_key_duration_ms: i64,
    delta_active_input_seconds: f64,
    delta_active_app_seconds: f64,
    pending_days: VecDeque<DaySummary>,

    key_down_timestamps: BTreeMap<i64, u64>,
    last_event_wall_time: Option<DateTime<FixedOffset>>,
    active_minutes: BTreeSet<i32>,
}

impl MetricsAggregator {
    pub fn new(day: Option<String>) -> Self {
        Self {
            active_gap_threshold_secs: 60.0,
            day: day.unwrap_or_else(|| day_string(Local::now().fixed_offset())),
            key_count: 0,
            click_count: 0,
            scroll_count: 0,
            move_distance: 0.0,
            key_duration_ms: 0,
            active_input_seconds: 0.0,
            active_app_seconds: 0.0,
            delta_key_count: 0,
            delta_click_count: 0,
            delta_scroll_count: 0,
            delta_move_distance: 0.0,
            delta_key_duration_ms: 0,
            delta_active_input_seconds: 0.0,
            delta_active_app_seconds: 0.0,
            pending_days: VecDeque::new(),
            key_down_timestamps: BTreeMap::new(),
            last_event_wall_time: None,
            active_minutes: BTreeSet::new(),
        }
    }

    pub fn day(&self) -> &str {
        &self.day
    }

    pub fn interaction_seconds(&self) -> f64 {
        (self.active_minutes.len() as f64) * 60.0
    }

    pub fn process(&mut self, record: &InputEventRecord) {
        self.rotate_if_needed(record.wall_time);
        self.accumulate_active_time(record.wall_time);
        self.active_minutes.insert(minute_index(record.wall_time));

        match record.kind {
            InputEventKind::KeyDown => {
                if record.is_auto_repeat {
                    return;
                }
                self.key_count += 1;
                self.delta_key_count += 1;
                if let Some(code) = record.key_code {
                    self.key_down_timestamps.insert(code, record.timestamp_ns);
                }
            }
            InputEventKind::KeyUp => {
                let Some(up_code) = record.key_code else {
                    return;
                };
                let Some(down_ts) = self.key_down_timestamps.remove(&up_code) else {
                    return;
                };
                if record.timestamp_ns < down_ts {
                    return;
                }
                let ms = ((record.timestamp_ns - down_ts) / 1_000_000) as i64;
                if !(0..600_000).contains(&ms) {
                    return;
                }
                self.key_duration_ms += ms;
                self.delta_key_duration_ms += ms;
            }
            InputEventKind::LeftClick | InputEventKind::RightClick => {
                self.click_count += 1;
                self.delta_click_count += 1;
            }
            InputEventKind::Scroll => {
                let lines = record.scroll_delta.abs().max(1) as i32;
                self.scroll_count += lines;
                self.delta_scroll_count += lines;
            }
            InputEventKind::MouseMoveSample => {
                self.move_distance += record.move_delta;
                self.delta_move_distance += record.move_delta;
            }
            InputEventKind::FlagsChanged => {}
        }
    }

    pub fn process_app_heartbeat(
        &mut self,
        interval_seconds: f64,
        now: DateTime<FixedOffset>,
        screen_locked: bool,
    ) {
        self.rotate_if_needed(now);
        self.active_app_seconds += interval_seconds;
        self.delta_active_app_seconds += interval_seconds;
        if !screen_locked {
            self.active_minutes.insert(minute_index(now));
        }
    }

    pub fn restore_interaction_baseline(&mut self, minutes: impl IntoIterator<Item = i32>) {
        for minute in minutes {
            if (0..=1439).contains(&minute) {
                self.active_minutes.insert(minute);
            }
        }
    }

    pub fn drain_delta(&mut self) -> DaySummary {
        self.pending_days
            .pop_front()
            .unwrap_or_else(|| self.drain_current_delta())
    }

    pub fn drain_deltas(&mut self) -> Vec<DaySummary> {
        let mut deltas = Vec::with_capacity(self.pending_days.len() + 1);
        while let Some(pending) = self.pending_days.pop_front() {
            deltas.push(pending);
        }
        deltas.push(self.drain_current_delta());
        deltas
    }

    fn drain_current_delta(&mut self) -> DaySummary {
        let delta = DaySummary {
            day: self.day.clone(),
            key_count: self.delta_key_count,
            click_count: self.delta_click_count,
            scroll_count: self.delta_scroll_count,
            key_duration_ms: self.delta_key_duration_ms,
            move_distance: self.delta_move_distance,
            active_input_seconds: self.delta_active_input_seconds,
            active_app_seconds: self.delta_active_app_seconds,
        };
        self.delta_key_count = 0;
        self.delta_click_count = 0;
        self.delta_scroll_count = 0;
        self.delta_key_duration_ms = 0;
        self.delta_move_distance = 0.0;
        self.delta_active_input_seconds = 0.0;
        self.delta_active_app_seconds = 0.0;
        delta
    }

    pub fn snapshot(&self) -> MetricsSnapshot {
        MetricsSnapshot {
            day: self.day.clone(),
            key_count: self.key_count,
            click_count: self.click_count,
            scroll_count: self.scroll_count,
            move_distance: self.move_distance,
            key_duration_ms: self.key_duration_ms,
            active_input_seconds: self.active_input_seconds,
            active_app_seconds: self.active_app_seconds,
            interaction_seconds: self.interaction_seconds(),
        }
    }

    fn accumulate_active_time(&mut self, wall_time: DateTime<FixedOffset>) {
        if let Some(last) = self.last_event_wall_time {
            let gap = (wall_time - last).num_milliseconds() as f64 / 1000.0;
            if gap >= 0.0 && gap <= self.active_gap_threshold_secs {
                self.active_input_seconds += gap;
                self.delta_active_input_seconds += gap;
            }
        }
        self.last_event_wall_time = Some(wall_time);
    }

    pub fn reset(&mut self, day: String) {
        self.pending_days.clear();
        self.reset_current_day(day);
    }

    fn reset_current_day(&mut self, day: String) {
        self.day = day;
        self.key_count = 0;
        self.click_count = 0;
        self.scroll_count = 0;
        self.move_distance = 0.0;
        self.key_duration_ms = 0;
        self.active_input_seconds = 0.0;
        self.active_app_seconds = 0.0;
        self.key_down_timestamps.clear();
        self.last_event_wall_time = None;
        self.active_minutes.clear();
        self.delta_key_count = 0;
        self.delta_click_count = 0;
        self.delta_scroll_count = 0;
        self.delta_move_distance = 0.0;
        self.delta_key_duration_ms = 0;
        self.delta_active_input_seconds = 0.0;
        self.delta_active_app_seconds = 0.0;
    }

    fn rotate_if_needed(&mut self, date: DateTime<FixedOffset>) {
        let current_day = day_string(date);
        if current_day != self.day {
            let pending = self.drain_current_delta();
            self.pending_days.push_back(pending);
            self.reset_current_day(current_day);
        }
    }
}

pub fn minute_index(date: DateTime<FixedOffset>) -> i32 {
    let local = date.with_timezone(&Local);
    (local.hour() * 60 + local.minute()) as i32
}
