//! Stateful `paste-image` command dispatcher with per-root shared state, cancellation,
//! single-flight upload gating, atomic persistence, and deterministic unit tests.

use crate::clipboard::{ClipboardImageProvider, PlatformClipboardProvider};
use crate::history::{UploadHistoryItem, add_history_item, read_history_core};
use crate::redact::redact;
use crate::settings::{
    default_settings_json, is_valid_host, is_valid_remote_directory, merge_json,
    normalize_remote_directory, read_settings_fields, read_settings_from_disk,
    settings_schema_json, validate_settings_json, write_file_atomically, write_settings_to_disk,
};
use crate::shortcut::{PlatformShortcutSender, ShortcutSender};
use crate::ssh::{SshTransport, SystemSshTransport};
use anyhow::{Result, anyhow};
use chrono::Utc;
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex as AsyncMutex, Semaphore};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const MAX_EVENTS: usize = 100;

pub type BoxFuture<'a, T> =
    std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;

pub trait Notifier: Send + Sync {
    fn is_available(&self) -> bool;
    fn publish(
        &self,
        title: String,
        body: String,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<()>>;
}

/// Real platform desktop notification publisher.
/// - Windows: publishes a WinRT Toast notification (falling back to a NotifyIcon balloon tip)
///   via a hidden PowerShell process (`CREATE_NO_WINDOW`) with title/body passed through env vars.
/// - macOS: publishes via `/usr/bin/osascript` (`display notification`).
/// - Other Unix: uses `notify-send` if present in `PATH`.
pub struct PlatformNotifier;

impl Notifier for PlatformNotifier {
    fn is_available(&self) -> bool {
        #[cfg(any(windows, target_os = "macos"))]
        {
            true
        }
        #[cfg(not(any(windows, target_os = "macos")))]
        {
            find_notify_send().is_some()
        }
    }

    fn publish(
        &self,
        title: String,
        body: String,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err(anyhow!(
                    "[MPT_COMMAND_CANCELLED] Desktop notification was cancelled."
                ));
            }
            publish_platform_notification(&title, &body, &cancel).await
        })
    }
}

#[cfg(windows)]
async fn publish_platform_notification(
    title: &str,
    body: &str,
    cancel: &CancellationToken,
) -> Result<()> {
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const PS_TOAST_SCRIPT: &str = r#"
$ErrorActionPreference = 'Stop'
$title = [string]$env:MPT_NOTIFY_TITLE
$body = [string]$env:MPT_NOTIFY_BODY
try {
    [Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime] | Out-Null
    [Windows.Data.Xml.Dom.XmlDocument, Windows.Data.Xml.Dom.XmlDocument, ContentType = WindowsRuntime] | Out-Null
    $escTitle = [System.Security.SecurityElement]::Escape($title)
    $escBody = [System.Security.SecurityElement]::Escape($body)
    $xml = New-Object Windows.Data.Xml.Dom.XmlDocument
    $xml.LoadXml("<toast><visual><binding template='ToastGeneric'><text>$escTitle</text><text>$escBody</text></binding></visual></toast>")
    $toast = [Windows.UI.Notifications.ToastNotification]::new($xml)
    $appId = 'MyPowerTools.Desktop'
    try {
        [Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier($appId).Show($toast)
    } catch {
        $fallbackId = '{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\WindowsPowerShell\v1.0\powershell.exe'
        [Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier($fallbackId).Show($toast)
    }
} catch {
    Add-Type -AssemblyName System.Windows.Forms
    Add-Type -AssemblyName System.Drawing
    $icon = New-Object System.Windows.Forms.NotifyIcon
    $icon.Icon = [System.Drawing.SystemIcons]::Information
    $icon.Visible = $true
    $icon.ShowBalloonTip(3000, $title, $body, [System.Windows.Forms.ToolTipIcon]::Info)
    Start-Sleep -Milliseconds 300
    $icon.Dispose()
}
"#;
    let ps_exe = std::env::var_os("SystemRoot")
        .map(|root| {
            PathBuf::from(root)
                .join("System32")
                .join("WindowsPowerShell")
                .join("v1.0")
                .join("powershell.exe")
        })
        .filter(|p| p.is_file())
        .unwrap_or_else(|| PathBuf::from("powershell.exe"));

    let mut cmd = tokio::process::Command::new(ps_exe);
    cmd.args([
        "-NoProfile",
        "-NonInteractive",
        "-ExecutionPolicy",
        "Bypass",
        "-Command",
        PS_TOAST_SCRIPT,
    ])
    .env("MPT_NOTIFY_TITLE", title)
    .env("MPT_NOTIFY_BODY", body)
    .stdin(std::process::Stdio::null())
    .stdout(std::process::Stdio::piped())
    .stderr(std::process::Stdio::piped())
    .kill_on_drop(true)
    .creation_flags(CREATE_NO_WINDOW);

    let child = cmd
        .spawn()
        .map_err(|e| anyhow!("Failed to launch Windows notification publisher: {e}"))?;
    let output = tokio::select! {
        biased;
        () = cancel.cancelled() => {
            return Err(anyhow!("[MPT_COMMAND_CANCELLED] Desktop notification was cancelled."));
        }
        res = tokio::time::timeout(Duration::from_secs(10), child.wait_with_output()) => {
            match res {
                Ok(Ok(out)) => out,
                Ok(Err(e)) => return Err(anyhow!("Windows notification publisher failed: {e}")),
                Err(_) => return Err(anyhow!("[MPT_COMMAND_TIMEOUT] Desktop notification timed out.")),
            }
        }
    };
    if output.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        Err(anyhow!(
            "Windows notification publisher exited with {}: {}",
            output.status,
            redact(stderr.trim())
        ))
    }
}

#[cfg(target_os = "macos")]
async fn publish_platform_notification(
    title: &str,
    body: &str,
    cancel: &CancellationToken,
) -> Result<()> {
    let mut cmd = tokio::process::Command::new("/usr/bin/osascript");
    cmd.args([
        "-e",
        "on run argv",
        "-e",
        "display notification (item 2 of argv) with title (item 1 of argv)",
        "-e",
        "end run",
        "--",
        title,
        body,
    ])
    .stdin(std::process::Stdio::null())
    .stdout(std::process::Stdio::null())
    .stderr(std::process::Stdio::piped())
    .kill_on_drop(true);

    let child = cmd
        .spawn()
        .map_err(|e| anyhow!("Failed to launch macOS notification publisher: {e}"))?;
    let output = tokio::select! {
        biased;
        () = cancel.cancelled() => {
            return Err(anyhow!("[MPT_COMMAND_CANCELLED] Desktop notification was cancelled."));
        }
        res = tokio::time::timeout(Duration::from_secs(10), child.wait_with_output()) => {
            match res {
                Ok(Ok(out)) => out,
                Ok(Err(e)) => return Err(anyhow!("macOS notification publisher failed: {e}")),
                Err(_) => return Err(anyhow!("[MPT_COMMAND_TIMEOUT] Desktop notification timed out.")),
            }
        }
    };
    if output.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        Err(anyhow!(
            "macOS notification publisher exited with {}: {}",
            output.status,
            redact(stderr.trim())
        ))
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
fn find_notify_send() -> Option<PathBuf> {
    let path_env = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_env) {
        let candidate = dir.join("notify-send");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

#[cfg(not(any(windows, target_os = "macos")))]
async fn publish_platform_notification(
    title: &str,
    body: &str,
    cancel: &CancellationToken,
) -> Result<()> {
    let Some(bin) = find_notify_send() else {
        return Err(anyhow!(
            "[MPT_RUNTIME_UNAVAILABLE] The desktop notification capability is unavailable."
        ));
    };
    let mut cmd = tokio::process::Command::new(bin);
    cmd.args(["--", title, body])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let child = cmd
        .spawn()
        .map_err(|e| anyhow!("Failed to launch notify-send: {e}"))?;
    let output = tokio::select! {
        biased;
        () = cancel.cancelled() => {
            return Err(anyhow!("[MPT_COMMAND_CANCELLED] Desktop notification was cancelled."));
        }
        res = tokio::time::timeout(Duration::from_secs(10), child.wait_with_output()) => {
            match res {
                Ok(Ok(out)) => out,
                Ok(Err(e)) => return Err(anyhow!("notify-send failed: {e}")),
                Err(_) => return Err(anyhow!("[MPT_COMMAND_TIMEOUT] Desktop notification timed out.")),
            }
        }
    };
    if output.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        Err(anyhow!(
            "notify-send exited with {}: {}",
            output.status,
            redact(stderr.trim())
        ))
    }
}

/// Unavailable notifier stub retained for explicit offline/disabled unit tests.
pub struct UnavailableNotifier;

impl Notifier for UnavailableNotifier {
    fn is_available(&self) -> bool {
        false
    }

    fn publish(
        &self,
        _title: String,
        _body: String,
        _cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<()>> {
        Box::pin(async {
            Err(anyhow!(
                "[MPT_RUNTIME_UNAVAILABLE] The desktop notification capability is unavailable."
            ))
        })
    }
}

pub struct Services {
    pub clipboard: Arc<dyn ClipboardImageProvider>,
    pub ssh: Arc<dyn SshTransport>,
    pub shortcuts: Arc<dyn ShortcutSender>,
    pub notifier: Arc<dyn Notifier>,
}

impl Services {
    pub fn real() -> Self {
        Self {
            clipboard: Arc::new(PlatformClipboardProvider),
            ssh: Arc::new(SystemSshTransport),
            shortcuts: Arc::new(PlatformShortcutSender),
            notifier: Arc::new(PlatformNotifier),
        }
    }
}

#[derive(Debug, Clone)]
struct ModuleEvent {
    seq: u64,
    kind: String,
    time: String,
    payload: Value,
}

pub struct RootState {
    root: PathBuf,
    services: Services,
    upload_gate: Arc<Semaphore>,
    history_gate: AsyncMutex<()>,
    settings: Mutex<(u64, Value)>,
    active_cancel: Mutex<Option<CancellationToken>>,
    shutdown_token: Mutex<CancellationToken>,
    disposed: AtomicBool,
    event_seq: AtomicU64,
    events: Mutex<VecDeque<ModuleEvent>>,
}

impl RootState {
    pub fn new(root: PathBuf, services: Services) -> Self {
        let _ = std::fs::create_dir_all(&root);
        let initial = read_settings_from_disk(&root);
        Self {
            root,
            services,
            upload_gate: Arc::new(Semaphore::new(1)),
            history_gate: AsyncMutex::new(()),
            settings: Mutex::new(initial),
            active_cancel: Mutex::new(None),
            shutdown_token: Mutex::new(CancellationToken::new()),
            disposed: AtomicBool::new(false),
            event_seq: AtomicU64::new(0),
            events: Mutex::new(VecDeque::new()),
        }
    }

    fn current_settings(&self) -> (u64, Value) {
        let disk = read_settings_from_disk(&self.root);
        let mut guard = self.settings.lock().unwrap_or_else(|e| e.into_inner());
        if disk.0 >= guard.0 {
            *guard = disk;
        }
        guard.clone()
    }

    fn set_settings(&self, revision: u64, values: Value) {
        let mut guard = self.settings.lock().unwrap_or_else(|e| e.into_inner());
        *guard = (revision, values);
    }

    fn shutdown_token(&self) -> CancellationToken {
        self.shutdown_token
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn publish_event(&self, kind: &str, mut payload: Value) {
        let seq = self.event_seq.fetch_add(1, Ordering::Relaxed) + 1;
        if let Some(obj) = payload.as_object_mut() {
            obj.entry("seq").or_insert_with(|| json!(seq));
        }
        let event = ModuleEvent {
            seq,
            kind: kind.to_string(),
            time: Utc::now().to_rfc3339(),
            payload,
        };
        let mut events = self.events.lock().unwrap_or_else(|e| e.into_inner());
        events.push_back(event);
        while events.len() > MAX_EVENTS {
            events.pop_front();
        }
    }

    fn publish_simple_event(&self, kind: &str, title: &str, message: &str) {
        self.publish_event(kind, json!({ "title": title, "message": message }));
    }

    pub fn shutdown(&self) {
        if self.disposed.swap(true, Ordering::SeqCst) {
            return;
        }
        self.shutdown_token().cancel();
        if let Some(tok) = self
            .active_cancel
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            tok.cancel();
        }
    }

    pub fn cancel_active(&self) -> bool {
        let guard = self.active_cancel.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(tok) = guard.as_ref() {
            tok.cancel();
            true
        } else {
            false
        }
    }

    async fn notify(&self, title: &str, body: &str, cancel: &CancellationToken) -> bool {
        if !self.services.notifier.is_available() {
            return false;
        }
        match self
            .services
            .notifier
            .publish(title.to_string(), body.to_string(), cancel.clone())
            .await
        {
            Ok(()) => true,
            Err(err) => {
                self.publish_simple_event(
                    "notification.failed",
                    "System notification failed",
                    &redact(&err.to_string()),
                );
                false
            }
        }
    }
}

static STATES: LazyLock<Mutex<HashMap<PathBuf, Arc<RootState>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn state_for(root: &Path) -> Arc<RootState> {
    let key = normalize_root_key(root);
    let mut map = STATES.lock().unwrap_or_else(|e| e.into_inner());
    map.entry(key.clone())
        .or_insert_with(|| Arc::new(RootState::new(key, Services::real())))
        .clone()
}

fn normalize_root_key(root: &Path) -> PathBuf {
    std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf())
}

pub async fn run(
    root: PathBuf,
    unit: String,
    cancel: CancellationToken,
) -> Result<()> {
    if !unit.is_empty() && unit != "paste-image" && unit != "paste-image.service" {
        return Err(anyhow!(
            "[MPT_NOT_FOUND] Unknown background unit '{unit}' for paste-image."
        ));
    }
    let state = state_for(&root);
    cancel.cancelled().await;
    state.cancel_active();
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
    // Allow explicit cancel/shutdown/re-init checks cleanly.
    if command.eq_ignore_ascii_case("paste-image.cancel") {
        let cancelled = state.cancel_active();
        return Ok(json!({ "cancelled": cancelled }));
    }
    if command.eq_ignore_ascii_case("paste-image.shutdown") {
        state.shutdown();
        return Ok(json!({ "state": "stopped" }));
    }

    if state.disposed.load(Ordering::SeqCst) {
        return Err(anyhow!(
            "[MPT_COMMAND_CANCELLED] Paste Image is shutting down."
        ));
    }

    let shutdown = state.shutdown_token();

    match command.to_ascii_lowercase().as_str() {
        "paste-image.inspect" => Ok(build_inspect_json(state)),
        "paste-image.history" => {
            let _guard = state.history_gate.lock().await;
            let history = read_history_core(&state.root).await;
            Ok(json!({
                "items": history.items,
                "historyReadError": history.read_failed,
            }))
        }
        "paste-image.clipboard.probe" => {
            if !state.services.clipboard.is_available() {
                return Err(anyhow!(
                    "[MPT_RUNTIME_UNAVAILABLE] The platform clipboard image provider is unavailable."
                ));
            }
            let cancel = shutdown.child_token();
            let image = state.services.clipboard.read_png(cancel).await?;
            Ok(json!({
                "Width": image.width,
                "Height": image.height,
                "SizeBytes": image.png_bytes.len(),
                "UsedNativePng": image.used_native_png,
            }))
        }
        "paste-image.clipboard.copy" => {
            if !state.services.clipboard.is_available() {
                return Err(anyhow!(
                    "[MPT_RUNTIME_UNAVAILABLE] The platform clipboard provider is unavailable."
                ));
            }
            let text = args
                .get("text")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow!("[MPT_VALIDATION_FAILED] Missing 'text' string."))?;
            let cancel = shutdown.child_token();
            state
                .services
                .clipboard
                .write_text(text.to_string(), cancel)
                .await?;
            Ok(json!({ "copied": true, "length": text.len() }))
        }
        "paste-image.paste" => {
            let (_, values) = state.current_settings();
            let cfg = read_settings_fields(&values);
            if let Some(text) = args.get("text").and_then(Value::as_str) {
                if !state.services.clipboard.is_available() {
                    return Err(anyhow!(
                        "[MPT_RUNTIME_UNAVAILABLE] The platform clipboard provider is unavailable."
                    ));
                }
                state
                    .services
                    .clipboard
                    .write_text(text.to_string(), shutdown.child_token())
                    .await?;
            }
            let gesture = args
                .get("shortcut")
                .and_then(Value::as_str)
                .map(str::trim)
                .map(ToString::to_string)
                .unwrap_or_else(|| cfg.after_upload_shortcut.clone());
            let state_ref = state.clone();
            let cancel = shutdown.child_token();
            let start = Instant::now();
            let profile = tokio::task::spawn_blocking(move || {
                send_after_upload_shortcut(&state_ref, &gesture, start, &cancel)
            })
            .await
            .map_err(|e| anyhow!("Paste shortcut task failed: {e}"))?;
            Ok(json!({
                "shortcut": profile.gesture,
                "attempted": profile.attempted,
                "sent": profile.sent,
                "state": profile.state,
                "message": profile.message,
                "milliseconds": round2(profile.ms),
            }))
        }
        "paste-image.notification.test" => {
            let cancel = shutdown.child_token();
            let published = state
                .notify("Paste Image 通知测试", "系统通知已启用。", &cancel)
                .await;
            if published {
                Ok(json!({ "message": "System notification published." }))
            } else {
                Err(anyhow!(
                    "[MPT_RUNTIME_UNAVAILABLE] The desktop notification capability is unavailable."
                ))
            }
        }
        "paste-image.settings.get" => {
            let (rev, values) = state.current_settings();
            Ok(json!({
                "moduleId": "paste-image",
                "revision": rev,
                "values": values,
                "schema": settings_schema_json(),
            }))
        }
        "paste-image.settings.validate" => {
            let (_, current) = state.current_settings();
            let patch = args.get("patch").unwrap_or(&args);
            let merged = merge_json(&current, patch);
            let messages = validate_settings_json(&merged);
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
        "paste-image.settings.set" => {
            let (rev, current) = state.current_settings();
            let patch = args
                .get("values")
                .or_else(|| args.get("patch"))
                .unwrap_or(&args);
            let merged = merge_json(&default_settings_json(), &merge_json(&current, patch));
            let messages = validate_settings_json(&merged);
            if !messages.is_empty() {
                return Err(anyhow!("[MPT_VALIDATION_FAILED] {}", messages.join("; ")));
            }
            let next_rev = rev + 1;
            write_settings_to_disk(&state.root, next_rev, &merged).await?;
            state.set_settings(next_rev, merged.clone());
            Ok(json!({
                "moduleId": "paste-image",
                "revision": next_rev,
                "applyState": "applied",
                "values": merged,
            }))
        }
        "paste-image.events" => {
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
                        "payload": ev.payload,
                    })
                })
                .collect();
            Ok(json!({ "events": items }))
        }
        "paste-image.upload" => handle_upload(state, args, shutdown).await,
        _ => Err(anyhow!(
            "[MPT_NOT_FOUND] Command '{command}' is not implemented by Paste Image."
        )),
    }
}

fn build_inspect_json(state: &RootState) -> Value {
    let (_, values) = state.current_settings();
    let cfg = read_settings_fields(&values);
    let ssh_path = state.services.ssh.find_executable();
    let clipboard_ok = state.services.clipboard.is_available();
    let destination_valid =
        is_valid_host(&cfg.remote_host) && is_valid_remote_directory(&cfg.remote_directory);
    let destination_message = if cfg.remote_host.trim().is_empty() {
        "未配置远程主机，请在 All tools → Paste Image → Settings 中填写 SSH 主机。"
            .to_string()
    } else {
        format!("{}:{}", cfg.remote_host, cfg.remote_directory)
    };

    let checks = vec![
        json!({
            "Id": "openssh.ssh",
            "Label": "OpenSSH ssh",
            "Ok": ssh_path.is_some(),
            "Message": if ssh_path.is_some() { "Available." } else { "The system OpenSSH client was not found." },
        }),
        json!({
            "Id": "clipboard.native",
            "Label": "Native clipboard",
            "Ok": clipboard_ok,
            "Message": if clipboard_ok { "Available." } else { "The platform clipboard image provider is unavailable." },
        }),
        json!({
            "Id": "destination.valid",
            "Label": "Remote destination",
            "Ok": destination_valid,
            "Message": destination_message,
        }),
    ];

    let failed_messages: Vec<&str> = checks
        .iter()
        .filter(|c| !c.get("Ok").and_then(Value::as_bool).unwrap_or(false))
        .filter_map(|c| c.get("Message").and_then(Value::as_str))
        .collect();
    let ready = failed_messages.is_empty();
    let summary = if ready {
        format!(
            "Ready to upload clipboard images to {}:{}.",
            cfg.remote_host, cfg.remote_directory
        )
    } else {
        failed_messages.join("; ")
    };

    json!({
        "State": if ready { "running" } else { "degraded" },
        "Summary": summary,
        "remoteHost": cfg.remote_host,
        "remoteDirectory": cfg.remote_directory,
        "uploadTimeoutSeconds": cfg.upload_timeout_seconds,
        "uploadShortcut": cfg.upload_shortcut,
        "afterUploadShortcut": cfg.after_upload_shortcut,
        "enabled": cfg.enabled,
        "keyboardShortcutAvailable": state.services.shortcuts.is_available(),
        "sshPath": ssh_path.map(|p| p.display().to_string()),
        "checks": checks,
    })
}

async fn handle_upload(
    state: &Arc<RootState>,
    args: Value,
    shutdown: CancellationToken,
) -> Result<Value> {
    let command_started = Utc::now();
    let profile_start = Instant::now();
    let upload_cancel = shutdown.child_token();

    {
        let mut active = state
            .active_cancel
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *active = Some(upload_cancel.clone());
    }

    struct ActiveGuard<'a>(&'a RootState);
    impl Drop for ActiveGuard<'_> {
        fn drop(&mut self) {
            let mut active = self
                .0
                .active_cancel
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            *active = None;
        }
    }
    let _active_guard = ActiveGuard(state);

    let outcome = run_upload_inner(state, &args, command_started, profile_start, &upload_cancel)
        .await;

    match outcome {
        Ok(val) => Ok(val),
        Err(err) => {
            let msg = redact(&err.to_string());
            if upload_cancel.is_cancelled() || shutdown.is_cancelled() {
                state.publish_simple_event(
                    "upload.failed",
                    "Image upload cancelled",
                    "The clipboard image upload was cancelled.",
                );
                let _ = state
                    .notify("Paste Image 已取消", "剪贴板图片上传已取消。", &shutdown)
                    .await;
                Err(anyhow!(
                    "[MPT_COMMAND_CANCELLED] Clipboard image upload was cancelled."
                ))
            } else {
                state.publish_simple_event("upload.failed", "Image upload failed", &msg);
                let friendly = friendly_notification_message(&msg);
                let _ = state
                    .notify("Paste Image 上传失败", friendly, &shutdown)
                    .await;
                Err(err)
            }
        }
    }
}

async fn run_upload_inner(
    state: &Arc<RootState>,
    args: &Value,
    command_started: chrono::DateTime<Utc>,
    profile_start: Instant,
    cancel: &CancellationToken,
) -> Result<Value> {
    if !state.services.clipboard.is_available() {
        return Err(anyhow!(
            "[MPT_RUNTIME_UNAVAILABLE] The platform clipboard image provider is unavailable."
        ));
    }
    let ssh_path = state.services.ssh.find_executable().ok_or_else(|| {
        anyhow!("[MPT_RUNTIME_UNAVAILABLE] The system OpenSSH client was not found.")
    })?;

    let (_, values) = state.current_settings();
    let cfg = read_settings_fields(&values);
    if !cfg.enabled {
        return Err(anyhow!(
            "[MPT_VALIDATION_FAILED] Paste Image is disabled in settings."
        ));
    }
    let remote_dir = normalize_remote_directory(&cfg.remote_directory);
    if !is_valid_host(&cfg.remote_host) || !is_valid_remote_directory(&remote_dir) {
        return Err(anyhow!(
            "[MPT_VALIDATION_FAILED] The configured SSH host or remote directory is invalid."
        ));
    }

    let timeout_secs = cfg.upload_timeout_seconds.clamp(5, 300);
    let file_name = format!(
        "paste-image-{}-{}.png",
        Utc::now().format("%Y%m%d-%H%M%S%3f"),
        Uuid::new_v4().simple()
    );
    let remote_path = if remote_dir == "/" {
        format!("/{file_name}")
    } else {
        format!("{remote_dir}/{file_name}")
    };

    let gate_requested_ms = elapsed_ms(profile_start);
    let _permit = state.upload_gate.clone().try_acquire_owned().map_err(|_| {
        anyhow!("[MPT_RUNTIME_UNAVAILABLE] A clipboard image upload is already running.")
    })?;
    let gate_acquired_ms = elapsed_ms(profile_start);

    let deadline = Duration::from_secs(timeout_secs as u64);
    let op_cancel = cancel.child_token();
    let timer_cancel = op_cancel.clone();
    let timeout_task = tokio::spawn(async move {
        tokio::select! {
            biased;
            () = timer_cancel.cancelled() => false,
            () = tokio::time::sleep(deadline) => {
                timer_cancel.cancel();
                true
            }
        }
    });

    struct TimerGuard {
        cancel: CancellationToken,
        task: tokio::task::JoinHandle<bool>,
    }
    impl Drop for TimerGuard {
        fn drop(&mut self) {
            self.cancel.cancel();
            self.task.abort();
        }
    }
    let timer_guard = TimerGuard {
        cancel: op_cancel.clone(),
        task: timeout_task,
    };

    let capture_started_ms = elapsed_ms(profile_start);
    let capture_cancel = op_cancel.clone();
    let image = tokio::select! {
        biased;
        () = op_cancel.cancelled() => {
            if cancel.is_cancelled() {
                return Err(anyhow!("[MPT_COMMAND_CANCELLED] Clipboard image upload was cancelled."));
            }
            return Err(anyhow!("[MPT_COMMAND_TIMEOUT] Clipboard image upload exceeded {timeout_secs} seconds."));
        }
        res = state.services.clipboard.read_png(capture_cancel) => res?,
    };
    let capture_completed_ms = elapsed_ms(profile_start);

    let ssh_profile = tokio::select! {
        biased;
        () = op_cancel.cancelled() => {
            if cancel.is_cancelled() {
                return Err(anyhow!("[MPT_COMMAND_CANCELLED] Clipboard image upload was cancelled."));
            }
            return Err(anyhow!("[MPT_COMMAND_TIMEOUT] Clipboard image upload exceeded {timeout_secs} seconds."));
        }
        res = state.services.ssh.upload(
            ssh_path,
            cfg.remote_host.clone(),
            remote_dir.clone(),
            remote_path.clone(),
            image.png_bytes.clone(),
            timeout_secs,
            profile_start,
            op_cancel.clone(),
        ) => res?,
    };

    tokio::select! {
        biased;
        () = op_cancel.cancelled() => {
            if cancel.is_cancelled() {
                return Err(anyhow!("[MPT_COMMAND_CANCELLED] Clipboard image upload was cancelled."));
            }
            return Err(anyhow!("[MPT_COMMAND_TIMEOUT] Clipboard image upload exceeded {timeout_secs} seconds."));
        }
        res = state.services.clipboard.write_text(remote_path.clone(), op_cancel.clone()) => res?,
    }
    let clipboard_write_ms = elapsed_ms(profile_start);

    // Transfer and clipboard replacement succeeded; disarm the upload timeout before writing
    // local preview/history records.
    drop(timer_guard);

    let preview_dir = state.root.join("history");
    tokio::fs::create_dir_all(&preview_dir).await?;
    let preview_path = preview_dir.join(&file_name);
    tokio::fs::write(&preview_path, &image.png_bytes).await?;
    let preview_write_ms = elapsed_ms(profile_start);

    let item = UploadHistoryItem {
        remote_path: remote_path.clone(),
        local_preview_path: preview_path.display().to_string(),
        uploaded_at: Utc::now(),
        width: image.width,
        height: image.height,
        size_bytes: image.png_bytes.len() as i64,
    };
    {
        let _guard = state.history_gate.lock().await;
        let _ = add_history_item(&state.root, item.clone()).await?;
    }
    let history_write_ms = elapsed_ms(profile_start);

    let shortcut = {
        let state_ref = state.clone();
        let gesture = cfg.after_upload_shortcut.clone();
        let tok = cancel.clone();
        tokio::task::spawn_blocking(move || {
            send_after_upload_shortcut(&state_ref, &gesture, profile_start, &tok)
        })
        .await
        .unwrap_or_else(|e| ShortcutProfile {
            gesture: cfg.after_upload_shortcut.clone(),
            attempted: true,
            sent: false,
            state: "failed".to_string(),
            message: redact(&e.to_string()),
            ms: 0.0,
        })
    };
    let total_ms = elapsed_ms(profile_start);

    let payload = json!({
        "title": "Image uploaded",
        "message": format!("Path copied: {}", item.remote_path),
        "output": item.remote_path,
        "remotePath": item.remote_path,
        "localPreviewPath": item.local_preview_path,
        "uploadedAt": item.uploaded_at.to_rfc3339(),
        "width": item.width,
        "height": item.height,
        "sizeBytes": item.size_bytes,
        "profileId": args
            .get("profileId")
            .or_else(|| args.get("__mptInvocationId"))
            .and_then(Value::as_str)
            .unwrap_or(""),
        "hotkeyReceivedUtc": args.get("__mptHotkeyReceivedUtc").and_then(Value::as_str).unwrap_or(""),
        "commandDispatchUtc": args.get("__mptCommandDispatchUtc").and_then(Value::as_str).unwrap_or(""),
        "commandStartedUtc": command_started.to_rfc3339(),
        "moduleEventPublishedUtc": Utc::now().to_rfc3339(),
        "afterUploadShortcut": shortcut.gesture,
        "afterUploadShortcutAttempted": shortcut.attempted,
        "afterUploadShortcutSent": shortcut.sent,
        "afterUploadShortcutState": shortcut.state,
        "afterUploadShortcutMessage": shortcut.message,
        "afterUploadShortcutMilliseconds": round2(shortcut.ms),
        "uploadGateRequestedMilliseconds": round2(gate_requested_ms),
        "uploadGateAcquiredMilliseconds": round2(gate_acquired_ms),
        "captureStartedMilliseconds": round2(capture_started_ms),
        "captureCompletedMilliseconds": round2(capture_completed_ms),
        "sshProcessStartedMilliseconds": round2(ssh_profile.process_started_ms),
        "sshStdinWrittenMilliseconds": round2(ssh_profile.stdin_written_ms),
        "sshProcessExitedMilliseconds": round2(ssh_profile.process_exited_ms),
        "clipboardWriteCompletedMilliseconds": round2(clipboard_write_ms),
        "previewWriteCompletedMilliseconds": round2(preview_write_ms),
        "historyWriteCompletedMilliseconds": round2(history_write_ms),
        "moduleEventPublishedMilliseconds": round2(total_ms),
        "captureMilliseconds": round2(capture_completed_ms - capture_started_ms),
        "transferMilliseconds": round2(ssh_profile.process_exited_ms - ssh_profile.process_started_ms),
        "totalMilliseconds": round2(total_ms),
        "usedNativePng": image.used_native_png,
    });

    state.publish_event("upload.alert", payload.clone());
    persist_profile(&state.root, &payload).await;
    let _ = state
        .notify(
            "Paste Image 上传成功",
            &format!("远端路径已复制：{}", item.remote_path),
            cancel,
        )
        .await;
    Ok(payload)
}

struct ShortcutProfile {
    gesture: String,
    attempted: bool,
    sent: bool,
    state: String,
    message: String,
    ms: f64,
}

fn send_after_upload_shortcut(
    state: &RootState,
    gesture: &str,
    profile_start: Instant,
    cancel: &CancellationToken,
) -> ShortcutProfile {
    if gesture.trim().is_empty() {
        return ShortcutProfile {
            gesture: String::new(),
            attempted: false,
            sent: false,
            state: "disabled".to_string(),
            message: "After-upload shortcut is disabled.".to_string(),
            ms: 0.0,
        };
    }
    if !state.services.shortcuts.is_available() {
        return ShortcutProfile {
            gesture: gesture.to_string(),
            attempted: false,
            sent: false,
            state: "unavailable".to_string(),
            message: "The keyboard shortcut capability is unavailable on this platform."
                .to_string(),
            ms: 0.0,
        };
    }
    let start = elapsed_ms(profile_start);
    match state.services.shortcuts.send(gesture, cancel) {
        Ok(res) => ShortcutProfile {
            gesture: gesture.to_string(),
            attempted: true,
            sent: res.success,
            state: res.state,
            message: res.message,
            ms: elapsed_ms(profile_start) - start,
        },
        Err(err) => ShortcutProfile {
            gesture: gesture.to_string(),
            attempted: true,
            sent: false,
            state: "failed".to_string(),
            message: redact(&err.to_string()),
            ms: elapsed_ms(profile_start) - start,
        },
    }
}

async fn persist_profile(root: &Path, payload: &Value) {
    let mut profile = payload.clone();
    let trigger_path = root.join("profile-trigger.json");
    if let Ok(text) = tokio::fs::read_to_string(&trigger_path).await
        && let Ok(Value::Object(trigger)) = serde_json::from_str::<Value>(&text)
        && let Some(obj) = profile.as_object_mut()
    {
        for (k, v) in trigger {
            obj.insert(k, v);
        }
    }
    if let Some(obj) = profile.as_object_mut() {
        obj.insert(
            "profileTraceWrittenUtc".to_string(),
            json!(Utc::now().to_rfc3339()),
        );
    }
    if let Ok(content) = serde_json::to_string_pretty(&profile) {
        let _ = write_file_atomically(&root.join("latest-upload-profile.json"), content.as_bytes())
            .await;
    }
}

fn friendly_notification_message(message: &str) -> &str {
    if message
        .to_ascii_lowercase()
        .contains("no image is available in the clipboard")
    {
        "剪贴板中没有图片，请先复制一张图片。"
    } else {
        message
    }
}

fn elapsed_ms(start: Instant) -> f64 {
    start.elapsed().as_secs_f64() * 1000.0
}

fn round2(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clipboard::{ClipboardImagePayload, has_png_signature, read_png_dimensions};
    use crate::settings::{is_valid_host, is_valid_remote_directory};
    use crate::shortcut::{KeyboardShortcutGesture, ShortcutResult};
    use crate::ssh::{SshTransferProfile, build_ssh_args, validate_openssh_path};
    use std::sync::atomic::AtomicUsize;

    const ONE_BY_ONE_PNG: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, b'I', b'H', b'D',
        b'R', 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90,
        0x77, 0x53, 0xDE, 0x00, 0x00, 0x00, 0x0C, b'I', b'D', b'A', b'T', 0x78, 0x9C, 0x63, 0xF8,
        0xCF, 0xC0, 0x00, 0x00, 0x03, 0x01, 0x01, 0x00, 0xC9, 0xFE, 0x92, 0xEF, 0x00, 0x00, 0x00,
        0x00, b'I', b'E', b'N', b'D', 0xAE, 0x42, 0x60, 0x82,
    ];

    struct FakeClipboard {
        attempts: AtomicUsize,
        block_first: bool,
        written: Mutex<Vec<String>>,
        read_error: Option<String>,
    }

    impl FakeClipboard {
        fn ok() -> Self {
            Self {
                attempts: AtomicUsize::new(0),
                block_first: false,
                written: Mutex::new(Vec::new()),
                read_error: None,
            }
        }
    }

    impl ClipboardImageProvider for FakeClipboard {
        fn is_available(&self) -> bool {
            true
        }

        fn read_png(
            &self,
            cancel: CancellationToken,
        ) -> BoxFuture<'_, Result<ClipboardImagePayload>> {
            let attempt = self.attempts.fetch_add(1, Ordering::SeqCst) + 1;
            let block = self.block_first && attempt == 1;
            let err = self.read_error.clone();
            Box::pin(async move {
                if block {
                    cancel.cancelled().await;
                    return Err(anyhow!("cancelled"));
                }
                if let Some(msg) = err {
                    return Err(anyhow!("{msg}"));
                }
                Ok(ClipboardImagePayload {
                    png_bytes: ONE_BY_ONE_PNG.to_vec(),
                    width: 1,
                    height: 1,
                    used_native_png: true,
                })
            })
        }

        fn write_text(
            &self,
            value: String,
            _cancel: CancellationToken,
        ) -> BoxFuture<'_, Result<()>> {
            self.written
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(value);
            Box::pin(async { Ok(()) })
        }
    }

    struct FakeSsh {
        calls: AtomicUsize,
        fake_path: PathBuf,
        last_bytes: Mutex<Vec<u8>>,
        last_dest: Mutex<String>,
    }

    impl SshTransport for FakeSsh {
        fn find_executable(&self) -> Option<PathBuf> {
            Some(self.fake_path.clone())
        }

        fn upload(
            &self,
            _ssh_path: PathBuf,
            host: String,
            _remote_dir: String,
            remote_path: String,
            png_bytes: Vec<u8>,
            _timeout_seconds: i64,
            profile_start: Instant,
            _cancel: CancellationToken,
        ) -> BoxFuture<'_, Result<SshTransferProfile>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            *self.last_bytes.lock().unwrap_or_else(|e| e.into_inner()) = png_bytes;
            *self.last_dest.lock().unwrap_or_else(|e| e.into_inner()) =
                format!("{host}:{remote_path}");
            let ms = profile_start.elapsed().as_secs_f64() * 1000.0;
            Box::pin(async move {
                Ok(SshTransferProfile {
                    process_started_ms: ms,
                    stdin_written_ms: ms,
                    process_exited_ms: ms,
                })
            })
        }
    }

    struct FakeShortcuts {
        sent: Mutex<Vec<String>>,
    }

    impl ShortcutSender for FakeShortcuts {
        fn is_available(&self) -> bool {
            true
        }

        fn send(&self, gesture: &str, _cancel: &CancellationToken) -> Result<ShortcutResult> {
            self.sent
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(gesture.to_string());
            Ok(ShortcutResult {
                success: true,
                state: "sent".to_string(),
                message: format!("Sent '{gesture}'"),
            })
        }
    }

    struct FakeNotifier {
        entered: Arc<tokio::sync::Notify>,
        block: bool,
        messages: Mutex<Vec<(String, String)>>,
    }

    impl Notifier for FakeNotifier {
        fn is_available(&self) -> bool {
            true
        }

        fn publish(
            &self,
            title: String,
            body: String,
            cancel: CancellationToken,
        ) -> BoxFuture<'_, Result<()>> {
            self.messages
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((title, body));
            let entered = self.entered.clone();
            let block = self.block;
            Box::pin(async move {
                entered.notify_waiters();
                if block {
                    cancel.cancelled().await;
                    return Err(anyhow!("notification cancelled"));
                }
                Ok(())
            })
        }
    }

    #[test]
    fn validates_hosts_directories_and_shortcuts() {
        assert!(is_valid_host("chris"));
        assert!(is_valid_host("user@host-1.example.com"));
        assert!(!is_valid_host(""));
        assert!(!is_valid_host("-oProxyCommand=bad"));
        assert!(!is_valid_host("host with spaces"));
        assert!(!is_valid_host("host;rm -rf /"));

        assert!(is_valid_remote_directory("/tmp"));
        assert!(is_valid_remote_directory("/"));
        assert!(is_valid_remote_directory("/var/tmp/mpt_images"));
        assert!(!is_valid_remote_directory("tmp"));
        assert!(!is_valid_remote_directory("/tmp/../etc"));
        assert!(!is_valid_remote_directory("/tmp/has space"));
        assert!(!is_valid_remote_directory("/tmp/$(id)"));

        let g = KeyboardShortcutGesture::parse("command+shift+v", false).unwrap();
        assert_eq!(g.normalized, "Shift+Win+V");
        assert!(KeyboardShortcutGesture::parse("v", true).is_err());
        assert_eq!(
            KeyboardShortcutGesture::parse("esc", false)
                .unwrap()
                .normalized,
            "Escape"
        );
    }

    #[test]
    fn redacts_secrets_and_pairing_links() {
        let input = r#"{"apiKey":"abc123","password":"secret"} token=mysecret mpt://pair/XYZ_12"#;
        let out = redact(input);
        assert!(!out.contains("abc123"));
        assert!(!out.contains("mysecret"));
        assert!(!out.contains("XYZ_12"));
        assert!(out.contains("mpt://connection/****"));
    }

    #[test]
    fn parses_png_signature_and_dimensions() {
        assert!(has_png_signature(ONE_BY_ONE_PNG));
        assert_eq!(read_png_dimensions(ONE_BY_ONE_PNG).unwrap(), (1, 1));
        assert!(!has_png_signature(b"not a png"));
        assert!(read_png_dimensions(b"not a png").is_err());
    }

    #[test]
    fn builds_structured_openssh_args() {
        let args = build_ssh_args("chris", "/tmp", "/tmp/a.png", 90);
        assert!(args.contains(&"-T".to_string()));
        assert!(args.contains(&"BatchMode=yes".to_string()));
        assert!(args.contains(&"ConnectTimeout=30".to_string()));
        assert!(args.contains(&"ClearAllForwardings=yes".to_string()));
        assert!(args.contains(&"LogLevel=ERROR".to_string()));
        assert_eq!(args.last().unwrap(), "mkdir -p -- /tmp && cat > /tmp/a.png");
    }

    #[test]
    fn rejects_missing_or_symlink_openssh_path() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("ssh");
        std::fs::write(&real, b"stub").unwrap();
        assert_eq!(validate_openssh_path(&real), Some(real.clone()));
        assert!(validate_openssh_path(&dir.path().join("missing")).is_none());
        #[cfg(unix)]
        {
            let link = dir.path().join("ssh-link");
            std::os::unix::fs::symlink(&real, &link).unwrap();
            assert!(validate_openssh_path(&link).is_none());
        }
    }

    #[tokio::test]
    async fn full_upload_flow_writes_clipboard_preview_history_and_sends_shortcut() {
        let dir = tempfile::tempdir().unwrap();
        let clipboard = Arc::new(FakeClipboard::ok());
        let ssh = Arc::new(FakeSsh {
            calls: AtomicUsize::new(0),
            fake_path: dir.path().join("ssh"),
            last_bytes: Mutex::new(Vec::new()),
            last_dest: Mutex::new(String::new()),
        });
        let shortcuts = Arc::new(FakeShortcuts {
            sent: Mutex::new(Vec::new()),
        });
        let notifier = Arc::new(FakeNotifier {
            entered: Arc::new(tokio::sync::Notify::new()),
            block: false,
            messages: Mutex::new(Vec::new()),
        });
        let state = Arc::new(RootState::new(
            dir.path().to_path_buf(),
            Services {
                clipboard: clipboard.clone(),
                ssh: ssh.clone(),
                shortcuts: shortcuts.clone(),
                notifier: notifier.clone(),
            },
        ));

        let inspect = execute_with_state(&state, "paste-image.inspect", json!({}))
            .await
            .unwrap();
        assert_eq!(inspect["State"], "running");
        assert_eq!(inspect["remoteHost"], "chris");
        assert_eq!(inspect["remoteDirectory"], "/tmp");

        let upload = execute_with_state(&state, "paste-image.upload", json!({}))
            .await
            .unwrap();
        let remote_path = upload["remotePath"].as_str().unwrap();
        assert!(remote_path.starts_with("/tmp/paste-image-"));
        assert!(remote_path.ends_with(".png"));
        assert_eq!(ssh.calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            *ssh.last_bytes.lock().unwrap_or_else(|e| e.into_inner()),
            ONE_BY_ONE_PNG
        );
        assert_eq!(
            *clipboard.written.lock().unwrap_or_else(|e| e.into_inner()),
            vec![remote_path.to_string()]
        );
        assert_eq!(
            *shortcuts.sent.lock().unwrap_or_else(|e| e.into_inner()),
            vec!["Ctrl+Shift+V".to_string()]
        );
        assert_eq!(upload["afterUploadShortcutSent"], true);

        let preview_path = PathBuf::from(upload["localPreviewPath"].as_str().unwrap());
        assert!(preview_path.exists());
        assert!(dir.path().join("latest-upload-profile.json").exists());

        let history = execute_with_state(&state, "paste-image.history", json!({}))
            .await
            .unwrap();
        let items = history["items"].as_array().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["RemotePath"], remote_path);
        assert_eq!(items[0]["Width"], 1);
        assert_eq!(items[0]["Height"], 1);
    }

    #[tokio::test]
    async fn history_retains_twenty_items_and_never_overwrites_corrupt_file() {
        let dir = tempfile::tempdir().unwrap();
        let history_dir = dir.path().join("history");
        std::fs::create_dir_all(&history_dir).unwrap();

        let mut first_preview = PathBuf::new();
        for i in 0..22 {
            let preview = history_dir.join(format!("p{i}.png"));
            std::fs::write(&preview, ONE_BY_ONE_PNG).unwrap();
            if i == 0 {
                first_preview = preview.clone();
            }
            let item = UploadHistoryItem {
                remote_path: format!("/tmp/img-{i}.png"),
                local_preview_path: preview.display().to_string(),
                uploaded_at: Utc::now(),
                width: 1,
                height: 1,
                size_bytes: ONE_BY_ONE_PNG.len() as i64,
            };
            assert!(add_history_item(dir.path(), item).await.unwrap());
        }
        let read = read_history_core(dir.path()).await;
        assert!(!read.read_failed);
        assert_eq!(read.items.len(), 20);
        assert_eq!(read.items[0].remote_path, "/tmp/img-21.png");
        assert!(!first_preview.exists());

        let corrupt_path = dir.path().join("upload-history.json");
        std::fs::write(&corrupt_path, b"{not json").unwrap();
        let extra = UploadHistoryItem {
            remote_path: "/tmp/extra.png".to_string(),
            local_preview_path: String::new(),
            uploaded_at: Utc::now(),
            width: 1,
            height: 1,
            size_bytes: 1,
        };
        assert!(!add_history_item(dir.path(), extra).await.unwrap());
        assert_eq!(std::fs::read_to_string(&corrupt_path).unwrap(), "{not json");
    }

    #[tokio::test]
    async fn settings_validate_and_persist_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let state = Arc::new(RootState::new(
            dir.path().to_path_buf(),
            Services {
                clipboard: Arc::new(FakeClipboard::ok()),
                ssh: Arc::new(FakeSsh {
                    calls: AtomicUsize::new(0),
                    fake_path: dir.path().join("ssh"),
                    last_bytes: Mutex::new(Vec::new()),
                    last_dest: Mutex::new(String::new()),
                }),
                shortcuts: Arc::new(FakeShortcuts {
                    sent: Mutex::new(Vec::new()),
                }),
                notifier: Arc::new(UnavailableNotifier),
            },
        ));

        let bad = execute_with_state(
            &state,
            "paste-image.settings.validate",
            json!({ "remoteHost": "-bad", "remoteDirectory": "../etc", "uploadTimeoutSeconds": 2 }),
        )
        .await
        .unwrap();
        assert_eq!(bad["valid"], false);
        assert_eq!(bad["error"]["code"], "MPT_VALIDATION_FAILED");

        let saved = execute_with_state(
            &state,
            "paste-image.settings.set",
            json!({
                "values": {
                    "remoteHost": "devbox",
                    "remoteDirectory": "/var/tmp/shots",
                    "uploadTimeoutSeconds": 45,
                    "afterUploadShortcut": ""
                }
            }),
        )
        .await
        .unwrap();
        assert_eq!(saved["revision"], 2);
        assert_eq!(saved["values"]["remoteHost"], "devbox");
        assert_eq!(saved["values"]["afterUploadShortcut"], "");

        let read_back = execute_with_state(&state, "paste-image.settings.get", json!({}))
            .await
            .unwrap();
        assert_eq!(read_back["revision"], 2);
        assert_eq!(read_back["values"]["remoteDirectory"], "/var/tmp/shots");
        assert_eq!(read_back["values"]["uploadTimeoutSeconds"], 45);
    }

    #[tokio::test]
    async fn shutdown_releases_inflight_error_notification_and_rejects_later_commands() {
        let dir = tempfile::tempdir().unwrap();
        let entered = Arc::new(tokio::sync::Notify::new());
        let state = Arc::new(RootState::new(
            dir.path().to_path_buf(),
            Services {
                clipboard: Arc::new(FakeClipboard {
                    attempts: AtomicUsize::new(0),
                    block_first: false,
                    written: Mutex::new(Vec::new()),
                    read_error: Some("clipboard held by another process".to_string()),
                }),
                ssh: Arc::new(FakeSsh {
                    calls: AtomicUsize::new(0),
                    fake_path: dir.path().join("ssh"),
                    last_bytes: Mutex::new(Vec::new()),
                    last_dest: Mutex::new(String::new()),
                }),
                shortcuts: Arc::new(FakeShortcuts {
                    sent: Mutex::new(Vec::new()),
                }),
                notifier: Arc::new(FakeNotifier {
                    entered: entered.clone(),
                    block: true,
                    messages: Mutex::new(Vec::new()),
                }),
            },
        ));

        let s = state.clone();
        let task = tokio::spawn(async move {
            execute_with_state(&s, "paste-image.upload", json!({})).await
        });
        tokio::time::timeout(Duration::from_secs(3), entered.notified())
            .await
            .unwrap();

        state.shutdown();
        let res = tokio::time::timeout(Duration::from_secs(3), task)
            .await
            .unwrap()
            .unwrap();
        assert!(res.is_err());

        let next = execute_with_state(&state, "paste-image.inspect", json!({}))
            .await
            .unwrap_err();
        assert!(next.to_string().contains("MPT_COMMAND_CANCELLED"));
    }

    #[tokio::test]
    async fn cancel_releases_upload_gate_for_next_attempt() {
        let dir = tempfile::tempdir().unwrap();
        let clipboard = Arc::new(FakeClipboard {
            attempts: AtomicUsize::new(0),
            block_first: true,
            written: Mutex::new(Vec::new()),
            read_error: Some("clipboard held by another process".to_string()),
        });
        let state = Arc::new(RootState::new(
            dir.path().to_path_buf(),
            Services {
                clipboard: clipboard.clone(),
                ssh: Arc::new(FakeSsh {
                    calls: AtomicUsize::new(0),
                    fake_path: dir.path().join("ssh"),
                    last_bytes: Mutex::new(Vec::new()),
                    last_dest: Mutex::new(String::new()),
                }),
                shortcuts: Arc::new(FakeShortcuts {
                    sent: Mutex::new(Vec::new()),
                }),
                notifier: Arc::new(UnavailableNotifier),
            },
        ));

        let s = state.clone();
        let first = tokio::spawn(async move {
            execute_with_state(&s, "paste-image.upload", json!({})).await
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(state.cancel_active());
        let first_err = first.await.unwrap().unwrap_err();
        assert!(first_err.to_string().contains("MPT_COMMAND_CANCELLED"));

        let second_err = execute_with_state(&state, "paste-image.upload", json!({}))
            .await
            .unwrap_err();
        assert_eq!(clipboard.attempts.load(Ordering::SeqCst), 2);
        assert!(second_err.to_string().contains("clipboard held"));
    }

    #[tokio::test]
    async fn clipboard_copy_paste_probe_and_profile_id_work() {
        let dir = tempfile::tempdir().unwrap();
        let clipboard = Arc::new(FakeClipboard::ok());
        let ssh = Arc::new(FakeSsh {
            calls: AtomicUsize::new(0),
            fake_path: dir.path().join("ssh"),
            last_bytes: Mutex::new(Vec::new()),
            last_dest: Mutex::new(String::new()),
        });
        let shortcuts = Arc::new(FakeShortcuts {
            sent: Mutex::new(Vec::new()),
        });
        let state = Arc::new(RootState::new(
            dir.path().to_path_buf(),
            Services {
                clipboard: clipboard.clone(),
                ssh,
                shortcuts: shortcuts.clone(),
                notifier: Arc::new(UnavailableNotifier),
            },
        ));

        let probe = execute_with_state(&state, "paste-image.clipboard.probe", json!({}))
            .await
            .unwrap();
        assert_eq!(probe["Width"], 1);
        assert_eq!(probe["Height"], 1);
        assert_eq!(probe["UsedNativePng"], true);

        let copy = execute_with_state(
            &state,
            "paste-image.clipboard.copy",
            json!({ "text": "/tmp/copied.png" }),
        )
        .await
        .unwrap();
        assert_eq!(copy["copied"], true);
        assert_eq!(
            *clipboard.written.lock().unwrap_or_else(|e| e.into_inner()),
            vec!["/tmp/copied.png".to_string()]
        );

        let paste = execute_with_state(
            &state,
            "paste-image.paste",
            json!({ "text": "/tmp/pasted.png" }),
        )
        .await
        .unwrap();
        assert_eq!(paste["sent"], true);
        assert_eq!(paste["state"], "sent");
        assert_eq!(
            clipboard
                .written
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .last()
                .map(String::as_str),
            Some("/tmp/pasted.png")
        );

        let upload = execute_with_state(
            &state,
            "paste-image.upload",
            json!({ "profileId": "inv-42" }),
        )
        .await
        .unwrap();
        assert_eq!(upload["profileId"], "inv-42");

        // Disabled notification service returns MPT_RUNTIME_UNAVAILABLE honestly.
        let notif_err = execute_with_state(&state, "paste-image.notification.test", json!({}))
            .await
            .unwrap_err();
        assert!(notif_err.to_string().contains("MPT_RUNTIME_UNAVAILABLE"));

        #[cfg(any(windows, target_os = "macos"))]
        assert!(Services::real().notifier.is_available());
    }

    #[tokio::test]
    async fn history_trim_never_deletes_files_outside_history_dir() {
        let dir = tempfile::tempdir().unwrap();
        let outside_dir = tempfile::tempdir().unwrap();
        let outside_file = outside_dir.path().join("important.png");
        std::fs::write(&outside_file, ONE_BY_ONE_PNG).unwrap();

        let item0 = UploadHistoryItem {
            remote_path: "/tmp/outside.png".to_string(),
            local_preview_path: outside_file.display().to_string(),
            uploaded_at: Utc::now(),
            width: 1,
            height: 1,
            size_bytes: ONE_BY_ONE_PNG.len() as i64,
        };
        assert!(add_history_item(dir.path(), item0).await.unwrap());
        for i in 1..=21 {
            let item = UploadHistoryItem {
                remote_path: format!("/tmp/in-{i}.png"),
                local_preview_path: String::new(),
                uploaded_at: Utc::now(),
                width: 1,
                height: 1,
                size_bytes: 1,
            };
            assert!(add_history_item(dir.path(), item).await.unwrap());
        }
        assert!(outside_file.exists());
    }
}
