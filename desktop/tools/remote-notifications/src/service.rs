//! Per-data-root shared state, command execution (`execute`), background
//! reception service (`run`), and framed LE-u32 IPC control server.
//!
//! Preserves exact wire compatibility with `RemoteNotifications.Service`
//! (`ping`, `state`/`get_state`, `poll`, `inject`) and
//! `RemoteNotificationsServiceObserverModule` (`android-tools.notifications.*`).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{Notify, broadcast};
use tokio_util::sync::CancellationToken;

use crate::model::{
    BannerPreview, DEFAULT_PIPE_NAME, DEFAULT_POLL_INTERVAL_SECONDS, MODULE_ID, PRIMARY_ROUTE_ID,
    RemoteNotificationRecord, RemoteNotificationSettings, SERVICE_UNIT_ID, SeenIdRing, TOOL_ID,
    attach_quoted_request, build_error_summary_zh, command_descriptors, extract_label,
    format_timeline_text, is_chip_label, is_claude_task_notification, is_system_health_record,
    is_task_completed_record, is_visible_inbox_record, matches_search, normalize_toast_text,
    parse_activation_uri, parse_timestamp_epoch_ms, resolve_session_chain, sanitize_signature,
    session_display, split_quoted_request, strip_label_prefix,
};
use crate::notifications::{
    ActivationRegistrationPlan, DeliverySnapshot, DeliveryTracker, NotificationSink,
    register_windows_activation_opt_in,
};
use crate::poller::{
    HttpPoller, invalidate_handshake_cache, reset_connections_after_network_change,
};
use crate::settings::{
    LegacyRegistrySnapshot, SettingsStore, atomic_write_private, import_legacy_settings_file,
    private_key_status, read_windows_legacy_registry_opt_in,
};
use crate::store::{HistoryStore, find_record_by_id, resolve_waterline};

const MAX_FRAME_BYTES: usize = 1024 * 1024;
const FRAME_IO_TIMEOUT: Duration = Duration::from_secs(5);
const SERVICE_POLL_DEADLINE: Duration = Duration::from_secs(105);
const EVENT_CHANNEL_CAPACITY: usize = 256;
const HOST_OUTPUT_LIMIT_BYTES: usize = 3 * 1024 * 1024;
const STATE_PAYLOAD_BUDGET_BYTES: usize = HOST_OUTPUT_LIMIT_BYTES / 2;
const NEXT_OFFSET_RESERVE_BYTES: usize = 24;
const OVERSIZED_PREVIEW_MAX_BYTES: usize = 64 * 1024;
const OVERSIZED_PREVIEW_SUFFIX_COMPACT: &str = "…（内容较长，仅显示预览）";
const OVERSIZED_PREVIEW_SUFFIX: &str = "\n\n…（内容较长，仅显示预览）";
const OVERSIZED_PREVIEW_NOTICE: &str = "该条通知内容较长，此处仅显示预览。";

/// Asynchronous push event delivered to host subscribers when new records are
/// accepted, inbox history is cleared, or service connectivity transitions.
/// Never carries SSH private key material, key paths, or `sig=` query tokens.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NotificationEvent {
    pub module_id: String,
    pub event_seq: u64,
    pub event_type: String,
    pub timestamp_utc: String,
    pub payload: Value,
}

/// Item yielded by [`NotificationEventSubscription`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotificationEventItem {
    Event(NotificationEvent),
    Lagged(u64),
}

/// Zero-polling asynchronous subscription handle for newly received records and
/// service lifecycle transitions scoped to a single data root.
pub struct NotificationEventSubscription {
    rx: broadcast::Receiver<NotificationEvent>,
}

impl NotificationEventSubscription {
    /// Awaits the next event without polling. Returns `None` only if the
    /// underlying root state channel is permanently closed.
    pub async fn recv(&mut self) -> Option<NotificationEventItem> {
        match self.rx.recv().await {
            Ok(ev) => Some(NotificationEventItem::Event(ev)),
            Err(broadcast::error::RecvError::Lagged(skipped)) => {
                Some(NotificationEventItem::Lagged(skipped))
            }
            Err(broadcast::error::RecvError::Closed) => None,
        }
    }

    /// Awaits the next event until `cancel` is triggered.
    pub async fn recv_until(&mut self, cancel: &CancellationToken) -> Option<NotificationEventItem> {
        tokio::select! {
            _ = cancel.cancelled() => None,
            item = self.recv() => item,
        }
    }

    /// Non-blocking receive for tests or frame-local checks.
    pub fn try_recv(&mut self) -> Option<NotificationEventItem> {
        match self.rx.try_recv() {
            Ok(ev) => Some(NotificationEventItem::Event(ev)),
            Err(broadcast::error::TryRecvError::Lagged(skipped)) => {
                Some(NotificationEventItem::Lagged(skipped))
            }
            Err(broadcast::error::TryRecvError::Empty | broadcast::error::TryRecvError::Closed) => {
                None
            }
        }
    }
}

/// Subscribes the host to real-time notification events for `root`.
/// Calling this never starts polling, network I/O, or OS notification sinks.
pub fn subscribe_events(root: &Path) -> NotificationEventSubscription {
    let state = root_state(root);
    NotificationEventSubscription {
        rx: state.event_tx.subscribe(),
    }
}

/// Runtime options for `run_with_options` (used by tests to inject local sinks
/// and avoid binding global named pipes or Unix domain sockets).
#[derive(Default)]
pub struct ServiceOptions {
    pub control_endpoint: ControlEndpoint,
    pub sink: Option<Arc<dyn NotificationSink>>,
    pub heartbeat_file: Option<PathBuf>,
}

#[derive(Default)]
pub enum ControlEndpoint {
    /// Automatically resolve from `MPT_REMOTE_NOTIFICATIONS_SOCKET` / default path.
    #[default]
    Auto,
    /// Disable external IPC socket/pipe binding (useful in parallel unit tests).
    Disabled,
    /// Bind an explicit Unix socket path (ignored on Windows).
    UnixSocket(PathBuf),
    /// Bind an explicit Windows named pipe name (ignored on Unix).
    #[allow(dead_code)]
    NamedPipe(String),
}

struct WorkerStatus {
    service_active: bool,
    endpoint: String,
    connection_state: String,
    last_poll: String,
    last_error: String,
    latest: String,
    total_accepted: usize,
    total_shown: usize,
    last_fetched: usize,
    last_shown: usize,
    inject_count: usize,
    consecutive_failures: u32,
    poll_interval_seconds: u32,
    started_at: String,
    poll_revision: u64,
    waterline: String,
    waterline_stamp: Option<(Option<SystemTime>, u64)>,
    startup_backfill_pending: bool,
    unread_labels: HashSet<String>,
    observed_event_ids: HashSet<String>,
    event_seq: u64,
    last_service_fingerprint: String,
    health_check_sent: bool,
}

impl WorkerStatus {
    fn new() -> Self {
        Self {
            service_active: false,
            endpoint: String::new(),
            connection_state: "idle".to_owned(),
            last_poll: "never".to_owned(),
            last_error: "none".to_owned(),
            latest: "never".to_owned(),
            total_accepted: 0,
            total_shown: 0,
            last_fetched: 0,
            last_shown: 0,
            inject_count: 0,
            consecutive_failures: 0,
            poll_interval_seconds: DEFAULT_POLL_INTERVAL_SECONDS,
            started_at: now_utc_rfc3339(),
            poll_revision: 0,
            waterline: String::new(),
            waterline_stamp: None,
            startup_backfill_pending: true,
            unread_labels: HashSet::new(),
            observed_event_ids: HashSet::new(),
            event_seq: 0,
            last_service_fingerprint: String::new(),
            health_check_sent: false,
        }
    }

    fn next_poll_delay(&self) -> Duration {
        let base = u64::from(self.poll_interval_seconds.clamp(5, 3600));
        if cfg!(target_os = "macos") && self.consecutive_failures > 0 {
            let factor = 1u64 << self.consecutive_failures.min(4);
            Duration::from_secs(base.saturating_mul(factor).min(60).max(base))
        } else {
            Duration::from_secs(base)
        }
    }

    fn record_poll(
        &mut self,
        state: &str,
        error: &str,
        fetched: usize,
        accepted: usize,
        shown: usize,
    ) {
        self.poll_revision = self.poll_revision.saturating_add(1);
        if state == "ok" || state == "idle" {
            self.consecutive_failures = 0;
        } else {
            self.consecutive_failures = (self.consecutive_failures + 1).min(4);
        }
        self.connection_state = state.to_owned();
        self.last_error = if error.trim().is_empty() {
            "none".to_owned()
        } else {
            error.to_owned()
        };
        self.total_accepted += accepted;
        self.total_shown += shown;
        self.last_fetched = fetched;
        self.last_shown = shown;
        self.last_poll = now_local_display();
        if accepted > 0 {
            self.latest = self.last_poll.clone();
        }
    }

    fn record_inject(&mut self, shown: usize) {
        self.inject_count += 1;
        self.total_accepted += 1;
        self.total_shown += shown;
        self.last_fetched = 1;
        self.last_shown = shown;
        self.connection_state = "ok".to_owned();
        self.last_error = "none".to_owned();
        self.last_poll = now_local_display();
        self.latest = self.last_poll.clone();
        self.consecutive_failures = 0;
    }

    fn record_failure(&mut self, error: &str) {
        self.poll_revision = self.poll_revision.saturating_add(1);
        self.consecutive_failures = (self.consecutive_failures + 1).min(4);
        self.connection_state = "error".to_owned();
        self.last_error = if error.trim().is_empty() {
            "Unknown error".to_owned()
        } else {
            error.to_owned()
        };
        self.last_poll = now_local_display();
    }

    fn to_state_json(&self, delivery: &DeliverySnapshot) -> Value {
        json!({
            "pid": std::process::id(),
            "state": if self.service_active { "active" } else { "inactive" },
            "active": self.service_active,
            "endpoint": self.endpoint,
            "connectionState": self.connection_state,
            "lastPoll": self.last_poll,
            "lastError": self.last_error,
            "latest": self.latest,
            "totalAccepted": self.total_accepted,
            "totalShown": self.total_shown,
            "fetched": self.last_fetched,
            "shown": self.last_shown,
            "injectCount": self.inject_count,
            "pollIntervalSeconds": self.poll_interval_seconds,
            "startedAt": self.started_at,
            "notificationState": delivery.state,
            "notificationAuthorization": delivery.authorization,
            "notificationError": delivery.error,
            "lastNotificationAtUtc": delivery.last_delivered_at_utc,
            "lastNotificationMessageId": delivery.last_message_id,
        })
    }
}

struct RootState {
    root: PathBuf,
    settings: Arc<SettingsStore>,
    store: Arc<HistoryStore>,
    poll_gate: tokio::sync::Mutex<()>,
    reload_notify: Notify,
    event_tx: broadcast::Sender<NotificationEvent>,
    status: Mutex<WorkerStatus>,
    delivery: Mutex<Option<Arc<DeliveryTracker>>>,
}

impl RootState {
    fn new(root: PathBuf) -> Self {
        let settings = Arc::new(SettingsStore::for_root(&root));
        let store = Arc::new(HistoryStore::for_root(&root, Arc::clone(&settings)));
        let (event_tx, _) = broadcast::channel(EVENT_CHANNEL_CAPACITY);
        Self {
            root,
            settings,
            store,
            poll_gate: tokio::sync::Mutex::new(()),
            reload_notify: Notify::new(),
            event_tx,
            status: Mutex::new(WorkerStatus::new()),
            delivery: Mutex::new(None),
        }
    }

    fn emit_event(&self, event_type: &str, payload: Value) {
        let seq = {
            let mut st = self
                .status
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            st.event_seq = st.event_seq.saturating_add(1);
            st.event_seq
        };
        let _ = self.event_tx.send(NotificationEvent {
            module_id: MODULE_ID.to_owned(),
            event_seq: seq,
            event_type: event_type.to_owned(),
            timestamp_utc: now_utc_rfc3339(),
            payload,
        });
    }

    fn emit_message_received(&self, rec: &RemoteNotificationRecord) {
        let stable_id = rec.stable_id();
        let preview = BannerPreview::from_record(rec, &stable_id, false);
        let label = extract_label(&rec.message);
        let title = if preview.suppressed {
            label.clone()
        } else {
            preview.title.clone()
        };
        if let Ok(mut st) = self.status.lock() {
            st.observed_event_ids.insert(stable_id.clone());
        }
        self.emit_event(
            "message.received",
            json!({
                "messageId": stable_id,
                "title": title,
                "body": preview.body,
                "message": rec.message,
                "channel": rec.channel,
                "label": label,
                "icon": rec.icon,
                "sessionId": rec.session_id,
                "sessionName": rec.session_name,
                "sourceClient": rec.source_client,
                "timestamp": rec.timestamp,
                "serverTimestamp": rec.server_timestamp,
                "suppressed": preview.suppressed,
                "bannerState": preview.state,
                "launchUri": preview.launch_uri,
            }),
        );
    }

    fn emit_transport_transition_if_changed(&self) {
        let transition = {
            let mut st = self
                .status
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let clean_err = sanitize_signature(&st.last_error);
            let fingerprint = format!("{}|{}|{}", st.service_active, st.connection_state, clean_err);
            if fingerprint == st.last_service_fingerprint {
                None
            } else {
                st.last_service_fingerprint = fingerprint;
                let healthy = st.service_active
                    && matches!(
                        st.connection_state.as_str(),
                        "ok" | "idle" | "running" | "starting"
                    );
                Some((healthy, st.connection_state.clone(), clean_err))
            }
        };
        if let Some((healthy, conn_state, clean_err)) = transition {
            let event_type = if healthy {
                "server.connected"
            } else {
                "server.disconnected"
            };
            let message = if healthy {
                format!("同步状态 '{conn_state}'。")
            } else if clean_err == "none" || clean_err.is_empty() {
                format!("The service reported state '{conn_state}'.")
            } else {
                clean_err
            };
            self.emit_event(
                event_type,
                json!({
                    "title": "Remote notification synchronization",
                    "message": message,
                    "state": conn_state,
                }),
            );
        }
    }

    fn ensure_delivery(&self) -> Arc<DeliveryTracker> {
        if let Ok(guard) = self.delivery.lock()
            && let Some(existing) = guard.as_ref()
        {
            return Arc::clone(existing);
        }
        let created = DeliveryTracker::create_default(self.root.clone())
            .map(Arc::new)
            .unwrap_or_else(|_| {
                Arc::new(DeliveryTracker::new(
                    self.root.clone(),
                    Arc::new(crate::notifications::DisabledSink),
                ))
            });
        if let Ok(mut guard) = self.delivery.lock() {
            if let Some(existing) = guard.as_ref() {
                return Arc::clone(existing);
            }
            *guard = Some(Arc::clone(&created));
        }
        created
    }

    fn set_delivery(&self, tracker: Arc<DeliveryTracker>) {
        if let Ok(mut guard) = self.delivery.lock() {
            *guard = Some(tracker);
        }
    }

    fn delivery_snapshot(&self) -> DeliverySnapshot {
        if let Ok(guard) = self.delivery.lock()
            && let Some(tracker) = guard.as_ref()
        {
            return tracker.snapshot();
        }
        DeliveryTracker::load_persisted(&self.root)
    }

    fn notify_reload(&self) {
        // Inactive workers will load the latest config on entry. Queueing a
        // permit here would cause a duplicate poll immediately after backfill.
        if self.status.lock().is_ok_and(|s|s.service_active) {self.reload_notify.notify_one();}
    }
}

static ROOT_REGISTRY: OnceLock<Mutex<HashMap<PathBuf, Arc<RootState>>>> = OnceLock::new();

fn canonical_root_key(root: &Path) -> PathBuf {
    std::fs::canonicalize(root)
        .or_else(|_| std::path::absolute(root))
        .unwrap_or_else(|_| root.to_path_buf())
}

fn root_state(root: &Path) -> Arc<RootState> {
    let key = canonical_root_key(root);
    let registry = ROOT_REGISTRY.get_or_init(|| Mutex::new(HashMap::new()));
    let mut map = registry
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    Arc::clone(map.entry(key).or_insert_with(|| Arc::new(RootState::new(root.to_path_buf()))))
}

/// Drops cached in-memory state for `root` (primarily for test isolation after cleanup).
pub fn evict_root_state(root: &Path) {
    let key = canonical_root_key(root);
    if let Some(registry) = ROOT_REGISTRY.get()
        && let Ok(mut map) = registry.lock()
    {
        map.remove(&key);
    }
}

/// Public backend command entry point required by the MyPowerTools Rust host.
///
/// Uses `root = MPT_DATA_ROOT`. Never performs network calls during read-only
/// state/paint queries and never relies on a live desktop installation.
pub async fn execute(root: &Path, command: &str, args: Value) -> Result<Value> {
    let cmd = command.trim().to_ascii_lowercase();
    let state = root_state(root);

    match cmd.as_str() {
        "ping" => Ok(json!({ "pong": true })),

        "state" | "get_state" | "remote-notifications.state" => {
            let offset = parse_message_offset(&args)?;
            build_state_payload_at_offset(&state, offset)
        }

        "android-tools.notifications.open-inbox" => {
            let mut payload = build_state_payload(&state)?;
            if let Some(obj) = payload.as_object_mut() {
                obj.insert("toolId".into(), json!(TOOL_ID));
                obj.insert("routeId".into(), json!(PRIMARY_ROUTE_ID));
                obj.insert("action".into(), json!("navigate"));
            }
            Ok(payload)
        }

        "android-tools.notifications.server.check" => {
            // If an explicit external control endpoint is configured and no
            // in-process worker is active, query it; otherwise report local state.
            if !is_service_active(&state)
                && let Some(ext) = try_external_control_command("state", None).await
            {
                let mut payload = build_state_payload(&state)?;
                if let Some(obj) = payload.as_object_mut() {
                    obj.insert("externalService".into(), ext);
                }
                return Ok(payload);
            }
            build_state_payload(&state)
        }

        "android-tools.notifications.sync-now" | "poll" => {
            let cancel = CancellationToken::new();
            let poll_res = if !is_service_active(&state)
                && let Some(ext) = try_external_control_command("poll", None).await
            {
                ext
            } else {
                let _guard = state.poll_gate.lock().await;
                let res = run_one_poll_cycle(&state, &cancel, false).await;
                let delivery = state.delivery_snapshot();
                let st = state
                    .status
                    .lock()
                    .map(|g| g.to_state_json(&delivery))
                    .unwrap_or_else(|_| json!({}));
                json!({ "ok": res, "service": st })
            };
            let mut payload = build_state_payload(&state)?;
            if let Some(obj) = payload.as_object_mut() {
                obj.insert("pollResult".into(), poll_res);
            }
            Ok(payload)
        }

        "android-tools.notifications.inbox.summary" => {
            let snapshot = state
                .store
                .load()
                .map_err(|e| anyhow!(e))?;
            let latest_id = snapshot
                .messages_oldest_first
                .last()
                .map(|m| m.stable_id())
                .unwrap_or_default();
            Ok(json!({
                "messageCount": snapshot.messages_oldest_first.len(),
                "topicCount": snapshot.known_labels.len(),
                "selectedTopic": snapshot.filter_label.clone().unwrap_or_default(),
                "latestMessageId": latest_id,
                "dataDirectory": state.root.to_string_lossy(),
            }))
        }

        "android-tools.notifications.test-event" | "inject" => {
            let title = read_str_arg(&args, "title", "Remote Notifications test");
            let message = read_str_arg(
                &args,
                "message",
                "A production-path test notification was delivered.",
            );
            let cancel = CancellationToken::new();
            let injected = if !is_service_active(&state)
                && let Some(ext) = try_external_control_command(
                    "inject",
                    Some(json!({ "title": title, "message": message })),
                )
                .await
            {
                ext
            } else {
                let _guard = state.poll_gate.lock().await;
                inject_test_message(&state, &title, &message, &cancel)?
            };
            let mut payload = build_state_payload(&state)?;
            if let Some(obj) = payload.as_object_mut() {
                obj.insert("injectResult".into(), injected.clone());
                if let Some(in_obj) = injected.as_object() {
                    for (k, v) in in_obj {
                        obj.insert(k.clone(), v.clone());
                    }
                }
            }
            Ok(payload)
        }

        "remote-notifications.settings.get" => build_state_payload(&state),

        "remote-notifications.settings.save" => {
            let settings_val = args.get("settings").unwrap_or(&args);
            let parsed: RemoteNotificationSettings = serde_json::from_value(settings_val.clone())
                .context("Invalid remote notification settings payload.")?;
            let saved = state.settings.save(&parsed).map_err(|e| anyhow!(e))?;
            invalidate_handshake_cache();
            if let Ok(mut st) = state.status.lock() {
                st.poll_interval_seconds = saved.poll_interval_seconds;
                st.consecutive_failures = 0;
            }
            state.notify_reload();
            let mut payload = build_state_payload(&state)?;
            if let Some(obj) = payload.as_object_mut() {
                obj.insert("saved".into(), json!(true));
            }
            Ok(payload)
        }

        "remote-notifications.settings.reset" => {
            let to_default = args
                .get("toDefault")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if to_default {
                let saved = state
                    .settings
                    .save(&RemoteNotificationSettings::default())
                    .map_err(|e| anyhow!(e))?;
                invalidate_handshake_cache();
                if let Ok(mut st) = state.status.lock() {
                    st.poll_interval_seconds = saved.poll_interval_seconds;
                }
                state.notify_reload();
            }
            let mut payload = build_state_payload(&state)?;
            if let Some(obj) = payload.as_object_mut() {
                obj.insert("resetToDefault".into(), json!(to_default));
            }
            Ok(payload)
        }

        "remote-notifications.settings.test" => {
            let draft = if args.get("settings").is_some() || args.get("host").is_some() {
                let val = args.get("settings").unwrap_or(&args);
                serde_json::from_value::<RemoteNotificationSettings>(val.clone())
                    .context("Invalid remote notification settings draft.")?
            } else {
                state.settings.load_validation().map_err(|e| anyhow!(e))?
            };
            let validated = draft.validate().map_err(|e| anyhow!(e))?;
            let poller = HttpPoller::from_settings(&validated).map_err(|e| anyhow!(e))?;
            let started = Instant::now();
            let cancel = CancellationToken::new();
            let result = poller
                .test_once(&cancel)
                .await
                .ok_or_else(|| anyhow!("Connection test canceled."))?;
            let latency_ms = started.elapsed().as_millis() as u64;
            let test_json = json!({
                "ok": result.is_success(),
                "state": result.state,
                "error": result.error,
                "latencyMs": latency_ms,
                "fetched": result.notifications.len(),
                "endpoint": validated.endpoint(),
                "channel": validated.channel,
            });
            let mut payload = build_state_payload(&state)?;
            if let Some(obj) = payload.as_object_mut() {
                obj.insert("settingsTest".into(), test_json);
            }
            Ok(payload)
        }

        "remote-notifications.filter.set" => {
            let label = args
                .get("label")
                .or_else(|| args.get("filterLabel"))
                .and_then(Value::as_str);
            let normalized = label
                .map(str::trim)
                .filter(|s| !s.is_empty() && *s != crate::model::FILTER_ALL);
            state.store.save_filter(normalized).map_err(|e| anyhow!(e))?;
            if let Some(lbl) = normalized
                && let Ok(mut st) = state.status.lock()
            {
                st.unread_labels.remove(lbl);
            }
            build_state_payload(&state)
        }

        "remote-notifications.banner.set" => {
            let enabled = args
                .get("enabled")
                .or_else(|| args.get("keepWindowsBanners"))
                .and_then(Value::as_bool)
                .ok_or_else(|| anyhow!("Missing boolean field 'enabled'."))?;
            state
                .store
                .save_persistent_windows_toasts(enabled)
                .map_err(|e| anyhow!(e))?;
            state.notify_reload();
            build_state_payload(&state)
        }

        "remote-notifications.clear-prompt" => {
            let snapshot = state.store.load().map_err(|e| anyhow!(e))?;
            let count = snapshot
                .messages_oldest_first
                .iter()
                .filter(|m| !is_system_health_record(m))
                .count();
            Ok(json!({
                "required": true,
                "count": count,
                "title": "清空通知记录",
                "description": format!("确定删除全部 {count} 条已保存通知吗？此操作无法撤销。"),
            }))
        }

        "remote-notifications.messages.clear" => {
            let confirmed = args
                .get("confirm")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if !confirmed {
                bail!("Clearing notifications requires confirm=true.");
            }
            state.store.clear_messages().map_err(|e| anyhow!(e))?;
            if let Ok(mut st) = state.status.lock() {
                st.unread_labels.clear();
            }
            state.emit_event(
                "inbox.cleared",
                json!({
                    "title": "通知历史已清空",
                    "message": "本机保存的通知记录已删除。",
                }),
            );
            build_state_payload(&state)
        }

        "remote-notifications.messages.ack" => {
            let message_id = args
                .get("messageId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if !message_id.is_empty() {
                let snapshot = state.store.load().map_err(|e| anyhow!(e))?;
                if let Some(rec) = find_record_by_id(&snapshot.messages_oldest_first, message_id) {
                    let label = extract_label(&rec.message);
                    if let Ok(mut st) = state.status.lock() {
                        st.unread_labels.remove(&label);
                    }
                }
            }
            build_state_payload(&state)
        }

        "remote-notifications.messages.mark-visible-read" => {
            let labels: Option<Vec<String>> = args.get("labels").and_then(|v| {
                v.as_array().map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
            });
            if let Ok(mut st) = state.status.lock() {
                match labels {
                    Some(list) => {
                        for label in list {
                            st.unread_labels.remove(&label);
                        }
                    }
                    None => st.unread_labels.clear(),
                }
            }
            build_state_payload(&state)
        }

        "remote-notifications.message.detail" => {
            let message_id = args
                .get("messageId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let snapshot = state.store.load().map_err(|e| anyhow!(e))?;
            let rec = find_record_by_id(&snapshot.messages_oldest_first, message_id)
                .ok_or_else(|| anyhow!("Notification '{message_id}' was not found."))?;
            let label = extract_label(&rec.message);
            if let Ok(mut st) = state.status.lock() {
                st.unread_labels.remove(&label);
            }
            let detail = build_detail_json(&snapshot.messages_oldest_first, &rec);
            let mut payload = build_state_payload(&state)?;
            if let Some(obj) = payload.as_object_mut() {
                obj.insert("detail".into(), detail);
            }
            Ok(payload)
        }

        "remote-notifications.message.copy-text" => {
            let snapshot = state.store.load().map_err(|e| anyhow!(e))?;
            if let Some(message_id) = args.get("messageId").and_then(Value::as_str)
                && !message_id.trim().is_empty()
            {
                let rec = find_record_by_id(&snapshot.messages_oldest_first, message_id.trim())
                    .ok_or_else(|| anyhow!("Notification '{message_id}' was not found."))?;
                let field = args.get("field").and_then(Value::as_str).unwrap_or("message");
                let text = match field {
                    "sessionId" => rec.session_id,
                    "replyBody" => split_quoted_request(&rec.message).reply_body,
                    "quotedRequest" => split_quoted_request(&rec.message).quoted_request,
                    _ => rec.message,
                };
                return Ok(json!({ "text": text }));
            }

            let filter_label = args
                .get("filterLabel")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty() && *s != crate::model::FILTER_ALL);
            let query = args.get("searchQuery").and_then(Value::as_str).unwrap_or("");
            let search_all = args
                .get("searchAll")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let claude_only = args
                .get("claudeTaskOnly")
                .and_then(Value::as_bool)
                .unwrap_or(false);

            let filtered: Vec<RemoteNotificationRecord> = snapshot
                .messages_oldest_first
                .iter()
                .rev()
                .filter(|m| {
                    if is_system_health_record(m) {
                        return false;
                    }
                    if search_all && !query.trim().is_empty() {
                        return matches_search(m, query);
                    }
                    let is_task = is_claude_task_notification(m);
                    if claude_only {
                        return is_task && matches_search(m, query);
                    }
                    if is_task {
                        return false;
                    }
                    let lbl = extract_label(&m.message);
                    if let Some(f) = filter_label
                        && lbl != f
                    {
                        return false;
                    }
                    matches_search(m, query)
                })
                .cloned()
                .collect();
            Ok(json!({
                "text": format_timeline_text(&filtered),
                "count": filtered.len(),
            }))
        }

        "remote-notifications.activate" => {
            let message_id = args
                .get("launchUri")
                .or_else(|| args.get("activationUri"))
                .and_then(Value::as_str)
                .and_then(parse_activation_uri)
                .or_else(|| {
                    args.get("messageId")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                });
            let Some(msg_id) = message_id else {
                let mut payload = build_state_payload(&state)?;
                if let Some(obj) = payload.as_object_mut() {
                    obj.insert("activated".into(), json!(false));
                    obj.insert("reason".into(), json!("invalid-activation-uri"));
                }
                return Ok(payload);
            };
            let snapshot = state.store.load().map_err(|e| anyhow!(e))?;
            if let Some(rec) = find_record_by_id(&snapshot.messages_oldest_first, &msg_id) {
                let label = extract_label(&rec.message);
                if let Ok(mut st) = state.status.lock() {
                    st.unread_labels.remove(&label);
                }
                let detail = build_detail_json(&snapshot.messages_oldest_first, &rec);
                let mut payload = build_state_payload(&state)?;
                if let Some(obj) = payload.as_object_mut() {
                    obj.insert("activated".into(), json!(true));
                    obj.insert("messageId".into(), json!(msg_id));
                    obj.insert("detail".into(), detail);
                }
                return Ok(payload);
            }
            let mut payload = build_state_payload(&state)?;
            if let Some(obj) = payload.as_object_mut() {
                obj.insert("activated".into(), json!(false));
                obj.insert("messageId".into(), json!(msg_id));
                obj.insert("reason".into(), json!("not-found"));
            }
            Ok(payload)
        }

        "remote-notifications.status" => build_state_payload(&state),

        "remote-notifications.subscription.status" => build_state_payload(&state),

        "remote-notifications.commands.list" => Ok(json!({ "commands": command_descriptors() })),

        "remote-notifications.events.poll" => {
            let last_seq = args
                .get("lastEventSeq")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let snapshot = state.store.load().map_err(|e| anyhow!(e))?;
            let mut events = Vec::new();
            let delivery = state.delivery_snapshot();
            let settings_ok = state.settings.load_validation().is_ok();
            let status_json = build_module_status(&state, &snapshot, &delivery, settings_ok);
            let healthy = status_json["state"] == "running";

            if let Ok(mut st) = state.status.lock() {
                if st.event_seq < last_seq {
                    st.event_seq = last_seq;
                }
                if last_seq < 1 && !st.health_check_sent {
                    st.health_check_sent = true;
                    st.event_seq = st.event_seq.max(1);
                    events.push(json!({
                        "moduleId": MODULE_ID,
                        "eventSeq": st.event_seq,
                        "eventType": if healthy { "module.running" } else { "server.disconnected" },
                        "timestampUtc": now_utc_rfc3339(),
                        "payload": {
                            "title": "Remote Notifications",
                            "message": status_json["summary"],
                            "state": status_json["state"],
                        }
                    }));
                    for rec in &snapshot.messages_oldest_first {
                        st.observed_event_ids.insert(rec.stable_id());
                    }
                } else {
                    for rec in &snapshot.messages_oldest_first {
                        let id = rec.stable_id();
                        if !st.observed_event_ids.insert(id.clone())
                            || is_system_health_record(rec)
                            || !is_visible_inbox_record(rec)
                        {
                            continue;
                        }
                        st.event_seq += 1;
                        events.push(json!({
                            "moduleId": MODULE_ID,
                            "eventSeq": st.event_seq,
                            "eventType": "message.received",
                            "timestampUtc": now_utc_rfc3339(),
                            "payload": {
                                "title": extract_label(&rec.message),
                                "message": rec.message,
                                "messageId": id,
                                "channel": rec.channel,
                                "sessionId": rec.session_id,
                                "sourceClient": rec.source_client,
                            }
                        }));
                    }
                }

                let clean_err = sanitize_signature(&st.last_error);
                let fingerprint = format!(
                    "{}|{}|{}",
                    st.service_active, st.connection_state, clean_err
                );
                if fingerprint != st.last_service_fingerprint {
                    st.last_service_fingerprint = fingerprint;
                    if !st.service_active
                        || !matches!(
                            st.connection_state.as_str(),
                            "ok" | "idle" | "running" | "starting"
                        )
                    {
                        st.event_seq += 1;
                        events.push(json!({
                            "moduleId": MODULE_ID,
                            "eventSeq": st.event_seq,
                            "eventType": "server.disconnected",
                            "timestampUtc": now_utc_rfc3339(),
                            "payload": {
                                "title": "Remote notification synchronization",
                                "message": if clean_err == "none" {
                                    format!("The service reported state '{}'.", st.connection_state)
                                } else {
                                    clean_err
                                },
                                "state": st.connection_state,
                            }
                        }));
                    }
                }

                let current_seq = st.event_seq;
                return Ok(json!({
                    "lastEventSeq": current_seq,
                    "events": events,
                }));
            }
            Ok(json!({ "lastEventSeq": last_seq, "events": [] }))
        }

        "remote-notifications.banner.preview" => {
            let message = args
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let channel = args
                .get("channel")
                .and_then(Value::as_str)
                .unwrap_or(crate::model::DEFAULT_CHANNEL)
                .to_owned();
            let id = args
                .get("id")
                .or_else(|| args.get("messageId"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let source_client = args
                .get("sourceClient")
                .or_else(|| args.get("source_client"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let source_event_id = args
                .get("sourceEventId")
                .or_else(|| args.get("source_event_id"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let icon = args
                .get("icon")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let content_kind = args
                .get("contentKind")
                .or_else(|| args.get("content_kind"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let persistent = args
                .get("persistent")
                .or_else(|| args.get("keepWindowsBanners"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let rec = RemoteNotificationRecord {
                id: id.clone(),
                channel,
                message,
                icon,
                source_client,
                source_event_id,
                content_kind,
                ..Default::default()
            };
            let preview = BannerPreview::from_record(&rec, &id, persistent);
            Ok(json!({
                "published": false,
                "preview": preview,
            }))
        }

        "remote-notifications.settings.import-legacy" => {
            let overwrite = args
                .get("overwrite")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if let Some(src_str) = args.get("sourcePath").and_then(Value::as_str) {
                let src = crate::settings::expand_path(src_str).map_err(|e| anyhow!(e))?;
                let imported = import_legacy_settings_file(&src, &state.settings, overwrite)
                    .map_err(|e| anyhow!(e))?;
                if imported {
                    invalidate_handshake_cache();
                    state.notify_reload();
                }
                let mut payload = build_state_payload(&state)?;
                if let Some(obj) = payload.as_object_mut() {
                    obj.insert("importedSettings".into(), json!(imported));
                }
                return Ok(payload);
            }
            if let Some(reg_val) = args.get("registrySnapshot") {
                let snap: LegacyRegistrySnapshot = serde_json::from_value(reg_val.clone())
                    .context("Invalid legacy registry snapshot payload.")?;
                let report = state
                    .store
                    .import_legacy_registry_snapshot(&snap, overwrite)
                    .map_err(|e| anyhow!(e))?;
                if report.imported_settings {
                    state.notify_reload();
                }
                let mut payload = build_state_payload(&state)?;
                if let Some(obj) = payload.as_object_mut() {
                    obj.insert("importReport".into(), json!(report));
                }
                return Ok(payload);
            }
            if args
                .get("fromWindowsRegistry")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                let Some(snap) =
                    read_windows_legacy_registry_opt_in().map_err(|e| anyhow!(e))?
                else {
                    return Ok(json!({ "imported": false, "reason": "legacy-key-not-found" }));
                };
                let report = state
                    .store
                    .import_legacy_registry_snapshot(&snap, overwrite)
                    .map_err(|e| anyhow!(e))?;
                if report.imported_settings {
                    state.notify_reload();
                }
                let mut payload = build_state_payload(&state)?;
                if let Some(obj) = payload.as_object_mut() {
                    obj.insert("importReport".into(), json!(report));
                }
                return Ok(payload);
            }
            bail!(
                "Legacy import is opt-in and requires 'sourcePath', 'registrySnapshot', or 'fromWindowsRegistry=true'."
            );
        }

        "remote-notifications.activation.register" => {
            let dry_run = args
                .get("dryRun")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let exe = match args.get("executablePath").and_then(Value::as_str) {
                Some(raw) if !raw.trim().is_empty() => PathBuf::from(raw.trim()),
                _ => std::env::current_exe()
                    .map_err(|e| anyhow!("Executable path is unavailable: {e}"))?,
            };
            let programs_dir = args
                .get("startMenuProgramsDir")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(PathBuf::from);
            let plan = ActivationRegistrationPlan::for_executable(&exe, programs_dir.as_deref())
                .map_err(|e| anyhow!(e))?;
            if dry_run {
                return Ok(json!({
                    "registered": false,
                    "dryRun": true,
                    "plan": plan,
                }));
            }
            register_windows_activation_opt_in(&plan).map_err(|e| anyhow!(e))?;
            Ok(json!({
                "registered": true,
                "dryRun": false,
                "plan": plan,
            }))
        }

        "remote-notifications.notifications.probe" => {
            let tracker = state.ensure_delivery();
            let outcome = tracker.probe();
            Ok(json!({
                "ok": outcome.shown || outcome.state == "ready" || outcome.state == "recording",
                "state": outcome.state,
                "error": outcome.error,
                "authorization": tracker.snapshot().authorization,
            }))
        }

        _ => Err(anyhow!(
            "Command '{command}' is not implemented by Remote Notifications."
        )),
    }
}

/// Public background service entry point required by the MyPowerTools Rust host.
///
/// Serves unit `remote-notifications.service`. Uses per-`root` shared state,
/// avoids busy polling while idle, reloads settings immediately on notify, and
/// stops cleanly when `cancel` is triggered.
pub async fn run(root: PathBuf, unit: String, cancel: CancellationToken) -> Result<()> {
    if unit != SERVICE_UNIT_ID {
        bail!("Unknown service unit '{unit}'; expected '{SERVICE_UNIT_ID}'.");
    }
    let heartbeat = std::env::var_os("MPT_REMOTE_NOTIFICATIONS_HEARTBEAT_FILE")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    run_with_options(
        root,
        unit,
        cancel,
        ServiceOptions {
            control_endpoint: ControlEndpoint::Auto,
            sink: None,
            heartbeat_file: heartbeat,
        },
    )
    .await
}

/// Exclusive per-data-root worker owner lock matching `RemoteNotificationsServiceProcessGuard.cs`.
struct ServiceOwnerLock {
    file: std::fs::File,
}

impl ServiceOwnerLock {
    fn acquire(root: &Path) -> Result<Self> {
        let lock_path = root.join("remote-notifications.service.lock");
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .with_context(|| format!("Failed to open service lock {}", lock_path.display()))?;
        crate::settings::harden_private_permissions(&lock_path);
        match file.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => {
                bail!("Another Remote Notifications service worker already owns this data root.");
            }
            Err(std::fs::TryLockError::Error(e)) => {
                return Err(e).with_context(|| {
                    format!("Failed to acquire service lock {}", lock_path.display())
                });
            }
        }
        use std::io::Write;
        let owner = json!({
            "pid": std::process::id(),
            "startedAtUtc": now_utc_rfc3339(),
        });
        let _ = file.set_len(0);
        let _ = writeln!(file, "{owner}");
        let _ = file.sync_all();
        Ok(Self { file })
    }
}

impl Drop for ServiceOwnerLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

struct ServiceActiveGuard {
    state: Arc<RootState>,
    control_cancel: CancellationToken,
}

impl Drop for ServiceActiveGuard {
    fn drop(&mut self) {
        self.control_cancel.cancel();
        if let Ok(mut st) = self.state.status.lock() {
            st.service_active = false;
        }
    }
}

/// Configurable runner allowing tests to pass an isolated `RecordingSink` and
/// disable or customize the control socket path.
pub async fn run_with_options(
    root: PathBuf,
    unit: String,
    cancel: CancellationToken,
    options: ServiceOptions,
) -> Result<()> {
    if unit != SERVICE_UNIT_ID {
        bail!("Unknown service unit '{unit}'; expected '{SERVICE_UNIT_ID}'.");
    }

    std::fs::create_dir_all(&root)
        .with_context(|| format!("Failed to create data root {}", root.display()))?;
    let _owner_lock = ServiceOwnerLock::acquire(&root)?;
    let state = root_state(&root);

    let tracker = match options.sink {
        Some(sink) => {
            let t = Arc::new(DeliveryTracker::new(root.clone(), sink));
            state.set_delivery(Arc::clone(&t));
            t
        }
        None => state.ensure_delivery(),
    };
    let _ = tracker;

    let endpoint_label = match &options.control_endpoint {
        ControlEndpoint::Disabled => "in-process".to_owned(),
        ControlEndpoint::UnixSocket(p) => p.to_string_lossy().into_owned(),
        ControlEndpoint::NamedPipe(name) => name.clone(),
        ControlEndpoint::Auto => resolve_default_control_endpoint(),
    };

    {
        let mut st = state
            .status
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if st.service_active {
            bail!("Another Remote Notifications service worker is already active for this data root.");
        }
        st.service_active = true;
        st.endpoint = endpoint_label.clone();
        st.connection_state = "starting".to_owned();
        st.startup_backfill_pending = true;
    }

    let control_cancel = cancel.child_token();
    let _active_guard = ServiceActiveGuard {
        state: Arc::clone(&state),
        control_cancel: control_cancel.clone(),
    };
    let control_state = Arc::clone(&state);
    let control_task = match options.control_endpoint {
        ControlEndpoint::Disabled => None,
        #[cfg(not(unix))]
        ControlEndpoint::UnixSocket(_) => None,
        #[cfg(unix)]
        ControlEndpoint::UnixSocket(path) => Some(tokio::spawn(async move {
            let _ = serve_unix_control(path, control_state, control_cancel).await;
        })),
        ControlEndpoint::NamedPipe(name) => {
            #[cfg(windows)]
            {
                Some(tokio::spawn(async move {
                    let _ = serve_named_pipe_control(name, control_state, control_cancel).await;
                }))
            }
            #[cfg(not(windows))]
            {
                let _ = name;
                None
            }
        }
        ControlEndpoint::Auto => {
            #[cfg(windows)]
            {
                let pipe_name = endpoint_label.clone();
                Some(tokio::spawn(async move {
                    let _ = serve_named_pipe_control(pipe_name, control_state, control_cancel).await;
                }))
            }
            #[cfg(unix)]
            {
                let sock_path = PathBuf::from(&endpoint_label);
                Some(tokio::spawn(async move {
                    let _ = serve_unix_control(sock_path, control_state, control_cancel).await;
                }))
            }
            #[cfg(not(any(windows, unix)))]
            {
                None
            }
        }
    };

    while !cancel.is_cancelled() {
        let should_backfill = state
            .status
            .lock()
            .map(|st| st.startup_backfill_pending)
            .unwrap_or(false);

        let poll_ok = {
            let _guard = state.poll_gate.lock().await;
            if cancel.is_cancelled() {
                break;
            }
            run_one_poll_cycle(&state, &cancel, should_backfill).await
        };

        if poll_ok
            && let Ok(mut st) = state.status.lock()
        {
            st.startup_backfill_pending = false;
        }

        if cancel.is_cancelled() {
            break;
        }

        if !cfg!(target_os = "macos")
            && let Some(ref hb_path) = options.heartbeat_file
        {
            let line = format!("heartbeat pid={} ts={}\n", std::process::id(), now_utc_rfc3339());
            let _ = atomic_write_private(hb_path, line.as_bytes());
        }

        let delay = state
            .status
            .lock()
            .map(|st| st.next_poll_delay())
            .unwrap_or(Duration::from_secs(u64::from(DEFAULT_POLL_INTERVAL_SECONDS)));

        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = state.reload_notify.notified() => {
                invalidate_handshake_cache();
                reset_connections_after_network_change();
            }
            _ = tokio::time::sleep(delay) => {}
        }
    }

    _active_guard.control_cancel.cancel();
    if let Ok(mut st) = state.status.lock() {
        st.service_active = false;
    }
    if let Some(handle) = control_task {
        let _ = handle.await;
    }
    Ok(())
}

/// Runs a single poll cycle (matching `RemoteNotifications.Service/Program.cs`).
async fn run_one_poll_cycle(
    state: &RootState,
    cancel: &CancellationToken,
    startup_backfill: bool,
) -> bool {
    let settings = match state.settings.load_validation() {
        Ok(s) => s,
        Err(err) => {
            if let Ok(mut st) = state.status.lock() {
                st.record_failure(&err);
            }
            return false;
        }
    };

    if let Ok(mut st) = state.status.lock() {
        st.poll_interval_seconds = settings.poll_interval_seconds;
    }

    let poller = match HttpPoller::from_settings(&settings) {
        Ok(p) => p,
        Err(err) => {
            if let Ok(mut st) = state.status.lock() {
                st.record_failure(&err);
            }
            return false;
        }
    };

    let snapshot = match state.store.load() {
        Ok(s) => s,
        Err(err) => {
            if let Ok(mut st) = state.status.lock() {
                st.record_failure(&err);
            }
            return false;
        }
    };

    let current_stamp = state.store.stamp();
    let persisted_waterline = {
        let mut st = state
            .status
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if st.waterline_stamp != current_stamp || st.waterline_stamp.is_none() {
            st.waterline = resolve_waterline(&snapshot.messages_oldest_first);
            st.waterline_stamp = current_stamp;
        }
        st.waterline.clone()
    };

    let perform_backfill = startup_backfill && persisted_waterline.trim().is_empty();
    let since = if perform_backfill {
        ""
    } else {
        persisted_waterline.as_str()
    };
    let limit = if perform_backfill {
        Some(crate::model::MAXIMUM_MESSAGES)
    } else {
        None
    };

    let Some(pull) = poller.pull(since, limit, cancel).await else {
        return false;
    };

    let now_limit_ms = chrono::Utc::now().timestamp_millis() + 2 * 60 * 1000;
    let mut sane: Vec<RemoteNotificationRecord> = pull
        .notifications
        .iter()
        .filter(|m| {
            parse_timestamp_epoch_ms(m.sort_timestamp()).is_some_and(|ms| ms <= now_limit_ms)
        })
        .cloned()
        .collect();
    sane.sort_by_key(|m| parse_timestamp_epoch_ms(m.sort_timestamp()).unwrap_or(i64::MIN));

    if !pull.is_success() || sane.is_empty() {
        if let Ok(mut st) = state.status.lock() {
            st.record_poll(&pull.state, &pull.error, pull.notifications.len(), 0, 0);
        }
        state.emit_transport_transition_if_changed();
        return pull.is_success();
    }

    // Only advance the persisted cursor from trustworthy server timestamps (never client timestamp).
    let candidate_waterline = resolve_waterline(&sane);
    if !candidate_waterline.is_empty()
        && let Ok(mut st) = state.status.lock()
    {
        let cur_ms = parse_timestamp_epoch_ms(&st.waterline).unwrap_or(i64::MIN);
        let next_ms = parse_timestamp_epoch_ms(&candidate_waterline).unwrap_or(i64::MIN);
        if next_ms > cur_ms {
            st.waterline = candidate_waterline.clone();
        }
    }

    let mut seen = SeenIdRing::new(
        snapshot.seen_message_ids.iter().cloned(),
        crate::model::MAXIMUM_SEEN_MESSAGE_IDS,
    );
    for existing in &snapshot.messages_oldest_first {
        let s_id = existing.stable_id();
        let f_id = existing.fallback_id();
        seen.remember(&s_id);
        seen.remember(&f_id);
        if let Some(sem) = existing.claude_semantic_event_key() {
            seen.remember(&sem);
        }
    }

    let mut accepted = Vec::new();
    for notification in &sane {
        let s_id = notification.stable_id();
        let f_id = notification.fallback_id();
        let is_new = match notification.claude_semantic_event_key() {
            Some(sem) => seen.try_accept(&[&s_id, &f_id, &sem]),
            None => seen.try_accept(&[&s_id, &f_id]),
        };
        if is_new {
            accepted.push(notification.clone());
        }
    }

    if accepted.is_empty() {
        if let Ok(mut st) = state.status.lock() {
            st.record_poll(&pull.state, &pull.error, pull.notifications.len(), 0, 0);
        }
        state.emit_transport_transition_if_changed();
        return true;
    }

    if let Err(err) = state
        .store
        .apply_accepted_batch(&accepted, &seen.oldest_first())
    {
        if let Ok(mut st) = state.status.lock() {
            st.record_failure(&err);
        }
        state.emit_transport_transition_if_changed();
        return false;
    }

    // Track newly accepted visible non-health labels as unread and sync waterline stamp.
    if let Ok(mut st) = state.status.lock() {
        for rec in &accepted {
            if !is_system_health_record(rec)
                && is_visible_inbox_record(rec)
                && !is_task_completed_record(rec)
            {
                let label = extract_label(&rec.message);
                if label != crate::model::UNLABELED {
                    st.unread_labels.insert(label);
                }
            }
            if perform_backfill {
                st.observed_event_ids.insert(rec.stable_id());
            }
        }
        st.waterline_stamp = state.store.stamp();
    }

    let shown = if perform_backfill {
        0
    } else {
        let tracker = state.ensure_delivery();
        tracker.dispatch_banners(&accepted, settings.keep_windows_banners, cancel)
    };

    if let Ok(mut st) = state.status.lock() {
        st.record_poll(
            &pull.state,
            &pull.error,
            pull.notifications.len(),
            accepted.len(),
            shown,
        );
    }

    if perform_backfill {
        state.emit_event(
            "backfill.completed",
            json!({
                "count": accepted.len(),
            }),
        );
    } else {
        for rec in &accepted {
            if is_system_health_record(rec)
                || !is_visible_inbox_record(rec)
                || is_task_completed_record(rec)
            {
                continue;
            }
            state.emit_message_received(rec);
        }
    }
    state.emit_transport_transition_if_changed();
    true
}

fn inject_test_message(
    state: &RootState,
    title: &str,
    message: &str,
    cancel: &CancellationToken,
) -> Result<Value> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);

    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let now_ns = chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0);
    let id_bytes = (now_ns as u64 ^ seq.wrapping_mul(0x9e37_79b9_7f4a_7c15)).to_be_bytes();
    let suffix = crate::model::encode_hex_lower(&id_bytes[..4]);
    let mut clean_title = normalize_toast_text(title, 80).replace(['[', ']'], "");
    if clean_title.trim().is_empty() {
        clean_title = "Remote Notifications test".to_owned();
    }
    let now_iso = now_utc_rfc3339();
    let record = RemoteNotificationRecord {
        id: format!("test-inject-{suffix}"),
        channel: "default".to_owned(),
        message: format!("[{clean_title}] {message}"),
        icon: "info".to_owned(),
        timestamp: now_iso,
        // Keep server_timestamp empty so local injects never advance the remote server cursor.
        server_timestamp: String::new(),
        ..Default::default()
    };

    let snapshot = state.store.load().map_err(|e| anyhow!(e))?;
    let mut seen = SeenIdRing::new(
        snapshot.seen_message_ids.iter().cloned(),
        crate::model::MAXIMUM_SEEN_MESSAGE_IDS,
    );
    for existing in &snapshot.messages_oldest_first {
        let es = existing.stable_id();
        let ef = existing.fallback_id();
        seen.remember(&es);
        seen.remember(&ef);
    }
    let s_id = record.stable_id();
    let f_id = record.fallback_id();
    if !seen.try_accept(&[&s_id, &f_id]) {
        return Ok(json!({ "injected": false, "reason": "duplicate" }));
    }

    let merged = state
        .store
        .apply_accepted_batch(&[record.clone()], &seen.oldest_first())
        .map_err(|e| anyhow!(e))?;

    let tracker = state.ensure_delivery();
    let shown = tracker.dispatch_banners(&[record.clone()], false, cancel);

    if let Ok(mut st) = state.status.lock() {
        st.unread_labels.insert(clean_title);
        st.record_inject(shown);
    }
    state.emit_message_received(&record);

    Ok(json!({
        "injected": true,
        "messageId": s_id,
        "historyCount": merged.len(),
        "shown": shown,
    }))
}

fn is_service_active(state: &RootState) -> bool {
    state
        .status
        .lock()
        .map(|st| st.service_active)
        .unwrap_or(false)
}

fn parse_message_offset(args: &Value) -> Result<usize> {
    match args.get("messageOffset") {
        None | Some(Value::Null) => Ok(0),
        Some(Value::Number(n)) => {
            let raw = n
                .as_u64()
                .ok_or_else(|| anyhow!("Invalid integer argument 'messageOffset'."))?;
            Ok(usize::try_from(raw).unwrap_or(usize::MAX))
        }
        Some(_) => bail!("Invalid integer argument 'messageOffset'."),
    }
}

struct ByteCounter(usize);

impl std::io::Write for ByteCounter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 = self.0.saturating_add(buf.len());
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn json_byte_len(value: &Value) -> Result<usize> {
    let mut counter = ByteCounter(0);
    serde_json::to_writer(&mut counter, value)?;
    Ok(counter.0)
}

fn json_escaped_str_len(s: &str) -> usize {
    let mut total = 2usize;
    for b in s.bytes() {
        total = total.saturating_add(match b {
            b'"' | b'\\' | b'\x08' | b'\x0c' | b'\n' | b'\r' | b'\t' => 2,
            0x00..=0x1f => 6,
            _ => 1,
        });
    }
    total
}

fn json_escaped_str_len_exceeds(s: &str, limit: usize) -> bool {
    let mut total = 2usize;
    if total > limit {
        return true;
    }
    for b in s.bytes() {
        total = total.saturating_add(match b {
            b'"' | b'\\' | b'\x08' | b'\x0c' | b'\n' | b'\r' | b'\t' => 2,
            0x00..=0x1f => 6,
            _ => 1,
        });
        if total > limit {
            return true;
        }
    }
    false
}

fn record_metadata_len(rec: &RemoteNotificationRecord) -> usize {
    rec.id
        .len()
        .saturating_add(rec.channel.len())
        .saturating_add(rec.icon.len())
        .saturating_add(rec.timestamp.len())
        .saturating_add(rec.server_timestamp.len())
        .saturating_add(rec.session_id.len())
        .saturating_add(rec.session_name.len())
        .saturating_add(rec.source_client.len())
        .saturating_add(rec.source_event_id.len())
        .saturating_add(rec.source_message_id.len())
        .saturating_add(rec.content_kind.len())
        .saturating_add(rec.stop_reason.len())
}

fn extract_label_slice(message: &str) -> &str {
    let bytes = message.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'[' {
            let is_line_start = i == 0 || bytes[i - 1] == b'\n' || bytes[i - 1] == b'\r';
            if is_line_start
                && let Some(rel_close) = message[i + 1..].find(']')
                && rel_close > 0
            {
                return &message[i + 1..i + 1 + rel_close];
            }
        }
        i += 1;
    }
    crate::model::UNLABELED
}

fn truncate_utf8_for_json_budget(s: &str, max_json_bytes: usize) -> (&str, bool) {
    let mut used = 0usize;
    let mut end = 0usize;
    for (idx, ch) in s.char_indices() {
        let esc_len = match ch {
            '"' | '\\' | '\x08' | '\x0c' | '\n' | '\r' | '\t' => 2,
            '\0'..='\x1f' => 6,
            _ => ch.len_utf8(),
        };
        if used.saturating_add(esc_len) > max_json_bytes {
            return (&s[..end], true);
        }
        used += esc_len;
        end = idx + ch.len_utf8();
    }
    (s, false)
}

fn truncate_owned_for_json(s: &str, max_json_bytes: usize) -> String {
    let (prefix, _cut) = truncate_utf8_for_json_budget(s, max_json_bytes);
    prefix.to_owned()
}

fn build_state_payload(state: &RootState) -> Result<Value> {
    build_state_payload_at_offset(state, 0)
}

fn build_state_payload_at_offset(state: &RootState, message_offset: usize) -> Result<Value> {
    let settings_validation = state.settings.load_validation();
    let (settings, settings_valid, settings_error) = match settings_validation {
        Ok(s) => (s, true, String::new()),
        Err(err) => (RemoteNotificationSettings::default(), false, err),
    };
    let (key_exists, _expanded_key, key_status) = private_key_status(&settings);
    let snapshot = state.store.load().map_err(|e| anyhow!(e))?;
    let delivery = state.delivery_snapshot();

    let (service_json, unread_labels) = {
        let mut st = state
            .status
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        st.poll_interval_seconds = settings.poll_interval_seconds;
        let json_val = st.to_state_json(&delivery);
        let mut unread: Vec<String> = st.unread_labels.iter().cloned().collect();
        unread.sort();
        (json_val, unread)
    };

    let unread_set: HashSet<&str> = unread_labels.iter().map(String::as_str).collect();
    let mut latest_health: Option<&RemoteNotificationRecord> = None;
    for rec in &snapshot.messages_oldest_first {
        if is_system_health_record(rec) {
            let cur_ms = parse_timestamp_epoch_ms(rec.sort_timestamp()).unwrap_or(i64::MIN);
            let prev_ms = latest_health
                .and_then(|p| parse_timestamp_epoch_ms(p.sort_timestamp()))
                .unwrap_or(i64::MIN);
            if latest_health.is_none() || cur_ms >= prev_ms {
                latest_health = Some(rec);
            }
        }
    }

    let message_total = snapshot.messages_oldest_first.len();
    let effective_offset = message_offset.min(message_total);

    let chip_labels: Vec<String> = snapshot
        .known_labels
        .iter()
        .filter(|l| is_chip_label(l))
        .cloned()
        .collect();

    let latest_id = snapshot
        .messages_oldest_first
        .last()
        .map(|m| m.stable_id())
        .unwrap_or_default();

    let inbox_count = snapshot
        .messages_oldest_first
        .iter()
        .filter(|m| !is_system_health_record(m))
        .count();

    let waterline = resolve_waterline(&snapshot.messages_oldest_first);
    let status_json = build_module_status(state, &snapshot, &delivery, settings_valid);

    let system_health_json = latest_health.map(|h| {
        let recovered = h.message.contains("健康恢复");
        if json_escaped_str_len_exceeds(&h.message, OVERSIZED_PREVIEW_MAX_BYTES) {
            let suffix_bytes = json_escaped_str_len(OVERSIZED_PREVIEW_SUFFIX);
            let (prefix, _cut) = truncate_utf8_for_json_budget(
                &h.message,
                OVERSIZED_PREVIEW_MAX_BYTES.saturating_sub(suffix_bytes),
            );
            let suffix = if prefix.is_empty() {
                OVERSIZED_PREVIEW_SUFFIX_COMPACT
            } else {
                OVERSIZED_PREVIEW_SUFFIX
            };
            json!({
                "message": format!("{prefix}{suffix}"),
                "recovered": recovered,
                "timestamp": h.sort_timestamp(),
                "truncated": true,
                "originalMessageBytes": h.message.len(),
            })
        } else {
            json!({
                "message": h.message,
                "recovered": recovered,
                "timestamp": h.sort_timestamp(),
            })
        }
    });

    let mut payload = json!({
        "toolId": TOOL_ID,
        "moduleId": MODULE_ID,
        "dataDirectory": state.root.to_string_lossy(),
        "messages": [],
        "messageOffset": effective_offset,
        "nextMessageOffset": Value::Null,
        "messageTotal": message_total,
        "knownLabels": snapshot.known_labels,
        "chipLabels": chip_labels,
        "filterLabel": snapshot.filter_label,
        "unreadLabels": unread_labels,
        "keepWindowsBanners": settings.keep_windows_banners,
        "systemHealth": system_health_json,
        "settings": settings,
        "settingsValid": settings_valid,
        "settingsError": settings_error,
        "privateKeyExists": key_exists,
        "privateKeyStatus": key_status,
        "service": service_json,
        "delivery": {
            "state": delivery.state,
            "authorization": delivery.authorization,
            "error": delivery.error,
            "lastDeliveredAtUtc": delivery.last_delivered_at_utc,
            "lastMessageId": delivery.last_message_id,
        },
        "inboxSummary": {
            "messageCount": inbox_count,
            "topicCount": snapshot.known_labels.len(),
            "selectedTopic": snapshot.filter_label.clone().unwrap_or_default(),
            "latestMessageId": latest_id,
            "dataDirectory": state.root.to_string_lossy(),
        },
        "subscription": {
            "endpoint": settings.endpoint(),
            "channel": settings.channel,
            "pollIntervalSeconds": settings.poll_interval_seconds,
            "waterline": waterline,
            "seenCount": snapshot.seen_message_ids.len(),
            "historyCount": message_total,
            "serviceActive": is_service_active(state),
        },
        "status": status_json,
        "commands": command_descriptors(),
    });

    let base_bytes = json_byte_len(&payload)?;
    let reserved = base_bytes.saturating_add(NEXT_OFFSET_RESERVE_BYTES);
    let remaining = STATE_PAYLOAD_BUDGET_BYTES.saturating_sub(reserved);
    let mut messages_json = Vec::new();
    let mut messages_bytes = 0usize;

    if effective_offset < message_total {
        for rec in snapshot
            .messages_oldest_first
            .iter()
            .rev()
            .skip(effective_offset)
        {
            let sep_bytes = usize::from(!messages_json.is_empty());
            let avail = remaining.saturating_sub(messages_bytes.saturating_add(sep_bytes));
            let exceeds_avail = json_escaped_str_len_exceeds(&rec.message, avail)
                || record_metadata_len(rec) > avail;

            if !messages_json.is_empty() && (exceeds_avail || rec.message.len() > avail / 2) {
                break;
            }

            let (item_val, item_bytes) = if exceeds_avail
                || (messages_json.is_empty()
                    && json_escaped_str_len_exceeds(&rec.message, avail / 2)
                    && rec.message.trim().len() > avail / 2)
            {
                let preview = build_oversized_preview_json(rec, &unread_set, avail);
                let bytes = json_byte_len(&preview)?;
                (preview, bytes)
            } else {
                let enriched = enrich_record_json(rec, &unread_set);
                let bytes = json_byte_len(&enriched)?;
                if bytes <= avail {
                    (enriched, bytes)
                } else if !messages_json.is_empty() {
                    break;
                } else {
                    let preview = build_oversized_preview_json(rec, &unread_set, avail);
                    let pbytes = json_byte_len(&preview)?;
                    (preview, pbytes)
                }
            };

            messages_bytes = messages_bytes.saturating_add(sep_bytes.saturating_add(item_bytes));
            messages_json.push(item_val);
        }
    }

    let next_offset = effective_offset.saturating_add(messages_json.len());
    let next_message_offset = (next_offset < message_total).then_some(next_offset);
    if let Some(obj) = payload.as_object_mut() {
        obj.insert("messages".into(), Value::Array(messages_json));
        obj.insert("nextMessageOffset".into(), json!(next_message_offset));
    }

    Ok(payload)
}

fn build_oversized_preview_json(
    rec: &RemoteNotificationRecord,
    unread: &HashSet<&str>,
    budget: usize,
) -> Value {
    let stable_id = rec.stable_id();
    let fallback_id = rec.fallback_id();
    let label_raw = extract_label_slice(&rec.message);
    let is_unread = unread.contains(label_raw);
    let is_claude_task = label_raw == crate::model::CLAUDE_TASK_LABEL;
    let is_system_health = is_system_health_record(rec);
    let epoch_ms = parse_timestamp_epoch_ms(rec.sort_timestamp());
    let has_custom_channel = !rec.channel.trim().is_empty() && rec.channel != "default";

    let text_budget = (budget / 6).min(OVERSIZED_PREVIEW_MAX_BYTES);
    let meta_field_budget = (budget / 24).clamp(64, 4 * 1024);

    let label = truncate_owned_for_json(label_raw, meta_field_budget.min(512));
    let channel = truncate_owned_for_json(&rec.channel, meta_field_budget);
    let icon = truncate_owned_for_json(&rec.icon, meta_field_budget.min(256));
    let timestamp = truncate_owned_for_json(&rec.timestamp, meta_field_budget.min(256));
    let server_timestamp =
        truncate_owned_for_json(&rec.server_timestamp, meta_field_budget.min(256));
    let session_id = truncate_owned_for_json(&rec.session_id, meta_field_budget);
    let session_name = truncate_owned_for_json(&rec.session_name, meta_field_budget);
    let session_display_text = if rec.session_name.len() <= meta_field_budget
        && rec.session_id.len() <= meta_field_budget
    {
        truncate_owned_for_json(&session_display(rec), meta_field_budget)
    } else if !session_name.trim().is_empty() {
        session_name.clone()
    } else {
        session_id.clone()
    };
    let source_client = truncate_owned_for_json(&rec.source_client, meta_field_budget);
    let source_event_id = truncate_owned_for_json(&rec.source_event_id, meta_field_budget);
    let source_message_id = truncate_owned_for_json(&rec.source_message_id, meta_field_budget);
    let content_kind = truncate_owned_for_json(&rec.content_kind, meta_field_budget.min(256));
    let stop_reason = truncate_owned_for_json(&rec.stop_reason, meta_field_budget.min(256));

    let suffix_json_bytes = json_escaped_str_len(OVERSIZED_PREVIEW_SUFFIX);
    let prefix_budget = text_budget.saturating_sub(suffix_json_bytes);
    let (raw_prefix, _cut) = truncate_utf8_for_json_budget(&rec.message, prefix_budget);
    let msg_suffix = if raw_prefix.is_empty() {
        OVERSIZED_PREVIEW_SUFFIX_COMPACT
    } else {
        OVERSIZED_PREVIEW_SUFFIX
    };
    let preview_message = format!("{raw_prefix}{msg_suffix}");

    let body_slice = if label_raw != crate::model::UNLABELED {
        raw_prefix
            .strip_prefix('[')
            .and_then(|rest| rest.strip_prefix(label_raw))
            .and_then(|rest| rest.strip_prefix(']'))
            .map(str::trim_start)
            .unwrap_or(raw_prefix)
    } else {
        raw_prefix
    };
    let body_suffix = if body_slice.is_empty() {
        OVERSIZED_PREVIEW_SUFFIX_COMPACT
    } else {
        OVERSIZED_PREVIEW_SUFFIX
    };
    let preview_body = format!("{body_slice}{body_suffix}");

    let mut obj = json!({
        "id": rec.id,
        "stableId": stable_id,
        "fallbackId": fallback_id,
        "channel": channel,
        "hasCustomChannel": has_custom_channel,
        "label": label,
        "message": preview_message,
        "displayMessage": preview_body.as_str(),
        "bodyWithoutLabel": preview_body.as_str(),
        "replyBody": preview_body.as_str(),
        "quotedRequest": "",
        "icon": icon,
        "timestamp": timestamp,
        "serverTimestamp": server_timestamp,
        "epochMs": epoch_ms,
        "sessionId": session_id,
        "sessionName": session_name,
        "sessionDisplay": session_display_text,
        "sourceClient": source_client,
        "sourceEventId": source_event_id,
        "sourceMessageId": source_message_id,
        "contentKind": content_kind,
        "stopReason": stop_reason,
        "isClaudeTask": is_claude_task,
        "isSystemHealth": is_system_health,
        "isUnread": is_unread,
        "isPreview": true,
        "truncated": true,
        "originalMessageBytes": rec.message.len(),
        "previewNotice": OVERSIZED_PREVIEW_NOTICE,
    });

    if json_byte_len(&obj).is_ok_and(|len| len > budget) {
        let id_budget = (budget / 4).clamp(64, 4 * 1024);
        let (id_trunc, id_was_cut) = truncate_utf8_for_json_budget(&rec.id, id_budget);
        if id_was_cut && let Some(map) = obj.as_object_mut() {
            map.insert("id".into(), json!(id_trunc));
            map.insert("stableId".into(), json!(id_trunc));
            map.insert("idTruncated".into(), json!(true));
        }
    }

    obj
}

fn enrich_record_json(rec: &RemoteNotificationRecord, unread: &HashSet<&str>) -> Value {
    let stable_id = rec.stable_id();
    let fallback_id = rec.fallback_id();
    let label = extract_label(&rec.message);
    let parts = split_quoted_request(&rec.message);
    let body_without_label = strip_label_prefix(&parts.reply_body);
    let display_message = attach_quoted_request(body_without_label, &parts.quoted_request);
    let epoch_ms = parse_timestamp_epoch_ms(rec.sort_timestamp());
    let has_custom_channel = !rec.channel.trim().is_empty() && rec.channel != "default";
    json!({
        "id": rec.id,
        "stableId": stable_id,
        "fallbackId": fallback_id,
        "channel": rec.channel,
        "hasCustomChannel": has_custom_channel,
        "label": label,
        "message": rec.message,
        "displayMessage": display_message,
        "bodyWithoutLabel": body_without_label,
        "replyBody": parts.reply_body,
        "quotedRequest": parts.quoted_request,
        "icon": rec.icon,
        "timestamp": rec.timestamp,
        "serverTimestamp": rec.server_timestamp,
        "epochMs": epoch_ms,
        "sessionId": rec.session_id,
        "sessionName": rec.session_name,
        "sessionDisplay": session_display(rec),
        "sourceClient": rec.source_client,
        "sourceEventId": rec.source_event_id,
        "sourceMessageId": rec.source_message_id,
        "contentKind": rec.content_kind,
        "stopReason": rec.stop_reason,
        "isClaudeTask": is_claude_task_notification(rec),
        "isSystemHealth": is_system_health_record(rec),
        "isUnread": unread.contains(label.as_str()),
    })
}

fn build_detail_json(
    messages_oldest_first: &[RemoteNotificationRecord],
    rec: &RemoteNotificationRecord,
) -> Value {
    let unread = HashSet::new();
    let mut base = enrich_record_json(rec, &unread);
    let chain = resolve_session_chain(messages_oldest_first, rec);
    if let Some(obj) = base.as_object_mut() {
        obj.insert("sessionChain".into(), json!(chain));
    }
    base
}

fn build_module_status(
    state: &RootState,
    snapshot: &crate::model::RemoteNotificationsSnapshot,
    delivery: &DeliverySnapshot,
    settings_valid: bool,
) -> Value {
    let settings = state.settings.load();
    let (key_ok, _, _) = private_key_status(&settings);
    let (active, endpoint, conn_state, last_poll, last_error) = state
        .status
        .lock()
        .map(|st| {
            (
                st.service_active,
                st.endpoint.clone(),
                st.connection_state.clone(),
                st.last_poll.clone(),
                st.last_error.clone(),
            )
        })
        .unwrap_or_default();

    let poll_ok = active && matches!(conn_state.as_str(), "ok" | "idle" | "running");
    let delivery_ok = !matches!(
        delivery.state.as_str(),
        "error" | "permission-denied" | "delivery-failed"
    );
    let healthy = poll_ok && key_ok && settings_valid && delivery_ok;

    let checks = json!([
        {
            "id": "notification.service",
            "title": "后台通知服务",
            "healthy": active,
            "detail": if active {
                format!("服务单元 '{SERVICE_UNIT_ID}' 已就绪 ({endpoint})。")
            } else {
                "后台通知服务当前未运行。".to_owned()
            }
        },
        {
            "id": "notification.poll",
            "title": "签名远程拉取",
            "healthy": poll_ok,
            "detail": format!("连接状态：{conn_state}；上次同步：{last_poll}。")
        },
        {
            "id": "notification.secret",
            "title": "SSH 请求签名",
            "healthy": key_ok && settings_valid,
            "detail": if key_ok {
                format!("已配置 Ed25519 私钥路径：{}", settings.private_key_path)
            } else {
                format!("未找到签名私钥：{}", settings.private_key_path)
            }
        },
        {
            "id": "notification.delivery",
            "title": "桌面通知投递",
            "healthy": delivery_ok,
            "detail": format!("状态 '{}'，授权 '{}'。{}", delivery.state, delivery.authorization, delivery.error)
        },
        {
            "id": "notification.history",
            "title": "本地历史存储",
            "healthy": true,
            "detail": format!("已持久化 {} 条通知记录。", snapshot.messages_oldest_first.len())
        }
    ]);

    let summary = if healthy {
        format!(
            "远程通知已同步，本地已保存 {} 条记录。",
            snapshot.messages_oldest_first.len()
        )
    } else {
        build_error_summary_zh(&conn_state, &last_error)
    };

    json!({
        "moduleId": MODULE_ID,
        "state": if healthy { "running" } else { "degraded" },
        "summary": summary,
        "checks": checks,
    })
}

fn read_str_arg(args: &Value, key: &str, fallback: &str) -> String {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback)
        .to_owned()
}

fn now_utc_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true)
}

fn now_local_display() -> String {
    chrono::Local::now().format("%Y/%m/%d %H:%M:%S").to_string()
}

fn resolve_default_control_endpoint() -> String {
    #[cfg(windows)]
    {
        std::env::var("MPT_REMOTE_NOTIFICATIONS_PIPE")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_PIPE_NAME.to_owned())
    }
    #[cfg(not(windows))]
    {
        if let Ok(sock) = std::env::var("MPT_REMOTE_NOTIFICATIONS_SOCKET")
            && !sock.trim().is_empty()
        {
            return sock;
        }
        std::env::temp_dir()
            .join("mypowertools")
            .join(format!("{DEFAULT_PIPE_NAME}.sock"))
            .to_string_lossy()
            .into_owned()
    }
}

// ---------------------------------------------------------------------------
// Framed LE-u32 JSON control server & client (matches NotificationControlServer.cs)
// ---------------------------------------------------------------------------

async fn serve_control_stream<S>(
    mut stream: S,
    state: Arc<RootState>,
    cancel: CancellationToken,
) where
    S: AsyncRead + AsyncWrite + Unpin,
{
    while !cancel.is_cancelled() {
        let req = match read_framed_json(&mut stream, &cancel, FRAME_IO_TIMEOUT).await {
            Ok(Some(v)) => v,
            Ok(None) | Err(_) => return,
        };
        let cmd = req
            .get("command")
            .or_else(|| req.get("type"))
            .or_else(|| req.get("action"))
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .unwrap_or_else(|| "state".to_owned());

        let outcome: Result<Value, String> = match cmd.as_str() {
            "ping" => Ok(json!({ "pong": true })),
            "state" | "get_state" => {
                let delivery = state.delivery_snapshot();
                state
                    .status
                    .lock()
                    .map(|st| st.to_state_json(&delivery))
                    .map_err(|_| "Worker status lock poisoned.".to_owned())
            }
            "poll" => {
                let rev = state.status.lock().map(|st| st.poll_revision).unwrap_or(0);
                let _guard = state.poll_gate.lock().await;
                let cur = state.status.lock().map(|st| st.poll_revision).unwrap_or(0);
                if cur == rev {
                    let _ = run_one_poll_cycle(&state, &cancel, false).await;
                }
                let delivery = state.delivery_snapshot();
                state
                    .status
                    .lock()
                    .map(|st| st.to_state_json(&delivery))
                    .map_err(|_| "Worker status lock poisoned.".to_owned())
            }
            "inject" => {
                let title = read_str_arg(&req, "title", "Remote Notifications test");
                let message = read_str_arg(
                    &req,
                    "message",
                    "Service Unit injected message",
                );
                let _guard = state.poll_gate.lock().await;
                inject_test_message(&state, &title, &message, &cancel).map_err(|e| e.to_string())
            }
            _ => Err(format!("Unknown command '{cmd}'.")),
        };

        let response = match outcome {
            Ok(d) => json!({ "ok": true, "command": cmd, "data": d }),
            Err(err) => json!({ "ok": false, "command": cmd, "error": err }),
        };
        if write_framed_json(&mut stream, &response, &cancel, FRAME_IO_TIMEOUT)
            .await
            .is_err()
        {
            return;
        }
    }
}

#[cfg(unix)]
async fn serve_unix_control(
    path: PathBuf,
    state: Arc<RootState>,
    cancel: CancellationToken,
) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if path.exists() {
        let _ = std::fs::remove_file(&path);
    }
    let listener = tokio::net::UnixListener::bind(&path)?;
    crate::settings::harden_private_permissions(&path);

    let _cleanup = RemoveFileOnDrop(path);
    let sem = Arc::new(tokio::sync::Semaphore::new(2));

    loop {
        tokio::select! {
            _ = cancel.cancelled() => break,
            accept = listener.accept() => {
                let Ok((stream, _)) = accept else { continue };
                let Ok(permit) = Arc::clone(&sem).try_acquire_owned() else { continue };
                let st = Arc::clone(&state);
                let ct = cancel.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    serve_control_stream(stream, st, ct).await;
                });
            }
        }
    }
    Ok(())
}

#[cfg(unix)]
struct RemoveFileOnDrop(PathBuf);
#[cfg(unix)]
impl Drop for RemoveFileOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[cfg(windows)]
async fn serve_named_pipe_control(
    pipe_name: String,
    state: Arc<RootState>,
    cancel: CancellationToken,
) -> Result<()> {
    use tokio::net::windows::named_pipe::ServerOptions;

    let full_name = if pipe_name.starts_with(r"\\.\pipe\") {
        pipe_name
    } else {
        format!(r"\\.\pipe\{pipe_name}")
    };

    // Pre-create the first instance synchronously before spawning the two listeners
    // so first_pipe_instance(true) cannot race with the second listener task.
    let mut initial_first = ServerOptions::new()
        .first_pipe_instance(true)
        .create(&full_name)
        .ok();
    let mut tasks = Vec::new();
    for idx in 0..2 {
        let name = full_name.clone();
        let st = Arc::clone(&state);
        let ct = cancel.clone();
        let mut precreated = if idx == 0 { initial_first.take() } else { None };
        tasks.push(tokio::spawn(async move {
            while !ct.is_cancelled() {
                let server = match precreated.take() {
                    Some(p) => Ok(p),
                    None => ServerOptions::new().create(&name),
                };
                let Ok(mut pipe) = server else {
                    tokio::select! {
                        _ = ct.cancelled() => break,
                        _ = tokio::time::sleep(Duration::from_millis(250)) => continue,
                    }
                };
                tokio::select! {
                    _ = ct.cancelled() => break,
                    res = pipe.connect() => {
                        if res.is_ok() {
                            serve_control_stream(pipe, Arc::clone(&st), ct.clone()).await;
                        }
                    }
                }
            }
        }));
    }
    for task in tasks {
        let _ = task.await;
    }
    Ok(())
}

async fn try_external_control_command(command: &str, args: Option<Value>) -> Option<Value> {
    let mut req = json!({ "command": command });
    if let (Some(dst), Some(Value::Object(src))) = (req.as_object_mut(), args) {
        for (k, v) in src {
            dst.insert(k, v);
        }
    }
    let timeout = if command == "poll" {
        SERVICE_POLL_DEADLINE
    } else if command == "state" {
        Duration::from_millis(500)
    } else {
        Duration::from_secs(8)
    };
    let cancel = CancellationToken::new();

    #[cfg(unix)]
    {
        let sock = std::env::var("MPT_REMOTE_NOTIFICATIONS_SOCKET").ok()?;
        if sock.trim().is_empty() {
            return None;
        }
        let mut stream = tokio::time::timeout(
            Duration::from_millis(2000),
            tokio::net::UnixStream::connect(&sock),
        )
        .await
        .ok()?
        .ok()?;
        write_framed_json(&mut stream, &req, &cancel, timeout)
            .await
            .ok()?;
        read_framed_json(&mut stream, &cancel, timeout)
            .await
            .ok()?
    }
    #[cfg(windows)]
    {
        let pipe = std::env::var("MPT_REMOTE_NOTIFICATIONS_PIPE").ok()?;
        if pipe.trim().is_empty() {
            return None;
        }
        let full = if pipe.starts_with(r"\\.\pipe\") {
            pipe
        } else {
            format!(r"\\.\pipe\{pipe}")
        };
        let mut client = tokio::net::windows::named_pipe::ClientOptions::new()
            .open(&full)
            .ok()?;
        write_framed_json(&mut client, &req, &cancel, timeout)
            .await
            .ok()?;
        read_framed_json(&mut client, &cancel, timeout)
            .await
            .ok()?
    }
    #[cfg(not(any(unix, windows)))]
    {
        None
    }
}

async fn read_framed_json<S: AsyncRead + Unpin>(
    stream: &mut S,
    cancel: &CancellationToken,
    timeout: Duration,
) -> Result<Option<Value>> {
    let mut header = [0u8; 4];
    let first = tokio::select! {
        _ = cancel.cancelled() => return Ok(None),
        res = tokio::time::timeout(timeout, stream.read(&mut header[..1])) => res??,
    };
    if first == 0 {
        return Ok(None);
    }
    tokio::time::timeout(timeout, stream.read_exact(&mut header[1..])).await??;
    let len = u32::from_le_bytes(header) as usize;
    if len == 0 || len > MAX_FRAME_BYTES {
        bail!("Invalid control frame length {len}");
    }
    let mut body = vec![0u8; len];
    tokio::time::timeout(timeout, stream.read_exact(&mut body)).await??;
    let val: Value = serde_json::from_slice(&body)?;
    Ok(Some(val))
}

async fn write_framed_json<S: AsyncWrite + Unpin>(
    stream: &mut S,
    value: &Value,
    cancel: &CancellationToken,
    timeout: Duration,
) -> Result<()> {
    let body = serde_json::to_vec(value)?;
    if body.len() > MAX_FRAME_BYTES {
        bail!("Control frame exceeds maximum size");
    }
    let header = (body.len() as u32).to_le_bytes();
    tokio::select! {
        _ = cancel.cancelled() => Ok(()),
        res = tokio::time::timeout(timeout, async {
            stream.write_all(&header).await?;
            stream.write_all(&body).await?;
            stream.flush().await
        }) => Ok(res??),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notifications::RecordingSink;
    use ed25519_dalek::SigningKey;
    use ssh_key::{LineEnding, PrivateKey, private::KeypairData};
    use std::sync::atomic::{AtomicU64, Ordering};
    use tokio::net::TcpListener;

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let id = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "mpt_rn_svc_{}_{}_{}",
                tag,
                std::process::id(),
                id
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            // Seed empty history.json so service tests stay isolated from any host HKCU legacy key.
            std::fs::write(dir.join("history.json"), "{}").unwrap();
            Self(dir)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            evict_root_state(&self.0);
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn create_test_key(dir: &Path) -> PathBuf {
        let seed = [42u8; 32];
        let dalek = SigningKey::from_bytes(&seed);
        let ssh_priv = ssh_key::private::Ed25519PrivateKey::from_bytes(&seed);
        let ssh_pub = ssh_key::public::Ed25519PublicKey::try_from(
            dalek.verifying_key().as_bytes().as_slice(),
        )
        .unwrap();
        let key = PrivateKey::new(
            KeypairData::Ed25519(ssh_key::private::Ed25519Keypair {
                public: ssh_pub,
                private: ssh_priv,
            }),
            "test@mpt",
        )
        .unwrap();
        let path = dir.join("id_ed25519");
        std::fs::write(&path, key.to_openssh(LineEnding::LF).unwrap().as_bytes()).unwrap();
        path
    }

    #[tokio::test]
    async fn execute_settings_filter_clear_detail_and_activate_flows() {
        let tmp = TempDir::new("flows");
        let root = tmp.path();
        let key_path = create_test_key(root);

        // Save settings
        let saved = execute(
            root,
            "remote-notifications.settings.save",
            json!({
                "protocol": "http",
                "host": "127.0.0.1",
                "port": 19999,
                "channel": "default",
                "pollIntervalSeconds": 10,
                "privateKeyPath": key_path.to_string_lossy(),
                "keepWindowsBanners": true
            }),
        )
        .await
        .unwrap();
        assert_eq!(saved["saved"], true);
        assert_eq!(saved["keepWindowsBanners"], true);
        assert_eq!(saved["privateKeyExists"], true);

        // Clear without confirm must fail.
        assert!(
            execute(root, "remote-notifications.messages.clear", json!({}))
                .await
                .is_err()
        );

        // Inject two test messages
        let inj = execute(
            root,
            "android-tools.notifications.test-event",
            json!({ "title": "Codex", "message": "> ask\n\nBody **bold**" }),
        )
        .await
        .unwrap();
        assert_eq!(inj["injected"], true);
        let msg_id = inj["messageId"].as_str().unwrap().to_owned();

        let summary = execute(root, "android-tools.notifications.inbox.summary", json!({}))
            .await
            .unwrap();
        assert_eq!(summary["messageCount"], 1);
        assert_eq!(summary["latestMessageId"], msg_id);

        // Activation URI resolves message
        let activated = execute(
            root,
            "remote-notifications.activate",
            json!({ "launchUri": format!("mypowertools://remote-notification?id={msg_id}") }),
        )
        .await
        .unwrap();
        assert_eq!(activated["activated"], true);
        assert_eq!(activated["detail"]["stableId"], msg_id);

        // Filter persistence
        let filtered = execute(
            root,
            "remote-notifications.filter.set",
            json!({ "label": "Codex" }),
        )
        .await
        .unwrap();
        assert_eq!(filtered["filterLabel"], "Codex");

        // Clear prompt reports count
        let prompt = execute(root, "remote-notifications.clear-prompt", json!({}))
            .await
            .unwrap();
        assert_eq!(prompt["count"], 1);

        // Copy text
        let copied = execute(
            root,
            "remote-notifications.message.copy-text",
            json!({ "messageId": msg_id, "field": "message" }),
        )
        .await
        .unwrap();
        assert!(copied["text"].as_str().unwrap().contains("Body **bold**"));

        // Clear with confirm=true
        let cleared = execute(
            root,
            "remote-notifications.messages.clear",
            json!({ "confirm": true }),
        )
        .await
        .unwrap();
        assert_eq!(cleared["messages"].as_array().unwrap().len(), 0);
    }

    #[tokio::test]
    async fn service_polls_dedupes_backfills_silently_and_cancels() {
        let tmp = TempDir::new("worker");
        let root = tmp.path();
        let key_path = create_test_key(root);
        let record_path = root.join("toasts.jsonl");

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_cancel = CancellationToken::new();
        let sc = server_cancel.clone();

        let server = tokio::spawn(async move {
            let mut count = 0usize;
            while !sc.is_cancelled() {
                tokio::select! {
                    _ = sc.cancelled() => break,
                    acc = listener.accept() => {
                        let Ok((mut sock, _)) = acc else { break };
                        count += 1;
                        let mut buf = [0u8; 4096];
                        let _ = sock.read(&mut buf).await;
                        let payload = if count == 1 {
                            r#"{"notifications":[{"id":"old-1","message":"[Backfill] historical","timestamp":"2026-01-01T10:00:00Z","server_timestamp":"2026-01-01T10:00:00Z"}]}"#
                        } else {
                            r#"{"notifications":[{"id":"old-1","message":"[Backfill] historical","timestamp":"2026-01-01T10:00:00Z","server_timestamp":"2026-01-01T10:00:00Z"},{"id":"live-1","message":"[Codex] fresh update","timestamp":"2026-01-01T10:01:00Z","server_timestamp":"2026-01-01T10:01:00Z"}]}"#
                        };
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                            payload.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    }
                }
            }
        });

        execute(
            root,
            "remote-notifications.settings.save",
            json!({
                "protocol": "http",
                "host": "127.0.0.1",
                "port": addr.port(),
                "channel": "default",
                "pollIntervalSeconds": 60,
                "privateKeyPath": key_path.to_string_lossy(),
                "keepWindowsBanners": false
            }),
        )
        .await
        .unwrap();

        let cancel = CancellationToken::new();
        let sink = Arc::new(RecordingSink::new(record_path.clone(), "test-provider"));
        let svc_root = root.to_path_buf();
        let svc_cancel = cancel.clone();
        let svc_task = tokio::spawn(async move {
            run_with_options(
                svc_root,
                SERVICE_UNIT_ID.to_owned(),
                svc_cancel,
                ServiceOptions {
                    control_endpoint: ControlEndpoint::Disabled,
                    sink: Some(sink),
                    heartbeat_file: None,
                },
            )
            .await
        });

        // Wait briefly for initial silent backfill to finish.
        for _ in 0..40 {
            let st = execute(root, "remote-notifications.state", json!({}))
                .await
                .unwrap();
            if st["messages"].as_array().is_some_and(|a| !a.is_empty()) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(!record_path.exists(), "backfill must not emit desktop toasts");

        // Manual refresh should accept only live-1 and emit exactly one toast.
        let synced = execute(root, "android-tools.notifications.sync-now", json!({}))
            .await
            .unwrap();
        assert_eq!(synced["messages"].as_array().unwrap().len(), 2);

        let lines = std::fs::read_to_string(&record_path).unwrap();
        let entries: Vec<&str> = lines.lines().collect();
        assert_eq!(entries.len(), 1);
        let parsed: Value = serde_json::from_str(entries[0]).unwrap();
        assert_eq!(parsed["id"], "live-1");

        // Incremental event poll returns the notifications once.
        let ev = execute(
            root,
            "remote-notifications.events.poll",
            json!({ "lastEventSeq": 0 }),
        )
        .await
        .unwrap();
        assert!(!ev["events"].as_array().unwrap().is_empty());

        cancel.cancel();
        server_cancel.cancel();
        svc_task.await.unwrap().unwrap();
        let _ = server.await;
    }

    #[tokio::test]
    async fn run_rejects_unknown_unit() {
        let tmp = TempDir::new("unit");
        let cancel = CancellationToken::new();
        let err = run(tmp.path().to_path_buf(), "wrong.service".into(), cancel)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Unknown service unit"));
    }

    #[tokio::test]
    async fn subscribe_events_receives_live_records_without_secrets_and_suppresses_backfill_flood() {
        let tmp = TempDir::new("events_sub");
        let root = tmp.path();
        let key_path = create_test_key(root);
        let record_path = root.join("toasts.jsonl");

        let mut sub1 = subscribe_events(root);
        let mut sub2 = subscribe_events(root);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_cancel = CancellationToken::new();
        let sc = server_cancel.clone();
        let server = tokio::spawn(async move {
            let mut count = 0usize;
            while !sc.is_cancelled() {
                tokio::select! {
                    _ = sc.cancelled() => break,
                    acc = listener.accept() => {
                        let Ok((mut sock, _)) = acc else { break };
                        count += 1;
                        let mut buf = [0u8; 4096];
                        let _ = sock.read(&mut buf).await;
                        let payload = if count == 1 {
                            r#"{"notifications":[{"id":"bf-1","message":"[Old] backfill item","timestamp":"2026-01-01T08:00:00Z","server_timestamp":"2026-01-01T08:00:00Z"}]}"#
                        } else {
                            r#"{"notifications":[{"id":"int-1","message":"[Secret] internal","content_kind":"agent_internal","timestamp":"2026-01-01T08:01:00Z","server_timestamp":"2026-01-01T08:01:00Z"},{"id":"live-9","message":"[Codex] fresh event","icon":"codex","timestamp":"2026-01-01T08:02:00Z","server_timestamp":"2026-01-01T08:02:00Z"}]}"#
                        };
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                            payload.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    }
                }
            }
        });

        execute(
            root,
            "remote-notifications.settings.save",
            json!({
                "protocol": "http",
                "host": "127.0.0.1",
                "port": addr.port(),
                "channel": "default",
                "pollIntervalSeconds": 60,
                "privateKeyPath": key_path.to_string_lossy(),
                "keepWindowsBanners": false
            }),
        )
        .await
        .unwrap();

        let cancel = CancellationToken::new();
        let sink = Arc::new(RecordingSink::new(record_path.clone(), "test-provider"));
        let svc_root = root.to_path_buf();
        let svc_cancel = cancel.clone();
        let svc = tokio::spawn(async move {
            run_with_options(
                svc_root,
                SERVICE_UNIT_ID.to_owned(),
                svc_cancel,
                ServiceOptions {
                    control_endpoint: ControlEndpoint::Disabled,
                    sink: Some(sink),
                    heartbeat_file: None,
                },
            )
            .await
        });

        // Wait for single backfill.completed event (not message.received flood).
        let bf_ev = tokio::time::timeout(Duration::from_secs(3), sub1.recv())
            .await
            .unwrap()
            .unwrap();
        match bf_ev {
            NotificationEventItem::Event(e) => {
                assert_eq!(e.event_type, "backfill.completed");
                assert_eq!(e.payload["count"], 1);
            }
            other => panic!("unexpected event: {other:?}"),
        }

        // Second poll fetches internal + live-9; only live-9 should emit message.received.
        let _ = execute(root, "android-tools.notifications.sync-now", json!({}))
            .await
            .unwrap();

        let mut got_live = None;
        for _ in 0..5 {
            if let Some(NotificationEventItem::Event(e)) = sub1.try_recv()
                && e.event_type == "message.received"
            {
                got_live = Some(e);
                break;
            }
        }
        let ev = got_live.expect("expected live message.received event");
        assert_eq!(ev.payload["messageId"], "live-9");
        assert_eq!(ev.payload["title"], "Codex");
        assert_eq!(ev.payload["body"], "fresh event");
        assert_eq!(ev.payload["suppressed"], false);
        let serialized = serde_json::to_string(&ev).unwrap();
        assert!(!serialized.contains("privateKeyPath"));
        assert!(!serialized.contains("OPENSSH PRIVATE KEY"));
        assert!(!serialized.contains("sig="));

        // Second subscriber independently received backfill + message events too.
        let mut sub2_seen_live = false;
        while let Some(NotificationEventItem::Event(e)) = sub2.try_recv() {
            if e.event_type == "message.received" && e.payload["messageId"] == "live-9" {
                sub2_seen_live = true;
            }
        }
        assert!(sub2_seen_live);

        // Clearing emits inbox.cleared.
        let _ = execute(
            root,
            "remote-notifications.messages.clear",
            json!({ "confirm": true }),
        )
        .await
        .unwrap();
        let mut saw_clear = false;
        while let Some(NotificationEventItem::Event(e)) = sub1.try_recv() {
            if e.event_type == "inbox.cleared" {
                saw_clear = true;
            }
        }
        assert!(saw_clear);

        cancel.cancel();
        server_cancel.cancel();
        svc.await.unwrap().unwrap();
        let _ = server.await;
    }

    #[tokio::test]
    async fn single_owner_lock_rejects_duplicate_worker_and_releases_on_cancel() {
        let tmp = TempDir::new("owner_lock");
        let root = tmp.path().to_path_buf();
        // Configure an offline loopback endpoint with a missing key inside tmp so
        // the worker never reaches any real host or reads any home directory file.
        execute(
            &root,
            "remote-notifications.settings.save",
            json!({
                "protocol": "http",
                "host": "127.0.0.1",
                "port": 1,
                "channel": "test",
                "pollIntervalSeconds": 60,
                "privateKeyPath": root.join("no_such_key").to_string_lossy(),
                "keepWindowsBanners": false
            }),
        )
        .await
        .unwrap();

        let cancel1 = CancellationToken::new();
        let c1 = cancel1.clone();
        let r1 = root.clone();
        let sink1 = Arc::new(RecordingSink::new(root.join("t1.jsonl"), "test-provider"));
        let w1 = tokio::spawn(async move {
            run_with_options(
                r1,
                SERVICE_UNIT_ID.to_owned(),
                c1,
                ServiceOptions {
                    control_endpoint: ControlEndpoint::Disabled,
                    sink: Some(sink1),
                    heartbeat_file: None,
                },
            )
            .await
        });

        // Wait until first worker acquires lock and becomes active.
        for _ in 0..40 {
            if is_service_active(&root_state(&root)) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }

        let cancel2 = CancellationToken::new();
        let dup_err = run_with_options(
            root.clone(),
            SERVICE_UNIT_ID.to_owned(),
            cancel2,
            ServiceOptions {
                control_endpoint: ControlEndpoint::Disabled,
                sink: Some(Arc::new(RecordingSink::new(
                    root.join("t2.jsonl"),
                    "test-provider",
                ))),
                heartbeat_file: None,
            },
        )
        .await
        .unwrap_err();
        assert!(dup_err.to_string().contains("already owns"));

        // Stop first worker and verify a fresh worker can acquire the lock again.
        cancel1.cancel();
        w1.await.unwrap().unwrap();

        let cancel3 = CancellationToken::new();
        let c3 = cancel3.clone();
        let w3 = tokio::spawn(async move {
            run_with_options(
                root.clone(),
                SERVICE_UNIT_ID.to_owned(),
                c3,
                ServiceOptions {
                    control_endpoint: ControlEndpoint::Disabled,
                    sink: Some(Arc::new(RecordingSink::new(
                        root.join("t3.jsonl"),
                        "test-provider",
                    ))),
                    heartbeat_file: None,
                },
            )
            .await
        });
        tokio::time::sleep(Duration::from_millis(40)).await;
        cancel3.cancel();
        w3.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn opt_in_commands_preview_import_and_activation_plan_without_side_effects() {
        let tmp = TempDir::new("optin");
        let root = tmp.path();

        // Banner preview never publishes.
        let prev = execute(
            root,
            "remote-notifications.banner.preview",
            json!({ "message": "> ask\n\n[Codex] preview only", "id": "p1", "persistent": true }),
        )
        .await
        .unwrap();
        assert_eq!(prev["published"], false);
        assert_eq!(prev["preview"]["title"], "Codex");
        assert_eq!(prev["preview"]["body"], "preview only");
        assert_eq!(prev["preview"]["scenario"], "reminder");

        // Legacy import refuses when no explicit source is passed.
        assert!(
            execute(root, "remote-notifications.settings.import-legacy", json!({}))
                .await
                .is_err()
        );

        // Legacy import from explicit registrySnapshot succeeds without touching Windows registry.
        let imported = execute(
            root,
            "remote-notifications.settings.import-legacy",
            json!({
                "overwrite": false,
                "registrySnapshot": {
                    "messagesJson": "[{\"id\":\"reg-1\",\"message\":\"[Migrated] hi\",\"timestamp\":\"2026-01-01T10:00:00Z\"}]",
                    "filterLabel": "__all__",
                    "windowsToastReminder": "true"
                }
            }),
        )
        .await
        .unwrap();
        assert_eq!(imported["importReport"]["importedMessages"], 1);
        assert_eq!(imported["keepWindowsBanners"], true);

        // Activation registration dry-run returns plan without mutating OS state.
        let plan_res = execute(
            root,
            "remote-notifications.activation.register",
            json!({
                "dryRun": true,
                "executablePath": "C:\\Apps\\MyPowerTools\\RemoteNotifications.Service.exe",
                "startMenuProgramsDir": "C:\\Users\\demo\\Start Menu\\Programs"
            }),
        )
        .await
        .unwrap();
        assert_eq!(plan_res["registered"], false);
        assert_eq!(plan_res["dryRun"], true);
        assert_eq!(plan_res["plan"]["appUserModelId"], "MyPowerTools.Desktop");
        assert_eq!(plan_res["plan"]["registryEntries"].as_array().unwrap().len(), 4);
    }

    #[tokio::test]
    async fn client_timestamp_only_record_cannot_advance_remote_waterline() {
        let tmp = TempDir::new("waterline_guard");
        let root = tmp.path();
        let key_path = create_test_key(root);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await;
            let payload = r#"{"notifications":[{"id":"client-only","message":"[Codex] no server ts","timestamp":"2026-05-01T12:00:00Z","server_timestamp":""}]}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                payload.len()
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        });

        execute(
            root,
            "remote-notifications.settings.save",
            json!({
                "protocol": "http",
                "host": "127.0.0.1",
                "port": addr.port(),
                "channel": "default",
                "pollIntervalSeconds": 60,
                "privateKeyPath": key_path.to_string_lossy(),
                "keepWindowsBanners": false
            }),
        )
        .await
        .unwrap();

        let state = root_state(root);
        state.set_delivery(Arc::new(DeliveryTracker::new(
            root.to_path_buf(),
            Arc::new(RecordingSink::new(root.join("t.jsonl"), "test-provider")),
        )));
        let synced = execute(root, "android-tools.notifications.sync-now", json!({}))
            .await
            .unwrap();
        server.await.unwrap();

        assert_eq!(synced["subscription"]["waterline"], "");
        assert_eq!(state.status.lock().unwrap().waterline, "");
    }

    #[tokio::test]
    async fn poll_suppresses_claude_event_retry_with_fresh_transport_id() {
        let tmp = TempDir::new("claude_semantic_poll");
        let root = tmp.path();
        let key_path = create_test_key(root);
        let record_path = root.join("toasts.jsonl");
        let mut sub = subscribe_events(root);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for idx in 0..2 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await;
                let payload = if idx == 0 {
                    r#"{"notifications":[{"id":"t1","message":"[Proj] transcript reply","source_client":"claude","session_id":"sess-sem","source_event_id":"evt-sem","source_message_id":"msg-sem","timestamp":1767261600000,"server_timestamp":1767261600}]}"#
                } else {
                    // Fresh transport id t2 carrying same Claude event key 30m later, plus distinct message t3.
                    r#"{"notifications":[{"id":"t2","message":"[Proj] transcript reply","source_client":"claude","session_id":"sess-sem","source_event_id":"evt-sem","source_message_id":"msg-sem","timestamp":1767263400000,"server_timestamp":1767263400},{"id":"t3","message":"[Proj] distinct follow-up","source_client":"claude","session_id":"sess-sem","source_event_id":"evt-sem","source_message_id":"msg-sem","timestamp":1767263405000,"server_timestamp":1767263405}]}"#
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        execute(
            root,
            "remote-notifications.settings.save",
            json!({
                "protocol": "http",
                "host": "127.0.0.1",
                "port": addr.port(),
                "channel": "default",
                "pollIntervalSeconds": 60,
                "privateKeyPath": key_path.to_string_lossy(),
                "keepWindowsBanners": false
            }),
        )
        .await
        .unwrap();

        let state = root_state(root);
        state.set_delivery(Arc::new(DeliveryTracker::new(
            root.to_path_buf(),
            Arc::new(RecordingSink::new(record_path.clone(), "test-provider")),
        )));

        let first = execute(root, "android-tools.notifications.sync-now", json!({}))
            .await
            .unwrap();
        assert_eq!(first["messages"].as_array().unwrap().len(), 1);

        let second = execute(root, "android-tools.notifications.sync-now", json!({}))
            .await
            .unwrap();
        server.await.unwrap();

        let msgs = second["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 2);
        let ids: Vec<&str> = msgs.iter().filter_map(|m| m["id"].as_str()).collect();
        assert!(ids.contains(&"t1"));
        assert!(ids.contains(&"t3"));
        assert!(!ids.contains(&"t2"));

        let toast_lines: Vec<Value> = std::fs::read_to_string(&record_path)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(toast_lines.len(), 2);
        assert_eq!(toast_lines[0]["id"], "t1");
        assert_eq!(toast_lines[1]["id"], "t3");

        let mut received_ids = Vec::new();
        while let Some(NotificationEventItem::Event(ev)) = sub.try_recv() {
            if ev.event_type == "message.received"
                && let Some(id) = ev.payload["messageId"].as_str()
            {
                received_ids.push(id.to_owned());
            }
        }
        assert_eq!(received_ids, vec!["t1", "t3"]);
    }

    #[tokio::test]
    async fn large_inbox_pages_stay_below_host_limit() {
        let tmp = TempDir::new("large_pages");
        let root = tmp.path();
        let state = root_state(root);

        let chunk = "中文通知正文测试数据，包含标点与换行。\n".repeat(1800);
        let mut records = Vec::with_capacity(23);
        for idx in 0..20 {
            let ts = format!("2026-06-01T00:{idx:02}:00Z");
            records.push(RemoteNotificationRecord {
                id: format!("cn-{idx:02}"),
                channel: "default".to_owned(),
                message: format!("[项目同步] 第 {idx:02} 条：{chunk}"),
                icon: "info".to_owned(),
                timestamp: ts.clone(),
                server_timestamp: ts,
                ..Default::default()
            });
        }
        records.push(RemoteNotificationRecord {
            id: "health-01".to_owned(),
            channel: "default".to_owned(),
            message: "[CHRS 健康恢复] 同步服务运行正常".to_owned(),
            icon: "info".to_owned(),
            timestamp: "2026-06-01T00:20:00Z".to_owned(),
            server_timestamp: "2026-06-01T00:20:00Z".to_owned(),
            source_client: "chris-health".to_owned(),
            content_kind: "system_health".to_owned(),
            ..Default::default()
        });
        let oversized_msg = format!(
            "[超长报告] {}",
            "这是一条超长中文通知用于验证预览截断与字节上限。\n".repeat(48_000)
        );
        assert!(oversized_msg.len() > HOST_OUTPUT_LIMIT_BYTES);
        records.push(RemoteNotificationRecord {
            id: "cn-oversized".to_owned(),
            channel: "default".to_owned(),
            message: oversized_msg.clone(),
            icon: "info".to_owned(),
            timestamp: "2026-06-01T00:21:00Z".to_owned(),
            server_timestamp: "2026-06-01T00:21:00Z".to_owned(),
            ..Default::default()
        });
        records.push(RemoteNotificationRecord {
            id: "cn-newest".to_owned(),
            channel: "default".to_owned(),
            message: "[项目同步] 最新一条短消息".to_owned(),
            icon: "info".to_owned(),
            timestamp: "2026-06-01T00:22:00Z".to_owned(),
            server_timestamp: "2026-06-01T00:22:00Z".to_owned(),
            ..Default::default()
        });

        state.store.save_messages(&records).unwrap();
        state
            .store
            .save_known_labels(&["项目同步".to_owned(), "超长报告".to_owned()])
            .unwrap();
        state
            .status
            .lock()
            .unwrap()
            .unread_labels
            .insert("项目同步".to_owned());

        let mut offset = 0usize;
        let mut pages = 0usize;
        let mut seen_ids = Vec::new();
        let mut saw_oversized_preview = false;

        loop {
            assert!(pages <= records.len(), "pagination cursor did not terminate");
            let page = execute(
                root,
                "remote-notifications.state",
                json!({ "messageOffset": offset }),
            )
            .await
            .unwrap();
            let encoded = serde_json::to_vec(&page).unwrap();
            assert!(encoded.len() <= STATE_PAYLOAD_BUDGET_BYTES);
            assert!(encoded.len() < HOST_OUTPUT_LIMIT_BYTES);

            assert_eq!(page["messageOffset"], offset);
            assert_eq!(page["messageTotal"], 23);
            assert_eq!(page["inboxSummary"]["messageCount"], 22);
            assert_eq!(page["unreadLabels"], json!(["项目同步"]));
            assert_eq!(page["subscription"]["historyCount"], 23);
            assert!(
                page["status"]["checks"][4]["detail"]
                    .as_str()
                    .unwrap()
                    .contains("23")
            );

            let batch = page["messages"].as_array().unwrap();
            assert!(!batch.is_empty(), "non-terminal page must advance");
            for item in batch {
                let id = item["id"].as_str().unwrap().to_owned();
                if id == "cn-oversized" {
                    saw_oversized_preview = true;
                    assert_eq!(item["stableId"], "cn-oversized");
                    let fb = item["fallbackId"].as_str().unwrap();
                    assert!(fb.starts_with('n') && fb.len() == 25);
                    assert_eq!(item["isPreview"], true);
                    assert_eq!(item["truncated"], true);
                    assert_eq!(item["originalMessageBytes"], oversized_msg.len());
                    assert_eq!(item["isUnread"], false);
                    assert!(
                        item["previewNotice"]
                            .as_str()
                            .is_some_and(|s| s.contains("预览"))
                    );
                    let preview_msg = item["message"].as_str().unwrap();
                    assert!(preview_msg.contains("[超长报告]"));
                    assert!(preview_msg.contains("预览"));
                } else if id == "cn-newest" {
                    assert_eq!(item["isUnread"], true);
                    assert!(item.get("isPreview").is_none());
                } else if id == "health-01" {
                    assert_eq!(item["isSystemHealth"], true);
                }
                seen_ids.push(id);
            }

            pages += 1;
            match &page["nextMessageOffset"] {
                Value::Null => break,
                Value::Number(n) => {
                    let next = n.as_u64().unwrap() as usize;
                    assert_eq!(next, offset + batch.len());
                    assert!(next > offset && next < 23);
                    offset = next;
                }
                other => panic!("unexpected nextMessageOffset: {other:?}"),
            }
        }

        let mut expected_ids = vec![
            "cn-newest".to_owned(),
            "cn-oversized".to_owned(),
            "health-01".to_owned(),
        ];
        for idx in (0..20).rev() {
            expected_ids.push(format!("cn-{idx:02}"));
        }
        assert!(pages >= 3);
        assert!(saw_oversized_preview);
        assert_eq!(seen_ids, expected_ids);

        // Stored history remains untouched with the full oversized record.
        let reloaded = state.store.load().unwrap();
        assert_eq!(reloaded.messages_oldest_first.len(), 23);
        let stored_big = reloaded
            .messages_oldest_first
            .iter()
            .find(|r| r.id == "cn-oversized")
            .unwrap();
        assert_eq!(stored_big.message.len(), oversized_msg.len());

        // Past-end offsets terminate cleanly without looping.
        for past in [23usize, 999usize] {
            let end_page = execute(
                root,
                "remote-notifications.state",
                json!({ "messageOffset": past }),
            )
            .await
            .unwrap();
            assert_eq!(end_page["messageOffset"], 23);
            assert!(end_page["nextMessageOffset"].is_null());
            assert_eq!(end_page["messageTotal"], 23);
            assert!(end_page["messages"].as_array().unwrap().is_empty());
        }

        // Invalid messageOffset values fail explicitly.
        assert!(
            execute(root, "remote-notifications.state", json!({ "messageOffset": -1 }))
                .await
                .is_err()
        );
        assert!(
            execute(root, "remote-notifications.state", json!({ "messageOffset": "1" }))
                .await
                .is_err()
        );

        // Other build_state_payload callers also stay strictly bounded by default.
        for (cmd, args) in [
            ("remote-notifications.status", json!({})),
            ("android-tools.notifications.open-inbox", json!({})),
            ("remote-notifications.settings.get", json!({})),
            ("remote-notifications.messages.ack", json!({ "messageId": "" })),
        ] {
            let resp = execute(root, cmd, args).await.unwrap();
            let bytes = serde_json::to_vec(&resp).unwrap();
            assert!(bytes.len() <= STATE_PAYLOAD_BUDGET_BYTES, "{cmd} exceeded budget");
            assert!(bytes.len() < HOST_OUTPUT_LIMIT_BYTES, "{cmd} exceeded host limit");
            assert_eq!(resp["messageOffset"], 0);
            assert_eq!(resp["messageTotal"], 23);
            assert!(resp["nextMessageOffset"].is_u64());
        }

        // Small inbox compatibility: single page, no preview flags, null nextMessageOffset.
        let small_tmp = TempDir::new("small_compat");
        let small_root = small_tmp.path();
        let small_state = root_state(small_root);
        small_state
            .store
            .save_messages(&[
                RemoteNotificationRecord {
                    id: "s1".to_owned(),
                    channel: "default".to_owned(),
                    message: "[通知] 第一条".to_owned(),
                    icon: "info".to_owned(),
                    timestamp: "2026-06-01T01:00:00Z".to_owned(),
                    server_timestamp: "2026-06-01T01:00:00Z".to_owned(),
                    ..Default::default()
                },
                RemoteNotificationRecord {
                    id: "s2".to_owned(),
                    channel: "default".to_owned(),
                    message: "[通知] 第二条".to_owned(),
                    icon: "info".to_owned(),
                    timestamp: "2026-06-01T01:01:00Z".to_owned(),
                    server_timestamp: "2026-06-01T01:01:00Z".to_owned(),
                    ..Default::default()
                },
            ])
            .unwrap();
        let small_page = execute(small_root, "remote-notifications.state", json!({}))
            .await
            .unwrap();
        assert_eq!(small_page["messageOffset"], 0);
        assert!(small_page["nextMessageOffset"].is_null());
        assert_eq!(small_page["messageTotal"], 2);
        assert_eq!(small_page["inboxSummary"]["messageCount"], 2);
        let small_msgs = small_page["messages"].as_array().unwrap();
        assert_eq!(small_msgs.len(), 2);
        assert_eq!(small_msgs[0]["id"], "s2");
        assert_eq!(small_msgs[1]["id"], "s1");
        assert!(small_msgs[0].get("isPreview").is_none());
        assert!(small_msgs[0].get("truncated").is_none());
    }
}
