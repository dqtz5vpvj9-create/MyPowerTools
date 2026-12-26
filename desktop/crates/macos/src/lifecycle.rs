//! Application and window close / hide / reopen / terminate lifecycle handling.
//!
//! Covers:
//! - Dock / Finder reopen (`applicationShouldHandleReopen:hasVisibleWindows:`)
//! - Close-to-hide (default, preserves pages & drafts) vs opt-in exit-UI-only policy
//! - `NSApplicationDidHideNotification` / `NSApplicationDidUnhideNotification` observation
//!   (direct port of `mpt_observe_app_hidden` / `mpt_stop_observing_app_hidden`)
//! - Process name & application icon helpers (`mpt_set_process_name`, `mpt_set_application_icon`)

use std::sync::Arc;
#[cfg(any(target_os = "macos", test))]
use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};

/// Four-character codes of quit Apple Event reasons indicating a macOS session end
/// (logout, restart, shut down, quit all). Cancelling these causes macOS to report that
/// the application interrupted logout.
#[cfg(any(target_os = "macos", test))]
const SESSION_END_QUIT_REASONS: [u32; 7] = [
    u32::from_be_bytes(*b"logo"),
    u32::from_be_bytes(*b"rlgo"),
    u32::from_be_bytes(*b"rrst"),
    u32::from_be_bytes(*b"rest"),
    u32::from_be_bytes(*b"rsdn"),
    u32::from_be_bytes(*b"shut"),
    u32::from_be_bytes(*b"quia"),
];

/// Decision returned when `applicationShouldTerminate:` runs.
#[cfg(any(target_os = "macos", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TerminateDecision {
    /// Logout/restart/shutdown: allow AppKit to terminate immediately.
    TerminateNow,
    /// Manual quit (Cmd+Q / Dock Quit): cancel AppKit's abrupt exit and drive graceful Rust shutdown.
    CancelAndQuit,
}

/// Returns whether a `kAEQuitReason` four-char code corresponds to a system session end.
#[cfg(any(target_os = "macos", test))]
pub(crate) const fn is_session_end_quit_reason(code: u32) -> bool {
    let mut i = 0;
    while i < SESSION_END_QUIT_REASONS.len() {
        if SESSION_END_QUIT_REASONS[i] == code {
            return true;
        }
        i += 1;
    }
    false
}

/// Decides how `applicationShouldTerminate:` should reply based on whether the quit
/// originated from a macOS session-end Apple event.
#[cfg(any(target_os = "macos", test))]
pub(crate) const fn decide_application_terminate(is_session_end: bool) -> TerminateDecision {
    if is_session_end {
        TerminateDecision::TerminateNow
    } else {
        TerminateDecision::CancelAndQuit
    }
}

/// Emits `"quit"` at most once (guarded by `quit_emitted`), containing panics so
/// Objective-C delegate boundaries are never unwound across.
#[cfg(any(target_os = "macos", test))]
pub(crate) fn emit_quit_once(
    quit_emitted: &AtomicBool,
    on_event: &(dyn Fn(String) + Send + Sync),
    on_manual_quit: Option<&(dyn Fn() + Send + Sync)>,
) {
    if !quit_emitted.swap(true, Ordering::AcqRel) {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            on_event("quit".to_owned());
        }));
    }
    if let Some(hook) = on_manual_quit {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(hook));
    }
}

/// Action taken when the user closes the main window on macOS.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum CloseBehavior {
    /// Hide the window (`orderOut:`), keeping pages, bindings, and drafts alive (default).
    #[default]
    HideWindow,
    /// Opt-in mode ("关闭窗口时退出界面进程"): close only the UI process while background
    /// services, menu bar item, and global hotkeys stay active.
    ExitUiProcess,
}

/// Lifecycle events emitted by AppKit or the menu bar status item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LifecycleEvent {
    WindowCloseRequested,
    WindowDidHide,
    WindowDidUnhide,
    WindowDidMiniaturize,
    WindowDidDeminiaturize,
    ApplicationDidHide,
    ApplicationDidUnhide,
    ApplicationShouldReopen { has_visible_windows: bool },
    ApplicationShouldTerminate,
    ApplicationWillTerminate,
    TrayEvent(String),
}

/// Directive returned by [`WindowLifecycleState::handle_event`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LifecycleAction {
    None,
    HideWindow,
    ShowAndFocusWindow,
    OpenPalette,
    ExitUiOnly,
    TerminateApplication,
    VisibilityChanged { hidden: bool },
}

/// Pure, deterministic state machine coordinating window and application visibility.
#[derive(Debug, Clone)]
pub struct WindowLifecycleState {
    close_behavior: CloseBehavior,
    window_hidden: bool,
    window_minimized: bool,
    app_hidden: bool,
    terminating: bool,
}

impl WindowLifecycleState {
    pub fn new(close_behavior: CloseBehavior) -> Self {
        Self {
            close_behavior,
            window_hidden: false,
            window_minimized: false,
            app_hidden: false,
            terminating: false,
        }
    }

    pub fn close_behavior(&self) -> CloseBehavior {
        self.close_behavior
    }

    pub fn set_close_behavior(&mut self, behavior: CloseBehavior) {
        self.close_behavior = behavior;
    }

    pub fn is_effectively_hidden(&self) -> bool {
        self.app_hidden || self.window_hidden || self.window_minimized
    }

    pub fn is_terminating(&self) -> bool {
        self.terminating
    }

    pub fn handle_event(&mut self, event: LifecycleEvent) -> LifecycleAction {
        let was_hidden = self.is_effectively_hidden();
        match event {
            LifecycleEvent::WindowCloseRequested => match self.close_behavior {
                CloseBehavior::HideWindow => {
                    self.window_hidden = true;
                    LifecycleAction::HideWindow
                }
                CloseBehavior::ExitUiProcess => {
                    self.terminating = true;
                    LifecycleAction::ExitUiOnly
                }
            },
            LifecycleEvent::WindowDidHide => {
                self.window_hidden = true;
                self.visibility_transition(was_hidden)
            }
            LifecycleEvent::WindowDidUnhide => {
                self.window_hidden = false;
                self.visibility_transition(was_hidden)
            }
            LifecycleEvent::WindowDidMiniaturize => {
                self.window_minimized = true;
                self.visibility_transition(was_hidden)
            }
            LifecycleEvent::WindowDidDeminiaturize => {
                self.window_minimized = false;
                self.visibility_transition(was_hidden)
            }
            LifecycleEvent::ApplicationDidHide => {
                self.app_hidden = true;
                self.visibility_transition(was_hidden)
            }
            LifecycleEvent::ApplicationDidUnhide => {
                self.app_hidden = false;
                self.visibility_transition(was_hidden)
            }
            LifecycleEvent::ApplicationShouldReopen {
                has_visible_windows,
            } => {
                if !has_visible_windows || self.is_effectively_hidden() {
                    self.app_hidden = false;
                    self.window_hidden = false;
                    self.window_minimized = false;
                    LifecycleAction::ShowAndFocusWindow
                } else {
                    LifecycleAction::ShowAndFocusWindow
                }
            }
            LifecycleEvent::ApplicationShouldTerminate
            | LifecycleEvent::ApplicationWillTerminate => {
                self.terminating = true;
                LifecycleAction::TerminateApplication
            }
            LifecycleEvent::TrayEvent(event_id) => match event_id.as_str() {
                "show" | "open-shell" => {
                    self.app_hidden = false;
                    self.window_hidden = false;
                    self.window_minimized = false;
                    LifecycleAction::ShowAndFocusWindow
                }
                "palette" | "command-palette" | "open-palette" => LifecycleAction::OpenPalette,
                "close-shell-only" => {
                    self.terminating = true;
                    LifecycleAction::ExitUiOnly
                }
                "quit" | "exit" | "exit-application" => {
                    self.terminating = true;
                    LifecycleAction::TerminateApplication
                }
                _ => LifecycleAction::None,
            },
        }
    }

    fn visibility_transition(&self, was_hidden: bool) -> LifecycleAction {
        let now_hidden = self.is_effectively_hidden();
        if now_hidden != was_hidden {
            LifecycleAction::VisibilityChanged { hidden: now_hidden }
        } else {
            LifecycleAction::None
        }
    }
}

/// Callback invoked whenever `NSApp.isHidden` changes (`true` = hidden, `false` = visible).
pub type AppHiddenCallback = Arc<dyn Fn(bool) + Send + Sync + 'static>;

/// Guard keeping `NSApplicationDidHideNotification` / `DidUnhideNotification` observers alive.
///
/// Unregisters observers automatically on drop.
pub struct AppHiddenObserver {
    #[cfg(target_os = "macos")]
    inner: macos::ObserverHandle,
}

impl AppHiddenObserver {
    /// Registers hide/unhide observers on the main thread and emits the initial state immediately.
    ///
    /// Returns `None` off macOS or when invoked off the main thread / without `NSApp`.
    pub fn start(on_change: AppHiddenCallback) -> Option<Self> {
        #[cfg(target_os = "macos")]
        {
            macos::ObserverHandle::start(on_change).map(|inner| Self { inner })
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = on_change;
            None
        }
    }
}

impl Drop for AppHiddenObserver {
    fn drop(&mut self) {
        #[cfg(target_os = "macos")]
        self.inner.stop();
    }
}

/// Sets the process name and updates the first menu-bar application item title on macOS.
pub fn set_process_name(name: &str) {
    #[cfg(target_os = "macos")]
    {
        macos::set_process_name(name);
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = name;
    }
}

/// Sets the Dock / application icon image from a file path on macOS. Returns `true` on success.
pub fn set_application_icon(icon_path: &str) -> bool {
    #[cfg(target_os = "macos")]
    {
        macos::set_application_icon(icon_path)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = icon_path;
        false
    }
}

/// Activates the application, bringing it to the foreground on macOS.
pub fn activate_application() {
    #[cfg(target_os = "macos")]
    {
        macos::activate_application();
    }
}

/// Hides the application (equivalent to `⌘H`) on macOS.
pub fn hide_application() {
    #[cfg(target_os = "macos")]
    {
        macos::hide_application();
    }
}

/// Unhides the application on macOS.
pub fn unhide_application() {
    #[cfg(target_os = "macos")]
    {
        macos::unhide_application();
    }
}

#[cfg(target_os = "macos")]
pub(crate) mod macos {
    use std::ptr::NonNull;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use block2::RcBlock;
    use objc2::rc::Retained;
    use objc2::runtime::{AnyClass, AnyObject, Bool, ProtocolObject};
    use objc2::{
        AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel,
    };
    use objc2_app_kit::{
        NSApplication, NSApplicationDelegate, NSApplicationDidHideNotification,
        NSApplicationDidUnhideNotification, NSApplicationTerminateReply, NSImage, NSWindow,
        NSWindowDelegate,
    };
    use objc2_foundation::{
        NSNotification, NSNotificationCenter, NSObject, NSObjectProtocol, NSProcessInfo, NSString,
    };

    use super::{
        AppHiddenCallback, CloseBehavior, TerminateDecision, decide_application_terminate,
        emit_quit_once, is_session_end_quit_reason,
    };

    const CORE_EVENT_CLASS: u32 = u32::from_be_bytes(*b"aevt");
    const QUIT_APPLICATION: u32 = u32::from_be_bytes(*b"quit");
    const QUIT_REASON: u32 = u32::from_be_bytes(*b"why?");

    /// Reads the `kAEQuitReason` four-char code from the current quit Apple Event, if any.
    /// Returns `None` for Cmd+Q, the Quit menu item, and Dock quits without a session-end reason.
    fn current_quit_apple_event_reason() -> Option<u32> {
        let manager_cls = AnyClass::get(c"NSAppleEventManager")?;
        // SAFETY: AppKit invokes `applicationShouldTerminate:` on the main thread; every
        // returned object is null-checked before messaging and used only during this call.
        unsafe {
            let manager: *mut AnyObject = msg_send![manager_cls, sharedAppleEventManager];
            let event: *mut AnyObject = msg_send![manager.as_ref()?, currentAppleEvent];
            let event = event.as_ref()?;
            let class: u32 = msg_send![event, eventClass];
            let id: u32 = msg_send![event, eventID];
            if class != CORE_EVENT_CLASS || id != QUIT_APPLICATION {
                return None;
            }
            let mut reason: *mut AnyObject =
                msg_send![event, attributeDescriptorForKeyword: QUIT_REASON];
            if reason.is_null() {
                reason = msg_send![event, paramDescriptorForKeyword: QUIT_REASON];
            }
            let reason = reason.as_ref()?;
            let code: u32 = msg_send![reason, typeCodeValue];
            let code = if code == 0 {
                msg_send![reason, enumCodeValue]
            } else {
                code
            };
            (code != 0).then_some(code)
        }
    }

    pub struct ObserverHandle {
        tokens: Vec<Retained<ProtocolObject<dyn NSObjectProtocol>>>,
    }

    impl ObserverHandle {
        pub fn start(on_change: AppHiddenCallback) -> Option<Self> {
            let mtm = MainThreadMarker::new()?;
            let app = NSApplication::sharedApplication(mtm);
            let center = NSNotificationCenter::defaultCenter();

            let hide_cb = Arc::clone(&on_change);
            let hide_block = RcBlock::new(move |_notif: NonNull<NSNotification>| {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    hide_cb(true);
                }));
            });
            let show_cb = Arc::clone(&on_change);
            let show_block = RcBlock::new(move |_notif: NonNull<NSNotification>| {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    show_cb(false);
                }));
            });

            let hide_name = unsafe { NSApplicationDidHideNotification };
            let show_name = unsafe { NSApplicationDidUnhideNotification };
            let app_obj: &AnyObject = app.as_ref();

            let on_hide = unsafe {
                center.addObserverForName_object_queue_usingBlock(
                    Some(hide_name),
                    Some(app_obj),
                    None,
                    &hide_block,
                )
            };
            let on_show = unsafe {
                center.addObserverForName_object_queue_usingBlock(
                    Some(show_name),
                    Some(app_obj),
                    None,
                    &show_block,
                )
            };

            let initial_hidden = app.isHidden();
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                on_change(initial_hidden);
            }));
            Some(Self {
                tokens: vec![on_hide, on_show],
            })
        }

        pub fn stop(&mut self) {
            if self.tokens.is_empty() {
                return;
            }
            let center = NSNotificationCenter::defaultCenter();
            for token in self.tokens.drain(..) {
                let obj: &AnyObject = token.as_ref();
                unsafe {
                    center.removeObserver(obj);
                }
            }
        }
    }

    pub struct AppDelegateIvars {
        on_event: Arc<dyn Fn(String) + Send + Sync + 'static>,
        on_manual_quit: Arc<dyn Fn() + Send + Sync + 'static>,
        quit_emitted: Arc<AtomicBool>,
    }

    define_class!(
        #[unsafe(super(NSObject))]
        #[thread_kind = MainThreadOnly]
        #[name = "MptRustAppDelegate"]
        #[ivars = AppDelegateIvars]
        pub struct MptAppDelegate;

        unsafe impl NSObjectProtocol for MptAppDelegate {}

        unsafe impl NSApplicationDelegate for MptAppDelegate {
            #[unsafe(method(applicationShouldHandleReopen:hasVisibleWindows:))]
            fn should_handle_reopen(
                &self,
                _sender: &NSApplication,
                _has_visible_windows: bool,
            ) -> bool {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    (self.ivars().on_event)("show".to_owned());
                }));
                true
            }

            #[unsafe(method(applicationShouldTerminate:))]
            fn should_terminate(&self, _sender: &NSApplication) -> NSApplicationTerminateReply {
                let ivars = self.ivars();
                let is_session_end =
                    current_quit_apple_event_reason().is_some_and(is_session_end_quit_reason);
                match decide_application_terminate(is_session_end) {
                    TerminateDecision::TerminateNow => {
                        emit_quit_once(&ivars.quit_emitted, &*ivars.on_event, None);
                        NSApplicationTerminateReply::TerminateNow
                    }
                    TerminateDecision::CancelAndQuit => {
                        emit_quit_once(
                            &ivars.quit_emitted,
                            &*ivars.on_event,
                            Some(&*ivars.on_manual_quit),
                        );
                        NSApplicationTerminateReply::TerminateCancel
                    }
                }
            }

            #[unsafe(method(applicationWillTerminate:))]
            fn will_terminate(&self, _notification: &NSNotification) {
                let ivars = self.ivars();
                emit_quit_once(&ivars.quit_emitted, &*ivars.on_event, None);
            }
        }
    );

    impl MptAppDelegate {
        #[allow(dead_code)]
        pub fn new(
            mtm: MainThreadMarker,
            on_event: Arc<dyn Fn(String) + Send + Sync + 'static>,
        ) -> Retained<Self> {
            Self::new_with_quit_hook(
                mtm,
                on_event,
                Arc::new(|| {}),
                Arc::new(AtomicBool::new(false)),
            )
        }

        pub fn new_with_quit_hook(
            mtm: MainThreadMarker,
            on_event: Arc<dyn Fn(String) + Send + Sync + 'static>,
            on_manual_quit: Arc<dyn Fn() + Send + Sync + 'static>,
            quit_emitted: Arc<AtomicBool>,
        ) -> Retained<Self> {
            let this = Self::alloc(mtm).set_ivars(AppDelegateIvars {
                on_event,
                on_manual_quit,
                quit_emitted,
            });
            unsafe { msg_send![super(this), init] }
        }
    }

    pub struct WindowCloseDelegateIvars {
        exit_on_close: Arc<AtomicBool>,
        on_event: Arc<dyn Fn(String) + Send + Sync + 'static>,
    }

    define_class!(
        #[unsafe(super(NSObject))]
        #[thread_kind = MainThreadOnly]
        #[name = "MptRustWindowCloseDelegate"]
        #[ivars = WindowCloseDelegateIvars]
        pub struct MptWindowCloseDelegate;

        unsafe impl NSObjectProtocol for MptWindowCloseDelegate {}

        unsafe impl NSWindowDelegate for MptWindowCloseDelegate {
            #[unsafe(method(windowShouldClose:))]
            fn window_should_close(&self, sender: &NSWindow) -> bool {
                if self.ivars().exit_on_close.load(Ordering::Acquire) {
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        (self.ivars().on_event)("close-shell-only".to_owned());
                    }));
                    true
                } else {
                    sender.orderOut(None);
                    false
                }
            }
        }
    );

    impl MptWindowCloseDelegate {
        pub fn new(
            mtm: MainThreadMarker,
            behavior: CloseBehavior,
            on_event: Arc<dyn Fn(String) + Send + Sync + 'static>,
        ) -> Retained<Self> {
            let exit_on_close = Arc::new(AtomicBool::new(behavior == CloseBehavior::ExitUiProcess));
            let this = Self::alloc(mtm).set_ivars(WindowCloseDelegateIvars {
                exit_on_close,
                on_event,
            });
            unsafe { msg_send![super(this), init] }
        }

        pub fn set_close_behavior(&self, behavior: CloseBehavior) {
            self.ivars()
                .exit_on_close
                .store(behavior == CloseBehavior::ExitUiProcess, Ordering::Release);
        }
    }

    pub fn set_process_name(name: &str) {
        objc2::rc::autoreleasepool(|_| {
            let ns_name = NSString::from_str(name);
            NSProcessInfo::processInfo().setProcessName(&ns_name);
            if let Some(mtm) = MainThreadMarker::new() {
                let app = NSApplication::sharedApplication(mtm);
                if let Some(main_menu) = app.mainMenu()
                    && let Some(first_item) = main_menu.itemAtIndex(0)
                {
                    first_item.setTitle(&ns_name);
                }
            }
        });
    }

    pub fn set_application_icon(icon_path: &str) -> bool {
        if icon_path.is_empty() {
            return false;
        }
        objc2::rc::autoreleasepool(|_| {
            let Some(mtm) = MainThreadMarker::new() else {
                return false;
            };
            let path = NSString::from_str(icon_path);
            let Some(image) = NSImage::initWithContentsOfFile(NSImage::alloc(), &path) else {
                return false;
            };
            image.setTemplate(false);
            let app = NSApplication::sharedApplication(mtm);
            unsafe {
                app.setApplicationIconImage(Some(&image));
            }
            true
        })
    }

    fn activate_on_main(mtm: MainThreadMarker) {
        let app = NSApplication::sharedApplication(mtm);
        // `activate` replaces `activateIgnoringOtherApps:` on macOS 14+.
        // SAFETY: Both selectors are public NSApplication methods called on the main thread.
        unsafe {
            let has_activate: Bool = msg_send![&*app, respondsToSelector: sel!(activate)];
            if has_activate.as_bool() {
                let _: () = msg_send![&*app, activate];
            } else {
                let _: () = msg_send![&*app, activateIgnoringOtherApps: Bool::YES];
            }
        }
    }

    pub fn activate_application() {
        if let Some(mtm) = MainThreadMarker::new() {
            activate_on_main(mtm);
        } else {
            dispatch2::DispatchQueue::main().exec_async(|| {
                if let Some(mtm) = MainThreadMarker::new() {
                    activate_on_main(mtm);
                }
            });
        }
    }

    pub fn hide_application() {
        if let Some(mtm) = MainThreadMarker::new() {
            NSApplication::sharedApplication(mtm).hide(None);
        } else {
            dispatch2::DispatchQueue::main().exec_async(|| {
                if let Some(mtm) = MainThreadMarker::new() {
                    NSApplication::sharedApplication(mtm).hide(None);
                }
            });
        }
    }

    pub fn unhide_application() {
        if let Some(mtm) = MainThreadMarker::new() {
            NSApplication::sharedApplication(mtm).unhide(None);
        } else {
            dispatch2::DispatchQueue::main().exec_async(|| {
                if let Some(mtm) = MainThreadMarker::new() {
                    NSApplication::sharedApplication(mtm).unhide(None);
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn close_behavior_hide_vs_exit_ui_only() {
        let mut hide_state = WindowLifecycleState::new(CloseBehavior::HideWindow);
        assert_eq!(
            hide_state.handle_event(LifecycleEvent::WindowCloseRequested),
            LifecycleAction::HideWindow
        );
        assert!(hide_state.is_effectively_hidden());
        assert!(!hide_state.is_terminating());

        // Reopen restores visibility and requests window focus.
        assert_eq!(
            hide_state.handle_event(LifecycleEvent::ApplicationShouldReopen {
                has_visible_windows: false
            }),
            LifecycleAction::ShowAndFocusWindow
        );
        assert!(!hide_state.is_effectively_hidden());

        let mut exit_state = WindowLifecycleState::new(CloseBehavior::ExitUiProcess);
        assert_eq!(
            exit_state.handle_event(LifecycleEvent::WindowCloseRequested),
            LifecycleAction::ExitUiOnly
        );
        assert!(exit_state.is_terminating());
    }

    #[test]
    fn combined_hide_minimize_and_tray_events_transition_cleanly() {
        let mut state = WindowLifecycleState::new(CloseBehavior::HideWindow);
        assert_eq!(
            state.handle_event(LifecycleEvent::ApplicationDidHide),
            LifecycleAction::VisibilityChanged { hidden: true }
        );
        assert_eq!(
            state.handle_event(LifecycleEvent::WindowDidMiniaturize),
            LifecycleAction::None
        );
        assert_eq!(
            state.handle_event(LifecycleEvent::ApplicationDidUnhide),
            LifecycleAction::None
        );
        assert_eq!(
            state.handle_event(LifecycleEvent::WindowDidDeminiaturize),
            LifecycleAction::VisibilityChanged { hidden: false }
        );

        assert_eq!(
            state.handle_event(LifecycleEvent::TrayEvent("open-shell".into())),
            LifecycleAction::ShowAndFocusWindow
        );
        assert_eq!(
            state.handle_event(LifecycleEvent::TrayEvent("palette".into())),
            LifecycleAction::OpenPalette
        );
        assert_eq!(
            state.handle_event(LifecycleEvent::TrayEvent("close-shell-only".into())),
            LifecycleAction::ExitUiOnly
        );
        assert_eq!(
            state.handle_event(LifecycleEvent::TrayEvent("exit-application".into())),
            LifecycleAction::TerminateApplication
        );
        assert_eq!(
            state.handle_event(LifecycleEvent::TrayEvent("custom-item".into())),
            LifecycleAction::None
        );
    }

    #[test]
    fn terminate_decision_distinguishes_session_end_and_deduplicates_quit_callback() {
        for code in [
            b"logo", b"rlgo", b"rrst", b"rest", b"rsdn", b"shut", b"quia",
        ] {
            assert!(is_session_end_quit_reason(u32::from_be_bytes(*code)));
        }
        assert!(!is_session_end_quit_reason(0));
        assert!(!is_session_end_quit_reason(u32::from_be_bytes(*b"cmdq")));
        assert_eq!(
            decide_application_terminate(true),
            TerminateDecision::TerminateNow
        );
        assert_eq!(
            decide_application_terminate(false),
            TerminateDecision::CancelAndQuit
        );

        let emitted = AtomicBool::new(false);
        let events = std::sync::Mutex::new(Vec::<String>::new());
        let manual_hooks = std::sync::atomic::AtomicUsize::new(0);
        let on_event = |ev: String| events.lock().unwrap().push(ev);
        let on_manual = || {
            manual_hooks.fetch_add(1, Ordering::AcqRel);
        };

        emit_quit_once(&emitted, &on_event, Some(&on_manual));
        emit_quit_once(&emitted, &on_event, Some(&on_manual));
        assert_eq!(*events.lock().unwrap(), vec!["quit"]);
        assert_eq!(manual_hooks.load(Ordering::Acquire), 2);

        // Panicking callbacks are contained instead of unwinding across ObjC boundaries.
        let panic_emitted = AtomicBool::new(false);
        let panic_hook = std::sync::atomic::AtomicUsize::new(0);
        emit_quit_once(
            &panic_emitted,
            &|_| panic!("boom"),
            Some(&|| {
                panic_hook.fetch_add(1, Ordering::AcqRel);
                panic!("hook boom");
            }),
        );
        assert!(panic_emitted.load(Ordering::Acquire));
        assert_eq!(panic_hook.load(Ordering::Acquire), 1);
    }
}
