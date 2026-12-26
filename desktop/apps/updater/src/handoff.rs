//! Pure/staged Windows self-handoff for mutating CLI updates.
//!
//! When `mpt-updater.exe` is launched directly from the current verified default
//! installation (flat or version-pinned) for a mutating CLI command (`Apply`,
//! `Install`, `Repair`, or `Rollback`, without `--dry-run`, `--ui`, or
//! `--bootstrapped`), this module copies the running executable into a unique
//! user-private temporary directory outside `default_install`, verifies the copy
//! is byte-identical via SHA-256 (rejecting symlinks, Windows reparse points,
//! and overwrites), spawns the copy directly with inherited stdio and the same
//! explicit roots/options plus `--bootstrapped`, waits for its exit code, and
//! cleans up the temporary copy.
//!
//! # Windows limitation
//! On Windows, a parent `mpt-updater.exe` that stays alive waiting for the child
//! still keeps its image mapped inside `default_install`. That mapping can block
//! directory-level swaps (`fs::rename(install_root, backup_dir)`) and removal of
//! mapped `.bak` files until the parent exits. Prefer having
//! `Desktop::ProcessExecutor` (or another caller outside `default_install`) stage
//! and verify a temporary copy before spawning the updater whenever possible.
//! The child also inherits the parent's working directory so relative CLI paths
//! retain their meaning; a working directory inside `default_install` can hold a
//! Windows directory handle until the process exits.

use std::path::Path;

use crate::cli::ParsedCli;
use crate::error::Result;

/// Attempts a staged Windows self-handoff at the start of `cli::run_from_env`.
///
/// Returns:
/// - `Ok(None)` when execution should continue normally in the current process
///   (non-Windows target, non-mutating command, `--dry-run`, `--ui`, already
///   `--bootstrapped`, or running image outside the current verified default
///   install).
/// - `Ok(Some(exit_code))` after the verified temporary copy finishes and is
///   cleaned up.
/// - `Err(_)` when a matching handoff is rejected for safety/integrity reasons
///   or fails to launch.
pub(crate) fn handoff(
    args: &[String],
    parsed: &ParsedCli,
    default_install: &Path,
) -> Result<Option<i32>> {
    #[cfg(not(windows))]
    {
        let _ = (args, parsed, default_install);
        Ok(None)
    }
    #[cfg(windows)]
    {
        if !staged::is_handoff_command(parsed) {
            return Ok(None);
        }
        let current_exe = std::env::current_exe()?;
        staged::handoff_with(
            args,
            parsed,
            default_install,
            &current_exe,
            staged::resolve_user_private_temp_base,
            |staged_exe, child_args, _sha256| staged::spawn_and_wait(staged_exe, child_args),
        )
    }
}

#[cfg(any(windows, test))]
mod staged {
    use std::collections::hash_map::RandomState;
    use std::ffi::OsString;
    use std::fs::{self, DirBuilder, File, OpenOptions};
    use std::hash::{BuildHasher, Hasher};
    use std::io::{ErrorKind, Read, Write};
    use std::path::{Component, Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    use serde::Deserialize;
    use sha2::{Digest, Sha256};

    use crate::cli::{CliCommand, ParsedCli};
    use crate::error::{Result, UpdaterError};
    use crate::hash::{constant_time_eq_ascii_ignore_case, sha256_file};
    use crate::layout::{
        ACTIVE_VERSION_POINTER_FILE, VERSION_PINNED_SUBDIR_PREFIX, resolve_version_pinned_subdir,
    };
    use crate::path_guard::{
        is_strictly_inside, lexical_normalize, normalize_relative_path, paths_equal,
    };
    use crate::time::{format_backup_stamp, unix_now_secs};
    use crate::version::OtaVersion;

    pub(super) const UPDATER_EXE_NAME: &str = "mpt-updater.exe";
    pub(super) const HANDOFF_DIR_PREFIX: &str = "mpt-updater-handoff-";
    const IO_BUF_SIZE: usize = 64 * 1024;
    const MAX_UNIQUE_DIR_ATTEMPTS: usize = 8;

    #[derive(Debug, Clone, Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct ActiveVersionPointer {
        #[serde(default)]
        app_subdir: String,
        #[serde(default)]
        version: Option<String>,
    }

    pub(super) struct StagedCopyGuard {
        temp_base: PathBuf,
        dir: PathBuf,
        pub(super) exe: PathBuf,
        dir_name: String,
        cleaned: bool,
    }

    impl StagedCopyGuard {
        pub(super) fn cleanup(&mut self) {
            if self.cleaned {
                return;
            }
            self.cleaned = true;
            if !self.dir_name.starts_with(HANDOFF_DIR_PREFIX) {
                return;
            }
            let base_cmp = normalize_for_compare(&self.temp_base);
            let dir_cmp = normalize_for_compare(&self.dir);
            let exe_cmp = normalize_for_compare(&self.exe);
            if !is_strictly_inside(&base_cmp, &dir_cmp) || !is_strictly_inside(&dir_cmp, &exe_cmp) {
                return;
            }
            if let Ok(meta) = fs::symlink_metadata(&self.exe)
                && !is_reparse_or_symlink(&meta)
                && meta.file_type().is_file()
            {
                let _ = fs::remove_file(&self.exe);
            }
            if let Ok(meta) = fs::symlink_metadata(&self.dir)
                && !is_reparse_or_symlink(&meta)
                && meta.file_type().is_dir()
            {
                let _ = fs::remove_dir(&self.dir);
            }
        }
    }

    impl Drop for StagedCopyGuard {
        fn drop(&mut self) {
            self.cleanup();
        }
    }

    pub(super) fn is_handoff_command(parsed: &ParsedCli) -> bool {
        if parsed.dry_run || parsed.launch_ui || parsed.bootstrapped {
            return false;
        }
        matches!(
            parsed.command,
            CliCommand::Apply
                | CliCommand::Install
                | CliCommand::Repair { .. }
                | CliCommand::Rollback { .. }
        )
    }

    pub(super) fn build_child_args(args: &[String], parsed: &ParsedCli) -> Vec<String> {
        let mut child_args = args.to_vec();
        if !parsed.bootstrapped {
            child_args.push("--bootstrapped".to_owned());
        }
        child_args
    }

    pub(super) fn handoff_with<T, F>(
        args: &[String],
        parsed: &ParsedCli,
        default_install: &Path,
        current_exe: &Path,
        resolve_temp_base: T,
        runner: F,
    ) -> Result<Option<i32>>
    where
        T: FnOnce(&Path) -> Result<PathBuf>,
        F: FnOnce(&Path, &[String], &str) -> Result<i32>,
    {
        let Some(expected_exe) =
            resolve_matching_install_updater(parsed, default_install, current_exe)?
        else {
            return Ok(None);
        };
        let temp_base = resolve_temp_base(default_install)?;
        let (mut guard, sha256) = stage_verified_copy(&expected_exe, default_install, &temp_base)?;
        let child_args = build_child_args(args, parsed);
        let result = runner(&guard.exe, &child_args, &sha256);
        guard.cleanup();
        result.map(Some)
    }

    pub(super) fn resolve_matching_install_updater(
        parsed: &ParsedCli,
        default_install: &Path,
        current_exe: &Path,
    ) -> Result<Option<PathBuf>> {
        if !is_handoff_command(parsed) {
            return Ok(None);
        }
        // Reject relative paths so handoff never resolves against the working directory.
        if !default_install.is_absolute() || !current_exe.is_absolute() {
            return Ok(None);
        }
        if !has_exact_updater_filename(current_exe) {
            return Ok(None);
        }

        let install_cmp = normalize_for_compare(default_install);
        let current_cmp = normalize_for_compare(current_exe);
        let lexically_inside = is_strictly_inside(&install_cmp, &current_cmp);

        let default_meta = match fs::symlink_metadata(default_install) {
            Ok(meta) => meta,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(UpdaterError::Io(err)),
        };
        let current_meta = match fs::symlink_metadata(current_exe) {
            Ok(meta) => meta,
            Err(err) if err.kind() == ErrorKind::NotFound && !lexically_inside => {
                return Ok(None);
            }
            Err(err) => return Err(UpdaterError::Io(err)),
        };

        let install_canon_opt = fs::canonicalize(default_install).ok();
        let current_canon_opt = fs::canonicalize(current_exe).ok();
        let canonically_inside = match (&install_canon_opt, &current_canon_opt) {
            (Some(install_c), Some(current_c)) => is_strictly_inside(
                &normalize_for_compare(install_c),
                &normalize_for_compare(current_c),
            ),
            _ => false,
        };

        if !lexically_inside && !canonically_inside {
            return Ok(None);
        }

        if is_reparse_or_symlink(&default_meta) {
            return Err(UpdaterError::UnsafePath(format!(
                "refusing self-handoff through symlink/reparse install root '{}'",
                default_install.display()
            )));
        }
        if !default_meta.file_type().is_dir() {
            return Err(UpdaterError::UnsafePath(format!(
                "default install root is not a directory: '{}'",
                default_install.display()
            )));
        }
        if is_reparse_or_symlink(&current_meta) || !current_meta.file_type().is_file() {
            return Err(UpdaterError::UnsafePath(format!(
                "refusing self-handoff from symlink/reparse or non-regular image '{}'",
                current_exe.display()
            )));
        }

        let install_canon = fs::canonicalize(default_install)?;
        let current_canon = fs::canonicalize(current_exe)?;
        let install_canon_cmp = normalize_for_compare(&install_canon);
        let current_canon_cmp = normalize_for_compare(&current_canon);

        if !is_strictly_inside(&install_canon_cmp, &current_canon_cmp) {
            return Err(UpdaterError::UnsafePath(format!(
                "running updater image escapes default install root: '{}'",
                current_exe.display()
            )));
        }

        if let Some(parts) = relative_components_case_aware(default_install, current_exe) {
            ensure_no_reparse_descendants(default_install, &parts)?;
        }
        if let Some(parts) = relative_components_case_aware(&install_canon, &current_canon) {
            ensure_no_reparse_descendants(&install_canon, &parts)?;
        }

        let Some(expected_exe) =
            resolve_active_install_updater(default_install, &install_canon_cmp)?
        else {
            return Ok(None);
        };
        let expected_canon = fs::canonicalize(&expected_exe)?;
        let expected_canon_cmp = normalize_for_compare(&expected_canon);

        if !is_strictly_inside(&install_canon_cmp, &expected_canon_cmp) {
            return Err(UpdaterError::UnsafePath(format!(
                "resolved install updater escapes default install root: '{}'",
                expected_exe.display()
            )));
        }
        if !paths_equal(&current_canon_cmp, &expected_canon_cmp) {
            return Ok(None);
        }

        Ok(Some(expected_exe))
    }

    fn resolve_active_install_updater(
        default_install: &Path,
        install_canon_cmp: &Path,
    ) -> Result<Option<PathBuf>> {
        let pointer_path = default_install.join(ACTIVE_VERSION_POINTER_FILE);
        match fs::symlink_metadata(&pointer_path) {
            Ok(pointer_meta) => {
                if is_reparse_or_symlink(&pointer_meta) || !pointer_meta.file_type().is_file() {
                    return Err(UpdaterError::UnsafePath(format!(
                        "unsafe active version pointer '{}'",
                        pointer_path.display()
                    )));
                }
                let bytes = fs::read(&pointer_path)?;
                let pointer: ActiveVersionPointer =
                    serde_json::from_slice(&bytes).map_err(|err| {
                        UpdaterError::UnsafePath(format!(
                            "invalid active version pointer '{}': {err}",
                            pointer_path.display()
                        ))
                    })?;
                let rel = normalize_relative_path(pointer.app_subdir.trim())?;
                if let Some(raw_ver) = pointer.version.as_deref() {
                    let trimmed = raw_ver.trim();
                    if !trimmed.is_empty() {
                        if !OtaVersion::is_valid(trimmed) {
                            return Err(UpdaterError::UnsafePath(format!(
                                "invalid version '{trimmed}' in '{ACTIVE_VERSION_POINTER_FILE}'"
                            )));
                        }
                        if let Some(dir_ver) = version_from_subdir_name(&rel)
                            && dir_ver != trimmed
                        {
                            return Err(UpdaterError::UnsafePath(format!(
                                "version mismatch in '{ACTIVE_VERSION_POINTER_FILE}': pointer='{trimmed}', subdir='{dir_ver}'"
                            )));
                        }
                    }
                }

                let mut active_dir = default_install.to_path_buf();
                for segment in rel.split('/') {
                    active_dir.push(segment);
                    let meta = fs::symlink_metadata(&active_dir).map_err(|err| {
                        if err.kind() == ErrorKind::NotFound {
                            UpdaterError::UnsafePath(format!(
                                "active version pointer targets missing directory '{}'",
                                active_dir.display()
                            ))
                        } else {
                            UpdaterError::Io(err)
                        }
                    })?;
                    if is_reparse_or_symlink(&meta) || !meta.file_type().is_dir() {
                        return Err(UpdaterError::UnsafePath(format!(
                            "active version directory is unsafe: '{}'",
                            active_dir.display()
                        )));
                    }
                }
                let active_canon = fs::canonicalize(&active_dir)?;
                if !is_strictly_inside(install_canon_cmp, &normalize_for_compare(&active_canon)) {
                    return Err(UpdaterError::UnsafePath(format!(
                        "active version directory escapes install root: '{}'",
                        active_dir.display()
                    )));
                }
                return check_candidate_updater(&active_dir.join(UPDATER_EXE_NAME));
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => return Err(UpdaterError::Io(err)),
        }

        // No active-version.json: check flat install root first, matching transaction.rs.
        let flat_exe = default_install.join(UPDATER_EXE_NAME);
        if let Some(found) = check_candidate_updater(&flat_exe)? {
            return Ok(Some(found));
        }

        // Fall back to the highest valid version-pinned app-<x.y.z> directory.
        let Some((_version, subdir)) = resolve_version_pinned_subdir(default_install) else {
            return Ok(None);
        };
        let subdir_meta = match fs::symlink_metadata(&subdir) {
            Ok(meta) => meta,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(UpdaterError::Io(err)),
        };
        if is_reparse_or_symlink(&subdir_meta) || !subdir_meta.file_type().is_dir() {
            return Err(UpdaterError::UnsafePath(format!(
                "version-pinned directory is unsafe: '{}'",
                subdir.display()
            )));
        }
        let subdir_canon = fs::canonicalize(&subdir)?;
        if !is_strictly_inside(install_canon_cmp, &normalize_for_compare(&subdir_canon)) {
            return Err(UpdaterError::UnsafePath(format!(
                "version-pinned directory escapes install root: '{}'",
                subdir.display()
            )));
        }
        check_candidate_updater(&subdir.join(UPDATER_EXE_NAME))
    }

    fn check_candidate_updater(candidate: &Path) -> Result<Option<PathBuf>> {
        match fs::symlink_metadata(candidate) {
            Ok(meta) => {
                if is_reparse_or_symlink(&meta) || !meta.file_type().is_file() {
                    return Err(UpdaterError::UnsafePath(format!(
                        "install updater is a symlink, reparse point, or non-regular file: '{}'",
                        candidate.display()
                    )));
                }
                Ok(Some(candidate.to_path_buf()))
            }
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
            Err(err) => Err(UpdaterError::Io(err)),
        }
    }

    pub(super) fn stage_verified_copy(
        expected_exe: &Path,
        default_install: &Path,
        temp_base: &Path,
    ) -> Result<(StagedCopyGuard, String)> {
        validate_temp_base(temp_base, default_install)?;

        let src_meta = fs::symlink_metadata(expected_exe)?;
        if is_reparse_or_symlink(&src_meta) || !src_meta.file_type().is_file() {
            return Err(UpdaterError::UnsafePath(format!(
                "refusing to copy symlink, reparse point, or non-regular file '{}'",
                expected_exe.display()
            )));
        }
        if src_meta.len() == 0 {
            return Err(UpdaterError::IntegrityMismatch {
                path: expected_exe.display().to_string(),
                detail: "running updater image is empty".to_owned(),
            });
        }

        let mut src = File::open(expected_exe)?;
        let open_meta = src.metadata()?;
        if !open_meta.file_type().is_file() || open_meta.len() == 0 {
            return Err(UpdaterError::IntegrityMismatch {
                path: expected_exe.display().to_string(),
                detail: "running updater image is empty or not a regular file".to_owned(),
            });
        }

        let install_canon = fs::canonicalize(default_install)?;
        let src_canon = fs::canonicalize(expected_exe)?;
        if !is_strictly_inside(
            &normalize_for_compare(&install_canon),
            &normalize_for_compare(&src_canon),
        ) {
            return Err(UpdaterError::UnsafePath(format!(
                "source updater escapes default install root: '{}'",
                expected_exe.display()
            )));
        }

        let mut guard = create_unique_handoff_dir(temp_base, &install_canon)?;
        let staged_exe = guard.exe.clone();

        let (copied_len, expected_sha) = {
            let mut dst = open_private_new_file(&staged_exe)?;
            copy_file_and_sha256(&mut src, &mut dst)?
        };
        drop(src);

        if copied_len == 0 {
            guard.cleanup();
            return Err(UpdaterError::IntegrityMismatch {
                path: staged_exe.display().to_string(),
                detail: "copied updater image is empty".to_owned(),
            });
        }

        let dst_meta = fs::symlink_metadata(&staged_exe)?;
        if is_reparse_or_symlink(&dst_meta) || !dst_meta.file_type().is_file() {
            guard.cleanup();
            return Err(UpdaterError::UnsafePath(format!(
                "staged updater copy is not a regular file: '{}'",
                staged_exe.display()
            )));
        }
        let (dst_len, dst_sha) = sha256_file(&staged_exe)?;
        if dst_len != copied_len || !constant_time_eq_ascii_ignore_case(&dst_sha, &expected_sha) {
            guard.cleanup();
            return Err(UpdaterError::IntegrityMismatch {
                path: staged_exe.display().to_string(),
                detail: "staged updater copy failed SHA-256 or size verification".to_owned(),
            });
        }

        let src_after_meta = fs::symlink_metadata(expected_exe)?;
        if is_reparse_or_symlink(&src_after_meta) || !src_after_meta.file_type().is_file() {
            guard.cleanup();
            return Err(UpdaterError::UnsafePath(format!(
                "source updater became symlink, reparse point, or non-regular file: '{}'",
                expected_exe.display()
            )));
        }
        let (src_after_len, src_after_sha) = sha256_file(expected_exe)?;
        if src_after_len != copied_len
            || !constant_time_eq_ascii_ignore_case(&src_after_sha, &expected_sha)
        {
            guard.cleanup();
            return Err(UpdaterError::IntegrityMismatch {
                path: expected_exe.display().to_string(),
                detail: "source updater changed while staging handoff copy".to_owned(),
            });
        }

        Ok((guard, expected_sha))
    }

    fn copy_file_and_sha256(src: &mut File, dst: &mut File) -> Result<(u64, String)> {
        let mut hasher = Sha256::new();
        let mut buf = [0u8; IO_BUF_SIZE];
        let mut total: u64 = 0;

        loop {
            let read = match src.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(err) => return Err(UpdaterError::Io(err)),
            };
            dst.write_all(&buf[..read])?;
            hasher.update(&buf[..read]);
            total = total.saturating_add(read as u64);
        }

        dst.sync_all()?;
        Ok((total, hex::encode(hasher.finalize())))
    }

    fn validate_temp_base(temp_base: &Path, default_install: &Path) -> Result<()> {
        if !temp_base.is_absolute() {
            return Err(UpdaterError::UnsafePath(format!(
                "handoff temp base must be an absolute path: '{}'",
                temp_base.display()
            )));
        }
        let meta = fs::symlink_metadata(temp_base).map_err(|err| {
            UpdaterError::UnsafePath(format!(
                "handoff temp base '{}' is unavailable: {err}",
                temp_base.display()
            ))
        })?;
        if is_reparse_or_symlink(&meta) || !meta.file_type().is_dir() {
            return Err(UpdaterError::UnsafePath(format!(
                "handoff temp base must be a real non-symlink directory: '{}'",
                temp_base.display()
            )));
        }
        let temp_canon = fs::canonicalize(temp_base)?;
        let install_canon = fs::canonicalize(default_install)?;
        ensure_disjoint_from_install(&temp_canon, &install_canon)
    }

    fn ensure_disjoint_from_install(candidate: &Path, install_root: &Path) -> Result<()> {
        let cand_cmp = normalize_for_compare(candidate);
        let install_cmp = normalize_for_compare(install_root);
        if paths_equal(&cand_cmp, &install_cmp)
            || is_strictly_inside(&install_cmp, &cand_cmp)
            || is_strictly_inside(&cand_cmp, &install_cmp)
        {
            return Err(UpdaterError::UnsafePath(format!(
                "handoff directory '{}' must be disjoint from install root '{}'",
                candidate.display(),
                install_root.display()
            )));
        }
        Ok(())
    }

    fn create_unique_handoff_dir(
        temp_base: &Path,
        install_canon: &Path,
    ) -> Result<StagedCopyGuard> {
        for _ in 0..MAX_UNIQUE_DIR_ATTEMPTS {
            let dir_name = next_unique_dir_name();
            let dir = temp_base.join(&dir_name);
            match create_private_dir(&dir) {
                Ok(()) => {
                    let exe = dir.join(UPDATER_EXE_NAME);
                    let mut guard = StagedCopyGuard {
                        temp_base: temp_base.to_path_buf(),
                        dir: dir.clone(),
                        exe,
                        dir_name,
                        cleaned: false,
                    };
                    let meta = fs::symlink_metadata(&dir)?;
                    if is_reparse_or_symlink(&meta) || !meta.file_type().is_dir() {
                        guard.cleanup();
                        return Err(UpdaterError::UnsafePath(format!(
                            "created handoff directory is unsafe: '{}'",
                            dir.display()
                        )));
                    }
                    let dir_canon = fs::canonicalize(&dir)?;
                    if let Err(err) = ensure_disjoint_from_install(&dir_canon, install_canon) {
                        guard.cleanup();
                        return Err(err);
                    }
                    return Ok(guard);
                }
                Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(UpdaterError::Io(err)),
            }
        }
        Err(UpdaterError::Io(std::io::Error::new(
            ErrorKind::AlreadyExists,
            "failed to create a unique handoff temp directory",
        )))
    }

    fn next_unique_dir_name() -> String {
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        let stamp = format_backup_stamp(unix_now_secs());
        let pid = std::process::id();
        let nonce = RandomState::new().build_hasher().finish();
        format!("{HANDOFF_DIR_PREFIX}{stamp}-{pid}-{seq}-{nanos:09}-{nonce:016x}")
    }

    #[cfg(unix)]
    fn create_private_dir(path: &Path) -> std::io::Result<()> {
        use std::os::unix::fs::DirBuilderExt;
        DirBuilder::new().mode(0o700).create(path)
    }

    #[cfg(not(unix))]
    fn create_private_dir(path: &Path) -> std::io::Result<()> {
        DirBuilder::new().create(path)
    }

    #[cfg(unix)]
    fn open_private_new_file(path: &Path) -> std::io::Result<File> {
        use std::os::unix::fs::OpenOptionsExt;
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o700)
            .open(path)
    }

    #[cfg(not(unix))]
    fn open_private_new_file(path: &Path) -> std::io::Result<File> {
        OpenOptions::new().write(true).create_new(true).open(path)
    }

    fn has_exact_updater_filename(path: &Path) -> bool {
        path.file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.eq_ignore_ascii_case(UPDATER_EXE_NAME))
    }

    fn is_reparse_or_symlink(meta: &fs::Metadata) -> bool {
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

    fn strip_windows_verbatim_prefix(path: &Path) -> PathBuf {
        #[cfg(windows)]
        {
            if let Some(raw) = path.to_str() {
                if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
                    return PathBuf::from(format!(r"\\{rest}"));
                }
                if let Some(rest) = raw.strip_prefix(r"\\?\") {
                    let bytes = rest.as_bytes();
                    if bytes.len() >= 3
                        && bytes[0].is_ascii_alphabetic()
                        && bytes[1] == b':'
                        && (bytes[2] == b'\\' || bytes[2] == b'/')
                    {
                        return PathBuf::from(rest);
                    }
                }
            }
        }
        path.to_path_buf()
    }

    fn normalize_for_compare(path: &Path) -> PathBuf {
        lexical_normalize(&strip_windows_verbatim_prefix(path))
    }

    fn relative_components_case_aware(root: &Path, candidate: &Path) -> Option<Vec<OsString>> {
        let root_clean = strip_windows_verbatim_prefix(root);
        let cand_clean = strip_windows_verbatim_prefix(candidate);
        let mut r_iter = root_clean.components().filter(|c| *c != Component::CurDir);
        let mut c_iter = cand_clean.components().filter(|c| *c != Component::CurDir);

        for r_comp in r_iter.by_ref() {
            let c_comp = c_iter.next()?;
            if !components_equal(r_comp, c_comp) {
                return None;
            }
        }

        let mut parts = Vec::new();
        for comp in c_iter {
            match comp {
                Component::Normal(part) => parts.push(part.to_os_string()),
                _ => return None,
            }
        }
        (!parts.is_empty()).then_some(parts)
    }

    fn components_equal(a: Component<'_>, b: Component<'_>) -> bool {
        if cfg!(windows) {
            a.as_os_str()
                .to_string_lossy()
                .eq_ignore_ascii_case(&b.as_os_str().to_string_lossy())
        } else {
            a == b
        }
    }

    fn ensure_no_reparse_descendants(root: &Path, parts: &[OsString]) -> Result<()> {
        let mut cursor = root.to_path_buf();
        let last_idx = parts.len() - 1;
        for (idx, part) in parts.iter().enumerate() {
            cursor.push(part);
            let meta = fs::symlink_metadata(&cursor)?;
            if is_reparse_or_symlink(&meta) {
                return Err(UpdaterError::UnsafePath(format!(
                    "refusing symlink or reparse point inside install root: '{}'",
                    cursor.display()
                )));
            }
            if idx == last_idx {
                if !meta.file_type().is_file() {
                    return Err(UpdaterError::UnsafePath(format!(
                        "running updater image is not a regular file: '{}'",
                        cursor.display()
                    )));
                }
            } else if !meta.file_type().is_dir() {
                return Err(UpdaterError::UnsafePath(format!(
                    "install root path component is not a directory: '{}'",
                    cursor.display()
                )));
            }
        }
        Ok(())
    }

    fn version_from_subdir_name(rel: &str) -> Option<String> {
        let leaf = rel.rsplit('/').next().unwrap_or(rel);
        let ver = leaf.strip_prefix(VERSION_PINNED_SUBDIR_PREFIX)?;
        OtaVersion::is_valid(ver).then(|| ver.to_owned())
    }

    #[cfg(windows)]
    pub(super) fn resolve_user_private_temp_base(default_install: &Path) -> Result<PathBuf> {
        if let Some(local) = std::env::var_os("LOCALAPPDATA")
            && !local.is_empty()
        {
            let local_path = PathBuf::from(local);
            if local_path.is_absolute() {
                if let Ok(local_meta) = fs::symlink_metadata(&local_path)
                    && (is_reparse_or_symlink(&local_meta) || !local_meta.file_type().is_dir())
                {
                    return Err(UpdaterError::UnsafePath(format!(
                        "LOCALAPPDATA is not a real non-reparse directory: '{}'",
                        local_path.display()
                    )));
                }
                let candidate = local_path.join("Temp");
                match fs::symlink_metadata(&candidate) {
                    Ok(meta) => {
                        if is_reparse_or_symlink(&meta) || !meta.file_type().is_dir() {
                            return Err(UpdaterError::UnsafePath(format!(
                                "user temp directory is not a real non-reparse directory: '{}'",
                                candidate.display()
                            )));
                        }
                        if is_windows_system_temp(&candidate) {
                            return Err(UpdaterError::UnsafePath(format!(
                                "refusing shared system temp directory '{}'",
                                candidate.display()
                            )));
                        }
                        validate_temp_base(&candidate, default_install)?;
                        return Ok(candidate);
                    }
                    Err(err) if err.kind() == ErrorKind::NotFound => {}
                    Err(err) => return Err(UpdaterError::Io(err)),
                }
            }
        }

        let fallback = std::env::temp_dir();
        if is_windows_system_temp(&fallback) {
            return Err(UpdaterError::UnsafePath(format!(
                "refusing shared system temp directory '{}'",
                fallback.display()
            )));
        }
        validate_temp_base(&fallback, default_install)?;
        Ok(fallback)
    }

    #[cfg(windows)]
    fn is_windows_system_temp(path: &Path) -> bool {
        let cand_cmp = normalize_for_compare(path);
        for var in ["SystemRoot", "WINDIR"] {
            if let Some(root) = std::env::var_os(var)
                && !root.is_empty()
            {
                let sys_temp = normalize_for_compare(&PathBuf::from(root).join("Temp"));
                if paths_equal(&cand_cmp, &sys_temp) || is_strictly_inside(&sys_temp, &cand_cmp) {
                    return true;
                }
            }
        }
        let default_sys = normalize_for_compare(Path::new(r"C:\Windows\Temp"));
        paths_equal(&cand_cmp, &default_sys) || is_strictly_inside(&default_sys, &cand_cmp)
    }

    #[cfg(windows)]
    pub(super) fn spawn_and_wait(staged_exe: &Path, child_args: &[String]) -> Result<i32> {
        use std::process::{Command, Stdio};

        let status = Command::new(staged_exe)
            .args(child_args)
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .status()?;
        Ok(status.code().unwrap_or(1))
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::fs;
    use std::path::{Path, PathBuf};

    use super::staged::{HANDOFF_DIR_PREFIX, UPDATER_EXE_NAME, handoff_with, stage_verified_copy};
    use crate::cli::{CliCommand, ParsedCli};
    use crate::error::UpdaterError;
    use crate::hash::sha256_bytes;
    use crate::layout::ACTIVE_VERSION_POINTER_FILE;
    use crate::path_guard::is_strictly_inside;

    fn parsed_with(command: CliCommand) -> ParsedCli {
        ParsedCli {
            command,
            ..ParsedCli::default()
        }
    }

    fn write_fake_updater(path: &Path, contents: &[u8]) -> PathBuf {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create parent");
        }
        fs::write(path, contents).expect("write fake updater");
        path.to_path_buf()
    }

    #[test]
    fn handoff_only_current_install_mutations() {
        let root = tempfile::tempdir().expect("tempdir");
        let install_root = root.path().join("MyPowerTools");
        let temp_base = root.path().join("user-temp");
        fs::create_dir_all(&temp_base).expect("create temp base");

        let payload = b"mpt-updater-test-image-v1";
        let expected_sha = sha256_bytes(payload);
        let flat_exe = write_fake_updater(&install_root.join(UPDATER_EXE_NAME), payload);

        // Mutating CLI commands from the current flat install hand off, verify hash,
        // wait/return child code, and clean up the staged directory.
        let mutating_cases = [
            (
                vec!["apply".to_owned(), "--yes".to_owned()],
                parsed_with(CliCommand::Apply),
                0,
            ),
            (
                vec![
                    "install".to_owned(),
                    "--package-root".to_owned(),
                    "pkg".to_owned(),
                    "--version".to_owned(),
                    "1.2.3".to_owned(),
                    "--yes".to_owned(),
                ],
                parsed_with(CliCommand::Install),
                17,
            ),
            (
                vec!["repair".to_owned(), "paste-image".to_owned()],
                parsed_with(CliCommand::Repair {
                    package_id: "paste-image".to_owned(),
                }),
                0,
            ),
            (
                vec!["rollback".to_owned(), "paste-image".to_owned()],
                parsed_with(CliCommand::Rollback {
                    package_id: "paste-image".to_owned(),
                }),
                3,
            ),
        ];

        for (args, parsed, child_code) in mutating_cases {
            let mut observed_exe: Option<PathBuf> = None;
            let mut observed_args: Option<Vec<String>> = None;
            let mut observed_sha: Option<String> = None;
            let temp_touched = Cell::new(false);

            let result = handoff_with(
                &args,
                &parsed,
                &install_root,
                &flat_exe,
                |_| {
                    temp_touched.set(true);
                    Ok(temp_base.clone())
                },
                |staged_exe, child_args, sha| {
                    assert!(is_strictly_inside(&temp_base, staged_exe));
                    assert!(!is_strictly_inside(&install_root, staged_exe));
                    let parent_name = staged_exe
                        .parent()
                        .and_then(|p| p.file_name())
                        .and_then(|n| n.to_str())
                        .unwrap_or_default();
                    assert!(parent_name.starts_with(HANDOFF_DIR_PREFIX));
                    assert_eq!(fs::read(staged_exe).expect("read staged"), payload);
                    observed_exe = Some(staged_exe.to_path_buf());
                    observed_args = Some(child_args.to_vec());
                    observed_sha = Some(sha.to_owned());
                    Ok(child_code)
                },
            )
            .expect("handoff should succeed");

            assert!(temp_touched.get());
            assert_eq!(result, Some(child_code));
            assert_eq!(observed_sha.as_deref(), Some(expected_sha.as_str()));

            let mut expected_args = args.clone();
            expected_args.push("--bootstrapped".to_owned());
            assert_eq!(observed_args, Some(expected_args));

            let staged_path = observed_exe.expect("runner must have been called");
            assert!(!staged_path.exists());
            assert!(!staged_path.parent().expect("stage dir").exists());
        }

        // Non-mutating, dry-run, UI, and already-bootstrapped invocations never hand off.
        let non_handoff_commands = [
            parsed_with(CliCommand::Status),
            parsed_with(CliCommand::Check),
            parsed_with(CliCommand::Uninstall),
            parsed_with(CliCommand::Recover),
            parsed_with(CliCommand::Ui),
            parsed_with(CliCommand::Help),
            parsed_with(CliCommand::PackageHash {
                package_dir: root.path().join("pkg"),
            }),
            parsed_with(CliCommand::PackageSignLocal {
                package_dir: root.path().join("pkg"),
            }),
            parsed_with(CliCommand::PackageTrust {
                package_dir: root.path().join("pkg"),
                strict: true,
            }),
            ParsedCli {
                command: CliCommand::Apply,
                dry_run: true,
                ..ParsedCli::default()
            },
            ParsedCli {
                command: CliCommand::Install,
                dry_run: true,
                ..ParsedCli::default()
            },
            ParsedCli {
                command: CliCommand::Repair {
                    package_id: "paste-image".to_owned(),
                },
                dry_run: true,
                ..ParsedCli::default()
            },
            ParsedCli {
                command: CliCommand::Rollback {
                    package_id: "paste-image".to_owned(),
                },
                dry_run: true,
                ..ParsedCli::default()
            },
            ParsedCli {
                command: CliCommand::Apply,
                launch_ui: true,
                ..ParsedCli::default()
            },
            ParsedCli {
                command: CliCommand::Apply,
                bootstrapped: true,
                ..ParsedCli::default()
            },
        ];

        for parsed in non_handoff_commands {
            let called = Cell::new(false);
            let res = handoff_with(
                &["apply".to_owned()],
                &parsed,
                &install_root,
                &flat_exe,
                |_| {
                    called.set(true);
                    Ok(temp_base.clone())
                },
                |_, _, _| {
                    called.set(true);
                    Ok(0)
                },
            )
            .expect("non-handoff must return Ok(None)");
            assert_eq!(res, None);
            assert!(!called.get());
        }

        // Outside root (including forked temp copy), custom names, nested dirs, and relative
        // paths never hand off.
        let outside_exe = write_fake_updater(&temp_base.join(UPDATER_EXE_NAME), payload);
        let custom_exe = write_fake_updater(&install_root.join("mpt-updater-dev.exe"), payload);
        let nested_exe =
            write_fake_updater(&install_root.join("custom").join(UPDATER_EXE_NAME), payload);
        let apply = ParsedCli {
            command: CliCommand::Apply,
            explicit_yes: true,
            ..ParsedCli::default()
        };
        for (inst, exe) in [
            (install_root.as_path(), outside_exe.as_path()),
            (install_root.as_path(), custom_exe.as_path()),
            (install_root.as_path(), nested_exe.as_path()),
            (Path::new("MyPowerTools"), flat_exe.as_path()),
            (install_root.as_path(), Path::new(UPDATER_EXE_NAME)),
        ] {
            let called = Cell::new(false);
            let res = handoff_with(
                &["apply".to_owned(), "--yes".to_owned()],
                &apply,
                inst,
                exe,
                |_| {
                    called.set(true);
                    Ok(temp_base.clone())
                },
                |_, _, _| {
                    called.set(true);
                    Ok(0)
                },
            )
            .expect("non-matching image must return Ok(None)");
            assert_eq!(res, None);
            assert!(!called.get());
        }

        // Version-pinned layout without pointer: only the highest valid app-<x.y.z> hands off.
        let pinned_root = root.path().join("PinnedNoPointer");
        let old_pinned = write_fake_updater(
            &pinned_root.join("app-1.0.0").join(UPDATER_EXE_NAME),
            payload,
        );
        let cur_pinned = write_fake_updater(
            &pinned_root.join("app-1.2.0").join(UPDATER_EXE_NAME),
            payload,
        );
        assert_eq!(
            handoff_with(
                &["apply".to_owned(), "--yes".to_owned()],
                &apply,
                &pinned_root,
                &old_pinned,
                |_| Ok(temp_base.clone()),
                |_, _, _| panic!("stale pinned copy must not hand off"),
            )
            .expect("stale pinned"),
            None
        );
        assert_eq!(
            handoff_with(
                &["apply".to_owned(), "--yes".to_owned()],
                &apply,
                &pinned_root,
                &cur_pinned,
                |_| Ok(temp_base.clone()),
                |_, _, _| Ok(9),
            )
            .expect("current pinned"),
            Some(9)
        );

        // Version-pinned layout with active-version.json: only the pointed subdir hands off,
        // even if a flat copy or higher version subdir also exists.
        let pointed_root = root.path().join("PinnedWithPointer");
        let stale_flat = write_fake_updater(&pointed_root.join(UPDATER_EXE_NAME), payload);
        let pointed_exe = write_fake_updater(
            &pointed_root.join("app-1.1.0").join(UPDATER_EXE_NAME),
            payload,
        );
        let higher_inactive = write_fake_updater(
            &pointed_root.join("app-2.0.0").join(UPDATER_EXE_NAME),
            payload,
        );
        fs::write(
            pointed_root.join(ACTIVE_VERSION_POINTER_FILE),
            r#"{"appSubdir":"app-1.1.0","version":"1.1.0"}"#,
        )
        .expect("write pointer");

        for inactive in [&stale_flat, &higher_inactive] {
            assert_eq!(
                handoff_with(
                    &["apply".to_owned(), "--yes".to_owned()],
                    &apply,
                    &pointed_root,
                    inactive,
                    |_| Ok(temp_base.clone()),
                    |_, _, _| panic!("inactive updater must not hand off"),
                )
                .expect("inactive"),
                None
            );
        }
        assert_eq!(
            handoff_with(
                &["apply".to_owned(), "--yes".to_owned()],
                &apply,
                &pointed_root,
                &pointed_exe,
                |_| Ok(temp_base.clone()),
                |_, _, _| Ok(12),
            )
            .expect("active pointed"),
            Some(12)
        );
        assert_eq!(fs::read_dir(&temp_base).expect("read temp").count(), 1);
    }

    #[test]
    fn handoff_preserves_explicit_args_and_cleans_up_on_runner_error() {
        let root = tempfile::tempdir().expect("tempdir");
        let install_root = root.path().join("MyPowerTools");
        let temp_base = root.path().join("user-temp");
        fs::create_dir_all(&temp_base).expect("temp base");
        let exe = write_fake_updater(&install_root.join(UPDATER_EXE_NAME), b"image-bytes");

        let explicit_args = vec![
            "apply".to_owned(),
            "--install-root".to_owned(),
            install_root.display().to_string(),
            "--data-root".to_owned(),
            root.path().join("data").display().to_string(),
            "--state-root".to_owned(),
            root.path().join("state").display().to_string(),
            "--store-root".to_owned(),
            root.path().join("store").display().to_string(),
            "--feed".to_owned(),
            root.path()
                .join("channel-stable.json")
                .display()
                .to_string(),
            "--yes".to_owned(),
            "--force".to_owned(),
        ];
        let parsed = parsed_with(CliCommand::Apply);

        let mut captured_stage_dir: Option<PathBuf> = None;
        let err = handoff_with(
            &explicit_args,
            &parsed,
            &install_root,
            &exe,
            |_| Ok(temp_base.clone()),
            |staged_exe, child_args, _| {
                let mut expected = explicit_args.clone();
                expected.push("--bootstrapped".to_owned());
                assert_eq!(child_args, expected.as_slice());
                captured_stage_dir = staged_exe.parent().map(Path::to_path_buf);
                Err(UpdaterError::Io(std::io::Error::other(
                    "simulated spawn failure",
                )))
            },
        )
        .expect_err("runner error must propagate");
        assert!(matches!(err, UpdaterError::Io(_)));
        assert!(!captured_stage_dir.expect("stage dir").exists());

        // Consecutive staged copies use distinct unique directories (no overwrite).
        let (mut first, _) =
            stage_verified_copy(&exe, &install_root, &temp_base).expect("first stage");
        let (mut second, _) =
            stage_verified_copy(&exe, &install_root, &temp_base).expect("second stage");
        assert_ne!(first.exe, second.exe);
        assert!(first.exe.is_file());
        assert!(second.exe.is_file());
        first.cleanup();
        second.cleanup();
        assert!(!first.exe.exists());
        assert!(!second.exe.exists());
    }

    #[test]
    fn handoff_rejects_temp_inside_or_overlapping_install_root() {
        let root = tempfile::tempdir().expect("tempdir");
        let install_root = root.path().join("MyPowerTools");
        let nested_temp = install_root.join("tmp");
        fs::create_dir_all(&nested_temp).expect("nested temp");
        let exe = write_fake_updater(&install_root.join(UPDATER_EXE_NAME), b"image-bytes");

        assert!(matches!(
            stage_verified_copy(&exe, &install_root, &install_root),
            Err(UpdaterError::UnsafePath(_))
        ));
        assert!(matches!(
            stage_verified_copy(&exe, &install_root, &nested_temp),
            Err(UpdaterError::UnsafePath(_))
        ));
        assert!(matches!(
            stage_verified_copy(&exe, &install_root, root.path()),
            Err(UpdaterError::UnsafePath(_))
        ));
        assert!(matches!(
            stage_verified_copy(&exe, &install_root, Path::new("relative-temp")),
            Err(UpdaterError::UnsafePath(_))
        ));
    }

    #[test]
    fn handoff_rejects_bad_active_version_pointer_and_empty_image() {
        let root = tempfile::tempdir().expect("tempdir");
        let temp_base = root.path().join("user-temp");
        fs::create_dir_all(&temp_base).expect("temp base");
        let apply = parsed_with(CliCommand::Apply);

        for (idx, bad_pointer) in [
            r#"{"appSubdir":"../escape","version":"1.0.0"}"#,
            "{not-valid-json",
            r#"{"appSubdir":"app-1.0.0","version":"2.0.0"}"#,
            r#"{"appSubdir":"app-1.0.0","version":"invalid"}"#,
        ]
        .into_iter()
        .enumerate()
        {
            let install_root = root.path().join(format!("bad-{idx}"));
            let exe = write_fake_updater(
                &install_root.join("app-1.0.0").join(UPDATER_EXE_NAME),
                b"image-bytes",
            );
            fs::write(install_root.join(ACTIVE_VERSION_POINTER_FILE), bad_pointer)
                .expect("write bad pointer");
            let res = handoff_with(
                &["apply".to_owned()],
                &apply,
                &install_root,
                &exe,
                |_| Ok(temp_base.clone()),
                |_, _, _| Ok(0),
            );
            assert!(
                matches!(res, Err(UpdaterError::UnsafePath(_))),
                "expected UnsafePath for pointer {bad_pointer:?}, got {res:?}"
            );
        }

        let empty_install = root.path().join("EmptyImage");
        let empty_exe = write_fake_updater(&empty_install.join(UPDATER_EXE_NAME), b"");
        let res = handoff_with(
            &["apply".to_owned()],
            &apply,
            &empty_install,
            &empty_exe,
            |_| Ok(temp_base),
            |_, _, _| Ok(0),
        );
        assert!(matches!(res, Err(UpdaterError::IntegrityMismatch { .. })));
    }

    #[cfg(unix)]
    #[test]
    fn handoff_rejects_symlinks_and_sets_private_mode() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let root = tempfile::tempdir().expect("tempdir");
        let outside = tempfile::tempdir().expect("outside");
        let temp_base = root.path().join("user-temp");
        fs::create_dir_all(&temp_base).expect("temp base");
        let apply = parsed_with(CliCommand::Apply);

        let real_exe = write_fake_updater(&outside.path().join(UPDATER_EXE_NAME), b"real-image");

        // Symlinked exe inside install root.
        let sym_exe_install = root.path().join("SymExe");
        fs::create_dir_all(&sym_exe_install).expect("mkdir");
        let sym_exe = sym_exe_install.join(UPDATER_EXE_NAME);
        symlink(&real_exe, &sym_exe).expect("symlink exe");
        assert!(matches!(
            handoff_with(
                &["apply".to_owned()],
                &apply,
                &sym_exe_install,
                &sym_exe,
                |_| Ok(temp_base.clone()),
                |_, _, _| Ok(0),
            ),
            Err(UpdaterError::UnsafePath(_))
        ));

        // Symlinked active-version.json.
        let sym_ptr_install = root.path().join("SymPtr");
        let ptr_exe = write_fake_updater(
            &sym_ptr_install.join("app-1.0.0").join(UPDATER_EXE_NAME),
            b"image",
        );
        let outside_ptr = outside.path().join(ACTIVE_VERSION_POINTER_FILE);
        fs::write(
            &outside_ptr,
            r#"{"appSubdir":"app-1.0.0","version":"1.0.0"}"#,
        )
        .expect("write outside ptr");
        symlink(
            &outside_ptr,
            sym_ptr_install.join(ACTIVE_VERSION_POINTER_FILE),
        )
        .expect("symlink ptr");
        assert!(matches!(
            handoff_with(
                &["apply".to_owned()],
                &apply,
                &sym_ptr_install,
                &ptr_exe,
                |_| Ok(temp_base.clone()),
                |_, _, _| Ok(0),
            ),
            Err(UpdaterError::UnsafePath(_))
        ));

        // Symlinked version-pinned subdirectory.
        let sym_dir_install = root.path().join("SymSubdir");
        fs::create_dir_all(&sym_dir_install).expect("mkdir");
        let outside_sub = outside.path().join("app-1.0.0");
        let outside_sub_exe = write_fake_updater(&outside_sub.join(UPDATER_EXE_NAME), b"image");
        symlink(&outside_sub, sym_dir_install.join("app-1.0.0")).expect("symlink subdir");
        assert!(matches!(
            handoff_with(
                &["apply".to_owned()],
                &apply,
                &sym_dir_install,
                &sym_dir_install.join("app-1.0.0").join(UPDATER_EXE_NAME),
                |_| Ok(temp_base.clone()),
                |_, _, _| Ok(0),
            ),
            Err(UpdaterError::UnsafePath(_))
        ));
        assert!(outside_sub_exe.is_file());

        // Symlinked install root.
        let sym_root = root.path().join("SymRoot");
        let real_root = outside.path().join("RealInstall");
        let real_root_exe = write_fake_updater(&real_root.join(UPDATER_EXE_NAME), b"image");
        symlink(&real_root, &sym_root).expect("symlink root");
        assert!(matches!(
            handoff_with(
                &["apply".to_owned()],
                &apply,
                &sym_root,
                &real_root_exe,
                |_| Ok(temp_base.clone()),
                |_, _, _| Ok(0),
            ),
            Err(UpdaterError::UnsafePath(_))
        ));

        // Symlinked temp base.
        let sym_temp = root.path().join("SymTemp");
        symlink(&temp_base, &sym_temp).expect("symlink temp");
        assert!(matches!(
            stage_verified_copy(&real_root_exe, &real_root, &sym_temp),
            Err(UpdaterError::UnsafePath(_))
        ));

        // External symlink pointing into install root.
        let ext_sym = outside.path().join("ext-link").join(UPDATER_EXE_NAME);
        fs::create_dir_all(ext_sym.parent().expect("parent")).expect("mkdir");
        symlink(&real_root_exe, &ext_sym).expect("symlink ext");
        assert!(matches!(
            handoff_with(
                &["apply".to_owned()],
                &apply,
                &real_root,
                &ext_sym,
                |_| Ok(temp_base.clone()),
                |_, _, _| Ok(0),
            ),
            Err(UpdaterError::UnsafePath(_))
        ));

        // Valid staged copy on Unix gets owner-only 0o700 permissions on dir and file.
        let (mut guard, _) =
            stage_verified_copy(&real_root_exe, &real_root, &temp_base).expect("stage");
        let dir_mode = fs::metadata(guard.exe.parent().expect("dir"))
            .expect("dir meta")
            .permissions()
            .mode()
            & 0o777;
        let file_mode = fs::metadata(&guard.exe)
            .expect("file meta")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);
        assert_eq!(file_mode, 0o700);
        guard.cleanup();
    }
}
