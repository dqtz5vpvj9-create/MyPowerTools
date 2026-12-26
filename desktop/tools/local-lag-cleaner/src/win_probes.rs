//! Full native Windows diagnostics engine (`LagDiagnosticsEngine` parity).
//! No .NET, no PowerShell, no arbitrary commands, no console windows, never self-elevates.

#![cfg(all(feature = "backend", windows))]

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Read;
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use tokio_util::sync::CancellationToken;

use crate::findings::{
    BaseFindingInputs, build_base_findings, build_coverage_incomplete_finding,
    build_process_breakdown, build_recommendations, build_supplemental_findings,
    build_system_health_findings, critical_coverage_complete, enrich_finding,
};
use crate::mcp::{ProcessAnalysisInput, analyze as analyze_mcp};
use crate::models::{
    DriveSnapshot, FileHandleAccessSnapshot, FileHandlePathGroupSnapshot,
    FileSystemFilterInstanceSnapshot, FileSystemFilterSnapshot, GpuSnapshot, HandleTypeSnapshot,
    LagCleanerOptions, LagDiagnosticSnapshot, LagFinding, LagSeverity, MeasurementStatus,
    PoolTagSnapshot, ProbeCoverage, ProcessSnapshot, StabilityEventSummary, SystemContextSnapshot,
    SystemFileHandleAttribution, SystemSignalSample, SystemSignalSummary,
    WindowResponsivenessSnapshot, contains_ascii_ci, format_bytes, format_u64_commas,
    sanitize_path,
};
use crate::parsers::{
    decode_console_bytes, decode_file_access, has_ascii_prefix_ci, normalize_drive_root,
    parse_event_xml, parse_fltmc_instances, parse_nvidia_smi_csv, path_group_of,
    resolve_driver_path as resolve_driver_path_pure, strip_exe_suffix,
    summarize_stability_events, summarize_system_signals,
};
use crate::time_util::{TICKS_PER_MINUTE, TICKS_PER_SECOND, format_utc_ticks, now_rfc3339, now_utc_ticks};
use crate::trend::sort_findings;
use crate::win_ffi::{
    CREATE_NO_WINDOW, DWMWA_CLOAKED, DRIVE_FIXED, DUPLICATE_SAME_ACCESS, DebugPrivilegeScope,
    ERROR_ACCESS_DENIED, ERROR_MORE_DATA, ERROR_NO_MORE_ITEMS, ERROR_SUCCESS,
    FILE_NAME_OPENED, FileTime, Guid, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, Handle, IoCounters,
    KEY_READ, KEY_WOW64_32KEY, KEY_WOW64_64KEY, LastInputInfo, OBJECT_TYPES_INFORMATION,
    ObjectTypeInformation, OwnedHandle, OwnedPdhQuery, OwnedRegKey, OwnedServiceHandle,
    PDH_CSTATUS_NEW_DATA, PDH_CSTATUS_VALID_DATA, PDH_FMT_DOUBLE,
    PROCESS_COMMAND_LINE_INFORMATION, PROCESS_DUP_HANDLE, PROCESS_QUERY_LIMITED_INFORMATION,
    PdhFmtCounterValueDouble, PerformanceInformation, ProcessEntry32W, ProcessMemoryCountersEx,
    REG_DWORD, REG_EXPAND_SZ, REG_MULTI_SZ, REG_QWORD, REG_SZ, SC_MANAGER_CONNECT,
    SC_STATUS_PROCESS_INFO, SERVICE_QUERY_STATUS, SERVICE_RUNNING, STATUS_BUFFER_OVERFLOW,
    STATUS_BUFFER_TOO_SMALL, STATUS_INFO_LENGTH_MISMATCH, SYSTEM_EXTENDED_HANDLE_INFORMATION,
    SYSTEM_POOL_TAG_INFORMATION, ServiceStatusProcess, SystemHandleTableEntryInfoEx,
    SystemPowerStatus, TH32CS_SNAPPROCESS, UnicodeString, VOLUME_NAME_NT, WAIT_OBJECT_0,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, CreateToolhelp32Snapshot, DuplicateHandle,
    DwmGetWindowAttribute, EnumWindows, GetCurrentProcess, GetDiskFreeSpaceExW, GetDriveTypeW,
    GetFileType, GetFileVersionInfoSizeW, GetFileVersionInfoW, GetFinalPathNameByHandleW,
    GetLastError, GetLastInputInfo, GetLogicalDrives, GetPerformanceInfo, GetProcessHandleCount,
    GetProcessIoCounters, GetProcessMemoryInfo, GetProcessTimes, GetSystemDirectoryW,
    GetSystemPowerStatus, GetSystemTimes, GetTickCount64, GetWindowThreadProcessId,
    GetWindowsDirectoryW, IsHungAppWindow, IsWindowVisible, LocalFree, NtQueryInformationProcess,
    NtQueryObject, NtQuerySystemInformation, OpenProcess, OpenSCManagerW, OpenServiceW,
    PdhAddEnglishCounterW, PdhCollectQueryData, PdhGetFormattedCounterValue, PdhOpenQueryW,
    PowerGetActiveScheme, PowerReadFriendlyName, Process32FirstW, Process32NextW,
    QueryFullProcessImageNameW, QueryServiceStatusEx, RegEnumKeyExW, RegEnumValueW,
    RegOpenKeyExW, RegQueryValueExW, RtlNtStatusToDosError, VerQueryValueW, WaitForSingleObject,
    from_wide_nul, from_wide_ptr, get_window_ex_style, is_administrator, is_trusted_file, to_wide,
};

const EXTERNAL_OUTPUT_LIMIT: usize = 128 * 1024;
const EVENT_OUTPUT_LIMIT: usize = 1024 * 1024;
const MAX_POOL_BUFFER: usize = 256 * 1024 * 1024;
const MAX_HANDLE_BUFFER: usize = 512 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct NativeProcessEntry {
    pub parent_process_id: i32,
    pub thread_count: i32,
    pub exe_name: String,
}

pub fn read_process_table() -> HashMap<i32, NativeProcessEntry> {
    let mut map = HashMap::new();
    let raw = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    let Some(snap) = OwnedHandle::from_raw(raw) else {
        return map;
    };
    let mut entry = ProcessEntry32W::default();
    if unsafe { Process32FirstW(snap.raw(), &mut entry) } == 0 {
        return map;
    }
    loop {
        let name = strip_exe_suffix(&from_wide_nul(&entry.sz_exe_file)).to_string();
        map.insert(
            entry.th32_process_id as i32,
            NativeProcessEntry {
                parent_process_id: entry.th32_parent_process_id as i32,
                thread_count: entry.cnt_threads as i32,
                exe_name: name,
            },
        );
        entry.dw_size = core::mem::size_of::<ProcessEntry32W>() as u32;
        if unsafe { Process32NextW(snap.raw(), &mut entry) } == 0 {
            break;
        }
    }
    map
}

pub fn try_read_process_identity(pid: i32) -> Option<(String, i64)> {
    if pid <= 0 {
        return None;
    }
    let table = read_process_table();
    let entry = table.get(&pid)?;
    let handle = open_query_process(pid)?;
    let start_ticks = read_process_start_ticks(handle.raw())?;
    Some((entry.exe_name.clone(), start_ticks))
}

pub fn try_read_process_cpu_ticks(pid: i32) -> Option<u64> {
    let handle = open_query_process(pid)?;
    read_process_cpu_ticks(handle.raw())
}

pub fn try_read_image_path(pid: i32) -> String {
    let Some(handle) = open_query_process(pid) else {
        return String::new();
    };
    let mut buf = vec![0u16; 32_768];
    let mut size = buf.len() as u32;
    let ok = unsafe { QueryFullProcessImageNameW(handle.raw(), 0, buf.as_mut_ptr(), &mut size) };
    if ok != 0 {
        let n = (size as usize).min(buf.len());
        from_wide_nul(&buf[..n])
    } else {
        String::new()
    }
}

pub fn try_read_command_line(pid: i32) -> String {
    let Some(handle) = open_query_process(pid) else {
        return String::new();
    };
    let mut required: u32 = 0;
    let _ = unsafe {
        NtQueryInformationProcess(
            handle.raw(),
            PROCESS_COMMAND_LINE_INFORMATION,
            core::ptr::null_mut(),
            0,
            &mut required,
        )
    };
    let min_size = core::mem::size_of::<UnicodeString>() as u32;
    if required <= min_size || required > 1024 * 1024 {
        return String::new();
    }
    let mut buf = vec![0u8; required as usize];
    let status = unsafe {
        NtQueryInformationProcess(
            handle.raw(),
            PROCESS_COMMAND_LINE_INFORMATION,
            buf.as_mut_ptr().cast(),
            required,
            &mut required,
        )
    };
    if status < 0 {
        return String::new();
    }
    let ustr = unsafe { core::ptr::read_unaligned(buf.as_ptr().cast::<UnicodeString>()) };
    if ustr.buffer.is_null() || ustr.length == 0 || (ustr.length & 1) != 0 {
        return String::new();
    }
    let start = ustr.buffer as usize;
    let buf_start = buf.as_ptr() as usize;
    let buf_end = buf_start + buf.len();
    if start < buf_start || (start & 1) != 0 || start.saturating_add(ustr.length as usize) > buf_end {
        return String::new();
    }
    let chars = ustr.length as usize / 2;
    let slice = unsafe { core::slice::from_raw_parts(ustr.buffer, chars) };
    String::from_utf16_lossy(slice)
}

pub async fn scan(
    options: LagCleanerOptions,
    cancel: &CancellationToken,
) -> Result<LagDiagnosticSnapshot> {
    let opts = options.normalize();
    let logical_processors = std::thread::available_parallelism()
        .map(|n| n.get() as i32)
        .unwrap_or(1)
        .max(1);
    let self_pid = std::process::id() as i32;

    let timer = Instant::now();
    let table_start = read_process_table();
    let cpu_start = read_cpu_times()?;
    let proc_start = capture_process_counters(&table_start);
    let baseline_elapsed = timer.elapsed();

    let interval = Duration::from_millis(opts.sample_interval_milliseconds.max(1_000) as u64);
    let sample_count = ((opts.sample_seconds.max(1) as f64 * 1000.0)
        / interval.as_millis().max(1) as f64)
        .ceil()
        .max(1.0) as usize;

    let idle_start = collect_user_idle_obs();
    let pdh_res = collect_pdh(sample_count.min(60), interval, cancel).await?;
    let idle_end = collect_user_idle_obs();
    let (user_idle, idle_cov) = combine_user_idle(idle_start, idle_end);

    let cpu_end = read_cpu_times()?;
    let perf = read_performance()?;
    let table_end = read_process_table();
    let service_roles = read_known_service_process_roles();
    let raw_end = capture_raw_processes(&table_end, &service_roles);
    let elapsed_secs = (timer.elapsed() - baseline_elapsed).as_secs_f64().max(0.1);
    let captured_ticks = now_utc_ticks();
    let captured_at_utc = format_utc_ticks(captured_ticks);

    if cancel.is_cancelled() {
        anyhow::bail!("[operation.timeout] 诊断扫描已取消。");
    }

    let (drives, drives_cov) = collect_drives();
    let (power_plan, power_cov) = collect_power_plan();
    let (pending_reboot, reboot_cov) = collect_pending_reboot();
    let (startup_count, startup_cov) = collect_startup_items();
    let (pool_tags, pool_cov) = collect_kernel_pool_tags();
    let (window_resp, win_cov) = collect_window_responsiveness(&table_end);

    let gpu_task = tokio::task::spawn_blocking(collect_nvidia_gpu);
    let rel_task = tokio::task::spawn_blocking(collect_reliability_events);
    let (gpu, gpu_cov) = gpu_task.await.unwrap_or_else(|e| {
        (
            GpuSnapshot {
                status: MeasurementStatus::Unavailable,
                message: e.to_string(),
                ..GpuSnapshot::default()
            },
            ProbeCoverage {
                probe: "nvidia-gpu".to_string(),
                status: MeasurementStatus::Unavailable,
                message: e.to_string(),
            },
        )
    });
    let (stability, rel_cov) = rel_task.await.unwrap_or_else(|e| {
        (
            StabilityEventSummary {
                window: "最近 24 小时关键事件（检索 7 天）".to_string(),
                ..StabilityEventSummary::default()
            },
            ProbeCoverage {
                probe: "reliability-events".to_string(),
                status: MeasurementStatus::Unavailable,
                message: e.to_string(),
            },
        )
    });

    if cancel.is_cancelled() {
        anyhow::bail!("[operation.timeout] 诊断扫描已取消。");
    }

    // Analyze per-process metrics.
    struct AnalyzedProc {
        public: ProcessSnapshot,
        exe_path: String,
        cmd_line: String,
    }
    let analyzed: Vec<AnalyzedProc> = raw_end
        .into_iter()
        .filter(|r| r.process_id != self_pid)
        .map(|cur| {
            let prev = proc_start.get(&cur.process_id);
            let same = prev.is_some_and(|p| match (p.start_ticks, cur.start_ticks) {
                (Some(a), Some(b)) => (a - b).abs() < 10_000, // < 1ms
                _ => false,
            });
            let cpu_avail = same
                && prev.and_then(|p| p.cpu_ticks).is_some()
                && cur.cpu_ticks.is_some()
                && cur.cpu_ticks.unwrap_or(0) >= prev.and_then(|p| p.cpu_ticks).unwrap_or(0);
            let delta_ticks = if cpu_avail {
                cur.cpu_ticks.unwrap_or(0) - prev.and_then(|p| p.cpu_ticks).unwrap_or(0)
            } else {
                0
            };
            let core_pct = (delta_ticks as f64 / TICKS_PER_SECOND as f64) / elapsed_secs * 100.0;
            let machine_pct = core_pct / f64::from(logical_processors);
            let age_minutes = cur
                .start_ticks
                .map(|t| ((captured_ticks - t) as f64 / TICKS_PER_MINUTE as f64).max(0.0))
                .unwrap_or(0.0);
            let io_avail = same && prev.is_some_and(|p| p.io_available) && cur.io_available;
            let read_bps = if io_avail {
                per_sec(cur.read_bytes, prev.unwrap().read_bytes, elapsed_secs)
            } else {
                0.0
            };
            let write_bps = if io_avail {
                per_sec(cur.write_bytes, prev.unwrap().write_bytes, elapsed_secs)
            } else {
                0.0
            };
            let other_bps = if io_avail {
                per_sec(cur.other_bytes, prev.unwrap().other_bytes, elapsed_secs)
            } else {
                0.0
            };
            let priv_delta = if same {
                saturating_i64_delta(cur.private_bytes, prev.unwrap().private_bytes)
            } else {
                0
            };
            let handle_delta = if same {
                cur.handle_count.saturating_sub(prev.unwrap().handle_count)
            } else {
                0
            };
            let thread_delta = if same {
                cur.thread_count.saturating_sub(prev.unwrap().thread_count)
            } else {
                0
            };
            let role = if !cur.known_role.is_empty() {
                cur.known_role.clone()
            } else if contains_ascii_ci(&cur.name, "NVDisplay.Container") {
                "NVIDIA Display Container".to_string()
            } else {
                String::new()
            };
            let public = ProcessSnapshot {
                process_id: cur.process_id,
                parent_process_id: cur.parent_process_id,
                name: cur.name,
                start_time_utc: cur.start_ticks.map(format_utc_ticks),
                age_minutes,
                cpu_percent_machine: round2(machine_pct),
                cpu_percent_one_core: round2(core_pct),
                private_bytes: cur.private_bytes,
                working_set_bytes: cur.working_set_bytes,
                handle_count: cur.handle_count,
                thread_count: cur.thread_count,
                known_role: role,
                is_mcp_related: false,
                read_bytes_per_second: read_bps,
                write_bytes_per_second: write_bps,
                other_bytes_per_second: other_bps,
                private_bytes_delta: priv_delta,
                handle_count_delta: handle_delta,
                thread_count_delta: thread_delta,
                metrics_complete: same && io_avail && cpu_avail,
            };
            AnalyzedProc {
                public,
                exe_path: cur.exe_path,
                cmd_line: cur.cmd_line,
            }
        })
        .collect();

    let mcp_inputs: Vec<ProcessAnalysisInput> = analyzed
        .iter()
        .map(|a| ProcessAnalysisInput {
            process_id: a.public.process_id,
            parent_process_id: a.public.parent_process_id,
            name: a.public.name.clone(),
            start_time_utc: a.public.start_time_utc.clone(),
            cpu_percent_one_core: a.public.cpu_percent_one_core,
            private_bytes: a.public.private_bytes,
            handle_count: a.public.handle_count,
            executable_path: a.exe_path.clone(),
            command_line: a.cmd_line.clone(),
        })
        .collect();
    let mcp_groups = analyze_mcp(&mcp_inputs, &opts, &captured_at_utc);
    let mcp_ids: HashSet<i32> = mcp_groups
        .iter()
        .flat_map(|g| g.process_ids.iter().copied())
        .collect();
    let public_processes: Vec<ProcessSnapshot> = analyzed
        .into_iter()
        .map(|mut a| {
            a.public.is_mcp_related = mcp_ids.contains(&a.public.process_id);
            a.public
        })
        .collect();

    let process_breakdown = build_process_breakdown(&public_processes);
    let physical_used = perf.physical_total.saturating_sub(perf.physical_available);
    let physical_pct = percent(physical_used, perf.physical_total);
    let commit_pct = percent(perf.commit_total, perf.commit_limit);
    let system_handles = public_processes
        .iter()
        .find(|p| p.process_id == 4)
        .map(|p| p.handle_count.max(0) as u32)
        .unwrap_or(0);

    let mut coverage = vec![
        pdh_res.coverage,
        idle_cov,
        drives_cov,
        power_cov,
        reboot_cov,
        startup_cov,
        gpu_cov,
        rel_cov,
        pool_cov,
        win_cov,
    ];

    let mut system_handle_types = Vec::new();
    let mut system_file_access = Vec::new();
    let mut system_file_attribution = None;
    let mut system_file_path_groups = Vec::new();
    let mut file_system_filters = Vec::new();

    let trigger_count = opts.system_handle_warning_count.min(100_000);
    if system_handles < trigger_count {
        coverage.push(ProbeCoverage {
            probe: "system-handle-types".to_string(),
            status: MeasurementStatus::Available,
            message: format!(
                "PID 4 has {} handles, below the {} high-cost enumeration trigger.",
                format_u64_commas(u64::from(system_handles)),
                format_u64_commas(u64::from(trigger_count))
            ),
        });
    } else {
        match read_system_handle_types(cancel) {
            Ok(ht) => {
                let diff = (ht.enumerated_system_handles as i64 - i64::from(system_handles)).abs();
                let tol = (5_000.0f64).max(f64::from(system_handles) * 0.10) as i64;
                let complete = ht.unmapped_system_handles == 0 && diff <= tol;
                coverage.push(ProbeCoverage {
                    probe: "system-handle-types".to_string(),
                    status: if complete {
                        MeasurementStatus::Available
                    } else {
                        MeasurementStatus::Partial
                    },
                    message: format!(
                        "Enumerated {} PID 4 handles and {} handles system-wide; {} types.",
                        format_u64_commas(ht.enumerated_system_handles),
                        format_u64_commas(ht.enumerated_all_handles),
                        ht.rows.len()
                    ),
                });
                let total_file_handles: u64 = ht.file_access.iter().map(|a| a.handle_count).sum();
                let (attr, groups, _) = sample_pid4_file_handles(
                    total_file_handles,
                    &ht.file_samples,
                    false,
                    cancel,
                );
                let path_status = if attr.requires_administrator
                    || attr.resolved_path_samples < (attr.requested_samples / 2).max(1)
                {
                    MeasurementStatus::Partial
                } else {
                    MeasurementStatus::Available
                };
                coverage.push(ProbeCoverage {
                    probe: "system-file-handle-paths".to_string(),
                    status: path_status,
                    message: attr.summary.clone(),
                });
                system_file_attribution = Some(attr);
                system_file_path_groups = groups;
                system_handle_types = ht.rows;
                system_file_access = ht.file_access;

                let filters = read_file_system_filters(&pool_tags);
                coverage.push(ProbeCoverage {
                    probe: "file-system-filters".to_string(),
                    status: if filters.is_empty() {
                        MeasurementStatus::Unavailable
                    } else {
                        MeasurementStatus::Available
                    },
                    message: format!(
                        "{} registered file-system filter driver(s) inventoried; {} running.",
                        filters.len(),
                        filters.iter().filter(|f| f.running).count()
                    ),
                });
                file_system_filters = filters;
            }
            Err(err) => {
                coverage.push(ProbeCoverage {
                    probe: "system-handle-types".to_string(),
                    status: MeasurementStatus::Unavailable,
                    message: err.to_string(),
                });
            }
        }
    }

    let memory_compression: u64 = public_processes
        .iter()
        .filter(|p| p.name.eq_ignore_ascii_case("Memory Compression"))
        .map(|p| p.working_set_bytes)
        .sum();
    let mut we_flow: Vec<ProcessSnapshot> = public_processes
        .iter()
        .filter(|p| p.name.eq_ignore_ascii_case("WeFlow"))
        .cloned()
        .collect();
    we_flow.sort_by(|a, b| b.cpu_percent_one_core.total_cmp(&a.cpu_percent_one_core));

    let system_context = match (user_idle, startup_count, pending_reboot) {
        (Some((start_s, end_s, input_seen)), Some(startup_n), Some(reboot_flag)) => {
            let idle_secs = start_s.min(end_s);
            let plan_label = power_plan
                .filter(|p| !p.trim().is_empty())
                .unwrap_or_else(|| "未知".to_string());
            Some(SystemContextSnapshot {
                user_idle_seconds: idle_secs,
                is_user_idle: !input_seen && idle_secs >= 60.0,
                active_power_plan: plan_label,
                power_source: read_power_source().to_string(),
                startup_entry_count: startup_n,
                pending_reboot: reboot_flag,
                os_description: "Windows".to_string(),
            })
        }
        _ => None,
    };

    let mut findings = build_base_findings(&BaseFindingInputs {
        options: &opts,
        kernel_paged_bytes: perf.kernel_paged,
        kernel_non_paged_bytes: perf.kernel_non_paged,
        process_count: perf.process_count,
        thread_count: perf.thread_count,
        processes: &public_processes,
        we_flow: &we_flow,
        mcp_groups: &mcp_groups,
        physical_percent: physical_pct,
        commit_percent: commit_pct,
        memory_compression,
        system_handles,
        process_breakdown: &process_breakdown,
        user_idle_confirmed: system_context.as_ref().map(|c| c.is_user_idle),
    });
    findings.extend(build_system_health_findings(
        &opts,
        pdh_res.summary.as_ref(),
        &drives,
        &gpu,
        &stability,
        system_context.as_ref(),
        &public_processes,
        logical_processors,
        &coverage,
    ));
    findings.extend(build_supplemental_findings(
        perf.kernel_total,
        &pool_tags,
        &system_handle_types,
        &system_file_access,
        system_file_attribution.as_ref(),
        &system_file_path_groups,
        &file_system_filters,
        &window_resp,
    ));

    let mut findings: Vec<LagFinding> = findings.into_iter().map(enrich_finding).collect();
    sort_findings(&mut findings);

    let cov_ok = critical_coverage_complete(
        &coverage,
        pdh_res.summary.as_ref(),
        system_context.as_ref(),
    );
    if findings.is_empty() && cov_ok {
        let mut healthy = LagFinding::new(
            LagSeverity::Info,
            "baseline-healthy",
            "当前多阶段采样未发现高风险项",
            "CPU 调度、内存、分页、磁盘、GPU、进程、句柄、内核池与稳定性事件均未越过默认阈值。",
            "保留本次报告作为静置基线，后续扫描可用于增长趋势对比。",
            false,
            "",
        );
        healthy.score = 0;
        findings.push(enrich_finding(healthy));
    } else if !cov_ok && !findings.iter().any(|f| f.code == "diagnostic-coverage-incomplete") {
        findings.push(enrich_finding(build_coverage_incomplete_finding(
            &coverage,
            pdh_res.summary.as_ref(),
            system_context.as_ref(),
        )));
    }

    let recommendations = build_recommendations(&findings, perf.kernel_total, system_handles);
    let total_cpu = pdh_res
        .summary
        .as_ref()
        .map(|s| s.average_cpu_percent)
        .unwrap_or_else(|| calc_total_cpu(cpu_start, cpu_end));

    let mut top_cpu = public_processes.clone();
    top_cpu.sort_by(|a, b| b.cpu_percent_machine.total_cmp(&a.cpu_percent_machine));
    top_cpu.truncate(12);

    let mut top_mem = public_processes.clone();
    top_mem.sort_by(|a, b| b.private_bytes.cmp(&a.private_bytes));
    top_mem.truncate(12);

    let mut top_handles = public_processes.clone();
    top_handles.sort_by(|a, b| b.handle_count.cmp(&a.handle_count));
    top_handles.truncate(12);

    let mut top_threads = public_processes.clone();
    top_threads.sort_by(|a, b| b.thread_count.cmp(&a.thread_count));
    top_threads.truncate(12);

    let mut top_io = public_processes;
    top_io.sort_by(|a, b| {
        (b.read_bytes_per_second + b.write_bytes_per_second)
            .total_cmp(&(a.read_bytes_per_second + a.write_bytes_per_second))
    });
    top_io.truncate(12);

    let uptime_days = (unsafe { GetTickCount64() } as f64) / 86_400_000.0;

    Ok(LagDiagnosticSnapshot {
        captured_at_utc,
        sample_seconds: elapsed_secs,
        logical_processor_count: logical_processors,
        total_cpu_percent: total_cpu,
        physical_total_bytes: perf.physical_total,
        physical_used_bytes: physical_used,
        physical_used_percent: physical_pct,
        commit_total_bytes: perf.commit_total,
        commit_limit_bytes: perf.commit_limit,
        commit_used_percent: commit_pct,
        memory_compression_bytes: memory_compression,
        kernel_paged_bytes: perf.kernel_paged,
        kernel_non_paged_bytes: perf.kernel_non_paged,
        kernel_total_bytes: perf.kernel_total,
        system_handle_count: system_handles,
        total_handle_count: perf.handle_count,
        process_count: perf.process_count,
        thread_count: perf.thread_count,
        uptime_days,
        top_cpu_processes: top_cpu,
        top_memory_processes: top_mem,
        top_handle_processes: top_handles,
        top_thread_processes: top_threads,
        we_flow_processes: we_flow,
        mcp_groups,
        findings,
        recommendations,
        signal_samples: pdh_res.samples,
        signals: pdh_res.summary,
        process_breakdown,
        top_io_processes: top_io,
        drives,
        gpu: Some(gpu),
        stability_events: Some(stability),
        system_context,
        trend: None,
        coverage,
        pool_tags,
        system_handle_types,
        system_file_handle_access: system_file_access,
        system_file_attribution,
        system_file_path_groups,
        file_system_filters,
        file_system_filter_instances: Vec::new(),
        window_responsiveness: window_resp,
    })
}

/// Bounded read-only PID 4 File handle attribution without self-elevation.
/// Attempts `SeDebugPrivilege` on the *current* token only (never launches UAC / external brokers).
pub fn scan_elevated_file_handles(
    file_type_index: u16,
    expected_file_handles: u64,
    maximum_samples: usize,
    cancel: &CancellationToken,
) -> Result<(
    SystemFileHandleAttribution,
    Vec<FileHandlePathGroupSnapshot>,
    Vec<FileSystemFilterInstanceSnapshot>,
    bool,
)> {
    let max_samples = maximum_samples.clamp(1, 512);
    if file_type_index == 0 || expected_file_handles == 0 {
        anyhow::bail!("[validation.failed] 管理员 File 句柄归因参数超出安全边界。");
    }

    let debug_scope = DebugPrivilegeScope::try_enable();
    let ht = read_system_handle_types(cancel)?;
    let total_file_handles = ht
        .rows
        .iter()
        .find(|r| r.object_type_index == file_type_index)
        .map(|r| r.system_handle_count)
        .unwrap_or(0);
    if total_file_handles == 0 {
        anyhow::bail!("[diagnostic.file-handles-unavailable] 当前系统句柄表中未找到 PID 4 File 句柄。");
    }

    let sample_values: Vec<usize> = ht
        .file_samples
        .iter()
        .copied()
        .take(max_samples)
        .collect();
    let (mut attr, path_groups, native_err) =
        sample_pid4_file_handles(total_file_handles, &sample_values, debug_scope.enabled, cancel);
    let filter_instances = if is_administrator() {
        read_fltmc_instances()
    } else {
        Vec::new()
    };
    if native_err == ERROR_ACCESS_DENIED && is_administrator() {
        attr.requires_administrator = false;
        attr.requires_kernel_driver = true;
        attr.native_error_code = native_err as i32;
        attr.summary = format!(
            "当前进程已具备管理员权限（SeDebugPrivilege={}），但 Windows 仍以错误 5 拒绝 PID 4 PROCESS_DUP_HANDLE。现存 System 句柄路径需要可信内核驱动或内核调试器。已枚举 {} 个 minifilter 卷实例。",
            debug_scope.enabled,
            format_u64_commas(filter_instances.len() as u64)
        );
    }
    Ok((attr, path_groups, filter_instances, debug_scope.enabled))
}

struct PerfSnap {
    commit_total: u64,
    commit_limit: u64,
    physical_total: u64,
    physical_available: u64,
    kernel_total: u64,
    kernel_paged: u64,
    kernel_non_paged: u64,
    handle_count: u32,
    process_count: u32,
    thread_count: u32,
}

fn read_performance() -> Result<PerfSnap> {
    let mut info = PerformanceInformation {
        cb: core::mem::size_of::<PerformanceInformation>() as u32,
        ..PerformanceInformation::default()
    };
    let ok = unsafe { GetPerformanceInfo(&mut info, info.cb) };
    if ok == 0 {
        anyhow::bail!("GetPerformanceInfo failed with Win32 {}", unsafe {
            GetLastError()
        });
    }
    let page = info.page_size as u64;
    Ok(PerfSnap {
        commit_total: (info.commit_total as u64).saturating_mul(page),
        commit_limit: (info.commit_limit as u64).saturating_mul(page),
        physical_total: (info.physical_total as u64).saturating_mul(page),
        physical_available: (info.physical_available as u64).saturating_mul(page),
        kernel_total: (info.kernel_total as u64).saturating_mul(page),
        kernel_paged: (info.kernel_paged as u64).saturating_mul(page),
        kernel_non_paged: (info.kernel_non_paged as u64).saturating_mul(page),
        handle_count: info.handle_count,
        process_count: info.process_count,
        thread_count: info.thread_count,
    })
}

fn read_cpu_times() -> Result<(u64, u64, u64)> {
    let (mut idle, mut kernel, mut user) = (FileTime::default(), FileTime::default(), FileTime::default());
    let ok = unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) };
    if ok == 0 {
        anyhow::bail!("GetSystemTimes failed with Win32 {}", unsafe { GetLastError() });
    }
    Ok((idle.to_u64(), kernel.to_u64(), user.to_u64()))
}

fn calc_total_cpu(start: (u64, u64, u64), end: (u64, u64, u64)) -> f64 {
    let idle = end.0.saturating_sub(start.0);
    let kernel = end.1.saturating_sub(start.1);
    let user = end.2.saturating_sub(start.2);
    let total = kernel.saturating_add(user);
    if total == 0 {
        0.0
    } else {
        round2((total.saturating_sub(idle.min(total)) as f64) * 100.0 / total as f64)
    }
}

fn read_power_source() -> &'static str {
    let mut status = SystemPowerStatus::default();
    if unsafe { GetSystemPowerStatus(&mut status) } == 0 {
        return "未知";
    }
    match status.ac_line_status {
        0 => "电池",
        1 => "交流电",
        _ => "未知",
    }
}

fn collect_power_plan() -> (Option<String>, ProbeCoverage) {
    let mut guid_ptr: *mut Guid = core::ptr::null_mut();
    let status = unsafe { PowerGetActiveScheme(core::ptr::null_mut(), &mut guid_ptr) };
    if status != ERROR_SUCCESS || guid_ptr.is_null() {
        return (
            None,
            ProbeCoverage {
                probe: "power-plan".to_string(),
                status: MeasurementStatus::Unavailable,
                message: format!("PowerGetActiveScheme failed with 0x{status:08x}."),
            },
        );
    }
    let guid = unsafe { *guid_ptr };
    unsafe {
        let _ = LocalFree(guid_ptr.cast());
    }
    let mut size: u32 = 0;
    let st = unsafe {
        PowerReadFriendlyName(
            core::ptr::null_mut(),
            &guid,
            core::ptr::null(),
            core::ptr::null(),
            core::ptr::null_mut(),
            &mut size,
        )
    };
    let name = if (st == ERROR_SUCCESS || st == ERROR_MORE_DATA) && size > 0 && size <= 64 * 1024 {
        let mut buf = vec![0u8; size as usize];
        let st2 = unsafe {
            PowerReadFriendlyName(
                core::ptr::null_mut(),
                &guid,
                core::ptr::null(),
                core::ptr::null(),
                buf.as_mut_ptr(),
                &mut size,
            )
        };
        if st2 == ERROR_SUCCESS {
            let u16s: Vec<u16> = buf[..(size as usize).min(buf.len())]
                .chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .collect();
            from_wide_nul(&u16s).trim().to_string()
        } else {
            String::new()
        }
    } else {
        String::new()
    };
    let label = if name.is_empty() {
        guid.format_hyphenated()
    } else {
        name.clone()
    };
    (
        Some(label),
        ProbeCoverage {
            probe: "power-plan".to_string(),
            status: if name.is_empty() {
                MeasurementStatus::Partial
            } else {
                MeasurementStatus::Available
            },
            message: if name.is_empty() {
                "Active power scheme GUID read; friendly name unavailable.".to_string()
            } else {
                "Active power scheme GUID and friendly name read.".to_string()
            },
        },
    )
}

fn open_query_process(pid: i32) -> Option<OwnedHandle> {
    if pid <= 0 {
        return None;
    }
    let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid as u32) };
    OwnedHandle::from_raw(h)
}

fn read_process_start_ticks(handle: Handle) -> Option<i64> {
    let (mut c, mut e, mut k, mut u) = (
        FileTime::default(),
        FileTime::default(),
        FileTime::default(),
        FileTime::default(),
    );
    if unsafe { GetProcessTimes(handle, &mut c, &mut e, &mut k, &mut u) } == 0 {
        return None;
    }
    Some(c.to_dotnet_utc_ticks())
}

fn read_process_cpu_ticks(handle: Handle) -> Option<u64> {
    let (mut c, mut e, mut k, mut u) = (
        FileTime::default(),
        FileTime::default(),
        FileTime::default(),
        FileTime::default(),
    );
    if unsafe { GetProcessTimes(handle, &mut c, &mut e, &mut k, &mut u) } == 0 {
        return None;
    }
    Some(k.to_u64().saturating_add(u.to_u64()))
}

struct ProcCounterSample {
    start_ticks: Option<i64>,
    cpu_ticks: Option<u64>,
    private_bytes: u64,
    handle_count: i32,
    thread_count: i32,
    read_bytes: u64,
    write_bytes: u64,
    other_bytes: u64,
    io_available: bool,
}

fn capture_process_counters(table: &HashMap<i32, NativeProcessEntry>) -> HashMap<i32, ProcCounterSample> {
    let mut out = HashMap::with_capacity(table.len());
    for (&pid, entry) in table {
        let Some(h) = open_query_process(pid) else {
            continue;
        };
        let (priv_b, _) = read_process_memory(h.raw());
        let (rb, wb, ob, io_ok) = read_process_io(h.raw());
        out.insert(
            pid,
            ProcCounterSample {
                start_ticks: read_process_start_ticks(h.raw()),
                cpu_ticks: read_process_cpu_ticks(h.raw()),
                private_bytes: priv_b,
                handle_count: read_process_handles(h.raw()),
                thread_count: entry.thread_count,
                read_bytes: rb,
                write_bytes: wb,
                other_bytes: ob,
                io_available: io_ok,
            },
        );
    }
    out
}

struct RawProc {
    process_id: i32,
    parent_process_id: i32,
    name: String,
    start_ticks: Option<i64>,
    cpu_ticks: Option<u64>,
    private_bytes: u64,
    working_set_bytes: u64,
    handle_count: i32,
    thread_count: i32,
    read_bytes: u64,
    write_bytes: u64,
    other_bytes: u64,
    io_available: bool,
    known_role: String,
    exe_path: String,
    cmd_line: String,
}

fn capture_raw_processes(
    table: &HashMap<i32, NativeProcessEntry>,
    service_roles: &HashMap<i32, String>,
) -> Vec<RawProc> {
    let mut out = Vec::with_capacity(table.len());
    for (&pid, entry) in table {
        if pid == 0 {
            continue;
        }
        let handle = open_query_process(pid);
        let (start_ticks, cpu_ticks, priv_b, ws_b, handles, rb, wb, ob, io_ok) =
            if let Some(ref h) = handle {
                let (p, w) = read_process_memory(h.raw());
                let (r, wr, o, io) = read_process_io(h.raw());
                (
                    read_process_start_ticks(h.raw()),
                    read_process_cpu_ticks(h.raw()),
                    p,
                    w,
                    read_process_handles(h.raw()),
                    r,
                    wr,
                    o,
                    io,
                )
            } else {
                (None, None, 0, 0, 0, 0, 0, 0, false)
            };
        let inspect = needs_identity(&entry.exe_name);
        out.push(RawProc {
            process_id: pid,
            parent_process_id: entry.parent_process_id,
            name: entry.exe_name.clone(),
            start_ticks,
            cpu_ticks,
            private_bytes: priv_b,
            working_set_bytes: ws_b,
            handle_count: handles,
            thread_count: entry.thread_count,
            read_bytes: rb,
            write_bytes: wb,
            other_bytes: ob,
            io_available: io_ok,
            known_role: service_roles.get(&pid).cloned().unwrap_or_default(),
            exe_path: if inspect {
                try_read_image_path(pid)
            } else {
                String::new()
            },
            cmd_line: if inspect {
                try_read_command_line(pid)
            } else {
                String::new()
            },
        });
    }
    out
}

fn read_process_memory(handle: Handle) -> (u64, u64) {
    let mut mem = ProcessMemoryCountersEx {
        cb: core::mem::size_of::<ProcessMemoryCountersEx>() as u32,
        ..ProcessMemoryCountersEx::default()
    };
    if unsafe { GetProcessMemoryInfo(handle, &mut mem, mem.cb) } != 0 {
        (mem.private_usage as u64, mem.working_set_size as u64)
    } else {
        (0, 0)
    }
}

fn read_process_handles(handle: Handle) -> i32 {
    let mut count: u32 = 0;
    if unsafe { GetProcessHandleCount(handle, &mut count) } != 0 {
        count as i32
    } else {
        0
    }
}

fn read_process_io(handle: Handle) -> (u64, u64, u64, bool) {
    let mut io = IoCounters::default();
    if unsafe { GetProcessIoCounters(handle, &mut io) } != 0 {
        (
            io.read_transfer_count,
            io.write_transfer_count,
            io.other_transfer_count,
            true,
        )
    } else {
        (0, 0, 0, false)
    }
}

fn read_known_service_process_roles() -> HashMap<i32, String> {
    let mut roles = HashMap::new();
    let scm_raw = unsafe { OpenSCManagerW(core::ptr::null(), core::ptr::null(), SC_MANAGER_CONNECT) };
    let Some(scm) = OwnedServiceHandle::from_raw(scm_raw) else {
        return roles;
    };
    for (svc_name, role) in [
        ("TermService", "Remote Desktop Services"),
        ("DoSvc", "Delivery Optimization"),
        ("NVDisplay.ContainerLocalSystem", "NVIDIA Display Container"),
    ] {
        let name_w = to_wide(svc_name);
        let svc_raw = unsafe { OpenServiceW(scm.raw(), name_w.as_ptr(), SERVICE_QUERY_STATUS) };
        let Some(svc) = OwnedServiceHandle::from_raw(svc_raw) else {
            continue;
        };
        let mut status = ServiceStatusProcess::default();
        let mut needed: u32 = 0;
        let ok = unsafe {
            QueryServiceStatusEx(
                svc.raw(),
                SC_STATUS_PROCESS_INFO,
                (&mut status as *mut ServiceStatusProcess).cast(),
                core::mem::size_of::<ServiceStatusProcess>() as u32,
                &mut needed,
            )
        };
        if ok != 0 && status.dw_process_id > 0 {
            roles.insert(status.dw_process_id as i32, role.to_string());
        }
    }
    roles
}

fn needs_identity(name: &str) -> bool {
    let stem = strip_exe_suffix(name);
    contains_ascii_ci(stem, "python")
        || contains_ascii_ci(stem, "mcp")
        || stem.eq_ignore_ascii_case("uv")
        || stem.eq_ignore_ascii_case("uvx")
        || stem.eq_ignore_ascii_case("node")
        || contains_ascii_ci(stem, "NVDisplay.Container")
        || stem.eq_ignore_ascii_case("WeFlow")
}

struct PdhResult {
    samples: Vec<SystemSignalSample>,
    summary: Option<SystemSignalSummary>,
    coverage: ProbeCoverage,
}

async fn collect_pdh(
    requested: usize,
    interval: Duration,
    cancel: &CancellationToken,
) -> Result<PdhResult> {
    struct CounterDef {
        id: &'static str,
        scale: f64,
        paths: &'static [&'static str],
    }
    const DEFS: &[CounterDef] = &[
        CounterDef {
            id: "cpu.total",
            scale: 1.0,
            paths: &[
                r"\Processor Information(_Total)\% Processor Time",
                r"\Processor(_Total)\% Processor Time",
            ],
        },
        CounterDef {
            id: "cpu.processor-queue",
            scale: 1.0,
            paths: &[r"\System\Processor Queue Length"],
        },
        CounterDef {
            id: "cpu.context-switches",
            scale: 1.0,
            paths: &[r"\System\Context Switches/sec"],
        },
        CounterDef {
            id: "cpu.dpc-time",
            scale: 1.0,
            paths: &[
                r"\Processor Information(_Total)\% DPC Time",
                r"\Processor(_Total)\% DPC Time",
            ],
        },
        CounterDef {
            id: "cpu.interrupt-time",
            scale: 1.0,
            paths: &[
                r"\Processor Information(_Total)\% Interrupt Time",
                r"\Processor(_Total)\% Interrupt Time",
            ],
        },
        CounterDef {
            id: "memory.pages-input",
            scale: 1.0,
            paths: &[r"\Memory\Pages Input/sec"],
        },
        CounterDef {
            id: "memory.page-reads",
            scale: 1.0,
            paths: &[r"\Memory\Page Reads/sec"],
        },
        CounterDef {
            id: "disk.busy",
            scale: 1.0,
            paths: &[r"\PhysicalDisk(_Total)\% Disk Time"],
        },
        CounterDef {
            id: "disk.transfer-latency",
            scale: 1_000.0,
            paths: &[r"\PhysicalDisk(_Total)\Avg. Disk sec/Transfer"],
        },
        CounterDef {
            id: "disk.queue",
            scale: 1.0,
            paths: &[r"\PhysicalDisk(_Total)\Current Disk Queue Length"],
        },
        CounterDef {
            id: "disk.throughput",
            scale: 1.0,
            paths: &[r"\PhysicalDisk(_Total)\Disk Bytes/sec"],
        },
    ];

    let query = {
    let mut q_raw: Handle = core::ptr::null_mut();
    let st = unsafe { PdhOpenQueryW(core::ptr::null(), 0, &mut q_raw) };
    if st != 0 || q_raw.is_null() {
        return Ok(PdhResult {
            samples: Vec::new(),
            summary: None,
            coverage: ProbeCoverage {
                probe: "pdh".to_string(),
                status: MeasurementStatus::Unavailable,
                message: format!("PdhOpenQueryW failed with 0x{st:08x}."),
            },
        });
    }
    OwnedPdhQuery(q_raw)
    };
    let mut active: Vec<(&'static str, f64, usize, Vec<f64>)> = Vec::new();
    let mut unavailable = Vec::new();
    for def in DEFS {
        let mut handle: Handle = core::ptr::null_mut();
        let mut last_st = 0u32;
        for path in def.paths {
            let w = to_wide(path);
            last_st = unsafe { PdhAddEnglishCounterW(query.raw(), w.as_ptr(), 0, &mut handle) };
            if last_st == 0 && !handle.is_null() {
                break;
            }
        }
        if handle.is_null() {
            unavailable.push(format!("{} (0x{last_st:08x})", def.id));
        } else {
            active.push((def.id, def.scale, handle as usize, Vec::new()));
        }
    }
    if active.is_empty() {
        return Ok(PdhResult {
            samples: Vec::new(),
            summary: None,
            coverage: ProbeCoverage {
                probe: "pdh".to_string(),
                status: MeasurementStatus::Unavailable,
                message: format!("No PDH counters available: {}", unavailable.join(", ")),
            },
        });
    }
    let base_st = unsafe { PdhCollectQueryData(query.raw()) };
    if base_st != 0 {
        return Ok(PdhResult {
            samples: Vec::new(),
            summary: None,
            coverage: ProbeCoverage {
                probe: "pdh".to_string(),
                status: MeasurementStatus::Unavailable,
                message: format!("Initial PdhCollectQueryData failed with 0x{base_st:08x}."),
            },
        });
    }

    let mut aligned: Vec<SystemSignalSample> = Vec::with_capacity(requested);
    let mut completed = 0usize;
    for _ in 0..requested {
        tokio::select! {
            _ = cancel.cancelled() => anyhow::bail!("[operation.timeout] 扫描已取消。"),
            _ = tokio::time::sleep(interval) => {}
        }
        if unsafe { PdhCollectQueryData(query.raw()) } != 0 {
            continue;
        }
        completed += 1;
        let mut vals: HashMap<&'static str, f64> = HashMap::with_capacity(active.len());
        for (id, scale, handle_addr, hist) in &mut active {
            let mut val = PdhFmtCounterValueDouble::default();
            let mut ctype: u32 = 0;
            let s = unsafe {
                PdhGetFormattedCounterValue(*handle_addr as Handle, PDH_FMT_DOUBLE, &mut ctype, &mut val)
            };
            if s == 0
                && (val.c_status == PDH_CSTATUS_VALID_DATA || val.c_status == PDH_CSTATUS_NEW_DATA)
                && val.double_value.is_finite()
            {
                let scaled = val.double_value * *scale;
                hist.push(scaled);
                vals.insert(*id, scaled);
            }
        }
        if DEFS.iter().all(|d| vals.contains_key(d.id)) {
            aligned.push(SystemSignalSample {
                captured_at_utc: now_rfc3339(),
                total_cpu_percent: vals["cpu.total"],
                processor_queue_length: vals["cpu.processor-queue"],
                context_switches_per_second: vals["cpu.context-switches"],
                dpc_percent: vals["cpu.dpc-time"],
                interrupt_percent: vals["cpu.interrupt-time"],
                pages_input_per_second: vals["memory.pages-input"],
                page_reads_per_second: vals["memory.page-reads"],
                disk_busy_percent: vals["disk.busy"],
                disk_latency_milliseconds: vals["disk.transfer-latency"],
                disk_queue_length: vals["disk.queue"],
                disk_bytes_per_second: vals["disk.throughput"],
            });
        }
    }

    let summary = summarize_system_signals(&aligned);

    let complete = unavailable.is_empty() && completed == requested && summary.is_some();
    let msg = format!(
        "{}/{} complete aligned samples; {}/{} intervals completed.{}",
        aligned.len(),
        requested,
        completed,
        requested,
        if unavailable.is_empty() {
            String::new()
        } else {
            format!(" Unavailable: {}.", unavailable.join(", "))
        }
    );
    Ok(PdhResult {
        samples: aligned,
        summary,
        coverage: ProbeCoverage {
            probe: "pdh".to_string(),
            status: if complete {
                MeasurementStatus::Available
            } else {
                MeasurementStatus::Partial
            },
            message: msg,
        },
    })
}

fn collect_user_idle_obs() -> Option<(f64, u32)> {
    let mut info = LastInputInfo {
        cb_size: core::mem::size_of::<LastInputInfo>() as u32,
        dw_time: 0,
    };
    if unsafe { GetLastInputInfo(&mut info) } == 0 {
        return None;
    }
    let now_tick = unsafe { GetTickCount64() } as u32;
    let idle_ms = now_tick.wrapping_sub(info.dw_time);
    Some((idle_ms as f64 / 1000.0, info.dw_time))
}

fn combine_user_idle(
    start: Option<(f64, u32)>,
    end: Option<(f64, u32)>,
) -> (Option<(f64, f64, bool)>, ProbeCoverage) {
    match (start, end) {
        (Some((s_sec, s_tick)), Some((e_sec, e_tick))) => {
            let input_seen = s_tick != e_tick;
            (
                Some((s_sec, e_sec, input_seen)),
                ProbeCoverage {
                    probe: "user-idle".to_string(),
                    status: MeasurementStatus::Available,
                    message: format!(
                        "Input observed={input_seen}; start idle {s_sec:.1}s; end idle {e_sec:.1}s."
                    ),
                },
            )
        }
        _ => (
            None,
            ProbeCoverage {
                probe: "user-idle".to_string(),
                status: MeasurementStatus::Unavailable,
                message: "GetLastInputInfo unavailable.".to_string(),
            },
        ),
    }
}

fn collect_drives() -> (Vec<DriveSnapshot>, ProbeCoverage) {
    let mask = unsafe { GetLogicalDrives() };
    let sys_dir = system_directory();
    let sys_root = normalize_drive_root(&sys_dir);
    let mut drives = Vec::new();
    for bit in 0..26u32 {
        if (mask & (1 << bit)) == 0 {
            continue;
        }
        let letter = (b'A' + bit as u8) as char;
        let root = format!("{letter}:\\");
        let w = to_wide(&root);
        if unsafe { GetDriveTypeW(w.as_ptr()) } != DRIVE_FIXED {
            continue;
        }
        let (mut avail, mut total, mut free) = (0u64, 0u64, 0u64);
        if unsafe { GetDiskFreeSpaceExW(w.as_ptr(), &mut avail, &mut total, &mut free) } == 0 {
            continue;
        }
        drives.push(DriveSnapshot {
            is_system_drive: root.to_ascii_uppercase() == sys_root,
            free_percent: if total == 0 {
                0.0
            } else {
                round2(avail as f64 * 100.0 / total as f64)
            },
            name: root,
            drive_type: "Fixed".to_string(),
            total_bytes: total,
            free_bytes: avail,
        });
    }
    let status = if drives.is_empty() {
        MeasurementStatus::Unavailable
    } else {
        MeasurementStatus::Available
    };
    let msg = format!("{} fixed drive(s) read.", drives.len());
    (
        drives,
        ProbeCoverage {
            probe: "drive-space".to_string(),
            status,
            message: msg,
        },
    )
}

fn collect_pending_reboot() -> (Option<bool>, ProbeCoverage) {
    const ERROR_FILE_NOT_FOUND: u32 = 2;
    let mut pending = false;
    let mut checks = 0u32;
    let mut failures = 0u32;
    for sub in [
        r"SOFTWARE\Microsoft\Windows\CurrentVersion\Component Based Servicing\RebootPending",
        r"SOFTWARE\Microsoft\Windows\CurrentVersion\WindowsUpdate\Auto Update\RebootRequired",
    ] {
        match reg_open_read_status(HKEY_LOCAL_MACHINE, sub, KEY_WOW64_64KEY) {
            Ok(_) => {
                checks += 1;
                pending = true;
            }
            Err(ERROR_FILE_NOT_FOUND) => checks += 1,
            Err(_) => failures += 1,
        }
    }
    match reg_open_read_status(
        HKEY_LOCAL_MACHINE,
        r"SYSTEM\CurrentControlSet\Control\Session Manager",
        KEY_WOW64_64KEY,
    ) {
        Ok(key) => {
            checks += 1;
            if reg_has_non_empty_value(key.raw(), "PendingFileRenameOperations") {
                pending = true;
            }
        }
        Err(ERROR_FILE_NOT_FOUND) => checks += 1,
        Err(_) => failures += 1,
    }
    match reg_open_read_status(
        HKEY_LOCAL_MACHINE,
        r"SOFTWARE\Microsoft\Updates",
        KEY_WOW64_64KEY,
    ) {
        Ok(key) => {
            checks += 1;
            if reg_read_dword_or_int(key.raw(), "UpdateExeVolatile").is_some_and(|v| v != 0) {
                pending = true;
            }
        }
        Err(ERROR_FILE_NOT_FOUND) => checks += 1,
        Err(_) => failures += 1,
    }
    let status = if failures == 0 {
        MeasurementStatus::Available
    } else if checks > 0 {
        MeasurementStatus::Partial
    } else {
        MeasurementStatus::Unavailable
    };
    (
        (status != MeasurementStatus::Unavailable).then_some(pending),
        ProbeCoverage {
            probe: "pending-reboot".to_string(),
            status,
            message: format!("{checks} registry checks completed; {failures} failed."),
        },
    )
}

fn collect_startup_items() -> (Option<i32>, ProbeCoverage) {
    const ERROR_FILE_NOT_FOUND: u32 = 2;
    let mut total = 0i32;
    let mut checks = 0u32;
    let mut failures = 0u32;
    for view in [KEY_WOW64_64KEY, KEY_WOW64_32KEY] {
        for sub in [
            r"SOFTWARE\Microsoft\Windows\CurrentVersion\Run",
            r"SOFTWARE\Microsoft\Windows\CurrentVersion\RunOnce",
        ] {
            match reg_open_read_status(HKEY_LOCAL_MACHINE, sub, view) {
                Ok(k) => {
                    checks += 1;
                    total += reg_value_count(k.raw()) as i32;
                }
                Err(ERROR_FILE_NOT_FOUND) => checks += 1,
                Err(_) => failures += 1,
            }
        }
    }
    for sub in [
        r"SOFTWARE\Microsoft\Windows\CurrentVersion\Run",
        r"SOFTWARE\Microsoft\Windows\CurrentVersion\RunOnce",
    ] {
        match reg_open_read_status(HKEY_CURRENT_USER, sub, 0) {
            Ok(k) => {
                checks += 1;
                total += reg_value_count(k.raw()) as i32;
            }
            Err(ERROR_FILE_NOT_FOUND) => checks += 1,
            Err(_) => failures += 1,
        }
    }
    if let Ok(appdata) = std::env::var("APPDATA") {
        let dir = PathBuf::from(appdata).join(r"Microsoft\Windows\Start Menu\Programs\Startup");
        match count_dir_entries_checked(&dir) {
            Ok(n) => {
                checks += 1;
                total += n as i32;
            }
            Err(_) => failures += 1,
        }
    }
    if let Ok(program_data) = std::env::var("ProgramData") {
        let dir =
            PathBuf::from(program_data).join(r"Microsoft\Windows\Start Menu\Programs\Startup");
        match count_dir_entries_checked(&dir) {
            Ok(n) => {
                checks += 1;
                total += n as i32;
            }
            Err(_) => failures += 1,
        }
    }
    let status = if failures == 0 {
        MeasurementStatus::Available
    } else if checks > 0 {
        MeasurementStatus::Partial
    } else {
        MeasurementStatus::Unavailable
    };
    (
        (status != MeasurementStatus::Unavailable).then_some(total),
        ProbeCoverage {
            probe: "startup-items".to_string(),
            status,
            message: format!("{checks} startup sources read; {failures} failed."),
        },
    )
}

fn collect_kernel_pool_tags() -> (Vec<PoolTagSnapshot>, ProbeCoverage) {
    let mut buf_size = 1024 * 1024usize;
    while buf_size <= MAX_POOL_BUFFER {
        let mut buf = vec![0u8; buf_size];
        let mut needed: u32 = 0;
        let status = unsafe {
            NtQuerySystemInformation(
                SYSTEM_POOL_TAG_INFORMATION,
                buf.as_mut_ptr().cast(),
                buf_size as u32,
                &mut needed,
            )
        };
        if status == STATUS_INFO_LENGTH_MISMATCH {
            if buf_size == MAX_POOL_BUFFER {
                break;
            }
            buf_size = (buf_size * 2)
                .max(needed as usize + 64 * 1024)
                .min(MAX_POOL_BUFFER);
            continue;
        }
        if status < 0 {
            let dos = unsafe { RtlNtStatusToDosError(status) };
            return (
                Vec::new(),
                ProbeCoverage {
                    probe: "kernel-pool-tags".to_string(),
                    status: MeasurementStatus::Unavailable,
                    message: format!("NTSTATUS 0x{:08x} (Win32 {dos}).", status as u32),
                },
            );
        }
        if buf.len() < 4 {
            break;
        }
        let count = u32::from_ne_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
        let ptr_size = core::mem::size_of::<usize>();
        let first_offset: usize = if ptr_size == 8 { 8 } else { 4 };
        let entry_size = if ptr_size == 8 { 40 } else { 28 };
        let req = first_offset.saturating_add(count.saturating_mul(entry_size));
        if req > buf.len() {
            return (
                Vec::new(),
                ProbeCoverage {
                    probe: "kernel-pool-tags".to_string(),
                    status: MeasurementStatus::Unavailable,
                    message: "Pool tag buffer truncated.".to_string(),
                },
            );
        }
        let mut tags = Vec::with_capacity(count.min(4096));
        for i in 0..count {
            let off = first_offset + i * entry_size;
            let tag_bytes = &buf[off..off + 4];
            let tag = if tag_bytes.iter().all(|&b| (0x20..=0x7E).contains(&b)) {
                String::from_utf8_lossy(tag_bytes).into_owned()
            } else {
                crate::crypto_util::to_hex_upper(tag_bytes)
            };
            let paged_allocs = u32::from_ne_bytes(buf[off + 4..off + 8].try_into().unwrap());
            let paged_frees = u32::from_ne_bytes(buf[off + 8..off + 12].try_into().unwrap());
            let (paged_bytes, np_allocs, np_frees, np_bytes) = if ptr_size == 8 {
                let pb = u64::from_ne_bytes(buf[off + 16..off + 24].try_into().unwrap());
                let na = u32::from_ne_bytes(buf[off + 24..off + 28].try_into().unwrap());
                let nf = u32::from_ne_bytes(buf[off + 28..off + 32].try_into().unwrap());
                let nb = u64::from_ne_bytes(buf[off + 32..off + 40].try_into().unwrap());
                (pb, na, nf, nb)
            } else {
                let pb = u32::from_ne_bytes(buf[off + 12..off + 16].try_into().unwrap()) as u64;
                let na = u32::from_ne_bytes(buf[off + 16..off + 20].try_into().unwrap());
                let nf = u32::from_ne_bytes(buf[off + 20..off + 24].try_into().unwrap());
                let nb = u32::from_ne_bytes(buf[off + 24..off + 28].try_into().unwrap()) as u64;
                (pb, na, nf, nb)
            };
            tags.push(PoolTagSnapshot {
                tag,
                paged_bytes,
                non_paged_bytes: np_bytes,
                total_bytes: paged_bytes.saturating_add(np_bytes),
                paged_outstanding_allocations: paged_allocs.saturating_sub(paged_frees),
                non_paged_outstanding_allocations: np_allocs.saturating_sub(np_frees),
            });
        }
        tags.sort_by(|a, b| b.total_bytes.cmp(&a.total_bytes).then_with(|| a.tag.cmp(&b.tag)));
        tags.truncate(32);
        let msg = format!("{} kernel pool tag row(s) read.", tags.len());
        return (
            tags,
            ProbeCoverage {
                probe: "kernel-pool-tags".to_string(),
                status: MeasurementStatus::Available,
                message: msg,
            },
        );
    }
    (
        Vec::new(),
        ProbeCoverage {
            probe: "kernel-pool-tags".to_string(),
            status: MeasurementStatus::Unavailable,
            message: "Pool tag buffer exceeded safety limit.".to_string(),
        },
    )
}

fn collect_window_responsiveness(
    table: &HashMap<i32, NativeProcessEntry>,
) -> (Vec<WindowResponsivenessSnapshot>, ProbeCoverage) {
    struct Ctx {
        counts: HashMap<i32, (i32, i32)>,
    }
    unsafe extern "system" fn callback(hwnd: Handle, lparam: isize) -> i32 {
        unsafe {
            if IsWindowVisible(hwnd) == 0 {
                return 1;
            }
            let ex = get_window_ex_style(hwnd);
            if (ex & (WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE)) != 0 {
                return 1;
            }
            let mut cloaked: i32 = 0;
            let dwm_res = DwmGetWindowAttribute(
                hwnd,
                DWMWA_CLOAKED,
                (&mut cloaked as *mut i32).cast(),
                core::mem::size_of::<i32>() as u32,
            );
            if dwm_res == 0 && cloaked != 0 {
                return 1;
            }
            let mut pid: u32 = 0;
            let _ = GetWindowThreadProcessId(hwnd, &mut pid);
            if pid == 0 {
                return 1;
            }
            let ctx = &mut *(lparam as *mut Ctx);
            let entry = ctx.counts.entry(pid as i32).or_insert((0, 0));
            entry.0 += 1;
            if IsHungAppWindow(hwnd) != 0 {
                entry.1 += 1;
            }
        }
        1
    }

    let mut ctx = Ctx {
        counts: HashMap::new(),
    };
    unsafe {
        let _ = EnumWindows(callback, (&mut ctx as *mut Ctx) as isize);
    }
    let mut rows: Vec<WindowResponsivenessSnapshot> = ctx
        .counts
        .into_iter()
        .map(|(pid, (visible, hung))| WindowResponsivenessSnapshot {
            process_id: pid,
            process_name: table
                .get(&pid)
                .map(|e| e.exe_name.clone())
                .unwrap_or_else(|| "unknown".to_string()),
            visible_window_count: visible,
            hung_window_count: hung,
        })
        .collect();
    rows.sort_by(|a, b| {
        b.hung_window_count
            .cmp(&a.hung_window_count)
            .then_with(|| b.visible_window_count.cmp(&a.visible_window_count))
            .then_with(|| a.process_name.to_lowercase().cmp(&b.process_name.to_lowercase()))
    });
    let total_vis: i32 = rows.iter().map(|r| r.visible_window_count).sum();
    let total_hung: i32 = rows.iter().map(|r| r.hung_window_count).sum();
    (
        rows,
        ProbeCoverage {
            probe: "window-responsiveness".to_string(),
            status: MeasurementStatus::Available,
            message: format!("{total_vis} visible user-facing window(s) checked; {total_hung} hung."),
        },
    )
}

fn collect_nvidia_gpu() -> (GpuSnapshot, ProbeCoverage) {
    let mut candidates = vec![PathBuf::from(system_directory()).join("nvidia-smi.exe")];
    for var in ["ProgramFiles", "ProgramW6432"] {
        if let Ok(root) = std::env::var(var)
            && !root.trim().is_empty()
        {
            candidates.push(PathBuf::from(root).join(r"NVIDIA Corporation\NVSMI\nvidia-smi.exe"));
        }
    }
    let Some(exe) = candidates.into_iter().find(|p| is_trusted_file(p)) else {
        return (
            GpuSnapshot {
                status: MeasurementStatus::Unavailable,
                message: "nvidia-smi.exe was not found in trusted locations.".to_string(),
                ..GpuSnapshot::default()
            },
            ProbeCoverage {
                probe: "nvidia-gpu".to_string(),
                status: MeasurementStatus::Unavailable,
                message: "nvidia-smi.exe not found.".to_string(),
            },
        );
    };
    let args = [
        "--query-gpu=index,name,uuid,driver_version,utilization.gpu,utilization.memory,memory.total,memory.used,temperature.gpu",
        "--format=csv,noheader,nounits",
    ];
    match run_trusted_command(&exe, &args, Duration::from_secs(10), EXTERNAL_OUTPUT_LIMIT) {
        Ok((0, stdout, _, trunc)) => {
            let (rows, rejected) = parse_nvidia_smi_csv(&stdout);
            if rows.is_empty() {
                return (
                    GpuSnapshot {
                        status: MeasurementStatus::Unavailable,
                        message: "No NVIDIA GPU rows returned.".to_string(),
                        ..GpuSnapshot::default()
                    },
                    ProbeCoverage {
                        probe: "nvidia-gpu".to_string(),
                        status: MeasurementStatus::Unavailable,
                        message: format!("0 NVIDIA GPU rows parsed; {rejected} rejected."),
                    },
                );
            }
            let mut names = Vec::new();
            let mut drivers = Vec::new();
            let mut util = 0.0f64;
            let mut temp = 0.0f64;
            let mut used_mib = 0u64;
            let mut total_mib = 0u64;
            for row in &rows {
                if !names.contains(&row.name) {
                    names.push(row.name.clone());
                }
                if !drivers.contains(&row.driver_version) {
                    drivers.push(row.driver_version.clone());
                }
                util = util.max(row.gpu_utilization_percent.unwrap_or(0.0));
                total_mib = total_mib.saturating_add(row.memory_total_mib.unwrap_or(0));
                used_mib = used_mib.saturating_add(row.memory_used_mib.unwrap_or(0));
                temp = temp.max(row.temperature_celsius.unwrap_or(0.0));
            }
            let complete = rejected == 0 && !trunc;
            (
                GpuSnapshot {
                    status: MeasurementStatus::Available,
                    adapter: names.join("；"),
                    utilization_percent: util,
                    dedicated_memory_used_bytes: used_mib.saturating_mul(1024 * 1024),
                    dedicated_memory_total_bytes: total_mib.saturating_mul(1024 * 1024),
                    temperature_celsius: temp,
                    message: format!("驱动 {}", drivers.join(", ")),
                },
                ProbeCoverage {
                    probe: "nvidia-gpu".to_string(),
                    status: if complete {
                        MeasurementStatus::Available
                    } else {
                        MeasurementStatus::Partial
                    },
                    message: format!("{} NVIDIA GPU row(s) parsed; {rejected} rejected.", rows.len()),
                },
            )
        }
        Ok((code, _, stderr, _)) => (
            GpuSnapshot {
                status: MeasurementStatus::Unavailable,
                message: format!("nvidia-smi exited with {code}: {}", stderr.trim()),
                ..GpuSnapshot::default()
            },
            ProbeCoverage {
                probe: "nvidia-gpu".to_string(),
                status: MeasurementStatus::Unavailable,
                message: format!("nvidia-smi exited with {code}."),
            },
        ),
        Err(err) => (
            GpuSnapshot {
                status: MeasurementStatus::Unavailable,
                message: err.to_string(),
                ..GpuSnapshot::default()
            },
            ProbeCoverage {
                probe: "nvidia-gpu".to_string(),
                status: MeasurementStatus::Unavailable,
                message: err.to_string(),
            },
        ),
    }
}

fn collect_reliability_events() -> (StabilityEventSummary, ProbeCoverage) {
    let wevtutil = PathBuf::from(system_directory()).join("wevtutil.exe");
    let window_label = "最近 24 小时关键事件（检索 7 天）".to_string();
    if !is_trusted_file(&wevtutil) {
        return (
            StabilityEventSummary {
                window: window_label,
                ..StabilityEventSummary::default()
            },
            ProbeCoverage {
                probe: "reliability-events".to_string(),
                status: MeasurementStatus::Unavailable,
                message: "Trusted System32 wevtutil.exe not found.".to_string(),
            },
        );
    }

    const SYS_QUERY: &str = "*[System[TimeCreated[timediff(@SystemTime) <= 604800000] and ((Level=1 or Level=2 or Level=3) or EventID=41 or EventID=2004 or EventID=4101 or EventID=6008) and (Provider[@Name='Microsoft-Windows-WHEA-Logger'] or Provider[@Name='disk'] or Provider[@Name='stornvme'] or Provider[@Name='storahci'] or Provider[@Name='storport'] or Provider[@Name='Ntfs'] or Provider[@Name='Microsoft-Windows-Ntfs'] or Provider[@Name='volmgr'] or Provider[@Name='Display'] or Provider[@Name='nvlddmkm'] or Provider[@Name='amdkmdag'] or Provider[@Name='igfx'] or Provider[@Name='igfxCUIService2.0.0.0'] or Provider[@Name='Microsoft-Windows-Resource-Exhaustion-Detector'] or Provider[@Name='Microsoft-Windows-Kernel-Power'] or Provider[@Name='EventLog'])]]";
    const APP_QUERY: &str = "*[System[TimeCreated[timediff(@SystemTime) <= 604800000] and ((Level=1 or Level=2 or Level=3) or EventID=1000 or EventID=1001 or EventID=1002 or EventID=1026) and (Provider[@Name='Application Hang'] or Provider[@Name='Application Error'] or Provider[@Name='Windows Error Reporting'] or Provider[@Name='.NET Runtime'])]]";

    let cutoff = now_utc_ticks() - 24 * 60 * TICKS_PER_MINUTE;
    let mut events = Vec::new();
    let mut partial = false;
    let mut failures = Vec::new();
    for (log, q) in [("System", SYS_QUERY), ("Application", APP_QUERY)] {
        let q_arg = format!("/q:{q}");
        let args = ["qe", log, q_arg.as_str(), "/c:256", "/rd:true", "/f:xml"];
        match run_trusted_command(&wevtutil, &args, Duration::from_secs(15), EVENT_OUTPUT_LIMIT) {
            Ok((0, stdout, _, trunc)) => {
                let parsed = parse_event_xml(&stdout);
                if trunc || parsed.len() >= 256 {
                    partial = true;
                }
                events.extend(parsed);
            }
            Ok((code, _, stderr, _)) => {
                failures.push(format!("{log}: exit {code} {}", stderr.trim()));
                partial = true;
            }
            Err(err) => {
                failures.push(format!("{log}: {err}"));
                partial = true;
            }
        }
    }

    let summary = summarize_stability_events(&events, cutoff, &window_label);
    let status = if failures.is_empty() && !partial {
        MeasurementStatus::Available
    } else if !events.is_empty() || failures.len() < 2 {
        MeasurementStatus::Partial
    } else {
        MeasurementStatus::Unavailable
    };
    let mut detail = format!("{} stability event(s) read from last 7 days.", events.len());
    if !failures.is_empty() {
        detail.push(' ');
        detail.push_str(&failures.join(" "));
    }
    (
        summary,
        ProbeCoverage {
            probe: "reliability-events".to_string(),
            status,
            message: detail,
        },
    )
}

struct HandleTypesResult {
    rows: Vec<HandleTypeSnapshot>,
    file_access: Vec<FileHandleAccessSnapshot>,
    file_samples: Vec<usize>,
    enumerated_system_handles: u64,
    enumerated_all_handles: u64,
    unmapped_system_handles: u64,
}

fn read_system_handle_types(cancel: &CancellationToken) -> Result<HandleTypesResult> {
    let type_names = read_object_type_names()?;
    let buf = query_variable_buffer(
        64 * 1024 * 1024,
        MAX_HANDLE_BUFFER,
        "NtQuerySystemInformation(SystemExtendedHandleInformation)",
        |ptr, len, ret| unsafe {
            NtQuerySystemInformation(SYSTEM_EXTENDED_HANDLE_INFORMATION, ptr, len, ret)
        },
    )?;
    let header_bytes = core::mem::size_of::<usize>() * 2;
    let entry_bytes = core::mem::size_of::<SystemHandleTableEntryInfoEx>();
    if buf.len() < header_bytes {
        anyhow::bail!("System handle table buffer shorter than header.");
    }
    let reported = if core::mem::size_of::<usize>() == 8 {
        u64::from_ne_bytes(buf[0..8].try_into().unwrap())
    } else {
        u32::from_ne_bytes(buf[0..4].try_into().unwrap()) as u64
    };
    let avail = ((buf.len() - header_bytes) / entry_bytes) as u64;
    if reported > avail {
        anyhow::bail!("System handle table reported {reported} rows, buffer holds {avail}.");
    }

    let entries_ptr = unsafe { buf.as_ptr().add(header_bytes).cast::<SystemHandleTableEntryInfoEx>() };
    let file_type_index = type_names
        .iter()
        .find(|(_, name)| name.eq_ignore_ascii_case("File"))
        .map(|(&idx, _)| idx)
        .unwrap_or(0);

    let mut all_counts = vec![0u64; 65_536];
    let mut sys_counts = vec![0u64; 65_536];
    let mut file_access_counts: HashMap<u32, u64> = HashMap::new();
    let mut sys_total = 0u64;

    for i in 0..reported {
        if (i & 0x3FFF) == 0 && cancel.is_cancelled() {
            anyhow::bail!("[operation.timeout] 扫描已取消。");
        }
        let entry = unsafe { core::ptr::read_unaligned(entries_ptr.add(i as usize)) };
        let ti = entry.object_type_index as usize;
        all_counts[ti] += 1;
        if entry.unique_process_id == 4 {
            sys_counts[ti] += 1;
            sys_total += 1;
            if entry.object_type_index == file_type_index {
                *file_access_counts.entry(entry.granted_access).or_insert(0) += 1;
            }
        }
    }

    let mut rows = Vec::new();
    let mut unmapped = 0u64;
    for (idx, &count) in sys_counts.iter().enumerate() {
        if count == 0 {
            continue;
        }
        let ti = idx as u16;
        let name = if let Some(n) = type_names.get(&ti) {
            n.clone()
        } else {
            unmapped += count;
            format!("TypeIndex #{ti}")
        };
        rows.push(HandleTypeSnapshot {
            object_type_index: ti,
            type_name: name,
            system_handle_count: count,
            all_process_handle_count: all_counts[idx],
            system_share_percent: if sys_total == 0 {
                0.0
            } else {
                round2(count as f64 * 100.0 / sys_total as f64)
            },
        });
    }
    rows.sort_by(|a, b| {
        b.system_handle_count
            .cmp(&a.system_handle_count)
            .then_with(|| a.type_name.cmp(&b.type_name))
    });

    let file_total = if file_type_index == 0 {
        0
    } else {
        sys_counts[file_type_index as usize]
    };
    let mut file_access: Vec<FileHandleAccessSnapshot> = file_access_counts
        .into_iter()
        .map(|(mask, count)| FileHandleAccessSnapshot {
            granted_access_mask: mask,
            rights: decode_file_access(mask),
            handle_count: count,
            share_percent: if file_total == 0 {
                0.0
            } else {
                round2(count as f64 * 100.0 / file_total as f64)
            },
        })
        .collect();
    file_access.sort_by(|a, b| {
        b.handle_count
            .cmp(&a.handle_count)
            .then_with(|| a.granted_access_mask.cmp(&b.granted_access_mask))
    });

    let mut file_samples = Vec::with_capacity(512);
    if file_type_index > 0 && file_total > 0 {
        let stride = (file_total / 512).max(1);
        let mut next = stride / 2;
        let mut ord = 0u64;
        for i in 0..reported {
            if file_samples.len() >= 512 {
                break;
            }
            if (i & 0x3FFF) == 0 && cancel.is_cancelled() {
                anyhow::bail!("[operation.timeout] 扫描已取消。");
            }
            let entry = unsafe { core::ptr::read_unaligned(entries_ptr.add(i as usize)) };
            if entry.unique_process_id == 4 && entry.object_type_index == file_type_index {
                if ord >= next {
                    file_samples.push(entry.handle_value);
                    next = next.saturating_add(stride);
                }
                ord += 1;
            }
        }
    }

    Ok(HandleTypesResult {
        rows,
        file_access,
        file_samples,
        enumerated_system_handles: sys_total,
        enumerated_all_handles: reported,
        unmapped_system_handles: unmapped,
    })
}

fn read_object_type_names() -> Result<HashMap<u16, String>> {
    let buf = query_variable_buffer(
        64 * 1024,
        16 * 1024 * 1024,
        "NtQueryObject(ObjectTypesInformation)",
        |ptr, len, ret| unsafe {
            NtQueryObject(core::ptr::null_mut(), OBJECT_TYPES_INFORMATION, ptr, len, ret)
        },
    )?;
    if buf.len() < 4 {
        anyhow::bail!("Object type table too short.");
    }
    let count = u32::from_ne_bytes(buf[0..4].try_into().unwrap());
    if count == 0 || count > 512 {
        anyhow::bail!("Object type table invalid count: {count}");
    }
    let align = core::mem::size_of::<usize>();
    let struct_size = core::mem::size_of::<ObjectTypeInformation>();
    let start = buf.as_ptr() as usize;
    let end = start + buf.len();
    let mut cur = align_up(start + 4, align);
    let mut map = HashMap::new();
    for _ in 0..count {
        if cur < start || cur + struct_size > end {
            anyhow::bail!("Object type entry exceeded buffer.");
        }
        let info = unsafe { core::ptr::read_unaligned(cur as *const ObjectTypeInformation) };
        let name = if !info.type_name.buffer.is_null() && info.type_name.length > 0 {
            let s = info.type_name.buffer as usize;
            let len = info.type_name.length as usize;
            if (len & 1) == 0
                && len <= 1024
                && (s & 1) == 0
                && s >= start
                && s.saturating_add(len) <= end
            {
                let slice = unsafe { core::slice::from_raw_parts(info.type_name.buffer, len / 2) };
                String::from_utf16_lossy(slice)
            } else {
                String::new()
            }
        } else {
            String::new()
        };
        if info.type_index > 0 && !name.trim().is_empty() {
            map.insert(u16::from(info.type_index), name);
        }
        let struct_end = cur + struct_size;
        let str_end = if info.type_name.buffer.is_null() {
            struct_end
        } else {
            (info.type_name.buffer as usize).saturating_add(info.type_name.maximum_length as usize)
        };
        cur = align_up(struct_end.max(str_end), align);
    }
    if map.is_empty() {
        anyhow::bail!("Object type table exposed no type names.");
    }
    Ok(map)
}

fn sample_pid4_file_handles(
    total_file_handles: u64,
    samples: &[usize],
    _debug_enabled: bool,
    cancel: &CancellationToken,
) -> (SystemFileHandleAttribution, Vec<FileHandlePathGroupSnapshot>, u32) {
    let raw = unsafe { OpenProcess(PROCESS_DUP_HANDLE, 0, 4) };
    let Some(sys_proc) = OwnedHandle::from_raw(raw) else {
        let err = unsafe { GetLastError() };
        let req_admin = err == ERROR_ACCESS_DENIED;
        let msg = if req_admin {
            "PID 4 rejected PROCESS_DUP_HANDLE for the current token; an administrator diagnostic run is required for bounded path sampling.".to_string()
        } else {
            format!("OpenProcess(PID 4, PROCESS_DUP_HANDLE) failed with Win32 {err}.")
        };
        return (
            SystemFileHandleAttribution {
                total_file_handles,
                requested_samples: samples.len() as i32,
                attempted_samples: 0,
                duplicated_samples: 0,
                resolved_path_samples: 0,
                requires_administrator: req_admin,
                summary: msg,
                requires_kernel_driver: false,
                native_error_code: err as i32,
            },
            Vec::new(),
            err,
        );
    };

    let mut observations: Vec<(String, String, String)> = Vec::new();
    let mut attempted = 0i32;
    let mut duplicated = 0i32;
    let self_proc = unsafe { GetCurrentProcess() };
    for &hv in samples {
        if cancel.is_cancelled() {
            break;
        }
        attempted += 1;
        let mut dup_raw: Handle = core::ptr::null_mut();
        let ok = unsafe {
            DuplicateHandle(
                sys_proc.raw(),
                hv as Handle,
                self_proc,
                &mut dup_raw,
                0,
                0,
                DUPLICATE_SAME_ACCESS,
            )
        };
        if ok == 0 {
            continue;
        }
        let Some(dup) = OwnedHandle::from_raw(dup_raw) else {
            continue;
        };
        duplicated += 1;
        let kind = match unsafe { GetFileType(dup.raw()) } {
            0x0001 => "Disk",
            0x0002 => "Character",
            0x0003 => "Pipe",
            0x8000 => "Remote",
            _ => "Unknown",
        };
        if let Some(raw_path) = try_read_final_path(dup.raw()) {
            let clean = sanitize_path(&raw_path);
            let group = path_group_of(&clean);
            observations.push((group, kind.to_string(), clean));
        }
    }

    let resolved = observations.len() as i32;
    let mut grouped: HashMap<(String, String), (String, String, i32, Vec<String>)> =
        HashMap::new();
    for (g, k, p) in observations {
        let key = (g.to_ascii_lowercase(), k.to_ascii_lowercase());
        let entry = grouped
            .entry(key)
            .or_insert_with(|| (g, k, 0, Vec::new()));
        entry.2 += 1;
        if entry.3.len() < 3 && !entry.3.iter().any(|x| x.eq_ignore_ascii_case(&p)) {
            entry.3.push(p);
        }
    }
    let mut path_groups: Vec<FileHandlePathGroupSnapshot> = grouped
        .into_iter()
        .map(|(_, (g, k, count, examples))| FileHandlePathGroupSnapshot {
            path_group: g,
            file_kind: k,
            sample_count: count,
            sample_share_percent: if resolved == 0 {
                0.0
            } else {
                round2(f64::from(count) * 100.0 / f64::from(resolved))
            },
            examples,
        })
        .collect();
    path_groups.sort_by(|a, b| {
        b.sample_count
            .cmp(&a.sample_count)
            .then_with(|| a.path_group.cmp(&b.path_group))
    });
    let summary = format!(
        "Uniformly sampled {} of {} PID 4 File handles; duplicated {}, resolved {} opened paths into {} groups.",
        format_u64_commas(samples.len() as u64),
        format_u64_commas(total_file_handles),
        format_u64_commas(duplicated as u64),
        format_u64_commas(resolved as u64),
        format_u64_commas(path_groups.len() as u64),
    );
    (
        SystemFileHandleAttribution {
            total_file_handles,
            requested_samples: samples.len() as i32,
            attempted_samples: attempted,
            duplicated_samples: duplicated,
            resolved_path_samples: resolved,
            requires_administrator: false,
            summary,
            requires_kernel_driver: false,
            native_error_code: 0,
        },
        path_groups,
        0,
    )
}

fn try_read_final_path(handle: Handle) -> Option<String> {
    let mut cap = 1024usize;
    while cap <= 32 * 1024 {
        let mut buf = vec![0u16; cap];
        let len = unsafe {
            GetFinalPathNameByHandleW(
                handle,
                buf.as_mut_ptr(),
                cap as u32,
                FILE_NAME_OPENED | VOLUME_NAME_NT,
            )
        } as usize;
        if len == 0 {
            return None;
        }
        if len < cap {
            return Some(from_wide_nul(&buf[..len.min(buf.len())]));
        }
        cap = (len + 1).min(32 * 1024 + 1);
    }
    None
}

fn read_file_system_filters(pool_tags: &[PoolTagSnapshot]) -> Vec<FileSystemFilterSnapshot> {
    let Some(services_key) = reg_open_read(
        HKEY_LOCAL_MACHINE,
        r"SYSTEM\CurrentControlSet\Services",
        KEY_WOW64_64KEY,
    ) else {
        return Vec::new();
    };
    let scm_raw = unsafe { OpenSCManagerW(core::ptr::null(), core::ptr::null(), SC_MANAGER_CONNECT) };
    let scm = OwnedServiceHandle::from_raw(scm_raw);
    let mut subkeys = reg_enum_subkeys(services_key.raw());
    subkeys.sort_by_key(|s| s.to_ascii_lowercase());

    let wc_bytes: u64 = pool_tags
        .iter()
        .filter(|t| has_ascii_prefix_ci(&t.tag, "WC"))
        .map(|t| t.total_bytes)
        .sum();
    let fm_bytes: u64 = pool_tags
        .iter()
        .filter(|t| has_ascii_prefix_ci(&t.tag, "FM"))
        .map(|t| t.total_bytes)
        .sum();

    let mut candidates: Vec<(i32, FileSystemFilterSnapshot)> = Vec::new();
    for svc_name in subkeys {
        let Some(svc_key) = reg_open_read(services_key.raw(), &svc_name, 0) else {
            continue;
        };
        let group = reg_read_string(svc_key.raw(), "Group").unwrap_or_default();
        let svc_type = reg_read_dword_or_int(svc_key.raw(), "Type").unwrap_or(-1);
        let altitudes = reg_open_read(svc_key.raw(), "Instances", 0)
            .map(|ik| read_altitudes(ik.raw()))
            .unwrap_or_default();
        let explicit = has_ascii_prefix_ci(&group, "FSFilter")
            || svc_name.eq_ignore_ascii_case("fltmgr")
            || svc_name.eq_ignore_ascii_case("wcifs");
        if !explicit && altitudes.is_empty() {
            continue;
        }
        if !matches!(svc_type, 1 | 2) && !explicit {
            continue;
        }
        let configured = reg_read_string(svc_key.raw(), "ImagePath");
        let driver_path = resolve_driver_path(&svc_name, configured.as_deref());
        let (company, version, desc) = read_file_version_info(Path::new(&driver_path));
        let display_name = if !desc.is_empty() {
            desc
        } else {
            reg_read_string(svc_key.raw(), "DisplayName").unwrap_or_else(|| svc_name.clone())
        };
        let running = scm
            .as_ref()
            .is_some_and(|m| is_service_running(m.raw(), &svc_name));
        let is_ms = contains_ascii_ci(&company, "Microsoft");
        let (score, likelihood, evidence) = if svc_name.eq_ignore_ascii_case("wcifs") && running && wc_bytes > 0 {
            (
                100,
                "强相关候选".to_string(),
                format!(
                    "wcifs 正在运行；同次 WC* Pool Tag 合计 {}，与容器/隔离文件链相关。",
                    format_bytes(wc_bytes)
                ),
            )
        } else if svc_name.eq_ignore_ascii_case("fltmgr") && running {
            (
                90,
                "Filter Manager 基础设施".to_string(),
                format!(
                    "fltmgr 承载过滤链；同次 FM* Pool Tag 合计 {}。",
                    format_bytes(fm_bytes)
                ),
            )
        } else {
            let mut sc = if running { 30 } else { 0 };
            if running && !is_ms {
                sc += 25;
            }
            if contains_ascii_ci(&group, "Activity Monitor")
                || contains_ascii_ci(&group, "Anti-Virus")
                || contains_ascii_ci(&group, "Virtualization")
                || contains_ascii_ci(&group, "HSM")
            {
                sc += 10;
            }
            let lk = if !running {
                "已注册，当前未运行"
            } else if !is_ms {
                "运行中的第三方候选"
            } else {
                "运行中的系统候选"
            };
            let ev = format!(
                "{}；加载组 {group}.",
                if running {
                    "驱动服务正在运行"
                } else {
                    "驱动服务当前未运行"
                }
            );
            (sc, lk.to_string(), ev)
        };
        candidates.push((
            score,
            FileSystemFilterSnapshot {
                service_name: svc_name,
                display_name,
                load_order_group: group,
                altitudes: altitudes.join(", "),
                driver_path,
                company,
                version,
                running,
                is_microsoft: is_ms,
                likelihood,
                evidence,
            },
        ));
    }
    candidates.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| b.1.running.cmp(&a.1.running))
            .then_with(|| {
                a.1.service_name
                    .to_ascii_lowercase()
                    .cmp(&b.1.service_name.to_ascii_lowercase())
            })
    });
    candidates.into_iter().map(|(_, s)| s).collect()
}

fn read_altitudes(instances_key: *mut core::ffi::c_void) -> Vec<String> {
    let mut vals: BTreeMap<String, f64> = BTreeMap::new();
    if let Some(a) = reg_read_string(instances_key, "Altitude")
        && !a.trim().is_empty()
    {
        let p = a.trim().parse::<f64>().unwrap_or(0.0);
        vals.insert(a.trim().to_string(), p);
    }
    for sub in reg_enum_subkeys(instances_key) {
        if let Some(ik) = reg_open_read(instances_key, &sub, 0)
            && let Some(a) = reg_read_string(ik.raw(), "Altitude")
            && !a.trim().is_empty()
        {
            let p = a.trim().parse::<f64>().unwrap_or(0.0);
            vals.insert(a.trim().to_string(), p);
        }
    }
    let mut list: Vec<(String, f64)> = vals.into_iter().collect();
    list.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    list.into_iter().map(|(s, _)| s).collect()
}

fn resolve_driver_path(service_name: &str, configured: Option<&str>) -> String {
    let win_dir = windows_directory();
    let sys_drive = std::env::var("SystemDrive").ok();
    let program_files = std::env::var("ProgramFiles").ok();
    resolve_driver_path_pure(
        service_name,
        configured,
        &win_dir,
        sys_drive.as_deref(),
        program_files.as_deref(),
    )
}

fn read_file_version_info(path: &Path) -> (String, String, String) {
    if !path.is_file() {
        return (String::new(), String::new(), String::new());
    }
    let wide = to_wide(&path.to_string_lossy());
    let mut dummy: u32 = 0;
    let size = unsafe { GetFileVersionInfoSizeW(wide.as_ptr(), &mut dummy) };
    if size == 0 || size > 4 * 1024 * 1024 {
        return (String::new(), String::new(), String::new());
    }
    let mut buf = vec![0u8; size as usize];
    if unsafe { GetFileVersionInfoW(wide.as_ptr(), 0, size, buf.as_mut_ptr().cast()) } == 0 {
        return (String::new(), String::new(), String::new());
    }
    let trans_q = to_wide(r"\VarFileInfo\Translation");
    let mut trans_ptr: *mut core::ffi::c_void = core::ptr::null_mut();
    let mut trans_len: u32 = 0;
    let mut translations: Vec<(u16, u16)> = Vec::new();
    if unsafe {
        VerQueryValueW(buf.as_ptr().cast(), trans_q.as_ptr(), &mut trans_ptr, &mut trans_len)
    } != 0
        && !trans_ptr.is_null()
        && trans_len >= 4
    {
        let pairs = (trans_len as usize) / 4;
        let words = unsafe { core::slice::from_raw_parts(trans_ptr.cast::<u16>(), pairs * 2) };
        for pair in words.chunks_exact(2) {
            translations.push((pair[0], pair[1]));
        }
    }
    for fallback in [(0x0409u16, 0x04B0u16), (0x0409u16, 0x04E4u16), (0x0000u16, 0x04B0u16)] {
        if !translations.contains(&fallback) {
            translations.push(fallback);
        }
    }

    let query_field = |field: &str| -> String {
        for &(lang, cp) in &translations {
            let sub = format!(r"\StringFileInfo\{lang:04x}{cp:04x}\{field}");
            let sub_w = to_wide(&sub);
            let mut ptr: *mut core::ffi::c_void = core::ptr::null_mut();
            let mut len: u32 = 0;
            if unsafe { VerQueryValueW(buf.as_ptr().cast(), sub_w.as_ptr(), &mut ptr, &mut len) }
                != 0
                && !ptr.is_null()
                && len > 0
            {
                let val = unsafe { from_wide_ptr(ptr.cast::<u16>()) }.trim().to_string();
                if !val.is_empty() {
                    return val;
                }
            }
        }
        String::new()
    };
    (
        query_field("CompanyName"),
        query_field("FileVersion"),
        query_field("FileDescription"),
    )
}

fn read_fltmc_instances() -> Vec<FileSystemFilterInstanceSnapshot> {
    let exe = PathBuf::from(system_directory()).join("fltmc.exe");
    if !is_trusted_file(&exe) {
        return Vec::new();
    }
    let Ok((0, stdout, _, _)) =
        run_trusted_command(&exe, &["instances"], Duration::from_secs(15), 1024 * 1024)
    else {
        return Vec::new();
    };
    let username = std::env::var("USERNAME").unwrap_or_default();
    parse_fltmc_instances(&stdout, &username)
}

fn is_service_running(scm: Handle, service_name: &str) -> bool {
    let name_w = to_wide(service_name);
    let raw = unsafe { OpenServiceW(scm, name_w.as_ptr(), SERVICE_QUERY_STATUS) };
    let Some(svc) = OwnedServiceHandle::from_raw(raw) else {
        return false;
    };
    let mut status = ServiceStatusProcess::default();
    let mut needed: u32 = 0;
    unsafe {
        QueryServiceStatusEx(
            svc.raw(),
            SC_STATUS_PROCESS_INFO,
            (&mut status as *mut ServiceStatusProcess).cast(),
            core::mem::size_of::<ServiceStatusProcess>() as u32,
            &mut needed,
        ) != 0
            && status.dw_current_state == SERVICE_RUNNING
    }
}

fn query_variable_buffer(
    initial: usize,
    max_bytes: usize,
    op: &str,
    mut query: impl FnMut(*mut core::ffi::c_void, u32, *mut u32) -> i32,
) -> Result<Vec<u8>> {
    let mut req: u32 = 0;
    let _ = query(core::ptr::null_mut(), 0, &mut req);
    let mut size = initial.max((req as usize).saturating_add(1024 * 1024)).min(max_bytes);
    for _ in 0..8 {
        let mut buf = vec![0u8; size];
        let mut ret: u32 = 0;
        let st = query(buf.as_mut_ptr().cast(), size as u32, &mut ret);
        if st >= 0 {
            return Ok(buf);
        }
        if !matches!(
            st,
            STATUS_INFO_LENGTH_MISMATCH | STATUS_BUFFER_OVERFLOW | STATUS_BUFFER_TOO_SMALL
        ) {
            anyhow::bail!("{op} failed with NTSTATUS 0x{:08x}.", st as u32);
        }
        let grown = (size.saturating_mul(2)).max((ret as usize).saturating_add(1024 * 1024));
        if grown > max_bytes {
            anyhow::bail!("{op} exceeded safety limit ({max_bytes} bytes).");
        }
        size = grown;
    }
    anyhow::bail!("{op} did not stabilize after buffer growth.");
}

fn run_trusted_command(
    exe: &Path,
    args: &[&str],
    timeout: Duration,
    limit: usize,
) -> Result<(i32, String, String, bool)> {
    if !is_trusted_file(exe) {
        anyhow::bail!("Trusted executable unavailable: {}", exe.display());
    }
    let mut child = Command::new(exe)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .with_context(|| format!("spawn {}", exe.display()))?;

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let out_handle = std::thread::spawn(move || read_limited_pipe(stdout_pipe, limit));
    let err_handle = std::thread::spawn(move || read_limited_pipe(stderr_pipe, limit));

    // Blocking kernel wait on the process handle (zero polling).
    let timeout_ms = timeout.as_millis().clamp(1, u32::MAX as u128) as u32;
    let wait_res = unsafe { WaitForSingleObject(child.as_raw_handle() as Handle, timeout_ms) };
    if wait_res != WAIT_OBJECT_0 {
        let _ = child.kill();
        let _ = child.wait();
        let _ = out_handle.join();
        let _ = err_handle.join();
        anyhow::bail!("{} timed out.", exe.display());
    }
    let status = child.wait().with_context(|| format!("wait {}", exe.display()))?;
    let code = status.code().unwrap_or(-1);
    let (stdout, out_trunc) = out_handle.join().unwrap_or_default();
    let (stderr, err_trunc) = err_handle.join().unwrap_or_default();
    Ok((code, stdout, stderr, out_trunc || err_trunc))
}

fn read_limited_pipe<R: Read>(pipe: Option<R>, limit: usize) -> (String, bool) {
    let Some(mut reader) = pipe else {
        return (String::new(), false);
    };
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let mut truncated = false;
    while let Ok(n) = reader.read(&mut chunk) {
        if n == 0 {
            break;
        }
        let rem = limit.saturating_sub(buf.len());
        if rem > 0 {
            buf.extend_from_slice(&chunk[..rem.min(n)]);
        }
        if n > rem {
            truncated = true;
        }
    }
    (decode_console_bytes(&buf), truncated)
}

fn reg_open_read(root: *mut core::ffi::c_void, subkey: &str, wow64: u32) -> Option<OwnedRegKey> {
    reg_open_read_status(root, subkey, wow64).ok()
}

fn reg_open_read_status(
    root: *mut core::ffi::c_void,
    subkey: &str,
    wow64: u32,
) -> std::result::Result<OwnedRegKey, u32> {
    let sub_w = to_wide(subkey);
    let mut key: *mut core::ffi::c_void = core::ptr::null_mut();
    let st = unsafe { RegOpenKeyExW(root, sub_w.as_ptr(), 0, KEY_READ | wow64, &mut key) };
    if st == ERROR_SUCCESS && !key.is_null() {
        Ok(OwnedRegKey(key))
    } else {
        Err(st)
    }
}

fn reg_has_non_empty_value(key: *mut core::ffi::c_void, value_name: &str) -> bool {
    let name_w = to_wide(value_name);
    let mut vtype: u32 = 0;
    let mut size: u32 = 0;
    let st = unsafe {
        RegQueryValueExW(
            key,
            name_w.as_ptr(),
            core::ptr::null_mut(),
            &mut vtype,
            core::ptr::null_mut(),
            &mut size,
        )
    };
    if st != ERROR_SUCCESS && st != ERROR_MORE_DATA {
        return false;
    }
    if vtype == REG_MULTI_SZ {
        return size > 4;
    }
    if vtype == REG_SZ || vtype == REG_EXPAND_SZ {
        return size > 2;
    }
    size > 0
}

fn reg_read_string(key: *mut core::ffi::c_void, value_name: &str) -> Option<String> {
    let name_w = to_wide(value_name);
    let mut vtype: u32 = 0;
    let mut size: u32 = 0;
    let st = unsafe {
        RegQueryValueExW(
            key,
            name_w.as_ptr(),
            core::ptr::null_mut(),
            &mut vtype,
            core::ptr::null_mut(),
            &mut size,
        )
    };
    if st != ERROR_SUCCESS || (vtype != REG_SZ && vtype != REG_EXPAND_SZ) || size == 0 || size > 64 * 1024 {
        return None;
    }
    let mut buf = vec![0u8; size as usize];
    let st2 = unsafe {
        RegQueryValueExW(
            key,
            name_w.as_ptr(),
            core::ptr::null_mut(),
            &mut vtype,
            buf.as_mut_ptr(),
            &mut size,
        )
    };
    if st2 != ERROR_SUCCESS {
        return None;
    }
    let u16s: Vec<u16> = buf[..(size as usize).min(buf.len())]
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    Some(from_wide_nul(&u16s))
}

fn reg_read_dword_or_int(key: *mut core::ffi::c_void, value_name: &str) -> Option<i64> {
    let name_w = to_wide(value_name);
    let mut vtype: u32 = 0;
    let mut buf = [0u8; 8];
    let mut size: u32 = 8;
    let st = unsafe {
        RegQueryValueExW(
            key,
            name_w.as_ptr(),
            core::ptr::null_mut(),
            &mut vtype,
            buf.as_mut_ptr(),
            &mut size,
        )
    };
    if st != ERROR_SUCCESS {
        return None;
    }
    match vtype {
        REG_DWORD if size >= 4 => Some(i64::from(u32::from_le_bytes(buf[..4].try_into().unwrap()))),
        REG_QWORD if size >= 8 => Some(i64::from_le_bytes(buf)),
        _ => None,
    }
}

fn reg_enum_subkeys(key: *mut core::ffi::c_void) -> Vec<String> {
    let mut names = Vec::new();
    let mut index = 0u32;
    let mut buf = vec![0u16; 256];
    loop {
        let mut len = buf.len() as u32;
        let st = unsafe {
            RegEnumKeyExW(
                key,
                index,
                buf.as_mut_ptr(),
                &mut len,
                core::ptr::null_mut(),
                core::ptr::null_mut(),
                core::ptr::null_mut(),
                core::ptr::null_mut(),
            )
        };
        if st == ERROR_NO_MORE_ITEMS {
            break;
        }
        if st == ERROR_SUCCESS {
            names.push(from_wide_nul(&buf[..(len as usize).min(buf.len())]));
        }
        index += 1;
        if index > 16_384 {
            break;
        }
    }
    names
}

fn reg_value_count(key: *mut core::ffi::c_void) -> usize {
    let mut count = 0usize;
    let mut index = 0u32;
    let mut buf = vec![0u16; 256];
    loop {
        let mut len = buf.len() as u32;
        let st = unsafe {
            RegEnumValueW(
                key,
                index,
                buf.as_mut_ptr(),
                &mut len,
                core::ptr::null_mut(),
                core::ptr::null_mut(),
                core::ptr::null_mut(),
                core::ptr::null_mut(),
            )
        };
        if st == ERROR_NO_MORE_ITEMS {
            break;
        }
        if st == ERROR_SUCCESS || st == ERROR_MORE_DATA {
            count += 1;
        }
        index += 1;
        if index > 4_096 {
            break;
        }
    }
    count
}

fn count_dir_entries_checked(dir: &Path) -> std::io::Result<usize> {
    if !dir.exists() {
        return Ok(0);
    }
    let mut count = 0usize;
    for entry in std::fs::read_dir(dir)? {
        let _ = entry?;
        count += 1;
    }
    Ok(count)
}

fn system_directory() -> String {
    let mut buf = vec![0u16; 512];
    let len = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
    if len > 0 && len < buf.len() {
        from_wide_nul(&buf[..len])
    } else {
        r"C:\Windows\System32".to_string()
    }
}

fn windows_directory() -> String {
    let mut buf = vec![0u16; 512];
    let len = unsafe { GetWindowsDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
    if len > 0 && len < buf.len() {
        from_wide_nul(&buf[..len])
    } else {
        r"C:\Windows".to_string()
    }
}

fn align_up(value: usize, align: usize) -> usize {
    let mask = align - 1;
    (value + mask) & !mask
}

fn percent(val: u64, total: u64) -> f64 {
    if total == 0 {
        0.0
    } else {
        round2(val as f64 * 100.0 / total as f64)
    }
}

fn per_sec(cur: u64, prev: u64, elapsed: f64) -> f64 {
    if cur < prev || elapsed <= 0.0 {
        0.0
    } else {
        round2((cur - prev) as f64 / elapsed)
    }
}

fn saturating_i64_delta(cur: u64, prev: u64) -> i64 {
    if cur >= prev {
        (cur - prev).min(i64::MAX as u64) as i64
    } else {
        let neg = prev - cur;
        if neg > i64::MAX as u64 {
            i64::MIN
        } else {
            -(neg as i64)
        }
    }
}

fn round2(v: f64) -> f64 {
    if v.is_finite() {
        (v * 100.0).round() / 100.0
    } else {
        0.0
    }
}
