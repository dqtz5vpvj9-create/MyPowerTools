//! Data models, snapshot parsing, filtering, formatting, and validation for `mpt-activity`.
//!
//! This module contains no rendering code so all parsing and filtering rules stay deterministic
//! and directly unit-testable.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write as _;

use serde_json::Value;

/// Active route requested by the parent workspace via `snapshot["_route"]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Route {
    Notifications,
    Logs,
    Activity,
    Diagnostics,
    Unknown(String),
}

impl Route {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "notifications" | "notification" => Self::Notifications,
            "logs" | "log" => Self::Logs,
            "activity" | "history" => Self::Activity,
            "diagnostics" | "diagnostic" => Self::Diagnostics,
            other => Self::Unknown(other.to_owned()),
        }
    }

    pub fn id(&self) -> &str {
        match self {
            Self::Notifications => "notifications",
            Self::Logs => "logs",
            Self::Activity => "activity",
            Self::Diagnostics => "diagnostics",
            Self::Unknown(value) => value.as_str(),
        }
    }
}

/// Normalized severity level across notifications, logs, and activity history.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Severity {
    Debug,
    Info,
    Warning,
    Error,
    Unknown,
}

impl Severity {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "debug" | "trace" | "verbose" => Self::Debug,
            "info" | "information" | "notice" | "ok" | "success" => Self::Info,
            "warn" | "warning" | "degraded" => Self::Warning,
            "error" | "err" | "critical" | "fatal" | "fault" | "failed" | "fail" => Self::Error,
            _ => Self::Unknown,
        }
    }

    pub fn label_zh(self) -> &'static str {
        match self {
            Self::Debug => "调试",
            Self::Info => "信息",
            Self::Warning => "警告",
            Self::Error => "错误",
            Self::Unknown => "未知",
        }
    }

    pub fn matches_filter(self, filter: LevelFilter) -> bool {
        match filter {
            LevelFilter::All => true,
            LevelFilter::Debug => self == Self::Debug,
            LevelFilter::Info => self == Self::Info,
            LevelFilter::Warning => self == Self::Warning,
            LevelFilter::Error => self == Self::Error,
        }
    }
}

/// Read-state filter for notifications.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReadFilter {
    #[default]
    All,
    Unread,
    Read,
}

/// Severity filter shared by notifications, logs, and activity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LevelFilter {
    #[default]
    All,
    Info,
    Warning,
    Error,
    Debug,
}

/// Health filter for diagnostic modules.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DiagStateFilter {
    #[default]
    All,
    Healthy,
    Abnormal,
    Stopped,
}

/// Active diagnostics sub-tab inside `_route == "diagnostics"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DiagnosticsTab {
    #[default]
    Modules,
    Processes,
    BrokerAudit,
}

/// Filter for broker audit entry outcomes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BrokerAuditResultFilter {
    #[default]
    All,
    Allowed,
    Denied,
    Error,
}

/// High-level classification for broker audit results.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrokerAuditResult {
    Allowed,
    Denied,
    Error,
    Other,
}

/// Read-only sorting mode for the diagnostics process list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ProcessSort {
    #[default]
    Default,
    MemoryDesc,
    CpuDesc,
    PidAsc,
    NameAsc,
}

/// Envelope metadata plus parsed view data from a workspace snapshot.
#[derive(Debug, Clone)]
pub struct SnapshotData {
    pub route: Route,
    pub busy: bool,
    pub error: String,
    pub notifications: Vec<NotificationEntry>,
    pub logs: Vec<LogEntry>,
    pub activity: Vec<ActivityEntry>,
    pub diagnostics: DiagnosticsData,
    pub broker_audit: Vec<BrokerAuditEntry>,
    pub processes: Vec<ProcessEntry>,
    pub logs_dropped: Option<u64>,
    pub notifications_dropped: Option<u64>,
    pub has_broker_audit_field: bool,
    pub has_processes_field: bool,
}

impl SnapshotData {
    pub fn from_value(value: &Value) -> Self {
        let route = Route::parse(str_field(value, "_route"));
        let busy = value
            .get("_busy")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let error = value
            .get("_error")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_owned();

        let notifications = parse_notifications(value.get("notifications"));
        let logs = parse_records(value.get("logs"));
        let activity = parse_records(value.get("activity"));
        let mut diagnostics = parse_diagnostics(value.get("diagnostics"));
        if let Some(root_conn) = value.get("connected").and_then(Value::as_bool) {
            diagnostics.connected = match diagnostics.connected {
                Some(true) if !root_conn => Some(false),
                None => Some(root_conn),
                other => other,
            };
        }
        let has_broker_audit_field = value.get("brokerAudit").is_some_and(Value::is_array);
        let has_processes_field = value.get("processes").is_some_and(Value::is_array);
        let broker_audit = parse_broker_audit(value.get("brokerAudit"));
        let processes = parse_processes(value.get("processes"));
        let logs_dropped = parse_optional_count(value.get("logsDropped"));
        let notifications_dropped = parse_optional_count(value.get("notificationsDropped"));

        Self {
            route,
            busy,
            error,
            notifications,
            logs,
            activity,
            diagnostics,
            broker_audit,
            processes,
            logs_dropped,
            notifications_dropped,
            has_broker_audit_field,
            has_processes_field,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotificationEntry {
    pub id: String,
    /// Disambiguated key safe for `cpui::List::row_key` even when `id` is empty or duplicated.
    pub row_key: String,
    pub module: String,
    pub title: String,
    pub body: String,
    pub level_raw: String,
    pub severity: Severity,
    pub time: String,
    pub read: bool,
}

impl NotificationEntry {
    pub fn display_title(&self) -> &str {
        if !self.title.is_empty() {
            &self.title
        } else if !self.body.is_empty() {
            &self.body
        } else if !self.id.is_empty() {
            &self.id
        } else {
            "未命名通知"
        }
    }
}

/// Shared record layout for both `snapshot.logs` and `snapshot.activity`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordEntry {
    pub id: String,
    /// Disambiguated key safe for `cpui::List::row_key` even when `id` is empty or duplicated.
    pub row_key: String,
    pub module: String,
    pub time: String,
    pub message: String,
    pub level_raw: String,
    pub severity: Severity,
    pub title: String,
    pub state: String,
}

pub type LogEntry = RecordEntry;
pub type ActivityEntry = RecordEntry;

impl RecordEntry {
    pub fn display_title(&self) -> &str {
        if !self.title.is_empty() {
            &self.title
        } else if !self.message.is_empty() {
            &self.message
        } else if !self.id.is_empty() {
            &self.id
        } else {
            "未命名记录"
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiagnosticModule {
    pub id: String,
    /// Disambiguated key safe for `cpui::List::row_key` even when `id` is empty or duplicated.
    pub row_key: String,
    pub title: String,
    pub state: String,
    pub summary: String,
}

impl DiagnosticModule {
    pub fn display_title(&self) -> &str {
        if !self.title.is_empty() {
            &self.title
        } else if !self.id.is_empty() {
            &self.id
        } else {
            "未命名模块"
        }
    }

    pub fn health_bucket(&self) -> ModuleHealth {
        classify_module_state(&self.state)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModuleHealth {
    Healthy,
    Abnormal,
    Stopped,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DiagnosticsData {
    pub version: String,
    pub os: String,
    pub uptime: String,
    pub core_mib: String,
    pub connected: Option<bool>,
    pub modules: Vec<DiagnosticModule>,
}

impl DiagnosticsData {
    pub fn abnormal_count(&self) -> usize {
        self.modules
            .iter()
            .filter(|m| m.health_bucket() == ModuleHealth::Abnormal)
            .count()
    }

    pub fn healthy_count(&self) -> usize {
        self.modules
            .iter()
            .filter(|m| m.health_bucket() == ModuleHealth::Healthy)
            .count()
    }

    pub fn stopped_count(&self) -> usize {
        self.modules
            .iter()
            .filter(|m| m.health_bucket() == ModuleHealth::Stopped)
            .count()
    }
}

/// Optional entry from `snapshot.brokerAudit`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrokerAuditEntry {
    /// Disambiguated key safe for `cpui::List::row_key` even when fields repeat.
    pub row_key: String,
    pub time: String,
    pub module: String,
    pub action: String,
    pub reason: String,
    pub result: String,
    pub result_kind: BrokerAuditResult,
}

impl BrokerAuditEntry {
    pub fn display_title(&self) -> &str {
        if !self.action.is_empty() {
            &self.action
        } else if !self.reason.is_empty() {
            &self.reason
        } else if !self.module.is_empty() {
            &self.module
        } else {
            "未命名审计记录"
        }
    }
}

/// Optional read-only entry from `snapshot.processes`.
#[derive(Debug, Clone, PartialEq)]
pub struct ProcessEntry {
    /// Disambiguated key safe for `cpui::List::row_key` even when PID is missing or duplicated.
    pub row_key: String,
    pub name: String,
    pub pid: Option<u64>,
    pub pid_raw: String,
    pub memory_mib: Option<f64>,
    pub memory_mib_display: String,
    pub cpu: Option<f64>,
    pub cpu_display: String,
}

impl ProcessEntry {
    pub fn display_name(&self) -> &str {
        if !self.name.is_empty() {
            &self.name
        } else if !self.pid_raw.is_empty() {
            &self.pid_raw
        } else {
            "未命名进程"
        }
    }

    pub fn display_pid(&self) -> &str {
        fallback(&self.pid_raw, "—")
    }
}

pub fn parse_optional_count(raw: Option<&Value>) -> Option<u64> {
    let value = raw?;
    match value {
        Value::Number(n) => {
            if let Some(v) = n.as_u64() {
                Some(v)
            } else {
                n.as_f64()
                    .filter(|v| {
                        v.is_finite()
                            && *v >= 0.0
                            && v.fract() == 0.0
                            && *v < 18_446_744_073_709_551_616.0
                    })
                    .map(|v| v as u64)
            }
        }
        Value::String(s) => s.trim().parse::<u64>().ok(),
        _ => None,
    }
}

pub fn parse_broker_audit(raw: Option<&Value>) -> Vec<BrokerAuditEntry> {
    let Some(items) = raw.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut seen: HashMap<String, usize> = HashMap::new();
    items
        .iter()
        .enumerate()
        .map(|(idx, item)| {
            let time = str_field(item, "time").to_owned();
            let module = str_field(item, "module").to_owned();
            let action = str_field(item, "action").to_owned();
            let reason = redact_secrets(str_field(item, "reason"));
            let result = str_field(item, "result").to_owned();
            let result_kind = classify_audit_result(&result);
            let base = if time.is_empty() && module.is_empty() && action.is_empty() {
                String::new()
            } else {
                format!("{time}|{module}|{action}|{result}")
            };
            let row_key = unique_row_key(&base, idx, &mut seen);
            BrokerAuditEntry {
                row_key,
                time,
                module,
                action,
                reason,
                result,
                result_kind,
            }
        })
        .collect()
}

pub fn parse_processes(raw: Option<&Value>) -> Vec<ProcessEntry> {
    let Some(items) = raw.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut seen: HashMap<String, usize> = HashMap::new();
    items
        .iter()
        .enumerate()
        .map(|(idx, item)| {
            let name = str_field(item, "name").to_owned();
            let (pid, pid_raw) = parse_pid_field(item.get("pid"));
            let (memory_mib, memory_mib_display) = parse_memory_field(item.get("memoryMiB"));
            let (cpu, cpu_display) = parse_cpu_field(item.get("cpu"));
            let base = if !pid_raw.is_empty() {
                format!("{pid_raw}|{name}")
            } else {
                name.clone()
            };
            let row_key = unique_row_key(&base, idx, &mut seen);
            ProcessEntry {
                row_key,
                name,
                pid,
                pid_raw,
                memory_mib,
                memory_mib_display,
                cpu,
                cpu_display,
            }
        })
        .collect()
}

pub fn parse_notifications(raw: Option<&Value>) -> Vec<NotificationEntry> {
    let Some(items) = raw.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut seen: HashMap<String, usize> = HashMap::new();
    items
        .iter()
        .enumerate()
        .map(|(idx, item)| {
            let id = value_to_display(item.get("id"));
            let row_key = unique_row_key(&id, idx, &mut seen);
            let module = str_field(item, "module").to_owned();
            let title = redact_secrets(str_field(item, "title"));
            let body = redact_secrets(str_field(item, "body"));
            let level_raw = str_field(item, "level").to_owned();
            let severity = Severity::parse(&level_raw);
            let time = str_field(item, "time").to_owned();
            let read = item.get("read").and_then(Value::as_bool).unwrap_or(false);
            NotificationEntry {
                id,
                row_key,
                module,
                title,
                body,
                level_raw,
                severity,
                time,
                read,
            }
        })
        .collect()
}

pub fn parse_records(raw: Option<&Value>) -> Vec<RecordEntry> {
    let Some(items) = raw.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut seen: HashMap<String, usize> = HashMap::new();
    items
        .iter()
        .enumerate()
        .map(|(idx, item)| {
            let id = value_to_display(item.get("id"));
            let row_key = unique_row_key(&id, idx, &mut seen);
            let module = fallback(str_field(item, "module"), str_field(item, "tool")).to_owned();
            let time = str_field(item, "time").to_owned();
            let message = redact_secrets(str_field(item, "message"));
            let level_raw = str_field(item, "level").to_owned();
            let state = str_field(item, "state").to_owned();
            let severity = if level_raw.is_empty() && !state.is_empty() {
                severity_from_state(&state)
            } else {
                Severity::parse(&level_raw)
            };
            let title = redact_secrets(fallback(str_field(item, "title"), str_field(item, "command")));
            RecordEntry {
                id,
                row_key,
                module,
                time,
                message,
                level_raw,
                severity,
                title,
                state,
            }
        })
        .collect()
}

pub fn parse_diagnostics(raw: Option<&Value>) -> DiagnosticsData {
    let Some(obj) = raw.and_then(Value::as_object) else {
        return DiagnosticsData::default();
    };
    let version = value_to_display(obj.get("version"));
    let os = value_to_display(obj.get("os"));
    let uptime = format_uptime_value(obj.get("uptime"));
    let core_mib = format_core_mib_value(obj.get("coreMiB"));
    let connected = obj.get("connected").and_then(Value::as_bool);

    let mut seen: HashMap<String, usize> = HashMap::new();
    let modules = obj
        .get("modules")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .enumerate()
                .map(|(idx, item)| {
                    let id = str_field(item, "id").to_owned();
                    let row_key = unique_row_key(&id, idx, &mut seen);
                    let title = str_field(item, "title").to_owned();
                    let disabled = item.get("enabled").and_then(Value::as_bool) == Some(false);
                    let state = fallback(str_field(item, "state"), if disabled { "disabled" } else { "" }).to_owned();
                    let summary = redact_secrets(str_field(item, "summary"));
                    DiagnosticModule {
                        id,
                        row_key,
                        title,
                        state,
                        summary,
                    }
                })
                .collect()
        })
        .unwrap_or_default();

    DiagnosticsData {
        version,
        os,
        uptime,
        core_mib,
        connected,
        modules,
    }
}

pub fn filter_notifications(
    items: &[NotificationEntry],
    search: &str,
    read_filter: ReadFilter,
    level_filter: LevelFilter,
    module_filter: &str,
) -> Vec<usize> {
    let query = search.trim().to_lowercase();
    let module_key = module_filter.trim();
    items
        .iter()
        .enumerate()
        .filter(|(_, item)| {
            match read_filter {
                ReadFilter::All => {}
                ReadFilter::Unread if item.read => return false,
                ReadFilter::Read if !item.read => return false,
                _ => {}
            }
            if !item.severity.matches_filter(level_filter) {
                return false;
            }
            if !module_key.is_empty() && !item.module.eq_ignore_ascii_case(module_key) {
                return false;
            }
            if query.is_empty() {
                return true;
            }
            contains_ci(&item.title, &query)
                || contains_ci(&item.body, &query)
                || contains_ci(&item.module, &query)
                || contains_ci(&item.level_raw, &query)
                || contains_ci(item.severity.label_zh(), &query)
                || contains_ci(&item.time, &query)
                || contains_ci(&item.id, &query)
        })
        .map(|(i, _)| i)
        .collect()
}

pub fn filter_records(
    items: &[RecordEntry],
    search: &str,
    level_filter: LevelFilter,
    module_filter: &str,
    state_filter: &str,
) -> Vec<usize> {
    let query = search.trim().to_lowercase();
    let module_key = module_filter.trim();
    let state_key = state_filter.trim();
    items
        .iter()
        .enumerate()
        .filter(|(_, item)| {
            if !item.severity.matches_filter(level_filter) {
                return false;
            }
            if !module_key.is_empty() && !item.module.eq_ignore_ascii_case(module_key) {
                return false;
            }
            if !state_key.is_empty() && !item.state.eq_ignore_ascii_case(state_key) {
                return false;
            }
            if query.is_empty() {
                return true;
            }
            contains_ci(&item.message, &query)
                || contains_ci(&item.title, &query)
                || contains_ci(&item.module, &query)
                || contains_ci(&item.level_raw, &query)
                || contains_ci(item.severity.label_zh(), &query)
                || contains_ci(&item.state, &query)
                || contains_ci(module_state_label(&item.state), &query)
                || contains_ci(&item.time, &query)
                || contains_ci(&item.id, &query)
        })
        .map(|(i, _)| i)
        .collect()
}

pub fn filter_diagnostic_modules(
    items: &[DiagnosticModule],
    search: &str,
    state_filter: DiagStateFilter,
) -> Vec<usize> {
    let query = search.trim().to_lowercase();
    items
        .iter()
        .enumerate()
        .filter(|(_, item)| {
            match state_filter {
                DiagStateFilter::All => {}
                DiagStateFilter::Healthy if item.health_bucket() != ModuleHealth::Healthy => {
                    return false;
                }
                DiagStateFilter::Abnormal if item.health_bucket() != ModuleHealth::Abnormal => {
                    return false;
                }
                DiagStateFilter::Stopped if item.health_bucket() != ModuleHealth::Stopped => {
                    return false;
                }
                _ => {}
            }
            if query.is_empty() {
                return true;
            }
            contains_ci(&item.id, &query)
                || contains_ci(&item.title, &query)
                || contains_ci(&item.state, &query)
                || contains_ci(module_state_label(&item.state), &query)
                || contains_ci(&item.summary, &query)
        })
        .map(|(i, _)| i)
        .collect()
}

pub fn filter_broker_audit(
    items: &[BrokerAuditEntry],
    search: &str,
    result_filter: BrokerAuditResultFilter,
    module_filter: &str,
) -> Vec<usize> {
    let query = search.trim().to_lowercase();
    let module_key = module_filter.trim();
    items
        .iter()
        .enumerate()
        .filter(|(_, item)| {
            match result_filter {
                BrokerAuditResultFilter::All => {}
                BrokerAuditResultFilter::Allowed
                    if item.result_kind != BrokerAuditResult::Allowed =>
                {
                    return false;
                }
                BrokerAuditResultFilter::Denied
                    if item.result_kind != BrokerAuditResult::Denied =>
                {
                    return false;
                }
                BrokerAuditResultFilter::Error if item.result_kind != BrokerAuditResult::Error => {
                    return false;
                }
                _ => {}
            }
            if !module_key.is_empty() && !item.module.eq_ignore_ascii_case(module_key) {
                return false;
            }
            if query.is_empty() {
                return true;
            }
            contains_ci(&item.action, &query)
                || contains_ci(&item.module, &query)
                || contains_ci(&item.reason, &query)
                || contains_ci(&item.result, &query)
                || contains_ci(audit_result_label(&item.result), &query)
                || contains_ci(&item.time, &query)
        })
        .map(|(i, _)| i)
        .collect()
}

pub fn filter_and_sort_processes(
    items: &[ProcessEntry],
    search: &str,
    sort: ProcessSort,
) -> Vec<usize> {
    let query = search.trim().to_lowercase();
    let mut indices: Vec<usize> = items
        .iter()
        .enumerate()
        .filter(|(_, item)| {
            if query.is_empty() {
                return true;
            }
            contains_ci(&item.name, &query) || contains_ci(&item.pid_raw, &query)
        })
        .map(|(i, _)| i)
        .collect();

    match sort {
        ProcessSort::Default => {}
        ProcessSort::MemoryDesc => {
            indices.sort_by(|&a, &b| match (items[a].memory_mib, items[b].memory_mib) {
                (Some(ma), Some(mb)) => mb.total_cmp(&ma).then_with(|| a.cmp(&b)),
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (None, None) => a.cmp(&b),
            });
        }
        ProcessSort::CpuDesc => {
            indices.sort_by(|&a, &b| match (items[a].cpu, items[b].cpu) {
                (Some(ca), Some(cb)) => cb.total_cmp(&ca).then_with(|| a.cmp(&b)),
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (None, None) => a.cmp(&b),
            });
        }
        ProcessSort::PidAsc => {
            indices.sort_by(|&a, &b| match (items[a].pid, items[b].pid) {
                (Some(pa), Some(pb)) => pa.cmp(&pb).then_with(|| a.cmp(&b)),
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (None, None) => a.cmp(&b),
            });
        }
        ProcessSort::NameAsc => {
            indices.sort_by(|&a, &b| {
                items[a]
                    .display_name()
                    .to_lowercase()
                    .cmp(&items[b].display_name().to_lowercase())
                    .then_with(|| a.cmp(&b))
            });
        }
    }

    indices
}

pub fn total_process_memory_mib(items: &[ProcessEntry]) -> Option<f64> {
    let mut found = false;
    let mut sum = 0.0_f64;
    for item in items {
        if let Some(mib) = item.memory_mib {
            found = true;
            sum += mib;
        }
    }
    found.then_some(sum)
}

pub fn total_process_cpu(items: &[ProcessEntry]) -> Option<f64> {
    let mut found = false;
    let mut sum = 0.0_f64;
    for item in items {
        if let Some(cpu) = item.cpu {
            found = true;
            sum += cpu;
        }
    }
    found.then_some(sum)
}

pub fn classify_audit_result(raw: &str) -> BrokerAuditResult {
    match raw.trim().to_ascii_lowercase().as_str() {
        "allowed" | "approved" | "allow" | "approve" | "succeeded" | "success" | "ok"
        | "completed" | "done" | "granted" | "executed" | "passed" => BrokerAuditResult::Allowed,
        "denied" | "deny" | "rejected" | "reject" | "blocked" | "block" | "refused"
        | "cancelled" | "canceled" | "forbidden" | "unauthorized" => BrokerAuditResult::Denied,
        "error" | "err" | "failed" | "fail" | "fault" | "faulted" | "timeout" | "crashed"
        | "crash" | "exception" => BrokerAuditResult::Error,
        _ => BrokerAuditResult::Other,
    }
}

pub fn audit_result_label(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "allowed" | "allow" | "granted" => "已允许",
        "approved" | "approve" => "已批准",
        "succeeded" | "success" | "ok" | "passed" => "成功",
        "completed" | "done" | "executed" => "已完成",
        "denied" | "deny" | "refused" => "已拒绝",
        "rejected" | "reject" => "已驳回",
        "blocked" | "block" => "已拦截",
        "forbidden" | "unauthorized" => "未授权",
        "cancelled" | "canceled" => "已取消",
        "failed" | "fail" => "失败",
        "error" | "err" | "fault" | "faulted" | "exception" => "错误",
        "timeout" => "超时",
        "crashed" | "crash" => "已崩溃",
        "" => "未知",
        _ => "其他",
    }
}

pub fn display_audit_result(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "未知".to_owned();
    }
    let zh = audit_result_label(trimmed);
    if zh == "其他" {
        trimmed.to_owned()
    } else {
        zh.to_owned()
    }
}

pub fn format_dropped_logs_notice(dropped: u64, retained: usize) -> String {
    format!(
        "有界日志历史：已淘汰 {dropped} 条较早日志。当前仅保留最新 {retained} 条记录，已淘汰内容无法在此恢复。"
    )
}

pub fn format_dropped_notifications_notice(dropped: u64, retained: usize) -> String {
    format!(
        "滚动通知历史：已移除 {dropped} 条较早通知（未读通知不会被自动标为已读）。当前仅显示保留中的 {retained} 条记录，已淘汰内容无法在此恢复。"
    )
}

/// Sorted list of distinct non-empty module IDs with item counts.
pub fn collect_module_counts<'a>(modules: impl Iterator<Item = &'a str>) -> Vec<(String, usize)> {
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for module in modules {
        let trimmed = module.trim();
        if !trimmed.is_empty() {
            *counts.entry(trimmed.to_owned()).or_insert(0) += 1;
        }
    }
    counts.into_iter().collect()
}

/// Sorted list of distinct non-empty state labels.
pub fn collect_distinct_states<'a>(states: impl Iterator<Item = &'a str>) -> Vec<String> {
    let mut unique: BTreeSet<String> = BTreeSet::new();
    for state in states {
        let trimmed = state.trim();
        if !trimmed.is_empty() {
            unique.insert(trimmed.to_owned());
        }
    }
    unique.into_iter().collect()
}

pub fn classify_module_state(raw: &str) -> ModuleHealth {
    match raw.trim().to_ascii_lowercase().as_str() {
        "running" | "ready" | "ok" | "healthy" | "active" | "connected" | "registered"
        | "enabled" | "completed" | "succeeded" | "success" | "done" => ModuleHealth::Healthy,
        "stopped" | "disabled" | "idle" | "paused" | "offline" | "inactive" => {
            ModuleHealth::Stopped
        }
        "error" | "err" | "degraded" | "fault" | "faulted" | "failed" | "fail" | "crash"
        | "crashed" | "unhealthy" | "disconnected" | "timeout" | "warning" | "warn" => {
            ModuleHealth::Abnormal
        }
        _ => ModuleHealth::Stopped,
    }
}

pub fn module_state_label(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "running" => "运行中",
        "ready" => "就绪",
        "ok" | "healthy" => "正常",
        "active" => "活跃",
        "connected" => "已连接",
        "disconnected" => "已断开",
        "registered" => "已注册",
        "enabled" => "已启用",
        "disabled" => "已禁用",
        "paused" => "已暂停",
        "stopped" => "已停止",
        "offline" => "离线",
        "idle" => "闲置",
        "inactive" => "未激活",
        "pending" => "等待中",
        "starting" => "启动中",
        "restarting" => "重启中",
        "stopping" => "停止中",
        "degraded" => "降级",
        "warning" | "warn" => "警告",
        "error" | "err" | "fault" | "faulted" => "错误",
        "failed" | "fail" => "失败",
        "crashed" | "crash" => "已崩溃",
        "unhealthy" => "异常",
        "timeout" => "超时",
        "completed" | "succeeded" | "success" | "done" => "已完成",
        "cancelled" | "canceled" => "已取消",
        "" => "未知",
        _ => "其他",
    }
}

pub fn display_state_text(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "未知".to_owned();
    }
    let zh = module_state_label(trimmed);
    if zh == "其他" {
        trimmed.to_owned()
    } else {
        zh.to_owned()
    }
}

pub fn format_notification_copy(entry: &NotificationEntry) -> String {
    let status = if entry.read { "已读" } else { "未读" };
    let mut out = String::new();
    let _ = writeln!(
        out,
        "[{}] [{}] [{}] {}",
        fallback(&entry.time, "-"),
        entry.severity.label_zh(),
        status,
        entry.display_title()
    );
    if !entry.module.is_empty() {
        let _ = writeln!(out, "模块：{}", entry.module);
    }
    if !entry.id.is_empty() {
        let _ = writeln!(out, "ID：{}", entry.id);
    }
    if !entry.body.is_empty() {
        let _ = write!(out, "\n{}", entry.body);
    }
    out
}

pub fn format_log_line(entry: &LogEntry) -> String {
    let level = if entry.level_raw.is_empty() {
        entry.severity.label_zh()
    } else {
        entry.level_raw.as_str()
    };
    if entry.module.is_empty() {
        format!("[{}] [{}] {}", fallback(&entry.time, "-"), level, entry.message)
    } else {
        format!(
            "[{}] [{}] [{}] {}",
            fallback(&entry.time, "-"),
            level,
            entry.module,
            entry.message
        )
    }
}

pub fn format_logs_copy(items: &[LogEntry], indices: &[usize]) -> String {
    let mut out = String::new();
    for (pos, &idx) in indices.iter().enumerate() {
        if pos > 0 {
            out.push('\n');
        }
        if let Some(entry) = items.get(idx) {
            out.push_str(&format_log_line(entry));
        }
    }
    out
}

pub fn format_record_detail_copy(entry: &RecordEntry) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "[{}] [{}] {}",
        fallback(&entry.time, "-"),
        entry.severity.label_zh(),
        entry.display_title()
    );
    if !entry.module.is_empty() {
        let _ = writeln!(out, "模块：{}", entry.module);
    }
    if !entry.state.is_empty() {
        let _ = writeln!(out, "状态：{} ({})", display_state_text(&entry.state), entry.state);
    }
    if !entry.id.is_empty() {
        let _ = writeln!(out, "ID：{}", entry.id);
    }
    if !entry.message.is_empty() && entry.message != entry.display_title() {
        let _ = write!(out, "\n{}", entry.message);
    }
    out
}

pub fn format_module_copy(module: &DiagnosticModule) -> String {
    format!(
        "模块：{}\nID：{}\n状态：{} ({})\n摘要：{}",
        module.display_title(),
        fallback(&module.id, "-"),
        display_state_text(&module.state),
        fallback(&module.state, "-"),
        fallback(&module.summary, "-")
    )
}

pub fn format_broker_audit_copy(entry: &BrokerAuditEntry) -> String {
    let result_text = if entry.result.is_empty() {
        "未知".to_owned()
    } else {
        format!("{} ({})", display_audit_result(&entry.result), entry.result)
    };
    format!(
        "[{}] [{}] {}\n模块：{}\n结果：{}\n原因：{}",
        fallback(&entry.time, "-"),
        display_audit_result(&entry.result),
        entry.display_title(),
        fallback(&entry.module, "-"),
        result_text,
        fallback(&entry.reason, "-")
    )
}

pub fn format_broker_audit_list_copy(items: &[BrokerAuditEntry], indices: &[usize]) -> String {
    let mut out = String::new();
    for (pos, &idx) in indices.iter().enumerate() {
        if pos > 0 {
            out.push_str("\n---\n");
        }
        if let Some(entry) = items.get(idx) {
            out.push_str(&format_broker_audit_copy(entry));
        }
    }
    out
}

pub fn format_process_copy(entry: &ProcessEntry) -> String {
    format!(
        "进程：{}\nPID：{}\n内存：{}\nCPU：{}",
        entry.display_name(),
        entry.display_pid(),
        fallback(&entry.memory_mib_display, "-"),
        fallback(&entry.cpu_display, "-")
    )
}

pub fn format_processes_copy(items: &[ProcessEntry], indices: &[usize]) -> String {
    let mut out = String::new();
    for (pos, &idx) in indices.iter().enumerate() {
        if pos > 0 {
            out.push('\n');
        }
        if let Some(entry) = items.get(idx) {
            let _ = write!(
                out,
                "{}\tPID={}\tMEM={}\tCPU={}",
                entry.display_name(),
                entry.display_pid(),
                fallback(&entry.memory_mib_display, "-"),
                fallback(&entry.cpu_display, "-")
            );
        }
    }
    out
}

pub fn format_uptime_value(raw: Option<&Value>) -> String {
    let Some(val) = raw else {
        return String::new();
    };
    match val {
        Value::String(s) => s.trim().to_owned(),
        Value::Number(n) => {
            if let Some(secs) = n.as_u64() {
                format_duration_secs(secs)
            } else if let Some(secs) = n.as_f64().filter(|v| v.is_finite() && *v >= 0.0) {
                format_duration_secs(secs.floor() as u64)
            } else {
                n.to_string()
            }
        }
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

pub fn format_duration_secs(total_secs: u64) -> String {
    let days = total_secs / 86_400;
    let hours = (total_secs % 86_400) / 3_600;
    let minutes = (total_secs % 3_600) / 60;
    let secs = total_secs % 60;
    if days > 0 {
        format!("{days} 天 {hours} 小时 {minutes} 分")
    } else if hours > 0 {
        format!("{hours} 小时 {minutes} 分 {secs} 秒")
    } else if minutes > 0 {
        format!("{minutes} 分 {secs} 秒")
    } else {
        format!("{secs} 秒")
    }
}

pub fn format_core_mib_value(raw: Option<&Value>) -> String {
    let Some(val) = raw else {
        return String::new();
    };
    match val {
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                String::new()
            } else if trimmed.to_ascii_lowercase().contains("mib")
                || trimmed.to_ascii_lowercase().contains("mb")
                || trimmed.to_ascii_lowercase().contains("gib")
            {
                trimmed.to_owned()
            } else {
                format!("{trimmed} MiB")
            }
        }
        Value::Number(n) => {
            // Round half away from zero before formatting, including carries to whole MiB.
            let value = n.as_f64().unwrap_or_default();
            if n.is_i64() || n.is_u64() || value.abs() > f64::MAX / 10.0 {
                return format!("{n} MiB");
            }
            let rounded = (value * 10.0).round() / 10.0;
            if rounded == 0.0 {
                "0 MiB".to_owned()
            } else if rounded.fract() == 0.0 {
                format!("{rounded:.0} MiB")
            } else {
                format!("{rounded:.1} MiB")
            }
        },
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// Validates a user-provided export destination path before emitting `logs.export`.
pub fn validate_export_path(raw: &str) -> Result<String, &'static str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("请输入导出文件路径。");
    }
    if trimmed.chars().any(char::is_control) {
        return Err("文件路径不能包含控制字符。");
    }
    if trimmed.ends_with('/') || trimmed.ends_with('\\') {
        return Err("请指定具体文件名，而不仅仅是目录路径。");
    }
    Ok(trimmed.to_owned())
}

pub fn fallback<'a>(value: &'a str, empty: &'a str) -> &'a str {
    if value.trim().is_empty() { empty } else { value }
}

/// Resolves a previously selected `row_key` into the filtered index list, falling back to the
/// first visible item when available.
pub fn resolve_selected_index<T>(
    items: &[T],
    filtered: &[usize],
    selected_key: Option<&str>,
    key_of: impl Fn(&T) -> &str,
) -> Option<usize> {
    if filtered.is_empty() {
        return None;
    }
    if let Some(target) = selected_key
        && let Some(pos) = filtered
            .iter()
            .position(|&idx| items.get(idx).is_some_and(|item| key_of(item) == target))
    {
        return Some(pos);
    }
    Some(0)
}

fn str_field<'a>(value: &'a Value, field: &str) -> &'a str {
    value
        .get(field)
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
}

fn value_to_display(raw: Option<&Value>) -> String {
    match raw {
        Some(Value::String(s)) => s.trim().to_owned(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        _ => String::new(),
    }
}

fn parse_pid_field(raw: Option<&Value>) -> (Option<u64>, String) {
    match raw {
        Some(Value::Number(n)) => {
            let pid = n.as_u64().or_else(|| {
                n.as_f64()
                    .filter(|v| {
                        v.is_finite()
                            && *v >= 0.0
                            && v.fract() == 0.0
                            && *v < 18_446_744_073_709_551_616.0
                    })
                    .map(|v| v as u64)
            });
            let text = pid.map_or_else(|| n.to_string(), |v| v.to_string());
            (pid, text)
        }
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                (None, String::new())
            } else {
                (trimmed.parse::<u64>().ok(), trimmed.to_owned())
            }
        }
        _ => (None, String::new()),
    }
}

fn parse_memory_field(raw: Option<&Value>) -> (Option<f64>, String) {
    let display = format_core_mib_value(raw);
    let numeric = match raw {
        Some(Value::Number(n)) => n.as_f64().filter(|v| v.is_finite() && *v >= 0.0),
        Some(Value::String(s)) => {
            let lower = s.trim().to_ascii_lowercase();
            let stripped = lower
                .strip_suffix("mib")
                .or_else(|| lower.strip_suffix("mb"))
                .unwrap_or(&lower)
                .trim();
            stripped
                .parse::<f64>()
                .ok()
                .filter(|v| v.is_finite() && *v >= 0.0)
        }
        _ => None,
    };
    (numeric, display)
}

fn parse_cpu_field(raw: Option<&Value>) -> (Option<f64>, String) {
    match raw {
        Some(Value::Number(n)) => match n.as_f64().filter(|v| v.is_finite() && *v >= 0.0) {
            Some(v) => (Some(v), format!("{v:.1}%")),
            None => (None, String::new()),
        },
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return (None, String::new());
            }
            let stripped = trimmed.strip_suffix('%').unwrap_or(trimmed).trim();
            let parsed = stripped
                .parse::<f64>()
                .ok()
                .filter(|v| v.is_finite() && *v >= 0.0);
            let display = if trimmed.ends_with('%') {
                trimmed.to_owned()
            } else if let Some(v) = parsed {
                format!("{v:.1}%")
            } else {
                trimmed.to_owned()
            };
            (parsed, display)
        }
        _ => (None, String::new()),
    }
}

fn unique_row_key(id: &str, idx: usize, seen: &mut HashMap<String, usize>) -> String {
    let base = if id.is_empty() {
        format!("__idx:{idx}")
    } else {
        id.to_owned()
    };
    let count = seen.entry(base.clone()).or_insert(0);
    let key = if *count == 0 {
        base
    } else {
        format!("{base}#{count}")
    };
    *count += 1;
    key
}

fn severity_from_state(state: &str) -> Severity {
    let low = state.trim().to_ascii_lowercase();
    match low.as_str() {
        "warning" | "warn" | "degraded" => Severity::Warning,
        "stopped" | "disabled" | "idle" | "paused" | "offline" | "inactive" | "cancelled"
        | "canceled" | "pending" | "starting" | "restarting" | "stopping" => Severity::Info,
        _ => match classify_module_state(&low) {
            ModuleHealth::Healthy => Severity::Info,
            ModuleHealth::Abnormal => Severity::Error,
            ModuleHealth::Stopped => Severity::Unknown,
        },
    }
}

fn is_ident(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')
}

fn is_secret_key(key: &[u8]) -> bool {
    const WORDS: &[&[u8]] = &[
        b"token", b"secret", b"password", b"passwd", b"cookie", b"authorization",
        b"api-key", b"api_key", b"apikey", b"access-key", b"access_key", b"accesskey",
        b"secret-key", b"secret_key", b"secretkey",
    ];
    WORDS
        .iter()
        .any(|&w| key.len() >= w.len() && key[key.len() - w.len()..].eq_ignore_ascii_case(w))
}

fn redact_secrets(value: &str) -> String {
    let b = value.as_bytes();
    let (mut i, mut start, mut out) = (0, 0, String::new());
    let ws = |mut p: usize| { while p < b.len() && b[p].is_ascii_whitespace() { p += 1; } p };
    while i < b.len() {
        if let Some(p) = [b"mpt://pair/".as_slice(), b"mpt://cloud/"].into_iter().find(|p| b[i..].starts_with(p)) {
            let mut end = i + p.len();
            while end < b.len() && is_ident(b[end]) { end += 1; }
            if end > i + p.len() { out.push_str(&value[start..i]); out.push_str("mpt://connection/****"); (i, start) = (end, end); continue; }
        }
        if !is_ident(b[i]) { i += 1; continue; }
        let mut key_end = i;
        while key_end < b.len() && is_ident(b[key_end]) { key_end += 1; }
        if is_secret_key(&b[i..key_end]) {
            let quoted = i > 0 && b[i - 1] == b'"' && b.get(key_end) == Some(&b'"');
            let mut p = ws(key_end + usize::from(quoted));
            if let Some(&sep) = b.get(p).filter(|&&c| matches!(c, b'=' | b':')) {
                p = ws(p + 1);
                if (quoted || sep == b'=') && b.get(p) == Some(&b'"') {
                    let mut v = p + 1;
                    while v < b.len() && b[v] != b'"' { v += if b[v] == b'\\' && b.get(v + 1).is_some_and(u8::is_ascii) { 2 } else { 1 }; }
                    if v < b.len() && v > p + 1 { out.push_str(&value[start..=p]); out.push_str("****\""); (i, start) = (v + 1, v + 1); continue; }
                } else {
                    if b.get(p..p + 6).is_some_and(|s| s.eq_ignore_ascii_case(b"bearer")) && b.get(p + 6).is_some_and(u8::is_ascii_whitespace) { p = ws(p + 6); }
                    let mut v = p;
                    while v < b.len() && !b[v].is_ascii_whitespace() && !matches!(b[v], b';' | b',' | b'&' | b'"' | b'\'' | b'}' | b']') { v += 1; }
                    if v > p { out.push_str(&value[start..p]); out.push_str("****"); (i, start) = (v, v); continue; }
                }
            }
        }
        i = key_end;
    }
    if start == 0 { value.to_owned() } else { out + &value[start..] }
}

fn contains_ci(haystack: &str, needle_lower: &str) -> bool {
    if haystack.is_ascii() && needle_lower.is_ascii() {
        let h = haystack.as_bytes();
        let n = needle_lower.as_bytes();
        if n.is_empty() {
            return true;
        }
        return h.len() >= n.len() && h.windows(n.len()).any(|w| w.eq_ignore_ascii_case(n));
    }
    haystack.to_lowercase().contains(needle_lower)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn route_and_severity_parsing_are_case_insensitive() {
        assert_eq!(Route::parse("Notifications"), Route::Notifications);
        assert_eq!(Route::parse(" logs "), Route::Logs);
        assert_eq!(Route::parse("ACTIVITY"), Route::Activity);
        assert_eq!(Route::parse("diagnostics"), Route::Diagnostics);
        assert_eq!(Route::parse("custom"), Route::Unknown("custom".into()));

        assert_eq!(Severity::parse("WARN"), Severity::Warning);
        assert_eq!(Severity::parse("warning"), Severity::Warning);
        assert_eq!(Severity::parse("Critical"), Severity::Error);
        assert_eq!(Severity::parse("fault"), Severity::Error);
        assert_eq!(Severity::parse("Information"), Severity::Info);
        assert_eq!(Severity::parse("trace"), Severity::Debug);
        assert_eq!(Severity::parse("mystery"), Severity::Unknown);
    }

    #[test]
    fn snapshot_parsing_handles_missing_and_duplicate_ids() {
        let value = json!({
            "_route": "notifications",
            "_busy": true,
            "_error": "  IPC timeout  ",
            "notifications": [
                { "id": "dup", "module": "runner", "title": "First", "body": "Body 1", "level": "info", "time": "10:00", "read": false },
                { "id": "dup", "module": "runner", "title": "Second", "body": "Body 2", "level": "error", "time": "10:01", "read": true },
                { "id": "", "module": "shell", "title": "Empty id", "body": "Body 3", "level": "warning", "time": "10:02" }
            ],
            "diagnostics": {
                "version": "1.2.3",
                "os": "Windows 11",
                "uptime": 3665,
                "coreMiB": 42.25,
                "connected": false,
                "modules": [
                    { "id": "m1", "title": "Paste", "state": "running", "summary": "OK" },
                    { "id": "m2", "title": "Relay", "state": "degraded", "summary": "Retrying" },
                    { "id": "m3", "title": "Old", "state": "stopped", "summary": "Disabled" }
                ]
            }
        });

        let data = SnapshotData::from_value(&value);
        assert_eq!(data.route, Route::Notifications);
        assert!(data.busy);
        assert_eq!(data.error, "IPC timeout");
        assert_eq!(data.notifications.len(), 3);
        assert_ne!(data.notifications[0].row_key, data.notifications[1].row_key);
        assert_ne!(data.notifications[1].row_key, data.notifications[2].row_key);
        assert!(!data.notifications[2].read);

        assert_eq!(data.diagnostics.uptime, "1 小时 1 分 5 秒");
        assert_eq!(data.diagnostics.core_mib, "42.3 MiB");
        assert_eq!(data.diagnostics.connected, Some(false));
        assert_eq!(data.diagnostics.healthy_count(), 1);
        assert_eq!(data.diagnostics.abnormal_count(), 1);
        assert_eq!(data.diagnostics.stopped_count(), 1);
    }

    #[test]
    fn notification_and_log_filters_match_level_read_module_and_query() {
        let notifications = parse_notifications(Some(&json!([
            { "id": "1", "module": "sync", "title": "同步完成", "body": "无错误", "level": "info", "time": "09:00", "read": true },
            { "id": "2", "module": "sync", "title": "连接中断", "body": "重试中", "level": "warning", "time": "09:01", "read": false },
            { "id": "3", "module": "ime", "title": "异常退出", "body": "boom detail", "level": "error", "time": "09:02", "read": false }
        ])));

        assert_eq!(
            filter_notifications(&notifications, "", ReadFilter::Unread, LevelFilter::All, ""),
            vec![1, 2]
        );
        assert_eq!(
            filter_notifications(&notifications, "boom", ReadFilter::All, LevelFilter::Error, ""),
            vec![2]
        );
        assert_eq!(
            filter_notifications(&notifications, "警告", ReadFilter::Unread, LevelFilter::All, "sync"),
            vec![1]
        );

        let logs = parse_records(Some(&json!([
            { "id": "l1", "module": "runner", "time": "12:00:00", "level": "info", "message": "hello world", "title": "", "state": "ok" },
            { "id": "l2", "module": "runner", "time": "12:00:01", "level": "error", "message": "boom detail", "title": "", "state": "failed" },
            { "id": "l3", "module": "broker", "time": "12:00:02", "level": "warning", "message": "careful now", "title": "", "state": "degraded" }
        ])));

        assert_eq!(filter_records(&logs, "", LevelFilter::All, "", ""), vec![0, 1, 2]);
        assert_eq!(filter_records(&logs, "", LevelFilter::Error, "", ""), vec![1]);
        assert_eq!(filter_records(&logs, "careful", LevelFilter::All, "", ""), vec![2]);
        assert_eq!(filter_records(&logs, "", LevelFilter::All, "runner", "ok"), vec![0]);

        let exported = format_logs_copy(&logs, &[0, 1]);
        assert!(exported.contains("[12:00:00] [info] [runner] hello world"));
        assert!(exported.contains("[12:00:01] [error] [runner] boom detail"));
    }

    #[test]
    fn diagnostics_filter_and_export_path_validation() {
        let diag = parse_diagnostics(Some(&json!({
            "version": "2.0",
            "modules": [
                { "id": "a", "title": "Alpha", "state": "running", "summary": "healthy" },
                { "id": "b", "title": "Beta", "state": "error", "summary": "socket closed" }
            ]
        })));
        assert_eq!(filter_diagnostic_modules(&diag.modules, "", DiagStateFilter::Abnormal), vec![1]);
        assert_eq!(filter_diagnostic_modules(&diag.modules, "socket", DiagStateFilter::All), vec![1]);
        assert_eq!(filter_diagnostic_modules(&diag.modules, "Alpha", DiagStateFilter::Healthy), vec![0]);

        assert!(validate_export_path("").is_err());
        assert!(validate_export_path("   ").is_err());
        assert!(validate_export_path("bad\npath.txt").is_err());
        assert!(validate_export_path("logs/").is_err());
        assert_eq!(
            validate_export_path("  logs/out.txt  ").unwrap(),
            "logs/out.txt"
        );
    }

    #[test]
    fn duration_and_memory_formatting_edge_cases() {
        assert_eq!(format_duration_secs(45), "45 秒");
        assert_eq!(format_duration_secs(125), "2 分 5 秒");
        assert_eq!(format_duration_secs(90_060), "1 天 1 小时 1 分");
        assert_eq!(format_core_mib_value(Some(&json!(64))), "64 MiB");
        assert_eq!(format_core_mib_value(Some(&json!(12.5))), "12.5 MiB");
        assert_eq!(format_core_mib_value(Some(&json!("88.2 MiB"))), "88.2 MiB");
        assert_eq!(format_core_mib_value(None), "");
    }

    #[test]
    fn format_core_mib_rounds_half_up_consistently_at_boundaries() {
        assert_eq!(format_core_mib_value(Some(&json!(0))), "0 MiB");
        assert_eq!(format_core_mib_value(Some(&json!(-0.0))), "0 MiB");
        assert_eq!(format_core_mib_value(Some(&json!(-0.04))), "0 MiB");
        assert_eq!(format_core_mib_value(Some(&json!(0.04))), "0 MiB");
        assert_eq!(format_core_mib_value(Some(&json!(0.05))), "0.1 MiB");
        assert_eq!(format_core_mib_value(Some(&json!(0.95))), "1 MiB");
        assert_eq!(format_core_mib_value(Some(&json!(1.15))), "1.2 MiB");
        assert_eq!(format_core_mib_value(Some(&json!(1.95))), "2 MiB");
        assert_eq!(format_core_mib_value(Some(&json!(2.55))), "2.6 MiB");
        assert_eq!(format_core_mib_value(Some(&json!(9.95))), "10 MiB");
        assert_eq!(format_core_mib_value(Some(&json!(12.95))), "13 MiB");
        assert_eq!(format_core_mib_value(Some(&json!(42.04))), "42 MiB");
        assert_eq!(format_core_mib_value(Some(&json!(42.05))), "42.1 MiB");
        assert_eq!(format_core_mib_value(Some(&json!(42.15))), "42.2 MiB");
        assert_eq!(format_core_mib_value(Some(&json!(42.24))), "42.2 MiB");
        assert_eq!(format_core_mib_value(Some(&json!(42.25))), "42.3 MiB");
        assert_eq!(format_core_mib_value(Some(&json!(42.55))), "42.6 MiB");
        assert_eq!(format_core_mib_value(Some(&json!(42.94))), "42.9 MiB");
        assert_eq!(format_core_mib_value(Some(&json!(42.95))), "43 MiB");
        assert_eq!(format_core_mib_value(Some(&json!(100.05))), "100.1 MiB");
        assert_eq!(format_core_mib_value(Some(&json!(-0.05))), "-0.1 MiB");
        assert_eq!(format_core_mib_value(Some(&json!(-42.25))), "-42.3 MiB");
        assert_eq!(format_core_mib_value(Some(&json!(1e-5))), "0 MiB");
        assert_eq!(
            format_core_mib_value(Some(&json!(1e20))),
            "100000000000000000000 MiB"
        );
    }

    #[test]
    fn optional_dropped_counts_distinguish_absent_zero_and_positive() {
        assert_eq!(parse_optional_count(None), None);
        assert_eq!(parse_optional_count(Some(&json!(null))), None);
        assert_eq!(parse_optional_count(Some(&json!(-1))), None);
        assert_eq!(parse_optional_count(Some(&json!(1.5))), None);
        assert_eq!(parse_optional_count(Some(&json!(0))), Some(0));
        assert_eq!(parse_optional_count(Some(&json!(42))), Some(42));
        assert_eq!(parse_optional_count(Some(&json!("128"))), Some(128));
        assert_eq!(parse_optional_count(Some(&json!(10.0))), Some(10));

        let notice = format_dropped_notifications_notice(12, 200);
        assert!(notice.contains("12"));
        assert!(notice.contains("200"));
        assert!(notice.contains("未读"));

        let log_notice = format_dropped_logs_notice(30, 500);
        assert!(log_notice.contains("30"));
        assert!(log_notice.contains("500"));
    }

    #[test]
    fn broker_audit_parsing_filtering_and_copy_work() {
        let items = parse_broker_audit(Some(&json!([
            {
                "time": "2026-12-26 12:00:00",
                "module": "nssm-manager",
                "action": "service.start",
                "reason": "用户请求启动服务",
                "result": "allowed"
            },
            {
                "time": "2026-12-26 12:01:00",
                "module": "local-lag-cleaner",
                "action": "handle.close",
                "reason": "目标路径不在白名单内",
                "result": "denied"
            },
            {
                "time": "2026-12-26 12:02:00",
                "module": "nssm-manager",
                "action": "service.stop",
                "reason": "SCM 响应超时",
                "result": "failed"
            }
        ])));

        assert_eq!(items.len(), 3);
        assert_eq!(items[0].result_kind, BrokerAuditResult::Allowed);
        assert_eq!(items[1].result_kind, BrokerAuditResult::Denied);
        assert_eq!(items[2].result_kind, BrokerAuditResult::Error);

        assert_eq!(
            filter_broker_audit(&items, "", BrokerAuditResultFilter::Denied, ""),
            vec![1]
        );
        assert_eq!(
            filter_broker_audit(&items, "超时", BrokerAuditResultFilter::All, "nssm-manager"),
            vec![2]
        );
        assert_eq!(
            filter_broker_audit(&items, "已允许", BrokerAuditResultFilter::All, ""),
            vec![0]
        );

        let copied = format_broker_audit_copy(&items[1]);
        assert!(copied.contains("local-lag-cleaner"));
        assert!(copied.contains("已拒绝"));
        assert!(copied.contains("目标路径不在白名单内"));
    }

    #[test]
    fn process_parsing_sorting_totals_and_copy_work() {
        let items = parse_processes(Some(&json!([
            { "name": "worker-b", "pid": 200, "memoryMiB": 48.5, "cpu": 1.2 },
            { "name": "core", "pid": 100, "memoryMiB": 120.0, "cpu": 6.5 },
            { "name": "helper", "pid": "300", "memoryMiB": "16 MiB", "cpu": "0.5%" },
            { "name": "external", "pid": null, "memoryMiB": null, "cpu": null }
        ])));

        assert_eq!(items.len(), 4);
        assert_eq!(items[2].pid, Some(300));
        assert_eq!(items[2].memory_mib, Some(16.0));
        assert_eq!(items[2].cpu, Some(0.5));
        assert_eq!(items[3].display_pid(), "—");

        assert_eq!(
            filter_and_sort_processes(&items, "", ProcessSort::MemoryDesc),
            vec![1, 0, 2, 3]
        );
        assert_eq!(
            filter_and_sort_processes(&items, "", ProcessSort::CpuDesc),
            vec![1, 0, 2, 3]
        );
        assert_eq!(
            filter_and_sort_processes(&items, "", ProcessSort::PidAsc),
            vec![1, 0, 2, 3]
        );
        assert_eq!(
            filter_and_sort_processes(&items, "", ProcessSort::NameAsc),
            vec![1, 3, 2, 0]
        );
        assert_eq!(
            filter_and_sort_processes(&items, "300", ProcessSort::Default),
            vec![2]
        );

        assert_eq!(total_process_memory_mib(&items), Some(184.5));
        assert_eq!(total_process_cpu(&items), Some(8.2));

        let copied = format_processes_copy(&items, &[1, 0]);
        assert!(copied.contains("core\tPID=100\tMEM=120 MiB\tCPU=6.5%"));
        assert!(copied.contains("worker-b\tPID=200\tMEM=48.5 MiB\tCPU=1.2%"));
    }
}
