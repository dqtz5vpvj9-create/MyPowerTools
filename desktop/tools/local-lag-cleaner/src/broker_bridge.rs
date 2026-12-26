//! Typed integration with `mpt-broker` approval operations.
//!
//! All elevated service restarts and bounded PID 4 `File` handle diagnostics go strictly
//! through `mpt_broker::BrokerClient`'s strongly typed APIs (zero arbitrary commands,
//! zero automatic elevation, explicit user consent, and digest-bound single-use requests).

#![cfg(feature = "backend")]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::Result;
use mpt_broker::audit::AuditLog;
use mpt_broker::client::{
    BrokerClient, BrokerClientError, BrokerClock, BrokerIdentityProvider, BrokerLauncher,
    BrokerPolicy, CleanerRestartRequest, CleanerServiceAction, FileHandleDiagnosticRequest,
    SystemBrokerClock, WindowsIdentityProvider, WindowsShellExecuteLauncher,
};
use mpt_broker::file_handles::ElevatedFileHandleDiagnosticResult;
use mpt_broker::lag_cleaner::CleanupExecutionResult as BrokerExecutionResult;
use mpt_broker::protected::{
    LEGACY_BROKER_FILE_NAME, RUST_BROKER_FILE_NAME, contains_reparse_point_within,
    ensure_no_reparse_point, is_hex, is_reparse_point, local_app_data_dir, normalize_lexical,
    reject_device_or_ads_path,
};
use tokio_util::sync::CancellationToken;

use crate::models::{
    CleanupAction, CleanupExecutionResult, CleanupItemResult, FileHandlePathGroupSnapshot,
    FileSystemFilterInstanceSnapshot, SystemFileHandleAttribution,
};

pub const MAX_FILE_HANDLE_SAMPLES: usize = 512;
pub const MAX_EXPECTED_FILE_HANDLES: u64 = 50_000_000;

pub type FileHandleBrokerTuple = (
    SystemFileHandleAttribution,
    Vec<FileHandlePathGroupSnapshot>,
    Vec<FileSystemFilterInstanceSnapshot>,
    bool,
);

/// Maps a local `CleanupAction` to the strict `mpt-broker` service-action allowlist.
pub fn to_broker_service_action(action: CleanupAction) -> Option<CleanerServiceAction> {
    match action {
        CleanupAction::DeliveryOptimization => Some(CleanerServiceAction::DeliveryOptimization),
        CleanupAction::NvidiaContainer => Some(CleanerServiceAction::NvidiaContainer),
        CleanupAction::RemoteDesktop => Some(CleanerServiceAction::RemoteDesktop),
        CleanupAction::WindowsSearch => Some(CleanerServiceAction::WindowsSearch),
        CleanupAction::McpResidue | CleanupAction::WeFlow => None,
    }
}

/// Maps a `mpt-broker` `CleanupAction` back to `models::CleanupAction`.
pub fn from_broker_cleanup_action(action: mpt_broker::CleanupAction) -> CleanupAction {
    match action {
        mpt_broker::CleanupAction::McpResidue => CleanupAction::McpResidue,
        mpt_broker::CleanupAction::WeFlow => CleanupAction::WeFlow,
        mpt_broker::CleanupAction::DeliveryOptimization => CleanupAction::DeliveryOptimization,
        mpt_broker::CleanupAction::NvidiaContainer => CleanupAction::NvidiaContainer,
        mpt_broker::CleanupAction::RemoteDesktop => CleanupAction::RemoteDesktop,
        mpt_broker::CleanupAction::WindowsSearch => CleanupAction::WindowsSearch,
    }
}

/// Converts a `mpt-broker` execution result into our crate's wire struct.
pub fn from_broker_execution_result(res: BrokerExecutionResult) -> CleanupExecutionResult {
    CleanupExecutionResult {
        plan_id: res.plan_id,
        action: from_broker_cleanup_action(res.action),
        succeeded: res.succeeded,
        completed_at_utc: res.completed_at_utc,
        items: res
            .items
            .into_iter()
            .map(|i| CleanupItemResult {
                target: i.target,
                succeeded: i.succeeded,
                message: i.message,
            })
            .collect(),
        verification_passed: res.verification_passed,
        verification_summary: res.verification_summary,
        recovery_summary: res.recovery_summary,
    }
}

/// Converts a `mpt-broker` file-handle diagnostic result into local wire structs.
pub fn from_broker_file_handle_result(
    res: ElevatedFileHandleDiagnosticResult,
) -> FileHandleBrokerTuple {
    let attr = SystemFileHandleAttribution {
        total_file_handles: res.attribution.total_file_handles,
        requested_samples: res.attribution.requested_samples,
        attempted_samples: res.attribution.attempted_samples,
        duplicated_samples: res.attribution.duplicated_samples,
        resolved_path_samples: res.attribution.resolved_path_samples,
        requires_administrator: res.attribution.requires_administrator,
        summary: res.attribution.summary,
        requires_kernel_driver: res.attribution.requires_kernel_driver,
        native_error_code: res.attribution.native_error_code,
    };
    let groups = res
        .path_groups
        .into_iter()
        .map(|g| FileHandlePathGroupSnapshot {
            path_group: g.path_group,
            file_kind: g.file_kind,
            sample_count: g.sample_count,
            sample_share_percent: g.sample_share_percent,
            examples: g.examples,
        })
        .collect();
    let instances = res
        .filter_instances
        .into_iter()
        .map(|i| FileSystemFilterInstanceSnapshot {
            filter_name: i.filter_name,
            volume_name: i.volume_name,
            altitude: i.altitude,
            instance_name: i.instance_name,
            frame: i.frame,
            volume_status: i.volume_status,
        })
        .collect();
    (attr, groups, instances, res.debug_privilege_enabled)
}

/// Builds and strictly validates a typed `CleanerRestartRequest` requiring explicit consent.
pub fn build_cleaner_restart_request(
    state_directory: &Path,
    plan_id: &str,
    action: CleanupAction,
    confirmation_token: &str,
    allow_disconnect: bool,
    allow_service_restart: bool,
    reason: impl Into<String>,
) -> Result<CleanerRestartRequest> {
    let broker_action = to_broker_service_action(action).ok_or_else(|| {
        anyhow::anyhow!("[plan.rejected] 管理员 Broker 仅接受 Windows 服务重启计划。")
    })?;
    if !is_hex(plan_id, 32) {
        anyhow::bail!("[validation.failed] planId 必须为 32 位十六进制字符串。");
    }
    let normalized_token = confirmation_token.trim().to_ascii_uppercase();
    if !is_hex(&normalized_token, 8) {
        anyhow::bail!("[validation.failed] confirmationToken 必须为 8 位十六进制字符串。");
    }
    if !allow_service_restart {
        anyhow::bail!("[plan.rejected] 该计划会重启 Windows 服务；请显式确认服务重启。");
    }
    if broker_action.may_disconnect() && !allow_disconnect {
        anyhow::bail!("[plan.rejected] 该计划会断开远程桌面；请显式确认允许断开会话。");
    }
    reject_device_or_ads_path(state_directory)
        .map_err(|e| anyhow::anyhow!("[validation.failed] {e}"))?;
    if !state_directory.is_absolute() {
        anyhow::bail!("[validation.failed] stateDirectory 必须为绝对路径。");
    }
    Ok(CleanerRestartRequest {
        state_directory: state_directory.to_path_buf(),
        plan_id: plan_id.to_string(),
        action: broker_action,
        confirmation_token: normalized_token,
        allow_disconnect,
        allow_service_restart,
        reason: reason.into(),
    })
}

/// Builds and strictly validates a bounded read-only PID 4 `File` handle diagnostic request.
pub fn build_file_handle_request(
    file_type_index: u16,
    expected_file_handles: u64,
    maximum_samples: usize,
    reason: impl Into<String>,
) -> Result<FileHandleDiagnosticRequest> {
    if file_type_index == 0 {
        anyhow::bail!("[validation.failed] fileTypeIndex 必须大于 0。");
    }
    if expected_file_handles == 0 || expected_file_handles > MAX_EXPECTED_FILE_HANDLES {
        anyhow::bail!(
            "[validation.failed] expectedFileHandles 超出安全范围 (1..={MAX_EXPECTED_FILE_HANDLES})。"
        );
    }
    if !(1..=MAX_FILE_HANDLE_SAMPLES).contains(&maximum_samples) {
        anyhow::bail!(
            "[validation.failed] maximumSamples 超出安全范围 (1..={MAX_FILE_HANDLE_SAMPLES})。"
        );
    }
    Ok(FileHandleDiagnosticRequest {
        file_type_index,
        expected_file_handles,
        maximum_samples,
        reason: reason.into(),
    })
}

/// Resolves packaged `mpt-broker.exe` (or legacy `MyPowerTools.ElevatedBroker.exe`) without searching `PATH`.
pub fn resolve_packaged_broker_executable(
    host_executable: &Path,
    local_app_data: Option<&Path>,
) -> Result<PathBuf, String> {
    resolve_packaged_broker_executable_within(host_executable, local_app_data, None)
}

/// Resolves packaged broker exe, bounding reparse checks to `reparse_stop_root` when supplied.
pub fn resolve_packaged_broker_executable_within(
    host_executable: &Path,
    local_app_data: Option<&Path>,
    reparse_stop_root: Option<&Path>,
) -> Result<PathBuf, String> {
    reject_device_or_ads_path(host_executable)?;
    if !host_executable.is_absolute() {
        return Err("Host executable path must be absolute.".to_owned());
    }
    let norm_host = normalize_lexical(host_executable);
    let host_dir = norm_host.parent().ok_or_else(|| "Host executable has no parent directory.".to_owned())?;
    let mut dirs = vec![host_dir.to_path_buf(), host_dir.join("Broker")];
    if let Some(parent) = host_dir.parent() {
        dirs.push(parent.join("Broker"));
    }
    if let Some(local) = local_app_data {
        reject_device_or_ads_path(local)?;
        if local.is_absolute() {
            let install_root = normalize_lexical(local).join("Programs").join("MyPowerTools");
            dirs.push(install_root.clone());
            dirs.push(install_root.join("Broker"));
        }
    }
    for dir in dirs {
        for name in [RUST_BROKER_FILE_NAME, LEGACY_BROKER_FILE_NAME] {
            let candidate = dir.join(name);
            if candidate.is_file() || is_reparse_point(&candidate) {
                reject_device_or_ads_path(&candidate)?;
                let has_reparse = match reparse_stop_root {
                    Some(stop) => contains_reparse_point_within(stop, &candidate),
                    None => ensure_no_reparse_point(&candidate).is_err(),
                };
                if has_reparse {
                    return Err("Broker executable path contains a reparse point.".to_owned());
                }
                return Ok(normalize_lexical(&candidate));
            }
        }
    }
    Err(format!("No packaged broker executable found for {}.", norm_host.display()))
}

/// Abstraction over typed `mpt-broker` operations so tests run completely offline without UAC.
pub trait BrokerGateway: Send + Sync {
    fn execute_service_restart(
        &self,
        request: &CleanerRestartRequest,
        cancel: Option<&AtomicBool>,
    ) -> Result<CleanupExecutionResult>;

    fn execute_file_handle_diagnostic(
        &self,
        request: &FileHandleDiagnosticRequest,
        cancel: Option<&AtomicBool>,
    ) -> Result<FileHandleBrokerTuple>;
}

/// Production/injectable adapter delegating directly to `mpt_broker::BrokerClient`.
pub struct MptBrokerGateway {
    broker_executable: Option<PathBuf>,
    request_base_dir: PathBuf,
    audit_path: PathBuf,
    audit_protected_root: Option<PathBuf>,
    policy: BrokerPolicy,
    launcher: Arc<dyn BrokerLauncher>,
    identity: Arc<dyn BrokerIdentityProvider>,
    clock: Arc<dyn BrokerClock>,
}

impl MptBrokerGateway {
    /// Creates a gateway configured with explicit dependencies (ideal for offline tests).
    #[allow(clippy::too_many_arguments)]
    pub fn with_components(
        broker_executable: PathBuf,
        request_base_dir: PathBuf,
        audit_path: PathBuf,
        audit_protected_root: Option<PathBuf>,
        policy: BrokerPolicy,
        launcher: Arc<dyn BrokerLauncher>,
        identity: Arc<dyn BrokerIdentityProvider>,
        clock: Arc<dyn BrokerClock>,
    ) -> Self {
        Self {
            broker_executable: Some(broker_executable),
            request_base_dir,
            audit_path,
            audit_protected_root,
            policy,
            launcher,
            identity,
            clock,
        }
    }

    /// Creates a production gateway resolving the packaged `mpt-broker.exe` across supported layouts.
    /// Does not spawn any process or request elevation until an explicit approved call runs.
    pub fn for_current_host(request_base_dir: PathBuf, audit_path: PathBuf) -> Self {
        Self {
            broker_executable: None,
            request_base_dir,
            audit_path,
            audit_protected_root: None,
            policy: BrokerPolicy::default(),
            launcher: Arc::new(WindowsShellExecuteLauncher),
            identity: Arc::new(WindowsIdentityProvider),
            clock: Arc::new(SystemBrokerClock),
        }
    }

    fn with_client<T>(
        &self,
        f: impl FnOnce(&BrokerClient<'_>) -> Result<T, BrokerClientError>,
    ) -> Result<T> {
        let audit = AuditLog::new(&self.audit_path, self.audit_protected_root.as_deref())
            .map_err(|e| anyhow::anyhow!("[io.failed] 无法打开 Broker 审计日志：{e}"))?;
        let broker_executable = match &self.broker_executable {
            Some(exe) => exe.clone(),
            None => {
                if self.policy.require_windows && !cfg!(windows) {
                    return Err(anyhow::anyhow!(
                        "[platform.unsupported] Elevated broker requests require Windows."
                    ));
                }
                let host_exe = std::env::current_exe().map_err(|e| {
                    anyhow::anyhow!("[permission.required] Host executable path unavailable: {e}")
                })?;
                let local_app_data = local_app_data_dir();
                resolve_packaged_broker_executable_within(
                    &host_exe,
                    local_app_data.as_deref(),
                    self.policy.reparse_stop_root.as_deref(),
                )
                .map_err(|e| anyhow::anyhow!("[permission.required] {e}"))?
            }
        };
        let client = BrokerClient::new(
            broker_executable,
            self.request_base_dir.clone(),
            &audit,
            self.policy.clone(),
            Arc::clone(&self.launcher),
            Arc::clone(&self.identity),
            Arc::clone(&self.clock),
        );
        f(&client).map_err(map_broker_error)
    }
}

impl BrokerGateway for MptBrokerGateway {
    fn execute_service_restart(
        &self,
        request: &CleanerRestartRequest,
        cancel: Option<&AtomicBool>,
    ) -> Result<CleanupExecutionResult> {
        self.with_client(|client| client.execute_cleaner_restart(request, cancel))
            .map(from_broker_execution_result)
    }

    fn execute_file_handle_diagnostic(
        &self,
        request: &FileHandleDiagnosticRequest,
        cancel: Option<&AtomicBool>,
    ) -> Result<FileHandleBrokerTuple> {
        self.with_client(|client| client.execute_file_handle_diagnostic(request, cancel))
            .map(from_broker_file_handle_result)
    }
}

fn map_broker_error(err: BrokerClientError) -> anyhow::Error {
    match err {
        BrokerClientError::UnsupportedPlatform(msg) => {
            anyhow::anyhow!("[platform.unsupported] {msg}")
        }
        BrokerClientError::InvalidRequest(msg) => anyhow::anyhow!("[validation.failed] {msg}"),
        BrokerClientError::UacCancelled | BrokerClientError::Cancelled => {
            anyhow::anyhow!("[operation.cancelled] {err}")
        }
        BrokerClientError::TimedOut => anyhow::anyhow!("[operation.timeout] {err}"),
        BrokerClientError::Expired(msg) | BrokerClientError::Tampered(msg) => {
            anyhow::anyhow!("[plan.rejected] {msg}")
        }
        BrokerClientError::UntrustedBroker(_)
        | BrokerClientError::NotGuiExecutable(_)
        | BrokerClientError::IdentityMismatch(_)
        | BrokerClientError::ReparsePoint(_) => anyhow::anyhow!("[permission.required] {err}"),
        other => anyhow::anyhow!("[broker.failed] {other}"),
    }
}

/// Runs a typed `mpt-broker` service restart request off the async executor thread.
/// Preserves `Send` across `.await` and avoids any polling loop.
pub async fn run_service_restart_via_broker(
    gateway: Arc<dyn BrokerGateway>,
    request: CleanerRestartRequest,
    cancel: CancellationToken,
) -> Result<CleanupExecutionResult> {
    let cancel_flag = Arc::new(AtomicBool::new(cancel.is_cancelled()));
    let flag_watcher = Arc::clone(&cancel_flag);
    let watcher_token = cancel.clone();
    let handle = tokio::task::spawn_blocking(move || {
        gateway.execute_service_restart(&request, Some(flag_watcher.as_ref()))
    });
    tokio::pin!(handle);
    tokio::select! {
        res = &mut handle => {
            res.map_err(|e| anyhow::anyhow!("[broker.failed] Broker 任务异常终止：{e}"))?
        }
        _ = watcher_token.cancelled() => {
            cancel_flag.store(true, Ordering::Release);
            handle
                .await
                .map_err(|e| anyhow::anyhow!("[broker.failed] Broker 任务异常终止：{e}"))?
        }
    }
}

/// Runs a typed bounded PID 4 `File` handle diagnostic request off the async executor thread.
/// Preserves `Send` across `.await` and avoids any polling loop.
pub async fn run_file_handle_diagnostic_via_broker(
    gateway: Arc<dyn BrokerGateway>,
    request: FileHandleDiagnosticRequest,
    cancel: CancellationToken,
) -> Result<FileHandleBrokerTuple> {
    let cancel_flag = Arc::new(AtomicBool::new(cancel.is_cancelled()));
    let flag_watcher = Arc::clone(&cancel_flag);
    let watcher_token = cancel.clone();
    let handle = tokio::task::spawn_blocking(move || {
        gateway.execute_file_handle_diagnostic(&request, Some(flag_watcher.as_ref()))
    });
    tokio::pin!(handle);
    tokio::select! {
        res = &mut handle => {
            res.map_err(|e| anyhow::anyhow!("[broker.failed] Broker 诊断任务异常终止：{e}"))?
        }
        _ = watcher_token.cancelled() => {
            cancel_flag.store(true, Ordering::Release);
            handle
                .await
                .map_err(|e| anyhow::anyhow!("[broker.failed] Broker 诊断任务异常终止：{e}"))?
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mpt_broker::protected::paths_equal;
    use std::sync::atomic::AtomicU64;

    static COUNTER: AtomicU64 = AtomicU64::new(0);
    struct TempDir(PathBuf);
    impl TempDir {
        fn new(label: &str) -> Self {
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("mpt-llc-brk-{label}-{}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("mkdir");
            Self(dir)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    fn touch(p: &Path) {
        std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        std::fs::write(p, b"MZ").expect("write");
    }

    #[test]
    fn packaged_broker_lookup_handles_layouts_and_rejects_bad_paths() {
        let root = TempDir::new("layouts");
        let root_host = root.0.join("MyPowerTools.exe");
        let rust_broker = root.0.join("Broker").join(RUST_BROKER_FILE_NAME);
        touch(&root_host);
        touch(&root.0.join("Broker").join(LEGACY_BROKER_FILE_NAME));
        touch(&rust_broker);
        let found = resolve_packaged_broker_executable_within(&root_host, None, Some(&root.0)).unwrap();
        assert!(paths_equal(&found, &rust_broker));
        let runner = root.0.join("Runner").join("mpt-runner.exe");
        touch(&runner);
        assert!(paths_equal(&resolve_packaged_broker_executable_within(&runner, None, Some(&root.0)).unwrap(), &rust_broker));
        let nested = TempDir::new("nested");
        let nested_host = nested.0.join("modules/local-lag-cleaner/LocalLagCleaner.Runtime.exe");
        let local = nested.0.join("local");
        let local_broker = local.join("Programs/MyPowerTools/Broker").join(RUST_BROKER_FILE_NAME);
        touch(&nested_host);
        touch(&local_broker);
        assert!(paths_equal(&resolve_packaged_broker_executable_within(&nested_host, Some(&local), Some(&nested.0)).unwrap(), &local_broker));
        assert!(resolve_packaged_broker_executable_within(&nested_host, None, Some(&nested.0)).is_err());
        assert!(resolve_packaged_broker_executable_within(Path::new("rel/host.exe"), None, None).is_err());
        assert!(resolve_packaged_broker_executable_within(Path::new(r"\\?\C:\a\host.exe"), None, None).is_err());
        #[cfg(unix)]
        {
            let decoy = root.0.join("decoy.exe");
            touch(&decoy);
            std::os::unix::fs::symlink(&decoy, root.0.join(RUST_BROKER_FILE_NAME)).expect("symlink");
            assert!(resolve_packaged_broker_executable_within(&root_host, None, Some(&root.0)).unwrap_err().contains("reparse"));
        }
    }
}
