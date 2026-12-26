use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::error::{Result, UpdaterError};
use crate::path_guard::is_strictly_inside;
use crate::transaction::atomic_write_json;

pub const REOPEN_PLAN_FILE_NAME: &str = "reopen-plan.json";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CloseTarget {
    pub id: String,
    pub display_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReopenPlan {
    pub schema_version: u32,
    pub targets: Vec<CloseTarget>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsentPrompt {
    pub title: String,
    pub intro: String,
    pub targets: Vec<CloseTarget>,
    pub footnote: String,
    pub confirm_label: String,
}

impl ConsentPrompt {
    pub fn has_targets(&self) -> bool {
        !self.targets.is_empty()
    }
}

/// Builds a user consent prompt matching `OtaApplyConsent.Create`.
pub fn build_consent_prompt(
    has_dev_overlay: bool,
    targets: Vec<CloseTarget>,
    include_current_shell: bool,
) -> ConsentPrompt {
    let mut map: BTreeMap<String, CloseTarget> = BTreeMap::new();
    for target in targets {
        map.entry(target.id.to_ascii_lowercase()).or_insert(target);
    }
    if include_current_shell {
        map.entry("shell".to_owned())
            .or_insert_with(|| CloseTarget {
                id: "shell".to_owned(),
                display_name: "MyPowerTools".to_owned(),
            });
    }

    let mut deduped: Vec<CloseTarget> = map.into_values().collect();
    deduped.sort_by(|a, b| {
        a.display_name
            .to_ascii_lowercase()
            .cmp(&b.display_name.to_ascii_lowercase())
    });

    let has_targets = !deduped.is_empty();
    let title = if has_targets {
        "需要关闭以下正在运行的程序"
    } else {
        "可以开始更新"
    }
    .to_owned();
    let intro = if has_targets {
        "以下程序正在使用需要更新的文件。更新器将关闭它们，并在完成后重新打开。"
    } else {
        "没有检测到正在使用安装文件的程序，可以直接开始更新。"
    }
    .to_owned();
    let footnote = if has_dev_overlay {
        "当前是开发覆盖，升级后不会自动加回本地 Debug。"
    } else {
        ""
    }
    .to_owned();
    let confirm_label = if has_targets {
        "关闭并开始升级"
    } else {
        "开始升级"
    }
    .to_owned();

    ConsentPrompt {
        title,
        intro,
        targets: deduped,
        footnote,
        confirm_label,
    }
}

/// Classifies a running process against an install root. Covers both legacy .NET
/// binaries and the Rust-native layout (`MyPowerTools.exe`, `mpt-core.exe`, `mpt.exe`,
/// `mpt-broker.exe`, `mpt-remap.exe`, `mpt-transfer-mcp.exe`, `mpt-web.exe`,
/// optional `mpt-capture.exe`), including version-pinned subdirectories such as
/// `app-0.1.0\`. The updater binary itself (`mpt-updater.exe`) is never classified
/// as a close target. Pure function so it can be unit tested deterministically.
pub fn classify_close_target(
    process_name: &str,
    executable_path: &str,
    command_line: &str,
    install_root: &Path,
) -> Option<CloseTarget> {
    let name = process_name.trim();
    let name_lower = name.to_ascii_lowercase();
    let name_stem = name_lower.strip_suffix(".exe").unwrap_or(&name_lower);
    let exe_norm = executable_path.to_ascii_lowercase().replace('/', "\\");
    let exe_lower = exe_norm.strip_prefix("\\\\?\\").unwrap_or(&exe_norm);
    let cmd_lower = command_line.to_ascii_lowercase().replace('/', "\\");
    let root_norm = install_root
        .to_string_lossy()
        .trim_end_matches(['\\', '/'])
        .replace('/', "\\");
    let root_stripped = root_norm.strip_prefix("\\\\?\\").unwrap_or(&root_norm);
    let root_lower = root_stripped.to_ascii_lowercase();
    let prefix_lower = if root_lower.is_empty() {
        String::new()
    } else {
        format!("{root_lower}\\")
    };

    if name_stem == "adb" || exe_lower.ends_with("\\adb.exe") {
        return Some(CloseTarget {
            id: "adb".to_owned(),
            display_name: "Android Debug Bridge (adb)".to_owned(),
        });
    }

    let inside_install = (!executable_path.is_empty()
        && is_strictly_inside(install_root, Path::new(executable_path)))
        || (!prefix_lower.is_empty() && exe_lower.starts_with(&prefix_lower))
        || (!root_lower.is_empty() && exe_lower == root_lower);
    let cmd_uses_install = !prefix_lower.is_empty() && cmd_lower.contains(&prefix_lower);

    // Never prompt to close or kill the updater itself; UpdateLock coordinates concurrency.
    if name_stem == "mpt-updater" || (inside_install && exe_lower.ends_with("\\mpt-updater.exe")) {
        return None;
    }

    if name_stem == "mypowertools.shell.avalonia"
        || (inside_install && exe_lower.ends_with("\\mypowertools.exe"))
    {
        return Some(CloseTarget {
            id: "shell".to_owned(),
            display_name: "MyPowerTools".to_owned(),
        });
    }

    if name_stem == "mpt-core" || (inside_install && exe_lower.ends_with("\\mpt-core.exe")) {
        return Some(CloseTarget {
            id: "core".to_owned(),
            display_name: "MyPowerTools Core (mpt-core)".to_owned(),
        });
    }

    if name_stem == "mypowertools.runner" {
        return Some(CloseTarget {
            id: "runner".to_owned(),
            display_name: "MyPowerTools Runner".to_owned(),
        });
    }

    if name_stem == "mypowertools.servicemanager" {
        return Some(CloseTarget {
            id: "service-manager".to_owned(),
            display_name: "MyPowerTools Service Manager".to_owned(),
        });
    }

    if (name_stem == "mpt-broker" || name_stem == "mypowertools.elevatedbroker") && inside_install {
        return Some(CloseTarget {
            id: "broker".to_owned(),
            display_name: "MyPowerTools Broker".to_owned(),
        });
    }

    if (name_stem == "mpt-remap" || name_stem == "mypowertools.inputremaphost") && inside_install {
        return Some(CloseTarget {
            id: "remap".to_owned(),
            display_name: "MyPowerTools Input Remap".to_owned(),
        });
    }

    if (name_stem == "mpt-transfer-mcp" || exe_lower.ends_with("\\mpt-transfer-mcp.exe"))
        && inside_install
    {
        return Some(CloseTarget {
            id: "transfer-mcp".to_owned(),
            display_name: "MyPowerTools Transfer MCP".to_owned(),
        });
    }

    if (name_stem == "mpt-web" || exe_lower.ends_with("\\mpt-web.exe")) && inside_install {
        return Some(CloseTarget {
            id: "web".to_owned(),
            display_name: "MyPowerTools Web Host".to_owned(),
        });
    }

    if (name_stem == "mpt-capture" || exe_lower.ends_with("\\mpt-capture.exe")) && inside_install {
        return Some(CloseTarget {
            id: "capture".to_owned(),
            display_name: "MyPowerTools Capture (mpt-capture)".to_owned(),
        });
    }

    if (name_stem == "mpt" || name_stem == "mypowertools.cli") && inside_install {
        return Some(CloseTarget {
            id: "cli".to_owned(),
            display_name: "MyPowerTools CLI".to_owned(),
        });
    }

    if inside_install || cmd_uses_install {
        for (needles, id, label) in [
            (
                &["ddns.ps1", "\\ddns.service\\"][..],
                "ddns",
                "MyPowerTools DDNS",
            ),
            (&["adb-forwarder"][..], "adb-forwarder", "ADB Forwarder"),
            (
                &["smartbird", "thermostat"][..],
                "smartbird",
                "SmartBird 恒温器",
            ),
            (&["energy-server", "energyserver"][..], "energy", "电量服务"),
            (&["doubao"][..], "doubao", "豆包计算机使用"),
            (&["screenease"][..], "screenease", "ScreenEase"),
            (
                &["remote-notifications", "\\notifyapp"][..],
                "notifications",
                "远程通知",
            ),
        ] {
            if needles
                .iter()
                .any(|n| cmd_lower.contains(n) || exe_lower.contains(n))
            {
                return Some(CloseTarget {
                    id: id.to_owned(),
                    display_name: label.to_owned(),
                });
            }
        }
    }

    if inside_install {
        let label = if name.is_empty() {
            Path::new(executable_path)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default()
        } else {
            name.to_owned()
        };
        if !label.is_empty() {
            return Some(CloseTarget {
                id: format!("other:{name_stem}"),
                display_name: label,
            });
        }
    }

    if cmd_uses_install {
        let label = if name.is_empty() {
            "占用安装目录的程序".to_owned()
        } else {
            name.to_owned()
        };
        return Some(CloseTarget {
            id: format!("host:{name_stem}"),
            display_name: label,
        });
    }

    None
}

/// Atomically writes `ota-state/reopen-plan.json`.
pub fn write_reopen_plan(state_root: &Path, targets: &[CloseTarget]) -> Result<()> {
    let plan = ReopenPlan {
        schema_version: 1,
        targets: targets.to_vec(),
    };
    atomic_write_json(&state_root.join(REOPEN_PLAN_FILE_NAME), &plan)
}

/// Reads `ota-state/reopen-plan.json` if present.
pub fn read_reopen_plan(state_root: &Path) -> Result<Option<ReopenPlan>> {
    let path = state_root.join(REOPEN_PLAN_FILE_NAME);
    if !path.is_file() {
        return Ok(None);
    }
    let bytes = std::fs::read(&path)?;
    let plan: ReopenPlan = serde_json::from_slice(&bytes)?;
    Ok(Some(plan))
}

/// Resolves user consent before closing processes or mutating an installation.
/// Fails closed when non-interactive without `--yes`, or when the user does not
/// answer `y` / `yes`.
pub fn resolve_consent<F>(
    explicit_yes: bool,
    prompt: &ConsentPrompt,
    is_interactive: bool,
    read_answer: F,
) -> Result<()>
where
    F: FnOnce() -> Result<String>,
{
    if explicit_yes {
        return Ok(());
    }
    if !is_interactive {
        return Err(UpdaterError::ConsentDeclined(format!(
            "{} — pass --yes to confirm in non-interactive mode",
            prompt.title
        )));
    }
    let answer = read_answer()?;
    let normalized = answer.trim();
    if normalized.eq_ignore_ascii_case("y") || normalized.eq_ignore_ascii_case("yes") {
        Ok(())
    } else {
        Err(UpdaterError::ConsentDeclined(
            "user declined update".to_owned(),
        ))
    }
}

/// Merges two lists of `CloseTarget`s, deduplicating case-insensitively by `id`
/// and sorting by display name for stable UI/prompt ordering.
pub fn merge_close_targets(
    primary: Vec<CloseTarget>,
    secondary: Vec<CloseTarget>,
) -> Vec<CloseTarget> {
    let mut map: BTreeMap<String, CloseTarget> = BTreeMap::new();
    for target in primary.into_iter().chain(secondary) {
        map.entry(target.id.to_ascii_lowercase()).or_insert(target);
    }
    let mut merged: Vec<CloseTarget> = map.into_values().collect();
    merged.sort_by(|a, b| {
        a.display_name
            .to_ascii_lowercase()
            .cmp(&b.display_name.to_ascii_lowercase())
    });
    merged
}

/// Returns targets present in `current` whose IDs were not present in `approved`.
pub fn find_unapproved_targets(
    approved: &[CloseTarget],
    current: &[CloseTarget],
) -> Vec<CloseTarget> {
    let approved_ids: BTreeSet<String> =
        approved.iter().map(|t| t.id.to_ascii_lowercase()).collect();
    current
        .iter()
        .filter(|t| !approved_ids.contains(&t.id.to_ascii_lowercase()))
        .cloned()
        .collect()
}

/// Abstraction over process scanning and consented shutdown so unit tests stay
/// deterministic and never touch unrelated host processes.
pub trait ProcessController: Send + Sync {
    fn scan(&self, install_root: &Path, excluded_pids: &[u32]) -> Vec<CloseTarget>;
    fn stop(
        &self,
        install_root: &Path,
        targets: &[CloseTarget],
        excluded_pids: &[u32],
    ) -> Result<usize>;
}

/// No-op controller used by offline unit tests and non-Windows defaults.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopProcessController;

impl ProcessController for NoopProcessController {
    fn scan(&self, _install_root: &Path, _excluded_pids: &[u32]) -> Vec<CloseTarget> {
        Vec::new()
    }

    fn stop(
        &self,
        _install_root: &Path,
        _targets: &[CloseTarget],
        _excluded_pids: &[u32],
    ) -> Result<usize> {
        Ok(0)
    }
}

/// Real OS process scanner/stopper (Win32 implementation on Windows; no-op elsewhere).
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemProcessController;

impl ProcessController for SystemProcessController {
    fn scan(&self, install_root: &Path, excluded_pids: &[u32]) -> Vec<CloseTarget> {
        scan_close_targets(install_root, excluded_pids)
    }

    fn stop(
        &self,
        install_root: &Path,
        targets: &[CloseTarget],
        excluded_pids: &[u32],
    ) -> Result<usize> {
        stop_close_targets(install_root, targets, excluded_pids)
    }
}

/// Exact owned executable relative paths (lowercased, `\`-separated) permitted for
/// strict live Windows process scanning and shutdown inside an approved app root or
/// active version-pinned subdirectory.
///
/// Explicitly excludes `mpt-updater.exe` (never terminate the updater itself),
/// `mpt-maintenance.exe` (setup/maintenance helper), `adb.exe`, terminals, editors,
/// arbitrary command-line substrings, and unknown executables.
#[cfg(any(windows, test))]
const OWNED_NATIVE_WINDOWS_EXECUTABLES: &[(&str, &str, &str)] = &[
    ("mypowertools.exe", "shell", "MyPowerTools"),
    ("mpt-core.exe", "core", "MyPowerTools Core (mpt-core)"),
    ("mpt.exe", "cli", "MyPowerTools CLI"),
    ("mpt-broker.exe", "broker", "MyPowerTools Broker"),
    ("mpt-remap.exe", "remap", "MyPowerTools Input Remap"),
    (
        "mpt-transfer-mcp.exe",
        "transfer-mcp",
        "MyPowerTools Transfer MCP",
    ),
    ("mpt-web.exe", "web", "MyPowerTools Web Host"),
    (
        "mpt-capture.exe",
        "capture",
        "MyPowerTools Capture (mpt-capture)",
    ),
];

/// Exact known legacy .NET executable relative paths (lowercased, `\`-separated)
/// matching `WINDOWS_LEGACY_DOTNET_MARKERS` and `ElevatedWinSpaceShiftRemapperController`.
#[cfg(any(windows, test))]
const OWNED_LEGACY_WINDOWS_EXECUTABLES: &[(&str, &str, &str)] = &[
    (
        "shell\\mypowertools.shell.avalonia.exe",
        "shell",
        "MyPowerTools",
    ),
    (
        "runner\\mypowertools.runner.exe",
        "runner",
        "MyPowerTools Runner",
    ),
    ("cli\\mypowertools.cli.exe", "cli", "MyPowerTools CLI"),
    (
        "servicemanager\\mypowertools.servicemanager.exe",
        "service-manager",
        "MyPowerTools Service Manager",
    ),
    (
        "broker\\mypowertools.elevatedbroker.exe",
        "broker",
        "MyPowerTools Broker",
    ),
    (
        "inputremap\\mypowertools.inputremaphost.exe",
        "remap",
        "MyPowerTools Input Remap",
    ),
];

#[cfg(any(windows, test))]
fn is_drive_abs_prefix(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'\\'
}

#[cfg(any(windows, test))]
fn is_valid_windows_segment(seg: &str) -> bool {
    !seg.is_empty()
        && seg != "."
        && seg != ".."
        && !seg.ends_with(' ')
        && !seg.ends_with('.')
        && !seg
            .chars()
            .any(|c| matches!(c, '<' | '>' | '"' | '|' | '?' | '*' | ':'))
}

#[cfg(any(windows, test))]
fn normalize_windows_abs_path(raw: &str) -> Option<String> {
    if raw.is_empty() || raw.bytes().any(|b| b < 0x20) {
        return None;
    }
    let replaced = raw.replace('/', "\\");
    let trimmed = replaced.trim_end_matches('\\');
    if trimmed.is_empty() {
        return None;
    }

    let unprefixed = if let Some(rest) = trimmed.strip_prefix("\\\\?\\") {
        if rest
            .as_bytes()
            .get(..4)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"unc\\"))
        {
            format!("\\\\{}", &rest[4..])
        } else if is_drive_abs_prefix(rest) {
            rest.to_owned()
        } else {
            return None;
        }
    } else {
        trimmed.to_owned()
    };

    // Reject device namespaces such as `\\.\pipe\...`.
    if unprefixed.starts_with("\\\\.\\") {
        return None;
    }

    let (prefix, tail) = if is_drive_abs_prefix(&unprefixed) {
        let drive = unprefixed[..1].to_ascii_lowercase();
        (format!("{drive}:\\"), &unprefixed[3..])
    } else if let Some(unc) = unprefixed.strip_prefix("\\\\") {
        let mut parts = unc.split('\\');
        let server = parts.next()?;
        let share = parts.next()?;
        if !is_valid_windows_segment(server) || !is_valid_windows_segment(share) {
            return None;
        }
        let rest_start = server.len() + 1 + share.len();
        if rest_start >= unc.len() {
            // Reject bare UNC share roots (`\\server\share`).
            return None;
        }
        let prefix = format!(
            "\\\\{}\\{}\\",
            server.to_ascii_lowercase(),
            share.to_ascii_lowercase()
        );
        (prefix, &unc[rest_start + 1..])
    } else {
        return None;
    };

    if tail.is_empty() {
        // Reject bare drive roots (`C:\`).
        return None;
    }

    let mut clean_segments = Vec::new();
    for seg in tail.split('\\') {
        if !is_valid_windows_segment(seg) {
            return None;
        }
        clean_segments.push(seg.to_ascii_lowercase());
    }
    if clean_segments.is_empty() {
        return None;
    }

    Some(format!("{prefix}{}", clean_segments.join("\\")))
}

/// Matches an executable path strictly by exact normalized path equality against the
/// known owned native and legacy executables directly under `approved_roots` (the
/// approved app root and, when present, the active version-pinned subdirectory).
///
/// Returns `(CloseTarget, matched_root_index, matched_relative_path)` so live callers
/// can verify the on-disk path contains no symlinks/reparse points under the matched root.
#[cfg(any(windows, test))]
fn match_owned_executable_in_roots(
    executable_path: &str,
    approved_roots: &[&str],
) -> Option<(CloseTarget, usize, &'static str)> {
    if executable_path.ends_with(['\\', '/']) {
        return None;
    }
    let exe_norm = normalize_windows_abs_path(executable_path)?;

    for (idx, root_raw) in approved_roots.iter().enumerate() {
        let Some(root_norm) = normalize_windows_abs_path(root_raw) else {
            continue;
        };
        let Some(rel) = exe_norm
            .strip_prefix(&root_norm)
            .and_then(|rest| rest.strip_prefix('\\'))
        else {
            continue;
        };

        for &(expected_rel, id, display_name) in OWNED_NATIVE_WINDOWS_EXECUTABLES
            .iter()
            .chain(OWNED_LEGACY_WINDOWS_EXECUTABLES.iter())
        {
            if rel == expected_rel {
                return Some((
                    CloseTarget {
                        id: id.to_owned(),
                        display_name: display_name.to_owned(),
                    },
                    idx,
                    expected_rel,
                ));
            }
        }
    }

    None
}

#[cfg(any(windows, test))]
fn classify_owned_close_target(
    executable_path: &str,
    approved_roots: &[&str],
) -> Option<CloseTarget> {
    match_owned_executable_in_roots(executable_path, approved_roots).map(|(target, _, _)| target)
}

#[cfg(any(windows, test))]
#[allow(clippy::too_many_arguments)]
fn identity_matches_for_forced_stop(
    pid: u32,
    expected_creation_time: Option<u64>,
    actual_creation_time: Option<u64>,
    actual_exe_path: &str,
    expected_target_id: &str,
    approved_roots: &[&str],
    allowed_ids: &BTreeSet<String>,
    excluded: &BTreeSet<u32>,
) -> bool {
    if excluded.contains(&pid) {
        return false;
    }
    let Some(expected_ct) = expected_creation_time else {
        return false;
    };
    if actual_creation_time != Some(expected_ct) {
        return false;
    }
    let Some(rechecked) = classify_owned_close_target(actual_exe_path, approved_roots) else {
        return false;
    };
    rechecked.id.eq_ignore_ascii_case(expected_target_id)
        && allowed_ids.contains(&rechecked.id.to_ascii_lowercase())
}

/// Scans running processes whose exact executable path matches a known owned native
/// or legacy binary inside `install_root` or its active version-pinned subdirectory.
/// Always excludes the current process ID and any IDs in `excluded_pids`.
pub fn scan_close_targets(install_root: &Path, excluded_pids: &[u32]) -> Vec<CloseTarget> {
    #[cfg(windows)]
    {
        windows_proc::scan_targets(install_root, excluded_pids)
    }
    #[cfg(not(windows))]
    {
        let _ = (install_root, excluded_pids);
        Vec::new()
    }
}

/// Stops only owned processes whose exact executable path matches a known owned native
/// or legacy binary inside `install_root` or its active version-pinned subdirectory,
/// whose target ID is in `targets`, and whose PID is neither the current process nor
/// listed in `excluded_pids`.
///
/// Sends graceful window close messages first, revalidates process identity (creation
/// time and exact image path on the open handle) before any `TerminateProcess`, and
/// verifies no matching process remains alive. Never elevates privileges.
pub fn stop_close_targets(
    install_root: &Path,
    targets: &[CloseTarget],
    excluded_pids: &[u32],
) -> Result<usize> {
    #[cfg(windows)]
    {
        windows_proc::stop_targets(install_root, targets, excluded_pids)
    }
    #[cfg(not(windows))]
    {
        let _ = (install_root, targets, excluded_pids);
        Ok(0)
    }
}

#[cfg(windows)]
mod windows_proc {
    use std::collections::{BTreeMap, BTreeSet};
    use std::ffi::c_void;
    use std::path::{Path, PathBuf};
    use std::thread;
    use std::time::{Duration, Instant};

    use super::{
        CloseTarget, identity_matches_for_forced_stop, match_owned_executable_in_roots,
        merge_close_targets, normalize_windows_abs_path,
    };
    use crate::error::{Result, UpdaterError};
    use crate::layout::resolve_version_pinned_subdir;
    use crate::path_guard::is_symlink_entry;

    type Handle = *mut c_void;

    const INVALID_HANDLE_VALUE: Handle = (-1isize) as Handle;
    const TH32CS_SNAPPROCESS: u32 = 0x0000_0002;
    const PROCESS_TERMINATE: u32 = 0x0001;
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const SYNCHRONIZE: u32 = 0x0010_0000;
    const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
    const WM_CLOSE: u32 = 0x0010;
    const MAX_PATH: usize = 260;

    #[repr(C)]
    struct ProcessEntry32W {
        dw_size: u32,
        cnt_usage: u32,
        th32_process_id: u32,
        th32_default_heap_id: usize,
        th32_module_id: u32,
        cnt_threads: u32,
        th32_parent_process_id: u32,
        pc_pri_class_base: i32,
        dw_flags: u32,
        sz_exe_file: [u16; MAX_PATH],
    }

    #[repr(C)]
    struct FileTime {
        dw_low_date_time: u32,
        dw_high_date_time: u32,
    }

    impl FileTime {
        fn to_u64(self) -> u64 {
            (u64::from(self.dw_high_date_time) << 32) | u64::from(self.dw_low_date_time)
        }
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateToolhelp32Snapshot(dw_flags: u32, th32_process_id: u32) -> Handle;
        fn Process32FirstW(h_snapshot: Handle, lppe: *mut ProcessEntry32W) -> i32;
        fn Process32NextW(h_snapshot: Handle, lppe: *mut ProcessEntry32W) -> i32;
        fn OpenProcess(dw_desired_access: u32, b_inherit_handle: i32, dw_process_id: u32)
        -> Handle;
        fn CloseHandle(h_object: Handle) -> i32;
        fn QueryFullProcessImageNameW(
            h_process: Handle,
            dw_flags: u32,
            lp_exe_name: *mut u16,
            lpdw_size: *mut u32,
        ) -> i32;
        fn GetProcessTimes(
            h_process: Handle,
            lp_creation_time: *mut FileTime,
            lp_exit_time: *mut FileTime,
            lp_kernel_time: *mut FileTime,
            lp_user_time: *mut FileTime,
        ) -> i32;
        fn TerminateProcess(h_process: Handle, u_exit_code: u32) -> i32;
        fn WaitForSingleObject(h_handle: Handle, dw_milliseconds: u32) -> u32;
        fn GetLastError() -> u32;
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn EnumWindows(
            lp_enum_func: Option<unsafe extern "system" fn(Handle, isize) -> i32>,
            l_param: isize,
        ) -> i32;
        fn GetWindowThreadProcessId(h_wnd: Handle, lpdw_process_id: *mut u32) -> u32;
        fn PostMessageW(h_wnd: Handle, msg: u32, w_param: usize, l_param: isize) -> i32;
    }

    struct WinHandle(Handle);

    impl WinHandle {
        fn new(raw: Handle) -> Option<Self> {
            if raw.is_null() || raw == INVALID_HANDLE_VALUE {
                None
            } else {
                Some(Self(raw))
            }
        }

        fn raw(&self) -> Handle {
            self.0
        }
    }

    impl Drop for WinHandle {
        fn drop(&mut self) {
            // SAFETY: `self.0` is an exclusively owned valid handle.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }

    struct ApprovedRoot {
        path: PathBuf,
        normalized: String,
    }

    struct OwnedProcessMatch {
        pid: u32,
        creation_time: Option<u64>,
        target: CloseTarget,
    }

    fn approved_root_from_dir(dir: &Path) -> Option<ApprovedRoot> {
        if !dir.is_dir() || is_symlink_entry(dir) {
            return None;
        }
        let canonical = std::fs::canonicalize(dir).ok()?;
        let normalized = normalize_windows_abs_path(&canonical.to_string_lossy())?;
        Some(ApprovedRoot {
            path: canonical,
            normalized,
        })
    }

    fn resolve_approved_roots(install_root: &Path) -> Vec<ApprovedRoot> {
        if is_symlink_entry(install_root) || !install_root.is_dir() {
            return Vec::new();
        }
        let Some(root) = approved_root_from_dir(install_root) else {
            return Vec::new();
        };
        let mut roots = vec![root];
        if let Some((_, active_subdir)) = resolve_version_pinned_subdir(install_root)
            && let Some(active) = approved_root_from_dir(&active_subdir)
            && !roots.iter().any(|r| r.normalized == active.normalized)
        {
            roots.push(active);
        }
        roots
    }

    fn verify_owned_live_executable(
        exe_path: &str,
        approved_roots: &[ApprovedRoot],
    ) -> Option<CloseTarget> {
        let root_strs: Vec<&str> = approved_roots
            .iter()
            .map(|r| r.normalized.as_str())
            .collect();
        let (target, root_idx, rel) = match_owned_executable_in_roots(exe_path, &root_strs)?;
        let root = &approved_roots[root_idx];

        if is_symlink_entry(&root.path) {
            return None;
        }
        let mut cursor = root.path.clone();
        for segment in rel.split('\\') {
            cursor.push(segment);
            if is_symlink_entry(&cursor) {
                return None;
            }
        }
        if !cursor.is_file() {
            return None;
        }

        let canonical_exe = std::fs::canonicalize(Path::new(exe_path)).ok()?;
        let canonical_exe_norm = normalize_windows_abs_path(&canonical_exe.to_string_lossy())?;
        let expected_norm = format!("{}\\{rel}", root.normalized);
        if canonical_exe_norm != expected_norm {
            return None;
        }
        Some(target)
    }

    fn query_image_path_from_handle(handle: &WinHandle) -> String {
        let mut cap = 1024usize;
        for _ in 0..2 {
            let mut buf = vec![0u16; cap];
            let mut len = buf.len() as u32;
            // SAFETY: `buf` has space for `len` UTF-16 code units.
            let ok = unsafe {
                QueryFullProcessImageNameW(handle.raw(), 0, buf.as_mut_ptr(), &mut len) != 0
            };
            if ok {
                let actual = (len as usize).min(buf.len());
                return String::from_utf16_lossy(&buf[..actual]);
            }
            // SAFETY: Calling `GetLastError` immediately after the failed Win32 call.
            if unsafe { GetLastError() } == ERROR_INSUFFICIENT_BUFFER && cap < 32_768 {
                cap = 32_768;
                continue;
            }
            break;
        }
        String::new()
    }

    fn query_creation_time(handle: &WinHandle) -> Option<u64> {
        let mut creation = FileTime {
            dw_low_date_time: 0,
            dw_high_date_time: 0,
        };
        let mut exit = FileTime {
            dw_low_date_time: 0,
            dw_high_date_time: 0,
        };
        let mut kernel = FileTime {
            dw_low_date_time: 0,
            dw_high_date_time: 0,
        };
        let mut user = FileTime {
            dw_low_date_time: 0,
            dw_high_date_time: 0,
        };
        // SAFETY: `handle` carries `PROCESS_QUERY_LIMITED_INFORMATION` and output
        // pointers reference initialized stack `FileTime` values.
        let ok = unsafe {
            GetProcessTimes(
                handle.raw(),
                &mut creation,
                &mut exit,
                &mut kernel,
                &mut user,
            ) != 0
        };
        ok.then(|| creation.to_u64())
    }

    fn query_process_identity(pid: u32) -> Option<(String, Option<u64>)> {
        // SAFETY: Win32 query with RAII handle and no elevation or VM read.
        let handle =
            WinHandle::new(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) })?;
        let exe_path = query_image_path_from_handle(&handle);
        if exe_path.is_empty() {
            return None;
        }
        let creation_time = query_creation_time(&handle);
        Some((exe_path, creation_time))
    }

    fn build_excluded_set(excluded_pids: &[u32]) -> BTreeSet<u32> {
        let mut set: BTreeSet<u32> = excluded_pids.iter().copied().collect();
        set.insert(std::process::id());
        set
    }

    fn matching_owned_processes(
        approved_roots: &[ApprovedRoot],
        allowed_ids: Option<&BTreeSet<String>>,
        excluded: &BTreeSet<u32>,
    ) -> Vec<OwnedProcessMatch> {
        if approved_roots.is_empty() {
            return Vec::new();
        }
        // SAFETY: Toolhelp snapshot closed by `WinHandle`.
        let Some(snapshot) =
            WinHandle::new(unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) })
        else {
            return Vec::new();
        };
        let mut entry = ProcessEntry32W {
            dw_size: std::mem::size_of::<ProcessEntry32W>() as u32,
            cnt_usage: 0,
            th32_process_id: 0,
            th32_default_heap_id: 0,
            th32_module_id: 0,
            cnt_threads: 0,
            th32_parent_process_id: 0,
            pc_pri_class_base: 0,
            dw_flags: 0,
            sz_exe_file: [0u16; MAX_PATH],
        };

        let mut out = Vec::new();
        // SAFETY: `entry.dw_size` is initialized to `size_of::<ProcessEntry32W>()`.
        let mut ok = unsafe { Process32FirstW(snapshot.raw(), &mut entry) != 0 };
        while ok {
            let pid = entry.th32_process_id;
            if pid != 0
                && pid != 4
                && !excluded.contains(&pid)
                && let Some((exe_path, creation_time)) = query_process_identity(pid)
                && let Some(target) = verify_owned_live_executable(&exe_path, approved_roots)
                && allowed_ids.is_none_or(|ids| ids.contains(&target.id.to_ascii_lowercase()))
            {
                out.push(OwnedProcessMatch {
                    pid,
                    creation_time,
                    target,
                });
            }
            entry.sz_exe_file = [0u16; MAX_PATH];
            // SAFETY: Continuing enumeration on the same valid snapshot.
            ok = unsafe { Process32NextW(snapshot.raw(), &mut entry) != 0 };
        }
        out
    }

    struct EnumCloseContext<'a> {
        matches: &'a BTreeMap<u32, (Option<u64>, CloseTarget)>,
        approved_roots: &'a [ApprovedRoot],
        root_strs: &'a [&'a str],
        allowed_ids: &'a BTreeSet<String>,
        excluded: &'a BTreeSet<u32>,
    }

    unsafe extern "system" fn post_close_callback(hwnd: Handle, lparam: isize) -> i32 {
        if lparam == 0 {
            return 1;
        }
        // SAFETY: `lparam` points to `EnumCloseContext` living on the calling stack.
        let ctx = unsafe { &*(lparam as *const EnumCloseContext<'_>) };
        let mut pid = 0u32;
        // SAFETY: Valid `hwnd` supplied by `EnumWindows` and valid `pid` pointer.
        unsafe {
            let _ = GetWindowThreadProcessId(hwnd, &mut pid);
        }
        if let Some((expected_ct, expected_target)) = ctx.matches.get(&pid)
            && let Some((exe_path, actual_ct)) = query_process_identity(pid)
            && identity_matches_for_forced_stop(
                pid,
                *expected_ct,
                actual_ct,
                &exe_path,
                &expected_target.id,
                ctx.root_strs,
                ctx.allowed_ids,
                ctx.excluded,
            )
            && verify_owned_live_executable(&exe_path, ctx.approved_roots)
                .is_some_and(|rechecked| rechecked.id.eq_ignore_ascii_case(&expected_target.id))
        {
            // SAFETY: Window belongs to the revalidated owned process PID.
            unsafe {
                let _ = PostMessageW(hwnd, WM_CLOSE, 0, 0);
            }
        }
        1
    }

    fn post_close_to_matches(
        matches: &BTreeMap<u32, (Option<u64>, CloseTarget)>,
        approved_roots: &[ApprovedRoot],
        allowed_ids: &BTreeSet<String>,
        excluded: &BTreeSet<u32>,
    ) {
        if matches.is_empty() {
            return;
        }
        let root_strs: Vec<&str> = approved_roots
            .iter()
            .map(|r| r.normalized.as_str())
            .collect();
        let ctx = EnumCloseContext {
            matches,
            approved_roots,
            root_strs: &root_strs,
            allowed_ids,
            excluded,
        };
        // SAFETY: `EnumWindows` invokes `post_close_callback` synchronously on this thread.
        unsafe {
            let _ = EnumWindows(
                Some(post_close_callback),
                (&ctx as *const EnumCloseContext<'_>) as isize,
            );
        }
    }

    fn revalidate_and_terminate(
        pid: u32,
        expected_creation_time: Option<u64>,
        expected_target_id: &str,
        approved_roots: &[ApprovedRoot],
        allowed_ids: &BTreeSet<String>,
        excluded: &BTreeSet<u32>,
    ) -> bool {
        if excluded.contains(&pid) {
            return false;
        }
        // SAFETY: RAII handle wrapping `OpenProcess` with minimal query+terminate rights
        // (no elevation and no VM read).
        let Some(handle) = WinHandle::new(unsafe {
            OpenProcess(
                PROCESS_TERMINATE | SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
                0,
                pid,
            )
        }) else {
            return false;
        };

        let actual_exe = query_image_path_from_handle(&handle);
        let actual_ct = query_creation_time(&handle);
        let root_strs: Vec<&str> = approved_roots
            .iter()
            .map(|r| r.normalized.as_str())
            .collect();
        if !identity_matches_for_forced_stop(
            pid,
            expected_creation_time,
            actual_ct,
            &actual_exe,
            expected_target_id,
            &root_strs,
            allowed_ids,
            excluded,
        ) {
            return false;
        }
        if !verify_owned_live_executable(&actual_exe, approved_roots)
            .is_some_and(|rechecked| rechecked.id.eq_ignore_ascii_case(expected_target_id))
        {
            return false;
        }

        // SAFETY: `handle` is pinned to the exact revalidated owned process instance.
        unsafe {
            let _ = TerminateProcess(handle.raw(), 1);
            let _ = WaitForSingleObject(handle.raw(), 2_000);
        }
        true
    }

    pub fn scan_targets(install_root: &Path, excluded_pids: &[u32]) -> Vec<CloseTarget> {
        let approved_roots = resolve_approved_roots(install_root);
        if approved_roots.is_empty() {
            return Vec::new();
        }
        let excluded = build_excluded_set(excluded_pids);
        let found: Vec<CloseTarget> = matching_owned_processes(&approved_roots, None, &excluded)
            .into_iter()
            .map(|m| m.target)
            .collect();
        merge_close_targets(found, Vec::new())
    }

    pub fn stop_targets(
        install_root: &Path,
        targets: &[CloseTarget],
        excluded_pids: &[u32],
    ) -> Result<usize> {
        if targets.is_empty() {
            return Ok(0);
        }
        let approved_roots = resolve_approved_roots(install_root);
        if approved_roots.is_empty() {
            return Ok(0);
        }
        let allowed_ids: BTreeSet<String> =
            targets.iter().map(|t| t.id.to_ascii_lowercase()).collect();
        let excluded = build_excluded_set(excluded_pids);

        let initial = matching_owned_processes(&approved_roots, Some(&allowed_ids), &excluded);
        if initial.is_empty() {
            return Ok(0);
        }

        // Phase 1: Request graceful close for top-level windows owned by revalidated PIDs.
        let mut graceful_matches: BTreeMap<u32, (Option<u64>, CloseTarget)> = BTreeMap::new();
        let mut graceful_sent: BTreeSet<(u32, Option<u64>)> = BTreeSet::new();
        let mut stopped: BTreeSet<(u32, Option<u64>)> = BTreeSet::new();
        for proc_match in initial {
            let key = (proc_match.pid, proc_match.creation_time);
            graceful_sent.insert(key);
            stopped.insert(key);
            graceful_matches.insert(
                proc_match.pid,
                (proc_match.creation_time, proc_match.target),
            );
        }
        post_close_to_matches(&graceful_matches, &approved_roots, &allowed_ids, &excluded);

        let grace_deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < grace_deadline {
            if matching_owned_processes(&approved_roots, Some(&allowed_ids), &excluded).is_empty() {
                return Ok(stopped.len());
            }
            thread::sleep(Duration::from_millis(120));
        }

        // Phase 2: Send graceful close to any newly observed owned processes first, and
        // revalidate identity on the termination handle before escalating previously
        // signaled processes to `TerminateProcess`.
        let force_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < force_deadline {
            let remaining =
                matching_owned_processes(&approved_roots, Some(&allowed_ids), &excluded);
            if remaining.is_empty() {
                return Ok(stopped.len());
            }
            let mut newly_signaled: BTreeMap<u32, (Option<u64>, CloseTarget)> = BTreeMap::new();
            for proc_match in remaining {
                if excluded.contains(&proc_match.pid) {
                    continue;
                }
                let key = (proc_match.pid, proc_match.creation_time);
                if !graceful_sent.contains(&key) {
                    graceful_sent.insert(key);
                    newly_signaled.insert(
                        proc_match.pid,
                        (proc_match.creation_time, proc_match.target),
                    );
                    continue;
                }
                stopped.insert(key);
                let _ = revalidate_and_terminate(
                    proc_match.pid,
                    proc_match.creation_time,
                    &proc_match.target.id,
                    &approved_roots,
                    &allowed_ids,
                    &excluded,
                );
            }
            if !newly_signaled.is_empty() {
                post_close_to_matches(&newly_signaled, &approved_roots, &allowed_ids, &excluded);
            }
            thread::sleep(Duration::from_millis(120));
        }

        let survivors = matching_owned_processes(&approved_roots, Some(&allowed_ids), &excluded);
        if !survivors.is_empty() {
            let desc: Vec<String> = survivors
                .into_iter()
                .map(|m| format!("{} (pid={})", m.target.display_name, m.pid))
                .collect();
            return Err(UpdaterError::ProcessStopFailed(format!(
                "无法关闭仍在运行的进程：{}",
                desc.join("、")
            )));
        }

        Ok(stopped.len())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::fs;
    use std::path::Path;

    use super::{
        OWNED_LEGACY_WINDOWS_EXECUTABLES, OWNED_NATIVE_WINDOWS_EXECUTABLES, classify_close_target,
        classify_owned_close_target, identity_matches_for_forced_stop, normalize_windows_abs_path,
    };
    use crate::layout::{ACTIVE_VERSION_POINTER_FILE, resolve_version_pinned_subdir};

    #[test]
    fn owned_windows_path_normalization_and_exact_matching() {
        assert_eq!(
            normalize_windows_abs_path(r"C:\Users\Dev\AppData\Local\Programs\MyPowerTools\"),
            Some(r"c:\users\dev\appdata\local\programs\mypowertools".to_owned())
        );
        assert_eq!(
            normalize_windows_abs_path(r"\\?\C:/Users/Dev/MyPowerTools/mpt-core.exe"),
            Some(r"c:\users\dev\mypowertools\mpt-core.exe".to_owned())
        );
        assert_eq!(
            normalize_windows_abs_path(r"\\?\UNC\filesrv\apps\MyPowerTools\mpt-core.exe"),
            Some(r"\\filesrv\apps\mypowertools\mpt-core.exe".to_owned())
        );
        assert_eq!(
            normalize_windows_abs_path(r"\\?\unc\FileSrv\Apps\MyPowerTools\mpt-core.exe"),
            Some(r"\\filesrv\apps\mypowertools\mpt-core.exe".to_owned())
        );

        for invalid in [
            "",
            "C:\\",
            "C:",
            r"C:MyPowerTools\mpt-core.exe",
            r"MyPowerTools\mpt-core.exe",
            r"\MyPowerTools\mpt-core.exe",
            r"\\server\share",
            r"\\?\UNC\server\share",
            r"\\.\pipe\mpt-core",
            r"\\?\Volume{1234}\MyPowerTools\mpt-core.exe",
            r"C:\MyPowerTools\..\Other\mpt-core.exe",
            r"C:\MyPowerTools\.\mpt-core.exe",
            r"C:\MyPowerTools\\mpt-core.exe",
            r"C:\MyPowerTools\mpt-core.exe:stream",
            "C:\\MyPowerTools\\mpt-core.exe ",
            "C:\\MyPowerTools\\mpt-core.exe.",
            "C:\\MyPowerTools\\mpt-core.exe\0",
        ] {
            assert_eq!(
                normalize_windows_abs_path(invalid),
                None,
                "expected rejection for {invalid:?}"
            );
        }

        let roots = [
            r"C:\Users\Dev\AppData\Local\Programs\MyPowerTools",
            r"C:\Users\Dev\AppData\Local\Programs\MyPowerTools\app-1.2.0",
        ];

        // Trailing separator on an executable path is rejected even for an owned name.
        assert_eq!(
            classify_owned_close_target(
                r"C:\Users\Dev\AppData\Local\Programs\MyPowerTools\mpt-core.exe\",
                &roots,
            ),
            None
        );

        for &(rel, expected_id, expected_name) in OWNED_NATIVE_WINDOWS_EXECUTABLES
            .iter()
            .chain(OWNED_LEGACY_WINDOWS_EXECUTABLES.iter())
        {
            for root in roots {
                let candidate = format!(r"{root}\{rel}");
                let matched = classify_owned_close_target(&candidate, &roots)
                    .unwrap_or_else(|| panic!("expected match for {candidate}"));
                assert_eq!(matched.id, expected_id);
                assert_eq!(matched.display_name, expected_name);
            }
        }
    }

    #[test]
    fn auto_update_scopes_real_close_to_owned_installed_processes() {
        let install_root = r"C:\Users\Dev\AppData\Local\Programs\MyPowerTools";
        let active_root = r"C:\Users\Dev\AppData\Local\Programs\MyPowerTools\app-1.2.0";
        let approved_roots = [install_root, active_root];

        // Confirm active-version resolution picks the pinned folder and ignores traversal.
        let temp = tempfile::tempdir().expect("tempdir");
        let v_old = temp.path().join("app-1.0.0");
        let v_active = temp.path().join("app-1.2.0");
        let v_newer_inactive = temp.path().join("app-1.3.0");
        fs::create_dir_all(&v_old).expect("mkdir old");
        fs::create_dir_all(&v_active).expect("mkdir active");
        fs::create_dir_all(&v_newer_inactive).expect("mkdir newer");
        fs::write(
            temp.path().join(ACTIVE_VERSION_POINTER_FILE),
            r#"{"appSubdir":"app-1.2.0","version":"1.2.0"}"#,
        )
        .expect("write pointer");
        let (_, resolved_active) =
            resolve_version_pinned_subdir(temp.path()).expect("active version subdir");
        assert_eq!(resolved_active, v_active);

        // External adb, foreign same-name binaries, terminals/editors mentioning install_root,
        // sibling-prefix installs, inactive versions, nested tools, updater, and setup must
        // never be classified as live close targets.
        for forbidden in [
            r"C:\Android\platform-tools\adb.exe",
            r"C:\Users\Dev\AppData\Local\Programs\MyPowerTools\adb.exe",
            r"C:\OtherInstall\mpt-core.exe",
            r"D:\Portable\MyPowerTools\MyPowerTools.exe",
            r"C:\OtherInstall\Runner\MyPowerTools.Runner.exe",
            r"C:\Program Files\MyPowerTools\InputRemap\MyPowerTools.InputRemapHost.exe",
            r"C:\Users\Dev\AppData\Local\Programs\MyPowerTools-Dev\mpt-core.exe",
            r"C:\Users\Dev\AppData\Local\Programs\MyPowerTools\app-1.0.0\mpt-core.exe",
            r"C:\Users\Dev\AppData\Local\Programs\MyPowerTools\app-1.3.0\mpt-core.exe",
            r"C:\Users\Dev\AppData\Local\Programs\MyPowerTools\tools\mpt-core.exe",
            r"C:\Users\Dev\AppData\Local\Programs\MyPowerTools\app-1.2.0\sub\mpt-core.exe",
            r"C:\Users\Dev\AppData\Local\Programs\MyPowerTools\mpt-updater.exe",
            r"C:\Users\Dev\AppData\Local\Programs\MyPowerTools\app-1.2.0\mpt-updater.exe",
            r"C:\Users\Dev\AppData\Local\Programs\MyPowerTools\mpt-maintenance.exe",
            r"C:\Users\Dev\Downloads\MyPowerTools-Setup.exe",
            r"C:\Program Files\PowerShell\7\pwsh.exe",
            r"C:\Windows\System32\cmd.exe",
            r"C:\Users\Dev\AppData\Local\Microsoft\WindowsApps\WindowsTerminal.exe",
            r"C:\Users\Dev\AppData\Local\Programs\Microsoft VS Code\Code.exe",
            "",
        ] {
            assert_eq!(
                classify_owned_close_target(forbidden, &approved_roots),
                None,
                "live strict close scan must reject {forbidden:?}"
            );
        }

        // Verify legacy public `classify_close_target` remains intact for callers/fixtures.
        assert_eq!(
            classify_close_target(
                "adb",
                r"C:\Android\platform-tools\adb.exe",
                "",
                Path::new(install_root),
            )
            .map(|t| t.id),
            Some("adb".to_owned())
        );
        assert_eq!(
            classify_close_target(
                "mpt-core.exe",
                r"C:\OtherInstall\mpt-core.exe",
                "",
                Path::new(install_root),
            )
            .map(|t| t.id),
            Some("core".to_owned())
        );
        assert_eq!(
            classify_close_target(
                "pwsh.exe",
                r"C:\Program Files\PowerShell\7\pwsh.exe",
                r#"pwsh.exe -Command "ls C:\Users\Dev\AppData\Local\Programs\MyPowerTools\""#,
                Path::new(install_root),
            )
            .map(|t| t.id),
            Some("host:pwsh".to_owned())
        );

        // Genuine owned native (root and active version folder) and legacy executables match,
        // including extended-length prefix and mixed separators/case.
        for (exe, expected_id) in [
            (
                r"\\?\C:\users\dev\appdata\local\programs\mypowertools\MyPowerTools.exe",
                "shell",
            ),
            (
                r"C:/Users/Dev/AppData/Local/Programs/MyPowerTools/app-1.2.0/mpt-core.exe",
                "core",
            ),
            (
                r"C:\Users\Dev\AppData\Local\Programs\MyPowerTools\Shell\MyPowerTools.Shell.Avalonia.exe",
                "shell",
            ),
            (
                r"C:\Users\Dev\AppData\Local\Programs\MyPowerTools\InputRemap\MyPowerTools.InputRemapHost.exe",
                "remap",
            ),
        ] {
            assert_eq!(
                classify_owned_close_target(exe, &approved_roots).map(|t| t.id),
                Some(expected_id.to_owned()),
                "expected match for {exe}"
            );
        }

        // Forced-stop identity revalidation requires matching PID exclusion state,
        // identical creation time, exact owned executable path, expected target ID,
        // and membership in consented target IDs.
        let allowed_ids: BTreeSet<String> = ["core".to_owned()].into_iter().collect();
        let excluded: BTreeSet<u32> = [42u32].into_iter().collect();
        let owned_core = r"C:\Users\Dev\AppData\Local\Programs\MyPowerTools\app-1.2.0\mpt-core.exe";
        let owned_shell = r"C:\Users\Dev\AppData\Local\Programs\MyPowerTools\MyPowerTools.exe";

        assert!(identity_matches_for_forced_stop(
            1001,
            Some(99_001),
            Some(99_001),
            owned_core,
            "core",
            &approved_roots,
            &allowed_ids,
            &excluded,
        ));
        // Excluded PID.
        assert!(!identity_matches_for_forced_stop(
            42,
            Some(99_001),
            Some(99_001),
            owned_core,
            "core",
            &approved_roots,
            &allowed_ids,
            &excluded,
        ));
        // Missing or changed creation time (PID reuse).
        assert!(!identity_matches_for_forced_stop(
            1001,
            None,
            Some(99_001),
            owned_core,
            "core",
            &approved_roots,
            &allowed_ids,
            &excluded,
        ));
        assert!(!identity_matches_for_forced_stop(
            1001,
            Some(99_001),
            Some(99_002),
            owned_core,
            "core",
            &approved_roots,
            &allowed_ids,
            &excluded,
        ));
        // Replaced with external adb / terminal / foreign mpt-core / updater.
        for bad_exe in [
            r"C:\Android\platform-tools\adb.exe",
            r"C:\Program Files\PowerShell\7\pwsh.exe",
            r"C:\OtherInstall\mpt-core.exe",
            r"C:\Users\Dev\AppData\Local\Programs\MyPowerTools\mpt-updater.exe",
        ] {
            assert!(!identity_matches_for_forced_stop(
                1001,
                Some(99_001),
                Some(99_001),
                bad_exe,
                "core",
                &approved_roots,
                &allowed_ids,
                &excluded,
            ));
        }
        // Replaced with a different owned target ID or unconsented ID.
        assert!(!identity_matches_for_forced_stop(
            1001,
            Some(99_001),
            Some(99_001),
            owned_shell,
            "core",
            &approved_roots,
            &allowed_ids,
            &excluded,
        ));
        assert!(!identity_matches_for_forced_stop(
            1001,
            Some(99_001),
            Some(99_001),
            owned_shell,
            "shell",
            &approved_roots,
            &allowed_ids,
            &excluded,
        ));
    }
}
