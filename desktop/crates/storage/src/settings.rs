//! Per-module versioned settings store with optimistic concurrency, backups, rollback,
//! export/import, and unknown-field preservation.
//!
//! Mirrors `MyPowerTools.Runtime.SettingsStore` (PascalCase wire format on disk:
//! `ModuleId`, `Revision`, `ValuesJson`, `UpdatedAt`).

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::atomic::{atomic_write_json, preserve_unreadable_copy, read_json};
use crate::error::{Result, StorageError};
use crate::paths::validate_id_segment;
use crate::timestamp::{CiString, cmp_ignore_case, now_compact_utc, now_utc_rfc3339};

/// Wire format matching `MyPowerTools.Runtime.PersistedSettingsSnapshot`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedSettingsSnapshot {
    #[serde(rename = "ModuleId", alias = "moduleId")]
    pub module_id: String,
    #[serde(rename = "Revision", alias = "revision")]
    pub revision: u64,
    #[serde(rename = "ValuesJson", alias = "valuesJson")]
    pub values_json: String,
    #[serde(rename = "UpdatedAt", alias = "updatedAt")]
    pub updated_at: String,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

/// In-memory parsed settings snapshot matching `MyPowerTools.Abstractions.SettingsSnapshotDocument`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingsSnapshotDocument {
    pub module_id: String,
    pub revision: u64,
    pub values: Map<String, Value>,
    pub updated_at: String,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl SettingsSnapshotDocument {
    /// Convert to the PascalCase persisted wire representation.
    pub fn to_persisted(&self) -> Result<PersistedSettingsSnapshot> {
        let values_json = serde_json::to_string(&Value::Object(self.values.clone()))
            .map_err(|source| StorageError::Json { path: None, source })?;
        Ok(PersistedSettingsSnapshot {
            module_id: self.module_id.clone(),
            revision: self.revision,
            values_json,
            updated_at: self.updated_at.clone(),
            extra: self.extra.clone(),
        })
    }

    /// Convert from the PascalCase persisted wire representation.
    pub fn from_persisted(persisted: PersistedSettingsSnapshot, path: Option<&Path>) -> Result<Self> {
        let parsed: Value = serde_json::from_str(&persisted.values_json).map_err(|source| {
            StorageError::InvalidData {
                path: path.map(Path::to_path_buf),
                message: format!("ValuesJson is not valid JSON: {source}"),
            }
        })?;
        let values = match parsed {
            Value::Object(map) => map,
            _ => {
                return Err(StorageError::InvalidData {
                    path: path.map(Path::to_path_buf),
                    message: "ValuesJson must decode to a JSON object.".to_string(),
                });
            }
        };
        Ok(Self {
            module_id: persisted.module_id,
            revision: persisted.revision,
            values,
            updated_at: persisted.updated_at,
            extra: persisted.extra,
        })
    }
}

/// Optimistic concurrency patch matching `MyPowerTools.Abstractions.SettingsPatch`.
#[derive(Debug, Clone, PartialEq)]
pub struct SettingsPatch {
    pub module_id: String,
    pub expected_revision: u64,
    pub patch: Map<String, Value>,
}

impl SettingsPatch {
    pub fn new(module_id: impl Into<String>, expected_revision: u64, patch: Map<String, Value>) -> Self {
        Self {
            module_id: module_id.into(),
            expected_revision,
            patch,
        }
    }
}

/// Result wrapper matching `MyPowerTools.Runtime.SettingsUpdateResult`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingsUpdateResult {
    pub snapshot: SettingsSnapshotDocument,
    pub apply_state: String,
    pub apply_message: String,
}

struct SettingsInner {
    cache: BTreeMap<CiString, SettingsSnapshotDocument>,
    preserved_corrupt: HashSet<PathBuf>,
}

/// Thread-safe, synchronous per-module settings store matching `SettingsStore.cs`.
pub struct SettingsStore {
    root_dir: PathBuf,
    inner: Mutex<SettingsInner>,
}

impl SettingsStore {
    pub fn new(root_dir: PathBuf) -> Self {
        Self {
            root_dir,
            inner: Mutex::new(SettingsInner {
                cache: BTreeMap::new(),
                preserved_corrupt: HashSet::new(),
            }),
        }
    }

    pub fn root_dir(&self) -> &Path {
        &self.root_dir
    }

    /// Fetch current settings for `module_id` (defaults to revision 1 with empty values
    /// when no file exists yet). Corrupt existing files are preserved untouched and
    /// return [`StorageError::CorruptData`].
    pub fn get(&self, module_id: &str) -> Result<SettingsSnapshotDocument> {
        validate_id_segment(module_id, "module_id")?;
        let mut guard = self.inner.lock().unwrap();
        self.get_locked(&mut guard, module_id)
    }

    /// Apply a revision-checked patch, writing `.bak` and the updated file atomically
    /// before publishing to the in-memory cache (so callers can retry the same revision
    /// after an I/O failure).
    pub fn update(&self, patch: SettingsPatch) -> Result<SettingsSnapshotDocument> {
        validate_id_segment(&patch.module_id, "module_id")?;
        let mut guard = self.inner.lock().unwrap();
        let current = self.get_locked(&mut guard, &patch.module_id)?;

        if current.revision != patch.expected_revision {
            return Err(StorageError::SettingsConflict {
                module_id: patch.module_id,
                current_revision: current.revision,
                expected_revision: patch.expected_revision,
            });
        }

        let mut next_values = current.values.clone();
        for (key, value) in patch.patch {
            next_values.insert(key, value);
        }

        let next = SettingsSnapshotDocument {
            module_id: current.module_id.clone(),
            revision: current.revision + 1,
            values: next_values,
            updated_at: now_utc_rfc3339(),
            extra: current.extra.clone(),
        };

        let path = self.resolve_existing_or_target(&patch.module_id);
        let backup_path = backup_path_for(&path);
        atomic_write_json(&backup_path, &current.to_persisted()?)?;
        atomic_write_json(&path, &next.to_persisted()?)?;

        guard
            .cache
            .insert(CiString(next.module_id.clone()), next.clone());
        Ok(next)
    }

    /// Restore `{module_id}.settings.json` atomically from its `.bak` file and refresh cache.
    pub fn rollback(&self, module_id: &str) -> Result<SettingsSnapshotDocument> {
        validate_id_segment(module_id, "module_id")?;
        let mut guard = self.inner.lock().unwrap();
        let path = self.resolve_existing_or_target(module_id);
        let backup_path = backup_path_for(&path);
        if !backup_path.exists() {
            return Err(StorageError::BackupNotFound { path: backup_path });
        }

        let raw = fs::read(&backup_path).map_err(|source| StorageError::io(&backup_path, source))?;
        // Validate backup before overwriting the live file.
        let persisted = parse_persisted_bytes(&raw, &backup_path)?;
        let snapshot = SettingsSnapshotDocument::from_persisted(persisted, Some(&backup_path))?;

        atomic_write_json(&path, &snapshot.to_persisted()?)?;
        guard.preserved_corrupt.remove(&path);
        guard
            .cache
            .insert(CiString(snapshot.module_id.clone()), snapshot.clone());
        Ok(snapshot)
    }

    /// Export all cached and on-disk `*.settings.json` snapshots sorted by module ID
    /// (ordinal ignore-case) to `{destination_dir}/settings-export-{YYYYMMDDHHMMSS}.json`.
    pub fn export(&self, destination_dir: &Path) -> Result<PathBuf> {
        fs::create_dir_all(destination_dir)
            .map_err(|source| StorageError::io(destination_dir, source))?;

        let mut guard = self.inner.lock().unwrap();
        self.load_all_from_disk_locked(&mut guard)?;

        let mut persisted = Vec::with_capacity(guard.cache.len());
        for doc in guard.cache.values() {
            persisted.push(doc.to_persisted()?);
        }
        persisted.sort_by(|a, b| cmp_ignore_case(&a.module_id, &b.module_id));

        let export_path = destination_dir.join(format!("settings-export-{}.json", now_compact_utc()));
        atomic_write_json(&export_path, &persisted)?;
        Ok(export_path)
    }

    /// Import snapshots from an export file produced by [`Self::export`].
    /// Preserves existing files as `.bak` before atomic replacement.
    pub fn import(&self, source_path: &Path) -> Result<Vec<SettingsSnapshotDocument>> {
        let Some(entries) = read_json::<Vec<PersistedSettingsSnapshot>>(source_path)? else {
            return Err(StorageError::BackupNotFound {
                path: source_path.to_path_buf(),
            });
        };

        let mut guard = self.inner.lock().unwrap();
        let mut imported = Vec::with_capacity(entries.len());
        for persisted in entries {
            validate_id_segment(&persisted.module_id, "module_id")?;
            let snapshot = SettingsSnapshotDocument::from_persisted(persisted, Some(source_path))?;
            let path = self.resolve_existing_or_target(&snapshot.module_id);
            if path.exists() {
                let raw = fs::read(&path).map_err(|source| StorageError::io(&path, source))?;
                let backup_path = backup_path_for(&path);
                crate::atomic::atomic_write_bytes(&backup_path, &raw)?;
            }
            atomic_write_json(&path, &snapshot.to_persisted()?)?;
            guard.preserved_corrupt.remove(&path);
            guard
                .cache
                .insert(CiString(snapshot.module_id.clone()), snapshot.clone());
            imported.push(snapshot);
        }
        Ok(imported)
    }

    /// Preserve a corrupt settings file copy explicitly (without deleting the original).
    pub fn preserve_corrupt(&self, module_id: &str) -> Result<Option<PathBuf>> {
        validate_id_segment(module_id, "module_id")?;
        let path = self.resolve_existing_or_target(module_id);
        preserve_unreadable_copy(&path)
    }

    pub(crate) fn clear_cache(&self) {
        let mut guard = self.inner.lock().unwrap();
        guard.cache.clear();
        guard.preserved_corrupt.clear();
    }

    fn get_locked(
        &self,
        guard: &mut SettingsInner,
        module_id: &str,
    ) -> Result<SettingsSnapshotDocument> {
        let key = CiString(module_id.to_owned());
        if let Some(snapshot) = guard.cache.get(&key) {
            return Ok(snapshot.clone());
        }

        let path = self.resolve_existing_or_target(module_id);
        let loaded = match self.load_from_path(guard, &path)? {
            Some(doc) => doc,
            None => SettingsSnapshotDocument {
                module_id: module_id.to_owned(),
                revision: 1,
                values: Map::new(),
                updated_at: now_utc_rfc3339(),
                extra: BTreeMap::new(),
            },
        };
        guard.cache.insert(key, loaded.clone());
        Ok(loaded)
    }

    fn load_all_from_disk_locked(&self, guard: &mut SettingsInner) -> Result<()> {
        if !self.root_dir.exists() {
            return Ok(());
        }
        let entries =
            fs::read_dir(&self.root_dir).map_err(|source| StorageError::io(&self.root_dir, source))?;
        for entry in entries {
            let entry = entry.map_err(|source| StorageError::io(&self.root_dir, source))?;
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some(module_id) = name.strip_suffix(".settings.json") else {
                continue;
            };
            if module_id.is_empty() {
                continue;
            }
            let key = CiString(module_id.to_owned());
            if guard.cache.contains_key(&key) {
                continue;
            }
            if let Some(doc) = self.load_from_path(guard, &path)? {
                guard.cache.insert(CiString(doc.module_id.clone()), doc);
            }
        }
        Ok(())
    }

    fn load_from_path(
        &self,
        guard: &mut SettingsInner,
        path: &Path,
    ) -> Result<Option<SettingsSnapshotDocument>> {
        let bytes = match fs::read(path) {
            Ok(b) => b,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(source) => return Err(StorageError::io(path, source)),
        };

        let parsed = match parse_persisted_bytes(&bytes, path) {
            Ok(p) => p,
            Err(err) => {
                let preserved_to = self.preserve_once(guard, path);
                return Err(StorageError::CorruptData {
                    path: path.to_path_buf(),
                    preserved_to,
                    message: err.to_string(),
                });
            }
        };

        match SettingsSnapshotDocument::from_persisted(parsed, Some(path)) {
            Ok(doc) => Ok(Some(doc)),
            Err(err) => {
                let preserved_to = self.preserve_once(guard, path);
                Err(StorageError::CorruptData {
                    path: path.to_path_buf(),
                    preserved_to,
                    message: err.to_string(),
                })
            }
        }
    }

    fn preserve_once(&self, guard: &mut SettingsInner, path: &Path) -> Option<PathBuf> {
        if guard.preserved_corrupt.contains(path) {
            return None;
        }
        let copy = preserve_unreadable_copy(path).ok().flatten();
        guard.preserved_corrupt.insert(path.to_path_buf());
        copy
    }

    fn resolve_existing_or_target(&self, module_id: &str) -> PathBuf {
        let exact = self.root_dir.join(format!("{module_id}.settings.json"));
        if exact.exists() || !self.root_dir.exists() {
            return exact;
        }
        let target_name = format!("{module_id}.settings.json");
        if let Ok(entries) = fs::read_dir(&self.root_dir) {
            for entry in entries.flatten() {
                let candidate_name = entry.file_name().to_string_lossy().into_owned();
                if cmp_ignore_case(&candidate_name, &target_name).is_eq() {
                    return entry.path();
                }
            }
        }
        exact
    }
}

fn parse_persisted_bytes(bytes: &[u8], path: &Path) -> Result<PersistedSettingsSnapshot> {
    let slice = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    let text = std::str::from_utf8(slice).map_err(|err| {
        StorageError::invalid_data(path, format!("settings file is not valid UTF-8: {err}"))
    })?;
    let val: Value = serde_json::from_str(text).map_err(|source| StorageError::json(path, source))?;
    if !val.is_object() {
        return Err(StorageError::invalid_data(
            path,
            "settings file must be a JSON object.",
        ));
    }
    serde_json::from_value(val).map_err(|source| StorageError::json(path, source))
}

fn backup_path_for(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(".bak");
    PathBuf::from(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::timestamp::unique_hex_id;

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "mpt-storage-settings-{label}-{}",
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
    fn updates_enforces_conflicts_rolls_back_and_preserves_unknown_fields() {
        let dir = TestDir::new("conflict");
        let path = dir.0.join("paste-image.settings.json");
        fs::write(
            &path,
            r#"{
  "ModuleId": "paste-image",
  "Revision": 2,
  "ValuesJson": "{\"host\":\"example.local\",\"future\":true}",
  "UpdatedAt": "2026-01-01T00:00:00.0000000+00:00",
  "LegacyEnvelopeField": { "keep": 123 }
}"#,
        )
        .unwrap();

        let store = SettingsStore::new(dir.0.clone());
        let initial = store.get("paste-image").unwrap();
        assert_eq!(initial.revision, 2);

        // Stale revision fails with MPT_SETTINGS_CONFLICT without mutating disk.
        let mut stale_patch = Map::new();
        stale_patch.insert("host".to_string(), Value::String("bad".to_string()));
        let err = store
            .update(SettingsPatch::new("paste-image", 1, stale_patch))
            .unwrap_err();
        assert_eq!(err.error_code(), Some("MPT_SETTINGS_CONFLICT"));

        // Matching revision advances revision, creates backup, and preserves unknown fields.
        let mut patch = Map::new();
        patch.insert("port".to_string(), Value::from(8080));
        let updated = store
            .update(SettingsPatch::new("paste-image", 2, patch))
            .unwrap();
        assert_eq!(updated.revision, 3);
        assert_eq!(updated.values["host"], "example.local");
        assert_eq!(updated.values["future"], true);
        assert_eq!(updated.values["port"], 8080);

        let disk_raw: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(disk_raw["ModuleId"], "paste-image");
        assert_eq!(disk_raw["Revision"], 3);
        assert_eq!(disk_raw["LegacyEnvelopeField"]["keep"], 123);

        // Rollback restores revision 2 atomically.
        let rolled = store.rollback("paste-image").unwrap();
        assert_eq!(rolled.revision, 2);
        assert!(!rolled.values.contains_key("port"));
        assert_eq!(rolled.extra["LegacyEnvelopeField"]["keep"], 123);
    }

    #[test]
    fn export_import_and_corrupt_preservation() {
        let dir = TestDir::new("export");
        let export_dir = dir.0.join("exports");
        let store = SettingsStore::new(dir.0.join("settings"));

        let mut p = Map::new();
        p.insert("enabled".to_string(), Value::Bool(true));
        store
            .update(SettingsPatch::new("beta", 1, p.clone()))
            .unwrap();
        store.update(SettingsPatch::new("alpha", 1, p)).unwrap();

        let export_path = store.export(&export_dir).unwrap();
        let exported: Vec<Value> =
            serde_json::from_str(&fs::read_to_string(&export_path).unwrap()).unwrap();
        assert_eq!(exported[0]["ModuleId"], "alpha");
        assert_eq!(exported[1]["ModuleId"], "beta");

        let fresh = SettingsStore::new(dir.0.join("restored"));
        let imported = fresh.import(&export_path).unwrap();
        assert_eq!(imported.len(), 2);
        assert_eq!(fresh.get("alpha").unwrap().revision, 2);

        // Corrupt file is preserved untouched and returns CorruptData.
        let broken = dir.0.join("restored").join("alpha.settings.json");
        fs::write(&broken, b"{broken").unwrap();
        let reloaded = SettingsStore::new(dir.0.join("restored"));
        match reloaded.get("alpha").unwrap_err() {
            StorageError::CorruptData { preserved_to, .. } => {
                let copy = preserved_to.expect("corrupt copy should be created once");
                assert_eq!(fs::read(&copy).unwrap(), b"{broken");
                assert_eq!(fs::read(&broken).unwrap(), b"{broken");
            }
            other => panic!("expected CorruptData, got {other:?}"),
        }
    }
}
