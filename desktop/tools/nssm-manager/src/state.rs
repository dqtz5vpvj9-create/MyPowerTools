//! Per-`MPT_DATA_ROOT` shared state and migration snapshot persistence.
//!
//! All data-root file access rejects path traversal and symlinks/reparse points.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::{Context, Result, bail};

use crate::broker::ensure_no_reparse_point_within;
use crate::crypto::random_token_32;
use crate::models::NssmMigrationSnapshot;
use crate::validation::validate_service_name;

pub const MIGRATIONS_DIR_NAME: &str = "migrations";
const MAX_SNAPSHOT_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Debug, Default)]
pub struct RootState {
    pub active_units: Mutex<HashMap<String, u64>>,
    pub last_list_unix_ms: Mutex<Option<i64>>,
    pub last_service_count: Mutex<usize>,
}

impl RootState {
    pub fn record_list(&self, count: usize, unix_ms: i64) {
        if let Ok(mut ts) = self.last_list_unix_ms.lock() {
            *ts = Some(unix_ms);
        }
        if let Ok(mut c) = self.last_service_count.lock() {
            *c = count;
        }
    }

    pub fn enter_unit(&self, unit: &str) -> u64 {
        let mut map = self.active_units.lock().unwrap_or_else(|e| e.into_inner());
        let entry = map.entry(unit.to_string()).or_insert(0);
        *entry = entry.saturating_add(1);
        *entry
    }

    pub fn leave_unit(&self, unit: &str) {
        let mut map = self.active_units.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = map.get_mut(unit) {
            *entry = entry.saturating_sub(1);
            if *entry == 0 {
                map.remove(unit);
            }
        }
    }

    pub fn is_unit_active(&self, unit: &str) -> bool {
        let map = self.active_units.lock().unwrap_or_else(|e| e.into_inner());
        map.get(unit).copied().unwrap_or(0) > 0
    }
}

fn registry() -> &'static Mutex<HashMap<PathBuf, Arc<RootState>>> {
    static REGISTRY: OnceLock<Mutex<HashMap<PathBuf, Arc<RootState>>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn root_state(root: &Path) -> Arc<RootState> {
    let key = normalize_root_key(root);
    let mut map = registry().lock().unwrap_or_else(|e| e.into_inner());
    Arc::clone(map.entry(key).or_insert_with(|| Arc::new(RootState::default())))
}

fn normalize_root_key(root: &Path) -> PathBuf {
    fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf())
}

pub fn migrations_dir(root: &Path) -> PathBuf {
    root.join(MIGRATIONS_DIR_NAME)
}

pub fn migration_snapshot_path(root: &Path, service_name: &str) -> Result<PathBuf> {
    validate_service_name(service_name).map_err(anyhow::Error::msg)?;
    if service_name == "." || service_name == ".." || service_name.contains(':') {
        bail!("Service name is invalid.");
    }
    Ok(migrations_dir(root).join(format!("{service_name}.json")))
}

pub fn write_migration_snapshot_atomic(
    root: &Path,
    snapshot: &NssmMigrationSnapshot,
) -> Result<PathBuf> {
    let path = migration_snapshot_path(root, &snapshot.service_name)?;
    let dir = migrations_dir(root);
    ensure_no_reparse_point_within(root, &dir)?;
    fs::create_dir_all(&dir)
        .with_context(|| format!("Failed to create migrations directory {}", dir.display()))?;
    ensure_no_reparse_point_within(root, &dir)?;
    ensure_no_reparse_point_within(root, &path)?;

    let suffix = random_token_32().context("Failed to generate temp snapshot token")?;
    let tmp_path = dir.join(format!(".{}.{suffix}.tmp", snapshot.service_name));
    let bytes =
        serde_json::to_vec_pretty(snapshot).context("Failed to serialize migration snapshot")?;
    if bytes.len() as u64 > MAX_SNAPSHOT_BYTES {
        bail!("Migration snapshot size is invalid.");
    }

    let write_result = (|| -> Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
            .with_context(|| format!("Failed to create temp snapshot {}", tmp_path.display()))?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp_path, &path).with_context(|| {
            format!(
                "Failed to replace migration snapshot {} -> {}",
                tmp_path.display(),
                path.display()
            )
        })?;
        Ok(())
    })();

    if write_result.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_result?;
    Ok(path)
}

pub fn read_migration_snapshot(root: &Path, service_name: &str) -> Result<NssmMigrationSnapshot> {
    let path = migration_snapshot_path(root, service_name)?;
    ensure_no_reparse_point_within(root, &path)?;
    let metadata = fs::symlink_metadata(&path)
        .with_context(|| format!("Migration snapshot not found: {}", path.display()))?;
    if !metadata.is_file() || metadata.len() == 0 || metadata.len() > MAX_SNAPSHOT_BYTES {
        bail!("Migration snapshot size is invalid.");
    }
    let mut file = File::open(&path)?;
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    (&mut file)
        .take(MAX_SNAPSHOT_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.is_empty() || bytes.len() as u64 > MAX_SNAPSHOT_BYTES {
        bail!("Migration snapshot size is invalid.");
    }
    let snapshot: NssmMigrationSnapshot =
        serde_json::from_slice(&bytes).context("Migration snapshot is invalid.")?;
    if snapshot.schema_version != 1 {
        bail!("Migration snapshot schema version is unsupported.");
    }
    if !snapshot.service_name.eq_ignore_ascii_case(service_name) {
        bail!("Migration snapshot service name mismatch.");
    }
    Ok(snapshot)
}

pub fn list_migration_snapshots(root: &Path) -> Result<Vec<String>> {
    let dir = migrations_dir(root);
    if !dir.exists() {
        return Ok(Vec::new());
    }
    ensure_no_reparse_point_within(root, &dir)?;
    let mut names = Vec::new();
    for entry in fs::read_dir(&dir)? {
        let entry = entry?;
        let entry_path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&entry_path) else {
            continue;
        };
        if !meta.is_file() || ensure_no_reparse_point_within(root, &entry_path).is_err() {
            continue;
        }
        let file_name = entry.file_name();
        let Some(name_str) = file_name.to_str() else {
            continue;
        };
        if name_str.starts_with('.') {
            continue;
        }
        if let Some(stem) = name_str.strip_suffix(".json") {
            if validate_service_name(stem).is_ok() {
                names.push(stem.to_string());
            }
        }
    }
    names.sort_by_key(|a| a.to_ascii_lowercase());
    Ok(names)
}
