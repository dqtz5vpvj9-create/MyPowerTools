//! Direct Win32/NT FFI bindings and RAII handle wrappers for Windows backend.
//! Zero external `windows-sys` feature-flag guesswork; matches legacy P/Invoke ABI directly.

#![cfg(all(feature = "backend", windows))]

use std::ffi::{OsStr, OsString, c_void};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::Path;

pub type Handle = *mut c_void;
pub type HKey = *mut c_void;

pub const INVALID_HANDLE_VALUE: Handle = (-1isize) as Handle;
pub const HKEY_CURRENT_USER: HKey = 0x8000_0001usize as HKey;
pub const HKEY_LOCAL_MACHINE: HKey = 0x8000_0002usize as HKey;

pub const PROCESS_TERMINATE: u32 = 0x0001;
pub const PROCESS_DUP_HANDLE: u32 = 0x0040;
pub const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
pub const SYNCHRONIZE: u32 = 0x0010_0000;

pub const DUPLICATE_SAME_ACCESS: u32 = 0x0000_0002;
pub const FILE_NAME_OPENED: u32 = 0x0000_0008;
pub const VOLUME_NAME_NT: u32 = 0x0000_0002;

pub const TH32CS_SNAPPROCESS: u32 = 0x0000_0002;
pub const PROCESS_COMMAND_LINE_INFORMATION: i32 = 60;
pub const SYSTEM_POOL_TAG_INFORMATION: i32 = 22;
pub const SYSTEM_EXTENDED_HANDLE_INFORMATION: i32 = 64;
pub const OBJECT_TYPES_INFORMATION: i32 = 3;

pub const STATUS_INFO_LENGTH_MISMATCH: i32 = 0xC000_0004u32 as i32;
pub const STATUS_BUFFER_OVERFLOW: i32 = 0x8000_0005u32 as i32;
pub const STATUS_BUFFER_TOO_SMALL: i32 = 0xC000_0023u32 as i32;

pub const SC_MANAGER_CONNECT: u32 = 0x0001;
pub const SERVICE_QUERY_STATUS: u32 = 0x0004;
pub const SERVICE_ENUMERATE_DEPENDENTS: u32 = 0x0008;
pub const SERVICE_START: u32 = 0x0010;
pub const SERVICE_STOP: u32 = 0x0020;
pub const SERVICE_CONTROL_STOP: u32 = 0x0000_0001;
pub const SERVICE_ACTIVE: u32 = 0x0000_0001;
pub const SC_STATUS_PROCESS_INFO: i32 = 0;

pub const SERVICE_STOPPED: u32 = 0x0000_0001;
pub const SERVICE_START_PENDING: u32 = 0x0000_0002;
pub const SERVICE_STOP_PENDING: u32 = 0x0000_0003;
pub const SERVICE_RUNNING: u32 = 0x0000_0004;

pub const ERROR_SUCCESS: u32 = 0;
pub const ERROR_ACCESS_DENIED: u32 = 5;
pub const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
pub const ERROR_MORE_DATA: u32 = 234;
pub const ERROR_NO_MORE_ITEMS: u32 = 259;
pub const ERROR_SERVICE_ALREADY_RUNNING: u32 = 1056;
pub const ERROR_NOT_ALL_ASSIGNED: u32 = 1300;

pub const KEY_READ: u32 = 0x20019;
pub const KEY_WOW64_64KEY: u32 = 0x0100;
pub const KEY_WOW64_32KEY: u32 = 0x0200;
pub const REG_SZ: u32 = 1;
pub const REG_EXPAND_SZ: u32 = 2;
pub const REG_DWORD: u32 = 4;
pub const REG_MULTI_SZ: u32 = 7;
pub const REG_QWORD: u32 = 11;

pub const PDH_FMT_DOUBLE: u32 = 0x0000_0200;
pub const PDH_CSTATUS_VALID_DATA: u32 = 0x0000_0000;
pub const PDH_CSTATUS_NEW_DATA: u32 = 0x0000_0001;

pub const GWL_EXSTYLE: i32 = -20;
pub const WS_EX_TOOLWINDOW: isize = 0x0000_0080;
pub const WS_EX_NOACTIVATE: isize = 0x0800_0000;
pub const DWMWA_CLOAKED: u32 = 14;
pub const WM_CLOSE: u32 = 0x0010;

pub const DRIVE_FIXED: u32 = 3;

pub const TOKEN_ADJUST_PRIVILEGES: u32 = 0x0020;
pub const TOKEN_QUERY: u32 = 0x0008;
pub const TOKEN_ELEVATION_CLASS: u32 = 20;
pub const SE_PRIVILEGE_ENABLED: u32 = 0x0000_0002;

pub const WAIT_OBJECT_0: u32 = 0;

pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;
pub const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
pub const INVALID_FILE_ATTRIBUTES: u32 = u32::MAX;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct FileTime {
    pub dw_low_date_time: u32,
    pub dw_high_date_time: u32,
}

impl FileTime {
    pub fn to_u64(self) -> u64 {
        (u64::from(self.dw_high_date_time) << 32) | u64::from(self.dw_low_date_time)
    }

    pub fn to_dotnet_utc_ticks(self) -> i64 {
        (self.to_u64() as i64).saturating_add(crate::time_util::FILETIME_TO_DOTNET_TICKS)
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct PerformanceInformation {
    pub cb: u32,
    pub commit_total: usize,
    pub commit_limit: usize,
    pub commit_peak: usize,
    pub physical_total: usize,
    pub physical_available: usize,
    pub system_cache: usize,
    pub kernel_total: usize,
    pub kernel_paged: usize,
    pub kernel_non_paged: usize,
    pub page_size: usize,
    pub handle_count: u32,
    pub process_count: u32,
    pub thread_count: u32,
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::size_of::<PerformanceInformation>() == 104);

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct ProcessMemoryCountersEx {
    pub cb: u32,
    pub page_fault_count: u32,
    pub peak_working_set_size: usize,
    pub working_set_size: usize,
    pub quota_peak_paged_pool_usage: usize,
    pub quota_paged_pool_usage: usize,
    pub quota_peak_non_paged_pool_usage: usize,
    pub quota_non_paged_pool_usage: usize,
    pub pagefile_usage: usize,
    pub peak_pagefile_usage: usize,
    pub private_usage: usize,
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::size_of::<ProcessMemoryCountersEx>() == 80);

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct IoCounters {
    pub read_operation_count: u64,
    pub write_operation_count: u64,
    pub other_operation_count: u64,
    pub read_transfer_count: u64,
    pub write_transfer_count: u64,
    pub other_transfer_count: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct SystemPowerStatus {
    pub ac_line_status: u8,
    pub battery_flag: u8,
    pub battery_life_percent: u8,
    pub system_status_flag: u8,
    pub battery_life_time: u32,
    pub battery_full_life_time: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct ProcessEntry32W {
    pub dw_size: u32,
    pub cnt_usage: u32,
    pub th32_process_id: u32,
    pub th32_default_heap_id: usize,
    pub th32_module_id: u32,
    pub cnt_threads: u32,
    pub th32_parent_process_id: u32,
    pub pc_pri_class_base: i32,
    pub dw_flags: u32,
    pub sz_exe_file: [u16; 260],
}

impl Default for ProcessEntry32W {
    fn default() -> Self {
        Self {
            dw_size: core::mem::size_of::<Self>() as u32,
            cnt_usage: 0,
            th32_process_id: 0,
            th32_default_heap_id: 0,
            th32_module_id: 0,
            cnt_threads: 0,
            th32_parent_process_id: 0,
            pc_pri_class_base: 0,
            dw_flags: 0,
            sz_exe_file: [0; 260],
        }
    }
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::size_of::<ProcessEntry32W>() == 568);

#[repr(C)]
#[derive(Clone, Copy)]
pub struct UnicodeString {
    pub length: u16,
    pub maximum_length: u16,
    pub buffer: *const u16,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct GenericMapping {
    pub generic_read: u32,
    pub generic_write: u32,
    pub generic_execute: u32,
    pub generic_all: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct ObjectTypeInformation {
    pub type_name: UnicodeString,
    pub total_number_of_objects: u32,
    pub total_number_of_handles: u32,
    pub total_paged_pool_usage: u32,
    pub total_non_paged_pool_usage: u32,
    pub total_name_pool_usage: u32,
    pub total_handle_table_usage: u32,
    pub high_water_number_of_objects: u32,
    pub high_water_number_of_handles: u32,
    pub high_water_paged_pool_usage: u32,
    pub high_water_non_paged_pool_usage: u32,
    pub high_water_name_pool_usage: u32,
    pub high_water_handle_table_usage: u32,
    pub invalid_attributes: u32,
    pub generic_mapping: GenericMapping,
    pub valid_access_mask: u32,
    pub security_required: u8,
    pub maintain_handle_count: u8,
    pub type_index: u8,
    pub reserved_byte: u8,
    pub pool_type: u32,
    pub default_paged_pool_charge: u32,
    pub default_non_paged_pool_charge: u32,
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::size_of::<ObjectTypeInformation>() == 104);

#[repr(C)]
#[derive(Clone, Copy)]
pub struct SystemHandleTableEntryInfoEx {
    pub object: *mut c_void,
    pub unique_process_id: usize,
    pub handle_value: usize,
    pub granted_access: u32,
    pub creator_back_trace_index: u16,
    pub object_type_index: u16,
    pub handle_attributes: u32,
    pub reserved: u32,
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::size_of::<SystemHandleTableEntryInfoEx>() == 40);

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Guid {
    pub data1: u32,
    pub data2: u16,
    pub data3: u16,
    pub data4: [u8; 8],
}

impl Guid {
    pub fn format_hyphenated(&self) -> String {
        format!(
            "{:08x}-{:04x}-{:04x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
            self.data1,
            self.data2,
            self.data3,
            self.data4[0],
            self.data4[1],
            self.data4[2],
            self.data4[3],
            self.data4[4],
            self.data4[5],
            self.data4[6],
            self.data4[7],
        )
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct LastInputInfo {
    pub cb_size: u32,
    pub dw_time: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct PdhFmtCounterValueDouble {
    pub c_status: u32,
    pub _pad: u32,
    pub double_value: f64,
}

const _: () = assert!(core::mem::size_of::<PdhFmtCounterValueDouble>() == 16);

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct ServiceStatus {
    pub dw_service_type: u32,
    pub dw_current_state: u32,
    pub dw_controls_accepted: u32,
    pub dw_win32_exit_code: u32,
    pub dw_service_specific_exit_code: u32,
    pub dw_check_point: u32,
    pub dw_wait_hint: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct ServiceStatusProcess {
    pub dw_service_type: u32,
    pub dw_current_state: u32,
    pub dw_controls_accepted: u32,
    pub dw_win32_exit_code: u32,
    pub dw_service_specific_exit_code: u32,
    pub dw_check_point: u32,
    pub dw_wait_hint: u32,
    pub dw_process_id: u32,
    pub dw_service_flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct EnumServiceStatusW {
    pub lp_service_name: *const u16,
    pub lp_display_name: *const u16,
    pub service_status: ServiceStatus,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Luid {
    pub low_part: u32,
    pub high_part: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct LuidAndAttributes {
    pub luid: Luid,
    pub attributes: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct TokenPrivileges {
    pub privilege_count: u32,
    pub privileges: [LuidAndAttributes; 1],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct TokenElevation {
    pub token_is_elevated: u32,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    pub fn CloseHandle(h_object: Handle) -> i32;
    pub fn GetLastError() -> u32;
    pub fn GetCurrentProcess() -> Handle;
    pub fn GetSystemTimes(
        lp_idle_time: *mut FileTime,
        lp_kernel_time: *mut FileTime,
        lp_user_time: *mut FileTime,
    ) -> i32;
    pub fn GetTickCount64() -> u64;
    pub fn GetSystemPowerStatus(lp_system_power_status: *mut SystemPowerStatus) -> i32;
    pub fn LocalFree(h_mem: *mut c_void) -> *mut c_void;
    pub fn OpenProcess(dw_desired_access: u32, b_inherit_handle: i32, dw_process_id: u32) -> Handle;
    pub fn GetProcessTimes(
        h_process: Handle,
        lp_creation_time: *mut FileTime,
        lp_exit_time: *mut FileTime,
        lp_kernel_time: *mut FileTime,
        lp_user_time: *mut FileTime,
    ) -> i32;
    pub fn GetProcessHandleCount(h_process: Handle, pdw_handle_count: *mut u32) -> i32;
    pub fn GetProcessIoCounters(h_process: Handle, lp_io_counters: *mut IoCounters) -> i32;
    pub fn QueryFullProcessImageNameW(
        h_process: Handle,
        dw_flags: u32,
        lp_exe_name: *mut u16,
        lpdw_size: *mut u32,
    ) -> i32;
    pub fn TerminateProcess(h_process: Handle, u_exit_code: u32) -> i32;
    pub fn WaitForSingleObject(h_handle: Handle, dw_milliseconds: u32) -> u32;
    pub fn GetExitCodeProcess(h_process: Handle, lp_exit_code: *mut u32) -> i32;
    pub fn CreateToolhelp32Snapshot(dw_flags: u32, th32_process_id: u32) -> Handle;
    pub fn Process32FirstW(h_snapshot: Handle, lppe: *mut ProcessEntry32W) -> i32;
    pub fn Process32NextW(h_snapshot: Handle, lppe: *mut ProcessEntry32W) -> i32;
    pub fn DuplicateHandle(
        h_source_process_handle: Handle,
        h_source_handle: Handle,
        h_target_process_handle: Handle,
        lp_target_handle: *mut Handle,
        dw_desired_access: u32,
        b_inherit_handle: i32,
        dw_options: u32,
    ) -> i32;
    pub fn GetFileType(h_file: Handle) -> u32;
    pub fn GetFinalPathNameByHandleW(
        h_file: Handle,
        lpsz_file_path: *mut u16,
        cch_file_path: u32,
        dw_flags: u32,
    ) -> u32;
    pub fn GetLogicalDrives() -> u32;
    pub fn GetDriveTypeW(lp_root_path_name: *const u16) -> u32;
    pub fn GetDiskFreeSpaceExW(
        lp_directory_name: *const u16,
        lp_free_bytes_available_to_caller: *mut u64,
        lp_total_number_of_bytes: *mut u64,
        lp_total_number_of_free_bytes: *mut u64,
    ) -> i32;
    pub fn GetSystemDirectoryW(lp_buffer: *mut u16, u_size: u32) -> u32;
    pub fn GetWindowsDirectoryW(lp_buffer: *mut u16, u_size: u32) -> u32;
    pub fn GetFileAttributesW(lp_file_name: *const u16) -> u32;
}

#[link(name = "psapi")]
unsafe extern "system" {
    pub fn GetPerformanceInfo(p_info: *mut PerformanceInformation, cb: u32) -> i32;
    pub fn GetProcessMemoryInfo(
        process: Handle,
        ppsmem_counters: *mut ProcessMemoryCountersEx,
        cb: u32,
    ) -> i32;
}

#[link(name = "powrprof")]
unsafe extern "system" {
    pub fn PowerGetActiveScheme(user_root_power_key: *mut c_void, active_policy_guid: *mut *mut Guid) -> u32;
    pub fn PowerReadFriendlyName(
        root_power_key: *mut c_void,
        scheme_guid: *const Guid,
        sub_group_of_power_settings_guid: *const Guid,
        power_setting_guid: *const Guid,
        buffer: *mut u8,
        buffer_size: *mut u32,
    ) -> u32;
}

#[link(name = "advapi32")]
unsafe extern "system" {
    pub fn OpenSCManagerW(
        lp_machine_name: *const u16,
        lp_database_name: *const u16,
        dw_desired_access: u32,
    ) -> Handle;
    pub fn OpenServiceW(
        h_sc_manager: Handle,
        lp_service_name: *const u16,
        dw_desired_access: u32,
    ) -> Handle;
    pub fn QueryServiceStatusEx(
        h_service: Handle,
        info_level: i32,
        lp_buffer: *mut u8,
        cb_buf_size: u32,
        pcb_bytes_needed: *mut u32,
    ) -> i32;
    pub fn EnumDependentServicesW(
        h_service: Handle,
        dw_service_state: u32,
        lp_services: *mut u8,
        cb_buf_size: u32,
        pcb_bytes_needed: *mut u32,
        lp_services_returned: *mut u32,
    ) -> i32;
    pub fn ControlService(
        h_service: Handle,
        dw_control: u32,
        lp_service_status: *mut ServiceStatus,
    ) -> i32;
    pub fn StartServiceW(
        h_service: Handle,
        dw_num_service_args: u32,
        lp_service_arg_vectors: *const *const u16,
    ) -> i32;
    pub fn CloseServiceHandle(h_sc_object: Handle) -> i32;

    pub fn RegOpenKeyExW(
        h_key: HKey,
        lp_sub_key: *const u16,
        ul_options: u32,
        sam_desired: u32,
        phk_result: *mut HKey,
    ) -> u32;
    pub fn RegQueryValueExW(
        h_key: HKey,
        lp_value_name: *const u16,
        lp_reserved: *mut u32,
        lp_type: *mut u32,
        lp_data: *mut u8,
        lpcb_data: *mut u32,
    ) -> u32;
    pub fn RegEnumKeyExW(
        h_key: HKey,
        dw_index: u32,
        lp_name: *mut u16,
        lpcch_name: *mut u32,
        lp_reserved: *mut u32,
        lp_class: *mut u16,
        lpcch_class: *mut u32,
        lpft_last_write_time: *mut FileTime,
    ) -> u32;
    pub fn RegEnumValueW(
        h_key: HKey,
        dw_index: u32,
        lp_value_name: *mut u16,
        lpcch_value_name: *mut u32,
        lp_reserved: *mut u32,
        lp_type: *mut u32,
        lp_data: *mut u8,
        lpcb_data: *mut u32,
    ) -> u32;
    pub fn RegCloseKey(h_key: HKey) -> u32;

    pub fn OpenProcessToken(
        process_handle: Handle,
        desired_access: u32,
        token_handle: *mut Handle,
    ) -> i32;
    pub fn GetTokenInformation(
        token_handle: Handle,
        token_information_class: u32,
        token_information: *mut c_void,
        token_information_length: u32,
        return_length: *mut u32,
    ) -> i32;
    pub fn LookupPrivilegeValueW(
        lp_system_name: *const u16,
        lp_name: *const u16,
        lp_luid: *mut Luid,
    ) -> i32;
    pub fn AdjustTokenPrivileges(
        token_handle: Handle,
        disable_all_privileges: i32,
        new_state: *const TokenPrivileges,
        buffer_length: u32,
        previous_state: *mut TokenPrivileges,
        return_length: *mut u32,
    ) -> i32;
}

#[link(name = "pdh")]
unsafe extern "system" {
    pub fn PdhOpenQueryW(
        sz_data_source: *const u16,
        dw_user_data: usize,
        ph_query: *mut Handle,
    ) -> u32;
    pub fn PdhAddEnglishCounterW(
        h_query: Handle,
        sz_full_counter_path: *const u16,
        dw_user_data: usize,
        ph_counter: *mut Handle,
    ) -> u32;
    pub fn PdhCollectQueryData(h_query: Handle) -> u32;
    pub fn PdhGetFormattedCounterValue(
        h_counter: Handle,
        dw_format: u32,
        lpdw_type: *mut u32,
        p_value: *mut PdhFmtCounterValueDouble,
    ) -> u32;
    pub fn PdhCloseQuery(h_query: Handle) -> u32;
}

#[link(name = "user32")]
unsafe extern "system" {
    pub fn GetLastInputInfo(plii: *mut LastInputInfo) -> i32;
    pub fn EnumWindows(
        lp_enum_func: unsafe extern "system" fn(hwnd: Handle, lparam: isize) -> i32,
        l_param: isize,
    ) -> i32;
    pub fn IsWindowVisible(hwnd: Handle) -> i32;
    pub fn IsHungAppWindow(hwnd: Handle) -> i32;
    pub fn GetWindowThreadProcessId(hwnd: Handle, lpdw_process_id: *mut u32) -> u32;
    pub fn PostMessageW(hwnd: Handle, msg: u32, wparam: usize, lparam: isize) -> i32;
    #[cfg(target_pointer_width = "64")]
    pub fn GetWindowLongPtrW(hwnd: Handle, n_index: i32) -> isize;
    #[cfg(target_pointer_width = "32")]
    pub fn GetWindowLongW(hwnd: Handle, n_index: i32) -> i32;
}

#[link(name = "dwmapi")]
unsafe extern "system" {
    pub fn DwmGetWindowAttribute(
        hwnd: Handle,
        dw_attribute: u32,
        pv_attribute: *mut c_void,
        cb_attribute: u32,
    ) -> i32;
}

#[link(name = "ntdll")]
unsafe extern "system" {
    pub fn NtQuerySystemInformation(
        system_information_class: i32,
        system_information: *mut c_void,
        system_information_length: u32,
        return_length: *mut u32,
    ) -> i32;
    pub fn NtQueryInformationProcess(
        process_handle: Handle,
        process_information_class: i32,
        process_information: *mut c_void,
        process_information_length: u32,
        return_length: *mut u32,
    ) -> i32;
    pub fn NtQueryObject(
        handle: Handle,
        object_information_class: i32,
        object_information: *mut c_void,
        object_information_length: u32,
        return_length: *mut u32,
    ) -> i32;
    pub fn RtlNtStatusToDosError(status: i32) -> u32;
}

#[link(name = "version")]
unsafe extern "system" {
    pub fn GetFileVersionInfoSizeW(lptstr_filename: *const u16, lpdw_handle: *mut u32) -> u32;
    pub fn GetFileVersionInfoW(
        lptstr_filename: *const u16,
        dw_handle: u32,
        dw_len: u32,
        lp_data: *mut c_void,
    ) -> i32;
    pub fn VerQueryValueW(
        p_block: *const c_void,
        lp_sub_block: *const u16,
        lplp_buffer: *mut *mut c_void,
        pu_len: *mut u32,
    ) -> i32;
}

pub fn get_window_ex_style(hwnd: Handle) -> isize {
    #[cfg(target_pointer_width = "64")]
    unsafe {
        GetWindowLongPtrW(hwnd, GWL_EXSTYLE)
    }
    #[cfg(target_pointer_width = "32")]
    unsafe {
        GetWindowLongW(hwnd, GWL_EXSTYLE) as isize
    }
}

pub struct OwnedHandle(pub Handle);

impl OwnedHandle {
    pub fn from_raw(h: Handle) -> Option<Self> {
        if h.is_null() || h == INVALID_HANDLE_VALUE {
            None
        } else {
            Some(Self(h))
        }
    }

    pub fn raw(&self) -> Handle {
        self.0
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

// SAFETY: Win32 kernel HANDLE values are process-global opaque indices safe to move/close across threads.
unsafe impl Send for OwnedHandle {}
unsafe impl Sync for OwnedHandle {}

pub struct OwnedServiceHandle(pub Handle);

impl OwnedServiceHandle {
    pub fn from_raw(h: Handle) -> Option<Self> {
        if h.is_null() {
            None
        } else {
            Some(Self(h))
        }
    }

    pub fn raw(&self) -> Handle {
        self.0
    }
}

impl Drop for OwnedServiceHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let _ = CloseServiceHandle(self.0);
            }
        }
    }
}

// SAFETY: SCM service handles are safe to transfer across threads when synchronized by our task ownership.
unsafe impl Send for OwnedServiceHandle {}
unsafe impl Sync for OwnedServiceHandle {}

pub struct OwnedRegKey(pub HKey);

impl OwnedRegKey {
    pub fn raw(&self) -> HKey {
        self.0
    }
}

impl Drop for OwnedRegKey {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let _ = RegCloseKey(self.0);
            }
        }
    }
}

pub struct OwnedPdhQuery(pub Handle);

impl OwnedPdhQuery {
    pub fn raw(&self) -> Handle {
        self.0
    }
}

impl Drop for OwnedPdhQuery {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let _ = PdhCloseQuery(self.0);
            }
        }
    }
}

// SAFETY: PDH query handles are exclusively owned by one diagnostic task at a time.
unsafe impl Send for OwnedPdhQuery {}
unsafe impl Sync for OwnedPdhQuery {}

/// RAII wrapper enabling `SeDebugPrivilege` when already held by the current token (never elevates).
pub struct DebugPrivilegeScope {
    token: Option<OwnedHandle>,
    previous: TokenPrivileges,
    pub enabled: bool,
}

impl DebugPrivilegeScope {
    pub fn try_enable() -> Self {
        let mut raw_token: Handle = core::ptr::null_mut();
        let ok = unsafe {
            OpenProcessToken(
                GetCurrentProcess(),
                TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
                &mut raw_token,
            )
        };
        let Some(token) = (ok != 0).then(|| OwnedHandle::from_raw(raw_token)).flatten() else {
            return Self {
                token: None,
                previous: TokenPrivileges::default(),
                enabled: false,
            };
        };

        let name = to_wide("SeDebugPrivilege");
        let mut luid = Luid::default();
        if unsafe { LookupPrivilegeValueW(core::ptr::null(), name.as_ptr(), &mut luid) } == 0 {
            return Self {
                token: None,
                previous: TokenPrivileges::default(),
                enabled: false,
            };
        }

        let requested = TokenPrivileges {
            privilege_count: 1,
            privileges: [LuidAndAttributes {
                luid,
                attributes: SE_PRIVILEGE_ENABLED,
            }],
        };
        let mut previous = TokenPrivileges::default();
        let mut return_len: u32 = 0;
        let adjusted = unsafe {
            AdjustTokenPrivileges(
                token.raw(),
                0,
                &requested,
                core::mem::size_of::<TokenPrivileges>() as u32,
                &mut previous,
                &mut return_len,
            )
        };
        let last_err = unsafe { GetLastError() };
        if adjusted == 0 || last_err == ERROR_NOT_ALL_ASSIGNED {
            return Self {
                token: None,
                previous: TokenPrivileges::default(),
                enabled: false,
            };
        }

        Self {
            token: Some(token),
            previous,
            enabled: true,
        }
    }
}

impl Drop for DebugPrivilegeScope {
    fn drop(&mut self) {
        if let Some(token) = self.token.take()
            && self.enabled
        {
            unsafe {
                let _ = AdjustTokenPrivileges(
                    token.raw(),
                    0,
                    &self.previous,
                    0,
                    core::ptr::null_mut(),
                    core::ptr::null_mut(),
                );
            }
        }
    }
}

pub fn is_administrator() -> bool {
    let mut raw_token: Handle = core::ptr::null_mut();
    let ok = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw_token) };
    let Some(token) = (ok != 0).then(|| OwnedHandle::from_raw(raw_token)).flatten() else {
        return false;
    };
    let mut elevation = TokenElevation::default();
    let mut ret_len: u32 = 0;
    let info_ok = unsafe {
        GetTokenInformation(
            token.raw(),
            TOKEN_ELEVATION_CLASS,
            (&mut elevation as *mut TokenElevation).cast(),
            core::mem::size_of::<TokenElevation>() as u32,
            &mut ret_len,
        )
    };
    info_ok != 0 && elevation.token_is_elevated != 0
}

pub fn to_wide(value: &str) -> Vec<u16> {
    OsStr::new(value)
        .encode_wide()
        .chain(core::iter::once(0))
        .collect()
}

pub fn from_wide_nul(buf: &[u16]) -> String {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    OsString::from_wide(&buf[..len]).to_string_lossy().into_owned()
}

pub unsafe fn from_wide_ptr(ptr: *const u16) -> String {
    if ptr.is_null() {
        return String::new();
    }
    let mut len = 0usize;
    unsafe {
        while *ptr.add(len) != 0 && len < 32_768 {
            len += 1;
        }
        OsString::from_wide(core::slice::from_raw_parts(ptr, len))
            .to_string_lossy()
            .into_owned()
    }
}

pub fn is_trusted_file(path: &Path) -> bool {
    if !path.is_absolute() {
        return false;
    }
    let wide = to_wide(&path.to_string_lossy());
    let attrs = unsafe { GetFileAttributesW(wide.as_ptr()) };
    attrs != INVALID_FILE_ATTRIBUTES && (attrs & FILE_ATTRIBUTE_REPARSE_POINT) == 0 && path.is_file()
}
