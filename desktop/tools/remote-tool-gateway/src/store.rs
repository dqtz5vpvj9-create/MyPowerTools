//! Persistence and in-memory state stores:
//! - [`SecretStore`] (`InMemorySecretStore`, `LocalFileSecretStore`)
//! - [`GrantStore`] (`grants.json`, references secrets via `secret://<module>/grant-<id>`)
//! - [`InvocationRecord`] & [`InvocationStore`] (in-memory, bounded, per-record mutex, one-shot terminal)
//! - [`AuditStore`] (`audit.jsonl`, bounded, redacted, serialized atomic rewrites)

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

use crate::crypto::{base64url_encode, fill_random, fixed_time_eq_32, hex_lower, sha256, utc_now_rfc3339};
use crate::dispatcher::BoxFuture;
use crate::redaction::{bound_text, redact_text};
use crate::wire::{
    ControlInvocation, ControlInvocationResult, MAX_AUDIT_ENTRIES, MAX_COMMAND_ID_LENGTH,
    MAX_COMMANDS_PER_GRANT, MAX_DEVICE_NAME_LENGTH, MAX_GRANTS, MAX_INVOCATION_ID_LENGTH,
    MAX_INVOCATION_RECORDS, MAX_MESSAGE_LENGTH, MAX_TEXT_LENGTH, is_safe_id, states,
};

// ---- SecretStore -------------------------------------------------------------------------------

pub fn secret_uri(module_id: &str, name: &str) -> String {
    format!("secret://{module_id}/{name}")
}

/// Platform secret store abstraction. Only `secret://` references ever appear in `grants.json`.
pub trait SecretStore: Send + Sync + 'static {
    fn save(
        &self,
        module_id: String,
        name: String,
        value: String,
    ) -> BoxFuture<'static, anyhow::Result<()>>;

    fn read(
        &self,
        module_id: String,
        name: String,
    ) -> BoxFuture<'static, anyhow::Result<Option<String>>>;

    fn delete(&self, module_id: String, name: String) -> BoxFuture<'static, anyhow::Result<()>>;
}

/// In-memory secret store for deterministic tests.
#[derive(Debug, Default)]
pub struct InMemorySecretStore {
    values: Mutex<HashMap<String, String>>,
}

impl InMemorySecretStore {
    pub fn new() -> Self {
        Self::default()
    }
}

impl SecretStore for InMemorySecretStore {
    fn save(
        &self,
        module_id: String,
        name: String,
        value: String,
    ) -> BoxFuture<'static, anyhow::Result<()>> {
        let mut map = self.values.lock().unwrap_or_else(|e| e.into_inner());
        map.insert(secret_uri(&module_id, &name), value);
        Box::pin(async { Ok(()) })
    }

    fn read(
        &self,
        module_id: String,
        name: String,
    ) -> BoxFuture<'static, anyhow::Result<Option<String>>> {
        let val = self
            .values
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&secret_uri(&module_id, &name))
            .cloned();
        Box::pin(async move { Ok(val) })
    }

    fn delete(&self, module_id: String, name: String) -> BoxFuture<'static, anyhow::Result<()>> {
        self.values
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&secret_uri(&module_id, &name));
        Box::pin(async { Ok(()) })
    }
}

/// Fail-closed secret store used whenever no platform OS credential vault has been wired.
/// Refuses every save, read, and delete so bearer tokens never fall back to plaintext files.
#[derive(Debug, Default)]
pub struct UnavailableSecretStore;

impl SecretStore for UnavailableSecretStore {
    fn save(
        &self,
        _module_id: String,
        _name: String,
        _value: String,
    ) -> BoxFuture<'static, anyhow::Result<()>> {
        Box::pin(async {
            anyhow::bail!("平台安全凭据库不可用，已拒绝保存设备授权凭据。");
        })
    }

    fn read(
        &self,
        _module_id: String,
        _name: String,
    ) -> BoxFuture<'static, anyhow::Result<Option<String>>> {
        Box::pin(async {
            anyhow::bail!("平台安全凭据库不可用，已拒绝读取设备授权凭据。");
        })
    }

    fn delete(&self, _module_id: String, _name: String) -> BoxFuture<'static, anyhow::Result<()>> {
        Box::pin(async {
            anyhow::bail!("平台安全凭据库不可用，已拒绝删除设备授权凭据。");
        })
    }
}

/// Data-root-scoped plaintext file secret store retained only for explicit opt-in tooling.
/// It is NOT a platform OS credential vault and is never used as the default store; production
/// hosts must wire `mpt_transfer_cloud::OsSecretStore` (or another OS vault) via
/// `set_secret_store`, and tests should use [`InMemorySecretStore`].
#[derive(Debug)]
pub struct LocalFileSecretStore {
    secrets_dir: PathBuf,
}

impl LocalFileSecretStore {
    pub fn new(data_root: &Path) -> Self {
        Self {
            secrets_dir: data_root.join("secrets"),
        }
    }

    fn entry_path(&self, module_id: &str, name: &str) -> anyhow::Result<PathBuf> {
        if !is_safe_id(module_id, 80) || !is_safe_id(name, 120) {
            anyhow::bail!("无效的凭据标识符。");
        }
        Ok(self.secrets_dir.join(format!("{module_id}__{name}.secret")))
    }
}

impl SecretStore for LocalFileSecretStore {
    fn save(
        &self,
        module_id: String,
        name: String,
        value: String,
    ) -> BoxFuture<'static, anyhow::Result<()>> {
        let dir = self.secrets_dir.clone();
        let path = self.entry_path(&module_id, &name);
        Box::pin(async move {
            let path = path?;
            tokio::fs::create_dir_all(&dir).await?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = tokio::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
                    .await;
            }
            let tmp = path.with_extension("secret.tmp");
            tokio::fs::write(&tmp, value.as_bytes()).await?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = tokio::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))
                    .await;
            }
            tokio::fs::rename(&tmp, &path).await?;
            Ok(())
        })
    }

    fn read(
        &self,
        module_id: String,
        name: String,
    ) -> BoxFuture<'static, anyhow::Result<Option<String>>> {
        let path = self.entry_path(&module_id, &name);
        Box::pin(async move {
            let path = path?;
            match tokio::fs::read_to_string(&path).await {
                Ok(text) => Ok(Some(text)),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(err) => Err(err.into()),
            }
        })
    }

    fn delete(&self, module_id: String, name: String) -> BoxFuture<'static, anyhow::Result<()>> {
        let path = self.entry_path(&module_id, &name);
        Box::pin(async move {
            let path = path?;
            match tokio::fs::remove_file(&path).await {
                Ok(()) => Ok(()),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(err) => Err(err.into()),
            }
        })
    }
}

// ---- GrantStore --------------------------------------------------------------------------------

/// Metadata for one authorized phone. Never contains the bearer token itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatewayGrant {
    pub grant_id: String,
    pub device_name: String,
    pub allow_elevated: bool,
    pub command_ids: Vec<String>,
    pub secret_uri: String,
    pub created_at: String,
    pub last_used_at: String,
}

impl GatewayGrant {
    pub fn allows(&self, command_id: &str) -> bool {
        self.command_ids.iter().any(|id| id == command_id)
    }
}

const TOUCH_INTERVAL: Duration = Duration::from_secs(30);

struct GrantState {
    grants: Vec<GatewayGrant>,
    last_touch: HashMap<String, Instant>,
}

pub struct GrantStore {
    path: PathBuf,
    secrets: Arc<dyn SecretStore>,
    module_id: String,
    state: Mutex<GrantState>,
    write_lock: tokio::sync::Mutex<()>,
}

impl GrantStore {
    pub fn new(data_dir: &Path, secrets: Arc<dyn SecretStore>, module_id: &str) -> Self {
        Self {
            path: data_dir.join("grants.json"),
            secrets,
            module_id: module_id.to_owned(),
            state: Mutex::new(GrantState {
                grants: Vec::new(),
                last_touch: HashMap::new(),
            }),
            write_lock: tokio::sync::Mutex::new(()),
        }
    }

    pub fn grants(&self) -> Vec<GatewayGrant> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .grants
            .clone()
    }

    pub fn find(&self, grant_id: &str) -> Option<GatewayGrant> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .grants
            .iter()
            .find(|g| g.grant_id == grant_id)
            .cloned()
    }

    /// Loads `grants.json`. A corrupt file fails closed with its path and is never overwritten.
    pub async fn load(&self) -> anyhow::Result<()> {
        if let Some(parent) = self.path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let raw = match tokio::fs::read_to_string(&self.path).await {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err.into()),
        };

        let root: Value = serde_json::from_str(&raw).map_err(|err| {
            anyhow::anyhow!(
                "电脑工具授权文件已损坏，未做任何修改：{}。请修复或重命名该文件后重新加载工具。({err})",
                self.path.display()
            )
        })?;
        let obj = root.as_object().ok_or_else(|| {
            anyhow::anyhow!(
                "电脑工具授权文件已损坏，未做任何修改：{}。授权文件的根节点必须是对象。",
                self.path.display()
            )
        })?;
        let array = match obj.get("grants") {
            Some(Value::Array(items)) => items.as_slice(),
            Some(_) => {
                anyhow::bail!(
                    "电脑工具授权文件已损坏，未做任何修改：{}。grants 字段必须是数组。",
                    self.path.display()
                );
            }
            None => &[],
        };

        let mut loaded = Vec::new();
        let mut seen_ids = HashSet::new();
        for node in array {
            let Some(item) = node.as_object() else {
                continue;
            };
            let grant_id = read_str(item, "grantId");
            if !is_safe_id(&grant_id, 64) || !seen_ids.insert(grant_id.clone()) {
                continue;
            }
            let command_ids = match item.get("commandIds") {
                Some(Value::Array(arr)) => normalize_commands(
                    arr.iter().filter_map(|v| v.as_str()),
                ),
                _ => Vec::new(),
            };
            loaded.push(GatewayGrant {
                grant_id,
                device_name: bound_text(&read_str(item, "deviceName"), MAX_DEVICE_NAME_LENGTH),
                allow_elevated: read_bool(item, "allowElevated"),
                command_ids,
                secret_uri: read_str(item, "secretUri"),
                created_at: read_str(item, "createdAt"),
                last_used_at: read_str(item, "lastUsedAt"),
            });
        }

        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.grants = loaded;
        Ok(())
    }

    /// Creates a grant with a fresh 256-bit OS CSPRNG token stored only in the secret store.
    pub async fn create(
        &self,
        device_name: &str,
        command_ids: &[String],
        allow_elevated: bool,
    ) -> anyhow::Result<(GatewayGrant, String)> {
        let name = bound_text(device_name, MAX_DEVICE_NAME_LENGTH);
        if name.is_empty() {
            anyhow::bail!("请填写手机名称。");
        }

        let _guard = self.write_lock.lock().await;
        if self.grants().len() >= MAX_GRANTS {
            anyhow::bail!("最多只能创建 {MAX_GRANTS} 个设备授权。");
        }

        let mut id_bytes = [0u8; 8];
        fill_random(&mut id_bytes)?;
        let mut token_bytes = [0u8; 32];
        fill_random(&mut token_bytes)?;

        let grant_id = format!("g-{}", hex_lower(&id_bytes));
        let token = base64url_encode(&token_bytes);
        let secret_name = format!("grant-{grant_id}");
        let uri = secret_uri(&self.module_id, &secret_name);

        self.secrets
            .save(self.module_id.clone(), secret_name.clone(), token.clone())
            .await?;

        let grant = GatewayGrant {
            grant_id: grant_id.clone(),
            device_name: name,
            allow_elevated,
            command_ids: normalize_commands(command_ids.iter().map(String::as_str)),
            secret_uri: uri,
            created_at: utc_now_rfc3339(),
            last_used_at: String::new(),
        };

        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.grants.push(grant.clone());
        }

        if let Err(err) = self.write_file().await {
            // Roll back so a failed write never leaves an orphaned grant or secret.
            {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                state.grants.retain(|g| g.grant_id != grant_id);
            }
            let _ = self
                .secrets
                .delete(self.module_id.clone(), secret_name)
                .await;
            return Err(err);
        }

        Ok((grant, token))
    }

    /// Synchronously publishes a grant update (no I/O). Callers invoke this inside the admission
    /// lock so concurrent submissions and confirmation claims never observe stale permissions.
    pub fn publish_update(
        &self,
        grant_id: &str,
        device_name: &str,
        command_ids: &[String],
        allow_elevated: bool,
    ) -> anyhow::Result<GatewayGrant> {
        let name = bound_text(device_name, MAX_DEVICE_NAME_LENGTH);
        if name.is_empty() {
            anyhow::bail!("请填写手机名称。");
        }
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(existing) = state.grants.iter_mut().find(|g| g.grant_id == grant_id) else {
            anyhow::bail!("未找到该设备授权。");
        };
        existing.device_name = name;
        existing.allow_elevated = allow_elevated;
        existing.command_ids = normalize_commands(command_ids.iter().map(String::as_str));
        Ok(existing.clone())
    }

    /// Revocation step 1 (synchronous, immediate): removes the grant from the live set.
    pub fn mark_revoked(&self, grant_id: &str) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.grants.retain(|g| g.grant_id != grant_id);
        state.last_touch.remove(grant_id);
    }

    /// Revocation step 2: deletes the secret first so a stale file cannot re-enable it, then
    /// writes `grants.json` without the grant.
    pub async fn complete_revocation(&self, grant_id: &str) -> anyhow::Result<()> {
        let _guard = self.write_lock.lock().await;
        self.secrets
            .delete(self.module_id.clone(), format!("grant-{grant_id}"))
            .await?;
        self.mark_revoked(grant_id);
        self.write_file().await
    }

    pub async fn read_token(&self, grant_id: &str) -> anyhow::Result<Option<String>> {
        if self.find(grant_id).is_none() {
            return Ok(None);
        }
        self.secrets
            .read(self.module_id.clone(), format!("grant-{grant_id}"))
            .await
    }

    /// Locates the grant matching a bearer token using SHA-256 + constant-time comparison.
    pub async fn find_by_token(&self, token: &str) -> Option<GatewayGrant> {
        if token.is_empty() {
            return None;
        }
        let presented = sha256(token.as_bytes());
        for grant in self.grants() {
            let Ok(Some(stored)) = self
                .secrets
                .read(self.module_id.clone(), format!("grant-{}", grant.grant_id))
                .await
            else {
                continue;
            };
            if stored.is_empty() {
                continue;
            }
            let candidate = sha256(stored.as_bytes());
            if fixed_time_eq_32(&presented, &candidate) {
                return Some(grant);
            }
        }
        None
    }

    /// Best-effort throttled update of `lastUsedAt`; never fails an authorized request.
    pub async fn touch(&self, grant_id: &str) {
        let should_write = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !state.grants.iter().any(|g| g.grant_id == grant_id) {
                return;
            }
            let now = Instant::now();
            if let Some(prev) = state.last_touch.get(grant_id)
                && now.duration_since(*prev) < TOUCH_INTERVAL
            {
                false
            } else {
                state.last_touch.insert(grant_id.to_owned(), now);
                true
            }
        };
        if !should_write {
            return;
        }

        let _guard = self.write_lock.lock().await;
        let updated = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = state.grants.iter_mut().find(|g| g.grant_id == grant_id) {
                existing.last_used_at = utc_now_rfc3339();
                true
            } else {
                false
            }
        };
        if updated {
            let _ = self.write_file().await;
        }
    }

    pub async fn save(&self) -> anyhow::Result<()> {
        let _guard = self.write_lock.lock().await;
        self.write_file().await
    }

    async fn write_file(&self) -> anyhow::Result<()> {
        if let Some(parent) = self.path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let grants = self.grants();
        let arr: Vec<Value> = grants
            .iter()
            .map(|g| {
                json!({
                    "grantId": g.grant_id,
                    "deviceName": g.device_name,
                    "allowElevated": g.allow_elevated,
                    "commandIds": g.command_ids,
                    "secretUri": g.secret_uri,
                    "createdAt": g.created_at,
                    "lastUsedAt": g.last_used_at,
                })
            })
            .collect();
        let doc = json!({
            "version": 1,
            "grants": arr,
        });
        let tmp = self.path.with_extension("json.tmp");
        tokio::fs::write(&tmp, doc.to_string().as_bytes()).await?;
        if let Err(err) = tokio::fs::rename(&tmp, &self.path).await {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(err.into());
        }
        Ok(())
    }
}

pub fn normalize_commands<'a>(items: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for raw in items {
        let id = bound_text(raw, MAX_COMMAND_ID_LENGTH);
        if id.is_empty() || !is_safe_id(&id, MAX_COMMAND_ID_LENGTH) {
            continue;
        }
        if seen.insert(id.clone()) {
            out.push(id);
            if out.len() >= MAX_COMMANDS_PER_GRANT {
                break;
            }
        }
    }
    out
}

// ---- InvocationRecord & InvocationStore --------------------------------------------------------

#[derive(Debug, Clone)]
pub struct StateSnapshot {
    pub state: String,
    pub terminal: bool,
    pub claimed: bool,
    pub cancel_requested: bool,
}

struct InvocationMutable {
    state: String,
    message: String,
    terminal: bool,
    claimed_by_desktop: bool,
    execution_started: bool,
    cancel_requested: bool,
    cancel_token: Option<CancellationToken>,
    updated_at: String,
    result: ControlInvocationResult,
}

/// One in-memory remote invocation. Every state transition holds this record's mutex (never held
/// across an `.await`). Terminal states are strictly one-shot: the first terminal write wins.
pub struct InvocationRecord {
    pub invocation_id: String,
    pub grant_id: String,
    pub device_name: String,
    pub command_id: String,
    pub command_title: String,
    pub args: Map<String, Value>,
    pub args_summary: String,
    pub requires_elevation: bool,
    pub confirmation_kind: String,
    pub confirmation_reason: String,
    pub created_at: String,
    inner: Mutex<InvocationMutable>,
}

impl InvocationRecord {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        invocation_id: String,
        grant_id: String,
        device_name: String,
        command_id: String,
        command_title: String,
        args: Map<String, Value>,
        args_summary: String,
        requires_elevation: bool,
        confirmation_kind: String,
        confirmation_reason: String,
    ) -> Self {
        let now = utc_now_rfc3339();
        let initial_result = ControlInvocationResult {
            invocation_id: invocation_id.clone(),
            state: states::ACCEPTED.to_owned(),
            summary: "已接收。".to_owned(),
            log_cursor: String::new(),
            error_code: String::new(),
            error_message: String::new(),
            retryable: false,
            error_details: None,
        };
        Self {
            invocation_id,
            grant_id,
            device_name,
            command_id,
            command_title,
            args,
            args_summary,
            requires_elevation,
            confirmation_kind,
            confirmation_reason,
            created_at: now.clone(),
            inner: Mutex::new(InvocationMutable {
                state: states::ACCEPTED.to_owned(),
                message: "已接收。".to_owned(),
                terminal: false,
                claimed_by_desktop: false,
                execution_started: false,
                cancel_requested: false,
                cancel_token: None,
                updated_at: now,
                result: initial_result,
            }),
        }
    }

    pub fn to_wire(&self) -> ControlInvocation {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        ControlInvocation {
            invocation_id: self.invocation_id.clone(),
            command_id: self.command_id.clone(),
            state: guard.state.clone(),
            message: guard.message.clone(),
            terminal: guard.terminal,
            result: guard.result.clone(),
        }
    }

    pub fn snapshot(&self) -> StateSnapshot {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        StateSnapshot {
            state: guard.state.clone(),
            terminal: guard.terminal,
            claimed: guard.claimed_by_desktop,
            cancel_requested: guard.cancel_requested,
        }
    }

    pub fn updated_at(&self) -> String {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .updated_at
            .clone()
    }

    pub fn set_execution_token(&self, token: Option<CancellationToken>) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.execution_started = token.is_some();
        guard.cancel_token = token;
    }

    pub fn execution_token(&self) -> Option<CancellationToken> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cancel_token
            .clone()
    }

    pub fn clear_execution_token(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.cancel_token = None;
    }

    /// Applies a state transition. Returns `false` if already terminal (first terminal state wins).
    pub fn apply(
        &self,
        state: &str,
        message: &str,
        terminal: bool,
        result: Option<ControlInvocationResult>,
    ) -> bool {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.terminal {
            return false;
        }
        let bounded_state = bound_text(state, MAX_TEXT_LENGTH);
        let bounded_message = bound_text(message, MAX_MESSAGE_LENGTH);
        guard.state = bounded_state.clone();
        guard.message = bounded_message.clone();
        guard.terminal = terminal;
        guard.updated_at = utc_now_rfc3339();
        guard.result = match result {
            Some(res) => res,
            None => ControlInvocationResult {
                invocation_id: self.invocation_id.clone(),
                state: bounded_state,
                summary: bounded_message,
                log_cursor: guard.result.log_cursor.clone(),
                error_code: guard.result.error_code.clone(),
                error_message: guard.result.error_message.clone(),
                retryable: guard.result.retryable,
                error_details: guard.result.error_details.clone(),
            },
        };
        true
    }

    /// Atomic single-winner claim for an unclaimed `awaiting-confirmation` invocation.
    pub fn try_claim(&self) -> bool {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.terminal || guard.claimed_by_desktop {
            return false;
        }
        if guard.state != states::AWAITING_CONFIRMATION {
            return false;
        }
        guard.claimed_by_desktop = true;
        guard.state = states::CLAIMED.to_owned();
        guard.message = "电脑端已受理，正在本机执行。".to_owned();
        guard.updated_at = utc_now_rfc3339();
        guard.result = ControlInvocationResult {
            invocation_id: self.invocation_id.clone(),
            state: states::CLAIMED.to_owned(),
            summary: guard.message.clone(),
            log_cursor: String::new(),
            error_code: String::new(),
            error_message: String::new(),
            retryable: false,
            error_details: None,
        };
        true
    }

    /// Cancels a pending confirmation that no desktop surface has claimed yet.
    pub fn try_cancel_pending(&self) -> bool {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.terminal || guard.claimed_by_desktop {
            return false;
        }
        if guard.state != states::AWAITING_CONFIRMATION {
            return false;
        }
        guard.state = states::CANCELLED.to_owned();
        guard.message = "已取消等待电脑确认的调用。".to_owned();
        guard.terminal = true;
        guard.updated_at = utc_now_rfc3339();
        guard.result = ControlInvocationResult {
            invocation_id: self.invocation_id.clone(),
            state: states::CANCELLED.to_owned(),
            summary: guard.message.clone(),
            log_cursor: String::new(),
            error_code: "cancelled".to_owned(),
            error_message: "手机取消了尚未确认的调用。".to_owned(),
            retryable: true,
            error_details: None,
        };
        true
    }

    /// Rejects a pending confirmation that no desktop surface has claimed yet.
    pub fn try_reject_pending(&self, message: &str) -> bool {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.terminal || guard.claimed_by_desktop {
            return false;
        }
        if guard.state != states::AWAITING_CONFIRMATION {
            return false;
        }
        let msg = bound_text(message, MAX_MESSAGE_LENGTH);
        guard.state = states::REJECTED.to_owned();
        guard.message = msg.clone();
        guard.terminal = true;
        guard.updated_at = utc_now_rfc3339();
        guard.result = ControlInvocationResult {
            invocation_id: self.invocation_id.clone(),
            state: states::REJECTED.to_owned(),
            summary: msg.clone(),
            log_cursor: String::new(),
            error_code: "rejected".to_owned(),
            error_message: msg,
            retryable: false,
            error_details: None,
        };
        true
    }

    /// Records that the runtime accepted a cancellation request (non-terminal!).
    pub fn mark_cancel_accepted(&self, message: &str) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.terminal {
            return;
        }
        let msg = bound_text(message, MAX_MESSAGE_LENGTH);
        guard.cancel_requested = true;
        guard.state = states::CANCELLING.to_owned();
        guard.message = msg.clone();
        guard.updated_at = utc_now_rfc3339();
        guard.result = ControlInvocationResult {
            invocation_id: self.invocation_id.clone(),
            state: states::CANCELLING.to_owned(),
            summary: msg,
            log_cursor: guard.result.log_cursor.clone(),
            error_code: guard.result.error_code.clone(),
            error_message: guard.result.error_message.clone(),
            retryable: guard.result.retryable,
            error_details: guard.result.error_details.clone(),
        };
    }

    /// Ends an invocation with an explicit failure (e.g., grant revoked before claim).
    pub fn fail_closed(&self, message: &str, error_code: &str, retryable: bool) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.terminal {
            return;
        }
        let msg = bound_text(message, MAX_MESSAGE_LENGTH);
        guard.state = states::FAILED.to_owned();
        guard.message = msg.clone();
        guard.terminal = true;
        guard.updated_at = utc_now_rfc3339();
        guard.result = ControlInvocationResult {
            invocation_id: self.invocation_id.clone(),
            state: states::FAILED.to_owned(),
            summary: String::new(),
            log_cursor: String::new(),
            error_code: error_code.to_owned(),
            error_message: msg,
            retryable,
            error_details: None,
        };
    }
}

struct InvocationStoreInner {
    by_id: HashMap<String, Arc<InvocationRecord>>,
    order: Vec<Arc<InvocationRecord>>,
}

pub struct InvocationStore {
    inner: Mutex<InvocationStoreInner>,
}

impl Default for InvocationStore {
    fn default() -> Self {
        Self::new()
    }
}

impl InvocationStore {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(InvocationStoreInner {
                by_id: HashMap::new(),
                order: Vec::new(),
            }),
        }
    }

    /// Returns `false` if `invocation_id` is already present (duplicate IDs never run twice).
    pub fn try_add(&self, record: Arc<InvocationRecord>) -> bool {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.by_id.contains_key(&record.invocation_id) {
            return false;
        }
        guard.by_id.insert(record.invocation_id.clone(), Arc::clone(&record));
        guard.order.push(record);
        evict(&mut guard);
        true
    }

    pub fn find(&self, invocation_id: &str) -> Option<Arc<InvocationRecord>> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .by_id
            .get(invocation_id)
            .cloned()
    }

    pub fn recent(&self, max: usize) -> Vec<Arc<InvocationRecord>> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .order
            .iter()
            .rev()
            .take(max)
            .cloned()
            .collect()
    }

    /// Returns non-terminal `awaiting-confirmation` and `claimed` records for the desktop view.
    pub fn pending_confirmations(&self) -> Vec<Arc<InvocationRecord>> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .order
            .iter()
            .filter(|rec| {
                let snap = rec.snapshot();
                !snap.terminal
                    && (snap.state == states::AWAITING_CONFIRMATION
                        || snap.state == states::CLAIMED)
            })
            .cloned()
            .collect()
    }

    pub fn active_for_grant(&self, grant_id: &str) -> Vec<Arc<InvocationRecord>> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .order
            .iter()
            .filter(|rec| rec.grant_id == grant_id && !rec.snapshot().terminal)
            .cloned()
            .collect()
    }

    pub fn all_active(&self) -> Vec<Arc<InvocationRecord>> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .order
            .iter()
            .filter(|rec| !rec.snapshot().terminal)
            .cloned()
            .collect()
    }
}

fn evict(store: &mut InvocationStoreInner) {
    while store.order.len() > MAX_INVOCATION_RECORDS {
        let Some(index) = store.order.iter().position(|r| r.snapshot().terminal) else {
            return;
        };
        let removed = store.order.remove(index);
        store.by_id.remove(&removed.invocation_id);
    }
}

// ---- AuditStore --------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatewayAuditEntry {
    pub time: String,
    pub kind: String,
    pub grant_id: String,
    pub device_name: String,
    pub command_id: String,
    pub invocation_id: String,
    pub state: String,
    pub message: String,
}

struct AuditInner {
    entries: Vec<GatewayAuditEntry>,
    dirty_seq: u64,
    written_seq: u64,
    writer_scheduled: bool,
}

/// Bounded append-only audit trail (`audit.jsonl`) with serialized atomic rewrites and redaction.
pub struct AuditStore {
    path: PathBuf,
    inner: Arc<Mutex<AuditInner>>,
    write_lock: Arc<tokio::sync::Mutex<()>>,
}

impl AuditStore {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            path: data_dir.join("audit.jsonl"),
            inner: Arc::new(Mutex::new(AuditInner {
                entries: Vec::new(),
                dirty_seq: 0,
                written_seq: 0,
                writer_scheduled: false,
            })),
            write_lock: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    pub fn recent(&self, max: usize) -> Vec<GatewayAuditEntry> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.entries.iter().rev().take(max).cloned().collect()
    }

    /// Loads `audit.jsonl`, skipping damaged lines without rewriting the file.
    pub async fn load(&self) -> anyhow::Result<()> {
        let raw = match tokio::fs::read_to_string(&self.path).await {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err.into()),
        };

        let mut loaded = Vec::new();
        for line in raw.lines() {
            if line.trim().is_empty() {
                continue;
            }
            let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            loaded.push(GatewayAuditEntry {
                time: read_str(&obj, "time"),
                kind: read_str(&obj, "kind"),
                grant_id: read_str(&obj, "grantId"),
                device_name: read_str(&obj, "deviceName"),
                command_id: read_str(&obj, "commandId"),
                invocation_id: read_str(&obj, "invocationId"),
                state: read_str(&obj, "state"),
                message: read_str(&obj, "message"),
            });
        }

        if loaded.len() > MAX_AUDIT_ENTRIES {
            let drain = loaded.len() - MAX_AUDIT_ENTRIES;
            loaded.drain(0..drain);
        }
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.entries = loaded;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record(
        &self,
        kind: &str,
        grant_id: &str,
        device_name: &str,
        command_id: &str,
        invocation_id: &str,
        state: &str,
        message: &str,
    ) {
        let entry = GatewayAuditEntry {
            time: utc_now_rfc3339(),
            kind: bound_text(kind, 40),
            grant_id: bound_text(grant_id, 64),
            device_name: bound_text(device_name, MAX_DEVICE_NAME_LENGTH),
            command_id: bound_text(command_id, MAX_COMMAND_ID_LENGTH),
            invocation_id: bound_text(invocation_id, MAX_INVOCATION_ID_LENGTH),
            state: bound_text(state, 64),
            message: bound_text(&redact_text(message), MAX_MESSAGE_LENGTH),
        };

        let should_spawn = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.entries.push(entry);
            if inner.entries.len() > MAX_AUDIT_ENTRIES {
                let overflow = inner.entries.len() - MAX_AUDIT_ENTRIES;
                inner.entries.drain(0..overflow);
            }
            inner.dirty_seq += 1;
            if !inner.writer_scheduled {
                inner.writer_scheduled = true;
                true
            } else {
                false
            }
        };

        if should_spawn {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let path = self.path.clone();
                let inner = Arc::clone(&self.inner);
                let write_lock = Arc::clone(&self.write_lock);
                handle.spawn(async move {
                    drain_audit_writes(&path, &inner, &write_lock).await;
                });
            } else {
                let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                inner.writer_scheduled = false;
            }
        }
    }

    /// Waits for all queued audit records to be flushed atomically to disk.
    pub async fn flush(&self) {
        drain_audit_writes(&self.path, &self.inner, &self.write_lock).await;
    }
}

async fn drain_audit_writes(
    path: &Path,
    inner: &Mutex<AuditInner>,
    write_lock: &tokio::sync::Mutex<()>,
) {
    let _guard = write_lock.lock().await;
    loop {
        let (seq, snapshot) = {
            let mut state = inner.lock().unwrap_or_else(|e| e.into_inner());
            if state.written_seq >= state.dirty_seq {
                state.writer_scheduled = false;
                return;
            }
            (state.dirty_seq, state.entries.clone())
        };

        if let Some(parent) = path.parent() {
            let _ = tokio::fs::create_dir_all(parent).await;
        }
        let mut content = String::new();
        for entry in &snapshot {
            let line = json!({
                "time": entry.time,
                "kind": entry.kind,
                "grantId": entry.grant_id,
                "deviceName": entry.device_name,
                "commandId": entry.command_id,
                "invocationId": entry.invocation_id,
                "state": entry.state,
                "message": entry.message,
            });
            content.push_str(&line.to_string());
            content.push('\n');
        }
        let tmp = path.with_extension("jsonl.tmp");
        if tokio::fs::write(&tmp, content.as_bytes()).await.is_ok() {
            let _ = tokio::fs::rename(&tmp, path).await;
        }

        let mut state = inner.lock().unwrap_or_else(|e| e.into_inner());
        state.written_seq = seq;
        if state.written_seq >= state.dirty_seq {
            state.writer_scheduled = false;
            return;
        }
    }
}

fn read_str(obj: &Map<String, Value>, key: &str) -> String {
    match obj.get(key) {
        Some(Value::String(s)) => s.clone(),
        _ => String::new(),
    }
}

fn read_bool(obj: &Map<String, Value>, key: &str) -> bool {
    match obj.get(key) {
        Some(Value::Bool(b)) => *b,
        _ => false,
    }
}
