//! `mpt-web`: on-demand native web panel and protected cloud provider sign-in host.
//!
//! Replaces `MyPowerTools.WebToolHost` and desktop `CloudAuthorization` with a standalone,
//! zero-.NET Rust library and helper binary.
//!
//! - Windows: WebView2 (`src/platform/windows_webview2.rs`) + Win32 Job Objects & WinHTTP.
//! - macOS: WKWebView (`src/platform/macos_wkwebview.m`) + non-persistent data store for login.
//! - Core policy, origin validation, redaction, cloud callback parsing, quick-panel fallback,
//!   child-tree lifecycle, and 60-second idle suspend are fully cross-platform and tested.

pub mod cli;
pub mod cloud_auth;
pub mod error;
pub mod lifecycle;
pub mod manager;
pub mod platform;
pub mod policy;
pub mod protocol;
pub mod quick_panel;
pub mod redact;
pub mod shortcut;

pub use cli::{CliCommand, SurfaceLaunchArgs, parse_cli_args, usage_text};
pub use cloud_auth::{
    BAIDU_CALLBACK_HOST, BAIDU_DRIVER_TXT, BAIDU_HTTP_TIMEOUT, BAIDU_OPENLIST_REQUEST_URL,
    CloudAuthorizationResult, CloudCookieSeed, CloudNavigationAction, CloudProvider,
    EphemeralProfileGuard, MAX_OPENLIST_RESPONSE_BYTES, QUARK_LOGIN_URL, baidu_refresh_token,
    classify_cloud_navigation, extract_quark_cookie, parse_baidu_login_url_from_openlist,
    parse_cloud_login_stdout, validate_and_decorate_baidu_login_url,
};
pub use error::HostError;
pub use lifecycle::{
    ChildTreeGuard, ChildTreeRegistry, ParentWatcher, ProcessProbe, SystemProcessProbe,
    validate_parent_pid,
};
pub use manager::{
    BackendLaunchConfig, Clock, CloudLoginHost, DEFAULT_IDLE_SUSPEND_AFTER, InstanceKey,
    InstanceSnapshot, ManualClock, SurfaceRequest, SystemClock, WebBackend, WebBackendFactory,
    WebHostManager,
};
pub use platform::{
    NativeExternalUrlLauncher, native_webview_compiled, run_cloud_login, run_standalone_surface,
};
pub use policy::{
    MAX_TOOL_ID_LENGTH, NormalizedOrigin, OriginPolicy, PrivacyBoundary, SurfaceKind,
    WebPermission, WebPrivileges, is_supported_route_id, is_supported_tool_id, parse_http_url,
    parse_supported_web_uri, validate_supported_web_url,
};
pub use protocol::{
    HostBounds, HostCommand, HostEvent, HostEventPayload, MAXIMUM_FRAME_LENGTH,
    MAXIMUM_STATE_MESSAGE_LENGTH, PROTOCOL_VERSION, SurfaceState, read_bounded_frame,
};
pub use quick_panel::{
    ExternalFallbackPolicy, ExternalUrlLauncher, derive_tool_id_from_file_name,
    is_quick_panel_candidate, normalize_quick_panel,
};
pub use redact::{redact_secrets, sanitize_url_for_log};
pub use shortcut::{
    MAXIMUM_GESTURE_LENGTH, MAXIMUM_SHORTCUT_MESSAGE_LENGTH, SHORTCUT_FORWARDING_JS,
    WebShortcutBinding, WebShortcutConfiguration, WebShortcutMessage, build_document_start_script,
    create_bridge_failure,
};
