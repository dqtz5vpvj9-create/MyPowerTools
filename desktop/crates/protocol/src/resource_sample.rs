//! Minimal, on-demand physical resource snapshot for the current process only.
//!
//! Uses only `std` and direct platform FFI with self-process handles/PIDs.
//! No background threads, polling, or OS process enumeration are performed.

/// On-demand physical resource metrics for the current process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResourceSample {
    /// Current operating-system process ID (`std::process::id()`).
    pub pid: u32,
    /// Private commit bytes (Windows `PROCESS_MEMORY_COUNTERS_EX.PrivateUsage`).
    /// Unavailable (`None`) on macOS and unsupported platforms.
    pub private_bytes: Option<u64>,
    /// Resident set / working set bytes (Windows `WorkingSetSize`; macOS `ri_resident_size`).
    pub resident_bytes: Option<u64>,
    /// Cumulative process CPU time (user + kernel/system) in microseconds.
    pub cpu_time_us: Option<u64>,
    /// Physical memory footprint bytes (macOS `ri_phys_footprint`).
    /// Unavailable (`None`) on Windows and unsupported platforms.
    pub physical_footprint_bytes: Option<u64>,
}

/// Samples physical resource metrics for the current process only.
///
/// Any metric that cannot be queried on the current platform is returned as `None`.
pub fn sample_current_process() -> ResourceSample {
    let pid = std::process::id();

    #[cfg(windows)]
    {
        windows_impl::sample_current_process(pid)
    }

    #[cfg(target_os = "macos")]
    {
        macos_impl::sample_current_process(pid)
    }

    #[cfg(not(any(windows, target_os = "macos")))]
    {
        ResourceSample {
            pid,
            private_bytes: None,
            resident_bytes: None,
            cpu_time_us: None,
            physical_footprint_bytes: None,
        }
    }
}

#[cfg(any(windows, test))]
fn filetime_pair_to_micros(kernel_100ns: u64, user_100ns: u64) -> Option<u64> {
    let total_100ns = u128::from(kernel_100ns) + u128::from(user_100ns);
    u64::try_from(total_100ns / 10).ok()
}

#[cfg(any(target_os = "macos", test))]
fn mach_ticks_to_micros(user_ticks: u64, system_ticks: u64, numer: u32, denom: u32) -> Option<u64> {
    if numer == 0 || denom == 0 {
        return None;
    }
    let total_ticks = u128::from(user_ticks) + u128::from(system_ticks);
    let divisor = u128::from(denom).checked_mul(1_000)?;
    let total_us = total_ticks.checked_mul(u128::from(numer))? / divisor;
    u64::try_from(total_us).ok()
}

#[cfg(windows)]
mod windows_impl {
    use super::{ResourceSample, filetime_pair_to_micros};
    use std::ffi::c_void;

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

    const _: () = assert!(std::mem::size_of::<FileTime>() == 8);
    const _: () = assert!(std::mem::align_of::<FileTime>() == 4);
    #[cfg(target_pointer_width = "64")]
    const _: () = assert!(std::mem::size_of::<ProcessMemoryCountersEx>() == 80);
    #[cfg(target_pointer_width = "32")]
    const _: () = assert!(std::mem::size_of::<ProcessMemoryCountersEx>() == 44);
    const _: () =
        assert!(std::mem::align_of::<ProcessMemoryCountersEx>() == std::mem::align_of::<usize>());

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> *mut c_void;
        fn GetProcessTimes(
            h_process: *mut c_void,
            lp_creation_time: *mut FileTime,
            lp_exit_time: *mut FileTime,
            lp_kernel_time: *mut FileTime,
            lp_user_time: *mut FileTime,
        ) -> i32;
        fn K32GetProcessMemoryInfo(
            process: *mut c_void,
            ppsmem_counters: *mut ProcessMemoryCountersEx,
            cb: u32,
        ) -> i32;
    }

    pub(super) fn sample_current_process(pid: u32) -> ResourceSample {
        // SAFETY: `GetCurrentProcess()` returns the current-process pseudo-handle,
        // which does not allocate a kernel handle and must not be closed.
        let handle = unsafe { GetCurrentProcess() };

        let counters_size = std::mem::size_of::<ProcessMemoryCountersEx>();
        let mut mem_counters = ProcessMemoryCountersEx {
            cb: counters_size as u32,
            ..ProcessMemoryCountersEx::default()
        };
        // SAFETY: `handle` is the current-process pseudo-handle; `mem_counters` is
        // properly aligned and initialized, and `cb` matches its exact byte size.
        let mem_ok =
            unsafe { K32GetProcessMemoryInfo(handle, &mut mem_counters, counters_size as u32) };
        let (private_bytes, resident_bytes) =
            if mem_ok != 0 && (mem_counters.cb as usize) >= counters_size {
                (
                    Some(mem_counters.private_usage as u64),
                    Some(mem_counters.working_set_size as u64),
                )
            } else {
                (None, None)
            };

        let mut creation = FileTime::default();
        let mut exit = FileTime::default();
        let mut kernel = FileTime::default();
        let mut user = FileTime::default();
        // SAFETY: `handle` is the current-process pseudo-handle; all four output
        // `FILETIME` pointers refer to valid stack storage for the call duration.
        let times_ok =
            unsafe { GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user) };
        let cpu_time_us = if times_ok != 0 {
            filetime_pair_to_micros(kernel.to_u64(), user.to_u64())
        } else {
            None
        };

        ResourceSample {
            pid,
            private_bytes,
            resident_bytes,
            cpu_time_us,
            physical_footprint_bytes: None,
        }
    }
}

#[cfg(target_os = "macos")]
mod macos_impl {
    use super::{ResourceSample, mach_ticks_to_micros};
    use std::ffi::{c_char, c_int, c_void};
    use std::sync::OnceLock;

    const RUSAGE_INFO_V1: c_int = 1;
    const RTLD_LAZY: c_int = 1;

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct MachTimebaseInfo {
        numer: u32,
        denom: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct RusageInfoV1 {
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
        ri_child_user_time: u64,
        ri_child_system_time: u64,
        ri_child_pkg_idle_wkups: u64,
        ri_child_interrupt_wkups: u64,
        ri_child_pageins: u64,
        ri_child_elapsed_abstime: u64,
    }

    const _: () = assert!(std::mem::size_of::<MachTimebaseInfo>() == 8);
    const _: () = assert!(std::mem::align_of::<MachTimebaseInfo>() == 4);
    const _: () = assert!(std::mem::size_of::<RusageInfoV1>() == 144);
    const _: () = assert!(std::mem::align_of::<RusageInfoV1>() == 8);

    type ProcPidRusageFn = unsafe extern "C" fn(c_int, c_int, *mut RusageInfoV1) -> c_int;

    unsafe extern "C" {
        fn mach_timebase_info(info: *mut MachTimebaseInfo) -> c_int;
        fn dlopen(filename: *const c_char, flag: c_int) -> *mut c_void;
        fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    }

    fn timebase() -> Option<(u32, u32)> {
        static CACHE: OnceLock<Option<(u32, u32)>> = OnceLock::new();
        *CACHE.get_or_init(|| {
            let mut info = MachTimebaseInfo::default();
            // SAFETY: `info` is properly aligned writable stack storage.
            let rc = unsafe { mach_timebase_info(&mut info) };
            if rc != 0 || info.numer == 0 || info.denom == 0 {
                return None;
            }
            Some((info.numer, info.denom))
        })
    }

    fn proc_pid_rusage_fn() -> Option<ProcPidRusageFn> {
        static CACHE: OnceLock<Option<ProcPidRusageFn>> = OnceLock::new();
        *CACHE.get_or_init(|| {
            // SAFETY: static C string is NUL-terminated; `RTLD_LAZY` is valid on macOS.
            // The returned handle is intentionally retained for the cached symbol lifetime.
            let handle = unsafe { dlopen(c"/usr/lib/libproc.dylib".as_ptr(), RTLD_LAZY) };
            if handle.is_null() {
                return None;
            }
            // SAFETY: `handle` is non-null from `dlopen`; symbol name is NUL-terminated.
            let sym = unsafe { dlsym(handle, c"proc_pid_rusage".as_ptr()) };
            if sym.is_null() {
                return None;
            }
            // SAFETY: On macOS (arm64/x86_64), `proc_pid_rusage` has signature
            // `int proc_pid_rusage(int pid, int flavor, rusage_info_t *buffer)` where
            // `buffer` receives the `rusage_info_v1` struct directly for `RUSAGE_INFO_V1`.
            Some(unsafe { std::mem::transmute::<*mut c_void, ProcPidRusageFn>(sym) })
        })
    }

    pub(super) fn sample_current_process(pid: u32) -> ResourceSample {
        let Some(pid_i32) = c_int::try_from(pid).ok() else {
            return ResourceSample {
                pid,
                private_bytes: None,
                resident_bytes: None,
                cpu_time_us: None,
                physical_footprint_bytes: None,
            };
        };

        let Some(proc_pid_rusage) = proc_pid_rusage_fn() else {
            return ResourceSample {
                pid,
                private_bytes: None,
                resident_bytes: None,
                cpu_time_us: None,
                physical_footprint_bytes: None,
            };
        };

        let mut info = RusageInfoV1::default();
        // SAFETY: `pid_i32` is the current process PID; `info` is valid, zero-initialized,
        // properly aligned storage for `RUSAGE_INFO_V1` (144 bytes).
        let rc = unsafe { proc_pid_rusage(pid_i32, RUSAGE_INFO_V1, &mut info) };
        if rc != 0 {
            return ResourceSample {
                pid,
                private_bytes: None,
                resident_bytes: None,
                cpu_time_us: None,
                physical_footprint_bytes: None,
            };
        }

        let cpu_time_us = timebase().and_then(|(numer, denom)| {
            mach_ticks_to_micros(info.ri_user_time, info.ri_system_time, numer, denom)
        });

        ResourceSample {
            pid,
            private_bytes: None,
            resident_bytes: Some(info.ri_resident_size),
            cpu_time_us,
            physical_footprint_bytes: Some(info.ri_phys_footprint),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_process_sample_has_real_units() {
        let sample = sample_current_process();
        assert_eq!(sample.pid, std::process::id());
        assert_ne!(sample.pid, 0);

        // Verify exact unit conversions across both Windows and macOS formulas.
        assert_eq!(filetime_pair_to_micros(9, 1), Some(1));
        assert_eq!(filetime_pair_to_micros(100_000, 250_000), Some(35_000));
        assert_eq!(
            filetime_pair_to_micros(u64::MAX, u64::MAX),
            Some(3_689_348_814_741_910_323)
        );
        assert_eq!(mach_ticks_to_micros(240_000, 60_000, 125, 3), Some(12_500));
        assert_eq!(
            mach_ticks_to_micros(10_000_000, 5_000_000, 1, 1),
            Some(15_000)
        );
        assert_eq!(mach_ticks_to_micros(100, 100, 1, 0), None);

        #[cfg(windows)]
        {
            let private_bytes = sample
                .private_bytes
                .expect("Windows PrivateUsage should be available for current process");
            let resident_bytes = sample
                .resident_bytes
                .expect("Windows WorkingSetSize should be available for current process");
            let cpu_time_us = sample
                .cpu_time_us
                .expect("Windows GetProcessTimes should be available for current process");

            assert!(
                private_bytes >= 64 * 1024,
                "expected private_bytes in bytes (>= 64 KiB), got {private_bytes}"
            );
            assert!(
                resident_bytes >= 64 * 1024,
                "expected resident_bytes in bytes (>= 64 KiB), got {resident_bytes}"
            );
            assert_eq!(sample.physical_footprint_bytes, None);

            let mut acc: u64 = 0;
            for i in 0..200_000u64 {
                acc = acc.wrapping_mul(6364136223846793005).wrapping_add(i);
            }
            std::hint::black_box(acc);
            let later = sample_current_process();
            let later_cpu_us = later
                .cpu_time_us
                .expect("Windows GetProcessTimes should remain available");
            assert!(
                later_cpu_us >= cpu_time_us,
                "cumulative cpu_time_us moved backwards: {cpu_time_us} -> {later_cpu_us}"
            );
        }

        #[cfg(target_os = "macos")]
        {
            let resident_bytes = sample
                .resident_bytes
                .expect("macOS ri_resident_size should be available for current process");
            let footprint_bytes = sample
                .physical_footprint_bytes
                .expect("macOS ri_phys_footprint should be available for current process");
            let cpu_time_us = sample
                .cpu_time_us
                .expect("macOS proc_pid_rusage CPU time should be available for current process");

            assert_eq!(sample.private_bytes, None);
            assert!(
                resident_bytes >= 64 * 1024,
                "expected resident_bytes in bytes (>= 64 KiB), got {resident_bytes}"
            );
            assert!(
                footprint_bytes >= 64 * 1024,
                "expected physical_footprint_bytes in bytes (>= 64 KiB), got {footprint_bytes}"
            );

            let mut acc: u64 = 0;
            for i in 0..200_000u64 {
                acc = acc.wrapping_mul(6364136223846793005).wrapping_add(i);
            }
            std::hint::black_box(acc);
            let later = sample_current_process();
            let later_cpu_us = later
                .cpu_time_us
                .expect("macOS proc_pid_rusage CPU time should remain available");
            assert!(
                later_cpu_us >= cpu_time_us,
                "cumulative cpu_time_us moved backwards: {cpu_time_us} -> {later_cpu_us}"
            );
        }

        #[cfg(not(any(windows, target_os = "macos")))]
        {
            assert_eq!(sample.private_bytes, None);
            assert_eq!(sample.resident_bytes, None);
            assert_eq!(sample.cpu_time_us, None);
            assert_eq!(sample.physical_footprint_bytes, None);
        }
    }
}
