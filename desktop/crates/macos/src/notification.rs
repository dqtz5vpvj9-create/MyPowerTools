//! macOS system notifications and activation handling via `UserNotifications`.
//!
//! Direct port of `src/MyPowerTools.Platform.Mac/MacUserNotificationService.cs` and
//! `mpt_notification_*` from `native/macos/MptMacNative/MptMacNative.mm`.
//!
//! The `UNUserNotificationCenterDelegate` singleton is installed during both
//! [`authorization_status`] probes and [`publish`] calls so notifications delivered
//! before a worker restart remain actionable.
//!
//! Production notifications never silently fall back to non-clickable `osascript` banners.
//! Only callers that explicitly pass `allow_unidentified_dev_fallback = true` (or opt in
//! via `MPT_ALLOW_UNIDENTIFIED_NOTIFICATION_FALLBACK=1`) may use the `osascript` fallback.

use std::sync::{Arc, OnceLock, RwLock};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::error::{MacError, notification_code};

/// Authorization probe timeout matching legacy `MptMacNative.mm`.
pub const AUTH_STATUS_TIMEOUT: Duration = Duration::from_secs(5);
/// Authorization prompt timeout matching legacy `MptMacNative.mm`.
pub const AUTH_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// Notification delivery timeout matching legacy `MptMacNative.mm`.
pub const DELIVERY_TIMEOUT: Duration = Duration::from_secs(10);

/// Environment variable that explicitly enables the dev-only `osascript` fallback.
pub const DEV_FALLBACK_ENV_VAR: &str = "MPT_ALLOW_UNIDENTIFIED_NOTIFICATION_FALLBACK";

/// Authorization state reported by `UNUserNotificationCenter`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum NotificationAuthorizationStatus {
    Unavailable,
    TimedOut,
    NotDetermined,
    Denied,
    Authorized,
    Provisional,
}

impl NotificationAuthorizationStatus {
    /// Legacy string label matching `MacUserNotificationService.GetAuthorizationStatus`.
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

/// Request payload for publishing a desktop notification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopNotificationRequest {
    pub id: String,
    pub title: String,
    pub body: String,
    pub activation_uri: Option<String>,
}

impl DesktopNotificationRequest {
    pub fn new(id: impl Into<String>, title: impl Into<String>, body: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            title: title.into(),
            body: body.into(),
            activation_uri: None,
        }
    }

    pub fn with_activation_uri(mut self, uri: impl Into<String>) -> Self {
        self.activation_uri = Some(uri.into());
        self
    }

    /// Returns a non-empty identifier, generating a timestamped fallback when blank.
    pub fn effective_id(&self) -> String {
        if self.id.trim().is_empty() {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            format!("mpt-{nanos}")
        } else {
            self.id.clone()
        }
    }
}

/// Payload delivered when a user clicks or interacts with a published notification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotificationActivation {
    pub identifier: String,
    pub activation_uri: Option<String>,
    pub action_identifier: String,
}

/// Callback invoked when the user activates a notification.
///
/// Returning `true` marks the activation as handled in-process and skips calling
/// `NSWorkspace.sharedWorkspace.openURL`.
pub type NotificationActivationHandler =
    Arc<dyn Fn(NotificationActivation) -> bool + Send + Sync + 'static>;

fn activation_handler_slot() -> &'static RwLock<Option<NotificationActivationHandler>> {
    static SLOT: OnceLock<RwLock<Option<NotificationActivationHandler>>> = OnceLock::new();
    SLOT.get_or_init(|| RwLock::new(None))
}

/// Installs an in-process handler for notification click/activation events.
pub fn set_activation_handler(handler: Option<NotificationActivationHandler>) {
    if let Ok(mut guard) = activation_handler_slot().write() {
        *guard = handler;
    }
}

/// Dispatches an activation event to the registered handler (returning whether handled).
pub fn dispatch_activation(event: NotificationActivation) -> bool {
    let handler = activation_handler_slot()
        .read()
        .ok()
        .and_then(|guard| guard.clone());
    handler.is_some_and(|cb| cb(event))
}

/// Processes a notification activation by running the in-process handler first and
/// falling back to `open_url` only when unhandled and `activation_uri` passes
/// [`is_safe_activation_uri`].
#[cfg(any(target_os = "macos", test))]
pub(crate) fn handle_notification_activation(
    event: NotificationActivation,
    open_url: impl FnOnce(&str),
) -> bool {
    let uri = event.activation_uri.clone();
    let handled = dispatch_activation(event);
    if !handled
        && let Some(uri) = uri
        && is_safe_activation_uri(&uri)
    {
        open_url(&uri);
    }
    handled
}

/// Escapes a string literal for embedding inside an AppleScript `display notification` command.
pub fn escape_applescript_string(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len() + 2);
    escaped.push('"');
    for ch in value.chars() {
        match ch {
            '\\' => escaped.push_str("\\\\"),
            '"' => escaped.push_str("\\\""),
            '\r' => escaped.push_str("\\r"),
            '\n' => escaped.push_str("\\n"),
            _ => escaped.push(ch),
        }
    }
    escaped.push('"');
    escaped
}

/// Builds the AppleScript expression used solely for explicit unidentified dev fallback.
pub fn build_osascript_notification_script(title: &str, body: &str) -> String {
    format!(
        "display notification {} with title {}",
        escape_applescript_string(body),
        escape_applescript_string(title)
    )
}

/// Returns whether the explicit dev fallback environment variable is set to `"1"`.
pub fn dev_fallback_enabled_by_env(env_value: Option<&str>) -> bool {
    env_value == Some("1")
}

/// Validates an activation URI before opening via `NSWorkspace` (`http`, `https`, or `mypowertools`).
pub fn is_safe_activation_uri(uri: &str) -> bool {
    let trimmed = uri.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return false;
    }
    let Some((scheme, rest)) = trimmed.split_once(':') else {
        return false;
    };
    !rest.is_empty()
        && matches!(
            scheme.to_ascii_lowercase().as_str(),
            "mypowertools" | "http" | "https"
        )
}

/// Queries `UNUserNotificationCenter` authorization status.
///
/// Installs the notification delegate as a side effect on macOS so previously delivered
/// notifications remain clickable after restart. Off macOS returns `Unavailable`.
pub fn authorization_status() -> NotificationAuthorizationStatus {
    #[cfg(target_os = "macos")]
    {
        macos::authorization_status()
    }
    #[cfg(not(target_os = "macos"))]
    {
        NotificationAuthorizationStatus::Unavailable
    }
}

/// Publishes a desktop notification via `UNUserNotificationCenter`.
///
/// Uses `allow_unidentified_dev_fallback` only if explicitly enabled by the caller or
/// when `MPT_ALLOW_UNIDENTIFIED_NOTIFICATION_FALLBACK=1`.
pub fn publish(request: &DesktopNotificationRequest) -> Result<(), MacError> {
    let env_val = std::env::var(DEV_FALLBACK_ENV_VAR).ok();
    publish_with_policy(request, dev_fallback_enabled_by_env(env_val.as_deref()))
}

/// Publishes a desktop notification with an explicit dev-fallback policy flag.
pub fn publish_with_policy(
    request: &DesktopNotificationRequest,
    allow_unidentified_dev_fallback: bool,
) -> Result<(), MacError> {
    #[cfg(target_os = "macos")]
    {
        macos::publish(request, allow_unidentified_dev_fallback)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (request, allow_unidentified_dev_fallback);
        Err(MacError::unsupported_platform(
            "notification.desktop",
            "UserNotifications requires macOS.",
        ))
    }
}

/// Backend trait enabling deterministic testing of notification fallback and error policies.
pub trait NotificationBackend {
    fn publish_native(&self, request: &DesktopNotificationRequest) -> Result<(), MacError>;
    fn publish_osascript(&self, script: &str) -> Result<(), MacError>;
}

/// Executes publish logic with explicit fallback rules against a [`NotificationBackend`].
pub fn publish_through_backend(
    request: &DesktopNotificationRequest,
    allow_unidentified_dev_fallback: bool,
    backend: &dyn NotificationBackend,
) -> Result<(), MacError> {
    match backend.publish_native(request) {
        Ok(()) => Ok(()),
        Err(err)
            if matches!(
                err,
                MacError::NoBundleIdentity(_)
                    | MacError::UnsupportedPlatform { .. }
                    | MacError::UnsupportedOsVersion { .. }
                    | MacError::NativeFailure {
                        code: Some(
                            notification_code::NO_BUNDLE
                                | notification_code::UNAVAILABLE
                                | notification_code::OS_UNSUPPORTED
                        ),
                        ..
                    }
            ) || err.state_code() == "unavailable" =>
        {
            if allow_unidentified_dev_fallback {
                let script = build_osascript_notification_script(&request.title, &request.body);
                backend.publish_osascript(&script)
            } else {
                Err(MacError::native(
                    "UserNotifications",
                    format!(
                        "{err} A production notification cannot fall back to a non-clickable osascript banner."
                    ),
                ))
            }
        }
        Err(err) => Err(err),
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use std::process::{Command, Stdio};
    use std::ptr::NonNull;
    use std::sync::{Arc, Condvar, Mutex, Once};
    use std::time::{Duration, Instant};

    use block2::{DynBlock, RcBlock};
    use objc2::runtime::{AnyObject, Bool, ProtocolObject};
    use objc2::{AnyThread, ClassType, MainThreadMarker, define_class, msg_send, rc::Retained};
    use objc2_app_kit::NSWorkspace;
    use objc2_foundation::{
        NSBundle, NSDate, NSDefaultRunLoopMode, NSDictionary, NSError, NSObject, NSObjectProtocol,
        NSRunLoop, NSString, NSURL,
    };
    use objc2_user_notifications::{
        UNAuthorizationOptions, UNAuthorizationStatus, UNMutableNotificationContent,
        UNNotification, UNNotificationPresentationOptions, UNNotificationRequest,
        UNNotificationResponse, UNNotificationSettings, UNNotificationSound,
        UNUserNotificationCenter, UNUserNotificationCenterDelegate,
    };

    use super::{
        AUTH_REQUEST_TIMEOUT, AUTH_STATUS_TIMEOUT, DELIVERY_TIMEOUT, DesktopNotificationRequest,
        NotificationActivation, NotificationAuthorizationStatus,
        build_osascript_notification_script, handle_notification_activation,
    };
    use crate::error::{MacError, notification_code};

    define_class!(
        #[unsafe(super(NSObject))]
        #[thread_kind = AnyThread]
        #[name = "MptRustNotificationDelegate"]
        #[ivars = ()]
        struct MptNotificationDelegate;

        unsafe impl NSObjectProtocol for MptNotificationDelegate {}

        unsafe impl UNUserNotificationCenterDelegate for MptNotificationDelegate {
            #[unsafe(method(userNotificationCenter:willPresentNotification:withCompletionHandler:))]
            fn will_present_notification(
                &self,
                _center: &UNUserNotificationCenter,
                _notification: &UNNotification,
                completion_handler: &DynBlock<dyn Fn(UNNotificationPresentationOptions)>,
            ) {
                let options = UNNotificationPresentationOptions::Banner
                    | UNNotificationPresentationOptions::List
                    | UNNotificationPresentationOptions::Sound;
                completion_handler.call((options,));
            }

            #[unsafe(method(userNotificationCenter:didReceiveNotificationResponse:withCompletionHandler:))]
            fn did_receive_notification_response(
                &self,
                _center: &UNUserNotificationCenter,
                response: &UNNotificationResponse,
                completion_handler: &DynBlock<dyn Fn()>,
            ) {
                // Always invoke `completion_handler` and never unwind across the ObjC boundary.
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    objc2::rc::autoreleasepool(|_| {
                        let request = response.notification().request();
                        let identifier = request.identifier().to_string();
                        let action_identifier = response.actionIdentifier().to_string();
                        let key = NSString::from_str("activationUri");
                        let key_obj: &AnyObject = key.as_ref();
                        let content = request.content();
                        let user_info = content.userInfo();
                        let activation_uri: Option<String> = user_info
                            .objectForKey(key_obj)
                            .and_then(|obj| {
                                let is_str: Bool =
                                    unsafe { msg_send![&*obj, isKindOfClass: NSString::class()] };
                                if is_str.as_bool() {
                                    let ptr = (&*obj as *const AnyObject).cast::<NSString>();
                                    // SAFETY: Verified `isKindOfClass:[NSString class]` above.
                                    Some(unsafe { (*ptr).to_string() })
                                } else {
                                    None
                                }
                            })
                            .filter(|s| !s.is_empty());

                        let _ = handle_notification_activation(
                            NotificationActivation {
                                identifier,
                                activation_uri,
                                action_identifier,
                            },
                            |uri| {
                                if let Some(url) = NSURL::URLWithString(&NSString::from_str(uri)) {
                                    let _ = NSWorkspace::sharedWorkspace().openURL(&url);
                                }
                            },
                        );
                    });
                }));
                completion_handler.call(());
            }
        }
    );

    impl MptNotificationDelegate {
        fn new() -> Retained<Self> {
            let this = Self::alloc().set_ivars(());
            unsafe { msg_send![super(this), init] }
        }
    }

    fn ensure_delegate_installed(center: &UNUserNotificationCenter) {
        static INSTALL_ONCE: Once = Once::new();
        INSTALL_ONCE.call_once(|| {
            let delegate = MptNotificationDelegate::new();
            let proto = ProtocolObject::from_ref(&*delegate);
            center.setDelegate(Some(proto));
            // Keep singleton alive for the entire process lifetime so notifications remain clickable.
            std::mem::forget(delegate);
        });
    }

    fn has_bundle_identifier() -> bool {
        NSBundle::mainBundle()
            .bundleIdentifier()
            .is_some_and(|id| !id.to_string().is_empty())
    }

    fn wait_for_slot<T: Clone>(
        slot: &Arc<(Mutex<Option<T>>, Condvar)>,
        timeout: Duration,
    ) -> Option<T> {
        let deadline = Instant::now() + timeout;
        let is_main = MainThreadMarker::new().is_some();
        let (lock, cvar) = &**slot;

        loop {
            if let Ok(guard) = lock.lock()
                && let Some(value) = guard.as_ref()
            {
                return Some(value.clone());
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            let remaining = deadline - now;
            let slice = remaining.min(Duration::from_millis(10));
            if is_main {
                // Keep main run loop pumping so completion handlers dispatched to main queue fire.
                let run_loop = NSRunLoop::currentRunLoop();
                let until = NSDate::dateWithTimeIntervalSinceNow(slice.as_secs_f64());
                let mode = unsafe { NSDefaultRunLoopMode };
                if !run_loop.runMode_beforeDate(mode, &until)
                    && let Ok(guard) = lock.lock()
                {
                    // Avoid busy-spinning at 100% CPU when no run loop sources are attached.
                    if let Some(value) = guard.as_ref() {
                        return Some(value.clone());
                    }
                    let _ = cvar.wait_timeout(guard, slice);
                }
            } else if let Ok(guard) = lock.lock() {
                if let Some(value) = guard.as_ref() {
                    return Some(value.clone());
                }
                let _ = cvar.wait_timeout(guard, slice);
            }
        }
    }

    fn read_auth_status_inner(
        center: &UNUserNotificationCenter,
        timeout: Duration,
    ) -> NotificationAuthorizationStatus {
        let slot: Arc<(Mutex<Option<NotificationAuthorizationStatus>>, Condvar)> =
            Arc::new((Mutex::new(None), Condvar::new()));
        let slot_cb = Arc::clone(&slot);
        let block = RcBlock::new(move |settings: NonNull<UNNotificationSettings>| {
            let status = unsafe { settings.as_ref().authorizationStatus() };
            let mapped = match status {
                UNAuthorizationStatus::NotDetermined => {
                    NotificationAuthorizationStatus::NotDetermined
                }
                UNAuthorizationStatus::Denied => NotificationAuthorizationStatus::Denied,
                UNAuthorizationStatus::Authorized => NotificationAuthorizationStatus::Authorized,
                UNAuthorizationStatus::Provisional => NotificationAuthorizationStatus::Provisional,
                _ => NotificationAuthorizationStatus::Unavailable,
            };
            let (lock, cvar) = &*slot_cb;
            if let Ok(mut guard) = lock.lock() {
                *guard = Some(mapped);
                cvar.notify_all();
            }
        });
        center.getNotificationSettingsWithCompletionHandler(&block);
        wait_for_slot(&slot, timeout).unwrap_or(NotificationAuthorizationStatus::TimedOut)
    }

    pub fn authorization_status() -> NotificationAuthorizationStatus {
        if !has_bundle_identifier() {
            return NotificationAuthorizationStatus::Unavailable;
        }
        let center = UNUserNotificationCenter::currentNotificationCenter();
        ensure_delegate_installed(&center);
        match read_auth_status_inner(&center, AUTH_STATUS_TIMEOUT) {
            NotificationAuthorizationStatus::TimedOut => {
                NotificationAuthorizationStatus::Unavailable
            }
            status => status,
        }
    }

    pub fn publish(
        request: &DesktopNotificationRequest,
        allow_unidentified_dev_fallback: bool,
    ) -> Result<(), MacError> {
        if !has_bundle_identifier() {
            let err = MacError::NoBundleIdentity(
                "The publishing process has no macOS application bundle identity.".to_owned(),
            );
            if allow_unidentified_dev_fallback {
                return run_osascript(&build_osascript_notification_script(
                    &request.title,
                    &request.body,
                ));
            }
            return Err(MacError::native_code(
                "UserNotifications",
                notification_code::NO_BUNDLE,
                format!(
                    "{err} A production notification cannot fall back to a non-clickable osascript banner."
                ),
            ));
        }

        let center = UNUserNotificationCenter::currentNotificationCenter();
        ensure_delegate_installed(&center);

        match read_auth_status_inner(&center, AUTH_STATUS_TIMEOUT) {
            NotificationAuthorizationStatus::TimedOut => {
                return Err(MacError::TimedOut {
                    operation: "UserNotifications",
                    message: "Authorization probe timed out.".to_owned(),
                });
            }
            NotificationAuthorizationStatus::Denied => {
                return Err(MacError::PermissionRequired {
                    permission: "notifications",
                    message: "macOS notification permission is disabled for MyPowerTools. Enable notifications in System Settings > Notifications > MyPowerTools Remote Notifications.".to_owned(),
                });
            }
            NotificationAuthorizationStatus::NotDetermined => {
                let slot: Arc<(Mutex<Option<Result<bool, String>>>, Condvar)> =
                    Arc::new((Mutex::new(None), Condvar::new()));
                let slot_cb = Arc::clone(&slot);
                let block = RcBlock::new(move |accepted: Bool, error: *mut NSError| {
                    let outcome = if !error.is_null() {
                        Err(unsafe { (*error).localizedDescription().to_string() })
                    } else {
                        Ok(accepted.as_bool())
                    };
                    let (lock, cvar) = &*slot_cb;
                    if let Ok(mut guard) = lock.lock() {
                        *guard = Some(outcome);
                        cvar.notify_all();
                    }
                });
                let options = UNAuthorizationOptions::Alert
                    | UNAuthorizationOptions::Sound
                    | UNAuthorizationOptions::Badge;
                center.requestAuthorizationWithOptions_completionHandler(options, &block);
                match wait_for_slot(&slot, AUTH_REQUEST_TIMEOUT) {
                    None => {
                        return Err(MacError::TimedOut {
                            operation: "UserNotifications",
                            message: "Authorization request timed out.".to_owned(),
                        });
                    }
                    Some(Ok(true)) => {}
                    Some(Ok(false)) => {
                        return Err(MacError::PermissionRequired {
                            permission: "notifications",
                            message: "User declined notification authorization.".to_owned(),
                        });
                    }
                    Some(Err(msg)) => {
                        return Err(MacError::PermissionRequired {
                            permission: "notifications",
                            message: msg,
                        });
                    }
                }
            }
            NotificationAuthorizationStatus::Authorized
            | NotificationAuthorizationStatus::Provisional => {}
            NotificationAuthorizationStatus::Unavailable => {
                if allow_unidentified_dev_fallback {
                    return run_osascript(&build_osascript_notification_script(
                        &request.title,
                        &request.body,
                    ));
                }
                return Err(MacError::native_code(
                    "UserNotifications",
                    notification_code::UNAVAILABLE,
                    "UserNotifications is unavailable.",
                ));
            }
        }

        let content = UNMutableNotificationContent::new();
        content.setTitle(&NSString::from_str(&request.title));
        content.setBody(&NSString::from_str(&request.body));
        content.setSound(Some(&UNNotificationSound::defaultSound()));

        if let Some(uri) = request.activation_uri.as_deref()
            && !uri.is_empty()
        {
            let key = NSString::from_str("activationUri");
            let val = NSString::from_str(uri);
            let dict = NSDictionary::<NSString, NSString>::from_slices(&[&*key], &[&*val]);
            // SAFETY: NSDictionary<NSString, NSString> is a valid property-list userInfo dict.
            unsafe {
                let _: () = msg_send![&*content, setUserInfo: &*dict];
            }
        }

        let id_ns = NSString::from_str(&request.effective_id());
        let un_request =
            UNNotificationRequest::requestWithIdentifier_content_trigger(&id_ns, &content, None);

        let slot: Arc<(Mutex<Option<Option<String>>>, Condvar)> =
            Arc::new((Mutex::new(None), Condvar::new()));
        let slot_cb = Arc::clone(&slot);
        let block = RcBlock::new(move |error: *mut NSError| {
            let err_text = if error.is_null() {
                None
            } else {
                Some(unsafe { (*error).localizedDescription().to_string() })
            };
            let (lock, cvar) = &*slot_cb;
            if let Ok(mut guard) = lock.lock() {
                *guard = Some(err_text);
                cvar.notify_all();
            }
        });
        center.addNotificationRequest_withCompletionHandler(&un_request, Some(&block));

        match wait_for_slot(&slot, DELIVERY_TIMEOUT) {
            None => Err(MacError::TimedOut {
                operation: "UserNotifications",
                message: "Notification delivery timed out.".to_owned(),
            }),
            Some(None) => Ok(()),
            Some(Some(detail)) => Err(MacError::native_code(
                "UserNotifications",
                notification_code::DELIVERY_FAILED,
                format!(
                    "UserNotifications rejected the notification before it entered Notification Center: {detail}"
                ),
            )),
        }
    }

    fn run_osascript(script: &str) -> Result<(), MacError> {
        let output = Command::new("/usr/bin/osascript")
            .args(["-e", script])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()?;
        if output.status.success() {
            return Ok(());
        }
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        if stderr.is_empty() {
            Err(MacError::native(
                "osascript",
                format!(
                    "osascript could not publish the notification (exit code {:?}).",
                    output.status.code()
                ),
            ))
        } else {
            Err(MacError::native(
                "osascript",
                format!("osascript could not publish the notification: {stderr}"),
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    struct FakeBackend {
        native_result: Result<(), MacError>,
        scripts: RefCell<Vec<String>>,
    }

    impl NotificationBackend for FakeBackend {
        fn publish_native(&self, _request: &DesktopNotificationRequest) -> Result<(), MacError> {
            self.native_result.clone()
        }
        fn publish_osascript(&self, script: &str) -> Result<(), MacError> {
            self.scripts.borrow_mut().push(script.to_owned());
            Ok(())
        }
    }

    #[test]
    fn escapes_applescript_strings_and_gates_dev_fallback() {
        let script = build_osascript_notification_script("Title \"A\"", "Body \\ line\nnext");
        assert_eq!(
            script,
            "display notification \"Body \\\\ line\\nnext\" with title \"Title \\\"A\\\"\""
        );
        assert!(dev_fallback_enabled_by_env(Some("1")));
        assert!(!dev_fallback_enabled_by_env(Some("0")));
        assert!(!dev_fallback_enabled_by_env(None));
    }

    #[test]
    fn fallback_runs_only_when_explicitly_opted_in() {
        let req = DesktopNotificationRequest::new("n1", "Hello", "World")
            .with_activation_uri("mypowertools://notifications/n1");

        let denied_backend = FakeBackend {
            native_result: Err(MacError::NoBundleIdentity("no bundle".into())),
            scripts: RefCell::new(Vec::new()),
        };
        let err = publish_through_backend(&req, false, &denied_backend).unwrap_err();
        assert!(err.to_string().contains("osascript"));
        assert!(denied_backend.scripts.borrow().is_empty());

        let opted_in = FakeBackend {
            native_result: Err(MacError::NoBundleIdentity("no bundle".into())),
            scripts: RefCell::new(Vec::new()),
        };
        assert!(publish_through_backend(&req, true, &opted_in).is_ok());
        assert_eq!(opted_in.scripts.borrow().len(), 1);

        // Permission denied must NEVER fall back to osascript even when opted in.
        let perm_denied = FakeBackend {
            native_result: Err(MacError::PermissionRequired {
                permission: "notifications",
                message: "disabled".into(),
            }),
            scripts: RefCell::new(Vec::new()),
        };
        assert_eq!(
            publish_through_backend(&req, true, &perm_denied)
                .unwrap_err()
                .state_code(),
            "permission-required"
        );
        assert!(perm_denied.scripts.borrow().is_empty());

        // Native status codes for missing bundle / unavailable / unsupported OS match policy.
        for code in [
            notification_code::NO_BUNDLE,
            notification_code::UNAVAILABLE,
            notification_code::OS_UNSUPPORTED,
        ] {
            let blocked = FakeBackend {
                native_result: Err(MacError::native_code("UserNotifications", code, "missing")),
                scripts: RefCell::new(Vec::new()),
            };
            assert!(publish_through_backend(&req, false, &blocked).is_err());
            assert!(blocked.scripts.borrow().is_empty());

            let allowed = FakeBackend {
                native_result: Err(MacError::native_code("UserNotifications", code, "missing")),
                scripts: RefCell::new(Vec::new()),
            };
            assert!(publish_through_backend(&req, true, &allowed).is_ok());
            assert_eq!(allowed.scripts.borrow().len(), 1);
        }
    }

    #[test]
    fn activation_uri_safety_and_dispatch_handler() {
        static HANDLER_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _guard = HANDLER_TEST_LOCK.lock().unwrap();

        assert!(is_safe_activation_uri("mypowertools://open/settings"));
        assert!(is_safe_activation_uri("https://example.com/item"));
        assert!(!is_safe_activation_uri("javascript:alert(1)"));
        assert!(!is_safe_activation_uri("file:///etc/passwd"));
        assert!(!is_safe_activation_uri("https://example.com/\nfoo"));
        assert!(!is_safe_activation_uri(""));

        let seen = Arc::new(std::sync::Mutex::new(None));
        let seen_cb = Arc::clone(&seen);
        set_activation_handler(Some(Arc::new(move |ev| {
            *seen_cb.lock().unwrap() = Some(ev);
            true
        })));
        let mut opened = Vec::new();
        let handled = handle_notification_activation(
            NotificationActivation {
                identifier: "id-42".into(),
                activation_uri: Some("mypowertools://notifications/42".into()),
                action_identifier: "default".into(),
            },
            |uri| opened.push(uri.to_owned()),
        );
        assert!(handled);
        assert!(opened.is_empty());
        assert_eq!(seen.lock().unwrap().as_ref().unwrap().identifier, "id-42");

        // Handler returning false falls back to `open_url` only for safe URIs.
        set_activation_handler(Some(Arc::new(|_| false)));
        let handled_safe = handle_notification_activation(
            NotificationActivation {
                identifier: "id-43".into(),
                activation_uri: Some("mypowertools://notifications/43".into()),
                action_identifier: "default".into(),
            },
            |uri| opened.push(uri.to_owned()),
        );
        assert!(!handled_safe);
        assert_eq!(opened, vec!["mypowertools://notifications/43"]);

        let _ = handle_notification_activation(
            NotificationActivation {
                identifier: "id-44".into(),
                activation_uri: Some("javascript:alert(1)".into()),
                action_identifier: "default".into(),
            },
            |uri| opened.push(uri.to_owned()),
        );
        assert_eq!(opened.len(), 1);

        // No handler installed also opens safe URIs and skips empty/unsafe URIs.
        set_activation_handler(None);
        let _ = handle_notification_activation(
            NotificationActivation {
                identifier: "id-45".into(),
                activation_uri: Some("https://example.com/ok".into()),
                action_identifier: "default".into(),
            },
            |uri| opened.push(uri.to_owned()),
        );
        assert_eq!(
            opened,
            vec!["mypowertools://notifications/43", "https://example.com/ok"]
        );

        let _ = handle_notification_activation(
            NotificationActivation {
                identifier: "id-46".into(),
                activation_uri: None,
                action_identifier: "dismiss".into(),
            },
            |uri| opened.push(uri.to_owned()),
        );
        assert_eq!(opened.len(), 2);
    }

    #[test]
    fn authorization_status_labels_match_legacy_contract() {
        assert_eq!(
            NotificationAuthorizationStatus::NotDetermined.as_str(),
            "not-determined"
        );
        assert_eq!(NotificationAuthorizationStatus::Denied.as_str(), "denied");
        assert_eq!(
            NotificationAuthorizationStatus::Authorized.as_str(),
            "authorized"
        );
        assert_eq!(
            NotificationAuthorizationStatus::Provisional.as_str(),
            "provisional"
        );
        assert_eq!(
            NotificationAuthorizationStatus::Unavailable.as_str(),
            "unavailable"
        );
        assert_eq!(
            NotificationAuthorizationStatus::TimedOut.as_str(),
            "unavailable"
        );
    }
}
