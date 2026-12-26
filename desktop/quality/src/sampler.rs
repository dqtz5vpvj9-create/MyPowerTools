//! Read-only, least-privilege OS process samplers and offline fixture replay sampler.

use crate::json::JsonValue;
use crate::model::{Platform, TreeSnapshot};
use crate::process_tree::SelectionConfig;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Read-only process-tree sampler. Implementations never launch, kill, elevate, or send IPC.
pub trait ProcessSampler {
    fn sample(&self, selection: &SelectionConfig, timestamp_secs: f64) -> Result<TreeSnapshot, String>;
}

/// Offline replay sampler backed by preloaded snapshots (always marked `EvidenceSource::Fixture`).
pub struct FixtureSampler {
    snapshots: Vec<TreeSnapshot>,
    cursor: AtomicUsize,
}

impl FixtureSampler {
    pub fn from_snapshots(snapshots: Vec<TreeSnapshot>) -> Result<Self, String> {
        if snapshots.is_empty() {
            return Err("fixture sampler requires at least one snapshot".to_owned());
        }
        Ok(Self {
            snapshots,
            cursor: AtomicUsize::new(0),
        })
    }

    pub fn from_file(path: &Path) -> Result<Self, String> {
        let text = fs::read_to_string(path).map_err(|e| format!("read fixture '{}': {e}", path.display()))?;
        let json = JsonValue::parse(&text).map_err(|e| format!("parse fixture '{}': {e}", path.display()))?;
        let snapshots = parse_fixture_snapshots(&json, Platform::current())?;
        Self::from_snapshots(snapshots)
    }

    pub fn snapshots(&self) -> &[TreeSnapshot] {
        &self.snapshots
    }
}

impl ProcessSampler for FixtureSampler {
    fn sample(&self, selection: &SelectionConfig, _timestamp_secs: f64) -> Result<TreeSnapshot, String> {
        let idx = self.cursor.fetch_add(1, Ordering::Relaxed);
        let snap = self
            .snapshots
            .get(idx)
            .or_else(|| self.snapshots.last())
            .ok_or_else(|| "fixture sampler exhausted".to_owned())?;
        let filtered = crate::process_tree::select_process_tree(&snap.processes, selection, snap.platform);
        let mut out = snap.clone();
        out.processes = filtered;
        Ok(out)
    }
}

/// Parses a fixture JSON file containing either `{ "snapshots": [...] }` or a single snapshot object.
pub fn parse_fixture_snapshots(
    json: &JsonValue,
    default_platform: Platform,
) -> Result<Vec<TreeSnapshot>, String> {
    if let Some(arr) = json.get("snapshots").and_then(JsonValue::as_array) {
        let mut out = Vec::with_capacity(arr.len());
        for item in arr {
            let mut snap = TreeSnapshot::from_json(item, default_platform)?;
            snap.source = crate::model::EvidenceSource::Fixture;
            out.push(snap);
        }
        if out.is_empty() {
            return Err("fixture snapshots array is empty".to_owned());
        }
        return Ok(out);
    }
    let mut single = TreeSnapshot::from_json(json, default_platform)?;
    single.source = crate::model::EvidenceSource::Fixture;
    Ok(vec![single])
}

/// Returns the native least-privilege read-only sampler for the current OS.
pub fn native_sampler() -> Box<dyn ProcessSampler> {
    #[cfg(windows)]
    {
        Box::new(windows_sampler::WindowsSampler)
    }
    #[cfg(target_os = "macos")]
    {
        Box::new(macos_sampler::MacOsSampler)
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        Box::new(UnsupportedSampler)
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
struct UnsupportedSampler;

#[cfg(not(any(windows, target_os = "macos")))]
impl ProcessSampler for UnsupportedSampler {
    fn sample(
        &self,
        _selection: &SelectionConfig,
        timestamp_secs: f64,
    ) -> Result<TreeSnapshot, String> {
        Ok(TreeSnapshot {
            timestamp_secs,
            captured_at: crate::time_util::now_rfc3339_utc(),
            platform: Platform::current(),
            architecture: std::env::consts::ARCH.to_owned(),
            os_version: std::env::consts::OS.to_owned(),
            source: crate::model::EvidenceSource::LiveOs,
            processes: std::collections::BTreeMap::new(),
            errors: vec![crate::model::SnapshotError {
                kind: crate::model::SnapshotErrorKind::PlatformUnsupported,
                pid: None,
                process_name: None,
                message: format!(
                    "live process-tree sampling is supported on Windows and macOS only (current: {})",
                    std::env::consts::OS
                ),
                os_code: None,
            }],
        })
    }
}

#[cfg(windows)]
mod windows_sampler {
    use super::ProcessSampler;
    use crate::model::{
        EvidenceSource, Platform, ProcessSample, SnapshotError, SnapshotErrorKind, TreeSnapshot,
    };
    use crate::process_tree::{SelectionConfig, select_process_tree};
    use crate::time_util::now_rfc3339_utc;
    use std::collections::BTreeMap;
    use std::ffi::OsString;
    use std::io;
    use std::mem;
    use std::os::windows::ffi::OsStringExt;

    const TH32CS_SNAPPROCESS: u32 = 0x0000_0002;
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x0000_1000;
    const INVALID_HANDLE_VALUE: isize = -1;
    const STILL_ACTIVE: u32 = 259;
    const MAX_PATH: usize = 260;
    const ERROR_ACCESS_DENIED: i32 = 5;
    const ERROR_INVALID_PARAMETER: i32 = 87;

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
    #[derive(Clone, Copy, Default)]
    struct FileTime {
        dw_low_date_time: u32,
        dw_high_date_time: u32,
    }

    impl FileTime {
        fn to_u64(self) -> u64 {
            (u64::from(self.dw_high_date_time) << 32) | u64::from(self.dw_low_date_time)
        }
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct ProcessMemoryCountersEx {
        cb: u32,
        page_fault_count: u32,
        peak_working_set_size: usize,
        working_set_size: usize,
        quota_peak_paged_pool_usage: usize,
        quota_paged_pool_usage: usize,
        quota_peak_non_paged_pool_usage: usize,
        quota_non_paged_pool_usage: usize,
        pagefile_usage: usize,
        peak_pagefile_usage: usize,
        private_usage: usize,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateToolhelp32Snapshot(dw_flags: u32, th32_process_id: u32) -> isize;
        fn Process32FirstW(h_snapshot: isize, lppe: *mut ProcessEntry32W) -> i32;
        fn Process32NextW(h_snapshot: isize, lppe: *mut ProcessEntry32W) -> i32;
        fn OpenProcess(dw_desired_access: u32, b_inherit_handle: i32, dw_process_id: u32) -> isize;
        fn CloseHandle(h_object: isize) -> i32;
        fn GetProcessTimes(
            h_process: isize,
            lp_creation_time: *mut FileTime,
            lp_exit_time: *mut FileTime,
            lp_kernel_time: *mut FileTime,
            lp_user_time: *mut FileTime,
        ) -> i32;
        fn K32GetProcessMemoryInfo(
            process: isize,
            ppsmem_counters: *mut ProcessMemoryCountersEx,
            cb: u32,
        ) -> i32;
        fn QueryFullProcessImageNameW(
            h_process: isize,
            dw_flags: u32,
            lp_exe_name: *mut u16,
            lpdw_size: *mut u32,
        ) -> i32;
        fn GetProcessHandleCount(h_process: isize, pdw_handle_count: *mut u32) -> i32;
        fn GetExitCodeProcess(h_process: isize, lp_exit_code: *mut u32) -> i32;
    }

    struct OwnedHandle(isize);

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            if self.0 != 0 && self.0 != INVALID_HANDLE_VALUE {
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    fn utf16_nul_to_string(buf: &[u16]) -> String {
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        OsString::from_wide(&buf[..len])
            .to_string_lossy()
            .into_owned()
    }

    fn query_exe_path(handle: isize) -> Option<String> {
        let mut buf = vec![0u16; 4096];
        let mut len = buf.len() as u32;
        let ok = unsafe { QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut len) };
        if ok != 0 && len > 0 {
            Some(
                OsString::from_wide(&buf[..len as usize])
                    .to_string_lossy()
                    .into_owned(),
            )
        } else {
            None
        }
    }

    fn map_os_error(code: Option<i32>, default_kind: SnapshotErrorKind) -> SnapshotErrorKind {
        match code {
            Some(ERROR_ACCESS_DENIED) => SnapshotErrorKind::AccessDenied,
            Some(ERROR_INVALID_PARAMETER) => SnapshotErrorKind::ProcessExited,
            _ => default_kind,
        }
    }

    pub struct WindowsSampler;

    impl ProcessSampler for WindowsSampler {
        fn sample(
            &self,
            selection: &SelectionConfig,
            timestamp_secs: f64,
        ) -> Result<TreeSnapshot, String> {
            let snap_raw = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
            if snap_raw == INVALID_HANDLE_VALUE || snap_raw == 0 {
                let err = io::Error::last_os_error();
                return Err(format!("CreateToolhelp32Snapshot failed: {err}"));
            }
            let _snap_handle = OwnedHandle(snap_raw);

            let mut entry = ProcessEntry32W {
                dw_size: mem::size_of::<ProcessEntry32W>() as u32,
                cnt_usage: 0,
                th32_process_id: 0,
                th32_default_heap_id: 0,
                th32_module_id: 0,
                cnt_threads: 0,
                th32_parent_process_id: 0,
                pc_pri_class_base: 0,
                dw_flags: 0,
                sz_exe_file: [0; MAX_PATH],
            };

            let mut basic = BTreeMap::new();
            let mut ok = unsafe { Process32FirstW(snap_raw, &mut entry) };
            while ok != 0 {
                let pid = entry.th32_process_id;
                let parent_pid = entry.th32_parent_process_id;
                let name = utf16_nul_to_string(&entry.sz_exe_file);
                basic.insert(
                    pid,
                    ProcessSample {
                        pid,
                        parent_pid,
                        name,
                        exe_path: String::new(),
                        start_token: None,
                        exiting: false,
                        private_commit_bytes: None,
                        resident_bytes: None,
                        user_cpu_seconds: None,
                        kernel_cpu_seconds: None,
                        child_user_cpu_seconds: None,
                        child_kernel_cpu_seconds: None,
                        child_elapsed_tokens: None,
                        interrupt_wakeups: None,
                        package_idle_wakeups: None,
                        child_interrupt_wakeups: None,
                        child_package_idle_wakeups: None,
                        handle_count: None,
                    },
                );
                entry.dw_size = mem::size_of::<ProcessEntry32W>() as u32;
                ok = unsafe { Process32NextW(snap_raw, &mut entry) };
            }

            // When target_root is set, populate exe_path on candidates using least-privilege handle.
            if selection.target_root.is_some() {
                for (pid, sample) in &mut basic {
                    if *pid == 0 {
                        continue;
                    }
                    let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, *pid) };
                    if h == 0 {
                        continue;
                    }
                    let _owned = OwnedHandle(h);
                    if let Some(path) = query_exe_path(h) {
                        sample.exe_path = path;
                    }
                }
            }

            let mut selected = select_process_tree(&basic, selection, Platform::Windows);
            let mut errors = Vec::new();

            for (pid, sample) in &mut selected {
                let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, *pid) };
                if handle == 0 {
                    let err = io::Error::last_os_error();
                    let code = err.raw_os_error();
                    errors.push(SnapshotError {
                        kind: map_os_error(code, SnapshotErrorKind::AccessDenied),
                        pid: Some(*pid),
                        process_name: Some(sample.name.clone()),
                        message: format!(
                            "OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION) failed for PID {pid}: {err}"
                        ),
                        os_code: code.map(i64::from),
                    });
                    continue;
                }
                let _owned = OwnedHandle(handle);

                if sample.exe_path.is_empty() {
                    sample.exe_path = query_exe_path(handle).unwrap_or_else(|| sample.name.clone());
                }

                let mut creation = FileTime::default();
                let mut exit = FileTime::default();
                let mut kernel = FileTime::default();
                let mut user = FileTime::default();
                let times_ok = unsafe {
                    GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user)
                };
                if times_ok != 0 {
                    sample.start_token = Some(creation.to_u64());
                    sample.exiting = exit.to_u64() != 0;
                    sample.user_cpu_seconds = Some(user.to_u64() as f64 * 1e-7);
                    sample.kernel_cpu_seconds = Some(kernel.to_u64() as f64 * 1e-7);
                } else {
                    let err = io::Error::last_os_error();
                    let code = err.raw_os_error();
                    errors.push(SnapshotError {
                        kind: map_os_error(code, SnapshotErrorKind::CpuUnavailable),
                        pid: Some(*pid),
                        process_name: Some(sample.name.clone()),
                        message: format!("GetProcessTimes failed for PID {pid}: {err}"),
                        os_code: code.map(i64::from),
                    });
                }

                let mut exit_code: u32 = STILL_ACTIVE;
                if unsafe { GetExitCodeProcess(handle, &mut exit_code) } != 0
                    && exit_code != STILL_ACTIVE
                {
                    sample.exiting = true;
                }

                let mut mem_counters = ProcessMemoryCountersEx {
                    cb: mem::size_of::<ProcessMemoryCountersEx>() as u32,
                    ..ProcessMemoryCountersEx::default()
                };
                let mem_ok = unsafe {
                    K32GetProcessMemoryInfo(
                        handle,
                        &mut mem_counters,
                        mem::size_of::<ProcessMemoryCountersEx>() as u32,
                    )
                };
                if mem_ok != 0 {
                    // PrivateUsage = Windows private commit bytes; WorkingSetSize = resident bytes.
                    sample.private_commit_bytes = Some(mem_counters.private_usage as u64);
                    sample.resident_bytes = Some(mem_counters.working_set_size as u64);
                } else {
                    let err = io::Error::last_os_error();
                    let code = err.raw_os_error();
                    errors.push(SnapshotError {
                        kind: map_os_error(code, SnapshotErrorKind::MemoryUnavailable),
                        pid: Some(*pid),
                        process_name: Some(sample.name.clone()),
                        message: format!("K32GetProcessMemoryInfo failed for PID {pid}: {err}"),
                        os_code: code.map(i64::from),
                    });
                }

                let mut handles: u32 = 0;
                if unsafe { GetProcessHandleCount(handle, &mut handles) } != 0 {
                    sample.handle_count = Some(u64::from(handles));
                }
            }

            Ok(TreeSnapshot {
                timestamp_secs,
                captured_at: now_rfc3339_utc(),
                platform: Platform::Windows,
                architecture: std::env::consts::ARCH.to_owned(),
                os_version: std::env::consts::OS.to_owned(),
                source: EvidenceSource::LiveOs,
                processes: selected,
                errors,
            })
        }
    }
}

#[cfg(target_os = "macos")]
mod macos_sampler {
    use super::ProcessSampler;
    use crate::model::{
        EvidenceSource, Platform, ProcessSample, SnapshotError, SnapshotErrorKind, TreeSnapshot,
    };
    use crate::process_tree::{SelectionConfig, select_process_tree};
    use crate::time_util::now_rfc3339_utc;
    use std::collections::BTreeMap;
    use std::ffi::{c_char, c_int, c_void};
    use std::io;
    use std::mem;
    use std::path::Path;
    use std::process::Command;
    use std::sync::OnceLock;

    const RUSAGE_INFO_V1: c_int = 1;
    const RTLD_LAZY: c_int = 1;
    const EPERM: i32 = 1;
    const ESRCH: i32 = 3;
    const EACCES: i32 = 13;

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct MachTimebaseInfo {
        numer: u32,
        denom: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct RusageInfoV1 {
        uuid: [u8; 16],
        user_time: u64,
        system_time: u64,
        package_idle_wakeups: u64,
        interrupt_wakeups: u64,
        pageins: u64,
        wired_size: u64,
        resident_size: u64,
        physical_footprint: u64,
        start_abstime: u64,
        exit_abstime: u64,
        child_user_time: u64,
        child_system_time: u64,
        child_package_idle_wakeups: u64,
        child_interrupt_wakeups: u64,
        child_pageins: u64,
        child_elapsed_abstime: u64,
    }

    type ProcPidRusageFn = unsafe extern "C" fn(c_int, c_int, *mut RusageInfoV1) -> c_int;

    unsafe extern "C" {
        fn mach_timebase_info(info: *mut MachTimebaseInfo) -> c_int;
        fn dlopen(filename: *const c_char, flag: c_int) -> *mut c_void;
        fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    }

    fn seconds_per_mach_tick() -> Result<f64, String> {
        static CACHE: OnceLock<Result<f64, String>> = OnceLock::new();
        CACHE
            .get_or_init(|| {
                let mut info = MachTimebaseInfo::default();
                let rc = unsafe { mach_timebase_info(&mut info) };
                if rc != 0 || info.numer == 0 || info.denom == 0 {
                    return Err(format!("mach_timebase_info failed (rc={rc})"));
                }
                Ok(f64::from(info.numer) / f64::from(info.denom) / 1e9)
            })
            .clone()
    }

    fn proc_pid_rusage_fn() -> Result<ProcPidRusageFn, String> {
        static FN_ADDR: OnceLock<Result<usize, String>> = OnceLock::new();
        let addr = FN_ADDR
            .get_or_init(|| {
                let handle = unsafe { dlopen(c"/usr/lib/libproc.dylib".as_ptr(), RTLD_LAZY) };
                if handle.is_null() {
                    return Err("dlopen(/usr/lib/libproc.dylib) failed".to_owned());
                }
                let sym = unsafe { dlsym(handle, c"proc_pid_rusage".as_ptr()) };
                if sym.is_null() {
                    return Err("dlsym(proc_pid_rusage) failed".to_owned());
                }
                Ok(sym as usize)
            })
            .clone()?;
        Ok(unsafe { mem::transmute::<usize, ProcPidRusageFn>(addr) })
    }

    fn split_ws_limit(line: &str, max_parts: usize) -> Vec<&str> {
        let mut parts = Vec::with_capacity(max_parts);
        let mut rest = line.trim_start();
        while parts.len() + 1 < max_parts {
            if rest.is_empty() {
                break;
            }
            let end = rest
                .find(|c: char| c.is_ascii_whitespace())
                .unwrap_or(rest.len());
            parts.push(&rest[..end]);
            rest = rest[end..].trim_start();
        }
        if !rest.is_empty() {
            parts.push(rest.trim_end());
        }
        parts
    }

    pub struct MacOsSampler;

    impl ProcessSampler for MacOsSampler {
        fn sample(
            &self,
            selection: &SelectionConfig,
            timestamp_secs: f64,
        ) -> Result<TreeSnapshot, String> {
            let output = Command::new("ps")
                .args(["-axo", "pid,ppid,time,rss,comm"])
                .output()
                .map_err(|e| format!("failed to run ps: {e}"))?;
            if !output.status.success() {
                return Err(format!("ps exited with status {}", output.status));
            }
            let stdout = String::from_utf8_lossy(&output.stdout);
            let mut all = BTreeMap::new();
            for line in stdout.lines().skip(1) {
                let parts = split_ws_limit(line, 5);
                if parts.len() != 5 {
                    continue;
                }
                let Ok(pid) = parts[0].parse::<u32>() else {
                    continue;
                };
                let Ok(parent_pid) = parts[1].parse::<u32>() else {
                    continue;
                };
                let rss_kib = parts[3].parse::<u64>().ok();
                let exe_path = parts[4].to_owned();
                let name = Path::new(&exe_path)
                    .file_name()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_else(|| exe_path.clone());
                all.insert(
                    pid,
                    ProcessSample {
                        pid,
                        parent_pid,
                        name,
                        exe_path,
                        start_token: None,
                        exiting: false,
                        private_commit_bytes: None,
                        resident_bytes: rss_kib.map(|k| k.saturating_mul(1024)),
                        user_cpu_seconds: None,
                        kernel_cpu_seconds: None,
                        child_user_cpu_seconds: None,
                        child_kernel_cpu_seconds: None,
                        child_elapsed_tokens: None,
                        interrupt_wakeups: None,
                        package_idle_wakeups: None,
                        child_interrupt_wakeups: None,
                        child_package_idle_wakeups: None,
                        handle_count: None,
                    },
                );
            }

            let mut selected = select_process_tree(&all, selection, Platform::MacOs);
            let mut errors = Vec::new();
            let tick_secs = seconds_per_mach_tick();
            let rusage_fn = proc_pid_rusage_fn();

            match (tick_secs, rusage_fn) {
                (Ok(spt), Ok(func)) => {
                    for (pid, sample) in &mut selected {
                        let mut info = RusageInfoV1::default();
                        let rc = unsafe { func(*pid as c_int, RUSAGE_INFO_V1, &mut info) };
                        if rc != 0 {
                            let err = io::Error::last_os_error();
                            let code = err.raw_os_error();
                            let kind = match code {
                                Some(EPERM) | Some(EACCES) => {
                                    SnapshotErrorKind::PermissionRestricted
                                }
                                Some(ESRCH) => SnapshotErrorKind::ProcessExited,
                                _ => SnapshotErrorKind::MemoryUnavailable,
                            };
                            errors.push(SnapshotError {
                                kind,
                                pid: Some(*pid),
                                process_name: Some(sample.name.clone()),
                                message: format!("proc_pid_rusage failed for PID {pid}: {err}"),
                                os_code: code.map(i64::from),
                            });
                            continue;
                        }
                        sample.start_token = Some(info.start_abstime);
                        sample.exiting = info.exit_abstime != 0;
                        sample.private_commit_bytes = Some(info.physical_footprint);
                        sample.resident_bytes = Some(info.resident_size);
                        sample.user_cpu_seconds = Some(info.user_time as f64 * spt);
                        sample.kernel_cpu_seconds = Some(info.system_time as f64 * spt);
                        sample.child_user_cpu_seconds = Some(info.child_user_time as f64 * spt);
                        sample.child_kernel_cpu_seconds = Some(info.child_system_time as f64 * spt);
                        sample.child_elapsed_tokens = Some(info.child_elapsed_abstime);
                        sample.interrupt_wakeups = Some(info.interrupt_wakeups);
                        sample.package_idle_wakeups = Some(info.package_idle_wakeups);
                        sample.child_interrupt_wakeups = Some(info.child_interrupt_wakeups);
                        sample.child_package_idle_wakeups = Some(info.child_package_idle_wakeups);
                    }
                }
                (Err(e), _) | (_, Err(e)) => {
                    errors.push(SnapshotError {
                        kind: SnapshotErrorKind::CommandFailed,
                        pid: None,
                        process_name: None,
                        message: e,
                        os_code: None,
                    });
                }
            }

            Ok(TreeSnapshot {
                timestamp_secs,
                captured_at: now_rfc3339_utc(),
                platform: Platform::MacOs,
                architecture: std::env::consts::ARCH.to_owned(),
                os_version: std::env::consts::OS.to_owned(),
                source: EvidenceSource::LiveOs,
                processes: selected,
                errors,
            })
        }
    }
}
