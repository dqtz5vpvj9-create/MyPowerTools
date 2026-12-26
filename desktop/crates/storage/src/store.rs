//! Unified synchronous [`Store`] facade owning all MyPowerTools desktop persistence stores.
//!
//! All methods are intentionally synchronous so async callers (such as `mpt-core`)
//! can execute them inside `spawn_blocking` without runtime coupling.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::atomic::{
    JsonlReadReport, append_jsonl, atomic_write_json, atomic_write_json_compact,
    preserve_unreadable_copy, read_json, read_jsonl, read_jsonl_lossy, read_tail_lines,
    write_jsonl_atomic,
};
use crate::error::{Result, StorageError};
use crate::events::{MAX_EVENTS_PER_MODULE, ModuleEventRecord, ModuleEventStore};
use crate::history::{
    CommandHistory, HistoryBufferOptions, NotificationCenter, NotificationReadStateSnapshot,
    NotificationReadStateStore, NotificationRecord,
};
use crate::hotkeys::{
    HotkeyOverride, HotkeyStore, HotkeyStoreSnapshot, ShortcutConfiguration, ShortcutDefinitionRef,
    ShortcutEdit,
};
use crate::legacy::{
    LegacyMigrationImportReport, LegacyMigrationOptions, LegacyMigrationPlan,
    import_legacy_profiles_migration, load_notification_history_file,
    plan_legacy_profiles_migration,
};
use crate::logs::{
    DEFAULT_MAX_FILE_BYTES, DEFAULT_MAX_MESSAGE_CHARS, LogContext, LogRecord, LogRetentionPolicy,
    LogRetentionReport, LogRouter,
};
use crate::migration::{
    BackupManifest, BackupOptions, BackupStore, BackupVerification, MigrationReport,
    RollbackOptions, RollbackReport,
};
use crate::modules::{ModuleStateSnapshot, ModuleStateStore};
use crate::paths::RuntimePaths;
use crate::policies::ProcessPolicyStore;
use crate::preferences::{
    AppearanceStore, LabelsSnapshot, LabelsStore, ProductIdNormalizer, ShellPreferences,
    ToolPreferences, ToolPreferencesStore,
};
use crate::settings::{SettingsPatch, SettingsSnapshotDocument, SettingsStore};

/// Configuration options for [`Store::with_options`].
pub struct StoreOptions {
    /// Optional allowlist of initially enabled modules when `modules.enabled.json` does not exist.
    pub initial_enabled_modules: Option<Vec<String>>,
    /// Optional product ID canonicalizer for favorites and recent tools.
    pub tool_product_id_normalizer: Option<ProductIdNormalizer>,
    /// Maximum log message length in UTF-16 code units.
    pub log_max_message_chars: usize,
    /// Maximum active log file size before rotation.
    pub log_max_file_bytes: u64,
    /// Number of rotated log backups retained per module.
    pub log_max_rotated_files: usize,
    /// Maximum events retained per module JSONL history file.
    pub max_events_per_module: usize,
    /// Retention limits for in-memory command history.
    pub command_history_options: HistoryBufferOptions,
    /// Retention limits for in-memory notification history.
    pub notification_history_options: HistoryBufferOptions,
    /// Maximum IDs persisted in `notification-read-state.json`.
    pub notification_read_state_max_entries: usize,
}

impl Default for StoreOptions {
    fn default() -> Self {
        Self {
            initial_enabled_modules: None,
            tool_product_id_normalizer: None,
            log_max_message_chars: DEFAULT_MAX_MESSAGE_CHARS,
            log_max_file_bytes: DEFAULT_MAX_FILE_BYTES,
            log_max_rotated_files: 1,
            max_events_per_module: MAX_EVENTS_PER_MODULE,
            command_history_options: HistoryBufferOptions::command_defaults(),
            notification_history_options: HistoryBufferOptions::notification_defaults(),
            notification_read_state_max_entries: 10_000,
        }
    }
}

/// Thread-safe synchronous persistence hub rooted at a single data directory.
///
/// Constructing [`Store::new`] performs no filesystem I/O; directories are created
/// lazily on write or eagerly via [`Store::ensure_dirs`].
pub struct Store {
    paths: RuntimePaths,
    settings: SettingsStore,
    modules: ModuleStateStore,
    hotkeys: HotkeyStore,
    tool_preferences: ToolPreferencesStore,
    appearance: AppearanceStore,
    labels: LabelsStore,
    process_policies: ProcessPolicyStore,
    module_events: ModuleEventStore,
    logs: LogRouter,
    notification_read_state: NotificationReadStateStore,
    command_history: CommandHistory,
    notifications: NotificationCenter,
    backups: BackupStore,
}

impl Store {
    /// Create a [`Store`] rooted at `root` with `.NET`-compatible defaults.
    pub fn new(root: PathBuf) -> Self {
        Self::with_options(root, StoreOptions::default()).expect("default store options are valid")
    }

    /// Create a [`Store`] with explicit customization options.
    pub fn with_options(root: PathBuf, options: StoreOptions) -> Result<Self> {
        let paths = RuntimePaths::new(root);
        let logs = LogRouter::with_limits(
            paths.logs.clone(),
            options.log_max_message_chars,
            options.log_max_file_bytes,
            options.log_max_rotated_files,
        )?;
        let command_history = CommandHistory::with_options(options.command_history_options)?;
        let notifications = NotificationCenter::with_options(options.notification_history_options)?;
        let normalizer = options
            .tool_product_id_normalizer
            .unwrap_or_else(|| Box::new(|id| id.to_owned()));
        let tool_preferences =
            ToolPreferencesStore::with_path(paths.tool_preferences_path(), normalizer);
        let notification_read_state = NotificationReadStateStore::with_path(
            paths.notification_read_state_path(),
            options.notification_read_state_max_entries,
        );

        Ok(Self {
            settings: SettingsStore::new(paths.settings.clone()),
            modules: ModuleStateStore::new(&paths.state, options.initial_enabled_modules),
            hotkeys: HotkeyStore::new(&paths.state),
            tool_preferences,
            appearance: AppearanceStore::new(&paths.state),
            labels: LabelsStore::new(&paths.state),
            process_policies: ProcessPolicyStore::new(&paths.state),
            module_events: ModuleEventStore::with_limit(&paths.state, options.max_events_per_module),
            logs,
            notification_read_state,
            command_history,
            notifications,
            backups: BackupStore::new(paths.clone()),
            paths,
        })
    }

    /// Return the resolved directory layout.
    pub fn paths(&self) -> &RuntimePaths {
        &self.paths
    }

    /// Eagerly create `root`, `settings`, `logs`, `state`, and `packages`.
    pub fn ensure_dirs(&self) -> Result<()> {
        self.paths.ensure_dirs()
    }

    /// Clear all cached in-memory state so subsequent reads reload from disk.
    pub fn invalidate_caches(&self) {
        self.settings.clear_cache();
        self.modules.clear_cache();
        self.hotkeys.clear_cache();
        self.tool_preferences.clear_cache();
        self.appearance.clear_cache();
        self.labels.clear_cache();
        self.process_policies.clear_cache();
        self.module_events.clear_cache();
        self.notification_read_state.clear_cache();
    }

    // --- Typed store accessors ---

    pub fn settings(&self) -> &SettingsStore {
        &self.settings
    }

    pub fn modules(&self) -> &ModuleStateStore {
        &self.modules
    }

    pub fn hotkeys(&self) -> &HotkeyStore {
        &self.hotkeys
    }

    pub fn tool_preferences(&self) -> &ToolPreferencesStore {
        &self.tool_preferences
    }

    pub fn appearance(&self) -> &AppearanceStore {
        &self.appearance
    }

    pub fn labels(&self) -> &LabelsStore {
        &self.labels
    }

    pub fn process_policies(&self) -> &ProcessPolicyStore {
        &self.process_policies
    }

    pub fn module_events(&self) -> &ModuleEventStore {
        &self.module_events
    }

    pub fn logs(&self) -> &LogRouter {
        &self.logs
    }

    pub fn notification_read_state(&self) -> &NotificationReadStateStore {
        &self.notification_read_state
    }

    pub fn command_history(&self) -> &CommandHistory {
        &self.command_history
    }

    pub fn notifications(&self) -> &NotificationCenter {
        &self.notifications
    }

    pub fn backups(&self) -> &BackupStore {
        &self.backups
    }

    // --- Generic JSON / JSONL helpers ---

    /// Read and deserialize a JSON file relative to `root` (or absolute).
    pub fn read_json<T: DeserializeOwned>(&self, path: &Path) -> Result<Option<T>> {
        let resolved = self.paths.resolve_path(path)?;
        read_json(&resolved)
    }

    /// Read a JSON file into a dynamic [`serde_json::Value`].
    pub fn read_json_value(&self, path: &Path) -> Result<Option<Value>> {
        self.read_json(path)
    }

    /// Write pretty-printed JSON atomically to a path relative to `root` (or absolute).
    pub fn write_json<T: Serialize + ?Sized>(&self, path: &Path, value: &T) -> Result<()> {
        let resolved = self.paths.resolve_path(path)?;
        atomic_write_json(&resolved, value)
    }

    /// Write compact JSON atomically to a path relative to `root` (or absolute).
    pub fn write_json_compact<T: Serialize + ?Sized>(&self, path: &Path, value: &T) -> Result<()> {
        let resolved = self.paths.resolve_path(path)?;
        atomic_write_json_compact(&resolved, value)
    }

    /// Strictly read all non-blank records from a JSONL file.
    pub fn read_jsonl<T: DeserializeOwned>(&self, path: &Path) -> Result<Vec<T>> {
        let resolved = self.paths.resolve_path(path)?;
        read_jsonl(&resolved)
    }

    /// Read valid records from a JSONL file while reporting malformed line numbers.
    pub fn read_jsonl_lossy<T: DeserializeOwned>(&self, path: &Path) -> Result<JsonlReadReport<T>> {
        let resolved = self.paths.resolve_path(path)?;
        read_jsonl_lossy(&resolved)
    }

    /// Append a compact JSON line to a JSONL file.
    pub fn append_jsonl<T: Serialize + ?Sized>(&self, path: &Path, value: &T) -> Result<()> {
        let resolved = self.paths.resolve_path(path)?;
        append_jsonl(&resolved, value)
    }

    /// Atomically replace a JSONL file with `items`.
    pub fn write_jsonl<T: Serialize>(&self, path: &Path, items: &[T]) -> Result<()> {
        let resolved = self.paths.resolve_path(path)?;
        write_jsonl_atomic(&resolved, items)
    }

    /// Read up to the last `limit` lines from a file via reverse-scan seeking.
    pub fn tail_lines(&self, path: &Path, limit: usize) -> Result<Vec<String>> {
        let resolved = self.paths.resolve_path(path)?;
        read_tail_lines(&resolved, limit)
    }

    /// Copy an unreadable/corrupt file to `{name}.unreadable-{hex32}` without altering it.
    pub fn preserve_corrupt_file(&self, path: &Path) -> Result<Option<PathBuf>> {
        let resolved = self.paths.resolve_path(path)?;
        preserve_unreadable_copy(&resolved)
    }

    // --- Convenience typed APIs ---

    pub fn get_settings(&self, module_id: &str) -> Result<SettingsSnapshotDocument> {
        self.settings.get(module_id)
    }

    pub fn update_settings(&self, patch: SettingsPatch) -> Result<SettingsSnapshotDocument> {
        self.settings.update(patch)
    }

    pub fn rollback_settings(&self, module_id: &str) -> Result<SettingsSnapshotDocument> {
        self.settings.rollback(module_id)
    }

    pub fn export_settings(&self, destination_dir: &Path) -> Result<PathBuf> {
        self.settings.export(destination_dir)
    }

    pub fn import_settings(&self, source_path: &Path) -> Result<Vec<SettingsSnapshotDocument>> {
        self.settings.import(source_path)
    }

    pub fn is_module_enabled(&self, module_id: &str) -> Result<bool> {
        self.modules.is_enabled(module_id)
    }

    pub fn disabled_modules(&self) -> Result<Vec<String>> {
        self.modules.disabled_modules()
    }

    pub fn set_module_enabled(&self, module_id: &str, enabled: bool) -> Result<ModuleStateSnapshot> {
        self.modules.set_module_enabled(module_id, enabled)
    }

    pub fn get_hotkey(&self, module_id: &str, hotkey_id: &str) -> Result<Option<HotkeyOverride>> {
        self.hotkeys.get(module_id, hotkey_id)
    }

    pub fn set_hotkey(
        &self,
        module_id: &str,
        hotkey_id: &str,
        gesture: &str,
        disabled: bool,
        command_args_json: &str,
    ) -> Result<HotkeyStoreSnapshot> {
        self.hotkeys
            .set(module_id, hotkey_id, gesture, disabled, command_args_json)
    }

    pub fn reset_hotkey(&self, module_id: &str, hotkey_id: &str) -> Result<HotkeyStoreSnapshot> {
        self.hotkeys.reset(module_id, hotkey_id)
    }

    pub fn read_shortcuts(&self) -> Result<ShortcutConfiguration> {
        self.hotkeys.read_shortcuts()
    }

    pub fn update_shortcuts(
        &self,
        expected_revision: u64,
        edits: &[ShortcutEdit],
        definitions: &[ShortcutDefinitionRef],
    ) -> Result<ShortcutConfiguration> {
        self.hotkeys
            .update_shortcuts(expected_revision, edits, definitions)
    }

    pub fn tool_preferences_snapshot(&self) -> ToolPreferences {
        self.tool_preferences.current()
    }

    pub fn set_favorite_tool(&self, tool_id: &str, favorite: bool) -> Result<ToolPreferences> {
        self.tool_preferences.set_favorite(tool_id, favorite)
    }

    pub fn record_tool_opened(&self, tool_id: &str) -> Result<ToolPreferences> {
        self.tool_preferences.record_opened(tool_id)
    }

    pub fn theme(&self) -> String {
        self.appearance.current_theme()
    }

    pub fn set_theme(&self, theme: &str) -> Result<ShellPreferences> {
        self.appearance.set_theme(theme)
    }

    pub fn ui_scale(&self) -> String {
        self.appearance.current_ui_scale()
    }

    pub fn set_ui_scale(&self, scale: &str) -> Result<ShellPreferences> {
        self.appearance.set_ui_scale(scale)
    }

    pub fn get_label(&self, key: &str) -> Option<String> {
        self.labels.get(key)
    }

    pub fn set_label(&self, key: &str, label: &str) -> Result<LabelsSnapshot> {
        self.labels.set(key, label)
    }

    pub fn remove_label(&self, key: &str) -> Result<LabelsSnapshot> {
        self.labels.remove(key)
    }

    pub fn list_labels(&self) -> BTreeMap<String, String> {
        self.labels.list()
    }

    pub fn is_notification_read(&self, notification_id: &str, timestamp: Option<&str>) -> bool {
        self.notification_read_state
            .is_read(notification_id, timestamp)
    }

    pub fn set_notification_read_state(
        &self,
        notification_id: &str,
        is_read: bool,
    ) -> Result<NotificationReadStateSnapshot> {
        let snap = self
            .notification_read_state
            .set_read_state(notification_id, is_read)?;
        let _ = self.notifications.set_read_state(notification_id, is_read);
        Ok(snap)
    }

    /// Strictly load persisted notification records from `state/notification-history.jsonl`
    /// (for example after importing a legacy notification archive).
    pub fn load_notification_history(&self) -> Result<Vec<NotificationRecord>> {
        load_notification_history_file(&self.paths.notification_history_path())
    }

    /// Hydrate the in-memory [`NotificationCenter`] from `state/notification-history.jsonl`,
    /// applying explicit overrides from `state/notification-read-state.json` without
    /// clobbering persisted `is_read` flags when no override exists.
    pub fn hydrate_notifications(&self) -> Result<usize> {
        let records = self.load_notification_history()?;
        let count = records.len();
        for record in records {
            let is_read = self
                .notification_read_state
                .read_override(&record.id, Some(&record.time))
                .unwrap_or(record.is_read);
            self.notifications.publish_with_id_and_time(
                &record.id,
                &record.time,
                &record.module_id,
                &record.level,
                &record.title,
                &record.body,
                is_read,
            );
        }
        Ok(count)
    }

    pub fn record_module_event(&self, event: &ModuleEventRecord) -> Result<()> {
        self.module_events.record(event)
    }

    pub fn append_log(
        &self,
        package_id: &str,
        module_id: &str,
        level: &str,
        message: &str,
        context: LogContext<'_>,
    ) -> Result<LogRecord> {
        self.logs
            .append(package_id, module_id, level, message, context)
    }

    pub fn tail_logs(&self, module_id: &str, limit: usize) -> Result<Vec<LogRecord>> {
        self.logs.tail(module_id, limit)
    }

    pub fn prune_logs(
        &self,
        policy: &LogRetentionPolicy,
        now: std::time::SystemTime,
    ) -> Result<LogRetentionReport> {
        self.logs.prune_logs(policy, now)
    }

    pub fn create_backup(&self, label: &str, options: &BackupOptions) -> Result<BackupManifest> {
        self.backups.create_backup(label, options)
    }

    pub fn list_backups(&self) -> Result<Vec<BackupManifest>> {
        self.backups.list_backups()
    }

    pub fn verify_backup(&self, backup_id: &str) -> Result<BackupVerification> {
        self.backups.verify_backup(backup_id)
    }

    /// Roll back to `backup_id` and invalidate all in-memory caches so subsequent
    /// reads observe the restored files immediately.
    pub fn rollback_to_backup(
        &self,
        backup_id: &str,
        options: &RollbackOptions,
    ) -> Result<RollbackReport> {
        let report = self.backups.rollback_to_backup(backup_id, options)?;
        self.invalidate_caches();
        Ok(report)
    }

    pub fn prune_backups(&self, keep_latest: usize) -> Result<Vec<String>> {
        self.backups.prune_backups(keep_latest)
    }

    /// Produce a read-only migration plan from a single legacy profile root into this store.
    pub fn plan_legacy_migration(
        &self,
        source_root: &Path,
        options: &LegacyMigrationOptions,
    ) -> Result<LegacyMigrationPlan> {
        plan_legacy_profiles_migration(&[source_root.to_path_buf()], &self.paths.root, options)
    }

    /// Produce a read-only migration plan from ordered legacy profile roots (highest priority
    /// first) into this store without touching disk.
    pub fn plan_legacy_profiles_migration(
        &self,
        source_roots: &[PathBuf],
        options: &LegacyMigrationOptions,
    ) -> Result<LegacyMigrationPlan> {
        plan_legacy_profiles_migration(source_roots, &self.paths.root, options)
    }

    /// Idempotently import legacy state from a single profile root into this store with
    /// verified backup, post-write SHA-256 checks, automatic rollback on failure, and
    /// immediate cache invalidation.
    pub fn import_legacy_migration(
        &self,
        source_root: &Path,
        options: &LegacyMigrationOptions,
    ) -> Result<LegacyMigrationImportReport> {
        self.import_legacy_profiles_migration(&[source_root.to_path_buf()], options)
    }

    /// Idempotently import legacy state from ordered profile roots (highest priority first)
    /// into this store with verified backup, automatic rollback on failure, and immediate
    /// cache invalidation.
    pub fn import_legacy_profiles_migration(
        &self,
        source_roots: &[PathBuf],
        options: &LegacyMigrationOptions,
    ) -> Result<LegacyMigrationImportReport> {
        let result = import_legacy_profiles_migration(source_roots, &self.paths.root, options);
        match &result {
            Ok(report) if report.applied => self.invalidate_caches(),
            Err(StorageError::Migration {
                rolled_back: true, ..
            }) => self.invalidate_caches(),
            _ => {}
        }
        result
    }

    /// Create a pre-migration backup, run `migrate_fn`, and automatically roll back
    /// (and invalidate caches) if `migrate_fn` returns `Err`.
    pub fn run_migration<F>(&self, label: &str, migrate_fn: F) -> Result<MigrationReport>
    where
        F: FnOnce(&Self) -> Result<()>,
    {
        let backup = self
            .backups
            .create_backup(label, &BackupOptions::default())?;
        match migrate_fn(self) {
            Ok(()) => Ok(MigrationReport {
                backup_id: backup.backup_id,
                label: backup.label,
            }),
            Err(err) => {
                let rollback_opts = RollbackOptions {
                    create_safety_backup: false,
                    remove_extra_files: true,
                    preserve_unreadable_files: true,
                };
                let rolled_back = self
                    .rollback_to_backup(&backup.backup_id, &rollback_opts)
                    .is_ok();
                Err(StorageError::Migration {
                    backup_id: backup.backup_id,
                    rolled_back,
                    message: err.to_string(),
                })
            }
        }
    }
}
