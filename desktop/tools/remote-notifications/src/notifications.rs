//! Desktop notification delivery sinks, diagnostics persistence, and platform
//! toast/activation integration.
//!
//! - Test gate (`MPT_REMOTE_NOTIFICATIONS_ALLOW_TEST_BACKEND=1`): supports
//!   `MPT_REMOTE_NOTIFICATIONS_NOTIFICATION_MODE=disabled|record` with JSONL
//!   recording and 4 MiB rotation (`.1`), matching `RemoteNotificationDesktopServiceFactory.cs`.
//! - Windows: typed WinRT/Win32 COM vtable wrappers (`WindowsToastAbi.cs` GUIDs
//!   and vtable layouts) with RAII apartment/COM/HSTRING/registry guards, plus
//!   opt-in `mypowertools://` protocol & Start Menu shortcut registration.
//! - macOS: wires `mpt-macos` (`UserNotifications`) without triggering an
//!   authorization prompt on service startup or unprompted background delivery.
//! - Linux: reports accurate unavailability until a native desktop sink is wired.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::model::{
    ACTIVATION_ARG_NAME, APP_USER_MODEL_ID, PROTOCOL_SCHEME, RemoteNotificationRecord,
    ToastEnvelope, banner_suppression_reason,
};
use crate::settings::{atomic_write_private, expand_path, harden_private_permissions};

const MAX_RECORD_BYTES: u64 = 4 * 1024 * 1024;

/// Pure, testable plan describing Windows toast/protocol activation registration
/// (`HKCU\Software\Classes\mypowertools` + Start Menu `.lnk` with AUMID properties).
/// Constructing a plan never touches the registry or filesystem.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActivationRegistrationPlan {
    pub app_user_model_id: String,
    pub protocol_scheme: String,
    pub executable_path: String,
    pub activation_arg_name: String,
    pub command_line: String,
    pub registry_entries: Vec<RegistryEntry>,
    pub shortcut_path: Option<String>,
    pub relaunch_command: String,
    pub relaunch_display_name: String,
    pub relaunch_icon_resource: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RegistryEntry {
    pub sub_key: String,
    pub name: String,
    pub value: String,
}

impl ActivationRegistrationPlan {
    /// Builds a registration plan for `executable` (and optional Start Menu `Programs` directory).
    pub fn for_executable(
        executable: &Path,
        start_menu_programs_dir: Option<&Path>,
    ) -> Result<Self, String> {
        let exe_str = executable.to_string_lossy().trim().to_owned();
        if exe_str.is_empty() {
            return Err("Executable path is required for activation registration.".to_owned());
        }
        if exe_str.chars().any(char::is_control) {
            return Err("Executable path contains control characters.".to_owned());
        }
        let root_path = format!(r"Software\Classes\{PROTOCOL_SCHEME}");
        let command_line = format!("\"{exe_str}\" {ACTIVATION_ARG_NAME} \"%1\"");
        let icon_resource = format!("{exe_str},0");
        let shortcut_path = start_menu_programs_dir
            .map(|dir| dir.join("MyPowerTools").join("MyPowerTools.lnk").to_string_lossy().into_owned());
        Ok(Self {
            app_user_model_id: APP_USER_MODEL_ID.to_owned(),
            protocol_scheme: PROTOCOL_SCHEME.to_owned(),
            executable_path: exe_str.clone(),
            activation_arg_name: ACTIVATION_ARG_NAME.to_owned(),
            command_line,
            registry_entries: vec![
                RegistryEntry {
                    sub_key: root_path.clone(),
                    name: String::new(),
                    value: "URL:MyPowerTools Remote Notification".to_owned(),
                },
                RegistryEntry {
                    sub_key: root_path.clone(),
                    name: "URL Protocol".to_owned(),
                    value: String::new(),
                },
                RegistryEntry {
                    sub_key: format!(r"{root_path}\DefaultIcon"),
                    name: String::new(),
                    value: icon_resource.clone(),
                },
                RegistryEntry {
                    sub_key: format!(r"{root_path}\shell\open\command"),
                    name: String::new(),
                    value: format!("\"{exe_str}\" {ACTIVATION_ARG_NAME} \"%1\""),
                },
            ],
            shortcut_path,
            relaunch_command: format!("\"{exe_str}\""),
            relaunch_display_name: "MyPowerTools".to_owned(),
            relaunch_icon_resource: icon_resource,
        })
    }
}

/// Opt-in Windows activation registration (sets AUMID, registers `mypowertools://`
/// in HKCU, and creates/updates the Start Menu `.lnk` when `plan.shortcut_path` is set).
/// Never invoked automatically during unit tests.
#[cfg(target_os = "windows")]
pub fn register_windows_activation_opt_in(
    plan: &ActivationRegistrationPlan,
) -> Result<(), String> {
    windows_toast::register_activation_plan(plan)
}

#[cfg(not(target_os = "windows"))]
pub fn register_windows_activation_opt_in(
    _plan: &ActivationRegistrationPlan,
) -> Result<(), String> {
    Err("Windows activation registration is only supported on Windows.".to_owned())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct DeliverySnapshot {
    pub state: String,
    pub authorization: String,
    pub error: String,
    pub last_delivered_at_utc: String,
    pub last_message_id: String,
}

impl Default for DeliverySnapshot {
    fn default() -> Self {
        Self {
            state: "not-attempted".to_owned(),
            authorization: "unknown".to_owned(),
            error: String::new(),
            last_delivered_at_utc: String::new(),
            last_message_id: String::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishOutcome {
    pub shown: bool,
    pub state: String,
    pub error: String,
}

pub trait NotificationSink: Send + Sync {
    fn authorization(&self) -> String;
    fn initial_state(&self) -> String;
    fn initial_error(&self) -> String {
        String::new()
    }
    fn publish(&self, envelope: &ToastEnvelope) -> PublishOutcome;
    fn probe(&self) -> PublishOutcome {
        PublishOutcome {
            shown: false,
            state: self.initial_state(),
            error: self.initial_error(),
        }
    }
}

/// No-op sink used when notifications are explicitly disabled.
pub struct DisabledSink;

impl NotificationSink for DisabledSink {
    fn authorization(&self) -> String {
        "test-provider".to_owned()
    }

    fn initial_state(&self) -> String {
        "disabled".to_owned()
    }

    fn publish(&self, _envelope: &ToastEnvelope) -> PublishOutcome {
        PublishOutcome {
            shown: false,
            state: "disabled".to_owned(),
            error: String::new(),
        }
    }
}

/// JSONL recording sink for deterministic tests and CI verification.
pub struct RecordingSink {
    path: PathBuf,
    authorization: String,
    write_gate: Mutex<()>,
}

impl RecordingSink {
    pub fn new(path: PathBuf, authorization: impl Into<String>) -> Self {
        Self {
            path,
            authorization: authorization.into(),
            write_gate: Mutex::new(()),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl NotificationSink for RecordingSink {
    fn authorization(&self) -> String {
        self.authorization.clone()
    }

    fn initial_state(&self) -> String {
        "recording".to_owned()
    }

    fn publish(&self, envelope: &ToastEnvelope) -> PublishOutcome {
        let _guard = self
            .write_gate
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(parent) = self.path.parent() else {
            return PublishOutcome {
                shown: false,
                state: "delivery-failed".to_owned(),
                error: "Notification recording path has no parent directory.".to_owned(),
            };
        };
        if let Err(e) = fs::create_dir_all(parent) {
            return PublishOutcome {
                shown: false,
                state: "delivery-failed".to_owned(),
                error: e.to_string(),
            };
        }

        if let Ok(meta) = fs::metadata(&self.path)
            && meta.len() >= MAX_RECORD_BYTES
        {
            let archive = PathBuf::from(format!("{}.1", self.path.display()));
            let _ = fs::rename(&self.path, &archive);
            harden_private_permissions(&archive);
        }

        let line = serde_json::json!({
            "recordedAtUtc": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true),
            "id": envelope.message_id,
            "title": envelope.title,
            "body": envelope.body,
            "activationUri": envelope.launch_uri,
            "scenario": envelope.scenario,
            "tag": envelope.tag,
            "group": envelope.group,
        });

        let mut file = match OpenOptions::new().create(true).append(true).open(&self.path) {
            Ok(f) => f,
            Err(e) => {
                return PublishOutcome {
                    shown: false,
                    state: "delivery-failed".to_owned(),
                    error: e.to_string(),
                };
            }
        };
        if let Err(e) = writeln!(file, "{line}") {
            return PublishOutcome {
                shown: false,
                state: "delivery-failed".to_owned(),
                error: e.to_string(),
            };
        }
        drop(file);
        harden_private_permissions(&self.path);

        PublishOutcome {
            shown: true,
            state: "recorded".to_owned(),
            error: String::new(),
        }
    }
}

/// Sink for non-Windows platforms when no native helper bundle is installed.
#[cfg(not(target_os = "windows"))]
pub struct UnavailableSink {
    reason: String,
}

#[cfg(not(target_os = "windows"))]
impl UnavailableSink {
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }
}

#[cfg(not(target_os = "windows"))]
impl NotificationSink for UnavailableSink {
    fn authorization(&self) -> String {
        "unavailable".to_owned()
    }

    fn initial_state(&self) -> String {
        "unavailable".to_owned()
    }

    fn initial_error(&self) -> String {
        self.reason.clone()
    }

    fn publish(&self, _envelope: &ToastEnvelope) -> PublishOutcome {
        PublishOutcome {
            shown: false,
            state: "unavailable".to_owned(),
            error: self.reason.clone(),
        }
    }
}

/// Manages the selected notification sink and persists `notification-delivery.json`.
pub struct DeliveryTracker {
    root: PathBuf,
    sink: Arc<dyn NotificationSink>,
    snapshot: Mutex<DeliverySnapshot>,
}

impl DeliveryTracker {
    pub fn new(root: PathBuf, sink: Arc<dyn NotificationSink>) -> Self {
        let initial = DeliverySnapshot {
            state: sink.initial_state(),
            authorization: sink.authorization(),
            error: sink.initial_error(),
            last_delivered_at_utc: String::new(),
            last_message_id: String::new(),
        };
        Self {
            root,
            sink,
            snapshot: Mutex::new(initial),
        }
    }

    pub fn create_default(root: PathBuf) -> Result<Self, String> {
        let sink = create_default_sink()?;
        let tracker = Self::new(root, sink);
        tracker.persist_snapshot();
        Ok(tracker)
    }

    pub fn snapshot(&self) -> DeliverySnapshot {
        self.snapshot
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    pub fn load_persisted(root: &Path) -> DeliverySnapshot {
        let path = root.join("notification-delivery.json");
        let Ok(raw) = fs::read_to_string(path) else {
            return DeliverySnapshot::default();
        };
        serde_json::from_str::<DeliverySnapshot>(&raw).unwrap_or_default()
    }

    pub fn probe(&self) -> PublishOutcome {
        let outcome = self.sink.probe();
        if let Ok(mut guard) = self.snapshot.lock() {
            guard.state = outcome.state.clone();
            guard.authorization = self.sink.authorization();
            guard.error = outcome.error.clone();
        }
        outcome
    }

    /// Dispatches desktop banners for accepted notifications, skipping
    /// `system_health`, `Claude Task`, and internal agent records (silent in inbox).
    pub fn dispatch_banners(
        &self,
        accepted: &[RemoteNotificationRecord],
        keep_windows_banners: bool,
        cancel: &CancellationToken,
    ) -> usize {
        let mut shown = 0usize;
        for record in accepted {
            if cancel.is_cancelled() {
                break;
            }
            if banner_suppression_reason(record).is_some() {
                continue;
            }
            let stable_id = record.stable_id();
            let envelope = ToastEnvelope::from_record(record, &stable_id, keep_windows_banners);
            let outcome = self.sink.publish(&envelope);
            if outcome.shown {
                shown += 1;
                self.update_snapshot(DeliverySnapshot {
                    state: if outcome.state.is_empty() {
                        "delivered".to_owned()
                    } else {
                        outcome.state
                    },
                    authorization: self.sink.authorization(),
                    error: String::new(),
                    last_delivered_at_utc: chrono::Utc::now()
                        .to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true),
                    last_message_id: stable_id,
                });
            } else if outcome.state != "disabled" && outcome.state != "unavailable" {
                self.update_snapshot(DeliverySnapshot {
                    state: if outcome.state.is_empty() {
                        "delivery-failed".to_owned()
                    } else {
                        outcome.state
                    },
                    authorization: self.sink.authorization(),
                    error: outcome.error,
                    last_delivered_at_utc: String::new(),
                    last_message_id: stable_id,
                });
            }
        }
        shown
    }

    fn update_snapshot(&self, snap: DeliverySnapshot) {
        let path = self.root.join("notification-delivery.json");
        let Ok(mut guard) = self.snapshot.lock() else {
            return;
        };
        *guard = snap;
        // Persist while holding the lock so concurrent updates never write out of order.
        if let Ok(bytes) = serde_json::to_vec_pretty(&*guard) {
            let _ = atomic_write_private(&path, &bytes);
        }
    }

    fn persist_snapshot(&self) {
        let path = self.root.join("notification-delivery.json");
        let Ok(guard) = self.snapshot.lock() else {
            return;
        };
        if let Ok(bytes) = serde_json::to_vec_pretty(&*guard) {
            let _ = atomic_write_private(&path, &bytes);
        }
    }
}

/// Resolves the runtime notification sink, honoring the explicit CI/test gate.
pub fn create_default_sink() -> Result<Arc<dyn NotificationSink>, String> {
    if std::env::var("MPT_REMOTE_NOTIFICATIONS_ALLOW_TEST_BACKEND").as_deref() == Ok("1") {
        let mode = std::env::var("MPT_REMOTE_NOTIFICATIONS_NOTIFICATION_MODE")
            .unwrap_or_default()
            .to_ascii_lowercase();
        if mode == "disabled" {
            return Ok(Arc::new(DisabledSink));
        }
        if mode == "record" {
            let raw_path = std::env::var("MPT_REMOTE_NOTIFICATIONS_NOTIFICATION_RECORD_PATH")
                .map_err(|_| {
                    "The recording notification backend requires MPT_REMOTE_NOTIFICATIONS_NOTIFICATION_RECORD_PATH.".to_owned()
                })?;
            let path = expand_path(&raw_path)?;
            return Ok(Arc::new(RecordingSink::new(path, "test-provider")));
        }
    }

    #[cfg(target_os = "windows")]
    {
        Ok(Arc::new(windows_toast::WindowsToastSink::new()))
    }
    #[cfg(target_os = "macos")]
    {
        Ok(Arc::new(macos_notification::MacOsNotificationSink::new()))
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        Ok(Arc::new(UnavailableSink::new(
            "Desktop notification backend is unavailable on this platform.",
        )))
    }
}

/// macOS notification sink adapter backed by `mpt-macos` (`UserNotifications`).
///
/// The policy core is compiled cross-platform so tests can deterministically verify
/// startup authorization probing (never triggering `requestAuthorization`), denial
/// handling, and dev-only fallback gating without macOS hardware.
pub mod macos_notification {
    use std::sync::{Arc, Mutex};

    use super::{NotificationSink, PublishOutcome};
    use crate::model::ToastEnvelope;

    /// Authorization state mirroring `mpt_macos::notification::NotificationAuthorizationStatus`.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum MacAuthStatus {
        Unavailable,
        TimedOut,
        NotDetermined,
        Denied,
        Authorized,
        Provisional,
    }

    impl MacAuthStatus {
        pub const fn as_str(self) -> &'static str {
            match self {
                Self::NotDetermined => "not-determined",
                Self::Denied => "denied",
                Self::Authorized => "authorized",
                Self::Provisional => "provisional",
                Self::Unavailable | Self::TimedOut => "unavailable",
            }
        }
    }

    /// Cross-platform mirror of `mpt_macos::notification::DesktopNotificationRequest`.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct MacNotificationRequest {
        pub id: String,
        pub title: String,
        pub body: String,
        pub activation_uri: Option<String>,
    }

    impl MacNotificationRequest {
        pub fn from_envelope(envelope: &ToastEnvelope) -> Self {
            Self {
                id: envelope.message_id.clone(),
                title: envelope.title.clone(),
                body: envelope.body.clone(),
                activation_uri: (!envelope.launch_uri.trim().is_empty())
                    .then(|| envelope.launch_uri.clone()),
            }
        }
    }

    /// Error classification returned by a [`MacNotificationProvider`].
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct MacPublishError {
        pub state_code: &'static str,
        pub message: String,
    }

    /// Provider boundary enabling deterministic cross-platform tests over `mpt-macos`.
    pub trait MacNotificationProvider: Send + Sync {
        /// Queries current authorization status without prompting the user.
        fn authorization_status(&self) -> MacAuthStatus;
        /// Publishes via `UNUserNotificationCenter` (with explicit dev fallback flag).
        fn publish(
            &self,
            request: &MacNotificationRequest,
            allow_unidentified_dev_fallback: bool,
        ) -> Result<(), MacPublishError>;
    }

    #[cfg(target_os = "macos")]
    pub struct MptMacOsProvider;

    #[cfg(target_os = "macos")]
    impl MacNotificationProvider for MptMacOsProvider {
        fn authorization_status(&self) -> MacAuthStatus {
            use mpt_macos::notification::NotificationAuthorizationStatus as S;
            match mpt_macos::notification::authorization_status() {
                S::Unavailable => MacAuthStatus::Unavailable,
                S::TimedOut => MacAuthStatus::TimedOut,
                S::NotDetermined => MacAuthStatus::NotDetermined,
                S::Denied => MacAuthStatus::Denied,
                S::Authorized => MacAuthStatus::Authorized,
                S::Provisional => MacAuthStatus::Provisional,
            }
        }

        fn publish(
            &self,
            request: &MacNotificationRequest,
            allow_unidentified_dev_fallback: bool,
        ) -> Result<(), MacPublishError> {
            let mut native = mpt_macos::notification::DesktopNotificationRequest::new(
                &request.id,
                &request.title,
                &request.body,
            );
            if let Some(uri) = request.activation_uri.as_deref() {
                native = native.with_activation_uri(uri);
            }
            mpt_macos::notification::publish_with_policy(&native, allow_unidentified_dev_fallback)
                .map_err(|err| MacPublishError {
                    state_code: err.state_code(),
                    message: err.to_string(),
                })
        }
    }

    /// Desktop notification sink wired to `mpt-macos` `UserNotifications`.
    ///
    /// By default `prompt_on_publish` is `true`, so publishing a notification when
    /// status is `NotDetermined` requests macOS notification authorization instead
    /// of silently dropping notifications. Startup status probing never prompts.
    pub struct MacOsNotificationSink {
        provider: Arc<dyn MacNotificationProvider>,
        allow_dev_fallback: bool,
        prompt_on_publish: bool,
        cached_status: Mutex<Option<MacAuthStatus>>,
    }

    impl MacOsNotificationSink {
        #[cfg(target_os = "macos")]
        pub fn new() -> Self {
            let env_val = std::env::var(mpt_macos::notification::DEV_FALLBACK_ENV_VAR).ok();
            let allow_dev_fallback =
                mpt_macos::notification::dev_fallback_enabled_by_env(env_val.as_deref());
            Self::with_provider(Arc::new(MptMacOsProvider), allow_dev_fallback)
        }

        pub fn with_provider(
            provider: Arc<dyn MacNotificationProvider>,
            allow_dev_fallback: bool,
        ) -> Self {
            Self {
                provider,
                allow_dev_fallback,
                prompt_on_publish: true,
                cached_status: Mutex::new(None),
            }
        }

        /// Controls whether `publish()` triggers `UNUserNotificationCenter`
        /// authorization prompting when status is `NotDetermined` (defaults to `true`).
        pub fn with_prompt_on_publish(mut self, enabled: bool) -> Self {
            self.prompt_on_publish = enabled;
            self
        }

        fn refresh_status(&self) -> MacAuthStatus {
            let status = self.provider.authorization_status();
            if let Ok(mut guard) = self.cached_status.lock() {
                *guard = Some(status);
            }
            status
        }

        fn current_or_probe_status(&self) -> MacAuthStatus {
            if let Ok(guard) = self.cached_status.lock()
                && let Some(status) = *guard
            {
                return status;
            }
            self.refresh_status()
        }

        fn state_and_error(status: MacAuthStatus) -> (&'static str, String) {
            match status {
                MacAuthStatus::Authorized | MacAuthStatus::Provisional => ("ready", String::new()),
                MacAuthStatus::NotDetermined => (
                    "permission-required",
                    "macOS notification permission has not been granted yet. Enable notifications in System Settings > Notifications or authorize from a user action.".to_owned(),
                ),
                MacAuthStatus::Denied => (
                    "permission-denied",
                    "macOS notification permission is disabled for MyPowerTools. Enable notifications in System Settings > Notifications > MyPowerTools Remote Notifications.".to_owned(),
                ),
                MacAuthStatus::Unavailable | MacAuthStatus::TimedOut => (
                    "unavailable",
                    "macOS UserNotifications is unavailable (process has no application bundle identity or notification center timed out).".to_owned(),
                ),
            }
        }

        fn map_publish_error(err: MacPublishError) -> PublishOutcome {
            let state = match err.state_code {
                "permission-required" => "permission-denied",
                "unavailable" => "unavailable",
                _ => "delivery-failed",
            };
            PublishOutcome {
                shown: false,
                state: state.to_owned(),
                error: err.message,
            }
        }
    }

    #[cfg(target_os = "macos")]
    impl Default for MacOsNotificationSink {
        fn default() -> Self {
            Self::new()
        }
    }

    impl NotificationSink for MacOsNotificationSink {
        fn authorization(&self) -> String {
            self.current_or_probe_status().as_str().to_owned()
        }

        fn initial_state(&self) -> String {
            Self::state_and_error(self.current_or_probe_status())
                .0
                .to_owned()
        }

        fn initial_error(&self) -> String {
            Self::state_and_error(self.current_or_probe_status()).1
        }

        fn probe(&self) -> PublishOutcome {
            let status = self.refresh_status();
            let (state, error) = Self::state_and_error(status);
            PublishOutcome {
                shown: false,
                state: state.to_owned(),
                error,
            }
        }

        fn publish(&self, envelope: &ToastEnvelope) -> PublishOutcome {
            let status = self.refresh_status();
            let req = MacNotificationRequest::from_envelope(envelope);
            match status {
                MacAuthStatus::Authorized | MacAuthStatus::Provisional => {
                    match self.provider.publish(&req, self.allow_dev_fallback) {
                        Ok(()) => PublishOutcome {
                            shown: true,
                            state: "shown".to_owned(),
                            error: String::new(),
                        },
                        Err(err) => Self::map_publish_error(err),
                    }
                }
                MacAuthStatus::NotDetermined => {
                    if self.prompt_on_publish {
                        let res = self.provider.publish(&req, self.allow_dev_fallback);
                        let _ = self.refresh_status();
                        match res {
                            Ok(()) => PublishOutcome {
                                shown: true,
                                state: "shown".to_owned(),
                                error: String::new(),
                            },
                            Err(err) => Self::map_publish_error(err),
                        }
                    } else {
                        let (state, error) = Self::state_and_error(status);
                        PublishOutcome {
                            shown: false,
                            state: state.to_owned(),
                            error,
                        }
                    }
                }
                MacAuthStatus::Denied => {
                    let (state, error) = Self::state_and_error(status);
                    PublishOutcome {
                        shown: false,
                        state: state.to_owned(),
                        error,
                    }
                }
                MacAuthStatus::Unavailable | MacAuthStatus::TimedOut => {
                    if self.allow_dev_fallback {
                        match self.provider.publish(&req, true) {
                            Ok(()) => PublishOutcome {
                                shown: true,
                                state: "shown".to_owned(),
                                error: String::new(),
                            },
                            Err(err) => Self::map_publish_error(err),
                        }
                    } else {
                        let (state, error) = Self::state_and_error(status);
                        PublishOutcome {
                            shown: false,
                            state: state.to_owned(),
                            error,
                        }
                    }
                }
            }
        }
    }
}

/// Typed WinRT/Win32 COM toast ABI matching `WindowsToastAbi.cs` and `ToastRuntime.cs`,
/// with RAII guards for apartment init, COM pointers, HSTRINGs, registry keys, and
/// correctly sized `PROPVARIANT` (24 bytes on 64-bit Windows, 16 bytes on 32-bit).
#[cfg(target_os = "windows")]
pub mod windows_toast {
    use super::{ActivationRegistrationPlan, NotificationSink, PublishOutcome};
    use crate::model::{APP_USER_MODEL_ID, ToastEnvelope, truncate_utf16_units};
    use std::ffi::c_void;
    use std::path::Path;
    use std::ptr::{self, NonNull};
    use std::sync::Mutex;

    const S_OK: i32 = 0;
    const S_FALSE: i32 = 1;
    const RPC_E_CHANGED_MODE: u32 = 0x8001_0106;
    const RO_INIT_MULTITHREADED: u32 = 1;
    const COINIT_APARTMENTTHREADED: u32 = 2;
    const CLSCTX_INPROC_SERVER: u32 = 1;
    const STGM_READWRITE: u32 = 2;
    const VT_LPWSTR: u16 = 31;
    const HKEY_CURRENT_USER: isize = 0x8000_0001u32 as i32 as isize;
    const KEY_WRITE: u32 = 0x20006;
    const REG_SZ: u32 = 1;

    #[repr(C)]
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) struct Guid {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub(crate) struct PropertyKey {
        fmtid: Guid,
        pid: u32,
    }

    /// Windows `PROPVARIANT` carrying `VT_LPWSTR` (24 bytes on x64, 16 bytes on x86).
    #[repr(C)]
    pub(crate) struct PropVariant {
        vt: u16,
        w_reserved1: u16,
        w_reserved2: u16,
        w_reserved3: u16,
        pwsz_val: *mut u16,
        _pad: usize,
    }

    impl PropVariant {
        fn from_str(value: &str) -> Result<Self, String> {
            let wide = to_wide_null(value);
            let bytes = wide
                .len()
                .checked_mul(std::mem::size_of::<u16>())
                .ok_or_else(|| "PROPVARIANT string length overflow.".to_owned())?;
            let mem = unsafe { CoTaskMemAlloc(bytes) } as *mut u16;
            if mem.is_null() {
                return Err("CoTaskMemAlloc failed for PROPVARIANT string.".to_owned());
            }
            unsafe {
                ptr::copy_nonoverlapping(wide.as_ptr(), mem, wide.len());
            }
            Ok(Self {
                vt: VT_LPWSTR,
                w_reserved1: 0,
                w_reserved2: 0,
                w_reserved3: 0,
                pwsz_val: mem,
                _pad: 0,
            })
        }
    }

    impl Drop for PropVariant {
        fn drop(&mut self) {
            if !self.pwsz_val.is_null() {
                unsafe {
                    CoTaskMemFree(self.pwsz_val.cast());
                }
                self.pwsz_val = ptr::null_mut();
            }
        }
    }

    // COM vtable definitions matching Windows SDK IDL headers.
    #[repr(C)]
    struct IUnknownVtbl {
        query_interface:
            unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> i32,
        add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
        release: unsafe extern "system" fn(*mut c_void) -> u32,
    }

    #[repr(C)]
    struct IInspectableVtbl {
        base: IUnknownVtbl,
        get_iids: unsafe extern "system" fn(*mut c_void, *mut u32, *mut *mut Guid) -> i32,
        get_runtime_class_name: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32,
        get_trust_level: unsafe extern "system" fn(*mut c_void, *mut i32) -> i32,
    }

    #[repr(C)]
    struct IXmlDocumentIOVtbl {
        base: IInspectableVtbl,
        load_xml: unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32,
    }

    #[repr(C)]
    struct IToastNotificationFactoryVtbl {
        base: IInspectableVtbl,
        create_toast_notification:
            unsafe extern "system" fn(*mut c_void, *mut c_void, *mut *mut c_void) -> i32,
    }

    #[repr(C)]
    struct IToastNotification2Vtbl {
        base: IInspectableVtbl,
        put_tag: unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32,
        get_tag: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32,
        put_group: unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32,
    }

    #[repr(C)]
    struct IToastNotificationManagerStaticsVtbl {
        base: IInspectableVtbl,
        create_toast_notifier: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32,
        create_toast_notifier_with_id:
            unsafe extern "system" fn(*mut c_void, *mut c_void, *mut *mut c_void) -> i32,
    }

    #[repr(C)]
    struct IToastNotifierVtbl {
        base: IInspectableVtbl,
        show: unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32,
    }

    #[repr(C)]
    struct IShellLinkWVtbl {
        base: IUnknownVtbl,
        get_path: *const c_void,
        get_id_list: *const c_void,
        set_id_list: *const c_void,
        get_description: *const c_void,
        set_description: unsafe extern "system" fn(*mut c_void, *const u16) -> i32,
        get_working_directory: *const c_void,
        set_working_directory: unsafe extern "system" fn(*mut c_void, *const u16) -> i32,
        get_arguments: *const c_void,
        set_arguments: *const c_void,
        get_hotkey: *const c_void,
        set_hotkey: *const c_void,
        get_show_cmd: *const c_void,
        set_show_cmd: *const c_void,
        get_icon_location: *const c_void,
        set_icon_location: unsafe extern "system" fn(*mut c_void, *const u16, i32) -> i32,
        set_relative_path: *const c_void,
        resolve: *const c_void,
        set_path: unsafe extern "system" fn(*mut c_void, *const u16) -> i32,
    }

    #[repr(C)]
    struct IPersistFileVtbl {
        base: IUnknownVtbl,
        get_class_id: *const c_void,
        is_dirty: *const c_void,
        load: unsafe extern "system" fn(*mut c_void, *const u16, u32) -> i32,
        save: unsafe extern "system" fn(*mut c_void, *const u16, i32) -> i32,
    }

    #[repr(C)]
    struct IPropertyStoreVtbl {
        base: IUnknownVtbl,
        get_count: *const c_void,
        get_at: *const c_void,
        get_value: *const c_void,
        set_value:
            unsafe extern "system" fn(*mut c_void, *const PropertyKey, *const PropVariant) -> i32,
        commit: unsafe extern "system" fn(*mut c_void) -> i32,
    }

    #[repr(C)]
    struct ComObject<V> {
        vtbl: *const V,
    }

    struct ComPtr<V> {
        ptr: NonNull<ComObject<V>>,
    }

    impl<V> ComPtr<V> {
        unsafe fn from_raw(raw: *mut c_void, ctx: &str) -> Result<Self, String> {
            let nn = NonNull::new(raw.cast::<ComObject<V>>())
                .ok_or_else(|| format!("{ctx} returned a null COM pointer."))?;
            Ok(Self { ptr: nn })
        }

        fn as_raw(&self) -> *mut c_void {
            self.ptr.as_ptr().cast()
        }

        unsafe fn vtbl(&self) -> &V {
            unsafe { &*(*self.ptr.as_ptr()).vtbl }
        }

        unsafe fn query_interface<W>(&self, iid: &Guid, ctx: &str) -> Result<ComPtr<W>, String> {
            let iunk_vtbl = unsafe { &*(*self.ptr.as_ptr().cast::<ComObject<IUnknownVtbl>>()).vtbl };
            let mut out: *mut c_void = ptr::null_mut();
            let hr = unsafe { (iunk_vtbl.query_interface)(self.as_raw(), iid, &mut out) };
            check_hr(hr, ctx)?;
            unsafe { ComPtr::from_raw(out, ctx) }
        }
    }

    impl<V> Drop for ComPtr<V> {
        fn drop(&mut self) {
            unsafe {
                let iunk_vtbl = &*(*self.ptr.as_ptr().cast::<ComObject<IUnknownVtbl>>()).vtbl;
                let _ = (iunk_vtbl.release)(self.as_raw());
            }
        }
    }

    struct HStringGuard(*mut c_void);

    impl HStringGuard {
        fn new(value: &str) -> Result<Self, String> {
            let wide: Vec<u16> = value.encode_utf16().collect();
            let len = u32::try_from(wide.len())
                .map_err(|_| "HSTRING length exceeds u32::MAX.".to_owned())?;
            let mut hs: *mut c_void = ptr::null_mut();
            let hr = unsafe { WindowsCreateString(wide.as_ptr(), len, &mut hs) };
            check_hr(hr, "WindowsCreateString")?;
            Ok(Self(hs))
        }

        fn as_raw(&self) -> *mut c_void {
            self.0
        }
    }

    impl Drop for HStringGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    let _ = WindowsDeleteString(self.0);
                }
                self.0 = ptr::null_mut();
            }
        }
    }

    struct RoInitGuard(bool);

    impl RoInitGuard {
        fn acquire() -> Result<Self, String> {
            let init = unsafe { RoInitialize(RO_INIT_MULTITHREADED) };
            if init == S_OK || init == S_FALSE {
                Ok(Self(true))
            } else if (init as u32) == RPC_E_CHANGED_MODE {
                Ok(Self(false))
            } else {
                check_hr(init, "RoInitialize")?;
                Ok(Self(false))
            }
        }
    }

    impl Drop for RoInitGuard {
        fn drop(&mut self) {
            if self.0 {
                unsafe { RoUninitialize() };
            }
        }
    }

    struct CoInitGuard(bool);

    impl CoInitGuard {
        fn acquire() -> Result<Self, String> {
            let init = unsafe { CoInitializeEx(ptr::null(), COINIT_APARTMENTTHREADED) };
            if init == S_OK || init == S_FALSE {
                Ok(Self(true))
            } else if (init as u32) == RPC_E_CHANGED_MODE {
                Ok(Self(false))
            } else {
                check_hr(init, "CoInitializeEx")?;
                Ok(Self(false))
            }
        }
    }

    impl Drop for CoInitGuard {
        fn drop(&mut self) {
            if self.0 {
                unsafe { CoUninitialize() };
            }
        }
    }

    struct RegKeyGuard(isize);

    impl Drop for RegKeyGuard {
        fn drop(&mut self) {
            if self.0 != 0 {
                unsafe {
                    let _ = RegCloseKey(self.0);
                }
            }
        }
    }

    const IID_XML_DOCUMENT_IO: Guid = Guid {
        data1: 0x6CD0_E74E,
        data2: 0xEE65,
        data3: 0x4489,
        data4: [0x9E, 0xBF, 0xCA, 0x43, 0xE8, 0x7B, 0xA6, 0x37],
    };
    const IID_TOAST_NOTIFICATION_FACTORY: Guid = Guid {
        data1: 0x0412_4B20,
        data2: 0x82C6,
        data3: 0x4229,
        data4: [0xB1, 0x09, 0xFD, 0x9E, 0xD4, 0x66, 0x2B, 0x53],
    };
    const IID_TOAST_NOTIFICATION_2: Guid = Guid {
        data1: 0x9DFB_9FD1,
        data2: 0x143A,
        data3: 0x490E,
        data4: [0x90, 0xBF, 0xB9, 0xFB, 0xA7, 0x13, 0x2D, 0xE7],
    };
    const IID_TOAST_NOTIFICATION_MANAGER: Guid = Guid {
        data1: 0x50AC_103F,
        data2: 0xD235,
        data3: 0x4598,
        data4: [0xBB, 0xEF, 0x98, 0xFE, 0x4D, 0x1A, 0x3A, 0xD4],
    };
    const CLSID_SHELL_LINK: Guid = Guid {
        data1: 0x0002_1401,
        data2: 0x0000,
        data3: 0x0000,
        data4: [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
    };
    const IID_SHELL_LINK_W: Guid = Guid {
        data1: 0x0002_14F9,
        data2: 0x0000,
        data3: 0x0000,
        data4: [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
    };
    const IID_PERSIST_FILE: Guid = Guid {
        data1: 0x0000_010B,
        data2: 0x0000,
        data3: 0x0000,
        data4: [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
    };
    const IID_PROPERTY_STORE: Guid = Guid {
        data1: 0x886D_8EEB,
        data2: 0x8CF2,
        data3: 0x4446,
        data4: [0x8D, 0x02, 0xCD, 0xBA, 0x1D, 0xBD, 0xCF, 0x99],
    };
    const APP_USER_MODEL_FMTID: Guid = Guid {
        data1: 0x9F4C_2855,
        data2: 0x9F79,
        data3: 0x4B39,
        data4: [0xA8, 0xD0, 0xE1, 0xD4, 0x2D, 0xE1, 0xD5, 0xF3],
    };
    const PKEY_RELAUNCH_COMMAND: PropertyKey = PropertyKey {
        fmtid: APP_USER_MODEL_FMTID,
        pid: 2,
    };
    const PKEY_RELAUNCH_ICON_RESOURCE: PropertyKey = PropertyKey {
        fmtid: APP_USER_MODEL_FMTID,
        pid: 3,
    };
    const PKEY_RELAUNCH_DISPLAY_NAME: PropertyKey = PropertyKey {
        fmtid: APP_USER_MODEL_FMTID,
        pid: 4,
    };
    const PKEY_APP_USER_MODEL_ID: PropertyKey = PropertyKey {
        fmtid: APP_USER_MODEL_FMTID,
        pid: 5,
    };

    #[link(name = "runtimeobject")]
    unsafe extern "system" {
        fn RoInitialize(init_type: u32) -> i32;
        fn RoUninitialize();
        fn WindowsCreateString(source: *const u16, length: u32, string: *mut *mut c_void) -> i32;
        fn WindowsDeleteString(string: *mut c_void) -> i32;
        fn RoActivateInstance(activatable_class_id: *mut c_void, instance: *mut *mut c_void)
        -> i32;
        fn RoGetActivationFactory(
            activatable_class_id: *mut c_void,
            iid: *const Guid,
            factory: *mut *mut c_void,
        ) -> i32;
    }

    #[link(name = "ole32")]
    unsafe extern "system" {
        fn CoInitializeEx(reserved: *const c_void, co_init: u32) -> i32;
        fn CoUninitialize();
        fn CoCreateInstance(
            rclsid: *const Guid,
            outer: *mut c_void,
            cls_context: u32,
            riid: *const Guid,
            ppv: *mut *mut c_void,
        ) -> i32;
        fn CoTaskMemAlloc(cb: usize) -> *mut c_void;
        fn CoTaskMemFree(pv: *mut c_void);
    }

    #[link(name = "shell32")]
    unsafe extern "system" {
        fn SetCurrentProcessExplicitAppUserModelID(app_id: *const u16) -> i32;
    }

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn RegCreateKeyExW(
            hkey: isize,
            sub_key: *const u16,
            reserved: u32,
            class: *mut u16,
            options: u32,
            sam_desired: u32,
            security_attributes: *const c_void,
            result: *mut isize,
            disposition: *mut u32,
        ) -> i32;
        fn RegSetValueExW(
            hkey: isize,
            value_name: *const u16,
            reserved: u32,
            value_type: u32,
            data: *const u8,
            cb_data: u32,
        ) -> i32;
        fn RegCloseKey(hkey: isize) -> i32;
    }

    pub struct WindowsToastSink {
        auto_register: bool,
        registered: Mutex<bool>,
    }

    impl WindowsToastSink {
        /// Creates a Windows toast sink that automatically registers AUMID,
        /// Start Menu `.lnk`, and `mypowertools://` protocol before showing toasts
        /// (matching original `ToastRuntime.cs`). Call [`Self::with_auto_register(false)`]
        /// to disable automatic registration in tests.
        pub fn new() -> Self {
            Self {
                auto_register: true,
                registered: Mutex::new(false),
            }
        }

        pub fn with_auto_register(mut self, enabled: bool) -> Self {
            self.auto_register = enabled;
            self
        }

        /// Explicitly registers AUMID, `mypowertools://` protocol, and optional Start Menu shortcut.
        pub fn register_activation(&self) -> Result<(), String> {
            let mut done = self
                .registered
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if *done {
                return Ok(());
            }
            let exe = std::env::current_exe()
                .map_err(|e| format!("Executable path is unavailable: {e}"))?;
            let programs_dir = std::env::var_os("APPDATA").map(|appdata| {
                Path::new(&appdata)
                    .join("Microsoft")
                    .join("Windows")
                    .join("Start Menu")
                    .join("Programs")
            });
            let plan = ActivationRegistrationPlan::for_executable(&exe, programs_dir.as_deref())?;
            register_activation_plan(&plan)?;
            *done = true;
            Ok(())
        }
    }

    impl Default for WindowsToastSink {
        fn default() -> Self {
            Self::new()
        }
    }

    impl NotificationSink for WindowsToastSink {
        fn authorization(&self) -> String {
            "system".to_owned()
        }

        fn initial_state(&self) -> String {
            "ready".to_owned()
        }

        fn publish(&self, envelope: &ToastEnvelope) -> PublishOutcome {
            if self.auto_register
                && let Err(err) = self.register_activation()
            {
                return PublishOutcome {
                    shown: false,
                    state: "error".to_owned(),
                    error: err,
                };
            }
            match show_toast_com(
                &envelope.to_xml(),
                &envelope.tag,
                &envelope.group,
                APP_USER_MODEL_ID,
                true,
            ) {
                Ok(()) => PublishOutcome {
                    shown: true,
                    state: "shown".to_owned(),
                    error: String::new(),
                },
                Err(err) => PublishOutcome {
                    shown: false,
                    state: "error".to_owned(),
                    error: err,
                },
            }
        }

        fn probe(&self) -> PublishOutcome {
            let xml = "<toast><visual><binding template=\"ToastGeneric\">\
                       <text>MyPowerTools</text><text>Notification runtime probe</text>\
                       </binding></visual><audio silent=\"true\"/></toast>";
            match show_toast_com(xml, "mpt-probe", "page1", APP_USER_MODEL_ID, false) {
                Ok(()) => PublishOutcome {
                    shown: true,
                    state: "ready".to_owned(),
                    error: String::new(),
                },
                Err(err) => PublishOutcome {
                    shown: false,
                    state: "error".to_owned(),
                    error: err,
                },
            }
        }
    }

    /// Executes an opt-in [`ActivationRegistrationPlan`] (AUMID + HKCU protocol + Start Menu `.lnk`).
    pub fn register_activation_plan(plan: &ActivationRegistrationPlan) -> Result<(), String> {
        let aumid_w = to_wide_null(&plan.app_user_model_id);
        let hr = unsafe { SetCurrentProcessExplicitAppUserModelID(aumid_w.as_ptr()) };
        check_hr(hr, "SetCurrentProcessExplicitAppUserModelID")?;
        for entry in &plan.registry_entries {
            set_reg_sz(&entry.sub_key, &entry.name, &entry.value)?;
        }
        if let Some(ref shortcut) = plan.shortcut_path {
            ensure_start_menu_shortcut(Path::new(shortcut), plan)?;
        }
        Ok(())
    }

    fn ensure_start_menu_shortcut(
        shortcut_path: &Path,
        plan: &ActivationRegistrationPlan,
    ) -> Result<(), String> {
        if let Some(parent) = shortcut_path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("Failed to create Start Menu folder: {e}"))?;
        }
        let _co = CoInitGuard::acquire()?;
        let mut link_raw: *mut c_void = ptr::null_mut();
        let hr = unsafe {
            CoCreateInstance(
                &CLSID_SHELL_LINK,
                ptr::null_mut(),
                CLSCTX_INPROC_SERVER,
                &IID_SHELL_LINK_W,
                &mut link_raw,
            )
        };
        check_hr(hr, "CoCreateInstance(ShellLink)")?;
        let link: ComPtr<IShellLinkWVtbl> =
            unsafe { ComPtr::from_raw(link_raw, "CoCreateInstance(ShellLink)")? };
        let persist: ComPtr<IPersistFileVtbl> =
            unsafe { link.query_interface(&IID_PERSIST_FILE, "QI(IPersistFile)")? };

        let path_w = to_wide_null(&shortcut_path.to_string_lossy());
        let exists = shortcut_path.exists();
        if exists {
            check_hr(
                unsafe { (persist.vtbl().load)(persist.as_raw(), path_w.as_ptr(), STGM_READWRITE) },
                "IPersistFile::Load",
            )?;
        } else {
            let exe_w = to_wide_null(&plan.executable_path);
            let work_dir = Path::new(&plan.executable_path)
                .parent()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default();
            let work_w = to_wide_null(&work_dir);
            let desc_w = to_wide_null(&plan.relaunch_display_name);
            unsafe {
                check_hr(
                    (link.vtbl().set_path)(link.as_raw(), exe_w.as_ptr()),
                    "IShellLinkW::SetPath",
                )?;
                check_hr(
                    (link.vtbl().set_working_directory)(link.as_raw(), work_w.as_ptr()),
                    "IShellLinkW::SetWorkingDirectory",
                )?;
                check_hr(
                    (link.vtbl().set_description)(link.as_raw(), desc_w.as_ptr()),
                    "IShellLinkW::SetDescription",
                )?;
                check_hr(
                    (link.vtbl().set_icon_location)(link.as_raw(), exe_w.as_ptr(), 0),
                    "IShellLinkW::SetIconLocation",
                )?;
            }
        }

        let props: ComPtr<IPropertyStoreVtbl> =
            unsafe { link.query_interface(&IID_PROPERTY_STORE, "QI(IPropertyStore)")? };
        set_string_property(&props, &PKEY_APP_USER_MODEL_ID, &plan.app_user_model_id)?;
        if !exists {
            set_string_property(&props, &PKEY_RELAUNCH_COMMAND, &plan.relaunch_command)?;
            set_string_property(
                &props,
                &PKEY_RELAUNCH_DISPLAY_NAME,
                &plan.relaunch_display_name,
            )?;
            set_string_property(
                &props,
                &PKEY_RELAUNCH_ICON_RESOURCE,
                &plan.relaunch_icon_resource,
            )?;
        }
        check_hr(
            unsafe { (props.vtbl().commit)(props.as_raw()) },
            "IPropertyStore::Commit",
        )?;
        check_hr(
            unsafe { (persist.vtbl().save)(persist.as_raw(), path_w.as_ptr(), 1) },
            "IPersistFile::Save",
        )?;
        Ok(())
    }

    fn set_string_property(
        store: &ComPtr<IPropertyStoreVtbl>,
        key: &PropertyKey,
        value: &str,
    ) -> Result<(), String> {
        let pv = PropVariant::from_str(value)?;
        let hr = unsafe { (store.vtbl().set_value)(store.as_raw(), key, &pv) };
        check_hr(hr, "IPropertyStore::SetValue")
    }

    fn to_wide_null(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn set_reg_sz(sub_key: &str, name: &str, value: &str) -> Result<(), String> {
        let sub_w = to_wide_null(sub_key);
        let name_w = to_wide_null(name);
        let val_w = to_wide_null(value);
        let mut hkey: isize = 0;
        let rc = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                sub_w.as_ptr(),
                0,
                ptr::null_mut(),
                0,
                KEY_WRITE,
                ptr::null(),
                &mut hkey,
                ptr::null_mut(),
            )
        };
        if rc != 0 {
            return Err(format!("RegCreateKeyExW failed for {sub_key}: {rc}"));
        }
        let guard = RegKeyGuard(hkey);
        let byte_len = u32::try_from(val_w.len().saturating_mul(2))
            .map_err(|_| format!("Registry value too large for {sub_key}."))?;
        let set_rc = unsafe {
            RegSetValueExW(
                guard.0,
                if name.is_empty() {
                    ptr::null()
                } else {
                    name_w.as_ptr()
                },
                0,
                REG_SZ,
                val_w.as_ptr().cast(),
                byte_len,
            )
        };
        if set_rc != 0 {
            return Err(format!("RegSetValueExW failed for {sub_key}: {set_rc}"));
        }
        Ok(())
    }

    fn check_hr(hr: i32, ctx: &str) -> Result<(), String> {
        if hr < 0 {
            Err(format!("{ctx} failed with HRESULT 0x{hr:08X}"))
        } else {
            Ok(())
        }
    }

    fn show_toast_com(
        xml: &str,
        tag: &str,
        group: &str,
        app_user_model_id: &str,
        show: bool,
    ) -> Result<(), String> {
        // Declared first so all ComPtrs drop BEFORE RoUninitialize() runs.
        let _ro = RoInitGuard::acquire()?;

        let xml_cls = HStringGuard::new("Windows.Data.Xml.Dom.XmlDocument")?;
        let mut xml_doc_raw: *mut c_void = ptr::null_mut();
        check_hr(
            unsafe { RoActivateInstance(xml_cls.as_raw(), &mut xml_doc_raw) },
            "RoActivateInstance(XmlDocument)",
        )?;
        let xml_doc: ComPtr<IInspectableVtbl> =
            unsafe { ComPtr::from_raw(xml_doc_raw, "RoActivateInstance(XmlDocument)")? };
        let xml_doc_io: ComPtr<IXmlDocumentIOVtbl> =
            unsafe { xml_doc.query_interface(&IID_XML_DOCUMENT_IO, "QI(IXmlDocumentIO)")? };
        let xml_hs = HStringGuard::new(xml)?;
        check_hr(
            unsafe { (xml_doc_io.vtbl().load_xml)(xml_doc_io.as_raw(), xml_hs.as_raw()) },
            "IXmlDocumentIO::LoadXml",
        )?;

        let toast_cls = HStringGuard::new("Windows.UI.Notifications.ToastNotification")?;
        let mut toast_factory_raw: *mut c_void = ptr::null_mut();
        check_hr(
            unsafe {
                RoGetActivationFactory(
                    toast_cls.as_raw(),
                    &IID_TOAST_NOTIFICATION_FACTORY,
                    &mut toast_factory_raw,
                )
            },
            "RoGetActivationFactory(ToastNotification)",
        )?;
        let toast_factory: ComPtr<IToastNotificationFactoryVtbl> = unsafe {
            ComPtr::from_raw(
                toast_factory_raw,
                "RoGetActivationFactory(ToastNotification)",
            )?
        };
        let mut notification_raw: *mut c_void = ptr::null_mut();
        check_hr(
            unsafe {
                (toast_factory.vtbl().create_toast_notification)(
                    toast_factory.as_raw(),
                    xml_doc.as_raw(),
                    &mut notification_raw,
                )
            },
            "IToastNotificationFactory::CreateToastNotification",
        )?;
        let notification: ComPtr<IInspectableVtbl> = unsafe {
            ComPtr::from_raw(
                notification_raw,
                "IToastNotificationFactory::CreateToastNotification",
            )?
        };

        let notification2: ComPtr<IToastNotification2Vtbl> = unsafe {
            notification.query_interface(&IID_TOAST_NOTIFICATION_2, "QI(IToastNotification2)")?
        };
        let tag_trunc = truncate_utf16_units(tag, 16);
        let group_trunc = truncate_utf16_units(group, 64);
        let tag_hs = HStringGuard::new(&tag_trunc)?;
        let group_hs = HStringGuard::new(&group_trunc)?;
        check_hr(
            unsafe { (notification2.vtbl().put_tag)(notification2.as_raw(), tag_hs.as_raw()) },
            "IToastNotification2::put_Tag",
        )?;
        check_hr(
            unsafe { (notification2.vtbl().put_group)(notification2.as_raw(), group_hs.as_raw()) },
            "IToastNotification2::put_Group",
        )?;

        let mgr_cls = HStringGuard::new("Windows.UI.Notifications.ToastNotificationManager")?;
        let mut mgr_raw: *mut c_void = ptr::null_mut();
        check_hr(
            unsafe {
                RoGetActivationFactory(
                    mgr_cls.as_raw(),
                    &IID_TOAST_NOTIFICATION_MANAGER,
                    &mut mgr_raw,
                )
            },
            "RoGetActivationFactory(ToastNotificationManager)",
        )?;
        let mgr: ComPtr<IToastNotificationManagerStaticsVtbl> = unsafe {
            ComPtr::from_raw(
                mgr_raw,
                "RoGetActivationFactory(ToastNotificationManager)",
            )?
        };
        let app_hs = HStringGuard::new(app_user_model_id)?;
        let mut notifier_raw: *mut c_void = ptr::null_mut();
        check_hr(
            unsafe {
                (mgr.vtbl().create_toast_notifier_with_id)(
                    mgr.as_raw(),
                    app_hs.as_raw(),
                    &mut notifier_raw,
                )
            },
            "IToastNotificationManagerStatics::CreateToastNotifierWithId",
        )?;
        let notifier: ComPtr<IToastNotifierVtbl> = unsafe {
            ComPtr::from_raw(
                notifier_raw,
                "IToastNotificationManagerStatics::CreateToastNotifierWithId",
            )?
        };
        if show {
            check_hr(
                unsafe { (notifier.vtbl().show)(notifier.as_raw(), notification.as_raw()) },
                "IToastNotifier::Show",
            )?;
        }
        Ok(())
    }

    #[cfg(test)]
    mod abi_tests {
        use super::*;

        #[test]
        fn com_struct_layouts_match_windows_abi() {
            assert_eq!(std::mem::size_of::<Guid>(), 16);
            assert_eq!(std::mem::size_of::<PropertyKey>(), 20);
            #[cfg(target_pointer_width = "64")]
            assert_eq!(std::mem::size_of::<PropVariant>(), 24);
            #[cfg(target_pointer_width = "32")]
            assert_eq!(std::mem::size_of::<PropVariant>(), 16);
            assert!(WindowsToastSink::new().auto_register);
            assert!(!WindowsToastSink::new().with_auto_register(false).auto_register);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let id = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "mpt_rn_notify_{}_{}_{}",
                tag,
                std::process::id(),
                id
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn recording_sink_writes_jsonl_and_suppresses_health_and_claude_task() {
        let tmp = TempDir::new("record");
        let rec_path = tmp.path().join("toasts.jsonl");
        let sink = Arc::new(RecordingSink::new(rec_path.clone(), "test-provider"));
        let tracker = DeliveryTracker::new(tmp.path().to_path_buf(), sink);
        let cancel = CancellationToken::new();

        let health = RemoteNotificationRecord {
            id: "h1".into(),
            content_kind: "system_health".into(),
            message: "[CHRS 健康] ok".into(),
            ..Default::default()
        };
        let task = RemoteNotificationRecord {
            id: "t1".into(),
            message: "[Claude Task] auto stop".into(),
            ..Default::default()
        };
        let normal = RemoteNotificationRecord {
            id: "n1".into(),
            channel: "default".into(),
            message: "> question\n\n[Codex] answer".into(),
            ..Default::default()
        };

        let shown = tracker.dispatch_banners(&[health, task, normal], true, &cancel);
        assert_eq!(shown, 1);

        let lines: Vec<String> = fs::read_to_string(&rec_path)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        assert_eq!(lines.len(), 1);
        let val: serde_json::Value = serde_json::from_str(&lines[0]).unwrap();
        assert_eq!(val["id"], "n1");
        assert_eq!(val["title"], "Codex");
        assert_eq!(val["body"], "answer");
        assert_eq!(val["scenario"], "reminder");
        assert_eq!(val["activationUri"], "mypowertools://remote-notification?id=n1");

        let snap = DeliveryTracker::load_persisted(tmp.path());
        assert_eq!(snap.state, "recorded");
        assert_eq!(snap.last_message_id, "n1");
    }

    #[test]
    fn recording_sink_suppresses_agent_internal_and_historical_callbacks() {
        let tmp = TempDir::new("suppress_internal");
        let rec_path = tmp.path().join("toasts.jsonl");
        let sink = Arc::new(RecordingSink::new(rec_path.clone(), "test-provider"));
        let tracker = DeliveryTracker::new(tmp.path().to_path_buf(), sink);
        let cancel = CancellationToken::new();

        let internal = RemoteNotificationRecord {
            id: "i1".into(),
            content_kind: "agent_internal".into(),
            message: "[Claude] internal".into(),
            ..Default::default()
        };
        let hist_claude = RemoteNotificationRecord {
            id: "i2".into(),
            source_client: "claude".into(),
            source_event_id: crate::model::HISTORICAL_CLAUDE_INTERNAL_EVENT_IDS[0].into(),
            message: "[Claude] old internal".into(),
            ..Default::default()
        };
        let codex_cb = RemoteNotificationRecord {
            id: "i3".into(),
            message: format!("[Codex] {} ping", crate::model::CODEX_CAMPAIGN_CALLBACK_MARKER),
            ..Default::default()
        };

        let shown = tracker.dispatch_banners(&[internal, hist_claude, codex_cb], false, &cancel);
        assert_eq!(shown, 0);
        assert!(!rec_path.exists());
    }

    #[test]
    fn activation_registration_plan_builds_expected_entries_without_side_effects() {
        let exe = Path::new(r"C:\Apps\MyPowerTools\RemoteNotifications.Service.exe");
        let programs = Path::new(r"C:\Users\demo\AppData\Roaming\Microsoft\Windows\Start Menu\Programs");
        let plan = ActivationRegistrationPlan::for_executable(exe, Some(programs)).unwrap();
        assert_eq!(plan.app_user_model_id, APP_USER_MODEL_ID);
        assert_eq!(plan.protocol_scheme, PROTOCOL_SCHEME);
        assert_eq!(plan.registry_entries.len(), 4);
        assert!(plan.registry_entries.iter().any(|e| {
            e.sub_key == r"Software\Classes\mypowertools\shell\open\command"
                && e.value.contains("--remote-notification-activation \"%1\"")
        }));
        assert!(plan.shortcut_path.as_deref().unwrap().ends_with("MyPowerTools.lnk"));

        assert!(ActivationRegistrationPlan::for_executable(Path::new("bad\nexe"), None).is_err());
    }

    mod macos_sink_tests {
        use super::*;
        use crate::notifications::macos_notification::{
            MacAuthStatus, MacNotificationProvider, MacNotificationRequest, MacOsNotificationSink,
            MacPublishError,
        };
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct FakeMacProvider {
            status: Mutex<MacAuthStatus>,
            status_calls: AtomicUsize,
            published: Mutex<Vec<(MacNotificationRequest, bool)>>,
            publish_err: Mutex<Option<MacPublishError>>,
        }

        impl FakeMacProvider {
            fn new(status: MacAuthStatus) -> Arc<Self> {
                Arc::new(Self {
                    status: Mutex::new(status),
                    status_calls: AtomicUsize::new(0),
                    published: Mutex::new(Vec::new()),
                    publish_err: Mutex::new(None),
                })
            }
        }

        impl MacNotificationProvider for FakeMacProvider {
            fn authorization_status(&self) -> MacAuthStatus {
                self.status_calls.fetch_add(1, Ordering::SeqCst);
                *self.status.lock().unwrap()
            }

            fn publish(
                &self,
                request: &MacNotificationRequest,
                allow_unidentified_dev_fallback: bool,
            ) -> Result<(), MacPublishError> {
                self.published
                    .lock()
                    .unwrap()
                    .push((request.clone(), allow_unidentified_dev_fallback));
                if let Some(err) = self.publish_err.lock().unwrap().clone() {
                    return Err(err);
                }
                Ok(())
            }
        }

        fn sample_envelope() -> ToastEnvelope {
            let rec = RemoteNotificationRecord {
                id: "mac-1".into(),
                channel: "default".into(),
                message: "[Codex] hello macOS".into(),
                ..Default::default()
            };
            ToastEnvelope::from_record(&rec, "mac-1", false)
        }

        #[test]
        fn startup_never_prompts_and_publish_requests_authorization_by_default() {
            let tmp = TempDir::new("mac_startup_and_default_prompt");
            let provider = FakeMacProvider::new(MacAuthStatus::NotDetermined);
            let sink = Arc::new(MacOsNotificationSink::with_provider(
                provider.clone(),
                false,
            ));
            let tracker = DeliveryTracker::new(tmp.path().to_path_buf(), sink);

            // DeliveryTracker::new calls initial_state/authorization/initial_error; cached to 1 probe.
            assert_eq!(provider.status_calls.load(Ordering::SeqCst), 1);
            assert!(provider.published.lock().unwrap().is_empty());
            let snap = tracker.snapshot();
            assert_eq!(snap.state, "permission-required");
            assert_eq!(snap.authorization, "not-determined");

            // Probe never calls publish().
            let probed = tracker.probe();
            assert!(!probed.shown);
            assert_eq!(probed.state, "permission-required");
            assert!(provider.published.lock().unwrap().is_empty());

            // Default publish delegates when NotDetermined so macOS prompts for authorization.
            let rec = RemoteNotificationRecord {
                id: "mac-1".into(),
                channel: "default".into(),
                message: "[Codex] hello macOS".into(),
                ..Default::default()
            };
            let shown = tracker.dispatch_banners(&[rec], false, &CancellationToken::new());
            assert_eq!(shown, 1);
            assert_eq!(provider.published.lock().unwrap().len(), 1);
            assert_eq!(tracker.snapshot().state, "shown");
        }

        #[test]
        fn opt_out_prompt_on_publish_suppresses_not_determined_delivery() {
            let provider = FakeMacProvider::new(MacAuthStatus::NotDetermined);
            let sink = MacOsNotificationSink::with_provider(provider.clone(), false)
                .with_prompt_on_publish(false);
            let outcome = sink.publish(&sample_envelope());
            assert!(!outcome.shown);
            assert_eq!(outcome.state, "permission-required");
            assert!(provider.published.lock().unwrap().is_empty());
        }

        #[test]
        fn authorized_provisional_denied_and_unavailable_policies() {
            // Authorized delivers with activation URI and suppresses silent categories.
            let tmp = TempDir::new("mac_authorized");
            let auth_provider = FakeMacProvider::new(MacAuthStatus::Authorized);
            let sink = Arc::new(MacOsNotificationSink::with_provider(
                auth_provider.clone(),
                false,
            ));
            let tracker = DeliveryTracker::new(tmp.path().to_path_buf(), sink);
            let health = RemoteNotificationRecord {
                id: "h1".into(),
                content_kind: "system_health".into(),
                message: "[CHRS 健康] ok".into(),
                ..Default::default()
            };
            let normal = RemoteNotificationRecord {
                id: "mac-1".into(),
                channel: "default".into(),
                message: "> quote\n\n[Codex] body".into(),
                ..Default::default()
            };
            let shown = tracker.dispatch_banners(&[health, normal], false, &CancellationToken::new());
            assert_eq!(shown, 1);
            let sent = auth_provider.published.lock().unwrap();
            assert_eq!(sent.len(), 1);
            assert_eq!(sent[0].0.id, "mac-1");
            assert_eq!(sent[0].0.title, "Codex");
            assert_eq!(sent[0].0.body, "body");
            assert_eq!(
                sent[0].0.activation_uri.as_deref(),
                Some("mypowertools://remote-notification?id=mac-1")
            );
            assert!(!sent[0].1);

            // Live refresh sees newly granted Provisional status on probe + publish.
            let live = FakeMacProvider::new(MacAuthStatus::NotDetermined);
            let live_tracker = DeliveryTracker::new(
                tmp.path().join("live"),
                Arc::new(MacOsNotificationSink::with_provider(live.clone(), false)),
            );
            assert_eq!(live_tracker.snapshot().authorization, "not-determined");
            *live.status.lock().unwrap() = MacAuthStatus::Provisional;
            assert_eq!(live_tracker.probe().state, "ready");
            assert_eq!(live_tracker.snapshot().authorization, "provisional");

            // Denied never calls publish even when dev fallback is true.
            let denied = FakeMacProvider::new(MacAuthStatus::Denied);
            let denied_sink = MacOsNotificationSink::with_provider(denied.clone(), true);
            let denied_out = denied_sink.publish(&sample_envelope());
            assert!(!denied_out.shown);
            assert_eq!(denied_out.state, "permission-denied");
            assert!(denied.published.lock().unwrap().is_empty());

            // Unavailable refuses fallback by default, delegates only when explicitly enabled.
            let unavail_no_fb = FakeMacProvider::new(MacAuthStatus::Unavailable);
            let s1 = MacOsNotificationSink::with_provider(unavail_no_fb.clone(), false);
            let o1 = s1.publish(&sample_envelope());
            assert!(!o1.shown);
            assert_eq!(o1.state, "unavailable");
            assert!(unavail_no_fb.published.lock().unwrap().is_empty());

            let unavail_fb = FakeMacProvider::new(MacAuthStatus::Unavailable);
            let s2 = MacOsNotificationSink::with_provider(unavail_fb.clone(), true);
            let o2 = s2.publish(&sample_envelope());
            assert!(o2.shown);
            assert_eq!(unavail_fb.published.lock().unwrap().len(), 1);
            assert!(unavail_fb.published.lock().unwrap()[0].1);
        }

        #[test]
        fn maps_provider_errors_cleanly() {
            let p = FakeMacProvider::new(MacAuthStatus::Authorized);
            let sink = MacOsNotificationSink::with_provider(p.clone(), false);

            *p.publish_err.lock().unwrap() = Some(MacPublishError {
                state_code: "permission-required",
                message: "declined".into(),
            });
            assert_eq!(sink.publish(&sample_envelope()).state, "permission-denied");

            *p.publish_err.lock().unwrap() = Some(MacPublishError {
                state_code: "unavailable",
                message: "offline".into(),
            });
            assert_eq!(sink.publish(&sample_envelope()).state, "unavailable");

            *p.publish_err.lock().unwrap() = Some(MacPublishError {
                state_code: "no-bundle",
                message: "missing bundle id".into(),
            });
            assert_eq!(sink.publish(&sample_envelope()).state, "delivery-failed");
        }
    }
}
