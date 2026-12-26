//! Read-only legacy state migration planning and idempotent, backup-verified import.
//!
//! Covers actual legacy `.NET` runner and desktop state layouts (excluding Android):
//! - `settings/{module_id}.settings.json` (`SettingsStore.cs`, PascalCase wire format)
//! - `settings/tool-directories.json` (`ToolDiscoveryConfiguration.cs`)
//! - `state/modules.enabled.json` (`ModuleStateStore.cs`, `"enabled"` and `"allowlist"`)
//! - `state/hotkeys.json` (`HotkeyStore.cs` v1, `HotkeyStore.Shortcuts.cs` v2, and
//!   `ShortcutExport` v1 from `ShortcutCenterViewModel.cs`)
//! - `state/tool-preferences.json` (`ShellToolPreferencesStore.cs`, preserving exact
//!   order of favorites, recents, and any `pinnedToolIds` / `toolOrder` / `pinnedGroups` extras)
//! - `state/shell-preferences.json` (`ShellAppearanceService.cs`, normalized theme + extras)
//! - `state/labels.json` (`mpt-storage` extension; absent in legacy `.NET` runtime)
//! - `state/runtime.process-policies.json` (`RuntimeProcessPolicyStore.cs`)
//! - `state/module-events/cursors.json` and `state/module-events/*.jsonl` (`ModuleEventStore.cs`)
//! - `state/notification-read-state.json` (`mpt-storage` extension) and optional notification
//!   history archives (`notification-history.jsonl`/`.json`, `notifications.jsonl`/`.json`;
//!   legacy `.NET` `NotificationCenter` itself is in-memory only)
//! - `state/dev-source-mappings.json` (`DevSourceSyncService.cs`)
//! - `state/mac-window-memory` and `state/mac-exit-ui-on-close` (`MacMemoryPreference.cs`)
//! - `state/modules/{module_id}/data/**` (excluding `cache/`, e.g. ScreenEase profiles)
//! - `state/tools/{tool_id}/**` (external SDK tool data directories)
//! - `custom-tools/**` (user custom tools / quick web panels)
//!
//! Explicitly excluded (never read into target state):
//! - Android host/platform storage
//! - Auth tokens (`state/hostcontrol.token`, `state/*.token`)
//! - Rebuildable caches (`state/shell-home-tools.v1.pb`, `state/surface-shadow/`,
//!   `state/modules/*/cache/`)
//! - Ephemeral runtime state (`state/units/`, `ota-state/`, `logs/`, `state/backups/`)
//! - Transient/corrupt artifacts (`*.tmp`, `*.unreadable-*`, `*.settings.json.bak`)
//! - Symlinks (never followed)

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::atomic::{atomic_write_bytes, atomic_write_json, read_text_utf8_strip_bom};
use crate::error::{Result, StorageError};
use crate::events::{MAX_EVENTS_PER_MODULE, ModuleEventRecord};
use crate::history::{
    NotificationReadStateSnapshot, NotificationRecord, RECORD_OVERHEAD_BYTES, utf16_bytes,
};
use crate::hotkeys::{
    HotkeyOverride, HotkeyStoreSnapshot, ShortcutBinding, ShortcutOverride, legacy_shortcut_id,
    normalize_gesture,
};
use crate::migration::{BackupOptions, BackupStore, RollbackOptions};
use crate::modules::{DEFAULT_MODE_ALLOWLIST, DEFAULT_MODE_ENABLED, ModuleStateSnapshot};
use crate::paths::{RuntimePaths, is_within, safe_file_name, validate_id_segment};
use crate::policies::{
    MAX_POLICY_HISTORY_ENTRIES, RuntimeProcessPolicyHistoryEntry, RuntimeProcessPolicyRecord,
    RuntimeProcessPolicySnapshot,
};
use crate::preferences::{
    LabelsSnapshot, MAX_RECENT_TOOLS, ProductIdNormalizer, ShellPreferences, ToolPreferences,
    normalize_theme,
};
use crate::redactor::redact_log_message;
use crate::settings::{PersistedSettingsSnapshot, SettingsSnapshotDocument};
use crate::sha256::sha256_hex;
use crate::timestamp::{
    CiString, cmp_ignore_case, eq_ignore_case, normalize_to_utc_rfc3339, now_utc_rfc3339,
    parse_rfc3339_to_unix_nanos,
};

/// Schema version written into [`LegacyMigrationPlan`] and `state/legacy-migration-state.json`.
pub const LEGACY_MIGRATION_SCHEMA_VERSION: u32 = 1;
const DEFAULT_MAX_NOTIFICATION_HISTORY_ENTRIES: usize = 2048;
const DEFAULT_MAX_NOTIFICATION_READ_STATE_IDS: usize = 10_000;
const LEGACY_MIGRATION_MARKER_NAME: &str = "legacy-migration-state.json";
const TOOL_ID_ARRAY_EXTRAS: &[&str] = &["pinnedToolIds", "pinnedTools", "toolOrder", "toolsOrder"];
const GROUP_ARRAY_EXTRAS: &[&str] = &["pinnedGroups"];
const NOTIFICATION_HISTORY_CANDIDATES: &[&str] = &[
    "notification-history.jsonl",
    "notification-history.json",
    "notifications.jsonl",
    "notifications.json",
];

/// Conflict handling when a target artifact already exists with different content.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LegacyConflictPolicy {
    /// Leave existing target state untouched (default; safest).
    #[default]
    KeepTarget,
    /// Conservatively merge disjoint entries, keeping target values on collision and
    /// preserving order for lists such as favorites, recents, tool order, and pinned tools.
    MergePreferTarget,
    /// Replace destination artifacts with migrated legacy state after backup verification.
    OverwriteWithLegacy,
}

/// Logical category of an artifact discovered during legacy migration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LegacyArtifactKind {
    ModuleSettings,
    ToolDirectories,
    ModuleStates,
    Shortcuts,
    ToolPreferences,
    ShellPreferences,
    Labels,
    ProcessPolicies,
    ModuleEventCursors,
    ModuleEventHistory,
    NotificationReadState,
    NotificationHistory,
    DevSourceMappings,
    MacMemoryPreference,
    MacExitOnClosePreference,
    ModuleData,
    ToolData,
    CustomTool,
}

/// Detected schema version of a legacy shortcut configuration or export.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LegacyShortcutVersion {
    /// `HotkeyStore.cs` v1 (`Overrides` only; no `Shortcuts` array).
    HotkeysV1,
    /// `HotkeyStore.Shortcuts.cs` v2 (`Overrides` plus `Shortcuts` array / bindings).
    HotkeysV2,
    /// `ShortcutCenterViewModel.cs` export document (`schemaVersion: 1`, `overrides`).
    ShortcutExportV1,
}

/// Planned action for a single legacy artifact.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LegacyMigrationAction {
    /// Target file does not exist; it will be created.
    Create,
    /// Target file exists and will be merged with legacy data.
    Merge,
    /// Target file exists and will be replaced with legacy data.
    Replace,
    /// Target already matches the planned result (idempotent no-op).
    SkipUnchanged,
    /// Target exists with different content and is preserved under [`LegacyConflictPolicy::KeepTarget`].
    SkipConflict,
    /// Source artifact is invalid, corrupt, or unsafe; skipped without altering source.
    SkipInvalid,
}

/// Options controlling read-only planning and transactional import of legacy state.
pub struct LegacyMigrationOptions {
    pub conflict_policy: LegacyConflictPolicy,
    pub product_id_normalizer: Option<ProductIdNormalizer>,
    pub include_module_settings: bool,
    pub include_tool_directories: bool,
    pub include_module_states: bool,
    pub include_shortcuts: bool,
    pub include_tool_preferences: bool,
    pub include_shell_preferences: bool,
    pub include_labels: bool,
    pub include_process_policies: bool,
    pub include_module_events: bool,
    pub include_notifications: bool,
    pub include_dev_source_mappings: bool,
    pub include_mac_preferences: bool,
    pub include_module_data: bool,
    pub include_tool_data: bool,
    pub include_custom_tools: bool,
    pub max_events_per_module: usize,
    pub max_notification_read_state_ids: usize,
    pub max_notification_history_entries: usize,
    /// Optional standalone `ShortcutExport` JSON file to include.
    pub shortcut_export_path: Option<PathBuf>,
    /// Optional standalone notification history JSON or JSONL file to include.
    pub notification_history_path: Option<PathBuf>,
    /// Optional label applied to the pre-import verified backup snapshot.
    pub backup_label: Option<String>,
    /// Verify the pre-import backup SHA-256 manifest before modifying target files (default `true`).
    pub verify_backup_before_apply: bool,
    /// Re-read and verify every written target file's SHA-256 digest after import (default `true`).
    pub verify_written_files: bool,
}

impl Default for LegacyMigrationOptions {
    fn default() -> Self {
        Self {
            conflict_policy: LegacyConflictPolicy::KeepTarget,
            product_id_normalizer: None,
            include_module_settings: true,
            include_tool_directories: true,
            include_module_states: true,
            include_shortcuts: true,
            include_tool_preferences: true,
            include_shell_preferences: true,
            include_labels: true,
            include_process_policies: true,
            include_module_events: true,
            include_notifications: true,
            include_dev_source_mappings: true,
            include_mac_preferences: true,
            include_module_data: true,
            include_tool_data: true,
            include_custom_tools: true,
            max_events_per_module: MAX_EVENTS_PER_MODULE,
            max_notification_read_state_ids: DEFAULT_MAX_NOTIFICATION_READ_STATE_IDS,
            max_notification_history_entries: DEFAULT_MAX_NOTIFICATION_HISTORY_ENTRIES,
            shortcut_export_path: None,
            notification_history_path: None,
            backup_label: None,
            verify_backup_before_apply: true,
            verify_written_files: true,
        }
    }
}

/// One artifact entry inside a [`LegacyMigrationPlan`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LegacyMigrationItem {
    pub kind: LegacyArtifactKind,
    pub relative_path: String,
    pub source_paths: Vec<PathBuf>,
    pub action: LegacyMigrationAction,
    pub reason: String,
    pub source_sha256: Option<String>,
    pub target_sha256: Option<String>,
    pub shortcut_version: Option<LegacyShortcutVersion>,
    pub item_count: Option<usize>,
    pub warnings: Vec<String>,
}

/// An entry observed inside a scanned source root that was intentionally excluded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LegacyExcludedEntry {
    pub source_path: PathBuf,
    pub relative_path: String,
    pub reason: String,
}

/// Aggregate counts for a [`LegacyMigrationPlan`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LegacyMigrationSummary {
    pub total_items: usize,
    pub create_count: usize,
    pub merge_count: usize,
    pub replace_count: usize,
    pub skip_unchanged_count: usize,
    pub skip_conflict_count: usize,
    pub skip_invalid_count: usize,
    pub excluded_count: usize,
    pub warning_count: usize,
}

/// Read-only migration plan produced without creating or modifying any files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LegacyMigrationPlan {
    pub schema_version: u32,
    pub source_roots: Vec<PathBuf>,
    pub target_root: PathBuf,
    pub conflict_policy: LegacyConflictPolicy,
    pub source_exists: bool,
    pub items: Vec<LegacyMigrationItem>,
    pub excluded: Vec<LegacyExcludedEntry>,
    pub warnings: Vec<String>,
    pub summary: LegacyMigrationSummary,
}

impl LegacyMigrationPlan {
    /// Return `true` when at least one artifact will be created, merged, or replaced.
    pub fn has_changes(&self) -> bool {
        self.summary.create_count + self.summary.merge_count + self.summary.replace_count > 0
    }

    /// Return `true` when importing this plan would be a complete no-op.
    pub fn is_idempotent_noop(&self) -> bool {
        !self.has_changes()
    }

    /// Filter items matching `kind`.
    pub fn items_for_kind(&self, kind: LegacyArtifactKind) -> Vec<&LegacyMigrationItem> {
        self.items.iter().filter(|item| item.kind == kind).collect()
    }
}

/// Result returned by [`import_legacy_migration`] and [`import_legacy_profiles_migration`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LegacyMigrationImportReport {
    pub plan: LegacyMigrationPlan,
    /// Backup ID created before applying writes, or `None` for an idempotent no-op.
    pub backup_id: Option<String>,
    /// `true` when a pre-import backup was created and passed SHA-256 verification.
    pub backup_verified: bool,
    /// `true` when one or more files were written (`false` on no-op).
    pub applied: bool,
    pub written_paths: Vec<String>,
    pub skipped_paths: Vec<String>,
    /// `true` when every written file passed post-write SHA-256 verification (or nothing was written).
    pub post_write_verified: bool,
    /// Relative path of the migration state ledger when written (`state/legacy-migration-state.json`).
    pub marker_path: Option<String>,
}

/// Metadata written to `state/legacy-migration-state.json` after a non-empty import.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LegacyMigrationMarker {
    pub schema_version: u32,
    pub last_backup_id: String,
    pub imported_at: String,
    pub source_roots: Vec<String>,
    pub conflict_policy: LegacyConflictPolicy,
    pub written_paths: Vec<String>,
    pub excluded_count: usize,
}

/// Pure helper returning candidate desktop/runner legacy `.NET` data roots for `target_os`
/// using the caller-provided environment lookup. Performs no filesystem or real-env access.
/// Android paths are intentionally excluded.
pub fn legacy_profile_candidates_with<F>(target_os: &str, mut env_get: F) -> Vec<PathBuf>
where
    F: FnMut(&str) -> Option<String>,
{
    let mut candidates: Vec<PathBuf> = Vec::new();
    let push_unique = |list: &mut Vec<PathBuf>, path: PathBuf| {
        let candidate_str = path.to_string_lossy();
        let exists = list.iter().any(|existing| {
            let existing_str = existing.to_string_lossy();
            if target_os.eq_ignore_ascii_case("windows") {
                existing_str.eq_ignore_ascii_case(&candidate_str)
            } else {
                existing_str == candidate_str
            }
        });
        if !exists {
            list.push(path);
        }
    };

    if let Some(override_root) = env_get("MPT_DATA_ROOT") {
        let trimmed = override_root.trim();
        if !trimmed.is_empty() {
            push_unique(&mut candidates, PathBuf::from(trimmed));
        }
    }

    match target_os {
        "windows" => {
            if let Some(local) = env_get("LOCALAPPDATA") {
                let trimmed = local.trim();
                if !trimmed.is_empty() {
                    push_unique(&mut candidates, PathBuf::from(trimmed).join("MyPowerTools"));
                }
            }
            if let Some(profile) = env_get("USERPROFILE") {
                let trimmed = profile.trim();
                if !trimmed.is_empty() {
                    push_unique(
                        &mut candidates,
                        PathBuf::from(trimmed)
                            .join("AppData")
                            .join("Local")
                            .join("MyPowerTools"),
                    );
                }
            }
        }
        "macos" => {
            if let Some(home) = env_get("HOME") {
                let trimmed = home.trim();
                if !trimmed.is_empty() {
                    push_unique(
                        &mut candidates,
                        PathBuf::from(trimmed)
                            .join("Library")
                            .join("Application Support")
                            .join("MyPowerTools"),
                    );
                }
            }
        }
        _ => {
            if let Some(xdg) = env_get("XDG_DATA_HOME") {
                let trimmed = xdg.trim();
                if trimmed.starts_with('/') {
                    push_unique(&mut candidates, PathBuf::from(trimmed).join("MyPowerTools"));
                }
            }
            if let Some(home) = env_get("HOME") {
                let trimmed = home.trim();
                if !trimmed.is_empty() {
                    push_unique(
                        &mut candidates,
                        PathBuf::from(trimmed)
                            .join(".local")
                            .join("share")
                            .join("MyPowerTools"),
                    );
                }
            }
        }
    }

    candidates
}

/// Produce a read-only migration plan from a single legacy profile root into `target_root`.
pub fn plan_legacy_migration(
    source_root: &Path,
    target_root: &Path,
    options: &LegacyMigrationOptions,
) -> Result<LegacyMigrationPlan> {
    plan_legacy_profiles_migration(&[source_root.to_path_buf()], target_root, options)
}

/// Produce a read-only migration plan from ordered legacy profile roots (highest priority
/// first) into `target_root`. Performs no writes and creates no directories.
pub fn plan_legacy_profiles_migration(
    source_roots: &[PathBuf],
    target_root: &Path,
    options: &LegacyMigrationOptions,
) -> Result<LegacyMigrationPlan> {
    let (plan, _) = build_plan_and_writes(source_roots, target_root, options)?;
    Ok(plan)
}

/// Idempotently import legacy state from a single profile root into `target_root`,
/// creating and verifying a backup before applying writes and rolling back automatically
/// on any failure.
pub fn import_legacy_migration(
    source_root: &Path,
    target_root: &Path,
    options: &LegacyMigrationOptions,
) -> Result<LegacyMigrationImportReport> {
    import_legacy_profiles_migration(&[source_root.to_path_buf()], target_root, options)
}

/// Idempotently import legacy state from ordered profile roots (highest priority first)
/// into `target_root` with verified backup and automatic rollback on failure.
pub fn import_legacy_profiles_migration(
    source_roots: &[PathBuf],
    target_root: &Path,
    options: &LegacyMigrationOptions,
) -> Result<LegacyMigrationImportReport> {
    let (plan, writes) = build_plan_and_writes(source_roots, target_root, options)?;
    let skipped_paths: Vec<String> = plan
        .items
        .iter()
        .filter(|item| {
            matches!(
                item.action,
                LegacyMigrationAction::SkipUnchanged
                    | LegacyMigrationAction::SkipConflict
                    | LegacyMigrationAction::SkipInvalid
            )
        })
        .map(|item| item.relative_path.clone())
        .collect();

    if !plan.has_changes() {
        return Ok(LegacyMigrationImportReport {
            plan,
            backup_id: None,
            backup_verified: false,
            applied: false,
            written_paths: Vec::new(),
            skipped_paths,
            post_write_verified: true,
            marker_path: None,
        });
    }

    let target_paths = RuntimePaths::new(target_root.to_path_buf());
    target_paths.ensure_dirs()?;
    let backups = BackupStore::new(target_paths.clone());
    let include_custom_tools = options.include_custom_tools
        || writes
            .iter()
            .any(|w| w.relative_path.starts_with("custom-tools/"));
    let backup_label = options
        .backup_label
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("legacy-migration");
    let backup = if include_custom_tools {
        backups.create_backup_with_custom_tools(backup_label, &BackupOptions::default())?
    } else {
        backups.create_backup(backup_label, &BackupOptions::default())?
    };

    let mut backup_verified = false;
    if options.verify_backup_before_apply {
        let verification = backups.verify_backup(&backup.backup_id)?;
        if !verification.valid {
            return Err(StorageError::Migration {
                backup_id: backup.backup_id,
                rolled_back: false,
                message: format!(
                    "pre-import backup failed SHA-256 verification before any writes: {}",
                    verification.issues.join("; ")
                ),
            });
        }
        backup_verified = true;
    }

    let apply_result = apply_planned_writes(&target_paths, &writes, options.verify_written_files);
    let written_paths = match apply_result {
        Ok(paths) => paths,
        Err(err) => {
            let rolled_back = rollback_after_failure(&backups, &backup.backup_id);
            return Err(StorageError::Migration {
                backup_id: backup.backup_id,
                rolled_back,
                message: err.to_string(),
            });
        }
    };

    let marker_rel = format!("state/{LEGACY_MIGRATION_MARKER_NAME}");
    let marker_path = target_paths.legacy_migration_state_path();
    let marker = LegacyMigrationMarker {
        schema_version: LEGACY_MIGRATION_SCHEMA_VERSION,
        last_backup_id: backup.backup_id.clone(),
        imported_at: now_utc_rfc3339(),
        source_roots: plan
            .source_roots
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect(),
        conflict_policy: plan.conflict_policy,
        written_paths: written_paths.clone(),
        excluded_count: plan.excluded.len(),
    };
    if let Err(err) = atomic_write_json(&marker_path, &marker) {
        let rolled_back = rollback_after_failure(&backups, &backup.backup_id);
        return Err(StorageError::Migration {
            backup_id: backup.backup_id,
            rolled_back,
            message: format!("failed to persist migration state marker: {err}"),
        });
    }

    Ok(LegacyMigrationImportReport {
        plan,
        backup_id: Some(backup.backup_id),
        backup_verified,
        applied: true,
        written_paths,
        skipped_paths,
        post_write_verified: options.verify_written_files,
        marker_path: Some(marker_rel),
    })
}

/// Strictly load persisted notification records from `state/notification-history.jsonl`.
/// Returns `Ok(Vec::new())` if the file does not exist.
pub(crate) fn load_notification_history_file(path: &Path) -> Result<Vec<NotificationRecord>> {
    let Some(text) = read_text_utf8_strip_bom(path)? else {
        return Ok(Vec::new());
    };
    let mut records = Vec::new();
    for (idx, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let record: NotificationRecord = serde_json::from_str(line).map_err(|source| {
            StorageError::invalid_data(
                path,
                format!(
                    "notification history parse error on line {}: {source}",
                    idx + 1
                ),
            )
        })?;
        records.push(record);
    }
    Ok(records)
}

fn rollback_after_failure(backups: &BackupStore, backup_id: &str) -> bool {
    let rollback_opts = RollbackOptions {
        create_safety_backup: false,
        remove_extra_files: true,
        preserve_unreadable_files: true,
    };
    backups.rollback_to_backup(backup_id, &rollback_opts).is_ok()
}

enum WritePayload {
    Bytes(Vec<u8>),
    CopyVerified {
        source_path: PathBuf,
        expected_sha256: String,
    },
}

struct PlannedWrite {
    relative_path: String,
    backup_existing_as_bak: bool,
    payload: WritePayload,
    expected_sha256: String,
}

fn apply_planned_writes(
    target_paths: &RuntimePaths,
    writes: &[PlannedWrite],
    verify_written_files: bool,
) -> Result<Vec<String>> {
    let mut written = Vec::with_capacity(writes.len());
    for op in writes {
        let dst = target_paths.resolve_path(Path::new(&op.relative_path))?;
        if op.backup_existing_as_bak && dst.is_file() {
            let existing = fs::read(&dst).map_err(|source| StorageError::io(&dst, source))?;
            let mut bak_name = dst.as_os_str().to_os_string();
            bak_name.push(".bak");
            atomic_write_bytes(Path::new(&bak_name), &existing)?;
        }

        let bytes = match &op.payload {
            WritePayload::Bytes(buf) => buf.clone(),
            WritePayload::CopyVerified {
                source_path,
                expected_sha256,
            } => {
                let meta = fs::symlink_metadata(source_path)
                    .map_err(|source| StorageError::io(source_path, source))?;
                if meta.file_type().is_symlink() || !meta.is_file() {
                    return Err(StorageError::invalid_data(
                        source_path,
                        "source file changed to a symlink or non-regular file during migration.",
                    ));
                }
                let data = fs::read(source_path)
                    .map_err(|source| StorageError::io(source_path, source))?;
                let actual = sha256_hex(&data);
                if actual != *expected_sha256 {
                    return Err(StorageError::invalid_data(
                        source_path,
                        format!(
                            "source file changed during migration (expected sha256 {expected_sha256}, found {actual})."
                        ),
                    ));
                }
                data
            }
        };

        atomic_write_bytes(&dst, &bytes)?;

        if verify_written_files {
            let read_back = fs::read(&dst).map_err(|source| StorageError::io(&dst, source))?;
            let actual_sha = sha256_hex(&read_back);
            if actual_sha != op.expected_sha256 {
                return Err(StorageError::invalid_data(
                    &dst,
                    format!(
                        "post-write SHA-256 verification failed (expected {}, found {actual_sha}).",
                        op.expected_sha256
                    ),
                ));
            }
        }

        written.push(op.relative_path.clone());
    }
    Ok(written)
}

fn build_plan_and_writes(
    source_roots: &[PathBuf],
    target_root: &Path,
    options: &LegacyMigrationOptions,
) -> Result<(LegacyMigrationPlan, Vec<PlannedWrite>)> {
    if source_roots.is_empty()
        && options.shortcut_export_path.is_none()
        && options.notification_history_path.is_none()
    {
        return Err(StorageError::invalid_input(
            "at least one legacy source root or explicit export file is required.",
        ));
    }

    let mut existing_roots: Vec<PathBuf> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    for root in source_roots {
        if root.as_os_str().is_empty() {
            return Err(StorageError::invalid_input(
                "legacy migration source root cannot be empty.",
            ));
        }
        if root.exists() && !root.is_dir() {
            return Err(StorageError::invalid_input(format!(
                "legacy migration source root '{}' is not a directory.",
                root.display()
            )));
        }
        if is_same_or_nested_target(root, target_root) {
            return Err(StorageError::invalid_input(format!(
                "target root '{}' cannot be the same as or nested inside source root '{}'.",
                target_root.display(),
                root.display()
            )));
        }
        if root.is_dir() {
            existing_roots.push(root.clone());
        }
    }

    let explicit_shortcut_exists = options
        .shortcut_export_path
        .as_deref()
        .is_some_and(Path::exists);
    let explicit_notif_exists = options
        .notification_history_path
        .as_deref()
        .is_some_and(Path::exists);
    let source_exists = !existing_roots.is_empty() || explicit_shortcut_exists || explicit_notif_exists;

    if !source_exists {
        if !source_roots.is_empty() {
            warnings.push("No specified legacy profile root exists on disk.".to_string());
        }
        let summary = LegacyMigrationSummary {
            warning_count: warnings.len(),
            ..LegacyMigrationSummary::default()
        };
        return Ok((
            LegacyMigrationPlan {
                schema_version: LEGACY_MIGRATION_SCHEMA_VERSION,
                source_roots: source_roots.to_vec(),
                target_root: target_root.to_path_buf(),
                conflict_policy: options.conflict_policy,
                source_exists: false,
                items: Vec::new(),
                excluded: Vec::new(),
                warnings,
                summary,
            },
            Vec::new(),
        ));
    }

    let target_paths = RuntimePaths::new(target_root.to_path_buf());
    let mut items: Vec<LegacyMigrationItem> = Vec::new();
    let mut writes: Vec<PlannedWrite> = Vec::new();
    let mut excluded: Vec<LegacyExcludedEntry> = Vec::new();

    for root in &existing_roots {
        collect_known_exclusions(root, &mut excluded);
    }

    if options.include_module_settings {
        plan_module_settings(
            &existing_roots,
            &target_paths,
            options,
            &mut items,
            &mut writes,
            &mut excluded,
        );
    }
    if options.include_tool_directories {
        plan_tool_directories(
            &existing_roots,
            &target_paths,
            options,
            &mut items,
            &mut writes,
        );
    }
    if options.include_module_states {
        plan_module_states(
            &existing_roots,
            &target_paths,
            options,
            &mut items,
            &mut writes,
        );
    }
    if options.include_shortcuts {
        plan_shortcuts(
            &existing_roots,
            &target_paths,
            options,
            &mut items,
            &mut writes,
        );
    }
    if options.include_tool_preferences {
        plan_tool_preferences(
            &existing_roots,
            &target_paths,
            options,
            &mut items,
            &mut writes,
        );
    }
    if options.include_shell_preferences {
        plan_shell_preferences(
            &existing_roots,
            &target_paths,
            options,
            &mut items,
            &mut writes,
        );
    }
    if options.include_labels {
        plan_labels(
            &existing_roots,
            &target_paths,
            options,
            &mut items,
            &mut writes,
        );
    }
    if options.include_process_policies {
        plan_process_policies(
            &existing_roots,
            &target_paths,
            options,
            &mut items,
            &mut writes,
        );
    }
    if options.include_module_events {
        plan_module_event_cursors(
            &existing_roots,
            &target_paths,
            options,
            &mut items,
            &mut writes,
        );
        plan_module_event_histories(
            &existing_roots,
            &target_paths,
            options,
            &mut items,
            &mut writes,
            &mut excluded,
        );
    }
    if options.include_notifications {
        plan_notification_read_state(
            &existing_roots,
            &target_paths,
            options,
            &mut items,
            &mut writes,
        );
        plan_notification_history(
            &existing_roots,
            &target_paths,
            options,
            &mut items,
            &mut writes,
        );
    }
    if options.include_dev_source_mappings {
        plan_dev_source_mappings(
            &existing_roots,
            &target_paths,
            options,
            &mut items,
            &mut writes,
        );
    }
    if options.include_mac_preferences {
        plan_mac_bool_preference(
            &existing_roots,
            &target_paths,
            "state/mac-window-memory",
            LegacyArtifactKind::MacMemoryPreference,
            options,
            &mut items,
            &mut writes,
        );
        plan_mac_bool_preference(
            &existing_roots,
            &target_paths,
            "state/mac-exit-ui-on-close",
            LegacyArtifactKind::MacExitOnClosePreference,
            options,
            &mut items,
            &mut writes,
        );
    }
    if options.include_module_data {
        plan_module_data_trees(
            &existing_roots,
            &target_paths,
            options,
            &mut items,
            &mut writes,
            &mut excluded,
        );
    }
    if options.include_tool_data {
        plan_tool_data_trees(
            &existing_roots,
            &target_paths,
            options,
            &mut items,
            &mut writes,
            &mut excluded,
        );
    }
    if options.include_custom_tools {
        plan_custom_tools_trees(
            &existing_roots,
            &target_paths,
            options,
            &mut items,
            &mut writes,
            &mut excluded,
        );
    }

    items.sort_by(|a, b| a.relative_path.cmp(&b.relative_path));
    writes.sort_by(|a, b| a.relative_path.cmp(&b.relative_path));
    excluded.sort_by(|a, b| {
        a.relative_path
            .cmp(&b.relative_path)
            .then_with(|| a.source_path.cmp(&b.source_path))
    });

    let summary = summarize_plan(&items, &excluded, &warnings);
    Ok((
        LegacyMigrationPlan {
            schema_version: LEGACY_MIGRATION_SCHEMA_VERSION,
            source_roots: source_roots.to_vec(),
            target_root: target_root.to_path_buf(),
            conflict_policy: options.conflict_policy,
            source_exists: true,
            items,
            excluded,
            warnings,
            summary,
        },
        writes,
    ))
}

fn summarize_plan(
    items: &[LegacyMigrationItem],
    excluded: &[LegacyExcludedEntry],
    warnings: &[String],
) -> LegacyMigrationSummary {
    let mut summary = LegacyMigrationSummary {
        total_items: items.len(),
        excluded_count: excluded.len(),
        warning_count: warnings.len(),
        ..LegacyMigrationSummary::default()
    };
    for item in items {
        match item.action {
            LegacyMigrationAction::Create => summary.create_count += 1,
            LegacyMigrationAction::Merge => summary.merge_count += 1,
            LegacyMigrationAction::Replace => summary.replace_count += 1,
            LegacyMigrationAction::SkipUnchanged => summary.skip_unchanged_count += 1,
            LegacyMigrationAction::SkipConflict => summary.skip_conflict_count += 1,
            LegacyMigrationAction::SkipInvalid => summary.skip_invalid_count += 1,
        }
        summary.warning_count += item.warnings.len();
    }
    summary
}

fn collect_known_exclusions(root: &Path, excluded: &mut Vec<LegacyExcludedEntry>) {
    let state_dir = root.join("state");
    if state_dir.is_dir() {
        let static_entries = [
            ("state/hostcontrol.token", "runtime auth token excluded"),
            (
                "state/shell-home-tools.v1.pb",
                "rebuildable protobuf UI cache excluded",
            ),
            ("state/surface-shadow", "shadow-copied assembly cache excluded"),
            ("state/units", "runtime ServiceManager PID state excluded"),
            ("state/backups", "backup snapshot directory excluded"),
            (
                "state/legacy-migration-state.json",
                "migration ledger excluded",
            ),
        ];
        for (rel, reason) in static_entries {
            let candidate = root.join(rel);
            if fs::symlink_metadata(&candidate).is_ok() {
                excluded.push(LegacyExcludedEntry {
                    source_path: candidate,
                    relative_path: rel.to_string(),
                    reason: reason.to_string(),
                });
            }
        }
        if let Ok(entries) = fs::read_dir(&state_dir) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                let rel = format!("state/{name}");
                if name.ends_with(".token") && name != "hostcontrol.token" {
                    excluded.push(LegacyExcludedEntry {
                        source_path: entry.path(),
                        relative_path: rel,
                        reason: "runtime auth token excluded".to_string(),
                    });
                } else if name.ends_with(".tmp") {
                    excluded.push(LegacyExcludedEntry {
                        source_path: entry.path(),
                        relative_path: rel,
                        reason: "temporary file skipped".to_string(),
                    });
                } else if name.contains(".unreadable-") {
                    excluded.push(LegacyExcludedEntry {
                        source_path: entry.path(),
                        relative_path: rel,
                        reason: "corrupt-data preservation copy skipped".to_string(),
                    });
                }
            }
        }
    }

    for (rel, reason) in [
        ("ota-state", "updater runtime state excluded"),
        ("logs", "runtime logs excluded"),
        ("packages", "installed package binaries excluded"),
    ] {
        let candidate = root.join(rel);
        if fs::symlink_metadata(&candidate).is_ok() {
            excluded.push(LegacyExcludedEntry {
                source_path: candidate,
                relative_path: rel.to_string(),
                reason: reason.to_string(),
            });
        }
    }
}

// --- Individual artifact planners ---

fn plan_module_settings(
    roots: &[PathBuf],
    target_paths: &RuntimePaths,
    options: &LegacyMigrationOptions,
    items: &mut Vec<LegacyMigrationItem>,
    writes: &mut Vec<PlannedWrite>,
    excluded: &mut Vec<LegacyExcludedEntry>,
) {
    let mut by_module: BTreeMap<CiString, Vec<(PathBuf, String)>> = BTreeMap::new();
    for root in roots {
        let settings_dir = root.join("settings");
        if !settings_dir.is_dir() {
            continue;
        }
        let Ok(entries) = fs::read_dir(&settings_dir) else {
            continue;
        };
        let mut sorted: Vec<_> = entries.flatten().collect();
        sorted.sort_by_key(|e| e.file_name());
        for entry in sorted {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            let rel = format!("settings/{name}");
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                excluded.push(LegacyExcludedEntry {
                    source_path: path,
                    relative_path: rel,
                    reason: "symlink skipped for safety".to_string(),
                });
                continue;
            }
            if !meta.is_file() {
                continue;
            }
            if name.ends_with(".tmp") {
                excluded.push(LegacyExcludedEntry {
                    source_path: path,
                    relative_path: rel,
                    reason: "temporary file skipped".to_string(),
                });
                continue;
            }
            if name.contains(".unreadable-") {
                excluded.push(LegacyExcludedEntry {
                    source_path: path,
                    relative_path: rel,
                    reason: "corrupt-data preservation copy skipped".to_string(),
                });
                continue;
            }
            if name.ends_with(".settings.json.bak") {
                excluded.push(LegacyExcludedEntry {
                    source_path: path,
                    relative_path: rel,
                    reason: "settings backup file skipped (fresh .bak created on replace)"
                        .to_string(),
                });
                continue;
            }
            let Some(module_id) = name.strip_suffix(".settings.json") else {
                continue;
            };
            if validate_id_segment(module_id, "module_id").is_err() {
                items.push(invalid_item(
                    LegacyArtifactKind::ModuleSettings,
                    rel,
                    vec![path],
                    format!("invalid module settings filename '{name}'"),
                ));
                continue;
            }
            by_module
                .entry(CiString(module_id.to_owned()))
                .or_default()
                .push((path, module_id.to_owned()));
        }
    }

    for (key, candidates) in by_module {
        let mut parsed_sources: Vec<(PathBuf, SettingsSnapshotDocument)> = Vec::new();
        let mut item_warnings: Vec<String> = Vec::new();
        let mut source_paths: Vec<PathBuf> = Vec::new();
        for (path, _) in &candidates {
            source_paths.push(path.clone());
            match parse_settings_file(path) {
                Ok(doc) => {
                    if validate_id_segment(&doc.module_id, "module_id").is_err() {
                        item_warnings.push(format!(
                            "skipped '{}': invalid ModuleId '{}'",
                            path.display(),
                            doc.module_id
                        ));
                    } else if !eq_ignore_case(&doc.module_id, &key.0) {
                        item_warnings.push(format!(
                            "skipped '{}': ModuleId '{}' does not match filename",
                            path.display(),
                            doc.module_id
                        ));
                    } else {
                        parsed_sources.push((path.clone(), doc));
                    }
                }
                Err(err) => {
                    item_warnings.push(format!("invalid settings file '{}': {err}", path.display()));
                }
            }
        }

        let rel = format!("settings/{}.settings.json", key.0);
        if parsed_sources.is_empty() {
            items.push(LegacyMigrationItem {
                kind: LegacyArtifactKind::ModuleSettings,
                relative_path: rel,
                source_paths,
                action: LegacyMigrationAction::SkipInvalid,
                reason: "no valid legacy settings snapshot found".to_string(),
                source_sha256: None,
                target_sha256: None,
                shortcut_version: None,
                item_count: None,
                warnings: item_warnings,
            });
            continue;
        }
        if parsed_sources.len() > 1 {
            item_warnings.push(format!(
                "multiple legacy profiles provide settings for '{}'; ordered highest priority first",
                key.0
            ));
        }

        let target_path = match find_existing_ci_file(&target_paths.settings, &format!("{}.settings.json", key.0)) {
            Some(p) => p,
            None => target_paths.settings.join(format!("{}.settings.json", key.0)),
        };
        let target_rel = if target_path.exists() {
            target_path
                .file_name()
                .map(|n| format!("settings/{}", n.to_string_lossy()))
                .unwrap_or_else(|| rel.clone())
        } else {
            rel.clone()
        };

        let existing = match read_optional_bytes(&target_path) {
            Ok(raw) => raw,
            Err(err) => {
                items.push(invalid_item(
                    LegacyArtifactKind::ModuleSettings,
                    target_rel,
                    source_paths,
                    format!("target settings file unreadable: {err}"),
                ));
                continue;
            }
        };

        let existing_doc = match &existing {
            Some(bytes) => match parse_settings_bytes(bytes, &target_path) {
                Ok(doc) => Some(doc),
                Err(err) => {
                    if options.conflict_policy != LegacyConflictPolicy::OverwriteWithLegacy {
                        item_warnings.push(format!("existing target is invalid: {err}"));
                        items.push(LegacyMigrationItem {
                            kind: LegacyArtifactKind::ModuleSettings,
                            relative_path: target_rel,
                            source_paths,
                            action: LegacyMigrationAction::SkipConflict,
                            reason: "existing target settings file is corrupt; kept untouched"
                                .to_string(),
                            source_sha256: None,
                            target_sha256: Some(sha256_hex(bytes)),
                            shortcut_version: None,
                            item_count: None,
                            warnings: item_warnings,
                        });
                        continue;
                    }
                    item_warnings.push(format!(
                        "existing target is corrupt and will be replaced after backup: {err}"
                    ));
                    None
                }
            },
            None => None,
        };

        let target_sha = existing.as_ref().map(|b| sha256_hex(b));
        let primary_src = &parsed_sources[0].1;

        let (action, next_doc, reason) = match (existing_doc, options.conflict_policy) {
            (None, _) => {
                let mut merged = primary_src.clone();
                for (_, older) in parsed_sources.iter().skip(1) {
                    merge_settings_into(&mut merged, older);
                }
                let reason = if existing.is_some() {
                    "replacing corrupt target settings snapshot".to_string()
                } else {
                    "creating module settings from legacy profile".to_string()
                };
                let act = if existing.is_some() {
                    LegacyMigrationAction::Replace
                } else {
                    LegacyMigrationAction::Create
                };
                (act, Some(merged), reason)
            }
            (Some(tgt), LegacyConflictPolicy::KeepTarget) => {
                if settings_equal_semantic(&tgt, primary_src) {
                    (
                        LegacyMigrationAction::SkipUnchanged,
                        None,
                        "target module settings already match legacy snapshot".to_string(),
                    )
                } else {
                    (
                        LegacyMigrationAction::SkipConflict,
                        None,
                        "target module settings differ; kept per KeepTarget policy".to_string(),
                    )
                }
            }
            (Some(mut tgt), LegacyConflictPolicy::MergePreferTarget) => {
                let mut changed = false;
                for (_, src) in &parsed_sources {
                    if merge_settings_into(&mut tgt, src) {
                        changed = true;
                    }
                }
                if changed {
                    tgt.revision += 1;
                    tgt.updated_at = now_utc_rfc3339();
                    (
                        LegacyMigrationAction::Merge,
                        Some(tgt),
                        "merged missing legacy setting keys while keeping target values"
                            .to_string(),
                    )
                } else {
                    (
                        LegacyMigrationAction::SkipUnchanged,
                        None,
                        "all legacy setting keys already present in target".to_string(),
                    )
                }
            }
            (Some(tgt), LegacyConflictPolicy::OverwriteWithLegacy) => {
                if settings_equal_semantic(&tgt, primary_src) && tgt.revision == primary_src.revision
                {
                    (
                        LegacyMigrationAction::SkipUnchanged,
                        None,
                        "target module settings already match legacy snapshot".to_string(),
                    )
                } else {
                    (
                        LegacyMigrationAction::Replace,
                        Some(primary_src.clone()),
                        "replacing target module settings with legacy snapshot".to_string(),
                    )
                }
            }
        };

        let (source_sha, item_count) = if let Some(doc) = next_doc {
            let persisted = match doc.to_persisted() {
                Ok(p) => p,
                Err(err) => {
                    items.push(invalid_item(
                        LegacyArtifactKind::ModuleSettings,
                        target_rel,
                        source_paths,
                        err.to_string(),
                    ));
                    continue;
                }
            };
            let bytes = match serde_json::to_vec_pretty(&persisted) {
                Ok(b) => b,
                Err(err) => {
                    items.push(invalid_item(
                        LegacyArtifactKind::ModuleSettings,
                        target_rel,
                        source_paths,
                        err.to_string(),
                    ));
                    continue;
                }
            };
            let sha = sha256_hex(&bytes);
            let count = doc.values.len();
            writes.push(PlannedWrite {
                relative_path: target_rel.clone(),
                backup_existing_as_bak: existing.is_some(),
                payload: WritePayload::Bytes(bytes),
                expected_sha256: sha.clone(),
            });
            (Some(sha), Some(count))
        } else {
            (None, Some(primary_src.values.len()))
        };

        items.push(LegacyMigrationItem {
            kind: LegacyArtifactKind::ModuleSettings,
            relative_path: target_rel,
            source_paths,
            action,
            reason,
            source_sha256: source_sha,
            target_sha256: target_sha,
            shortcut_version: None,
            item_count,
            warnings: item_warnings,
        });
    }
}

fn parse_settings_file(path: &Path) -> Result<SettingsSnapshotDocument> {
    let meta = fs::symlink_metadata(path).map_err(|source| StorageError::io(path, source))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(StorageError::invalid_data(
            path,
            "settings source is not a regular file",
        ));
    }
    let bytes = fs::read(path).map_err(|source| StorageError::io(path, source))?;
    parse_settings_bytes(&bytes, path)
}

fn parse_settings_bytes(bytes: &[u8], path: &Path) -> Result<SettingsSnapshotDocument> {
    let text = strip_bom_utf8(bytes, path)?;
    let val: Value = serde_json::from_str(text).map_err(|source| StorageError::json(path, source))?;
    if !val.is_object() {
        return Err(StorageError::invalid_data(
            path,
            "settings file must be a JSON object",
        ));
    }
    let persisted: PersistedSettingsSnapshot =
        serde_json::from_value(val).map_err(|source| StorageError::json(path, source))?;
    SettingsSnapshotDocument::from_persisted(persisted, Some(path))
}

fn merge_settings_into(target: &mut SettingsSnapshotDocument, source: &SettingsSnapshotDocument) -> bool {
    let mut changed = false;
    for (k, v) in &source.values {
        if !target.values.contains_key(k) {
            target.values.insert(k.clone(), v.clone());
            changed = true;
        }
    }
    for (k, v) in &source.extra {
        if !target.extra.contains_key(k) {
            target.extra.insert(k.clone(), v.clone());
            changed = true;
        }
    }
    changed
}

fn settings_equal_semantic(a: &SettingsSnapshotDocument, b: &SettingsSnapshotDocument) -> bool {
    eq_ignore_case(&a.module_id, &b.module_id) && a.values == b.values && a.extra == b.extra
}

#[derive(Clone, PartialEq, Eq)]
struct ToolDirectoriesDoc {
    is_object_form: bool,
    directories: Vec<String>,
    extra: BTreeMap<String, Value>,
}

fn parse_tool_directories_bytes(bytes: &[u8], path: &Path) -> Result<ToolDirectoriesDoc> {
    let text = strip_bom_utf8(bytes, path)?;
    let val: Value = serde_json::from_str(text).map_err(|source| StorageError::json(path, source))?;
    match val {
        Value::Array(arr) => {
            let dirs = parse_string_list_strict(&arr, path, "tool-directories")?;
            Ok(ToolDirectoriesDoc {
                is_object_form: false,
                directories: dedup_strings_ci_keep_order(dirs),
                extra: BTreeMap::new(),
            })
        }
        Value::Object(mut obj) => {
            let dirs_val = obj
                .remove("directories")
                .or_else(|| obj.remove("Directories"));
            let dirs = match dirs_val {
                Some(Value::Array(arr)) => parse_string_list_strict(&arr, path, "directories")?,
                Some(Value::Null) | None => Vec::new(),
                Some(_) => {
                    return Err(StorageError::invalid_data(
                        path,
                        "'directories' must be a JSON array of strings",
                    ));
                }
            };
            let extra: BTreeMap<String, Value> = obj.into_iter().collect();
            Ok(ToolDirectoriesDoc {
                is_object_form: true,
                directories: dedup_strings_ci_keep_order(dirs),
                extra,
            })
        }
        _ => Err(StorageError::invalid_data(
            path,
            "tool-directories.json must be a JSON array or object",
        )),
    }
}

fn serialize_tool_directories(doc: &ToolDirectoriesDoc) -> Result<Vec<u8>> {
    let value = if doc.is_object_form {
        let mut obj = Map::new();
        obj.insert(
            "directories".to_string(),
            Value::Array(doc.directories.iter().cloned().map(Value::String).collect()),
        );
        for (k, v) in &doc.extra {
            obj.insert(k.clone(), v.clone());
        }
        Value::Object(obj)
    } else {
        Value::Array(doc.directories.iter().cloned().map(Value::String).collect())
    };
    serde_json::to_vec_pretty(&value).map_err(|source| StorageError::Json { path: None, source })
}

fn plan_tool_directories(
    roots: &[PathBuf],
    target_paths: &RuntimePaths,
    options: &LegacyMigrationOptions,
    items: &mut Vec<LegacyMigrationItem>,
    writes: &mut Vec<PlannedWrite>,
) {
    let rel = "settings/tool-directories.json";
    let (source_paths, parsed, mut warnings) =
        collect_parsed_sources(roots, rel, parse_tool_directories_bytes);
    if source_paths.is_empty() {
        return;
    }
    if parsed.is_empty() {
        items.push(LegacyMigrationItem {
            kind: LegacyArtifactKind::ToolDirectories,
            relative_path: rel.to_string(),
            source_paths,
            action: LegacyMigrationAction::SkipInvalid,
            reason: "no valid legacy tool-directories.json found".to_string(),
            source_sha256: None,
            target_sha256: None,
            shortcut_version: None,
            item_count: None,
            warnings,
        });
        return;
    }

    let target_path = target_paths.tool_directories_path();
    let existing = match read_optional_bytes(&target_path) {
        Ok(b) => b,
        Err(err) => {
            items.push(invalid_item(
                LegacyArtifactKind::ToolDirectories,
                rel.to_string(),
                source_paths,
                format!("target unreadable: {err}"),
            ));
            return;
        }
    };
    let existing_doc = match &existing {
        Some(bytes) => match parse_tool_directories_bytes(bytes, &target_path) {
            Ok(doc) => Some(doc),
            Err(err) => {
                if options.conflict_policy != LegacyConflictPolicy::OverwriteWithLegacy {
                    warnings.push(format!("existing target is invalid: {err}"));
                    items.push(LegacyMigrationItem {
                        kind: LegacyArtifactKind::ToolDirectories,
                        relative_path: rel.to_string(),
                        source_paths,
                        action: LegacyMigrationAction::SkipConflict,
                        reason: "existing target tool-directories.json is corrupt; kept untouched"
                            .to_string(),
                        source_sha256: None,
                        target_sha256: Some(sha256_hex(bytes)),
                        shortcut_version: None,
                        item_count: None,
                        warnings,
                    });
                    return;
                }
                warnings.push(format!(
                    "existing target is corrupt and will be replaced after backup: {err}"
                ));
                None
            }
        },
        None => None,
    };

    let target_sha = existing.as_ref().map(|b| sha256_hex(b));
    let primary = &parsed[0];
    let (action, next_doc, reason) = match (existing_doc, options.conflict_policy) {
        (None, _) => {
            let mut merged = primary.clone();
            for older in parsed.iter().skip(1) {
                merge_tool_directories_into(&mut merged, older);
            }
            let act = if existing.is_some() {
                LegacyMigrationAction::Replace
            } else {
                LegacyMigrationAction::Create
            };
            (
                act,
                Some(merged),
                "migrating tool discovery directories".to_string(),
            )
        }
        (Some(tgt), LegacyConflictPolicy::KeepTarget) => {
            if tgt.directories == primary.directories && tgt.extra == primary.extra {
                (
                    LegacyMigrationAction::SkipUnchanged,
                    None,
                    "target tool directories already match legacy profile".to_string(),
                )
            } else {
                (
                    LegacyMigrationAction::SkipConflict,
                    None,
                    "target tool directories differ; kept per KeepTarget policy".to_string(),
                )
            }
        }
        (Some(mut tgt), LegacyConflictPolicy::MergePreferTarget) => {
            let mut changed = false;
            for src in &parsed {
                if merge_tool_directories_into(&mut tgt, src) {
                    changed = true;
                }
            }
            if changed {
                (
                    LegacyMigrationAction::Merge,
                    Some(tgt),
                    "merged unseen legacy tool discovery directories preserving order".to_string(),
                )
            } else {
                (
                    LegacyMigrationAction::SkipUnchanged,
                    None,
                    "all legacy tool discovery directories already present".to_string(),
                )
            }
        }
        (Some(tgt), LegacyConflictPolicy::OverwriteWithLegacy) => {
            if &tgt == primary {
                (
                    LegacyMigrationAction::SkipUnchanged,
                    None,
                    "target tool directories already match legacy profile".to_string(),
                )
            } else {
                (
                    LegacyMigrationAction::Replace,
                    Some(primary.clone()),
                    "replacing target tool directories with legacy profile".to_string(),
                )
            }
        }
    };

    finalize_json_plan_item(
        LegacyArtifactKind::ToolDirectories,
        rel,
        source_paths,
        action,
        reason,
        next_doc.as_ref().map(serialize_tool_directories).transpose(),
        target_sha,
        None,
        next_doc
            .as_ref()
            .map(|d| d.directories.len())
            .or(Some(primary.directories.len())),
        warnings,
        false,
        items,
        writes,
    );
}

fn merge_tool_directories_into(target: &mut ToolDirectoriesDoc, source: &ToolDirectoriesDoc) -> bool {
    let mut changed = false;
    for dir in &source.directories {
        if !target.directories.iter().any(|d| eq_ignore_case(d, dir)) {
            target.directories.push(dir.clone());
            changed = true;
        }
    }
    if target.is_object_form {
        for (k, v) in &source.extra {
            if !target.extra.contains_key(k) {
                target.extra.insert(k.clone(), v.clone());
                changed = true;
            }
        }
    } else if !source.extra.is_empty() {
        target.is_object_form = true;
        for (k, v) in &source.extra {
            target.extra.insert(k.clone(), v.clone());
        }
        changed = true;
    }
    changed
}

fn parse_module_state_bytes(bytes: &[u8], path: &Path) -> Result<ModuleStateSnapshot> {
    let text = strip_bom_utf8(bytes, path)?;
    let val: Value = serde_json::from_str(text).map_err(|source| StorageError::json(path, source))?;
    if val.is_null() {
        return Ok(ModuleStateSnapshot {
            revision: 1,
            disabled_modules: Vec::new(),
            updated_at: now_utc_rfc3339(),
            default_mode: DEFAULT_MODE_ENABLED.to_string(),
            enabled_modules: None,
            extra: BTreeMap::new(),
        });
    }
    let Some(obj) = val.as_object() else {
        return Err(StorageError::invalid_data(
            path,
            "modules.enabled.json must be a JSON object",
        ));
    };
    if let Some(disabled) = obj.get("DisabledModules").or_else(|| obj.get("disabledModules")) {
        match disabled {
            Value::Array(arr) => {
                parse_string_list_strict(arr, path, "DisabledModules")?;
            }
            _ => {
                return Err(StorageError::invalid_data(
                    path,
                    "DisabledModules must be a JSON array of strings",
                ));
            }
        }
    }
    if let Some(enabled) = obj.get("EnabledModules").or_else(|| obj.get("enabledModules")) {
        match enabled {
            Value::Array(arr) => {
                parse_string_list_strict(arr, path, "EnabledModules")?;
            }
            Value::Null => {}
            _ => {
                return Err(StorageError::invalid_data(
                    path,
                    "EnabledModules must be a JSON array of strings or null",
                ));
            }
        }
    }

    let mut snap: ModuleStateSnapshot =
        serde_json::from_value(val).map_err(|source| StorageError::json(path, source))?;
    let normalized_mode = if eq_ignore_case(&snap.default_mode, DEFAULT_MODE_ALLOWLIST) {
        DEFAULT_MODE_ALLOWLIST
    } else if eq_ignore_case(&snap.default_mode, DEFAULT_MODE_ENABLED) || snap.default_mode.trim().is_empty()
    {
        DEFAULT_MODE_ENABLED
    } else {
        return Err(StorageError::invalid_data(
            path,
            format!("unsupported module DefaultMode '{}'", snap.default_mode),
        ));
    };
    snap.default_mode = normalized_mode.to_string();
    snap.disabled_modules = normalize_sorted_ci(snap.disabled_modules);
    snap.enabled_modules = snap.enabled_modules.map(normalize_sorted_ci);
    Ok(snap)
}

fn plan_module_states(
    roots: &[PathBuf],
    target_paths: &RuntimePaths,
    options: &LegacyMigrationOptions,
    items: &mut Vec<LegacyMigrationItem>,
    writes: &mut Vec<PlannedWrite>,
) {
    let rel = "state/modules.enabled.json";
    let (source_paths, parsed, mut warnings) =
        collect_parsed_sources(roots, rel, parse_module_state_bytes);
    if source_paths.is_empty() {
        return;
    }
    if parsed.is_empty() {
        items.push(LegacyMigrationItem {
            kind: LegacyArtifactKind::ModuleStates,
            relative_path: rel.to_string(),
            source_paths,
            action: LegacyMigrationAction::SkipInvalid,
            reason: "no valid legacy modules.enabled.json found".to_string(),
            source_sha256: None,
            target_sha256: None,
            shortcut_version: None,
            item_count: None,
            warnings,
        });
        return;
    }

    let target_path = target_paths.modules_enabled_path();
    let existing = match read_optional_bytes(&target_path) {
        Ok(b) => b,
        Err(err) => {
            items.push(invalid_item(
                LegacyArtifactKind::ModuleStates,
                rel.to_string(),
                source_paths,
                format!("target unreadable: {err}"),
            ));
            return;
        }
    };
    let existing_doc = match &existing {
        Some(bytes) => match parse_module_state_bytes(bytes, &target_path) {
            Ok(doc) => Some(doc),
            Err(err) => {
                if options.conflict_policy != LegacyConflictPolicy::OverwriteWithLegacy {
                    warnings.push(format!("existing target is invalid: {err}"));
                    items.push(LegacyMigrationItem {
                        kind: LegacyArtifactKind::ModuleStates,
                        relative_path: rel.to_string(),
                        source_paths,
                        action: LegacyMigrationAction::SkipConflict,
                        reason: "existing target modules.enabled.json is corrupt; kept untouched"
                            .to_string(),
                        source_sha256: None,
                        target_sha256: Some(sha256_hex(bytes)),
                        shortcut_version: None,
                        item_count: None,
                        warnings,
                    });
                    return;
                }
                None
            }
        },
        None => None,
    };

    let target_sha = existing.as_ref().map(|b| sha256_hex(b));
    let primary = &parsed[0];
    let (action, next_doc, reason) = match (existing_doc, options.conflict_policy) {
        (None, _) => {
            let mut merged = primary.clone();
            for older in parsed.iter().skip(1) {
                merge_module_states_into(&mut merged, older);
            }
            let act = if existing.is_some() {
                LegacyMigrationAction::Replace
            } else {
                LegacyMigrationAction::Create
            };
            (
                act,
                Some(merged),
                "migrating module enablement state".to_string(),
            )
        }
        (Some(tgt), LegacyConflictPolicy::KeepTarget) => {
            if module_states_equal_semantic(&tgt, primary) {
                (
                    LegacyMigrationAction::SkipUnchanged,
                    None,
                    "target module state already matches legacy profile".to_string(),
                )
            } else {
                (
                    LegacyMigrationAction::SkipConflict,
                    None,
                    "target module state differs; kept per KeepTarget policy".to_string(),
                )
            }
        }
        (Some(mut tgt), LegacyConflictPolicy::MergePreferTarget) => {
            let mut changed = false;
            for src in &parsed {
                if merge_module_states_into(&mut tgt, src) {
                    changed = true;
                }
            }
            if changed {
                tgt.revision += 1;
                tgt.updated_at = now_utc_rfc3339();
                (
                    LegacyMigrationAction::Merge,
                    Some(tgt),
                    "merged disjoint legacy module enablement entries".to_string(),
                )
            } else {
                (
                    LegacyMigrationAction::SkipUnchanged,
                    None,
                    "target module state already covers legacy profile".to_string(),
                )
            }
        }
        (Some(tgt), LegacyConflictPolicy::OverwriteWithLegacy) => {
            if module_states_equal_semantic(&tgt, primary) && tgt.revision == primary.revision {
                (
                    LegacyMigrationAction::SkipUnchanged,
                    None,
                    "target module state already matches legacy profile".to_string(),
                )
            } else {
                (
                    LegacyMigrationAction::Replace,
                    Some(primary.clone()),
                    "replacing target module state with legacy profile".to_string(),
                )
            }
        }
    };

    let count = next_doc
        .as_ref()
        .unwrap_or(primary)
        .disabled_modules
        .len()
        + next_doc
            .as_ref()
            .unwrap_or(primary)
            .enabled_modules
            .as_deref()
            .map_or(0, <[String]>::len);

    finalize_json_plan_item(
        LegacyArtifactKind::ModuleStates,
        rel,
        source_paths,
        action,
        reason,
        next_doc
            .as_ref()
            .map(|d| serde_json::to_vec_pretty(d).map_err(|s| StorageError::Json { path: None, source: s }))
            .transpose(),
        target_sha,
        None,
        Some(count),
        warnings,
        false,
        items,
        writes,
    );
}

fn module_states_equal_semantic(a: &ModuleStateSnapshot, b: &ModuleStateSnapshot) -> bool {
    let a_en: BTreeSet<CiString> = a
        .enabled_modules
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .map(|s| CiString(s.clone()))
        .collect();
    let b_en: BTreeSet<CiString> = b
        .enabled_modules
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .map(|s| CiString(s.clone()))
        .collect();
    let a_dis: BTreeSet<CiString> = a
        .disabled_modules
        .iter()
        .map(|s| CiString(s.clone()))
        .collect();
    let b_dis: BTreeSet<CiString> = b
        .disabled_modules
        .iter()
        .map(|s| CiString(s.clone()))
        .collect();
    eq_ignore_case(&a.default_mode, &b.default_mode)
        && a_en == b_en
        && a_dis == b_dis
        && a.extra == b.extra
}

fn merge_module_states_into(target: &mut ModuleStateSnapshot, source: &ModuleStateSnapshot) -> bool {
    let mut changed = false;
    let mut disabled: BTreeSet<CiString> = target
        .disabled_modules
        .iter()
        .map(|s| CiString(s.clone()))
        .collect();
    let mut enabled: BTreeSet<CiString> = target
        .enabled_modules
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .map(|s| CiString(s.clone()))
        .collect();

    if target.is_allowlist() {
        for id in &source.disabled_modules {
            let key = CiString(id.clone());
            if !enabled.contains(&key) && disabled.insert(key) {
                changed = true;
            }
        }
        if source.is_allowlist() {
            if let Some(src_enabled) = &source.enabled_modules {
                for id in src_enabled {
                    let key = CiString(id.clone());
                    if !disabled.contains(&key) && enabled.insert(key) {
                        changed = true;
                    }
                }
            }
        }
    } else {
        for id in &source.disabled_modules {
            let key = CiString(id.clone());
            if !enabled.contains(&key) && disabled.insert(key) {
                changed = true;
            }
        }
    }

    if changed {
        target.disabled_modules = disabled.into_iter().map(|c| c.0).collect();
        if target.is_allowlist() || target.enabled_modules.is_some() {
            target.enabled_modules = Some(enabled.into_iter().map(|c| c.0).collect());
        }
    }

    for (k, v) in &source.extra {
        if !target.extra.contains_key(k) {
            target.extra.insert(k.clone(), v.clone());
            changed = true;
        }
    }
    changed
}

struct ParsedShortcuts {
    version: LegacyShortcutVersion,
    snapshot: HotkeyStoreSnapshot,
    warnings: Vec<String>,
}

fn parse_shortcuts_bytes(bytes: &[u8], path: &Path) -> Result<ParsedShortcuts> {
    let text = strip_bom_utf8(bytes, path)?;
    let val: Value = serde_json::from_str(text).map_err(|source| StorageError::json(path, source))?;
    let Some(obj) = val.as_object() else {
        return Err(StorageError::invalid_data(
            path,
            "shortcut file must be a JSON object",
        ));
    };

    // Detect ShortcutExport v1 ({ "schemaVersion": 1, "overrides": [...] }).
    if let Some(schema_ver) = obj.get("schemaVersion").or_else(|| obj.get("SchemaVersion")) {
        if schema_ver.as_u64() != Some(1) {
            return Err(StorageError::invalid_data(
                path,
                format!("unsupported shortcut export schemaVersion: {schema_ver}"),
            ));
        }
        let overrides_val = obj
            .get("overrides")
            .or_else(|| obj.get("Overrides"))
            .ok_or_else(|| {
                StorageError::invalid_data(path, "shortcut export is missing 'overrides' array")
            })?;
        let Some(arr) = overrides_val.as_array() else {
            return Err(StorageError::invalid_data(
                path,
                "shortcut export 'overrides' must be an array",
            ));
        };
        let mut shortcuts = Vec::with_capacity(arr.len());
        let mut warnings = Vec::new();
        for entry in arr {
            let Some(entry_obj) = entry.as_object() else {
                return Err(StorageError::invalid_data(
                    path,
                    "shortcut export contains a null or non-object override",
                ));
            };
            let (ov, ov_warnings) = parse_shortcut_override_obj(entry_obj, path)?;
            warnings.extend(ov_warnings);
            shortcuts.push(ov);
        }
        shortcuts.sort_by(|a, b| a.id.cmp(&b.id));
        let mut extra = BTreeMap::new();
        for (k, v) in obj {
            if !matches!(
                k.as_str(),
                "schemaVersion" | "SchemaVersion" | "overrides" | "Overrides"
            ) {
                extra.insert(k.clone(), v.clone());
            }
        }
        return Ok(ParsedShortcuts {
            version: LegacyShortcutVersion::ShortcutExportV1,
            snapshot: HotkeyStoreSnapshot {
                revision: 1,
                overrides: Vec::new(),
                updated_at: now_utc_rfc3339(),
                shortcuts,
                extra,
            },
            warnings,
        });
    }

    // Hotkeys v1 vs v2.
    let overrides_val = obj
        .get("Overrides")
        .or_else(|| obj.get("overrides"))
        .ok_or_else(|| {
            StorageError::invalid_data(path, "hotkeys.json is missing 'Overrides' array")
        })?;
    let Some(overrides_arr) = overrides_val.as_array() else {
        return Err(StorageError::invalid_data(
            path,
            "hotkeys.json 'Overrides' must be a JSON array",
        ));
    };

    let shortcuts_val = obj.get("Shortcuts").or_else(|| obj.get("shortcuts"));
    let has_shortcuts_array = shortcuts_val.is_some();
    let shortcuts_arr = match shortcuts_val {
        None => None,
        Some(Value::Array(arr)) => Some(arr),
        Some(_) => {
            return Err(StorageError::invalid_data(
                path,
                "hotkeys.json 'Shortcuts' must be a JSON array when present",
            ));
        }
    };

    let mut warnings = Vec::new();
    let mut overrides = Vec::with_capacity(overrides_arr.len());
    let mut has_v2_override_fields = false;
    for entry in overrides_arr {
        let Some(entry_obj) = entry.as_object() else {
            return Err(StorageError::invalid_data(
                path,
                "hotkeys.json 'Overrides' contains a null or non-object entry",
            ));
        };
        if entry_obj.contains_key("Bindings")
            || entry_obj.contains_key("bindings")
            || entry_obj.contains_key("UseDefaultBindings")
            || entry_obj.contains_key("useDefaultBindings")
        {
            has_v2_override_fields = true;
        }
        let (ov, ov_warnings) = parse_hotkey_override_obj(entry_obj, path)?;
        warnings.extend(ov_warnings);
        overrides.push(ov);
    }

    let mut shortcuts = Vec::new();
    if let Some(arr) = shortcuts_arr {
        for entry in arr {
            let Some(entry_obj) = entry.as_object() else {
                return Err(StorageError::invalid_data(
                    path,
                    "hotkeys.json 'Shortcuts' contains a null or non-object entry",
                ));
            };
            let (ov, ov_warnings) = parse_shortcut_override_obj(entry_obj, path)?;
            warnings.extend(ov_warnings);
            shortcuts.push(ov);
        }
    }

    overrides.sort_by(|a, b| a.module_id.cmp(&b.module_id).then_with(|| a.hotkey_id.cmp(&b.hotkey_id)));
    shortcuts.sort_by(|a, b| a.id.cmp(&b.id));

    let revision = obj
        .get("Revision")
        .or_else(|| obj.get("revision"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let updated_at = obj
        .get("UpdatedAt")
        .or_else(|| obj.get("updatedAt"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned)
        .unwrap_or_else(now_utc_rfc3339);

    let mut extra = BTreeMap::new();
    for (k, v) in obj {
        if !matches!(
            k.as_str(),
            "Revision"
                | "revision"
                | "Overrides"
                | "overrides"
                | "UpdatedAt"
                | "updatedAt"
                | "Shortcuts"
                | "shortcuts"
        ) {
            extra.insert(k.clone(), v.clone());
        }
    }

    let version = if has_shortcuts_array || has_v2_override_fields {
        LegacyShortcutVersion::HotkeysV2
    } else {
        LegacyShortcutVersion::HotkeysV1
    };

    Ok(ParsedShortcuts {
        version,
        snapshot: HotkeyStoreSnapshot {
            revision,
            overrides,
            updated_at,
            shortcuts,
            extra,
        },
        warnings,
    })
}

fn parse_hotkey_override_obj(
    obj: &Map<String, Value>,
    path: &Path,
) -> Result<(HotkeyOverride, Vec<String>)> {
    let mut warnings = Vec::new();
    let module_id = obj
        .get("ModuleId")
        .or_else(|| obj.get("moduleId"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| StorageError::invalid_data(path, "HotkeyOverride missing ModuleId"))?
        .to_owned();
    let hotkey_id = obj
        .get("HotkeyId")
        .or_else(|| obj.get("hotkeyId"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| StorageError::invalid_data(path, "HotkeyOverride missing HotkeyId"))?
        .to_owned();
    let raw_gesture = obj
        .get("Gesture")
        .or_else(|| obj.get("gesture"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let gesture = if raw_gesture.is_empty() {
        String::new()
    } else {
        match normalize_gesture(raw_gesture) {
            Ok(norm) => norm,
            Err(err) => {
                warnings.push(format!(
                    "hotkey '{module_id}.{hotkey_id}' kept raw gesture '{raw_gesture}': {err}"
                ));
                raw_gesture.to_owned()
            }
        }
    };
    let disabled = obj
        .get("Disabled")
        .or_else(|| obj.get("disabled"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let command_args_json = obj
        .get("CommandArgsJson")
        .or_else(|| obj.get("commandArgsJson"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("{}")
        .to_owned();
    let use_default_bindings = obj
        .get("UseDefaultBindings")
        .or_else(|| obj.get("useDefaultBindings"))
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let bindings = match obj.get("Bindings").or_else(|| obj.get("bindings")) {
        None | Some(Value::Null) => None,
        Some(Value::Array(arr)) => {
            let (parsed, b_warnings) =
                parse_shortcut_bindings_arr(arr, path, &legacy_shortcut_id(&module_id, &hotkey_id))?;
            warnings.extend(b_warnings);
            Some(parsed)
        }
        Some(_) => {
            return Err(StorageError::invalid_data(
                path,
                "HotkeyOverride 'Bindings' must be an array or null",
            ));
        }
    };

    let mut extra = BTreeMap::new();
    for (k, v) in obj {
        if !matches!(
            k.as_str(),
            "ModuleId"
                | "moduleId"
                | "HotkeyId"
                | "hotkeyId"
                | "Gesture"
                | "gesture"
                | "Disabled"
                | "disabled"
                | "CommandArgsJson"
                | "commandArgsJson"
                | "Bindings"
                | "bindings"
                | "UseDefaultBindings"
                | "useDefaultBindings"
        ) {
            extra.insert(k.clone(), v.clone());
        }
    }

    Ok((
        HotkeyOverride {
            module_id,
            hotkey_id,
            gesture,
            disabled,
            command_args_json,
            bindings,
            use_default_bindings,
            extra,
        },
        warnings,
    ))
}

fn parse_shortcut_override_obj(
    obj: &Map<String, Value>,
    path: &Path,
) -> Result<(ShortcutOverride, Vec<String>)> {
    let id = obj
        .get("Id")
        .or_else(|| obj.get("id"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| StorageError::invalid_data(path, "ShortcutOverride missing Id"))?
        .to_owned();
    let bindings_val = obj
        .get("Bindings")
        .or_else(|| obj.get("bindings"))
        .ok_or_else(|| StorageError::invalid_data(path, "ShortcutOverride missing Bindings"))?;
    let Some(arr) = bindings_val.as_array() else {
        return Err(StorageError::invalid_data(
            path,
            "ShortcutOverride 'Bindings' must be an array",
        ));
    };
    let (bindings, warnings) = parse_shortcut_bindings_arr(arr, path, &id)?;
    let disabled = obj
        .get("Disabled")
        .or_else(|| obj.get("disabled"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut extra = BTreeMap::new();
    for (k, v) in obj {
        if !matches!(
            k.as_str(),
            "Id" | "id" | "Bindings" | "bindings" | "Disabled" | "disabled"
        ) {
            extra.insert(k.clone(), v.clone());
        }
    }
    Ok((
        ShortcutOverride {
            id,
            bindings,
            disabled,
            extra,
        },
        warnings,
    ))
}

fn parse_shortcut_bindings_arr(
    arr: &[Value],
    path: &Path,
    owner_id: &str,
) -> Result<(Vec<ShortcutBinding>, Vec<String>)> {
    let mut out: Vec<ShortcutBinding> = Vec::new();
    let mut warnings = Vec::new();
    for item in arr {
        let Some(obj) = item.as_object() else {
            return Err(StorageError::invalid_data(
                path,
                format!("shortcut '{owner_id}' contains a null or non-object binding"),
            ));
        };
        let raw_gesture = obj
            .get("Gesture")
            .or_else(|| obj.get("gesture"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let gesture = if raw_gesture.is_empty() {
            warnings.push(format!("shortcut '{owner_id}' has an empty gesture binding"));
            String::new()
        } else {
            match normalize_gesture(raw_gesture) {
                Ok(norm) => norm,
                Err(err) => {
                    warnings.push(format!(
                        "shortcut '{owner_id}' kept raw gesture '{raw_gesture}': {err}"
                    ));
                    raw_gesture.to_owned()
                }
            }
        };
        let platform_raw = obj
            .get("Platform")
            .or_else(|| obj.get("platform"))
            .and_then(Value::as_str)
            .unwrap_or("all")
            .trim();
        let platform = if platform_raw.is_empty() {
            "all".to_string()
        } else {
            platform_raw.to_ascii_lowercase()
        };
        if !matches!(platform.as_str(), "all" | "windows" | "linux" | "macos") {
            warnings.push(format!(
                "shortcut '{owner_id}' has unknown platform '{platform_raw}'"
            ));
        }
        let mut extra = BTreeMap::new();
        for (k, v) in obj {
            if !matches!(k.as_str(), "Gesture" | "gesture" | "Platform" | "platform") {
                extra.insert(k.clone(), v.clone());
            }
        }
        let candidate = ShortcutBinding {
            gesture,
            platform,
            extra,
        };
        if !out.iter().any(|existing| {
            existing.gesture == candidate.gesture && existing.platform == candidate.platform
        }) {
            out.push(candidate);
        }
    }
    Ok((out, warnings))
}

fn plan_shortcuts(
    roots: &[PathBuf],
    target_paths: &RuntimePaths,
    options: &LegacyMigrationOptions,
    items: &mut Vec<LegacyMigrationItem>,
    writes: &mut Vec<PlannedWrite>,
) {
    let rel = "state/hotkeys.json";
    let mut source_paths: Vec<PathBuf> = Vec::new();
    let mut parsed: Vec<ParsedShortcuts> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();

    for root in roots {
        let candidate = root.join(rel);
        if fs::symlink_metadata(&candidate).is_err() {
            continue;
        }
        source_paths.push(candidate.clone());
        match read_regular_file_bytes(&candidate).and_then(|b| parse_shortcuts_bytes(&b, &candidate))
        {
            Ok(p) => {
                warnings.extend(p.warnings.clone());
                parsed.push(p);
            }
            Err(err) => {
                warnings.push(format!("invalid shortcut file '{}': {err}", candidate.display()));
            }
        }
    }

    if let Some(export_path) = &options.shortcut_export_path {
        if fs::symlink_metadata(export_path).is_ok() {
            source_paths.push(export_path.clone());
            match read_regular_file_bytes(export_path)
                .and_then(|b| parse_shortcuts_bytes(&b, export_path))
            {
                Ok(p) => {
                    warnings.extend(p.warnings.clone());
                    parsed.push(p);
                }
                Err(err) => {
                    warnings.push(format!(
                        "invalid shortcut export '{}': {err}",
                        export_path.display()
                    ));
                }
            }
        } else {
            warnings.push(format!(
                "configured shortcut export '{}' does not exist",
                export_path.display()
            ));
        }
    }

    if source_paths.is_empty() {
        return;
    }
    if parsed.is_empty() {
        items.push(LegacyMigrationItem {
            kind: LegacyArtifactKind::Shortcuts,
            relative_path: rel.to_string(),
            source_paths,
            action: LegacyMigrationAction::SkipInvalid,
            reason: "no valid legacy shortcut file found".to_string(),
            source_sha256: None,
            target_sha256: None,
            shortcut_version: None,
            item_count: None,
            warnings,
        });
        return;
    }

    let target_path = target_paths.hotkeys_path();
    let existing = match read_optional_bytes(&target_path) {
        Ok(b) => b,
        Err(err) => {
            items.push(invalid_item(
                LegacyArtifactKind::Shortcuts,
                rel.to_string(),
                source_paths,
                format!("target unreadable: {err}"),
            ));
            return;
        }
    };
    let existing_doc = match &existing {
        Some(bytes) => match parse_shortcuts_bytes(bytes, &target_path) {
            Ok(doc) => Some(doc.snapshot),
            Err(err) => {
                if options.conflict_policy != LegacyConflictPolicy::OverwriteWithLegacy {
                    warnings.push(format!("existing target is invalid: {err}"));
                    items.push(LegacyMigrationItem {
                        kind: LegacyArtifactKind::Shortcuts,
                        relative_path: rel.to_string(),
                        source_paths,
                        action: LegacyMigrationAction::SkipConflict,
                        reason: "existing target hotkeys.json is corrupt; kept untouched"
                            .to_string(),
                        source_sha256: None,
                        target_sha256: Some(sha256_hex(bytes)),
                        shortcut_version: Some(parsed[0].version),
                        item_count: None,
                        warnings,
                    });
                    return;
                }
                None
            }
        },
        None => None,
    };

    let target_sha = existing.as_ref().map(|b| sha256_hex(b));
    let primary_version = parsed[0].version;
    let primary = &parsed[0].snapshot;

    let (action, next_doc, reason) = match (existing_doc, options.conflict_policy) {
        (None, _) => {
            let mut merged = primary.clone();
            for older in parsed.iter().skip(1) {
                merge_hotkeys_into(&mut merged, &older.snapshot);
            }
            let act = if existing.is_some() {
                LegacyMigrationAction::Replace
            } else {
                LegacyMigrationAction::Create
            };
            (
                act,
                Some(merged),
                format!("migrating shortcuts (detected {primary_version:?})"),
            )
        }
        (Some(tgt), LegacyConflictPolicy::KeepTarget) => {
            if hotkeys_equal_semantic(&tgt, primary) {
                (
                    LegacyMigrationAction::SkipUnchanged,
                    None,
                    "target hotkeys.json already matches legacy snapshot".to_string(),
                )
            } else {
                (
                    LegacyMigrationAction::SkipConflict,
                    None,
                    "target hotkeys.json differs; kept per KeepTarget policy".to_string(),
                )
            }
        }
        (Some(mut tgt), LegacyConflictPolicy::MergePreferTarget) => {
            let mut changed = false;
            for src in &parsed {
                if merge_hotkeys_into(&mut tgt, &src.snapshot) {
                    changed = true;
                }
            }
            if changed {
                tgt.revision += 1;
                tgt.updated_at = now_utc_rfc3339();
                (
                    LegacyMigrationAction::Merge,
                    Some(tgt),
                    "merged unseen legacy hotkey and shortcut overrides".to_string(),
                )
            } else {
                (
                    LegacyMigrationAction::SkipUnchanged,
                    None,
                    "all legacy shortcut overrides already present in target".to_string(),
                )
            }
        }
        (Some(tgt), LegacyConflictPolicy::OverwriteWithLegacy) => {
            if hotkeys_equal_semantic(&tgt, primary) && tgt.revision == primary.revision {
                (
                    LegacyMigrationAction::SkipUnchanged,
                    None,
                    "target hotkeys.json already matches legacy snapshot".to_string(),
                )
            } else {
                (
                    LegacyMigrationAction::Replace,
                    Some(primary.clone()),
                    "replacing target hotkeys.json with legacy snapshot".to_string(),
                )
            }
        }
    };

    let count_ref = next_doc.as_ref().unwrap_or(primary);
    let item_count = count_ref.overrides.len() + count_ref.shortcuts.len();
    finalize_json_plan_item(
        LegacyArtifactKind::Shortcuts,
        rel,
        source_paths,
        action,
        reason,
        next_doc
            .as_ref()
            .map(|d| serde_json::to_vec_pretty(d).map_err(|s| StorageError::Json { path: None, source: s }))
            .transpose(),
        target_sha,
        Some(primary_version),
        Some(item_count),
        warnings,
        false,
        items,
        writes,
    );
}

fn hotkeys_equal_semantic(a: &HotkeyStoreSnapshot, b: &HotkeyStoreSnapshot) -> bool {
    a.overrides == b.overrides && a.shortcuts == b.shortcuts && a.extra == b.extra
}

fn merge_hotkeys_into(target: &mut HotkeyStoreSnapshot, source: &HotkeyStoreSnapshot) -> bool {
    let mut changed = false;
    let mut known_ids: BTreeSet<CiString> = BTreeSet::new();
    for ov in &target.overrides {
        known_ids.insert(CiString(legacy_shortcut_id(&ov.module_id, &ov.hotkey_id)));
    }
    for sc in &target.shortcuts {
        known_ids.insert(CiString(sc.id.clone()));
    }

    for ov in &source.overrides {
        let id = CiString(legacy_shortcut_id(&ov.module_id, &ov.hotkey_id));
        if known_ids.insert(id) {
            target.overrides.push(ov.clone());
            changed = true;
        }
    }
    for sc in &source.shortcuts {
        let id = CiString(sc.id.clone());
        if known_ids.insert(id) {
            target.shortcuts.push(sc.clone());
            changed = true;
        }
    }

    if changed {
        target
            .overrides
            .sort_by(|a, b| a.module_id.cmp(&b.module_id).then_with(|| a.hotkey_id.cmp(&b.hotkey_id)));
        target.shortcuts.sort_by(|a, b| a.id.cmp(&b.id));
    }

    for (k, v) in &source.extra {
        if !target.extra.contains_key(k) {
            target.extra.insert(k.clone(), v.clone());
            changed = true;
        }
    }
    changed
}

fn parse_tool_preferences_bytes(
    bytes: &[u8],
    path: &Path,
    options: &LegacyMigrationOptions,
) -> Result<(ToolPreferences, Vec<String>)> {
    let text = strip_bom_utf8(bytes, path)?;
    let val: Value = serde_json::from_str(text).map_err(|source| StorageError::json(path, source))?;
    let Some(mut obj) = val.as_object().cloned() else {
        return Err(StorageError::invalid_data(
            path,
            "tool-preferences.json must be a JSON object",
        ));
    };

    let fav_val = obj
        .remove("favoriteToolIds")
        .or_else(|| obj.remove("FavoriteToolIds"));
    let rec_val = obj
        .remove("recentToolIds")
        .or_else(|| obj.remove("RecentToolIds"));

    let raw_favs = match fav_val {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(arr)) => parse_string_list_strict(&arr, path, "favoriteToolIds")?,
        Some(_) => {
            return Err(StorageError::invalid_data(
                path,
                "favoriteToolIds must be a JSON array of strings",
            ));
        }
    };
    let raw_recents = match rec_val {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(arr)) => parse_string_list_strict(&arr, path, "recentToolIds")?,
        Some(_) => {
            return Err(StorageError::invalid_data(
                path,
                "recentToolIds must be a JSON array of strings",
            ));
        }
    };

    let favs = normalize_tool_id_list(raw_favs, options);
    let mut recents = normalize_tool_id_list(raw_recents, options);
    recents.truncate(MAX_RECENT_TOOLS);

    let mut warnings = Vec::new();
    let mut extra = BTreeMap::new();
    for (k, v) in obj {
        if TOOL_ID_ARRAY_EXTRAS.iter().any(|key| *key == k.as_str()) {
            match &v {
                Value::Array(arr) => {
                    if let Ok(list) = parse_string_list_strict(arr, path, &k) {
                        let norm = normalize_tool_id_list(list, options);
                        extra.insert(
                            k,
                            Value::Array(norm.into_iter().map(Value::String).collect()),
                        );
                        continue;
                    }
                    warnings.push(format!("extension key '{k}' contains non-string elements; kept verbatim"));
                }
                Value::Null => {}
                _ => {
                    warnings.push(format!("extension key '{k}' is not an array; kept verbatim"));
                }
            }
        } else if GROUP_ARRAY_EXTRAS.iter().any(|key| *key == k.as_str()) {
            if let Value::Array(arr) = &v {
                if let Ok(list) = parse_string_list_strict(arr, path, &k) {
                    let norm = dedup_strings_ci_keep_order(list);
                    extra.insert(
                        k,
                        Value::Array(norm.into_iter().map(Value::String).collect()),
                    );
                    continue;
                }
            }
        }
        extra.insert(k, v);
    }

    Ok((
        ToolPreferences {
            favorite_tool_ids: favs,
            recent_tool_ids: recents,
            extra,
        },
        warnings,
    ))
}

fn plan_tool_preferences(
    roots: &[PathBuf],
    target_paths: &RuntimePaths,
    options: &LegacyMigrationOptions,
    items: &mut Vec<LegacyMigrationItem>,
    writes: &mut Vec<PlannedWrite>,
) {
    let rel = "state/tool-preferences.json";
    let mut source_paths = Vec::new();
    let mut parsed = Vec::new();
    let mut warnings = Vec::new();
    for root in roots {
        let candidate = root.join(rel);
        if fs::symlink_metadata(&candidate).is_err() {
            continue;
        }
        source_paths.push(candidate.clone());
        match read_regular_file_bytes(&candidate)
            .and_then(|b| parse_tool_preferences_bytes(&b, &candidate, options))
        {
            Ok((prefs, w)) => {
                warnings.extend(w);
                parsed.push(prefs);
            }
            Err(err) => {
                warnings.push(format!(
                    "invalid tool-preferences.json '{}': {err}",
                    candidate.display()
                ));
            }
        }
    }
    if source_paths.is_empty() {
        return;
    }
    if parsed.is_empty() {
        items.push(LegacyMigrationItem {
            kind: LegacyArtifactKind::ToolPreferences,
            relative_path: rel.to_string(),
            source_paths,
            action: LegacyMigrationAction::SkipInvalid,
            reason: "no valid legacy tool-preferences.json found".to_string(),
            source_sha256: None,
            target_sha256: None,
            shortcut_version: None,
            item_count: None,
            warnings,
        });
        return;
    }

    let target_path = target_paths.tool_preferences_path();
    let existing = match read_optional_bytes(&target_path) {
        Ok(b) => b,
        Err(err) => {
            items.push(invalid_item(
                LegacyArtifactKind::ToolPreferences,
                rel.to_string(),
                source_paths,
                format!("target unreadable: {err}"),
            ));
            return;
        }
    };
    let existing_doc = match &existing {
        Some(bytes) => match parse_tool_preferences_bytes(bytes, &target_path, options) {
            Ok((doc, _)) => Some(doc),
            Err(err) => {
                if options.conflict_policy != LegacyConflictPolicy::OverwriteWithLegacy {
                    warnings.push(format!("existing target is invalid: {err}"));
                    items.push(LegacyMigrationItem {
                        kind: LegacyArtifactKind::ToolPreferences,
                        relative_path: rel.to_string(),
                        source_paths,
                        action: LegacyMigrationAction::SkipConflict,
                        reason: "existing target tool-preferences.json is corrupt; kept untouched"
                            .to_string(),
                        source_sha256: None,
                        target_sha256: Some(sha256_hex(bytes)),
                        shortcut_version: None,
                        item_count: None,
                        warnings,
                    });
                    return;
                }
                None
            }
        },
        None => None,
    };

    let target_sha = existing.as_ref().map(|b| sha256_hex(b));
    let primary = &parsed[0];
    let (action, next_doc, reason) = match (existing_doc, options.conflict_policy) {
        (None, _) => {
            let mut merged = primary.clone();
            for older in parsed.iter().skip(1) {
                merge_tool_preferences_into(&mut merged, older, options);
            }
            let act = if existing.is_some() {
                LegacyMigrationAction::Replace
            } else {
                LegacyMigrationAction::Create
            };
            (
                act,
                Some(merged),
                "migrating tool favorites, recents, and pinned/order metadata".to_string(),
            )
        }
        (Some(tgt), LegacyConflictPolicy::KeepTarget) => {
            if &tgt == primary {
                (
                    LegacyMigrationAction::SkipUnchanged,
                    None,
                    "target tool preferences already match legacy profile".to_string(),
                )
            } else {
                (
                    LegacyMigrationAction::SkipConflict,
                    None,
                    "target tool preferences differ; kept per KeepTarget policy".to_string(),
                )
            }
        }
        (Some(mut tgt), LegacyConflictPolicy::MergePreferTarget) => {
            let mut changed = false;
            for src in &parsed {
                if merge_tool_preferences_into(&mut tgt, src, options) {
                    changed = true;
                }
            }
            if changed {
                (
                    LegacyMigrationAction::Merge,
                    Some(tgt),
                    "merged legacy favorites, recents, and pinned/order arrays preserving target order"
                        .to_string(),
                )
            } else {
                (
                    LegacyMigrationAction::SkipUnchanged,
                    None,
                    "target tool preferences already cover legacy profile".to_string(),
                )
            }
        }
        (Some(tgt), LegacyConflictPolicy::OverwriteWithLegacy) => {
            if &tgt == primary {
                (
                    LegacyMigrationAction::SkipUnchanged,
                    None,
                    "target tool preferences already match legacy profile".to_string(),
                )
            } else {
                (
                    LegacyMigrationAction::Replace,
                    Some(primary.clone()),
                    "replacing target tool preferences with legacy profile".to_string(),
                )
            }
        }
    };

    let count_ref = next_doc.as_ref().unwrap_or(primary);
    let count = count_ref.favorite_tool_ids.len() + count_ref.recent_tool_ids.len();
    finalize_json_plan_item(
        LegacyArtifactKind::ToolPreferences,
        rel,
        source_paths,
        action,
        reason,
        next_doc
            .as_ref()
            .map(|d| serde_json::to_vec_pretty(d).map_err(|s| StorageError::Json { path: None, source: s }))
            .transpose(),
        target_sha,
        None,
        Some(count),
        warnings,
        false,
        items,
        writes,
    );
}

fn merge_tool_preferences_into(
    target: &mut ToolPreferences,
    source: &ToolPreferences,
    options: &LegacyMigrationOptions,
) -> bool {
    let mut changed = false;
    for id in &source.favorite_tool_ids {
        if !target
            .favorite_tool_ids
            .iter()
            .any(|existing| eq_ignore_case(existing, id))
        {
            target.favorite_tool_ids.push(id.clone());
            changed = true;
        }
    }
    if target.recent_tool_ids.len() < MAX_RECENT_TOOLS {
        for id in &source.recent_tool_ids {
            if target.recent_tool_ids.len() >= MAX_RECENT_TOOLS {
                break;
            }
            if !target
                .recent_tool_ids
                .iter()
                .any(|existing| eq_ignore_case(existing, id))
            {
                target.recent_tool_ids.push(id.clone());
                changed = true;
            }
        }
    }
    for (k, src_val) in &source.extra {
        let is_tool_array = TOOL_ID_ARRAY_EXTRAS.iter().any(|key| *key == k.as_str());
        let is_group_array = GROUP_ARRAY_EXTRAS.iter().any(|key| *key == k.as_str());
        match target.extra.get_mut(k) {
            None => {
                target.extra.insert(k.clone(), src_val.clone());
                changed = true;
            }
            Some(Value::Array(tgt_arr)) if is_tool_array || is_group_array => {
                if let Value::Array(src_arr) = src_val {
                    for src_item in src_arr {
                        if let Some(s) = src_item.as_str() {
                            let canonical = if is_tool_array {
                                normalize_single_tool_id(s, options)
                            } else {
                                s.trim().to_owned()
                            };
                            if canonical.is_empty() {
                                continue;
                            }
                            let present = tgt_arr.iter().any(|existing| {
                                existing
                                    .as_str()
                                    .is_some_and(|e| eq_ignore_case(e, &canonical))
                            });
                            if !present {
                                tgt_arr.push(Value::String(canonical));
                                changed = true;
                            }
                        }
                    }
                }
            }
            Some(_) => {}
        }
    }
    changed
}

fn parse_shell_preferences_bytes(bytes: &[u8], path: &Path) -> Result<ShellPreferences> {
    let text = strip_bom_utf8(bytes, path)?;
    let val: Value = serde_json::from_str(text).map_err(|source| StorageError::json(path, source))?;
    let Some(mut obj) = val.as_object().cloned() else {
        return Err(StorageError::invalid_data(
            path,
            "shell-preferences.json must be a JSON object",
        ));
    };
    let raw_theme = match obj.remove("theme").or_else(|| obj.remove("Theme")) {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s,
        Some(_) => {
            return Err(StorageError::invalid_data(
                path,
                "shell-preferences.json 'theme' must be a string",
            ));
        }
    };
    let raw_ui_scale = match obj.remove("uiScale").or_else(|| obj.remove("UiScale")) {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s,
        Some(_) => String::new(),
    };
    let extra: BTreeMap<String, Value> = obj.into_iter().collect();
    Ok(ShellPreferences {
        theme: normalize_theme(&raw_theme).to_string(),
        ui_scale: crate::preferences::normalize_ui_scale(&raw_ui_scale).to_string(),
        extra,
    })
}

fn plan_shell_preferences(
    roots: &[PathBuf],
    target_paths: &RuntimePaths,
    options: &LegacyMigrationOptions,
    items: &mut Vec<LegacyMigrationItem>,
    writes: &mut Vec<PlannedWrite>,
) {
    let rel = "state/shell-preferences.json";
    let (source_paths, parsed, mut warnings) =
        collect_parsed_sources(roots, rel, parse_shell_preferences_bytes);
    if source_paths.is_empty() {
        return;
    }
    if parsed.is_empty() {
        items.push(LegacyMigrationItem {
            kind: LegacyArtifactKind::ShellPreferences,
            relative_path: rel.to_string(),
            source_paths,
            action: LegacyMigrationAction::SkipInvalid,
            reason: "no valid legacy shell-preferences.json found".to_string(),
            source_sha256: None,
            target_sha256: None,
            shortcut_version: None,
            item_count: None,
            warnings,
        });
        return;
    }

    let target_path = target_paths.shell_preferences_path();
    let existing = match read_optional_bytes(&target_path) {
        Ok(b) => b,
        Err(err) => {
            items.push(invalid_item(
                LegacyArtifactKind::ShellPreferences,
                rel.to_string(),
                source_paths,
                format!("target unreadable: {err}"),
            ));
            return;
        }
    };
    let existing_doc = match &existing {
        Some(bytes) => match parse_shell_preferences_bytes(bytes, &target_path) {
            Ok(doc) => Some(doc),
            Err(err) => {
                if options.conflict_policy != LegacyConflictPolicy::OverwriteWithLegacy {
                    warnings.push(format!("existing target is invalid: {err}"));
                    items.push(LegacyMigrationItem {
                        kind: LegacyArtifactKind::ShellPreferences,
                        relative_path: rel.to_string(),
                        source_paths,
                        action: LegacyMigrationAction::SkipConflict,
                        reason: "existing target shell-preferences.json is corrupt; kept untouched"
                            .to_string(),
                        source_sha256: None,
                        target_sha256: Some(sha256_hex(bytes)),
                        shortcut_version: None,
                        item_count: None,
                        warnings,
                    });
                    return;
                }
                None
            }
        },
        None => None,
    };

    let target_sha = existing.as_ref().map(|b| sha256_hex(b));
    let primary = &parsed[0];
    let (action, next_doc, reason) = match (existing_doc, options.conflict_policy) {
        (None, _) => {
            let mut merged = primary.clone();
            for older in parsed.iter().skip(1) {
                for (k, v) in &older.extra {
                    merged.extra.entry(k.clone()).or_insert_with(|| v.clone());
                }
            }
            let act = if existing.is_some() {
                LegacyMigrationAction::Replace
            } else {
                LegacyMigrationAction::Create
            };
            (
                act,
                Some(merged),
                "migrating shell appearance preferences".to_string(),
            )
        }
        (Some(tgt), LegacyConflictPolicy::KeepTarget) => {
            if &tgt == primary {
                (
                    LegacyMigrationAction::SkipUnchanged,
                    None,
                    "target shell preferences already match legacy profile".to_string(),
                )
            } else {
                (
                    LegacyMigrationAction::SkipConflict,
                    None,
                    "target shell preferences differ; kept per KeepTarget policy".to_string(),
                )
            }
        }
        (Some(mut tgt), LegacyConflictPolicy::MergePreferTarget) => {
            let mut changed = false;
            for src in &parsed {
                for (k, v) in &src.extra {
                    if !tgt.extra.contains_key(k) {
                        tgt.extra.insert(k.clone(), v.clone());
                        changed = true;
                    }
                }
            }
            if changed {
                (
                    LegacyMigrationAction::Merge,
                    Some(tgt),
                    "merged missing legacy shell preference extension fields".to_string(),
                )
            } else {
                (
                    LegacyMigrationAction::SkipUnchanged,
                    None,
                    "target shell preferences already cover legacy profile".to_string(),
                )
            }
        }
        (Some(tgt), LegacyConflictPolicy::OverwriteWithLegacy) => {
            if &tgt == primary {
                (
                    LegacyMigrationAction::SkipUnchanged,
                    None,
                    "target shell preferences already match legacy profile".to_string(),
                )
            } else {
                (
                    LegacyMigrationAction::Replace,
                    Some(primary.clone()),
                    "replacing target shell preferences with legacy profile".to_string(),
                )
            }
        }
    };

    finalize_json_plan_item(
        LegacyArtifactKind::ShellPreferences,
        rel,
        source_paths,
        action,
        reason,
        next_doc
            .as_ref()
            .map(|d| serde_json::to_vec_pretty(d).map_err(|s| StorageError::Json { path: None, source: s }))
            .transpose(),
        target_sha,
        None,
        Some(1 + next_doc.as_ref().unwrap_or(primary).extra.len()),
        warnings,
        false,
        items,
        writes,
    );
}

fn parse_labels_bytes(bytes: &[u8], path: &Path) -> Result<(LabelsSnapshot, Vec<String>)> {
    let text = strip_bom_utf8(bytes, path)?;
    let val: Value = serde_json::from_str(text).map_err(|source| StorageError::json(path, source))?;
    let Some(obj) = val.as_object() else {
        return Err(StorageError::invalid_data(
            path,
            "labels.json must be a JSON object",
        ));
    };

    let mut warnings = Vec::new();
    let revision = obj
        .get("revision")
        .or_else(|| obj.get("Revision"))
        .and_then(Value::as_u64)
        .unwrap_or(1);
    let updated_at = obj
        .get("updatedAt")
        .or_else(|| obj.get("UpdatedAt"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned)
        .unwrap_or_else(now_utc_rfc3339);

    let mut labels = BTreeMap::new();
    if let Some(labels_val) = obj.get("labels").or_else(|| obj.get("Labels")) {
        let Some(map) = labels_val.as_object() else {
            return Err(StorageError::invalid_data(
                path,
                "labels.json 'labels' must be a JSON object",
            ));
        };
        for (k, v) in map {
            match v.as_str() {
                Some(s) => {
                    let tk = k.trim();
                    let tv = s.trim();
                    if tk.is_empty() || tv.is_empty() {
                        warnings.push(format!("skipped empty label entry for key '{k}'"));
                        continue;
                    }
                    labels.insert(tk.to_owned(), tv.to_owned());
                }
                None => warnings.push(format!("skipped non-string label value for key '{k}'")),
            }
        }
    }

    let mut scopes: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    if let Some(scopes_val) = obj.get("scopes").or_else(|| obj.get("Scopes")) {
        let Some(scope_map) = scopes_val.as_object() else {
            return Err(StorageError::invalid_data(
                path,
                "labels.json 'scopes' must be a JSON object",
            ));
        };
        for (scope_name, bucket_val) in scope_map {
            let Some(bucket_obj) = bucket_val.as_object() else {
                warnings.push(format!(
                    "skipped non-object label scope '{scope_name}'"
                ));
                continue;
            };
            let s_trim = scope_name.trim();
            if s_trim.is_empty() {
                continue;
            }
            let mut clean_bucket = BTreeMap::new();
            for (k, v) in bucket_obj {
                match v.as_str() {
                    Some(s) => {
                        let tk = k.trim();
                        let tv = s.trim();
                        if tk.is_empty() || tv.is_empty() {
                            warnings.push(format!(
                                "skipped empty scoped label '{scope_name}.{k}'"
                            ));
                            continue;
                        }
                        clean_bucket.insert(tk.to_owned(), tv.to_owned());
                    }
                    None => warnings.push(format!(
                        "skipped non-string scoped label '{scope_name}.{k}'"
                    )),
                }
            }
            if !clean_bucket.is_empty() {
                scopes.insert(s_trim.to_owned(), clean_bucket);
            }
        }
    }

    let mut extra = BTreeMap::new();
    for (k, v) in obj {
        if !matches!(
            k.as_str(),
            "revision" | "Revision" | "labels" | "Labels" | "scopes" | "Scopes" | "updatedAt" | "UpdatedAt"
        ) {
            extra.insert(k.clone(), v.clone());
        }
    }

    Ok((
        LabelsSnapshot {
            revision,
            labels,
            scopes,
            updated_at,
            extra,
        },
        warnings,
    ))
}

fn plan_labels(
    roots: &[PathBuf],
    target_paths: &RuntimePaths,
    options: &LegacyMigrationOptions,
    items: &mut Vec<LegacyMigrationItem>,
    writes: &mut Vec<PlannedWrite>,
) {
    let rel = "state/labels.json";
    let mut source_paths = Vec::new();
    let mut parsed = Vec::new();
    let mut warnings = Vec::new();
    for root in roots {
        let candidate = root.join(rel);
        if fs::symlink_metadata(&candidate).is_err() {
            continue;
        }
        source_paths.push(candidate.clone());
        match read_regular_file_bytes(&candidate).and_then(|b| parse_labels_bytes(&b, &candidate)) {
            Ok((snap, w)) => {
                warnings.extend(w);
                parsed.push(snap);
            }
            Err(err) => {
                warnings.push(format!("invalid labels.json '{}': {err}", candidate.display()));
            }
        }
    }
    if source_paths.is_empty() {
        return;
    }
    if parsed.is_empty() {
        items.push(LegacyMigrationItem {
            kind: LegacyArtifactKind::Labels,
            relative_path: rel.to_string(),
            source_paths,
            action: LegacyMigrationAction::SkipInvalid,
            reason: "no valid labels.json found".to_string(),
            source_sha256: None,
            target_sha256: None,
            shortcut_version: None,
            item_count: None,
            warnings,
        });
        return;
    }

    let target_path = target_paths.labels_path();
    let existing = match read_optional_bytes(&target_path) {
        Ok(b) => b,
        Err(err) => {
            items.push(invalid_item(
                LegacyArtifactKind::Labels,
                rel.to_string(),
                source_paths,
                format!("target unreadable: {err}"),
            ));
            return;
        }
    };
    let existing_doc = match &existing {
        Some(bytes) => match parse_labels_bytes(bytes, &target_path) {
            Ok((doc, _)) => Some(doc),
            Err(err) => {
                if options.conflict_policy != LegacyConflictPolicy::OverwriteWithLegacy {
                    warnings.push(format!("existing target is invalid: {err}"));
                    items.push(LegacyMigrationItem {
                        kind: LegacyArtifactKind::Labels,
                        relative_path: rel.to_string(),
                        source_paths,
                        action: LegacyMigrationAction::SkipConflict,
                        reason: "existing target labels.json is corrupt; kept untouched"
                            .to_string(),
                        source_sha256: None,
                        target_sha256: Some(sha256_hex(bytes)),
                        shortcut_version: None,
                        item_count: None,
                        warnings,
                    });
                    return;
                }
                None
            }
        },
        None => None,
    };

    let target_sha = existing.as_ref().map(|b| sha256_hex(b));
    let primary = &parsed[0];
    let (action, next_doc, reason) = match (existing_doc, options.conflict_policy) {
        (None, _) => {
            let mut merged = primary.clone();
            for older in parsed.iter().skip(1) {
                merge_labels_into(&mut merged, older);
            }
            let act = if existing.is_some() {
                LegacyMigrationAction::Replace
            } else {
                LegacyMigrationAction::Create
            };
            (act, Some(merged), "migrating custom labels".to_string())
        }
        (Some(tgt), LegacyConflictPolicy::KeepTarget) => {
            if labels_equal_semantic(&tgt, primary) {
                (
                    LegacyMigrationAction::SkipUnchanged,
                    None,
                    "target labels already match legacy profile".to_string(),
                )
            } else {
                (
                    LegacyMigrationAction::SkipConflict,
                    None,
                    "target labels differ; kept per KeepTarget policy".to_string(),
                )
            }
        }
        (Some(mut tgt), LegacyConflictPolicy::MergePreferTarget) => {
            let mut changed = false;
            for src in &parsed {
                if merge_labels_into(&mut tgt, src) {
                    changed = true;
                }
            }
            if changed {
                tgt.revision += 1;
                tgt.updated_at = now_utc_rfc3339();
                (
                    LegacyMigrationAction::Merge,
                    Some(tgt),
                    "merged missing flat and scoped labels".to_string(),
                )
            } else {
                (
                    LegacyMigrationAction::SkipUnchanged,
                    None,
                    "all legacy labels already present in target".to_string(),
                )
            }
        }
        (Some(tgt), LegacyConflictPolicy::OverwriteWithLegacy) => {
            if labels_equal_semantic(&tgt, primary) && tgt.revision == primary.revision {
                (
                    LegacyMigrationAction::SkipUnchanged,
                    None,
                    "target labels already match legacy profile".to_string(),
                )
            } else {
                (
                    LegacyMigrationAction::Replace,
                    Some(primary.clone()),
                    "replacing target labels with legacy profile".to_string(),
                )
            }
        }
    };

    let c = next_doc.as_ref().unwrap_or(primary);
    let count = c.labels.len() + c.scopes.values().map(BTreeMap::len).sum::<usize>();
    finalize_json_plan_item(
        LegacyArtifactKind::Labels,
        rel,
        source_paths,
        action,
        reason,
        next_doc
            .as_ref()
            .map(|d| serde_json::to_vec_pretty(d).map_err(|s| StorageError::Json { path: None, source: s }))
            .transpose(),
        target_sha,
        None,
        Some(count),
        warnings,
        false,
        items,
        writes,
    );
}

fn labels_equal_semantic(a: &LabelsSnapshot, b: &LabelsSnapshot) -> bool {
    a.labels == b.labels && a.scopes == b.scopes && a.extra == b.extra
}

fn merge_labels_into(target: &mut LabelsSnapshot, source: &LabelsSnapshot) -> bool {
    let mut changed = false;
    for (k, v) in &source.labels {
        if !target.labels.keys().any(|ek| eq_ignore_case(ek.as_str(), k)) {
            target.labels.insert(k.clone(), v.clone());
            changed = true;
        }
    }
    for (scope, src_bucket) in &source.scopes {
        let existing_scope = target
            .scopes
            .keys()
            .find(|es| eq_ignore_case(es.as_str(), scope))
            .cloned()
            .unwrap_or_else(|| scope.clone());
        let bucket = target.scopes.entry(existing_scope).or_default();
        for (k, v) in src_bucket {
            if !bucket.keys().any(|ek| eq_ignore_case(ek.as_str(), k)) {
                bucket.insert(k.clone(), v.clone());
                changed = true;
            }
        }
    }
    for (k, v) in &source.extra {
        if !target.extra.contains_key(k) {
            target.extra.insert(k.clone(), v.clone());
            changed = true;
        }
    }
    changed
}

fn parse_process_policies_bytes(bytes: &[u8], path: &Path) -> Result<RuntimeProcessPolicySnapshot> {
    let text = strip_bom_utf8(bytes, path)?;
    let val: Value = serde_json::from_str(text).map_err(|source| StorageError::json(path, source))?;
    if val.is_null() {
        return Ok(RuntimeProcessPolicySnapshot {
            revision: 1,
            policies: Vec::new(),
            history: Vec::new(),
            updated_at: now_utc_rfc3339(),
            extra: BTreeMap::new(),
        });
    }
    if !val.is_object() {
        return Err(StorageError::invalid_data(
            path,
            "runtime.process-policies.json must be a JSON object",
        ));
    }
    let mut snap: RuntimeProcessPolicySnapshot =
        serde_json::from_value(val).map_err(|source| StorageError::json(path, source))?;
    snap.policies.sort_by(|a, b| {
        cmp_ignore_case(&a.transport_kind, &b.transport_kind)
            .then_with(|| cmp_ignore_case(&a.pool_key, &b.pool_key))
    });
    snap.history.truncate(MAX_POLICY_HISTORY_ENTRIES);
    Ok(snap)
}

fn plan_process_policies(
    roots: &[PathBuf],
    target_paths: &RuntimePaths,
    options: &LegacyMigrationOptions,
    items: &mut Vec<LegacyMigrationItem>,
    writes: &mut Vec<PlannedWrite>,
) {
    let rel = "state/runtime.process-policies.json";
    let (source_paths, parsed, mut warnings) =
        collect_parsed_sources(roots, rel, parse_process_policies_bytes);
    if source_paths.is_empty() {
        return;
    }
    if parsed.is_empty() {
        items.push(LegacyMigrationItem {
            kind: LegacyArtifactKind::ProcessPolicies,
            relative_path: rel.to_string(),
            source_paths,
            action: LegacyMigrationAction::SkipInvalid,
            reason: "no valid legacy runtime.process-policies.json found".to_string(),
            source_sha256: None,
            target_sha256: None,
            shortcut_version: None,
            item_count: None,
            warnings,
        });
        return;
    }

    let target_path = target_paths.process_policies_path();
    let existing = match read_optional_bytes(&target_path) {
        Ok(b) => b,
        Err(err) => {
            items.push(invalid_item(
                LegacyArtifactKind::ProcessPolicies,
                rel.to_string(),
                source_paths,
                format!("target unreadable: {err}"),
            ));
            return;
        }
    };
    let existing_doc = match &existing {
        Some(bytes) => match parse_process_policies_bytes(bytes, &target_path) {
            Ok(doc) => Some(doc),
            Err(err) => {
                if options.conflict_policy != LegacyConflictPolicy::OverwriteWithLegacy {
                    warnings.push(format!("existing target is invalid: {err}"));
                    items.push(LegacyMigrationItem {
                        kind: LegacyArtifactKind::ProcessPolicies,
                        relative_path: rel.to_string(),
                        source_paths,
                        action: LegacyMigrationAction::SkipConflict,
                        reason:
                            "existing target runtime.process-policies.json is corrupt; kept untouched"
                                .to_string(),
                        source_sha256: None,
                        target_sha256: Some(sha256_hex(bytes)),
                        shortcut_version: None,
                        item_count: None,
                        warnings,
                    });
                    return;
                }
                None
            }
        },
        None => None,
    };

    let target_sha = existing.as_ref().map(|b| sha256_hex(b));
    let primary = &parsed[0];
    let (action, next_doc, reason) = match (existing_doc, options.conflict_policy) {
        (None, _) => {
            let mut merged = primary.clone();
            for older in parsed.iter().skip(1) {
                merge_process_policies_into(&mut merged, older);
            }
            let act = if existing.is_some() {
                LegacyMigrationAction::Replace
            } else {
                LegacyMigrationAction::Create
            };
            (
                act,
                Some(merged),
                "migrating runtime process restart policies".to_string(),
            )
        }
        (Some(tgt), LegacyConflictPolicy::KeepTarget) => {
            if tgt.policies == primary.policies
                && tgt.history == primary.history
                && tgt.extra == primary.extra
            {
                (
                    LegacyMigrationAction::SkipUnchanged,
                    None,
                    "target process policies already match legacy profile".to_string(),
                )
            } else {
                (
                    LegacyMigrationAction::SkipConflict,
                    None,
                    "target process policies differ; kept per KeepTarget policy".to_string(),
                )
            }
        }
        (Some(mut tgt), LegacyConflictPolicy::MergePreferTarget) => {
            let mut changed = false;
            for src in &parsed {
                if merge_process_policies_into(&mut tgt, src) {
                    changed = true;
                }
            }
            if changed {
                tgt.revision += 1;
                tgt.updated_at = now_utc_rfc3339();
                (
                    LegacyMigrationAction::Merge,
                    Some(tgt),
                    "merged disjoint legacy process policies and history".to_string(),
                )
            } else {
                (
                    LegacyMigrationAction::SkipUnchanged,
                    None,
                    "target process policies already cover legacy profile".to_string(),
                )
            }
        }
        (Some(tgt), LegacyConflictPolicy::OverwriteWithLegacy) => {
            if tgt.policies == primary.policies
                && tgt.history == primary.history
                && tgt.extra == primary.extra
                && tgt.revision == primary.revision
            {
                (
                    LegacyMigrationAction::SkipUnchanged,
                    None,
                    "target process policies already match legacy profile".to_string(),
                )
            } else {
                (
                    LegacyMigrationAction::Replace,
                    Some(primary.clone()),
                    "replacing target process policies with legacy profile".to_string(),
                )
            }
        }
    };

    let c = next_doc.as_ref().unwrap_or(primary);
    finalize_json_plan_item(
        LegacyArtifactKind::ProcessPolicies,
        rel,
        source_paths,
        action,
        reason,
        next_doc
            .as_ref()
            .map(|d| serde_json::to_vec_pretty(d).map_err(|s| StorageError::Json { path: None, source: s }))
            .transpose(),
        target_sha,
        None,
        Some(c.policies.len() + c.history.len()),
        warnings,
        false,
        items,
        writes,
    );
}

fn merge_process_policies_into(
    target: &mut RuntimeProcessPolicySnapshot,
    source: &RuntimeProcessPolicySnapshot,
) -> bool {
    let mut changed = false;
    for policy in &source.policies {
        let exists = target.policies.iter().any(|existing: &RuntimeProcessPolicyRecord| {
            eq_ignore_case(&existing.transport_kind, &policy.transport_kind)
                && eq_ignore_case(&existing.pool_key, &policy.pool_key)
        });
        if !exists {
            target.policies.push(policy.clone());
            changed = true;
        }
    }
    target.policies.sort_by(|a, b| {
        cmp_ignore_case(&a.transport_kind, &b.transport_kind)
            .then_with(|| cmp_ignore_case(&a.pool_key, &b.pool_key))
    });

    for entry in &source.history {
        let exists = target
            .history
            .iter()
            .any(|existing: &RuntimeProcessPolicyHistoryEntry| {
                existing.revision == entry.revision
                    && existing.time == entry.time
                    && eq_ignore_case(&existing.transport_kind, &entry.transport_kind)
                    && eq_ignore_case(&existing.pool_key, &entry.pool_key)
                    && eq_ignore_case(&existing.restart_policy, &entry.restart_policy)
            });
        if !exists {
            target.history.push(entry.clone());
            changed = true;
        }
    }
    if changed {
        target.history.sort_by(|a, b| {
            let at = parse_rfc3339_to_unix_nanos(&a.time);
            let bt = parse_rfc3339_to_unix_nanos(&b.time);
            bt.cmp(&at)
                .then_with(|| b.time.cmp(&a.time))
                .then_with(|| b.revision.cmp(&a.revision))
        });
        target.history.truncate(MAX_POLICY_HISTORY_ENTRIES);
    }

    for (k, v) in &source.extra {
        if !target.extra.contains_key(k) {
            target.extra.insert(k.clone(), v.clone());
            changed = true;
        }
    }
    changed
}

fn parse_cursors_bytes(bytes: &[u8], path: &Path) -> Result<BTreeMap<CiString, u64>> {
    let text = strip_bom_utf8(bytes, path)?;
    let val: Value = serde_json::from_str(text).map_err(|source| StorageError::json(path, source))?;
    if val.is_null() {
        return Ok(BTreeMap::new());
    }
    let raw: BTreeMap<String, u64> =
        serde_json::from_value(val).map_err(|source| StorageError::json(path, source))?;
    let mut out = BTreeMap::new();
    for (k, v) in raw {
        let key = CiString(k);
        let cur = out.get(&key).copied().unwrap_or(0);
        out.insert(key, cur.max(v));
    }
    Ok(out)
}

fn plan_module_event_cursors(
    roots: &[PathBuf],
    target_paths: &RuntimePaths,
    options: &LegacyMigrationOptions,
    items: &mut Vec<LegacyMigrationItem>,
    writes: &mut Vec<PlannedWrite>,
) {
    let rel = "state/module-events/cursors.json";
    let (source_paths, parsed, mut warnings) =
        collect_parsed_sources(roots, rel, parse_cursors_bytes);
    if source_paths.is_empty() {
        return;
    }
    if parsed.is_empty() {
        items.push(LegacyMigrationItem {
            kind: LegacyArtifactKind::ModuleEventCursors,
            relative_path: rel.to_string(),
            source_paths,
            action: LegacyMigrationAction::SkipInvalid,
            reason: "no valid legacy module event cursors.json found".to_string(),
            source_sha256: None,
            target_sha256: None,
            shortcut_version: None,
            item_count: None,
            warnings,
        });
        return;
    }

    let target_path = target_paths.module_event_cursors_path();
    let existing = match read_optional_bytes(&target_path) {
        Ok(b) => b,
        Err(err) => {
            items.push(invalid_item(
                LegacyArtifactKind::ModuleEventCursors,
                rel.to_string(),
                source_paths,
                format!("target unreadable: {err}"),
            ));
            return;
        }
    };
    let existing_map = match &existing {
        Some(bytes) => match parse_cursors_bytes(bytes, &target_path) {
            Ok(m) => Some(m),
            Err(err) => {
                if options.conflict_policy != LegacyConflictPolicy::OverwriteWithLegacy {
                    warnings.push(format!("existing target is invalid: {err}"));
                    items.push(LegacyMigrationItem {
                        kind: LegacyArtifactKind::ModuleEventCursors,
                        relative_path: rel.to_string(),
                        source_paths,
                        action: LegacyMigrationAction::SkipConflict,
                        reason: "existing target cursors.json is corrupt; kept untouched"
                            .to_string(),
                        source_sha256: None,
                        target_sha256: Some(sha256_hex(bytes)),
                        shortcut_version: None,
                        item_count: None,
                        warnings,
                    });
                    return;
                }
                None
            }
        },
        None => None,
    };

    let target_sha = existing.as_ref().map(|b| sha256_hex(b));
    let primary = &parsed[0];
    let (action, next_map, reason) = match (existing_map, options.conflict_policy) {
        (None, _) => {
            let mut merged = primary.clone();
            for older in parsed.iter().skip(1) {
                for (k, &v) in older {
                    let cur = merged.get(k).copied().unwrap_or(0);
                    merged.insert(k.clone(), cur.max(v));
                }
            }
            let act = if existing.is_some() {
                LegacyMigrationAction::Replace
            } else {
                LegacyMigrationAction::Create
            };
            (act, Some(merged), "migrating module event cursors".to_string())
        }
        (Some(tgt), LegacyConflictPolicy::KeepTarget) => {
            if &tgt == primary {
                (
                    LegacyMigrationAction::SkipUnchanged,
                    None,
                    "target module event cursors already match legacy profile".to_string(),
                )
            } else {
                (
                    LegacyMigrationAction::SkipConflict,
                    None,
                    "target module event cursors differ; kept per KeepTarget policy".to_string(),
                )
            }
        }
        (Some(mut tgt), LegacyConflictPolicy::MergePreferTarget) => {
            let mut changed = false;
            for src in &parsed {
                for (k, &v) in src {
                    match tgt.get(k).copied() {
                        Some(cur) if cur >= v => {}
                        _ => {
                            tgt.insert(k.clone(), v);
                            changed = true;
                        }
                    }
                }
            }
            if changed {
                (
                    LegacyMigrationAction::Merge,
                    Some(tgt),
                    "merged module event cursors keeping high-water mark".to_string(),
                )
            } else {
                (
                    LegacyMigrationAction::SkipUnchanged,
                    None,
                    "target module event cursors are already at or ahead of legacy".to_string(),
                )
            }
        }
        (Some(tgt), LegacyConflictPolicy::OverwriteWithLegacy) => {
            if &tgt == primary {
                (
                    LegacyMigrationAction::SkipUnchanged,
                    None,
                    "target module event cursors already match legacy profile".to_string(),
                )
            } else {
                (
                    LegacyMigrationAction::Replace,
                    Some(primary.clone()),
                    "replacing target module event cursors with legacy profile".to_string(),
                )
            }
        }
    };

    let serialized = next_map
        .as_ref()
        .map(|m| {
            let plain: BTreeMap<String, u64> =
                m.iter().map(|(k, &v)| (k.0.clone(), v)).collect();
            serde_json::to_vec_pretty(&plain).map_err(|s| StorageError::Json { path: None, source: s })
        })
        .transpose();
    let count = next_map.as_ref().unwrap_or(primary).len();
    finalize_json_plan_item(
        LegacyArtifactKind::ModuleEventCursors,
        rel,
        source_paths,
        action,
        reason,
        serialized,
        target_sha,
        None,
        Some(count),
        warnings,
        false,
        items,
        writes,
    );
}

fn parse_event_history_bytes(bytes: &[u8], path: &Path) -> Result<(Vec<ModuleEventRecord>, Vec<String>)> {
    let text = strip_bom_utf8(bytes, path)?;
    let mut records = Vec::new();
    let mut warnings = Vec::new();
    let mut non_blank = 0usize;
    for (idx, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        non_blank += 1;
        match serde_json::from_str::<ModuleEventRecord>(line) {
            Ok(rec) => records.push(rec),
            Err(err) => warnings.push(format!(
                "skipped malformed event line {} in '{}': {err}",
                idx + 1,
                path.display()
            )),
        }
    }
    if non_blank > 0 && records.is_empty() {
        return Err(StorageError::invalid_data(
            path,
            "all event history lines are malformed",
        ));
    }
    Ok((records, warnings))
}

fn plan_module_event_histories(
    roots: &[PathBuf],
    target_paths: &RuntimePaths,
    options: &LegacyMigrationOptions,
    items: &mut Vec<LegacyMigrationItem>,
    writes: &mut Vec<PlannedWrite>,
    excluded: &mut Vec<LegacyExcludedEntry>,
) {
    let mut by_stem: BTreeMap<CiString, Vec<PathBuf>> = BTreeMap::new();
    for root in roots {
        let dir = root.join("state").join("module-events");
        if !dir.is_dir() {
            continue;
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        let mut sorted: Vec<_> = entries.flatten().collect();
        sorted.sort_by_key(|e| e.file_name());
        for entry in sorted {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            let rel = format!("state/module-events/{name}");
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                excluded.push(LegacyExcludedEntry {
                    source_path: path,
                    relative_path: rel,
                    reason: "symlink skipped for safety".to_string(),
                });
                continue;
            }
            if !meta.is_file() {
                continue;
            }
            if name.ends_with(".tmp") {
                excluded.push(LegacyExcludedEntry {
                    source_path: path,
                    relative_path: rel,
                    reason: "temporary file skipped".to_string(),
                });
                continue;
            }
            if name.contains(".unreadable-") {
                excluded.push(LegacyExcludedEntry {
                    source_path: path,
                    relative_path: rel,
                    reason: "corrupt-data preservation copy skipped".to_string(),
                });
                continue;
            }
            let Some(stem) = name.strip_suffix(".jsonl") else {
                continue;
            };
            if stem.is_empty() {
                continue;
            }
            let safe_stem = safe_file_name(stem);
            by_stem
                .entry(CiString(safe_stem))
                .or_default()
                .push(path);
        }
    }

    let limit = options.max_events_per_module.max(1);
    for (stem_key, source_paths) in by_stem {
        let rel = format!("state/module-events/{}.jsonl", stem_key.0);
        let mut parsed_sets: Vec<Vec<ModuleEventRecord>> = Vec::new();
        let mut warnings = Vec::new();
        for p in &source_paths {
            match read_regular_file_bytes(p).and_then(|b| parse_event_history_bytes(&b, p)) {
                Ok((recs, w)) => {
                    warnings.extend(w);
                    parsed_sets.push(recs);
                }
                Err(err) => {
                    warnings.push(format!("invalid event history '{}': {err}", p.display()));
                }
            }
        }
        if parsed_sets.is_empty() {
            items.push(LegacyMigrationItem {
                kind: LegacyArtifactKind::ModuleEventHistory,
                relative_path: rel,
                source_paths,
                action: LegacyMigrationAction::SkipInvalid,
                reason: "no valid module event history lines found".to_string(),
                source_sha256: None,
                target_sha256: None,
                shortcut_version: None,
                item_count: None,
                warnings,
            });
            continue;
        }

        let target_path = match target_paths.resolve_path(Path::new(&rel)) {
            Ok(p) => p,
            Err(err) => {
                items.push(invalid_item(
                    LegacyArtifactKind::ModuleEventHistory,
                    rel,
                    source_paths,
                    err.to_string(),
                ));
                continue;
            }
        };
        let existing = match read_optional_bytes(&target_path) {
            Ok(b) => b,
            Err(err) => {
                items.push(invalid_item(
                    LegacyArtifactKind::ModuleEventHistory,
                    rel,
                    source_paths,
                    format!("target unreadable: {err}"),
                ));
                continue;
            }
        };
        let existing_recs = match &existing {
            Some(bytes) => match parse_event_history_bytes(bytes, &target_path) {
                Ok((r, _)) => Some(r),
                Err(err) => {
                    if options.conflict_policy != LegacyConflictPolicy::OverwriteWithLegacy {
                        warnings.push(format!("existing target is invalid: {err}"));
                        items.push(LegacyMigrationItem {
                            kind: LegacyArtifactKind::ModuleEventHistory,
                            relative_path: rel,
                            source_paths,
                            action: LegacyMigrationAction::SkipConflict,
                            reason: "existing target event history is corrupt; kept untouched"
                                .to_string(),
                            source_sha256: None,
                            target_sha256: Some(sha256_hex(bytes)),
                            shortcut_version: None,
                            item_count: None,
                            warnings,
                        });
                        continue;
                    }
                    None
                }
            },
            None => None,
        };

        let target_sha = existing.as_ref().map(|b| sha256_hex(b));
        let primary_norm = normalize_event_records(parsed_sets[0].clone(), limit);
        let (action, next_recs, reason) = match (existing_recs, options.conflict_policy) {
            (None, _) => {
                let mut combined = parsed_sets[0].clone();
                for extra_set in parsed_sets.iter().skip(1) {
                    combined.extend(extra_set.clone());
                }
                let normalized = normalize_event_records(combined, limit);
                let act = if existing.is_some() {
                    LegacyMigrationAction::Replace
                } else {
                    LegacyMigrationAction::Create
                };
                (
                    act,
                    Some(normalized),
                    "migrating module event history".to_string(),
                )
            }
            (Some(tgt), LegacyConflictPolicy::KeepTarget) => {
                let tgt_norm = normalize_event_records(tgt, limit);
                if tgt_norm == primary_norm {
                    (
                        LegacyMigrationAction::SkipUnchanged,
                        None,
                        "target event history already matches legacy profile".to_string(),
                    )
                } else {
                    (
                        LegacyMigrationAction::SkipConflict,
                        None,
                        "target event history differs; kept per KeepTarget policy".to_string(),
                    )
                }
            }
            (Some(tgt), LegacyConflictPolicy::MergePreferTarget) => {
                let tgt_norm = normalize_event_records(tgt.clone(), limit);
                let mut combined = tgt;
                for extra_set in &parsed_sets {
                    combined.extend(extra_set.clone());
                }
                let merged = normalize_event_records(combined, limit);
                if merged == tgt_norm {
                    (
                        LegacyMigrationAction::SkipUnchanged,
                        None,
                        "target event history already covers legacy profile".to_string(),
                    )
                } else {
                    (
                        LegacyMigrationAction::Merge,
                        Some(merged),
                        "merged deduplicated module event history".to_string(),
                    )
                }
            }
            (Some(tgt), LegacyConflictPolicy::OverwriteWithLegacy) => {
                let tgt_norm = normalize_event_records(tgt, limit);
                if tgt_norm == primary_norm {
                    (
                        LegacyMigrationAction::SkipUnchanged,
                        None,
                        "target event history already matches legacy profile".to_string(),
                    )
                } else {
                    (
                        LegacyMigrationAction::Replace,
                        Some(primary_norm.clone()),
                        "replacing target event history with legacy profile".to_string(),
                    )
                }
            }
        };

        let count = next_recs.as_ref().unwrap_or(&primary_norm).len();
        finalize_json_plan_item(
            LegacyArtifactKind::ModuleEventHistory,
            &rel,
            source_paths,
            action,
            reason,
            next_recs.as_deref().map(encode_jsonl_bytes).transpose(),
            target_sha,
            None,
            Some(count),
            warnings,
            false,
            items,
            writes,
        );
    }
}

fn normalize_event_records(records: Vec<ModuleEventRecord>, limit: usize) -> Vec<ModuleEventRecord> {
    let mut seen: BTreeMap<(CiString, u64), ModuleEventRecord> = BTreeMap::new();
    for rec in records {
        let key = (CiString(rec.module_id.clone()), rec.seq);
        seen.entry(key).or_insert(rec);
    }
    let mut out: Vec<ModuleEventRecord> = seen.into_values().collect();
    out.sort_by(|a, b| {
        a.seq
            .cmp(&b.seq)
            .then_with(|| a.time.cmp(&b.time))
            .then_with(|| cmp_ignore_case(&a.module_id, &b.module_id))
    });
    if out.len() > limit {
        let overflow = out.len() - limit;
        out.drain(..overflow);
    }
    out
}

fn parse_notification_read_state_bytes(
    bytes: &[u8],
    path: &Path,
    max_entries: usize,
) -> Result<NotificationReadStateSnapshot> {
    let text = strip_bom_utf8(bytes, path)?;
    let val: Value = serde_json::from_str(text).map_err(|source| StorageError::json(path, source))?;
    let Some(obj) = val.as_object() else {
        return Err(StorageError::invalid_data(
            path,
            "notification-read-state.json must be a JSON object",
        ));
    };
    let revision = obj
        .get("revision")
        .or_else(|| obj.get("Revision"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let read_ids = match obj.get("readIds").or_else(|| obj.get("ReadIds")) {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(arr)) => {
            dedup_strings_ci_keep_order(parse_string_list_strict(arr, path, "readIds")?)
        }
        Some(_) => {
            return Err(StorageError::invalid_data(
                path,
                "readIds must be a JSON array of strings",
            ));
        }
    };
    let unread_ids = match obj.get("unreadIds").or_else(|| obj.get("UnreadIds")) {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(arr)) => {
            dedup_strings_ci_keep_order(parse_string_list_strict(arr, path, "unreadIds")?)
        }
        Some(_) => {
            return Err(StorageError::invalid_data(
                path,
                "unreadIds must be a JSON array of strings",
            ));
        }
    };
    let read_all_before = match obj
        .get("readAllBefore")
        .or_else(|| obj.get("ReadAllBefore"))
    {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.trim().is_empty() => None,
        Some(Value::String(s)) => {
            Some(normalize_to_utc_rfc3339(s).ok_or_else(|| {
                StorageError::invalid_data(
                    path,
                    format!("invalid readAllBefore RFC 3339 timestamp: '{s}'"),
                )
            })?)
        }
        Some(_) => {
            return Err(StorageError::invalid_data(
                path,
                "readAllBefore must be an RFC 3339 string or null",
            ));
        }
    };
    let updated_at = obj
        .get("updatedAt")
        .or_else(|| obj.get("UpdatedAt"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned)
        .unwrap_or_else(now_utc_rfc3339);

    let mut extra = BTreeMap::new();
    for (k, v) in obj {
        if !matches!(
            k.as_str(),
            "revision"
                | "Revision"
                | "readIds"
                | "ReadIds"
                | "unreadIds"
                | "UnreadIds"
                | "readAllBefore"
                | "ReadAllBefore"
                | "updatedAt"
                | "UpdatedAt"
        ) {
            extra.insert(k.clone(), v.clone());
        }
    }

    let mut snap = NotificationReadStateSnapshot {
        revision,
        read_ids,
        unread_ids,
        read_all_before,
        updated_at,
        extra,
    };
    cap_tail(&mut snap.read_ids, max_entries.max(1));
    cap_tail(&mut snap.unread_ids, max_entries.max(1));
    Ok(snap)
}

fn plan_notification_read_state(
    roots: &[PathBuf],
    target_paths: &RuntimePaths,
    options: &LegacyMigrationOptions,
    items: &mut Vec<LegacyMigrationItem>,
    writes: &mut Vec<PlannedWrite>,
) {
    let rel = "state/notification-read-state.json";
    let max_ids = options.max_notification_read_state_ids.max(1);
    let (source_paths, parsed, mut warnings) =
        collect_parsed_sources(roots, rel, |b, p| parse_notification_read_state_bytes(b, p, max_ids));
    if source_paths.is_empty() {
        return;
    }
    if parsed.is_empty() {
        items.push(LegacyMigrationItem {
            kind: LegacyArtifactKind::NotificationReadState,
            relative_path: rel.to_string(),
            source_paths,
            action: LegacyMigrationAction::SkipInvalid,
            reason: "no valid notification-read-state.json found".to_string(),
            source_sha256: None,
            target_sha256: None,
            shortcut_version: None,
            item_count: None,
            warnings,
        });
        return;
    }

    let target_path = target_paths.notification_read_state_path();
    let existing = match read_optional_bytes(&target_path) {
        Ok(b) => b,
        Err(err) => {
            items.push(invalid_item(
                LegacyArtifactKind::NotificationReadState,
                rel.to_string(),
                source_paths,
                format!("target unreadable: {err}"),
            ));
            return;
        }
    };
    let existing_doc = match &existing {
        Some(bytes) => match parse_notification_read_state_bytes(bytes, &target_path, max_ids) {
            Ok(doc) => Some(doc),
            Err(err) => {
                if options.conflict_policy != LegacyConflictPolicy::OverwriteWithLegacy {
                    warnings.push(format!("existing target is invalid: {err}"));
                    items.push(LegacyMigrationItem {
                        kind: LegacyArtifactKind::NotificationReadState,
                        relative_path: rel.to_string(),
                        source_paths,
                        action: LegacyMigrationAction::SkipConflict,
                        reason:
                            "existing target notification-read-state.json is corrupt; kept untouched"
                                .to_string(),
                        source_sha256: None,
                        target_sha256: Some(sha256_hex(bytes)),
                        shortcut_version: None,
                        item_count: None,
                        warnings,
                    });
                    return;
                }
                None
            }
        },
        None => None,
    };

    let target_sha = existing.as_ref().map(|b| sha256_hex(b));
    let primary = &parsed[0];
    let (action, next_doc, reason) = match (existing_doc, options.conflict_policy) {
        (None, _) => {
            let mut merged = primary.clone();
            for older in parsed.iter().skip(1) {
                merge_notification_read_state_into(&mut merged, older, max_ids);
            }
            let act = if existing.is_some() {
                LegacyMigrationAction::Replace
            } else {
                LegacyMigrationAction::Create
            };
            (
                act,
                Some(merged),
                "migrating notification read state".to_string(),
            )
        }
        (Some(tgt), LegacyConflictPolicy::KeepTarget) => {
            if notification_read_state_equal(&tgt, primary) {
                (
                    LegacyMigrationAction::SkipUnchanged,
                    None,
                    "target notification read state already matches legacy profile".to_string(),
                )
            } else {
                (
                    LegacyMigrationAction::SkipConflict,
                    None,
                    "target notification read state differs; kept per KeepTarget policy"
                        .to_string(),
                )
            }
        }
        (Some(mut tgt), LegacyConflictPolicy::MergePreferTarget) => {
            let mut changed = false;
            for src in &parsed {
                if merge_notification_read_state_into(&mut tgt, src, max_ids) {
                    changed = true;
                }
            }
            if changed {
                tgt.revision += 1;
                tgt.updated_at = now_utc_rfc3339();
                (
                    LegacyMigrationAction::Merge,
                    Some(tgt),
                    "merged notification read/unread markers preserving target choices".to_string(),
                )
            } else {
                (
                    LegacyMigrationAction::SkipUnchanged,
                    None,
                    "target notification read state already covers legacy profile".to_string(),
                )
            }
        }
        (Some(tgt), LegacyConflictPolicy::OverwriteWithLegacy) => {
            if notification_read_state_equal(&tgt, primary) && tgt.revision == primary.revision {
                (
                    LegacyMigrationAction::SkipUnchanged,
                    None,
                    "target notification read state already matches legacy profile".to_string(),
                )
            } else {
                (
                    LegacyMigrationAction::Replace,
                    Some(primary.clone()),
                    "replacing target notification read state with legacy profile".to_string(),
                )
            }
        }
    };

    let c = next_doc.as_ref().unwrap_or(primary);
    let count = c.read_ids.len() + c.unread_ids.len() + usize::from(c.read_all_before.is_some());
    finalize_json_plan_item(
        LegacyArtifactKind::NotificationReadState,
        rel,
        source_paths,
        action,
        reason,
        next_doc
            .as_ref()
            .map(|d| serde_json::to_vec_pretty(d).map_err(|s| StorageError::Json { path: None, source: s }))
            .transpose(),
        target_sha,
        None,
        Some(count),
        warnings,
        false,
        items,
        writes,
    );
}

fn notification_read_state_equal(
    a: &NotificationReadStateSnapshot,
    b: &NotificationReadStateSnapshot,
) -> bool {
    a.read_ids == b.read_ids
        && a.unread_ids == b.unread_ids
        && a.read_all_before == b.read_all_before
        && a.extra == b.extra
}

fn merge_notification_read_state_into(
    target: &mut NotificationReadStateSnapshot,
    source: &NotificationReadStateSnapshot,
    max_entries: usize,
) -> bool {
    let mut changed = false;
    if target.read_all_before.is_none() {
        if let Some(wm) = &source.read_all_before {
            target.read_all_before = Some(wm.clone());
            changed = true;
        }
    }
    for id in &source.unread_ids {
        let already_decided = target.read_ids.iter().any(|x| eq_ignore_case(x, id))
            || target.unread_ids.iter().any(|x| eq_ignore_case(x, id));
        if !already_decided {
            target.unread_ids.push(id.clone());
            changed = true;
        }
    }
    for id in &source.read_ids {
        let already_decided = target.read_ids.iter().any(|x| eq_ignore_case(x, id))
            || target.unread_ids.iter().any(|x| eq_ignore_case(x, id));
        if !already_decided {
            target.read_ids.push(id.clone());
            changed = true;
        }
    }
    cap_tail(&mut target.read_ids, max_entries);
    cap_tail(&mut target.unread_ids, max_entries);
    for (k, v) in &source.extra {
        if !target.extra.contains_key(k) {
            target.extra.insert(k.clone(), v.clone());
            changed = true;
        }
    }
    changed
}

fn parse_legacy_notification_record(val: Value, path: &Path) -> Result<NotificationRecord> {
    let Some(obj) = val.as_object() else {
        return Err(StorageError::invalid_data(
            path,
            "notification record must be a JSON object",
        ));
    };
    let id = obj
        .get("id")
        .or_else(|| obj.get("Id"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| StorageError::invalid_data(path, "notification record missing id"))?
        .to_owned();
    let time = obj
        .get("time")
        .or_else(|| obj.get("Time"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| StorageError::invalid_data(path, "notification record missing time"))?
        .to_owned();
    let module_id = obj
        .get("moduleId")
        .or_else(|| obj.get("ModuleId"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let level = obj
        .get("level")
        .or_else(|| obj.get("Level"))
        .and_then(Value::as_str)
        .unwrap_or("info")
        .to_owned();
    let raw_title = obj
        .get("title")
        .or_else(|| obj.get("Title"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let raw_body = obj
        .get("body")
        .or_else(|| obj.get("Body"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let title = redact_log_message(raw_title);
    let body = redact_log_message(raw_body);
    let is_read = obj
        .get("isRead")
        .or_else(|| obj.get("IsRead"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let is_truncated = obj
        .get("isTruncated")
        .or_else(|| obj.get("IsTruncated"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let is_retained = obj
        .get("isRetained")
        .or_else(|| obj.get("IsRetained"))
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let computed_bytes = RECORD_OVERHEAD_BYTES
        + utf16_bytes(&id)
        + utf16_bytes(&module_id)
        + utf16_bytes(&level)
        + utf16_bytes(&title)
        + utf16_bytes(&body);
    let original_bytes = obj
        .get("originalBytes")
        .or_else(|| obj.get("OriginalBytes"))
        .and_then(Value::as_u64)
        .unwrap_or(computed_bytes);
    let retained_bytes = obj
        .get("retainedBytes")
        .or_else(|| obj.get("RetainedBytes"))
        .and_then(Value::as_u64)
        .unwrap_or(computed_bytes);
    Ok(NotificationRecord {
        id,
        time,
        module_id,
        level,
        title,
        body,
        is_read,
        is_truncated,
        is_retained,
        original_bytes,
        retained_bytes,
    })
}

fn parse_notification_history_bytes(
    bytes: &[u8],
    path: &Path,
) -> Result<(Vec<NotificationRecord>, Vec<String>)> {
    let text = strip_bom_utf8(bytes, path)?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let mut records = Vec::new();
    let mut warnings = Vec::new();

    if trimmed.starts_with('[') {
        let arr: Vec<Value> =
            serde_json::from_str(trimmed).map_err(|source| StorageError::json(path, source))?;
        for (idx, item) in arr.into_iter().enumerate() {
            match parse_legacy_notification_record(item, path) {
                Ok(rec) => records.push(rec),
                Err(err) => warnings.push(format!(
                    "skipped invalid notification item {} in '{}': {err}",
                    idx + 1,
                    path.display()
                )),
            }
        }
        return Ok((records, warnings));
    }

    let mut non_blank = 0usize;
    for (idx, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        non_blank += 1;
        let parsed_val: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(err) => {
                warnings.push(format!(
                    "skipped malformed notification line {} in '{}': {err}",
                    idx + 1,
                    path.display()
                ));
                continue;
            }
        };
        match parse_legacy_notification_record(parsed_val, path) {
            Ok(rec) => records.push(rec),
            Err(err) => warnings.push(format!(
                "skipped invalid notification line {} in '{}': {err}",
                idx + 1,
                path.display()
            )),
        }
    }
    if non_blank > 0 && records.is_empty() {
        return Err(StorageError::invalid_data(
            path,
            "all notification history records are invalid",
        ));
    }
    Ok((records, warnings))
}

fn plan_notification_history(
    roots: &[PathBuf],
    target_paths: &RuntimePaths,
    options: &LegacyMigrationOptions,
    items: &mut Vec<LegacyMigrationItem>,
    writes: &mut Vec<PlannedWrite>,
) {
    let rel = "state/notification-history.jsonl";
    let mut source_paths = Vec::new();
    let mut parsed_sets = Vec::new();
    let mut warnings = Vec::new();

    for root in roots {
        for name in NOTIFICATION_HISTORY_CANDIDATES {
            let candidate = root.join("state").join(name);
            if fs::symlink_metadata(&candidate).is_err() {
                continue;
            }
            source_paths.push(candidate.clone());
            match read_regular_file_bytes(&candidate)
                .and_then(|b| parse_notification_history_bytes(&b, &candidate))
            {
                Ok((recs, w)) => {
                    warnings.extend(w);
                    parsed_sets.push(recs);
                }
                Err(err) => warnings.push(format!(
                    "invalid notification history '{}': {err}",
                    candidate.display()
                )),
            }
        }
    }

    if let Some(explicit) = &options.notification_history_path {
        if fs::symlink_metadata(explicit).is_ok() {
            source_paths.push(explicit.clone());
            match read_regular_file_bytes(explicit)
                .and_then(|b| parse_notification_history_bytes(&b, explicit))
            {
                Ok((recs, w)) => {
                    warnings.extend(w);
                    parsed_sets.push(recs);
                }
                Err(err) => warnings.push(format!(
                    "invalid explicit notification history '{}': {err}",
                    explicit.display()
                )),
            }
        } else {
            warnings.push(format!(
                "configured notification history '{}' does not exist",
                explicit.display()
            ));
        }
    }

    if source_paths.is_empty() {
        return;
    }
    if parsed_sets.is_empty() {
        items.push(LegacyMigrationItem {
            kind: LegacyArtifactKind::NotificationHistory,
            relative_path: rel.to_string(),
            source_paths,
            action: LegacyMigrationAction::SkipInvalid,
            reason: "no valid notification history archive found".to_string(),
            source_sha256: None,
            target_sha256: None,
            shortcut_version: None,
            item_count: None,
            warnings,
        });
        return;
    }

    let limit = options.max_notification_history_entries.max(1);
    let target_path = target_paths.notification_history_path();
    let existing = match read_optional_bytes(&target_path) {
        Ok(b) => b,
        Err(err) => {
            items.push(invalid_item(
                LegacyArtifactKind::NotificationHistory,
                rel.to_string(),
                source_paths,
                format!("target unreadable: {err}"),
            ));
            return;
        }
    };
    let existing_recs = match &existing {
        Some(bytes) => match parse_notification_history_bytes(bytes, &target_path) {
            Ok((r, _)) => Some(r),
            Err(err) => {
                if options.conflict_policy != LegacyConflictPolicy::OverwriteWithLegacy {
                    warnings.push(format!("existing target is invalid: {err}"));
                    items.push(LegacyMigrationItem {
                        kind: LegacyArtifactKind::NotificationHistory,
                        relative_path: rel.to_string(),
                        source_paths,
                        action: LegacyMigrationAction::SkipConflict,
                        reason: "existing target notification history is corrupt; kept untouched"
                            .to_string(),
                        source_sha256: None,
                        target_sha256: Some(sha256_hex(bytes)),
                        shortcut_version: None,
                        item_count: None,
                        warnings,
                    });
                    return;
                }
                None
            }
        },
        None => None,
    };

    let target_sha = existing.as_ref().map(|b| sha256_hex(b));
    let mut combined_sources = Vec::new();
    for set in &parsed_sets {
        combined_sources.extend(set.clone());
    }
    let sources_norm = normalize_notifications(combined_sources, limit);

    let (action, next_recs, reason) = match (existing_recs, options.conflict_policy) {
        (None, _) => {
            let act = if existing.is_some() {
                LegacyMigrationAction::Replace
            } else {
                LegacyMigrationAction::Create
            };
            (
                act,
                Some(sources_norm.clone()),
                "migrating redacted notification history archive".to_string(),
            )
        }
        (Some(tgt), LegacyConflictPolicy::KeepTarget) => {
            let tgt_norm = normalize_notifications(tgt, limit);
            if tgt_norm == sources_norm {
                (
                    LegacyMigrationAction::SkipUnchanged,
                    None,
                    "target notification history already matches legacy archive".to_string(),
                )
            } else {
                (
                    LegacyMigrationAction::SkipConflict,
                    None,
                    "target notification history differs; kept per KeepTarget policy".to_string(),
                )
            }
        }
        (Some(tgt), LegacyConflictPolicy::MergePreferTarget) => {
            let tgt_norm = normalize_notifications(tgt.clone(), limit);
            let mut combined = tgt;
            combined.extend(sources_norm.clone());
            let merged = normalize_notifications(combined, limit);
            if merged == tgt_norm {
                (
                    LegacyMigrationAction::SkipUnchanged,
                    None,
                    "target notification history already covers legacy archive".to_string(),
                )
            } else {
                (
                    LegacyMigrationAction::Merge,
                    Some(merged),
                    "merged deduplicated redacted notification history".to_string(),
                )
            }
        }
        (Some(tgt), LegacyConflictPolicy::OverwriteWithLegacy) => {
            let tgt_norm = normalize_notifications(tgt, limit);
            if tgt_norm == sources_norm {
                (
                    LegacyMigrationAction::SkipUnchanged,
                    None,
                    "target notification history already matches legacy archive".to_string(),
                )
            } else {
                (
                    LegacyMigrationAction::Replace,
                    Some(sources_norm.clone()),
                    "replacing target notification history with legacy archive".to_string(),
                )
            }
        }
    };

    let count = next_recs.as_ref().unwrap_or(&sources_norm).len();
    finalize_json_plan_item(
        LegacyArtifactKind::NotificationHistory,
        rel,
        source_paths,
        action,
        reason,
        next_recs.as_deref().map(encode_jsonl_bytes).transpose(),
        target_sha,
        None,
        Some(count),
        warnings,
        false,
        items,
        writes,
    );
}

fn normalize_notifications(
    records: Vec<NotificationRecord>,
    limit: usize,
) -> Vec<NotificationRecord> {
    let mut by_id: BTreeMap<String, NotificationRecord> = BTreeMap::new();
    for rec in records {
        by_id.entry(rec.id.clone()).or_insert(rec);
    }
    let mut out: Vec<NotificationRecord> = by_id.into_values().collect();
    out.sort_by(|a, b| {
        let at = parse_rfc3339_to_unix_nanos(&a.time);
        let bt = parse_rfc3339_to_unix_nanos(&b.time);
        at.cmp(&bt)
            .then_with(|| a.time.cmp(&b.time))
            .then_with(|| a.id.cmp(&b.id))
    });
    if out.len() > limit {
        let overflow = out.len() - limit;
        out.drain(..overflow);
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct DevSourceMappingDoc {
    #[serde(rename = "Name", alias = "name", default)]
    name: String,
    #[serde(rename = "SourceDir", alias = "sourceDir", default)]
    source_dir: String,
    #[serde(rename = "TargetDir", alias = "targetDir", default)]
    target_dir: String,
    #[serde(
        rename = "ToolId",
        alias = "toolId",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    tool_id: Option<String>,
    #[serde(rename = "FilePatterns", alias = "filePatterns", default)]
    file_patterns: Vec<String>,
    #[serde(flatten)]
    extra: BTreeMap<String, Value>,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct DevSourceSettingsDoc {
    #[serde(rename = "Enabled", alias = "enabled", default)]
    enabled: bool,
    #[serde(rename = "SyncOnRefresh", alias = "syncOnRefresh", default = "default_true")]
    sync_on_refresh: bool,
    #[serde(rename = "Mappings", alias = "mappings", default)]
    mappings: Vec<DevSourceMappingDoc>,
    #[serde(flatten)]
    extra: BTreeMap<String, Value>,
}

fn parse_dev_source_bytes(bytes: &[u8], path: &Path) -> Result<DevSourceSettingsDoc> {
    let text = strip_bom_utf8(bytes, path)?;
    let val: Value = serde_json::from_str(text).map_err(|source| StorageError::json(path, source))?;
    if !val.is_object() {
        return Err(StorageError::invalid_data(
            path,
            "dev-source-mappings.json must be a JSON object",
        ));
    }
    serde_json::from_value(val).map_err(|source| StorageError::json(path, source))
}

fn plan_dev_source_mappings(
    roots: &[PathBuf],
    target_paths: &RuntimePaths,
    options: &LegacyMigrationOptions,
    items: &mut Vec<LegacyMigrationItem>,
    writes: &mut Vec<PlannedWrite>,
) {
    let rel = "state/dev-source-mappings.json";
    let (source_paths, parsed, mut warnings) =
        collect_parsed_sources(roots, rel, parse_dev_source_bytes);
    if source_paths.is_empty() {
        return;
    }
    if parsed.is_empty() {
        items.push(LegacyMigrationItem {
            kind: LegacyArtifactKind::DevSourceMappings,
            relative_path: rel.to_string(),
            source_paths,
            action: LegacyMigrationAction::SkipInvalid,
            reason: "no valid legacy dev-source-mappings.json found".to_string(),
            source_sha256: None,
            target_sha256: None,
            shortcut_version: None,
            item_count: None,
            warnings,
        });
        return;
    }

    let target_path = target_paths.dev_source_mappings_path();
    let existing = match read_optional_bytes(&target_path) {
        Ok(b) => b,
        Err(err) => {
            items.push(invalid_item(
                LegacyArtifactKind::DevSourceMappings,
                rel.to_string(),
                source_paths,
                format!("target unreadable: {err}"),
            ));
            return;
        }
    };
    let existing_doc = match &existing {
        Some(bytes) => match parse_dev_source_bytes(bytes, &target_path) {
            Ok(doc) => Some(doc),
            Err(err) => {
                if options.conflict_policy != LegacyConflictPolicy::OverwriteWithLegacy {
                    warnings.push(format!("existing target is invalid: {err}"));
                    items.push(LegacyMigrationItem {
                        kind: LegacyArtifactKind::DevSourceMappings,
                        relative_path: rel.to_string(),
                        source_paths,
                        action: LegacyMigrationAction::SkipConflict,
                        reason:
                            "existing target dev-source-mappings.json is corrupt; kept untouched"
                                .to_string(),
                        source_sha256: None,
                        target_sha256: Some(sha256_hex(bytes)),
                        shortcut_version: None,
                        item_count: None,
                        warnings,
                    });
                    return;
                }
                None
            }
        },
        None => None,
    };

    let target_sha = existing.as_ref().map(|b| sha256_hex(b));
    let primary = &parsed[0];
    let (action, next_doc, reason) = match (existing_doc, options.conflict_policy) {
        (None, _) => {
            let mut merged = primary.clone();
            for older in parsed.iter().skip(1) {
                merge_dev_source_into(&mut merged, older);
            }
            let act = if existing.is_some() {
                LegacyMigrationAction::Replace
            } else {
                LegacyMigrationAction::Create
            };
            (act, Some(merged), "migrating dev source mappings".to_string())
        }
        (Some(tgt), LegacyConflictPolicy::KeepTarget) => {
            if &tgt == primary {
                (
                    LegacyMigrationAction::SkipUnchanged,
                    None,
                    "target dev source mappings already match legacy profile".to_string(),
                )
            } else {
                (
                    LegacyMigrationAction::SkipConflict,
                    None,
                    "target dev source mappings differ; kept per KeepTarget policy".to_string(),
                )
            }
        }
        (Some(mut tgt), LegacyConflictPolicy::MergePreferTarget) => {
            let mut changed = false;
            for src in &parsed {
                if merge_dev_source_into(&mut tgt, src) {
                    changed = true;
                }
            }
            if changed {
                (
                    LegacyMigrationAction::Merge,
                    Some(tgt),
                    "merged unseen legacy dev source mappings".to_string(),
                )
            } else {
                (
                    LegacyMigrationAction::SkipUnchanged,
                    None,
                    "target dev source mappings already cover legacy profile".to_string(),
                )
            }
        }
        (Some(tgt), LegacyConflictPolicy::OverwriteWithLegacy) => {
            if &tgt == primary {
                (
                    LegacyMigrationAction::SkipUnchanged,
                    None,
                    "target dev source mappings already match legacy profile".to_string(),
                )
            } else {
                (
                    LegacyMigrationAction::Replace,
                    Some(primary.clone()),
                    "replacing target dev source mappings with legacy profile".to_string(),
                )
            }
        }
    };

    let count = next_doc.as_ref().unwrap_or(primary).mappings.len();
    finalize_json_plan_item(
        LegacyArtifactKind::DevSourceMappings,
        rel,
        source_paths,
        action,
        reason,
        next_doc
            .as_ref()
            .map(|d| serde_json::to_vec_pretty(d).map_err(|s| StorageError::Json { path: None, source: s }))
            .transpose(),
        target_sha,
        None,
        Some(count),
        warnings,
        false,
        items,
        writes,
    );
}

fn merge_dev_source_into(target: &mut DevSourceSettingsDoc, source: &DevSourceSettingsDoc) -> bool {
    let mut changed = false;
    for mapping in &source.mappings {
        let exists = target.mappings.iter().any(|m| {
            eq_ignore_case(&m.name, &mapping.name)
                && eq_ignore_case(&m.source_dir, &mapping.source_dir)
                && eq_ignore_case(&m.target_dir, &mapping.target_dir)
        });
        if !exists {
            target.mappings.push(mapping.clone());
            changed = true;
        }
    }
    for (k, v) in &source.extra {
        if !target.extra.contains_key(k) {
            target.extra.insert(k.clone(), v.clone());
            changed = true;
        }
    }
    changed
}

fn parse_mac_bool_bytes(bytes: &[u8], path: &Path) -> Result<bool> {
    let text = strip_bom_utf8(bytes, path)?.trim();
    if eq_ignore_case(text, "true") {
        Ok(true)
    } else if eq_ignore_case(text, "false") {
        Ok(false)
    } else {
        Err(StorageError::invalid_data(
            path,
            format!("expected boolean text ('True' or 'False'), got '{text}'"),
        ))
    }
}

fn plan_mac_bool_preference(
    roots: &[PathBuf],
    target_paths: &RuntimePaths,
    rel: &str,
    kind: LegacyArtifactKind,
    options: &LegacyMigrationOptions,
    items: &mut Vec<LegacyMigrationItem>,
    writes: &mut Vec<PlannedWrite>,
) {
    let (source_paths, parsed, mut warnings) =
        collect_parsed_sources(roots, rel, parse_mac_bool_bytes);
    if source_paths.is_empty() {
        return;
    }
    if parsed.is_empty() {
        items.push(LegacyMigrationItem {
            kind,
            relative_path: rel.to_string(),
            source_paths,
            action: LegacyMigrationAction::SkipInvalid,
            reason: format!("no valid boolean value found in '{rel}'"),
            source_sha256: None,
            target_sha256: None,
            shortcut_version: None,
            item_count: None,
            warnings,
        });
        return;
    }

    let target_path = target_paths.root.join(rel);
    let existing = match read_optional_bytes(&target_path) {
        Ok(b) => b,
        Err(err) => {
            items.push(invalid_item(
                kind,
                rel.to_string(),
                source_paths,
                format!("target unreadable: {err}"),
            ));
            return;
        }
    };
    let existing_bool = match &existing {
        Some(bytes) => match parse_mac_bool_bytes(bytes, &target_path) {
            Ok(b) => Some(b),
            Err(err) => {
                if options.conflict_policy != LegacyConflictPolicy::OverwriteWithLegacy {
                    warnings.push(format!("existing target is invalid: {err}"));
                    items.push(LegacyMigrationItem {
                        kind,
                        relative_path: rel.to_string(),
                        source_paths,
                        action: LegacyMigrationAction::SkipConflict,
                        reason: format!("existing '{rel}' is invalid; kept untouched"),
                        source_sha256: None,
                        target_sha256: Some(sha256_hex(bytes)),
                        shortcut_version: None,
                        item_count: None,
                        warnings,
                    });
                    return;
                }
                None
            }
        },
        None => None,
    };

    let target_sha = existing.as_ref().map(|b| sha256_hex(b));
    let desired = parsed[0];
    let (action, write_val, reason) = match (existing_bool, options.conflict_policy) {
        (None, _) => (
            if existing.is_some() {
                LegacyMigrationAction::Replace
            } else {
                LegacyMigrationAction::Create
            },
            Some(desired),
            format!("migrating macOS preference '{rel}'"),
        ),
        (Some(cur), _) if cur == desired => (
            LegacyMigrationAction::SkipUnchanged,
            None,
            format!("target '{rel}' already matches legacy value"),
        ),
        (Some(_), LegacyConflictPolicy::OverwriteWithLegacy) => (
            LegacyMigrationAction::Replace,
            Some(desired),
            format!("replacing '{rel}' with legacy value"),
        ),
        (Some(_), _) => (
            LegacyMigrationAction::SkipConflict,
            None,
            format!("target '{rel}' differs; kept existing choice"),
        ),
    };

    let source_sha = if let Some(b) = write_val {
        let bytes = if b { b"True".to_vec() } else { b"False".to_vec() };
        let sha = sha256_hex(&bytes);
        writes.push(PlannedWrite {
            relative_path: rel.to_string(),
            backup_existing_as_bak: false,
            payload: WritePayload::Bytes(bytes),
            expected_sha256: sha.clone(),
        });
        Some(sha)
    } else {
        None
    };

    items.push(LegacyMigrationItem {
        kind,
        relative_path: rel.to_string(),
        source_paths,
        action,
        reason,
        source_sha256: source_sha,
        target_sha256: target_sha,
        shortcut_version: None,
        item_count: Some(1),
        warnings,
    });
}

fn plan_module_data_trees(
    roots: &[PathBuf],
    target_paths: &RuntimePaths,
    options: &LegacyMigrationOptions,
    items: &mut Vec<LegacyMigrationItem>,
    writes: &mut Vec<PlannedWrite>,
    excluded: &mut Vec<LegacyExcludedEntry>,
) {
    let mut seen: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
    for root in roots {
        let modules_root = root.join("state").join("modules");
        if !modules_root.is_dir() {
            continue;
        }
        let Ok(entries) = fs::read_dir(&modules_root) else {
            continue;
        };
        let mut sorted: Vec<_> = entries.flatten().collect();
        sorted.sort_by_key(|e| e.file_name());
        for entry in sorted {
            let mod_id = entry.file_name().to_string_lossy().into_owned();
            let mod_dir = entry.path();
            let Ok(meta) = fs::symlink_metadata(&mod_dir) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                excluded.push(LegacyExcludedEntry {
                    source_path: mod_dir,
                    relative_path: format!("state/modules/{mod_id}"),
                    reason: "symlink skipped for safety".to_string(),
                });
                continue;
            }
            if !meta.is_dir() {
                continue;
            }
            if validate_id_segment(&mod_id, "module_id").is_err() {
                excluded.push(LegacyExcludedEntry {
                    source_path: mod_dir,
                    relative_path: format!("state/modules/{mod_id}"),
                    reason: "invalid module directory identifier skipped".to_string(),
                });
                continue;
            }
            let cache_dir = mod_dir.join("cache");
            if fs::symlink_metadata(&cache_dir).is_ok() {
                excluded.push(LegacyExcludedEntry {
                    source_path: cache_dir,
                    relative_path: format!("state/modules/{mod_id}/cache"),
                    reason: "module cache excluded".to_string(),
                });
            }
            let data_dir = mod_dir.join("data");
            if data_dir.is_dir() {
                let prefix = format!("state/modules/{mod_id}/data");
                collect_opaque_files(&data_dir, &prefix, false, excluded, &mut seen);
            }
        }
    }
    plan_opaque_files(
        LegacyArtifactKind::ModuleData,
        seen,
        target_paths,
        options,
        items,
        writes,
    );
}

fn plan_tool_data_trees(
    roots: &[PathBuf],
    target_paths: &RuntimePaths,
    options: &LegacyMigrationOptions,
    items: &mut Vec<LegacyMigrationItem>,
    writes: &mut Vec<PlannedWrite>,
    excluded: &mut Vec<LegacyExcludedEntry>,
) {
    let mut seen: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
    for root in roots {
        let tools_root = root.join("state").join("tools");
        if !tools_root.is_dir() {
            continue;
        }
        let Ok(entries) = fs::read_dir(&tools_root) else {
            continue;
        };
        let mut sorted: Vec<_> = entries.flatten().collect();
        sorted.sort_by_key(|e| e.file_name());
        for entry in sorted {
            let tool_id = entry.file_name().to_string_lossy().into_owned();
            let tool_dir = entry.path();
            let Ok(meta) = fs::symlink_metadata(&tool_dir) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                excluded.push(LegacyExcludedEntry {
                    source_path: tool_dir,
                    relative_path: format!("state/tools/{tool_id}"),
                    reason: "symlink skipped for safety".to_string(),
                });
                continue;
            }
            if !meta.is_dir() {
                continue;
            }
            if validate_id_segment(&tool_id, "tool_id").is_err() {
                excluded.push(LegacyExcludedEntry {
                    source_path: tool_dir,
                    relative_path: format!("state/tools/{tool_id}"),
                    reason: "invalid tool directory identifier skipped".to_string(),
                });
                continue;
            }
            let prefix = format!("state/tools/{tool_id}");
            collect_opaque_files(&tool_dir, &prefix, true, excluded, &mut seen);
        }
    }
    plan_opaque_files(
        LegacyArtifactKind::ToolData,
        seen,
        target_paths,
        options,
        items,
        writes,
    );
}

fn plan_custom_tools_trees(
    roots: &[PathBuf],
    target_paths: &RuntimePaths,
    options: &LegacyMigrationOptions,
    items: &mut Vec<LegacyMigrationItem>,
    writes: &mut Vec<PlannedWrite>,
    excluded: &mut Vec<LegacyExcludedEntry>,
) {
    let mut seen: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
    for root in roots {
        let dir = root.join("custom-tools");
        let Ok(meta) = fs::symlink_metadata(&dir) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            excluded.push(LegacyExcludedEntry {
                source_path: dir,
                relative_path: "custom-tools".to_string(),
                reason: "symlink skipped for safety".to_string(),
            });
            continue;
        }
        if meta.is_dir() {
            collect_opaque_files(&dir, "custom-tools", true, excluded, &mut seen);
        }
    }
    plan_opaque_files(
        LegacyArtifactKind::CustomTool,
        seen,
        target_paths,
        options,
        items,
        writes,
    );
}

fn collect_opaque_files(
    dir: &Path,
    rel_prefix: &str,
    skip_token_files: bool,
    excluded: &mut Vec<LegacyExcludedEntry>,
    out: &mut BTreeMap<String, Vec<PathBuf>>,
) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut sorted: Vec<_> = entries.flatten().collect();
    sorted.sort_by_key(|e| e.file_name());
    for entry in sorted {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        let rel = format!("{rel_prefix}/{name}");
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            excluded.push(LegacyExcludedEntry {
                source_path: path,
                relative_path: rel,
                reason: "symlink skipped for safety".to_string(),
            });
            continue;
        }
        if validate_id_segment(&name, "path_segment").is_err() {
            excluded.push(LegacyExcludedEntry {
                source_path: path,
                relative_path: rel,
                reason: "unsafe path segment skipped".to_string(),
            });
            continue;
        }
        if meta.is_dir() {
            collect_opaque_files(&path, &rel, skip_token_files, excluded, out);
        } else if meta.is_file() {
            if name.ends_with(".tmp") {
                excluded.push(LegacyExcludedEntry {
                    source_path: path,
                    relative_path: rel,
                    reason: "temporary file skipped".to_string(),
                });
                continue;
            }
            if name.contains(".unreadable-") {
                excluded.push(LegacyExcludedEntry {
                    source_path: path,
                    relative_path: rel,
                    reason: "corrupt-data preservation copy skipped".to_string(),
                });
                continue;
            }
            if skip_token_files && (name == "hostcontrol.token" || name.ends_with(".token")) {
                excluded.push(LegacyExcludedEntry {
                    source_path: path,
                    relative_path: rel,
                    reason: "runtime auth token excluded".to_string(),
                });
                continue;
            }
            out.entry(rel).or_default().push(path);
        }
    }
}

fn plan_opaque_files(
    kind: LegacyArtifactKind,
    seen: BTreeMap<String, Vec<PathBuf>>,
    target_paths: &RuntimePaths,
    options: &LegacyMigrationOptions,
    items: &mut Vec<LegacyMigrationItem>,
    writes: &mut Vec<PlannedWrite>,
) {
    for (rel, source_paths) in seen {
        let primary_src = &source_paths[0];
        let src_bytes = match read_regular_file_bytes(primary_src) {
            Ok(b) => b,
            Err(err) => {
                items.push(invalid_item(
                    kind,
                    rel,
                    source_paths,
                    format!("source unreadable: {err}"),
                ));
                continue;
            }
        };
        let src_sha = sha256_hex(&src_bytes);
        let dst = match target_paths.resolve_path(Path::new(&rel)) {
            Ok(p) => p,
            Err(err) => {
                items.push(invalid_item(kind, rel, source_paths, err.to_string()));
                continue;
            }
        };
        let tgt_bytes = match read_optional_bytes(&dst) {
            Ok(b) => b,
            Err(err) => {
                items.push(invalid_item(
                    kind,
                    rel,
                    source_paths,
                    format!("target unreadable: {err}"),
                ));
                continue;
            }
        };
        let tgt_sha = tgt_bytes.as_ref().map(|b| sha256_hex(b));
        let (action, do_write, reason) = match &tgt_sha {
            None => (
                LegacyMigrationAction::Create,
                true,
                "copying legacy data file".to_string(),
            ),
            Some(existing_sha) if *existing_sha == src_sha => (
                LegacyMigrationAction::SkipUnchanged,
                false,
                "target file SHA-256 already matches legacy source".to_string(),
            ),
            Some(_) => match options.conflict_policy {
                LegacyConflictPolicy::OverwriteWithLegacy => (
                    LegacyMigrationAction::Replace,
                    true,
                    "replacing target data file with legacy source".to_string(),
                ),
                LegacyConflictPolicy::KeepTarget | LegacyConflictPolicy::MergePreferTarget => (
                    LegacyMigrationAction::SkipConflict,
                    false,
                    "target data file differs; kept existing file".to_string(),
                ),
            },
        };

        if do_write {
            writes.push(PlannedWrite {
                relative_path: rel.clone(),
                backup_existing_as_bak: false,
                payload: WritePayload::CopyVerified {
                    source_path: primary_src.clone(),
                    expected_sha256: src_sha.clone(),
                },
                expected_sha256: src_sha.clone(),
            });
        }

        items.push(LegacyMigrationItem {
            kind,
            relative_path: rel,
            source_paths,
            action,
            reason,
            source_sha256: Some(src_sha),
            target_sha256: tgt_sha,
            shortcut_version: None,
            item_count: Some(1),
            warnings: Vec::new(),
        });
    }
}

// --- Shared helpers ---

fn collect_parsed_sources<T, F>(
    roots: &[PathBuf],
    rel: &str,
    mut parse: F,
) -> (Vec<PathBuf>, Vec<T>, Vec<String>)
where
    F: FnMut(&[u8], &Path) -> Result<T>,
{
    let mut source_paths = Vec::new();
    let mut parsed = Vec::new();
    let mut warnings = Vec::new();
    for root in roots {
        let candidate = root.join(rel);
        if fs::symlink_metadata(&candidate).is_err() {
            continue;
        }
        source_paths.push(candidate.clone());
        match read_regular_file_bytes(&candidate).and_then(|b| parse(&b, &candidate)) {
            Ok(doc) => parsed.push(doc),
            Err(err) => warnings.push(format!("invalid legacy file '{}': {err}", candidate.display())),
        }
    }
    (source_paths, parsed, warnings)
}

#[allow(clippy::too_many_arguments)]
fn finalize_json_plan_item(
    kind: LegacyArtifactKind,
    rel: &str,
    source_paths: Vec<PathBuf>,
    action: LegacyMigrationAction,
    reason: String,
    serialized: Result<Option<Vec<u8>>>,
    target_sha: Option<String>,
    shortcut_version: Option<LegacyShortcutVersion>,
    item_count: Option<usize>,
    warnings: Vec<String>,
    backup_existing_as_bak: bool,
    items: &mut Vec<LegacyMigrationItem>,
    writes: &mut Vec<PlannedWrite>,
) {
    let bytes_opt = match serialized {
        Ok(b) => b,
        Err(err) => {
            items.push(invalid_item(
                kind,
                rel.to_string(),
                source_paths,
                format!("serialization failed: {err}"),
            ));
            return;
        }
    };
    let source_sha = bytes_opt.map(|bytes| {
        let sha = sha256_hex(&bytes);
        writes.push(PlannedWrite {
            relative_path: rel.to_string(),
            backup_existing_as_bak,
            payload: WritePayload::Bytes(bytes),
            expected_sha256: sha.clone(),
        });
        sha
    });
    items.push(LegacyMigrationItem {
        kind,
        relative_path: rel.to_string(),
        source_paths,
        action,
        reason,
        source_sha256: source_sha,
        target_sha256: target_sha,
        shortcut_version,
        item_count,
        warnings,
    });
}

fn invalid_item(
    kind: LegacyArtifactKind,
    relative_path: String,
    source_paths: Vec<PathBuf>,
    message: String,
) -> LegacyMigrationItem {
    LegacyMigrationItem {
        kind,
        relative_path,
        source_paths,
        action: LegacyMigrationAction::SkipInvalid,
        reason: message.clone(),
        source_sha256: None,
        target_sha256: None,
        shortcut_version: None,
        item_count: None,
        warnings: vec![message],
    }
}

fn encode_jsonl_bytes<T: Serialize>(items: &[T]) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    for item in items {
        serde_json::to_writer(&mut buf, item)
            .map_err(|source| StorageError::Json { path: None, source })?;
        buf.push(b'\n');
    }
    Ok(buf)
}

fn read_regular_file_bytes(path: &Path) -> Result<Vec<u8>> {
    let meta = fs::symlink_metadata(path).map_err(|source| StorageError::io(path, source))?;
    if meta.file_type().is_symlink() {
        return Err(StorageError::invalid_data(
            path,
            "symlinks are not allowed in legacy migration",
        ));
    }
    if !meta.is_file() {
        return Err(StorageError::invalid_data(
            path,
            "path is not a regular file",
        ));
    }
    fs::read(path).map_err(|source| StorageError::io(path, source))
}

fn read_optional_bytes(path: &Path) -> Result<Option<Vec<u8>>> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(StorageError::invalid_data(
                    path,
                    "target path is a symlink; refusing to modify",
                ));
            }
            if !meta.is_file() {
                return Err(StorageError::invalid_data(
                    path,
                    "target path exists and is not a regular file",
                ));
            }
            let bytes = fs::read(path).map_err(|source| StorageError::io(path, source))?;
            Ok(Some(bytes))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(StorageError::io(path, source)),
    }
}

fn strip_bom_utf8<'a>(bytes: &'a [u8], path: &Path) -> Result<&'a str> {
    let slice = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    std::str::from_utf8(slice)
        .map_err(|err| StorageError::invalid_data(path, format!("invalid UTF-8: {err}")))
}

fn parse_string_list_strict(arr: &[Value], path: &Path, field: &str) -> Result<Vec<String>> {
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        match item.as_str() {
            Some(s) => out.push(s.to_owned()),
            None => {
                return Err(StorageError::invalid_data(
                    path,
                    format!("'{field}' contains a null or non-string entry"),
                ));
            }
        }
    }
    Ok(out)
}

fn dedup_strings_ci_keep_order(values: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for raw in values {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !out.iter().any(|existing| eq_ignore_case(existing, trimmed)) {
            out.push(trimmed.to_owned());
        }
    }
    out
}

fn normalize_sorted_ci(values: Vec<String>) -> Vec<String> {
    let mut set = BTreeSet::new();
    for raw in values {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            set.insert(CiString(trimmed.to_owned()));
        }
    }
    set.into_iter().map(|c| c.0).collect()
}

fn normalize_single_tool_id(raw: &str, options: &LegacyMigrationOptions) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    match &options.product_id_normalizer {
        Some(normalizer) => normalizer(trimmed).trim().to_owned(),
        None => trimmed.to_owned(),
    }
}

fn normalize_tool_id_list(values: Vec<String>, options: &LegacyMigrationOptions) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for raw in values {
        let canonical = normalize_single_tool_id(&raw, options);
        if canonical.is_empty() {
            continue;
        }
        if !out.iter().any(|existing| eq_ignore_case(existing, &canonical)) {
            out.push(canonical);
        }
    }
    out
}

fn cap_tail(values: &mut Vec<String>, max_entries: usize) {
    if values.len() > max_entries {
        let overflow = values.len() - max_entries;
        values.drain(..overflow);
    }
}

fn find_existing_ci_file(dir: &Path, target_name: &str) -> Option<PathBuf> {
    let exact = dir.join(target_name);
    if exact.exists() {
        return Some(exact);
    }
    let entries = fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let candidate_name = entry.file_name().to_string_lossy().into_owned();
        if eq_ignore_case(&candidate_name, target_name) {
            return Some(entry.path());
        }
    }
    None
}

fn is_same_or_nested_target(source: &Path, target: &Path) -> bool {
    let lex_src = normalize_lexical(source);
    let lex_tgt = normalize_lexical(target);
    if paths_equal(&lex_src, &lex_tgt) || is_within(&lex_src, &lex_tgt) {
        return true;
    }
    let Ok(src) = fs::canonicalize(source) else {
        return false;
    };
    let tgt = fs::canonicalize(target).unwrap_or_else(|_| canonicalize_with_existing_ancestor(&lex_tgt));
    paths_equal(&src, &tgt) || is_within(&src, &tgt)
}

fn canonicalize_with_existing_ancestor(path: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(path) {
        return canon;
    }
    let mut tail = Vec::new();
    let mut cur = path;
    while let Some(name) = cur.file_name() {
        tail.push(name.to_os_string());
        match cur.parent() {
            Some(parent) => {
                let probe = if parent.as_os_str().is_empty() {
                    Path::new(".")
                } else {
                    parent
                };
                if let Ok(mut base) = fs::canonicalize(probe) {
                    for part in tail.into_iter().rev() {
                        base.push(part);
                    }
                    return base;
                }
                if parent.as_os_str().is_empty() {
                    break;
                }
                cur = parent;
            }
            None => break,
        }
    }
    normalize_lexical(path)
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

fn paths_equal(a: &Path, b: &Path) -> bool {
    if cfg!(windows) {
        a.as_os_str()
            .to_string_lossy()
            .eq_ignore_ascii_case(&b.as_os_str().to_string_lossy())
    } else {
        a == b
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::atomic::read_json;
    use crate::preferences::canonical_tool_product_id;
    use crate::timestamp::unique_hex_id;

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "mpt-storage-legacy-{label}-{}",
                unique_hex_id()
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write_fixture(path: &Path, content: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
    }

    #[test]
    fn candidate_roots_cover_desktop_platforms_and_exclude_android() {
        let win = legacy_profile_candidates_with("windows", |k| match k {
            "MPT_DATA_ROOT" => Some("C:\\Custom\\MPT".to_string()),
            "LOCALAPPDATA" => Some("C:\\Users\\demo\\AppData\\Local".to_string()),
            "USERPROFILE" => Some("C:\\Users\\demo".to_string()),
            _ => None,
        });
        assert_eq!(win.len(), 2); // LOCALAPPDATA and USERPROFILE/AppData/Local deduplicate
        assert_eq!(win[0], PathBuf::from("C:\\Custom\\MPT"));
        assert_eq!(
            win[1],
            PathBuf::from("C:\\Users\\demo\\AppData\\Local").join("MyPowerTools")
        );

        let mac = legacy_profile_candidates_with("macos", |k| match k {
            "HOME" => Some("/Users/demo".to_string()),
            _ => None,
        });
        assert_eq!(
            mac,
            vec![
                PathBuf::from("/Users/demo")
                    .join("Library")
                    .join("Application Support")
                    .join("MyPowerTools")
            ]
        );
    }

    #[test]
    fn read_only_plan_covers_all_legacy_artifacts_without_modifying_disk() {
        let dir = TestDir::new("plan");
        let legacy = dir.0.join("legacy");
        let target = dir.0.join("target");

        write_fixture(
            &legacy.join("settings/paste-image.settings.json"),
            r#"{"ModuleId":"paste-image","Revision":3,"ValuesJson":"{\"host\":\"lan\"}","UpdatedAt":"2026-01-01T00:00:00Z","Future":1}"#,
        );
        write_fixture(
            &legacy.join("settings/paste-image.settings.json.bak"),
            r#"{"ModuleId":"paste-image","Revision":2,"ValuesJson":"{}","UpdatedAt":"2026-01-01T00:00:00Z"}"#,
        );
        write_fixture(
            &legacy.join("settings/tool-directories.json"),
            r#"["C:\\Tools\\One","c:\\tools\\one","C:\\Tools\\Two"]"#,
        );
        write_fixture(
            &legacy.join("state/modules.enabled.json"),
            r#"{"Revision":2,"DisabledModules":["old"],"UpdatedAt":"2026-01-01T00:00:00Z","DefaultMode":"allowlist","EnabledModules":["paste-image"]}"#,
        );
        write_fixture(
            &legacy.join("state/hotkeys.json"),
            r#"{"Revision":1,"Overrides":[{"ModuleId":"paste","HotkeyId":"upload","Gesture":"control+shift+v","Disabled":false,"CommandArgsJson":"{\"a\":1}"}],"UpdatedAt":"2026-01-01T00:00:00Z"}"#,
        );
        write_fixture(
            &legacy.join("state/tool-preferences.json"),
            r#"{"favoriteToolIds":["remote-notifications-android","Paste-Image"],"recentToolIds":["adb","remote-notifications-android"],"pinnedToolIds":["Paste-Image"],"toolOrder":["paste-image","adb"],"pinnedGroups":["Daily"]}"#,
        );
        write_fixture(
            &legacy.join("state/shell-preferences.json"),
            r#"{"theme":"  DARK ","sidebarWidth":220}"#,
        );
        write_fixture(
            &legacy.join("state/labels.json"),
            r#"{"revision":2,"labels":{"paste-image":"Quick Paste"},"scopes":{"device":{"d1":"Phone"}}}"#,
        );
        write_fixture(
            &legacy.join("state/runtime.process-policies.json"),
            r#"{"Revision":2,"Policies":[],"History":[],"UpdatedAt":"2026-01-01T00:00:00Z"}"#,
        );
        write_fixture(
            &legacy.join("state/module-events/cursors.json"),
            r#"{"paste-image":7}"#,
        );
        write_fixture(
            &legacy.join("state/module-events/paste-image.jsonl"),
            "{\"ModuleId\":\"paste-image\",\"Seq\":7,\"Type\":\"ok\",\"Time\":\"2026-01-01T00:00:00Z\",\"Payload\":{}}\n",
        );
        write_fixture(
            &legacy.join("state/notification-read-state.json"),
            r#"{"revision":1,"readIds":["n1"]}"#,
        );
        write_fixture(
            &legacy.join("state/notifications.json"),
            r#"[{"Id":"n1","Time":"2026-01-01T00:00:00Z","ModuleId":"paste","Level":"info","Title":"token=secret","Body":"ok","IsRead":true}]"#,
        );
        write_fixture(
            &legacy.join("state/dev-source-mappings.json"),
            r#"{"enabled":true,"syncOnRefresh":false,"mappings":[{"name":"m1","sourceDir":"a","targetDir":"b"}]}"#,
        );
        write_fixture(&legacy.join("state/mac-window-memory"), "true");
        write_fixture(&legacy.join("state/mac-exit-ui-on-close"), "False");
        write_fixture(
            &legacy.join("state/modules/screenease/data/screenease-state.json"),
            r#"{"ActiveProfileId":"long-read","Profiles":[]}"#,
        );
        write_fixture(
            &legacy.join("state/modules/screenease/cache/temp.bin"),
            "cache",
        );
        write_fixture(&legacy.join("state/tools/demo/prefs.json"), r#"{"ok":true}"#);
        write_fixture(
            &legacy.join("custom-tools/panel.mpt.json"),
            r#"{"title":"Panel","url":"https://example.local"}"#,
        );
        // Excluded runtime/secret/cache files.
        write_fixture(&legacy.join("state/hostcontrol.token"), "super-secret-token");
        write_fixture(&legacy.join("state/shell-home-tools.v1.pb"), "pb");
        write_fixture(&legacy.join("state/units/ddns.json"), "{}");
        write_fixture(&legacy.join("logs/runner.jsonl"), "{}");

        let opts = LegacyMigrationOptions {
            product_id_normalizer: Some(Box::new(canonical_tool_product_id)),
            ..LegacyMigrationOptions::default()
        };
        let plan = plan_legacy_migration(&legacy, &target, &opts).unwrap();
        assert!(plan.source_exists);
        assert!(plan.has_changes());
        assert!(!target.exists()); // strictly read-only

        let shortcut_item = &plan.items_for_kind(LegacyArtifactKind::Shortcuts)[0];
        assert_eq!(shortcut_item.shortcut_version, Some(LegacyShortcutVersion::HotkeysV1));
        assert!(plan.excluded.iter().any(|e| e.relative_path == "state/hostcontrol.token"));
        assert!(plan.excluded.iter().any(|e| e.relative_path == "state/shell-home-tools.v1.pb"));
        assert!(plan.excluded.iter().any(|e| e.relative_path == "state/modules/screenease/cache"));
        assert!(plan.excluded.iter().any(|e| e.relative_path == "settings/paste-image.settings.json.bak"));

        // Import once, then confirm idempotency on second plan & import.
        let report = import_legacy_migration(&legacy, &target, &opts).unwrap();
        assert!(report.applied);
        assert!(report.backup_verified);
        assert!(report.post_write_verified);
        assert!(report.backup_id.is_some());
        assert!(!target.join("state/hostcontrol.token").exists());
        assert!(!target.join("state/modules/screenease/cache/temp.bin").exists());
        assert!(target.join("custom-tools/panel.mpt.json").exists());

        // Redacted notification history written canonically.
        let notif_history =
            load_notification_history_file(&target.join("state/notification-history.jsonl")).unwrap();
        assert_eq!(notif_history.len(), 1);
        assert_eq!(notif_history[0].title, "token=****");

        let second_plan = plan_legacy_migration(&legacy, &target, &opts).unwrap();
        assert!(second_plan.is_idempotent_noop());
        let second_report = import_legacy_migration(&legacy, &target, &opts).unwrap();
        assert!(!second_report.applied);
        assert!(second_report.backup_id.is_none());

        // Verified rollback restores target to clean pre-import state including custom-tools.
        let backup_id = report.backup_id.unwrap();
        let backups = BackupStore::new(RuntimePaths::new(target.clone()));
        assert!(backups.verify_backup(&backup_id).unwrap().valid);
        backups
            .rollback_to_backup(&backup_id, &RollbackOptions::default())
            .unwrap();
        assert!(!target.join("settings/paste-image.settings.json").exists());
        assert!(!target.join("custom-tools/panel.mpt.json").exists());
        assert!(!target.join("state/legacy-migration-state.json").exists());
    }

    #[test]
    fn merge_multi_profile_preserves_order_and_handles_shortcut_export_v1() {
        let dir = TestDir::new("merge");
        let target = dir.0.join("target");
        let profile_new = dir.0.join("profile-new");
        let profile_old = dir.0.join("profile-old");
        let shortcut_export = dir.0.join("shortcuts-export.json");

        // Pre-seed target with newer user choices.
        write_fixture(
            &target.join("state/tool-preferences.json"),
            r#"{"favoriteToolIds":["screenease"],"recentToolIds":["screenease"],"toolOrder":["screenease"]}"#,
        );
        write_fixture(
            &target.join("state/labels.json"),
            r#"{"revision":1,"labels":{"screenease":"My Display"},"scopes":{}}"#,
        );
        write_fixture(
            &target.join("settings/paste-image.settings.json"),
            r#"{"ModuleId":"paste-image","Revision":4,"ValuesJson":"{\"host\":\"target\"}","UpdatedAt":"2026-06-01T00:00:00Z"}"#,
        );

        // Newer legacy profile.
        write_fixture(
            &profile_new.join("state/tool-preferences.json"),
            r#"{"favoriteToolIds":["paste-image","screenease"],"recentToolIds":["paste-image"],"pinnedToolIds":["paste-image"],"toolOrder":["paste-image","screenease"]}"#,
        );
        write_fixture(
            &profile_new.join("state/labels.json"),
            r#"{"revision":1,"labels":{"screenease":"Old Display","paste-image":"Paste"},"scopes":{"device":{"d1":"Pixel"}}}"#,
        );
        write_fixture(
            &profile_new.join("settings/paste-image.settings.json"),
            r#"{"ModuleId":"paste-image","Revision":2,"ValuesJson":"{\"host\":\"old\",\"port\":9000}","UpdatedAt":"2026-01-01T00:00:00Z"}"#,
        );

        // Older legacy profile.
        write_fixture(
            &profile_old.join("state/tool-preferences.json"),
            r#"{"favoriteToolIds":["adb-forwarder"],"recentToolIds":["adb-forwarder"],"toolOrder":["adb-forwarder"]}"#,
        );
        write_fixture(
            &shortcut_export,
            r#"{"schemaVersion":1,"overrides":[{"id":"uninstalled.tool","bindings":[{"gesture":"cmd+shift+u","platform":"macOS"}],"disabled":false}]}"#,
        );

        let opts = LegacyMigrationOptions {
            conflict_policy: LegacyConflictPolicy::MergePreferTarget,
            shortcut_export_path: Some(shortcut_export),
            ..LegacyMigrationOptions::default()
        };
        let report =
            import_legacy_profiles_migration(&[profile_new.clone(), profile_old.clone()], &target, &opts)
                .unwrap();
        assert!(report.applied);

        let prefs: Value =
            serde_json::from_str(&fs::read_to_string(target.join("state/tool-preferences.json")).unwrap())
                .unwrap();
        assert_eq!(
            prefs["favoriteToolIds"],
            serde_json::json!(["screenease", "paste-image", "adb-forwarder"])
        );
        assert_eq!(
            prefs["toolOrder"],
            serde_json::json!(["screenease", "paste-image", "adb-forwarder"])
        );

        let labels: LabelsSnapshot =
            read_json(&target.join("state/labels.json")).unwrap().unwrap();
        assert_eq!(labels.labels["screenease"], "My Display");
        assert_eq!(labels.labels["paste-image"], "Paste");
        assert_eq!(labels.scopes["device"]["d1"], "Pixel");

        let settings: PersistedSettingsSnapshot =
            read_json(&target.join("settings/paste-image.settings.json"))
                .unwrap()
                .unwrap();
        assert_eq!(settings.revision, 5);
        let values: Value = serde_json::from_str(&settings.values_json).unwrap();
        assert_eq!(values["host"], "target");
        assert_eq!(values["port"], 9000);
        assert!(target.join("settings/paste-image.settings.json.bak").exists());

        let hotkeys: HotkeyStoreSnapshot =
            read_json(&target.join("state/hotkeys.json")).unwrap().unwrap();
        assert_eq!(hotkeys.shortcuts.len(), 1);
        assert_eq!(hotkeys.shortcuts[0].id, "uninstalled.tool");
        assert_eq!(hotkeys.shortcuts[0].bindings[0].gesture, "Shift+Win+U");
        assert_eq!(hotkeys.shortcuts[0].bindings[0].platform, "macos");

        // Second run is a clean idempotent no-op.
        let again =
            import_legacy_profiles_migration(&[profile_new, profile_old], &target, &opts).unwrap();
        assert!(!again.applied);
        assert!(again.plan.is_idempotent_noop());
    }

    #[test]
    fn rejects_self_import_and_preserves_corrupt_source() {
        let dir = TestDir::new("safety");
        let root = dir.0.join("same");
        let target = dir.0.join("target");
        write_fixture(&root.join("state/hotkeys.json"), "{not-json");
        assert!(plan_legacy_migration(&root, &root, &LegacyMigrationOptions::default()).is_err());

        let plan = plan_legacy_migration(&root, &target, &LegacyMigrationOptions::default()).unwrap();
        assert_eq!(
            plan.items_for_kind(LegacyArtifactKind::Shortcuts)[0].action,
            LegacyMigrationAction::SkipInvalid
        );
        assert_eq!(fs::read_to_string(root.join("state/hotkeys.json")).unwrap(), "{not-json");
        assert!(!target.exists());
    }

    #[test]
    fn rejects_nonexistent_nested_target_inside_source() {
        let dir = TestDir::new("nested-target");
        let source = dir.0.join("legacy");
        fs::create_dir_all(&source).unwrap();
        let nested = source.join("nested").join("target");
        let traversed = source.join("sub").join("..").join("target");
        assert!(plan_legacy_migration(&source, &nested, &LegacyMigrationOptions::default()).is_err());
        assert!(
            plan_legacy_migration(&source, &traversed, &LegacyMigrationOptions::default()).is_err()
        );
    }
}
