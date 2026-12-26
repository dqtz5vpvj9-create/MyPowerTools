//! AppKit menu bar `NSStatusItem` tray host, quota display, memory submenu, and `run_tray`.
//!
//! Direct port of `src/MyPowerTools.Platform.Mac/MacStatusItemTrayService.cs`,
//! `src/MyPowerTools.Platform.Mac/MacRunnerTray.cs`, and `MPTStatusItemHost` from
//! `native/macos/MptMacNative/MptMacNative.mm`.
//!
//! # Threading model
//! AppKit requires `NSApplication` and `NSStatusItem` to run on the **process main thread**.
//! Core / async workloads (including a Tokio runtime) run on a background thread and
//! interact with the tray exclusively through [`TrayHandle`], which marshals updates onto
//! the GCD main queue.
//!
//! # Canonical events
//! [`run_tray`] delivers normalized event strings to the caller's closure:
//! - [`TRAY_EVENT_SHOW`] (`"show"`) — show/focus the desktop window (also emitted on Dock reopen).
//! - [`TRAY_EVENT_PALETTE`] (`"palette"`) — open the command palette.
//! - [`TRAY_EVENT_QUIT`] (`"quit"`) — quit the application.
//! - [`TRAY_EVENT_CLOSE_SHELL_ONLY`] (`"close-shell-only"`) — emitted only after the user confirms
//!   closing the UI window process from the memory submenu while keeping background services alive.

#[cfg(any(target_os = "macos", test))]
use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(any(target_os = "macos", test))]
use std::sync::Condvar;
use std::sync::{Arc, Mutex};
#[cfg(target_os = "macos")]
use std::thread;

use serde::{Deserialize, Serialize};

use crate::error::MacError;

/// Canonical tray event requesting the main window be shown and focused.
pub const TRAY_EVENT_SHOW: &str = "show";
/// Canonical tray event requesting the command palette be opened.
pub const TRAY_EVENT_PALETTE: &str = "palette";
/// Canonical tray event requesting application exit.
pub const TRAY_EVENT_QUIT: &str = "quit";
/// Canonical tray event requesting the UI process close while background services continue.
pub const TRAY_EVENT_CLOSE_SHELL_ONLY: &str = "close-shell-only";

/// Reserved menu item ID that expands into the live `libproc` memory usage submenu.
pub const MEMORY_MENU_ITEM_ID: &str = "mac-memory";
/// Reserved `icon_path` sentinel rendering text-only `"M 68%"` status bar output.
pub const TEXT_ONLY_ICON_SENTINEL: &str = "mpt:text";
/// Bundle identifier checked before confirming `close-shell-only` from the memory submenu.
pub const SHELL_BUNDLE_IDENTIFIER: &str = "com.mypowertools.shell";

/// One entry in the status item's `NSMenu`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrayMenuItem {
    pub id: String,
    pub label: String,
    pub is_default: bool,
    pub separator_before: bool,
}

impl TrayMenuItem {
    pub fn new(id: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            is_default: false,
            separator_before: false,
        }
    }

    pub fn default_action(mut self) -> Self {
        self.is_default = true;
        self
    }

    pub fn with_separator_before(mut self) -> Self {
        self.separator_before = true;
        self
    }
}

/// Configuration for creating and running the macOS menu bar status item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrayOptions {
    pub app_id: String,
    pub tooltip: String,
    pub icon_path: Option<String>,
    pub menu_items: Vec<TrayMenuItem>,
    pub zh_locale: bool,
    /// When `true`, `"quit"` events automatically post a main-loop stop after invoking `on_event`.
    pub stop_on_quit_event: bool,
}

impl TrayOptions {
    /// Default menu configuration exposing `show`, `palette`, `mac-memory`, and `quit`.
    pub fn default_with_events(zh_locale: bool) -> Self {
        let (show_label, palette_label, memory_label, quit_label) = if zh_locale {
            (
                "打开 MyPowerTools",
                "命令面板",
                "内存占用",
                "退出 MyPowerTools",
            )
        } else {
            (
                "Open MyPowerTools",
                "Command Palette",
                "Memory usage",
                "Quit MyPowerTools",
            )
        };
        Self {
            app_id: "MyPowerTools".to_owned(),
            tooltip: "MyPowerTools".to_owned(),
            icon_path: None,
            menu_items: vec![
                TrayMenuItem::new(TRAY_EVENT_SHOW, show_label).default_action(),
                TrayMenuItem::new(TRAY_EVENT_PALETTE, palette_label),
                TrayMenuItem::new(MEMORY_MENU_ITEM_ID, memory_label),
                TrayMenuItem::new(TRAY_EVENT_QUIT, quit_label).with_separator_before(),
            ],
            zh_locale,
            stop_on_quit_event: true,
        }
    }
}

impl Default for TrayOptions {
    fn default() -> Self {
        Self::default_with_events(detect_zh_locale())
    }
}

/// Reason returned when the tray event loop exits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayExitReason {
    /// Exited due to an explicit [`TrayHandle::request_quit`] or `"quit"` menu action.
    QuitRequested,
    /// Exited because the associated background core task completed.
    BackgroundExited,
}

/// Maps legacy menu action IDs to canonical `run_tray` event names.
///
/// Custom IDs (and `close-shell-only`) pass through unchanged.
pub fn normalize_tray_event(action_id: &str) -> String {
    match action_id {
        "show" | "open-shell" => TRAY_EVENT_SHOW.to_owned(),
        "palette" | "command-palette" | "open-palette" => TRAY_EVENT_PALETTE.to_owned(),
        "quit" | "exit" | "exit-application" => TRAY_EVENT_QUIT.to_owned(),
        other => other.to_owned(),
    }
}

/// Formats the status bar button title for text-only and ring-image modes.
pub fn format_quota_button_title(remaining_percent: Option<i32>, text_only: bool) -> String {
    match (remaining_percent, text_only) {
        (None, true) => "M —%".to_owned(),
        (Some(pct), true) => format!("M {}%", pct.clamp(0, 100)),
        (None, false) => "—%".to_owned(),
        (Some(pct), false) => format!(" {}%", pct.clamp(0, 100)),
    }
}

/// Thread-safe handle allowing background threads (e.g. Tokio core) to update or stop the tray.
#[derive(Clone)]
pub struct TrayHandle {
    state: Arc<TraySharedState>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
enum TrayPhase {
    Starting,
    Running(usize),
    Stopped,
}

#[cfg(any(target_os = "macos", test))]
type QuotaReplySlot = Arc<(Mutex<Option<Result<(), MacError>>>, Condvar)>;

#[cfg(any(target_os = "macos", test))]
struct PendingQuotaUpdate {
    remaining_percent: Option<i32>,
    tooltip: String,
    reply: QuotaReplySlot,
}

#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
struct TrayBridge {
    phase: TrayPhase,
    #[cfg(any(target_os = "macos", test))]
    pending: VecDeque<PendingQuotaUpdate>,
    #[cfg(any(target_os = "macos", test))]
    drain_scheduled: bool,
}

struct TraySharedState {
    #[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
    bridge: Mutex<TrayBridge>,
    stop_requested: AtomicBool,
    #[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
    quit_emitted: Arc<AtomicBool>,
    exit_reason: Mutex<TrayExitReason>,
}

impl Default for TraySharedState {
    fn default() -> Self {
        Self::new_with_phase(TrayPhase::Starting)
    }
}

impl TraySharedState {
    fn new_with_phase(phase: TrayPhase) -> Self {
        Self {
            bridge: Mutex::new(TrayBridge {
                phase,
                #[cfg(any(target_os = "macos", test))]
                pending: VecDeque::new(),
                #[cfg(any(target_os = "macos", test))]
                drain_scheduled: false,
            }),
            stop_requested: AtomicBool::new(false),
            quit_emitted: Arc::new(AtomicBool::new(false)),
            exit_reason: Mutex::new(TrayExitReason::QuitRequested),
        }
    }

    #[cfg(any(target_os = "macos", test))]
    fn disposed_error() -> MacError {
        MacError::Disposed("NSStatusItem is not running.".to_owned())
    }

    #[cfg(any(target_os = "macos", test))]
    fn activate_host(&self, host_ptr: usize) -> Vec<PendingQuotaUpdate> {
        let Ok(mut bridge) = self.bridge.lock() else {
            return Vec::new();
        };
        if bridge.phase == TrayPhase::Stopped {
            return bridge.pending.drain(..).collect();
        }
        bridge.phase = TrayPhase::Running(host_ptr);
        bridge.drain_scheduled = false;
        bridge.pending.drain(..).collect()
    }

    #[cfg(target_os = "macos")]
    fn running_host_ptr(&self) -> Option<usize> {
        self.bridge.lock().ok().and_then(|b| match b.phase {
            TrayPhase::Running(ptr) => Some(ptr),
            _ => None,
        })
    }

    #[cfg(target_os = "macos")]
    fn is_running(&self) -> bool {
        self.running_host_ptr().is_some()
    }

    #[cfg(any(target_os = "macos", test))]
    fn enqueue_update(
        &self,
        remaining_percent: Option<i32>,
        tooltip: String,
    ) -> Result<(QuotaReplySlot, bool), MacError> {
        if self.stop_requested.load(Ordering::Acquire) {
            return Err(Self::disposed_error());
        }
        let mut bridge = self.bridge.lock().map_err(|_| Self::disposed_error())?;
        if bridge.phase == TrayPhase::Stopped || self.stop_requested.load(Ordering::Acquire) {
            return Err(Self::disposed_error());
        }
        let reply: QuotaReplySlot = Arc::new((Mutex::new(None), Condvar::new()));
        bridge.pending.push_back(PendingQuotaUpdate {
            remaining_percent,
            tooltip,
            reply: Arc::clone(&reply),
        });
        let should_schedule =
            matches!(bridge.phase, TrayPhase::Running(_)) && !bridge.drain_scheduled;
        if should_schedule {
            bridge.drain_scheduled = true;
        }
        Ok((reply, should_schedule))
    }

    #[cfg(target_os = "macos")]
    fn take_running_batch(&self) -> Option<(usize, Vec<PendingQuotaUpdate>)> {
        let mut bridge = self.bridge.lock().ok()?;
        bridge.drain_scheduled = false;
        let TrayPhase::Running(ptr) = bridge.phase else {
            return None;
        };
        Some((ptr, bridge.pending.drain(..).collect()))
    }

    /// Transitions the tray bridge to `Stopped` and immediately wakes any background
    /// `update_quota` callers with `Err(MacError::Disposed(_))` so `worker.join()`
    /// can never deadlock waiting for the main queue.
    #[cfg(any(target_os = "macos", test))]
    fn mark_stopped(&self) {
        let cancelled: Vec<PendingQuotaUpdate> = match self.bridge.lock() {
            Ok(mut bridge) => {
                bridge.phase = TrayPhase::Stopped;
                bridge.drain_scheduled = false;
                bridge.pending.drain(..).collect()
            }
            Err(_) => Vec::new(),
        };
        for item in cancelled {
            Self::complete_reply(&item.reply, Err(Self::disposed_error()));
        }
    }

    #[cfg(any(target_os = "macos", test))]
    fn complete_reply(reply: &QuotaReplySlot, result: Result<(), MacError>) {
        let (lock, cvar) = &**reply;
        if let Ok(mut guard) = lock.lock() {
            *guard = Some(result);
            cvar.notify_all();
        }
    }

    #[cfg(any(target_os = "macos", test))]
    fn wait_for_reply(reply: &QuotaReplySlot) -> Result<(), MacError> {
        let (lock, cvar) = &**reply;
        let mut guard = lock.lock().map_err(|_| Self::disposed_error())?;
        loop {
            if let Some(res) = guard.take() {
                return res;
            }
            guard = cvar.wait(guard).map_err(|_| Self::disposed_error())?;
        }
    }

    fn record_stop_reason(&self, reason: TrayExitReason) {
        if !self.stop_requested.swap(true, Ordering::AcqRel)
            && let Ok(mut slot) = self.exit_reason.lock()
        {
            *slot = reason;
        }
    }
}

/// Dispatches a menu item event through `on_event`, deduplicating `"quit"`, containing
/// panics, and returning `true` when the run loop should stop.
#[cfg(any(target_os = "macos", test))]
pub(crate) fn dispatch_tray_action(
    raw_id: &str,
    stop_on_quit: bool,
    state: &TraySharedState,
    on_event: &(dyn Fn(String) + Send + Sync),
) -> bool {
    let canonical = normalize_tray_event(raw_id);
    let is_quit = canonical == TRAY_EVENT_QUIT;
    if is_quit {
        if !state.quit_emitted.swap(true, Ordering::AcqRel) {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                on_event(canonical);
            }));
        }
        if stop_on_quit {
            state.record_stop_reason(TrayExitReason::QuitRequested);
            return true;
        }
        return false;
    }
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        on_event(canonical);
    }));
    false
}

impl TrayHandle {
    #[cfg(target_os = "macos")]
    fn new(state: Arc<TraySharedState>) -> Self {
        Self { state }
    }

    /// Creates a detached no-op handle suitable for unit tests off macOS.
    pub fn detached() -> Self {
        Self {
            state: Arc::new(TraySharedState::new_with_phase(TrayPhase::Stopped)),
        }
    }

    /// Updates the status item quota ring/title and tooltip on the main queue.
    ///
    /// Pass `None` to show the unavailable indicator (`—%`).
    pub fn update_quota(
        &self,
        remaining_percent: Option<i32>,
        tooltip: &str,
    ) -> Result<(), MacError> {
        #[cfg(target_os = "macos")]
        {
            macos::update_quota(&self.state, remaining_percent, tooltip)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (remaining_percent, tooltip);
            Err(MacError::unsupported_platform(
                "tray",
                "NSStatusItem requires macOS.",
            ))
        }
    }

    /// Updates only the tooltip text, keeping the unavailable icon state.
    pub fn set_tooltip(&self, tooltip: &str) -> Result<(), MacError> {
        self.update_quota(None, tooltip)
    }

    /// Returns whether shutdown has been requested.
    pub fn is_stop_requested(&self) -> bool {
        self.state.stop_requested.load(Ordering::Acquire)
    }

    /// Requests the main thread `NSRunLoop` to stop cleanly.
    pub fn request_quit(&self) {
        self.request_stop_with_reason(TrayExitReason::QuitRequested);
    }

    /// Requests the main thread `NSRunLoop` to stop because the background core exited.
    pub fn request_background_exit(&self) {
        self.request_stop_with_reason(TrayExitReason::BackgroundExited);
    }

    fn request_stop_with_reason(&self, reason: TrayExitReason) {
        self.state.record_stop_reason(reason);
        #[cfg(target_os = "macos")]
        {
            macos::stop_status_application_for_state(&self.state);
        }
    }
}

/// Runs the macOS menu bar `NSStatusItem` loop on the calling (main) thread.
///
/// Emits canonical string events (`"show"`, `"palette"`, `"quit"`, and `"close-shell-only"`
/// after confirmation in the memory submenu) to `on_event`.
///
/// Must be called on the process main thread on macOS 13+. On non-macOS platforms this
/// returns [`MacError::UnsupportedPlatform`] immediately without side effects.
pub fn run_tray<F>(on_event: F) -> Result<(), MacError>
where
    F: Fn(String) + Send + Sync + 'static,
{
    run_tray_with_options(TrayOptions::default(), on_event).map(|_| ())
}

/// Runs the macOS menu bar `NSStatusItem` loop with explicit [`TrayOptions`].
pub fn run_tray_with_options<F>(
    options: TrayOptions,
    on_event: F,
) -> Result<TrayExitReason, MacError>
where
    F: Fn(String) + Send + Sync + 'static,
{
    #[cfg(target_os = "macos")]
    {
        crate::capabilities::ensure_macos_13()?;
        macos::run_tray_loop(options, Arc::new(on_event), None)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (options, on_event);
        Err(MacError::unsupported_platform(
            "tray",
            "NSStatusItem requires macOS 13.0 or newer.",
        ))
    }
}

/// Runs AppKit's `NSRunLoop` on the main thread while executing `background_core` on a
/// dedicated worker thread.
///
/// The background closure receives:
/// - a [`TrayHandle`] to update quota/tooltip or trigger shutdown, and
/// - an `Arc<AtomicBool>` cooperative stop signal set when the tray exits.
///
/// When `background_core` returns, the tray run loop is automatically stopped (parity with
/// `MacRunnerTray.RunUntilExit`). When the tray exits first, the stop flag is set and the
/// worker thread is joined before returning.
pub fn run_tray_with_background_core<F, B, R>(
    options: TrayOptions,
    on_event: F,
    background_core: B,
) -> Result<(TrayExitReason, Option<R>), MacError>
where
    F: Fn(String) + Send + Sync + 'static,
    B: FnOnce(TrayHandle, Arc<AtomicBool>) -> R + Send + 'static,
    R: Send + 'static,
{
    run_tray_with_background_core_inner(options, on_event, background_core, || {})
}

fn run_tray_with_background_core_inner<F, B, R, S>(
    options: TrayOptions,
    on_event: F,
    background_core: B,
    on_loop_exit: S,
) -> Result<(TrayExitReason, Option<R>), MacError>
where
    F: Fn(String) + Send + Sync + 'static,
    B: FnOnce(TrayHandle, Arc<AtomicBool>) -> R + Send + 'static,
    R: Send + 'static,
    S: FnOnce(),
{
    #[cfg(target_os = "macos")]
    {
        crate::capabilities::ensure_macos_13()?;
        let state = Arc::new(TraySharedState::default());
        let handle = TrayHandle::new(Arc::clone(&state));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_flag_bg = Arc::clone(&stop_flag);
        let handle_bg = handle.clone();

        let worker = thread::Builder::new()
            .name("mpt-macos-core-runtime".to_owned())
            .spawn(move || {
                let result = background_core(handle_bg.clone(), stop_flag_bg);
                handle_bg.request_background_exit();
                result
            })
            .map_err(|err| MacError::Io(format!("Failed to start core thread: {err}")))?;

        let exit_reason = macos::run_tray_loop(options, Arc::new(on_event), Some(state));
        stop_flag.store(true, Ordering::Release);
        on_loop_exit();
        let bg_result = worker.join().ok();
        Ok((exit_reason?, bg_result))
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (options, on_event, background_core, on_loop_exit);
        Err(MacError::unsupported_platform(
            "tray",
            "NSStatusItem requires macOS 13.0 or newer.",
        ))
    }
}

/// Runs AppKit's `NSRunLoop` on the main thread with a dedicated multi-threaded Tokio
/// runtime on a background thread (enabled via the `tokio-runtime` feature).
#[cfg(feature = "tokio-runtime")]
pub fn run_tray_with_tokio<F, Fut, C, R>(
    options: TrayOptions,
    on_event: F,
    core_task: C,
) -> Result<(TrayExitReason, Option<R>), MacError>
where
    F: Fn(String) + Send + Sync + 'static,
    C: FnOnce(TrayHandle, tokio::sync::watch::Receiver<bool>) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = R> + Send + 'static,
    R: Send + 'static,
{
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let shutdown_tx = Arc::new(shutdown_tx);
    let shutdown_event = Arc::clone(&shutdown_tx);
    let shutdown_exit = Arc::clone(&shutdown_tx);
    let on_event_arc = Arc::new(on_event);
    let on_event_wrap = move |event: String| {
        if event == TRAY_EVENT_QUIT {
            let _ = shutdown_event.send(true);
        }
        on_event_arc(event);
    };
    run_tray_with_background_core_inner(
        options,
        on_event_wrap,
        move |handle, stop_flag| {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .thread_name("mpt-macos-tokio")
                .enable_all()
                .build();
            let Ok(rt) = runtime else {
                return None;
            };
            let out = rt.block_on(core_task(handle, shutdown_rx));
            let _ = stop_flag;
            rt.shutdown_timeout(std::time::Duration::from_secs(3));
            Some(out)
        },
        move || {
            // Wake `stop.changed()` even when the run loop stopped via `TrayHandle::request_quit`
            // rather than a `"quit"` menu item event.
            let _ = shutdown_exit.send(true);
        },
    )
    .map(|(reason, opt)| (reason, opt.flatten()))
}

/// Spawns the detached exit helper via Launch Services so a launchd-owned tray agent can
/// initiate a clean shutdown without booting itself out mid-cleanup.
///
/// Mirrors `MacRunnerTray.RequestExit`.
pub fn request_detached_exit(application_root: &Path) -> Result<(), MacError> {
    #[cfg(target_os = "macos")]
    {
        use std::process::{Command, Stdio};

        let shell_app = application_root
            .join("Helpers")
            .join("MyPowerTools Shell.app");
        Command::new("/usr/bin/open")
            .args(["-n", "-g", "-j"])
            .arg(&shell_app)
            .args(["--args", "--exit-mac-application"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = application_root;
        Err(MacError::unsupported_platform(
            "tray.exit",
            "Detached macOS exit helper requires macOS.",
        ))
    }
}

/// Stops a running `NSApplication` loop on the main thread (posting a wake event so `run` returns).
pub fn stop_status_application() {
    #[cfg(target_os = "macos")]
    {
        macos::stop_status_application();
    }
}

fn detect_zh_locale() -> bool {
    #[cfg(target_os = "macos")]
    {
        macos::is_zh_preferred_locale()
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use std::sync::Arc;
    use std::sync::atomic::Ordering;

    use objc2::rc::Retained;
    use objc2::runtime::{AnyObject, Bool, ProtocolObject};
    use objc2::{
        AnyThread, ClassType, DefinedClass, MainThreadMarker, MainThreadOnly, define_class,
        msg_send, sel,
    };
    use objc2_app_kit::{
        NSAlert, NSAlertSecondButtonReturn, NSApplication, NSApplicationActivationPolicy,
        NSBezierPath, NSBitmapImageRep, NSColor, NSCompositingOperation, NSDeviceRGBColorSpace,
        NSEvent, NSEventModifierFlags, NSEventType, NSFont, NSFontAttributeName,
        NSFontWeightMedium, NSGraphicsContext, NSImage, NSImageInterpolation, NSLineCapStyle,
        NSMenu, NSMenuDelegate, NSMenuItem, NSRectFillUsingOperation, NSRunningApplication,
        NSStatusBar, NSStatusItem, NSVariableStatusItemLength,
    };
    use objc2_foundation::{
        NSAttributedString, NSDictionary, NSLocale, NSObject, NSObjectProtocol, NSPoint, NSRect,
        NSSize, NSString,
    };

    use super::{
        MEMORY_MENU_ITEM_ID, PendingQuotaUpdate, SHELL_BUNDLE_IDENTIFIER,
        TEXT_ONLY_ICON_SENTINEL, TrayExitReason, TrayOptions, TraySharedState,
        dispatch_tray_action, format_quota_button_title,
    };
    use crate::error::MacError;
    use crate::lifecycle::macos::MptAppDelegate;
    use crate::memory::{current_memory_snapshot, installed_app_path, memory_process_label};
    use crate::quota::quota_accent_color;

    pub fn is_zh_preferred_locale() -> bool {
        NSLocale::preferredLanguages()
            .firstObject()
            .is_some_and(|lang| lang.to_string().starts_with("zh"))
    }

    fn text(zh_locale: bool, zh: &'static str, en: &'static str) -> &'static str {
        if zh_locale { zh } else { en }
    }

    fn build_quota_image(remaining_percent: i32, tooltip: &str) -> Option<Retained<NSImage>> {
        let clamped = remaining_percent.clamp(0, 100);
        const CANVAS: isize = 64;
        // AppKit cannot draw into a non-premultiplied bitmap context.
        let rep = unsafe {
            NSBitmapImageRep::initWithBitmapDataPlanes_pixelsWide_pixelsHigh_bitsPerSample_samplesPerPixel_hasAlpha_isPlanar_colorSpaceName_bitmapFormat_bytesPerRow_bitsPerPixel(
                NSBitmapImageRep::alloc(),
                std::ptr::null_mut(),
                CANVAS,
                CANVAS,
                8,
                4,
                true,
                false,
                NSDeviceRGBColorSpace,
                objc2_app_kit::NSBitmapFormat::empty(),
                0,
                0,
            )
        }?;
        let ctx = NSGraphicsContext::graphicsContextWithBitmapImageRep(&rep)?;
        NSGraphicsContext::saveGraphicsState_class();
        NSGraphicsContext::setCurrentContext(Some(&ctx));
        ctx.setShouldAntialias(true);
        ctx.setImageInterpolation(NSImageInterpolation::High);

        NSColor::clearColor().setFill();
        let canvas_rect = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(64.0, 64.0));
        NSRectFillUsingOperation(canvas_rect, NSCompositingOperation::Copy);

        let ring_bounds = NSRect::new(NSPoint::new(6.5, 6.5), NSSize::new(51.0, 51.0));
        let track = NSBezierPath::bezierPathWithOvalInRect(ring_bounds);
        track.setLineWidth(7.0);
        track.setLineCapStyle(NSLineCapStyle::Round);
        NSColor::colorWithSRGBRed_green_blue_alpha(68.0 / 255.0, 75.0 / 255.0, 88.0 / 255.0, 0.82)
            .setStroke();
        track.stroke();

        if clamped > 0 {
            let arc = NSBezierPath::bezierPath();
            arc.setLineWidth(7.0);
            arc.setLineCapStyle(NSLineCapStyle::Round);
            arc.appendBezierPathWithArcWithCenter_radius_startAngle_endAngle_clockwise(
                NSPoint::new(32.0, 32.0),
                25.5,
                90.0,
                90.0 - (clamped as f64 * 3.6),
                true,
            );
            let (r, g, b, a) = quota_accent_color(clamped);
            NSColor::colorWithSRGBRed_green_blue_alpha(
                r as f64 / 255.0,
                g as f64 / 255.0,
                b as f64 / 255.0,
                a as f64 / 255.0,
            )
            .setStroke();
            arc.stroke();
        }

        ctx.flushGraphics();
        NSGraphicsContext::restoreGraphicsState_class();

        let size = NSSize::new(22.0, 22.0);
        rep.setSize(size);
        let image = NSImage::initWithSize(NSImage::alloc(), size);
        image.addRepresentation(&rep);
        image.setTemplate(false);
        image.setAccessibilityDescription(Some(&NSString::from_str(tooltip)));
        Some(image)
    }

    pub struct StatusItemIvars {
        status_item: Retained<NSStatusItem>,
        memory_menu: Option<Retained<NSMenu>>,
        text_only: bool,
        zh_locale: bool,
        stop_on_quit: bool,
        on_event: Arc<dyn Fn(String) + Send + Sync + 'static>,
        shared_state: Arc<TraySharedState>,
    }

    define_class!(
        #[unsafe(super(NSObject))]
        #[thread_kind = MainThreadOnly]
        #[name = "MptRustStatusItemHost"]
        #[ivars = StatusItemIvars]
        pub struct MptStatusItemHost;

        unsafe impl NSObjectProtocol for MptStatusItemHost {}

        unsafe impl NSMenuDelegate for MptStatusItemHost {
            #[unsafe(method(menuNeedsUpdate:))]
            fn menu_needs_update(&self, menu: &NSMenu) {
                let ivars = self.ivars();
                let Some(memory_menu) = &ivars.memory_menu else {
                    return;
                };
                if !std::ptr::eq(menu, &**memory_menu) {
                    return;
                }
                objc2::rc::autoreleasepool(|_| {
                    let mtm = self.mtm();
                    menu.removeAllItems();
                    let add_disabled = |label: &str| {
                        let item = unsafe {
                            menu.addItemWithTitle_action_keyEquivalent(
                                &NSString::from_str(label),
                                None,
                                &NSString::from_str(""),
                            )
                        };
                        item.setEnabled(false);
                    };

                    let Some(app_path) = installed_app_path() else {
                        add_disabled(text(
                            ivars.zh_locale,
                            "采样未完成，请重新打开菜单",
                            "Sample incomplete. Reopen this menu.",
                        ));
                        return;
                    };
                    let Some(sample) = current_memory_snapshot(&app_path) else {
                        add_disabled(text(
                            ivars.zh_locale,
                            "采样未完成，请重新打开菜单",
                            "Sample incomplete. Reopen this menu.",
                        ));
                        return;
                    };

                    let mib = 1024.0 * 1024.0;
                    add_disabled(&format!(
                        "{}    {:.1} MiB",
                        text(ivars.zh_locale, "物理内存合计", "Total footprint"),
                        sample.total as f64 / mib
                    ));
                    menu.addItem(&NSMenuItem::separatorItem(mtm));

                    let helpers_prefix = format!("{app_path}/Contents/MacOS/Helpers/");
                    let mut shell_pid: i32 = 0;
                    for row in &sample.rows {
                        let exe_name = std::path::Path::new(&row.process.executable)
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("");
                        let label = memory_process_label(exe_name, ivars.zh_locale);
                        add_disabled(&format!(
                            "{:.1} MiB    {}  ·  {}",
                            row.bytes as f64 / mib,
                            label,
                            row.process.pid
                        ));
                        if exe_name == "MyPowerTools.Shell.Avalonia"
                            && row.process.executable.starts_with(&helpers_prefix)
                        {
                            shell_pid = row.process.pid;
                        }
                    }
                    menu.addItem(&NSMenuItem::separatorItem(mtm));

                    if shell_pid != 0 {
                        let title = text(
                            ivars.zh_locale,
                            "退出界面，保留后台…",
                            "Close UI and keep services…",
                        );
                        let close_item = unsafe {
                            menu.addItemWithTitle_action_keyEquivalent(
                                &NSString::from_str(title),
                                Some(sel!(confirmCloseUI:)),
                                &NSString::from_str(""),
                            )
                        };
                        let pid_num = objc2_foundation::NSNumber::new_i32(shell_pid);
                        let pid_obj: &AnyObject = (&*pid_num).as_ref();
                        let self_obj: &AnyObject = self.as_ref();
                        unsafe {
                            close_item.setTarget(Some(self_obj));
                            close_item.setRepresentedObject(Some(pid_obj));
                        }
                        close_item.setEnabled(true);
                    } else {
                        add_disabled(text(
                            ivars.zh_locale,
                            "界面进程已退出",
                            "Window process is closed",
                        ));
                    }
                });
            }
        }

        impl MptStatusItemHost {
            #[unsafe(method(invokeMenuItem:))]
            fn invoke_menu_item(&self, sender: &NSMenuItem) {
                let Some(obj) = sender.representedObject() else {
                    return;
                };
                let is_str: Bool = unsafe { msg_send![&*obj, isKindOfClass: NSString::class()] };
                if !is_str.as_bool() {
                    return;
                }
                let ptr: *const NSString = (&*obj as *const AnyObject).cast();
                // SAFETY: Verified `isKindOfClass:[NSString class]` above.
                let raw_id = unsafe { (*ptr).to_string() };
                let ivars = self.ivars();
                if dispatch_tray_action(
                    &raw_id,
                    ivars.stop_on_quit,
                    &ivars.shared_state,
                    &*ivars.on_event,
                ) {
                    stop_status_application_for_state(&ivars.shared_state);
                }
            }

            #[unsafe(method(confirmCloseUI:))]
            fn confirm_close_ui(&self, sender: &NSMenuItem) {
                let Some(obj) = sender.representedObject() else {
                    return;
                };
                let is_num: Bool =
                    unsafe { msg_send![&*obj, isKindOfClass: objc2_foundation::NSNumber::class()] };
                if !is_num.as_bool() {
                    return;
                }
                let pid: i32 = unsafe { msg_send![&*obj, intValue] };
                if pid <= 0 {
                    return;
                }
                let Some(shell) = NSRunningApplication::runningApplicationWithProcessIdentifier(pid) else {
                    return;
                };
                if shell.isTerminated() {
                    return;
                }
                let is_mpt_shell = shell
                    .bundleIdentifier()
                    .is_some_and(|id| id.to_string() == SHELL_BUNDLE_IDENTIFIER);
                if !is_mpt_shell {
                    return;
                }

                let mtm = self.mtm();
                let zh = self.ivars().zh_locale;
                let alert = NSAlert::new(mtm);
                alert.setMessageText(&NSString::from_str(text(
                    zh,
                    "退出 MyPowerTools 界面？",
                    "Close the MyPowerTools window process?",
                )));
                alert.setInformativeText(&NSString::from_str(text(
                    zh,
                    "未保存的输入将丢失。后台任务、菜单栏和快捷键继续运行。再次打开会加载新窗口。",
                    "Unsaved input will be lost. Background tasks, the menu bar and shortcuts stay active. Reopening starts a fresh window.",
                )));
                alert.addButtonWithTitle(&NSString::from_str(text(zh, "取消", "Cancel")));
                alert.addButtonWithTitle(&NSString::from_str(text(zh, "退出界面", "Close UI")));

                if alert.runModal() == NSAlertSecondButtonReturn && !shell.isTerminated() {
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        (self.ivars().on_event)(super::TRAY_EVENT_CLOSE_SHELL_ONLY.to_owned());
                    }));
                }
            }
        }
    );

    impl MptStatusItemHost {
        fn new(
            mtm: MainThreadMarker,
            options: &TrayOptions,
            on_event: Arc<dyn Fn(String) + Send + Sync + 'static>,
            shared_state: Arc<TraySharedState>,
        ) -> Result<Retained<Self>, MacError> {
            let status_bar = NSStatusBar::systemStatusBar();
            let status_item = status_bar.statusItemWithLength(NSVariableStatusItemLength);
            let text_only = options.icon_path.as_deref() == Some(TEXT_ONLY_ICON_SENTINEL);

            if let Some(button) = status_item.button(mtm) {
                let loading_tip = format!("{}\nCodex quota: loading…", options.tooltip);
                button.setToolTip(Some(&NSString::from_str(&loading_tip)));
                if text_only {
                    button.setTitle(&NSString::from_str(&format_quota_button_title(None, true)));
                } else {
                    button.setTitle(&NSString::from_str(&format_quota_button_title(None, false)));
                    let font = NSFont::monospacedDigitSystemFontOfSize_weight(13.0, unsafe {
                        NSFontWeightMedium
                    });
                    button.setFont(Some(&font));

                    let custom_image = options
                        .icon_path
                        .as_deref()
                        .filter(|p| !p.is_empty())
                        .and_then(|p| {
                            NSImage::initWithContentsOfFile(
                                NSImage::alloc(),
                                &NSString::from_str(p),
                            )
                        });
                    let image = custom_image.or_else(|| {
                        NSImage::imageWithSystemSymbolName_accessibilityDescription(
                            &NSString::from_str("bolt.circle"),
                            Some(&NSString::from_str(&options.tooltip)),
                        )
                    });
                    if let Some(img) = image {
                        img.setTemplate(true);
                        button.setImage(Some(&img));
                    } else {
                        button.setTitle(&NSString::from_str("M"));
                    }
                }
            }

            let menu =
                NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str(&options.tooltip));
            menu.setAutoenablesItems(false);
            let mut memory_menu: Option<Retained<NSMenu>> = None;

            for def in &options.menu_items {
                if def.separator_before && menu.numberOfItems() > 0 {
                    menu.addItem(&NSMenuItem::separatorItem(mtm));
                }
                if def.id == MEMORY_MENU_ITEM_ID {
                    let title = text(options.zh_locale, "内存占用", "Memory usage");
                    let usage_item = unsafe {
                        menu.addItemWithTitle_action_keyEquivalent(
                            &NSString::from_str(title),
                            None,
                            &NSString::from_str(""),
                        )
                    };
                    let sub = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str(title));
                    sub.setAutoenablesItems(false);
                    let placeholder = unsafe {
                        sub.addItemWithTitle_action_keyEquivalent(
                            &NSString::from_str(text(options.zh_locale, "正在读取…", "Reading…")),
                            None,
                            &NSString::from_str(""),
                        )
                    };
                    placeholder.setEnabled(false);
                    usage_item.setSubmenu(Some(&sub));
                    usage_item.setEnabled(true);
                    memory_menu = Some(sub);
                    continue;
                }
                let item = unsafe {
                    NSMenuItem::initWithTitle_action_keyEquivalent(
                        NSMenuItem::alloc(mtm),
                        &NSString::from_str(&def.label),
                        Some(sel!(invokeMenuItem:)),
                        &NSString::from_str(""),
                    )
                };
                let id_ns = NSString::from_str(&def.id);
                let id_obj: &AnyObject = (&*id_ns).as_ref();
                unsafe {
                    item.setRepresentedObject(Some(id_obj));
                }
                item.setEnabled(true);
                if def.is_default {
                    let bold_font = NSFont::boldSystemFontOfSize(NSFont::systemFontSize());
                    let key = unsafe { NSFontAttributeName };
                    let font_obj: &AnyObject = (&*bold_font).as_ref();
                    let attrs =
                        NSDictionary::<NSString, AnyObject>::from_slices(&[key], &[font_obj]);
                    let attr_title: Retained<NSAttributedString> = unsafe {
                        msg_send![
                            NSAttributedString::alloc(),
                            initWithString: &*NSString::from_str(&def.label),
                            attributes: &*attrs
                        ]
                    };
                    item.setAttributedTitle(Some(&attr_title));
                }
                menu.addItem(&item);
            }

            let this = Self::alloc(mtm).set_ivars(StatusItemIvars {
                status_item,
                memory_menu,
                text_only,
                zh_locale: options.zh_locale,
                stop_on_quit: options.stop_on_quit_event,
                on_event,
                shared_state,
            });
            let host: Retained<Self> = unsafe { msg_send![super(this), init] };

            // Wire delegates and menu item targets now that `host` is initialized.
            if let Some(sub) = &host.ivars().memory_menu {
                sub.setDelegate(Some(ProtocolObject::from_ref(&*host)));
            }
            let count = menu.numberOfItems();
            for idx in 0..count {
                if let Some(item) = menu.itemAtIndex(idx)
                    && item.submenu().is_none()
                    && !item.isSeparatorItem()
                {
                    let host_obj: &AnyObject = (&*host).as_ref();
                    unsafe {
                        item.setTarget(Some(host_obj));
                    }
                }
            }
            host.ivars().status_item.setMenu(Some(&menu));
            Ok(host)
        }

        fn update_quota(&self, remaining_percent: Option<i32>, tooltip: &str) -> bool {
            let mtm = self.mtm();
            let ivars = self.ivars();
            let Some(button) = ivars.status_item.button(mtm) else {
                return false;
            };
            button.setToolTip(Some(&NSString::from_str(tooltip)));
            if ivars.text_only {
                button.setTitle(&NSString::from_str(&format_quota_button_title(
                    remaining_percent,
                    true,
                )));
                return true;
            }
            let Some(pct) = remaining_percent else {
                button.setTitle(&NSString::from_str(&format_quota_button_title(None, false)));
                let fallback = NSImage::imageWithSystemSymbolName_accessibilityDescription(
                    &NSString::from_str("questionmark.circle"),
                    Some(&NSString::from_str(tooltip)),
                );
                button.setImage(fallback.as_deref());
                return true;
            };
            let Some(image) = build_quota_image(pct, tooltip) else {
                return false;
            };
            button.setTitle(&NSString::from_str(&format_quota_button_title(
                Some(pct),
                false,
            )));
            button.setImage(Some(&image));
            true
        }

        fn shutdown(&self) {
            if let Some(sub) = &self.ivars().memory_menu {
                sub.setDelegate(None);
                sub.removeAllItems();
            }
            self.ivars().status_item.setMenu(None);
            NSStatusBar::systemStatusBar().removeStatusItem(&self.ivars().status_item);
        }
    }

    fn apply_quota_update(
        host_ptr: usize,
        remaining_percent: Option<i32>,
        tooltip: &str,
    ) -> Result<(), MacError> {
        // SAFETY: Called only on the main thread while `TrayPhase::Running(host_ptr)` holds a
        // live `MptStatusItemHost` owned by `run_tray_loop`'s stack frame.
        let host = unsafe { &*(host_ptr as *const MptStatusItemHost) };
        if host.update_quota(remaining_percent, tooltip) {
            Ok(())
        } else {
            Err(MacError::native(
                "NSStatusItem",
                "Failed to update status item quota rendering.",
            ))
        }
    }

    fn drain_quota_batch(host_ptr: usize, batch: Vec<PendingQuotaUpdate>) {
        for item in batch {
            let result = apply_quota_update(host_ptr, item.remaining_percent, &item.tooltip);
            TraySharedState::complete_reply(&item.reply, result);
        }
    }

    pub fn update_quota(
        state: &Arc<TraySharedState>,
        remaining_percent: Option<i32>,
        tooltip: &str,
    ) -> Result<(), MacError> {
        if MainThreadMarker::new().is_some() {
            let Some(host_ptr) = state.running_host_ptr() else {
                return Err(TraySharedState::disposed_error());
            };
            return apply_quota_update(host_ptr, remaining_percent, tooltip);
        }

        // Enqueue asynchronously instead of `exec_sync` so `run_tray_loop` exiting into
        // `worker.join()` can never deadlock with a background quota update.
        let (reply, should_schedule) = state.enqueue_update(remaining_percent, tooltip.to_owned())?;
        if should_schedule {
            let state_clone = Arc::clone(state);
            dispatch2::DispatchQueue::main().exec_async(move || {
                let Some((host_ptr, batch)) = state_clone.take_running_batch() else {
                    return;
                };
                drain_quota_batch(host_ptr, batch);
            });
        }
        TraySharedState::wait_for_reply(&reply)
    }

    fn stop_now_on_main(mtm: MainThreadMarker) {
        let app = NSApplication::sharedApplication(mtm);
        app.stop(None);
        // `stop:` alone does not wake a run loop blocked waiting for the next NSEvent.
        let wake = NSEvent::otherEventWithType_location_modifierFlags_timestamp_windowNumber_context_subtype_data1_data2(
            NSEventType::ApplicationDefined,
            NSPoint::new(0.0, 0.0),
            NSEventModifierFlags::empty(),
            0.0,
            0,
            None,
            0,
            0,
            0,
        );
        if let Some(ev) = wake {
            app.postEvent_atStart(&ev, true);
        }
    }

    pub fn stop_status_application_for_state(state: &Arc<TraySharedState>) {
        if let Some(mtm) = MainThreadMarker::new() {
            if state.is_running() {
                stop_now_on_main(mtm);
            }
            return;
        }
        let state_clone = Arc::clone(state);
        dispatch2::DispatchQueue::main().exec_async(move || {
            if state_clone.is_running()
                && let Some(mtm) = MainThreadMarker::new()
            {
                stop_now_on_main(mtm);
            }
        });
    }

    pub fn stop_status_application() {
        if let Some(mtm) = MainThreadMarker::new() {
            stop_now_on_main(mtm);
        } else {
            dispatch2::DispatchQueue::main().exec_async(|| {
                if let Some(mtm) = MainThreadMarker::new() {
                    stop_now_on_main(mtm);
                }
            });
        }
    }

    struct HostSlotGuard {
        state: Arc<TraySharedState>,
        host: Retained<MptStatusItemHost>,
        app: Retained<NSApplication>,
    }

    impl Drop for HostSlotGuard {
        fn drop(&mut self) {
            self.state.mark_stopped();
            self.host.shutdown();
            self.app.setDelegate(None);
        }
    }

    pub fn run_tray_loop(
        options: TrayOptions,
        on_event: Arc<dyn Fn(String) + Send + Sync + 'static>,
        existing_state: Option<Arc<TraySharedState>>,
    ) -> Result<TrayExitReason, MacError> {
        let mtm = MainThreadMarker::new().ok_or_else(|| {
            MacError::native(
                "NSApplication",
                "run_tray must be invoked on the process main thread on macOS.",
            )
        })?;
        let state = existing_state.unwrap_or_else(|| Arc::new(TraySharedState::default()));

        let run_result: Result<(), MacError> = objc2::rc::autoreleasepool(|_| {
            let app = NSApplication::sharedApplication(mtm);
            app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);

            let quit_state = Arc::clone(&state);
            let stop_on_quit = options.stop_on_quit_event;
            let delegate = MptAppDelegate::new_with_quit_hook(
                mtm,
                Arc::clone(&on_event),
                Arc::new(move || {
                    if stop_on_quit {
                        quit_state.record_stop_reason(TrayExitReason::QuitRequested);
                        stop_status_application_for_state(&quit_state);
                    }
                }),
                Arc::clone(&state.quit_emitted),
            );
            app.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));

            let host = match MptStatusItemHost::new(mtm, &options, on_event, Arc::clone(&state)) {
                Ok(host) => host,
                Err(err) => {
                    state.mark_stopped();
                    app.setDelegate(None);
                    return Err(err);
                }
            };
            let host_ptr = (&*host as *const MptStatusItemHost) as usize;
            let guard = HostSlotGuard {
                state: Arc::clone(&state),
                host,
                app,
            };

            let initial_batch = guard.state.activate_host(host_ptr);
            if !initial_batch.is_empty() {
                drain_quota_batch(host_ptr, initial_batch);
            }
            if guard.state.stop_requested.load(Ordering::Acquire) {
                stop_now_on_main(mtm);
            }
            guard.app.run();
            drop(guard);
            Ok(())
        });
        run_result?;

        let reason = state
            .exit_reason
            .lock()
            .map(|r| *r)
            .unwrap_or(TrayExitReason::QuitRequested);
        Ok(reason)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_legacy_and_canonical_tray_events() {
        assert_eq!(normalize_tray_event("show"), TRAY_EVENT_SHOW);
        assert_eq!(normalize_tray_event("open-shell"), TRAY_EVENT_SHOW);
        assert_eq!(normalize_tray_event("palette"), TRAY_EVENT_PALETTE);
        assert_eq!(normalize_tray_event("command-palette"), TRAY_EVENT_PALETTE);
        assert_eq!(normalize_tray_event("quit"), TRAY_EVENT_QUIT);
        assert_eq!(normalize_tray_event("exit-application"), TRAY_EVENT_QUIT);
        assert_eq!(
            normalize_tray_event("close-shell-only"),
            TRAY_EVENT_CLOSE_SHELL_ONLY
        );
        assert_eq!(normalize_tray_event("custom.tool"), "custom.tool");
    }

    #[test]
    fn default_options_include_required_events_and_quota_titles() {
        let opts = TrayOptions::default_with_events(false);
        let ids: Vec<&str> = opts.menu_items.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(ids, vec!["show", "palette", "mac-memory", "quit"]);
        assert!(opts.menu_items[0].is_default);
        assert!(opts.menu_items[3].separator_before);

        assert_eq!(format_quota_button_title(None, true), "M —%");
        assert_eq!(format_quota_button_title(Some(68), true), "M 68%");
        assert_eq!(format_quota_button_title(None, false), "—%");
        assert_eq!(format_quota_button_title(Some(140), false), " 100%");
        assert_eq!(format_quota_button_title(Some(-5), false), " 0%");
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn run_tray_and_handle_return_unsupported_off_macos() {
        let err = run_tray(|_| {}).unwrap_err();
        assert_eq!(err.state_code(), "unsupported");

        let handle = TrayHandle::detached();
        assert_eq!(
            handle
                .update_quota(Some(50), "tip")
                .unwrap_err()
                .state_code(),
            "unsupported"
        );
        assert!(!handle.is_stop_requested());
        handle.request_quit();
        assert!(handle.is_stop_requested());

        assert_eq!(
            request_detached_exit(Path::new("/Applications/MyPowerTools.app"))
                .unwrap_err()
                .state_code(),
            "unsupported"
        );
    }

    #[test]
    fn bridge_lifecycle_drains_startup_updates_and_cancels_on_stop_without_deadlock() {
        let state = Arc::new(TraySharedState::default());

        // Enqueue while `Starting`: must not request scheduling until host activates.
        let (early_reply, early_schedule) = state
            .enqueue_update(Some(72), "Codex 72%".into())
            .unwrap();
        assert!(!early_schedule);

        let initial_batch = state.activate_host(0x1234);
        assert_eq!(initial_batch.len(), 1);
        assert_eq!(initial_batch[0].remaining_percent, Some(72));
        TraySharedState::complete_reply(&initial_batch[0].reply, Ok(()));
        assert!(TraySharedState::wait_for_reply(&early_reply).is_ok());

        // Background update queued while `Running` wakes immediately with Disposed when stopped.
        let state_bg = Arc::clone(&state);
        let (queued_tx, queued_rx) = std::sync::mpsc::sync_channel(1);
        let worker = std::thread::spawn(move || {
            let (reply, should_schedule) = state_bg
                .enqueue_update(None, "Codex unavailable".into())
                .unwrap();
            assert!(should_schedule);
            let _ = queued_tx.send(());
            TraySharedState::wait_for_reply(&reply)
        });
        queued_rx.recv().unwrap();
        state.mark_stopped();
        let bg_err = worker.join().unwrap().unwrap_err();
        assert_eq!(bg_err.state_code(), "disposed");

        // Subsequent updates fail immediately while Stopped.
        assert_eq!(
            state
                .enqueue_update(Some(50), "late".into())
                .err()
                .unwrap()
                .state_code(),
            "disposed"
        );
    }

    #[test]
    fn action_dispatch_deduplicates_quit_respects_stop_flag_and_contains_panics() {
        let state = TraySharedState::default();
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_cb = Arc::clone(&seen);
        let on_event = move |ev: String| seen_cb.lock().unwrap().push(ev);

        assert!(!dispatch_tray_action("open-shell", true, &state, &on_event));
        assert!(!dispatch_tray_action(
            "command-palette",
            true,
            &state,
            &on_event
        ));
        assert!(!dispatch_tray_action(
            "exit-application",
            false,
            &state,
            &on_event
        ));
        assert!(!state.stop_requested.load(Ordering::Acquire));
        assert!(dispatch_tray_action("quit", true, &state, &on_event));
        assert!(state.stop_requested.load(Ordering::Acquire));
        assert_eq!(*seen.lock().unwrap(), vec!["show", "palette", "quit"]);

        let panic_state = TraySharedState::default();
        assert!(!dispatch_tray_action(
            "show",
            true,
            &panic_state,
            &|_| panic!("cb boom")
        ));
        assert!(dispatch_tray_action(
            "quit",
            true,
            &panic_state,
            &|_| panic!("quit boom")
        ));
        assert!(panic_state.stop_requested.load(Ordering::Acquire));
    }
}
