//! Windows-only Win32 SCM, Registry, Token, ACL, Named Pipe (`CryptProtectMemory`),
//! and Elevated Broker process launching.
//!
//! All mutating service actions still execute exclusively through the Elevated Broker;
//! this module only performs read-only SCM/Registry queries and secure broker launch.

use std::ffi::c_void;
use std::io;
use std::mem;
use std::path::{Path, PathBuf};
use std::ptr;

use anyhow::{Result, bail};
use tokio_util::sync::CancellationToken;

use crate::broker::{
    BrokerLaunchMode, BrokerLaunchRequest, RUST_BROKER_FILE_NAME, ensure_no_reparse_point,
    ensure_no_reparse_point_on_existing_ancestor, is_matching_pipe_client_pid,
    launch_mode_for_operation, validate_broker_command_line, validate_native_broker_image,
    validate_native_broker_path,
};
use crate::crypto::{SecretBytes, zeroize_bytes};
use crate::models::{
    NssmExitAction, NssmExitRule, NssmHook, NssmServiceConfiguration, NssmServiceSnapshot,
    NssmServiceState, NssmStartupType,
};
use crate::settings::{
    EXIT_KEY, HOOKS_KEY, PARAMETERS_KEY, SERVICES_ROOT, priority_name_from_constant,
};
use crate::validation::{quote_windows_argument, validate_secret_pipe_name, validate_service_name};

// SCM & Service constants
const SC_MANAGER_CONNECT: u32 = 0x0001;
const SC_MANAGER_ENUMERATE_SERVICE: u32 = 0x0004;
const SERVICE_QUERY_CONFIG: u32 = 0x0001;
const SERVICE_QUERY_STATUS: u32 = 0x0004;
const SERVICE_WIN32: u32 = 0x0000_0030;
const SERVICE_INTERACTIVE_PROCESS: u32 = 0x0000_0100;
const SERVICE_STATE_ALL: u32 = 3;
const SC_ENUM_PROCESS_INFO: u32 = 0;
const SC_STATUS_PROCESS_INFO: u32 = 0;
const SERVICE_CONFIG_DESCRIPTION: u32 = 1;
const SERVICE_CONFIG_DELAYED_AUTO_START_INFO: u32 = 3;

// Registry constants
// On 64-bit Windows, HKEY_LOCAL_MACHINE is sign-extended 0xFFFF_FFFF_8000_0002 (-2147483646i32).
const HKEY_LOCAL_MACHINE: *mut c_void = (-2147483646_i32) as isize as *mut c_void;
const KEY_READ: u32 = 0x0002_0019;
const REG_SZ: u32 = 1;
const REG_EXPAND_SZ: u32 = 2;
const REG_DWORD: u32 = 4;
const REG_MULTI_SZ: u32 = 7;

// Error codes
const ERROR_SUCCESS: u32 = 0;
const ERROR_SUCCESS_STATUS: i32 = 0;
const ERROR_ACCESS_DENIED: i32 = 5;
const ERROR_INSUFFICIENT_BUFFER: i32 = 122;
const ERROR_MORE_DATA: i32 = 234;
const ERROR_NO_MORE_ITEMS: i32 = 259;
const ERROR_ELEVATION_REQUIRED: i32 = 740;
const ERROR_SERVICE_DOES_NOT_EXIST: i32 = 1060;
const ERROR_CANCELLED: i32 = 1223;
const ERROR_IO_PENDING: i32 = 997;
const ERROR_PIPE_CONNECTED: i32 = 535;

// Token & Security constants
const TOKEN_QUERY: u32 = 0x0008;
const TOKEN_USER_CLASS: u32 = 1;
const TOKEN_ELEVATION_CLASS: u32 = 20;
const SE_FILE_OBJECT: u32 = 1;
const OWNER_SECURITY_INFORMATION: u32 = 0x0000_0001;
const DACL_SECURITY_INFORMATION: u32 = 0x0000_0004;
const PROTECTED_DACL_SECURITY_INFORMATION: u32 = 0x8000_0000;
const SDDL_REVISION_1: u32 = 1;

// Process / Pipe constants
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const SEE_MASK_NOCLOSEPROCESS: u32 = 0x0000_0040;
const SW_HIDE: i32 = 0;
const WAIT_OBJECT_0: u32 = 0;
const WAIT_TIMEOUT: u32 = 0x0000_0102;
const PIPE_ACCESS_OUTBOUND: u32 = 0x0000_0002;
const FILE_FLAG_OVERLAPPED: u32 = 0x4000_0000;
const PIPE_TYPE_BYTE: u32 = 0x0000_0000;
const PIPE_READMODE_BYTE: u32 = 0x0000_0000;
const PIPE_WAIT: u32 = 0x0000_0000;
// Win32 dpapi.h: SAME_PROCESS=0x00, CROSS_PROCESS=0x01, SAME_LOGON=0x02.
// Matches both legacy C# NssmElevatedClient/Executor (flag 2) and mpt-broker (CRYPTPROTECTMEMORY_SAME_LOGON).
const CRYPTPROTECTMEMORY_SAME_LOGON: u32 = 0x0000_0002;
const BCRYPT_USE_SYSTEM_PREFERRED_RNG: u32 = 0x0000_0002;
const INVALID_HANDLE_VALUE: *mut c_void = (-1isize) as *mut c_void;

#[repr(C)]
#[derive(Clone, Copy)]
struct ServiceStatusProcess {
    service_type: u32,
    current_state: u32,
    controls_accepted: u32,
    win32_exit_code: u32,
    service_specific_exit_code: u32,
    check_point: u32,
    wait_hint: u32,
    process_id: u32,
    service_flags: u32,
}

#[repr(C)]
struct EnumServiceStatusProcessW {
    service_name: *mut u16,
    display_name: *mut u16,
    status: ServiceStatusProcess,
}

#[repr(C)]
struct QueryServiceConfigW {
    service_type: u32,
    start_type: u32,
    error_control: u32,
    binary_path_name: *mut u16,
    load_order_group: *mut u16,
    tag_id: u32,
    dependencies: *mut u16,
    service_start_name: *mut u16,
    display_name: *mut u16,
}

#[repr(C)]
struct ServiceDescriptionW {
    description: *mut u16,
}

#[repr(C)]
struct ServiceDelayedAutoStartInfo {
    delayed: i32,
}

#[repr(C)]
struct TokenElevation {
    token_is_elevated: u32,
}

#[repr(C)]
struct SidAndAttributes {
    sid: *mut c_void,
    attributes: u32,
}

#[repr(C)]
struct TokenUser {
    user: SidAndAttributes,
}

#[repr(C)]
struct SecurityAttributes {
    length: u32,
    security_descriptor: *mut c_void,
    inherit_handle: i32,
}

#[repr(C)]
struct StartupInfoW {
    cb: u32,
    reserved: *mut u16,
    desktop: *mut u16,
    title: *mut u16,
    x: u32,
    y: u32,
    x_size: u32,
    y_size: u32,
    x_count_chars: u32,
    y_count_chars: u32,
    fill_attribute: u32,
    flags: u32,
    show_window: u16,
    cb_reserved2: u16,
    lp_reserved2: *mut u8,
    std_input: *mut c_void,
    std_output: *mut c_void,
    std_error: *mut c_void,
}

#[repr(C)]
struct ProcessInformation {
    process: *mut c_void,
    thread: *mut c_void,
    process_id: u32,
    thread_id: u32,
}

#[repr(C)]
struct ShellExecuteInfoW {
    cb_size: u32,
    f_mask: u32,
    hwnd: *mut c_void,
    lp_verb: *const u16,
    lp_file: *const u16,
    lp_parameters: *const u16,
    lp_directory: *const u16,
    n_show: i32,
    h_inst_app: *mut c_void,
    lp_id_list: *mut c_void,
    lp_class: *const u16,
    hkey_class: *mut c_void,
    dw_hot_key: u32,
    h_icon_or_monitor: *mut c_void,
    process: *mut c_void,
}

#[repr(C)]
struct Overlapped {
    internal: usize,
    internal_high: usize,
    offset: u32,
    offset_high: u32,
    event: *mut c_void,
}

#[link(name = "advapi32")]
unsafe extern "system" {
    fn OpenSCManagerW(
        machine_name: *const u16,
        database_name: *const u16,
        desired_access: u32,
    ) -> *mut c_void;
    fn OpenServiceW(
        sc_manager: *mut c_void,
        service_name: *const u16,
        desired_access: u32,
    ) -> *mut c_void;
    fn CloseServiceHandle(handle: *mut c_void) -> i32;
    fn EnumServicesStatusExW(
        sc_manager: *mut c_void,
        info_level: u32,
        service_type: u32,
        service_state: u32,
        services: *mut u8,
        buf_size: u32,
        bytes_needed: *mut u32,
        services_returned: *mut u32,
        resume_handle: *mut u32,
        group_name: *const u16,
    ) -> i32;
    fn QueryServiceConfigW(
        service: *mut c_void,
        service_config: *mut u8,
        buf_size: u32,
        bytes_needed: *mut u32,
    ) -> i32;
    fn QueryServiceConfig2W(
        service: *mut c_void,
        info_level: u32,
        buffer: *mut u8,
        buf_size: u32,
        bytes_needed: *mut u32,
    ) -> i32;
    fn QueryServiceStatusEx(
        service: *mut c_void,
        info_level: u32,
        buffer: *mut u8,
        buf_size: u32,
        bytes_needed: *mut u32,
    ) -> i32;
    fn GetServiceDisplayNameW(
        sc_manager: *mut c_void,
        service_name: *const u16,
        display_name: *mut u16,
        cch_buffer: *mut u32,
    ) -> i32;
    fn GetServiceKeyNameW(
        sc_manager: *mut c_void,
        display_name: *const u16,
        service_name: *mut u16,
        cch_buffer: *mut u32,
    ) -> i32;
    fn RegOpenKeyExW(
        key: *mut c_void,
        sub_key: *const u16,
        options: u32,
        sam_desired: u32,
        result: *mut *mut c_void,
    ) -> i32;
    fn RegCloseKey(key: *mut c_void) -> i32;
    fn RegQueryValueExW(
        key: *mut c_void,
        value_name: *const u16,
        reserved: *const u32,
        value_type: *mut u32,
        data: *mut u8,
        data_len: *mut u32,
    ) -> i32;
    fn RegEnumValueW(
        key: *mut c_void,
        index: u32,
        value_name: *mut u16,
        value_name_len: *mut u32,
        reserved: *const u32,
        value_type: *mut u32,
        data: *mut u8,
        data_len: *mut u32,
    ) -> i32;
    fn RegEnumKeyExW(
        key: *mut c_void,
        index: u32,
        name: *mut u16,
        name_len: *mut u32,
        reserved: *const u32,
        class: *mut u16,
        class_len: *mut u32,
        last_write_time: *mut u64,
    ) -> i32;
    fn OpenProcessToken(
        process_handle: *mut c_void,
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
    fn ConvertSidToStringSidW(sid: *mut c_void, string_sid: *mut *mut u16) -> i32;
    fn ConvertStringSidToSidW(string_sid: *const u16, sid: *mut *mut c_void) -> i32;
    fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
        string_sd: *const u16,
        string_sd_revision: u32,
        sd: *mut *mut c_void,
        sd_size: *mut u32,
    ) -> i32;
    fn GetSecurityDescriptorDacl(
        sd: *mut c_void,
        dacl_present: *mut i32,
        dacl: *mut *mut c_void,
        dacl_defaulted: *mut i32,
    ) -> i32;
    fn SetNamedSecurityInfoW(
        object_name: *const u16,
        object_type: u32,
        security_info: u32,
        owner: *mut c_void,
        group: *mut c_void,
        dacl: *mut c_void,
        sacl: *mut c_void,
    ) -> u32;
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetCurrentProcess() -> *mut c_void;
    fn CloseHandle(handle: *mut c_void) -> i32;
    fn LocalFree(mem: *mut c_void) -> *mut c_void;
    fn CreateProcessW(
        application_name: *const u16,
        command_line: *mut u16,
        process_attributes: *const c_void,
        thread_attributes: *const c_void,
        inherit_handles: i32,
        creation_flags: u32,
        environment: *const c_void,
        current_directory: *const u16,
        startup_info: *const StartupInfoW,
        process_information: *mut ProcessInformation,
    ) -> i32;
    fn GetExitCodeProcess(process: *mut c_void, exit_code: *mut u32) -> i32;
    fn GetProcessId(process: *mut c_void) -> u32;
    fn WaitForSingleObject(handle: *mut c_void, milliseconds: u32) -> u32;
    fn WaitForMultipleObjects(
        count: u32,
        handles: *const *mut c_void,
        wait_all: i32,
        milliseconds: u32,
    ) -> u32;
    fn CreateEventW(
        security_attributes: *const SecurityAttributes,
        manual_reset: i32,
        initial_state: i32,
        name: *const u16,
    ) -> *mut c_void;
    fn CreateNamedPipeW(
        name: *const u16,
        open_mode: u32,
        pipe_mode: u32,
        max_instances: u32,
        out_buffer_size: u32,
        in_buffer_size: u32,
        default_timeout: u32,
        security_attributes: *const SecurityAttributes,
    ) -> *mut c_void;
    fn ConnectNamedPipe(pipe: *mut c_void, overlapped: *mut Overlapped) -> i32;
    fn CancelIoEx(file: *mut c_void, overlapped: *mut Overlapped) -> i32;
    fn GetOverlappedResult(
        file: *mut c_void,
        overlapped: *mut Overlapped,
        bytes_transferred: *mut u32,
        wait: i32,
    ) -> i32;
    fn WriteFile(
        file: *mut c_void,
        buffer: *const u8,
        bytes_to_write: u32,
        bytes_written: *mut u32,
        overlapped: *mut Overlapped,
    ) -> i32;
    fn FlushFileBuffers(file: *mut c_void) -> i32;
    fn DisconnectNamedPipe(pipe: *mut c_void) -> i32;
    fn GetNamedPipeClientProcessId(pipe: *mut c_void, client_process_id: *mut u32) -> i32;
}

#[link(name = "shell32")]
unsafe extern "system" {
    fn ShellExecuteExW(exec_info: *mut ShellExecuteInfoW) -> i32;
}

#[link(name = "crypt32")]
unsafe extern "system" {
    fn CryptProtectMemory(data: *mut c_void, data_len: u32, flags: u32) -> i32;
}

#[link(name = "bcrypt")]
unsafe extern "system" {
    fn BCryptGenRandom(
        algorithm: *mut c_void,
        buffer: *mut u8,
        buffer_len: u32,
        flags: u32,
    ) -> i32;
}

struct ScHandle(*mut c_void);
impl Drop for ScHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                CloseServiceHandle(self.0);
            }
        }
    }
}

struct KernelHandle(*mut c_void);
impl Drop for KernelHandle {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

struct RegKey(*mut c_void);
impl Drop for RegKey {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                RegCloseKey(self.0);
            }
        }
    }
}

struct LocalMem(*mut c_void);
impl Drop for LocalMem {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                LocalFree(self.0);
            }
        }
    }
}

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn decode_utf16_bytes(bytes: &[u8]) -> String {
    let mut words = Vec::with_capacity(bytes.len() / 2);
    for chunk in bytes.chunks_exact(2) {
        let code = u16::from_le_bytes([chunk[0], chunk[1]]);
        if code == 0 {
            break;
        }
        words.push(code);
    }
    String::from_utf16_lossy(&words)
}

fn is_valid_sid_string(sid: &str) -> bool {
    let Some(rest) = sid.strip_prefix("S-1-") else {
        return false;
    };
    !rest.is_empty()
        && rest
            .split('-')
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
}

fn alloc_aligned_u64_bytes(byte_len: usize) -> Vec<u64> {
    vec![0u64; byte_len.div_ceil(8).max(1)]
}

fn decode_multi_sz_bytes(bytes: &[u8]) -> Vec<String> {
    let mut words = Vec::with_capacity(bytes.len() / 2);
    for chunk in bytes.chunks_exact(2) {
        words.push(u16::from_le_bytes([chunk[0], chunk[1]]));
    }
    let mut out = Vec::new();
    let mut start = 0usize;
    while start < words.len() {
        if words[start] == 0 {
            break;
        }
        let mut end = start;
        while end < words.len() && words[end] != 0 {
            end += 1;
        }
        out.push(String::from_utf16_lossy(&words[start..end]));
        start = end + 1;
    }
    out
}

unsafe fn read_wide_ptr(ptr: *const u16) -> String {
    if ptr.is_null() {
        return String::new();
    }
    let mut len = 0usize;
    // SAFETY: Caller guarantees `ptr` points to a NUL-terminated UTF-16 string.
    unsafe {
        while *ptr.add(len) != 0 {
            len += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len))
    }
}

unsafe fn read_multi_sz_ptr(ptr: *const u16) -> Vec<String> {
    if ptr.is_null() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut offset = 0usize;
    // SAFETY: Caller guarantees `ptr` points to a double-NUL-terminated UTF-16 multi-string.
    unsafe {
        loop {
            let cur = ptr.add(offset);
            if *cur == 0 {
                break;
            }
            let mut len = 0usize;
            while *cur.add(len) != 0 {
                len += 1;
            }
            out.push(String::from_utf16_lossy(std::slice::from_raw_parts(cur, len)));
            offset += len + 1;
        }
    }
    out
}

pub fn fill_random(buf: &mut [u8]) -> io::Result<()> {
    let status = unsafe {
        BCryptGenRandom(
            ptr::null_mut(),
            buf.as_mut_ptr(),
            buf.len() as u32,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status));
    }
    Ok(())
}

pub fn is_current_process_elevated() -> bool {
    let mut token: *mut c_void = ptr::null_mut();
    let ok = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) };
    if ok == 0 {
        return false;
    }
    let _guard = KernelHandle(token);
    let mut elev = TokenElevation {
        token_is_elevated: 0,
    };
    let mut ret_len = 0u32;
    let ok = unsafe {
        GetTokenInformation(
            token,
            TOKEN_ELEVATION_CLASS,
            (&mut elev as *mut TokenElevation).cast::<c_void>(),
            mem::size_of::<TokenElevation>() as u32,
            &mut ret_len,
        )
    };
    ok != 0 && elev.token_is_elevated != 0
}

pub fn current_user_sid_string() -> Result<String> {
    let mut token: *mut c_void = ptr::null_mut();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        bail!("OpenProcessToken failed: {}", io::Error::last_os_error());
    }
    let _guard = KernelHandle(token);
    let mut required = 0u32;
    unsafe {
        GetTokenInformation(token, TOKEN_USER_CLASS, ptr::null_mut(), 0, &mut required);
    }
    if required == 0 {
        bail!("GetTokenInformation size failed: {}", io::Error::last_os_error());
    }
    let mut buf = alloc_aligned_u64_bytes(required as usize);
    let ok = unsafe {
        GetTokenInformation(
            token,
            TOKEN_USER_CLASS,
            buf.as_mut_ptr().cast::<c_void>(),
            required,
            &mut required,
        )
    };
    if ok == 0 {
        bail!("GetTokenInformation failed: {}", io::Error::last_os_error());
    }
    let token_user = unsafe { &*(buf.as_ptr().cast::<TokenUser>()) };
    let mut sid_str_ptr: *mut u16 = ptr::null_mut();
    if unsafe { ConvertSidToStringSidW(token_user.user.sid, &mut sid_str_ptr) } == 0 {
        bail!("ConvertSidToStringSidW failed: {}", io::Error::last_os_error());
    }
    let _sid_mem = LocalMem(sid_str_ptr.cast::<c_void>());
    Ok(unsafe { read_wide_ptr(sid_str_ptr) })
}

pub fn set_file_owner_sid(path: &Path, owner_sid: &str) -> Result<()> {
    if !is_valid_sid_string(owner_sid) {
        bail!("Owner SID is invalid.");
    }
    ensure_no_reparse_point(path)?;
    let sid_w = to_wide_null(owner_sid);
    let mut sid_ptr: *mut c_void = ptr::null_mut();
    if unsafe { ConvertStringSidToSidW(sid_w.as_ptr(), &mut sid_ptr) } == 0 {
        bail!(
            "ConvertStringSidToSidW failed: {}",
            io::Error::last_os_error()
        );
    }
    let _sid_mem = LocalMem(sid_ptr);
    let path_w = to_wide_null(&path.to_string_lossy());
    let status = unsafe {
        SetNamedSecurityInfoW(
            path_w.as_ptr(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION,
            sid_ptr,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
        )
    };
    if status != ERROR_SUCCESS {
        if status == ERROR_ACCESS_DENIED as u32 {
            bail!("当前账户无权设置请求文件所有者，操作未执行。");
        }
        bail!(
            "SetNamedSecurityInfoW(owner) failed: {}",
            io::Error::from_raw_os_error(status as i32)
        );
    }
    Ok(())
}

pub fn protect_request_directory(path: &Path, caller_sid: &str) -> Result<()> {
    if !is_valid_sid_string(caller_sid) {
        bail!("Caller SID is invalid.");
    }
    ensure_no_reparse_point_on_existing_ancestor(path)?;
    std::fs::create_dir_all(path)?;
    ensure_no_reparse_point(path)?;
    // Owner: caller SID. Protected DACL: caller, LocalSystem, BuiltinAdministrators FullControl (OICI).
    let sddl = format!("D:P(A;OICI;FA;;;{caller_sid})(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)");
    let sddl_w = to_wide_null(&sddl);
    let mut sd: *mut c_void = ptr::null_mut();
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl_w.as_ptr(),
            SDDL_REVISION_1,
            &mut sd,
            ptr::null_mut(),
        )
    } == 0
    {
        bail!(
            "ConvertStringSecurityDescriptorToSecurityDescriptorW failed: {}",
            io::Error::last_os_error()
        );
    }
    let _sd_mem = LocalMem(sd);

    let mut dacl_present = 0i32;
    let mut dacl: *mut c_void = ptr::null_mut();
    let mut dacl_defaulted = 0i32;
    if unsafe { GetSecurityDescriptorDacl(sd, &mut dacl_present, &mut dacl, &mut dacl_defaulted) }
        == 0
        || dacl_present == 0
    {
        bail!("Failed to extract protected DACL.");
    }

    let sid_w = to_wide_null(caller_sid);
    let mut owner_sid: *mut c_void = ptr::null_mut();
    if unsafe { ConvertStringSidToSidW(sid_w.as_ptr(), &mut owner_sid) } == 0 {
        bail!(
            "ConvertStringSidToSidW failed: {}",
            io::Error::last_os_error()
        );
    }
    let _owner_mem = LocalMem(owner_sid);

    let path_w = to_wide_null(&path.to_string_lossy());
    let status = unsafe {
        SetNamedSecurityInfoW(
            path_w.as_ptr(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            owner_sid,
            ptr::null_mut(),
            dacl,
            ptr::null_mut(),
        )
    };
    if status != ERROR_SUCCESS {
        if status == ERROR_ACCESS_DENIED as u32 {
            bail!("当前账户无权保护请求目录，操作未执行。");
        }
        bail!(
            "SetNamedSecurityInfoW failed: {}",
            io::Error::from_raw_os_error(status as i32)
        );
    }
    Ok(())
}

pub fn resolve_broker_path() -> Result<PathBuf> {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            for candidate in [
                parent.join(RUST_BROKER_FILE_NAME),
                parent.join("Broker").join(RUST_BROKER_FILE_NAME),
            ] {
                if candidate.is_file() {
                    validate_native_broker_path(&candidate)?;
                    return Ok(candidate);
                }
            }
        }
        let mut dir = exe.parent();
        while let Some(current) = dir {
            let candidate = current
                .join("artifacts")
                .join("build")
                .join("bin")
                .join("mpt-broker")
                .join("release")
                .join(RUST_BROKER_FILE_NAME);
            if candidate.is_file() {
                validate_native_broker_path(&candidate)?;
                return Ok(candidate);
            }
            dir = current.parent();
        }
    }
    if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA") {
        let program_root = PathBuf::from(local_app_data)
            .join("Programs")
            .join("MyPowerTools");
        for installed in [
            program_root.join(RUST_BROKER_FILE_NAME),
            program_root.join("Broker").join(RUST_BROKER_FILE_NAME),
        ] {
            if installed.is_file() {
                validate_native_broker_path(&installed)?;
                return Ok(installed);
            }
        }
    }
    bail!("未找到原生服务执行组件 mpt-broker.exe。");
}

pub fn resolve_managed_executable() -> Result<PathBuf> {
    if let Ok(exe) = std::env::current_exe() {
        let mut dir = exe.parent();
        while let Some(current) = dir {
            let candidates = [
                current.join(r"src\NssmManager.Executable\publish\win-x64\nssm-manager.exe"),
                current.join("nssm-manager.exe"),
            ];
            for candidate in candidates {
                if candidate.is_file() {
                    ensure_no_reparse_point(&candidate)?;
                    return Ok(candidate);
                }
            }
            dir = current.parent();
        }
    }
    if let Some(program_data) = std::env::var_os("ProgramData") {
        let installed = PathBuf::from(program_data)
            .join("MyPowerTools")
            .join("bin")
            .join("nssm-manager")
            .join(crate::models::NSSM_VERSION)
            .join("nssm-manager.exe");
        if installed.is_file() {
            ensure_no_reparse_point(&installed)?;
            return Ok(installed);
        }
    }
    bail!("Packaged nssm-manager.exe was not found.");
}

pub fn launch_elevated_broker_and_wait(
    request: &BrokerLaunchRequest,
    caller_sid: &str,
    password: Option<&SecretBytes>,
    cancel: CancellationToken,
) -> Result<i32> {
    if cancel.is_cancelled() {
        bail!("permission.cancelled: Windows UAC confirmation was cancelled.");
    }
    let launch_mode =
        launch_mode_for_operation(&request.operation, is_current_process_elevated())?;
    validate_native_broker_image(&request.broker_path, &request.broker_sha256)?;
    let cli_args = request.command_line_args();
    validate_broker_command_line(cli_args.get(2..).unwrap_or(&[]))?;
    set_file_owner_sid(&request.request_path, caller_sid)?;

    let pipe_guard = match (request.password_pipe.as_deref(), password) {
        (Some(pipe_name), Some(secret)) if !secret.is_empty() => {
            Some(create_secret_pipe(pipe_name, caller_sid)?)
        }
        _ => None,
    };

    let params_str = cli_args
        .iter()
        .map(|arg| quote_windows_argument(arg))
        .collect::<Vec<_>>()
        .join(" ");
    let broker_dir = request
        .broker_path
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();

    let (process_handle, process_id) = match launch_mode {
        BrokerLaunchMode::SameTokenNoConsole => {
            let broker_path_str = request.broker_path.to_string_lossy();
            let broker_path_w = to_wide_null(&broker_path_str);
            let full_cmd = format!("{} {params_str}", quote_windows_argument(&broker_path_str));
            let mut cmd_w = to_wide_null(&full_cmd);
            let dir_w = to_wide_null(&broker_dir);
            let startup = StartupInfoW {
                cb: mem::size_of::<StartupInfoW>() as u32,
                reserved: ptr::null_mut(),
                desktop: ptr::null_mut(),
                title: ptr::null_mut(),
                x: 0,
                y: 0,
                x_size: 0,
                y_size: 0,
                x_count_chars: 0,
                y_count_chars: 0,
                fill_attribute: 0,
                flags: 0,
                show_window: 0,
                cb_reserved2: 0,
                lp_reserved2: ptr::null_mut(),
                std_input: ptr::null_mut(),
                std_output: ptr::null_mut(),
                std_error: ptr::null_mut(),
            };
            let mut info = ProcessInformation {
                process: ptr::null_mut(),
                thread: ptr::null_mut(),
                process_id: 0,
                thread_id: 0,
            };
            let ok = unsafe {
                CreateProcessW(
                    broker_path_w.as_ptr(),
                    cmd_w.as_mut_ptr(),
                    ptr::null(),
                    ptr::null(),
                    0,
                    CREATE_NO_WINDOW,
                    ptr::null(),
                    if broker_dir.is_empty() {
                        ptr::null()
                    } else {
                        dir_w.as_ptr()
                    },
                    &startup,
                    &mut info,
                )
            };
            if ok == 0 {
                let err = io::Error::last_os_error();
                match err.raw_os_error() {
                    Some(ERROR_ACCESS_DENIED) => {
                        bail!("当前账户权限不足，无法启动服务执行组件，操作未执行。");
                    }
                    Some(ERROR_ELEVATION_REQUIRED) => {
                        bail!("服务执行组件要求管理员权限 (Win32 740)。");
                    }
                    _ => bail!("无法启动服务执行组件：{err}"),
                }
            }
            let _thread = KernelHandle(info.thread);
            if info.process.is_null() {
                bail!("服务执行组件未返回有效进程句柄。");
            }
            (KernelHandle(info.process), info.process_id)
        }
        BrokerLaunchMode::ElevatedUac => {
            let verb_w = to_wide_null("runas");
            let file_w = to_wide_null(&request.broker_path.to_string_lossy());
            let params_w = to_wide_null(&params_str);
            let dir_w = to_wide_null(&broker_dir);
            let mut exec_info = ShellExecuteInfoW {
                cb_size: mem::size_of::<ShellExecuteInfoW>() as u32,
                f_mask: SEE_MASK_NOCLOSEPROCESS,
                hwnd: ptr::null_mut(),
                lp_verb: verb_w.as_ptr(),
                lp_file: file_w.as_ptr(),
                lp_parameters: params_w.as_ptr(),
                lp_directory: if broker_dir.is_empty() {
                    ptr::null()
                } else {
                    dir_w.as_ptr()
                },
                n_show: SW_HIDE,
                h_inst_app: ptr::null_mut(),
                lp_id_list: ptr::null_mut(),
                lp_class: ptr::null(),
                hkey_class: ptr::null_mut(),
                dw_hot_key: 0,
                h_icon_or_monitor: ptr::null_mut(),
                process: ptr::null_mut(),
            };
            let ok = unsafe { ShellExecuteExW(&mut exec_info) };
            if ok == 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(ERROR_CANCELLED) {
                    bail!("permission.cancelled: Windows UAC confirmation was cancelled.");
                }
                bail!("Elevated Broker failed to start: {err}");
            }
            if exec_info.process.is_null() {
                bail!("Elevated Broker failed to return a process handle.");
            }
            let pid = unsafe { GetProcessId(exec_info.process) };
            (KernelHandle(exec_info.process), pid)
        }
    };

    if let (Some(pipe), Some(secret)) = (pipe_guard, password) {
        send_protected_password(&pipe, process_handle.0, process_id, secret, &cancel)?;
    }

    loop {
        if cancel.is_cancelled() {
            bail!("permission.cancelled: Windows UAC confirmation was cancelled.");
        }
        let waited = unsafe { WaitForSingleObject(process_handle.0, 100) };
        if waited == WAIT_OBJECT_0 {
            break;
        }
        if waited != WAIT_TIMEOUT {
            bail!(
                "Waiting for Elevated Broker failed: {}",
                io::Error::last_os_error()
            );
        }
    }

    let mut exit_code = 0u32;
    if unsafe { GetExitCodeProcess(process_handle.0, &mut exit_code) } == 0 {
        bail!(
            "GetExitCodeProcess failed: {}",
            io::Error::last_os_error()
        );
    }
    Ok(exit_code as i32)
}

fn create_secret_pipe(pipe_name: &str, caller_sid: &str) -> Result<KernelHandle> {
    validate_secret_pipe_name(pipe_name).map_err(anyhow::Error::msg)?;
    if !is_valid_sid_string(caller_sid) {
        bail!("Caller SID is invalid.");
    }
    let full_name = format!(r"\\.\pipe\{pipe_name}");
    let name_w = to_wide_null(&full_name);
    let sddl = format!("D:P(A;;GA;;;{caller_sid})(A;;GA;;;SY)(A;;GA;;;BA)");
    let sddl_w = to_wide_null(&sddl);
    let mut sd: *mut c_void = ptr::null_mut();
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl_w.as_ptr(),
            SDDL_REVISION_1,
            &mut sd,
            ptr::null_mut(),
        )
    } == 0
    {
        bail!(
            "Failed to build secret pipe security descriptor: {}",
            io::Error::last_os_error()
        );
    }
    let _sd_mem = LocalMem(sd);
    let sa = SecurityAttributes {
        length: mem::size_of::<SecurityAttributes>() as u32,
        security_descriptor: sd,
        inherit_handle: 0,
    };
    let handle = unsafe {
        CreateNamedPipeW(
            name_w.as_ptr(),
            PIPE_ACCESS_OUTBOUND | FILE_FLAG_OVERLAPPED,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
            1,
            4096,
            4096,
            0,
            &sa,
        )
    };
    if handle == INVALID_HANDLE_VALUE || handle.is_null() {
        bail!(
            "CreateNamedPipeW failed: {}",
            io::Error::last_os_error()
        );
    }
    Ok(KernelHandle(handle))
}

fn cancel_overlapped_and_drain(handle: *mut c_void, ov: &mut Overlapped) {
    let mut transferred = 0u32;
    unsafe {
        CancelIoEx(handle, ov);
        // Wait for kernel to release the stack-allocated Overlapped before returning.
        GetOverlappedResult(handle, ov, &mut transferred, 1);
    }
}

fn wait_overlapped_or_cancel(
    handle: *mut c_void,
    ov: &mut Overlapped,
    event: *mut c_void,
    process_handle: *mut c_void,
    cancel: &CancellationToken,
) -> Result<()> {
    let handles = [event, process_handle];
    loop {
        if cancel.is_cancelled() {
            cancel_overlapped_and_drain(handle, ov);
            bail!("permission.cancelled: 操作已取消。");
        }
        let waited = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, 100) };
        if waited == WAIT_OBJECT_0 {
            return Ok(());
        }
        if waited == WAIT_OBJECT_0 + 1 {
            cancel_overlapped_and_drain(handle, ov);
            let mut exit_code = 0u32;
            unsafe {
                GetExitCodeProcess(process_handle, &mut exit_code);
            }
            bail!(
                "Elevated Broker exited before completing the protected password exchange (exit code {exit_code})."
            );
        }
        if waited != WAIT_TIMEOUT {
            cancel_overlapped_and_drain(handle, ov);
            bail!(
                "Waiting for secret pipe I/O failed: {}",
                io::Error::last_os_error()
            );
        }
    }
}

fn send_protected_password(
    pipe: &KernelHandle,
    process_handle: *mut c_void,
    expected_process_id: u32,
    secret: &SecretBytes,
    cancel: &CancellationToken,
) -> Result<()> {
    let event = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
    if event.is_null() {
        bail!("CreateEventW failed: {}", io::Error::last_os_error());
    }
    let _event_guard = KernelHandle(event);

    let mut ov = Overlapped {
        internal: 0,
        internal_high: 0,
        offset: 0,
        offset_high: 0,
        event,
    };
    let connected_now = unsafe { ConnectNamedPipe(pipe.0, &mut ov) };
    if connected_now == 0 {
        let err = io::Error::last_os_error().raw_os_error().unwrap_or(0);
        if err == ERROR_IO_PENDING {
            wait_overlapped_or_cancel(pipe.0, &mut ov, event, process_handle, cancel)?;
            let mut ignored = 0u32;
            if unsafe { GetOverlappedResult(pipe.0, &mut ov, &mut ignored, 0) } == 0 {
                let ov_err = io::Error::last_os_error().raw_os_error().unwrap_or(0);
                if ov_err != ERROR_PIPE_CONNECTED {
                    bail!(
                        "ConnectNamedPipe failed: {}",
                        io::Error::from_raw_os_error(ov_err)
                    );
                }
            }
        } else if err != ERROR_PIPE_CONNECTED {
            bail!(
                "ConnectNamedPipe failed: {}",
                io::Error::from_raw_os_error(err)
            );
        }
    }

    if expected_process_id != 0 {
        let mut client_pid = 0u32;
        if unsafe { GetNamedPipeClientProcessId(pipe.0, &mut client_pid) } == 0 {
            let err = io::Error::last_os_error();
            unsafe {
                DisconnectNamedPipe(pipe.0);
            }
            bail!("无法校验受保护密码管道对端进程：{err}");
        }
        if !is_matching_pipe_client_pid(expected_process_id, client_pid) {
            unsafe {
                DisconnectNamedPipe(pipe.0);
            }
            bail!("受保护密码管道连接的进程与已启动的 mpt-broker.exe 不匹配。");
        }
    }

    let raw = secret.as_bytes();
    let trimmed_len = if raw.last() == Some(&0) {
        raw.len().saturating_sub(1)
    } else {
        raw.len()
    };
    if trimmed_len > 4096 {
        bail!("Service password exceeds the protected transport limit.");
    }
    let padded_len = (trimmed_len.div_ceil(16) * 16).max(16);
    let mut protected = vec![0u8; padded_len];
    protected[..trimmed_len].copy_from_slice(&raw[..trimmed_len]);

    let result = (|| -> Result<()> {
        let ok = unsafe {
            CryptProtectMemory(
                protected.as_mut_ptr().cast::<c_void>(),
                protected.len() as u32,
                CRYPTPROTECTMEMORY_SAME_LOGON,
            )
        };
        if ok == 0 {
            bail!(
                "CryptProtectMemory failed: {}",
                io::Error::last_os_error()
            );
        }
        write_all_pipe_overlapped(pipe.0, process_handle, &(trimmed_len as u32).to_le_bytes(), cancel)?;
        write_all_pipe_overlapped(
            pipe.0,
            process_handle,
            &(protected.len() as u32).to_le_bytes(),
            cancel,
        )?;
        write_all_pipe_overlapped(pipe.0, process_handle, &protected, cancel)?;
        unsafe {
            FlushFileBuffers(pipe.0);
            DisconnectNamedPipe(pipe.0);
        }
        Ok(())
    })();
    zeroize_bytes(&mut protected);
    result
}

fn write_all_pipe_overlapped(
    pipe: *mut c_void,
    process_handle: *mut c_void,
    mut data: &[u8],
    cancel: &CancellationToken,
) -> Result<()> {
    while !data.is_empty() {
        let event = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
        if event.is_null() {
            bail!("CreateEventW failed: {}", io::Error::last_os_error());
        }
        let _event_guard = KernelHandle(event);

        let mut ov = Overlapped {
            internal: 0,
            internal_high: 0,
            offset: 0,
            offset_high: 0,
            event,
        };
        let mut written = 0u32;
        let ok = unsafe { WriteFile(pipe, data.as_ptr(), data.len() as u32, &mut written, &mut ov) };
        if ok == 0 {
            let err = io::Error::last_os_error().raw_os_error().unwrap_or(0);
            if err != ERROR_IO_PENDING {
                bail!("Secret pipe write failed: {}", io::Error::from_raw_os_error(err));
            }
            wait_overlapped_or_cancel(pipe, &mut ov, event, process_handle, cancel)?;
            if unsafe { GetOverlappedResult(pipe, &mut ov, &mut written, 0) } == 0 {
                bail!("Secret pipe write failed: {}", io::Error::last_os_error());
            }
        }
        if written == 0 {
            bail!("Secret pipe write made no progress.");
        }
        data = &data[written as usize..];
    }
    Ok(())
}

fn open_scm(access: u32) -> Result<ScHandle> {
    let handle = unsafe { OpenSCManagerW(ptr::null(), ptr::null(), access) };
    if handle.is_null() {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(ERROR_ACCESS_DENIED) {
            bail!("当前账户权限不足，无法访问系统服务管理器。");
        }
        bail!("OpenSCManager failed: {err}");
    }
    Ok(ScHandle(handle))
}

fn open_service_canonical(
    scm: *mut c_void,
    name: &str,
    access: u32,
) -> Result<(ScHandle, String)> {
    validate_service_name(name).map_err(anyhow::Error::msg)?;
    let name_w = to_wide_null(name);
    let handle = unsafe { OpenServiceW(scm, name_w.as_ptr(), access) };
    if !handle.is_null() {
        let canonical = resolve_canonical_name(scm, name).unwrap_or_else(|| name.to_string());
        validate_service_name(&canonical).map_err(anyhow::Error::msg)?;
        return Ok((ScHandle(handle), canonical));
    }
    let last_err = io::Error::last_os_error();
    if last_err.raw_os_error() == Some(ERROR_ACCESS_DENIED) {
        bail!("当前账户无权访问服务「{name}」。");
    }
    if last_err.raw_os_error() == Some(ERROR_SERVICE_DOES_NOT_EXIST) {
        if let Ok(entries) = enum_services_raw(scm) {
            for (svc_name, display_name, _) in entries {
                if display_name.eq_ignore_ascii_case(name) {
                    let key_w = to_wide_null(&svc_name);
                    let h = unsafe { OpenServiceW(scm, key_w.as_ptr(), access) };
                    if !h.is_null() {
                        return Ok((ScHandle(h), svc_name));
                    }
                }
            }
        }
    }
    bail!("OpenService '{name}' failed: {last_err}");
}

fn resolve_canonical_name(scm: *mut c_void, name: &str) -> Option<String> {
    let name_w = to_wide_null(name);
    let mut display_buf = vec![0u16; 257];
    let mut display_len = display_buf.len() as u32;
    let mut ok = unsafe {
        GetServiceDisplayNameW(scm, name_w.as_ptr(), display_buf.as_mut_ptr(), &mut display_len)
    };
    if ok == 0
        && io::Error::last_os_error().raw_os_error() == Some(ERROR_INSUFFICIENT_BUFFER)
        && display_len > 0
    {
        let cap = (display_len as usize).saturating_add(1).min(4096);
        display_buf = vec![0u16; cap];
        display_len = cap as u32;
        ok = unsafe {
            GetServiceDisplayNameW(scm, name_w.as_ptr(), display_buf.as_mut_ptr(), &mut display_len)
        };
    }
    if ok == 0 {
        return None;
    }

    let mut key_buf = vec![0u16; 257];
    let mut key_len = key_buf.len() as u32;
    let mut ok = unsafe {
        GetServiceKeyNameW(scm, display_buf.as_ptr(), key_buf.as_mut_ptr(), &mut key_len)
    };
    if ok == 0
        && io::Error::last_os_error().raw_os_error() == Some(ERROR_INSUFFICIENT_BUFFER)
        && key_len > 0
    {
        let cap = (key_len as usize).saturating_add(1).min(4096);
        key_buf = vec![0u16; cap];
        key_len = cap as u32;
        ok = unsafe {
            GetServiceKeyNameW(scm, display_buf.as_ptr(), key_buf.as_mut_ptr(), &mut key_len)
        };
    }
    if ok == 0 {
        return None;
    }
    let valid_len = (key_len as usize).min(key_buf.len());
    let end = key_buf[..valid_len]
        .iter()
        .position(|&u| u == 0)
        .unwrap_or(valid_len);
    let actual = String::from_utf16_lossy(&key_buf[..end]);
    if actual.is_empty() { None } else { Some(actual) }
}

fn enum_services_raw(scm: *mut c_void) -> Result<Vec<(String, String, ServiceStatusProcess)>> {
    let mut bytes_needed = 0u32;
    let mut returned = 0u32;
    let mut resume = 0u32;
    unsafe {
        EnumServicesStatusExW(
            scm,
            SC_ENUM_PROCESS_INFO,
            SERVICE_WIN32,
            SERVICE_STATE_ALL,
            ptr::null_mut(),
            0,
            &mut bytes_needed,
            &mut returned,
            &mut resume,
            ptr::null(),
        );
    }
    let err = io::Error::last_os_error().raw_os_error().unwrap_or(0);
    if bytes_needed == 0 {
        if err == ERROR_MORE_DATA || err == 0 {
            return Ok(Vec::new());
        }
        bail!(
            "EnumServicesStatusExW failed: {}",
            io::Error::from_raw_os_error(err)
        );
    }
    let mut buf = alloc_aligned_u64_bytes(bytes_needed as usize);
    for attempt in 0..4 {
        let buf_len = (buf.len() * 8) as u32;
        resume = 0;
        returned = 0;
        let ok = unsafe {
            EnumServicesStatusExW(
                scm,
                SC_ENUM_PROCESS_INFO,
                SERVICE_WIN32,
                SERVICE_STATE_ALL,
                buf.as_mut_ptr().cast::<u8>(),
                buf_len,
                &mut bytes_needed,
                &mut returned,
                &mut resume,
                ptr::null(),
            )
        };
        if ok != 0 {
            let items_ptr = buf.as_ptr().cast::<EnumServiceStatusProcessW>();
            let mut out = Vec::with_capacity(returned as usize);
            for idx in 0..(returned as usize) {
                let item = unsafe { &*items_ptr.add(idx) };
                let name = unsafe { read_wide_ptr(item.service_name) };
                let display = unsafe { read_wide_ptr(item.display_name) };
                out.push((name, display, item.status));
            }
            return Ok(out);
        }
        let err = io::Error::last_os_error().raw_os_error().unwrap_or(0);
        if err == ERROR_MORE_DATA && attempt < 3 {
            let needed = (buf_len as usize).saturating_add(bytes_needed as usize);
            buf = alloc_aligned_u64_bytes(needed.max(buf_len as usize * 2));
            continue;
        }
        bail!(
            "EnumServicesStatusExW failed: {}",
            io::Error::from_raw_os_error(err)
        );
    }
    bail!("EnumServicesStatusExW did not stabilize after retries.");
}

fn reg_open_hklm(subkey: &str) -> Option<RegKey> {
    let subkey_w = to_wide_null(subkey);
    let mut handle: *mut c_void = ptr::null_mut();
    let status = unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, subkey_w.as_ptr(), 0, KEY_READ, &mut handle) };
    if status == ERROR_SUCCESS_STATUS && !handle.is_null() {
        Some(RegKey(handle))
    } else {
        None
    }
}

fn reg_query_raw(key: &RegKey, value_name: &str) -> Option<(u32, Vec<u8>)> {
    let name_w = to_wide_null(value_name);
    let mut value_type = 0u32;
    let mut data_len = 0u32;
    let status = unsafe {
        RegQueryValueExW(
            key.0,
            name_w.as_ptr(),
            ptr::null(),
            &mut value_type,
            ptr::null_mut(),
            &mut data_len,
        )
    };
    if status != ERROR_SUCCESS_STATUS {
        return None;
    }
    let mut data = vec![0u8; data_len as usize];
    for attempt in 0..4 {
        let mut cap = data.len() as u32;
        let status = unsafe {
            RegQueryValueExW(
                key.0,
                name_w.as_ptr(),
                ptr::null(),
                &mut value_type,
                data.as_mut_ptr(),
                &mut cap,
            )
        };
        if status == ERROR_SUCCESS_STATUS {
            data.truncate(cap as usize);
            return Some((value_type, data));
        }
        if status == ERROR_MORE_DATA && attempt < 3 {
            data.resize(cap as usize, 0);
            continue;
        }
        return None;
    }
    None
}

fn reg_read_string(key: &RegKey, value_name: &str) -> Option<String> {
    let (ty, data) = reg_query_raw(key, value_name)?;
    if ty == REG_SZ || ty == REG_EXPAND_SZ {
        Some(decode_utf16_bytes(&data))
    } else {
        None
    }
}

fn reg_read_dword(key: &RegKey, value_name: &str) -> Option<u32> {
    let (ty, data) = reg_query_raw(key, value_name)?;
    if ty == REG_DWORD && data.len() >= 4 {
        Some(u32::from_le_bytes([data[0], data[1], data[2], data[3]]))
    } else {
        None
    }
}

fn reg_read_multi_sz(key: &RegKey, value_name: &str) -> Vec<String> {
    match reg_query_raw(key, value_name) {
        Some((REG_MULTI_SZ, data)) => decode_multi_sz_bytes(&data),
        _ => Vec::new(),
    }
}

fn reg_enum_values(key: &RegKey) -> Vec<(String, u32, Vec<u8>)> {
    let mut out = Vec::new();
    let mut index = 0u32;
    let mut name_buf = vec![0u16; 16_384];
    loop {
        let mut name_len = name_buf.len() as u32;
        let mut ty = 0u32;
        let mut data_len = 0u32;
        let status = unsafe {
            RegEnumValueW(
                key.0,
                index,
                name_buf.as_mut_ptr(),
                &mut name_len,
                ptr::null(),
                &mut ty,
                ptr::null_mut(),
                &mut data_len,
            )
        };
        if status == ERROR_NO_MORE_ITEMS {
            break;
        }
        if status != ERROR_SUCCESS_STATUS && status != ERROR_MORE_DATA {
            index += 1;
            continue;
        }
        let mut data = vec![0u8; data_len as usize];
        for attempt in 0..4 {
            let mut cap = data.len() as u32;
            name_len = name_buf.len() as u32;
            let status = unsafe {
                RegEnumValueW(
                    key.0,
                    index,
                    name_buf.as_mut_ptr(),
                    &mut name_len,
                    ptr::null(),
                    &mut ty,
                    data.as_mut_ptr(),
                    &mut cap,
                )
            };
            if status == ERROR_SUCCESS_STATUS {
                let name = String::from_utf16_lossy(&name_buf[..name_len as usize]);
                data.truncate(cap as usize);
                out.push((name, ty, data));
                break;
            }
            if status == ERROR_MORE_DATA && attempt < 3 {
                data.resize(cap as usize, 0);
                continue;
            }
            break;
        }
        index += 1;
    }
    out
}

fn reg_enum_subkeys(key: &RegKey) -> Vec<String> {
    let mut out = Vec::new();
    let mut index = 0u32;
    let mut name_buf = vec![0u16; 257];
    loop {
        let mut name_len = name_buf.len() as u32;
        let status = unsafe {
            RegEnumKeyExW(
                key.0,
                index,
                name_buf.as_mut_ptr(),
                &mut name_len,
                ptr::null(),
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
            )
        };
        if status == ERROR_NO_MORE_ITEMS {
            break;
        }
        if status == ERROR_SUCCESS_STATUS {
            out.push(String::from_utf16_lossy(&name_buf[..name_len as usize]));
        }
        index += 1;
    }
    out
}

pub fn is_nssm_compatible(service_name: &str) -> bool {
    if validate_service_name(service_name).is_err() {
        return false;
    }
    let path = format!(r"{SERVICES_ROOT}\{service_name}\{PARAMETERS_KEY}");
    match reg_open_hklm(&path) {
        Some(key) => reg_read_string(&key, "Application")
            .is_some_and(|val| !val.is_empty()),
        None => false,
    }
}

pub fn read_image_path(service_name: &str) -> Result<String> {
    validate_service_name(service_name).map_err(anyhow::Error::msg)?;
    let path = format!(r"{SERVICES_ROOT}\{service_name}");
    let key = reg_open_hklm(&path)
        .ok_or_else(|| anyhow::anyhow!("Service '{service_name}' does not exist."))?;
    Ok(reg_read_string(&key, "ImagePath").unwrap_or_default())
}

struct NativeConfig {
    service_type: u32,
    startup_type: NssmStartupType,
    image_path: String,
    service_account: String,
    display_name: String,
    description: String,
    dependencies: Vec<String>,
}

fn query_native_config(scm: *mut c_void, service_name: &str) -> Result<(String, NativeConfig)> {
    let (service, canonical) = open_service_canonical(scm, service_name, SERVICE_QUERY_CONFIG)?;
    let mut required = 0u32;
    unsafe {
        QueryServiceConfigW(service.0, ptr::null_mut(), 0, &mut required);
    }
    let err = io::Error::last_os_error().raw_os_error().unwrap_or(0);
    if required == 0 || err != ERROR_INSUFFICIENT_BUFFER {
        bail!(
            "QueryServiceConfig failed: {}",
            io::Error::from_raw_os_error(err)
        );
    }
    let mut buf = alloc_aligned_u64_bytes(required as usize);
    let mut succeeded = false;
    for attempt in 0..4 {
        let cap = (buf.len() * 8) as u32;
        if unsafe {
            QueryServiceConfigW(service.0, buf.as_mut_ptr().cast::<u8>(), cap, &mut required)
        } != 0
        {
            succeeded = true;
            break;
        }
        let err = io::Error::last_os_error().raw_os_error().unwrap_or(0);
        if err == ERROR_INSUFFICIENT_BUFFER && attempt < 3 && required > 0 {
            buf = alloc_aligned_u64_bytes(required as usize);
            continue;
        }
        bail!(
            "QueryServiceConfig failed: {}",
            io::Error::from_raw_os_error(err)
        );
    }
    if !succeeded {
        bail!("QueryServiceConfig did not stabilize after retries.");
    }
    let qsc = unsafe { &*(buf.as_ptr().cast::<QueryServiceConfigW>()) };
    let delayed = qsc.start_type == 2 && query_delayed_start(service.0);
    let startup_type = match qsc.start_type {
        2 if delayed => NssmStartupType::DelayedAutomatic,
        2 => NssmStartupType::Automatic,
        4 => NssmStartupType::Disabled,
        _ => NssmStartupType::Manual,
    };
    let description = query_description(service.0);
    let config = NativeConfig {
        service_type: qsc.service_type,
        startup_type,
        image_path: unsafe { read_wide_ptr(qsc.binary_path_name) },
        service_account: {
            let s = unsafe { read_wide_ptr(qsc.service_start_name) };
            if s.is_empty() {
                "LocalSystem".to_string()
            } else {
                s
            }
        },
        display_name: {
            let s = unsafe { read_wide_ptr(qsc.display_name) };
            if s.is_empty() {
                canonical.clone()
            } else {
                s
            }
        },
        description,
        dependencies: unsafe { read_multi_sz_ptr(qsc.dependencies) },
    };
    Ok((canonical, config))
}

fn query_delayed_start(service: *mut c_void) -> bool {
    let mut info = ServiceDelayedAutoStartInfo { delayed: 0 };
    let size = mem::size_of::<ServiceDelayedAutoStartInfo>() as u32;
    let mut needed = 0u32;
    unsafe {
        QueryServiceConfig2W(
            service,
            SERVICE_CONFIG_DELAYED_AUTO_START_INFO,
            (&mut info as *mut ServiceDelayedAutoStartInfo).cast::<u8>(),
            size,
            &mut needed,
        ) != 0
            && info.delayed != 0
    }
}

fn query_description(service: *mut c_void) -> String {
    let mut required = 0u32;
    unsafe {
        QueryServiceConfig2W(
            service,
            SERVICE_CONFIG_DESCRIPTION,
            ptr::null_mut(),
            0,
            &mut required,
        );
    }
    if required == 0 {
        return String::new();
    }
    let mut buf = alloc_aligned_u64_bytes(required as usize);
    for attempt in 0..4 {
        let cap = (buf.len() * 8) as u32;
        if unsafe {
            QueryServiceConfig2W(
                service,
                SERVICE_CONFIG_DESCRIPTION,
                buf.as_mut_ptr().cast::<u8>(),
                cap,
                &mut required,
            )
        } != 0
        {
            let desc = unsafe { &*(buf.as_ptr().cast::<ServiceDescriptionW>()) };
            return unsafe { read_wide_ptr(desc.description) };
        }
        let err = io::Error::last_os_error().raw_os_error().unwrap_or(0);
        if err == ERROR_INSUFFICIENT_BUFFER && attempt < 3 && required > 0 {
            buf = alloc_aligned_u64_bytes(required as usize);
            continue;
        }
        return String::new();
    }
    String::new()
}

pub fn list_services(include_native: bool) -> Result<Vec<NssmServiceSnapshot>> {
    let scm = open_scm(SC_MANAGER_CONNECT | SC_MANAGER_ENUMERATE_SERVICE)?;
    let raw = enum_services_raw(scm.0)?;
    let mut results = Vec::new();
    for (name, display_fallback, status) in raw {
        let compatible = is_nssm_compatible(&name);
        if !compatible && !include_native {
            continue;
        }
        if compatible {
            let native = query_native_config(scm.0, &name).ok().map(|(_, c)| c);
            let params_path = format!(r"{SERVICES_ROOT}\{name}\{PARAMETERS_KEY}");
            let app = reg_open_hklm(&params_path)
                .and_then(|k| reg_read_string(&k, "Application"))
                .unwrap_or_default();
            let image_path = native
                .as_ref()
                .map(|c| c.image_path.clone())
                .or_else(|| read_image_path(&name).ok())
                .unwrap_or_default();
            let display_name = native
                .as_ref()
                .map(|c| c.display_name.clone())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| {
                    if display_fallback.is_empty() {
                        name.clone()
                    } else {
                        display_fallback.clone()
                    }
                });
            let description = native
                .as_ref()
                .map(|c| c.description.clone())
                .unwrap_or_default();
            let startup_type = native
                .as_ref()
                .map(|c| c.startup_type)
                .unwrap_or(NssmStartupType::Automatic);
            let is_managed_by_c_sharp = image_path.to_ascii_lowercase().contains("nssm-manager");
            results.push(NssmServiceSnapshot {
                name,
                display_name,
                description,
                application: app,
                image_path,
                state: NssmServiceState::from_scm_state(status.current_state),
                startup_type,
                process_id: status.process_id,
                is_nssm_compatible: true,
                is_managed_by_c_sharp,
            });
        } else {
            let image_path = read_image_path(&name).unwrap_or_default();
            results.push(NssmServiceSnapshot {
                display_name: if display_fallback.is_empty() {
                    name.clone()
                } else {
                    display_fallback
                },
                name,
                description: String::new(),
                application: String::new(),
                image_path,
                state: NssmServiceState::from_scm_state(status.current_state),
                startup_type: NssmStartupType::Manual,
                process_id: status.process_id,
                is_nssm_compatible: false,
                is_managed_by_c_sharp: false,
            });
        }
    }
    Ok(results)
}

pub fn read_configuration(service_name: &str) -> Result<NssmServiceConfiguration> {
    validate_service_name(service_name).map_err(anyhow::Error::msg)?;
    let scm = open_scm(SC_MANAGER_CONNECT | SC_MANAGER_ENUMERATE_SERVICE)?;
    let (canonical, native) = query_native_config(scm.0, service_name)?;
    let service_key_path = format!(r"{SERVICES_ROOT}\{canonical}");
    let params_path = format!(r"{service_key_path}\{PARAMETERS_KEY}");
    let params_key = reg_open_hklm(&params_path)
        .ok_or_else(|| anyhow::anyhow!("Service '{canonical}' has no NSSM Parameters key."))?;
    let application = reg_read_string(&params_key, "Application")
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("Service '{canonical}' has invalid NSSM Parameters."))?;

    let mut cfg = NssmServiceConfiguration {
        name: canonical.clone(),
        display_name: native.display_name,
        description: native.description,
        application: application.clone(),
        app_parameters: reg_read_string(&params_key, "AppParameters").unwrap_or_default(),
        app_directory: reg_read_string(&params_key, "AppDirectory").unwrap_or_default(),
        service_account: native.service_account,
        startup_type: native.startup_type,
        interactive: (native.service_type & SERVICE_INTERACTIVE_PROCESS) != 0,
        depend_on_service: native
            .dependencies
            .iter()
            .filter(|v| !v.starts_with('+'))
            .cloned()
            .collect(),
        depend_on_group: native
            .dependencies
            .iter()
            .filter(|v| v.starts_with('+'))
            .map(|v| v.trim_start_matches('+').to_string())
            .collect(),
        service_environment: reg_open_hklm(&service_key_path)
            .map(|k| reg_read_multi_sz(&k, "Environment"))
            .unwrap_or_default(),
        environment: reg_read_multi_sz(&params_key, "AppEnvironment"),
        environment_extra: reg_read_multi_sz(&params_key, "AppEnvironmentExtra"),
        app_stdin: reg_read_string(&params_key, "AppStdin").unwrap_or_default(),
        app_stdout: reg_read_string(&params_key, "AppStdout").unwrap_or_default(),
        app_stderr: reg_read_string(&params_key, "AppStderr").unwrap_or_default(),
        app_stdin_share_mode: reg_read_dword(&params_key, "AppStdinShareMode").unwrap_or(2),
        app_stdout_share_mode: reg_read_dword(&params_key, "AppStdoutShareMode").unwrap_or(3),
        app_stderr_share_mode: reg_read_dword(&params_key, "AppStderrShareMode").unwrap_or(3),
        app_stdin_creation_disposition: reg_read_dword(&params_key, "AppStdinCreationDisposition")
            .unwrap_or(3),
        app_stdout_creation_disposition: reg_read_dword(&params_key, "AppStdoutCreationDisposition")
            .unwrap_or(4),
        app_stderr_creation_disposition: reg_read_dword(&params_key, "AppStderrCreationDisposition")
            .unwrap_or(4),
        app_stdin_flags_and_attributes: reg_read_dword(&params_key, "AppStdinFlagsAndAttributes")
            .unwrap_or(128),
        app_stdout_flags_and_attributes: reg_read_dword(&params_key, "AppStdoutFlagsAndAttributes")
            .unwrap_or(128),
        app_stderr_flags_and_attributes: reg_read_dword(&params_key, "AppStderrFlagsAndAttributes")
            .unwrap_or(128),
        app_stdout_copy_and_truncate: reg_read_dword(&params_key, "AppStdoutCopyAndTruncate")
            .unwrap_or(0)
            != 0,
        app_stderr_copy_and_truncate: reg_read_dword(&params_key, "AppStderrCopyAndTruncate")
            .unwrap_or(0)
            != 0,
        redirect_hook_output: reg_read_dword(&params_key, "AppRedirectHook").unwrap_or(0) != 0,
        rotate_files: reg_read_dword(&params_key, "AppRotateFiles").unwrap_or(0) != 0,
        rotate_online: reg_read_dword(&params_key, "AppRotateOnline").unwrap_or(0) != 0,
        rotate_seconds: reg_read_dword(&params_key, "AppRotateSeconds").unwrap_or(0),
        rotate_bytes: {
            let low = reg_read_dword(&params_key, "AppRotateBytes").unwrap_or(0) as u64;
            let high = reg_read_dword(&params_key, "AppRotateBytesHigh").unwrap_or(0) as u64;
            (high << 32) | low
        },
        rotate_delay_milliseconds: reg_read_dword(&params_key, "AppRotateDelay").unwrap_or(0),
        timestamp_log: reg_read_dword(&params_key, "AppTimestampLog").unwrap_or(0) != 0,
        restart_delay_milliseconds: reg_read_dword(&params_key, "AppRestartDelay").unwrap_or(0),
        throttle_delay_milliseconds: reg_read_dword(&params_key, "AppThrottle").unwrap_or(1500),
        stop_method_skip: reg_read_dword(&params_key, "AppStopMethodSkip").unwrap_or(0),
        stop_method_console_milliseconds: reg_read_dword(&params_key, "AppStopMethodConsole")
            .unwrap_or(1500),
        stop_method_window_milliseconds: reg_read_dword(&params_key, "AppStopMethodWindow")
            .unwrap_or(1500),
        stop_method_threads_milliseconds: reg_read_dword(&params_key, "AppStopMethodThreads")
            .unwrap_or(1500),
        kill_process_tree: reg_read_dword(&params_key, "AppKillProcessTree").unwrap_or(1) != 0,
        no_console: reg_read_dword(&params_key, "AppNoConsole").unwrap_or(0) != 0,
        priority: priority_name_from_constant(
            reg_read_dword(&params_key, "AppPriority").unwrap_or(0x20),
        )
        .to_string(),
        affinity: reg_read_string(&params_key, "AppAffinity").unwrap_or_else(|| "All".to_string()),
        default_exit_action: NssmExitAction::Restart,
        exit_rules: Vec::new(),
        hooks: Vec::new(),
    };

    if cfg.app_directory.is_empty() {
        if let Some(parent) = Path::new(&application).parent() {
            if !parent.as_os_str().is_empty() {
                cfg.app_directory = parent.to_string_lossy().into_owned();
            }
        }
    }

    let exit_path = format!(r"{params_path}\{EXIT_KEY}");
    if let Some(exit_key) = reg_open_hklm(&exit_path) {
        if let Some(default_str) = reg_read_string(&exit_key, "") {
            if let Some(action) = NssmExitAction::from_name(&default_str) {
                cfg.default_exit_action = action;
            }
        }
        let mut rules = Vec::new();
        for (name, ty, data) in reg_enum_values(&exit_key) {
            if ty == REG_SZ || ty == REG_EXPAND_SZ {
                if let Ok(code) = name.parse::<u32>() {
                    if let Some(action) = NssmExitAction::from_name(&decode_utf16_bytes(&data)) {
                        rules.push(NssmExitRule {
                            exit_code: Some(code),
                            action,
                        });
                    }
                }
            }
        }
        cfg.exit_rules = rules;
    }

    let hooks_path = format!(r"{params_path}\{HOOKS_KEY}");
    if let Some(hooks_key) = reg_open_hklm(&hooks_path) {
        let mut hooks = Vec::new();
        for event_name in reg_enum_subkeys(&hooks_key) {
            let ev_path = format!(r"{hooks_path}\{event_name}");
            if let Some(ev_key) = reg_open_hklm(&ev_path) {
                for (action_name, ty, data) in reg_enum_values(&ev_key) {
                    if ty == REG_SZ || ty == REG_EXPAND_SZ {
                        hooks.push(NssmHook {
                            event: event_name.clone(),
                            action: action_name,
                            command: decode_utf16_bytes(&data),
                        });
                    }
                }
            }
        }
        cfg.hooks = hooks;
    }

    Ok(cfg)
}

pub fn query_service_status(service_name: &str) -> Result<NssmServiceState> {
    let scm = open_scm(SC_MANAGER_CONNECT | SC_MANAGER_ENUMERATE_SERVICE)?;
    let (service, _) = open_service_canonical(scm.0, service_name, SERVICE_QUERY_STATUS)?;
    let mut status = ServiceStatusProcess {
        service_type: 0,
        current_state: 0,
        controls_accepted: 0,
        win32_exit_code: 0,
        service_specific_exit_code: 0,
        check_point: 0,
        wait_hint: 0,
        process_id: 0,
        service_flags: 0,
    };
    let mut needed = 0u32;
    if unsafe {
        QueryServiceStatusEx(
            service.0,
            SC_STATUS_PROCESS_INFO,
            (&mut status as *mut ServiceStatusProcess).cast::<u8>(),
            mem::size_of::<ServiceStatusProcess>() as u32,
            &mut needed,
        )
    } == 0
    {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(ERROR_ACCESS_DENIED) {
            bail!("当前账户无权查询服务「{service_name}」状态。");
        }
        bail!("QueryServiceStatusEx failed: {err}");
    }
    Ok(NssmServiceState::from_scm_state(status.current_state))
}
