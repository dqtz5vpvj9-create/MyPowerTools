//! Stateful `screenshot` command dispatcher and idle background lifecycle runner.

use crate::annotate::{Annotation, AnnotationDocument, PixelRect, RgbaBuffer};
use crate::capture::{
    NativeCaptureProvider, SystemCaptureProvider, capture_display_or_virtual, check_permissions,
    encode_rgba, save_capture_file,
};
use crate::clipboard::{ClipboardSink, SystemClipboardSink};
use crate::compress::{ImageCompressionOptions, MAX_INPUT_BYTES, MAX_PIXELS, compress_image};
use crate::installer::{ScreenshotInstallStatus, ScreenshotSnowShotInstaller};
use crate::platform::{ScreenshotEnvironment, SystemScreenshotEnvironment};
use crate::resolver::{KUAIKA_WEBSITE, NATIVE_HOTKEY_NOTE, NATIVE_READY_HINT, resolve_builtin_capture};
use crate::session::{ScreenshotActionResult, ScreenshotInspection, ScreenshotSession};
use crate::settings::{
    default_settings_json, merge_json, read_backend_id, read_executable_override,
    read_launch_with_mpt, read_settings_from_disk, settings_schema_json, validate_settings_json,
    write_settings_to_disk,
};
use anyhow::{Result, anyhow};
use chrono::Utc;
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use tokio_util::sync::CancellationToken;

const MAX_EVENTS: usize = 100;

struct LifecycleState {
    settings: (u64, Value),
    startup_generation: u64,
    install_launch_generation: u64,
    startup_cancel: Option<CancellationToken>,
    compress_cancel: Option<CancellationToken>,
}

#[derive(Debug, Clone)]
struct ModuleEvent {
    seq: u64,
    kind: String,
    time: String,
    message: String,
}

pub struct RootState {
    root: PathBuf,
    session: Arc<ScreenshotSession>,
    installer: Option<Arc<ScreenshotSnowShotInstaller>>,
    capture: Arc<dyn NativeCaptureProvider>,
    clipboard: Arc<dyn ClipboardSink>,
    state: Mutex<LifecycleState>,
    event_seq: AtomicU64,
    events: Mutex<VecDeque<ModuleEvent>>,
}

impl RootState {
    pub fn new(
        root: PathBuf,
        env: Arc<dyn ScreenshotEnvironment>,
        installer: Option<Arc<ScreenshotSnowShotInstaller>>,
    ) -> Self {
        Self::with_native_services(
            root,
            env,
            installer,
            Arc::new(SystemCaptureProvider),
            Arc::new(SystemClipboardSink),
        )
    }

    pub fn with_native_services(
        root: PathBuf,
        env: Arc<dyn ScreenshotEnvironment>,
        installer: Option<Arc<ScreenshotSnowShotInstaller>>,
        capture: Arc<dyn NativeCaptureProvider>,
        clipboard: Arc<dyn ClipboardSink>,
    ) -> Self {
        let _ = std::fs::create_dir_all(&root);
        let initial = read_settings_from_disk(&root);
        Self {
            root,
            session: Arc::new(ScreenshotSession::new(env)),
            installer,
            capture,
            clipboard,
            state: Mutex::new(LifecycleState {
                settings: initial,
                startup_generation: 0,
                install_launch_generation: 0,
                startup_cancel: None,
                compress_cancel: None,
            }),
            event_seq: AtomicU64::new(0),
            events: Mutex::new(VecDeque::new()),
        }
    }

    pub fn real(root: PathBuf) -> Self {
        Self::new(
            root,
            Arc::new(SystemScreenshotEnvironment),
            Some(Arc::new(ScreenshotSnowShotInstaller::real())),
        )
    }

    fn current_settings(&self) -> (u64, Value) {
        let disk = read_settings_from_disk(&self.root);
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if disk.0 >= guard.settings.0 {
            guard.settings = disk;
        }
        guard.settings.clone()
    }

    fn publish(&self, kind: &str, message: &str) {
        let seq = self.event_seq.fetch_add(1, Ordering::Relaxed) + 1;
        let mut events = self.events.lock().unwrap_or_else(|e| e.into_inner());
        events.push_back(ModuleEvent {
            seq,
            kind: kind.to_string(),
            time: Utc::now().to_rfc3339(),
            message: message.to_string(),
        });
        while events.len() > MAX_EVENTS {
            events.pop_front();
        }
    }

    fn inspect(&self) -> ScreenshotInspection {
        let (_, values) = self.current_settings();
        let backend_id = read_backend_id(&values);
        let exe_override = read_executable_override(&values);
        let mut inspection = self.session.inspect(exe_override.as_deref(), &backend_id);
        if backend_id == "native" || inspection.backend_id == "native" {
            let perms = self.capture.permissions();
            inspection.backend_id = "native".to_string();
            inspection.running = false;
            inspection.owned_by_module = false;
            inspection.supports_capture_command = true;
            inspection.hotkey_note = NATIVE_HOTKEY_NOTE.to_string();
            if let Some(installer) = &self.installer
                && backend_id != "native"
                && backend_id != "kuaika"
            {
                let status = installer.status();
                inspection.install_state = status.state;
                inspection.install_message = status.message;
                inspection.can_install = installer.is_supported().is_ok();
            } else {
                inspection.install_state = "idle".to_string();
                inspection.install_message = String::new();
                inspection.can_install = false;
            }
            if perms.screen_capture {
                inspection.installed = true;
                if inspection.summary.trim().is_empty()
                    || inspection.executable_path.is_none()
                {
                    inspection.install_hint = perms.hint;
                    inspection.summary = NATIVE_READY_HINT.to_string();
                }
            } else {
                inspection.installed = false;
                inspection.install_hint = perms.hint.clone();
                inspection.summary = perms.hint;
            }
            return inspection;
        }
        if let Some(installer) = &self.installer
            && backend_id != "kuaika"
        {
            let status = installer.status();
            inspection.install_state = status.state;
            inspection.install_message = status.message;
            inspection.can_install = !inspection.installed && installer.is_supported().is_ok();
        }
        inspection
    }

    fn stop_lifecycle(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.startup_generation += 1;
        if let Some(tok) = guard.startup_cancel.take() {
            tok.cancel();
        }
        if let Some(tok) = guard.compress_cancel.take() {
            tok.cancel();
        }
        guard.install_launch_generation += 1;
        self.session.stop_owned();
    }

    fn schedule_startup(self: &Arc<Self>, delay: std::time::Duration) {
        let (generation, cancel) = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.startup_generation += 1;
            if let Some(old) = guard.startup_cancel.take() {
                old.cancel();
            }
            let tok = CancellationToken::new();
            guard.startup_cancel = Some(tok.clone());
            (guard.startup_generation, tok)
        };
        let state = self.clone();
        tokio::spawn(async move {
            tokio::select! {
                biased;
                () = cancel.cancelled() => return,
                () = tokio::time::sleep(delay) => {}
            }
            let (_, values) = state.current_settings();
            let guard = state.state.lock().unwrap_or_else(|e| e.into_inner());
            let backend_id = read_backend_id(&values);
            let exe_override = read_executable_override(&values);
            if guard.startup_generation != generation
                || cancel.is_cancelled()
                || !read_launch_with_mpt(&values)
                || backend_id == "native"
                || state
                    .session
                    .inspect(exe_override.as_deref(), &backend_id)
                    .backend_id
                    == "native"
            {
                return;
            }
            let res = state
                .session
                .ensure_resident(exe_override.as_deref(), &backend_id);
            drop(guard);
            state.publish("screenshot.launch", &res.message);
        });
    }

    fn on_install_completed(&self, status: ScreenshotInstallStatus, generation: u64) {
        self.publish("screenshot.install", &status.message);
        if status.state != "installed" {
            return;
        }
        let (_, values) = self.current_settings();
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.install_launch_generation != generation {
            return;
        }
        let backend_id = read_backend_id(&values);
        let launch_backend = if backend_id == "native" {
            "snow-shot"
        } else {
            backend_id.as_str()
        };
        let res = self.session.ensure_resident(
            read_executable_override(&values).as_deref(),
            launch_backend,
        );
        drop(guard);
        self.publish("screenshot.launch", &res.message);
    }
}

static STATES: LazyLock<Mutex<HashMap<PathBuf, Arc<RootState>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn state_for(root: &Path) -> Arc<RootState> {
    let key = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let mut map = STATES.lock().unwrap_or_else(|e| e.into_inner());
    map.entry(key.clone())
        .or_insert_with(|| Arc::new(RootState::real(key)))
        .clone()
}

pub async fn run(root: PathBuf, unit: String, cancel: CancellationToken) -> Result<()> {
    if !unit.is_empty() && unit != "screenshot" && unit != "screenshot.service" {
        return Err(anyhow!(
            "[MPT_NOT_FOUND] Unknown background unit '{unit}' for screenshot."
        ));
    }
    let state = state_for(&root);
    let (_, values) = state.current_settings();
    if read_launch_with_mpt(&values) {
        state.schedule_startup(std::time::Duration::from_millis(500));
    }
    cancel.cancelled().await;
    state.stop_lifecycle();
    Ok(())
}

pub async fn execute(root: &Path, command: &str, args: Value) -> Result<Value> {
    let state = state_for(root);
    execute_with_state(&state, command, args).await
}

pub async fn execute_with_state(
    state: &Arc<RootState>,
    command: &str,
    args: Value,
) -> Result<Value> {
    match command {
        "screenshot.status" => Ok(serde_json::to_value(state.inspect())?),
        "screenshot.permissions" => {
            let prompt = args.get("prompt").and_then(Value::as_bool).unwrap_or(false);
            let perms = if prompt {
                check_permissions(true)
            } else {
                state.capture.permissions()
            };
            Ok(serde_json::to_value(perms)?)
        }
        "screenshot.displays" => {
            let displays = state.capture.list_displays()?;
            let items: Vec<Value> = displays.iter().map(|d| d.to_json()).collect();
            Ok(json!({ "displays": items }))
        }
        "screenshot.windows" => {
            let windows = state.capture.list_windows()?;
            let items: Vec<Value> = windows.iter().map(|w| w.to_json()).collect();
            Ok(json!({ "windows": items }))
        }
        "screenshot.capture.native" => handle_capture_native(state, args).await,
        "screenshot.capture.interactive" => handle_capture_interactive(state, args),
        "screenshot.annotate" => handle_annotate(state, args).await,
        "screenshot.clipboard.copy" => handle_clipboard_copy(state, args).await,
        "screenshot.paste" => handle_paste(state, args).await,
        "screenshot.open" => {
            let (_, values) = state.current_settings();
            let backend_id = read_backend_id(&values);
            let exe_override = read_executable_override(&values);
            if backend_id == "native"
                || state
                    .session
                    .inspect(exe_override.as_deref(), &backend_id)
                    .backend_id
                    == "native"
            {
                return handle_capture_interactive(state, args);
            }
            let action = state.session.open(exe_override.as_deref(), &backend_id);
            finalize_action(state, command, action)
        }
        "screenshot.capture" => {
            let (_, values) = state.current_settings();
            let backend_id = read_backend_id(&values);
            let exe_override = read_executable_override(&values);
            let explicit_native = args.get("mode").is_some()
                || args.get("region").is_some()
                || args.get("windowId").is_some();
            if explicit_native {
                return handle_capture_native(state, args).await;
            }
            if backend_id == "native"
                || state
                    .session
                    .inspect(exe_override.as_deref(), &backend_id)
                    .backend_id
                    == "native"
            {
                return handle_capture_interactive(state, args);
            }
            let cancel = CancellationToken::new();
            let action = state
                .session
                .capture(exe_override.as_deref(), &backend_id, cancel)
                .await;
            finalize_action(state, command, action)
        }
        "screenshot.install" => {
            let (_, values) = state.current_settings();
            let backend_id = read_backend_id(&values);
            let exe_override = read_executable_override(&values);
            let Some(installer) = state.installer.clone() else {
                return Err(anyhow!("[MPT_NOT_FOUND] 当前环境不支持自动安装。"));
            };
            if backend_id == "kuaika" {
                return Err(anyhow!("[MPT_NOT_FOUND] 当前环境不支持自动安装。"));
            }
            if let Err(unsupported) = installer.is_supported() {
                return Err(anyhow!("[MPT_NOT_FOUND] {unsupported}"));
            }
            let snow_shot = state
                .session
                .inspect(exe_override.as_deref(), "snow-shot");
            if snow_shot.installed {
                let action = ScreenshotActionResult {
                    success: true,
                    message: format!(
                        "{} 已安装：{}",
                        snow_shot.display_name,
                        snow_shot.executable_path.clone().unwrap_or_default()
                    ),
                    inspection: snow_shot,
                };
                return finalize_action(state, command, action);
            }

            let generation = state
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .install_launch_generation;
            let state_cb = state.clone();
            let (_started, status) = installer.try_start_install(move |final_status| {
                state_cb.on_install_completed(final_status, generation);
            });
            let ok = status.state == "installing" || status.state == "installed";
            let action = ScreenshotActionResult {
                success: ok,
                message: status.message,
                inspection: state.inspect(),
            };
            finalize_action(state, command, action)
        }
        "screenshot.install.cancel" => {
            let cancelled = state
                .installer
                .as_ref()
                .is_some_and(|i| i.cancel());
            Ok(json!({ "cancelled": cancelled, "inspection": state.inspect() }))
        }
        "screenshot.compress" => handle_compress(state, args).await,
        "screenshot.compress.cancel" => {
            let guard = state.state.lock().unwrap_or_else(|e| e.into_inner());
            let cancelled = if let Some(tok) = guard.compress_cancel.as_ref() {
                tok.cancel();
                true
            } else {
                false
            };
            Ok(json!({ "cancelled": cancelled }))
        }
        "screenshot.settings.get" => {
            let (rev, values) = state.current_settings();
            Ok(json!({
                "moduleId": "screenshot",
                "revision": rev,
                "values": values,
                "schema": settings_schema_json(),
            }))
        }
        "screenshot.settings.validate" => {
            let (_, current) = state.current_settings();
            let patch = args.get("patch").unwrap_or(&args);
            let merged = merge_json(&current, patch);
            let messages = validate_settings_json(&merged, state.session.env());
            let error = if messages.is_empty() {
                Value::Null
            } else {
                json!({
                    "code": "MPT_VALIDATION_FAILED",
                    "message": messages.join("; ")
                })
            };
            Ok(json!({
                "valid": messages.is_empty(),
                "messages": messages,
                "error": error,
            }))
        }
        "screenshot.settings.set" => {
            let (rev, current) = state.current_settings();
            let patch = args
                .get("values")
                .or_else(|| args.get("patch"))
                .unwrap_or(&args);
            let merged = merge_json(&default_settings_json(), &merge_json(&current, patch));
            let messages = validate_settings_json(&merged, state.session.env());
            if !messages.is_empty() {
                return Err(anyhow!("[MPT_VALIDATION_FAILED] {}", messages.join("; ")));
            }
            let next_rev = rev + 1;
            write_settings_to_disk(&state.root, next_rev, &merged).await?;

            let message = {
                let mut guard = state.state.lock().unwrap_or_else(|e| e.into_inner());
                let old_backend = read_backend_id(&guard.settings.1);
                let old_exe = read_executable_override(&guard.settings.1);
                let new_backend = read_backend_id(&merged);
                let new_exe = read_executable_override(&merged);
                if old_backend != new_backend || old_exe != new_exe {
                    guard.install_launch_generation += 1;
                }
                guard.settings = (next_rev, merged.clone());
                guard.startup_generation += 1;
                if let Some(tok) = guard.startup_cancel.take() {
                    tok.cancel();
                }
                let resolved_new_backend = state
                    .session
                    .inspect(new_exe.as_deref(), &new_backend)
                    .backend_id;
                if new_backend == "native" || resolved_new_backend == "native" {
                    guard.install_launch_generation += 1;
                    state.session.stop_owned();
                    if new_backend == "native" {
                        "已切换到内置原生截图。".to_string()
                    } else {
                        "已自动改用内置原生截图（无需后台常驻）。".to_string()
                    }
                } else if read_launch_with_mpt(&merged) {
                    let started = state.session.ensure_resident(new_exe.as_deref(), &new_backend);
                    started.message
                } else {
                    guard.install_launch_generation += 1;
                    state.session.stop_owned();
                    "已关闭随 MyPowerTools 启动，并停止本次拉起的截图进程。".to_string()
                }
            };
            state.publish("screenshot.launch", &message);
            Ok(json!({
                "moduleId": "screenshot",
                "revision": next_rev,
                "applyState": "applied",
                "message": "设置已保存。截图程序会按新的路径和启动选项运行。",
                "values": merged,
                "inspection": state.inspect(),
            }))
        }
        "screenshot.lifecycle.start" => {
            state.schedule_startup(std::time::Duration::from_millis(500));
            Ok(json!({ "state": "starting" }))
        }
        "screenshot.lifecycle.stop"
        | "screenshot.lifecycle.disable"
        | "screenshot.lifecycle.dispose" => {
            state.stop_lifecycle();
            Ok(json!({ "state": "stopped" }))
        }
        "screenshot.events" => {
            let since = args.get("lastEventSeq").and_then(Value::as_u64).unwrap_or(0);
            let events = state.events.lock().unwrap_or_else(|e| e.into_inner());
            let items: Vec<Value> = events
                .iter()
                .filter(|ev| ev.seq > since)
                .map(|ev| {
                    json!({
                        "seq": ev.seq,
                        "type": ev.kind,
                        "time": ev.time,
                        "message": ev.message,
                    })
                })
                .collect();
            Ok(json!({ "events": items }))
        }
        "screenshot.kuaika.website" => Ok(json!({ "url": KUAIKA_WEBSITE })),
        _ => Err(anyhow!("[MPT_NOT_FOUND] Unknown command '{command}'.")),
    }
}

fn default_paste_shortcut() -> &'static str {
    if cfg!(target_os = "macos") {
        "Cmd+V"
    } else {
        "Ctrl+V"
    }
}

fn parse_annotations_arg(args: &Value) -> Result<Vec<Annotation>> {
    let Some(val) = args.get("annotations") else {
        return Ok(Vec::new());
    };
    let arr = val
        .as_array()
        .ok_or_else(|| anyhow!("[MPT_VALIDATION_FAILED] annotations must be a JSON array."))?;
    let mut out = Vec::with_capacity(arr.len());
    for entry in arr {
        out.push(
            Annotation::from_json(entry)
                .map_err(|e| anyhow!("[MPT_VALIDATION_FAILED] {e}"))?,
        );
    }
    Ok(out)
}

async fn handle_capture_native(state: &Arc<RootState>, args: Value) -> Result<Value> {
    let perms = state.capture.permissions();
    if !perms.screen_capture {
        return Err(anyhow!("[MPT_PERMISSION_DENIED] {}", perms.hint));
    }

    let mode = args
        .get("mode")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_else(|| {
            if args.get("windowId").is_some() {
                "window".to_string()
            } else if args.get("region").is_some() {
                "region".to_string()
            } else {
                "fullscreen".to_string()
            }
        });
    let format = args
        .get("format")
        .and_then(Value::as_str)
        .unwrap_or("png")
        .to_string();
    let quality = args
        .get("quality")
        .and_then(Value::as_u64)
        .unwrap_or(90)
        .clamp(1, 100) as u8;
    let copy_to_clipboard = args
        .get("copyToClipboard")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let paste_after = args
        .get("pasteAfterCapture")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let paste_shortcut = args
        .get("pasteShortcut")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(default_paste_shortcut())
        .to_string();
    let explicit_save = args
        .get("savePath")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let save_dir = args
        .get("saveDir")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let annotations = parse_annotations_arg(&args)?;

    let (capture_rect, raw_buf) = match mode.as_str() {
        "region" => {
            let region_val = args
                .get("region")
                .ok_or_else(|| anyhow!("[MPT_VALIDATION_FAILED] region mode requires 'region'."))?;
            let rect = PixelRect::from_json(region_val)
                .map_err(|e| anyhow!("[MPT_VALIDATION_FAILED] {e}"))?;
            let buf = state.capture.capture_rect(rect)?;
            (rect, buf)
        }
        "window" => {
            let window_id = args
                .get("windowId")
                .and_then(Value::as_u64)
                .ok_or_else(|| {
                    anyhow!("[MPT_VALIDATION_FAILED] window mode requires integer 'windowId'.")
                })?;
            let buf = state.capture.capture_window(window_id)?;
            let rect = PixelRect::new(0, 0, buf.width, buf.height);
            (rect, buf)
        }
        "fullscreen" | "full" => {
            let display_id = args.get("displayId").and_then(Value::as_str);
            capture_display_or_virtual(state.capture.as_ref(), display_id)?
        }
        other => {
            return Err(anyhow!(
                "[MPT_VALIDATION_FAILED] Unsupported capture mode '{other}'."
            ));
        }
    };

    let mut doc = AnnotationDocument::new(raw_buf);
    for ann in annotations {
        doc.push(ann);
    }
    let final_buf = doc.render_export();
    let (encoded, ext) = encode_rgba(&final_buf, &format, quality)?;

    let copied = if copy_to_clipboard {
        if !state.clipboard.is_available() {
            return Err(anyhow!(
                "[MPT_RUNTIME_UNAVAILABLE] 当前平台剪贴板不可用。"
            ));
        }
        state.clipboard.write_png(&encoded, &final_buf)?;
        true
    } else {
        false
    };

    let saved_path = if explicit_save.is_some() || save_dir.is_some() {
        let p = save_capture_file(&encoded, explicit_save.as_deref(), save_dir.as_deref(), ext)?;
        Some(p.display().to_string())
    } else {
        None
    };

    let (paste_sent, paste_error) = if paste_after && copied {
        let env = state.session.env().try_send_shortcut(&paste_shortcut, &CancellationToken::new());
        match env {
            Ok(()) => (true, Value::Null),
            Err(msg) => (false, Value::String(msg)),
        }
    } else {
        (false, Value::Null)
    };

    let message = format!(
        "已完成{}截图（{} × {}）{}。",
        match mode.as_str() {
            "region" => "区域",
            "window" => "窗口",
            _ => "全屏",
        },
        final_buf.width,
        final_buf.height,
        if copied { "并复制到剪贴板" } else { "" }
    );
    state.publish("screenshot.capture.native", &message);

    Ok(json!({
        "success": true,
        "mode": mode,
        "message": message,
        "region": capture_rect.to_json(),
        "width": final_buf.width,
        "height": final_buf.height,
        "format": ext,
        "sizeBytes": encoded.len(),
        "copied": copied,
        "savedPath": saved_path,
        "pasteShortcut": if paste_after { Value::String(paste_shortcut) } else { Value::Null },
        "pasteSent": paste_sent,
        "pasteError": paste_error,
        "inspection": state.inspect(),
    }))
}

fn handle_capture_interactive(state: &Arc<RootState>, args: Value) -> Result<Value> {
    let perms = state.capture.permissions();
    if !perms.screen_capture {
        return Err(anyhow!("[MPT_PERMISSION_DENIED] {}", perms.hint));
    }
    let exe = resolve_builtin_capture(state.session.env()).ok_or_else(|| {
        anyhow!(
            "[MPT_NOT_FOUND] 未找到内置截图组件，可直接使用「全屏截图」，或刷新后重试。"
        )
    })?;
    let mut cli = Vec::new();
    if let Some(mode) = args
        .get("mode")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let normalized = mode.to_ascii_lowercase();
        if !matches!(
            normalized.as_str(),
            "region" | "window" | "fullscreen" | "full"
        ) {
            return Err(anyhow!(
                "[MPT_VALIDATION_FAILED] Unsupported capture mode '{mode}'."
            ));
        }
        cli.push("--mode".to_string());
        cli.push(normalized);
    } else {
        cli.push("--mode".to_string());
        cli.push("region".to_string());
    }
    if let Some(display) = args
        .get("displayId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        cli.push("--display".to_string());
        cli.push(display.to_string());
    }
    if let Some(output) = args
        .get("savePath")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        cli.push("--output".to_string());
        cli.push(output.to_string());
    }
    if args.get("copyToClipboard").and_then(Value::as_bool) == Some(false) {
        cli.push("--no-clipboard".to_string());
    }
    if args.get("pasteAfterCapture").and_then(Value::as_bool) == Some(true) {
        cli.push("--paste".to_string());
    }
    if let Some(shortcut) = args
        .get("pasteShortcut")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        cli.push("--paste-shortcut".to_string());
        cli.push(shortcut.to_string());
    }
    let pid = state.session.env().start_process(&exe, &cli)?;
    let msg = "已启动内置截图选区。".to_string();
    state.publish("screenshot.capture.interactive", &msg);
    Ok(json!({
        "success": true,
        "message": msg,
        "pid": pid,
        "executable": exe.display().to_string(),
        "inspection": state.inspect(),
    }))
}

async fn handle_annotate(state: &Arc<RootState>, args: Value) -> Result<Value> {
    let source_path = args
        .get("sourcePath")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| anyhow!("[MPT_VALIDATION_FAILED] sourcePath is required."))?;
    let annotations = parse_annotations_arg(&args)?;
    let crop_rect = match args.get("crop") {
        Some(v) if !v.is_null() => Some(
            PixelRect::from_json(v).map_err(|e| anyhow!("[MPT_VALIDATION_FAILED] {e}"))?,
        ),
        _ => None,
    };
    let format = args
        .get("format")
        .and_then(Value::as_str)
        .unwrap_or("png")
        .to_string();
    let quality = args
        .get("quality")
        .and_then(Value::as_u64)
        .unwrap_or(90)
        .clamp(1, 100) as u8;
    let copy_to_clipboard = args
        .get("copyToClipboard")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let copy_only = args
        .get("copyOnly")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let explicit_save = args
        .get("savePath")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let save_dir = args
        .get("saveDir")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);

    let loaded = tokio::task::spawn_blocking(move || -> Result<(RgbaBuffer, Vec<u8>, &'static str)> {
        let meta = std::fs::metadata(&source_path)?;
        if meta.len() == 0 || meta.len() > MAX_INPUT_BYTES {
            return Err(anyhow!("[MPT_VALIDATION_FAILED] 图片须在 128 MB 以内。"));
        }
        let raw = std::fs::read(&source_path)?;
        let reader = image::ImageReader::new(std::io::Cursor::new(&raw))
            .with_guessed_format()
            .map_err(|_| anyhow!("[MPT_VALIDATION_FAILED] 无法读取图片。"))?;
        let (rw, rh) = reader
            .into_dimensions()
            .map_err(|_| anyhow!("[MPT_VALIDATION_FAILED] 无法读取图片尺寸。"))?;
        if rw == 0 || rh == 0 || u64::from(rw) * u64::from(rh) > MAX_PIXELS {
            return Err(anyhow!("[MPT_VALIDATION_FAILED] 图片超过 6400 万像素限制。"));
        }
        let img = image::ImageReader::new(std::io::Cursor::new(&raw))
            .with_guessed_format()
            .map_err(|_| anyhow!("[MPT_VALIDATION_FAILED] 无法读取图片。"))?
            .decode()
            .map_err(|_| anyhow!("[MPT_VALIDATION_FAILED] 图片已损坏。"))?
            .into_rgba8();
        let (w, h) = (img.width(), img.height());
        let buf = RgbaBuffer::from_rgba(w, h, img.into_raw())
            .map_err(|e| anyhow!("[MPT_VALIDATION_FAILED] {e}"))?;
        let mut doc = AnnotationDocument::new(buf);
        for ann in annotations {
            doc.push(ann);
        }
        if let Some(c) = crop_rect {
            doc.set_selection(Some(c));
        }
        let final_buf = doc.render_export();
        let (encoded, ext) = encode_rgba(&final_buf, &format, quality)?;
        Ok((final_buf, encoded, ext))
    })
    .await
    .map_err(|e| anyhow!("标注任务失败：{e}"))??;

    let (final_buf, encoded, ext) = loaded;
    let copied = if copy_to_clipboard {
        if !state.clipboard.is_available() {
            return Err(anyhow!("[MPT_RUNTIME_UNAVAILABLE] 当前平台剪贴板不可用。"));
        }
        state.clipboard.write_png(&encoded, &final_buf)?;
        true
    } else {
        false
    };

    let saved_path = if !copy_only || explicit_save.is_some() || save_dir.is_some() {
        let fallback_dir = args
            .get("sourcePath")
            .and_then(Value::as_str)
            .and_then(|s| Path::new(s).parent())
            .map(PathBuf::from);
        let dir_ref = save_dir.as_deref().or(fallback_dir.as_deref());
        let p = save_capture_file(&encoded, explicit_save.as_deref(), dir_ref, ext)?;
        Some(p.display().to_string())
    } else {
        None
    };

    Ok(json!({
        "success": true,
        "width": final_buf.width,
        "height": final_buf.height,
        "format": ext,
        "sizeBytes": encoded.len(),
        "copied": copied,
        "savedPath": saved_path,
    }))
}

async fn handle_clipboard_copy(state: &Arc<RootState>, args: Value) -> Result<Value> {
    if !state.clipboard.is_available() {
        return Err(anyhow!("[MPT_RUNTIME_UNAVAILABLE] 当前平台剪贴板不可用。"));
    }
    if let Some(text) = args.get("text").and_then(Value::as_str) {
        state.clipboard.write_text(text)?;
        return Ok(json!({ "success": true, "kind": "text", "length": text.len() }));
    }
    let path = args
        .get("sourcePath")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| {
            anyhow!("[MPT_VALIDATION_FAILED] Provide either 'text' or 'sourcePath'.")
        })?;
    let (buf, png) = tokio::task::spawn_blocking(move || -> Result<(RgbaBuffer, Vec<u8>)> {
        let meta = std::fs::metadata(&path)?;
        if meta.len() == 0 || meta.len() > MAX_INPUT_BYTES {
            return Err(anyhow!("[MPT_VALIDATION_FAILED] 图片须在 128 MB 以内。"));
        }
        let raw = std::fs::read(&path)?;
        let reader = image::ImageReader::new(std::io::Cursor::new(&raw))
            .with_guessed_format()
            .map_err(|_| anyhow!("[MPT_VALIDATION_FAILED] 无法读取图片。"))?;
        let (rw, rh) = reader
            .into_dimensions()
            .map_err(|_| anyhow!("[MPT_VALIDATION_FAILED] 无法读取图片尺寸。"))?;
        if rw == 0 || rh == 0 || u64::from(rw) * u64::from(rh) > MAX_PIXELS {
            return Err(anyhow!("[MPT_VALIDATION_FAILED] 图片超过 6400 万像素限制。"));
        }
        let img = image::ImageReader::new(std::io::Cursor::new(&raw))
            .with_guessed_format()
            .map_err(|_| anyhow!("[MPT_VALIDATION_FAILED] 无法读取图片。"))?
            .decode()
            .map_err(|_| anyhow!("[MPT_VALIDATION_FAILED] 图片已损坏。"))?
            .into_rgba8();
        let (w, h) = (img.width(), img.height());
        let buf = RgbaBuffer::from_rgba(w, h, img.into_raw())
            .map_err(|e| anyhow!("[MPT_VALIDATION_FAILED] {e}"))?;
        let (png, _) = encode_rgba(&buf, "png", 90)?;
        Ok((buf, png))
    })
    .await
    .map_err(|e| anyhow!("读取剪贴板图片失败：{e}"))??;
    state.clipboard.write_png(&png, &buf)?;
    Ok(json!({
        "success": true,
        "kind": "image",
        "width": buf.width,
        "height": buf.height,
        "sizeBytes": png.len(),
    }))
}

async fn handle_paste(state: &Arc<RootState>, args: Value) -> Result<Value> {
    let shortcut = args
        .get("shortcut")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(default_paste_shortcut())
        .to_string();
    let env = state.session.env();
    match env.try_send_shortcut(&shortcut, &CancellationToken::new()) {
        Ok(()) => Ok(json!({
            "success": true,
            "state": "sent",
            "shortcut": shortcut,
        })),
        Err(msg) => {
            let state_code = if msg.contains("辅助功能") {
                "permission-required"
            } else {
                "failed"
            };
            Ok(json!({
                "success": false,
                "state": state_code,
                "shortcut": shortcut,
                "message": msg,
            }))
        }
    }
}

fn finalize_action(
    state: &RootState,
    command: &str,
    mut action: ScreenshotActionResult,
) -> Result<Value> {
    if action.success {
        if matches!(
            command,
            "screenshot.capture" | "screenshot.open" | "screenshot.install"
        ) {
            state.publish(command, &action.message);
        }
        action.inspection = state.inspect();
        Ok(serde_json::to_value(action)?)
    } else {
        Err(anyhow!("[MPT_NOT_FOUND] {}", action.message))
    }
}

async fn handle_compress(state: &Arc<RootState>, args: Value) -> Result<Value> {
    let paths: Vec<PathBuf> = args
        .get("paths")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(PathBuf::from)
                .collect()
        })
        .unwrap_or_default();
    if paths.is_empty() {
        return Err(anyhow!("[MPT_VALIDATION_FAILED] 请至少选择一张图片。"));
    }

    let options: ImageCompressionOptions = ImageCompressionOptions {
        format: args
            .get("format")
            .and_then(Value::as_str)
            .unwrap_or("webp")
            .to_string(),
        quality: args.get("quality").and_then(Value::as_i64).unwrap_or(85) as i32,
        maximum_edge: args
            .get("maximumEdge")
            .and_then(Value::as_i64)
            .unwrap_or(0) as i32,
    };

    let cancel = CancellationToken::new();
    {
        let mut guard = state.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.compress_cancel.is_some() {
            return Err(anyhow!("[MPT_RUNTIME_UNAVAILABLE] 已有压缩任务正在进行。"));
        }
        guard.compress_cancel = Some(cancel.clone());
    }

    struct CompressGuard<'a>(&'a RootState);
    impl Drop for CompressGuard<'_> {
        fn drop(&mut self) {
            let mut guard = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.compress_cancel = None;
        }
    }
    let _guard = CompressGuard(state);

    let mut results = Vec::with_capacity(paths.len());
    let mut cancelled = false;

    for path in paths {
        if cancel.is_cancelled() {
            cancelled = true;
            break;
        }
        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();
        let opts = options.clone();
        let tok = cancel.clone();
        let input = path.clone();
        let res = tokio::task::spawn_blocking(move || compress_image(&input, &opts, &tok))
            .await
            .map_err(|e| anyhow!("压缩任务失败：{e}"))?;

        match res {
            Ok(item) => {
                results.push(json!({
                    "ok": true,
                    "name": name,
                    "source": item.source,
                    "output": item.output,
                    "beforeBytes": item.before_bytes,
                    "afterBytes": item.after_bytes,
                    "width": item.width,
                    "height": item.height,
                }));
            }
            Err(err) => {
                if cancel.is_cancelled() {
                    cancelled = true;
                    break;
                }
                results.push(json!({
                    "ok": false,
                    "name": name,
                    "source": path.display().to_string(),
                    "error": err.to_string(),
                }));
            }
        }
    }

    Ok(json!({
        "cancelled": cancelled,
        "items": results,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compress::read_jpeg_exif_orientation;
    use crate::installer::{
        MAC_DISK_IMAGE, WINDOWS_PORTABLE_ARCHIVE, extract_zip_safely, move_windows_payload,
        parse_checksum, parse_content_disposition_filename, sha256_hex, verify_sha256_file,
    };
    use crate::platform::ScreenshotPlatform;
    use crate::resolver::{accepts_kuaika, parse_capture_help, resolve_backend, resolve_kuaika};
    use crate::shortcut::{portable_to_gesture, read_hotkey_from_config_json};
    use image::{Rgba, RgbaImage};
    use std::collections::HashMap;
    use std::io::Write;
    use std::sync::atomic::AtomicUsize;

    struct EnvStub {
        platform: ScreenshotPlatform,
        local_app_data: String,
        has_kuaika: bool,
        files: HashMap<String, String>,
        processes: Mutex<HashMap<u32, String>>,
        next_pid: AtomicUsize,
        kills: AtomicUsize,
        starts: AtomicUsize,
        last_args: Mutex<Vec<String>>,
        hotkey: Option<String>,
    }

    impl EnvStub {
        fn windows() -> Self {
            Self {
                platform: ScreenshotPlatform::Windows,
                local_app_data: r"C:\Temp\mpt-test".to_string(),
                has_kuaika: true,
                files: HashMap::new(),
                processes: Mutex::new(HashMap::new()),
                next_pid: AtomicUsize::new(100),
                kills: AtomicUsize::new(0),
                starts: AtomicUsize::new(0),
                last_args: Mutex::new(Vec::new()),
                hotkey: Some("Alt+A".to_string()),
            }
        }

        fn snow_shot(&self) -> String {
            format!(r"{}\Programs\Snow Shot\snow_shot.exe", self.local_app_data)
        }

        fn kuaika(&self) -> String {
            if self.platform == ScreenshotPlatform::MacOs {
                "/Applications/快咔.app/Contents/MacOS/快咔".to_string()
            } else {
                format!(r"{}\Programs\kuaika\kuaika.exe", self.local_app_data)
            }
        }

        fn norm(p: &Path) -> String {
            p.display().to_string().replace('\\', "/").to_ascii_lowercase()
        }

        fn file_stem(path: &str) -> &str {
            let base = path.rsplit(['/', '\\']).next().unwrap_or(path);
            Path::new(base)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or(base)
        }
    }

    impl ScreenshotEnvironment for EnvStub {
        fn platform(&self) -> ScreenshotPlatform {
            self.platform
        }
        fn program_files(&self) -> Option<String> {
            None
        }
        fn program_files_x86(&self) -> Option<String> {
            None
        }
        fn local_app_data(&self) -> Option<String> {
            Some(self.local_app_data.clone())
        }
        fn user_profile(&self) -> Option<String> {
            None
        }
        fn path_env(&self) -> Option<String> {
            None
        }
        fn file_exists(&self, path: &Path) -> bool {
            let n = Self::norm(path);
            let ss = n == Self::norm(Path::new(&self.snow_shot()));
            let kk = self.has_kuaika && n == Self::norm(Path::new(&self.kuaika()));
            ss || kk || self.files.contains_key(&n)
        }
        fn read_all_text(&self, path: &Path) -> Option<String> {
            self.files.get(&Self::norm(path)).cloned()
        }
        fn enumerate_directories(&self, _dir: &Path) -> Vec<PathBuf> {
            Vec::new()
        }
        fn windows_install_locations(&self) -> Vec<String> {
            Vec::new()
        }
        fn read_configured_screenshot_hotkey(&self, _exe_path: &Path) -> Option<String> {
            self.hotkey.clone()
        }
        fn try_send_shortcut(
            &self,
            _gesture: &str,
            _cancel: &CancellationToken,
        ) -> Result<(), String> {
            Ok(())
        }
        fn wait_after_resident_start(&self) {}
        fn is_process_running(&self, process_name: &str) -> bool {
            self.processes
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .values()
                .any(|p| Self::file_stem(p).eq_ignore_ascii_case(process_name))
        }
        fn try_get_live_process_identity(&self, pid: u32) -> Option<(String, Option<String>)> {
            let map = self.processes.lock().unwrap_or_else(|e| e.into_inner());
            let path = map.get(&pid)?.clone();
            let stem = Self::file_stem(&path).to_string();
            Some((stem, Some(path)))
        }
        fn start_process(&self, exe_path: &Path, args: &[String]) -> Result<u32> {
            self.starts.fetch_add(1, Ordering::SeqCst);
            *self.last_args.lock().unwrap_or_else(|e| e.into_inner()) = args.to_vec();
            let pid = self.next_pid.fetch_add(1, Ordering::SeqCst) as u32;
            self.processes
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(pid, exe_path.display().to_string());
            Ok(pid)
        }
        fn kill_process(&self, pid: u32) {
            self.kills.fetch_add(1, Ordering::SeqCst);
            self.processes
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&pid);
        }
    }

    #[test]
    fn hotkey_parser_and_macos_swap() {
        for bad in ["[]", "null", r#"{"global_shortcuts":false}"#] {
            assert!(read_hotkey_from_config_json(bad).is_none());
        }
        assert_eq!(
            read_hotkey_from_config_json(r#"{"global_shortcuts":{"screenshot":["Alt+A"]}}"#),
            Some("Alt+A".to_string())
        );
        assert_eq!(
            read_hotkey_from_config_json(
                r#"{"global_shortcuts":{"screenshot":[{"portable":"Meta+1"}]}}"#
            ),
            Some("Meta+1".to_string())
        );
        assert_eq!(
            portable_to_gesture("Ctrl+Shift+PgDown", ScreenshotPlatform::MacOs),
            "Cmd+Shift+PageDown"
        );
        assert_eq!(
            portable_to_gesture("Meta+1", ScreenshotPlatform::MacOs),
            "Ctrl+1"
        );
        assert_eq!(parse_capture_help(Some("  --capture  ")), vec!["--capture"]);
        assert_eq!(parse_capture_help(Some("  gui  Open UI")), vec!["gui"]);
    }

    #[tokio::test]
    async fn kuaika_discovery_ownership_switching_and_external_survival() {
        let cap_env = Arc::new(EnvStub::windows());
        let cap_session = ScreenshotSession::new(cap_env.clone());

        assert_eq!(cap_session.inspect(None, "auto").backend_id, "snow-shot");
        let kk = cap_session.inspect(None, "kuaika");
        assert!(kk.installed && kk.backend_id == "kuaika");

        let cap = cap_session
            .capture(None, "kuaika", CancellationToken::new())
            .await;
        assert!(cap.success);
        assert_eq!(
            *cap_env.last_args.lock().unwrap_or_else(|e| e.into_inner()),
            vec!["gui"]
        );
        assert_eq!(cap_env.kills.load(Ordering::SeqCst), 0);

        // Fresh stub for resident switching (matching legacy BackendRegression.cs):
        // the prior `gui` capture CLI call in `cap_env` stays in `cap_env.processes`.
        let env = Arc::new(EnvStub::windows());
        let session = ScreenshotSession::new(env.clone());
        assert!(session.ensure_resident(None, "auto").success);
        assert!(!session.inspect(None, "kuaika").owned_by_module);
        assert!(session.ensure_resident(None, "kuaika").success);
        assert_eq!(env.kills.load(Ordering::SeqCst), 1);
        assert!(session.inspect(None, "kuaika").owned_by_module);
        session.stop_owned();
        assert_eq!(env.kills.load(Ordering::SeqCst), 2);

        // External resident survives switching and stop.
        env.start_process(Path::new(&env.kuaika()), &[]).unwrap();
        assert!(session.ensure_resident(None, "kuaika").success);
        assert!(!session.inspect(None, "kuaika").owned_by_module);
        session.stop_owned();
        assert_eq!(env.kills.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn kuaika_mac_bundle_and_linux_appimage_rules() {
        let mut mac_env = EnvStub::windows();
        mac_env.platform = ScreenshotPlatform::MacOs;
        assert!(resolve_kuaika(&mac_env, Some("/Applications/快咔.app")).installed);
        assert!(accepts_kuaika(
            ScreenshotPlatform::Linux,
            "/opt/kuaika-0.0.117-x86_64.AppImage"
        ));
        assert!(!accepts_kuaika(ScreenshotPlatform::Windows, "other.exe"));
        assert!(!resolve_backend(&mac_env, Some(&mac_env.snow_shot()), "kuaika").installed);
    }

    #[test]
    fn checksum_matching_rejects_wrong_release_and_verifies_file() {
        let hash = "a".repeat(64);
        let downloaded = "snow-shot-1.3.5-macos-arm64.dmg";
        assert_eq!(
            parse_checksum(
                &format!("{hash}  {downloaded}"),
                MAC_DISK_IMAGE,
                Some(downloaded)
            )
            .unwrap(),
            hash
        );
        assert!(
            parse_checksum(
                &format!("{hash}  snow-shot-1.3.4-macos-arm64.dmg"),
                MAC_DISK_IMAGE,
                Some(downloaded)
            )
            .is_err()
        );
        assert_eq!(
            parse_content_disposition_filename(
                "attachment; filename=\"snow-shot-1.3.5-windows-x64-portable.zip\""
            ),
            Some("snow-shot-1.3.5-windows-x64-portable.zip".to_string())
        );

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(WINDOWS_PORTABLE_ARCHIVE);
        let data = b"synthetic payload";
        std::fs::write(&file, data).unwrap();
        let expected = sha256_hex(data);
        verify_sha256_file(&file, &expected).unwrap();
        assert!(verify_sha256_file(&file, &"0".repeat(64)).is_err());
    }

    #[test]
    fn windows_payload_preserves_settings_and_rolls_back_on_error() {
        let dir = tempfile::tempdir().unwrap();
        let programs = dir.path().join("Programs");
        let target = programs.join("Snow Shot");
        std::fs::create_dir_all(target.join("portable")).unwrap();
        std::fs::write(target.join("snow_shot.exe"), b"old exe").unwrap();
        std::fs::write(target.join("portable").join("config.json"), b"user settings").unwrap();
        std::fs::write(target.join("obsolete.dll"), b"old dll").unwrap();

        let extracted = dir.path().join("extracted");
        std::fs::create_dir_all(extracted.join("Snow Shot").join("portable")).unwrap();
        std::fs::write(
            extracted.join("Snow Shot").join("snow_shot.exe"),
            b"new exe",
        )
        .unwrap();
        std::fs::write(
            extracted
                .join("Snow Shot")
                .join("portable")
                .join("config.json"),
            b"defaults",
        )
        .unwrap();
        std::fs::write(
            extracted
                .join("Snow Shot")
                .join("portable")
                .join("extra.txt"),
            b"new extra",
        )
        .unwrap();

        let installed =
            move_windows_payload(&extracted, &programs, &mut |src, dst| std::fs::rename(src, dst))
                .unwrap();
        assert_eq!(installed, target);
        assert_eq!(
            std::fs::read_to_string(target.join("portable").join("config.json")).unwrap(),
            "user settings"
        );
        assert_eq!(
            std::fs::read_to_string(target.join("portable").join("extra.txt")).unwrap(),
            "new extra"
        );
        assert!(!target.join("obsolete.dll").exists());

        // Rollback path leaves original intact.
        let extracted2 = dir.path().join("extracted2");
        std::fs::create_dir_all(&extracted2).unwrap();
        std::fs::write(extracted2.join("snow_shot.exe"), b"newer exe").unwrap();
        let err = move_windows_payload(&extracted2, &programs, &mut |src, dst| {
            if src == extracted2 {
                return Err(std::io::Error::other("synthetic replacement failure"));
            }
            std::fs::rename(src, dst)
        });
        assert!(err.is_err());
        assert_eq!(
            std::fs::read_to_string(target.join("snow_shot.exe")).unwrap(),
            "new exe"
        );
    }

    #[test]
    fn zip_extraction_rejects_path_traversal() {
        let dir = tempfile::tempdir().unwrap();
        let zip_path = dir.path().join("bad.zip");
        {
            let file = std::fs::File::create(&zip_path).unwrap();
            let mut zip = zip::ZipWriter::new(file);
            zip.start_file("../escape.txt", zip::write::SimpleFileOptions::default())
                .unwrap();
            zip.write_all(b"evil").unwrap();
            zip.finish().unwrap();
        }
        assert!(extract_zip_safely(&zip_path, &dir.path().join("out")).is_err());
    }

    fn write_test_bmp(path: &Path, w: u32, h: u32) {
        let mut img = RgbaImage::new(w, h);
        for (x, y, px) in img.enumerate_pixels_mut() {
            *px = Rgba([(x % 256) as u8, (y % 256) as u8, 100, 255]);
        }
        img.save_with_format(path, image::ImageFormat::Bmp).unwrap();
    }

    #[test]
    fn compressor_handles_sizes_collisions_alpha_and_exif() {
        let dir = tempfile::tempdir().unwrap();
        let bmp = dir.path().join("input.bmp");
        write_test_bmp(&bmp, 256, 128);
        let orig = std::fs::read(&bmp).unwrap();

        let opts = ImageCompressionOptions {
            format: "webp".to_string(),
            quality: 85,
            maximum_edge: 0,
        };
        let first = compress_image(&bmp, &opts, &CancellationToken::new()).unwrap();
        let second = compress_image(&bmp, &opts, &CancellationToken::new()).unwrap();
        assert!(first.output.is_some());
        assert!(first.after_bytes < first.before_bytes);
        assert_ne!(first.output, second.output);
        assert_eq!(orig, std::fs::read(&bmp).unwrap());

        // Transparency preserved for PNG/WebP, flattened onto white for JPEG.
        let bmp_trans = dir.path().join("big.png");
        let mut big = RgbaImage::new(400, 200);
        for px in big.pixels_mut() {
            *px = Rgba([0, 0, 0, 0]);
        }
        big.save(&bmp_trans).unwrap();
        let webp_trans_res = compress_image(
            &bmp_trans,
            &ImageCompressionOptions {
                format: "webp".to_string(),
                quality: 85,
                maximum_edge: 64,
            },
            &CancellationToken::new(),
        )
        .unwrap();
        if let Some(out) = webp_trans_res.output {
            let decoded = image::open(out).unwrap().to_rgba8();
            assert_eq!(decoded.width(), 64);
            assert_eq!(decoded.height(), 32);
            assert_eq!(decoded.get_pixel(0, 0)[3], 0);
        }

        let jpeg_res = compress_image(
            &bmp_trans,
            &ImageCompressionOptions {
                format: "jpeg".to_string(),
                quality: 85,
                maximum_edge: 64,
            },
            &CancellationToken::new(),
        )
        .unwrap();
        if let Some(out) = jpeg_res.output {
            let decoded = image::open(out).unwrap().to_rgba8();
            assert_eq!(decoded.width(), 64);
            assert_eq!(decoded.height(), 32);
            let p = decoded.get_pixel(0, 0);
            assert_eq!(p[3], 255);
            assert!(p[0] > 245 && p[1] > 245 && p[2] > 245);
        }

        // Cancelled & invalid options write nothing.
        let cancel = CancellationToken::new();
        cancel.cancel();
        assert!(compress_image(&bmp, &opts, &cancel).is_err());
        assert!(
            compress_image(
                &bmp,
                &ImageCompressionOptions {
                    format: "jpeg".to_string(),
                    quality: 101,
                    maximum_edge: 0,
                },
                &CancellationToken::new()
            )
            .is_err()
        );

        // Minimal JPEG EXIF orientation 6 header check.
        let mut exif_jpg = vec![0xFF, 0xD8];
        exif_jpg.extend_from_slice(&[
            0xFF, 0xE1, 0x00, 34, b'E', b'x', b'i', b'f', 0, 0, b'I', b'I', 42, 0, 8, 0, 0, 0, 1,
            0, 0x12, 0x01, 3, 0, 1, 0, 0, 0, 6, 0, 0, 0, 0, 0, 0, 0, 0xFF, 0xD9,
        ]);
        assert_eq!(read_jpeg_exif_orientation(&exif_jpg), Some(6));
    }

    #[tokio::test]
    async fn settings_persist_and_lifecycle_stops_only_owned() {
        let dir = tempfile::tempdir().unwrap();
        let env = Arc::new(EnvStub::windows());
        let state = Arc::new(RootState::new(dir.path().to_path_buf(), env.clone(), None));

        let status = execute_with_state(&state, "screenshot.status", json!({}))
            .await
            .unwrap();
        assert_eq!(status["backendId"], "snow-shot");
        assert_eq!(status["installed"], true);

        let bad_val = execute_with_state(
            &state,
            "screenshot.settings.validate",
            json!({
                "backend": "unknown",
                "executablePath": "relative/path.exe",
                "launchWithMyPowerTools": "yes"
            }),
        )
        .await
        .unwrap();
        assert_eq!(bad_val["valid"], false);
        assert_eq!(bad_val["error"]["code"], "MPT_VALIDATION_FAILED");

        let saved = execute_with_state(
            &state,
            "screenshot.settings.set",
            json!({ "values": { "backend": "kuaika", "launchWithMyPowerTools": true } }),
        )
        .await
        .unwrap();
        assert_eq!(saved["revision"], 2);
        assert_eq!(saved["inspection"]["backendId"], "kuaika");
        assert_eq!(saved["inspection"]["ownedByModule"], true);

        execute_with_state(&state, "screenshot.lifecycle.stop", json!({}))
            .await
            .unwrap();
        assert_eq!(env.kills.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn exif_all_eight_orientations_transform_accurately() {
        use crate::compress::apply_exif_orientation;

        // 2x3 image where top-left=(1,0,0), top-right=(2,0,0), bottom-left=(5,0,0), bottom-right=(6,0,0).
        let mut img = RgbaImage::new(2, 3);
        let vals = [[1u8, 2], [3, 4], [5, 6]];
        for (y, row) in vals.iter().enumerate() {
            for (x, &v) in row.iter().enumerate() {
                img.put_pixel(x as u32, y as u32, Rgba([v, 0, 0, 255]));
            }
        }
        assert_eq!(apply_exif_orientation(img.clone(), 1).get_pixel(0, 0)[0], 1);
        assert_eq!(apply_exif_orientation(img.clone(), 2).get_pixel(0, 0)[0], 2);
        assert_eq!(apply_exif_orientation(img.clone(), 3).get_pixel(0, 0)[0], 6);
        assert_eq!(apply_exif_orientation(img.clone(), 4).get_pixel(0, 0)[0], 5);
        let o5 = apply_exif_orientation(img.clone(), 5);
        assert_eq!((o5.width(), o5.height()), (3, 2));
        assert_eq!(o5.get_pixel(0, 0)[0], 1);
        assert_eq!(o5.get_pixel(2, 0)[0], 5);
        let o6 = apply_exif_orientation(img.clone(), 6);
        assert_eq!((o6.width(), o6.height()), (3, 2));
        assert_eq!(o6.get_pixel(0, 0)[0], 5);
        let o7 = apply_exif_orientation(img.clone(), 7);
        assert_eq!((o7.width(), o7.height()), (3, 2));
        assert_eq!(o7.get_pixel(0, 0)[0], 6);
        let o8 = apply_exif_orientation(img.clone(), 8);
        assert_eq!((o8.width(), o8.height()), (3, 2));
        assert_eq!(o8.get_pixel(0, 0)[0], 2);
    }

    struct FakeCapture {
        perms: crate::capture::CapturePermissions,
        displays: Vec<crate::annotate::DisplayInfo>,
        windows: Vec<crate::annotate::WindowInfo>,
    }

    impl NativeCaptureProvider for FakeCapture {
        fn permissions(&self) -> crate::capture::CapturePermissions {
            self.perms.clone()
        }
        fn list_displays(&self) -> Result<Vec<crate::annotate::DisplayInfo>> {
            Ok(self.displays.clone())
        }
        fn list_windows(&self) -> Result<Vec<crate::annotate::WindowInfo>> {
            Ok(self.windows.clone())
        }
        fn capture_rect(&self, rect: PixelRect) -> Result<RgbaBuffer> {
            RgbaBuffer::new_filled(rect.width, rect.height, [20, 40, 80, 255])
                .map_err(|e| anyhow!(e))
        }
        fn capture_window(&self, window_id: u64) -> Result<RgbaBuffer> {
            let win = self
                .windows
                .iter()
                .find(|w| w.id == window_id)
                .ok_or_else(|| anyhow!("[MPT_NOT_FOUND] missing"))?;
            self.capture_rect(win.bounds)
        }
    }

    struct FakeClipboard {
        pngs: Mutex<Vec<(u32, u32, usize)>>,
        texts: Mutex<Vec<String>>,
    }

    impl ClipboardSink for FakeClipboard {
        fn is_available(&self) -> bool {
            true
        }
        fn write_png(&self, png_bytes: &[u8], rgba: &RgbaBuffer) -> Result<()> {
            self.pngs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((rgba.width, rgba.height, png_bytes.len()));
            Ok(())
        }
        fn write_text(&self, text: &str) -> Result<()> {
            self.texts
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(text.to_string());
            Ok(())
        }
    }

    #[tokio::test]
    async fn native_capture_annotate_clipboard_and_paste_commands_work() {
        let dir = tempfile::tempdir().unwrap();
        let env = Arc::new(EnvStub::windows());
        let cap = Arc::new(FakeCapture {
            perms: crate::capture::CapturePermissions {
                screen_capture: true,
                accessibility: true,
                platform: "windows".to_string(),
                hint: "ok".to_string(),
            },
            displays: vec![crate::annotate::DisplayInfo {
                id: "main".to_string(),
                name: "Primary".to_string(),
                bounds: PixelRect::new(0, 0, 100, 80),
                work_area: PixelRect::new(0, 0, 100, 80),
                logical_x: 0.0,
                logical_y: 0.0,
                logical_width: 100.0,
                logical_height: 80.0,
                scale: 1.0,
                primary: true,
            }],
            windows: vec![crate::annotate::WindowInfo {
                id: 99,
                title: "Notes".to_string(),
                owner_name: "notes.exe".to_string(),
                bounds: PixelRect::new(10, 10, 60, 40),
                z_order: 0,
                is_minimized: false,
            }],
        });
        let cb = Arc::new(FakeClipboard {
            pngs: Mutex::new(Vec::new()),
            texts: Mutex::new(Vec::new()),
        });
        let state = Arc::new(RootState::with_native_services(
            dir.path().to_path_buf(),
            env,
            None,
            cap,
            cb.clone(),
        ));

        // Switching to native backend succeeds without launching external programs.
        let set_native = execute_with_state(
            &state,
            "screenshot.settings.set",
            json!({ "values": { "backend": "native" } }),
        )
        .await
        .unwrap();
        assert_eq!(set_native["inspection"]["backendId"], "native");
        assert_eq!(set_native["inspection"]["installed"], true);

        let displays = execute_with_state(&state, "screenshot.displays", json!({}))
            .await
            .unwrap();
        assert_eq!(displays["displays"].as_array().unwrap().len(), 1);

        let windows = execute_with_state(&state, "screenshot.windows", json!({}))
            .await
            .unwrap();
        assert_eq!(windows["windows"][0]["id"], 99);

        let captured = execute_with_state(
            &state,
            "screenshot.capture.native",
            json!({
                "mode": "region",
                "region": { "x": 5, "y": 5, "width": 50, "height": 40 },
                "annotations": [
                    { "type": "rect", "x": 2, "y": 2, "width": 20, "height": 15, "color": "#EF4444", "strokeWidth": 2 }
                ],
                "saveDir": dir.path().display().to_string(),
                "copyToClipboard": true,
                "pasteAfterCapture": true
            }),
        )
        .await
        .unwrap();
        assert_eq!(captured["success"], true);
        assert_eq!(captured["copied"], true);
        assert_eq!(captured["pasteSent"], true);
        assert_eq!(cb.pngs.lock().unwrap().len(), 1);
        let saved_path = PathBuf::from(captured["savedPath"].as_str().unwrap());
        assert!(saved_path.exists());

        let annotated = execute_with_state(
            &state,
            "screenshot.annotate",
            json!({
                "sourcePath": saved_path.display().to_string(),
                "crop": { "x": 0, "y": 0, "width": 30, "height": 20 },
                "annotations": [{ "type": "step", "x": 15, "y": 10, "number": 1, "color": "#22C55E", "radius": 8 }],
                "copyToClipboard": true
            }),
        )
        .await
        .unwrap();
        assert_eq!(annotated["width"], 30);
        assert_eq!(annotated["height"], 20);
        assert_eq!(cb.pngs.lock().unwrap().len(), 2);

        let copied_text = execute_with_state(
            &state,
            "screenshot.clipboard.copy",
            json!({ "text": "hello" }),
        )
        .await
        .unwrap();
        assert_eq!(copied_text["kind"], "text");
        assert_eq!(*cb.texts.lock().unwrap(), vec!["hello"]);

        let pasted = execute_with_state(&state, "screenshot.paste", json!({}))
            .await
            .unwrap();
        assert_eq!(pasted["state"], "sent");
    }

    struct FlatInstallEnv {
        builtin_exe: String,
        starts: Mutex<Vec<(String, Vec<String>)>>,
        next_pid: AtomicUsize,
    }

    impl FlatInstallEnv {
        fn new(builtin_exe: &str) -> Self {
            Self {
                builtin_exe: builtin_exe.to_string(),
                starts: Mutex::new(Vec::new()),
                next_pid: AtomicUsize::new(500),
            }
        }

        fn norm(path: &str) -> String {
            path.replace('\\', "/").to_ascii_lowercase()
        }
    }

    impl ScreenshotEnvironment for FlatInstallEnv {
        fn platform(&self) -> ScreenshotPlatform {
            ScreenshotPlatform::Windows
        }
        fn program_files(&self) -> Option<String> {
            None
        }
        fn program_files_x86(&self) -> Option<String> {
            None
        }
        fn local_app_data(&self) -> Option<String> {
            None
        }
        fn user_profile(&self) -> Option<String> {
            None
        }
        fn path_env(&self) -> Option<String> {
            None
        }
        fn builtin_capture_binary(&self) -> Option<PathBuf> {
            Some(PathBuf::from(&self.builtin_exe))
        }
        fn file_exists(&self, path: &Path) -> bool {
            Self::norm(&path.display().to_string()) == Self::norm(&self.builtin_exe)
        }
        fn read_all_text(&self, _path: &Path) -> Option<String> {
            None
        }
        fn enumerate_directories(&self, _dir: &Path) -> Vec<PathBuf> {
            Vec::new()
        }
        fn windows_install_locations(&self) -> Vec<String> {
            Vec::new()
        }
        fn read_configured_screenshot_hotkey(&self, _exe_path: &Path) -> Option<String> {
            None
        }
        fn try_send_shortcut(
            &self,
            _gesture: &str,
            _cancel: &CancellationToken,
        ) -> Result<(), String> {
            Ok(())
        }
        fn wait_after_resident_start(&self) {}
        fn is_process_running(&self, _process_name: &str) -> bool {
            false
        }
        fn try_get_live_process_identity(&self, _pid: u32) -> Option<(String, Option<String>)> {
            None
        }
        fn start_process(&self, exe_path: &Path, args: &[String]) -> Result<u32> {
            self.starts
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((exe_path.display().to_string(), args.to_vec()));
            Ok(self.next_pid.fetch_add(1, Ordering::SeqCst) as u32)
        }
        fn kill_process(&self, _pid: u32) {}
    }

    #[tokio::test]
    async fn flat_install_uses_builtin_capture_first() {
        // 1. Flat install layout resolves sibling mpt-capture.exe before nested Helpers/bin.
        let layout = tempfile::tempdir().unwrap();
        let flat_root = layout.path();
        let core_exe = flat_root.join("mpt-core.exe");
        let sibling_capture = flat_root.join("mpt-capture.exe");
        let helpers_capture = flat_root.join("Helpers").join("mpt-capture.exe");
        let bin_capture = flat_root.join("bin").join("mpt-capture.exe");
        std::fs::create_dir_all(helpers_capture.parent().unwrap()).unwrap();
        std::fs::create_dir_all(bin_capture.parent().unwrap()).unwrap();
        std::fs::write(&core_exe, b"").unwrap();
        std::fs::write(&sibling_capture, b"").unwrap();
        std::fs::write(&helpers_capture, b"").unwrap();
        std::fs::write(&bin_capture, b"").unwrap();
        assert_eq!(
            crate::capture::locate_capture_binary_from(&core_exe, true),
            Some(sibling_capture)
        );

        // 2. Resolver falls back to sibling mpt-capture.exe when external backends are absent
        //    in auto/kuaika modes, while explicit "snow-shot" preserves Snow Shot selection so
        //    auto-install remains reachable.
        let shipped = r"C:\Users\Alice\AppData\Local\Programs\MyPowerTools\mpt-capture.exe";
        let env = Arc::new(FlatInstallEnv::new(shipped));
        for (override_path, backend_id) in [
            (None, "auto"),
            (Some(r"C:\Old\Snow Shot\snow_shot.exe"), "auto"),
            (None, "flameshot"),
            (Some(r"C:\Old\kuaika\kuaika.exe"), "kuaika"),
        ] {
            let resolved = resolve_backend(env.as_ref(), override_path, backend_id);
            assert!(resolved.installed);
            assert_eq!(resolved.backend_id, "native");
            assert_eq!(resolved.executable_path.as_deref(), Some(shipped));
            assert_eq!(resolved.capture_arguments, vec!["--mode", "region"]);
            assert!(!resolved.install_hint.contains("winget"));
            assert!(!resolved.install_hint.contains("未安装"));
            assert!(!resolved.install_hint.contains("管理员"));
            assert!(!resolved.install_hint.contains("UAC"));
        }
        let explicit_snow = resolve_backend(env.as_ref(), None, "snow-shot");
        assert!(!explicit_snow.installed);
        assert_eq!(explicit_snow.backend_id, "snow-shot");

        // 3. Backend service honors fallback with outdated settings.json, never spawns on startup,
        //    and emits mpt-capture-compatible argv for direct area/fullscreen capture.
        let data_dir = tempfile::tempdir().unwrap();
        write_settings_to_disk(
            data_dir.path(),
            3,
            &json!({
                "backend": "auto",
                "executablePath": r"C:\Old\Snow Shot\snow_shot.exe",
                "launchWithMyPowerTools": true
            }),
        )
        .await
        .unwrap();
        let cap = Arc::new(FakeCapture {
            perms: crate::capture::CapturePermissions {
                screen_capture: true,
                accessibility: true,
                platform: "windows".to_string(),
                hint: "ok".to_string(),
            },
            displays: vec![crate::annotate::DisplayInfo {
                id: "primary".to_string(),
                name: "Primary".to_string(),
                bounds: PixelRect::new(0, 0, 80, 60),
                work_area: PixelRect::new(0, 0, 80, 60),
                logical_x: 0.0,
                logical_y: 0.0,
                logical_width: 80.0,
                logical_height: 60.0,
                scale: 1.0,
                primary: true,
            }],
            windows: Vec::new(),
        });
        let cb = Arc::new(FakeClipboard {
            pngs: Mutex::new(Vec::new()),
            texts: Mutex::new(Vec::new()),
        });
        let state = Arc::new(RootState::with_native_services(
            data_dir.path().to_path_buf(),
            env.clone(),
            None,
            cap,
            cb.clone(),
        ));

        let status = execute_with_state(&state, "screenshot.status", json!({}))
            .await
            .unwrap();
        assert_eq!(status["installed"], true);
        assert_eq!(status["backendId"], "native");
        assert_eq!(status["executablePath"], shipped);
        assert_eq!(status["running"], false);
        assert_eq!(status["ownedByModule"], false);
        assert_eq!(status["canInstall"], false);
        assert_eq!(status["supportsCaptureCommand"], true);
        let summary = status["summary"].as_str().unwrap();
        assert!(!summary.contains("未安装"));
        assert!(!summary.contains("winget"));
        assert!(!summary.contains("capture-bin"));

        // Resident startup and settings save never auto-launch mpt-capture.exe.
        assert!(
            state
                .session
                .ensure_resident(Some(r"C:\Old\Snow Shot\snow_shot.exe"), "auto")
                .success
        );
        execute_with_state(
            &state,
            "screenshot.settings.set",
            json!({ "values": { "backend": "auto", "executablePath": "", "launchWithMyPowerTools": true } }),
        )
        .await
        .unwrap();
        assert!(env.starts.lock().unwrap().is_empty());

        // screenshot.install remains reachable even when built-in capture exists (only failing here because test injected None installer).
        let install_err = execute_with_state(&state, "screenshot.install", json!({}))
            .await
            .unwrap_err();
        assert!(install_err.to_string().contains("当前环境不支持自动安装"));

        // Direct capture / open / interactive argv compatibility with mpt-capture.rs.
        let capture = execute_with_state(&state, "screenshot.capture", json!({}))
            .await
            .unwrap();
        assert_eq!(capture["success"], true);
        let open = execute_with_state(&state, "screenshot.open", json!({}))
            .await
            .unwrap();
        assert_eq!(open["success"], true);
        let interactive = execute_with_state(
            &state,
            "screenshot.capture.interactive",
            json!({
                "mode": "fullscreen",
                "displayId": " primary ",
                "savePath": r"C:\Temp\out.png",
                "copyToClipboard": false,
                "pasteAfterCapture": true,
                "pasteShortcut": "Ctrl+V"
            }),
        )
        .await
        .unwrap();
        assert_eq!(interactive["success"], true);
        let starts = env.starts.lock().unwrap().clone();
        assert_eq!(
            starts,
            vec![
                (shipped.to_string(), vec!["--mode".to_string(), "region".to_string()]),
                (shipped.to_string(), vec!["--mode".to_string(), "region".to_string()]),
                (
                    shipped.to_string(),
                    vec![
                        "--mode".to_string(),
                        "fullscreen".to_string(),
                        "--display".to_string(),
                        "primary".to_string(),
                        "--output".to_string(),
                        r"C:\Temp\out.png".to_string(),
                        "--no-clipboard".to_string(),
                        "--paste".to_string(),
                        "--paste-shortcut".to_string(),
                        "Ctrl+V".to_string(),
                    ],
                ),
            ]
        );

        // Invalid interactive mode is rejected before spawning.
        assert!(
            execute_with_state(
                &state,
                "screenshot.capture.interactive",
                json!({ "mode": "bogus" }),
            )
            .await
            .is_err()
        );

        // Direct fullscreen capture works end-to-end with FakeCapture + FakeClipboard.
        let full = execute_with_state(
            &state,
            "screenshot.capture.native",
            json!({ "mode": "fullscreen", "copyToClipboard": true }),
        )
        .await
        .unwrap();
        assert_eq!(full["success"], true);
        assert_eq!(full["mode"], "fullscreen");
        assert_eq!(full["copied"], true);
        assert_eq!(cb.pngs.lock().unwrap().len(), 1);
    }
}
