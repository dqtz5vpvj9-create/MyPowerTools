//! Process-tree selection, classification, aggregation, churn detection, and measurement runner.

use crate::budget::BudgetPolicy;
use crate::json::{JsonObj, JsonValue};
use crate::model::{
    BucketMetrics, EvidenceSource, MIB, OFFICIAL_BINARIES, Platform, ProcessCategory,
    ProcessSample, REQUIRED_DESKTOP_BINARIES, REQUIRED_SHELL_CLOSED_BINARIES, Scenario,
    SnapshotError, SnapshotErrorAcceptance, SnapshotErrorKind, TreeSnapshot, canonical_binary_name,
    format_mib, within_budget_f64,
};
use crate::sampler::ProcessSampler;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

/// Known OS WebView helper executable names (compared case-insensitively without `.exe`).
const WEBVIEW_NAMES: &[&str] = &[
    "mpt-web",
    "msedgewebview2",
    "webview2",
    "com.apple.webkit.webcontent",
    "com.apple.webkit.networking",
    "com.apple.webkit.gpu",
    "webkit",
    "webkitwebprocess",
    "webkitnetworkprocess",
    "qtwebengineprocess",
];

/// Configuration for selecting the MyPowerTools process tree from a system snapshot.
#[derive(Clone, Debug)]
pub struct SelectionConfig {
    pub target_binaries: Vec<String>,
    pub target_root: Option<String>,
}

impl Default for SelectionConfig {
    fn default() -> Self {
        Self {
            target_binaries: OFFICIAL_BINARIES
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
            target_root: None,
        }
    }
}

/// Classifies a process sample into `Shell`, `Background`, `WebView`, or `ThirdParty`.
pub fn classify_process(sample: &ProcessSample) -> ProcessCategory {
    let canonical = sample.canonical_name();
    let lower = canonical.to_ascii_lowercase();
    if lower == "mypowertools" {
        return ProcessCategory::Shell;
    }
    if WEBVIEW_NAMES.iter().any(|w| *w == lower) || lower.contains("webkit") {
        return ProcessCategory::WebView;
    }
    if OFFICIAL_BINARIES
        .iter()
        .any(|b| b.eq_ignore_ascii_case(&canonical))
    {
        return ProcessCategory::Background;
    }
    ProcessCategory::ThirdParty
}

/// Returns `true` if `exe_path` lies inside `target_root` (normalizing slashes).
pub fn path_is_under_root(exe_path: &str, target_root: &str, case_insensitive: bool) -> bool {
    let norm = |s: &str| {
        let mut out = s.replace('\\', "/");
        while out.ends_with('/') && out.len() > 1 {
            out.pop();
        }
        if case_insensitive {
            out.to_ascii_lowercase()
        } else {
            out
        }
    };
    let exe = norm(exe_path);
    let root = norm(target_root);
    if root.is_empty() {
        return false;
    }
    if root == "/" {
        return exe.starts_with('/');
    }
    exe == root || (exe.starts_with(&root) && exe.as_bytes().get(root.len()) == Some(&b'/'))
}

/// Expands a full system snapshot to the matched MPT roots plus all descendant processes.
pub fn select_process_tree(
    all: &BTreeMap<u32, ProcessSample>,
    cfg: &SelectionConfig,
    platform: Platform,
) -> BTreeMap<u32, ProcessSample> {
    let case_insensitive = matches!(platform, Platform::Windows);
    let target_set: BTreeSet<String> = cfg
        .target_binaries
        .iter()
        .map(|s| canonical_binary_name(s).to_ascii_lowercase())
        .collect();

    let mut selected: BTreeSet<u32> = all
        .iter()
        .filter(|(_, sample)| {
            let under_root = match cfg.target_root.as_deref() {
                Some(root) => path_is_under_root(&sample.exe_path, root, case_insensitive),
                None => false,
            };
            let name_match = target_set.contains(&sample.canonical_name().to_ascii_lowercase());
            match cfg.target_root {
                Some(_) => {
                    under_root || (name_match && sample.exe_path.trim().is_empty())
                }
                None => name_match,
            }
        })
        .map(|(pid, _)| *pid)
        .collect();

    loop {
        let before = selected.len();
        for (pid, sample) in all {
            if !selected.contains(pid) && selected.contains(&sample.parent_pid) {
                selected.insert(*pid);
            }
        }
        if selected.len() == before {
            break;
        }
    }

    selected
        .into_iter()
        .filter_map(|pid| all.get(&pid).cloned().map(|s| (pid, s)))
        .collect()
}

/// Reaped-child CPU and wakeup delta for a single surviving parent process.
#[derive(Clone, Debug, PartialEq)]
pub struct ReapedChildDelta {
    pub cpu_seconds: f64,
    pub user_cpu_seconds: f64,
    pub kernel_cpu_seconds: f64,
    pub interrupt_wakeups: u64,
    pub package_idle_wakeups: u64,
}

impl ReapedChildDelta {
    pub fn to_json(&self) -> JsonValue {
        JsonObj::new()
            .insert("cpu_seconds", JsonValue::from_f64(self.cpu_seconds))
            .insert(
                "user_cpu_seconds",
                JsonValue::from_f64(self.user_cpu_seconds),
            )
            .insert(
                "kernel_cpu_seconds",
                JsonValue::from_f64(self.kernel_cpu_seconds),
            )
            .insert(
                "interrupt_wakeups",
                JsonValue::from_u64(self.interrupt_wakeups),
            )
            .insert(
                "package_idle_wakeups",
                JsonValue::from_u64(self.package_idle_wakeups),
            )
            .build()
    }
}

/// Computed per-process metrics across a measurement window.
#[derive(Clone, Debug, PartialEq)]
pub struct ProcessReportRow {
    pub pid: u32,
    pub parent_pid: u32,
    pub name: String,
    pub category: ProcessCategory,
    pub exe_path: String,
    pub private_commit_bytes: Option<u64>,
    pub private_commit_delta_bytes: Option<i64>,
    pub resident_bytes: Option<u64>,
    pub resident_delta_bytes: Option<i64>,
    pub user_cpu_percent: Option<f64>,
    pub kernel_cpu_percent: Option<f64>,
    pub total_cpu_percent: Option<f64>,
    pub interrupt_wakeups_delta: Option<u64>,
    pub package_idle_wakeups_delta: Option<u64>,
    pub handle_count: Option<u64>,
    pub reaped_children: Option<ReapedChildDelta>,
}

impl ProcessReportRow {
    pub fn to_json(&self) -> JsonValue {
        JsonObj::new()
            .insert("pid", JsonValue::from_u64(u64::from(self.pid)))
            .insert("parent_pid", JsonValue::from_u64(u64::from(self.parent_pid)))
            .insert("name", JsonValue::String(self.name.clone()))
            .insert(
                "category",
                JsonValue::String(self.category.as_str().to_owned()),
            )
            .insert("exe_path", JsonValue::String(self.exe_path.clone()))
            .insert(
                "private_commit_bytes",
                JsonValue::from_opt_u64(self.private_commit_bytes),
            )
            .insert(
                "private_commit_delta_bytes",
                JsonValue::from_opt_i64(self.private_commit_delta_bytes),
            )
            .insert("resident_bytes", JsonValue::from_opt_u64(self.resident_bytes))
            .insert(
                "resident_delta_bytes",
                JsonValue::from_opt_i64(self.resident_delta_bytes),
            )
            .insert(
                "user_cpu_percent",
                JsonValue::from_opt_f64(self.user_cpu_percent),
            )
            .insert(
                "kernel_cpu_percent",
                JsonValue::from_opt_f64(self.kernel_cpu_percent),
            )
            .insert(
                "total_cpu_percent",
                JsonValue::from_opt_f64(self.total_cpu_percent),
            )
            .insert(
                "interrupt_wakeups_delta",
                JsonValue::from_opt_u64(self.interrupt_wakeups_delta),
            )
            .insert(
                "package_idle_wakeups_delta",
                JsonValue::from_opt_u64(self.package_idle_wakeups_delta),
            )
            .insert("handle_count", JsonValue::from_opt_u64(self.handle_count))
            .insert(
                "reaped_children",
                match &self.reaped_children {
                    Some(d) => d.to_json(),
                    None => JsonValue::Null,
                },
            )
            .build()
    }
}

/// Time-series sample recorded for each interval during a timed run.
#[derive(Clone, Debug, PartialEq)]
pub struct IntervalSample {
    pub elapsed_secs: f64,
    pub total_cpu_percent: Option<f64>,
    pub shell_cpu_percent: Option<f64>,
    pub reaped_child_cpu_percent: Option<f64>,
    pub desktop_private_commit_bytes: Option<u64>,
    pub desktop_resident_bytes: Option<u64>,
    pub shell_private_commit_bytes: Option<u64>,
    pub background_private_commit_bytes: Option<u64>,
    pub webview_private_commit_bytes: Option<u64>,
    pub third_party_private_commit_bytes: Option<u64>,
    pub process_count: usize,
}

impl IntervalSample {
    pub fn to_json(&self) -> JsonValue {
        JsonObj::new()
            .insert("elapsed_secs", JsonValue::from_f64(self.elapsed_secs))
            .insert(
                "total_cpu_percent",
                JsonValue::from_opt_f64(self.total_cpu_percent),
            )
            .insert(
                "shell_cpu_percent",
                JsonValue::from_opt_f64(self.shell_cpu_percent),
            )
            .insert(
                "reaped_child_cpu_percent",
                JsonValue::from_opt_f64(self.reaped_child_cpu_percent),
            )
            .insert(
                "desktop_private_commit_bytes",
                JsonValue::from_opt_u64(self.desktop_private_commit_bytes),
            )
            .insert(
                "desktop_resident_bytes",
                JsonValue::from_opt_u64(self.desktop_resident_bytes),
            )
            .insert(
                "shell_private_commit_bytes",
                JsonValue::from_opt_u64(self.shell_private_commit_bytes),
            )
            .insert(
                "background_private_commit_bytes",
                JsonValue::from_opt_u64(self.background_private_commit_bytes),
            )
            .insert(
                "webview_private_commit_bytes",
                JsonValue::from_opt_u64(self.webview_private_commit_bytes),
            )
            .insert(
                "third_party_private_commit_bytes",
                JsonValue::from_opt_u64(self.third_party_private_commit_bytes),
            )
            .insert("process_count", JsonValue::from_usize(self.process_count))
            .build()
    }
}

/// Complete report for a one-off read-only process snapshot.
#[derive(Clone, Debug)]
pub struct SnapshotReport {
    pub measured_at: String,
    pub platform: Platform,
    pub architecture: String,
    pub os_version: String,
    pub source: EvidenceSource,
    pub processes: Vec<ProcessReportRow>,
    pub buckets: BTreeMap<ProcessCategory, BucketMetrics>,
    pub desktop_private_commit_bytes: Option<u64>,
    pub desktop_resident_bytes: Option<u64>,
    pub tree_total_private_commit_bytes: Option<u64>,
    pub tree_total_resident_bytes: Option<u64>,
    pub unresolved_errors: Vec<SnapshotError>,
    pub accepted_errors: Vec<SnapshotError>,
    pub acceptance: SnapshotErrorAcceptance,
    pub passed: bool,
}

impl SnapshotReport {
    pub fn to_json(&self) -> JsonValue {
        let mut buckets_obj = JsonObj::new();
        for (cat, metrics) in &self.buckets {
            buckets_obj = buckets_obj.insert(cat.as_str(), metrics.to_json());
        }
        JsonObj::new()
            .insert("schema_version", JsonValue::from_u64(1))
            .insert("mode", JsonValue::String("snapshot".to_owned()))
            .insert(
                "privilege_mode",
                JsonValue::String("least_privilege_read_only".to_owned()),
            )
            .insert("measured_at", JsonValue::String(self.measured_at.clone()))
            .insert(
                "platform",
                JsonValue::String(self.platform.as_str().to_owned()),
            )
            .insert("architecture", JsonValue::String(self.architecture.clone()))
            .insert("os_version", JsonValue::String(self.os_version.clone()))
            .insert(
                "evidence_source",
                JsonValue::String(self.source.as_str().to_owned()),
            )
            .insert(
                "private_metric_name",
                JsonValue::String(self.platform.private_metric_name().to_owned()),
            )
            .insert(
                "resident_metric_name",
                JsonValue::String(self.platform.resident_metric_name().to_owned()),
            )
            .insert(
                "processes",
                JsonValue::Array(self.processes.iter().map(ProcessReportRow::to_json).collect()),
            )
            .insert("buckets", buckets_obj.build())
            .insert(
                "desktop_private_commit_bytes",
                JsonValue::from_opt_u64(self.desktop_private_commit_bytes),
            )
            .insert(
                "desktop_resident_bytes",
                JsonValue::from_opt_u64(self.desktop_resident_bytes),
            )
            .insert(
                "tree_total_private_commit_bytes",
                JsonValue::from_opt_u64(self.tree_total_private_commit_bytes),
            )
            .insert(
                "tree_total_resident_bytes",
                JsonValue::from_opt_u64(self.tree_total_resident_bytes),
            )
            .insert(
                "unresolved_errors",
                JsonValue::Array(
                    self.unresolved_errors
                        .iter()
                        .map(SnapshotError::to_json)
                        .collect(),
                ),
            )
            .insert(
                "accepted_errors",
                JsonValue::Array(
                    self.accepted_errors
                        .iter()
                        .map(SnapshotError::to_json)
                        .collect(),
                ),
            )
            .insert("error_acceptance", self.acceptance.to_json())
            .insert("evidence_complete", JsonValue::Bool(self.accepted_errors.is_empty() && self.unresolved_errors.is_empty()))
            .insert("qualifies_for_release", JsonValue::Bool(false))
            .insert("passed", JsonValue::Bool(self.passed))
            .build()
    }
}

/// Complete report for a timed measurement run (idle, hidden, closed, webview, custom).
#[derive(Clone, Debug)]
pub struct MeasurementReport {
    pub measured_at: String,
    pub platform: Platform,
    pub architecture: String,
    pub os_version: String,
    pub app_version: Option<String>,
    pub git_commit: Option<String>,
    pub scenario: Scenario,
    pub source: EvidenceSource,
    pub warmup_secs: f64,
    pub elapsed_secs: f64,
    pub sample_count: usize,
    pub budget: BudgetPolicy,
    pub processes: Vec<ProcessReportRow>,
    pub intervals: Vec<IntervalSample>,
    pub buckets: BTreeMap<ProcessCategory, BucketMetrics>,
    pub desktop_private_commit_bytes: Option<u64>,
    pub desktop_resident_bytes: Option<u64>,
    pub tree_total_private_commit_bytes: Option<u64>,
    pub tree_total_resident_bytes: Option<u64>,
    pub resident_cpu_percent: Option<f64>,
    pub reaped_child_cpu_percent: Option<f64>,
    pub total_cpu_percent: Option<f64>,
    pub shell_cpu_percent: Option<f64>,
    pub process_churn: bool,
    pub unresolved_errors: Vec<SnapshotError>,
    pub accepted_errors: Vec<SnapshotError>,
    pub acceptance: SnapshotErrorAcceptance,
    pub issues: Vec<String>,
    pub warnings: Vec<String>,
    pub diagnostic: bool,
    pub evidence_complete: bool,
    pub qualifies_for_release: bool,
    pub passed: bool,
}

impl MeasurementReport {
    pub fn to_json(&self) -> JsonValue {
        let mut buckets_obj = JsonObj::new();
        for (cat, metrics) in &self.buckets {
            buckets_obj = buckets_obj.insert(cat.as_str(), metrics.to_json());
        }
        JsonObj::new()
            .insert("schema_version", JsonValue::from_u64(1))
            .insert("mode", JsonValue::String("measure".to_owned()))
            .insert(
                "privilege_mode",
                JsonValue::String("least_privilege_read_only".to_owned()),
            )
            .insert("measured_at", JsonValue::String(self.measured_at.clone()))
            .insert(
                "platform",
                JsonValue::String(self.platform.as_str().to_owned()),
            )
            .insert("architecture", JsonValue::String(self.architecture.clone()))
            .insert("os_version", JsonValue::String(self.os_version.clone()))
            .insert("app_version", JsonValue::from_opt_str(self.app_version.as_deref()))
            .insert("git_commit", JsonValue::from_opt_str(self.git_commit.as_deref()))
            .insert(
                "scenario",
                JsonValue::String(self.scenario.as_str().to_owned()),
            )
            .insert(
                "evidence_source",
                JsonValue::String(self.source.as_str().to_owned()),
            )
            .insert(
                "private_metric_name",
                JsonValue::String(self.platform.private_metric_name().to_owned()),
            )
            .insert(
                "resident_metric_name",
                JsonValue::String(self.platform.resident_metric_name().to_owned()),
            )
            .insert("warmup_secs", JsonValue::from_f64(self.warmup_secs))
            .insert("elapsed_secs", JsonValue::from_f64(self.elapsed_secs))
            .insert("sample_count", JsonValue::from_usize(self.sample_count))
            .insert("budget", self.budget.to_json())
            .insert("buckets", buckets_obj.build())
            .insert(
                "desktop_private_commit_bytes",
                JsonValue::from_opt_u64(self.desktop_private_commit_bytes),
            )
            .insert(
                "desktop_private_commit_mib",
                JsonValue::from_opt_f64(
                    self.desktop_private_commit_bytes
                        .map(|b| b as f64 / MIB as f64),
                ),
            )
            .insert(
                "desktop_resident_bytes",
                JsonValue::from_opt_u64(self.desktop_resident_bytes),
            )
            .insert(
                "desktop_resident_mib",
                JsonValue::from_opt_f64(
                    self.desktop_resident_bytes.map(|b| b as f64 / MIB as f64),
                ),
            )
            .insert(
                "tree_total_private_commit_bytes",
                JsonValue::from_opt_u64(self.tree_total_private_commit_bytes),
            )
            .insert(
                "tree_total_resident_bytes",
                JsonValue::from_opt_u64(self.tree_total_resident_bytes),
            )
            .insert(
                "resident_cpu_percent",
                JsonValue::from_opt_f64(self.resident_cpu_percent),
            )
            .insert(
                "reaped_child_cpu_percent",
                JsonValue::from_opt_f64(self.reaped_child_cpu_percent),
            )
            .insert(
                "total_cpu_percent",
                JsonValue::from_opt_f64(self.total_cpu_percent),
            )
            .insert(
                "shell_cpu_percent",
                JsonValue::from_opt_f64(self.shell_cpu_percent),
            )
            .insert("process_churn", JsonValue::Bool(self.process_churn))
            .insert(
                "processes",
                JsonValue::Array(self.processes.iter().map(ProcessReportRow::to_json).collect()),
            )
            .insert(
                "intervals",
                JsonValue::Array(self.intervals.iter().map(IntervalSample::to_json).collect()),
            )
            .insert(
                "unresolved_errors",
                JsonValue::Array(
                    self.unresolved_errors
                        .iter()
                        .map(SnapshotError::to_json)
                        .collect(),
                ),
            )
            .insert(
                "accepted_errors",
                JsonValue::Array(
                    self.accepted_errors
                        .iter()
                        .map(SnapshotError::to_json)
                        .collect(),
                ),
            )
            .insert("error_acceptance", self.acceptance.to_json())
            .insert(
                "issues",
                JsonValue::Array(
                    self.issues
                        .iter()
                        .map(|s| JsonValue::String(s.clone()))
                        .collect(),
                ),
            )
            .insert(
                "warnings",
                JsonValue::Array(
                    self.warnings
                        .iter()
                        .map(|s| JsonValue::String(s.clone()))
                        .collect(),
                ),
            )
            .insert("diagnostic", JsonValue::Bool(self.diagnostic))
            .insert("evidence_complete", JsonValue::Bool(self.evidence_complete))
            .insert(
                "qualifies_for_release",
                JsonValue::Bool(self.qualifies_for_release),
            )
            .insert("passed", JsonValue::Bool(self.passed))
            .build()
    }
}

/// Evaluates a single read-only process snapshot without spawning any client.
pub fn evaluate_snapshot(
    before: &TreeSnapshot,
    after: &TreeSnapshot,
    acceptance: &SnapshotErrorAcceptance,
) -> SnapshotReport {
    let mut all_errors = before.errors.clone();
    all_errors.extend(after.errors.clone());

    if before.processes.is_empty() {
        all_errors.push(SnapshotError {
            kind: SnapshotErrorKind::ProcessExited,
            pid: None,
            process_name: None,
            message: "no matching MyPowerTools processes found during snapshot".to_owned(),
            os_code: None,
        });
    }

    let before_ids: BTreeMap<u32, (&str, u32)> = before
        .processes
        .iter()
        .map(|(pid, p)| (*pid, (p.name.as_str(), p.parent_pid)))
        .collect();
    let after_ids: BTreeMap<u32, (&str, u32)> = after
        .processes
        .iter()
        .map(|(pid, p)| (*pid, (p.name.as_str(), p.parent_pid)))
        .collect();
    if before_ids != after_ids {
        all_errors.push(SnapshotError {
            kind: SnapshotErrorKind::ProcessExited,
            pid: None,
            process_name: None,
            message: "process group changed during snapshot sampling".to_owned(),
            os_code: None,
        });
    }

    for sample in after.processes.values() {
        if sample.exiting {
            all_errors.push(SnapshotError {
                kind: SnapshotErrorKind::ProcessExited,
                pid: Some(sample.pid),
                process_name: Some(sample.name.clone()),
                message: format!("PID {} is exiting", sample.pid),
                os_code: None,
            });
        }
        if sample.start_token == Some(0) {
            all_errors.push(SnapshotError {
                kind: SnapshotErrorKind::ProcessStarting,
                pid: Some(sample.pid),
                process_name: Some(sample.name.clone()),
                message: format!("PID {} has not finished starting", sample.pid),
                os_code: None,
            });
        }
        if sample.private_commit_bytes.is_none() {
            all_errors.push(SnapshotError {
                kind: SnapshotErrorKind::MemoryUnavailable,
                pid: Some(sample.pid),
                process_name: Some(sample.name.clone()),
                message: format!(
                    "PID {} ({}) missing {}",
                    sample.pid,
                    sample.name,
                    after.platform.private_metric_name()
                ),
                os_code: None,
            });
        }
    }

    let (unresolved_errors, accepted_errors) = partition_errors(all_errors, acceptance, false);

    let mut rows: Vec<ProcessReportRow> = after
        .processes
        .values()
        .map(|p| ProcessReportRow {
            pid: p.pid,
            parent_pid: p.parent_pid,
            name: p.name.clone(),
            category: classify_process(p),
            exe_path: p.exe_path.clone(),
            private_commit_bytes: p.private_commit_bytes,
            private_commit_delta_bytes: None,
            resident_bytes: p.resident_bytes,
            resident_delta_bytes: None,
            user_cpu_percent: None,
            kernel_cpu_percent: None,
            total_cpu_percent: None,
            interrupt_wakeups_delta: None,
            package_idle_wakeups_delta: None,
            handle_count: p.handle_count,
            reaped_children: None,
        })
        .collect();
    rows.sort_by(|a, b| {
        b.private_commit_bytes
            .unwrap_or(0)
            .cmp(&a.private_commit_bytes.unwrap_or(0))
            .then_with(|| a.pid.cmp(&b.pid))
    });

    let buckets = aggregate_buckets(&rows);
    let desktop_private = sum_desktop_private(&buckets);
    let desktop_resident = sum_desktop_resident(&buckets);
    let tree_total_private = sum_all_private(&rows);
    let tree_total_resident = sum_all_resident(&rows);
    let passed = unresolved_errors.is_empty() && desktop_private.is_some();

    SnapshotReport {
        measured_at: after.captured_at.clone(),
        platform: after.platform,
        architecture: after.architecture.clone(),
        os_version: after.os_version.clone(),
        source: after.source,
        processes: rows,
        buckets,
        desktop_private_commit_bytes: desktop_private,
        desktop_resident_bytes: desktop_resident,
        tree_total_private_commit_bytes: tree_total_private,
        tree_total_resident_bytes: tree_total_resident,
        unresolved_errors,
        accepted_errors,
        acceptance: acceptance.clone(),
        passed,
    }
}

/// Parameters for evaluating a sequence of snapshots into a `MeasurementReport`.
#[derive(Clone, Debug)]
pub struct MeasureOptions {
    pub scenario: Scenario,
    pub warmup_secs: f64,
    pub budget: BudgetPolicy,
    pub required_binaries: Vec<String>,
    pub forbidden_binaries: Vec<String>,
    pub allow_diagnostic: bool,
    pub require_live_evidence: bool,
    pub acceptance: SnapshotErrorAcceptance,
    pub module_state_path: Option<String>,
    pub app_version: Option<String>,
    pub git_commit: Option<String>,
}

impl Default for MeasureOptions {
    fn default() -> Self {
        Self {
            scenario: Scenario::IdleBaseline,
            warmup_secs: 60.0,
            budget: BudgetPolicy::default(),
            required_binaries: Vec::new(),
            forbidden_binaries: Vec::new(),
            allow_diagnostic: false,
            require_live_evidence: true,
            acceptance: SnapshotErrorAcceptance::default(),
            module_state_path: None,
            app_version: None,
            git_commit: None,
        }
    }
}

/// Captures a live timed series of snapshots using `sampler` without launching/killing anything.
pub fn run_live_measurement(
    sampler: &dyn ProcessSampler,
    selection: &SelectionConfig,
    options: &MeasureOptions,
    duration_secs: f64,
    interval_secs: f64,
) -> Result<MeasurementReport, String> {
    options.budget.validate()?;
    options.acceptance.validate()?;
    if !duration_secs.is_finite() || duration_secs <= 0.0 {
        return Err("duration must be a finite positive value".to_owned());
    }
    if !interval_secs.is_finite() || interval_secs <= 0.0 {
        return Err("interval must be a finite positive value".to_owned());
    }
    if !options.warmup_secs.is_finite() || options.warmup_secs < 0.0 {
        return Err("warmup must be finite and non-negative".to_owned());
    }

    if options.warmup_secs > 0.0 {
        thread::sleep(Duration::from_secs_f64(options.warmup_secs));
    }

    let mut snapshots = Vec::new();
    let start = Instant::now();
    snapshots.push(sampler.sample(selection, 0.0)?);
    loop {
        let elapsed = start.elapsed().as_secs_f64();
        if elapsed >= duration_secs {
            break;
        }
        let sleep_secs = interval_secs.min(duration_secs - elapsed);
        thread::sleep(Duration::from_secs_f64(sleep_secs));
        let now = start.elapsed().as_secs_f64();
        snapshots.push(sampler.sample(selection, now)?);
    }

    evaluate_measurement_series(&snapshots, options)
}

/// Evaluates an ordered sequence of at least 2 snapshots into a full `MeasurementReport`.
pub fn evaluate_measurement_series(
    snapshots: &[TreeSnapshot],
    options: &MeasureOptions,
) -> Result<MeasurementReport, String> {
    options.budget.validate()?;
    options.acceptance.validate()?;
    if snapshots.len() < 2 {
        return Err("timed measurement requires at least 2 snapshots".to_owned());
    }

    let first = &snapshots[0];
    let last = &snapshots[snapshots.len() - 1];
    let elapsed = last.timestamp_secs - first.timestamp_secs;
    if !elapsed.is_finite() || elapsed <= 0.0 {
        return Err(format!(
            "measurement elapsed_secs must be strictly positive (got {elapsed})"
        ));
    }

    let mut issues = Vec::new();
    let mut warnings = Vec::new();
    let mut all_errors = Vec::new();
    let mut process_churn = false;

    for snap in snapshots {
        all_errors.extend(snap.errors.clone());
    }

    let any_fixture = snapshots.iter().any(|s| s.source != EvidenceSource::LiveOs);
    let source = if any_fixture {
        EvidenceSource::Fixture
    } else {
        EvidenceSource::LiveOs
    };

    if options.require_live_evidence && source != EvidenceSource::LiveOs {
        issues.push(
            "measurement evidence is not live_os; fixture data cannot satisfy release acceptance"
                .to_owned(),
        );
    }

    let required_duration = options.budget.required_duration_secs(last.platform);
    let diagnostic = options.allow_diagnostic
        || elapsed + 1e-9 < required_duration
        || options.warmup_secs + 1e-9 < options.budget.min_warmup_secs
        || !options.budget.meets_release_limits()
        || source != EvidenceSource::LiveOs;

    if diagnostic && !options.allow_diagnostic {
        if elapsed + 1e-9 < required_duration {
            issues.push(format!(
                "elapsed {elapsed:.2}s is below required {required_duration:.2}s minimum"
            ));
        }
        if options.warmup_secs + 1e-9 < options.budget.min_warmup_secs {
            issues.push(format!(
                "warmup {:.2}s is below required {:.2}s minimum",
                options.warmup_secs, options.budget.min_warmup_secs
            ));
        }
        if !options.budget.meets_release_limits() {
            issues.push("configured budgets loosen canonical release limits".to_owned());
        }
    } else if options.allow_diagnostic {
        warnings.push("diagnostic run does not qualify for release acceptance".to_owned());
    }

    let first_pids: BTreeSet<u32> = first.processes.keys().copied().collect();
    let mut intervals = Vec::with_capacity(snapshots.len().saturating_sub(1));

    for pair in snapshots.windows(2) {
        let prev = &pair[0];
        let curr = &pair[1];
        let dt = curr.timestamp_secs - prev.timestamp_secs;
        if !dt.is_finite() || dt <= 0.0 {
            issues.push(format!(
                "non-monotonic snapshot timestamp detected (dt={dt:.6}s)"
            ));
            continue;
        }
        let prev_pids: BTreeSet<u32> = prev.processes.keys().copied().collect();
        let curr_pids: BTreeSet<u32> = curr.processes.keys().copied().collect();
        if curr_pids != first_pids || curr_pids != prev_pids {
            process_churn = true;
        }
        let mut step_cpu = 0.0f64;
        let mut step_shell_cpu = 0.0f64;
        let mut step_cpu_complete = true;
        let mut step_shell_complete = true;
        let mut step_reaped = 0.0f64;
        let mut step_reaped_complete = prev_pids == curr_pids;

        for (pid, cur_p) in &curr.processes {
            if cur_p.exiting {
                process_churn = true;
                all_errors.push(SnapshotError {
                    kind: SnapshotErrorKind::ProcessExited,
                    pid: Some(*pid),
                    process_name: Some(cur_p.name.clone()),
                    message: format!("PID {pid} was exiting during observation"),
                    os_code: None,
                });
            }
            if cur_p.start_token == Some(0) {
                process_churn = true;
                all_errors.push(SnapshotError {
                    kind: SnapshotErrorKind::ProcessStarting,
                    pid: Some(*pid),
                    process_name: Some(cur_p.name.clone()),
                    message: format!("PID {pid} was starting during observation"),
                    os_code: None,
                });
            }
            if let Some(first_p) = first.processes.get(pid) {
                if let (Some(a), Some(b)) = (first_p.start_token, cur_p.start_token) {
                    if a != b {
                        process_churn = true;
                        all_errors.push(SnapshotError {
                            kind: SnapshotErrorKind::PidReused,
                            pid: Some(*pid),
                            process_name: Some(cur_p.name.clone()),
                            message: format!("PID {pid} start token changed ({a} -> {b})"),
                            os_code: None,
                        });
                    }
                }
            }
            if let Some(prev_p) = prev.processes.get(pid) {
                match (prev_p.total_cpu_seconds(), cur_p.total_cpu_seconds()) {
                    (Some(a), Some(b)) if b >= a => {
                        let d = b - a;
                        step_cpu += d;
                        if classify_process(cur_p) == ProcessCategory::Shell {
                            step_shell_cpu += d;
                        }
                    }
                    (Some(a), Some(b)) => {
                        step_cpu_complete = false;
                        if classify_process(cur_p) == ProcessCategory::Shell {
                            step_shell_complete = false;
                        }
                        all_errors.push(SnapshotError {
                            kind: SnapshotErrorKind::CpuUnavailable,
                            pid: Some(*pid),
                            process_name: Some(cur_p.name.clone()),
                            message: format!("PID {pid} CPU time decreased ({a:.6} -> {b:.6})"),
                            os_code: None,
                        });
                    }
                    _ => {
                        step_cpu_complete = false;
                        if classify_process(cur_p) == ProcessCategory::Shell {
                            step_shell_complete = false;
                        }
                    }
                }
                match compute_reaped_delta(prev_p, cur_p) {
                    Ok(Some(delta)) => {
                        if delta.cpu_seconds > 0.0
                            || delta.interrupt_wakeups > 0
                            || delta.package_idle_wakeups > 0
                        {
                            process_churn = true;
                        }
                        step_reaped += delta.cpu_seconds;
                    }
                    Ok(None) => {
                        step_reaped_complete = false;
                    }
                    Err(err) => {
                        step_reaped_complete = false;
                        all_errors.push(err);
                    }
                }
            } else {
                step_cpu_complete = false;
                step_reaped_complete = false;
            }
        }

        let cur_buckets = aggregate_snapshot_buckets(curr);
        intervals.push(IntervalSample {
            elapsed_secs: curr.timestamp_secs - first.timestamp_secs,
            total_cpu_percent: if step_cpu_complete {
                let reaped_add = if step_reaped_complete {
                    step_reaped
                } else {
                    0.0
                };
                Some((step_cpu + reaped_add) / dt * 100.0)
            } else {
                None
            },
            shell_cpu_percent: if step_shell_complete {
                Some(step_shell_cpu / dt * 100.0)
            } else {
                None
            },
            reaped_child_cpu_percent: if step_reaped_complete {
                Some(step_reaped / dt * 100.0)
            } else {
                None
            },
            desktop_private_commit_bytes: sum_desktop_private(&cur_buckets),
            desktop_resident_bytes: sum_desktop_resident(&cur_buckets),
            shell_private_commit_bytes: cur_buckets
                .get(&ProcessCategory::Shell)
                .and_then(|b| b.private_commit_bytes),
            background_private_commit_bytes: cur_buckets
                .get(&ProcessCategory::Background)
                .and_then(|b| b.private_commit_bytes),
            webview_private_commit_bytes: cur_buckets
                .get(&ProcessCategory::WebView)
                .and_then(|b| b.private_commit_bytes),
            third_party_private_commit_bytes: cur_buckets
                .get(&ProcessCategory::ThirdParty)
                .and_then(|b| b.private_commit_bytes),
            process_count: curr.processes.len(),
        });
    }

    // Check required / forbidden binaries for the scenario.
    let running_canonical: BTreeSet<String> = last
        .processes
        .values()
        .map(|p| p.canonical_name().to_ascii_lowercase())
        .collect();
    let mut required: BTreeSet<String> = options
        .required_binaries
        .iter()
        .map(|s| canonical_binary_name(s).to_ascii_lowercase())
        .collect();
    match options.scenario {
        Scenario::ShellClosed | Scenario::IdleBaseline => {
            for b in REQUIRED_SHELL_CLOSED_BINARIES {
                required.insert(b.to_ascii_lowercase());
            }
        }
        Scenario::ShellVisible | Scenario::ShellHidden | Scenario::WebViewActive => {
            for b in REQUIRED_DESKTOP_BINARIES {
                required.insert(b.to_ascii_lowercase());
            }
        }
        Scenario::Custom => {}
    }

    let mut forbidden: BTreeSet<String> = options
        .forbidden_binaries
        .iter()
        .map(|s| canonical_binary_name(s).to_ascii_lowercase())
        .collect();
    if options.scenario.requires_shell_absent() {
        forbidden.insert("mypowertools".to_owned());
    }

    for req in &required {
        if !running_canonical.contains(req) {
            issues.push(format!("missing required binary '{req}'"));
        }
    }
    for forb in &forbidden {
        if running_canonical.contains(forb) {
            issues.push(format!(
                "forbidden binary '{forb}' is running for scenario {}",
                options.scenario
            ));
        }
    }

    // Optional explicit disabled-module verification (caller-supplied path only; never reads home dir).
    if let Some(state_path) = options.module_state_path.as_deref() {
        match check_disabled_modules_not_running(Path::new(state_path), &running_canonical) {
            Ok(violators) => {
                if !violators.is_empty() {
                    issues.push(format!(
                        "disabled module binaries still running: {}",
                        violators.join(", ")
                    ));
                }
            }
            Err(e) => {
                issues.push(format!("failed to read module state '{state_path}': {e}"));
            }
        }
    }

    // Compute per-process rows across [first, last].
    let mut rows = Vec::new();
    let mut resident_cpu_sum = 0.0f64;
    let mut resident_cpu_complete = !first.processes.is_empty() && !last.processes.is_empty();
    let mut reaped_cpu_sum = 0.0f64;
    let mut reaped_cpu_complete = first.processes.len() == last.processes.len()
        && first.processes.keys().eq(last.processes.keys());
    let mut shell_cpu_sum = 0.0f64;
    let mut shell_cpu_complete = true;
    let mut saw_shell = false;

    for (pid, end_p) in &last.processes {
        let cat = classify_process(end_p);
        let start_p = first.processes.get(pid);
        let (priv_delta, res_delta, user_pct, kern_pct, total_pct, int_delta, idle_delta, reaped) =
            if let Some(sp) = start_p {
                let pd = match (sp.private_commit_bytes, end_p.private_commit_bytes) {
                    (Some(a), Some(b)) => Some(b as i64 - a as i64),
                    _ => None,
                };
                let rd = match (sp.resident_bytes, end_p.resident_bytes) {
                    (Some(a), Some(b)) => Some(b as i64 - a as i64),
                    _ => None,
                };
                let up = match (sp.user_cpu_seconds, end_p.user_cpu_seconds) {
                    (Some(a), Some(b)) if b >= a => Some((b - a) / elapsed * 100.0),
                    _ => None,
                };
                let kp = match (sp.kernel_cpu_seconds, end_p.kernel_cpu_seconds) {
                    (Some(a), Some(b)) if b >= a => Some((b - a) / elapsed * 100.0),
                    _ => None,
                };
                let tp = match (up, kp) {
                    (Some(u), Some(k)) => {
                        resident_cpu_sum += u + k;
                        if cat == ProcessCategory::Shell {
                            saw_shell = true;
                            shell_cpu_sum += u + k;
                        }
                        Some(u + k)
                    }
                    _ => {
                        resident_cpu_complete = false;
                        if cat == ProcessCategory::Shell {
                            saw_shell = true;
                            shell_cpu_complete = false;
                        }
                        all_errors.push(SnapshotError {
                            kind: SnapshotErrorKind::CpuUnavailable,
                            pid: Some(*pid),
                            process_name: Some(end_p.name.clone()),
                            message: format!(
                                "PID {pid} ({}) missing user/kernel CPU counters",
                                end_p.name
                            ),
                            os_code: None,
                        });
                        None
                    }
                };
                let id = match (sp.interrupt_wakeups, end_p.interrupt_wakeups) {
                    (Some(a), Some(b)) if b >= a => Some(b - a),
                    _ => None,
                };
                let p_idle = match (sp.package_idle_wakeups, end_p.package_idle_wakeups) {
                    (Some(a), Some(b)) if b >= a => Some(b - a),
                    _ => None,
                };
                let rd_child = match compute_reaped_delta(sp, end_p) {
                    Ok(Some(d)) => {
                        reaped_cpu_sum += d.cpu_seconds;
                        Some(d)
                    }
                    Ok(None) => {
                        reaped_cpu_complete = false;
                        None
                    }
                    Err(err) => {
                        reaped_cpu_complete = false;
                        all_errors.push(err);
                        None
                    }
                };
                (pd, rd, up, kp, tp, id, p_idle, rd_child)
            } else {
                resident_cpu_complete = false;
                reaped_cpu_complete = false;
                if cat == ProcessCategory::Shell {
                    saw_shell = true;
                    shell_cpu_complete = false;
                }
                (None, None, None, None, None, None, None, None)
            };

        if end_p.private_commit_bytes.is_none() {
            all_errors.push(SnapshotError {
                kind: SnapshotErrorKind::MemoryUnavailable,
                pid: Some(*pid),
                process_name: Some(end_p.name.clone()),
                message: format!(
                    "PID {pid} ({}) missing {}",
                    end_p.name,
                    last.platform.private_metric_name()
                ),
                os_code: None,
            });
        }

        rows.push(ProcessReportRow {
            pid: *pid,
            parent_pid: end_p.parent_pid,
            name: end_p.name.clone(),
            category: cat,
            exe_path: end_p.exe_path.clone(),
            private_commit_bytes: end_p.private_commit_bytes,
            private_commit_delta_bytes: priv_delta,
            resident_bytes: end_p.resident_bytes,
            resident_delta_bytes: res_delta,
            user_cpu_percent: user_pct,
            kernel_cpu_percent: kern_pct,
            total_cpu_percent: total_pct,
            interrupt_wakeups_delta: int_delta,
            package_idle_wakeups_delta: idle_delta,
            handle_count: end_p.handle_count,
            reaped_children: reaped,
        });
    }

    rows.sort_by(|a, b| {
        b.private_commit_bytes
            .unwrap_or(0)
            .cmp(&a.private_commit_bytes.unwrap_or(0))
            .then_with(|| a.pid.cmp(&b.pid))
    });

    if !reaped_cpu_complete {
        all_errors.push(SnapshotError {
            kind: SnapshotErrorKind::ReapedChildUnavailable,
            pid: None,
            process_name: None,
            message: "reaped-child CPU accounting unavailable or incomplete on this run".to_owned(),
            os_code: None,
        });
    }

    if process_churn {
        issues.push("process group churn detected during observation window".to_owned());
    }

    let buckets = aggregate_buckets(&rows);
    let desktop_private = sum_desktop_private(&buckets);
    let desktop_resident = sum_desktop_resident(&buckets);
    let tree_total_private = sum_all_private(&rows);
    let tree_total_resident = sum_all_resident(&rows);

    let resident_cpu_percent = if resident_cpu_complete {
        Some(resident_cpu_sum)
    } else {
        None
    };
    let reaped_child_cpu_percent = if reaped_cpu_complete {
        Some(reaped_cpu_sum / elapsed * 100.0)
    } else {
        None
    };
    let total_cpu_percent = resident_cpu_percent.map(|r| r + reaped_child_cpu_percent.unwrap_or(0.0));
    let shell_cpu_percent = if saw_shell && shell_cpu_complete {
        Some(shell_cpu_sum)
    } else if !saw_shell {
        Some(0.0)
    } else {
        None
    };

    // Enforce memory budgets (private commit / physical footprint primary; resident always reported).
    if let Some(bg) = buckets.get(&ProcessCategory::Background) {
        match bg.private_commit_bytes {
            Some(bytes) if bytes > options.budget.background_max_bytes => issues.push(format!(
                "background private memory {} exceeds budget {}",
                format_mib(bytes),
                format_mib(options.budget.background_max_bytes)
            )),
            None if bg.process_count > 0 => {
                issues.push("background private memory reading missing".to_owned())
            }
            _ => {}
        }
        if let Some(res) = bg.resident_bytes {
            if res > options.budget.background_max_bytes {
                let msg = format!(
                    "background resident memory {} exceeds {} reference limit",
                    format_mib(res),
                    format_mib(options.budget.background_max_bytes)
                );
                if options.budget.enforce_resident {
                    issues.push(msg);
                } else {
                    warnings.push(msg);
                }
            }
        }
    }

    if let Some(sh) = buckets.get(&ProcessCategory::Shell) {
        match sh.private_commit_bytes {
            Some(bytes) if bytes > options.budget.shell_max_bytes => issues.push(format!(
                "shell private memory {} exceeds budget {}",
                format_mib(bytes),
                format_mib(options.budget.shell_max_bytes)
            )),
            None if sh.process_count > 0 => {
                issues.push("shell private memory reading missing".to_owned())
            }
            _ => {}
        }
        if let Some(res) = sh.resident_bytes {
            if res > options.budget.shell_max_bytes {
                let msg = format!(
                    "shell resident memory {} exceeds {} reference limit",
                    format_mib(res),
                    format_mib(options.budget.shell_max_bytes)
                );
                if options.budget.enforce_resident {
                    issues.push(msg);
                } else {
                    warnings.push(msg);
                }
            }
        }
    }

    match desktop_private {
        Some(bytes) if bytes > options.budget.desktop_max_bytes => issues.push(format!(
            "desktop (shell+background) private memory {} exceeds budget {}",
            format_mib(bytes),
            format_mib(options.budget.desktop_max_bytes)
        )),
        None => issues.push("desktop private memory total is incomplete/missing".to_owned()),
        _ => {}
    }

    if let Some(res) = desktop_resident {
        if res > options.budget.desktop_max_bytes {
            let msg = format!(
                "desktop (shell+background) resident memory {} exceeds {} reference limit",
                format_mib(res),
                format_mib(options.budget.desktop_max_bytes)
            );
            if options.budget.enforce_resident {
                issues.push(msg);
            } else {
                warnings.push(msg);
            }
        }
    }

    // Enforce full-precision single-core CPU budgets.
    match total_cpu_percent {
        Some(pct) if !within_budget_f64(pct, options.budget.total_cpu_max_percent) => {
            issues.push(format!(
                "combined single-core CPU {pct:.6}% exceeds budget {:.6}%",
                options.budget.total_cpu_max_percent
            ));
        }
        None => issues.push("combined CPU percentage is incomplete/missing".to_owned()),
        _ => {}
    }

    if saw_shell || !options.scenario.requires_shell_absent() {
        match shell_cpu_percent {
            Some(pct) if !within_budget_f64(pct, options.budget.shell_cpu_max_percent) => {
                issues.push(format!(
                    "shell single-core CPU {pct:.6}% exceeds budget {:.6}%",
                    options.budget.shell_cpu_max_percent
                ));
            }
            None => issues.push("shell CPU percentage is incomplete/missing".to_owned()),
            _ => {}
        }
    }

    let release_mode = !options.allow_diagnostic;
    let (unresolved_errors, accepted_errors) =
        partition_errors(all_errors, &options.acceptance, release_mode);

    let evidence_complete = unresolved_errors.is_empty() && accepted_errors.is_empty();
    let passed = issues.is_empty() && unresolved_errors.is_empty();
    let qualifies_for_release = passed
        && !diagnostic
        && !process_churn
        && source == EvidenceSource::LiveOs
        && unresolved_errors.is_empty()
        && options.budget.meets_release_limits()
        && elapsed + 1e-9 >= required_duration
        && options.warmup_secs + 1e-9 >= options.budget.min_warmup_secs;

    Ok(MeasurementReport {
        measured_at: last.captured_at.clone(),
        platform: last.platform,
        architecture: last.architecture.clone(),
        os_version: last.os_version.clone(),
        app_version: options.app_version.clone(),
        git_commit: options.git_commit.clone(),
        scenario: options.scenario,
        source,
        warmup_secs: options.warmup_secs,
        elapsed_secs: elapsed,
        sample_count: snapshots.len(),
        budget: options.budget.clone(),
        processes: rows,
        intervals,
        buckets,
        desktop_private_commit_bytes: desktop_private,
        desktop_resident_bytes: desktop_resident,
        tree_total_private_commit_bytes: tree_total_private,
        tree_total_resident_bytes: tree_total_resident,
        resident_cpu_percent,
        reaped_child_cpu_percent,
        total_cpu_percent,
        shell_cpu_percent,
        process_churn,
        unresolved_errors,
        accepted_errors,
        acceptance: options.acceptance.clone(),
        issues,
        warnings,
        diagnostic,
        evidence_complete,
        qualifies_for_release,
        passed,
    })
}

fn compute_reaped_delta(
    start: &ProcessSample,
    end: &ProcessSample,
) -> Result<Option<ReapedChildDelta>, SnapshotError> {
    if let (Some(st), Some(et)) = (start.start_token, end.start_token) {
        if st == 0 || st != et {
            return Ok(None);
        }
    }
    let (Some(su), Some(eu), Some(sk), Some(ek)) = (
        start.child_user_cpu_seconds,
        end.child_user_cpu_seconds,
        start.child_kernel_cpu_seconds,
        end.child_kernel_cpu_seconds,
    ) else {
        return Ok(None);
    };
    if eu < su || ek < sk {
        return Err(SnapshotError {
            kind: SnapshotErrorKind::ReapedChildCounterDecreased,
            pid: Some(end.pid),
            process_name: Some(end.name.clone()),
            message: format!("PID {} child CPU counter decreased", end.pid),
            os_code: None,
        });
    }
    let si = start.child_interrupt_wakeups.unwrap_or(0);
    let ei = end.child_interrupt_wakeups.unwrap_or(0);
    let sp = start.child_package_idle_wakeups.unwrap_or(0);
    let ep = end.child_package_idle_wakeups.unwrap_or(0);
    if ei < si || ep < sp {
        return Err(SnapshotError {
            kind: SnapshotErrorKind::ReapedChildCounterDecreased,
            pid: Some(end.pid),
            process_name: Some(end.name.clone()),
            message: format!("PID {} child wakeup counter decreased", end.pid),
            os_code: None,
        });
    }
    if let (Some(se), Some(ee)) = (start.child_elapsed_tokens, end.child_elapsed_tokens) {
        if ee < se {
            return Err(SnapshotError {
                kind: SnapshotErrorKind::ReapedChildCounterDecreased,
                pid: Some(end.pid),
                process_name: Some(end.name.clone()),
                message: format!("PID {} child elapsed counter decreased", end.pid),
                os_code: None,
            });
        }
    }
    let du = eu - su;
    let dk = ek - sk;
    Ok(Some(ReapedChildDelta {
        cpu_seconds: du + dk,
        user_cpu_seconds: du,
        kernel_cpu_seconds: dk,
        interrupt_wakeups: ei - si,
        package_idle_wakeups: ep - sp,
    }))
}

fn partition_errors(
    errors: Vec<SnapshotError>,
    acceptance: &SnapshotErrorAcceptance,
    release_mode: bool,
) -> (Vec<SnapshotError>, Vec<SnapshotError>) {
    let mut unresolved = Vec::new();
    let mut accepted = Vec::new();
    let mut seen = BTreeSet::new();
    for err in errors {
        let key = (
            err.kind,
            err.pid,
            err.process_name.clone().unwrap_or_default(),
            err.message.clone(),
        );
        if !seen.insert(key) {
            continue;
        }
        if acceptance.accepts(&err, release_mode) {
            accepted.push(err);
        } else {
            unresolved.push(err);
        }
    }
    (unresolved, accepted)
}

fn aggregate_buckets(rows: &[ProcessReportRow]) -> BTreeMap<ProcessCategory, BucketMetrics> {
    let mut map = BTreeMap::new();
    for cat in [
        ProcessCategory::Shell,
        ProcessCategory::Background,
        ProcessCategory::WebView,
        ProcessCategory::ThirdParty,
    ] {
        let subset: Vec<&ProcessReportRow> = rows.iter().filter(|r| r.category == cat).collect();
        if subset.is_empty() {
            map.insert(
                cat,
                BucketMetrics {
                    process_count: 0,
                    private_commit_bytes: Some(0),
                    resident_bytes: Some(0),
                    user_cpu_percent: Some(0.0),
                    kernel_cpu_percent: Some(0.0),
                    total_cpu_percent: Some(0.0),
                },
            );
            continue;
        }
        let priv_sum = if subset.iter().all(|r| r.private_commit_bytes.is_some()) {
            Some(
                subset
                    .iter()
                    .map(|r| r.private_commit_bytes.unwrap_or(0))
                    .fold(0u64, u64::saturating_add),
            )
        } else {
            None
        };
        let res_sum = if subset.iter().all(|r| r.resident_bytes.is_some()) {
            Some(
                subset
                    .iter()
                    .map(|r| r.resident_bytes.unwrap_or(0))
                    .fold(0u64, u64::saturating_add),
            )
        } else {
            None
        };
        let user_sum = if subset.iter().all(|r| r.user_cpu_percent.is_some()) {
            Some(
                subset
                    .iter()
                    .map(|r| r.user_cpu_percent.unwrap_or(0.0))
                    .sum(),
            )
        } else {
            None
        };
        let kern_sum = if subset.iter().all(|r| r.kernel_cpu_percent.is_some()) {
            Some(
                subset
                    .iter()
                    .map(|r| r.kernel_cpu_percent.unwrap_or(0.0))
                    .sum(),
            )
        } else {
            None
        };
        let tot_sum = if subset.iter().all(|r| r.total_cpu_percent.is_some()) {
            Some(
                subset
                    .iter()
                    .map(|r| r.total_cpu_percent.unwrap_or(0.0))
                    .sum(),
            )
        } else {
            None
        };
        map.insert(
            cat,
            BucketMetrics {
                process_count: subset.len(),
                private_commit_bytes: priv_sum,
                resident_bytes: res_sum,
                user_cpu_percent: user_sum,
                kernel_cpu_percent: kern_sum,
                total_cpu_percent: tot_sum,
            },
        );
    }
    map
}

fn aggregate_snapshot_buckets(snap: &TreeSnapshot) -> BTreeMap<ProcessCategory, BucketMetrics> {
    let rows: Vec<ProcessReportRow> = snap
        .processes
        .values()
        .map(|p| ProcessReportRow {
            pid: p.pid,
            parent_pid: p.parent_pid,
            name: p.name.clone(),
            category: classify_process(p),
            exe_path: p.exe_path.clone(),
            private_commit_bytes: p.private_commit_bytes,
            private_commit_delta_bytes: None,
            resident_bytes: p.resident_bytes,
            resident_delta_bytes: None,
            user_cpu_percent: None,
            kernel_cpu_percent: None,
            total_cpu_percent: None,
            interrupt_wakeups_delta: None,
            package_idle_wakeups_delta: None,
            handle_count: p.handle_count,
            reaped_children: None,
        })
        .collect();
    aggregate_buckets(&rows)
}

fn sum_desktop_private(buckets: &BTreeMap<ProcessCategory, BucketMetrics>) -> Option<u64> {
    let shell = buckets
        .get(&ProcessCategory::Shell)
        .and_then(|b| b.private_commit_bytes)?;
    let bg = buckets
        .get(&ProcessCategory::Background)
        .and_then(|b| b.private_commit_bytes)?;
    Some(shell.saturating_add(bg))
}

fn sum_desktop_resident(buckets: &BTreeMap<ProcessCategory, BucketMetrics>) -> Option<u64> {
    let shell = buckets
        .get(&ProcessCategory::Shell)
        .and_then(|b| b.resident_bytes)?;
    let bg = buckets
        .get(&ProcessCategory::Background)
        .and_then(|b| b.resident_bytes)?;
    Some(shell.saturating_add(bg))
}

fn sum_all_private(rows: &[ProcessReportRow]) -> Option<u64> {
    if rows.is_empty() || rows.iter().any(|r| r.private_commit_bytes.is_none()) {
        return None;
    }
    Some(
        rows.iter()
            .map(|r| r.private_commit_bytes.unwrap_or(0))
            .fold(0u64, u64::saturating_add),
    )
}

fn sum_all_resident(rows: &[ProcessReportRow]) -> Option<u64> {
    if rows.is_empty() || rows.iter().any(|r| r.resident_bytes.is_none()) {
        return None;
    }
    Some(
        rows.iter()
            .map(|r| r.resident_bytes.unwrap_or(0))
            .fold(0u64, u64::saturating_add),
    )
}

fn check_disabled_modules_not_running(
    state_path: &Path,
    running_canonical: &BTreeSet<String>,
) -> Result<Vec<String>, String> {
    let text = std::fs::read_to_string(state_path).map_err(|e| e.to_string())?;
    let json = JsonValue::parse(&text).map_err(|e| e.to_string())?;
    let disabled = json
        .get("DisabledModules")
        .and_then(JsonValue::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(JsonValue::as_str)
                .map(|s| s.to_ascii_lowercase())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let mut violators = Vec::new();
    for m in disabled {
        let candidate_bin = format!("mpt-{m}");
        if running_canonical.contains(&m) || running_canonical.contains(&candidate_bin) {
            violators.push(m);
        }
    }
    violators.sort();
    violators.dedup();
    Ok(violators)
}
