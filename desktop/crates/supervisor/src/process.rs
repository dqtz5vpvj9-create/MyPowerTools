use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use tokio::process::{Child, ChildStderr, ChildStdout, Command};

use crate::store::is_fully_qualified_os_path;
use crate::time::{now_rfc3339, parse_rfc3339, times_match};
use crate::types::{UnitRuntimeState, UnitSpec};

const INSTANCE_MARKER_VAR: &str = "MPT_DATA_ROOT";

/// A freshly spawned external worker process with redirected stdout/stderr streams.
pub struct SpawnedProcess {
    pub pid: u32,
    pub start_time_iso: String,
    pub child: Child,
    pub stdout: Option<ChildStdout>,
    pub stderr: Option<ChildStderr>,
}

/// Quotes one Windows command-line argument according to CRT / `CommandLineToArgvW` rules.
///
/// Matches legacy `BreakawayProcessStarter.QuoteIfNeeded`.
pub fn quote_windows_arg(value: &str) -> String {
    if !value.is_empty() && !value.chars().any(|c| c.is_whitespace() || c == '"') {
        return value.to_owned();
    }

    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    let mut slashes = 0usize;
    for ch in value.chars() {
        if ch == '\\' {
            slashes += 1;
            continue;
        }
        if ch == '"' {
            for _ in 0..(slashes * 2 + 1) {
                out.push('\\');
            }
            out.push('"');
            slashes = 0;
            continue;
        }
        for _ in 0..slashes {
            out.push('\\');
        }
        slashes = 0;
        out.push(ch);
    }
    for _ in 0..(slashes * 2) {
        out.push('\\');
    }
    out.push('"');
    out
}

/// Spawns an external worker unit detached from console/job where permitted.
///
/// On Windows, uses `CREATE_BREAKAWAY_FROM_JOB | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW`
/// and falls back to `CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW` if the parent job forbids
/// breakaway (`ERROR_ACCESS_DENIED`). Never uses `CREATE_NEW_CONSOLE`.
pub fn spawn_external(spec: &UnitSpec) -> std::io::Result<SpawnedProcess> {
    if spec.exec.trim().is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("unit '{}' has empty exec path", spec.id),
        ));
    }

    let spawn_with_flags = |breakaway: bool| -> std::io::Result<Child> {
        let mut cmd = Command::new(&spec.exec);
        cmd.args(&spec.arguments)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(false);
        if let Some(dir) = spec.working_directory.as_deref()
            && !dir.trim().is_empty()
        {
            cmd.current_dir(dir);
        }
        for (k, v) in &spec.environment {
            cmd.env(k, v);
        }
        #[cfg(windows)]
        {
            const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
            const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            let flags = if breakaway {
                CREATE_BREAKAWAY_FROM_JOB | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW
            } else {
                CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW
            };
            cmd.creation_flags(flags);
        }
        #[cfg(unix)]
        {
            let _ = breakaway;
            cmd.process_group(0);
        }
        #[cfg(not(any(windows, unix)))]
        {
            let _ = breakaway;
        }
        cmd.spawn()
    };

    let mut child = match spawn_with_flags(true) {
        Ok(child) => child,
        #[cfg(windows)]
        Err(err) if err.raw_os_error() == Some(5) => spawn_with_flags(false)?,
        Err(err) => return Err(err),
    };

    let pid = child.id().unwrap_or(0);
    let start_time_iso = if pid > 0 {
        query_process_start_time(pid).unwrap_or_else(now_rfc3339)
    } else {
        now_rfc3339()
    };
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();

    Ok(SpawnedProcess {
        pid,
        start_time_iso,
        child,
        stdout,
        stderr,
    })
}

/// Checks whether a live OS process matches the persisted runtime state and spec identity.
pub fn process_identity_matches(pid: u32, persisted: &UnitRuntimeState, spec: &UnitSpec) -> bool {
    if pid == 0 || !process_alive(pid) {
        return false;
    }
    if !persisted.process_start_time_iso.trim().is_empty() {
        let Some(expected) = parse_rfc3339(&persisted.process_start_time_iso) else {
            return false;
        };
        let Some(actual) = query_process_start_time(pid).and_then(|s| parse_rfc3339(&s)) else {
            return false;
        };
        if !times_match(actual, expected, Duration::from_secs(1)) {
            return false;
        }
    }
    !is_fully_qualified_os_path(&spec.exec) || process_matches_spec(pid, spec)
}

/// Returns live OS PIDs matching `spec` exactly (declining non-rooted executable paths).
pub fn find_matching_pids(spec: &UnitSpec) -> Vec<u32> {
    if !is_fully_qualified_os_path(&spec.exec) {
        return Vec::new();
    }
    enumerate_pids()
        .into_iter()
        .filter(|&pid| process_matches_spec(pid, spec))
        .collect()
}

/// Returns `true` when `pid` is live and matches `spec`'s rooted image, arguments, owner/session,
/// and readable `MPT_DATA_ROOT` environment marker.
pub fn process_matches_spec(pid: u32, spec: &UnitSpec) -> bool {
    if pid == 0 || !is_fully_qualified_os_path(&spec.exec) || !process_alive(pid) {
        return false;
    }
    platform::process_matches_spec_impl(pid, spec)
}

/// Returns `true` if OS process `pid` is currently alive (and not a zombie on Linux).
pub fn process_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    platform::process_alive_impl(pid)
}

/// Queries the process creation timestamp formatted as UTC RFC 3339, if available.
pub fn query_process_start_time(pid: u32) -> Option<String> {
    if pid == 0 {
        return None;
    }
    platform::query_process_start_time_impl(pid)
}

/// Sends a graceful shutdown hint to `pid` (`WM_CLOSE` on Windows; `SIGTERM` on Unix).
pub fn request_graceful_stop(pid: u32) {
    if pid == 0 {
        return;
    }
    platform::request_graceful_stop_impl(pid);
}

/// Forcefully terminates `pid` and any child processes belonging to its process tree/group.
pub fn force_kill_tree(pid: u32) {
    if pid == 0 {
        return;
    }
    platform::force_kill_tree_impl(pid);
}

/// Waits asynchronously until `pid` exits or `timeout` elapses (returns `true` if exited).
pub async fn wait_pid_exit(pid: u32, timeout: Duration) -> bool {
    if pid == 0 || !process_alive(pid) {
        return true;
    }
    platform::wait_pid_exit_impl(pid, timeout).await
}

fn path_matches(left: &str, right: &str) -> bool {
    if cfg!(windows) {
        normalize_win_cmp(left) == normalize_win_cmp(right)
    } else {
        Path::new(left) == Path::new(right)
    }
}

fn normalize_win_cmp(s: &str) -> String {
    s.replace('/', "\\").to_ascii_lowercase()
}

fn expected_data_root(spec: &UnitSpec) -> Option<&str> {
    spec.environment
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(INSTANCE_MARKER_VAR))
        .map(|(_, v)| v.as_str())
        .filter(|v| !v.is_empty())
}

fn find_env_var<'a>(entries: impl Iterator<Item = &'a str>, name: &str) -> Option<&'a str> {
    for entry in entries {
        if let Some((k, v)) = entry.split_once('=')
            && k.eq_ignore_ascii_case(name)
        {
            return Some(v);
        }
    }
    None
}

#[cfg(windows)]
mod platform {
    use std::ffi::c_void;
    use std::path::Path;
    use std::ptr;
    use std::time::{Duration, UNIX_EPOCH};

    use super::{expected_data_root, find_env_var, path_matches};
    use crate::time::format_rfc3339;
    use crate::types::UnitSpec;

    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const PROCESS_VM_READ: u32 = 0x0010;
    const PROCESS_TERMINATE: u32 = 0x0001;
    const SYNCHRONIZE: u32 = 0x0010_0000;
    const TOKEN_QUERY: u32 = 0x0008;
    const TOKEN_USER: u32 = 1;
    const STILL_ACTIVE: u32 = 259;
    const WAIT_OBJECT_0: u32 = 0;
    const TH32CS_SNAPPROCESS: u32 = 0x0000_0002;
    const INVALID_HANDLE_VALUE: isize = -1;
    const WM_CLOSE: u32 = 0x0010;
    const PROCESS_BASIC_INFORMATION_CLASS: i32 = 0;
    const PROCESS_COMMAND_LINE_INFORMATION_CLASS: i32 = 60;
    const STATUS_INFO_LENGTH_MISMATCH: i32 = -1073741820; // 0xC0000004
    const FILETIME_UNIX_EPOCH_DIFF_100NS: u64 = 116_444_736_000_000_000;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct FileTime {
        low: u32,
        high: u32,
    }

    #[repr(C)]
    struct UnicodeString {
        length: u16,
        maximum_length: u16,
        buffer: *mut u16,
    }

    #[repr(C)]
    struct ProcessBasicInformation {
        reserved1: *mut c_void,
        peb_base_address: *mut c_void,
        reserved2: [*mut c_void; 2],
        unique_process_id: *mut c_void,
        reserved3: *mut c_void,
    }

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

    #[repr(C)]
    struct SidAndAttributes {
        sid: *mut c_void,
        attributes: u32,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn OpenProcess(desired_access: u32, inherit_handle: i32, process_id: u32) -> *mut c_void;
        fn CloseHandle(handle: *mut c_void) -> i32;
        fn GetExitCodeProcess(process: *mut c_void, exit_code: *mut u32) -> i32;
        fn GetProcessTimes(
            process: *mut c_void,
            creation: *mut FileTime,
            exit: *mut FileTime,
            kernel: *mut FileTime,
            user: *mut FileTime,
        ) -> i32;
        fn QueryFullProcessImageNameW(
            process: *mut c_void,
            flags: u32,
            exe_name: *mut u16,
            size: *mut u32,
        ) -> i32;
        fn ProcessIdToSessionId(process_id: u32, session_id: *mut u32) -> i32;
        fn ReadProcessMemory(
            process: *mut c_void,
            base_address: *const c_void,
            buffer: *mut c_void,
            size: usize,
            bytes_read: *mut usize,
        ) -> i32;
        fn TerminateProcess(process: *mut c_void, exit_code: u32) -> i32;
        fn WaitForSingleObject(handle: *mut c_void, milliseconds: u32) -> u32;
        fn CreateToolhelp32Snapshot(flags: u32, process_id: u32) -> *mut c_void;
        fn Process32FirstW(snapshot: *mut c_void, entry: *mut ProcessEntry32W) -> i32;
        fn Process32NextW(snapshot: *mut c_void, entry: *mut ProcessEntry32W) -> i32;
        fn LocalFree(mem: *mut c_void) -> *mut c_void;
    }

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn OpenProcessToken(
            process: *mut c_void,
            desired_access: u32,
            token_handle: *mut *mut c_void,
        ) -> i32;
        fn GetTokenInformation(
            token_handle: *mut c_void,
            token_info_class: u32,
            token_info: *mut c_void,
            token_info_len: u32,
            return_len: *mut u32,
        ) -> i32;
        fn GetLengthSid(sid: *mut c_void) -> u32;
    }

    #[link(name = "shell32")]
    unsafe extern "system" {
        fn CommandLineToArgvW(command_line: *const u16, num_args: *mut i32) -> *mut *mut u16;
    }

    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn NtQueryInformationProcess(
            process_handle: *mut c_void,
            process_info_class: i32,
            process_info: *mut c_void,
            process_info_len: u32,
            return_len: *mut u32,
        ) -> i32;
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn EnumWindows(
            callback: unsafe extern "system" fn(*mut c_void, isize) -> i32,
            lparam: isize,
        ) -> i32;
        fn GetWindowThreadProcessId(hwnd: *mut c_void, process_id: *mut u32) -> u32;
        fn PostMessageW(hwnd: *mut c_void, msg: u32, wparam: usize, lparam: isize) -> i32;
    }

    struct HandleGuard(*mut c_void);
    impl HandleGuard {
        fn open(access: u32, pid: u32) -> Option<Self> {
            // SAFETY: Win32 OpenProcess returns null on failure.
            let handle = unsafe { OpenProcess(access, 0, pid) };
            if handle.is_null() {
                None
            } else {
                Some(Self(handle))
            }
        }
        fn raw(&self) -> *mut c_void {
            self.0
        }
    }
    impl Drop for HandleGuard {
        fn drop(&mut self) {
            if !self.0.is_null() && self.0 as isize != INVALID_HANDLE_VALUE {
                // SAFETY: HandleGuard owns the valid Win32 handle.
                unsafe {
                    CloseHandle(self.0);
                }
            }
        }
    }

    pub fn process_alive_impl(pid: u32) -> bool {
        let Some(handle) = HandleGuard::open(PROCESS_QUERY_LIMITED_INFORMATION, pid) else {
            return false;
        };
        let mut code: u32 = 0;
        // SAFETY: `code` is a valid out pointer and `handle` is open.
        if unsafe { GetExitCodeProcess(handle.raw(), &mut code) } == 0 {
            return false;
        }
        code == STILL_ACTIVE
    }

    fn query_creation_filetime(pid: u32) -> Option<u64> {
        let handle = HandleGuard::open(PROCESS_QUERY_LIMITED_INFORMATION, pid)?;
        let mut creation = FileTime { low: 0, high: 0 };
        let mut exit = FileTime { low: 0, high: 0 };
        let mut kernel = FileTime { low: 0, high: 0 };
        let mut user = FileTime { low: 0, high: 0 };
        // SAFETY: All out pointers are valid stack locals.
        let ok = unsafe {
            GetProcessTimes(
                handle.raw(),
                &mut creation,
                &mut exit,
                &mut kernel,
                &mut user,
            )
        };
        if ok == 0 {
            return None;
        }
        Some(((creation.high as u64) << 32) | creation.low as u64)
    }

    pub fn query_process_start_time_impl(pid: u32) -> Option<String> {
        let ft = query_creation_filetime(pid)?;
        let since_unix_100ns = ft.checked_sub(FILETIME_UNIX_EPOCH_DIFF_100NS)?;
        let secs = since_unix_100ns / 10_000_000;
        let nanos = ((since_unix_100ns % 10_000_000) * 100) as u32;
        let st = UNIX_EPOCH.checked_add(Duration::new(secs, nanos))?;
        Some(format_rfc3339(st))
    }

    fn query_image_path(handle: *mut c_void) -> Option<String> {
        let mut buf = vec![0u16; 1024];
        let mut len = buf.len() as u32;
        // SAFETY: Buffer length matches `len`.
        let ok = unsafe { QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut len) };
        if ok == 0 || len == 0 {
            return None;
        }
        Some(String::from_utf16_lossy(&buf[..len as usize]))
    }

    fn query_session_id(pid: u32) -> Option<u32> {
        let mut session = 0u32;
        // SAFETY: `session` is a valid stack local.
        if unsafe { ProcessIdToSessionId(pid, &mut session) } == 0 {
            None
        } else {
            Some(session)
        }
    }

    fn query_user_sid_bytes(pid: u32) -> Option<Vec<u8>> {
        let handle = HandleGuard::open(PROCESS_QUERY_LIMITED_INFORMATION, pid)?;
        let mut token: *mut c_void = ptr::null_mut();
        // SAFETY: `token` is filled on success and closed below.
        if unsafe { OpenProcessToken(handle.raw(), TOKEN_QUERY, &mut token) } == 0 {
            return None;
        }
        let _token_guard = HandleGuard(token);
        let mut needed: u32 = 0;
        // SAFETY: Size probe with null buffer.
        unsafe {
            GetTokenInformation(token, TOKEN_USER, ptr::null_mut(), 0, &mut needed);
        }
        if needed == 0 {
            return None;
        }
        let mut buf = vec![0u8; needed as usize];
        // SAFETY: `buf` has `needed` bytes allocated.
        if unsafe {
            GetTokenInformation(
                token,
                TOKEN_USER,
                buf.as_mut_ptr().cast(),
                needed,
                &mut needed,
            )
        } == 0
        {
            return None;
        }
        if buf.len() < std::mem::size_of::<SidAndAttributes>() {
            return None;
        }
        // SAFETY: Buffer holds a valid TOKEN_USER struct populated by Win32.
        let sid_ptr = unsafe { ptr::read_unaligned(buf.as_ptr().cast::<SidAndAttributes>()).sid };
        if sid_ptr.is_null() {
            return None;
        }
        // SAFETY: `sid_ptr` points inside `buf` to a valid SID.
        let sid_len = unsafe { GetLengthSid(sid_ptr) } as usize;
        let sid_start = sid_ptr as usize;
        let buf_start = buf.as_ptr() as usize;
        if sid_start < buf_start || sid_start + sid_len > buf_start + buf.len() {
            return None;
        }
        // SAFETY: Bounds checked above.
        let slice = unsafe { std::slice::from_raw_parts(sid_ptr.cast::<u8>(), sid_len) };
        Some(slice.to_vec())
    }

    fn query_command_line(handle: *mut c_void) -> Option<String> {
        let mut required: u32 = 0;
        // SAFETY: Size query with null output buffer.
        let status = unsafe {
            NtQueryInformationProcess(
                handle,
                PROCESS_COMMAND_LINE_INFORMATION_CLASS,
                ptr::null_mut(),
                0,
                &mut required,
            )
        };
        if status != STATUS_INFO_LENGTH_MISMATCH
            || (required as usize) <= std::mem::size_of::<UnicodeString>()
        {
            return None;
        }
        let mut buf = vec![0u8; required as usize];
        // SAFETY: `buf` has `required` bytes allocated.
        let status = unsafe {
            NtQueryInformationProcess(
                handle,
                PROCESS_COMMAND_LINE_INFORMATION_CLASS,
                buf.as_mut_ptr().cast(),
                required,
                &mut required,
            )
        };
        if status != 0 {
            return None;
        }
        // SAFETY: `buf` starts with UNICODE_STRING referencing wide chars within `buf`.
        let us = unsafe { ptr::read_unaligned(buf.as_ptr().cast::<UnicodeString>()) };
        if us.buffer.is_null() || us.length == 0 {
            return None;
        }
        let wchar_len = (us.length / 2) as usize;
        let start = us.buffer as usize;
        let base = buf.as_ptr() as usize;
        if start < base || start + wchar_len * 2 > base + buf.len() {
            return None;
        }
        // SAFETY: Bounds verified above.
        let slice = unsafe { std::slice::from_raw_parts(us.buffer, wchar_len) };
        Some(String::from_utf16_lossy(slice))
    }

    fn parse_command_line_args(cmd: &str) -> Option<Vec<String>> {
        let wide: Vec<u16> = cmd.encode_utf16().chain(std::iter::once(0)).collect();
        let mut count: i32 = 0;
        // SAFETY: `wide` is NUL-terminated UTF-16.
        let argv = unsafe { CommandLineToArgvW(wide.as_ptr(), &mut count) };
        if argv.is_null() || count <= 0 {
            return None;
        }
        let mut args = Vec::with_capacity(count as usize);
        for i in 0..(count as usize) {
            // SAFETY: `argv` holds `count` valid NUL-terminated wide string pointers.
            let p = unsafe { *argv.add(i) };
            let mut len = 0usize;
            // SAFETY: Scan until NUL terminator.
            unsafe {
                while *p.add(len) != 0 {
                    len += 1;
                }
                args.push(String::from_utf16_lossy(std::slice::from_raw_parts(p, len)));
            }
        }
        // SAFETY: `argv` was allocated by CommandLineToArgvW and must be freed via LocalFree.
        unsafe {
            LocalFree(argv.cast());
        }
        Some(args)
    }

    fn read_windows_env_block(pid: u32) -> Option<String> {
        let handle = HandleGuard::open(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_VM_READ, pid)?;
        let mut pbi = ProcessBasicInformation {
            reserved1: ptr::null_mut(),
            peb_base_address: ptr::null_mut(),
            reserved2: [ptr::null_mut(), ptr::null_mut()],
            unique_process_id: ptr::null_mut(),
            reserved3: ptr::null_mut(),
        };
        let mut ret_len = 0u32;
        // SAFETY: `pbi` is properly sized and initialized.
        let status = unsafe {
            NtQueryInformationProcess(
                handle.raw(),
                PROCESS_BASIC_INFORMATION_CLASS,
                (&mut pbi as *mut ProcessBasicInformation).cast(),
                std::mem::size_of::<ProcessBasicInformation>() as u32,
                &mut ret_len,
            )
        };
        if status != 0 || pbi.peb_base_address.is_null() {
            return None;
        }

        let wide = std::mem::size_of::<usize>() == 8;
        let params_off = if wide { 0x20usize } else { 0x10usize };
        let env_off = if wide { 0x80usize } else { 0x48usize };
        let params_ptr = read_remote_ptr(handle.raw(), pbi.peb_base_address as usize + params_off)?;
        let env_ptr = read_remote_ptr(handle.raw(), params_ptr + env_off)?;
        if env_ptr == 0 {
            return None;
        }

        const CHUNK: usize = 4096;
        const MAX_BYTES: usize = 128 * 1024;
        let mut u16s: Vec<u16> = Vec::new();
        let mut buf = vec![0u8; CHUNK];
        for offset in (0..MAX_BYTES).step_by(CHUNK) {
            let mut read = 0usize;
            // SAFETY: Valid remote read into owned buffer.
            let ok = unsafe {
                ReadProcessMemory(
                    handle.raw(),
                    (env_ptr + offset) as *const c_void,
                    buf.as_mut_ptr().cast(),
                    CHUNK,
                    &mut read,
                )
            };
            if ok == 0 || read == 0 {
                break;
            }
            let even = read & !1;
            let start_idx = u16s.len().saturating_sub(1);
            u16s.extend(
                buf[..even]
                    .chunks_exact(2)
                    .map(|c| u16::from_le_bytes([c[0], c[1]])),
            );
            if let Some(pos) = u16s[start_idx..].windows(2).position(|w| w == [0, 0]) {
                return Some(String::from_utf16_lossy(&u16s[..start_idx + pos]));
            }
        }
        if u16s.is_empty() {
            None
        } else {
            Some(String::from_utf16_lossy(&u16s))
        }
    }

    fn read_remote_ptr(handle: *mut c_void, addr: usize) -> Option<usize> {
        let mut buf = [0u8; std::mem::size_of::<usize>()];
        let mut read = 0usize;
        // SAFETY: Reading pointer-sized value from remote process memory.
        let ok = unsafe {
            ReadProcessMemory(
                handle,
                addr as *const c_void,
                buf.as_mut_ptr().cast(),
                buf.len(),
                &mut read,
            )
        };
        if ok == 0 || read != buf.len() {
            return None;
        }
        Some(usize::from_ne_bytes(buf))
    }

    pub fn enumerate_pids_impl() -> Vec<u32> {
        // SAFETY: Toolhelp snapshot of all running processes.
        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
        if snapshot.is_null() || snapshot as isize == INVALID_HANDLE_VALUE {
            return Vec::new();
        }
        let _guard = HandleGuard(snapshot);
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
            sz_exe_file: [0u16; 260],
        };
        let mut pids = Vec::new();
        // SAFETY: `entry.dw_size` is initialized.
        if unsafe { Process32FirstW(snapshot, &mut entry) } != 0 {
            loop {
                if entry.th32_process_id > 0 {
                    pids.push(entry.th32_process_id);
                }
                // SAFETY: Valid snapshot handle and initialized entry.
                if unsafe { Process32NextW(snapshot, &mut entry) } == 0 {
                    break;
                }
            }
        }
        pids
    }

    pub fn process_matches_spec_impl(pid: u32, spec: &UnitSpec) -> bool {
        let my_pid = std::process::id();
        if let (Some(my_sess), Some(their_sess)) = (query_session_id(my_pid), query_session_id(pid))
            && my_sess != their_sess
        {
            return false;
        }

        let Some(handle) = HandleGuard::open(PROCESS_QUERY_LIMITED_INFORMATION, pid) else {
            return false;
        };
        let Some(image) = query_image_path(handle.raw()) else {
            return false;
        };
        let Some(cmd_line) = query_command_line(handle.raw()) else {
            return false;
        };
        let Some(actual_args) = parse_command_line_args(&cmd_line) else {
            return false;
        };
        if actual_args.is_empty() {
            return false;
        }

        let ext = Path::new(&spec.exec)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or_default();
        let command_ok = if ext.eq_ignore_ascii_case("cmd") || ext.eq_ignore_ascii_case("bat") {
            batch_command_matches(&image, &cmd_line, &actual_args, spec)
        } else {
            path_matches(&image, &spec.exec) && actual_args[1..] == spec.arguments[..]
        };
        if !command_ok {
            return false;
        }

        if let (Some(expected_sid), Some(actual_sid)) =
            (query_user_sid_bytes(my_pid), query_user_sid_bytes(pid))
            && expected_sid != actual_sid
        {
            return false;
        }

        if let Some(expected_root) = expected_data_root(spec)
            && let Some(env_block) = read_windows_env_block(pid)
        {
            let actual_root = find_env_var(env_block.split('\0'), "MPT_DATA_ROOT");
            if !actual_root.is_some_and(|v| path_matches(v, expected_root)) {
                return false;
            }
        }

        true
    }

    fn batch_command_matches(
        image: &str,
        cmd_line: &str,
        actual_args: &[String],
        spec: &UnitSpec,
    ) -> bool {
        let image_name = Path::new(image)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        if !image_name.eq_ignore_ascii_case("cmd.exe") {
            return false;
        }
        for (idx, arg) in actual_args.iter().enumerate() {
            if path_matches(arg, &spec.exec) {
                return actual_args[idx + 1..] == spec.arguments[..];
            }
        }
        let lower_cmd = cmd_line.to_ascii_lowercase();
        let lower_exec = spec.exec.to_ascii_lowercase();
        let Some(pos) = lower_cmd.find(&lower_exec) else {
            return false;
        };
        let prefix = &lower_cmd[..pos];
        let Some(sw) = prefix.rfind("/c") else {
            return false;
        };
        if !prefix[sw + 2..]
            .chars()
            .all(|c| c.is_whitespace() || c == '"')
        {
            return false;
        }
        let mut suffix = &cmd_line[pos + spec.exec.len()..];
        if let Some(stripped) = suffix.strip_prefix('"') {
            suffix = stripped;
        }
        suffix = suffix.trim_start();
        if let Some(stripped) = suffix.strip_suffix('"') {
            suffix = stripped;
        }
        let payload = format!("\"{}\" {suffix}", spec.exec);
        let Some(payload_args) = parse_command_line_args(&payload) else {
            return false;
        };
        !payload_args.is_empty()
            && path_matches(&payload_args[0], &spec.exec)
            && payload_args[1..] == spec.arguments[..]
    }

    unsafe extern "system" fn close_matching_window(hwnd: *mut c_void, target_pid: isize) -> i32 {
        let mut win_pid = 0u32;
        // SAFETY: Valid hwnd passed by EnumWindows.
        unsafe {
            GetWindowThreadProcessId(hwnd, &mut win_pid);
            if win_pid == target_pid as u32 {
                PostMessageW(hwnd, WM_CLOSE, 0, 0);
            }
        }
        1
    }

    pub fn request_graceful_stop_impl(pid: u32) {
        // SAFETY: Callback only reads `target_pid` by value and posts WM_CLOSE.
        unsafe {
            EnumWindows(close_matching_window, pid as isize);
        }
    }

    pub fn force_kill_tree_impl(root_pid: u32) {
        let root_created = query_creation_filetime(root_pid);
        let mut entries = Vec::new();
        // SAFETY: Snapshot of running processes to locate descendants safely.
        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
        if !snapshot.is_null() && snapshot as isize != INVALID_HANDLE_VALUE {
            let _guard = HandleGuard(snapshot);
            let mut pe = ProcessEntry32W {
                dw_size: std::mem::size_of::<ProcessEntry32W>() as u32,
                cnt_usage: 0,
                th32_process_id: 0,
                th32_default_heap_id: 0,
                th32_module_id: 0,
                cnt_threads: 0,
                th32_parent_process_id: 0,
                pc_pri_class_base: 0,
                dw_flags: 0,
                sz_exe_file: [0u16; 260],
            };
            // SAFETY: `pe.dw_size` is initialized.
            if unsafe { Process32FirstW(snapshot, &mut pe) } != 0 {
                loop {
                    entries.push((pe.th32_process_id, pe.th32_parent_process_id));
                    // SAFETY: Valid snapshot handle.
                    if unsafe { Process32NextW(snapshot, &mut pe) } == 0 {
                        break;
                    }
                }
            }
        }

        let mut to_kill = Vec::new();
        let mut stack = vec![(root_pid, root_created)];
        while let Some((parent_pid, parent_ft)) = stack.pop() {
            for &(child_pid, ppid) in &entries {
                if ppid != parent_pid || child_pid == root_pid || child_pid == 0 {
                    continue;
                }
                let child_ft = query_creation_filetime(child_pid);
                if let (Some(p_ft), Some(c_ft)) = (parent_ft, child_ft)
                    && c_ft < p_ft
                {
                    // Skip recycled parent PID relationships.
                    continue;
                }
                if !to_kill.contains(&child_pid) {
                    to_kill.push(child_pid);
                    stack.push((child_pid, child_ft));
                }
            }
        }

        for child_pid in to_kill.into_iter().rev() {
            terminate_single(child_pid);
        }
        terminate_single(root_pid);
    }

    fn terminate_single(pid: u32) {
        if let Some(handle) = HandleGuard::open(PROCESS_TERMINATE, pid) {
            // SAFETY: Valid terminate handle.
            unsafe {
                TerminateProcess(handle.raw(), 1);
            }
        }
    }

    pub async fn wait_pid_exit_impl(pid: u32, timeout: Duration) -> bool {
        let Some(handle) = HandleGuard::open(SYNCHRONIZE, pid) else {
            return !process_alive_impl(pid);
        };
        let raw_addr = handle.raw() as usize;
        let wait_ms = u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX.saturating_sub(1));
        let handle = std::sync::Arc::new(handle);
        let handle_bg = handle.clone();
        let res = tokio::task::spawn_blocking(move || {
            let _keep = handle_bg;
            // SAFETY: `raw_addr` stays valid while `_keep` holds the HandleGuard.
            unsafe { WaitForSingleObject(raw_addr as *mut c_void, wait_ms) == WAIT_OBJECT_0 }
        })
        .await;
        res.unwrap_or_else(|_| !process_alive_impl(pid))
    }

    // Ensure HandleGuard can move into `spawn_blocking` via Arc.
    unsafe impl Send for HandleGuard {}
    unsafe impl Sync for HandleGuard {}
}

#[cfg(unix)]
mod platform {
    use std::time::{Duration, Instant};

    use super::{expected_data_root, find_env_var, path_matches};
    use crate::types::UnitSpec;

    const SIGTERM: i32 = 15;
    const SIGKILL: i32 = 9;
    const EPERM: i32 = 1;

    unsafe extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
        fn getpgid(pid: i32) -> i32;
        #[cfg(target_os = "linux")]
        fn getuid() -> u32;
    }

    pub fn process_alive_impl(pid: u32) -> bool {
        #[cfg(target_os = "linux")]
        {
            if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat"))
                && let Some(rparen) = stat.rfind(')')
                && stat[rparen + 1..].trim_start().starts_with('Z')
            {
                return false;
            }
        }
        // SAFETY: kill(pid, 0) performs only existence/permission check.
        let rc = unsafe { kill(pid as i32, 0) };
        if rc == 0 {
            return true;
        }
        std::io::Error::last_os_error().raw_os_error() == Some(EPERM)
    }

    pub fn query_process_start_time_impl(pid: u32) -> Option<String> {
        #[cfg(target_os = "linux")]
        {
            use crate::time::format_rfc3339;
            use std::time::UNIX_EPOCH;
            let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
            let rparen = stat.rfind(')')?;
            let fields: Vec<&str> = stat[rparen + 1..].split_whitespace().collect();
            let start_ticks: u64 = fields.get(19)?.parse().ok()?;
            let proc_stat = std::fs::read_to_string("/proc/stat").ok()?;
            let btime: u64 = proc_stat
                .lines()
                .find_map(|l| l.strip_prefix("btime "))?
                .trim()
                .parse()
                .ok()?;
            unsafe extern "C" {
                fn sysconf(name: i32) -> isize;
            }
            // _SC_CLK_TCK is 2 on Linux.
            let tck = unsafe { sysconf(2) };
            if tck <= 0 {
                return None;
            }
            let secs = btime + start_ticks / tck as u64;
            let rem_ticks = start_ticks % tck as u64;
            let nanos = ((rem_ticks as u128 * 1_000_000_000) / tck as u128) as u32;
            let st = UNIX_EPOCH.checked_add(Duration::new(secs, nanos))?;
            Some(format_rfc3339(st))
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = pid;
            None
        }
    }

    pub fn enumerate_pids_impl() -> Vec<u32> {
        #[cfg(target_os = "linux")]
        {
            let Ok(entries) = std::fs::read_dir("/proc") else {
                return Vec::new();
            };
            entries
                .flatten()
                .filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok())
                .filter(|&pid| pid > 0)
                .collect()
        }
        #[cfg(not(target_os = "linux"))]
        {
            Vec::new()
        }
    }

    pub fn process_matches_spec_impl(pid: u32, spec: &UnitSpec) -> bool {
        #[cfg(target_os = "linux")]
        {
            let Ok(exe) = std::fs::read_link(format!("/proc/{pid}/exe")) else {
                return false;
            };
            if !path_matches(&exe.to_string_lossy(), &spec.exec) {
                return false;
            }
            let Ok(raw_cmd) = std::fs::read(format!("/proc/{pid}/cmdline")) else {
                return false;
            };
            let cmd_text = String::from_utf8_lossy(&raw_cmd);
            let trimmed = cmd_text.trim_end_matches('\0');
            if trimmed.is_empty() {
                return false;
            }
            let args: Vec<&str> = trimmed.split('\0').collect();
            if args.is_empty() || args[1..].len() != spec.arguments.len() {
                return false;
            }
            if !args[1..]
                .iter()
                .zip(&spec.arguments)
                .all(|(a, b)| *a == b.as_str())
            {
                return false;
            }
            // SAFETY: getuid cannot fail.
            let my_uid = unsafe { getuid() };
            if let Ok(status) = std::fs::read_to_string(format!("/proc/{pid}/status"))
                && let Some(uid_line) = status.lines().find(|l| l.starts_with("Uid:"))
                && let Some(real_uid) = uid_line.split_whitespace().nth(1)
                && let Ok(parsed) = real_uid.parse::<u32>()
                && parsed != my_uid
            {
                return false;
            }
            if let Some(expected_root) = expected_data_root(spec)
                && let Ok(raw_env) = std::fs::read(format!("/proc/{pid}/environ"))
                && !raw_env.is_empty()
            {
                let env_text = String::from_utf8_lossy(&raw_env);
                let actual =
                    find_env_var(env_text.trim_end_matches('\0').split('\0'), "MPT_DATA_ROOT");
                if !actual.is_some_and(|v| path_matches(v, expected_root)) {
                    return false;
                }
            }
            true
        }
        #[cfg(target_os = "macos")]
        {
            const CTL_KERN: i32 = 1;
            const KERN_ARGMAX: i32 = 8;
            const KERN_PROC_ARGS2: i32 = 49;
            unsafe extern "C" {
                fn proc_pidpath(pid: i32, buffer: *mut u8, buffersize: u32) -> i32;
                fn sysctl(
                    name: *mut i32,
                    namelen: u32,
                    oldp: *mut std::ffi::c_void,
                    oldlenp: *mut usize,
                    newp: *mut std::ffi::c_void,
                    newlen: usize,
                ) -> i32;
            }
            let mut path_buf = vec![0u8; 4096];
            // SAFETY: Buffer size matches parameter.
            let len =
                unsafe { proc_pidpath(pid as i32, path_buf.as_mut_ptr(), path_buf.len() as u32) };
            if len <= 0 {
                return false;
            }
            let image = String::from_utf8_lossy(&path_buf[..len as usize]);
            if !path_matches(&image, &spec.exec) {
                return false;
            }

            let mut mib = [CTL_KERN, KERN_ARGMAX, pid as i32];
            let mut arg_max: i32 = 0;
            let mut size = std::mem::size_of::<i32>();
            // SAFETY: Query KERN_ARGMAX.
            if unsafe {
                sysctl(
                    mib.as_mut_ptr(),
                    2,
                    (&mut arg_max as *mut i32).cast(),
                    &mut size,
                    std::ptr::null_mut(),
                    0,
                )
            } != 0
                || arg_max <= 0
                || arg_max > 16 * 1024 * 1024
            {
                return false;
            }

            mib[1] = KERN_PROC_ARGS2;
            let mut buf = vec![0u8; arg_max as usize];
            let mut out_size = buf.len();
            // SAFETY: Buffer has `arg_max` bytes allocated.
            let rc = unsafe {
                sysctl(
                    mib.as_mut_ptr(),
                    3,
                    buf.as_mut_ptr().cast(),
                    &mut out_size,
                    std::ptr::null_mut(),
                    0,
                )
            };
            let matched = rc == 0
                && out_size <= buf.len()
                && mac_args_match(&buf[..out_size], &spec.arguments, expected_data_root(spec));
            // Zero argv/env buffer before releasing (matches MacUnitArguments.cs).
            buf.fill(0);
            matched
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (pid, spec);
            false
        }
    }

    #[cfg(target_os = "macos")]
    fn mac_args_match(block: &[u8], expected: &[String], data_root: Option<&str>) -> bool {
        if block.len() < 4 {
            return false;
        }
        let argc = i32::from_ne_bytes([block[0], block[1], block[2], block[3]]);
        if argc != expected.len() as i32 + 1 {
            return false;
        }
        let mut rest = &block[4..];
        let Some(path_end) = rest.iter().position(|&b| b == 0) else {
            return false;
        };
        if path_end == 0 {
            return false;
        }
        rest = &rest[path_end..];
        while let Some(&0) = rest.first() {
            rest = &rest[1..];
        }
        let Some(name_end) = rest.iter().position(|&b| b == 0) else {
            return false;
        };
        if name_end == 0 {
            return false;
        }
        rest = &rest[name_end + 1..];
        for arg in expected {
            let Some(end) = rest.iter().position(|&b| b == 0) else {
                return false;
            };
            if &rest[..end] != arg.as_bytes() {
                return false;
            }
            rest = &rest[end + 1..];
        }
        // KERN_PROCARGS2 appends the environment immediately after argv.
        // Never treat a worker of another profile as our own.
        if let Some(root) = data_root {
            let entries = rest.split(|b| *b == 0)
                .take_while(|entry| !entry.is_empty())
                .filter_map(|entry| std::str::from_utf8(entry).ok());
            return find_env_var(entries, "MPT_DATA_ROOT").is_some_and(|actual| path_matches(actual, root));
        }
        true
    }

    fn signal_target(pid: u32, sig: i32) {
        let p = pid as i32;
        if p <= 0 {
            return;
        }
        // SAFETY: Signal only the unit's own process group if it is group leader, else the pid.
        unsafe {
            let pgid = getpgid(p);
            if pgid == p {
                let _ = kill(-p, sig);
            } else {
                let _ = kill(p, sig);
            }
        }
    }

    pub fn request_graceful_stop_impl(pid: u32) {
        signal_target(pid, SIGTERM);
    }

    pub fn force_kill_tree_impl(pid: u32) {
        signal_target(pid, SIGKILL);
    }

    pub async fn wait_pid_exit_impl(pid: u32, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while process_alive_impl(pid) {
            if Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        true
    }
}

#[cfg(not(any(windows, unix)))]
mod platform {
    use crate::types::UnitSpec;
    use std::time::Duration;

    pub fn process_alive_impl(_pid: u32) -> bool {
        false
    }
    pub fn query_process_start_time_impl(_pid: u32) -> Option<String> {
        None
    }
    pub fn enumerate_pids_impl() -> Vec<u32> {
        Vec::new()
    }
    pub fn process_matches_spec_impl(_pid: u32, _spec: &UnitSpec) -> bool {
        false
    }
    pub fn request_graceful_stop_impl(_pid: u32) {}
    pub fn force_kill_tree_impl(_pid: u32) {}
    pub async fn wait_pid_exit_impl(_pid: u32, _timeout: Duration) -> bool {
        true
    }
}

fn enumerate_pids() -> Vec<u32> {
    platform::enumerate_pids_impl()
}
