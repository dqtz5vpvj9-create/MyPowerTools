//! On-demand `mpt-broker` integration for `adb-forwarder`'s `portproxy` actions.
//!
//! Aligns wire schema, canonical pre-state hashing, lifetime bounds, digest validation,
//! broker executable identity checks, CLI arguments, and exit codes with
//! `desktop/apps/broker/src/portproxy.rs`, `brokers.rs`, `protected.rs`, `cli.rs`,
//! and `json_util.rs`.
//!
//! This module NEVER executes elevated commands or triggers UAC directly. The default
//! [`DisabledBrokerLauncher`] fails closed unless the host supplies an approved
//! [`BrokerLauncher`] implementation.

use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::net::IpAddr;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Number, Value, json};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

use crate::config::{
    ToolPaths, ensure_safe_directory_under_root, has_reparse_point_below_root,
    is_reparse_point_or_symlink, is_valid_hex_token, random_hex_token_16bytes, write_atomic_replace,
};
use crate::encoding::{fixed_hex_eq, sha256_hex, to_hex_lower};
use crate::model::{
    ERR_COMMAND_CANCELLED, ERR_RUNTIME_UNAVAILABLE, ERR_VALIDATION_FAILED, MODULE_ID,
    PortProxyPrecondition, PortProxyRuleSnapshot,
};
use crate::process::BoxFuture;
use crate::time_util::{format_unix_ms, parse_rfc3339_ms};

pub const BROKER_REQUEST_SCHEMA_VERSION: u32 = 2;
pub const MAX_BROKER_REQUEST_BYTES: usize = 64 * 1024;
pub const MAX_BROKER_RULES_PER_REQUEST: usize = 4;
pub const MAX_BROKER_JSON_DEPTH: usize = 8;
pub const BROKER_REQUEST_TTL_SECS: i64 = 300;
pub const BROKER_REQUEST_TTL_MS: i64 = BROKER_REQUEST_TTL_SECS * 1_000;
pub const BROKER_MAX_FUTURE_SKEW_SECS: i64 = 30;
pub const BROKER_MAX_AGE_SECS: i64 = 360;
pub const BROKER_REQUEST_PRUNE_AGE_MS: i64 = 10 * 60 * 1_000;

pub const RUST_BROKER_FILE_NAME: &str = "mpt-broker.exe";
pub const LEGACY_BROKER_FILE_NAME: &str = "MyPowerTools.ElevatedBroker.exe";

pub const ACTION_ENSURE: &str = "Ensure";
pub const ACTION_REMOVE: &str = "Remove";
pub const ACTION_ID_APPLY: &str = "network.portproxy.apply";
pub const ACTION_ID_REMOVE: &str = "network.portproxy.remove";

pub const BROKER_EXIT_APPLIED: i32 = 0;
pub const BROKER_EXIT_NOOP: i32 = 10;
pub const BROKER_EXIT_EXECUTION_FAILED: i32 = 1;
pub const BROKER_EXIT_INVALID_REQUEST: i32 = 2;
pub const BROKER_EXIT_CONFLICT_OR_DRIFT: i32 = 3;
pub const BROKER_EXIT_UNTRUSTED_OR_UNSUPPORTED: i32 = 4;

pub const BROKER_EXPECTED_ROOT_KEYS: &[&str] = &[
    "schemaVersion",
    "token",
    "moduleId",
    "createdAt",
    "expiresAt",
    "action",
    "rules",
    "preconditions",
    "preStateSha256",
    "broker",
];

const BROKER_EXPECTED_IDENTITY_KEYS: &[&str] = &["path", "sha256"];
const BROKER_EXPECTED_RULE_KEYS: &[&str] = &[
    "listenAddress",
    "listenPort",
    "connectAddress",
    "connectPort",
];
const BROKER_EXPECTED_PRECONDITION_KEYS: &[&str] = &[
    "listenAddress",
    "listenPort",
    "exists",
    "connectAddress",
    "connectPort",
];

/// Read-only availability report for the elevated `mpt-broker` executable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrokerAvailability {
    pub available: bool,
    pub message: String,
    pub executable_name: Option<String>,
    pub sha256: Option<String>,
}

/// Verified identity of a broker executable bound into a one-time approval request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrokerLaunch {
    pub executable_path: PathBuf,
    pub sha256: String,
}

impl BrokerLaunch {
    pub fn executable_name(&self) -> Option<String> {
        self.executable_path
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::to_string)
    }

    pub fn validate_identity(&self) -> Result<(), String> {
        if !self.executable_path.is_absolute() || !is_hex(&self.sha256, 64) {
            return Err("Broker identity is invalid.".to_string());
        }
        Ok(())
    }
}

/// Validated `mpt-broker` portproxy approval envelope parsed from disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedBrokerEnvelope {
    pub schema_version: u32,
    pub token: String,
    pub module_id: String,
    pub created_at: String,
    pub created_ms: i64,
    pub expires_at: String,
    pub expires_ms: i64,
    pub action: String,
    pub rules: Vec<PortProxyRuleSnapshot>,
    pub preconditions: Vec<PortProxyPrecondition>,
    pub pre_state_sha256: String,
    pub broker_path: PathBuf,
    pub broker_sha256: String,
}

/// Sidecar audit/UI metadata stored outside `<root>/broker-requests/` so the broker
/// request JSON keeps the exact 10-key schema required by `mpt-broker`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrokerRequestMetadata {
    pub action_id: String,
    pub scope: String,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_change: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rollback: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desired_mappings: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_rules: Option<Value>,
    #[serde(default)]
    pub warnings: Vec<String>,
    #[serde(default)]
    pub remaining_removals: Vec<PortProxyRuleSnapshot>,
}

/// In-memory handle for a staged one-time broker approval request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StagedBrokerApproval {
    pub token: String,
    pub request_path: PathBuf,
    pub digest_sha256: String,
    pub broker_path: PathBuf,
    pub broker_sha256: String,
    pub pre_state_sha256: String,
    pub action: String,
    pub rules: Vec<PortProxyRuleSnapshot>,
    pub created_at: String,
    pub expires_at: String,
}

/// Errors emitted by a [`BrokerLauncher`] implementation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrokerLaunchError {
    Unavailable(String),
    UacCancelled(String),
    TimedOut(String),
    Failed(String),
}

impl BrokerLaunchError {
    pub fn message(&self) -> &str {
        match self {
            Self::Unavailable(m) | Self::UacCancelled(m) | Self::TimedOut(m) | Self::Failed(m) => m,
        }
    }
}

/// Outcome of validating and optionally invoking `mpt-broker` for a staged request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrokerExecutionOutcome {
    Applied {
        exit_code: i32,
        changed: bool,
        message: String,
    },
    ApprovalRequired {
        message: String,
    },
    Failed {
        exit_code: Option<i32>,
        code: &'static str,
        message: String,
        delete_request: bool,
    },
}

/// Read-only resolver for locating and hashing the trusted `mpt-broker` binary.
pub trait BrokerLaunchResolver: Send + Sync {
    fn resolve(&self) -> Result<BrokerLaunch, String>;
}

/// Host-provided launcher for invoking `mpt-broker portproxy execute-request`.
///
/// The crate itself ships only [`DisabledBrokerLauncher`] so no direct elevation or UAC
/// ever runs from inside `adb-forwarder`.
pub trait BrokerLauncher: Send + Sync {
    fn is_enabled(&self) -> bool {
        false
    }

    fn launch<'a>(
        &'a self,
        launch: &'a BrokerLaunch,
        args: &'a [String],
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<i32, BrokerLaunchError>>;
}

/// Default fail-closed launcher that refuses to perform direct elevation.
#[derive(Debug, Default)]
pub struct DisabledBrokerLauncher;

impl BrokerLauncher for DisabledBrokerLauncher {
    fn is_enabled(&self) -> bool {
        false
    }

    fn launch<'a>(
        &'a self,
        _launch: &'a BrokerLaunch,
        _args: &'a [String],
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<i32, BrokerLaunchError>> {
        Box::pin(async {
            Err(BrokerLaunchError::Unavailable(
                "本模块不会直接提权执行系统命令，请由宿主通过 mpt-broker 发起审批执行。".to_string(),
            ))
        })
    }
}

/// Default read-only resolver mirroring `mpt-broker/src/protected.rs::resolve_broker_executable`.
/// Checks `%LOCALAPPDATA%\Programs\MyPowerTools\Broker\{mpt-broker.exe, MyPowerTools.ElevatedBroker.exe}`
/// on Windows without executing or modifying anything.
#[derive(Debug, Default)]
pub struct InstalledBrokerLaunchResolver;

impl BrokerLaunchResolver for InstalledBrokerLaunchResolver {
    fn resolve(&self) -> Result<BrokerLaunch, String> {
        #[cfg(not(windows))]
        {
            Err("管理员 Broker 仅支持 Windows。".to_string())
        }
        #[cfg(windows)]
        {
            let local_app_data = std::env::var_os("LOCALAPPDATA")
                .map(PathBuf::from)
                .filter(|p| !p.as_os_str().is_empty())
                .ok_or_else(|| "Windows LocalAppData directory is unavailable.".to_string())?;
            let install_root = local_app_data.join("Programs").join("MyPowerTools");
            let broker_dir = install_root.join("Broker");
            for name in [RUST_BROKER_FILE_NAME, LEGACY_BROKER_FILE_NAME] {
                let candidate = broker_dir.join(name);
                if candidate.is_file() {
                    if !is_valid_user_install_broker_under(&install_root, &candidate) {
                        return Err(
                            "管理员 Broker 路径未通过安装目录与重解析点校验。".to_string(),
                        );
                    }
                    let full = normalize_lexical(&candidate);
                    let sha256 = sha256_file_hex(&full)
                        .map_err(|e| format!("无法计算管理员 Broker SHA-256：{e}"))?;
                    return Ok(BrokerLaunch {
                        executable_path: full,
                        sha256,
                    });
                }
            }
            Err(
                "管理员组件尚未安装。重新运行 MyPowerTools 安装程序后即可应用端口更改。"
                    .to_string(),
            )
        }
    }
}

/// Probes broker availability read-only without spawning processes or triggering elevation.
pub fn probe_broker_availability(resolver: &dyn BrokerLaunchResolver) -> BrokerAvailability {
    match resolver.resolve() {
        Ok(launch) => {
            if let Err(err) = launch.validate_identity() {
                return BrokerAvailability {
                    available: false,
                    message: err,
                    executable_name: None,
                    sha256: None,
                };
            }
            BrokerAvailability {
                available: true,
                message: "管理员 Broker 已安装；特权操作仅通过一次性审批请求交由宿主执行。"
                    .to_string(),
                executable_name: launch.executable_name(),
                sha256: Some(launch.sha256.to_ascii_lowercase()),
            }
        }
        Err(msg) => BrokerAvailability {
            available: false,
            message: msg,
            executable_name: None,
            sha256: None,
        },
    }
}

/// Returns `true` when `value` has exact length `expected_len` and contains only ASCII hex digits.
pub fn is_hex(value: &str, expected_len: usize) -> bool {
    value.len() == expected_len && value.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Normalizes an IP address via `std::net::IpAddr` (canonicalizing IPv6 such as
/// `0:0:0:0:0:0:0:1` to `::1`) or trims and lowercases a hostname string.
/// Matches `mpt_broker::AdbPortProxyPreState::normalize_address`.
pub fn normalize_ip_or_host(value: &str) -> String {
    let trimmed = value.trim();
    match trimmed.parse::<IpAddr>() {
        Ok(ip) => ip.to_string().to_ascii_lowercase(),
        Err(_) => trimmed.to_ascii_lowercase(),
    }
}

/// Matches `mpt_broker::brokers::is_safe_address_token`.
pub fn is_safe_address_token(value: &str) -> bool {
    let trimmed = value.trim();
    !trimmed.is_empty()
        && trimmed.len() <= 253
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b':' | b'-' | b'_'))
}

/// Returns canonical `"Ensure"` or `"Remove"`, rejecting any other value.
pub fn canonical_action(action: &str) -> Result<&'static str, String> {
    if action.eq_ignore_ascii_case(ACTION_ENSURE) {
        Ok(ACTION_ENSURE)
    } else if action.eq_ignore_ascii_case(ACTION_REMOVE) {
        Ok(ACTION_REMOVE)
    } else {
        Err("Invalid portproxy action; expected Ensure or Remove.".to_string())
    }
}

/// Maps canonical action (`Ensure` / `Remove`) to broker audit action ID.
pub fn action_id_for(action: &str) -> &'static str {
    if action.eq_ignore_ascii_case(ACTION_REMOVE) {
        ACTION_ID_REMOVE
    } else {
        ACTION_ID_APPLY
    }
}

/// Validates rule count (`1..=4`), address tokens, port range (`1..=65535`), and unique
/// normalized `(listen_address, listen_port)` listeners.
/// Matches `mpt_broker::portproxy::validate_rules` + `WindowsNetworkBroker::validate_rule`.
pub fn validate_broker_rules(rules: &[PortProxyRuleSnapshot]) -> Result<(), String> {
    if rules.is_empty() {
        return Err("At least 1 portproxy rule is required.".to_string());
    }
    if rules.len() > MAX_BROKER_RULES_PER_REQUEST {
        return Err(format!(
            "单次 Broker 审批请求最多支持 {MAX_BROKER_RULES_PER_REQUEST} 条唯一的 PortProxy 规则，请拆分后提交。"
        ));
    }
    let mut seen = HashSet::new();
    for (idx, rule) in rules.iter().enumerate() {
        if !is_safe_address_token(&rule.listen_address) {
            return Err(format!("rules[{idx}].listenAddress is invalid."));
        }
        if !is_safe_address_token(&rule.connect_address) {
            return Err(format!("rules[{idx}].connectAddress is invalid."));
        }
        if rule.listen_port == 0 || rule.connect_port == 0 {
            return Err(format!(
                "rules[{idx}] ports must be between 1 and 65535."
            ));
        }
        let key = (
            normalize_ip_or_host(&rule.listen_address),
            rule.listen_port,
        );
        if !seen.insert(key) {
            return Err(
                "Each approval request must target a unique listen address and port.".to_string(),
            );
        }
    }
    Ok(())
}

/// Captures canonical preconditions matching `mpt_broker::AdbPortProxyPreState::capture`.
pub fn capture_preconditions(
    requested_rules: &[PortProxyRuleSnapshot],
    current_rules: &[PortProxyRuleSnapshot],
) -> Result<Vec<PortProxyPrecondition>, String> {
    let mut listeners: Vec<(String, u16)> = Vec::with_capacity(requested_rules.len());
    let mut seen = HashSet::new();
    for rule in requested_rules {
        let key = (
            normalize_ip_or_host(&rule.listen_address),
            rule.listen_port,
        );
        if !seen.insert(key.clone()) {
            return Err(
                "Each approval request must target a unique listen address and port.".to_string(),
            );
        }
        listeners.push(key);
    }
    listeners.sort();

    let mut result = Vec::with_capacity(listeners.len());
    for (addr, port) in listeners {
        let matches: Vec<&PortProxyRuleSnapshot> = current_rules
            .iter()
            .filter(|rule| {
                normalize_ip_or_host(&rule.listen_address) == addr && rule.listen_port == port
            })
            .collect();
        if matches.len() > 1 {
            return Err(format!(
                "Portproxy returned duplicate rules for {addr}:{port}."
            ));
        }
        if let Some(m) = matches.first() {
            result.push(PortProxyPrecondition {
                listen_address: addr,
                listen_port: port,
                exists: true,
                connect_address: normalize_ip_or_host(&m.connect_address),
                connect_port: m.connect_port,
            });
        } else {
            result.push(PortProxyPrecondition {
                listen_address: addr,
                listen_port: port,
                exists: false,
                connect_address: String::new(),
                connect_port: 0,
            });
        }
    }
    Ok(result)
}

/// Computes the exact SHA-256 pre-state digest matching `mpt_broker::AdbPortProxyPreState::hash`.
pub fn hash_preconditions(preconditions: &[PortProxyPrecondition]) -> String {
    let mut sorted: Vec<(&PortProxyPrecondition, String)> = preconditions
        .iter()
        .map(|p| (p, normalize_ip_or_host(&p.listen_address)))
        .collect();
    sorted.sort_by(|a, b| {
        a.1.cmp(&b.1)
            .then_with(|| a.0.listen_port.cmp(&b.0.listen_port))
    });

    let mut canonical = String::new();
    for (item, norm_listen) in sorted {
        let exists_char = if item.exists { '1' } else { '0' };
        let norm_connect = if item.exists {
            normalize_ip_or_host(&item.connect_address)
        } else {
            String::new()
        };
        let connect_port = if item.exists { item.connect_port } else { 0 };
        canonical.push_str(&format!(
            "{norm_listen}|{}|{exists_char}|{norm_connect}|{connect_port}\n",
            item.listen_port
        ));
    }
    sha256_hex(canonical.as_bytes())
}

/// Matches `mpt_broker::time_util::validate_request_lifetime` with `(30, Some(360), 300)`.
pub fn validate_request_lifetime_ms(created_ms: i64, expires_ms: i64, now_ms: i64) -> bool {
    let Some(future_limit) = now_ms.checked_add(BROKER_MAX_FUTURE_SKEW_SECS * 1_000) else {
        return false;
    };
    if created_ms > future_limit {
        return false;
    }
    let Some(min_created) = now_ms.checked_sub(BROKER_MAX_AGE_SECS * 1_000) else {
        return false;
    };
    if created_ms < min_created {
        return false;
    }
    if expires_ms <= now_ms || expires_ms <= created_ms {
        return false;
    }
    let Some(lifetime_ms) = expires_ms.checked_sub(created_ms) else {
        return false;
    };
    lifetime_ms > 0 && lifetime_ms <= BROKER_REQUEST_TTL_MS
}

/// Builds the exact 10-key `mpt-broker` request JSON string and enforces the 64 KiB cap.
pub fn build_request_payload(
    token: &str,
    action: &str,
    rules: &[PortProxyRuleSnapshot],
    preconditions: &[PortProxyPrecondition],
    pre_state_sha256: &str,
    broker: &BrokerLaunch,
    created_at: &str,
    expires_at: &str,
) -> Result<String, String> {
    if !is_valid_hex_token(token) {
        return Err("Invalid broker request token.".to_string());
    }
    let canonical = canonical_action(action)?;
    validate_broker_rules(rules)?;
    broker.validate_identity()?;
    if preconditions.len() != rules.len() || !is_hex(pre_state_sha256, 64) {
        return Err("Preconditions or preStateSha256 are invalid.".to_string());
    }
    let computed_hash = hash_preconditions(preconditions);
    if !fixed_hex_eq(&computed_hash, pre_state_sha256) {
        return Err("preStateSha256 does not match preconditions.".to_string());
    }

    let rules_json: Vec<Value> = rules
        .iter()
        .map(|r| {
            json!({
                "listenAddress": r.listen_address.trim(),
                "listenPort": r.listen_port,
                "connectAddress": r.connect_address.trim(),
                "connectPort": r.connect_port,
            })
        })
        .collect();
    let preconditions_json: Vec<Value> = preconditions
        .iter()
        .map(|p| {
            json!({
                "listenAddress": p.listen_address,
                "listenPort": p.listen_port,
                "exists": p.exists,
                "connectAddress": p.connect_address,
                "connectPort": p.connect_port,
            })
        })
        .collect();
    let payload = json!({
        "schemaVersion": BROKER_REQUEST_SCHEMA_VERSION,
        "token": token.to_ascii_lowercase(),
        "moduleId": MODULE_ID,
        "createdAt": created_at,
        "expiresAt": expires_at,
        "action": canonical,
        "rules": rules_json,
        "preconditions": preconditions_json,
        "preStateSha256": pre_state_sha256.to_ascii_lowercase(),
        "broker": {
            "path": broker.executable_path.to_string_lossy(),
            "sha256": broker.sha256.to_ascii_lowercase(),
        },
    });
    let content = serde_json::to_string_pretty(&payload)
        .map_err(|e| format!("Failed to serialize broker request: {e}"))?;
    if content.len() > MAX_BROKER_REQUEST_BYTES {
        return Err("Approval request exceeds the 64 KiB safety limit.".to_string());
    }
    Ok(content)
}

/// Builds the exact compatibility CLI arguments expected by `mpt-broker`.
pub fn build_execute_request_args(staged: &StagedBrokerApproval) -> Vec<String> {
    vec![
        "portproxy".to_string(),
        "execute-request".to_string(),
        "--request-file".to_string(),
        staged.request_path.to_string_lossy().into_owned(),
        "--token".to_string(),
        staged.token.clone(),
        "--digest".to_string(),
        staged.digest_sha256.clone(),
        "--broker-sha256".to_string(),
        staged.broker_sha256.clone(),
    ]
}

/// Strictly validates a raw `mpt-broker` request file against all `AdbPortProxyApprovalExecutor`
/// rules (size cap, strict JSON without duplicate keys/trailing commas/excess depth, exact 10
/// root keys, exact sub-object keys, rule bounds, canonical pre-state hash, and lifetime).
pub fn validate_broker_request_bytes(
    content_bytes: &[u8],
    expected_token: &str,
    now_ms: i64,
    check_lifetime: bool,
) -> Result<ValidatedBrokerEnvelope, String> {
    if content_bytes.is_empty() || content_bytes.len() > MAX_BROKER_REQUEST_BYTES {
        return Err("Approval request exceeds the 64 KiB safety limit.".to_string());
    }
    let text = std::str::from_utf8(content_bytes)
        .map_err(|_| "Approval request is not valid UTF-8.".to_string())?;
    let stripped = text.strip_prefix('\u{feff}').unwrap_or(text);
    let root = parse_strict_object(stripped, MAX_BROKER_JSON_DEPTH)?;
    if !has_exact_keys(&root, BROKER_EXPECTED_ROOT_KEYS) {
        return Err(
            "Approval request does not match the exact mpt-broker v2 schema keys.".to_string(),
        );
    }

    if root.get("schemaVersion").and_then(Value::as_u64)
        != Some(u64::from(BROKER_REQUEST_SCHEMA_VERSION))
    {
        return Err("Approval request schemaVersion must be 2.".to_string());
    }
    let token = root
        .get("token")
        .and_then(Value::as_str)
        .ok_or_else(|| "Approval request token is missing.".to_string())?;
    if !is_valid_hex_token(token) || !fixed_hex_eq(token, expected_token) {
        return Err("Approval request token does not match file name.".to_string());
    }
    if root.get("moduleId").and_then(Value::as_str) != Some(MODULE_ID) {
        return Err("Approval request moduleId must be 'adb-forwarder'.".to_string());
    }

    let created_at = root
        .get("createdAt")
        .and_then(Value::as_str)
        .ok_or_else(|| "Approval request createdAt is missing.".to_string())?
        .to_string();
    let expires_at = root
        .get("expiresAt")
        .and_then(Value::as_str)
        .ok_or_else(|| "Approval request expiresAt is missing.".to_string())?
        .to_string();
    let created_ms = parse_rfc3339_ms(&created_at)
        .ok_or_else(|| "Approval request createdAt is not valid RFC 3339.".to_string())?;
    let expires_ms = parse_rfc3339_ms(&expires_at)
        .ok_or_else(|| "Approval request expiresAt is not valid RFC 3339.".to_string())?;
    if check_lifetime && !validate_request_lifetime_ms(created_ms, expires_ms, now_ms) {
        return Err("Approval request has expired or has an invalid lifetime.".to_string());
    }

    let action = canonical_action(
        root.get("action")
            .and_then(Value::as_str)
            .ok_or_else(|| "Approval request action is missing.".to_string())?,
    )?
    .to_string();

    let rules = parse_strict_rules(root.get("rules"))?;
    validate_broker_rules(&rules)?;
    let preconditions = parse_strict_preconditions(root.get("preconditions"))?;
    if preconditions.len() != rules.len() {
        return Err("Approval request preconditions count must match rules count.".to_string());
    }
    let expected_pre_hash = root
        .get("preStateSha256")
        .and_then(Value::as_str)
        .ok_or_else(|| "Approval request preStateSha256 is missing.".to_string())?;
    if !is_hex(expected_pre_hash, 64)
        || !fixed_hex_eq(&hash_preconditions(&preconditions), expected_pre_hash)
    {
        return Err("Approval request preStateSha256 does not match preconditions.".to_string());
    }

    let broker_obj = root
        .get("broker")
        .and_then(Value::as_object)
        .ok_or_else(|| "Approval request broker identity is missing.".to_string())?;
    if !has_exact_keys(broker_obj, BROKER_EXPECTED_IDENTITY_KEYS) {
        return Err("Approval request broker object must contain only path and sha256.".to_string());
    }
    let broker_path_str = broker_obj
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| "Approval request broker.path is missing.".to_string())?;
    let broker_sha256 = broker_obj
        .get("sha256")
        .and_then(Value::as_str)
        .ok_or_else(|| "Approval request broker.sha256 is missing.".to_string())?;
    let broker_path = PathBuf::from(broker_path_str);
    if !broker_path.is_absolute() || !is_hex(broker_sha256, 64) {
        return Err("Approval request broker identity is invalid.".to_string());
    }

    Ok(ValidatedBrokerEnvelope {
        schema_version: BROKER_REQUEST_SCHEMA_VERSION,
        token: token.to_ascii_lowercase(),
        module_id: MODULE_ID.to_string(),
        created_at,
        created_ms,
        expires_at,
        expires_ms,
        action,
        rules,
        preconditions,
        pre_state_sha256: expected_pre_hash.to_ascii_lowercase(),
        broker_path,
        broker_sha256: broker_sha256.to_ascii_lowercase(),
    })
}

/// Re-verifies a staged approval against disk contents, reparse-point safety, expiration,
/// and current broker binary identity before producing CLI arguments for `mpt-broker`.
pub fn verify_staged_before_launch(
    root: &Path,
    staged: &StagedBrokerApproval,
    current_broker: &BrokerLaunch,
    now_ms: i64,
) -> Result<Vec<String>, String> {
    current_broker.validate_identity()?;
    if !is_valid_hex_token(&staged.token) {
        return Err("Staged approval token is invalid.".to_string());
    }
    let expires_ms = parse_rfc3339_ms(&staged.expires_at)
        .ok_or_else(|| "Staged approval expiration timestamp is invalid.".to_string())?;
    if now_ms >= expires_ms {
        return Err("一次性管理员审批已过期，请重新发起。".to_string());
    }
    if !paths_equal(&staged.broker_path, &current_broker.executable_path)
        || !fixed_hex_eq(&staged.broker_sha256, &current_broker.sha256)
    {
        return Err("管理员 Broker 在审批后发生变化，原审批已作废。".to_string());
    }
    if !staged.request_path.is_absolute() {
        return Err("Staged approval request path must be absolute.".to_string());
    }
    let expected_path = normalize_lexical(
        &root
            .join("broker-requests")
            .join(format!("{}.json", staged.token.to_ascii_lowercase())),
    );
    if !paths_equal(&staged.request_path, &expected_path) {
        return Err("Staged approval request path does not match broker-requests layout.".to_string());
    }
    if has_reparse_point_below_root(root, &staged.request_path)
        || is_reparse_point_or_symlink(&staged.request_path)
    {
        return Err("管理员审批文件包含重解析点或符号链接，已拒绝执行。".to_string());
    }

    let bytes = read_bounded_request_file(&staged.request_path)
        .map_err(|_| "一次性审批文件无法安全读取。".to_string())?;
    let actual_digest = sha256_hex(&bytes);
    if !fixed_hex_eq(&actual_digest, &staged.digest_sha256) {
        return Err("一次性审批文件在确认后发生变化，已拒绝执行。".to_string());
    }

    let env = validate_broker_request_bytes(&bytes, &staged.token, now_ms, true)?;
    if !paths_equal(&env.broker_path, &current_broker.executable_path)
        || !fixed_hex_eq(&env.broker_sha256, &current_broker.sha256)
    {
        return Err("审批文件中的 Broker 身份与当前安装不一致。".to_string());
    }

    Ok(build_execute_request_args(staged))
}

/// Maps `mpt-broker` exit codes (`0`, `10`, `1`, `2`, `3`, `4`) into structured outcomes.
pub fn map_broker_exit_code(exit_code: i32, token: &str) -> BrokerExecutionOutcome {
    let short_tok = token.get(..8).unwrap_or(token);
    match exit_code {
        BROKER_EXIT_APPLIED => BrokerExecutionOutcome::Applied {
            exit_code,
            changed: true,
            message: format!("管理员 Broker 已执行并记录审批 {short_tok}。"),
        },
        BROKER_EXIT_NOOP => BrokerExecutionOutcome::Applied {
            exit_code,
            changed: false,
            message: format!("审批 {short_tok} 已验证；目标规则由外部提前满足，未取得所有权。"),
        },
        BROKER_EXIT_INVALID_REQUEST => BrokerExecutionOutcome::Failed {
            exit_code: Some(exit_code),
            code: ERR_VALIDATION_FAILED,
            message: format!("管理员 Broker 拒绝了无效或已过期的审批请求（退出码 {exit_code}）。"),
            delete_request: true,
        },
        BROKER_EXIT_CONFLICT_OR_DRIFT => BrokerExecutionOutcome::Failed {
            exit_code: Some(exit_code),
            code: ERR_VALIDATION_FAILED,
            message: format!(
                "管理员 Broker 检测到规则冲突、预状态漂移或并发占用（退出码 {exit_code}）。"
            ),
            delete_request: true,
        },
        BROKER_EXIT_UNTRUSTED_OR_UNSUPPORTED => BrokerExecutionOutcome::Failed {
            exit_code: Some(exit_code),
            code: ERR_RUNTIME_UNAVAILABLE,
            message: format!("管理员 Broker 未受信任或当前平台不支持（退出码 {exit_code}）。"),
            delete_request: true,
        },
        _ => BrokerExecutionOutcome::Failed {
            exit_code: Some(exit_code),
            code: ERR_RUNTIME_UNAVAILABLE,
            message: format!("管理员 Broker 执行失败或已回滚（退出码 {exit_code}）。"),
            delete_request: true,
        },
    }
}

/// Validates and executes a staged one-time broker approval through the host-supplied launcher.
/// Never elevates directly when `launcher.is_enabled()` is `false`.
pub async fn approve_broker_request(
    paths: &ToolPaths,
    token: &str,
    expected_digest: Option<&str>,
    resolver: &dyn BrokerLaunchResolver,
    launcher: &dyn BrokerLauncher,
    now_ms: i64,
    cancel: &CancellationToken,
) -> BrokerExecutionOutcome {
    if cancel.is_cancelled() {
        return BrokerExecutionOutcome::Failed {
            exit_code: None,
            code: ERR_COMMAND_CANCELLED,
            message: "审批执行已取消，请求仍保留。".to_string(),
            delete_request: false,
        };
    }
    if !is_valid_hex_token(token) {
        return BrokerExecutionOutcome::Failed {
            exit_code: None,
            code: ERR_VALIDATION_FAILED,
            message: "无效的审批令牌格式。".to_string(),
            delete_request: false,
        };
    }
    let normalized_token = token.to_ascii_lowercase();
    let request_path = paths
        .broker_requests_dir
        .join(format!("{normalized_token}.json"));
    if has_reparse_point_below_root(&paths.root, &paths.broker_requests_dir)
        || has_reparse_point_below_root(&paths.root, &request_path)
        || is_reparse_point_or_symlink(&request_path)
    {
        return BrokerExecutionOutcome::Failed {
            exit_code: None,
            code: ERR_VALIDATION_FAILED,
            message: "管理员审批路径包含重解析点或符号链接，已拒绝执行。".to_string(),
            delete_request: false,
        };
    }
    if !request_path.is_file() {
        return BrokerExecutionOutcome::Failed {
            exit_code: None,
            code: ERR_VALIDATION_FAILED,
            message: "未找到指定的待审批请求，可能已过期或已被消费。".to_string(),
            delete_request: false,
        };
    }

    let bytes = match read_bounded_request_file(&request_path) {
        Ok(b) => b,
        Err(err) => {
            return BrokerExecutionOutcome::Failed {
                exit_code: None,
                code: ERR_VALIDATION_FAILED,
                message: format!("无法安全读取审批文件：{err}"),
                delete_request: true,
            };
        }
    };
    let actual_digest = sha256_hex(&bytes);
    if let Some(expected) = expected_digest.filter(|s| !s.trim().is_empty()) {
        if !is_hex(expected, 64) || !fixed_hex_eq(&actual_digest, expected) {
            return BrokerExecutionOutcome::Failed {
                exit_code: None,
                code: ERR_VALIDATION_FAILED,
                message: "审批文件摘要不匹配，已拒绝执行。".to_string(),
                delete_request: false,
            };
        }
    }

    let envelope = match validate_broker_request_bytes(&bytes, &normalized_token, now_ms, true) {
        Ok(env) => env,
        Err(err) => {
            let _ = remove_request_and_meta(paths, &normalized_token);
            return BrokerExecutionOutcome::Failed {
                exit_code: None,
                code: ERR_VALIDATION_FAILED,
                message: err,
                delete_request: true,
            };
        }
    };

    let current_broker = match resolver.resolve() {
        Ok(b) => b,
        Err(err) => {
            return BrokerExecutionOutcome::Failed {
                exit_code: None,
                code: ERR_RUNTIME_UNAVAILABLE,
                message: err,
                delete_request: false,
            };
        }
    };

    let staged = StagedBrokerApproval {
        token: normalized_token.clone(),
        request_path: normalize_lexical(&request_path),
        digest_sha256: actual_digest,
        broker_path: envelope.broker_path,
        broker_sha256: envelope.broker_sha256,
        pre_state_sha256: envelope.pre_state_sha256,
        action: envelope.action,
        rules: envelope.rules,
        created_at: envelope.created_at,
        expires_at: envelope.expires_at,
    };

    let args = match verify_staged_before_launch(&paths.root, &staged, &current_broker, now_ms) {
        Ok(a) => a,
        Err(err) => {
            let _ = remove_request_and_meta(paths, &normalized_token);
            return BrokerExecutionOutcome::Failed {
                exit_code: None,
                code: ERR_VALIDATION_FAILED,
                message: err,
                delete_request: true,
            };
        }
    };

    if !launcher.is_enabled() {
        let short_tok = normalized_token.get(..8).unwrap_or(&normalized_token);
        return BrokerExecutionOutcome::ApprovalRequired {
            message: format!(
                "审批 {short_tok} 已校验就绪；当前运行时未启用直接提权，请由宿主调用 mpt-broker 执行。"
            ),
        };
    }

    if cancel.is_cancelled() {
        return BrokerExecutionOutcome::Failed {
            exit_code: None,
            code: ERR_COMMAND_CANCELLED,
            message: "审批执行已取消，请求仍保留。".to_string(),
            delete_request: false,
        };
    }

    match launcher.launch(&current_broker, &args, cancel).await {
        Ok(exit_code) => {
            let _ = remove_request_and_meta(paths, &normalized_token);
            map_broker_exit_code(exit_code, &normalized_token)
        }
        Err(BrokerLaunchError::UacCancelled(msg)) => {
            BrokerExecutionOutcome::ApprovalRequired {
                message: format!("{msg} 点击“批准并重试”可重新发起确认。"),
            }
        }
        Err(BrokerLaunchError::Unavailable(msg)) => BrokerExecutionOutcome::ApprovalRequired {
            message: msg,
        },
        Err(BrokerLaunchError::TimedOut(msg)) => {
            let _ = remove_request_and_meta(paths, &normalized_token);
            BrokerExecutionOutcome::Failed {
                exit_code: None,
                code: ERR_RUNTIME_UNAVAILABLE,
                message: msg,
                delete_request: true,
            }
        }
        Err(BrokerLaunchError::Failed(msg)) => {
            if cancel.is_cancelled() {
                BrokerExecutionOutcome::Failed {
                    exit_code: None,
                    code: ERR_COMMAND_CANCELLED,
                    message: "审批执行已取消。".to_string(),
                    delete_request: false,
                }
            } else {
                let _ = remove_request_and_meta(paths, &normalized_token);
                BrokerExecutionOutcome::Failed {
                    exit_code: None,
                    code: ERR_RUNTIME_UNAVAILABLE,
                    message: msg,
                    delete_request: true,
                }
            }
        }
    }
}

/// Removes `<root>/broker-requests/<token>.json` and its sidecar metadata file.
pub fn remove_request_and_meta(paths: &ToolPaths, token: &str) -> std::io::Result<bool> {
    if !is_valid_hex_token(token) {
        return Ok(false);
    }
    let normalized = token.to_ascii_lowercase();
    let req_path = paths.broker_requests_dir.join(format!("{normalized}.json"));
    let mut removed = false;
    if req_path.exists() && !is_reparse_point_or_symlink(&req_path) {
        fs::remove_file(&req_path)?;
        removed = true;
    }
    let meta_path = broker_meta_path(paths, &normalized);
    if meta_path.exists() && !is_reparse_point_or_symlink(&meta_path) {
        let _ = fs::remove_file(&meta_path);
    }
    Ok(removed)
}

pub fn broker_meta_dir(paths: &ToolPaths) -> PathBuf {
    paths.tool_data_dir.join("broker-meta")
}

pub fn broker_meta_path(paths: &ToolPaths, token: &str) -> PathBuf {
    broker_meta_dir(paths).join(format!("{}.json", token.to_ascii_lowercase()))
}

pub fn write_broker_metadata(
    paths: &ToolPaths,
    token: &str,
    meta: &BrokerRequestMetadata,
) -> anyhow::Result<()> {
    let dir = broker_meta_dir(paths);
    ensure_safe_directory_under_root(&paths.root, &dir)?;
    let target = broker_meta_path(paths, token);
    let bytes = serde_json::to_vec_pretty(meta)?;
    write_atomic_replace(&target, &bytes)
}

pub fn read_broker_metadata(paths: &ToolPaths, token: &str) -> Option<BrokerRequestMetadata> {
    if !is_valid_hex_token(token) {
        return None;
    }
    let path = broker_meta_path(paths, token);
    if !path.is_file()
        || has_reparse_point_below_root(&paths.root, &path)
        || is_reparse_point_or_symlink(&path)
    {
        return None;
    }
    let bytes = read_bounded_request_file(&path).ok()?;
    serde_json::from_slice::<BrokerRequestMetadata>(&bytes).ok()
}

pub fn prune_stale_broker_metadata(paths: &ToolPaths, now_ms: i64) {
    let dir = broker_meta_dir(paths);
    if !dir.exists() || has_reparse_point_below_root(&paths.root, &dir) {
        return;
    }
    let Ok(entries) = fs::read_dir(&dir) else {
        return;
    };
    let cutoff_ms = now_ms - BROKER_REQUEST_PRUNE_AGE_MS;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json")
            || is_reparse_point_or_symlink(&path)
        {
            continue;
        }
        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        let req_exists = is_valid_hex_token(stem)
            && paths
                .broker_requests_dir
                .join(format!("{}.json", stem.to_ascii_lowercase()))
                .exists();
        if !req_exists {
            let _ = fs::remove_file(&path);
            continue;
        }
        if let Ok(meta) = fs::symlink_metadata(&path) {
            if let Ok(modified) = meta.modified() {
                if crate::time_util::system_time_to_unix_ms(modified) < cutoff_ms {
                    let _ = fs::remove_file(&path);
                }
            }
        }
    }
}

/// Reads a bounded broker request file (`1..=64 KiB`). On Windows opens exclusively
/// matching `mpt_broker::portproxy::read_bounded_exclusive`.
pub fn read_bounded_request_file(path: &Path) -> std::io::Result<Vec<u8>> {
    #[cfg(windows)]
    let mut file = {
        use std::os::windows::fs::OpenOptionsExt;
        OpenOptions::new().read(true).share_mode(0).open(path)?
    };
    #[cfg(not(windows))]
    let mut file = OpenOptions::new().read(true).open(path)?;

    let len = file.metadata()?.len();
    if len == 0 || len > MAX_BROKER_REQUEST_BYTES as u64 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "request file exceeds bounded size",
        ));
    }
    let mut buf = Vec::with_capacity(len as usize);
    (&mut file)
        .take(MAX_BROKER_REQUEST_BYTES as u64 + 1)
        .read_to_end(&mut buf)?;
    if buf.is_empty() || buf.len() > MAX_BROKER_REQUEST_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "request file exceeds bounded size",
        ));
    }
    Ok(buf)
}

/// Computes lowercase SHA-256 hex digest of a file with read-only sharing on Windows.
pub fn sha256_file_hex(path: &Path) -> std::io::Result<String> {
    #[cfg(windows)]
    let mut file = {
        use std::os::windows::fs::OpenOptionsExt;
        OpenOptions::new().read(true).share_mode(0x7).open(path)?
    };
    #[cfg(not(windows))]
    let mut file = fs::File::open(path)?;

    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(to_hex_lower(&hasher.finalize()))
}

/// Validates user-install broker layout under `install_root` matching `mpt-broker/src/protected.rs`.
pub fn is_valid_user_install_broker_under(install_root: &Path, path: &Path) -> bool {
    if !path.is_absolute() || !path.is_file() {
        return false;
    }
    let full = normalize_lexical(path);
    let norm_root = normalize_lexical(install_root);
    if !is_inside_root(&norm_root, &full) || has_reparse_point_below_root(&norm_root, &full) {
        return false;
    }
    let Ok(rel) = full.strip_prefix(&norm_root) else {
        return false;
    };
    let segments: Vec<String> = rel
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    if segments.len() != 2 && segments.len() != 3 {
        return false;
    }
    let parent = &segments[segments.len() - 2];
    let file = &segments[segments.len() - 1];
    parent.eq_ignore_ascii_case("Broker")
        && (file.eq_ignore_ascii_case(LEGACY_BROKER_FILE_NAME)
            || file.eq_ignore_ascii_case(RUST_BROKER_FILE_NAME))
}

/// Lexical normalization without following symlinks.
pub fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(component.as_os_str());
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Exact normalized path equality (ASCII case-insensitive on Windows).
pub fn paths_equal(left: &Path, right: &Path) -> bool {
    let l = normalize_lexical(left).to_string_lossy().replace('/', "\\");
    let r = normalize_lexical(right)
        .to_string_lossy()
        .replace('/', "\\");
    if cfg!(windows) {
        l.eq_ignore_ascii_case(&r)
    } else {
        l == r
    }
}

/// Returns `true` if `path` is strictly inside `root` after lexical normalization.
pub fn is_inside_root(root: &Path, path: &Path) -> bool {
    let mut r_str = normalize_lexical(root).to_string_lossy().replace('/', "\\");
    let mut p_str = normalize_lexical(path).to_string_lossy().replace('/', "\\");
    while r_str.ends_with('\\') && r_str.len() > 1 {
        r_str.pop();
    }
    if cfg!(windows) {
        r_str = r_str.to_ascii_lowercase();
        p_str = p_str.to_ascii_lowercase();
    }
    if !r_str.ends_with('\\') {
        r_str.push('\\');
    }
    p_str.starts_with(&r_str)
}

/// Generates a fresh 32-char lowercase hex token + RFC 3339 `(created, expires)` pair.
pub fn new_request_window(now_ms: i64) -> (String, String, String) {
    let token = random_hex_token_16bytes();
    let created = format_unix_ms(now_ms);
    let expires = format_unix_ms(now_ms + BROKER_REQUEST_TTL_MS);
    (token, created, expires)
}

fn parse_strict_rules(value: Option<&Value>) -> Result<Vec<PortProxyRuleSnapshot>, String> {
    let arr = value
        .and_then(Value::as_array)
        .ok_or_else(|| "Approval request rules must be an array.".to_string())?;
    let mut rules = Vec::with_capacity(arr.len());
    for item in arr {
        let obj = item
            .as_object()
            .ok_or_else(|| "Each rule must be an object.".to_string())?;
        if !has_exact_keys(obj, BROKER_EXPECTED_RULE_KEYS) {
            return Err("Rule object has unexpected or missing keys.".to_string());
        }
        let listen_address = obj
            .get("listenAddress")
            .and_then(Value::as_str)
            .ok_or_else(|| "Rule listenAddress must be a string.".to_string())?
            .to_string();
        let listen_port = obj
            .get("listenPort")
            .and_then(Value::as_i64)
            .and_then(|p| u16::try_from(p).ok())
            .filter(|&p| p >= 1)
            .ok_or_else(|| "Rule listenPort must be an integer in 1..=65535.".to_string())?;
        let connect_address = obj
            .get("connectAddress")
            .and_then(Value::as_str)
            .ok_or_else(|| "Rule connectAddress must be a string.".to_string())?
            .to_string();
        let connect_port = obj
            .get("connectPort")
            .and_then(Value::as_i64)
            .and_then(|p| u16::try_from(p).ok())
            .filter(|&p| p >= 1)
            .ok_or_else(|| "Rule connectPort must be an integer in 1..=65535.".to_string())?;
        rules.push(PortProxyRuleSnapshot {
            listen_address,
            listen_port,
            connect_address,
            connect_port,
        });
    }
    Ok(rules)
}

fn parse_strict_preconditions(value: Option<&Value>) -> Result<Vec<PortProxyPrecondition>, String> {
    let arr = value
        .and_then(Value::as_array)
        .ok_or_else(|| "Approval request preconditions must be an array.".to_string())?;
    let mut items = Vec::with_capacity(arr.len());
    for item in arr {
        let obj = item
            .as_object()
            .ok_or_else(|| "Each precondition must be an object.".to_string())?;
        if !has_exact_keys(obj, BROKER_EXPECTED_PRECONDITION_KEYS) {
            return Err("Precondition object has unexpected or missing keys.".to_string());
        }
        let listen_address = obj
            .get("listenAddress")
            .and_then(Value::as_str)
            .ok_or_else(|| "Precondition listenAddress must be a string.".to_string())?
            .to_string();
        let listen_port = obj
            .get("listenPort")
            .and_then(Value::as_i64)
            .and_then(|p| u16::try_from(p).ok())
            .ok_or_else(|| "Precondition listenPort must be an integer.".to_string())?;
        let exists = obj
            .get("exists")
            .and_then(Value::as_bool)
            .ok_or_else(|| "Precondition exists must be a boolean.".to_string())?;
        let connect_address = obj
            .get("connectAddress")
            .and_then(Value::as_str)
            .ok_or_else(|| "Precondition connectAddress must be a string.".to_string())?
            .to_string();
        let connect_port = obj
            .get("connectPort")
            .and_then(Value::as_i64)
            .and_then(|p| u16::try_from(p).ok())
            .ok_or_else(|| "Precondition connectPort must be an integer.".to_string())?;
        items.push(PortProxyPrecondition {
            listen_address,
            listen_port,
            exists,
            connect_address,
            connect_port,
        });
    }
    Ok(items)
}

fn has_exact_keys(map: &Map<String, Value>, expected: &[&str]) -> bool {
    map.len() == expected.len() && expected.iter().all(|k| map.contains_key(*k))
}

/// Strict RFC 8259 object parser rejecting comments, trailing commas, duplicate keys,
/// trailing content, and nesting beyond `max_depth` (parity with `mpt-broker/src/json_util.rs`).
pub fn parse_strict_object(raw: &str, max_depth: usize) -> Result<Map<String, Value>, String> {
    let mut parser = StrictJsonParser {
        bytes: raw.as_bytes(),
        text: raw,
        pos: 0,
        max_depth,
    };
    parser.skip_ws();
    if parser.pos >= parser.bytes.len() {
        return Err("JSON input is empty.".to_string());
    }
    let val = parser.parse_value(0)?;
    parser.skip_ws();
    if parser.pos != parser.bytes.len() {
        return Err("Unexpected trailing content after JSON value.".to_string());
    }
    match val {
        Value::Object(map) => Ok(map),
        _ => Err("JSON root must be an object.".to_string()),
    }
}

struct StrictJsonParser<'a> {
    bytes: &'a [u8],
    text: &'a str,
    pos: usize,
    max_depth: usize,
}

impl<'a> StrictJsonParser<'a> {
    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() {
            match self.bytes[self.pos] {
                b' ' | b'\t' | b'\r' | b'\n' => self.pos += 1,
                _ => break,
            }
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn parse_value(&mut self, depth: usize) -> Result<Value, String> {
        self.skip_ws();
        let ch = self
            .peek()
            .ok_or_else(|| "Unexpected EOF in JSON.".to_string())?;
        match ch {
            b'{' => self.parse_object(depth + 1),
            b'[' => self.parse_array(depth + 1),
            b'"' => self.parse_string().map(Value::String),
            b't' => self.parse_literal(b"true", Value::Bool(true)),
            b'f' => self.parse_literal(b"false", Value::Bool(false)),
            b'n' => self.parse_literal(b"null", Value::Null),
            b'-' | b'0'..=b'9' => self.parse_number().map(Value::Number),
            _ => Err(format!("Unexpected byte 0x{ch:02x} at offset {}.", self.pos)),
        }
    }

    fn parse_object(&mut self, depth: usize) -> Result<Value, String> {
        if depth > self.max_depth {
            return Err("JSON nesting depth exceeded maximum allowed.".to_string());
        }
        self.pos += 1;
        self.skip_ws();
        let mut map = Map::new();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(Value::Object(map));
        }
        loop {
            self.skip_ws();
            if self.peek() != Some(b'"') {
                return Err("Expected object key string.".to_string());
            }
            let key = self.parse_string()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err("Expected ':'.".to_string());
            }
            self.pos += 1;
            let value = self.parse_value(depth)?;
            if map.contains_key(&key) {
                return Err(format!("Duplicate JSON object key: {key}"));
            }
            map.insert(key, value);
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                    self.skip_ws();
                    if self.peek() == Some(b'}') {
                        return Err("Trailing comma in JSON object.".to_string());
                    }
                }
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(Value::Object(map));
                }
                _ => return Err("Expected ',' or '}'.".to_string()),
            }
        }
    }

    fn parse_array(&mut self, depth: usize) -> Result<Value, String> {
        if depth > self.max_depth {
            return Err("JSON nesting depth exceeded maximum allowed.".to_string());
        }
        self.pos += 1;
        self.skip_ws();
        let mut items = Vec::new();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(Value::Array(items));
        }
        loop {
            items.push(self.parse_value(depth)?);
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                    self.skip_ws();
                    if self.peek() == Some(b']') {
                        return Err("Trailing comma in JSON array.".to_string());
                    }
                }
                Some(b']') => {
                    self.pos += 1;
                    return Ok(Value::Array(items));
                }
                _ => return Err("Expected ',' or ']'.".to_string()),
            }
        }
    }

    fn parse_string(&mut self) -> Result<String, String> {
        let start = self.pos;
        self.pos += 1;
        while self.pos < self.bytes.len() {
            match self.bytes[self.pos] {
                b'"' => {
                    self.pos += 1;
                    let slice = &self.text[start..self.pos];
                    return serde_json::from_str::<String>(slice)
                        .map_err(|e| format!("Invalid JSON string: {e}"));
                }
                b'\\' => {
                    self.pos += 2;
                }
                0x00..=0x1f => {
                    return Err("Unescaped control character in JSON string.".to_string());
                }
                _ => self.pos += 1,
            }
        }
        Err("Unterminated JSON string.".to_string())
    }

    fn parse_literal(&mut self, expected: &[u8], value: Value) -> Result<Value, String> {
        if self.bytes[self.pos..].starts_with(expected) {
            self.pos += expected.len();
            Ok(value)
        } else {
            Err("Invalid JSON literal.".to_string())
        }
    }

    fn parse_number(&mut self) -> Result<Number, String> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek() {
            Some(b'0') => self.pos += 1,
            Some(b'1'..=b'9') => {
                self.pos += 1;
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => return Err("Invalid JSON number.".to_string()),
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            let frac_start = self.pos;
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
            if self.pos == frac_start {
                return Err("Invalid JSON fraction.".to_string());
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            let exp_start = self.pos;
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
            if self.pos == exp_start {
                return Err("Invalid JSON exponent.".to_string());
            }
        }
        let slice = &self.text[start..self.pos];
        serde_json::from_str::<Number>(slice).map_err(|e| format!("Invalid JSON number: {e}"))
    }
}
