//! Elevated Broker approval contract matching `NssmManager.Runtime/NssmElevatedClient.cs`,
//! `MyPowerTools.ElevatedBroker/NssmServiceApprovalExecutor.cs`, and
//! `MyPowerTools.Tests/NssmBrokerSecurity.Tests.cs`.

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

use crate::crypto::{
    SecretBytes, fixed_time_eq_ascii_fold, is_hex, random_token_32, sha256_file_hex_lower,
    sha256_hex_lower,
};
use crate::models::NssmServiceConfiguration;
use crate::settings::find_setting;
use crate::time_iso::{format_unix_ms_utc, now_unix_ms, parse_iso8601_to_unix_ms};
use crate::validation::{
    reject_plain_password_fields, validate_control_action, validate_image_path_arg,
    validate_managed_executable_path, validate_required_arg, validate_secret_pipe_name,
    validate_service_name, validate_start_arguments,
};

pub const MODULE_ID: &str = "nssm-manager";
pub const SCHEMA_VERSION: i64 = 1;
pub const MAX_REQUEST_BYTES: usize = 1024 * 1024;
pub const MAX_RESULT_BYTES: usize = 1024 * 1024;
pub const MAX_JSON_DEPTH: usize = 32;
pub const REQUEST_TTL_MS: i64 = 3 * 60 * 1000;
pub const MAX_REQUEST_LIFETIME_MS: i64 = 5 * 60 * 1000;
pub const MAX_FUTURE_SKEW_MS: i64 = 60 * 1000;
pub const RUST_BROKER_FILE_NAME: &str = "mpt-broker.exe";
pub const LEGACY_BROKER_FILE_NAME: &str = "MyPowerTools.ElevatedBroker.exe";

const EXPECTED_ROOT_FIELDS: &[&str] = &[
    "schemaVersion",
    "token",
    "moduleId",
    "operation",
    "createdAt",
    "expiresAt",
    "arguments",
    "broker",
];

/// Exact 9 privileged operations approved by `NssmServiceApprovalExecutor` and `NssmElevatedClient`.
pub const PRIVILEGED_OPERATIONS: &[&str] = &[
    "nssm-manager.install",
    "nssm-manager.apply",
    "nssm-manager.remove",
    "nssm-manager.control",
    "nssm-manager.migrate",
    "nssm-manager.registry-set",
    "nssm-manager.registry-reset",
    "nssm-manager.imagepath",
    "nssm-manager.rollback",
];

pub fn requires_elevation(operation: &str) -> bool {
    PRIVILEGED_OPERATIONS.contains(&operation)
}

/// Process-launch policy for privileged NSSM operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrokerLaunchMode {
    /// Caller is already elevated: launch validated native `mpt-broker.exe` directly
    /// with no console window and no redundant UAC prompt.
    SameTokenNoConsole,
    /// Caller is not elevated: request Windows UAC elevation via `ShellExecuteExW` (`runas`).
    ElevatedUac,
}

/// Resolves the process-launch policy for an approved NSSM operation.
pub fn launch_mode_for_operation(
    operation: &str,
    caller_is_elevated: bool,
) -> Result<BrokerLaunchMode> {
    if !requires_elevation(operation) {
        bail!("该操作不在允许的 NSSM 操作列表中。");
    }
    if caller_is_elevated {
        Ok(BrokerLaunchMode::SameTokenNoConsole)
    } else {
        Ok(BrokerLaunchMode::ElevatedUac)
    }
}

/// Returns `true` when the connected secret-pipe client PID matches the spawned
/// native `mpt-broker.exe` PID (both must be non-zero).
pub fn is_matching_pipe_client_pid(expected_pid: u32, connected_pid: u32) -> bool {
    expected_pid != 0 && connected_pid == expected_pid
}

/// Validates that a live launch target is an absolute, non-device, non-reparse
/// native `mpt-broker.exe` file (rejecting shells and legacy .NET brokers).
pub fn validate_native_broker_path(broker_path: &Path) -> Result<()> {
    let path_str = broker_path.to_string_lossy();
    if !broker_path.is_absolute()
        || path_str.contains('\0')
        || path_str.chars().any(char::is_control)
        || is_device_or_ads_path(&path_str)
    {
        bail!("服务执行组件路径无效。");
    }
    if !is_rust_broker_path(broker_path) {
        bail!("仅允许启动原生服务执行组件 mpt-broker.exe。");
    }
    if !broker_path.is_file() {
        bail!("未找到原生服务执行组件 mpt-broker.exe。");
    }
    ensure_no_reparse_point(broker_path)?;
    Ok(())
}

/// Validates native `mpt-broker.exe` path invariants and its expected SHA-256 digest.
pub fn validate_native_broker_image(broker_path: &Path, expected_sha256: &str) -> Result<()> {
    validate_native_broker_path(broker_path)?;
    verify_broker_file_hash(broker_path, expected_sha256)?;
    Ok(())
}

fn is_device_or_ads_path(path_str: &str) -> bool {
    let normalized = path_str.replace('/', "\\");
    if normalized.starts_with(r"\\?\") || normalized.starts_with(r"\\.\") {
        return true;
    }
    let bytes = normalized.as_bytes();
    let check_from = if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        2
    } else {
        0
    };
    normalized[check_from..].contains(':')
}

fn format_remote_error_message(message: &str, native_error_code: Option<i32>) -> String {
    match native_error_code {
        Some(5) => "当前账户权限不足，系统拒绝了此服务操作。".to_string(),
        Some(740) => "当前操作需要管理员权限 (Win32 740)。".to_string(),
        _ => message.to_string(),
    }
}

/// Exact case-sensitive per-operation argument allowlist matching `NssmBrokerSecurity.Tests.cs`.
pub fn allowed_arguments(operation: &str) -> Option<&'static [&'static str]> {
    match operation {
        "nssm-manager.install" => Some(&["configuration", "executablePath", "passwordPipe"]),
        "nssm-manager.apply" => Some(&["configuration", "expectedImagePath", "passwordPipe"]),
        "nssm-manager.remove" => Some(&["serviceName", "expectedImagePath"]),
        "nssm-manager.control" => Some(&[
            "serviceName",
            "action",
            "startArguments",
            "expectedImagePath",
        ]),
        "nssm-manager.migrate" => Some(&["serviceName", "executablePath", "expectedImagePath"]),
        "nssm-manager.registry-set" => Some(&[
            "serviceName",
            "parameter",
            "subparameter",
            "values",
            "expectedImagePath",
            "passwordPipe",
        ]),
        "nssm-manager.registry-reset" => Some(&[
            "serviceName",
            "parameter",
            "subparameter",
            "expectedImagePath",
        ]),
        "nssm-manager.imagepath" => Some(&["serviceName", "imagePath", "expectedImagePath"]),
        "nssm-manager.rollback" => Some(&["serviceName", "expectedImagePath"]),
        _ => None,
    }
}

pub fn validate_arguments(operation: &str, args: &Map<String, Value>) -> Result<()> {
    let Some(allowed) = allowed_arguments(operation) else {
        bail!("Operation is not allowed.");
    };
    for key in args.keys() {
        if !allowed.iter().any(|candidate| candidate == key) {
            bail!("Argument '{key}' is not allowed for {operation}.");
        }
    }
    Ok(())
}

/// Returns `true` when `broker_path` targets the Rust `mpt-broker.exe` binary.
pub fn is_rust_broker_path(broker_path: &Path) -> bool {
    broker_path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case(RUST_BROKER_FILE_NAME))
}

/// Serializes `config` into the wire format expected by `broker_path`.
///
/// Legacy `MyPowerTools.ElevatedBroker.exe` uses `JsonSerializerDefaults.Web` numeric
/// enum ordinals, while `mpt-broker.exe` (`desktop/apps/broker/src/nssm.rs`) derives
/// default string enum variant names.
pub fn prepare_configuration_for_broker(
    config: &NssmServiceConfiguration,
    broker_path: &Path,
) -> Result<Value> {
    let mut value =
        serde_json::to_value(config).context("Failed to serialize service configuration")?;
    if is_rust_broker_path(broker_path)
        && let Some(obj) = value.as_object_mut()
    {
        obj.insert(
            "startupType".to_string(),
            Value::String(config.startup_type.as_str().to_string()),
        );
        obj.insert(
            "defaultExitAction".to_string(),
            Value::String(config.default_exit_action.as_str().to_string()),
        );
        if let Some(rules) = obj.get_mut("exitRules").and_then(Value::as_array_mut) {
            for (rule_val, rule) in rules.iter_mut().zip(config.exit_rules.iter()) {
                if let Some(rule_obj) = rule_val.as_object_mut() {
                    rule_obj.insert(
                        "action".to_string(),
                        Value::String(rule.action.as_str().to_string()),
                    );
                }
            }
        }
    }
    Ok(value)
}

/// Validates allowlist membership and typed field invariants for all 9 privileged operations.
pub fn validate_operation_payload(operation: &str, args: &Map<String, Value>) -> Result<()> {
    reject_plain_password_fields(args).map_err(anyhow::Error::msg)?;
    validate_arguments(operation, args)?;

    if let Some(pipe_val) = args.get("passwordPipe").filter(|v| !v.is_null()) {
        let pipe = pipe_val
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("Password pipe name is invalid."))?;
        validate_secret_pipe_name(pipe).map_err(anyhow::Error::msg)?;
    }

    match operation {
        "nssm-manager.install" => {
            if let Some(cfg) = args.get("configuration")
                && !cfg.is_object()
            {
                bail!("Configuration is invalid.");
            }
            if let Some(exec_val) = args.get("executablePath") {
                let exec = exec_val
                    .as_str()
                    .ok_or_else(|| anyhow::anyhow!("Managed executable path is invalid."))?;
                validate_managed_executable_path(exec).map_err(anyhow::Error::msg)?;
            }
        }
        "nssm-manager.apply" => {
            if let Some(cfg) = args.get("configuration")
                && !cfg.is_object()
            {
                bail!("Configuration is invalid.");
            }
            if let Some(expected_val) = args.get("expectedImagePath") {
                let expected = expected_val
                    .as_str()
                    .ok_or_else(|| anyhow::anyhow!("Service ImagePath is invalid."))?;
                validate_image_path_arg(expected).map_err(anyhow::Error::msg)?;
            }
        }
        "nssm-manager.remove" | "nssm-manager.rollback" => {
            if let Some(name_val) = args.get("serviceName") {
                let name = name_val
                    .as_str()
                    .ok_or_else(|| anyhow::anyhow!("Service name is invalid."))?;
                validate_service_name(name).map_err(anyhow::Error::msg)?;
            }
            if let Some(expected_val) = args.get("expectedImagePath") {
                let expected = expected_val
                    .as_str()
                    .ok_or_else(|| anyhow::anyhow!("Service ImagePath is invalid."))?;
                validate_image_path_arg(expected).map_err(anyhow::Error::msg)?;
            }
        }
        "nssm-manager.control" => {
            if let Some(name_val) = args.get("serviceName") {
                let name = name_val
                    .as_str()
                    .ok_or_else(|| anyhow::anyhow!("Service name is invalid."))?;
                validate_service_name(name).map_err(anyhow::Error::msg)?;
            }
            if let Some(action_val) = args.get("action") {
                let action = action_val
                    .as_str()
                    .ok_or_else(|| anyhow::anyhow!("Control action is invalid."))?;
                validate_control_action(action).map_err(anyhow::Error::msg)?;
            }
            if let Some(start_val) = args.get("startArguments").filter(|v| !v.is_null()) {
                let parsed: Vec<String> = serde_json::from_value(start_val.clone())
                    .map_err(|_| anyhow::anyhow!("startArguments is invalid."))?;
                validate_start_arguments(&parsed).map_err(anyhow::Error::msg)?;
            }
            if let Some(expected_val) = args.get("expectedImagePath") {
                let expected = expected_val
                    .as_str()
                    .ok_or_else(|| anyhow::anyhow!("Service ImagePath is invalid."))?;
                validate_image_path_arg(expected).map_err(anyhow::Error::msg)?;
            }
        }
        "nssm-manager.migrate" => {
            if let Some(name_val) = args.get("serviceName") {
                let name = name_val
                    .as_str()
                    .ok_or_else(|| anyhow::anyhow!("Service name is invalid."))?;
                validate_service_name(name).map_err(anyhow::Error::msg)?;
            }
            if let Some(exec_val) = args.get("executablePath") {
                let exec = exec_val
                    .as_str()
                    .ok_or_else(|| anyhow::anyhow!("Managed executable path is invalid."))?;
                validate_managed_executable_path(exec).map_err(anyhow::Error::msg)?;
            }
            if let Some(expected_val) = args.get("expectedImagePath") {
                let expected = expected_val
                    .as_str()
                    .ok_or_else(|| anyhow::anyhow!("Service ImagePath is invalid."))?;
                validate_image_path_arg(expected).map_err(anyhow::Error::msg)?;
            }
        }
        "nssm-manager.registry-set" => {
            let service_name = required_arg_str(args, "serviceName")?;
            validate_service_name(service_name).map_err(anyhow::Error::msg)?;
            let parameter = required_arg_str(args, "parameter")?;
            if find_setting(parameter).is_none() {
                bail!("Unknown NSSM parameter '{parameter}'.");
            }
            validate_optional_subparam(args)?;
            let values_arr = args
                .get("values")
                .and_then(Value::as_array)
                .ok_or_else(|| anyhow::anyhow!("values is missing."))?;
            if values_arr.is_empty() || values_arr.len() > 4096 {
                bail!("values is invalid.");
            }
            for item in values_arr {
                let s = item
                    .as_str()
                    .ok_or_else(|| anyhow::anyhow!("values is invalid."))?;
                if s.len() > 32_768 || s.contains('\0') {
                    bail!("values is invalid.");
                }
            }
            let expected = required_arg_str(args, "expectedImagePath")?;
            validate_image_path_arg(expected).map_err(anyhow::Error::msg)?;
        }
        "nssm-manager.registry-reset" => {
            let service_name = required_arg_str(args, "serviceName")?;
            validate_service_name(service_name).map_err(anyhow::Error::msg)?;
            let parameter = required_arg_str(args, "parameter")?;
            if find_setting(parameter).is_none() {
                bail!("Unknown NSSM parameter '{parameter}'.");
            }
            validate_optional_subparam(args)?;
            let expected = required_arg_str(args, "expectedImagePath")?;
            validate_image_path_arg(expected).map_err(anyhow::Error::msg)?;
        }
        "nssm-manager.imagepath" => {
            let service_name = required_arg_str(args, "serviceName")?;
            validate_service_name(service_name).map_err(anyhow::Error::msg)?;
            let image = required_arg_str(args, "imagePath")?;
            validate_image_path_arg(image).map_err(anyhow::Error::msg)?;
            let expected = required_arg_str(args, "expectedImagePath")?;
            validate_image_path_arg(expected).map_err(anyhow::Error::msg)?;
        }
        _ => bail!("Operation is not allowed."),
    }

    Ok(())
}

fn required_arg_str<'a>(args: &'a Map<String, Value>, name: &str) -> Result<&'a str> {
    let value = args.get(name).and_then(Value::as_str).unwrap_or("");
    validate_required_arg(value, name).map_err(anyhow::Error::msg)?;
    Ok(value)
}

fn validate_optional_subparam(args: &Map<String, Value>) -> Result<()> {
    match args.get("subparameter") {
        None | Some(Value::Null) => Ok(()),
        Some(Value::String(s)) if s.len() <= 32_768 && !s.contains('\0') => Ok(()),
        _ => bail!("subparameter is invalid."),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrokerIdentity {
    pub path: String,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrokerRequestEnvelope {
    pub schema_version: i64,
    pub token: String,
    pub module_id: String,
    pub operation: String,
    pub created_at: String,
    pub expires_at: String,
    pub arguments: Map<String, Value>,
    pub broker: BrokerIdentity,
}

#[derive(Debug, Clone)]
pub struct BrokerOperationError {
    pub operation: String,
    pub message: String,
    pub remote_exception_type: String,
    pub native_error_code: Option<i32>,
}

impl fmt::Display for BrokerOperationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for BrokerOperationError {}

#[derive(Debug, Clone)]
pub struct BrokerLaunchRequest {
    pub broker_path: PathBuf,
    pub broker_sha256: String,
    pub request_path: PathBuf,
    pub result_path: PathBuf,
    pub token: String,
    pub digest: String,
    pub operation: String,
    pub password_pipe: Option<String>,
}

impl BrokerLaunchRequest {
    pub fn command_line_args(&self) -> Vec<String> {
        vec![
            "nssm-service".to_string(),
            "execute-request".to_string(),
            "--request-file".to_string(),
            self.request_path.to_string_lossy().into_owned(),
            "--token".to_string(),
            self.token.clone(),
            "--digest".to_string(),
            self.digest.clone(),
            "--broker-sha256".to_string(),
            self.broker_sha256.clone(),
        ]
    }
}

/// Abstract transport used to invoke the Elevated Broker (real Win32 launcher on Windows,
/// deterministic fixture transport in tests).
pub trait BrokerTransport: Send + Sync {
    fn prepare(&self) -> Result<(PathBuf, String, PathBuf)>;
    fn launch_and_wait(
        &self,
        request: &BrokerLaunchRequest,
        password: Option<&SecretBytes>,
        cancel: CancellationToken,
    ) -> Result<i32>;
}

/// Builds a schema-v1 broker request envelope, pretty JSON bytes, and lowercase SHA-256 digest.
pub fn build_request_envelope(
    operation: &str,
    token: &str,
    arguments: &Map<String, Value>,
    broker_path: &Path,
    broker_sha256: &str,
    created_unix_ms: i64,
) -> Result<(BrokerRequestEnvelope, Vec<u8>, String)> {
    if !requires_elevation(operation) {
        bail!("The operation is not an approved NSSM privileged action.");
    }
    if !is_hex(token, 32) {
        bail!("Request token is invalid.");
    }
    if !is_hex(broker_sha256, 64) {
        bail!("Broker sha256 is invalid.");
    }
    if !broker_path.is_absolute() {
        bail!("Broker identity is invalid.");
    }
    reject_plain_password_fields(arguments).map_err(anyhow::Error::msg)?;
    validate_arguments(operation, arguments)?;
    if let Some(pipe_val) = arguments.get("passwordPipe").filter(|v| !v.is_null()) {
        let pipe = pipe_val
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("Password pipe name is invalid."))?;
        validate_secret_pipe_name(pipe).map_err(anyhow::Error::msg)?;
    }

    let safe_args = arguments.clone();

    let expires_unix_ms = created_unix_ms
        .checked_add(REQUEST_TTL_MS)
        .ok_or_else(|| anyhow::anyhow!("Request lifetime is invalid."))?;

    let envelope = BrokerRequestEnvelope {
        schema_version: SCHEMA_VERSION,
        token: token.to_ascii_lowercase(),
        module_id: MODULE_ID.to_string(),
        operation: operation.to_string(),
        created_at: format_unix_ms_utc(created_unix_ms),
        expires_at: format_unix_ms_utc(expires_unix_ms),
        arguments: safe_args,
        broker: BrokerIdentity {
            path: broker_path.to_string_lossy().into_owned(),
            sha256: broker_sha256.to_ascii_lowercase(),
        },
    };
    let bytes = serde_json::to_vec_pretty(&envelope).context("Failed to serialize broker request")?;
    if bytes.len() > MAX_REQUEST_BYTES {
        bail!("Request size is invalid.");
    }
    let digest = sha256_hex_lower(&bytes);
    Ok((envelope, bytes, digest))
}

/// Validates a parsed broker request JSON envelope against exact security invariants
/// matching `NssmServiceApprovalExecutor.ValidateRoot`.
pub fn validate_envelope(
    root: &Value,
    expected_token: &str,
    expected_broker_path: &Path,
    expected_broker_sha256: &str,
    now_ms: i64,
) -> Result<()> {
    let Some(obj) = root.as_object() else {
        bail!("Request JSON is invalid.");
    };
    if obj.len() != EXPECTED_ROOT_FIELDS.len()
        || EXPECTED_ROOT_FIELDS.iter().any(|key| !obj.contains_key(*key))
    {
        bail!("Request fields are invalid.");
    }
    if !is_hex(expected_token, 32) || !is_hex(expected_broker_sha256, 64) {
        bail!("Request identity is invalid.");
    }

    let schema = obj
        .get("schemaVersion")
        .and_then(Value::as_i64)
        .unwrap_or(-1);
    let token = obj.get("token").and_then(Value::as_str).unwrap_or("");
    let module_id = obj.get("moduleId").and_then(Value::as_str).unwrap_or("");
    if schema != SCHEMA_VERSION || token != expected_token || module_id != MODULE_ID {
        bail!("Request identity is invalid.");
    }

    let operation = obj.get("operation").and_then(Value::as_str).unwrap_or("");
    if !requires_elevation(operation) {
        bail!("Operation is not allowed.");
    }

    let created_str = obj
        .get("createdAt")
        .and_then(Value::as_str)
        .unwrap_or("");
    let expires_str = obj
        .get("expiresAt")
        .and_then(Value::as_str)
        .unwrap_or("");
    let created = parse_iso8601_to_unix_ms(created_str)
        .map_err(|_| anyhow::anyhow!("Request lifetime is invalid."))?;
    let expires = parse_iso8601_to_unix_ms(expires_str)
        .map_err(|_| anyhow::anyhow!("Request lifetime is invalid."))?;
    let max_created = now_ms
        .checked_add(MAX_FUTURE_SKEW_MS)
        .ok_or_else(|| anyhow::anyhow!("Request lifetime is invalid."))?;
    let lifetime = expires
        .checked_sub(created)
        .ok_or_else(|| anyhow::anyhow!("Request lifetime is invalid."))?;
    if created > max_created || expires <= now_ms || lifetime <= 0 || lifetime > MAX_REQUEST_LIFETIME_MS
    {
        bail!("Request lifetime is invalid.");
    }

    let Some(broker_obj) = obj.get("broker").and_then(Value::as_object) else {
        bail!("Broker identity is missing.");
    };
    if broker_obj.len() != 2 {
        bail!("Broker identity is invalid.");
    }
    let broker_hash = broker_obj
        .get("sha256")
        .and_then(Value::as_str)
        .unwrap_or("");
    let broker_path_str = broker_obj.get("path").and_then(Value::as_str).unwrap_or("");
    let expected_path_str = expected_broker_path.to_string_lossy();
    if !is_absolute_path_str(broker_path_str)
        || !fixed_time_eq_ascii_fold(broker_hash, expected_broker_sha256)
        || !paths_equal_normalized(broker_path_str, &expected_path_str)
    {
        bail!("Broker identity is invalid.");
    }

    let Some(args) = obj.get("arguments").and_then(Value::as_object) else {
        bail!("Arguments must be an object.");
    };
    reject_plain_password_fields(args).map_err(anyhow::Error::msg)?;
    validate_arguments(operation, args)?;
    if let Some(pipe_val) = args.get("passwordPipe").filter(|v| !v.is_null()) {
        let pipe = pipe_val
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("Password pipe name is invalid."))?;
        validate_secret_pipe_name(pipe).map_err(anyhow::Error::msg)?;
    }
    Ok(())
}

/// Validates broker CLI arguments matching `NssmServiceApprovalExecutor.ExecuteAsync`.
pub fn validate_broker_command_line(args: &[String]) -> Result<(PathBuf, String, String, String)> {
    const REQUIRED: &[&str] = &["--request-file", "--token", "--digest", "--broker-sha256"];
    if args.len() != REQUIRED.len() * 2 {
        bail!("Malformed broker command line.");
    }
    let mut request_file: Option<&str> = None;
    let mut token: Option<&str> = None;
    let mut digest: Option<&str> = None;
    let mut broker_sha256: Option<&str> = None;

    for pair in args.chunks_exact(2) {
        let key = pair[0].as_str();
        let val = pair[1].as_str();
        if key.eq_ignore_ascii_case("--request-file") {
            if request_file.replace(val).is_some() {
                bail!("Duplicate --request-file option.");
            }
        } else if key.eq_ignore_ascii_case("--token") {
            if token.replace(val).is_some() {
                bail!("Duplicate --token option.");
            }
        } else if key.eq_ignore_ascii_case("--digest") {
            if digest.replace(val).is_some() {
                bail!("Duplicate --digest option.");
            }
        } else if key.eq_ignore_ascii_case("--broker-sha256") {
            if broker_sha256.replace(val).is_some() {
                bail!("Duplicate --broker-sha256 option.");
            }
        } else {
            bail!("Unexpected broker command-line option '{key}'.");
        }
    }

    let request_file = request_file
        .ok_or_else(|| anyhow::anyhow!("Missing --request-file option."))?;
    if request_file.trim().is_empty()
        || request_file.contains('\0')
        || request_file.chars().any(char::is_control)
    {
        bail!("Malformed broker command line.");
    }
    let token = token.unwrap_or("");
    let digest = digest.unwrap_or("");
    let broker_sha256 = broker_sha256.unwrap_or("");
    if !is_hex(token, 32) || !is_hex(digest, 64) || !is_hex(broker_sha256, 64) {
        bail!("Malformed broker command line.");
    }
    Ok((
        PathBuf::from(request_file),
        token.to_string(),
        digest.to_string(),
        broker_sha256.to_string(),
    ))
}

/// Validates that a staged broker request path is absolute, strictly inside `request_root`,
/// named `{token}.json`, and free of symlinks/reparse points.
pub fn validate_request_path(
    request_path: &Path,
    token: &str,
    request_root: &Path,
) -> Result<()> {
    if !request_path.is_absolute() || !request_root.is_absolute() {
        bail!("Request path is invalid.");
    }
    let full = normalize_lexical(request_path);
    let root = normalize_lexical(request_root);
    let file_ok = full
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n == format!("{token}.json"));
    let parent_ok = full
        .parent()
        .is_some_and(|p| paths_equal_normalized(&p.to_string_lossy(), &root.to_string_lossy()));
    if !parent_ok || !file_ok {
        bail!("Request path is invalid.");
    }
    ensure_no_reparse_point(request_path)?;
    ensure_no_reparse_point(request_root)?;
    Ok(())
}

/// Reads and strictly validates a broker result file, returning a detached payload value.
pub fn read_and_validate_result(
    path: &Path,
    expected_token: &str,
    expected_digest: &str,
    operation: &str,
) -> Result<Value> {
    if !path.exists() {
        bail!("Elevated Broker produced no trusted result.");
    }
    ensure_no_reparse_point(path)
        .map_err(|_| anyhow::anyhow!("Elevated Broker produced no trusted result."))?;

    let meta = fs::symlink_metadata(path)
        .map_err(|_| anyhow::anyhow!("Elevated Broker produced no trusted result."))?;
    if !meta.is_file() || meta.len() == 0 || meta.len() as usize > MAX_RESULT_BYTES {
        bail!("Elevated Broker result size is invalid.");
    }

    let mut file = File::open(path)?;
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    (&mut file)
        .take(MAX_RESULT_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.is_empty() || bytes.len() > MAX_RESULT_BYTES {
        bail!("Elevated Broker result size is invalid.");
    }
    let root: Value = serde_json::from_slice(&bytes)
        .map_err(|_| anyhow::anyhow!("Elevated Broker result is invalid."))?;
    validate_json_depth(&root, MAX_JSON_DEPTH)
        .map_err(|_| anyhow::anyhow!("Elevated Broker result is invalid."))?;
    let Some(obj) = root.as_object() else {
        bail!("Elevated Broker result is invalid.");
    };

    let schema = obj
        .get("schemaVersion")
        .and_then(Value::as_i64)
        .unwrap_or(-1);
    let token = obj.get("token").and_then(Value::as_str).unwrap_or("");
    let digest = obj
        .get("requestDigest")
        .and_then(Value::as_str)
        .unwrap_or("");
    if schema != SCHEMA_VERSION
        || token != expected_token
        || !fixed_time_eq_ascii_fold(digest, expected_digest)
    {
        bail!("Elevated Broker result does not match this request.");
    }

    let success = obj.get("success").and_then(Value::as_bool).unwrap_or(false);
    if !success {
        let raw_message = obj
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("Elevated Broker failed.");
        let payload_obj = obj.get("payload").and_then(Value::as_object);
        let remote_exception_type = payload_obj
            .and_then(|p| p.get("exceptionType"))
            .and_then(Value::as_str)
            .unwrap_or("Exception")
            .to_string();
        let native_error_code = payload_obj
            .and_then(|p| p.get("nativeErrorCode"))
            .and_then(Value::as_i64)
            .and_then(|v| i32::try_from(v).ok());
        let message = format_remote_error_message(raw_message, native_error_code);
        return Err(BrokerOperationError {
            operation: operation.to_string(),
            message,
            remote_exception_type,
            native_error_code,
        }
        .into());
    }

    Ok(detach_result_payload(obj))
}

/// Clones the payload out of a broker result envelope (returning `{}` when absent).
pub fn detach_result_payload(result_envelope: &Map<String, Value>) -> Value {
    result_envelope
        .get("payload")
        .cloned()
        .filter(|v| !v.is_null())
        .unwrap_or_else(|| json!({}))
}

/// Writes a schema-v1 broker result file (atomically with `create_new`).
pub fn write_result_file(
    path: &Path,
    token: &str,
    request_digest: &str,
    success: bool,
    message: &str,
    payload: Value,
) -> Result<()> {
    let body = json!({
        "schemaVersion": SCHEMA_VERSION,
        "token": token,
        "requestDigest": request_digest,
        "success": success,
        "message": message,
        "payload": payload,
    });
    let bytes = serde_json::to_vec_pretty(&body)?;
    if bytes.len() > MAX_RESULT_BYTES {
        bail!("Elevated Broker result size is invalid.");
    }
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        ensure_no_reparse_point_on_existing_ancestor(parent)?;
    }
    ensure_no_reparse_point(path)?;
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    Ok(())
}

/// Lexical path normalization without resolving symlinks (matching `mpt-broker::protected`).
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

/// Returns `true` when `path` is strictly inside `root` after lexical normalization.
pub fn is_path_inside(root: &Path, path: &Path) -> bool {
    let mut r_str = normalize_lexical(root)
        .to_string_lossy()
        .replace('/', "\\");
    let mut p_str = normalize_lexical(path)
        .to_string_lossy()
        .replace('/', "\\");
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

/// Walks upward from `path` until an existing entry is found and ensures that entry
/// is not a symlink / Windows reparse point (does not walk above user/data roots).
pub fn ensure_no_reparse_point_on_existing_ancestor(path: &Path) -> Result<()> {
    let mut current = normalize_lexical(path);
    while fs::symlink_metadata(&current).is_err() {
        let Some(parent) = current.parent() else {
            bail!("Path has no existing ancestor directory.");
        };
        if parent == current {
            bail!("Path has no existing ancestor directory.");
        }
        current = parent.to_path_buf();
    }
    ensure_no_reparse_point(&current)
}

/// Ensures `path` itself (raw and lexically normalized) is not a symlink / Windows reparse point.
/// Does not walk ancestors above the target root so junctions above `MPT_DATA_ROOT` or
/// `%LOCALAPPDATA%` do not break valid installations.
pub fn ensure_no_reparse_point(path: &Path) -> Result<()> {
    check_leaf_no_reparse(path)?;
    let normalized = normalize_lexical(path);
    if normalized != path {
        check_leaf_no_reparse(&normalized)?;
    }
    Ok(())
}

/// Ensures `path` and every component inside `root` (up to and including `root`, stopping
/// before parents above `root`) contains no symlink / Windows reparse point.
pub fn ensure_no_reparse_point_within(root: &Path, path: &Path) -> Result<()> {
    let norm_root = normalize_lexical(root);
    let norm_path = normalize_lexical(path);
    if norm_path != norm_root && !is_path_inside(&norm_root, &norm_path) {
        bail!("Path escaped root directory.");
    }
    let mut current: Option<&Path> = Some(&norm_path);
    while let Some(item) = current {
        check_leaf_no_reparse(item)?;
        if item == norm_root.as_path() {
            return Ok(());
        }
        current = item.parent().filter(|p| !p.as_os_str().is_empty());
    }
    Ok(())
}

fn check_leaf_no_reparse(path: &Path) -> Result<()> {
    if let Ok(meta) = fs::symlink_metadata(path) {
        if is_reparse_or_symlink(&meta) {
            bail!("Path contains a reparse point.");
        }
    }
    Ok(())
}

#[cfg(windows)]
fn is_reparse_or_symlink(meta: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
    meta.file_type().is_symlink() || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
}

#[cfg(not(windows))]
fn is_reparse_or_symlink(meta: &fs::Metadata) -> bool {
    meta.file_type().is_symlink()
}

fn is_absolute_path_str(path: &str) -> bool {
    let bytes = path.as_bytes();
    let is_win_drive = bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/');
    let is_win_unc = path.starts_with(r"\\") && path.len() > 2;
    is_win_drive || is_win_unc || Path::new(path).is_absolute()
}

fn paths_equal_normalized(left: &str, right: &str) -> bool {
    if left.is_empty() || right.is_empty() {
        return false;
    }
    let norm = |p: &str| {
        let mut stack: Vec<String> = Vec::new();
        let replaced = p.replace('/', "\\");
        let is_unc = replaced.starts_with(r"\\");
        for seg in replaced.split('\\') {
            if seg.is_empty() || seg == "." {
                continue;
            }
            if seg == ".." {
                let _ = stack.pop();
            } else {
                stack.push(seg.to_ascii_lowercase());
            }
        }
        let joined = stack.join("\\");
        if is_unc {
            format!(r"\\{joined}")
        } else if replaced.starts_with('\\') {
            format!(r"\{joined}")
        } else {
            joined
        }
    };
    norm(left) == norm(right)
}

fn validate_json_depth(value: &Value, max_depth: usize) -> Result<()> {
    let mut stack: Vec<(&Value, usize)> = vec![(value, 0)];
    while let Some((node, depth)) = stack.pop() {
        if depth > max_depth {
            bail!("JSON exceeds maximum nesting depth.");
        }
        match node {
            Value::Array(items) => {
                for item in items {
                    stack.push((item, depth + 1));
                }
            }
            Value::Object(map) => {
                for item in map.values() {
                    stack.push((item, depth + 1));
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// RAII cleanup guard ensuring staged request & result files are always deleted.
struct CleanupFiles {
    request_path: PathBuf,
    result_path: PathBuf,
}

impl Drop for CleanupFiles {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.request_path);
        let _ = fs::remove_file(&self.result_path);
    }
}

/// Stages an approval request, runs the broker transport on a blocking worker raced
/// against cancellation and deadline, validates the bound result file, and cleans up
/// staged artifacts unconditionally (including late worker results after cancellation).
pub async fn execute_elevated_with_transport(
    transport: Arc<dyn BrokerTransport>,
    operation: &str,
    arguments: &Map<String, Value>,
    password: Option<&SecretBytes>,
    cancel: CancellationToken,
) -> Result<Value> {
    if cancel.is_cancelled() {
        bail!("permission.cancelled: Windows UAC confirmation was cancelled.");
    }
    if !requires_elevation(operation) {
        bail!("The operation is not an approved NSSM privileged action.");
    }
    if arguments.contains_key("passwordPipe") {
        bail!("Argument 'passwordPipe' is managed internally by the broker client.");
    }
    validate_operation_payload(operation, arguments)?;

    let effective_password = password.filter(|secret| {
        let raw = secret.as_bytes();
        let trimmed = if raw.last() == Some(&0) {
            raw.len().saturating_sub(1)
        } else {
            raw.len()
        };
        trimmed > 0
    });
    if effective_password.is_some()
        && !allowed_arguments(operation).is_some_and(|allowed| allowed.contains(&"passwordPipe"))
    {
        bail!("Argument 'passwordPipe' is not allowed for {operation}.");
    }

    let (broker_path, broker_sha256, request_root) = transport.prepare()?;
    if !broker_path.is_absolute() || !broker_path.is_file() {
        bail!("Broker executable path is invalid.");
    }
    ensure_no_reparse_point(&broker_path)?;
    ensure_no_reparse_point(&request_root)?;
    verify_broker_file_hash(&broker_path, &broker_sha256)?;

    let mut args = arguments.clone();
    if is_rust_broker_path(&broker_path)
        && let Some(cfg_val) = args.get("configuration")
    {
        if let Ok(cfg) = serde_json::from_value::<NssmServiceConfiguration>(cfg_val.clone()) {
            let adapted = prepare_configuration_for_broker(&cfg, &broker_path)?;
            args.insert("configuration".to_string(), adapted);
        }
    }

    let password_pipe = match effective_password {
        Some(_) => {
            let pipe_suffix = random_token_32()?;
            let pipe_name = format!("mpt-nssm-secret-{pipe_suffix}");
            validate_secret_pipe_name(&pipe_name).map_err(anyhow::Error::msg)?;
            args.insert("passwordPipe".to_string(), Value::String(pipe_name.clone()));
            validate_arguments(operation, &args)?;
            Some(pipe_name)
        }
        None => None,
    };

    let token = random_token_32()?;
    let (_envelope, bytes, digest) = build_request_envelope(
        operation,
        &token,
        &args,
        &broker_path,
        &broker_sha256,
        now_unix_ms(),
    )?;

    let request_path = request_root.join(format!("{token}.json"));
    let result_path = request_root.join(format!("{token}.result.json"));
    validate_request_path(&request_path, &token, &request_root)?;
    let _cleanup = CleanupFiles {
        request_path: request_path.clone(),
        result_path: result_path.clone(),
    };

    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&request_path)
        .with_context(|| format!("Failed to stage broker request {}", request_path.display()))?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    drop(file);

    if cancel.is_cancelled() {
        bail!("permission.cancelled: Windows UAC confirmation was cancelled.");
    }

    let launch_req = BrokerLaunchRequest {
        broker_path,
        broker_sha256,
        request_path: request_path.clone(),
        result_path: result_path.clone(),
        token: token.clone(),
        digest: digest.clone(),
        operation: operation.to_string(),
        password_pipe,
    };

    let deadline = Duration::from_millis(REQUEST_TTL_MS as u64);
    let transport_bg = Arc::clone(&transport);
    let cancel_bg = cancel.clone();
    let password_owned = effective_password.map(|s| SecretBytes::new(s.as_bytes().to_vec()));
    let worker_req_path = request_path.clone();
    let worker_res_path = result_path.clone();

    let handle = tokio::task::spawn_blocking(move || {
        struct LateCleanupOnCancel {
            cancel: CancellationToken,
            request_path: PathBuf,
            result_path: PathBuf,
        }
        impl Drop for LateCleanupOnCancel {
            fn drop(&mut self) {
                if self.cancel.is_cancelled() {
                    let _ = fs::remove_file(&self.request_path);
                    let _ = fs::remove_file(&self.result_path);
                }
            }
        }
        // Also remove files when a cancelled worker exits (even on panic) so a late broker
        // write cannot orphan a result artifact on disk.
        let _late_cleanup = LateCleanupOnCancel {
            cancel: cancel_bg.clone(),
            request_path: worker_req_path,
            result_path: worker_res_path,
        };
        transport_bg.launch_and_wait(&launch_req, password_owned.as_ref(), cancel_bg)
    });

    // Cancellation immediately releases the caller while `CleanupFiles` removes the request file.
    let exit_code = tokio::select! {
        _ = cancel.cancelled() => {
            bail!("permission.cancelled: Windows UAC confirmation was cancelled.");
        }
        res = tokio::time::timeout(deadline, handle) => {
            match res {
                Ok(Ok(inner)) => inner?,
                Ok(Err(join_err)) => bail!("Elevated Broker task failed: {join_err}"),
                Err(_) => {
                    cancel.cancel();
                    bail!("permission.cancelled: Elevated Broker request timed out.");
                }
            }
        }
    };

    if result_path.exists() {
        return read_and_validate_result(&result_path, &token, &digest, operation);
    }
    if exit_code != 0 {
        bail!("Elevated Broker rejected NSSM operation (exit code {exit_code}).");
    }
    bail!("Elevated Broker produced no trusted result.");
}

/// Real Windows Elevated Broker transport (refuses off-Windows).
#[cfg(windows)]
pub struct LiveBrokerTransport;

#[cfg(windows)]
impl BrokerTransport for LiveBrokerTransport {
    fn prepare(&self) -> Result<(PathBuf, String, PathBuf)> {
        let broker_path = crate::win_native::resolve_broker_path()?;
        validate_native_broker_path(&broker_path)?;
        let broker_sha256 = sha256_file_hex_lower(&broker_path)?;
        let caller_sid = crate::win_native::current_user_sid_string()?;
        let local_app_data = std::env::var_os("LOCALAPPDATA")
            .ok_or_else(|| anyhow::anyhow!("LOCALAPPDATA is unavailable."))?;
        let request_root = PathBuf::from(local_app_data)
            .join("MyPowerTools")
            .join("broker-requests")
            .join("nssm-manager")
            .join(&caller_sid);
        ensure_no_reparse_point_on_existing_ancestor(&request_root)?;
        crate::win_native::protect_request_directory(&request_root, &caller_sid)?;
        ensure_no_reparse_point(&request_root)?;
        Ok((broker_path, broker_sha256, request_root))
    }

    fn launch_and_wait(
        &self,
        request: &BrokerLaunchRequest,
        password: Option<&SecretBytes>,
        cancel: CancellationToken,
    ) -> Result<i32> {
        let caller_elevated = crate::win_native::is_current_process_elevated();
        let _ = launch_mode_for_operation(&request.operation, caller_elevated)?;
        validate_native_broker_image(&request.broker_path, &request.broker_sha256)?;
        let caller_sid = crate::win_native::current_user_sid_string()?;
        crate::win_native::launch_elevated_broker_and_wait(request, &caller_sid, password, cancel)
    }
}

/// Executes a privileged NSSM operation via the real Elevated Broker contract on Windows,
/// or fails cleanly with `PlatformNotSupported` semantics elsewhere.
pub async fn execute_elevated(
    operation: &str,
    arguments: &Map<String, Value>,
    password: Option<&SecretBytes>,
    cancel: CancellationToken,
) -> Result<Value> {
    if !requires_elevation(operation) {
        bail!("The operation is not an approved NSSM privileged action.");
    }
    #[cfg(not(windows))]
    {
        let _ = (arguments, password, cancel);
        bail!("NSSM elevated operations require Windows.");
    }
    #[cfg(windows)]
    {
        let transport: Arc<dyn BrokerTransport> = Arc::new(LiveBrokerTransport);
        execute_elevated_with_transport(transport, operation, arguments, password, cancel).await
    }
}

pub fn verify_broker_file_hash(broker_path: &Path, expected_sha256: &str) -> Result<()> {
    if !is_hex(expected_sha256, 64) {
        bail!("Broker hash format is invalid.");
    }
    let actual = sha256_file_hex_lower(broker_path)?;
    if !fixed_time_eq_ascii_fold(&actual, expected_sha256) {
        bail!("Broker hash mismatch.");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            #[cfg(target_os = "macos")]
            let base = fs::canonicalize(std::env::temp_dir()).unwrap_or_else(|_| std::env::temp_dir());
            #[cfg(not(target_os = "macos"))]
            let base = std::env::temp_dir();
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let path = base.join(format!(
                "mpt-nssm-policy-{label}-{}-{nanos}",
                std::process::id()
            ));
            fs::create_dir_all(&path).expect("create temp fixture dir");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn nssm_broker_launch_policy_and_validation() {
        for op in PRIVILEGED_OPERATIONS {
            assert_eq!(
                launch_mode_for_operation(op, false).unwrap(),
                BrokerLaunchMode::ElevatedUac
            );
            assert_eq!(
                launch_mode_for_operation(op, true).unwrap(),
                BrokerLaunchMode::SameTokenNoConsole
            );
        }
        assert!(launch_mode_for_operation("nssm-manager.unknown", false).is_err());

        let temp = TempDir::new("uac-policy");
        let native_broker = temp.path().join(RUST_BROKER_FILE_NAME);
        fs::write(&native_broker, b"MZ-native-broker-fixture").expect("write native broker");
        let native_hash = sha256_file_hex_lower(&native_broker).expect("hash native broker");
        assert!(validate_native_broker_image(&native_broker, &native_hash).is_ok());

        // Reject tampered hash, missing binary, legacy .NET broker, shell, relative, device, and ADS paths.
        assert!(
            validate_native_broker_image(&native_broker, &"0".repeat(64))
                .unwrap_err()
                .to_string()
                .contains("Broker hash mismatch")
        );
        assert!(validate_native_broker_path(&temp.path().join("missing").join(RUST_BROKER_FILE_NAME)).is_err());

        let legacy_broker = temp.path().join(LEGACY_BROKER_FILE_NAME);
        fs::write(&legacy_broker, b"MZ-legacy-broker-fixture").expect("write legacy broker");
        let legacy_hash = sha256_file_hex_lower(&legacy_broker).expect("hash legacy broker");
        assert!(validate_native_broker_image(&legacy_broker, &legacy_hash).is_err());

        let shell_exe = temp.path().join("cmd.exe");
        fs::write(&shell_exe, b"MZ-shell-fixture").expect("write shell fixture");
        let shell_hash = sha256_file_hex_lower(&shell_exe).expect("hash shell fixture");
        assert!(validate_native_broker_image(&shell_exe, &shell_hash).is_err());

        assert!(validate_native_broker_path(Path::new(RUST_BROKER_FILE_NAME)).is_err());
        assert!(validate_native_broker_path(Path::new(r"\\.\C:\Broker\mpt-broker.exe")).is_err());
        assert!(validate_native_broker_path(Path::new(r"\\?\C:\Broker\mpt-broker.exe")).is_err());
        assert!(
            validate_native_broker_path(&temp.path().join("mpt-broker.exe:stream")).is_err()
        );
        assert!(
            validate_native_broker_path(&temp.path().join("mpt-broker.exe\0bad")).is_err()
        );

        // Secret IPC PID binding requires non-zero exact match.
        assert!(is_matching_pipe_client_pid(4242, 4242));
        assert!(!is_matching_pipe_client_pid(4242, 9999));
        assert!(!is_matching_pipe_client_pid(0, 0));
        assert!(!is_matching_pipe_client_pid(0, 4242));

        // Denied Win32 results preserve structured metadata and clear Chinese messages.
        let token = "0123456789abcdef0123456789abcdef";
        let digest = sha256_hex_lower(b"fixture-request");
        let denied_path = temp.path().join("denied.result.json");
        write_result_file(
            &denied_path,
            token,
            &digest,
            false,
            "Access is denied.",
            json!({
                "exceptionType": "Win32Exception",
                "nativeErrorCode": 5
            }),
        )
        .expect("write denied result");
        let denied_err =
            read_and_validate_result(&denied_path, token, &digest, "nssm-manager.control")
                .unwrap_err();
        let denied = denied_err
            .downcast_ref::<BrokerOperationError>()
            .expect("BrokerOperationError");
        assert_eq!(denied.operation, "nssm-manager.control");
        assert_eq!(denied.remote_exception_type, "Win32Exception");
        assert_eq!(denied.native_error_code, Some(5));
        assert_eq!(denied.message, "当前账户权限不足，系统拒绝了此服务操作。");

        let elev_path = temp.path().join("elevation-required.result.json");
        write_result_file(
            &elev_path,
            token,
            &digest,
            false,
            "The requested operation requires elevation.",
            json!({
                "exceptionType": "Win32Exception",
                "nativeErrorCode": 740
            }),
        )
        .expect("write elevation-required result");
        let elev_err =
            read_and_validate_result(&elev_path, token, &digest, "nssm-manager.apply")
                .unwrap_err();
        let elev = elev_err
            .downcast_ref::<BrokerOperationError>()
            .expect("BrokerOperationError");
        assert_eq!(elev.native_error_code, Some(740));
        assert!(elev.message.contains("管理员权限"));

        // Windows launcher source supports UAC ShellExecuteExW ("runas") when standard user
        // and direct CreateProcessW + CREATE_NO_WINDOW when already elevated.
        let win_native_src = include_str!("win_native.rs");
        let code_only: String = win_native_src
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            !code_only.contains("LEGACY_BROKER_FILE_NAME"),
            "unexpected legacy broker reference in win_native.rs"
        );
        for required in [
            "ShellExecuteExW",
            "ShellExecuteInfoW",
            "\"runas\"",
            "SEE_MASK_NOCLOSEPROCESS",
            "CreateProcessW",
            "CREATE_NO_WINDOW",
            "validate_native_broker_image",
            "validate_native_broker_path",
            "launch_mode_for_operation",
            "GetNamedPipeClientProcessId",
            "is_matching_pipe_client_pid",
            "CRYPTPROTECTMEMORY_SAME_LOGON",
            "set_file_owner_sid",
        ] {
            assert!(
                code_only.contains(required),
                "missing required same-token launch invariant in win_native.rs: {required}"
            );
        }
    }
}
