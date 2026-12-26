//! Pure-Rust macOS protected cloud login window (`NSWindowSharingNone` +
//! `WKWebsiteDataStore.nonPersistentDataStore`).
//!
//! Full native port of `MptWhCloudLoginController` from the legacy `macos_wkwebview.m`.

use std::cell::RefCell;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use block2::{DynBlock, RcBlock};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSButton, NSWindow,
    NSWindowDelegate, NSWindowSharingType, NSWindowStyleMask,
};
use objc2_foundation::{NSNotification, NSObject, NSObjectProtocol, NSPoint, NSRect, NSSize, NSString};
use url::Url;

use crate::cloud_auth::{
    BAIDU_HTTP_TIMEOUT, BAIDU_OPENLIST_REQUEST_URL, CloudAuthorizationResult,
    CloudNavigationAction, CloudProvider, QUARK_LOGIN_URL, classify_cloud_navigation,
    extract_quark_cookie, parse_baidu_login_url_from_openlist,
};
use crate::error::HostError;

use super::macos_objc::{
    NS_BEZEL_STYLE_ROUNDED, NS_VIEW_HEIGHT_SIZABLE, NS_VIEW_MAX_Y_MARGIN, NS_VIEW_WIDTH_SIZABLE,
    StatusLabel, UrlSession, WK_NAVIGATION_ACTION_POLICY_ALLOW, WK_NAVIGATION_ACTION_POLICY_CANCEL,
    WK_PERMISSION_DECISION_DENY, WebView, WebViewConfig, dispatch_async_main,
    filter_quark_cookie_pairs, http_status_code, navigation_action_should_download,
    new_http_cookie, nsdata_to_vec, nsurl_to_string, read_http_cookie_array, stop_app_loop,
    validate_openlist_http_response,
};

const STATUS_INITIAL: &str = "请在网盘页面登录。MPT 不会读取你的密码。";
const STATUS_OPENLIST_FAILED: &str = "无法打开网盘登录，请关闭窗口后重试。";
const STATUS_BAIDU_READY: &str = "请确认百度授权页面的应用及权限。授权由 OpenList 提供。";
const STATUS_QUARK_MISSING: &str = "请先在夸克页面完成登录，再连接此账号。";
const STATUS_RESULT_FAILED: &str = "无法取得登录结果，请关闭窗口后重试。";
const QUARK_CONNECT_TITLE: &str = "已登录，连接此账号";

struct CloudLoginSharedState {
    provider: CloudProvider,
    closing: AtomicBool,
    controller_ptr: Mutex<Option<usize>>,
    result: Mutex<Option<CloudAuthorizationResult>>,
}

impl CloudLoginSharedState {
    fn new(provider: CloudProvider) -> Self {
        Self {
            provider,
            closing: AtomicBool::new(false),
            controller_ptr: Mutex::new(None),
            result: Mutex::new(None),
        }
    }

    fn set_result(&self, result: CloudAuthorizationResult) {
        *self.result.lock().unwrap_or_else(|p| p.into_inner()) = Some(result);
    }

    fn take_result(&self) -> Option<CloudAuthorizationResult> {
        self.result.lock().unwrap_or_else(|p| p.into_inner()).take()
    }

    /// Invokes `f` with the live controller on the main thread if shutdown has not begun.
    fn with_controller(&self, f: impl FnOnce(&MptWhCloudLoginController)) {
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
        let ctrl = unsafe { &*(raw as *const MptWhCloudLoginController) };
        f(ctrl);
    }
}

/// Separate `AnyThread` `NSURLSessionTaskDelegate` strictly disabling HTTP redirects
/// (`AllowAutoRedirect = false`), avoiding any `MainThreadOnly` violation on background queues.
define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = AnyThread]
    #[name = "MptWhRustNoRedirectDelegate"]
    #[ivars = ()]
    struct MptWhNoRedirectDelegate;

    unsafe impl NSObjectProtocol for MptWhNoRedirectDelegate {}

    impl MptWhNoRedirectDelegate {
        #[unsafe(method(URLSession:task:willPerformHTTPRedirection:newRequest:completionHandler:))]
        fn will_perform_http_redirection(
            &self,
            _session: *const AnyObject,
            _task: *const AnyObject,
            _response: *const AnyObject,
            _request: *const AnyObject,
            completion_handler: &DynBlock<dyn Fn(*const AnyObject)>,
        ) {
            completion_handler.call((ptr::null(),));
        }
    }
);

impl MptWhNoRedirectDelegate {
    fn new() -> Retained<Self> {
        let this = Self::alloc().set_ivars(());
        unsafe { msg_send![super(this), init] }
    }
}

/// Pure decision helper mapping Quark cookies to either completion or a safe status message.
#[derive(Debug, PartialEq, Eq)]
enum QuarkConnectOutcome {
    Complete(CloudAuthorizationResult),
    Status(&'static str),
}

fn evaluate_quark_cookies<I, S>(cookies: I) -> QuarkConnectOutcome
where
    I: IntoIterator<Item = (S, String, String)>,
    S: AsRef<str>,
{
    let pairs = filter_quark_cookie_pairs(cookies);
    match extract_quark_cookie(&pairs) {
        Some(header) => match CloudAuthorizationResult::new(CloudProvider::Quark, header) {
            Ok(result) => QuarkConnectOutcome::Complete(result),
            Err(_) => QuarkConnectOutcome::Status(STATUS_RESULT_FAILED),
        },
        None => QuarkConnectOutcome::Status(STATUS_QUARK_MISSING),
    }
}

struct CloudLoginIvars {
    shared: Arc<CloudLoginSharedState>,
    window: Retained<NSWindow>,
    status_label: StatusLabel,
    web_view: RefCell<Option<WebView>>,
    openlist_session: RefCell<Option<UrlSession>>,
    _no_redirect_delegate: Retained<MptWhNoRedirectDelegate>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "MptWhRustCloudLoginController"]
    #[ivars = CloudLoginIvars]
    struct MptWhCloudLoginController;

    unsafe impl NSObjectProtocol for MptWhCloudLoginController {}

    unsafe impl NSWindowDelegate for MptWhCloudLoginController {
        #[unsafe(method(windowWillClose:))]
        fn window_will_close(&self, _notification: &NSNotification) {
            self.stop_and_exit();
        }
    }

    impl MptWhCloudLoginController {
        #[unsafe(method(connectQuark:))]
        fn connect_quark(&self, _sender: *const AnyObject) {
            let store = self
                .ivars()
                .web_view
                .borrow()
                .as_ref()
                .and_then(|wv| wv.cookie_store());
            let Some(store) = store else {
                self.ivars().status_label.set_text(STATUS_RESULT_FAILED);
                return;
            };
            let shared = Arc::clone(&self.ivars().shared);
            let block = RcBlock::new(move |cookies_ptr: *mut AnyObject| {
                let raw_cookies = unsafe { read_http_cookie_array(cookies_ptr) };
                let shared_main = Arc::clone(&shared);
                dispatch_async_main(move || {
                    shared_main.with_controller(|ctrl| match evaluate_quark_cookies(raw_cookies) {
                        QuarkConnectOutcome::Complete(result) => {
                            ctrl.ivars().shared.set_result(result);
                            ctrl.stop_and_exit();
                        }
                        QuarkConnectOutcome::Status(message) => {
                            ctrl.ivars().status_label.set_text(message);
                        }
                    });
                });
            });
            store.get_all_cookies(&*block);
        }

        // WKNavigationDelegate
        #[unsafe(method(webView:decidePolicyForNavigationAction:decisionHandler:))]
        fn decide_policy_for_navigation_action(
            &self,
            _web_view: *const AnyObject,
            action: *const AnyObject,
            decision_handler: &DynBlock<dyn Fn(isize)>,
        ) {
            if unsafe { navigation_action_should_download(action) } {
                decision_handler.call((WK_NAVIGATION_ACTION_POLICY_CANCEL,));
                return;
            }
            let req = unsafe { super::macos_objc::navigation_action_request(action) };
            let url_ptr: *const AnyObject = if req.is_null() {
                ptr::null()
            } else {
                unsafe { msg_send![&*req, URL] }
            };
            let Some(url_str) = (unsafe { nsurl_to_string(url_ptr) }) else {
                decision_handler.call((WK_NAVIGATION_ACTION_POLICY_CANCEL,));
                return;
            };
            match classify_cloud_navigation(self.ivars().shared.provider, &url_str) {
                CloudNavigationAction::Allow => {
                    decision_handler.call((WK_NAVIGATION_ACTION_POLICY_ALLOW,));
                }
                CloudNavigationAction::Complete(result) => {
                    self.ivars().shared.set_result(result);
                    decision_handler.call((WK_NAVIGATION_ACTION_POLICY_CANCEL,));
                    self.stop_and_exit();
                }
                CloudNavigationAction::Cancel => {
                    decision_handler.call((WK_NAVIGATION_ACTION_POLICY_CANCEL,));
                }
                CloudNavigationAction::Failed(message) => {
                    decision_handler.call((WK_NAVIGATION_ACTION_POLICY_CANCEL,));
                    self.ivars().status_label.set_text(message);
                }
            }
        }

        // WKUIDelegate
        #[unsafe(method(webView:createWebViewWithConfiguration:forNavigationAction:windowFeatures:))]
        fn create_web_view_for_navigation_action(
            &self,
            _web_view: *const AnyObject,
            _configuration: *const AnyObject,
            _action: *const AnyObject,
            _window_features: *const AnyObject,
        ) -> *mut AnyObject {
            ptr::null_mut()
        }

        #[unsafe(method(webView:requestMediaCapturePermissionForOrigin:initiatedByFrame:type:decisionHandler:))]
        fn request_media_capture_permission(
            &self,
            _web_view: *const AnyObject,
            _origin: *const AnyObject,
            _frame: *const AnyObject,
            _media_type: isize,
            decision_handler: &DynBlock<dyn Fn(isize)>,
        ) {
            decision_handler.call((WK_PERMISSION_DECISION_DENY,));
        }
    }
);

impl MptWhCloudLoginController {
    fn new(
        mtm: MainThreadMarker,
        shared: Arc<CloudLoginSharedState>,
    ) -> Result<Retained<Self>, HostError> {
        let frame = NSRect::new(NSPoint::new(120.0, 120.0), NSSize::new(1040.0, 800.0));
        let style =
            NSWindowStyleMask::Titled | NSWindowStyleMask::Closable | NSWindowStyleMask::Resizable;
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
        window.setTitle(&NSString::from_str(shared.provider.window_title()));
        window.setSharingType(NSWindowSharingType::None);

        let root = window
            .contentView()
            .ok_or_else(|| HostError::cloud_login("Login window content view is unavailable."))?;
        let bounds = root.bounds();
        let is_quark = shared.provider == CloudProvider::Quark;
        let top_h = 52.0_f64;
        let bottom_h = if is_quark { 52.0_f64 } else { 0.0_f64 };
        let status_frame = NSRect::new(
            NSPoint::new(12.0, (bounds.size.height - top_h + 10.0).max(0.0)),
            NSSize::new((bounds.size.width - 24.0).max(1.0), 32.0),
        );
        let status_label = StatusLabel::new(status_frame, STATUS_INITIAL)
            .ok_or_else(|| HostError::cloud_login("Failed to create login status label."))?;
        status_label.add_to_view(&root);

        let no_redirect_delegate = MptWhNoRedirectDelegate::new();
        let this = Self::alloc(mtm).set_ivars(CloudLoginIvars {
            shared,
            window,
            status_label,
            web_view: RefCell::new(None),
            openlist_session: RefCell::new(None),
            _no_redirect_delegate: no_redirect_delegate,
        });
        let controller: Retained<Self> = unsafe { msg_send![super(this), init] };

        controller
            .ivars()
            .window
            .setDelegate(Some(ProtocolObject::from_ref(&*controller)));

        let Some(cfg) = WebViewConfig::new_non_persistent() else {
            controller.ivars().window.setDelegate(None);
            controller.ivars().window.close();
            return Err(HostError::cloud_login(
                "Failed to initialize non-persistent WKWebView configuration.",
            ));
        };
        let web_frame = NSRect::new(
            NSPoint::new(0.0, bottom_h),
            NSSize::new(
                bounds.size.width.max(1.0),
                (bounds.size.height - top_h - bottom_h).max(1.0),
            ),
        );
        let self_obj: &AnyObject = (&*controller).as_ref();
        let Some(web_view) = WebView::new(
            web_frame,
            &cfg,
            self_obj,
            NS_VIEW_WIDTH_SIZABLE | NS_VIEW_HEIGHT_SIZABLE,
        ) else {
            controller.ivars().window.setDelegate(None);
            controller.ivars().window.close();
            return Err(HostError::cloud_login("Failed to create login WKWebView."));
        };
        web_view.add_to_view(&root);
        *controller.ivars().web_view.borrow_mut() = Some(web_view);

        if is_quark {
            let btn_frame = NSRect::new(
                NSPoint::new(0.0, 0.0),
                NSSize::new(bounds.size.width.max(1.0), bottom_h),
            );
            // SAFETY: Creates a standard AppKit push button on the main thread wired to `connectQuark:`.
            let button: Option<Retained<NSButton>> =
                unsafe { msg_send![NSButton::alloc(mtm), initWithFrame: btn_frame] };
            let Some(button) = button else {
                if let Some(wv) = controller.ivars().web_view.borrow_mut().take() {
                    wv.teardown(false);
                }
                controller.ivars().window.setDelegate(None);
                controller.ivars().window.close();
                return Err(HostError::cloud_login(
                    "Failed to create Quark connect button.",
                ));
            };
            button.setTitle(&NSString::from_str(QUARK_CONNECT_TITLE));
            let mask = NS_VIEW_WIDTH_SIZABLE | NS_VIEW_MAX_Y_MARGIN;
            unsafe {
                let _: () = msg_send![&*button, setBezelStyle: NS_BEZEL_STYLE_ROUNDED];
                let _: () = msg_send![&*button, setAutoresizingMask: mask];
                button.setTarget(Some(self_obj));
                button.setAction(Some(sel!(connectQuark:)));
            }
            root.addSubview(&button);
        }

        controller.ivars().window.makeKeyAndOrderFront(None);
        Ok(controller)
    }

    fn start_login(&self) {
        if self.ivars().shared.provider == CloudProvider::Quark {
            if let Ok(url) = Url::parse(QUARK_LOGIN_URL) {
                let wv = self
                    .ivars()
                    .web_view
                    .borrow()
                    .as_ref()
                    .map(WebView::clone_handle);
                if let Some(wv) = wv {
                    let _ = wv.load_url(&url);
                }
            }
        } else {
            self.start_baidu_openlist_fetch();
        }
    }

    fn start_baidu_openlist_fetch(&self) {
        let timeout_secs = BAIDU_HTTP_TIMEOUT.as_secs_f64();
        let delegate_obj: &AnyObject = (&*self.ivars()._no_redirect_delegate).as_ref();
        let Some(session) = UrlSession::new_ephemeral(timeout_secs, delegate_obj) else {
            self.ivars().status_label.set_text(STATUS_OPENLIST_FAILED);
            return;
        };
        let session_for_cb = session.clone_handle();
        let session_to_start = session.clone_handle();
        *self.ivars().openlist_session.borrow_mut() = Some(session);

        let shared = Arc::clone(&self.ivars().shared);
        let completion = RcBlock::new(
            move |data_ptr: *mut AnyObject,
                  response_ptr: *mut AnyObject,
                  error_ptr: *mut AnyObject| {
                session_for_cb.finish_tasks_and_invalidate();
                if shared.closing.load(Ordering::Acquire) {
                    return;
                }
                let status = unsafe { http_status_code(response_ptr) }.unwrap_or(0);
                let body = unsafe { nsdata_to_vec(data_ptr) };
                if !validate_openlist_http_response(status, !error_ptr.is_null(), body.len()) {
                    let shared_main = Arc::clone(&shared);
                    dispatch_async_main(move || {
                        shared_main.with_controller(|ctrl| {
                            let _ = ctrl.ivars().openlist_session.borrow_mut().take();
                            ctrl.ivars().status_label.set_text(STATUS_OPENLIST_FAILED);
                        });
                    });
                    return;
                }
                let login_url = match parse_baidu_login_url_from_openlist(&body) {
                    Ok(url) => url,
                    Err(_) => {
                        let shared_main = Arc::clone(&shared);
                        dispatch_async_main(move || {
                            shared_main.with_controller(|ctrl| {
                                let _ = ctrl.ivars().openlist_session.borrow_mut().take();
                                ctrl.ivars().status_label.set_text(STATUS_OPENLIST_FAILED);
                            });
                        });
                        return;
                    }
                };
                let shared_main = Arc::clone(&shared);
                dispatch_async_main(move || {
                    shared_main.with_controller(|ctrl| {
                        let _ = ctrl.ivars().openlist_session.borrow_mut().take();
                        ctrl.seed_baidu_cookies_and_load(login_url);
                    });
                });
            },
        );

        let started = session_to_start.start_data_task(BAIDU_OPENLIST_REQUEST_URL, &*completion);
        if !started {
            if let Some(session) = self.ivars().openlist_session.borrow_mut().take() {
                session.invalidate_and_cancel();
            }
            self.ivars().status_label.set_text(STATUS_OPENLIST_FAILED);
        }
    }

    fn seed_baidu_cookies_and_load(&self, login_url: Url) {
        if self.ivars().shared.closing.load(Ordering::Acquire) {
            return;
        }
        let store = self
            .ivars()
            .web_view
            .borrow()
            .as_ref()
            .and_then(|wv| wv.cookie_store());
        let Some(store) = store else {
            self.ivars().status_label.set_text(STATUS_OPENLIST_FAILED);
            return;
        };
        let cookies: Vec<Retained<AnyObject>> = CloudProvider::Baidu
            .initial_cookies()
            .iter()
            .filter_map(new_http_cookie)
            .collect();
        if cookies.is_empty() {
            self.finish_baidu_cookie_setup(&login_url);
            return;
        }
        let remaining = Arc::new(AtomicUsize::new(cookies.len()));
        for cookie in cookies {
            let remaining_cb = Arc::clone(&remaining);
            let shared_cb = Arc::clone(&self.ivars().shared);
            let url_cb = login_url.clone();
            let block = RcBlock::new(move || {
                if remaining_cb.fetch_sub(1, Ordering::AcqRel) == 1 {
                    let shared_main = Arc::clone(&shared_cb);
                    let url_main = url_cb.clone();
                    dispatch_async_main(move || {
                        shared_main.with_controller(|ctrl| {
                            ctrl.finish_baidu_cookie_setup(&url_main);
                        });
                    });
                }
            });
            store.set_cookie(&cookie, &*block);
        }
    }

    fn finish_baidu_cookie_setup(&self, login_url: &Url) {
        if self.ivars().shared.closing.load(Ordering::Acquire) {
            return;
        }
        self.ivars().status_label.set_text(STATUS_BAIDU_READY);
        let wv = self
            .ivars()
            .web_view
            .borrow()
            .as_ref()
            .map(WebView::clone_handle);
        if let Some(wv) = wv {
            let _ = wv.load_url(login_url);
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

        if let Some(session) = self.ivars().openlist_session.borrow_mut().take() {
            session.invalidate_and_cancel();
        }
        if let Some(web_view) = self.ivars().web_view.borrow_mut().take() {
            web_view.teardown(false);
        }
        self.ivars().window.setDelegate(None);
        self.ivars().window.close();
        stop_app_loop(self.mtm());
    }
}

pub(crate) fn run_cloud_login(
    provider: CloudProvider,
) -> Result<Option<CloudAuthorizationResult>, HostError> {
    let mtm = MainThreadMarker::new().ok_or_else(|| {
        HostError::cloud_login("macOS WKWebView login host must run on the main thread.")
    })?;
    let shared = Arc::new(CloudLoginSharedState::new(provider));

    objc2::rc::autoreleasepool(|_| {
        let app = NSApplication::sharedApplication(mtm);
        app.setActivationPolicy(NSApplicationActivationPolicy::Regular);

        let controller = MptWhCloudLoginController::new(mtm, Arc::clone(&shared))?;
        *shared
            .controller_ptr
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(Retained::as_ptr(&controller) as usize);

        controller.start_login();
        if !shared.closing.load(Ordering::Acquire) {
            app.run();
        }
        controller.stop_and_exit();
        drop(controller);
        Ok(shared.take_result())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quark_cookie_outcome_requires_puus_and_filters_domains() {
        let missing = evaluate_quark_cookies([
            ("pan.quark.cn", "session".to_owned(), "abc".to_owned()),
            ("evil.example", "__puus".to_owned(), "spoofed".to_owned()),
        ]);
        assert_eq!(missing, QuarkConnectOutcome::Status(STATUS_QUARK_MISSING));

        let ok = evaluate_quark_cookies([
            (".quark.cn", "a".to_owned(), "1".to_owned()),
            ("pan.quark.cn", "__puus".to_owned(), "tok123".to_owned()),
            ("evil.example", "bad".to_owned(), "x".to_owned()),
        ]);
        match ok {
            QuarkConnectOutcome::Complete(res) => {
                assert_eq!(res.provider_id(), "quark");
                assert_eq!(res.credential_kind(), "cookie");
                assert_eq!(res.credential(), "a=1; __puus=tok123");
            }
            other => panic!("expected Complete, got {other:?}"),
        }

        let injected = evaluate_quark_cookies([(
            "pan.quark.cn",
            "__puus".to_owned(),
            "bad\r\nInject: 1".to_owned(),
        )]);
        assert_eq!(injected, QuarkConnectOutcome::Status(STATUS_QUARK_MISSING));
    }

    #[test]
    fn cloud_login_shared_state_takes_result_once() {
        let shared = CloudLoginSharedState::new(CloudProvider::Baidu);
        assert!(shared.take_result().is_none());
        let res = CloudAuthorizationResult::new(CloudProvider::Baidu, "rt-test".to_owned()).unwrap();
        shared.set_result(res);
        assert_eq!(
            shared.take_result().map(|r| r.credential().to_owned()),
            Some("rt-test".to_owned())
        );
        assert!(shared.take_result().is_none());
    }
}
