//! Tightly scoped elevated broker and IPC caller library for MyPowerTools.
//!
//! Preserves explicit user consent, one-time request tokens bound to SHA-256 digests and
//! broker executable identity, strict canonical/reparse-free path validation, audit
//! logging with secret redaction, Windows elevation boundaries, and rollback.
//!
//! Arbitrary command execution is intentionally absent. Only the seven declared
//! compatibility routes are accepted by [`cli::dispatch`].

pub mod audit;
pub mod brokers;
pub mod cli;
pub mod client;
pub mod file_handles;
pub mod json_util;
pub mod lag_cleaner;
pub mod nssm;
pub mod nssm_settings;
pub mod portproxy;
pub mod protected;
pub mod task_installer;
pub mod time_util;
#[cfg(windows)]
pub(crate) mod win_native;

pub use audit::{AuditError, AuditLog, BrokerAuditEntry, redact_sensitive};
pub use client::{
    AdbForwarderPendingRequest, AdbPortProxyAction, AdbPortProxyOutcome, AdbPortProxyRequest,
    BrokerClient, BrokerClientError, BrokerClock, BrokerIdentityProvider, BrokerLaunchError,
    BrokerLaunchSpec, BrokerLauncher, BrokerPolicy, CleanerRestartRequest, CleanerServiceAction,
    FileHandleDiagnosticRequest, NssmControlAction, NssmOperation, NssmRequest,
    RemapRegistrationRequest, SystemBrokerClock, WindowsIdentityProvider,
    WindowsShellExecuteLauncher, poll_authenticated_result_json,
};
pub use brokers::{
    AutostartBroker, AutostartService, BrokerDecision, BrokerOperationResult, NetworkBroker,
    NetworkBrokerBackend, PortProxyChangeSet, PortProxyRollbackAction, PortProxyRule,
    PrivilegeDecision, PrivilegeRequest, PrivilegedBroker, SecretBroker, SecretReference,
    SecretStore, ServiceBroker, ServiceManager, ServiceStatus, WindowsNetworkBroker,
};
pub use file_handles::{
    ElevatedFileHandleDiagnosticClient, ElevatedFileHandleDiagnosticResult,
    FileHandlePathGroupSnapshot, FileSystemFilterInstanceSnapshot, HandleObservation,
    HandleProbeError, HandleProbeOutput, SystemFileHandleAttribution,
    SystemFileHandleDiagnosticExecutor, SystemFileHandleExecutionContext, SystemHandleProbe,
};
pub use lag_cleaner::{
    CleanupAction, CleanupExecutionResult, CleanupItemResult, CleanupPlan, CleanupTarget,
    ElevatedCleanupClient, LocalLagCleanerCleanupExecutor, LocalLagCleanerExecutionContext,
    McpCleanupEvidenceKind, McpCleanupGroupEvidence, McpSessionIdentity, RemediationRisk,
    ServiceCleanupDefinition, ServiceRestarter,
};
pub use nssm::{
    NssmElevatedClient, NssmElevatedOperationException, NssmExecutionContext, NssmExitAction,
    NssmExitRule, NssmHook, NssmMigrationSnapshot, NssmRegistryKeySnapshot,
    NssmRegistryValueSnapshot, NssmServiceApprovalExecutor, NssmServiceBackend,
    NssmServiceConfiguration, NssmServiceSnapshot, NssmServiceState, NssmStartupType,
    NssmValidatedRequest,
};
pub use portproxy::{
    AdbPortProxyApprovalClient, AdbPortProxyApprovalExecutionContext, AdbPortProxyApprovalExecutor,
    AdbPortProxyPreState, AdbPortProxyPrecondition, StagedPortProxyApproval,
};
pub use protected::{
    IMAGE_SUBSYSTEM_WINDOWS_GUI, LEGACY_BROKER_FILE_NAME, RUST_BROKER_FILE_NAME,
    already_matches_sha256, contains_reparse_point, contains_reparse_point_within,
    ensure_no_reparse_point, ensure_no_reparse_point_on_existing_ancestor, fixed_hex_eq,
    is_gui_pe_executable, is_hex, is_inside, is_protected_location, is_reparse_point,
    is_trusted_broker, is_user_install_broker, parse_pe_subsystem, reject_device_or_ads_path,
    resolve_broker_executable, resolve_sibling_broker_executable, resolve_system_executable,
    sha256_bytes, sha256_file,
};
pub use task_installer::{
    InputRemapTaskState, TaskInstallerPaths, TaskSchedulerRunner, WindowsInputRemapTaskInstaller,
};
pub use time_util::{Timestamp, ZeroizingSecret, random_hex_token, random_upper_hex_token};
