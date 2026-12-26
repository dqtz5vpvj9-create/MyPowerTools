//! Platform abstraction for screenshot backend discovery, hotkey lookup, and process lifecycle.
//! Uses direct OS APIs on Windows (Toolhelp32/Registry) and macOS (libproc) with zero console windows.

use crate::shortcut::{
    MAC_DEFAULT_PORTABLE_SHORTCUT, candidate_config_paths, portable_to_gesture,
    read_hotkey_from_config_json, send_shortcut,
};
use anyhow::{Result, anyhow};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScreenshotPlatform {
    Windows,
    MacOs,
    Linux,
}

impl ScreenshotPlatform {
    pub fn detect() -> Self {
        if cfg!(windows) {
            Self::Windows
        } else if cfg!(target_os = "macos") {
            Self::MacOs
        } else {
            Self::Linux
        }
    }
}

pub trait ScreenshotEnvironment: Send + Sync {
    fn platform(&self) -> ScreenshotPlatform;
    fn program_files(&self) -> Option<String>;
    fn program_files_x86(&self) -> Option<String>;
    fn local_app_data(&self) -> Option<String>;
    fn user_profile(&self) -> Option<String>;
    fn path_env(&self) -> Option<String>;
    fn file_exists(&self, path: &Path) -> bool;
    fn read_all_text(&self, path: &Path) -> Option<String>;
    fn enumerate_directories(&self, dir: &Path) -> Vec<PathBuf>;
    fn windows_install_locations(&self) -> Vec<String>;
    fn read_launch_help(&self, _exe_path: &Path) -> Option<String> {
        None
    }
    /// Locates the shipped native `mpt-capture` helper binary relative to the running host.
    /// Defaults to `None` so synthetic test environments never probe the host installation.
    fn builtin_capture_binary(&self) -> Option<PathBuf> {
        None
    }
    fn read_configured_screenshot_hotkey(&self, exe_path: &Path) -> Option<String>;
    fn try_send_shortcut(&self, gesture: &str, cancel: &CancellationToken) -> Result<(), String>;
    fn wait_after_resident_start(&self);
    fn is_process_running(&self, process_name: &str) -> bool;
    fn try_get_live_process_identity(&self, pid: u32) -> Option<(String, Option<String>)>;
    fn start_process(&self, exe_path: &Path, args: &[String]) -> Result<u32>;
    fn kill_process(&self, pid: u32);
}

#[derive(Default)]
pub struct SystemScreenshotEnvironment;

impl ScreenshotEnvironment for SystemScreenshotEnvironment {
    fn platform(&self) -> ScreenshotPlatform {
        ScreenshotPlatform::detect()
    }

    fn program_files(&self) -> Option<String> {
        std::env::var("ProgramFiles").ok()
    }

    fn program_files_x86(&self) -> Option<String> {
        std::env::var("ProgramFiles(x86)").ok()
    }

    fn local_app_data(&self) -> Option<String> {
        std::env::var("LOCALAPPDATA").ok()
    }

    fn user_profile(&self) -> Option<String> {
        std::env::var("USERPROFILE")
            .or_else(|_| std::env::var("HOME"))
            .ok()
    }

    fn path_env(&self) -> Option<String> {
        std::env::var("PATH").ok()
    }

    fn file_exists(&self, path: &Path) -> bool {
        path.is_file()
    }

    fn read_all_text(&self, path: &Path) -> Option<String> {
        std::fs::read_to_string(path).ok()
    }

    fn enumerate_directories(&self, dir: &Path) -> Vec<PathBuf> {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return Vec::new();
        };
        entries
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect()
    }

    fn windows_install_locations(&self) -> Vec<String> {
        read_windows_install_locations()
    }

    fn builtin_capture_binary(&self) -> Option<PathBuf> {
        crate::capture::locate_capture_binary()
    }

    fn read_configured_screenshot_hotkey(&self, exe_path: &Path) -> Option<String> {
        let platform = self.platform();
        let profile = self.user_profile();
        let roaming = std::env::var("APPDATA").ok();
        let paths = candidate_config_paths(
            &exe_path.display().to_string(),
            platform,
            profile.as_deref(),
            roaming.as_deref(),
        );
        for candidate in paths {
            if let Some(text) = self.read_all_text(&candidate)
                && let Some(raw) = read_hotkey_from_config_json(&text)
            {
                return Some(portable_to_gesture(&raw, platform));
            }
        }
        if platform == ScreenshotPlatform::MacOs {
            Some(portable_to_gesture(MAC_DEFAULT_PORTABLE_SHORTCUT, platform))
        } else {
            None
        }
    }

    fn try_send_shortcut(&self, gesture: &str, cancel: &CancellationToken) -> Result<(), String> {
        send_shortcut(gesture, cancel)
    }

    fn wait_after_resident_start(&self) {
        std::thread::sleep(Duration::from_millis(700));
    }

    fn is_process_running(&self, process_name: &str) -> bool {
        if process_name.trim().is_empty() {
            return false;
        }
        os_is_process_running(process_name)
    }

    fn try_get_live_process_identity(&self, pid: u32) -> Option<(String, Option<String>)> {
        os_process_identity(pid)
    }

    fn start_process(&self, exe_path: &Path, args: &[String]) -> Result<u32> {
        let mut cmd = Command::new(exe_path);
        cmd.args(args);
        if let Some(parent) = exe_path.parent()
            && !parent.as_os_str().is_empty()
        {
            cmd.current_dir(parent);
        }
        // Do NOT hide GUI screenshot applications (per AGENTS.md).
        let child = cmd
            .spawn()
            .map_err(|e| anyhow!("Could not start '{}': {e}", exe_path.display()))?;
        Ok(child.id())
    }

    fn kill_process(&self, pid: u32) {
        // Only kills the single owned screenshot process, never a process tree.
        os_kill_single_process(pid);
    }
}

#[cfg(windows)]
fn read_windows_install_locations() -> Vec<String> {
    use std::ffi::c_void;

    const HKEY_LOCAL_MACHINE: isize = 0x8000_0002_u32 as i32 as isize;
    const HKEY_CURRENT_USER: isize = 0x8000_0001_u32 as i32 as isize;
    const KEY_READ: u32 = 0x20019;
    const KEY_WOW64_64KEY: u32 = 0x0100;
    const KEY_WOW64_32KEY: u32 = 0x0200;
    const REG_SZ: u32 = 1;
    const REG_EXPAND_SZ: u32 = 2;

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn RegOpenKeyExW(
            hkey: isize,
            sub_key: *const u16,
            ul_options: u32,
            sam_desired: u32,
            phk_result: *mut isize,
        ) -> i32;
        fn RegCloseKey(hkey: isize) -> i32;
        fn RegEnumKeyExW(
            hkey: isize,
            dw_index: u32,
            lp_name: *mut u16,
            lpcch_name: *mut u32,
            lp_reserved: *mut u32,
            lp_class: *mut u16,
            lpcch_class: *mut u32,
            lpft_last_write_time: *mut c_void,
        ) -> i32;
        fn RegQueryValueExW(
            hkey: isize,
            lp_value_name: *const u16,
            lp_reserved: *mut u32,
            lp_type: *mut u32,
            lp_data: *mut u8,
            lpcb_data: *mut u32,
        ) -> i32;
    }

    fn wide_nul(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn read_reg_string(hkey: isize, value_name: &str) -> Option<String> {
        let name = wide_nul(value_name);
        let mut kind = 0u32;
        let mut size = 0u32;
        let status = unsafe {
            RegQueryValueExW(
                hkey,
                name.as_ptr(),
                std::ptr::null_mut(),
                &raw mut kind,
                std::ptr::null_mut(),
                &raw mut size,
            )
        };
        if status != 0 || (kind != REG_SZ && kind != REG_EXPAND_SZ) || size == 0 || size > 65536 {
            return None;
        }
        let mut buf = vec![0u8; size as usize];
        let status2 = unsafe {
            RegQueryValueExW(
                hkey,
                name.as_ptr(),
                std::ptr::null_mut(),
                &raw mut kind,
                buf.as_mut_ptr(),
                &raw mut size,
            )
        };
        if status2 != 0 {
            return None;
        }
        let u16s: Vec<u16> = buf[..(size as usize).min(buf.len())]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        let trimmed_len = u16s.iter().position(|&c| c == 0).unwrap_or(u16s.len());
        Some(String::from_utf16_lossy(&u16s[..trimmed_len]))
    }

    let mut locations = Vec::new();
    let uninstall_path = wide_nul(r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall");

    for hive in [HKEY_LOCAL_MACHINE, HKEY_CURRENT_USER] {
        for view in [KEY_WOW64_64KEY, KEY_WOW64_32KEY] {
            let mut root_key: isize = 0;
            if unsafe {
                RegOpenKeyExW(
                    hive,
                    uninstall_path.as_ptr(),
                    0,
                    KEY_READ | view,
                    &raw mut root_key,
                )
            } != 0
            {
                continue;
            }

            let mut index = 0u32;
            let mut name_buf = vec![0u16; 260];
            loop {
                let mut name_len = name_buf.len() as u32;
                let res = unsafe {
                    RegEnumKeyExW(
                        root_key,
                        index,
                        name_buf.as_mut_ptr(),
                        &raw mut name_len,
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                    )
                };
                if res != 0 {
                    break;
                }
                index += 1;

                let mut sub_name = name_buf[..name_len as usize].to_vec();
                sub_name.push(0);
                let mut app_key: isize = 0;
                if unsafe {
                    RegOpenKeyExW(
                        root_key,
                        sub_name.as_ptr(),
                        0,
                        KEY_READ | view,
                        &raw mut app_key,
                    )
                } != 0
                {
                    continue;
                }

                if let Some(display_name) = read_reg_string(app_key, "DisplayName") {
                    let lower = display_name.to_ascii_lowercase();
                    if lower.contains("snow shot")
                        || lower.contains("kuaika")
                        || display_name.contains("快咔")
                    {
                        if let Some(loc) = read_reg_string(app_key, "InstallLocation") {
                            let clean = loc.trim().trim_matches('"');
                            if !clean.is_empty() {
                                locations.push(clean.to_string());
                            }
                        }
                    }
                }
                unsafe { RegCloseKey(app_key) };
            }
            unsafe { RegCloseKey(root_key) };
        }
    }

    locations
}

#[cfg(not(windows))]
fn read_windows_install_locations() -> Vec<String> {
    Vec::new()
}

#[cfg(windows)]
fn os_is_process_running(process_name: &str) -> bool {
    use std::ffi::c_void;

    const TH32CS_SNAPPROCESS: u32 = 0x0000_0002;
    const INVALID_HANDLE_VALUE: isize = -1;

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
        sz_exe_file: [u16; 260],
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateToolhelp32Snapshot(dw_flags: u32, th32_process_id: u32) -> isize;
        fn Process32FirstW(h_snapshot: isize, lppe: *mut ProcessEntry32W) -> i32;
        fn Process32NextW(h_snapshot: isize, lppe: *mut ProcessEntry32W) -> i32;
        fn CloseHandle(h_object: *mut c_void) -> i32;
    }

    let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snap == INVALID_HANDLE_VALUE {
        return false;
    }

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
        sz_exe_file: [0; 260],
    };

    let target = process_name.trim_end_matches(".exe");
    let mut found = false;
    let mut ok = unsafe { Process32FirstW(snap, &raw mut entry) };
    while ok != 0 {
        let len = entry
            .sz_exe_file
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(entry.sz_exe_file.len());
        let name = String::from_utf16_lossy(&entry.sz_exe_file[..len]);
        let stem = Path::new(&name)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(&name);
        if stem.eq_ignore_ascii_case(target) {
            found = true;
            break;
        }
        ok = unsafe { Process32NextW(snap, &raw mut entry) };
    }
    unsafe { CloseHandle(snap as *mut c_void) };
    found
}

#[cfg(windows)]
fn os_process_identity(pid: u32) -> Option<(String, Option<String>)> {
    use std::ffi::c_void;

    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const STILL_ACTIVE: u32 = 259;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn OpenProcess(dw_desired_access: u32, b_inherit_handle: i32, dw_process_id: u32) -> *mut c_void;
        fn GetExitCodeProcess(h_process: *mut c_void, lp_exit_code: *mut u32) -> i32;
        fn QueryFullProcessImageNameW(
            h_process: *mut c_void,
            dw_flags: u32,
            lp_exe_name: *mut u16,
            lpdw_size: *mut u32,
        ) -> i32;
        fn CloseHandle(h_object: *mut c_void) -> i32;
    }

    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return None;
    }

    let mut exit_code = 0u32;
    let alive = unsafe { GetExitCodeProcess(handle, &raw mut exit_code) } != 0
        && exit_code == STILL_ACTIVE;
    if !alive {
        unsafe { CloseHandle(handle) };
        return None;
    }

    let mut buf = vec![0u16; 1024];
    let mut len = buf.len() as u32;
    let image_path = if unsafe { QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &raw mut len) } != 0
    {
        Some(String::from_utf16_lossy(&buf[..len as usize]))
    } else {
        None
    };
    unsafe { CloseHandle(handle) };

    let path = image_path?;
    let stem = Path::new(&path)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string();
    if stem.is_empty() {
        None
    } else {
        Some((stem, Some(path)))
    }
}

#[cfg(windows)]
fn os_kill_single_process(pid: u32) {
    use std::ffi::c_void;

    const PROCESS_TERMINATE: u32 = 0x0001;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn OpenProcess(dw_desired_access: u32, b_inherit_handle: i32, dw_process_id: u32) -> *mut c_void;
        fn TerminateProcess(h_process: *mut c_void, u_exit_code: u32) -> i32;
        fn CloseHandle(h_object: *mut c_void) -> i32;
    }

    let handle = unsafe { OpenProcess(PROCESS_TERMINATE, 0, pid) };
    if !handle.is_null() {
        unsafe {
            TerminateProcess(handle, 1);
            CloseHandle(handle);
        }
    }
}

#[cfg(target_os = "macos")]
fn os_is_process_running(process_name: &str) -> bool {
    use std::ffi::c_void;

    unsafe extern "C" {
        fn proc_listallpids(buffer: *mut c_void, buffersize: i32) -> i32;
        fn proc_pidpath(pid: i32, buffer: *mut c_void, buffersize: u32) -> i32;
    }

    let count = unsafe { proc_listallpids(std::ptr::null_mut(), 0) };
    if count <= 0 {
        return false;
    }
    let mut pids = vec![0i32; (count as usize) + 32];
    let bytes = (pids.len() * std::mem::size_of::<i32>()) as i32;
    let actual = unsafe { proc_listallpids(pids.as_mut_ptr().cast(), bytes) };
    if actual <= 0 {
        return false;
    }

    let mut path_buf = vec![0u8; 4096];
    for pid in pids.into_iter().take(actual as usize) {
        if pid <= 0 {
            continue;
        }
        let len = unsafe {
            proc_pidpath(pid, path_buf.as_mut_ptr().cast(), path_buf.len() as u32)
        };
        if len > 0 {
            let path = String::from_utf8_lossy(&path_buf[..len as usize]);
            let name = Path::new(path.as_ref())
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("");
            if name.eq_ignore_ascii_case(process_name) {
                return true;
            }
        }
    }
    false
}

#[cfg(target_os = "macos")]
fn os_process_identity(pid: u32) -> Option<(String, Option<String>)> {
    use std::ffi::c_void;

    unsafe extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
        fn proc_pidpath(pid: i32, buffer: *mut c_void, buffersize: u32) -> i32;
    }

    if unsafe { kill(pid as i32, 0) } != 0 {
        return None;
    }
    let mut path_buf = vec![0u8; 4096];
    let len = unsafe {
        proc_pidpath(
            pid as i32,
            path_buf.as_mut_ptr().cast(),
            path_buf.len() as u32,
        )
    };
    if len <= 0 {
        return None;
    }
    let path = String::from_utf8_lossy(&path_buf[..len as usize]).into_owned();
    let name = Path::new(&path)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string();
    if name.is_empty() {
        None
    } else {
        Some((name, Some(path)))
    }
}

#[cfg(target_os = "macos")]
fn os_kill_single_process(pid: u32) {
    unsafe extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    const SIGTERM: i32 = 15;
    unsafe {
        let _ = kill(pid as i32, SIGTERM);
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
fn os_is_process_running(process_name: &str) -> bool {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return false;
    };
    for entry in entries.filter_map(Result::ok) {
        let name = entry.file_name();
        if !name.to_string_lossy().chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        if let Ok(comm) = std::fs::read_to_string(entry.path().join("comm"))
            && comm.trim().eq_ignore_ascii_case(process_name)
        {
            return true;
        }
    }
    false
}

#[cfg(all(unix, not(target_os = "macos")))]
fn os_process_identity(pid: u32) -> Option<(String, Option<String>)> {
    let proc_dir = PathBuf::from("/proc").join(pid.to_string());
    let comm = std::fs::read_to_string(proc_dir.join("comm"))
        .ok()?
        .trim()
        .to_string();
    if comm.is_empty() {
        return None;
    }
    let exe = std::fs::read_link(proc_dir.join("exe"))
        .ok()
        .map(|p| p.display().to_string());
    Some((comm, exe))
}

#[cfg(all(unix, not(target_os = "macos")))]
fn os_kill_single_process(pid: u32) {
    unsafe extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    const SIGTERM: i32 = 15;
    unsafe {
        let _ = kill(pid as i32, SIGTERM);
    }
}
