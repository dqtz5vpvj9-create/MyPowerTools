//! Pure-Rust macOS `NSWindow` + `WKWebView` surface host controller.
//!
//! Full native port of `MptWhSurfaceController` from the legacy `macos_wkwebview.m`.

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::io;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use block2::DynBlock;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSWindow, NSWindowDelegate,
    NSWindowStyleMask,
};
use objc2_foundation::{NSNotification, NSObject, NSObjectProtocol, NSPoint, NSRect, NSSize, NSString};
use serde_json::Value;
use url::Url;

use crate::cli::SurfaceLaunchArgs;
use crate::error::HostError;
use crate::platform::unix_os;
use crate::protocol::{
    HostCommand, HostEvent, MAXIMUM_FRAME_LENGTH, SurfaceState, read_bounded_frame,
};
use crate::quick_panel::ExternalFallbackPolicy;
use crate::shortcut::build_document_start_script;

use super::macos_objc::{
    HostMessageKind, IdleTimer, NS_VIEW_HEIGHT_SIZABLE, NS_VIEW_WIDTH_SIZABLE, ParentExitSource,
    SCRIPT_HANDLER_BRIDGE, SCRIPT_HANDLER_HOST, WK_PERMISSION_DECISION_DENY,
    WK_PERMISSION_DECISION_GRANT, WebView, WebViewConfig, dictionary_string_for_key,
    dispatch_async_main, format_bridge_receive_js, is_media_capture_allowed,
    navigation_action_policy, navigation_action_request, navigation_action_should_download,
    navigation_response_policy, nsstring_to_rust, objc_json_to_string, parse_host_message_event,
    request_url_from_holder, response_url_from_navigation_response, stop_app_loop,
};

/// Pure retention state matching `MptWhSurfaceController.isRetained` and idle suspend rules.
#[derive(Debug, Clone)]
struct SurfaceRetentionState {
    current_source: Url,
    active: bool,
    pinned: bool,
    manual_nav_enabled: bool,
    active_operations: BTreeSet<String>,
}

impl SurfaceRetentionState {
    fn new(source: Url, pinned: bool) -> Self {
        Self {
            current_source: source,
            active: true,
            pinned,
            manual_nav_enabled: false,
            active_operations: BTreeSet::new(),
        }
    }

    fn is_retained(&self) -> bool {
        self.active || self.pinned || !self.active_operations.is_empty()
    }

    fn set_operation_active(&mut self, operation_id: &str, active: bool) -> bool {
        if operation_id.is_empty() {
            return false;
        }
        if active {
            self.active_operations.insert(operation_id.to_owned());
        } else {
            self.active_operations.remove(operation_id);
        }
        true
    }
}

struct SurfaceSharedState {
    pid: u32,
    args: SurfaceLaunchArgs,
    closing: AtomicBool,
    controller_ptr: Mutex<Option<usize>>,
    io_lock: Mutex<()>,
}

impl SurfaceSharedState {
    fn new(args: SurfaceLaunchArgs) -> Self {
        Self {
            pid: std::process::id(),
            args,
            closing: AtomicBool::new(false),
            controller_ptr: Mutex::new(None),
            io_lock: Mutex::new(()),
        }
    }

    fn emit_event(&self, event: HostEvent) {
        let _guard = self.io_lock.lock().unwrap_or_else(|p| p.into_inner());
        let mut out = io::stdout().lock();
        let _ = event.write_line(&mut out);
    }

    fn emit_state(&self, state: SurfaceState, message: &str, phase: &str) {
        self.emit_event(HostEvent::state(self.pid, state, message, phase));
    }

    /// Invokes `f` with the live controller on the main thread if shutdown has not begun.
    fn with_controller(&self, f: impl FnOnce(&MptWhSurfaceController)) {
        if MainThreadMarker::new().is_none() || self.closing.load(Ordering::Acquire) {
            return;
        }
        let ptr = {
            let guard = self.controller_ptr.lock().unwrap_or_else(|p| p.into_inner());
            *guard
        };
        let Some(raw) = ptr else {
            return;
        };
        if self.closing.load(Ordering::Acquire) {
            return;
        }
        // SAFETY: `controller_ptr` is set and cleared exclusively on the main thread, and
        // `controller` is not dropped until after `closing` is set and `controller_ptr` is cleared.
        let ctrl = unsafe { &*(raw as *const MptWhSurfaceController) };
        f(ctrl);
    }
}

struct SurfaceControllerIvars {
    shared: Arc<SurfaceSharedState>,
    window: Retained<NSWindow>,
    bootstrap_script: String,
    idle_suspend_secs: u64,
    web_view: RefCell<Option<WebView>>,
    idle_timer: RefCell<Option<IdleTimer>>,
    parent_source: RefCell<Option<ParentExitSource>>,
    state: RefCell<SurfaceRetentionState>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "MptWhRustSurfaceController"]
    #[ivars = SurfaceControllerIvars]
    struct MptWhSurfaceController;

    unsafe impl NSObjectProtocol for MptWhSurfaceController {}

    unsafe impl NSWindowDelegate for MptWhSurfaceController {
        #[unsafe(method(windowWillClose:))]
        fn window_will_close(&self, _notification: &NSNotification) {
            self.stop_and_exit();
        }
    }

    impl MptWhSurfaceController {
        #[unsafe(method(handleIdleTimer:))]
        fn handle_idle_timer(&self, _timer: *const AnyObject) {
            if self.ivars().shared.closing.load(Ordering::Acquire) {
                return;
            }
            if !self.ivars().state.borrow().is_retained() {
                self.release_web_view("idle-suspended");
            }
        }

        // WKNavigationDelegate
        #[unsafe(method(webView:decidePolicyForNavigationAction:decisionHandler:))]
        fn decide_policy_for_navigation_action(
            &self,
            _web_view: *const AnyObject,
            action: *const AnyObject,
            decision_handler: &DynBlock<dyn Fn(isize)>,
        ) {
            let shared = &self.ivars().shared;
            let should_download = unsafe { navigation_action_should_download(action) };
            let url = unsafe { request_url_from_holder(action) };
            let manual_allowed = self.ivars().state.borrow().manual_nav_enabled;
            let decision = navigation_action_policy(
                &shared.args.origin_policy,
                url.as_ref(),
                manual_allowed,
                should_download,
                shared.args.privileges.downloads,
            );
            decision_handler.call((decision,));
        }

        #[unsafe(method(webView:decidePolicyForNavigationResponse:decisionHandler:))]
        fn decide_policy_for_navigation_response(
            &self,
            _web_view: *const AnyObject,
            nav_response: *const AnyObject,
            decision_handler: &DynBlock<dyn Fn(isize)>,
        ) {
            let can_show = if nav_response.is_null() {
                false
            } else {
                // SAFETY: `nav_response` is a non-null `WKNavigationResponse` from WebKit.
                unsafe { msg_send![&*nav_response, canShowMIMEType] }
            };
            let url = unsafe { response_url_from_navigation_response(nav_response) };
            let manual_allowed = self.ivars().state.borrow().manual_nav_enabled;
            let decision = navigation_response_policy(
                &self.ivars().shared.args.origin_policy,
                url.as_ref(),
                manual_allowed,
                can_show,
            );
            decision_handler.call((decision,));
        }

        #[unsafe(method(webView:didStartProvisionalNavigation:))]
        fn did_start_provisional_navigation(
            &self,
            _web_view: *const AnyObject,
            _navigation: *const AnyObject,
        ) {
            self.ivars()
                .shared
                .emit_state(SurfaceState::Loading, "", "navigation");
        }

        #[unsafe(method(webView:didFinishNavigation:))]
        fn did_finish_navigation(
            &self,
            _web_view: *const AnyObject,
            _navigation: *const AnyObject,
        ) {
            self.ivars()
                .shared
                .emit_state(SurfaceState::Ready, "", "surface-visible");
        }

        #[unsafe(method(webView:didFailProvisionalNavigation:withError:))]
        fn did_fail_provisional_navigation(
            &self,
            _web_view: *const AnyObject,
            _navigation: *const AnyObject,
            _error: *const AnyObject,
        ) {
            self.ivars().shared.emit_state(
                SurfaceState::Failed,
                "Navigation failed.",
                "navigation-failed",
            );
        }

        #[unsafe(method(webView:didFailNavigation:withError:))]
        fn did_fail_navigation(
            &self,
            _web_view: *const AnyObject,
            _navigation: *const AnyObject,
            _error: *const AnyObject,
        ) {
            self.ivars().shared.emit_state(
                SurfaceState::Failed,
                "Navigation failed.",
                "navigation-failed",
            );
        }

        // WKUIDelegate
        #[unsafe(method(webView:createWebViewWithConfiguration:forNavigationAction:windowFeatures:))]
        fn create_web_view_for_navigation_action(
            &self,
            _web_view: *const AnyObject,
            _configuration: *const AnyObject,
            action: *const AnyObject,
            _window_features: *const AnyObject,
        ) -> *mut AnyObject {
            let url = unsafe { request_url_from_holder(action) };
            let manual_allowed = self.ivars().state.borrow().manual_nav_enabled;
            if let Some(target) = url {
                if self
                    .ivars()
                    .shared
                    .args
                    .origin_policy
                    .is_navigation_allowed(&target, manual_allowed)
                {
                    let req = unsafe { navigation_action_request(action) };
                    let wv = self
                        .ivars()
                        .web_view
                        .borrow()
                        .as_ref()
                        .map(WebView::clone_handle);
                    if let Some(wv) = wv {
                        wv.load_raw_request(req);
                    }
                }
            }
            ptr::null_mut()
        }

        #[unsafe(method(webView:requestMediaCapturePermissionForOrigin:initiatedByFrame:type:decisionHandler:))]
        fn request_media_capture_permission(
            &self,
            _web_view: *const AnyObject,
            _origin: *const AnyObject,
            _frame: *const AnyObject,
            media_type: isize,
            decision_handler: &DynBlock<dyn Fn(isize)>,
        ) {
            let allow = is_media_capture_allowed(self.ivars().shared.args.privileges, media_type);
            let decision = if allow {
                WK_PERMISSION_DECISION_GRANT
            } else {
                WK_PERMISSION_DECISION_DENY
            };
            decision_handler.call((decision,));
        }

        // WKScriptMessageHandler
        #[unsafe(method(userContentController:didReceiveScriptMessage:))]
        fn did_receive_script_message(
            &self,
            _user_content_controller: *const AnyObject,
            message: *const AnyObject,
        ) {
            if message.is_null() {
                return;
            }
            // SAFETY: `message` is a valid `WKScriptMessage` delivered by WebKit on main thread.
            let msg_obj = unsafe { &*message };
            let frame_info: *const AnyObject = unsafe { msg_send![msg_obj, frameInfo] };
            let sender_url = unsafe { request_url_from_holder(frame_info) };
            let Some(sender_url) = sender_url else {
                return;
            };
            let shared = &self.ivars().shared;
            // Strict bridge origin check: manual navigation never relaxes script messages.
            if !shared.args.origin_policy.is_bridge_origin_allowed(&sender_url) {
                return;
            }
            let name_ptr: *const AnyObject = unsafe { msg_send![msg_obj, name] };
            let Some(name) = (unsafe { nsstring_to_rust(name_ptr) }) else {
                return;
            };
            let body_ptr: *const AnyObject = unsafe { msg_send![msg_obj, body] };

            if name == SCRIPT_HANDLER_HOST {
                let kind = unsafe { dictionary_string_for_key(body_ptr, "kind") };
                let value = unsafe { dictionary_string_for_key(body_ptr, "value") };
                if let (Some(kind), Some(value)) = (kind, value) {
                    if let Some(event) = parse_host_message_event(&kind, &value) {
                        match event {
                            HostMessageKind::Shortcut(gesture) => {
                                shared.emit_event(HostEvent::shortcut(shared.pid, gesture));
                            }
                            HostMessageKind::FocusMove(direction) => {
                                if let Ok(evt) = HostEvent::focus_move(shared.pid, &direction) {
                                    shared.emit_event(evt);
                                }
                            }
                        }
                    }
                }
                return;
            }

            if name != SCRIPT_HANDLER_BRIDGE || !shared.args.privileges.bridge {
                return;
            }
            let Some(json) = (unsafe { objc_json_to_string(body_ptr, MAXIMUM_FRAME_LENGTH) }) else {
                return;
            };
            if let Ok(value) = serde_json::from_str::<Value>(&json) {
                if let Ok(evt) = HostEvent::bridge_request(shared.pid, value) {
                    shared.emit_event(evt);
                }
            }
        }
    }
);

impl MptWhSurfaceController {
    fn new(mtm: MainThreadMarker, shared: Arc<SurfaceSharedState>) -> Result<Retained<Self>, HostError> {
        let frame = NSRect::new(NSPoint::new(120.0, 120.0), NSSize::new(1024.0, 720.0));
        let style = NSWindowStyleMask::Titled
            | NSWindowStyleMask::Closable
            | NSWindowStyleMask::Resizable
            | NSWindowStyleMask::Miniaturizable;
        // SAFETY: Called on main thread; `setReleasedWhenClosed(false)` prevents double-free
        // when `Retained<NSWindow>` drops after `window.close()`.
        let window = unsafe {
            let win = NSWindow::initWithContentRect_styleMask_backing_defer(
                NSWindow::alloc(mtm),
                frame,
                style,
                NSBackingStoreType::Buffered,
                false,
            );
            win.setReleasedWhenClosed(false);
            win
        };
        window.setTitle(&NSString::from_str(&shared.args.tool_id));

        let bootstrap_script = build_document_start_script(
            &shared.args.origin_policy,
            shared.args.privileges.bridge,
        );
        let idle_suspend_secs = shared.args.idle_suspend_after.as_secs().max(1);
        let initial_state =
            SurfaceRetentionState::new(shared.args.source.clone(), shared.args.pinned);

        let this = Self::alloc(mtm).set_ivars(SurfaceControllerIvars {
            shared,
            window,
            bootstrap_script,
            idle_suspend_secs,
            web_view: RefCell::new(None),
            idle_timer: RefCell::new(None),
            parent_source: RefCell::new(None),
            state: RefCell::new(initial_state),
        });
        let controller: Retained<Self> = unsafe { msg_send![super(this), init] };

        controller
            .ivars()
            .window
            .setDelegate(Some(ProtocolObject::from_ref(&*controller)));
        controller.ivars().window.makeKeyAndOrderFront(None);
        Ok(controller)
    }

    fn start_services(&self) {
        self.install_parent_watcher();
        install_stdin_reader(Arc::clone(&self.ivars().shared));
        self.create_web_view();
    }

    fn install_parent_watcher(&self) {
        let parent_pid = self.ivars().shared.args.parent_pid;
        if parent_pid == 0 {
            return;
        }
        let shared = Arc::clone(&self.ivars().shared);
        let watcher = ParentExitSource::start(parent_pid, move || {
            shared.with_controller(|ctrl| ctrl.stop_and_exit());
        });
        *self.ivars().parent_source.borrow_mut() = watcher;
        // Close the creation race if the parent already exited right before registration.
        if !unix_os::is_process_alive(parent_pid) {
            self.stop_and_exit();
        }
    }

    fn create_web_view(&self) {
        if self.ivars().web_view.borrow().is_some()
            || self.ivars().shared.closing.load(Ordering::Acquire)
        {
            return;
        }
        let Some(content) = self.ivars().window.contentView() else {
            self.ivars().shared.emit_state(
                SurfaceState::Failed,
                "Window content view is unavailable.",
                "initialization-failed",
            );
            return;
        };
        let self_obj: &AnyObject = self.as_ref();
        let Some(config) = WebViewConfig::new_persistent(
            self.ivars().shared.args.privileges.dev_tools,
            self_obj,
            &self.ivars().bootstrap_script,
        ) else {
            self.ivars().shared.emit_state(
                SurfaceState::Failed,
                "Failed to initialize WKWebView configuration.",
                "initialization-failed",
            );
            return;
        };
        let Some(web_view) = WebView::new(
            content.bounds(),
            &config,
            self_obj,
            NS_VIEW_WIDTH_SIZABLE | NS_VIEW_HEIGHT_SIZABLE,
        ) else {
            self.ivars().shared.emit_state(
                SurfaceState::Failed,
                "Failed to initialize WKWebView.",
                "initialization-failed",
            );
            return;
        };
        web_view.add_to_view(&content);

        let (current_source, manual_nav) = {
            let st = self.ivars().state.borrow();
            (st.current_source.clone(), st.manual_nav_enabled)
        };
        let allowed = self
            .ivars()
            .shared
            .args
            .origin_policy
            .is_navigation_allowed(&current_source, manual_nav);
        *self.ivars().web_view.borrow_mut() = Some(web_view);
        if !allowed {
            self.ivars().shared.emit_state(
                SurfaceState::Failed,
                "Source URL is outside allowed origins.",
                "navigation-failed",
            );
            return;
        }
        self.ivars()
            .shared
            .emit_state(SurfaceState::Loading, "", "controller-ready");
        let wv = self
            .ivars()
            .web_view
            .borrow()
            .as_ref()
            .map(WebView::clone_handle);
        if let Some(wv) = wv {
            if !wv.load_url(&current_source) {
                self.ivars().shared.emit_state(
                    SurfaceState::Failed,
                    "Navigation failed.",
                    "navigation-failed",
                );
                return;
            }
        }
        self.update_idle_timer();
    }

    fn release_web_view(&self, phase: &str) {
        if let Some(timer) = self.ivars().idle_timer.borrow_mut().take() {
            timer.invalidate();
        }
        let Some(web_view) = self.ivars().web_view.borrow_mut().take() else {
            return;
        };
        web_view.teardown(true);
        if !self.ivars().shared.closing.load(Ordering::Acquire) {
            self.ivars().shared.emit_state(
                SurfaceState::Suspended,
                "Suspended after idle period to release WKWebView resources.",
                phase,
            );
        }
    }

    fn update_idle_timer(&self) {
        if let Some(timer) = self.ivars().idle_timer.borrow_mut().take() {
            timer.invalidate();
        }
        if self.ivars().state.borrow().is_retained()
            || self.ivars().web_view.borrow().is_none()
            || self.ivars().shared.closing.load(Ordering::Acquire)
        {
            return;
        }
        let self_obj: &AnyObject = self.as_ref();
        let timer = IdleTimer::schedule(
            self.ivars().idle_suspend_secs,
            self_obj,
            sel!(handleIdleTimer:),
        );
        *self.ivars().idle_timer.borrow_mut() = timer;
    }

    fn handle_command(&self, command: HostCommand) {
        if self.ivars().shared.closing.load(Ordering::Acquire) {
            return;
        }
        match command {
            HostCommand::Shutdown => self.stop_and_exit(),
            HostCommand::Reload => {
                let wv = self
                    .ivars()
                    .web_view
                    .borrow()
                    .as_ref()
                    .map(WebView::clone_handle);
                if let Some(wv) = wv {
                    self.ivars()
                        .shared
                        .emit_state(SurfaceState::Loading, "", "reload");
                    wv.reload();
                } else {
                    self.create_web_view();
                }
            }
            HostCommand::Navigate { source } => {
                let Ok(url) = Url::parse(&source) else {
                    return;
                };
                let origin_policy = &self.ivars().shared.args.origin_policy;
                let allow_manual = self.ivars().shared.args.privileges.manual_navigation;
                if !origin_policy.is_navigation_allowed(&url, allow_manual) {
                    return;
                }
                let in_allowlist = origin_policy.is_navigation_allowed(&url, false);
                {
                    let mut st = self.ivars().state.borrow_mut();
                    st.manual_nav_enabled = !in_allowlist;
                    st.current_source = url.clone();
                }
                let wv = self
                    .ivars()
                    .web_view
                    .borrow()
                    .as_ref()
                    .map(WebView::clone_handle);
                if let Some(wv) = wv {
                    let _ = wv.load_url(&url);
                } else {
                    self.create_web_view();
                }
            }
            HostCommand::Bounds(bounds) => {
                if bounds.visible {
                    self.ivars().window.orderFront(None);
                } else {
                    self.ivars().window.orderOut(None);
                }
            }
            HostCommand::Focus { .. } => {
                let wv = self
                    .ivars()
                    .web_view
                    .borrow()
                    .as_ref()
                    .map(WebView::clone_handle);
                if let Some(wv) = wv {
                    // SAFETY: `WKWebView` inherits from `NSView : NSResponder`; `makeFirstResponder:`
                    // is valid on the main thread.
                    unsafe {
                        let _: bool = msg_send![
                            &*self.ivars().window,
                            makeFirstResponder: wv.as_object()
                        ];
                    }
                }
            }
            HostCommand::BridgeResponse { payload } => {
                if !self.ivars().shared.args.privileges.bridge {
                    return;
                }
                let wv = self
                    .ivars()
                    .web_view
                    .borrow()
                    .as_ref()
                    .map(WebView::clone_handle);
                let Some(wv) = wv else {
                    return;
                };
                let Ok(json) = serde_json::to_string(&payload) else {
                    return;
                };
                if json.is_empty() || json.len() > MAXIMUM_FRAME_LENGTH {
                    return;
                }
                let js = format_bridge_receive_js(&json);
                wv.evaluate_javascript(&js);
            }
            HostCommand::SetActive { active } => {
                self.ivars().state.borrow_mut().active = active;
                if active && self.ivars().web_view.borrow().is_none() {
                    self.create_web_view();
                }
                self.update_idle_timer();
            }
            HostCommand::SetPinned { pinned } => {
                self.ivars().state.borrow_mut().pinned = pinned;
                self.update_idle_timer();
            }
            HostCommand::SetOperationActive {
                operation_id,
                active,
            } => {
                if self
                    .ivars()
                    .state
                    .borrow_mut()
                    .set_operation_active(&operation_id, active)
                {
                    self.update_idle_timer();
                }
            }
            HostCommand::Activity => self.update_idle_timer(),
            HostCommand::Suspend => {
                if !self.ivars().state.borrow().is_retained() {
                    self.release_web_view("manual-suspend");
                }
            }
            HostCommand::Resume => {
                if self.ivars().web_view.borrow().is_none() {
                    self.create_web_view();
                }
            }
            HostCommand::OpenExternal => {
                let shared = &self.ivars().shared;
                if !shared.args.allow_external_fallback {
                    return;
                }
                let current_source = self.ivars().state.borrow().current_source.clone();
                if let Ok(validated) = ExternalFallbackPolicy::evaluate(
                    shared.args.surface_kind,
                    shared.args.allow_external_fallback,
                    &current_source,
                ) {
                    let _ = unix_os::open_external_url(&validated);
                }
            }
        }
    }

    fn stop_and_exit(&self) {
        if self.ivars().shared.closing.swap(true, Ordering::AcqRel) {
            return;
        }
        *self
            .ivars()
            .shared
            .controller_ptr
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = None;

        self.release_web_view("shutdown");
        if let Some(mut parent) = self.ivars().parent_source.borrow_mut().take() {
            parent.cancel();
        }
        self.ivars().window.setDelegate(None);
        self.ivars().window.close();
        stop_app_loop(self.mtm());
    }
}

fn install_stdin_reader(shared: Arc<SurfaceSharedState>) {
    let _ = thread::Builder::new()
        .name("mpt-web-macos-stdin".to_owned())
        .spawn(move || {
            let stdin = io::stdin();
            let mut lock = stdin.lock();
            loop {
                match read_bounded_frame(&mut lock) {
                    Ok(Some(line)) => {
                        if let Some(cmd) = HostCommand::parse_line(&line) {
                            let shared_main = Arc::clone(&shared);
                            dispatch_async_main(move || {
                                shared_main.with_controller(|ctrl| ctrl.handle_command(cmd));
                            });
                        }
                    }
                    Ok(None) => {
                        let shared_main = Arc::clone(&shared);
                        dispatch_async_main(move || {
                            shared_main.with_controller(|ctrl| ctrl.stop_and_exit());
                        });
                        break;
                    }
                    Err(err) => {
                        shared.emit_state(SurfaceState::Failed, &err.message(), err.phase());
                        let shared_main = Arc::clone(&shared);
                        dispatch_async_main(move || {
                            shared_main.with_controller(|ctrl| ctrl.stop_and_exit());
                        });
                        break;
                    }
                }
            }
        });
}

pub(crate) fn run_surface(args: SurfaceLaunchArgs) -> Result<(), HostError> {
    let mtm = MainThreadMarker::new().ok_or_else(|| {
        HostError::process("macOS WKWebView surface host must run on the main thread.")
    })?;
    let shared = Arc::new(SurfaceSharedState::new(args));

    objc2::rc::autoreleasepool(|_| {
        let app = NSApplication::sharedApplication(mtm);
        app.setActivationPolicy(NSApplicationActivationPolicy::Regular);

        let controller = MptWhSurfaceController::new(mtm, Arc::clone(&shared))?;
        *shared
            .controller_ptr
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(Retained::as_ptr(&controller) as usize);

        controller.start_services();
        if !shared.closing.load(Ordering::Acquire) {
            app.run();
        }
        controller.stop_and_exit();
        drop(controller);
        Ok::<(), HostError>(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retention_state_preserves_active_pinned_and_operations() {
        let url = Url::parse("https://panel.example.test/").unwrap();
        let mut st = SurfaceRetentionState::new(url, false);
        assert!(st.is_retained());

        st.active = false;
        assert!(!st.is_retained());

        st.pinned = true;
        assert!(st.is_retained());
        st.pinned = false;
        assert!(!st.is_retained());

        assert!(!st.set_operation_active("", true));
        assert!(st.set_operation_active("upload-1", true));
        assert!(st.is_retained());
        assert!(st.set_operation_active("upload-2", true));
        assert!(st.set_operation_active("upload-1", false));
        assert!(st.is_retained());
        assert!(st.set_operation_active("upload-2", false));
        assert!(!st.is_retained());
    }
}
