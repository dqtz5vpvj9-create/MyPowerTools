//! Bounded, read-only elevated PID 4 `File` handle path sampling executor and IPC caller.
//!
//! Port of `MyPowerTools.Broker/SystemFileHandleDiagnostics.cs` and
//! `LocalLagCleaner.Runtime/ElevatedFileHandleDiagnosticClient.cs`.

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::audit::{AuditLog, BrokerAuditEntry};
use crate::json_util::{has_exact_keys, parse_strict_object};
use crate::protected::{
    contains_reparse_point, contains_reparse_point_within, ensure_no_reparse_point, fixed_hex_eq,
    is_gui_pe_executable, is_hex, is_reparse_point, is_trusted_broker, local_app_data_dir,
    normalize_lexical, paths_equal, reject_device_or_ads_path, rename_no_replace,
    resolve_broker_executable, resolve_system_executable, run_hidden_process, sha256_bytes,
    sha256_file, try_delete_file, write_new_file_synced,
};
use crate::time_util::{Timestamp, random_hex_token, validate_request_lifetime};

const MODULE_ID: &str = "local-lag-cleaner";
const ACTION_ID: &str = "system-file-handle-path-sample";
const MAX_REQUEST_BYTES: u64 = 64 * 1024;
const MAX_RESULT_BYTES: u64 = 4 * 1024 * 1024;
const MAX_FILTER_INSTANCES: usize = 4096;
const MAX_EXPECTED_FILE_HANDLES: u64 = 50_000_000;
const MAX_SAMPLES: usize = 512;
const GLOBAL_SEMAPHORE_NAME: &str = r"Global\MyPowerTools.SystemFileHandleDiagnostic.v1";

pub type FileHandlePathGroupSnapshot = PathGroupResult;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PathGroupResult {
    pub path_group: String,
    pub file_kind: String,
    pub sample_count: i32,
    pub sample_share_percent: f64,
    pub examples: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileSystemFilterInstanceSnapshot {
    pub filter_name: String,
    pub volume_name: String,
    pub altitude: String,
    pub instance_name: String,
    pub frame: String,
    pub volume_status: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemFileHandleAttribution {
    pub total_file_handles: u64,
    pub requested_samples: i32,
    pub attempted_samples: i32,
    pub duplicated_samples: i32,
    pub resolved_path_samples: i32,
    pub requires_administrator: bool,
    pub requires_kernel_driver: bool,
    pub native_error_code: i32,
    pub summary: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ElevatedFileHandleDiagnosticResult {
    pub attribution: SystemFileHandleAttribution,
    pub path_groups: Vec<PathGroupResult>,
    pub filter_instances: Vec<FileSystemFilterInstanceSnapshot>,
    pub debug_privilege_enabled: bool,
}

/// One resolved handle sample emitted by a [`SystemHandleProbe`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandleObservation {
    pub file_kind: String,
    pub path: String,
}

/// Result returned by a [`SystemHandleProbe`].
#[derive(Debug, Clone, PartialEq)]
pub struct HandleProbeOutput {
    pub total_file_handles: u64,
    pub requested_samples: i32,
    pub attempted_samples: i32,
    pub duplicated_samples: i32,
    pub resolved_path_samples: i32,
    pub debug_privilege_enabled: bool,
    pub requires_kernel_driver: bool,
    pub native_error_code: i32,
    pub summary: String,
    pub groups: Vec<PathGroupResult>,
    pub filter_instances: Vec<FileSystemFilterInstanceSnapshot>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HandleProbeError {
    Cancelled,
    Rejected(String),
}

/// Injectable probe backend so tests run deterministically without touching PID 4.
pub trait SystemHandleProbe: Send + Sync {
    fn sample(
        &self,
        file_type_index: u16,
        expected_file_handles: u64,
        maximum_samples: usize,
    ) -> Result<HandleProbeOutput, HandleProbeError>;
}

/// Execution context for [`SystemFileHandleDiagnosticExecutor`].
pub struct SystemFileHandleExecutionContext {
    pub probe: Arc<dyn SystemHandleProbe>,
    pub broker_executable_path: PathBuf,
    pub request_directory: PathBuf,
    pub now: Timestamp,
    pub require_windows: bool,
    pub use_named_semaphore: bool,
    pub reparse_stop_root: Option<PathBuf>,
}

impl SystemFileHandleExecutionContext {
    pub fn create_default() -> Result<Self, String> {
        let executable = crate::protected::current_executable_path()?;
        let request_directory = local_app_data_dir()
            .ok_or_else(|| "Windows LocalAppData directory is unavailable.".to_owned())?
            .join("MyPowerTools")
            .join("broker-requests")
            .join(MODULE_ID);
        Ok(Self {
            probe: Arc::new(LiveSystemHandleProbe),
            broker_executable_path: executable,
            request_directory,
            now: Timestamp::now_utc(),
            require_windows: true,
            use_named_semaphore: true,
            reparse_stop_root: None,
        })
    }
}

pub struct LiveSystemHandleProbe;

impl SystemHandleProbe for LiveSystemHandleProbe {
    fn sample(
        &self,
        file_type_index: u16,
        expected_file_handles: u64,
        maximum_samples: usize,
    ) -> Result<HandleProbeOutput, HandleProbeError> {
        #[cfg(windows)]
        {
            crate::win_native::sample_system_file_handles(
                file_type_index,
                expected_file_handles,
                maximum_samples,
            )
        }
        #[cfg(not(windows))]
        {
            let _ = (file_type_index, expected_file_handles, maximum_samples);
            Err(HandleProbeError::Rejected(
                "System file handle diagnostics require Windows.".to_owned(),
            ))
        }
    }
}

pub struct SystemFileHandleDiagnosticExecutor;

impl SystemFileHandleDiagnosticExecutor {
    /// Exit codes: `0` succeeded, `3` rejected, `4` busy, `5` cancelled.
    pub fn execute(
        arguments: &[String],
        audit: &AuditLog,
        context: &SystemFileHandleExecutionContext,
    ) -> i32 {
        let token = get_option_ci(arguments, "--token").unwrap_or("");
        let request_path = get_option_ci(arguments, "--request-file").unwrap_or("");
        let request_digest = get_option_ci(arguments, "--digest").unwrap_or("");
        let expected_broker_hash = get_option_ci(arguments, "--broker-sha256").unwrap_or("");
        let audit_id = random_hex_token(16).unwrap_or_else(|_| "0000000000000000".to_owned());

        let request = match read_and_validate_request(
            request_path,
            token,
            request_digest,
            expected_broker_hash,
            context,
        ) {
            Ok(req) => req,
            Err(reason) => {
                append_audit(audit, &audit_id, token, "rejected", &reason);
                return 3;
            }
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
                        token,
                        "busy",
                        "another diagnostic is active",
                    );
                    return 4;
                }
            }
        } else {
            None
        };
        #[cfg(not(windows))]
        let _ = GLOBAL_SEMAPHORE_NAME;

        let result = match context.probe.sample(
            request.file_type_index,
            request.expected_file_handles,
            request.maximum_samples,
        ) {
            Ok(output) => output,
            Err(HandleProbeError::Cancelled) => {
                append_audit(audit, &audit_id, token, "cancelled", "diagnostic cancelled");
                return 5;
            }
            Err(HandleProbeError::Rejected(reason)) => {
                append_audit(audit, &audit_id, token, "rejected", &reason);
                return 3;
            }
        };

        if let Err(reason) = write_result_atomic(
            &request.result_path,
            token,
            request_digest,
            &result,
            context.now,
        ) {
            append_audit(audit, &audit_id, token, "rejected", &reason);
            return 3;
        }

        append_audit(
            audit,
            &audit_id,
            token,
            "succeeded",
            &format!(
                "sampled={}; resolved={}",
                result.requested_samples, result.resolved_path_samples
            ),
        );
        0
    }
}

struct DiagnosticRequest {
    file_type_index: u16,
    expected_file_handles: u64,
    maximum_samples: usize,
    result_path: PathBuf,
}

fn read_and_validate_request(
    request_path: &str,
    token: &str,
    request_digest: &str,
    expected_broker_hash: &str,
    context: &SystemFileHandleExecutionContext,
) -> Result<DiagnosticRequest, String> {
    if context.require_windows && !cfg!(windows) {
        return Err("PlatformNotSupported".to_owned());
    }
    if !is_hex(token, 32) || !is_hex(request_digest, 64) || !is_hex(expected_broker_hash, 64) {
        return Err("InvalidData".to_owned());
    }
    let req_path = Path::new(request_path);
    if !req_path.is_absolute() || reject_device_or_ads_path(req_path).is_err() {
        return Err("InvalidData".to_owned());
    }

    let expected_dir = normalize_lexical(&context.request_directory);
    let full_req_path = normalize_lexical(req_path);
    let expected_parent_ok = full_req_path
        .parent()
        .is_some_and(|p| paths_equal(p, &expected_dir));
    let expected_file_ok = full_req_path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case(&format!("{token}.json")));
    let has_reparse = match &context.reparse_stop_root {
        Some(stop) => contains_reparse_point_within(stop, &full_req_path),
        None => contains_reparse_point(&full_req_path),
    };
    if !expected_parent_ok || !expected_file_ok || has_reparse {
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
        "fileTypeIndex",
        "expectedFileHandles",
        "maximumSamples",
        "broker",
    ];
    if !has_exact_keys(&root, ALLOWED)
        || root.get("schemaVersion").and_then(Value::as_i64) != Some(1)
        || root.get("token").and_then(Value::as_str) != Some(token)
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

    let file_type_index = root
        .get("fileTypeIndex")
        .and_then(Value::as_u64)
        .filter(|&v| (1..=u16::MAX as u64).contains(&v))
        .ok_or_else(|| "InvalidData".to_owned())? as u16;
    let expected_file_handles = root
        .get("expectedFileHandles")
        .and_then(Value::as_u64)
        .filter(|&v| (1..=MAX_EXPECTED_FILE_HANDLES).contains(&v))
        .ok_or_else(|| "InvalidData".to_owned())?;
    let maximum_samples = root
        .get("maximumSamples")
        .and_then(Value::as_u64)
        .filter(|&v| (1..=MAX_SAMPLES as u64).contains(&v))
        .ok_or_else(|| "InvalidData".to_owned())? as usize;

    let broker = root
        .get("broker")
        .and_then(Value::as_object)
        .filter(|obj| has_exact_keys(obj, &["path", "sha256"]))
        .ok_or_else(|| "InvalidData".to_owned())?;
    let approved_path_str = broker
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| "InvalidData".to_owned())?;
    let approved_hash = broker
        .get("sha256")
        .and_then(Value::as_str)
        .ok_or_else(|| "InvalidData".to_owned())?;
    let approved_path = Path::new(approved_path_str);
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

    Ok(DiagnosticRequest {
        file_type_index,
        expected_file_handles,
        maximum_samples,
        result_path: expected_dir.join(format!("{token}.result.json")),
    })
}

fn write_result_atomic(
    result_path: &Path,
    token: &str,
    request_digest: &str,
    result: &HandleProbeOutput,
    now: Timestamp,
) -> Result<(), String> {
    if result_path.exists() {
        return Err("InvalidData".to_owned());
    }
    let root = json!({
        "schemaVersion": 1,
        "token": token,
        "requestDigest": request_digest,
        "capturedAtUtc": now.to_rfc3339(),
        "totalFileHandles": result.total_file_handles,
        "requestedSamples": result.requested_samples,
        "attemptedSamples": result.attempted_samples,
        "duplicatedSamples": result.duplicated_samples,
        "resolvedPathSamples": result.resolved_path_samples,
        "debugPrivilegeEnabled": result.debug_privilege_enabled,
        "requiresKernelDriver": result.requires_kernel_driver,
        "nativeErrorCode": result.native_error_code,
        "summary": result.summary,
        "pathGroups": result.groups,
        "filterInstances": result.filter_instances,
    });
    let bytes = serde_json::to_vec_pretty(&root).map_err(|_| "JsonException".to_owned())?;
    if bytes.len() as u64 > MAX_RESULT_BYTES {
        return Err("InvalidData".to_owned());
    }
    let nonce = random_hex_token(16).map_err(|_| "IOException".to_owned())?;
    let temp = result_path.with_file_name(format!(
        "{}.{nonce}.tmp",
        result_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("result")
    ));
    let write_res =
        write_new_file_synced(&temp, &bytes).and_then(|()| rename_no_replace(&temp, result_path));
    if write_res.is_err() {
        try_delete_file(&temp);
        return Err("IOException".to_owned());
    }
    Ok(())
}

/// Groups raw handle observations into sorted path groups with top-3 distinct examples.
pub fn aggregate_observations(observations: &[HandleObservation]) -> Vec<PathGroupResult> {
    struct Acc {
        group_display: String,
        kind: String,
        count: usize,
        examples: Vec<String>,
        example_keys: Vec<String>,
    }
    let mut map: HashMap<(String, String), Acc> = HashMap::new();
    for obs in observations {
        let group = path_group(&obs.path);
        let key = (
            group.to_ascii_lowercase(),
            obs.file_kind.to_ascii_lowercase(),
        );
        let entry = map.entry(key).or_insert_with(|| Acc {
            group_display: group,
            kind: obs.file_kind.clone(),
            count: 0,
            examples: Vec::new(),
            example_keys: Vec::new(),
        });
        entry.count += 1;
        let path_key = obs.path.to_ascii_lowercase();
        if entry.examples.len() < 3 && !entry.example_keys.contains(&path_key) {
            entry.example_keys.push(path_key);
            entry.examples.push(obs.path.clone());
        }
    }
    let total = observations.len() as f64;
    let mut groups: Vec<PathGroupResult> = map
        .into_values()
        .map(|acc| PathGroupResult {
            path_group: acc.group_display,
            file_kind: acc.kind,
            sample_count: acc.count as i32,
            sample_share_percent: if total == 0.0 {
                0.0
            } else {
                ((acc.count as f64 * 100.0 / total) * 100.0).round() / 100.0
            },
            examples: acc.examples,
        })
        .collect();
    groups.sort_by(|a, b| {
        b.sample_count.cmp(&a.sample_count).then_with(|| {
            a.path_group
                .to_ascii_lowercase()
                .cmp(&b.path_group.to_ascii_lowercase())
        })
    });
    groups
}

/// Computes the privacy-preserving NT/DOS path prefix bucket matching legacy `PathGroup`.
pub fn path_group(path: &str) -> String {
    let normalized = path.replace('/', "\\");
    let parts: Vec<&str> = normalized
        .trim()
        .split('\\')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if parts.is_empty() {
        return "(empty)".to_owned();
    }
    let keep = if parts[0].eq_ignore_ascii_case("Device") {
        if parts.len() >= 2
            && (parts[1].eq_ignore_ascii_case("NamedPipe")
                || parts[1].eq_ignore_ascii_case("Mailslot"))
        {
            2.min(parts.len())
        } else if parts.len() >= 2 && parts[1].eq_ignore_ascii_case("Mup") {
            4.min(parts.len())
        } else {
            3.min(parts.len())
        }
    } else if parts[0].ends_with(':') || parts[0] != "?" {
        2.min(parts.len())
    } else {
        3.min(parts.len())
    };
    format!("\\{}", parts[..keep].join("\\"))
}

/// Replaces occurrences of `username` (case-insensitive ASCII) with `%USERNAME%`.
pub fn sanitize_path_with_user(value: &str, username: &str) -> String {
    if username.is_empty() {
        return value.to_owned();
    }
    let needle = username.to_ascii_lowercase();
    let mut out = String::with_capacity(value.len());
    let mut remaining = value;
    while !remaining.is_empty() {
        let lower = remaining.to_ascii_lowercase();
        if let Some(idx) = lower.find(&needle) {
            out.push_str(&remaining[..idx]);
            out.push_str("%USERNAME%");
            remaining = &remaining[idx + needle.len()..];
        } else {
            out.push_str(remaining);
            break;
        }
    }
    out
}

/// Parses `fltmc.exe instances` stdout (fixed-column or whitespace-separated), bounded at 4096 rows.
pub fn parse_fltmc_instances(
    output: &str,
    username: &str,
) -> Vec<FileSystemFilterInstanceSnapshot> {
    if output.len() > 1024 * 1024 {
        return Vec::new();
    }
    let lines: Vec<&str> = output
        .split(['\r', '\n'])
        .filter(|l| !l.is_empty())
        .collect();
    let header = lines
        .iter()
        .copied()
        .find(|l| l.trim_start().to_ascii_lowercase().starts_with("filter"));
    let col = |name: &str| -> Option<usize> {
        header.and_then(|h| h.to_ascii_lowercase().find(&name.to_ascii_lowercase()))
    };
    let vol_col = col("Volume Name");
    let alt_col = col("Altitude");
    let inst_col = col("Instance Name");
    let frame_col = col("Frame");
    let status_col = col("VlStatus");
    let fixed_cols = match (vol_col, alt_col, inst_col, frame_col, status_col) {
        (Some(v), Some(a), Some(i), Some(f), Some(s))
            if v > 0 && a > v && i > a && f > i && s > f =>
        {
            Some((v, a, i, f, s))
        }
        _ => None,
    };

    let mut rows = Vec::new();
    for raw in lines {
        let line = raw.trim_end();
        if line.starts_with('-') || line.trim_start().to_ascii_lowercase().starts_with("filter") {
            continue;
        }
        let (filter_name, volume_name, altitude, instance_name, frame, volume_status) =
            if let Some((v, a, i, f, s)) = fixed_cols {
                (
                    read_col(line, 0, v),
                    read_col(line, v, a),
                    read_col(line, a, i),
                    read_col(line, i, f),
                    read_col(line, f, s),
                    read_col(line, s, line.len()),
                )
            } else {
                let vals: Vec<&str> = line.split_whitespace().collect();
                if vals.len() < 5 {
                    continue;
                }
                (
                    vals[0].to_owned(),
                    vals[1].to_owned(),
                    vals[2].to_owned(),
                    vals[3].to_owned(),
                    vals[4].to_owned(),
                    vals.get(5).copied().unwrap_or("").to_owned(),
                )
            };
        if filter_name.is_empty()
            || volume_name.is_empty()
            || altitude.parse::<f64>().ok().is_none_or(|n| !n.is_finite())
        {
            continue;
        }
        rows.push(FileSystemFilterInstanceSnapshot {
            filter_name,
            volume_name: sanitize_path_with_user(&volume_name, username),
            altitude,
            instance_name,
            frame,
            volume_status,
        });
        if rows.len() >= MAX_FILTER_INSTANCES {
            break;
        }
    }
    rows
}

/// Reads live minifilter instances via `System32\fltmc.exe instances` with no console window.
#[cfg(windows)]
pub(crate) fn read_live_filter_instances() -> Vec<FileSystemFilterInstanceSnapshot> {
    let Ok(exe) = resolve_system_executable("fltmc.exe") else {
        return Vec::new();
    };
    let args = vec!["instances".to_owned()];
    let Ok((code, stdout, _)) = run_hidden_process(
        &exe,
        &args,
        exe.parent(),
        Duration::from_secs(15),
        1024 * 1024,
    ) else {
        return Vec::new();
    };
    if code != 0 {
        return Vec::new();
    }
    let user = std::env::var("USERNAME").unwrap_or_default();
    parse_fltmc_instances(&stdout, &user)
}

#[cfg(not(windows))]
#[allow(dead_code)]
fn _keep_imports_used() {
    let _ = (resolve_system_executable, run_hidden_process);
}

fn read_col(line: &str, start: usize, end: usize) -> String {
    if start >= line.len() || end <= start {
        return String::new();
    }
    let bytes = line.as_bytes();
    let clamped_end = end.min(bytes.len());
    String::from_utf8_lossy(&bytes[start..clamped_end])
        .trim()
        .to_owned()
}

/// IPC caller for `diagnostics file-handles`.
pub struct ElevatedFileHandleDiagnosticClient;

impl ElevatedFileHandleDiagnosticClient {
    /// Reads and validates a diagnostic result envelope against its originating token and digest.
    pub fn validate_and_read_result(
        result_path: &Path,
        token: &str,
        request_digest: &str,
    ) -> Result<ElevatedFileHandleDiagnosticResult, String> {
        if !result_path.is_file() || is_reparse_point(result_path) {
            return Err("Elevated broker produced no trusted diagnostic result.".to_owned());
        }
        let bytes = read_bounded(result_path, MAX_RESULT_BYTES)?;
        let text = std::str::from_utf8(&bytes)
            .map_err(|_| "Diagnostic result is not valid UTF-8.".to_owned())?;
        let root = parse_strict_object(text, 12)
            .map_err(|_| "Diagnostic result format is invalid.".to_owned())?;
        const RESULT_KEYS: &[&str] = &[
            "schemaVersion",
            "token",
            "requestDigest",
            "capturedAtUtc",
            "totalFileHandles",
            "requestedSamples",
            "attemptedSamples",
            "duplicatedSamples",
            "resolvedPathSamples",
            "debugPrivilegeEnabled",
            "requiresKernelDriver",
            "nativeErrorCode",
            "summary",
            "pathGroups",
            "filterInstances",
        ];
        if !has_exact_keys(&root, RESULT_KEYS)
            || root.get("schemaVersion").and_then(Value::as_i64) != Some(1)
            || root.get("token").and_then(Value::as_str) != Some(token)
            || !fixed_hex_eq(
                root.get("requestDigest")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
                request_digest,
            )
        {
            return Err("Diagnostic result does not match the current request.".to_owned());
        }

        let total = root
            .get("totalFileHandles")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let requested = root
            .get("requestedSamples")
            .and_then(Value::as_i64)
            .unwrap_or(0) as i32;
        let attempted = root
            .get("attemptedSamples")
            .and_then(Value::as_i64)
            .unwrap_or(0) as i32;
        let duplicated = root
            .get("duplicatedSamples")
            .and_then(Value::as_i64)
            .unwrap_or(0) as i32;
        let resolved = root
            .get("resolvedPathSamples")
            .and_then(Value::as_i64)
            .unwrap_or(0) as i32;
        let summary = root
            .get("summary")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let requires_kernel_driver = root
            .get("requiresKernelDriver")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let native_error_code = root
            .get("nativeErrorCode")
            .and_then(Value::as_i64)
            .unwrap_or(0) as i32;

        let protected_inaccessible = !requires_kernel_driver
            && native_error_code == 5
            && attempted == 0
            && duplicated == 0
            && resolved == 0;
        let counts_valid = if protected_inaccessible {
            (0..=MAX_SAMPLES as i32).contains(&requested) && (total > 0 || requested == 0)
        } else if requires_kernel_driver {
            total > 0
                && (1..=MAX_SAMPLES as i32).contains(&requested)
                && attempted == 0
                && duplicated == 0
                && resolved == 0
        } else {
            total > 0
                && (1..=MAX_SAMPLES as i32).contains(&requested)
                && attempted == requested
                && duplicated >= 0
                && duplicated <= attempted
                && resolved >= 0
                && resolved <= duplicated
        };
        if !counts_valid || summary.is_empty() || summary.len() > 4096 {
            return Err("Diagnostic result counts are inconsistent.".to_owned());
        }

        let mut path_groups = Vec::new();
        if let Some(arr) = root.get("pathGroups").and_then(Value::as_array) {
            for item in arr {
                let obj = item
                    .as_object()
                    .ok_or_else(|| "Diagnostic path group entry is invalid.".to_owned())?;
                let examples = obj
                    .get("examples")
                    .and_then(Value::as_array)
                    .map(|list| {
                        list.iter()
                            .filter_map(Value::as_str)
                            .filter(|s| !s.trim().is_empty())
                            .take(3)
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                let sample_count = obj
                    .get("sampleCount")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| "Diagnostic path group sampleCount is invalid.".to_owned())?
                    as i32;
                let sample_share_percent = obj
                    .get("sampleSharePercent")
                    .and_then(Value::as_f64)
                    .filter(|v| v.is_finite() && *v >= 0.0 && *v <= 100.0)
                    .ok_or_else(|| {
                        "Diagnostic path group sampleSharePercent is invalid.".to_owned()
                    })?;
                if sample_count < 0 {
                    return Err("Diagnostic path group sampleCount is negative.".to_owned());
                }
                path_groups.push(PathGroupResult {
                    path_group: obj
                        .get("pathGroup")
                        .and_then(Value::as_str)
                        .unwrap_or("(unknown)")
                        .to_owned(),
                    file_kind: obj
                        .get("fileKind")
                        .and_then(Value::as_str)
                        .unwrap_or("Unknown")
                        .to_owned(),
                    sample_count,
                    sample_share_percent,
                    examples,
                });
                if path_groups.len() > MAX_SAMPLES {
                    return Err("Diagnostic path group count exceeded safety limit.".to_owned());
                }
            }
        }

        let mut filter_instances = Vec::new();
        if let Some(arr) = root.get("filterInstances").and_then(Value::as_array) {
            for item in arr {
                let obj = item
                    .as_object()
                    .ok_or_else(|| "Diagnostic minifilter entry is invalid.".to_owned())?;
                filter_instances.push(FileSystemFilterInstanceSnapshot {
                    filter_name: obj
                        .get("filterName")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    volume_name: obj
                        .get("volumeName")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    altitude: obj
                        .get("altitude")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    instance_name: obj
                        .get("instanceName")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    frame: obj
                        .get("frame")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    volume_status: obj
                        .get("volumeStatus")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                });
                if filter_instances.len() > MAX_FILTER_INSTANCES {
                    return Err("Minifilter instance count exceeded safety limit.".to_owned());
                }
            }
        }

        Ok(ElevatedFileHandleDiagnosticResult {
            attribution: SystemFileHandleAttribution {
                total_file_handles: total,
                requested_samples: requested,
                attempted_samples: attempted,
                duplicated_samples: duplicated,
                resolved_path_samples: resolved,
                requires_administrator: protected_inaccessible,
                requires_kernel_driver,
                native_error_code,
                summary,
            },
            path_groups,
            filter_instances,
            debug_privilege_enabled: root
                .get("debugPrivilegeEnabled")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        })
    }

    /// Runs the file-handle diagnostic end-to-end with the current process token using the
    /// prevalidated fixed Rust broker GUI executable.
    #[cfg(windows)]
    pub fn run_elevated(
        file_type_index: u16,
        expected_file_handles: u64,
        maximum_samples: usize,
    ) -> Result<ElevatedFileHandleDiagnosticResult, String> {
        if file_type_index == 0
            || expected_file_handles == 0
            || !(1..=MAX_SAMPLES).contains(&maximum_samples)
        {
            return Err("File handle diagnostic arguments are out of bounds.".to_owned());
        }
        let broker_path = resolve_broker_executable()?;
        is_trusted_broker(&broker_path)?;
        let name_ok = broker_path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case(crate::protected::RUST_BROKER_FILE_NAME));
        if !name_ok {
            return Err(
                "Broker binary must be the fixed Rust mpt-broker.exe executable.".to_owned(),
            );
        }
        if !is_gui_pe_executable(&broker_path)? {
            return Err("Broker binary is not a Windows GUI executable.".to_owned());
        }
        let broker_hash = sha256_file(&broker_path)
            .map_err(|e| format!("Failed to hash broker executable: {e}"))?;
        let req_dir = local_app_data_dir()
            .ok_or_else(|| "Windows LocalAppData directory is unavailable.".to_owned())?
            .join("MyPowerTools")
            .join("broker-requests")
            .join(MODULE_ID);
        fs::create_dir_all(&req_dir).map_err(|e| format!("Failed to create request dir: {e}"))?;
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
            "fileTypeIndex": file_type_index,
            "expectedFileHandles": expected_file_handles,
            "maximumSamples": maximum_samples,
            "broker": {
                "path": broker_path.to_string_lossy(),
                "sha256": broker_hash,
            }
        });
        let bytes = serde_json::to_vec_pretty(&payload).map_err(|e| e.to_string())?;
        if bytes.len() as u64 > MAX_REQUEST_BYTES {
            return Err("Diagnostic request exceeded size limit.".to_owned());
        }
        let digest = sha256_bytes(&bytes);
        write_new_file_synced(&req_path, &bytes).map_err(|e| e.to_string())?;

        let args = vec![
            "diagnostics".to_owned(),
            "file-handles".to_owned(),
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
            Ok(0) => Self::validate_and_read_result(&res_path, &token, &digest),
            Ok(code) => Err(format!("Broker rejected diagnostic (exit code {code}).")),
            Err(err) => Err(err),
        };
        try_delete_file(&req_path);
        try_delete_file(&res_path);
        outcome
    }

    #[cfg(not(windows))]
    pub fn run_elevated(
        _file_type_index: u16,
        _expected_file_handles: u64,
        _maximum_samples: usize,
    ) -> Result<ElevatedFileHandleDiagnosticResult, String> {
        let _ = (
            ensure_no_reparse_point,
            is_gui_pe_executable,
            is_trusted_broker,
            resolve_broker_executable,
            fs::create_dir_all,
        );
        Err("Elevated file handle diagnostics require Windows.".to_owned())
    }
}

fn append_audit(audit: &AuditLog, audit_id: &str, token: &str, result: &str, detail: &str) {
    let scope = if token.trim().is_empty() {
        "invalid"
    } else {
        &token[..token.len().min(8)]
    };
    audit.append(&BrokerAuditEntry::with_id(
        audit_id,
        MODULE_ID,
        ACTION_ID,
        "elevated",
        scope,
        "Bounded read-only PID 4 File path sampling",
        true,
        result,
        detail,
    ));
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

fn get_option_ci<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    let idx = args.iter().position(|a| a.eq_ignore_ascii_case(name))?;
    args.get(idx + 1).map(String::as_str)
}
