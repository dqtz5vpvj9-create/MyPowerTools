//! On-demand process private memory queries for known own processes.
//!
//! Uses Win32 `GetProcessMemoryInfo` with `PROCESS_MEMORY_COUNTERS_EX.PrivateUsage`.
//! No background timers, polling loops, or process enumeration are performed here.

/// Validates the filled counter buffer size and extracts `PrivateUsage` as `u64`.
#[cfg_attr(not(windows), allow(dead_code))]
fn extract_private_usage(cb: u32, expected_size: usize, private_usage: usize) -> Option<u64> {
    if (cb as usize) < expected_size {
        return None;
    }
    u64::try_from(private_usage).ok()
}

/// Returns the private committed byte count (`PROCESS_MEMORY_COUNTERS_EX.PrivateUsage`)
/// for a known process ID, or `None` when unavailable or unsupported.
///
/// This is an on-demand call intended for known own processes; it performs no polling
/// and reads no unrelated user applications.
#[cfg(windows)]
pub fn process_private_bytes(pid: u32) -> Option<u64> {
    if pid == 0 {
        return None;
    }
    if pid == std::process::id() {
        let handle = unsafe { windows_sys::Win32::System::Threading::GetCurrentProcess() };
        return query_private_usage(handle).ok();
    }
    query_open_process_private_bytes(pid)
}

/// Returns `None` on non-Windows targets.
#[cfg(not(windows))]
pub fn process_private_bytes(_pid: u32) -> Option<u64> {
    None
}

#[cfg(windows)]
fn query_open_process_private_bytes(pid: u32) -> Option<u64> {
    use windows_sys::Win32::Foundation::ERROR_ACCESS_DENIED;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_VM_READ,
    };

    if pid == 0 {
        return None;
    }

    let raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if raw.is_null() {
        return None;
    }
    let handle = crate::ipc::OwnedHandle(raw);
    match query_private_usage(handle.as_raw()) {
        Ok(bytes) => Some(bytes),
        Err(ERROR_ACCESS_DENIED) => {
            drop(handle);
            let raw = unsafe {
                OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_VM_READ, 0, pid)
            };
            if raw.is_null() {
                return None;
            }
            let handle = crate::ipc::OwnedHandle(raw);
            query_private_usage(handle.as_raw()).ok()
        }
        Err(_) => None,
    }
}

#[cfg(windows)]
fn query_private_usage(process: windows_sys::Win32::Foundation::HANDLE) -> Result<u64, u32> {
    use std::mem::{size_of, zeroed};
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::System::ProcessStatus::{
        GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
    };

    let expected_size = size_of::<PROCESS_MEMORY_COUNTERS_EX>();
    let mut counters: PROCESS_MEMORY_COUNTERS_EX = unsafe { zeroed() };
    counters.cb = expected_size as u32;

    let ok = unsafe {
        GetProcessMemoryInfo(
            process,
            std::ptr::addr_of_mut!(counters).cast::<PROCESS_MEMORY_COUNTERS>(),
            counters.cb,
        )
    };
    if ok == 0 {
        return Err(unsafe { GetLastError() });
    }

    extract_private_usage(counters.cb, expected_size, counters.PrivateUsage).ok_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_pid_returns_none() {
        assert_eq!(process_private_bytes(0), None);
    }

    #[test]
    fn extract_private_usage_validates_filled_struct_size() {
        assert_eq!(extract_private_usage(64, 72, 4096), None);
        assert_eq!(extract_private_usage(72, 72, 4096), Some(4096));
        assert_eq!(extract_private_usage(80, 72, 123_456), Some(123_456));
        assert_eq!(extract_private_usage(72, 72, 0), Some(0));
    }

    #[cfg(not(windows))]
    #[test]
    fn non_windows_returns_none() {
        assert_eq!(process_private_bytes(std::process::id()), None);
    }

    #[cfg(windows)]
    #[test]
    fn current_process_reports_nonzero_private_bytes_on_both_paths() {
        let self_pid = std::process::id();
        let via_self = process_private_bytes(self_pid).expect("current process private bytes");
        let via_open = query_open_process_private_bytes(self_pid)
            .expect("open-process path private bytes for current process");
        assert!(via_self > 0, "expected positive PrivateUsage, got {via_self}");
        assert!(via_open > 0, "expected positive PrivateUsage, got {via_open}");
    }

    #[cfg(windows)]
    #[test]
    fn invalid_pid_returns_none() {
        assert_eq!(query_open_process_private_bytes(0), None);
        assert_eq!(process_private_bytes(u32::MAX), None);
    }
}
