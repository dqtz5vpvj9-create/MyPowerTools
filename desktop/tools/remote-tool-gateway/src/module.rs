//! Per-data-root module handle, `preferences.json` persistence, command dispatch (`execute`),
//! and background service entry point (`run`).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use serde_json::{Map, Value, json};
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::sync::CancellationToken;

use crate::dispatcher::{CallbackDispatcher, CoreDispatchCallback, CoreDispatcher, FailClosedDispatcher};
use crate::redaction::redact_text;
use crate::service::{ChangeListener, RemoteToolGatewayOptions, RemoteToolGatewayService};
use crate::store::{LocalFileSecretStore, SecretStore};
use crate::tailnet::{is_loopback, try_parse_tailnet};
use crate::wire::{DEFAULT_PORT, FILE_TRANSFER_PORT, MODULE_ID, commands};

const SETTING_KEYS: &[&str] = &["listenAddress", "port", "listenerEnabled"];

fn default_settings() -> Map<String, Value> {
    let mut map = Map::new();
    map.insert("listenAddress".to_owned(), Value::String(String::new()));
    map.insert("port".to_owned(), json!(DEFAULT_PORT));
    map.insert("listenerEnabled".to_owned(), Value::Bool(false));
    map
}

struct ModuleState {
    initialized: bool,
    settings: Map<String, Value>,
    listener_error: String,
    revision: u64,
}

/// Shared per-data-root gateway handle managing `preferences.json` and [`RemoteToolGatewayService`].
///
/// Defaults to [`FailClosedDispatcher`] for command execution and [`LocalFileSecretStore`] for
/// standalone credential persistence (hosts may still inject an OS vault via `set_secret_store`).
pub struct GatewayHandle {
    root: PathBuf,
    service: AsyncMutex<Arc<RemoteToolGatewayService>>,
    dispatcher: Mutex<Arc<dyn CoreDispatcher>>,
    secrets: Mutex<Option<Arc<dyn SecretStore>>>,
    change_listeners: Mutex<Vec<(Option<String>, ChangeListener)>>,
    operations: AsyncMutex<()>,
    state: Mutex<ModuleState>,
    allow_loopback_for_tests: bool,
}

impl GatewayHandle {
    pub fn new(root: PathBuf, allow_loopback_for_tests: bool) -> Self {
        let secrets: Arc<dyn SecretStore> = Arc::new(LocalFileSecretStore::new(&root));
        let dispatcher: Arc<dyn CoreDispatcher> = Arc::new(FailClosedDispatcher);
        let options = RemoteToolGatewayOptions {
            allow_loopback_transport: allow_loopback_for_tests,
            ..RemoteToolGatewayOptions::default()
        };
        let service = RemoteToolGatewayService::new(&root, secrets, dispatcher.clone(), options);
        Self {
            root,
            service: AsyncMutex::new(Arc::new(service)),
            dispatcher: Mutex::new(dispatcher),
            secrets: Mutex::new(None),
            change_listeners: Mutex::new(Vec::new()),
            operations: AsyncMutex::new(()),
            state: Mutex::new(ModuleState {
                initialized: false,
                settings: default_settings(),
                listener_error: String::new(),
                revision: 1,
            }),
            allow_loopback_for_tests,
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub async fn service(&self) -> Arc<RemoteToolGatewayService> {
        self.service.lock().await.clone()
    }

    fn current_secrets(&self) -> Arc<dyn SecretStore> {
        self.secrets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .unwrap_or_else(|| Arc::new(LocalFileSecretStore::new(&self.root)))
    }

    fn current_listeners(&self) -> Vec<ChangeListener> {
        self.change_listeners
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|(_, l)| Arc::clone(l))
            .collect()
    }

    fn build_service(
        &self,
        secrets: Arc<dyn SecretStore>,
        dispatcher: Arc<dyn CoreDispatcher>,
    ) -> Arc<RemoteToolGatewayService> {
        let options = RemoteToolGatewayOptions {
            allow_loopback_transport: self.allow_loopback_for_tests,
            ..RemoteToolGatewayOptions::default()
        };
        let service = Arc::new(RemoteToolGatewayService::new(
            &self.root,
            secrets,
            dispatcher,
            options,
        ));
        service.replace_change_listeners(self.current_listeners());
        service
    }

    pub async fn set_dispatcher(&self, dispatcher: Arc<dyn CoreDispatcher>) {
        *self.dispatcher.lock().unwrap_or_else(|e| e.into_inner()) = Arc::clone(&dispatcher);
        self.service.lock().await.set_dispatcher(dispatcher).await;
    }

    pub async fn set_change_listener(&self, key: &str, listener: ChangeListener) {
        let listeners = {
            let mut guard = self
                .change_listeners
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some((_, slot)) = guard
                .iter_mut()
                .find(|(existing, _)| existing.as_deref() == Some(key))
            {
                *slot = listener;
            } else {
                guard.push((Some(key.to_owned()), listener));
            }
            guard.iter().map(|(_, l)| Arc::clone(l)).collect()
        };
        self.service
            .lock()
            .await
            .replace_change_listeners(listeners);
    }

    pub async fn clear_change_listeners(&self) {
        self.change_listeners
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.service
            .lock()
            .await
            .replace_change_listeners(Vec::new());
    }

    pub async fn set_secret_store(&self, store: Arc<dyn SecretStore>) {
        let _op = self.operations.lock().await;
        *self.secrets.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::clone(&store));
        let dispatcher = self
            .dispatcher
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let new_service = self.build_service(store, dispatcher);
        let old = {
            let mut slot = self.service.lock().await;
            std::mem::replace(&mut *slot, new_service)
        };
        old.shutdown().await;
        self.state.lock().unwrap_or_else(|e| e.into_inner()).initialized = false;
    }

    pub async fn ensure_initialized(&self) -> anyhow::Result<Arc<RemoteToolGatewayService>> {
        let _op = self.operations.lock().await;
        let already = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .initialized;
        let (service, rebuilt) = {
            let mut slot = self.service.lock().await;
            if slot.is_shutdown() {
                let dispatcher = self
                    .dispatcher
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                let fresh = self.build_service(self.current_secrets(), dispatcher);
                *slot = Arc::clone(&fresh);
                self.state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .initialized = false;
                (fresh, true)
            } else {
                (Arc::clone(&slot), false)
            }
        };
        if already && !rebuilt {
            return Ok(service);
        }

        tokio::fs::create_dir_all(&self.root).await?;
        let prefs_path = self.root.join("preferences.json");
        let mut settings = if let Ok(raw) = tokio::fs::read_to_string(&prefs_path).await {
            let parsed: Value = serde_json::from_str(&raw).map_err(|err| {
                anyhow::anyhow!(
                    "设置文件已损坏，未做任何修改：{}。请修复或重命名该文件后重新加载工具。({err})",
                    prefs_path.display()
                )
            })?;
            let obj = parsed.as_object().ok_or_else(|| {
                anyhow::anyhow!(
                    "设置文件已损坏，未做任何修改：{}。设置文件的根节点必须是对象。",
                    prefs_path.display()
                )
            })?;
            merge_maps(&default_settings(), obj)
        } else {
            default_settings()
        };

        if arg_string(Some(&settings), "listenAddress").is_empty()
            && let Some(first_ip) = service.available_tailnet_addresses().first()
        {
            settings.insert("listenAddress".to_owned(), Value::String(first_ip.to_string()));
        }

        service.initialize().await?;
        let initial_json = Value::Object(settings.clone()).to_string();
        write_atomic(&prefs_path, &initial_json).await?;

        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.settings = settings;
            st.initialized = true;
        }
        Ok(service)
    }

    pub async fn execute_command(
        &self,
        command: &str,
        args: Value,
    ) -> anyhow::Result<Value> {
        let args_map = match args {
            Value::Object(map) => map,
            Value::Null => Map::new(),
            _ => anyhow::bail!("命令参数必须是 JSON 对象。"),
        };
        let service = self.ensure_initialized().await?;
        let cancel = CancellationToken::new();

        match command {
            commands::INSPECT => {
                let include_catalog = arg_bool(Some(&args_map), "includeCatalog", true);
                let enabled = self.setting_bool("listenerEnabled");
                let mut payload = service.describe(enabled, include_catalog, cancel.clone()).await;
                let reachable = service.ping_host(cancel).await;
                let (settings_clone, listener_error) = {
                    let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    (Value::Object(st.settings.clone()), st.listener_error.clone())
                };
                if let Some(obj) = payload.as_object_mut() {
                    obj.insert("hostReachable".to_owned(), Value::Bool(reachable));
                    obj.insert("settings".to_owned(), settings_clone);
                    obj.insert("listenerError".to_owned(), Value::String(listener_error));
                }
                Ok(payload)
            }
            commands::LISTENER_START => {
                let _op = self.operations.lock().await;
                let mut address = arg_string(Some(&args_map), "address");
                if address.is_empty() {
                    address = self.setting_string("listenAddress");
                }
                if address.is_empty()
                    && let Some(first_ip) = service.available_tailnet_addresses().first()
                {
                    address = first_ip.to_string();
                }
                let port_i64 = arg_i64(Some(&args_map), "port", self.setting_i64("port"));
                let port = u16::try_from(port_i64)
                    .map_err(|_| anyhow::anyhow!("监听端口应在 1024–65535 之间。"))?;

                match service.start_listener(&address, port).await {
                    Ok(endpoint) => {
                        let bound_port = service.listener_port().await;
                        {
                            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                            st.settings
                                .insert("listenAddress".to_owned(), Value::String(address));
                            st.settings.insert("port".to_owned(), json!(bound_port));
                            st.settings
                                .insert("listenerEnabled".to_owned(), Value::Bool(true));
                            st.listener_error.clear();
                        }
                        self.persist_settings().await?;
                        Ok(json!({ "running": true, "endpoint": endpoint }))
                    }
                    Err(err) => {
                        let redacted = redact_text(&err.to_string());
                        self.state.lock().unwrap_or_else(|e| e.into_inner()).listener_error =
                            redacted;
                        Err(err)
                    }
                }
            }
            commands::LISTENER_STOP => {
                let _op = self.operations.lock().await;
                service.stop_listener().await;
                {
                    let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    st.settings
                        .insert("listenerEnabled".to_owned(), Value::Bool(false));
                    st.listener_error.clear();
                }
                self.persist_settings().await?;
                Ok(json!({ "running": false }))
            }
            commands::GRANT_CREATE => {
                let device_name = arg_string(Some(&args_map), "deviceName");
                let command_ids = arg_string_list(Some(&args_map), "commandIds");
                let allow_elevated = arg_bool(Some(&args_map), "allowElevated", false);
                service
                    .create_grant(&device_name, &command_ids, allow_elevated)
                    .await
            }
            commands::GRANT_UPDATE => {
                let grant_id = arg_string(Some(&args_map), "grantId");
                let device_name = arg_string(Some(&args_map), "deviceName");
                let command_ids = arg_string_list(Some(&args_map), "commandIds");
                let allow_elevated = arg_bool(Some(&args_map), "allowElevated", false);
                service
                    .update_grant(&grant_id, &device_name, &command_ids, allow_elevated)
                    .await
            }
            commands::GRANT_REVOKE => {
                let grant_id = arg_string(Some(&args_map), "grantId");
                service.revoke_grant(&grant_id, cancel).await
            }
            commands::GRANT_CODE => {
                let grant_id = arg_string(Some(&args_map), "grantId");
                service.get_grant_code(&grant_id).await
            }
            commands::CONFIRMATION_CLAIM => {
                let invocation_id = arg_string(Some(&args_map), "invocationId");
                service.claim_confirmation(&invocation_id, cancel).await
            }
            commands::CONFIRMATION_RESOLVE => service.resolve_confirmation(&args_map),
            _ => anyhow::bail!("未知的远程工具访问操作：{command}"),
        }
    }

    pub fn validate_settings(&self, patch: &Map<String, Value>) -> anyhow::Result<()> {
        for key in patch.keys() {
            if !SETTING_KEYS.contains(&key.as_str()) {
                anyhow::bail!("不支持设置项：{key}。");
            }
        }
        let merged = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            merge_maps(&st.settings, patch)
        };
        let address = arg_string(Some(&merged), "listenAddress");
        if !address.is_empty() && try_parse_tailnet(&address).is_none() {
            let loopback_ok = self.allow_loopback_for_tests
                && address
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(is_loopback);
            if !loopback_ok {
                anyhow::bail!(
                    "监听地址必须是本机当前的 Tailscale IP（100.64.0.0/10 或 fd7a:115c:a1e0::/48）。"
                );
            }
        }
        let port = arg_i64(Some(&merged), "port", 0);
        if !(1024..=65535).contains(&port) {
            anyhow::bail!("监听端口应在 1024–65535 之间。");
        }
        if port == i64::from(FILE_TRANSFER_PORT) {
            anyhow::bail!("端口 {FILE_TRANSFER_PORT} 已被文件互传使用，请换一个端口。");
        }
        Ok(())
    }

    pub async fn apply_settings(&self, patch: &Map<String, Value>) -> anyhow::Result<Value> {
        let service = self.ensure_initialized().await?;
        let _op = self.operations.lock().await;
        self.validate_settings(patch)?;
        let mut merged = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            merge_maps(&st.settings, patch)
        };
        let enabled = arg_bool(Some(&merged), "listenerEnabled", false);
        let mut address = arg_string(Some(&merged), "listenAddress");
        let port = u16::try_from(arg_i64(Some(&merged), "port", i64::from(DEFAULT_PORT)))
            .map_err(|_| anyhow::anyhow!("监听端口应在 1024–65535 之间。"))?;

        if enabled {
            if address.is_empty()
                && let Some(first_ip) = service.available_tailnet_addresses().first()
            {
                address = first_ip.to_string();
                merged.insert("listenAddress".to_owned(), Value::String(address.clone()));
            }
            if let Err(err) = service.start_listener(&address, port).await {
                self.state.lock().unwrap_or_else(|e| e.into_inner()).listener_error =
                    redact_text(&err.to_string());
                return Err(err);
            }
        } else {
            service.stop_listener().await;
        }

        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.settings = merged;
            st.listener_error.clear();
        }
        self.persist_settings().await?;
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        Ok(json!({
            "moduleId": MODULE_ID,
            "revision": st.revision,
            "values": Value::Object(st.settings.clone()),
        }))
    }

    pub fn settings_snapshot(&self) -> Value {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        json!({
            "moduleId": MODULE_ID,
            "revision": st.revision,
            "values": Value::Object(st.settings.clone()),
        })
    }

    async fn try_recover_listener(&self, service: &Arc<RemoteToolGatewayService>) -> bool {
        if !self.setting_bool("listenerEnabled") {
            return true;
        }
        let available = service.available_tailnet_addresses();
        let port_i64 = self.setting_i64("port");
        let Ok(port) = u16::try_from(port_i64) else {
            return false;
        };

        if service.listener_running().await {
            let current = service.listener_address().await;
            let current_ip: Option<std::net::IpAddr> = current.parse().ok();
            let current_is_loopback = current_ip.is_some_and(is_loopback);
            let current_still_present = current_ip.is_some_and(|ip| available.contains(&ip));
            if current_is_loopback || current_still_present || available.is_empty() {
                return true;
            }
            // Tailscale IP changed; rebind to the new Tailscale address.
            let next_ip = available[0].to_string();
            let _op = self.operations.lock().await;
            if !self.setting_bool("listenerEnabled") {
                return true;
            }
            match service.start_listener(&next_ip, port).await {
                Ok(_) => {
                    {
                        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                        st.settings
                            .insert("listenAddress".to_owned(), Value::String(next_ip));
                        st.listener_error.clear();
                    }
                    let _ = self.persist_settings().await;
                    return true;
                }
                Err(err) => {
                    self.state.lock().unwrap_or_else(|e| e.into_inner()).listener_error =
                        redact_text(&err.to_string());
                    return false;
                }
            }
        }

        // Listener is enabled but not currently running (e.g. Tailscale not yet up at boot).
        let _op = self.operations.lock().await;
        if !self.setting_bool("listenerEnabled") || service.listener_running().await {
            return true;
        }
        let configured = self.setting_string("listenAddress");
        let configured_valid = configured
            .parse::<std::net::IpAddr>()
            .ok()
            .is_some_and(|ip| {
                available.contains(&ip) || (self.allow_loopback_for_tests && is_loopback(ip))
            });
        let address = if configured_valid {
            configured
        } else if let Some(first_ip) = available.first() {
            first_ip.to_string()
        } else {
            configured
        };
        if address.is_empty() {
            return false;
        }
        match service.start_listener(&address, port).await {
            Ok(_) => {
                {
                    let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    st.settings
                        .insert("listenAddress".to_owned(), Value::String(address));
                    st.listener_error.clear();
                }
                let _ = self.persist_settings().await;
                true
            }
            Err(err) => {
                self.state.lock().unwrap_or_else(|e| e.into_inner()).listener_error =
                    redact_text(&err.to_string());
                false
            }
        }
    }

    pub async fn run_service(&self, unit: String, cancel: CancellationToken) -> anyhow::Result<()> {
        let service = self.ensure_initialized().await?;
        service
            .audit
            .record("service-start", "", "", "", "", "starting", &format!("unit={unit}"));

        // Listener is off by default; when enabled, attempt initial bind and recover on
        // Tailscale / network changes while sleeping quietly when healthy or disabled.
        let mut healthy = self.try_recover_listener(&service).await;

        loop {
            let sleep_dur = if !self.setting_bool("listenerEnabled") {
                Duration::from_secs(15)
            } else if healthy {
                Duration::from_secs(10)
            } else {
                Duration::from_secs(5)
            };
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = tokio::time::sleep(sleep_dur) => {
                    healthy = self.try_recover_listener(&service).await;
                }
            }
        }

        service.shutdown().await;
        self.state.lock().unwrap_or_else(|e| e.into_inner()).initialized = false;
        Ok(())
    }

    async fn persist_settings(&self) -> anyhow::Result<()> {
        let json_text = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            Value::Object(st.settings.clone()).to_string()
        };
        write_atomic(&self.root.join("preferences.json"), &json_text).await?;
        self.state.lock().unwrap_or_else(|e| e.into_inner()).revision += 1;
        Ok(())
    }

    fn setting_string(&self, key: &str) -> String {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        arg_string(Some(&st.settings), key)
    }

    fn setting_i64(&self, key: &str) -> i64 {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        arg_i64(Some(&st.settings), key, 0)
    }

    fn setting_bool(&self, key: &str) -> bool {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        arg_bool(Some(&st.settings), key, false)
    }
}

// ---- Per-data-root registry --------------------------------------------------------------------

fn registry() -> &'static Mutex<HashMap<PathBuf, Arc<GatewayHandle>>> {
    static REGISTRY: OnceLock<Mutex<HashMap<PathBuf, Arc<GatewayHandle>>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn normalize_root(root: &Path) -> PathBuf {
    let absolute = if root.is_absolute() {
        root.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(root))
            .unwrap_or_else(|_| root.to_path_buf())
    };
    let mut suffix = Vec::new();
    let mut cursor = absolute.as_path();
    while !cursor.exists() {
        let Some(name) = cursor.file_name() else {
            break;
        };
        let Some(parent) = cursor.parent() else {
            break;
        };
        suffix.push(name.to_os_string());
        cursor = parent;
    }
    let mut normalized = if cursor.exists() {
        std::fs::canonicalize(cursor).unwrap_or_else(|_| cursor.to_path_buf())
    } else {
        absolute
    };
    for part in suffix.into_iter().rev() {
        normalized.push(part);
    }
    normalized
}

/// Returns (creating if needed) the shared gateway handle for `root`.
pub fn shared_handle(root: &Path) -> Arc<GatewayHandle> {
    let key = normalize_root(root);
    let mut map = registry().lock().unwrap_or_else(|e| e.into_inner());
    Arc::clone(
        map.entry(key.clone())
            .or_insert_with(|| Arc::new(GatewayHandle::new(key, false))),
    )
}

/// Registers a typed core dispatcher for `root`.
pub async fn set_core_dispatcher(root: &Path, dispatcher: Arc<dyn CoreDispatcher>) {
    shared_handle(root).set_dispatcher(dispatcher).await;
}

/// Registers a typed core dispatch closure callback for `root`.
pub async fn set_core_dispatch_callback(root: &Path, callback: CoreDispatchCallback) {
    shared_handle(root)
        .set_dispatcher(Arc::new(CallbackDispatcher::new(callback)))
        .await;
}

/// Resets the dispatcher for `root` back to the fail-closed default.
pub async fn reset_core_dispatcher(root: &Path) {
    shared_handle(root)
        .set_dispatcher(Arc::new(FailClosedDispatcher))
        .await;
}

/// Injects a custom [`SecretStore`] (e.g. DPAPI / Keychain) for `root`.
pub async fn set_secret_store(root: &Path, store: Arc<dyn SecretStore>) {
    shared_handle(root).set_secret_store(store).await;
}

/// Executes one manifest command against the shared gateway instance rooted at `root`.
pub async fn execute(root: &Path, command: &str, args: Value) -> anyhow::Result<Value> {
    shared_handle(root).execute_command(command, args).await
}

/// Runs the background gateway unit for `root`, blocking idly until `cancel` is triggered.
pub async fn run(
    root: PathBuf,
    unit: String,
    cancel: CancellationToken,
) -> anyhow::Result<()> {
    let handle = shared_handle(&root);
    handle.run_service(unit, cancel).await
}

/// Shuts down, resets fail-closed callbacks, and removes the shared gateway instance for `root`.
pub async fn shutdown(root: &Path) {
    let key = normalize_root(root);
    let removed = registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&key);
    if let Some(handle) = removed {
        handle.clear_change_listeners().await;
        handle.set_dispatcher(Arc::new(FailClosedDispatcher)).await;
        *handle.secrets.lock().unwrap_or_else(|e| e.into_inner()) = None;
        handle.service().await.shutdown().await;
        handle.state.lock().unwrap_or_else(|e| e.into_inner()).initialized = false;
    }
}

// ---- Tolerant JSON arg helpers (JsonArgs.cs parity) --------------------------------------------

pub fn arg_string(args: Option<&Map<String, Value>>, key: &str) -> String {
    let Some(val) = args.and_then(|m| m.get(key)) else {
        return String::new();
    };
    match val {
        Value::String(s) => s.trim().to_owned(),
        Value::Null => String::new(),
        other => other.to_string().trim_matches('"').to_owned(),
    }
}

pub fn arg_i64(args: Option<&Map<String, Value>>, key: &str, fallback: i64) -> i64 {
    let Some(val) = args.and_then(|m| m.get(key)) else {
        return fallback;
    };
    match val {
        Value::Number(n) => n.as_i64().unwrap_or(fallback),
        Value::String(s) => s.trim().parse::<i64>().unwrap_or(fallback),
        _ => fallback,
    }
}

pub fn arg_bool(args: Option<&Map<String, Value>>, key: &str, fallback: bool) -> bool {
    let Some(val) = args.and_then(|m| m.get(key)) else {
        return fallback;
    };
    match val {
        Value::Bool(b) => *b,
        Value::String(s) => {
            let trimmed = s.trim();
            trimmed.eq_ignore_ascii_case("true") || trimmed == "1"
        }
        Value::Number(n) => n.as_i64() == Some(1),
        _ => fallback,
    }
}

pub fn arg_string_list(args: Option<&Map<String, Value>>, key: &str) -> Vec<String> {
    let Some(val) = args.and_then(|m| m.get(key)) else {
        return Vec::new();
    };
    match val {
        Value::Array(items) => items
            .iter()
            .filter_map(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect(),
        Value::String(s) => s
            .split([',', '\n', ';'])
            .map(str::trim)
            .filter(|item| !item.is_empty())
            .map(str::to_owned)
            .collect(),
        _ => Vec::new(),
    }
}

fn merge_maps(baseline: &Map<String, Value>, patch: &Map<String, Value>) -> Map<String, Value> {
    let mut merged = baseline.clone();
    for (k, v) in patch {
        merged.insert(k.clone(), v.clone());
    }
    merged
}

async fn write_atomic(path: &Path, content: &str) -> anyhow::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("Settings path '{}' has no parent directory.", path.display()))?;
    tokio::fs::create_dir_all(parent).await?;
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("preferences.json");
    let mut rand_bytes = [0u8; 8];
    crate::crypto::fill_random(&mut rand_bytes)?;
    let tmp = parent.join(format!(".{file_name}.{}.tmp", crate::crypto::hex_lower(&rand_bytes)));
    tokio::fs::write(&tmp, content.as_bytes()).await?;
    if let Err(err) = tokio::fs::rename(&tmp, path).await {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(err.into());
    }
    Ok(())
}
