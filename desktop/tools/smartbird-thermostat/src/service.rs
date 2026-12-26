//! Windows scheduled-task and runtime installer helpers.
//!
//! Strictly guarded by OS checks, installed user data-root checks, and explicit timeouts.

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
    pub adb_path: PathBuf,
    pub smart_bird_installer: PathBuf,
    pub energy_installer: PathBuf,
}

pub fn resolve_runtime_layout(anchor: &Path) -> Option<RuntimeLayout> {
    let mut candidates = Vec::new();
    let mut dir = Some(anchor);
    for _ in 0..8 {
        if let Some(d) = dir {
            candidates.push(d.join("Runtimes"));
            candidates.push(d.join("artifacts").join("release").join("win-x64").join("Runtimes"));
            dir = d.parent();
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        let mut dir = exe.parent();
        for _ in 0..8 {
            if let Some(d) = dir {
                candidates.push(d.join("Runtimes"));
                candidates.push(d.join("artifacts").join("release").join("win-x64").join("Runtimes"));
                dir = d.parent();
            }
        }
    }

    for runtimes in candidates {
        let smart_bird_root = runtimes.join("SmartBird");
        let python_path = runtimes.join("Python312").join("python.exe");
        if python_path.is_file() && smart_bird_root.is_dir() {
            let adb_path = runtimes
                .parent()
                .map(|p| p.join("Tools").join("AndroidPlatformTools").join("adb.exe"))
                .unwrap_or_else(|| PathBuf::from("adb"));
            return Some(RuntimeLayout {
                smart_bird_installer: smart_bird_root
                    .join("scripts")
                    .join("install-smartbird-thermostat-task.ps1"),
                energy_installer: smart_bird_root
                    .join("scripts")
                    .join("install-energy-server-task.ps1"),
                smart_bird_root,
                adb_path,
            });
        }
    }
    None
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
            "{}: SmartBird scheduled task '{}' is not installed: {}",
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
            "{}: 未找到已发布的 SmartBird 与 Python 运行时。请先执行完整发布。",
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
            "{}: 设置已保存到本地；未找到已发布的 SmartBird 与 Python 运行时。",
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
            "{}: SmartBird 任务安装脚本不存在。",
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
