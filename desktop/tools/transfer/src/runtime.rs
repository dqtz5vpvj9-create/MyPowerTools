//! Integrated runtime coordinator uniting `mpt-file-transfer` and `mpt-transfer-cloud`.
//!
//! Guarantees:
//! - One secret vault (`OsSecretStore` by default, `MemorySecretStore` in tests; never plaintext).
//! - Single writer per shared file (`preferences.json`, `history.json`, `own-devices.json` owned by
//!   `TransferRuntime`; `relay-account.json`, `cloud-payloads.json`, `cloud-accounts.json` owned by
//!   `CloudContext` and reloaded into `TransferRuntime` after mutation).
//! - Shared cross-crate `tokio::sync::Mutex` gates and uncached disk reads on `assistant.json`,
//!   `inbox-identity`, and `publish-pending.json`.
//! - Live event forwarding into one monotonic broadcast stream and linked cancellation across all
//!   direct, WebDrop, cloud/OpenList, relay, inbox, and cloud-payload loops.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::Duration;

use anyhow::{Context, bail};
use chrono::{DateTime, Utc};
use serde_json::Value;
use tokio::sync::{Mutex, broadcast};
use tokio_util::sync::CancellationToken;
use url::Url;

use mpt_file_transfer::hooks::{DownloadsHook, ExternalHooks, NetworkHook};
use mpt_file_transfer::redact::redact_log;
use mpt_file_transfer::{RuntimeEvent, TransferRuntime, get_or_init_runtime, register_hooks};
use mpt_transfer_cloud::commands::{openlist_stop_managed, run_unit};
use mpt_transfer_cloud::context::{
    CloudContext, DownloadPublisher, RuntimeOverrides, register_context, remove_context,
};
use mpt_transfer_cloud::models::OwnDevice as CloudOwnDevice;
use mpt_transfer_cloud::public_inbox::InboxRelay;
use mpt_transfer_cloud::secrets::SecretStore as CloudSecretStore;

use crate::hooks::{DownloadsAdapter, IntegratedCloudHook, IntegratedRelayHook};
use crate::paths::{canonical_root_key, resolve_data_dir};
use crate::secrets::{CloudSecretAdapter, default_secret_store};

pub type TransferEvent = RuntimeEvent;

/// Per-`MPT_DATA_ROOT` dependency and endpoint overrides (used primarily by isolated loopback tests).
#[derive(Clone, Default)]
pub struct TransferOverrides {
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
    pub secret_store: Option<Arc<dyn CloudSecretStore>>,
    pub downloads: Option<Arc<dyn DownloadsHook>>,
    pub network: Option<Arc<dyn NetworkHook>>,
    pub device_name: Option<String>,
    pub local_addresses: Option<Vec<String>>,
    pub receiving_enabled: Option<bool>,
}

struct IntegratedEntry {
    data_dir: PathBuf,
    lifetime: CancellationToken,
    transfer_runtime: Arc<TransferRuntime>,
    cloud_ctx: Arc<CloudContext>,
}

struct Registry {
    entries: StdMutex<HashMap<PathBuf, Arc<IntegratedEntry>>>,
    overrides: StdMutex<HashMap<PathBuf, TransferOverrides>>,
    init_gates: StdMutex<HashMap<PathBuf, Arc<Mutex<()>>>>,
}

fn registry() -> &'static Registry {
    static REG: OnceLock<Registry> = OnceLock::new();
    REG.get_or_init(|| Registry {
        entries: StdMutex::new(HashMap::new()),
        overrides: StdMutex::new(HashMap::new()),
        init_gates: StdMutex::new(HashMap::new()),
    })
}

fn init_gate_for(key: &Path) -> Arc<Mutex<()>> {
    let mut guard = registry()
        .init_gates
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    guard
        .entry(key.to_path_buf())
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

/// Registers per-root overrides before the first [`execute`](crate::execute) or [`run`](crate::run)
/// call on `root`. Fails if the runtime for `root` is already active (call [`shutdown`](crate::shutdown) first).
pub fn register_overrides(root: &Path, overrides: TransferOverrides) -> anyhow::Result<()> {
    let data_dir = resolve_data_dir(root);
    let key = canonical_root_key(&data_dir);
    let reg = registry();
    let entries = reg.entries.lock().unwrap_or_else(|e| e.into_inner());
    if entries.contains_key(&key) {
        bail!("该数据目录的传输运行时已在运行，请先调用 shutdown(root) 再注册覆盖配置。");
    }
    drop(entries);
    let mut map = reg.overrides.lock().unwrap_or_else(|e| e.into_inner());
    map.insert(key, overrides);
    Ok(())
}

/// Subscribes to the unified monotonic event stream covering direct, WebDrop, cloud, OpenList,
/// relay, inbox, and assistant events for `root`.
pub fn subscribe_events(root: &Path) -> Option<broadcast::Receiver<TransferEvent>> {
    let data_dir = resolve_data_dir(root);
    mpt_file_transfer::subscribe_events(&data_dir)
}

async fn ensure_entry(root: &Path) -> anyhow::Result<Arc<IntegratedEntry>> {
    let resolved = resolve_data_dir(root);
    let pre_key = canonical_root_key(&resolved);
    std::fs::create_dir_all(&resolved)
        .with_context(|| format!("无法创建文件互传数据目录：{}", resolved.display()))?;
    let key = canonical_root_key(&resolved);

    let gate = init_gate_for(&key);
    let _init_guard = gate.lock().await;

    if let Some(existing) = registry()
        .entries
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&key)
        .cloned()
    {
        return Ok(existing);
    }

    let overrides = {
        let map = registry()
            .overrides
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        map.get(&key)
            .or_else(|| map.get(&pre_key))
            .cloned()
            .unwrap_or_default()
    };

    let lifetime = CancellationToken::new();
    let assistant_state_gate = Arc::new(Mutex::new(()));
    let assistant_sync_gate = Arc::new(Mutex::new(()));
    let inbox_gate = Arc::new(Mutex::new(()));
    let publishing_gate = Arc::new(Mutex::new(()));

    let secret_store: Arc<dyn CloudSecretStore> = overrides
        .secret_store
        .clone()
        .unwrap_or_else(|| default_secret_store(&key));
    let ft_secrets = Arc::new(CloudSecretAdapter::new(Arc::clone(&secret_store)));

    let rt_cell: Arc<OnceLock<Arc<TransferRuntime>>> = Arc::new(OnceLock::new());
    let ctx_cell: Arc<OnceLock<Arc<CloudContext>>> = Arc::new(OnceLock::new());

    let rt_for_settings = Arc::clone(&rt_cell);
    let settings_provider: Arc<dyn Fn() -> serde_json::Map<String, Value> + Send + Sync> =
        Arc::new(move || {
            rt_for_settings
                .get()
                .map(|rt| rt.live_settings())
                .unwrap_or_default()
        });

    let rt_for_own = Arc::clone(&rt_cell);
    let own_devices_provider: Arc<dyn Fn() -> Vec<CloudOwnDevice> + Send + Sync> =
        Arc::new(move || {
            rt_for_own
                .get()
                .map(|rt| {
                    rt.live_own_devices()
                        .into_iter()
                        .map(|d| CloudOwnDevice {
                            device_id: d.device_id,
                            name: d.name,
                            address: d.address,
                            confirmed_at: DateTime::parse_from_rfc3339(&d.confirmed_at)
                                .map(|dt| dt.with_timezone(&Utc))
                                .unwrap_or_else(|_| Utc::now()),
                        })
                        .collect()
                })
                .unwrap_or_default()
        });

    let rt_for_confirm = Arc::clone(&rt_cell);
    let confirm_own_device_hook: Arc<dyn Fn(String, String, String) + Send + Sync> =
        Arc::new(move |device_id, name, address| {
            if let Some(rt) = rt_for_confirm.get().cloned() {
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    handle.spawn(async move {
                        let _ = rt
                            .confirm_own_device_external(&device_id, &name, &address)
                            .await;
                    });
                }
            }
        });

    let rt_for_cancel = Arc::clone(&rt_cell);
    let item_cancel_lookup: Arc<dyn Fn(&str) -> CancellationToken + Send + Sync> =
        Arc::new(move |item_id| {
            rt_for_cancel
                .get()
                .map(|rt| rt.item_cancel_token_for(item_id))
                .unwrap_or_default()
        });

    let rt_for_events = Arc::clone(&rt_cell);
    let relay_event_sink: Arc<dyn Fn(&str, Value) + Send + Sync> =
        Arc::new(move |event_type, payload| {
            if let Some(rt) = rt_for_events.get() {
                rt.emit_external_event(event_type, payload);
            }
        });

    let download_publisher: Option<Arc<dyn DownloadPublisher>> = overrides
        .downloads
        .as_ref()
        .map(|d| Arc::new(DownloadsAdapter::new(Arc::clone(d), lifetime.clone())) as Arc<dyn DownloadPublisher>);

    let cloud_overrides = RuntimeOverrides {
        public_relay_base_url: overrides.public_relay_base_url.clone(),
        tail_relay_base_url: overrides.tail_relay_base_url.clone(),
        inbox_relays: overrides.inbox_relays.clone(),
        fallback_delay: overrides.fallback_delay,
        quark_owner_origin: overrides.quark_owner_origin.clone(),
        quark_share_origin: overrides.quark_share_origin.clone(),
        allow_loopback_quark_download: overrides.allow_loopback_quark_download,
        openlist_executable: overrides.openlist_executable.clone(),
        openlist_port: overrides.openlist_port,
        openlist_module_dir: overrides.openlist_module_dir.clone(),
        secret_store: Some(Arc::clone(&secret_store)),
        download_publisher,
        device_name: overrides.device_name.clone(),
        local_addresses: overrides.local_addresses.clone(),
        receiving_enabled: Some(overrides.receiving_enabled.unwrap_or(true)),
        assistant_state_gate: Some(Arc::clone(&assistant_state_gate)),
        assistant_sync_gate: Some(Arc::clone(&assistant_sync_gate)),
        assistant_bypass_cache: true,
        inbox_gate: Some(Arc::clone(&inbox_gate)),
        publishing_gate: Some(Arc::clone(&publishing_gate)),
        cloud_accounts_bypass_cache: true,
        settings_provider: Some(settings_provider),
        own_devices_provider: Some(own_devices_provider),
        confirm_own_device_hook: Some(confirm_own_device_hook),
        item_cancel_lookup: Some(item_cancel_lookup),
        relay_event_sink: Some(relay_event_sink),
    };

    let cloud_ctx = register_context(&key, cloud_overrides);
    let _ = ctx_cell.set(Arc::clone(&cloud_ctx));

    let ctx_for_notify = Arc::clone(&ctx_cell);
    let rt_for_notify = Arc::clone(&rt_cell);
    let on_state_changed: Arc<dyn Fn(&str) + Send + Sync + 'static> = Arc::new(move |reason| {
        let Some(ctx) = ctx_for_notify.get() else {
            return;
        };
        match reason {
            "settings" => {
                ctx.invalidate_settings_cache();
                ctx.invalidate_cloud_relay();
                ctx.interrupt_receive_poll();
                ctx.interrupt_inbox_poll();
                ctx.signal_assistant();
            }
            "conversation" => {
                let _ = ctx.refresh_conversation_from_secrets();
                ctx.wake_cloud_payloads();
            }
            "inbox" => {
                let _ = ctx.refresh_inbox_identity_from_secrets();
                ctx.interrupt_inbox_poll();
            }
            "receiving" => {
                let enabled = rt_for_notify.get().is_some_and(|rt| rt.is_receiving());
                ctx.receiving_enabled.store(enabled, Ordering::SeqCst);
                if enabled {
                    ctx.signal_assistant();
                    ctx.inbox_signal.notify_one();
                } else {
                    ctx.interrupt_receive_poll();
                    ctx.interrupt_inbox_poll();
                }
            }
            "assistant" => {
                ctx.signal_assistant();
            }
            "cloud-accounts" => {
                ctx.invalidate_cloud_accounts_cache();
                ctx.signal_assistant();
                ctx.wake_cloud_payloads();
            }
            "own-devices" => {
                ctx.signal_assistant();
            }
            _ => {}
        }
    });

    let ft_hooks = ExternalHooks {
            device_name: overrides.device_name.clone(),
        cloud: Some(Arc::new(IntegratedCloudHook::new(Arc::clone(&cloud_ctx)))),
        relay: Some(Arc::new(IntegratedRelayHook::new(Arc::clone(&cloud_ctx)))),
        downloads: overrides.downloads.clone(),
        secrets: Some(ft_secrets),
        network: overrides.network.clone(),
        assistant_state_gate: Some(assistant_state_gate),
        assistant_sync_gate: Some(assistant_sync_gate),
        inbox_gate: Some(inbox_gate),
        publishing_gate: Some(publishing_gate),
        require_external_secrets: true,
        on_state_changed: Some(on_state_changed),
    };

    register_hooks(&key, ft_hooks)?;

    let transfer_runtime = match get_or_init_runtime(&key).await {
        Ok(rt) => rt,
        Err(err) => {
            remove_context(&key);
            return Err(anyhow::anyhow!("{}", redact_log(&err.to_string())));
        }
    };
    let _ = rt_cell.set(Arc::clone(&transfer_runtime));

    let _ = cloud_ctx.refresh_conversation_from_secrets();
    let _ = cloud_ctx.refresh_inbox_identity_from_secrets();
    let initial_receiving = overrides
        .receiving_enabled
        .unwrap_or_else(|| transfer_runtime.is_receiving());
    cloud_ctx
        .receiving_enabled
        .store(initial_receiving, Ordering::SeqCst);

    let entry = Arc::new(IntegratedEntry {
        data_dir: key.clone(),
        lifetime,
        transfer_runtime,
        cloud_ctx,
    });
    registry()
        .entries
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(key, Arc::clone(&entry));
    Ok(entry)
}

/// Executes any `file-transfer.*` command through the unified runtime for `root`.
pub async fn execute(root: &Path, command: &str, args: Value) -> anyhow::Result<Value> {
    let entry = ensure_entry(root).await?;
    entry
        .transfer_runtime
        .execute(command, args)
        .await
        .map_err(|err| anyhow::anyhow!("{}", redact_log(&err.to_string())))
}

/// Runs a background service unit until `cancel` triggers or [`shutdown`] is called.
///
/// Supported units:
/// - `""`, `"file-transfer"`, `"file-transfer.service"`, `"file-transfer.receive"`,
///   `"file-transfer.assistant"`: runs direct TCP receiver/beacon/direct worker AND all
///   `mpt-transfer-cloud` loops (`relay-receive`, `relay-worker`, `inbox-receive`,
///   `inbox-deposit`, `cloud-payloads`).
/// - `"file-transfer.webdrop"`: manages active WebDrop listener lifetime.
/// - Cloud sub-units (`"relay-receive"`, `"relay-worker"`, `"inbox-receive"`, `"inbox-deposit"`,
///   `"cloud-payloads"`, `"all"`, `"transfer-cloud"`, `"file-transfer-cloud"`, and
///   `"transfer-cloud.*"` aliases).
pub async fn run(root: PathBuf, unit: String, cancel: CancellationToken) -> anyhow::Result<()> {
    let entry = ensure_entry(&root).await?;
    let linked = CancellationToken::new();
    let linked_watcher = linked.clone();
    let life_watcher = entry.lifetime.clone();
    let cancel_watcher = cancel.clone();
    let watcher = tokio::spawn(async move {
        tokio::select! {
            _ = cancel_watcher.cancelled() => linked_watcher.cancel(),
            _ = life_watcher.cancelled() => linked_watcher.cancel(),
            _ = linked_watcher.cancelled() => {},
        }
    });

    let result = match unit.as_str() {
        "" | "file-transfer" | "file-transfer.service" | "file-transfer.receive"
        | "file-transfer.assistant" => {
            entry
                .cloud_ctx
                .receiving_enabled
                .store(entry.transfer_runtime.is_receiving(), Ordering::SeqCst);
            let rt_fut = {
                let rt = Arc::clone(&entry.transfer_runtime);
                let unit_owned = unit.clone();
                let tok = linked.clone();
                async move {
                    let res = rt.run_service(&unit_owned, tok.clone()).await;
                    tok.cancel();
                    res
                }
            };
            let cloud_fut = {
                let ctx = Arc::clone(&entry.cloud_ctx);
                let tok = linked.clone();
                async move {
                    let res = run_unit(Arc::clone(&ctx), "all", tok.clone()).await;
                    tok.cancel();
                    res
                }
            };
            let res = tokio::try_join!(rt_fut, cloud_fut).map(|_| ());
            entry.cloud_ctx.receiving_enabled.store(false, Ordering::SeqCst);
            res
        }
        "file-transfer.webdrop" => {
            entry.transfer_runtime.run_service(&unit, linked.clone()).await
        }
        "relay-receive"
        | "transfer-cloud.relay-receive"
        | "relay-worker"
        | "transfer-cloud.relay-worker"
        | "inbox-receive"
        | "transfer-cloud.inbox-receive"
        | "inbox-deposit"
        | "transfer-cloud.inbox-deposit"
        | "cloud-payloads"
        | "transfer-cloud.cloud-payloads"
        | "all"
        | "transfer-cloud"
        | "file-transfer-cloud" => run_unit(Arc::clone(&entry.cloud_ctx), &unit, linked.clone()).await,
        other => {
            linked.cancel();
            let _ = watcher.await;
            bail!("不支持的后台服务单元：{other}。");
        }
    };

    linked.cancel();
    let _ = watcher.await;
    result.map_err(|err| anyhow::anyhow!("{}", redact_log(&err.to_string())))
}

/// Gracefully stops background loops, managed OpenList, direct receiver, WebDrop, and cached state
/// for `root`, and clears any registered overrides for `root`.
pub async fn shutdown(root: &Path) -> anyhow::Result<()> {
    let resolved = resolve_data_dir(root);
    let key = canonical_root_key(&resolved);

    let entry = {
        let mut entries = registry()
            .entries
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        entries.remove(&key)
    };
    registry()
        .overrides
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&key);

    if let Some(entry) = entry {
        entry.lifetime.cancel();
        entry.cloud_ctx.receiving_enabled.store(false, Ordering::SeqCst);
        entry.cloud_ctx.interrupt_receive_poll();
        entry.cloud_ctx.interrupt_inbox_poll();
        entry.cloud_ctx.signal_assistant();
        entry.cloud_ctx.wake_cloud_payloads();
        let _ = openlist_stop_managed(&entry.cloud_ctx).await;
        mpt_file_transfer::shutdown(&entry.data_dir).await?;
        remove_context(&entry.data_dir);
    } else {
        let _ = mpt_file_transfer::shutdown(&key).await;
        remove_context(&key);
    }
    Ok(())
}

/// Shuts down every active integrated runtime (useful in process exit hooks and test harnesses).
pub async fn shutdown_all() -> anyhow::Result<()> {
    let keys: Vec<PathBuf> = registry()
        .entries
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .keys()
        .cloned()
        .collect();
    for key in keys {
        shutdown(&key).await?;
    }
    Ok(())
}
