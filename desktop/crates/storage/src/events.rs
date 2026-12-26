//! Module event cursor and bounded JSONL history store (`state/module-events/`).
//!
//! Mirrors `MyPowerTools.Runtime.ModuleEventStore` with PascalCase event record
//! wire format (`ModuleId`, `Seq`, `Type`, `Time`, `Payload`) and cursor map
//! (`cursors.json`).

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::atomic::{
    JsonlReadReport, append_jsonl, atomic_write_json, preserve_unreadable_copy, read_jsonl,
    read_jsonl_lossy, write_jsonl_atomic,
};
use crate::error::{Result, StorageError};
use crate::paths::safe_file_name;
use crate::timestamp::CiString;

/// Maximum retained events per module matching `ModuleEventStore.MaxEventsPerModule`.
pub const MAX_EVENTS_PER_MODULE: usize = 1000;

/// Event record matching `ModuleEventStore.ModuleEventRecord` (PascalCase on disk).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModuleEventRecord {
    #[serde(rename = "ModuleId", alias = "moduleId")]
    pub module_id: String,
    #[serde(rename = "Seq", alias = "seq")]
    pub seq: u64,
    #[serde(rename = "Type", alias = "eventType", alias = "type")]
    pub event_type: String,
    #[serde(rename = "Time", alias = "time")]
    pub time: String,
    #[serde(rename = "Payload", alias = "payload", default)]
    pub payload: Map<String, Value>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

struct ModuleEventInner {
    cursors: Option<BTreeMap<CiString, u64>>,
    preserved_corrupt: HashSet<PathBuf>,
}

/// Thread-safe synchronous store for `state/module-events/`.
pub struct ModuleEventStore {
    root: PathBuf,
    cursor_path: PathBuf,
    max_events_per_module: usize,
    inner: Mutex<ModuleEventInner>,
}

impl ModuleEventStore {
    pub fn new(state_dir: &Path) -> Self {
        Self::with_limit(state_dir, MAX_EVENTS_PER_MODULE)
    }

    pub fn with_limit(state_dir: &Path, max_events_per_module: usize) -> Self {
        let root = state_dir.join("module-events");
        let cursor_path = root.join("cursors.json");
        Self {
            root,
            cursor_path,
            max_events_per_module: max_events_per_module.max(1),
            inner: Mutex::new(ModuleEventInner {
                cursors: None,
                preserved_corrupt: HashSet::new(),
            }),
        }
    }

    pub fn root_dir(&self) -> &Path {
        &self.root
    }

    pub fn cursor_path(&self) -> &Path {
        &self.cursor_path
    }

    pub fn history_path(&self, module_id: &str) -> PathBuf {
        self.root.join(format!("{}.jsonl", safe_file_name(module_id)))
    }

    pub fn load_cursors(&self) -> Result<BTreeMap<String, u64>> {
        let mut guard = self.inner.lock().unwrap();
        let map = self.load_cursors_locked(&mut guard)?;
        Ok(map.iter().map(|(k, &v)| (k.0.clone(), v)).collect())
    }

    pub fn cursor_for(&self, module_id: &str) -> Result<u64> {
        let mut guard = self.inner.lock().unwrap();
        let map = self.load_cursors_locked(&mut guard)?;
        Ok(map
            .get(&CiString(module_id.to_owned()))
            .copied()
            .unwrap_or(0))
    }

    /// Record an event: advance cursor high-water mark, save `cursors.json` atomically,
    /// append compact JSONL record, and trim history to `max_events_per_module`.
    pub fn record(&self, event: &ModuleEventRecord) -> Result<()> {
        let mut guard = self.inner.lock().unwrap();
        let map = self.load_cursors_locked(&mut guard)?;
        let key = CiString(event.module_id.clone());
        let next_seq = map.get(&key).copied().unwrap_or(0).max(event.seq);

        let mut next_map = map.clone();
        next_map.insert(key, next_seq);

        let serialized_cursors: BTreeMap<String, u64> =
            next_map.iter().map(|(k, &v)| (k.0.clone(), v)).collect();
        atomic_write_json(&self.cursor_path, &serialized_cursors)?;
        guard.cursors = Some(next_map);

        let path = self.history_path(&event.module_id);
        append_jsonl(&path, event)?;
        self.trim_history_if_needed(&path)?;
        Ok(())
    }

    pub fn read_history(&self, module_id: &str) -> Result<Vec<ModuleEventRecord>> {
        let _guard = self.inner.lock().unwrap();
        read_jsonl(&self.history_path(module_id))
    }

    pub fn read_history_lossy(&self, module_id: &str) -> Result<JsonlReadReport<ModuleEventRecord>> {
        let _guard = self.inner.lock().unwrap();
        read_jsonl_lossy(&self.history_path(module_id))
    }

    pub(crate) fn clear_cache(&self) {
        let mut guard = self.inner.lock().unwrap();
        guard.cursors = None;
        guard.preserved_corrupt.clear();
    }

    fn load_cursors_locked<'a>(
        &self,
        guard: &'a mut ModuleEventInner,
    ) -> Result<&'a BTreeMap<CiString, u64>> {
        if guard.cursors.is_none() {
            let loaded = match fs::read(&self.cursor_path) {
                Ok(bytes) => self.parse_cursors(guard, &bytes)?,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
                Err(source) => return Err(StorageError::io(&self.cursor_path, source)),
            };
            guard.cursors = Some(loaded);
        }
        Ok(guard.cursors.as_ref().unwrap())
    }

    fn parse_cursors(
        &self,
        guard: &mut ModuleEventInner,
        bytes: &[u8],
    ) -> Result<BTreeMap<CiString, u64>> {
        let slice = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
        let text = match std::str::from_utf8(slice) {
            Ok(t) => t,
            Err(err) => {
                let preserved_to = self.preserve_once(guard);
                return Err(StorageError::CorruptData {
                    path: self.cursor_path.clone(),
                    preserved_to,
                    message: format!("cursors.json is not valid UTF-8: {err}"),
                });
            }
        };
        let value: Value = match serde_json::from_str(text) {
            Ok(v) => v,
            Err(err) => {
                let preserved_to = self.preserve_once(guard);
                return Err(StorageError::CorruptData {
                    path: self.cursor_path.clone(),
                    preserved_to,
                    message: err.to_string(),
                });
            }
        };
        if value.is_null() {
            return Ok(BTreeMap::new());
        }
        let raw_map: BTreeMap<String, u64> = match serde_json::from_value(value) {
            Ok(m) => m,
            Err(err) => {
                let preserved_to = self.preserve_once(guard);
                return Err(StorageError::CorruptData {
                    path: self.cursor_path.clone(),
                    preserved_to,
                    message: err.to_string(),
                });
            }
        };
        let mut out = BTreeMap::new();
        for (k, v) in raw_map {
            let key = CiString(k);
            let existing = out.get(&key).copied().unwrap_or(0);
            out.insert(key, existing.max(v));
        }
        Ok(out)
    }

    fn trim_history_if_needed(&self, path: &Path) -> Result<()> {
        let text = match crate::atomic::read_text_utf8_strip_bom(path)? {
            Some(t) => t,
            None => return Ok(()),
        };
        let lines: Vec<&str> = text.lines().collect();
        if lines.len() <= self.max_events_per_module {
            return Ok(());
        }
        let start = lines.len() - self.max_events_per_module;
        let mut items: Vec<Value> = Vec::with_capacity(self.max_events_per_module);
        for line in &lines[start..] {
            if line.trim().is_empty() {
                continue;
            }
            let parsed: Value = serde_json::from_str(line).map_err(|source| {
                StorageError::invalid_data(
                    path,
                    format!("cannot trim corrupt event history line: {source}"),
                )
            })?;
            items.push(parsed);
        }
        write_jsonl_atomic(path, &items)
    }

    fn preserve_once(&self, guard: &mut ModuleEventInner) -> Option<PathBuf> {
        if guard.preserved_corrupt.contains(&self.cursor_path) {
            return None;
        }
        let copy = preserve_unreadable_copy(&self.cursor_path).ok().flatten();
        guard.preserved_corrupt.insert(self.cursor_path.clone());
        copy
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::timestamp::unique_hex_id;

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "mpt-storage-events-{label}-{}",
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
    fn records_cursors_and_bounds_history_with_unknown_fields() {
        let dir = TestDir::new("bound");
        let store = ModuleEventStore::with_limit(&dir.0, 3);

        for seq in 1..=5u64 {
            let mut payload = Map::new();
            payload.insert("seq".to_string(), Value::from(seq));
            let mut extra = BTreeMap::new();
            extra.insert("Extra".to_string(), Value::Bool(true));
            store
                .record(&ModuleEventRecord {
                    module_id: "ModA".to_string(),
                    seq,
                    event_type: "status.changed".to_string(),
                    time: "2026-01-01T00:00:00Z".to_string(),
                    payload,
                    extra,
                })
                .unwrap();
        }

        assert_eq!(store.cursor_for("moda").unwrap(), 5);
        let history = store.read_history("ModA").unwrap();
        assert_eq!(history.len(), 3);
        assert_eq!(history[0].seq, 3);
        assert_eq!(history[2].seq, 5);
        assert_eq!(history[2].extra["Extra"], Value::Bool(true));
    }
}
