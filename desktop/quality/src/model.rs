//! Core domain types for MyPowerTools desktop quality gates and performance measurements.

use crate::json::{JsonObj, JsonValue};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

/// Byte count in one mebibyte (MiB = 1,048,576 bytes).
pub const MIB: u64 = 1024 * 1024;

/// Official Rust desktop binaries tracked by the quality gate (including `mpt-capture` and `mpt-maintenance`).
pub const OFFICIAL_BINARIES: &[&str] = &[
    "MyPowerTools",
    "mpt-core",
    "mpt",
    "mpt-transfer-mcp",
    "mpt-web",
    "mpt-broker",
    "mpt-remap",
    "mpt-capture",
    "mpt-maintenance",
    "mpt-updater",
];

/// Required flat-root executables for Windows releases (matches `desktop/packaging/windows/layout-spec.json`).
pub const WINDOWS_REQUIRED_BINARIES: &[&str] = &[
    "MyPowerTools",
    "mpt-core",
    "mpt",
    "mpt-broker",
    "mpt-remap",
    "mpt-transfer-mcp",
    "mpt-web",
    "mpt-capture",
    "mpt-maintenance",
    "mpt-updater",
];

/// Required binaries for macOS `MyPowerTools.app` bundles (matches `desktop/packaging/macos/build-bundle.sh`).
pub const MACOS_REQUIRED_BINARIES: &[&str] = &[
    "MyPowerTools",
    "mpt-core",
    "mpt",
    "mpt-transfer-mcp",
    "mpt-web",
    "mpt-updater",
];

/// Required binaries for macOS `MyPowerTools Installer.app` bundles (matches `desktop/packaging/macos/build-installer-bundle.sh`).
pub const MACOS_INSTALLER_REQUIRED_BINARIES: &[&str] = &["mpt-installer-mac", "mpt-updater"];

/// Optional Rust sidecar binaries allowed in non-Windows desktop release packages (required on Windows) and still strictly audited as non-.NET native executables.
pub const ALLOWLISTED_RUST_SIDECARS: &[&str] = &["mpt-capture"];

/// Required core binaries for the standard desktop scenario.
pub const REQUIRED_DESKTOP_BINARIES: &[&str] = &["MyPowerTools", "mpt-core"];

/// Required background binary when the UI shell is explicitly closed.
pub const REQUIRED_SHELL_CLOSED_BINARIES: &[&str] = &["mpt-core"];

/// Normalized target operating system.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Platform {
    Windows,
    MacOs,
    Linux,
    Other,
}

impl Platform {
    pub fn current() -> Self {
        if cfg!(windows) {
            Self::Windows
        } else if cfg!(target_os = "macos") {
            Self::MacOs
        } else if cfg!(target_os = "linux") {
            Self::Linux
        } else {
            Self::Other
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "windows" | "win" | "win32" => Some(Self::Windows),
            "macos" | "mac" | "darwin" | "osx" => Some(Self::MacOs),
            "linux" => Some(Self::Linux),
            "auto" => Some(Self::current()),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Windows => "windows",
            Self::MacOs => "macos",
            Self::Linux => "linux",
            Self::Other => "other",
        }
    }

    pub fn private_metric_name(self) -> &'static str {
        match self {
            Self::Windows => "private_commit_bytes",
            Self::MacOs => "physical_footprint_bytes",
            Self::Linux | Self::Other => "private_bytes",
        }
    }

    pub fn resident_metric_name(self) -> &'static str {
        match self {
            Self::Windows => "working_set_bytes",
            Self::MacOs => "resident_size_bytes",
            Self::Linux | Self::Other => "rss_bytes",
        }
    }
}

impl fmt::Display for Platform {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Measurement scenario classification.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Scenario {
    IdleBaseline,
    ShellVisible,
    ShellHidden,
    ShellClosed,
    WebViewActive,
    Custom,
}

impl Scenario {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "idle-baseline" | "idle_baseline" | "idle" => Some(Self::IdleBaseline),
            "shell-visible" | "shell_visible" | "visible" => Some(Self::ShellVisible),
            "shell-hidden" | "shell_hidden" | "hidden" => Some(Self::ShellHidden),
            "shell-closed" | "shell_closed" | "closed" => Some(Self::ShellClosed),
            "webview-active" | "webview_active" | "webview" => Some(Self::WebViewActive),
            "custom" => Some(Self::Custom),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::IdleBaseline => "idle-baseline",
            Self::ShellVisible => "shell-visible",
            Self::ShellHidden => "shell-hidden",
            Self::ShellClosed => "shell-closed",
            Self::WebViewActive => "webview-active",
            Self::Custom => "custom",
        }
    }

    pub fn requires_shell_absent(self) -> bool {
        matches!(self, Self::ShellClosed)
    }

    pub fn requires_shell_present(self) -> bool {
        matches!(self, Self::ShellVisible | Self::ShellHidden | Self::WebViewActive)
    }
}

impl fmt::Display for Scenario {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Process ownership bucket for budget enforcement and breakdown reporting.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ProcessCategory {
    /// `MyPowerTools` UI shell process (60 MiB / 0.1% single-core CPU budget).
    Shell,
    /// `mpt-core`, `mpt`, `mpt-transfer-mcp`, `mpt-broker`, `mpt-remap`, `mpt-capture`, `mpt-maintenance`, `mpt-updater` (100 MiB budget).
    Background,
    /// `mpt-web` and OS WebView child processes (WebView2, WebKit, etc.).
    WebView,
    /// Non-MPT descendant processes (tool runtimes, helper executables, third-party sidecars).
    ThirdParty,
}

impl ProcessCategory {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Shell => "shell",
            Self::Background => "background",
            Self::WebView => "webview",
            Self::ThirdParty => "third_party",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "shell" => Some(Self::Shell),
            "background" => Some(Self::Background),
            "webview" => Some(Self::WebView),
            "third_party" | "third-party" => Some(Self::ThirdParty),
            _ => None,
        }
    }
}

/// Provenance of measurement evidence. Only `LiveOs` qualifies for release acceptance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EvidenceSource {
    LiveOs,
    Fixture,
}

impl EvidenceSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LiveOs => "live_os",
            Self::Fixture => "fixture",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "live_os" | "live-os" => Some(Self::LiveOs),
            "fixture" => Some(Self::Fixture),
            _ => None,
        }
    }
}

/// Typed snapshot error codes enabling explicit, auditable acceptance rules.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum SnapshotErrorKind {
    AccessDenied,
    PermissionRestricted,
    ProcessExited,
    ProcessStarting,
    PidReused,
    MemoryUnavailable,
    CpuUnavailable,
    ReapedChildUnavailable,
    ReapedChildCounterDecreased,
    CommandFailed,
    ParseFailed,
    PlatformUnsupported,
}

impl SnapshotErrorKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AccessDenied => "access_denied",
            Self::PermissionRestricted => "permission_restricted",
            Self::ProcessExited => "process_exited",
            Self::ProcessStarting => "process_starting",
            Self::PidReused => "pid_reused",
            Self::MemoryUnavailable => "memory_unavailable",
            Self::CpuUnavailable => "cpu_unavailable",
            Self::ReapedChildUnavailable => "reaped_child_unavailable",
            Self::ReapedChildCounterDecreased => "reaped_child_counter_decreased",
            Self::CommandFailed => "command_failed",
            Self::ParseFailed => "parse_failed",
            Self::PlatformUnsupported => "platform_unsupported",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "access_denied" | "access-denied" => Some(Self::AccessDenied),
            "permission_restricted" | "permission-restricted" => Some(Self::PermissionRestricted),
            "process_exited" | "process-exited" => Some(Self::ProcessExited),
            "process_starting" | "process-starting" => Some(Self::ProcessStarting),
            "pid_reused" | "pid-reused" => Some(Self::PidReused),
            "memory_unavailable" | "memory-unavailable" => Some(Self::MemoryUnavailable),
            "cpu_unavailable" | "cpu-unavailable" => Some(Self::CpuUnavailable),
            "reaped_child_unavailable" | "reaped-child-unavailable" => {
                Some(Self::ReapedChildUnavailable)
            }
            "reaped_child_counter_decreased" | "reaped-child-counter-decreased" => {
                Some(Self::ReapedChildCounterDecreased)
            }
            "command_failed" | "command-failed" => Some(Self::CommandFailed),
            "parse_failed" | "parse-failed" => Some(Self::ParseFailed),
            "platform_unsupported" | "platform-unsupported" => Some(Self::PlatformUnsupported),
            _ => None,
        }
    }

    /// Indicates whether a snapshot error can ever be waived in release acceptance mode.
    pub fn waivable_in_release(self) -> bool {
        matches!(
            self,
            Self::AccessDenied | Self::PermissionRestricted | Self::ReapedChildUnavailable
        )
    }

    pub fn all_names() -> &'static [&'static str] {
        &[
            "access_denied",
            "permission_restricted",
            "process_exited",
            "process_starting",
            "pid_reused",
            "memory_unavailable",
            "cpu_unavailable",
            "reaped_child_unavailable",
            "reaped_child_counter_decreased",
            "command_failed",
            "parse_failed",
            "platform_unsupported",
        ]
    }
}

/// Structured snapshot error recorded during process inspection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotError {
    pub kind: SnapshotErrorKind,
    pub pid: Option<u32>,
    pub process_name: Option<String>,
    pub message: String,
    pub os_code: Option<i64>,
}

impl SnapshotError {
    pub fn to_json(&self) -> JsonValue {
        JsonObj::new()
            .insert("kind", JsonValue::String(self.kind.as_str().to_owned()))
            .insert("pid", JsonValue::from_opt_u64(self.pid.map(u64::from)))
            .insert(
                "process_name",
                JsonValue::from_opt_str(self.process_name.as_deref()),
            )
            .insert("message", JsonValue::String(self.message.clone()))
            .insert("os_code", JsonValue::from_opt_i64(self.os_code))
            .build()
    }

    pub fn from_json(v: &JsonValue) -> Result<Self, String> {
        let kind_str = v
            .get("kind")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| "snapshot_error.kind missing".to_owned())?;
        let kind = SnapshotErrorKind::parse(kind_str)
            .ok_or_else(|| format!("unknown snapshot_error.kind '{kind_str}'"))?;
        let message = v
            .get("message")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| "snapshot_error.message missing".to_owned())?
            .to_owned();
        let pid = v.get("pid").and_then(JsonValue::as_u32);
        let process_name = v
            .get("process_name")
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned);
        let os_code = v
            .get("os_code")
            .and_then(JsonValue::as_f64)
            .map(|n| n as i64);
        Ok(Self {
            kind,
            pid,
            process_name,
            message,
            os_code,
        })
    }
}

/// Explicit snapshot error waiver policy supplied on the typed CLI.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SnapshotErrorAcceptance {
    pub accepted_kinds: BTreeSet<SnapshotErrorKind>,
    pub reason: Option<String>,
}

impl SnapshotErrorAcceptance {
    pub fn validate(&self) -> Result<(), String> {
        if !self.accepted_kinds.is_empty() {
            match self.reason.as_deref().map(str::trim) {
                Some(r) if !r.is_empty() => Ok(()),
                _ => Err(
                    "--accept-snapshot-error-reason is required when accepting snapshot errors"
                        .to_owned(),
                ),
            }
        } else {
            Ok(())
        }
    }

    pub fn accepts(&self, err: &SnapshotError, release_mode: bool) -> bool {
        if !self.accepted_kinds.contains(&err.kind) {
            return false;
        }
        if release_mode && !err.kind.waivable_in_release() {
            return false;
        }
        // Missing readings for required core binaries cannot be waived in release mode.
        if release_mode {
            let Some(name) = err.process_name.as_deref() else {
                return true;
            };
            let canonical = canonical_binary_name(name);
            if REQUIRED_DESKTOP_BINARIES
                .iter()
                .any(|req| req.eq_ignore_ascii_case(&canonical))
                && err.kind != SnapshotErrorKind::ReapedChildUnavailable
            {
                return false;
            }
        }
        true
    }

    pub fn to_json(&self) -> JsonValue {
        let kinds = self
            .accepted_kinds
            .iter()
            .map(|k| JsonValue::String(k.as_str().to_owned()))
            .collect();
        JsonObj::new()
            .insert("accepted_kinds", JsonValue::Array(kinds))
            .insert("reason", JsonValue::from_opt_str(self.reason.as_deref()))
            .build()
    }
}

/// Cumulative resource counters for a single process at one point in time.
#[derive(Clone, Debug, PartialEq)]
pub struct ProcessSample {
    pub pid: u32,
    pub parent_pid: u32,
    pub name: String,
    pub exe_path: String,
    /// Opaque start token (Windows FILETIME 100ns or macOS Mach start_abstime) for PID-reuse checks.
    pub start_token: Option<u64>,
    pub exiting: bool,
    /// Windows `PrivateUsage` (private commit) or macOS `physical_footprint`.
    pub private_commit_bytes: Option<u64>,
    /// Windows `WorkingSetSize` or macOS `resident_size`.
    pub resident_bytes: Option<u64>,
    pub user_cpu_seconds: Option<f64>,
    pub kernel_cpu_seconds: Option<f64>,
    /// Cumulative reaped-child CPU seconds when supported by the OS (macOS `RUSAGE_INFO_V1`).
    pub child_user_cpu_seconds: Option<f64>,
    pub child_kernel_cpu_seconds: Option<f64>,
    pub child_elapsed_tokens: Option<u64>,
    pub interrupt_wakeups: Option<u64>,
    pub package_idle_wakeups: Option<u64>,
    pub child_interrupt_wakeups: Option<u64>,
    pub child_package_idle_wakeups: Option<u64>,
    pub handle_count: Option<u64>,
}

impl ProcessSample {
    pub fn total_cpu_seconds(&self) -> Option<f64> {
        Some(self.user_cpu_seconds? + self.kernel_cpu_seconds?)
    }

    pub fn canonical_name(&self) -> String {
        canonical_binary_name(&self.name)
    }

    pub fn to_json(&self) -> JsonValue {
        JsonObj::new()
            .insert("pid", JsonValue::from_u64(u64::from(self.pid)))
            .insert("parent_pid", JsonValue::from_u64(u64::from(self.parent_pid)))
            .insert("name", JsonValue::String(self.name.clone()))
            .insert("exe_path", JsonValue::String(self.exe_path.clone()))
            .insert("start_token", JsonValue::from_opt_u64(self.start_token))
            .insert("exiting", JsonValue::Bool(self.exiting))
            .insert(
                "private_commit_bytes",
                JsonValue::from_opt_u64(self.private_commit_bytes),
            )
            .insert("resident_bytes", JsonValue::from_opt_u64(self.resident_bytes))
            .insert(
                "user_cpu_seconds",
                JsonValue::from_opt_f64(self.user_cpu_seconds),
            )
            .insert(
                "kernel_cpu_seconds",
                JsonValue::from_opt_f64(self.kernel_cpu_seconds),
            )
            .insert(
                "child_user_cpu_seconds",
                JsonValue::from_opt_f64(self.child_user_cpu_seconds),
            )
            .insert(
                "child_kernel_cpu_seconds",
                JsonValue::from_opt_f64(self.child_kernel_cpu_seconds),
            )
            .insert(
                "child_elapsed_tokens",
                JsonValue::from_opt_u64(self.child_elapsed_tokens),
            )
            .insert(
                "interrupt_wakeups",
                JsonValue::from_opt_u64(self.interrupt_wakeups),
            )
            .insert(
                "package_idle_wakeups",
                JsonValue::from_opt_u64(self.package_idle_wakeups),
            )
            .insert(
                "child_interrupt_wakeups",
                JsonValue::from_opt_u64(self.child_interrupt_wakeups),
            )
            .insert(
                "child_package_idle_wakeups",
                JsonValue::from_opt_u64(self.child_package_idle_wakeups),
            )
            .insert("handle_count", JsonValue::from_opt_u64(self.handle_count))
            .build()
    }

    pub fn from_json(v: &JsonValue) -> Result<Self, String> {
        let pid = v
            .get("pid")
            .and_then(JsonValue::as_u32)
            .ok_or_else(|| "process.pid missing".to_owned())?;
        let parent_pid = v
            .get("parent_pid")
            .and_then(JsonValue::as_u32)
            .unwrap_or(0);
        let name = v
            .get("name")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| format!("process {pid}: name missing"))?
            .to_owned();
        let exe_path = v
            .get("exe_path")
            .and_then(JsonValue::as_str)
            .unwrap_or(&name)
            .to_owned();
        Ok(Self {
            pid,
            parent_pid,
            name,
            exe_path,
            start_token: v.get("start_token").and_then(JsonValue::as_u64),
            exiting: v.get("exiting").and_then(JsonValue::as_bool).unwrap_or(false),
            private_commit_bytes: v.get("private_commit_bytes").and_then(JsonValue::as_u64),
            resident_bytes: v.get("resident_bytes").and_then(JsonValue::as_u64),
            user_cpu_seconds: v.get("user_cpu_seconds").and_then(JsonValue::as_f64),
            kernel_cpu_seconds: v.get("kernel_cpu_seconds").and_then(JsonValue::as_f64),
            child_user_cpu_seconds: v.get("child_user_cpu_seconds").and_then(JsonValue::as_f64),
            child_kernel_cpu_seconds: v
                .get("child_kernel_cpu_seconds")
                .and_then(JsonValue::as_f64),
            child_elapsed_tokens: v.get("child_elapsed_tokens").and_then(JsonValue::as_u64),
            interrupt_wakeups: v.get("interrupt_wakeups").and_then(JsonValue::as_u64),
            package_idle_wakeups: v.get("package_idle_wakeups").and_then(JsonValue::as_u64),
            child_interrupt_wakeups: v
                .get("child_interrupt_wakeups")
                .and_then(JsonValue::as_u64),
            child_package_idle_wakeups: v
                .get("child_package_idle_wakeups")
                .and_then(JsonValue::as_u64),
            handle_count: v.get("handle_count").and_then(JsonValue::as_u64),
        })
    }
}

/// Complete system/filtered process snapshot at one monotonic timestamp.
#[derive(Clone, Debug, PartialEq)]
pub struct TreeSnapshot {
    pub timestamp_secs: f64,
    pub captured_at: String,
    pub platform: Platform,
    pub architecture: String,
    pub os_version: String,
    pub source: EvidenceSource,
    pub processes: BTreeMap<u32, ProcessSample>,
    pub errors: Vec<SnapshotError>,
}

impl TreeSnapshot {
    pub fn from_json(v: &JsonValue, default_platform: Platform) -> Result<Self, String> {
        let timestamp_secs = v
            .get("timestamp_secs")
            .and_then(JsonValue::as_f64)
            .ok_or_else(|| "snapshot.timestamp_secs missing".to_owned())?;
        let captured_at = v
            .get("captured_at")
            .and_then(JsonValue::as_str)
            .unwrap_or("1970-01-01T00:00:00Z")
            .to_owned();
        let platform = v
            .get("platform")
            .and_then(JsonValue::as_str)
            .and_then(Platform::parse)
            .unwrap_or(default_platform);
        let architecture = v
            .get("architecture")
            .and_then(JsonValue::as_str)
            .unwrap_or(std::env::consts::ARCH)
            .to_owned();
        let os_version = v
            .get("os_version")
            .and_then(JsonValue::as_str)
            .unwrap_or("unknown")
            .to_owned();
        let source = v
            .get("source")
            .and_then(JsonValue::as_str)
            .and_then(EvidenceSource::parse)
            .unwrap_or(EvidenceSource::Fixture);
        let mut processes = BTreeMap::new();
        if let Some(arr) = v.get("processes").and_then(JsonValue::as_array) {
            for item in arr {
                let sample = ProcessSample::from_json(item)?;
                processes.insert(sample.pid, sample);
            }
        } else {
            return Err("snapshot.processes array missing".to_owned());
        }
        let mut errors = Vec::new();
        if let Some(arr) = v.get("errors").and_then(JsonValue::as_array) {
            for item in arr {
                errors.push(SnapshotError::from_json(item)?);
            }
        }
        Ok(Self {
            timestamp_secs,
            captured_at,
            platform,
            architecture,
            os_version,
            source,
            processes,
            errors,
        })
    }
}

/// Memory & CPU budget breakdown for a single process category.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BucketMetrics {
    pub process_count: usize,
    pub private_commit_bytes: Option<u64>,
    pub resident_bytes: Option<u64>,
    pub user_cpu_percent: Option<f64>,
    pub kernel_cpu_percent: Option<f64>,
    pub total_cpu_percent: Option<f64>,
}

impl BucketMetrics {
    pub fn to_json(&self) -> JsonValue {
        JsonObj::new()
            .insert("process_count", JsonValue::from_usize(self.process_count))
            .insert(
                "private_commit_bytes",
                JsonValue::from_opt_u64(self.private_commit_bytes),
            )
            .insert(
                "private_commit_mib",
                JsonValue::from_opt_f64(
                    self.private_commit_bytes.map(|b| b as f64 / MIB as f64),
                ),
            )
            .insert("resident_bytes", JsonValue::from_opt_u64(self.resident_bytes))
            .insert(
                "resident_mib",
                JsonValue::from_opt_f64(self.resident_bytes.map(|b| b as f64 / MIB as f64)),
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
            .build()
    }
}

/// Canonical process binary name without directory prefix or Windows `.exe` extension.
pub fn canonical_binary_name(name: &str) -> String {
    let base = name
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(name)
        .trim();
    if base.len() > 4 && base[base.len() - 4..].eq_ignore_ascii_case(".exe") {
        base[..base.len() - 4].to_owned()
    } else {
        base.to_owned()
    }
}

/// Formats bytes as MiB with 2 decimal places.
pub fn format_mib(bytes: u64) -> String {
    format!("{:.2} MiB", bytes as f64 / MIB as f64)
}

/// Returns `true` if `a <= b` within a tiny IEEE-754 rounding tolerance (`rel_tol = 1e-12`).
pub fn within_budget_f64(value: f64, limit: f64) -> bool {
    if !value.is_finite() || !limit.is_finite() {
        return false;
    }
    if value <= limit {
        return true;
    }
    let scale = limit.abs().max(1.0);
    (value - limit) <= scale * 1e-12
}
