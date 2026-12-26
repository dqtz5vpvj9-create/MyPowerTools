use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::{Duration, SystemTime};

use anyhow::{Context, bail};
use serde_json::{Map, Value, json};
use tokio::sync::{Mutex, Notify, broadcast};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::assistant::{
    self, AssistantDraft, AssistantIdentity, AssistantItem, AssistantItemKind, AssistantItemState,
    AssistantPreferences, AssistantReceipt, AssistantState, AssistantStore, MAX_TEXT_CHARACTERS,
    PROV_DIRECT_DEVICE, PROV_DIRECT_SHARED, PROV_PAIRED_INBOX, conversations, has_local_content,
    open_target, preference_rules,
};
use crate::authorization::ReceiveAuthorization;
use crate::batch::{BatchItemResult, display_name, parse_paths};
use crate::codes::{
    CloudConnection, LinkPayload, Pairing, PublicInboxIdentity, new_key_hex,
};
use crate::discovery::{
    DeviceDiscovery, DiscoveredDevice, DiscoveryBeacon, DiscoveryOptions,
};
use crate::encoding::{is_hex_str, new_uuid_n, now_rfc3339, now_unix_ms, parse_rfc3339_ms, random_hex};
use crate::files::{
    PORT as DEFAULT_PORT, commit_file, enumerate_local_addresses, sweep_partials,
    validate_device_id, validate_file_name,
};
use crate::hooks::{CloudFile, ExternalHooks};
use crate::redact::redact_log;
use crate::secrets::{FileSecretStore, SecretStore};
use crate::storage::{
    CLOUD_PENDING_REASON, CloudAccountState, CloudAuthorization, CloudProvider, OwnDevice,
    PublishQueue, SECRET_KEYS, SETTING_KEYS, TransferStore, default_settings, load_cloud_accounts,
    load_own_devices, local_machine_name, max_receive_gib, merge_settings, platform_name,
    read_settings_file, save_cloud_accounts, save_own_devices, set_cloud_default, set_cloud_mode,
    setting_text, validate_settings, write_settings_file,
};
use crate::webdrop::{DEFAULT_IDLE_STOP_DELAY, MAX_TTL, MIN_TTL, SystemWebDropClock, WebDropServer};
use crate::wire::{
    DELIVERED_STATE, DirectReceiver, FILE_ITEM, IMAGE_ITEM, ITEM_KIND, ITEM_VERSION,
    ReceivedItem, ReceiverCallbacks, ReceiverConfig, TEXT_ITEM, WireFrame, probe_peer, send_file,
    send_item,
};

pub const MODULE_ID: &str = "file-transfer";
const SELF_TARGET_NAME: &str = "文件传输助手";
const INBOX_IDENTITY_SECRET: &str = "inbox-identity";
const DIRECT_DELIVERY_LIMIT: usize = 8;
const DIRECT_RETRY_DELAY_MS: i64 = 30_000;
const OFFLINE_RECEIVE_SYNC_SECS: u64 = 60;

pub const COMMANDS: &[&str] = &[
    "file-transfer.inspect",
    "file-transfer.configure",
    "file-transfer.pairing",
    "file-transfer.pair.preview",
    "file-transfer.pair.import",
    "file-transfer.peers.remove",
    "file-transfer.peer.check",
    "file-transfer.receive.start",
    "file-transfer.receive.stop",
    "file-transfer.send.direct",
    "file-transfer.send.cloud",
    "file-transfer.cloud.list",
    "file-transfer.cloud.download",
    "file-transfer.cloud.check",
    "file-transfer.cloud.export",
    "file-transfer.cloud.import",
    "file-transfer.cancel",
    "file-transfer.openlist.start",
    "file-transfer.openlist.connect",
    "file-transfer.openlist.stop",
    "file-transfer.assistant.public.join",
    "file-transfer.assistant.public.leave",
    "file-transfer.assistant.public.private",
    "file-transfer.assistant.storage.inspect",
    "file-transfer.assistant.storage.clean",
    "file-transfer.assistant.inspect",
    "file-transfer.assistant.send",
    "file-transfer.assistant.sync",
    "file-transfer.assistant.retry",
    "file-transfer.assistant.cancel",
    "file-transfer.assistant.open",
    "file-transfer.assistant.devices",
    "file-transfer.assistant.receive.respond",
    "file-transfer.assistant.link.export",
    "file-transfer.assistant.link.preview",
    "file-transfer.assistant.link.import",
    "file-transfer.assistant.preferences.inspect",
    "file-transfer.assistant.preferences.update",
    "file-transfer.cloud.accounts.inspect",
    "file-transfer.cloud.accounts.authorize.begin",
    "file-transfer.cloud.accounts.authorize.status",
    "file-transfer.cloud.accounts.authorize.cancel",
    "file-transfer.cloud.accounts.authorize.complete",
    "file-transfer.cloud.accounts.default",
    "file-transfer.cloud.accounts.pause",
    "file-transfer.cloud.accounts.disconnect",
    "file-transfer.cloud.accounts.folders",
    "file-transfer.cloud.accounts.directory",
    "file-transfer.cloud.accounts.preferences",
    "file-transfer.drop.create",
    "file-transfer.drop.list",
    "file-transfer.drop.revoke",
];

#[derive(Debug, Clone)]
pub struct RuntimeEvent {
    pub seq: u64,
    pub event_type: String,
    pub time: String,
    pub payload: Value,
}

#[derive(Debug, Clone)]
struct PeerCheckState {
    state: String,
    checked_at: String,
    message: String,
}

struct RuntimeState {
    settings: Map<String, Value>,
    automatic_listen_address: bool,
    history: Vec<Value>,
    active: Option<Value>,
    progress: Option<Value>,
    finished_batch: Option<Value>,
    peer_checks: HashMap<String, PeerCheckState>,
    own_devices: HashMap<String, OwnDevice>,
    discovered: HashSet<String>,
    user_intents: HashMap<String, AssistantItemState>,
    direct_attempts: HashMap<String, i64>,
    cloud_accounts: CloudAccountState,
    cloud_authorizations: HashMap<String, CloudAuthorization>,
    cloud_reachable: bool,
    cloud_checked_at: Option<String>,
    cloud_message: String,
    relay_reachable: bool,
    relay_checked_at: Option<String>,
    relay_message: String,
    receiving_enabled: bool,
    receive_note: String,
    beacon_note: String,
    conversation_id: String,
    conversation_key: String,
    linked: String,
    public_room_error: String,
    relay_auth_error: String,
    inbox: Option<PublicInboxIdentity>,
    item_cancellations: HashMap<String, CancellationToken>,
    revision: u64,
    last_progress_event_ms: i64,
    transfer_cancel: Option<CancellationToken>,
    transfer_active: bool,
    disposed: bool,
}

struct Registry {
    runtimes: StdMutex<HashMap<PathBuf, Arc<TransferRuntime>>>,
    hooks: StdMutex<HashMap<PathBuf, ExternalHooks>>,
}

fn registry() -> &'static Registry {
    static REG: OnceLock<Registry> = OnceLock::new();
    REG.get_or_init(|| Registry {
        runtimes: StdMutex::new(HashMap::new()),
        hooks: StdMutex::new(HashMap::new()),
    })
}

fn canonical_root_key(root: &Path) -> PathBuf {
    if let Ok(c) = std::fs::canonicalize(root) {
        return c;
    }
    if root.is_absolute() {
        root.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|d| d.join(root))
            .unwrap_or_else(|_| root.to_path_buf())
    }
}

pub fn register_hooks(root: &Path, hooks: ExternalHooks) -> anyhow::Result<()> {
    std::fs::create_dir_all(root)?;
    let key = canonical_root_key(root);
    let mut hooks_guard = registry().hooks.lock().unwrap_or_else(|e| e.into_inner());
    hooks_guard.insert(key.clone(), hooks.clone());
    drop(hooks_guard);

    let rt_opt = {
        let rt_guard = registry().runtimes.lock().unwrap_or_else(|e| e.into_inner());
        rt_guard.get(&key).cloned()
    };
    if let Some(rt) = rt_opt {
        let mut rt_hooks = rt.hooks.lock().unwrap_or_else(|e| e.into_inner());
        *rt_hooks = hooks;
    }
    Ok(())
}

pub async fn get_or_init_runtime(root: &Path) -> anyhow::Result<Arc<TransferRuntime>> {
    std::fs::create_dir_all(root)
        .with_context(|| format!("failed to create data root {}", root.display()))?;
    let key = canonical_root_key(root);

    // Initialization can open listeners and rescue persisted transfers. Serialize that
    // boundary so two first requests cannot create transient duplicate workers.
    static INIT: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _gate=INIT.lock().await;
    let existing = {
        let guard = registry().runtimes.lock().unwrap_or_else(|e| e.into_inner());
        guard.get(&key).cloned()
    };
    if let Some(rt) = existing {
        return Ok(rt);
    }

    let hooks = {
        let guard = registry().hooks.lock().unwrap_or_else(|e| e.into_inner());
        guard.get(&key).cloned().unwrap_or_default()
    };

    // Initialize before publishing so a corrupt state file aborts cleanly without leaving a partial entry.
    let rt = TransferRuntime::initialize(key.clone(), hooks).await?;
    let mut guard = registry().runtimes.lock().unwrap_or_else(|e| e.into_inner());
    guard.insert(key, Arc::clone(&rt));
    Ok(rt)
}

pub async fn shutdown_runtime(root: &Path) -> anyhow::Result<()> {
    let key = canonical_root_key(root);
    let rt = {
        let mut guard = registry().runtimes.lock().unwrap_or_else(|e| e.into_inner());
        guard.remove(&key)
    };
    if let Some(r) = rt {
        r.shutdown().await;
    }
    Ok(())
}

pub fn subscribe_events(root: &Path) -> Option<broadcast::Receiver<RuntimeEvent>> {
    let key = canonical_root_key(root);
    let guard = registry().runtimes.lock().unwrap_or_else(|e| e.into_inner());
    guard.get(&key).map(|rt| rt.events_tx.subscribe())
}

pub struct TransferRuntime {
    data_root: PathBuf,
    lifetime: CancellationToken,
    hooks: StdMutex<ExternalHooks>,
    secrets: Arc<dyn SecretStore>,
    store: Arc<TransferStore>,
    publishes: Arc<PublishQueue>,
    assistant_store: Arc<AssistantStore>,
    authorization: ReceiveAuthorization,
    inner: StdMutex<RuntimeState>,
    operations: Mutex<()>,
    relay_gate: Mutex<()>,
    direct_gate: Mutex<()>,
    publishing: Arc<Mutex<()>>,
    cloud_account_gate: Mutex<()>,
    inbox_gate: Arc<Mutex<()>>,
    membership_gate: Mutex<()>,
    session: Mutex<Option<Arc<DirectReceiver>>>,
    beacon: Mutex<Option<DiscoveryBeacon>>,
    webdrop: StdMutex<Option<Arc<WebDropServer>>>,
    assistant_signal: Arc<Notify>,
    worker_started: StdMutex<bool>,
    worker_task: Mutex<Option<JoinHandle<()>>>,
    transfer_task: Mutex<Option<JoinHandle<()>>>,
    save_task: Mutex<Option<JoinHandle<()>>>,
    events_tx: broadcast::Sender<RuntimeEvent>,
}

impl TransferRuntime {
    async fn initialize(data_root: PathBuf, hooks: ExternalHooks) -> anyhow::Result<Arc<Self>> {
        std::fs::create_dir_all(&data_root)?;
        let secrets: Arc<dyn SecretStore> = match hooks.secrets.clone() {
            Some(s) => s,
            None if hooks.require_external_secrets => {
                bail!("安全凭据存储未初始化，已拒绝回退到明文密钥文件。");
            }
            None => Arc::new(FileSecretStore::new(&data_root)),
        };

        let cloud_accounts = load_cloud_accounts(&data_root)?;
        let defaults = default_settings(&data_root)?;
        let settings_path = data_root.join("preferences.json");
        let mut settings = if settings_path.exists() {
            let loaded = read_settings_file(&settings_path)?;
            merge_settings(&defaults, &loaded)
        } else {
            defaults
        };

        let automatic_listen_address = setting_text(&settings, "listenAddress")
            .unwrap_or_default()
            .is_empty();
        if automatic_listen_address {
            let addrs = hooks
                .network
                .as_ref()
                .map(|n| n.local_addresses())
                .unwrap_or_else(enumerate_local_addresses);
            if let Some(first) = addrs.first() {
                settings.insert("listenAddress".to_string(), Value::String(first.clone()));
            }
        }

        // Load every durable file BEFORE writing anything so a corrupt file never gets overwritten.
        let store = Arc::new(TransferStore::new(&data_root));
        let publishes = Arc::new(PublishQueue::new(&data_root));
        let snapshot = store.load()?;
        let _ = publishes.load().await?;

        let assistant_store = match (
            hooks.assistant_state_gate.clone(),
            hooks.assistant_sync_gate.clone(),
        ) {
            (Some(state_gate), Some(sync_gate)) => Arc::new(
                AssistantStore::new(&data_root.join("assistant"))
                    .with_shared_gates(state_gate, sync_gate, true),
            ),
            _ => Arc::new(AssistantStore::new(&data_root.join("assistant"))),
        };
        let _ = assistant_store.load().await?;
        let publishing = hooks
            .publishing_gate
            .clone()
            .unwrap_or_else(|| Arc::new(Mutex::new(())));
        let inbox_gate = hooks
            .inbox_gate
            .clone()
            .unwrap_or_else(|| Arc::new(Mutex::new(())));

        let local_device_id = setting_text(&settings, "deviceId")?;
        let own_list = load_own_devices(&data_root, &local_device_id);
        let mut own_devices = HashMap::new();
        for d in own_list {
            own_devices.insert(d.device_id.clone(), d);
        }

        // Persist settings keeping `listenAddress` empty when auto-detected.
        let mut disk_settings = settings.clone();
        if automatic_listen_address {
            disk_settings.insert("listenAddress".to_string(), Value::String(String::new()));
        }
        write_settings_file(&settings_path, &disk_settings)?;

        let mut history = snapshot.records;
        let had_active = snapshot.active.is_some();
        if let Some(ref active) = snapshot.active {
            let name = active
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("传输");
            history.push(record_json(
                name,
                "failed",
                "上次传输未完成（应用或模块已退出）。",
                0,
                0,
                "",
                "",
                "",
            ));
            while history.len() > crate::storage::MAX_HISTORY_RECORDS {
                history.remove(0);
            }
        }

        if secrets.read("receiver-token")?.is_none() {
            secrets.save("receiver-token", &random_hex::<24>()?)?;
        }

        let mut conversation_id = secrets.read("conversation-id")?.unwrap_or_default();
        let mut conversation_key = secrets.read("conversation-key")?.unwrap_or_default();
        let linked = secrets.read("conversation-linked")?.unwrap_or_default();
        if conversation_id.is_empty() || conversation_key.len() != 64 || !is_hex_str(&conversation_key) {
            conversation_id = format!("self-{}", random_hex::<4>()?);
            conversation_key = new_key_hex()?;
            secrets.save("conversation-id", &conversation_id)?;
            secrets.save("conversation-key", &conversation_key)?;
        }

        let saved_inbox = secrets
            .read(INBOX_IDENTITY_SECRET)?
            .and_then(|raw| PublicInboxIdentity::try_parse_json(&raw));

        let receive_dir = setting_text(&settings, "receiveDirectory").unwrap_or_default();
        if !receive_dir.is_empty() {
            sweep_partials(Path::new(&receive_dir));
        }
        sweep_outbox(&data_root);

        let local_name = format_device_name(&local_device_id, hooks.device_name.as_deref());
        let identity = AssistantIdentity {
            device_id: local_device_id,
            name: local_name,
            conversation_id: conversation_id.clone(),
        };
        let _ = assistant_store.configure(identity).await?;

        let (events_tx, _) = broadcast::channel(256);

        let auto_receive = settings
            .get("receivingEnabled")
            .and_then(Value::as_bool)
            .unwrap_or(true);

        let rt = Arc::new(Self {
            data_root,
            lifetime: CancellationToken::new(),
            hooks: StdMutex::new(hooks),
            secrets,
            store,
            publishes,
            assistant_store,
            authorization: ReceiveAuthorization::default(),
            inner: StdMutex::new(RuntimeState {
                settings,
                automatic_listen_address,
                history,
                active: None,
                progress: None,
                finished_batch: None,
                peer_checks: HashMap::new(),
                own_devices,
                discovered: HashSet::new(),
                user_intents: HashMap::new(),
                direct_attempts: HashMap::new(),
                cloud_accounts,
                cloud_authorizations: HashMap::new(),
                cloud_reachable: false,
                cloud_checked_at: None,
                cloud_message: String::new(),
                relay_reachable: false,
                relay_checked_at: None,
                relay_message: String::new(),
                receiving_enabled: auto_receive,
                receive_note: String::new(),
                beacon_note: String::new(),
                conversation_id,
                conversation_key,
                linked,
                public_room_error: String::new(),
                relay_auth_error: String::new(),
                inbox: saved_inbox,
                item_cancellations: HashMap::new(),
                revision: 1,
                last_progress_event_ms: 0,
                transfer_cancel: None,
                transfer_active: false,
                disposed: false,
            }),
            operations: Mutex::new(()),
            relay_gate: Mutex::new(()),
            direct_gate: Mutex::new(()),
            publishing,
            cloud_account_gate: Mutex::new(()),
            inbox_gate,
            membership_gate: Mutex::new(()),
            session: Mutex::new(None),
            beacon: Mutex::new(None),
            webdrop: StdMutex::new(None),
            assistant_signal: Arc::new(Notify::new()),
            worker_started: StdMutex::new(false),
            worker_task: Mutex::new(None),
            transfer_task: Mutex::new(None),
            save_task: Mutex::new(None),
            events_tx,
        });

        if had_active {
            rt.queue_persist().await;
        }
        if auto_receive {
            let _op = rt.operations.lock().await;
            rt.try_start_receive().await;
        }
        Ok(rt)
    }

    pub async fn execute(self: &Arc<Self>, command: &str, args: Value) -> anyhow::Result<Value> {
        let args_obj = match args {
            Value::Object(map) => map,
            Value::Null => Map::new(),
            _ => bail!("命令参数必须是 JSON 对象。"),
        };

        match command {
            "file-transfer.drop.create" => self.cmd_drop_create(&args_obj),
            "file-transfer.drop.list" => Ok(self.cmd_drop_list(&args_obj)),
            "file-transfer.drop.revoke" => self.cmd_drop_revoke(&args_obj),
            "file-transfer.inspect" => Ok(self.cmd_inspect().await),
            "file-transfer.pairing" => self.cmd_pairing().await,
            "file-transfer.pair.preview" => self.cmd_pair_preview(&args_obj),
            "file-transfer.pair.import" => self.cmd_pair_import(&args_obj).await,
            "file-transfer.peer.check" => self.cmd_peer_check(&args_obj).await,
            "file-transfer.peers.remove" => self.cmd_peers_remove(&args_obj).await,
            "file-transfer.configure" => self.cmd_configure(args_obj).await,
            "file-transfer.receive.start" => self.cmd_receive_start().await,
            "file-transfer.receive.stop" => self.cmd_receive_stop().await,
            "file-transfer.send.direct"
            | "file-transfer.send.cloud"
            | "file-transfer.cloud.download" => self.cmd_begin_transfer(command, args_obj).await,
            "file-transfer.cancel" => Ok(self.cmd_cancel()),
            "file-transfer.cloud.check" => self.cmd_cloud_check().await,
            "file-transfer.cloud.list" => self.cmd_cloud_list().await,
            "file-transfer.cloud.export" => self.cmd_cloud_export(),
            "file-transfer.cloud.import" => self.cmd_cloud_import(&args_obj).await,
            "file-transfer.openlist.start" => self.cmd_openlist_start().await,
            "file-transfer.openlist.stop" => self.cmd_openlist_stop().await,
            "file-transfer.openlist.connect" => self.cmd_openlist_connect(&args_obj).await,
            "file-transfer.assistant.storage.inspect" => self.cmd_assistant_storage_inspect().await,
            "file-transfer.assistant.storage.clean" => self.cmd_assistant_storage_clean(&args_obj).await,
            "file-transfer.assistant.inspect" => self.cmd_assistant_inspect().await,
            "file-transfer.assistant.preferences.inspect" => {
                self.cmd_assistant_preferences_inspect().await
            }
            "file-transfer.assistant.preferences.update" => {
                self.cmd_assistant_preferences_update(&args_obj).await
            }
            "file-transfer.assistant.public.join" => self.cmd_public_room("join").await,
            "file-transfer.assistant.public.leave" => self.cmd_public_room("leave").await,
            "file-transfer.assistant.public.private" => self.cmd_public_room("private").await,
            "file-transfer.assistant.send" => self.cmd_assistant_send(&args_obj).await,
            "file-transfer.assistant.sync" => self.cmd_assistant_sync().await,
            "file-transfer.assistant.retry" => self.cmd_assistant_retry(&args_obj).await,
            "file-transfer.assistant.cancel" => self.cmd_assistant_cancel(&args_obj).await,
            "file-transfer.assistant.open" => self.cmd_assistant_open(&args_obj).await,
            "file-transfer.assistant.devices" => self.cmd_assistant_devices().await,
            "file-transfer.assistant.receive.respond" => {
                self.cmd_assistant_receive_respond(&args_obj).await
            }
            "file-transfer.assistant.link.export" => self.cmd_assistant_link_export().await,
            "file-transfer.assistant.link.preview" => self.cmd_assistant_link_preview(&args_obj),
            "file-transfer.assistant.link.import" => self.cmd_assistant_link_import(&args_obj).await,
            cmd if cmd.starts_with("file-transfer.cloud.accounts.") => {
                let sub = &cmd["file-transfer.cloud.accounts.".len()..];
                self.cmd_cloud_accounts(sub, &args_obj).await
            }
            _ => bail!("未知的文件互传操作。"),
        }
    }

    pub async fn run_service(
        self: &Arc<Self>,
        unit: &str,
        cancel: CancellationToken,
    ) -> anyhow::Result<()> {
        match unit {
            "" | "file-transfer" | "file-transfer.service" | "file-transfer.receive"
            | "file-transfer.assistant" => {
                {
                    let _op = self.operations.lock().await;
                    let should_receive = {
                        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                        guard
                            .settings
                            .get("receivingEnabled")
                            .and_then(Value::as_bool)
                            .unwrap_or(true)
                    };
                    if should_receive {
                        self.try_start_receive().await;
                    }
                }
                self.ensure_assistant_worker().await;
                self.assistant_signal.notify_one();

                let mut last_addr = self.setting("listenAddress");
                let mut tick = tokio::time::interval(Duration::from_secs(10));
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                tick.tick().await;

                loop {
                    tokio::select! {
                        _ = cancel.cancelled() => break,
                        _ = self.lifetime.cancelled() => break,
                        _ = tick.tick() => {
                            let (enabled, auto_addr) = {
                                let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                                (guard.receiving_enabled, guard.automatic_listen_address)
                            };
                            if !enabled {
                                continue;
                            }
                            let mut rebound = false;
                            if auto_addr {
                                let detected = self
                                    .local_addresses()
                                    .into_iter()
                                    .next()
                                    .unwrap_or_default();
                                if detected != last_addr {
                                    last_addr = detected.clone();
                                    rebound = true;
                                    let _op = self.operations.lock().await;
                                    if self.is_receiving() {
                                        if let Some(old) = self.session.lock().await.take() {
                                            old.stop().await;
                                        }
                                        {
                                            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                                            guard.settings.insert(
                                                "listenAddress".to_string(),
                                                Value::String(detected),
                                            );
                                        }
                                        self.stop_beacon().await;
                                        self.try_start_receive().await;
                                        self.notify_state_changed("settings");
                                        self.assistant_signal.notify_one();
                                    }
                                }
                            }
                            if !rebound {
                                let session_dead = self
                                    .session
                                    .lock()
                                    .await
                                    .as_ref()
                                    .is_none_or(|s| s.is_finished());
                                if session_dead && !self.setting("listenAddress").is_empty() {
                                    let _op = self.operations.lock().await;
                                    if self.is_receiving() {
                                        self.try_start_receive().await;
                                    }
                                }
                            }
                        }
                    }
                }
                {
                    let _op = self.operations.lock().await;
                    self.stop_receive().await;
                }
                Ok(())
            }
            "file-transfer.webdrop" => {
                tokio::select! {
                    _ = cancel.cancelled() => {},
                    _ = self.lifetime.cancelled() => {},
                }
                self.dispose_webdrop();
                Ok(())
            }
            other => bail!("不支持的后台服务单元：{other}。"),
        }
    }

    pub async fn shutdown(self: &Arc<Self>) {
        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if guard.disposed {
                return;
            }
            guard.disposed = true;
            if let Some(ref tc) = guard.transfer_cancel {
                tc.cancel();
            }
            for token in guard.item_cancellations.values() {
                token.cancel();
            }
            guard.item_cancellations.clear();
        }

        self.lifetime.cancel();
        self.assistant_signal.notify_waiters();

        if let Some(handle) = self.worker_task.lock().await.take() {
            let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
        }
        if let Some(handle) = self.transfer_task.lock().await.take() {
            let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
        }

        self.stop_receive().await;
        self.dispose_webdrop();

        if let Some(save) = self.save_task.lock().await.take() {
            let _ = tokio::time::timeout(Duration::from_secs(5), save).await;
        }
    }

    fn hooks_snapshot(&self) -> ExternalHooks {
        self.hooks.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn notify_state_changed(&self, reason: &str) {
        if let Some(cb) = self.hooks_snapshot().on_state_changed {
            cb(reason);
        }
    }

    pub fn live_settings(&self) -> Map<String, Value> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .settings
            .clone()
    }

    pub fn live_own_devices(&self) -> Vec<OwnDevice> {
        self.own_devices_list()
    }

    pub fn is_receiving(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .receiving_enabled
    }

    pub fn item_cancel_token_for(&self, item_id: &str) -> CancellationToken {
        self.item_cancel_token(item_id)
    }

    pub fn emit_external_event(&self, event_type: &str, payload: Value) {
        let seq = self.store.next_sequence() as u64;
        let _ = self.events_tx.send(RuntimeEvent {
            seq,
            event_type: event_type.to_string(),
            time: now_rfc3339(),
            payload,
        });
    }

    pub async fn confirm_own_device_external(
        &self,
        device_id: &str,
        name: &str,
        address: &str,
    ) -> anyhow::Result<()> {
        self.confirm_own_device(device_id, name, address).await
    }

    pub fn reload_cloud_accounts(&self) -> anyhow::Result<()> {
        let reloaded = load_cloud_accounts(&self.data_root)?;
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.cloud_accounts = reloaded;
        Ok(())
    }

    fn local_addresses(&self) -> Vec<String> {
        let hooks = self.hooks_snapshot();
        match hooks.network {
            Some(net) => net.local_addresses(),
            None => enumerate_local_addresses(),
        }
    }

    fn listen_port(&self) -> u16 {
        self.hooks_snapshot()
            .network
            .map(|n| n.listen_port())
            .unwrap_or(DEFAULT_PORT)
    }

    fn peer_port(&self, device_id: &str, address: &str) -> u16 {
        self.hooks_snapshot()
            .network
            .map(|n| n.peer_port(device_id, address))
            .unwrap_or(DEFAULT_PORT)
    }

    fn setting(&self, key: &str) -> String {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .settings
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    }

    fn device_name(&self) -> String {
        format_device_name(&self.setting("deviceId"), self.hooks_snapshot().device_name.as_deref())
    }

    fn identity(&self) -> AssistantIdentity {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let dev_id = guard
            .settings
            .get("deviceId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        AssistantIdentity {
            name: format_device_name(&dev_id, self.hooks_snapshot().device_name.as_deref()),
            device_id: dev_id,
            conversation_id: guard.conversation_id.clone(),
        }
    }

    fn custom_relay_configured(&self) -> bool {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        !guard.linked.starts_with("public")
            && guard
                .settings
                .get("webDavUrl")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty())
            && guard
                .settings
                .get("username")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty())
    }

    fn cloud_only(&self) -> bool {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.cloud_accounts.preferences.mode == "cloudOnly"
    }

    fn is_linked(&self) -> bool {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let public_room = guard.linked == "public";
        let public_pending = matches!(guard.linked.as_str(), "public-pending" | "public-denied");
        public_room
            || guard.linked == "imported"
            || (!public_pending && guard.linked != "public-left" && !guard.own_devices.is_empty())
    }

    fn link_state(&self) -> &'static str {
        if self.is_linked() {
            "linked"
        } else {
            let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if !guard.linked.is_empty() {
                "waiting"
            } else {
                "none"
            }
        }
    }

    fn own_devices_list(&self) -> Vec<OwnDevice> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(
            guard.linked.as_str(),
            "public" | "public-pending" | "public-denied" | "public-left"
        ) {
            return Vec::new();
        }
        guard.own_devices.values().cloned().collect()
    }

    fn peers_array(&self) -> Vec<Value> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .settings
            .get("peers")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    }

    fn find_peer(&self, device_id: &str) -> Option<Map<String, Value>> {
        self.peers_array().into_iter().find_map(|v| {
            let obj = v.as_object()?;
            if obj.get("deviceId").and_then(Value::as_str) == Some(device_id) {
                Some(obj.clone())
            } else {
                None
            }
        })
    }

    fn known_devices(&self) -> Vec<DiscoveredDevice> {
        let mut devices = Vec::new();
        for node in self.peers_array() {
            let Some(peer) = node.as_object() else {
                continue;
            };
            let device_id = peer_text(peer, "deviceId");
            if device_id.is_empty() {
                continue;
            }
            let address = peer_text(peer, "address");
            let port = self.peer_port(&device_id, &address);
            devices.push(DiscoveredDevice {
                device_id,
                name: peer_text(peer, "name"),
                address,
                port,
                platform: String::new(),
            });
        }
        devices
    }

    fn peer_label(&self, device_id: &str) -> String {
        if device_id.is_empty() {
            return String::new();
        }
        match self.find_peer(device_id) {
            Some(peer) => {
                let name = peer_text(&peer, "name");
                if name.is_empty() {
                    device_id.to_string()
                } else {
                    name
                }
            }
            None => device_id.to_string(),
        }
    }

    fn with_peer(
        &self,
        current_peers: &[Value],
        device_id: &str,
        name: &str,
        address: &str,
        inbox_id: Option<&str>,
    ) -> Value {
        let mut updated = Vec::new();
        let mut kept_inbox = String::new();
        for node in current_peers {
            if let Some(peer) = node.as_object() {
                if peer.get("deviceId").and_then(Value::as_str) == Some(device_id) {
                    let existing = peer_text(peer, "inboxId");
                    if !existing.is_empty() {
                        kept_inbox = existing;
                    }
                    continue;
                }
            }
            updated.push(node.clone());
        }
        let mut entry = Map::new();
        entry.insert("deviceId".to_string(), Value::String(device_id.to_string()));
        entry.insert("name".to_string(), Value::String(name.to_string()));
        entry.insert("address".to_string(), Value::String(address.to_string()));
        let chosen_inbox = inbox_id.filter(|i| !i.is_empty()).unwrap_or(&kept_inbox);
        if !chosen_inbox.is_empty() {
            entry.insert("inboxId".to_string(), Value::String(chosen_inbox.to_string()));
        }
        updated.push(Value::Object(entry));
        Value::Array(updated)
    }

    fn without_peer(&self, current_peers: &[Value], device_id: &str) -> Value {
        let updated: Vec<Value> = current_peers
            .iter()
            .filter(|node| {
                node.as_object()
                    .and_then(|p| p.get("deviceId"))
                    .and_then(Value::as_str)
                    != Some(device_id)
            })
            .cloned()
            .collect();
        Value::Array(updated)
    }

    fn peer_states_json(&self) -> Value {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let peers = guard
            .settings
            .get("peers")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut out = Vec::new();
        for node in peers {
            let Some(peer) = node.as_object() else {
                continue;
            };
            let device_id = peer_text(peer, "deviceId");
            let check = guard.peer_checks.get(&device_id);
            out.push(json!({
                "deviceId": device_id,
                "name": peer_text(peer, "name"),
                "address": peer_text(peer, "address"),
                "state": check.map(|c| c.state.as_str()).unwrap_or("unknown"),
                "checkedAt": check.map(|c| c.checked_at.clone()),
                "message": check.map(|c| c.message.as_str()).unwrap_or(""),
                "supportsControl": false,
            }));
        }
        Value::Array(out)
    }

    fn cloud_summary_json(&self) -> Value {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let configured = guard
            .settings
            .get("webDavUrl")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
            && guard
                .settings
                .get("username")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty());
        let reachable = if configured {
            guard.cloud_checked_at.as_ref().map(|_| guard.cloud_reachable)
        } else {
            Some(false)
        };
        json!({
            "configured": configured,
            "reachable": reachable,
            "checkedAt": guard.cloud_checked_at,
            "message": guard.cloud_message,
        })
    }

    fn relay_json(&self) -> Value {
        let custom = self.custom_relay_configured();
        let receiving = {
            let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.receiving_enabled
        };
        if let Some(summary) = self
            .hooks_snapshot()
            .relay
            .and_then(|r| r.relay_summary(custom, receiving))
        {
            return summary;
        }
        let hook_state = self.hooks_snapshot().relay.and_then(|r| r.relay_state());
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let configured = custom || (!guard.conversation_id.is_empty() && guard.conversation_key.len() == 64);
        let (state, message) = if let Some((hs, hm)) = hook_state {
            (hs, hm)
        } else if !guard.relay_auth_error.is_empty() {
            ("unavailable".to_string(), guard.relay_auth_error.clone())
        } else if !configured {
            ("unconfigured".to_string(), String::new())
        } else if guard.relay_checked_at.is_none() {
            (
                "unknown".to_string(),
                "文件助手连接尚未开始同步。".to_string(),
            )
        } else if guard.relay_reachable {
            ("available".to_string(), guard.relay_message.clone())
        } else {
            ("unavailable".to_string(), guard.relay_message.clone())
        };
        json!({
            "configured": configured,
            "state": state,
            "message": message,
            "public": !custom,
            "custom": custom,
            "revision": 0,
            "receiving": receiving,
        })
    }

    fn inbox_json(&self) -> Value {
        if let Some(val) = self.hooks_snapshot().relay.and_then(|r| r.inbox_state()) {
            return val;
        }
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        json!({
            "configured": guard.inbox.is_some(),
            "id": guard.inbox.as_ref().map(|i| i.inbox_id.as_str()).unwrap_or(""),
            "state": "unknown",
            "message": "",
            "routes": [],
            "revision": 0,
            "lastItems": 0,
            "rejected": 0,
            "depositRuns": 0,
            "depositError": "",
            "confirmReads": 0,
            "confirmMarked": 0,
        })
    }

    fn note_relay_reachable(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.cloud_reachable = true;
        guard.cloud_checked_at = Some(now_rfc3339());
        guard.cloud_message.clear();
    }

    fn note_relay_unreachable(&self, message: &str) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.cloud_reachable = false;
        guard.cloud_checked_at = Some(now_rfc3339());
        guard.cloud_message = redact_log(message);
    }

    fn invalidate_relay(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.cloud_checked_at = None;
        guard.cloud_reachable = false;
        guard.cloud_message.clear();
    }

    fn note_assistant_relay_health(&self, reachable: bool, message: &str) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.relay_reachable = reachable;
        guard.relay_checked_at = Some(now_rfc3339());
        guard.relay_message = redact_log(message);
    }

    fn persist_settings(&self) -> anyhow::Result<()> {
        let path = self.data_root.join("preferences.json");
        let (mut prefs, auto_listen) = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.revision += 1;
            (guard.settings.clone(), guard.automatic_listen_address)
        };
        if auto_listen {
            prefs.insert("listenAddress".to_string(), Value::String(String::new()));
        }
        write_settings_file(&path, &prefs)
    }

    async fn ensure_inbox(&self) -> anyhow::Result<PublicInboxIdentity> {
        {
            let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ref existing) = guard.inbox {
                return Ok(existing.clone());
            }
        }
        let _gate = self.inbox_gate.lock().await;
        {
            let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ref existing) = guard.inbox {
                return Ok(existing.clone());
            }
        }
        if let Some(saved) = self.secrets.read(INBOX_IDENTITY_SECRET)? {
            if let Some(parsed) = PublicInboxIdentity::try_parse_json(&saved) {
                let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                guard.inbox = Some(parsed.clone());
                return Ok(parsed);
            }
        }
        let created = PublicInboxIdentity::create_new(Some(format!("inbox-{}", new_uuid_n()?)))?;
        self.secrets.save(INBOX_IDENTITY_SECRET, &created.to_json()?)?;
        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.inbox = Some(created.clone());
        }
        self.notify_state_changed("inbox");
        Ok(created)
    }

    fn emit_assistant_changed(&self, reason: &str) {
        let seq = self.store.next_sequence() as u64;
        let _ = self.events_tx.send(RuntimeEvent {
            seq,
            event_type: "file-transfer.assistant.changed".to_string(),
            time: now_rfc3339(),
            payload: json!({ "reason": reason, "at": now_rfc3339() }),
        });
    }

    fn notify_transfer_changed(&self, progress: bool) {
        if progress {
            let now = now_unix_ms();
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if now.saturating_sub(guard.last_progress_event_ms) < 250 {
                return;
            }
            guard.last_progress_event_ms = now;
        }
        self.emit_assistant_changed(if progress {
            "transfer.progress"
        } else {
            "transfer.changed"
        });
    }

    fn record_history(&self, item: Value) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.history.push(item);
        while guard.history.len() > crate::storage::MAX_HISTORY_RECORDS {
            guard.history.remove(0);
        }
    }

    fn changed(
        self: &Arc<Self>,
        name: &str,
        done: i64,
        total: i64,
        state: &str,
        message: &str,
        direction: &str,
        peer: &str,
        delivery: &str,
    ) {
        if state == "pending" {
            self.emit_assistant_changed("receive.request");
            return;
        }
        let item = record_json(name, state, message, done, total, direction, peer, delivery);
        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.progress = Some(item.clone());
        }
        let should_persist = matches!(state, "completed" | "received" | "failed" | "cancelled");
        if should_persist {
            self.record_history(item.clone());
            let rt = Arc::clone(self);
            tokio::spawn(async move {
                rt.queue_persist().await;
            });
        }
        let seq = self.store.next_sequence() as u64;
        let _ = self.events_tx.send(RuntimeEvent {
            seq,
            event_type: "transfer.changed".to_string(),
            time: now_rfc3339(),
            payload: item,
        });
    }

    async fn queue_persist(&self) {
        let (records, active) = {
            let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            (guard.history.clone(), guard.active.clone())
        };
        let prev = self.save_task.lock().await.take();
        let store = Arc::clone(&self.store);
        let next = tokio::spawn(async move {
            if let Some(p) = prev {
                let _ = p.await;
            }
            let _ = store.save(records, active).await;
        });
        *self.save_task.lock().await = Some(next);
    }

    async fn confirm_own_device(
        &self,
        device_id: &str,
        name: &str,
        address: &str,
    ) -> anyhow::Result<()> {
        let _gate = self.membership_gate.lock().await;
        let local_id = self.setting("deviceId");
        let peer_addr = self
            .find_peer(device_id)
            .map(|p| peer_text(&p, "address"))
            .unwrap_or_default();

        let (snapshot, changed) = {
            let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if matches!(
                guard.linked.as_str(),
                "public" | "public-pending" | "public-denied"
            ) || device_id.is_empty()
                || device_id == local_id
            {
                return Ok(());
            }
            let existing = guard.own_devices.get(device_id);
            let resolved_name = if !name.is_empty() {
                name.to_string()
            } else {
                existing
                    .map(|e| e.name.clone())
                    .unwrap_or_else(|| device_id.to_string())
            };
            let resolved_addr = if !peer_addr.is_empty() {
                peer_addr
            } else if !address.is_empty() {
                address.to_string()
            } else {
                existing.map(|e| e.address.clone()).unwrap_or_default()
            };
            if let Some(ex) = existing {
                if ex.name == resolved_name && ex.address == resolved_addr {
                    return Ok(());
                }
            }
            let dev = OwnDevice {
                device_id: device_id.to_string(),
                name: resolved_name,
                address: resolved_addr,
                confirmed_at: now_rfc3339(),
            };
            let mut list: Vec<OwnDevice> = guard
                .own_devices
                .values()
                .filter(|r| r.device_id != device_id)
                .cloned()
                .collect();
            list.push(dev.clone());
            ((list, dev), true)
        };
        if changed {
            let (list, dev) = snapshot;
            save_own_devices(&self.data_root, &list)?;
            {
                let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                guard.own_devices.insert(dev.device_id.clone(), dev);
            }
            self.notify_state_changed("own-devices");
            self.emit_assistant_changed("own-device");
        }
        Ok(())
    }

    fn is_conversation_member(&self, device_id: &str) -> bool {
        self.own_devices_list()
            .iter()
            .any(|d| d.device_id == device_id)
    }

    fn item_cancel_token(&self, item_id: &str) -> CancellationToken {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .item_cancellations
            .entry(item_id.to_string())
            .or_default()
            .clone()
    }

    fn prune_item_scopes(&self, state: &AssistantState) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.item_cancellations.retain(|id, _| match state.find(id) {
            Some(item) => !matches!(
                item.state,
                AssistantItemState::Delivered
                    | AssistantItemState::Cancelled
                    | AssistantItemState::Available
            ),
            None => false,
        });
    }

    async fn apply_user_intents(&self) {
        let intents: Vec<(String, AssistantItemState)> = {
            let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if guard.user_intents.is_empty() {
                return;
            }
            guard.user_intents.iter().map(|(k, &v)| (k.clone(), v)).collect()
        };
        let _ = self
            .assistant_store
            .mutate(|state| {
                for (item_id, intent) in &intents {
                    if let Some(item) = state.find_mut(item_id) {
                        if *intent == AssistantItemState::Cancelled {
                            if item.can_cancel() {
                                item.state = *intent;
                            }
                        } else if item.state == AssistantItemState::Failed {
                            item.state = *intent;
                            item.error = None;
                        }
                    }
                }
                Ok(())
            })
            .await;
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        for (item_id, _) in intents {
            guard.user_intents.remove(&item_id);
        }
    }

    async fn ensure_assistant_worker(self: &Arc<Self>) {
        {
            let mut started = self.worker_started.lock().unwrap_or_else(|e| e.into_inner());
            if *started {
                return;
            }
            *started = true;
        }
        let rt = Arc::clone(self);
        let handle = tokio::spawn(async move {
            rt.assistant_worker_loop().await;
        });
        *self.worker_task.lock().await = Some(handle);
    }

    async fn assistant_worker_loop(self: Arc<Self>) {
        loop {
            if self.lifetime.is_cancelled() {
                return;
            }
            let receiving = {
                let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                guard.receiving_enabled
            };
            if receiving {
                tokio::select! {
                    _ = self.lifetime.cancelled() => return,
                    _ = self.assistant_signal.notified() => {},
                    _ = tokio::time::sleep(Duration::from_secs(OFFLINE_RECEIVE_SYNC_SECS)) => {},
                }
            } else {
                tokio::select! {
                    _ = self.lifetime.cancelled() => return,
                    _ = self.assistant_signal.notified() => {},
                }
            }
            if self.lifetime.is_cancelled() {
                return;
            }
            let identity = self.identity();
            if let Ok((_delivered, _pending, has_more)) = self.run_direct_leg(&identity).await {
                if has_more && !self.lifetime.is_cancelled() {
                    let signal = Arc::clone(&self.assistant_signal);
                    let life = self.lifetime.clone();
                    tokio::spawn(async move {
                        tokio::select! {
                            _ = life.cancelled() => {},
                            _ = tokio::time::sleep(Duration::from_millis(250)) => {
                                signal.notify_one();
                            }
                        }
                    });
                }
            }
        }
    }

    async fn run_direct_leg(
        self: &Arc<Self>,
        identity: &AssistantIdentity,
    ) -> anyhow::Result<(i64, i64, bool)> {
        let _gate = self.direct_gate.lock().await;
        let outcome = self.deliver_direct(identity).await;
        self.apply_user_intents().await;
        if let Ok(state) = self.assistant_store.load().await {
            self.prune_item_scopes(&state);
        }
        outcome
    }

    async fn deliver_direct(
        self: &Arc<Self>,
        identity: &AssistantIdentity,
    ) -> anyhow::Result<(i64, i64, bool)> {
        let state = self.assistant_store.load().await?;
        let cloud_only = self.cloud_only();
        let own: Vec<DiscoveredDevice> = self
            .own_devices_list()
            .into_iter()
            .filter(|d| !d.address.is_empty())
            .map(|d| DiscoveredDevice {
                port: self.peer_port(&d.device_id, &d.address),
                device_id: d.device_id,
                name: d.name,
                address: d.address,
                platform: String::new(),
            })
            .collect();
        let peers: Vec<DiscoveredDevice> = self
            .known_devices()
            .into_iter()
            .filter(|d| !d.address.is_empty())
            .collect();

        let mut candidates: Vec<AssistantItem> = state
            .items
            .iter()
            .filter(|item| {
                item.sender_device_id == identity.device_id
                    && (conversations::is_private(item)
                        || conversations::is_shared(item, &identity.conversation_id))
                    && matches!(
                        item.state,
                        AssistantItemState::Queued
                            | AssistantItemState::Sending
                            | AssistantItemState::Stored
                            | AssistantItemState::Failed
                    )
            })
            .cloned()
            .collect();
        candidates.sort_by(|a, b| a.created_at.cmp(&b.created_at));

        let mut delivered = 0i64;
        let mut pending = 0i64;
        let mut attempted = 0usize;

        for item in candidates {
            if self.lifetime.is_cancelled() {
                break;
            }
            if cloud_only && item.kind != AssistantItemKind::Text {
                continue;
            }
            if attempted >= DIRECT_DELIVERY_LIMIT {
                return Ok((delivered, pending, true));
            }
            let targets: Vec<DiscoveredDevice> = match item.target_device_id {
                Some(ref target_id) if !target_id.is_empty() => {
                    let mut list = Vec::new();
                    let mut seen = HashSet::new();
                    for d in peers.iter().chain(own.iter()) {
                        if d.device_id == *target_id && seen.insert(d.device_id.clone()) {
                            list.push(d.clone());
                        }
                    }
                    list
                }
                _ => own.clone(),
            };

            for device in targets {
                if self.lifetime.is_cancelled() {
                    break;
                }
                if item.receipts.iter().any(|r| r.device_id == device.device_id) {
                    continue;
                }
                let attempt_key = format!("{}|{}", item.id, device.device_id);
                let now_ms = now_unix_ms();
                {
                    let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(&last) = guard.direct_attempts.get(&attempt_key) {
                        if now_ms.saturating_sub(last) < DIRECT_RETRY_DELAY_MS {
                            continue;
                        }
                    }
                    guard.direct_attempts.insert(attempt_key, now_ms);
                }
                attempted += 1;

                let reply = self.send_direct_item(&device, &item, identity).await;
                let Some(reply) = reply else {
                    self.note_unreachable_target(&item, &device).await;
                    continue;
                };
                if reply.pending {
                    pending += 1;
                }
                if !reply.ok || reply.state.as_deref() != Some(DELIVERED_STATE) {
                    continue;
                }
                delivered += 1;
                let item_id = item.id.clone();
                let item_is_text = item.kind == AssistantItemKind::Text;
                let item_size = item.size;
                let dev_clone = device.clone();
                let (_st, changed) = self
                    .assistant_store
                    .mutate_if_changed(|current| {
                        let Some(row) = current.find_mut(&item_id) else {
                            return Ok(false);
                        };
                        if row.receipts.iter().any(|r| r.device_id == dev_clone.device_id) {
                            return Ok(false);
                        }
                        row.receipts.retain(|r| r.device_id != dev_clone.device_id);
                        row.receipts.push(AssistantReceipt {
                            item_id: row.id.clone(),
                            device_id: dev_clone.device_id.clone(),
                            device_name: dev_clone.name.clone(),
                            saved_at: now_rfc3339(),
                            bytes: if item_is_text { 0 } else { item_size },
                        });
                        if row.target_device_id.is_some() {
                            row.state = AssistantItemState::Delivered;
                        }
                        current.remember(item_id.clone());
                        Ok(true)
                    })
                    .await?;
                if changed {
                    self.emit_assistant_changed("direct.receipt");
                }
            }
        }
        Ok((delivered, pending, false))
    }

    async fn note_unreachable_target(&self, item: &AssistantItem, device: &DiscoveredDevice) {
        let Some(ref target_id) = item.target_device_id else {
            return;
        };
        if target_id.is_empty() || self.is_conversation_member(target_id) {
            return;
        }
        let item_id = item.id.clone();
        let dev_name = device.name.clone();
        let _ = self
            .assistant_store
            .mutate(|state| {
                if let Some(row) = state.find_mut(&item_id) {
                    if !matches!(
                        row.state,
                        AssistantItemState::Delivered | AssistantItemState::Cancelled
                    ) {
                        row.error = Some(format!(
                            "{dev_name} 不在同一个文件助手会话，且直连不可达；请让对方加入连接码，或稍后重试。"
                        ));
                    }
                }
                Ok(())
            })
            .await;
    }

    async fn send_direct_item(
        self: &Arc<Self>,
        device: &DiscoveredDevice,
        item: &AssistantItem,
        identity: &AssistantIdentity,
    ) -> Option<crate::wire::ItemReply> {
        let scope = self.item_cancel_token(&item.id);
        let child = self.lifetime.child_token();
        let merged = CancellationToken::new();
        let m1 = merged.clone();
        let s1 = scope.clone();
        let c1 = child.clone();
        let watcher = tokio::spawn(async move {
            tokio::select! {
                _ = s1.cancelled() => m1.cancel(),
                _ = c1.cancelled() => m1.cancel(),
                _ = m1.cancelled() => {},
            }
        });

        let private_msg = conversations::is_private(item);
        let token_str = if !private_msg {
            self.inner.lock().unwrap_or_else(|e| e.into_inner()).conversation_key.clone()
        } else {
            self.secrets
                .read(&format!("peer-{}", device.device_id))
                .ok()
                .flatten()
                .unwrap_or_default()
        };

        let payload_path = self.assistant_store.get_payload_path(item).ok().flatten();
        let listen_addr = self.setting("listenAddress");
        let frame = WireFrame {
            version: ITEM_VERSION,
            kind: Some(ITEM_KIND.to_string()),
            token: Some(token_str),
            name: item.name.clone(),
            size: item.size,
            device_id: Some(identity.device_id.clone()),
            item_id: Some(item.id.clone()),
            conversation_id: item.conversation_id.clone(),
            item_kind: Some(
                match item.kind {
                    AssistantItemKind::Text => TEXT_ITEM,
                    AssistantItemKind::Image => IMAGE_ITEM,
                    AssistantItemKind::File => FILE_ITEM,
                }
                .to_string(),
            ),
            text: item.text.clone(),
            sender_name: Some(identity.name.clone()),
            target_device_id: item.target_device_id.clone(),
            platform: None,
            address: Some(listen_addr),
            scope: Some(if private_msg { "device" } else { "shared" }.to_string()),
        };

        let targeted = item
            .target_device_id
            .as_deref()
            .is_some_and(|t| !t.is_empty());
        let budget = if targeted {
            Duration::from_secs(300)
        } else {
            Duration::from_secs(30)
        };
        let connect_budget = if targeted {
            Duration::from_secs(15)
        } else {
            Duration::from_secs(3)
        };

        let rt_prog = Arc::clone(self);
        let item_id_prog = item.id.clone();
        let rt_route = Arc::clone(self);
        let item_id_route = item.id.clone();

        let res = send_item(
            &device.address,
            device.port,
            &frame,
            payload_path.as_deref(),
            budget,
            connect_budget,
            merged.clone(),
            move |done, _| {
                if rt_prog.assistant_store.report_progress(&item_id_prog, done as i64) {
                    rt_prog.notify_transfer_changed(true);
                }
            },
            move || {
                let rt = Arc::clone(&rt_route);
                let id = item_id_route.clone();
                Box::pin(async move {
                    let _ = rt
                        .assistant_store
                        .mutate(|state| {
                            if let Some(row) = state.find_mut(&id) {
                                if row.kind != AssistantItemKind::Text {
                                    row.transport_route = Some("direct".to_string());
                                }
                            }
                            Ok(())
                        })
                        .await;
                    rt.notify_transfer_changed(false);
                })
            },
        )
        .await;

        merged.cancel();
        let _ = watcher.await;
        res.ok()
    }

    async fn try_start_receive(self: &Arc<Self>) {
        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.receiving_enabled = true;
        }
        self.notify_state_changed("receiving");
        if let Err(err) = self.start_receive().await {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.receive_note = redact_log(&err.to_string());
        }
        self.start_beacon().await;
    }

    async fn start_receive(self: &Arc<Self>) -> anyhow::Result<()> {
        {
            let mut session_guard = self.session.lock().await;
            if let Some(current) = session_guard.as_ref() {
                if current.is_finished() {
                    let old = session_guard.take().unwrap();
                    drop(session_guard);
                    old.stop().await;
                } else {
                    return Ok(());
                }
            }
        }

        let mut listen_addr = self.setting("listenAddress");
        if listen_addr.is_empty() {
            if let Some(first) = self.local_addresses().into_iter().next() {
                listen_addr = first.clone();
                let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                guard
                    .settings
                    .insert("listenAddress".to_string(), Value::String(first));
            }
        }
        if listen_addr.is_empty() {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.receive_note.clear();
            return Ok(());
        }

        let token = self
            .secrets
            .read("receiver-token")?
            .ok_or_else(|| anyhow::anyhow!("缺少接收密钥。"))?;
        let receive_dir = PathBuf::from(self.setting("receiveDirectory"));
        let max_gib = {
            let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            max_receive_gib(&guard.settings)?
        };
        let max_bytes = (max_gib as u64) * 1024 * 1024 * 1024;
        let device_id = self.setting("deviceId");
        let device_name = self.device_name();
        let port = self.listen_port();

        let rt_change = Arc::clone(self);
        let rt_publish = Arc::clone(self);
        let rt_trust = Arc::clone(self);
        let rt_consent = Arc::clone(self);
        let rt_dup = Arc::clone(self);
        let rt_item = Arc::clone(self);

        let callbacks = ReceiverCallbacks {
            on_change: Some(Arc::new(move |name, done, total, state, message, peer| {
                let peer_label = rt_change.peer_label(peer);
                let delivery = if state == "received" { "local" } else { "" };
                rt_change.changed(name, done, total, state, message, "receive", &peer_label, delivery);
            })),
            publish: if self.hooks_snapshot().downloads.is_some() {
                Some(Arc::new(move |path, cancel| {
                    let rt = Arc::clone(&rt_publish);
                    Box::pin(async move { rt.publish_with_queue(&path, cancel).await.map(|_| ()) })
                }))
            } else {
                None
            },
            is_trusted: Some(Arc::new(move |tok, dev_id, addr, name, _cancel| {
                let rt = Arc::clone(&rt_trust);
                Box::pin(async move { rt.is_trusted_token(&tok, &dev_id, &addr, &name).await })
            })),
            requires_download_consent: Some(Arc::new(move |item_id, _cancel| {
                let rt = Arc::clone(&rt_consent);
                Box::pin(async move {
                    rt.assistant_store
                        .snapshot()
                        .await
                        .ok()
                        .and_then(|s| s.find(&item_id).map(|i| i.manual_download_only))
                        .unwrap_or(false)
                })
            })),
            is_duplicate: Some(Arc::new(move |item_id, _cancel| {
                let rt = Arc::clone(&rt_dup);
                Box::pin(async move {
                    rt.assistant_store
                        .snapshot()
                        .await
                        .ok()
                        .and_then(|s| {
                            s.find(&item_id).map(|i| {
                                i.state != AssistantItemState::Cancelled && has_local_content(i)
                            })
                        })
                        .unwrap_or(false)
                })
            })),
            on_item: Some(Arc::new(move |received, cancel| {
                let rt = Arc::clone(&rt_item);
                Box::pin(async move { rt.on_received_item(received, cancel).await })
            })),
        };

        let receiver = DirectReceiver::start(
            ReceiverConfig {
                address: listen_addr,
                port,
                token,
                directory: receive_dir,
                maximum_bytes: max_bytes,
                sweep_partials: true,
                device_id,
                device_name,
                platform: platform_name().to_string(),
                authorization: Some(self.authorization.clone()),
                callbacks,
            },
            None,
        )?;
        *self.session.lock().await = Some(Arc::new(receiver));
        let _ = self.retry_publishes().await;
        Ok(())
    }

    async fn stop_receive(&self) {
        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.receiving_enabled = false;
        }
        self.notify_state_changed("receiving");
        if let Some(receiver) = self.session.lock().await.take() {
            receiver.stop().await;
        }
        self.stop_beacon().await;
    }

    async fn start_beacon(&self) {
        let mut guard = self.beacon.lock().await;
        if guard.as_ref().is_some_and(|b| b.is_running()) {
            return;
        }
        if let Some(old) = guard.take() {
            old.stop();
        }
        // Avoid binding shared multicast port when tests override local network hook.
        if self
            .hooks_snapshot()
            .network
            .is_some_and(|n| n.disable_system_discovery())
        {
            return;
        }
        let addr = self.setting("listenAddress");
        if addr.is_empty() {
            let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            st.beacon_note = "尚未连接 Tailscale 网络，本机暂时不能被自动发现。".to_string();
            return;
        }
        let local = DiscoveredDevice {
            device_id: self.setting("deviceId"),
            name: self.device_name(),
            address: addr,
            port: self.listen_port(),
            platform: platform_name().to_string(),
        };
        match DiscoveryBeacon::start(local, crate::discovery::LAN_PORT).await {
            Ok(b) => {
                *guard = Some(b);
                let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                st.beacon_note.clear();
            }
            Err(err) => {
                let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                st.beacon_note = redact_log(&err);
            }
        }
    }

    async fn stop_beacon(&self) {
        if let Some(b) = self.beacon.lock().await.take() {
            b.stop();
        }
    }

    async fn publish_with_queue(
        &self,
        path: &Path,
        cancel: CancellationToken,
    ) -> anyhow::Result<Option<String>> {
        let Some(downloads) = self.hooks_snapshot().downloads else {
            return Ok(None);
        };
        let _gate = self.publishing.lock().await;
        let path_str = path.to_string_lossy().to_string();
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("file")
            .to_string();
        match downloads.publish(path, cancel).await {
            Ok(uri) => {
                let _ = self.publishes.remove(&path_str).await;
                Ok(uri)
            }
            Err(err) => {
                let _ = self.publishes.add(&path_str, &file_name).await;
                Err(err)
            }
        }
    }

    async fn retry_publishes(self: &Arc<Self>) -> anyhow::Result<()> {
        let Some(downloads) = self.hooks_snapshot().downloads else {
            return Ok(());
        };
        let pending = self.publishes.load().await?;
        let _gate = self.publishing.lock().await;
        for entry in pending {
            let p = Path::new(&entry.path);
            if !p.exists() {
                let _ = self.publishes.remove(&entry.path).await;
                continue;
            }
            match downloads.publish(p, self.lifetime.clone()).await {
                Ok(_) => {
                    let _ = self.publishes.remove(&entry.path).await;
                    self.changed(
                        &entry.name,
                        0,
                        0,
                        "received",
                        "已重新发布到系统下载目录。",
                        "",
                        "",
                        "",
                    );
                }
                Err(_) => return Ok(()),
            }
        }
        Ok(())
    }

    async fn is_trusted_token(
        &self,
        presented: &str,
        device_id: &str,
        address: &str,
        name: &str,
    ) -> bool {
        if presented.is_empty() {
            return false;
        }
        let (linked, conv_key) = {
            let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            (guard.linked.clone(), guard.conversation_key.clone())
        };
        if !linked.starts_with("public") && presented == conv_key {
            if !device_id.is_empty() {
                let _ = self.confirm_own_device(device_id, name, address).await;
            }
            return true;
        }
        if device_id.is_empty() {
            return false;
        }
        match self.secrets.read(&format!("peer-{device_id}")) {
            Ok(Some(stored)) => !stored.is_empty() && stored == presented,
            _ => false,
        }
    }

    async fn on_received_item(
        self: &Arc<Self>,
        received: ReceivedItem,
        cancel: CancellationToken,
    ) -> anyhow::Result<()> {
        let current_conv = self
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .conversation_id
            .clone();
        if received.scope.as_deref() == Some("shared") && received.conversation_id != current_conv {
            bail!("收到的共享消息不属于当前会话。");
        }
        let kind = match received.item_kind.as_str() {
            TEXT_ITEM => AssistantItemKind::Text,
            IMAGE_ITEM => AssistantItemKind::Image,
            _ => AssistantItemKind::File,
        };
        let provenance = match received.scope.as_deref() {
            Some("shared") => Some(PROV_DIRECT_SHARED.to_string()),
            Some("device") => Some(PROV_DIRECT_DEVICE.to_string()),
            _ if received.target_device_id.is_none() && !received.conversation_id.is_empty() => {
                Some(PROV_DIRECT_SHARED.to_string())
            }
            _ => None,
        };

        let mut item = AssistantItem {
            id: received.item_id.clone(),
            kind,
            text: if kind == AssistantItemKind::Text {
                received.text
            } else {
                None
            },
            name: received.name.clone(),
            size: received.size,
            created_at: received.at,
            sender_device_id: received.device_id,
            sender_name: received.sender_name,
            target_device_id: received.target_device_id,
            conversation_id: if !received.conversation_id.is_empty() {
                Some(received.conversation_id)
            } else {
                None
            },
            provenance,
            source_relay: None,
            deposit_routes: Vec::new(),
            shared_storage: None,
            shared_request_checked_at: None,
            shared_request_revision: None,
            state: AssistantItemState::Available,
            transport_route: if kind == AssistantItemKind::Text {
                None
            } else {
                Some("direct".to_string())
            },
            bytes_done: received.size,
            local_path: None,
            manual_download_only: false,
            error: None,
            receipts: Vec::new(),
            attempts: 0,
            receipt_at: None,
            receipt_checked_at: None,
        };

        if item.kind != AssistantItemKind::Text {
            let dir = self.assistant_store.get_inbox_directory(&item)?;
            std::fs::create_dir_all(&dir)?;
            let name = match received.path.as_deref() {
                Some(p) if !p.is_empty() => Path::new(p)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("来件")
                    .to_string(),
                _ => validate_file_name(item.name.as_deref().unwrap_or("来件"))?,
            };
            let committed = match received.path.as_deref() {
                Some(spool) if !spool.is_empty() => commit_file(Path::new(spool), &dir, &name)?,
                _ => self.assistant_store.get_inbox_path(&item)?,
            };
            item.local_path = Some(committed.to_string_lossy().to_string());
        }

        let adopted = self.assistant_store.adopt(&self.identity(), item).await?;
        if adopted.kind != AssistantItemKind::Text {
            if let Some(ref adopted_path) = adopted.local_path {
                if let Some(exported) = self
                    .publish_downloaded_item(&adopted, Path::new(adopted_path), cancel)
                    .await
                {
                    let adopted_id = adopted.id.clone();
                    let _ = self
                        .assistant_store
                        .mutate(|state| {
                            if let Some(live) = state.find_mut(&adopted_id) {
                                live.local_path = Some(exported);
                            }
                            Ok(())
                        })
                        .await;
                }
            }
        }
        self.emit_assistant_changed("received");
        self.assistant_signal.notify_one();
        Ok(())
    }

    async fn publish_downloaded_item(
        &self,
        item: &AssistantItem,
        source_path: &Path,
        cancel: CancellationToken,
    ) -> Option<String> {
        if self.hooks_snapshot().downloads.is_none()
            || item.kind == AssistantItemKind::Text
            || !source_path.exists()
        {
            return None;
        }
        let stage_dir = self
            .data_root
            .join("publish")
            .join(new_uuid_n().ok()?);
        if std::fs::create_dir_all(&stage_dir).is_err() {
            return None;
        }
        let file_name = item
            .name
            .as_deref()
            .or_else(|| source_path.file_name().and_then(|n| n.to_str()))
            .and_then(|n| validate_file_name(n).ok())?;
        let copy = stage_dir.join(file_name);
        if std::fs::copy(source_path, &copy).is_err() {
            let _ = std::fs::remove_dir(&stage_dir);
            return None;
        }
        let result = self.publish_with_queue(&copy, cancel).await;
        let ret = match result {
            Ok(Some(uri)) if item.kind != AssistantItemKind::Image => {
                let _ = std::fs::remove_file(source_path);
                if let Some(parent) = source_path.parent() {
                    let _ = std::fs::remove_dir(parent);
                }
                Some(uri)
            }
            _ => None,
        };
        // Non-recursive remove keeps failed queued copies intact for retry.
        let _ = std::fs::remove_dir(&stage_dir);
        ret
    }

    // ---- command handlers ------------------------------------------------------------------

    async fn cmd_inspect(&self) -> Value {
        let session = self.session.lock().await.clone();
        let tailnet_listener = session.as_ref().is_some_and(|s| !s.is_finished());
        let (openlist_running, admin_url) = self
            .hooks_snapshot()
            .cloud
            .map(|c| c.openlist_status())
            .unwrap_or((false, String::new()));
        let cloud_summary = self.cloud_summary_json();
        let relay = self.relay_json();
        let inbox = self.inbox_json();
        let peers = self.peer_states_json();
        let addresses = self.local_addresses();
        let local_name = self.device_name();
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let local_id = guard
            .settings
            .get("deviceId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();

        json!({
            "settings": Value::Object(guard.settings.clone()),
            "addresses": addresses,
            "receiving": guard.receiving_enabled,
            "tailnetListener": tailnet_listener,
            "openListRunning": openlist_running,
            "adminUrl": admin_url,
            "busy": guard.transfer_active,
            "batchResult": guard.finished_batch,
            "progress": guard.progress,
            "history": guard.history,
            "localDeviceId": local_id,
            "localName": local_name,
            "peers": peers,
            "cloud": cloud_summary,
            "assistantRelay": relay,
            "inbox": inbox,
        })
    }

    async fn cmd_pairing(&self) -> anyhow::Result<Value> {
        let mut addr = self.setting("listenAddress");
        if addr.is_empty() {
            if let Some(first) = self.local_addresses().into_iter().next() {
                addr = first.clone();
                let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                guard
                    .settings
                    .insert("listenAddress".to_string(), Value::String(first));
            }
        }
        let my_inbox = self.ensure_inbox().await?;
        let token = self
            .secrets
            .read("receiver-token")?
            .ok_or_else(|| anyhow::anyhow!("缺少接收密钥。"))?;
        let pairing = Pairing {
            device_id: self.setting("deviceId"),
            name: self.device_name(),
            address: addr.clone(),
            token,
            inbox: Some(my_inbox.pairing()),
        };
        Ok(json!({
            "code": pairing.encode()?,
            "kind": "pair",
            "address": addr,
            "inboxId": my_inbox.inbox_id,
        }))
    }

    fn cmd_pair_preview(&self, args: &Map<String, Value>) -> anyhow::Result<Value> {
        let code = read_str(args, "code").unwrap_or_default();
        let preview = Pairing::decode(&code)?;
        Ok(json!({
            "deviceId": preview.device_id,
            "name": preview.name,
            "address": preview.address,
            "hasInbox": preview.inbox.is_some(),
            "inboxId": preview.inbox.as_ref().map(|i| i.inbox_id.as_str()).unwrap_or(""),
        }))
    }

    async fn cmd_pair_import(&self, args: &Map<String, Value>) -> anyhow::Result<Value> {
        let code = read_str(args, "code").unwrap_or_default();
        let paired = Pairing::decode(&code)?;
        if paired.device_id == self.setting("deviceId") {
            bail!("这是本机自己的连接码，请粘贴对方设备生成的连接码。");
        }
        if let Some(ref deposit_inbox) = paired.inbox {
            self.secrets.save(
                &format!("inbox-deposit-{}", paired.device_id),
                &deposit_inbox.deposit_key,
            )?;
        }
        let _op = self.operations.lock().await;
        self.secrets
            .save(&format!("peer-{}", paired.device_id), &paired.token)?;
        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let current_peers = guard
                .settings
                .get("peers")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let updated = self.with_peer(
                &current_peers,
                &paired.device_id,
                &paired.name,
                &paired.address,
                paired.inbox.as_ref().map(|i| i.inbox_id.as_str()),
            );
            guard.settings.insert("peers".to_string(), updated);
            guard.peer_checks.remove(&paired.device_id);
        }
        self.persist_settings()?;
        self.notify_state_changed("settings");
        Ok(json!({
            "paired": paired.name,
            "deviceId": paired.device_id,
            "address": paired.address,
        }))
    }

    async fn cmd_peer_check(&self, args: &Map<String, Value>) -> anyhow::Result<Value> {
        let device_id = required_peer_id(args)?;
        let peer = self
            .find_peer(&device_id)
            .ok_or_else(|| anyhow::anyhow!("未找到该设备，请先导入对方连接码。"))?;
        let address = peer_text(&peer, "address");
        let secret = self.secrets.read(&format!("peer-{device_id}"))?;
        let mut name = peer_text(&peer, "name");

        let (state, message) = if address.is_empty() {
            (
                "unknown".to_string(),
                "该设备没有记录地址，请重新导入对方连接码。".to_string(),
            )
        } else if address.parse::<IpAddr>().is_err() {
            (
                "unknown".to_string(),
                "该设备记录的地址无效，请重新导入对方连接码。".to_string(),
            )
        } else if secret.as_deref().is_none_or(|s| s.is_empty()) {
            (
                "unknown".to_string(),
                "缺少连接密钥，请重新导入对方连接码。".to_string(),
            )
        } else {
            let port = self.peer_port(&device_id, &address);
            let local_id = self.setting("deviceId");
            let probe = probe_peer(
                &address,
                port,
                secret.as_deref().unwrap_or(""),
                &device_id,
                &local_id,
                Duration::from_secs(8),
                self.lifetime.clone(),
            )
            .await?;
            if probe.verified && !probe.name.is_empty() {
                name = probe.name;
            }
            let st = if probe.verified {
                "online"
            } else if probe.reachable {
                "unknown"
            } else {
                "offline"
            };
            (st.to_string(), probe.message)
        };

        let checked_at = now_rfc3339();
        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.peer_checks.insert(
                device_id.clone(),
                PeerCheckState {
                    state: state.clone(),
                    checked_at: checked_at.clone(),
                    message: message.clone(),
                },
            );
        }
        Ok(json!({
            "deviceId": device_id,
            "name": name,
            "address": address,
            "state": state,
            "checkedAt": checked_at,
            "message": message,
            "supportsControl": false,
        }))
    }

    async fn cmd_peers_remove(&self, args: &Map<String, Value>) -> anyhow::Result<Value> {
        let device_id = required_peer_id(args)?;
        let _op = self.operations.lock().await;
        let existing = self
            .find_peer(&device_id)
            .ok_or_else(|| anyhow::anyhow!("未找到要移除的设备。"))?;
        let removed_name = peer_text(&existing, "name");
        self.secrets.delete(&format!("peer-{device_id}"))?;
        let _ = self.secrets.delete(&format!("inbox-deposit-{device_id}"));
        self.authorization.forget_device(&device_id);
        let peer_count = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let current_peers = guard
                .settings
                .get("peers")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let updated = self.without_peer(&current_peers, &device_id);
            let count = updated.as_array().map(Vec::len).unwrap_or(0);
            guard.settings.insert("peers".to_string(), updated);
            if guard.settings.get("lastPeer").and_then(Value::as_str) == Some(device_id.as_str()) {
                guard.settings.remove("lastPeer");
            }
            guard.peer_checks.remove(&device_id);
            count
        };
        self.persist_settings()?;
        self.notify_state_changed("settings");
        Ok(json!({
            "removed": device_id,
            "name": removed_name,
            "peers": peer_count,
        }))
    }

    async fn cmd_configure(self: &Arc<Self>, values: Map<String, Value>) -> anyhow::Result<Value> {
        let _op = self.operations.lock().await;
        {
            let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if guard.transfer_active {
                bail!("请等待当前传输结束，再保存设置。");
            }
        }
        let was_receiving = {
            let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.receiving_enabled
        };
        if was_receiving {
            self.stop_receive().await;
        }
        let apply_res = self.apply_values(values, true);
        if was_receiving && !self.lifetime.is_cancelled() {
            self.try_start_receive().await;
        }
        apply_res?;

        let tailnet_listener = self
            .session
            .lock()
            .await
            .as_ref()
            .is_some_and(|s| !s.is_finished());
        let (receiving, note) = {
            let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            (guard.receiving_enabled, guard.receive_note.clone())
        };
        Ok(json!({
            "saved": true,
            "receiving": receiving,
            "tailnetListener": tailnet_listener,
            "note": note,
        }))
    }

    fn apply_values(&self, values: Map<String, Value>, allow_secrets: bool) -> anyhow::Result<()> {
        for key in values.keys() {
            if allow_secrets && SECRET_KEYS.contains(&key.as_str()) {
                continue;
            }
            if !SETTING_KEYS.contains(&key.as_str()) {
                bail!("不支持设置项：{key}。");
            }
        }

        let mut candidate = values.clone();
        if allow_secrets {
            for sk in SECRET_KEYS {
                candidate.remove(*sk);
            }
        }
        let (merged, prev_webdav, prev_user) = {
            let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let m = merge_settings(&guard.settings, &candidate);
            let pw = setting_text(&guard.settings, "webDavUrl").unwrap_or_default();
            let pu = setting_text(&guard.settings, "username").unwrap_or_default();
            (m, pw, pu)
        };
        validate_settings(&merged)?;

        let mut relay_changed = false;
        if allow_secrets {
            for sk in SECRET_KEYS {
                if let Some(secret) = read_str(&values, sk) {
                    if !secret.is_empty() {
                        self.secrets.save(sk, &secret)?;
                        if *sk == "password" {
                            relay_changed = true;
                        }
                    }
                }
            }
        }

        let new_webdav = setting_text(&merged, "webDavUrl").unwrap_or_default();
        let new_user = setting_text(&merged, "username").unwrap_or_default();
        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if candidate.contains_key("listenAddress") {
                guard.automatic_listen_address =
                    setting_text(&merged, "listenAddress").unwrap_or_default().is_empty();
            }
            guard.settings = merged;
        }
        if relay_changed || new_webdav != prev_webdav || new_user != prev_user {
            self.invalidate_relay();
        }
        let persisted = self.persist_settings();
        if persisted.is_ok() {
            self.notify_state_changed("settings");
        }
        persisted
    }

    fn persist_receive_preference(&self, enabled: bool) {
        let disk_settings = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .settings
                .insert("receivingEnabled".to_string(), Value::Bool(enabled));
            let mut copy = guard.settings.clone();
            if guard.automatic_listen_address {
                copy.insert("listenAddress".to_string(), Value::String(String::new()));
            }
            copy
        };
        let _ = write_settings_file(&self.data_root.join("preferences.json"), &disk_settings);
    }

    async fn cmd_receive_start(self: &Arc<Self>) -> anyhow::Result<Value> {
        let _op = self.operations.lock().await;
        self.persist_receive_preference(true);
        self.try_start_receive().await;
        let tailnet_listener = self
            .session
            .lock()
            .await
            .as_ref()
            .is_some_and(|s| !s.is_finished());
        let (receiving, note) = {
            let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            (guard.receiving_enabled, guard.receive_note.clone())
        };
        Ok(json!({
            "receiving": receiving,
            "tailnetListener": tailnet_listener,
            "note": note,
        }))
    }

    async fn cmd_receive_stop(&self) -> anyhow::Result<Value> {
        let _op = self.operations.lock().await;
        self.persist_receive_preference(false);
        self.stop_receive().await;
        Ok(json!({ "receiving": false }))
    }

    async fn cmd_begin_transfer(
        self: &Arc<Self>,
        command: &str,
        args: Map<String, Value>,
    ) -> anyhow::Result<Value> {
        if self.cloud_only() && command == "file-transfer.send.direct" {
            bail!("{CLOUD_PENDING_REASON}");
        }
        let _op = self.operations.lock().await;
        {
            let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if guard.transfer_active {
                bail!("已有传输正在进行。");
            }
        }
        let is_download = command == "file-transfer.cloud.download";
        let args_val = Value::Object(args.clone());
        let paths = if is_download {
            Vec::new()
        } else {
            parse_paths(&args_val)?
        };
        if !is_download && paths.is_empty() {
            bail!("请先选择文件。");
        }
        let cloud_item: Option<CloudFile> = if is_download {
            let file_val = args
                .get("file")
                .filter(|v| v.is_object())
                .ok_or_else(|| anyhow::anyhow!("请选择要下载的收件文件。"))?;
            Some(serde_json::from_value(file_val.clone()).map_err(|_| anyhow::anyhow!("收件记录无效。"))?)
        } else {
            None
        };

        if let Some(last_peer) = read_str(&args, "peerId") {
            if !last_peer.is_empty() {
                {
                    let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                    guard
                        .settings
                        .insert("lastPeer".to_string(), Value::String(last_peer));
                }
                self.persist_settings()?;
            }
        }

        let name = if let Some(ref item) = cloud_item {
            item.name.clone()
        } else if paths.len() > 1 {
            format!("{} 个文件", paths.len())
        } else {
            display_name(&paths[0])
        };

        let cancel = self.lifetime.child_token();
        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.transfer_cancel = Some(cancel.clone());
            guard.transfer_active = true;
        }

        let rt = Arc::clone(self);
        let cmd = command.to_string();
        let handle = tokio::spawn(async move {
            rt.run_transfer(&cmd, args, paths, cloud_item, name, cancel)
                .await;
        });
        *self.transfer_task.lock().await = Some(handle);
        Ok(json!({ "started": true }))
    }

    async fn run_transfer(
        self: &Arc<Self>,
        command: &str,
        args: Map<String, Value>,
        paths: Vec<String>,
        cloud_item: Option<CloudFile>,
        name: String,
        cancel: CancellationToken,
    ) {
        let batch_id = args
            .get("batchId")
            .and_then(|v| match v {
                Value::String(s) => Some(s.clone()),
                other => Some(other.to_string()),
            })
            .unwrap_or_default();
        let mut outcomes: Vec<Value> = Vec::new();

        self.set_active(&name).await;

        if let Some(item) = cloud_item {
            let sender_label = self.peer_label(&item.sender);
            let res: anyhow::Result<PathBuf> = async {
                let cloud = self
                    .hooks_snapshot()
                    .cloud
                    .ok_or_else(|| anyhow::anyhow!("网盘/OpenList 中转模块尚未接入当前运行时。"))?;
                let conn = self.cloud_connection()?;
                let recv_dir = PathBuf::from(self.setting("receiveDirectory"));
                let dev_id = self.setting("deviceId");
                let rt_prog = Arc::clone(self);
                let prog_name = name.clone();
                let prog_sender = sender_label.clone();
                let on_progress: Arc<dyn Fn(i64, i64) + Send + Sync> = Arc::new(move |done, total| {
                    rt_prog.changed(
                        &prog_name,
                        done,
                        total,
                        "downloading",
                        "",
                        "receive",
                        &prog_sender,
                        "",
                    );
                });
                cloud
                    .download_with_progress(
                        conn,
                        dev_id,
                        item.clone(),
                        recv_dir,
                        on_progress,
                        cancel.clone(),
                    )
                    .await
            }
            .await;
            self.clear_active().await;
            match res {
                Ok(saved) => {
                    if self.hooks_snapshot().downloads.is_some() {
                        if let Err(err) = self.publish_with_queue(&saved, cancel).await {
                            let msg = format!(
                                "文件已下载到收件文件夹，但发布到系统下载目录失败：{} 重新开启接收或重启应用会自动重试发布。",
                                redact_log(&err.to_string())
                            );
                            self.note_relay_reachable();
                            self.changed(&name, 0, 0, "failed", &msg, "receive", &sender_label, "");
                            self.finish_transfer(batch_id, vec![outcome_json("", &name, "failed", "", &sender_label, &msg)]);
                            return;
                        }
                    }
                    self.note_relay_reachable();
                    outcomes.push(outcome_json("", &name, "completed", "relay-downloaded", &sender_label, ""));
                    self.changed(&name, item.size, item.size, "completed", "", "receive", &sender_label, "relay-downloaded");
                }
                Err(err) => {
                    let fallback_state = if cancel.is_cancelled() { "cancelled" } else { "failed" };
                    let fallback_message = redact_log(&err.to_string());
                    outcomes.push(outcome_json("", &name, fallback_state, "", &sender_label, &fallback_message));
                    self.changed(&name, 0, 0, fallback_state, &fallback_message, "receive", &sender_label, "");
                }
            }
            self.finish_transfer(batch_id, outcomes);
            return;
        }

        let is_direct = command == "file-transfer.send.direct";
        let peer_id = read_str(&args, "peerId").unwrap_or_default();
        let peer = if is_direct && !peer_id.is_empty() {
            self.find_peer(&peer_id)
        } else {
            None
        };
        let pairing_token = if is_direct {
            let key = match peer {
                Some(_) => format!("peer-{peer_id}"),
                None => "peerToken".to_string(),
            };
            self.secrets.read(&key).ok().flatten().unwrap_or_default()
        } else {
            String::new()
        };

        if is_direct && pairing_token.is_empty() {
            self.clear_active().await;
            let msg = "请先连接对方设备。";
            self.changed(&name, 0, 0, "failed", msg, "send", "", "");
            let fail_outcomes: Vec<Value> = paths
                .iter()
                .map(|p| outcome_json(p, &display_name(p), "failed", "", "", msg))
                .collect();
            self.finish_transfer(batch_id, fail_outcomes);
            return;
        }

        let address = match peer {
            Some(ref p) => peer_text(p, "address"),
            None => self.setting("peerAddress"),
        };
        let port = self.peer_port(&peer_id, &address);
        let recipient = if !peer_id.is_empty() {
            peer_id.clone()
        } else {
            self.setting("recipient")
        };
        let target_label = self.peer_label(&recipient);
        let delivery = if is_direct { "direct" } else { "relay-uploaded" };
        let local_dev_id = self.setting("deviceId");

        let mut results: Vec<BatchItemResult> = Vec::with_capacity(paths.len());
        for path in &paths {
            let item_name = display_name(path);
            if cancel.is_cancelled() {
                results.push(BatchItemResult {
                    path: path.clone(),
                    name: item_name,
                    ok: false,
                    cancelled: true,
                    message: "已取消。".to_string(),
                });
                continue;
            }
            let rt_prog = Arc::clone(self);
            let prog_name = item_name.clone();
            let prog_target = target_label.clone();
            let mut last_done = 0i64;
            let mut last_total = 0i64;

            let send_res = if is_direct {
                send_file(
                    &address,
                    port,
                    &pairing_token,
                    Path::new(path),
                    &local_dev_id,
                    cancel.clone(),
                    |done, total| {
                        last_done = done as i64;
                        last_total = total as i64;
                        rt_prog.changed(
                            &prog_name,
                            last_done,
                            last_total,
                            "sending",
                            "",
                            "send",
                            &prog_target,
                            "",
                        );
                    },
                )
                .await
                .map(|_| ())
            } else {
                match self.hooks_snapshot().cloud {
                    Some(cloud) => match self.cloud_connection() {
                        Ok(conn) => {
                            let rt_up = Arc::clone(self);
                            let up_name = prog_name.clone();
                            let up_target = prog_target.clone();
                            let on_progress: Arc<dyn Fn(i64, i64) + Send + Sync> =
                                Arc::new(move |done, total| {
                                    rt_up.changed(
                                        &up_name,
                                        done,
                                        total,
                                        "uploading",
                                        "",
                                        "send",
                                        &up_target,
                                        "",
                                    );
                                });
                            cloud
                                .upload_with_progress(
                                    conn,
                                    PathBuf::from(path),
                                    recipient.clone(),
                                    local_dev_id.clone(),
                                    on_progress,
                                    cancel.clone(),
                                )
                                .await
                                .map(|f| {
                                    last_done = f.size;
                                    last_total = f.size;
                                })
                        }
                        Err(err) => Err(err),
                    },
                    None => Err(anyhow::anyhow!("网盘/OpenList 中转模块尚未接入当前运行时。")),
                }
            };

            match send_res {
                Ok(()) => {
                    self.changed(
                        &item_name,
                        last_done,
                        last_total,
                        "completed",
                        "",
                        "send",
                        &target_label,
                        delivery,
                    );
                    results.push(BatchItemResult {
                        path: path.clone(),
                        name: item_name,
                        ok: true,
                        cancelled: false,
                        message: String::new(),
                    });
                }
                Err(err) => {
                    let is_cancelled = cancel.is_cancelled() || err.to_string().contains("操作已取消");
                    results.push(BatchItemResult {
                        path: path.clone(),
                        name: item_name,
                        ok: false,
                        cancelled: is_cancelled,
                        message: redact_log(&err.to_string()),
                    });
                }
            }
        }

        self.clear_active().await;

        let any_ok = results.iter().any(|r| r.ok);
        if is_direct && any_ok && !peer_id.is_empty() {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.peer_checks.insert(
                peer_id.clone(),
                PeerCheckState {
                    state: "online".to_string(),
                    checked_at: now_rfc3339(),
                    message: "对方已接收文件并确认。".to_string(),
                },
            );
        } else if !is_direct && any_ok {
            self.note_relay_reachable();
        }

        for r in &results {
            let st = if r.ok {
                "completed"
            } else if r.cancelled {
                "cancelled"
            } else {
                "failed"
            };
            outcomes.push(outcome_json(
                &r.path,
                &r.name,
                st,
                if r.ok { delivery } else { "" },
                &target_label,
                &r.message,
            ));
            if !r.ok {
                self.changed(&r.name, 0, 0, st, &r.message, "send", &target_label, "");
            }
        }
        self.finish_transfer(batch_id, outcomes);
    }

    fn finish_transfer(&self, batch_id: String, outcomes: Vec<Value>) {
        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.finished_batch = Some(json!({
                "id": batch_id,
                "outcomes": outcomes,
            }));
            guard.transfer_active = false;
            guard.transfer_cancel = None;
        }
        let seq = self.store.next_sequence() as u64;
        let _ = self.events_tx.send(RuntimeEvent {
            seq,
            event_type: "transfer.idle".to_string(),
            time: now_rfc3339(),
            payload: json!({}),
        });
    }

    async fn set_active(&self, name: &str) {
        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.active = Some(record_json(name, "started", "", 0, 0, "", "", ""));
        }
        self.queue_persist().await;
    }

    async fn clear_active(&self) {
        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.active = None;
        }
        self.queue_persist().await;
    }

    fn cmd_cancel(&self) -> Value {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref tc) = guard.transfer_cancel {
            tc.cancel();
        }
        json!({ "cancelled": true })
    }

    fn cloud_connection(&self) -> anyhow::Result<CloudConnection> {
        let url = self.setting("webDavUrl");
        let username = self.setting("username");
        let password = self
            .secrets
            .read("password")?
            .ok_or_else(|| anyhow::anyhow!("请先保存 OpenList 密码。"))?;
        let conn = CloudConnection {
            url,
            username,
            password,
        };
        conn.validate()?;
        Ok(conn)
    }

    async fn cmd_cloud_check(&self) -> anyhow::Result<Value> {
        let cloud = self
            .hooks_snapshot()
            .cloud
            .ok_or_else(|| anyhow::anyhow!("网盘/OpenList 中转模块尚未接入当前运行时。"))?;
        let conn = self.cloud_connection()?;
        let res = tokio::time::timeout(
            Duration::from_secs(8),
            cloud.check_connection(conn, self.lifetime.clone()),
        )
        .await;
        match res {
            Ok(Ok(())) => {
                self.note_relay_reachable();
                Ok(json!({ "connected": true }))
            }
            Ok(Err(err)) => {
                let msg = format!("连接中转网盘失败：{}", redact_log(&err.to_string()));
                self.note_relay_unreachable(&msg);
                bail!("{msg}");
            }
            Err(_) => {
                let msg = "连接中转网盘超时，请检查地址、网络和网盘状态。";
                self.note_relay_unreachable(msg);
                bail!("{msg}");
            }
        }
    }

    async fn cmd_cloud_list(&self) -> anyhow::Result<Value> {
        let cloud = self
            .hooks_snapshot()
            .cloud
            .ok_or_else(|| anyhow::anyhow!("网盘/OpenList 中转模块尚未接入当前运行时。"))?;
        let conn = self.cloud_connection()?;
        let dev_id = self.setting("deviceId");
        match cloud.list(conn, dev_id, self.lifetime.clone()).await {
            Ok(items) => {
                self.note_relay_reachable();
                Ok(serde_json::to_value(items)?)
            }
            Err(err) => {
                let msg = format!("读取中转收件箱失败：{}", redact_log(&err.to_string()));
                self.note_relay_unreachable(&msg);
                bail!("{msg}");
            }
        }
    }

    fn cmd_cloud_export(&self) -> anyhow::Result<Value> {
        let conn = CloudConnection {
            url: self.setting("webDavUrl"),
            username: self.setting("username"),
            password: self.secrets.read("password")?.unwrap_or_default(),
        };
        Ok(json!({ "code": conn.encode()? }))
    }

    async fn cmd_cloud_import(&self, args: &Map<String, Value>) -> anyhow::Result<Value> {
        let code = read_str(args, "code").unwrap_or_default();
        let conn = CloudConnection::decode(&code)?;
        let cloud = self
            .hooks_snapshot()
            .cloud
            .ok_or_else(|| anyhow::anyhow!("网盘/OpenList 中转模块尚未接入当前运行时。"))?;
        if let Err(err) = cloud.check_connection(conn.clone(), self.lifetime.clone()).await {
            let msg = format!("连接中转网盘失败：{}", redact_log(&err.to_string()));
            self.note_relay_unreachable(&msg);
            bail!("{msg}");
        }
        let _op = self.operations.lock().await;
        {
            let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if guard.transfer_active {
                bail!("请等待当前传输结束。");
            }
        }
        self.secrets.save("password", &conn.password)?;
        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .settings
                .insert("webDavUrl".to_string(), Value::String(conn.url));
            guard
                .settings
                .insert("username".to_string(), Value::String(conn.username));
        }
        self.invalidate_relay();
        self.persist_settings()?;
        self.notify_state_changed("settings");
        self.note_relay_reachable();
        Ok(json!({ "connected": true }))
    }

    async fn cmd_openlist_start(&self) -> anyhow::Result<Value> {
        let cloud = self
            .hooks_snapshot()
            .cloud
            .ok_or_else(|| anyhow::anyhow!("OpenList 管理模块尚未接入当前运行时。"))?;
        let _op = self.operations.lock().await;
        let listen = if cfg!(target_os = "android") || self.setting("listenAddress").is_empty() {
            "127.0.0.1".to_string()
        } else {
            self.setting("listenAddress")
        };
        cloud.openlist_start(listen, self.lifetime.clone()).await
    }

    async fn cmd_openlist_stop(&self) -> anyhow::Result<Value> {
        let cloud = self
            .hooks_snapshot()
            .cloud
            .ok_or_else(|| anyhow::anyhow!("OpenList 管理模块尚未接入当前运行时。"))?;
        let _op = self.operations.lock().await;
        cloud.openlist_stop(self.lifetime.clone()).await?;
        Ok(json!({ "stopped": true }))
    }

    async fn cmd_openlist_connect(&self, args: &Map<String, Value>) -> anyhow::Result<Value> {
        let cloud = self
            .hooks_snapshot()
            .cloud
            .ok_or_else(|| anyhow::anyhow!("OpenList 管理模块尚未接入当前运行时。"))?;
        let url = read_str(args, "url").unwrap_or_default();
        let result = {
            let _op = self.operations.lock().await;
            let res = cloud.openlist_connect(url, self.lifetime.clone()).await?;
            let dav_url = res.get("webDavUrl").and_then(Value::as_str);
            let username = res.get("username").and_then(Value::as_str);
            if let (Some(u), Some(user)) = (dav_url, username) {
                if !u.is_empty() && !user.is_empty() {
                    {
                        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                        guard
                            .settings
                            .insert("webDavUrl".to_string(), Value::String(u.to_string()));
                        guard
                            .settings
                            .insert("username".to_string(), Value::String(user.to_string()));
                    }
                    self.persist_settings()?;
                }
            }
            res
        };
        self.invalidate_relay();
        self.notify_state_changed("settings");
        let already_verified = result.get("verified").and_then(Value::as_bool) == Some(true);
        let has_saved_dav = result
            .get("webDavUrl")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty());
        if has_saved_dav && !already_verified {
            let conn = self.cloud_connection()?;
            if let Err(err) = cloud.check_connection(conn, self.lifetime.clone()).await {
                let msg = format!("连接中转网盘失败：{}", redact_log(&err.to_string()));
                self.note_relay_unreachable(&msg);
                bail!("{msg}");
            }
        }
        self.note_relay_reachable();
        Ok(json!({ "connected": true }))
    }

    async fn cmd_cloud_accounts(
        &self,
        subcommand: &str,
        args: &Map<String, Value>,
    ) -> anyhow::Result<Value> {
        if let Some(cloud) = self.hooks_snapshot().cloud {
            if cloud.delegates_all_cloud_accounts() {
                let res = cloud
                    .cloud_account_command(
                        subcommand.to_string(),
                        Value::Object(args.clone()),
                        self.lifetime.clone(),
                    )
                    .await?;
                if matches!(
                    subcommand,
                    "authorize.complete"
                        | "default"
                        | "pause"
                        | "disconnect"
                        | "directory"
                        | "preferences"
                ) {
                    let _gate = self.cloud_account_gate.lock().await;
                    let _ = self.reload_cloud_accounts();
                    let is_cloud_only = self.cloud_only();
                    drop(_gate);
                    if subcommand == "preferences" && is_cloud_only {
                        self.stop_non_cloud_attachments().await;
                    }
                    self.assistant_signal.notify_one();
                    self.notify_state_changed("cloud-accounts");
                }
                return Ok(res);
            }
        }

        if subcommand == "authorize.status" {
            if let Some(lookup) = read_str(args, "operationId") {
                let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(op) = guard.cloud_authorizations.get(&lookup) {
                    return Ok(serde_json::to_value(op)?);
                }
            }
            if let Some(cloud) = self.hooks_snapshot().cloud {
                return cloud
                    .cloud_account_command(
                        subcommand.to_string(),
                        Value::Object(args.clone()),
                        self.lifetime.clone(),
                    )
                    .await;
            }
            bail!("授权操作已结束，请重新添加网盘。");
        }

        let _gate = self.cloud_account_gate.lock().await;
        let providers = default_cloud_providers();
        match subcommand {
            "inspect" => {
                let native = args
                    .get("nativeAuthorizationAvailable")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                Ok(self.cloud_account_inspection(native))
            }
            "authorize.begin" => {
                let provider_id = required_nonempty_arg(args, "providerId")?;
                let provider = providers
                    .iter()
                    .find(|p| p.id == provider_id)
                    .ok_or_else(|| anyhow::anyhow!("不支持该网盘。"))?;
                let account_id = read_str(args, "accountId").filter(|s| !s.is_empty());
                if let Some(ref aid) = account_id {
                    let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                    if !guard
                        .cloud_accounts
                        .accounts
                        .iter()
                        .any(|a| a.id == *aid && a.provider_id == provider.id)
                    {
                        bail!("重新登录的账号不存在或品牌不符。");
                    }
                }
                let available = args
                    .get("nativeAuthorizationAvailable")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let op = CloudAuthorization {
                    operation_id: new_uuid_n()?,
                    provider_id: provider.id.clone(),
                    account_id,
                    state: if available { "waiting" } else { "blocked" }.to_string(),
                    authorization_url: if available {
                        Some(if provider.id == "quark" {
                            "https://pan.quark.cn/".to_string()
                        } else {
                            "https://api.oplist.org/".to_string()
                        })
                    } else {
                        None
                    },
                    error: if available {
                        None
                    } else {
                        provider.unavailable_reason.clone()
                    },
                    recovery: Some(
                        "现有文件互传仍可使用自动方式；无需提供 Cookie、开发者令牌或管理员密码。"
                            .to_string(),
                    ),
                };
                {
                    let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                    guard
                        .cloud_authorizations
                        .insert(op.operation_id.clone(), op.clone());
                }
                self.emit_cloud_accounts_changed("authorization");
                Ok(serde_json::to_value(op)?)
            }
            "authorize.cancel" => {
                let op_id = required_nonempty_arg(args, "operationId")?;
                let cancelled = {
                    let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                    let pending = guard
                        .cloud_authorizations
                        .get(&op_id)
                        .cloned()
                        .ok_or_else(|| anyhow::anyhow!("授权操作已结束，请重新添加网盘。"))?;
                    if pending.state == "ready" {
                        bail!("账号已连接；如需移除，请使用断开账号。");
                    }
                    let next = CloudAuthorization {
                        state: "cancelled".to_string(),
                        authorization_url: None,
                        ..pending
                    };
                    guard.cloud_authorizations.insert(op_id, next.clone());
                    next
                };
                self.emit_cloud_accounts_changed("cancelled");
                Ok(serde_json::to_value(cancelled)?)
            }
            "default" => {
                let account_id = required_nonempty_arg(args, "accountId")?;
                let next = {
                    let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                    set_cloud_default(&guard.cloud_accounts, &account_id)?
                };
                save_cloud_accounts(&self.data_root, &next)?;
                {
                    let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                    guard.cloud_accounts = next;
                }
                self.assistant_signal.notify_one();
                self.emit_cloud_accounts_changed("accounts");
                Ok(self.cloud_account_inspection(false))
            }
            "preferences" => {
                let mode = required_nonempty_arg(args, "mode")?;
                let next = {
                    let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                    let prefs = set_cloud_mode(&guard.cloud_accounts.preferences, &mode)?;
                    CloudAccountState {
                        accounts: guard.cloud_accounts.accounts.clone(),
                        preferences: prefs,
                    }
                };
                save_cloud_accounts(&self.data_root, &next)?;
                let is_cloud_only = next.preferences.mode == "cloudOnly";
                {
                    let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                    guard.cloud_accounts = next;
                }
                if is_cloud_only {
                    self.stop_non_cloud_attachments().await;
                }
                self.assistant_signal.notify_one();
                self.emit_cloud_accounts_changed("accounts");
                Ok(self.cloud_account_inspection(false))
            }
            "authorize.complete" | "pause" | "disconnect" | "folders" | "directory" => {
                let cloud = self
                    .hooks_snapshot()
                    .cloud
                    .ok_or_else(|| anyhow::anyhow!("网盘账号模块尚未接入当前运行时。"))?;
                cloud
                    .cloud_account_command(
                        subcommand.to_string(),
                        Value::Object(args.clone()),
                        self.lifetime.clone(),
                    )
                    .await
            }
            _ => bail!("未知网盘账号操作。"),
        }
    }

    async fn stop_non_cloud_attachments(&self) {
        let local_id = self.setting("deviceId");
        let to_cancel: Vec<String> = match self.assistant_store.load().await {
            Ok(state) => state
                .items
                .iter()
                .filter(|i| i.sender_device_id == local_id && i.kind != AssistantItemKind::Text)
                .map(|i| i.id.clone())
                .collect(),
            Err(_) => return,
        };
        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            for id in &to_cancel {
                if let Some(tok) = guard.item_cancellations.remove(id) {
                    tok.cancel();
                }
            }
        }
        let _ = self
            .assistant_store
            .mutate(|state| {
                for item in &mut state.items {
                    if item.sender_device_id == local_id
                        && item.kind != AssistantItemKind::Text
                        && matches!(
                            item.state,
                            AssistantItemState::Queued
                                | AssistantItemState::Sending
                                | AssistantItemState::Failed
                        )
                    {
                        item.state = AssistantItemState::Queued;
                        item.error = Some(CLOUD_PENDING_REASON.to_string());
                    }
                }
                Ok(())
            })
            .await;
        self.emit_assistant_changed("cloud-policy");
    }

    fn cloud_account_inspection(&self, native: bool) -> Value {
        let providers: Vec<CloudProvider> = default_cloud_providers()
            .into_iter()
            .map(|p| {
                if native {
                    CloudProvider {
                        authorization_available: true,
                        unavailable_reason: None,
                        ..p
                    }
                } else {
                    p
                }
            })
            .collect();
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut prefs = guard.cloud_accounts.preferences.clone();
        prefs.transfer_available = false;
        prefs.transfer_unavailable_reason =
            "网盘附件领取服务尚未确认可用；仅经网盘的附件会保留待发，文字仍正常发送。"
                .to_string();
        let ops: Vec<CloudAuthorization> = guard.cloud_authorizations.values().cloned().collect();
        json!({
            "providers": providers,
            "accounts": guard.cloud_accounts.accounts,
            "preferences": prefs,
            "operations": ops,
        })
    }

    fn emit_cloud_accounts_changed(&self, reason: &str) {
        let seq = self.store.next_sequence() as u64;
        let _ = self.events_tx.send(RuntimeEvent {
            seq,
            event_type: "file-transfer.cloud.accounts.changed".to_string(),
            time: now_rfc3339(),
            payload: json!({ "reason": reason }),
        });
    }

    // ---- assistant commands ----------------------------------------------------------------

    async fn cmd_assistant_storage_inspect(&self) -> anyhow::Result<Value> {
        let files = self.assistant_store.inspect_storage().await?;
        Ok(json!({ "files": files }))
    }

    async fn cmd_assistant_storage_clean(&self, args: &Map<String, Value>) -> anyhow::Result<Value> {
        let ids: Vec<String> = args
            .get("itemIds")
            .and_then(Value::as_array)
            .ok_or_else(|| anyhow::anyhow!("请选择要清理的文件。"))?
            .iter()
            .filter_map(|v| v.as_str().map(String::from))
            .collect();
        let result = self.assistant_store.clean_storage(&ids).await?;
        for id in &result.removed {
            self.authorization.forget_item_approval(id);
        }
        self.emit_assistant_changed("storage.cleaned");
        Ok(serde_json::to_value(result)?)
    }

    async fn cmd_assistant_inspect(&self) -> anyhow::Result<Value> {
        let state = self.assistant_store.snapshot().await?;
        let local_id = self.setting("deviceId");
        let mut items_sorted = state.items.clone();
        items_sorted.sort_by(|a, b| b.created_at.cmp(&a.created_at));
        let mut items_json = Vec::new();
        for item in items_sorted.iter().take(200) {
            let mut node = serde_json::to_value(item)?;
            if let Some(obj) = node.as_object_mut() {
                obj.insert(
                    "conversationKey".to_string(),
                    Value::String(conversations::key(item, &local_id)),
                );
            }
            items_json.push(node);
        }

        let pending: Vec<Value> = self
            .authorization
            .pending()
            .into_iter()
            .map(|r| {
                json!({
                    "requestId": r.request_id,
                    "deviceId": r.device_id,
                    "name": r.name,
                    "itemNames": r.item_names,
                    "expiresAt": r.expires_at,
                })
            })
            .collect();

        let own = self.own_devices_list();
        let members: Vec<Value> = own
            .iter()
            .map(|d| {
                let paired = self.find_peer(&d.device_id).is_some();
                json!({
                    "id": d.device_id,
                    "name": d.name,
                    "address": d.address,
                    "canPrivateMessage": paired,
                    "requiresPairing": !paired,
                })
            })
            .collect();

        let tailnet_listener = self
            .session
            .lock()
            .await
            .as_ref()
            .is_some_and(|s| !s.is_finished());
        let beacon_running = self
            .beacon
            .lock()
            .await
            .as_ref()
            .is_some_and(|b| b.is_running());
        let has_private_conv = self
            .secrets
            .read("private-conversation-id")?
            .is_some_and(|s| !s.is_empty());

        let linked = self.is_linked();
        let link_state = self.link_state();
        let custom_relay = self.custom_relay_configured();
        let relay = self.relay_json();
        let inbox = self.inbox_json();
        let local_name = self.device_name();
        let listen_addr = self.setting("listenAddress");
        let port = self.listen_port();

        let (public_room_state, auth_error, conv_id, receiving, note) = {
            let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let pr = if guard.linked.starts_with("public") {
                guard.linked.clone()
            } else {
                "private".to_string()
            };
            let ae = if !guard.public_room_error.is_empty() {
                guard.public_room_error.clone()
            } else {
                guard.relay_auth_error.clone()
            };
            let n = if !guard.receive_note.is_empty() {
                guard.receive_note.clone()
            } else {
                guard.beacon_note.clone()
            };
            (pr, ae, guard.conversation_id.clone(), guard.receiving_enabled, n)
        };

        let mut details = json!({
            "enabled": receiving,
            "engine": "public-relay",
            "publicRelay": !custom_relay,
            "tailnetListener": tailnet_listener,
            "address": listen_addr,
            "port": port,
            "pendingRequests": pending.len(),
            "discoverable": beacon_running,
            "note": note,
        });
        if receiving {
            if let Some(obj) = details.as_object_mut() {
                obj.insert("syncSeconds".to_string(), json!(OFFLINE_RECEIVE_SYNC_SECS));
            }
        }

        Ok(json!({
            "identity": {
                "id": local_id,
                "name": local_name,
                "linked": linked,
                "linkState": link_state,
                "hasPrivateConversation": has_private_conv,
                "publicRoomState": public_room_state,
                "authorizationError": auth_error,
                "ownDevices": own.len(),
                "conversationId": conv_id,
                "conversationKey": conversations::shared(&conv_id)?,
            },
            "items": items_json,
            "members": members,
            "pendingRequests": pending,
            "relay": relay,
            "inbox": inbox,
            "receiving": receiving,
            "receivingDetails": details,
        }))
    }

    async fn cmd_assistant_preferences_inspect(&self) -> anyhow::Result<Value> {
        let state = self.assistant_store.load().await?;
        Ok(self.preferences_json(&state, &[]))
    }

    async fn cmd_assistant_preferences_update(
        &self,
        args: &Map<String, Value>,
    ) -> anyhow::Result<Value> {
        for key in args.keys() {
            if !matches!(
                key.as_str(),
                "draftText"
                    | "attachmentPaths"
                    | "targetDeviceId"
                    | "conversationKey"
                    | "scrollOffset"
                    | "lastReadAt"
            ) {
                bail!("不支持设置项：{key}。");
            }
        }

        let explicit_key = if let Some(val) = args.get("conversationKey") {
            let s = read_optional_string(val, "conversationKey")?
                .ok_or_else(|| anyhow::anyhow!("会话标识不能为空。"))?;
            Some(conversations::validate_key(&s)?)
        } else {
            None
        };

        let identity = self.identity();
        let local_id = identity.device_id.clone();
        let mut missing_paths: Vec<String> = Vec::new();

        let (state, _changed) = self
            .assistant_store
            .mutate_if_changed(|current| {
                let active_key = current
                    .active_conversation_key
                    .clone()
                    .unwrap_or_else(|| conversations::draft_key(&identity, current.preferences.as_ref()));
                let mut key = explicit_key.clone().unwrap_or_else(|| active_key.clone());
                let mut candidate = if explicit_key.is_none() {
                    current.preferences.clone().unwrap_or_default()
                } else if let Some(existing) = current.drafts.get(&key) {
                    existing.clone()
                } else {
                    AssistantPreferences {
                        target_device_id: key.strip_prefix("device:").map(String::from),
                        ..Default::default()
                    }
                };

                if let Some(node) = args.get("draftText") {
                    let s = read_optional_string(node, "draftText")?;
                    candidate.draft_text = preference_rules::validate_text(s.as_deref())?;
                }
                if let Some(node) = args.get("attachmentPaths") {
                    let raw_paths = read_path_array(node)?;
                    let validated = preference_rules::validate_attachments(&raw_paths)?;
                    let mut usable = Vec::new();
                    for p in validated {
                        if Path::new(&p).exists() {
                            usable.push(p);
                        } else {
                            missing_paths.push(p);
                        }
                    }
                    candidate.attachment_paths = usable;
                }
                if let Some(node) = args.get("targetDeviceId") {
                    let s = read_optional_string(node, "targetDeviceId")?;
                    let target = preference_rules::validate_target(s.as_deref())?;
                    candidate.target_device_id = if target.as_deref() == Some(local_id.as_str()) {
                        None
                    } else {
                        target
                    };
                }
                if explicit_key.is_some() {
                    let expected = key.strip_prefix("device:");
                    if candidate.target_device_id.as_deref() != expected {
                        bail!("草稿接收设备与会话不一致。");
                    }
                } else {
                    key = conversations::draft_key(&identity, Some(&candidate));
                }
                if let Some(node) = args.get("scrollOffset") {
                    let offset = node
                        .as_f64()
                        .ok_or_else(|| anyhow::anyhow!("滚动位置必须是非负有限数值。"))?;
                    if !offset.is_finite() || offset < 0.0 {
                        bail!("滚动位置必须是非负有限数值。");
                    }
                    candidate.scroll_offset = offset;
                }
                if let Some(node) = args.get("lastReadAt") {
                    match read_optional_string(node, "lastReadAt")? {
                        None => candidate.last_read_at = None,
                        Some(text) => {
                            if parse_rfc3339_ms(&text).is_none() {
                                bail!("已读时间格式无效。");
                            }
                            candidate.last_read_at = Some(text);
                        }
                    }
                }

                let previous = current.drafts.get(&key);
                let prev_for_active = previous.or(current.preferences.as_ref());
                let unchanged = match prev_for_active {
                    Some(p) => p.same_values(&candidate),
                    None => candidate.is_empty_default(),
                };
                if active_key == key && unchanged {
                    return Ok(false);
                }
                let same_prev = previous.is_some_and(|p| p.same_values(&candidate));
                candidate.saved_at = if same_prev {
                    previous.and_then(|p| p.saved_at.clone())
                } else {
                    Some(now_rfc3339())
                };
                current.drafts.insert(key.clone(), candidate.clone());
                current.active_conversation_key = Some(key);
                current.preferences = Some(candidate);
                Ok(true)
            })
            .await?;

        Ok(self.preferences_json(&state, &missing_paths))
    }

    fn preferences_json(&self, state: &AssistantState, missing_from_update: &[String]) -> Value {
        let identity = self.identity();
        let active_key = state
            .active_conversation_key
            .clone()
            .unwrap_or_else(|| conversations::draft_key(&identity, state.preferences.as_ref()));
        let mut result = self.draft_json(state.preferences.as_ref(), missing_from_update);
        if let Some(obj) = result.as_object_mut() {
            obj.insert("conversationKey".to_string(), Value::String(active_key.clone()));
            let mut drafts_map = Map::new();
            for (k, v) in &state.drafts {
                let extra = if k == &active_key {
                    missing_from_update
                } else {
                    &[]
                };
                drafts_map.insert(k.clone(), self.draft_json(Some(v), extra));
            }
            if !drafts_map.contains_key(&active_key) {
                drafts_map.insert(
                    active_key,
                    self.draft_json(state.preferences.as_ref(), missing_from_update),
                );
            }
            obj.insert("drafts".to_string(), Value::Object(drafts_map));
        }
        result
    }

    fn draft_json(
        &self,
        preferences: Option<&AssistantPreferences>,
        missing_from_update: &[String],
    ) -> Value {
        let mut usable = Vec::new();
        let mut missing = Vec::new();
        let mut missing_seen = HashSet::new();
        let mut usable_seen = HashSet::new();

        for p in missing_from_update {
            if missing_seen.insert(assistant::path_key(p)) {
                missing.push(p.clone());
            }
        }
        if let Some(prefs) = preferences {
            for p in &prefs.attachment_paths {
                if !usable_seen.insert(assistant::path_key(p)) {
                    continue;
                }
                if Path::new(p).exists() {
                    usable.push(Value::String(p.clone()));
                } else if missing_seen.insert(assistant::path_key(p)) {
                    missing.push(p.clone());
                }
            }
        }
        let missing_json: Vec<Value> = missing
            .into_iter()
            .map(|p| {
                let name = Path::new(&p)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .filter(|n| !n.is_empty())
                    .unwrap_or(&p)
                    .to_string();
                json!({ "path": p, "name": name })
            })
            .collect();

        let target = preferences.and_then(|p| p.target_device_id.as_deref());
        let (target_name, target_usable) = self.describe_target(target);
        json!({
            "draftText": preferences.and_then(|p| p.draft_text.clone()),
            "attachmentPaths": usable,
            "missingAttachments": missing_json,
            "targetDeviceId": target,
            "targetName": target_name,
            "targetUsable": target_usable,
            "savedAt": preferences.and_then(|p| p.saved_at.clone()),
            "scrollOffset": preferences.map(|p| p.scroll_offset).unwrap_or(0.0),
            "lastReadAt": preferences.and_then(|p| p.last_read_at.clone()),
        })
    }

    fn describe_target(&self, target_device_id: Option<&str>) -> (String, bool) {
        let local_id = self.setting("deviceId");
        let Some(target) = target_device_id.filter(|t| !t.is_empty()) else {
            return (SELF_TARGET_NAME.to_string(), true);
        };
        if target == local_id {
            return (SELF_TARGET_NAME.to_string(), true);
        }
        if let Some(own) = self.own_devices_list().into_iter().find(|d| d.device_id == target) {
            let name = if own.name.is_empty() {
                target.to_string()
            } else {
                own.name
            };
            return (name, self.find_peer(target).is_some());
        }
        if let Some(peer) = self.find_peer(target) {
            let name = peer_text(&peer, "name");
            return (
                if name.is_empty() {
                    target.to_string()
                } else {
                    name
                },
                true,
            );
        }
        (String::new(), false)
    }

    async fn cmd_public_room(&self, action: &str) -> anyhow::Result<Value> {
        let _gate = self.relay_gate.lock().await;
        match action {
            "join" => {
                {
                    let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                    if guard.linked == "public" && guard.relay_auth_error.is_empty() {
                        return Ok(json!({ "joined": true }));
                    }
                    if !guard.linked.starts_with("public") {
                        self.secrets
                            .save("private-conversation-id", &guard.conversation_id)?;
                        self.secrets
                            .save("private-conversation-key", &guard.conversation_key)?;
                        self.secrets
                            .save("private-conversation-linked", &guard.linked)?;
                    }
                }
                {
                    let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                    guard.linked = "public-pending".to_string();
                    guard.public_room_error.clear();
                }
                self.secrets.save("conversation-linked", "public-pending")?;

                let Some(relay_hook) = self.hooks_snapshot().relay else {
                    let msg = "公屏授权中转服务尚未接入当前运行时。";
                    let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                    guard.public_room_error = msg.to_string();
                    self.emit_assistant_changed("public.authorization-failed");
                    bail!("{msg}");
                };
                let dev_id = self.setting("deviceId");
                let grant = match relay_hook
                    .authorize_public_room(dev_id, self.lifetime.clone())
                    .await
                {
                    Ok(g) => g,
                    Err(err) => {
                        let msg = redact_log(&err.to_string());
                        let denied = msg.contains("暂未开放公屏授权");
                        let next_state = if denied {
                            "public-denied"
                        } else {
                            "public-pending"
                        };
                        if denied {
                            let _ = self.secrets.save("conversation-linked", "public-denied");
                        }
                        {
                            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                            guard.linked = next_state.to_string();
                            guard.public_room_error = msg.clone();
                        }
                        self.notify_state_changed("conversation");
                        self.emit_assistant_changed("public.authorization-failed");
                        bail!("{msg}");
                    }
                };
                validate_device_id(&grant.conversation_id)?;
                if grant.token.len() != 64 || !is_hex_str(&grant.token) {
                    bail!("公屏授权返回的会话密钥格式无效。");
                }
                self.secrets.save("conversation-key", &grant.token)?;
                self.secrets
                    .save("conversation-id", &grant.conversation_id)?;
                self.secrets.save("conversation-linked", "public")?;
                {
                    let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                    guard.conversation_id = grant.conversation_id;
                    guard.conversation_key = grant.token;
                    guard.linked = "public".to_string();
                    guard.public_room_error.clear();
                    guard.relay_auth_error.clear();
                }
                let _ = self.assistant_store.configure(self.identity()).await?;
                self.notify_state_changed("conversation");
                self.emit_assistant_changed("public.authorized");
            }
            "private" => {
                let room = self
                    .secrets
                    .read("private-conversation-id")?
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| anyhow::anyhow!("没有原私人共享会话。"))?;
                let key = self
                    .secrets
                    .read("private-conversation-key")?
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| anyhow::anyhow!("没有原私人共享会话。"))?;
                let linked = self
                    .secrets
                    .read("private-conversation-linked")?
                    .unwrap_or_default();
                self.secrets.save("conversation-id", &room)?;
                self.secrets.save("conversation-key", &key)?;
                self.secrets.save("conversation-linked", &linked)?;
                {
                    let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                    guard.conversation_id = room;
                    guard.conversation_key = key;
                    guard.linked = linked;
                    guard.public_room_error.clear();
                    guard.relay_auth_error.clear();
                }
                let _ = self.assistant_store.configure(self.identity()).await?;
                self.notify_state_changed("conversation");
            }
            _ => {
                {
                    let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                    guard.linked = "public-left".to_string();
                }
                self.secrets.save("conversation-linked", "public-left")?;
                self.notify_state_changed("conversation");
            }
        }
        let joined = {
            let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.linked == "public"
        };
        self.emit_assistant_changed(&format!("public.{action}"));
        self.assistant_signal.notify_one();
        Ok(json!({ "joined": joined }))
    }

    async fn cmd_assistant_send(self: &Arc<Self>, args: &Map<String, Value>) -> anyhow::Result<Value> {
        let mut target = read_str(args, "targetDeviceId").unwrap_or_default();
        let (linked, conv_id) = {
            let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            (guard.linked.clone(), guard.conversation_id.clone())
        };
        if target.is_empty()
            && matches!(
                linked.as_str(),
                "public-pending" | "public-denied" | "public-left"
            )
        {
            bail!("请先完成公屏授权，再发送消息。");
        }
        if let Some(key_node) = args.get("conversationKey") {
            let raw_key = read_optional_string(key_node, "conversationKey")?.unwrap_or_default();
            let key = conversations::validate_key(&raw_key)?;
            if key == assistant::CONV_HISTORY {
                bail!("历史记录只读，请选择接收会话后转发。");
            }
            let resolved = key.strip_prefix("device:").unwrap_or("");
            if resolved.is_empty() && key != conversations::shared(&conv_id)? {
                bail!("当前未连接这个共享会话，请先重新连接。");
            }
            if !target.is_empty() && target != resolved {
                bail!("接收设备与会话不一致。");
            }
            target = resolved.to_string();
        }
        let local_id = self.setting("deviceId");
        if target == local_id {
            target.clear();
        }
        if !target.is_empty() {
            validate_device_id(&target)?;
            if self.find_peer(&target).is_none() {
                bail!("请先与这台设备配对，再发送私聊消息。共享成员身份不会授予私聊投递权限。");
            }
        }
        let text = read_str(args, "text").filter(|s| !s.is_empty());
        let args_val = Value::Object(args.clone());
        let paths = parse_paths(&args_val)?;
        if text.is_none() && paths.is_empty() {
            bail!("请输入文字或选择要发送的文件。");
        }
        if let Some(ref t) = text {
            if t.chars().count() > MAX_TEXT_CHARACTERS {
                bail!("文字太长了。");
            }
        }
        for p in &paths {
            let meta = std::fs::metadata(p)
                .map_err(|_| anyhow::anyhow!("找不到文件：{}。", display_name(p)))?;
            if meta.len() > assistant::MAX_PAYLOAD_BYTES {
                bail!("文件太大：{}。", display_name(p));
            }
        }

        let target_opt = if target.is_empty() {
            None
        } else {
            Some(target.clone())
        };
        let created = self
            .assistant_store
            .enqueue(
                &self.identity(),
                &AssistantDraft {
                    text,
                    paths,
                    target_device_id: target_opt.clone(),
                },
            )
            .await?;

        if self.cloud_only() {
            let ids: HashSet<String> = created.iter().map(|i| i.id.clone()).collect();
            let _ = self
                .assistant_store
                .mutate(|state| {
                    for item in &mut state.items {
                        if ids.contains(&item.id) && item.kind != AssistantItemKind::Text {
                            item.error = Some(CLOUD_PENDING_REASON.to_string());
                        }
                    }
                    Ok(())
                })
                .await;
        }
        if !created.is_empty() {
            self.ensure_assistant_worker().await;
            self.emit_assistant_changed("send");
            self.assistant_signal.notify_one();
            self.notify_state_changed("assistant");
        }
        let item_ids: Vec<String> = created.iter().map(|i| i.id.clone()).collect();
        Ok(json!({
            "accepted": !created.is_empty(),
            "itemIds": item_ids,
            "targetDeviceId": target_opt,
        }))
    }

    async fn cmd_assistant_sync(self: &Arc<Self>) -> anyhow::Result<Value> {
        let identity = self.identity();
        let (direct_delivered, direct_pending, direct_more) =
            self.run_direct_leg(&identity).await?;

        let (published, failed, received, downloaded, written, read, relay_more, message) = {
            let _relay_guard = self.relay_gate.lock().await;
            let relay_opt = self.hooks_snapshot().relay;
            match relay_opt {
                Some(relay) => {
                    let conv_key = self
                        .inner
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .conversation_key
                        .clone();
                    let custom_cloud = if self.custom_relay_configured() {
                        self.cloud_connection().ok()
                    } else {
                        None
                    };
                    match relay
                        .sync_assistant(
                            identity.clone(),
                            conv_key,
                            custom_cloud,
                            self.lifetime.clone(),
                        )
                        .await
                    {
                        Ok(summary) => {
                            self.note_assistant_relay_health(summary.reachable, &summary.message);
                            for (dev_id, dev_name) in summary.verified_members {
                                if !dev_id.is_empty() && dev_id != identity.device_id {
                                    let _ = self.confirm_own_device(&dev_id, &dev_name, "").await;
                                }
                            }
                            (
                                summary.published,
                                summary.failed,
                                summary.received,
                                summary.downloaded,
                                summary.receipts_written,
                                summary.receipts_read,
                                summary.has_more,
                                summary.message,
                            )
                        }
                        Err(err) => {
                            let msg = redact_log(&err.to_string());
                            self.note_assistant_relay_health(false, &format!("连接文件助手失败：{msg}"));
                            (0, 0, 0, 0, 0, 0, false, msg)
                        }
                    }
                }
                None => (0, 0, 0, 0, 0, 0, false, String::new()),
            }
        };

        let has_intents = {
            !self
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .user_intents
                .is_empty()
        };
        let mut answer = self.cmd_assistant_inspect().await?;
        if let Some(obj) = answer.as_object_mut() {
            obj.insert(
                "sync".to_string(),
                json!({
                    "published": published,
                    "failed": failed,
                    "received": received,
                    "downloaded": downloaded,
                    "receiptsWritten": written,
                    "receiptsRead": read,
                    "directDelivered": direct_delivered,
                    "directPending": direct_pending,
                    "hasMore": relay_more || direct_more || has_intents,
                    "message": message,
                }),
            );
        }
        self.emit_assistant_changed("sync");
        Ok(answer)
    }

    async fn cmd_assistant_retry(self: &Arc<Self>, args: &Map<String, Value>) -> anyhow::Result<Value> {
        let item_id = required_item_id(args)?;
        let local_id = self.setting("deviceId");
        let candidate = self
            .assistant_store
            .snapshot()
            .await?
            .find(&item_id)
            .cloned();
        if let Some(ref item) = candidate {
            if item.sender_device_id != local_id
                && item.kind != AssistantItemKind::Text
                && item.state != AssistantItemState::Cancelled
                && !has_local_content(item)
            {
                let _ = self.cmd_assistant_open(args).await?;
                let st = self
                    .assistant_store
                    .load()
                    .await?
                    .find(&item_id)
                    .map(|i| i.state.as_str())
                    .unwrap_or("");
                return Ok(json!({ "itemId": item_id, "retried": true, "state": st }));
            }
        }

        let mut retried = false;
        let mut retry_state = AssistantItemState::Queued;
        let state = self
            .assistant_store
            .mutate(|current| {
                let Some(item) = current.find_mut(&item_id) else {
                    return Ok(());
                };
                let eligible = item.state == AssistantItemState::Failed
                    || (item.state == AssistantItemState::Available
                        && item.kind != AssistantItemKind::Text
                        && !has_local_content(item));
                if !eligible {
                    return Ok(());
                }
                retry_state = if item.sender_device_id == local_id {
                    AssistantItemState::Queued
                } else {
                    AssistantItemState::Stored
                };
                item.state = retry_state;
                item.error = None;
                retried = true;
                Ok(())
            })
            .await?;

        if retried {
            {
                let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                guard.user_intents.insert(item_id.clone(), retry_state);
            }
            self.ensure_assistant_worker().await;
            self.emit_assistant_changed("retry");
            self.assistant_signal.notify_one();
            self.notify_state_changed("assistant");
        }
        let st = state
            .find(&item_id)
            .map(|i| i.state.as_str())
            .unwrap_or("");
        Ok(json!({ "itemId": item_id, "retried": retried, "state": st }))
    }

    async fn cmd_assistant_cancel(&self, args: &Map<String, Value>) -> anyhow::Result<Value> {
        let item_id = required_item_id(args)?;
        {
            let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(tok) = guard.item_cancellations.get(&item_id) {
                tok.cancel();
            }
        }
        if let Some(relay) = self.hooks_snapshot().relay {
            relay.cancel_item(&item_id);
        }
        let mut cancelled = false;
        self.assistant_store
            .mutate(|current| {
                cancelled = current.try_cancel(&item_id);
                Ok(())
            })
            .await?;
        if cancelled {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .user_intents
                .insert(item_id.clone(), AssistantItemState::Cancelled);
        }
        self.emit_assistant_changed("cancel");
        self.notify_state_changed("assistant");
        Ok(json!({ "itemId": item_id, "cancelled": cancelled }))
    }

    async fn cmd_assistant_open(&self, args: &Map<String, Value>) -> anyhow::Result<Value> {
        let item_id = required_item_id(args)?;
        let state = self.assistant_store.load().await?;
        let item = state
            .find(&item_id)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("未找到该条目。"))?;
        let target = open_target(&item);
        if !target.needs_download {
            return Ok(json!({
                "itemId": item_id,
                "path": target.path,
                "text": target.text,
                "needsDownload": false,
            }));
        }
        if item.kind == AssistantItemKind::Text {
            bail!("这条消息没有可打开的内容。");
        }
        let relay = self
            .hooks_snapshot()
            .relay
            .ok_or_else(|| anyhow::anyhow!("文件助手中转下载服务尚未接入当前运行时。"))?;
        let _relay_guard = self.relay_gate.lock().await;
        let conv_key = self
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .conversation_key
            .clone();
        let custom_cloud = if self.custom_relay_configured() {
            self.cloud_connection().ok()
        } else {
            None
        };
        relay
            .ensure_local(
                self.identity(),
                conv_key,
                custom_cloud,
                item_id.clone(),
                self.lifetime.clone(),
            )
            .await?;
        let refreshed = self
            .assistant_store
            .load()
            .await?
            .find(&item_id)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("未找到该条目。"))?;
        let opened = open_target(&refreshed);
        self.emit_assistant_changed("open");
        Ok(json!({
            "itemId": item_id,
            "path": opened.path,
            "text": opened.text,
            "needsDownload": opened.needs_download,
        }))
    }

    async fn cmd_assistant_devices(&self) -> anyhow::Result<Value> {
        let known = self.known_devices();
        let local_id = self.setting("deviceId");
        let local = DiscoveredDevice {
            device_id: local_id.clone(),
            name: self.device_name(),
            address: self.setting("listenAddress"),
            port: self.listen_port(),
            platform: platform_name().to_string(),
        };
        let disable_sys = self
            .hooks_snapshot()
            .network
            .is_some_and(|n| n.disable_system_discovery());
        let options = DiscoveryOptions {
            local_device: Some(local),
            tailscale_enabled: !disable_sys,
            lan_enabled: !disable_sys,
            ..Default::default()
        };
        let discovery = DeviceDiscovery::new(options, None, None);
        let report = discovery.discover(&known, self.lifetime.clone()).await?;

        let mut devices_json = Vec::new();
        let mut seen = HashSet::new();
        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.discovered.clear();
            for res in &report.devices {
                if !res.device.device_id.is_empty() && res.device.device_id != local_id {
                    guard.discovered.insert(res.device.device_id.clone());
                }
            }
        }
        for res in &report.devices {
            if res.device.device_id.is_empty() || res.device.device_id == local_id {
                continue;
            }
            if !seen.insert(res.device.device_id.clone()) {
                continue;
            }
            devices_json.push(self.device_json(&res.device, res.paired, res.available, &res.message));
        }
        for device in &known {
            if device.device_id.is_empty()
                || device.device_id == local_id
                || !seen.insert(device.device_id.clone())
            {
                continue;
            }
            let avail = self.peer_available(&device.device_id);
            devices_json.push(self.device_json(device, true, avail, ""));
        }
        for own in self.own_devices_list() {
            if own.device_id == local_id || !seen.insert(own.device_id.clone()) {
                continue;
            }
            let port = self.peer_port(&own.device_id, &own.address);
            let dev = DiscoveredDevice {
                device_id: own.device_id.clone(),
                name: own.name,
                address: own.address,
                port,
                platform: String::new(),
            };
            let paired = self.find_peer(&own.device_id).is_some();
            let avail = self.peer_available(&own.device_id);
            devices_json.push(self.device_json(&dev, paired, avail, ""));
        }

        Ok(json!({
            "devices": devices_json,
            "discoveryState": report.state(),
            "message": report.message(),
        }))
    }

    fn device_json(
        &self,
        device: &DiscoveredDevice,
        paired: bool,
        available: bool,
        message: &str,
    ) -> Value {
        let known = self.find_peer(&device.device_id);
        let mut name = if device.name.is_empty() {
            device.device_id.clone()
        } else {
            device.name.clone()
        };
        let mut address = device.address.clone();
        let mut is_paired = paired;
        if let Some(ref peer) = known {
            let kn = peer_text(peer, "name");
            if !kn.is_empty() {
                name = kn;
            }
            if address.is_empty() {
                address = peer_text(peer, "address");
            }
            is_paired = true;
        }
        let is_own = self
            .own_devices_list()
            .iter()
            .any(|o| o.device_id == device.device_id);
        let mut obj = json!({
            "deviceId": device.device_id,
            "name": name,
            "address": address,
            "platform": device.platform,
            "paired": is_paired,
            "available": available,
            "own": is_own,
            "canPrivateMessage": known.is_some(),
            "requiresPairing": known.is_none(),
        });
        if !message.is_empty() {
            if let Some(map) = obj.as_object_mut() {
                map.insert("message".to_string(), Value::String(message.to_string()));
            }
        }
        obj
    }

    fn peer_available(&self, device_id: &str) -> bool {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .peer_checks
            .get(device_id)
            .is_some_and(|c| c.state == "online")
    }

    async fn cmd_assistant_receive_respond(
        self: &Arc<Self>,
        args: &Map<String, Value>,
    ) -> anyhow::Result<Value> {
        let request_id = read_str(args, "requestId").unwrap_or_default();
        if request_id.is_empty() {
            bail!("请选择要处理的接收请求。");
        }
        let accept = read_flag(args, "accept");
        let remember = accept && read_flag(args, "remember");
        let request = self
            .authorization
            .respond(&request_id, accept)
            .ok_or_else(|| anyhow::anyhow!("该接收请求不存在或已过期。"))?;
        let mut stored = false;
        if accept && remember {
            if let Some(ref offered) = request.offered_token {
                if offered.len() >= 24 {
                    self.secrets
                        .save(&format!("peer-{}", request.device_id), offered)?;
                    stored = true;
                }
            }
        }
        self.emit_assistant_changed("receive.respond");
        if accept {
            self.assistant_signal.notify_one();
        }
        Ok(json!({
            "requestId": request_id,
            "accepted": accept,
            "remembered": stored,
            "deviceId": request.device_id,
        }))
    }

    async fn cmd_assistant_link_export(&self) -> anyhow::Result<Value> {
        let (linked_val, conv_id, conv_key) = {
            let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            (
                guard.linked.clone(),
                guard.conversation_id.clone(),
                guard.conversation_key.clone(),
            )
        };
        if linked_val.starts_with("public") {
            bail!("公屏请在每台设备上直接申请授权，无需分享连接码。");
        }
        let mut address = self.setting("listenAddress");
        if address.is_empty() {
            address = self.local_addresses().into_iter().next().unwrap_or_default();
        }
        let cloud = if self.custom_relay_configured() {
            match self.secrets.read("password")? {
                Some(pw) if !pw.is_empty() => {
                    let conn = CloudConnection {
                        url: self.setting("webDavUrl"),
                        username: self.setting("username"),
                        password: pw,
                    };
                    Some(conn.encode()?)
                }
                _ => None,
            }
        } else {
            None
        };
        let relay_included = cloud.is_some();
        let payload = LinkPayload {
            version: 1,
            conversation_id: conv_id,
            key: conv_key,
            device_id: self.setting("deviceId"),
            name: self.device_name(),
            address: address.clone(),
            port: self.listen_port(),
            platform: platform_name().to_string(),
            cloud,
        };
        let code = payload.encode()?;
        if linked_val.is_empty() {
            {
                let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                guard.linked = "waiting".to_string();
            }
            self.secrets.save("conversation-linked", "waiting")?;
        }
        Ok(json!({
            "code": code,
            "name": self.device_name(),
            "address": address,
            "relayIncluded": relay_included,
            "linked": self.is_linked(),
            "linkState": self.link_state(),
        }))
    }

    fn cmd_assistant_link_preview(&self, args: &Map<String, Value>) -> anyhow::Result<Value> {
        let code = read_str(args, "code").unwrap_or_default();
        let payload = LinkPayload::decode(&code)?;
        Ok(json!({
            "name": payload.name,
            "deviceId": payload.device_id,
            "conversationId": payload.conversation_id,
            "scope": "own-devices",
            "relayIncluded": payload.cloud.as_deref().is_some_and(|c| !c.is_empty()),
        }))
    }

    async fn cmd_assistant_link_import(
        self: &Arc<Self>,
        args: &Map<String, Value>,
    ) -> anyhow::Result<Value> {
        let _relay_guard = self.relay_gate.lock().await;
        let code = read_str(args, "code").unwrap_or_default();
        let payload = LinkPayload::decode(&code)?;
        if payload.device_id == self.setting("deviceId") {
            bail!("这是本机自己的连接码，请扫描另一台设备的码。");
        }
        self.secrets
            .save("conversation-id", &payload.conversation_id)?;
        self.secrets.save("conversation-key", &payload.key)?;
        self.secrets.save("conversation-linked", "imported")?;
        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.conversation_id = payload.conversation_id.clone();
            guard.conversation_key = payload.key.clone();
            guard.linked = "imported".to_string();
            guard.relay_auth_error.clear();
            guard.public_room_error.clear();
        }

        let mut relay_imported = false;
        if let Some(ref cloud_code) = payload.cloud {
            if !cloud_code.is_empty() {
                let conn = CloudConnection::decode(cloud_code)?;
                let _op = self.operations.lock().await;
                self.secrets.save("password", &conn.password)?;
                {
                    let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                    guard
                        .settings
                        .insert("webDavUrl".to_string(), Value::String(conn.url));
                    guard
                        .settings
                        .insert("username".to_string(), Value::String(conn.username));
                }
                self.invalidate_relay();
                self.persist_settings()?;
                relay_imported = true;
            }
        }

        if !payload.address.is_empty() {
            let _op = self.operations.lock().await;
            {
                let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                let current_peers = guard
                    .settings
                    .get("peers")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let updated = self.with_peer(
                    &current_peers,
                    &payload.device_id,
                    &payload.name,
                    &payload.address,
                    None,
                );
                guard.settings.insert("peers".to_string(), updated);
                guard.peer_checks.remove(&payload.device_id);
            }
            self.persist_settings()?;
        }

        self.confirm_own_device(&payload.device_id, &payload.name, &payload.address)
            .await?;
        let identity = self.identity();
        let _ = self.assistant_store.configure(identity.clone()).await?;
        let notice = self
            .assistant_store
            .enqueue(
                &identity,
                &AssistantDraft {
                    text: Some(format!("已加入文件助手：{}", identity.name)),
                    paths: Vec::new(),
                    target_device_id: None,
                },
            )
            .await?;
        self.ensure_assistant_worker().await;
        self.notify_state_changed("settings");
        self.notify_state_changed("conversation");
        self.emit_assistant_changed("link.import");
        self.assistant_signal.notify_one();

        Ok(json!({
            "joined": true,
            "conversationId": payload.conversation_id,
            "deviceId": payload.device_id,
            "name": payload.name,
            "relayImported": relay_imported,
            "linked": self.is_linked(),
            "membershipNotice": !notice.is_empty(),
        }))
    }

    // ---- WebDrop commands ------------------------------------------------------------------

    fn ensure_webdrop(&self) -> Arc<WebDropServer> {
        let mut guard = self.webdrop.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref existing) = *guard {
            return Arc::clone(existing);
        }
        let server = Arc::new(WebDropServer::new(
            0,
            Arc::new(SystemWebDropClock),
            DEFAULT_IDLE_STOP_DELAY,
            None,
        ));
        *guard = Some(Arc::clone(&server));
        server
    }

    fn dispose_webdrop(&self) {
        let server = self.webdrop.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(s) = server {
            s.dispose();
        }
    }

    fn cmd_drop_create(&self, args: &Map<String, Value>) -> anyhow::Result<Value> {
        let raw_path = read_str(args, "path")
            .or_else(|| read_str(args, "file"))
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| anyhow::anyhow!("缺少要共享的文件路径（path）。"))?;
        let path = Path::new(&raw_path);
        if !path.is_file() {
            bail!("要共享的文件不存在：{}", path.display());
        }
        let ttl_secs = args
            .get("ttlSeconds")
            .and_then(Value::as_i64)
            .or_else(|| args.get("ttl").and_then(Value::as_i64))
            .unwrap_or(crate::webdrop::DEFAULT_TTL.as_secs() as i64);
        if ttl_secs < (MIN_TTL.as_secs() as i64) || ttl_secs > (MAX_TTL.as_secs() as i64) {
            bail!(
                "有效期 ttlSeconds 必须在 {} 到 {} 秒之间。",
                MIN_TTL.as_secs(),
                MAX_TTL.as_secs()
            );
        }
        let max_downloads = args
            .get("maxDownloads")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        if max_downloads < 0 || max_downloads > (i32::MAX as i64) {
            bail!("maxDownloads 不能为负数（0 表示过期前不限次数）。");
        }
        let server = self.ensure_webdrop();
        let info = server.create_drop(
            path,
            Some(Duration::from_secs(ttl_secs as u64)),
            max_downloads as i32,
        )?;
        Ok(serde_json::to_value(info)?)
    }

    fn cmd_drop_list(&self, args: &Map<String, Value>) -> Value {
        let include_inactive = read_flag(args, "includeInactive");
        let server = self.webdrop.lock().unwrap_or_else(|e| e.into_inner()).clone();
        match server {
            Some(s) => json!({
                "listening": s.is_listening(),
                "port": s.port(),
                "drops": s.list_drops(include_inactive),
            }),
            None => json!({
                "listening": false,
                "port": 0,
                "drops": [],
            }),
        }
    }

    fn cmd_drop_revoke(&self, args: &Map<String, Value>) -> anyhow::Result<Value> {
        let drop_id = read_str(args, "id")
            .or_else(|| read_str(args, "dropId"))
            .unwrap_or_default()
            .trim()
            .to_string();
        if drop_id.is_empty() {
            bail!("缺少要撤销的链接编号（id）。");
        }
        let server = self.webdrop.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let revoked = server.is_some_and(|s| s.revoke_drop(&drop_id));
        Ok(json!({
            "id": drop_id,
            "revoked": revoked,
        }))
    }
}

fn format_device_name(device_id: &str, preferred: Option<&str>) -> String {
    if let Some(name) = preferred.map(str::trim).filter(|s| !s.is_empty()) {
        return name.to_owned();
    }
    if cfg!(target_os = "android") {
        format!("MPT 手机 {device_id}")
    } else {
        local_machine_name()
    }
}

fn default_cloud_providers() -> Vec<CloudProvider> {
    vec![
        CloudProvider {
            id: "quark".to_string(),
            name: "夸克网盘".to_string(),
            authorization_available: false,
            unavailable_reason: Some(
                "尚未接入可用于文件上传的同机授权。Cookie 驱动不能直接读取其他浏览器的登录；TV 扫码驱动不支持上传。"
                    .to_string(),
            ),
        },
        CloudProvider {
            id: "baidu".to_string(),
            name: "百度网盘".to_string(),
            authorization_available: false,
            unavailable_reason: Some(
                "正在接入百度授权回调；当前版本没有可完成并验证的同机授权入口。".to_string(),
            ),
        },
    ]
}

fn record_json(
    name: &str,
    state: &str,
    message: &str,
    done: i64,
    total: i64,
    direction: &str,
    peer: &str,
    delivery: &str,
) -> Value {
    json!({
        "name": name,
        "done": done,
        "total": total,
        "state": state,
        "message": message,
        "time": now_rfc3339(),
        "direction": direction,
        "peer": peer,
        "delivery": delivery,
    })
}

fn outcome_json(path: &str, name: &str, state: &str, delivery: &str, peer: &str, message: &str) -> Value {
    json!({
        "path": path,
        "name": name,
        "state": state,
        "delivery": delivery,
        "peer": peer,
        "message": message,
    })
}

fn sweep_outbox(data_root: &Path) {
    let outbox = data_root.join("outbox");
    let Ok(entries) = std::fs::read_dir(&outbox) else {
        return;
    };
    let cutoff = SystemTime::now()
        .checked_sub(Duration::from_secs(24 * 60 * 60))
        .unwrap_or(SystemTime::UNIX_EPOCH);
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_dir() {
            continue;
        }
        if meta.modified().is_ok_and(|t| t < cutoff) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

fn read_str(args: &Map<String, Value>, key: &str) -> Option<String> {
    args.get(key).and_then(Value::as_str).map(String::from)
}

fn read_flag(args: &Map<String, Value>, key: &str) -> bool {
    args.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn peer_text(peer: &Map<String, Value>, key: &str) -> String {
    peer.get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

fn required_peer_id(args: &Map<String, Value>) -> anyhow::Result<String> {
    let id = read_str(args, "deviceId").unwrap_or_default();
    let trimmed = id.trim();
    if trimmed.is_empty() {
        bail!("请选择要操作的设备。");
    }
    validate_device_id(trimmed)
}

fn required_item_id(args: &Map<String, Value>) -> anyhow::Result<String> {
    let value = read_str(args, "itemId").unwrap_or_default();
    let trimmed = value.trim();
    if trimmed.is_empty() {
        bail!("请选择要操作的条目。");
    }
    if trimmed.len() != 32 || !is_hex_str(trimmed) {
        bail!("条目编号无效。");
    }
    Ok(trimmed.to_string())
}

fn required_nonempty_arg(args: &Map<String, Value>, key: &str) -> anyhow::Result<String> {
    read_str(args, key)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("缺少 {key}。"))
}

fn read_optional_string(node: &Value, key: &str) -> anyhow::Result<Option<String>> {
    match node {
        Value::Null => Ok(None),
        Value::String(s) => Ok(Some(s.clone())),
        _ => bail!("设置项 {key} 需要文本值或 null。"),
    }
}

fn read_path_array(node: &Value) -> anyhow::Result<Vec<String>> {
    match node {
        Value::Null => Ok(Vec::new()),
        Value::Array(arr) => {
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                match item {
                    Value::Null => continue,
                    Value::String(s) => out.push(s.clone()),
                    _ => bail!("设置项 attachmentPaths 需要路径数组或 null。"),
                }
            }
            Ok(out)
        }
        _ => bail!("设置项 attachmentPaths 需要路径数组或 null。"),
    }
}

/// Ensures `PROV_PAIRED_INBOX` constant remains linked for sibling inbox hooks.
#[allow(dead_code)]
pub fn paired_inbox_provenance() -> &'static str {
    PROV_PAIRED_INBOX
}
