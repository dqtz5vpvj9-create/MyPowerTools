//! Safe, typed Rust wrappers around macOS Objective-C / AppKit / Foundation / WebKit
//! / libdispatch primitives used by the WKWebView surface host and protected cloud login.
//!
//! Pure-Rust policy and formatting helpers live at the top of this module so they are
//! deterministically unit-testable without live Cocoa windows.

use std::ffi::c_void;
use std::ptr::{self, addr_of};
use std::sync::atomic::{AtomicBool, Ordering};

use block2::Block;
use objc2::rc::{Allocated, Retained};
use objc2::runtime::{AnyObject, Sel};
use objc2::{ClassType, MainThreadMarker, class, msg_send, sel};
use objc2_app_kit::{
    NSApplication, NSEvent, NSEventModifierFlags, NSEventType, NSView,
};
use objc2_foundation::{NSDictionary, NSNumber, NSPoint, NSRect, NSString, NSURL};
use url::Url;

use crate::cloud_auth::{CloudCookieSeed, MAX_OPENLIST_RESPONSE_BYTES};
use crate::policy::{OriginPolicy, WebPrivileges};

/// `WKNavigationActionPolicyCancel` (`NS_ENUM(NSInteger, WKNavigationActionPolicy)`).
pub(super) const WK_NAVIGATION_ACTION_POLICY_CANCEL: isize = 0;
/// `WKNavigationActionPolicyAllow`.
pub(super) const WK_NAVIGATION_ACTION_POLICY_ALLOW: isize = 1;

/// `WKNavigationResponsePolicyCancel` (`NS_ENUM(NSInteger, WKNavigationResponsePolicy)`).
pub(super) const WK_NAVIGATION_RESPONSE_POLICY_CANCEL: isize = 0;
/// `WKNavigationResponsePolicyAllow`.
pub(super) const WK_NAVIGATION_RESPONSE_POLICY_ALLOW: isize = 1;

/// `WKMediaCaptureTypeCamera` (macOS 12.0+).
pub(super) const WK_MEDIA_CAPTURE_CAMERA: isize = 0;
/// `WKMediaCaptureTypeMicrophone` (macOS 12.0+).
pub(super) const WK_MEDIA_CAPTURE_MICROPHONE: isize = 1;
/// `WKMediaCaptureTypeCameraAndMicrophone` (macOS 12.0+).
pub(super) const WK_MEDIA_CAPTURE_CAMERA_AND_MICROPHONE: isize = 2;

/// `WKPermissionDecisionGrant` (macOS 12.0+).
pub(super) const WK_PERMISSION_DECISION_GRANT: isize = 1;
/// `WKPermissionDecisionDeny` (macOS 12.0+).
pub(super) const WK_PERMISSION_DECISION_DENY: isize = 2;

/// `WKUserScriptInjectionTimeAtDocumentStart`.
const WK_USER_SCRIPT_INJECTION_TIME_AT_DOCUMENT_START: isize = 0;

/// `NSJSONWritingFragmentsAllowed` (macOS 10.15+).
const NS_JSON_WRITING_FRAGMENTS_ALLOWED: usize = 1 << 2;

/// `NSViewAutoresizing` flags.
pub(super) const NS_VIEW_WIDTH_SIZABLE: usize = 1 << 1;
pub(super) const NS_VIEW_MIN_Y_MARGIN: usize = 1 << 3;
pub(super) const NS_VIEW_HEIGHT_SIZABLE: usize = 1 << 4;
pub(super) const NS_VIEW_MAX_Y_MARGIN: usize = 1 << 5;

/// `NSBezelStyleRounded` (renamed `NSBezelStylePush` in macOS 14 SDK; value is `1`).
pub(super) const NS_BEZEL_STYLE_ROUNDED: usize = 1;

/// `DISPATCH_PROC_EXIT` from `<dispatch/source.h>`.
const DISPATCH_PROC_EXIT: usize = 0x8000_0000;

/// Message names registered on `WKUserContentController`.
pub(super) const SCRIPT_HANDLER_BRIDGE: &str = "mptBridge";
pub(super) const SCRIPT_HANDLER_HOST: &str = "mptHost";

unsafe extern "C" {
    static _dispatch_source_type_proc: u8;
    static _dispatch_main_q: u8;

    fn dispatch_source_create(
        source_type: *const c_void,
        handle: usize,
        mask: usize,
        queue: *const c_void,
    ) -> *mut c_void;
    fn dispatch_set_context(object: *mut c_void, context: *mut c_void);
    fn dispatch_source_set_event_handler_f(
        source: *mut c_void,
        handler: Option<extern "C" fn(*mut c_void)>,
    );
    fn dispatch_source_set_cancel_handler_f(
        source: *mut c_void,
        handler: Option<extern "C" fn(*mut c_void)>,
    );
    fn dispatch_resume(object: *mut c_void);
    fn dispatch_source_cancel(source: *mut c_void);
    fn dispatch_release(object: *mut c_void);

    static NSHTTPCookieName: *const NSString;
    static NSHTTPCookieValue: *const NSString;
    static NSHTTPCookieDomain: *const NSString;
    static NSHTTPCookiePath: *const NSString;
    static NSHTTPCookieSecure: *const NSString;
}

// ---------------------------------------------------------------------------
// Pure-Rust policy & formatting helpers (unit-testable without Cocoa UI)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum HostMessageKind {
    Shortcut(String),
    FocusMove(String),
}

pub(super) fn parse_host_message_event(kind: &str, value: &str) -> Option<HostMessageKind> {
    match kind {
        "shortcut" => Some(HostMessageKind::Shortcut(value.to_owned())),
        "focusMove" => Some(HostMessageKind::FocusMove(value.to_owned())),
        _ => None,
    }
}

pub(super) fn is_quark_cookie_domain(domain: &str) -> bool {
    let lower = domain.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "pan.quark.cn" | ".pan.quark.cn" | ".quark.cn" | "quark.cn"
    )
}

pub(super) fn is_media_capture_allowed(privileges: WebPrivileges, media_type: isize) -> bool {
    match media_type {
        WK_MEDIA_CAPTURE_CAMERA => privileges.camera,
        WK_MEDIA_CAPTURE_MICROPHONE => privileges.microphone,
        WK_MEDIA_CAPTURE_CAMERA_AND_MICROPHONE => privileges.camera && privileges.microphone,
        _ => false,
    }
}

pub(super) fn navigation_action_policy(
    origin_policy: &OriginPolicy,
    url: Option<&Url>,
    manual_nav_enabled: bool,
    should_download: bool,
    downloads_allowed: bool,
) -> isize {
    if should_download && !downloads_allowed {
        return WK_NAVIGATION_ACTION_POLICY_CANCEL;
    }
    let Some(target) = url else {
        return WK_NAVIGATION_ACTION_POLICY_CANCEL;
    };
    if origin_policy.is_navigation_allowed(target, manual_nav_enabled) {
        WK_NAVIGATION_ACTION_POLICY_ALLOW
    } else {
        WK_NAVIGATION_ACTION_POLICY_CANCEL
    }
}

pub(super) fn navigation_response_policy(
    origin_policy: &OriginPolicy,
    url: Option<&Url>,
    manual_nav_enabled: bool,
    can_show_mime_type: bool,
) -> isize {
    if !can_show_mime_type {
        return WK_NAVIGATION_RESPONSE_POLICY_CANCEL;
    }
    let Some(target) = url else {
        return WK_NAVIGATION_RESPONSE_POLICY_CANCEL;
    };
    if origin_policy.is_navigation_allowed(target, manual_nav_enabled) {
        WK_NAVIGATION_RESPONSE_POLICY_ALLOW
    } else {
        WK_NAVIGATION_RESPONSE_POLICY_CANCEL
    }
}

pub(super) fn format_bridge_receive_js(json: &str) -> String {
    let escaped = json
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029");
    format!("globalThis.__mptReceive && globalThis.__mptReceive({escaped});")
}

pub(super) fn idle_timer_tolerance_secs(idle_secs: u64) -> f64 {
    (idle_secs as f64 * 0.1).clamp(0.0, 1.0)
}

pub(super) fn validate_openlist_http_response(
    status_code: isize,
    has_error: bool,
    body_len: usize,
) -> bool {
    !has_error
        && (200..=299).contains(&status_code)
        && body_len > 0
        && body_len <= MAX_OPENLIST_RESPONSE_BYTES
}

pub(super) fn filter_quark_cookie_pairs<I, S>(cookies: I) -> Vec<(String, String)>
where
    I: IntoIterator<Item = (S, String, String)>,
    S: AsRef<str>,
{
    cookies
        .into_iter()
        .filter(|(domain, _, _)| is_quark_cookie_domain(domain.as_ref()))
        .map(|(_, name, value)| (name, value))
        .collect()
}

// ---------------------------------------------------------------------------
// GCD helpers
// ---------------------------------------------------------------------------

pub(super) fn dispatch_async_main(work: impl FnOnce() + Send + 'static) {
    dispatch2::DispatchQueue::main().exec_async(work);
}

struct ProcExitContext {
    fired: AtomicBool,
    callback: Option<Box<dyn FnOnce() + Send + 'static>>,
}

extern "C" fn on_proc_exit(ctx: *mut c_void) {
    if ctx.is_null() {
        return;
    }
    // SAFETY: `ctx` remains valid until `on_proc_cancel` runs strictly after all
    // invocations of `on_proc_exit` have completed.
    let state = unsafe { &mut *ctx.cast::<ProcExitContext>() };
    if !state.fired.swap(true, Ordering::AcqRel) {
        if let Some(cb) = state.callback.take() {
            cb();
        }
    }
}

extern "C" fn on_proc_cancel(ctx: *mut c_void) {
    if ctx.is_null() {
        return;
    }
    // SAFETY: GCD guarantees the cancel handler runs exactly once after cancellation
    // and after all event handler invocations have finished.
    unsafe {
        drop(Box::from_raw(ctx.cast::<ProcExitContext>()));
    }
}

/// Zero-polling macOS parent-process exit watcher backed by `DISPATCH_SOURCE_TYPE_PROC`.
pub(super) struct ParentExitSource {
    source: Option<*mut c_void>,
}

impl ParentExitSource {
    pub(super) fn start(
        parent_pid: u32,
        on_exit: impl FnOnce() + Send + 'static,
    ) -> Option<Self> {
        if parent_pid == 0 {
            return None;
        }
        // SAFETY: `_dispatch_source_type_proc` and `_dispatch_main_q` are stable Darwin
        // libSystem symbols. `ctx` is transferred to GCD and freed in `on_proc_cancel`.
        unsafe {
            let src = dispatch_source_create(
                addr_of!(_dispatch_source_type_proc).cast::<c_void>(),
                parent_pid as usize,
                DISPATCH_PROC_EXIT,
                addr_of!(_dispatch_main_q).cast::<c_void>(),
            );
            if src.is_null() {
                return None;
            }
            let ctx = Box::into_raw(Box::new(ProcExitContext {
                fired: AtomicBool::new(false),
                callback: Some(Box::new(on_exit)),
            }))
            .cast::<c_void>();
            dispatch_set_context(src, ctx);
            dispatch_source_set_event_handler_f(src, Some(on_proc_exit));
            dispatch_source_set_cancel_handler_f(src, Some(on_proc_cancel));
            dispatch_resume(src);
            Some(Self { source: Some(src) })
        }
    }

    pub(super) fn cancel(&mut self) {
        if let Some(src) = self.source.take() {
            // SAFETY: Cancelling triggers `on_proc_cancel` (which frees `ctx`) and GCD
            // retains the source internally until cancellation completes.
            unsafe {
                dispatch_source_cancel(src);
                dispatch_release(src);
            }
        }
    }
}

impl Drop for ParentExitSource {
    fn drop(&mut self) {
        self.cancel();
    }
}

// ---------------------------------------------------------------------------
// AppKit run loop wake/stop helper
// ---------------------------------------------------------------------------

pub(super) fn stop_app_loop(mtm: MainThreadMarker) {
    let app = NSApplication::sharedApplication(mtm);
    app.stop(None);
    // `stop:` alone does not wake an NSRunLoop blocked waiting for the next NSEvent.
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
    if let Some(event) = wake {
        app.postEvent_atStart(&event, true);
    }
}

// ---------------------------------------------------------------------------
// Foundation conversion helpers
// ---------------------------------------------------------------------------

/// Safely reads an `NSString` pointer into a Rust `String` after verifying class membership.
pub(super) unsafe fn nsstring_to_rust(ptr: *const AnyObject) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    // SAFETY: Caller guarantees `ptr` is either null or a valid Objective-C object.
    let obj = unsafe { &*ptr };
    let is_str: bool = unsafe { msg_send![obj, isKindOfClass: NSString::class()] };
    if !is_str {
        return None;
    }
    let ns_ptr: *const NSString = ptr.cast::<NSString>();
    Some(unsafe { (*ns_ptr).to_string() })
}

/// Safely copies bytes from an `NSData` object pointer into a `Vec<u8>`.
pub(super) unsafe fn nsdata_to_vec(ptr: *const AnyObject) -> Vec<u8> {
    if ptr.is_null() {
        return Vec::new();
    }
    // SAFETY: Caller guarantees `ptr` is null or a valid `NSData` instance.
    let obj = unsafe { &*ptr };
    let len: usize = unsafe { msg_send![obj, length] };
    if len == 0 {
        return Vec::new();
    }
    let bytes: *const c_void = unsafe { msg_send![obj, bytes] };
    if bytes.is_null() {
        return Vec::new();
    }
    unsafe { std::slice::from_raw_parts(bytes.cast::<u8>(), len).to_vec() }
}

/// Extracts a parsed `url::Url` from a nullable `NSURL*`.
pub(super) unsafe fn nsurl_to_url(ptr: *const AnyObject) -> Option<Url> {
    if ptr.is_null() {
        return None;
    }
    // SAFETY: Caller guarantees `ptr` is null or a valid `NSURL`.
    let abs_ptr: *const AnyObject = unsafe { msg_send![&*ptr, absoluteString] };
    let text = unsafe { nsstring_to_rust(abs_ptr) }?;
    Url::parse(&text).ok()
}

/// Extracts a parsed `url::Url` from a nullable `NSURL*` raw string helper.
pub(super) unsafe fn nsurl_to_string(ptr: *const AnyObject) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    // SAFETY: Caller guarantees `ptr` is null or a valid `NSURL`.
    let abs_ptr: *const AnyObject = unsafe { msg_send![&*ptr, absoluteString] };
    unsafe { nsstring_to_rust(abs_ptr) }
}

/// Reads `request.URL` from a `WKNavigationAction*` or `WKFrameInfo*`.
pub(super) unsafe fn request_url_from_holder(holder: *const AnyObject) -> Option<Url> {
    if holder.is_null() {
        return None;
    }
    // SAFETY: Caller passes a valid `WKNavigationAction` or `WKFrameInfo`.
    let req: *const AnyObject = unsafe { msg_send![&*holder, request] };
    if req.is_null() {
        return None;
    }
    let url_ptr: *const AnyObject = unsafe { msg_send![&*req, URL] };
    unsafe { nsurl_to_url(url_ptr) }
}

/// Reads `response.URL` from a `WKNavigationResponse*`.
pub(super) unsafe fn response_url_from_navigation_response(
    nav_response: *const AnyObject,
) -> Option<Url> {
    if nav_response.is_null() {
        return None;
    }
    // SAFETY: Caller passes a valid `WKNavigationResponse`.
    let resp: *const AnyObject = unsafe { msg_send![&*nav_response, response] };
    if resp.is_null() {
        return None;
    }
    let url_ptr: *const AnyObject = unsafe { msg_send![&*resp, URL] };
    unsafe { nsurl_to_url(url_ptr) }
}

/// Reads `WKNavigationAction.request` as a retained `NSURLRequest*` (raw borrowed pointer).
pub(super) unsafe fn navigation_action_request(action: *const AnyObject) -> *const AnyObject {
    if action.is_null() {
        return ptr::null();
    }
    // SAFETY: Caller passes a valid `WKNavigationAction`.
    unsafe { msg_send![&*action, request] }
}

/// Checks `WKNavigationAction.shouldPerformDownload` safely (available macOS 11.3+).
pub(super) unsafe fn navigation_action_should_download(action: *const AnyObject) -> bool {
    if action.is_null() {
        return false;
    }
    // SAFETY: Selector guard prevents unrecognized selector exceptions on older macOS.
    let action_ref = unsafe { &*action };
    let responds: bool =
        unsafe { msg_send![action_ref, respondsToSelector: sel!(shouldPerformDownload)] };
    if !responds {
        return false;
    }
    unsafe { msg_send![action_ref, shouldPerformDownload] }
}

/// Serializes an Objective-C JSON-compatible value (including fragments) into UTF-8 JSON,
/// enforcing `max_bytes`.
pub(super) unsafe fn objc_json_to_string(
    body_ptr: *const AnyObject,
    max_bytes: usize,
) -> Option<String> {
    if body_ptr.is_null() {
        return None;
    }
    // SAFETY: Caller guarantees `body_ptr` is a valid Objective-C object.
    let body = unsafe { &*body_ptr };
    let json_cls = class!(NSJSONSerialization);
    let is_valid_container: bool = unsafe { msg_send![json_cls, isValidJSONObject: body] };
    let allowed = if is_valid_container {
        true
    } else {
        let is_str: bool = unsafe { msg_send![body, isKindOfClass: NSString::class()] };
        let is_num: bool = unsafe { msg_send![body, isKindOfClass: NSNumber::class()] };
        let is_null: bool = unsafe { msg_send![body, isKindOfClass: class!(NSNull)] };
        is_str || is_num || is_null
    };
    if !allowed {
        return None;
    }
    let data: Option<Retained<AnyObject>> = unsafe {
        msg_send![
            json_cls,
            dataWithJSONObject: body,
            options: NS_JSON_WRITING_FRAGMENTS_ALLOWED,
            error: ptr::null_mut::<*mut AnyObject>()
        ]
    };
    let data = data?;
    let bytes = unsafe { nsdata_to_vec(Retained::as_ptr(&data)) };
    if bytes.is_empty() || bytes.len() > max_bytes {
        return None;
    }
    String::from_utf8(bytes).ok()
}

/// Reads a string dictionary entry by key from a nullable `NSDictionary*`.
pub(super) unsafe fn dictionary_string_for_key(
    dict_ptr: *const AnyObject,
    key: &str,
) -> Option<String> {
    if dict_ptr.is_null() {
        return None;
    }
    // SAFETY: Caller guarantees `dict_ptr` is null or a valid Objective-C object.
    let obj = unsafe { &*dict_ptr };
    let is_dict: bool = unsafe { msg_send![obj, isKindOfClass: class!(NSDictionary)] };
    if !is_dict {
        return None;
    }
    let ns_key = NSString::from_str(key);
    let val_ptr: *const AnyObject = unsafe { msg_send![obj, objectForKey: &*ns_key] };
    unsafe { nsstring_to_rust(val_ptr) }
}

/// Constructs an `NSHTTPCookie` matching a `CloudCookieSeed`.
pub(super) fn new_http_cookie(seed: &CloudCookieSeed) -> Option<Retained<AnyObject>> {
    let name_val = NSString::from_str(&seed.name);
    let value_val = NSString::from_str(&seed.value);
    let domain_val = NSString::from_str(&seed.domain);
    let path_val = NSString::from_str(&seed.path);
    let secure_val = NSString::from_str(if seed.secure { "TRUE" } else { "FALSE" });

    // SAFETY: `NSHTTPCookie*` keys are constant Foundation `NSString*` symbols valid for the
    // process lifetime.
    let keys: [&NSString; 5] = unsafe {
        [
            &*NSHTTPCookieName,
            &*NSHTTPCookieValue,
            &*NSHTTPCookieDomain,
            &*NSHTTPCookiePath,
            &*NSHTTPCookieSecure,
        ]
    };
    let values: [&AnyObject; 5] = [
        (&*name_val).as_ref(),
        (&*value_val).as_ref(),
        (&*domain_val).as_ref(),
        (&*path_val).as_ref(),
        (&*secure_val).as_ref(),
    ];
    let props = NSDictionary::<NSString, AnyObject>::from_slices(&keys, &values);
    // SAFETY: Public Foundation factory returning an autoreleased `NSHTTPCookie` or nil.
    unsafe { msg_send![class!(NSHTTPCookie), cookieWithProperties: &*props] }
}

/// Extracts `(domain, name, value)` triples from an `NSArray<NSHTTPCookie *> *`.
pub(super) unsafe fn read_http_cookie_array(array_ptr: *const AnyObject) -> Vec<(String, String, String)> {
    if array_ptr.is_null() {
        return Vec::new();
    }
    // SAFETY: Caller passes a valid `NSArray<NSHTTPCookie *> *` from `getAllCookies:`.
    let array = unsafe { &*array_ptr };
    let count: usize = unsafe { msg_send![array, count] };
    let mut out = Vec::with_capacity(count);
    for idx in 0..count {
        let cookie_ptr: *const AnyObject = unsafe { msg_send![array, objectAtIndex: idx] };
        if cookie_ptr.is_null() {
            continue;
        }
        let cookie = unsafe { &*cookie_ptr };
        let domain_ptr: *const AnyObject = unsafe { msg_send![cookie, domain] };
        let name_ptr: *const AnyObject = unsafe { msg_send![cookie, name] };
        let value_ptr: *const AnyObject = unsafe { msg_send![cookie, value] };
        let domain = unsafe { nsstring_to_rust(domain_ptr) }.unwrap_or_default();
        let name = unsafe { nsstring_to_rust(name_ptr) }.unwrap_or_default();
        let value = unsafe { nsstring_to_rust(value_ptr) }.unwrap_or_default();
        out.push((domain, name, value));
    }
    out
}

// ---------------------------------------------------------------------------
// Typed wrappers over WebKit / AppKit / Foundation objects
// ---------------------------------------------------------------------------

pub(super) struct StatusLabel {
    raw: Retained<AnyObject>,
}

impl StatusLabel {
    pub(super) fn new(frame: NSRect, initial_text: &str) -> Option<Self> {
        // SAFETY: `NSTextField` is created on the main thread via standard AppKit alloc/init.
        unsafe {
            let alloc: Allocated<AnyObject> = msg_send![class!(NSTextField), alloc];
            let raw: Option<Retained<AnyObject>> = msg_send![alloc, initWithFrame: frame];
            let raw = raw?;
            let _: () = msg_send![&*raw, setEditable: false];
            let _: () = msg_send![&*raw, setBordered: false];
            let _: () = msg_send![&*raw, setDrawsBackground: false];
            let clear = objc2_app_kit::NSColor::clearColor();
            let _: () = msg_send![&*raw, setBackgroundColor: &*clear];
            let text = NSString::from_str(initial_text);
            let _: () = msg_send![&*raw, setStringValue: &*text];
            let mask = NS_VIEW_WIDTH_SIZABLE | NS_VIEW_MIN_Y_MARGIN;
            let _: () = msg_send![&*raw, setAutoresizingMask: mask];
            Some(Self { raw })
        }
    }

    pub(super) fn add_to_view(&self, parent: &NSView) {
        // SAFETY: `self.raw` is a live `NSTextField` (subclass of `NSView`).
        unsafe {
            let _: () = msg_send![parent, addSubview: &*self.raw];
        }
    }

    pub(super) fn set_text(&self, text: &str) {
        let ns_text = NSString::from_str(text);
        // SAFETY: `setStringValue:` is safe on the main thread for `NSTextField`.
        unsafe {
            let _: () = msg_send![&*self.raw, setStringValue: &*ns_text];
        }
    }
}

pub(super) struct IdleTimer {
    raw: Retained<AnyObject>,
}

impl IdleTimer {
    pub(super) fn schedule(idle_secs: u64, target: &AnyObject, action: Sel) -> Option<Self> {
        let interval = idle_secs.max(1) as f64;
        // SAFETY: Schedules a one-shot timer on the current (main) run loop. Callers must call
        // `invalidate()` before releasing `target` to break the timer's retain of `target`.
        unsafe {
            let raw: Option<Retained<AnyObject>> = msg_send![
                class!(NSTimer),
                scheduledTimerWithTimeInterval: interval,
                target: target,
                selector: action,
                userInfo: ptr::null::<AnyObject>(),
                repeats: false
            ];
            let raw = raw?;
            let tolerance = idle_timer_tolerance_secs(idle_secs);
            let _: () = msg_send![&*raw, setTolerance: tolerance];
            Some(Self { raw })
        }
    }

    pub(super) fn invalidate(self) {
        // SAFETY: `invalidate` removes the timer from its run loop and releases its target.
        unsafe {
            let _: () = msg_send![&*self.raw, invalidate];
        }
    }
}

pub(super) struct CookieStore {
    raw: Retained<AnyObject>,
}

impl CookieStore {
    pub(super) fn set_cookie(&self, cookie: &AnyObject, completion: &Block<dyn Fn()>) {
        // SAFETY: `WKHTTPCookieStore.setCookie:completionHandler:` invoked on the main thread.
        unsafe {
            let _: () = msg_send![&*self.raw, setCookie: cookie, completionHandler: completion];
        }
    }

    pub(super) fn get_all_cookies(&self, completion: &Block<dyn Fn(*mut AnyObject)>) {
        // SAFETY: `WKHTTPCookieStore.getAllCookies:` invoked on the main thread.
        unsafe {
            let _: () = msg_send![&*self.raw, getAllCookies: completion];
        }
    }
}

pub(super) struct WebViewConfig {
    raw: Retained<AnyObject>,
}

impl WebViewConfig {
    pub(super) fn new_persistent(
        dev_tools: bool,
        handler: &AnyObject,
        bootstrap_script: &str,
    ) -> Option<Self> {
        // SAFETY: Public WebKit configuration APIs invoked on the main thread.
        unsafe {
            let alloc: Allocated<AnyObject> = msg_send![class!(WKWebViewConfiguration), alloc];
            let cfg: Option<Retained<AnyObject>> = msg_send![alloc, init];
            let cfg = cfg?;

            let prefs: Option<Retained<AnyObject>> = msg_send![&*cfg, preferences];
            if let Some(prefs) = prefs {
                let _: () = msg_send![&*prefs, setJavaScriptCanOpenWindowsAutomatically: false];
                if dev_tools {
                    let yes = NSNumber::new_bool(true);
                    let key = NSString::from_str("developerExtrasEnabled");
                    let _: () = msg_send![&*prefs, setValue: &*yes, forKey: &*key];
                }
            }

            let store: Option<Retained<AnyObject>> =
                msg_send![class!(WKWebsiteDataStore), defaultDataStore];
            if let Some(store) = store {
                let _: () = msg_send![&*cfg, setWebsiteDataStore: &*store];
            }

            let ucc_alloc: Allocated<AnyObject> = msg_send![class!(WKUserContentController), alloc];
            let ucc: Option<Retained<AnyObject>> = msg_send![ucc_alloc, init];
            let ucc = ucc?;
            let bridge_name = NSString::from_str(SCRIPT_HANDLER_BRIDGE);
            let host_name = NSString::from_str(SCRIPT_HANDLER_HOST);
            let _: () = msg_send![&*ucc, addScriptMessageHandler: handler, name: &*bridge_name];
            let _: () = msg_send![&*ucc, addScriptMessageHandler: handler, name: &*host_name];

            if !bootstrap_script.is_empty() {
                let source = NSString::from_str(bootstrap_script);
                let script_alloc: Allocated<AnyObject> = msg_send![class!(WKUserScript), alloc];
                let script: Option<Retained<AnyObject>> = msg_send![
                    script_alloc,
                    initWithSource: &*source,
                    injectionTime: WK_USER_SCRIPT_INJECTION_TIME_AT_DOCUMENT_START,
                    forMainFrameOnly: true
                ];
                if let Some(script) = script {
                    let _: () = msg_send![&*ucc, addUserScript: &*script];
                }
            }

            let _: () = msg_send![&*cfg, setUserContentController: &*ucc];
            Some(Self { raw: cfg })
        }
    }

    pub(super) fn new_non_persistent() -> Option<Self> {
        // SAFETY: Isolated private store with JS popups disabled for cloud sign-in.
        unsafe {
            let alloc: Allocated<AnyObject> = msg_send![class!(WKWebViewConfiguration), alloc];
            let cfg: Option<Retained<AnyObject>> = msg_send![alloc, init];
            let cfg = cfg?;

            let prefs: Option<Retained<AnyObject>> = msg_send![&*cfg, preferences];
            if let Some(prefs) = prefs {
                let _: () = msg_send![&*prefs, setJavaScriptCanOpenWindowsAutomatically: false];
            }

            let store: Option<Retained<AnyObject>> =
                msg_send![class!(WKWebsiteDataStore), nonPersistentDataStore];
            let store = store?;
            let _: () = msg_send![&*cfg, setWebsiteDataStore: &*store];
            Some(Self { raw: cfg })
        }
    }
}

pub(super) struct WebView {
    raw: Retained<AnyObject>,
}

impl WebView {
    pub(super) fn new(
        frame: NSRect,
        config: &WebViewConfig,
        delegate: &AnyObject,
        autoresizing_mask: usize,
    ) -> Option<Self> {
        // SAFETY: `WKWebView` created on the main thread with a valid configuration and delegate.
        unsafe {
            let alloc: Allocated<AnyObject> = msg_send![class!(WKWebView), alloc];
            let raw: Option<Retained<AnyObject>> =
                msg_send![alloc, initWithFrame: frame, configuration: &*config.raw];
            let raw = raw?;
            let _: () = msg_send![&*raw, setAutoresizingMask: autoresizing_mask];
            let _: () = msg_send![&*raw, setNavigationDelegate: delegate];
            let _: () = msg_send![&*raw, setUIDelegate: delegate];
            Some(Self { raw })
        }
    }

    pub(super) fn clone_handle(&self) -> Self {
        Self {
            raw: self.raw.clone(),
        }
    }

    pub(super) fn as_object(&self) -> &AnyObject {
        &self.raw
    }

    pub(super) fn add_to_view(&self, parent: &NSView) {
        // SAFETY: `WKWebView` is a subclass of `NSView`.
        unsafe {
            let _: () = msg_send![parent, addSubview: &*self.raw];
        }
    }

    pub(super) fn load_url(&self, url: &Url) -> bool {
        let Some(ns_url) = NSURL::URLWithString(&NSString::from_str(url.as_str())) else {
            return false;
        };
        if url.scheme() == "file" {
            // SAFETY: Scope local file read access strictly to the file's parent directory.
            unsafe {
                let read_root: Option<Retained<NSURL>> =
                    msg_send![&*ns_url, URLByDeletingLastPathComponent];
                let Some(read_root) = read_root else {
                    return false;
                };
                let _: *mut AnyObject = msg_send![
                    &*self.raw,
                    loadFileURL: &*ns_url,
                    allowingReadAccessToURL: &*read_root
                ];
            }
            return true;
        }
        // SAFETY: Standard `NSURLRequest` load on `WKWebView`.
        unsafe {
            let req: Option<Retained<AnyObject>> =
                msg_send![class!(NSURLRequest), requestWithURL: &*ns_url];
            let Some(req) = req else {
                return false;
            };
            let _: *mut AnyObject = msg_send![&*self.raw, loadRequest: &*req];
        }
        true
    }

    pub(super) fn load_raw_request(&self, request: *const AnyObject) {
        if request.is_null() {
            return;
        }
        // SAFETY: Caller passes a valid `NSURLRequest*` (e.g., from `WKNavigationAction`).
        unsafe {
            let _: *mut AnyObject = msg_send![&*self.raw, loadRequest: &*request];
        }
    }

    pub(super) fn reload(&self) {
        // SAFETY: Public `WKWebView` method invoked on the main thread.
        unsafe {
            let _: *mut AnyObject = msg_send![&*self.raw, reload];
        }
    }

    pub(super) fn evaluate_javascript(&self, script: &str) {
        let js = NSString::from_str(script);
        let nil_handler: Option<&Block<dyn Fn(*mut AnyObject, *mut AnyObject)>> = None;
        // SAFETY: Public `WKWebView` method with nullable completion handler.
        unsafe {
            let _: () = msg_send![
                &*self.raw,
                evaluateJavaScript: &*js,
                completionHandler: nil_handler
            ];
        }
    }

    pub(super) fn cookie_store(&self) -> Option<CookieStore> {
        // SAFETY: Navigates `webView.configuration.websiteDataStore.httpCookieStore`.
        unsafe {
            let cfg: Option<Retained<AnyObject>> = msg_send![&*self.raw, configuration];
            let cfg = cfg?;
            let ds: Option<Retained<AnyObject>> = msg_send![&*cfg, websiteDataStore];
            let ds = ds?;
            let store: Option<Retained<AnyObject>> = msg_send![&*ds, httpCookieStore];
            store.map(|raw| CookieStore { raw })
        }
    }

    pub(super) fn teardown(self, remove_script_handlers: bool) {
        // SAFETY: Clear delegates and script message handlers to break retain cycles,
        // stop loads, and detach from superview before dropping `WKWebView`.
        unsafe {
            let nil_obj: *const AnyObject = ptr::null();
            let _: () = msg_send![&*self.raw, setNavigationDelegate: nil_obj];
            let _: () = msg_send![&*self.raw, setUIDelegate: nil_obj];
            if remove_script_handlers {
                let cfg: Option<Retained<AnyObject>> = msg_send![&*self.raw, configuration];
                if let Some(cfg) = cfg {
                    let ucc: Option<Retained<AnyObject>> =
                        msg_send![&*cfg, userContentController];
                    if let Some(ucc) = ucc {
                        let bridge_name = NSString::from_str(SCRIPT_HANDLER_BRIDGE);
                        let host_name = NSString::from_str(SCRIPT_HANDLER_HOST);
                        let _: () =
                            msg_send![&*ucc, removeScriptMessageHandlerForName: &*bridge_name];
                        let _: () =
                            msg_send![&*ucc, removeScriptMessageHandlerForName: &*host_name];
                    }
                }
            }
            let _: () = msg_send![&*self.raw, stopLoading];
            let _: () = msg_send![&*self.raw, removeFromSuperview];
        }
    }
}

pub(super) struct UrlSession {
    raw: Retained<AnyObject>,
}

impl UrlSession {
    pub(super) fn new_ephemeral(timeout_secs: f64, delegate: &AnyObject) -> Option<Self> {
        // SAFETY: Creates an ephemeral `NSURLSession` with no persistent cookies or caches.
        unsafe {
            let cfg: Option<Retained<AnyObject>> = msg_send![
                class!(NSURLSessionConfiguration),
                ephemeralSessionConfiguration
            ];
            let cfg = cfg?;
            let _: () = msg_send![&*cfg, setTimeoutIntervalForRequest: timeout_secs];
            let _: () = msg_send![&*cfg, setTimeoutIntervalForResource: timeout_secs];
            let session: Option<Retained<AnyObject>> = msg_send![
                class!(NSURLSession),
                sessionWithConfiguration: &*cfg,
                delegate: delegate,
                delegateQueue: ptr::null::<AnyObject>()
            ];
            session.map(|raw| Self { raw })
        }
    }

    pub(super) fn clone_handle(&self) -> Self {
        Self {
            raw: self.raw.clone(),
        }
    }

    pub(super) fn start_data_task(
        &self,
        url: &str,
        completion: &Block<dyn Fn(*mut AnyObject, *mut AnyObject, *mut AnyObject)>,
    ) -> bool {
        let Some(ns_url) = NSURL::URLWithString(&NSString::from_str(url)) else {
            return false;
        };
        // SAFETY: Creates and immediately resumes an `NSURLSessionDataTask`.
        unsafe {
            let task: Option<Retained<AnyObject>> = msg_send![
                &*self.raw,
                dataTaskWithURL: &*ns_url,
                completionHandler: completion
            ];
            let Some(task) = task else {
                return false;
            };
            let _: () = msg_send![&*task, resume];
            true
        }
    }

    pub(super) fn finish_tasks_and_invalidate(&self) {
        // SAFETY: `NSURLSession.finishTasksAndInvalidate` is thread-safe and idempotent.
        unsafe {
            let _: () = msg_send![&*self.raw, finishTasksAndInvalidate];
        }
    }

    pub(super) fn invalidate_and_cancel(&self) {
        // SAFETY: `NSURLSession.invalidateAndCancel` is thread-safe and idempotent.
        unsafe {
            let _: () = msg_send![&*self.raw, invalidateAndCancel];
        }
    }
}

/// Checks whether a nullable `NSURLResponse*` is an `NSHTTPURLResponse` and returns its status.
pub(super) unsafe fn http_status_code(response_ptr: *const AnyObject) -> Option<isize> {
    if response_ptr.is_null() {
        return None;
    }
    // SAFETY: Caller guarantees `response_ptr` is null or a valid Objective-C object.
    let obj = unsafe { &*response_ptr };
    let is_http: bool = unsafe { msg_send![obj, isKindOfClass: class!(NSHTTPURLResponse)] };
    if !is_http {
        return None;
    }
    Some(unsafe { msg_send![obj, statusCode] })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quark_cookie_domain_filter_matches_legacy_allowlist() {
        assert!(is_quark_cookie_domain("pan.quark.cn"));
        assert!(is_quark_cookie_domain(".PAN.QUARK.CN"));
        assert!(is_quark_cookie_domain(".quark.cn"));
        assert!(is_quark_cookie_domain("quark.cn"));
        assert!(!is_quark_cookie_domain("evil-quark.cn"));
        assert!(!is_quark_cookie_domain("pan.quark.cn.evil.example"));

        let filtered = filter_quark_cookie_pairs([
            ("pan.quark.cn", "__puus".to_owned(), "v1".to_owned()),
            (".quark.cn", "other".to_owned(), "v2".to_owned()),
            ("evil.example", "bad".to_owned(), "v3".to_owned()),
        ]);
        assert_eq!(
            filtered,
            vec![
                ("__puus".to_owned(), "v1".to_owned()),
                ("other".to_owned(), "v2".to_owned()),
            ]
        );
    }

    #[test]
    fn media_capture_and_navigation_policies_enforce_opt_in_privileges() {
        let mut privs = WebPrivileges::none();
        assert!(!is_media_capture_allowed(privs, WK_MEDIA_CAPTURE_CAMERA));
        assert!(!is_media_capture_allowed(privs, WK_MEDIA_CAPTURE_MICROPHONE));
        assert!(!is_media_capture_allowed(
            privs,
            WK_MEDIA_CAPTURE_CAMERA_AND_MICROPHONE
        ));
        privs.camera = true;
        assert!(is_media_capture_allowed(privs, WK_MEDIA_CAPTURE_CAMERA));
        assert!(!is_media_capture_allowed(privs, WK_MEDIA_CAPTURE_MICROPHONE));
        assert!(!is_media_capture_allowed(
            privs,
            WK_MEDIA_CAPTURE_CAMERA_AND_MICROPHONE
        ));
        privs.microphone = true;
        assert!(is_media_capture_allowed(
            privs,
            WK_MEDIA_CAPTURE_CAMERA_AND_MICROPHONE
        ));
        assert!(!is_media_capture_allowed(privs, 99));

        let trusted = Url::parse("https://panel.example.test/app").unwrap();
        let outside = Url::parse("https://docs.example.test/guide").unwrap();
        let policy = OriginPolicy::normalize_with_source(&trusted, &[]).unwrap();

        assert_eq!(
            navigation_action_policy(&policy, Some(&trusted), false, false, false),
            WK_NAVIGATION_ACTION_POLICY_ALLOW
        );
        assert_eq!(
            navigation_action_policy(&policy, Some(&trusted), false, true, false),
            WK_NAVIGATION_ACTION_POLICY_CANCEL
        );
        assert_eq!(
            navigation_action_policy(&policy, Some(&trusted), false, true, true),
            WK_NAVIGATION_ACTION_POLICY_ALLOW
        );
        assert_eq!(
            navigation_action_policy(&policy, Some(&outside), false, false, false),
            WK_NAVIGATION_ACTION_POLICY_CANCEL
        );
        assert_eq!(
            navigation_action_policy(&policy, Some(&outside), true, false, false),
            WK_NAVIGATION_ACTION_POLICY_ALLOW
        );
        assert_eq!(
            navigation_action_policy(&policy, None, true, false, true),
            WK_NAVIGATION_ACTION_POLICY_CANCEL
        );

        assert_eq!(
            navigation_response_policy(&policy, Some(&trusted), false, true),
            WK_NAVIGATION_RESPONSE_POLICY_ALLOW
        );
        assert_eq!(
            navigation_response_policy(&policy, Some(&trusted), false, false),
            WK_NAVIGATION_RESPONSE_POLICY_CANCEL
        );
        assert_eq!(
            navigation_response_policy(&policy, Some(&outside), false, true),
            WK_NAVIGATION_RESPONSE_POLICY_CANCEL
        );
    }

    #[test]
    fn helpers_escape_js_separators_and_validate_openlist_bounds() {
        let js = format_bridge_receive_js("{\"t\":\"a\u{2028}b\u{2029}c\"}");
        assert!(js.starts_with("globalThis.__mptReceive && globalThis.__mptReceive("));
        assert!(js.contains("\\u2028"));
        assert!(js.contains("\\u2029"));

        assert_eq!(idle_timer_tolerance_secs(1), 0.1);
        assert_eq!(idle_timer_tolerance_secs(60), 1.0);

        assert!(validate_openlist_http_response(200, false, 16));
        assert!(!validate_openlist_http_response(302, false, 16));
        assert!(!validate_openlist_http_response(200, true, 16));
        assert!(!validate_openlist_http_response(200, false, 0));
        assert!(!validate_openlist_http_response(
            200,
            false,
            MAX_OPENLIST_RESPONSE_BYTES + 1
        ));

        assert_eq!(
            parse_host_message_event("shortcut", "Ctrl+K"),
            Some(HostMessageKind::Shortcut("Ctrl+K".to_owned()))
        );
        assert_eq!(
            parse_host_message_event("focusMove", "next"),
            Some(HostMessageKind::FocusMove("next".to_owned()))
        );
        assert_eq!(parse_host_message_event("unknown", "x"), None);
    }
}
