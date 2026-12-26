//! Screenshot session managing process ownership, capture triggering, and hotkey injection.

use crate::platform::{ScreenshotEnvironment, ScreenshotPlatform, SystemScreenshotEnvironment};
use crate::resolver::{ScreenshotBackend, resolve_backend};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ScreenshotInspection {
    pub installed: bool,
    pub backend_id: String,
    pub display_name: String,
    pub executable_path: Option<String>,
    pub running: bool,
    pub owned_by_module: bool,
    pub supports_capture_command: bool,
    pub hotkey_note: String,
    pub install_hint: String,
    pub summary: String,
    pub install_state: String,
    pub install_message: String,
    pub can_install: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ScreenshotActionResult {
    pub success: bool,
    pub message: String,
    pub inspection: ScreenshotInspection,
}

#[derive(Default)]
struct Ownership {
    pid: Option<u32>,
    process_name: Option<String>,
    image_path: Option<String>,
}

impl Ownership {
    fn clear(&mut self) {
        self.pid = None;
        self.process_name = None;
        self.image_path = None;
    }
}

pub struct ScreenshotSession {
    env: Arc<dyn ScreenshotEnvironment>,
    ownership: Mutex<Ownership>,
}

impl ScreenshotSession {
    pub fn new(env: Arc<dyn ScreenshotEnvironment>) -> Self {
        Self {
            env,
            ownership: Mutex::new(Ownership::default()),
        }
    }

    pub fn real() -> Self {
        Self::new(Arc::new(SystemScreenshotEnvironment))
    }

    pub fn env(&self) -> &dyn ScreenshotEnvironment {
        self.env.as_ref()
    }

    pub fn inspect(&self, executable_override: Option<&str>, backend_id: &str) -> ScreenshotInspection {
        let mut owned = self.ownership.lock().unwrap_or_else(|e| e.into_inner());
        self.forget_stale_locked(&mut owned);
        let backend = resolve_backend(self.env.as_ref(), executable_override, backend_id);
        self.create_inspection(&owned, &backend)
    }

    pub fn ensure_resident(
        &self,
        executable_override: Option<&str>,
        backend_id: &str,
    ) -> ScreenshotActionResult {
        let mut owned = self.ownership.lock().unwrap_or_else(|e| e.into_inner());
        self.ensure_resident_locked(&mut owned, executable_override, backend_id)
    }

    pub fn open(
        &self,
        executable_override: Option<&str>,
        backend_id: &str,
    ) -> ScreenshotActionResult {
        self.ensure_resident(executable_override, backend_id)
    }

    pub fn stop_owned(&self) {
        let mut owned = self.ownership.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pid) = owned.pid
            && self.owns_matching_live_process(&owned, pid)
        {
            self.env.kill_process(pid);
        }
        owned.clear();
    }

    pub async fn capture(
        &self,
        executable_override: Option<&str>,
        backend_id: &str,
        cancel: CancellationToken,
    ) -> ScreenshotActionResult {
        if cancel.is_cancelled() {
            let inspection = self.inspect(executable_override, backend_id);
            return ScreenshotActionResult {
                success: false,
                message: "截图操作已取消。".to_string(),
                inspection,
            };
        }

        let (backend, was_already_running) = {
            let mut owned = self.ownership.lock().unwrap_or_else(|e| e.into_inner());
            let backend = resolve_backend(self.env.as_ref(), executable_override, backend_id);
            if !backend.installed || backend.executable_path.is_none() {
                return ScreenshotActionResult {
                    success: false,
                    message: backend.install_hint.clone(),
                    inspection: self.create_inspection(&owned, &backend),
                };
            }

            if backend.supports_capture_command() {
                let exe = backend.executable_path.as_deref().unwrap_or("");
                return match self.env.start_process(Path::new(exe), &backend.capture_arguments) {
                    Ok(_) => ScreenshotActionResult {
                        success: true,
                        message: format!("已打开 {} 的截图选区。", backend.display_name),
                        inspection: self.create_inspection(&owned, &backend),
                    },
                    Err(err) => ScreenshotActionResult {
                        success: false,
                        message: err.to_string(),
                        inspection: self.create_inspection(&owned, &backend),
                    },
                };
            }

            let already_running = self.env.is_process_running(&backend.process_name);
            let resident =
                self.ensure_resident_locked(&mut owned, executable_override, backend_id);
            if !resident.success {
                return resident;
            }
            (backend, already_running)
        };

        self.trigger_snow_shot_capture(backend, was_already_running, cancel)
            .await
    }

    async fn trigger_snow_shot_capture(
        &self,
        backend: ScreenshotBackend,
        was_already_running: bool,
        cancel: CancellationToken,
    ) -> ScreenshotActionResult {
        let Some(exe) = backend.executable_path.clone() else {
            return self.action_with_backend(false, backend.install_hint.clone(), &backend);
        };

        let Some(hotkey) = self.env.read_configured_screenshot_hotkey(Path::new(&exe)) else {
            return self.action_with_backend(
                false,
                format!(
                    "{} 已就绪，但没有配置截图快捷键，无法从 MyPowerTools 触发截图。请在 Snow Shot 设置里为「截图」指定快捷键，或点托盘图标截图。",
                    backend.display_name
                ),
                &backend,
            );
        };

        if !was_already_running {
            let env = self.env.clone();
            let wait_res = tokio::select! {
                biased;
                () = cancel.cancelled() => return self.action_with_backend(false, "截图操作已取消。".to_string(), &backend),
                r = tokio::task::spawn_blocking(move || env.wait_after_resident_start()) => r,
            };
            if wait_res.is_err() {
                return self.action_with_backend(false, "等待截图程序启动失败。".to_string(), &backend);
            }
        }

        // SendInput / CGEvent must run on a worker thread rather than a UI/hook pump thread.
        let deadline_cancel = cancel.child_token();
        let env = self.env.clone();
        let hotkey_clone = hotkey.clone();
        let send_cancel = deadline_cancel.clone();
        let send_task =
            tokio::task::spawn_blocking(move || env.try_send_shortcut(&hotkey_clone, &send_cancel));

        let send_outcome = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                deadline_cancel.cancel();
                Err(format!("发送 Snow Shot 截图快捷键 {hotkey} 已取消。"))
            }
            () = tokio::time::sleep(Duration::from_secs(3)) => {
                deadline_cancel.cancel();
                Err(format!("发送 Snow Shot 截图快捷键 {hotkey} 超时。"))
            }
            res = send_task => match res {
                Ok(Ok(())) => Ok(()),
                Ok(Err(detail)) => Err(detail),
                Err(join_err) => Err(join_err.to_string()),
            }
        };

        match send_outcome {
            Ok(()) => self.action_with_backend(
                true,
                format!("已通过 Snow Shot 快捷键 {hotkey} 开始截图。"),
                &backend,
            ),
            Err(error) => {
                let msg = if error.trim().is_empty() {
                    format!("无法发送 Snow Shot 截图快捷键 {hotkey}。")
                } else {
                    format!("无法发送 Snow Shot 截图快捷键 {hotkey}：{error}")
                };
                self.action_with_backend(false, msg, &backend)
            }
        }
    }

    fn action_with_backend(
        &self,
        success: bool,
        message: String,
        backend: &ScreenshotBackend,
    ) -> ScreenshotActionResult {
        let owned = self.ownership.lock().unwrap_or_else(|e| e.into_inner());
        ScreenshotActionResult {
            success,
            message,
            inspection: self.create_inspection(&owned, backend),
        }
    }

    fn ensure_resident_locked(
        &self,
        owned: &mut Ownership,
        executable_override: Option<&str>,
        backend_id: &str,
    ) -> ScreenshotActionResult {
        self.forget_stale_locked(owned);
        let backend = resolve_backend(self.env.as_ref(), executable_override, backend_id);
        if !backend.installed || backend.executable_path.is_none() {
            return ScreenshotActionResult {
                success: false,
                message: backend.install_hint.clone(),
                inspection: self.create_inspection(owned, &backend),
            };
        }
        if backend.backend_id == "native" {
            return ScreenshotActionResult {
                success: true,
                message: "内置原生截图已就绪，点击「区域/窗口截图」或「全屏截图」即可开始，不会后台常驻。".to_string(),
                inspection: self.create_inspection(owned, &backend),
            };
        }
        let target_exe = backend.executable_path.clone().unwrap_or_default();

        if let Some(prev_pid) = owned.pid
            && self.owns_matching_live_process(owned, prev_pid)
            && owned
                .image_path
                .as_deref()
                .is_some_and(|prev_path| !image_paths_equal(prev_path, &target_exe))
        {
            self.env.kill_process(prev_pid);
            owned.clear();
        }

        if let Some(cur_pid) = owned.pid
            && self.owns_matching_live_process(owned, cur_pid)
        {
            return ScreenshotActionResult {
                success: true,
                message: format!("{} 已由 MyPowerTools 拉起。", backend.display_name),
                inspection: self.create_inspection(owned, &backend),
            };
        }

        if self.env.is_process_running(&backend.process_name) {
            owned.clear();
            return ScreenshotActionResult {
                success: true,
                message: format!(
                    "{} 已在运行，MyPowerTools 不会关掉这个进程。",
                    backend.display_name
                ),
                inspection: self.create_inspection(owned, &backend),
            };
        }

        match self.env.start_process(Path::new(&target_exe), &[]) {
            Ok(pid) => {
                owned.pid = Some(pid);
                owned.process_name = Some(backend.process_name.clone());
                owned.image_path = Some(target_exe);
                ScreenshotActionResult {
                    success: true,
                    message: format!("已启动 {}。", backend.display_name),
                    inspection: self.create_inspection(owned, &backend),
                }
            }
            Err(err) => {
                owned.clear();
                ScreenshotActionResult {
                    success: false,
                    message: err.to_string(),
                    inspection: self.create_inspection(owned, &backend),
                }
            }
        }
    }

    fn forget_stale_locked(&self, owned: &mut Ownership) {
        if let Some(pid) = owned.pid
            && !self.owns_matching_live_process(owned, pid)
        {
            owned.clear();
        }
    }

    fn owns_matching_live_process(&self, owned: &Ownership, pid: u32) -> bool {
        let Some(expected_name) = owned.process_name.as_deref() else {
            return false;
        };
        let Some((live_name, live_path)) = self.env.try_get_live_process_identity(pid) else {
            return false;
        };
        if !live_name.eq_ignore_ascii_case(expected_name) {
            return false;
        }
        if let (Some(expected_path), Some(actual_path)) =
            (owned.image_path.as_deref(), live_path.as_deref())
            && !image_paths_equal(expected_path, actual_path)
        {
            return false;
        }
        true
    }

    fn create_inspection(
        &self,
        owned: &Ownership,
        backend: &ScreenshotBackend,
    ) -> ScreenshotInspection {
        let same_path = match (owned.image_path.as_deref(), backend.executable_path.as_deref()) {
            (Some(a), Some(b)) => {
                if self.env.platform() == ScreenshotPlatform::Windows {
                    image_paths_equal(a, b)
                } else {
                    a == b
                }
            }
            _ => false,
        };
        let is_native = backend.backend_id == "native";
        let owned_by_module = !is_native
            && owned
                .pid
                .is_some_and(|pid| self.owns_matching_live_process(owned, pid))
            && same_path;
        let running = !is_native
            && (owned_by_module
                || (backend.installed && self.env.is_process_running(&backend.process_name)));
        let summary = if !backend.installed || is_native {
            backend.install_hint.clone()
        } else if running {
            format!("{} 正在运行。{}", backend.display_name, backend.hotkey_note)
        } else {
            format!("已找到 {}，进程尚未运行。", backend.display_name)
        };

        ScreenshotInspection {
            installed: backend.installed,
            backend_id: backend.backend_id.clone(),
            display_name: backend.display_name.clone(),
            executable_path: backend.executable_path.clone(),
            running,
            owned_by_module,
            supports_capture_command: backend.supports_capture_command(),
            hotkey_note: backend.hotkey_note.clone(),
            install_hint: backend.install_hint.clone(),
            summary,
            install_state: "idle".to_string(),
            install_message: String::new(),
            can_install: false,
        }
    }
}

fn image_paths_equal(expected: &str, actual: &str) -> bool {
    let norm = |p: &str| {
        std::fs::canonicalize(p)
            .map(|c| c.display().to_string())
            .unwrap_or_else(|_| p.to_string())
            .replace('\\', "/")
            .to_ascii_lowercase()
    };
    norm(expected) == norm(actual)
}
