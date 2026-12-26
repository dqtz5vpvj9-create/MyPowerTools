//! Platform-specific runtime inspection, secure subprocess launch, identity verification,
//! process-tree termination, and secret file ACL restriction.

use crate::constants::{
    CANONICAL_MCP_SSE_URL, CANONICAL_TOOL_BASE_URL, MCP_SERVER_PORT, PLANNER_PORT, SERVICE_PORTS,
    TOOL_SERVER_PORT,
};
use crate::models::{OperationResult, OwnedProcessState, RuntimeSecurityState, TcpListenerState};
use crate::settings::{ResolvedPaths, read_env_file_values};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

/// Specification for one loopback-bound Doubao runtime subprocess.
#[derive(Debug, Clone)]
pub struct RuntimeProcessSpec {
    pub id: String,
    pub executable_path: PathBuf,
    pub required_source_path: PathBuf,
    pub working_directory: PathBuf,
    pub arguments: Vec<String>,
    pub environment: BTreeMap<String, String>,
    pub removed_env_names: Vec<String>,
    pub port: u16,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct OwnedRuntimeState {
    version: u32,
    created_at_utc: String,
    processes: Vec<OwnedProcessIdentity>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct OwnedProcessIdentity {
    id: String,
    process_id: u32,
    executable_path: String,
    started_at_utc: String,
    port: u16,
    command_arguments: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct LegacyRuntimeState {
    #[serde(default)]
    tool_port: u16,
    #[serde(default)]
    mcp_port: u16,
    #[serde(default)]
    planner_port: u16,
    #[serde(default)]
    tool_wrapper_pid: u32,
    #[serde(default)]
    tool_server_pid: u32,
    #[serde(default)]
    mcp_wrapper_pid: u32,
    #[serde(default)]
    mcp_server_pid: u32,
    #[serde(default)]
    planner_wrapper_pid: u32,
    #[serde(default)]
    planner_pid: u32,
}

#[derive(Debug, Clone)]
#[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
struct ProcessSnapshot {
    process_id: u32,
    parent_process_id: u32,
    executable_path: String,
    arguments: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
enum IdentityValidation {
    Valid,
    Exited,
    Invalid(String),
}

/// Abstract runtime controller so tests never launch live processes or mutate host ports.
pub trait RuntimeController: Send + Sync {
    fn inspect(&self, paths: &ResolvedPaths) -> RuntimeSecurityState;
    fn start(&self, paths: &ResolvedPaths, cancel: &CancellationToken) -> OperationResult;
    fn stop(&self, paths: &ResolvedPaths, cancel: &CancellationToken) -> OperationResult;
}

/// Production runtime controller using native OS TCP/process/ACL APIs.
#[derive(Default)]
pub struct NativeRuntimeController {
    held_children: Mutex<BTreeMap<u32, Child>>,
}

impl NativeRuntimeController {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn shared() -> Arc<Self> {
        Arc::new(Self::new())
    }

    fn stop_started_after_failure(
        &self,
        started: &[OwnedProcessIdentity],
    ) -> Vec<OwnedProcessIdentity> {
        let mut remaining = Vec::new();
        for identity in started.iter().rev() {
            let mut killed = false;
            if let Ok(mut guard) = self.held_children.lock()
                && let Some(mut child) = guard.remove(&identity.process_id)
            {
                let _ = terminate_process_tree(identity.process_id);
                let _ = wait_child_exit(&mut child, Duration::from_secs(8));
                killed = true;
            }
            if !killed && process_exists(identity.process_id) {
                let _ = terminate_process_tree(identity.process_id);
            }
            if process_exists(identity.process_id) {
                remaining.push(identity.clone());
            }
        }
        remaining.reverse();
        remaining
    }
}

impl RuntimeController for NativeRuntimeController {
    fn inspect(&self, paths: &ResolvedPaths) -> RuntimeSecurityState {
        let listeners = match read_target_listeners() {
            Ok(list) => list,
            Err(err) => {
                return RuntimeSecurityState::unverified(err);
            }
        };

        let state = match load_owned_state_strict(&paths.secure_state_file) {
            Ok(opt) => opt,
            Err(err) => {
                return RuntimeSecurityState::unverified(err);
            }
        };
        let has_legacy = state.is_none() && load_legacy_state(&paths.legacy_state_file).is_some();
        let mut owned_processes = Vec::new();

        if let Some(owned) = state {
            for identity in owned.processes {
                let validation = validate_identity(&identity);
                let (is_validated, detail) = match validation {
                    IdentityValidation::Valid => (true, "身份验证通过。".to_string()),
                    IdentityValidation::Exited => (false, "进程已退出。".to_string()),
                    IdentityValidation::Invalid(msg) => (false, msg),
                };
                owned_processes.push(OwnedProcessState {
                    id: identity.id,
                    process_id: identity.process_id,
                    port: identity.port,
                    started_at_utc: identity.started_at_utc,
                    is_validated,
                    detail,
                });
            }
        }

        let has_invalid = owned_processes.iter().any(|item| !item.is_validated);
        let has_valid = owned_processes.iter().any(|item| item.is_validated);
        let detail = if has_invalid {
            "安全启动记录中存在已退出或身份不匹配的进程。"
        } else if has_legacy {
            "发现旧运行时控制记录；停止或重启时会先完成整组进程身份验证。"
        } else if listeners.is_empty() {
            "三个固定端口当前均未监听。"
        } else {
            "已读取三个固定端口的监听进程；0.0.0.0 与 loopback 均为允许配置。"
        };

        RuntimeSecurityState {
            inspection_available: true,
            is_safe: true,
            has_owned_processes: has_valid || has_legacy,
            listeners,
            detail: detail.to_string(),
            owned_processes,
        }
    }

    fn start(&self, paths: &ResolvedPaths, cancel: &CancellationToken) -> OperationResult {
        let security = self.inspect(paths);
        if !security.is_safe {
            return OperationResult::err(
                "无法读取豆包服务端口占用状态，已阻止重复启动。",
                security.detail,
            );
        }
        if !security.listeners.is_empty() {
            return OperationResult::err(
                "固定端口已被现有服务占用。",
                "请确认现有服务身份；MyPowerTools 只管理由自身安全启动的进程。",
            );
        }

        if let Err(err) = validate_runtime_launch_for_start(paths) {
            return OperationResult::err("豆包本地 Python 运行时路径校验失败。", err);
        }

        let specs = build_process_specifications(paths);
        let required_configs = [
            paths.runtime_root.join("tool_server").join("config.toml"),
            paths.runtime_root.join("planner").join("config.toml"),
        ];
        for spec in &specs {
            if !spec.executable_path.is_file() {
                return OperationResult::err(
                    "豆包本地运行时文件尚未就绪。",
                    format!("missing: {}", spec.executable_path.display()),
                );
            }
            if !spec.required_source_path.is_file() {
                return OperationResult::err(
                    "豆包本地运行时文件尚未就绪。",
                    format!("missing: {}", spec.required_source_path.display()),
                );
            }
        }
        for cfg in required_configs {
            if !cfg.is_file() {
                return OperationResult::err(
                    "豆包本地运行时文件尚未就绪。",
                    format!("missing: {}", cfg.display()),
                );
            }
        }

        if let Err(err) = std::fs::create_dir_all(&paths.logs_dir) {
            return OperationResult::err("创建运行时日志目录失败。", err.to_string());
        }

        let mut started = Vec::<OwnedProcessIdentity>::new();
        for spec in &specs {
            if cancel.is_cancelled() {
                let remaining = self.stop_started_after_failure(&started);
                persist_remaining_or_delete(&paths.secure_state_file, remaining);
                return OperationResult::err("启动已取消。", "canceled");
            }

            let mut child = match spawn_spec(spec) {
                Ok(child) => child,
                Err(err) => {
                    let remaining = self.stop_started_after_failure(&started);
                    persist_remaining_or_delete(&paths.secure_state_file, remaining);
                    return OperationResult::err("安全启动链未能完成。", err);
                }
            };
            let pid = child.id();
            let started_at_utc =
                query_process_start_rfc3339(pid).unwrap_or_else(|| chrono::Utc::now().to_rfc3339());
            let canonical_exe = std::fs::canonicalize(&spec.executable_path)
                .unwrap_or_else(|_| spec.executable_path.clone())
                .to_string_lossy()
                .into_owned();

            if let Ok(mut guard) = self.held_children.lock() {
                guard.insert(pid, child);
            } else {
                let _ = child.kill();
                let remaining = self.stop_started_after_failure(&started);
                persist_remaining_or_delete(&paths.secure_state_file, remaining);
                return OperationResult::err("安全启动链未能完成。", "process-registry-poisoned");
            }

            let identity = OwnedProcessIdentity {
                id: spec.id.clone(),
                process_id: pid,
                executable_path: canonical_exe,
                started_at_utc,
                port: spec.port,
                command_arguments: spec.arguments.clone(),
            };
            started.push(identity.clone());
            let state = OwnedRuntimeState {
                version: 1,
                created_at_utc: chrono::Utc::now().to_rfc3339(),
                processes: started.clone(),
            };
            if let Err(err) = save_owned_state(&paths.secure_state_file, &state) {
                let remaining = self.stop_started_after_failure(&started);
                persist_remaining_or_delete(&paths.secure_state_file, remaining);
                return OperationResult::err("写入运行时状态失败。", err.to_string());
            }

            if let Err(err) = wait_for_owned_loopback_listener(&identity, cancel) {
                let remaining = self.stop_started_after_failure(&started);
                persist_remaining_or_delete(&paths.secure_state_file, remaining);
                return OperationResult::err("安全启动链未能完成。", err);
            }
        }

        let details = started
            .iter()
            .map(|item| format!("{}:PID {}", item.id, item.process_id))
            .collect::<Vec<_>>()
            .join(", ");
        OperationResult::ok(
            "豆包 Computer Use 已通过安全 loopback 启动链启动。",
            details,
        )
    }

    fn stop(&self, paths: &ResolvedPaths, cancel: &CancellationToken) -> OperationResult {
        let state = match load_owned_state_strict(&paths.secure_state_file) {
            Ok(Some(state)) if !state.processes.is_empty() => state,
            Ok(_) => {
                return stop_verified_legacy_runtime(paths, cancel);
            }
            Err(detail) => {
                return OperationResult::err(
                    "安全启动记录损坏或无法读取，已保留进程运行。",
                    detail,
                );
            }
        };

        let mut remaining = Vec::new();
        let mut errors = Vec::new();
        for identity in state.processes.iter().rev() {
            if cancel.is_cancelled() {
                remaining.push(identity.clone());
                errors.push(format!("{}: 停止已取消。", identity.id));
                continue;
            }
            match validate_identity(identity) {
                IdentityValidation::Exited => {
                    if let Ok(mut guard) = self.held_children.lock() {
                        guard.remove(&identity.process_id);
                    }
                }
                IdentityValidation::Invalid(detail) => {
                    remaining.push(identity.clone());
                    errors.push(format!("{}: {detail}", identity.id));
                }
                IdentityValidation::Valid => {
                    let result = terminate_process_tree(identity.process_id);
                    if let Ok(mut guard) = self.held_children.lock()
                        && let Some(mut child) = guard.remove(&identity.process_id)
                    {
                        let _ = wait_child_exit(&mut child, Duration::from_secs(8));
                    }
                    if let Err(err) = result {
                        remaining.push(identity.clone());
                        errors.push(format!("{}: {err}", identity.id));
                    } else if !wait_pid_exit(identity.process_id, Duration::from_secs(8)) {
                        remaining.push(identity.clone());
                        errors.push(format!("{}: 进程未在 8 秒内退出。", identity.id));
                    }
                }
            }
        }

        remaining.reverse();
        persist_remaining_or_delete(&paths.secure_state_file, remaining);
        if errors.is_empty() {
            OperationResult::ok(
                "豆包 Computer Use 已停止。",
                "只终止了通过身份验证的 MyPowerTools 进程。",
            )
        } else {
            OperationResult::err(
                "部分进程未通过身份验证，已保留运行与身份记录。",
                errors.join("\n"),
            )
        }
    }
}

/// Validated Python interpreter launch plan (never modifies protected install folders).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PythonLaunchPlan {
    pub executable_path: PathBuf,
    pub python_home: Option<PathBuf>,
    pub site_packages: Option<PathBuf>,
    pub bundled_python_home: Option<PathBuf>,
    pub mode: &'static str,
    pub detail: String,
}

/// Read-only summary of runtime layout, protection status, and Python path validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeLayoutStatus {
    pub runtime_installed: bool,
    pub runtime_protected: bool,
    pub bundled_python_home: Option<PathBuf>,
    pub python_executable: Option<PathBuf>,
    pub python_path_valid: bool,
    pub python_path_mode: &'static str,
    pub python_path_detail: String,
}

// Isolated bootstrap for embedded Python (._pth ignores PYTHONPATH).
// Uses argv only and never interpolates paths or untrusted strings.
const EMBEDDED_PYTHON_BOOTSTRAP: &str = "import runpy, sys; n = int(sys.argv[2]); (n >= 0 and len(sys.argv) >= 3 + n) or sys.exit(2); [sys.path.insert(0, p) for p in reversed(sys.argv[3:3 + n]) if p and p not in sys.path]; sys.argv = [sys.argv[1], *sys.argv[3 + n:]]; runpy.run_module(sys.argv[0], run_name='__main__', alter_sys=True)";

struct ValidatedPythonHome {
    canon_home: PathBuf,
    clean_home: PathBuf,
    clean_exe: PathBuf,
}

struct ResolvedPythonLaunch {
    plan: PythonLaunchPlan,
    embedded_pth: bool,
}

fn required_app_files_available(runtime_root: &Path) -> bool {
    runtime_root.join("tool_server").join("main.py").is_file()
        && runtime_root
            .join("tool_server")
            .join("config.toml")
            .is_file()
        && runtime_root
            .join("mcp_server")
            .join("src")
            .join("mcp_server")
            .join("main.py")
            .is_file()
        && runtime_root
            .join("planner")
            .join("src")
            .join("planner")
            .join("app.py")
            .is_file()
        && runtime_root.join("planner").join("config.toml").is_file()
}

fn bundled_python_candidates(runtime_root: &Path, exe_dir: Option<&Path>) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(runtimes_root) = runtime_root.parent() {
        candidates.push(runtimes_root.join("Python312"));
    }
    if let Some(dir) = exe_dir
        && dir.is_absolute()
    {
        let beside_exe = dir.join("Runtimes").join("Python312");
        if !candidates
            .iter()
            .any(|existing| crate::settings::paths_equal_os(existing, &beside_exe))
        {
            candidates.push(beside_exe);
        }
    }
    candidates
}

fn validate_python_home(python_home: &Path) -> Result<ValidatedPythonHome, String> {
    let raw = python_home.to_string_lossy();
    if !crate::settings::is_valid_path_text(&raw) {
        return Err("Python 目录路径包含无效字符。".to_string());
    }
    if !python_home.is_absolute() {
        return Err("Python 目录必须是绝对路径。".to_string());
    }
    let meta = std::fs::metadata(python_home).map_err(|_| "Python 目录无法访问。".to_string())?;
    if !meta.is_dir() {
        return Err("Python 目录不是有效文件夹。".to_string());
    }
    let canon_home = std::fs::canonicalize(python_home)
        .map_err(|_| "无法解析 Python 目录真实路径。".to_string())?;
    let rel_candidates: &[&str] = if cfg!(windows) {
        &["python.exe"]
    } else {
        &["bin/python3", "bin/python", "python3", "python"]
    };
    for rel in rel_candidates {
        let candidate = python_home.join(rel);
        let Ok(file_meta) = std::fs::metadata(&candidate) else {
            continue;
        };
        if !file_meta.is_file() {
            continue;
        }
        let Ok(canon_exe) = std::fs::canonicalize(&candidate) else {
            continue;
        };
        if !crate::settings::path_starts_with_os(&canon_exe, &canon_home) {
            return Err("Python 可执行文件路径超出受管目录，已拒绝使用。".to_string());
        }
        return Ok(ValidatedPythonHome {
            clean_home: crate::settings::strip_windows_verbatim_prefix(&canon_home),
            clean_exe: crate::settings::strip_windows_verbatim_prefix(&canon_exe),
            canon_home,
        });
    }
    Err("Python 目录中尚未包含可验证的解释器文件。".to_string())
}

fn parse_pyvenv_home(cfg_path: &Path) -> Result<Option<PathBuf>, String> {
    let content = std::fs::read_to_string(cfg_path)
        .map_err(|_| "无法读取 pyvenv.cfg 配置文件。".to_string())?;
    for line in content.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if !key.trim().eq_ignore_ascii_case("home") {
            continue;
        }
        let trimmed = value.trim();
        if !crate::settings::is_valid_path_text(trimmed) {
            return Err("pyvenv.cfg 中的 Python 路径无效。".to_string());
        }
        let path = PathBuf::from(trimmed);
        if !path.is_absolute() {
            return Err("pyvenv.cfg 中的 Python 路径必须是绝对路径。".to_string());
        }
        return Ok(Some(path));
    }
    Ok(None)
}

fn find_site_packages(runtime_root: &Path) -> Option<PathBuf> {
    if cfg!(windows) {
        let win_site = runtime_root.join(".venv").join("Lib").join("site-packages");
        return win_site.is_dir().then_some(win_site);
    }
    let py312_site = runtime_root
        .join(".venv")
        .join("lib")
        .join("python3.12")
        .join("site-packages");
    if py312_site.is_dir() {
        return Some(py312_site);
    }
    let lib_dir = runtime_root.join(".venv").join("lib");
    let mut matches: Vec<PathBuf> = std::fs::read_dir(lib_dir)
        .ok()?
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.starts_with("python3") {
                return None;
            }
            let site = entry.path().join("site-packages");
            site.is_dir().then_some(site)
        })
        .collect();
    matches.sort();
    matches.into_iter().next()
}

fn has_embedded_pth_file(canon_home: &Path, exe_path: &Path) -> Result<bool, String> {
    let exe_stem = exe_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("python")
        .to_ascii_lowercase();
    let expected_exe_pth = format!("{exe_stem}._pth");
    let mut dirs_to_scan = vec![canon_home.to_path_buf()];
    if let Some(exe_parent) = exe_path.parent()
        && let Ok(canon_parent) = std::fs::canonicalize(exe_parent)
        && crate::settings::path_starts_with_os(&canon_parent, canon_home)
        && !crate::settings::paths_equal_os(&canon_parent, canon_home)
    {
        dirs_to_scan.push(canon_parent);
    }

    for dir in dirs_to_scan {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
            let is_pth_name =
                name == expected_exe_pth || (name.starts_with("python") && name.ends_with("._pth"));
            if !is_pth_name {
                continue;
            }
            let path = entry.path();
            let Ok(sym_meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if !sym_meta.is_file() && !sym_meta.file_type().is_symlink() {
                continue;
            }
            let Ok(meta) = std::fs::metadata(&path) else {
                if sym_meta.file_type().is_symlink() {
                    return Err("Python 路径配置文件符号链接无效，已拒绝使用。".to_string());
                }
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            let canon_file = std::fs::canonicalize(&path)
                .map_err(|_| "无法解析 Python 路径配置文件真实路径。".to_string())?;
            if !crate::settings::path_starts_with_os(&canon_file, canon_home) {
                return Err("Python 路径配置文件超出受管目录，已拒绝使用。".to_string());
            }
            return Ok(true);
        }
    }
    Ok(false)
}

fn validate_contained_dir(
    canon_base: &Path,
    candidate: &Path,
    missing_msg: &str,
    escape_msg: &str,
) -> Result<PathBuf, String> {
    let raw = candidate.to_string_lossy();
    if !crate::settings::is_valid_path_text(&raw) {
        return Err(escape_msg.to_string());
    }
    let meta = std::fs::metadata(candidate).map_err(|_| missing_msg.to_string())?;
    if !meta.is_dir() {
        return Err(missing_msg.to_string());
    }
    let canon_dir = std::fs::canonicalize(candidate).map_err(|_| missing_msg.to_string())?;
    if !crate::settings::path_starts_with_os(&canon_dir, canon_base) {
        return Err(escape_msg.to_string());
    }
    Ok(crate::settings::strip_windows_verbatim_prefix(&canon_dir))
}

fn validate_embedded_site_packages(runtime_root: &Path) -> Result<PathBuf, String> {
    let canon_runtime = std::fs::canonicalize(runtime_root)
        .map_err(|_| "无法解析豆包运行时目录真实路径。".to_string())?;
    let missing_msg = if cfg!(windows) {
        "随附嵌入式 Python 缺少可验证的 .venv/Lib/site-packages 目录。"
    } else {
        "随附嵌入式 Python 缺少可验证的 .venv site-packages 目录。"
    };
    let escape_msg = "本地依赖目录（site-packages）超出受管运行时目录，已拒绝使用。";

    if cfg!(windows) {
        let win_site = runtime_root.join(".venv").join("Lib").join("site-packages");
        return validate_contained_dir(&canon_runtime, &win_site, missing_msg, escape_msg);
    }

    let py312_site = runtime_root
        .join(".venv")
        .join("lib")
        .join("python3.12")
        .join("site-packages");
    if std::fs::symlink_metadata(&py312_site).is_ok() {
        return validate_contained_dir(&canon_runtime, &py312_site, missing_msg, escape_msg);
    }

    let lib_dir = runtime_root.join(".venv").join("lib");
    let mut matches: Vec<PathBuf> = std::fs::read_dir(lib_dir)
        .map_err(|_| missing_msg.to_string())?
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.starts_with("python3") {
                return None;
            }
            let site = entry.path().join("site-packages");
            std::fs::symlink_metadata(&site).is_ok().then_some(site)
        })
        .collect();
    matches.sort();
    let Some(site) = matches.into_iter().next() else {
        return Err(missing_msg.to_string());
    };
    validate_contained_dir(&canon_runtime, &site, missing_msg, escape_msg)
}

fn embedded_server_source_dirs(runtime_root: &Path, server_id: &str) -> Vec<PathBuf> {
    match server_id {
        "tool" => vec![runtime_root.join("tool_server")],
        "mcp" => vec![runtime_root.join("mcp_server").join("src")],
        "planner" => {
            let planner_src = runtime_root.join("planner").join("src");
            vec![planner_src.join("planner"), planner_src]
        }
        _ => Vec::new(),
    }
}

fn validate_embedded_server_source_dirs(
    canon_runtime: &Path,
    runtime_root: &Path,
    server_id: &str,
) -> Result<Vec<PathBuf>, String> {
    let missing_msg = format!("随附嵌入式 Python 缺少 {server_id} 源码目录。");
    let escape_msg = format!("{server_id} 源码目录超出受管运行时目录，已拒绝使用。");
    let mut validated = Vec::new();
    for candidate in embedded_server_source_dirs(runtime_root, server_id) {
        validated.push(validate_contained_dir(
            canon_runtime,
            &candidate,
            &missing_msg,
            &escape_msg,
        )?);
    }
    Ok(validated)
}

fn build_embedded_python_args(
    module: &str,
    source_dirs: &[PathBuf],
    site_packages: Option<&Path>,
    module_args: &[String],
) -> Vec<String> {
    let mut paths = Vec::new();
    for dir in source_dirs {
        let text = dir.to_string_lossy().into_owned();
        if !text.is_empty() && !paths.contains(&text) {
            paths.push(text);
        }
    }
    if let Some(sp) = site_packages {
        let text = sp.to_string_lossy().into_owned();
        if !text.is_empty() && !paths.contains(&text) {
            paths.push(text);
        }
    }

    let mut args = Vec::with_capacity(6 + paths.len() + module_args.len());
    args.push("-I".to_string());
    args.push("-B".to_string());
    args.push("-c".to_string());
    args.push(EMBEDDED_PYTHON_BOOTSTRAP.to_string());
    args.push(module.to_string());
    args.push(paths.len().to_string());
    args.extend(paths);
    args.extend(module_args.iter().cloned());
    args
}

/// Repairs a relocated `.venv/pyvenv.cfg` `home` entry to point at `bundled_home`
/// (matching legacy `ConfigureBundledPythonHome`). Returns `Ok(true)` if updated,
/// `Ok(false)` if already up to date or `pyvenv.cfg` is absent.
pub fn repair_bundled_pyvenv_home(runtime_root: &Path, bundled_home: &Path) -> Result<bool, String> {
    let cfg_path = runtime_root.join(".venv").join("pyvenv.cfg");
    if !cfg_path.is_file() {
        return Ok(false);
    }
    let validated = validate_python_home(bundled_home)?;
    let target_home = validated.clean_home.to_string_lossy().into_owned();
    let content = std::fs::read_to_string(&cfg_path)
        .map_err(|err| format!("无法读取 pyvenv.cfg：{err}"))?;

    if let Ok(Some(current_home)) = parse_pyvenv_home(&cfg_path)
        && crate::settings::paths_equal_os(&current_home, &validated.canon_home)
    {
        return Ok(false);
    }

    let mut replaced = false;
    let mut lines: Vec<String> = Vec::new();
    for line in content.lines() {
        if let Some((key, _)) = line.split_once('=')
            && key.trim().eq_ignore_ascii_case("home")
        {
            lines.push(format!("home = {target_home}"));
            replaced = true;
        } else {
            lines.push(line.to_string());
        }
    }
    if !replaced {
        lines.insert(0, format!("home = {target_home}"));
    }
    let updated = format!("{}\n", lines.join("\n"));
    crate::settings::write_text_atomic(&cfg_path, &updated, false)
        .map_err(|err| format!("无法更新 pyvenv.cfg：{err}"))?;
    Ok(true)
}

fn validate_runtime_launch_for_start(
    paths: &ResolvedPaths,
) -> Result<ResolvedPythonLaunch, String> {
    let exe_dir = crate::settings::current_exe_dir();
    let mut resolved = resolve_python_launch_internal(&paths.runtime_root, exe_dir.as_deref())?;
    if !resolved.embedded_pth
        && let Some(ref bundled_home) = resolved.plan.bundled_python_home
        && let Ok(true) = repair_bundled_pyvenv_home(&paths.runtime_root, bundled_home)
    {
        if let Ok(refreshed) = resolve_python_launch_internal(&paths.runtime_root, exe_dir.as_deref()) {
            resolved = refreshed;
        }
    }
    if resolved.embedded_pth {
        let canon_runtime = std::fs::canonicalize(&paths.runtime_root)
            .map_err(|_| "无法解析豆包运行时目录真实路径。".to_string())?;
        if resolved.plan.site_packages.is_none() {
            return Err("随附嵌入式 Python 缺少可验证的本地依赖目录。".to_string());
        }
        for server_id in ["tool", "mcp", "planner"] {
            validate_embedded_server_source_dirs(&canon_runtime, &paths.runtime_root, server_id)?;
        }
    }
    Ok(resolved)
}

fn resolve_python_launch_internal(
    runtime_root: &Path,
    exe_dir: Option<&Path>,
) -> Result<ResolvedPythonLaunch, String> {
    let mut bundled: Option<(ValidatedPythonHome, bool)> = None;
    let mut bundled_err: Option<String> = None;
    for candidate in bundled_python_candidates(runtime_root, exe_dir) {
        if !candidate.exists() {
            continue;
        }
        match validate_python_home(&candidate) {
            Ok(valid) => {
                let embedded_pth = has_embedded_pth_file(&valid.canon_home, &valid.clean_exe)?;
                bundled = Some((valid, embedded_pth));
                break;
            }
            Err(err) if bundled_err.is_none() => {
                bundled_err = Some(err);
            }
            Err(_) => {}
        }
    }

    let cfg_path = runtime_root.join(".venv").join("pyvenv.cfg");
    let pyvenv_home_res = if cfg_path.is_file() {
        parse_pyvenv_home(&cfg_path)
    } else {
        Ok(None)
    };

    let skip_venv_for_embedded = bundled.as_ref().is_some_and(|(_, embedded)| *embedded);
    let (venv_python, _) = venv_executables(runtime_root);
    if !skip_venv_for_embedded
        && venv_python.is_file()
        && let (Ok(canon_runtime), Ok(canon_venv_exe)) = (
            std::fs::canonicalize(runtime_root),
            std::fs::canonicalize(&venv_python),
        )
    {
        let venv_valid_for_home = match &pyvenv_home_res {
            Ok(None) => {
                crate::settings::path_starts_with_os(&canon_venv_exe, &canon_runtime)
                    || (!cfg!(windows)
                        && bundled.as_ref().is_some_and(|(b, _)| {
                            crate::settings::path_starts_with_os(&canon_venv_exe, &b.canon_home)
                        }))
            }
            Ok(Some(cfg_home)) => match validate_python_home(cfg_home) {
                Ok(validated_cfg) => {
                    let matches_bundled = bundled.as_ref().is_none_or(|(b, _)| {
                        crate::settings::path_starts_with_os(
                            &validated_cfg.canon_home,
                            &b.canon_home,
                        ) && crate::settings::path_starts_with_os(
                            &b.canon_home,
                            &validated_cfg.canon_home,
                        )
                    });
                    matches_bundled
                        && (crate::settings::path_starts_with_os(&canon_venv_exe, &canon_runtime)
                            || crate::settings::path_starts_with_os(
                                &canon_venv_exe,
                                &validated_cfg.canon_home,
                            ))
                }
                Err(_) => false,
            },
            Err(_) => false,
        };
        if venv_valid_for_home {
            return Ok(ResolvedPythonLaunch {
                plan: PythonLaunchPlan {
                    executable_path: crate::settings::strip_windows_verbatim_prefix(&venv_python),
                    python_home: None,
                    site_packages: None,
                    bundled_python_home: bundled.map(|(b, _)| b.clean_home),
                    mode: "venv",
                    detail: "已通过本地 Python 路径校验（不会修改安装目录）。".to_string(),
                },
                embedded_pth: false,
            });
        }
    }

    if let Some((valid_bundled, embedded_pth)) = bundled {
        let site_packages = if embedded_pth {
            Some(validate_embedded_site_packages(runtime_root)?)
        } else {
            find_site_packages(runtime_root)
        };
        let detail = if embedded_pth {
            "已启用随附嵌入式 Python（._pth）与受验证的本地依赖目录（未写入安装目录）。"
        } else if site_packages.is_some() {
            "已启用随附 Runtimes/Python312 与本地依赖目录（未写入安装目录）。"
        } else {
            "已启用随附 Runtimes/Python312（未写入安装目录）。"
        };
        return Ok(ResolvedPythonLaunch {
            plan: PythonLaunchPlan {
                executable_path: valid_bundled.clean_exe,
                python_home: Some(valid_bundled.clean_home.clone()),
                site_packages,
                bundled_python_home: Some(valid_bundled.clean_home),
                mode: "bundled-python",
                detail: detail.to_string(),
            },
            embedded_pth,
        });
    }

    if let Some(err) = bundled_err {
        return Err(err);
    }
    match pyvenv_home_res {
        Err(err) => Err(err),
        Ok(Some(cfg_home)) => match validate_python_home(&cfg_home) {
            Err(err) => Err(err),
            Ok(_) => Err(
                "尚未通过本地 Python 路径校验，请点击“重新检查”或确认随附 Runtimes/Python312 完整。"
                    .to_string(),
            ),
        },
        Ok(None) => Err(
            "尚未通过本地 Python 路径校验，请点击“重新检查”或确认随附 Runtimes/Python312 完整。"
                .to_string(),
        ),
    }
}

/// Validates and selects the Python interpreter for `runtime_root` without writing to
/// `pyvenv.cfg` or any protected installation directory.
pub fn resolve_python_launch_with_exe_dir(
    runtime_root: &Path,
    exe_dir: Option<&Path>,
) -> Result<PythonLaunchPlan, String> {
    resolve_python_launch_internal(runtime_root, exe_dir).map(|resolved| resolved.plan)
}

/// Validates and selects the Python interpreter for `paths`.
pub fn resolve_python_launch(paths: &ResolvedPaths) -> Result<PythonLaunchPlan, String> {
    let exe_dir = crate::settings::current_exe_dir();
    resolve_python_launch_with_exe_dir(&paths.runtime_root, exe_dir.as_deref())
}

/// Inspects runtime completeness, write-protection status, and Python path validity without writes.
pub fn inspect_runtime_layout(paths: &ResolvedPaths) -> RuntimeLayoutStatus {
    let exe_dir = crate::settings::current_exe_dir();
    let runtime_protected =
        crate::settings::is_protected_path(&paths.runtime_root, &paths.data_root);
    let app_files_ok = required_app_files_available(&paths.runtime_root);
    let (_, mcp_exe) = venv_executables(&paths.runtime_root);
    match resolve_python_launch_with_exe_dir(&paths.runtime_root, exe_dir.as_deref()) {
        Ok(plan) => {
            let needs_legacy_mcp_exe = plan.mode == "venv" && plan.bundled_python_home.is_none();
            let installed = app_files_ok && (!needs_legacy_mcp_exe || mcp_exe.is_file());
            RuntimeLayoutStatus {
                runtime_installed: installed,
                runtime_protected,
                bundled_python_home: plan.bundled_python_home,
                python_executable: Some(plan.executable_path),
                python_path_valid: true,
                python_path_mode: plan.mode,
                python_path_detail: plan.detail,
            }
        }
        Err(err) => {
            let bundled_home = bundled_python_candidates(&paths.runtime_root, exe_dir.as_deref())
                .into_iter()
                .find(|p| p.is_dir());
            RuntimeLayoutStatus {
                runtime_installed: false,
                runtime_protected,
                bundled_python_home: bundled_home,
                python_executable: None,
                python_path_valid: false,
                python_path_mode: "invalid",
                python_path_detail: err,
            }
        }
    }
}

/// Checks whether all required local runtime files exist for the current platform.
pub(crate) fn runtime_files_available_with_exe_dir(
    runtime_root: &Path,
    exe_dir: Option<&Path>,
) -> bool {
    if !required_app_files_available(runtime_root) {
        return false;
    }
    let Ok(plan) = resolve_python_launch_with_exe_dir(runtime_root, exe_dir) else {
        return false;
    };
    if plan.mode == "venv" && plan.bundled_python_home.is_none() {
        let (_, mcp_exe) = venv_executables(runtime_root);
        return mcp_exe.is_file();
    }
    true
}

/// Checks whether all required local runtime files exist for the current platform.
pub fn runtime_files_available(runtime_root: &Path) -> bool {
    let exe_dir = crate::settings::current_exe_dir();
    runtime_files_available_with_exe_dir(runtime_root, exe_dir.as_deref())
}

pub fn venv_executables(runtime_root: &Path) -> (PathBuf, PathBuf) {
    if cfg!(windows) {
        (
            runtime_root
                .join(".venv")
                .join("Scripts")
                .join("python.exe"),
            runtime_root
                .join(".venv")
                .join("Scripts")
                .join("mcp-server.exe"),
        )
    } else {
        (
            runtime_root.join(".venv").join("bin").join("python"),
            runtime_root.join(".venv").join("bin").join("mcp-server"),
        )
    }
}

/// Builds the three fixed loopback subprocess specifications with strictly isolated secrets.
pub fn build_process_specifications(paths: &ResolvedPaths) -> Vec<RuntimeProcessSpec> {
    let runtime_root = &paths.runtime_root;
    let secrets = read_env_file_values(&paths.secret_file);

    let mut removed_env_names: Vec<String> = secrets.keys().cloned().collect();
    for fixed in [
        "ARK_API_KEY",
        "AUTH_KEY",
        "AUTH_API_KEY",
        "TOOL_SERVER_ENDPOINT",
        "PLANNER_ENDPOINT",
        "MCP_SERVER_ENDPOINT",
        "CONFIG_FILES",
        "FASTMCP_HOST",
        "FASTMCP_PORT",
        "SANDBOX__MCP_SERVER_ENDPOINT",
        "SANDBOX__TOOL_SERVER_ENDPOINT_FORMAT",
        "PYTHONHOME",
        "PYTHONPATH",
        "PYTHONNOUSERSITE",
        "PYTHONDONTWRITEBYTECODE",
        "PYTHONPYCACHEPREFIX",
    ] {
        if !removed_env_names
            .iter()
            .any(|name| name.eq_ignore_ascii_case(fixed))
        {
            removed_env_names.push(fixed.to_string());
        }
    }

    let exe_dir = crate::settings::current_exe_dir();
    let launch = resolve_python_launch_internal(runtime_root, exe_dir.as_deref()).ok();
    let embedded_pth = launch
        .as_ref()
        .is_some_and(|resolved| resolved.embedded_pth);
    let python_exe = launch
        .as_ref()
        .map(|resolved| resolved.plan.executable_path.clone())
        .unwrap_or_else(|| venv_executables(runtime_root).0);
    let launch_python_home = launch
        .as_ref()
        .and_then(|resolved| resolved.plan.python_home.clone());
    let launch_site_packages = launch
        .as_ref()
        .and_then(|resolved| resolved.plan.site_packages.clone());

    let mut tool_env = select_env(&secrets, &["AUTH_KEY"]);
    let tool_dir = runtime_root.join("tool_server");
    tool_env.insert(
        "CONFIG_FILES".to_string(),
        tool_dir.join("config.toml").to_string_lossy().into_owned(),
    );
    tool_env.insert(
        "LOG__FILENAME".to_string(),
        paths
            .logs_dir
            .join("tool_server.log")
            .to_string_lossy()
            .into_owned(),
    );

    let mut mcp_env = select_env(&secrets, &["AUTH_API_KEY"]);
    if !mcp_env.contains_key("AUTH_API_KEY")
        && let Some(auth_key) = effective_secret(&secrets, "AUTH_KEY")
    {
        mcp_env.insert("AUTH_API_KEY".to_string(), auth_key);
    }
    let mcp_dir = runtime_root.join("mcp_server");
    let mcp_src_dir = mcp_dir.join("src");
    mcp_env.insert("FASTMCP_HOST".to_string(), "127.0.0.1".to_string());
    mcp_env.insert("FASTMCP_PORT".to_string(), MCP_SERVER_PORT.to_string());
    if !embedded_pth {
        let mut mcp_python_paths = vec![mcp_src_dir.clone()];
        if let Some(sp) = launch_site_packages.as_ref()
            && !mcp_python_paths.iter().any(|p| p == sp)
        {
            mcp_python_paths.push(sp.clone());
        }
        let mcp_python_path = std::env::join_paths(&mcp_python_paths)
            .map(|os| os.to_string_lossy().into_owned())
            .unwrap_or_else(|_| mcp_src_dir.to_string_lossy().into_owned());
        mcp_env.insert("PYTHONPATH".to_string(), mcp_python_path);
    }
    mcp_env.insert(
        "TOOL_SERVER_ENDPOINT".to_string(),
        CANONICAL_TOOL_BASE_URL.to_string(),
    );
    mcp_env.insert(
        "PLANNER_ENDPOINT".to_string(),
        crate::constants::CANONICAL_PLANNER_BASE_URL.to_string(),
    );
    mcp_env.insert(
        "LOGGING__FILE".to_string(),
        paths
            .logs_dir
            .join("mcp_server.log")
            .to_string_lossy()
            .into_owned(),
    );

    let mut planner_env = select_env(&secrets, &["ARK_API_KEY"]);
    let planner_dir = runtime_root.join("planner");
    let planner_app_dir = planner_dir.join("src").join("planner");
    let planner_config_path = if paths.planner_override_config.is_file() {
        paths.planner_override_config.clone()
    } else {
        planner_dir.join("config.toml")
    };
    planner_env.insert(
        "CONFIG_FILES".to_string(),
        planner_config_path.to_string_lossy().into_owned(),
    );
    planner_env.insert(
        "SANDBOX__MCP_SERVER_ENDPOINT".to_string(),
        CANONICAL_MCP_SSE_URL.to_string(),
    );
    planner_env.insert(
        "SANDBOX__TOOL_SERVER_ENDPOINT_FORMAT".to_string(),
        CANONICAL_TOOL_BASE_URL.to_string(),
    );
    planner_env.insert(
        "LOG__FILENAME".to_string(),
        paths
            .logs_dir
            .join("planner.log")
            .to_string_lossy()
            .into_owned(),
    );

    // Avoid writing __pycache__ bytecode into protected/install runtime folders.
    tool_env.insert("PYTHONDONTWRITEBYTECODE".to_string(), "1".to_string());
    mcp_env.insert("PYTHONDONTWRITEBYTECODE".to_string(), "1".to_string());
    planner_env.insert("PYTHONDONTWRITEBYTECODE".to_string(), "1".to_string());
    if !embedded_pth && let Some(sp) = launch_site_packages.as_ref() {
        let sp_str = sp.to_string_lossy().into_owned();
        tool_env.insert("PYTHONPATH".to_string(), sp_str.clone());
        planner_env.insert("PYTHONPATH".to_string(), sp_str);
    }
    if let Some(home) = launch_python_home.as_ref() {
        let home_str = home.to_string_lossy().into_owned();
        for env_map in [&mut tool_env, &mut mcp_env, &mut planner_env] {
            env_map.insert("PYTHONHOME".to_string(), home_str.clone());
            env_map.insert("PYTHONNOUSERSITE".to_string(), "1".to_string());
        }
    }

    let tool_module_args = vec![
        "main:app".to_string(),
        "--host".to_string(),
        "127.0.0.1".to_string(),
        "--port".to_string(),
        TOOL_SERVER_PORT.to_string(),
    ];
    let mcp_module_args = vec!["--transport".to_string(), "sse".to_string()];
    let planner_module_args = vec![
        "app:app".to_string(),
        "--host".to_string(),
        "127.0.0.1".to_string(),
        "--port".to_string(),
        PLANNER_PORT.to_string(),
    ];
    let (tool_arguments, mcp_arguments, planner_arguments) = if embedded_pth {
        let canon_runtime = std::fs::canonicalize(runtime_root).ok();
        let source_dirs = |server_id: &str| {
            canon_runtime
                .as_deref()
                .and_then(|canon| {
                    validate_embedded_server_source_dirs(canon, runtime_root, server_id).ok()
                })
                .unwrap_or_default()
        };
        let sp = launch_site_packages.as_deref();
        (
            build_embedded_python_args("uvicorn", &source_dirs("tool"), sp, &tool_module_args),
            build_embedded_python_args(
                "mcp_server.main",
                &source_dirs("mcp"),
                sp,
                &mcp_module_args,
            ),
            build_embedded_python_args(
                "uvicorn",
                &source_dirs("planner"),
                sp,
                &planner_module_args,
            ),
        )
    } else {
        (
            [
                vec!["-m".to_string(), "uvicorn".to_string()],
                tool_module_args,
            ]
            .concat(),
            [
                vec!["-m".to_string(), "mcp_server.main".to_string()],
                mcp_module_args,
            ]
            .concat(),
            [
                vec!["-m".to_string(), "uvicorn".to_string()],
                planner_module_args,
            ]
            .concat(),
        )
    };

    vec![
        RuntimeProcessSpec {
            id: "tool".to_string(),
            executable_path: python_exe.clone(),
            required_source_path: tool_dir.join("main.py"),
            working_directory: tool_dir,
            arguments: tool_arguments,
            environment: tool_env,
            removed_env_names: removed_env_names.clone(),
            port: TOOL_SERVER_PORT,
        },
        RuntimeProcessSpec {
            id: "mcp".to_string(),
            executable_path: python_exe.clone(),
            required_source_path: mcp_src_dir.join("mcp_server").join("main.py"),
            working_directory: mcp_dir,
            arguments: mcp_arguments,
            environment: mcp_env,
            removed_env_names: removed_env_names.clone(),
            port: MCP_SERVER_PORT,
        },
        RuntimeProcessSpec {
            id: "planner".to_string(),
            executable_path: python_exe,
            required_source_path: planner_app_dir.join("app.py"),
            working_directory: planner_app_dir,
            arguments: planner_arguments,
            environment: planner_env,
            removed_env_names,
            port: PLANNER_PORT,
        },
    ]
}

fn effective_secret(secrets: &BTreeMap<String, String>, key: &str) -> Option<String> {
    if let Some(val) = secrets.get(key)
        && !val.trim().is_empty()
    {
        return Some(val.trim().to_string());
    }
    std::env::var(key)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn select_env(secrets: &BTreeMap<String, String>, keys: &[&str]) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for key in keys {
        if let Some(val) = effective_secret(secrets, key) {
            out.insert((*key).to_string(), val);
        }
    }
    out
}

fn spawn_spec(spec: &RuntimeProcessSpec) -> Result<Child, String> {
    let mut cmd = Command::new(&spec.executable_path);
    cmd.current_dir(&spec.working_directory)
        .args(&spec.arguments)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    for name in &spec.removed_env_names {
        cmd.env_remove(name);
    }
    // On case-sensitive environments, also strip any mixed-case variants inherited from parent.
    for (existing_key, _) in std::env::vars_os() {
        let existing_lossy = existing_key.to_string_lossy();
        if spec
            .removed_env_names
            .iter()
            .any(|name| name.eq_ignore_ascii_case(&existing_lossy))
        {
            cmd.env_remove(&existing_key);
        }
    }
    for (name, value) in &spec.environment {
        cmd.env(name, value);
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Place each managed child in its own process group for verified group termination.
        cmd.process_group(0);
    }

    cmd.spawn()
        .map_err(|err| format!("无法启动 {}：{err}", spec.id))
}

fn wait_for_owned_loopback_listener(
    identity: &OwnedProcessIdentity,
    cancel: &CancellationToken,
) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(18);
    while Instant::now() < deadline {
        if cancel.is_cancelled() {
            return Err("canceled".to_string());
        }
        let listeners = read_target_listeners()?;
        let matching: Vec<_> = listeners
            .iter()
            .filter(|l| l.port == identity.port)
            .collect();
        if matching.iter().any(|l| !l.is_loopback) {
            return Err(format!("{} 尝试监听非 loopback 地址。", identity.id));
        }
        for listener in matching.into_iter().filter(|l| l.is_loopback) {
            if listener.process_id == identity.process_id
                || is_descendant_of(listener.process_id, identity.process_id)
            {
                return Ok(());
            }
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    Err(format!(
        "{} 未在 127.0.0.1:{} 就绪。",
        identity.id, identity.port
    ))
}

fn stop_verified_legacy_runtime(
    paths: &ResolvedPaths,
    cancel: &CancellationToken,
) -> OperationResult {
    let Some(legacy) = load_legacy_state(&paths.legacy_state_file) else {
        return OperationResult::err(
            "没有可由 MyPowerTools 安全停止的豆包进程。",
            "未找到安全启动记录或可验证的旧运行时身份记录。",
        );
    };

    let wrapper_pids = match validate_legacy_runtime(&paths.runtime_root, &legacy) {
        Ok(pids) => pids,
        Err(detail) => {
            return OperationResult::err("旧豆包运行时身份验证失败，所有进程均保持运行。", detail);
        }
    };

    let mut errors = Vec::new();
    for pid in wrapper_pids.into_iter().rev() {
        if cancel.is_cancelled() {
            errors.push(format!("PID {pid}: 停止已取消。"));
            continue;
        }
        if let Err(err) = terminate_process_tree(pid) {
            errors.push(format!("PID {pid}: {err}"));
        } else if !wait_pid_exit(pid, Duration::from_secs(8)) {
            errors.push(format!("PID {pid}: 未在 8 秒内退出。"));
        }
    }

    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        if cancel.is_cancelled() {
            errors.push("停止已取消。".to_string());
            break;
        }
        match read_target_listeners() {
            Ok(listeners) if listeners.is_empty() => break,
            Ok(listeners) if Instant::now() >= deadline => {
                let text = listeners
                    .iter()
                    .map(|l| format!("{}:{}/PID {}", l.address, l.port, l.process_id))
                    .collect::<Vec<_>>()
                    .join(", ");
                errors.push(format!("固定端口仍被占用: {text}"));
                break;
            }
            Ok(_) => std::thread::sleep(Duration::from_millis(100)),
            Err(err) => {
                errors.push(err);
                break;
            }
        }
    }

    if !errors.is_empty() {
        return OperationResult::err("旧豆包运行时未完全停止。", errors.join("\n"));
    }

    let _ = std::fs::remove_file(&paths.legacy_state_file);
    OperationResult::ok(
        "已停止通过完整身份验证的旧豆包运行时。",
        "下一步将以 127.0.0.1 固定监听重新启动三个服务。",
    )
}

fn validate_legacy_runtime(
    runtime_root: &Path,
    state: &LegacyRuntimeState,
) -> Result<Vec<u32>, String> {
    let (python_exe, mcp_exe) = venv_executables(runtime_root);
    let mcp_exe_str = mcp_exe.to_string_lossy().into_owned();
    let specs = [
        (
            "tool",
            state.tool_port,
            state.tool_wrapper_pid,
            state.tool_server_pid,
            &python_exe,
            vec!["main.py".to_string()],
            vec!["main.py".to_string()],
        ),
        (
            "mcp",
            state.mcp_port,
            state.mcp_wrapper_pid,
            state.mcp_server_pid,
            &mcp_exe,
            vec!["--transport".to_string(), "sse".to_string()],
            vec![mcp_exe_str, "--transport".to_string(), "sse".to_string()],
        ),
        (
            "planner",
            state.planner_port,
            state.planner_wrapper_pid,
            state.planner_pid,
            &python_exe,
            vec![
                "-m".to_string(),
                "uvicorn".to_string(),
                "app:app".to_string(),
                "--host".to_string(),
                "0.0.0.0".to_string(),
                "--port".to_string(),
                "38189".to_string(),
            ],
            vec![
                "-m".to_string(),
                "uvicorn".to_string(),
                "app:app".to_string(),
                "--host".to_string(),
                "0.0.0.0".to_string(),
                "--port".to_string(),
                "38189".to_string(),
            ],
        ),
    ];

    let ports = [specs[0].1, specs[1].1, specs[2].1];
    let mut pids = std::collections::HashSet::new();
    for &(_, _, wrapper, server, _, _, _) in &specs {
        if wrapper == 0 || server == 0 {
            return Err("旧 PID 文件中的端口或进程编号不符合固定运行时拓扑。".to_string());
        }
        pids.insert(wrapper);
        pids.insert(server);
    }
    if ports != SERVICE_PORTS || pids.len() != 6 {
        return Err("旧 PID 文件中的端口或进程编号不符合固定运行时拓扑。".to_string());
    }

    let listeners = read_target_listeners()?;
    for (id, port, wrapper_pid, server_pid, wrapper_exe, wrapper_args, server_args) in specs {
        let port_listeners: Vec<_> = listeners.iter().filter(|l| l.port == port).collect();
        if port_listeners.len() != 1 || port_listeners[0].process_id != server_pid {
            return Err(format!("{id}: {port} 的监听进程与旧 PID 记录不一致。"));
        }
        let Some(wrapper) = query_process_snapshot(wrapper_pid) else {
            return Err(format!("{id}: 包装进程不存在或无法读取。"));
        };
        if !paths_match(&wrapper.executable_path, wrapper_exe)
            || !args_equal_ci(&wrapper.arguments, &wrapper_args)
        {
            return Err(format!("{id}: 包装进程的可执行文件或完整参数不匹配。"));
        }
        let Some(server) = query_process_snapshot(server_pid) else {
            return Err(format!("{id}: 监听进程不存在或无法读取。"));
        };
        if !args_equal_ci(&server.arguments, &server_args) {
            return Err(format!("{id}: 监听进程的完整参数不匹配。"));
        }
        if !is_descendant_of(server_pid, wrapper_pid) {
            return Err(format!("{id}: 监听进程不属于记录中的包装进程树。"));
        }
    }

    Ok(vec![
        state.tool_wrapper_pid,
        state.mcp_wrapper_pid,
        state.planner_wrapper_pid,
    ])
}

fn is_descendant_of(pid: u32, ancestor_pid: u32) -> bool {
    let mut visited = std::collections::HashSet::new();
    let mut current = pid;
    for _ in 0..8 {
        if current == 0 || !visited.insert(current) {
            return false;
        }
        if current == ancestor_pid {
            return true;
        }
        let Some(snapshot) = query_process_snapshot(current) else {
            return false;
        };
        current = snapshot.parent_process_id;
    }
    false
}

fn wait_child_exit(child: &mut Child, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        match child.try_wait() {
            Ok(Some(_)) => return true,
            Ok(None) => std::thread::sleep(Duration::from_millis(25)),
            Err(_) => return false,
        }
    }
    false
}

fn wait_pid_exit(pid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if !process_exists(pid) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    !process_exists(pid)
}

/// Parses a macOS `KERN_PROCARGS2` buffer into `(exec_path, argv)` without ever decoding
/// trailing environment variables (`envp`).
pub fn parse_kern_procargs2(block: &[u8]) -> Option<(String, Vec<String>)> {
    const MAX_ARGC: i32 = 65_536;
    if block.len() < core::mem::size_of::<i32>() {
        return None;
    }
    let argc = i32::from_ne_bytes([block[0], block[1], block[2], block[3]]);
    if argc <= 0 || argc > MAX_ARGC {
        return None;
    }

    let mut rest = &block[core::mem::size_of::<i32>()..];
    let path_end = rest.iter().position(|&b| b == 0)?;
    if path_end == 0 {
        return None;
    }
    let exec_path = std::str::from_utf8(&rest[..path_end]).ok()?.to_string();
    rest = &rest[path_end..];

    // Skip the NUL terminator(s) and alignment padding between exec_path and argv[0].
    let first_non_nul = rest.iter().position(|&b| b != 0)?;
    rest = &rest[first_non_nul..];

    let mut argv = Vec::with_capacity(argc as usize);
    for idx in 0..(argc as usize) {
        let end = rest.iter().position(|&b| b == 0)?;
        if idx == 0 && end == 0 {
            return None;
        }
        let arg = std::str::from_utf8(&rest[..end]).ok()?.to_string();
        argv.push(arg);
        rest = &rest[end + 1..];
    }

    Some((exec_path, argv))
}

/// Returns `true` iff a macOS `KERN_PROCARGS2` buffer's `argv[1..]` matches `expected` verbatim.
pub fn matches_kern_procargs2_arguments(block: &[u8], expected: &[String]) -> bool {
    let Some((_, argv)) = parse_kern_procargs2(block) else {
        return false;
    };
    argv.len() == expected.len() + 1 && argv[1..] == expected[..]
}

/// Parses an `lsof -nP -F pcn` endpoint string such as `127.0.0.1:38189`, `[::1]:38189`, or `*:38189`.
pub fn parse_lsof_endpoint(endpoint: &str) -> Option<(String, u16)> {
    let (host, port_str) = endpoint.rsplit_once(':')?;
    let port = port_str.parse::<u16>().ok()?;
    let normalized_host = match host {
        "*" => "0.0.0.0".to_string(),
        s if s.starts_with('[') && s.ends_with(']') => s[1..s.len() - 1].to_string(),
        s => s.to_string(),
    };
    if normalized_host.is_empty() {
        return None;
    }
    Some((normalized_host, port))
}

/// Parses `lsof -nP -iTCP:... -sTCP:LISTEN -F pcn` output filtered to the fixed Doubao ports.
pub fn parse_lsof_listeners(stdout: &str) -> Vec<TcpListenerState> {
    let mut listeners = Vec::new();
    let mut current_pid: Option<u32> = None;
    for line in stdout.lines() {
        if let Some(pid_text) = line.strip_prefix('p') {
            current_pid = pid_text.trim().parse::<u32>().ok();
        } else if let Some(name_text) = line.strip_prefix('n')
            && let Some(pid) = current_pid
            && let Some((addr, port)) = parse_lsof_endpoint(name_text.trim())
            && SERVICE_PORTS.contains(&port)
        {
            listeners.push(TcpListenerState::new(addr, port, pid));
        }
    }
    listeners.sort_by(|a, b| a.port.cmp(&b.port).then_with(|| a.address.cmp(&b.address)));
    listeners
}

fn args_equal_ci(actual_argv: &[String], expected: &[String]) -> bool {
    if actual_argv.len() != expected.len() + 1 {
        return false;
    }
    actual_argv[1..]
        .iter()
        .zip(expected.iter())
        .all(|(a, b)| a.eq_ignore_ascii_case(b))
}

fn paths_match(actual: &str, expected: &Path) -> bool {
    let actual_canon = std::fs::canonicalize(actual).unwrap_or_else(|_| PathBuf::from(actual));
    let expected_canon = std::fs::canonicalize(expected).unwrap_or_else(|_| expected.to_path_buf());
    #[cfg(windows)]
    {
        actual_canon
            .to_string_lossy()
            .eq_ignore_ascii_case(&expected_canon.to_string_lossy())
    }
    #[cfg(not(windows))]
    {
        actual_canon == expected_canon
    }
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
struct ZeroizingBytes(Vec<u8>);

impl Drop for ZeroizingBytes {
    fn drop(&mut self) {
        // SAFETY: Writing zero bytes to initialized u8 buffer before drop cannot violate invariants.
        unsafe {
            for byte in &mut self.0 {
                core::ptr::write_volatile(byte, 0);
            }
            core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
        }
    }
}

fn load_owned_state_strict(path: &Path) -> Result<Option<OwnedRuntimeState>, String> {
    if !path.exists() {
        return Ok(None);
    }
    let raw =
        std::fs::read_to_string(path).map_err(|err| format!("安全启动记录无法读取：{err}"))?;
    let parsed = serde_json::from_str::<OwnedRuntimeState>(&raw)
        .map_err(|err| format!("安全启动记录格式损坏：{err}"))?;
    Ok(Some(parsed))
}

fn save_owned_state(path: &Path, state: &OwnedRuntimeState) -> anyhow::Result<()> {
    let json = serde_json::to_string_pretty(state)?;
    crate::settings::write_text_atomic(path, &json, false)
}

fn persist_remaining_or_delete(path: &Path, remaining: Vec<OwnedProcessIdentity>) {
    if remaining.is_empty() {
        let _ = std::fs::remove_file(path);
    } else {
        let state = OwnedRuntimeState {
            version: 1,
            created_at_utc: chrono::Utc::now().to_rfc3339(),
            processes: remaining,
        };
        let _ = save_owned_state(path, &state);
    }
}

fn load_legacy_state(path: &Path) -> Option<LegacyRuntimeState> {
    let raw = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

#[cfg(windows)]
pub fn restrict_file_access(path: &Path) -> anyhow::Result<()> {
    windows_impl::restrict_file_access(path)
}

#[cfg(unix)]
pub fn restrict_file_access(path: &Path) -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let perms = std::fs::Permissions::from_mode(0o600);
    std::fs::set_permissions(path, perms)?;
    Ok(())
}

#[cfg(not(any(windows, unix)))]
pub fn restrict_file_access(_path: &Path) -> anyhow::Result<()> {
    Ok(())
}

#[cfg(windows)]
use windows_impl::{
    process_exists, query_process_snapshot, query_process_start_rfc3339, read_target_listeners,
    terminate_process_tree, validate_identity,
};

#[cfg(target_os = "macos")]
use macos_impl::{
    process_exists, query_process_snapshot, query_process_start_rfc3339, read_target_listeners,
    terminate_process_tree, validate_identity,
};

#[cfg(not(any(windows, target_os = "macos")))]
mod fallback_impl {
    use super::*;

    pub(super) fn read_target_listeners() -> Result<Vec<TcpListenerState>, String> {
        Err("当前平台无法使用 Windows TCP 所有者表或 macOS lsof 验证豆包服务监听地址。".to_string())
    }

    pub(super) fn query_process_snapshot(_pid: u32) -> Option<ProcessSnapshot> {
        None
    }

    pub(super) fn query_process_start_rfc3339(_pid: u32) -> Option<String> {
        None
    }

    pub(super) fn process_exists(_pid: u32) -> bool {
        false
    }

    pub(super) fn validate_identity(_identity: &OwnedProcessIdentity) -> IdentityValidation {
        IdentityValidation::Invalid("当前平台暂不支持进程身份验证。".to_string())
    }

    pub(super) fn terminate_process_tree(_pid: u32) -> Result<(), String> {
        Err("当前平台暂不支持受控进程树终止。".to_string())
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
use fallback_impl::{
    process_exists, query_process_snapshot, query_process_start_rfc3339, read_target_listeners,
    terminate_process_tree, validate_identity,
};

#[cfg(windows)]
mod windows_impl {
    use super::*;
    use std::ffi::OsStr;
    use std::net::{Ipv4Addr, Ipv6Addr};
    use std::os::windows::ffi::OsStrExt;
    use std::ptr;

    type Handle = *mut core::ffi::c_void;

    const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
    const ERROR_SUCCESS: u32 = 0;
    const AF_INET: i32 = 2;
    const AF_INET6: i32 = 23;
    const TCP_TABLE_OWNER_PID_LISTENER: i32 = 3;
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const PROCESS_TERMINATE: u32 = 0x0001;
    const PROCESS_BASIC_INFORMATION_CLASS: i32 = 0;
    const PROCESS_COMMAND_LINE_INFORMATION_CLASS: i32 = 60;
    const STATUS_INFO_LENGTH_MISMATCH: i32 = 0xC000_0004u32 as i32;
    const STILL_ACTIVE: u32 = 259;
    const TH32CS_SNAPPROCESS: u32 = 0x0000_0002;
    const INVALID_HANDLE_VALUE: Handle = -1isize as Handle;
    const TOKEN_QUERY: u32 = 0x0008;
    const TOKEN_USER_CLASS: i32 = 1;
    const SDDL_REVISION_1: u32 = 1;
    const SE_FILE_OBJECT: i32 = 1;
    const DACL_SECURITY_INFORMATION: u32 = 0x0000_0004;
    const PROTECTED_DACL_SECURITY_INFORMATION: u32 = 0x8000_0000;
    const FILETIME_UNIX_EPOCH_TICKS: u64 = 116_444_736_000_000_000;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct MibTcpRowOwnerPid {
        state: u32,
        local_addr: u32,
        local_port: u32,
        remote_addr: u32,
        remote_port: u32,
        owning_pid: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct MibTcp6RowOwnerPid {
        local_addr: [u8; 16],
        local_scope_id: u32,
        local_port: u32,
        remote_addr: [u8; 16],
        remote_scope_id: u32,
        remote_port: u32,
        state: u32,
        owning_pid: u32,
    }

    #[repr(C)]
    struct UnicodeString {
        length: u16,
        maximum_length: u16,
        buffer: *mut u16,
    }

    #[repr(C)]
    struct ProcessBasicInformationNative {
        reserved1: *mut core::ffi::c_void,
        peb_base_address: *mut core::ffi::c_void,
        reserved2_0: *mut core::ffi::c_void,
        reserved2_1: *mut core::ffi::c_void,
        unique_process_id: usize,
        inherited_from_unique_process_id: usize,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct FileTime {
        low: u32,
        high: u32,
    }

    #[repr(C)]
    struct ProcessEntry32W {
        dw_size: u32,
        cnt_usage: u32,
        th32_process_id: u32,
        th32_default_heap_id: usize,
        th32_module_id: u32,
        cnt_threads: u32,
        th32_parent_process_id: u32,
        pc_pri_class_base: i32,
        dw_flags: u32,
        sz_exe_file: [u16; 260],
    }

    #[repr(C)]
    struct SidAndAttributes {
        sid: *mut core::ffi::c_void,
        attributes: u32,
    }

    #[repr(C)]
    struct TokenUser {
        user: SidAndAttributes,
    }

    #[link(name = "iphlpapi")]
    unsafe extern "system" {
        fn GetExtendedTcpTable(
            tcp_table: *mut core::ffi::c_void,
            size: *mut u32,
            order: i32,
            address_family: i32,
            table_class: i32,
            reserved: u32,
        ) -> u32;
    }

    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn NtQueryInformationProcess(
            process_handle: Handle,
            process_info_class: i32,
            process_info: *mut core::ffi::c_void,
            process_info_len: u32,
            return_len: *mut u32,
        ) -> i32;
    }

    #[link(name = "shell32")]
    unsafe extern "system" {
        fn CommandLineToArgvW(cmd_line: *const u16, num_args: *mut i32) -> *mut *mut u16;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> Handle;
        fn CloseHandle(handle: Handle) -> i32;
        fn LocalFree(mem: *mut core::ffi::c_void) -> *mut core::ffi::c_void;
        fn QueryFullProcessImageNameW(
            process: Handle,
            flags: u32,
            exe_name: *mut u16,
            size: *mut u32,
        ) -> i32;
        fn GetProcessTimes(
            process: Handle,
            creation: *mut FileTime,
            exit: *mut FileTime,
            kernel: *mut FileTime,
            user: *mut FileTime,
        ) -> i32;
        fn GetExitCodeProcess(process: Handle, exit_code: *mut u32) -> i32;
        fn TerminateProcess(process: Handle, exit_code: u32) -> i32;
        fn CreateToolhelp32Snapshot(flags: u32, pid: u32) -> Handle;
        fn Process32FirstW(snapshot: Handle, entry: *mut ProcessEntry32W) -> i32;
        fn Process32NextW(snapshot: Handle, entry: *mut ProcessEntry32W) -> i32;
        fn GetCurrentProcess() -> Handle;
    }

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn OpenProcessToken(process: Handle, access: u32, token: *mut Handle) -> i32;
        fn GetTokenInformation(
            token: Handle,
            info_class: i32,
            info: *mut core::ffi::c_void,
            info_len: u32,
            return_len: *mut u32,
        ) -> i32;
        fn ConvertSidToStringSidW(sid: *mut core::ffi::c_void, string_sid: *mut *mut u16) -> i32;
        fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl: *const u16,
            revision: u32,
            sd: *mut *mut core::ffi::c_void,
            sd_size: *mut u32,
        ) -> i32;
        fn GetSecurityDescriptorDacl(
            sd: *mut core::ffi::c_void,
            dacl_present: *mut i32,
            dacl: *mut *mut core::ffi::c_void,
            dacl_defaulted: *mut i32,
        ) -> i32;
        fn SetNamedSecurityInfoW(
            object_name: *mut u16,
            object_type: i32,
            security_info: u32,
            owner: *mut core::ffi::c_void,
            group: *mut core::ffi::c_void,
            dacl: *mut core::ffi::c_void,
            sacl: *mut core::ffi::c_void,
        ) -> u32;
    }

    struct HandleGuard(Handle);
    impl Drop for HandleGuard {
        fn drop(&mut self) {
            if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
                unsafe {
                    CloseHandle(self.0);
                }
            }
        }
    }

    struct LocalMemGuard(*mut core::ffi::c_void);
    impl Drop for LocalMemGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    LocalFree(self.0);
                }
            }
        }
    }

    fn to_wide(value: &str) -> Vec<u16> {
        OsStr::new(value)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    fn decode_port(raw_port: u32) -> u16 {
        u16::from_be((raw_port & 0xffff) as u16)
    }

    pub(super) fn read_target_listeners() -> Result<Vec<TcpListenerState>, String> {
        let mut listeners = Vec::new();
        for row in read_table::<MibTcpRowOwnerPid>(AF_INET)? {
            let port = decode_port(row.local_port);
            if SERVICE_PORTS.contains(&port) {
                let ip = Ipv4Addr::from(row.local_addr.to_ne_bytes());
                listeners.push(TcpListenerState::new(ip.to_string(), port, row.owning_pid));
            }
        }
        for row in read_table::<MibTcp6RowOwnerPid>(AF_INET6)? {
            let port = decode_port(row.local_port);
            if SERVICE_PORTS.contains(&port) {
                let ip = Ipv6Addr::from(row.local_addr);
                listeners.push(TcpListenerState::new(ip.to_string(), port, row.owning_pid));
            }
        }
        listeners.sort_by(|a, b| a.port.cmp(&b.port).then_with(|| a.address.cmp(&b.address)));
        Ok(listeners)
    }

    fn read_table<T: Copy>(address_family: i32) -> Result<Vec<T>, String> {
        let mut size = 0u32;
        let first = unsafe {
            GetExtendedTcpTable(
                ptr::null_mut(),
                &mut size,
                0,
                address_family,
                TCP_TABLE_OWNER_PID_LISTENER,
                0,
            )
        };
        if first != ERROR_INSUFFICIENT_BUFFER || size < 4 {
            return Err(format!(
                "监听地址验证失败：GetExtendedTcpTable 返回 {first}。"
            ));
        }
        let mut buf = vec![0u8; size as usize];
        let result = unsafe {
            GetExtendedTcpTable(
                buf.as_mut_ptr().cast(),
                &mut size,
                0,
                address_family,
                TCP_TABLE_OWNER_PID_LISTENER,
                0,
            )
        };
        if result != ERROR_SUCCESS {
            return Err(format!(
                "监听地址验证失败：GetExtendedTcpTable 返回 {result}。"
            ));
        }
        let count = u32::from_ne_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
        let row_size = core::mem::size_of::<T>();
        let available = buf.len().saturating_sub(4);
        if count.saturating_mul(row_size) > available {
            return Err("监听地址验证失败：TCP 表长度越界。".to_string());
        }
        let mut out = Vec::with_capacity(count);
        for idx in 0..count {
            let offset = 4 + idx * row_size;
            let row = unsafe { ptr::read_unaligned(buf.as_ptr().add(offset).cast::<T>()) };
            out.push(row);
        }
        Ok(out)
    }

    fn open_query(pid: u32) -> Option<HandleGuard> {
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if handle.is_null() {
            None
        } else {
            Some(HandleGuard(handle))
        }
    }

    fn query_image_path(handle: Handle) -> Option<String> {
        let mut buf = vec![0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = unsafe { QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut len) };
        if ok == 0 || len == 0 {
            return None;
        }
        Some(String::from_utf16_lossy(&buf[..len as usize]))
    }

    fn query_creation_unix_ms(handle: Handle) -> Option<i64> {
        let mut creation = FileTime::default();
        let mut exit = FileTime::default();
        let mut kernel = FileTime::default();
        let mut user = FileTime::default();
        let ok =
            unsafe { GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user) };
        if ok == 0 {
            return None;
        }
        let ticks = (u64::from(creation.high) << 32) | u64::from(creation.low);
        let unix_ticks = ticks.checked_sub(FILETIME_UNIX_EPOCH_TICKS)?;
        Some((unix_ticks / 10_000) as i64)
    }

    fn query_command_line(handle: Handle) -> Result<String, String> {
        let mut required = 0u32;
        let status = unsafe {
            NtQueryInformationProcess(
                handle,
                PROCESS_COMMAND_LINE_INFORMATION_CLASS,
                ptr::null_mut(),
                0,
                &mut required,
            )
        };
        if status != STATUS_INFO_LENGTH_MISMATCH
            || (required as usize) <= core::mem::size_of::<UnicodeString>()
        {
            return Err(format!(
                "NtQueryInformationProcess 失败：0x{:08X}",
                status as u32
            ));
        }
        let mut buf = vec![0u8; required as usize];
        let status = unsafe {
            NtQueryInformationProcess(
                handle,
                PROCESS_COMMAND_LINE_INFORMATION_CLASS,
                buf.as_mut_ptr().cast(),
                required,
                &mut required,
            )
        };
        if status != 0 {
            return Err(format!(
                "NtQueryInformationProcess 失败：0x{:08X}",
                status as u32
            ));
        }
        let unicode = unsafe { ptr::read_unaligned(buf.as_ptr().cast::<UnicodeString>()) };
        if unicode.buffer.is_null() || unicode.length == 0 {
            return Ok(String::new());
        }
        let buf_start = buf.as_ptr() as usize;
        let buf_end = buf_start + buf.len();
        let str_start = unicode.buffer as usize;
        let str_end = str_start.saturating_add(unicode.length as usize);
        if str_start < buf_start || str_end > buf_end || unicode.length % 2 != 0 {
            return Err("NtQueryInformationProcess 返回越界命令行缓冲区。".to_string());
        }
        let chars = (unicode.length / 2) as usize;
        let slice = unsafe { core::slice::from_raw_parts(unicode.buffer, chars) };
        Ok(String::from_utf16_lossy(slice))
    }

    fn parse_command_line_args(cmd_line: &str) -> Result<Vec<String>, String> {
        let wide = to_wide(cmd_line);
        let mut count = 0i32;
        let argv = unsafe { CommandLineToArgvW(wide.as_ptr(), &mut count) };
        if argv.is_null() || count <= 0 {
            return Err("无法解析进程完整命令行。".to_string());
        }
        let _guard = LocalMemGuard(argv.cast());
        let mut out = Vec::with_capacity(count as usize);
        for idx in 0..count as usize {
            let ptr_arg = unsafe { *argv.add(idx) };
            if ptr_arg.is_null() {
                out.push(String::new());
                continue;
            }
            let mut len = 0usize;
            while unsafe { *ptr_arg.add(len) } != 0 {
                len += 1;
            }
            let slice = unsafe { core::slice::from_raw_parts(ptr_arg, len) };
            out.push(String::from_utf16_lossy(slice));
        }
        Ok(out)
    }

    pub(super) fn query_process_snapshot(pid: u32) -> Option<ProcessSnapshot> {
        let handle = open_query(pid)?;
        let mut code = 0u32;
        if unsafe { GetExitCodeProcess(handle.0, &mut code) } == 0 || code != STILL_ACTIVE {
            return None;
        }
        let mut info = ProcessBasicInformationNative {
            reserved1: ptr::null_mut(),
            peb_base_address: ptr::null_mut(),
            reserved2_0: ptr::null_mut(),
            reserved2_1: ptr::null_mut(),
            unique_process_id: 0,
            inherited_from_unique_process_id: 0,
        };
        let mut ret = 0u32;
        let status = unsafe {
            NtQueryInformationProcess(
                handle.0,
                PROCESS_BASIC_INFORMATION_CLASS,
                (&mut info as *mut ProcessBasicInformationNative).cast(),
                core::mem::size_of::<ProcessBasicInformationNative>() as u32,
                &mut ret,
            )
        };
        if status != 0 {
            return None;
        }
        let executable_path = query_image_path(handle.0)?;
        let command_line = query_command_line(handle.0).ok()?;
        let arguments = parse_command_line_args(&command_line).ok()?;
        Some(ProcessSnapshot {
            process_id: pid,
            parent_process_id: info.inherited_from_unique_process_id as u32,
            executable_path,
            arguments,
        })
    }

    pub(super) fn query_process_start_rfc3339(pid: u32) -> Option<String> {
        let handle = open_query(pid)?;
        let ms = query_creation_unix_ms(handle.0)?;
        chrono::DateTime::from_timestamp_millis(ms).map(|dt| dt.to_rfc3339())
    }

    pub(super) fn process_exists(pid: u32) -> bool {
        let Some(handle) = open_query(pid) else {
            return false;
        };
        let mut code = 0u32;
        unsafe { GetExitCodeProcess(handle.0, &mut code) != 0 && code == STILL_ACTIVE }
    }

    pub(super) fn validate_identity(identity: &OwnedProcessIdentity) -> IdentityValidation {
        let Some(handle) = open_query(identity.process_id) else {
            return IdentityValidation::Exited;
        };
        let mut code = 0u32;
        if unsafe { GetExitCodeProcess(handle.0, &mut code) } == 0 || code != STILL_ACTIVE {
            return IdentityValidation::Exited;
        }

        let mut actual_image = None;
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if let Some(image) = query_image_path(handle.0) {
                actual_image = Some(image);
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        let Some(actual_image) = actual_image else {
            return IdentityValidation::Invalid("无法读取进程的可执行文件路径。".to_string());
        };
        let expected_path = std::fs::canonicalize(&identity.executable_path)
            .unwrap_or_else(|_| PathBuf::from(&identity.executable_path))
            .to_string_lossy()
            .into_owned();
        let actual_path = std::fs::canonicalize(&actual_image)
            .unwrap_or_else(|_| PathBuf::from(&actual_image))
            .to_string_lossy()
            .into_owned();
        if !actual_path.eq_ignore_ascii_case(&expected_path) {
            return IdentityValidation::Invalid("可执行文件路径与启动记录不一致。".to_string());
        }

        let Some(actual_ms) = query_creation_unix_ms(handle.0) else {
            return IdentityValidation::Invalid("无法验证进程启动时间。".to_string());
        };
        let Ok(expected_dt) = chrono::DateTime::parse_from_rfc3339(&identity.started_at_utc) else {
            return IdentityValidation::Invalid("启动时间记录格式无效。".to_string());
        };
        if (actual_ms - expected_dt.timestamp_millis()).abs() > 100 {
            return IdentityValidation::Invalid("进程启动时间与身份记录不一致。".to_string());
        }

        let cmd_line = match query_command_line(handle.0) {
            Ok(line) if !line.trim().is_empty() => line,
            _ => return IdentityValidation::Invalid("无法读取进程命令行身份。".to_string()),
        };
        let actual_args = match parse_command_line_args(&cmd_line) {
            Ok(args) if !args.is_empty() => args,
            Ok(_) => {
                return IdentityValidation::Invalid("无法解析进程完整命令行。".to_string());
            }
            Err(err) => return IdentityValidation::Invalid(err),
        };
        if actual_args[1..] != identity.command_arguments[..] {
            return IdentityValidation::Invalid(
                "进程完整参数序列与安全启动记录不一致。".to_string(),
            );
        }
        IdentityValidation::Valid
    }

    pub(super) fn terminate_process_tree(root_pid: u32) -> Result<(), String> {
        let mut to_kill = Vec::new();
        collect_descendants(root_pid, &mut to_kill);
        to_kill.reverse();
        to_kill.push(root_pid);

        let mut errors = Vec::new();
        for pid in to_kill {
            let handle = unsafe { OpenProcess(PROCESS_TERMINATE, 0, pid) };
            if handle.is_null() {
                if process_exists(pid) {
                    errors.push(format!("无法打开 PID {pid} 以终止进程。"));
                }
                continue;
            }
            let _guard = HandleGuard(handle);
            let ok = unsafe { TerminateProcess(handle, 1) };
            if ok == 0 && process_exists(pid) {
                errors.push(format!("TerminateProcess 未能终止 PID {pid}。"));
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }

    fn collect_descendants(root_pid: u32, out: &mut Vec<u32>) {
        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
        if snapshot == INVALID_HANDLE_VALUE {
            return;
        }
        let _guard = HandleGuard(snapshot);
        let mut edges = Vec::<(u32, u32)>::new();
        let mut entry = ProcessEntry32W {
            dw_size: core::mem::size_of::<ProcessEntry32W>() as u32,
            cnt_usage: 0,
            th32_process_id: 0,
            th32_default_heap_id: 0,
            th32_module_id: 0,
            cnt_threads: 0,
            th32_parent_process_id: 0,
            pc_pri_class_base: 0,
            dw_flags: 0,
            sz_exe_file: [0; 260],
        };
        let mut ok = unsafe { Process32FirstW(snapshot, &mut entry) };
        while ok != 0 {
            edges.push((entry.th32_process_id, entry.th32_parent_process_id));
            ok = unsafe { Process32NextW(snapshot, &mut entry) };
        }

        let mut frontier = vec![root_pid];
        let mut seen = std::collections::HashSet::new();
        seen.insert(root_pid);
        for _ in 0..8 {
            let mut next = Vec::new();
            for &(pid, parent) in &edges {
                if frontier.contains(&parent) && seen.insert(pid) {
                    out.push(pid);
                    next.push(pid);
                }
            }
            if next.is_empty() {
                break;
            }
            frontier = next;
        }
    }

    pub(super) fn restrict_file_access(path: &Path) -> anyhow::Result<()> {
        let mut token = ptr::null_mut();
        let opened = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) };
        if opened == 0 || token.is_null() {
            anyhow::bail!("无法打开当前进程令牌以设置私有文件权限。");
        }
        let _token_guard = HandleGuard(token);

        let mut needed = 0u32;
        unsafe { GetTokenInformation(token, TOKEN_USER_CLASS, ptr::null_mut(), 0, &mut needed) };
        if needed == 0 {
            anyhow::bail!("无法读取当前 Windows 用户 SID 长度。");
        }
        let mut buf = vec![0u8; needed as usize];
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
            anyhow::bail!("无法读取当前 Windows 用户 SID。");
        }
        let user = unsafe { &*buf.as_ptr().cast::<TokenUser>() };
        let mut sid_str_ptr = ptr::null_mut();
        if unsafe { ConvertSidToStringSidW(user.user.sid, &mut sid_str_ptr) } == 0
            || sid_str_ptr.is_null()
        {
            anyhow::bail!("无法格式化当前 Windows 用户 SID。");
        }
        let _sid_guard = LocalMemGuard(sid_str_ptr.cast());
        let mut sid_len = 0usize;
        while unsafe { *sid_str_ptr.add(sid_len) } != 0 {
            sid_len += 1;
        }
        let user_sid =
            String::from_utf16_lossy(unsafe { core::slice::from_raw_parts(sid_str_ptr, sid_len) });

        // Protected DACL: no inheritance, Full Access only for current user and LocalSystem.
        let sddl = format!("D:P(A;;FA;;;{user_sid})(A;;FA;;;SY)");
        let sddl_w = to_wide(&sddl);
        let mut sd = ptr::null_mut();
        let mut sd_size = 0u32;
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl_w.as_ptr(),
                SDDL_REVISION_1,
                &mut sd,
                &mut sd_size,
            )
        } == 0
            || sd.is_null()
        {
            anyhow::bail!("无法构造受保护的 Windows ACL。");
        }
        let _sd_guard = LocalMemGuard(sd);

        let mut dacl_present = 0i32;
        let mut dacl_defaulted = 0i32;
        let mut dacl = ptr::null_mut();
        if unsafe {
            GetSecurityDescriptorDacl(sd, &mut dacl_present, &mut dacl, &mut dacl_defaulted)
        } == 0
            || dacl_present == 0
        {
            anyhow::bail!("无法提取受保护的 DACL。");
        }

        let mut path_w = to_wide(&path.to_string_lossy());
        let err = unsafe {
            SetNamedSecurityInfoW(
                path_w.as_mut_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                ptr::null_mut(),
                ptr::null_mut(),
                dacl,
                ptr::null_mut(),
            )
        };
        if err != ERROR_SUCCESS {
            anyhow::bail!("设置密钥文件 ACL 失败（Win32 错误 {err}）。");
        }
        Ok(())
    }
}

#[cfg(target_os = "macos")]
mod macos_impl {
    use super::*;
    use std::ptr;

    const CTL_KERN: i32 = 1;
    const KERN_ARGMAX: i32 = 8;
    const KERN_PROCARGS2: i32 = 49;
    const MAX_ARG_CAPACITY: usize = 16 * 1024 * 1024;
    const PROC_PIDTBSDINFO: i32 = 3;
    const PROC_PIDPATHINFO_MAXSIZE: usize = 4096;
    const SZOMB: u32 = 5;
    const SIGTERM: i32 = 15;
    const SIGKILL: i32 = 9;
    const ESRCH: i32 = 3;
    const EPERM: i32 = 1;

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    #[allow(dead_code)]
    struct ProcBsdInfo {
        pbi_flags: u32,
        pbi_status: u32,
        pbi_xstatus: u32,
        pbi_pid: u32,
        pbi_ppid: u32,
        pbi_uid: u32,
        pbi_gid: u32,
        pbi_ruid: u32,
        pbi_rgid: u32,
        pbi_svuid: u32,
        pbi_svgid: u32,
        rfu_1: u32,
        pbi_comm: [u8; 16],
        pbi_name: [u8; 32],
        pbi_nfiles: u32,
        pbi_pgid: u32,
        pbi_pjobc: u32,
        e_tdev: u32,
        e_tpgid: u32,
        pbi_nice: i32,
        pbi_start_tvsec: u64,
        pbi_start_tvusec: u64,
    }

    const _: () = assert!(core::mem::size_of::<ProcBsdInfo>() == 136);

    #[link(name = "proc")]
    unsafe extern "C" {
        fn proc_listallpids(buffer: *mut core::ffi::c_void, buffersize: i32) -> i32;
        fn proc_pidinfo(
            pid: i32,
            flavor: i32,
            arg: u64,
            buffer: *mut core::ffi::c_void,
            buffersize: i32,
        ) -> i32;
        fn proc_pidpath(pid: i32, buffer: *mut core::ffi::c_void, buffersize: u32) -> i32;
    }

    unsafe extern "C" {
        fn sysctl(
            name: *mut i32,
            namelen: u32,
            oldp: *mut core::ffi::c_void,
            oldlenp: *mut usize,
            newp: *mut core::ffi::c_void,
            newlen: usize,
        ) -> i32;
        fn kill(pid: i32, sig: i32) -> i32;
        fn getuid() -> u32;
        fn getpid() -> i32;
        fn getpgrp() -> i32;
        fn __error() -> *mut i32;
    }

    fn last_errno() -> i32 {
        unsafe { *__error() }
    }

    fn query_bsd_info(pid: u32) -> Option<ProcBsdInfo> {
        let pid_i32 = i32::try_from(pid).ok()?;
        if pid_i32 <= 0 {
            return None;
        }
        let mut info = ProcBsdInfo::default();
        let expected = core::mem::size_of::<ProcBsdInfo>() as i32;
        let written = unsafe {
            proc_pidinfo(
                pid_i32,
                PROC_PIDTBSDINFO,
                0,
                (&mut info as *mut ProcBsdInfo).cast(),
                expected,
            )
        };
        if written != expected || info.pbi_status == SZOMB {
            return None;
        }
        Some(info)
    }

    fn query_pid_path(pid: u32) -> Option<String> {
        let pid_i32 = i32::try_from(pid).ok()?;
        if pid_i32 <= 0 {
            return None;
        }
        let mut buf = vec![0u8; PROC_PIDPATHINFO_MAXSIZE];
        let len = unsafe { proc_pidpath(pid_i32, buf.as_mut_ptr().cast(), buf.len() as u32) };
        if len <= 0 {
            return None;
        }
        let valid = &buf[..(len as usize).min(buf.len())];
        std::str::from_utf8(valid).ok().map(ToString::to_string)
    }

    /// Reads `(exec_path, argv)` directly from XNU via `sysctl(CTL_KERN, KERN_PROCARGS2)`.
    /// The buffer is unconditionally zeroized on drop so trailing `envp` secrets never persist.
    fn query_proc_args(pid: u32) -> Option<(String, Vec<String>)> {
        let pid_i32 = i32::try_from(pid).ok()?;
        if pid_i32 <= 0 {
            return None;
        }
        let mut mib = [CTL_KERN, KERN_ARGMAX, pid_i32];
        let mut capacity: i32 = 0;
        let mut size = core::mem::size_of::<i32>();
        let rc = unsafe {
            sysctl(
                mib.as_mut_ptr(),
                2,
                (&mut capacity as *mut i32).cast(),
                &mut size,
                ptr::null_mut(),
                0,
            )
        };
        if rc != 0
            || size != core::mem::size_of::<i32>()
            || capacity <= 0
            || (capacity as usize) > MAX_ARG_CAPACITY
        {
            return None;
        }

        mib[1] = KERN_PROCARGS2;
        let mut buffer = ZeroizingBytes(vec![0u8; capacity as usize]);
        let mut buf_len = buffer.0.len();
        let rc = unsafe {
            sysctl(
                mib.as_mut_ptr(),
                3,
                buffer.0.as_mut_ptr().cast(),
                &mut buf_len,
                ptr::null_mut(),
                0,
            )
        };
        if rc != 0 || buf_len > buffer.0.len() {
            return None;
        }
        parse_kern_procargs2(&buffer.0[..buf_len])
    }

    fn start_time_millis(info: &ProcBsdInfo) -> Option<i64> {
        i64::try_from(info.pbi_start_tvsec)
            .ok()?
            .checked_mul(1000)?
            .checked_add(i64::try_from(info.pbi_start_tvusec / 1000).ok()?)
    }

    pub(super) fn read_target_listeners() -> Result<Vec<TcpListenerState>, String> {
        let port_spec = SERVICE_PORTS
            .iter()
            .map(|p| p.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let output = Command::new("/usr/sbin/lsof")
            .args([
                "-nP",
                &format!("-iTCP:{port_spec}"),
                "-sTCP:LISTEN",
                "-F",
                "pcn",
            ])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .map_err(|err| format!("监听地址验证失败：无法运行 lsof ({err})。"))?;

        // lsof exits with status 1 when no matching listeners exist.
        if !output.status.success() && output.status.code() != Some(1) {
            return Err(format!("监听地址验证失败：lsof 退出码 {}。", output.status));
        }

        Ok(parse_lsof_listeners(&String::from_utf8_lossy(
            &output.stdout,
        )))
    }

    pub(super) fn query_process_snapshot(pid: u32) -> Option<ProcessSnapshot> {
        let info = query_bsd_info(pid)?;
        let (procargs_exe, arguments) = query_proc_args(pid)?;
        let executable_path = query_pid_path(pid).unwrap_or(procargs_exe);
        Some(ProcessSnapshot {
            process_id: pid,
            parent_process_id: info.pbi_ppid,
            executable_path,
            arguments,
        })
    }

    pub(super) fn query_process_start_rfc3339(pid: u32) -> Option<String> {
        let info = query_bsd_info(pid)?;
        let ms = start_time_millis(&info)?;
        chrono::DateTime::from_timestamp_millis(ms).map(|dt| dt.to_rfc3339())
    }

    pub(super) fn process_exists(pid: u32) -> bool {
        let Ok(pid_i32) = i32::try_from(pid) else {
            return false;
        };
        if pid_i32 <= 0 {
            return false;
        }
        if let Some(info) = query_bsd_info(pid) {
            return info.pbi_status != SZOMB;
        }
        let rc = unsafe { kill(pid_i32, 0) };
        if rc == 0 {
            // Confirm it is not a zombie if proc_pidinfo failed transiently.
            return query_bsd_info(pid).is_none_or(|info| info.pbi_status != SZOMB);
        }
        last_errno() == EPERM
    }

    pub(super) fn validate_identity(identity: &OwnedProcessIdentity) -> IdentityValidation {
        let Some(info) = query_bsd_info(identity.process_id) else {
            return if process_exists(identity.process_id) {
                IdentityValidation::Invalid("无法读取目标进程 BSD 身份信息。".to_string())
            } else {
                IdentityValidation::Exited
            };
        };
        let current_uid = unsafe { getuid() };
        if info.pbi_uid != current_uid {
            return IdentityValidation::Invalid("进程所属用户与当前用户不一致。".to_string());
        }

        let Some(actual_ms) = start_time_millis(&info) else {
            return IdentityValidation::Invalid("无法验证进程启动时间。".to_string());
        };
        let Ok(expected_dt) = chrono::DateTime::parse_from_rfc3339(&identity.started_at_utc) else {
            return IdentityValidation::Invalid("启动时间记录格式无效。".to_string());
        };
        if (actual_ms - expected_dt.timestamp_millis()).abs() > 100 {
            return IdentityValidation::Invalid("进程启动时间与身份记录不一致。".to_string());
        }

        let Some((procargs_exe, actual_args)) = query_proc_args(identity.process_id) else {
            return IdentityValidation::Invalid(
                "无法通过 KERN_PROCARGS2 读取进程参数向量。".to_string(),
            );
        };
        let actual_exe = query_pid_path(identity.process_id).unwrap_or(procargs_exe);
        if !paths_match(&actual_exe, Path::new(&identity.executable_path)) {
            return IdentityValidation::Invalid("可执行文件路径与启动记录不一致。".to_string());
        }
        if actual_args.len() != identity.command_arguments.len() + 1
            || actual_args[1..] != identity.command_arguments[..]
        {
            return IdentityValidation::Invalid(
                "进程完整参数序列与安全启动记录不一致。".to_string(),
            );
        }
        IdentityValidation::Valid
    }

    fn send_signal(target: i32, sig: i32) -> Result<(), String> {
        let rc = unsafe { kill(target, sig) };
        if rc == 0 {
            return Ok(());
        }
        let err = last_errno();
        if err == ESRCH {
            Ok(())
        } else {
            Err(format!("kill({target}, {sig}) 失败（errno={err}）。"))
        }
    }

    fn collect_descendants(root_pid: u32) -> Vec<u32> {
        let estimated = unsafe { proc_listallpids(ptr::null_mut(), 0) };
        if estimated <= 0 {
            return Vec::new();
        }
        let mut pids = vec![0i32; (estimated as usize).saturating_add(64)];
        let Ok(byte_cap) = i32::try_from(pids.len().saturating_mul(core::mem::size_of::<i32>()))
        else {
            return Vec::new();
        };
        let actual = unsafe { proc_listallpids(pids.as_mut_ptr().cast(), byte_cap) };
        if actual <= 0 {
            return Vec::new();
        }
        let count = (actual as usize).min(pids.len());
        let mut edges = Vec::new();
        for &pid in &pids[..count] {
            if pid <= 0 {
                continue;
            }
            if let Some(info) = query_bsd_info(pid as u32) {
                edges.push((info.pbi_pid, info.pbi_ppid));
            }
        }
        let mut out = Vec::new();
        let mut frontier = vec![root_pid];
        let mut seen = std::collections::HashSet::new();
        seen.insert(root_pid);
        for _ in 0..8 {
            let mut next = Vec::new();
            for &(pid, parent) in &edges {
                if frontier.contains(&parent) && seen.insert(pid) {
                    out.push(pid);
                    next.push(pid);
                }
            }
            if next.is_empty() {
                break;
            }
            frontier = next;
        }
        out
    }

    pub(super) fn terminate_process_tree(pid: u32) -> Result<(), String> {
        let self_pid = unsafe { getpid() } as u32;
        if pid <= 1 || pid == self_pid {
            return Err("拒绝终止受保护的系统或当前进程。".to_string());
        }
        let Some(info) = query_bsd_info(pid) else {
            return if process_exists(pid) {
                Err(format!("无法读取 PID {pid} 的进程组信息。"))
            } else {
                Ok(())
            };
        };

        let self_pgrp = unsafe { getpgrp() } as u32;
        if info.pbi_pgid == pid && pid != self_pgrp {
            let group_target = -(pid as i32);
            send_signal(group_target, SIGTERM)?;
            if !wait_pid_exit(pid, Duration::from_secs(3)) {
                send_signal(group_target, SIGKILL)?;
            }
        } else {
            let mut targets = collect_descendants(pid);
            targets.reverse();
            targets.push(pid);
            for target in &targets {
                let _ = send_signal(*target as i32, SIGTERM);
            }
            if !wait_pid_exit(pid, Duration::from_secs(3)) {
                for target in &targets {
                    send_signal(*target as i32, SIGKILL)?;
                }
            }
        }

        if wait_pid_exit(pid, Duration::from_secs(3)) {
            Ok(())
        } else {
            Err(format!("PID {pid} 未在终止信号后退出。"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_kern_procargs2_fixture(
        exec_path: &str,
        padding_zeros: usize,
        argv: &[&str],
        envp: &[&str],
    ) -> Vec<u8> {
        let mut buf = Vec::new();
        buf.extend_from_slice(&(argv.len() as i32).to_ne_bytes());
        buf.extend_from_slice(exec_path.as_bytes());
        buf.push(0);
        buf.extend(std::iter::repeat_n(0u8, padding_zeros));
        for arg in argv {
            buf.extend_from_slice(arg.as_bytes());
            buf.push(0);
        }
        for env in envp {
            buf.extend_from_slice(env.as_bytes());
            buf.push(0);
        }
        buf
    }

    #[test]
    fn kern_procargs2_parser_preserves_spaces_empty_args_and_ignores_envp() {
        let block = build_kern_procargs2_fixture(
            "/Applications/My App/.venv/bin/python",
            3,
            &[
                "/Applications/My App/.venv/bin/python",
                "-m",
                "uvicorn",
                "path with spaces/app:app",
                "",
                "--host",
                "127.0.0.1",
            ],
            &[
                "ARK_API_KEY=secret-must-never-be-decoded",
                "AUTH_KEY=hidden",
            ],
        );
        let (exec_path, argv) = parse_kern_procargs2(&block).expect("valid block");
        assert_eq!(exec_path, "/Applications/My App/.venv/bin/python");
        assert_eq!(
            argv,
            vec![
                "/Applications/My App/.venv/bin/python",
                "-m",
                "uvicorn",
                "path with spaces/app:app",
                "",
                "--host",
                "127.0.0.1",
            ]
        );
        assert!(
            argv.iter()
                .all(|a| !a.contains("secret-must-never-be-decoded"))
        );

        let expected = vec![
            "-m".to_string(),
            "uvicorn".to_string(),
            "path with spaces/app:app".to_string(),
            "".to_string(),
            "--host".to_string(),
            "127.0.0.1".to_string(),
        ];
        assert!(matches_kern_procargs2_arguments(&block, &expected));

        let wrong_split = vec![
            "-m".to_string(),
            "uvicorn".to_string(),
            "path".to_string(),
            "with".to_string(),
            "spaces/app:app".to_string(),
            "".to_string(),
            "--host".to_string(),
            "127.0.0.1".to_string(),
        ];
        assert!(!matches_kern_procargs2_arguments(&block, &wrong_split));
    }

    #[test]
    fn kern_procargs2_parser_rejects_malformed_and_truncated_blocks() {
        assert!(parse_kern_procargs2(&[]).is_none());
        assert!(parse_kern_procargs2(&0i32.to_ne_bytes()).is_none());
        assert!(parse_kern_procargs2(&(-1i32).to_ne_bytes()).is_none());
        assert!(parse_kern_procargs2(&999_999i32.to_ne_bytes()).is_none());

        // Missing second argument.
        let mut truncated = 2i32.to_ne_bytes().to_vec();
        truncated.extend_from_slice(b"/bin/python\0\0/bin/python\0");
        assert!(parse_kern_procargs2(&truncated).is_none());

        // Empty argv[0] is rejected.
        let empty_argv0 = build_kern_procargs2_fixture("/bin/python", 0, &[""], &[]);
        assert!(parse_kern_procargs2(&empty_argv0).is_none());

        // Invalid UTF-8 in argument is rejected.
        let mut bad_utf8 = 2i32.to_ne_bytes().to_vec();
        bad_utf8.extend_from_slice(b"/bin/python\0/bin/python\0\xff\xfe\0");
        assert!(parse_kern_procargs2(&bad_utf8).is_none());
    }

    #[test]
    fn lsof_listener_parser_handles_ipv4_ipv6_wildcard_and_filters_ports() {
        let output = "\
p101
cpython
n127.0.0.1:38189
n[::1]:38102
n127.0.0.1:9999
p202
n*:38080
pbad
n127.0.0.1:38189
";
        let listeners = parse_lsof_listeners(output);
        assert_eq!(listeners.len(), 3);
        assert_eq!(listeners[0], TcpListenerState::new("0.0.0.0", 38080, 202));
        assert_eq!(listeners[1], TcpListenerState::new("::1", 38102, 101));
        assert_eq!(listeners[2], TcpListenerState::new("127.0.0.1", 38189, 101));
        assert!(!listeners[0].is_loopback);
        assert!(listeners[1].is_loopback);
        assert!(listeners[2].is_loopback);
    }

    #[test]
    fn corrupt_secure_state_file_fails_closed() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "mpt-doubao-corrupt-state-{}-{nanos}",
            std::process::id()
        ));
        let paths = ResolvedPaths::from_root(&dir);
        std::fs::create_dir_all(&paths.logs_dir).unwrap();
        std::fs::write(&paths.secure_state_file, "{not valid json").unwrap();

        let controller = NativeRuntimeController::new();
        let stopped = controller.stop(&paths, &CancellationToken::new());
        assert!(!stopped.success);
        assert!(stopped.technical_details.contains("损坏"));
        assert!(load_owned_state_strict(&paths.secure_state_file).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn write_fixture_file(path: &Path, content: &str) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create fixture parent");
        }
        std::fs::write(path, content).expect("write fixture file");
    }

    fn clean_canon(path: &Path) -> PathBuf {
        crate::settings::strip_windows_verbatim_prefix(
            &std::fs::canonicalize(path).expect("canonicalize fixture path"),
        )
    }

    fn create_embedded_install_fixture(
        install_dir: &Path,
        pyvenv_home: &str,
        with_pth: bool,
    ) -> (PathBuf, PathBuf, PathBuf, PathBuf, PathBuf) {
        let doubao_dir = install_dir.join("Runtimes").join("Doubao");
        let python_dir = install_dir.join("Runtimes").join("Python312");
        let (venv_python, site_packages, bundled_python) = if cfg!(windows) {
            (
                doubao_dir.join(".venv").join("Scripts").join("python.exe"),
                doubao_dir.join(".venv").join("Lib").join("site-packages"),
                python_dir.join("python.exe"),
            )
        } else {
            (
                doubao_dir.join(".venv").join("bin").join("python"),
                doubao_dir
                    .join(".venv")
                    .join("lib")
                    .join("python3.12")
                    .join("site-packages"),
                python_dir.join("bin").join("python3"),
            )
        };
        let pyvenv_cfg = doubao_dir.join(".venv").join("pyvenv.cfg");
        write_fixture_file(
            &pyvenv_cfg,
            &format!("home = {pyvenv_home}\ninclude-system-site-packages = false\n"),
        );
        write_fixture_file(&venv_python, "stub-venv-python");
        std::fs::create_dir_all(&site_packages).expect("create site-packages");
        write_fixture_file(&bundled_python, "stub-bundled-python");
        if with_pth {
            write_fixture_file(&python_dir.join("python312._pth"), "python312.zip\n.\n");
        }
        write_fixture_file(&doubao_dir.join("tool_server").join("main.py"), "# tool");
        write_fixture_file(
            &doubao_dir.join("tool_server").join("config.toml"),
            "port = 38102\n",
        );
        write_fixture_file(
            &doubao_dir
                .join("mcp_server")
                .join("src")
                .join("mcp_server")
                .join("main.py"),
            "# mcp",
        );
        write_fixture_file(
            &doubao_dir
                .join("planner")
                .join("src")
                .join("planner")
                .join("app.py"),
            "# planner",
        );
        write_fixture_file(&doubao_dir.join("planner").join("config.toml"), "# planner");
        (
            doubao_dir,
            python_dir,
            bundled_python,
            site_packages,
            pyvenv_cfg,
        )
    }

    #[test]
    fn embedded_python_bootstraps_private_paths_for_each_server() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("unix epoch")
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "mpt-doubao-embedded-pth-{}-{nanos}",
            std::process::id()
        ));
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(root.clone());

        let stale_home = if cfg!(windows) {
            r"C:\nonexistent-build-host\Python312"
        } else {
            "/nonexistent-build-host/Python312"
        };
        let data_root = root.join("user-data").join("doubao-agent");
        std::fs::create_dir_all(&data_root).expect("create data root");

        for (label, use_local_pyvenv_home) in [
            ("Install One", false),
            ("Portable Install Two", false),
            ("Install Matching Home", true),
        ] {
            let install_dir = root.join(label);
            let local_home = install_dir.join("Runtimes").join("Python312");
            let pyvenv_home = if use_local_pyvenv_home {
                local_home.to_string_lossy().into_owned()
            } else {
                stale_home.to_string()
            };
            let (doubao_dir, python_dir, bundled_python, site_packages, pyvenv_cfg) =
                create_embedded_install_fixture(&install_dir, &pyvenv_home, true);
            let pyvenv_before = std::fs::read_to_string(&pyvenv_cfg).expect("read pyvenv before");
            let pth_path = python_dir.join("python312._pth");
            let pth_before = std::fs::read_to_string(&pth_path).expect("read pth before");

            let plan = resolve_python_launch_with_exe_dir(&doubao_dir, Some(&install_dir))
                .expect("embedded python plan resolves");
            let expected_python_home = clean_canon(&python_dir);
            let expected_python_exe = clean_canon(&bundled_python);
            let expected_site_packages = clean_canon(&site_packages);
            let expected_tool_dir = clean_canon(&doubao_dir.join("tool_server"));
            let expected_mcp_src_dir = clean_canon(&doubao_dir.join("mcp_server").join("src"));
            let expected_planner_src_dir = clean_canon(&doubao_dir.join("planner").join("src"));
            let expected_planner_app_dir =
                clean_canon(&doubao_dir.join("planner").join("src").join("planner"));

            assert_eq!(plan.mode, "bundled-python");
            assert_eq!(plan.executable_path, expected_python_exe);
            assert_eq!(plan.python_home.as_ref(), Some(&expected_python_home));
            assert_eq!(
                plan.bundled_python_home.as_ref(),
                Some(&expected_python_home)
            );
            assert_eq!(plan.site_packages.as_ref(), Some(&expected_site_packages));

            let paths =
                ResolvedPaths::from_root_with_exe_dir_and_env(&data_root, Some(&install_dir), None);
            assert!(validate_runtime_launch_for_start(&paths).is_ok());

            let specs = build_process_specifications(&paths);
            assert_eq!(specs.len(), 3);
            let expected_entries: [(&str, &str, Vec<String>, Vec<&str>); 3] = [
                (
                    "tool",
                    "uvicorn",
                    vec![
                        expected_tool_dir.to_string_lossy().into_owned(),
                        expected_site_packages.to_string_lossy().into_owned(),
                    ],
                    vec!["main:app", "--host", "127.0.0.1", "--port", "38102"],
                ),
                (
                    "mcp",
                    "mcp_server.main",
                    vec![
                        expected_mcp_src_dir.to_string_lossy().into_owned(),
                        expected_site_packages.to_string_lossy().into_owned(),
                    ],
                    vec!["--transport", "sse"],
                ),
                (
                    "planner",
                    "uvicorn",
                    vec![
                        expected_planner_app_dir.to_string_lossy().into_owned(),
                        expected_planner_src_dir.to_string_lossy().into_owned(),
                        expected_site_packages.to_string_lossy().into_owned(),
                    ],
                    vec!["app:app", "--host", "127.0.0.1", "--port", "38189"],
                ),
            ];

            let install_text = install_dir.to_string_lossy().into_owned();
            for (expected_id, expected_module, expected_paths, expected_tail) in expected_entries {
                let spec = specs
                    .iter()
                    .find(|item| item.id == expected_id)
                    .expect("expected server spec");
                assert_eq!(spec.executable_path, expected_python_exe);
                assert_eq!(spec.arguments[0], "-I");
                assert_eq!(spec.arguments[1], "-B");
                assert_eq!(spec.arguments[2], "-c");
                assert_eq!(spec.arguments[3], EMBEDDED_PYTHON_BOOTSTRAP);
                assert!(!spec.arguments[3].contains(&install_text));
                assert!(spec.arguments[3].contains("runpy.run_module"));
                assert!(spec.arguments[3].contains("sys.argv"));
                assert_eq!(spec.arguments[4], expected_module);
                assert_eq!(spec.arguments[5], expected_paths.len().to_string());
                let actual_paths = &spec.arguments[6..6 + expected_paths.len()];
                assert_eq!(actual_paths, expected_paths.as_slice());
                let actual_tail: Vec<&str> = spec.arguments[6 + expected_paths.len()..]
                    .iter()
                    .map(String::as_str)
                    .collect();
                assert_eq!(actual_tail, expected_tail);
                assert!(!spec.environment.contains_key("PYTHONPATH"));
                assert_eq!(
                    spec.environment
                        .get("PYTHONDONTWRITEBYTECODE")
                        .map(String::as_str),
                    Some("1")
                );
                assert_eq!(
                    spec.environment.get("PYTHONNOUSERSITE").map(String::as_str),
                    Some("1")
                );
                assert!(spec.removed_env_names.iter().any(|n| n == "PYTHONPATH"));
                assert!(spec.removed_env_names.iter().any(|n| n == "PYTHONHOME"));
            }

            // Never mutate protected install files.
            assert_eq!(std::fs::read_to_string(&pyvenv_cfg).unwrap(), pyvenv_before);
            assert_eq!(std::fs::read_to_string(&pth_path).unwrap(), pth_before);
        }

        // Removing ._pth (leaving unrelated .pth / .bak files) preserves non-embedded -m launch.
        let non_embedded_dir = root.join("Install One");
        let non_embedded_python = non_embedded_dir.join("Runtimes").join("Python312");
        let non_embedded_doubao = non_embedded_dir.join("Runtimes").join("Doubao");
        let non_embedded_site = if cfg!(windows) {
            non_embedded_doubao
                .join(".venv")
                .join("Lib")
                .join("site-packages")
        } else {
            non_embedded_doubao
                .join(".venv")
                .join("lib")
                .join("python3.12")
                .join("site-packages")
        };
        std::fs::remove_file(non_embedded_python.join("python312._pth")).expect("remove ._pth");
        write_fixture_file(&non_embedded_python.join("python312.pth"), ".\n");
        write_fixture_file(&non_embedded_python.join("python312._pth.bak"), ".\n");
        let non_embedded_paths = ResolvedPaths::from_root_with_exe_dir_and_env(
            &data_root,
            Some(&non_embedded_dir),
            None,
        );
        let non_embedded_specs = build_process_specifications(&non_embedded_paths);
        assert_eq!(non_embedded_specs.len(), 3);
        let expected_site_text = non_embedded_site.to_string_lossy().into_owned();
        for spec in &non_embedded_specs {
            assert_eq!(spec.arguments[0], "-m");
            assert!(
                spec.environment
                    .get("PYTHONPATH")
                    .is_some_and(|p| p.contains(&expected_site_text))
            );
        }

        // Embedded ._pth mode fails closed when .venv site-packages is missing.
        let incomplete_dir = root.join("Incomplete Embedded");
        let (incomplete_doubao, _, _, incomplete_site, _) =
            create_embedded_install_fixture(&incomplete_dir, stale_home, true);
        std::fs::remove_dir_all(&incomplete_site).expect("remove site-packages");
        assert!(
            resolve_python_launch_with_exe_dir(&incomplete_doubao, Some(&incomplete_dir)).is_err()
        );
    }

    #[test]
    fn repair_bundled_pyvenv_home_updates_relocated_cfg_and_is_idempotent() {
        let root = std::env::temp_dir().join(format!(
            "mpt-doubao-pyvenv-repair-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let stale = if cfg!(windows) {
            r"C:\BuildMachine\OldPython312"
        } else {
            "/opt/build-machine/old-python312"
        };
        let (doubao_dir, python_dir, _, _, pyvenv_cfg) =
            create_embedded_install_fixture(&root, stale, false);

        assert_eq!(repair_bundled_pyvenv_home(&doubao_dir, &python_dir), Ok(true));
        let updated = std::fs::read_to_string(&pyvenv_cfg).unwrap();
        assert!(updated.contains("include-system-site-packages = false"));
        let parsed = parse_pyvenv_home(&pyvenv_cfg).unwrap().unwrap();
        assert!(crate::settings::paths_equal_os(&parsed, &python_dir));
        // Second call is a clean no-op.
        assert_eq!(repair_bundled_pyvenv_home(&doubao_dir, &python_dir), Ok(false));

        let _ = std::fs::remove_dir_all(&root);
    }
}
