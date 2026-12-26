//! Persisted notification history store (`<data_root>/history.json`).
//!
//! Mirrors `RemoteNotificationsLegacyStore.cs` with intra-process and
//! cross-process file locking (`history.lock` via `File::try_lock()`),
//! metadata-stamp caching, atomic writes, Claude Stop deduplication/noise
//! cleanup, `Task completed` merging, and seen-id ring persistence.

use std::collections::{HashSet, VecDeque};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Deserializer, Serialize};

use crate::model::{
    FILTER_ALL, MAXIMUM_MESSAGES, MAXIMUM_RECENT_HASHES, MAXIMUM_SEEN_MESSAGE_IDS,
    RemoteNotificationRecord, RemoteNotificationsSnapshot, cleanup_claude_stop_noise,
    deserialize_null_as_empty_string, deserialize_string_or_number_or_null, extract_label,
    is_task_completed_record, is_visible_inbox_record, labels_for, parse_timestamp_epoch_ms,
};
use crate::settings::{
    LegacyImportReport, LegacyRegistrySnapshot, SettingsStore, atomic_write_private,
    harden_private_permissions, read_windows_legacy_registry_opt_in,
};

const LOCK_TIMEOUT: Duration = Duration::from_secs(10);
pub const SKIP_LEGACY_IMPORT_ENV: &str = "MPT_REMOTE_NOTIFICATIONS_SKIP_LEGACY_IMPORT";

type LegacyRegistryReader =
    Arc<dyn Fn() -> Result<Option<LegacyRegistrySnapshot>, String> + Send + Sync>;

fn should_skip_legacy_import_value(raw: Option<&str>) -> bool {
    raw == Some("1")
}

fn should_skip_legacy_import() -> bool {
    should_skip_legacy_import_value(std::env::var(SKIP_LEGACY_IMPORT_ENV).ok().as_deref())
}

fn deserialize_vec_skip_null<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    let raw = Option::<Vec<Option<T>>>::deserialize(deserializer)?;
    Ok(raw.unwrap_or_default().into_iter().flatten().collect())
}

/// Null-tolerant record shape used when reading legacy or damaged `history.json`.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RawRecord {
    #[serde(default, alias = "id", alias = "message_id", alias = "MessageId", deserialize_with = "deserialize_null_as_empty_string")]
    id: String,
    #[serde(default, alias = "channel", deserialize_with = "deserialize_null_as_empty_string")]
    channel: String,
    #[serde(default, alias = "message", deserialize_with = "deserialize_null_as_empty_string")]
    message: String,
    #[serde(default, alias = "icon", deserialize_with = "deserialize_null_as_empty_string")]
    icon: String,
    #[serde(default, alias = "timestamp", deserialize_with = "deserialize_string_or_number_or_null")]
    timestamp: String,
    #[serde(default, alias = "serverTimestamp", alias = "server_timestamp", deserialize_with = "deserialize_string_or_number_or_null")]
    server_timestamp: String,
    #[serde(default, alias = "sessionId", alias = "session_id", deserialize_with = "deserialize_null_as_empty_string")]
    session_id: String,
    #[serde(default, alias = "sessionName", alias = "session_name", deserialize_with = "deserialize_null_as_empty_string")]
    session_name: String,
    #[serde(default, alias = "sourceClient", alias = "source_client", deserialize_with = "deserialize_null_as_empty_string")]
    source_client: String,
    #[serde(default, alias = "sourceEventId", alias = "source_event_id", deserialize_with = "deserialize_null_as_empty_string")]
    source_event_id: String,
    #[serde(default, alias = "sourceMessageId", alias = "source_message_id", deserialize_with = "deserialize_null_as_empty_string")]
    source_message_id: String,
    #[serde(default, alias = "contentKind", alias = "content_kind", deserialize_with = "deserialize_null_as_empty_string")]
    content_kind: String,
    #[serde(default, alias = "stopReason", alias = "stop_reason", deserialize_with = "deserialize_null_as_empty_string")]
    stop_reason: String,
}

impl From<RawRecord> for RemoteNotificationRecord {
    fn from(r: RawRecord) -> Self {
        Self {
            id: r.id,
            channel: r.channel,
            message: r.message,
            icon: r.icon,
            timestamp: r.timestamp,
            server_timestamp: r.server_timestamp,
            session_id: r.session_id,
            session_name: r.session_name,
            source_client: r.source_client,
            source_event_id: r.source_event_id,
            source_message_id: r.source_message_id,
            content_kind: r.content_kind,
            stop_reason: r.stop_reason,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "PascalCase")]
struct PersistedState {
    messages: Vec<RemoteNotificationRecord>,
    known_labels: Vec<String>,
    filter_label: Option<String>,
    seen_message_ids: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RawPersistedState {
    #[serde(default, alias = "messages", deserialize_with = "deserialize_vec_skip_null")]
    messages: Vec<RawRecord>,
    #[serde(default, alias = "knownLabels", alias = "known_labels", deserialize_with = "deserialize_vec_skip_null")]
    known_labels: Vec<String>,
    #[serde(default, alias = "filterLabel", alias = "filter_label")]
    filter_label: Option<String>,
    #[serde(default, alias = "seenMessageIds", alias = "seen_message_ids", deserialize_with = "deserialize_vec_skip_null")]
    seen_message_ids: Vec<String>,
}

impl From<RawPersistedState> for PersistedState {
    fn from(raw: RawPersistedState) -> Self {
        Self {
            messages: raw.messages.into_iter().map(Into::into).collect(),
            known_labels: raw.known_labels,
            filter_label: raw.filter_label,
            seen_message_ids: raw.seen_message_ids,
        }
    }
}

#[derive(Debug, Clone)]
struct CachedInbox {
    stamp: (Option<SystemTime>, u64),
    snapshot: Arc<RemoteNotificationsSnapshot>,
}

/// Thread- and process-safe history store scoped strictly to `<data_root>`.
pub struct HistoryStore {
    root: PathBuf,
    history_path: PathBuf,
    lock_path: PathBuf,
    settings: Arc<SettingsStore>,
    process_gate: Mutex<()>,
    cache: Mutex<Option<CachedInbox>>,
    legacy_registry_reader: LegacyRegistryReader,
    legacy_import_attempted: AtomicBool,
}

impl HistoryStore {
    pub fn for_root(root: &Path, settings: Arc<SettingsStore>) -> Self {
        Self::for_root_with_legacy_reader(
            root,
            settings,
            Arc::new(read_windows_legacy_registry_opt_in),
        )
    }

    pub fn for_root_with_legacy_reader(
        root: &Path,
        settings: Arc<SettingsStore>,
        legacy_registry_reader: LegacyRegistryReader,
    ) -> Self {
        Self {
            root: root.to_path_buf(),
            history_path: root.join("history.json"),
            lock_path: root.join("history.lock"),
            settings,
            process_gate: Mutex::new(()),
            cache: Mutex::new(None),
            legacy_registry_reader,
            legacy_import_attempted: AtomicBool::new(false),
        }
    }

    pub fn history_path(&self) -> &Path {
        &self.history_path
    }

    pub fn data_root(&self) -> &Path {
        &self.root
    }

    /// Returns the `(modified, len)` metadata stamp of `history.json`, if present.
    pub fn stamp(&self) -> Option<(Option<SystemTime>, u64)> {
        let meta = fs::metadata(&self.history_path).ok()?;
        Some((meta.modified().ok(), meta.len()))
    }

    /// Loads the current snapshot, reusing an immutable cached snapshot when the
    /// file metadata and `keepWindowsBanners` setting are unchanged.
    pub fn load(&self) -> Result<Arc<RemoteNotificationsSnapshot>, String> {
        let product_settings = self.settings.load();
        if let Some(current_stamp) = self.stamp()
            && let Ok(guard) = self.cache.lock()
            && let Some(cached) = guard.as_ref()
            && cached.stamp == current_stamp
            && cached.snapshot.persistent_windows_toasts == product_settings.keep_windows_banners
        {
            return Ok(Arc::clone(&cached.snapshot));
        }

        self.with_lock(|| {
            if self.history_path.exists() {
                let mut state = self.read_state_unsafe()?;
                let before_messages = state.messages.clone();
                let before_seen = state.seen_message_ids.clone();

                state.messages = cleanup_claude_stop_noise(&state.messages);
                state.seen_message_ids = merge_seen_ids(&state.seen_message_ids, &state.messages);
                if state.messages != before_messages || state.seen_message_ids != before_seen {
                    state.known_labels = labels_for(&state.messages);
                    self.write_state_unsafe(&state)?;
                }

                let snapshot = Arc::new(to_snapshot(&state, product_settings.keep_windows_banners));
                if let Some(stamp) = self.stamp()
                    && let Ok(mut guard) = self.cache.lock()
                {
                    *guard = Some(CachedInbox {
                        stamp,
                        snapshot: Arc::clone(&snapshot),
                    });
                }
                return Ok(snapshot);
            }

            if !self.legacy_import_attempted.swap(true, Ordering::SeqCst)
                && !should_skip_legacy_import()
                && let Ok(Some(legacy)) = (self.legacy_registry_reader)()
                && !legacy.is_empty()
            {
                let (state, report) = self.apply_legacy_registry_snapshot_locked(&legacy, false)?;
                let keep_banners = if report.imported_settings {
                    self.settings.load().keep_windows_banners
                } else {
                    product_settings.keep_windows_banners
                };
                let snapshot = Arc::new(to_snapshot(&state, keep_banners));
                if let Some(stamp) = self.stamp()
                    && let Ok(mut guard) = self.cache.lock()
                {
                    *guard = Some(CachedInbox {
                        stamp,
                        snapshot: Arc::clone(&snapshot),
                    });
                }
                return Ok(snapshot);
            }

            let empty = PersistedState::default();
            let snapshot = Arc::new(to_snapshot(&empty, product_settings.keep_windows_banners));
            Ok(snapshot)
        })
    }

    /// Persists the complete visible message list (cleaned and capped to 500),
    /// extending `seen_message_ids` so cleaned/trimmed items never re-toast.
    pub fn save_messages(&self, messages_oldest_first: &[RemoteNotificationRecord]) -> Result<(), String> {
        self.with_lock(|| {
            let mut state = self.read_state_unsafe()?;
            let mut cleaned = cleanup_claude_stop_noise(messages_oldest_first);
            if cleaned.len() > MAXIMUM_MESSAGES {
                cleaned = cleaned.split_off(cleaned.len() - MAXIMUM_MESSAGES);
            }
            state.messages = cleaned;
            state.seen_message_ids = merge_seen_ids(&state.seen_message_ids, &state.messages);
            self.write_state_unsafe(&state)
        })
    }

    /// Atomically merges an accepted batch from polling or injection into
    /// persisted history, updates `seen_message_ids`, and bumps active labels.
    /// Internal/noise records are remembered in `seen_message_ids` without
    /// creating phantom label chips.
    pub fn apply_accepted_batch(
        &self,
        accepted: &[RemoteNotificationRecord],
        seen_oldest_first: &[String],
    ) -> Result<Vec<RemoteNotificationRecord>, String> {
        self.with_lock(|| {
            let mut state = self.read_state_unsafe()?;

            let mut by_stable: Vec<(String, RemoteNotificationRecord)> = Vec::new();
            let mut index_by_id = std::collections::HashMap::<String, usize>::new();
            let mut seen_claude_events: HashSet<String> = state
                .seen_message_ids
                .iter()
                .filter(|k| k.starts_with("claude-event:"))
                .cloned()
                .collect();
            for rec in &state.messages {
                let id = rec.stable_id();
                if let Some(sem) = rec.claude_semantic_event_key() {
                    seen_claude_events.insert(sem);
                }
                if let Some(&idx) = index_by_id.get(&id) {
                    by_stable[idx].1 = rec.clone();
                } else {
                    index_by_id.insert(id.clone(), by_stable.len());
                    by_stable.push((id, rec.clone()));
                }
            }
            let mut labels = state.known_labels.clone();
            for rec in accepted {
                let id = rec.stable_id();
                let sem = rec.claude_semantic_event_key();
                if let Some(&idx) = index_by_id.get(&id) {
                    // Server record is the source of truth: replace truncated body for same id.
                    by_stable[idx].1 = rec.clone();
                    if let Some(key) = sem {
                        seen_claude_events.insert(key);
                    }
                } else if let Some(key) = sem
                    && !seen_claude_events.insert(key)
                {
                    // Retry carrying a fresh transport id for the same Claude transcript event:
                    // keep the first stored record (matches Android NotificationRepository.upsertServerItem).
                    continue;
                } else {
                    index_by_id.insert(id.clone(), by_stable.len());
                    by_stable.push((id, rec.clone()));
                }
                if is_visible_inbox_record(rec) && !is_task_completed_record(rec) {
                    let label = extract_label(&rec.message);
                    labels.retain(|existing| existing != &label);
                    labels.insert(0, label);
                }
            }

            let mut merged: Vec<RemoteNotificationRecord> =
                by_stable.into_iter().map(|(_, r)| r).collect();
            merged.sort_by_key(|m| parse_timestamp_epoch_ms(m.sort_timestamp()).unwrap_or(i64::MIN));
            merged = cleanup_claude_stop_noise(&merged);
            if merged.len() > MAXIMUM_MESSAGES {
                merged = merged.split_off(merged.len() - MAXIMUM_MESSAGES);
            }

            let mut seen_input: Vec<String> = state.seen_message_ids.clone();
            seen_input.extend(seen_oldest_first.iter().cloned());
            // Preserve pre-merge semantic keys even if Task completed appends onto a reply.
            for rec in accepted {
                if let Some(key) = rec.claude_semantic_event_key() {
                    seen_input.push(key);
                }
            }
            state.seen_message_ids = merge_seen_ids(&seen_input, &merged);
            state.messages = merged.clone();
            state.known_labels = dedup_preserve_order(&labels);

            self.write_state_unsafe(&state)?;
            Ok(merged)
        })
    }

    pub fn save_filter(&self, label: Option<&str>) -> Result<(), String> {
        self.with_lock(|| {
            let mut state = self.read_state_unsafe()?;
            state.filter_label = label
                .map(str::trim)
                .filter(|s| !s.is_empty() && *s != FILTER_ALL)
                .map(str::to_owned);
            self.write_state_unsafe(&state)
        })
    }

    pub fn save_known_labels(&self, labels: &[String]) -> Result<(), String> {
        self.with_lock(|| {
            let mut state = self.read_state_unsafe()?;
            state.known_labels = dedup_preserve_order(labels);
            self.write_state_unsafe(&state)
        })
    }

    pub fn save_seen_message_ids(&self, message_ids_oldest_first: &[String]) -> Result<(), String> {
        self.with_lock(|| {
            let mut state = self.read_state_unsafe()?;
            state.seen_message_ids = trim_seen_ids(message_ids_oldest_first);
            self.write_state_unsafe(&state)
        })
    }

    pub fn save_persistent_windows_toasts(&self, enabled: bool) -> Result<(), String> {
        let mut settings = self.settings.load();
        settings.keep_windows_banners = enabled;
        self.settings.save(&settings)?;
        if let Ok(mut guard) = self.cache.lock() {
            *guard = None;
        }
        Ok(())
    }

    /// Clears stored messages while preserving `seen_message_ids` so previously
    /// seen remote records do not re-toast after a clear (matches legacy C#).
    pub fn clear_messages(&self) -> Result<(), String> {
        self.with_lock(|| {
            let mut state = self.read_state_unsafe()?;
            state.messages.clear();
            self.write_state_unsafe(&state)
        })
    }

    /// Migrates a [`LegacyRegistrySnapshot`] (`HKCU\Software\AndroidTools\Page1`)
    /// matching desktop `RemoteNotificationsLegacyStore.LoadRegistry` semantics.
    pub fn import_legacy_registry_snapshot(
        &self,
        snapshot: &LegacyRegistrySnapshot,
        overwrite_settings: bool,
    ) -> Result<LegacyImportReport, String> {
        let (_, report) =
            self.with_lock(|| self.apply_legacy_registry_snapshot_locked(snapshot, overwrite_settings))?;
        Ok(report)
    }

    fn apply_legacy_registry_snapshot_locked(
        &self,
        snapshot: &LegacyRegistrySnapshot,
        overwrite_settings: bool,
    ) -> Result<(PersistedState, LegacyImportReport), String> {
        let mut parsed_messages: Vec<RemoteNotificationRecord> = snapshot
            .messages_json
            .as_deref()
            .and_then(|s| serde_json::from_str::<Vec<Option<RawRecord>>>(s).ok())
            .unwrap_or_default()
            .into_iter()
            .flatten()
            .map(RemoteNotificationRecord::from)
            .filter(|m| !m.message.trim().is_empty())
            .map(|m| m.normalized(crate::model::DEFAULT_CHANNEL))
            .collect();

        let before_skip = parsed_messages.len();
        parsed_messages.retain(|m| !m.id.starts_with("test-inject-"));
        let skipped_test_inject = before_skip - parsed_messages.len();
        let mut cleaned_messages = cleanup_claude_stop_noise(&parsed_messages);
        if cleaned_messages.len() > MAXIMUM_MESSAGES {
            cleaned_messages = cleaned_messages.split_off(cleaned_messages.len() - MAXIMUM_MESSAGES);
        }

        let mut labels: Vec<String> = snapshot
            .known_labels_csv
            .as_deref()
            .map(|csv| {
                dedup_preserve_order(
                    &csv.split(',')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .collect::<Vec<_>>(),
                )
            })
            .unwrap_or_default();
        for msg in &cleaned_messages {
            let label = extract_label(&msg.message);
            labels.retain(|l| l != &label);
            labels.insert(0, label);
        }

        let imported_filter = snapshot
            .filter_label
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != FILTER_ALL)
            .map(str::to_owned);

        let mut seen_ids: Vec<String> = snapshot
            .seen_message_ids_json
            .as_deref()
            .and_then(|s| serde_json::from_str::<Vec<Option<String>>>(s).ok())
            .unwrap_or_default()
            .into_iter()
            .flatten()
            .collect();
        let mut recent_hashes: Vec<String> = snapshot
            .recent_hashes_json
            .as_deref()
            .and_then(|s| serde_json::from_str::<Vec<Option<String>>>(s).ok())
            .unwrap_or_default()
            .into_iter()
            .flatten()
            .collect();
        if recent_hashes.len() > MAXIMUM_RECENT_HASHES {
            recent_hashes = recent_hashes.split_off(recent_hashes.len() - MAXIMUM_RECENT_HASHES);
        }
        seen_ids.extend(recent_hashes);
        let merged_seen = merge_seen_ids(&seen_ids, &cleaned_messages);

        let reminder_flag = snapshot.windows_toast_reminder.as_deref().map(|raw| {
            matches!(
                raw.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        });
        let mut imported_settings = false;
        if let Some(enabled) = reminder_flag
            && (overwrite_settings || !self.settings.settings_path().exists())
        {
            let mut cur = self.settings.load();
            cur.keep_windows_banners = enabled;
            let _ = self.settings.save(&cur)?;
            imported_settings = true;
        }

        let mut state = self.read_state_unsafe()?;
        let mut by_stable: Vec<(String, RemoteNotificationRecord)> = Vec::new();
        let mut idx_map = std::collections::HashMap::<String, usize>::new();
        for rec in cleaned_messages.iter().chain(state.messages.iter()) {
            let id = rec.stable_id();
            if let Some(&idx) = idx_map.get(&id) {
                by_stable[idx].1 = rec.clone();
            } else {
                idx_map.insert(id.clone(), by_stable.len());
                by_stable.push((id, rec.clone()));
            }
        }
        let mut merged: Vec<RemoteNotificationRecord> =
            by_stable.into_iter().map(|(_, r)| r).collect();
        merged.sort_by_key(|m| parse_timestamp_epoch_ms(m.sort_timestamp()).unwrap_or(i64::MIN));
        merged = cleanup_claude_stop_noise(&merged);
        if merged.len() > MAXIMUM_MESSAGES {
            merged = merged.split_off(merged.len() - MAXIMUM_MESSAGES);
        }

        let mut all_labels = state.known_labels.clone();
        for l in labels.iter().rev() {
            all_labels.retain(|e| e != l);
            all_labels.insert(0, l.clone());
        }

        let mut all_seen = state.seen_message_ids.clone();
        all_seen.extend(merged_seen.iter().cloned());
        state.seen_message_ids = merge_seen_ids(&all_seen, &merged);
        state.messages = merged;
        state.known_labels = dedup_preserve_order(&all_labels);
        if state.filter_label.is_none() {
            state.filter_label = imported_filter.clone();
        }
        self.write_state_unsafe(&state)?;
        let report = LegacyImportReport {
            imported_settings,
            imported_messages: cleaned_messages.len(),
            imported_labels: labels.len(),
            imported_seen_ids: merged_seen.len(),
            skipped_test_inject,
            filter_label: state.filter_label.clone(),
            keep_windows_banners: reminder_flag,
        };
        Ok((state, report))
    }

    fn with_lock<T>(&self, action: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
        let _proc_guard = self
            .process_gate
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        fs::create_dir_all(&self.root)
            .map_err(|e| format!("Failed to create notification data directory: {e}"))?;

        let lock_file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&self.lock_path)
            .map_err(|e| format!("Failed to open history lock file: {e}"))?;
        harden_private_permissions(&self.lock_path);

        let deadline = Instant::now() + LOCK_TIMEOUT;
        loop {
            match lock_file.try_lock() {
                Ok(()) => break,
                Err(TryLockError::WouldBlock) => {
                    if Instant::now() >= deadline {
                        return Err("Remote notification history is busy.".to_owned());
                    }
                    std::thread::sleep(Duration::from_millis(15));
                }
                Err(TryLockError::Error(e)) => {
                    return Err(format!("Failed to acquire history lock: {e}"));
                }
            }
        }

        let _unlock = UnlockGuard(&lock_file);
        action()
    }

    fn read_state_unsafe(&self) -> Result<PersistedState, String> {
        let raw = match fs::read_to_string(&self.history_path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(PersistedState::default());
            }
            // Never swallow transient I/O / sharing errors: returning an empty default
            // would allow the next write to wipe an existing inbox.
            Err(e) => {
                return Err(format!("Failed to read notification history: {e}"));
            }
        };
        let Ok(parsed) = serde_json::from_str::<RawPersistedState>(&raw) else {
            return Ok(PersistedState::default());
        };
        let mut state: PersistedState = parsed.into();
        state.messages.retain(|m| !m.message.trim().is_empty());
        Ok(state)
    }

    fn write_state_unsafe(&self, state: &PersistedState) -> Result<(), String> {
        if let Ok(mut guard) = self.cache.lock() {
            *guard = None;
        }
        let bytes = serde_json::to_vec(state)
            .map_err(|e| format!("Failed to serialize notification history: {e}"))?;
        atomic_write_private(&self.history_path, &bytes)
            .map_err(|e| format!("Failed to write notification history: {e}"))
    }
}

struct UnlockGuard<'a>(&'a File);
impl Drop for UnlockGuard<'_> {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// Finds the latest record matching `message_id` by `stable_id` or `fallback_id`.
pub fn find_record_by_id(
    messages_oldest_first: &[RemoteNotificationRecord],
    message_id: &str,
) -> Option<RemoteNotificationRecord> {
    if message_id.trim().is_empty() {
        return None;
    }
    messages_oldest_first
        .iter()
        .rev()
        .find(|m| m.stable_id() == message_id || m.fallback_id() == message_id)
        .cloned()
}

/// Computes the newest trustworthy `server_timestamp` cursor (<= now + 2 minutes).
pub fn resolve_waterline(messages_oldest_first: &[RemoteNotificationRecord]) -> String {
    let now_limit_ms = chrono::Utc::now().timestamp_millis() + 2 * 60 * 1000;
    let newest = messages_oldest_first
        .iter()
        .filter(|m| !m.server_timestamp.trim().is_empty())
        .filter_map(|m| {
            let ms = parse_timestamp_epoch_ms(&m.server_timestamp)?;
            (ms <= now_limit_ms).then_some(ms)
        })
        .max();

    newest
        .and_then(chrono::DateTime::from_timestamp_millis)
        .map(|dt| dt.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true))
        .unwrap_or_default()
}

fn to_snapshot(state: &PersistedState, persistent: bool) -> RemoteNotificationsSnapshot {
    let mut messages = cleanup_claude_stop_noise(&state.messages);
    messages.retain(|m| !m.message.trim().is_empty());
    if messages.len() > MAXIMUM_MESSAGES {
        messages = messages.split_off(messages.len() - MAXIMUM_MESSAGES);
    }

    let mut labels = dedup_preserve_order(
        &state
            .known_labels
            .iter()
            .filter(|l| !l.trim().is_empty())
            .cloned()
            .collect::<Vec<_>>(),
    );
    for msg in &messages {
        let label = crate::model::extract_label(&msg.message);
        labels.retain(|l| l != &label);
        labels.insert(0, label);
    }

    let seen = merge_seen_ids(&state.seen_message_ids, &messages);
    RemoteNotificationsSnapshot {
        messages_oldest_first: messages,
        known_labels: labels,
        filter_label: state.filter_label.clone(),
        persistent_windows_toasts: persistent,
        seen_message_ids: seen,
    }
}

fn merge_seen_ids(
    known_ids: &[String],
    messages: &[RemoteNotificationRecord],
) -> Vec<String> {
    let mut seen: VecDeque<String> = trim_seen_ids(known_ids).into_iter().collect();
    let mut set: HashSet<String> = seen.iter().cloned().collect();
    for msg in messages {
        let semantic = msg.claude_semantic_event_key();
        for id in [Some(msg.stable_id()), Some(msg.fallback_id()), semantic]
            .into_iter()
            .flatten()
        {
            if !id.trim().is_empty() && set.insert(id.clone()) {
                seen.push_back(id);
                if seen.len() > MAXIMUM_SEEN_MESSAGE_IDS
                    && let Some(removed) = seen.pop_front()
                {
                    set.remove(&removed);
                }
            }
        }
    }
    seen.into_iter().collect()
}

fn trim_seen_ids(ids: &[String]) -> Vec<String> {
    let mut unique = dedup_preserve_order(
        &ids.iter()
            .filter(|s| !s.trim().is_empty())
            .cloned()
            .collect::<Vec<_>>(),
    );
    if unique.len() > MAXIMUM_SEEN_MESSAGE_IDS {
        unique = unique.split_off(unique.len() - MAXIMUM_SEEN_MESSAGE_IDS);
    }
    unique
}

fn dedup_preserve_order(items: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        if seen.insert(item.clone()) {
            out.push(item.clone());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let id = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "mpt_rn_store_{}_{}_{}",
                tag,
                std::process::id(),
                id
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn persists_history_cleans_noise_and_preserves_seen_on_clear() {
        let tmp = TempDir::new("persist");
        let settings = Arc::new(SettingsStore::for_root(tmp.path()));
        let store = HistoryStore::for_root(tmp.path(), settings);

        let rec1 = RemoteNotificationRecord {
            id: "r1".into(),
            channel: "default".into(),
            message: "[Codex] first".into(),
            icon: "codex".into(),
            timestamp: "2026-01-01T10:00:00Z".into(),
            server_timestamp: "2026-01-01T10:00:01Z".into(),
            ..Default::default()
        };
        let noise = RemoteNotificationRecord {
            id: "r2".into(),
            channel: "default".into(),
            message: "[Claude] hidden".into(),
            content_kind: "agent_internal".into(),
            timestamp: "2026-01-01T10:01:00Z".into(),
            ..Default::default()
        };

        store.save_messages(&[rec1.clone(), noise]).unwrap();
        let snap = store.load().unwrap();
        assert_eq!(snap.messages_oldest_first.len(), 1);
        assert_eq!(snap.messages_oldest_first[0].id, "r1");
        assert!(snap.seen_message_ids.contains(&"r1".to_owned()));
        assert_eq!(snap.known_labels, vec!["Codex".to_owned()]);

        store.save_filter(Some("Codex")).unwrap();
        assert_eq!(store.load().unwrap().filter_label.as_deref(), Some("Codex"));

        store.save_filter(Some("__all__")).unwrap();
        assert_eq!(store.load().unwrap().filter_label, None);

        store.clear_messages().unwrap();
        let after_clear = store.load().unwrap();
        assert!(after_clear.messages_oldest_first.is_empty());
        assert!(after_clear.seen_message_ids.contains(&"r1".to_owned()));
    }

    #[test]
    fn fallback_id_matches_legacy_sha1_format() {
        let rec = RemoteNotificationRecord {
            id: String::new(),
            channel: "default".into(),
            message: "[Test] hi".into(),
            icon: "info".into(),
            timestamp: "2026-01-01T00:00:00Z".into(),
            ..Default::default()
        };
        let id = rec.fallback_id();
        assert!(id.starts_with('n'));
        assert_eq!(id.len(), 25);
        assert!(id[1..].chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
    }

    #[test]
    fn apply_accepted_batch_dedupes_and_orders() {
        let tmp = TempDir::new("batch");
        let settings = Arc::new(SettingsStore::for_root(tmp.path()));
        let store = HistoryStore::for_root(tmp.path(), settings);

        let older = RemoteNotificationRecord {
            id: "a".into(),
            message: "[Alpha] msg1".into(),
            timestamp: "2026-01-01T09:00:00Z".into(),
            server_timestamp: "2026-01-01T09:00:00Z".into(),
            ..Default::default()
        };
        let newer = RemoteNotificationRecord {
            id: "b".into(),
            message: "[Beta] msg2".into(),
            timestamp: "2026-01-01T10:00:00Z".into(),
            server_timestamp: "2026-01-01T10:00:00Z".into(),
            ..Default::default()
        };
        let updated_a = RemoteNotificationRecord {
            id: "a".into(),
            message: "[Alpha] msg1-updated".into(),
            timestamp: "2026-01-01T09:00:00Z".into(),
            server_timestamp: "2026-01-01T09:00:00Z".into(),
            ..Default::default()
        };

        store
            .apply_accepted_batch(&[newer.clone(), older.clone()], &["a".into(), "b".into()])
            .unwrap();
        let merged = store
            .apply_accepted_batch(&[updated_a], &["a".into()])
            .unwrap();
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].id, "a");
        assert_eq!(merged[0].message, "[Alpha] msg1-updated");
        assert_eq!(merged[1].id, "b");
        assert!(find_record_by_id(&merged, "b").is_some());
    }

    #[test]
    fn resolve_waterline_skips_far_future_timestamps() {
        let valid = RemoteNotificationRecord {
            id: "1".into(),
            server_timestamp: "2026-01-01T12:00:00Z".into(),
            ..Default::default()
        };
        let future = RemoteNotificationRecord {
            id: "2".into(),
            server_timestamp: "2099-01-01T00:00:00Z".into(),
            ..Default::default()
        };
        let waterline = resolve_waterline(&[valid, future]);
        assert!(waterline.starts_with("2026-01-01T12:00:00"));
    }

    #[test]
    fn damaged_null_history_recovers_and_preserves_valid_entries() {
        let tmp = TempDir::new("damaged");
        let settings = Arc::new(SettingsStore::for_root(tmp.path()));
        let store = HistoryStore::for_root(tmp.path(), settings);

        for json in [
            r#"{"Messages":null,"KnownLabels":null,"SeenMessageIds":null}"#,
            r#"{"Messages":[null,{}]}"#,
        ] {
            fs::write(store.history_path(), json).unwrap();
            assert!(store.load().unwrap().messages_oldest_first.is_empty());
        }

        // Valid sibling entry and SeenMessageIds survive null elements.
        fs::write(
            store.history_path(),
            r#"{"Messages":[null,{"Id":"keep","Message":"[Codex] ok","Channel":null,"Icon":null,"Timestamp":"2026-01-01T00:00:00Z"}],"KnownLabels":null,"SeenMessageIds":[null,"old-seen"]}"#,
        )
        .unwrap();
        let snap = store.load().unwrap();
        assert_eq!(snap.messages_oldest_first.len(), 1);
        assert_eq!(snap.messages_oldest_first[0].id, "keep");
        assert!(snap.seen_message_ids.contains(&"old-seen".to_owned()));
        assert!(snap.seen_message_ids.contains(&"keep".to_owned()));
    }

    #[test]
    fn transient_read_failure_does_not_overwrite_history_path() {
        let tmp = TempDir::new("io_err");
        let settings = Arc::new(SettingsStore::for_root(tmp.path()));
        let store = HistoryStore::for_root(tmp.path(), settings);

        // Create a directory at history.json so read_to_string fails with a non-NotFound I/O error.
        fs::create_dir_all(store.history_path()).unwrap();
        assert!(store.save_filter(Some("Codex")).is_err());
        assert!(store.history_path().is_dir());
    }

    #[test]
    fn apply_accepted_batch_skips_phantom_labels_for_internal_and_task_completed() {
        let tmp = TempDir::new("no_phantom");
        let settings = Arc::new(SettingsStore::for_root(tmp.path()));
        let store = HistoryStore::for_root(tmp.path(), settings);

        let reply = RemoteNotificationRecord {
            id: "r1".into(),
            message: "[Proj] done".into(),
            source_client: "claude".into(),
            session_id: "s1".into(),
            timestamp: "2026-01-01T10:00:00Z".into(),
            server_timestamp: "2026-01-01T10:00:00Z".into(),
            ..Default::default()
        };
        let internal = RemoteNotificationRecord {
            id: "i1".into(),
            message: "[Phantom] hidden".into(),
            content_kind: "agent_internal".into(),
            timestamp: "2026-01-01T10:01:00Z".into(),
            server_timestamp: "2026-01-01T10:01:00Z".into(),
            ..Default::default()
        };
        let completed = RemoteNotificationRecord {
            id: "c1".into(),
            message: "[CompletionOnly] Task completed".into(),
            source_client: "claude".into(),
            session_id: "s1".into(),
            timestamp: "2026-01-01T10:02:00Z".into(),
            server_timestamp: "2026-01-01T10:02:00Z".into(),
            ..Default::default()
        };

        store
            .apply_accepted_batch(
                &[reply, internal, completed],
                &["r1".into(), "i1".into(), "c1".into()],
            )
            .unwrap();
        let snap = store.load().unwrap();
        assert_eq!(snap.known_labels, vec!["Proj".to_owned()]);
        assert!(snap.seen_message_ids.contains(&"i1".to_owned()));
        assert!(snap.seen_message_ids.contains(&"c1".to_owned()));
    }

    #[test]
    fn seen_ids_survive_history_cap_of_500() {
        let tmp = TempDir::new("cap");
        let settings = Arc::new(SettingsStore::for_root(tmp.path()));
        let store = HistoryStore::for_root(tmp.path(), settings);

        let msgs: Vec<RemoteNotificationRecord> = (0..=MAXIMUM_MESSAGES)
            .map(|i| RemoteNotificationRecord {
                id: format!("m-{i}"),
                message: format!("[build] step {i}"),
                timestamp: format!("2026-01-01T00:{:02}:{:02}Z", i / 60, i % 60),
                ..Default::default()
            })
            .collect();
        let all_ids: Vec<String> = msgs.iter().map(|m| m.id.clone()).collect();
        store.save_seen_message_ids(&all_ids).unwrap();
        store.save_messages(&msgs).unwrap();

        let snap = store.load().unwrap();
        assert_eq!(snap.messages_oldest_first.len(), MAXIMUM_MESSAGES);
        assert!(snap.messages_oldest_first.iter().all(|m| m.id != "m-0"));
        assert!(snap.seen_message_ids.contains(&"m-0".to_owned()));
    }

    #[test]
    fn import_legacy_registry_snapshot_matches_load_registry_rules() {
        let tmp = TempDir::new("reg_import");
        let settings = Arc::new(SettingsStore::for_root(tmp.path()));
        let store = HistoryStore::for_root(tmp.path(), Arc::clone(&settings));

        let recent: Vec<String> = (0..250).map(|i| format!("hash-{i}")).collect();
        let snapshot = LegacyRegistrySnapshot {
            messages_json: Some(
                serde_json::json!([
                    {"id":"test-inject-1","message":"[Test] skip me","timestamp":"2026-01-01T09:00:00Z"},
                    {"id":"ok-1","message":"[Alpha] kept","timestamp":"2026-01-01T10:00:00Z"},
                    {"id":"int-1","message":"[Hidden] internal","content_kind":"agent_internal","timestamp":"2026-01-01T10:01:00Z"}
                ])
                .to_string(),
            ),
            known_labels_csv: Some("Old, Alpha".into()),
            filter_label: Some("__all__".into()),
            windows_toast_reminder: Some("true".into()),
            seen_message_ids_json: Some(r#"["prior-1"]"#.into()),
            recent_hashes_json: Some(serde_json::to_string(&recent).unwrap()),
        };

        let report = store
            .import_legacy_registry_snapshot(&snapshot, false)
            .unwrap();
        assert!(report.imported_settings);
        assert_eq!(report.imported_messages, 1);
        assert_eq!(report.skipped_test_inject, 1);
        assert_eq!(report.filter_label, None);
        assert!(settings.load().keep_windows_banners);

        let loaded = store.load().unwrap();
        assert_eq!(loaded.messages_oldest_first.len(), 1);
        assert_eq!(loaded.messages_oldest_first[0].id, "ok-1");
        assert!(loaded.seen_message_ids.contains(&"prior-1".to_owned()));
        assert!(!loaded.seen_message_ids.contains(&"hash-10".to_owned()));
        assert!(loaded.seen_message_ids.contains(&"hash-249".to_owned()));
    }

    #[test]
    fn history_loads_android_numeric_timestamp_without_dropping_records() {
        let tmp = TempDir::new("android_num_ts");
        let settings = Arc::new(SettingsStore::for_root(tmp.path()));
        let store = HistoryStore::for_root(tmp.path(), settings);

        fs::write(
            store.history_path(),
            r#"{"Messages":[{"id":"a1","channel":"default","message":"[Claude] numeric ts","icon":"claude","timestamp":1767261600000,"server_timestamp":1767261601,"session_id":"s1","source_client":"claude","source_event_id":"e1","source_message_id":"m1"}],"KnownLabels":[],"SeenMessageIds":[]}"#,
        )
        .unwrap();
        let snap = store.load().unwrap();
        assert_eq!(snap.messages_oldest_first.len(), 1);
        assert_eq!(snap.messages_oldest_first[0].id, "a1");
        assert_eq!(snap.messages_oldest_first[0].timestamp, "1767261600000");
        assert_eq!(snap.messages_oldest_first[0].server_timestamp, "1767261601");
        assert_eq!(
            resolve_waterline(&snap.messages_oldest_first),
            "2026-01-01T10:00:01Z"
        );
    }

    #[test]
    fn apply_accepted_batch_replaces_same_id_and_dedupes_claude_event_retries() {
        let tmp = TempDir::new("claude_retry");
        let settings = Arc::new(SettingsStore::for_root(tmp.path()));
        let store = HistoryStore::for_root(tmp.path(), settings);

        let initial = RemoteNotificationRecord {
            id: "srv-1".into(),
            channel: "default".into(),
            message: "[Proj] truncated".into(),
            source_client: "claude".into(),
            session_id: "sess-1".into(),
            source_event_id: "evt-1".into(),
            source_message_id: "msg-1".into(),
            timestamp: "2026-01-01T10:00:00Z".into(),
            server_timestamp: "2026-01-01T10:00:00Z".into(),
            ..Default::default()
        };
        let full_same_id = RemoteNotificationRecord {
            id: "srv-1".into(),
            message: "[Proj] full server message".into(),
            ..initial.clone()
        };
        let sem_key = full_same_id.claude_semantic_event_key().unwrap();

        // Store initial truncated record, then replace it via same-id server upsert.
        store.apply_accepted_batch(&[initial], &[]).unwrap();
        let replaced = store.apply_accepted_batch(&[full_same_id], &[]).unwrap();
        assert_eq!(replaced.len(), 1);
        assert_eq!(replaced[0].message, "[Proj] full server message");

        // Retry arrives 30 minutes later with a fresh transport id but identical Claude event key.
        let retry_new_id = RemoteNotificationRecord {
            id: "srv-retry-2".into(),
            channel: "default".into(),
            message: "[Proj] full server message".into(),
            source_client: "claude".into(),
            session_id: "sess-1".into(),
            source_event_id: "evt-1".into(),
            source_message_id: "msg-1".into(),
            timestamp: "2026-01-01T10:30:00Z".into(),
            server_timestamp: "2026-01-01T10:30:00Z".into(),
            ..Default::default()
        };
        let after_retry = store.apply_accepted_batch(&[retry_new_id], &[]).unwrap();
        assert_eq!(after_retry.len(), 1);
        assert_eq!(after_retry[0].id, "srv-1");

        // Even after merging a Task completed record onto srv-1, the pre-merge semantic key stays persisted.
        let comp = RemoteNotificationRecord {
            id: "comp-1".into(),
            source_client: "claude".into(),
            session_id: "sess-1".into(),
            message: "[Proj] Task completed".into(),
            timestamp: "2026-01-01T10:31:00Z".into(),
            server_timestamp: "2026-01-01T10:31:00Z".into(),
            ..Default::default()
        };
        store.apply_accepted_batch(&[comp], &[]).unwrap();
        let snap = store.load().unwrap();
        assert_eq!(snap.messages_oldest_first.len(), 1);
        assert!(
            snap.messages_oldest_first[0]
                .message
                .ends_with("Task completed")
        );
        assert!(snap.seen_message_ids.contains(&sem_key));
    }

    #[test]
    fn first_load_auto_imports_legacy_registry_once_and_respects_skip_opt_out() {
        use std::sync::atomic::AtomicUsize;

        assert!(should_skip_legacy_import_value(Some("1")));
        assert!(!should_skip_legacy_import_value(Some("0")));
        assert!(!should_skip_legacy_import_value(None));

        let tmp = TempDir::new("auto_legacy_import");
        let settings = Arc::new(SettingsStore::for_root(tmp.path()));
        let reader_calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = Arc::clone(&reader_calls);
        let store = HistoryStore::for_root_with_legacy_reader(
            tmp.path(),
            Arc::clone(&settings),
            Arc::new(move || {
                calls_ref.fetch_add(1, Ordering::SeqCst);
                Ok(Some(LegacyRegistrySnapshot {
                    messages_json: Some(
                        r#"[{"id":"legacy-1","message":"[Migrated] from registry","timestamp":"2026-01-01T10:00:00Z"}]"#
                            .to_owned(),
                    ),
                    windows_toast_reminder: Some("true".to_owned()),
                    ..Default::default()
                }))
            }),
        );

        let first = store.load().unwrap();
        assert_eq!(reader_calls.load(Ordering::SeqCst), 1);
        assert_eq!(first.messages_oldest_first.len(), 1);
        assert_eq!(first.messages_oldest_first[0].id, "legacy-1");
        assert!(first.persistent_windows_toasts);
        assert!(store.history_path().is_file());

        // Subsequent loads read history.json and never re-import from legacy registry.
        let second = store.load().unwrap();
        assert_eq!(reader_calls.load(Ordering::SeqCst), 1);
        assert_eq!(second.messages_oldest_first.len(), 1);

        // Fresh store pointed at existing history.json never touches the legacy reader.
        let reader_calls_existing = Arc::new(AtomicUsize::new(0));
        let calls_existing_ref = Arc::clone(&reader_calls_existing);
        let store2 = HistoryStore::for_root_with_legacy_reader(
            tmp.path(),
            settings,
            Arc::new(move || {
                calls_existing_ref.fetch_add(1, Ordering::SeqCst);
                Ok(None)
            }),
        );
        let reloaded = store2.load().unwrap();
        assert_eq!(reader_calls_existing.load(Ordering::SeqCst), 0);
        assert_eq!(reloaded.messages_oldest_first.len(), 1);
    }
}
