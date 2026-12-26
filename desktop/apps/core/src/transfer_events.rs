//! Privacy-preserving, backpressure-bounded forwarder from `mpt-transfer` events into `Core::events`.
//!
//! ## Lazy Subscription and Hookup
//! `mpt_transfer::subscribe_events(root)` is read-only and side-effect-free: it only looks up an
//! already-initialized runtime for `root` and calls `broadcast::Sender::subscribe()`, never creating
//! directories, opening files, binding listeners, or starting background workers.
//!
//! Before any `file-transfer` command or service has run, `subscribe_events` returns `None`.
//! [`forward`] handles this without busy polling or auto-starting `mpt-transfer`:
//! 1. It records the current `Core::events` sequence, registers a weak per-root [`Notify`] waiter,
//!    and probes `mpt_transfer::subscribe_events` once (handling the case where the runtime is
//!    already live).
//! 2. While detached, it sleeps passively on `core.shutdown.cancelled()`, the optional
//!    [`notify_available`] wakeup, and lifecycle events on `Core::events` scoped to
//!    `mpt_transfer::MODULE_ID` (`command.started`, `command.completed`, `service.changed`,
//!    `module.enabled`, `module.disabled`).
//! 3. Only when a start trigger (`command.started` or a non-stopping `service.changed`) arrives
//!    and the runtime is still initializing does it run a bounded one-shot retry schedule
//!    (`10ms, 50ms, 200ms, 1000ms`), then returns to pure passive waiting with zero timers.
//! 4. Parent wiring:
//!    - Add `mpt-transfer = { path = "../../tools/transfer" }` to `desktop/apps/core/Cargo.toml`.
//!    - Declare `mod transfer_events;` in `desktop/apps/core/src/lib.rs`.
//!    - Spawn `transfer_events::forward(core.clone())` in `Core::serve` (and await it on shutdown
//!      after `token.cancel()`).
//!    - Optionally call `transfer_events::notify_available(root)` right after `mpt_transfer::execute`
//!      or `mpt_transfer::run` initializes the runtime to remove any startup race before the first
//!      event is emitted.
//!
//! ## Privacy and Coalescing
//! Only allowlisted event topics, enum fields, sequence numbers, and byte/percent counters are
//! forwarded. Upstream `name`, `message`, `peer`, `path`, `url`, `text`, `error`, credentials,
//! auth material, and arbitrary/unknown keys or topics are never copied into `Core::events`.
//! High-frequency active progress updates (`sending`, `uploading`, `downloading`) and
//! `assistant.changed` (`reason = "transfer.progress"`) are coalesced per slot with leading-edge
//! delivery and bounded trailing-edge flush. Broadcast lag is rate-limited and reported via
//! `transfer.events.lagged`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Weak};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use mpt_protocol::host::HostEvent;
use mpt_transfer::{
    MODULE_ID, TransferEvent, canonical_root_key, resolve_data_dir, subscribe_events,
};
use parking_lot::Mutex;
use serde_json::{Map, Value};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{Notify, broadcast};
use tokio_util::sync::CancellationToken;

use crate::journal::Journal;

const TOPIC_TRANSFER_CHANGED: &str = "transfer.changed";
const TOPIC_TRANSFER_IDLE: &str = "transfer.idle";
const TOPIC_TRANSFER_LAGGED: &str = "transfer.events.lagged";
const TOPIC_ASSISTANT_CHANGED: &str = "file-transfer.assistant.changed";
const TOPIC_CLOUD_ACCOUNTS_CHANGED: &str = "file-transfer.cloud.accounts.changed";

const DEFAULT_COALESCE_WINDOW: Duration = Duration::from_millis(250);
const DEFAULT_RETRY_DELAYS: &[Duration] = &[
    Duration::from_millis(10),
    Duration::from_millis(50),
    Duration::from_millis(200),
    Duration::from_millis(1000),
];

static WAITERS: LazyLock<Mutex<HashMap<PathBuf, Vec<Weak<Notify>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Lazily subscribes to `mpt-transfer` events for `core.root` and forwards privacy-filtered,
/// coalesced progress and lifecycle summaries into `core.events` until `core.shutdown` cancels.
pub(crate) async fn forward(core: crate::Core) {
    let root = core.root.as_ref().clone();
    forward_with(
        &root,
        &core.events,
        &core.shutdown,
        || subscribe_events(&root),
        ForwardConfig::default(),
    )
    .await;
}

/// Optional zero-race wake hook notifying any detached [`forward`] task for `root` that the
/// `file-transfer` runtime may now be ready for `mpt_transfer::subscribe_events`.
#[allow(dead_code)]
pub(crate) fn notify_available(root: &Path) {
    let keys = root_keys(root);
    let targets = {
        let mut map = WAITERS.lock();
        let mut targets = Vec::new();
        for key in keys {
            if let Some(entries) = map.get_mut(&key) {
                entries.retain(|weak| match weak.upgrade() {
                    Some(notify) => {
                        targets.push(notify);
                        true
                    }
                    None => false,
                });
                if entries.is_empty() {
                    map.remove(&key);
                }
            }
        }
        targets
    };
    for notify in targets {
        notify.notify_one();
    }
}

#[derive(Clone, Copy)]
struct ForwardConfig {
    coalesce_window: Duration,
    retry_delays: &'static [Duration],
}

impl Default for ForwardConfig {
    fn default() -> Self {
        Self {
            coalesce_window: DEFAULT_COALESCE_WINDOW,
            retry_delays: DEFAULT_RETRY_DELAYS,
        }
    }
}

fn root_keys(root: &Path) -> Vec<PathBuf> {
    let resolved = resolve_data_dir(root);
    let primary = canonical_root_key(root);
    let secondary = canonical_root_key(&resolved);
    if primary == secondary {
        vec![primary]
    } else {
        vec![primary, secondary]
    }
}

struct WaiterGuard {
    keys: Vec<PathBuf>,
    weak: Weak<Notify>,
}

impl WaiterGuard {
    fn register(root: &Path, notify: &Arc<Notify>) -> Self {
        let keys = root_keys(root);
        let weak = Arc::downgrade(notify);
        let mut map = WAITERS.lock();
        for key in &keys {
            let entries = map.entry(key.clone()).or_default();
            entries.retain(|existing| existing.strong_count() > 0);
            entries.push(Weak::clone(&weak));
        }
        Self { keys, weak }
    }
}

impl Drop for WaiterGuard {
    fn drop(&mut self) {
        let mut map = WAITERS.lock();
        for key in &self.keys {
            if let Some(entries) = map.get_mut(key) {
                entries.retain(|existing| {
                    existing.strong_count() > 0 && !Weak::ptr_eq(existing, &self.weak)
                });
                if entries.is_empty() {
                    map.remove(key);
                }
            }
        }
    }
}

async fn forward_with<S>(
    root: &Path,
    events: &Arc<Journal<HostEvent>>,
    shutdown: &CancellationToken,
    mut subscribe: S,
    config: ForwardConfig,
) where
    S: FnMut() -> Option<broadcast::Receiver<TransferEvent>>,
{
    loop {
        if shutdown.is_cancelled() {
            return;
        }

        // Capture journal cursor and register waiter before probing so no trigger is lost
        // between a `None` probe and entering passive select.
        let start_seq = events.seq();
        let wake = Arc::new(Notify::new());
        let waiter_guard = WaiterGuard::register(root, &wake);

        if let Some(rx) = subscribe() {
            drop(waiter_guard);
            run_attached(rx, events, shutdown, config.coalesce_window).await;
            continue;
        }

        let core_stop = shutdown.child_token();
        let mut core_events = events.stream(
            start_seq,
            core_stop.clone(),
            is_transfer_lifecycle_event,
        );
        let mut retry = RetryState::default();

        let next_rx = loop {
            let retry_sleep = async {
                match retry.deadline {
                    Some(deadline) => {
                        tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await
                    }
                    None => std::future::pending::<()>().await,
                }
            };
            let notified = wake.notified();
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => {
                    core_stop.cancel();
                    return;
                }
                _ = notified => {
                    if let Some(rx) = subscribe() {
                        break Some(rx);
                    }
                }
                item = core_events.next() => {
                    match item {
                        Some(Ok(evt)) => match classify_lifecycle_event(&evt) {
                            LifecycleAction::Disarm => retry.disarm(),
                            LifecycleAction::ProbeOnly => {
                                if let Some(rx) = subscribe() {
                                    break Some(rx);
                                }
                            }
                            LifecycleAction::ProbeAndRetry => {
                                if let Some(rx) = subscribe() {
                                    break Some(rx);
                                }
                                retry.arm(config.retry_delays, Instant::now());
                            }
                        },
                        Some(Err(_)) => continue,
                        None => break None,
                    }
                }
                _ = retry_sleep => {
                    if let Some(rx) = subscribe() {
                        break Some(rx);
                    }
                    retry.advance(config.retry_delays, Instant::now());
                }
            }
        };

        core_stop.cancel();
        drop(core_events);
        drop(waiter_guard);

        match next_rx {
            Some(rx) => run_attached(rx, events, shutdown, config.coalesce_window).await,
            None => return,
        }
    }
}

async fn run_attached(
    mut rx: broadcast::Receiver<TransferEvent>,
    events: &Arc<Journal<HostEvent>>,
    shutdown: &CancellationToken,
    coalesce_window: Duration,
) {
    let mut coalescer = Coalescer::new(coalesce_window);
    loop {
        let flush_sleep = async {
            match coalescer.next_deadline() {
                Some(deadline) => {
                    tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await
                }
                None => std::future::pending::<()>().await,
            }
        };
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => {
                publish_all(events, coalescer.flush_all());
                return;
            }
            recv = rx.recv() => {
                let now = Instant::now();
                match recv {
                    Ok(event) => {
                        publish_all(events, coalescer.push(&event, now));
                        publish_all(events, coalescer.flush_due(now));
                    }
                    Err(RecvError::Lagged(dropped)) => {
                        if let Some(sanitized) = coalescer.note_lagged(dropped, now) {
                            events.publish(MODULE_ID, sanitized.topic, sanitized.payload);
                        }
                        publish_all(events, coalescer.flush_due(now));
                    }
                    Err(RecvError::Closed) => {
                        publish_all(events, coalescer.flush_all());
                        return;
                    }
                }
            },
            _ = flush_sleep => {
                publish_all(events, coalescer.flush_due(Instant::now()));
            }
        }
    }
}

fn publish_all(events: &Journal<HostEvent>, batch: Vec<SanitizedEvent>) {
    for event in batch {
        events.publish(MODULE_ID, event.topic, event.payload);
    }
}

#[derive(Debug, Default)]
struct RetryState {
    next_index: usize,
    deadline: Option<Instant>,
}

impl RetryState {
    fn arm(&mut self, delays: &[Duration], now: Instant) {
        if let Some(delay) = delays.first() {
            self.next_index = 1;
            self.deadline = now.checked_add(*delay);
        } else {
            self.disarm();
        }
    }

    fn advance(&mut self, delays: &[Duration], now: Instant) {
        if let Some(delay) = delays.get(self.next_index) {
            self.next_index += 1;
            self.deadline = now.checked_add(*delay);
        } else {
            self.disarm();
        }
    }

    fn disarm(&mut self) {
        self.next_index = 0;
        self.deadline = None;
    }
}

fn is_transfer_lifecycle_event(event: &HostEvent) -> bool {
    event.source_id == MODULE_ID
        && matches!(
            event.r#type.as_str(),
            "command.started"
                | "command.completed"
                | "service.changed"
                | "module.enabled"
                | "module.disabled"
        )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LifecycleAction {
    ProbeAndRetry,
    ProbeOnly,
    Disarm,
}

fn classify_lifecycle_event(event: &HostEvent) -> LifecycleAction {
    match event.r#type.as_str() {
        "command.started" => LifecycleAction::ProbeAndRetry,
        "service.changed" => {
            let kind = event
                .payload
                .as_ref()
                .map(mpt_protocol::struct_to_json)
                .and_then(|v| {
                    v.get("kind")
                        .and_then(Value::as_str)
                        .map(str::to_ascii_lowercase)
                });
            match kind.as_deref() {
                Some(
                    "inactive" | "deactivating" | "deactivated" | "stopped" | "stopping"
                    | "failed" | "removed" | "disabled" | "unloaded",
                ) => LifecycleAction::Disarm,
                Some(k) if !k.is_empty() => LifecycleAction::ProbeAndRetry,
                _ => LifecycleAction::ProbeOnly,
            }
        }
        "command.completed" | "module.enabled" => LifecycleAction::ProbeOnly,
        "module.disabled" => LifecycleAction::Disarm,
        _ => LifecycleAction::ProbeOnly,
    }
}

#[derive(Debug, Clone, PartialEq)]
struct SanitizedEvent {
    topic: &'static str,
    payload: Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Direction {
    Send,
    Receive,
    Unknown,
}

impl Direction {
    fn from_raw(raw: Option<&str>) -> Self {
        match raw {
            Some("send") => Self::Send,
            Some("receive") => Self::Receive,
            _ => Self::Unknown,
        }
    }

    fn index(self) -> usize {
        match self {
            Self::Send => 0,
            Self::Receive => 1,
            Self::Unknown => 2,
        }
    }

    fn as_str(self) -> Option<&'static str> {
        match self {
            Self::Send => Some("send"),
            Self::Receive => Some("receive"),
            Self::Unknown => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TransferState {
    Started,
    Pending,
    Sending,
    Uploading,
    Downloading,
    Completed,
    Received,
    Failed,
    Cancelled,
    Unknown,
}

impl TransferState {
    fn from_raw(raw: Option<&str>) -> Self {
        match raw {
            Some("started") => Self::Started,
            Some("pending") => Self::Pending,
            Some("sending") => Self::Sending,
            Some("uploading") => Self::Uploading,
            Some("downloading") => Self::Downloading,
            Some("completed") => Self::Completed,
            Some("received") => Self::Received,
            Some("failed") => Self::Failed,
            Some("cancelled") => Self::Cancelled,
            _ => Self::Unknown,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Started => "started",
            Self::Pending => "pending",
            Self::Sending => "sending",
            Self::Uploading => "uploading",
            Self::Downloading => "downloading",
            Self::Completed => "completed",
            Self::Received => "received",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Unknown => "unknown",
        }
    }

    fn is_active_progress(self) -> bool {
        matches!(self, Self::Sending | Self::Uploading | Self::Downloading)
    }

    fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Received | Self::Failed | Self::Cancelled
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TransferRecord {
    seq: u64,
    state: TransferState,
    direction: Direction,
    delivery: Option<&'static str>,
    done: u64,
    total: u64,
}

impl TransferRecord {
    fn from_event(event: &TransferEvent) -> Self {
        let obj = event.payload.as_object();
        let state = TransferState::from_raw(obj.and_then(|m| m.get("state")).and_then(Value::as_str));
        let direction =
            Direction::from_raw(obj.and_then(|m| m.get("direction")).and_then(Value::as_str));
        let delivery = obj
            .and_then(|m| m.get("delivery"))
            .and_then(Value::as_str)
            .and_then(allowlist_delivery);
        let total = obj
            .and_then(|m| m.get("total"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let raw_done = obj
            .and_then(|m| m.get("done"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let done = if total > 0 { raw_done.min(total) } else { raw_done };
        Self {
            seq: event.seq,
            state,
            direction,
            delivery,
            done,
            total,
        }
    }

    fn to_sanitized(self, coalesced: u64) -> SanitizedEvent {
        let mut map = Map::new();
        map.insert("seq".to_owned(), Value::from(self.seq));
        map.insert("state".to_owned(), Value::from(self.state.as_str()));
        if let Some(direction) = self.direction.as_str() {
            map.insert("direction".to_owned(), Value::from(direction));
        }
        if let Some(delivery) = self.delivery {
            map.insert("delivery".to_owned(), Value::from(delivery));
        }
        map.insert("done".to_owned(), Value::from(self.done));
        map.insert("total".to_owned(), Value::from(self.total));
        if let Some(pct) = compute_percent(self.done, self.total) {
            map.insert("percent".to_owned(), Value::from(pct));
        }
        if coalesced > 0 {
            map.insert("coalesced".to_owned(), Value::from(coalesced));
        }
        SanitizedEvent {
            topic: TOPIC_TRANSFER_CHANGED,
            payload: Value::Object(map),
        }
    }
}

fn allowlist_delivery(raw: &str) -> Option<&'static str> {
    match raw {
        "direct" => Some("direct"),
        "relay-uploaded" => Some("relay-uploaded"),
        "relay-downloaded" => Some("relay-downloaded"),
        "local" => Some("local"),
        _ => None,
    }
}

fn allowlist_assistant_reason(raw: Option<&str>) -> &'static str {
    match raw {
        Some("transfer.progress") => "transfer.progress",
        Some("transfer.changed") => "transfer.changed",
        Some("receive.request") => "receive.request",
        Some("receive.respond") => "receive.respond",
        Some("own-device") => "own-device",
        Some("direct.receipt") => "direct.receipt",
        Some("received") => "received",
        Some("cloud-policy") => "cloud-policy",
        Some("storage.cleaned") => "storage.cleaned",
        Some("public.authorization-failed") => "public.authorization-failed",
        Some("public.authorized") => "public.authorized",
        Some("public.join") => "public.join",
        Some("public.leave") => "public.leave",
        Some("public.private") => "public.private",
        Some("send") => "send",
        Some("sync") => "sync",
        Some("retry") => "retry",
        Some("cancel") => "cancel",
        Some("open") => "open",
        Some("link.import") => "link.import",
        _ => "other",
    }
}

fn allowlist_cloud_accounts_reason(raw: Option<&str>) -> &'static str {
    match raw {
        Some("authorization") => "authorization",
        Some("cancelled") => "cancelled",
        Some("accounts") => "accounts",
        Some("preparing") => "preparing",
        _ => "other",
    }
}

fn compute_percent(done: u64, total: u64) -> Option<u8> {
    if total == 0 {
        return None;
    }
    let pct = (u128::from(done.min(total)) * 100) / u128::from(total);
    Some(pct.min(100) as u8)
}

#[derive(Debug, Default)]
struct ProgressSlot {
    last_published_at: Option<Instant>,
    last_published_state: Option<TransferState>,
    pending: Option<PendingProgress>,
}

#[derive(Debug)]
struct PendingProgress {
    record: TransferRecord,
    coalesced: u64,
    due_at: Instant,
}

#[derive(Debug, Default)]
struct SignalSlot {
    last_published_at: Option<Instant>,
    pending: Option<PendingSignal>,
}

#[derive(Debug)]
struct PendingSignal {
    seq: u64,
    coalesced: u64,
    due_at: Instant,
}

#[derive(Debug, Default)]
struct LaggedSlot {
    last_published_at: Option<Instant>,
    dropped: u64,
    due_at: Option<Instant>,
}

/// Fixed-memory sanitizer and coalescer for `mpt-transfer` events.
#[derive(Debug)]
struct Coalescer {
    window: Duration,
    progress_slots: [ProgressSlot; 3],
    assistant_progress: SignalSlot,
    lagged: LaggedSlot,
}

impl Coalescer {
    fn new(window: Duration) -> Self {
        Self {
            window,
            progress_slots: [
                ProgressSlot::default(),
                ProgressSlot::default(),
                ProgressSlot::default(),
            ],
            assistant_progress: SignalSlot::default(),
            lagged: LaggedSlot::default(),
        }
    }

    fn push(&mut self, event: &TransferEvent, now: Instant) -> Vec<SanitizedEvent> {
        let mut out = Vec::new();
        match event.event_type.as_str() {
            TOPIC_TRANSFER_CHANGED => {
                let record = TransferRecord::from_event(event);
                self.push_transfer(record, now, &mut out);
            }
            TOPIC_TRANSFER_IDLE => {
                self.flush_progress_all(&mut out, true);
                let mut map = Map::new();
                map.insert("seq".to_owned(), Value::from(event.seq));
                out.push(SanitizedEvent {
                    topic: TOPIC_TRANSFER_IDLE,
                    payload: Value::Object(map),
                });
            }
            TOPIC_ASSISTANT_CHANGED => {
                let reason = allowlist_assistant_reason(
                    event
                        .payload
                        .as_object()
                        .and_then(|m| m.get("reason"))
                        .and_then(Value::as_str),
                );
                if reason == "transfer.progress" {
                    self.push_assistant_progress(event.seq, now, &mut out);
                } else {
                    let mut map = Map::new();
                    map.insert("seq".to_owned(), Value::from(event.seq));
                    map.insert("reason".to_owned(), Value::from(reason));
                    out.push(SanitizedEvent {
                        topic: TOPIC_ASSISTANT_CHANGED,
                        payload: Value::Object(map),
                    });
                }
            }
            TOPIC_CLOUD_ACCOUNTS_CHANGED => {
                let reason = allowlist_cloud_accounts_reason(
                    event
                        .payload
                        .as_object()
                        .and_then(|m| m.get("reason"))
                        .and_then(Value::as_str),
                );
                let mut map = Map::new();
                map.insert("seq".to_owned(), Value::from(event.seq));
                map.insert("reason".to_owned(), Value::from(reason));
                out.push(SanitizedEvent {
                    topic: TOPIC_CLOUD_ACCOUNTS_CHANGED,
                    payload: Value::Object(map),
                });
            }
            _ => {}
        }
        out
    }

    fn push_transfer(
        &mut self,
        record: TransferRecord,
        now: Instant,
        out: &mut Vec<SanitizedEvent>,
    ) {
        let slot = &mut self.progress_slots[record.direction.index()];
        if record.state.is_active_progress() {
            let state_changed = slot
                .last_published_state
                .is_some_and(|prev| prev != record.state);
            let window_elapsed = slot
                .last_published_at
                .is_none_or(|last| now.saturating_duration_since(last) >= self.window);

            if state_changed {
                if let Some(pending) = slot.pending.take() {
                    out.push(pending.record.to_sanitized(pending.coalesced));
                }
                slot.last_published_at = Some(now);
                slot.last_published_state = Some(record.state);
                out.push(record.to_sanitized(0));
            } else if window_elapsed {
                let coalesced = slot
                    .pending
                    .take()
                    .map_or(0, |pending| pending.coalesced.saturating_add(1));
                slot.last_published_at = Some(now);
                slot.last_published_state = Some(record.state);
                out.push(record.to_sanitized(coalesced));
            } else {
                let due_at = slot
                    .last_published_at
                    .and_then(|last| last.checked_add(self.window))
                    .unwrap_or(now);
                let coalesced = slot
                    .pending
                    .as_ref()
                    .map_or(0, |pending| pending.coalesced.saturating_add(1));
                slot.pending = Some(PendingProgress {
                    record,
                    coalesced,
                    due_at,
                });
            }
        } else if record.state.is_terminal() {
            let coalesced = slot
                .pending
                .take()
                .map_or(0, |pending| pending.coalesced.saturating_add(1));
            slot.last_published_at = None;
            slot.last_published_state = None;
            out.push(record.to_sanitized(coalesced));
        } else {
            if let Some(pending) = slot.pending.take() {
                out.push(pending.record.to_sanitized(pending.coalesced));
            }
            slot.last_published_at = None;
            slot.last_published_state = None;
            out.push(record.to_sanitized(0));
        }
    }

    fn push_assistant_progress(&mut self, seq: u64, now: Instant, out: &mut Vec<SanitizedEvent>) {
        let window_elapsed = self
            .assistant_progress
            .last_published_at
            .is_none_or(|last| now.saturating_duration_since(last) >= self.window);
        if window_elapsed {
            let coalesced = self
                .assistant_progress
                .pending
                .take()
                .map_or(0, |pending| pending.coalesced.saturating_add(1));
            self.assistant_progress.last_published_at = Some(now);
            out.push(build_assistant_progress(seq, coalesced));
        } else {
            let due_at = self
                .assistant_progress
                .last_published_at
                .and_then(|last| last.checked_add(self.window))
                .unwrap_or(now);
            let coalesced = self
                .assistant_progress
                .pending
                .as_ref()
                .map_or(0, |pending| pending.coalesced.saturating_add(1));
            self.assistant_progress.pending = Some(PendingSignal {
                seq,
                coalesced,
                due_at,
            });
        }
    }

    fn note_lagged(&mut self, dropped: u64, now: Instant) -> Option<SanitizedEvent> {
        if dropped == 0 {
            return None;
        }
        self.lagged.dropped = self.lagged.dropped.saturating_add(dropped);
        let window_elapsed = self
            .lagged
            .last_published_at
            .is_none_or(|last| now.saturating_duration_since(last) >= self.window);
        if window_elapsed {
            let total_dropped = self.lagged.dropped;
            self.lagged.dropped = 0;
            self.lagged.due_at = None;
            self.lagged.last_published_at = Some(now);
            Some(build_lagged_event(total_dropped))
        } else {
            self.lagged.due_at = self
                .lagged
                .last_published_at
                .and_then(|last| last.checked_add(self.window))
                .or(Some(now));
            None
        }
    }

    fn flush_due(&mut self, now: Instant) -> Vec<SanitizedEvent> {
        let mut out = Vec::new();
        for slot in &mut self.progress_slots {
            if slot
                .pending
                .as_ref()
                .is_some_and(|pending| now >= pending.due_at)
            {
                if let Some(pending) = slot.pending.take() {
                    slot.last_published_at = Some(now);
                    slot.last_published_state = Some(pending.record.state);
                    out.push(pending.record.to_sanitized(pending.coalesced));
                }
            }
        }
        if self
            .assistant_progress
            .pending
            .as_ref()
            .is_some_and(|pending| now >= pending.due_at)
        {
            if let Some(pending) = self.assistant_progress.pending.take() {
                self.assistant_progress.last_published_at = Some(now);
                out.push(build_assistant_progress(pending.seq, pending.coalesced));
            }
        }
        if self.lagged.dropped > 0 && self.lagged.due_at.is_some_and(|due| now >= due) {
            let dropped = self.lagged.dropped;
            self.lagged.dropped = 0;
            self.lagged.due_at = None;
            self.lagged.last_published_at = Some(now);
            out.push(build_lagged_event(dropped));
        }
        out
    }

    fn flush_progress_all(&mut self, out: &mut Vec<SanitizedEvent>, reset: bool) {
        for slot in &mut self.progress_slots {
            if let Some(pending) = slot.pending.take() {
                out.push(pending.record.to_sanitized(pending.coalesced));
            }
            if reset {
                slot.last_published_at = None;
                slot.last_published_state = None;
            }
        }
    }

    fn flush_all(&mut self) -> Vec<SanitizedEvent> {
        let mut out = Vec::new();
        self.flush_progress_all(&mut out, true);
        if let Some(pending) = self.assistant_progress.pending.take() {
            out.push(build_assistant_progress(pending.seq, pending.coalesced));
        }
        self.assistant_progress.last_published_at = None;
        if self.lagged.dropped > 0 {
            let dropped = self.lagged.dropped;
            self.lagged.dropped = 0;
            self.lagged.due_at = None;
            self.lagged.last_published_at = None;
            out.push(build_lagged_event(dropped));
        }
        out
    }

    fn next_deadline(&self) -> Option<Instant> {
        let mut earliest: Option<Instant> = None;
        let mut consider = |candidate: Instant| {
            earliest = Some(match earliest {
                Some(current) => current.min(candidate),
                None => candidate,
            });
        };
        for slot in &self.progress_slots {
            if let Some(ref pending) = slot.pending {
                consider(pending.due_at);
            }
        }
        if let Some(ref pending) = self.assistant_progress.pending {
            consider(pending.due_at);
        }
        if self.lagged.dropped > 0 {
            if let Some(due) = self.lagged.due_at {
                consider(due);
            }
        }
        earliest
    }
}

fn build_assistant_progress(seq: u64, coalesced: u64) -> SanitizedEvent {
    let mut map = Map::new();
    map.insert("seq".to_owned(), Value::from(seq));
    map.insert("reason".to_owned(), Value::from("transfer.progress"));
    if coalesced > 0 {
        map.insert("coalesced".to_owned(), Value::from(coalesced));
    }
    SanitizedEvent {
        topic: TOPIC_ASSISTANT_CHANGED,
        payload: Value::Object(map),
    }
}

fn build_lagged_event(dropped: u64) -> SanitizedEvent {
    let mut map = Map::new();
    map.insert("dropped".to_owned(), Value::from(dropped));
    SanitizedEvent {
        topic: TOPIC_TRANSFER_LAGGED,
        payload: Value::Object(map),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mpt_protocol::{json_to_struct, struct_to_json};
    use mpt_supervisor::Supervisor;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn make_event(seq: u64, event_type: &str, payload: Value) -> TransferEvent {
        TransferEvent {
            seq,
            event_type: event_type.to_owned(),
            time: "2026-12-26T04:55:00Z".to_owned(),
            payload,
        }
    }

    fn num(value: &Value, key: &str) -> Option<u64> {
        value.get(key).and_then(Value::as_f64).map(|n| n as u64)
    }

    fn assert_no_sensitive_tokens(text: &str) {
        for forbidden in [
            "secret-report.pdf",
            "C:\\Users\\alice",
            "/Users/alice/private",
            "Bearer ",
            "sk-live-secret",
            "mpt://pair/",
            "mpt://cloud/",
            "alice-laptop",
            "private-device-id",
            "auth-cookie-value",
            "free-form error",
            "raw-body-text",
            "arbitrary.topic",
            "evil-reason",
            "2026-12-26T04:55:00Z",
        ] {
            assert!(
                !text.contains(forbidden),
                "unexpected sensitive string {forbidden:?} leaked in {text}"
            );
        }
    }

    #[test]
    fn sanitizer_strips_paths_secrets_names_messages_peers_and_unknown_fields() {
        let mut coalescer = Coalescer::new(Duration::from_millis(250));
        let now = Instant::now();

        let transfer = make_event(
            7,
            "transfer.changed",
            json!({
                "name": "C:\\Users\\alice\\secret-report.pdf",
                "done": 256,
                "total": 1024,
                "state": "sending",
                "message": "Authorization: Bearer sk-live-secret mpt://pair/abc free-form error",
                "peer": "alice-laptop",
                "direction": "send",
                "delivery": "direct",
                "path": "/Users/alice/private/file.bin",
                "cookie": "auth-cookie-value",
                "deviceId": "private-device-id",
                "text": "raw-body-text"
            }),
        );
        let out = coalescer.push(&transfer, now);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].topic, "transfer.changed");
        let text = out[0].payload.to_string();
        assert_no_sensitive_tokens(&text);
        assert_eq!(
            out[0].payload,
            json!({
                "seq": 7,
                "state": "sending",
                "direction": "send",
                "delivery": "direct",
                "done": 256,
                "total": 1024,
                "percent": 25
            })
        );

        let assistant = make_event(
            8,
            "file-transfer.assistant.changed",
            json!({
                "reason": "evil-reason C:\\Users\\alice\\secret-report.pdf",
                "payload": "raw-body-text"
            }),
        );
        let out = coalescer.push(&assistant, now);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].topic, "file-transfer.assistant.changed");
        assert_eq!(out[0].payload, json!({ "seq": 8, "reason": "other" }));
        assert_no_sensitive_tokens(&out[0].payload.to_string());

        let accounts = make_event(
            9,
            "file-transfer.cloud.accounts.changed",
            json!({
                "reason": "authorization",
                "cookie": "auth-cookie-value",
                "authorizationUrl": "https://example.invalid/?token=sk-live-secret"
            }),
        );
        let out = coalescer.push(&accounts, now);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].topic, "file-transfer.cloud.accounts.changed");
        assert_eq!(
            out[0].payload,
            json!({ "seq": 9, "reason": "authorization" })
        );
        assert_no_sensitive_tokens(&out[0].payload.to_string());

        let idle = make_event(10, "transfer.idle", json!({ "raw": "raw-body-text" }));
        let out = coalescer.push(&idle, now);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].topic, "transfer.idle");
        assert_eq!(out[0].payload, json!({ "seq": 10 }));

        let unknown = make_event(11, "arbitrary.topic", json!({ "token": "sk-live-secret" }));
        assert!(coalescer.push(&unknown, now).is_empty());

        let malformed = make_event(12, "transfer.changed", Value::String("sk-live-secret".into()));
        let out = coalescer.push(&malformed, now);
        assert_eq!(out.len(), 1);
        assert_eq!(
            out[0].payload,
            json!({
                "seq": 12,
                "state": "unknown",
                "done": 0,
                "total": 0
            })
        );
    }

    #[test]
    fn coalesces_high_frequency_progress_and_supersedes_on_terminal_preserving_counts() {
        let window = Duration::from_millis(250);
        let mut coalescer = Coalescer::new(window);
        let t0 = Instant::now();

        let progress = |seq, done, total, state, dir| {
            make_event(
                seq,
                "transfer.changed",
                json!({
                    "state": state,
                    "direction": dir,
                    "done": done,
                    "total": total,
                    "name": "C:\\Users\\alice\\secret-report.pdf"
                }),
            )
        };

        // Leading edge publishes immediately.
        let e1 = coalescer.push(&progress(1, 10, 100, "sending", "send"), t0);
        assert_eq!(e1.len(), 1);
        assert_eq!(e1[0].payload["done"], 10);
        assert!(e1[0].payload.get("coalesced").is_none());

        // Burst within window is coalesced into one pending slot.
        assert!(
            coalescer
                .push(
                    &progress(2, 20, 100, "sending", "send"),
                    t0 + Duration::from_millis(10)
                )
                .is_empty()
        );
        assert!(
            coalescer
                .push(
                    &progress(3, 30, 100, "sending", "send"),
                    t0 + Duration::from_millis(20)
                )
                .is_empty()
        );
        assert!(
            coalescer
                .push(
                    &progress(4, 40, 100, "sending", "send"),
                    t0 + Duration::from_millis(30)
                )
                .is_empty()
        );
        assert_eq!(coalescer.next_deadline(), Some(t0 + window));

        // Other direction stays independent and publishes its own leading edge immediately.
        let recv1 = coalescer.push(
            &progress(5, 5, 50, "downloading", "receive"),
            t0 + Duration::from_millis(40),
        );
        assert_eq!(recv1.len(), 1);
        assert_eq!(recv1[0].payload["direction"], "receive");
        assert_eq!(recv1[0].payload["done"], 5);

        // Before deadline nothing flushes.
        assert!(coalescer.flush_due(t0 + Duration::from_millis(249)).is_empty());

        // At deadline the latest send snapshot flushes with coalesced count = 2 (20 and 30 dropped).
        let flushed = coalescer.flush_due(t0 + window);
        assert_eq!(flushed.len(), 1);
        assert_eq!(flushed[0].payload["seq"], 4);
        assert_eq!(flushed[0].payload["done"], 40);
        assert_eq!(flushed[0].payload["coalesced"], 2);
        assert_eq!(coalescer.next_deadline(), None);

        // Two more buffered updates followed by terminal completion supersede pending progress.
        assert!(
            coalescer
                .push(
                    &progress(6, 70, 100, "sending", "send"),
                    t0 + Duration::from_millis(260)
                )
                .is_empty()
        );
        assert!(
            coalescer
                .push(
                    &progress(7, 90, 100, "sending", "send"),
                    t0 + Duration::from_millis(270)
                )
                .is_empty()
        );
        let done = coalescer.push(
            &progress(8, 100, 100, "completed", "send"),
            t0 + Duration::from_millis(280),
        );
        assert_eq!(done.len(), 1);
        assert_eq!(done[0].payload["state"], "completed");
        assert_eq!(done[0].payload["done"], 100);
        assert_eq!(done[0].payload["percent"], 100);
        assert_eq!(done[0].payload["coalesced"], 2);
        assert_eq!(coalescer.next_deadline(), None);

        // State change in same direction flushes pending old state then emits new state immediately.
        let r_start = coalescer.push(
            &progress(9, 10, 100, "sending", "send"),
            t0 + Duration::from_millis(300),
        );
        assert_eq!(r_start.len(), 1);
        assert!(
            coalescer
                .push(
                    &progress(10, 20, 100, "sending", "send"),
                    t0 + Duration::from_millis(310)
                )
                .is_empty()
        );
        let switched = coalescer.push(
            &progress(11, 0, 100, "uploading", "send"),
            t0 + Duration::from_millis(320),
        );
        assert_eq!(switched.len(), 2);
        assert_eq!(switched[0].payload["state"], "sending");
        assert_eq!(switched[0].payload["done"], 20);
        assert_eq!(switched[1].payload["state"], "uploading");
        assert_eq!(switched[1].payload["done"], 0);
    }

    #[test]
    fn coalesces_assistant_progress_and_rate_limits_lag_reports() {
        let window = Duration::from_millis(250);
        let mut coalescer = Coalescer::new(window);
        let t0 = Instant::now();

        let prog = |seq| {
            make_event(
                seq,
                "file-transfer.assistant.changed",
                json!({ "reason": "transfer.progress" }),
            )
        };
        assert_eq!(coalescer.push(&prog(1), t0).len(), 1);
        assert!(coalescer.push(&prog(2), t0 + Duration::from_millis(10)).is_empty());
        assert!(coalescer.push(&prog(3), t0 + Duration::from_millis(20)).is_empty());
        // Non-progress reason bypasses coalescing immediately.
        let received = coalescer.push(
            &make_event(
                4,
                "file-transfer.assistant.changed",
                json!({ "reason": "received" }),
            ),
            t0 + Duration::from_millis(30),
        );
        assert_eq!(received.len(), 1);
        assert_eq!(received[0].payload["reason"], "received");

        // Lagged reports are leading-edge emitted then accumulated within window.
        assert!(coalescer.note_lagged(0, t0).is_none());
        let lag1 = coalescer.note_lagged(12, t0 + Duration::from_millis(40)).unwrap();
        assert_eq!(lag1.topic, "transfer.events.lagged");
        assert_eq!(lag1.payload, json!({ "dropped": 12 }));
        assert!(coalescer.note_lagged(5, t0 + Duration::from_millis(50)).is_none());
        assert!(coalescer.note_lagged(7, t0 + Duration::from_millis(60)).is_none());

        let flushed = coalescer.flush_due(t0 + Duration::from_millis(300));
        assert_eq!(flushed.len(), 2);
        assert_eq!(flushed[0].topic, "file-transfer.assistant.changed");
        assert_eq!(flushed[0].payload["seq"], 3);
        assert_eq!(flushed[0].payload["coalesced"], 1);
        assert_eq!(flushed[1].topic, "transfer.events.lagged");
        assert_eq!(flushed[1].payload, json!({ "dropped": 12 }));
        assert_eq!(coalescer.next_deadline(), None);
    }

    #[test]
    fn clamps_done_and_computes_overflow_safe_percent_and_classifies_lifecycle() {
        assert_eq!(compute_percent(0, 0), None);
        assert_eq!(compute_percent(50, 100), Some(50));
        assert_eq!(compute_percent(150, 100), Some(100));
        assert_eq!(compute_percent(u64::MAX, u64::MAX), Some(100));

        let mut coalescer = Coalescer::new(Duration::from_millis(250));
        let out = coalescer.push(
            &make_event(
                1,
                "transfer.changed",
                json!({
                    "state": "sending",
                    "done": 999,
                    "total": 100
                }),
            ),
            Instant::now(),
        );
        assert_eq!(out[0].payload["done"], 100);
        assert_eq!(out[0].payload["total"], 100);
        assert_eq!(out[0].payload["percent"], 100);

        let evt = |source: &str, topic: &str, payload: Value| HostEvent {
            seq: 1,
            source_id: source.to_owned(),
            r#type: topic.to_owned(),
            time: None,
            payload: Some(json_to_struct(&payload)),
        };
        assert!(is_transfer_lifecycle_event(&evt(MODULE_ID, "command.started", json!({}))));
        assert!(!is_transfer_lifecycle_event(&evt(MODULE_ID, "transfer.changed", json!({}))));
        assert!(!is_transfer_lifecycle_event(&evt("other", "command.started", json!({}))));

        assert_eq!(
            classify_lifecycle_event(&evt(MODULE_ID, "command.started", json!({}))),
            LifecycleAction::ProbeAndRetry
        );
        assert_eq!(
            classify_lifecycle_event(&evt(MODULE_ID, "command.completed", json!({}))),
            LifecycleAction::ProbeOnly
        );
        assert_eq!(
            classify_lifecycle_event(&evt(
                MODULE_ID,
                "service.changed",
                json!({ "kind": "activating" })
            )),
            LifecycleAction::ProbeAndRetry
        );
        assert_eq!(
            classify_lifecycle_event(&evt(
                MODULE_ID,
                "service.changed",
                json!({ "kind": "stopped" })
            )),
            LifecycleAction::Disarm
        );
        assert_eq!(
            classify_lifecycle_event(&evt(
                MODULE_ID,
                "service.changed",
                json!({ "autostart": true })
            )),
            LifecycleAction::ProbeOnly
        );
        assert_eq!(
            classify_lifecycle_event(&evt(MODULE_ID, "module.disabled", json!({}))),
            LifecycleAction::Disarm
        );
    }

    #[tokio::test]
    async fn forward_with_waits_lazily_without_polling_and_attaches_on_core_event() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        let journal = Journal::<HostEvent>::new(64, 65536);
        let shutdown = CancellationToken::new();
        let probes = Arc::new(AtomicUsize::new(0));
        let (tx, rx) = broadcast::channel::<TransferEvent>(16);
        let rx_slot = Arc::new(Mutex::new(Some(rx)));
        let ready = Arc::new(std::sync::atomic::AtomicBool::new(false));

        let probes_c = Arc::clone(&probes);
        let ready_c = Arc::clone(&ready);
        let rx_slot_c = Arc::clone(&rx_slot);
        let journal_c = Arc::clone(&journal);
        let shutdown_c = shutdown.clone();
        let root_c = root.clone();

        let task = tokio::spawn(async move {
            forward_with(
                &root_c,
                &journal_c,
                &shutdown_c,
                move || {
                    probes_c.fetch_add(1, Ordering::SeqCst);
                    if ready_c.load(Ordering::SeqCst) {
                        rx_slot_c.lock().take()
                    } else {
                        None
                    }
                },
                ForwardConfig {
                    coalesce_window: Duration::from_millis(30),
                    retry_delays: const { &[Duration::from_millis(15), Duration::from_millis(25)] },
                },
            )
            .await;
        });

        // Wait briefly while idle: only the single initial probe should have occurred.
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(probes.load(Ordering::SeqCst), 1);

        // Start trigger fires before runtime becomes ready; bounded retry attaches cleanly.
        journal.publish(MODULE_ID, "command.started", json!({ "commandId": "file-transfer.inspect" }));
        tokio::time::sleep(Duration::from_millis(10)).await;
        ready.store(true, Ordering::SeqCst);

        let mut stream = journal.stream(0, shutdown.clone(), |e| e.r#type == "transfer.changed");
        // Wait long enough for bounded retry to attach, then publish a burst.
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(probes.load(Ordering::SeqCst) >= 2);

        let _ = tx.send(make_event(
            1,
            "transfer.changed",
            json!({
                "state": "sending",
                "direction": "send",
                "done": 10,
                "total": 100,
                "name": "C:\\Users\\alice\\secret-report.pdf",
                "message": "Bearer sk-live-secret"
            }),
        ));
        let _ = tx.send(make_event(
            2,
            "transfer.changed",
            json!({ "state": "sending", "direction": "send", "done": 40, "total": 100 }),
        ));
        let _ = tx.send(make_event(
            3,
            "transfer.changed",
            json!({ "state": "sending", "direction": "send", "done": 70, "total": 100 }),
        ));

        let first = tokio::time::timeout(Duration::from_secs(1), stream.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let first_payload = struct_to_json(first.payload.as_ref().unwrap());
        assert_eq!(num(&first_payload, "done"), Some(10));
        assert_no_sensitive_tokens(&first_payload.to_string());

        let flushed = tokio::time::timeout(Duration::from_secs(1), stream.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let flushed_payload = struct_to_json(flushed.payload.as_ref().unwrap());
        assert_eq!(num(&flushed_payload, "done"), Some(70));
        assert_eq!(num(&flushed_payload, "coalesced"), Some(1));

        // Dropping tx simulates runtime shutdown; wait until forwarder parks detached,
        // then verify notify_available wakes it to re-attach without retry polling.
        drop(tx);
        tokio::time::sleep(Duration::from_millis(20)).await;
        let probes_while_detached = probes.load(Ordering::SeqCst);
        let (tx2, rx2) = broadcast::channel::<TransferEvent>(16);
        *rx_slot.lock() = Some(rx2);
        notify_available(&root);
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(probes.load(Ordering::SeqCst) > probes_while_detached);

        let _ = tx2.send(make_event(
            1,
            "transfer.changed",
            json!({ "state": "completed", "direction": "receive", "done": 50, "total": 50, "delivery": "direct" }),
        ));
        let reattached = tokio::time::timeout(Duration::from_secs(1), stream.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let reattached_payload = struct_to_json(reattached.payload.as_ref().unwrap());
        assert_eq!(reattached_payload["state"], "completed");
        assert_eq!(reattached_payload["delivery"], "direct");
        assert_eq!(num(&reattached_payload, "percent"), Some(100));

        shutdown.cancel();
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn forward_reports_bounded_lag_and_flushes_pending_on_shutdown() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        let journal = Journal::<HostEvent>::new(64, 65536);
        let shutdown = CancellationToken::new();
        let (tx, rx) = broadcast::channel::<TransferEvent>(4);
        // Flood before attaching so RecvError::Lagged(16) is deterministic (buffer retains 17..=20).
        for seq in 1..=20 {
            let _ = tx.send(make_event(
                seq,
                "transfer.changed",
                json!({
                    "state": "uploading",
                    "direction": "send",
                    "done": seq,
                    "total": 20,
                    "message": "sk-live-secret"
                }),
            ));
        }

        let mut lagged_stream =
            journal.stream(0, shutdown.clone(), |e| e.r#type == "transfer.events.lagged");
        let mut progress_stream =
            journal.stream(0, CancellationToken::new(), |e| e.r#type == "transfer.changed");

        let rx_slot = Arc::new(Mutex::new(Some(rx)));
        let rx_slot_c = Arc::clone(&rx_slot);
        let journal_c = Arc::clone(&journal);
        let shutdown_c = shutdown.clone();
        let root_c = root.clone();

        let task = tokio::spawn(async move {
            forward_with(
                &root_c,
                &journal_c,
                &shutdown_c,
                move || rx_slot_c.lock().take(),
                ForwardConfig {
                    coalesce_window: Duration::from_secs(5),
                    retry_delays: &[],
                },
            )
            .await;
        });

        let lag = tokio::time::timeout(Duration::from_secs(1), lagged_stream.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let lag_payload = struct_to_json(lag.payload.as_ref().unwrap());
        assert_eq!(num(&lag_payload, "dropped"), Some(16));
        assert_no_sensitive_tokens(&lag_payload.to_string());

        let leading = tokio::time::timeout(Duration::from_secs(1), progress_stream.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let leading_payload = struct_to_json(leading.payload.as_ref().unwrap());
        assert_eq!(num(&leading_payload, "done"), Some(17));
        assert_no_sensitive_tokens(&leading_payload.to_string());

        // Let buffered events 18..=20 enter the coalescer, then flush via shutdown before the 5s window.
        tokio::time::sleep(Duration::from_millis(25)).await;
        shutdown.cancel();
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap();

        let trailing = tokio::time::timeout(Duration::from_secs(1), progress_stream.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let trailing_payload = struct_to_json(trailing.payload.as_ref().unwrap());
        assert_no_sensitive_tokens(&trailing_payload.to_string());
        assert_eq!(num(&trailing_payload, "done"), Some(20));
        assert_eq!(num(&trailing_payload, "coalesced"), Some(2));
    }

    #[tokio::test]
    async fn forward_does_not_auto_start_transfer_runtime_and_stops_on_shutdown() {
        let temp = tempfile::tempdir().unwrap();
        assert!(subscribe_events(temp.path()).is_none());

        let core = crate::Core::with_supervisor(temp.path().to_path_buf(), |specs| {
            Supervisor::new(specs, |_unit, stop| async move {
                stop.cancelled().await;
                Ok(())
            })
        })
        .expect("build test core");

        let task = tokio::spawn(forward(core.clone()));
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(subscribe_events(temp.path()).is_none());

        core.shutdown.cancel();
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap();
        assert!(subscribe_events(temp.path()).is_none());
    }
}
