//! Module enablement state persisted in `state/modules.enabled.json`.
//!
//! Mirrors `MyPowerTools.Runtime.ModuleStateStore`, supporting both default
//! modes (`"enabled"` and `"allowlist"`) and preserving unknown fields and
//! corrupt files.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::atomic::{atomic_write_json, preserve_unreadable_copy};
use crate::error::{Result, StorageError};
use crate::timestamp::{CiString, eq_ignore_case, now_utc_rfc3339};

/// Default mode where all discovered modules are enabled unless listed in `DisabledModules`.
pub const DEFAULT_MODE_ENABLED: &str = "enabled";
/// Default mode where only modules listed in `EnabledModules` (and not in `DisabledModules`) are enabled.
pub const DEFAULT_MODE_ALLOWLIST: &str = "allowlist";

fn default_mode_enabled() -> String {
    DEFAULT_MODE_ENABLED.to_string()
}

fn default_revision_one() -> u64 {
    1
}

/// Wire format matching `MyPowerTools.Runtime.ModuleStateSnapshot` (PascalCase on disk).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModuleStateSnapshot {
    #[serde(rename = "Revision", alias = "revision", default = "default_revision_one")]
    pub revision: u64,
    #[serde(rename = "DisabledModules", alias = "disabledModules", default)]
    pub disabled_modules: Vec<String>,
    #[serde(rename = "UpdatedAt", alias = "updatedAt", default)]
    pub updated_at: String,
    #[serde(
        rename = "DefaultMode",
        alias = "defaultMode",
        default = "default_mode_enabled"
    )]
    pub default_mode: String,
    #[serde(
        rename = "EnabledModules",
        alias = "enabledModules",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub enabled_modules: Option<Vec<String>>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl ModuleStateSnapshot {
    /// Return whether `default_mode` is `"allowlist"` (ordinal ignore-case).
    pub fn is_allowlist(&self) -> bool {
        eq_ignore_case(&self.default_mode, DEFAULT_MODE_ALLOWLIST)
    }

    /// Evaluate whether `module_id` is enabled under this snapshot's default mode.
    pub fn is_module_enabled(&self, module_id: &str) -> bool {
        let disabled = self
            .disabled_modules
            .iter()
            .any(|id| eq_ignore_case(id, module_id));
        if self.is_allowlist() {
            let allowed = self
                .enabled_modules
                .as_deref()
                .unwrap_or(&[])
                .iter()
                .any(|id| eq_ignore_case(id, module_id));
            allowed && !disabled
        } else {
            !disabled
        }
    }
}

struct ModuleStateInner {
    snapshot: Option<ModuleStateSnapshot>,
    preserved_corrupt: HashSet<PathBuf>,
}

/// Thread-safe synchronous store for `state/modules.enabled.json`.
pub struct ModuleStateStore {
    path: PathBuf,
    initial_enabled_modules: Option<Vec<String>>,
    inner: Mutex<ModuleStateInner>,
}

impl ModuleStateStore {
    /// Create a store defaulting to `"enabled"` mode unless `initial_enabled_modules`
    /// is provided, in which case a missing file initializes as `"allowlist"` and is
    /// persisted on first access (matching `ModuleStateStore.cs`).
    pub fn new(state_dir: &Path, initial_enabled_modules: Option<Vec<String>>) -> Self {
        let normalized_initial = initial_enabled_modules.map(|items| normalize_module_ids(items));
        Self {
            path: state_dir.join("modules.enabled.json"),
            initial_enabled_modules: normalized_initial,
            inner: Mutex::new(ModuleStateInner {
                snapshot: None,
                preserved_corrupt: HashSet::new(),
            }),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Return the current snapshot, initializing from disk or defaults.
    pub fn snapshot(&self) -> Result<ModuleStateSnapshot> {
        let mut guard = self.inner.lock().unwrap();
        Ok(self.load_locked(&mut guard)?.clone())
    }

    /// Return whether `module_id` is enabled under the persisted default mode.
    pub fn is_enabled(&self, module_id: &str) -> Result<bool> {
        let mut guard = self.inner.lock().unwrap();
        let snap = self.load_locked(&mut guard)?;
        Ok(snap.is_module_enabled(module_id))
    }

    /// Return the disabled module set (case-insensitively sorted).
    pub fn disabled_modules(&self) -> Result<Vec<String>> {
        let mut guard = self.inner.lock().unwrap();
        let snap = self.load_locked(&mut guard)?;
        Ok(snap.disabled_modules.clone())
    }

    /// Enable or disable `module_id` according to the snapshot's `DefaultMode`
    /// and persist atomically.
    pub fn set_module_enabled(&self, module_id: &str, enabled: bool) -> Result<ModuleStateSnapshot> {
        let mut guard = self.inner.lock().unwrap();
        let current = self.load_locked(&mut guard)?.clone();

        let mut disabled: BTreeSet<CiString> = current
            .disabled_modules
            .iter()
            .map(|id| CiString(id.clone()))
            .collect();
        let mut enabled_set: BTreeSet<CiString> = current
            .enabled_modules
            .as_deref()
            .unwrap_or(&[])
            .iter()
            .map(|id| CiString(id.clone()))
            .collect();

        let key = CiString(module_id.to_owned());
        if current.is_allowlist() {
            if enabled {
                enabled_set.insert(key.clone());
                disabled.remove(&key);
            } else {
                enabled_set.remove(&key);
                disabled.insert(key);
            }
        } else if enabled {
            disabled.remove(&key);
        } else {
            disabled.insert(key);
        }

        let next = ModuleStateSnapshot {
            revision: current.revision + 1,
            disabled_modules: disabled.into_iter().map(|c| c.0).collect(),
            updated_at: now_utc_rfc3339(),
            default_mode: current.default_mode,
            enabled_modules: Some(enabled_set.into_iter().map(|c| c.0).collect()),
            extra: current.extra,
        };

        atomic_write_json(&self.path, &next)?;
        guard.snapshot = Some(next.clone());
        Ok(next)
    }

    pub(crate) fn clear_cache(&self) {
        let mut guard = self.inner.lock().unwrap();
        guard.snapshot = None;
        guard.preserved_corrupt.clear();
    }

    fn load_locked<'a>(
        &self,
        guard: &'a mut ModuleStateInner,
    ) -> Result<&'a ModuleStateSnapshot> {
        if guard.snapshot.is_none() {
            let loaded = match fs::read(&self.path) {
                Ok(bytes) => self.parse_existing(guard, &bytes)?,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    match &self.initial_enabled_modules {
                        None => ModuleStateSnapshot {
                            revision: 1,
                            disabled_modules: Vec::new(),
                            updated_at: now_utc_rfc3339(),
                            default_mode: DEFAULT_MODE_ENABLED.to_string(),
                            enabled_modules: None,
                            extra: BTreeMap::new(),
                        },
                        Some(initial) => {
                            let snap = ModuleStateSnapshot {
                                revision: 1,
                                disabled_modules: Vec::new(),
                                updated_at: now_utc_rfc3339(),
                                default_mode: DEFAULT_MODE_ALLOWLIST.to_string(),
                                enabled_modules: Some(initial.clone()),
                                extra: BTreeMap::new(),
                            };
                            atomic_write_json(&self.path, &snap)?;
                            snap
                        }
                    }
                }
                Err(source) => return Err(StorageError::io(&self.path, source)),
            };
            guard.snapshot = Some(loaded);
        }
        Ok(guard.snapshot.as_ref().unwrap())
    }

    fn parse_existing(
        &self,
        guard: &mut ModuleStateInner,
        bytes: &[u8],
    ) -> Result<ModuleStateSnapshot> {
        let slice = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
        let text = match std::str::from_utf8(slice) {
            Ok(t) => t,
            Err(err) => {
                let preserved_to = self.preserve_once(guard);
                return Err(StorageError::CorruptData {
                    path: self.path.clone(),
                    preserved_to,
                    message: format!("modules.enabled.json is not valid UTF-8: {err}"),
                });
            }
        };
        let value: Value = match serde_json::from_str(text) {
            Ok(v) => v,
            Err(err) => {
                let preserved_to = self.preserve_once(guard);
                return Err(StorageError::CorruptData {
                    path: self.path.clone(),
                    preserved_to,
                    message: err.to_string(),
                });
            }
        };
        if value.is_null() {
            // Matches ModuleStateStore.Load: `snapshot ?? new ModuleStateSnapshot(1, [], ...)`.
            return Ok(ModuleStateSnapshot {
                revision: 1,
                disabled_modules: Vec::new(),
                updated_at: now_utc_rfc3339(),
                default_mode: DEFAULT_MODE_ENABLED.to_string(),
                enabled_modules: None,
                extra: BTreeMap::new(),
            });
        }
        if !value.is_object() {
            let preserved_to = self.preserve_once(guard);
            return Err(StorageError::CorruptData {
                path: self.path.clone(),
                preserved_to,
                message: "modules.enabled.json must be a JSON object.".to_string(),
            });
        }
        serde_json::from_value(value).map_err(|err| {
            let preserved_to = self.preserve_once(guard);
            StorageError::CorruptData {
                path: self.path.clone(),
                preserved_to,
                message: err.to_string(),
            }
        })
    }

    fn preserve_once(&self, guard: &mut ModuleStateInner) -> Option<PathBuf> {
        if guard.preserved_corrupt.contains(&self.path) {
            return None;
        }
        let copy = preserve_unreadable_copy(&self.path).ok().flatten();
        guard.preserved_corrupt.insert(self.path.clone());
        copy
    }
}

fn normalize_module_ids(items: Vec<String>) -> Vec<String> {
    let mut set = BTreeSet::new();
    for item in items {
        let trimmed = item.trim();
        if !trimmed.is_empty() {
            set.insert(CiString(trimmed.to_owned()));
        }
    }
    set.into_iter().map(|c| c.0).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::timestamp::unique_hex_id;

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "mpt-storage-modules-{label}-{}",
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
    fn enabled_default_mode_and_unknown_field_preservation() {
        let dir = TestDir::new("enabled");
        let store = ModuleStateStore::new(&dir.0, None);
        assert!(store.is_enabled("any-module").unwrap());
        assert!(!store.path().exists()); // No eager write when initial list is None.

        let snap = store.set_module_enabled("Foo", false).unwrap();
        assert_eq!(snap.default_mode, "enabled");
        assert!(!store.is_enabled("foo").unwrap());
        assert!(store.is_enabled("bar").unwrap());

        // Inject unknown field and reload.
        let mut raw: Value =
            serde_json::from_str(&fs::read_to_string(store.path()).unwrap()).unwrap();
        raw["ExtraFlag"] = Value::String("keep".to_string());
        fs::write(store.path(), serde_json::to_string_pretty(&raw).unwrap()).unwrap();

        let reloaded = ModuleStateStore::new(&dir.0, None);
        reloaded.set_module_enabled("Bar", false).unwrap();
        let after: Value =
            serde_json::from_str(&fs::read_to_string(reloaded.path()).unwrap()).unwrap();
        assert_eq!(after["ExtraFlag"], "keep");
        assert_eq!(after["DisabledModules"], serde_json::json!(["Bar", "Foo"]));
    }

    #[test]
    fn allowlist_default_mode_persists_initial_allowlist() {
        let dir = TestDir::new("allowlist");
        let store = ModuleStateStore::new(
            &dir.0,
            Some(vec![
                " Beta ".to_string(),
                "alpha".to_string(),
                "ALPHA".to_string(),
                "".to_string(),
            ]),
        );
        assert!(store.is_enabled("Alpha").unwrap());
        assert!(!store.is_enabled("gamma").unwrap());
        assert!(store.path().exists());

        let disk: Value = serde_json::from_str(&fs::read_to_string(store.path()).unwrap()).unwrap();
        assert_eq!(disk["DefaultMode"], "allowlist");
        assert_eq!(disk["EnabledModules"], serde_json::json!(["alpha", "Beta"]));

        store.set_module_enabled("gamma", true).unwrap();
        assert!(store.is_enabled("gamma").unwrap());
        store.set_module_enabled("alpha", false).unwrap();
        assert!(!store.is_enabled("alpha").unwrap());
        assert!(store
            .disabled_modules()
            .unwrap()
            .iter()
            .any(|id| eq_ignore_case(id, "alpha")));
    }

    #[test]
    fn corrupt_modules_file_is_preserved_untouched() {
        let dir = TestDir::new("corrupt");
        let path = dir.0.join("modules.enabled.json");
        fs::write(&path, b"[not-an-object]").unwrap();

        let store = ModuleStateStore::new(&dir.0, None);
        assert!(matches!(
            store.is_enabled("x").unwrap_err(),
            StorageError::CorruptData { .. }
        ));
        assert_eq!(fs::read(&path).unwrap(), b"[not-an-object]");
    }
}
