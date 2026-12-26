use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::archive::{ExtractionLimits, extract_zip_safely};
use crate::error::{Result, UpdaterError};
use crate::feed::{DELTA_PLAN_KIND, DeltaPlan, HealthCheckReport};
use crate::hash::{constant_time_eq_ascii_ignore_case, sha256_file, verify_file_integrity};
use crate::layout::{
    WINDOWS_LEGACY_DOTNET_MARKERS, WINDOWS_RUST_EXECUTABLES, resolve_version_pinned_subdir,
};
use crate::path_guard::{
    is_strictly_inside, is_symlink_entry, normalize_relative_path, paths_equal,
    resolve_inside_root, resolve_path_preserving_missing, validate_install_layout_paths,
};
use crate::time::{format_backup_stamp, format_utc_now, unix_now_secs};

pub const ROLLBACK_FAILED_MARKER: &str = "ROLLBACK-FAILED.txt";
pub const UPDATE_LOCK_FILE: &str = "ota-update.lock";
pub const DEV_OVERLAY_MARKER: &str = "dev-update.manifest.json";

const WINDOWS_PRESERVED_RUNTIMES_DIR: &str = "Runtimes";
const WINDOWS_PRESERVED_RUNTIME_NAMES: &[&str] = &["Python312", "Doubao", "SmartBird"];
const WINDOWS_PRESERVED_TOOLS_DIR: &str = "Tools";
const WINDOWS_PRESERVED_TOOL_NAMES: &[&str] = &["AndroidPlatformTools"];
const WINDOWS_PRESERVED_ASSET_DIRS: &[(&str, &[&str])] = &[
    (
        WINDOWS_PRESERVED_RUNTIMES_DIR,
        WINDOWS_PRESERVED_RUNTIME_NAMES,
    ),
    (WINDOWS_PRESERVED_TOOLS_DIR, WINDOWS_PRESERVED_TOOL_NAMES),
];
const WINDOWS_PRIOR_RUST_OPTIONAL_EXES: &[&str] = &["mpt-maintenance.exe", "mpt-capture.exe"];
const WINDOWS_TRANSFER_MCP_DIR: &str = "TransferMcp";
const WINDOWS_TRANSFER_MCP_TOKEN_FILE: &str = "http.token";

struct CompatAliasSpec {
    parent_segments: &'static [&'static str],
    file_name: &'static str,
    source_exe: &'static str,
}

const WINDOWS_COMPAT_ALIASES: &[CompatAliasSpec] = &[
    CompatAliasSpec {
        parent_segments: &["Cli"],
        file_name: "MyPowerTools.Cli.exe",
        source_exe: "mpt.exe",
    },
    CompatAliasSpec {
        parent_segments: &["TransferMcpCLI"],
        file_name: "MyPowerTools.Cli.exe",
        source_exe: "mpt.exe",
    },
    CompatAliasSpec {
        parent_segments: &["TransferMcp", "Server"],
        file_name: "MyPowerTools.TransferMcp.exe",
        source_exe: "mpt-transfer-mcp.exe",
    },
];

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
        UpdaterError::UnsafePath(format!(
            "path has no parent directory: '{}'",
            path.display()
        ))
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
    let mut entries =
        fs::read_dir(source)?.collect::<std::result::Result<Vec<_>, std::io::Error>>()?;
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

fn is_reparse_or_symlink_meta(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        meta.file_type().is_symlink()
            || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}

fn is_regular_file_no_follow(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|meta| !is_reparse_or_symlink_meta(&meta) && meta.file_type().is_file())
        .unwrap_or(false)
}

fn is_windows_native_layout(root: &Path) -> bool {
    WINDOWS_RUST_EXECUTABLES
        .iter()
        .any(|name| is_regular_file_no_follow(&root.join(name)))
}

/// Looks up a single direct child matching `expected_name` case-insensitively.
/// Rejects case-insensitive collisions as well as symlinks and Windows reparse points.
fn find_child_entry(
    parent: &Path,
    expected_name: &str,
    reject_wrong_case: bool,
) -> Result<Option<(PathBuf, fs::Metadata)>> {
    let parent_meta = match fs::symlink_metadata(parent) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(UpdaterError::Io(err)),
    };
    if is_reparse_or_symlink_meta(&parent_meta) || !parent_meta.file_type().is_dir() {
        return Err(UpdaterError::UnsafePath(format!(
            "expected regular directory at '{}'",
            parent.display()
        )));
    }

    let mut matches = Vec::new();
    for entry in fs::read_dir(parent)? {
        let entry = entry?;
        let name = entry.file_name();
        let name_lossy = name.to_string_lossy();
        if name_lossy.eq_ignore_ascii_case(expected_name) {
            matches.push((name_lossy.into_owned(), entry.path()));
        }
    }

    if matches.len() > 1 {
        return Err(UpdaterError::UnsafePath(format!(
            "case-insensitive path collision for '{expected_name}' under '{}'",
            parent.display()
        )));
    }
    let Some((actual_name, path)) = matches.pop() else {
        return Ok(None);
    };
    let entry_meta = fs::symlink_metadata(&path)?;
    if is_reparse_or_symlink_meta(&entry_meta) {
        return Err(UpdaterError::UnsafePath(format!(
            "symbolic link or reparse point rejected at '{}'",
            path.display()
        )));
    }
    if !cfg!(windows) && actual_name != expected_name {
        if reject_wrong_case {
            return Err(UpdaterError::UnsafePath(format!(
                "case-variant path '{actual_name}' conflicts with canonical '{expected_name}' under '{}'",
                parent.display()
            )));
        }
        return Ok(None);
    }
    Ok(Some((path, entry_meta)))
}

fn find_optional_dir(
    parent: &Path,
    expected_name: &str,
    reject_wrong_case: bool,
) -> Result<Option<PathBuf>> {
    let Some((path, meta)) = find_child_entry(parent, expected_name, reject_wrong_case)? else {
        return Ok(None);
    };
    if !meta.file_type().is_dir() {
        return Err(UpdaterError::UnsafePath(format!(
            "expected regular directory at '{}'",
            path.display()
        )));
    }
    Ok(Some(path))
}

fn find_optional_file(
    parent: &Path,
    expected_name: &str,
    reject_wrong_case: bool,
) -> Result<Option<PathBuf>> {
    let Some((path, meta)) = find_child_entry(parent, expected_name, reject_wrong_case)? else {
        return Ok(None);
    };
    if !meta.file_type().is_file() {
        return Err(UpdaterError::UnsafePath(format!(
            "expected regular file at '{}'",
            path.display()
        )));
    }
    Ok(Some(path))
}

fn find_optional_nested_file(
    root: &Path,
    parent_segments: &[&str],
    file_name: &str,
    reject_wrong_case: bool,
) -> Result<Option<PathBuf>> {
    let mut current = root.to_path_buf();
    for seg in parent_segments {
        let Some(next) = find_optional_dir(&current, seg, reject_wrong_case)? else {
            return Ok(None);
        };
        current = next;
    }
    find_optional_file(&current, file_name, reject_wrong_case)
}

fn ensure_regular_dir(
    parent: &Path,
    name: &str,
    #[cfg_attr(not(unix), allow(unused_variables))] source_dir_for_perms: Option<&Path>,
) -> Result<PathBuf> {
    if let Some((existing, meta)) = find_child_entry(parent, name, true)? {
        if !meta.file_type().is_dir() {
            return Err(UpdaterError::UnsafePath(format!(
                "expected regular directory at '{}'",
                existing.display()
            )));
        }
        return Ok(existing);
    }
    let target = parent.join(name);
    fs::create_dir(&target)?;
    #[cfg(unix)]
    if let Some(src_dir) = source_dir_for_perms
        && let Ok(src_meta) = fs::symlink_metadata(src_dir)
    {
        let _ = fs::set_permissions(&target, src_meta.permissions());
    }
    Ok(target)
}

/// Strictly copies a trusted directory tree containing only regular files and real directories.
/// Rejects symlinks, Windows reparse points, special files, and case-insensitive collisions.
fn copy_trusted_regular_dir(source: &Path, destination: &Path) -> Result<()> {
    let src_meta = fs::symlink_metadata(source)?;
    if is_reparse_or_symlink_meta(&src_meta) || !src_meta.file_type().is_dir() {
        return Err(UpdaterError::UnsafePath(format!(
            "refusing to preserve non-directory or link '{}'",
            source.display()
        )));
    }

    fs::create_dir(destination)?;
    #[cfg(unix)]
    {
        let _ = fs::set_permissions(destination, src_meta.permissions());
    }

    let mut entries =
        fs::read_dir(source)?.collect::<std::result::Result<Vec<_>, std::io::Error>>()?;
    entries.sort_by_key(|e| e.file_name());

    let mut seen_names = BTreeSet::new();
    for entry in entries {
        let name = entry.file_name();
        let fold = name.to_string_lossy().to_ascii_lowercase();
        if !seen_names.insert(fold) {
            return Err(UpdaterError::UnsafePath(format!(
                "case-insensitive path collision inside '{}': '{}'",
                source.display(),
                name.to_string_lossy()
            )));
        }
        let src_path = entry.path();
        let meta = fs::symlink_metadata(&src_path)?;
        if is_reparse_or_symlink_meta(&meta) {
            return Err(UpdaterError::UnsafePath(format!(
                "refusing to preserve symbolic link or reparse point '{}'",
                src_path.display()
            )));
        }
        let dst_path = destination.join(&name);
        let ft = meta.file_type();
        if ft.is_dir() {
            copy_trusted_regular_dir(&src_path, &dst_path)?;
        } else if ft.is_file() {
            fs::copy(&src_path, &dst_path)?;
            #[cfg(unix)]
            {
                let _ = fs::set_permissions(&dst_path, meta.permissions());
            }
        } else {
            return Err(UpdaterError::UnsafePath(format!(
                "refusing to preserve special filesystem entry '{}'",
                src_path.display()
            )));
        }
    }
    Ok(())
}

fn copy_file_if_different(source: &Path, destination: &Path) -> Result<()> {
    let src_meta = fs::symlink_metadata(source)?;
    if is_reparse_or_symlink_meta(&src_meta) || !src_meta.file_type().is_file() {
        return Err(UpdaterError::UnsafePath(format!(
            "expected regular source executable '{}'",
            source.display()
        )));
    }

    match fs::symlink_metadata(destination) {
        Ok(dst_meta) => {
            if is_reparse_or_symlink_meta(&dst_meta) || !dst_meta.file_type().is_file() {
                return Err(UpdaterError::UnsafePath(format!(
                    "refusing to overwrite non-regular compatibility alias '{}'",
                    destination.display()
                )));
            }
            if dst_meta.len() == src_meta.len() {
                let (_, src_sha) = sha256_file(source)?;
                let (_, dst_sha) = sha256_file(destination)?;
                if constant_time_eq_ascii_ignore_case(&src_sha, &dst_sha) {
                    return Ok(());
                }
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(UpdaterError::Io(err)),
    }

    let parent = destination.parent().ok_or_else(|| {
        UpdaterError::UnsafePath(format!(
            "compatibility alias has no parent directory: '{}'",
            destination.display()
        ))
    })?;
    let tmp_path = parent.join(format!(".alias.{}.tmp", next_transaction_id("a")));
    let copy_res = (|| -> Result<()> {
        let mut src_file = File::open(source)?;
        let mut dst_file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        std::io::copy(&mut src_file, &mut dst_file)?;
        dst_file.sync_all()?;
        drop(dst_file);
        #[cfg(unix)]
        {
            let _ = fs::set_permissions(&tmp_path, src_meta.permissions());
        }
        Ok(())
    })();
    if let Err(err) = copy_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    if let Err(err) = replace_file_preserving_target(&tmp_path, destination) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

/// Validates identified Windows shared-asset and compatibility-alias paths in a staged
/// payload, rejecting any package-provided `TransferMcp/http.token`, links/reparse points,
/// wrong types, or case collisions.
fn validate_staged_windows_paths(root: &Path) -> Result<()> {
    for &(parent_name, child_names) in WINDOWS_PRESERVED_ASSET_DIRS {
        if let Some(parent_dir) = find_optional_dir(root, parent_name, true)? {
            for child_name in child_names {
                let _ = find_optional_dir(&parent_dir, child_name, true)?;
            }
        }
    }

    if let Some(transfer_mcp_dir) = find_optional_dir(root, WINDOWS_TRANSFER_MCP_DIR, true)?
        && let Some((pkg_token, _)) =
            find_child_entry(&transfer_mcp_dir, WINDOWS_TRANSFER_MCP_TOKEN_FILE, true)?
    {
        return Err(UpdaterError::UnsafePath(format!(
            "refusing package-provided '{}'",
            pkg_token.display()
        )));
    }

    for alias in WINDOWS_COMPAT_ALIASES {
        let _ = find_optional_file(root, alias.source_exe, true)?;
        let _ = find_optional_nested_file(root, alias.parent_segments, alias.file_name, true)?;
    }

    Ok(())
}

/// Preserves trusted Windows shared assets (`Runtimes/{Python312,Doubao,SmartBird}` and
/// `Tools/AndroidPlatformTools` when omitted by the staged payload), links the existing
/// `TransferMcp/http.token` into staging via same-volume hardlink without copying or
/// modifying it, and refreshes legacy CLI/MCP compatibility aliases from the NEW native
/// executables when previously present.
fn preserve_windows_shared_assets_and_aliases(
    install_root: &Path,
    staging_dir: &Path,
) -> Result<()> {
    for &(parent_name, child_names) in WINDOWS_PRESERVED_ASSET_DIRS {
        let Some(old_parent) = find_optional_dir(install_root, parent_name, false)? else {
            continue;
        };
        let mut staged_parent = find_optional_dir(staging_dir, parent_name, true)?;
        for child_name in child_names {
            let staged_has_child = match &staged_parent {
                Some(dir) => find_optional_dir(dir, child_name, true)?.is_some(),
                None => false,
            };
            if staged_has_child {
                continue;
            }
            let Some(old_child) = find_optional_dir(&old_parent, child_name, false)? else {
                continue;
            };
            let dst_parent = match staged_parent.take() {
                Some(dir) => dir,
                None => ensure_regular_dir(staging_dir, parent_name, Some(&old_parent))?,
            };
            let dst_child = dst_parent.join(child_name);
            copy_trusted_regular_dir(&old_child, &dst_child)?;
            staged_parent = Some(dst_parent);
        }
    }

    if let Some(old_transfer_mcp) =
        find_optional_dir(install_root, WINDOWS_TRANSFER_MCP_DIR, false)?
        && let Some(old_token) =
            find_optional_file(&old_transfer_mcp, WINDOWS_TRANSFER_MCP_TOKEN_FILE, false)?
    {
        let dst_transfer_mcp = ensure_regular_dir(
            staging_dir,
            WINDOWS_TRANSFER_MCP_DIR,
            Some(&old_transfer_mcp),
        )?;
        if find_child_entry(&dst_transfer_mcp, WINDOWS_TRANSFER_MCP_TOKEN_FILE, true)?.is_some() {
            return Err(UpdaterError::UnsafePath(format!(
                "refusing to overwrite unexpected staged '{}'",
                dst_transfer_mcp
                    .join(WINDOWS_TRANSFER_MCP_TOKEN_FILE)
                    .display()
            )));
        }
        let dst_token = dst_transfer_mcp.join(WINDOWS_TRANSFER_MCP_TOKEN_FILE);
        fs::hard_link(&old_token, &dst_token)?;
    }

    for alias in WINDOWS_COMPAT_ALIASES {
        if find_optional_nested_file(install_root, alias.parent_segments, alias.file_name, false)?
            .is_none()
        {
            continue;
        }
        let Some(new_source_exe) = find_optional_file(staging_dir, alias.source_exe, true)? else {
            continue;
        };
        let mut dst_parent = staging_dir.to_path_buf();
        for seg in alias.parent_segments {
            dst_parent = ensure_regular_dir(&dst_parent, seg, None)?;
        }
        let dst_alias = match find_child_entry(&dst_parent, alias.file_name, true)? {
            Some((existing, meta)) => {
                if !meta.file_type().is_file() {
                    return Err(UpdaterError::UnsafePath(format!(
                        "expected regular file at compatibility alias '{}'",
                        existing.display()
                    )));
                }
                existing
            }
            None => dst_parent.join(alias.file_name),
        };
        copy_file_if_different(&new_source_exe, &dst_alias)?;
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

fn is_prior_optional_windows_exe(name: &str) -> bool {
    WINDOWS_PRIOR_RUST_OPTIONAL_EXES
        .iter()
        .any(|opt| opt.eq_ignore_ascii_case(name))
}

fn files_match_regular_non_empty(left: &Path, right: &Path) -> bool {
    let (Ok(left_meta), Ok(right_meta)) = (fs::symlink_metadata(left), fs::symlink_metadata(right))
    else {
        return false;
    };
    if is_reparse_or_symlink_meta(&left_meta)
        || is_reparse_or_symlink_meta(&right_meta)
        || !left_meta.file_type().is_file()
        || !right_meta.file_type().is_file()
    {
        return false;
    }
    let len = left_meta.len();
    if len == 0 || right_meta.len() != len {
        return false;
    }
    let (Ok((left_read, left_sha)), Ok((right_read, right_sha))) =
        (sha256_file(left), sha256_file(right))
    else {
        return false;
    };
    left_read == len
        && right_read == len
        && constant_time_eq_ascii_ignore_case(&left_sha, &right_sha)
}

fn is_native_legacy_marker_alias(install_root: &Path, marker: &str) -> bool {
    let Some(alias) = WINDOWS_COMPAT_ALIASES.iter().find(|spec| {
        let mut rel = spec.parent_segments.join("/");
        rel.push('/');
        rel.push_str(spec.file_name);
        rel.eq_ignore_ascii_case(marker)
    }) else {
        return false;
    };
    let Ok(Some(source_exe)) = find_optional_file(install_root, alias.source_exe, false) else {
        return false;
    };
    let Ok(Some(alias_exe)) =
        find_optional_nested_file(install_root, alias.parent_segments, alias.file_name, false)
    else {
        return false;
    };
    files_match_regular_non_empty(&source_exe, &alias_exe)
}

fn is_prior_native_windows_layout_with_aliases(
    install_root: &Path,
    expected_rust_executables: &[&str],
    missing_rust_exes: &[String],
    legacy_markers: &[String],
) -> bool {
    if legacy_markers.is_empty() || missing_rust_exes.is_empty() {
        return false;
    }
    if !expected_rust_executables
        .iter()
        .any(|name| name.eq_ignore_ascii_case("mpt.exe"))
    {
        return false;
    }
    if !missing_rust_exes
        .iter()
        .all(|name| is_prior_optional_windows_exe(name))
    {
        return false;
    }
    let has_other_native_exe = expected_rust_executables
        .iter()
        .filter(|name| !is_prior_optional_windows_exe(name))
        .any(|name| {
            !name.eq_ignore_ascii_case("mpt.exe")
                && is_regular_file_no_follow(&install_root.join(name))
        });
    if !has_other_native_exe {
        return false;
    }
    let all_prior_exes_present = expected_rust_executables
        .iter()
        .filter(|name| !is_prior_optional_windows_exe(name))
        .all(|name| is_regular_file_no_follow(&install_root.join(name)));
    if !all_prior_exes_present {
        return false;
    }
    legacy_markers
        .iter()
        .all(|marker| is_native_legacy_marker_alias(install_root, marker))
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

    // Check legacy .NET layout first when Rust binaries are absent or incomplete,
    // except for prior Rust-only layouts lacking only `mpt-maintenance.exe` /
    // `mpt-capture.exe` whose sole legacy marker matches a native compatibility alias.
    if !legacy_markers.is_empty()
        && !missing_rust_exes.is_empty()
        && !is_prior_native_windows_layout_with_aliases(
            install_root,
            expected_rust_executables,
            &missing_rust_exes,
            &legacy_markers,
        )
    {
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
    let stage_res = (|| -> Result<()> {
        if is_symlink_entry(staged_source) {
            return Err(UpdaterError::UnsafePath(format!(
                "refusing to stage from symbolic link or reparse point '{}'",
                staged_source.display()
            )));
        }
        if is_windows_native_layout(staged_source) {
            validate_staged_windows_paths(staged_source)?;
        }
        copy_dir_recursive(staged_source, &staging_dir)?;
        // Remove stale dev overlay marker from the staged payload.
        let stale_marker = staging_dir.join(DEV_OVERLAY_MARKER);
        if stale_marker.is_file() {
            let _ = fs::remove_file(&stale_marker);
        }
        if is_windows_native_layout(&staging_dir) {
            validate_staged_windows_paths(&staging_dir)?;
            if had_previous {
                preserve_windows_shared_assets_and_aliases(install_root, &staging_dir)?;
            }
        }
        Ok(())
    })();
    if let Err(err) = stage_res {
        let _ = fs::remove_dir_all(&staging_dir);
        let _ = fs::remove_dir_all(&tx_dir);
        return Err(err);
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
                    let _ = atomic_write_bytes(
                        &tx_dir.join(ROLLBACK_FAILED_MARKER),
                        marker_body.as_bytes(),
                    );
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

    if let Err(err) = extract_zip_safely(delta_zip_path, &extract_dir, ExtractionLimits::default())
    {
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
    if !constant_time_eq_ascii_ignore_case(
        &actual_target_manifest_sha,
        &plan.target_manifest_sha256,
    ) {
        let _ = fs::remove_dir_all(&tx_dir);
        return Err(UpdaterError::IntegrityMismatch {
            path: target_manifest_path.display().to_string(),
            detail: "target manifest hash does not match delta plan".to_owned(),
        });
    }
    if !constant_time_eq_ascii_ignore_case(
        &actual_source_manifest_sha,
        &plan.source_manifest_sha256,
    ) {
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
            verify_file_integrity(
                &target_file,
                &entry.target_sha256,
                Some(entry.target_length),
            )?;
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
            if let Err(err) = verify_file_integrity(&staged_file, &entry.sha256, Some(entry.length))
            {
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
                        let tmp = item.target_path.with_extension(format!("{tx_id}.rollback"));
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
    let mut entries =
        fs::read_dir(&tx_parent)?.collect::<std::result::Result<Vec<_>, std::io::Error>>()?;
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
        let journal_root_resolved =
            resolve_path_preserving_missing(Path::new(&journal.install_root));
        let install_root_resolved = resolve_path_preserving_missing(install_root);
        if !paths_equal(&journal_root_resolved, &install_root_resolved) {
            continue;
        }

        if journal.kind == "delta"
            && matches!(
                journal.phase.as_str(),
                "swapping" | "verifying" | "rolling-back"
            )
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
                        let tmp = target_file
                            .with_extension(format!("{}.recover", journal.transaction_id));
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
                    staging
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned()),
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

        if matches!(
            journal.phase.as_str(),
            "swapping" | "verifying" | "rolling-back"
        ) {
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
                } else if matches!(
                    journal.phase.as_str(),
                    "swapping" | "verifying" | "rolling-back"
                ) {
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
                        let _ = atomic_write_bytes(
                            &tx_dir.join(ROLLBACK_FAILED_MARKER),
                            msg.as_bytes(),
                        );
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
                    staging
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned()),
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

#[cfg(test)]
mod tests {
    use super::*;

    fn ok_health(version: &str) -> HealthCheckReport {
        HealthCheckReport {
            checked_at_utc: String::new(),
            expected_version: version.to_owned(),
            ok: true,
            failed_count: 0,
            checks: Vec::new(),
        }
    }

    fn failing_health(version: &str) -> HealthCheckReport {
        HealthCheckReport {
            checked_at_utc: String::new(),
            expected_version: version.to_owned(),
            ok: false,
            failed_count: 1,
            checks: Vec::new(),
        }
    }

    fn write_file(path: &Path, bytes: &[u8]) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create parent");
        }
        fs::write(path, bytes).expect("write file");
    }

    fn write_native_windows_bundle(dir: &Path, tag: &str) {
        fs::create_dir_all(dir).expect("create bundle dir");
        for exe in WINDOWS_RUST_EXECUTABLES {
            write_file(&dir.join(exe), format!("{exe}:{tag}").as_bytes());
        }
    }

    fn write_journal(state_root: &Path, journal: &TransactionJournal) {
        let journal_path = state_root
            .join("transactions")
            .join(&journal.transaction_id)
            .join("journal.json");
        atomic_write_json(&journal_path, journal).expect("write journal");
    }

    #[test]
    fn native_full_update_preserves_shared_assets_and_mcp_identity() {
        let root = tempfile::tempdir().expect("tempdir");
        let install_root = root.path().join("MyPowerTools");
        let data_root = root.path().join("Data");
        let state_root = data_root.join("ota-state");
        let stage_v2 = root.path().join("stage-v2");

        // Seed an existing Windows native v1 install with shared runtimes, unlisted entries,
        // TransferMcp/http.token, and all three legacy compatibility aliases.
        write_native_windows_bundle(&install_root, "v1");
        write_file(
            &install_root.join("Runtimes/Python312/python.exe"),
            b"old-python",
        );
        write_file(
            &install_root.join("Runtimes/Doubao/agent.bin"),
            b"user-doubao",
        );
        write_file(
            &install_root.join("Runtimes/SmartBird/model.bin"),
            b"user-smartbird",
        );
        write_file(
            &install_root.join("Runtimes/Unlisted/extra.bin"),
            b"drop-unlisted",
        );
        let token_bytes = b"user-mcp-token-0123456789abcdef0123456789";
        let token_path = install_root.join("TransferMcp/http.token");
        write_file(&token_path, token_bytes);
        write_file(&install_root.join("TransferMcp/extra.txt"), b"drop-extra");
        write_file(&install_root.join("Cli/MyPowerTools.Cli.exe"), b"old-cli");
        write_file(
            &install_root.join("TransferMcpCLI/MyPowerTools.Cli.exe"),
            b"old-mcp-cli",
        );
        write_file(
            &install_root.join("TransferMcp/Server/MyPowerTools.TransferMcp.exe"),
            b"old-mcp-server",
        );

        #[cfg(unix)]
        let orig_token_ino = {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            let transfer_dir = install_root.join("TransferMcp");
            fs::set_permissions(&transfer_dir, fs::Permissions::from_mode(0o700))
                .expect("chmod transfer dir");
            fs::set_permissions(&token_path, fs::Permissions::from_mode(0o600))
                .expect("chmod token");
            fs::symlink_metadata(&token_path).expect("token meta").ino()
        };

        // Stage v2 providing only Python312 (must override old Python312) and omitting
        // Doubao, SmartBird, TransferMcp/http.token, and legacy aliases.
        write_native_windows_bundle(&stage_v2, "v2");
        write_file(
            &stage_v2.join("Runtimes/Python312/python.exe"),
            b"new-python",
        );

        apply_full_install(
            &stage_v2,
            &install_root,
            &data_root,
            &state_root,
            "2.0.0",
            false,
            false,
            |_| Ok(ok_health("2.0.0")),
        )
        .expect("v2 full swap succeeds");

        // Staged runtime wins; omitted allowlisted runtimes are preserved; unlisted entries drop.
        assert_eq!(
            fs::read(install_root.join("Runtimes/Python312/python.exe")).expect("read python"),
            b"new-python"
        );
        assert_eq!(
            fs::read(install_root.join("Runtimes/Doubao/agent.bin")).expect("read doubao"),
            b"user-doubao"
        );
        assert_eq!(
            fs::read(install_root.join("Runtimes/SmartBird/model.bin")).expect("read smartbird"),
            b"user-smartbird"
        );
        assert!(!install_root.join("Runtimes/Unlisted").exists());

        // Exact TransferMcp/http.token preserved without copying or altering identity/permissions.
        assert_eq!(fs::read(&token_path).expect("read token"), token_bytes);
        assert!(!install_root.join("TransferMcp/extra.txt").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            let meta = fs::symlink_metadata(&token_path).expect("token meta after swap");
            assert_eq!(meta.ino(), orig_token_ino);
            assert_eq!(meta.nlink(), 1);
            assert_eq!(meta.permissions().mode() & 0o777, 0o600);
            let dir_meta =
                fs::symlink_metadata(install_root.join("TransferMcp")).expect("transfer dir meta");
            assert_eq!(dir_meta.permissions().mode() & 0o777, 0o700);
        }

        // Legacy aliases refreshed from NEW v2 native executables, never copied from v1.
        let new_mpt = fs::read(install_root.join("mpt.exe")).expect("read v2 mpt");
        let new_mcp = fs::read(install_root.join("mpt-transfer-mcp.exe")).expect("read v2 mcp");
        assert_eq!(new_mpt, b"mpt.exe:v2");
        assert_eq!(new_mcp, b"mpt-transfer-mcp.exe:v2");
        assert_eq!(
            fs::read(install_root.join("Cli/MyPowerTools.Cli.exe")).expect("read cli alias"),
            new_mpt
        );
        assert_eq!(
            fs::read(install_root.join("TransferMcpCLI/MyPowerTools.Cli.exe"))
                .expect("read mcp cli alias"),
            new_mpt
        );
        assert_eq!(
            fs::read(install_root.join("TransferMcp/Server/MyPowerTools.TransferMcp.exe"))
                .expect("read mcp server alias"),
            new_mcp
        );

        // Package-provided TransferMcp/http.token must be rejected for both upgrades and fresh installs.
        let stage_bad_token = root.path().join("stage-bad-token");
        write_native_windows_bundle(&stage_bad_token, "v3-bad");
        write_file(
            &stage_bad_token.join("TransferMcp/http.token"),
            b"attacker-supplied-token-0123456789abcdef",
        );
        let bad_upgrade = apply_full_install(
            &stage_bad_token,
            &install_root,
            &data_root,
            &state_root,
            "3.0.0",
            false,
            false,
            |_| Ok(ok_health("3.0.0")),
        );
        assert!(matches!(bad_upgrade, Err(UpdaterError::UnsafePath(_))));
        assert_eq!(fs::read(&token_path).expect("token unchanged"), token_bytes);

        let fresh_install = root.path().join("FreshMyPowerTools");
        let bad_fresh = apply_full_install(
            &stage_bad_token,
            &fresh_install,
            &data_root,
            &state_root,
            "3.0.0",
            false,
            false,
            |_| Ok(ok_health("3.0.0")),
        );
        assert!(matches!(bad_fresh, Err(UpdaterError::UnsafePath(_))));
        assert!(!fresh_install.exists());

        // Rollback on health check failure preserves v2 assets, token identity, and aliases.
        let stage_v3 = root.path().join("stage-v3");
        write_native_windows_bundle(&stage_v3, "v3");
        let rollback_err = apply_full_install(
            &stage_v3,
            &install_root,
            &data_root,
            &state_root,
            "3.0.0",
            false,
            false,
            |_| Ok(failing_health("3.0.0")),
        );
        assert!(matches!(rollback_err, Err(UpdaterError::RolledBack(_))));
        assert_eq!(
            fs::read(install_root.join("mpt.exe")).expect("mpt rolled back"),
            b"mpt.exe:v2"
        );
        assert_eq!(
            fs::read(install_root.join("Runtimes/Doubao/agent.bin")).expect("doubao rolled back"),
            b"user-doubao"
        );
        assert_eq!(
            fs::read(&token_path).expect("token rolled back"),
            token_bytes
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            let meta = fs::symlink_metadata(&token_path).expect("token meta after rollback");
            assert_eq!(meta.ino(), orig_token_ino);
            assert_eq!(meta.nlink(), 1);
            assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        }
        assert_eq!(
            fs::read(install_root.join("Cli/MyPowerTools.Cli.exe")).expect("cli alias rolled back"),
            b"mpt.exe:v2"
        );

        // Interrupted staging recovery removes staging hardlink and preserves install_root token.
        let stage_tx_id = "full-test-staging-recover";
        let staging_dir = root
            .path()
            .join(format!("MyPowerTools.__staging__.{stage_tx_id}"));
        write_native_windows_bundle(&staging_dir, "v3-stage");
        fs::create_dir_all(staging_dir.join("TransferMcp")).expect("staging transfer dir");
        fs::hard_link(&token_path, staging_dir.join("TransferMcp/http.token"))
            .expect("hardlink staging token");
        write_journal(
            &state_root,
            &TransactionJournal {
                transaction_id: stage_tx_id.to_owned(),
                kind: "full".to_owned(),
                phase: "staging".to_owned(),
                target_version: "3.0.0".to_owned(),
                install_root: install_root.display().to_string(),
                staging_dir: Some(staging_dir.display().to_string()),
                backup_dir: None,
                had_previous: true,
                is_legacy_migration: false,
                started_at_utc: format_utc_now(),
                completed_at_utc: None,
                delta_backups: Vec::new(),
            },
        );
        let stage_recovery =
            recover_pending_transactions(&state_root, &install_root).expect("staging recovery");
        assert!(!staging_dir.exists());
        assert_eq!(stage_recovery.cleaned_staging_dirs.len(), 1);
        assert_eq!(
            fs::read(&token_path).expect("token after staging recover"),
            token_bytes
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            let meta = fs::symlink_metadata(&token_path).expect("token meta after staging recover");
            assert_eq!(meta.ino(), orig_token_ino);
            assert_eq!(meta.nlink(), 1);
            assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        }

        // Interrupted swap recovery (after both renames, before phase="verifying" flush) restores
        // backup_dir with assets, token identity, and aliases intact.
        let swap_tx_id = "full-test-swap-recover";
        let backup_dir = root
            .path()
            .join(format!("MyPowerTools.__backup__.{swap_tx_id}"));
        let missing_staging = root
            .path()
            .join(format!("MyPowerTools.__staging__.{swap_tx_id}"));
        fs::rename(&install_root, &backup_dir).expect("move v2 to backup");
        write_native_windows_bundle(&install_root, "v3-interrupted");
        fs::create_dir_all(install_root.join("TransferMcp")).expect("interrupted transfer dir");
        fs::hard_link(
            backup_dir.join("TransferMcp/http.token"),
            install_root.join("TransferMcp/http.token"),
        )
        .expect("hardlink interrupted token");
        write_journal(
            &state_root,
            &TransactionJournal {
                transaction_id: swap_tx_id.to_owned(),
                kind: "full".to_owned(),
                phase: "swapping".to_owned(),
                target_version: "3.0.0".to_owned(),
                install_root: install_root.display().to_string(),
                staging_dir: Some(missing_staging.display().to_string()),
                backup_dir: Some(backup_dir.display().to_string()),
                had_previous: true,
                is_legacy_migration: false,
                started_at_utc: format_utc_now(),
                completed_at_utc: None,
                delta_backups: Vec::new(),
            },
        );
        let swap_recovery =
            recover_pending_transactions(&state_root, &install_root).expect("swap recovery");
        assert!(
            swap_recovery
                .restored_transactions
                .contains(&swap_tx_id.to_owned())
        );
        assert_eq!(
            fs::read(install_root.join("mpt.exe")).expect("mpt recovered"),
            b"mpt.exe:v2"
        );
        assert_eq!(
            fs::read(install_root.join("Runtimes/SmartBird/model.bin"))
                .expect("smartbird recovered"),
            b"user-smartbird"
        );
        assert_eq!(fs::read(&token_path).expect("token recovered"), token_bytes);
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            let meta = fs::symlink_metadata(&token_path).expect("token meta after swap recover");
            assert_eq!(meta.ino(), orig_token_ino);
            assert_eq!(meta.nlink(), 1);
            assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        }
        assert_eq!(
            fs::read(install_root.join("TransferMcp/Server/MyPowerTools.TransferMcp.exe"))
                .expect("mcp server alias recovered"),
            b"mpt-transfer-mcp.exe:v2"
        );

        // Aliases that were NOT previously present must not be created.
        let partial_install = root.path().join("PartialMyPowerTools");
        write_native_windows_bundle(&partial_install, "v1");
        write_file(
            &partial_install.join("Cli/MyPowerTools.Cli.exe"),
            b"legacy-cli",
        );
        apply_full_install(
            &stage_v2,
            &partial_install,
            &data_root,
            &state_root,
            "2.0.0",
            false,
            false,
            |_| Ok(ok_health("2.0.0")),
        )
        .expect("partial alias upgrade succeeds");
        assert_eq!(
            fs::read(partial_install.join("Cli/MyPowerTools.Cli.exe")).expect("cli kept"),
            b"mpt.exe:v2"
        );
        assert!(!partial_install.join("TransferMcpCLI").exists());
        assert!(!partial_install.join("TransferMcp/Server").exists());

        // Type collision at an identified path (file where Runtimes/Doubao directory is expected)
        // must be rejected without modifying the existing install.
        let collision_install = root.path().join("CollisionMyPowerTools");
        write_native_windows_bundle(&collision_install, "v1");
        write_file(&collision_install.join("Runtimes/Doubao"), b"not-a-dir");
        let collision_err = apply_full_install(
            &stage_v2,
            &collision_install,
            &data_root,
            &state_root,
            "2.0.0",
            false,
            false,
            |_| Ok(ok_health("2.0.0")),
        );
        assert!(matches!(collision_err, Err(UpdaterError::UnsafePath(_))));
        assert_eq!(
            fs::read(collision_install.join("mpt.exe")).expect("collision install untouched"),
            b"mpt.exe:v1"
        );

        #[cfg(unix)]
        {
            // Symlink at TransferMcp/http.token and symlink inside Runtimes/SmartBird are rejected.
            let outside = root.path().join("outside-secret");
            write_file(&outside, b"outside");
            let sym_token_install = root.path().join("SymTokenMyPowerTools");
            write_native_windows_bundle(&sym_token_install, "v1");
            fs::create_dir_all(sym_token_install.join("TransferMcp")).expect("sym transfer dir");
            std::os::unix::fs::symlink(&outside, sym_token_install.join("TransferMcp/http.token"))
                .expect("symlink token");
            let sym_token_err = apply_full_install(
                &stage_v2,
                &sym_token_install,
                &data_root,
                &state_root,
                "2.0.0",
                false,
                false,
                |_| Ok(ok_health("2.0.0")),
            );
            assert!(matches!(sym_token_err, Err(UpdaterError::UnsafePath(_))));
            assert_eq!(
                fs::read(sym_token_install.join("mpt.exe")).expect("sym install untouched"),
                b"mpt.exe:v1"
            );

            let sym_rt_install = root.path().join("SymRtMyPowerTools");
            write_native_windows_bundle(&sym_rt_install, "v1");
            fs::create_dir_all(sym_rt_install.join("Runtimes/SmartBird")).expect("sym rt dir");
            std::os::unix::fs::symlink(&outside, sym_rt_install.join("Runtimes/SmartBird/escape"))
                .expect("symlink rt");
            let sym_rt_err = apply_full_install(
                &stage_v2,
                &sym_rt_install,
                &data_root,
                &state_root,
                "2.0.0",
                false,
                false,
                |_| Ok(ok_health("2.0.0")),
            );
            assert!(matches!(sym_rt_err, Err(UpdaterError::UnsafePath(_))));

            // Case-insensitive collision under TransferMcp is rejected.
            let case_install = root.path().join("CaseCollisionMyPowerTools");
            write_native_windows_bundle(&case_install, "v1");
            write_file(&case_install.join("TransferMcp/http.token"), b"lower-token");
            write_file(&case_install.join("TransferMcp/HTTP.TOKEN"), b"upper-token");
            let case_err = apply_full_install(
                &stage_v2,
                &case_install,
                &data_root,
                &state_root,
                "2.0.0",
                false,
                false,
                |_| Ok(ok_health("2.0.0")),
            );
            assert!(matches!(case_err, Err(UpdaterError::UnsafePath(_))));
        }

        // Non-Windows layout (no native .exe files) keeps macOS behavior completely unchanged.
        let mac_install = root.path().join("MyPowerTools.app");
        let mac_stage = root.path().join("mac-stage");
        write_file(&mac_install.join("mpt-updater"), b"mac-v1");
        write_file(&mac_install.join("Runtimes/Doubao/x"), b"mac-doubao");
        write_file(&mac_install.join("TransferMcp/http.token"), b"mac-token");
        write_file(&mac_stage.join("mpt-updater"), b"mac-v2");
        apply_full_install(
            &mac_stage,
            &mac_install,
            &data_root,
            &state_root,
            "2.0.0",
            false,
            false,
            |_| Ok(ok_health("2.0.0")),
        )
        .expect("mac full swap succeeds");
        assert!(!mac_install.join("Runtimes").exists());
        assert!(!mac_install.join("TransferMcp").exists());
    }

    fn write_prior_native_windows_bundle(dir: &Path, tag: &str) {
        fs::create_dir_all(dir).expect("create prior bundle dir");
        for exe in WINDOWS_RUST_EXECUTABLES {
            if !is_prior_optional_windows_exe(exe) {
                write_file(&dir.join(exe), format!("{exe}:{tag}").as_bytes());
            }
        }
    }

    #[test]
    fn full_upgrade_keeps_android_tools_from_prior_native_layout() {
        use crate::engine::{EngineConfig, LocalInstallOptions, OtaEngine};
        use crate::layout::WINDOWS_X64;

        let root = tempfile::tempdir().expect("tempdir");
        let empty_state = root.path().join("empty-state");
        let install_root = root.path().join("MyPowerTools");
        let data_root = root.path().join("Data");

        // Prior 8-file Rust-only layout lacking mpt-maintenance.exe and mpt-capture.exe,
        // plus native Cli/MyPowerTools.Cli.exe alias matching mpt.exe, AndroidPlatformTools,
        // and an unlisted Tools entry that must not be preserved.
        write_prior_native_windows_bundle(&install_root, "v1");
        write_file(
            &install_root.join("install.manifest.json"),
            br#"{"version":"1.0.0"}"#,
        );
        let v1_mpt = fs::read(install_root.join("mpt.exe")).expect("read v1 mpt");
        write_file(&install_root.join("Cli/MyPowerTools.Cli.exe"), &v1_mpt);
        write_file(
            &install_root.join("Tools/AndroidPlatformTools/adb.exe"),
            b"user-adb-v1",
        );
        write_file(
            &install_root.join("Tools/AndroidPlatformTools/sub/fastboot.exe"),
            b"user-fastboot-v1",
        );
        write_file(&install_root.join("Tools/UnlistedTool/drop.exe"), b"drop");

        let detected =
            detect_existing_install(&install_root, &empty_state, WINDOWS_RUST_EXECUTABLES);
        assert_eq!(
            detected,
            ExistingInstall::Rust {
                version: Some("1.0.0".to_owned()),
                missing_executables: vec![
                    "mpt-maintenance.exe".to_owned(),
                    "mpt-capture.exe".to_owned(),
                ],
            }
        );
        assert!(!detected.is_legacy_dotnet());

        // Single missing new executable (9-file layout) with native alias also stays native.
        let nine_file = root.path().join("prior-nine-file");
        write_prior_native_windows_bundle(&nine_file, "v1");
        write_file(&nine_file.join("mpt-maintenance.exe"), b"maint:v1");
        write_file(&nine_file.join("Cli/MyPowerTools.Cli.exe"), b"mpt.exe:v1");
        assert_eq!(
            detect_existing_install(&nine_file, &empty_state, WINDOWS_RUST_EXECUTABLES),
            ExistingInstall::Rust {
                version: None,
                missing_executables: vec!["mpt-capture.exe".to_owned()],
            }
        );

        // Genuine .NET or ambiguous layouts must still classify as LegacyDotNet.
        let mismatched_cli = root.path().join("prior-mismatched-cli");
        write_prior_native_windows_bundle(&mismatched_cli, "v1");
        write_file(
            &mismatched_cli.join("Cli/MyPowerTools.Cli.exe"),
            b"dotnet-cli-binary",
        );
        assert!(
            detect_existing_install(&mismatched_cli, &empty_state, WINDOWS_RUST_EXECUTABLES)
                .is_legacy_dotnet()
        );

        let mixed_shell = root.path().join("prior-mixed-shell");
        write_prior_native_windows_bundle(&mixed_shell, "v1");
        write_file(&mixed_shell.join("Cli/MyPowerTools.Cli.exe"), b"mpt.exe:v1");
        write_file(
            &mixed_shell.join("Shell/MyPowerTools.Shell.Avalonia.exe"),
            b"dotnet-shell",
        );
        assert!(
            detect_existing_install(&mixed_shell, &empty_state, WINDOWS_RUST_EXECUTABLES)
                .is_legacy_dotnet()
        );

        let missing_core_exe = root.path().join("prior-missing-core-exe");
        write_file(&missing_core_exe.join("mpt.exe"), b"mpt.exe:v1");
        write_file(
            &missing_core_exe.join("Cli/MyPowerTools.Cli.exe"),
            b"mpt.exe:v1",
        );
        assert!(
            detect_existing_install(&missing_core_exe, &empty_state, WINDOWS_RUST_EXECUTABLES)
                .is_legacy_dotnet()
        );

        let empty_alias = root.path().join("prior-empty-alias");
        write_prior_native_windows_bundle(&empty_alias, "v1");
        write_file(&empty_alias.join("mpt.exe"), b"");
        write_file(&empty_alias.join("Cli/MyPowerTools.Cli.exe"), b"");
        assert!(
            detect_existing_install(&empty_alias, &empty_state, WINDOWS_RUST_EXECUTABLES)
                .is_legacy_dotnet()
        );

        #[cfg(unix)]
        {
            let sym_cli = root.path().join("prior-symlink-cli");
            write_prior_native_windows_bundle(&sym_cli, "v1");
            fs::create_dir_all(sym_cli.join("Cli")).expect("create cli dir");
            std::os::unix::fs::symlink(
                sym_cli.join("mpt.exe"),
                sym_cli.join("Cli/MyPowerTools.Cli.exe"),
            )
            .expect("symlink cli alias");
            assert!(
                detect_existing_install(&sym_cli, &empty_state, WINDOWS_RUST_EXECUTABLES)
                    .is_legacy_dotnet()
            );
        }

        let mut cfg = EngineConfig::new(install_root.clone(), data_root.clone());
        cfg.runtime_identifier = WINDOWS_X64.to_owned();
        let state_root = cfg.state_root.clone();
        let engine = OtaEngine::offline(cfg);

        // Mandatory new executables remain required on new target packages.
        let pkg_eight = root.path().join("pkg-eight-v2");
        write_prior_native_windows_bundle(&pkg_eight, "v2");
        let rejected = engine.install_local_package(
            &LocalInstallOptions {
                package_root: pkg_eight,
                version: "1.1.0".to_owned(),
                channel: "stable".to_owned(),
                force: false,
                dry_run: false,
                keep_backup: false,
                create_desktop_shortcut: false,
                create_start_menu_shortcut: false,
                enable_autostart: false,
                explicit_yes: true,
                is_interactive: false,
            },
            || Ok("y".to_owned()),
            &mut |_ev| {},
        );
        assert!(matches!(rejected, Err(UpdaterError::HealthCheckFailed(_))));
        assert_eq!(
            fs::read(install_root.join("Tools/AndroidPlatformTools/adb.exe"))
                .expect("adb untouched after rejected package"),
            b"user-adb-v1"
        );

        // Full upgrade to 10-file v2 omitting Tools preserves only Tools/AndroidPlatformTools
        // and refreshes Cli/MyPowerTools.Cli.exe from the new native mpt.exe.
        let pkg_v2 = root.path().join("pkg-v2");
        write_native_windows_bundle(&pkg_v2, "v2");
        let upgrade_v2 = engine
            .install_local_package(
                &LocalInstallOptions {
                    package_root: pkg_v2,
                    version: "2.0.0".to_owned(),
                    channel: "stable".to_owned(),
                    force: false,
                    dry_run: false,
                    keep_backup: false,
                    create_desktop_shortcut: false,
                    create_start_menu_shortcut: false,
                    enable_autostart: false,
                    explicit_yes: true,
                    is_interactive: false,
                },
                || Ok("y".to_owned()),
                &mut |_ev| {},
            )
            .expect("upgrade from prior native layout succeeds");
        assert!(upgrade_v2.success);
        assert!(!upgrade_v2.fresh_install);
        assert!(!upgrade_v2.legacy_migrated);
        let health_v2 = upgrade_v2.health.expect("health report");
        assert!(health_v2.ok);
        assert_eq!(health_v2.checks.len(), 10);
        assert_eq!(
            fs::read(install_root.join("Tools/AndroidPlatformTools/adb.exe")).expect("adb kept"),
            b"user-adb-v1"
        );
        assert_eq!(
            fs::read(install_root.join("Tools/AndroidPlatformTools/sub/fastboot.exe"))
                .expect("nested android tool kept"),
            b"user-fastboot-v1"
        );
        assert!(!install_root.join("Tools/UnlistedTool").exists());
        assert_eq!(
            fs::read(install_root.join("Cli/MyPowerTools.Cli.exe")).expect("cli alias refreshed"),
            b"mpt.exe:v2"
        );
        assert_eq!(
            detect_existing_install(&install_root, &state_root, WINDOWS_RUST_EXECUTABLES),
            ExistingInstall::Rust {
                version: Some("2.0.0".to_owned()),
                missing_executables: Vec::new(),
            }
        );

        // Newly staged Tools/AndroidPlatformTools overrides old files without merging stale ones.
        let pkg_v3 = root.path().join("pkg-v3");
        write_native_windows_bundle(&pkg_v3, "v3");
        write_file(
            &pkg_v3.join("Tools/AndroidPlatformTools/adb.exe"),
            b"new-adb-v3",
        );
        write_file(&pkg_v3.join("Tools/BundledTool/new.exe"), b"bundled-v3");
        let upgrade_v3 = engine
            .install_local_package(
                &LocalInstallOptions {
                    package_root: pkg_v3,
                    version: "3.0.0".to_owned(),
                    channel: "stable".to_owned(),
                    force: false,
                    dry_run: false,
                    keep_backup: false,
                    create_desktop_shortcut: false,
                    create_start_menu_shortcut: false,
                    enable_autostart: false,
                    explicit_yes: true,
                    is_interactive: false,
                },
                || Ok("y".to_owned()),
                &mut |_ev| {},
            )
            .expect("v3 upgrade with staged android tools succeeds");
        assert!(upgrade_v3.success);
        assert_eq!(
            fs::read(install_root.join("Tools/AndroidPlatformTools/adb.exe"))
                .expect("staged adb wins"),
            b"new-adb-v3"
        );
        assert!(
            !install_root
                .join("Tools/AndroidPlatformTools/sub/fastboot.exe")
                .exists()
        );
        assert_eq!(
            fs::read(install_root.join("Tools/BundledTool/new.exe")).expect("bundled tool kept"),
            b"bundled-v3"
        );

        // Type collisions at Tools/AndroidPlatformTools (old or staged) are rejected.
        let stage_no_tools = root.path().join("stage-no-tools");
        write_native_windows_bundle(&stage_no_tools, "v4");

        let old_collision = root.path().join("old-tools-collision");
        write_native_windows_bundle(&old_collision, "v1");
        write_file(
            &old_collision.join("Tools/AndroidPlatformTools"),
            b"not-a-dir",
        );
        let old_collision_err = apply_full_install(
            &stage_no_tools,
            &old_collision,
            &data_root,
            &state_root,
            "4.0.0",
            false,
            false,
            |_| Ok(ok_health("4.0.0")),
        );
        assert!(matches!(
            old_collision_err,
            Err(UpdaterError::UnsafePath(_))
        ));
        assert_eq!(
            fs::read(old_collision.join("mpt.exe")).expect("collision install untouched"),
            b"mpt.exe:v1"
        );

        let stage_collision = root.path().join("stage-tools-collision");
        write_native_windows_bundle(&stage_collision, "v4-bad");
        write_file(
            &stage_collision.join("Tools/AndroidPlatformTools"),
            b"not-a-dir",
        );
        let stage_collision_err = apply_full_install(
            &stage_collision,
            &install_root,
            &data_root,
            &state_root,
            "4.0.0",
            false,
            false,
            |_| Ok(ok_health("4.0.0")),
        );
        assert!(matches!(
            stage_collision_err,
            Err(UpdaterError::UnsafePath(_))
        ));
        assert_eq!(
            fs::read(install_root.join("mpt.exe")).expect("install untouched after bad stage"),
            b"mpt.exe:v3"
        );

        #[cfg(unix)]
        {
            let outside = root.path().join("outside-android");
            write_file(&outside, b"outside");

            let sym_old_dir = root.path().join("sym-old-android-dir");
            write_native_windows_bundle(&sym_old_dir, "v1");
            fs::create_dir_all(sym_old_dir.join("Tools")).expect("create tools dir");
            std::os::unix::fs::symlink(&outside, sym_old_dir.join("Tools/AndroidPlatformTools"))
                .expect("symlink old android dir");
            let sym_old_dir_err = apply_full_install(
                &stage_no_tools,
                &sym_old_dir,
                &data_root,
                &state_root,
                "4.0.0",
                false,
                false,
                |_| Ok(ok_health("4.0.0")),
            );
            assert!(matches!(sym_old_dir_err, Err(UpdaterError::UnsafePath(_))));

            let sym_old_nested = root.path().join("sym-old-android-nested");
            write_native_windows_bundle(&sym_old_nested, "v1");
            fs::create_dir_all(sym_old_nested.join("Tools/AndroidPlatformTools"))
                .expect("create android dir");
            std::os::unix::fs::symlink(
                &outside,
                sym_old_nested.join("Tools/AndroidPlatformTools/escape"),
            )
            .expect("symlink nested android file");
            let sym_old_nested_err = apply_full_install(
                &stage_no_tools,
                &sym_old_nested,
                &data_root,
                &state_root,
                "4.0.0",
                false,
                false,
                |_| Ok(ok_health("4.0.0")),
            );
            assert!(matches!(
                sym_old_nested_err,
                Err(UpdaterError::UnsafePath(_))
            ));

            let sym_stage_dir = root.path().join("sym-stage-android-dir");
            write_native_windows_bundle(&sym_stage_dir, "v4-bad");
            fs::create_dir_all(sym_stage_dir.join("Tools")).expect("create stage tools dir");
            std::os::unix::fs::symlink(&outside, sym_stage_dir.join("Tools/AndroidPlatformTools"))
                .expect("symlink stage android dir");
            let sym_stage_dir_err = apply_full_install(
                &sym_stage_dir,
                &install_root,
                &data_root,
                &state_root,
                "4.0.0",
                false,
                false,
                |_| Ok(ok_health("4.0.0")),
            );
            assert!(matches!(
                sym_stage_dir_err,
                Err(UpdaterError::UnsafePath(_))
            ));
        }
    }
}
