//! Per-data-root shared runtime context (`CloudContext`) and integration overrides.
//!
//! Each `MPT_DATA_ROOT` gets one isolated `CloudContext` holding durable stores, in-flight
//! cancellation tokens, OpenList runtime handle, cloud account authorizations, relay health,
//! event channel, and wake signals. Tests supply isolated loopback endpoints and
//! `MemorySecretStore` per root, so parallel tests never interfere with each other or the host.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex as StdMutex, RwLock};
use std::time::Duration;

use anyhow::Result;
use chrono::{DateTime, Utc};
use serde_json::{Map, Value, json};
use tokio::sync::{Mutex, Notify, broadcast};
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::models::{
    AssistantIdentity, AssistantItemState, BatchResult, CLOUD_TRANSFER_AVAILABLE_REASON,
    CLOUD_TRANSFER_UNAVAILABLE_REASON, CloudAccount, CloudAccountState, CloudAuthorization,
    ModuleEvent, OwnDevice, PublicInboxIdentity, PublicInboxPairing, default_cloud_providers,
};
use crate::openlist_runtime::OpenListRuntime;
use crate::public_inbox::{InboxRelay, default_inbox_relays};
use crate::public_relay::{PRODUCTION_BASE_URL, PublicRelayClient};
use crate::quark_share::{DEFAULT_OWNER_ORIGIN, DEFAULT_SHARE_ORIGIN, QuarkShareClient};
use crate::redact::{format_rfc3339_o, new_conversation_id, new_hex_key};
use crate::secrets::{MODULE_ID, OsSecretStore, SecretStore};
use crate::stores::{
    AssistantStore, CloudAccountStore, CloudPayloadStore, PublishQueue, TRANSFER_MAX_RECORDS,
    TransferStore, read_own_devices, read_preferences, write_own_devices, write_preferences,
};
use crate::validation::validate_device_id;

/// Optional host hook for publishing downloaded files to an authorized external Downloads directory.
pub trait DownloadPublisher: Send + Sync {
    fn publish_and_locate(&self, path: &Path) -> crate::assistant_sync::BoxFuture<'_, Result<Option<String>>>;
}

/// Per-data-root endpoint and dependency overrides (never global statics).
#[derive(Clone, Default)]
pub struct RuntimeOverrides {
    pub public_relay_base_url: Option<Url>,
    pub tail_relay_base_url: Option<Url>,
    pub inbox_relays: Option<Vec<InboxRelay>>,
    pub fallback_delay: Option<Duration>,
    pub quark_owner_origin: Option<Url>,
    pub quark_share_origin: Option<Url>,
    pub allow_loopback_quark_download: bool,
    pub openlist_executable: Option<PathBuf>,
    pub openlist_port: Option<u16>,
    pub openlist_module_dir: Option<PathBuf>,
    pub secret_store: Option<Arc<dyn SecretStore>>,
    pub download_publisher: Option<Arc<dyn DownloadPublisher>>,
    pub device_name: Option<String>,
    pub local_addresses: Option<Vec<String>>,
    pub receiving_enabled: Option<bool>,
    pub assistant_state_gate: Option<Arc<Mutex<()>>>,
    pub assistant_sync_gate: Option<Arc<Mutex<()>>>,
    pub assistant_bypass_cache: bool,
    pub inbox_gate: Option<Arc<Mutex<()>>>,
    pub publishing_gate: Option<Arc<Mutex<()>>>,
    pub cloud_accounts_bypass_cache: bool,
    pub settings_provider: Option<Arc<dyn Fn() -> Map<String, Value> + Send + Sync>>,
    pub own_devices_provider: Option<Arc<dyn Fn() -> Vec<OwnDevice> + Send + Sync>>,
    pub confirm_own_device_hook: Option<Arc<dyn Fn(String, String, String) + Send + Sync>>,
    pub item_cancel_lookup: Option<Arc<dyn Fn(&str) -> CancellationToken + Send + Sync>>,
    pub relay_event_sink: Option<Arc<dyn Fn(&str, Value) + Send + Sync>>,
}

#[derive(Debug, Default)]
pub struct RelayHealth {
    pub reachable: bool,
    pub checked_at: Option<DateTime<Utc>>,
    pub message: String,
}

#[derive(Debug, Default)]
pub struct InboxRouteHealth {
    pub available: bool,
    pub message: String,
    pub checked_at: Option<DateTime<Utc>>,
}

#[derive(Default)]
pub struct RuntimeMutableState {
    pub settings: Option<Map<String, Value>>,
    pub settings_revision: u64,
    pub automatic_listen_address: bool,
    pub history: Vec<Value>,
    pub active_record: Option<Value>,
    pub progress: Option<Value>,
    pub finished_batch: Option<BatchResult>,
    pub cloud_health: RelayHealth,
    pub assistant_relay_health: RelayHealth,
    pub relay_auth_error: String,
    pub public_room_error: String,
    pub relay_revision: i64,
    pub relay_receipt_scan_ticks: i64,
    pub conversation_id: String,
    pub conversation_key: String,
    pub linked: String,
    pub own_devices: HashMap<String, OwnDevice>,
    pub cloud_accounts: CloudAccountState,
    pub cloud_accounts_loaded: bool,
    pub cloud_authorizations: HashMap<String, CloudAuthorization>,
    pub cloud_preparation_cancels: HashMap<String, CancellationToken>,
    pub inbox_identity: Option<PublicInboxIdentity>,
    pub inbox_message: String,
    pub inbox_checked_at: Option<DateTime<Utc>>,
    pub inbox_revision: i64,
    pub inbox_last_items: usize,
    pub inbox_rejected: usize,
    pub inbox_revisions: HashMap<String, i64>,
    pub inbox_health: HashMap<String, InboxRouteHealth>,
    pub deposit_runs: usize,
    pub deposit_last_error: String,
    pub deposit_confirm_reads: usize,
    pub deposit_confirm_marked: usize,
    pub user_intents: HashMap<String, AssistantItemState>,
    pub item_cancellations: HashMap<String, CancellationToken>,
    pub active_transfer_cancel: Option<CancellationToken>,
    pub active_transfer_running: bool,
    pub last_progress_emit_ms: i64,
}

impl RuntimeMutableState {
    pub fn new() -> Self {
        Self {
            relay_revision: -1,
            inbox_revision: -1,
            settings_revision: 1,
            ..Self::default()
        }
    }
}

pub struct CloudContext {
    pub root: PathBuf,
    pub secrets: Arc<dyn SecretStore>,
    pub overrides: RwLock<RuntimeOverrides>,
    pub transfer_store: Arc<TransferStore>,
    pub publish_queue: Arc<PublishQueue>,
    pub assistant_store: Arc<AssistantStore>,
    pub cloud_account_store: Arc<CloudAccountStore>,
    pub cloud_payload_store: Arc<CloudPayloadStore>,
    pub openlist: Mutex<OpenListRuntime>,
    pub operations_gate: Mutex<()>,
    pub relay_gate: Mutex<()>,
    pub public_enrollment_gate: Mutex<()>,
    pub cloud_account_gate: Mutex<()>,
    pub publishing_gate: Arc<Mutex<()>>,
    pub inbox_gate: Arc<Mutex<()>>,
    pub inbox_item_gate: Mutex<()>,
    pub membership_gate: Mutex<()>,
    pub openlist_running_cache: AtomicBool,
    pub openlist_admin_url_cache: StdMutex<String>,
    pub public_relay_generation: AtomicU64,
    pub receiving_enabled: AtomicBool,
    pub cloud_transport_available: AtomicBool,
    pub seq: AtomicU64,
    pub events: broadcast::Sender<ModuleEvent>,
    pub receive_signal: Notify,
    pub relay_signal: Notify,
    pub inbox_signal: Notify,
    pub deposit_signal: Notify,
    pub cloud_payload_signal: Notify,
    pub receive_poll_cancel: StdMutex<Option<CancellationToken>>,
    pub inbox_poll_cancel: StdMutex<Option<CancellationToken>>,
    pub relay_recovery_cancel: StdMutex<Option<CancellationToken>>,
    pub state: StdMutex<RuntimeMutableState>,
    pub relay_receipt_scan_monotonic: AtomicI64,
}

impl CloudContext {
    pub fn new(root: PathBuf, overrides: RuntimeOverrides) -> Self {
        let secrets = overrides
            .secret_store
            .clone()
            .unwrap_or_else(|| Arc::new(OsSecretStore::for_root(&root)));
        let openlist_dir = root.join("openlist");
        let mut ol = OpenListRuntime::new(openlist_dir);
        if let Some(port) = overrides.openlist_port {
            ol = ol.with_port(port);
        }
        ol = ol
            .with_executable_override(overrides.openlist_executable.clone())
            .with_module_dir(overrides.openlist_module_dir.clone());
        let receiving = overrides.receiving_enabled.unwrap_or(true);
        let (events, _) = broadcast::channel(256);
        let assistant_store = match (
            overrides.assistant_state_gate.clone(),
            overrides.assistant_sync_gate.clone(),
        ) {
            (Some(state_gate), Some(sync_gate)) => Arc::new(
                AssistantStore::new(root.join("assistant")).with_shared_gates(
                    state_gate,
                    sync_gate,
                    overrides.assistant_bypass_cache,
                ),
            ),
            _ => Arc::new(AssistantStore::new(root.join("assistant"))),
        };
        let publishing_gate = overrides
            .publishing_gate
            .clone()
            .unwrap_or_else(|| Arc::new(Mutex::new(())));
        let inbox_gate = overrides
            .inbox_gate
            .clone()
            .unwrap_or_else(|| Arc::new(Mutex::new(())));
        Self {
            transfer_store: Arc::new(TransferStore::new(&root)),
            publish_queue: Arc::new(PublishQueue::new(&root)),
            assistant_store,
            cloud_account_store: Arc::new(CloudAccountStore::new(root.join("cloud-accounts.json"))),
            cloud_payload_store: Arc::new(CloudPayloadStore::new(root.join("cloud-payloads.json"))),
            openlist: Mutex::new(ol),
            operations_gate: Mutex::new(()),
            relay_gate: Mutex::new(()),
            public_enrollment_gate: Mutex::new(()),
            cloud_account_gate: Mutex::new(()),
            publishing_gate,
            inbox_gate,
            inbox_item_gate: Mutex::new(()),
            membership_gate: Mutex::new(()),
            openlist_running_cache: AtomicBool::new(false),
            openlist_admin_url_cache: StdMutex::new(String::new()),
            public_relay_generation: AtomicU64::new(0),
            receiving_enabled: AtomicBool::new(receiving),
            cloud_transport_available: AtomicBool::new(false),
            seq: AtomicU64::new(0),
            events,
            receive_signal: Notify::new(),
            relay_signal: Notify::new(),
            inbox_signal: Notify::new(),
            deposit_signal: Notify::new(),
            cloud_payload_signal: Notify::new(),
            receive_poll_cancel: StdMutex::new(None),
            inbox_poll_cancel: StdMutex::new(None),
            relay_recovery_cancel: StdMutex::new(None),
            state: StdMutex::new(RuntimeMutableState::new()),
            relay_receipt_scan_monotonic: AtomicI64::new(0),
            root,
            secrets,
            overrides: RwLock::new(overrides),
        }
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<ModuleEvent> {
        self.events.subscribe()
    }

    pub fn emit_event(&self, event_type: &str, payload: Value) {
        let next_seq = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
        let sink = self
            .overrides
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .relay_event_sink
            .clone();
        if let Some(cb) = sink {
            cb(event_type, payload.clone());
        }
        let _ = self.events.send(ModuleEvent {
            module_id: MODULE_ID.to_string(),
            seq: next_seq,
            event_type: event_type.to_string(),
            timestamp: Utc::now(),
            payload,
        });
    }

    pub fn openlist_status_snapshot(&self) -> (bool, String) {
        let running = self.openlist_running_cache.load(Ordering::SeqCst);
        let url = self
            .openlist_admin_url_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        (running, url)
    }

    pub fn set_openlist_status_cache(&self, running: bool, admin_url: String) {
        self.openlist_running_cache.store(running, Ordering::SeqCst);
        *self
            .openlist_admin_url_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = admin_url;
    }

    pub fn invalidate_settings_cache(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.settings = None;
    }

    pub fn invalidate_cloud_accounts_cache(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.cloud_accounts_loaded = false;
    }

    pub fn refresh_conversation_from_secrets(&self) -> Result<()> {
        let cid = self.secret("conversation-id")?.unwrap_or_default();
        let key = self.secret("conversation-key")?.unwrap_or_default();
        let linked = self.secret("conversation-linked")?.unwrap_or_default();
        let changed = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let is_diff = st.conversation_id != cid || st.conversation_key != key || st.linked != linked;
            if is_diff {
                st.conversation_id = cid;
                st.conversation_key = key;
                st.linked = linked.clone();
                st.relay_auth_error.clear();
                if linked != "public-denied" {
                    st.public_room_error.clear();
                }
                st.relay_revision = -1;
            }
            is_diff
        };
        if changed {
            self.public_relay_generation.fetch_add(1, Ordering::SeqCst);
            self.interrupt_receive_poll();
            self.signal_assistant();
        }
        Ok(())
    }

    pub fn refresh_inbox_identity_from_secrets(&self) -> Result<()> {
        let saved = self
            .secret("inbox-identity")?
            .and_then(|raw| PublicInboxIdentity::try_parse_json(&raw));
        let changed = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let is_diff = st.inbox_identity != saved;
            if is_diff {
                st.inbox_identity = saved;
            }
            is_diff
        };
        if changed {
            self.interrupt_inbox_poll();
        }
        Ok(())
    }

    pub fn relay_state_json_sync(&self, custom: bool, receiving: bool) -> Value {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let configured =
            custom || (!st.conversation_id.is_empty() && st.conversation_key.len() == 64);
        let (state_str, message) = if !st.relay_auth_error.is_empty() {
            ("unavailable", st.relay_auth_error.clone())
        } else if !configured {
            ("unconfigured", st.assistant_relay_health.message.clone())
        } else if st.assistant_relay_health.checked_at.is_none() {
            ("unknown", "文件助手连接尚未开始同步。".to_string())
        } else if st.assistant_relay_health.reachable {
            ("available", st.assistant_relay_health.message.clone())
        } else {
            ("unavailable", st.assistant_relay_health.message.clone())
        };
        json!({
            "configured": configured,
            "state": state_str,
            "message": message,
            "public": !custom,
            "custom": custom,
            "revision": st.relay_revision.max(0),
            "receiving": receiving,
        })
    }

    pub fn inbox_state_json_sync(&self, custom: bool) -> Value {
        let relay_defs = if custom {
            Vec::new()
        } else {
            self.inbox_relays().unwrap_or_default()
        };
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut message = st.inbox_message.clone();
        let mut available = message.is_empty() && st.inbox_checked_at.is_some();
        let mut routes = Vec::new();
        let mut healthy_route = false;
        for r in &relay_defs {
            let health = st.inbox_health.get(&r.id);
            if health.is_some_and(|h| h.available) {
                healthy_route = true;
            }
            let route_state = match health {
                None => "unknown",
                Some(h) if h.available => "available",
                Some(_) => "unavailable",
            };
            routes.push(json!({
                "id": r.id,
                "state": route_state,
                "message": health.map(|h| h.message.as_str()).unwrap_or(""),
                "revision": st.inbox_revisions.get(&r.id).copied().unwrap_or(-1).max(0),
            }));
        }
        if healthy_route {
            available = true;
            message.clear();
        }
        let configured = st.inbox_identity.is_some();
        let state_str = if !configured {
            "unknown"
        } else if available {
            "available"
        } else if st.inbox_checked_at.is_none() {
            "unknown"
        } else {
            "unavailable"
        };
        json!({
            "configured": configured,
            "id": st.inbox_identity.as_ref().map(|i| i.inbox_id.as_str()).unwrap_or(""),
            "state": state_str,
            "message": message,
            "routes": routes,
            "revision": st.inbox_revision.max(0),
            "lastItems": st.inbox_last_items,
            "rejected": st.inbox_rejected,
            "depositRuns": st.deposit_runs,
            "depositError": st.deposit_last_error,
            "confirmReads": st.deposit_confirm_reads,
            "confirmMarked": st.deposit_confirm_marked,
        })
    }

    pub fn emit_assistant_changed(&self, reason: &str) {
        self.emit_event(
            "file-transfer.assistant.changed",
            json!({ "reason": reason, "at": format_rfc3339_o(Utc::now()) }),
        );
    }

    pub fn emit_cloud_accounts_changed(&self, reason: &str) {
        self.emit_event(
            "file-transfer.cloud.accounts.changed",
            json!({ "reason": reason }),
        );
    }

    pub fn secret(&self, key: &str) -> Result<Option<String>> {
        self.secrets.read(MODULE_ID, key)
    }

    pub fn save_secret(&self, key: &str, value: &str) -> Result<()> {
        self.secrets.save(MODULE_ID, key, value)
    }

    pub fn delete_secret(&self, key: &str) -> Result<()> {
        self.secrets.delete(MODULE_ID, key)
    }

    pub fn public_relay_base(&self) -> Result<Url> {
        let guard = self.overrides.read().unwrap_or_else(|e| e.into_inner());
        match guard.public_relay_base_url {
            Some(ref u) => Ok(u.clone()),
            None => Ok(Url::parse(PRODUCTION_BASE_URL)?),
        }
    }

    pub fn tail_relay_base(&self) -> Result<Option<Url>> {
        let guard = self.overrides.read().unwrap_or_else(|e| e.into_inner());
        if let Some(ref u) = guard.tail_relay_base_url {
            return Ok(Some(u.clone()));
        }
        // When public relay is overridden for tests, avoid dialing production Tail relay.
        if guard.public_relay_base_url.is_some() {
            return Ok(None);
        }
        Ok(Some(Url::parse(crate::public_relay::TAIL_RELAY_BASE_URL)?))
    }

    pub fn inbox_relays(&self) -> Result<Vec<InboxRelay>> {
        let guard = self.overrides.read().unwrap_or_else(|e| e.into_inner());
        if let Some(ref custom) = guard.inbox_relays {
            return Ok(custom.clone());
        }
        default_inbox_relays(guard.public_relay_base_url.as_ref())
    }

    pub fn fallback_delay(&self) -> Duration {
        let guard = self.overrides.read().unwrap_or_else(|e| e.into_inner());
        guard
            .fallback_delay
            .unwrap_or(crate::public_inbox::DEFAULT_FALLBACK_DELAY)
    }

    pub fn new_quark_client(&self) -> Result<QuarkShareClient> {
        let guard = self.overrides.read().unwrap_or_else(|e| e.into_inner());
        let owner = match guard.quark_owner_origin {
            Some(ref u) => u.clone(),
            None => Url::parse(DEFAULT_OWNER_ORIGIN)?,
        };
        let share = match guard.quark_share_origin {
            Some(ref u) => u.clone(),
            None => Url::parse(DEFAULT_SHARE_ORIGIN)?,
        };
        QuarkShareClient::with_origins(owner, share, guard.allow_loopback_quark_download)
    }

    pub fn device_name(&self) -> String {
        let guard = self.overrides.read().unwrap_or_else(|e| e.into_inner());
        if let Some(ref name) = guard.device_name {
            return name.clone();
        }
        std::env::var("COMPUTERNAME")
            .or_else(|_| std::env::var("HOSTNAME"))
            .unwrap_or_else(|_| "MyPowerTools".to_string())
    }

    pub fn platform_name(&self) -> &'static str {
        if cfg!(windows) {
            "windows"
        } else if cfg!(target_os = "macos") {
            "macos"
        } else if cfg!(target_os = "android") {
            "android"
        } else if cfg!(target_os = "linux") {
            "linux"
        } else {
            ""
        }
    }

    /// Reads `preferences.json` lazily without mutating disk on read-only calls.
    pub async fn ensure_settings_loaded(&self) -> Result<Map<String, Value>> {
        let provider = self
            .overrides
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .settings_provider
            .clone();
        if let Some(get_live) = provider {
            return Ok(get_live());
        }
        if let Some(existing) = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .settings
            .clone()
        {
            return Ok(existing);
        }
        let path = self.root.join("preferences.json");
        let mut settings = self.default_settings();
        if let Some(saved) = read_preferences(&path).await? {
            for (k, v) in saved {
                settings.insert(k, v);
            }
        }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.settings.is_none() {
            st.settings = Some(settings.clone());
        }
        Ok(st.settings.clone().unwrap())
    }

    pub fn default_settings(&self) -> Map<String, Value> {
        let mut map = Map::new();
        let id_suffix = crate::redact::new_id_hex_32()
            .map(|s| s[..8].to_string())
            .unwrap_or_else(|_| "00000000".to_string());
        let prefix = if cfg!(target_os = "android") {
            "phone"
        } else {
            "pc"
        };
        map.insert("deviceId".to_string(), json!(format!("{prefix}-{id_suffix}")));
        map.insert(
            "receiveDirectory".to_string(),
            json!(self.root.join("incoming").to_string_lossy().to_string()),
        );
        map.insert("listenAddress".to_string(), json!(""));
        map.insert("peerAddress".to_string(), json!(""));
        map.insert("webDavUrl".to_string(), json!(""));
        map.insert("username".to_string(), json!(""));
        map.insert("recipient".to_string(), json!("android"));
        map.insert("maxReceiveGiB".to_string(), json!(20));
        map.insert("peers".to_string(), json!([]));
        map
    }

    pub async fn persist_settings(&self) -> Result<()> {
        let settings = self.ensure_settings_loaded().await?;
        let mut to_save = settings.clone();
        let auto_listen = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .automatic_listen_address;
        if auto_listen {
            to_save.insert("listenAddress".to_string(), json!(""));
        }
        let path = self.root.join("preferences.json");
        write_preferences(&path, &to_save).await?;
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.settings_revision += 1;
        Ok(())
    }

    pub async fn setting_string(&self, key: &str) -> Result<String> {
        let settings = self.ensure_settings_loaded().await?;
        Ok(settings
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string())
    }

    pub async fn ensure_history_loaded(&self) -> Result<()> {
        let already = !self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .history
            .is_empty();
        if already {
            return Ok(());
        }
        let snap = self.transfer_store.load().await?;
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.history.is_empty() && !snap.records.is_empty() {
            st.history = snap.records;
        }
        let current_seq = self.seq.load(Ordering::SeqCst);
        if (snap.sequence as u64) > current_seq {
            self.seq.store(snap.sequence as u64, Ordering::SeqCst);
        }
        Ok(())
    }

    pub async fn ensure_cloud_accounts_loaded(&self) -> Result<CloudAccountState> {
        let bypass = self
            .overrides
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .cloud_accounts_bypass_cache;
        if !bypass {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.cloud_accounts_loaded {
                return Ok(st.cloud_accounts.clone());
            }
        }
        let loaded = self.cloud_account_store.load().await?;
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.cloud_accounts = loaded.clone();
        st.cloud_accounts_loaded = true;
        Ok(loaded)
    }

    pub async fn load_conversation_secrets_readonly(&self) -> Result<(String, String, String)> {
        let cid = self.secret("conversation-id")?.unwrap_or_default();
        let key = self.secret("conversation-key")?.unwrap_or_default();
        let linked = self.secret("conversation-linked")?.unwrap_or_default();
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !cid.is_empty() {
            st.conversation_id = cid.clone();
        }
        if !key.is_empty() {
            st.conversation_key = key.clone();
        }
        if !linked.is_empty() || st.linked.is_empty() {
            st.linked = linked.clone();
        }
        Ok((
            st.conversation_id.clone(),
            st.conversation_key.clone(),
            st.linked.clone(),
        ))
    }

    pub async fn ensure_conversation(&self) -> Result<(String, String, String)> {
        let (cid, key, linked) = self.load_conversation_secrets_readonly().await?;
        if !cid.is_empty() && key.len() == 64 {
            return Ok((cid, key, linked));
        }
        let new_cid = new_conversation_id()?;
        let new_key = new_hex_key()?;
        self.save_secret("conversation-id", &new_cid)?;
        self.save_secret("conversation-key", &new_key)?;
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.conversation_id = new_cid.clone();
        st.conversation_key = new_key.clone();
        Ok((new_cid, new_key, st.linked.clone()))
    }

    pub async fn ensure_own_devices_loaded(&self, local_device_id: &str) {
        let list = read_own_devices(&self.root.join("own-devices.json"), local_device_id).await;
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.own_devices.is_empty() {
            for d in list {
                st.own_devices.insert(d.device_id.clone(), d);
            }
        }
    }

    pub async fn confirm_own_device(&self, device_id: &str, name: &str, address: &str) -> Result<()> {
        let hook = self
            .overrides
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .confirm_own_device_hook
            .clone();
        if let Some(cb) = hook {
            cb(device_id.to_string(), name.to_string(), address.to_string());
            return Ok(());
        }
        let _guard = self.membership_gate.lock().await;
        let local_id = self.setting_string("deviceId").await?;
        let peer_address = self.find_peer_field(device_id, "address").await;
        let snapshot = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let public_room = st.linked == "public";
            let public_pending = matches!(st.linked.as_str(), "public-pending" | "public-denied");
            if public_room || public_pending || device_id.is_empty() || device_id == local_id {
                return Ok(());
            }
            let existing = st.own_devices.get(device_id);
            let resolved_name = if !name.is_empty() {
                name.to_string()
            } else {
                existing
                    .map(|e| e.name.clone())
                    .unwrap_or_else(|| device_id.to_string())
            };
            let resolved_address = if !peer_address.is_empty() {
                peer_address
            } else if !address.is_empty() {
                address.to_string()
            } else {
                existing.map(|e| e.address.clone()).unwrap_or_default()
            };
            if let Some(ex) = existing {
                if ex.name == resolved_name && ex.address == resolved_address {
                    return Ok(());
                }
            }
            let device = OwnDevice {
                device_id: device_id.to_string(),
                name: resolved_name,
                address: resolved_address,
                confirmed_at: Utc::now(),
            };
            st.own_devices.insert(device_id.to_string(), device);
            st.own_devices.values().cloned().collect::<Vec<_>>()
        };
        write_own_devices(&self.root.join("own-devices.json"), &snapshot).await?;
        self.emit_assistant_changed("own-device");
        Ok(())
    }

    pub fn own_devices_active(&self) -> Vec<OwnDevice> {
        let provider = self
            .overrides
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .own_devices_provider
            .clone();
        if let Some(get_live) = provider {
            return get_live();
        }
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.linked == "public"
            || st.linked == "public-pending"
            || st.linked == "public-denied"
            || st.linked == "public-left"
        {
            return Vec::new();
        }
        st.own_devices.values().cloned().collect()
    }

    pub fn is_linked(&self) -> bool {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.linked == "public"
            || st.linked == "imported"
            || (!matches!(st.linked.as_str(), "public-pending" | "public-denied" | "public-left")
                && !st.own_devices.is_empty())
    }

    pub fn link_state(&self) -> &'static str {
        if self.is_linked() {
            "linked"
        } else if !self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .linked
            .is_empty()
        {
            "waiting"
        } else {
            "none"
        }
    }

    pub async fn custom_relay_configured(&self) -> Result<bool> {
        let linked = self.state.lock().unwrap_or_else(|e| e.into_inner()).linked.clone();
        if linked.starts_with("public") {
            return Ok(false);
        }
        let url = self.setting_string("webDavUrl").await?;
        let user = self.setting_string("username").await?;
        Ok(!url.is_empty() && !user.is_empty())
    }

    pub async fn cloud_only(&self) -> Result<bool> {
        let state = self.ensure_cloud_accounts_loaded().await?;
        Ok(state.preferences.mode == "cloudOnly")
    }

    pub async fn default_cloud_account(&self) -> Result<Option<CloudAccount>> {
        let state = self.ensure_cloud_accounts_loaded().await?;
        let Some(ref default_id) = state.preferences.default_account_id else {
            return Ok(None);
        };
        Ok(state
            .accounts
            .into_iter()
            .find(|a| &a.id == default_id && a.status == "ready"))
    }

    pub async fn find_peer(&self, device_id: &str) -> Option<Map<String, Value>> {
        let settings = self.ensure_settings_loaded().await.ok()?;
        let peers = settings.get("peers")?.as_array()?;
        peers
            .iter()
            .find_map(|item| {
                let obj = item.as_object()?;
                if obj.get("deviceId").and_then(Value::as_str) == Some(device_id) {
                    Some(obj.clone())
                } else {
                    None
                }
            })
    }

    pub async fn find_peer_field(&self, device_id: &str, field: &str) -> String {
        self.find_peer(device_id)
            .await
            .and_then(|p| p.get(field).and_then(Value::as_str).map(String::from))
            .unwrap_or_default()
    }

    pub async fn peer_label(&self, device_id: &str) -> String {
        if device_id.is_empty() {
            return String::new();
        }
        match self.find_peer(device_id).await {
            Some(peer) => {
                let name = peer.get("name").and_then(Value::as_str).unwrap_or("");
                if name.is_empty() {
                    device_id.to_string()
                } else {
                    name.to_string()
                }
            }
            None => device_id.to_string(),
        }
    }

    pub async fn peer_inbox(&self, device_id: &str) -> Result<Option<PublicInboxPairing>> {
        let inbox_id = self.find_peer_field(device_id, "inboxId").await;
        if inbox_id.is_empty() {
            return Ok(None);
        }
        let Some(deposit_key) = self.secret(&format!("inbox-deposit-{device_id}"))? else {
            return Ok(None);
        };
        if deposit_key.len() != 64 {
            return Ok(None);
        }
        Ok(Some(PublicInboxPairing {
            inbox_id,
            deposit_key,
        }))
    }

    pub async fn with_peer(
        &self,
        device_id: &str,
        name: &str,
        address: &str,
        inbox_id: Option<&str>,
    ) -> Result<()> {
        let mut settings = self.ensure_settings_loaded().await?;
        let existing_peers = settings
            .get("peers")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut kept_inbox = String::new();
        let mut updated = Vec::new();
        for node in existing_peers {
            if let Some(obj) = node.as_object() {
                if obj.get("deviceId").and_then(Value::as_str) == Some(device_id) {
                    if let Some(ex) = obj.get("inboxId").and_then(Value::as_str) {
                        if !ex.is_empty() {
                            kept_inbox = ex.to_string();
                        }
                    }
                    continue;
                }
            }
            updated.push(node);
        }
        let mut entry = Map::new();
        entry.insert("deviceId".to_string(), json!(device_id));
        entry.insert("name".to_string(), json!(name));
        entry.insert("address".to_string(), json!(address));
        let final_inbox = match inbox_id {
            Some(i) if !i.is_empty() => i.to_string(),
            _ => kept_inbox,
        };
        if !final_inbox.is_empty() {
            entry.insert("inboxId".to_string(), json!(final_inbox));
        }
        updated.push(Value::Object(entry));
        settings.insert("peers".to_string(), Value::Array(updated));
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .settings = Some(settings);
        self.persist_settings().await
    }

    pub async fn ensure_inbox_identity(&self) -> Result<PublicInboxIdentity> {
        {
            if let Some(existing) = self
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .inbox_identity
                .clone()
            {
                return Ok(existing);
            }
        }
        let _guard = self.inbox_gate.lock().await;
        if let Some(existing) = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .inbox_identity
            .clone()
        {
            return Ok(existing);
        }
        if let Some(saved) = self.secret("inbox-identity")? {
            if let Some(parsed) = PublicInboxIdentity::try_parse_json(&saved) {
                self.state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .inbox_identity = Some(parsed.clone());
                return Ok(parsed);
            }
        }
        let created = PublicInboxIdentity::create_new(None)?;
        self.save_secret("inbox-identity", &created.to_json()?)?;
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .inbox_identity = Some(created.clone());
        Ok(created)
    }

    pub async fn identity(&self) -> Result<AssistantIdentity> {
        let device_id = validate_device_id(&self.setting_string("deviceId").await?)?;
        let cid = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .conversation_id
            .clone();
        Ok(AssistantIdentity {
            device_id,
            name: self.device_name(),
            conversation_id: cid,
        })
    }

    pub fn item_token(&self, item_id: &str) -> CancellationToken {
        let lookup = self
            .overrides
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .item_cancel_lookup
            .clone();
        if let Some(cb) = lookup {
            return cb(item_id);
        }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.item_cancellations
            .entry(item_id.to_string())
            .or_default()
            .clone()
    }

    pub fn cancel_item_token(&self, item_id: &str) {
        let token = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .item_cancellations
            .get(item_id)
            .cloned();
        if let Some(t) = token {
            t.cancel();
        }
    }

    pub fn prune_item_tokens(&self, state: &crate::models::AssistantState) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.item_cancellations.retain(|id, _| {
            match state.find(id) {
                Some(item) => !matches!(
                    item.state,
                    AssistantItemState::Delivered
                        | AssistantItemState::Cancelled
                        | AssistantItemState::Available
                ),
                None => false,
            }
        });
    }

    pub fn note_cloud_reachable(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.cloud_health = RelayHealth {
            reachable: true,
            checked_at: Some(Utc::now()),
            message: String::new(),
        };
    }

    pub fn note_cloud_unreachable(&self, message: String) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.cloud_health = RelayHealth {
            reachable: false,
            checked_at: Some(Utc::now()),
            message,
        };
    }

    pub fn invalidate_cloud_relay(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.cloud_health = RelayHealth::default();
    }

    pub fn note_assistant_relay_health(&self, reachable: bool, message: String) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.assistant_relay_health = RelayHealth {
            reachable,
            checked_at: Some(Utc::now()),
            message,
        };
    }

    pub fn reset_public_relay(&self) {
        self.public_relay_generation.fetch_add(1, Ordering::SeqCst);
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.relay_auth_error.clear();
    }

    pub fn interrupt_receive_poll(&self) {
        let cancel = self
            .receive_poll_cancel
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(c) = cancel {
            c.cancel();
        }
        self.receive_signal.notify_one();
    }

    pub fn interrupt_inbox_poll(&self) {
        let cancel = self
            .inbox_poll_cancel
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(c) = cancel {
            c.cancel();
        }
        self.inbox_signal.notify_one();
    }

    pub fn signal_assistant(&self) {
        self.relay_signal.notify_one();
        self.deposit_signal.notify_one();
        self.receive_signal.notify_one();
    }

    pub fn wake_cloud_payloads(&self) {
        self.cloud_payload_signal.notify_one();
    }

    pub fn advance_receipt_scan(&self) -> DateTime<Utc> {
        let now_ticks = Utc::now().timestamp_micros();
        let next = loop {
            let prev = self.relay_receipt_scan_monotonic.load(Ordering::SeqCst);
            let candidate = now_ticks.max(prev + 1);
            if self
                .relay_receipt_scan_monotonic
                .compare_exchange(prev, candidate, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                break candidate;
            }
        };
        let secs = next.div_euclid(1_000_000);
        let micros = next.rem_euclid(1_000_000) as u32;
        DateTime::from_timestamp(secs, micros * 1_000).unwrap_or_else(Utc::now)
    }

    pub fn record_transfer(
        &self,
        name: &str,
        done: i64,
        total: i64,
        state: &str,
        message: &str,
        direction: &str,
        peer: &str,
        delivery: &str,
    ) {
        let rec = json!({
            "name": name,
            "done": done,
            "total": total,
            "state": state,
            "message": message,
            "time": format_rfc3339_o(Utc::now()),
            "direction": direction,
            "peer": peer,
            "delivery": delivery,
        });
        let terminal = matches!(state, "completed" | "received" | "failed" | "cancelled");
        let snapshot_to_save = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.progress = Some(rec.clone());
            if terminal {
                st.history.push(rec.clone());
                if st.history.len() > TRANSFER_MAX_RECORDS {
                    let drop_n = st.history.len() - TRANSFER_MAX_RECORDS;
                    st.history.drain(0..drop_n);
                }
                Some((st.history.clone(), st.active_record.clone()))
            } else {
                None
            }
        };
        let seq = self.transfer_store.next_sequence();
        self.seq.fetch_max(seq as u64, Ordering::SeqCst);
        self.emit_event("transfer.changed", rec);
        if let Some((records, active)) = snapshot_to_save {
            let store = Arc::clone(&self.transfer_store);
            tokio::spawn(async move {
                let _ = store.save(&records, active.as_ref()).await;
            });
        }
    }

    pub fn set_active_transfer(&self, name: &str) {
        let rec = json!({
            "name": name,
            "done": 0,
            "total": 0,
            "state": "started",
            "message": "",
            "time": format_rfc3339_o(Utc::now()),
            "direction": "",
            "peer": "",
            "delivery": "",
        });
        let (records, active) = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.active_record = Some(rec);
            (st.history.clone(), st.active_record.clone())
        };
        let store = Arc::clone(&self.transfer_store);
        tokio::spawn(async move {
            let _ = store.save(&records, active.as_ref()).await;
        });
    }

    pub fn clear_active_transfer(&self) {
        let records = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.active_record = None;
            st.history.clone()
        };
        let store = Arc::clone(&self.transfer_store);
        tokio::spawn(async move {
            let _ = store.save(&records, None).await;
        });
    }

    pub async fn cloud_account_inspection(&self, native: bool) -> Result<Value> {
        let accounts = self.ensure_cloud_accounts_loaded().await?;
        let transport_avail = self.cloud_transport_available.load(Ordering::SeqCst);
        let mut prefs = accounts.preferences.clone();
        prefs.transfer_available = transport_avail;
        prefs.transfer_unavailable_reason = if transport_avail {
            CLOUD_TRANSFER_AVAILABLE_REASON.to_string()
        } else {
            CLOUD_TRANSFER_UNAVAILABLE_REASON.to_string()
        };
        let ops: Vec<CloudAuthorization> = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cloud_authorizations
            .values()
            .cloned()
            .collect();
        Ok(json!({
            "providers": default_cloud_providers(native),
            "accounts": accounts.accounts,
            "preferences": prefs,
            "operations": ops,
        }))
    }

    pub async fn relay_json(&self) -> Result<Value> {
        let custom = self.custom_relay_configured().await?;
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let configured = custom || (!st.conversation_id.is_empty() && st.conversation_key.len() == 64);
        let (state_str, message) = if !st.relay_auth_error.is_empty() {
            ("unavailable", st.relay_auth_error.clone())
        } else if !configured {
            ("unconfigured", st.assistant_relay_health.message.clone())
        } else if st.assistant_relay_health.checked_at.is_none() {
            ("unknown", "文件助手连接尚未开始同步。".to_string())
        } else if st.assistant_relay_health.reachable {
            ("available", st.assistant_relay_health.message.clone())
        } else {
            ("unavailable", st.assistant_relay_health.message.clone())
        };
        Ok(json!({
            "configured": configured,
            "state": state_str,
            "message": message,
            "public": !custom,
            "custom": custom,
            "revision": st.relay_revision.max(0),
            "receiving": self.receiving_enabled.load(Ordering::SeqCst),
        }))
    }

    pub async fn inbox_json(&self) -> Result<Value> {
        let custom = self.custom_relay_configured().await?;
        let relay_defs = if custom {
            Vec::new()
        } else {
            self.inbox_relays().unwrap_or_default()
        };
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut message = st.inbox_message.clone();
        let mut available = message.is_empty() && st.inbox_checked_at.is_some();
        let mut routes = Vec::new();
        let mut healthy_route = false;
        for r in &relay_defs {
            let health = st.inbox_health.get(&r.id);
            if health.is_some_and(|h| h.available) {
                healthy_route = true;
            }
            let route_state = match health {
                None => "unknown",
                Some(h) if h.available => "available",
                Some(_) => "unavailable",
            };
            routes.push(json!({
                "id": r.id,
                "state": route_state,
                "message": health.map(|h| h.message.as_str()).unwrap_or(""),
                "revision": st.inbox_revisions.get(&r.id).copied().unwrap_or(-1).max(0),
            }));
        }
        if healthy_route {
            available = true;
            message.clear();
        }
        let configured = st.inbox_identity.is_some();
        let state_str = if !configured {
            "unknown"
        } else if available {
            "available"
        } else if st.inbox_checked_at.is_none() {
            "unknown"
        } else {
            "unavailable"
        };
        Ok(json!({
            "configured": configured,
            "id": st.inbox_identity.as_ref().map(|i| i.inbox_id.as_str()).unwrap_or(""),
            "state": state_str,
            "message": message,
            "routes": routes,
            "revision": st.inbox_revision.max(0),
            "lastItems": st.inbox_last_items,
            "rejected": st.inbox_rejected,
            "depositRuns": st.deposit_runs,
            "depositError": st.deposit_last_error,
            "confirmReads": st.deposit_confirm_reads,
            "confirmMarked": st.deposit_confirm_marked,
        }))
    }

    pub async fn cloud_summary_json(&self) -> Result<Value> {
        let url = self.setting_string("webDavUrl").await?;
        let user = self.setting_string("username").await?;
        let configured = !url.is_empty() && !user.is_empty();
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let reachable = if !configured {
            Value::Bool(false)
        } else if st.cloud_health.checked_at.is_some() {
            Value::Bool(st.cloud_health.reachable)
        } else {
            Value::Null
        };
        Ok(json!({
            "configured": configured,
            "reachable": reachable,
            "checkedAt": st.cloud_health.checked_at.map(format_rfc3339_o),
            "message": st.cloud_health.message,
        }))
    }

    pub async fn new_public_relay_client(&self, cid: &str, key: &str) -> Result<PublicRelayClient> {
        let base = self.public_relay_base()?;
        PublicRelayClient::new(cid, key, Some(base))
    }

    pub async fn ensure_registered_public_relay(
        &self,
        cancel: &CancellationToken,
    ) -> Result<Option<PublicRelayClient>> {
        let linked = self.state.lock().unwrap_or_else(|e| e.into_inner()).linked.clone();
        if matches!(linked.as_str(), "public-pending" | "public-denied" | "public-left") {
            return Ok(None);
        }
        let (cid, key, auth_err) = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            (
                st.conversation_id.clone(),
                st.conversation_key.clone(),
                st.relay_auth_error.clone(),
            )
        };
        if cid.is_empty() || key.len() != 64 || !auth_err.is_empty() {
            return Ok(None);
        }
        let generation = self.public_relay_generation.load(Ordering::SeqCst);
        let client = self.new_public_relay_client(&cid, &key).await?;
        if let Err(err) = client.register(cancel).await {
            if let Some(auth) = err.downcast_ref::<crate::public_relay::PublicRelayAuthError>() {
                if self.public_relay_generation.load(Ordering::SeqCst) == generation {
                    let msg = auth.message.clone();
                    self.state
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .relay_auth_error = msg.clone();
                    self.note_assistant_relay_health(false, msg);
                }
                return Ok(None);
            }
            return Err(err);
        }
        if self.public_relay_generation.load(Ordering::SeqCst) != generation {
            return Ok(None);
        }
        Ok(Some(client))
    }
}

static CONTEXTS: LazyLock<StdMutex<HashMap<PathBuf, Arc<CloudContext>>>> =
    LazyLock::new(|| StdMutex::new(HashMap::new()));

fn normalize_root_key(root: &Path) -> PathBuf {
    std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf())
}

pub fn get_or_create_context(root: &Path) -> Arc<CloudContext> {
    let key = normalize_root_key(root);
    let mut map = CONTEXTS.lock().unwrap_or_else(|e| e.into_inner());
    map.entry(key)
        .or_insert_with(|| Arc::new(CloudContext::new(root.to_path_buf(), RuntimeOverrides::default())))
        .clone()
}

pub fn register_context(root: &Path, overrides: RuntimeOverrides) -> Arc<CloudContext> {
    let key = normalize_root_key(root);
    let ctx = Arc::new(CloudContext::new(root.to_path_buf(), overrides));
    let mut map = CONTEXTS.lock().unwrap_or_else(|e| e.into_inner());
    map.insert(key, Arc::clone(&ctx));
    ctx
}

pub fn remove_context(root: &Path) -> Option<Arc<CloudContext>> {
    let key = normalize_root_key(root);
    let mut map = CONTEXTS.lock().unwrap_or_else(|e| e.into_inner());
    map.remove(&key)
}
