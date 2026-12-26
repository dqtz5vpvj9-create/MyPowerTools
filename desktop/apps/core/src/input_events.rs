//! Event-driven bridge forwarding Windows Input Monitor rest overlay lifecycle events
//! from `mpt-input-monitor` into `mpt-core`'s bounded `HostEvent` journal and shell launcher.
//!
//! # Parent integration contract (`mpt-core`)
//! 1. Add `mpt-input-monitor = { path = "../../tools/input-monitor" }` under
//!    `[target.'cfg(windows)'.dependencies]` in `desktop/apps/core/Cargo.toml`
//!    (default feature `backend` suffices; no `ui` feature needed in `mpt-core`).
//! 2. Declare `#[cfg(windows)] mod input_events;` in `desktop/apps/core/src/lib.rs`.
//! 3. Spawn `let input_bridge = tokio::spawn(crate::input_events::forward(self.clone()));`
//!    inside `Core::serve` after the gRPC endpoints are bound and before awaiting shutdown;
//!    await it after `token.cancel()` so any active overlay receives a final dismissal event.
//!
//! # CPUI shell contract (`desktop.rest.*` on `SubscribeHostEvents`)
//! - Shared host root: `core.data_root().join("state/tools/input-monitor")` (identical to
//!   `mpt_tools::execute` and `mpt_tools::run`).
//! - Journal `source_id`: `"input-monitor"`.
//! - Activation on real start: calls `core.activate("tool", "input-monitor", "rest")` right after
//!   publishing `desktop.rest.requested` so the spawned shell can replay the event from the
//!   journal. The shell should host `mpt_input_monitor::ui::rest_overlay::RestReminderWindow`
//!   in a dedicated `cpui::Window::named("input-monitor.rest-overlay")` configured with
//!   `rest_window_options()` rather than replacing the main workbench window.
//! - Emitted topics (strict allow-list; no raw keystrokes, modifiers, coordinates, window
//!   titles, app names, or non-rest module events are forwarded):
//!   - `desktop.rest.requested`:
//!     `{ windowId, seq?, totalSeconds, remainingSeconds, title, subtitle, skipLabel, manual }`
//!     (`seq` is omitted only when recovering an already-active rest after ring eviction).
//!   - `desktop.rest.countdown`:
//!     `{ windowId, seq, remainingSeconds, totalSeconds }` (only while active, `1..=totalSeconds`,
//!     deduplicated on unchanged `(remainingSeconds, totalSeconds)`).
//!   - `desktop.rest.dismissed`:
//!     `{ windowId, seq?, reason, closeScope: "overlay", completionSound? }`
//!     where `reason` is one of `"skipped" | "completed" | "paused" | "cancelled" | "captureDisabled"`.
//!     `completionSound` (when present) is `{ enabled, name, volume, alreadyPlayed }`.
//! - Dismissal contract: the shell MUST close **only** the overlay window identified by
//!   `windowId` (`"input-monitor.rest-overlay"`) when `closeScope == "overlay"`. This bridge
//!   never emits `desktop.close`.
//! - Sound contract: play the completion sound in the shell only when `reason == "completed"`,
//!   `completionSound.enabled == true`, `completionSound.volume > 0.0`, and
//!   `completionSound.alreadyPlayed == false`.
//! - User actions from the overlay invoke the existing commands:
//!   - `RestReminderAction::Skip` -> `input-monitor.skip`
//!   - `RestReminderAction::PauseReminders` -> `input-monitor.pause` with `{"paused": true}`
//!   - `RestReminderAction::Completed` -> `input-monitor.rest-done`

use crate::Core;
use mpt_input_monitor::models::{LiveSnapshot, MODULE_ID};
use mpt_input_monitor::{
    CompletionSoundInfo, EventSubscription, InputMonitorEvent, InputMonitorEventKind,
    REST_WINDOW_ID, RestDismissReason,
};
use serde_json::{Map, Value, json};

const INPUT_MONITOR_STATE_REL_PATH: &str = "state/tools/input-monitor";

const TOPIC_REST_REQUESTED: &str = "desktop.rest.requested";
const TOPIC_REST_COUNTDOWN: &str = "desktop.rest.countdown";
const TOPIC_REST_DISMISSED: &str = "desktop.rest.dismissed";
const CLOSE_SCOPE_OVERLAY: &str = "overlay";

const ACTIVATE_SURFACE: &str = "tool";
const ACTIVATE_TOOL: &str = "input-monitor";
const ACTIVATE_ROUTE: &str = "rest";

const MAX_TEXT_CHARS: usize = 128;
const MAX_SOUND_NAME_CHARS: usize = 64;

const DEFAULT_REST_TITLE: &str = "该休息了";
const DEFAULT_REST_SUBTITLE: &str = "起身活动一下，看看远处";
const DEFAULT_REST_SKIP_LABEL: &str = "跳过本次（Esc）";

#[derive(Debug, Default)]
struct RestBridgeState {
    active: bool,
    last_countdown: Option<(i64, i64)>,
}

#[derive(Debug, Clone, PartialEq)]
enum BridgeAction {
    PublishOnly {
        topic: &'static str,
        payload: Value,
    },
    ActivateAndPublish {
        topic: &'static str,
        payload: Value,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PendingRest {
    seq: u64,
    total_seconds: i64,
    remaining_seconds: i64,
    title: String,
    subtitle: String,
    skip_label: String,
    manual: bool,
}

impl RestBridgeState {
    fn apply_event(&mut self, event: &InputMonitorEvent) -> Option<BridgeAction> {
        match &event.kind {
            InputMonitorEventKind::RestReminderRequested {
                window_id,
                total_seconds,
                remaining_seconds,
                title,
                subtitle,
                skip_label,
                manual,
            } => {
                if !is_rest_window(window_id) || *total_seconds <= 0 || *remaining_seconds <= 0 {
                    return None;
                }
                let total = (*total_seconds).max(1);
                let remaining = (*remaining_seconds).min(total);
                if self.active {
                    // Overlay is already active; sync countdown without spawning another window.
                    if self.last_countdown == Some((remaining, total)) {
                        return None;
                    }
                    self.last_countdown = Some((remaining, total));
                    return Some(BridgeAction::PublishOnly {
                        topic: TOPIC_REST_COUNTDOWN,
                        payload: countdown_payload(event.seq, remaining, total),
                    });
                }
                self.active = true;
                self.last_countdown = Some((remaining, total));
                let title = sanitize_text(title, DEFAULT_REST_TITLE, MAX_TEXT_CHARS);
                let subtitle = sanitize_text(subtitle, DEFAULT_REST_SUBTITLE, MAX_TEXT_CHARS);
                let skip_label = sanitize_text(skip_label, DEFAULT_REST_SKIP_LABEL, MAX_TEXT_CHARS);
                Some(BridgeAction::ActivateAndPublish {
                    topic: TOPIC_REST_REQUESTED,
                    payload: requested_payload(
                        Some(event.seq),
                        total,
                        remaining,
                        &title,
                        &subtitle,
                        &skip_label,
                        *manual,
                    ),
                })
            }
            InputMonitorEventKind::RestCountdownUpdated {
                window_id,
                remaining_seconds,
                total_seconds,
            } => {
                if !self.active
                    || !is_rest_window(window_id)
                    || *total_seconds <= 0
                    || *remaining_seconds <= 0
                {
                    return None;
                }
                let total = (*total_seconds).max(1);
                let remaining = (*remaining_seconds).min(total);
                if self.last_countdown == Some((remaining, total)) {
                    return None;
                }
                self.last_countdown = Some((remaining, total));
                Some(BridgeAction::PublishOnly {
                    topic: TOPIC_REST_COUNTDOWN,
                    payload: countdown_payload(event.seq, remaining, total),
                })
            }
            InputMonitorEventKind::RestReminderDismissed {
                window_id,
                reason,
                completion_sound,
            } => {
                if !self.active || !is_rest_window(window_id) {
                    return None;
                }
                self.active = false;
                self.last_countdown = None;
                Some(BridgeAction::PublishOnly {
                    topic: TOPIC_REST_DISMISSED,
                    payload: dismissed_payload(Some(event.seq), *reason, completion_sound.as_ref()),
                })
            }
            InputMonitorEventKind::StatsChanged { .. }
            | InputMonitorEventKind::RemindersPausedChanged { .. }
            | InputMonitorEventKind::CaptureStateChanged { .. }
            | InputMonitorEventKind::SettingsChanged
            | InputMonitorEventKind::DataCleared
            | InputMonitorEventKind::SystemResumed { .. } => None,
        }
    }

    fn dismiss_on_shutdown(&mut self) -> Option<BridgeAction> {
        if !self.active {
            return None;
        }
        self.active = false;
        self.last_countdown = None;
        Some(BridgeAction::PublishOnly {
            topic: TOPIC_REST_DISMISSED,
            payload: dismissed_payload(None, RestDismissReason::Cancelled, None),
        })
    }
}

/// Event-driven forwarder translating `mpt-input-monitor` rest overlay lifecycle events
/// into narrowly scoped `desktop.rest.*` journal events and overlay activations until
/// `core.cancellation()` fires or the event hub closes.
pub(crate) async fn forward(core: Core) {
    let shutdown = core.cancellation();
    if shutdown.is_cancelled() {
        return;
    }

    let root = core.data_root().join(INPUT_MONITOR_STATE_REL_PATH);
    let opened = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
        let host = mpt_input_monitor::host::get_or_open_host(&root)?;
        let mut sub = host.subscribe_events(0);
        let snapshot = host.snapshot();
        let mut state = RestBridgeState::default();
        let initial = drain_initial_active(&mut sub, &snapshot, &mut state);
        Ok((sub, state, initial))
    })
    .await;

    let (mut sub, mut state, initial) = match opened {
        Ok(Ok(parts)) => parts,
        Ok(Err(err)) => {
            core.logs
                .log(MODULE_ID, "error", &format!("订阅休息提醒事件失败：{err}"));
            return;
        }
        Err(err) => {
            core.logs
                .log(MODULE_ID, "error", &format!("休息提醒事件订阅任务中止：{err}"));
            return;
        }
    };

    if shutdown.is_cancelled() {
        return;
    }

    if let Some(action) = initial {
        dispatch_action(&core, action);
    }

    loop {
        let maybe_event = tokio::select! {
            biased;
            _ = shutdown.cancelled() => {
                if let Some(action) = state.dismiss_on_shutdown() {
                    dispatch_action(&core, action);
                }
                break;
            }
            ev = sub.recv() => ev,
        };

        let Some(event) = maybe_event else {
            if let Some(action) = state.dismiss_on_shutdown() {
                dispatch_action(&core, action);
            }
            break;
        };

        if let Some(action) = state.apply_event(&event) {
            dispatch_action(&core, action);
        }
    }
}

fn dispatch_action(core: &Core, action: BridgeAction) {
    match action {
        BridgeAction::PublishOnly { topic, payload } => {
            core.events.publish(MODULE_ID, topic, payload);
        }
        BridgeAction::ActivateAndPublish { topic, payload } => {
            // Publish before launching so the newly opened shell can replay the start payload.
            core.events.publish(MODULE_ID, topic, payload);
            if let Err(err) = core.activate(ACTIVATE_SURFACE, ACTIVATE_TOOL, ACTIVATE_ROUTE) {
                core.logs
                    .log(MODULE_ID, "error", &format!("打开休息提醒窗口失败：{err}"));
            }
        }
    }
}

/// Folds already-buffered events without activating stale or dismissed breaks.
/// Only recovers a rest overlay that is still active according to `snapshot`.
fn drain_initial_active(
    sub: &mut EventSubscription,
    snapshot: &LiveSnapshot,
    state: &mut RestBridgeState,
) -> Option<BridgeAction> {
    let mut first_seq: Option<u64> = None;
    let mut pending: Option<PendingRest> = None;
    let mut saw_dismiss = false;

    while let Some(event) = sub.try_recv() {
        if first_seq.is_none() {
            first_seq = Some(event.seq);
        }
        match event.kind {
            InputMonitorEventKind::RestReminderRequested {
                window_id,
                total_seconds,
                remaining_seconds,
                title,
                subtitle,
                skip_label,
                manual,
            } if is_rest_window(&window_id) && total_seconds > 0 && remaining_seconds > 0 => {
                let total = total_seconds.max(1);
                let remaining = remaining_seconds.min(total);
                pending = Some(PendingRest {
                    seq: event.seq,
                    total_seconds: total,
                    remaining_seconds: remaining,
                    title: sanitize_text(&title, DEFAULT_REST_TITLE, MAX_TEXT_CHARS),
                    subtitle: sanitize_text(&subtitle, DEFAULT_REST_SUBTITLE, MAX_TEXT_CHARS),
                    skip_label: sanitize_text(
                        &skip_label,
                        DEFAULT_REST_SKIP_LABEL,
                        MAX_TEXT_CHARS,
                    ),
                    manual,
                });
                saw_dismiss = false;
            }
            InputMonitorEventKind::RestCountdownUpdated {
                window_id,
                remaining_seconds,
                total_seconds,
            } if is_rest_window(&window_id) && total_seconds > 0 && remaining_seconds > 0 => {
                if let Some(req) = pending.as_mut() {
                    let total = total_seconds.max(1);
                    req.total_seconds = total;
                    req.remaining_seconds = remaining_seconds.min(total);
                    req.seq = event.seq;
                }
            }
            InputMonitorEventKind::RestReminderDismissed { window_id, .. }
                if is_rest_window(&window_id) =>
            {
                pending = None;
                saw_dismiss = true;
            }
            _ => {}
        }
    }

    if !snapshot.fatigue.is_resting || snapshot.rest_remaining_seconds <= 0 {
        return None;
    }

    if let Some(req) = pending {
        let total = req.total_seconds.max(1);
        let remaining = req
            .remaining_seconds
            .min(snapshot.rest_remaining_seconds)
            .clamp(1, total);
        state.active = true;
        state.last_countdown = Some((remaining, total));
        return Some(BridgeAction::ActivateAndPublish {
            topic: TOPIC_REST_REQUESTED,
            payload: requested_payload(
                Some(req.seq),
                total,
                remaining,
                &req.title,
                &req.subtitle,
                &req.skip_label,
                req.manual,
            ),
        });
    }

    // Ring capacity was exceeded before this forwarder attached; recover only if no dismiss
    // event appeared in the retained tail (otherwise a fresh start may be racing in `sub.recv`).
    let evicted = first_seq.is_some_and(|seq| seq > 1);
    if evicted && !saw_dismiss {
        let total = snapshot
            .rest_total_seconds
            .max(snapshot.rest_remaining_seconds)
            .max(1);
        let remaining = snapshot.rest_remaining_seconds.clamp(1, total);
        state.active = true;
        state.last_countdown = Some((remaining, total));
        return Some(BridgeAction::ActivateAndPublish {
            topic: TOPIC_REST_REQUESTED,
            payload: requested_payload(
                None,
                total,
                remaining,
                DEFAULT_REST_TITLE,
                DEFAULT_REST_SUBTITLE,
                DEFAULT_REST_SKIP_LABEL,
                false,
            ),
        });
    }

    None
}

fn is_rest_window(window_id: &str) -> bool {
    window_id == REST_WINDOW_ID
}

fn requested_payload(
    seq: Option<u64>,
    total_seconds: i64,
    remaining_seconds: i64,
    title: &str,
    subtitle: &str,
    skip_label: &str,
    manual: bool,
) -> Value {
    let mut map = Map::new();
    map.insert("windowId".to_owned(), json!(REST_WINDOW_ID));
    if let Some(seq) = seq {
        map.insert("seq".to_owned(), json!(seq));
    }
    map.insert("totalSeconds".to_owned(), json!(total_seconds));
    map.insert("remainingSeconds".to_owned(), json!(remaining_seconds));
    map.insert("title".to_owned(), json!(title));
    map.insert("subtitle".to_owned(), json!(subtitle));
    map.insert("skipLabel".to_owned(), json!(skip_label));
    map.insert("manual".to_owned(), json!(manual));
    Value::Object(map)
}

fn countdown_payload(seq: u64, remaining_seconds: i64, total_seconds: i64) -> Value {
    json!({
        "windowId": REST_WINDOW_ID,
        "seq": seq,
        "remainingSeconds": remaining_seconds,
        "totalSeconds": total_seconds,
    })
}

fn dismissed_payload(
    seq: Option<u64>,
    reason: RestDismissReason,
    completion_sound: Option<&CompletionSoundInfo>,
) -> Value {
    let mut map = Map::new();
    map.insert("windowId".to_owned(), json!(REST_WINDOW_ID));
    if let Some(seq) = seq {
        map.insert("seq".to_owned(), json!(seq));
    }
    map.insert("reason".to_owned(), json!(dismiss_reason_wire(reason)));
    map.insert("closeScope".to_owned(), json!(CLOSE_SCOPE_OVERLAY));
    if let Some(sound) = completion_sound {
        let volume = if sound.volume.is_finite() {
            sound.volume.clamp(0.0, 1.0)
        } else {
            0.0
        };
        map.insert(
            "completionSound".to_owned(),
            json!({
                "enabled": sound.enabled,
                "name": sanitize_sound_name(&sound.name),
                "volume": volume,
                "alreadyPlayed": sound.already_played,
            }),
        );
    }
    Value::Object(map)
}

fn dismiss_reason_wire(reason: RestDismissReason) -> &'static str {
    match reason {
        RestDismissReason::Skipped => "skipped",
        RestDismissReason::Completed => "completed",
        RestDismissReason::Paused => "paused",
        RestDismissReason::Cancelled => "cancelled",
        RestDismissReason::CaptureDisabled => "captureDisabled",
    }
}

fn sanitize_text(raw: &str, fallback: &str, max_chars: usize) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|c| !c.is_control())
        .take(max_chars)
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        fallback.to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn sanitize_sound_name(raw: &str) -> String {
    raw.chars()
        .filter(|c| !c.is_control() && *c != '/' && *c != '\\')
        .take(MAX_SOUND_NAME_CHARS)
        .collect::<String>()
        .trim()
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Local;
    use futures_util::StreamExt;
    use mpt_input_monitor::events::EventHub;
    use mpt_input_monitor::host::{evict_host, execute, mount_headless_host};
    use mpt_input_monitor::models::{FatigueSnapshot, MetricsSnapshot};
    use mpt_protocol::host::HostEvent;
    use mpt_protocol::struct_to_json;
    use mpt_supervisor::Supervisor;
    use std::path::PathBuf;
    use std::time::Duration;
    use tokio::sync::mpsc;
    use tokio_util::sync::CancellationToken;
    use tonic::Status;

    struct HostGuard {
        root: PathBuf,
    }

    impl Drop for HostGuard {
        fn drop(&mut self) {
            evict_host(&self.root);
        }
    }

    fn make_event(seq: u64, kind: InputMonitorEventKind) -> InputMonitorEvent {
        InputMonitorEvent {
            seq,
            timestamp: "2026-12-26T12:00:00+08:00".to_owned(),
            kind,
        }
    }

    fn synthetic_snapshot(is_resting: bool, remaining: i64, total: i64) -> LiveSnapshot {
        LiveSnapshot {
            metrics: MetricsSnapshot {
                day: "2026-12-26".to_owned(),
                key_count: 0,
                click_count: 0,
                scroll_count: 0,
                move_distance: 0.0,
                key_duration_ms: 0,
                active_input_seconds: 0.0,
                active_app_seconds: 0.0,
                interaction_seconds: 0.0,
            },
            fatigue: FatigueSnapshot {
                value: 0.0,
                threshold: 100.0,
                is_resting,
                is_paused: false,
                percentage: 0,
            },
            front_app_name: None,
            capture_running: false,
            screen_locked: false,
            storage_notice: None,
            rest_remaining_seconds: remaining,
            rest_total_seconds: total,
        }
    }

    fn test_core(
        root: &std::path::Path,
        launched_tx: mpsc::UnboundedSender<(String, String, String)>,
        fail_launch: bool,
    ) -> Core {
        Core::with_supervisor(root.to_path_buf(), |specs| {
            Supervisor::new(specs, |_unit, stop| async move {
                stop.cancelled().await;
                Ok(())
            })
        })
        .expect("build test core")
        .with_launcher(move |surface, tool, route| {
            let _ = launched_tx.send((surface.to_owned(), tool.to_owned(), route.to_owned()));
            if fail_launch {
                anyhow::bail!("simulated shell launch failure");
            }
            Ok(())
        })
    }

    async fn next_host_event(
        stream: &mut (impl futures_util::Stream<Item = Result<HostEvent, Status>> + Unpin),
    ) -> (String, String, Value) {
        let evt = tokio::time::timeout(Duration::from_secs(2), stream.next())
            .await
            .expect("timed out waiting for host event")
            .expect("host event stream ended")
            .expect("host event stream error");
        let payload = evt
            .payload
            .as_ref()
            .map(struct_to_json)
            .unwrap_or(Value::Null);
        (evt.source_id, evt.r#type, payload)
    }

    fn json_num(value: &Value) -> f64 {
        value.as_f64().expect("expected numeric JSON value")
    }

    #[test]
    fn ignores_non_rest_events_wrong_window_and_invalid_durations() {
        let mut state = RestBridgeState::default();
        let ignored = [
            InputMonitorEventKind::StatsChanged {
                reason: "manual".to_owned(),
            },
            InputMonitorEventKind::RemindersPausedChanged { paused: true },
            InputMonitorEventKind::CaptureStateChanged {
                enabled: true,
                running: true,
                reason: "started".to_owned(),
            },
            InputMonitorEventKind::SettingsChanged,
            InputMonitorEventKind::DataCleared,
            InputMonitorEventKind::SystemResumed {
                fatigue_reset: true,
            },
            InputMonitorEventKind::RestReminderRequested {
                window_id: "other.window".to_owned(),
                total_seconds: 300,
                remaining_seconds: 300,
                title: "t".to_owned(),
                subtitle: "s".to_owned(),
                skip_label: "k".to_owned(),
                manual: false,
            },
            InputMonitorEventKind::RestReminderRequested {
                window_id: REST_WINDOW_ID.to_owned(),
                total_seconds: 0,
                remaining_seconds: 10,
                title: "t".to_owned(),
                subtitle: "s".to_owned(),
                skip_label: "k".to_owned(),
                manual: false,
            },
            InputMonitorEventKind::RestReminderRequested {
                window_id: REST_WINDOW_ID.to_owned(),
                total_seconds: 60,
                remaining_seconds: 0,
                title: "t".to_owned(),
                subtitle: "s".to_owned(),
                skip_label: "k".to_owned(),
                manual: false,
            },
            InputMonitorEventKind::RestCountdownUpdated {
                window_id: REST_WINDOW_ID.to_owned(),
                remaining_seconds: 50,
                total_seconds: 60,
            },
            InputMonitorEventKind::RestReminderDismissed {
                window_id: REST_WINDOW_ID.to_owned(),
                reason: RestDismissReason::Skipped,
                completion_sound: None,
            },
        ];

        for (idx, kind) in ignored.into_iter().enumerate() {
            assert!(
                state.apply_event(&make_event(idx as u64 + 1, kind)).is_none(),
                "event index {idx} must be ignored"
            );
        }
        assert!(!state.active);
        assert!(state.dismiss_on_shutdown().is_none());
    }

    #[test]
    fn lifecycle_activates_once_updates_countdown_dedups_and_sanitizes_fields() {
        let mut state = RestBridgeState::default();
        let long_title = "休".repeat(MAX_TEXT_CHARS + 20);
        let start = make_event(
            1,
            InputMonitorEventKind::RestReminderRequested {
                window_id: REST_WINDOW_ID.to_owned(),
                total_seconds: 120,
                remaining_seconds: 200,
                title: format!("{long_title}\n\t"),
                subtitle: "  \r\n  ".to_owned(),
                skip_label: "跳过\u{0007}本次".to_owned(),
                manual: true,
            },
        );

        let Some(BridgeAction::ActivateAndPublish { topic, payload }) = state.apply_event(&start)
        else {
            panic!("expected ActivateAndPublish");
        };
        assert_eq!(topic, TOPIC_REST_REQUESTED);
        assert_eq!(payload["windowId"], REST_WINDOW_ID);
        assert_eq!(payload["seq"], 1);
        assert_eq!(payload["totalSeconds"], 120);
        assert_eq!(payload["remainingSeconds"], 120);
        assert_eq!(
            payload["title"].as_str().unwrap().chars().count(),
            MAX_TEXT_CHARS
        );
        assert_eq!(payload["subtitle"], DEFAULT_REST_SUBTITLE);
        assert_eq!(payload["skipLabel"], "跳过本次");
        assert_eq!(payload["manual"], true);

        // Duplicate start while active never re-activates; identical countdown is suppressed.
        assert!(state.apply_event(&start).is_none());
        let dup_start_new_rem = make_event(
            2,
            InputMonitorEventKind::RestReminderRequested {
                window_id: REST_WINDOW_ID.to_owned(),
                total_seconds: 120,
                remaining_seconds: 119,
                title: "x".to_owned(),
                subtitle: "y".to_owned(),
                skip_label: "z".to_owned(),
                manual: false,
            },
        );
        let Some(BridgeAction::PublishOnly { topic, payload }) =
            state.apply_event(&dup_start_new_rem)
        else {
            panic!("duplicate active start should only emit countdown");
        };
        assert_eq!(topic, TOPIC_REST_COUNTDOWN);
        assert_eq!(payload["remainingSeconds"], 119);

        // Countdown ignores wrong window and non-positive values, and deduplicates repeats.
        assert!(
            state
                .apply_event(&make_event(
                    3,
                    InputMonitorEventKind::RestCountdownUpdated {
                        window_id: "other".to_owned(),
                        remaining_seconds: 110,
                        total_seconds: 120,
                    },
                ))
                .is_none()
        );
        assert!(
            state
                .apply_event(&make_event(
                    4,
                    InputMonitorEventKind::RestCountdownUpdated {
                        window_id: REST_WINDOW_ID.to_owned(),
                        remaining_seconds: 0,
                        total_seconds: 120,
                    },
                ))
                .is_none()
        );
        assert!(
            state
                .apply_event(&make_event(
                    5,
                    InputMonitorEventKind::RestCountdownUpdated {
                        window_id: REST_WINDOW_ID.to_owned(),
                        remaining_seconds: 119,
                        total_seconds: 120,
                    },
                ))
                .is_none()
        );
        let Some(BridgeAction::PublishOnly { topic, payload }) = state.apply_event(&make_event(
            6,
            InputMonitorEventKind::RestCountdownUpdated {
                window_id: REST_WINDOW_ID.to_owned(),
                remaining_seconds: 90,
                total_seconds: 120,
            },
        )) else {
            panic!("expected countdown publish");
        };
        assert_eq!(topic, TOPIC_REST_COUNTDOWN);
        assert_eq!(payload["seq"], 6);
        assert_eq!(payload["remainingSeconds"], 90);

        // Dismiss the initial rest first so every iteration below starts from inactive state.
        let Some(BridgeAction::PublishOnly { topic, payload }) = state.apply_event(&make_event(
            7,
            InputMonitorEventKind::RestReminderDismissed {
                window_id: REST_WINDOW_ID.to_owned(),
                reason: RestDismissReason::Skipped,
                completion_sound: None,
            },
        )) else {
            panic!("expected initial dismiss publish");
        };
        assert_eq!(topic, TOPIC_REST_DISMISSED);
        assert_eq!(payload["reason"], "skipped");
        assert_eq!(payload["closeScope"], CLOSE_SCOPE_OVERLAY);
        assert!(payload.get("completionSound").is_none());

        // All five dismiss reasons map cleanly, sound metadata is sanitized, and each dismissal
        // allows a fresh RestReminderRequested to activate again.
        for (idx, (reason, expected_wire, volume, expected_volume)) in [
            (RestDismissReason::Skipped, "skipped", 0.5, 0.5),
            (RestDismissReason::Completed, "completed", f64::NAN, 0.0),
            (RestDismissReason::Paused, "paused", 1.8, 1.0),
            (RestDismissReason::Cancelled, "cancelled", -0.5, 0.0),
            (
                RestDismissReason::CaptureDisabled,
                "captureDisabled",
                0.25,
                0.25,
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let base = 10 + (idx as u64) * 2;
            let Some(BridgeAction::ActivateAndPublish { topic, .. }) =
                state.apply_event(&make_event(
                    base,
                    InputMonitorEventKind::RestReminderRequested {
                        window_id: REST_WINDOW_ID.to_owned(),
                        total_seconds: 60,
                        remaining_seconds: 60,
                        title: String::new(),
                        subtitle: String::new(),
                        skip_label: String::new(),
                        manual: false,
                    },
                ))
            else {
                panic!("expected fresh ActivateAndPublish for {expected_wire}");
            };
            assert_eq!(topic, TOPIC_REST_REQUESTED);
            let Some(BridgeAction::PublishOnly { topic, payload }) =
                state.apply_event(&make_event(
                    base + 1,
                    InputMonitorEventKind::RestReminderDismissed {
                        window_id: REST_WINDOW_ID.to_owned(),
                        reason,
                        completion_sound: Some(CompletionSoundInfo {
                            enabled: true,
                            name: "..\\System\0Asterisk/x".to_owned(),
                            volume,
                            already_played: reason == RestDismissReason::Completed,
                        }),
                    },
                ))
            else {
                panic!("expected dismiss publish for {expected_wire}");
            };
            assert_eq!(topic, TOPIC_REST_DISMISSED);
            assert_eq!(payload["reason"], expected_wire);
            assert_eq!(payload["closeScope"], CLOSE_SCOPE_OVERLAY);
            assert_eq!(payload["completionSound"]["name"], "..SystemAsteriskx");
            assert_eq!(payload["completionSound"]["volume"], expected_volume);
            assert_eq!(
                payload["completionSound"]["alreadyPlayed"],
                reason == RestDismissReason::Completed
            );
            assert!(state.apply_event(&make_event(
                base + 1,
                InputMonitorEventKind::RestReminderDismissed {
                    window_id: REST_WINDOW_ID.to_owned(),
                    reason,
                    completion_sound: None,
                },
            )).is_none());
        }
    }

    #[test]
    fn initial_drain_skips_stale_dismissed_and_recovers_active_or_evicted_rest() {
        // Case A: started then dismissed before forward attached -> no activation.
        let hub_a = EventHub::default();
        hub_a.publish(InputMonitorEventKind::RestReminderRequested {
            window_id: REST_WINDOW_ID.to_owned(),
            total_seconds: 300,
            remaining_seconds: 300,
            title: "t".to_owned(),
            subtitle: "s".to_owned(),
            skip_label: "k".to_owned(),
            manual: true,
        });
        hub_a.publish(InputMonitorEventKind::RestReminderDismissed {
            window_id: REST_WINDOW_ID.to_owned(),
            reason: RestDismissReason::Skipped,
            completion_sound: None,
        });
        let mut sub_a = hub_a.subscribe(0);
        let mut state_a = RestBridgeState::default();
        assert!(
            drain_initial_active(&mut sub_a, &synthetic_snapshot(false, 0, 300), &mut state_a)
                .is_none()
        );
        assert!(!state_a.active);

        // Case B: active start + countdown still in buffer -> recovered with latest remaining.
        let hub_b = EventHub::default();
        hub_b.publish(InputMonitorEventKind::RestReminderRequested {
            window_id: REST_WINDOW_ID.to_owned(),
            total_seconds: 300,
            remaining_seconds: 300,
            title: DEFAULT_REST_TITLE.to_owned(),
            subtitle: DEFAULT_REST_SUBTITLE.to_owned(),
            skip_label: DEFAULT_REST_SKIP_LABEL.to_owned(),
            manual: true,
        });
        let cd = hub_b.publish(InputMonitorEventKind::RestCountdownUpdated {
            window_id: REST_WINDOW_ID.to_owned(),
            remaining_seconds: 295,
            total_seconds: 300,
        });
        let mut sub_b = hub_b.subscribe(0);
        let mut state_b = RestBridgeState::default();
        let Some(BridgeAction::ActivateAndPublish { topic, payload }) =
            drain_initial_active(&mut sub_b, &synthetic_snapshot(true, 297, 300), &mut state_b)
        else {
            panic!("expected recovered active rest");
        };
        assert_eq!(topic, TOPIC_REST_REQUESTED);
        assert_eq!(payload["seq"], cd.seq);
        assert_eq!(payload["remainingSeconds"], 295);
        assert_eq!(payload["totalSeconds"], 300);
        assert_eq!(payload["manual"], true);
        assert!(state_b.active);

        // Case C: buffered start but snapshot is already not resting -> do not activate.
        let hub_c = EventHub::default();
        hub_c.publish(InputMonitorEventKind::RestReminderRequested {
            window_id: REST_WINDOW_ID.to_owned(),
            total_seconds: 300,
            remaining_seconds: 300,
            title: DEFAULT_REST_TITLE.to_owned(),
            subtitle: DEFAULT_REST_SUBTITLE.to_owned(),
            skip_label: DEFAULT_REST_SKIP_LABEL.to_owned(),
            manual: false,
        });
        let mut sub_c = hub_c.subscribe(0);
        let mut state_c = RestBridgeState::default();
        assert!(
            drain_initial_active(&mut sub_c, &synthetic_snapshot(false, 0, 300), &mut state_c)
                .is_none()
        );

        // Case D: evicted ring buffer with active snapshot and no dismiss -> recover without seq.
        let hub_d = EventHub::with_capacity(16);
        for _ in 0..20 {
            hub_d.publish(InputMonitorEventKind::StatsChanged {
                reason: "tick".to_owned(),
            });
        }
        let mut sub_d = hub_d.subscribe(0);
        let mut state_d = RestBridgeState::default();
        let Some(BridgeAction::ActivateAndPublish { topic, payload }) =
            drain_initial_active(&mut sub_d, &synthetic_snapshot(true, 120, 300), &mut state_d)
        else {
            panic!("expected evicted active rest recovery");
        };
        assert_eq!(topic, TOPIC_REST_REQUESTED);
        assert!(payload.get("seq").is_none());
        assert_eq!(payload["remainingSeconds"], 120);
        assert_eq!(payload["totalSeconds"], 300);
        assert_eq!(payload["manual"], false);

        // Case E: evicted ring buffer containing dismiss -> do not synthesize before recv.
        let hub_e = EventHub::with_capacity(16);
        for _ in 0..5 {
            hub_e.publish(InputMonitorEventKind::StatsChanged {
                reason: "tick".to_owned(),
            });
        }
        hub_e.publish(InputMonitorEventKind::RestReminderDismissed {
            window_id: REST_WINDOW_ID.to_owned(),
            reason: RestDismissReason::Skipped,
            completion_sound: None,
        });
        for _ in 0..12 {
            hub_e.publish(InputMonitorEventKind::StatsChanged {
                reason: "tick".to_owned(),
            });
        }
        let mut sub_e = hub_e.subscribe(0);
        let mut state_e = RestBridgeState::default();
        assert!(
            drain_initial_active(&mut sub_e, &synthetic_snapshot(true, 120, 300), &mut state_e)
                .is_none()
        );
    }

    #[tokio::test]
    async fn forward_bridges_real_headless_host_lifecycle_via_shared_registry_root() {
        let temp = tempfile::tempdir().expect("create tempdir");
        let input_root = temp.path().join(INPUT_MONITOR_STATE_REL_PATH);
        let _guard = HostGuard {
            root: input_root.clone(),
        };
        let host = mount_headless_host(&input_root).expect("mount headless host");

        let (launched_tx, mut launched_rx) = mpsc::unbounded_channel();
        let core = test_core(temp.path(), launched_tx, false);
        let stop_events = CancellationToken::new();
        let mut events = core.events.stream(0, stop_events.clone(), |_| true);

        let forward_task = tokio::spawn(forward(core.clone()));

        // Start rest break #1 and verify activation + desktop.rest.requested.
        execute(&input_root, "input-monitor.rest", json!({}))
            .await
            .expect("start rest 1");
        let (src, topic, payload) = next_host_event(&mut events).await;
        assert_eq!(src, MODULE_ID);
        assert_eq!(topic, TOPIC_REST_REQUESTED);
        assert_eq!(payload["windowId"], REST_WINDOW_ID);
        assert_eq!(payload["manual"], true);
        let total = json_num(&payload["totalSeconds"]);
        assert!(total > 0.0);
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), launched_rx.recv())
                .await
                .expect("launch timeout")
                .expect("launch channel closed"),
            (
                "tool".to_owned(), "input-monitor".to_owned(), "rest".to_owned(),
            )
        );

        // Emit a real countdown tick without enabling OS capture.
        host.tick_fatigue(Local::now().fixed_offset() + chrono::Duration::seconds(2), false);
        let (src, topic, payload) = next_host_event(&mut events).await;
        assert_eq!(src, MODULE_ID);
        assert_eq!(topic, TOPIC_REST_COUNTDOWN);
        assert_eq!(payload["windowId"], REST_WINDOW_ID);
        assert!(json_num(&payload["remainingSeconds"]) < total);
        assert_eq!(json_num(&payload["totalSeconds"]), total);

        // Skip rest break #1 -> overlay-only dismissal, no launch, no desktop.close.
        execute(&input_root, "input-monitor.skip", json!({}))
            .await
            .expect("skip rest 1");
        let (src, topic, payload) = next_host_event(&mut events).await;
        assert_eq!(src, MODULE_ID);
        assert_eq!(topic, TOPIC_REST_DISMISSED);
        assert_eq!(payload["windowId"], REST_WINDOW_ID);
        assert_eq!(payload["reason"], "skipped");
        assert_eq!(payload["closeScope"], CLOSE_SCOPE_OVERLAY);
        assert!(payload.get("completionSound").is_none());

        // Non-rest events must not leak into the journal.
        execute(
            &input_root,
            "input-monitor.set-category",
            json!({ "bundleId": "notepad.exe", "category": "office" }),
        )
        .await
        .expect("set category");

        // Rest break #2 completes naturally with completionSound.alreadyPlayed == false.
        execute(&input_root, "input-monitor.rest", json!({}))
            .await
            .expect("start rest 2");
        let (_, topic, _) = next_host_event(&mut events).await;
        assert_eq!(topic, TOPIC_REST_REQUESTED);
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), launched_rx.recv())
                .await
                .unwrap()
                .unwrap(),
            (
                "tool".to_owned(), "input-monitor".to_owned(), "rest".to_owned(),
            )
        );

        execute(&input_root, "input-monitor.rest-done", json!({}))
            .await
            .expect("complete rest 2");
        let (_, topic, payload) = next_host_event(&mut events).await;
        assert_eq!(topic, TOPIC_REST_DISMISSED);
        assert_eq!(payload["reason"], "completed");
        assert_eq!(payload["closeScope"], CLOSE_SCOPE_OVERLAY);
        assert_eq!(payload["completionSound"]["alreadyPlayed"], false);

        // Rest break #3 dismissed by pausing reminders.
        execute(&input_root, "input-monitor.rest", json!({}))
            .await
            .expect("start rest 3");
        let (_, topic, _) = next_host_event(&mut events).await;
        assert_eq!(topic, TOPIC_REST_REQUESTED);
        let _ = tokio::time::timeout(Duration::from_secs(2), launched_rx.recv())
            .await
            .unwrap()
            .unwrap();

        execute(&input_root, "input-monitor.pause", json!({ "paused": true }))
            .await
            .expect("pause during rest 3");
        let (_, topic, payload) = next_host_event(&mut events).await;
        assert_eq!(topic, TOPIC_REST_DISMISSED);
        assert_eq!(payload["reason"], "paused");
        assert_eq!(payload["closeScope"], CLOSE_SCOPE_OVERLAY);
        assert!(payload.get("completionSound").is_none());

        assert!(launched_rx.try_recv().is_err());

        core.cancellation().cancel();
        tokio::time::timeout(Duration::from_secs(2), forward_task)
            .await
            .expect("forward shutdown timeout")
            .expect("forward task panicked");
        stop_events.cancel();
        assert!(events.next().await.is_none());
    }

    #[tokio::test]
    async fn forward_handles_idle_shutdown_active_shutdown_and_launcher_error() {
        // Sub-case 1: idle host stays parked and emits nothing on shutdown.
        let idle_temp = tempfile::tempdir().expect("create idle tempdir");
        let idle_input_root = idle_temp.path().join(INPUT_MONITOR_STATE_REL_PATH);
        let _idle_guard = HostGuard {
            root: idle_input_root.clone(),
        };
        let _idle_host = mount_headless_host(&idle_input_root).expect("mount idle host");
        let (idle_tx, mut idle_rx) = mpsc::unbounded_channel();
        let idle_core = test_core(idle_temp.path(), idle_tx, false);
        let idle_stop = CancellationToken::new();
        let mut idle_events = idle_core.events.stream(0, idle_stop.clone(), |_| true);
        let idle_task = tokio::spawn(forward(idle_core.clone()));
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!idle_task.is_finished());
        idle_core.cancellation().cancel();
        tokio::time::timeout(Duration::from_secs(2), idle_task)
            .await
            .expect("idle shutdown timeout")
            .expect("idle task panicked");
        idle_stop.cancel();
        assert!(idle_events.next().await.is_none());
        assert!(idle_rx.try_recv().is_err());

        // Sub-case 2: active rest started before forward attached recovers, tolerates launcher
        // failure by logging an error, and still emits overlay-only cancel on shutdown.
        let active_temp = tempfile::tempdir().expect("create active tempdir");
        let active_input_root = active_temp.path().join(INPUT_MONITOR_STATE_REL_PATH);
        let _active_guard = HostGuard {
            root: active_input_root.clone(),
        };
        let active_host = mount_headless_host(&active_input_root).expect("mount active host");
        active_host.manual_rest();

        let (active_tx, mut active_rx) = mpsc::unbounded_channel();
        let active_core = test_core(active_temp.path(), active_tx, true);
        let active_stop = CancellationToken::new();
        let mut active_events = active_core.events.stream(0, active_stop.clone(), |_| true);
        let mut active_logs = active_core
            .logs
            .stream(0, active_stop.clone(), |l| {
                l.module_id == MODULE_ID && l.level == "error"
            });

        let active_task = tokio::spawn(forward(active_core.clone()));

        let (src, topic, payload) = next_host_event(&mut active_events).await;
        assert_eq!(src, MODULE_ID);
        assert_eq!(topic, TOPIC_REST_REQUESTED);
        assert_eq!(payload["windowId"], REST_WINDOW_ID);
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), active_rx.recv())
                .await
                .unwrap()
                .unwrap(),
            (
                "tool".to_owned(), "input-monitor".to_owned(), "rest".to_owned(),
            )
        );
        let err_log = tokio::time::timeout(Duration::from_secs(2), active_logs.next())
            .await
            .expect("log timeout")
            .expect("log stream ended")
            .expect("log stream error");
        assert!(err_log.message.contains("打开休息提醒窗口失败"));

        active_core.cancellation().cancel();
        let (src, topic, payload) = next_host_event(&mut active_events).await;
        assert_eq!(src, MODULE_ID);
        assert_eq!(topic, TOPIC_REST_DISMISSED);
        assert_eq!(payload["windowId"], REST_WINDOW_ID);
        assert_eq!(payload["reason"], "cancelled");
        assert_eq!(payload["closeScope"], CLOSE_SCOPE_OVERLAY);
        assert!(payload.get("seq").is_none());
        assert!(payload.get("completionSound").is_none());

        tokio::time::timeout(Duration::from_secs(2), active_task)
            .await
            .expect("active shutdown timeout")
            .expect("active task panicked");
        active_stop.cancel();
        assert!(active_events.next().await.is_none());
    }
}
