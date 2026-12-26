//! Narrowly scoped non-privileged host client library for launching the protected sibling
//! `mpt-broker.exe` binary per request with the current process token
//! (`std::process::Command`, verb-free, GUI subsystem only, `CREATE_NO_WINDOW`,
//! verified parent `current_dir`).
//!
//! Security properties:
//! - NO arbitrary command execution: only strongly typed request enums are accepted.
//! - Protected location validation (reparse-free chain, ACL-protected Program Files root or
//!   canonical user-install Broker layout, no device/ADS paths, GUI PE subsystem check).
//! - User identity validation (caller SID scoping, request/result owner SID verification).
//! - Safe bounded polling of authenticated result envelopes (`schemaVersion`, exact `token`,
//!   constant-time `requestDigest`, strict JSON, reparse-free, size-bounded).
//! - Redacted audit logging of every lifecycle transition (`staged`, `launched`,
//!   `uac-cancelled`, `succeeded`, `noop`, `rejected`, `failed`, `timed-out`, `cancelled`).
//! - Fail closed on every error path.

use std::collections::HashSet;
use std::fmt;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};

use crate::audit::{AuditLog, BrokerAuditEntry};
use crate::brokers::PortProxyRule;
use crate::file_handles::{
    ElevatedFileHandleDiagnosticClient, ElevatedFileHandleDiagnosticResult,
};
use crate::json_util::parse_strict_object;
use crate::lag_cleaner::{
    CleanupAction, CleanupExecutionResult, ElevatedCleanupClient,
};
use crate::nssm::{
    NssmElevatedClient, NssmElevatedOperationException, NssmReadResultError,
    NssmServiceConfiguration, find_nssm_setting, validate_secret_pipe_name, validate_service_name,
};
use crate::nssm_settings::account_requires_password;
use crate::portproxy::{
    AdbPortProxyApprovalClient, AdbPortProxyPreState, AdbPortProxyPrecondition,
    StagedPortProxyApproval,
};
use crate::protected::{
    contains_reparse_point, contains_reparse_point_within, fixed_hex_eq,
    is_gui_pe_executable, is_hex, is_reparse_point, is_trusted_broker, normalize_lexical,
    paths_equal, reject_device_or_ads_path, resolve_sibling_broker_executable, sha256_bytes,
    sha256_file, try_delete_file, write_new_file_synced,
};
use crate::task_installer::HOST_FILE_NAME;
use crate::time_util::{Timestamp, random_hex_token};

const MAX_PORTPROXY_REQUEST_BYTES: u64 = 64 * 1024;
const MAX_NSSM_REQUEST_BYTES: u64 = 1024 * 1024;
const MAX_NSSM_RESULT_BYTES: u64 = 1024 * 1024;
const MAX_CLEANER_REQUEST_BYTES: u64 = 64 * 1024;
const MAX_CLEANER_RESULT_BYTES: u64 = 256 * 1024;
const MAX_HANDLE_DIAG_REQUEST_BYTES: u64 = 64 * 1024;
const MAX_HANDLE_DIAG_RESULT_BYTES: u64 = 4 * 1024 * 1024;
const MAX_PENDING_ADB_BYTES: u64 = 64 * 1024;

/// Fail-closed error type returned by [`BrokerClient`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrokerClientError {
    UnsupportedPlatform(String),
    UntrustedBroker(String),
    NotGuiExecutable(String),
    IdentityMismatch(String),
    InvalidRequest(String),
    ReparsePoint(String),
    Expired(String),
    Tampered(String),
    UacCancelled,
    LaunchFailed(String),
    TimedOut,
    Cancelled,
    BrokerRejected { exit_code: i32, message: String },
    RemoteNssm(NssmElevatedOperationException),
    InvalidResult(String),
    Io(String),
}

impl fmt::Display for BrokerClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedPlatform(msg) => write!(f, "unsupported platform: {msg}"),
            Self::UntrustedBroker(msg) => write!(f, "untrusted broker: {msg}"),
            Self::NotGuiExecutable(msg) => write!(f, "broker is not a GUI executable: {msg}"),
            Self::IdentityMismatch(msg) => write!(f, "user identity mismatch: {msg}"),
            Self::InvalidRequest(msg) => write!(f, "invalid broker request: {msg}"),
            Self::ReparsePoint(msg) => write!(f, "reparse point detected: {msg}"),
            Self::Expired(msg) => write!(f, "request expired: {msg}"),
            Self::Tampered(msg) => write!(f, "request integrity check failed: {msg}"),
            Self::UacCancelled => f.write_str("Windows UAC confirmation was cancelled."),
            Self::LaunchFailed(msg) => write!(f, "broker launch failed: {msg}"),
            Self::TimedOut => f.write_str("broker operation timed out."),
            Self::Cancelled => f.write_str("broker operation was cancelled."),
            Self::BrokerRejected { exit_code, message } => {
                write!(f, "broker rejected request (exit {exit_code}): {message}")
            }
            Self::RemoteNssm(exc) => write!(f, "{exc}"),
            Self::InvalidResult(msg) => write!(f, "invalid broker result: {msg}"),
            Self::Io(msg) => write!(f, "broker client I/O error: {msg}"),
        }
    }
}

impl std::error::Error for BrokerClientError {}

/// Fully validated, non-arbitrary launch specification passed to a [`BrokerLauncher`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrokerLaunchSpec {
    pub executable: PathBuf,
    pub args: Vec<String>,
    pub working_dir: PathBuf,
    pub timeout: Duration,
}

/// Errors emitted by a [`BrokerLauncher`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrokerLaunchError {
    UacCancelled,
    Cancelled,
    TimedOut,
    Failed(String),
}

impl From<BrokerLaunchError> for BrokerClientError {
    fn from(value: BrokerLaunchError) -> Self {
        match value {
            BrokerLaunchError::UacCancelled => Self::UacCancelled,
            BrokerLaunchError::Cancelled => Self::Cancelled,
            BrokerLaunchError::TimedOut => Self::TimedOut,
            BrokerLaunchError::Failed(msg) => Self::LaunchFailed(msg),
        }
    }
}

/// Injectable broker launch backend (uses same-token `std::process::Command` in production).
pub trait BrokerLauncher: Send + Sync {
    fn launch_elevated_gui(
        &self,
        spec: &BrokerLaunchSpec,
        cancel: Option<&AtomicBool>,
    ) -> Result<i32, BrokerLaunchError>;
}

/// Production Windows launcher: spawns only the prevalidated fixed Rust `mpt-broker.exe`
/// GUI PE binary with the current process token via verb-free `std::process::Command`,
/// `CREATE_NO_WINDOW`, and `current_dir` verified to equal its exact parent directory.
/// Never invokes elevated shell verbs or requests Windows elevation.
#[derive(Debug, Default)]
pub struct WindowsShellExecuteLauncher;

impl BrokerLauncher for WindowsShellExecuteLauncher {
    fn launch_elevated_gui(
        &self,
        spec: &BrokerLaunchSpec,
        cancel: Option<&AtomicBool>,
    ) -> Result<i32, BrokerLaunchError> {
        #[cfg(windows)]
        {
            match crate::win_native::shell_execute_runas_wait_typed(
                &spec.executable,
                &spec.args,
                Some(&spec.working_dir),
                spec.timeout,
                cancel,
            ) {
                Ok(code) => Ok(code),
                Err(crate::win_native::RunasError::UacCancelled) => {
                    Err(BrokerLaunchError::UacCancelled)
                }
                Err(crate::win_native::RunasError::Cancelled) => Err(BrokerLaunchError::Cancelled),
                Err(crate::win_native::RunasError::TimedOut) => Err(BrokerLaunchError::TimedOut),
                Err(crate::win_native::RunasError::Failed(msg)) => {
                    Err(BrokerLaunchError::Failed(msg))
                }
            }
        }
        #[cfg(not(windows))]
        {
            let _ = (spec, cancel);
            Err(BrokerLaunchError::Failed(
                "Windows broker launch requires Windows.".to_owned(),
            ))
        }
    }
}

/// Injectable user-identity & file-ownership provider.
pub trait BrokerIdentityProvider: Send + Sync {
    fn current_user_sid(&self) -> Result<String, String>;
    fn protect_request_dir(&self, dir: &Path, caller_sid: &str) -> Result<(), String>;
    fn set_file_owner_sid(&self, path: &Path, caller_sid: &str) -> Result<(), String>;
    fn verify_file_owner(&self, path: &Path, expected_sid: &str) -> Result<(), String>;
}

/// Production Windows identity provider backed by token SID and SDDL DACLs.
#[derive(Debug, Default)]
pub struct WindowsIdentityProvider;

impl BrokerIdentityProvider for WindowsIdentityProvider {
    fn current_user_sid(&self) -> Result<String, String> {
        #[cfg(windows)]
        {
            crate::win_native::current_process_user_sid()
        }
        #[cfg(not(windows))]
        {
            Err("Windows user SID is unavailable on this platform.".to_owned())
        }
    }

    fn protect_request_dir(&self, dir: &Path, caller_sid: &str) -> Result<(), String> {
        #[cfg(windows)]
        {
            crate::win_native::protect_directory_caller_only(dir, caller_sid)
        }
        #[cfg(not(windows))]
        {
            let _ = (dir, caller_sid);
            Err("Windows DACL protection is unavailable on this platform.".to_owned())
        }
    }

    fn set_file_owner_sid(&self, path: &Path, caller_sid: &str) -> Result<(), String> {
        #[cfg(windows)]
        {
            crate::win_native::set_file_owner_sid(path, caller_sid)
        }
        #[cfg(not(windows))]
        {
            let _ = (path, caller_sid);
            Err("Windows file ownership assignment is unavailable on this platform.".to_owned())
        }
    }

    fn verify_file_owner(&self, path: &Path, expected_sid: &str) -> Result<(), String> {
        #[cfg(windows)]
        {
            let actual = self.current_user_sid()?;
            if !actual.eq_ignore_ascii_case(expected_sid) {
                return Err("Current Windows user SID does not match expected SID.".to_owned());
            }
            crate::win_native::verify_file_owner_matches_current_user(path)
                .map_err(|e| e.message)
        }
        #[cfg(not(windows))]
        {
            let _ = (path, expected_sid);
            Err("Windows file owner verification is unavailable on this platform.".to_owned())
        }
    }
}

/// Injectable UTC clock for deterministic tests.
pub trait BrokerClock: Send + Sync {
    fn now_utc(&self) -> Timestamp;
}

#[derive(Debug, Default)]
pub struct SystemBrokerClock;

impl BrokerClock for SystemBrokerClock {
    fn now_utc(&self) -> Timestamp {
        Timestamp::now_utc()
    }
}

/// Security and timing policy enforced by [`BrokerClient`].
#[derive(Debug, Clone)]
pub struct BrokerPolicy {
    pub require_windows: bool,
    pub require_gui_pe: bool,
    pub require_trusted_location: bool,
    pub require_user_identity: bool,
    pub reparse_stop_root: Option<PathBuf>,
    pub request_timeout: Duration,
    pub poll_interval: Duration,
    pub max_poll_duration: Duration,
    pub request_ttl_secs: i64,
}

impl Default for BrokerPolicy {
    fn default() -> Self {
        Self {
            require_windows: true,
            require_gui_pe: true,
            require_trusted_location: true,
            require_user_identity: true,
            reparse_stop_root: None,
            request_timeout: Duration::from_secs(180),
            poll_interval: Duration::from_millis(25),
            max_poll_duration: Duration::from_secs(5),
            request_ttl_secs: 300,
        }
    }
}

// ---------------------------------------------------------------------------
// Strongly typed request & outcome models (zero arbitrary exec surface)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdbPortProxyAction {
    Ensure,
    Remove,
}

impl AdbPortProxyAction {
    pub const fn as_wire(self) -> &'static str {
        match self {
            Self::Ensure => "Ensure",
            Self::Remove => "Remove",
        }
    }

    pub const fn action_id(self) -> &'static str {
        match self {
            Self::Ensure => "network.portproxy.apply",
            Self::Remove => "network.portproxy.remove",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdbPortProxyRequest {
    pub action: AdbPortProxyAction,
    pub rules: Vec<PortProxyRule>,
    pub current_rules: Vec<PortProxyRule>,
    pub reason: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdbPortProxyOutcome {
    Applied,
    Noop,
}

/// Verified pending approval record produced by `desktop/tools/adb-forwarder` under
/// `<MPT_DATA_ROOT>/broker-requests/<token>.json`.
///
/// NOTE: `adb-forwarder` writes extra diagnostic fields and computes `preStateSha256` over
/// serialized JSON preconditions with `broker.delivery == "host-broker-request"`. This
/// adapter verifies that pending record strictly and translates it into a fresh,
/// broker-bound `mpt-broker` execution request with canonical pipe-delimited `preStateSha256`
/// and `{ path, sha256 }`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdbForwarderPendingRequest {
    pub token: String,
    pub action: AdbPortProxyAction,
    pub action_id: String,
    pub created_at: Timestamp,
    pub expires_at: Timestamp,
    pub reason: String,
    pub rules: Vec<PortProxyRule>,
    pub preconditions: Vec<AdbPortProxyPrecondition>,
    pub source_pre_state_sha256: String,
    pub source_file_sha256: String,
    pub request_file: PathBuf,
}

impl AdbForwarderPendingRequest {
    /// Loads and strictly validates a pending request file written by `adb-forwarder`.
    pub fn load_and_verify(
        request_file: &Path,
        adb_data_root: &Path,
        expected_file_sha256: Option<&str>,
        now: Timestamp,
        reparse_stop_root: Option<&Path>,
    ) -> Result<Self, BrokerClientError> {
        reject_device_or_ads_path(request_file)
            .map_err(BrokerClientError::InvalidRequest)?;
        reject_device_or_ads_path(adb_data_root)
            .map_err(BrokerClientError::InvalidRequest)?;
        if !request_file.is_absolute() || !adb_data_root.is_absolute() {
            return Err(BrokerClientError::InvalidRequest(
                "Pending request and data root paths must be absolute.".to_owned(),
            ));
        }

        let expected_dir = normalize_lexical(&adb_data_root.join("broker-requests"));
        let full_path = normalize_lexical(request_file);
        if !full_path
            .parent()
            .is_some_and(|p| paths_equal(p, &expected_dir))
        {
            return Err(BrokerClientError::InvalidRequest(
                "Pending request path is outside <MPT_DATA_ROOT>/broker-requests.".to_owned(),
            ));
        }

        let has_reparse = match reparse_stop_root {
            Some(stop) => contains_reparse_point_within(stop, &full_path),
            None if cfg!(windows) => contains_reparse_point(&full_path),
            None => is_reparse_point(&full_path),
        };
        if has_reparse {
            return Err(BrokerClientError::ReparsePoint(
                "Pending ADB approval request path contains a reparse point.".to_owned(),
            ));
        }

        let bytes = read_bounded_regular_file(&full_path, MAX_PENDING_ADB_BYTES)?;
        let actual_digest = sha256_bytes(&bytes);
        if let Some(expected) = expected_file_sha256 {
            if !is_hex(expected, 64) || !fixed_hex_eq(&actual_digest, expected) {
                return Err(BrokerClientError::Tampered(
                    "Pending ADB approval request digest mismatch.".to_owned(),
                ));
            }
        }

        let text = std::str::from_utf8(&bytes)
            .map_err(|_| BrokerClientError::InvalidRequest("Pending request is not UTF-8.".to_owned()))?;
        let root = parse_strict_object(text, 12).map_err(|e| {
            BrokerClientError::InvalidRequest(format!("Pending request JSON is invalid: {e}"))
        })?;

        if root.get("schemaVersion").and_then(Value::as_i64) != Some(2)
            || root.get("moduleId").and_then(Value::as_str) != Some("adb-forwarder")
        {
            return Err(BrokerClientError::InvalidRequest(
                "Pending request schemaVersion or moduleId is invalid.".to_owned(),
            ));
        }
        let token = root
            .get("token")
            .and_then(Value::as_str)
            .filter(|t| is_hex(t, 32))
            .ok_or_else(|| {
                BrokerClientError::InvalidRequest("Pending request token is invalid.".to_owned())
            })?
            .to_ascii_lowercase();
        if !full_path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case(&format!("{token}.json")))
        {
            return Err(BrokerClientError::InvalidRequest(
                "Pending request filename does not match its token.".to_owned(),
            ));
        }

        let broker_obj = root
            .get("broker")
            .and_then(Value::as_object)
            .ok_or_else(|| {
                BrokerClientError::InvalidRequest("Pending request broker descriptor missing.".to_owned())
            })?;
        if broker_obj.get("delivery").and_then(Value::as_str) != Some("host-broker-request") {
            return Err(BrokerClientError::InvalidRequest(
                "Pending request delivery mode must be 'host-broker-request'.".to_owned(),
            ));
        }

        let action = match root.get("action").and_then(Value::as_str) {
            Some(s) if s.eq_ignore_ascii_case("Ensure") => AdbPortProxyAction::Ensure,
            Some(s) if s.eq_ignore_ascii_case("Remove") => AdbPortProxyAction::Remove,
            _ => {
                return Err(BrokerClientError::InvalidRequest(
                    "Pending request action must be Ensure or Remove.".to_owned(),
                ));
            }
        };
        let action_id = root
            .get("actionId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if action_id != action.action_id() {
            return Err(BrokerClientError::InvalidRequest(format!(
                "Pending request actionId '{action_id}' does not match action '{}'.",
                action.as_wire()
            )));
        }

        let created_at = root
            .get("createdAt")
            .and_then(Value::as_str)
            .and_then(Timestamp::parse_rfc3339)
            .ok_or_else(|| {
                BrokerClientError::InvalidRequest("Pending request createdAt invalid.".to_owned())
            })?;
        let expires_at = root
            .get("expiresAt")
            .and_then(Value::as_str)
            .and_then(Timestamp::parse_rfc3339)
            .ok_or_else(|| {
                BrokerClientError::InvalidRequest("Pending request expiresAt invalid.".to_owned())
            })?;
        if expires_at <= now {
            return Err(BrokerClientError::Expired(
                "Pending ADB approval request has expired.".to_owned(),
            ));
        }
        if !crate::time_util::validate_request_lifetime(
            created_at,
            expires_at,
            now,
            30,
            Some(360),
            300,
        ) {
            return Err(BrokerClientError::InvalidRequest(
                "Pending ADB approval request lifetime is out of bounds.".to_owned(),
            ));
        }

        let rules = parse_adb_rules(root.get("rules"))?;
        if rules.is_empty() || rules.len() > 4 {
            return Err(BrokerClientError::InvalidRequest(
                "Pending request must contain between 1 and 4 unique portproxy rules.".to_owned(),
            ));
        }
        let mut seen = HashSet::new();
        for rule in &rules {
            if !crate::brokers::is_safe_address_token(&rule.listen_address)
                || !crate::brokers::is_safe_address_token(&rule.connect_address)
                || !(1..=65535).contains(&rule.listen_port)
                || !(1..=65535).contains(&rule.connect_port)
            {
                return Err(BrokerClientError::InvalidRequest(
                    "Pending request contains an invalid portproxy rule.".to_owned(),
                ));
            }
            let key = (
                AdbPortProxyPreState::normalize_address(&rule.listen_address),
                rule.listen_port,
            );
            if !seen.insert(key) {
                return Err(BrokerClientError::InvalidRequest(
                    "Pending request contains duplicate listen endpoints.".to_owned(),
                ));
            }
        }

        let preconditions_val = root.get("preconditions").ok_or_else(|| {
            BrokerClientError::InvalidRequest("Pending request preconditions missing.".to_owned())
        })?;
        let preconditions: Vec<AdbPortProxyPrecondition> =
            serde_json::from_value(preconditions_val.clone()).map_err(|_| {
                BrokerClientError::InvalidRequest("Pending request preconditions invalid.".to_owned())
            })?;
        if preconditions.len() != rules.len() {
            return Err(BrokerClientError::InvalidRequest(
                "Pending request precondition count does not match rule count.".to_owned(),
            ));
        }
        let source_pre_state_sha256 = root
            .get("preStateSha256")
            .and_then(Value::as_str)
            .filter(|h| is_hex(h, 64))
            .ok_or_else(|| {
                BrokerClientError::InvalidRequest("Pending request preStateSha256 invalid.".to_owned())
            })?
            .to_ascii_lowercase();

        // Verify adb-forwarder's own JSON-serialized precondition hash to detect tampering
        // in the pending request file before translating to the broker's canonical hash.
        let recomputed_json_pre = compute_adb_forwarder_json_pre_hash(preconditions_val)?;
        if !fixed_hex_eq(&recomputed_json_pre, &source_pre_state_sha256) {
            return Err(BrokerClientError::Tampered(
                "Pending ADB approval request preStateSha256 mismatch.".to_owned(),
            ));
        }

        let reason = root
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or("ADB portproxy approval request")
            .to_owned();

        Ok(Self {
            token,
            action,
            action_id,
            created_at,
            expires_at,
            reason,
            rules,
            preconditions,
            source_pre_state_sha256,
            source_file_sha256: actual_digest,
            request_file: full_path,
        })
    }

    /// Translates the verified pending request into a strongly typed [`AdbPortProxyRequest`]
    /// after verifying that `live_current_rules` matches the recorded preconditions canonically.
    pub fn to_portproxy_request(
        &self,
        live_current_rules: &[PortProxyRule],
    ) -> Result<AdbPortProxyRequest, BrokerClientError> {
        let actual = AdbPortProxyPreState::capture(&self.rules, live_current_rules)
            .map_err(BrokerClientError::InvalidRequest)?;
        if !AdbPortProxyPreState::equivalent(&actual, &self.preconditions) {
            return Err(BrokerClientError::Tampered(
                "Live portproxy state no longer matches the pending ADB approval preconditions."
                    .to_owned(),
            ));
        }
        Ok(AdbPortProxyRequest {
            action: self.action,
            rules: self.rules.clone(),
            current_rules: live_current_rules.to_vec(),
            reason: self.reason.clone(),
        })
    }
}

fn compute_adb_forwarder_json_pre_hash(preconditions_val: &Value) -> Result<String, BrokerClientError> {
    #[derive(serde::Serialize)]
    #[serde(rename_all = "camelCase")]
    struct AdbForwarderPre {
        listen_address: String,
        listen_port: u16,
        exists: bool,
        connect_address: String,
        connect_port: u16,
    }
    let arr = preconditions_val.as_array().ok_or_else(|| {
        BrokerClientError::InvalidRequest("preconditions must be an array.".to_owned())
    })?;
    let mut items = Vec::with_capacity(arr.len());
    for entry in arr {
        let obj = entry.as_object().ok_or_else(|| {
            BrokerClientError::InvalidRequest("precondition entry must be an object.".to_owned())
        })?;
        let listen_address = obj
            .get("listenAddress")
            .and_then(Value::as_str)
            .ok_or_else(|| BrokerClientError::InvalidRequest("listenAddress missing.".to_owned()))?;
        let listen_port = obj
            .get("listenPort")
            .and_then(Value::as_u64)
            .and_then(|p| u16::try_from(p).ok())
            .filter(|&p| p >= 1)
            .ok_or_else(|| BrokerClientError::InvalidRequest("listenPort invalid.".to_owned()))?;
        let exists = obj
            .get("exists")
            .and_then(Value::as_bool)
            .ok_or_else(|| BrokerClientError::InvalidRequest("exists missing.".to_owned()))?;
        let connect_address = obj
            .get("connectAddress")
            .and_then(Value::as_str)
            .unwrap_or("");
        let connect_port = obj
            .get("connectPort")
            .and_then(Value::as_u64)
            .and_then(|p| u16::try_from(p).ok())
            .unwrap_or(0);
        items.push(AdbForwarderPre {
            listen_address: listen_address.to_owned(),
            listen_port,
            exists,
            connect_address: connect_address.to_owned(),
            connect_port,
        });
    }
    let canonical = serde_json::to_vec(&items)
        .map_err(|e| BrokerClientError::InvalidRequest(e.to_string()))?;
    Ok(sha256_bytes(&canonical))
}

fn parse_adb_rules(value: Option<&Value>) -> Result<Vec<PortProxyRule>, BrokerClientError> {
    let arr = value
        .and_then(Value::as_array)
        .ok_or_else(|| BrokerClientError::InvalidRequest("rules array is missing.".to_owned()))?;
    let mut rules = Vec::with_capacity(arr.len());
    for item in arr {
        let obj = item.as_object().ok_or_else(|| {
            BrokerClientError::InvalidRequest("rule entry must be an object.".to_owned())
        })?;
        let listen_address = obj
            .get("listenAddress")
            .and_then(Value::as_str)
            .ok_or_else(|| BrokerClientError::InvalidRequest("rule.listenAddress invalid.".to_owned()))?;
        let listen_port = obj
            .get("listenPort")
            .and_then(Value::as_i64)
            .and_then(|v| i32::try_from(v).ok())
            .ok_or_else(|| BrokerClientError::InvalidRequest("rule.listenPort invalid.".to_owned()))?;
        let connect_address = obj
            .get("connectAddress")
            .and_then(Value::as_str)
            .ok_or_else(|| BrokerClientError::InvalidRequest("rule.connectAddress invalid.".to_owned()))?;
        let connect_port = obj
            .get("connectPort")
            .and_then(Value::as_i64)
            .and_then(|v| i32::try_from(v).ok())
            .ok_or_else(|| BrokerClientError::InvalidRequest("rule.connectPort invalid.".to_owned()))?;
        rules.push(PortProxyRule {
            listen_address: listen_address.to_owned(),
            listen_port,
            connect_address: connect_address.to_owned(),
            connect_port,
        });
    }
    Ok(rules)
}

/// Strongly typed NSSM control actions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NssmControlAction {
    Start,
    Stop,
    Restart,
    Pause,
    Continue,
    Rotate,
}

impl NssmControlAction {
    pub const fn as_wire(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Stop => "stop",
            Self::Restart => "restart",
            Self::Pause => "pause",
            Self::Continue => "continue",
            Self::Rotate => "rotate",
        }
    }
}

/// Exactly the nine allowlisted NSSM operations (no arbitrary operation strings).
#[derive(Debug, Clone)]
pub enum NssmOperation {
    Install {
        configuration: NssmServiceConfiguration,
        executable_path: PathBuf,
    },
    Apply {
        configuration: NssmServiceConfiguration,
        expected_image_path: String,
    },
    Remove {
        service_name: String,
        expected_image_path: String,
    },
    Control {
        service_name: String,
        action: NssmControlAction,
        start_arguments: Option<Vec<String>>,
        expected_image_path: String,
    },
    Migrate {
        service_name: String,
        executable_path: PathBuf,
        expected_image_path: String,
    },
    RegistrySet {
        service_name: String,
        parameter: String,
        subparameter: Option<String>,
        values: Vec<String>,
        expected_image_path: String,
    },
    RegistryReset {
        service_name: String,
        parameter: String,
        subparameter: Option<String>,
        expected_image_path: String,
    },
    ImagePath {
        service_name: String,
        image_path: String,
        expected_image_path: String,
    },
    Rollback {
        service_name: String,
        expected_image_path: String,
    },
}

impl NssmOperation {
    pub const fn wire_name(&self) -> &'static str {
        match self {
            Self::Install { .. } => "nssm-manager.install",
            Self::Apply { .. } => "nssm-manager.apply",
            Self::Remove { .. } => "nssm-manager.remove",
            Self::Control { .. } => "nssm-manager.control",
            Self::Migrate { .. } => "nssm-manager.migrate",
            Self::RegistrySet { .. } => "nssm-manager.registry-set",
            Self::RegistryReset { .. } => "nssm-manager.registry-reset",
            Self::ImagePath { .. } => "nssm-manager.imagepath",
            Self::Rollback { .. } => "nssm-manager.rollback",
        }
    }

    pub fn service_name(&self) -> &str {
        match self {
            Self::Install { configuration, .. } | Self::Apply { configuration, .. } => {
                &configuration.name
            }
            Self::Remove { service_name, .. }
            | Self::Control { service_name, .. }
            | Self::Migrate { service_name, .. }
            | Self::RegistrySet { service_name, .. }
            | Self::RegistryReset { service_name, .. }
            | Self::ImagePath { service_name, .. }
            | Self::Rollback { service_name, .. } => service_name,
        }
    }
}

/// Strongly typed NSSM broker request. Passwords are NEVER serialized in JSON; if a service
/// account requires credentials, pass only an already-created DPAPI named-pipe identifier
/// matching `mpt-nssm-secret-*`.
#[derive(Debug, Clone)]
pub struct NssmRequest {
    pub operation: NssmOperation,
    pub password_pipe: Option<String>,
    pub reason: String,
}

impl NssmRequest {
    fn validate_and_build_args(&self) -> Result<Map<String, Value>, BrokerClientError> {
        let svc = self.operation.service_name();
        validate_service_name(svc)
            .map_err(|e| BrokerClientError::InvalidRequest(e.message))?;

        if let Some(ref pipe) = self.password_pipe {
            validate_secret_pipe_name(pipe)
                .map_err(|e| BrokerClientError::InvalidRequest(e.message))?;
            let allowed = match &self.operation {
                NssmOperation::Install { .. } | NssmOperation::Apply { .. } => true,
                NssmOperation::RegistrySet { parameter, .. } => {
                    parameter.eq_ignore_ascii_case("ObjectName")
                }
                _ => false,
            };
            if !allowed {
                return Err(BrokerClientError::InvalidRequest(
                    "passwordPipe is not allowed for this NSSM operation.".to_owned(),
                ));
            }
        }

        let mut args = Map::new();
        match &self.operation {
            NssmOperation::Install {
                configuration,
                executable_path,
            } => {
                reject_device_or_ads_path(executable_path)
                    .map_err(BrokerClientError::InvalidRequest)?;
                if !executable_path.is_absolute() {
                    return Err(BrokerClientError::InvalidRequest(
                        "NSSM executable path must be absolute.".to_owned(),
                    ));
                }
                args.insert(
                    "configuration".to_owned(),
                    serde_json::to_value(configuration)
                        .map_err(|e| BrokerClientError::InvalidRequest(e.to_string()))?,
                );
                args.insert(
                    "executablePath".to_owned(),
                    Value::String(executable_path.to_string_lossy().into_owned()),
                );
                if let Some(ref pipe) = self.password_pipe {
                    args.insert("passwordPipe".to_owned(), Value::String(pipe.clone()));
                }
            }
            NssmOperation::Apply {
                configuration,
                expected_image_path,
            } => {
                require_non_empty(expected_image_path, "expectedImagePath")?;
                args.insert(
                    "configuration".to_owned(),
                    serde_json::to_value(configuration)
                        .map_err(|e| BrokerClientError::InvalidRequest(e.to_string()))?,
                );
                args.insert(
                    "expectedImagePath".to_owned(),
                    Value::String(expected_image_path.clone()),
                );
                if let Some(ref pipe) = self.password_pipe {
                    args.insert("passwordPipe".to_owned(), Value::String(pipe.clone()));
                }
            }
            NssmOperation::Remove {
                service_name,
                expected_image_path,
            }
            | NssmOperation::Rollback {
                service_name,
                expected_image_path,
            } => {
                require_non_empty(expected_image_path, "expectedImagePath")?;
                args.insert("serviceName".to_owned(), Value::String(service_name.clone()));
                args.insert(
                    "expectedImagePath".to_owned(),
                    Value::String(expected_image_path.clone()),
                );
            }
            NssmOperation::Control {
                service_name,
                action,
                start_arguments,
                expected_image_path,
            } => {
                require_non_empty(expected_image_path, "expectedImagePath")?;
                args.insert("serviceName".to_owned(), Value::String(service_name.clone()));
                args.insert(
                    "action".to_owned(),
                    Value::String(action.as_wire().to_owned()),
                );
                if let Some(start_args) = start_arguments {
                    args.insert(
                        "startArguments".to_owned(),
                        Value::Array(start_args.iter().cloned().map(Value::String).collect()),
                    );
                }
                args.insert(
                    "expectedImagePath".to_owned(),
                    Value::String(expected_image_path.clone()),
                );
            }
            NssmOperation::Migrate {
                service_name,
                executable_path,
                expected_image_path,
            } => {
                require_non_empty(expected_image_path, "expectedImagePath")?;
                reject_device_or_ads_path(executable_path)
                    .map_err(BrokerClientError::InvalidRequest)?;
                if !executable_path.is_absolute() {
                    return Err(BrokerClientError::InvalidRequest(
                        "NSSM executable path must be absolute.".to_owned(),
                    ));
                }
                args.insert("serviceName".to_owned(), Value::String(service_name.clone()));
                args.insert(
                    "executablePath".to_owned(),
                    Value::String(executable_path.to_string_lossy().into_owned()),
                );
                args.insert(
                    "expectedImagePath".to_owned(),
                    Value::String(expected_image_path.clone()),
                );
            }
            NssmOperation::RegistrySet {
                service_name,
                parameter,
                subparameter,
                values,
                expected_image_path,
            } => {
                require_non_empty(expected_image_path, "expectedImagePath")?;
                let desc = find_nssm_setting(parameter).ok_or_else(|| {
                    BrokerClientError::InvalidRequest(format!("Unknown NSSM parameter '{parameter}'."))
                })?;
                if values.is_empty() || values.len() > 4096 {
                    return Err(BrokerClientError::InvalidRequest(
                        "values must contain 1..=4096 entries.".to_owned(),
                    ));
                }
                if desc.name.eq_ignore_ascii_case("Name") {
                    return Err(BrokerClientError::InvalidRequest(
                        "NSSM parameter 'Name' is read-only.".to_owned(),
                    ));
                }
                if desc.name.eq_ignore_ascii_case("ObjectName") {
                    let target_acct = subparameter
                        .as_deref()
                        .or_else(|| values.first().map(String::as_str))
                        .unwrap_or("LocalSystem");
                    if account_requires_password(service_name, target_acct)
                        && self.password_pipe.is_none()
                    {
                        return Err(BrokerClientError::InvalidRequest(
                            "Non-well-known ObjectName accounts require passwordPipe.".to_owned(),
                        ));
                    }
                }
                args.insert("serviceName".to_owned(), Value::String(service_name.clone()));
                args.insert("parameter".to_owned(), Value::String(desc.name.to_owned()));
                if let Some(sub) = subparameter {
                    args.insert("subparameter".to_owned(), Value::String(sub.clone()));
                }
                args.insert(
                    "values".to_owned(),
                    Value::Array(values.iter().cloned().map(Value::String).collect()),
                );
                args.insert(
                    "expectedImagePath".to_owned(),
                    Value::String(expected_image_path.clone()),
                );
                if let Some(ref pipe) = self.password_pipe {
                    args.insert("passwordPipe".to_owned(), Value::String(pipe.clone()));
                }
            }
            NssmOperation::RegistryReset {
                service_name,
                parameter,
                subparameter,
                expected_image_path,
            } => {
                require_non_empty(expected_image_path, "expectedImagePath")?;
                let desc = find_nssm_setting(parameter).ok_or_else(|| {
                    BrokerClientError::InvalidRequest(format!("Unknown NSSM parameter '{parameter}'."))
                })?;
                if desc.name.eq_ignore_ascii_case("ImagePath")
                    || desc.name.eq_ignore_ascii_case("Name")
                {
                    return Err(BrokerClientError::InvalidRequest(format!(
                        "NSSM parameter '{}' cannot be reset.",
                        desc.name
                    )));
                }
                args.insert("serviceName".to_owned(), Value::String(service_name.clone()));
                args.insert("parameter".to_owned(), Value::String(desc.name.to_owned()));
                if let Some(sub) = subparameter {
                    args.insert("subparameter".to_owned(), Value::String(sub.clone()));
                }
                args.insert(
                    "expectedImagePath".to_owned(),
                    Value::String(expected_image_path.clone()),
                );
            }
            NssmOperation::ImagePath {
                service_name,
                image_path,
                expected_image_path,
            } => {
                require_non_empty(image_path, "imagePath")?;
                require_non_empty(expected_image_path, "expectedImagePath")?;
                args.insert("serviceName".to_owned(), Value::String(service_name.clone()));
                args.insert("imagePath".to_owned(), Value::String(image_path.clone()));
                args.insert(
                    "expectedImagePath".to_owned(),
                    Value::String(expected_image_path.clone()),
                );
            }
        }
        Ok(args)
    }
}

/// Only the four allowlisted Windows services permitted for `local-lag-cleaner`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CleanerServiceAction {
    DeliveryOptimization,
    NvidiaContainer,
    RemoteDesktop,
    WindowsSearch,
}

impl CleanerServiceAction {
    pub const fn to_cleanup_action(self) -> CleanupAction {
        match self {
            Self::DeliveryOptimization => CleanupAction::DeliveryOptimization,
            Self::NvidiaContainer => CleanupAction::NvidiaContainer,
            Self::RemoteDesktop => CleanupAction::RemoteDesktop,
            Self::WindowsSearch => CleanupAction::WindowsSearch,
        }
    }

    pub const fn may_disconnect(self) -> bool {
        matches!(self, Self::RemoteDesktop)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanerRestartRequest {
    pub state_directory: PathBuf,
    pub plan_id: String,
    pub action: CleanerServiceAction,
    pub confirmation_token: String,
    pub allow_disconnect: bool,
    pub allow_service_restart: bool,
    pub reason: String,
}

/// Strongly typed request for registering or removing the interactive input-remap logon task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemapRegistrationRequest {
    Install {
        data_root: PathBuf,
        source_path: PathBuf,
        reason: String,
    },
    Uninstall {
        data_root: PathBuf,
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileHandleDiagnosticRequest {
    pub file_type_index: u16,
    pub expected_file_handles: u64,
    pub maximum_samples: usize,
    pub reason: String,
}

// ---------------------------------------------------------------------------
// Authenticated result polling helper
// ---------------------------------------------------------------------------

/// Safely polls `result_path` until a valid authenticated envelope bound to `token` and
/// `expected_digest` appears, or until `timeout` / `cancel` triggers.
#[allow(clippy::too_many_arguments)]
pub fn poll_authenticated_result_json(
    result_path: &Path,
    token: &str,
    expected_digest: &str,
    max_bytes: u64,
    max_depth: usize,
    timeout: Duration,
    poll_interval: Duration,
    reparse_stop_root: Option<&Path>,
    cancel: Option<&AtomicBool>,
    expected_owner_sid: Option<&str>,
    identity: &dyn BrokerIdentityProvider,
) -> Result<Map<String, Value>, BrokerClientError> {
    if !is_hex(token, 32) || !is_hex(expected_digest, 64) {
        return Err(BrokerClientError::InvalidResult(
            "Invalid token or digest passed to result poller.".to_owned(),
        ));
    }
    reject_device_or_ads_path(result_path)
        .map_err(BrokerClientError::InvalidResult)?;

    let effective_interval = poll_interval.max(Duration::from_millis(5));
    let deadline = Instant::now() + timeout;

    loop {
        if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
            return Err(BrokerClientError::Cancelled);
        }

        let has_reparse = match reparse_stop_root {
            Some(stop) => contains_reparse_point_within(stop, result_path),
            None if cfg!(windows) => contains_reparse_point(result_path),
            None => is_reparse_point(result_path),
        };
        if has_reparse {
            return Err(BrokerClientError::ReparsePoint(
                "Result path contains a reparse point.".to_owned(),
            ));
        }

        if result_path.exists() {
            if !result_path.is_file() {
                return Err(BrokerClientError::InvalidResult(
                    "Result path is not a regular file.".to_owned(),
                ));
            }
            if let Some(sid) = expected_owner_sid {
                identity
                    .verify_file_owner(result_path, sid)
                    .map_err(BrokerClientError::IdentityMismatch)?;
            }
            let bytes = read_bounded_regular_file(result_path, max_bytes)?;
            let text = std::str::from_utf8(&bytes).map_err(|_| {
                BrokerClientError::InvalidResult("Result file is not valid UTF-8.".to_owned())
            })?;
            let root = parse_strict_object(text, max_depth).map_err(|e| {
                BrokerClientError::InvalidResult(format!("Result JSON is invalid: {e}"))
            })?;
            if root.get("schemaVersion").and_then(Value::as_i64) != Some(1)
                || root.get("token").and_then(Value::as_str) != Some(token)
                || !fixed_hex_eq(
                    root.get("requestDigest")
                        .and_then(Value::as_str)
                        .unwrap_or(""),
                    expected_digest,
                )
            {
                return Err(BrokerClientError::InvalidResult(
                    "Result envelope does not match the originating request token/digest."
                        .to_owned(),
                ));
            }
            return Ok(root);
        }

        if Instant::now() >= deadline {
            return Err(BrokerClientError::InvalidResult(
                "Elevated broker produced no authenticated result before polling deadline."
                    .to_owned(),
            ));
        }
        std::thread::sleep(effective_interval.min(deadline.saturating_duration_since(Instant::now())));
    }
}

// ---------------------------------------------------------------------------
// BrokerClient
// ---------------------------------------------------------------------------

struct VerifiedBroker {
    path: PathBuf,
    sha256: String,
    caller_sid: Option<String>,
}

/// Non-privileged host client helper for launching the protected sibling `mpt-broker.exe`
/// per request with the current process token and redacted auditing.
pub struct BrokerClient<'a> {
    broker_executable: PathBuf,
    request_base_dir: PathBuf,
    audit: &'a AuditLog,
    policy: BrokerPolicy,
    launcher: Arc<dyn BrokerLauncher>,
    identity: Arc<dyn BrokerIdentityProvider>,
    clock: Arc<dyn BrokerClock>,
}

impl<'a> BrokerClient<'a> {
    pub fn new(
        broker_executable: PathBuf,
        request_base_dir: PathBuf,
        audit: &'a AuditLog,
        policy: BrokerPolicy,
        launcher: Arc<dyn BrokerLauncher>,
        identity: Arc<dyn BrokerIdentityProvider>,
        clock: Arc<dyn BrokerClock>,
    ) -> Self {
        Self {
            broker_executable,
            request_base_dir,
            audit,
            policy,
            launcher,
            identity,
            clock,
        }
    }

    /// Production constructor resolving the protected sibling broker binary relative to the
    /// running host executable (never searching `PATH`) and enforcing all Windows security gates.
    pub fn for_current_host(
        request_base_dir: PathBuf,
        audit: &'a AuditLog,
    ) -> Result<Self, BrokerClientError> {
        let host_exe = std::env::current_exe().map_err(|e| {
            BrokerClientError::UntrustedBroker(format!("Host executable path unavailable: {e}"))
        })?;
        let broker_exe = resolve_sibling_broker_executable(&host_exe)
            .map_err(BrokerClientError::UntrustedBroker)?;
        Ok(Self::new(
            broker_exe,
            request_base_dir,
            audit,
            BrokerPolicy::default(),
            Arc::new(WindowsShellExecuteLauncher),
            Arc::new(WindowsIdentityProvider),
            Arc::new(SystemBrokerClock),
        ))
    }

    /// Validates the sibling broker binary (path, reparse-free, GUI PE, protected ACL/location)
    /// and resolves caller identity SID when enabled.
    fn verify_environment(&self) -> Result<VerifiedBroker, BrokerClientError> {
        if self.policy.require_windows && !cfg!(windows) {
            return Err(BrokerClientError::UnsupportedPlatform(
                "Elevated broker requests require Windows.".to_owned(),
            ));
        }
        reject_device_or_ads_path(&self.broker_executable)
            .map_err(BrokerClientError::UntrustedBroker)?;
        if !self.broker_executable.is_absolute() || !self.broker_executable.is_file() {
            return Err(BrokerClientError::UntrustedBroker(
                "Broker executable path is missing or is not absolute.".to_owned(),
            ));
        }
        let has_reparse = match &self.policy.reparse_stop_root {
            Some(stop) => contains_reparse_point_within(stop, &self.broker_executable),
            None => contains_reparse_point(&self.broker_executable),
        };
        if has_reparse {
            return Err(BrokerClientError::ReparsePoint(
                "Broker executable path contains a reparse point.".to_owned(),
            ));
        }
        if self.policy.require_trusted_location {
            is_trusted_broker(&self.broker_executable)
                .map_err(BrokerClientError::UntrustedBroker)?;
        }
        if self.policy.require_gui_pe {
            let is_gui = is_gui_pe_executable(&self.broker_executable)
                .map_err(BrokerClientError::NotGuiExecutable)?;
            if !is_gui {
                return Err(BrokerClientError::NotGuiExecutable(
                    "Refusing to launch non-GUI broker executable.".to_owned(),
                ));
            }
        }
        let sha256 = sha256_file(&self.broker_executable)
            .map_err(|e| BrokerClientError::Io(format!("Failed to hash broker binary: {e}")))?;
        let caller_sid = if self.policy.require_user_identity {
            let sid = self
                .identity
                .current_user_sid()
                .map_err(BrokerClientError::IdentityMismatch)?;
            if sid.trim().is_empty() {
                return Err(BrokerClientError::IdentityMismatch(
                    "Current user SID is empty.".to_owned(),
                ));
            }
            Some(sid)
        } else {
            None
        };
        Ok(VerifiedBroker {
            path: normalize_lexical(&self.broker_executable),
            sha256,
            caller_sid,
        })
    }

    fn prepare_request_dir(&self, subdir: Option<&Path>, caller_sid: Option<&str>) -> Result<PathBuf, BrokerClientError> {
        let dir = match subdir {
            Some(rel) => self.request_base_dir.join(rel),
            None => self.request_base_dir.clone(),
        };
        reject_device_or_ads_path(&dir).map_err(BrokerClientError::InvalidRequest)?;
        fs::create_dir_all(&dir).map_err(|e| BrokerClientError::Io(e.to_string()))?;
        let has_reparse = match &self.policy.reparse_stop_root {
            Some(stop) => contains_reparse_point_within(stop, &dir),
            None if cfg!(windows) => contains_reparse_point(&dir),
            None => is_reparse_point(&dir),
        };
        if has_reparse {
            return Err(BrokerClientError::ReparsePoint(
                "Request directory contains a reparse point.".to_owned(),
            ));
        }
        if let Some(sid) = caller_sid {
            self.identity
                .protect_request_dir(&dir, sid)
                .map_err(BrokerClientError::IdentityMismatch)?;
        }
        Ok(normalize_lexical(&dir))
    }

    fn audit_event(
        &self,
        module_id: &str,
        action_id: &str,
        token: &str,
        scope: &str,
        reason: &str,
        result: &str,
        detail: &str,
    ) {
        let tok_prefix = if token.is_empty() {
            "none".to_owned()
        } else {
            format!("req={} ", &token[..token.len().min(8)])
        };
        let combined_scope = if scope.is_empty() {
            tok_prefix.trim_end().to_owned()
        } else {
            format!("{tok_prefix}{scope}")
        };
        self.audit.append(&BrokerAuditEntry::new(
            module_id,
            action_id,
            "elevated",
            combined_scope,
            reason,
            true,
            result,
            detail,
        ));
    }

    /// Stages a strongly typed ADB `portproxy` request for two-step user consent.
    pub fn stage_portproxy(
        &self,
        request: &AdbPortProxyRequest,
    ) -> Result<StagedPortProxyApproval, BrokerClientError> {
        let broker = self.verify_environment()?;
        let req_dir = self.prepare_request_dir(None, broker.caller_sid.as_deref())?;
        let now = self.clock.now_utc();
        let staged = AdbPortProxyApprovalClient::stage_request_within(
            &req_dir,
            &broker.path,
            &broker.sha256,
            request.action.as_wire(),
            &request.rules,
            &request.current_rules,
            now,
            self.policy.reparse_stop_root.as_deref(),
        )
        .map_err(BrokerClientError::InvalidRequest)?;
        if let Some(ref sid) = broker.caller_sid {
            self.identity
                .set_file_owner_sid(&staged.request_path, sid)
                .map_err(BrokerClientError::IdentityMismatch)?;
        }
        let scope = format!("rules={}", request.rules.len());
        self.audit_event(
            "adb-forwarder",
            request.action.action_id(),
            &staged.token,
            &scope,
            &request.reason,
            "staged",
            "",
        );
        Ok(staged)
    }

    /// Executes a previously staged ADB `portproxy` approval after re-verifying its
    /// disk digest, expiry, reparse status, broker hash, and user identity.
    pub fn execute_staged_portproxy(
        &self,
        staged: &StagedPortProxyApproval,
        cancel: Option<&AtomicBool>,
    ) -> Result<AdbPortProxyOutcome, BrokerClientError> {
        let result = (|| -> Result<AdbPortProxyOutcome, BrokerClientError> {
            let broker = self.verify_environment()?;
            if !paths_equal(&broker.path, &staged.broker_path) {
                return Err(BrokerClientError::UntrustedBroker(
                    "Installed broker path no longer matches staged approval.".to_owned(),
                ));
            }
            if let Some(ref sid) = broker.caller_sid {
                self.identity
                    .verify_file_owner(&staged.request_path, sid)
                    .map_err(BrokerClientError::IdentityMismatch)?;
            }
            let now = self.clock.now_utc();
            let args = AdbPortProxyApprovalClient::verify_before_launch_within(
                staged,
                &broker.sha256,
                now,
                self.policy.reparse_stop_root.as_deref(),
            )
            .map_err(|msg| {
                if msg.contains("expired") {
                    BrokerClientError::Expired(msg)
                } else if msg.contains("reparse") {
                    BrokerClientError::ReparsePoint(msg)
                } else {
                    BrokerClientError::Tampered(msg)
                }
            })?;
            let working_dir = broker
                .path
                .parent()
                .ok_or_else(|| {
                    BrokerClientError::UntrustedBroker("Broker binary has no parent dir.".to_owned())
                })?
                .to_path_buf();
            let spec = BrokerLaunchSpec {
                executable: broker.path,
                args,
                working_dir,
                timeout: self.policy.request_timeout,
            };
            self.audit_event(
                "adb-forwarder",
                "portproxy.execute-request",
                &staged.token,
                "",
                "execute staged portproxy approval",
                "launched",
                "",
            );
            let exit_code = self.launcher.launch_elevated_gui(&spec, cancel)?;
            match exit_code {
                0 => Ok(AdbPortProxyOutcome::Applied),
                10 => Ok(AdbPortProxyOutcome::Noop),
                code => Err(BrokerClientError::BrokerRejected {
                    exit_code: code,
                    message: "Elevated broker did not apply portproxy approval.".to_owned(),
                }),
            }
        })();

        try_delete_file(&staged.request_path);
        match &result {
            Ok(AdbPortProxyOutcome::Applied) => self.audit_event(
                "adb-forwarder",
                "portproxy.execute-request",
                &staged.token,
                "",
                "portproxy approval applied",
                "succeeded",
                "",
            ),
            Ok(AdbPortProxyOutcome::Noop) => self.audit_event(
                "adb-forwarder",
                "portproxy.execute-request",
                &staged.token,
                "",
                "portproxy state already satisfied",
                "noop",
                "",
            ),
            Err(BrokerClientError::UacCancelled) => self.audit_event(
                "adb-forwarder",
                "portproxy.execute-request",
                &staged.token,
                "",
                "UAC cancelled",
                "uac-cancelled",
                "",
            ),
            Err(err) => self.audit_event(
                "adb-forwarder",
                "portproxy.execute-request",
                &staged.token,
                "",
                "portproxy approval failed",
                "failed",
                &err.to_string(),
            ),
        }
        result
    }

    /// Convenience one-shot stage + execute for a strongly typed [`AdbPortProxyRequest`].
    pub fn execute_portproxy(
        &self,
        request: &AdbPortProxyRequest,
        cancel: Option<&AtomicBool>,
    ) -> Result<AdbPortProxyOutcome, BrokerClientError> {
        let staged = self.stage_portproxy(request)?;
        self.execute_staged_portproxy(&staged, cancel)
    }

    /// Consumes a pending approval file written by `desktop/tools/adb-forwarder`, validates it
    /// against `live_current_rules`, translates it into a fresh broker-bound request, and
    /// launches `mpt-broker.exe` with the current process token.
    pub fn execute_adb_forwarder_pending(
        &self,
        pending_request_file: &Path,
        adb_data_root: &Path,
        expected_file_sha256: Option<&str>,
        live_current_rules: &[PortProxyRule],
        cancel: Option<&AtomicBool>,
    ) -> Result<AdbPortProxyOutcome, BrokerClientError> {
        let pending = AdbForwarderPendingRequest::load_and_verify(
            pending_request_file,
            adb_data_root,
            expected_file_sha256,
            self.clock.now_utc(),
            self.policy.reparse_stop_root.as_deref(),
        )?;
        let typed = pending.to_portproxy_request(live_current_rules)?;
        self.execute_portproxy(&typed, cancel)
    }

    /// Launches an approved elevated NSSM request and polls the authenticated result envelope.
    pub fn execute_nssm(
        &self,
        request: &NssmRequest,
        cancel: Option<&AtomicBool>,
    ) -> Result<Value, BrokerClientError> {
        let op_name = request.operation.wire_name();
        let safe_args = request.validate_and_build_args()?;
        let broker = self.verify_environment()?;
        let mut rel = PathBuf::from("nssm-manager");
        if let Some(ref sid) = broker.caller_sid {
            rel.push(sid);
        }
        let req_dir = self.prepare_request_dir(Some(&rel), broker.caller_sid.as_deref())?;
        let token = random_hex_token(16).map_err(|e| BrokerClientError::Io(e.to_string()))?;
        let req_path = req_dir.join(format!("{token}.json"));
        let res_path = req_dir.join(format!("{token}.result.json"));
        let now = self.clock.now_utc();
        let ttl = self.policy.request_ttl_secs.clamp(1, 300);
        let expires = now
            .checked_add_seconds(ttl)
            .ok_or_else(|| BrokerClientError::InvalidRequest("timestamp overflow".to_owned()))?;

        let payload = json!({
            "schemaVersion": 1,
            "token": token,
            "moduleId": "nssm-manager",
            "operation": op_name,
            "createdAt": now.to_rfc3339(),
            "expiresAt": expires.to_rfc3339(),
            "arguments": safe_args,
            "broker": {
                "path": broker.path.to_string_lossy(),
                "sha256": broker.sha256,
            }
        });
        let bytes =
            serde_json::to_vec_pretty(&payload).map_err(|e| BrokerClientError::Io(e.to_string()))?;
        if bytes.len() as u64 > MAX_NSSM_REQUEST_BYTES {
            return Err(BrokerClientError::InvalidRequest(
                "NSSM request exceeded 1 MiB safety limit.".to_owned(),
            ));
        }
        let digest = sha256_bytes(&bytes);
        write_new_file_synced(&req_path, &bytes).map_err(|e| BrokerClientError::Io(e.to_string()))?;
        if let Some(ref sid) = broker.caller_sid {
            self.identity
                .set_file_owner_sid(&req_path, sid)
                .map_err(BrokerClientError::IdentityMismatch)?;
        }

        let spec = BrokerLaunchSpec {
            working_dir: broker
                .path
                .parent()
                .ok_or_else(|| {
                    BrokerClientError::UntrustedBroker("Broker binary has no parent dir.".to_owned())
                })?
                .to_path_buf(),
            executable: broker.path,
            args: vec![
                "nssm-service".to_owned(),
                "execute-request".to_owned(),
                "--request-file".to_owned(),
                req_path.to_string_lossy().into_owned(),
                "--token".to_owned(),
                token.clone(),
                "--digest".to_owned(),
                digest.clone(),
                "--broker-sha256".to_owned(),
                broker.sha256,
            ],
            timeout: self.policy.request_timeout,
        };

        self.audit_event(
            "nssm-manager",
            op_name,
            &token,
            request.operation.service_name(),
            &request.reason,
            "launched",
            "",
        );

        let outcome = (|| -> Result<Value, BrokerClientError> {
            let exit_code = self.launcher.launch_elevated_gui(&spec, cancel)?;
            if exit_code != 0 && !res_path.exists() {
                return Err(BrokerClientError::BrokerRejected {
                    exit_code,
                    message: "Elevated broker rejected NSSM operation.".to_owned(),
                });
            }
            let _ = poll_authenticated_result_json(
                &res_path,
                &token,
                &digest,
                MAX_NSSM_RESULT_BYTES,
                32,
                self.policy.max_poll_duration,
                self.policy.poll_interval,
                self.policy.reparse_stop_root.as_deref(),
                cancel,
                broker.caller_sid.as_deref(),
                self.identity.as_ref(),
            )?;
            NssmElevatedClient::validate_and_read_result(&res_path, &token, &digest, op_name)
                .map_err(|err| match err {
                    NssmReadResultError::InvalidData(msg) => BrokerClientError::InvalidResult(msg),
                    NssmReadResultError::Remote(exc) => BrokerClientError::RemoteNssm(exc),
                })
        })();

        try_delete_file(&req_path);
        try_delete_file(&res_path);
        self.record_generic_outcome(
            "nssm-manager",
            op_name,
            &token,
            request.operation.service_name(),
            &request.reason,
            &outcome,
        );
        outcome
    }

    /// Launches an approved elevated `local-lag-cleaner` Windows service restart and
    /// validates the authenticated result envelope against `plan_id` and `action`.
    pub fn execute_cleaner_restart(
        &self,
        request: &CleanerRestartRequest,
        cancel: Option<&AtomicBool>,
    ) -> Result<CleanupExecutionResult, BrokerClientError> {
        if !is_hex(&request.plan_id, 32) || !is_hex(&request.confirmation_token, 8) {
            return Err(BrokerClientError::InvalidRequest(
                "Invalid planId or confirmationToken format.".to_owned(),
            ));
        }
        if !request.allow_service_restart {
            return Err(BrokerClientError::InvalidRequest(
                "Explicit allow_service_restart consent is required.".to_owned(),
            ));
        }
        if request.action.may_disconnect() && !request.allow_disconnect {
            return Err(BrokerClientError::InvalidRequest(
                "Restarting Remote Desktop Services requires allow_disconnect=true.".to_owned(),
            ));
        }
        reject_device_or_ads_path(&request.state_directory)
            .map_err(BrokerClientError::InvalidRequest)?;
        if !request.state_directory.is_absolute() {
            return Err(BrokerClientError::InvalidRequest(
                "Cleaner state directory must be absolute.".to_owned(),
            ));
        }
        let state_reparse = match &self.policy.reparse_stop_root {
            Some(stop) => contains_reparse_point_within(stop, &request.state_directory),
            None => contains_reparse_point(&request.state_directory),
        };
        if state_reparse {
            return Err(BrokerClientError::ReparsePoint(
                "Cleaner state directory contains a reparse point.".to_owned(),
            ));
        }

        let broker = self.verify_environment()?;
        let req_dir =
            self.prepare_request_dir(Some(Path::new("local-lag-cleaner")), broker.caller_sid.as_deref())?;
        let token = random_hex_token(16).map_err(|e| BrokerClientError::Io(e.to_string()))?;
        let req_path = req_dir.join(format!("{token}.json"));
        let res_path = req_dir.join(format!("{token}.result.json"));
        let now = self.clock.now_utc();
        let ttl = self.policy.request_ttl_secs.clamp(1, 300);
        let expires = now
            .checked_add_seconds(ttl)
            .ok_or_else(|| BrokerClientError::InvalidRequest("timestamp overflow".to_owned()))?;
        let cleanup_action = request.action.to_cleanup_action();

        let payload = json!({
            "schemaVersion": 1,
            "token": token,
            "moduleId": "local-lag-cleaner",
            "action": "service-restart",
            "createdAt": now.to_rfc3339(),
            "expiresAt": expires.to_rfc3339(),
            "stateDirectory": normalize_lexical(&request.state_directory).to_string_lossy(),
            "planId": request.plan_id,
            "expectedAction": cleanup_action.to_pascal_case(),
            "confirmationToken": request.confirmation_token.trim().to_ascii_uppercase(),
            "allowDisconnect": request.allow_disconnect,
            "allowServiceRestart": request.allow_service_restart,
            "broker": {
                "path": broker.path.to_string_lossy(),
                "sha256": broker.sha256,
            }
        });
        let bytes =
            serde_json::to_vec_pretty(&payload).map_err(|e| BrokerClientError::Io(e.to_string()))?;
        if bytes.len() as u64 > MAX_CLEANER_REQUEST_BYTES {
            return Err(BrokerClientError::InvalidRequest(
                "Cleaner request exceeded 64 KiB safety limit.".to_owned(),
            ));
        }
        let digest = sha256_bytes(&bytes);
        write_new_file_synced(&req_path, &bytes).map_err(|e| BrokerClientError::Io(e.to_string()))?;
        if let Some(ref sid) = broker.caller_sid {
            self.identity
                .set_file_owner_sid(&req_path, sid)
                .map_err(BrokerClientError::IdentityMismatch)?;
        }

        let spec = BrokerLaunchSpec {
            working_dir: broker
                .path
                .parent()
                .ok_or_else(|| {
                    BrokerClientError::UntrustedBroker("Broker binary has no parent dir.".to_owned())
                })?
                .to_path_buf(),
            executable: broker.path,
            args: vec![
                "cleanup".to_owned(),
                "local-lag-cleaner".to_owned(),
                "--request-file".to_owned(),
                req_path.to_string_lossy().into_owned(),
                "--token".to_owned(),
                token.clone(),
                "--digest".to_owned(),
                digest.clone(),
                "--broker-sha256".to_owned(),
                broker.sha256,
            ],
            timeout: self.policy.request_timeout,
        };

        let scope = format!("plan={}", request.plan_id);
        self.audit_event(
            "local-lag-cleaner",
            "service-restart",
            &token,
            &scope,
            &request.reason,
            "launched",
            "",
        );

        let outcome = (|| -> Result<CleanupExecutionResult, BrokerClientError> {
            let exit_code = self.launcher.launch_elevated_gui(&spec, cancel)?;
            if exit_code != 0 {
                return Err(BrokerClientError::BrokerRejected {
                    exit_code,
                    message: "Elevated broker rejected service restart.".to_owned(),
                });
            }
            let _ = poll_authenticated_result_json(
                &res_path,
                &token,
                &digest,
                MAX_CLEANER_RESULT_BYTES,
                12,
                self.policy.max_poll_duration,
                self.policy.poll_interval,
                self.policy.reparse_stop_root.as_deref(),
                cancel,
                broker.caller_sid.as_deref(),
                self.identity.as_ref(),
            )?;
            ElevatedCleanupClient::validate_and_read_result_for(
                &res_path,
                &token,
                &digest,
                &request.plan_id,
                cleanup_action,
            )
            .map_err(BrokerClientError::InvalidResult)
        })();

        try_delete_file(&req_path);
        try_delete_file(&res_path);
        self.record_generic_outcome(
            "local-lag-cleaner",
            "service-restart",
            &token,
            &scope,
            &request.reason,
            &outcome,
        );
        outcome
    }

    /// Launches a strongly typed `input-remap install|uninstall` request with the current process token.
    pub fn execute_remap_registration(
        &self,
        request: &RemapRegistrationRequest,
        cancel: Option<&AtomicBool>,
    ) -> Result<(), BrokerClientError> {
        let (action_id, data_root, source_opt, reason) = match request {
            RemapRegistrationRequest::Install {
                data_root,
                source_path,
                reason,
            } => (
                "input-remap.install",
                data_root,
                Some(source_path),
                reason.as_str(),
            ),
            RemapRegistrationRequest::Uninstall { data_root, reason } => {
                ("input-remap.uninstall", data_root, None, reason.as_str())
            }
        };

        let root_text = data_root.to_string_lossy();
        if root_text.trim().is_empty() || root_text.contains('\0') {
            return Err(BrokerClientError::InvalidRequest(
                "Remap data_root must not be empty or contain NUL.".to_owned(),
            ));
        }
        reject_device_or_ads_path(data_root).map_err(BrokerClientError::InvalidRequest)?;

        let mut args = vec!["input-remap".to_owned()];
        if let Some(source) = source_opt {
            reject_device_or_ads_path(source).map_err(BrokerClientError::InvalidRequest)?;
            let name_ok = source
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.eq_ignore_ascii_case(HOST_FILE_NAME));
            if !source.is_absolute() || !source.is_file() || !name_ok {
                return Err(BrokerClientError::InvalidRequest(format!(
                    "Remap source must be an existing absolute {HOST_FILE_NAME} file."
                )));
            }
            let src_reparse = match &self.policy.reparse_stop_root {
                Some(stop) => contains_reparse_point_within(stop, source),
                None => contains_reparse_point(source),
            };
            if src_reparse {
                return Err(BrokerClientError::ReparsePoint(
                    "Remap source path contains a reparse point.".to_owned(),
                ));
            }
            args.push("install".to_owned());
            args.push("--data-root".to_owned());
            args.push(normalize_lexical(data_root).to_string_lossy().into_owned());
            args.push("--source".to_owned());
            args.push(normalize_lexical(source).to_string_lossy().into_owned());
        } else {
            args.push("uninstall".to_owned());
            args.push("--data-root".to_owned());
            args.push(normalize_lexical(data_root).to_string_lossy().into_owned());
        }

        let broker = self.verify_environment()?;
        let spec = BrokerLaunchSpec {
            working_dir: broker
                .path
                .parent()
                .ok_or_else(|| {
                    BrokerClientError::UntrustedBroker("Broker binary has no parent dir.".to_owned())
                })?
                .to_path_buf(),
            executable: broker.path,
            args,
            timeout: self.policy.request_timeout,
        };
        let scope = if source_opt.is_some() {
            "install-task"
        } else {
            "uninstall-task"
        };
        self.audit_event("ime-manager", action_id, "", scope, reason, "launched", "");

        let outcome = match self.launcher.launch_elevated_gui(&spec, cancel) {
            Ok(0) => Ok(()),
            Ok(code) => Err(BrokerClientError::BrokerRejected {
                exit_code: code,
                message: "Elevated broker rejected input-remap registration.".to_owned(),
            }),
            Err(err) => Err(err.into()),
        };
        self.record_generic_outcome("ime-manager", action_id, "", scope, reason, &outcome);
        outcome
    }

    /// Launches a bounded read-only PID 4 `File` handle sampling diagnostic with the current process token.
    pub fn execute_file_handle_diagnostic(
        &self,
        request: &FileHandleDiagnosticRequest,
        cancel: Option<&AtomicBool>,
    ) -> Result<ElevatedFileHandleDiagnosticResult, BrokerClientError> {
        if request.file_type_index == 0
            || request.expected_file_handles == 0
            || request.expected_file_handles > 50_000_000
            || !(1..=512).contains(&request.maximum_samples)
        {
            return Err(BrokerClientError::InvalidRequest(
                "File handle diagnostic bounds are invalid.".to_owned(),
            ));
        }

        let broker = self.verify_environment()?;
        let req_dir =
            self.prepare_request_dir(Some(Path::new("local-lag-cleaner")), broker.caller_sid.as_deref())?;
        let token = random_hex_token(16).map_err(|e| BrokerClientError::Io(e.to_string()))?;
        let req_path = req_dir.join(format!("{token}.json"));
        let res_path = req_dir.join(format!("{token}.result.json"));
        let now = self.clock.now_utc();
        let ttl = self.policy.request_ttl_secs.clamp(1, 300);
        let expires = now
            .checked_add_seconds(ttl)
            .ok_or_else(|| BrokerClientError::InvalidRequest("timestamp overflow".to_owned()))?;

        let payload = json!({
            "schemaVersion": 1,
            "token": token,
            "moduleId": "local-lag-cleaner",
            "action": "system-file-handle-path-sample",
            "createdAt": now.to_rfc3339(),
            "expiresAt": expires.to_rfc3339(),
            "fileTypeIndex": request.file_type_index,
            "expectedFileHandles": request.expected_file_handles,
            "maximumSamples": request.maximum_samples,
            "broker": {
                "path": broker.path.to_string_lossy(),
                "sha256": broker.sha256,
            }
        });
        let bytes =
            serde_json::to_vec_pretty(&payload).map_err(|e| BrokerClientError::Io(e.to_string()))?;
        if bytes.len() as u64 > MAX_HANDLE_DIAG_REQUEST_BYTES {
            return Err(BrokerClientError::InvalidRequest(
                "Diagnostic request exceeded 64 KiB safety limit.".to_owned(),
            ));
        }
        let digest = sha256_bytes(&bytes);
        write_new_file_synced(&req_path, &bytes).map_err(|e| BrokerClientError::Io(e.to_string()))?;
        if let Some(ref sid) = broker.caller_sid {
            self.identity
                .set_file_owner_sid(&req_path, sid)
                .map_err(BrokerClientError::IdentityMismatch)?;
        }

        let spec = BrokerLaunchSpec {
            working_dir: broker
                .path
                .parent()
                .ok_or_else(|| {
                    BrokerClientError::UntrustedBroker("Broker binary has no parent dir.".to_owned())
                })?
                .to_path_buf(),
            executable: broker.path,
            args: vec![
                "diagnostics".to_owned(),
                "file-handles".to_owned(),
                "--request-file".to_owned(),
                req_path.to_string_lossy().into_owned(),
                "--token".to_owned(),
                token.clone(),
                "--digest".to_owned(),
                digest.clone(),
                "--broker-sha256".to_owned(),
                broker.sha256,
            ],
            timeout: self.policy.request_timeout,
        };

        self.audit_event(
            "local-lag-cleaner",
            "system-file-handle-path-sample",
            &token,
            "pid4-file-handles",
            &request.reason,
            "launched",
            "",
        );

        let outcome = (|| -> Result<ElevatedFileHandleDiagnosticResult, BrokerClientError> {
            let exit_code = self.launcher.launch_elevated_gui(&spec, cancel)?;
            if exit_code != 0 {
                return Err(BrokerClientError::BrokerRejected {
                    exit_code,
                    message: "Elevated broker rejected diagnostic.".to_owned(),
                });
            }
            let _ = poll_authenticated_result_json(
                &res_path,
                &token,
                &digest,
                MAX_HANDLE_DIAG_RESULT_BYTES,
                12,
                self.policy.max_poll_duration,
                self.policy.poll_interval,
                self.policy.reparse_stop_root.as_deref(),
                cancel,
                broker.caller_sid.as_deref(),
                self.identity.as_ref(),
            )?;
            ElevatedFileHandleDiagnosticClient::validate_and_read_result(&res_path, &token, &digest)
                .map_err(BrokerClientError::InvalidResult)
        })();

        try_delete_file(&req_path);
        try_delete_file(&res_path);
        self.record_generic_outcome(
            "local-lag-cleaner",
            "system-file-handle-path-sample",
            &token,
            "pid4-file-handles",
            &request.reason,
            &outcome,
        );
        outcome
    }

    fn record_generic_outcome<T>(
        &self,
        module_id: &str,
        action_id: &str,
        token: &str,
        scope: &str,
        reason: &str,
        outcome: &Result<T, BrokerClientError>,
    ) {
        match outcome {
            Ok(_) => self.audit_event(module_id, action_id, token, scope, reason, "succeeded", ""),
            Err(BrokerClientError::UacCancelled) => {
                self.audit_event(module_id, action_id, token, scope, reason, "uac-cancelled", "")
            }
            Err(BrokerClientError::Cancelled) => {
                self.audit_event(module_id, action_id, token, scope, reason, "cancelled", "")
            }
            Err(BrokerClientError::TimedOut) => {
                self.audit_event(module_id, action_id, token, scope, reason, "timed-out", "")
            }
            Err(err) => self.audit_event(
                module_id,
                action_id,
                token,
                scope,
                reason,
                "failed",
                &err.to_string(),
            ),
        }
    }
}

fn require_non_empty(value: &str, field: &str) -> Result<(), BrokerClientError> {
    if value.trim().is_empty() || value.len() > 32768 || value.contains('\0') {
        return Err(BrokerClientError::InvalidRequest(format!(
            "{field} is invalid."
        )));
    }
    Ok(())
}

fn read_bounded_regular_file(path: &Path, max_bytes: u64) -> Result<Vec<u8>, BrokerClientError> {
    let mut file = File::open(path).map_err(|e| BrokerClientError::Io(e.to_string()))?;
    let meta = file.metadata().map_err(|e| BrokerClientError::Io(e.to_string()))?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > max_bytes {
        return Err(BrokerClientError::InvalidResult(
            "File size is outside safety bounds.".to_owned(),
        ));
    }
    let mut buf = Vec::with_capacity(meta.len() as usize);
    (&mut file)
        .take(max_bytes + 1)
        .read_to_end(&mut buf)
        .map_err(|e| BrokerClientError::Io(e.to_string()))?;
    if buf.is_empty() || buf.len() as u64 > max_bytes {
        return Err(BrokerClientError::InvalidResult(
            "File size is outside safety bounds.".to_owned(),
        ));
    }
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(label: &str) -> Self {
            let ts = Timestamp::now_utc();
            let dir = std::env::temp_dir().join(format!(
                "mpt-broker-client-{label}-{}-{}-{}",
                std::process::id(),
                ts.unix_secs(),
                ts.nanos()
            ));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn make_pe_bytes(subsystem: u16) -> Vec<u8> {
        let mut buf = vec![0u8; 256];
        buf[0..2].copy_from_slice(b"MZ");
        buf[0x3C..0x40].copy_from_slice(&(0x80u32).to_le_bytes());
        buf[0x80..0x84].copy_from_slice(b"PE\0\0");
        // PE32+ optional header magic (0x020B) at offset 0x98; Subsystem at +68 (0xDC).
        buf[0x98..0x9A].copy_from_slice(&(0x020Bu16).to_le_bytes());
        buf[0xDC..0xDE].copy_from_slice(&subsystem.to_le_bytes());
        buf
    }

    struct FixedClock(Timestamp);

    impl BrokerClock for FixedClock {
        fn now_utc(&self) -> Timestamp {
            self.0
        }
    }

    struct NoopIdentity;

    impl BrokerIdentityProvider for NoopIdentity {
        fn current_user_sid(&self) -> Result<String, String> {
            Err("unused in test".to_owned())
        }

        fn protect_request_dir(&self, _dir: &Path, _caller_sid: &str) -> Result<(), String> {
            Err("unused in test".to_owned())
        }

        fn set_file_owner_sid(&self, _path: &Path, _caller_sid: &str) -> Result<(), String> {
            Err("unused in test".to_owned())
        }

        fn verify_file_owner(&self, _path: &Path, _expected_sid: &str) -> Result<(), String> {
            Err("unused in test".to_owned())
        }
    }

    struct InaccessibleDiagMockLauncher {
        captured: Mutex<Option<BrokerLaunchSpec>>,
        captured_at: String,
    }

    impl BrokerLauncher for InaccessibleDiagMockLauncher {
        fn launch_elevated_gui(
            &self,
            spec: &BrokerLaunchSpec,
            _cancel: Option<&AtomicBool>,
        ) -> Result<i32, BrokerLaunchError> {
            *self.captured.lock().unwrap() = Some(spec.clone());
            let arg_value = |flag: &str| -> String {
                let idx = spec
                    .args
                    .iter()
                    .position(|a| a == flag)
                    .expect("missing flag");
                spec.args[idx + 1].clone()
            };
            let req_path = PathBuf::from(arg_value("--request-file"));
            let token = arg_value("--token");
            let digest = arg_value("--digest");
            let res_path = req_path.with_file_name(format!("{token}.result.json"));
            let payload = json!({
                "schemaVersion": 1,
                "token": token,
                "requestDigest": digest,
                "capturedAtUtc": self.captured_at,
                "totalFileHandles": 0,
                "requestedSamples": 0,
                "attemptedSamples": 0,
                "duplicatedSamples": 0,
                "resolvedPathSamples": 0,
                "debugPrivilegeEnabled": false,
                "requiresKernelDriver": false,
                "nativeErrorCode": 5,
                "summary": "Protected diagnostic is inaccessible under the current token.",
                "pathGroups": [],
                "filterInstances": []
            });
            fs::write(&res_path, serde_json::to_vec(&payload).unwrap()).unwrap();
            Ok(0)
        }
    }

    #[test]
    fn broker_daily_launch_uses_current_token() {
        let win_src = include_str!("win_native.rs");
        assert!(!win_src.contains("ShellExecuteExW"));
        assert!(!win_src.contains("SHELLEXECUTEINFOW"));
        assert!(!win_src.contains("to_wide(\"runas\")"));
        assert!(!win_src.contains("SW_HIDE"));
        assert!(win_src.contains("std::process::Command::new"));
        assert!(win_src.contains("0x0800_0000"));
        assert!(win_src.contains("current_dir(verified_parent)"));

        let client_prod = include_str!("client.rs")
            .split("#[cfg(test)]")
            .next()
            .expect("client production source");
        assert!(!client_prod.contains("ShellExecuteExW"));
        assert!(!client_prod.contains("\"runas\""));
        assert!(!client_prod.contains("SW_HIDE"));
        assert!(!client_prod.contains("with UAC approval"));
        assert!(!client_prod.contains("via UAC"));

        let fh_src = include_str!("file_handles.rs");
        assert!(!fh_src.contains("ShellExecuteExW"));
        assert!(!fh_src.contains("(`runas`)"));

        let temp = TempDirGuard::new("current-token");
        let broker_dir = temp.0.join("Broker");
        fs::create_dir_all(&broker_dir).unwrap();

        let broker_exe = broker_dir.join(crate::protected::RUST_BROKER_FILE_NAME);
        fs::write(&broker_exe, make_pe_bytes(2)).unwrap();

        #[cfg(windows)]
        {
            use std::ffi::OsStr;

            let other_dir = temp.0.join("Other");
            fs::create_dir_all(&other_dir).unwrap();

            let args = vec!["diagnostics".to_owned(), "file-handles".to_owned()];
            let (norm_exe, verified_parent) =
                crate::win_native::validate_same_token_broker_launch(&broker_exe, &args, None)
                    .expect("valid GUI mpt-broker.exe must be accepted");
            assert!(paths_equal(&norm_exe, &broker_exe));
            assert!(paths_equal(&verified_parent, &broker_dir));

            let (norm_exe2, verified_parent2) =
                crate::win_native::validate_same_token_broker_launch(
                    &broker_exe,
                    &args,
                    Some(&broker_dir),
                )
                .expect("exact verified parent working_dir must be accepted");
            assert!(paths_equal(&norm_exe2, &broker_exe));
            assert!(paths_equal(&verified_parent2, &broker_dir));

            assert!(
                crate::win_native::validate_same_token_broker_launch(
                    &broker_exe,
                    &args,
                    Some(&other_dir),
                )
                .is_err(),
                "mismatched working_dir must be rejected"
            );

            let legacy_exe = broker_dir.join(crate::protected::LEGACY_BROKER_FILE_NAME);
            fs::write(&legacy_exe, make_pe_bytes(2)).unwrap();
            assert!(
                crate::win_native::validate_same_token_broker_launch(&legacy_exe, &args, None)
                    .is_err(),
                "non-fixed executable name must be rejected"
            );

            let console_dir = temp.0.join("Console");
            fs::create_dir_all(&console_dir).unwrap();
            let console_exe = console_dir.join(crate::protected::RUST_BROKER_FILE_NAME);
            fs::write(&console_exe, make_pe_bytes(3)).unwrap();
            assert!(
                crate::win_native::validate_same_token_broker_launch(&console_exe, &args, None)
                    .is_err(),
                "console subsystem PE must be rejected"
            );

            let cmd = crate::win_native::build_same_token_broker_command(
                &norm_exe,
                &args,
                &verified_parent,
            );
            assert_eq!(cmd.get_program(), norm_exe.as_os_str());
            assert_eq!(cmd.get_current_dir(), Some(verified_parent.as_path()));
            assert_eq!(
                cmd.get_args().collect::<Vec<_>>(),
                vec![OsStr::new("diagnostics"), OsStr::new("file-handles")]
            );

            let launcher = WindowsShellExecuteLauncher;
            let cancel_now = AtomicBool::new(true);
            let spec = BrokerLaunchSpec {
                executable: broker_exe.clone(),
                args,
                working_dir: broker_dir.clone(),
                timeout: Duration::from_secs(5),
            };
            assert_eq!(
                launcher.launch_elevated_gui(&spec, Some(&cancel_now)),
                Err(BrokerLaunchError::Cancelled)
            );
            let zero_spec = BrokerLaunchSpec {
                timeout: Duration::ZERO,
                ..spec
            };
            assert_eq!(
                launcher.launch_elevated_gui(&zero_spec, None),
                Err(BrokerLaunchError::TimedOut)
            );
        }

        // Preserve mock semantics and verify inaccessible protected diagnostic result contract.
        let fixed_now = Timestamp::parse_rfc3339("2026-12-26T12:00:00Z").unwrap();
        let audit_path = temp.0.join("audit").join("broker-audit.jsonl");
        let audit = AuditLog::new(&audit_path, None).unwrap();
        let launcher = Arc::new(InaccessibleDiagMockLauncher {
            captured: Mutex::new(None),
            captured_at: fixed_now.to_rfc3339(),
        });
        let policy = BrokerPolicy {
            require_windows: false,
            require_gui_pe: true,
            require_trusted_location: false,
            require_user_identity: false,
            reparse_stop_root: Some(temp.0.clone()),
            ..BrokerPolicy::default()
        };
        let client = BrokerClient::new(
            broker_exe.clone(),
            temp.0.join("requests"),
            &audit,
            policy,
            launcher.clone(),
            Arc::new(NoopIdentity),
            Arc::new(FixedClock(fixed_now)),
        );
        let result = client
            .execute_file_handle_diagnostic(
                &FileHandleDiagnosticRequest {
                    file_type_index: 37,
                    expected_file_handles: 1000,
                    maximum_samples: 16,
                    reason: "same-token diagnostic test".to_owned(),
                },
                None,
            )
            .expect("inaccessible protected diagnostic should return operational result");
        assert!(result.attribution.requires_administrator);
        assert!(!result.attribution.requires_kernel_driver);
        assert_eq!(result.attribution.native_error_code, 5);
        assert_eq!(result.attribution.attempted_samples, 0);

        let captured = launcher
            .captured
            .lock()
            .unwrap()
            .clone()
            .expect("mock launcher must have been invoked");
        assert!(paths_equal(&captured.executable, &broker_exe));
        assert!(paths_equal(&captured.working_dir, &broker_dir));
        assert_eq!(captured.args[0], "diagnostics");
        assert_eq!(captured.args[1], "file-handles");

        // Ensure inconsistent non-access-denied zero counts stay rejected.
        let token = "0123456789abcdef0123456789abcdef";
        let digest = "a".repeat(64);
        let bad_result = temp.0.join("bad.result.json");
        let bad_payload = json!({
            "schemaVersion": 1,
            "token": token,
            "requestDigest": digest,
            "capturedAtUtc": fixed_now.to_rfc3339(),
            "totalFileHandles": 0,
            "requestedSamples": 0,
            "attemptedSamples": 0,
            "duplicatedSamples": 0,
            "resolvedPathSamples": 0,
            "debugPrivilegeEnabled": false,
            "requiresKernelDriver": false,
            "nativeErrorCode": 0,
            "summary": "inconsistent zero counts",
            "pathGroups": [],
            "filterInstances": []
        });
        fs::write(&bad_result, serde_json::to_vec(&bad_payload).unwrap()).unwrap();
        let err = ElevatedFileHandleDiagnosticClient::validate_and_read_result(
            &bad_result,
            token,
            &digest,
        )
        .expect_err("zero total handles without access-denied code must remain rejected");
        assert!(err.contains("inconsistent"), "unexpected error: {err}");
    }
}
