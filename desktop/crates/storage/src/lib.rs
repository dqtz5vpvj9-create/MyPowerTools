//! Synchronous, compatibility-preserving desktop runtime persistence for MyPowerTools.
//!
//! This crate reimplements the persistence layer from `src/MyPowerTools.Runtime` plus
//! `ShellToolPreferencesStore` and `ShellAppearanceService` with no workspace crate
//! dependencies and no async runtime coupling so callers (e.g., core) can run operations
//! via `spawn_blocking`.
//!
//! Key guarantees:
//! - Compatibility with existing `.NET` PascalCase/camelCase JSON and JSONL wire formats.
//! - Unknown fields are preserved across read-modify-write cycles.
//! - Atomic same-directory replacement (`ReplaceFileW` on Windows, `rename` + `fsync` on Unix).
//! - Corrupt files are left untouched and copied to `.unreadable-<hex32>` before replacement.
//! - Per-module settings optimistic concurrency (`MPT_SETTINGS_CONFLICT`), `.bak` rollback,
//!   and SHA-256 verified migration backups with automatic rollback.
//!
//! # Integration Example
//!
//! ```no_run
//! use std::time::SystemTime;
//! use mpt_storage::{
//!     LogContext, LogRetentionPolicy, SettingsPatch, StorageError, Store,
//! };
//! use serde_json::{Map, Value};
//!
//! # fn main() -> mpt_storage::Result<()> {
//! let root = std::env::temp_dir().join("mpt-storage-doc-example");
//! // In async code, wrap calls to `Store` in `spawn_blocking`.
//! let store = Store::new(root.clone());
//! store.ensure_dirs()?;
//!
//! // Versioned settings with optimistic concurrency conflict detection.
//! let current = store.get_settings("paste-image")?;
//! let mut patch = Map::new();
//! patch.insert("uploadTarget".to_string(), Value::String("lan".to_string()));
//! let updated = store.update_settings(SettingsPatch::new(
//!     "paste-image",
//!     current.revision,
//!     patch,
//! ))?;
//! assert_eq!(updated.revision, current.revision + 1);
//!
//! // A stale revision returns MPT_SETTINGS_CONFLICT without touching disk.
//! let conflict = store.update_settings(SettingsPatch::new("paste-image", 0, Map::new()));
//! assert!(matches!(conflict, Err(StorageError::SettingsConflict { .. })));
//!
//! // Modules, hotkeys, favorites, recent tools, theme, labels, and notification read state.
//! store.set_module_enabled("paste-image", true)?;
//! store.set_hotkey("paste-image", "upload", "Ctrl+Shift+V", false, "{}")?;
//! store.set_favorite_tool("paste-image", true)?;
//! store.record_tool_opened("paste-image")?;
//! store.set_theme("dark")?;
//! store.set_label("paste-image", "Paste Image")?;
//! store.set_notification_read_state("notif-1", true)?;
//!
//! // Redacted JSONL logging and retention pruning.
//! store.append_log(
//!     "pkg.paste-image",
//!     "paste-image",
//!     "info",
//!     "connected token=supersecret",
//!     LogContext::default(),
//! )?;
//! let _report = store.prune_logs(&LogRetentionPolicy::default(), SystemTime::now())?;
//!
//! // Transactional migration with automatic rollback on failure.
//! let _migration = store.run_migration("v1-to-v2", |s| {
//!     s.write_json(std::path::Path::new("state/custom-meta.json"), &serde_json::json!({ "v": 2 }))
//! })?;
//!
//! // Read-only legacy migration plan + idempotent import with verified backup/rollback.
//! let legacy_root = std::env::temp_dir().join("mpt-legacy-profile-example");
//! let migration_opts = mpt_storage::LegacyMigrationOptions {
//!     conflict_policy: mpt_storage::LegacyConflictPolicy::MergePreferTarget,
//!     product_id_normalizer: Some(Box::new(mpt_storage::canonical_tool_product_id)),
//!     ..mpt_storage::LegacyMigrationOptions::default()
//! };
//! let plan = store.plan_legacy_migration(&legacy_root, &migration_opts)?;
//! if plan.has_changes() {
//!     let report = store.import_legacy_migration(&legacy_root, &migration_opts)?;
//!     assert!(report.backup_verified && report.post_write_verified);
//!     if let Some(backup_id) = report.backup_id.as_deref() {
//!         assert!(store.verify_backup(backup_id)?.valid);
//!     }
//!     let _hydrated = store.hydrate_notifications()?;
//! }
//!
//! // Clearing in-memory notifications does not count as eviction.
//! let _cleared = store.notifications().clear();
//!
//! # let _ = std::fs::remove_dir_all(&root);
//! # Ok(())
//! # }
//! ```

pub mod atomic;
pub mod error;
pub mod events;
pub mod history;
pub mod hotkeys;
pub mod legacy;
pub mod logs;
pub mod migration;
pub mod modules;
pub mod paths;
pub mod policies;
pub mod preferences;
pub mod redactor;
pub mod settings;
mod sha256;
pub mod store;
pub mod timestamp;

pub use atomic::{
    JsonlReadReport, append_jsonl, atomic_write_bytes, atomic_write_json,
    atomic_write_json_compact, atomic_write_str, preserve_unreadable_copy, read_json, read_jsonl,
    read_jsonl_lossy, read_tail_lines, read_tail_lines_from_file, read_text_utf8_strip_bom,
    write_jsonl_atomic,
};
pub use error::{
    ERROR_CODE_NOT_FOUND, ERROR_CODE_SETTINGS_CONFLICT, ERROR_CODE_VALIDATION_FAILED, Result,
    StorageError,
};
pub use events::{MAX_EVENTS_PER_MODULE, ModuleEventRecord, ModuleEventStore};
pub use history::{
    BoundedHistoryBuffer, CommandHistory, CommandHistoryQuery, CommandHistoryRecord,
    HistoryBufferOptions, HistoryBufferStats, NotificationCenter, NotificationQuery,
    NotificationReadStateSnapshot, NotificationReadStateStore, NotificationReadStateUpdate,
    NotificationRecord, RECORD_OVERHEAD_BYTES, fit_text, utf16_bytes,
};
pub use hotkeys::{
    HotkeyOverride, HotkeyStore, HotkeyStoreSnapshot, KeyboardShortcutGesture, MOD_ALT,
    MOD_CONTROL, MOD_SHIFT, MOD_WIN, SHORTCUTS_SETTINGS_MODULE_ID, ShortcutBinding,
    ShortcutConfiguration, ShortcutDefinitionRef, ShortcutEdit, ShortcutOverride,
    legacy_shortcut_id, normalize_gesture, parse_gesture,
};
pub use legacy::{
    LEGACY_MIGRATION_SCHEMA_VERSION, LegacyArtifactKind, LegacyConflictPolicy,
    LegacyExcludedEntry, LegacyMigrationAction, LegacyMigrationImportReport, LegacyMigrationItem,
    LegacyMigrationMarker, LegacyMigrationOptions, LegacyMigrationPlan, LegacyMigrationSummary,
    LegacyShortcutVersion, import_legacy_migration, import_legacy_profiles_migration,
    legacy_profile_candidates_with, plan_legacy_migration, plan_legacy_profiles_migration,
};
pub use logs::{
    DEFAULT_MAX_FILE_BYTES, DEFAULT_MAX_MESSAGE_CHARS, LogContext, LogRecord, LogRetentionPolicy,
    LogRetentionReport, LogRouter,
};
pub use migration::{
    BACKUP_MANIFEST_SCHEMA_VERSION, BackupFileEntry, BackupManifest, BackupOptions, BackupStore,
    BackupVerification, MigrationReport, RollbackOptions, RollbackReport,
};
pub use modules::{
    DEFAULT_MODE_ALLOWLIST, DEFAULT_MODE_ENABLED, ModuleStateSnapshot, ModuleStateStore,
};
pub use paths::{RuntimePaths, is_within, safe_file_name, sanitize_log_name, validate_id_segment};
pub use policies::{
    MAX_POLICY_HISTORY_ENTRIES, ProcessPolicyStore, RuntimeProcessPolicyHistoryEntry,
    RuntimeProcessPolicyRecord, RuntimeProcessPolicyResult, RuntimeProcessPolicySnapshot,
};
pub use preferences::{
    AppearanceStore, DARK_THEME, LIGHT_THEME, LabelsSnapshot, LabelsStore, MAX_RECENT_TOOLS,
    ProductIdNormalizer, SYSTEM_THEME, ShellPreferences, ToolPreferences, ToolPreferencesStore,
    UI_SCALE_COMFORTABLE, UI_SCALE_COMPACT, UI_SCALE_LARGE, UI_SCALE_STANDARD,
    canonical_tool_product_id, normalize_theme, normalize_ui_scale, ui_scale_factor,
};
pub use redactor::redact_log_message;
pub use settings::{
    PersistedSettingsSnapshot, SettingsPatch, SettingsSnapshotDocument, SettingsStore,
    SettingsUpdateResult,
};
pub use store::{Store, StoreOptions};
pub use timestamp::{
    format_unix_nanos_compact_utc, format_unix_nanos_rfc3339, normalize_to_utc_rfc3339,
    now_compact_utc, now_unix_nanos, now_utc_rfc3339, parse_rfc3339_to_unix_nanos,
    system_time_to_unix_nanos, unique_hex_id,
};
