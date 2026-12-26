//! Safe native Windows process reopen planner and controller for `mpt-updater`.
//!
//! Guarantees:
//! - Wraps `SystemProcessController` and records only target IDs actually stopped
//!   during this invocation; stale `reopen-plan.json` files on disk are never read.
//! - Relaunches only exact approved `MyPowerTools.exe` or `mpt-core.exe` binaries
//!   directly inside the verified Windows `LocalAppData` install root, pinned to
//!   the canonical `LocalAppData` data root via `--data-root`.
//! - Never launches foreign/custom executables, arbitrary arguments, injected
//!   environment overrides, symlink/reparse paths, or from an elevated context.
//! - Prefers relaunching `MyPowerTools.exe` (which starts `mpt-core.exe`) when the
//!   shell was stopped; otherwise relaunches only `mpt-core.exe` when core was
//!   stopped.
//! - Respects `--no-runtime-restart` and never launches on `Uninstall`, dry-run,
//!   `Check`, `Status`, or other non-install/update commands.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use crate::cli::ParsedCli;
use crate::consent::{CloseTarget, ProcessController, SystemProcessController};
use crate::error::Result;

#[derive(Debug, Default)]
struct StoppedRecord {
    install_root: Option<PathBuf>,
    ids: BTreeSet<String>,
}

/// `ProcessController` wrapper that tracks only targets actually stopped by this
/// updater invocation so the caller can safely restore previously active native
/// surfaces on success or clean rollback.
#[derive(Debug)]
pub(crate) struct ReopeningController {
    inner: SystemProcessController,
    stopped: Mutex<StoppedRecord>,
}

impl Default for ReopeningController {
    fn default() -> Self {
        Self::new()
    }
}

impl ReopeningController {
    pub(crate) fn new() -> Self {
        Self {
            inner: SystemProcessController,
            stopped: Mutex::new(StoppedRecord::default()),
        }
    }

    /// Restores previously stopped native Windows surfaces (`MyPowerTools.exe` or
    /// `mpt-core.exe`) when the command and verified canonical roots allow it.
    ///
    /// Drains the captured stopped state so repeated calls never double-launch.
    pub(crate) fn restore(
        &self,
        parsed: &ParsedCli,
        default_install: &Path,
        default_data: &Path,
    ) -> Result<()> {
        let stopped = {
            let mut guard = self.stopped.lock().unwrap_or_else(PoisonError::into_inner);
            std::mem::take(&mut *guard)
        };
        #[cfg(windows)]
        {
            restore_windows(parsed, default_install, default_data, &stopped)
        }
        #[cfg(not(windows))]
        {
            let _ = (parsed, default_install, default_data, stopped);
            Ok(())
        }
    }
}

impl ProcessController for ReopeningController {
    fn scan(&self, install_root: &Path, excluded_pids: &[u32]) -> Vec<CloseTarget> {
        self.inner.scan(install_root, excluded_pids)
    }

    fn stop(
        &self,
        install_root: &Path,
        targets: &[CloseTarget],
        excluded_pids: &[u32],
    ) -> Result<usize> {
        let (stop_res, captured) =
            stop_and_capture(&self.inner, install_root, targets, excluded_pids);
        let mut guard = self.stopped.lock().unwrap_or_else(PoisonError::into_inner);
        *guard = StoppedRecord {
            install_root: (!captured.is_empty()).then(|| install_root.to_path_buf()),
            ids: captured,
        };
        stop_res
    }
}

/// Captures only requested target IDs that were running before `stop` and are no
/// longer running after `stop`. Never guesses from prompt lists or disk state.
fn stop_and_capture(
    controller: &dyn ProcessController,
    install_root: &Path,
    targets: &[CloseTarget],
    excluded_pids: &[u32],
) -> (Result<usize>, BTreeSet<String>) {
    if targets.is_empty() {
        return (Ok(0), BTreeSet::new());
    }

    let requested_ids: BTreeSet<String> = targets
        .iter()
        .map(|target| target.id.trim().to_ascii_lowercase())
        .filter(|id| !id.is_empty())
        .collect();
    if requested_ids.is_empty() {
        return (Ok(0), BTreeSet::new());
    }

    let before_ids: BTreeSet<String> = controller
        .scan(install_root, excluded_pids)
        .into_iter()
        .map(|target| target.id.trim().to_ascii_lowercase())
        .filter(|id| requested_ids.contains(id))
        .collect();

    let stop_res = controller.stop(install_root, targets, excluded_pids);
    if before_ids.is_empty() || matches!(stop_res, Ok(0)) {
        return (stop_res, BTreeSet::new());
    }

    let still_running: BTreeSet<String> = controller
        .scan(install_root, excluded_pids)
        .into_iter()
        .map(|target| target.id.trim().to_ascii_lowercase())
        .collect();

    let stopped_ids: BTreeSet<String> = before_ids
        .into_iter()
        .filter(|id| !still_running.contains(id))
        .collect();

    (stop_res, stopped_ids)
}

#[cfg(windows)]
fn restore_windows(
    parsed: &ParsedCli,
    default_install: &Path,
    default_data: &Path,
    stopped: &StoppedRecord,
) -> Result<()> {
    if planner::select_target(parsed, &stopped.ids).is_none() || stopped.install_root.is_none() {
        return Ok(());
    }
    let known_local = win32::local_app_data_dir()?;
    let elevated = win32::is_current_process_elevated()?;
    let Some(plan) = planner::plan_reopen(
        parsed,
        default_install,
        default_data,
        Some(&known_local),
        stopped.install_root.as_deref(),
        &stopped.ids,
        elevated,
    )?
    else {
        return Ok(());
    };

    let mut cmd = planner::build_command(&plan, std::env::vars_os());
    let _child = cmd.spawn()?;
    Ok(())
}

#[cfg(any(windows, test))]
mod planner {
    use std::collections::BTreeSet;
    use std::ffi::{OsStr, OsString};
    use std::fs;
    use std::path::{Component, Path, PathBuf};
    use std::process::{Command, Stdio};

    use crate::cli::{CliCommand, ParsedCli};
    use crate::error::{Result, UpdaterError};
    use crate::path_guard::{paths_equal, validate_install_layout_paths};

    const SHELL_EXE_NAME: &str = "MyPowerTools.exe";
    const CORE_EXE_NAME: &str = "mpt-core.exe";
    const PRODUCT_DIR_NAME: &str = "MyPowerTools";
    const PROGRAMS_DIR_NAME: &str = "Programs";
    const OTA_STATE_DIR_NAME: &str = "ota-state";

    const ALLOWED_WINDOWS_ENV_VARS: &[&str] = &[
        "ALLUSERSPROFILE",
        "APPDATA",
        "COMMONPROGRAMFILES",
        "COMMONPROGRAMFILES(X86)",
        "COMMONPROGRAMW6432",
        "COMPUTERNAME",
        "COMSPEC",
        "HOME",
        "HOMEDRIVE",
        "HOMEPATH",
        "LOGONSERVER",
        "NUMBER_OF_PROCESSORS",
        "OS",
        "PATH",
        "PATHEXT",
        "PROCESSOR_ARCHITECTURE",
        "PROCESSOR_IDENTIFIER",
        "PROCESSOR_LEVEL",
        "PROCESSOR_REVISION",
        "PROGRAMDATA",
        "PROGRAMFILES",
        "PROGRAMFILES(X86)",
        "PROGRAMW6432",
        "PUBLIC",
        "SESSIONNAME",
        "SYSTEMDRIVE",
        "SYSTEMROOT",
        "TEMP",
        "TMP",
        "USERDOMAIN",
        "USERDOMAIN_ROAMINGPROFILE",
        "USERNAME",
        "USERPROFILE",
        "WINDIR",
    ];

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum ReopenTarget {
        Shell,
        Core,
    }

    impl ReopenTarget {
        pub(super) fn executable_name(self) -> &'static str {
            match self {
                Self::Shell => SHELL_EXE_NAME,
                Self::Core => CORE_EXE_NAME,
            }
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(super) struct ReopenCommand {
        pub(super) target: ReopenTarget,
        pub(super) executable: PathBuf,
        pub(super) data_root: PathBuf,
        pub(super) working_dir: PathBuf,
        pub(super) local_app_data: PathBuf,
        pub(super) args: Vec<OsString>,
    }

    pub(super) fn select_target(
        parsed: &ParsedCli,
        stopped_ids: &BTreeSet<String>,
    ) -> Option<ReopenTarget> {
        if !matches!(parsed.command, CliCommand::Apply | CliCommand::Install) {
            return None;
        }
        if parsed.no_runtime_restart || parsed.dry_run {
            return None;
        }
        let shell_stopped = stopped_ids
            .iter()
            .any(|id| id.eq_ignore_ascii_case("shell"));
        let core_stopped = stopped_ids.iter().any(|id| id.eq_ignore_ascii_case("core"));

        if shell_stopped && parsed.open_app {
            Some(ReopenTarget::Shell)
        } else if core_stopped && parsed.start_runner {
            Some(ReopenTarget::Core)
        } else {
            None
        }
    }

    /// Pure planner validating command eligibility, stopped surface selection,
    /// non-elevated execution, canonical local install/data roots, reparse-point
    /// absence across the entire chain, and exact approved binary identity.
    pub(super) fn plan_reopen(
        parsed: &ParsedCli,
        default_install: &Path,
        default_data: &Path,
        expected_local_app_data: Option<&Path>,
        stopped_install_root: Option<&Path>,
        stopped_ids: &BTreeSet<String>,
        is_elevated: bool,
    ) -> Result<Option<ReopenCommand>> {
        let Some(target) = select_target(parsed, stopped_ids) else {
            return Ok(None);
        };
        let Some(stopped_root) = stopped_install_root else {
            return Ok(None);
        };

        // Fail closed on traversal, UNC/device namespaces, relative paths, or any
        // symlink/reparse point before evaluating equality or touching targets.
        validate_local_abs_no_traversal(default_install, "default install root")?;
        validate_local_abs_no_traversal(default_data, "default data root")?;
        validate_local_abs_no_traversal(stopped_root, "stopped install root")?;
        ensure_no_reparse_in_chain(default_install)?;
        ensure_no_reparse_in_chain(default_data)?;
        ensure_no_reparse_in_chain(stopped_root)?;

        if let Some(root) = parsed.install_root.as_deref() {
            validate_local_abs_no_traversal(root, "install root")?;
            ensure_no_reparse_in_chain(root)?;
        }
        if let Some(data) = parsed.data_root.as_deref() {
            validate_local_abs_no_traversal(data, "data root")?;
            ensure_no_reparse_in_chain(data)?;
        }
        if let Some(state) = parsed.state_root.as_deref() {
            validate_local_abs_no_traversal(state, "state root")?;
            ensure_no_reparse_in_chain(state)?;
        }

        let verified_local_canon = if let Some(local) = expected_local_app_data {
            Some(verify_canonical_dir(local, "Windows LocalAppData root")?)
        } else {
            None
        };

        let default_install_exists = fs::symlink_metadata(default_install).is_ok();
        let default_data_exists = fs::symlink_metadata(default_data).is_ok();
        if !default_install_exists || !default_data_exists {
            if parsed
                .install_root
                .as_deref()
                .is_some_and(|p| !canonical_paths_equal(p, default_install))
                || parsed
                    .data_root
                    .as_deref()
                    .is_some_and(|p| !canonical_paths_equal(p, default_data))
                || !canonical_paths_equal(stopped_root, default_install)
            {
                return Ok(None);
            }
            if let Some(local_canon) = verified_local_canon.as_deref() {
                verify_matches_known_local(default_install, default_data, local_canon)?;
            }
            return Err(UpdaterError::NotFound(if !default_install_exists {
                default_install.to_path_buf()
            } else {
                default_data.to_path_buf()
            }));
        }

        validate_install_layout_paths(default_install, default_data, None)?;
        let install_canon = verify_canonical_dir(default_install, "default install root")?;
        let data_canon = verify_canonical_dir(default_data, "default data root")?;

        if let Some(local_canon) = verified_local_canon.as_deref() {
            verify_matches_known_local(&install_canon, &data_canon, local_canon)?;
        }

        if !verify_existing_dir_equals(stopped_root, &install_canon, "stopped install root")? {
            return Ok(None);
        }
        if let Some(root) = parsed.install_root.as_deref()
            && !verify_existing_dir_equals(root, &install_canon, "install root")?
        {
            return Ok(None);
        }
        if let Some(data) = parsed.data_root.as_deref()
            && !verify_existing_dir_equals(data, &data_canon, "data root")?
        {
            return Ok(None);
        }
        if let Some(state) = parsed.state_root.as_deref() {
            if !verify_optional_state_root(state, &data_canon)? {
                return Ok(None);
            }
        } else {
            ensure_no_reparse_in_chain(&data_canon.join(OTA_STATE_DIR_NAME))?;
        }

        if is_elevated {
            return Err(UpdaterError::UnsafePath(
                "refusing to relaunch MyPowerTools from an elevated process context".to_owned(),
            ));
        }

        let exe_canon = verify_approved_executable(&install_canon, target)?;
        let executable = strip_verbatim_disk_prefix(&exe_canon);
        let data_root = strip_verbatim_disk_prefix(&data_canon);
        let working_dir = strip_verbatim_disk_prefix(&install_canon);
        let local_app_data = verified_local_canon
            .as_deref()
            .map(strip_verbatim_disk_prefix)
            .or_else(|| data_root.parent().map(Path::to_path_buf))
            .ok_or_else(|| {
                UpdaterError::UnsafePath(format!(
                    "data root has no parent directory: '{}'",
                    data_root.display()
                ))
            })?;
        let args = vec![
            OsString::from("--data-root"),
            data_root.clone().into_os_string(),
        ];

        Ok(Some(ReopenCommand {
            target,
            executable,
            data_root,
            working_dir,
            local_app_data,
            args,
        }))
    }

    pub(super) fn filtered_windows_env(
        source: impl IntoIterator<Item = (OsString, OsString)>,
        canonical_local_app_data: &Path,
    ) -> Vec<(OsString, OsString)> {
        let mut out = Vec::new();
        for (key, value) in source {
            let Some(key_str) = key.to_str() else {
                continue;
            };
            let upper = key_str.to_ascii_uppercase();
            if upper == "LOCALAPPDATA" {
                continue;
            }
            if ALLOWED_WINDOWS_ENV_VARS.contains(&upper.as_str()) {
                out.push((key, value));
            }
        }
        out.push((
            OsString::from("LOCALAPPDATA"),
            canonical_local_app_data.as_os_str().to_os_string(),
        ));
        out
    }

    pub(super) fn build_command(
        plan: &ReopenCommand,
        env_source: impl IntoIterator<Item = (OsString, OsString)>,
    ) -> Command {
        let mut cmd = Command::new(&plan.executable);
        cmd.args(&plan.args);
        cmd.current_dir(&plan.working_dir);
        cmd.stdin(Stdio::null());
        cmd.stdout(Stdio::null());
        cmd.stderr(Stdio::null());
        cmd.env_clear();
        for (key, value) in filtered_windows_env(env_source, &plan.local_app_data) {
            cmd.env(key, value);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
            cmd.creation_flags(CREATE_NEW_PROCESS_GROUP);
        }
        cmd
    }

    fn verify_matches_known_local(
        install_path: &Path,
        data_path: &Path,
        local_canon: &Path,
    ) -> Result<()> {
        let expected_install = local_canon.join(PROGRAMS_DIR_NAME).join(PRODUCT_DIR_NAME);
        let expected_data = local_canon.join(PRODUCT_DIR_NAME);
        if !canonical_paths_equal(install_path, &expected_install)
            || !canonical_paths_equal(data_path, &expected_data)
        {
            return Err(UpdaterError::UnsafePath(
                "refusing to relaunch outside the verified Windows LocalAppData install/data roots"
                    .to_owned(),
            ));
        }
        Ok(())
    }

    fn verify_approved_executable(install_canon: &Path, target: ReopenTarget) -> Result<PathBuf> {
        let exe_name = target.executable_name();
        let candidate = install_canon.join(exe_name);
        let meta = match fs::symlink_metadata(&candidate) {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Err(UpdaterError::NotFound(candidate));
            }
            Err(err) => return Err(UpdaterError::Io(err)),
        };
        if is_reparse_metadata(&meta) || !meta.is_file() {
            return Err(UpdaterError::UnsafePath(format!(
                "approved executable must be a regular non-reparse file: '{}'",
                candidate.display()
            )));
        }
        let exe_canon = fs::canonicalize(&candidate)?;
        let canon_meta = fs::symlink_metadata(&exe_canon)?;
        if is_reparse_metadata(&canon_meta) || !canon_meta.is_file() {
            return Err(UpdaterError::UnsafePath(format!(
                "canonical executable must be a regular non-reparse file: '{}'",
                exe_canon.display()
            )));
        }
        let parent_ok = exe_canon
            .parent()
            .is_some_and(|parent| canonical_paths_equal(parent, install_canon));
        let name_ok = exe_canon
            .file_name()
            .is_some_and(|name| names_equal(name, exe_name));
        if !parent_ok || !name_ok {
            return Err(UpdaterError::UnsafePath(format!(
                "canonical executable '{}' escaped approved path '{}'",
                exe_canon.display(),
                candidate.display()
            )));
        }
        Ok(exe_canon)
    }

    fn validate_local_abs_no_traversal(path: &Path, label: &str) -> Result<()> {
        if path.as_os_str().is_empty() {
            return Err(UpdaterError::UnsafePath(format!(
                "{label} must not be empty"
            )));
        }
        if !path.is_absolute() {
            return Err(UpdaterError::UnsafePath(format!(
                "{label} must be an absolute local path: '{}'",
                path.display()
            )));
        }
        if has_disallowed_prefix(path) {
            return Err(UpdaterError::UnsafePath(format!(
                "{label} must be a local drive path (UNC/device paths rejected): '{}'",
                path.display()
            )));
        }
        if path
            .components()
            .any(|component| matches!(component, Component::ParentDir))
        {
            return Err(UpdaterError::UnsafePath(format!(
                "{label} must not contain parent directory traversal: '{}'",
                path.display()
            )));
        }
        Ok(())
    }

    fn ensure_no_reparse_in_chain(path: &Path) -> Result<()> {
        let mut cursor = PathBuf::new();
        for component in path.components() {
            match component {
                Component::Prefix(prefix) => cursor.push(prefix.as_os_str()),
                Component::RootDir => cursor.push(component.as_os_str()),
                Component::CurDir => {}
                Component::ParentDir => {
                    return Err(UpdaterError::UnsafePath(format!(
                        "parent directory traversal is forbidden: '{}'",
                        path.display()
                    )));
                }
                Component::Normal(part) => {
                    cursor.push(part);
                    match fs::symlink_metadata(&cursor) {
                        Ok(meta) => {
                            if is_reparse_metadata(&meta) {
                                return Err(UpdaterError::UnsafePath(format!(
                                    "symlink or reparse point is forbidden: '{}'",
                                    cursor.display()
                                )));
                            }
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                            return Ok(());
                        }
                        Err(err) => return Err(UpdaterError::Io(err)),
                    }
                }
            }
        }
        Ok(())
    }

    fn verify_canonical_dir(path: &Path, label: &str) -> Result<PathBuf> {
        validate_local_abs_no_traversal(path, label)?;
        ensure_no_reparse_in_chain(path)?;
        let meta = match fs::symlink_metadata(path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Err(UpdaterError::NotFound(path.to_path_buf()));
            }
            Err(err) => return Err(UpdaterError::Io(err)),
        };
        if is_reparse_metadata(&meta) || !meta.is_dir() {
            return Err(UpdaterError::UnsafePath(format!(
                "{label} must be a regular non-reparse directory: '{}'",
                path.display()
            )));
        }
        Ok(fs::canonicalize(path)?)
    }

    fn verify_existing_dir_equals(path: &Path, expected_canon: &Path, label: &str) -> Result<bool> {
        match fs::symlink_metadata(path) {
            Ok(meta) => {
                if is_reparse_metadata(&meta) || !meta.is_dir() {
                    return Err(UpdaterError::UnsafePath(format!(
                        "{label} must be a regular non-reparse directory: '{}'",
                        path.display()
                    )));
                }
                let canon = fs::canonicalize(path)?;
                Ok(canonical_paths_equal(&canon, expected_canon))
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(UpdaterError::Io(err)),
        }
    }

    fn verify_optional_state_root(state_root: &Path, data_canon: &Path) -> Result<bool> {
        let expected = data_canon.join(OTA_STATE_DIR_NAME);
        match fs::symlink_metadata(state_root) {
            Ok(meta) => {
                if is_reparse_metadata(&meta) || !meta.is_dir() {
                    return Err(UpdaterError::UnsafePath(format!(
                        "state root must be a regular non-reparse directory: '{}'",
                        state_root.display()
                    )));
                }
                let canon = fs::canonicalize(state_root)?;
                Ok(canonical_paths_equal(&canon, &expected))
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                let Some(leaf) = state_root.file_name() else {
                    return Ok(false);
                };
                if !names_equal(leaf, OTA_STATE_DIR_NAME) {
                    return Ok(false);
                }
                let Some(parent) = state_root.parent() else {
                    return Ok(false);
                };
                if !parent.is_dir() {
                    return Ok(false);
                }
                let parent_canon = fs::canonicalize(parent)?;
                Ok(canonical_paths_equal(&parent_canon, data_canon))
            }
            Err(err) => Err(UpdaterError::Io(err)),
        }
    }

    fn has_disallowed_prefix(path: &Path) -> bool {
        #[cfg(windows)]
        {
            use std::path::Prefix;
            path.components().any(|component| match component {
                Component::Prefix(prefix) => {
                    !matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
                }
                _ => false,
            })
        }
        #[cfg(not(windows))]
        {
            let _ = path;
            false
        }
    }

    fn is_reparse_metadata(meta: &fs::Metadata) -> bool {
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

    fn canonical_paths_equal(left: &Path, right: &Path) -> bool {
        let l = strip_verbatim_disk_prefix(left);
        let r = strip_verbatim_disk_prefix(right);
        paths_equal(&l, &r)
    }

    fn names_equal(actual: &OsStr, expected: &str) -> bool {
        #[cfg(windows)]
        {
            actual
                .to_str()
                .is_some_and(|s| s.eq_ignore_ascii_case(expected))
        }
        #[cfg(not(windows))]
        {
            actual == OsStr::new(expected)
        }
    }

    pub(super) fn strip_verbatim_disk_prefix(path: &Path) -> PathBuf {
        #[cfg(windows)]
        {
            use std::os::windows::ffi::{OsStrExt, OsStringExt};
            let units: Vec<u16> = path.as_os_str().encode_wide().collect();
            if units.len() >= 7
                && units[0] == u16::from(b'\\')
                && units[1] == u16::from(b'\\')
                && units[2] == u16::from(b'?')
                && units[3] == u16::from(b'\\')
                && u8::try_from(units[4]).is_ok_and(|b| b.is_ascii_alphabetic())
                && units[5] == u16::from(b':')
                && units[6] == u16::from(b'\\')
            {
                return PathBuf::from(OsString::from_wide(&units[4..]));
            }
        }
        path.to_path_buf()
    }
}

#[cfg(windows)]
mod win32 {
    use std::ffi::{OsString, c_void};
    use std::os::windows::ffi::OsStringExt;
    use std::path::PathBuf;

    use crate::error::{Result, UpdaterError};

    type Handle = *mut c_void;

    const TOKEN_QUERY: u32 = 0x0008;
    const TOKEN_ELEVATION_CLASS: i32 = 20;
    const KF_FLAG_DONT_VERIFY: u32 = 0x0000_4000;
    const MAX_KNOWN_FOLDER_CHARS: usize = 32_768;

    #[repr(C)]
    struct Guid {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }

    // FOLDERID_LocalAppData: {F1B32785-6FBA-4FCF-9D55-7B8E7F157091}
    const FOLDERID_LOCAL_APP_DATA: Guid = Guid {
        data1: 0xF1B3_2785,
        data2: 0x6FBA,
        data3: 0x4FCF,
        data4: [0x9D, 0x55, 0x7B, 0x8E, 0x7F, 0x15, 0x70, 0x91],
    };

    #[repr(C)]
    struct TokenElevation {
        token_is_elevated: u32,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> Handle;
        fn CloseHandle(h_object: Handle) -> i32;
    }

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn OpenProcessToken(
            process_handle: Handle,
            desired_access: u32,
            token_handle: *mut Handle,
        ) -> i32;
        fn GetTokenInformation(
            token_handle: Handle,
            token_information_class: i32,
            token_information: *mut c_void,
            token_information_length: u32,
            return_length: *mut u32,
        ) -> i32;
    }

    #[link(name = "shell32")]
    unsafe extern "system" {
        fn SHGetKnownFolderPath(
            rfid: *const Guid,
            dw_flags: u32,
            h_token: Handle,
            ppsz_path: *mut *mut u16,
        ) -> i32;
    }

    #[link(name = "ole32")]
    unsafe extern "system" {
        fn CoTaskMemFree(pv: *mut c_void);
    }

    struct OwnedHandle(Handle);

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` is an exclusively owned token handle.
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    struct CoTaskWideStr(*mut u16);

    impl Drop for CoTaskWideStr {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` was allocated by `SHGetKnownFolderPath` via COM allocator.
                unsafe {
                    CoTaskMemFree(self.0.cast::<c_void>());
                }
            }
        }
    }

    pub(super) fn is_current_process_elevated() -> Result<bool> {
        let mut raw_token: Handle = std::ptr::null_mut();
        // SAFETY: `GetCurrentProcess` returns a pseudo-handle valid for this process;
        // `raw_token` receives the opened handle on success.
        let opened = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw_token) };
        if opened == 0 || raw_token.is_null() {
            return Err(UpdaterError::UnsafePath(
                "unable to verify process elevation state (OpenProcessToken failed)".to_owned(),
            ));
        }
        let token = OwnedHandle(raw_token);

        let mut elevation = TokenElevation {
            token_is_elevated: 0,
        };
        let mut ret_len: u32 = 0;
        // SAFETY: `TOKEN_ELEVATION_CLASS` (20) matches `TokenElevation` layout.
        let ok = unsafe {
            GetTokenInformation(
                token.0,
                TOKEN_ELEVATION_CLASS,
                (&mut elevation as *mut TokenElevation).cast::<c_void>(),
                std::mem::size_of::<TokenElevation>() as u32,
                &mut ret_len,
            )
        };
        if ok == 0 || ret_len != std::mem::size_of::<TokenElevation>() as u32 {
            return Err(UpdaterError::UnsafePath(
                "unable to verify process elevation state (GetTokenInformation failed)".to_owned(),
            ));
        }
        Ok(elevation.token_is_elevated != 0)
    }

    pub(super) fn local_app_data_dir() -> Result<PathBuf> {
        let mut raw_ptr: *mut u16 = std::ptr::null_mut();
        // SAFETY: `FOLDERID_LOCAL_APP_DATA` is a valid static GUID; `raw_ptr` receives
        // a COM-allocated NUL-terminated UTF-16 string freed by `CoTaskWideStr`.
        let hr = unsafe {
            SHGetKnownFolderPath(
                &FOLDERID_LOCAL_APP_DATA,
                KF_FLAG_DONT_VERIFY,
                std::ptr::null_mut(),
                &mut raw_ptr,
            )
        };
        let _guard = CoTaskWideStr(raw_ptr);
        if hr != 0 || raw_ptr.is_null() {
            return Err(UpdaterError::UnsafePath(format!(
                "unable to resolve Windows LocalAppData known folder (hr=0x{hr:08x})"
            )));
        }
        let mut len = 0usize;
        // SAFETY: `raw_ptr` is NUL-terminated UTF-16 returned by `SHGetKnownFolderPath`.
        while len < MAX_KNOWN_FOLDER_CHARS && unsafe { *raw_ptr.add(len) } != 0 {
            len += 1;
        }
        if len == 0 || len == MAX_KNOWN_FOLDER_CHARS {
            return Err(UpdaterError::UnsafePath(
                "resolved Windows LocalAppData path is empty or invalid".to_owned(),
            ));
        }
        // SAFETY: Verified non-null and NUL-terminated within `len` elements.
        let slice = unsafe { std::slice::from_raw_parts(raw_ptr, len) };
        Ok(PathBuf::from(OsString::from_wide(slice)))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeSet, VecDeque};
    use std::ffi::OsString;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;

    use super::planner::{
        ReopenTarget, build_command, filtered_windows_env, plan_reopen, strip_verbatim_disk_prefix,
    };
    use super::{ReopeningController, stop_and_capture};
    use crate::cli::{CliCommand, ParsedCli};
    use crate::consent::{CloseTarget, ProcessController, write_reopen_plan};
    use crate::error::{Result, UpdaterError};

    struct Fixture {
        _tmp: tempfile::TempDir,
        local: PathBuf,
        install: PathBuf,
        data: PathBuf,
    }

    impl Fixture {
        fn new(with_shell: bool, with_core: bool) -> Self {
            let tmp = tempfile::tempdir().expect("tempdir");
            let local = strip_verbatim_disk_prefix(&fs::canonicalize(tmp.path()).expect("canon"));
            let install = local.join("Programs").join("MyPowerTools");
            let data = local.join("MyPowerTools");
            fs::create_dir_all(&install).expect("install dir");
            fs::create_dir_all(&data).expect("data dir");
            if with_shell {
                fs::write(install.join("MyPowerTools.exe"), b"shell-bin").expect("shell exe");
            }
            if with_core {
                fs::write(install.join("mpt-core.exe"), b"core-bin").expect("core exe");
            }
            fs::write(install.join("evil.exe"), b"foreign-bin").expect("foreign exe");
            Self {
                _tmp: tmp,
                local,
                install,
                data,
            }
        }
    }

    struct FakeController {
        scans: Mutex<VecDeque<Vec<CloseTarget>>>,
        stop_result: Mutex<Option<Result<usize>>>,
    }

    impl FakeController {
        fn new(scans: Vec<Vec<CloseTarget>>, stop_result: Result<usize>) -> Self {
            Self {
                scans: Mutex::new(scans.into_iter().collect()),
                stop_result: Mutex::new(Some(stop_result)),
            }
        }
    }

    impl ProcessController for FakeController {
        fn scan(&self, _install_root: &Path, _excluded_pids: &[u32]) -> Vec<CloseTarget> {
            self.scans
                .lock()
                .expect("scans")
                .pop_front()
                .unwrap_or_default()
        }

        fn stop(
            &self,
            _install_root: &Path,
            _targets: &[CloseTarget],
            _excluded_pids: &[u32],
        ) -> Result<usize> {
            self.stop_result
                .lock()
                .expect("stop_result")
                .take()
                .unwrap_or(Ok(0))
        }
    }

    fn target(id: &str) -> CloseTarget {
        CloseTarget {
            id: id.to_owned(),
            display_name: id.to_owned(),
        }
    }

    fn apply_cli() -> ParsedCli {
        ParsedCli {
            command: CliCommand::Apply,
            ..ParsedCli::default()
        }
    }

    #[test]
    fn restore_only_previously_running_native_surfaces() {
        let fx = Fixture::new(true, true);
        let parsed = apply_cli();
        let expected_args = vec![
            OsString::from("--data-root"),
            fx.data.clone().into_os_string(),
        ];

        // Even with a stale disk reopen plan listing shell+core, nothing stopped
        // during this call means nothing is relaunched.
        let state_root = fx.data.join("ota-state");
        write_reopen_plan(&state_root, &[target("shell"), target("core")]).expect("stale plan");
        let empty = BTreeSet::new();
        assert_eq!(
            plan_reopen(
                &parsed,
                &fx.install,
                &fx.data,
                Some(&fx.local),
                Some(&fx.install),
                &empty,
                false,
            )
            .expect("empty plan"),
            None
        );

        // Prompt includes injected "shell" even when only core was running:
        // capture records only "core", so only mpt-core.exe is relaunched.
        let core_only = FakeController::new(vec![vec![target("core")], vec![]], Ok(1));
        let (res, captured) = stop_and_capture(
            &core_only,
            &fx.install,
            &[target("shell"), target("core")],
            &[],
        );
        assert_eq!(res.expect("stop ok"), 1);
        assert_eq!(captured, BTreeSet::from(["core".to_owned()]));
        let core_plan = plan_reopen(
            &parsed,
            &fx.install,
            &fx.data,
            Some(&fx.local),
            Some(&fx.install),
            &captured,
            false,
        )
        .expect("core plan")
        .expect("core command");
        assert_eq!(core_plan.target, ReopenTarget::Core);
        assert_eq!(core_plan.executable, fx.install.join("mpt-core.exe"));
        assert_eq!(core_plan.args, expected_args);
        assert_eq!(core_plan.working_dir, fx.install);

        // Both shell and core were running and stopped: relaunch only shell (starts core).
        let both = FakeController::new(vec![vec![target("SHELL"), target("Core")], vec![]], Ok(2));
        let (res, captured) =
            stop_and_capture(&both, &fx.install, &[target("shell"), target("core")], &[]);
        assert_eq!(res.expect("stop ok"), 2);
        assert_eq!(
            captured,
            BTreeSet::from(["shell".to_owned(), "core".to_owned()])
        );
        let shell_plan = plan_reopen(
            &parsed,
            &fx.install,
            &fx.data,
            Some(&fx.local),
            Some(&fx.install),
            &captured,
            false,
        )
        .expect("shell plan")
        .expect("shell command");
        assert_eq!(shell_plan.target, ReopenTarget::Shell);
        assert_eq!(shell_plan.executable, fx.install.join("MyPowerTools.exe"));
        assert_eq!(shell_plan.args, expected_args);

        // Only shell was running.
        let shell_only = FakeController::new(vec![vec![target("shell")], vec![]], Ok(1));
        let (res, captured) = stop_and_capture(&shell_only, &fx.install, &[target("shell")], &[]);
        assert_eq!(res.expect("stop ok"), 1);
        let shell_plan = plan_reopen(
            &parsed,
            &fx.install,
            &fx.data,
            Some(&fx.local),
            Some(&fx.install),
            &captured,
            false,
        )
        .expect("shell plan")
        .expect("shell command");
        assert_eq!(shell_plan.target, ReopenTarget::Shell);

        // Non-surface helpers never trigger relaunch.
        let helpers = FakeController::new(
            vec![
                vec![
                    target("adb"),
                    target("broker"),
                    target("runner"),
                    target("other:evil"),
                ],
                vec![],
            ],
            Ok(4),
        );
        let (res, captured) = stop_and_capture(
            &helpers,
            &fx.install,
            &[
                target("shell"),
                target("adb"),
                target("broker"),
                target("runner"),
                target("other:evil"),
            ],
            &[],
        );
        assert_eq!(res.expect("stop ok"), 4);
        assert_eq!(
            plan_reopen(
                &parsed,
                &fx.install,
                &fx.data,
                Some(&fx.local),
                Some(&fx.install),
                &captured,
                false,
            )
            .expect("helpers plan"),
            None
        );

        // If stop reported 0 processes stopped, nothing is captured even if scan listed shell.
        let zero_stopped = FakeController::new(vec![vec![target("shell")]], Ok(0));
        let (res, captured) = stop_and_capture(&zero_stopped, &fx.install, &[target("shell")], &[]);
        assert_eq!(res.expect("stop ok"), 0);
        assert!(captured.is_empty());

        // Targets not in the approved stop list or still running after stop are excluded.
        let partial = FakeController::new(
            vec![
                vec![target("shell"), target("core"), target("broker")],
                vec![target("broker")],
            ],
            Err(UpdaterError::ProcessStopFailed(
                "broker survived".to_owned(),
            )),
        );
        let (res, captured) = stop_and_capture(
            &partial,
            &fx.install,
            &[target("shell"), target("broker")],
            &[],
        );
        assert!(matches!(res, Err(UpdaterError::ProcessStopFailed(_))));
        assert_eq!(captured, BTreeSet::from(["shell".to_owned()]));

        // Flag combinations when suppressing shell or core.
        let both_ids = BTreeSet::from(["shell".to_owned(), "core".to_owned()]);
        let mut no_open = apply_cli();
        no_open.open_app = false;
        assert_eq!(
            plan_reopen(
                &no_open,
                &fx.install,
                &fx.data,
                Some(&fx.local),
                Some(&fx.install),
                &both_ids,
                false,
            )
            .expect("no open app fallback")
            .map(|p| p.target),
            Some(ReopenTarget::Core)
        );
        let shell_ids = BTreeSet::from(["shell".to_owned()]);
        assert_eq!(
            plan_reopen(
                &no_open,
                &fx.install,
                &fx.data,
                Some(&fx.local),
                Some(&fx.install),
                &shell_ids,
                false,
            )
            .expect("no open app shell only"),
            None
        );
        let core_ids = BTreeSet::from(["core".to_owned()]);
        let mut no_runner = apply_cli();
        no_runner.start_runner = false;
        assert_eq!(
            plan_reopen(
                &no_runner,
                &fx.install,
                &fx.data,
                Some(&fx.local),
                Some(&fx.install),
                &core_ids,
                false,
            )
            .expect("no start runner core only"),
            None
        );
        assert_eq!(
            plan_reopen(
                &no_runner,
                &fx.install,
                &fx.data,
                Some(&fx.local),
                Some(&fx.install),
                &shell_ids,
                false,
            )
            .expect("no start runner shell still opens")
            .map(|p| p.target),
            Some(ReopenTarget::Shell)
        );

        // Fresh ReopeningController with no stopped targets is always a safe no-op.
        let controller = ReopeningController::new();
        assert_eq!(
            controller.stop(&fx.install, &[], &[]).expect("empty stop"),
            0
        );
        controller
            .restore(&parsed, &fx.install, &fx.data)
            .expect("noop restore");
    }

    #[test]
    fn rejects_disallowed_commands_and_flags() {
        let fx = Fixture::new(true, true);
        let stopped = BTreeSet::from(["shell".to_owned(), "core".to_owned()]);

        for cmd in [
            CliCommand::Status,
            CliCommand::Check,
            CliCommand::Uninstall,
            CliCommand::Recover,
            CliCommand::Rollback {
                package_id: "paste-image".to_owned(),
            },
            CliCommand::Repair {
                package_id: "paste-image".to_owned(),
            },
            CliCommand::PackageHash {
                package_dir: fx.data.clone(),
            },
            CliCommand::PackageSignLocal {
                package_dir: fx.data.clone(),
            },
            CliCommand::PackageTrust {
                package_dir: fx.data.clone(),
                strict: true,
            },
            CliCommand::Ui,
            CliCommand::Help,
        ] {
            let parsed = ParsedCli {
                command: cmd,
                ..ParsedCli::default()
            };
            assert_eq!(
                plan_reopen(
                    &parsed,
                    &fx.install,
                    &fx.data,
                    Some(&fx.local),
                    Some(&fx.install),
                    &stopped,
                    false,
                )
                .expect("disallowed command ok"),
                None
            );
        }

        for cmd in [CliCommand::Apply, CliCommand::Install] {
            let mut no_restart = ParsedCli {
                command: cmd.clone(),
                ..ParsedCli::default()
            };
            no_restart.no_runtime_restart = true;
            assert_eq!(
                plan_reopen(
                    &no_restart,
                    &fx.install,
                    &fx.data,
                    Some(&fx.local),
                    Some(&fx.install),
                    &stopped,
                    false,
                )
                .expect("no-runtime-restart ok"),
                None
            );

            let mut dry_run = ParsedCli {
                command: cmd,
                ..ParsedCli::default()
            };
            dry_run.dry_run = true;
            assert_eq!(
                plan_reopen(
                    &dry_run,
                    &fx.install,
                    &fx.data,
                    Some(&fx.local),
                    Some(&fx.install),
                    &stopped,
                    false,
                )
                .expect("dry-run ok"),
                None
            );
        }
    }

    #[test]
    fn rejects_foreign_roots_missing_exe_traversal_and_elevation() {
        let fx = Fixture::new(true, true);
        let other_tmp = tempfile::tempdir().expect("other tempdir");
        let other_local =
            strip_verbatim_disk_prefix(&fs::canonicalize(other_tmp.path()).expect("other canon"));
        let other_install = other_local.join("Programs").join("MyPowerTools");
        let other_data = other_local.join("MyPowerTools");
        fs::create_dir_all(&other_install).expect("other install");
        fs::create_dir_all(&other_data).expect("other data");
        fs::write(other_install.join("MyPowerTools.exe"), b"other").expect("other exe");

        let parsed = apply_cli();
        let shell_stopped = BTreeSet::from(["shell".to_owned()]);

        // Elevated context is always refused.
        assert!(matches!(
            plan_reopen(
                &parsed,
                &fx.install,
                &fx.data,
                Some(&fx.local),
                Some(&fx.install),
                &shell_stopped,
                true,
            ),
            Err(UpdaterError::UnsafePath(_))
        ));

        // Spoofed default install or data outside verified LocalAppData is refused.
        assert!(matches!(
            plan_reopen(
                &parsed,
                &other_install,
                &fx.data,
                Some(&fx.local),
                Some(&other_install),
                &shell_stopped,
                false,
            ),
            Err(UpdaterError::UnsafePath(_))
        ));
        assert!(matches!(
            plan_reopen(
                &parsed,
                &fx.install,
                &other_data,
                Some(&fx.local),
                Some(&fx.install),
                &shell_stopped,
                false,
            ),
            Err(UpdaterError::UnsafePath(_))
        ));

        // Custom CLI roots and mismatched stopped install root are skipped without launching.
        let mut custom_install = apply_cli();
        custom_install.install_root = Some(other_install.clone());
        assert_eq!(
            plan_reopen(
                &custom_install,
                &fx.install,
                &fx.data,
                Some(&fx.local),
                Some(&fx.install),
                &shell_stopped,
                false,
            )
            .expect("custom install skip"),
            None
        );

        let mut custom_data = apply_cli();
        custom_data.data_root = Some(other_data.clone());
        assert_eq!(
            plan_reopen(
                &custom_data,
                &fx.install,
                &fx.data,
                Some(&fx.local),
                Some(&fx.install),
                &shell_stopped,
                false,
            )
            .expect("custom data skip"),
            None
        );

        let mut custom_state = apply_cli();
        custom_state.state_root = Some(other_data.join("ota-state"));
        assert_eq!(
            plan_reopen(
                &custom_state,
                &fx.install,
                &fx.data,
                Some(&fx.local),
                Some(&fx.install),
                &shell_stopped,
                false,
            )
            .expect("custom state skip"),
            None
        );

        // Missing canonical ota-state directory under default data root is accepted.
        let mut canonical_state = apply_cli();
        canonical_state.state_root = Some(fx.data.join("ota-state"));
        assert!(
            plan_reopen(
                &canonical_state,
                &fx.install,
                &fx.data,
                Some(&fx.local),
                Some(&fx.install),
                &shell_stopped,
                false,
            )
            .expect("canonical state ok")
            .is_some()
        );

        assert_eq!(
            plan_reopen(
                &parsed,
                &fx.install,
                &fx.data,
                Some(&fx.local),
                Some(&other_install),
                &shell_stopped,
                false,
            )
            .expect("stopped root mismatch skip"),
            None
        );
        assert_eq!(
            plan_reopen(
                &parsed,
                &fx.install,
                &fx.data,
                Some(&fx.local),
                None,
                &shell_stopped,
                false,
            )
            .expect("missing stopped root skip"),
            None
        );

        // Parent traversal and relative paths are rejected.
        let mut traversal = apply_cli();
        traversal.install_root = Some(
            fx.local
                .join("Programs")
                .join("..")
                .join("Programs")
                .join("MyPowerTools"),
        );
        assert!(matches!(
            plan_reopen(
                &traversal,
                &fx.install,
                &fx.data,
                Some(&fx.local),
                Some(&fx.install),
                &shell_stopped,
                false,
            ),
            Err(UpdaterError::UnsafePath(_))
        ));
        assert!(matches!(
            plan_reopen(
                &parsed,
                Path::new("relative/MyPowerTools"),
                &fx.data,
                Some(&fx.local),
                Some(&fx.install),
                &shell_stopped,
                false,
            ),
            Err(UpdaterError::UnsafePath(_))
        ));

        // Missing MyPowerTools.exe fails with NotFound rather than falling back to mpt-core.exe
        // or a nested subdirectory copy.
        let fx_no_shell = Fixture::new(false, true);
        let nested = fx_no_shell.install.join("sub");
        fs::create_dir_all(&nested).expect("nested dir");
        fs::write(nested.join("MyPowerTools.exe"), b"nested-shell").expect("nested exe");
        assert!(matches!(
            plan_reopen(
                &parsed,
                &fx_no_shell.install,
                &fx_no_shell.data,
                Some(&fx_no_shell.local),
                Some(&fx_no_shell.install),
                &shell_stopped,
                false,
            ),
            Err(UpdaterError::NotFound(_))
        ));
    }

    #[test]
    fn strips_injected_env_and_pins_canonical_local_app_data() {
        let fx = Fixture::new(true, true);
        let parsed = apply_cli();
        let stopped = BTreeSet::from(["shell".to_owned()]);
        let plan = plan_reopen(
            &parsed,
            &fx.install,
            &fx.data,
            Some(&fx.local),
            Some(&fx.install),
            &stopped,
            false,
        )
        .expect("plan")
        .expect("command");

        let source = vec![
            (
                OsString::from("MPT_DATA_ROOT"),
                OsString::from("/evil/data"),
            ),
            (
                OsString::from("MPT_HOSTCONTROL_ENDPOINT"),
                OsString::from("evil"),
            ),
            (
                OsString::from("MPT_ENDPOINT_ADDRESS"),
                OsString::from("evil"),
            ),
            (
                OsString::from("MPT_SERVICE_MANAGER_ENDPOINT"),
                OsString::from("evil"),
            ),
            (OsString::from("MPT_RUST_DEV"), OsString::from("1")),
            (
                OsString::from("DOTNET_ROOT"),
                OsString::from("/evil/dotnet"),
            ),
            (OsString::from("RUST_LOG"), OsString::from("trace")),
            (
                OsString::from("LOCALAPPDATA"),
                OsString::from("/evil/local"),
            ),
            (
                OsString::from("localappdata"),
                OsString::from("/evil/local2"),
            ),
            (OsString::from("SystemRoot"), OsString::from(r"C:\Windows")),
            (
                OsString::from("PATH"),
                OsString::from(r"C:\Windows\System32"),
            ),
        ];

        let env = filtered_windows_env(source.clone(), &plan.local_app_data);
        let keys: Vec<String> = env
            .iter()
            .map(|(k, _)| k.to_string_lossy().to_ascii_uppercase())
            .collect();
        assert!(!keys.iter().any(|k| k.starts_with("MPT_")));
        assert!(!keys.contains(&"DOTNET_ROOT".to_owned()));
        assert!(!keys.contains(&"RUST_LOG".to_owned()));
        assert!(keys.contains(&"SYSTEMROOT".to_owned()));
        assert!(keys.contains(&"PATH".to_owned()));
        let local_entries: Vec<&OsString> = env
            .iter()
            .filter(|(k, _)| k.to_string_lossy().eq_ignore_ascii_case("LOCALAPPDATA"))
            .map(|(_, v)| v)
            .collect();
        let expected_local = plan.local_app_data.as_os_str().to_os_string();
        assert_eq!(local_entries, vec![&expected_local]);

        let cmd = build_command(&plan, source);
        assert_eq!(Path::new(cmd.get_program()), plan.executable.as_path());
        assert_eq!(cmd.get_current_dir(), Some(plan.working_dir.as_path()));
        let argv: Vec<OsString> = cmd.get_args().map(OsString::from).collect();
        assert_eq!(
            argv,
            vec![
                OsString::from("--data-root"),
                fx.data.clone().into_os_string(),
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_roots_and_executables() {
        use std::os::unix::fs::symlink;

        let parsed = apply_cli();
        let shell_stopped = BTreeSet::from(["shell".to_owned()]);

        // Symlinked executable is rejected.
        let fx_exe = Fixture::new(false, true);
        let real_exe = fx_exe.local.join("real-shell.exe");
        fs::write(&real_exe, b"shell-bin").expect("real exe");
        symlink(&real_exe, fx_exe.install.join("MyPowerTools.exe")).expect("exe symlink");
        assert!(matches!(
            plan_reopen(
                &parsed,
                &fx_exe.install,
                &fx_exe.data,
                Some(&fx_exe.local),
                Some(&fx_exe.install),
                &shell_stopped,
                false,
            ),
            Err(UpdaterError::UnsafePath(_))
        ));

        // Symlinked Programs ancestor directory is rejected.
        let fx_anc = Fixture::new(true, true);
        let real_programs = fx_anc.local.join("RealPrograms");
        fs::rename(fx_anc.local.join("Programs"), &real_programs).expect("move programs");
        symlink(&real_programs, fx_anc.local.join("Programs")).expect("programs symlink");
        assert!(matches!(
            plan_reopen(
                &parsed,
                &fx_anc.install,
                &fx_anc.data,
                Some(&fx_anc.local),
                Some(&fx_anc.install),
                &shell_stopped,
                false,
            ),
            Err(UpdaterError::UnsafePath(_))
        ));

        // Symlinked data root is rejected.
        let fx_data = Fixture::new(true, true);
        let real_data = fx_data.local.join("RealData");
        fs::rename(&fx_data.data, &real_data).expect("move data");
        symlink(&real_data, &fx_data.data).expect("data symlink");
        assert!(matches!(
            plan_reopen(
                &parsed,
                &fx_data.install,
                &fx_data.data,
                Some(&fx_data.local),
                Some(&fx_data.install),
                &shell_stopped,
                false,
            ),
            Err(UpdaterError::UnsafePath(_))
        ));

        // Symlinked parsed.install_root pointing at default_install is rejected.
        let fx_cli = Fixture::new(true, true);
        let link_install = fx_cli.local.join("LinkInstall");
        symlink(&fx_cli.install, &link_install).expect("install symlink");
        let mut with_link = apply_cli();
        with_link.install_root = Some(link_install);
        assert!(matches!(
            plan_reopen(
                &with_link,
                &fx_cli.install,
                &fx_cli.data,
                Some(&fx_cli.local),
                Some(&fx_cli.install),
                &shell_stopped,
                false,
            ),
            Err(UpdaterError::UnsafePath(_))
        ));

        // Dangling symlink at default ota-state is rejected.
        let fx_state = Fixture::new(true, true);
        symlink(
            fx_state.local.join("missing-target"),
            fx_state.data.join("ota-state"),
        )
        .expect("state symlink");
        assert!(matches!(
            plan_reopen(
                &parsed,
                &fx_state.install,
                &fx_state.data,
                Some(&fx_state.local),
                Some(&fx_state.install),
                &shell_stopped,
                false,
            ),
            Err(UpdaterError::UnsafePath(_))
        ));
    }
}
