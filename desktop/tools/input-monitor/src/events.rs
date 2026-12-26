//! Typed local UI event bus and independent subscribe API for Input Monitor.
//!
//! When a break reminder requires a separate window outside the embedded tool page,
//! the host emits [`InputMonitorEventKind::RestReminderRequested`],
//! [`InputMonitorEventKind::RestCountdownUpdated`], and
//! [`InputMonitorEventKind::RestReminderDismissed`] tagged with [`REST_WINDOW_ID`].
//! Parent CPUI windows subscribe via [`crate::subscribe`] (or
//! [`crate::host::InputMonitorHost::subscribe_events`]) and drive a dedicated
//! `cpui::Window` hosting `crate::ui::rest_overlay::RestReminderWindow`.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use chrono::Local;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::watch;

/// Stable logical window identifier for the dedicated break reminder CPUI window.
pub const REST_WINDOW_ID: &str = "input-monitor.rest-overlay";

/// Default bounded ring capacity retained for independent event subscribers.
pub const DEFAULT_EVENT_HISTORY: usize = 128;

/// Completion sound metadata carried on [`InputMonitorEventKind::RestReminderDismissed`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompletionSoundInfo {
    pub enabled: bool,
    pub name: String,
    pub volume: f64,
    /// `true` when the backend already played the sound so the parent window does not double-play it.
    pub already_played: bool,
}

/// Reason a break reminder overlay was dismissed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RestDismissReason {
    Skipped,
    Completed,
    Paused,
    Cancelled,
    CaptureDisabled,
}

/// Typed local UI and state change events emitted by Input Monitor.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum InputMonitorEventKind {
    /// Mirrors legacy `"stats.changed"` notification to trigger refreshes when visible.
    StatsChanged { reason: String },
    /// Requests the parent CPUI window to open or focus the break reminder window.
    RestReminderRequested {
        window_id: String,
        total_seconds: i64,
        remaining_seconds: i64,
        title: String,
        subtitle: String,
        skip_label: String,
        manual: bool,
    },
    /// Updates the remaining seconds on an active break reminder window.
    RestCountdownUpdated {
        window_id: String,
        remaining_seconds: i64,
        total_seconds: i64,
    },
    /// Instructs the parent CPUI window to close/hide the break reminder window.
    RestReminderDismissed {
        window_id: String,
        reason: RestDismissReason,
        completion_sound: Option<CompletionSoundInfo>,
    },
    /// Fired when reminder pause state changes.
    RemindersPausedChanged { paused: bool },
    /// Fired whenever opt-in capture is enabled, disabled, started, stopped, or cancelled.
    CaptureStateChanged {
        enabled: bool,
        running: bool,
        reason: String,
    },
    /// Fired after settings or category overrides are updated.
    SettingsChanged,
    /// Fired after all collected local statistics are cleared.
    DataCleared,
    /// Fired when the OS reports resume from suspend.
    SystemResumed { fatigue_reset: bool },
}

/// Sequenced event envelope delivered to subscribers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InputMonitorEvent {
    pub seq: u64,
    pub timestamp: String,
    #[serde(flatten)]
    pub kind: InputMonitorEventKind,
}

impl InputMonitorEvent {
    pub fn to_json(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }
}

struct HubInner {
    seq: u64,
    closed: bool,
    capacity: usize,
    history: VecDeque<InputMonitorEvent>,
}

/// Thread-safe, race-free event hub supporting multiple independent async subscribers.
///
/// Uses a bounded ring buffer plus a `tokio::sync::watch` signal so idle subscribers
/// block without polling, never miss a wakeup between lock release and await, and
/// return `None` immediately when [`EventHub::close`] is called.
#[derive(Clone)]
pub struct EventHub {
    inner: Arc<Mutex<HubInner>>,
    tx: Arc<watch::Sender<(u64, bool)>>,
}

impl Default for EventHub {
    fn default() -> Self {
        Self::with_capacity(DEFAULT_EVENT_HISTORY)
    }
}

impl EventHub {
    pub fn with_capacity(capacity: usize) -> Self {
        let (tx, _) = watch::channel((0u64, false));
        Self {
            inner: Arc::new(Mutex::new(HubInner {
                seq: 0,
                closed: false,
                capacity: capacity.max(16),
                history: VecDeque::new(),
            })),
            tx: Arc::new(tx),
        }
    }

    pub fn latest_seq(&self) -> u64 {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).seq
    }

    pub fn is_closed(&self) -> bool {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).closed
    }

    pub fn publish(&self, kind: InputMonitorEventKind) -> InputMonitorEvent {
        let (event, closed) = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.seq = guard.seq.saturating_add(1);
            let event = InputMonitorEvent {
                seq: guard.seq,
                timestamp: Local::now().to_rfc3339(),
                kind,
            };
            if guard.history.len() >= guard.capacity {
                guard.history.pop_front();
            }
            guard.history.push_back(event.clone());
            (event, guard.closed)
        };
        if !closed {
            let _ = self.tx.send((event.seq, false));
        }
        event
    }

    pub fn subscribe(&self, after_seq: u64) -> EventSubscription {
        EventSubscription {
            inner: Arc::clone(&self.inner),
            rx: self.tx.subscribe(),
            cursor: after_seq,
        }
    }

    pub fn close(&self) {
        let seq = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.closed = true;
            guard.seq
        };
        let _ = self.tx.send((seq, true));
    }

    /// Reopens event delivery after a restart when the host itself remains alive.
    pub fn reopen(&self) {
        let seq = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.closed = false;
            guard.seq
        };
        let _ = self.tx.send((seq, false));
    }
}

/// Independent subscriber handle returned by [`crate::subscribe`] or
/// `InputMonitorHost::subscribe_events`.
pub struct EventSubscription {
    inner: Arc<Mutex<HubInner>>,
    rx: watch::Receiver<(u64, bool)>,
    cursor: u64,
}

impl EventSubscription {
    /// Returns the sequence number of the last event delivered to this subscriber.
    pub fn last_seq(&self) -> u64 {
        self.cursor
    }

    /// Returns `true` if the underlying hub has been closed.
    pub fn is_closed(&self) -> bool {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).closed
    }

    /// Attempts to read the next unseen event without waiting.
    pub fn try_recv(&mut self) -> Option<InputMonitorEvent> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let event = guard
            .history
            .iter()
            .find(|ev| ev.seq > self.cursor)
            .cloned();
        if let Some(ref ev) = event {
            self.cursor = ev.seq;
        }
        event
    }

    /// Waits without polling for the next unseen event.
    ///
    /// Returns `None` once the hub is closed and no buffered unseen events remain.
    pub async fn recv(&mut self) -> Option<InputMonitorEvent> {
        loop {
            // Mark the current watch value seen before inspecting the ring buffer so
            // any publish or close that occurs after unlocking wakes `changed().await`.
            let _ = self.rx.borrow_and_update();
            let (next_event, closed) = {
                let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                let event = guard
                    .history
                    .iter()
                    .find(|ev| ev.seq > self.cursor)
                    .cloned();
                (event, guard.closed)
            };
            if let Some(event) = next_event {
                self.cursor = event.seq;
                return Some(event);
            }
            if closed {
                return None;
            }
            if self.rx.changed().await.is_err() {
                return None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn event_envelopes_serialize_and_round_trip_in_camel_case() {
        let ts = "2026-12-26T13:20:00+08:00";
        let cases = vec![
            (
                InputMonitorEvent {
                    seq: 1,
                    timestamp: ts.to_string(),
                    kind: InputMonitorEventKind::StatsChanged {
                        reason: "manual".to_string(),
                    },
                },
                json!({
                    "seq": 1,
                    "timestamp": ts,
                    "type": "statsChanged",
                    "reason": "manual",
                }),
            ),
            (
                InputMonitorEvent {
                    seq: 2,
                    timestamp: ts.to_string(),
                    kind: InputMonitorEventKind::RestReminderRequested {
                        window_id: REST_WINDOW_ID.to_string(),
                        total_seconds: 300,
                        remaining_seconds: 240,
                        title: "该休息了".to_string(),
                        subtitle: "起身活动一下，看看远处".to_string(),
                        skip_label: "跳过本次（Esc）".to_string(),
                        manual: true,
                    },
                },
                json!({
                    "seq": 2,
                    "timestamp": ts,
                    "type": "restReminderRequested",
                    "windowId": REST_WINDOW_ID,
                    "totalSeconds": 300,
                    "remainingSeconds": 240,
                    "title": "该休息了",
                    "subtitle": "起身活动一下，看看远处",
                    "skipLabel": "跳过本次（Esc）",
                    "manual": true,
                }),
            ),
            (
                InputMonitorEvent {
                    seq: 3,
                    timestamp: ts.to_string(),
                    kind: InputMonitorEventKind::RestCountdownUpdated {
                        window_id: REST_WINDOW_ID.to_string(),
                        remaining_seconds: 180,
                        total_seconds: 300,
                    },
                },
                json!({
                    "seq": 3,
                    "timestamp": ts,
                    "type": "restCountdownUpdated",
                    "windowId": REST_WINDOW_ID,
                    "remainingSeconds": 180,
                    "totalSeconds": 300,
                }),
            ),
            (
                InputMonitorEvent {
                    seq: 4,
                    timestamp: ts.to_string(),
                    kind: InputMonitorEventKind::RestReminderDismissed {
                        window_id: REST_WINDOW_ID.to_string(),
                        reason: RestDismissReason::Completed,
                        completion_sound: Some(CompletionSoundInfo {
                            enabled: true,
                            name: "Asterisk".to_string(),
                            volume: 0.75,
                            already_played: false,
                        }),
                    },
                },
                json!({
                    "seq": 4,
                    "timestamp": ts,
                    "type": "restReminderDismissed",
                    "windowId": REST_WINDOW_ID,
                    "reason": "completed",
                    "completionSound": {
                        "enabled": true,
                        "name": "Asterisk",
                        "volume": 0.75,
                        "alreadyPlayed": false,
                    },
                }),
            ),
            (
                InputMonitorEvent {
                    seq: 5,
                    timestamp: ts.to_string(),
                    kind: InputMonitorEventKind::RestReminderDismissed {
                        window_id: REST_WINDOW_ID.to_string(),
                        reason: RestDismissReason::CaptureDisabled,
                        completion_sound: None,
                    },
                },
                json!({
                    "seq": 5,
                    "timestamp": ts,
                    "type": "restReminderDismissed",
                    "windowId": REST_WINDOW_ID,
                    "reason": "captureDisabled",
                    "completionSound": null,
                }),
            ),
            (
                InputMonitorEvent {
                    seq: 6,
                    timestamp: ts.to_string(),
                    kind: InputMonitorEventKind::RemindersPausedChanged { paused: true },
                },
                json!({
                    "seq": 6,
                    "timestamp": ts,
                    "type": "remindersPausedChanged",
                    "paused": true,
                }),
            ),
            (
                InputMonitorEvent {
                    seq: 7,
                    timestamp: ts.to_string(),
                    kind: InputMonitorEventKind::CaptureStateChanged {
                        enabled: true,
                        running: false,
                        reason: "input-monitor.capture".to_string(),
                    },
                },
                json!({
                    "seq": 7,
                    "timestamp": ts,
                    "type": "captureStateChanged",
                    "enabled": true,
                    "running": false,
                    "reason": "input-monitor.capture",
                }),
            ),
            (
                InputMonitorEvent {
                    seq: 8,
                    timestamp: ts.to_string(),
                    kind: InputMonitorEventKind::SettingsChanged,
                },
                json!({
                    "seq": 8,
                    "timestamp": ts,
                    "type": "settingsChanged",
                }),
            ),
            (
                InputMonitorEvent {
                    seq: 9,
                    timestamp: ts.to_string(),
                    kind: InputMonitorEventKind::DataCleared,
                },
                json!({
                    "seq": 9,
                    "timestamp": ts,
                    "type": "dataCleared",
                }),
            ),
            (
                InputMonitorEvent {
                    seq: 10,
                    timestamp: ts.to_string(),
                    kind: InputMonitorEventKind::SystemResumed {
                        fatigue_reset: true,
                    },
                },
                json!({
                    "seq": 10,
                    "timestamp": ts,
                    "type": "systemResumed",
                    "fatigueReset": true,
                }),
            ),
        ];

        for (event, expected) in cases {
            let actual = event.to_json();
            assert_eq!(actual, expected, "seq={}", event.seq);
            let decoded: InputMonitorEvent =
                serde_json::from_value(actual).expect("event JSON must round-trip");
            assert_eq!(decoded, event, "seq={}", event.seq);
        }
    }
}
