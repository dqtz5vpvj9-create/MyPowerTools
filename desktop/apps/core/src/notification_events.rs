//! Push-only bridge forwarding minimal, non-sensitive `mpt-remote-notifications`
//! event metadata into `Core::events`.
//!
//! Design invariants:
//! - Resolves the data root through `mpt_tools::notification_root` verbatim so
//!   legacy (`<data_root>/RemoteNotifications`) and standard
//!   (`<data_root>/state/tools/remote-notifications`) layouts stay aligned.
//! - Uses `mpt_remote_notifications::subscribe_events` exclusively; never
//!   starts polling, network I/O, or a competing service worker.
//! - Never writes to `Core::store.notifications()` or invokes any native toast
//!   sink, preserving existing toast delivery inside `remote-notifications.service`
//!   with zero duplicates.
//! - Projects only typed, allowlisted, non-sensitive metadata into the bounded
//!   host event journal; titles, bodies, raw messages, labels, session names,
//!   launch URIs, error strings, paths, keys, and `sig=` tokens are excluded.

use mpt_remote_notifications::model::MODULE_ID;
use mpt_remote_notifications::{
    NotificationEvent, NotificationEventItem, NotificationEventSubscription,
};
use serde_json::{Map, Value, json};

const MAX_METADATA_ID_LEN: usize = 128;

const TOPIC_MESSAGE_RECEIVED: &str = "remote-notifications.message.received";
const TOPIC_BACKFILL_COMPLETED: &str = "remote-notifications.backfill.completed";
const TOPIC_INBOX_CLEARED: &str = "remote-notifications.inbox.cleared";
const TOPIC_SERVER_CONNECTED: &str = "remote-notifications.server.connected";
const TOPIC_SERVER_DISCONNECTED: &str = "remote-notifications.server.disconnected";
const TOPIC_EVENTS_LAGGED: &str = "remote-notifications.events.lagged";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BannerState {
    Banner,
    Reminder,
    SilentSystemHealth,
    SilentClaudeTask,
    SilentAgentInternal,
    Unknown,
}

impl BannerState {
    fn from_raw(raw: Option<&str>) -> Self {
        match raw.map(str::trim) {
            Some("banner") => Self::Banner,
            Some("reminder") => Self::Reminder,
            Some("silent-system-health") => Self::SilentSystemHealth,
            Some("silent-claude-task") => Self::SilentClaudeTask,
            Some("silent-agent-internal") => Self::SilentAgentInternal,
            _ => Self::Unknown,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Banner => "banner",
            Self::Reminder => "reminder",
            Self::SilentSystemHealth => "silent-system-health",
            Self::SilentClaudeTask => "silent-claude-task",
            Self::SilentAgentInternal => "silent-agent-internal",
            Self::Unknown => "unknown",
        }
    }

    fn is_silent(self) -> bool {
        matches!(
            self,
            Self::SilentSystemHealth | Self::SilentClaudeTask | Self::SilentAgentInternal
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SourceClient {
    Claude,
    Codex,
    Cursor,
    ChrisHealth,
    Other,
}

impl SourceClient {
    fn from_raw(raw: Option<&str>) -> Option<Self> {
        let trimmed = raw?.trim();
        if trimmed.is_empty() {
            return None;
        }
        if trimmed.eq_ignore_ascii_case("claude") {
            Some(Self::Claude)
        } else if trimmed.eq_ignore_ascii_case("codex") {
            Some(Self::Codex)
        } else if trimmed.eq_ignore_ascii_case("cursor") {
            Some(Self::Cursor)
        } else if trimmed.eq_ignore_ascii_case("chris-health") {
            Some(Self::ChrisHealth)
        } else {
            Some(Self::Other)
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Cursor => "cursor",
            Self::ChrisHealth => "chris-health",
            Self::Other => "other",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConnectionState {
    Ok,
    Idle,
    Running,
    Starting,
    Auth,
    Error,
    Unavailable,
    Other,
}

impl ConnectionState {
    fn from_raw(raw: Option<&str>) -> Self {
        match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            Some("ok") => Self::Ok,
            Some("idle") => Self::Idle,
            Some("running") => Self::Running,
            Some("starting") => Self::Starting,
            Some("auth") => Self::Auth,
            Some("error") => Self::Error,
            Some("unavailable") => Self::Unavailable,
            _ => Self::Other,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Idle => "idle",
            Self::Running => "running",
            Self::Starting => "starting",
            Self::Auth => "auth",
            Self::Error => "error",
            Self::Unavailable => "unavailable",
            Self::Other => "other",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct MessageReceivedMetadata {
    event_seq: u64,
    message_id: Option<String>,
    source_client: Option<SourceClient>,
    suppressed: bool,
    banner_state: BannerState,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct BackfillCompletedMetadata {
    event_seq: u64,
    count: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct InboxClearedMetadata {
    event_seq: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ConnectionTransitionMetadata {
    event_seq: u64,
    state: ConnectionState,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct EventsLaggedMetadata {
    skipped: u64,
    refresh_required: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum MappedEvent {
    MessageReceived(MessageReceivedMetadata),
    BackfillCompleted(BackfillCompletedMetadata),
    InboxCleared(InboxClearedMetadata),
    ServerConnected(ConnectionTransitionMetadata),
    ServerDisconnected(ConnectionTransitionMetadata),
    EventsLagged(EventsLaggedMetadata),
}

impl MappedEvent {
    fn topic(&self) -> &'static str {
        match self {
            Self::MessageReceived(_) => TOPIC_MESSAGE_RECEIVED,
            Self::BackfillCompleted(_) => TOPIC_BACKFILL_COMPLETED,
            Self::InboxCleared(_) => TOPIC_INBOX_CLEARED,
            Self::ServerConnected(_) => TOPIC_SERVER_CONNECTED,
            Self::ServerDisconnected(_) => TOPIC_SERVER_DISCONNECTED,
            Self::EventsLagged(_) => TOPIC_EVENTS_LAGGED,
        }
    }

    fn into_payload(self) -> Value {
        match self {
            Self::MessageReceived(m) => {
                let mut map = Map::new();
                map.insert("eventSeq".to_owned(), json!(m.event_seq));
                if let Some(id) = m.message_id {
                    map.insert("messageId".to_owned(), Value::String(id));
                }
                if let Some(client) = m.source_client {
                    map.insert("sourceClient".to_owned(), json!(client.as_str()));
                }
                map.insert("suppressed".to_owned(), json!(m.suppressed));
                map.insert("bannerState".to_owned(), json!(m.banner_state.as_str()));
                Value::Object(map)
            }
            Self::BackfillCompleted(m) => json!({
                "eventSeq": m.event_seq,
                "count": m.count,
            }),
            Self::InboxCleared(m) => json!({
                "eventSeq": m.event_seq,
            }),
            Self::ServerConnected(m) | Self::ServerDisconnected(m) => json!({
                "eventSeq": m.event_seq,
                "state": m.state.as_str(),
            }),
            Self::EventsLagged(m) => json!({
                "skipped": m.skipped,
                "refreshRequired": m.refresh_required,
            }),
        }
    }
}

/// Forwards typed, minimal remote-notifications metadata into `core.events`
/// until `core.shutdown` is cancelled.
///
/// Resolves `mpt_tools::notification_root(core.data_root())` once at startup
/// and ensures that directory exists before subscribing so `canonical_root_key`
/// inside `mpt-remote-notifications` resolves to the same shared state on
/// Windows (`\\?\` prefix) and macOS (`/var` -> `/private/var`) as subsequent
/// `execute`/`run` calls.
pub(crate) async fn forward(core: crate::Core) {
    if core.shutdown.is_cancelled() {
        return;
    }
    let root = mpt_tools::notification_root(core.data_root());
    if let Err(err) = std::fs::create_dir_all(&root) {
        core.logs.log(
            MODULE_ID,
            "warning",
            &format!(
                "unable to prepare remote-notifications event directory ({:?})",
                err.kind()
            ),
        );
    }
    let subscription = mpt_remote_notifications::subscribe_events(&root);
    forward_subscription(core, subscription).await;
}

async fn forward_subscription(
    core: crate::Core,
    mut subscription: NotificationEventSubscription,
) {
    let mut last_event_seq: Option<u64> = None;
    while let Some(item) = subscription.recv_until(&core.shutdown).await {
        if core.shutdown.is_cancelled() {
            break;
        }
        let Some(mapped) = map_item(&item, &mut last_event_seq) else {
            continue;
        };
        let topic = mapped.topic();
        let payload = mapped.into_payload();
        core.events.publish(MODULE_ID, topic, payload);
    }
}

fn map_item(item: &NotificationEventItem, last_event_seq: &mut Option<u64>) -> Option<MappedEvent> {
    match item {
        NotificationEventItem::Event(event) => {
            if event.module_id != MODULE_ID {
                return None;
            }
            if last_event_seq.is_some_and(|prev| event.event_seq <= prev) {
                return None;
            }
            *last_event_seq = Some(event.event_seq);
            map_event(event)
        }
        NotificationEventItem::Lagged(skipped) => (*skipped > 0).then_some(
            MappedEvent::EventsLagged(EventsLaggedMetadata {
                skipped: *skipped,
                refresh_required: true,
            }),
        ),
    }
}

fn map_event(event: &NotificationEvent) -> Option<MappedEvent> {
    if event.module_id != MODULE_ID {
        return None;
    }
    match event.event_type.as_str() {
        "message.received" => {
            let banner_state =
                BannerState::from_raw(event.payload.get("bannerState").and_then(Value::as_str));
            let suppressed = event
                .payload
                .get("suppressed")
                .and_then(Value::as_bool)
                .unwrap_or(false)
                || banner_state.is_silent();
            Some(MappedEvent::MessageReceived(MessageReceivedMetadata {
                event_seq: event.event_seq,
                message_id: safe_message_id(event.payload.get("messageId").and_then(Value::as_str)),
                source_client: SourceClient::from_raw(
                    event.payload.get("sourceClient").and_then(Value::as_str),
                ),
                suppressed,
                banner_state,
            }))
        }
        "backfill.completed" => {
            let count = event.payload.get("count").and_then(Value::as_u64).unwrap_or(0);
            Some(MappedEvent::BackfillCompleted(BackfillCompletedMetadata {
                event_seq: event.event_seq,
                count,
            }))
        }
        "inbox.cleared" => Some(MappedEvent::InboxCleared(InboxClearedMetadata {
            event_seq: event.event_seq,
        })),
        "server.connected" => Some(MappedEvent::ServerConnected(ConnectionTransitionMetadata {
            event_seq: event.event_seq,
            state: ConnectionState::from_raw(event.payload.get("state").and_then(Value::as_str)),
        })),
        "server.disconnected" => {
            Some(MappedEvent::ServerDisconnected(ConnectionTransitionMetadata {
                event_seq: event.event_seq,
                state: ConnectionState::from_raw(event.payload.get("state").and_then(Value::as_str)),
            }))
        }
        _ => None,
    }
}

fn safe_message_id(raw: Option<&str>) -> Option<String> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_METADATA_ID_LEN {
        return None;
    }
    if trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
    {
        Some(trimmed.to_owned())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Core;
    use futures_util::StreamExt;
    use mpt_protocol::struct_to_json;
    use mpt_remote_notifications::model::{SERVICE_UNIT_ID, TOOL_ID};
    use mpt_remote_notifications::notifications::RecordingSink;
    use mpt_remote_notifications::service::{
        ControlEndpoint, ServiceOptions, evict_root_state, run_with_options,
    };
    use mpt_supervisor::Supervisor;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::Duration;
    use tokio_util::sync::CancellationToken;

    struct CancelGuard(Vec<CancellationToken>);
    impl Drop for CancelGuard {
        fn drop(&mut self) {
            for token in &self.0 {
                token.cancel();
            }
        }
    }

    struct EvictGuard(PathBuf);
    impl Drop for EvictGuard {
        fn drop(&mut self) {
            evict_root_state(&self.0);
        }
    }

    fn test_core(root: &Path) -> Core {
        Core::with_supervisor(root.to_path_buf(), |specs| {
            Supervisor::new(specs, |_unit, stop| async move {
                stop.cancelled().await;
                Ok(())
            })
        })
        .expect("build test core")
    }

    fn write_offline_settings(dir: &Path) {
        std::fs::create_dir_all(dir).expect("create settings dir");
        let missing_key = dir.join("missing_key");
        let settings = json!({
            "protocol": "http",
            "host": "127.0.0.1",
            "port": 1,
            "channel": "test",
            "pollIntervalSeconds": 60,
            "privateKeyPath": missing_key.to_string_lossy(),
            "keepWindowsBanners": false,
        });
        std::fs::write(
            dir.join("settings.json"),
            serde_json::to_vec(&settings).expect("serialize settings"),
        )
        .expect("write settings.json");
    }

    fn as_whole_u64(value: &Value) -> Option<u64> {
        value.as_u64().or_else(|| {
            let f = value.as_f64()?;
            if f.is_finite() && f >= 0.0 && f.fract() == 0.0 && f <= u64::MAX as f64 {
                Some(f as u64)
            } else {
                None
            }
        })
    }

    async fn wait_for_active_worker(dir: &Path, expected_state: Option<&str>) {
        for _ in 0..80 {
            let state = mpt_remote_notifications::execute(
                dir,
                "remote-notifications.state",
                json!({}),
            )
            .await
            .expect("query notification state");
            let active = state["service"]["active"] == true;
            let state_ok = expected_state
                .is_none_or(|want| state["service"]["connectionState"].as_str() == Some(want));
            if active && state_ok {
                return;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        panic!(
            "remote-notifications worker did not reach active state at {}",
            dir.display()
        );
    }

    fn spawn_offline_worker(
        dir: &Path,
        record_path: PathBuf,
        cancel: CancellationToken,
    ) -> tokio::task::JoinHandle<anyhow::Result<()>> {
        let dir = dir.to_path_buf();
        tokio::spawn(async move {
            run_with_options(
                dir,
                SERVICE_UNIT_ID.to_owned(),
                cancel,
                ServiceOptions {
                    control_endpoint: ControlEndpoint::Disabled,
                    sink: Some(Arc::new(RecordingSink::new(record_path, "test-provider"))),
                    heartbeat_file: None,
                },
            )
            .await
        })
    }

    #[test]
    fn topics_match_tool_namespace() {
        let prefix = format!("{TOOL_ID}.");
        for topic in [
            TOPIC_MESSAGE_RECEIVED,
            TOPIC_BACKFILL_COMPLETED,
            TOPIC_INBOX_CLEARED,
            TOPIC_SERVER_CONNECTED,
            TOPIC_SERVER_DISCONNECTED,
            TOPIC_EVENTS_LAGGED,
        ] {
            assert!(topic.starts_with(&prefix), "{topic}");
            assert!(mpt_catalog::safe_id(topic), "{topic}");
        }
    }

    #[test]
    fn map_event_projects_only_typed_minimal_metadata_and_redacts_secrets() {
        let msg = NotificationEvent {
            module_id: MODULE_ID.to_owned(),
            event_seq: 11,
            event_type: "message.received".to_owned(),
            timestamp_utc: "2026-12-26T00:00:00Z".to_owned(),
            payload: json!({
                "messageId": "live-42",
                "title": "SecretTitle",
                "body": "SecretBody",
                "message": "[SecretTitle] SecretBody sig=supersecret",
                "label": "SecretTitle",
                "channel": "private-channel",
                "sessionId": "session-secret",
                "sessionName": "PrivateSession",
                "sourceClient": "Claude",
                "launchUri": "mypowertools://remote-notification?id=live-42",
                "suppressed": false,
                "bannerState": "reminder",
                "extra": "-----BEGIN OPENSSH PRIVATE KEY-----",
            }),
        };
        let mapped = map_event(&msg).expect("message event mapped");
        assert_eq!(mapped.topic(), TOPIC_MESSAGE_RECEIVED);
        let payload = mapped.into_payload();
        assert_eq!(
            payload,
            json!({
                "eventSeq": 11,
                "messageId": "live-42",
                "sourceClient": "claude",
                "suppressed": false,
                "bannerState": "reminder",
            })
        );
        let serialized = payload.to_string();
        for forbidden in [
            "SecretTitle",
            "SecretBody",
            "private-channel",
            "session-secret",
            "PrivateSession",
            "launchUri",
            "supersecret",
            "sig=",
            "OPENSSH PRIVATE KEY",
        ] {
            assert!(!serialized.contains(forbidden), "leaked {forbidden}");
        }

        // Unsafe message IDs and unknown sourceClient values never pass through.
        let oversized = "a".repeat(MAX_METADATA_ID_LEN + 1);
        for bad_id in [
            "sig=secret",
            "has space",
            "a/b",
            "ctrl\nchar",
            oversized.as_str(),
            "中文id",
        ] {
            let ev = NotificationEvent {
                module_id: MODULE_ID.to_owned(),
                event_seq: 12,
                event_type: "message.received".to_owned(),
                timestamp_utc: String::new(),
                payload: json!({
                    "messageId": bad_id,
                    "sourceClient": "secret-client sig=abc",
                    "suppressed": false,
                    "bannerState": "silent-claude-task",
                }),
            };
            let p = map_event(&ev).expect("mapped").into_payload();
            assert_eq!(
                p,
                json!({
                    "eventSeq": 12,
                    "sourceClient": "other",
                    "suppressed": true,
                    "bannerState": "silent-claude-task",
                })
            );
        }

        let backfill = NotificationEvent {
            module_id: MODULE_ID.to_owned(),
            event_seq: 13,
            event_type: "backfill.completed".to_owned(),
            timestamp_utc: String::new(),
            payload: json!({ "count": 7, "title": "ignored" }),
        };
        let bf = map_event(&backfill).expect("backfill mapped");
        assert_eq!(bf.topic(), TOPIC_BACKFILL_COMPLETED);
        assert_eq!(bf.into_payload(), json!({ "eventSeq": 13, "count": 7 }));

        let cleared = NotificationEvent {
            module_id: MODULE_ID.to_owned(),
            event_seq: 14,
            event_type: "inbox.cleared".to_owned(),
            timestamp_utc: String::new(),
            payload: json!({ "title": "通知历史已清空", "message": "删除详情" }),
        };
        let cl = map_event(&cleared).expect("clear mapped");
        assert_eq!(cl.topic(), TOPIC_INBOX_CLEARED);
        assert_eq!(cl.into_payload(), json!({ "eventSeq": 14 }));

        let connected = NotificationEvent {
            module_id: MODULE_ID.to_owned(),
            event_seq: 15,
            event_type: "server.connected".to_owned(),
            timestamp_utc: String::new(),
            payload: json!({ "title": "ignored", "message": "ignored", "state": "ok" }),
        };
        let conn = map_event(&connected).expect("connected mapped");
        assert_eq!(conn.topic(), TOPIC_SERVER_CONNECTED);
        assert_eq!(conn.into_payload(), json!({ "eventSeq": 15, "state": "ok" }));

        let disconnected = NotificationEvent {
            module_id: MODULE_ID.to_owned(),
            event_seq: 16,
            event_type: "server.disconnected".to_owned(),
            timestamp_utc: String::new(),
            payload: json!({
                "title": "Remote notification synchronization",
                "message": "GET /pull?sig=topsecret failed",
                "state": "unexpected-state sig=nope",
            }),
        };
        let disc = map_event(&disconnected).expect("disconnected mapped");
        assert_eq!(disc.topic(), TOPIC_SERVER_DISCONNECTED);
        assert_eq!(
            disc.into_payload(),
            json!({ "eventSeq": 16, "state": "other" })
        );

        let unknown_type = NotificationEvent {
            module_id: MODULE_ID.to_owned(),
            event_seq: 17,
            event_type: "custom.secret".to_owned(),
            timestamp_utc: String::new(),
            payload: json!({ "secret": "x" }),
        };
        assert!(map_event(&unknown_type).is_none());

        let foreign = NotificationEvent {
            module_id: "other.module".to_owned(),
            event_seq: 18,
            event_type: "message.received".to_owned(),
            timestamp_utc: String::new(),
            payload: json!({ "messageId": "m1" }),
        };
        assert!(map_event(&foreign).is_none());
    }

    #[test]
    fn map_item_deduplicates_event_seq_and_surfaces_lagged() {
        let mut cursor = None;
        let ev1 = NotificationEventItem::Event(NotificationEvent {
            module_id: MODULE_ID.to_owned(),
            event_seq: 1,
            event_type: "inbox.cleared".to_owned(),
            timestamp_utc: String::new(),
            payload: json!({}),
        });
        assert_eq!(
            map_item(&ev1, &mut cursor).expect("first").topic(),
            TOPIC_INBOX_CLEARED
        );
        // Duplicate seq must be suppressed.
        assert!(map_item(&ev1, &mut cursor).is_none());

        // Out-of-order lower seq must be suppressed.
        let ev0 = NotificationEventItem::Event(NotificationEvent {
            module_id: MODULE_ID.to_owned(),
            event_seq: 0,
            event_type: "inbox.cleared".to_owned(),
            timestamp_utc: String::new(),
            payload: json!({}),
        });
        assert!(map_item(&ev0, &mut cursor).is_none());

        // Unknown event type still advances cursor.
        let unknown = NotificationEventItem::Event(NotificationEvent {
            module_id: MODULE_ID.to_owned(),
            event_seq: 2,
            event_type: "future.event".to_owned(),
            timestamp_utc: String::new(),
            payload: json!({}),
        });
        assert!(map_item(&unknown, &mut cursor).is_none());
        assert_eq!(cursor, Some(2));

        // Zero lag is ignored; positive lag requests refresh without moving cursor.
        assert!(map_item(&NotificationEventItem::Lagged(0), &mut cursor).is_none());
        let lagged = map_item(&NotificationEventItem::Lagged(7), &mut cursor)
            .expect("lagged mapped");
        assert_eq!(lagged.topic(), TOPIC_EVENTS_LAGGED);
        assert_eq!(
            lagged.into_payload(),
            json!({ "skipped": 7, "refreshRequired": true })
        );
        assert_eq!(cursor, Some(2));

        // Event after lag gap is forwarded.
        let after_gap = NotificationEventItem::Event(NotificationEvent {
            module_id: MODULE_ID.to_owned(),
            event_seq: 260,
            event_type: "backfill.completed".to_owned(),
            timestamp_utc: String::new(),
            payload: json!({ "count": 3 }),
        });
        assert_eq!(
            map_item(&after_gap, &mut cursor).expect("after gap").topic(),
            TOPIC_BACKFILL_COMPLETED
        );
        assert_eq!(cursor, Some(260));
    }

    #[tokio::test]
    async fn forward_exits_immediately_when_already_cancelled() {
        let temp = tempfile::tempdir().expect("tempdir");
        let core = test_core(temp.path());
        let expected_root = mpt_tools::notification_root(core.data_root());
        core.shutdown.cancel();

        tokio::time::timeout(Duration::from_secs(1), forward(core.clone()))
            .await
            .expect("forward must return promptly when cancelled");

        assert_eq!(core.events.seq(), 0);
        assert!(!expected_root.exists());
        assert!(core.store.notifications().list().is_empty());
    }

    #[tokio::test]
    async fn forward_uses_standard_root_keeps_journal_minimal_and_avoids_duplicate_toasts() {
        let temp = tempfile::tempdir().expect("tempdir");
        let standard = temp.path().join("state/tools/remote-notifications");
        let legacy = temp.path().join("RemoteNotifications");
        assert!(!standard.exists());

        let core = test_core(temp.path());
        let worker_cancel = CancellationToken::new();
        let _evict = EvictGuard(standard.clone());
        let _cancel = CancelGuard(vec![core.shutdown.clone(), worker_cancel.clone()]);

        let stop_stream = CancellationToken::new();
        let mut stream = core
            .events
            .stream(0, stop_stream.clone(), |e| e.source_id == MODULE_ID);

        // On current_thread runtime, yield_now drives forward through create_dir_all
        // and subscribe_events right up to recv_until before settings.save runs.
        let forward_task = tokio::spawn(forward(core.clone()));
        tokio::task::yield_now().await;
        assert!(standard.is_dir());
        assert!(!standard.join("settings.json").exists());
        assert!(!legacy.exists());

        write_offline_settings(&standard);
        let record_path = standard.join("toasts.jsonl");
        let worker_task =
            spawn_offline_worker(&standard, record_path.clone(), worker_cancel.clone());
        wait_for_active_worker(&standard, Some("error")).await;

        let inj = mpt_remote_notifications::execute(
            &standard,
            "android-tools.notifications.test-event",
            json!({
                "title": "SecretTitle",
                "message": "TopSecretBody sig=leak_token -----BEGIN OPENSSH PRIVATE KEY-----",
            }),
        )
        .await
        .expect("inject test notification");
        assert_eq!(inj["injected"], true);
        let message_id = inj["messageId"].as_str().expect("messageId").to_owned();

        let _ = mpt_remote_notifications::execute(
            &standard,
            "remote-notifications.messages.clear",
            json!({ "confirm": true }),
        )
        .await
        .expect("clear inbox");

        let mut received = Vec::new();
        while received.len() < 3 {
            let evt = tokio::time::timeout(Duration::from_secs(5), stream.next())
                .await
                .expect("timed out waiting for forwarded event")
                .expect("stream ended")
                .expect("stream status ok");
            received.push(evt);
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(50), stream.next())
                .await
                .is_err(),
            "unexpected extra forwarded events"
        );

        let topics: Vec<&str> = received.iter().map(|e| e.r#type.as_str()).collect();
        assert_eq!(
            topics,
            vec![
                TOPIC_SERVER_DISCONNECTED,
                TOPIC_MESSAGE_RECEIVED,
                TOPIC_INBOX_CLEARED,
            ]
        );

        let payloads: Vec<Value> = received
            .iter()
            .map(|e| struct_to_json(e.payload.as_ref().expect("event payload")))
            .collect();

        // Strictly increasing upstream eventSeq values.
        let seqs: Vec<u64> = payloads
            .iter()
            .map(|p| as_whole_u64(&p["eventSeq"]).expect("eventSeq"))
            .collect();
        assert!(seqs.windows(2).all(|w| w[0] < w[1]), "seqs={seqs:?}");

        // server.disconnected keeps only eventSeq and state.
        let disc_obj = payloads[0].as_object().expect("disconnected object");
        assert_eq!(disc_obj.len(), 2);
        assert_eq!(disc_obj["state"], "error");

        // message.received keeps only minimal typed metadata.
        let msg_obj = payloads[1].as_object().expect("message object");
        assert_eq!(msg_obj.len(), 4);
        assert_eq!(msg_obj["messageId"], message_id);
        assert_eq!(msg_obj["suppressed"], false);
        assert_eq!(msg_obj["bannerState"], "banner");

        // inbox.cleared keeps only eventSeq.
        let clear_obj = payloads[2].as_object().expect("cleared object");
        assert_eq!(clear_obj.len(), 1);

        // No sensitive data anywhere in journaled payloads.
        let dump = serde_json::to_string(&payloads).expect("serialize payloads");
        for forbidden in [
            "SecretTitle",
            "TopSecretBody",
            "sig=",
            "leak_token",
            "OPENSSH PRIVATE KEY",
            "missing_key",
            "通知历史已清空",
            "本机保存的通知记录已删除",
            "Remote notification synchronization",
        ] {
            assert!(!dump.contains(forbidden), "journal leaked {forbidden}");
        }

        // Exactly one native toast record was written (by test-event, not forward),
        // and Core's separate NotificationCenter stayed empty.
        let toast_raw = std::fs::read_to_string(&record_path).expect("read toast recording");
        assert_eq!(toast_raw.lines().count(), 1);
        assert!(core.store.notifications().list().is_empty());

        stop_stream.cancel();
        core.shutdown.cancel();
        tokio::time::timeout(Duration::from_secs(2), forward_task)
            .await
            .expect("forward shutdown timeout")
            .expect("forward task join");
        worker_cancel.cancel();
        tokio::time::timeout(Duration::from_secs(2), worker_task)
            .await
            .expect("worker shutdown timeout")
            .expect("worker task join")
            .expect("worker result ok");
    }

    #[tokio::test]
    async fn forward_follows_legacy_notification_root_precedence() {
        // Case A: only legacy settings.json exists -> subscribe to RemoteNotifications.
        let temp_legacy = tempfile::tempdir().expect("tempdir legacy");
        let legacy_dir = temp_legacy.path().join("RemoteNotifications");
        let standard_dir = temp_legacy.path().join("state/tools/remote-notifications");
        write_offline_settings(&legacy_dir);
        assert_eq!(mpt_tools::notification_root(temp_legacy.path()), legacy_dir);

        let core_a = test_core(temp_legacy.path());
        let worker_a_cancel = CancellationToken::new();
        let _evict_a = EvictGuard(legacy_dir.clone());
        let _cancel_a = CancelGuard(vec![core_a.shutdown.clone(), worker_a_cancel.clone()]);

        let stop_a = CancellationToken::new();
        let mut stream_a = core_a
            .events
            .stream(0, stop_a.clone(), |e| e.source_id == MODULE_ID);

        let forward_a = tokio::spawn(forward(core_a.clone()));
        tokio::task::yield_now().await;
        assert!(!standard_dir.exists());

        let worker_a = spawn_offline_worker(
            &legacy_dir,
            legacy_dir.join("toasts.jsonl"),
            worker_a_cancel.clone(),
        );
        wait_for_active_worker(&legacy_dir, Some("error")).await;

        let inj_a = mpt_remote_notifications::execute(
            &legacy_dir,
            "android-tools.notifications.test-event",
            json!({ "title": "Legacy", "message": "Body" }),
        )
        .await
        .expect("inject legacy");
        let id_a = inj_a["messageId"].as_str().expect("id_a").to_owned();

        let mut saw_a = false;
        while !saw_a {
            let evt = tokio::time::timeout(Duration::from_secs(5), stream_a.next())
                .await
                .expect("legacy event timeout")
                .expect("legacy stream ended")
                .expect("legacy stream status ok");
            if evt.r#type == TOPIC_MESSAGE_RECEIVED {
                let p = struct_to_json(evt.payload.as_ref().expect("payload"));
                assert_eq!(p["messageId"], id_a);
                saw_a = true;
            }
        }

        stop_a.cancel();
        core_a.shutdown.cancel();
        tokio::time::timeout(Duration::from_secs(2), forward_a)
            .await
            .expect("forward_a shutdown")
            .expect("forward_a join");
        worker_a_cancel.cancel();
        tokio::time::timeout(Duration::from_secs(2), worker_a)
            .await
            .expect("worker_a shutdown")
            .expect("worker_a join")
            .expect("worker_a ok");

        // Case B: both legacy and standard settings.json exist -> standard wins.
        let temp_both = tempfile::tempdir().expect("tempdir both");
        let both_legacy = temp_both.path().join("RemoteNotifications");
        let both_standard = temp_both.path().join("state/tools/remote-notifications");
        write_offline_settings(&both_legacy);
        write_offline_settings(&both_standard);
        assert_eq!(mpt_tools::notification_root(temp_both.path()), both_standard);

        let core_b = test_core(temp_both.path());
        let cancel_b_legacy = CancellationToken::new();
        let cancel_b_std = CancellationToken::new();
        let _evict_b_legacy = EvictGuard(both_legacy.clone());
        let _evict_b_std = EvictGuard(both_standard.clone());
        let _cancel_b = CancelGuard(vec![
            core_b.shutdown.clone(),
            cancel_b_legacy.clone(),
            cancel_b_std.clone(),
        ]);

        let stop_b = CancellationToken::new();
        let mut stream_b = core_b
            .events
            .stream(0, stop_b.clone(), |e| e.source_id == MODULE_ID);

        let forward_b = tokio::spawn(forward(core_b.clone()));
        tokio::task::yield_now().await;

        let worker_b_legacy = spawn_offline_worker(
            &both_legacy,
            both_legacy.join("toasts.jsonl"),
            cancel_b_legacy.clone(),
        );
        let worker_b_std = spawn_offline_worker(
            &both_standard,
            both_standard.join("toasts.jsonl"),
            cancel_b_std.clone(),
        );
        wait_for_active_worker(&both_legacy, Some("error")).await;
        wait_for_active_worker(&both_standard, Some("error")).await;

        let _ = mpt_remote_notifications::execute(
            &both_legacy,
            "android-tools.notifications.test-event",
            json!({ "title": "Ignore", "message": "From legacy" }),
        )
        .await
        .expect("inject ignored legacy");
        let inj_std = mpt_remote_notifications::execute(
            &both_standard,
            "android-tools.notifications.test-event",
            json!({ "title": "Accept", "message": "From standard" }),
        )
        .await
        .expect("inject standard");
        let id_std = inj_std["messageId"].as_str().expect("id_std").to_owned();

        let mut received_msg_ids = Vec::new();
        while received_msg_ids.is_empty() {
            let evt = tokio::time::timeout(Duration::from_secs(5), stream_b.next())
                .await
                .expect("standard event timeout")
                .expect("standard stream ended")
                .expect("standard stream status ok");
            if evt.r#type == TOPIC_MESSAGE_RECEIVED {
                let p = struct_to_json(evt.payload.as_ref().expect("payload"));
                received_msg_ids.push(p["messageId"].as_str().expect("messageId").to_owned());
            }
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(50), stream_b.next())
                .await
                .is_err(),
            "legacy event must not leak when standard root wins"
        );
        assert_eq!(received_msg_ids, vec![id_std]);

        stop_b.cancel();
        core_b.shutdown.cancel();
        tokio::time::timeout(Duration::from_secs(2), forward_b)
            .await
            .expect("forward_b shutdown")
            .expect("forward_b join");
        cancel_b_legacy.cancel();
        cancel_b_std.cancel();
        tokio::time::timeout(Duration::from_secs(2), worker_b_legacy)
            .await
            .expect("worker_b_legacy shutdown")
            .expect("worker_b_legacy join")
            .expect("worker_b_legacy ok");
        tokio::time::timeout(Duration::from_secs(2), worker_b_std)
            .await
            .expect("worker_b_std shutdown")
            .expect("worker_b_std join")
            .expect("worker_b_std ok");
    }
}
