use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::archive::{ExtractionLimits, extract_zip_safely};
use crate::error::{Result, UpdaterError};
use crate::feed::{DELTA_PLAN_KIND, DeltaPlan, HealthCheckReport};
use crate::hash::{constant_time_eq_ascii_ignore_case, sha256_file, verify_file_integrity};
use crate::layout::{WINDOWS_LEGACY_DOTNET_MARKERS, resolve_version_pinned_subdir};
use crate::path_guard::{
    is_strictly_inside, is_symlink_entry, normalize_relative_path, paths_equal,
    resolve_inside_root, resolve_path_preserving_missing, validate_install_layout_paths,
};
use crate::time::{format_backup_stamp, format_utc_now, unix_now_secs};

pub const ROLLBACK_FAILED_MARKER: &str = "ROLLBACK-FAILED.txt";
pub const UPDATE_LOCK_FILE: &str = "ota-update.lock";
pub const DEV_OVERLAY_MARKER: &str = "dev-update.manifest.json";

/// Monotonic transaction counter combined with timestamp + PID for unique names without
/// needing a random UUID dependency.
fn next_transaction_id(prefix: &str) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let stamp = format_backup_stamp(unix_now_secs());
    let pid = std::process::id();
    format!("{prefix}-{stamp}-{pid}-{seq}")
}

/// Atomically writes bytes to `path` via a unique same-directory temporary file,
/// `sync_all`, and rename. Never leaves a partially written file on failure.
pub fn atomic_write_bytes(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().ok_or_else(|| {
        UpdaterError::UnsafePath(format!("path has no parent directory: '{}'", path.display()))
    })?;
    fs::create_dir_all(parent)?;

    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "state".to_owned());
    let tmp_name = format!(".{file_name}.{}.tmp", next_transaction_id("w"));
    let tmp_path = parent.join(tmp_name);

    let write_res = (|| -> Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = replace_file_preserving_target(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

/// Atomically writes pretty-printed UTF-8 JSON (without BOM).
pub fn atomic_write_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let json = serde_json::to_vec_pretty(value)?;
    atomic_write_bytes(path, &json)
}

/// Replaces `dest` with `src` atomically on Unix, and safely swaps with backup on Windows
/// so a failed rename never deletes `dest`.
fn replace_file_preserving_target(src: &Path, dest: &Path) -> Result<()> {
    #[cfg(not(windows))]
    {
        fs::rename(src, dest)?;
        Ok(())
    }
    #[cfg(windows)]
    {
        if !dest.exists() {
            fs::rename(src, dest)?;
            return Ok(());
        }
        let backup = dest.with_extension(format!("{}.bak", next_transaction_id("rep")));
        fs::rename(dest, &backup)?;
        match fs::rename(src, dest) {
            Ok(()) => {
                let _ = fs::remove_file(&backup);
                Ok(())
            }
            Err(err) => {
                let _ = fs::rename(&backup, dest);
                Err(UpdaterError::Io(err))
            }
        }
    }
}

/// Recursively copies a directory without following symlinks.
pub fn copy_dir_recursive(source: &Path, destination: &Path) -> Result<()> {
    if !source.is_dir() {
        return Err(UpdaterError::NotFound(source.to_path_buf()));
    }
    fs::create_dir_all(destination)?;
    let mut entries = fs::read_dir(source)?
        .collect::<std::result::Result<Vec<_>, std::io::Error>>()?;
    entries.sort_by_key(|e| e.file_name());

    for entry in entries {
        let src_path = entry.path();
        if is_symlink_entry(&src_path) {
            return Err(UpdaterError::UnsafePath(format!(
                "refusing to copy symbolic link '{}'",
                src_path.display()
            )));
        }
        let rel = src_path
            .strip_prefix(source)
            .map_err(|_| UpdaterError::UnsafePath(src_path.display().to_string()))?;
        let dst_path = destination.join(rel);
        let meta = entry.metadata()?;
        if meta.is_dir() {
            copy_dir_recursive(&src_path, &dst_path)?;
        } else if meta.is_file() {
            if let Some(parent) = dst_path.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::copy(&src_path, &dst_path)?;
            #[cfg(unix)]
            {
                let _ = fs::set_permissions(&dst_path, meta.permissions());
            }
        }
    }
    Ok(())
}

/// Removes a directory only after verifying it sits strictly inside `expected_parent`
/// and matches `expected_leaf`.
fn remove_validated_child_dir(
    target: &Path,
    expected_parent: &Path,
    expected_leaf: &str,
) -> Result<()> {
    let leaf = target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if !is_strictly_inside(expected_parent, target) || leaf != expected_leaf {
        return Err(UpdaterError::UnsafePath(format!(
            "refusing to remove unexpected directory '{}'",
            target.display()
        )));
    }
    if target.is_dir() {
        fs::remove_dir_all(target)?;
    }
    Ok(())
}

/// Cross-process exclusive lock file acquired via `create_new(true)`.
#[derive(Debug)]
pub struct UpdateLock {
    path: PathBuf,
    _file: File,
}

impl UpdateLock {
    pub fn acquire(state_root: &Path) -> Result<Self> {
        fs::create_dir_all(state_root)?;
        let path = state_root.join(UPDATE_LOCK_FILE);
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|err| {
                if err.kind() == std::io::ErrorKind::AlreadyExists {
                    UpdaterError::Locked(path.clone())
                } else {
                    UpdaterError::Io(err)
                }
            })?;
        let payload = serde_json::json!({
            "pid": std::process::id(),
            "acquiredAtUtc": format_utc_now()
        });
        let _ = file.write_all(&serde_json::to_vec(&payload).unwrap_or_default());
        let _ = file.sync_all();
        Ok(Self { path, _file: file })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for UpdateLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Classification of what currently occupies `install_root`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum ExistingInstall {
    Fresh,
    Rust {
        version: Option<String>,
        missing_executables: Vec<String>,
    },
    LegacyDotNet {
        version: Option<String>,
        markers: Vec<String>,
    },
    Partial {
        reason: String,
    },
}

impl ExistingInstall {
    pub fn is_installed(&self) -> bool {
        !matches!(self, Self::Fresh)
    }

    pub fn version(&self) -> Option<&str> {
        match self {
            Self::Rust { version, .. } | Self::LegacyDotNet { version, .. } => version.as_deref(),
            Self::Fresh | Self::Partial { .. } => None,
        }
    }

    pub fn is_legacy_dotnet(&self) -> bool {
        matches!(self, Self::LegacyDotNet { .. })
    }
}

/// Detects whether `install_root` is empty, holds a Rust-native installation,
/// holds a legacy .NET installation, or is a corrupted/partial installation.
pub fn detect_existing_install(
    install_root: &Path,
    state_root: &Path,
    expected_rust_executables: &[&str],
) -> ExistingInstall {
    if !install_root.exists() {
        return ExistingInstall::Fresh;
    }
    if !install_root.is_dir() {
        return ExistingInstall::Partial {
            reason: format!(
                "install location '{}' is not a directory",
                install_root.display()
            ),
        };
    }

    let recorded_version = read_recorded_version(install_root, state_root);
    let legacy_markers: Vec<String> = WINDOWS_LEGACY_DOTNET_MARKERS
        .iter()
        .filter(|rel| {
            let p = install_root.join(rel.replace('/', std::path::MAIN_SEPARATOR_STR));
            p.exists()
        })
        .map(|s| (*s).to_owned())
        .collect();

    let has_any_rust_exe = expected_rust_executables
        .iter()
        .any(|name| install_root.join(name).is_file());
    let missing_rust_exes: Vec<String> = expected_rust_executables
        .iter()
        .filter(|name| !install_root.join(name).is_file())
        .map(|s| (*s).to_owned())
        .collect();

    // Check legacy .NET layout first when Rust binaries are absent or incomplete.
    if !legacy_markers.is_empty() && !missing_rust_exes.is_empty() {
        return ExistingInstall::LegacyDotNet {
            version: recorded_version,
            markers: legacy_markers,
        };
    }

    if has_any_rust_exe {
        return ExistingInstall::Rust {
            version: recorded_version,
            missing_executables: missing_rust_exes,
        };
    }

    // Check Rust-only version-pinned app subdirectories (for example `app-0.1.0\`).
    if let Some((subdir_version, subdir_path)) = resolve_version_pinned_subdir(install_root) {
        let subdir_has_any = expected_rust_executables
            .iter()
            .any(|name| subdir_path.join(name).is_file());
        if subdir_has_any {
            let subdir_missing = expected_rust_executables
                .iter()
                .filter(|name| !subdir_path.join(name).is_file())
                .map(|s| (*s).to_owned())
                .collect();
            let version = recorded_version
                .or_else(|| read_recorded_version(&subdir_path, state_root))
                .or(subdir_version);
            return ExistingInstall::Rust {
                version,
                missing_executables: subdir_missing,
            };
        }
    }

    let is_empty = fs::read_dir(install_root)
        .map(|mut it| it.next().is_none())
        .unwrap_or(false);
    if is_empty {
        ExistingInstall::Fresh
    } else {
        ExistingInstall::Partial {
            reason: "directory is non-empty but lacks both Rust and legacy .NET executables"
                .to_owned(),
        }
    }
}

fn read_recorded_version(install_root: &Path, state_root: &Path) -> Option<String> {
    for candidate in [
        state_root.join("installed-release.json"),
        install_root.join("active-version.json"),
        install_root.join(DEV_OVERLAY_MARKER),
        install_root.join("install.manifest.json"),
        install_root.join("build-provenance.json"),
    ] {
        if let Ok(bytes) = fs::read(&candidate)
            && let Ok(val) = serde_json::from_slice::<serde_json::Value>(&bytes)
            && let Some(ver) = val
                .get("version")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        {
            return Some(ver.to_owned());
        }
    }
    None
}

/// Persisted backup entry for a file touched by a delta update transaction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeltaBackupRecord {
    pub relative_path: String,
    pub existed: bool,
}

/// Persisted journal tracking an in-flight install/upgrade/delta transaction so a
/// crashed run can be safely recovered.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TransactionJournal {
    pub transaction_id: String,
    pub kind: String,
    pub phase: String,
    pub target_version: String,
    pub install_root: String,
    pub staging_dir: Option<String>,
    pub backup_dir: Option<String>,
    pub had_previous: bool,
    pub is_legacy_migration: bool,
    pub started_at_utc: String,
    pub completed_at_utc: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub delta_backups: Vec<DeltaBackupRecord>,
}

/// Result of a full directory-swap installation or upgrade.
#[derive(Debug, Clone)]
pub struct FullSwapOutcome {
    pub transaction_id: String,
    pub had_previous: bool,
    pub legacy_backup_dir: Option<PathBuf>,
    pub health: HealthCheckReport,
}

/// Performs a transactional full install or upgrade from `staged_source` into `install_root`.
///
/// Guarantees:
/// - Validates path constraints (`install_root`, `data_root`, `staged_source` disjoint, non-symlink).
/// - Acquires exclusive `UpdateLock`.
/// - Never deletes or modifies `data_root` user data.
/// - Stages a copy into a sibling directory before touching `install_root`.
/// - Moves existing installation to a timestamped sibling backup.
/// - Removes stale `dev-update.manifest.json` from the new payload root.
/// - Runs `health_check` against the newly installed directory.
/// - Automatically rolls back on ANY failure; writes `ROLLBACK-FAILED.txt` and preserves
///   backup & staging directories if rollback itself fails.
#[allow(clippy::too_many_arguments)]
pub fn apply_full_install<F>(
    staged_source: &Path,
    install_root: &Path,
    data_root: &Path,
    state_root: &Path,
    target_version: &str,
    keep_backup: bool,
    is_legacy_migration: bool,
    health_check: F,
) -> Result<FullSwapOutcome>
where
    F: FnOnce(&Path) -> Result<HealthCheckReport>,
{
    validate_install_layout_paths(install_root, data_root, Some(staged_source))?;
    if !staged_source.is_dir() {
        return Err(UpdaterError::NotFound(staged_source.to_path_buf()));
    }

    let _lock = UpdateLock::acquire(state_root)?;
    let install_parent = install_root.parent().ok_or_else(|| {
        UpdaterError::UnsafePath(format!(
            "install root has no parent directory: '{}'",
            install_root.display()
        ))
    })?;
    fs::create_dir_all(install_parent)?;
    fs::create_dir_all(data_root)?;
    fs::create_dir_all(state_root)?;

    let tx_id = next_transaction_id("full");
    let tx_dir = state_root.join("transactions").join(&tx_id);
    fs::create_dir_all(&tx_dir)?;
    let journal_path = tx_dir.join("journal.json");

    let stem = install_root
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "MyPowerTools".to_owned());
    let staging_dir = install_parent.join(format!("{stem}.__staging__.{tx_id}"));
    let backup_dir = install_parent.join(format!("{stem}.__backup__.{tx_id}"));
    let had_previous = install_root.exists();

    let mut journal = TransactionJournal {
        transaction_id: tx_id.clone(),
        kind: if is_legacy_migration {
            "legacy-migration".to_owned()
        } else {
            "full".to_owned()
        },
        phase: "staging".to_owned(),
        target_version: target_version.to_owned(),
        install_root: install_root.display().to_string(),
        staging_dir: Some(staging_dir.display().to_string()),
        backup_dir: had_previous.then(|| backup_dir.display().to_string()),
        had_previous,
        is_legacy_migration,
        started_at_utc: format_utc_now(),
        completed_at_utc: None,
        delta_backups: Vec::new(),
    };
    atomic_write_json(&journal_path, &journal)?;

    // Step 1: Copy payload into sibling staging directory (never touches existing install).
    if let Err(err) = copy_dir_recursive(staged_source, &staging_dir) {
        let _ = fs::remove_dir_all(&staging_dir);
        let _ = fs::remove_dir_all(&tx_dir);
        return Err(err);
    }
    // Remove stale dev overlay marker from the staged payload.
    let stale_marker = staging_dir.join(DEV_OVERLAY_MARKER);
    if stale_marker.is_file() {
        let _ = fs::remove_file(&stale_marker);
    }

    // Step 2: Swap directories.
    journal.phase = "swapping".to_owned();
    atomic_write_json(&journal_path, &journal)?;

    let mut old_moved = false;
    let mut new_moved = false;

    let swap_and_verify = (|| -> Result<HealthCheckReport> {
        if had_previous {
            fs::rename(install_root, &backup_dir)?;
            old_moved = true;
        }
        fs::rename(&staging_dir, install_root)?;
        new_moved = true;

        journal.phase = "verifying".to_owned();
        atomic_write_json(&journal_path, &journal)?;

        let report = health_check(install_root)?;
        if !report.ok {
            return Err(UpdaterError::HealthCheckFailed(format!(
                "{} critical check(s) failed",
                report.failed_count
            )));
        }
        Ok(report)
    })();

    match swap_and_verify {
        Ok(health) => {
            let legacy_backup = if is_legacy_migration && old_moved {
                Some(backup_dir.clone())
            } else if keep_backup && old_moved {
                Some(backup_dir.clone())
            } else {
                None
            };

            journal.phase = "committed".to_owned();
            journal.completed_at_utc = Some(format_utc_now());
            atomic_write_json(&journal_path, &journal)?;

            if old_moved && legacy_backup.is_none() {
                let leaf = backup_dir
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let _ = remove_validated_child_dir(&backup_dir, install_parent, &leaf);
            }

            Ok(FullSwapOutcome {
                transaction_id: tx_id,
                had_previous,
                legacy_backup_dir: legacy_backup,
                health,
            })
        }
        Err(cause) => {
            journal.phase = "rolling-back".to_owned();
            let _ = atomic_write_json(&journal_path, &journal);

            let rollback_res = (|| -> Result<()> {
                if new_moved {
                    fs::rename(install_root, &staging_dir)?;
                }
                if old_moved {
                    fs::rename(&backup_dir, install_root)?;
                }
                Ok(())
            })();

            match rollback_res {
                Ok(()) => {
                    let _ = fs::remove_dir_all(&staging_dir);
                    journal.phase = "rolled-back".to_owned();
                    journal.completed_at_utc = Some(format_utc_now());
                    let _ = atomic_write_json(&journal_path, &journal);
                    Err(UpdaterError::RolledBack(cause.to_string()))
                }
                Err(rollback_err) => {
                    let hint = format!(
                        "backup='{}', staging='{}', target='{}', tx_dir='{}'",
                        backup_dir.display(),
                        staging_dir.display(),
                        install_root.display(),
                        tx_dir.display()
                    );
                    let marker_body = format!(
                        "Full install/update rollback failed at {}.\nCause: {cause}\nRollback error: {rollback_err}\nRecovery: {hint}\n",
                        format_utc_now()
                    );
                    let _ = atomic_write_bytes(&tx_dir.join(ROLLBACK_FAILED_MARKER), marker_body.as_bytes());
                    Err(UpdaterError::RollbackFailed {
                        cause: cause.to_string(),
                        rollback: rollback_err.to_string(),
                        recovery_hint: hint,
                    })
                }
            }
        }
    }
}

/// Result of a delta package application.
#[derive(Debug, Clone)]
pub struct DeltaApplyOutcome {
    pub transaction_id: String,
    pub copied_files: usize,
    pub deleted_files: usize,
    pub pending_deletes: usize,
    pub source_manifest_bytes: Vec<u8>,
    pub health: HealthCheckReport,
}

#[derive(Debug, Clone)]
struct DeltaBackupEntry {
    target_path: PathBuf,
    backup_path: PathBuf,
    existed: bool,
}

/// Applies a verified delta OTA ZIP package transactionally with drift checking,
/// backup journal, reverse-order rollback, and `ROLLBACK-FAILED.txt` safety marker.
#[allow(clippy::too_many_arguments)]
pub fn apply_delta_update<F>(
    delta_zip_path: &Path,
    expected_package_sha256: &str,
    install_root: &Path,
    data_root: &Path,
    target_manifest_path: &Path,
    state_root: &Path,
    apply_deletes: bool,
    keep_backup: bool,
    skip_drift_check: bool,
    protected_paths: &[&str],
    health_check: F,
) -> Result<DeltaApplyOutcome>
where
    F: FnOnce(&Path) -> Result<HealthCheckReport>,
{
    validate_install_layout_paths(install_root, data_root, None)?;
    if !install_root.is_dir() {
        return Err(UpdaterError::NotFound(install_root.to_path_buf()));
    }
    verify_file_integrity(delta_zip_path, expected_package_sha256, None)?;
    let (_, actual_target_manifest_sha) = sha256_file(target_manifest_path)?;

    let _lock = UpdateLock::acquire(state_root)?;
    let tx_id = next_transaction_id("delta");
    let tx_parent = state_root.join("transactions");
    let tx_dir = tx_parent.join(&tx_id);
    let extract_dir = tx_dir.join("extracted");
    let backup_dir = tx_dir.join("backup");
    fs::create_dir_all(&extract_dir)?;
    fs::create_dir_all(&backup_dir)?;

    if let Err(err) = extract_zip_safely(delta_zip_path, &extract_dir, ExtractionLimits::default()) {
        let _ = fs::remove_dir_all(&tx_dir);
        return Err(err);
    }

    let plan_path = extract_dir.join("ota-plan.json");
    let source_manifest_path = extract_dir.join("source-manifest.json");
    let plan: DeltaPlan = serde_json::from_slice(&fs::read(&plan_path)?)?;
    if plan.schema_version != 1 || plan.kind != DELTA_PLAN_KIND {
        let _ = fs::remove_dir_all(&tx_dir);
        return Err(UpdaterError::InvalidFeed(
            "unsupported OTA delta plan".to_owned(),
        ));
    }
    let (source_manifest_bytes, actual_source_manifest_sha) = {
        let bytes = fs::read(&source_manifest_path)?;
        let (_, sha) = sha256_file(&source_manifest_path)?;
        (bytes, sha)
    };
    if !constant_time_eq_ascii_ignore_case(&actual_target_manifest_sha, &plan.target_manifest_sha256)
    {
        let _ = fs::remove_dir_all(&tx_dir);
        return Err(UpdaterError::IntegrityMismatch {
            path: target_manifest_path.display().to_string(),
            detail: "target manifest hash does not match delta plan".to_owned(),
        });
    }
    if !constant_time_eq_ascii_ignore_case(&actual_source_manifest_sha, &plan.source_manifest_sha256)
    {
        let _ = fs::remove_dir_all(&tx_dir);
        return Err(UpdaterError::IntegrityMismatch {
            path: "source-manifest.json".to_owned(),
            detail: "source manifest hash does not match delta plan".to_owned(),
        });
    }

    let mut protected = BTreeSet::new();
    for p in protected_paths {
        protected.insert(normalize_relative_path(p)?.to_ascii_lowercase());
    }
    let mut seen_ops = BTreeSet::new();
    let payload_root = extract_dir.join("payload");

    // Pre-validate every copy & delete entry before touching install_root.
    for entry in &plan.copy {
        let rel = normalize_relative_path(&entry.path)?;
        if !seen_ops.insert(rel.to_ascii_lowercase()) {
            let _ = fs::remove_dir_all(&tx_dir);
            return Err(UpdaterError::InvalidFeed(format!(
                "duplicate delta operation path '{rel}'"
            )));
        }
        let payload_file = resolve_inside_root(&payload_root, &rel)?;
        verify_file_integrity(&payload_file, &entry.sha256, Some(entry.length))?;

        let target_file = resolve_inside_root(install_root, &rel)?;
        if !skip_drift_check {
            match (&entry.target_sha256, entry.target_length) {
                (None, _) => {
                    if target_file.exists() {
                        let _ = fs::remove_dir_all(&tx_dir);
                        return Err(UpdaterError::IntegrityMismatch {
                            path: rel,
                            detail: "target gained an unexpected file after manifest generation"
                                .to_owned(),
                        });
                    }
                }
                (Some(expected_sha), expected_len) => {
                    verify_file_integrity(&target_file, expected_sha, expected_len)?;
                }
            }
        }
    }

    for entry in &plan.delete {
        let rel = normalize_relative_path(&entry.path)?;
        let fold = rel.to_ascii_lowercase();
        if !seen_ops.insert(fold.clone()) {
            let _ = fs::remove_dir_all(&tx_dir);
            return Err(UpdaterError::InvalidFeed(format!(
                "duplicate delta operation path '{rel}'"
            )));
        }
        if protected.contains(&fold) {
            let _ = fs::remove_dir_all(&tx_dir);
            return Err(UpdaterError::UnsafePath(format!(
                "delta plan attempts to delete protected file '{rel}'"
            )));
        }
        if !skip_drift_check {
            let target_file = resolve_inside_root(install_root, &rel)?;
            verify_file_integrity(&target_file, &entry.target_sha256, Some(entry.target_length))?;
        }
    }

    // Back up every affected file first and persist a crash-recovery journal before mutating.
    let journal_path = tx_dir.join("journal.json");
    let mut journal_entries = Vec::new();
    let mut delta_records = Vec::new();
    for entry in &plan.copy {
        let rel = normalize_relative_path(&entry.path)?;
        let target_file = resolve_inside_root(install_root, &rel)?;
        let backup_file = resolve_inside_root(&backup_dir, &rel)?;
        let existed = target_file.is_file();
        if existed {
            if let Some(parent) = backup_file.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::copy(&target_file, &backup_file)?;
        }
        journal_entries.push(DeltaBackupEntry {
            target_path: target_file,
            backup_path: backup_file,
            existed,
        });
        delta_records.push(DeltaBackupRecord {
            relative_path: rel,
            existed,
        });
    }
    if apply_deletes {
        for entry in &plan.delete {
            let rel = normalize_relative_path(&entry.path)?;
            let target_file = resolve_inside_root(install_root, &rel)?;
            let backup_file = resolve_inside_root(&backup_dir, &rel)?;
            let existed = target_file.is_file();
            if existed {
                if let Some(parent) = backup_file.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::copy(&target_file, &backup_file)?;
            }
            journal_entries.push(DeltaBackupEntry {
                target_path: target_file,
                backup_path: backup_file,
                existed,
            });
            delta_records.push(DeltaBackupRecord {
                relative_path: rel,
                existed,
            });
        }
    }

    let mut delta_journal = TransactionJournal {
        transaction_id: tx_id.clone(),
        kind: "delta".to_owned(),
        phase: "swapping".to_owned(),
        target_version: plan.source_version.clone(),
        install_root: install_root.display().to_string(),
        staging_dir: None,
        backup_dir: Some(backup_dir.display().to_string()),
        had_previous: true,
        is_legacy_migration: false,
        started_at_utc: format_utc_now(),
        completed_at_utc: None,
        delta_backups: delta_records,
    };
    atomic_write_json(&journal_path, &delta_journal)?;

    let apply_res = (|| -> Result<HealthCheckReport> {
        for entry in &plan.copy {
            let rel = normalize_relative_path(&entry.path)?;
            let payload_file = resolve_inside_root(&payload_root, &rel)?;
            let target_file = resolve_inside_root(install_root, &rel)?;
            let parent = target_file.parent().ok_or_else(|| {
                UpdaterError::UnsafePath(format!("missing parent for '{}'", target_file.display()))
            })?;
            fs::create_dir_all(parent)?;
            let staged_file = parent.join(format!(
                ".{}.{tx_id}.new",
                target_file
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default()
            ));
            fs::copy(&payload_file, &staged_file)?;
            if let Err(err) = verify_file_integrity(&staged_file, &entry.sha256, Some(entry.length)) {
                let _ = fs::remove_file(&staged_file);
                return Err(err);
            }
            replace_file_preserving_target(&staged_file, &target_file)?;
        }

        if apply_deletes {
            for entry in &plan.delete {
                let rel = normalize_relative_path(&entry.path)?;
                let target_file = resolve_inside_root(install_root, &rel)?;
                if target_file.exists() {
                    fs::remove_file(&target_file)?;
                }
            }
        }

        // Verify final on-disk targets.
        for entry in &plan.copy {
            let rel = normalize_relative_path(&entry.path)?;
            let target_file = resolve_inside_root(install_root, &rel)?;
            verify_file_integrity(&target_file, &entry.sha256, Some(entry.length))?;
        }
        if apply_deletes {
            for entry in &plan.delete {
                let rel = normalize_relative_path(&entry.path)?;
                let target_file = resolve_inside_root(install_root, &rel)?;
                if target_file.exists() {
                    return Err(UpdaterError::IntegrityMismatch {
                        path: rel,
                        detail: "delta deletion did not complete".to_owned(),
                    });
                }
            }
        }

        let report = health_check(install_root)?;
        if !report.ok {
            return Err(UpdaterError::HealthCheckFailed(format!(
                "{} critical check(s) failed after delta apply",
                report.failed_count
            )));
        }
        Ok(report)
    })();

    match apply_res {
        Ok(health) => {
            delta_journal.phase = "committed".to_owned();
            delta_journal.completed_at_utc = Some(format_utc_now());
            let _ = atomic_write_json(&journal_path, &delta_journal);
            if !keep_backup {
                let _ = remove_validated_child_dir(&tx_dir, &tx_parent, &tx_id);
            }
            Ok(DeltaApplyOutcome {
                transaction_id: tx_id,
                copied_files: plan.copy.len(),
                deleted_files: if apply_deletes { plan.delete.len() } else { 0 },
                pending_deletes: if apply_deletes { 0 } else { plan.delete.len() },
                source_manifest_bytes,
                health,
            })
        }
        Err(cause) => {
            delta_journal.phase = "rolling-back".to_owned();
            let _ = atomic_write_json(&journal_path, &delta_journal);
            let mut failures = Vec::new();
            for item in journal_entries.iter().rev() {
                let restore = if item.existed {
                    (|| -> Result<()> {
                        if let Some(parent) = item.target_path.parent() {
                            fs::create_dir_all(parent)?;
                        }
                        let tmp = item
                            .target_path
                            .with_extension(format!("{tx_id}.rollback"));
                        fs::copy(&item.backup_path, &tmp)?;
                        replace_file_preserving_target(&tmp, &item.target_path)?;
                        Ok(())
                    })()
                } else if item.target_path.exists() {
                    fs::remove_file(&item.target_path).map_err(UpdaterError::Io)
                } else {
                    Ok(())
                };
                if let Err(err) = restore {
                    failures.push(format!("{}: {err}", item.target_path.display()));
                }
            }

            if failures.is_empty() {
                delta_journal.phase = "rolled-back".to_owned();
                delta_journal.completed_at_utc = Some(format_utc_now());
                let _ = atomic_write_json(&journal_path, &delta_journal);
                if !keep_backup {
                    let _ = remove_validated_child_dir(&tx_dir, &tx_parent, &tx_id);
                }
                Err(UpdaterError::RolledBack(cause.to_string()))
            } else {
                let msg = format!(
                    "{} file(s) could not be restored at {}.\nCause: {cause}\nFailures:\n{}\n",
                    failures.len(),
                    format_utc_now(),
                    failures.join("\n")
                );
                let _ = atomic_write_bytes(&tx_dir.join(ROLLBACK_FAILED_MARKER), msg.as_bytes());
                Err(UpdaterError::RollbackFailed {
                    cause: cause.to_string(),
                    rollback: format!("{} restore failure(s)", failures.len()),
                    recovery_hint: tx_dir.display().to_string(),
                })
            }
        }
    }
}

/// Summary produced when recovering interrupted transactions.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecoveryReport {
    pub restored_transactions: Vec<String>,
    pub cleaned_staging_dirs: Vec<String>,
    pub preserved_failed_rollbacks: Vec<String>,
}

fn is_terminal_phase(phase: &str) -> bool {
    matches!(phase, "committed" | "rolled-back" | "recovered" | "aborted")
}

/// Scans `ota-state/transactions` and recovers interrupted full-swap, staging, and delta
/// transactions matching `install_root`. Strictly validates sibling paths, rejects symlinks,
/// and never deletes directories containing `ROLLBACK-FAILED.txt`.
pub fn recover_pending_transactions(
    state_root: &Path,
    install_root: &Path,
) -> Result<RecoveryReport> {
    let mut report = RecoveryReport::default();
    let tx_parent = state_root.join("transactions");
    if !tx_parent.is_dir() {
        return Ok(report);
    }

    let _lock = UpdateLock::acquire(state_root)?;
    let mut entries = fs::read_dir(&tx_parent)?
        .collect::<std::result::Result<Vec<_>, std::io::Error>>()?;
    entries.sort_by_key(|e| e.file_name());

    for entry in entries {
        let tx_dir = entry.path();
        if !tx_dir.is_dir() || is_symlink_entry(&tx_dir) {
            continue;
        }
        if tx_dir.join(ROLLBACK_FAILED_MARKER).is_file() {
            report
                .preserved_failed_rollbacks
                .push(tx_dir.display().to_string());
            continue;
        }

        let journal_path = tx_dir.join("journal.json");
        let Ok(bytes) = fs::read(&journal_path) else {
            continue;
        };
        let Ok(mut journal) = serde_json::from_slice::<TransactionJournal>(&bytes) else {
            continue;
        };

        // Never allow a journal belonging to another install root to modify this target.
        let journal_root_resolved = resolve_path_preserving_missing(Path::new(&journal.install_root));
        let install_root_resolved = resolve_path_preserving_missing(install_root);
        if !paths_equal(&journal_root_resolved, &install_root_resolved) {
            continue;
        }

        if journal.kind == "delta"
            && matches!(journal.phase.as_str(), "swapping" | "verifying" | "rolling-back")
        {
            let backup_dir = tx_dir.join("backup");
            if is_symlink_entry(install_root) || is_symlink_entry(&backup_dir) {
                continue;
            }
            let mut failures = Vec::new();
            for rec in journal.delta_backups.iter().rev() {
                let rel = match normalize_relative_path(&rec.relative_path) {
                    Ok(r) => r,
                    Err(err) => {
                        failures.push(format!("{}: {err}", rec.relative_path));
                        continue;
                    }
                };
                let target_file = match resolve_inside_root(install_root, &rel) {
                    Ok(p) => p,
                    Err(err) => {
                        failures.push(format!("{rel}: {err}"));
                        continue;
                    }
                };
                let restore = if rec.existed {
                    (|| -> Result<()> {
                        let backup_file = resolve_inside_root(&backup_dir, &rel)?;
                        if let Some(parent) = target_file.parent() {
                            fs::create_dir_all(parent)?;
                        }
                        let tmp = target_file.with_extension(format!(
                            "{}.recover",
                            journal.transaction_id
                        ));
                        fs::copy(&backup_file, &tmp)?;
                        replace_file_preserving_target(&tmp, &target_file)?;
                        Ok(())
                    })()
                } else if target_file.exists() {
                    fs::remove_file(&target_file).map_err(UpdaterError::Io)
                } else {
                    Ok(())
                };
                if let Err(err) = restore {
                    failures.push(format!("{rel}: {err}"));
                }
            }
            if failures.is_empty() {
                journal.phase = "recovered".to_owned();
                journal.completed_at_utc = Some(format_utc_now());
                atomic_write_json(&journal_path, &journal)?;
                report
                    .restored_transactions
                    .push(journal.transaction_id.clone());
            } else {
                let msg = format!(
                    "Interrupted delta recovery failed at {}.\nFailures:\n{}\n",
                    format_utc_now(),
                    failures.join("\n")
                );
                let _ = atomic_write_bytes(&tx_dir.join(ROLLBACK_FAILED_MARKER), msg.as_bytes());
                report
                    .preserved_failed_rollbacks
                    .push(tx_dir.display().to_string());
            }
            continue;
        }

        if journal.phase == "staging" {
            if let Some(staging) = journal.staging_dir.as_deref().map(PathBuf::from)
                && !is_symlink_entry(&staging)
                && staging.is_dir()
                && let (Some(parent), Some(leaf)) = (
                    install_root.parent(),
                    staging.file_name().map(|n| n.to_string_lossy().into_owned()),
                )
                && leaf.contains(".__staging__.")
                && remove_validated_child_dir(&staging, parent, &leaf).is_ok()
            {
                report
                    .cleaned_staging_dirs
                    .push(staging.display().to_string());
            }
            journal.phase = "aborted".to_owned();
            journal.completed_at_utc = Some(format_utc_now());
            atomic_write_json(&journal_path, &journal)?;
            continue;
        }

        if matches!(journal.phase.as_str(), "swapping" | "verifying" | "rolling-back") {
            let install_parent = install_root.parent();
            let backup_opt = journal.backup_dir.as_deref().map(PathBuf::from);
            let staging_opt = journal.staging_dir.as_deref().map(PathBuf::from);

            if journal.had_previous
                && let Some(backup) = backup_opt
                && let Some(parent) = install_parent
                && !is_symlink_entry(&backup)
                && !is_symlink_entry(install_root)
                && backup.is_dir()
                && let Some(backup_leaf) =
                    backup.file_name().map(|n| n.to_string_lossy().into_owned())
                && is_strictly_inside(parent, &backup)
                && backup_leaf.contains(".__backup__.")
            {
                if !install_root.exists() {
                    fs::rename(&backup, install_root)?;
                    journal.phase = "recovered".to_owned();
                    journal.completed_at_utc = Some(format_utc_now());
                    atomic_write_json(&journal_path, &journal)?;
                    report
                        .restored_transactions
                        .push(journal.transaction_id.clone());
                } else if matches!(journal.phase.as_str(), "verifying" | "rolling-back") {
                    let quarantine = parent.join(format!(
                        "{}.__interrupted__.{}",
                        install_root
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_else(|| "MyPowerTools".to_owned()),
                        journal.transaction_id
                    ));
                    if let Err(err) = fs::rename(install_root, &quarantine) {
                        let msg = format!(
                            "Failed to quarantine interrupted install during recovery at {}: {err}\n",
                            format_utc_now()
                        );
                        let _ =
                            atomic_write_bytes(&tx_dir.join(ROLLBACK_FAILED_MARKER), msg.as_bytes());
                        report
                            .preserved_failed_rollbacks
                            .push(tx_dir.display().to_string());
                        continue;
                    }
                    match fs::rename(&backup, install_root) {
                        Ok(()) => {
                            if let Some(q_leaf) = quarantine
                                .file_name()
                                .map(|n| n.to_string_lossy().into_owned())
                            {
                                let _ = remove_validated_child_dir(&quarantine, parent, &q_leaf);
                            }
                            journal.phase = "recovered".to_owned();
                            journal.completed_at_utc = Some(format_utc_now());
                            atomic_write_json(&journal_path, &journal)?;
                            report
                                .restored_transactions
                                .push(journal.transaction_id.clone());
                        }
                        Err(err) => {
                            let _ = fs::rename(&quarantine, install_root);
                            let msg = format!(
                                "Failed to restore backup '{}' during recovery at {}: {err}\n",
                                backup.display(),
                                format_utc_now()
                            );
                            let _ = atomic_write_bytes(
                                &tx_dir.join(ROLLBACK_FAILED_MARKER),
                                msg.as_bytes(),
                            );
                            report
                                .preserved_failed_rollbacks
                                .push(tx_dir.display().to_string());
                            continue;
                        }
                    }
                }
            } else if !journal.had_previous
                && journal.phase == "rolling-back"
                && let Some(parent) = install_parent
                && !is_symlink_entry(install_root)
                && install_root.is_dir()
            {
                let quarantine = parent.join(format!(
                    "{}.__aborted__.{}",
                    install_root
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "MyPowerTools".to_owned()),
                    journal.transaction_id
                ));
                if fs::rename(install_root, &quarantine).is_ok()
                    && let Some(q_leaf) = quarantine
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                {
                    let _ = remove_validated_child_dir(&quarantine, parent, &q_leaf);
                    journal.phase = "recovered".to_owned();
                    journal.completed_at_utc = Some(format_utc_now());
                    atomic_write_json(&journal_path, &journal)?;
                    report
                        .restored_transactions
                        .push(journal.transaction_id.clone());
                }
            }

            if let Some(staging) = staging_opt
                && !is_symlink_entry(&staging)
                && staging.is_dir()
                && let (Some(parent), Some(leaf)) = (
                    install_parent,
                    staging.file_name().map(|n| n.to_string_lossy().into_owned()),
                )
                && leaf.contains(".__staging__.")
                && remove_validated_child_dir(&staging, parent, &leaf).is_ok()
            {
                report
                    .cleaned_staging_dirs
                    .push(staging.display().to_string());
            }
        }
    }

    Ok(report)
}

/// Prunes old transaction directories and cached downloads not matching `keep_versions`.
/// Never removes any transaction containing `ROLLBACK-FAILED.txt` or still in a non-terminal phase.
pub fn clear_stale_ota_state(
    state_root: &Path,
    keep_versions: &[&str],
    now_unix_secs: u64,
    max_age_secs: u64,
) -> Result<usize> {
    let mut removed = 0usize;
    let tx_parent = state_root.join("transactions");
    if tx_parent.is_dir() {
        for entry in fs::read_dir(&tx_parent)? {
            let Ok(entry) = entry else { continue };
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            if path.join(ROLLBACK_FAILED_MARKER).is_file() {
                continue;
            }
            let journal_path = path.join("journal.json");
            if let Ok(bytes) = fs::read(&journal_path)
                && let Ok(journal) = serde_json::from_slice::<TransactionJournal>(&bytes)
                && !is_terminal_phase(&journal.phase)
            {
                continue;
            }
            let modified_secs = entry
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(now_unix_secs);
            if now_unix_secs.saturating_sub(modified_secs) >= max_age_secs {
                let leaf = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                if remove_validated_child_dir(&path, &tx_parent, &leaf).is_ok() {
                    removed += 1;
                }
            }
        }
    }

    let downloads_dir = state_root.join("downloads");
    if downloads_dir.is_dir() {
        for entry in fs::read_dir(&downloads_dir)? {
            let Ok(entry) = entry else { continue };
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            let versions = extract_version_tokens(&name);
            if versions.is_empty() {
                continue;
            }
            if versions.iter().any(|v| keep_versions.contains(&v.as_str())) {
                continue;
            }
            let res = if path.is_dir() {
                fs::remove_dir_all(&path)
            } else {
                fs::remove_file(&path)
            };
            if res.is_ok() {
                removed += 1;
            }
        }
    }

    Ok(removed)
}

fn extract_version_tokens(name: &str) -> Vec<String> {
    let mut found = Vec::new();
    let bytes = name.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let start = i;
            let mut dots = 0;
            let mut valid = true;
            let mut seg_len = 0;
            while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
                if bytes[i] == b'.' {
                    if seg_len == 0 {
                        valid = false;
                        break;
                    }
                    dots += 1;
                    seg_len = 0;
                } else {
                    seg_len += 1;
                }
                i += 1;
            }
            if valid && dots == 2 && seg_len > 0 {
                found.push(name[start..i].to_owned());
            }
        } else {
            i += 1;
        }
    }
    found
}
