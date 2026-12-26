use crate::models::{
    ActionAvailability, InputRemapTaskState, RemapActionAuditEntry, RemapActionStatus,
    RemapHostMetadata, RemapInstallState, RuntimeError, WinSpaceTaskStatus, format_rfc3339_utc,
};
use crate::store;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const TASK_NAME: &str = r"\MyPowerTools WinSpace Shift";
/// Compatibility filename expected by `mpt-broker.exe` (`input-remap install --source`).
pub const HOST_FILE_NAME: &str = "MyPowerTools.InputRemapHost.exe";
/// Rust interactive Win+Space -> Left-Shift remapper binary name.
pub const RUST_REMAP_FILE_NAME: &str = "mpt-remap.exe";
/// Rust elevated approval broker binary name.
pub const RUST_BROKER_FILE_NAME: &str = "mpt-broker.exe";
/// Retired .NET elevated broker binary name (detected for migration warnings, never launched).
pub const LEGACY_BROKER_FILE_NAME: &str = "MyPowerTools.ElevatedBroker.exe";
/// Core-managed maintenance directory under `Program Files\MyPowerTools`.
pub const MAINTENANCE_DIR_NAME: &str = "Maintenance";
/// Core-managed enrollment marker filename (`{"schema":1,"enrolled":true}`).
pub const MAINTENANCE_ENROLLED_FILE_NAME: &str = "enrolled.json";
/// Protected core maintenance executable expected alongside `enrolled.json`.
pub const MAINTENANCE_EXECUTABLE_FILE_NAME: &str = "mpt-maintenance.exe";
/// Reason code reported when core manages normal-user `mpt-remap.exe` without elevation.
pub const MANAGED_BY_CORE_CODE: &str = "managed-by-core";
pub const MAX_ENROLLMENT_FILE_BYTES: u64 = 16 * 1024;

pub const CONFIG_REL_PATH: &str = "state/tools/ime-manager/win-space-shift.json";
pub const TASK_STATE_REL_PATH: &str = "state/tools/ime-manager/win-space-shift-task.json";
pub const STAGING_DIR_REL_PATH: &str = "state/tools/ime-manager/staging";
pub const IMAGE_SUBSYSTEM_WINDOWS_GUI: u16 = 2;
pub const MAX_HOST_BINARY_BYTES: u64 = 128 * 1024 * 1024;

const DOTNET_UNIX_EPOCH_TICKS: i64 = 621_355_968_000_000_000;
static STAGE_SEQ: AtomicU64 = AtomicU64::new(1);

/// Installed executable locations inspected without searching `PATH`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ActionHostLayout {
    pub remap_executable: Option<PathBuf>,
    pub broker_executable: Option<PathBuf>,
    pub legacy_remap_executable: Option<PathBuf>,
    pub legacy_broker_executable: Option<PathBuf>,
    pub protected_host_path: Option<PathBuf>,
}

/// Security and platform policy governing Win+Space remap validation and broker execution.
#[derive(Clone, Debug)]
pub struct ActionPolicy {
    pub require_windows: bool,
    pub require_gui_pe: bool,
    pub require_trusted_location: bool,
    pub require_user_identity: bool,
    pub reparse_stop_root: Option<PathBuf>,
    pub request_timeout: Duration,
}

impl Default for ActionPolicy {
    fn default() -> Self {
        Self {
            require_windows: true,
            require_gui_pe: true,
            require_trusted_location: true,
            require_user_identity: true,
            reparse_stop_root: None,
            request_timeout: Duration::from_secs(180),
        }
    }
}

/// Validated, non-arbitrary launch request passed to [`BrokerLauncher`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BrokerLaunchSpec {
    pub executable: PathBuf,
    pub args: Vec<String>,
    pub working_dir: PathBuf,
    pub timeout: Duration,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BrokerLaunchError {
    UacCancelled,
    Cancelled,
    TimedOut,
    Failed(String),
}

/// Elevation launch boundary. Production uses `ShellExecuteExW` (`runas`, `SW_HIDE`) only.
pub trait BrokerLauncher: Send + Sync {
    fn launch_elevated_gui(
        &self,
        spec: &BrokerLaunchSpec,
        cancel: Option<&AtomicBool>,
    ) -> Result<i32, BrokerLaunchError>;
}

/// Caller identity and file-owner verification boundary.
pub trait UserIdentityProvider: Send + Sync {
    fn current_user_sid(&self) -> anyhow::Result<String>;
    fn verify_file_owner(&self, path: &Path, expected_sid: &str) -> anyhow::Result<()>;
}

/// Strongly typed protected-task operations dispatched solely through `mpt-broker.exe`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemapActionRequest {
    Install {
        data_root: PathBuf,
        source_path: PathBuf,
        reason: String,
    },
    Migrate {
        data_root: PathBuf,
        source_path: PathBuf,
        reason: String,
    },
    Uninstall {
        data_root: PathBuf,
        reason: String,
    },
}

impl RemapActionRequest {
    pub const fn action_name(&self) -> &'static str {
        match self {
            Self::Install { .. } => "input-remap.install",
            Self::Migrate { .. } => "input-remap.migrate",
            Self::Uninstall { .. } => "input-remap.uninstall",
        }
    }

    pub fn data_root(&self) -> &Path {
        match self {
            Self::Install { data_root, .. }
            | Self::Migrate { data_root, .. }
            | Self::Uninstall { data_root, .. } => data_root,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemapActionOutcome {
    pub action: String,
    pub status: RemapActionStatus,
    pub broker_executable: String,
    pub source_file_name: String,
    pub staged_source_path: Option<String>,
    pub user_sid_verified: bool,
}

pub fn get_protected_host_path() -> anyhow::Result<PathBuf> {
    #[cfg(windows)]
    {
        let program_files = windows::known_program_files()
            .ok_or_else(|| anyhow::anyhow!("Windows Program Files 目录不可用。"))?;
        Ok(program_files
            .join("MyPowerTools")
            .join("InputRemap")
            .join(HOST_FILE_NAME))
    }
    #[cfg(not(windows))]
    {
        anyhow::bail!("Win+Space 映射受保护任务仅支持 Windows。")
    }
}

pub fn is_rust_remap_source(path: &Path) -> bool {
    file_name_eq_ci(path, RUST_REMAP_FILE_NAME)
}

pub fn is_legacy_remap_source(path: &Path) -> bool {
    file_name_eq_ci(path, HOST_FILE_NAME)
}

pub fn is_rust_broker(path: &Path) -> bool {
    file_name_eq_ci(path, RUST_BROKER_FILE_NAME)
}

pub fn is_legacy_broker(path: &Path) -> bool {
    file_name_eq_ci(path, LEGACY_BROKER_FILE_NAME)
}

/// Discovers installed Rust `mpt-remap.exe` / `mpt-broker.exe` and detects retired .NET
/// binaries strictly relative to `host_executable` and `install_root` (never searching `PATH`).
pub fn discover_action_hosts(
    host_executable: Option<&Path>,
    install_root: Option<&Path>,
    protected_host_path: Option<&Path>,
) -> ActionHostLayout {
    let mut remap_candidates = Vec::new();
    let mut broker_candidates = Vec::new();
    let mut legacy_remap_candidates = Vec::new();
    let mut legacy_broker_candidates = Vec::new();

    if let Some(host) = host_executable.filter(|p| p.is_absolute()) {
        let norm = normalize_lexical(host);
        if let Some(host_dir) = norm.parent() {
            remap_candidates.push(host_dir.join(RUST_REMAP_FILE_NAME));
            broker_candidates.push(host_dir.join(RUST_BROKER_FILE_NAME));
            legacy_remap_candidates.push(host_dir.join(HOST_FILE_NAME));
            legacy_broker_candidates.push(host_dir.join(LEGACY_BROKER_FILE_NAME));
            if let Some(parent) = host_dir.parent() {
                remap_candidates.push(parent.join("InputRemap").join(RUST_REMAP_FILE_NAME));
                broker_candidates.push(parent.join("Broker").join(RUST_BROKER_FILE_NAME));
                legacy_remap_candidates.push(parent.join("InputRemap").join(HOST_FILE_NAME));
                legacy_broker_candidates.push(parent.join("Broker").join(LEGACY_BROKER_FILE_NAME));
            }
        }
    }

    if let Some(root) = install_root.filter(|p| p.is_absolute()) {
        let norm = normalize_lexical(root);
        remap_candidates.push(norm.join("InputRemap").join(RUST_REMAP_FILE_NAME));
        remap_candidates.push(norm.join(RUST_REMAP_FILE_NAME));
        broker_candidates.push(norm.join("Broker").join(RUST_BROKER_FILE_NAME));
        broker_candidates.push(norm.join(RUST_BROKER_FILE_NAME));
        legacy_remap_candidates.push(norm.join("InputRemap").join(HOST_FILE_NAME));
        legacy_broker_candidates.push(norm.join("Broker").join(LEGACY_BROKER_FILE_NAME));
    }

    let remap_executable = first_existing_file(&remap_candidates);
    let broker_executable = first_existing_file(&broker_candidates);
    let remap_hash = remap_executable
        .as_deref()
        .and_then(|p| sha256_file(p).ok());

    let legacy_remap_executable = legacy_remap_candidates
        .into_iter()
        .find(|candidate| {
            if !candidate.is_file() {
                return false;
            }
            match (&remap_hash, sha256_file(candidate).ok()) {
                (Some(rust_h), Some(leg_h)) => !fixed_hex_eq(rust_h, &leg_h),
                _ => true,
            }
        })
        .map(|p| normalize_lexical(&p));

    let legacy_broker_executable = first_existing_file(&legacy_broker_candidates);

    ActionHostLayout {
        remap_executable,
        broker_executable,
        legacy_remap_executable,
        legacy_broker_executable,
        protected_host_path: protected_host_path.map(normalize_lexical),
    }
}

pub fn discover_installed_action_hosts() -> ActionHostLayout {
    let host_exe = std::env::current_exe().ok();
    let install_root = local_app_data_dir().map(|p| p.join("Programs").join("MyPowerTools"));
    let protected = get_protected_host_path().ok();
    discover_action_hosts(
        host_exe.as_deref(),
        install_root.as_deref(),
        protected.as_deref(),
    )
}

pub fn read_task_status(root: &Path) -> WinSpaceTaskStatus {
    let state = store::read_task_state(root);
    let protected_host_path = state
        .as_ref()
        .map(|s| s.protected_host_path.clone())
        .or_else(|| get_protected_host_path().ok().map(|p| p.display().to_string()));
    let installed = match (&state, protected_host_path.as_deref()) {
        (Some(_), Some(host)) => Path::new(host).is_file() && !is_reparse_point(Path::new(host)),
        _ => false,
    };
    WinSpaceTaskStatus {
        task_name: state
            .as_ref()
            .map(|s| s.task_name.clone())
            .unwrap_or_else(|| TASK_NAME.to_owned()),
        installed,
        state_present: state.is_some(),
        protected_host_path,
        installed_at: state.map(|s| s.installed_at),
    }
}

pub fn is_managed_by_core(status: &RemapActionStatus) -> bool {
    status.install_action.reason_code.as_deref() == Some(MANAGED_BY_CORE_CODE)
        && status.migrate_action.reason_code.as_deref() == Some(MANAGED_BY_CORE_CODE)
        && status.uninstall_action.reason_code.as_deref() == Some(MANAGED_BY_CORE_CODE)
}

pub fn read_task_status_with_action_status(
    root: &Path,
    status: &RemapActionStatus,
) -> WinSpaceTaskStatus {
    if is_managed_by_core(status) {
        let state = store::read_task_state(root);
        return WinSpaceTaskStatus {
            task_name: state
                .as_ref()
                .map(|s| s.task_name.clone())
                .unwrap_or_else(|| status.task_name.clone()),
            installed: status.installed,
            state_present: state.is_some(),
            protected_host_path: status.protected_host_path.clone(),
            installed_at: state.map(|s| s.installed_at),
        };
    }
    read_task_status(root)
}

/// Strictly parses `ProgramFiles/MyPowerTools/Maintenance/enrolled.json`.
pub fn parse_enrolled_marker_json(raw: &str) -> bool {
    let trimmed = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    match serde_json::from_str::<serde_json::Value>(trimmed) {
        Ok(serde_json::Value::Object(map)) => {
            map.get("schema").and_then(serde_json::Value::as_u64) == Some(1)
                && map.get("enrolled").and_then(serde_json::Value::as_bool) == Some(true)
        }
        _ => false,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum CoreEnrollment {
    NotEnrolled,
    Enrolled { maintenance_executable: PathBuf },
    Untrusted(String),
}

fn maintenance_dir_for_protected_host(protected_host: &Path) -> Option<PathBuf> {
    if !protected_host.is_absolute() {
        return None;
    }
    let norm = normalize_lexical(protected_host);
    let parent = norm.parent()?;
    if file_name_eq_ci(parent, "InputRemap") {
        Some(parent.parent()?.join(MAINTENANCE_DIR_NAME))
    } else if file_name_eq_ci(parent, "MyPowerTools") {
        Some(parent.join(MAINTENANCE_DIR_NAME))
    } else if file_name_eq_ci(parent, MAINTENANCE_DIR_NAME) {
        Some(parent.to_path_buf())
    } else {
        None
    }
}

fn read_enrolled_marker(path: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_ENROLLMENT_FILE_BYTES {
        return false;
    }
    let Ok(file) = open_shared_read(path) else {
        return false;
    };
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    if file
        .take(MAX_ENROLLMENT_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .is_err()
    {
        return false;
    }
    if bytes.is_empty() || bytes.len() as u64 > MAX_ENROLLMENT_FILE_BYTES {
        return false;
    }
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return false;
    };
    parse_enrolled_marker_json(text)
}

fn detect_core_enrollment(
    hosts: &ActionHostLayout,
    state_protected_path: Option<&Path>,
    policy: &ActionPolicy,
) -> CoreEnrollment {
    let Some(protected_host) = hosts.protected_host_path.as_deref().or(state_protected_path)
    else {
        return CoreEnrollment::NotEnrolled;
    };
    let Some(maint_dir) = maintenance_dir_for_protected_host(protected_host) else {
        return CoreEnrollment::NotEnrolled;
    };
    if !maint_dir.exists() && !is_reparse_point(&maint_dir) {
        return CoreEnrollment::NotEnrolled;
    }
    if reject_device_or_ads_path(&maint_dir).is_err() {
        return CoreEnrollment::Untrusted("受保护 Maintenance 目录路径无效。".to_owned());
    }
    if has_reparse(&maint_dir, policy.reparse_stop_root.as_deref()) {
        return CoreEnrollment::Untrusted(
            "受保护 Maintenance 目录包含符号链接或重解析点。".to_owned(),
        );
    }

    let enrolled_marker = maint_dir.join(MAINTENANCE_ENROLLED_FILE_NAME);
    let maintenance_executable = maint_dir.join(MAINTENANCE_EXECUTABLE_FILE_NAME);
    if !enrolled_marker.exists() && !is_reparse_point(&enrolled_marker) {
        return CoreEnrollment::NotEnrolled;
    }
    if let Err(err) = reject_device_or_ads_path(&enrolled_marker) {
        return CoreEnrollment::Untrusted(err.to_string());
    }
    if has_reparse(&enrolled_marker, policy.reparse_stop_root.as_deref()) {
        return CoreEnrollment::Untrusted(
            "受保护 enrolled.json 路径包含符号链接或重解析点。".to_owned(),
        );
    }
    if !read_enrolled_marker(&enrolled_marker) {
        return CoreEnrollment::NotEnrolled;
    }

    if !maintenance_executable.exists() && !is_reparse_point(&maintenance_executable) {
        return CoreEnrollment::NotEnrolled;
    }
    if let Err(err) = reject_device_or_ads_path(&maintenance_executable) {
        return CoreEnrollment::Untrusted(err.to_string());
    }
    if has_reparse(&maintenance_executable, policy.reparse_stop_root.as_deref()) {
        return CoreEnrollment::Untrusted(
            "受保护 mpt-maintenance.exe 路径包含符号链接或重解析点。".to_owned(),
        );
    }
    let Ok(meta) = fs::symlink_metadata(&maintenance_executable) else {
        return CoreEnrollment::NotEnrolled;
    };
    if !meta.is_file() {
        return CoreEnrollment::NotEnrolled;
    }

    if policy.require_trusted_location
        && let Err(err) =
            verify_protected_maintenance_location(&enrolled_marker, &maintenance_executable)
    {
        return CoreEnrollment::Untrusted(err.to_string());
    }

    CoreEnrollment::Enrolled {
        maintenance_executable,
    }
}

/// Evaluates typed host availability, migration state, and enabled/disabled action states
/// without modifying the OS or invoking any elevated host.
pub fn evaluate_action_status(
    root: &Path,
    hosts: &ActionHostLayout,
    policy: &ActionPolicy,
) -> RemapActionStatus {
    let state = store::read_task_state(root);
    let host_meta = store::read_remap_host_meta(root);
    let task_name = state
        .as_ref()
        .map(|s| s.task_name.clone())
        .unwrap_or_else(|| TASK_NAME.to_owned());
    let protected_path_buf = state
        .as_ref()
        .map(|s| PathBuf::from(&s.protected_host_path))
        .or_else(|| hosts.protected_host_path.clone());
    let protected_host_path = protected_path_buf.as_ref().map(|p| p.display().to_string());
    let installed_at = state
        .as_ref()
        .map(|s| s.installed_at.clone())
        .or_else(|| host_meta.as_ref().map(|m| m.installed_at.clone()));

    let legacy_remap_detected = hosts.legacy_remap_executable.is_some();
    let legacy_broker_detected = hosts.legacy_broker_executable.is_some();

    if policy.require_windows && !cfg!(windows) {
        let disabled = ActionAvailability::disabled(
            "unsupported-platform",
            "Win+Space 受保护映射仅支持 Windows。",
        );
        return RemapActionStatus {
            state: RemapInstallState::Unsupported,
            task_name,
            installed: false,
            migration_required: false,
            state_present: state.is_some(),
            remap_available: false,
            broker_available: false,
            legacy_remap_detected,
            legacy_broker_detected,
            remap_executable: hosts.remap_executable.as_ref().map(|p| p.display().to_string()),
            broker_executable: hosts
                .broker_executable
                .as_ref()
                .map(|p| p.display().to_string()),
            protected_host_path,
            installed_source_sha256: host_meta.as_ref().map(|m| m.source_sha256.clone()),
            current_remap_sha256: None,
            installed_at,
            install_action: disabled.clone(),
            migrate_action: disabled.clone(),
            uninstall_action: disabled.clone(),
            toggle_action: disabled.clone(),
            verify_action: ActionAvailability::enabled(),
            summary: "当前平台不支持 Windows Win+Space 受保护重映射任务。".to_owned(),
        };
    }

    let (remap_available, remap_sha, remap_issue) = match hosts.remap_executable.as_deref() {
        Some(path) => match validate_rust_remap_source(path, policy) {
            Ok(sha) => (true, Some(sha), None),
            Err(err) => (false, None, Some(("remap-untrusted", err.to_string()))),
        },
        None if legacy_remap_detected => (
            false,
            None,
            Some((
                "legacy-remap-only",
                format!(
                    "仅检测到已退役的旧版 .NET 宿主 {HOST_FILE_NAME}，缺少 Rust {RUST_REMAP_FILE_NAME}。"
                ),
            )),
        ),
        None => (
            false,
            None,
            Some((
                "remap-missing",
                format!("未检测到已安装的 Rust 重映射程序 {RUST_REMAP_FILE_NAME}。"),
            )),
        ),
    };

    let (broker_available, broker_issue) = match hosts.broker_executable.as_deref() {
        Some(path) => match validate_broker_executable(path, policy) {
            Ok(_) => (true, None),
            Err(err) => (false, Some(("broker-untrusted", err.to_string()))),
        },
        None if legacy_broker_detected => (
            false,
            Some((
                "legacy-broker-only",
                format!(
                    "仅检测到已退役的旧版 .NET Broker ({LEGACY_BROKER_FILE_NAME})，缺少 Rust {RUST_BROKER_FILE_NAME}，已禁用特权任务操作。"
                ),
            )),
        ),
        None => (
            false,
            Some((
                "broker-missing",
                format!(
                    "未检测到受信任的 Rust 提权组件 {RUST_BROKER_FILE_NAME}，已禁用特权任务操作。"
                ),
            )),
        ),
    };

    match detect_core_enrollment(
        hosts,
        state
            .as_ref()
            .map(|s| Path::new(s.protected_host_path.as_str())),
        policy,
    ) {
        CoreEnrollment::Enrolled {
            maintenance_executable,
        } => {
            let install_action = ActionAvailability::disabled(
                MANAGED_BY_CORE_CODE,
                format!("Win+Space 辅助按键由核心程序维护（{MANAGED_BY_CORE_CODE}），无需提权注册任务。"),
            );
            let migrate_action = ActionAvailability::disabled(
                MANAGED_BY_CORE_CODE,
                format!("Win+Space 辅助按键由核心程序维护（{MANAGED_BY_CORE_CODE}），无需提权迁移任务。"),
            );
            let uninstall_action = ActionAvailability::disabled(
                MANAGED_BY_CORE_CODE,
                format!("Win+Space 辅助按键由核心程序维护（{MANAGED_BY_CORE_CODE}），无需提权卸载任务。"),
            );
            let (install_state, installed, toggle_action, summary) = if remap_available {
                (
                    RemapInstallState::InstalledRust,
                    true,
                    ActionAvailability::enabled(),
                    format!(
                        "Win+Space 辅助按键由核心程序维护（{MANAGED_BY_CORE_CODE}），已检测到受保护维护标记与 Rust {RUST_REMAP_FILE_NAME}。"
                    ),
                )
            } else {
                let (code, msg) = remap_issue.as_ref().map_or(
                    (
                        "remap-missing",
                        format!("未检测到已安装的 Rust 重映射程序 {RUST_REMAP_FILE_NAME}。"),
                    ),
                    |(c, m)| (*c, m.clone()),
                );
                let next_state = match code {
                    "remap-untrusted" => RemapInstallState::UntrustedHost,
                    "legacy-remap-only" => RemapInstallState::LegacyRemapOnly,
                    _ => RemapInstallState::RemapMissing,
                };
                (
                    next_state,
                    false,
                    ActionAvailability::disabled(code, msg.clone()),
                    format!("已检测到核心程序维护标记（{MANAGED_BY_CORE_CODE}），但 {msg}"),
                )
            };
            return RemapActionStatus {
                state: install_state,
                task_name,
                installed,
                migration_required: false,
                state_present: state.is_some(),
                remap_available,
                broker_available,
                legacy_remap_detected,
                legacy_broker_detected,
                remap_executable: hosts.remap_executable.as_ref().map(|p| p.display().to_string()),
                broker_executable: hosts
                    .broker_executable
                    .as_ref()
                    .map(|p| p.display().to_string()),
                protected_host_path: Some(maintenance_executable.display().to_string()),
                installed_source_sha256: host_meta.as_ref().map(|m| m.source_sha256.clone()),
                current_remap_sha256: remap_sha,
                installed_at,
                install_action,
                migrate_action,
                uninstall_action,
                toggle_action,
                verify_action: ActionAvailability::enabled(),
                summary,
            };
        }
        CoreEnrollment::Untrusted(reason) => {
            let disabled = ActionAvailability::disabled("untrusted-host", reason.clone());
            return RemapActionStatus {
                state: RemapInstallState::UntrustedHost,
                task_name,
                installed: false,
                migration_required: false,
                state_present: state.is_some(),
                remap_available,
                broker_available,
                legacy_remap_detected,
                legacy_broker_detected,
                remap_executable: hosts.remap_executable.as_ref().map(|p| p.display().to_string()),
                broker_executable: hosts
                    .broker_executable
                    .as_ref()
                    .map(|p| p.display().to_string()),
                protected_host_path,
                installed_source_sha256: host_meta.as_ref().map(|m| m.source_sha256.clone()),
                current_remap_sha256: remap_sha,
                installed_at,
                install_action: disabled.clone(),
                migrate_action: disabled.clone(),
                uninstall_action: disabled.clone(),
                toggle_action: disabled,
                verify_action: ActionAvailability::enabled(),
                summary: reason,
            };
        }
        CoreEnrollment::NotEnrolled => {}
    }

    let protected_exists = protected_path_buf
        .as_deref()
        .is_some_and(|p| p.is_file() && !has_reparse(p, policy.reparse_stop_root.as_deref()));
    let protected_reparse = protected_path_buf.as_deref().is_some_and(|p| {
        (p.exists() || is_reparse_point(p)) && has_reparse(p, policy.reparse_stop_root.as_deref())
    });
    let protected_sha = protected_path_buf
        .as_deref()
        .filter(|_| protected_exists)
        .and_then(|p| sha256_file(p).ok());

    let state_present = state.is_some();
    let installed = state_present && protected_exists && !protected_reparse;
    let stale_state = (state_present && !protected_exists) || protected_reparse;

    let (is_rust_current, migration_required) = if !installed {
        (false, false)
    } else if let Some(current_sha) = remap_sha.as_deref() {
        let meta_is_rust = host_meta.as_ref().is_some_and(|m| {
            m.source_file_name.eq_ignore_ascii_case(RUST_REMAP_FILE_NAME)
                && m.broker_file_name.eq_ignore_ascii_case(RUST_BROKER_FILE_NAME)
                && m.task_name == TASK_NAME
                && fixed_hex_eq(&m.source_sha256, current_sha)
        });
        let binary_matches = match protected_sha.as_deref() {
            Some(p_sha) => fixed_hex_eq(p_sha, current_sha),
            None => meta_is_rust,
        };
        if binary_matches && (host_meta.is_none() || meta_is_rust) {
            (true, false)
        } else {
            (false, true)
        }
    } else if let Some(meta) = host_meta.as_ref() {
        let recorded_rust = meta.source_file_name.eq_ignore_ascii_case(RUST_REMAP_FILE_NAME)
            && meta.broker_file_name.eq_ignore_ascii_case(RUST_BROKER_FILE_NAME);
        (recorded_rust, !recorded_rust)
    } else {
        // Task state exists without Rust sidecar metadata and without readable mpt-remap.exe.
        (false, true)
    };

    let install_state = if protected_reparse {
        RemapInstallState::UntrustedHost
    } else if stale_state {
        RemapInstallState::StaleState
    } else if installed && migration_required {
        RemapInstallState::MigrationRequired
    } else if installed && is_rust_current {
        RemapInstallState::InstalledRust
    } else if matches!(remap_issue, Some(("remap-untrusted", _)))
        || matches!(broker_issue, Some(("broker-untrusted", _)))
    {
        RemapInstallState::UntrustedHost
    } else if !remap_available {
        if legacy_remap_detected {
            RemapInstallState::LegacyRemapOnly
        } else {
            RemapInstallState::RemapMissing
        }
    } else if !broker_available {
        if legacy_broker_detected {
            RemapInstallState::LegacyBrokerOnly
        } else {
            RemapInstallState::BrokerMissing
        }
    } else {
        RemapInstallState::NotInstalled
    };

    let install_action = if installed && is_rust_current {
        ActionAvailability::disabled("already-installed", "受保护 Rust 任务已注册且为最新。")
    } else if installed && migration_required {
        ActionAvailability::disabled(
            "migration-required",
            "已存在旧版或不一致的受保护任务，请使用「迁移到 Rust」。",
        )
    } else if let Some((code, msg)) = remap_issue.as_ref() {
        ActionAvailability::disabled(*code, msg.clone())
    } else if let Some((code, msg)) = broker_issue.as_ref() {
        ActionAvailability::disabled(*code, msg.clone())
    } else {
        ActionAvailability::enabled()
    };

    let migrate_action = if !migration_required && !stale_state {
        if installed {
            ActionAvailability::disabled("up-to-date", "当前已使用最新 Rust mpt-remap.exe。")
        } else {
            ActionAvailability::disabled("not-installed", "尚未注册受保护任务，请先执行注册。")
        }
    } else if let Some((code, msg)) = remap_issue.as_ref() {
        ActionAvailability::disabled(*code, msg.clone())
    } else if let Some((code, msg)) = broker_issue.as_ref() {
        ActionAvailability::disabled(*code, msg.clone())
    } else {
        ActionAvailability::enabled()
    };

    let uninstall_action = if !state_present && !protected_exists && !protected_reparse {
        ActionAvailability::disabled("not-installed", "尚未注册 Win+Space 受保护任务。")
    } else if let Some((code, msg)) = broker_issue.as_ref() {
        ActionAvailability::disabled(*code, msg.clone())
    } else {
        ActionAvailability::enabled()
    };

    let toggle_action = if installed && is_rust_current {
        ActionAvailability::enabled()
    } else if migration_required {
        ActionAvailability::disabled(
            "migration-required",
            "受保护任务需要迁移到 Rust mpt-remap.exe 后再启用映射。",
        )
    } else if stale_state {
        ActionAvailability::disabled(
            "stale-state",
            "受保护任务状态已失效，请重新注册或迁移。",
        )
    } else if let Some((code, msg)) = remap_issue.as_ref() {
        ActionAvailability::disabled(*code, msg.clone())
    } else if let Some((code, msg)) = broker_issue.as_ref() {
        ActionAvailability::disabled(*code, msg.clone())
    } else {
        ActionAvailability::disabled(
            "task-not-installed",
            "启用前请通过 mpt-broker.exe 注册受保护任务。",
        )
    };

    let summary = match install_state {
        RemapInstallState::Unsupported => "仅支持 Windows。".to_owned(),
        RemapInstallState::InstalledRust => {
            format!("已通过 {RUST_BROKER_FILE_NAME} 注册并验证 Rust {RUST_REMAP_FILE_NAME}。")
        }
        RemapInstallState::MigrationRequired => {
            format!("检测到受保护任务与当前 Rust {RUST_REMAP_FILE_NAME} 不一致或仍为旧版 .NET 宿主，需要迁移。")
        }
        RemapInstallState::StaleState => {
            "任务状态记录存在，但受保护宿主文件缺失或不可信，请重新注册/迁移或卸载清理。".to_owned()
        }
        RemapInstallState::NotInstalled => {
            format!("尚未注册受保护任务；已就绪：{RUST_REMAP_FILE_NAME} 与 {RUST_BROKER_FILE_NAME}。")
        }
        RemapInstallState::LegacyRemapOnly => remap_issue
            .as_ref()
            .map(|(_, m)| m.clone())
            .unwrap_or_default(),
        RemapInstallState::RemapMissing => remap_issue
            .as_ref()
            .map(|(_, m)| m.clone())
            .unwrap_or_default(),
        RemapInstallState::LegacyBrokerOnly => broker_issue
            .as_ref()
            .map(|(_, m)| m.clone())
            .unwrap_or_default(),
        RemapInstallState::BrokerMissing => broker_issue
            .as_ref()
            .map(|(_, m)| m.clone())
            .unwrap_or_default(),
        RemapInstallState::UntrustedHost => {
            if protected_reparse {
                "受保护宿主路径包含符号链接或重解析点，已拒绝操作。".to_owned()
            } else {
                broker_issue
                    .as_ref()
                    .or(remap_issue.as_ref())
                    .map(|(_, m)| m.clone())
                    .unwrap_or_else(|| "宿主文件未通过安全校验。".to_owned())
            }
        }
    };

    RemapActionStatus {
        state: install_state,
        task_name,
        installed,
        migration_required,
        state_present,
        remap_available,
        broker_available,
        legacy_remap_detected,
        legacy_broker_detected,
        remap_executable: hosts.remap_executable.as_ref().map(|p| p.display().to_string()),
        broker_executable: hosts
            .broker_executable
            .as_ref()
            .map(|p| p.display().to_string()),
        protected_host_path,
        installed_source_sha256: host_meta.as_ref().map(|m| m.source_sha256.clone()),
        current_remap_sha256: remap_sha,
        installed_at,
        install_action,
        migrate_action,
        uninstall_action,
        toggle_action,
        verify_action: ActionAvailability::enabled(),
        summary,
    }
}

/// Validates and executes a typed protected-task action exclusively through `mpt-broker.exe`
/// after verifying explicit user confirmation, caller SID identity, PE GUI subsystem,
/// reparse-free paths, and backup/rollback of task metadata.
pub fn execute_remap_action(
    request: &RemapActionRequest,
    hosts: &ActionHostLayout,
    policy: &ActionPolicy,
    launcher: &dyn BrokerLauncher,
    identity: &dyn UserIdentityProvider,
    user_confirmed: bool,
    cancel: Option<&AtomicBool>,
) -> anyhow::Result<RemapActionOutcome> {
    let action_name = request.action_name();
    let data_root = request.data_root();

    if policy.require_windows && !cfg!(windows) {
        return Err(RuntimeError::new("plan.rejected", "输入法管理器仅支持 Windows。").into());
    }
    if !user_confirmed {
        store::append_action_audit(
            data_root,
            &audit_entry(action_name, "", "", "rejected", "missing user confirmation"),
        );
        return Err(
            RuntimeError::new("permission.required", "注册、迁移或卸载受保护任务需要用户确认。")
                .into(),
        );
    }
    if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
        return Err(RuntimeError::new("cancelled", "操作已取消。").into());
    }

    reject_device_or_ads_path(data_root)
        .map_err(|e| RuntimeError::new("validation.failed", e.to_string()))?;
    if !data_root.is_absolute() {
        return Err(RuntimeError::new("validation.failed", "数据目录必须为绝对路径。").into());
    }

    let state_protected =
        store::read_task_state(data_root).map(|s| PathBuf::from(s.protected_host_path));
    match detect_core_enrollment(hosts, state_protected.as_deref(), policy) {
        CoreEnrollment::Enrolled { .. } => {
            let msg = format!(
                "Win+Space 辅助按键由核心程序维护（{MANAGED_BY_CORE_CODE}），已拒绝通过 Broker 或提权任务执行注册、迁移或卸载。"
            );
            store::append_action_audit(
                data_root,
                &audit_entry(action_name, "", "", "rejected", &msg),
            );
            return Err(RuntimeError::new("plan.rejected", msg).into());
        }
        CoreEnrollment::Untrusted(reason) => {
            let msg = format!("受保护维护标记校验失败：{reason}");
            store::append_action_audit(
                data_root,
                &audit_entry(action_name, "", "", "rejected", &msg),
            );
            return Err(RuntimeError::new("permission.required", msg).into());
        }
        CoreEnrollment::NotEnrolled => {}
    }

    let broker_path = hosts.broker_executable.as_deref().ok_or_else(|| {
        let msg = if hosts.legacy_broker_executable.is_some() {
            format!(
                "仅检测到已退役的 {LEGACY_BROKER_FILE_NAME}，缺少 Rust {RUST_BROKER_FILE_NAME}；拒绝启动旧版 Broker。"
            )
        } else {
            format!("未找到受信任的 Rust {RUST_BROKER_FILE_NAME}。")
        };
        store::append_action_audit(data_root, &audit_entry(action_name, "", "", "rejected", &msg));
        RuntimeError::new("plan.rejected", msg)
    })?;
    let broker_sha = validate_broker_executable(broker_path, policy).map_err(|e| {
        let msg = e.to_string();
        store::append_action_audit(
            data_root,
            &audit_entry(action_name, "", RUST_BROKER_FILE_NAME, "rejected", &msg),
        );
        RuntimeError::new("permission.required", msg)
    })?;

    let caller_sid = if policy.require_user_identity {
        let sid = identity.current_user_sid().map_err(|e| {
            let msg = format!("无法验证当前用户身份：{e}");
            store::append_action_audit(
                data_root,
                &audit_entry(action_name, "", RUST_BROKER_FILE_NAME, "rejected", &msg),
            );
            RuntimeError::new("permission.required", msg)
        })?;
        if sid.trim().is_empty() {
            return Err(RuntimeError::new("permission.required", "当前用户 SID 为空。").into());
        }
        Some(sid)
    } else {
        None
    };

    let task_state_path = store::win_space_shift_task_path(data_root);
    let host_meta_path = store::remap_host_meta_path(data_root);
    let prev_task_bytes = snapshot_state_file(data_root, &task_state_path);
    let prev_meta_bytes = snapshot_state_file(data_root, &host_meta_path);

    if let Some(sid) = caller_sid.as_deref() {
        for existing in [&task_state_path, &host_meta_path] {
            if existing.is_file() {
                identity.verify_file_owner(existing, sid).map_err(|e| {
                    RuntimeError::new("permission.required", format!("状态文件归属验证失败：{e}"))
                })?;
            }
        }
    }

    let norm_data_root = normalize_lexical(data_root);
    let working_dir = broker_path
        .parent()
        .ok_or_else(|| RuntimeError::new("plan.rejected", "Broker 路径缺少父目录。"))?
        .to_path_buf();

    let (source_info, staged_created) = match request {
        RemapActionRequest::Install { source_path, .. }
        | RemapActionRequest::Migrate { source_path, .. } => {
            let source_sha = validate_rust_remap_source(source_path, policy).map_err(|e| {
                let msg = e.to_string();
                store::append_action_audit(
                    data_root,
                    &audit_entry(
                        action_name,
                        &file_name_string(source_path),
                        RUST_BROKER_FILE_NAME,
                        "rejected",
                        &msg,
                    ),
                );
                RuntimeError::new("validation.failed", msg)
            })?;
            let (compat_path, created_new) =
                prepare_compat_source(data_root, source_path, &source_sha, policy).map_err(|e| {
                    let msg = e.to_string();
                    store::append_action_audit(
                        data_root,
                        &audit_entry(
                            action_name,
                            RUST_REMAP_FILE_NAME,
                            RUST_BROKER_FILE_NAME,
                            "failed",
                            &msg,
                        ),
                    );
                    RuntimeError::new("runtime.failed", msg)
                })?;
            (
                Some((normalize_lexical(source_path), source_sha, compat_path)),
                created_new,
            )
        }
        RemapActionRequest::Uninstall { .. } => (None, None),
    };

    // Re-verify broker digest right before elevation launch (TOCTOU guard).
    let prelaunch_broker_sha = validate_broker_executable(broker_path, policy)
        .map_err(|e| RuntimeError::new("permission.required", e.to_string()))?;
    if !fixed_hex_eq(&prelaunch_broker_sha, &broker_sha) {
        cleanup_created_staging(&staged_created);
        return Err(
            RuntimeError::new("permission.required", "启动前检测到 mpt-broker.exe 已变更。").into(),
        );
    }

    let args = match &source_info {
        Some((_, _, compat_source)) => vec![
            "input-remap".to_owned(),
            "install".to_owned(),
            "--data-root".to_owned(),
            norm_data_root.to_string_lossy().into_owned(),
            "--source".to_owned(),
            compat_source.to_string_lossy().into_owned(),
        ],
        None => vec![
            "input-remap".to_owned(),
            "uninstall".to_owned(),
            "--data-root".to_owned(),
            norm_data_root.to_string_lossy().into_owned(),
        ],
    };

    let source_label = if source_info.is_some() {
        RUST_REMAP_FILE_NAME
    } else {
        ""
    };
    store::append_action_audit(
        data_root,
        &audit_entry(
            action_name,
            source_label,
            RUST_BROKER_FILE_NAME,
            "launched",
            "",
        ),
    );

    let spec = BrokerLaunchSpec {
        executable: normalize_lexical(broker_path),
        args,
        working_dir,
        timeout: policy.request_timeout,
    };

    let launch_res = launcher.launch_elevated_gui(&spec, cancel);
    let outcome_res: anyhow::Result<Option<String>> = match launch_res {
        Ok(0) => {
            if let Some((orig_source, source_sha, compat_source)) = &source_info {
                verify_and_record_install(
                    data_root,
                    orig_source,
                    source_sha,
                    &broker_sha,
                    policy,
                )
                .map(|()| Some(compat_source.display().to_string()))
            } else {
                verify_and_cleanup_uninstall(data_root).map(|()| None)
            }
        }
        Ok(code) => Err(anyhow::anyhow!(describe_broker_exit_code(code))),
        Err(BrokerLaunchError::UacCancelled) => {
            store::append_action_audit(
                data_root,
                &audit_entry(
                    action_name,
                    source_label,
                    RUST_BROKER_FILE_NAME,
                    "uac-cancelled",
                    "Windows UAC confirmation was cancelled.",
                ),
            );
            restore_state_file(data_root, &task_state_path, prev_task_bytes.as_deref());
            restore_state_file(data_root, &host_meta_path, prev_meta_bytes.as_deref());
            cleanup_created_staging(&staged_created);
            return Err(RuntimeError::new("permission.required", "已取消 UAC 授权。").into());
        }
        Err(BrokerLaunchError::Cancelled) => {
            store::append_action_audit(
                data_root,
                &audit_entry(
                    action_name,
                    source_label,
                    RUST_BROKER_FILE_NAME,
                    "cancelled",
                    "operation cancelled",
                ),
            );
            restore_state_file(data_root, &task_state_path, prev_task_bytes.as_deref());
            restore_state_file(data_root, &host_meta_path, prev_meta_bytes.as_deref());
            cleanup_created_staging(&staged_created);
            return Err(RuntimeError::new("cancelled", "受保护任务操作已取消。").into());
        }
        Err(BrokerLaunchError::TimedOut) => {
            store::append_action_audit(
                data_root,
                &audit_entry(
                    action_name,
                    source_label,
                    RUST_BROKER_FILE_NAME,
                    "timed-out",
                    "broker timed out",
                ),
            );
            restore_state_file(data_root, &task_state_path, prev_task_bytes.as_deref());
            restore_state_file(data_root, &host_meta_path, prev_meta_bytes.as_deref());
            cleanup_created_staging(&staged_created);
            return Err(RuntimeError::new("runtime.failed", "受保护任务操作超时。").into());
        }
        Err(BrokerLaunchError::Failed(msg)) => Err(anyhow::anyhow!(msg)),
    };

    match outcome_res {
        Ok(staged_source_path) => {
            store::append_action_audit(
                data_root,
                &audit_entry(
                    action_name,
                    source_label,
                    RUST_BROKER_FILE_NAME,
                    "succeeded",
                    "",
                ),
            );
            let status = evaluate_action_status(data_root, hosts, policy);
            Ok(RemapActionOutcome {
                action: action_name.to_owned(),
                status,
                broker_executable: normalize_lexical(broker_path).display().to_string(),
                source_file_name: source_label.to_owned(),
                staged_source_path,
                user_sid_verified: caller_sid.is_some(),
            })
        }
        Err(err) => {
            let msg = err.to_string();
            restore_state_file(data_root, &task_state_path, prev_task_bytes.as_deref());
            restore_state_file(data_root, &host_meta_path, prev_meta_bytes.as_deref());
            cleanup_created_staging(&staged_created);
            store::append_action_audit(
                data_root,
                &audit_entry(
                    action_name,
                    source_label,
                    RUST_BROKER_FILE_NAME,
                    "failed",
                    &msg,
                ),
            );
            Err(RuntimeError::new(
                "runtime.failed",
                format!("受保护任务操作失败，已尝试恢复原状态记录：{msg}"),
            )
            .into())
        }
    }
}

fn verify_and_record_install(
    data_root: &Path,
    orig_source: &Path,
    source_sha: &str,
    broker_sha: &str,
    policy: &ActionPolicy,
) -> anyhow::Result<()> {
    let state = store::read_task_state(data_root)
        .ok_or_else(|| anyhow::anyhow!("mpt-broker.exe 未生成有效的任务状态记录。"))?;
    if state.task_name != TASK_NAME {
        anyhow::bail!("任务名称不匹配：{}", state.task_name);
    }
    let protected_path = Path::new(&state.protected_host_path);
    if has_reparse(protected_path, policy.reparse_stop_root.as_deref()) {
        anyhow::bail!("受保护宿主路径包含符号链接或重解析点。");
    }
    if !protected_path.is_file() {
        anyhow::bail!(
            "受保护宿主文件不存在：{}",
            protected_path.display()
        );
    }
    let protected_sha = sha256_file(protected_path)?;
    if !fixed_hex_eq(&protected_sha, source_sha) {
        anyhow::bail!("受保护宿主文件哈希与 Rust {RUST_REMAP_FILE_NAME} 不一致。");
    }
    let meta = RemapHostMetadata {
        schema_version: 1,
        task_name: state.task_name,
        source_file_name: RUST_REMAP_FILE_NAME.to_owned(),
        source_path: orig_source.display().to_string(),
        source_sha256: source_sha.to_owned(),
        protected_host_path: state.protected_host_path,
        protected_sha256: protected_sha,
        broker_file_name: RUST_BROKER_FILE_NAME.to_owned(),
        broker_sha256: broker_sha.to_owned(),
        installed_at: format_rfc3339_utc(SystemTime::now()),
    };
    store::write_remap_host_meta(data_root, &meta)
}

fn verify_and_cleanup_uninstall(data_root: &Path) -> anyhow::Result<()> {
    if store::win_space_shift_task_path(data_root).exists() {
        anyhow::bail!("mpt-broker.exe 卸载后仍存在任务状态文件。");
    }
    store::remove_remap_host_meta(data_root);
    let staged = store::staging_dir(data_root).join(HOST_FILE_NAME);
    if staged.exists() && !contains_reparse_point_within(data_root, &staged) {
        let _ = fs::remove_file(&staged);
    }
    Ok(())
}

fn prepare_compat_source(
    data_root: &Path,
    rust_source: &Path,
    source_sha: &str,
    policy: &ActionPolicy,
) -> anyhow::Result<(PathBuf, Option<PathBuf>)> {
    if let Some(parent) = rust_source.parent() {
        let sibling_compat = parent.join(HOST_FILE_NAME);
        if sibling_compat.is_file()
            && !has_reparse(&sibling_compat, policy.reparse_stop_root.as_deref())
            && let Ok(sibling_sha) = sha256_file(&sibling_compat)
            && fixed_hex_eq(&sibling_sha, source_sha)
        {
            return Ok((normalize_lexical(&sibling_compat), None));
        }
    }

    let stage_dir = store::staging_dir(data_root);
    let stage_path = stage_dir.join(HOST_FILE_NAME);
    store::ensure_no_reparse_under(data_root, &stage_path)?;
    if stage_path.is_file()
        && let Ok(existing_sha) = sha256_file(&stage_path)
        && fixed_hex_eq(&existing_sha, source_sha)
    {
        return Ok((normalize_lexical(&stage_path), None));
    }

    fs::create_dir_all(&stage_dir)?;
    store::ensure_no_reparse_under(data_root, &stage_path)?;
    let existed = stage_path.exists();
    let seq = STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = stage_dir.join(format!(".{HOST_FILE_NAME}.{seq}.tmp"));
    let copy_res = (|| -> anyhow::Result<()> {
        let mut src = open_shared_read(rust_source)?;
        let mut dst = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        std::io::copy(&mut src, &mut dst)?;
        dst.flush()?;
        dst.sync_data()?;
        drop(dst);
        let tmp_sha = sha256_file(&tmp_path)?;
        if !fixed_hex_eq(&tmp_sha, source_sha) {
            anyhow::bail!("暂存文件哈希校验失败。");
        }
        move_file_replace(&tmp_path, &stage_path)?;
        Ok(())
    })();
    if let Err(err) = copy_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    let created = if existed {
        None
    } else {
        Some(stage_path.clone())
    };
    Ok((normalize_lexical(&stage_path), created))
}

fn cleanup_created_staging(created: &Option<PathBuf>) {
    if let Some(path) = created {
        let _ = fs::remove_file(path);
    }
}

fn snapshot_state_file(data_root: &Path, path: &Path) -> Option<Vec<u8>> {
    if contains_reparse_point_within(data_root, path) {
        return None;
    }
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.len() > store::MAX_STATE_FILE_BYTES {
        return None;
    }
    fs::read(path).ok()
}

fn restore_state_file(data_root: &Path, path: &Path, previous: Option<&[u8]>) {
    if contains_reparse_point_within(data_root, path) {
        return;
    }
    match previous {
        Some(bytes) => {
            let _ = store::write_atomic(path, bytes);
        }
        None => {
            if path.exists() {
                let _ = fs::remove_file(path);
            }
        }
    }
}

fn describe_broker_exit_code(code: i32) -> String {
    match code {
        2 => "mpt-broker.exe 拒绝了无效的源文件路径或参数 (exit 2)。".to_owned(),
        3 => "mpt-broker.exe 注册或复制受保护宿主失败 (exit 3)。".to_owned(),
        4 => "mpt-broker.exe 已注册任务，但立即启动失败 (exit 4)。".to_owned(),
        other => format!("mpt-broker.exe 返回错误码 {other}。"),
    }
}

fn audit_entry(
    action: &str,
    source_file_name: &str,
    broker_file_name: &str,
    result: &str,
    detail: &str,
) -> RemapActionAuditEntry {
    RemapActionAuditEntry {
        timestamp: format_rfc3339_utc(SystemTime::now()),
        action: action.to_owned(),
        source_file_name: source_file_name.to_owned(),
        broker_file_name: broker_file_name.to_owned(),
        result: result.to_owned(),
        detail: detail.to_owned(),
    }
}

pub fn validate_rust_remap_source(source_path: &Path, policy: &ActionPolicy) -> anyhow::Result<String> {
    reject_device_or_ads_path(source_path)?;
    if !source_path.is_absolute() {
        anyhow::bail!("重映射宿主路径必须为绝对路径：{}", source_path.display());
    }
    if is_legacy_remap_source(source_path) {
        anyhow::bail!(
            "已退役的旧版 .NET 宿主 {HOST_FILE_NAME} 不能作为注册或迁移源，请使用 Rust {RUST_REMAP_FILE_NAME}。"
        );
    }
    if !is_rust_remap_source(source_path) {
        anyhow::bail!(
            "重映射宿主文件名无效：{}（需要 {RUST_REMAP_FILE_NAME}）。",
            source_path.display()
        );
    }
    if !source_path.is_file() {
        anyhow::bail!("重映射宿主文件不存在：{}", source_path.display());
    }
    if has_reparse(source_path, policy.reparse_stop_root.as_deref()) {
        anyhow::bail!("重映射宿主路径包含符号链接或重解析点。");
    }
    if policy.require_gui_pe && !is_gui_pe_executable(source_path)? {
        anyhow::bail!("重映射宿主必须为 Windows GUI 子系统可执行文件。");
    }
    sha256_file(source_path)
}

pub fn validate_broker_executable(broker_path: &Path, policy: &ActionPolicy) -> anyhow::Result<String> {
    reject_device_or_ads_path(broker_path)?;
    if !broker_path.is_absolute() {
        anyhow::bail!("Broker 路径必须为绝对路径：{}", broker_path.display());
    }
    if is_legacy_broker(broker_path) {
        anyhow::bail!(
            "已退役的旧版 .NET Broker ({LEGACY_BROKER_FILE_NAME}) 不可用于执行操作，请使用 Rust {RUST_BROKER_FILE_NAME}。"
        );
    }
    if !is_rust_broker(broker_path) {
        anyhow::bail!(
            "Broker 文件名无效：{}（需要 {RUST_BROKER_FILE_NAME}）。",
            broker_path.display()
        );
    }
    if !broker_path.is_file() {
        anyhow::bail!("Broker 文件不存在：{}", broker_path.display());
    }
    if has_reparse(broker_path, policy.reparse_stop_root.as_deref()) {
        anyhow::bail!("Broker 路径包含符号链接或重解析点。");
    }
    if policy.require_trusted_location {
        verify_trusted_broker_location(broker_path)?;
    }
    if policy.require_gui_pe && !is_gui_pe_executable(broker_path)? {
        anyhow::bail!("Broker 必须为 Windows GUI 子系统可执行文件。");
    }
    sha256_file(broker_path)
}

pub fn is_installed_for_source(
    root: &Path,
    source_path: &Path,
    protected_host_path: &Path,
) -> bool {
    if is_reparse_point(source_path) || is_reparse_point(protected_host_path) {
        return false;
    }
    let Ok(meta) = fs::metadata(source_path) else {
        return false;
    };
    if !meta.is_file() || !protected_host_path.is_file() {
        return false;
    }
    let Some(state) = store::read_task_state(root) else {
        return false;
    };
    let Ok(modified) = meta.modified() else {
        return false;
    };
    state.source_length == meta.len() as i64
        && state.source_write_time_utc_ticks == system_time_to_dotnet_ticks(modified)
}

pub fn validate_source_path(source_path: &Path) -> anyhow::Result<()> {
    reject_device_or_ads_path(source_path)?;
    if is_legacy_remap_source(source_path) {
        anyhow::bail!(
            "已退役的旧版 .NET 宿主 {HOST_FILE_NAME} 不受支持，请迁移至 Rust {RUST_REMAP_FILE_NAME}。"
        );
    }
    if !is_rust_remap_source(source_path) {
        anyhow::bail!(
            "重映射宿主文件名无效：{}（需要 {RUST_REMAP_FILE_NAME}）。",
            source_path.display()
        );
    }
    if !source_path.is_file() {
        anyhow::bail!("重映射宿主文件不存在：{}", source_path.display());
    }
    if is_reparse_point(source_path) {
        anyhow::bail!("重映射宿主文件不能是符号链接或重解析点。");
    }
    Ok(())
}

pub fn system_time_to_dotnet_ticks(time: SystemTime) -> i64 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(dur) => {
            DOTNET_UNIX_EPOCH_TICKS
                + (dur.as_secs() as i64) * 10_000_000
                + i64::from(dur.subsec_nanos() / 100)
        }
        Err(err) => {
            let dur = err.duration();
            DOTNET_UNIX_EPOCH_TICKS
                - (dur.as_secs() as i64) * 10_000_000
                - i64::from(dur.subsec_nanos() / 100)
        }
    }
}

pub fn escape_xml(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Quotes a Windows command-line argument following `CommandLineToArgvW` rules,
/// matching `mpt-broker`'s task XML quoting (including trailing backslashes).
pub fn quote_arg(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    let mut slashes = 0usize;
    for ch in value.chars() {
        if ch == '\\' {
            slashes += 1;
            continue;
        }
        if ch == '"' {
            for _ in 0..(slashes * 2 + 1) {
                out.push('\\');
            }
            out.push('"');
            slashes = 0;
            continue;
        }
        for _ in 0..slashes {
            out.push('\\');
        }
        slashes = 0;
        out.push(ch);
    }
    for _ in 0..(slashes * 2) {
        out.push('\\');
    }
    out.push('"');
    out
}

pub fn build_task_xml(user_sid: &str, host_path: &Path, data_root: &Path) -> String {
    let command = escape_xml(&host_path.display().to_string());
    let raw_args = format!("--data-root {}", quote_arg(&data_root.display().to_string()));
    let arguments = escape_xml(&raw_args);
    let working_dir = escape_xml(
        &host_path
            .parent()
            .map(|p| p.display().to_string())
            .unwrap_or_default(),
    );
    let escaped_sid = escape_xml(user_sid);

    [
        r#"<?xml version="1.0" encoding="UTF-16"?>"#.to_owned(),
        r#"<Task version="1.4" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">"#.to_owned(),
        "  <RegistrationInfo>".to_owned(),
        "    <Author>MyPowerTools</Author>".to_owned(),
        "    <Description>MyPowerTools Win+Space to Shift input remapper</Description>".to_owned(),
        "  </RegistrationInfo>".to_owned(),
        "  <Triggers>".to_owned(),
        "    <LogonTrigger>".to_owned(),
        "      <Enabled>true</Enabled>".to_owned(),
        format!("      <UserId>{escaped_sid}</UserId>"),
        "    </LogonTrigger>".to_owned(),
        "  </Triggers>".to_owned(),
        "  <Principals>".to_owned(),
        r#"    <Principal id="Author">"#.to_owned(),
        format!("      <UserId>{escaped_sid}</UserId>"),
        "      <LogonType>InteractiveToken</LogonType>".to_owned(),
        "      <RunLevel>HighestAvailable</RunLevel>".to_owned(),
        "    </Principal>".to_owned(),
        "  </Principals>".to_owned(),
        "  <Settings>".to_owned(),
        "    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>".to_owned(),
        "    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>".to_owned(),
        "    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>".to_owned(),
        "    <AllowHardTerminate>true</AllowHardTerminate>".to_owned(),
        "    <StartWhenAvailable>true</StartWhenAvailable>".to_owned(),
        "    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>".to_owned(),
        "    <Enabled>true</Enabled>".to_owned(),
        "    <Hidden>true</Hidden>".to_owned(),
        "    <RestartOnFailure>".to_owned(),
        "      <Interval>PT1M</Interval>".to_owned(),
        "      <Count>3</Count>".to_owned(),
        "    </RestartOnFailure>".to_owned(),
        "  </Settings>".to_owned(),
        r#"  <Actions Context="Author">"#.to_owned(),
        "    <Exec>".to_owned(),
        format!("      <Command>{command}</Command>"),
        format!("      <Arguments>{arguments}</Arguments>"),
        format!("      <WorkingDirectory>{working_dir}</WorkingDirectory>"),
        "    </Exec>".to_owned(),
        "  </Actions>".to_owned(),
        "</Task>".to_owned(),
    ]
    .join("\r\n")
}

pub fn encode_utf16le_with_bom(text: &str) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(2 + text.len() * 2);
    bytes.push(0xFF);
    bytes.push(0xFE);
    for unit in text.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes
}

pub fn build_task_state(
    protected_host_path: &Path,
    source_length: i64,
    source_write_time_utc_ticks: i64,
) -> InputRemapTaskState {
    InputRemapTaskState {
        task_name: TASK_NAME.to_owned(),
        protected_host_path: protected_host_path.display().to_string(),
        source_length,
        source_write_time_utc_ticks,
        installed_at: format_rfc3339_utc(SystemTime::now()),
    }
}

// ---------------------------------------------------------------------------
// Path, reparse, PE, and FIPS 180-4 SHA-256 verification helpers
// ---------------------------------------------------------------------------

pub fn is_hex(value: &str, expected_len: usize) -> bool {
    value.len() == expected_len && value.bytes().all(|b| b.is_ascii_hexdigit())
}

pub fn fixed_hex_eq(left: &str, right: &str) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in left.bytes().zip(right.bytes()) {
        diff |= a.to_ascii_lowercase() ^ b.to_ascii_lowercase();
    }
    diff == 0
}

pub fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => match out.components().next_back() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                Some(Component::RootDir | Component::Prefix(_)) => {}
                None | Some(Component::ParentDir) => out.push(component.as_os_str()),
                Some(Component::CurDir) => {}
            },
            other => out.push(other.as_os_str()),
        }
    }
    out
}

pub fn reject_device_or_ads_path(path: &Path) -> anyhow::Result<()> {
    let text = path.to_string_lossy();
    if text.contains('\0') {
        anyhow::bail!("路径包含 NUL 字符。");
    }
    let normalized = text.replace('/', "\\");
    if normalized.starts_with(r"\\?\") || normalized.starts_with(r"\\.\") {
        anyhow::bail!("不允许使用设备命名空间路径。");
    }
    let bytes = normalized.as_bytes();
    let check_from = if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        2
    } else {
        0
    };
    if normalized[check_from..].contains(':') {
        anyhow::bail!("不允许使用 NTFS 备用数据流路径。");
    }
    Ok(())
}

pub fn is_inside(root: &Path, path: &Path) -> bool {
    let norm_root = normalize_lexical(root);
    let norm_path = normalize_lexical(path);
    let mut r_str = norm_root.to_string_lossy().replace('/', "\\");
    let mut p_str = norm_path.to_string_lossy().replace('/', "\\");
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

pub fn paths_equal(left: &Path, right: &Path) -> bool {
    let l = normalize_lexical(left).to_string_lossy().replace('/', "\\");
    let r = normalize_lexical(right).to_string_lossy().replace('/', "\\");
    if cfg!(windows) {
        l.eq_ignore_ascii_case(&r)
    } else {
        l == r
    }
}

pub fn is_reparse_point(path: &Path) -> bool {
    #[cfg(windows)]
    {
        windows::is_reparse_point(path)
    }
    #[cfg(not(windows))]
    {
        match fs::symlink_metadata(path) {
            Ok(meta) => meta.file_type().is_symlink(),
            Err(_) => false,
        }
    }
}

pub fn contains_reparse_point(path: &Path) -> bool {
    let norm = normalize_lexical(path);
    let mut current: Option<&Path> = Some(&norm);
    while let Some(item) = current {
        if item.as_os_str().is_empty() {
            break;
        }
        if is_reparse_point(item) {
            return true;
        }
        current = item.parent();
    }
    false
}

pub fn contains_reparse_point_within(stop_at: &Path, path: &Path) -> bool {
    let norm_stop = normalize_lexical(stop_at);
    let norm_path = normalize_lexical(path);
    if !paths_equal(&norm_stop, &norm_path) && !is_inside(&norm_stop, &norm_path) {
        return true;
    }
    let mut current: Option<&Path> = Some(&norm_path);
    while let Some(item) = current {
        if is_reparse_point(item) {
            return true;
        }
        if paths_equal(item, &norm_stop) {
            return false;
        }
        current = item.parent();
    }
    true
}

fn has_reparse(path: &Path, stop_root: Option<&Path>) -> bool {
    match stop_root {
        Some(stop) => contains_reparse_point_within(stop, path),
        None => contains_reparse_point(path),
    }
}

pub fn parse_pe_subsystem(bytes: &[u8]) -> Option<u16> {
    if bytes.len() < 64 || &bytes[0..2] != b"MZ" {
        return None;
    }
    let pe_offset = u32::from_le_bytes(bytes[0x3C..0x40].try_into().ok()?) as usize;
    let pe_sig_end = pe_offset.checked_add(4)?;
    let opt_start = pe_offset.checked_add(24)?;
    if pe_sig_end > bytes.len() || &bytes[pe_offset..pe_sig_end] != b"PE\0\0" {
        return None;
    }
    let magic_end = opt_start.checked_add(2)?;
    if magic_end > bytes.len() {
        return None;
    }
    let magic = u16::from_le_bytes(bytes[opt_start..magic_end].try_into().ok()?);
    if magic != 0x010B && magic != 0x020B {
        return None;
    }
    let subsystem_start = opt_start.checked_add(68)?;
    let subsystem_end = subsystem_start.checked_add(2)?;
    if subsystem_end > bytes.len() {
        return None;
    }
    Some(u16::from_le_bytes(
        bytes[subsystem_start..subsystem_end].try_into().ok()?,
    ))
}

pub fn is_gui_pe_executable(path: &Path) -> anyhow::Result<bool> {
    let mut file = open_shared_read(path)?;
    let mut buf = vec![0u8; 4096];
    let mut total = 0usize;
    while total < buf.len() {
        let n = file.read(&mut buf[total..])?;
        if n == 0 {
            break;
        }
        total += n;
    }
    buf.truncate(total);
    match parse_pe_subsystem(&buf) {
        Some(IMAGE_SUBSYSTEM_WINDOWS_GUI) => Ok(true),
        Some(_) => Ok(false),
        None => anyhow::bail!("文件不是有效的 PE32/PE32+ 可执行文件：{}", path.display()),
    }
}

pub fn open_shared_read(path: &Path) -> std::io::Result<File> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        OpenOptions::new().read(true).share_mode(0x7).open(path)
    }
    #[cfg(not(windows))]
    {
        File::open(path)
    }
}

pub fn move_file_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        windows::move_file_replace(from, to)
    }
    #[cfg(not(windows))]
    {
        fs::rename(from, to)
    }
}

pub fn sha256_bytes(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher.finalize_hex()
}

pub fn sha256_file(path: &Path) -> anyhow::Result<String> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_file() {
        anyhow::bail!("不是常规文件：{}", path.display());
    }
    if meta.len() > MAX_HOST_BINARY_BYTES {
        anyhow::bail!("文件超过校验大小上限：{}", path.display());
    }
    let mut file = open_shared_read(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        total = total.saturating_add(n as u64);
        if total > MAX_HOST_BINARY_BYTES {
            anyhow::bail!("文件超过校验大小上限：{}", path.display());
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize_hex())
}

fn verify_trusted_broker_location(path: &Path) -> anyhow::Result<()> {
    #[cfg(windows)]
    {
        windows::verify_trusted_broker_location(path)
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        anyhow::bail!("受信任 Broker 校验仅支持 Windows。")
    }
}

fn verify_protected_maintenance_location(
    enrolled_marker: &Path,
    maintenance_executable: &Path,
) -> anyhow::Result<()> {
    #[cfg(windows)]
    {
        windows::verify_protected_maintenance_location(enrolled_marker, maintenance_executable)
    }
    #[cfg(not(windows))]
    {
        let _ = (enrolled_marker, maintenance_executable);
        anyhow::bail!("受保护 Maintenance 校验仅支持 Windows。")
    }
}

fn local_app_data_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        windows::known_local_app_data()
            .or_else(|| std::env::var_os("LOCALAPPDATA").map(PathBuf::from))
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("LOCALAPPDATA").map(PathBuf::from)
    }
}

fn first_existing_file(candidates: &[PathBuf]) -> Option<PathBuf> {
    candidates
        .iter()
        .find(|p| p.is_file())
        .map(|p| normalize_lexical(p))
}

fn file_name_eq_ci(path: &Path, expected: &str) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case(expected))
}

fn file_name_string(path: &Path) -> String {
    path.file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default()
        .to_owned()
}

struct Sha256 {
    state: [u32; 8],
    buffer: [u8; 64],
    buf_len: usize,
    total_len: u64,
}

impl Sha256 {
    const K: [u32; 64] = [
        0x428a_2f98, 0x7137_4491, 0xb5c0_fbcf, 0xe9b5_dba5, 0x3956_c25b, 0x59f1_11f1, 0x923f_82a4,
        0xab1c_5ed5, 0xd807_aa98, 0x1283_5b01, 0x2431_85be, 0x550c_7dc3, 0x72be_5d74, 0x80de_b1fe,
        0x9bdc_06a7, 0xc19b_f174, 0xe49b_69c1, 0xefbe_4786, 0x0fc1_9dc6, 0x240c_a1cc, 0x2de9_2c6f,
        0x4a74_84aa, 0x5cb0_a9dc, 0x76f9_88da, 0x983e_5152, 0xa831_c66d, 0xb003_27c8, 0xbf59_7fc7,
        0xc6e0_0bf3, 0xd5a7_9147, 0x06ca_6351, 0x1429_2967, 0x27b7_0a85, 0x2e1b_2138, 0x4d2c_6dfc,
        0x5338_0d13, 0x650a_7354, 0x766a_0abb, 0x81c2_c92e, 0x9272_2c85, 0xa2bf_e8a1, 0xa81a_664b,
        0xc24b_8b70, 0xc76c_51a3, 0xd192_e819, 0xd699_0624, 0xf40e_3585, 0x106a_a070, 0x19a4_c116,
        0x1e37_6c08, 0x2748_774c, 0x34b0_bcb5, 0x391c_0cb3, 0x4ed8_aa4a, 0x5b9c_ca4f, 0x682e_6ff3,
        0x748f_82ee, 0x78a5_636f, 0x84c8_7814, 0x8cc7_0208, 0x90be_fffa, 0xa450_6ceb, 0xbef9_a3f7,
        0xc671_78f2,
    ];

    fn new() -> Self {
        Self {
            state: [
                0x6a09_e667, 0xbb67_ae85, 0x3c6e_f372, 0xa54f_f53a, 0x510e_527f, 0x9b05_688c,
                0x1f83_d9ab, 0x5be0_cd19,
            ],
            buffer: [0u8; 64],
            buf_len: 0,
            total_len: 0,
        }
    }

    fn update(&mut self, mut input: &[u8]) {
        self.total_len = self.total_len.wrapping_add(input.len() as u64);
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(input.len());
            self.buffer[self.buf_len..self.buf_len + take].copy_from_slice(&input[..take]);
            self.buf_len += take;
            input = &input[take..];
            if self.buf_len == 64 {
                let block = self.buffer;
                self.compress(&block);
                self.buf_len = 0;
            }
        }
        while input.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&input[..64]);
            self.compress(&block);
            input = &input[64..];
        }
        if !input.is_empty() {
            self.buffer[..input.len()].copy_from_slice(input);
            self.buf_len = input.len();
        }
    }

    fn finalize_hex(mut self) -> String {
        let bit_len = self.total_len.wrapping_mul(8);
        self.buffer[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            self.buffer[self.buf_len..64].fill(0);
            let block = self.buffer;
            self.compress(&block);
            self.buf_len = 0;
        }
        self.buffer[self.buf_len..56].fill(0);
        self.buffer[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.buffer;
        self.compress(&block);

        let mut out = String::with_capacity(64);
        for word in self.state {
            for b in word.to_be_bytes() {
                const HEX: &[u8; 16] = b"0123456789abcdef";
                out.push(HEX[(b >> 4) as usize] as char);
                out.push(HEX[(b & 0x0f) as usize] as char);
            }
        }
        out
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for (i, word) in w[..16].iter_mut().enumerate() {
            let base = i * 4;
            *word = u32::from_be_bytes([
                block[base],
                block[base + 1],
                block[base + 2],
                block[base + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for i in 0..64 {
            let big_s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(big_s1)
                .wrapping_add(ch)
                .wrapping_add(Self::K[i])
                .wrapping_add(w[i]);
            let big_s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = big_s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
        self.state[4] = self.state[4].wrapping_add(e);
        self.state[5] = self.state[5].wrapping_add(f);
        self.state[6] = self.state[6].wrapping_add(g);
        self.state[7] = self.state[7].wrapping_add(h);
    }
}

/// Production Windows elevation launcher backed by `ShellExecuteExW` (`runas`, `SW_HIDE`)
/// when not already elevated, and direct `Command` (`CREATE_NO_WINDOW`) when already elevated.
#[derive(Debug, Default)]
pub struct WindowsShellExecuteBrokerLauncher;

impl BrokerLauncher for WindowsShellExecuteBrokerLauncher {
    fn launch_elevated_gui(
        &self,
        spec: &BrokerLaunchSpec,
        cancel: Option<&AtomicBool>,
    ) -> Result<i32, BrokerLaunchError> {
        #[cfg(windows)]
        {
            windows::shell_execute_runas_wait(
                &spec.executable,
                &spec.args,
                Some(&spec.working_dir),
                spec.timeout,
                cancel,
            )
        }
        #[cfg(not(windows))]
        {
            let _ = (spec, cancel);
            Err(BrokerLaunchError::Failed(
                "Windows UAC 提权仅支持 Windows。".to_owned(),
            ))
        }
    }
}

#[derive(Debug, Default)]
pub struct WindowsUserIdentityProvider;

impl UserIdentityProvider for WindowsUserIdentityProvider {
    fn current_user_sid(&self) -> anyhow::Result<String> {
        #[cfg(windows)]
        {
            windows::current_user_sid()
        }
        #[cfg(not(windows))]
        {
            anyhow::bail!("Windows 用户 SID 仅在 Windows 上可用。")
        }
    }

    fn verify_file_owner(&self, path: &Path, expected_sid: &str) -> anyhow::Result<()> {
        #[cfg(windows)]
        {
            windows::verify_file_owner_matches_sid(path, expected_sid)
        }
        #[cfg(not(windows))]
        {
            let _ = (path, expected_sid);
            anyhow::bail!("Windows 文件归属校验仅在 Windows 上可用。")
        }
    }
}

#[cfg(windows)]
pub mod windows {
    use super::*;
    use std::ffi::{OsString, c_void};
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::time::Instant;

    const TOKEN_QUERY: u32 = 0x0008;
    const TOKEN_USER_CLASS: u32 = 1;
    const TOKEN_ELEVATION_CLASS: u32 = 20;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
    const INVALID_FILE_ATTRIBUTES: u32 = u32::MAX;
    const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
    const MOVEFILE_WRITE_THROUGH: u32 = 0x8;
    const GENERIC_READ: u32 = 0x8000_0000;
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const FILE_GENERIC_WRITE: u32 = 0x0012_0116;
    const FILE_SHARE_ALL: u32 = 0x7;
    const CREATE_NEW: u32 = 1;
    const OPEN_EXISTING: u32 = 3;
    const FILE_ATTRIBUTE_TEMPORARY: u32 = 0x0000_0100;
    const FILE_FLAG_DELETE_ON_CLOSE: u32 = 0x0400_0000;
    const ERROR_ACCESS_DENIED: u32 = 5;
    const ERROR_CANCELLED: u32 = 1223;
    const SE_FILE_OBJECT: u32 = 1;
    const OWNER_SECURITY_INFORMATION: u32 = 0x0000_0001;
    const DACL_SECURITY_INFORMATION: u32 = 0x0000_0004;
    const SEE_MASK_NOCLOSEPROCESS: u32 = 0x0000_0040;
    const SEE_MASK_NOASYNC: u32 = 0x0000_0100;
    const SEE_MASK_FLAG_NO_UI: u32 = 0x0000_0400;
    const SW_HIDE: i32 = 0;
    const WAIT_OBJECT_0: u32 = 0;
    const WAIT_TIMEOUT: u32 = 258;
    const STILL_ACTIVE: u32 = 259;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const MAX_SHELL_EXECUTE_PARAMS_UTF16: usize = 4096;
    const INVALID_HANDLE_VALUE: *mut c_void = (-1isize) as *mut c_void;

    const BUILTIN_USERS_SID: &str = "S-1-5-32-545";
    const EVERYONE_SID: &str = "S-1-1-0";
    const AUTHENTICATED_USERS_SID: &str = "S-1-5-11";
    const INTERACTIVE_SID: &str = "S-1-5-4";
    const DANGEROUS_USER_RIGHTS: u32 = 0x0000_0002
        | 0x0000_0004
        | 0x0000_0010
        | 0x0000_0040
        | 0x0000_0100
        | 0x0001_0000
        | 0x0004_0000
        | 0x0008_0000
        | 0x1000_0000
        | 0x4000_0000;

    #[repr(C)]
    struct WinGuid {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }

    const FOLDERID_LOCAL_APP_DATA: WinGuid = WinGuid {
        data1: 0xF1B3_2785,
        data2: 0x6FBA,
        data3: 0x4FCF,
        data4: [0x9D, 0x55, 0x7B, 0x8E, 0x7F, 0x15, 0x70, 0x91],
    };
    const FOLDERID_PROGRAM_FILES: WinGuid = WinGuid {
        data1: 0x905E_63B6,
        data2: 0xC1BF,
        data3: 0x494E,
        data4: [0xB2, 0x9C, 0x65, 0xB7, 0x32, 0xD3, 0xD2, 0x1A],
    };
    const FOLDERID_PROGRAM_FILES_X86: WinGuid = WinGuid {
        data1: 0x7C5A_40EF,
        data2: 0xA0FB,
        data3: 0x4BFC,
        data4: [0x87, 0x4A, 0xC0, 0xF2, 0xE0, 0xB9, 0xFA, 0x8E],
    };

    #[repr(C)]
    struct SidAndAttributes {
        sid: *mut c_void,
        attributes: u32,
    }

    #[repr(C)]
    struct TokenUser {
        user: SidAndAttributes,
    }

    #[repr(C)]
    struct TokenElevation {
        token_is_elevated: u32,
    }

    #[repr(C)]
    #[allow(dead_code)]
    struct Acl {
        acl_revision: u8,
        sbz1: u8,
        acl_size: u16,
        ace_count: u16,
        sbz2: u16,
    }

    #[repr(C)]
    #[allow(dead_code)]
    struct AceHeader {
        ace_type: u8,
        ace_flags: u8,
        ace_size: u16,
    }

    #[repr(C)]
    #[allow(dead_code)]
    struct AccessAllowedAce {
        header: AceHeader,
        mask: u32,
        sid_start: u32,
    }

    #[repr(C)]
    struct ShellExecuteInfoW {
        cb_size: u32,
        f_mask: u32,
        hwnd: *mut c_void,
        lp_verb: *const u16,
        lp_file: *const u16,
        lp_parameters: *const u16,
        lp_directory: *const u16,
        n_show: i32,
        h_inst_app: *mut c_void,
        lp_id_list: *mut c_void,
        lp_class: *const u16,
        hkey_class: *mut c_void,
        dw_hot_key: u32,
        h_icon_or_monitor: *mut c_void,
        h_process: *mut c_void,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> *mut c_void;
        fn CloseHandle(handle: *mut c_void) -> i32;
        fn LocalFree(mem: *mut c_void) -> *mut c_void;
        fn GetLastError() -> u32;
        fn GetSystemDirectoryW(lp_buffer: *mut u16, u_size: u32) -> u32;
        fn GetFileAttributesW(lp_file_name: *const u16) -> u32;
        fn MoveFileExW(
            lp_existing_file_name: *const u16,
            lp_new_file_name: *const u16,
            dw_flags: u32,
        ) -> i32;
        fn CreateFileW(
            lp_file_name: *const u16,
            dw_desired_access: u32,
            dw_share_mode: u32,
            lp_security_attributes: *const c_void,
            dw_creation_disposition: u32,
            dw_flags_and_attributes: u32,
            h_template_file: *mut c_void,
        ) -> *mut c_void;
        fn WaitForSingleObject(handle: *mut c_void, milliseconds: u32) -> u32;
        fn GetExitCodeProcess(h_process: *mut c_void, lp_exit_code: *mut u32) -> i32;
        fn TerminateProcess(h_process: *mut c_void, u_exit_code: u32) -> i32;
    }

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn OpenProcessToken(
            process_handle: *mut c_void,
            desired_access: u32,
            token_handle: *mut *mut c_void,
        ) -> i32;
        fn GetTokenInformation(
            token_handle: *mut c_void,
            token_information_class: u32,
            token_information: *mut c_void,
            token_information_length: u32,
            return_length: *mut u32,
        ) -> i32;
        fn ConvertSidToStringSidW(sid: *mut c_void, string_sid: *mut *mut u16) -> i32;
        fn ConvertStringSidToSidW(string_sid: *const u16, sid: *mut *mut c_void) -> i32;
        fn EqualSid(p_sid1: *mut c_void, p_sid2: *mut c_void) -> i32;
        fn GetAce(p_acl: *mut c_void, dw_ace_index: u32, p_ace: *mut *mut c_void) -> i32;
        fn GetNamedSecurityInfoW(
            p_object_name: *const u16,
            object_type: u32,
            security_info: u32,
            pp_sid_owner: *mut *mut c_void,
            pp_sid_group: *mut *mut c_void,
            pp_dacl: *mut *mut c_void,
            pp_sacl: *mut *mut c_void,
            pp_security_descriptor: *mut *mut c_void,
        ) -> u32;
    }

    #[link(name = "shell32")]
    unsafe extern "system" {
        fn SHGetKnownFolderPath(
            rfid: *const WinGuid,
            dw_flags: u32,
            h_token: *mut c_void,
            ppsz_path: *mut *mut u16,
        ) -> i32;
        fn ShellExecuteExW(p_exec_info: *mut ShellExecuteInfoW) -> i32;
    }

    #[link(name = "ole32")]
    unsafe extern "system" {
        fn CoTaskMemFree(pv: *mut c_void);
    }

    struct HandleGuard(*mut c_void);
    impl Drop for HandleGuard {
        fn drop(&mut self) {
            if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    struct LocalMemGuard(*mut c_void);
    impl Drop for LocalMemGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    let _ = LocalFree(self.0);
                }
            }
        }
    }

    fn to_wide(value: &str) -> Vec<u16> {
        value.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn path_to_wide(path: &Path) -> Vec<u16> {
        path.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    fn known_folder(id: &WinGuid) -> Option<PathBuf> {
        let mut raw: *mut u16 = std::ptr::null_mut();
        let hr = unsafe { SHGetKnownFolderPath(id, 0, std::ptr::null_mut(), &mut raw) };
        if hr != 0 || raw.is_null() {
            return None;
        }
        let mut len = 0usize;
        unsafe {
            while *raw.add(len) != 0 {
                len += 1;
            }
            let slice = std::slice::from_raw_parts(raw, len);
            let path = PathBuf::from(OsString::from_wide(slice));
            CoTaskMemFree(raw.cast());
            Some(path)
        }
    }

    pub(super) fn known_local_app_data() -> Option<PathBuf> {
        known_folder(&FOLDERID_LOCAL_APP_DATA)
    }

    pub(super) fn known_program_files() -> Option<PathBuf> {
        known_folder(&FOLDERID_PROGRAM_FILES)
    }

    fn protected_program_files_roots() -> Vec<PathBuf> {
        let mut roots = Vec::new();
        for p in [
            known_folder(&FOLDERID_PROGRAM_FILES),
            known_folder(&FOLDERID_PROGRAM_FILES_X86),
        ]
        .into_iter()
        .flatten()
        {
            let norm = normalize_lexical(&p);
            if !roots.iter().any(|existing: &PathBuf| paths_equal(existing, &norm)) {
                roots.push(norm);
            }
        }
        roots
    }

    pub(super) fn is_reparse_point(path: &Path) -> bool {
        let wide = path_to_wide(path);
        let attrs = unsafe { GetFileAttributesW(wide.as_ptr()) };
        attrs != INVALID_FILE_ATTRIBUTES && (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    }

    pub(super) fn move_file_replace(from: &Path, to: &Path) -> std::io::Result<()> {
        let f = path_to_wide(from);
        let t = path_to_wide(to);
        let ok = unsafe {
            MoveFileExW(
                f.as_ptr(),
                t.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        };
        if ok != 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }

    fn is_current_process_elevated() -> bool {
        let mut token: *mut c_void = std::ptr::null_mut();
        let opened = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) };
        if opened == 0 || token.is_null() {
            return false;
        }
        let _guard = HandleGuard(token);
        let mut elevation = TokenElevation {
            token_is_elevated: 0,
        };
        let mut ret_len = 0u32;
        let ok = unsafe {
            GetTokenInformation(
                token,
                TOKEN_ELEVATION_CLASS,
                (&mut elevation as *mut TokenElevation).cast(),
                std::mem::size_of::<TokenElevation>() as u32,
                &mut ret_len,
            )
        };
        ok != 0 && elevation.token_is_elevated != 0
    }

    fn system_directory() -> anyhow::Result<PathBuf> {
        let mut buf = vec![0u16; 32_768];
        let len = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32) };
        if len == 0 || (len as usize) >= buf.len() {
            anyhow::bail!("无法获取 Windows System32 目录。");
        }
        Ok(PathBuf::from(OsString::from_wide(&buf[..len as usize])))
    }

    fn string_to_sid(sid_str: &str) -> anyhow::Result<LocalMemGuard> {
        let wide = to_wide(sid_str);
        let mut sid: *mut c_void = std::ptr::null_mut();
        if unsafe { ConvertStringSidToSidW(wide.as_ptr(), &mut sid) } == 0 || sid.is_null() {
            anyhow::bail!("无法解析安全标识符 {sid_str}。");
        }
        Ok(LocalMemGuard(sid))
    }

    fn verify_no_untrusted_write_aces(path: &Path) -> anyhow::Result<()> {
        let wide = path_to_wide(path);
        let mut dacl: *mut c_void = std::ptr::null_mut();
        let mut sd: *mut c_void = std::ptr::null_mut();
        let err = unsafe {
            GetNamedSecurityInfoW(
                wide.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut dacl,
                std::ptr::null_mut(),
                &mut sd,
            )
        };
        if err != 0 || sd.is_null() {
            anyhow::bail!("无法验证受保护路径 ACL：{} (Win32 {err})", path.display());
        }
        let _sd_guard = LocalMemGuard(sd);
        if dacl.is_null() {
            anyhow::bail!("受保护路径缺少有效 DACL：{}", path.display());
        }
        let untrusted_sids = [
            string_to_sid(BUILTIN_USERS_SID)?,
            string_to_sid(EVERYONE_SID)?,
            string_to_sid(AUTHENTICATED_USERS_SID)?,
            string_to_sid(INTERACTIVE_SID)?,
        ];
        let ace_count = unsafe { (*(dacl.cast::<Acl>())).ace_count };
        for index in 0..ace_count {
            let mut ace_ptr: *mut c_void = std::ptr::null_mut();
            if unsafe { GetAce(dacl, u32::from(index), &mut ace_ptr) } == 0 || ace_ptr.is_null() {
                continue;
            }
            let header = unsafe { &*(ace_ptr.cast::<AceHeader>()) };
            if header.ace_type != 0 {
                continue;
            }
            let ace = unsafe { &*(ace_ptr.cast::<AccessAllowedAce>()) };
            let ace_sid =
                (&ace.sid_start as *const u32).cast::<c_void>() as *mut c_void;
            if (ace.mask & DANGEROUS_USER_RIGHTS) != 0
                && untrusted_sids
                    .iter()
                    .any(|sid| unsafe { EqualSid(ace_sid, sid.0) } != 0)
            {
                anyhow::bail!("受保护路径向普通用户授予了写权限：{}", path.display());
            }
        }
        Ok(())
    }

    fn is_user_install_broker(path: &Path) -> bool {
        let Some(local) = known_local_app_data() else {
            return false;
        };
        let install_root = normalize_lexical(&local.join("Programs").join("MyPowerTools"));
        let full = normalize_lexical(path);
        if !is_inside(&install_root, &full) || contains_reparse_point_within(&install_root, &full) {
            return false;
        }
        let Ok(rel) = full.strip_prefix(&install_root) else {
            return false;
        };
        let segments: Vec<String> = rel
            .components()
            .filter_map(|c| match c {
                Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
                _ => None,
            })
            .collect();
        if segments.len() == 1 {
            return segments[0].eq_ignore_ascii_case(RUST_BROKER_FILE_NAME);
        }
        if segments.len() != 2 && segments.len() != 3 {
            return false;
        }
        segments[segments.len() - 2].eq_ignore_ascii_case("Broker")
            && segments[segments.len() - 1].eq_ignore_ascii_case(RUST_BROKER_FILE_NAME)
    }

    fn verify_file_not_writable(path: &Path) -> anyhow::Result<()> {
        if is_current_process_elevated() {
            return verify_no_untrusted_write_aces(path);
        }
        let wide = path_to_wide(path);
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                FILE_GENERIC_WRITE,
                FILE_SHARE_ALL,
                std::ptr::null(),
                OPEN_EXISTING,
                0,
                std::ptr::null_mut(),
            )
        };
        if handle != INVALID_HANDLE_VALUE {
            unsafe {
                let _ = CloseHandle(handle);
            }
            anyhow::bail!("受保护目录中的 mpt-broker.exe 可被当前标准进程写入。");
        }
        if unsafe { GetLastError() } == ERROR_ACCESS_DENIED {
            Ok(())
        } else {
            anyhow::bail!("无法验证 mpt-broker.exe 的写保护权限。");
        }
    }

    fn verify_dir_rejects_write_probe(dir: &Path) -> anyhow::Result<()> {
        if is_current_process_elevated() {
            return verify_no_untrusted_write_aces(dir);
        }
        let seq = STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
        let probe = dir.join(format!(".mpt-ime-probe-{}-{seq}.tmp", std::process::id()));
        let wide = path_to_wide(&probe);
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                std::ptr::null(),
                CREATE_NEW,
                FILE_ATTRIBUTE_TEMPORARY | FILE_FLAG_DELETE_ON_CLOSE,
                std::ptr::null_mut(),
            )
        };
        if handle != INVALID_HANDLE_VALUE {
            unsafe {
                let _ = CloseHandle(handle);
            }
            anyhow::bail!("Broker 父目录可写入：{}", dir.display());
        }
        if unsafe { GetLastError() } == ERROR_ACCESS_DENIED {
            Ok(())
        } else {
            anyhow::bail!("无法验证 Broker 父目录写保护：{}", dir.display());
        }
    }

    fn verify_protected_program_files_path(path: &Path, label: &str) -> anyhow::Result<()> {
        let full = normalize_lexical(path);
        let roots = protected_program_files_roots();
        let root = roots
            .into_iter()
            .find(|r| is_inside(r, &full))
            .ok_or_else(|| anyhow::anyhow!("{label} 不在受信任的 Program Files 目录中。"))?;
        if contains_reparse_point(&full) {
            anyhow::bail!("{label} 路径包含符号链接或重解析点。");
        }
        verify_file_not_writable(&full)?;
        let mut dir = full.parent();
        while let Some(current) = dir {
            verify_dir_rejects_write_probe(current)?;
            if paths_equal(current, &root) {
                return Ok(());
            }
            dir = current.parent();
        }
        anyhow::bail!("{label} ACL 校验未能抵达 Program Files 根目录。")
    }

    pub(super) fn verify_trusted_broker_location(path: &Path) -> anyhow::Result<()> {
        if is_user_install_broker(path) {
            return Ok(());
        }
        verify_protected_program_files_path(path, "mpt-broker.exe")
    }

    pub(super) fn verify_protected_maintenance_location(
        enrolled_marker: &Path,
        maintenance_executable: &Path,
    ) -> anyhow::Result<()> {
        verify_protected_program_files_path(enrolled_marker, MAINTENANCE_ENROLLED_FILE_NAME)?;
        verify_protected_program_files_path(
            maintenance_executable,
            MAINTENANCE_EXECUTABLE_FILE_NAME,
        )
    }

    pub fn current_user_sid() -> anyhow::Result<String> {
        let mut token: *mut c_void = std::ptr::null_mut();
        let opened = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) };
        if opened == 0 || token.is_null() {
            anyhow::bail!("无法打开当前进程令牌以读取 SID。");
        }
        let _guard = HandleGuard(token);

        let mut needed: u32 = 0;
        unsafe {
            let _ = GetTokenInformation(
                token,
                TOKEN_USER_CLASS,
                std::ptr::null_mut(),
                0,
                &mut needed,
            );
        }
        if needed == 0 {
            anyhow::bail!("无法读取当前用户 SID 长度。");
        }

        let word_count = (needed as usize).div_ceil(std::mem::size_of::<u64>());
        let mut buf = vec![0u64; word_count];
        let ok = unsafe {
            GetTokenInformation(
                token,
                TOKEN_USER_CLASS,
                buf.as_mut_ptr().cast(),
                needed,
                &mut needed,
            )
        };
        if ok == 0 {
            anyhow::bail!("无法获取当前用户 SID。");
        }

        let user = unsafe { &*(buf.as_ptr().cast::<TokenUser>()) };
        let mut str_ptr: *mut u16 = std::ptr::null_mut();
        let converted = unsafe { ConvertSidToStringSidW(user.user.sid, &mut str_ptr) };
        if converted == 0 || str_ptr.is_null() {
            anyhow::bail!("无法转换当前用户 SID 为字符串。");
        }
        let _str_guard = LocalMemGuard(str_ptr.cast());

        let mut len = 0usize;
        unsafe {
            while *str_ptr.add(len) != 0 {
                len += 1;
            }
            let slice = std::slice::from_raw_parts(str_ptr, len);
            Ok(String::from_utf16_lossy(slice))
        }
    }

    pub(super) fn verify_file_owner_matches_sid(
        path: &Path,
        expected_sid: &str,
    ) -> anyhow::Result<()> {
        let actual_sid = current_user_sid()?;
        if !actual_sid.eq_ignore_ascii_case(expected_sid) {
            anyhow::bail!("当前用户 SID 与预期身份不匹配。");
        }
        let expected_wide = to_wide(expected_sid);
        let mut expected_ptr: *mut c_void = std::ptr::null_mut();
        if unsafe { ConvertStringSidToSidW(expected_wide.as_ptr(), &mut expected_ptr) } == 0
            || expected_ptr.is_null()
        {
            anyhow::bail!("无法解析预期用户 SID。");
        }
        let _expected_guard = LocalMemGuard(expected_ptr);

        let path_wide = path_to_wide(path);
        let mut owner_sid: *mut c_void = std::ptr::null_mut();
        let mut sd: *mut c_void = std::ptr::null_mut();
        let err = unsafe {
            GetNamedSecurityInfoW(
                path_wide.as_ptr(),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION,
                &mut owner_sid,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut sd,
            )
        };
        if err != 0 || sd.is_null() || owner_sid.is_null() {
            anyhow::bail!("无法读取文件所有者信息：{}", path.display());
        }
        let _sd_guard = LocalMemGuard(sd);
        if unsafe { EqualSid(owner_sid, expected_ptr) } == 0 {
            anyhow::bail!("文件所有者与当前用户身份不匹配：{}", path.display());
        }
        Ok(())
    }

    pub(super) fn shell_execute_runas_wait(
        executable: &Path,
        args: &[String],
        working_dir: Option<&Path>,
        timeout: Duration,
        cancel: Option<&AtomicBool>,
    ) -> Result<i32, BrokerLaunchError> {
        reject_device_or_ads_path(executable)
            .map_err(|e| BrokerLaunchError::Failed(e.to_string()))?;
        if !executable.is_absolute() || !executable.is_file() || !is_rust_broker(executable) {
            return Err(BrokerLaunchError::Failed(
                "仅允许通过受信任的 Rust mpt-broker.exe 执行提权操作。".to_owned(),
            ));
        }
        if contains_reparse_point(executable) {
            return Err(BrokerLaunchError::Failed(
                "mpt-broker.exe 路径包含符号链接或重解析点。".to_owned(),
            ));
        }
        if !is_gui_pe_executable(executable)
            .map_err(|e| BrokerLaunchError::Failed(e.to_string()))?
        {
            return Err(BrokerLaunchError::Failed(
                "mpt-broker.exe 必须为 Windows GUI 子系统程序。".to_owned(),
            ));
        }
        if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
            return Err(BrokerLaunchError::Cancelled);
        }
        if timeout.is_zero() {
            return Err(BrokerLaunchError::TimedOut);
        }

        if is_current_process_elevated() {
            let mut cmd = Command::new(executable);
            cmd.args(args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .creation_flags(CREATE_NO_WINDOW);
            if let Some(dir) = working_dir.or_else(|| executable.parent()) {
                cmd.current_dir(dir);
            }
            let mut child = cmd.spawn().map_err(|e| {
                BrokerLaunchError::Failed(format!("启动 mpt-broker.exe 失败：{e}"))
            })?;
            let deadline = Instant::now() + timeout;
            loop {
                if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(BrokerLaunchError::Cancelled);
                }
                match child.try_wait() {
                    Ok(Some(status)) => return Ok(status.code().unwrap_or(-1)),
                    Ok(None) => {
                        let now = Instant::now();
                        if now >= deadline {
                            let _ = child.kill();
                            let _ = child.wait();
                            return Err(BrokerLaunchError::TimedOut);
                        }
                        std::thread::sleep((deadline - now).min(Duration::from_millis(25)));
                    }
                    Err(e) => {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(BrokerLaunchError::Failed(format!(
                            "等待 mpt-broker.exe 退出失败：{e}"
                        )));
                    }
                }
            }
        }

        let verb = to_wide("runas");
        let file = path_to_wide(executable);
        let params_joined = args
            .iter()
            .map(|a| quote_arg(a))
            .collect::<Vec<_>>()
            .join(" ");
        let params = to_wide(&params_joined);
        if params.len() > MAX_SHELL_EXECUTE_PARAMS_UTF16 {
            return Err(BrokerLaunchError::Failed(
                "Broker 启动参数超过安全长度上限。".to_owned(),
            ));
        }
        let dir_wide = working_dir.or_else(|| executable.parent()).map(path_to_wide);

        let mut sei = ShellExecuteInfoW {
            cb_size: std::mem::size_of::<ShellExecuteInfoW>() as u32,
            f_mask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI,
            hwnd: std::ptr::null_mut(),
            lp_verb: verb.as_ptr(),
            lp_file: file.as_ptr(),
            lp_parameters: params.as_ptr(),
            lp_directory: dir_wide.as_ref().map_or(std::ptr::null(), |d| d.as_ptr()),
            n_show: SW_HIDE,
            h_inst_app: std::ptr::null_mut(),
            lp_id_list: std::ptr::null_mut(),
            lp_class: std::ptr::null(),
            hkey_class: std::ptr::null_mut(),
            dw_hot_key: 0,
            h_icon_or_monitor: std::ptr::null_mut(),
            h_process: std::ptr::null_mut(),
        };

        let ok = unsafe { ShellExecuteExW(&mut sei) };
        if ok == 0 {
            let err = unsafe { GetLastError() };
            if err == ERROR_CANCELLED {
                return Err(BrokerLaunchError::UacCancelled);
            }
            return Err(BrokerLaunchError::Failed(format!(
                "ShellExecuteExW 启动 mpt-broker.exe 失败 (Win32 错误 {err})。"
            )));
        }
        if sei.h_process.is_null() {
            return Err(BrokerLaunchError::Failed(
                "无法获取 mpt-broker.exe 进程句柄。".to_owned(),
            ));
        }
        let process = HandleGuard(sei.h_process);
        let deadline = Instant::now() + timeout;
        loop {
            if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
                unsafe {
                    let _ = TerminateProcess(process.0, 1);
                }
                return Err(BrokerLaunchError::Cancelled);
            }
            let now = Instant::now();
            if now >= deadline {
                unsafe {
                    let _ = TerminateProcess(process.0, 1);
                }
                return Err(BrokerLaunchError::TimedOut);
            }
            let slice = (deadline - now).min(Duration::from_millis(100));
            let wait_ms = slice.as_millis().max(1).min(u32::MAX as u128) as u32;
            let waited = unsafe { WaitForSingleObject(process.0, wait_ms) };
            if waited == WAIT_OBJECT_0 {
                break;
            }
            if waited != WAIT_TIMEOUT {
                unsafe {
                    let _ = TerminateProcess(process.0, 1);
                }
                return Err(BrokerLaunchError::Failed(format!(
                    "等待 mpt-broker.exe 退出失败 ({waited})。"
                )));
            }
        }
        let mut exit_code = STILL_ACTIVE;
        if unsafe { GetExitCodeProcess(process.0, &mut exit_code) } == 0 {
            return Err(BrokerLaunchError::Failed(
                "无法读取 mpt-broker.exe 退出码。".to_owned(),
            ));
        }
        Ok(exit_code as i32)
    }

    /// Executes only non-privileged task-state transitions (`/Change`, `/End`, `/Run`) via
    /// trusted `System32\schtasks.exe`. Rejects `/Create` and `/Delete` so registration and
    /// removal can never bypass `mpt-broker.exe`.
    pub fn run_schtasks(args: &[&str]) -> anyhow::Result<()> {
        if args
            .iter()
            .any(|arg| arg.eq_ignore_ascii_case("/Create") || arg.eq_ignore_ascii_case("/Delete"))
        {
            anyhow::bail!("受保护任务的注册与删除必须通过 mpt-broker.exe 执行。");
        }
        let exe = system_directory()?.join("schtasks.exe");
        if !exe.is_file() || is_reparse_point(&exe) {
            anyhow::bail!("受信任的 System32\\schtasks.exe 不可用。");
        }
        let mut child = Command::new(exe)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()?;
        let mut stdout_pipe = child.stdout.take();
        let mut stderr_pipe = child.stderr.take();
        let stdout_thread = std::thread::spawn(move || -> Vec<u8> {
            let mut buf = Vec::new();
            if let Some(ref mut out) = stdout_pipe {
                let mut chunk = [0u8; 4096];
                while let Ok(n) = out.read(&mut chunk) {
                    if n == 0 {
                        break;
                    }
                    let room = (64 * 1024usize).saturating_sub(buf.len());
                    if room > 0 {
                        buf.extend_from_slice(&chunk[..n.min(room)]);
                    }
                }
            }
            buf
        });
        let stderr_thread = std::thread::spawn(move || -> Vec<u8> {
            let mut buf = Vec::new();
            if let Some(ref mut err) = stderr_pipe {
                let mut chunk = [0u8; 4096];
                while let Ok(n) = err.read(&mut chunk) {
                    if n == 0 {
                        break;
                    }
                    let room = (64 * 1024usize).saturating_sub(buf.len());
                    if room > 0 {
                        buf.extend_from_slice(&chunk[..n.min(room)]);
                    }
                }
            }
            buf
        });
        let deadline = Instant::now() + Duration::from_secs(15);
        let status = loop {
            match child.try_wait()? {
                Some(status) => break status,
                None if Instant::now() >= deadline => {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = stdout_thread.join();
                    let _ = stderr_thread.join();
                    anyhow::bail!("schtasks.exe 执行超时。");
                }
                None => std::thread::sleep(Duration::from_millis(25)),
            }
        };
        let stdout_bytes = stdout_thread.join().unwrap_or_default();
        let stderr_bytes = stderr_thread.join().unwrap_or_default();
        if !status.success() {
            let stderr = String::from_utf8_lossy(&stderr_bytes);
            let stdout = String::from_utf8_lossy(&stdout_bytes);
            anyhow::bail!(
                "schtasks.exe 执行失败 ({status}): {} {}",
                stderr.trim(),
                stdout.trim()
            );
        }
        Ok(())
    }

    pub fn enable_task() -> anyhow::Result<()> {
        run_schtasks(&["/Change", "/TN", TASK_NAME, "/ENABLE"])
    }

    pub fn disable_task() -> anyhow::Result<()> {
        let _ = run_schtasks(&["/End", "/TN", TASK_NAME]);
        run_schtasks(&["/Change", "/TN", TASK_NAME, "/DISABLE"])
    }

    pub fn run_task() -> anyhow::Result<()> {
        run_schtasks(&["/Run", "/TN", TASK_NAME])
    }

    /// Installs or migrates the protected Win+Space task strictly via `mpt-broker.exe`
    /// (`ShellExecuteExW` `runas`). Never writes to `Program Files` directly.
    pub fn install_task(root: &Path, source_path: &Path) -> anyhow::Result<WinSpaceTaskStatus> {
        let mut hosts = discover_installed_action_hosts();
        hosts.remap_executable = Some(normalize_lexical(source_path));
        let request = RemapActionRequest::Install {
            data_root: root.to_path_buf(),
            source_path: source_path.to_path_buf(),
            reason: "register Win+Space remap task via mpt-broker.exe".to_owned(),
        };
        let _ = execute_remap_action(
            &request,
            &hosts,
            &ActionPolicy::default(),
            &WindowsShellExecuteBrokerLauncher,
            &WindowsUserIdentityProvider,
            true,
            None,
        )?;
        Ok(read_task_status(root))
    }

    /// Removes the protected Win+Space task strictly via `mpt-broker.exe` (`ShellExecuteExW` `runas`).
    pub fn uninstall_task(root: &Path) -> anyhow::Result<()> {
        let hosts = discover_installed_action_hosts();
        let request = RemapActionRequest::Uninstall {
            data_root: root.to_path_buf(),
            reason: "uninstall Win+Space remap task via mpt-broker.exe".to_owned(),
        };
        let _ = execute_remap_action(
            &request,
            &hosts,
            &ActionPolicy::default(),
            &WindowsShellExecuteBrokerLauncher,
            &WindowsUserIdentityProvider,
            true,
            None,
        )?;
        Ok(())
    }
}

#[cfg(not(windows))]
pub mod windows {
    use super::*;

    pub fn enable_task() -> anyhow::Result<()> {
        anyhow::bail!("Win+Space 映射受保护任务仅支持 Windows。")
    }

    pub fn disable_task() -> anyhow::Result<()> {
        anyhow::bail!("Win+Space 映射受保护任务仅支持 Windows。")
    }

    pub fn run_task() -> anyhow::Result<()> {
        anyhow::bail!("Win+Space 映射受保护任务仅支持 Windows。")
    }

    pub fn install_task(_root: &Path, _source_path: &Path) -> anyhow::Result<WinSpaceTaskStatus> {
        anyhow::bail!("Win+Space 映射受保护任务仅支持 Windows。")
    }

    pub fn uninstall_task(_root: &Path) -> anyhow::Result<()> {
        anyhow::bail!("Win+Space 映射受保护任务仅支持 Windows。")
    }
}
