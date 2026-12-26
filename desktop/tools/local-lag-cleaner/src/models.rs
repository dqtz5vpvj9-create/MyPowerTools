//! Exact-parity wire data structures, enums, thresholds, and scoring rules.

#![cfg_attr(not(feature = "backend"), allow(dead_code))]

use serde::{Deserialize, Serialize};

pub const TOOL_ID: &str = "local-lag-cleaner";
pub const RUNTIME_VERSION: &str = env!("CARGO_PKG_VERSION");

pub const ALL_DIAGNOSTIC_DOMAINS: [DiagnosticDomain; 8] = [
    DiagnosticDomain::CpuScheduling,
    DiagnosticDomain::Memory,
    DiagnosticDomain::Storage,
    DiagnosticDomain::Graphics,
    DiagnosticDomain::KernelDrivers,
    DiagnosticDomain::Responsiveness,
    DiagnosticDomain::BackgroundProcesses,
    DiagnosticDomain::SystemReliability,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum LagSeverity {
    #[default]
    Info,
    Warning,
    Critical,
}

impl LagSeverity {
    pub fn label_zh(self) -> &'static str {
        match self {
            LagSeverity::Critical => "严重",
            LagSeverity::Warning => "警告",
            LagSeverity::Info => "正常",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum DiagnosticDomain {
    CpuScheduling,
    Memory,
    Storage,
    Graphics,
    KernelDrivers,
    Responsiveness,
    BackgroundProcesses,
    #[default]
    SystemReliability,
}

impl DiagnosticDomain {
    pub fn label_zh(self) -> &'static str {
        match self {
            DiagnosticDomain::CpuScheduling => "CPU 与调度",
            DiagnosticDomain::Memory => "内存与分页",
            DiagnosticDomain::Storage => "存储",
            DiagnosticDomain::Graphics => "GPU 与显示",
            DiagnosticDomain::KernelDrivers => "内核与驱动",
            DiagnosticDomain::Responsiveness => "响应性",
            DiagnosticDomain::BackgroundProcesses => "后台进程",
            DiagnosticDomain::SystemReliability => "系统可靠性",
        }
    }

    pub fn penalty_cap(self) -> i32 {
        match self {
            DiagnosticDomain::CpuScheduling => 20,
            DiagnosticDomain::Memory => 20,
            DiagnosticDomain::Storage => 15,
            DiagnosticDomain::Graphics => 10,
            DiagnosticDomain::KernelDrivers => 25,
            DiagnosticDomain::Responsiveness => 15,
            DiagnosticDomain::BackgroundProcesses => 20,
            DiagnosticDomain::SystemReliability => 15,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum FindingConfidence {
    Low,
    #[default]
    Medium,
    High,
}

impl FindingConfidence {
    pub fn label_zh(self) -> &'static str {
        match self {
            FindingConfidence::High => "高",
            FindingConfidence::Medium => "中",
            FindingConfidence::Low => "低",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum MeasurementStatus {
    Available,
    Partial,
    #[default]
    Unavailable,
}

impl MeasurementStatus {
    pub fn label_zh(self) -> &'static str {
        match self {
            MeasurementStatus::Available => "完整",
            MeasurementStatus::Partial => "部分",
            MeasurementStatus::Unavailable => "不可用",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum RemediationRisk {
    #[default]
    ReadOnly,
    Low,
    Moderate,
    High,
    RestartRequired,
}

impl RemediationRisk {
    pub fn label_zh(self) -> &'static str {
        match self {
            RemediationRisk::Low => "低",
            RemediationRisk::Moderate => "中",
            RemediationRisk::High => "高",
            RemediationRisk::RestartRequired => "需重启",
            RemediationRisk::ReadOnly => "只读",
        }
    }
}

/// Cleanup action enum serialized identically to .NET `JsonNamingPolicy.KebabCaseLower`
/// (rejecting integer values).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CleanupAction {
    McpResidue,
    WeFlow,
    DeliveryOptimization,
    NvidiaContainer,
    RemoteDesktop,
    WindowsSearch,
}

impl CleanupAction {
    pub fn wire_name(self) -> &'static str {
        match self {
            CleanupAction::McpResidue => "mcp-residue",
            CleanupAction::WeFlow => "we-flow",
            CleanupAction::DeliveryOptimization => "delivery-optimization",
            CleanupAction::NvidiaContainer => "nvidia-container",
            CleanupAction::RemoteDesktop => "remote-desktop",
            CleanupAction::WindowsSearch => "windows-search",
        }
    }

    pub fn label_zh(self) -> &'static str {
        match self {
            CleanupAction::McpResidue => "清理旧 MCP 会话",
            CleanupAction::WeFlow => "退出高 CPU WeFlow",
            CleanupAction::DeliveryOptimization => "重启 Delivery Optimization",
            CleanupAction::NvidiaContainer => "重启 NVIDIA Container",
            CleanupAction::RemoteDesktop => "重启 Remote Desktop Services",
            CleanupAction::WindowsSearch => "重启 Windows Search",
        }
    }

    pub fn is_service_action(self) -> bool {
        matches!(
            self,
            CleanupAction::DeliveryOptimization
                | CleanupAction::NvidiaContainer
                | CleanupAction::RemoteDesktop
                | CleanupAction::WindowsSearch
        )
    }

    pub fn may_disconnect(self) -> bool {
        matches!(self, CleanupAction::RemoteDesktop)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum McpCleanupEvidenceKind {
    #[default]
    None,
    OrphanedParent,
    SupersededByNewerSameParent,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LagCleanerOptions {
    pub sample_seconds: i32,
    pub sample_interval_milliseconds: i32,
    pub stale_mcp_minutes: i32,
    pub preserve_newest_mcp_groups: i32,
    pub idle_mcp_core_percent_threshold: f64,
    pub we_flow_core_percent_threshold: f64,
    pub cpu_sustained_warning_percent: f64,
    pub cpu_sustained_critical_percent: f64,
    pub dpc_interrupt_warning_percent: f64,
    pub disk_latency_warning_milliseconds: f64,
    pub disk_latency_critical_milliseconds: f64,
    pub hard_paging_warning_pages_per_second: f64,
    pub system_drive_free_warning_percent: f64,
    pub paged_pool_warning_bytes: u64,
    pub non_paged_pool_warning_bytes: u64,
    pub kernel_pool_critical_bytes: u64,
    pub system_handle_warning_count: u32,
    pub system_handle_critical_count: u32,
    pub process_warning_count: u32,
    pub process_critical_count: u32,
}

impl Default for LagCleanerOptions {
    fn default() -> Self {
        Self {
            sample_seconds: 8,
            sample_interval_milliseconds: 1_000,
            stale_mcp_minutes: 30,
            preserve_newest_mcp_groups: 2,
            idle_mcp_core_percent_threshold: 2.0,
            we_flow_core_percent_threshold: 25.0,
            cpu_sustained_warning_percent: 70.0,
            cpu_sustained_critical_percent: 90.0,
            dpc_interrupt_warning_percent: 8.0,
            disk_latency_warning_milliseconds: 35.0,
            disk_latency_critical_milliseconds: 100.0,
            hard_paging_warning_pages_per_second: 100.0,
            system_drive_free_warning_percent: 10.0,
            paged_pool_warning_bytes: 2 * 1024 * 1024 * 1024,
            non_paged_pool_warning_bytes: 2 * 1024 * 1024 * 1024,
            kernel_pool_critical_bytes: 8 * 1024 * 1024 * 1024,
            system_handle_warning_count: 500_000,
            system_handle_critical_count: 1_000_000,
            process_warning_count: 400,
            process_critical_count: 600,
        }
    }
}

impl LagCleanerOptions {
    pub fn normalize(self) -> Self {
        let mib = 1024u64 * 1024;
        let gib = 1024u64 * mib;
        let cpu_warning = clamp_f64(self.cpu_sustained_warning_percent, 1.0, 100.0, 70.0);
        let disk_warning = clamp_f64(self.disk_latency_warning_milliseconds, 1.0, 5_000.0, 35.0);
        let paged_pool_warning = self.paged_pool_warning_bytes.clamp(128 * mib, 64 * gib);
        let non_paged_pool_warning = self.non_paged_pool_warning_bytes.clamp(128 * mib, 64 * gib);
        let min_critical_pool = paged_pool_warning.max(non_paged_pool_warning);
        let handle_warning = self.system_handle_warning_count.clamp(10_000, 10_000_000);
        let process_warning = self.process_warning_count.clamp(50, 10_000);
        Self {
            sample_seconds: self.sample_seconds.clamp(3, 60),
            sample_interval_milliseconds: self.sample_interval_milliseconds.clamp(1_000, 5_000),
            stale_mcp_minutes: self.stale_mcp_minutes.clamp(5, 24 * 60),
            preserve_newest_mcp_groups: self.preserve_newest_mcp_groups.clamp(1, 10),
            idle_mcp_core_percent_threshold: clamp_f64(
                self.idle_mcp_core_percent_threshold,
                0.0,
                100.0,
                2.0,
            ),
            we_flow_core_percent_threshold: clamp_f64(
                self.we_flow_core_percent_threshold,
                1.0,
                800.0,
                25.0,
            ),
            cpu_sustained_warning_percent: cpu_warning,
            cpu_sustained_critical_percent: clamp_f64(
                self.cpu_sustained_critical_percent,
                cpu_warning,
                100.0,
                cpu_warning.max(90.0),
            ),
            dpc_interrupt_warning_percent: clamp_f64(
                self.dpc_interrupt_warning_percent,
                0.1,
                100.0,
                8.0,
            ),
            disk_latency_warning_milliseconds: disk_warning,
            disk_latency_critical_milliseconds: clamp_f64(
                self.disk_latency_critical_milliseconds,
                disk_warning,
                10_000.0,
                disk_warning.max(100.0),
            ),
            hard_paging_warning_pages_per_second: clamp_f64(
                self.hard_paging_warning_pages_per_second,
                1.0,
                1_000_000.0,
                100.0,
            ),
            system_drive_free_warning_percent: clamp_f64(
                self.system_drive_free_warning_percent,
                1.0,
                50.0,
                10.0,
            ),
            paged_pool_warning_bytes: paged_pool_warning,
            non_paged_pool_warning_bytes: non_paged_pool_warning,
            kernel_pool_critical_bytes: self
                .kernel_pool_critical_bytes
                .clamp(min_critical_pool, 128 * gib),
            system_handle_warning_count: handle_warning,
            system_handle_critical_count: self
                .system_handle_critical_count
                .clamp(handle_warning, 20_000_000),
            process_warning_count: process_warning,
            process_critical_count: self.process_critical_count.clamp(process_warning, 20_000),
        }
    }

    /// Applies settings JSON matching `settings.schema.json`.
    pub fn from_settings_json(deep: bool, value: &serde_json::Value) -> Self {
        let mut opts = Self {
            sample_seconds: if deep { 15 } else { 5 },
            ..Self::default()
        };
        let Some(obj) = value.as_object() else {
            return opts.normalize();
        };
        let read_i32 = |k: &str, fb: i32| {
            obj.get(k)
                .and_then(serde_json::Value::as_i64)
                .and_then(|v| i32::try_from(v).ok())
                .unwrap_or(fb)
        };
        let read_f64 = |k: &str, fb: f64| {
            obj.get(k)
                .and_then(serde_json::Value::as_f64)
                .filter(|v| v.is_finite())
                .unwrap_or(fb)
        };
        let read_u32 = |k: &str, fb: u32| {
            obj.get(k)
                .and_then(serde_json::Value::as_u64)
                .and_then(|v| u32::try_from(v).ok())
                .unwrap_or(fb)
        };
        let read_mib = |k: &str, fb: u64| {
            obj.get(k)
                .and_then(serde_json::Value::as_u64)
                .and_then(|v| v.checked_mul(1024 * 1024))
                .unwrap_or(fb)
        };

        opts.sample_seconds = read_i32(
            if deep {
                "deepSampleSeconds"
            } else {
                "quickSampleSeconds"
            },
            opts.sample_seconds,
        );
        opts.sample_interval_milliseconds = read_i32(
            "sampleIntervalMilliseconds",
            opts.sample_interval_milliseconds,
        );
        opts.stale_mcp_minutes = read_i32("staleMcpMinutes", opts.stale_mcp_minutes);
        opts.preserve_newest_mcp_groups =
            read_i32("preserveNewestMcpGroups", opts.preserve_newest_mcp_groups);
        opts.idle_mcp_core_percent_threshold = read_f64(
            "idleMcpCorePercentThreshold",
            opts.idle_mcp_core_percent_threshold,
        );
        opts.we_flow_core_percent_threshold =
            read_f64("weFlowCorePercentThreshold", opts.we_flow_core_percent_threshold);
        opts.cpu_sustained_warning_percent =
            read_f64("cpuSustainedWarningPercent", opts.cpu_sustained_warning_percent);
        opts.cpu_sustained_critical_percent = read_f64(
            "cpuSustainedCriticalPercent",
            opts.cpu_sustained_critical_percent,
        );
        opts.dpc_interrupt_warning_percent =
            read_f64("dpcInterruptWarningPercent", opts.dpc_interrupt_warning_percent);
        opts.disk_latency_warning_milliseconds = read_f64(
            "diskLatencyWarningMilliseconds",
            opts.disk_latency_warning_milliseconds,
        );
        opts.disk_latency_critical_milliseconds = read_f64(
            "diskLatencyCriticalMilliseconds",
            opts.disk_latency_critical_milliseconds,
        );
        opts.hard_paging_warning_pages_per_second = read_f64(
            "hardPagingWarningPagesPerSecond",
            opts.hard_paging_warning_pages_per_second,
        );
        opts.system_drive_free_warning_percent = read_f64(
            "systemDriveFreeWarningPercent",
            opts.system_drive_free_warning_percent,
        );
        opts.paged_pool_warning_bytes =
            read_mib("pagedPoolWarningMiB", opts.paged_pool_warning_bytes);
        opts.non_paged_pool_warning_bytes =
            read_mib("nonPagedPoolWarningMiB", opts.non_paged_pool_warning_bytes);
        opts.kernel_pool_critical_bytes =
            read_mib("kernelPoolCriticalMiB", opts.kernel_pool_critical_bytes);
        opts.system_handle_warning_count =
            read_u32("systemHandleWarningCount", opts.system_handle_warning_count);
        opts.system_handle_critical_count =
            read_u32("systemHandleCriticalCount", opts.system_handle_critical_count);
        opts.process_warning_count = read_u32("processWarningCount", opts.process_warning_count);
        opts.process_critical_count = read_u32("processCriticalCount", opts.process_critical_count);
        opts.normalize()
    }
}

fn clamp_f64(value: f64, min: f64, max: f64, fallback: f64) -> f64 {
    if value.is_finite() {
        value.clamp(min, max)
    } else {
        fallback.clamp(min, max)
    }
}

fn default_true() -> bool {
    true
}

fn default_score() -> i32 {
    10
}

fn default_min_age_minutes() -> i32 {
    30
}

fn default_max_mcp_cpu() -> f64 {
    2.0
}

/// Public process snapshot; deliberately omits `commandLine` and `executablePath`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ProcessSnapshot {
    pub process_id: i32,
    pub parent_process_id: i32,
    pub name: String,
    pub start_time_utc: Option<String>,
    pub age_minutes: f64,
    pub cpu_percent_machine: f64,
    pub cpu_percent_one_core: f64,
    pub private_bytes: u64,
    pub working_set_bytes: u64,
    pub handle_count: i32,
    pub thread_count: i32,
    pub known_role: String,
    pub is_mcp_related: bool,
    pub read_bytes_per_second: f64,
    pub write_bytes_per_second: f64,
    pub other_bytes_per_second: f64,
    pub private_bytes_delta: i64,
    pub handle_count_delta: i32,
    pub thread_count_delta: i32,
    #[serde(default = "default_true")]
    pub metrics_complete: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ProcessBreakdownSnapshot {
    pub name: String,
    pub known_role: String,
    pub process_count: i32,
    pub thread_count: i32,
    pub private_bytes: u64,
    pub working_set_bytes: u64,
    pub handle_count: i32,
    pub cpu_percent_machine: f64,
    pub sample_process_ids: Vec<i32>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct McpProcessMember {
    pub process_id: i32,
    pub parent_process_id: i32,
    pub name: String,
    pub start_time_utc: Option<String>,
    pub is_direct_match: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct McpSessionIdentity {
    pub root_process_id: i32,
    pub parent_process_id: i32,
    pub root_process_name: String,
    pub root_start_time_utc: Option<String>,
    pub marker_process_id: i32,
    pub marker_parent_process_id: i32,
    pub marker_process_name: String,
    pub marker_start_time_utc: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct McpCleanupGroupEvidence {
    pub root_process_id: i32,
    pub parent_process_id: i32,
    pub kind: McpCleanupEvidenceKind,
    pub confidence: FindingConfidence,
    pub superseding_sessions: Vec<McpSessionIdentity>,
    pub parent_process_name: String,
    pub parent_start_time_utc_ticks: i64,
    #[serde(default = "default_min_age_minutes")]
    pub minimum_age_minutes: i32,
    #[serde(default = "default_max_mcp_cpu")]
    pub maximum_cpu_percent_one_core: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct McpProcessGroup {
    pub root_process_id: i32,
    pub root_process_name: String,
    pub root_start_time_utc: Option<String>,
    pub process_ids: Vec<i32>,
    pub newest_start_time_utc: Option<String>,
    pub youngest_age_minutes: f64,
    pub cpu_percent_one_core: f64,
    pub private_bytes: u64,
    pub handle_count: i32,
    pub is_cleanup_candidate: bool,
    pub reason: String,
    pub parent_process_id: i32,
    pub parent_process_name: String,
    pub parent_start_time_utc: Option<String>,
    pub members: Vec<McpProcessMember>,
    pub cleanup_evidence: McpCleanupEvidenceKind,
    pub evidence_confidence: FindingConfidence,
    pub superseding_sessions: Vec<McpSessionIdentity>,
    #[serde(default = "default_min_age_minutes")]
    pub minimum_cleanup_age_minutes: i32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LagFinding {
    pub severity: LagSeverity,
    pub code: String,
    pub title: String,
    pub evidence: String,
    pub recommendation: String,
    pub can_clean: bool,
    pub cleanup_action: String,
    pub domain: DiagnosticDomain,
    pub confidence: FindingConfidence,
    #[serde(default = "default_score")]
    pub score: i32,
    pub remediation_risk: RemediationRisk,
    pub causal_chain: String,
}

impl LagFinding {
    pub fn new(
        severity: LagSeverity,
        code: impl Into<String>,
        title: impl Into<String>,
        evidence: impl Into<String>,
        recommendation: impl Into<String>,
        can_clean: bool,
        cleanup_action: impl Into<String>,
    ) -> Self {
        Self {
            severity,
            code: code.into(),
            title: title.into(),
            evidence: evidence.into(),
            recommendation: recommendation.into(),
            can_clean,
            cleanup_action: cleanup_action.into(),
            domain: DiagnosticDomain::SystemReliability,
            confidence: FindingConfidence::Medium,
            score: 10,
            remediation_risk: RemediationRisk::ReadOnly,
            causal_chain: String::new(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SystemSignalSample {
    pub captured_at_utc: String,
    pub total_cpu_percent: f64,
    pub processor_queue_length: f64,
    pub context_switches_per_second: f64,
    pub dpc_percent: f64,
    pub interrupt_percent: f64,
    pub pages_input_per_second: f64,
    pub page_reads_per_second: f64,
    pub disk_busy_percent: f64,
    pub disk_latency_milliseconds: f64,
    pub disk_queue_length: f64,
    pub disk_bytes_per_second: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SystemSignalSummary {
    pub average_cpu_percent: f64,
    pub peak_cpu_percent: f64,
    pub p95_cpu_percent: f64,
    pub average_processor_queue_length: f64,
    pub peak_processor_queue_length: f64,
    pub average_dpc_interrupt_percent: f64,
    pub peak_dpc_interrupt_percent: f64,
    pub average_pages_input_per_second: f64,
    pub peak_pages_input_per_second: f64,
    pub average_disk_busy_percent: f64,
    pub peak_disk_busy_percent: f64,
    pub average_disk_latency_milliseconds: f64,
    pub peak_disk_latency_milliseconds: f64,
    pub peak_disk_queue_length: f64,
    pub average_disk_bytes_per_second: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct DriveSnapshot {
    pub name: String,
    pub drive_type: String,
    pub total_bytes: u64,
    pub free_bytes: u64,
    pub free_percent: f64,
    pub is_system_drive: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct GpuSnapshot {
    pub status: MeasurementStatus,
    pub adapter: String,
    pub utilization_percent: f64,
    pub dedicated_memory_used_bytes: u64,
    pub dedicated_memory_total_bytes: u64,
    pub temperature_celsius: f64,
    pub message: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct StabilityEventSummary {
    pub hardware_error_count: i32,
    pub storage_error_count: i32,
    pub display_reset_count: i32,
    pub resource_exhaustion_count: i32,
    pub application_hang_count: i32,
    pub providers: Vec<String>,
    pub window: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SystemContextSnapshot {
    pub user_idle_seconds: f64,
    pub is_user_idle: bool,
    pub active_power_plan: String,
    pub power_source: String,
    pub startup_entry_count: i32,
    pub pending_reboot: bool,
    pub os_description: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ProbeCoverage {
    pub probe: String,
    pub status: MeasurementStatus,
    pub message: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PoolTagSnapshot {
    pub tag: String,
    pub paged_bytes: u64,
    pub non_paged_bytes: u64,
    pub total_bytes: u64,
    pub paged_outstanding_allocations: u32,
    pub non_paged_outstanding_allocations: u32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct HandleTypeSnapshot {
    pub object_type_index: u16,
    pub type_name: String,
    pub system_handle_count: u64,
    pub all_process_handle_count: u64,
    pub system_share_percent: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct FileHandleAccessSnapshot {
    pub granted_access_mask: u32,
    pub rights: String,
    pub handle_count: u64,
    pub share_percent: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct FileHandlePathGroupSnapshot {
    pub path_group: String,
    pub file_kind: String,
    pub sample_count: i32,
    pub sample_share_percent: f64,
    pub examples: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct FileSystemFilterSnapshot {
    pub service_name: String,
    pub display_name: String,
    pub load_order_group: String,
    pub altitudes: String,
    pub driver_path: String,
    pub company: String,
    pub version: String,
    pub running: bool,
    pub is_microsoft: bool,
    pub likelihood: String,
    pub evidence: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct FileSystemFilterInstanceSnapshot {
    pub filter_name: String,
    pub volume_name: String,
    pub altitude: String,
    pub instance_name: String,
    pub frame: String,
    pub volume_status: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SystemFileHandleAttribution {
    pub total_file_handles: u64,
    pub requested_samples: i32,
    pub attempted_samples: i32,
    pub duplicated_samples: i32,
    pub resolved_path_samples: i32,
    pub requires_administrator: bool,
    pub summary: String,
    pub requires_kernel_driver: bool,
    pub native_error_code: i32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct WindowResponsivenessSnapshot {
    pub process_id: i32,
    pub process_name: String,
    pub visible_window_count: i32,
    pub hung_window_count: i32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct DiagnosticTrend {
    pub available: bool,
    pub baseline_age_minutes: f64,
    pub system_handle_delta: i64,
    pub kernel_pool_delta_bytes: i64,
    pub commit_delta_bytes: i64,
    pub process_count_delta: i32,
    pub summary: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DomainHealthSummary {
    pub domain: DiagnosticDomain,
    pub severity: LagSeverity,
    pub finding_count: usize,
    pub score: i32,
    pub summary: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LagDiagnosticSnapshot {
    pub captured_at_utc: String,
    pub sample_seconds: f64,
    pub logical_processor_count: i32,
    pub total_cpu_percent: f64,
    pub physical_total_bytes: u64,
    pub physical_used_bytes: u64,
    pub physical_used_percent: f64,
    pub commit_total_bytes: u64,
    pub commit_limit_bytes: u64,
    pub commit_used_percent: f64,
    pub memory_compression_bytes: u64,
    pub kernel_paged_bytes: u64,
    pub kernel_non_paged_bytes: u64,
    pub kernel_total_bytes: u64,
    pub system_handle_count: u32,
    pub total_handle_count: u32,
    pub process_count: u32,
    pub thread_count: u32,
    pub uptime_days: f64,
    pub top_cpu_processes: Vec<ProcessSnapshot>,
    pub top_memory_processes: Vec<ProcessSnapshot>,
    pub top_handle_processes: Vec<ProcessSnapshot>,
    pub top_thread_processes: Vec<ProcessSnapshot>,
    pub we_flow_processes: Vec<ProcessSnapshot>,
    pub mcp_groups: Vec<McpProcessGroup>,
    pub findings: Vec<LagFinding>,
    pub recommendations: Vec<String>,
    pub signal_samples: Vec<SystemSignalSample>,
    pub signals: Option<SystemSignalSummary>,
    pub process_breakdown: Vec<ProcessBreakdownSnapshot>,
    pub top_io_processes: Vec<ProcessSnapshot>,
    pub drives: Vec<DriveSnapshot>,
    pub gpu: Option<GpuSnapshot>,
    pub stability_events: Option<StabilityEventSummary>,
    pub system_context: Option<SystemContextSnapshot>,
    pub trend: Option<DiagnosticTrend>,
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

impl LagDiagnosticSnapshot {
    pub fn overall_severity(&self) -> LagSeverity {
        if self.findings.iter().any(|f| f.severity == LagSeverity::Critical) {
            LagSeverity::Critical
        } else if self.findings.iter().any(|f| f.severity == LagSeverity::Warning) {
            LagSeverity::Warning
        } else {
            LagSeverity::Info
        }
    }

    pub fn mcp_cleanup_candidate_count(&self) -> usize {
        self.mcp_groups
            .iter()
            .filter(|g| g.is_cleanup_candidate)
            .map(|g| g.process_ids.len())
            .sum()
    }

    pub fn health_score(&self) -> i32 {
        let total_penalty: i32 = ALL_DIAGNOSTIC_DOMAINS
            .iter()
            .map(|&domain| calculate_domain_penalty(domain, &self.findings))
            .sum();
        (100 - total_penalty).clamp(0, 100)
    }

    pub fn domain_health(&self) -> Vec<DomainHealthSummary> {
        ALL_DIAGNOSTIC_DOMAINS
            .iter()
            .map(|&domain| {
                let matching: Vec<&LagFinding> =
                    self.findings.iter().filter(|f| f.domain == domain).collect();
                let severity = if matching.iter().any(|f| f.severity == LagSeverity::Critical) {
                    LagSeverity::Critical
                } else if matching.iter().any(|f| f.severity == LagSeverity::Warning) {
                    LagSeverity::Warning
                } else {
                    LagSeverity::Info
                };
                let score = calculate_domain_penalty(domain, &self.findings);
                let summary = if matching.is_empty() {
                    "未发现持续异常".to_string()
                } else {
                    matching
                        .iter()
                        .take(2)
                        .map(|f| f.title.as_str())
                        .collect::<Vec<_>>()
                        .join("；")
                };
                DomainHealthSummary {
                    domain,
                    severity,
                    finding_count: matching.len(),
                    score,
                    summary,
                }
            })
            .collect()
    }
}

fn is_leak_cascade_finding(finding: &LagFinding) -> bool {
    finding.code.starts_with("kernel-pool")
        || finding.code.starts_with("system-handles")
        || finding.code.starts_with("process-count")
        || finding.code == "mcp-residue"
}

fn calculate_domain_penalty(domain: DiagnosticDomain, findings: &[LagFinding]) -> i32 {
    let has_any = findings.iter().any(|f| f.domain == domain);
    if !has_any {
        return 0;
    }

    // Pick the single primary correlated leak-cascade finding across all domains.
    let primary_idx = findings
        .iter()
        .enumerate()
        .filter(|(_, f)| is_leak_cascade_finding(f))
        .max_by(|(_, a), (_, b)| {
            a.score
                .max(0)
                .cmp(&b.score.max(0))
                .then_with(|| b.code.cmp(&a.code))
        })
        .map(|(idx, _)| idx);

    let raw: i32 = findings
        .iter()
        .enumerate()
        .filter(|(_, f)| f.domain == domain)
        .map(|(idx, f)| {
            let score = f.score.max(0);
            if !is_leak_cascade_finding(f) || primary_idx == Some(idx) {
                score
            } else {
                (f64::from(score) * 0.25).ceil() as i32
            }
        })
        .sum();
    raw.min(domain.penalty_cap())
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CleanupTarget {
    pub process_id: i32,
    pub start_time_utc_ticks: i64,
    pub process_name: String,
    pub kill_process_tree: bool,
    pub parent_process_id: i32,
    pub mcp_group_root_process_id: i32,
    pub is_mcp_direct_match: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CleanupPlan {
    pub plan_id: String,
    pub confirmation_token: String,
    pub action: CleanupAction,
    pub created_at_utc: String,
    pub expires_at_utc: String,
    pub targets: Vec<CleanupTarget>,
    pub scope: String,
    pub impact: String,
    pub requires_administrator: bool,
    pub may_disconnect_session: bool,
    #[serde(default = "default_high_risk")]
    pub risk: RemediationRisk,
    #[serde(default)]
    pub is_reversible: bool,
    #[serde(default)]
    pub preconditions: Vec<String>,
    #[serde(default)]
    pub verification_plan: String,
    #[serde(default)]
    pub recovery_plan: String,
    #[serde(default)]
    pub mcp_evidence: Vec<McpCleanupGroupEvidence>,
}

fn default_high_risk() -> RemediationRisk {
    RemediationRisk::High
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CleanupItemResult {
    pub target: String,
    pub succeeded: bool,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CleanupExecutionResult {
    pub plan_id: String,
    pub action: CleanupAction,
    pub succeeded: bool,
    pub completed_at_utc: String,
    pub items: Vec<CleanupItemResult>,
    #[serde(default)]
    pub verification_passed: bool,
    #[serde(default)]
    pub verification_summary: String,
    #[serde(default)]
    pub recovery_summary: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AuditEntry {
    pub audit_id: String,
    pub timestamp_utc: String,
    pub module_id: String,
    pub action_id: String,
    pub permission_level: String,
    pub target: String,
    pub reason: String,
    pub succeeded: bool,
    pub result: String,
    pub detail: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RollbackKind {
    PendingPlan,
    ServiceState,
}

impl RollbackKind {
    pub fn label_zh(self) -> &'static str {
        match self {
            RollbackKind::PendingPlan => "恢复待执行计划",
            RollbackKind::ServiceState => "恢复服务运行状态",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceRollbackItem {
    pub service_name: String,
    pub display_name: String,
    pub previous_running: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RollbackRecord {
    pub rollback_id: String,
    pub created_at_utc: String,
    pub kind: RollbackKind,
    pub description: String,
    pub reversible: bool,
    #[serde(default)]
    pub applied: bool,
    pub applied_at_utc: Option<String>,
    /// Populated when `kind == PendingPlan` (never stores secrets outside state dir; stripped from UI if expired).
    pub saved_plan: Option<CleanupPlan>,
    /// Populated when `kind == ServiceState`.
    #[serde(default)]
    pub services: Vec<ServiceRollbackItem>,
}

/// Formats a byte count using base-1024 units matching `LagDiagnosticsEngine.FormatBytes`.
pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0usize;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

/// Formats a signed byte delta.
pub fn format_signed_bytes(bytes: i64) -> String {
    if bytes == 0 {
        return "0 B".to_string();
    }
    let prefix = if bytes > 0 { "+" } else { "-" };
    let mag = bytes.unsigned_abs();
    format!("{prefix}{}", format_bytes(mag))
}

/// Formats a signed integer with thousands separators (e.g. `+1,234`, `-56`, `0`).
pub fn format_signed_commas(value: i64) -> String {
    if value == 0 {
        return "0".to_string();
    }
    let prefix = if value > 0 { "+" } else { "-" };
    format!("{prefix}{}", format_u64_commas(value.unsigned_abs()))
}

/// Formats an unsigned integer with ASCII thousands separators.
pub fn format_u64_commas(value: u64) -> String {
    let digits = value.to_string();
    let len = digits.len();
    let mut out = String::with_capacity(len + len / 3);
    for (idx, ch) in digits.chars().enumerate() {
        if idx > 0 && (len - idx) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// Formats a floating-point number with 1 decimal place and ASCII thousands separators.
pub fn format_f64_1(value: f64) -> String {
    if !value.is_finite() {
        return "0.0".to_string();
    }
    let rounded = (value * 10.0).round() / 10.0;
    let sign = if rounded < 0.0 { "-" } else { "" };
    let abs = rounded.abs();
    let int_part = abs.trunc() as u64;
    let frac = ((abs - int_part as f64) * 10.0).round() as u32;
    let (int_part, frac) = if frac >= 10 { (int_part + 1, 0) } else { (int_part, frac) };
    format!("{sign}{}.{frac}", format_u64_commas(int_part))
}

/// Redacts sensitive Windows usernames inside paths.
pub fn sanitize_path(value: &str) -> String {
    #[cfg(windows)]
    let user = std::env::var("USERNAME").unwrap_or_default();
    #[cfg(not(windows))]
    let user = std::env::var("USER").unwrap_or_default();
    if user.trim().is_empty() {
        return value.to_string();
    }
    replace_case_insensitive(value, user.trim(), "%USERNAME%")
}

pub fn replace_case_insensitive(haystack: &str, needle: &str, replacement: &str) -> String {
    if needle.is_empty() {
        return haystack.to_string();
    }

    // Fast path when UTF-8 byte lengths are preserved under lowercasing.
    let hay_lower = haystack.to_lowercase();
    let needle_lower = needle.to_lowercase();
    if hay_lower.len() == haystack.len() && needle_lower.len() == needle.len() {
        let mut out = String::with_capacity(haystack.len());
        let mut last = 0usize;
        while let Some(rel) = hay_lower[last..].find(&needle_lower) {
            let start = last + rel;
            out.push_str(&haystack[last..start]);
            out.push_str(replacement);
            last = start + needle.len();
        }
        out.push_str(&haystack[last..]);
        return out;
    }

    // Unicode-safe fallback when lowercasing changes byte length (e.g. Turkish 'İ', German 'ẞ').
    // Maps each source char span to its lowercased chars so matching never skips redaction.
    let needle_chars: Vec<char> = needle_lower.chars().collect();
    if needle_chars.is_empty() {
        return haystack.to_string();
    }

    let mut folded: Vec<char> = Vec::with_capacity(hay_lower.chars().count());
    let mut folded_byte_starts: Vec<usize> = Vec::with_capacity(haystack.len());
    let mut folded_byte_ends: Vec<usize> = Vec::with_capacity(haystack.len());
    for (byte_start, ch) in haystack.char_indices() {
        let byte_end = byte_start + ch.len_utf8();
        for lower_ch in ch.to_lowercase() {
            folded.push(lower_ch);
            folded_byte_starts.push(byte_start);
            folded_byte_ends.push(byte_end);
        }
    }

    let mut out = String::with_capacity(haystack.len());
    let mut last_byte = 0usize;
    let mut idx = 0usize;
    while idx + needle_chars.len() <= folded.len() {
        if folded[idx..idx + needle_chars.len()] == needle_chars[..] {
            let match_start = folded_byte_starts[idx];
            let match_end = folded_byte_ends[idx + needle_chars.len() - 1];
            if match_start >= last_byte {
                out.push_str(&haystack[last_byte..match_start]);
                out.push_str(replacement);
                last_byte = match_end;
                idx += needle_chars.len();
                continue;
            }
        }
        idx += 1;
    }
    out.push_str(&haystack[last_byte..]);
    out
}

pub fn contains_ascii_ci(haystack: &str, needle: &str) -> bool {
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    if n.is_empty() {
        return true;
    }
    if h.len() < n.len() {
        return false;
    }
    h.windows(n.len()).any(|w| w.eq_ignore_ascii_case(n))
}
