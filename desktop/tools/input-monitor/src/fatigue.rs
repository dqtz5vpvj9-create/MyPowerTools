//! Input-driven fatigue timer and reminder state machine matching FatigueEngine.cs.

use chrono::{DateTime, FixedOffset};

use crate::models::{FatigueActivitySource, FatigueSnapshot};
use crate::settings::MonitorSettings;

pub const IDLE_GAP_SECONDS: f64 = 60.0;
pub const DEFAULT_THRESHOLD: f64 = 100.0;

#[derive(Debug, Clone)]
pub struct FatigueEngine {
    last_activity: Option<DateTime<FixedOffset>>,
    last_tick: DateTime<FixedOffset>,
    pending_idle_points: f64,
    threshold_latched: bool,
    awaiting_input: bool,
    input_since_tick: bool,
    pub value: f64,
    pub threshold: f64,
    pub is_resting: bool,
    pub is_paused: bool,
    pub sanitized_persisted_value: bool,
}

impl FatigueEngine {
    pub fn new(settings: &mut MonitorSettings, now: DateTime<FixedOffset>) -> Self {
        let last_activity = settings.fatigue_last_activity;
        let mut value = settings.fatigue_value.max(0.0);
        let is_paused = settings.fatigue_is_paused;
        let mut sanitized = false;
        let mut kept_activity = last_activity;

        let stale = match last_activity {
            None => true,
            Some(last) => {
                last > now
                    || elapsed_seconds(now, last) >= settings.rest_duration_seconds as f64
                    || !value.is_finite()
                    || value > DEFAULT_THRESHOLD + 1.0
            }
        };

        if stale {
            value = 0.0;
            kept_activity = None;
            sanitized = true;
        } else {
            value = (value - settings.fatigue_pending_idle_points.max(0.0)).max(0.0);
        }

        let engine = Self {
            last_activity: kept_activity,
            last_tick: now,
            pending_idle_points: 0.0,
            threshold_latched: false,
            awaiting_input: false,
            input_since_tick: false,
            value,
            threshold: DEFAULT_THRESHOLD,
            is_resting: false,
            is_paused,
            sanitized_persisted_value: sanitized,
        };
        engine.persist(settings);
        engine
    }

    pub fn percentage(&self) -> i32 {
        to_percentage(self.value, self.threshold)
    }

    pub fn snapshot(&self) -> FatigueSnapshot {
        FatigueSnapshot {
            value: self.value,
            threshold: self.threshold,
            is_resting: self.is_resting,
            is_paused: self.is_paused,
            percentage: self.percentage(),
        }
    }

    pub fn notify_activity(
        &mut self,
        source: FatigueActivitySource,
        settings: &mut MonitorSettings,
        now: DateTime<FixedOffset>,
    ) -> bool {
        let counts = matches!(
            (source, settings.fatigue_from_keyboard, settings.fatigue_from_mouse),
            (FatigueActivitySource::Keyboard, true, _) | (FatigueActivitySource::Mouse, _, true)
        );
        if !counts {
            return false;
        }
        self.advance(settings, now, false);
        self.last_activity = Some(now);
        self.awaiting_input = false;
        self.pending_idle_points = 0.0;
        self.input_since_tick = true;
        self.persist(settings);
        true
    }

    pub fn has_pending_timer(&self) -> bool {
        self.is_resting
            || (!self.is_paused && !self.awaiting_input && self.last_activity.is_some())
    }

    /// Resets accumulated fatigue after OS wake when `remind_after_resume` is enabled.
    pub fn on_system_resume(
        &mut self,
        settings: &mut MonitorSettings,
        now: DateTime<FixedOffset>,
    ) -> bool {
        if !settings.remind_after_resume || self.is_resting {
            return false;
        }
        let had_state = self.value > 0.0 || self.last_activity.is_some();
        self.reset();
        self.awaiting_input = false;
        self.last_tick = now;
        self.persist(settings);
        had_state
    }

    /// Advances the timer by one tick. Returns `true` when the reminder should fire.
    pub fn tick(
        &mut self,
        settings: &mut MonitorSettings,
        now: DateTime<FixedOffset>,
        screen_locked: bool,
    ) -> bool {
        self.tick_with_change(settings, now, screen_locked).0
    }

    /// Advances the timer by one tick and returns `(should_remind, state_changed)`.
    pub fn tick_with_change(
        &mut self,
        settings: &mut MonitorSettings,
        now: DateTime<FixedOffset>,
        screen_locked: bool,
    ) -> (bool, bool) {
        let before_val = self.value;
        let before_activity = self.last_activity;
        let before_resting = self.is_resting;
        let before_pending = self.pending_idle_points;

        let received_input = std::mem::take(&mut self.input_since_tick);
        self.advance(settings, now, screen_locked);
        let should_remind = received_input
            && !screen_locked
            && !self.awaiting_input
            && !self.is_paused
            && !self.is_resting
            && self
                .last_activity
                .is_some_and(|last| elapsed_seconds(now, last) < IDLE_GAP_SECONDS)
            && self.value >= self.threshold - 0.000_000_1
            && !self.threshold_latched;

        if should_remind {
            self.threshold_latched = true;
            self.is_resting = true;
        }
        self.persist(settings);
        let changed = should_remind
            || self.is_resting != before_resting
            || self.last_activity != before_activity
            || (self.value - before_val).abs() > 1e-6
            || (self.pending_idle_points - before_pending).abs() > 1e-6;
        (should_remind, changed)
    }

    fn advance(
        &mut self,
        settings: &MonitorSettings,
        now: DateTime<FixedOffset>,
        screen_locked: bool,
    ) {
        let elapsed = elapsed_seconds(now, self.last_tick).max(0.0);
        self.last_tick = now;
        let Some(last) = self.last_activity else {
            return;
        };
        if self.is_resting {
            return;
        }
        let idle = elapsed_seconds(now, last).max(0.0);
        if idle >= settings.rest_duration_seconds as f64 {
            self.reset();
            return;
        }
        if screen_locked || idle >= IDLE_GAP_SECONDS || elapsed > 5.0 {
            self.awaiting_input = true;
            self.value = (self.value - self.pending_idle_points).max(0.0);
            self.pending_idle_points = 0.0;
            return;
        }
        if self.is_paused || self.awaiting_input {
            return;
        }
        let divisor = (settings.remind_interval_minutes * 60.0).max(1.0);
        let points = elapsed * 100.0 / divisor;
        let added = points.min((self.threshold - self.value).max(0.0));
        self.value += added;
        self.pending_idle_points += added;
    }

    pub fn manual_rest(&mut self) -> bool {
        if self.is_resting {
            return false;
        }
        self.is_resting = true;
        self.threshold_latched = true;
        true
    }

    pub fn begin_resting(&mut self) {
        self.is_resting = true;
        self.threshold_latched = true;
    }

    pub fn skip(&mut self, settings: &mut MonitorSettings, now: DateTime<FixedOffset>) {
        self.rest_done(settings, now);
    }

    pub fn rest_done(&mut self, settings: &mut MonitorSettings, now: DateTime<FixedOffset>) {
        self.reset();
        self.is_resting = false;
        self.last_tick = now;
        self.persist(settings);
    }

    pub fn set_paused(
        &mut self,
        paused: bool,
        settings: &mut MonitorSettings,
        now: DateTime<FixedOffset>,
    ) -> bool {
        if self.is_paused == paused && !(paused && self.is_resting) {
            return false;
        }
        self.is_paused = paused;
        self.reset();
        if paused {
            self.is_resting = false;
        }
        self.last_tick = now;
        self.persist(settings);
        true
    }

    fn reset(&mut self) {
        self.value = 0.0;
        self.threshold = DEFAULT_THRESHOLD;
        self.last_activity = None;
        self.pending_idle_points = 0.0;
        self.threshold_latched = false;
        self.input_since_tick = false;
    }

    fn persist(&self, settings: &mut MonitorSettings) {
        settings.fatigue_value = self.value;
        settings.fatigue_threshold = self.threshold;
        settings.fatigue_is_paused = self.is_paused;
        settings.fatigue_last_activity = self.last_activity;
        settings.fatigue_pending_idle_points = self.pending_idle_points;
    }
}

pub fn to_percentage(value: f64, threshold: f64) -> i32 {
    let denom = if threshold <= 0.0 {
        DEFAULT_THRESHOLD
    } else {
        threshold
    };
    ((value / denom) * 100.0).clamp(0.0, 100.0).round() as i32
}

fn elapsed_seconds(later: DateTime<FixedOffset>, earlier: DateTime<FixedOffset>) -> f64 {
    (later - earlier).num_milliseconds() as f64 / 1000.0
}
