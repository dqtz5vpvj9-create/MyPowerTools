//! Elevated NSSM service approval executor and IPC caller.
//!
//! Port of `MyPowerTools.ElevatedBroker/NssmServiceApprovalExecutor.cs` and
//! `NssmManager.Runtime/NssmElevatedClient.cs`.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::audit::{AuditLog, BrokerAuditEntry};
use crate::json_util::{find_disallowed_key, has_exact_keys, parse_strict_object};
use crate::protected::{
    already_matches_sha256, common_app_data_dir, contains_reparse_point,
    contains_reparse_point_within, ensure_no_reparse_point,
    ensure_no_reparse_point_on_existing_ancestor, fixed_bytes_eq, fixed_hex_eq, is_gui_pe_executable,
    is_hex, is_protected_location, is_reparse_point, is_trusted_broker, local_app_data_dir,
    normalize_lexical, paths_equal, reject_device_or_ads_path, rename_replace,
    resolve_broker_executable, sha256_bytes, sha256_file, sha256_file_raw, try_delete_file,
    write_new_file_synced,
};
use crate::time_util::{Timestamp, ZeroizingSecret, random_hex_token, validate_request_lifetime};

const MODULE_ID: &str = "nssm-manager";
const MAX_REQUEST_BYTES: u64 = 1024 * 1024;
const MAX_RESULT_BYTES: u64 = 1024 * 1024;
const MAX_SNAPSHOT_BYTES: u64 = 4 * 1024 * 1024;
const NSSM_VERSION_DIR: &str = "2.24.101";
const NSSM_EXE_NAME: &str = "nssm-manager.exe";
const SECRET_PIPE_PREFIX: &str = "mpt-nssm-secret-";

/// Exact nine approved NSSM operations and their strict per-operation argument allowlists.
pub const OPERATION_ALLOWLIST: &[(&str, &[&str])] = &[
    (
        "nssm-manager.install",
        &["configuration", "executablePath", "passwordPipe"],
    ),
    (
        "nssm-manager.apply",
        &["configuration", "expectedImagePath", "passwordPipe"],
    ),
    ("nssm-manager.remove", &["serviceName", "expectedImagePath"]),
    (
        "nssm-manager.control",
        &[
            "serviceName",
            "action",
            "startArguments",
            "expectedImagePath",
        ],
    ),
    (
        "nssm-manager.migrate",
        &["serviceName", "executablePath", "expectedImagePath"],
    ),
    (
        "nssm-manager.registry-set",
        &[
            "serviceName",
            "parameter",
            "subparameter",
            "values",
            "expectedImagePath",
            "passwordPipe",
        ],
    ),
    (
        "nssm-manager.registry-reset",
        &[
            "serviceName",
            "parameter",
            "subparameter",
            "expectedImagePath",
        ],
    ),
    (
        "nssm-manager.imagepath",
        &["serviceName", "imagePath", "expectedImagePath"],
    ),
    (
        "nssm-manager.rollback",
        &["serviceName", "expectedImagePath"],
    ),
];

/// All 49 known NSSM settings (parity with `NssmSettings.cs`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NssmParamKind {
    String,
    ExpandString,
    Dword,
    MultiString,
    ExitAction,
    Hook,
    Affinity,
    Priority,
    Native,
}

#[derive(Debug, Clone, Copy)]
pub struct NssmParamDescriptor {
    pub name: &'static str,
    pub kind: NssmParamKind,
    pub native: bool,
    pub additional_crlf: bool,
}

pub const NSSM_SETTINGS: &[NssmParamDescriptor] = &[
    NssmParamDescriptor {
        name: "Application",
        kind: NssmParamKind::ExpandString,
        native: false,
        additional_crlf: false,
    },
    NssmParamDescriptor {
        name: "AppParameters",
        kind: NssmParamKind::ExpandString,
        native: false,
        additional_crlf: false,
    },
    NssmParamDescriptor {
        name: "AppDirectory",
        kind: NssmParamKind::ExpandString,
        native: false,
        additional_crlf: false,
    },
    NssmParamDescriptor {
        name: "AppExit",
        kind: NssmParamKind::ExitAction,
        native: false,
        additional_crlf: false,
    },
    NssmParamDescriptor {
        name: "AppEvents",
        kind: NssmParamKind::Hook,
        native: false,
        additional_crlf: false,
    },
    NssmParamDescriptor {
        name: "AppAffinity",
        kind: NssmParamKind::Affinity,
        native: false,
        additional_crlf: false,
    },
    NssmParamDescriptor {
        name: "AppEnvironment",
        kind: NssmParamKind::MultiString,
        native: false,
        additional_crlf: true,
    },
    NssmParamDescriptor {
        name: "AppEnvironmentExtra",
        kind: NssmParamKind::MultiString,
        native: false,
        additional_crlf: true,
    },
    NssmParamDescriptor {
        name: "AppNoConsole",
        kind: NssmParamKind::Dword,
        native: false,
        additional_crlf: false,
    },
    NssmParamDescriptor {
        name: "AppPriority",
        kind: NssmParamKind::Priority,
        native: false,
        additional_crlf: false,
    },
    NssmParamDescriptor {
        name: "AppRestartDelay",
        kind: NssmParamKind::Dword,
        native: false,
        additional_crlf: false,
    },
    NssmParamDescriptor {
        name: "AppStdin",
        kind: NssmParamKind::ExpandString,
        native: false,
        additional_crlf: false,
    },
    NssmParamDescriptor {
        name: "AppStdinShareMode",
        kind: NssmParamKind::Dword,
        native: false,
        additional_crlf: false,
    },
    NssmParamDescriptor {
        name: "AppStdinCreationDisposition",
        kind: NssmParamKind::Dword,
        native: false,
        additional_crlf: false,
    },
    NssmParamDescriptor {
        name: "AppStdinFlagsAndAttributes",
        kind: NssmParamKind::Dword,
        native: false,
        additional_crlf: false,
    },
    NssmParamDescriptor {
        name: "AppStdout",
        kind: NssmParamKind::ExpandString,
        native: false,
        additional_crlf: false,
    },
    NssmParamDescriptor {
        name: "AppStdoutShareMode",
        kind: NssmParamKind::Dword,
        native: false,
        additional_crlf: false,
    },
    NssmParamDescriptor {
        name: "AppStdoutCreationDisposition",
        kind: NssmParamKind::Dword,
        native: false,
        additional_crlf: false,
    },
    NssmParamDescriptor {
        name: "AppStdoutFlagsAndAttributes",
        kind: NssmParamKind::Dword,
        native: false,
        additional_crlf: false,
    },
    NssmParamDescriptor {
        name: "AppStdoutCopyAndTruncate",
        kind: NssmParamKind::Dword,
        native: false,
        additional_crlf: false,
    },
    NssmParamDescriptor {
        name: "AppStderr",
        kind: NssmParamKind::ExpandString,
        native: false,
        additional_crlf: false,
    },
    NssmParamDescriptor {
        name: "AppStderrShareMode",
        kind: NssmParamKind::Dword,
        native: false,
        additional_crlf: false,
    },
    NssmParamDescriptor {
        name: "AppStderrCreationDisposition",
        kind: NssmParamKind::Dword,
        native: false,
        additional_crlf: false,
    },
    NssmParamDescriptor {
        name: "AppStderrFlagsAndAttributes",
        kind: NssmParamKind::Dword,
        native: false,
        additional_crlf: false,
    },
    NssmParamDescriptor {
        name: "AppStderrCopyAndTruncate",
        kind: NssmParamKind::Dword,
        native: false,
        additional_crlf: false,
    },
    NssmParamDescriptor {
        name: "AppStopMethodSkip",
        kind: NssmParamKind::Dword,
        native: false,
        additional_crlf: false,
    },
    NssmParamDescriptor {
        name: "AppStopMethodConsole",
        kind: NssmParamKind::Dword,
        native: false,
        additional_crlf: false,
    },
    NssmParamDescriptor {
        name: "AppStopMethodWindow",
        kind: NssmParamKind::Dword,
        native: false,
        additional_crlf: false,
    },
    NssmParamDescriptor {
        name: "AppStopMethodThreads",
        kind: NssmParamKind::Dword,
        native: false,
        additional_crlf: false,
    },
    NssmParamDescriptor {
        name: "AppKillProcessTree",
        kind: NssmParamKind::Dword,
        native: false,
        additional_crlf: false,
    },
    NssmParamDescriptor {
        name: "AppThrottle",
        kind: NssmParamKind::Dword,
        native: false,
        additional_crlf: false,
    },
    NssmParamDescriptor {
        name: "AppRedirectHook",
        kind: NssmParamKind::Dword,
        native: false,
        additional_crlf: false,
    },
    NssmParamDescriptor {
        name: "AppRotateFiles",
        kind: NssmParamKind::Dword,
        native: false,
        additional_crlf: false,
    },
    NssmParamDescriptor {
        name: "AppRotateOnline",
        kind: NssmParamKind::Dword,
        native: false,
        additional_crlf: false,
    },
    NssmParamDescriptor {
        name: "AppRotateSeconds",
        kind: NssmParamKind::Dword,
        native: false,
        additional_crlf: false,
    },
    NssmParamDescriptor {
        name: "AppRotateBytes",
        kind: NssmParamKind::Dword,
        native: false,
        additional_crlf: false,
    },
    NssmParamDescriptor {
        name: "AppRotateBytesHigh",
        kind: NssmParamKind::Dword,
        native: false,
        additional_crlf: false,
    },
    NssmParamDescriptor {
        name: "AppRotateDelay",
        kind: NssmParamKind::Dword,
        native: false,
        additional_crlf: false,
    },
    NssmParamDescriptor {
        name: "AppTimestampLog",
        kind: NssmParamKind::Dword,
        native: false,
        additional_crlf: false,
    },
    NssmParamDescriptor {
        name: "DependOnGroup",
        kind: NssmParamKind::Native,
        native: true,
        additional_crlf: true,
    },
    NssmParamDescriptor {
        name: "DependOnService",
        kind: NssmParamKind::Native,
        native: true,
        additional_crlf: true,
    },
    NssmParamDescriptor {
        name: "Description",
        kind: NssmParamKind::Native,
        native: true,
        additional_crlf: false,
    },
    NssmParamDescriptor {
        name: "DisplayName",
        kind: NssmParamKind::Native,
        native: true,
        additional_crlf: false,
    },
    NssmParamDescriptor {
        name: "Environment",
        kind: NssmParamKind::Native,
        native: true,
        additional_crlf: true,
    },
    NssmParamDescriptor {
        name: "ImagePath",
        kind: NssmParamKind::Native,
        native: true,
        additional_crlf: false,
    },
    NssmParamDescriptor {
        name: "ObjectName",
        kind: NssmParamKind::Native,
        native: true,
        additional_crlf: false,
    },
    NssmParamDescriptor {
        name: "Name",
        kind: NssmParamKind::Native,
        native: true,
        additional_crlf: false,
    },
    NssmParamDescriptor {
        name: "Start",
        kind: NssmParamKind::Native,
        native: true,
        additional_crlf: false,
    },
    NssmParamDescriptor {
        name: "Type",
        kind: NssmParamKind::Native,
        native: true,
        additional_crlf: false,
    },
];

pub fn find_nssm_setting(name: &str) -> Option<&'static NssmParamDescriptor> {
    NSSM_SETTINGS
        .iter()
        .find(|item| item.name.eq_ignore_ascii_case(name))
}

/// Wire error matching `NssmManager.Runtime.NssmElevatedOperationException`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NssmElevatedOperationException {
    pub operation: String,
    pub message: String,
    pub remote_exception_type: String,
    pub native_error_code: Option<i32>,
}

impl std::fmt::Display for NssmElevatedOperationException {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.operation, self.message)
    }
}

impl std::error::Error for NssmElevatedOperationException {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum NssmExitAction {
    #[default]
    Restart,
    Ignore,
    Exit,
    Suicide,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum NssmStartupType {
    #[default]
    Automatic,
    DelayedAutomatic,
    Manual,
    Disabled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum NssmServiceState {
    #[default]
    Unknown,
    Stopped,
    StartPending,
    StopPending,
    Running,
    ContinuePending,
    PausePending,
    Paused,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NssmExitRule {
    pub exit_code: Option<u32>,
    pub action: NssmExitAction,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NssmHook {
    pub event: String,
    pub action: String,
    pub command: String,
}

fn default_service_account() -> String {
    "LocalSystem".to_owned()
}
fn default_priority() -> String {
    "NORMAL_PRIORITY_CLASS".to_owned()
}
fn default_affinity() -> String {
    "All".to_owned()
}
fn default_true() -> bool {
    true
}
fn default_stdin_share() -> u32 {
    2
}
fn default_stdout_share() -> u32 {
    3
}
fn default_stdin_disp() -> u32 {
    3
}
fn default_stdout_disp() -> u32 {
    4
}
fn default_flags() -> u32 {
    128
}
fn default_1500() -> u32 {
    1500
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NssmServiceConfiguration {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub display_name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub application: String,
    #[serde(default)]
    pub app_parameters: String,
    #[serde(default)]
    pub app_directory: String,
    #[serde(default = "default_service_account")]
    pub service_account: String,
    #[serde(default)]
    pub startup_type: NssmStartupType,
    #[serde(default)]
    pub interactive: bool,
    #[serde(default)]
    pub depend_on_service: Vec<String>,
    #[serde(default)]
    pub depend_on_group: Vec<String>,
    #[serde(default)]
    pub service_environment: Vec<String>,
    #[serde(default)]
    pub environment: Vec<String>,
    #[serde(default)]
    pub environment_extra: Vec<String>,
    #[serde(default)]
    pub app_stdin: String,
    #[serde(default)]
    pub app_stdout: String,
    #[serde(default)]
    pub app_stderr: String,
    #[serde(default = "default_stdin_share")]
    pub app_stdin_share_mode: u32,
    #[serde(default = "default_stdout_share")]
    pub app_stdout_share_mode: u32,
    #[serde(default = "default_stdout_share")]
    pub app_stderr_share_mode: u32,
    #[serde(default = "default_stdin_disp")]
    pub app_stdin_creation_disposition: u32,
    #[serde(default = "default_stdout_disp")]
    pub app_stdout_creation_disposition: u32,
    #[serde(default = "default_stdout_disp")]
    pub app_stderr_creation_disposition: u32,
    #[serde(default = "default_flags")]
    pub app_stdin_flags_and_attributes: u32,
    #[serde(default = "default_flags")]
    pub app_stdout_flags_and_attributes: u32,
    #[serde(default = "default_flags")]
    pub app_stderr_flags_and_attributes: u32,
    #[serde(default)]
    pub app_stdout_copy_and_truncate: bool,
    #[serde(default)]
    pub app_stderr_copy_and_truncate: bool,
    #[serde(default)]
    pub redirect_hook_output: bool,
    #[serde(default)]
    pub rotate_files: bool,
    #[serde(default)]
    pub rotate_online: bool,
    #[serde(default)]
    pub rotate_seconds: u32,
    #[serde(default)]
    pub rotate_bytes: u64,
    #[serde(default)]
    pub rotate_delay_milliseconds: u32,
    #[serde(default)]
    pub timestamp_log: bool,
    #[serde(default)]
    pub restart_delay_milliseconds: u32,
    #[serde(default = "default_1500")]
    pub throttle_delay_milliseconds: u32,
    #[serde(default)]
    pub stop_method_skip: u32,
    #[serde(default = "default_1500")]
    pub stop_method_console_milliseconds: u32,
    #[serde(default = "default_1500")]
    pub stop_method_window_milliseconds: u32,
    #[serde(default = "default_1500")]
    pub stop_method_threads_milliseconds: u32,
    #[serde(default = "default_true")]
    pub kill_process_tree: bool,
    #[serde(default)]
    pub no_console: bool,
    #[serde(default = "default_priority")]
    pub priority: String,
    #[serde(default = "default_affinity")]
    pub affinity: String,
    #[serde(default)]
    pub default_exit_action: NssmExitAction,
    #[serde(default)]
    pub exit_rules: Vec<NssmExitRule>,
    #[serde(default)]
    pub hooks: Vec<NssmHook>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NssmServiceSnapshot {
    pub name: String,
    pub display_name: String,
    pub description: String,
    pub application: String,
    pub image_path: String,
    pub state: NssmServiceState,
    pub startup_type: NssmStartupType,
    pub process_id: u32,
    pub is_nssm_compatible: bool,
    pub is_managed_by_csharp: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NssmRegistryValueSnapshot {
    pub name: String,
    pub kind: i32,
    pub string_value: Option<String>,
    pub multi_string_value: Option<Vec<String>>,
    pub dword_value: Option<u32>,
    pub binary_value: Option<Vec<u8>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NssmRegistryKeySnapshot {
    pub relative_path: String,
    pub values: Vec<NssmRegistryValueSnapshot>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NssmMigrationSnapshot {
    pub schema_version: i32,
    pub service_name: String,
    pub original_image_path: String,
    pub configuration: NssmServiceConfiguration,
    pub created_at: String,
    #[serde(default)]
    pub state: NssmServiceState,
    #[serde(default)]
    pub registry_keys: Option<Vec<NssmRegistryKeySnapshot>>,
}

/// Validated root request envelope returned by [`validate_root`].
#[derive(Debug, Clone)]
pub struct NssmValidatedRequest {
    pub operation: String,
    pub arguments: Map<String, Value>,
}

/// Structured error carried inside failed NSSM result envelopes.
#[derive(Debug, Clone)]
pub struct NssmExecError {
    pub exception_type: String,
    pub message: String,
    pub native_error_code: Option<i32>,
}

impl NssmExecError {
    pub fn invalid_data(msg: impl Into<String>) -> Self {
        Self {
            exception_type: "System.IO.InvalidDataException".to_owned(),
            message: msg.into(),
            native_error_code: None,
        }
    }

    pub fn invalid_op(msg: impl Into<String>) -> Self {
        Self {
            exception_type: "System.InvalidOperationException".to_owned(),
            message: msg.into(),
            native_error_code: None,
        }
    }

    pub fn unauthorized(msg: impl Into<String>) -> Self {
        Self {
            exception_type: "System.UnauthorizedAccessException".to_owned(),
            message: msg.into(),
            native_error_code: None,
        }
    }

    pub fn argument(msg: impl Into<String>) -> Self {
        Self {
            exception_type: "System.ArgumentException".to_owned(),
            message: msg.into(),
            native_error_code: None,
        }
    }

    pub fn win32(code: i32, msg: impl Into<String>) -> Self {
        Self {
            exception_type: "System.ComponentModel.Win32Exception".to_owned(),
            message: msg.into(),
            native_error_code: Some(code),
        }
    }

    pub fn platform(msg: impl Into<String>) -> Self {
        Self {
            exception_type: "System.PlatformNotSupportedException".to_owned(),
            message: msg.into(),
            native_error_code: None,
        }
    }
}

/// Injectable backend covering SCM, NSSM registry parameters, migration snapshots, and
/// secret pipe transport so unit tests never touch HKLM, SCM, or ProgramData.
pub trait NssmServiceBackend: Send + Sync {
    fn service_exists(&self, service_name: &str) -> bool;
    fn read_image_path(&self, service_name: &str) -> Result<String, NssmExecError>;
    fn query(&self, service_name: &str) -> Result<NssmServiceSnapshot, NssmExecError>;
    fn create_event_source(&self, executable_path: &Path) -> Result<(), NssmExecError>;
    fn install(
        &self,
        config: &NssmServiceConfiguration,
        password: Option<&ZeroizingSecret>,
        executable_path: &Path,
    ) -> Result<(), NssmExecError>;
    fn capture_snapshot(
        &self,
        service_name: &str,
        state: NssmServiceState,
    ) -> Result<NssmMigrationSnapshot, NssmExecError>;
    fn change(
        &self,
        config: &NssmServiceConfiguration,
        password: Option<&ZeroizingSecret>,
    ) -> Result<(), NssmExecError>;
    fn restore_snapshot(&self, snapshot: &NssmMigrationSnapshot) -> Result<(), NssmExecError>;
    fn delete(&self, service_name: &str) -> Result<(), NssmExecError>;
    fn control(
        &self,
        service_name: &str,
        action: &str,
        start_args: Option<&[String]>,
    ) -> Result<NssmServiceSnapshot, NssmExecError>;
    fn migrate(&self, service_name: &str, executable_path: &Path) -> Result<(), NssmExecError>;
    fn set_registry_parameter(
        &self,
        service_name: &str,
        parameter: &str,
        subparameter: Option<&str>,
        value: Option<&str>,
    ) -> Result<i32, NssmExecError>;
    fn set_object_name_secure(
        &self,
        service_name: &str,
        subparameter: Option<&str>,
        password: &ZeroizingSecret,
    ) -> Result<i32, NssmExecError>;
    fn change_image_path(&self, service_name: &str, image_path: &str) -> Result<(), NssmExecError>;
    fn read_password_from_pipe(&self, pipe_name: &str) -> Result<ZeroizingSecret, NssmExecError>;
    fn materialize_protected_executable(&self, source: &Path) -> Result<PathBuf, NssmExecError>;
    fn validate_protected_image_path(&self, raw_image_path: &str) -> Result<String, NssmExecError>;
    fn migration_snapshot_path(
        &self,
        service_name: &str,
        create_dir: bool,
    ) -> Result<PathBuf, NssmExecError>;
}

/// Real Windows backend calling Win32 SCM, Registry, LSA, DPAPI, and DACL APIs directly.
pub struct WindowsNssmBackend;

impl NssmServiceBackend for WindowsNssmBackend {
    fn service_exists(&self, service_name: &str) -> bool {
        #[cfg(windows)]
        {
            crate::win_native::nssm_service_exists(service_name)
        }
        #[cfg(not(windows))]
        {
            let _ = service_name;
            false
        }
    }

    fn read_image_path(&self, service_name: &str) -> Result<String, NssmExecError> {
        #[cfg(windows)]
        {
            crate::win_native::nssm_read_image_path(service_name)
        }
        #[cfg(not(windows))]
        {
            let _ = service_name;
            Err(NssmExecError::platform(
                "NSSM service operations require Windows.",
            ))
        }
    }

    fn query(&self, service_name: &str) -> Result<NssmServiceSnapshot, NssmExecError> {
        #[cfg(windows)]
        {
            crate::win_native::nssm_query_service(service_name)
        }
        #[cfg(not(windows))]
        {
            let _ = service_name;
            Err(NssmExecError::platform(
                "NSSM service operations require Windows.",
            ))
        }
    }

    fn create_event_source(&self, executable_path: &Path) -> Result<(), NssmExecError> {
        #[cfg(windows)]
        {
            crate::win_native::nssm_create_event_source(executable_path)
        }
        #[cfg(not(windows))]
        {
            let _ = executable_path;
            Err(NssmExecError::platform(
                "NSSM service operations require Windows.",
            ))
        }
    }

    fn install(
        &self,
        config: &NssmServiceConfiguration,
        password: Option<&ZeroizingSecret>,
        executable_path: &Path,
    ) -> Result<(), NssmExecError> {
        #[cfg(windows)]
        {
            crate::win_native::nssm_install_service(config, password, executable_path)
        }
        #[cfg(not(windows))]
        {
            let _ = (config, password, executable_path);
            Err(NssmExecError::platform(
                "NSSM service operations require Windows.",
            ))
        }
    }

    fn capture_snapshot(
        &self,
        service_name: &str,
        state: NssmServiceState,
    ) -> Result<NssmMigrationSnapshot, NssmExecError> {
        #[cfg(windows)]
        {
            crate::win_native::nssm_capture_snapshot(service_name, state)
        }
        #[cfg(not(windows))]
        {
            let _ = (service_name, state);
            Err(NssmExecError::platform(
                "NSSM service operations require Windows.",
            ))
        }
    }

    fn change(
        &self,
        config: &NssmServiceConfiguration,
        password: Option<&ZeroizingSecret>,
    ) -> Result<(), NssmExecError> {
        #[cfg(windows)]
        {
            crate::win_native::nssm_change_service(config, password)
        }
        #[cfg(not(windows))]
        {
            let _ = (config, password);
            Err(NssmExecError::platform(
                "NSSM service operations require Windows.",
            ))
        }
    }

    fn restore_snapshot(&self, snapshot: &NssmMigrationSnapshot) -> Result<(), NssmExecError> {
        #[cfg(windows)]
        {
            crate::win_native::nssm_restore_snapshot(snapshot)
        }
        #[cfg(not(windows))]
        {
            let _ = snapshot;
            Err(NssmExecError::platform(
                "NSSM service operations require Windows.",
            ))
        }
    }

    fn delete(&self, service_name: &str) -> Result<(), NssmExecError> {
        #[cfg(windows)]
        {
            crate::win_native::nssm_delete_service(service_name)
        }
        #[cfg(not(windows))]
        {
            let _ = service_name;
            Err(NssmExecError::platform(
                "NSSM service operations require Windows.",
            ))
        }
    }

    fn control(
        &self,
        service_name: &str,
        action: &str,
        start_args: Option<&[String]>,
    ) -> Result<NssmServiceSnapshot, NssmExecError> {
        #[cfg(windows)]
        {
            crate::win_native::nssm_control_service(service_name, action, start_args)
        }
        #[cfg(not(windows))]
        {
            let _ = (service_name, action, start_args);
            Err(NssmExecError::platform(
                "NSSM service operations require Windows.",
            ))
        }
    }

    fn migrate(&self, service_name: &str, executable_path: &Path) -> Result<(), NssmExecError> {
        #[cfg(windows)]
        {
            let quoted = quote_windows_argument(&executable_path.to_string_lossy());
            crate::win_native::nssm_change_image_path(service_name, &quoted)
        }
        #[cfg(not(windows))]
        {
            let _ = (service_name, executable_path);
            Err(NssmExecError::platform(
                "NSSM service operations require Windows.",
            ))
        }
    }

    fn set_registry_parameter(
        &self,
        service_name: &str,
        parameter: &str,
        subparameter: Option<&str>,
        value: Option<&str>,
    ) -> Result<i32, NssmExecError> {
        #[cfg(windows)]
        {
            crate::win_native::nssm_set_parameter(service_name, parameter, subparameter, value)
        }
        #[cfg(not(windows))]
        {
            let _ = (service_name, parameter, subparameter, value);
            Err(NssmExecError::platform(
                "NSSM service operations require Windows.",
            ))
        }
    }

    fn set_object_name_secure(
        &self,
        service_name: &str,
        subparameter: Option<&str>,
        password: &ZeroizingSecret,
    ) -> Result<i32, NssmExecError> {
        #[cfg(windows)]
        {
            crate::win_native::nssm_set_object_name_secure(service_name, subparameter, password)
        }
        #[cfg(not(windows))]
        {
            let _ = (service_name, subparameter, password);
            Err(NssmExecError::platform(
                "NSSM service operations require Windows.",
            ))
        }
    }

    fn change_image_path(&self, service_name: &str, image_path: &str) -> Result<(), NssmExecError> {
        #[cfg(windows)]
        {
            crate::win_native::nssm_change_image_path(service_name, image_path)
        }
        #[cfg(not(windows))]
        {
            let _ = (service_name, image_path);
            Err(NssmExecError::platform(
                "NSSM service operations require Windows.",
            ))
        }
    }

    fn read_password_from_pipe(&self, pipe_name: &str) -> Result<ZeroizingSecret, NssmExecError> {
        validate_secret_pipe_name(pipe_name)?;
        #[cfg(windows)]
        {
            crate::win_native::read_dpapi_password_pipe(pipe_name)
        }
        #[cfg(not(windows))]
        {
            Err(NssmExecError::platform(
                "Protected password transport requires Windows.",
            ))
        }
    }

    fn materialize_protected_executable(&self, source: &Path) -> Result<PathBuf, NssmExecError> {
        #[cfg(windows)]
        {
            let program_data = common_app_data_dir().ok_or_else(|| {
                NssmExecError::invalid_op("ProgramData directory is unavailable.")
            })?;
            let dest_dir = program_data
                .join("MyPowerTools")
                .join("bin")
                .join("nssm-manager")
                .join(NSSM_VERSION_DIR);
            materialize_executable_into(source, &dest_dir, true)
        }
        #[cfg(not(windows))]
        {
            let _ = (source, common_app_data_dir);
            Err(NssmExecError::platform(
                "NSSM service execution requires Windows.",
            ))
        }
    }

    fn validate_protected_image_path(&self, raw_image_path: &str) -> Result<String, NssmExecError> {
        #[cfg(windows)]
        {
            let mut argv = crate::win_native::parse_command_line_w(raw_image_path)?;
            if argv.is_empty() {
                return Err(NssmExecError::invalid_data(
                    "Service ImagePath has no executable.",
                ));
            }
            let expanded = crate::win_native::expand_env_strings(&argv[0]);
            let exe = normalize_lexical(Path::new(&expanded));
            if !exe.is_file() {
                return Err(NssmExecError::invalid_data(
                    "Service image path does not exist.",
                ));
            }
            ensure_no_reparse_point(&exe).map_err(NssmExecError::invalid_data)?;
            is_protected_location(&exe).map_err(|reason| {
                NssmExecError::invalid_data(format!(
                    "Service image path is not ACL-protected: {reason}"
                ))
            })?;
            argv[0] = exe.to_string_lossy().into_owned();
            Ok(argv
                .iter()
                .map(|a| quote_windows_argument(a))
                .collect::<Vec<_>>()
                .join(" "))
        }
        #[cfg(not(windows))]
        {
            let _ = (raw_image_path, is_protected_location);
            Err(NssmExecError::platform(
                "Service ImagePath validation requires Windows.",
            ))
        }
    }

    fn migration_snapshot_path(
        &self,
        service_name: &str,
        create_dir: bool,
    ) -> Result<PathBuf, NssmExecError> {
        #[cfg(windows)]
        {
            let program_data = common_app_data_dir().ok_or_else(|| {
                NssmExecError::invalid_op("ProgramData directory is unavailable.")
            })?;
            let dir = program_data
                .join("MyPowerTools")
                .join("state")
                .join("tools")
                .join(MODULE_ID)
                .join("migrations");
            if create_dir {
                ensure_no_reparse_point_on_existing_ancestor(&dir)
                    .map_err(NssmExecError::invalid_data)?;
                fs::create_dir_all(&dir).map_err(|e| NssmExecError::invalid_op(e.to_string()))?;
                ensure_no_reparse_point(&dir).map_err(NssmExecError::invalid_data)?;
                crate::win_native::protect_directory_admin_only(&dir)
                    .map_err(NssmExecError::unauthorized)?;
            } else {
                if !dir.is_dir() {
                    return Err(NssmExecError::invalid_op(
                        "NSSM migration snapshot directory does not exist.",
                    ));
                }
                ensure_no_reparse_point(&dir).map_err(NssmExecError::invalid_data)?;
            }
            Ok(dir.join(format!("{service_name}.json")))
        }
        #[cfg(not(windows))]
        {
            let _ = (
                service_name,
                create_dir,
                ensure_no_reparse_point_on_existing_ancestor,
            );
            Err(NssmExecError::platform(
                "NSSM migration snapshots require Windows.",
            ))
        }
    }
}

/// Shared staging helper used by `WindowsNssmBackend` and unit tests.
/// Consults [`already_matches_sha256`] BEFORE attempting replacement so an image-locked
/// running `nssm-manager.exe` never blocks subsequent installs or migrations, and
/// validates protected ACLs on BOTH the short-circuited and newly replaced copies.
pub fn materialize_executable_into(
    source_path: &Path,
    dest_dir: &Path,
    enforce_windows_acl: bool,
) -> Result<PathBuf, NssmExecError> {
    if enforce_windows_acl {
        ensure_no_reparse_point_on_existing_ancestor(dest_dir)
            .map_err(NssmExecError::invalid_data)?;
    }
    fs::create_dir_all(dest_dir).map_err(|e| NssmExecError::invalid_op(e.to_string()))?;
    if enforce_windows_acl {
        ensure_no_reparse_point(dest_dir).map_err(NssmExecError::invalid_data)?;
        #[cfg(windows)]
        crate::win_native::protect_directory_admin_only(dest_dir)
            .map_err(NssmExecError::unauthorized)?;
    }

    let dest_path = dest_dir.join(NSSM_EXE_NAME);
    let nonce = random_hex_token(16).map_err(|e| NssmExecError::invalid_op(e.to_string()))?;
    let temp_path = dest_dir.join(format!(".nssm-manager-{nonce}.tmp"));
    let source_hash = sha256_file_raw(source_path)
        .map_err(|e| NssmExecError::invalid_op(format!("failed to hash source executable: {e}")))?;

    if already_matches_sha256(&dest_path, &source_hash) {
        if enforce_windows_acl {
            ensure_no_reparse_point(&dest_path).map_err(NssmExecError::invalid_data)?;
            #[cfg(windows)]
            crate::win_native::validate_protected_directory_acl(dest_dir)
                .map_err(NssmExecError::unauthorized)?;
        }
        return Ok(dest_path);
    }

    let stage_res = (|| -> Result<(), NssmExecError> {
        let mut src =
            File::open(source_path).map_err(|e| NssmExecError::invalid_op(e.to_string()))?;
        let mut dst = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)
            .map_err(|e| NssmExecError::invalid_op(e.to_string()))?;
        std::io::copy(&mut src, &mut dst).map_err(|e| NssmExecError::invalid_op(e.to_string()))?;
        dst.flush()
            .and_then(|()| dst.sync_data())
            .map_err(|e| NssmExecError::invalid_op(e.to_string()))?;
        drop(dst);

        let copied_hash =
            sha256_file_raw(&temp_path).map_err(|e| NssmExecError::invalid_op(e.to_string()))?;
        if !fixed_bytes_eq(&source_hash, &copied_hash) {
            return Err(NssmExecError::invalid_data(
                "Protected NSSM executable copy verification failed.",
            ));
        }
        rename_replace(&temp_path, &dest_path)
            .map_err(|e| NssmExecError::invalid_op(e.to_string()))?;
        if enforce_windows_acl {
            ensure_no_reparse_point(&dest_path).map_err(NssmExecError::invalid_data)?;
            #[cfg(windows)]
            crate::win_native::validate_protected_directory_acl(dest_dir)
                .map_err(NssmExecError::unauthorized)?;
        }
        Ok(())
    })();

    if stage_res.is_err() {
        try_delete_file(&temp_path);
    }
    stage_res?;
    Ok(dest_path)
}

pub struct NssmExecutionContext {
    pub backend: Arc<dyn NssmServiceBackend>,
    pub broker_executable_path: PathBuf,
    pub request_root: PathBuf,
    pub verify_owner_sid: bool,
    pub require_windows: bool,
    pub now: Timestamp,
    pub reparse_stop_root: Option<PathBuf>,
}

impl NssmExecutionContext {
    pub fn create_default() -> Result<Self, String> {
        let executable = crate::protected::current_executable_path()?;
        #[cfg(windows)]
        let caller_sid = crate::win_native::current_process_user_sid()?;
        #[cfg(not(windows))]
        let caller_sid = "unavailable".to_owned();
        let request_root = local_app_data_dir()
            .ok_or_else(|| "Windows LocalAppData directory is unavailable.".to_owned())?
            .join("MyPowerTools")
            .join("broker-requests")
            .join(MODULE_ID)
            .join(caller_sid);
        Ok(Self {
            backend: Arc::new(WindowsNssmBackend),
            broker_executable_path: executable,
            request_root,
            verify_owner_sid: true,
            require_windows: true,
            now: Timestamp::now_utc(),
            reparse_stop_root: None,
        })
    }
}

pub struct NssmServiceApprovalExecutor;

impl NssmServiceApprovalExecutor {
    /// Exit codes: `0` success, `2` malformed CLI arguments, `5` validation/execution failure.
    pub fn execute(
        command_line: &[String],
        audit: &AuditLog,
        context: &NssmExecutionContext,
    ) -> i32 {
        let request_path = get_option_ci(command_line, "--request-file");
        let token = get_option_ci(command_line, "--token").unwrap_or("");
        let digest = get_option_ci(command_line, "--digest").unwrap_or("");
        let broker_hash = get_option_ci(command_line, "--broker-sha256").unwrap_or("");

        let Some(request_path) = request_path else {
            return 2;
        };
        if !is_hex(token, 32) || !is_hex(digest, 64) || !is_hex(broker_hash, 64) {
            return 2;
        }

        let req_path_obj = Path::new(request_path);
        let result_path = req_path_obj
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(format!("{token}.result.json"));

        let mut operation = "invalid".to_owned();
        let mut service_name = String::new();
        let mut path_validated = false;

        let outcome = (|| -> Result<Value, NssmExecError> {
            validate_request_path(req_path_obj, token, context)?;
            path_validated = true;
            if context.verify_owner_sid {
                #[cfg(windows)]
                crate::win_native::verify_file_owner_matches_current_user(req_path_obj)?;
                #[cfg(not(windows))]
                return Err(NssmExecError::platform(
                    "NSSM service approval requires Windows.",
                ));
            }
            let bytes = read_bounded_request(req_path_obj)?;
            if !fixed_hex_eq(&sha256_bytes(&bytes), digest) {
                return Err(NssmExecError::invalid_data("Request digest mismatch."));
            }
            verify_broker_self_hash(&context.broker_executable_path, broker_hash)?;
            let text = std::str::from_utf8(&bytes)
                .map_err(|_| NssmExecError::invalid_data("Request JSON is invalid."))?;
            let root = parse_strict_object(text, 32)
                .map_err(|_| NssmExecError::invalid_data("Request JSON is invalid."))?;
            let validated = validate_root(
                &root,
                token,
                broker_hash,
                &context.broker_executable_path,
                context.now,
            )?;
            operation = validated.operation;
            let arguments = validated.arguments;
            validate_arguments(&operation, &arguments)?;
            service_name = resolve_service_name(&operation, &arguments)?;
            validate_service_name(&service_name)?;
            validate_prestate(
                &operation,
                &arguments,
                context.backend.as_ref(),
                &service_name,
            )?;
            audit.append(&new_audit(&service_name, &operation, "requested", ""));
            execute_operation(
                &operation,
                &arguments,
                context.backend.as_ref(),
                &service_name,
            )
        })();

        match outcome {
            Ok(payload) => {
                let _ = write_result(&result_path, token, digest, true, "completed", payload);
                audit.append(&new_audit(
                    &service_name,
                    &operation,
                    "success",
                    &rollback_summary(&operation, &service_name),
                ));
                0
            }
            Err(err) => {
                if path_validated {
                    try_write_failure(&result_path, token, digest, &err);
                }
                audit.append(&new_audit(
                    &service_name,
                    &operation,
                    "failed",
                    &err.exception_type,
                ));
                5
            }
        }
    }
}

/// Validates the exact 8-key request root envelope, token, moduleId, operation allowlist,
/// lifetime bounds, and broker identity. Error strings match `NssmBrokerSecurity.Tests.cs`.
pub fn validate_root(
    root: &Map<String, Value>,
    token: &str,
    broker_hash: &str,
    running_broker_path: &Path,
    now: Timestamp,
) -> Result<NssmValidatedRequest, NssmExecError> {
    const EXPECTED: &[&str] = &[
        "schemaVersion",
        "token",
        "moduleId",
        "operation",
        "createdAt",
        "expiresAt",
        "arguments",
        "broker",
    ];
    if !has_exact_keys(root, EXPECTED) {
        return Err(NssmExecError::invalid_data("Request fields are invalid."));
    }
    if root.get("schemaVersion").and_then(Value::as_i64) != Some(1)
        || root.get("token").and_then(Value::as_str) != Some(token)
        || root.get("moduleId").and_then(Value::as_str) != Some(MODULE_ID)
    {
        return Err(NssmExecError::invalid_data("Request identity is invalid."));
    }
    let operation = root.get("operation").and_then(Value::as_str).unwrap_or("");
    if !OPERATION_ALLOWLIST.iter().any(|(op, _)| *op == operation) {
        return Err(NssmExecError::invalid_data("Operation is not allowed."));
    }
    let created = root
        .get("createdAt")
        .and_then(Value::as_str)
        .and_then(Timestamp::parse_rfc3339)
        .ok_or_else(|| NssmExecError::invalid_data("Request lifetime is invalid."))?;
    let expires = root
        .get("expiresAt")
        .and_then(Value::as_str)
        .and_then(Timestamp::parse_rfc3339)
        .ok_or_else(|| NssmExecError::invalid_data("Request lifetime is invalid."))?;
    if !validate_request_lifetime(created, expires, now, 60, None, 300) {
        return Err(NssmExecError::invalid_data("Request lifetime is invalid."));
    }
    let broker = root
        .get("broker")
        .and_then(Value::as_object)
        .ok_or_else(|| NssmExecError::invalid_data("Broker identity is missing."))?;
    let claimed_hash = broker.get("sha256").and_then(Value::as_str).unwrap_or("");
    let claimed_path_str = broker.get("path").and_then(Value::as_str).unwrap_or("");
    let claimed_path = Path::new(claimed_path_str);
    if !has_exact_keys(broker, &["path", "sha256"])
        || !fixed_hex_eq(claimed_hash, broker_hash)
        || !claimed_path.is_absolute()
        || reject_device_or_ads_path(claimed_path).is_err()
        || !paths_equal(claimed_path, running_broker_path)
    {
        return Err(NssmExecError::invalid_data("Broker identity is invalid."));
    }
    let arguments = root
        .get("arguments")
        .and_then(Value::as_object)
        .ok_or_else(|| NssmExecError::invalid_data("Arguments must be an object."))?;

    Ok(NssmValidatedRequest {
        operation: operation.to_owned(),
        arguments: arguments.clone(),
    })
}

/// Validates that `arguments` contains ONLY keys declared for `operation` (case-sensitive).
pub fn validate_arguments(
    operation: &str,
    arguments: &Map<String, Value>,
) -> Result<(), NssmExecError> {
    let (_, allowed) = OPERATION_ALLOWLIST
        .iter()
        .find(|(op, _)| *op == operation)
        .ok_or_else(|| NssmExecError::invalid_data("Operation is not allowed."))?;
    if let Some(unknown) = find_disallowed_key(arguments, allowed) {
        return Err(NssmExecError::invalid_data(format!(
            "Argument '{unknown}' is not allowed for {operation}."
        )));
    }
    Ok(())
}

/// Verifies that the currently running broker binary hashes to `expected_hash`.
pub fn verify_broker_self_hash(
    broker_path: &Path,
    expected_hash: &str,
) -> Result<(), NssmExecError> {
    let hash = sha256_file(broker_path)
        .map_err(|e| NssmExecError::invalid_op(format!("Broker hash failed: {e}")))?;
    if !fixed_hex_eq(&hash, expected_hash) {
        return Err(NssmExecError::invalid_data("Broker hash mismatch."));
    }
    Ok(())
}

pub fn validate_service_name(service_name: &str) -> Result<(), NssmExecError> {
    if service_name.trim().is_empty()
        || service_name.len() > 256
        || service_name.contains(['\\', '/', '\0'])
    {
        return Err(NssmExecError::argument("Service name is invalid."));
    }
    Ok(())
}

pub fn validate_secret_pipe_name(pipe_name: &str) -> Result<(), NssmExecError> {
    if pipe_name.trim().is_empty()
        || pipe_name.len() > 128
        || !pipe_name.starts_with(SECRET_PIPE_PREFIX)
        || pipe_name.contains(['\\', '/', '\0'])
    {
        return Err(NssmExecError::invalid_data(
            "Password pipe name is invalid.",
        ));
    }
    Ok(())
}

fn validate_prestate(
    operation: &str,
    arguments: &Map<String, Value>,
    backend: &dyn NssmServiceBackend,
    service_name: &str,
) -> Result<(), NssmExecError> {
    if operation == "nssm-manager.install" {
        if backend.service_exists(service_name) {
            return Err(NssmExecError::invalid_op("Service already exists."));
        }
        return Ok(());
    }
    let expected = required_string(arguments, "expectedImagePath")?;
    let actual = backend.read_image_path(service_name)?;
    if actual != expected {
        return Err(NssmExecError::invalid_op(
            "Service ImagePath changed after approval.",
        ));
    }
    Ok(())
}

fn execute_operation(
    operation: &str,
    arguments: &Map<String, Value>,
    backend: &dyn NssmServiceBackend,
    service_name: &str,
) -> Result<Value, NssmExecError> {
    match operation {
        "nssm-manager.install" => {
            let config = read_configuration(arguments)?;
            let password = read_optional_password(arguments, backend)?;
            let source_path =
                normalize_lexical(Path::new(&required_string(arguments, "executablePath")?));
            let executable = trusted_managed_executable(&source_path, backend)?;
            let _ = backend.create_event_source(&executable);
            backend.install(&config, password.as_ref(), &executable)?;
            let snapshot = backend.query(service_name)?;
            serde_json::to_value(snapshot).map_err(|e| NssmExecError::invalid_op(e.to_string()))
        }
        "nssm-manager.apply" => {
            let current = backend.query(service_name)?;
            let before = backend.capture_snapshot(service_name, current.state)?;
            let config = read_configuration(arguments)?;
            let password = read_optional_password(arguments, backend)?;
            if let Err(apply_err) = backend.change(&config, password.as_ref()) {
                if let Err(rb_err) = restore_snapshot(&before, backend) {
                    return Err(NssmExecError::invalid_op(format!(
                        "Service configuration failed ({}) and rollback could not be completed ({}).",
                        apply_err.message, rb_err.message
                    )));
                }
                return Err(apply_err);
            }
            let snapshot = backend.query(service_name)?;
            serde_json::to_value(snapshot).map_err(|e| NssmExecError::invalid_op(e.to_string()))
        }
        "nssm-manager.remove" => {
            backend.delete(service_name)?;
            Ok(json!({ "removed": service_name }))
        }
        "nssm-manager.control" => {
            let action = required_string(arguments, "action")?.to_ascii_lowercase();
            if !matches!(
                action.as_str(),
                "start" | "stop" | "restart" | "pause" | "continue" | "rotate"
            ) {
                return Err(NssmExecError::invalid_data("Control action is invalid."));
            }
            let start_args = match arguments.get("startArguments") {
                None | Some(Value::Null) => None,
                Some(_) => Some(required_string_array(arguments, "startArguments", true)?),
            };
            let snap = backend.control(service_name, &action, start_args.as_deref())?;
            serde_json::to_value(snap).map_err(|e| NssmExecError::invalid_op(e.to_string()))
        }
        "nssm-manager.migrate" => {
            let current_image = backend.read_image_path(service_name)?;
            if current_image.to_ascii_lowercase().contains(NSSM_EXE_NAME) {
                return Err(NssmExecError::invalid_op(
                    "Service is already hosted by nssm-manager.exe; the existing rollback snapshot was preserved.",
                ));
            }
            let source_path =
                normalize_lexical(Path::new(&required_string(arguments, "executablePath")?));
            let executable = trusted_managed_executable(&source_path, backend)?;
            let _ = backend.create_event_source(&executable);
            let state = backend.query(service_name)?.state;
            let snapshot = backend.capture_snapshot(service_name, state)?;
            let snapshot_path = backend.migration_snapshot_path(service_name, true)?;
            write_migration_snapshot_atomic(&snapshot_path, &snapshot)?;

            if state != NssmServiceState::Stopped {
                backend.control(service_name, "stop", None)?;
            }
            let migrate_res = (|| -> Result<NssmServiceSnapshot, NssmExecError> {
                backend.migrate(service_name, &executable)?;
                restore_service_state(service_name, state, backend)
            })();
            match migrate_res {
                Ok(snap) => {
                    serde_json::to_value(snap).map_err(|e| NssmExecError::invalid_op(e.to_string()))
                }
                Err(mig_err) => {
                    if let Err(rb_err) = restore_snapshot(&snapshot, backend) {
                        return Err(NssmExecError::invalid_op(format!(
                            "Service migration failed ({}) and rollback could not be completed ({}).",
                            mig_err.message, rb_err.message
                        )));
                    }
                    Err(mig_err)
                }
            }
        }
        "nssm-manager.registry-set" => {
            let parameter = required_string(arguments, "parameter")?;
            let setting = find_nssm_setting(&parameter).ok_or_else(|| {
                NssmExecError::invalid_data(format!("Unknown NSSM parameter '{parameter}'."))
            })?;
            let values = required_string_array(arguments, "values", false)?;
            let subparam = optional_string(arguments, "subparameter")?;
            let has_password_pipe = matches!(
                arguments.get("passwordPipe"),
                Some(v) if !v.is_null()
            );
            if has_password_pipe && !setting.name.eq_ignore_ascii_case("ObjectName") {
                return Err(NssmExecError::invalid_data(
                    "passwordPipe is only permitted when setting ObjectName.",
                ));
            }
            if setting.name.eq_ignore_ascii_case("ObjectName")
                && let Some(pipe_name) = arguments.get("passwordPipe").and_then(Value::as_str)
            {
                let password = backend.read_password_from_pipe(pipe_name)?;
                let code =
                    backend.set_object_name_secure(service_name, subparam.as_deref(), &password)?;
                if code < 0 {
                    return Err(NssmExecError::invalid_op(format!(
                        "Failed to set NSSM parameter '{}'.",
                        setting.name
                    )));
                }
                return Ok(json!({
                    "updated": service_name,
                    "result": code,
                    "parameter": setting.name,
                }));
            }
            let text = if setting.additional_crlf {
                values.join("\r\n")
            } else {
                values.join(" ")
            };
            if setting.name.eq_ignore_ascii_case("ImagePath") {
                let safe_image = backend.validate_protected_image_path(&text)?;
                let code = backend.set_registry_parameter(
                    service_name,
                    setting.name,
                    subparam.as_deref(),
                    Some(&safe_image),
                )?;
                if code < 0 {
                    return Err(NssmExecError::invalid_op(format!(
                        "Failed to set NSSM parameter '{}'.",
                        setting.name
                    )));
                }
                return Ok(json!({
                    "updated": service_name,
                    "result": code,
                    "parameter": setting.name,
                }));
            }
            let code = backend.set_registry_parameter(
                service_name,
                setting.name,
                subparam.as_deref(),
                Some(&text),
            )?;
            if code < 0 {
                return Err(NssmExecError::invalid_op(format!(
                    "Failed to set NSSM parameter '{}'.",
                    setting.name
                )));
            }
            Ok(json!({
                "updated": service_name,
                "result": code,
                "parameter": setting.name,
            }))
        }
        "nssm-manager.registry-reset" => {
            let parameter = required_string(arguments, "parameter")?;
            let setting = find_nssm_setting(&parameter).ok_or_else(|| {
                NssmExecError::invalid_data(format!("Unknown NSSM parameter '{parameter}'."))
            })?;
            if setting.name.eq_ignore_ascii_case("ImagePath")
                || setting.name.eq_ignore_ascii_case("Name")
            {
                return Err(NssmExecError::invalid_op(format!(
                    "Parameter '{}' cannot be reset.",
                    setting.name
                )));
            }
            let subparam = optional_string(arguments, "subparameter")?;
            let code = backend.set_registry_parameter(
                service_name,
                setting.name,
                subparam.as_deref(),
                None,
            )?;
            if code < 0 {
                return Err(NssmExecError::invalid_op(format!(
                    "Failed to reset NSSM parameter '{}'.",
                    setting.name
                )));
            }
            Ok(json!({
                "reset": service_name,
                "result": code,
                "parameter": setting.name,
            }))
        }
        "nssm-manager.imagepath" => {
            let raw_image = required_string(arguments, "imagePath")?;
            let safe_image = backend.validate_protected_image_path(&raw_image)?;
            backend.change_image_path(service_name, &safe_image)?;
            Ok(json!({ "imagePath": backend.read_image_path(service_name)? }))
        }
        "nssm-manager.rollback" => {
            let snapshot_path = backend.migration_snapshot_path(service_name, false)?;
            if reject_device_or_ads_path(&snapshot_path).is_err()
                || !snapshot_path.is_file()
                || is_reparse_point(&snapshot_path)
                || (cfg!(windows) && contains_reparse_point(&snapshot_path))
            {
                return Err(NssmExecError::invalid_data(
                    "Path contains a reparse point or is invalid.",
                ));
            }
            let raw = read_bounded_file(&snapshot_path, MAX_SNAPSHOT_BYTES)?;
            let snapshot: NssmMigrationSnapshot = serde_json::from_slice(&raw)
                .map_err(|_| NssmExecError::invalid_data("Migration snapshot is invalid."))?;
            if !snapshot.service_name.eq_ignore_ascii_case(service_name) {
                return Err(NssmExecError::invalid_data(
                    "Migration snapshot service name mismatch.",
                ));
            }
            restore_snapshot(&snapshot, backend)?;
            let snap = backend.query(service_name)?;
            serde_json::to_value(snap).map_err(|e| NssmExecError::invalid_op(e.to_string()))
        }
        _ => Err(NssmExecError::invalid_data("Operation is not allowed.")),
    }
}

fn trusted_managed_executable(
    source_path: &Path,
    backend: &dyn NssmServiceBackend,
) -> Result<PathBuf, NssmExecError> {
    let name_ok = source_path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case(NSSM_EXE_NAME));
    if !source_path.is_absolute() || !source_path.is_file() || !name_ok {
        return Err(NssmExecError::invalid_data(
            "Managed executable path is invalid.",
        ));
    }
    if is_reparse_point(source_path) {
        return Err(NssmExecError::invalid_data(
            "Path contains a reparse point.",
        ));
    }
    backend.materialize_protected_executable(source_path)
}

fn write_migration_snapshot_atomic(
    snapshot_path: &Path,
    snapshot: &NssmMigrationSnapshot,
) -> Result<(), NssmExecError> {
    if snapshot_path.exists() && is_reparse_point(snapshot_path) {
        return Err(NssmExecError::invalid_data(
            "Path contains a reparse point.",
        ));
    }
    let temp = snapshot_path.with_file_name(format!(
        "{}.tmp",
        snapshot_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("snapshot")
    ));
    if temp.exists() {
        if is_reparse_point(&temp) {
            return Err(NssmExecError::invalid_data(
                "Path contains a reparse point.",
            ));
        }
        let _ = fs::remove_file(&temp);
    }
    let bytes = serde_json::to_vec_pretty(snapshot)
        .map_err(|e| NssmExecError::invalid_op(e.to_string()))?;
    let res = write_new_file_synced(&temp, &bytes)
        .and_then(|()| rename_replace(&temp, snapshot_path))
        .map_err(|e| NssmExecError::invalid_op(e.to_string()));
    if res.is_err() {
        try_delete_file(&temp);
    }
    res
}

fn restore_snapshot(
    snapshot: &NssmMigrationSnapshot,
    backend: &dyn NssmServiceBackend,
) -> Result<(), NssmExecError> {
    let _ = backend.control(&snapshot.service_name, "stop", None);
    backend.change(&snapshot.configuration, None)?;
    backend.change_image_path(&snapshot.service_name, &snapshot.original_image_path)?;
    backend.restore_snapshot(snapshot)?;
    let _ = restore_service_state(&snapshot.service_name, snapshot.state, backend)?;
    if backend.read_image_path(&snapshot.service_name)? != snapshot.original_image_path {
        return Err(NssmExecError::invalid_op(
            "ImagePath rollback verification failed.",
        ));
    }
    Ok(())
}

fn restore_service_state(
    service_name: &str,
    state: NssmServiceState,
    backend: &dyn NssmServiceBackend,
) -> Result<NssmServiceSnapshot, NssmExecError> {
    match state {
        NssmServiceState::Running
        | NssmServiceState::StartPending
        | NssmServiceState::ContinuePending => backend.control(service_name, "start", None),
        NssmServiceState::Paused | NssmServiceState::PausePending => {
            match backend.control(service_name, "start", None) {
                Ok(_) => {}
                Err(err) if err.message.starts_with("BadControlResponse:7:") => {}
                Err(err) => return Err(err),
            }
            let deadline = std::time::Instant::now() + Duration::from_secs(30);
            loop {
                let snap = backend.query(service_name)?;
                if snap.state == NssmServiceState::Paused {
                    return Ok(snap);
                }
                if std::time::Instant::now() >= deadline {
                    return Err(NssmExecError::invalid_op(format!(
                        "Service '{service_name}' did not return to its throttled paused state."
                    )));
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        _ => backend.query(service_name),
    }
}

fn read_configuration(
    arguments: &Map<String, Value>,
) -> Result<NssmServiceConfiguration, NssmExecError> {
    let val = arguments
        .get("configuration")
        .ok_or_else(|| NssmExecError::invalid_data("Configuration is missing."))?;
    serde_json::from_value(val.clone())
        .map_err(|_| NssmExecError::invalid_data("Configuration is invalid."))
}

fn read_optional_password(
    arguments: &Map<String, Value>,
    backend: &dyn NssmServiceBackend,
) -> Result<Option<ZeroizingSecret>, NssmExecError> {
    match arguments.get("passwordPipe") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(name)) => backend.read_password_from_pipe(name).map(Some),
        Some(_) => Err(NssmExecError::invalid_data(
            "Password pipe name is invalid.",
        )),
    }
}

fn resolve_service_name(
    operation: &str,
    arguments: &Map<String, Value>,
) -> Result<String, NssmExecError> {
    if operation == "nssm-manager.install" || operation == "nssm-manager.apply" {
        Ok(read_configuration(arguments)?.name)
    } else {
        required_string(arguments, "serviceName")
    }
}

fn required_string(root: &Map<String, Value>, name: &str) -> Result<String, NssmExecError> {
    let value = root.get(name).and_then(Value::as_str).unwrap_or("");
    if value.trim().is_empty() || value.len() > 32768 || value.contains('\0') {
        return Err(NssmExecError::invalid_data(format!("{name} is invalid.")));
    }
    Ok(value.to_owned())
}

fn optional_string(root: &Map<String, Value>, name: &str) -> Result<Option<String>, NssmExecError> {
    match root.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if s.len() <= 32768 && !s.contains('\0') => Ok(Some(s.clone())),
        _ => Err(NssmExecError::invalid_data(format!("{name} is invalid."))),
    }
}

fn required_string_array(
    root: &Map<String, Value>,
    name: &str,
    allow_empty: bool,
) -> Result<Vec<String>, NssmExecError> {
    let arr = root
        .get(name)
        .and_then(Value::as_array)
        .ok_or_else(|| NssmExecError::invalid_data(format!("{name} is missing.")))?;
    if (!allow_empty && arr.is_empty()) || arr.len() > 4096 {
        return Err(NssmExecError::invalid_data(format!("{name} is invalid.")));
    }
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let s = item
            .as_str()
            .ok_or_else(|| NssmExecError::invalid_data(format!("{name} is invalid.")))?;
        if s.len() > 32768 || s.contains('\0') {
            return Err(NssmExecError::invalid_data(format!("{name} is invalid.")));
        }
        out.push(s.to_owned());
    }
    Ok(out)
}

fn validate_request_path(
    path: &Path,
    token: &str,
    context: &NssmExecutionContext,
) -> Result<(), NssmExecError> {
    if context.require_windows && !cfg!(windows) {
        return Err(NssmExecError::platform(
            "NSSM service approval requires Windows.",
        ));
    }
    if !path.is_absolute() || reject_device_or_ads_path(path).is_err() {
        return Err(NssmExecError::invalid_data("Request path is invalid."));
    }
    let full = normalize_lexical(path);
    let root = normalize_lexical(&context.request_root);
    let file_ok = full
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n == format!("{token}.json"));
    let inside = full.parent().is_some_and(|p| paths_equal(p, &root));
    if !inside || !file_ok || is_reparse_point(&full) {
        return Err(NssmExecError::invalid_data("Request path is invalid."));
    }
    let root_reparse = match &context.reparse_stop_root {
        Some(stop) => contains_reparse_point_within(stop, &root),
        None => contains_reparse_point(&root),
    };
    if root_reparse {
        return Err(NssmExecError::invalid_data(
            "Path contains a reparse point.",
        ));
    }
    Ok(())
}

fn read_bounded_request(path: &Path) -> Result<Vec<u8>, NssmExecError> {
    read_bounded_file(path, MAX_REQUEST_BYTES)
}

fn read_bounded_file(path: &Path, max_bytes: u64) -> Result<Vec<u8>, NssmExecError> {
    let mut file = File::open(path).map_err(|e| NssmExecError::invalid_op(e.to_string()))?;
    let len = file
        .metadata()
        .map_err(|e| NssmExecError::invalid_op(e.to_string()))?
        .len();
    if len == 0 || len > max_bytes {
        return Err(NssmExecError::invalid_data("Request size is invalid."));
    }
    let mut buf = Vec::with_capacity(len as usize);
    (&mut file)
        .take(max_bytes + 1)
        .read_to_end(&mut buf)
        .map_err(|e| NssmExecError::invalid_op(e.to_string()))?;
    if buf.is_empty() || buf.len() as u64 > max_bytes {
        return Err(NssmExecError::invalid_data("Request size is invalid."));
    }
    Ok(buf)
}

pub fn write_result(
    path: &Path,
    token: &str,
    digest: &str,
    success: bool,
    message: &str,
    payload: Value,
) -> Result<(), String> {
    let root = json!({
        "schemaVersion": 1,
        "token": token,
        "requestDigest": digest,
        "success": success,
        "message": message,
        "payload": payload,
    });
    let bytes = serde_json::to_vec_pretty(&root).map_err(|e| e.to_string())?;
    write_new_file_synced(path, &bytes).map_err(|e| e.to_string())
}

fn try_write_failure(path: &Path, token: &str, digest: &str, err: &NssmExecError) {
    let mut payload = Map::new();
    payload.insert(
        "exceptionType".to_owned(),
        Value::String(err.exception_type.clone()),
    );
    if let Some(code) = err.native_error_code {
        payload.insert("nativeErrorCode".to_owned(), Value::Number(code.into()));
    }
    let _ = write_result(
        path,
        token,
        digest,
        false,
        &err.message,
        Value::Object(payload),
    );
}

fn new_audit(service: &str, operation: &str, result: &str, rollback: &str) -> BrokerAuditEntry {
    BrokerAuditEntry::new(
        MODULE_ID,
        operation,
        "elevated",
        service,
        "Approved NSSM service operation",
        true,
        result,
        rollback,
    )
}

fn rollback_summary(operation: &str, service: &str) -> String {
    match operation {
        "nssm-manager.install" => format!("delete {service}"),
        "nssm-manager.apply" => format!("restore configuration for {service}"),
        "nssm-manager.migrate" | "nssm-manager.rollback" | "nssm-manager.imagepath" => {
            format!("restore ImagePath for {service}")
        }
        _ => String::new(),
    }
}

/// Validates NSSM exit action strings (`Restart`, `Ignore`, `Exit`, `Suicide`).
pub fn parse_exit_action(value: &str) -> Option<NssmExitAction> {
    if value.eq_ignore_ascii_case("Restart") {
        Some(NssmExitAction::Restart)
    } else if value.eq_ignore_ascii_case("Ignore") {
        Some(NssmExitAction::Ignore)
    } else if value.eq_ignore_ascii_case("Exit") {
        Some(NssmExitAction::Exit)
    } else if value.eq_ignore_ascii_case("Suicide") {
        Some(NssmExitAction::Suicide)
    } else {
        None
    }
}

/// Validates NSSM hook names (`Exit/Post`, `Power/Change|Resume`, `Rotate|Start/Pre|Post`, `Stop/Pre`).
pub fn is_valid_hook_name(event_name: &str, action_name: &str) -> bool {
    if event_name.eq_ignore_ascii_case("exit") {
        action_name.eq_ignore_ascii_case("post")
    } else if event_name.eq_ignore_ascii_case("power") {
        action_name.eq_ignore_ascii_case("change") || action_name.eq_ignore_ascii_case("resume")
    } else if event_name.eq_ignore_ascii_case("rotate") || event_name.eq_ignore_ascii_case("start")
    {
        action_name.eq_ignore_ascii_case("pre") || action_name.eq_ignore_ascii_case("post")
    } else if event_name.eq_ignore_ascii_case("stop") {
        action_name.eq_ignore_ascii_case("pre")
    } else {
        false
    }
}

/// Validates an NSSM CPU affinity specification (`All`, `Default`, `*`, `""`, or comma-separated `n`/`a-b` in `0..=63`).
pub fn validate_affinity_spec(value: &str) -> bool {
    crate::nssm_settings::affinity_string_to_mask(value).is_ok()
}

/// Maps Windows priority class name to its Win32 constant.
pub fn priority_constant(name: &str) -> Option<u32> {
    if name.eq_ignore_ascii_case("REALTIME_PRIORITY_CLASS") {
        Some(0x100)
    } else if name.eq_ignore_ascii_case("HIGH_PRIORITY_CLASS") {
        Some(0x80)
    } else if name.eq_ignore_ascii_case("ABOVE_NORMAL_PRIORITY_CLASS") {
        Some(0x8000)
    } else if name.eq_ignore_ascii_case("NORMAL_PRIORITY_CLASS") {
        Some(0x20)
    } else if name.eq_ignore_ascii_case("BELOW_NORMAL_PRIORITY_CLASS") {
        Some(0x4000)
    } else if name.eq_ignore_ascii_case("IDLE_PRIORITY_CLASS") {
        Some(0x40)
    } else {
        None
    }
}

/// Windows command-line argument quoting matching `NssmServiceApprovalExecutor.QuoteWindowsArgument`.
pub fn quote_windows_argument(value: &str) -> String {
    if !value.is_empty() && !value.chars().any(|c| c.is_whitespace() || c == '"') {
        return value.to_owned();
    }
    let mut result = String::with_capacity(value.len() + 2);
    result.push('"');
    let mut slashes = 0usize;
    for ch in value.chars() {
        if ch == '\\' {
            slashes += 1;
            continue;
        }
        if ch == '"' {
            for _ in 0..(slashes * 2 + 1) {
                result.push('\\');
            }
            result.push('"');
            slashes = 0;
            continue;
        }
        for _ in 0..slashes {
            result.push('\\');
        }
        slashes = 0;
        result.push(ch);
    }
    for _ in 0..(slashes * 2) {
        result.push('\\');
    }
    result.push('"');
    result
}

/// IPC caller for `nssm-service execute-request`.
pub struct NssmElevatedClient;

impl NssmElevatedClient {
    pub fn requires_elevation(operation: &str) -> bool {
        OPERATION_ALLOWLIST.iter().any(|(op, _)| *op == operation)
    }

    /// Reads and validates an NSSM broker result envelope against its request token and digest.
    pub fn validate_and_read_result(
        path: &Path,
        token: &str,
        digest: &str,
        operation: &str,
    ) -> Result<Value, NssmReadResultError> {
        if !path.is_file() || is_reparse_point(path) {
            return Err(NssmReadResultError::InvalidData(
                "Elevated Broker produced no trusted result.".to_owned(),
            ));
        }
        let mut file = File::open(path).map_err(|_| {
            NssmReadResultError::InvalidData(
                "Elevated Broker produced no trusted result.".to_owned(),
            )
        })?;
        let len = file
            .metadata()
            .map_err(|_| {
                NssmReadResultError::InvalidData(
                    "Elevated Broker result size is invalid.".to_owned(),
                )
            })?
            .len();
        if len == 0 || len > MAX_RESULT_BYTES {
            return Err(NssmReadResultError::InvalidData(
                "Elevated Broker result size is invalid.".to_owned(),
            ));
        }
        let mut bytes = Vec::with_capacity(len as usize);
        (&mut file)
            .take(MAX_RESULT_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| {
                NssmReadResultError::InvalidData(
                    "Elevated Broker result could not be read.".to_owned(),
                )
            })?;
        if bytes.is_empty() || bytes.len() as u64 > MAX_RESULT_BYTES {
            return Err(NssmReadResultError::InvalidData(
                "Elevated Broker result size is invalid.".to_owned(),
            ));
        }
        let text = std::str::from_utf8(&bytes).map_err(|_| {
            NssmReadResultError::InvalidData("Elevated Broker result is invalid.".to_owned())
        })?;
        let root = parse_strict_object(text, 32).map_err(|_| {
            NssmReadResultError::InvalidData("Elevated Broker result is invalid.".to_owned())
        })?;
        if root.get("schemaVersion").and_then(Value::as_i64) != Some(1)
            || root.get("token").and_then(Value::as_str) != Some(token)
            || !fixed_hex_eq(
                root.get("requestDigest")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
                digest,
            )
        {
            return Err(NssmReadResultError::InvalidData(
                "Elevated Broker result does not match this request.".to_owned(),
            ));
        }
        if root.get("success").and_then(Value::as_bool) != Some(true) {
            let err_obj = root.get("payload").and_then(Value::as_object);
            let remote_type = err_obj
                .and_then(|o| o.get("exceptionType"))
                .and_then(Value::as_str)
                .unwrap_or("Exception")
                .to_owned();
            let native_code = err_obj
                .and_then(|o| o.get("nativeErrorCode"))
                .and_then(Value::as_i64)
                .and_then(|v| i32::try_from(v).ok());
            let message = root
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("Elevated Broker failed.")
                .to_owned();
            return Err(NssmReadResultError::Remote(
                NssmElevatedOperationException {
                    operation: operation.to_owned(),
                    message,
                    remote_exception_type: remote_type,
                    native_error_code: native_code,
                },
            ));
        }
        Ok(root.get("payload").cloned().unwrap_or_else(|| json!({})))
    }

    /// Executes an approved elevated NSSM operation over the protected request directory
    /// (and DPAPI-protected named pipe when `password` is supplied).
    #[cfg(windows)]
    pub fn run_elevated(
        operation: &str,
        arguments: &Map<String, Value>,
        password: Option<&ZeroizingSecret>,
    ) -> Result<Value, NssmReadResultError> {
        if !Self::requires_elevation(operation) {
            return Err(NssmReadResultError::InvalidData(
                "The operation is not an approved NSSM privileged action.".to_owned(),
            ));
        }
        let mut safe_args = arguments.clone();
        safe_args.remove("password");
        let pipe_name = match password.filter(|p| !p.is_empty()) {
            Some(_) => {
                let nonce = random_hex_token(16)
                    .map_err(|e| NssmReadResultError::InvalidData(e.to_string()))?;
                let name = format!("{SECRET_PIPE_PREFIX}{nonce}");
                safe_args.insert("passwordPipe".to_owned(), Value::String(name.clone()));
                Some(name)
            }
            None => None,
        };

        let broker_path = resolve_broker_executable().map_err(NssmReadResultError::InvalidData)?;
        is_trusted_broker(&broker_path).map_err(NssmReadResultError::InvalidData)?;
        if !is_gui_pe_executable(&broker_path).map_err(NssmReadResultError::InvalidData)? {
            return Err(NssmReadResultError::InvalidData(
                "Elevated broker binary is not a Windows GUI subsystem executable.".to_owned(),
            ));
        }
        let broker_hash = sha256_file(&broker_path)
            .map_err(|e| NssmReadResultError::InvalidData(e.to_string()))?;
        let caller_sid = crate::win_native::current_process_user_sid()
            .map_err(NssmReadResultError::InvalidData)?;
        let request_root = local_app_data_dir()
            .ok_or_else(|| {
                NssmReadResultError::InvalidData("LocalAppData unavailable.".to_owned())
            })?
            .join("MyPowerTools")
            .join("broker-requests")
            .join(MODULE_ID)
            .join(&caller_sid);
        fs::create_dir_all(&request_root)
            .map_err(|e| NssmReadResultError::InvalidData(e.to_string()))?;
        crate::win_native::protect_directory_caller_only(&request_root, &caller_sid)
            .map_err(NssmReadResultError::InvalidData)?;
        ensure_no_reparse_point(&request_root).map_err(NssmReadResultError::InvalidData)?;

        let secret_pipe = match &pipe_name {
            Some(name) => Some(
                crate::win_native::DpapiSecretPipeServer::create(name, &caller_sid)
                    .map_err(NssmReadResultError::InvalidData)?,
            ),
            None => None,
        };

        let token =
            random_hex_token(16).map_err(|e| NssmReadResultError::InvalidData(e.to_string()))?;
        let request_path = request_root.join(format!("{token}.json"));
        let result_path = request_root.join(format!("{token}.result.json"));
        let now = Timestamp::now_utc();
        let expires = now
            .checked_add_seconds(180)
            .ok_or_else(|| NssmReadResultError::InvalidData("timestamp overflow".to_owned()))?;
        let payload = json!({
            "schemaVersion": 1,
            "token": token,
            "moduleId": MODULE_ID,
            "operation": operation,
            "createdAt": now.to_rfc3339(),
            "expiresAt": expires.to_rfc3339(),
            "arguments": safe_args,
            "broker": {
                "path": broker_path.to_string_lossy(),
                "sha256": broker_hash,
            }
        });
        let bytes = serde_json::to_vec_pretty(&payload)
            .map_err(|e| NssmReadResultError::InvalidData(e.to_string()))?;
        let digest = sha256_bytes(&bytes);
        write_new_file_synced(&request_path, &bytes)
            .map_err(|e| NssmReadResultError::InvalidData(e.to_string()))?;
        crate::win_native::set_file_owner_sid(&request_path, &caller_sid)
            .map_err(NssmReadResultError::InvalidData)?;

        let args = vec![
            "nssm-service".to_owned(),
            "execute-request".to_owned(),
            "--request-file".to_owned(),
            request_path.to_string_lossy().into_owned(),
            "--token".to_owned(),
            token.clone(),
            "--digest".to_owned(),
            digest.clone(),
            "--broker-sha256".to_owned(),
            broker_hash,
        ];

        let launch_outcome = (|| -> Result<i32, String> {
            let workdir = broker_path.parent();
            let cancel_pipe = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let pipe_worker = if let (Some(pipe), Some(secret)) = (secret_pipe, password) {
                let secret_copy = ZeroizingSecret::from_str_copy(secret.as_str());
                let cancel_flag = std::sync::Arc::clone(&cancel_pipe);
                Some(std::thread::spawn(move || {
                    pipe.serve_secret_cancellable(&secret_copy, &cancel_flag)
                }))
            } else {
                None
            };
            let exit_res = if crate::win_native::is_current_process_elevated() {
                crate::protected::run_hidden_process(
                    &broker_path,
                    &args,
                    workdir,
                    Duration::from_secs(180),
                    64 * 1024,
                )
                .map(|(code, _, _)| code)
                .map_err(|e| e.to_string())
            } else {
                crate::win_native::shell_execute_runas_wait(
                    &broker_path,
                    &args,
                    workdir,
                    Duration::from_secs(180),
                )
            };
            cancel_pipe.store(true, std::sync::atomic::Ordering::Release);
            if let Some(worker) = pipe_worker {
                let _ = worker.join();
            }
            exit_res
        })();

        let outcome = match launch_outcome {
            Ok(code) => {
                if result_path.is_file() {
                    Self::validate_and_read_result(&result_path, &token, &digest, operation)
                } else if code != 0 {
                    Err(NssmReadResultError::InvalidData(format!(
                        "Elevated Broker rejected NSSM operation (exit code {code})."
                    )))
                } else {
                    Err(NssmReadResultError::InvalidData(
                        "Elevated Broker produced no trusted result.".to_owned(),
                    ))
                }
            }
            Err(err) => Err(NssmReadResultError::InvalidData(err)),
        };

        try_delete_file(&request_path);
        try_delete_file(&result_path);
        outcome
    }

    #[cfg(not(windows))]
    pub fn run_elevated(
        _operation: &str,
        _arguments: &Map<String, Value>,
        _password: Option<&ZeroizingSecret>,
    ) -> Result<Value, NssmReadResultError> {
        let _ = (
            ensure_no_reparse_point,
            is_gui_pe_executable,
            is_trusted_broker,
            resolve_broker_executable,
        );
        Err(NssmReadResultError::InvalidData(
            "NSSM elevated operations require Windows.".to_owned(),
        ))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NssmReadResultError {
    InvalidData(String),
    Remote(NssmElevatedOperationException),
}

impl std::fmt::Display for NssmReadResultError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidData(msg) => f.write_str(msg),
            Self::Remote(exc) => write!(f, "{exc}"),
        }
    }
}

impl std::error::Error for NssmReadResultError {}

fn get_option_ci<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    let idx = args.iter().position(|a| a.eq_ignore_ascii_case(name))?;
    args.get(idx + 1).map(String::as_str)
}
