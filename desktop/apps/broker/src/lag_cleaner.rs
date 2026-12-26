//! Elevated `local-lag-cleaner` Windows service restart executor and IPC caller.
//!
//! Port of `MyPowerTools.ElevatedBroker/LocalLagCleanerCleanupExecutor.cs`,
//! `LocalLagCleaner.Runtime/ElevatedCleanupClient.cs`, and the service-restart slice
//! of `LocalLagCleaner.Core/CleanupCoordinator.cs`.
//!
//! Only four allowlisted Windows services (`DoSvc`, `NVDisplay.ContainerLocalSystem`,
//! `TermService`, `WSearch`) can ever be restarted, and only against a matching, unexpired,
//! single-use `pending-cleanup.json` plan with explicit confirmation token and consent flags.

use std::fs::{self, OpenOptions};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::audit::{AuditLog, BrokerAuditEntry};
use crate::json_util::{has_exact_keys, parse_strict_object};
use crate::protected::{
    contains_reparse_point, contains_reparse_point_within, ensure_no_reparse_point, fixed_hex_eq,
    is_gui_pe_executable, is_hex, is_reparse_point, is_trusted_broker, local_app_data_dir,
    normalize_lexical, paths_equal, reject_device_or_ads_path, rename_no_replace,
    resolve_broker_executable, sha256_bytes, sha256_file, try_delete_file, write_new_file_synced,
};
use crate::time_util::{Timestamp, random_hex_token, validate_request_lifetime};

const MODULE_ID: &str = "local-lag-cleaner";
const ACTION_ID: &str = "service-restart";
const MAX_REQUEST_BYTES: u64 = 64 * 1024;
const MAX_RESULT_BYTES: u64 = 256 * 1024;
const MAX_CLEANUP_TARGETS: usize = 256;
const STATE_LOCK_TIMEOUT: Duration = Duration::from_secs(15);
const GLOBAL_SEMAPHORE_NAME: &str = r"Global\MyPowerTools.LocalLagCleanerCleanup.v1";

/// Cleanup action enum serialized as `kebab-case` strings in plans/results (integer values rejected).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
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
    /// Parses the exact PascalCase string used inside elevated broker request JSON.
    pub fn parse_pascal_case(value: &str) -> Option<Self> {
        match value {
            "DeliveryOptimization" => Some(Self::DeliveryOptimization),
            "NvidiaContainer" => Some(Self::NvidiaContainer),
            "RemoteDesktop" => Some(Self::RemoteDesktop),
            "WindowsSearch" => Some(Self::WindowsSearch),
            "McpResidue" => Some(Self::McpResidue),
            "WeFlow" => Some(Self::WeFlow),
            _ => None,
        }
    }

    pub const fn to_pascal_case(self) -> &'static str {
        match self {
            Self::McpResidue => "McpResidue",
            Self::WeFlow => "WeFlow",
            Self::DeliveryOptimization => "DeliveryOptimization",
            Self::NvidiaContainer => "NvidiaContainer",
            Self::RemoteDesktop => "RemoteDesktop",
            Self::WindowsSearch => "WindowsSearch",
        }
    }

    /// Only the four allowlisted Windows service actions are permitted through the elevated broker.
    pub const fn is_service_action(self) -> bool {
        matches!(
            self,
            Self::DeliveryOptimization
                | Self::NvidiaContainer
                | Self::RemoteDesktop
                | Self::WindowsSearch
        )
    }

    pub const fn service_definition(self) -> Option<ServiceCleanupDefinition> {
        match self {
            Self::DeliveryOptimization => Some(ServiceCleanupDefinition {
                service_name: "DoSvc",
                display_name: "Delivery Optimization",
                impact: "Windows updates and app delivery pause briefly, then resume.",
                may_disconnect: false,
            }),
            Self::NvidiaContainer => Some(ServiceCleanupDefinition {
                service_name: "NVDisplay.ContainerLocalSystem",
                display_name: "NVIDIA Display Container",
                impact: "NVIDIA Control Panel and display helpers pause briefly.",
                may_disconnect: false,
            }),
            Self::RemoteDesktop => Some(ServiceCleanupDefinition {
                service_name: "TermService",
                display_name: "Remote Desktop Services",
                impact: "Active Remote Desktop sessions will disconnect immediately.",
                may_disconnect: true,
            }),
            Self::WindowsSearch => Some(ServiceCleanupDefinition {
                service_name: "WSearch",
                display_name: "Windows Search",
                impact: "Indexing and Start menu search pause briefly until restarted.",
                may_disconnect: false,
            }),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServiceCleanupDefinition {
    pub service_name: &'static str,
    pub display_name: &'static str,
    pub impact: &'static str,
    pub may_disconnect: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum RemediationRisk {
    ReadOnly,
    Low,
    Moderate,
    #[default]
    High,
    RestartRequired,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum McpCleanupEvidenceKind {
    #[default]
    None,
    OrphanedParent,
    SupersededByNewerSameParent,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpSessionIdentity {
    pub root_process_id: i32,
    pub parent_process_id: i32,
    pub root_process_name: String,
    #[serde(default)]
    pub root_start_time_utc: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpCleanupGroupEvidence {
    pub root_process_id: i32,
    pub parent_process_id: i32,
    pub kind: McpCleanupEvidenceKind,
    #[serde(default)]
    pub confidence: String,
    #[serde(default)]
    pub superseding_sessions: Vec<McpSessionIdentity>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CleanupTarget {
    pub process_id: i32,
    pub start_time_utc_ticks: i64,
    pub process_name: String,
    pub kill_process_tree: bool,
    #[serde(default)]
    pub parent_process_id: i32,
    #[serde(default)]
    pub mcp_group_root_process_id: i32,
    #[serde(default)]
    pub is_mcp_direct_match: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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
    #[serde(default)]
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CleanupItemResult {
    pub target: String,
    pub succeeded: bool,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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

/// Injectable SCM service restarter so tests never touch real Windows services.
pub trait ServiceRestarter: Send + Sync {
    fn restart(&self, definition: ServiceCleanupDefinition) -> Vec<CleanupItemResult>;
}

pub struct WindowsScmServiceRestarter;

impl ServiceRestarter for WindowsScmServiceRestarter {
    fn restart(&self, definition: ServiceCleanupDefinition) -> Vec<CleanupItemResult> {
        #[cfg(windows)]
        {
            crate::win_native::restart_windows_service(definition)
        }
        #[cfg(not(windows))]
        {
            vec![CleanupItemResult {
                target: definition.display_name.to_owned(),
                succeeded: false,
                message: "Windows service restart requires Windows.".to_owned(),
            }]
        }
    }
}

pub struct LocalLagCleanerExecutionContext {
    pub restarter: Arc<dyn ServiceRestarter>,
    pub broker_executable_path: PathBuf,
    pub request_directory: PathBuf,
    pub expected_state_directory: PathBuf,
    pub is_elevated: bool,
    pub now: Timestamp,
    pub require_windows: bool,
    pub use_named_semaphore: bool,
    pub reparse_stop_root: Option<PathBuf>,
}

impl LocalLagCleanerExecutionContext {
    pub fn create_default() -> Result<Self, String> {
        let executable = crate::protected::current_executable_path()?;
        let local = local_app_data_dir()
            .ok_or_else(|| "Windows LocalAppData directory is unavailable.".to_owned())?;
        let mpt_root = local.join("MyPowerTools");
        #[cfg(windows)]
        let elevated = crate::win_native::is_current_process_elevated();
        #[cfg(not(windows))]
        let elevated = false;
        Ok(Self {
            restarter: Arc::new(WindowsScmServiceRestarter),
            broker_executable_path: executable,
            request_directory: mpt_root.join("broker-requests").join(MODULE_ID),
            expected_state_directory: mpt_root.join("state").join("tools").join(MODULE_ID),
            is_elevated: elevated,
            now: Timestamp::now_utc(),
            require_windows: true,
            use_named_semaphore: true,
            reparse_stop_root: None,
        })
    }
}

struct CleanupRequest {
    result_path: PathBuf,
    state_directory: PathBuf,
    plan_id: String,
    expected_action: CleanupAction,
    confirmation_token: String,
    allow_disconnect: bool,
    allow_service_restart: bool,
}

struct StateLockGuard {
    _file: fs::File,
}

fn acquire_state_lock(state_dir: &Path) -> Result<StateLockGuard, String> {
    fs::create_dir_all(state_dir).map_err(|_| "IOException".to_owned())?;
    let lock_path = state_dir.join("cleanup-state.lock");
    if is_reparse_point(&lock_path) {
        return Err("InvalidData".to_owned());
    }
    let deadline = Instant::now() + STATE_LOCK_TIMEOUT;
    loop {
        let mut opts = OpenOptions::new();
        opts.read(true).write(true).create(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            opts.share_mode(0);
        }
        match opts.open(&lock_path) {
            Ok(file) => return Ok(StateLockGuard { _file: file }),
            Err(_) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(_) => return Err("IOException".to_owned()),
        }
    }
}

pub struct LocalLagCleanerCleanupExecutor;

impl LocalLagCleanerCleanupExecutor {
    /// Executes an approved `local-lag-cleaner` Windows service restart request.
    ///
    /// Exit codes: `0` result written (inspect `result.succeeded`), `3` rejected,
    /// `4` busy, `5` cancelled.
    pub fn execute(
        arguments: &[String],
        audit: &AuditLog,
        context: &LocalLagCleanerExecutionContext,
    ) -> i32 {
        let request_token = get_option_exact(arguments, "--token").unwrap_or("");
        let request_path = get_option_exact(arguments, "--request-file").unwrap_or("");
        let request_digest = get_option_exact(arguments, "--digest").unwrap_or("");
        let expected_broker_hash = get_option_exact(arguments, "--broker-sha256").unwrap_or("");
        let audit_id = random_hex_token(16).unwrap_or_else(|_| "0000000000000000".to_owned());

        let request = match read_and_validate_request(
            request_path,
            request_token,
            request_digest,
            expected_broker_hash,
            context,
        ) {
            Ok(req) => req,
            Err(_) => return 3,
        };

        #[cfg(windows)]
        let _sem_guard = if context.use_named_semaphore {
            match crate::win_native::NamedSemaphoreGuard::acquire(
                GLOBAL_SEMAPHORE_NAME,
                Duration::from_secs(10),
            ) {
                Ok(guard) => Some(guard),
                Err(_) => {
                    append_audit(
                        audit,
                        &audit_id,
                        &request,
                        "busy",
                        "another service restart is active",
                    );
                    return 4;
                }
            }
        } else {
            None
        };
        #[cfg(not(windows))]
        let _ = GLOBAL_SEMAPHORE_NAME;

        let result = match apply_pending_service_plan(&request, context) {
            Ok(res) => res,
            Err(err_name) => {
                append_audit(audit, &audit_id, &request, "rejected", &err_name);
                return 3;
            }
        };

        if let Err(err_name) =
            write_result(&request.result_path, request_token, request_digest, &result)
        {
            append_audit(audit, &audit_id, &request, "rejected", &err_name);
            return 3;
        }

        let detail = result
            .items
            .first()
            .map(|i| i.message.as_str())
            .unwrap_or("service restart completed");
        append_audit(
            audit,
            &audit_id,
            &request,
            if result.succeeded {
                "succeeded"
            } else {
                "failed"
            },
            detail,
        );
        0
    }
}

fn read_and_validate_request(
    request_path: &str,
    request_token: &str,
    request_digest: &str,
    expected_broker_hash: &str,
    context: &LocalLagCleanerExecutionContext,
) -> Result<CleanupRequest, String> {
    if context.require_windows && !cfg!(windows) {
        return Err("PlatformNotSupported".to_owned());
    }
    if !is_hex(request_token, 32)
        || !is_hex(request_digest, 64)
        || !is_hex(expected_broker_hash, 64)
    {
        return Err("InvalidData".to_owned());
    }
    let req_path = Path::new(request_path);
    if !req_path.is_absolute() || reject_device_or_ads_path(req_path).is_err() {
        return Err("InvalidData".to_owned());
    }
    let expected_dir = normalize_lexical(&context.request_directory);
    let full_req_path = normalize_lexical(req_path);
    let has_reparse = match &context.reparse_stop_root {
        Some(stop) => contains_reparse_point_within(stop, &full_req_path),
        None => contains_reparse_point(&full_req_path),
    };
    if !full_req_path
        .parent()
        .is_some_and(|p| paths_equal(p, &expected_dir))
        || !full_req_path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case(&format!("{request_token}.json")))
        || has_reparse
    {
        return Err("InvalidData".to_owned());
    }

    let bytes = read_bounded(&full_req_path, MAX_REQUEST_BYTES)?;
    if !fixed_hex_eq(&sha256_bytes(&bytes), request_digest) {
        return Err("InvalidData".to_owned());
    }
    let text = std::str::from_utf8(&bytes).map_err(|_| "InvalidData".to_owned())?;
    let root = parse_strict_object(text, 8).map_err(|_| "JsonException".to_owned())?;

    const ALLOWED: &[&str] = &[
        "schemaVersion",
        "token",
        "moduleId",
        "action",
        "createdAt",
        "expiresAt",
        "stateDirectory",
        "planId",
        "expectedAction",
        "confirmationToken",
        "allowDisconnect",
        "allowServiceRestart",
        "broker",
    ];
    if !has_exact_keys(&root, ALLOWED)
        || root.get("schemaVersion").and_then(Value::as_i64) != Some(1)
        || root.get("token").and_then(Value::as_str) != Some(request_token)
        || root.get("moduleId").and_then(Value::as_str) != Some(MODULE_ID)
        || root.get("action").and_then(Value::as_str) != Some(ACTION_ID)
    {
        return Err("InvalidData".to_owned());
    }

    let created = root
        .get("createdAt")
        .and_then(Value::as_str)
        .and_then(Timestamp::parse_rfc3339)
        .ok_or_else(|| "InvalidData".to_owned())?;
    let expires = root
        .get("expiresAt")
        .and_then(Value::as_str)
        .and_then(Timestamp::parse_rfc3339)
        .ok_or_else(|| "InvalidData".to_owned())?;
    if !validate_request_lifetime(created, expires, context.now, 30, Some(360), 300) {
        return Err("InvalidData".to_owned());
    }

    let state_dir_str = root
        .get("stateDirectory")
        .and_then(Value::as_str)
        .ok_or_else(|| "InvalidData".to_owned())?;
    let state_dir = Path::new(state_dir_str);
    let expected_state_dir = normalize_lexical(&context.expected_state_directory);
    let state_reparse = match &context.reparse_stop_root {
        Some(stop) => contains_reparse_point_within(stop, state_dir),
        None => contains_reparse_point(state_dir),
    };
    if !state_dir.is_absolute() || !paths_equal(state_dir, &expected_state_dir) || state_reparse {
        return Err("InvalidData".to_owned());
    }

    let plan_id = root
        .get("planId")
        .and_then(Value::as_str)
        .ok_or_else(|| "InvalidData".to_owned())?;
    let confirmation_token = root
        .get("confirmationToken")
        .and_then(Value::as_str)
        .ok_or_else(|| "InvalidData".to_owned())?;
    if !is_hex(plan_id, 32) || !is_hex(confirmation_token, 8) {
        return Err("InvalidData".to_owned());
    }

    let expected_action = root
        .get("expectedAction")
        .and_then(Value::as_str)
        .and_then(CleanupAction::parse_pascal_case)
        .filter(|a| a.is_service_action())
        .ok_or_else(|| "InvalidData".to_owned())?;

    let broker = root
        .get("broker")
        .and_then(Value::as_object)
        .filter(|obj| has_exact_keys(obj, &["path", "sha256"]))
        .ok_or_else(|| "InvalidData".to_owned())?;
    let approved_path = Path::new(
        broker
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| "InvalidData".to_owned())?,
    );
    let approved_hash = broker
        .get("sha256")
        .and_then(Value::as_str)
        .ok_or_else(|| "InvalidData".to_owned())?;
    if !approved_path.is_absolute()
        || !paths_equal(approved_path, &context.broker_executable_path)
        || !fixed_hex_eq(approved_hash, expected_broker_hash)
    {
        return Err("InvalidData".to_owned());
    }
    let disk_hash =
        sha256_file(&context.broker_executable_path).map_err(|_| "IOException".to_owned())?;
    if !fixed_hex_eq(&disk_hash, expected_broker_hash) {
        return Err("InvalidData".to_owned());
    }

    let allow_disconnect = match root.get("allowDisconnect") {
        Some(Value::Bool(b)) => *b,
        _ => return Err("InvalidData".to_owned()),
    };
    let allow_service_restart = match root.get("allowServiceRestart") {
        Some(Value::Bool(b)) => *b,
        _ => return Err("InvalidData".to_owned()),
    };

    Ok(CleanupRequest {
        result_path: expected_dir.join(format!("{request_token}.result.json")),
        state_directory: expected_state_dir,
        plan_id: plan_id.to_owned(),
        expected_action,
        confirmation_token: confirmation_token.to_ascii_uppercase(),
        allow_disconnect,
        allow_service_restart,
    })
}

fn apply_pending_service_plan(
    request: &CleanupRequest,
    context: &LocalLagCleanerExecutionContext,
) -> Result<CleanupExecutionResult, String> {
    let _lock = acquire_state_lock(&request.state_directory)?;
    let pending_path = request.state_directory.join("pending-cleanup.json");
    if !pending_path.is_file() || is_reparse_point(&pending_path) {
        return Err("InvalidOperation".to_owned());
    }

    let raw = read_bounded(&pending_path, MAX_REQUEST_BYTES)?;
    let plan: CleanupPlan = serde_json::from_slice(&raw).map_err(|_| "JsonException".to_owned())?;

    if plan.plan_id != request.plan_id || plan.action != request.expected_action {
        return Err("InvalidOperation".to_owned());
    }
    validate_plan_shape(&plan)?;

    let definition = plan
        .action
        .service_definition()
        .ok_or_else(|| "InvalidOperation".to_owned())?;

    let expires = Timestamp::parse_rfc3339(&plan.expires_at_utc)
        .ok_or_else(|| "InvalidOperation".to_owned())?;
    if context.now > expires {
        return Err("InvalidOperation".to_owned());
    }
    if !fixed_hex_eq(
        &plan.confirmation_token.trim().to_ascii_uppercase(),
        &request.confirmation_token,
    ) {
        return Err("UnauthorizedAccess".to_owned());
    }
    if !request.allow_service_restart {
        return Err("InvalidOperation".to_owned());
    }
    if definition.may_disconnect && !request.allow_disconnect {
        return Err("InvalidOperation".to_owned());
    }
    if !context.is_elevated {
        return Err("UnauthorizedAccess".to_owned());
    }
    if !plan.targets.is_empty() {
        return Err("InvalidOperation".to_owned());
    }

    let claimed_path = request
        .state_directory
        .join(format!("claimed-cleanup-{}.json", plan.plan_id));
    if claimed_path.exists() {
        return Err("InvalidOperation".to_owned());
    }
    rename_no_replace(&pending_path, &claimed_path).map_err(|_| "IOException".to_owned())?;

    let items = context.restarter.restart(definition);
    try_delete_file(&claimed_path);

    let succeeded = !items.is_empty() && items.iter().all(|item| item.succeeded);
    Ok(CleanupExecutionResult {
        plan_id: plan.plan_id,
        action: plan.action,
        succeeded,
        completed_at_utc: context.now.to_rfc3339(),
        items,
        verification_passed: succeeded,
        verification_summary: if succeeded {
            "SCM confirmed the service returned to Running.".to_owned()
        } else {
            "At least one target failed post-execution verification.".to_owned()
        },
        recovery_summary: if succeeded {
            plan.recovery_plan
        } else {
            "The plan was consumed and best-effort recovery was attempted.".to_owned()
        },
    })
}

fn validate_plan_shape(plan: &CleanupPlan) -> Result<(), String> {
    if !is_hex(&plan.plan_id, 32) || !is_hex(&plan.confirmation_token, 8) {
        return Err("InvalidOperation".to_owned());
    }
    if plan.targets.len() > MAX_CLEANUP_TARGETS {
        return Err("InvalidOperation".to_owned());
    }
    let created = Timestamp::parse_rfc3339(&plan.created_at_utc)
        .ok_or_else(|| "InvalidOperation".to_owned())?;
    let expires = Timestamp::parse_rfc3339(&plan.expires_at_utc)
        .ok_or_else(|| "InvalidOperation".to_owned())?;
    if expires <= created
        || expires.signed_diff_nanos(created) > 30i128 * 60 * 1_000_000_000
    {
        return Err("InvalidOperation".to_owned());
    }
    for target in &plan.targets {
        if target.process_id <= 0
            || target.start_time_utc_ticks <= 0
            || target.process_name.trim().is_empty()
            || target.process_name.len() > 260
        {
            return Err("InvalidOperation".to_owned());
        }
    }
    if plan.action == CleanupAction::McpResidue && plan.mcp_evidence.is_empty() {
        return Err("InvalidOperation".to_owned());
    }
    Ok(())
}

fn write_result(
    path: &Path,
    request_token: &str,
    request_digest: &str,
    result: &CleanupExecutionResult,
) -> Result<(), String> {
    let root = json!({
        "schemaVersion": 1,
        "token": request_token,
        "requestDigest": request_digest,
        "result": result,
    });
    let bytes = serde_json::to_vec(&root).map_err(|_| "JsonException".to_owned())?;
    if bytes.len() as u64 > MAX_RESULT_BYTES {
        return Err("InvalidData".to_owned());
    }
    write_new_file_synced(path, &bytes).map_err(|_| "IOException".to_owned())
}

fn append_audit(
    audit: &AuditLog,
    audit_id: &str,
    request: &CleanupRequest,
    result: &str,
    detail: &str,
) {
    audit.append(&BrokerAuditEntry::with_id(
        audit_id,
        MODULE_ID,
        ACTION_ID,
        "elevated",
        format!("plan={}", request.plan_id),
        "one-time approved Windows service restart",
        true,
        result,
        detail,
    ));
}

/// IPC caller for `cleanup local-lag-cleaner`.
pub struct ElevatedCleanupClient;

impl ElevatedCleanupClient {
    /// Reads and validates a cleanup result envelope against its request token and digest.
    pub fn validate_and_read_result(
        result_path: &Path,
        request_token: &str,
        request_digest: &str,
    ) -> Result<CleanupExecutionResult, String> {
        if !result_path.is_file() || is_reparse_point(result_path) {
            return Err("Elevated broker produced no trusted service restart result.".to_owned());
        }
        let bytes = read_bounded(result_path, MAX_RESULT_BYTES)?;
        let text = std::str::from_utf8(&bytes)
            .map_err(|_| "Service restart result is not valid UTF-8.".to_owned())?;
        let root = parse_strict_object(text, 12)
            .map_err(|_| "Service restart result format is invalid.".to_owned())?;
        if !has_exact_keys(
            &root,
            &["schemaVersion", "token", "requestDigest", "result"],
        ) || root.get("schemaVersion").and_then(Value::as_i64) != Some(1)
            || root.get("token").and_then(Value::as_str) != Some(request_token)
            || !fixed_hex_eq(
                root.get("requestDigest")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
                request_digest,
            )
        {
            return Err("Service restart result does not match the current request.".to_owned());
        }
        let result_value = root
            .get("result")
            .ok_or_else(|| "Service restart result payload is missing.".to_owned())?;
        serde_json::from_value(result_value.clone())
            .map_err(|e| format!("Invalid service restart result payload: {e}"))
    }

    /// Reads, validates, and verifies that the cleanup result belongs to the exact
    /// requested `plan_id` and allowlisted `expected_action`.
    pub fn validate_and_read_result_for(
        result_path: &Path,
        request_token: &str,
        request_digest: &str,
        expected_plan_id: &str,
        expected_action: CleanupAction,
    ) -> Result<CleanupExecutionResult, String> {
        let result = Self::validate_and_read_result(result_path, request_token, request_digest)?;
        if !result.plan_id.eq_ignore_ascii_case(expected_plan_id) || result.action != expected_action
        {
            return Err("Service restart result does not match the requested plan.".to_owned());
        }
        Ok(result)
    }

    #[cfg(windows)]
    pub fn run_elevated(
        state_directory: &Path,
        plan_id: &str,
        expected_action: CleanupAction,
        confirmation_token: &str,
        allow_disconnect: bool,
        allow_service_restart: bool,
    ) -> Result<CleanupExecutionResult, String> {
        if !expected_action.is_service_action() {
            return Err("Elevated broker accepts only Windows service restart plans.".to_owned());
        }
        if !is_hex(plan_id, 32) || !is_hex(confirmation_token, 8) {
            return Err("Invalid planId or confirmationToken format.".to_owned());
        }
        reject_device_or_ads_path(state_directory)?;
        ensure_no_reparse_point(state_directory)?;
        let broker_path = resolve_broker_executable()?;
        is_trusted_broker(&broker_path)?;
        if !is_gui_pe_executable(&broker_path)? {
            return Err("Elevated broker binary is not a Windows GUI executable.".to_owned());
        }
        let broker_hash = sha256_file(&broker_path).map_err(|e| e.to_string())?;
        let req_dir = local_app_data_dir()
            .ok_or_else(|| "Windows LocalAppData directory is unavailable.".to_owned())?
            .join("MyPowerTools")
            .join("broker-requests")
            .join(MODULE_ID);
        fs::create_dir_all(&req_dir).map_err(|e| e.to_string())?;
        ensure_no_reparse_point(&req_dir)?;

        let token = random_hex_token(16).map_err(|e| e.to_string())?;
        let req_path = req_dir.join(format!("{token}.json"));
        let res_path = req_dir.join(format!("{token}.result.json"));
        let now = Timestamp::now_utc();
        let expires = now
            .checked_add_seconds(300)
            .ok_or_else(|| "timestamp overflow".to_owned())?;
        let payload = json!({
            "schemaVersion": 1,
            "token": token,
            "moduleId": MODULE_ID,
            "action": ACTION_ID,
            "createdAt": now.to_rfc3339(),
            "expiresAt": expires.to_rfc3339(),
            "stateDirectory": normalize_lexical(state_directory).to_string_lossy(),
            "planId": plan_id,
            "expectedAction": expected_action.to_pascal_case(),
            "confirmationToken": confirmation_token.trim().to_ascii_uppercase(),
            "allowDisconnect": allow_disconnect,
            "allowServiceRestart": allow_service_restart,
            "broker": {
                "path": broker_path.to_string_lossy(),
                "sha256": broker_hash,
            }
        });
        let bytes = serde_json::to_vec_pretty(&payload).map_err(|e| e.to_string())?;
        if bytes.len() as u64 > MAX_REQUEST_BYTES {
            return Err("Service restart request exceeded size limit.".to_owned());
        }
        let digest = sha256_bytes(&bytes);
        write_new_file_synced(&req_path, &bytes).map_err(|e| e.to_string())?;

        let args = vec![
            "cleanup".to_owned(),
            "local-lag-cleaner".to_owned(),
            "--request-file".to_owned(),
            req_path.to_string_lossy().into_owned(),
            "--token".to_owned(),
            token.clone(),
            "--digest".to_owned(),
            digest.clone(),
            "--broker-sha256".to_owned(),
            broker_hash,
        ];
        let exit_res = crate::win_native::shell_execute_runas_wait(
            &broker_path,
            &args,
            broker_path.parent(),
            Duration::from_secs(180),
        );
        let outcome = match exit_res {
            Ok(0) => Self::validate_and_read_result_for(
                &res_path,
                &token,
                &digest,
                plan_id,
                expected_action,
            ),
            Ok(code) => Err(format!(
                "Elevated broker rejected service restart (exit code {code})."
            )),
            Err(err) => Err(err),
        };
        try_delete_file(&req_path);
        try_delete_file(&res_path);
        outcome
    }

    #[cfg(not(windows))]
    pub fn run_elevated(
        _state_directory: &Path,
        _plan_id: &str,
        _expected_action: CleanupAction,
        _confirmation_token: &str,
        _allow_disconnect: bool,
        _allow_service_restart: bool,
    ) -> Result<CleanupExecutionResult, String> {
        let _ = (
            ensure_no_reparse_point,
            is_gui_pe_executable,
            is_trusted_broker,
            resolve_broker_executable,
        );
        Err("Elevated service restart requires Windows.".to_owned())
    }
}

fn read_bounded(path: &Path, max_bytes: u64) -> Result<Vec<u8>, String> {
    let mut file = OpenOptions::new()
        .read(true)
        .open(path)
        .map_err(|_| "IOException".to_owned())?;
    let len = file.metadata().map_err(|_| "IOException".to_owned())?.len();
    if len == 0 || len > max_bytes {
        return Err("InvalidData".to_owned());
    }
    let mut buf = Vec::with_capacity(len as usize);
    (&mut file)
        .take(max_bytes + 1)
        .read_to_end(&mut buf)
        .map_err(|_| "IOException".to_owned())?;
    if buf.is_empty() || buf.len() as u64 > max_bytes {
        return Err("InvalidData".to_owned());
    }
    Ok(buf)
}

/// Note: legacy `LocalLagCleanerCleanupExecutor.GetOption` uses ordinal case-sensitive matching.
fn get_option_exact<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    let idx = args.iter().position(|a| a == name)?;
    args.get(idx + 1).map(String::as_str)
}
