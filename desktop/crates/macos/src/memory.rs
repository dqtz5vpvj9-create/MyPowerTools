//! Process-group physical footprint accounting and hidden-window memory trimming.
//!
//! Direct port of:
//! - `native/macos/MptMacNative/MemoryFootprint.hpp`
//! - `src/MyPowerTools.Shell.Avalonia/Services/MacWindowMemory.cs`
//! - `MptInstalledAppPath` / `MptMemoryLabel` from `native/macos/MptMacNative/MptMacNative.mm`

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Process identity entry matching `mpt::memory::Process`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessEntry {
    pub pid: i32,
    pub parent: i32,
    pub started: u64,
    pub executable: String,
}

/// Map of `pid -> ProcessEntry` matching `mpt::memory::Processes`.
pub type ProcessMap = BTreeMap<i32, ProcessEntry>;

/// One process row in a footprint snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FootprintRow {
    pub process: ProcessEntry,
    pub bytes: u64,
}

/// Consistent footprint snapshot across the app bundle and its descendants.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FootprintSnapshot {
    pub rows: Vec<FootprintRow>,
    pub total: u64,
}

/// Selects processes whose executable lives inside `app_path/` plus all of their descendants.
///
/// Rejects empty, relative, or trailing-slash `app_path` values so unrelated installs
/// (such as `MyPowerTools.app.bak`) are never matched.
pub fn select_process_group(processes: &[ProcessEntry], app_path: &str) -> ProcessMap {
    let mut result = ProcessMap::new();
    if app_path.is_empty() || !app_path.starts_with('/') || app_path.ends_with('/') {
        return result;
    }
    let prefix = format!("{app_path}/");
    for proc_entry in processes {
        if proc_entry.executable.starts_with(&prefix) {
            result.insert(proc_entry.pid, proc_entry.clone());
        }
    }
    // Include helpers spawned outside the bundle even when the process list is unordered.
    loop {
        let before = result.len();
        for proc_entry in processes {
            if result.contains_key(&proc_entry.parent) {
                result
                    .entry(proc_entry.pid)
                    .or_insert_with(|| proc_entry.clone());
            }
        }
        if result.len() == before {
            return result;
        }
    }
}

/// Measures a consistent footprint snapshot for `owner_pid`'s process group.
///
/// Returns `None` if `owner_pid` is absent, any process reading fails, or the process
/// group changed between the initial and final enumerations.
pub fn measure_group<E, R>(
    owner_pid: i32,
    mut enumerate: E,
    mut read_bytes: R,
) -> Option<FootprintSnapshot>
where
    E: FnMut() -> ProcessMap,
    R: FnMut(i32) -> Option<u64>,
{
    let group = enumerate();
    if !group.contains_key(&owner_pid) {
        return None;
    }
    let mut rows = Vec::with_capacity(group.len());
    let mut total = 0u64;
    for (&pid, proc_entry) in &group {
        let bytes = read_bytes(pid)?;
        total = total.checked_add(bytes)?;
        rows.push(FootprintRow {
            process: proc_entry.clone(),
            bytes,
        });
    }
    if enumerate() != group {
        return None;
    }
    rows.sort_by(|a, b| {
        b.bytes
            .cmp(&a.bytes)
            .then_with(|| a.process.pid.cmp(&b.process.pid))
    });
    Some(FootprintSnapshot { rows, total })
}

/// Localized display label for known MyPowerTools helper executables.
pub fn memory_process_label(exe_name: &str, zh_locale: bool) -> String {
    match (exe_name, zh_locale) {
        ("MyPowerTools.Shell.Avalonia", true) => "应用界面".to_owned(),
        ("MyPowerTools.Shell.Avalonia", false) => "Window".to_owned(),
        ("MyPowerTools.Runner", true) => "工具与快捷键".to_owned(),
        ("MyPowerTools.Runner", false) => "Runner".to_owned(),
        ("MyPowerTools.ServiceManager", true) => "服务管理器".to_owned(),
        ("MyPowerTools.ServiceManager", false) => "Service manager".to_owned(),
        ("RemoteNotifications.Service", true) => "远程通知".to_owned(),
        ("RemoteNotifications.Service", false) => "Remote notifications".to_owned(),
        ("MPTAndroidTools.Runtime", true) => "Android 工具".to_owned(),
        ("MPTAndroidTools.Runtime", false) => "Android tools".to_owned(),
        ("", true) => "子进程".to_owned(),
        ("", false) => "Child process".to_owned(),
        (other, _) => other.to_owned(),
    }
}

/// Extracts the enclosing `.app` bundle path from a helper executable path.
pub fn installed_app_path_from_executable(executable: &str) -> Option<String> {
    let idx = executable.rfind("/Contents/MacOS/Helpers/")?;
    let app = &executable[..idx];
    if app.ends_with(".app") {
        Some(app.to_owned())
    } else {
        None
    }
}

/// Resolves the physical `.app` path for the running helper executable on macOS.
pub fn installed_app_path() -> Option<String> {
    let exe = std::env::current_exe().ok()?;
    let resolved = fs::canonicalize(exe).ok()?;
    installed_app_path_from_executable(&resolved.to_string_lossy())
}

/// Takes a live `libproc` physical footprint snapshot on macOS (`None` off macOS).
pub fn current_memory_snapshot(app_path: &str) -> Option<FootprintSnapshot> {
    #[cfg(target_os = "macos")]
    {
        macos::current_snapshot(app_path)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = app_path;
        None
    }
}

/// Returns the native physical memory footprint (`ri_phys_footprint`) in bytes for `pid`
/// via Darwin `libproc` (`proc_pid_rusage` with `RUSAGE_INFO_V0`).
///
/// Performs a single non-blocking syscall with no process spawning or polling.
/// Returns `None` when `pid` is `0`, exceeds `i32::MAX`, does not refer to a live
/// accessible process, has exited, or when running on a non-macOS platform.
pub fn process_private_bytes(pid: u32) -> Option<u64> {
    let pid_i32 = i32::try_from(pid).ok()?;
    if pid_i32 <= 0 {
        return None;
    }
    #[cfg(target_os = "macos")]
    {
        macos::read_process_footprint(pid_i32)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = pid_i32;
        None
    }
}

/// Asks Darwin's malloc zone to release unused discardable pages (`malloc_zone_pressure_relief`).
pub fn relieve_malloc_pressure() -> usize {
    #[cfg(target_os = "macos")]
    {
        macos::relieve_malloc_pressure()
    }
    #[cfg(not(target_os = "macos"))]
    {
        0
    }
}

/// Default hidden-window trim preference matching `MacMemoryPreference.DefaultEnabled`.
pub fn default_memory_trim_enabled(compact_bundle: bool, physical_memory_bytes: u64) -> bool {
    const GIB: u64 = 1024 * 1024 * 1024;
    if compact_bundle {
        return true;
    }
    physical_memory_bytes > 0 && physical_memory_bytes <= 8 * GIB
}

/// Persistent preference for hidden-window discardable cache trimming.
#[derive(Debug, Clone)]
pub struct MacMemoryPreference {
    path: PathBuf,
    default_enabled: bool,
    enabled: bool,
}

impl MacMemoryPreference {
    pub fn load(path: PathBuf, default_enabled: bool) -> Self {
        let enabled = match fs::read_to_string(&path) {
            Ok(text) => match text.trim() {
                "1" | "true" => true,
                "0" | "false" => false,
                _ => default_enabled,
            },
            Err(_) => default_enabled,
        };
        Self {
            path,
            default_enabled,
            enabled,
        }
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    pub fn default_enabled(&self) -> bool {
        self.default_enabled
    }

    /// Saves a preference change, returning `true` only when the value actually changed.
    pub fn save(&mut self, enabled: bool) -> Result<bool, std::io::Error> {
        let changed = self.enabled != enabled;
        self.enabled = enabled;
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&self.path, if enabled { "1" } else { "0" })?;
        Ok(changed)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Cancellation token returned by a [`WindowMemoryController`] scheduler.
pub trait CancelHandle {
    fn cancel(&mut self);
}

/// State machine coordinating application-hide and window-minimize cache trimming.
///
/// Mirrors `src/MyPowerTools.Shell.Avalonia/Services/MacWindowMemory.cs`:
/// - Both application hide and window hide/minimize share one debounced trim timer.
/// - Both must clear to leave the hidden state and cancel queued work.
/// - Stale timer firings from superseded generations are ignored.
/// - Disposing cancels pending work and calls `restore` exactly once.
pub struct WindowMemoryController<S, C, T, R>
where
    S: FnMut(u64) -> C,
    C: CancelHandle,
    T: FnMut(),
    R: FnMut(),
{
    schedule: S,
    trim: T,
    restore: R,
    pending: Option<(u64, C)>,
    application_hidden: bool,
    window_hidden: bool,
    hidden: bool,
    disposed: bool,
    generation: u64,
}

impl<S, C, T, R> WindowMemoryController<S, C, T, R>
where
    S: FnMut(u64) -> C,
    C: CancelHandle,
    T: FnMut(),
    R: FnMut(),
{
    pub fn new(schedule: S, trim: T, restore: R) -> Self {
        Self {
            schedule,
            trim,
            restore,
            pending: None,
            application_hidden: false,
            window_hidden: false,
            hidden: false,
            disposed: false,
            generation: 0,
        }
    }

    pub fn is_hidden(&self) -> bool {
        self.hidden
    }

    pub fn set_window_hidden(&mut self, hidden: bool) {
        self.window_hidden = hidden;
        self.update_visibility();
    }

    pub fn set_application_hidden(&mut self, hidden: bool) {
        self.application_hidden = hidden;
        self.update_visibility();
    }

    /// Invoked when the scheduled timer for `generation` fires.
    pub fn fire_scheduled(&mut self, generation: u64) {
        if self.disposed || !self.hidden || self.generation != generation {
            return;
        }
        if self.pending.as_ref().map(|(g, _)| *g) != Some(generation) {
            return;
        }
        self.pending = None;
        (self.trim)();
    }

    /// Cancels pending trims and invokes `restore` once.
    pub fn dispose(&mut self) {
        if self.disposed {
            return;
        }
        self.disposed = true;
        if let Some((_, mut handle)) = self.pending.take() {
            handle.cancel();
        }
        (self.restore)();
    }

    fn update_visibility(&mut self) {
        let hidden = self.application_hidden || self.window_hidden;
        if self.disposed || hidden == self.hidden {
            return;
        }
        self.hidden = hidden;
        self.generation += 1;
        if let Some((_, mut old)) = self.pending.take() {
            old.cancel();
        }
        if !hidden {
            return;
        }
        let token = self.generation;
        let handle = (self.schedule)(token);
        self.pending = Some((token, handle));
    }
}

impl<S, C, T, R> Drop for WindowMemoryController<S, C, T, R>
where
    S: FnMut(u64) -> C,
    C: CancelHandle,
    T: FnMut(),
    R: FnMut(),
{
    fn drop(&mut self) {
        self.dispose();
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use std::ffi::CStr;

    use super::{FootprintSnapshot, ProcessEntry, ProcessMap, measure_group, select_process_group};

    const PROC_UID_ONLY: u32 = 4;
    const PROC_PIDTBSDINFO: i32 = 3;
    const PROC_PIDPATHINFO_MAXSIZE: usize = 4096;
    const RUSAGE_INFO_V0: i32 = 0;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct ProcBsdInfo {
        pbi_flags: u32,
        pbi_status: u32,
        pbi_xstatus: u32,
        pbi_pid: u32,
        pbi_ppid: u32,
        pbi_uid: u32,
        pbi_gid: u32,
        pbi_ruid: u32,
        pbi_rgid: u32,
        pbi_svuid: u32,
        pbi_svgid: u32,
        rfu_1: u32,
        pbi_comm: [u8; 16],
        pbi_name: [u8; 32],
        pbi_nfiles: u32,
        pbi_pgid: u32,
        pbi_pjobc: u32,
        e_tdev: u32,
        e_tpgid: u32,
        pbi_nice: i32,
        pbi_start_tvsec: u64,
        pbi_start_tvusec: u64,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct RusageInfoV0 {
        ri_uuid: [u8; 16],
        ri_user_time: u64,
        ri_system_time: u64,
        ri_pkg_idle_wkups: u64,
        ri_interrupt_wkups: u64,
        ri_pageins: u64,
        ri_wired_size: u64,
        ri_resident_size: u64,
        ri_phys_footprint: u64,
        ri_proc_start_abstime: u64,
        ri_proc_exit_abstime: u64,
    }

    // Compile-time Darwin ABI verification.
    const _: () = assert!(std::mem::size_of::<ProcBsdInfo>() == 136);
    const _: () = assert!(std::mem::size_of::<RusageInfoV0>() == 96);

    unsafe extern "C" {
        fn geteuid() -> u32;
        fn getpid() -> i32;
        fn proc_listpids(pid_type: u32, typeinfo: u32, buffer: *mut i32, buffersize: i32) -> i32;
        fn proc_pidinfo(
            pid: i32,
            flavor: i32,
            arg: u64,
            buffer: *mut std::ffi::c_void,
            buffersize: i32,
        ) -> i32;
        fn proc_pidpath(pid: i32, buffer: *mut u8, buffersize: u32) -> i32;
        fn proc_pid_rusage(pid: i32, flavor: i32, buffer: *mut std::ffi::c_void) -> i32;
        fn malloc_zone_pressure_relief(zone: *mut std::ffi::c_void, goal: usize) -> usize;
    }

    fn current_group(app_path: &str) -> ProcessMap {
        let uid = unsafe { geteuid() };
        let needed = unsafe { proc_listpids(PROC_UID_ONLY, uid, std::ptr::null_mut(), 0) };
        if needed <= 0 {
            return ProcessMap::new();
        }
        let mut pids = vec![0i32; (needed as usize / std::mem::size_of::<i32>()) + 64];
        let capacity = (pids.len() * std::mem::size_of::<i32>()) as i32;
        let length = unsafe { proc_listpids(PROC_UID_ONLY, uid, pids.as_mut_ptr(), capacity) };
        if length <= 0 || length >= capacity {
            return ProcessMap::new();
        }
        pids.truncate(length as usize / std::mem::size_of::<i32>());

        let mut all = Vec::with_capacity(pids.len());
        let mut path_buf = [0u8; PROC_PIDPATHINFO_MAXSIZE];
        for pid in pids {
            if pid <= 0 {
                continue;
            }
            let mut bsd = std::mem::MaybeUninit::<ProcBsdInfo>::zeroed();
            let size = std::mem::size_of::<ProcBsdInfo>() as i32;
            let got =
                unsafe { proc_pidinfo(pid, PROC_PIDTBSDINFO, 0, bsd.as_mut_ptr().cast(), size) };
            if got != size {
                continue;
            }
            let bsd = unsafe { bsd.assume_init() };
            let path_len =
                unsafe { proc_pidpath(pid, path_buf.as_mut_ptr(), path_buf.len() as u32) };
            let executable = if path_len > 0 {
                CStr::from_bytes_until_nul(
                    &path_buf[..=(path_len as usize).min(path_buf.len() - 1)],
                )
                .map(|c| c.to_string_lossy().into_owned())
                .unwrap_or_else(|_| {
                    String::from_utf8_lossy(&path_buf[..path_len as usize]).into_owned()
                })
            } else {
                String::new()
            };
            all.push(ProcessEntry {
                pid,
                parent: bsd.pbi_ppid as i32,
                started: bsd
                    .pbi_start_tvsec
                    .saturating_mul(1_000_000)
                    .saturating_add(bsd.pbi_start_tvusec),
                executable,
            });
        }
        select_process_group(&all, app_path)
    }

    pub(super) fn read_process_footprint(pid: i32) -> Option<u64> {
        if pid <= 0 {
            return None;
        }
        let mut info = std::mem::MaybeUninit::<RusageInfoV0>::zeroed();
        // SAFETY: `RusageInfoV0` matches Darwin's 96-byte `rusage_info_v0` layout.
        let rc = unsafe { proc_pid_rusage(pid, RUSAGE_INFO_V0, info.as_mut_ptr().cast()) };
        if rc != 0 {
            return None;
        }
        // SAFETY: `proc_pid_rusage` returned 0 and initialized the full struct.
        let info = unsafe { info.assume_init() };
        if info.ri_proc_start_abstime == 0 || info.ri_proc_exit_abstime != 0 {
            return None;
        }
        Some(info.ri_phys_footprint)
    }

    pub fn current_snapshot(app_path: &str) -> Option<FootprintSnapshot> {
        let owner_pid = unsafe { getpid() };
        measure_group(
            owner_pid,
            || current_group(app_path),
            read_process_footprint,
        )
    }

    pub fn relieve_malloc_pressure() -> usize {
        unsafe { malloc_zone_pressure_relief(std::ptr::null_mut(), 0) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::rc::Rc;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn group_selection_and_consistent_measurement_match_cpp_test() {
        let app = "/Apps/MyPowerTools.app";
        let processes = vec![
            ProcessEntry {
                pid: 50,
                parent: 40,
                started: 123,
                executable: "/usr/bin/child".into(),
            },
            ProcessEntry {
                pid: 40,
                parent: 10,
                started: 100,
                executable: "/usr/bin/tool".into(),
            },
            ProcessEntry {
                pid: 30,
                parent: 1,
                started: 90,
                executable: "/Apps/MyPowerTools.app.bak/Contents/MacOS/MyPowerTools.Runner".into(),
            },
            ProcessEntry {
                pid: 20,
                parent: 1,
                started: 80,
                executable: format!("{app}/Contents/MacOS/Service"),
            },
            ProcessEntry {
                pid: 10,
                parent: 1,
                started: 70,
                executable: format!("{app}/Contents/MacOS/Runner"),
            },
        ];

        let selected = select_process_group(&processes, app);
        assert_eq!(selected.len(), 4);
        assert!(!selected.contains_key(&30));
        assert!(selected.contains_key(&50));
        assert!(select_process_group(&processes, "").is_empty());
        assert!(select_process_group(&processes, "relative/app").is_empty());
        assert!(select_process_group(&processes, "/Apps/MyPowerTools.app/").is_empty());

        let snapshot = measure_group(10, || selected.clone(), |pid| Some(pid as u64)).unwrap();
        assert_eq!(snapshot.total, 120);
        assert_eq!(snapshot.rows[0].process.pid, 50);

        assert!(measure_group(30, || selected.clone(), |pid| Some(pid as u64)).is_none());
        assert!(measure_group(10, || selected.clone(), |_| None).is_none());

        // Group mutation between initial and final enumeration invalidates snapshot.
        let mut mutated = selected.clone();
        let mut calls = 0;
        let unstable = measure_group(
            10,
            || {
                calls += 1;
                if calls == 2 {
                    mutated.get_mut(&40).unwrap().started += 1;
                }
                mutated.clone()
            },
            |pid| Some(pid as u64),
        );
        assert!(unstable.is_none());
    }

    #[test]
    fn memory_preference_defaults_and_persistence() {
        const GIB: u64 = 1024 * 1024 * 1024;
        assert!(default_memory_trim_enabled(false, 8 * GIB));
        assert!(!default_memory_trim_enabled(false, 16 * GIB));
        assert!(!default_memory_trim_enabled(false, 0));
        assert!(default_memory_trim_enabled(true, 16 * GIB));

        let path = std::env::temp_dir().join(format!(
            "mpt-macos-mem-pref-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut pref = MacMemoryPreference::load(path.clone(), true);
        assert!(pref.enabled());
        assert!(pref.save(false).unwrap());
        assert!(!pref.save(false).unwrap());
        assert!(!MacMemoryPreference::load(path.clone(), true).enabled());
        assert!(pref.save(true).unwrap());
        assert!(MacMemoryPreference::load(path.clone(), false).enabled());
        fs::write(&path, "truncated").unwrap();
        assert!(!MacMemoryPreference::load(path.clone(), false).enabled());
        let _ = fs::remove_file(&path);
    }

    struct FlagCancel(Rc<Cell<u32>>);
    impl CancelHandle for FlagCancel {
        fn cancel(&mut self) {
            self.0.set(self.0.get() + 1);
        }
    }

    #[test]
    fn window_memory_controller_debounces_cancels_and_requires_both_clear() {
        let scheduled = Rc::new(Cell::new(Vec::<u64>::new()));
        let trims = Rc::new(Cell::new(0u32));
        let restores = Rc::new(Cell::new(0u32));
        let cancels = Rc::new(Cell::new(0u32));

        let sched_cb = Rc::clone(&scheduled);
        let trims_cb = Rc::clone(&trims);
        let restores_cb = Rc::clone(&restores);
        let cancels_cb = Rc::clone(&cancels);

        let mut ctrl = WindowMemoryController::new(
            move |gen_id| {
                let mut v = sched_cb.take();
                v.push(gen_id);
                sched_cb.set(v);
                FlagCancel(Rc::clone(&cancels_cb))
            },
            move || trims_cb.set(trims_cb.get() + 1),
            move || restores_cb.set(restores_cb.get() + 1),
        );

        // Hiding app and window share one timer; clearing only app keeps it hidden.
        ctrl.set_application_hidden(true);
        ctrl.set_window_hidden(true);
        ctrl.set_application_hidden(false);
        assert!(ctrl.is_hidden());
        let first_gens = scheduled.take();
        assert_eq!(first_gens.len(), 1);
        let g1 = first_gens[0];
        scheduled.set(first_gens);

        ctrl.fire_scheduled(g1);
        ctrl.fire_scheduled(g1);
        assert_eq!(trims.get(), 1);

        // Clearing window restores; re-hiding queues a fresh generation and invalidates old.
        ctrl.set_window_hidden(false);
        assert!(!ctrl.is_hidden());
        ctrl.set_window_hidden(true);
        ctrl.set_window_hidden(false);
        ctrl.set_window_hidden(true);
        let all_gens = scheduled.take();
        assert_eq!(all_gens.len(), 3);
        let stale = all_gens[1];
        let current = all_gens[2];
        ctrl.fire_scheduled(stale);
        assert_eq!(trims.get(), 1);

        ctrl.dispose();
        ctrl.dispose();
        ctrl.fire_scheduled(current);
        assert_eq!(trims.get(), 1);
        assert_eq!(restores.get(), 1);
        assert_eq!(cancels.get(), 2);
    }

    #[test]
    fn installed_app_path_parses_helper_bundle() {
        assert_eq!(
            installed_app_path_from_executable(
                "/Applications/MyPowerTools.app/Contents/MacOS/Helpers/MyPowerTools Runner.app/Contents/MacOS/MyPowerTools.Runner"
            ),
            Some("/Applications/MyPowerTools.app".to_owned())
        );
        assert_eq!(
            installed_app_path_from_executable("/usr/local/bin/mpt"),
            None
        );
        assert_eq!(
            memory_process_label("MyPowerTools.Runner", true),
            "工具与快捷键"
        );
        assert_eq!(memory_process_label("MyPowerTools.Runner", false), "Runner");
    }

    #[test]
    fn process_private_bytes_rejects_invalid_pids_and_is_none_off_macos() {
        assert_eq!(process_private_bytes(0), None);
        assert_eq!(process_private_bytes(u32::MAX), None);
        #[cfg(not(target_os = "macos"))]
        assert_eq!(process_private_bytes(std::process::id()), None);
        #[cfg(target_os = "macos")]
        assert!(process_private_bytes(std::process::id()).is_some_and(|bytes| bytes > 0));
    }
}
