//! Windows native API layer using `windows-sys 0.61`.
//!
//! Covers:
//! - Known folders, `System32`, reparse detection, write-probe ACL verification
//! - SDDL-based protected DACLs (admin-only & caller-only) and owner SID checks
//! - Named Mutex & Named Semaphore synchronization guards
//! - `BCryptGenRandom` CSPRNG
//! - `ShellExecuteExW` (`runas`, `SW_HIDE`) elevation launcher with UAC cancel detection
//!   when not already elevated, and direct `std::process::Command` (`CREATE_NO_WINDOW`)
//!   fast-path when already elevated
//! - `SeDebugPrivilege` scoped guard + `NtQuerySystemInformation(64)` PID 4 handle sampling
//! - SCM service restart with `TermService` dependent service ordering & recovery
//! - DPAPI-protected named-pipe secret transport
//! - Full Windows NSSM backend (SCM + Registry + LSA `SeServiceLogonRight` + EventLog)

use std::ffi::OsString;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    CloseHandle, DuplicateHandle, ERROR_ACCESS_DENIED, ERROR_CANCELLED, ERROR_FILE_NOT_FOUND,
    ERROR_INSUFFICIENT_BUFFER, ERROR_INVALID_LEVEL, ERROR_MORE_DATA, ERROR_NOT_ALL_ASSIGNED,
    ERROR_SERVICE_ALREADY_RUNNING, ERROR_SERVICE_DOES_NOT_EXIST, ERROR_SERVICE_NOT_ACTIVE,
    GENERIC_READ, GENERIC_WRITE, GetLastError, HANDLE, HLOCAL, INVALID_HANDLE_VALUE, LUID,
    LocalFree, WAIT_ABANDONED, WAIT_OBJECT_0,
};
use windows_sys::Win32::Security::Authentication::Identity::{
    LSA_HANDLE, LSA_OBJECT_ATTRIBUTES, LSA_REFERENCED_DOMAIN_LIST, LSA_TRANSLATED_SID2,
    LSA_UNICODE_STRING, LsaAddAccountRights, LsaClose, LsaEnumerateAccountRights, LsaFreeMemory,
    LsaLookupNames2, LsaNtStatusToWinError, LsaOpenPolicy,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
    ConvertStringSidToSidW, GetNamedSecurityInfoW, SDDL_REVISION_1, SE_FILE_OBJECT,
    SetNamedSecurityInfoW,
};
use windows_sys::Win32::Security::Cryptography::{
    BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom, CRYPTPROTECTMEMORY_SAME_LOGON,
    CryptProtectMemory, CryptUnprotectMemory,
};
use windows_sys::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACE_HEADER, AdjustTokenPrivileges, CheckTokenMembership,
    DACL_SECURITY_INFORMATION, EqualSid, GetAce, GetSecurityDescriptorControl,
    GetSecurityDescriptorDacl, GetTokenInformation, IsValidSid, LUID_AND_ATTRIBUTES,
    LookupPrivilegeValueW, OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION,
    PSECURITY_DESCRIPTOR, SE_DACL_PROTECTED, SE_PRIVILEGE_ENABLED, SECURITY_ATTRIBUTES,
    TOKEN_ADJUST_PRIVILEGES, TOKEN_ELEVATION, TOKEN_PRIVILEGES, TOKEN_QUERY, TOKEN_USER,
    TokenElevation, TokenUser,
};
use windows_sys::Win32::Storage::FileSystem::{
    CREATE_NEW, CreateFileW, FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_TEMPORARY,
    FILE_FLAG_DELETE_ON_CLOSE, FILE_FLAG_OVERLAPPED, FILE_GENERIC_WRITE, FILE_NAME_OPENED,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, GetFileAttributesW, GetFileType,
    GetFinalPathNameByHandleW, INVALID_FILE_ATTRIBUTES, MOVEFILE_REPLACE_EXISTING,
    MOVEFILE_WRITE_THROUGH, MoveFileExW, OPEN_EXISTING, PIPE_ACCESS_OUTBOUND, ReadFile,
    SECURITY_IDENTIFICATION, VOLUME_NAME_NT, WriteFile,
};
use windows_sys::Win32::System::Com::CoTaskMemFree;
use windows_sys::Win32::System::Environment::ExpandEnvironmentStringsW;
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE, PIPE_WAIT,
    WaitNamedPipeW,
};
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WRITE, REG_BINARY, REG_DWORD, REG_EXPAND_SZ,
    REG_MULTI_SZ, REG_SZ, RegCloseKey, RegCreateKeyExW, RegDeleteTreeW, RegDeleteValueW,
    RegEnumKeyExW, RegEnumValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
};
use windows_sys::Win32::System::Services::{
    ChangeServiceConfig2W, ChangeServiceConfigW, CloseServiceHandle, ControlService,
    CreateServiceW, DeleteService, ENUM_SERVICE_STATUSW, EnumDependentServicesW, OpenSCManagerW,
    OpenServiceW, QUERY_SERVICE_CONFIGW, QueryServiceConfig2W, QueryServiceConfigW,
    QueryServiceStatusEx, SC_HANDLE, SC_MANAGER_CONNECT, SC_MANAGER_CREATE_SERVICE,
    SC_MANAGER_ENUMERATE_SERVICE, SC_STATUS_PROCESS_INFO, SERVICE_ACTIVE, SERVICE_ALL_ACCESS,
    SERVICE_AUTO_START, SERVICE_CHANGE_CONFIG, SERVICE_CONFIG_DELAYED_AUTO_START_INFO,
    SERVICE_CONFIG_DESCRIPTION, SERVICE_CONFIG_FAILURE_ACTIONS_FLAG, SERVICE_CONTINUE_PENDING,
    SERVICE_CONTROL_CONTINUE, SERVICE_CONTROL_PAUSE, SERVICE_CONTROL_STOP,
    SERVICE_DELAYED_AUTO_START_INFO, SERVICE_DEMAND_START, SERVICE_DESCRIPTIONW, SERVICE_DISABLED,
    SERVICE_ENUMERATE_DEPENDENTS, SERVICE_ERROR_NORMAL, SERVICE_FAILURE_ACTIONS_FLAG,
    SERVICE_NO_CHANGE, SERVICE_PAUSE_CONTINUE, SERVICE_PAUSE_PENDING, SERVICE_PAUSED,
    SERVICE_QUERY_CONFIG, SERVICE_QUERY_STATUS, SERVICE_RUNNING, SERVICE_START,
    SERVICE_START_PENDING, SERVICE_STATUS, SERVICE_STATUS_PROCESS, SERVICE_STOP,
    SERVICE_STOP_PENDING, SERVICE_STOPPED, SERVICE_USER_DEFINED_CONTROL, SERVICE_WIN32_OWN_PROCESS,
    StartServiceW,
};
use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;
use windows_sys::Win32::System::Threading::{
    CreateEventW, CreateMutexW, CreateSemaphoreW, GetCurrentProcess, GetExitCodeProcess,
    OpenProcess, OpenProcessToken, PROCESS_DUP_HANDLE, ReleaseMutex, ReleaseSemaphore,
    TerminateProcess, WaitForSingleObject,
};
use windows_sys::Win32::UI::Shell::{
    CommandLineToArgvW, FOLDERID_LocalAppData, FOLDERID_ProgramData, FOLDERID_ProgramFiles,
    FOLDERID_ProgramFilesX86, KF_FLAG_DEFAULT, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW,
    SHGetKnownFolderPath, ShellExecuteExW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE;

use crate::file_handles::{
    HandleObservation, HandleProbeError, HandleProbeOutput, aggregate_observations,
    read_live_filter_instances, sanitize_path_with_user,
};
use crate::lag_cleaner::{CleanupItemResult, ServiceCleanupDefinition};
use crate::nssm::{
    NssmExecError, NssmExitAction, NssmExitRule, NssmHook, NssmMigrationSnapshot,
    NssmRegistryKeySnapshot, NssmRegistryValueSnapshot, NssmServiceConfiguration,
    NssmServiceSnapshot, NssmServiceState, NssmStartupType, find_nssm_setting, is_valid_hook_name,
    parse_exit_action, priority_constant, quote_windows_argument, validate_service_name,
};
use crate::nssm_settings::{
    apply_dependency_protocol, apply_env_protocol, canonical_exit_action,
    canonicalize_affinity_spec, default_dword_for, default_string_for, is_virtual_account,
    normalize_service_account, parse_nssm_number, split_hook_name, validate_exit_subparameter,
    well_known_account_name,
};
use crate::time_util::{Timestamp, ZeroizingSecret, zeroize_bytes};

const SERVICES_ROOT: &str = r"SYSTEM\CurrentControlSet\Services";
const EVENTLOG_NSSM_KEY: &str = r"SYSTEM\CurrentControlSet\Services\EventLog\Application\NSSM";
const BUILTIN_USERS_SID: &str = "S-1-5-32-545";
const EVERYONE_SID: &str = "S-1-1-0";
const AUTHENTICATED_USERS_SID: &str = "S-1-5-11";
const INTERACTIVE_SID: &str = "S-1-5-4";
const BUILTIN_ADMINS_SID: &str = "S-1-5-32-544";
const SERVICE_CONTROL_ROTATE: u32 = 128;
const SERVICE_INTERACTIVE_PROCESS: u32 = 0x0000_0100;
const POLICY_ALL_ACCESS: u32 = 0x000F_0FFF;
const SYSTEM_EXTENDED_HANDLE_INFO: u32 = 64;
const STATUS_INFO_LENGTH_MISMATCH: i32 = 0xC000_0004u32 as i32;
const STATUS_ACCESS_DENIED: i32 = 0xC000_0022u32 as i32;
const DUPLICATE_SAME_ACCESS: u32 = 0x0000_0002;
const STILL_ACTIVE: u32 = 259;
const ERROR_IO_PENDING_CODE: u32 = 997;
const ERROR_PIPE_CONNECTED_CODE: u32 = 535;
const WAIT_TIMEOUT_CODE: u32 = 258;
const SEE_MASK_NOASYNC_FLAG: u32 = 0x0000_0100;
const SEE_MASK_FLAG_NO_UI_FLAG: u32 = 0x0000_0400;
const CREATE_NO_WINDOW_FLAG: u32 = 0x0800_0000;
const MAX_BROKER_PARAMS_UTF16: usize = 4096;

// File system dangerous write/modify rights checked against non-admin standard principals.
const DANGEROUS_USER_RIGHTS: u32 = 0x0000_0002 // FILE_WRITE_DATA / FILE_ADD_FILE
    | 0x0000_0004 // FILE_APPEND_DATA / FILE_ADD_SUBDIRECTORY
    | 0x0000_0010 // FILE_WRITE_EA
    | 0x0000_0040 // FILE_DELETE_CHILD
    | 0x0000_0100 // FILE_WRITE_ATTRIBUTES
    | 0x0001_0000 // DELETE
    | 0x0004_0000 // WRITE_DAC
    | 0x0008_0000 // WRITE_OWNER
    | 0x1000_0000 // GENERIC_ALL
    | 0x4000_0000; // GENERIC_WRITE

#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtQuerySystemInformation(
        system_information_class: u32,
        system_information: *mut std::ffi::c_void,
        system_information_length: u32,
        return_length: *mut u32,
    ) -> i32;
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn path_to_wide(p: &Path) -> Vec<u16> {
    p.as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

unsafe fn read_wide_ptr(ptr: *const u16) -> String {
    if ptr.is_null() {
        return String::new();
    }
    let mut len = 0usize;
    while unsafe { *ptr.add(len) } != 0 {
        len += 1;
    }
    let slice = unsafe { std::slice::from_raw_parts(ptr, len) };
    String::from_utf16_lossy(slice)
}

struct OwnedHandle(HANDLE);
impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

struct OwnedServiceHandle(SC_HANDLE);
impl Drop for OwnedServiceHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let _ = CloseServiceHandle(self.0);
            }
        }
    }
}

struct OwnedRegKey(HKEY);
impl Drop for OwnedRegKey {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let _ = RegCloseKey(self.0);
            }
        }
    }
}

struct OwnedLocalMem(*mut std::ffi::c_void);
impl Drop for OwnedLocalMem {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                LocalFree(self.0 as HLOCAL);
            }
        }
    }
}

pub fn fill_random_bytes(dest: &mut [u8]) -> std::io::Result<()> {
    let status = unsafe {
        BCryptGenRandom(
            std::ptr::null_mut(),
            dest.as_mut_ptr(),
            dest.len() as u32,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    };
    if status == 0 {
        Ok(())
    } else {
        Err(std::io::Error::other(format!(
            "BCryptGenRandom failed with NTSTATUS 0x{status:08x}"
        )))
    }
}

fn known_folder(id: &windows_sys::core::GUID) -> Option<PathBuf> {
    let mut raw: *mut u16 = std::ptr::null_mut();
    let hr =
        unsafe { SHGetKnownFolderPath(id, KF_FLAG_DEFAULT as u32, std::ptr::null_mut(), &mut raw) };
    if hr != 0 || raw.is_null() {
        return None;
    }
    let text = unsafe { read_wide_ptr(raw) };
    unsafe { CoTaskMemFree(raw.cast()) };
    Some(PathBuf::from(OsString::from(text)))
}

pub fn known_local_app_data() -> Option<PathBuf> {
    known_folder(&FOLDERID_LocalAppData)
}

pub fn known_program_data() -> Option<PathBuf> {
    known_folder(&FOLDERID_ProgramData)
}

pub fn known_program_files() -> Option<PathBuf> {
    known_folder(&FOLDERID_ProgramFiles)
}

pub fn known_program_files_x86() -> Option<PathBuf> {
    known_folder(&FOLDERID_ProgramFilesX86)
}

pub fn system_directory() -> Option<PathBuf> {
    let mut buf = vec![0u16; 32_768];
    let len = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32) };
    if len == 0 || (len as usize) >= buf.len() {
        return None;
    }
    Some(PathBuf::from(OsString::from_wide(&buf[..len as usize])))
}

pub fn is_reparse_point(path: &Path) -> bool {
    let wide = path_to_wide(path);
    let attrs = unsafe { GetFileAttributesW(wide.as_ptr()) };
    attrs != INVALID_FILE_ATTRIBUTES && (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0
}

pub fn move_file_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    let f = path_to_wide(from);
    let t = path_to_wide(to);
    for attempt in 0..8u32 {
        let ok = unsafe { MoveFileExW(f.as_ptr(), t.as_ptr(), MOVEFILE_WRITE_THROUGH) };
        if ok != 0 {
            return Ok(());
        }
        let err = std::io::Error::last_os_error();
        if matches!(err.raw_os_error(), Some(32) | Some(5)) && attempt < 7 && from.exists() {
            std::thread::sleep(Duration::from_millis(1 + u64::from(attempt)));
            continue;
        }
        return Err(err);
    }
    Err(std::io::Error::last_os_error())
}

pub fn move_file_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    let f = path_to_wide(from);
    let t = path_to_wide(to);
    let ok = unsafe {
        MoveFileExW(
            f.as_ptr(),
            t.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if ok != 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

fn verify_no_untrusted_write_aces(path: &Path) -> Result<(), String> {
    let wide = path_to_wide(path);
    let mut dacl = std::ptr::null_mut();
    let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    let err = unsafe {
        GetNamedSecurityInfoW(
            wide.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut dacl,
            std::ptr::null_mut(),
            &mut sd,
        )
    };
    if err != 0 || sd.is_null() {
        return Err(format!(
            "The elevated Broker ACL protection could not be verified at {} (Win32 {err}).",
            path.display()
        ));
    }
    let _sd_guard = OwnedLocalMem(sd);
    if dacl.is_null() {
        return Err(format!(
            "The elevated Broker ACL chain has a null DACL at {}.",
            path.display()
        ));
    }
    let untrusted_sids = [
        string_to_sid(BUILTIN_USERS_SID)?,
        string_to_sid(EVERYONE_SID)?,
        string_to_sid(AUTHENTICATED_USERS_SID)?,
        string_to_sid(INTERACTIVE_SID)?,
    ];
    let ace_count = unsafe { (*dacl).AceCount };
    for index in 0..ace_count {
        let mut ace_ptr: *mut std::ffi::c_void = std::ptr::null_mut();
        if unsafe { GetAce(dacl, u32::from(index), &mut ace_ptr) } == 0 || ace_ptr.is_null() {
            continue;
        }
        let header = unsafe { &*(ace_ptr.cast::<ACE_HEADER>()) };
        if header.AceType != 0 {
            continue;
        }
        let ace = unsafe { &*(ace_ptr.cast::<ACCESS_ALLOWED_ACE>()) };
        let ace_sid =
            (&ace.SidStart as *const u32).cast::<std::ffi::c_void>() as *mut std::ffi::c_void;
        if (ace.Mask & DANGEROUS_USER_RIGHTS) != 0
            && untrusted_sids
                .iter()
                .any(|sid| unsafe { EqualSid(ace_sid, sid.0) } != 0)
        {
            return Err(format!(
                "The elevated Broker ACL chain grants write access to standard users at {}.",
                path.display()
            ));
        }
    }
    Ok(())
}

pub fn verify_file_not_writable(path: &Path) -> Result<(), String> {
    if is_current_process_elevated() {
        return verify_no_untrusted_write_aces(path);
    }
    let wide = path_to_wide(path);
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            FILE_GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        )
    };
    if handle != INVALID_HANDLE_VALUE {
        unsafe {
            let _ = CloseHandle(handle);
        }
        return Err(
            "The elevated Broker executable is writable by the current standard process."
                .to_owned(),
        );
    }
    let err = unsafe { GetLastError() };
    if err == ERROR_ACCESS_DENIED {
        Ok(())
    } else {
        Err("The elevated Broker write protection could not be verified.".to_owned())
    }
}

pub fn verify_dir_rejects_write_probe(dir: &Path) -> Result<(), String> {
    if is_current_process_elevated() {
        return verify_no_untrusted_write_aces(dir);
    }
    let nonce = crate::time_util::random_hex_token(16).unwrap_or_else(|_| "probe".to_owned());
    let probe = dir.join(format!(".mpt-write-probe-{nonce}.tmp"));
    let wide = path_to_wide(&probe);
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            0,
            std::ptr::null(),
            CREATE_NEW,
            FILE_ATTRIBUTE_TEMPORARY | FILE_FLAG_DELETE_ON_CLOSE,
            std::ptr::null_mut(),
        )
    };
    if handle != INVALID_HANDLE_VALUE {
        unsafe {
            let _ = CloseHandle(handle);
        }
        return Err(format!(
            "The elevated Broker ACL chain is writable at {}.",
            dir.display()
        ));
    }
    let err = unsafe { GetLastError() };
    if err == ERROR_ACCESS_DENIED {
        Ok(())
    } else {
        Err(format!(
            "The elevated Broker directory protection could not be verified at {}.",
            dir.display()
        ))
    }
}

pub fn is_current_process_elevated() -> bool {
    let mut token: HANDLE = std::ptr::null_mut();
    let opened = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) };
    if opened == 0 || token.is_null() {
        return false;
    }
    let _guard = OwnedHandle(token);
    let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
    let mut ret_len = 0u32;
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenElevation,
            (&mut elevation as *mut TOKEN_ELEVATION).cast(),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut ret_len,
        )
    };
    ok != 0 && elevation.TokenIsElevated != 0
}

pub fn current_process_user_sid() -> Result<String, String> {
    let mut token: HANDLE = std::ptr::null_mut();
    let opened = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) };
    if opened == 0 || token.is_null() {
        return Err("OpenProcessToken failed.".to_owned());
    }
    let _guard = OwnedHandle(token);
    let mut needed = 0u32;
    unsafe {
        GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut needed);
    }
    if needed == 0 {
        return Err("GetTokenInformation(TokenUser) returned zero length.".to_owned());
    }
    let mut buf = vec![0u8; needed as usize];
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            buf.as_mut_ptr().cast(),
            needed,
            &mut needed,
        )
    };
    if ok == 0 {
        return Err("GetTokenInformation(TokenUser) failed.".to_owned());
    }
    let user = unsafe { &*(buf.as_ptr().cast::<TOKEN_USER>()) };
    sid_to_string(user.User.Sid)
}

fn sid_to_string(sid: *mut std::ffi::c_void) -> Result<String, String> {
    if sid.is_null() {
        return Err("SID pointer is null.".to_owned());
    }
    let mut raw: *mut u16 = std::ptr::null_mut();
    let ok = unsafe { ConvertSidToStringSidW(sid, &mut raw) };
    if ok == 0 || raw.is_null() {
        return Err("ConvertSidToStringSidW failed.".to_owned());
    }
    let _guard = OwnedLocalMem(raw.cast());
    Ok(unsafe { read_wide_ptr(raw) })
}

fn sddl_to_sd(sddl: &str) -> Result<OwnedLocalMem, String> {
    let wide = to_wide(sddl);
    let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    let ok = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            wide.as_ptr(),
            SDDL_REVISION_1,
            &mut sd,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 || sd.is_null() {
        return Err(format!(
            "ConvertStringSecurityDescriptorToSecurityDescriptorW failed: {}",
            unsafe { GetLastError() }
        ));
    }
    Ok(OwnedLocalMem(sd))
}

fn string_to_sid(sid_str: &str) -> Result<OwnedLocalMem, String> {
    let wide = to_wide(sid_str);
    let mut sid: *mut std::ffi::c_void = std::ptr::null_mut();
    let ok = unsafe { ConvertStringSidToSidW(wide.as_ptr(), &mut sid) };
    if ok == 0 || sid.is_null() {
        return Err(format!("ConvertStringSidToSidW failed: {}", unsafe {
            GetLastError()
        }));
    }
    Ok(OwnedLocalMem(sid))
}

fn apply_protected_dir_sddl(path: &Path, owner_sid: &str, sddl: &str) -> Result<(), String> {
    let sd = sddl_to_sd(sddl)?;
    let owner = string_to_sid(owner_sid)?;
    let mut dacl_present = 0i32;
    let mut dacl_defaulted = 0i32;
    let mut dacl = std::ptr::null_mut();
    let ok = unsafe {
        GetSecurityDescriptorDacl(sd.0, &mut dacl_present, &mut dacl, &mut dacl_defaulted)
    };
    if ok == 0 || dacl_present == 0 || dacl.is_null() {
        return Err("SDDL did not contain a valid DACL.".to_owned());
    }
    let mut wide_path = path_to_wide(path);
    let err = unsafe {
        SetNamedSecurityInfoW(
            wide_path.as_mut_ptr(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION
                | DACL_SECURITY_INFORMATION
                | PROTECTED_DACL_SECURITY_INFORMATION,
            owner.0,
            std::ptr::null_mut(),
            dacl,
            std::ptr::null(),
        )
    };
    if err != 0 {
        return Err(format!(
            "SetNamedSecurityInfoW failed with Win32 error {err}"
        ));
    }
    Ok(())
}

pub fn protect_directory_admin_only(path: &Path) -> Result<(), String> {
    // Protected DACL: SYSTEM Full, Administrators Full, Builtin\Users ReadAndExecute (0x1200a9).
    let sddl = "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1200a9;;;BU)";
    apply_protected_dir_sddl(path, BUILTIN_ADMINS_SID, sddl)
}

pub fn protect_directory_caller_only(path: &Path, caller_sid: &str) -> Result<(), String> {
    let sddl = format!("D:P(A;OICI;FA;;;{caller_sid})(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)");
    apply_protected_dir_sddl(path, caller_sid, &sddl)
}

pub fn set_file_owner_sid(path: &Path, owner_sid: &str) -> Result<(), String> {
    let owner = string_to_sid(owner_sid)?;
    let mut wide_path = path_to_wide(path);
    let err = unsafe {
        SetNamedSecurityInfoW(
            wide_path.as_mut_ptr(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION,
            owner.0,
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null(),
        )
    };
    if err != 0 {
        return Err(format!(
            "SetNamedSecurityInfoW(owner) failed with Win32 error {err}"
        ));
    }
    Ok(())
}

pub fn validate_protected_directory_acl(dir: &Path) -> Result<(), String> {
    let wide = path_to_wide(dir);
    let mut dacl = std::ptr::null_mut();
    let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    let err = unsafe {
        GetNamedSecurityInfoW(
            wide.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut dacl,
            std::ptr::null_mut(),
            &mut sd,
        )
    };
    if err != 0 || sd.is_null() {
        return Err(format!(
            "GetNamedSecurityInfoW failed with Win32 error {err}"
        ));
    }
    let _sd_guard = OwnedLocalMem(sd);

    let mut control = 0u16;
    let mut revision = 0u32;
    let ok = unsafe { GetSecurityDescriptorControl(sd, &mut control, &mut revision) };
    if ok == 0 || (control & SE_DACL_PROTECTED) == 0 {
        return Err("Protected NSSM executable directory still inherits writable ACLs.".to_owned());
    }
    if dacl.is_null() {
        return Err("Protected NSSM executable directory has a null DACL.".to_owned());
    }
    let untrusted_sids = [
        string_to_sid(BUILTIN_USERS_SID)?,
        string_to_sid(EVERYONE_SID)?,
        string_to_sid(AUTHENTICATED_USERS_SID)?,
        string_to_sid(INTERACTIVE_SID)?,
    ];
    let ace_count = unsafe { (*dacl).AceCount };
    for index in 0..ace_count {
        let mut ace_ptr: *mut std::ffi::c_void = std::ptr::null_mut();
        if unsafe { GetAce(dacl, u32::from(index), &mut ace_ptr) } == 0 || ace_ptr.is_null() {
            continue;
        }
        let header = unsafe { &*(ace_ptr.cast::<ACE_HEADER>()) };
        if header.AceType != 0 {
            // ACCESS_ALLOWED_ACE_TYPE == 0
            continue;
        }
        let ace = unsafe { &*(ace_ptr.cast::<ACCESS_ALLOWED_ACE>()) };
        let ace_sid =
            (&ace.SidStart as *const u32).cast::<std::ffi::c_void>() as *mut std::ffi::c_void;
        if (ace.Mask & DANGEROUS_USER_RIGHTS) != 0
            && untrusted_sids
                .iter()
                .any(|sid| unsafe { EqualSid(ace_sid, sid.0) } != 0)
        {
            return Err(
                "Protected NSSM executable directory grants write access to standard users."
                    .to_owned(),
            );
        }
    }
    Ok(())
}

pub fn verify_file_owner_matches_current_user(path: &Path) -> Result<(), NssmExecError> {
    let caller_sid_str = current_process_user_sid().map_err(NssmExecError::unauthorized)?;
    let caller_sid = string_to_sid(&caller_sid_str).map_err(NssmExecError::unauthorized)?;
    let wide = path_to_wide(path);
    let mut owner_sid: *mut std::ffi::c_void = std::ptr::null_mut();
    let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    let err = unsafe {
        GetNamedSecurityInfoW(
            wide.as_ptr(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut owner_sid,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut sd,
        )
    };
    if err != 0 || sd.is_null() || owner_sid.is_null() {
        return Err(NssmExecError::unauthorized(
            "Request owner does not match the elevated caller identity.",
        ));
    }
    let _sd_guard = OwnedLocalMem(sd);
    if unsafe { EqualSid(owner_sid, caller_sid.0) } == 0 {
        return Err(NssmExecError::unauthorized(
            "Request owner does not match the elevated caller identity.",
        ));
    }
    // Silence unused warning if CheckTokenMembership is needed elsewhere.
    let _ = CheckTokenMembership;
    Ok(())
}

pub struct NamedMutexGuard {
    handle: HANDLE,
    acquired: bool,
}

impl NamedMutexGuard {
    pub fn acquire(name: &str, timeout: Duration) -> Result<Self, String> {
        let wide = to_wide(name);
        let handle = unsafe { CreateMutexW(std::ptr::null(), 0, wide.as_ptr()) };
        if handle.is_null() {
            return Err("CreateMutexW failed.".to_owned());
        }
        let wait_ms = timeout.as_millis().min(u32::MAX as u128) as u32;
        let rc = unsafe { WaitForSingleObject(handle, wait_ms) };
        if rc == WAIT_OBJECT_0 || rc == WAIT_ABANDONED {
            Ok(Self {
                handle,
                acquired: true,
            })
        } else {
            unsafe {
                let _ = CloseHandle(handle);
            }
            Err("Timed out acquiring named mutex.".to_owned())
        }
    }
}

impl Drop for NamedMutexGuard {
    fn drop(&mut self) {
        if self.acquired {
            unsafe {
                let _ = ReleaseMutex(self.handle);
            }
        }
        if !self.handle.is_null() {
            unsafe {
                let _ = CloseHandle(self.handle);
            }
        }
    }
}

pub struct NamedSemaphoreGuard {
    handle: HANDLE,
    acquired: bool,
}

impl NamedSemaphoreGuard {
    pub fn acquire(name: &str, timeout: Duration) -> Result<Self, String> {
        let wide = to_wide(name);
        let handle = unsafe { CreateSemaphoreW(std::ptr::null(), 1, 1, wide.as_ptr()) };
        if handle.is_null() {
            return Err("CreateSemaphoreW failed.".to_owned());
        }
        let wait_ms = timeout.as_millis().min(u32::MAX as u128) as u32;
        let rc = unsafe { WaitForSingleObject(handle, wait_ms) };
        if rc == WAIT_OBJECT_0 {
            Ok(Self {
                handle,
                acquired: true,
            })
        } else {
            unsafe {
                let _ = CloseHandle(handle);
            }
            Err("Timed out acquiring named semaphore.".to_owned())
        }
    }
}

impl Drop for NamedSemaphoreGuard {
    fn drop(&mut self) {
        if self.acquired {
            unsafe {
                let _ = ReleaseSemaphore(self.handle, 1, std::ptr::null_mut());
            }
        }
        if !self.handle.is_null() {
            unsafe {
                let _ = CloseHandle(self.handle);
            }
        }
    }
}

pub fn shell_execute_runas_wait(
    executable: &Path,
    args: &[String],
    working_dir: Option<&Path>,
    timeout: Duration,
) -> Result<i32, String> {
    shell_execute_runas_wait_cancellable(executable, args, working_dir, timeout, None)
}

#[derive(Debug)]
pub(crate) enum RunasError {
    UacCancelled,
    Cancelled,
    TimedOut,
    Failed(String),
}

impl std::fmt::Display for RunasError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UacCancelled => f.write_str("Windows UAC confirmation was cancelled."),
            Self::Cancelled => f.write_str("Broker operation was cancelled."),
            Self::TimedOut => f.write_str("Broker exceeded its execution deadline."),
            Self::Failed(msg) => f.write_str(msg),
        }
    }
}

pub(crate) fn validate_same_token_broker_launch(
    executable: &Path,
    args: &[String],
    working_dir: Option<&Path>,
) -> Result<(PathBuf, PathBuf), RunasError> {
    crate::protected::reject_device_or_ads_path(executable).map_err(RunasError::Failed)?;
    if !executable.is_absolute() {
        return Err(RunasError::Failed(
            "Broker path is missing or is not absolute.".to_owned(),
        ));
    }
    crate::protected::ensure_no_reparse_point(executable).map_err(RunasError::Failed)?;
    let normalized_exe = crate::protected::normalize_lexical(executable);
    if !normalized_exe.is_absolute() || !normalized_exe.is_file() {
        return Err(RunasError::Failed(
            "Broker path is missing or is not absolute.".to_owned(),
        ));
    }
    let name_ok = normalized_exe
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case(crate::protected::RUST_BROKER_FILE_NAME));
    if !name_ok {
        return Err(RunasError::Failed(
            "Broker binary must be the fixed Rust mpt-broker.exe executable.".to_owned(),
        ));
    }
    crate::protected::ensure_no_reparse_point(&normalized_exe).map_err(RunasError::Failed)?;
    if !crate::protected::is_gui_pe_executable(&normalized_exe).map_err(RunasError::Failed)? {
        return Err(RunasError::Failed(
            "Broker binary must be a Windows GUI subsystem executable.".to_owned(),
        ));
    }
    let verified_parent = normalized_exe
        .parent()
        .ok_or_else(|| RunasError::Failed("Broker executable has no parent directory.".to_owned()))?
        .to_path_buf();
    if !verified_parent.is_dir() {
        return Err(RunasError::Failed(
            "Broker executable parent directory is missing.".to_owned(),
        ));
    }
    if let Some(dir) = working_dir {
        crate::protected::reject_device_or_ads_path(dir).map_err(RunasError::Failed)?;
        if !dir.is_absolute() {
            return Err(RunasError::Failed(
                "Broker working directory must be absolute.".to_owned(),
            ));
        }
        crate::protected::ensure_no_reparse_point(dir).map_err(RunasError::Failed)?;
        if !crate::protected::paths_equal(dir, &verified_parent) {
            return Err(RunasError::Failed(
                "Broker working directory must match the verified executable parent directory."
                    .to_owned(),
            ));
        }
    }
    if args.iter().any(|a| a.contains('\0')) {
        return Err(RunasError::Failed(
            "Broker command line contains a NUL character.".to_owned(),
        ));
    }
    let params_joined = args
        .iter()
        .map(|a| quote_windows_argument(a))
        .collect::<Vec<_>>()
        .join(" ");
    if params_joined.encode_utf16().count() + 1 > MAX_BROKER_PARAMS_UTF16 {
        return Err(RunasError::Failed(
            "Broker command line exceeded safety limit.".to_owned(),
        ));
    }
    Ok((normalized_exe, verified_parent))
}

pub(crate) fn build_same_token_broker_command(
    executable: &Path,
    args: &[String],
    verified_parent: &Path,
) -> std::process::Command {
    use std::os::windows::process::CommandExt;

    let mut cmd = std::process::Command::new(executable);
    cmd.args(args)
        .current_dir(verified_parent)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .creation_flags(CREATE_NO_WINDOW_FLAG);
    cmd
}

/// Launches the prevalidated fixed Rust `mpt-broker.exe` GUI executable:
/// - When the current process is already elevated, spawns directly via `std::process::Command`
///   (`CREATE_NO_WINDOW`) without a redundant UAC prompt.
/// - Otherwise requests Windows UAC elevation via `ShellExecuteExW` (`Verb = "runas"`, `SW_HIDE`).
pub(crate) fn shell_execute_runas_wait_typed(
    executable: &Path,
    args: &[String],
    working_dir: Option<&Path>,
    timeout: Duration,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> Result<i32, RunasError> {
    let (normalized_exe, verified_parent) =
        validate_same_token_broker_launch(executable, args, working_dir)?;
    if cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Acquire)) {
        return Err(RunasError::Cancelled);
    }
    if timeout.is_zero() {
        return Err(RunasError::TimedOut);
    }

    if is_current_process_elevated() {
        let mut cmd = build_same_token_broker_command(&normalized_exe, args, &verified_parent);
        let mut child = cmd
            .spawn()
            .map_err(|e| RunasError::Failed(format!("Failed to launch Broker process: {e}")))?;

        let deadline = Instant::now() + timeout;
        loop {
            if cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Acquire)) {
                let _ = child.kill();
                let _ = child.wait();
                return Err(RunasError::Cancelled);
            }
            match child.try_wait() {
                Ok(Some(status)) => return Ok(status.code().unwrap_or(-1)),
                Ok(None) => {
                    let now = Instant::now();
                    if now >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(RunasError::TimedOut);
                    }
                    let slice = (deadline - now).min(Duration::from_millis(25));
                    std::thread::sleep(slice);
                }
                Err(e) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(RunasError::Failed(format!(
                        "Failed while waiting for Broker process: {e}"
                    )));
                }
            }
        }
    }

    let verb = to_wide("runas");
    let file = path_to_wide(&normalized_exe);
    let params_joined = args
        .iter()
        .map(|a| quote_windows_argument(a))
        .collect::<Vec<_>>()
        .join(" ");
    let params = to_wide(&params_joined);
    if params.len() > MAX_BROKER_PARAMS_UTF16 {
        return Err(RunasError::Failed(
            "Elevated Broker command line exceeded safety limit.".to_owned(),
        ));
    }
    let dir_wide = path_to_wide(&verified_parent);

    let mut sei: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
    sei.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
    sei.fMask = SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC_FLAG | SEE_MASK_FLAG_NO_UI_FLAG;
    sei.lpVerb = verb.as_ptr();
    sei.lpFile = file.as_ptr();
    sei.lpParameters = params.as_ptr();
    sei.lpDirectory = dir_wide.as_ptr();
    sei.nShow = SW_HIDE;

    let ok = unsafe { ShellExecuteExW(&mut sei) };
    if ok == 0 {
        let err = unsafe { GetLastError() };
        if err == ERROR_CANCELLED {
            return Err(RunasError::UacCancelled);
        }
        return Err(RunasError::Failed(format!(
            "ShellExecuteExW failed with Win32 error {err}."
        )));
    }
    if sei.hProcess.is_null() {
        return Err(RunasError::Failed(
            "Elevated Broker process handle was unavailable.".to_owned(),
        ));
    }
    let process = OwnedHandle(sei.hProcess);
    let deadline = Instant::now() + timeout;
    loop {
        if cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Acquire)) {
            unsafe {
                let _ = TerminateProcess(process.0, 1);
            }
            return Err(RunasError::Cancelled);
        }
        let now = Instant::now();
        if now >= deadline {
            unsafe {
                let _ = TerminateProcess(process.0, 1);
            }
            return Err(RunasError::TimedOut);
        }
        let slice = (deadline - now).min(Duration::from_millis(100));
        let wait_ms = slice.as_millis().max(1).min(u32::MAX as u128) as u32;
        let waited = unsafe { WaitForSingleObject(process.0, wait_ms) };
        if waited == WAIT_OBJECT_0 {
            break;
        }
        if waited != WAIT_TIMEOUT_CODE {
            unsafe {
                let _ = TerminateProcess(process.0, 1);
            }
            return Err(RunasError::Failed(format!(
                "WaitForSingleObject failed with status {waited}."
            )));
        }
    }
    let mut exit_code = STILL_ACTIVE;
    if unsafe { GetExitCodeProcess(process.0, &mut exit_code) } == 0 {
        return Err(RunasError::Failed(
            "Failed to query elevated Broker exit code.".to_owned(),
        ));
    }
    Ok(exit_code as i32)
}

pub fn shell_execute_runas_wait_cancellable(
    executable: &Path,
    args: &[String],
    working_dir: Option<&Path>,
    timeout: Duration,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> Result<i32, String> {
    shell_execute_runas_wait_typed(executable, args, working_dir, timeout, cancel)
        .map_err(|e| e.to_string())
}

pub fn expand_env_strings(input: &str) -> String {
    let wide = to_wide(input);
    let needed = unsafe { ExpandEnvironmentStringsW(wide.as_ptr(), std::ptr::null_mut(), 0) };
    if needed == 0 {
        return input.to_owned();
    }
    let mut buf = vec![0u16; needed as usize];
    let written = unsafe { ExpandEnvironmentStringsW(wide.as_ptr(), buf.as_mut_ptr(), needed) };
    if written == 0 {
        return input.to_owned();
    }
    let len = (written as usize).saturating_sub(1).min(buf.len());
    String::from_utf16_lossy(&buf[..len])
}

pub fn parse_command_line_w(cmd_line: &str) -> Result<Vec<String>, NssmExecError> {
    if cmd_line.trim().is_empty() {
        return Ok(Vec::new());
    }
    let wide = to_wide(cmd_line);
    let mut count = 0i32;
    let argv = unsafe { CommandLineToArgvW(wide.as_ptr(), &mut count) };
    if argv.is_null() {
        return Err(NssmExecError::win32(
            unsafe { GetLastError() } as i32,
            "CommandLineToArgvW",
        ));
    }
    let _guard = OwnedLocalMem(argv.cast());
    let mut out = Vec::with_capacity(count.max(0) as usize);
    for i in 0..count.max(0) as usize {
        let ptr = unsafe { *argv.add(i) };
        out.push(unsafe { read_wide_ptr(ptr) });
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// DPAPI-protected named pipe secret transport
// ---------------------------------------------------------------------------

pub struct DpapiSecretPipeServer {
    handle: OwnedHandle,
}

// SAFETY: DpapiSecretPipeServer uniquely owns an OS named pipe handle and transfers it
// to a single server thread.
unsafe impl Send for DpapiSecretPipeServer {}

impl DpapiSecretPipeServer {
    pub fn create(pipe_name: &str, caller_sid: &str) -> Result<Self, String> {
        let sddl = format!("D:P(A;;FA;;;{caller_sid})(A;;FA;;;SY)(A;;FA;;;BA)");
        let sd = sddl_to_sd(&sddl)?;
        let sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd.0,
            bInheritHandle: 0,
        };
        let full_name = to_wide(&format!(r"\\.\pipe\{pipe_name}"));
        let handle = unsafe {
            CreateNamedPipeW(
                full_name.as_ptr(),
                PIPE_ACCESS_OUTBOUND | FILE_FLAG_OVERLAPPED,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                1,
                4096,
                4096,
                30_000,
                &sa,
            )
        };
        if handle == INVALID_HANDLE_VALUE || handle.is_null() {
            return Err(format!("CreateNamedPipeW failed: {}", unsafe {
                GetLastError()
            }));
        }
        Ok(Self {
            handle: OwnedHandle(handle),
        })
    }

    pub fn serve_secret_cancellable(
        self,
        secret: &ZeroizingSecret,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> Result<(), String> {
        let event_raw = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        if event_raw.is_null() {
            return Err(format!("CreateEventW failed: {}", unsafe {
                GetLastError()
            }));
        }
        let event = OwnedHandle(event_raw);
        let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
        overlapped.hEvent = event.0;

        let connected = unsafe { ConnectNamedPipe(self.handle.0, &mut overlapped) };
        if connected == 0 {
            let err = unsafe { GetLastError() };
            if err == ERROR_IO_PENDING_CODE {
                let deadline = Instant::now() + Duration::from_secs(30);
                loop {
                    if cancel.load(std::sync::atomic::Ordering::Acquire)
                        || Instant::now() >= deadline
                    {
                        unsafe {
                            let _ = CancelIoEx(self.handle.0, &overlapped);
                            let mut transferred = 0u32;
                            let _ = GetOverlappedResult(
                                self.handle.0,
                                &overlapped,
                                &mut transferred,
                                1,
                            );
                        }
                        return Err("Secret pipe wait cancelled or timed out.".to_owned());
                    }
                    let waited = unsafe { WaitForSingleObject(event.0, 100) };
                    if waited == WAIT_OBJECT_0 {
                        let mut transferred = 0u32;
                        let done = unsafe {
                            GetOverlappedResult(self.handle.0, &overlapped, &mut transferred, 0)
                        };
                        if done == 0 {
                            return Err(format!(
                                "ConnectNamedPipe overlapped completion failed: {}",
                                unsafe { GetLastError() }
                            ));
                        }
                        break;
                    }
                    if waited != WAIT_TIMEOUT_CODE {
                        unsafe {
                            let _ = CancelIoEx(self.handle.0, &overlapped);
                            let mut transferred = 0u32;
                            let _ = GetOverlappedResult(
                                self.handle.0,
                                &overlapped,
                                &mut transferred,
                                1,
                            );
                        }
                        return Err(format!("WaitForSingleObject(pipe) failed: {waited}"));
                    }
                }
            } else if err != ERROR_PIPE_CONNECTED_CODE {
                return Err(format!("ConnectNamedPipe failed with Win32 error {err}"));
            }
        }
        let secret_bytes = secret.as_bytes();
        if secret_bytes.len() > 4096 {
            return Err("Service password exceeds protected transport limit.".to_owned());
        }
        let padded_len = (secret_bytes.len().div_ceil(16) * 16).max(16);
        let mut protected = vec![0u8; padded_len];
        protected[..secret_bytes.len()].copy_from_slice(secret_bytes);

        let res = (|| -> Result<(), String> {
            let ok = unsafe {
                CryptProtectMemory(
                    protected.as_mut_ptr().cast(),
                    protected.len() as u32,
                    CRYPTPROTECTMEMORY_SAME_LOGON,
                )
            };
            if ok == 0 {
                return Err(format!("CryptProtectMemory failed: {}", unsafe {
                    GetLastError()
                }));
            }
            write_pipe_overlapped(
                self.handle.0,
                event.0,
                &(secret_bytes.len() as u32).to_le_bytes(),
                cancel,
            )?;
            write_pipe_overlapped(
                self.handle.0,
                event.0,
                &(protected.len() as u32).to_le_bytes(),
                cancel,
            )?;
            write_pipe_overlapped(self.handle.0, event.0, &protected, cancel)?;
            Ok(())
        })();
        zeroize_bytes(&mut protected);
        res
    }
}

fn write_pipe_overlapped(
    handle: HANDLE,
    event: HANDLE,
    mut data: &[u8],
    cancel: &std::sync::atomic::AtomicBool,
) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !data.is_empty() {
        let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
        overlapped.hEvent = event;
        let mut written = 0u32;
        let ok = unsafe {
            WriteFile(
                handle,
                data.as_ptr(),
                data.len() as u32,
                &mut written,
                &mut overlapped,
            )
        };
        if ok == 0 {
            let err = unsafe { GetLastError() };
            if err != ERROR_IO_PENDING_CODE {
                return Err(format!("WriteFile(pipe) failed: {err}"));
            }
            loop {
                if cancel.load(std::sync::atomic::Ordering::Acquire) || Instant::now() >= deadline {
                    unsafe {
                        let _ = CancelIoEx(handle, &overlapped);
                        let mut done_bytes = 0u32;
                        let _ = GetOverlappedResult(handle, &overlapped, &mut done_bytes, 1);
                    }
                    return Err("WriteFile(pipe) cancelled or timed out.".to_owned());
                }
                let waited = unsafe { WaitForSingleObject(event, 100) };
                if waited == WAIT_OBJECT_0 {
                    let res = unsafe { GetOverlappedResult(handle, &overlapped, &mut written, 0) };
                    if res == 0 {
                        return Err(format!("GetOverlappedResult(pipe) failed: {}", unsafe {
                            GetLastError()
                        }));
                    }
                    break;
                }
                if waited != WAIT_TIMEOUT_CODE {
                    unsafe {
                        let _ = CancelIoEx(handle, &overlapped);
                        let mut done_bytes = 0u32;
                        let _ = GetOverlappedResult(handle, &overlapped, &mut done_bytes, 1);
                    }
                    return Err(format!("WaitForSingleObject(pipe write) failed: {waited}"));
                }
            }
        }
        if written == 0 {
            return Err("WriteFile(pipe) wrote zero bytes.".to_owned());
        }
        data = &data[written as usize..];
    }
    Ok(())
}

fn read_pipe_exact(handle: HANDLE, mut dest: &mut [u8]) -> Result<(), NssmExecError> {
    while !dest.is_empty() {
        let mut read = 0u32;
        let ok = unsafe {
            ReadFile(
                handle,
                dest.as_mut_ptr(),
                dest.len() as u32,
                &mut read,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 || read == 0 {
            return Err(NssmExecError::win32(
                unsafe { GetLastError() } as i32,
                "ReadFile(secret pipe)",
            ));
        }
        let (_, tail) = dest.split_at_mut(read as usize);
        dest = tail;
    }
    Ok(())
}

pub fn read_dpapi_password_pipe(pipe_name: &str) -> Result<ZeroizingSecret, NssmExecError> {
    let full_name = to_wide(&format!(r"\\.\pipe\{pipe_name}"));
    let _ = unsafe { WaitNamedPipeW(full_name.as_ptr(), 30_000) };
    let handle = unsafe {
        CreateFileW(
            full_name.as_ptr(),
            GENERIC_READ,
            0,
            std::ptr::null(),
            OPEN_EXISTING,
            SECURITY_IDENTIFICATION,
            std::ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE || handle.is_null() {
        return Err(NssmExecError::win32(
            unsafe { GetLastError() } as i32,
            "CreateFileW(secret pipe)",
        ));
    }
    let _guard = OwnedHandle(handle);

    let mut len_buf = [0u8; 4];
    read_pipe_exact(handle, &mut len_buf)?;
    let secret_len = u32::from_le_bytes(len_buf) as usize;
    if secret_len > 4096 {
        return Err(NssmExecError::invalid_data(
            "Service password exceeds the protected transport limit.",
        ));
    }
    read_pipe_exact(handle, &mut len_buf)?;
    let protected_len = u32::from_le_bytes(len_buf) as usize;
    if !(16..=4112).contains(&protected_len)
        || protected_len % 16 != 0
        || protected_len < secret_len
    {
        return Err(NssmExecError::invalid_data(
            "Protected password payload length is invalid.",
        ));
    }

    let mut secret_buf = vec![0u8; protected_len];
    if let Err(err) = read_pipe_exact(handle, &mut secret_buf) {
        zeroize_bytes(&mut secret_buf);
        return Err(err);
    }
    let ok = unsafe {
        CryptUnprotectMemory(
            secret_buf.as_mut_ptr().cast(),
            secret_buf.len() as u32,
            CRYPTPROTECTMEMORY_SAME_LOGON,
        )
    };
    if ok == 0 {
        let err = unsafe { GetLastError() } as i32;
        zeroize_bytes(&mut secret_buf);
        return Err(NssmExecError::win32(err, "CryptUnprotectMemory"));
    }

    let plain = secret_buf[..secret_len].to_vec();
    zeroize_bytes(&mut secret_buf);
    ZeroizingSecret::from_utf8_bytes(plain)
        .map_err(|_| NssmExecError::invalid_data("Service password is not valid UTF-8."))
}

// ---------------------------------------------------------------------------
// PID 4 System File Handle Sampling (SeDebugPrivilege + NtQuerySystemInformation)
// ---------------------------------------------------------------------------

struct DebugPrivilegeScope {
    token: Option<OwnedHandle>,
    previous: TOKEN_PRIVILEGES,
    enabled: bool,
}

impl DebugPrivilegeScope {
    fn enable() -> Self {
        let mut token: HANDLE = std::ptr::null_mut();
        if unsafe {
            OpenProcessToken(
                GetCurrentProcess(),
                TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
                &mut token,
            )
        } == 0
            || token.is_null()
        {
            return Self {
                token: None,
                previous: unsafe { std::mem::zeroed() },
                enabled: false,
            };
        }
        let owned = OwnedHandle(token);
        let priv_name = to_wide("SeDebugPrivilege");
        let mut luid = LUID {
            LowPart: 0,
            HighPart: 0,
        };
        if unsafe { LookupPrivilegeValueW(std::ptr::null(), priv_name.as_ptr(), &mut luid) } == 0 {
            return Self {
                token: Some(owned),
                previous: unsafe { std::mem::zeroed() },
                enabled: false,
            };
        }
        let requested = TOKEN_PRIVILEGES {
            PrivilegeCount: 1,
            Privileges: [LUID_AND_ATTRIBUTES {
                Luid: luid,
                Attributes: SE_PRIVILEGE_ENABLED,
            }],
        };
        let mut previous: TOKEN_PRIVILEGES = unsafe { std::mem::zeroed() };
        let mut ret_len = 0u32;
        let ok = unsafe {
            AdjustTokenPrivileges(
                owned.0,
                0,
                &requested,
                std::mem::size_of::<TOKEN_PRIVILEGES>() as u32,
                &mut previous,
                &mut ret_len,
            )
        };
        if ok == 0 || unsafe { GetLastError() } == ERROR_NOT_ALL_ASSIGNED {
            return Self {
                token: Some(owned),
                previous,
                enabled: false,
            };
        }
        Self {
            token: Some(owned),
            previous,
            enabled: true,
        }
    }
}

impl Drop for DebugPrivilegeScope {
    fn drop(&mut self) {
        if self.enabled
            && let Some(token) = &self.token
        {
            unsafe {
                let _ = AdjustTokenPrivileges(
                    token.0,
                    0,
                    &self.previous,
                    0,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                );
            }
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct SystemHandleTableEntryInfoEx {
    object: *mut std::ffi::c_void,
    unique_process_id: usize,
    handle_value: usize,
    granted_access: u32,
    creator_back_trace_index: u16,
    object_type_index: u16,
    handle_attributes: u32,
    reserved: u32,
}

fn query_extended_handle_table() -> Result<Option<Vec<u8>>, HandleProbeError> {
    const MAX_BUFFER_BYTES: usize = 512 * 1024 * 1024;
    let mut requested = 128usize * 1024 * 1024;
    for _ in 0..5 {
        let mut buf = vec![0u8; requested];
        let mut returned = 0u32;
        let status = unsafe {
            NtQuerySystemInformation(
                SYSTEM_EXTENDED_HANDLE_INFO,
                buf.as_mut_ptr().cast(),
                requested as u32,
                &mut returned,
            )
        };
        if status == 0 {
            return Ok(Some(buf));
        }
        if status == STATUS_ACCESS_DENIED {
            return Ok(None);
        }
        if status != STATUS_INFO_LENGTH_MISMATCH {
            return Err(HandleProbeError::Rejected(format!(
                "NtQuerySystemInformation failed with NTSTATUS 0x{status:08x}"
            )));
        }
        let grown = (returned as usize)
            .saturating_add(1024 * 1024)
            .max(requested.saturating_mul(2));
        if grown > MAX_BUFFER_BYTES {
            return Err(HandleProbeError::Rejected(
                "System handle table exceeds the diagnostic safety limit.".to_owned(),
            ));
        }
        requested = grown;
    }
    Err(HandleProbeError::Rejected(
        "System handle table did not stabilize after bounded retries.".to_owned(),
    ))
}

pub fn sample_system_file_handles(
    file_type_index: u16,
    expected_file_handles: u64,
    maximum_samples: usize,
) -> Result<HandleProbeOutput, HandleProbeError> {
    let debug = DebugPrivilegeScope::enable();
    let Some(buffer) = query_extended_handle_table()? else {
        let filter_instances = read_live_filter_instances();
        let summary = format!(
            "Broker running with the current token lacks access to query the system handle table (NTSTATUS 0xc0000022 / Win32 5); this protected diagnostic is unavailable without separate administrator privileges. Enumerated {} live minifilter-to-volume instances instead.",
            filter_instances.len()
        );
        return Ok(HandleProbeOutput {
            total_file_handles: 0,
            requested_samples: 0,
            attempted_samples: 0,
            duplicated_samples: 0,
            resolved_path_samples: 0,
            debug_privilege_enabled: debug.enabled,
            requires_kernel_driver: false,
            native_error_code: ERROR_ACCESS_DENIED as i32,
            summary,
            groups: Vec::new(),
            filter_instances,
        });
    };
    let header_bytes = std::mem::size_of::<usize>() * 2;
    let entry_bytes = std::mem::size_of::<SystemHandleTableEntryInfoEx>();
    if buffer.len() < header_bytes {
        return Err(HandleProbeError::Rejected(
            "System handle table header is incomplete.".to_owned(),
        ));
    }
    let reported_count = if std::mem::size_of::<usize>() == 8 {
        u64::from_ne_bytes(buffer[..8].try_into().unwrap())
    } else {
        u32::from_ne_bytes(buffer[..4].try_into().unwrap()) as u64
    };
    let available = ((buffer.len() - header_bytes) / entry_bytes) as u64;
    if reported_count > available {
        return Err(HandleProbeError::Rejected(
            "System handle table count exceeds its buffer.".to_owned(),
        ));
    }
    let entries_ptr =
        unsafe { buffer.as_ptr().add(header_bytes) } as *const SystemHandleTableEntryInfoEx;
    let mut matching_count = 0u64;
    for i in 0..reported_count {
        let entry = unsafe { entries_ptr.add(i as usize).read_unaligned() };
        if entry.unique_process_id == 4 && entry.object_type_index == file_type_index {
            matching_count += 1;
        }
    }
    if matching_count == 0 {
        return Err(HandleProbeError::Rejected(
            "The approved File object type has no PID 4 handles.".to_owned(),
        ));
    }

    let sample_count = matching_count.min(maximum_samples as u64) as usize;
    let mut samples = Vec::with_capacity(sample_count);
    let mut matching_index = 0u64;
    let mut next_target = 0u64;
    for i in 0..reported_count {
        if samples.len() >= sample_count {
            break;
        }
        let entry = unsafe { entries_ptr.add(i as usize).read_unaligned() };
        if entry.unique_process_id != 4 || entry.object_type_index != file_type_index {
            continue;
        }
        if matching_index == next_target {
            samples.push(entry.handle_value);
            next_target = (samples.len() as u64) * matching_count / (sample_count as u64);
        }
        matching_index += 1;
    }

    let filter_instances = read_live_filter_instances();
    let sys_proc = unsafe { OpenProcess(PROCESS_DUP_HANDLE, 0, 4) };
    if sys_proc.is_null() {
        let err = unsafe { GetLastError() } as i32;
        let elevated_with_debug = is_current_process_elevated() && debug.enabled;
        let (requires_kernel_driver, summary) = if err == ERROR_ACCESS_DENIED as i32 {
            if elevated_with_debug {
                (
                    true,
                    format!(
                        "Administrator Broker and SeDebugPrivilege were accepted, but Windows denied PROCESS_DUP_HANDLE for PID 4 with error 5. Enumerated {} live minifilter-to-volume instances instead.",
                        filter_instances.len()
                    ),
                )
            } else {
                (
                    false,
                    format!(
                        "Broker running with the current token lacks access to open PID 4 with PROCESS_DUP_HANDLE (Win32 5); this protected diagnostic is unavailable without separate administrator privileges. Enumerated {} live minifilter-to-volume instances instead.",
                        filter_instances.len()
                    ),
                )
            }
        } else {
            (
                false,
                format!(
                    "Broker could not open PID 4 with PROCESS_DUP_HANDLE (Win32 {err}). Enumerated {} live minifilter-to-volume instances.",
                    filter_instances.len()
                ),
            )
        };
        return Ok(HandleProbeOutput {
            total_file_handles: matching_count,
            requested_samples: samples.len() as i32,
            attempted_samples: 0,
            duplicated_samples: 0,
            resolved_path_samples: 0,
            debug_privilege_enabled: debug.enabled,
            requires_kernel_driver,
            native_error_code: err,
            summary,
            groups: Vec::new(),
            filter_instances,
        });
    }
    let sys_guard = OwnedHandle(sys_proc);
    let username = std::env::var("USERNAME").unwrap_or_default();
    let mut duplicated = 0i32;
    let mut observations = Vec::new();
    for handle_val in &samples {
        let mut target: HANDLE = std::ptr::null_mut();
        let ok = unsafe {
            DuplicateHandle(
                sys_guard.0,
                *handle_val as HANDLE,
                GetCurrentProcess(),
                &mut target,
                0,
                0,
                DUPLICATE_SAME_ACCESS,
            )
        };
        if ok == 0 || target.is_null() {
            continue;
        }
        let dup_guard = OwnedHandle(target);
        duplicated += 1;
        let kind = match unsafe { GetFileType(dup_guard.0) } {
            0x0001 => "Disk",
            0x0002 => "Character",
            0x0003 => "Pipe",
            0x8000 => "Remote",
            _ => "Unknown",
        };
        if kind != "Disk" && kind != "Remote" {
            continue;
        }
        if let Some(path) = try_read_final_nt_path(dup_guard.0) {
            observations.push(HandleObservation {
                file_kind: kind.to_owned(),
                path: sanitize_path_with_user(&path, &username),
            });
        }
    }
    let resolved = observations.len() as i32;
    let groups = aggregate_observations(&observations);
    let drift = if matching_count == expected_file_handles {
        String::new()
    } else {
        format!(
            " Handle count changed from {expected_file_handles} to {matching_count} before elevation."
        )
    };
    let summary = format!(
        "Elevated Broker uniformly sampled {} of {matching_count} PID 4 File handles; duplicated {duplicated}, resolved {resolved} opened paths into {} groups.{drift}",
        samples.len(),
        groups.len()
    );
    Ok(HandleProbeOutput {
        total_file_handles: matching_count,
        requested_samples: samples.len() as i32,
        attempted_samples: samples.len() as i32,
        duplicated_samples: duplicated,
        resolved_path_samples: resolved,
        debug_privilege_enabled: debug.enabled,
        requires_kernel_driver: false,
        native_error_code: 0,
        summary,
        groups,
        filter_instances,
    })
}

fn try_read_final_nt_path(handle: HANDLE) -> Option<String> {
    let mut capacity = 1024usize;
    while capacity <= 32 * 1024 {
        let mut buf = vec![0u16; capacity];
        let len = unsafe {
            GetFinalPathNameByHandleW(
                handle,
                buf.as_mut_ptr(),
                capacity as u32,
                FILE_NAME_OPENED | VOLUME_NAME_NT,
            )
        } as usize;
        if len == 0 {
            return None;
        }
        if len < capacity {
            return Some(String::from_utf16_lossy(&buf[..len]));
        }
        capacity = (len + 1).min(32 * 1024 + 1);
    }
    None
}

// ---------------------------------------------------------------------------
// SCM Service Restart (local-lag-cleaner)
// ---------------------------------------------------------------------------

pub fn restart_windows_service(def: ServiceCleanupDefinition) -> Vec<CleanupItemResult> {
    let mgr_raw = unsafe { OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT) };
    if mgr_raw.is_null() {
        return vec![CleanupItemResult {
            target: def.display_name.to_owned(),
            succeeded: false,
            message: format!("OpenSCManagerW failed (Win32 {}).", unsafe {
                GetLastError()
            }),
        }];
    }
    let manager = OwnedServiceHandle(mgr_raw);
    let svc_name = to_wide(def.service_name);
    let svc_raw = unsafe {
        OpenServiceW(
            manager.0,
            svc_name.as_ptr(),
            SERVICE_QUERY_STATUS | SERVICE_ENUMERATE_DEPENDENTS | SERVICE_START | SERVICE_STOP,
        )
    };
    if svc_raw.is_null() {
        return vec![CleanupItemResult {
            target: def.display_name.to_owned(),
            succeeded: false,
            message: format!("OpenServiceW failed (Win32 {}).", unsafe { GetLastError() }),
        }];
    }
    let service = OwnedServiceHandle(svc_raw);
    let initial = match query_service_status_proc(service.0) {
        Ok(s) => s,
        Err(msg) => {
            return vec![CleanupItemResult {
                target: def.display_name.to_owned(),
                succeeded: false,
                message: msg,
            }];
        }
    };
    if initial.dwCurrentState == SERVICE_STOPPED {
        return vec![CleanupItemResult {
            target: def.display_name.to_owned(),
            succeeded: false,
            message: "Service was already stopped; refusing to change its state.".to_owned(),
        }];
    }
    if initial.dwCurrentState != SERVICE_RUNNING {
        return vec![CleanupItemResult {
            target: def.display_name.to_owned(),
            succeeded: false,
            message: format!(
                "Service state is {}; only Running services can be restarted.",
                initial.dwCurrentState
            ),
        }];
    }

    let dependents = if def.service_name == "TermService" {
        match enumerate_active_dependents(service.0) {
            Ok(list) => list,
            Err(msg) => {
                return vec![CleanupItemResult {
                    target: def.display_name.to_owned(),
                    succeeded: false,
                    message: msg,
                }];
            }
        }
    } else {
        Vec::new()
    };

    let op_res = (|| -> Result<(), String> {
        for (dep_name, dep_display) in &dependents {
            stop_named_service(manager.0, dep_name, dep_display)?;
        }
        stop_service_handle(service.0, def.display_name)?;
        start_service_handle(service.0, def.display_name)?;
        for (dep_name, dep_display) in dependents.iter().rev() {
            start_named_service(manager.0, dep_name, dep_display)?;
        }
        Ok(())
    })();

    match op_res {
        Ok(()) => vec![CleanupItemResult {
            target: def.display_name.to_owned(),
            succeeded: true,
            message: if dependents.is_empty() {
                "Service restarted and confirmed Running.".to_owned()
            } else {
                format!(
                    "Service restarted and confirmed Running; restored {} dependent service(s).",
                    dependents.len()
                )
            },
        }],
        Err(err) => {
            let mut recovered = ensure_service_running(service.0);
            for (dep_name, _) in dependents.iter().rev() {
                let w = to_wide(dep_name);
                let h = unsafe {
                    OpenServiceW(
                        manager.0,
                        w.as_ptr(),
                        SERVICE_QUERY_STATUS | SERVICE_START | SERVICE_STOP,
                    )
                };
                if h.is_null() {
                    recovered = false;
                } else {
                    let guard = OwnedServiceHandle(h);
                    recovered &= ensure_service_running(guard.0);
                }
            }
            let suffix = if recovered {
                "Target and dependent services were recovered to Running."
            } else {
                "Recovery failed; inspect target and dependent services immediately."
            };
            vec![CleanupItemResult {
                target: def.display_name.to_owned(),
                succeeded: false,
                message: format!("Service restart failed: {err} {suffix}"),
            }]
        }
    }
}

fn query_service_status_proc(service: SC_HANDLE) -> Result<SERVICE_STATUS_PROCESS, String> {
    let mut status: SERVICE_STATUS_PROCESS = unsafe { std::mem::zeroed() };
    let mut needed = 0u32;
    let ok = unsafe {
        QueryServiceStatusEx(
            service,
            SC_STATUS_PROCESS_INFO,
            (&mut status as *mut SERVICE_STATUS_PROCESS).cast(),
            std::mem::size_of::<SERVICE_STATUS_PROCESS>() as u32,
            &mut needed,
        )
    };
    if ok == 0 {
        Err(format!("QueryServiceStatusEx failed (Win32 {}).", unsafe {
            GetLastError()
        }))
    } else {
        Ok(status)
    }
}

fn enumerate_active_dependents(service: SC_HANDLE) -> Result<Vec<(String, String)>, String> {
    let mut bytes_needed = 0u32;
    let mut returned = 0u32;
    let ok = unsafe {
        EnumDependentServicesW(
            service,
            SERVICE_ACTIVE,
            std::ptr::null_mut(),
            0,
            &mut bytes_needed,
            &mut returned,
        )
    };
    if ok != 0 {
        return Ok(Vec::new());
    }
    let err = unsafe { GetLastError() };
    if err != ERROR_MORE_DATA && err != ERROR_INSUFFICIENT_BUFFER {
        if err == 0 {
            return Ok(Vec::new());
        }
        return Err(format!("EnumDependentServicesW failed (Win32 {err})."));
    }
    if bytes_needed == 0 {
        return Ok(Vec::new());
    }
    let mut buf = vec![0u8; bytes_needed as usize];
    let ok = unsafe {
        EnumDependentServicesW(
            service,
            SERVICE_ACTIVE,
            buf.as_mut_ptr().cast(),
            bytes_needed,
            &mut bytes_needed,
            &mut returned,
        )
    };
    if ok == 0 {
        return Err(format!(
            "EnumDependentServicesW failed (Win32 {}).",
            unsafe { GetLastError() }
        ));
    }
    let items = buf.as_ptr() as *const ENUM_SERVICE_STATUSW;
    let mut out = Vec::new();
    for i in 0..returned as usize {
        let entry = unsafe { items.add(i).read_unaligned() };
        if entry.ServiceStatus.dwCurrentState == SERVICE_RUNNING {
            let name = unsafe { read_wide_ptr(entry.lpServiceName) };
            let display = unsafe { read_wide_ptr(entry.lpDisplayName) };
            if !name.is_empty() {
                out.push((
                    name.clone(),
                    if display.is_empty() { name } else { display },
                ));
            }
        }
    }
    Ok(out)
}

fn wait_for_service_state(
    service: SC_HANDLE,
    desired: u32,
    timeout: Duration,
) -> Result<(), String> {
    let deadline = Instant::now() + timeout;
    loop {
        let status = query_service_status_proc(service)?;
        if status.dwCurrentState == desired {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "Timed out waiting for service state {desired} (last={}).",
                status.dwCurrentState
            ));
        }
        let delay_ms = (status.dwWaitHint / 10).clamp(100, 1000);
        std::thread::sleep(Duration::from_millis(u64::from(delay_ms)));
    }
}

fn stop_service_handle(service: SC_HANDLE, display: &str) -> Result<(), String> {
    let status = query_service_status_proc(service)?;
    if status.dwCurrentState == SERVICE_STOPPED {
        return Ok(());
    }
    if status.dwCurrentState != SERVICE_RUNNING {
        return Err(format!("Service {display} is not Running."));
    }
    let mut ctrl: SERVICE_STATUS = unsafe { std::mem::zeroed() };
    if unsafe { ControlService(service, SERVICE_CONTROL_STOP, &mut ctrl) } == 0 {
        let err = unsafe { GetLastError() };
        if err != ERROR_SERVICE_NOT_ACTIVE {
            return Err(format!(
                "ControlService(STOP) failed for {display} (Win32 {err})."
            ));
        }
    }
    wait_for_service_state(service, SERVICE_STOPPED, Duration::from_secs(30))
}

fn start_service_handle(service: SC_HANDLE, display: &str) -> Result<(), String> {
    if unsafe { StartServiceW(service, 0, std::ptr::null()) } == 0 {
        let err = unsafe { GetLastError() };
        if err != ERROR_SERVICE_ALREADY_RUNNING {
            return Err(format!("StartServiceW failed for {display} (Win32 {err})."));
        }
    }
    wait_for_service_state(service, SERVICE_RUNNING, Duration::from_secs(30))
}

fn stop_named_service(manager: SC_HANDLE, name: &str, display: &str) -> Result<(), String> {
    let w = to_wide(name);
    let h = unsafe {
        OpenServiceW(
            manager,
            w.as_ptr(),
            SERVICE_QUERY_STATUS | SERVICE_START | SERVICE_STOP,
        )
    };
    if h.is_null() {
        return Err(format!(
            "OpenServiceW({display}) failed (Win32 {}).",
            unsafe { GetLastError() }
        ));
    }
    let guard = OwnedServiceHandle(h);
    stop_service_handle(guard.0, display)
}

fn start_named_service(manager: SC_HANDLE, name: &str, display: &str) -> Result<(), String> {
    let w = to_wide(name);
    let h = unsafe {
        OpenServiceW(
            manager,
            w.as_ptr(),
            SERVICE_QUERY_STATUS | SERVICE_START | SERVICE_STOP,
        )
    };
    if h.is_null() {
        return Err(format!(
            "OpenServiceW({display}) failed (Win32 {}).",
            unsafe { GetLastError() }
        ));
    }
    let guard = OwnedServiceHandle(h);
    start_service_handle(guard.0, display)
}

fn ensure_service_running(service: SC_HANDLE) -> bool {
    let Ok(mut status) = query_service_status_proc(service) else {
        return false;
    };
    if status.dwCurrentState == SERVICE_RUNNING {
        return true;
    }
    if status.dwCurrentState == SERVICE_STOP_PENDING {
        if wait_for_service_state(service, SERVICE_STOPPED, Duration::from_secs(30)).is_err() {
            return false;
        }
        status.dwCurrentState = SERVICE_STOPPED;
    }
    if status.dwCurrentState == SERVICE_STOPPED {
        if start_service_handle(service, "service").is_ok() {
            return true;
        }
        return false;
    }
    if status.dwCurrentState == SERVICE_START_PENDING {
        return wait_for_service_state(service, SERVICE_RUNNING, Duration::from_secs(30)).is_ok();
    }
    false
}

// ---------------------------------------------------------------------------
// Windows NSSM Backend (SCM + Registry + LSA SeServiceLogonRight + EventLog)
// ---------------------------------------------------------------------------

fn win32_err(op: &str) -> NssmExecError {
    let code = unsafe { GetLastError() } as i32;
    NssmExecError::win32(code, op)
}

fn reg_open(subkey: &str, sam: u32) -> Option<OwnedRegKey> {
    let wide = to_wide(subkey);
    let mut key: HKEY = std::ptr::null_mut();
    let status = unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, wide.as_ptr(), 0, sam, &mut key) };
    if status == 0 && !key.is_null() {
        Some(OwnedRegKey(key))
    } else {
        None
    }
}

fn reg_create(subkey: &str) -> Result<OwnedRegKey, NssmExecError> {
    let wide = to_wide(subkey);
    let mut key: HKEY = std::ptr::null_mut();
    let status = unsafe {
        RegCreateKeyExW(
            HKEY_LOCAL_MACHINE,
            wide.as_ptr(),
            0,
            std::ptr::null(),
            0,
            KEY_READ | KEY_WRITE,
            std::ptr::null(),
            &mut key,
            std::ptr::null_mut(),
        )
    };
    if status != 0 || key.is_null() {
        return Err(NssmExecError::win32(status as i32, "RegCreateKeyExW"));
    }
    Ok(OwnedRegKey(key))
}

fn reg_set_str(key: HKEY, name: &str, value: &str, kind: u32) -> Result<(), NssmExecError> {
    let wname = to_wide(name);
    let wval = to_wide(value);
    let byte_len = (wval.len() * 2) as u32;
    let status =
        unsafe { RegSetValueExW(key, wname.as_ptr(), 0, kind, wval.as_ptr().cast(), byte_len) };
    if status == 0 {
        Ok(())
    } else {
        Err(NssmExecError::win32(status as i32, "RegSetValueExW"))
    }
}

fn reg_set_multi(key: HKEY, name: &str, values: &[String]) -> Result<(), NssmExecError> {
    let wname = to_wide(name);
    let mut wide = Vec::<u16>::new();
    for item in values {
        wide.extend(item.encode_utf16());
        wide.push(0);
    }
    wide.push(0);
    if values.is_empty() {
        wide.push(0);
    }
    let status = unsafe {
        RegSetValueExW(
            key,
            wname.as_ptr(),
            0,
            REG_MULTI_SZ,
            wide.as_ptr().cast(),
            (wide.len() * 2) as u32,
        )
    };
    if status == 0 {
        Ok(())
    } else {
        Err(NssmExecError::win32(
            status as i32,
            "RegSetValueExW(MULTI_SZ)",
        ))
    }
}

fn reg_set_dword(key: HKEY, name: &str, value: u32) -> Result<(), NssmExecError> {
    let wname = to_wide(name);
    let bytes = value.to_le_bytes();
    let status = unsafe { RegSetValueExW(key, wname.as_ptr(), 0, REG_DWORD, bytes.as_ptr(), 4) };
    if status == 0 {
        Ok(())
    } else {
        Err(NssmExecError::win32(status as i32, "RegSetValueExW(DWORD)"))
    }
}

fn reg_set_binary(key: HKEY, name: &str, bytes: &[u8]) -> Result<(), NssmExecError> {
    let wname = to_wide(name);
    let status = unsafe {
        RegSetValueExW(
            key,
            wname.as_ptr(),
            0,
            REG_BINARY,
            bytes.as_ptr(),
            bytes.len() as u32,
        )
    };
    if status == 0 {
        Ok(())
    } else {
        Err(NssmExecError::win32(
            status as i32,
            "RegSetValueExW(BINARY)",
        ))
    }
}

fn reg_delete_value(key: HKEY, name: &str) {
    let wname = to_wide(name);
    unsafe {
        let _ = RegDeleteValueW(key, wname.as_ptr());
    }
}

fn reg_query_raw(key: HKEY, name: &str) -> Option<(u32, Vec<u8>)> {
    let wname = to_wide(name);
    let mut kind = 0u32;
    let mut len = 0u32;
    let rc = unsafe {
        RegQueryValueExW(
            key,
            wname.as_ptr(),
            std::ptr::null(),
            &mut kind,
            std::ptr::null_mut(),
            &mut len,
        )
    };
    if rc != 0 {
        return None;
    }
    let mut data = vec![0u8; len as usize];
    let rc = unsafe {
        RegQueryValueExW(
            key,
            wname.as_ptr(),
            std::ptr::null(),
            &mut kind,
            data.as_mut_ptr(),
            &mut len,
        )
    };
    if rc != 0 {
        return None;
    }
    data.truncate(len as usize);
    Some((kind, data))
}

fn decode_utf16_string(bytes: &[u8]) -> String {
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    let end = units.iter().position(|&u| u == 0).unwrap_or(units.len());
    String::from_utf16_lossy(&units[..end])
}

fn decode_utf16_multi(bytes: &[u8]) -> Vec<String> {
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    let mut out = Vec::new();
    let mut start = 0usize;
    for i in 0..units.len() {
        if units[i] == 0 {
            if i == start {
                break;
            }
            out.push(String::from_utf16_lossy(&units[start..i]));
            start = i + 1;
        }
    }
    out
}

fn reg_read_string(key: HKEY, name: &str, fallback: &str) -> String {
    match reg_query_raw(key, name) {
        Some((REG_SZ | REG_EXPAND_SZ, data)) => decode_utf16_string(&data),
        _ => fallback.to_owned(),
    }
}

fn reg_read_dword(key: HKEY, name: &str, fallback: u32) -> u32 {
    match reg_query_raw(key, name) {
        Some((REG_DWORD, data)) if data.len() >= 4 => {
            u32::from_le_bytes([data[0], data[1], data[2], data[3]])
        }
        _ => fallback,
    }
}

fn reg_read_multi(key: HKEY, name: &str) -> Vec<String> {
    match reg_query_raw(key, name) {
        Some((REG_MULTI_SZ, data)) => decode_utf16_multi(&data),
        _ => Vec::new(),
    }
}

fn reg_enum_value_names(key: HKEY) -> Vec<String> {
    let mut names = Vec::new();
    let mut index = 0u32;
    loop {
        let mut buf = vec![0u16; 16_384];
        let mut len = buf.len() as u32;
        let rc = unsafe {
            RegEnumValueW(
                key,
                index,
                buf.as_mut_ptr(),
                &mut len,
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if rc != 0 {
            break;
        }
        names.push(String::from_utf16_lossy(&buf[..len as usize]));
        index += 1;
    }
    names
}

fn reg_enum_subkeys(key: HKEY) -> Vec<String> {
    let mut names = Vec::new();
    let mut index = 0u32;
    loop {
        let mut buf = vec![0u16; 1024];
        let mut len = buf.len() as u32;
        let rc = unsafe {
            RegEnumKeyExW(
                key,
                index,
                buf.as_mut_ptr(),
                &mut len,
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if rc != 0 {
            break;
        }
        names.push(String::from_utf16_lossy(&buf[..len as usize]));
        index += 1;
    }
    names
}

fn nssm_state_from_win32(state: u32) -> NssmServiceState {
    match state {
        SERVICE_STOPPED => NssmServiceState::Stopped,
        SERVICE_START_PENDING => NssmServiceState::StartPending,
        SERVICE_STOP_PENDING => NssmServiceState::StopPending,
        SERVICE_RUNNING => NssmServiceState::Running,
        SERVICE_CONTINUE_PENDING => NssmServiceState::ContinuePending,
        SERVICE_PAUSE_PENDING => NssmServiceState::PausePending,
        SERVICE_PAUSED => NssmServiceState::Paused,
        _ => NssmServiceState::Unknown,
    }
}

fn startup_to_win32(startup: NssmStartupType) -> u32 {
    match startup {
        NssmStartupType::Automatic | NssmStartupType::DelayedAutomatic => SERVICE_AUTO_START,
        NssmStartupType::Disabled => SERVICE_DISABLED,
        NssmStartupType::Manual => SERVICE_DEMAND_START,
    }
}

fn grant_logon_as_service_if_needed(
    service_name: &str,
    account: &str,
) -> Result<(), NssmExecError> {
    if well_known_account_name(account).is_some() || is_virtual_account(service_name, account) {
        return Ok(());
    }
    let attrs: LSA_OBJECT_ATTRIBUTES = unsafe { std::mem::zeroed() };
    let mut policy: LSA_HANDLE = 0;
    let status = unsafe { LsaOpenPolicy(std::ptr::null(), &attrs, POLICY_ALL_ACCESS, &mut policy) };
    if status != 0 || policy == 0 {
        return Err(NssmExecError::win32(
            unsafe { LsaNtStatusToWinError(status) } as i32,
            "LsaOpenPolicy",
        ));
    }
    struct PolicyGuard(LSA_HANDLE);
    impl Drop for PolicyGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = LsaClose(self.0);
            }
        }
    }
    let _policy_guard = PolicyGuard(policy);

    let mut name_wide = to_wide(account);
    let name_len_bytes = ((name_wide.len() - 1) * 2) as u16;
    let lsa_name = LSA_UNICODE_STRING {
        Length: name_len_bytes,
        MaximumLength: (name_wide.len() * 2) as u16,
        Buffer: name_wide.as_mut_ptr(),
    };
    let mut domains: *mut LSA_REFERENCED_DOMAIN_LIST = std::ptr::null_mut();
    let mut sids: *mut LSA_TRANSLATED_SID2 = std::ptr::null_mut();
    let status = unsafe { LsaLookupNames2(policy, 0, 1, &lsa_name, &mut domains, &mut sids) };
    if !domains.is_null() {
        unsafe {
            let _ = LsaFreeMemory(domains.cast());
        }
    }
    if status != 0 || sids.is_null() {
        return Err(NssmExecError::win32(
            unsafe { LsaNtStatusToWinError(status) } as i32,
            "LsaLookupNames2",
        ));
    }
    let sid_ptr = unsafe { (*sids).Sid };
    let result = (|| -> Result<(), NssmExecError> {
        if sid_ptr.is_null() || unsafe { IsValidSid(sid_ptr) } == 0 {
            return Err(NssmExecError::invalid_op(
                "Account SID lookup returned invalid SID.",
            ));
        }
        let mut rights: *mut LSA_UNICODE_STRING = std::ptr::null_mut();
        let mut count = 0u32;
        let enum_status =
            unsafe { LsaEnumerateAccountRights(policy, sid_ptr, &mut rights, &mut count) };
        if enum_status == 0 && !rights.is_null() {
            let mut has_right = false;
            for i in 0..count as usize {
                let r = unsafe { rights.add(i).read_unaligned() };
                if !r.Buffer.is_null() && r.Length > 0 {
                    let units =
                        unsafe { std::slice::from_raw_parts(r.Buffer, (r.Length / 2) as usize) };
                    if String::from_utf16_lossy(units).eq_ignore_ascii_case("SeServiceLogonRight") {
                        has_right = true;
                        break;
                    }
                }
            }
            unsafe {
                let _ = LsaFreeMemory(rights.cast());
            }
            if has_right {
                return Ok(());
            }
        } else if enum_status != 0 {
            let win_err = unsafe { LsaNtStatusToWinError(enum_status) };
            if win_err != ERROR_FILE_NOT_FOUND {
                return Err(NssmExecError::win32(
                    win_err as i32,
                    "LsaEnumerateAccountRights",
                ));
            }
        }
        let mut right_wide = to_wide("SeServiceLogonRight");
        let right = LSA_UNICODE_STRING {
            Length: ((right_wide.len() - 1) * 2) as u16,
            MaximumLength: (right_wide.len() * 2) as u16,
            Buffer: right_wide.as_mut_ptr(),
        };
        let add_status = unsafe { LsaAddAccountRights(policy, sid_ptr, &right, 1) };
        if add_status != 0 {
            return Err(NssmExecError::win32(
                unsafe { LsaNtStatusToWinError(add_status) } as i32,
                "LsaAddAccountRights",
            ));
        }
        Ok(())
    })();
    unsafe {
        let _ = LsaFreeMemory(sids.cast());
    }
    result
}

fn build_dependencies_multi(config: &NssmServiceConfiguration) -> Option<Vec<u16>> {
    let mut all: Vec<String> = config.depend_on_service.clone();
    for group in &config.depend_on_group {
        all.push(format!("+{}", group.trim_start_matches('+')));
    }
    if all.is_empty() {
        return None;
    }
    let mut wide = Vec::new();
    for item in all {
        wide.extend(item.encode_utf16());
        wide.push(0);
    }
    wide.push(0);
    Some(wide)
}

fn configure_description(service: SC_HANDLE, description: &str) {
    let mut wide = to_wide(description);
    let desc = SERVICE_DESCRIPTIONW {
        lpDescription: wide.as_mut_ptr(),
    };
    unsafe {
        let _ = ChangeServiceConfig2W(
            service,
            SERVICE_CONFIG_DESCRIPTION,
            (&desc as *const SERVICE_DESCRIPTIONW).cast(),
        );
    }
}

fn configure_delayed_start(service: SC_HANDLE, delayed: bool) {
    let info = SERVICE_DELAYED_AUTO_START_INFO {
        fDelayedAutostart: i32::from(delayed),
    };
    unsafe {
        let _ = ChangeServiceConfig2W(
            service,
            SERVICE_CONFIG_DELAYED_AUTO_START_INFO,
            (&info as *const SERVICE_DELAYED_AUTO_START_INFO).cast(),
        );
    }
}

fn configure_recovery_flag(service: SC_HANDLE) {
    let info = SERVICE_FAILURE_ACTIONS_FLAG {
        fFailureActionsOnNonCrashFailures: 1,
    };
    unsafe {
        let _ = ChangeServiceConfig2W(
            service,
            SERVICE_CONFIG_FAILURE_ACTIONS_FLAG,
            (&info as *const SERVICE_FAILURE_ACTIONS_FLAG).cast(),
        );
    }
}

fn write_nssm_parameters(config: &NssmServiceConfiguration) -> Result<(), NssmExecError> {
    validate_service_name(&config.name)?;
    if config.application.trim().is_empty() {
        return Err(NssmExecError::argument("Application is required."));
    }
    let canonical_affinity = canonicalize_affinity_spec(&config.affinity)
        .map_err(|_| NssmExecError::argument(format!("Invalid affinity '{}'.", config.affinity)))?;
    let priority = priority_constant(&config.priority).ok_or_else(|| {
        NssmExecError::argument(format!("Invalid priority '{}'.", config.priority))
    })?;

    let svc_path = format!(r"{SERVICES_ROOT}\{}", config.name);
    let svc_key = reg_create(&svc_path)?;
    if config.service_environment.is_empty() {
        reg_delete_value(svc_key.0, "Environment");
    } else {
        reg_set_multi(svc_key.0, "Environment", &config.service_environment)?;
    }

    let params_path = format!(r"{svc_path}\Parameters");
    let key = reg_create(&params_path)?;
    reg_set_str(key.0, "Application", &config.application, REG_EXPAND_SZ)?;
    reg_set_str(
        key.0,
        "AppParameters",
        &config.app_parameters,
        REG_EXPAND_SZ,
    )?;
    reg_set_str(key.0, "AppDirectory", &config.app_directory, REG_EXPAND_SZ)?;
    set_or_del_dword(key.0, "AppPriority", priority, 0x20)?;
    match canonical_affinity {
        Some(ref canon) => reg_set_str(key.0, "AppAffinity", canon, REG_SZ)?,
        None => reg_delete_value(key.0, "AppAffinity"),
    }
    set_or_del_dword(key.0, "AppStopMethodSkip", config.stop_method_skip, 0)?;
    set_or_del_dword(
        key.0,
        "AppRestartDelay",
        config.restart_delay_milliseconds,
        0,
    )?;
    set_or_del_dword(
        key.0,
        "AppThrottle",
        config.throttle_delay_milliseconds,
        1500,
    )?;
    set_or_del_dword(
        key.0,
        "AppStopMethodConsole",
        config.stop_method_console_milliseconds,
        1500,
    )?;
    set_or_del_dword(
        key.0,
        "AppStopMethodWindow",
        config.stop_method_window_milliseconds,
        1500,
    )?;
    set_or_del_dword(
        key.0,
        "AppStopMethodThreads",
        config.stop_method_threads_milliseconds,
        1500,
    )?;
    set_or_del_dword(
        key.0,
        "AppKillProcessTree",
        u32::from(config.kill_process_tree),
        1,
    )?;

    write_io_group(
        key.0,
        "AppStdin",
        &config.app_stdin,
        config.app_stdin_share_mode,
        2,
        config.app_stdin_creation_disposition,
        3,
        config.app_stdin_flags_and_attributes,
        128,
        None,
    )?;
    write_io_group(
        key.0,
        "AppStdout",
        &config.app_stdout,
        config.app_stdout_share_mode,
        3,
        config.app_stdout_creation_disposition,
        4,
        config.app_stdout_flags_and_attributes,
        128,
        Some(config.app_stdout_copy_and_truncate),
    )?;
    write_io_group(
        key.0,
        "AppStderr",
        &config.app_stderr,
        config.app_stderr_share_mode,
        3,
        config.app_stderr_creation_disposition,
        4,
        config.app_stderr_flags_and_attributes,
        128,
        Some(config.app_stderr_copy_and_truncate),
    )?;

    set_or_del_dword(key.0, "AppTimestampLog", u32::from(config.timestamp_log), 0)?;
    set_or_del_dword(
        key.0,
        "AppRedirectHook",
        u32::from(config.redirect_hook_output),
        0,
    )?;
    set_or_del_dword(key.0, "AppRotateFiles", u32::from(config.rotate_files), 0)?;
    set_or_del_dword(key.0, "AppRotateOnline", u32::from(config.rotate_online), 0)?;
    set_or_del_dword(key.0, "AppRotateSeconds", config.rotate_seconds, 0)?;
    set_or_del_dword(key.0, "AppRotateBytes", config.rotate_bytes as u32, 0)?;
    set_or_del_dword(
        key.0,
        "AppRotateBytesHigh",
        (config.rotate_bytes >> 32) as u32,
        0,
    )?;
    set_or_del_dword(key.0, "AppRotateDelay", config.rotate_delay_milliseconds, 0)?;
    set_or_del_dword(key.0, "AppNoConsole", u32::from(config.no_console), 0)?;
    set_or_del_multi(key.0, "AppEnvironment", &config.environment)?;
    set_or_del_multi(key.0, "AppEnvironmentExtra", &config.environment_extra)?;

    let exit_key = reg_create(&format!(r"{params_path}\AppExit"))?;
    for existing in reg_enum_value_names(exit_key.0) {
        reg_delete_value(exit_key.0, &existing);
    }
    reg_set_str(
        exit_key.0,
        "",
        exit_action_str(config.default_exit_action),
        REG_SZ,
    )?;
    for rule in &config.exit_rules {
        if let Some(code) = rule.exit_code {
            reg_set_str(
                exit_key.0,
                &code.to_string(),
                exit_action_str(rule.action),
                REG_SZ,
            )?;
        }
    }

    let hooks_sub = to_wide("AppEvents");
    unsafe {
        let _ = RegDeleteTreeW(key.0, hooks_sub.as_ptr());
    }
    for hook in &config.hooks {
        if !is_valid_hook_name(&hook.event, &hook.action) {
            return Err(NssmExecError::argument(format!(
                "Invalid NSSM hook '{}/{}'.",
                hook.event, hook.action
            )));
        }
        let hkey = reg_create(&format!(r"{params_path}\AppEvents\{}", hook.event))?;
        reg_set_str(hkey.0, &hook.action, &hook.command, REG_EXPAND_SZ)?;
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn write_io_group(
    key: HKEY,
    prefix: &str,
    path: &str,
    share: u32,
    def_share: u32,
    disp: u32,
    def_disp: u32,
    flags: u32,
    def_flags: u32,
    copy_trunc: Option<bool>,
) -> Result<(), NssmExecError> {
    if path.is_empty() {
        reg_delete_value(key, prefix);
    } else {
        reg_set_str(key, prefix, path, REG_EXPAND_SZ)?;
    }
    set_or_del_dword(key, &format!("{prefix}ShareMode"), share, def_share)?;
    set_or_del_dword(key, &format!("{prefix}CreationDisposition"), disp, def_disp)?;
    set_or_del_dword(
        key,
        &format!("{prefix}FlagsAndAttributes"),
        flags,
        def_flags,
    )?;
    if let Some(ct) = copy_trunc {
        set_or_del_dword(key, &format!("{prefix}CopyAndTruncate"), u32::from(ct), 0)?;
    }
    Ok(())
}

fn set_or_del_dword(key: HKEY, name: &str, value: u32, default: u32) -> Result<(), NssmExecError> {
    if value == default {
        reg_delete_value(key, name);
        Ok(())
    } else {
        reg_set_dword(key, name, value)
    }
}

fn set_or_del_multi(key: HKEY, name: &str, values: &[String]) -> Result<(), NssmExecError> {
    if values.is_empty() {
        reg_delete_value(key, name);
        Ok(())
    } else {
        reg_set_multi(key, name, values)
    }
}

fn exit_action_str(action: NssmExitAction) -> &'static str {
    match action {
        NssmExitAction::Restart => "Restart",
        NssmExitAction::Ignore => "Ignore",
        NssmExitAction::Exit => "Exit",
        NssmExitAction::Suicide => "Suicide",
    }
}

pub fn nssm_service_exists(service_name: &str) -> bool {
    reg_open(&format!(r"{SERVICES_ROOT}\{service_name}"), KEY_READ).is_some()
}

pub fn nssm_read_image_path(service_name: &str) -> Result<String, NssmExecError> {
    let key = reg_open(&format!(r"{SERVICES_ROOT}\{service_name}"), KEY_READ).ok_or_else(|| {
        NssmExecError::invalid_op(format!("Service '{service_name}' does not exist."))
    })?;
    Ok(reg_read_string(key.0, "ImagePath", ""))
}

pub fn nssm_create_event_source(executable_path: &Path) -> Result<(), NssmExecError> {
    let key = reg_create(EVENTLOG_NSSM_KEY)?;
    reg_set_str(
        key.0,
        "EventMessageFile",
        &executable_path.to_string_lossy(),
        REG_SZ,
    )?;
    reg_set_dword(key.0, "TypesSupported", 7)?;
    Ok(())
}

fn open_scm(access: u32) -> Result<OwnedServiceHandle, NssmExecError> {
    let h = unsafe { OpenSCManagerW(std::ptr::null(), std::ptr::null(), access) };
    if h.is_null() {
        Err(win32_err("OpenSCManager"))
    } else {
        Ok(OwnedServiceHandle(h))
    }
}

fn open_svc(mgr: SC_HANDLE, name: &str, access: u32) -> Result<OwnedServiceHandle, NssmExecError> {
    let w = to_wide(name);
    let h = unsafe { OpenServiceW(mgr, w.as_ptr(), access) };
    if h.is_null() {
        Err(win32_err("OpenService"))
    } else {
        Ok(OwnedServiceHandle(h))
    }
}

pub fn nssm_query_service(service_name: &str) -> Result<NssmServiceSnapshot, NssmExecError> {
    let mgr = open_scm(SC_MANAGER_CONNECT | SC_MANAGER_ENUMERATE_SERVICE)?;
    let svc = open_svc(
        mgr.0,
        service_name,
        SERVICE_QUERY_STATUS | SERVICE_QUERY_CONFIG,
    )?;
    let status = query_service_status_proc(svc.0).map_err(NssmExecError::invalid_op)?;
    let image_path = nssm_read_image_path(service_name).unwrap_or_default();
    let params_key = reg_open(
        &format!(r"{SERVICES_ROOT}\{service_name}\Parameters"),
        KEY_READ,
    );
    let (compatible, application) = match params_key {
        Some(pk) => {
            let app = reg_read_string(pk.0, "Application", "");
            (!app.is_empty(), app)
        }
        None => (false, String::new()),
    };
    let svc_key = reg_open(&format!(r"{SERVICES_ROOT}\{service_name}"), KEY_READ);
    let (display_name, description, startup_type) = match svc_key {
        Some(sk) => {
            let dn = reg_read_string(sk.0, "DisplayName", service_name);
            let desc = reg_read_string(sk.0, "Description", "");
            let st = match reg_read_dword(sk.0, "Start", 3) {
                2 if reg_read_dword(sk.0, "DelayedAutoStart", 0) != 0 => {
                    NssmStartupType::DelayedAutomatic
                }
                2 => NssmStartupType::Automatic,
                4 => NssmStartupType::Disabled,
                _ => NssmStartupType::Manual,
            };
            (
                if dn.is_empty() {
                    service_name.to_owned()
                } else {
                    dn
                },
                desc,
                st,
            )
        }
        None => (
            service_name.to_owned(),
            String::new(),
            NssmStartupType::Manual,
        ),
    };
    let managed = image_path.to_ascii_lowercase().contains("nssm-manager");
    Ok(NssmServiceSnapshot {
        name: service_name.to_owned(),
        display_name,
        description,
        application,
        image_path,
        state: nssm_state_from_win32(status.dwCurrentState),
        startup_type,
        process_id: status.dwProcessId,
        is_nssm_compatible: compatible,
        is_managed_by_csharp: managed,
    })
}

pub fn nssm_install_service(
    config: &NssmServiceConfiguration,
    password: Option<&ZeroizingSecret>,
    executable_path: &Path,
) -> Result<(), NssmExecError> {
    validate_service_name(&config.name)?;
    if !executable_path.is_absolute() {
        return Err(NssmExecError::argument("Executable path must be absolute."));
    }
    if config.interactive && !config.service_account.eq_ignore_ascii_case("LocalSystem") {
        return Err(NssmExecError::argument(
            "Interactive services must run as LocalSystem.",
        ));
    }
    grant_logon_as_service_if_needed(&config.name, &config.service_account)?;
    let mgr = open_scm(SC_MANAGER_CREATE_SERVICE)?;
    let name_w = to_wide(&config.name);
    let disp_w = to_wide(if config.display_name.trim().is_empty() {
        &config.name
    } else {
        &config.display_name
    });
    let bin_w = to_wide(&quote_windows_argument(&executable_path.to_string_lossy()));
    let deps = build_dependencies_multi(config);
    let account = normalize_service_account(&config.service_account, false).map(|a| to_wide(&a));
    let pwd_wide = password.map(ZeroizingSecret::to_wide_nul);
    let svc_type = SERVICE_WIN32_OWN_PROCESS
        | if config.interactive {
            SERVICE_INTERACTIVE_PROCESS
        } else {
            0
        };
    let svc_raw = unsafe {
        CreateServiceW(
            mgr.0,
            name_w.as_ptr(),
            disp_w.as_ptr(),
            SERVICE_ALL_ACCESS,
            svc_type,
            startup_to_win32(config.startup_type),
            SERVICE_ERROR_NORMAL,
            bin_w.as_ptr(),
            std::ptr::null(),
            std::ptr::null_mut(),
            deps.as_ref().map_or(std::ptr::null(), |d| d.as_ptr()),
            account.as_ref().map_or(std::ptr::null(), |a| a.as_ptr()),
            pwd_wide.as_ref().map_or(std::ptr::null(), |p| p.as_ptr()),
        )
    };
    if svc_raw.is_null() {
        return Err(win32_err("CreateService"));
    }
    let svc = OwnedServiceHandle(svc_raw);
    configure_description(svc.0, &config.description);
    configure_delayed_start(
        svc.0,
        config.startup_type == NssmStartupType::DelayedAutomatic,
    );
    if let Err(err) = write_nssm_parameters(config) {
        unsafe {
            let _ = DeleteService(svc.0);
        }
        return Err(err);
    }
    configure_recovery_flag(svc.0);
    Ok(())
}

pub fn nssm_change_service(
    config: &NssmServiceConfiguration,
    password: Option<&ZeroizingSecret>,
) -> Result<(), NssmExecError> {
    validate_service_name(&config.name)?;
    if config.interactive && !config.service_account.eq_ignore_ascii_case("LocalSystem") {
        return Err(NssmExecError::argument(
            "Interactive services must run as LocalSystem.",
        ));
    }
    let current_acct = reg_open(&format!(r"{SERVICES_ROOT}\{}", config.name), KEY_READ)
        .map(|k| reg_read_string(k.0, "ObjectName", "LocalSystem"))
        .unwrap_or_else(|| "LocalSystem".to_owned());
    let acct_changed = !current_acct.eq_ignore_ascii_case(&config.service_account);
    if acct_changed {
        grant_logon_as_service_if_needed(&config.name, &config.service_account)?;
    }
    let mgr = open_scm(SC_MANAGER_CONNECT)?;
    let svc = open_svc(
        mgr.0,
        &config.name,
        SERVICE_CHANGE_CONFIG | SERVICE_QUERY_CONFIG,
    )?;
    let deps = build_dependencies_multi(config);
    let disp_w = to_wide(if config.display_name.trim().is_empty() {
        &config.name
    } else {
        &config.display_name
    });
    let account = if acct_changed || password.is_some() {
        normalize_service_account(&config.service_account, true).map(|a| to_wide(&a))
    } else {
        None
    };
    let pwd_wide = password.map(ZeroizingSecret::to_wide_nul);
    let svc_type = SERVICE_WIN32_OWN_PROCESS
        | if config.interactive {
            SERVICE_INTERACTIVE_PROCESS
        } else {
            0
        };
    write_nssm_parameters(config)?;
    let ok = unsafe {
        ChangeServiceConfigW(
            svc.0,
            svc_type,
            startup_to_win32(config.startup_type),
            SERVICE_ERROR_NORMAL,
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null_mut(),
            deps.as_ref().map_or(std::ptr::null(), |d| d.as_ptr()),
            account.as_ref().map_or(std::ptr::null(), |a| a.as_ptr()),
            pwd_wide.as_ref().map_or(std::ptr::null(), |p| p.as_ptr()),
            disp_w.as_ptr(),
        )
    };
    if ok == 0 {
        return Err(win32_err("ChangeServiceConfig"));
    }
    configure_description(svc.0, &config.description);
    configure_delayed_start(
        svc.0,
        config.startup_type == NssmStartupType::DelayedAutomatic,
    );
    configure_recovery_flag(svc.0);
    Ok(())
}

pub fn nssm_delete_service(service_name: &str) -> Result<(), NssmExecError> {
    validate_service_name(service_name)?;
    let mgr = open_scm(SC_MANAGER_CONNECT | SC_MANAGER_ENUMERATE_SERVICE)?;
    let svc = open_svc(mgr.0, service_name, 0x0001_0000)?; // DELETE
    if unsafe { DeleteService(svc.0) } == 0 {
        Err(win32_err("DeleteService"))
    } else {
        Ok(())
    }
}

pub fn nssm_control_service(
    service_name: &str,
    action: &str,
    start_args: Option<&[String]>,
) -> Result<NssmServiceSnapshot, NssmExecError> {
    validate_service_name(service_name)?;
    if action == "restart" {
        let _ = nssm_control_service(service_name, "stop", None)?;
        return nssm_control_service(service_name, "start", start_args);
    }
    let (control, desired, access) = match action {
        "start" => (0u32, SERVICE_RUNNING, SERVICE_QUERY_STATUS | SERVICE_START),
        "stop" => (
            SERVICE_CONTROL_STOP,
            SERVICE_STOPPED,
            SERVICE_QUERY_STATUS | SERVICE_STOP,
        ),
        "pause" => (
            SERVICE_CONTROL_PAUSE,
            SERVICE_PAUSED,
            SERVICE_QUERY_STATUS | SERVICE_PAUSE_CONTINUE,
        ),
        "continue" => (
            SERVICE_CONTROL_CONTINUE,
            SERVICE_RUNNING,
            SERVICE_QUERY_STATUS | SERVICE_PAUSE_CONTINUE,
        ),
        "rotate" => (
            SERVICE_CONTROL_ROTATE,
            0u32,
            SERVICE_QUERY_STATUS | SERVICE_USER_DEFINED_CONTROL,
        ),
        _ => return Err(NssmExecError::invalid_data("Control action is invalid.")),
    };
    let mgr = open_scm(SC_MANAGER_CONNECT | SC_MANAGER_ENUMERATE_SERVICE)?;
    let svc = open_svc(mgr.0, service_name, access)?;
    if control == 0 {
        let mut wide_args = Vec::new();
        wide_args.push(to_wide(service_name));
        if let Some(extra) = start_args {
            for a in extra {
                wide_args.push(to_wide(a));
            }
        }
        let ptrs: Vec<*const u16> = wide_args.iter().map(|w| w.as_ptr()).collect();
        let ok = unsafe { StartServiceW(svc.0, ptrs.len() as u32, ptrs.as_ptr()) };
        if ok == 0 && unsafe { GetLastError() } != 997 {
            return Err(win32_err("StartService"));
        }
    } else {
        let mut ctrl: SERVICE_STATUS = unsafe { std::mem::zeroed() };
        if unsafe { ControlService(svc.0, control, &mut ctrl) } == 0 {
            let err = unsafe { GetLastError() };
            if control == SERVICE_CONTROL_STOP && err == ERROR_SERVICE_NOT_ACTIVE {
                return nssm_query_service(service_name);
            }
            if err != 997 {
                return Err(NssmExecError::win32(err as i32, "ControlService"));
            }
        }
    }
    if desired != 0 {
        wait_for_service_state(svc.0, desired, Duration::from_secs(20)).map_err(|_| {
            let state = query_service_status_proc(svc.0)
                .map(|s| s.dwCurrentState)
                .unwrap_or(0);
            NssmExecError::invalid_op(format!("BadControlResponse:{state}:{control}"))
        })?;
    }
    nssm_query_service(service_name)
}

pub fn nssm_change_image_path(service_name: &str, image_path: &str) -> Result<(), NssmExecError> {
    validate_service_name(service_name)?;
    if image_path.trim().is_empty() || image_path.contains('\0') {
        return Err(NssmExecError::argument("Service ImagePath is invalid."));
    }
    let mgr = open_scm(SC_MANAGER_CONNECT | SC_MANAGER_ENUMERATE_SERVICE)?;
    let svc = open_svc(mgr.0, service_name, SERVICE_CHANGE_CONFIG)?;
    let bin_w = to_wide(image_path);
    let ok = unsafe {
        ChangeServiceConfigW(
            svc.0,
            SERVICE_NO_CHANGE,
            SERVICE_NO_CHANGE,
            SERVICE_NO_CHANGE,
            bin_w.as_ptr(),
            std::ptr::null(),
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
        )
    };
    if ok == 0 {
        Err(win32_err("ChangeServiceConfig(ImagePath)"))
    } else {
        Ok(())
    }
}

pub fn nssm_set_parameter(
    service_name: &str,
    parameter: &str,
    subparameter: Option<&str>,
    value: Option<&str>,
) -> Result<i32, NssmExecError> {
    let desc = find_nssm_setting(parameter).ok_or_else(|| {
        NssmExecError::invalid_data(format!("Unknown NSSM parameter '{parameter}'."))
    })?;
    if desc.native {
        return set_native_parameter(service_name, desc.name, value);
    }
    let params_path = format!(r"{SERVICES_ROOT}\{service_name}\Parameters");
    match desc.kind {
        crate::nssm::NssmParamKind::ExitAction => {
            let exit_key = reg_create(&format!(r"{params_path}\AppExit"))?;
            let sub_opt =
                validate_exit_subparameter(subparameter).map_err(NssmExecError::argument)?;
            let sub = sub_opt.as_deref().unwrap_or("");
            match value {
                None => {
                    if sub.is_empty() {
                        reg_set_str(exit_key.0, "", "Restart", REG_SZ)?;
                    } else {
                        reg_delete_value(exit_key.0, sub);
                    }
                    Ok(0)
                }
                Some(v) => {
                    let canon = canonical_exit_action(v).ok_or_else(|| {
                        NssmExecError::argument(format!("Invalid exit action '{v}'."))
                    })?;
                    reg_set_str(exit_key.0, sub, canon, REG_SZ)?;
                    if sub.is_empty() && canon == "Restart" {
                        Ok(0)
                    } else {
                        Ok(1)
                    }
                }
            }
        }
        crate::nssm::NssmParamKind::Hook => {
            let raw_sub = subparameter.ok_or_else(|| {
                NssmExecError::argument("Hook requires Event/Action subparameter.")
            })?;
            let (ev, act) = split_hook_name(raw_sub).ok_or_else(|| {
                NssmExecError::argument(format!("Invalid NSSM hook '{raw_sub}'."))
            })?;
            let sub_path = format!(r"{params_path}\AppEvents\{ev}");
            match value {
                None | Some("") => {
                    // Do not create an empty AppEvents\<Event> key when resetting a missing hook.
                    if let Some(existing) = reg_open(&sub_path, KEY_READ) {
                        if reg_query_raw(existing.0, &act).is_some() {
                            let hkey = reg_create(&sub_path)?;
                            reg_delete_value(hkey.0, &act);
                        }
                    }
                    Ok(0)
                }
                Some(cmd) => {
                    let hkey = reg_create(&sub_path)?;
                    reg_set_str(hkey.0, &act, cmd, REG_EXPAND_SZ)?;
                    Ok(1)
                }
            }
        }
        crate::nssm::NssmParamKind::Dword => {
            let key = reg_create(&params_path)?;
            match value {
                None => {
                    reg_delete_value(key.0, desc.name);
                    Ok(0)
                }
                Some(v) => {
                    let num = parse_nssm_number(v).ok_or_else(|| {
                        NssmExecError::argument(format!(
                            "{} requires an unsigned integer.",
                            desc.name
                        ))
                    })?;
                    if default_dword_for(desc.name) == Some(num) {
                        reg_delete_value(key.0, desc.name);
                        Ok(0)
                    } else {
                        reg_set_dword(key.0, desc.name, num)?;
                        Ok(1)
                    }
                }
            }
        }
        crate::nssm::NssmParamKind::MultiString => {
            let key = reg_create(&params_path)?;
            let existing = reg_read_multi(key.0, desc.name);
            match apply_env_protocol(&existing, value).map_err(NssmExecError::argument)? {
                None => {
                    reg_delete_value(key.0, desc.name);
                    Ok(0)
                }
                Some(items) => {
                    reg_set_multi(key.0, desc.name, &items)?;
                    Ok(1)
                }
            }
        }
        crate::nssm::NssmParamKind::Priority => {
            let key = reg_create(&params_path)?;
            match value {
                None => {
                    reg_delete_value(key.0, desc.name);
                    Ok(0)
                }
                Some(v) => {
                    let c = priority_constant(v.trim()).ok_or_else(|| {
                        NssmExecError::argument(format!("Invalid priority '{v}'."))
                    })?;
                    if c == 0x20 {
                        reg_delete_value(key.0, desc.name);
                        Ok(0)
                    } else {
                        reg_set_dword(key.0, desc.name, c)?;
                        Ok(1)
                    }
                }
            }
        }
        crate::nssm::NssmParamKind::Affinity => {
            let key = reg_create(&params_path)?;
            match value {
                None => {
                    reg_delete_value(key.0, desc.name);
                    Ok(0)
                }
                Some(v) => match canonicalize_affinity_spec(v).map_err(NssmExecError::argument)? {
                    None => {
                        reg_delete_value(key.0, desc.name);
                        Ok(0)
                    }
                    Some(canonical) => {
                        reg_set_str(key.0, desc.name, &canonical, REG_SZ)?;
                        Ok(1)
                    }
                },
            }
        }
        crate::nssm::NssmParamKind::ExpandString => {
            let key = reg_create(&params_path)?;
            match value {
                None => {
                    if let Some(default_text) = default_string_for(desc.name) {
                        reg_set_str(key.0, desc.name, default_text, REG_EXPAND_SZ)?;
                        Ok(1)
                    } else {
                        reg_delete_value(key.0, desc.name);
                        Ok(0)
                    }
                }
                Some(v) => {
                    if let Some(default_text) = default_string_for(desc.name)
                        && !default_text.is_empty()
                        && v.eq_ignore_ascii_case(default_text)
                    {
                        reg_delete_value(key.0, desc.name);
                        Ok(0)
                    } else {
                        reg_set_str(key.0, desc.name, v, REG_EXPAND_SZ)?;
                        Ok(1)
                    }
                }
            }
        }
        _ => {
            let key = reg_create(&params_path)?;
            match value {
                None => {
                    reg_delete_value(key.0, desc.name);
                    Ok(0)
                }
                Some(v) => {
                    reg_set_str(key.0, desc.name, v, REG_SZ)?;
                    Ok(1)
                }
            }
        }
    }
}

fn read_scm_dependencies(service: SC_HANDLE) -> Result<Vec<String>, NssmExecError> {
    let mut needed = 0u32;
    unsafe {
        QueryServiceConfigW(service, std::ptr::null_mut(), 0, &mut needed);
    }
    if needed == 0 {
        return Err(win32_err("QueryServiceConfig"));
    }
    let mut buf = vec![0u8; needed as usize];
    if unsafe { QueryServiceConfigW(service, buf.as_mut_ptr().cast(), needed, &mut needed) } == 0 {
        return Err(win32_err("QueryServiceConfig"));
    }
    let cfg = unsafe { &*(buf.as_ptr().cast::<QUERY_SERVICE_CONFIGW>()) };
    if cfg.lpDependencies.is_null() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    let mut ptr = cfg.lpDependencies;
    loop {
        let item = unsafe { read_wide_ptr(ptr) };
        if item.is_empty() {
            break;
        }
        let step = item.encode_utf16().count() + 1;
        out.push(item);
        ptr = unsafe { ptr.add(step) };
    }
    Ok(out)
}

fn write_scm_dependencies(service: SC_HANDLE, deps: &[String]) -> Result<(), NssmExecError> {
    let mut wide = Vec::<u16>::new();
    if deps.is_empty() {
        wide.push(0);
        wide.push(0);
    } else {
        for item in deps {
            wide.extend(item.encode_utf16());
            wide.push(0);
        }
        wide.push(0);
    }
    let ok = unsafe {
        ChangeServiceConfigW(
            service,
            SERVICE_NO_CHANGE,
            SERVICE_NO_CHANGE,
            SERVICE_NO_CHANGE,
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null_mut(),
            wide.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
        )
    };
    if ok == 0 {
        Err(win32_err("ChangeServiceConfig(Dependencies)"))
    } else {
        Ok(())
    }
}

fn set_native_parameter(
    service_name: &str,
    name: &str,
    value: Option<&str>,
) -> Result<i32, NssmExecError> {
    if name.eq_ignore_ascii_case("Environment") {
        let key = reg_create(&format!(r"{SERVICES_ROOT}\{service_name}"))?;
        let existing = reg_read_multi(key.0, "Environment");
        return match apply_env_protocol(&existing, value).map_err(NssmExecError::argument)? {
            None => {
                reg_delete_value(key.0, "Environment");
                Ok(0)
            }
            Some(items) => {
                reg_set_multi(key.0, "Environment", &items)?;
                Ok(1)
            }
        };
    }
    if name.eq_ignore_ascii_case("Name") {
        return Ok(-1);
    }
    let mgr = open_scm(SC_MANAGER_CONNECT)?;
    let svc = open_svc(
        mgr.0,
        service_name,
        SERVICE_CHANGE_CONFIG | SERVICE_QUERY_CONFIG,
    )?;
    match name.to_ascii_lowercase().as_str() {
        "dependongroup" | "dependonservice" => {
            let is_group = name.eq_ignore_ascii_case("DependOnGroup");
            let current = read_scm_dependencies(svc.0)?;
            let other: Vec<String> = current
                .iter()
                .filter(|d| d.starts_with('+') != is_group)
                .cloned()
                .collect();
            let same: Vec<String> = current
                .iter()
                .filter(|d| d.starts_with('+') == is_group)
                .cloned()
                .collect();
            let updated_same = apply_dependency_protocol(&same, value, is_group)
                .map_err(NssmExecError::argument)?;
            let mut merged = Vec::with_capacity(other.len() + updated_same.len());
            if is_group {
                merged.extend(other);
                merged.extend(updated_same.clone());
            } else {
                merged.extend(updated_same.clone());
                merged.extend(other);
            }
            write_scm_dependencies(svc.0, &merged)?;
            Ok(if value.unwrap_or("").is_empty() { 0 } else { 1 })
        }
        "description" => {
            configure_description(svc.0, value.unwrap_or(""));
            Ok(if value.unwrap_or("").is_empty() { 0 } else { 1 })
        }
        "displayname" => {
            let effective = value.unwrap_or(service_name);
            let dn = to_wide(effective);
            let ok = unsafe {
                ChangeServiceConfigW(
                    svc.0,
                    SERVICE_NO_CHANGE,
                    SERVICE_NO_CHANGE,
                    SERVICE_NO_CHANGE,
                    std::ptr::null(),
                    std::ptr::null(),
                    std::ptr::null_mut(),
                    std::ptr::null(),
                    std::ptr::null(),
                    std::ptr::null(),
                    dn.as_ptr(),
                )
            };
            if ok == 0 {
                Err(win32_err("ChangeServiceConfig(DisplayName)"))
            } else {
                Ok(if effective.eq_ignore_ascii_case(service_name) {
                    0
                } else {
                    1
                })
            }
        }
        "imagepath" => {
            let v = value.ok_or_else(|| NssmExecError::argument("ImagePath is required."))?;
            nssm_change_image_path(service_name, v)?;
            Ok(1)
        }
        "objectname" => {
            let raw_account = value.unwrap_or("LocalSystem");
            let well_known = well_known_account_name(raw_account);
            let virtual_acct = is_virtual_account(service_name, raw_account);
            if well_known.is_none() && !virtual_acct {
                return Err(NssmExecError::invalid_data(
                    "Non-well-known service accounts require password delivery via passwordPipe.",
                ));
            }
            let empty_pwd = ZeroizingSecret::from_str_copy("");
            nssm_set_object_name_secure(service_name, Some(raw_account), &empty_pwd)
        }
        "start" => {
            let (st, delayed) = match value
                .unwrap_or("SERVICE_AUTO_START")
                .to_ascii_uppercase()
                .as_str()
            {
                "SERVICE_AUTO_START" => (SERVICE_AUTO_START, false),
                "SERVICE_DELAYED_AUTO_START" => (SERVICE_AUTO_START, true),
                "SERVICE_DEMAND_START" => (SERVICE_DEMAND_START, false),
                "SERVICE_DISABLED" => (SERVICE_DISABLED, false),
                other => {
                    return Err(NssmExecError::argument(format!(
                        "Invalid startup type '{other}'."
                    )));
                }
            };
            let ok = unsafe {
                ChangeServiceConfigW(
                    svc.0,
                    SERVICE_NO_CHANGE,
                    st,
                    SERVICE_NO_CHANGE,
                    std::ptr::null(),
                    std::ptr::null(),
                    std::ptr::null_mut(),
                    std::ptr::null(),
                    std::ptr::null(),
                    std::ptr::null(),
                    std::ptr::null(),
                )
            };
            if ok == 0 {
                return Err(win32_err("ChangeServiceConfig(Start)"));
            }
            let info = SERVICE_DELAYED_AUTO_START_INFO {
                fDelayedAutostart: i32::from(delayed),
            };
            let rc = unsafe {
                ChangeServiceConfig2W(
                    svc.0,
                    SERVICE_CONFIG_DELAYED_AUTO_START_INFO,
                    (&info as *const SERVICE_DELAYED_AUTO_START_INFO).cast(),
                )
            };
            if rc == 0 && unsafe { GetLastError() } != ERROR_INVALID_LEVEL {
                return Err(win32_err("ChangeServiceConfig2(DelayedAutoStart)"));
            }
            Ok(1)
        }
        "type" => {
            let raw = value.ok_or_else(|| NssmExecError::argument("Type is required."))?;
            let svc_type = if raw.eq_ignore_ascii_case("SERVICE_WIN32_OWN_PROCESS") {
                SERVICE_WIN32_OWN_PROCESS
            } else if raw.eq_ignore_ascii_case("SERVICE_INTERACTIVE_PROCESS") {
                let mut needed = 0u32;
                unsafe {
                    QueryServiceConfigW(svc.0, std::ptr::null_mut(), 0, &mut needed);
                }
                let mut buf = vec![0u8; needed as usize];
                if unsafe {
                    QueryServiceConfigW(svc.0, buf.as_mut_ptr().cast(), needed, &mut needed)
                } == 0
                {
                    return Err(win32_err("QueryServiceConfig"));
                }
                let cfg = unsafe { &*(buf.as_ptr().cast::<QUERY_SERVICE_CONFIGW>()) };
                let start_name = unsafe { read_wide_ptr(cfg.lpServiceStartName) };
                if !start_name.eq_ignore_ascii_case("LocalSystem") {
                    return Err(NssmExecError::argument(
                        "Interactive services must run as LocalSystem.",
                    ));
                }
                SERVICE_WIN32_OWN_PROCESS | SERVICE_INTERACTIVE_PROCESS
            } else {
                return Err(NssmExecError::argument(format!(
                    "Invalid service type '{raw}'."
                )));
            };
            let ok = unsafe {
                ChangeServiceConfigW(
                    svc.0,
                    svc_type,
                    SERVICE_NO_CHANGE,
                    SERVICE_NO_CHANGE,
                    std::ptr::null(),
                    std::ptr::null(),
                    std::ptr::null_mut(),
                    std::ptr::null(),
                    std::ptr::null(),
                    std::ptr::null(),
                    std::ptr::null(),
                )
            };
            if ok == 0 {
                Err(win32_err("ChangeServiceConfig(Type)"))
            } else {
                Ok(1)
            }
        }
        _ => Err(NssmExecError::invalid_op(format!(
            "Native parameter '{name}' must be changed via its dedicated API."
        ))),
    }
}

pub fn nssm_set_object_name_secure(
    service_name: &str,
    subparameter: Option<&str>,
    password: &ZeroizingSecret,
) -> Result<i32, NssmExecError> {
    let mgr = open_scm(SC_MANAGER_CONNECT)?;
    let svc = open_svc(
        mgr.0,
        service_name,
        SERVICE_CHANGE_CONFIG | SERVICE_QUERY_CONFIG,
    )?;
    let raw_account = subparameter.unwrap_or("LocalSystem");
    let well_known = well_known_account_name(raw_account);
    let virtual_acct = is_virtual_account(service_name, raw_account);
    let effective_account = well_known.unwrap_or(raw_account);
    let local_system = well_known.is_some_and(|w| w.eq_ignore_ascii_case("LocalSystem"));
    if well_known.is_none() && !virtual_acct {
        grant_logon_as_service_if_needed(service_name, effective_account)?;
    }
    let acct_w = to_wide(effective_account);
    let empty_pwd = ZeroizingSecret::from_str_copy("");
    let pwd_w = if well_known.is_some() || virtual_acct {
        empty_pwd.to_wide_nul()
    } else {
        password.to_wide_nul()
    };
    let svc_type = if local_system {
        SERVICE_NO_CHANGE
    } else {
        let mut needed = 0u32;
        unsafe {
            QueryServiceConfigW(svc.0, std::ptr::null_mut(), 0, &mut needed);
        }
        let mut buf = vec![0u8; needed as usize];
        if unsafe { QueryServiceConfigW(svc.0, buf.as_mut_ptr().cast(), needed, &mut needed) } == 0
        {
            return Err(win32_err("QueryServiceConfig"));
        }
        let cfg = unsafe { &*(buf.as_ptr().cast::<QUERY_SERVICE_CONFIGW>()) };
        cfg.dwServiceType & !SERVICE_INTERACTIVE_PROCESS
    };
    let ok = unsafe {
        ChangeServiceConfigW(
            svc.0,
            svc_type,
            SERVICE_NO_CHANGE,
            SERVICE_NO_CHANGE,
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null_mut(),
            std::ptr::null(),
            acct_w.as_ptr(),
            pwd_w.as_ptr(),
            std::ptr::null(),
        )
    };
    if ok == 0 {
        Err(win32_err("ChangeServiceConfig(ObjectName)"))
    } else {
        Ok(if local_system { 0 } else { 1 })
    }
}

fn capture_key_snapshot(
    relative: &str,
    key: HKEY,
    filter: Option<&[&str]>,
) -> NssmRegistryKeySnapshot {
    let mut values = Vec::new();
    for name in reg_enum_value_names(key) {
        if let Some(f) = filter
            && !f.iter().any(|allowed| allowed.eq_ignore_ascii_case(&name))
        {
            continue;
        }
        if let Some((kind, data)) = reg_query_raw(key, &name) {
            let snap = match kind {
                REG_SZ | REG_EXPAND_SZ => NssmRegistryValueSnapshot {
                    name,
                    kind: kind as i32,
                    string_value: Some(decode_utf16_string(&data)),
                    multi_string_value: None,
                    dword_value: None,
                    binary_value: None,
                },
                REG_MULTI_SZ => NssmRegistryValueSnapshot {
                    name,
                    kind: kind as i32,
                    string_value: None,
                    multi_string_value: Some(decode_utf16_multi(&data)),
                    dword_value: None,
                    binary_value: None,
                },
                REG_DWORD => NssmRegistryValueSnapshot {
                    name,
                    kind: kind as i32,
                    string_value: None,
                    multi_string_value: None,
                    dword_value: data
                        .get(..4)
                        .map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]])),
                    binary_value: None,
                },
                REG_BINARY => NssmRegistryValueSnapshot {
                    name,
                    kind: kind as i32,
                    string_value: None,
                    multi_string_value: None,
                    dword_value: None,
                    binary_value: Some(data),
                },
                _ => continue,
            };
            values.push(snap);
        }
    }
    NssmRegistryKeySnapshot {
        relative_path: relative.to_owned(),
        values,
    }
}

fn capture_tree(relative: &str, key: HKEY, out: &mut Vec<NssmRegistryKeySnapshot>) {
    out.push(capture_key_snapshot(relative, key, None));
    for sub in reg_enum_subkeys(key) {
        let wsub = to_wide(&sub);
        let mut child: HKEY = std::ptr::null_mut();
        if unsafe { RegOpenKeyExW(key, wsub.as_ptr(), 0, KEY_READ, &mut child) } == 0
            && !child.is_null()
        {
            let guard = OwnedRegKey(child);
            capture_tree(&format!(r"{relative}\{sub}"), guard.0, out);
        }
    }
}

pub fn nssm_capture_snapshot(
    service_name: &str,
    state: NssmServiceState,
) -> Result<NssmMigrationSnapshot, NssmExecError> {
    const SCM_NAMES: &[&str] = &[
        "ImagePath",
        "Type",
        "Start",
        "ErrorControl",
        "DisplayName",
        "ObjectName",
        "DependOnService",
        "DependOnGroup",
        "Description",
        "DelayedAutoStart",
        "Environment",
    ];
    let svc_path = format!(r"{SERVICES_ROOT}\{service_name}");
    let svc_key = reg_open(&svc_path, KEY_READ).ok_or_else(|| {
        NssmExecError::invalid_op(format!("Service '{service_name}' does not exist."))
    })?;
    let original_image_path = reg_read_string(svc_key.0, "ImagePath", "");
    let mut keys = vec![capture_key_snapshot("", svc_key.0, Some(SCM_NAMES))];
    let mut config = NssmServiceConfiguration {
        name: service_name.to_owned(),
        display_name: reg_read_string(svc_key.0, "DisplayName", service_name),
        description: reg_read_string(svc_key.0, "Description", ""),
        service_account: reg_read_string(svc_key.0, "ObjectName", "LocalSystem"),
        startup_type: match reg_read_dword(svc_key.0, "Start", 3) {
            2 if reg_read_dword(svc_key.0, "DelayedAutoStart", 0) != 0 => {
                NssmStartupType::DelayedAutomatic
            }
            2 => NssmStartupType::Automatic,
            4 => NssmStartupType::Disabled,
            _ => NssmStartupType::Manual,
        },
        interactive: (reg_read_dword(svc_key.0, "Type", 16) & 0x100) != 0,
        service_environment: reg_read_multi(svc_key.0, "Environment"),
        application: String::new(),
        app_parameters: String::new(),
        app_directory: String::new(),
        depend_on_service: reg_read_multi(svc_key.0, "DependOnService")
            .into_iter()
            .filter(|v| !v.starts_with('+'))
            .collect(),
        depend_on_group: reg_read_multi(svc_key.0, "DependOnService")
            .into_iter()
            .filter(|v| v.starts_with('+'))
            .map(|v| v.trim_start_matches('+').to_owned())
            .collect(),
        environment: Vec::new(),
        environment_extra: Vec::new(),
        app_stdin: String::new(),
        app_stdout: String::new(),
        app_stderr: String::new(),
        app_stdin_share_mode: 2,
        app_stdout_share_mode: 3,
        app_stderr_share_mode: 3,
        app_stdin_creation_disposition: 3,
        app_stdout_creation_disposition: 4,
        app_stderr_creation_disposition: 4,
        app_stdin_flags_and_attributes: 128,
        app_stdout_flags_and_attributes: 128,
        app_stderr_flags_and_attributes: 128,
        app_stdout_copy_and_truncate: false,
        app_stderr_copy_and_truncate: false,
        redirect_hook_output: false,
        rotate_files: false,
        rotate_online: false,
        rotate_seconds: 0,
        rotate_bytes: 0,
        rotate_delay_milliseconds: 0,
        timestamp_log: false,
        restart_delay_milliseconds: 0,
        throttle_delay_milliseconds: 1500,
        stop_method_skip: 0,
        stop_method_console_milliseconds: 1500,
        stop_method_window_milliseconds: 1500,
        stop_method_threads_milliseconds: 1500,
        kill_process_tree: true,
        no_console: false,
        priority: "NORMAL_PRIORITY_CLASS".to_owned(),
        affinity: "All".to_owned(),
        default_exit_action: NssmExitAction::Restart,
        exit_rules: Vec::new(),
        hooks: Vec::new(),
    };
    if let Some(pk) = reg_open(&format!(r"{svc_path}\Parameters"), KEY_READ) {
        config.application = reg_read_string(pk.0, "Application", "");
        config.app_parameters = reg_read_string(pk.0, "AppParameters", "");
        config.app_directory = reg_read_string(pk.0, "AppDirectory", "");
        config.environment = reg_read_multi(pk.0, "AppEnvironment");
        config.environment_extra = reg_read_multi(pk.0, "AppEnvironmentExtra");
        config.affinity = reg_read_string(pk.0, "AppAffinity", "All");
        config.priority = match reg_read_dword(pk.0, "AppPriority", 0x20) {
            0x100 => "REALTIME_PRIORITY_CLASS",
            0x80 => "HIGH_PRIORITY_CLASS",
            0x8000 => "ABOVE_NORMAL_PRIORITY_CLASS",
            0x4000 => "BELOW_NORMAL_PRIORITY_CLASS",
            0x40 => "IDLE_PRIORITY_CLASS",
            _ => "NORMAL_PRIORITY_CLASS",
        }
        .to_owned();
        config.no_console = reg_read_dword(pk.0, "AppNoConsole", 0) != 0;
        config.restart_delay_milliseconds = reg_read_dword(pk.0, "AppRestartDelay", 0);
        config.throttle_delay_milliseconds = reg_read_dword(pk.0, "AppThrottle", 1500);
        config.stop_method_skip = reg_read_dword(pk.0, "AppStopMethodSkip", 0);
        config.stop_method_console_milliseconds =
            reg_read_dword(pk.0, "AppStopMethodConsole", 1500);
        config.stop_method_window_milliseconds = reg_read_dword(pk.0, "AppStopMethodWindow", 1500);
        config.stop_method_threads_milliseconds =
            reg_read_dword(pk.0, "AppStopMethodThreads", 1500);
        config.kill_process_tree = reg_read_dword(pk.0, "AppKillProcessTree", 1) != 0;
        config.redirect_hook_output = reg_read_dword(pk.0, "AppRedirectHook", 0) != 0;
        config.rotate_files = reg_read_dword(pk.0, "AppRotateFiles", 0) != 0;
        config.rotate_online = reg_read_dword(pk.0, "AppRotateOnline", 0) != 0;
        config.rotate_seconds = reg_read_dword(pk.0, "AppRotateSeconds", 0);
        let rot_low = u64::from(reg_read_dword(pk.0, "AppRotateBytes", 0));
        let rot_high = u64::from(reg_read_dword(pk.0, "AppRotateBytesHigh", 0));
        config.rotate_bytes = (rot_high << 32) | rot_low;
        config.rotate_delay_milliseconds = reg_read_dword(pk.0, "AppRotateDelay", 0);
        config.timestamp_log = reg_read_dword(pk.0, "AppTimestampLog", 0) != 0;
        config.app_stdin = reg_read_string(pk.0, "AppStdin", "");
        config.app_stdin_share_mode = reg_read_dword(pk.0, "AppStdinShareMode", 2);
        config.app_stdin_creation_disposition =
            reg_read_dword(pk.0, "AppStdinCreationDisposition", 3);
        config.app_stdin_flags_and_attributes =
            reg_read_dword(pk.0, "AppStdinFlagsAndAttributes", 128);
        config.app_stdout = reg_read_string(pk.0, "AppStdout", "");
        config.app_stdout_share_mode = reg_read_dword(pk.0, "AppStdoutShareMode", 3);
        config.app_stdout_creation_disposition =
            reg_read_dword(pk.0, "AppStdoutCreationDisposition", 4);
        config.app_stdout_flags_and_attributes =
            reg_read_dword(pk.0, "AppStdoutFlagsAndAttributes", 128);
        config.app_stdout_copy_and_truncate =
            reg_read_dword(pk.0, "AppStdoutCopyAndTruncate", 0) != 0;
        config.app_stderr = reg_read_string(pk.0, "AppStderr", "");
        config.app_stderr_share_mode = reg_read_dword(pk.0, "AppStderrShareMode", 3);
        config.app_stderr_creation_disposition =
            reg_read_dword(pk.0, "AppStderrCreationDisposition", 4);
        config.app_stderr_flags_and_attributes =
            reg_read_dword(pk.0, "AppStderrFlagsAndAttributes", 128);
        config.app_stderr_copy_and_truncate =
            reg_read_dword(pk.0, "AppStderrCopyAndTruncate", 0) != 0;
        if let Some(exits) = reg_open(&format!(r"{svc_path}\Parameters\AppExit"), KEY_READ) {
            if let Some(a) = parse_exit_action(&reg_read_string(exits.0, "", "Restart")) {
                config.default_exit_action = a;
            }
            for ename in reg_enum_value_names(exits.0) {
                if let Ok(code) = ename.parse::<u32>()
                    && let Some(action) =
                        parse_exit_action(&reg_read_string(exits.0, &ename, "Restart"))
                {
                    config.exit_rules.push(NssmExitRule {
                        exit_code: Some(code),
                        action,
                    });
                }
            }
        }
        if let Some(ev_root) = reg_open(&format!(r"{svc_path}\Parameters\AppEvents"), KEY_READ) {
            for ev in reg_enum_subkeys(ev_root.0) {
                if let Some(ev_key) =
                    reg_open(&format!(r"{svc_path}\Parameters\AppEvents\{ev}"), KEY_READ)
                {
                    for act in reg_enum_value_names(ev_key.0) {
                        config.hooks.push(NssmHook {
                            event: ev.clone(),
                            command: reg_read_string(ev_key.0, &act, ""),
                            action: act,
                        });
                    }
                }
            }
        }
        capture_tree("Parameters", pk.0, &mut keys);
    }
    Ok(NssmMigrationSnapshot {
        schema_version: 1,
        service_name: service_name.to_owned(),
        original_image_path,
        configuration: config,
        created_at: Timestamp::now_utc().to_rfc3339(),
        state,
        registry_keys: Some(keys),
    })
}

pub fn nssm_restore_snapshot(snapshot: &NssmMigrationSnapshot) -> Result<(), NssmExecError> {
    validate_service_name(&snapshot.service_name)?;
    let svc_path = format!(r"{SERVICES_ROOT}\{}", snapshot.service_name);
    let keys = snapshot.registry_keys.as_deref().unwrap_or(&[]);
    if keys.is_empty() {
        nssm_change_image_path(&snapshot.service_name, &snapshot.original_image_path)?;
        return write_nssm_parameters(&snapshot.configuration);
    }
    let svc_key = reg_create(&svc_path)?;
    let params_w = to_wide("Parameters");
    unsafe {
        let _ = RegDeleteTreeW(svc_key.0, params_w.as_ptr());
    }

    let mut ordered: Vec<&NssmRegistryKeySnapshot> = keys.iter().collect();
    ordered.sort_by_key(|k| k.relative_path.matches('\\').count());
    for ks in ordered {
        let target_key = if ks.relative_path.is_empty() {
            reg_create(&svc_path)?
        } else {
            reg_create(&format!(r"{svc_path}\{}", ks.relative_path))?
        };
        if ks.relative_path.is_empty() {
            const SCM_NAMES: &[&str] = &[
                "ImagePath",
                "Type",
                "Start",
                "ErrorControl",
                "DisplayName",
                "ObjectName",
                "DependOnService",
                "DependOnGroup",
                "Description",
                "DelayedAutoStart",
                "Environment",
            ];
            for name in SCM_NAMES {
                if !ks.values.iter().any(|v| v.name.eq_ignore_ascii_case(name)) {
                    reg_delete_value(target_key.0, name);
                }
            }
        }
        for val in &ks.values {
            match val.kind as u32 {
                REG_SZ | REG_EXPAND_SZ => reg_set_str(
                    target_key.0,
                    &val.name,
                    val.string_value.as_deref().unwrap_or(""),
                    val.kind as u32,
                )?,
                REG_MULTI_SZ => reg_set_multi(
                    target_key.0,
                    &val.name,
                    val.multi_string_value.as_deref().unwrap_or(&[]),
                )?,
                REG_DWORD => reg_set_dword(target_key.0, &val.name, val.dword_value.unwrap_or(0))?,
                REG_BINARY => reg_set_binary(
                    target_key.0,
                    &val.name,
                    val.binary_value.as_deref().unwrap_or(&[]),
                )?,
                other => {
                    return Err(NssmExecError::invalid_data(format!(
                        "Unsupported registry value kind {other} in migration snapshot."
                    )));
                }
            }
        }
    }
    let _ = (
        ERROR_INVALID_LEVEL,
        ERROR_SERVICE_DOES_NOT_EXIST,
        QueryServiceConfig2W,
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDirGuard(PathBuf);

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn same_user_launch_keeps_normalized_parent_alive() {
        let ts = Timestamp::now_utc();
        let root = std::env::temp_dir().join(format!(
            "mpt-broker-win-native-same-user-{}-{}-{}",
            std::process::id(),
            ts.unix_secs(),
            ts.nanos()
        ));
        let _guard = TempDirGuard(root.clone());

        let broker_dir = root.join("Broker");
        let ignored_dir = root.join("Ignored");
        std::fs::create_dir_all(&broker_dir).expect("create broker dir");
        std::fs::create_dir_all(&ignored_dir).expect("create ignored dir");

        let expected_exe = broker_dir.join(crate::protected::RUST_BROKER_FILE_NAME);
        let mut pe = vec![0u8; 256];
        pe[0..2].copy_from_slice(b"MZ");
        pe[0x3C..0x40].copy_from_slice(&0x40u32.to_le_bytes());
        pe[0x40..0x44].copy_from_slice(b"PE\0\0");
        let opt = 0x40 + 24;
        pe[opt..opt + 2].copy_from_slice(&0x020Bu16.to_le_bytes());
        pe[opt + 68..opt + 70]
            .copy_from_slice(&crate::protected::IMAGE_SUBSYSTEM_WINDOWS_GUI.to_le_bytes());
        std::fs::write(&expected_exe, pe).expect("write GUI PE fixture");

        let unnormalized_exe = root
            .join("Ignored")
            .join("..")
            .join(".")
            .join("Broker")
            .join(crate::protected::RUST_BROKER_FILE_NAME);
        let unnormalized_dir = root.join("Ignored").join("..").join("Broker");
        let args = vec!["--broker-check".to_owned()];

        let (normalized_exe, verified_parent) =
            validate_same_token_broker_launch(&unnormalized_exe, &args, None)
                .expect("same-user launch validation should succeed without working_dir");
        assert!(crate::protected::paths_equal(
            &normalized_exe,
            &expected_exe
        ));
        assert!(crate::protected::paths_equal(&verified_parent, &broker_dir));
        assert!(!normalized_exe.components().any(|c| matches!(
            c,
            std::path::Component::ParentDir | std::path::Component::CurDir
        )));
        assert!(!verified_parent.components().any(|c| matches!(
            c,
            std::path::Component::ParentDir | std::path::Component::CurDir
        )));
        assert_eq!(normalized_exe.parent(), Some(verified_parent.as_path()));

        let (normalized_with_dir, parent_with_dir) =
            validate_same_token_broker_launch(&unnormalized_exe, &args, Some(&unnormalized_dir))
                .expect("same-user launch validation should accept normalized-equal working_dir");
        assert_eq!(normalized_with_dir, normalized_exe);
        assert_eq!(parent_with_dir, verified_parent);

        let mismatched =
            validate_same_token_broker_launch(&unnormalized_exe, &args, Some(&ignored_dir));
        assert!(matches!(
            mismatched,
            Err(RunasError::Failed(ref msg)) if msg.contains("parent directory")
        ));

        let cmd = build_same_token_broker_command(&normalized_exe, &args, &verified_parent);
        assert_eq!(cmd.get_program(), normalized_exe.as_os_str());
        assert_eq!(cmd.get_current_dir(), Some(verified_parent.as_path()));
        let collected_args: Vec<&std::ffi::OsStr> = cmd.get_args().collect();
        assert_eq!(collected_args, [std::ffi::OsStr::new("--broker-check")]);
    }
}
