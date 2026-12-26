//! Cross-platform pure finding evaluation, process breakdown aggregation, enrichment, and recommendations.

#![cfg(feature = "backend")]

use std::collections::HashMap;

use crate::models::{
    DiagnosticDomain, DriveSnapshot, FileHandleAccessSnapshot, FileSystemFilterSnapshot,
    FindingConfidence, GpuSnapshot, LagCleanerOptions, LagFinding, LagSeverity,
    McpProcessGroup, MeasurementStatus, PoolTagSnapshot, ProbeCoverage, ProcessBreakdownSnapshot,
    ProcessSnapshot, RemediationRisk, StabilityEventSummary, SystemContextSnapshot,
    SystemFileHandleAttribution, SystemSignalSummary, WindowResponsivenessSnapshot,
    HandleTypeSnapshot, contains_ascii_ci, format_bytes, format_f64_1, format_signed_bytes,
    format_signed_commas, format_u64_commas,
};

pub fn build_process_breakdown(processes: &[ProcessSnapshot]) -> Vec<ProcessBreakdownSnapshot> {
    let mut map: HashMap<(String, String), Vec<&ProcessSnapshot>> = HashMap::new();
    for p in processes {
        map.entry((p.name.clone(), p.known_role.clone()))
            .or_default()
            .push(p);
    }
    let mut out: Vec<ProcessBreakdownSnapshot> = map
        .into_iter()
        .map(|((name, known_role), mut items)| {
            items.sort_by(|a, b| {
                b.thread_count
                    .cmp(&a.thread_count)
                    .then_with(|| b.private_bytes.cmp(&a.private_bytes))
                    .then_with(|| a.process_id.cmp(&b.process_id))
            });
            let process_count = items.len() as i32;
            let thread_count = items.iter().fold(0i32, |a, p| a.saturating_add(p.thread_count));
            let private_bytes = items.iter().fold(0u64, |a, p| a.saturating_add(p.private_bytes));
            let working_set_bytes =
                items.iter().fold(0u64, |a, p| a.saturating_add(p.working_set_bytes));
            let handle_count = items.iter().fold(0i32, |a, p| a.saturating_add(p.handle_count));
            let cpu: f64 = items.iter().map(|p| p.cpu_percent_machine).sum();
            let sample_process_ids = items.iter().take(5).map(|p| p.process_id).collect();
            ProcessBreakdownSnapshot {
                name,
                known_role,
                process_count,
                thread_count,
                private_bytes,
                working_set_bytes,
                handle_count,
                cpu_percent_machine: (cpu * 100.0).round() / 100.0,
                sample_process_ids,
            }
        })
        .collect();
    out.sort_by(|a, b| {
        b.process_count
            .cmp(&a.process_count)
            .then_with(|| b.thread_count.cmp(&a.thread_count))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    out
}

pub struct BaseFindingInputs<'a> {
    pub options: &'a LagCleanerOptions,
    pub kernel_paged_bytes: u64,
    pub kernel_non_paged_bytes: u64,
    pub process_count: u32,
    pub thread_count: u32,
    pub processes: &'a [ProcessSnapshot],
    pub we_flow: &'a [ProcessSnapshot],
    pub mcp_groups: &'a [McpProcessGroup],
    pub physical_percent: f64,
    pub commit_percent: f64,
    pub memory_compression: u64,
    pub system_handles: u32,
    pub process_breakdown: &'a [ProcessBreakdownSnapshot],
    pub user_idle_confirmed: Option<bool>,
}

pub fn build_base_findings(input: &BaseFindingInputs<'_>) -> Vec<LagFinding> {
    let mut findings = Vec::new();
    let opts = input.options;
    let kernel_pool = input
        .kernel_paged_bytes
        .saturating_add(input.kernel_non_paged_bytes);

    if kernel_pool >= opts.kernel_pool_critical_bytes {
        findings.push(LagFinding::new(
            LagSeverity::Critical,
            "kernel-pool-critical",
            "内核池占用严重异常",
            format!(
                "分页池 {}，非分页池 {}，合计 {}。",
                format_bytes(input.kernel_paged_bytes),
                format_bytes(input.kernel_non_paged_bytes),
                format_bytes(kernel_pool)
            ),
            "保存工作并重启；重启后连续采样，若数日内再次升至数 GB，使用 PoolMon 对比增长标签并更新关联驱动。",
            false,
            "",
        ));
    } else if input.kernel_paged_bytes >= opts.paged_pool_warning_bytes
        || input.kernel_non_paged_bytes >= opts.non_paged_pool_warning_bytes
    {
        findings.push(LagFinding::new(
            LagSeverity::Warning,
            "kernel-pool-warning",
            "内核池持续偏高",
            format!(
                "分页池 {}，非分页池 {}。",
                format_bytes(input.kernel_paged_bytes),
                format_bytes(input.kernel_non_paged_bytes)
            ),
            "安排重启并观察增长速度，优先核对文件过滤、显卡、同步盘和安全软件驱动。",
            false,
            "",
        ));
    }

    if input.system_handles >= opts.system_handle_critical_count {
        findings.push(LagFinding::new(
            LagSeverity::Critical,
            "system-handles-critical",
            "System 句柄数严重异常",
            format!(
                "System 当前持有 {} 个句柄。",
                format_u64_commas(u64::from(input.system_handles))
            ),
            "重启可释放已泄漏句柄；重启后记录每日增长，定位对应驱动或系统组件。",
            false,
            "",
        ));
    } else if input.system_handles >= opts.system_handle_warning_count {
        findings.push(LagFinding::new(
            LagSeverity::Warning,
            "system-handles-warning",
            "System 句柄数偏高",
            format!(
                "System 当前持有 {} 个句柄。",
                format_u64_commas(u64::from(input.system_handles))
            ),
            "观察句柄增长曲线，增长持续时安排重启并排查驱动。",
            false,
            "",
        ));
    }

    let mcp_candidates: Vec<&McpProcessGroup> = input
        .mcp_groups
        .iter()
        .filter(|g| g.is_cleanup_candidate)
        .collect();
    if input.process_count >= opts.process_critical_count {
        let mut f = LagFinding::new(
            LagSeverity::Critical,
            "process-count-critical",
            "后台进程数量严重异常",
            format!(
                "当前共有 {} 个进程和 {} 个线程；数量最多的进程组：{}。",
                format_u64_commas(u64::from(input.process_count)),
                format_u64_commas(u64::from(input.thread_count)),
                format_process_breakdown(input.process_breakdown)
            ),
            build_process_count_recommendation(&mcp_candidates, input.process_breakdown),
            !mcp_candidates.is_empty(),
            if mcp_candidates.is_empty() {
                ""
            } else {
                "mcp-residue"
            },
        );
        f.domain = DiagnosticDomain::BackgroundProcesses;
        f.confidence = if input.process_breakdown.is_empty() {
            FindingConfidence::Medium
        } else {
            FindingConfidence::High
        };
        f.score = 24;
        f.causal_chain = build_process_count_causal_chain(
            input.process_count,
            opts.process_critical_count,
            input.process_breakdown,
        );
        findings.push(f);
    } else if input.process_count >= opts.process_warning_count {
        let mut f = LagFinding::new(
            LagSeverity::Warning,
            "process-count-warning",
            "后台进程数量偏高",
            format!(
                "当前共有 {} 个进程和 {} 个线程；数量最多的进程组：{}。",
                format_u64_commas(u64::from(input.process_count)),
                format_u64_commas(u64::from(input.thread_count)),
                format_process_breakdown(input.process_breakdown)
            ),
            build_process_count_recommendation(&mcp_candidates, input.process_breakdown),
            !mcp_candidates.is_empty(),
            if mcp_candidates.is_empty() {
                ""
            } else {
                "mcp-residue"
            },
        );
        f.domain = DiagnosticDomain::BackgroundProcesses;
        f.confidence = if input.process_breakdown.is_empty() {
            FindingConfidence::Medium
        } else {
            FindingConfidence::High
        };
        f.score = 12;
        f.causal_chain = build_process_count_causal_chain(
            input.process_count,
            opts.process_warning_count,
            input.process_breakdown,
        );
        findings.push(f);
    }

    if !mcp_candidates.is_empty() {
        let proc_total: usize = mcp_candidates.iter().map(|g| g.process_ids.len()).sum();
        let mem_total: u64 = mcp_candidates
            .iter()
            .fold(0u64, |acc, g| acc.saturating_add(g.private_bytes));
        findings.push(LagFinding::new(
            LagSeverity::Warning,
            "mcp-residue",
            "发现静置的 computer-use MCP 残留",
            format!(
                "{} 组、{} 个进程符合清理条件，占用 {} 私有内存。",
                mcp_candidates.len(),
                proc_total,
                format_bytes(mem_total)
            ),
            "先生成清理计划；核对保留组数、PID 和存活时间后提交确认令牌。",
            true,
            "mcp-residue",
        ));
    }

    let busy_weflow: Vec<&ProcessSnapshot> = input
        .we_flow
        .iter()
        .filter(|p| p.cpu_percent_one_core >= opts.we_flow_core_percent_threshold)
        .collect();
    if !busy_weflow.is_empty() {
        let title = match input.user_idle_confirmed {
            Some(true) => "WeFlow 静置采样 CPU 偏高",
            Some(false) => "WeFlow 活动场景 CPU 偏高",
            None => "WeFlow CPU 偏高（采样场景未确认）",
        };
        let scene = match input.user_idle_confirmed {
            Some(true) => "已确认静置",
            Some(false) => "检测到用户活动",
            None => "用户空闲边界缺失",
        };
        let rec = if input.user_idle_confirmed == Some(true) {
            "保存 WeFlow 内工作，随后退出或生成专清计划；退出后复测可验证关联。"
        } else {
            "保持一分钟无输入后复测；静置窗口仍持续偏高时再退出、更新或重装 WeFlow。"
        };
        let machine_sum: f64 = busy_weflow.iter().map(|p| p.cpu_percent_machine).sum();
        let one_core_sum: f64 = busy_weflow.iter().map(|p| p.cpu_percent_one_core).sum();
        findings.push(LagFinding::new(
            LagSeverity::Warning,
            "weflow-cpu",
            title,
            format!(
                "WeFlow 合计占用整机 {}%，折合单核 {}%；采样场景：{}。",
                format_f64_1(machine_sum),
                format_f64_1(one_core_sum),
                scene
            ),
            rec,
            true,
            "weflow",
        ));
    }

    add_process_leak_finding(
        &mut findings,
        input.processes,
        |p| {
            contains_ascii_ci(&p.name, "NVDisplay.Container")
                || contains_ascii_ci(&p.name, "nvcontainer")
                || contains_ascii_ci(&p.known_role, "NVIDIA")
        },
        "nvidia-container-leak",
        "NVIDIA Container 句柄或线程异常",
        "更新 NVIDIA 驱动与 NVIDIA App；显著增长时使用管理员权限重启 NVIDIA Display Container 服务。",
        "nvidia-container",
    );
    add_process_leak_finding(
        &mut findings,
        input.processes,
        |p| p.name.eq_ignore_ascii_case("svchost") && p.handle_count >= 10_000,
        "service-host-leak",
        "服务宿主句柄数异常",
        "在详细进程列表核对服务宿主；Delivery Optimization 可单独重启，远程桌面服务重启会断开会话。",
        "",
    );

    if input.physical_percent >= 85.0 || input.commit_percent >= 85.0 {
        findings.push(LagFinding::new(
            if input.physical_percent >= 95.0 || input.commit_percent >= 95.0 {
                LagSeverity::Critical
            } else {
                LagSeverity::Warning
            },
            "memory-pressure",
            "系统内存压力偏高",
            format!(
                "物理内存使用 {}%，提交使用 {}%。",
                format_f64_1(input.physical_percent),
                format_f64_1(input.commit_percent)
            ),
            "先处理进程和内核泄漏，再评估业务进程的真实内存需求。",
            false,
            "",
        ));
    }

    if input.memory_compression >= 2 * 1024 * 1024 * 1024 {
        findings.push(LagFinding::new(
            if input.memory_compression >= 4 * 1024 * 1024 * 1024 {
                LagSeverity::Warning
            } else {
                LagSeverity::Info
            },
            "memory-compression-high",
            "内存压缩占用偏高",
            format!(
                "Memory Compression 工作集为 {}。",
                format_bytes(input.memory_compression)
            ),
            "该数值说明系统此前经历过内存压力；先处理内核池与残留进程，再观察重启后的基线。",
            false,
            "",
        ));
    }

    findings
}

#[allow(clippy::too_many_arguments)]
pub fn build_system_health_findings(
    options: &LagCleanerOptions,
    signals: Option<&SystemSignalSummary>,
    drives: &[DriveSnapshot],
    gpu: &GpuSnapshot,
    stability: &StabilityEventSummary,
    context: Option<&SystemContextSnapshot>,
    processes: &[ProcessSnapshot],
    logical_processors: i32,
    coverage: &[ProbeCoverage],
) -> Vec<LagFinding> {
    let mut findings = Vec::new();
    let idle_confidence = if context.is_some_and(|c| c.is_user_idle) {
        FindingConfidence::High
    } else {
        FindingConfidence::Low
    };

    if let Some(ctx) = context
        && !ctx.is_user_idle
    {
        let mut f = LagFinding::new(
            LagSeverity::Info,
            "sample-active-session",
            "采样期间未满足静置条件",
            format!(
                "最近输入距采样约 {:.0} 秒，前台交互可能抬高 CPU、磁盘和 GPU 指标。",
                ctx.user_idle_seconds
            ),
            "关闭正在操作的窗口，保持至少一分钟无输入后执行深度扫描。",
            false,
            "",
        );
        f.domain = DiagnosticDomain::Responsiveness;
        f.confidence = FindingConfidence::High;
        f.score = 0;
        f.causal_chain = "用户输入活动 → 前台任务执行 → 当前采样只能作为活动场景证据".to_string();
        findings.push(f);
    }

    let disk_queue_threshold = (drives.len() as f64 * 2.0).max(8.0);
    if let Some(sig) = signals {
        if sig.average_cpu_percent >= options.cpu_sustained_warning_percent {
            let critical = sig.average_cpu_percent >= options.cpu_sustained_critical_percent;
            let mut f = LagFinding::new(
                if critical {
                    LagSeverity::Critical
                } else {
                    LagSeverity::Warning
                },
                "cpu-sustained",
                "整机 CPU 持续繁忙",
                format!("采样窗口平均 CPU {}%。", format_f64_1(sig.average_cpu_percent)),
                "按 CPU 前列进程和处理器队列继续定位；驱动时间偏高时优先排查 DPC/中断。",
                false,
                "",
            );
            f.domain = DiagnosticDomain::CpuScheduling;
            f.confidence = idle_confidence;
            f.score = if critical { 24 } else { 12 };
            f.causal_chain = "持续 CPU 占用 → 可运行线程争抢 → 交互延迟增加".to_string();
            findings.push(f);
        }

        if sig.peak_processor_queue_length >= f64::from(logical_processors.max(2)) {
            let mut f = LagFinding::new(
                LagSeverity::Warning,
                "cpu-run-queue",
                "处理器等待队列出现峰值",
                format!(
                    "处理器队列峰值 {}，逻辑处理器 {} 个。",
                    format_f64_1(sig.peak_processor_queue_length),
                    logical_processors
                ),
                "结合 CPU 前列、DPC/中断和电源计划判断计算负载或驱动抢占。",
                false,
                "",
            );
            f.domain = DiagnosticDomain::CpuScheduling;
            f.confidence = FindingConfidence::High;
            f.score = 14;
            f.causal_chain = "可运行线程数量超过调度容量 → 等待队列增长 → UI 响应变慢".to_string();
            findings.push(f);
        }

        if sig.peak_dpc_interrupt_percent >= options.dpc_interrupt_warning_percent {
            let critical =
                sig.peak_dpc_interrupt_percent >= options.dpc_interrupt_warning_percent * 2.0;
            let mut f = LagFinding::new(
                if critical {
                    LagSeverity::Critical
                } else {
                    LagSeverity::Warning
                },
                "dpc-interrupt-pressure",
                "驱动 DPC/中断时间偏高",
                format!(
                    "同一采样间隔内 DPC 与中断时间平均 {}%、峰值合计 {}%。",
                    format_f64_1(sig.average_dpc_interrupt_percent),
                    format_f64_1(sig.peak_dpc_interrupt_percent)
                ),
                "使用 WPR 的 DPC/ISR profile 定位网卡、存储、USB 或显卡驱动；更新前保留当前报告。",
                false,
                "",
            );
            f.domain = DiagnosticDomain::KernelDrivers;
            f.confidence = FindingConfidence::High;
            f.score = 20;
            f.remediation_risk = RemediationRisk::RestartRequired;
            f.causal_chain =
                "驱动中断/DPC 占用 CPU → 普通线程被推迟 → 鼠标、音频与窗口出现卡顿".to_string();
            findings.push(f);
        }

        if sig.peak_pages_input_per_second >= options.hard_paging_warning_pages_per_second {
            let mut f = LagFinding::new(
                LagSeverity::Warning,
                "hard-paging",
                "硬分页活动明显",
                format!(
                    "Pages Input/sec 平均 {}，峰值 {}。",
                    format_f64_1(sig.average_pages_input_per_second),
                    format_f64_1(sig.peak_pages_input_per_second)
                ),
                "结合提交内存、内存前列和磁盘延迟确认换页主因，避免通过强制清空工作集制造更多缺页。",
                false,
                "",
            );
            f.domain = DiagnosticDomain::Memory;
            f.confidence = FindingConfidence::High;
            f.score = 15;
            f.causal_chain = "工作集页被换出 → 访问触发磁盘读入 → 前台线程等待存储 I/O".to_string();
            findings.push(f);
        }

        if sig.peak_disk_latency_milliseconds >= options.disk_latency_warning_milliseconds
            || (sig.peak_disk_queue_length >= disk_queue_threshold
                && sig.average_disk_busy_percent >= 75.0)
        {
            let critical =
                sig.peak_disk_latency_milliseconds >= options.disk_latency_critical_milliseconds;
            let mut f = LagFinding::new(
                if critical {
                    LagSeverity::Critical
                } else {
                    LagSeverity::Warning
                },
                "disk-latency",
                "存储延迟或队列偏高",
                format!(
                    "传输延迟平均 {} ms、峰值 {} ms，队列峰值 {}。",
                    format_f64_1(sig.average_disk_latency_milliseconds),
                    format_f64_1(sig.peak_disk_latency_milliseconds),
                    format_f64_1(sig.peak_disk_queue_length)
                ),
                "查看进程读写前列并核对最近存储事件；持续超时需检查磁盘健康、控制器和驱动。",
                false,
                "",
            );
            f.domain = DiagnosticDomain::Storage;
            f.confidence = FindingConfidence::High;
            f.score = if critical { 24 } else { 14 };
            f.causal_chain = "磁盘请求等待 → 应用同步 I/O 阻塞 → 窗口与文件操作停顿".to_string();
            findings.push(f);
        }
    }

    for drive in drives
        .iter()
        .filter(|d| d.is_system_drive && d.free_percent < options.system_drive_free_warning_percent)
    {
        let critical = drive.free_percent < 5.0;
        let mut f = LagFinding::new(
            if critical {
                LagSeverity::Critical
            } else {
                LagSeverity::Warning
            },
            "system-drive-low-space",
            "系统盘可用空间不足",
            format!(
                "{} 剩余 {}，占 {}%。",
                drive.name,
                format_bytes(drive.free_bytes),
                format_f64_1(drive.free_percent)
            ),
            "释放可确认的大文件与应用缓存，保留系统更新、页面文件和崩溃转储所需空间。",
            false,
            "",
        );
        f.domain = DiagnosticDomain::Storage;
        f.confidence = FindingConfidence::High;
        f.score = if critical { 18 } else { 10 };
        findings.push(f);
    }

    if gpu.status == MeasurementStatus::Available
        && context.is_some_and(|c| c.is_user_idle)
        && (gpu.utilization_percent >= 80.0 || gpu.temperature_celsius >= 85.0)
    {
        let mut f = LagFinding::new(
            if gpu.temperature_celsius >= 92.0 {
                LagSeverity::Critical
            } else {
                LagSeverity::Warning
            },
            "gpu-idle-pressure",
            "静置 GPU 负载或温度偏高",
            format!(
                "{} 利用率 {}%，温度 {} °C，显存 {} / {}。",
                gpu.adapter,
                format_f64_1(gpu.utilization_percent),
                format_f64_1(gpu.temperature_celsius),
                format_bytes(gpu.dedicated_memory_used_bytes),
                format_bytes(gpu.dedicated_memory_total_bytes)
            ),
            "检查占用 GPU 的窗口、录屏、浏览器与 NVIDIA Container；驱动重置记录存在时更新或回滚显卡驱动。",
            false,
            "",
        );
        f.domain = DiagnosticDomain::Graphics;
        f.confidence = FindingConfidence::Medium;
        f.score = 14;
        findings.push(f);
    }

    let mut io_procs: Vec<&ProcessSnapshot> = processes
        .iter()
        .filter(|p| p.read_bytes_per_second + p.write_bytes_per_second >= 50.0 * 1024.0 * 1024.0)
        .collect();
    io_procs.sort_by(|a, b| {
        (b.read_bytes_per_second + b.write_bytes_per_second)
            .total_cmp(&(a.read_bytes_per_second + a.write_bytes_per_second))
    });
    io_procs.truncate(3);
    if !io_procs.is_empty() {
        let disk_corr = signals.is_some_and(|s| {
            s.peak_disk_latency_milliseconds >= options.disk_latency_warning_milliseconds
                || s.average_disk_busy_percent >= 75.0
        });
        let evidence = io_procs
            .iter()
            .map(|p| {
                let bps = (p.read_bytes_per_second + p.write_bytes_per_second).max(0.0) as u64;
                format!("{}({}) {}/s", p.name, p.process_id, format_bytes(bps))
            })
            .collect::<Vec<_>>()
            .join("；");
        let mut f = LagFinding::new(
            if disk_corr {
                LagSeverity::Warning
            } else {
                LagSeverity::Info
            },
            "process-io-pressure",
            "进程读写活动偏高",
            evidence,
            "该计数包含文件系统缓存路径。核对同步、索引、下载或构建任务，并结合磁盘延迟确认物理存储瓶颈。",
            false,
            "",
        );
        f.domain = DiagnosticDomain::Storage;
        f.confidence = if disk_corr {
            idle_confidence
        } else {
            FindingConfidence::Medium
        };
        f.score = if disk_corr { 10 } else { 2 };
        findings.push(f);
    }

    let mut growing: Vec<&ProcessSnapshot> = processes
        .iter()
        .filter(|p| {
            p.handle_count_delta >= 1_000
                || p.thread_count_delta >= 100
                || p.private_bytes_delta >= 512 * 1024 * 1024
        })
        .collect();
    growing.sort_by(|a, b| {
        (b.handle_count_delta + b.thread_count_delta)
            .cmp(&(a.handle_count_delta + a.thread_count_delta))
    });
    growing.truncate(5);
    if !growing.is_empty() {
        let evidence = growing
            .iter()
            .map(|p| {
                format!(
                    "{}({}) 句柄 {}、线程 {}、私有提交 {}",
                    p.name,
                    p.process_id,
                    format_signed_commas(i64::from(p.handle_count_delta)),
                    format_signed_commas(i64::from(p.thread_count_delta)),
                    format_signed_bytes(p.private_bytes_delta)
                )
            })
            .collect::<Vec<_>>()
            .join("；");
        let mut f = LagFinding::new(
            LagSeverity::Warning,
            "process-growth",
            "采样窗口内出现快速资源增长",
            evidence,
            "执行深度扫描确认增长持续性；重复出现时修复对应进程的退出、句柄或线程清理逻辑。",
            false,
            "",
        );
        f.domain = DiagnosticDomain::BackgroundProcesses;
        f.confidence = FindingConfidence::High;
        f.score = 16;
        f.causal_chain = "对象持续创建且未释放 → 内核/提交资源增长 → 调度与内存压力逐步升高".to_string();
        findings.push(f);
    }

    let rel_total = stability.hardware_error_count
        + stability.storage_error_count
        + stability.display_reset_count
        + stability.resource_exhaustion_count
        + stability.application_hang_count;
    let rel_avail = coverage
        .iter()
        .find(|c| c.probe == "reliability-events")
        .is_some_and(|c| {
            matches!(
                c.status,
                MeasurementStatus::Available | MeasurementStatus::Partial
            )
        });
    if rel_avail && rel_total > 0 {
        let storage_corr = signals.is_some_and(|s| {
            s.peak_disk_latency_milliseconds >= options.disk_latency_warning_milliseconds
                || s.peak_disk_queue_length >= disk_queue_threshold
        });
        let driver_corr = signals
            .is_some_and(|s| s.peak_dpc_interrupt_percent >= options.dpc_interrupt_warning_percent);
        let display_corr = gpu.status == MeasurementStatus::Available
            && (gpu.utilization_percent >= 80.0 || gpu.temperature_celsius >= 85.0);
        let critical = stability.hardware_error_count > 0
            || (stability.storage_error_count >= 3 && storage_corr);
        let any_corr = storage_corr || driver_corr || display_corr;
        let mut f = LagFinding::new(
            if critical {
                LagSeverity::Critical
            } else {
                LagSeverity::Warning
            },
            "reliability-events",
            "事件日志存在与卡顿相关的稳定性证据",
            format!(
                "硬件 {}、存储 {}、显示重置 {}、资源耗尽 {}、应用挂起 {}；{}。",
                stability.hardware_error_count,
                stability.storage_error_count,
                stability.display_reset_count,
                stability.resource_exhaustion_count,
                stability.application_hang_count,
                stability.window
            ),
            "打开报告核对 Provider 与 Event ID；硬件、存储或显示错误应优先处理驱动和设备稳定性。",
            false,
            "",
        );
        f.domain = DiagnosticDomain::SystemReliability;
        f.confidence = if any_corr {
            FindingConfidence::High
        } else {
            FindingConfidence::Medium
        };
        f.score = if critical {
            24
        } else if any_corr {
            12
        } else {
            6
        };
        f.causal_chain = if any_corr {
            "近期关键事件与当前采样信号同时出现 → 设备或驱动稳定性风险提高"
        } else {
            "近期关键事件存在 → 当前短窗口未复现对应性能信号 → 需要延长采样确认"
        }
        .to_string();
        findings.push(f);
    }

    if let Some(ctx) = context {
        if ctx.startup_entry_count >= 30 {
            let mut f = LagFinding::new(
                LagSeverity::Info,
                "startup-density",
                "启动项数量较多",
                format!("当前用户与系统启动入口合计约 {} 项。", ctx.startup_entry_count),
                "仅对多次扫描中持续消耗 CPU、I/O 或内存的启动项执行隔离；保留恢复记录。",
                false,
                "",
            );
            f.domain = DiagnosticDomain::BackgroundProcesses;
            f.confidence = FindingConfidence::Medium;
            f.score = 3;
            findings.push(f);
        }
        if ctx.pending_reboot {
            let mut f = LagFinding::new(
                LagSeverity::Info,
                "pending-reboot",
                "系统存在待完成的重启事务",
                "组件服务、Windows Update 或文件替换标记表明系统等待重启。",
                "保存工作后安排重启，再以相同采样窗口建立新基线。",
                false,
                "",
            );
            f.domain = DiagnosticDomain::SystemReliability;
            f.confidence = FindingConfidence::High;
            f.score = 2;
            f.remediation_risk = RemediationRisk::RestartRequired;
            findings.push(f);
        }
    }

    findings
}

#[allow(clippy::too_many_arguments)]
pub fn build_supplemental_findings(
    kernel_total_bytes: u64,
    pool_tags: &[PoolTagSnapshot],
    system_handle_types: &[HandleTypeSnapshot],
    file_access: &[FileHandleAccessSnapshot],
    file_attribution: Option<&SystemFileHandleAttribution>,
    file_path_groups: &[crate::models::FileHandlePathGroupSnapshot],
    filters: &[FileSystemFilterSnapshot],
    windows: &[WindowResponsivenessSnapshot],
) -> Vec<LagFinding> {
    let mut findings = Vec::new();
    let hung: Vec<&WindowResponsivenessSnapshot> =
        windows.iter().filter(|w| w.hung_window_count > 0).collect();
    if !hung.is_empty() {
        let evidence = hung
            .iter()
            .map(|w| {
                format!(
                    "{}({}) {}/{} 个窗口触发 Windows 五秒消息泵超时判据",
                    w.process_name, w.process_id, w.hung_window_count, w.visible_window_count
                )
            })
            .collect::<Vec<_>>()
            .join("；");
        let mut f = LagFinding::new(
            LagSeverity::Warning,
            "hung-visible-windows",
            "检测到疑似无响应的用户窗口",
            evidence,
            "先保存其他应用工作并观察；重复扫描仍命中时，再结束对应应用进程并核对存储与驱动事件。",
            false,
            "",
        );
        f.domain = DiagnosticDomain::Responsiveness;
        f.confidence = FindingConfidence::Medium;
        f.score = 12;
        f.causal_chain = "用户窗口超过系统消息泵响应阈值 → 前台交互可能无法处理 → 用户感知为卡死".to_string();
        findings.push(f);
    }

    if kernel_total_bytes >= 2 * 1024 * 1024 * 1024 && !pool_tags.is_empty() {
        let mut tags: Vec<&PoolTagSnapshot> = pool_tags.iter().collect();
        tags.sort_by(|a, b| b.total_bytes.cmp(&a.total_bytes));
        let evidence = tags
            .iter()
            .take(6)
            .map(|t| {
                format!(
                    "{} {}（分页 {}，非分页 {}）",
                    t.tag,
                    format_bytes(t.total_bytes),
                    format_bytes(t.paged_bytes),
                    format_bytes(t.non_paged_bytes)
                )
            })
            .collect::<Vec<_>>()
            .join("；");
        let mut f = LagFinding::new(
            LagSeverity::Info,
            "kernel-pool-tags",
            "已采集内核池主要标签",
            evidence,
            "将高占用标签与 PoolMon 的驱动映射对照；保留重启前后报告，比较同一标签的增长量。",
            false,
            "",
        );
        f.domain = DiagnosticDomain::KernelDrivers;
        f.confidence = FindingConfidence::High;
        f.score = 0;
        f.causal_chain = "内核池总量异常 → 标签聚合定位主要分配来源 → 映射驱动后开展复测".to_string();
        findings.push(f);
    }

    if !system_handle_types.is_empty() {
        let mut types: Vec<&HandleTypeSnapshot> = system_handle_types.iter().collect();
        types.sort_by(|a, b| b.system_handle_count.cmp(&a.system_handle_count));
        let evidence = types
            .iter()
            .take(8)
            .map(|t| {
                format!(
                    "{} {}（{}%）",
                    t.type_name,
                    format_u64_commas(t.system_handle_count),
                    format_f64_1(t.system_share_percent)
                )
            })
            .collect::<Vec<_>>()
            .join("；");
        let mut f = LagFinding::new(
            LagSeverity::Info,
            "system-handle-breakdown",
            "已拆分 System 句柄对象类型",
            evidence,
            "保留重启前后和定时扫描的类型分布；同一类型持续增长时，再按对象类型选择 ETW、服务隔离或驱动排查路径。",
            false,
            "",
        );
        f.domain = DiagnosticDomain::KernelDrivers;
        f.confidence = FindingConfidence::High;
        f.score = 0;
        f.causal_chain = "PID 4 句柄总量异常 → 按内核对象类型聚合 → 将排查范围缩小到对应子系统".to_string();
        findings.push(f);

        let dominant = types[0];
        if dominant.system_handle_count >= 100_000 && dominant.system_share_percent >= 35.0 {
            let corr = handle_type_pool_correlation(&dominant.type_name, pool_tags);
            let mut f = LagFinding::new(
                LagSeverity::Warning,
                "system-handles-dominant-type",
                format!("System 句柄集中于 {}", dominant.type_name),
                format!(
                    "{} 占 PID 4 的 {} 个句柄（{}%）；全机同类型共 {} 个。{}",
                    dominant.type_name,
                    format_u64_commas(dominant.system_handle_count),
                    format_f64_1(dominant.system_share_percent),
                    format_u64_commas(dominant.all_process_handle_count),
                    corr
                ),
                handle_type_recommendation(&dominant.type_name),
                false,
                "",
            );
            f.domain = DiagnosticDomain::KernelDrivers;
            f.confidence = FindingConfidence::High;
            f.score = 6;
            f.causal_chain = format!(
                "PID 4 句柄异常 → {} 类型形成主导占比 → 优先检查该对象类型关联的系统组件",
                dominant.type_name
            );
            findings.push(f);
        }
    }

    if !file_access.is_empty() {
        let evidence = file_access
            .iter()
            .take(8)
            .map(|a| {
                format!(
                    "0x{:08x} {}：{}（{}%）",
                    a.granted_access_mask,
                    a.rights,
                    format_u64_commas(a.handle_count),
                    format_f64_1(a.share_percent)
                )
            })
            .collect::<Vec<_>>()
            .join("；");
        let mut f = LagFinding::new(
            LagSeverity::Info,
            "system-file-handle-access",
            "已拆分 System File 句柄访问模式",
            evidence,
            "访问掩码能区分数据读写、元数据查询和同步用途；结合路径采样与过滤驱动候选判断创建链。",
            false,
            "",
        );
        f.domain = DiagnosticDomain::KernelDrivers;
        f.confidence = FindingConfidence::High;
        f.score = 0;
        f.causal_chain = "File 对象形成主导 → 按 GrantedAccess 精确聚合 → 区分数据 I/O、元数据与同步句柄".to_string();
        findings.push(f);

        let dominant = &file_access[0];
        if dominant.handle_count >= 100_000 && dominant.share_percent >= 90.0 {
            let mut f = LagFinding::new(
                LagSeverity::Warning,
                "system-handles-file-access-uniform",
                "System File 句柄呈现单一访问模式",
                format!(
                    "0x{:08x} {} 占 {} 个句柄（{:.2}%）。",
                    dominant.granted_access_mask,
                    dominant.rights,
                    format_u64_commas(dominant.handle_count),
                    dominant.share_percent
                ),
                "高度一致的访问掩码表明句柄可能来自同一重复打开路径；优先围绕过滤驱动、容器文件链和只读扫描组件做重启前后对照。",
                false,
                "",
            );
            f.domain = DiagnosticDomain::KernelDrivers;
            f.confidence = FindingConfidence::Medium;
            f.score = 3;
            f.causal_chain = "File 句柄异常 → 绝大多数句柄使用同一 GrantedAccess → 单一创建路径或同类过滤操作成为重点".to_string();
            findings.push(f);
        }
    }

    if let Some(attr) = file_attribution {
        if attr.requires_administrator {
            let mut f = LagFinding::new(
                LagSeverity::Info,
                "system-file-path-attribution-permission",
                "File 路径归因需要管理员诊断令牌",
                attr.summary.clone(),
                "以管理员权限运行本工具后执行「管理员 File 归因」即可进行有界只读路径采样（最多 512 个句柄）。",
                false,
                "",
            );
            f.domain = DiagnosticDomain::KernelDrivers;
            f.confidence = FindingConfidence::High;
            f.score = 0;
            f.causal_chain = "PID 4 File 句柄 → DuplicateHandle 需要 PROCESS_DUP_HANDLE → 当前标准令牌被系统拒绝".to_string();
            findings.push(f);
        } else if !file_path_groups.is_empty() {
            let evidence = file_path_groups
                .iter()
                .take(8)
                .map(|g| {
                    format!(
                        "{} [{}] {}（{}%）",
                        g.path_group,
                        g.file_kind,
                        g.sample_count,
                        format_f64_1(g.sample_share_percent)
                    )
                })
                .collect::<Vec<_>>()
                .join("；");
            let mut f = LagFinding::new(
                LagSeverity::Info,
                "system-file-path-attribution",
                "已抽样解析 System File 路径来源",
                evidence,
                "将占比最高的卷和目录与过滤器实例、服务状态及文件 I/O 事件对照。",
                false,
                "",
            );
            f.domain = DiagnosticDomain::KernelDrivers;
            f.confidence = FindingConfidence::Medium;
            f.score = 0;
            f.causal_chain = "均匀抽样 PID 4 File 句柄 → 复制到诊断进程 → 按打开路径和设备类型聚合".to_string();
            findings.push(f);
        }
    }

    if !filters.is_empty() {
        let evidence = filters
            .iter()
            .filter(|fl| fl.running)
            .take(8)
            .map(|fl| {
                format!(
                    "{} [{}] {}：{}",
                    fl.service_name, fl.load_order_group, fl.likelihood, fl.evidence
                )
            })
            .collect::<Vec<_>>()
            .join("；");
        let mut f = LagFinding::new(
            LagSeverity::Info,
            "file-system-filter-inventory",
            "已采集文件系统过滤驱动来源候选",
            evidence,
            "该清单表示注册和运行状态，无法单独证明某个过滤器创建了目标 File 句柄；结合重启前后增长、卷实例和路径样本确认。",
            false,
            "",
        );
        f.domain = DiagnosticDomain::KernelDrivers;
        f.confidence = FindingConfidence::High;
        f.score = 0;
        f.causal_chain = "File 句柄异常 → 枚举注册过滤器、驱动二进制和运行状态 → 建立可验证的来源候选集".to_string();
        findings.push(f);

        if let Some(strong) = filters
            .iter()
            .find(|fl| fl.running && fl.likelihood == "强相关候选")
        {
            let mut f = LagFinding::new(
                LagSeverity::Warning,
                "system-handles-file-source-candidate",
                format!("文件过滤来源强相关候选：{}", strong.service_name),
                format!(
                    "{}；驱动 {}；{}",
                    strong.display_name, strong.driver_path, strong.evidence
                ),
                format!(
                    "先重启建立基线；若 File 句柄和关联 Pool Tag 再次增长，围绕 {} 的容器、隔离或卷实例做启停对照，避免直接卸载内核驱动。",
                    strong.service_name
                ),
                false,
                "",
            );
            f.domain = DiagnosticDomain::KernelDrivers;
            f.confidence = FindingConfidence::Medium;
            f.score = 4;
            f.remediation_risk = RemediationRisk::RestartRequired;
            f.causal_chain = "File 句柄占主导 → 相关 Pool Tag 同步异常 → 运行中的过滤驱动形成强相关候选".to_string();
            findings.push(f);
        }
    }

    findings
}

pub fn enrich_finding(mut finding: LagFinding) -> LagFinding {
    if finding.domain == DiagnosticDomain::SystemReliability {
        if finding.code.starts_with("kernel-")
            || finding.code.starts_with("system-handles")
            || finding.code.contains("nvidia-container")
        {
            finding.domain = DiagnosticDomain::KernelDrivers;
        } else if finding.code.starts_with("memory-") {
            finding.domain = DiagnosticDomain::Memory;
        } else if finding.code.starts_with("mcp-")
            || finding.code.starts_with("process-")
            || finding.code.starts_with("weflow-")
            || finding.code.starts_with("service-host")
        {
            finding.domain = DiagnosticDomain::BackgroundProcesses;
        }
    }
    if finding.score == 10 {
        finding.score = match finding.severity {
            LagSeverity::Critical => 24,
            LagSeverity::Warning => 12,
            LagSeverity::Info => 0,
        };
    }
    if finding.remediation_risk == RemediationRisk::ReadOnly {
        finding.remediation_risk = if finding.can_clean {
            RemediationRisk::High
        } else if finding.code.starts_with("kernel-")
            || finding.code.starts_with("system-handles")
        {
            RemediationRisk::RestartRequired
        } else {
            RemediationRisk::ReadOnly
        };
    }
    finding
}

pub fn critical_coverage_complete(
    coverage: &[ProbeCoverage],
    signals: Option<&SystemSignalSummary>,
    context: Option<&SystemContextSnapshot>,
) -> bool {
    const REQUIRED: [&str; 7] = [
        "pdh",
        "drive-space",
        "user-idle",
        "pending-reboot",
        "startup-items",
        "reliability-events",
        "window-responsiveness",
    ];
    signals.is_some()
        && context.is_some()
        && REQUIRED.iter().all(|name| {
            coverage
                .iter()
                .find(|c| c.probe == *name)
                .is_some_and(|c| c.status == MeasurementStatus::Available)
        })
}

pub fn build_coverage_incomplete_finding(
    coverage: &[ProbeCoverage],
    signals: Option<&SystemSignalSummary>,
    context: Option<&SystemContextSnapshot>,
) -> LagFinding {
    const LABELS: [(&str, &str); 7] = [
        ("pdh", "性能计数器"),
        ("drive-space", "磁盘空间"),
        ("user-idle", "用户空闲边界"),
        ("pending-reboot", "待重启状态"),
        ("startup-items", "启动项"),
        ("reliability-events", "稳定性事件"),
        ("window-responsiveness", "窗口响应性"),
    ];
    let mut missing = Vec::new();
    for (key, label) in LABELS {
        let status = coverage.iter().find(|c| c.probe == key).map(|c| c.status);
        if status != Some(MeasurementStatus::Available) {
            let state_text = match status {
                Some(MeasurementStatus::Partial) => "部分采集",
                Some(MeasurementStatus::Unavailable) => "未采集或失败",
                _ => "未采集",
            };
            missing.push(format!("{label}（{state_text}）"));
        }
    }
    if signals.is_none() && !missing.iter().any(|m| m.starts_with("性能计数器")) {
        missing.push("关键性能指标（未采集完整）".to_string());
    }
    if context.is_none()
        && !missing.iter().any(|m| {
            m.starts_with("用户空闲边界")
                || m.starts_with("待重启状态")
                || m.starts_with("启动项")
        })
    {
        missing.push("系统上下文（未采集完整）".to_string());
    }
    let mut f = LagFinding::new(
        LagSeverity::Warning,
        "diagnostic-coverage-incomplete",
        "关键测量未采集完整",
        format!(
            "以下项目缺少完整覆盖：{}。当前报告不会给出健康基线结论。",
            missing.join("、")
        ),
        "重试扫描；持续缺失时检查性能计数器、事件日志权限与系统服务状态。",
        false,
        "",
    );
    f.domain = DiagnosticDomain::SystemReliability;
    f.confidence = FindingConfidence::High;
    f.score = 0;
    f.causal_chain = "关键探针缺失 → 阈值无法验证 → 健康结论被暂停".to_string();
    f
}

pub fn build_recommendations(
    findings: &[LagFinding],
    kernel_total_bytes: u64,
    system_handles: u32,
) -> Vec<String> {
    let mut recs = Vec::new();
    if findings
        .iter()
        .any(|f| matches!(f.code.as_str(), "kernel-pool-critical" | "system-handles-critical"))
    {
        recs.push("立即保存工作并重启 Windows，清空内核池与泄漏句柄。".to_string());
    }
    if findings.iter().any(|f| f.code == "mcp-residue") {
        recs.push("执行 mcp-residue 两阶段清理，并修复 computer-use MCP 的退出回收。".to_string());
    }
    if findings
        .iter()
        .any(|f| matches!(f.code.as_str(), "process-count-critical" | "process-count-warning"))
    {
        recs.push("按后台进程拆分核对数量前列；仅对有可信身份和退出证据的目标执行处理，完成后重新扫描验证。".to_string());
    }
    if findings.iter().any(|f| f.code == "weflow-cpu") {
        recs.push("退出 WeFlow 后重新采样；CPU 恢复即可确认主因。".to_string());
    }
    if kernel_total_bytes >= 2 * 1024 * 1024 * 1024 || system_handles >= 500_000 {
        recs.push("重启后每天保留一份报告；内核池或句柄持续增长时比较 PoolMon 标签。".to_string());
    }
    if recs.is_empty() {
        recs.push("保留报告并在下一次卡顿时重复 3–5 秒采样。".to_string());
    }
    recs
}

fn add_process_leak_finding(
    findings: &mut Vec<LagFinding>,
    processes: &[ProcessSnapshot],
    selector: impl Fn(&ProcessSnapshot) -> bool,
    code: &str,
    title: &str,
    recommendation: &str,
    cleanup_action: &str,
) {
    let matches: Vec<&ProcessSnapshot> = processes
        .iter()
        .filter(|p| selector(p) && (p.handle_count >= 10_000 || p.thread_count >= 1_000))
        .collect();
    if matches.is_empty() {
        return;
    }
    let critical = matches
        .iter()
        .any(|p| p.handle_count >= 50_000 || p.thread_count >= 10_000);
    let evidence = matches
        .iter()
        .map(|p| {
            let role = if p.known_role.is_empty() {
                String::new()
            } else {
                format!(" [{}]", p.known_role)
            };
            format!(
                "{}({}){} 句柄 {}、线程 {}",
                p.name,
                p.process_id,
                role,
                format_u64_commas(p.handle_count.max(0) as u64),
                format_u64_commas(p.thread_count.max(0) as u64)
            )
        })
        .collect::<Vec<_>>()
        .join("; ");
    findings.push(LagFinding::new(
        if critical {
            LagSeverity::Critical
        } else {
            LagSeverity::Warning
        },
        code,
        title,
        evidence,
        recommendation,
        !cleanup_action.is_empty(),
        cleanup_action,
    ));
}

fn format_process_breakdown(breakdown: &[ProcessBreakdownSnapshot]) -> String {
    if breakdown.is_empty() {
        return "未取得可归类进程样本".to_string();
    }
    breakdown
        .iter()
        .take(5)
        .map(|item| {
            format!(
                "{} ×{}（线程 {}，私有提交 {}）",
                item.name,
                format_u64_commas(item.process_count.max(0) as u64),
                format_u64_commas(item.thread_count.max(0) as u64),
                format_bytes(item.private_bytes)
            )
        })
        .collect::<Vec<_>>()
        .join("；")
}

fn build_process_count_recommendation(
    mcp_candidates: &[&McpProcessGroup],
    process_breakdown: &[ProcessBreakdownSnapshot],
) -> String {
    if !mcp_candidates.is_empty() {
        return format!(
            "先查看下方进程拆分；当前有 {} 组可信 MCP 残留，可生成“清理旧 MCP 会话”计划，仅处理已校验的 PID。其余高频进程按名称、服务角色和线程数逐项核查，避免批量结束 svchost。",
            mcp_candidates.len()
        );
    }
    if !process_breakdown.is_empty() {
        "先查看下方进程拆分，按进程名、服务角色和线程数定位来源；当前没有可信自动清理目标。逐项退出重复拉起的托盘、服务或开发工具后复测，避免批量结束 svchost 等系统宿主。".to_string()
    } else {
        "进程明细采集不足，先重试深度扫描；获得拆分后再按进程名、服务角色和线程数定位来源。避免批量结束 svchost 等系统宿主。".to_string()
    }
}

fn build_process_count_causal_chain(
    process_count: u32,
    threshold: u32,
    process_breakdown: &[ProcessBreakdownSnapshot],
) -> String {
    let leading = if process_breakdown.is_empty() {
        "进程族明细缺失".to_string()
    } else {
        process_breakdown
            .iter()
            .take(3)
            .map(|item| format!("{} ×{}", item.name, format_u64_commas(item.process_count.max(0) as u64)))
            .collect::<Vec<_>>()
            .join("、")
    };
    format!(
        "进程总数 {} ≥ {} → 数量前列为 {} → 按进程族、服务归属和退出回收逐项核查",
        format_u64_commas(u64::from(process_count)),
        format_u64_commas(u64::from(threshold)),
        leading
    )
}

fn handle_type_pool_correlation(type_name: &str, pool_tags: &[PoolTagSnapshot]) -> String {
    if !type_name.eq_ignore_ascii_case("File") {
        return String::new();
    }
    const FS_TAGS: [&str; 9] = [
        "FMfn", "File", "FMfc", "FMwi", "FMsl", "FOCX", "Ntfs", "NtfF", "NtfC",
    ];
    let mut matches: Vec<&PoolTagSnapshot> = pool_tags
        .iter()
        .filter(|t| FS_TAGS.iter().any(|k| k.eq_ignore_ascii_case(&t.tag)))
        .collect();
    matches.sort_by(|a, b| b.total_bytes.cmp(&a.total_bytes));
    matches.truncate(6);
    if matches.is_empty() {
        return String::new();
    }
    let joined = matches
        .iter()
        .map(|m| format!("{} {}", m.tag, format_bytes(m.total_bytes)))
        .collect::<Vec<_>>()
        .join("、");
    format!(" 同次文件系统相关池标签：{joined}。")
}

fn handle_type_recommendation(type_name: &str) -> String {
    match type_name.to_ascii_uppercase().as_str() {
        "EVENT" => "优先检查服务、驱动和远程会话的同步对象增长；记录重启前后 Event 数，并通过按服务隔离复测定位创建源。".to_string(),
        "FILE" => "优先检查文件系统过滤驱动、杀毒、同步、索引与备份链；结合 Pool Tag、Filter Manager 清单和重启前后增长量定位。".to_string(),
        "THREAD" => "优先检查线程对象泄漏与高频进程退出；对照进程/线程总量、服务 PID 和对象增长趋势。".to_string(),
        "PROCESS" => "优先检查进程对象回收、作业对象和长期持有进程句柄的系统组件；对照进程创建/退出事件。".to_string(),
        "KEY" => "优先检查注册表监控、策略、杀毒与配置服务的句柄增长；分服务复测并保留类型趋势。".to_string(),
        "SECTION" => "优先检查共享内存、映像映射、容器和图形组件；结合提交内存、GPU 及容器状态复测。".to_string(),
        "IOCOMPLETION" => "优先检查高并发 I/O 服务、网络栈和完成端口回收；结合 AFD、文件与网络 Pool Tag 变化。".to_string(),
        "ALPC PORT" => "优先检查服务 IPC、COM/RPC 和容器通信端点增长；按服务重启前后比较 ALPC Port 数。".to_string(),
        "DESKTOP" | "WINDOWSTATION" => "优先检查远程桌面、交互会话、NVIDIA Container 和 GUI 子系统；对照会话数量及服务重启前后变化。".to_string(),
        _ => format!("持续采样 {type_name} 类型增长率，并结合对应内核对象、服务和驱动事件定位创建源。"),
    }
}
