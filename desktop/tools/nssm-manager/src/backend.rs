//! Public backend entrypoints matching the host command contract.
//!
//! Exports:
//! - `pub async fn execute(root: &Path, command: &str, args: Value) -> Result<Value>`
//! - `pub async fn run(root: PathBuf, unit: String, cancel: CancellationToken) -> Result<()>`
//!
//! All 10 commands match `tools/nssm-manager/sdk-tool/tool.json` and
//! `NssmManager.Runtime/Program.cs`. Every mutating command routes exclusively
//! through the Elevated Broker approval contract.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

use crate::broker::{self, BrokerTransport, requires_elevation};
use crate::crypto::SecretBytes;
use crate::models::{NSSM_VERSION, NssmServiceConfiguration, NssmServiceSnapshot};
use crate::preview::validate_and_preview;
use crate::state::{list_migration_snapshots, migrations_dir, root_state};
use crate::time_iso::now_unix_ms;
use crate::validation::{
    reject_plain_password_fields, validate_configuration, validate_control_action,
    validate_image_path_arg, validate_managed_executable_path, validate_required_arg,
    validate_service_name, validate_start_arguments,
};

/// Exact 10 runtime commands declared in `tools/nssm-manager/sdk-tool/tool.json`.
pub const COMMANDS: &[&str] = &[
    "nssm-manager.health",
    "nssm-manager.list",
    "nssm-manager.get",
    "nssm-manager.validate",
    "nssm-manager.install",
    "nssm-manager.apply",
    "nssm-manager.remove",
    "nssm-manager.control",
    "nssm-manager.migrate",
    "nssm-manager.rollback",
];

pub fn is_known_command(command: &str) -> bool {
    COMMANDS.contains(&command)
}

/// Read-only backend abstraction for Windows SCM/Registry (or deterministic test fakes).
pub trait ServiceReadBackend: Send + Sync {
    fn platform(&self) -> &'static str;
    fn is_supported(&self) -> bool;
    fn is_elevated(&self) -> bool;
    fn list(&self, include_native: bool) -> Result<Vec<NssmServiceSnapshot>>;
    fn read_configuration(&self, service_name: &str) -> Result<NssmServiceConfiguration>;
    fn read_image_path(&self, service_name: &str) -> Result<String>;
    fn resolve_managed_executable(&self) -> Result<String>;
}

/// Live platform backend: queries Windows SCM/Registry on Windows, returns safe
/// read-only unsupported responses elsewhere.
pub struct LiveReadBackend;

impl ServiceReadBackend for LiveReadBackend {
    fn platform(&self) -> &'static str {
        std::env::consts::OS
    }

    fn is_supported(&self) -> bool {
        cfg!(windows)
    }

    fn is_elevated(&self) -> bool {
        #[cfg(windows)]
        {
            crate::win_native::is_current_process_elevated()
        }
        #[cfg(not(windows))]
        {
            false
        }
    }

    fn list(&self, include_native: bool) -> Result<Vec<NssmServiceSnapshot>> {
        #[cfg(windows)]
        {
            crate::win_native::list_services(include_native)
        }
        #[cfg(not(windows))]
        {
            let _ = include_native;
            Ok(Vec::new())
        }
    }

    fn read_configuration(&self, service_name: &str) -> Result<NssmServiceConfiguration> {
        validate_service_name(service_name).map_err(anyhow::Error::msg)?;
        #[cfg(windows)]
        {
            crate::win_native::read_configuration(service_name)
        }
        #[cfg(not(windows))]
        {
            bail!("NSSM 服务读取仅支持 Windows。");
        }
    }

    fn read_image_path(&self, service_name: &str) -> Result<String> {
        validate_service_name(service_name).map_err(anyhow::Error::msg)?;
        #[cfg(windows)]
        {
            crate::win_native::read_image_path(service_name)
        }
        #[cfg(not(windows))]
        {
            bail!("NSSM elevated operations require Windows.");
        }
    }

    fn resolve_managed_executable(&self) -> Result<String> {
        #[cfg(windows)]
        {
            crate::win_native::resolve_managed_executable()
                .map(|p| p.to_string_lossy().into_owned())
        }
        #[cfg(not(windows))]
        {
            bail!("NSSM elevated operations require Windows.");
        }
    }
}

/// Primary command entrypoint called by the MyPowerTools Rust host.
pub async fn execute(root: &Path, command: &str, args: Value) -> Result<Value> {
    let reader = LiveReadBackend;
    #[cfg(windows)]
    {
        let transport: Arc<dyn BrokerTransport> = Arc::new(broker::LiveBrokerTransport);
        execute_with_backends(
            root,
            command,
            args,
            &reader,
            Some(transport),
            CancellationToken::new(),
        )
        .await
    }
    #[cfg(not(windows))]
    {
        execute_with_backends(
            root,
            command,
            args,
            &reader,
            None,
            CancellationToken::new(),
        )
        .await
    }
}

/// Testable command dispatcher that accepts explicit read and broker backends.
pub async fn execute_with_backends(
    root: &Path,
    command: &str,
    args: Value,
    reader: &dyn ServiceReadBackend,
    broker_transport: Option<Arc<dyn BrokerTransport>>,
    cancel: CancellationToken,
) -> Result<Value> {
    if cancel.is_cancelled() {
        bail!("permission.cancelled: Operation was cancelled.");
    }
    if !is_known_command(command) {
        bail!("validation.failed: Unknown command '{command}'.");
    }

    let obj = match args {
        Value::Object(map) => map,
        Value::Null => Map::new(),
        _ => bail!("validation.failed: args must be a JSON object."),
    };

    let state = root_state(root);

    if requires_elevation(command) {
        let mut sanitized_obj = obj.clone();
        let password_secret = extract_service_password(command, &mut sanitized_obj)?;
        reject_plain_password_fields(&sanitized_obj)
            .map_err(|msg| anyhow::anyhow!("validation.failed: {msg}"))?;
        let broker_args = build_broker_arguments(command, &sanitized_obj, reader)?;
        // Enforce strict case-sensitive allowlist and typed payload rules before staging.
        broker::validate_operation_payload(command, &broker_args)?;
        let result = match broker_transport {
            Some(transport) => {
                broker::execute_elevated_with_transport(
                    transport,
                    command,
                    &broker_args,
                    password_secret.as_ref(),
                    cancel,
                )
                .await
            }
            None => {
                broker::execute_elevated(command, &broker_args, password_secret.as_ref(), cancel)
                    .await
            }
        }?;
        return Ok(result);
    }

    match command {
        "nssm-manager.health" => {
            let snapshots = list_migration_snapshots(root).unwrap_or_default();
            Ok(json!({
                "platform": reader.platform(),
                "version": NSSM_VERSION,
                "elevated": reader.is_elevated(),
                "supported": reader.is_supported(),
                "migrationsDir": migrations_dir(root).to_string_lossy(),
                "migrationSnapshots": snapshots,
            }))
        }
        "nssm-manager.list" => {
            let include_native = obj
                .get("includeNative")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let services = reader.list(include_native)?;
            state.record_list(services.len(), now_unix_ms());
            serde_json::to_value(services).context("Failed to serialize service list")
        }
        "nssm-manager.get" => {
            let service_name = required_string(&obj, "serviceName")?;
            validate_service_name(&service_name)
                .map_err(|msg| anyhow::anyhow!("validation.failed: {msg}"))?;
            let config = reader.read_configuration(&service_name)?;
            serde_json::to_value(config).context("Failed to serialize service configuration")
        }
        "nssm-manager.validate" => {
            reject_plain_password_fields(&obj)
                .map_err(|msg| anyhow::anyhow!("validation.failed: {msg}"))?;
            let config = read_configuration_arg(&obj)?;
            let warnings = validate_configuration(&config)
                .map_err(|msg| anyhow::anyhow!("validation.failed: {msg}"))?;
            let baseline = obj
                .get("baseline")
                .filter(|v| !v.is_null())
                .map(|v| serde_json::from_value::<NssmServiceConfiguration>(v.clone()))
                .transpose()
                .map_err(|e| anyhow::anyhow!("validation.failed: invalid baseline: {e}"))?;
            let op = match obj.get("operation").and_then(Value::as_str) {
                Some(raw) => match raw {
                    "install"
                    | "save"
                    | "delete"
                    | "migrate"
                    | "rollback"
                    | "nssm-manager.install"
                    | "nssm-manager.apply"
                    | "nssm-manager.remove"
                    | "nssm-manager.migrate"
                    | "nssm-manager.rollback" => raw,
                    other => bail!("validation.failed: Unknown preview operation '{other}'."),
                },
                None => {
                    if baseline.is_some() {
                        "save"
                    } else {
                        "install"
                    }
                }
            };
            let preview = validate_and_preview(op, baseline.as_ref(), &config, false);
            Ok(json!({
                "valid": true,
                "configuration": config,
                "warnings": warnings,
                "preview": preview,
            }))
        }
        _ => bail!("runtime.failed: Command dispatch failed."),
    }
}

fn build_broker_arguments(
    command: &str,
    obj: &Map<String, Value>,
    reader: &dyn ServiceReadBackend,
) -> Result<Map<String, Value>> {
    let mut broker_args = Map::new();

    match command {
        "nssm-manager.install" => {
            let config = read_configuration_arg(obj)?;
            validate_configuration(&config)
                .map_err(|msg| anyhow::anyhow!("validation.failed: {msg}"))?;
            broker_args.insert(
                "configuration".to_string(),
                serde_json::to_value(&config)?,
            );
            let exec_path = match obj.get("executablePath").and_then(Value::as_str) {
                Some(p) if !p.trim().is_empty() => p.to_string(),
                _ => reader.resolve_managed_executable()?,
            };
            validate_managed_executable_path(&exec_path)
                .map_err(|msg| anyhow::anyhow!("validation.failed: {msg}"))?;
            broker_args.insert("executablePath".to_string(), Value::String(exec_path));
        }
        "nssm-manager.apply" => {
            let config = read_configuration_arg(obj)?;
            validate_configuration(&config)
                .map_err(|msg| anyhow::anyhow!("validation.failed: {msg}"))?;
            let expected = checked_expected_image_path(&config.name, obj, reader)?;
            broker_args.insert(
                "configuration".to_string(),
                serde_json::to_value(&config)?,
            );
            broker_args.insert("expectedImagePath".to_string(), Value::String(expected));
        }
        "nssm-manager.remove" | "nssm-manager.rollback" => {
            let service_name = required_string(obj, "serviceName")?;
            validate_service_name(&service_name)
                .map_err(|msg| anyhow::anyhow!("validation.failed: {msg}"))?;
            let expected = checked_expected_image_path(&service_name, obj, reader)?;
            broker_args.insert("serviceName".to_string(), Value::String(service_name));
            broker_args.insert("expectedImagePath".to_string(), Value::String(expected));
        }
        "nssm-manager.migrate" => {
            let service_name = required_string(obj, "serviceName")?;
            validate_service_name(&service_name)
                .map_err(|msg| anyhow::anyhow!("validation.failed: {msg}"))?;
            let expected = checked_expected_image_path(&service_name, obj, reader)?;
            let exec_path = match obj.get("executablePath").and_then(Value::as_str) {
                Some(p) if !p.trim().is_empty() => p.to_string(),
                _ => reader.resolve_managed_executable()?,
            };
            validate_managed_executable_path(&exec_path)
                .map_err(|msg| anyhow::anyhow!("validation.failed: {msg}"))?;
            broker_args.insert("serviceName".to_string(), Value::String(service_name));
            broker_args.insert("executablePath".to_string(), Value::String(exec_path));
            broker_args.insert("expectedImagePath".to_string(), Value::String(expected));
        }
        "nssm-manager.control" => {
            let service_name = required_string(obj, "serviceName")?;
            validate_service_name(&service_name)
                .map_err(|msg| anyhow::anyhow!("validation.failed: {msg}"))?;
            let raw_action = required_string(obj, "action")?;
            let action = validate_control_action(&raw_action)
                .map_err(|msg| anyhow::anyhow!("validation.failed: {msg}"))?;
            let expected = checked_expected_image_path(&service_name, obj, reader)?;
            broker_args.insert("serviceName".to_string(), Value::String(service_name));
            broker_args.insert("action".to_string(), Value::String(action.to_string()));
            if let Some(start_args) = obj.get("startArguments") {
                if !start_args.is_null() {
                    let parsed: Vec<String> = serde_json::from_value(start_args.clone()).map_err(
                        |_| anyhow::anyhow!("validation.failed: startArguments is invalid."),
                    )?;
                    validate_start_arguments(&parsed)
                        .map_err(|msg| anyhow::anyhow!("validation.failed: {msg}"))?;
                    broker_args
                        .insert("startArguments".to_string(), serde_json::to_value(parsed)?);
                }
            }
            broker_args.insert("expectedImagePath".to_string(), Value::String(expected));
        }
        _ => bail!("Operation is not allowed."),
    }

    Ok(broker_args)
}

fn checked_expected_image_path(
    service_name: &str,
    obj: &Map<String, Value>,
    reader: &dyn ServiceReadBackend,
) -> Result<String> {
    let expected = reader.read_image_path(service_name)?;
    validate_image_path_arg(&expected)
        .map_err(|msg| anyhow::anyhow!("validation.failed: {msg}"))?;
    if let Some(supplied) = obj.get("expectedImagePath").and_then(Value::as_str) {
        if supplied != expected {
            bail!("Service ImagePath changed after approval.");
        }
    }
    Ok(expected)
}

fn extract_service_password(
    command: &str,
    obj: &mut Map<String, Value>,
) -> Result<Option<SecretBytes>> {
    if !matches!(command, "nssm-manager.install" | "nssm-manager.apply") {
        return Ok(None);
    }
    let Some(val) = obj.remove("password") else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    let Some(raw) = val.as_str() else {
        bail!("validation.failed: password must be a string.");
    };
    if raw.contains('\0') {
        bail!("validation.failed: password contains NUL character.");
    }
    if raw.is_empty() {
        return Ok(None);
    }
    Ok(Some(SecretBytes::from_utf8_secret(raw.to_string())))
}

fn read_configuration_arg(obj: &Map<String, Value>) -> Result<NssmServiceConfiguration> {
    let value = obj
        .get("configuration")
        .ok_or_else(|| anyhow::anyhow!("validation.failed: configuration is required."))?;
    serde_json::from_value(value.clone())
        .map_err(|e| anyhow::anyhow!("validation.failed: invalid configuration: {e}"))
}

fn required_string(obj: &Map<String, Value>, name: &str) -> Result<String> {
    let value = obj
        .get(name)
        .and_then(Value::as_str)
        .unwrap_or("");
    validate_required_arg(value, name)
        .map_err(|msg| anyhow::anyhow!("validation.failed: {msg}"))?;
    Ok(value.to_string())
}

/// Optional background unit runner.
///
/// NSSM Manager performs zero polling while idle: this task registers membership in
/// the per-`root` shared state and sleeps directly on `cancel.cancelled()`.
pub async fn run(root: PathBuf, unit: String, cancel: CancellationToken) -> Result<()> {
    if unit.trim().is_empty() || unit.contains('\0') {
        bail!("Invalid unit name.");
    }
    let state = root_state(&root);
    state.enter_unit(&unit);
    let _guard = UnitGuard { state, unit };
    cancel.cancelled().await;
    Ok(())
}

struct UnitGuard {
    state: std::sync::Arc<crate::state::RootState>,
    unit: String,
}

impl Drop for UnitGuard {
    fn drop(&mut self) {
        self.state.leave_unit(&self.unit);
    }
}
