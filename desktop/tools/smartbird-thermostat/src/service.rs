//! Windows scheduled-task and runtime installer helpers.
//!
//! Strictly guarded by OS checks, installed user data-root checks, and explicit timeouts.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};

use crate::common::{MODULE_ID, error_codes};
use crate::model::{FacadeSettings, Layout, is_installed_user_data_dir};
use crate::probe::{build_http_client, get_service_json};
use crate::process::{ProcessRunError, run_command};
use crate::redaction::{redact_sensitive, trim_single_line};
use crate::store::append_module_log;

#[derive(Debug, Clone)]
pub struct RuntimeLayout {
    pub smart_bird_root: PathBuf,
    #[cfg_attr(not(test), allow(dead_code))]
    pub python_path: PathBuf,
    #[cfg_attr(not(test), allow(dead_code))]
    pub adb_path: PathBuf,
    #[cfg_attr(not(test), allow(dead_code))]
    pub adb_verified: bool,
    pub smart_bird_installer: PathBuf,
    pub energy_installer: PathBuf,
}

impl RuntimeLayout {
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn verified_adb_path(&self) -> Option<&Path> {
        (self.adb_verified && self.adb_path.is_file()).then_some(self.adb_path.as_path())
    }
}

#[derive(Debug, Clone, Default)]
pub struct RuntimeDiscovery {
    pub smart_bird_root: Option<PathBuf>,
    pub python_path: Option<PathBuf>,
    pub bundled_adb_path: Option<PathBuf>,
    pub smart_bird_installer: Option<PathBuf>,
    pub energy_installer: Option<PathBuf>,
}

impl RuntimeDiscovery {
    pub fn is_ready(&self) -> bool {
        self.smart_bird_root.is_some() && self.python_path.is_some()
    }

    pub fn scripts_ready(&self) -> bool {
        self.smart_bird_installer
            .as_deref()
            .is_some_and(Path::is_file)
            && self
                .energy_installer
                .as_deref()
                .is_some_and(Path::is_file)
    }

    pub fn summary(&self) -> &'static str {
        if self.is_ready() && self.scripts_ready() {
            "本机运行组件已就绪，可按需连接服务或保存配置。"
        } else if self.is_ready() {
            "已识别 SmartBird 与 Python 运行组件，任务脚本待准备。"
        } else if self.smart_bird_root.is_some() {
            "已识别 SmartBird 目录，可在完成 Python 运行组件准备后重试。"
        } else if self.python_path.is_some() {
            "已识别 Python 运行组件，可在完成 SmartBird 目录准备后重试。"
        } else {
            "当前为离线准备模式：可先查看和保存温控计划与设置，完成本机组件准备后点击重试。"
        }
    }

    pub fn into_layout(self) -> Option<RuntimeLayout> {
        let smart_bird_root = self.smart_bird_root?;
        let python_path = self.python_path?;
        let smart_bird_installer = self.smart_bird_installer.unwrap_or_else(|| {
            smart_bird_root
                .join("scripts")
                .join("install-smartbird-thermostat-task.ps1")
        });
        let energy_installer = self.energy_installer.unwrap_or_else(|| {
            smart_bird_root
                .join("scripts")
                .join("install-energy-server-task.ps1")
        });
        let (adb_path, adb_verified) = match self.bundled_adb_path {
            Some(p) if p.is_file() => (p, true),
            _ => (PathBuf::from("adb"), false),
        };
        Some(RuntimeLayout {
            smart_bird_root,
            python_path,
            adb_path,
            adb_verified,
            smart_bird_installer,
            energy_installer,
        })
    }
}

pub fn resolve_runtime_layout(anchor: &Path) -> Option<RuntimeLayout> {
    let exe = std::env::current_exe().ok();
    resolve_runtime_layout_with_exe(anchor, exe.as_deref())
}

pub fn resolve_runtime_layout_with_exe(
    anchor: &Path,
    exe_path: Option<&Path>,
) -> Option<RuntimeLayout> {
    resolve_runtime_layout_status_with_exe(anchor, exe_path).into_layout()
}

pub fn resolve_runtime_layout_status(anchor: &Path) -> RuntimeDiscovery {
    let exe = std::env::current_exe().ok();
    resolve_runtime_layout_status_with_exe(anchor, exe.as_deref())
}

pub fn resolve_runtime_layout_status_with_exe(
    anchor: &Path,
    exe_path: Option<&Path>,
) -> RuntimeDiscovery {
    let candidates = collect_runtime_candidates(anchor, exe_path);

    let mut matched_sb_runtimes: Option<PathBuf> = None;
    let mut matched_py_runtimes: Option<PathBuf> = None;
    let mut smart_bird_root: Option<PathBuf> = None;
    let mut python_path: Option<PathBuf> = None;

    // Pass 1: prefer a single flat-release Runtimes directory containing both components.
    for runtimes in &candidates {
        let sb = runtimes.join("SmartBird");
        let py = runtimes.join("Python312").join("python.exe");
        if py.is_file() && sb.is_dir() {
            matched_sb_runtimes = Some(runtimes.clone());
            matched_py_runtimes = Some(runtimes.clone());
            smart_bird_root = Some(sb);
            python_path = Some(py);
            break;
        }
    }

    // Pass 2: allow sibling Runtimes/SmartBird paired with bundled Runtimes/Python312.
    if smart_bird_root.is_none() || python_path.is_none() {
        for runtimes in &candidates {
            if smart_bird_root.is_none() {
                let sb = runtimes.join("SmartBird");
                if sb.is_dir() {
                    matched_sb_runtimes = Some(runtimes.clone());
                    smart_bird_root = Some(sb);
                }
            }
            if python_path.is_none() {
                let py = runtimes.join("Python312").join("python.exe");
                if py.is_file() {
                    matched_py_runtimes = Some(runtimes.clone());
                    python_path = Some(py);
                }
            }
            if smart_bird_root.is_some() && python_path.is_some() {
                break;
            }
        }
    }

    // Resolve bundled ADB only when verified on disk next to a discovered release root.
    let mut adb_candidates = Vec::new();
    if let Some(ref rt) = matched_sb_runtimes {
        adb_candidates.push(rt.clone());
    }
    if let Some(ref rt) = matched_py_runtimes {
        adb_candidates.push(rt.clone());
    }
    adb_candidates.extend(candidates);

    let bundled_adb_path = adb_candidates.into_iter().find_map(|rt| {
        let adb = rt
            .parent()?
            .join("Tools")
            .join("AndroidPlatformTools")
            .join("adb.exe");
        adb.is_file().then_some(adb)
    });

    let smart_bird_installer = smart_bird_root
        .as_ref()
        .map(|sb| sb.join("scripts").join("install-smartbird-thermostat-task.ps1"));
    let energy_installer = smart_bird_root
        .as_ref()
        .map(|sb| sb.join("scripts").join("install-energy-server-task.ps1"));

    RuntimeDiscovery {
        smart_bird_root,
        python_path,
        bundled_adb_path,
        smart_bird_installer,
        energy_installer,
    }
}

fn collect_runtime_candidates(anchor: &Path, exe_path: Option<&Path>) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();

    let mut push_candidate = |path: PathBuf| {
        let key = candidate_key(&path);
        if seen.insert(key) {
            out.push(path);
        }
    };

    let anchor_abs = absolute_anchor(anchor);
    let mut dir = Some(anchor_abs.as_path());
    for _ in 0..8 {
        if let Some(d) = dir {
            push_candidate(d.join("Runtimes"));
            push_candidate(
                d.join("artifacts")
                    .join("release")
                    .join("win-x64")
                    .join("Runtimes"),
            );
            dir = d.parent();
        }
    }

    if let Some(exe) = exe_path {
        let exe_abs = absolute_anchor(exe);
        let mut dir = exe_abs.parent();
        for _ in 0..8 {
            if let Some(d) = dir {
                push_candidate(d.join("Runtimes"));
                push_candidate(
                    d.join("artifacts")
                        .join("release")
                        .join("win-x64")
                        .join("Runtimes"),
                );
                dir = d.parent();
            }
        }
    }

    out
}

fn absolute_anchor(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    }
}

fn candidate_key(path: &Path) -> String {
    let s = path.to_string_lossy().replace('\\', "/");
    if cfg!(windows) {
        s.to_ascii_lowercase()
    } else {
        s
    }
}

pub async fn restart_scheduled_task(
    layout: &Layout,
    log_lock: &std::sync::Mutex<()>,
    options: &FacadeSettings,
    reason: &str,
) -> anyhow::Result<Value> {
    if !cfg!(windows) {
        return Err(anyhow::anyhow!(
            "{}: SmartBird scheduled-task restart requires Windows.",
            error_codes::RUNTIME_UNAVAILABLE
        ));
    }
    if !is_installed_user_data_dir(&layout.data_dir) {
        return Err(anyhow::anyhow!(
            "{}: SmartBird scheduled-task restart is available from the installed MyPowerTools user layout.",
            error_codes::RUNTIME_UNAVAILABLE
        ));
    }

    let schtasks = windows_schtasks_path()?;
    let task = options.scheduled_task_name.as_str();

    let query = run_schtasks(&schtasks, &["/Query", "/TN", task]).await?;
    if query.exit_code != 0 {
        return Err(anyhow::anyhow!(
            "{}: 当前用户下尚未配置计划任务 '{}'，请先在设置中保存并启用服务后重试。{}",
            error_codes::NOT_FOUND,
            task,
            trim_single_line(&redact_sensitive(&format!("{}\n{}", query.stdout, query.stderr)), 600)
        ));
    }

    let ended = run_schtasks(&schtasks, &["/End", "/TN", task]).await?;
    let started = run_schtasks(&schtasks, &["/Run", "/TN", task]).await?;
    if started.exit_code != 0 {
        return Err(anyhow::anyhow!(
            "{}: SmartBird scheduled task failed to start: {}",
            error_codes::RUNTIME_UNAVAILABLE,
            trim_single_line(&redact_sensitive(&format!("{}\n{}", started.stdout, started.stderr)), 600)
        ));
    }

    append_module_log(
        layout,
        log_lock,
        &format!("scheduled task restarted; reason={}", redact_sensitive(reason)),
    );

    Ok(json!({
        "moduleId": MODULE_ID,
        "scheduledTask": task,
        "operation": "end-and-run",
        "uacRequired": false,
        "endExitCode": ended.exit_code,
        "runExitCode": started.exit_code,
        "state": "restarted"
    }))
}

pub async fn start_scheduled_task(
    layout: &Layout,
    log_lock: &std::sync::Mutex<()>,
    options: &FacadeSettings,
    status_path: &str,
) -> anyhow::Result<Value> {
    if !cfg!(windows) {
        return Err(anyhow::anyhow!(
            "{}: 当前系统无法启动 SmartBird 后台任务。",
            error_codes::RUNTIME_UNAVAILABLE
        ));
    }
    if !is_installed_user_data_dir(&layout.data_dir) {
        return Err(anyhow::anyhow!(
            "{}: 后台任务启动仅在已安装的 MyPowerTools 用户目录中可用。",
            error_codes::RUNTIME_UNAVAILABLE
        ));
    }

    let schtasks = windows_schtasks_path()?;
    let task = options.scheduled_task_name.as_str();
    let started = run_schtasks(&schtasks, &["/Run", "/TN", task]).await?;
    if started.exit_code != 0 {
        return Err(anyhow::anyhow!(
            "{}: 后台任务启动失败：{}",
            error_codes::RUNTIME_UNAVAILABLE,
            trim_single_line(&redact_sensitive(&format!("{}\n{}", started.stderr, started.stdout)), 600)
        ));
    }

    let client = build_http_client()?;
    let mut online = false;
    for _ in 0..12 {
        tokio::time::sleep(Duration::from_millis(400)).await;
        let probe = get_service_json(
            &client,
            &options.base_url,
            status_path,
            "smartbird.status",
            Duration::from_millis(1200),
        )
        .await;
        if probe.ok {
            online = true;
            break;
        }
    }

    append_module_log(
        layout,
        log_lock,
        &format!("scheduled task started; online={online}"),
    );
    Ok(json!({
        "moduleId": MODULE_ID,
        "scheduledTask": task,
        "operation": "run",
        "online": online,
        "state": if online { "running" } else { "starting" },
        "message": if online {
            "SmartBird 后台服务已启动并连接。"
        } else {
            "后台任务已启动，服务仍在初始化，请稍后刷新。"
        }
    }))
}

pub async fn run_energy_task_mode(layout: &Layout, mode: &str) -> anyhow::Result<Value> {
    if !cfg!(windows) {
        return Err(anyhow::anyhow!(
            "{}: Energy Server 任务控制需要 Windows。",
            error_codes::RUNTIME_UNAVAILABLE
        ));
    }
    if !is_installed_user_data_dir(&layout.data_dir) {
        return Err(anyhow::anyhow!(
            "{}: Energy Server 任务控制仅在已安装的 MyPowerTools 用户目录中可用。",
            error_codes::RUNTIME_UNAVAILABLE
        ));
    }
    let runtime = resolve_runtime_layout(&layout.root).ok_or_else(|| {
        anyhow::anyhow!(
            "{}: 本地配置已保留；当前目录暂未准备就绪所需的 SmartBird 运行组件，请完成环境准备后重试。",
            error_codes::RUNTIME_UNAVAILABLE
        )
    })?;
    run_task_installer(
        &runtime.energy_installer,
        &[
            "-Mode",
            mode,
            "-RepoRoot",
            &runtime.smart_bird_root.to_string_lossy(),
            "-DataRoot",
            &layout.runtime_dir.to_string_lossy(),
        ],
        mode.eq_ignore_ascii_case("Stop"),
    )
    .await?;

    Ok(json!({
        "moduleId": MODULE_ID,
        "mode": mode,
        "energyTaskRunning": mode.eq_ignore_ascii_case("Start") || mode.eq_ignore_ascii_case("Restart"),
        "message": if mode.eq_ignore_ascii_case("Start") {
            "Energy Server 已启动。"
        } else {
            "Energy Server 已停止。"
        }
    }))
}

pub async fn apply_runtime_tasks(
    layout: &Layout,
    energy_enabled: bool,
) -> anyhow::Result<(bool, bool, String)> {
    if !cfg!(windows) {
        return Err(anyhow::anyhow!(
            "{}: 设置已保存到本地，但重启后台任务需要 Windows。",
            error_codes::RUNTIME_UNAVAILABLE
        ));
    }
    if !is_installed_user_data_dir(&layout.data_dir) {
        return Err(anyhow::anyhow!(
            "{}: 设置已保存到本地，但重启后台任务仅在已安装的 MyPowerTools 用户目录中可用。",
            error_codes::RUNTIME_UNAVAILABLE
        ));
    }
    let runtime = resolve_runtime_layout(&layout.root).ok_or_else(|| {
        anyhow::anyhow!(
            "{}: 设置已保存到本地；当前目录暂未准备就绪所需的 SmartBird 运行组件，请完成环境准备后重试。",
            error_codes::RUNTIME_UNAVAILABLE
        )
    })?;

    let repo_root = runtime.smart_bird_root.to_string_lossy().into_owned();
    let data_root = layout.runtime_dir.to_string_lossy().into_owned();

    run_task_installer(
        &runtime.smart_bird_installer,
        &["-Mode", "Restart", "-RepoRoot", &repo_root, "-DataRoot", &data_root],
        false,
    )
    .await?;

    let energy_running = if energy_enabled {
        run_task_installer(
            &runtime.energy_installer,
            &["-Mode", "Restart", "-RepoRoot", &repo_root, "-DataRoot", &data_root],
            false,
        )
        .await?;
        true
    } else {
        run_task_installer(
            &runtime.energy_installer,
            &["-Mode", "Stop", "-RepoRoot", &repo_root, "-DataRoot", &data_root],
            true,
        )
        .await?;
        false
    };

    let msg = if energy_running {
        "设置已保存；温控服务与 Energy Server 已重新注册并启动。"
    } else {
        "设置已保存；温控服务已重新注册并启动，Energy Server 已停用。"
    };
    Ok((true, energy_running, msg.to_string()))
}

fn windows_schtasks_path() -> anyhow::Result<PathBuf> {
    let win_dir = std::env::var("SystemRoot")
        .or_else(|_| std::env::var("WINDIR"))
        .unwrap_or_else(|_| "C:\\Windows".to_string());
    let path = PathBuf::from(win_dir).join("System32").join("schtasks.exe");
    if !path.is_file() {
        return Err(anyhow::anyhow!(
            "{}: Windows Task Scheduler command was not found.",
            error_codes::RUNTIME_UNAVAILABLE
        ));
    }
    Ok(path)
}

async fn run_schtasks(
    schtasks: &Path,
    args: &[&str],
) -> anyhow::Result<crate::process::CommandOutput> {
    let program = schtasks.to_string_lossy().into_owned();
    match run_command(&program, args, Duration::from_secs(10)).await {
        Ok(out) => Ok(out),
        Err(ProcessRunError::TimedOut) => Err(anyhow::anyhow!(
            "{}: Windows Task Scheduler timed out.",
            error_codes::RUNTIME_UNAVAILABLE
        )),
        Err(ProcessRunError::NotFound) => Err(anyhow::anyhow!(
            "{}: Windows Task Scheduler command was not found.",
            error_codes::RUNTIME_UNAVAILABLE
        )),
        Err(ProcessRunError::Io(msg)) => Err(anyhow::anyhow!(
            "{}: SmartBird scheduled-task operation failed: {}",
            error_codes::RUNTIME_UNAVAILABLE,
            redact_sensitive(&msg)
        )),
    }
}

async fn run_task_installer(
    script_path: &Path,
    args: &[&str],
    allow_missing_task: bool,
) -> anyhow::Result<()> {
    if !script_path.is_file() {
        return Err(anyhow::anyhow!(
            "{}: 当前目录的 SmartBird 任务脚本尚待准备，请先确认运行组件完整后重试。",
            error_codes::RUNTIME_UNAVAILABLE
        ));
    }
    let win_dir = std::env::var("SystemRoot")
        .or_else(|_| std::env::var("WINDIR"))
        .unwrap_or_else(|_| "C:\\Windows".to_string());
    let powershell = PathBuf::from(win_dir)
        .join("System32")
        .join("WindowsPowerShell")
        .join("v1.0")
        .join("powershell.exe");
    let script_str = script_path.to_string_lossy().into_owned();
    let mut full_args = vec![
        "-NoLogo",
        "-NoProfile",
        "-NonInteractive",
        "-File",
        &script_str,
    ];
    full_args.extend_from_slice(args);

    match run_command(&powershell.to_string_lossy(), &full_args, Duration::from_secs(120)).await {
        Ok(out) => {
            if out.exit_code != 0
                && !(allow_missing_task
                    && out.stderr.to_ascii_lowercase().contains("cannot find"))
            {
                let detail = trim_single_line(
                    &redact_sensitive(&format!("{} {}", out.stderr, out.stdout)),
                    600,
                );
                return Err(anyhow::anyhow!(
                    "{}: {}",
                    error_codes::RUNTIME_UNAVAILABLE,
                    if detail.is_empty() {
                        format!("任务脚本退出码 {}。", out.exit_code)
                    } else {
                        detail
                    }
                ));
            }
            Ok(())
        }
        Err(ProcessRunError::TimedOut) => Err(anyhow::anyhow!(
            "{}: 任务脚本执行超时。",
            error_codes::COMMAND_TIMEOUT
        )),
        Err(ProcessRunError::NotFound) => Err(anyhow::anyhow!(
            "{}: 未找到 WindowsPowerShell。",
            error_codes::RUNTIME_UNAVAILABLE
        )),
        Err(ProcessRunError::Io(msg)) => Err(anyhow::anyhow!(
            "{}: 无法启动任务安装脚本：{}",
            error_codes::RUNTIME_UNAVAILABLE,
            redact_sensitive(&msg)
        )),
    }
}
