//! Per-data-root shared async locks, path confinement, reparse-point checks, and cross-process file lock.

#![cfg(feature = "backend")]

use std::collections::HashMap;
use std::fs::File;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

use crate::models::TOOL_ID;

const STATE_LOCK_FILE: &str = "cleanup-state.lock";
const STATE_LOCK_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone)]
pub struct RootLocks {
    pub scan_lock: Arc<tokio::sync::Mutex<()>>,
    pub state_lock: Arc<tokio::sync::Mutex<()>>,
}

static ROOT_LOCKS: OnceLock<Mutex<HashMap<PathBuf, RootLocks>>> = OnceLock::new();

pub fn locks_for_root(state_dir: &Path) -> RootLocks {
    let key = normalize_key(state_dir);
    let map_mutex = ROOT_LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut map = map_mutex.lock().unwrap_or_else(|e| e.into_inner());
    map.entry(key)
        .or_insert_with(|| RootLocks {
            scan_lock: Arc::new(tokio::sync::Mutex::new(())),
            state_lock: Arc::new(tokio::sync::Mutex::new(())),
        })
        .clone()
}

fn normalize_key(path: &Path) -> PathBuf {
    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    #[cfg(windows)]
    {
        PathBuf::from(resolved.to_string_lossy().to_ascii_lowercase())
    }
    #[cfg(not(windows))]
    {
        resolved
    }
}

/// Resolves `<root>/state/tools/local-lag-cleaner` with strict confinement and symlink/reparse checks.
pub fn resolve_data_directory(root: &Path) -> Result<PathBuf> {
    if root.as_os_str().is_empty() {
        anyhow::bail!("[validation.failed] MPT_DATA_ROOT 不能为空。");
    }
    for comp in root.components() {
        if matches!(comp, Component::ParentDir) {
            anyhow::bail!("[validation.failed] MPT_DATA_ROOT 不允许包含 '..'。");
        }
    }
    let root_abs = if root.is_absolute() {
        root.to_path_buf()
    } else {
        std::env::current_dir()
            .context("resolve current dir")?
            .join(root)
    };
    mpt_broker::protected::reject_device_or_ads_path(&root_abs)
        .map_err(|e| anyhow::anyhow!("[validation.failed] MPT_DATA_ROOT 非法：{e}"))?;
    let data_dir = root_abs.join("state").join("tools").join(TOOL_ID);
    ensure_no_reparse_in_existing_chain(&root_abs)?;
    std::fs::create_dir_all(&data_dir)
        .with_context(|| format!("create tool data directory {}", data_dir.display()))?;
    ensure_no_reparse_within(&root_abs, &data_dir)?;

    let canon_root = std::fs::canonicalize(&root_abs).unwrap_or_else(|_| root_abs.clone());
    let canon_data = std::fs::canonicalize(&data_dir).unwrap_or_else(|_| data_dir.clone());
    if !canon_data.starts_with(&canon_root) {
        anyhow::bail!("[validation.failed] Tool data directory escaped the MPT data root.");
    }
    Ok(data_dir)
}

/// Checks whether `path` itself is a symlink / Windows reparse point (without walking
/// ancestors above `MPT_DATA_ROOT` so junctions above the data root do not break startup).
pub fn ensure_no_reparse_in_existing_chain(path: &Path) -> Result<()> {
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() || is_windows_reparse_point(&meta) {
            anyhow::bail!(
                "[permission.required] 路径包含重解析点或符号链接：{}",
                path.display()
            );
        }
    }
    Ok(())
}

/// Checks whether `path` or any component strictly inside `root` (up to and including `root`,
/// never walking above `root`) is a symlink / Windows reparse point.
pub fn ensure_no_reparse_within(root: &Path, path: &Path) -> Result<()> {
    let mut current = Some(path);
    while let Some(p) = current {
        ensure_no_reparse_in_existing_chain(p)?;
        if p == root {
            return Ok(());
        }
        current = p.parent();
    }
    Ok(())
}

#[cfg(windows)]
fn is_windows_reparse_point(meta: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
    (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
}

#[cfg(not(windows))]
fn is_windows_reparse_point(_meta: &std::fs::Metadata) -> bool {
    false
}

/// Cross-process exclusive lock file matching legacy `cleanup-state.lock` semantics.
pub struct CrossProcessLock {
    _file: File,
}

impl CrossProcessLock {
    pub async fn acquire_async(state_dir: &Path) -> Result<Self> {
        let dir = state_dir.to_path_buf();
        let deadline = Instant::now() + STATE_LOCK_TIMEOUT;
        loop {
            match try_open_exclusive(&dir) {
                Ok(file) => return Ok(Self { _file: file }),
                Err(err) if is_busy_error(&err) && Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                Err(err) => {
                    return Err(anyhow::Error::new(err)
                        .context("[io.failed] 无法获取 cleanup-state.lock"));
                }
            }
        }
    }

    pub fn acquire_blocking(state_dir: &Path) -> Result<Self> {
        let deadline = Instant::now() + STATE_LOCK_TIMEOUT;
        loop {
            match try_open_exclusive(state_dir) {
                Ok(file) => return Ok(Self { _file: file }),
                Err(err) if is_busy_error(&err) && Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(err) => {
                    return Err(anyhow::Error::new(err)
                        .context("[io.failed] 无法获取 cleanup-state.lock"));
                }
            }
        }
    }
}

fn try_open_exclusive(state_dir: &Path) -> std::io::Result<File> {
    std::fs::create_dir_all(state_dir)?;
    let path = state_dir.join(STATE_LOCK_FILE);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .share_mode(0) // FILE_SHARE_NONE — exact parity with C# FileShare.None
            .open(path)
    }
    #[cfg(not(windows))]
    {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        file.try_lock().map_err(|err| match err {
            std::fs::TryLockError::WouldBlock => {
                std::io::Error::new(std::io::ErrorKind::WouldBlock, "lock held")
            }
            std::fs::TryLockError::Error(e) => e,
        })?;
        Ok(file)
    }
}

fn is_busy_error(err: &std::io::Error) -> bool {
    if matches!(
        err.kind(),
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::PermissionDenied
    ) {
        return true;
    }
    #[cfg(windows)]
    {
        // ERROR_SHARING_VIOLATION (32) or ERROR_LOCK_VIOLATION (33)
        matches!(err.raw_os_error(), Some(32 | 33))
    }
    #[cfg(not(windows))]
    {
        false
    }
}
