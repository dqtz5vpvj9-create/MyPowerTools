//! Platform-guarded OS primitives and native webview helpers.

use std::path::PathBuf;
use std::process::{Child, Command};
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use url::Url;

use crate::cli::SurfaceLaunchArgs;
use crate::cloud_auth::{CloudAuthorizationResult, CloudProvider};
use crate::error::HostError;
use crate::quick_panel::ExternalUrlLauncher;

#[cfg(target_os = "windows")]
mod windows_os;
#[cfg(all(target_os = "windows", feature = "native-webview"))]
mod windows_webview2;

#[cfg(unix)]
mod unix_os;
#[cfg(all(target_os = "macos", feature = "native-webview"))]
mod macos_wkwebview;

#[cfg(target_os = "windows")]
pub(crate) use windows_os::{
    OsChildTreeHandle, attach_child_tree, is_process_alive, local_data_root, open_external_url,
    prepare_child_tree, terminate_child_tree, wait_for_process_exit,
};

#[cfg(unix)]
pub(crate) use unix_os::{
    OsChildTreeHandle, attach_child_tree, is_process_alive, local_data_root, open_external_url,
    prepare_child_tree, terminate_child_tree, wait_for_process_exit,
};

#[cfg(not(any(target_os = "windows", unix)))]
#[derive(Debug, Default)]
pub(crate) struct OsChildTreeHandle;

#[cfg(not(any(target_os = "windows", unix)))]
pub(crate) fn is_process_alive(_pid: u32) -> bool {
    false
}

#[cfg(not(any(target_os = "windows", unix)))]
pub(crate) fn wait_for_process_exit(_pid: u32, _stop: &AtomicBool) -> bool {
    true
}

#[cfg(not(any(target_os = "windows", unix)))]
pub(crate) fn prepare_child_tree(_command: &mut Command) -> Result<OsChildTreeHandle, HostError> {
    Ok(OsChildTreeHandle)
}

#[cfg(not(any(target_os = "windows", unix)))]
pub(crate) fn attach_child_tree(
    _handle: &OsChildTreeHandle,
    _child: &Child,
) -> Result<(), HostError> {
    Ok(())
}

#[cfg(not(any(target_os = "windows", unix)))]
pub(crate) fn terminate_child_tree(_handle: &OsChildTreeHandle, _pid: u32) {}

#[cfg(not(any(target_os = "windows", unix)))]
pub(crate) fn open_external_url(_url: &Url) -> Result<(), HostError> {
    Err(HostError::unavailable(
        "External URL launching is unavailable on this platform.",
    ))
}

#[cfg(not(any(target_os = "windows", unix)))]
pub(crate) fn local_data_root() -> Result<PathBuf, HostError> {
    Err(HostError::unavailable(
        "Local application data directory is unavailable on this platform.",
    ))
}

/// Real OS external URL launcher (always gated by `ExternalFallbackPolicy` before calling).
#[derive(Debug, Default, Clone, Copy)]
pub struct NativeExternalUrlLauncher;

impl ExternalUrlLauncher for NativeExternalUrlLauncher {
    fn open(&self, url: &Url) -> Result<(), HostError> {
        open_external_url(url)
    }
}

/// Reports whether the embedded native web engine was compiled in for this target.
pub const fn native_webview_compiled() -> bool {
    cfg!(all(
        feature = "native-webview",
        any(target_os = "windows", target_os = "macos")
    ))
}

/// Runs the standalone on-demand web panel host loop until shutdown or parent exit.
pub fn run_standalone_surface(args: SurfaceLaunchArgs) -> Result<(), HostError> {
    #[cfg(all(target_os = "windows", feature = "native-webview"))]
    {
        return windows_webview2::run_surface(args);
    }
    #[cfg(all(target_os = "macos", feature = "native-webview"))]
    {
        return macos_wkwebview::run_surface(args);
    }
    #[cfg(not(all(
        feature = "native-webview",
        any(target_os = "windows", target_os = "macos")
    )))]
    {
        let _ = args;
        Err(HostError::unavailable(
            "Embedded native web view is unavailable in this build. Rebuild with native-webview on Windows (WebView2) or macOS (WKWebView).",
        ))
    }
}

/// Runs the standalone protected cloud login window.
///
/// Returns `Ok(Some(result))` on success or `Ok(None)` when the user cancels/closes.
pub fn run_cloud_login(
    provider: CloudProvider,
) -> Result<Option<CloudAuthorizationResult>, HostError> {
    #[cfg(all(target_os = "windows", feature = "native-webview"))]
    {
        return windows_webview2::run_cloud_login(provider);
    }
    #[cfg(all(target_os = "macos", feature = "native-webview"))]
    {
        return macos_wkwebview::run_cloud_login(provider);
    }
    #[cfg(not(all(
        feature = "native-webview",
        any(target_os = "windows", target_os = "macos")
    )))]
    {
        let _ = provider;
        Err(HostError::unavailable(
            "Protected cloud sign-in requires Windows WebView2 or macOS WKWebView.",
        ))
    }
}

/// Performs a strict HTTPS GET with redirects disabled, used for OpenList Baidu authorization.
#[cfg(target_os = "windows")]
#[allow(dead_code)]
pub(crate) fn http_get_no_redirect(
    url: &Url,
    timeout: Duration,
    max_bytes: usize,
) -> Result<Vec<u8>, HostError> {
    windows_os::winhttp_get_no_redirect(url, timeout, max_bytes)
}

/// Ensures `std::time::Duration` and `local_data_root` stay wired across all targets.
#[allow(dead_code)]
pub(crate) fn default_data_root() -> Result<PathBuf, HostError> {
    let _ = Duration::from_secs(0);
    local_data_root()
}
