//! Rust macOS platform layer for MyPowerTools desktop and Core runtimes.
//!
//! Targets **macOS 13.0 (Ventura)** minimum using pure `objc2` framework bindings
//! (`AppKit`, `Foundation`, `UserNotifications`) plus minimal C-ABI bindings to `Carbon`,
//! `ApplicationServices`, `CoreFoundation`, and Darwin `libproc` — replacing the legacy
//! .NET `MyPowerTools.Platform.Mac` and `native/macos/MptMacNative` Objective-C++ library.
//!
//! # Startup, shutdown, and UI handoff
//! 1. Call [`run_tray`] (or [`run_tray_with_background_core`] / feature-gated
//!    `run_tray_with_tokio`) from the **process main thread** so AppKit owns `NSRunLoop`.
//! 2. The tray starts with `NSApplicationActivationPolicy::Accessory` (menu bar agent,
//!    no Dock icon required until a window process attaches).
//! 3. Clicking menu bar items or reopening the app invokes your `Fn(String) + Send + Sync + 'static`
//!    callback with canonical events:
//!    - [`TRAY_EVENT_SHOW`] (`"show"`): show or focus the desktop UI window (or spawn the UI helper).
//!    - [`TRAY_EVENT_PALETTE`] (`"palette"`): open the command palette.
//!    - [`TRAY_EVENT_QUIT`] (`"quit"`): shut down background services and exit.
//!    - [`TRAY_EVENT_CLOSE_SHELL_ONLY`] (`"close-shell-only"`): close only the UI process while
//!      keeping background tasks, menu bar, and hotkeys active (confirmed via modal `NSAlert`).
//! 4. Background runtimes update quota ring display or stop the run loop via [`TrayHandle`].
//! 5. When compiling on Windows or Linux, all macOS framework modules compile out cleanly
//!    behind `#[cfg(target_os = "macos")]` and return [`MacError::UnsupportedPlatform`]
//!    (or `unsupported` [`OperationResult`]) with zero side effects.

pub mod accessibility;
pub mod adb;
pub mod capabilities;
pub mod clipboard;
pub mod error;
pub mod hotkey;
pub mod keycodes;
pub mod launchd;
pub mod lifecycle;
pub mod memory;
pub mod notification;
pub mod quota;
pub mod shortcut;
pub mod tray;

pub use accessibility::{
    AccessibilityProbe, PERMISSION_HINT_EN, PERMISSION_HINT_ZH, SystemAccessibilityProbe,
    accessibility_settings_url, check_trust_with_prompt, is_trusted, permission_hint,
};
pub use adb::{
    ADB_SCAN_TIMEOUT, MacAdbDevice, MacAdbDiscoveryResult, list_devices, parse_adb_devices,
    resolve_adb_path,
};
pub use capabilities::{
    CapabilityDescriptor, MINIMUM_MACOS_VERSION, PlatformId, PlatformTrayHost,
    current_macos_version, ensure_macos_13, mac_capabilities, resolve_capability,
};
pub use clipboard::{ClipboardImagePayload, parse_png_dimensions, read_png, read_text, write_text};
pub use error::{MacError, OperationResult, ServiceStatus, notification_code};
pub use hotkey::{
    EVENT_HOTKEY_EXISTS_ERR, EVENT_LOOP_QUIT_ERR, EVENT_NOT_HANDLED_ERR, HOTKEY_SIGNATURE,
    HotkeyBackend, HotkeyCallback, HotkeyInvocation, HotkeyRegistration, HotkeyRegistry,
    MacGlobalHotkeyService,
};
pub use keycodes::{
    CARBON_CMD_KEY_MASK, CARBON_CONTROL_KEY_MASK, CARBON_OPTION_KEY_MASK, CARBON_SHIFT_KEY_MASK,
    CG_FLAG_COMMAND, CG_FLAG_CONTROL, CG_FLAG_OPTION, CG_FLAG_SHIFT, KVK_COMMAND, KVK_CONTROL,
    KVK_OPTION, KVK_SHIFT, KeyboardShortcutGesture, MOD_ALT, MOD_CONTROL, MOD_SHIFT, MOD_WIN,
    MacHotkeyGesture, modifier_sequence, normalize_gesture, to_carbon_modifiers, try_map_key,
};
pub use launchd::{
    LaunchctlOutput, LaunchctlRunner, LaunchdAgentSpec, LaunchdAutostart, LaunchdServiceManager,
    agent_plist_path, autostart_label, escape_xml, gui_domain, host_agent_label,
    matches_launchd_job, owned_by_launchd_with, render_agent_plist, render_command_plist,
    runner_hosts_services, service_target, should_use_bundled_units, validate_label,
    write_plist_atomic,
};
pub use lifecycle::{
    AppHiddenCallback, AppHiddenObserver, CloseBehavior, LifecycleAction, LifecycleEvent,
    WindowLifecycleState, activate_application, hide_application, set_application_icon,
    set_process_name, unhide_application,
};
pub use memory::{
    CancelHandle, FootprintRow, FootprintSnapshot, MacMemoryPreference, ProcessEntry, ProcessMap,
    WindowMemoryController, current_memory_snapshot, default_memory_trim_enabled,
    installed_app_path, installed_app_path_from_executable, measure_group, memory_process_label,
    process_private_bytes, relieve_malloc_pressure, select_process_group,
};
pub use notification::{
    AUTH_REQUEST_TIMEOUT, AUTH_STATUS_TIMEOUT, DELIVERY_TIMEOUT, DEV_FALLBACK_ENV_VAR,
    DesktopNotificationRequest, NotificationActivation, NotificationActivationHandler,
    NotificationAuthorizationStatus, NotificationBackend, authorization_status,
    build_osascript_notification_script, escape_applescript_string, is_safe_activation_uri,
    publish, publish_through_backend, publish_with_policy, set_activation_handler,
};
pub use quota::{
    CodexQuotaSnapshot, CodexQuotaWindow, MAX_SESSION_FILES, QUOTA_REFRESH_INTERVAL,
    QUOTA_RETRY_INTERVAL, SESSION_TAIL_BYTES, build_quota_tooltip, format_reset_countdown,
    next_quota_refresh_delay, parse_app_server_response, parse_session_event, quota_accent_color,
    read_quota_from_sessions_dir,
};
pub use shortcut::{
    KeyEvent, KeyboardEventSink, build_shortcut_events, send_shortcut, send_shortcut_with,
};
#[cfg(feature = "tokio-runtime")]
pub use tray::run_tray_with_tokio;
pub use tray::{
    MEMORY_MENU_ITEM_ID, SHELL_BUNDLE_IDENTIFIER, TEXT_ONLY_ICON_SENTINEL,
    TRAY_EVENT_CLOSE_SHELL_ONLY, TRAY_EVENT_PALETTE, TRAY_EVENT_QUIT, TRAY_EVENT_SHOW,
    TrayExitReason, TrayHandle, TrayMenuItem, TrayOptions, format_quota_button_title,
    normalize_tray_event, request_detached_exit, run_tray, run_tray_with_background_core,
    run_tray_with_options, stop_status_application,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_api_exports_are_usable_cross_platform() {
        let _id = PlatformId::macos_current_arch();
        assert_eq!(MINIMUM_MACOS_VERSION, (13, 0, 0));
        assert_eq!(normalize_tray_event("open-shell"), TRAY_EVENT_SHOW);
        assert_eq!(normalize_tray_event("command-palette"), TRAY_EVENT_PALETTE);
        assert_eq!(normalize_tray_event("exit-application"), TRAY_EVENT_QUIT);
        assert_eq!(mac_capabilities().len(), 17);
        assert_eq!(process_private_bytes(0), None);
    }
}
