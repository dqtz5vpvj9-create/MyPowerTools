//! Migration backup, integrity verification, and atomic rollback APIs.
//!
//! Snapshots live inside `state/backups/{backup_id}/` with a SHA-256 `manifest.json`
//! and normalized `/` relative paths so backups are portable across Windows and Unix.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::atomic::{atomic_write_bytes, atomic_write_json, read_json};
use crate::error::{Result, StorageError};
use crate::paths::{RuntimePaths, is_within, validate_id_segment};
use crate::sha256::sha256_hex;
use crate::timestamp::{now_compact_utc, now_utc_rfc3339, unique_hex_id};

pub const BACKUP_MANIFEST_SCHEMA_VERSION: u32 = 1;
const MANIFEST_FILE_NAME: &str = "manifest.json";

/// Scope options controlling which subtrees are captured in a backup snapshot.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BackupOptions {
    /// Include `logs/` in addition to `settings/` and `state/`.
    pub include_logs: bool,
    /// Include `packages/` in addition to `settings/` and `state/`.
    pub include_packages: bool,
    /// Include transient `*.tmp` files (defaults to `false`).
    pub include_temp_files: bool,
}

/// Metadata for a single file stored inside a backup snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupFileEntry {
    pub relative_path: String,
    pub size_bytes: u64,
    pub sha256: String,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

/// Manifest written to `state/backups/{backup_id}/manifest.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupManifest {
    pub schema_version: u32,
    pub backup_id: String,
    pub label: String,
    pub created_at: String,
    pub source_root: String,
    pub files: Vec<BackupFileEntry>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

/// Verification result for a backup snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupVerification {
    pub backup_id: String,
    pub valid: bool,
    pub verified_files: usize,
    pub issues: Vec<String>,
}

/// Options controlling rollback behavior.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RollbackOptions {
    /// Capture a safety backup of current state before restoring (default `true`).
    pub create_safety_backup: bool,
    /// Remove files created after the backup inside the backed-up scopes (default `true`).
    pub remove_extra_files: bool,
    /// Keep `*.unreadable-*` corrupt-data preservation copies when removing extras (default `true`).
    pub preserve_unreadable_files: bool,
}

impl Default for RollbackOptions {
    fn default() -> Self {
        Self {
            create_safety_backup: true,
            remove_extra_files: true,
            preserve_unreadable_files: true,
        }
    }
}

/// Summary returned after restoring a backup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RollbackReport {
    pub backup_id: String,
    pub restored_files: Vec<String>,
    pub removed_files: Vec<String>,
    pub safety_backup_id: Option<String>,
}

/// Summary returned after a successful migration run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationReport {
    pub backup_id: String,
    pub label: String,
}

struct StagingDirGuard {
    path: PathBuf,
    committed: bool,
}

impl StagingDirGuard {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            committed: false,
        }
    }

    fn commit(&mut self) {
        self.committed = true;
    }
}

impl Drop for StagingDirGuard {
    fn drop(&mut self) {
        if !self.committed && self.path.exists() {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

/// Backup and rollback manager bound to a [`RuntimePaths`] layout.
#[derive(Debug, Clone)]
pub struct BackupStore {
    paths: RuntimePaths,
    backups_dir: PathBuf,
}

impl BackupStore {
    pub fn new(paths: RuntimePaths) -> Self {
        let backups_dir = paths.backups_dir();
        Self { paths, backups_dir }
    }

    pub fn backups_dir(&self) -> &Path {
        &self.backups_dir
    }

    /// Create an integrity-verified backup snapshot under `state/backups/`.
    /// Stages files in a temporary sibling directory before moving into place.
    pub fn create_backup(&self, label: &str, options: &BackupOptions) -> Result<BackupManifest> {
        self.create_backup_internal(label, options, false)
    }

    /// Create a backup snapshot that also captures `custom-tools/` (recorded via
    /// `manifest.extra["includeCustomTools"]` so rollback handles it cleanly).
    pub(crate) fn create_backup_with_custom_tools(
        &self,
        label: &str,
        options: &BackupOptions,
    ) -> Result<BackupManifest> {
        self.create_backup_internal(label, options, true)
    }

    fn create_backup_internal(
        &self,
        label: &str,
        options: &BackupOptions,
        include_custom_tools: bool,
    ) -> Result<BackupManifest> {
        let clean_label = if label.trim().is_empty() {
            "manual"
        } else {
            label.trim()
        };
        let suffix = &unique_hex_id()[..8];
        let backup_id = format!("backup-{}-{suffix}", now_compact_utc());
        validate_id_segment(&backup_id, "backup_id")?;

        fs::create_dir_all(&self.backups_dir)
            .map_err(|source| StorageError::io(&self.backups_dir, source))?;

        let final_dir = self.backups_dir.join(&backup_id);
        let staging_dir = self
            .backups_dir
            .join(format!("{backup_id}.staging-{}", unique_hex_id()));
        fs::create_dir_all(&staging_dir)
            .map_err(|source| StorageError::io(&staging_dir, source))?;
        let mut guard = StagingDirGuard::new(staging_dir.clone());

        let mut source_files = Vec::new();
        for scope in scope_dirs(&self.paths, options, include_custom_tools) {
            if scope.is_dir() {
                collect_files_recursive(
                    &self.paths.root,
                    &scope,
                    &self.backups_dir,
                    options,
                    &mut source_files,
                )?;
            }
        }
        source_files.sort_by(|a, b| a.0.cmp(&b.0));

        let mut manifest_entries = Vec::with_capacity(source_files.len());
        for (rel_slash, abs_path) in source_files {
            let bytes = fs::read(&abs_path).map_err(|source| StorageError::io(&abs_path, source))?;
            let digest = sha256_hex(&bytes);
            let dst = join_safe_relative(&staging_dir, &rel_slash)?;
            atomic_write_bytes(&dst, &bytes)?;
            manifest_entries.push(BackupFileEntry {
                relative_path: rel_slash,
                size_bytes: bytes.len() as u64,
                sha256: digest,
                extra: BTreeMap::new(),
            });
        }

        let mut extra = BTreeMap::new();
        if include_custom_tools {
            extra.insert("includeCustomTools".to_string(), Value::Bool(true));
        }

        let manifest = BackupManifest {
            schema_version: BACKUP_MANIFEST_SCHEMA_VERSION,
            backup_id: backup_id.clone(),
            label: clean_label.to_owned(),
            created_at: now_utc_rfc3339(),
            source_root: self.paths.root.to_string_lossy().into_owned(),
            files: manifest_entries,
            extra,
        };
        let manifest_path = staging_dir.join(MANIFEST_FILE_NAME);
        atomic_write_json(&manifest_path, &manifest)?;

        fs::rename(&staging_dir, &final_dir).map_err(|source| StorageError::io(&final_dir, source))?;
        guard.commit();
        Ok(manifest)
    }

    /// List all readable backup manifests sorted newest-first.
    pub fn list_backups(&self) -> Result<Vec<BackupManifest>> {
        if !self.backups_dir.exists() {
            return Ok(Vec::new());
        }
        let mut manifests = Vec::new();
        let entries = fs::read_dir(&self.backups_dir)
            .map_err(|source| StorageError::io(&self.backups_dir, source))?;
        for entry in entries {
            let entry = entry.map_err(|source| StorageError::io(&self.backups_dir, source))?;
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.contains(".staging-") || !path.is_dir() {
                continue;
            }
            let manifest_path = path.join(MANIFEST_FILE_NAME);
            if !manifest_path.exists() {
                continue;
            }
            if let Ok(Some(manifest)) = read_json::<BackupManifest>(&manifest_path) {
                manifests.push(manifest);
            }
        }
        manifests.sort_by(|a, b| {
            b.created_at
                .cmp(&a.created_at)
                .then_with(|| b.backup_id.cmp(&a.backup_id))
        });
        Ok(manifests)
    }

    /// Verify a backup snapshot's manifest paths, file sizes, and SHA-256 digests.
    pub fn verify_backup(&self, backup_id: &str) -> Result<BackupVerification> {
        let backup_dir = self.resolve_backup_dir(backup_id)?;
        let manifest_path = backup_dir.join(MANIFEST_FILE_NAME);
        let Some(manifest) = read_json::<BackupManifest>(&manifest_path)? else {
            return Err(StorageError::BackupNotFound {
                path: manifest_path,
            });
        };

        let mut issues = Vec::new();
        let mut verified_files = 0usize;

        for entry in &manifest.files {
            let file_path = match join_safe_relative(&backup_dir, &entry.relative_path) {
                Ok(p) => p,
                Err(err) => {
                    issues.push(format!("invalid path '{}': {err}", entry.relative_path));
                    continue;
                }
            };
            let meta = match fs::symlink_metadata(&file_path) {
                Ok(m) => m,
                Err(err) => {
                    issues.push(format!("missing file '{}': {err}", entry.relative_path));
                    continue;
                }
            };
            if meta.file_type().is_symlink() || !meta.is_file() {
                issues.push(format!("entry '{}' is not a regular file", entry.relative_path));
                continue;
            }
            if meta.len() != entry.size_bytes {
                issues.push(format!(
                    "size mismatch for '{}': expected {}, found {}",
                    entry.relative_path,
                    entry.size_bytes,
                    meta.len()
                ));
                continue;
            }
            let bytes = match fs::read(&file_path) {
                Ok(b) => b,
                Err(err) => {
                    issues.push(format!("unreadable file '{}': {err}", entry.relative_path));
                    continue;
                }
            };
            let actual = sha256_hex(&bytes);
            if actual != entry.sha256 {
                issues.push(format!(
                    "SHA-256 mismatch for '{}': expected {}, found {}",
                    entry.relative_path, entry.sha256, actual
                ));
                continue;
            }
            verified_files += 1;
        }

        Ok(BackupVerification {
            backup_id: backup_id.to_owned(),
            valid: issues.is_empty(),
            verified_files,
            issues,
        })
    }

    /// Restore files from `backup_id` atomically after verifying integrity.
    pub fn rollback_to_backup(
        &self,
        backup_id: &str,
        options: &RollbackOptions,
    ) -> Result<RollbackReport> {
        let backup_dir = self.resolve_backup_dir(backup_id)?;
        let manifest_path = backup_dir.join(MANIFEST_FILE_NAME);
        let Some(manifest) = read_json::<BackupManifest>(&manifest_path)? else {
            return Err(StorageError::BackupNotFound {
                path: manifest_path,
            });
        };

        let verification = self.verify_backup(backup_id)?;
        if !verification.valid {
            return Err(StorageError::invalid_data(
                manifest_path,
                format!(
                    "backup '{backup_id}' failed integrity check: {}",
                    verification.issues.join("; ")
                ),
            ));
        }

        let include_custom_tools = manifest_includes_custom_tools(&manifest);
        let safety_backup_id = if options.create_safety_backup {
            let safety_opts = BackupOptions {
                include_logs: manifest
                    .files
                    .iter()
                    .any(|f| f.relative_path.starts_with("logs/")),
                include_packages: manifest
                    .files
                    .iter()
                    .any(|f| f.relative_path.starts_with("packages/")),
                include_temp_files: false,
            };
            Some(
                self.create_backup_internal(
                    &format!("pre-rollback-{backup_id}"),
                    &safety_opts,
                    include_custom_tools,
                )?
                .backup_id,
            )
        } else {
            None
        };

        let mut expected_set: BTreeSet<String> = BTreeSet::new();
        let mut restored_files = Vec::with_capacity(manifest.files.len());
        for entry in &manifest.files {
            let src = join_safe_relative(&backup_dir, &entry.relative_path)?;
            let dst = join_safe_relative(&self.paths.root, &entry.relative_path)?;
            let bytes = fs::read(&src).map_err(|source| StorageError::io(&src, source))?;
            atomic_write_bytes(&dst, &bytes)?;
            expected_set.insert(entry.relative_path.clone());
            restored_files.push(entry.relative_path.clone());
        }
        restored_files.sort();

        let mut removed_files = Vec::new();
        if options.remove_extra_files {
            let extra_opts = BackupOptions {
                include_logs: manifest
                    .files
                    .iter()
                    .any(|f| f.relative_path.starts_with("logs/")),
                include_packages: manifest
                    .files
                    .iter()
                    .any(|f| f.relative_path.starts_with("packages/")),
                include_temp_files: true,
            };
            let mut current_files = Vec::new();
            for scope in scope_dirs(&self.paths, &extra_opts, include_custom_tools) {
                if scope.is_dir() {
                    collect_files_recursive(
                        &self.paths.root,
                        &scope,
                        &self.backups_dir,
                        &extra_opts,
                        &mut current_files,
                    )?;
                }
            }
            for (rel_slash, abs_path) in current_files {
                if expected_set.contains(&rel_slash) {
                    continue;
                }
                if options.preserve_unreadable_files && is_unreadable_copy(&rel_slash) {
                    continue;
                }
                if is_within(&self.backups_dir, &abs_path) {
                    continue;
                }
                fs::remove_file(&abs_path).map_err(|source| StorageError::io(&abs_path, source))?;
                removed_files.push(rel_slash);
            }
            removed_files.sort();
        }

        Ok(RollbackReport {
            backup_id: backup_id.to_owned(),
            restored_files,
            removed_files,
            safety_backup_id,
        })
    }

    /// Delete backups older than the newest `keep_latest` snapshots.
    pub fn prune_backups(&self, keep_latest: usize) -> Result<Vec<String>> {
        let manifests = self.list_backups()?;
        let mut removed = Vec::new();
        for manifest in manifests.into_iter().skip(keep_latest) {
            let dir = self.resolve_backup_dir(&manifest.backup_id)?;
            if dir.exists() {
                fs::remove_dir_all(&dir).map_err(|source| StorageError::io(&dir, source))?;
                removed.push(manifest.backup_id);
            }
        }
        Ok(removed)
    }

    fn resolve_backup_dir(&self, backup_id: &str) -> Result<PathBuf> {
        validate_id_segment(backup_id, "backup_id")?;
        let candidate = self.backups_dir.join(backup_id);
        if !is_within(&self.backups_dir, &candidate) {
            return Err(StorageError::invalid_input(format!(
                "backup_id '{backup_id}' escapes backup directory."
            )));
        }
        Ok(candidate)
    }
}

fn manifest_includes_custom_tools(manifest: &BackupManifest) -> bool {
    manifest
        .extra
        .get("includeCustomTools")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || manifest
            .files
            .iter()
            .any(|f| f.relative_path.starts_with("custom-tools/"))
}

fn scope_dirs(
    paths: &RuntimePaths,
    options: &BackupOptions,
    include_custom_tools: bool,
) -> Vec<PathBuf> {
    let mut dirs = vec![paths.settings.clone(), paths.state.clone()];
    if options.include_logs {
        dirs.push(paths.logs.clone());
    }
    if options.include_packages {
        dirs.push(paths.packages.clone());
    }
    if include_custom_tools {
        dirs.push(paths.custom_tools_dir());
    }
    dirs
}

fn collect_files_recursive(
    root: &Path,
    dir: &Path,
    backups_dir: &Path,
    options: &BackupOptions,
    out: &mut Vec<(String, PathBuf)>,
) -> Result<()> {
    let entries = fs::read_dir(dir).map_err(|source| StorageError::io(dir, source))?;
    for entry in entries {
        let entry = entry.map_err(|source| StorageError::io(dir, source))?;
        let path = entry.path();
        if path == backups_dir || is_within(backups_dir, &path) {
            continue;
        }
        let meta = fs::symlink_metadata(&path).map_err(|source| StorageError::io(&path, source))?;
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            collect_files_recursive(root, &path, backups_dir, options, out)?;
        } else if meta.is_file() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !options.include_temp_files && name.ends_with(".tmp") {
                continue;
            }
            let rel = path.strip_prefix(root).map_err(|_| {
                StorageError::invalid_data(&path, "backup source path escapes storage root.")
            })?;
            let rel_slash = path_to_slash_string(rel)?;
            // This is a process lease, never profile data. Windows enforces
            // exclusive file locks on reads, including our own migration lock.
            // Skip it during both capture and rollback enumeration.
            if rel_slash.eq_ignore_ascii_case("state/rust-core.lock")
                || rel_slash.eq_ignore_ascii_case("state/rust-desktop.lock")
            {
                continue;
            }
            out.push((rel_slash, path));
        }
    }
    Ok(())
}

fn path_to_slash_string(rel: &Path) -> Result<String> {
    let mut parts = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(p) => parts.push(p.to_string_lossy().into_owned()),
            Component::CurDir => {}
            _ => {
                return Err(StorageError::invalid_data(
                    rel,
                    "backup relative path contains disallowed components.",
                ));
            }
        }
    }
    if parts.is_empty() {
        return Err(StorageError::invalid_data(
            rel,
            "backup relative path cannot be empty.",
        ));
    }
    Ok(parts.join("/"))
}

fn join_safe_relative(base: &Path, relative_slash: &str) -> Result<PathBuf> {
    if relative_slash.is_empty()
        || relative_slash.starts_with('/')
        || relative_slash.contains('\\')
        || relative_slash.contains(':')
        || relative_slash.contains('\0')
    {
        return Err(StorageError::invalid_input(format!(
            "invalid relative backup path: '{relative_slash}'"
        )));
    }
    let mut out = base.to_path_buf();
    let mut count = 0usize;
    for segment in relative_slash.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(StorageError::invalid_input(format!(
                "invalid relative backup segment in '{relative_slash}'"
            )));
        }
        out.push(segment);
        count += 1;
    }
    if count == 0 || !is_within(base, &out) {
        return Err(StorageError::invalid_input(format!(
            "backup path escapes target directory: '{relative_slash}'"
        )));
    }
    Ok(out)
}

fn is_unreadable_copy(rel_slash: &str) -> bool {
    rel_slash
        .rsplit('/')
        .next()
        .is_some_and(|name| name.contains(".unreadable-"))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "mpt-storage-migration-{label}-{}",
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

    #[test]
    fn backup_preserves_active_core_lease() {
        let dir = TestDir::new("core-lease");
        let paths = RuntimePaths::create(dir.0.clone()).unwrap();
        let lease = paths.state.join("rust-core.lock");
        fs::write(&lease, b"active lease").unwrap();
        fs::write(paths.settings.join("app.json"), b"{}").unwrap();
        let backups = BackupStore::new(paths);
        let manifest = backups.create_backup("locked", &BackupOptions::default()).unwrap();
        assert_eq!(manifest.files.len(), 1);
        assert_eq!(manifest.files[0].relative_path, "settings/app.json");
        backups.rollback_to_backup(&manifest.backup_id, &RollbackOptions::default()).unwrap();
        assert_eq!(fs::read(&lease).unwrap(), b"active lease");
    }

    #[test]
    fn backup_verify_tamper_detection_and_rollback() {
        let dir = TestDir::new("rollback");
        let paths = RuntimePaths::create(dir.0.clone()).unwrap();
        let backups = BackupStore::new(paths.clone());

        let settings_file = paths.settings.join("a.settings.json");
        let state_file = paths.state.join("tool-preferences.json");
        let unreadable_file = paths.state.join("tool-preferences.json.unreadable-abc");
        fs::write(&settings_file, b"v1").unwrap();
        fs::write(&state_file, b"prefs-v1").unwrap();

        let manifest = backups
            .create_backup("pre-v2", &BackupOptions::default())
            .unwrap();
        assert_eq!(manifest.files.len(), 2);
        assert!(backups.verify_backup(&manifest.backup_id).unwrap().valid);

        // Mutate state and add an extra file plus an unreadable preservation copy.
        fs::write(&settings_file, b"v2").unwrap();
        let extra = paths.state.join("extra-v2.json");
        fs::write(&extra, b"new").unwrap();
        fs::write(&unreadable_file, b"corrupt").unwrap();

        let report = backups
            .rollback_to_backup(&manifest.backup_id, &RollbackOptions::default())
            .unwrap();
        assert_eq!(fs::read(&settings_file).unwrap(), b"v1");
        assert!(!extra.exists());
        assert!(unreadable_file.exists()); // preserved by default
        assert!(report.safety_backup_id.is_some());

        // Tampering with a backup file fails verification and blocks rollback.
        let tampered = backups
            .backups_dir()
            .join(&manifest.backup_id)
            .join("settings/a.settings.json");
        fs::write(&tampered, b"tampered!").unwrap();
        assert!(!backups.verify_backup(&manifest.backup_id).unwrap().valid);
        assert!(backups
            .rollback_to_backup(&manifest.backup_id, &RollbackOptions::default())
            .is_err());
    }
}
