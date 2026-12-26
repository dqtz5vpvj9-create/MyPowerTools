//! Durable local state stores with atomic writes and strict corruption preservation.
//!
//! Damaged state files (`preferences.json`, `history.json`, `publish-pending.json`,
//! `relay-account.json`, `cloud-accounts.json`, `assistant/assistant.json`) are never
//! overwritten or silently reset — errors always report the offending path.

use std::io::{ErrorKind, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, LazyLock, Mutex as StdMutex, Weak};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use chrono::Utc;
use serde_json::{Map, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Mutex;

use crate::models::{
    AssistantCleanupResult, AssistantIdentity, AssistantItem, AssistantItemKind,
    AssistantItemState, AssistantPreferences, AssistantState, AssistantStoredFile,
    CloudAccountState, CloudPayloadMapping, OwnDevice, PROVENANCE_LOCAL_DEVICE,
    PROVENANCE_LOCAL_SHARED, PublishEntry, RelayAccount,
};
use crate::redact::{new_id_hex_32, new_item_id, write_file_atomic};
use crate::validation::{
    MAX_PAYLOAD_BYTES, is_image_name, partial_path, sweep_partials_recursive, validate_device_id,
    validate_file_name, validate_item_id, validate_message_text,
};

pub const TRANSFER_MAX_RECORDS: usize = 50;
pub const PUBLISH_MAX_ENTRIES: usize = 100;

/// Transfer history, sequence cursor, and in-flight active record (`history.json`).
pub struct TransferStore {
    path: PathBuf,
    write_gate: Mutex<()>,
    sequence: AtomicI64,
}

pub struct TransferSnapshot {
    pub sequence: i64,
    pub records: Vec<Value>,
    pub active: Option<Value>,
}

impl TransferStore {
    pub fn new(dir: &Path) -> Self {
        Self {
            path: dir.join("history.json"),
            write_gate: Mutex::new(()),
            sequence: AtomicI64::new(0),
        }
    }

    pub fn sequence(&self) -> i64 {
        self.sequence.load(Ordering::SeqCst)
    }

    pub fn set_sequence(&self, seq: i64) {
        self.sequence.store(seq, Ordering::SeqCst);
    }

    pub fn next_sequence(&self) -> i64 {
        self.sequence.fetch_add(1, Ordering::SeqCst) + 1
    }

    pub async fn load(&self) -> Result<TransferSnapshot> {
        if !self.path.exists() {
            return Ok(TransferSnapshot {
                sequence: 0,
                records: Vec::new(),
                active: None,
            });
        }
        let raw = tokio::fs::read_to_string(&self.path).await?;
        let doc: Value = serde_json::from_str(&raw).map_err(|_| {
            anyhow::anyhow!(
                "传输历史文件已损坏，未做任何修改：{}。请修复或重命名该文件后重新加载工具。",
                self.path.display()
            )
        })?;
        let Some(obj) = doc.as_object() else {
            bail!(
                "传输历史文件已损坏，未做任何修改：{}。请修复或重命名该文件后重新加载工具。",
                self.path.display()
            );
        };
        let mut records = Vec::new();
        if let Some(rec_val) = obj.get("records") {
            if !rec_val.is_null() {
                let Some(arr) = rec_val.as_array() else {
                    bail!(
                        "传输历史文件格式无效：{}。请修复或重命名该文件后重新加载工具。",
                        self.path.display()
                    );
                };
                for node in arr {
                    let Some(rec) = node.as_object() else {
                        bail!(
                            "传输历史文件中存在无法识别的记录：{}。请修复或重命名该文件后重新加载工具。",
                            self.path.display()
                        );
                    };
                    if !rec.contains_key("name") || !rec.contains_key("state") {
                        bail!(
                            "传输历史文件中存在无法识别的记录：{}。请修复或重命名该文件后重新加载工具。",
                            self.path.display()
                        );
                    }
                    records.push(node.clone());
                }
            }
        }
        if records.len() > TRANSFER_MAX_RECORDS {
            let drop_n = records.len() - TRANSFER_MAX_RECORDS;
            records.drain(0..drop_n);
        }
        let seq = obj
            .get("sequence")
            .and_then(|v| v.as_i64())
            .unwrap_or(0)
            .max(records.len() as i64);
        self.sequence.store(seq, Ordering::SeqCst);
        let active = obj
            .get("active")
            .filter(|v| v.is_object())
            .cloned();
        Ok(TransferSnapshot {
            sequence: seq,
            records,
            active,
        })
    }

    pub async fn save(&self, records: &[Value], active: Option<&Value>) -> Result<()> {
        let _guard = self.write_gate.lock().await;
        let trimmed: Vec<Value> = if records.len() <= TRANSFER_MAX_RECORDS {
            records.to_vec()
        } else {
            records[records.len() - TRANSFER_MAX_RECORDS..].to_vec()
        };
        let payload = serde_json::json!({
            "sequence": self.sequence(),
            "active": active,
            "records": trimmed,
        });
        let bytes = serde_json::to_vec(&payload)?;
        write_file_atomic(&self.path, ".tmp", &bytes).await
    }
}

/// Retry queue for downloads that failed external publishing (`publish-pending.json`).
pub struct PublishQueue {
    path: PathBuf,
    gate: Mutex<()>,
}

impl PublishQueue {
    pub fn new(dir: &Path) -> Self {
        Self {
            path: dir.join("publish-pending.json"),
            gate: Mutex::new(()),
        }
    }

    pub async fn load(&self) -> Result<Vec<PublishEntry>> {
        let _guard = self.gate.lock().await;
        self.read_inner().await
    }

    pub async fn add(&self, path: &str, name: &str) -> Result<()> {
        let _guard = self.gate.lock().await;
        let mut entries = self.read_inner().await?;
        entries.retain(|e| e.path != path);
        entries.push(PublishEntry {
            path: path.to_string(),
            name: name.to_string(),
            time: Utc::now(),
        });
        self.write_inner(&entries).await
    }

    pub async fn remove(&self, path: &str) -> Result<()> {
        let _guard = self.gate.lock().await;
        let mut entries = self.read_inner().await?;
        entries.retain(|e| e.path != path);
        self.write_inner(&entries).await
    }

    async fn read_inner(&self) -> Result<Vec<PublishEntry>> {
        if !self.path.exists() {
            return Ok(Vec::new());
        }
        let raw = tokio::fs::read_to_string(&self.path).await?;
        let parsed: Vec<PublishEntry> = serde_json::from_str(&raw).map_err(|_| {
            anyhow::anyhow!(
                "待发布记录已损坏，未做任何修改：{}。请修复或重命名该文件后重试。",
                self.path.display()
            )
        })?;
        Ok(parsed)
    }

    async fn write_inner(&self, entries: &[PublishEntry]) -> Result<()> {
        if entries.is_empty() {
            if self.path.exists() {
                let _ = tokio::fs::remove_file(&self.path).await;
            }
            return Ok(());
        }
        let start = entries.len().saturating_sub(PUBLISH_MAX_ENTRIES);
        let bytes = serde_json::to_vec(&entries[start..])?;
        write_file_atomic(&self.path, ".tmp", &bytes).await
    }
}

/// Public metadata store for connected cloud provider accounts (`cloud-accounts.json`).
pub struct CloudAccountStore {
    path: PathBuf,
}

impl CloudAccountStore {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    pub async fn load(&self) -> Result<CloudAccountState> {
        if !self.path.exists() {
            return Ok(CloudAccountState::default());
        }
        let raw = tokio::fs::read_to_string(&self.path).await?;
        let parsed: CloudAccountState = serde_json::from_str(&raw).map_err(|_| {
            anyhow::anyhow!(
                "网盘账号记录无法读取，原记录未修改：{}。",
                self.path.display()
            )
        })?;
        Ok(parsed)
    }

    pub async fn save(&self, state: &CloudAccountState) -> Result<()> {
        let bytes = serde_json::to_vec(state)?;
        write_file_atomic(&self.path, ".new", &bytes).await
    }
}

/// Durable ownership mapping for uploaded cloud attachments (`cloud-payloads.json`).
pub struct CloudPayloadStore {
    path: PathBuf,
    gate: Mutex<()>,
}

impl CloudPayloadStore {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            gate: Mutex::new(()),
        }
    }

    pub async fn read(&self) -> Result<Vec<CloudPayloadMapping>> {
        let _guard = self.gate.lock().await;
        self.read_inner().await
    }

    pub async fn save(&self, mapping: CloudPayloadMapping) -> Result<()> {
        let _guard = self.gate.lock().await;
        let mut records = self.read_inner().await?;
        records.retain(|r| {
            r.offer.conversation_id != mapping.offer.conversation_id
                || r.offer.message.id != mapping.offer.message.id
        });
        records.push(mapping);
        let bytes = serde_json::to_vec(&records)?;
        write_file_atomic(&self.path, ".new", &bytes).await
    }

    async fn read_inner(&self) -> Result<Vec<CloudPayloadMapping>> {
        if !self.path.exists() {
            return Ok(Vec::new());
        }
        let raw = tokio::fs::read_to_string(&self.path).await?;
        let parsed: Vec<CloudPayloadMapping> = serde_json::from_str(&raw).map_err(|e| {
            anyhow::anyhow!("网盘附件记录无法读取，原记录未修改：{}（{e}）。", self.path.display())
        })?;
        Ok(parsed)
    }
}

/// Reads `relay-account.json` without overwriting corrupted content.
pub async fn read_relay_account(path: &Path) -> Result<Option<RelayAccount>> {
    if !path.exists() {
        return Ok(None);
    }
    let raw = tokio::fs::read_to_string(path).await?;
    let parsed: RelayAccount = serde_json::from_str(&raw).map_err(|_| {
        anyhow::anyhow!(
            "OpenList 专用账号记录已损坏，未做任何修改：{}。请修复或重命名该文件后重试。",
            path.display()
        )
    })?;
    Ok(Some(parsed))
}

pub async fn write_relay_account(path: &Path, account: &RelayAccount) -> Result<()> {
    let bytes = serde_json::to_vec(account)?;
    write_file_atomic(path, ".tmp", &bytes).await
}

/// Reads `preferences.json` without overwriting corrupted content.
pub async fn read_preferences(path: &Path) -> Result<Option<Map<String, Value>>> {
    if !path.exists() {
        return Ok(None);
    }
    let raw = tokio::fs::read_to_string(path).await?;
    let val: Value = serde_json::from_str(&raw).map_err(|_| {
        anyhow::anyhow!(
            "设置文件已损坏，未做任何修改：{}。请修复或重命名该文件后重新加载工具。",
            path.display()
        )
    })?;
    let Some(obj) = val.as_object() else {
        bail!(
            "设置文件的根节点必须是对象：{}。请修复或重命名该文件后重新加载工具。",
            path.display()
        );
    };
    if let Some(peers) = obj.get("peers") {
        if !peers.is_null() && !peers.is_array() {
            bail!(
                "设置文件中的设备列表格式无效：{}。请修复或重命名该文件后重新加载工具。",
                path.display()
            );
        }
    }
    Ok(Some(obj.clone()))
}

pub async fn write_preferences(path: &Path, prefs: &Map<String, Value>) -> Result<()> {
    let bytes = serde_json::to_vec(&Value::Object(prefs.clone()))?;
    write_file_atomic(path, ".tmp", &bytes).await
}

/// Reads `own-devices.json`; a damaged membership file is never trusted blindly.
pub async fn read_own_devices(path: &Path, local_device_id: &str) -> Vec<OwnDevice> {
    if !path.exists() {
        return Vec::new();
    }
    let Ok(raw) = tokio::fs::read_to_string(path).await else {
        return Vec::new();
    };
    let Ok(list) = serde_json::from_str::<Vec<OwnDevice>>(&raw) else {
        return Vec::new();
    };
    list.into_iter()
        .filter(|d| !d.device_id.is_empty() && d.device_id != local_device_id)
        .collect()
}

pub async fn write_own_devices(path: &Path, devices: &[OwnDevice]) -> Result<()> {
    let bytes = serde_json::to_vec(devices)?;
    write_file_atomic(path, ".tmp", &bytes).await
}

/// Durable assistant conversation store (`assistant/assistant.json`, `payload/`, `inbox/`).
pub struct AssistantStore {
    pub directory: PathBuf,
    pub payload_root: PathBuf,
    pub inbox_root: PathBuf,
    path: PathBuf,
    pub sync_gate: Arc<Mutex<()>>,
    state_gate: Arc<Mutex<()>>,
    bypass_cache: bool,
    swept: Arc<AtomicBool>,
    cache: StdMutex<Option<AssistantState>>,
}

impl AssistantStore {
    pub fn new(directory: PathBuf) -> Self {
        let path = directory.join("assistant.json");
        let payload_root = directory.join("payload");
        let inbox_root = directory.join("inbox");
        Self {
            directory,
            payload_root,
            inbox_root,
            path,
            sync_gate: Arc::new(Mutex::new(())),
            state_gate: Arc::new(Mutex::new(())),
            bypass_cache: false,
            swept: Arc::new(AtomicBool::new(false)),
            cache: StdMutex::new(None),
        }
    }

    /// Configures shared cross-crate mutexes guarding `assistant.json` and forces fresh disk reads
    /// inside the lock so sibling crates never overwrite each other's committed changes.
    pub fn with_shared_gates(
        mut self,
        state_gate: Arc<Mutex<()>>,
        sync_gate: Arc<Mutex<()>>,
        bypass_cache: bool,
    ) -> Self {
        self.swept = shared_swept_flag(&state_gate);
        self.state_gate = state_gate;
        self.sync_gate = sync_gate;
        self.bypass_cache = bypass_cache;
        self
    }

    pub fn invalidate_cache(&self) {
        *self.cache.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    pub async fn load(&self) -> Result<AssistantState> {
        let _guard = self.state_gate.lock().await;
        self.load_inner().await
    }

    pub async fn snapshot(&self) -> Result<AssistantState> {
        self.load().await
    }

    pub async fn configure(&self, identity: AssistantIdentity) -> Result<AssistantState> {
        identity.validate()?;
        let _guard = self.state_gate.lock().await;
        let mut state = self.load_inner().await?;
        if state.identity.as_ref() != Some(&identity) || state.active_conversation_key.is_none() {
            state.migrate_drafts();
            state.identity = Some(identity);
            state.migrate_drafts();
            self.write_inner(&state).await?;
            *self.cache.lock().unwrap_or_else(|e| e.into_inner()) = Some(state.clone());
        }
        Ok(state)
    }

    pub async fn mutate<F>(&self, change: F) -> Result<AssistantState>
    where
        F: FnOnce(&mut AssistantState),
    {
        let _guard = self.state_gate.lock().await;
        let mut state = self.load_inner().await?;
        change(&mut state);
        self.write_inner(&state).await?;
        *self.cache.lock().unwrap_or_else(|e| e.into_inner()) = Some(state.clone());
        Ok(state)
    }

    pub async fn mutate_if_changed<F>(&self, change: F) -> Result<(AssistantState, bool)>
    where
        F: FnOnce(&mut AssistantState) -> Result<bool>,
    {
        let _guard = self.state_gate.lock().await;
        let mut state = self.load_inner().await?;
        let changed = change(&mut state)?;
        if changed {
            self.write_inner(&state).await?;
            *self.cache.lock().unwrap_or_else(|e| e.into_inner()) = Some(state.clone());
        }
        Ok((state, changed))
    }

    pub fn report_progress(&self, item_id: &str, bytes_done: i64) -> bool {
        let Ok(mut guard) = self.cache.try_lock() else {
            return false;
        };
        let Some(ref mut state) = *guard else {
            return false;
        };
        let Some(item) = state.find_mut(item_id) else {
            return false;
        };
        if !matches!(
            item.state,
            AssistantItemState::Sending | AssistantItemState::Downloading
        ) || item.bytes_done == bytes_done
        {
            return false;
        }
        item.bytes_done = bytes_done;
        true
    }

    /// Atomically enqueues text and/or attachment files, copying payloads before committing state.
    pub async fn enqueue(
        &self,
        identity: &AssistantIdentity,
        text: Option<&str>,
        paths: &[String],
        target_device_id: Option<&str>,
    ) -> Result<Vec<AssistantItem>> {
        identity.validate()?;
        let target = match target_device_id {
            Some(t) if !t.is_empty() => Some(validate_device_id(t)?),
            _ => None,
        };
        if text.is_none() && paths.is_empty() {
            bail!("请提供要发送的文字或文件。");
        }
        let mut created = Vec::new();
        let mut created_dirs = Vec::new();
        let _guard = self.state_gate.lock().await;
        let mut state = self.load_inner().await?;
        let build_res: Result<()> = async {
            if let Some(raw_text) = text {
                let valid = validate_message_text(raw_text)?;
                let len = valid.len() as i64;
                created.push(new_outgoing_item(
                    identity,
                    target.clone(),
                    AssistantItemKind::Text,
                    Some(valid),
                    None,
                    len,
                    None,
                )?);
            }
            for p in paths {
                let item = self
                    .copy_payload(identity, target.clone(), p, &mut created_dirs)
                    .await?;
                created.push(item);
            }
            state.identity = Some(identity.clone());
            state.items.extend(created.iter().cloned());
            self.write_inner(&state).await?;
            *self.cache.lock().unwrap_or_else(|e| e.into_inner()) = Some(state.clone());
            Ok(())
        }
        .await;
        if build_res.is_err() {
            for d in created_dirs {
                let _ = tokio::fs::remove_dir_all(&d).await;
            }
        }
        build_res?;
        Ok(created)
    }

    /// Adopts an incoming item whose content is already durable locally. Never duplicates or revives cancelled items.
    pub async fn adopt(&self, identity: &AssistantIdentity, item: AssistantItem) -> Result<AssistantItem> {
        identity.validate()?;
        let manifest = item.to_manifest().validate()?;
        if manifest.sender_device_id == identity.device_id {
            bail!("本机发送的条目请使用 enqueue。");
        }
        let has_content = if manifest.kind == AssistantItemKind::Text {
            manifest.text.is_some()
        } else {
            item.local_path
                .as_deref()
                .is_some_and(|p| !p.is_empty() && Path::new(p).exists())
        };
        let _guard = self.state_gate.lock().await;
        let mut state = self.load_inner().await?;
        if let Some(existing_idx) = state.items.iter().position(|e| e.id == manifest.id) {
            let existing = &state.items[existing_idx];
            if existing.has_local_content() || existing.kind == AssistantItemKind::Text {
                return Ok(existing.clone());
            }
            if !has_content {
                bail!("直接接收的附件必须已经保存到本地，只有中转记录不算已保存。");
            }
            if existing.state == AssistantItemState::Cancelled {
                return Ok(existing.clone());
            }
            let updated = {
                let e = &mut state.items[existing_idx];
                e.local_path = item.local_path.clone();
                e.transport_route = item.transport_route.clone();
                e.state = AssistantItemState::Available;
                e.bytes_done = e.size;
                e.error = None;
                e.attempts = 0;
                e.clone()
            };
            self.write_inner(&state).await?;
            *self.cache.lock().unwrap_or_else(|e| e.into_inner()) = Some(state);
            return Ok(updated);
        }
        if !has_content {
            bail!("直接接收的附件必须已经保存到本地，只有中转记录不算已保存。");
        }
        let mut adopted = item;
        adopted.id = manifest.id;
        adopted.kind = manifest.kind;
        adopted.text = manifest.text;
        adopted.name = manifest.name;
        adopted.size = manifest.size;
        adopted.created_at = manifest.created_at;
        adopted.sender_device_id = manifest.sender_device_id;
        adopted.sender_name = manifest.sender_name;
        adopted.target_device_id = manifest.target_device_id;
        adopted.state = AssistantItemState::Available;
        adopted.bytes_done = manifest.size;
        state.items.push(adopted.clone());
        self.write_inner(&state).await?;
        *self.cache.lock().unwrap_or_else(|e| e.into_inner()) = Some(state);
        Ok(adopted)
    }

    pub fn payload_path(&self, item: &AssistantItem) -> Result<Option<PathBuf>> {
        if item.kind == AssistantItemKind::Text {
            return Ok(None);
        }
        let id = validate_item_id(&item.id)?;
        let name = validate_file_name(item.name.as_deref().unwrap_or(""))?;
        Ok(Some(self.payload_root.join(id).join(name)))
    }

    pub fn inbox_directory(&self, item: &AssistantItem) -> Result<PathBuf> {
        let id = validate_item_id(&item.id)?;
        Ok(self.inbox_root.join(id))
    }

    pub fn inbox_path(&self, item: &AssistantItem) -> Result<PathBuf> {
        let name = validate_file_name(item.name.as_deref().unwrap_or(""))?;
        Ok(self.inbox_directory(item)?.join(name))
    }

    fn owns_downloaded_file(&self, item: &AssistantItem) -> bool {
        let Some(ref raw_path) = item.local_path else {
            return false;
        };
        if raw_path.is_empty() || AssistantItem::is_external_content_uri(raw_path) {
            return false;
        }
        let Ok(root) = std::fs::canonicalize(&self.inbox_root) else {
            return false;
        };
        let path = Path::new(raw_path);
        // Check symlink metadata on target and ancestors inside inbox_root before canonicalizing.
        if !path.is_absolute() {
            return false;
        }
        let Ok(meta) = std::fs::symlink_metadata(path) else {
            return false;
        };
        if meta.file_type().is_symlink() {
            return false;
        }
        let Ok(full) = std::fs::canonicalize(path) else {
            return false;
        };
        if !full.starts_with(&root) || full == root {
            return false;
        }
        let mut cursor = full.as_path();
        while cursor.starts_with(&root) && cursor != root {
            if let Ok(m) = std::fs::symlink_metadata(cursor) {
                if m.file_type().is_symlink() {
                    return false;
                }
            }
            let Some(parent) = cursor.parent() else {
                break;
            };
            cursor = parent;
        }
        true
    }

    pub async fn inspect_storage(&self) -> Result<Vec<AssistantStoredFile>> {
        let state = self.snapshot().await?;
        let local_id = state
            .identity
            .as_ref()
            .map(|i| i.device_id.as_str())
            .unwrap_or("");
        let mut files = Vec::new();
        for item in &state.items {
            if item.sender_device_id != local_id
                && item.kind != AssistantItemKind::Text
                && item.state == AssistantItemState::Available
                && item.has_local_content()
                && self.owns_downloaded_file(item)
            {
                if let Some(ref p) = item.local_path {
                    if let Ok(meta) = tokio::fs::metadata(p).await {
                        files.push(AssistantStoredFile {
                            item_id: item.id.clone(),
                            name: item.name.clone().unwrap_or_else(|| "文件".to_string()),
                            bytes: meta.len() as i64,
                        });
                    }
                }
            }
        }
        files.sort_by(|a, b| b.bytes.cmp(&a.bytes));
        Ok(files)
    }

    pub async fn clean_storage(&self, ids: &[String]) -> Result<AssistantCleanupResult> {
        let _sync_guard = self.sync_gate.lock().await;
        let _state_guard = self.state_gate.lock().await;
        let mut state = self.load_inner().await?;
        let local_id = state
            .identity
            .as_ref()
            .map(|i| i.device_id.clone())
            .unwrap_or_default();
        let mut removed = Vec::new();
        let mut errors = Vec::new();
        let mut freed_bytes = 0i64;
        let mut seen = std::collections::HashSet::new();
        for id in ids {
            if !seen.insert(id.clone()) {
                continue;
            }
            let Some(idx) = state.items.iter().position(|i| &i.id == id) else {
                errors.push(format!("{id}：文件正在使用或不是已接收的附件。"));
                continue;
            };
            let item_clone = state.items[idx].clone();
            if item_clone.sender_device_id == local_id
                || item_clone.kind == AssistantItemKind::Text
                || item_clone.state != AssistantItemState::Available
            {
                errors.push(format!("{id}：文件正在使用或不是已接收的附件。"));
                continue;
            }
            if item_clone.has_local_content() {
                if !self.owns_downloaded_file(&item_clone) {
                    let name = item_clone.name.as_deref().unwrap_or("文件");
                    errors.push(format!("{name}：文件不在下载管理目录内。"));
                    continue;
                }
                let p = item_clone.local_path.as_deref().unwrap_or("");
                let size = match tokio::fs::metadata(p).await {
                    Ok(m) => m.len() as i64,
                    Err(e) => {
                        let name = item_clone.name.as_deref().unwrap_or("文件");
                        errors.push(format!("{name}：{e}"));
                        continue;
                    }
                };
                // Persist manualDownloadOnly BEFORE deleting so a crash never re-downloads it.
                state.items[idx].manual_download_only = true;
                self.write_inner(&state).await?;
                if let Err(e) = tokio::fs::remove_file(p).await {
                    let name = item_clone.name.as_deref().unwrap_or("文件");
                    errors.push(format!("{name}：{e}"));
                    continue;
                }
                freed_bytes += size;
            }
            state.items[idx].manual_download_only = true;
            state.items[idx].local_path = None;
            state.items[idx].bytes_done = 0;
            state.items[idx].error = None;
            self.write_inner(&state).await?;
            *self.cache.lock().unwrap_or_else(|e| e.into_inner()) = Some(state.clone());
            removed.push(id.clone());
        }
        Ok(AssistantCleanupResult {
            freed_bytes,
            removed,
            errors,
        })
    }

    pub fn sweep_partials(&self) -> usize {
        sweep_partials_recursive(&self.payload_root) + sweep_partials_recursive(&self.inbox_root)
    }

    async fn load_inner(&self) -> Result<AssistantState> {
        if !self.bypass_cache {
            if let Some(cached) = self.cache.lock().unwrap_or_else(|e| e.into_inner()).clone() {
                return Ok(cached);
            }
        }
        let recover_in_flight = !self.swept.load(Ordering::SeqCst);
        if recover_in_flight {
            self.sweep_partials();
        }
        let (state, recovered) = self.read_inner(recover_in_flight).await?;
        if recovered {
            self.write_inner(&state).await?;
        }
        if recover_in_flight {
            self.swept.store(true, Ordering::SeqCst);
        }
        *self.cache.lock().unwrap_or_else(|e| e.into_inner()) = Some(state.clone());
        Ok(state)
    }

    async fn read_inner(&self, recover_in_flight: bool) -> Result<(AssistantState, bool)> {
        let Some(raw) = read_state_bytes(&self.path).await? else {
            return Ok((AssistantState::default(), false));
        };
        let mut state: AssistantState = serde_json::from_slice(&raw).map_err(|_| {
            anyhow::anyhow!(
                "助手会话文件已损坏，未做任何修改：{}。请修复或重命名该文件后重新加载工具。",
                self.path.display()
            )
        })?;
        if let Some(ref identity) = state.identity {
            identity.validate()?;
        }
        let mut recovered = false;
        for item in &mut state.items {
            recovered |= self.normalize_item(item, recover_in_flight)?;
        }
        state.preferences = state.preferences.take().map(AssistantPreferences::normalize);
        state.drafts = state
            .drafts
            .drain()
            .map(|(k, v)| (k, v.normalize()))
            .collect();
        state.migrate_drafts();
        Ok((state, recovered))
    }

    fn normalize_item(&self, item: &mut AssistantItem, recover_in_flight: bool) -> Result<bool> {
        let invalid = || {
            anyhow::anyhow!(
                "助手会话文件中存在无法识别的条目：{}。请修复或重命名该文件后重新加载工具。",
                self.path.display()
            )
        };
        validate_item_id(&item.id).map_err(|_| invalid())?;
        validate_device_id(&item.sender_device_id).map_err(|_| invalid())?;
        if let Some(ref target) = item.target_device_id {
            validate_device_id(target).map_err(|_| invalid())?;
        }
        if item.kind == AssistantItemKind::Text {
            if item.text.as_deref().is_none_or(str::is_empty) {
                return Err(invalid());
            }
        } else {
            let name = item.name.as_deref().unwrap_or("");
            validate_file_name(name).map_err(|_| invalid())?;
        }
        item.receipts.retain(|r| !r.device_id.is_empty());
        if !recover_in_flight {
            return Ok(false);
        }
        if item.state == AssistantItemState::Sending {
            item.state = AssistantItemState::Queued;
            return Ok(true);
        }
        if item.state == AssistantItemState::Downloading {
            item.state = AssistantItemState::Stored;
            return Ok(true);
        }
        Ok(false)
    }

    async fn copy_payload(
        &self,
        identity: &AssistantIdentity,
        target: Option<String>,
        path: &str,
        created_dirs: &mut Vec<PathBuf>,
    ) -> Result<AssistantItem> {
        let src = Path::new(path);
        if path.trim().is_empty() || !src.exists() {
            bail!("找不到要发送的文件：{path}");
        }
        let name = validate_file_name(
            src.file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(""),
        )?;
        let len = tokio::fs::metadata(src).await?.len() as i64;
        if len > MAX_PAYLOAD_BYTES {
            bail!("文件超过 {} GiB，无法发送。", MAX_PAYLOAD_BYTES >> 30);
        }
        let id = new_item_id()?;
        let dir = self.payload_root.join(&id);
        tokio::fs::create_dir_all(&dir).await?;
        created_dirs.push(dir.clone());
        let tmp = partial_path(&dir)?;
        let final_path = dir.join(&name);
        let copy_res: Result<()> = async {
            let mut input = tokio::fs::File::open(src).await?;
            let mut output = tokio::fs::File::create(&tmp).await?;
            let mut buf = vec![0u8; 128 * 1024];
            let mut copied = 0i64;
            loop {
                let n = input.read(&mut buf).await?;
                if n == 0 {
                    break;
                }
                output.write_all(&buf[..n]).await?;
                copied += n as i64;
            }
            output.sync_all().await?;
            drop(output);
            if copied != len {
                bail!("文件在复制过程中被修改，请重试：{name}。");
            }
            tokio::fs::rename(&tmp, &final_path).await?;
            Ok(())
        }
        .await;
        if copy_res.is_err() {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(copy_res.unwrap_err());
        }
        let kind = if is_image_name(&name) {
            AssistantItemKind::Image
        } else {
            AssistantItemKind::File
        };
        let mut item = new_outgoing_item(
            identity,
            target,
            kind,
            None,
            Some(name),
            len,
            Some(final_path.to_string_lossy().to_string()),
        )?;
        item.id = id;
        Ok(item)
    }

    async fn write_inner(&self, state: &AssistantState) -> Result<()> {
        let bytes = serde_json::to_vec(state).context("序列化助手状态失败。")?;
        write_state_atomic(&self.path, bytes).await
    }
}

const WINDOWS_IO_RETRY_DELAYS_MS: &[u64] = &[
    2, 4, 6, 8, 10, 15, 20, 25, 30, 40, 50, 50, 50, 50, 50, 100, 100, 100, 100, 100,
];

#[cfg(windows)]
fn is_transient_windows_io_error(err: &std::io::Error) -> bool {
    matches!(err.raw_os_error(), Some(5 | 32 | 33)) || err.kind() == ErrorKind::PermissionDenied
}

#[cfg(not(windows))]
fn is_transient_windows_io_error(_err: &std::io::Error) -> bool {
    false
}

/// Shares the once-per-session recovery marker across `AssistantStore` instances bound to the
/// same `state_gate`, preventing an unloaded sibling store from demoting a live `Sending` or
/// `Downloading` item back to `Queued`/`Stored`. Keyed by live `Weak::upgrade()` + `Arc::ptr_eq`
/// so a freed gate address can never be reused for a restarted store.
fn shared_swept_flag(state_gate: &Arc<Mutex<()>>) -> Arc<AtomicBool> {
    static FLAGS: LazyLock<StdMutex<Vec<(Weak<Mutex<()>>, Arc<AtomicBool>)>>> =
        LazyLock::new(|| StdMutex::new(Vec::new()));
    let mut flags = FLAGS.lock().unwrap_or_else(|e| e.into_inner());
    let mut found = None;
    flags.retain(|(weak, flag)| match weak.upgrade() {
        Some(live) => {
            if Arc::ptr_eq(&live, state_gate) {
                found = Some(Arc::clone(flag));
            }
            true
        }
        None => false,
    });
    if let Some(existing) = found {
        return existing;
    }
    let fresh = Arc::new(AtomicBool::new(false));
    flags.push((Arc::downgrade(state_gate), Arc::clone(&fresh)));
    fresh
}

/// Reads `assistant.json` without using `Path::exists()` (which swallows Windows sharing/access
/// errors as `false`), returning `Ok(None)` only for `ErrorKind::NotFound` and retrying transient
/// Windows reader/writer locks.
async fn read_state_bytes(path: &Path) -> Result<Option<Vec<u8>>> {
    let target = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let mut attempt = 0usize;
        loop {
            match std::fs::read(&target) {
                Ok(bytes) => return Ok(Some(bytes)),
                Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
                Err(err)
                    if is_transient_windows_io_error(&err)
                        && attempt < WINDOWS_IO_RETRY_DELAYS_MS.len() =>
                {
                    std::thread::sleep(Duration::from_millis(WINDOWS_IO_RETRY_DELAYS_MS[attempt]));
                    attempt += 1;
                }
                Err(err) => {
                    return Err(err)
                        .with_context(|| format!("无法读取助手会话文件：{}", target.display()));
                }
            }
        }
    })
    .await
    .context("读取助手会话文件任务异常终止。")?
}

/// Atomically persists `assistant.json` via a unique sibling `.tmp` file inside one blocking task
/// so the temporary handle is flushed, fsynced, and closed synchronously before `rename`, and
/// retries transient Windows sharing/access violations during replacement.
async fn write_state_atomic(path: &Path, bytes: Vec<u8>) -> Result<()> {
    let nonce = new_id_hex_32()?;
    let target = path.to_path_buf();
    let mut tmp_name = target
        .file_name()
        .context("助手状态文件路径无效。")?
        .to_os_string();
    tmp_name.push(format!(".{nonce}.tmp"));
    let tmp = target.with_file_name(tmp_name);
    tokio::task::spawn_blocking(move || {
        if let Some(parent) = target.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("无法创建目录：{}", parent.display()))?;
            }
        }
        let mut created = false;
        let write_res: Result<()> = (|| {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp)
                .with_context(|| format!("无法创建临时文件：{}", tmp.display()))?;
            created = true;
            file.write_all(&bytes)
                .with_context(|| format!("写入临时文件失败：{}", tmp.display()))?;
            file.flush()
                .with_context(|| format!("刷新临时文件失败：{}", tmp.display()))?;
            file.sync_all()
                .with_context(|| format!("刷盘临时文件失败：{}", tmp.display()))?;
            drop(file);
            let mut attempt = 0usize;
            loop {
                match std::fs::rename(&tmp, &target) {
                    Ok(()) => return Ok(()),
                    Err(err)
                        if is_transient_windows_io_error(&err)
                            && attempt < WINDOWS_IO_RETRY_DELAYS_MS.len() =>
                    {
                        std::thread::sleep(Duration::from_millis(
                            WINDOWS_IO_RETRY_DELAYS_MS[attempt],
                        ));
                        attempt += 1;
                    }
                    Err(err) => {
                        return Err(err).with_context(|| {
                            format!(
                                "无法原子替换文件：{} -> {}",
                                tmp.display(),
                                target.display()
                            )
                        });
                    }
                }
            }
        })();
        if write_res.is_err() && created {
            let _ = std::fs::remove_file(&tmp);
        }
        write_res
    })
    .await
    .context("持久化助手状态任务异常终止。")?
}

fn new_outgoing_item(
    identity: &AssistantIdentity,
    target: Option<String>,
    kind: AssistantItemKind,
    text: Option<String>,
    name: Option<String>,
    size: i64,
    local_path: Option<String>,
) -> Result<AssistantItem> {
    let is_shared = target.is_none();
    Ok(AssistantItem {
        id: new_item_id()?,
        kind,
        text,
        name,
        size,
        created_at: Utc::now(),
        sender_device_id: identity.device_id.clone(),
        sender_name: identity.name.clone(),
        conversation_id: if is_shared {
            Some(identity.conversation_id.clone())
        } else {
            None
        },
        provenance: Some(if is_shared {
            PROVENANCE_LOCAL_SHARED.to_string()
        } else {
            PROVENANCE_LOCAL_DEVICE.to_string()
        }),
        target_device_id: target,
        source_relay: None,
        deposit_routes: Vec::new(),
        shared_storage: None,
        shared_request_checked_at: None,
        shared_request_revision: None,
        state: AssistantItemState::Queued,
        transport_route: None,
        bytes_done: 0,
        local_path,
        manual_download_only: false,
        error: None,
        receipts: Vec::new(),
        attempts: 0,
        receipt_at: None,
        receipt_checked_at: None,
    })
}
