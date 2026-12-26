//! Cross-platform diagnostic provider abstraction and offline fixture pipeline.
//!
//! Allows the full findings/scoring/coverage/trend/report pipeline to be executed
//! deterministically against offline provider fixtures without running live OS commands.

#![cfg(feature = "backend")]

use std::collections::HashSet;

use anyhow::Result;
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
    SystemFileHandleAttribution, SystemSignalSample, WindowResponsivenessSnapshot,
};
use crate::parsers::summarize_system_signals;
use crate::trend::{apply_history, sort_findings};

/// One process record supplied by a live or offline diagnostic provider.
#[derive(Debug, Clone, Default)]
pub struct ProviderProcessRecord {
    pub public: ProcessSnapshot,
    pub executable_path: String,
    pub command_line: String,
}

/// Complete raw inputs collected by a [`DiagnosticProvider`].
#[derive(Debug, Clone, Default)]
pub struct DiagnosticSnapshotInputs {
    pub captured_at_utc: String,
    pub sample_seconds: f64,
    pub logical_processor_count: i32,
    pub fallback_total_cpu_percent: f64,
    pub physical_total_bytes: u64,
    pub physical_available_bytes: u64,
    pub commit_total_bytes: u64,
    pub commit_limit_bytes: u64,
    pub kernel_paged_bytes: u64,
    pub kernel_non_paged_bytes: u64,
    pub kernel_total_bytes: u64,
    pub total_handle_count: u32,
    pub process_count: u32,
    pub thread_count: u32,
    pub uptime_days: f64,
    pub processes: Vec<ProviderProcessRecord>,
    pub signal_samples: Vec<SystemSignalSample>,
    pub drives: Vec<DriveSnapshot>,
    pub gpu: GpuSnapshot,
    pub stability_events: StabilityEventSummary,
    pub system_context: Option<SystemContextSnapshot>,
    pub coverage: Vec<ProbeCoverage>,
    pub pool_tags: Vec<PoolTagSnapshot>,
    pub system_handle_types: Vec<HandleTypeSnapshot>,
    pub system_file_handle_access: Vec<FileHandleAccessSnapshot>,
    pub system_file_attribution: Option<SystemFileHandleAttribution>,
    pub system_file_path_groups: Vec<FileHandlePathGroupSnapshot>,
    pub file_system_filters: Vec<FileSystemFilterSnapshot>,
    pub file_system_filter_instances: Vec<FileSystemFilterInstanceSnapshot>,
    pub window_responsiveness: Vec<WindowResponsivenessSnapshot>,
}

/// Provider abstraction decoupling diagnostic evaluation from live Win32/CLI probes.
pub trait DiagnosticProvider: Send + Sync {
    fn collect(
        &self,
        options: &LagCleanerOptions,
        cancel: &CancellationToken,
    ) -> Result<DiagnosticSnapshotInputs>;
}

/// Offline fixture provider returning deterministic caller-supplied inputs with zero side effects.
#[derive(Debug, Clone)]
pub struct FixtureDiagnosticProvider {
    pub inputs: DiagnosticSnapshotInputs,
}

impl FixtureDiagnosticProvider {
    pub fn new(inputs: DiagnosticSnapshotInputs) -> Self {
        Self { inputs }
    }
}

impl DiagnosticProvider for FixtureDiagnosticProvider {
    fn collect(
        &self,
        _options: &LagCleanerOptions,
        cancel: &CancellationToken,
    ) -> Result<DiagnosticSnapshotInputs> {
        if cancel.is_cancelled() {
            anyhow::bail!("[operation.timeout] 诊断扫描已取消。");
        }
        Ok(self.inputs.clone())
    }
}

/// Runs a diagnostic provider and applies historical trend analysis without touching the OS.
pub fn scan_with_provider(
    provider: &dyn DiagnosticProvider,
    options: LagCleanerOptions,
    history: &[LagDiagnosticSnapshot],
    cancel: &CancellationToken,
) -> Result<LagDiagnosticSnapshot> {
    let opts = options.normalize();
    let inputs = provider.collect(&opts, cancel)?;
    if cancel.is_cancelled() {
        anyhow::bail!("[operation.timeout] 诊断扫描已取消。");
    }
    let snapshot = build_snapshot_from_inputs(inputs, &opts);
    Ok(apply_history(snapshot, history))
}

/// Deterministically evaluates findings, coverage, recommendations, and top-N rankings
/// from raw [`DiagnosticSnapshotInputs`].
pub fn build_snapshot_from_inputs(
    inputs: DiagnosticSnapshotInputs,
    options: &LagCleanerOptions,
) -> LagDiagnosticSnapshot {
    let opts = options.clone().normalize();
    let logical_processors = inputs.logical_processor_count.max(1);

    let mcp_inputs: Vec<ProcessAnalysisInput> = inputs
        .processes
        .iter()
        .map(|p| ProcessAnalysisInput {
            process_id: p.public.process_id,
            parent_process_id: p.public.parent_process_id,
            name: p.public.name.clone(),
            start_time_utc: p.public.start_time_utc.clone(),
            cpu_percent_one_core: p.public.cpu_percent_one_core,
            private_bytes: p.public.private_bytes,
            handle_count: p.public.handle_count,
            executable_path: p.executable_path.clone(),
            command_line: p.command_line.clone(),
        })
        .collect();
    let mcp_groups = analyze_mcp(&mcp_inputs, &opts, &inputs.captured_at_utc);
    let mcp_ids: HashSet<i32> = mcp_groups
        .iter()
        .flat_map(|g| g.process_ids.iter().copied())
        .collect();

    let public_processes: Vec<ProcessSnapshot> = inputs
        .processes
        .into_iter()
        .map(|mut p| {
            p.public.is_mcp_related = mcp_ids.contains(&p.public.process_id);
            p.public
        })
        .collect();

    let process_breakdown = build_process_breakdown(&public_processes);
    let physical_used = inputs
        .physical_total_bytes
        .saturating_sub(inputs.physical_available_bytes);
    let physical_pct = percent(physical_used, inputs.physical_total_bytes);
    let commit_pct = percent(inputs.commit_total_bytes, inputs.commit_limit_bytes);
    let system_handles = public_processes
        .iter()
        .find(|p| p.process_id == 4)
        .map(|p| p.handle_count.max(0) as u32)
        .unwrap_or(0);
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

    let signals = summarize_system_signals(&inputs.signal_samples);

    let mut findings = build_base_findings(&BaseFindingInputs {
        options: &opts,
        kernel_paged_bytes: inputs.kernel_paged_bytes,
        kernel_non_paged_bytes: inputs.kernel_non_paged_bytes,
        process_count: inputs.process_count,
        thread_count: inputs.thread_count,
        processes: &public_processes,
        we_flow: &we_flow,
        mcp_groups: &mcp_groups,
        physical_percent: physical_pct,
        commit_percent: commit_pct,
        memory_compression,
        system_handles,
        process_breakdown: &process_breakdown,
        user_idle_confirmed: inputs.system_context.as_ref().map(|c| c.is_user_idle),
    });
    findings.extend(build_system_health_findings(
        &opts,
        signals.as_ref(),
        &inputs.drives,
        &inputs.gpu,
        &inputs.stability_events,
        inputs.system_context.as_ref(),
        &public_processes,
        logical_processors,
        &inputs.coverage,
    ));
    findings.extend(build_supplemental_findings(
        inputs.kernel_total_bytes,
        &inputs.pool_tags,
        &inputs.system_handle_types,
        &inputs.system_file_handle_access,
        inputs.system_file_attribution.as_ref(),
        &inputs.system_file_path_groups,
        &inputs.file_system_filters,
        &inputs.window_responsiveness,
    ));

    let mut findings: Vec<LagFinding> = findings.into_iter().map(enrich_finding).collect();
    sort_findings(&mut findings);

    let cov_ok = critical_coverage_complete(
        &inputs.coverage,
        signals.as_ref(),
        inputs.system_context.as_ref(),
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
            &inputs.coverage,
            signals.as_ref(),
            inputs.system_context.as_ref(),
        )));
    }

    let recommendations =
        build_recommendations(&findings, inputs.kernel_total_bytes, system_handles);
    let total_cpu = signals
        .as_ref()
        .map(|s| s.average_cpu_percent)
        .unwrap_or(inputs.fallback_total_cpu_percent);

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

    let gpu_out = if inputs.gpu.status == MeasurementStatus::Unavailable
        && inputs.gpu.message.is_empty()
    {
        None
    } else {
        Some(inputs.gpu)
    };

    LagDiagnosticSnapshot {
        captured_at_utc: inputs.captured_at_utc,
        sample_seconds: inputs.sample_seconds,
        logical_processor_count: logical_processors,
        total_cpu_percent: total_cpu,
        physical_total_bytes: inputs.physical_total_bytes,
        physical_used_bytes: physical_used,
        physical_used_percent: physical_pct,
        commit_total_bytes: inputs.commit_total_bytes,
        commit_limit_bytes: inputs.commit_limit_bytes,
        commit_used_percent: commit_pct,
        memory_compression_bytes: memory_compression,
        kernel_paged_bytes: inputs.kernel_paged_bytes,
        kernel_non_paged_bytes: inputs.kernel_non_paged_bytes,
        kernel_total_bytes: inputs.kernel_total_bytes,
        system_handle_count: system_handles,
        total_handle_count: inputs.total_handle_count,
        process_count: inputs.process_count,
        thread_count: inputs.thread_count,
        uptime_days: inputs.uptime_days,
        top_cpu_processes: top_cpu,
        top_memory_processes: top_mem,
        top_handle_processes: top_handles,
        top_thread_processes: top_threads,
        we_flow_processes: we_flow,
        mcp_groups,
        findings,
        recommendations,
        signal_samples: inputs.signal_samples,
        signals,
        process_breakdown,
        top_io_processes: top_io,
        drives: inputs.drives,
        gpu: gpu_out,
        stability_events: Some(inputs.stability_events),
        system_context: inputs.system_context,
        trend: None,
        coverage: inputs.coverage,
        pool_tags: inputs.pool_tags,
        system_handle_types: inputs.system_handle_types,
        system_file_handle_access: inputs.system_file_handle_access,
        system_file_attribution: inputs.system_file_attribution,
        system_file_path_groups: inputs.system_file_path_groups,
        file_system_filters: inputs.file_system_filters,
        file_system_filter_instances: inputs.file_system_filter_instances,
        window_responsiveness: inputs.window_responsiveness,
    }
}

fn percent(val: u64, total: u64) -> f64 {
    if total == 0 {
        0.0
    } else {
        ((val as f64 * 100.0 / total as f64) * 100.0).round() / 100.0
    }
}
