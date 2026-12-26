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
        map.entry("shell".to_owned()).or_insert_with(|| CloseTarget {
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
    let exe_norm = executable_path
        .to_ascii_lowercase()
        .replace('/', "\\");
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
            (&["smartbird", "thermostat"][..], "smartbird", "SmartBird 恒温器"),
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
        Err(UpdaterError::ConsentDeclined("user declined update".to_owned()))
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
    let approved_ids: BTreeSet<String> = approved
        .iter()
        .map(|t| t.id.to_ascii_lowercase())
        .collect();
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

/// Scans running processes that lock or depend on `install_root`.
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

/// Stops only processes whose classified target ID is in `targets` and whose PID is
/// neither the current process nor listed in `excluded_pids`.
///
/// Sends graceful window close messages first, waits briefly, then escalates to
/// `TerminateProcess` and verifies no matching process remains alive.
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
    use std::collections::BTreeSet;
    use std::ffi::c_void;
    use std::path::Path;
    use std::thread;
    use std::time::{Duration, Instant};

    use super::{CloseTarget, classify_close_target, merge_close_targets};
    use crate::error::{Result, UpdaterError};

    type Handle = *mut c_void;

    const INVALID_HANDLE_VALUE: Handle = (-1isize) as Handle;
    const TH32CS_SNAPPROCESS: u32 = 0x0000_0002;
    const PROCESS_TERMINATE: u32 = 0x0001;
    const PROCESS_VM_READ: u32 = 0x0010;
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
    struct ProcessBasicInformation {
        reserved1: *mut c_void,
        peb_base_address: *mut c_void,
        reserved2_0: *mut c_void,
        reserved2_1: *mut c_void,
        unique_process_id: usize,
        reserved3: *mut c_void,
    }

    type NtQueryInformationProcessFn = unsafe extern "system" fn(
        process_handle: Handle,
        process_information_class: i32,
        process_information: *mut c_void,
        process_information_length: u32,
        return_length: *mut u32,
    ) -> i32;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateToolhelp32Snapshot(dw_flags: u32, th32_process_id: u32) -> Handle;
        fn Process32FirstW(h_snapshot: Handle, lppe: *mut ProcessEntry32W) -> i32;
        fn Process32NextW(h_snapshot: Handle, lppe: *mut ProcessEntry32W) -> i32;
        fn OpenProcess(dw_desired_access: u32, b_inherit_handle: i32, dw_process_id: u32) -> Handle;
        fn CloseHandle(h_object: Handle) -> i32;
        fn QueryFullProcessImageNameW(
            h_process: Handle,
            dw_flags: u32,
            lp_exe_name: *mut u16,
            lpdw_size: *mut u32,
        ) -> i32;
        fn ReadProcessMemory(
            h_process: Handle,
            lp_base_address: *const c_void,
            lp_buffer: *mut c_void,
            n_size: usize,
            lp_number_of_bytes_read: *mut usize,
        ) -> i32;
        fn TerminateProcess(h_process: Handle, u_exit_code: u32) -> i32;
        fn WaitForSingleObject(h_handle: Handle, dw_milliseconds: u32) -> u32;
        fn GetModuleHandleW(lp_module_name: *const u16) -> Handle;
        fn GetProcAddress(h_module: Handle, lp_proc_name: *const u8) -> *const c_void;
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

    struct RunningProcess {
        pid: u32,
        name: String,
        exe_path: String,
        command_line: String,
    }

    fn utf16_nul_to_string(buf: &[u16]) -> String {
        let len = buf.iter().position(|&ch| ch == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..len])
    }

    fn query_image_path(pid: u32) -> String {
        // SAFETY: Win32 query with RAII handle and writable buffer length.
        let Some(handle) =
            WinHandle::new(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) })
        else {
            return String::new();
        };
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

    fn load_nt_query_information_process() -> Option<NtQueryInformationProcessFn> {
        let module_name: Vec<u16> = "ntdll.dll\0".encode_utf16().collect();
        // SAFETY: `module_name` is NUL-terminated UTF-16.
        let module = unsafe { GetModuleHandleW(module_name.as_ptr()) };
        if module.is_null() {
            return None;
        }
        // SAFETY: Export name is NUL-terminated ASCII; signature matches ntdll export.
        let proc = unsafe { GetProcAddress(module, b"NtQueryInformationProcess\0".as_ptr()) };
        if proc.is_null() {
            return None;
        }
        // SAFETY: `NtQueryInformationProcess` matches `NtQueryInformationProcessFn`.
        Some(unsafe {
            std::mem::transmute::<*const c_void, NtQueryInformationProcessFn>(proc)
        })
    }

    fn read_process_bytes(handle: &WinHandle, addr: *const c_void, buf: &mut [u8]) -> bool {
        let mut read = 0usize;
        // SAFETY: `buf` is valid for `buf.len()` bytes; kernel validates `addr`.
        let ok = unsafe {
            ReadProcessMemory(
                handle.raw(),
                addr,
                buf.as_mut_ptr().cast::<c_void>(),
                buf.len(),
                &mut read,
            ) != 0
        };
        ok && read == buf.len()
    }

    fn query_command_line(pid: u32, nt_query: Option<NtQueryInformationProcessFn>) -> String {
        let Some(nt_query) = nt_query else {
            return String::new();
        };
        // SAFETY: RAII handle wrapping `OpenProcess`.
        let Some(handle) = WinHandle::new(unsafe {
            OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_VM_READ, 0, pid)
        }) else {
            return String::new();
        };

        let mut pbi = ProcessBasicInformation {
            reserved1: std::ptr::null_mut(),
            peb_base_address: std::ptr::null_mut(),
            reserved2_0: std::ptr::null_mut(),
            reserved2_1: std::ptr::null_mut(),
            unique_process_id: 0,
            reserved3: std::ptr::null_mut(),
        };
        let mut ret_len = 0u32;
        // SAFETY: Info class 0 is ProcessBasicInformation matching `pbi`.
        let status = unsafe {
            nt_query(
                handle.raw(),
                0,
                (&mut pbi as *mut ProcessBasicInformation).cast::<c_void>(),
                std::mem::size_of::<ProcessBasicInformation>() as u32,
                &mut ret_len,
            )
        };
        if status != 0 || pbi.peb_base_address.is_null() {
            return String::new();
        }

        let ptr_size = std::mem::size_of::<usize>();
        let params_offset = if ptr_size == 8 { 0x20usize } else { 0x10usize };
        let cmd_offset = if ptr_size == 8 { 0x70usize } else { 0x40usize };

        let mut addr_buf = [0u8; 8];
        let addr_slice = &mut addr_buf[..ptr_size];
        let params_ptr_addr = pbi.peb_base_address.cast::<u8>().wrapping_add(params_offset);
        if !read_process_bytes(&handle, params_ptr_addr.cast::<c_void>(), addr_slice) {
            return String::new();
        }
        let process_params = if ptr_size == 8 {
            u64::from_le_bytes(addr_buf) as usize
        } else {
            u32::from_le_bytes([addr_buf[0], addr_buf[1], addr_buf[2], addr_buf[3]]) as usize
        };
        if process_params == 0 {
            return String::new();
        }

        let unicode_len = if ptr_size == 8 { 16usize } else { 8usize };
        let mut unicode = [0u8; 16];
        let unicode_addr = (process_params as *const u8).wrapping_add(cmd_offset);
        if !read_process_bytes(&handle, unicode_addr.cast::<c_void>(), &mut unicode[..unicode_len])
        {
            return String::new();
        }
        let byte_len = u16::from_le_bytes([unicode[0], unicode[1]]) as usize;
        let buffer_addr = if ptr_size == 8 {
            u64::from_le_bytes([
                unicode[8],
                unicode[9],
                unicode[10],
                unicode[11],
                unicode[12],
                unicode[13],
                unicode[14],
                unicode[15],
            ]) as usize
        } else {
            u32::from_le_bytes([unicode[4], unicode[5], unicode[6], unicode[7]]) as usize
        };
        if byte_len == 0 || byte_len % 2 != 0 || byte_len > 65_534 || buffer_addr == 0 {
            return String::new();
        }

        let mut raw_chars = vec![0u8; byte_len];
        if !read_process_bytes(&handle, buffer_addr as *const c_void, &mut raw_chars) {
            return String::new();
        }
        let units: Vec<u16> = raw_chars
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        String::from_utf16_lossy(&units)
    }

    fn enumerate_processes(excluded: &BTreeSet<u32>) -> Vec<RunningProcess> {
        // SAFETY: Toolhelp snapshot closed by `WinHandle`.
        let Some(snapshot) = WinHandle::new(unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) })
        else {
            return Vec::new();
        };
        let nt_query = load_nt_query_information_process();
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

        let mut list = Vec::new();
        // SAFETY: `entry.dw_size` is initialized to `size_of::<ProcessEntry32W>()`.
        let mut ok = unsafe { Process32FirstW(snapshot.raw(), &mut entry) != 0 };
        while ok {
            let pid = entry.th32_process_id;
            if pid != 0 && pid != 4 && !excluded.contains(&pid) {
                let name = utf16_nul_to_string(&entry.sz_exe_file);
                let exe_path = query_image_path(pid);
                let command_line = query_command_line(pid, nt_query);
                list.push(RunningProcess {
                    pid,
                    name,
                    exe_path,
                    command_line,
                });
            }
            entry.sz_exe_file = [0u16; MAX_PATH];
            // SAFETY: Continuing enumeration on the same valid snapshot.
            ok = unsafe { Process32NextW(snapshot.raw(), &mut entry) != 0 };
        }
        list
    }

    fn build_excluded_set(excluded_pids: &[u32]) -> BTreeSet<u32> {
        let mut set: BTreeSet<u32> = excluded_pids.iter().copied().collect();
        set.insert(std::process::id());
        set
    }

    fn matching_pids(
        install_root: &Path,
        allowed_ids: &BTreeSet<String>,
        excluded: &BTreeSet<u32>,
    ) -> Vec<(u32, CloseTarget)> {
        let mut out = Vec::new();
        for proc_info in enumerate_processes(excluded) {
            if let Some(target) = classify_close_target(
                &proc_info.name,
                &proc_info.exe_path,
                &proc_info.command_line,
                install_root,
            ) && allowed_ids.contains(&target.id.to_ascii_lowercase())
            {
                out.push((proc_info.pid, target));
            }
        }
        out
    }

    struct EnumCloseContext<'a> {
        pids: &'a BTreeSet<u32>,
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
            if ctx.pids.contains(&pid) {
                let _ = PostMessageW(hwnd, WM_CLOSE, 0, 0);
            }
        }
        1
    }

    pub fn scan_targets(install_root: &Path, excluded_pids: &[u32]) -> Vec<CloseTarget> {
        let excluded = build_excluded_set(excluded_pids);
        let mut found = Vec::new();
        for proc_info in enumerate_processes(&excluded) {
            if let Some(target) = classify_close_target(
                &proc_info.name,
                &proc_info.exe_path,
                &proc_info.command_line,
                install_root,
            ) {
                found.push(target);
            }
        }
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
        let allowed_ids: BTreeSet<String> = targets
            .iter()
            .map(|t| t.id.to_ascii_lowercase())
            .collect();
        let excluded = build_excluded_set(excluded_pids);

        let initial = matching_pids(install_root, &allowed_ids, &excluded);
        if initial.is_empty() {
            return Ok(0);
        }

        // Phase 1: Request graceful close for top-level windows owned by matching PIDs.
        let pid_set: BTreeSet<u32> = initial.iter().map(|(pid, _)| *pid).collect();
        let ctx = EnumCloseContext { pids: &pid_set };
        // SAFETY: `EnumWindows` invokes `post_close_callback` synchronously on this thread.
        unsafe {
            let _ = EnumWindows(
                Some(post_close_callback),
                (&ctx as *const EnumCloseContext<'_>) as isize,
            );
        }

        let grace_deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < grace_deadline {
            if matching_pids(install_root, &allowed_ids, &excluded).is_empty() {
                return Ok(pid_set.len());
            }
            thread::sleep(Duration::from_millis(120));
        }

        // Phase 2: Terminate any remaining consented processes.
        let mut stopped = pid_set;
        let force_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < force_deadline {
            let remaining = matching_pids(install_root, &allowed_ids, &excluded);
            if remaining.is_empty() {
                return Ok(stopped.len());
            }
            for (pid, _) in remaining {
                if excluded.contains(&pid) {
                    continue;
                }
                stopped.insert(pid);
                // SAFETY: RAII handle wrapping `OpenProcess`.
                if let Some(handle) =
                    WinHandle::new(unsafe { OpenProcess(PROCESS_TERMINATE | SYNCHRONIZE, 0, pid) })
                {
                    unsafe {
                        let _ = TerminateProcess(handle.raw(), 1);
                        let _ = WaitForSingleObject(handle.raw(), 2_000);
                    }
                }
            }
            thread::sleep(Duration::from_millis(120));
        }

        let survivors = matching_pids(install_root, &allowed_ids, &excluded);
        if !survivors.is_empty() {
            let desc: Vec<String> = survivors
                .into_iter()
                .map(|(pid, target)| format!("{} (pid={pid})", target.display_name))
                .collect();
            return Err(UpdaterError::ProcessStopFailed(format!(
                "无法关闭仍在运行的进程：{}",
                desc.join("、")
            )));
        }

        Ok(stopped.len())
    }
}
