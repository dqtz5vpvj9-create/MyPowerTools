//! Raw Win32 OS helpers for process-tree Job Objects, parent monitoring,
//! `ShellExecuteW`, and redirect-disabled `WinHTTP` HTTPS requests.
//!
//! Zero external crates required — compiles even with `--no-default-features`.

use std::ffi::c_void;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use url::Url;

use crate::error::HostError;
use crate::policy::OriginPolicy;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const SYNCHRONIZE: u32 = 0x0010_0000;
const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
const WAIT_OBJECT_0: u32 = 0;
const WAIT_TIMEOUT: u32 = 258;
const ERROR_ACCESS_DENIED: u32 = 5;
const ERROR_INVALID_PARAMETER: u32 = 87;

const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: u32 = 9;
const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;

const SW_SHOWNORMAL: i32 = 1;

const WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY: u32 = 4;
const WINHTTP_FLAG_SECURE: u32 = 0x0080_0000;
const WINHTTP_OPTION_REDIRECT_POLICY: u32 = 88;
const WINHTTP_OPTION_REDIRECT_POLICY_NEVER: u32 = 0;
const WINHTTP_QUERY_STATUS_CODE: u32 = 19;
const WINHTTP_QUERY_FLAG_NUMBER: u32 = 0x2000_0000;

type Handle = *mut c_void;
type Hinternet = *mut c_void;

#[repr(C)]
#[derive(Default)]
struct JobObjectBasicLimitInformation {
    per_process_user_time_limit: i64,
    per_job_user_time_limit: i64,
    limit_flags: u32,
    minimum_working_set_size: usize,
    maximum_working_set_size: usize,
    active_process_limit: u32,
    affinity: usize,
    priority_class: u32,
    scheduling_class: u32,
}

#[repr(C)]
#[derive(Default)]
struct IoCounters {
    read_operation_count: u64,
    write_operation_count: u64,
    other_operation_count: u64,
    read_transfer_count: u64,
    write_transfer_count: u64,
    other_transfer_count: u64,
}

#[repr(C)]
#[derive(Default)]
struct JobObjectExtendedLimitInformation {
    basic_limit_information: JobObjectBasicLimitInformation,
    io_info: IoCounters,
    process_memory_limit: usize,
    job_memory_limit: usize,
    peak_process_memory_used: usize,
    peak_job_memory_used: usize,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn OpenProcess(desired_access: u32, inherit_handle: i32, process_id: u32) -> Handle;
    fn WaitForSingleObject(handle: Handle, milliseconds: u32) -> u32;
    fn CloseHandle(handle: Handle) -> i32;
    fn GetLastError() -> u32;
    fn CreateJobObjectW(job_attributes: *const c_void, name: *const u16) -> Handle;
    fn SetInformationJobObject(
        job: Handle,
        info_class: u32,
        info: *const c_void,
        info_length: u32,
    ) -> i32;
    fn AssignProcessToJobObject(job: Handle, process: Handle) -> i32;
    fn TerminateJobObject(job: Handle, exit_code: u32) -> i32;
}

#[link(name = "shell32")]
unsafe extern "system" {
    fn ShellExecuteW(
        hwnd: Handle,
        operation: *const u16,
        file: *const u16,
        parameters: *const u16,
        directory: *const u16,
        show_cmd: i32,
    ) -> isize;
}

#[link(name = "winhttp")]
unsafe extern "system" {
    fn WinHttpOpen(
        user_agent: *const u16,
        access_type: u32,
        proxy: *const u16,
        proxy_bypass: *const u16,
        flags: u32,
    ) -> Hinternet;
    fn WinHttpSetTimeouts(
        handle: Hinternet,
        resolve_timeout: i32,
        connect_timeout: i32,
        send_timeout: i32,
        receive_timeout: i32,
    ) -> i32;
    fn WinHttpConnect(
        session: Hinternet,
        server_name: *const u16,
        server_port: u16,
        reserved: u32,
    ) -> Hinternet;
    fn WinHttpOpenRequest(
        connect: Hinternet,
        verb: *const u16,
        object_name: *const u16,
        version: *const u16,
        referrer: *const u16,
        accept_types: *const *const u16,
        flags: u32,
    ) -> Hinternet;
    fn WinHttpSetOption(
        handle: Hinternet,
        option: u32,
        buffer: *const c_void,
        buffer_length: u32,
    ) -> i32;
    fn WinHttpSendRequest(
        request: Hinternet,
        headers: *const u16,
        headers_length: u32,
        optional: *const c_void,
        optional_length: u32,
        total_length: u32,
        context: usize,
    ) -> i32;
    fn WinHttpReceiveResponse(request: Hinternet, reserved: *mut c_void) -> i32;
    fn WinHttpQueryHeaders(
        request: Hinternet,
        info_level: u32,
        name: *const u16,
        buffer: *mut c_void,
        buffer_length: *mut u32,
        index: *mut u32,
    ) -> i32;
    fn WinHttpQueryDataAvailable(request: Hinternet, bytes_available: *mut u32) -> i32;
    fn WinHttpReadData(
        request: Hinternet,
        buffer: *mut c_void,
        bytes_to_read: u32,
        bytes_read: *mut u32,
    ) -> i32;
    fn WinHttpCloseHandle(handle: Hinternet) -> i32;
}

/// Owned Windows Job Object configured with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`.
#[derive(Debug)]
pub(crate) struct OsChildTreeHandle {
    job: Handle,
}

// SAFETY: A Win32 kernel HANDLE may be transferred and closed from any thread.
unsafe impl Send for OsChildTreeHandle {}
unsafe impl Sync for OsChildTreeHandle {}

impl Drop for OsChildTreeHandle {
    fn drop(&mut self) {
        if !self.job.is_null() {
            unsafe {
                let _ = CloseHandle(self.job);
            }
            self.job = null_mut();
        }
    }
}

struct WinHttpHandle(Hinternet);

impl Drop for WinHttpHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let _ = WinHttpCloseHandle(self.0);
            }
            self.0 = null_mut();
        }
    }
}

pub(crate) fn is_process_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE, 0, pid) };
    if handle.is_null() {
        let err = unsafe { GetLastError() };
        return err == ERROR_ACCESS_DENIED;
    }
    let wait = unsafe { WaitForSingleObject(handle, 0) };
    unsafe {
        let _ = CloseHandle(handle);
    }
    wait == WAIT_TIMEOUT
}

pub(crate) fn wait_for_process_exit(pid: u32, stop: &AtomicBool) -> bool {
    if pid == 0 {
        return true;
    }
    let handle = unsafe { OpenProcess(SYNCHRONIZE, 0, pid) };
    if handle.is_null() {
        let err = unsafe { GetLastError() };
        if err == ERROR_INVALID_PARAMETER {
            return true;
        }
        while !stop.load(Ordering::SeqCst) {
            if !is_process_alive(pid) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        return false;
    }
    let result = loop {
        if stop.load(Ordering::SeqCst) {
            break false;
        }
        match unsafe { WaitForSingleObject(handle, 150) } {
            WAIT_TIMEOUT => continue,
            WAIT_OBJECT_0 => break true,
            _ => break true,
        }
    };
    unsafe {
        let _ = CloseHandle(handle);
    }
    result
}

pub(crate) fn prepare_child_tree(command: &mut Command) -> Result<OsChildTreeHandle, HostError> {
    // Always suppress flashing console windows for child processes.
    command.creation_flags(CREATE_NO_WINDOW);
    let job = unsafe { CreateJobObjectW(null(), null()) };
    if job.is_null() {
        return Err(HostError::process("Failed to create Windows Job Object."));
    }
    let mut info = JobObjectExtendedLimitInformation::default();
    info.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    let ok = unsafe {
        SetInformationJobObject(
            job,
            JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
            (&info as *const JobObjectExtendedLimitInformation).cast::<c_void>(),
            std::mem::size_of::<JobObjectExtendedLimitInformation>() as u32,
        )
    };
    if ok == 0 {
        unsafe {
            let _ = CloseHandle(job);
        }
        return Err(HostError::process(
            "Failed to configure kill-on-close on Windows Job Object.",
        ));
    }
    Ok(OsChildTreeHandle { job })
}

pub(crate) fn attach_child_tree(
    handle: &OsChildTreeHandle,
    child: &Child,
) -> Result<(), HostError> {
    if handle.job.is_null() {
        return Err(HostError::process("Windows Job Object handle is closed."));
    }
    let proc_handle = child.as_raw_handle();
    let ok = unsafe { AssignProcessToJobObject(handle.job, proc_handle) };
    if ok == 0 {
        return Err(HostError::process(
            "Failed to assign child process to Windows Job Object.",
        ));
    }
    Ok(())
}

pub(crate) fn terminate_child_tree(handle: &OsChildTreeHandle, _pid: u32) {
    if !handle.job.is_null() {
        unsafe {
            let _ = TerminateJobObject(handle.job, 1);
        }
    }
}

pub(crate) fn open_external_url(url: &Url) -> Result<(), HostError> {
    if !OriginPolicy::is_external_url_allowed(url) {
        return Err(HostError::external_fallback_denied(
            "External URL must use http or https without embedded credentials.",
        ));
    }
    let verb = to_wide("open");
    let target = to_wide(url.as_str());
    let rc = unsafe { ShellExecuteW(null_mut(), verb.as_ptr(), target.as_ptr(), null(), null(), SW_SHOWNORMAL) };
    if rc <= 32 {
        return Err(HostError::process(
            "Windows failed to launch the default browser.",
        ));
    }
    Ok(())
}

pub(crate) fn local_data_root() -> Result<PathBuf, HostError> {
    if let Some(root) = std::env::var_os("LOCALAPPDATA") {
        return Ok(PathBuf::from(root).join("MyPowerTools"));
    }
    Err(HostError::unavailable(
        "LOCALAPPDATA environment variable is unavailable.",
    ))
}

/// Strict HTTPS GET with redirects disabled, explicit timeout, and bounded body length.
pub(crate) fn winhttp_get_no_redirect(
    url: &Url,
    timeout: Duration,
    max_bytes: usize,
) -> Result<Vec<u8>, HostError> {
    if url.scheme() != "https" || !url.username().is_empty() || url.password().is_some() {
        return Err(HostError::cloud_login(
            "Provider request URL must be HTTPS without embedded credentials.",
        ));
    }
    let host = url
        .host_str()
        .ok_or_else(|| HostError::cloud_login("Provider request URL is missing a host."))?;
    let port = url.port_or_known_default().unwrap_or(443);
    let path_and_query = match url.query() {
        Some(q) => format!("{}?{q}", url.path()),
        None => url.path().to_owned(),
    };

    let ua = to_wide("MyPowerTools-WebHost/1.0");
    let session = WinHttpHandle(unsafe {
        WinHttpOpen(
            ua.as_ptr(),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            null(),
            null(),
            0,
        )
    });
    if session.0.is_null() {
        return Err(HostError::cloud_login("Failed to initialize WinHTTP session."));
    }

    let timeout_ms = timeout.as_millis().min(i32::MAX as u128) as i32;
    let _ = unsafe { WinHttpSetTimeouts(session.0, timeout_ms, timeout_ms, timeout_ms, timeout_ms) };

    let host_w = to_wide(host);
    let connect = WinHttpHandle(unsafe { WinHttpConnect(session.0, host_w.as_ptr(), port, 0) });
    if connect.0.is_null() {
        return Err(HostError::cloud_login("Failed to connect to provider host."));
    }

    let verb = to_wide("GET");
    let object = to_wide(&path_and_query);
    let request = WinHttpHandle(unsafe {
        WinHttpOpenRequest(
            connect.0,
            verb.as_ptr(),
            object.as_ptr(),
            null(),
            null(),
            null(),
            WINHTTP_FLAG_SECURE,
        )
    });
    if request.0.is_null() {
        return Err(HostError::cloud_login("Failed to open provider HTTPS request."));
    }

    let redirect_policy: u32 = WINHTTP_OPTION_REDIRECT_POLICY_NEVER;
    let opt_ok = unsafe {
        WinHttpSetOption(
            request.0,
            WINHTTP_OPTION_REDIRECT_POLICY,
            (&redirect_policy as *const u32).cast::<c_void>(),
            std::mem::size_of::<u32>() as u32,
        )
    };
    if opt_ok == 0 {
        return Err(HostError::cloud_login(
            "Failed to disable HTTP redirects on provider request.",
        ));
    }

    let sent = unsafe { WinHttpSendRequest(request.0, null(), 0, null(), 0, 0, 0) };
    if sent == 0 || unsafe { WinHttpReceiveResponse(request.0, null_mut()) } == 0 {
        return Err(HostError::cloud_login("Provider authorization request failed."));
    }

    let mut status_code: u32 = 0;
    let mut status_len = std::mem::size_of::<u32>() as u32;
    let mut index: u32 = 0;
    let q_ok = unsafe {
        WinHttpQueryHeaders(
            request.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            null(),
            (&mut status_code as *mut u32).cast::<c_void>(),
            &mut status_len,
            &mut index,
        )
    };
    if q_ok == 0 || !(200..=299).contains(&status_code) {
        return Err(HostError::cloud_login(
            "Provider authorization endpoint returned an unexpected status.",
        ));
    }

    let mut body = Vec::new();
    loop {
        let mut available: u32 = 0;
        if unsafe { WinHttpQueryDataAvailable(request.0, &mut available) } == 0 {
            return Err(HostError::cloud_login("Failed to read provider response."));
        }
        if available == 0 {
            break;
        }
        if body.len().saturating_add(available as usize) > max_bytes {
            return Err(HostError::cloud_login(
                "Provider authorization response exceeded the safety limit.",
            ));
        }
        let mut chunk = vec![0u8; available as usize];
        let mut bytes_read: u32 = 0;
        if unsafe {
            WinHttpReadData(
                request.0,
                chunk.as_mut_ptr().cast::<c_void>(),
                available,
                &mut bytes_read,
            )
        } == 0
        {
            return Err(HostError::cloud_login("Failed to read provider response body."));
        }
        if bytes_read == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..bytes_read as usize]);
    }

    Ok(body)
}

fn to_wide(value: &str) -> Vec<u16> {
    std::ffi::OsStr::new(value)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}
