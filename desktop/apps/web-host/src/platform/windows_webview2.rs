//! Windows WebView2 surface host and isolated cloud provider sign-in window.
//!
//! Compiled only on `#[cfg(all(target_os = "windows", feature = "native-webview"))]`.

use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::ffi::c_void;
use std::io;
use std::rc::Rc;
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;
use url::Url;
use webview2_com::Microsoft::Web::WebView2::Win32::{
    COREWEBVIEW2_COLOR, COREWEBVIEW2_MOVE_FOCUS_REASON_NEXT,
    COREWEBVIEW2_MOVE_FOCUS_REASON_PREVIOUS, COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC,
    COREWEBVIEW2_PERMISSION_KIND_CAMERA, COREWEBVIEW2_PERMISSION_KIND_CLIPBOARD_READ,
    COREWEBVIEW2_PERMISSION_KIND_GEOLOCATION, COREWEBVIEW2_PERMISSION_KIND_MICROPHONE,
    COREWEBVIEW2_PERMISSION_KIND_NOTIFICATIONS, COREWEBVIEW2_PERMISSION_STATE_ALLOW,
    COREWEBVIEW2_PERMISSION_STATE_DENY, COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL,
    CreateCoreWebView2EnvironmentWithOptions, ICoreWebView2, ICoreWebView2_2, ICoreWebView2_4,
    ICoreWebView2Controller, ICoreWebView2Controller2, ICoreWebView2Controller4,
    ICoreWebView2Environment, ICoreWebView2Environment5, ICoreWebView2Settings3, ICoreWebView2Settings4,
};
use webview2_com::{
    AddScriptToExecuteOnDocumentCreatedCompletedHandler, BrowserProcessExitedEventHandler,
    CreateCoreWebView2ControllerCompletedHandler, CreateCoreWebView2EnvironmentCompletedHandler,
    DownloadStartingEventHandler, GetCookiesCompletedHandler, MoveFocusRequestedEventHandler,
    NavigationCompletedEventHandler, NavigationStartingEventHandler,
    NewWindowRequestedEventHandler, PermissionRequestedEventHandler, ProcessFailedEventHandler,
    WebMessageReceivedEventHandler, WebResourceRequestedEventHandler, take_pwstr,
};
use windows::Win32::Foundation::{BOOL, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, COLOR_WINDOW, CreateRectRgn, DeleteObject, EndPaint, FillRect, GetSysColorBrush,
    HGDIOBJ, InvalidateRect, PAINTSTRUCT, SetWindowRgn, UpdateWindow,
};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::Shell::SHCreateMemStream;
use windows::Win32::UI::WindowsAndMessaging::{
    CS_HREDRAW, CS_VREDRAW, CW_USEDEFAULT, CreateWindowExW, DefWindowProcW, DestroyWindow,
    DispatchMessageW, GWLP_USERDATA, GetClientRect, GetMessageW, GetParent, GetWindowLongPtrW,
    GetWindowThreadProcessId, HMENU, IDC_ARROW, IsWindow, KillTimer, LoadCursorW, MSG, PM_REMOVE,
    PeekMessageW, PostMessageW, PostQuitMessage, RegisterClassExW, SetParent, SetTimer,
    SetWindowLongPtrW, SetWindowPos, ShowWindow, SW_HIDE, SW_SHOW, SWP_NOACTIVATE, SWP_NOZORDER,
    TranslateMessage, WM_APP, WM_CLOSE, WM_COMMAND, WM_DESTROY, WM_PAINT, WM_SIZE, WM_TIMER,
    WNDCLASSEXW, WS_CHILD, WS_CLIPCHILDREN, WS_CLIPSIBLINGS, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
};
use windows::core::{HSTRING, Interface, PCWSTR, PWSTR, w};

use crate::cli::SurfaceLaunchArgs;
use crate::cloud_auth::{
    BAIDU_HTTP_TIMEOUT, BAIDU_OPENLIST_REQUEST_URL, CloudAuthorizationResult,
    CloudNavigationAction, CloudProvider, EphemeralProfileGuard, MAX_OPENLIST_RESPONSE_BYTES,
    QUARK_LOGIN_URL, classify_cloud_navigation, extract_quark_cookie,
    parse_baidu_login_url_from_openlist,
};
use crate::error::HostError;
use crate::lifecycle::ParentWatcher;
use crate::platform::windows_os::{local_data_root, winhttp_get_no_redirect};
use crate::policy::{PrivacyBoundary, WebPermission, WebPrivileges};
use crate::protocol::{
    HostBounds, HostCommand, HostEvent, SurfaceState, read_bounded_frame,
};
use crate::quick_panel::ExternalFallbackPolicy;
use crate::shortcut::SHORTCUT_FORWARDING_JS;

const WM_APP_COMMAND: u32 = WM_APP + 1;
const WM_APP_PARENT_EXIT: u32 = WM_APP + 2;
const WM_APP_CLOSE_SELF: u32 = WM_APP + 3;
const WM_APP_BAIDU_READY: u32 = WM_APP + 4;
const IDLE_TIMER_ID: usize = 1;
const QUARK_CONNECT_BUTTON_ID: usize = 1001;
const HRESULT_ERROR_FILE_NOT_FOUND: i32 = 0x8007_0002_u32 as i32;
const HRESULT_ERROR_PATH_NOT_FOUND: i32 = 0x8007_0003_u32 as i32;

struct ComGuard {
    should_uninit: bool,
}

impl ComGuard {
    fn init_sta() -> Result<Self, HostError> {
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        if hr.is_err() {
            return Err(HostError::process(
                "Failed to initialize COM apartment for WebView2.",
            ));
        }
        Ok(Self {
            should_uninit: true,
        })
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            unsafe {
                CoUninitialize();
            }
        }
    }
}

struct EventWriter {
    pid: u32,
    lock: Mutex<()>,
}

impl EventWriter {
    fn new() -> Self {
        Self {
            pid: std::process::id(),
            lock: Mutex::new(()),
        }
    }

    fn state(&self, state: SurfaceState, message: &str, phase: &str) {
        let _guard = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        let mut out = io::stdout().lock();
        let _ = HostEvent::state(self.pid, state, message, phase).write_line(&mut out);
    }

    fn shortcut(&self, gesture: &str) {
        let _guard = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        let mut out = io::stdout().lock();
        let _ = HostEvent::shortcut(self.pid, gesture).write_line(&mut out);
    }

    fn focus_move(&self, direction: &str) {
        if let Ok(evt) = HostEvent::focus_move(self.pid, direction) {
            let _guard = self.lock.lock().unwrap_or_else(|p| p.into_inner());
            let mut out = io::stdout().lock();
            let _ = evt.write_line(&mut out);
        }
    }

    fn bridge_request(&self, payload: Value) {
        if let Ok(evt) = HostEvent::bridge_request(self.pid, payload) {
            let _guard = self.lock.lock().unwrap_or_else(|p| p.into_inner());
            let mut out = io::stdout().lock();
            let _ = evt.write_line(&mut out);
        }
    }
}

struct SurfaceStateInner {
    hwnd: HWND,
    args: SurfaceLaunchArgs,
    profile_dir: std::path::PathBuf,
    writer: Arc<EventWriter>,
    env: Option<ICoreWebView2Environment>,
    controller: Option<ICoreWebView2Controller>,
    webview: Option<ICoreWebView2>,
    current_source: Url,
    manual_navigation_enabled: bool,
    manual_nav_flag: Rc<Cell<bool>>,
    controller_ready: bool,
    navigation_ready: bool,
    shell_allows_visibility: bool,
    surface_visible: bool,
    active: bool,
    pinned: bool,
    active_ops: BTreeSet<String>,
    idle_since: Option<Instant>,
    suspended: bool,
    last_error: Option<HostError>,
    cmd_rx: mpsc::Receiver<HostCommand>,
}

impl SurfaceStateInner {
    fn is_retained(&self) -> bool {
        self.active || self.pinned || !self.active_ops.is_empty()
    }

    fn schedule_or_cancel_idle_timer(&mut self) {
        if self.is_retained() || self.controller.is_none() {
            self.idle_since = None;
            unsafe {
                let _ = KillTimer(self.hwnd, IDLE_TIMER_ID);
            }
            return;
        }
        let now = Instant::now();
        if self.idle_since.is_none() {
            self.idle_since = Some(now);
        }
        let elapsed = now.saturating_duration_since(self.idle_since.unwrap());
        let remaining = self.args.idle_suspend_after.saturating_sub(elapsed);
        let ms = remaining.as_millis().clamp(50, u32::MAX as u128) as u32;
        unsafe {
            let _ = SetTimer(self.hwnd, IDLE_TIMER_ID, ms, None);
        }
    }

    fn close_controller(&mut self) {
        self.controller_ready = false;
        self.navigation_ready = false;
        self.surface_visible = false;
        self.webview = None;
        if let Some(controller) = self.controller.take() {
            unsafe {
                let _ = controller.Close();
            }
        }
        self.env = None;
    }

    fn suspend_and_release(&mut self, phase: &str) {
        if self.controller.is_none() {
            return;
        }
        unsafe {
            let _ = KillTimer(self.hwnd, IDLE_TIMER_ID);
        }
        self.idle_since = None;
        self.suspended = true;
        self.close_controller();
        self.writer.state(
            SurfaceState::Suspended,
            "Suspended after idle period to release WebView2 resources.",
            phase,
        );
    }

    fn reveal_if_ready(&mut self) {
        if !self.navigation_ready
            || !self.controller_ready
            || !self.shell_allows_visibility
            || self.surface_visible
        {
            return;
        }
        if let Some(ref controller) = self.controller {
            unsafe {
                let _ = InvalidateRect(self.hwnd, None, true);
                let _ = UpdateWindow(self.hwnd);
                let _ = controller.SetIsVisible(true);
            }
            self.surface_visible = true;
            self.writer.state(SurfaceState::Ready, "", "surface-visible");
        }
    }

    fn hide_surface(&mut self) {
        if let Some(ref controller) = self.controller {
            unsafe {
                let _ = controller.SetIsVisible(false);
            }
        }
        self.surface_visible = false;
        if self.shell_allows_visibility {
            unsafe {
                let _ = InvalidateRect(self.hwnd, None, true);
                let _ = UpdateWindow(self.hwnd);
            }
        }
    }

    fn update_controller_bounds(&self) {
        let Some(ref controller) = self.controller else {
            return;
        };
        let mut rect = RECT::default();
        if unsafe { GetClientRect(self.hwnd, &mut rect) }.is_ok() {
            let bounds = RECT {
                left: 0,
                top: 0,
                right: (rect.right - rect.left).max(1),
                bottom: (rect.bottom - rect.top).max(1),
            };
            unsafe {
                let _ = controller.SetBounds(bounds);
            }
        }
    }

    fn apply_bounds(&mut self, command: HostBounds) {
        let clamped = command.clamped();
        unsafe {
            let _ = SetWindowPos(
                self.hwnd,
                HWND::default(),
                clamped.x,
                clamped.y,
                clamped.width,
                clamped.height,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
            let rgn = CreateRectRgn(
                clamped.clip_x,
                clamped.clip_y,
                clamped.clip_x + clamped.clip_width,
                clamped.clip_y + clamped.clip_height,
            );
            if !rgn.is_invalid() && SetWindowRgn(self.hwnd, rgn, true) == 0 {
                let _ = DeleteObject(HGDIOBJ(rgn.0));
            }
        }
        self.update_controller_bounds();
        if clamped.visible {
            self.shell_allows_visibility = true;
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_SHOW);
            }
            if self.suspended && self.controller.is_none() {
                let _ = self.init_webview();
            } else {
                self.reveal_if_ready();
            }
        } else {
            self.shell_allows_visibility = false;
            self.hide_surface();
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
            }
        }
    }

    fn init_webview(&mut self) -> Result<(), HostError> {
        if self.controller_ready {
            return Ok(());
        }
        self.suspended = false;
        self.writer
            .state(SurfaceState::Loading, "", "initializing");
        std::fs::create_dir_all(&self.profile_dir)?;

        let profile_h = HSTRING::from(self.profile_dir.to_string_lossy().as_ref());
        let env_cell: Rc<RefCell<Option<windows::core::Result<ICoreWebView2Environment>>>> =
            Rc::new(RefCell::new(None));
        let env_done = Rc::new(Cell::new(false));
        let env_cell_cb = Rc::clone(&env_cell);
        let env_done_cb = Rc::clone(&env_done);
        let env_handler = CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(
            move |result, env| {
                let mapped = match (result, env) {
                    (Ok(()), Some(e)) => Ok(e),
                    (Err(err), _) => Err(err),
                    (Ok(()), None) => Err(windows::core::Error::from_win32()),
                };
                *env_cell_cb.borrow_mut() = Some(mapped);
                env_done_cb.set(true);
                Ok(())
            },
        ));
        let create_env_res = unsafe {
            CreateCoreWebView2EnvironmentWithOptions(
                PCWSTR::null(),
                PCWSTR::from_raw(profile_h.as_ptr()),
                None,
                &env_handler,
            )
        };
        if let Err(err) = create_env_res {
            return self.handle_init_error(err);
        }
        if !pump_until(&env_done, Duration::from_secs(20)) {
            return Err(HostError::process("WebView2 environment creation timed out."));
        }
        let env = match env_cell.borrow_mut().take() {
            Some(Ok(env)) => env,
            Some(Err(err)) => return self.handle_init_error(err),
            None => return Err(HostError::process("WebView2 environment was not created.")),
        };

        let ctrl_cell: Rc<RefCell<Option<windows::core::Result<ICoreWebView2Controller>>>> =
            Rc::new(RefCell::new(None));
        let ctrl_done = Rc::new(Cell::new(false));
        let ctrl_cell_cb = Rc::clone(&ctrl_cell);
        let ctrl_done_cb = Rc::clone(&ctrl_done);
        let ctrl_handler = CreateCoreWebView2ControllerCompletedHandler::create(Box::new(
            move |result, ctrl| {
                let mapped = match (result, ctrl) {
                    (Ok(()), Some(c)) => Ok(c),
                    (Err(err), _) => Err(err),
                    (Ok(()), None) => Err(windows::core::Error::from_win32()),
                };
                *ctrl_cell_cb.borrow_mut() = Some(mapped);
                ctrl_done_cb.set(true);
                Ok(())
            },
        ));
        if let Err(err) = unsafe { env.CreateCoreWebView2Controller(self.hwnd, &ctrl_handler) } {
            return self.handle_init_error(err);
        }
        if !pump_until(&ctrl_done, Duration::from_secs(20)) {
            return Err(HostError::process("WebView2 controller creation timed out."));
        }
        let controller = match ctrl_cell.borrow_mut().take() {
            Some(Ok(c)) => c,
            Some(Err(err)) => return self.handle_init_error(err),
            None => return Err(HostError::process("WebView2 controller was not created.")),
        };

        let webview = unsafe { controller.CoreWebView2() }.map_err(|e| self.map_wv_error(e))?;
        let privileges = self.args.privileges;

        if let Ok(ctrl2) = controller.cast::<ICoreWebView2Controller2>() {
            unsafe {
                let _ = ctrl2.SetDefaultBackgroundColor(COREWEBVIEW2_COLOR {
                    A: 255,
                    R: 255,
                    G: 255,
                    B: 255,
                });
            }
        }
        if let Ok(ctrl4) = controller.cast::<ICoreWebView2Controller4>() {
            unsafe {
                let _ = ctrl4.SetAllowExternalDrop(privileges.external_drop);
            }
        }
        unsafe {
            let _ = controller.SetIsVisible(false);
        }

        let settings = unsafe { webview.Settings() }.map_err(|e| self.map_wv_error(e))?;
        unsafe {
            let _ = settings.SetAreDevToolsEnabled(privileges.dev_tools);
            let _ = settings.SetAreDefaultContextMenusEnabled(privileges.context_menu);
            if let Ok(s3)=settings.cast::<ICoreWebView2Settings3>(){let _=s3.SetAreBrowserAcceleratorKeysEnabled(false);}
            let _ = settings.SetAreDefaultScriptDialogsEnabled(privileges.script_dialogs);
            let _ = settings.SetAreHostObjectsAllowed(false);
            let _ = settings.SetIsBuiltInErrorPageEnabled(false);
            // Web messages stay enabled for shortcut forwarding; bridgeRequest events
            // are strictly gated by `privileges.bridge` and origin policy in Rust.
            let _ = settings.SetIsWebMessageEnabled(true);
            let _ = settings.SetIsStatusBarEnabled(false);
            let _ = settings.SetIsZoomControlEnabled(true);
            if let Ok(s4) = settings.cast::<ICoreWebView2Settings4>() {
                let _ = s4.SetIsGeneralAutofillEnabled(privileges.autofill);
                let _ = s4.SetIsPasswordAutosaveEnabled(privileges.password_autosave);
            }
        }

        self.attach_handlers(&env, &controller, &webview, privileges)?;

        let script_h = HSTRING::from(SHORTCUT_FORWARDING_JS);
        let script_handler =
            AddScriptToExecuteOnDocumentCreatedCompletedHandler::create(Box::new(|_, _| Ok(())));
        unsafe {
            let _ = webview.AddScriptToExecuteOnDocumentCreated(
                PCWSTR::from_raw(script_h.as_ptr()),
                &script_handler,
            );
        }

        self.env = Some(env);
        self.controller = Some(controller);
        self.webview = Some(webview.clone());
        self.controller_ready = true;
        self.update_controller_bounds();
        self.writer
            .state(SurfaceState::Loading, "", "controller-ready");

        let source_h = HSTRING::from(self.current_source.as_str());
        unsafe {
            let _ = webview.Navigate(PCWSTR::from_raw(source_h.as_ptr()));
        }
        self.schedule_or_cancel_idle_timer();
        Ok(())
    }

    fn attach_handlers(
        &self,
        env: &ICoreWebView2Environment,
        controller: &ICoreWebView2Controller,
        webview: &ICoreWebView2,
        privileges: WebPrivileges,
    ) -> Result<(), HostError> {
        let policy = self.args.origin_policy.clone();
        self.manual_nav_flag.set(self.manual_navigation_enabled);
        let manual_nav = Rc::clone(&self.manual_nav_flag);
        let policy_nav = policy.clone();
        let writer_nav = Arc::clone(&self.writer);
        let nav_start = NavigationStartingEventHandler::create(Box::new(move |_, args| {
            let Some(args) = args else { return Ok(()) };
            let mut uri_raw = PWSTR::null();
            if unsafe { args.Uri(&mut uri_raw) }.is_err() {
                unsafe {
                    let _ = args.SetCancel(true);
                }
                return Ok(());
            }
            let uri_str = take_pwstr(uri_raw);
            let allowed = Url::parse(&uri_str)
                .ok()
                .is_some_and(|u| policy_nav.is_navigation_allowed(&u, manual_nav.get()));
            if !allowed {
                unsafe {
                    let _ = args.SetCancel(true);
                }
                return Ok(());
            }
            writer_nav.state(SurfaceState::Loading, "", "navigation");
            Ok(())
        }));
        let mut token = Default::default();
        unsafe { webview.add_NavigationStarting(&nav_start, &mut token) }
            .map_err(|e| self.map_wv_error(e))?;

        let hwnd = self.hwnd;
        let writer_done = Arc::clone(&self.writer);
        let nav_done = NavigationCompletedEventHandler::create(Box::new(move |_, args| {
            let Some(args) = args else { return Ok(()) };
            let mut ok = BOOL::default();
            let _ = unsafe { args.IsSuccess(&mut ok) };
            if ok.as_bool() {
                writer_done.state(SurfaceState::Ready, "", "document-ready");
                unsafe {
                    let _ = PostMessageW(hwnd, WM_APP_COMMAND, WPARAM(0), LPARAM(0));
                }
            } else {
                writer_done.state(
                    SurfaceState::Failed,
                    "控制台导航失败。可刷新或在允许的情况下于浏览器中打开。",
                    "navigation-failed",
                );
            }
            Ok(())
        }));
        let mut token = Default::default();
        unsafe { webview.add_NavigationCompleted(&nav_done, &mut token) }
            .map_err(|e| self.map_wv_error(e))?;

        let policy_new = policy.clone();
        let manual_new = Rc::clone(&self.manual_nav_flag);
        let new_win = NewWindowRequestedEventHandler::create(Box::new(move |sender, args| {
            let Some(args) = args else { return Ok(()) };
            unsafe {
                let _ = args.SetHandled(true);
            }
            let Some(wv) = sender else { return Ok(()) };
            let mut uri_raw = PWSTR::null();
            if unsafe { args.Uri(&mut uri_raw) }.is_ok() {
                let uri_str = take_pwstr(uri_raw);
                if let Ok(u) = Url::parse(&uri_str) {
                    if policy_new.is_navigation_allowed(&u, manual_new.get()) {
                        let h = HSTRING::from(u.as_str());
                        unsafe {
                            let _ = wv.Navigate(PCWSTR::from_raw(h.as_ptr()));
                        }
                    }
                }
            }
            Ok(())
        }));
        let mut token = Default::default();
        unsafe { webview.add_NewWindowRequested(&new_win, &mut token) }
            .map_err(|e| self.map_wv_error(e))?;

        let perm_handler = PermissionRequestedEventHandler::create(Box::new(move |_, args| {
            let Some(args) = args else { return Ok(()) };
            let mut kind = Default::default();
            let permission = if unsafe { args.PermissionKind(&mut kind) }.is_ok() {
                match kind {
                    COREWEBVIEW2_PERMISSION_KIND_CAMERA => WebPermission::Camera,
                    COREWEBVIEW2_PERMISSION_KIND_MICROPHONE => WebPermission::Microphone,
                    COREWEBVIEW2_PERMISSION_KIND_GEOLOCATION => WebPermission::Geolocation,
                    COREWEBVIEW2_PERMISSION_KIND_NOTIFICATIONS => WebPermission::Notifications,
                    COREWEBVIEW2_PERMISSION_KIND_CLIPBOARD_READ => WebPermission::ClipboardRead,
                    _ => WebPermission::Other,
                }
            } else {
                WebPermission::Other
            };
            let state = if privileges.permission_allowed(permission) {
                COREWEBVIEW2_PERMISSION_STATE_ALLOW
            } else {
                COREWEBVIEW2_PERMISSION_STATE_DENY
            };
            unsafe {
                let _ = args.SetState(state);
            }
            Ok(())
        }));
        let mut token = Default::default();
        unsafe { webview.add_PermissionRequested(&perm_handler, &mut token) }
            .map_err(|e| self.map_wv_error(e))?;

        if let Ok(wv4) = webview.cast::<ICoreWebView2_4>() {
            let allow_downloads = privileges.downloads;
            let dl_handler = DownloadStartingEventHandler::create(Box::new(move |_, args| {
                if !allow_downloads {
                    if let Some(args) = args {
                        unsafe {
                            let _ = args.SetCancel(true);
                        }
                    }
                }
                Ok(())
            }));
            let mut token = Default::default();
            unsafe {
                let _ = wv4.add_DownloadStarting(&dl_handler, &mut token);
            }
        }

        unsafe {
            webview.AddWebResourceRequestedFilter(w!("*"), COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL)
        }
        .map_err(|e| self.map_wv_error(e))?;

        let env_res = env.clone();
        let policy_res = policy.clone();
        let manual_res = Rc::clone(&self.manual_nav_flag);
        let res_handler = WebResourceRequestedEventHandler::create(Box::new(move |_, args| {
            let Some(args) = args else { return Ok(()) };
            let Ok(req) = (unsafe { args.Request() }) else {
                return Ok(());
            };
            let mut uri_raw = PWSTR::null();
            if unsafe { req.Uri(&mut uri_raw) }.is_err() {
                return Ok(());
            }
            let uri_str = take_pwstr(uri_raw);
            let allowed = Url::parse(&uri_str)
                .ok()
                .is_some_and(|u| policy_res.is_resource_allowed(&u, manual_res.get()));
            if allowed {
                return Ok(());
            }
            if let Some(empty_stream) = unsafe { SHCreateMemStream(Some(&[])) } {
                if let Ok(resp) = unsafe {
                    env_res.CreateWebResourceResponse(
                        &empty_stream,
                        403,
                        w!("Blocked by MyPowerTools Web Surface origin policy"),
                        w!("Content-Type: text/plain; charset=utf-8"),
                    )
                } {
                    unsafe {
                        let _ = args.SetResponse(&resp);
                    }
                }
            }
            Ok(())
        }));
        let mut token = Default::default();
        unsafe { webview.add_WebResourceRequested(&res_handler, &mut token) }
            .map_err(|e| self.map_wv_error(e))?;

        let writer_fail = Arc::clone(&self.writer);
        let hwnd_fail = self.hwnd;
        let fail_handler = ProcessFailedEventHandler::create(Box::new(move |_, _| {
            writer_fail.state(
                SurfaceState::Failed,
                "WebView2 进程异常退出。可刷新页面后重试。",
                "webview-process-failed",
            );
            unsafe {
                let _ = PostMessageW(hwnd_fail, WM_APP_CLOSE_SELF, WPARAM(0), LPARAM(0));
            }
            Ok(())
        }));
        let mut token = Default::default();
        unsafe { webview.add_ProcessFailed(&fail_handler, &mut token) }
            .map_err(|e| self.map_wv_error(e))?;

        let policy_msg = policy;
        let writer_msg = Arc::clone(&self.writer);
        let bridge_enabled = privileges.bridge;
        let msg_handler = WebMessageReceivedEventHandler::create(Box::new(move |_, args| {
            let Some(args) = args else { return Ok(()) };
            let mut src_raw = PWSTR::null();
            if unsafe { args.Source(&mut src_raw) }.is_err() {
                return Ok(());
            }
            let src_str = take_pwstr(src_raw);
            let Ok(src_url) = Url::parse(&src_str) else {
                return Ok(());
            };
            if !policy_msg.is_bridge_origin_allowed(&src_url) {
                return Ok(());
            }
            let mut json_raw = PWSTR::null();
            if unsafe { args.WebMessageAsJson(&mut json_raw) }.is_err() {
                return Ok(());
            }
            let json_str = take_pwstr(json_raw);
            if json_str.len() > crate::protocol::MAXIMUM_FRAME_LENGTH {
                return Ok(());
            }
            if let Ok(value) = serde_json::from_str::<Value>(&json_str) {
                if let Some(shortcut) = value.as_object().and_then(|o| o.get("__mptShortcut")) {
                    if let Ok(raw_shortcut) = serde_json::to_string(shortcut) {
                        writer_msg.shortcut(&raw_shortcut);
                    }
                    return Ok(());
                }
                if bridge_enabled {
                    writer_msg.bridge_request(value);
                }
            }
            Ok(())
        }));
        let mut token = Default::default();
        unsafe { webview.add_WebMessageReceived(&msg_handler, &mut token) }
            .map_err(|e| self.map_wv_error(e))?;

        let writer_focus = Arc::clone(&self.writer);
        let focus_handler = MoveFocusRequestedEventHandler::create(Box::new(move |_, args| {
            let Some(args) = args else { return Ok(()) };
            let mut reason = Default::default();
            if unsafe { args.Reason(&mut reason) }.is_err() {
                return Ok(());
            }
            let direction = if reason == COREWEBVIEW2_MOVE_FOCUS_REASON_NEXT {
                "next"
            } else if reason == COREWEBVIEW2_MOVE_FOCUS_REASON_PREVIOUS {
                "previous"
            } else {
                return Ok(());
            };
            unsafe {
                let _ = args.SetHandled(true);
            }
            writer_focus.focus_move(direction);
            Ok(())
        }));
        let mut token = Default::default();
        unsafe { controller.add_MoveFocusRequested(&focus_handler, &mut token) }
            .map_err(|e| self.map_wv_error(e))?;

        Ok(())
    }

    fn handle_init_error(&mut self, err: windows::core::Error) -> Result<(), HostError> {
        let host_err = self.map_wv_error(err);
        self.close_controller();
        let state = if matches!(host_err, HostError::Unavailable(_)) {
            SurfaceState::Unavailable
        } else {
            SurfaceState::Failed
        };
        self.writer.state(state, &host_err.message(), host_err.phase());
        self.last_error = Some(host_err.clone());
        Err(host_err)
    }

    fn map_wv_error(&self, err: windows::core::Error) -> HostError {
        let code = err.code().0;
        if code == HRESULT_ERROR_FILE_NOT_FOUND || code == HRESULT_ERROR_PATH_NOT_FOUND {
            HostError::unavailable(
                "此电脑尚未安装 Microsoft Edge WebView2 Runtime。可在允许的情况下于系统浏览器中打开。",
            )
        } else {
            HostError::process(
                "独立 WebView2 宿主初始化失败。Shell 仍可继续使用。",
            )
        }
    }

    fn drain_commands(&mut self) {
        while let Ok(cmd) = self.cmd_rx.try_recv() {
            match cmd {
                HostCommand::Bounds(bounds) => self.apply_bounds(bounds),
                HostCommand::Reload => {
                    if let Some(wv) = self.webview.clone() {
                        self.navigation_ready = false;
                        self.hide_surface();
                        self.writer.state(SurfaceState::Loading, "", "reload");
                        unsafe {
                            let _ = wv.Reload();
                        }
                    } else {
                        let _ = self.init_webview();
                    }
                }
                HostCommand::Navigate { source } => {
                    if let Ok(target) = Url::parse(&source) {
                        let in_allowlist = self.args.origin_policy.is_bridge_origin_allowed(&target);
                        let manual_ok = self.args.privileges.manual_navigation
                            && matches!(target.scheme(), "http" | "https");
                        if in_allowlist || manual_ok {
                            self.current_source = target.clone();
                            self.manual_navigation_enabled = !in_allowlist && manual_ok;
                            self.manual_nav_flag.set(self.manual_navigation_enabled);
                            if let Some(wv) = self.webview.clone() {
                                self.navigation_ready = false;
                                self.hide_surface();
                                self.writer.state(SurfaceState::Loading, "", "navigate");
                                let h = HSTRING::from(target.as_str());
                                unsafe {
                                    let _ = wv.Navigate(PCWSTR::from_raw(h.as_ptr()));
                                }
                            } else {
                                let _ = self.init_webview();
                            }
                        }
                    }
                }
                HostCommand::Focus { direction } => {
                    if let Some(ref ctrl) = self.controller {
                        let reason = match direction.as_str() {
                            "next" => COREWEBVIEW2_MOVE_FOCUS_REASON_NEXT,
                            "previous" => COREWEBVIEW2_MOVE_FOCUS_REASON_PREVIOUS,
                            _ => COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC,
                        };
                        unsafe {
                            let _ = ctrl.MoveFocus(reason);
                        }
                    }
                }
                HostCommand::BridgeResponse { payload } => {
                    if self.args.privileges.bridge {
                        if let Some(wv) = self.webview.clone() {
                            if let Ok(raw) = serde_json::to_string(&payload) {
                                let h = HSTRING::from(raw);
                                unsafe {
                                    let _ = wv.PostWebMessageAsJson(PCWSTR::from_raw(h.as_ptr()));
                                }
                            }
                        }
                    }
                }
                HostCommand::SetActive { active } => {
                    self.active = active;
                    if active && self.controller.is_none() {
                        let _ = self.init_webview();
                    }
                    self.schedule_or_cancel_idle_timer();
                }
                HostCommand::SetPinned { pinned } => {
                    self.pinned = pinned;
                    self.schedule_or_cancel_idle_timer();
                }
                HostCommand::SetOperationActive {
                    operation_id,
                    active,
                } => {
                    if active {
                        self.active_ops.insert(operation_id);
                    } else {
                        self.active_ops.remove(&operation_id);
                    }
                    self.schedule_or_cancel_idle_timer();
                }
                HostCommand::Activity => {
                    if !self.is_retained() && self.controller.is_some() {
                        self.idle_since = Some(Instant::now());
                        self.schedule_or_cancel_idle_timer();
                    }
                }
                HostCommand::Suspend => {
                    if !self.is_retained() {
                        self.suspend_and_release("manual-suspend");
                    }
                }
                HostCommand::Resume => {
                    if self.controller.is_none() {
                        let _ = self.init_webview();
                    }
                }
                HostCommand::OpenExternal => {
                    if let Ok(url) = ExternalFallbackPolicy::evaluate(
                        self.args.surface_kind,
                        self.args.allow_external_fallback,
                        &self.current_source,
                    ) {
                        let _ = crate::platform::windows_os::open_external_url(&url);
                    }
                }
                HostCommand::Shutdown => {
                    unsafe {
                        let _ = PostMessageW(self.hwnd, WM_CLOSE, WPARAM(0), LPARAM(0));
                    }
                }
            }
        }
        self.reveal_if_ready();
    }

    fn on_idle_timer(&mut self) {
        if self.is_retained() || self.controller.is_none() {
            unsafe {
                let _ = KillTimer(self.hwnd, IDLE_TIMER_ID);
            }
            return;
        }
        if let Some(idle_since) = self.idle_since {
            if Instant::now().saturating_duration_since(idle_since) >= self.args.idle_suspend_after {
                self.suspend_and_release("idle-suspended");
                return;
            }
        }
        self.schedule_or_cancel_idle_timer();
    }
}

pub(crate) fn run_surface(args: SurfaceLaunchArgs) -> Result<(), HostError> {
    let _com = ComGuard::init_sta()?;
    let data_root = local_data_root()?;
    let privacy =
        PrivacyBoundary::for_tool(&data_root, "WebView2", &args.tool_id, args.surface_kind)?;
    let profile_dir = privacy
        .persistent_profile_dir
        .ok_or_else(|| HostError::policy_violation("Missing isolated WebView2 profile dir."))?;

    let hinstance = unsafe { HINSTANCE(GetModuleHandleW(None).map_err(|_| HostError::process("GetModuleHandleW failed."))?.0) };
    let class_name = w!("MptWebHostSurfaceWindow");
    register_window_class(class_name, hinstance, surface_wndproc)?;

    let (parent_hwnd, style, initial_visible) = match args.parent_hwnd {
        Some(raw) => {
            let parent = HWND(raw as *mut c_void);
            if !unsafe { IsWindow(parent) }.as_bool() {
                return Err(HostError::policy_violation(
                    "The Shell parent window is unavailable.",
                ));
            }
            let mut actual_pid = 0u32;
            unsafe { GetWindowThreadProcessId(parent, Some(&mut actual_pid)) };
            if actual_pid != args.parent_pid || actual_pid == unsafe { GetCurrentProcessId() } {
                return Err(HostError::policy_violation(
                    "The Shell parent window identity did not match the launch contract.",
                ));
            }
            (parent, WS_CHILD | WS_CLIPCHILDREN | WS_CLIPSIBLINGS, false)
        }
        None => (
            HWND::default(),
            WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN | WS_CLIPSIBLINGS,
            true,
        ),
    };

    let hwnd = unsafe {
        CreateWindowExW(
            Default::default(),
            class_name,
            w!("MyPowerTools Web Panel"),
            style,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            if parent_hwnd.0.is_null() { 1024 } else { 1 },
            if parent_hwnd.0.is_null() { 720 } else { 1 },
            parent_hwnd,
            None,
            hinstance,
            None,
        )
    }
    .map_err(|_| HostError::process("Failed to create WebHost window."))?;

    if !parent_hwnd.0.is_null() {
        if unsafe { GetParent(hwnd) }.ok() != Some(parent_hwnd) {
            unsafe {
                let _ = SetParent(hwnd, parent_hwnd);
            }
        }
        if unsafe { GetParent(hwnd) }.ok() != Some(parent_hwnd) {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            return Err(HostError::process(
                "WebHost could not attach its child window to the Shell window.",
            ));
        }
    }

    let writer = Arc::new(EventWriter::new());
    writer.state(SurfaceState::Loading, "", "attached");

    let (cmd_tx, cmd_rx) = mpsc::channel::<HostCommand>();
    let hwnd_raw = hwnd.0 as usize;
    let writer_stdin = Arc::clone(&writer);
    let _stdin_thread = thread::Builder::new()
        .name("mpt-web-stdin".to_owned())
        .spawn(move || {
            let mut stdin = io::stdin().lock();
            loop {
                match read_bounded_frame(&mut stdin) {
                    Ok(Some(line)) => {
                        if let Some(cmd) = HostCommand::parse_line(&line) {
                            let is_shutdown = matches!(cmd, HostCommand::Shutdown);
                            if cmd_tx.send(cmd).is_ok() {
                                unsafe {
                                    let _ = PostMessageW(
                                        HWND(hwnd_raw as *mut c_void),
                                        WM_APP_COMMAND,
                                        WPARAM(0),
                                        LPARAM(0),
                                    );
                                }
                            }
                            if is_shutdown {
                                break;
                            }
                        }
                    }
                    Ok(None) => break,
                    Err(err) => {
                        writer_stdin.state(
                            SurfaceState::Failed,
                            &err.message(),
                            "protocol-frame-too-large",
                        );
                        break;
                    }
                }
            }
            unsafe {
                let _ = PostMessageW(
                    HWND(hwnd_raw as *mut c_void),
                    WM_APP_PARENT_EXIT,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        });

    let _parent_watcher = ParentWatcher::start_system(args.parent_pid, move || unsafe {
        let _ = PostMessageW(
            HWND(hwnd_raw as *mut c_void),
            WM_APP_PARENT_EXIT,
            WPARAM(0),
            LPARAM(0),
        );
    })?;

    let initial_source = args.source.clone();
    let initial_pinned = args.pinned;
    let state = Box::new(RefCell::new(SurfaceStateInner {
        hwnd,
        args,
        profile_dir,
        writer,
        env: None,
        controller: None,
        webview: None,
        current_source: initial_source,
        manual_navigation_enabled: false,
        manual_nav_flag: Rc::new(Cell::new(false)),
        controller_ready: false,
        navigation_ready: false,
        shell_allows_visibility: initial_visible,
        surface_visible: false,
        active: true,
        pinned: initial_pinned,
        active_ops: BTreeSet::new(),
        idle_since: None,
        suspended: false,
        last_error: None,
        cmd_rx,
    }));
    let state_ptr = Box::into_raw(state);
    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, state_ptr as isize);
    }

    if initial_visible {
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOW);
        }
    }

    let init_err = {
        let st = unsafe { &*state_ptr };
        let res = st.borrow_mut().init_webview();
        res.err()
    };
    if let Some(err) = init_err {
        unsafe {
            let _ = DestroyWindow(hwnd);
            let _ = Box::from_raw(state_ptr);
        }
        return Err(err);
    }

    run_message_loop();

    let final_err = unsafe {
        let boxed = Box::from_raw(state_ptr);
        let err = boxed.borrow().last_error.clone();
        boxed.borrow_mut().close_controller();
        err
    };
    match final_err {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

struct CloudLoginState {
    hwnd: HWND,
    status_hwnd: HWND,
    provider: CloudProvider,
    profile: Option<EphemeralProfileGuard>,
    controller: Option<ICoreWebView2Controller>,
    webview: Option<ICoreWebView2>,
    result: Option<CloudAuthorizationResult>,
    completed: bool,
    baidu_rx: Option<mpsc::Receiver<Result<Url, HostError>>>,
}

impl CloudLoginState {
    fn set_status(&self, text: &str) {
        let h = HSTRING::from(text);
        unsafe {
            let _ = windows::Win32::UI::WindowsAndMessaging::SetWindowTextW(
                self.status_hwnd,
                PCWSTR::from_raw(h.as_ptr()),
            );
        }
    }

    fn close_controller(&mut self) {
        self.webview = None;
        if let Some(controller) = self.controller.take() {
            unsafe {
                let _ = controller.Close();
            }
        }
    }

    fn complete(&mut self, result: CloudAuthorizationResult) {
        if self.completed {
            return;
        }
        self.completed = true;
        self.result = Some(result);
        unsafe {
            let _ = PostMessageW(self.hwnd, WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    }

    fn layout_children(&self) {
        let mut rect = RECT::default();
        if unsafe { GetClientRect(self.hwnd, &mut rect) }.is_err() {
            return;
        }
        let width = (rect.right - rect.left).max(1);
        let height = (rect.bottom - rect.top).max(1);
        let top_h = 52;
        let bottom_h = if self.provider == CloudProvider::Quark {
            52
        } else {
            0
        };
        let web_h = (height - top_h - bottom_h).max(1);
        unsafe {
            let _ = SetWindowPos(
                self.status_hwnd,
                HWND::default(),
                0,
                0,
                width,
                top_h,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
        if let Some(ref ctrl) = self.controller {
            unsafe {
                let _ = ctrl.SetBounds(RECT {
                    left: 0,
                    top: top_h,
                    right: width,
                    bottom: top_h + web_h,
                });
            }
        }
    }
}

pub(crate) fn run_cloud_login(
    provider: CloudProvider,
) -> Result<Option<CloudAuthorizationResult>, HostError> {
    let _com = ComGuard::init_sta()?;
    let data_root = local_data_root()?;
    let profile = EphemeralProfileGuard::create_under(&data_root)?;

    let hinstance = unsafe { HINSTANCE(GetModuleHandleW(None).map_err(|_| HostError::process("GetModuleHandleW failed."))?.0) };
    let class_name = w!("MptWebHostCloudLoginWindow");
    register_window_class(class_name, hinstance, cloud_login_wndproc)?;

    let title_h = HSTRING::from(provider.window_title());
    let hwnd = unsafe {
        CreateWindowExW(
            Default::default(),
            class_name,
            PCWSTR::from_raw(title_h.as_ptr()),
            WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN | WS_VISIBLE,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            1040,
            800,
            HWND::default(),
            None,
            hinstance,
            None,
        )
    }
    .map_err(|_| HostError::cloud_login("Failed to create cloud login window."))?;

    let status_text = w!("请在网盘页面登录。MPT 不会读取你的密码。");
    let status_hwnd = unsafe {
        CreateWindowExW(
            Default::default(),
            w!("STATIC"),
            status_text,
            WS_CHILD | WS_VISIBLE,
            0,
            0,
            1040,
            52,
            hwnd,
            None,
            hinstance,
            None,
        )
    }
    .map_err(|_| HostError::cloud_login("Failed to create status label."))?;

    let button_hwnd = if provider == CloudProvider::Quark {
        Some(
            unsafe {
                CreateWindowExW(
                    Default::default(),
                    w!("BUTTON"),
                    w!("已登录，连接此账号"),
                    WS_CHILD | WS_VISIBLE,
                    0,
                    700,
                    1040,
                    52,
                    hwnd,
                    HMENU(QUARK_CONNECT_BUTTON_ID as *mut c_void),
                    hinstance,
                    None,
                )
            }
            .map_err(|_| HostError::cloud_login("Failed to create connect button."))?,
        )
    } else {
        None
    };

    let profile_path_h = HSTRING::from(profile.path().to_string_lossy().as_ref());
    let state_ptr = Box::into_raw(Box::new(RefCell::new(CloudLoginState {
        hwnd,
        status_hwnd,
        provider,
        profile: Some(profile),
        controller: None,
        webview: None,
        result: None,
        completed: false,
        baidu_rx: None,
    })));
    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, state_ptr as isize);
    }

    let env_cell: Rc<RefCell<Option<ICoreWebView2Environment>>> = Rc::new(RefCell::new(None));
    let env_done = Rc::new(Cell::new(false));
    let env_cell_cb = Rc::clone(&env_cell);
    let env_done_cb = Rc::clone(&env_done);
    let env_handler =
        CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(move |res, env| {
            if res.is_ok() {
                *env_cell_cb.borrow_mut() = env;
            }
            env_done_cb.set(true);
            Ok(())
        }));
    unsafe {
        let _ = CreateCoreWebView2EnvironmentWithOptions(
            PCWSTR::null(),
            PCWSTR::from_raw(profile_path_h.as_ptr()),
            None,
            &env_handler,
        );
    }
    if !pump_until(&env_done, Duration::from_secs(20)) {
        unsafe {
            let _ = DestroyWindow(hwnd);
            let _ = Box::from_raw(state_ptr);
        }
        return Err(HostError::cloud_login("WebView2 environment timed out."));
    }
    let Some(env) = env_cell.borrow_mut().take() else {
        unsafe {
            let _ = DestroyWindow(hwnd);
            let _ = Box::from_raw(state_ptr);
        }
        return Err(HostError::cloud_login("Failed to initialize WebView2."));
    };

    if let Ok(env5) = env.cast::<ICoreWebView2Environment5>() {
        let cleanup_path = unsafe { (*state_ptr).borrow().profile.as_ref().map(|p| p.path().to_path_buf()) };
        let exit_handler = BrowserProcessExitedEventHandler::create(Box::new(move |_, _| {
            if let Some(ref p) = cleanup_path {
                let _ = std::fs::remove_dir_all(p);
            }
            Ok(())
        }));
        let mut token = Default::default();
        unsafe {
            let _ = env5.add_BrowserProcessExited(&exit_handler, &mut token);
        }
    }

    let ctrl_cell: Rc<RefCell<Option<ICoreWebView2Controller>>> = Rc::new(RefCell::new(None));
    let ctrl_done = Rc::new(Cell::new(false));
    let ctrl_cell_cb = Rc::clone(&ctrl_cell);
    let ctrl_done_cb = Rc::clone(&ctrl_done);
    let ctrl_handler =
        CreateCoreWebView2ControllerCompletedHandler::create(Box::new(move |res, ctrl| {
            if res.is_ok() {
                *ctrl_cell_cb.borrow_mut() = ctrl;
            }
            ctrl_done_cb.set(true);
            Ok(())
        }));
    unsafe {
        let _ = env.CreateCoreWebView2Controller(hwnd, &ctrl_handler);
    }
    if !pump_until(&ctrl_done, Duration::from_secs(20)) {
        unsafe {
            let _ = DestroyWindow(hwnd);
            let _ = Box::from_raw(state_ptr);
        }
        return Err(HostError::cloud_login("WebView2 controller timed out."));
    }
    let Some(controller) = ctrl_cell.borrow_mut().take() else {
        unsafe {
            let _ = DestroyWindow(hwnd);
            let _ = Box::from_raw(state_ptr);
        }
        return Err(HostError::cloud_login("Failed to create login WebView2."));
    };

    let webview = unsafe { controller.CoreWebView2() }
        .map_err(|_| HostError::cloud_login("CoreWebView2 unavailable."))?;
    unsafe {
        if let Ok(ctrl4) = controller.cast::<ICoreWebView2Controller4>() {
            let _ = ctrl4.SetAllowExternalDrop(false);
        }
        let settings = webview.Settings().map_err(|_| HostError::cloud_login("Settings unavailable."))?;
        let _ = settings.SetAreDevToolsEnabled(false);
        let _ = settings.SetIsWebMessageEnabled(false);
        let _ = settings.SetAreDefaultContextMenusEnabled(false);
        if let Ok(s3)=settings.cast::<ICoreWebView2Settings3>(){let _=s3.SetAreBrowserAcceleratorKeysEnabled(false);}
        let _ = settings.SetAreDefaultScriptDialogsEnabled(false);
        let _ = settings.SetAreHostObjectsAllowed(false);
        if let Ok(s4) = settings.cast::<ICoreWebView2Settings4>() {
            let _ = s4.SetIsPasswordAutosaveEnabled(false);
            let _ = s4.SetIsGeneralAutofillEnabled(false);
        }
    }

    let state_addr = state_ptr as usize;
    let nav_handler = NavigationStartingEventHandler::create(Box::new(move |_, args| {
        let Some(args) = args else { return Ok(()) };
        let mut uri_raw = PWSTR::null();
        if unsafe { args.Uri(&mut uri_raw) }.is_err() {
            unsafe {
                let _ = args.SetCancel(true);
            }
            return Ok(());
        }
        let uri_str = take_pwstr(uri_raw);
        let st = unsafe { &*(state_addr as *const RefCell<CloudLoginState>) };
        match classify_cloud_navigation(provider, &uri_str) {
            CloudNavigationAction::Allow => {}
            CloudNavigationAction::Cancel => unsafe {
                let _ = args.SetCancel(true);
            },
            CloudNavigationAction::Complete(result) => {
                unsafe {
                    let _ = args.SetCancel(true);
                }
                st.borrow_mut().complete(result);
            }
            CloudNavigationAction::Failed(msg) => {
                unsafe {
                    let _ = args.SetCancel(true);
                }
                st.borrow().set_status(msg);
            }
        }
        Ok(())
    }));
    let mut token = Default::default();
    unsafe {
        let _ = webview.add_NavigationStarting(&nav_handler, &mut token);
    }

    if let Some(btn) = button_hwnd {
        let mut rect = RECT::default();
        if unsafe { GetClientRect(hwnd, &mut rect) }.is_ok() {
            unsafe {
                let _ = SetWindowPos(
                    btn,
                    HWND::default(),
                    0,
                    (rect.bottom - rect.top - 52).max(0),
                    (rect.right - rect.left).max(1),
                    52,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
        }
    }

    {
        let mut st = unsafe { (*state_ptr).borrow_mut() };
        st.controller = Some(controller);
        st.webview = Some(webview.clone());
        st.layout_children();
    }

    match provider {
        CloudProvider::Quark => {
            let h = HSTRING::from(QUARK_LOGIN_URL);
            unsafe {
                let _ = webview.Navigate(PCWSTR::from_raw(h.as_ptr()));
            }
        }
        CloudProvider::Baidu => {
            let (tx, rx) = mpsc::channel::<Result<Url, HostError>>();
            unsafe {
                (*state_ptr).borrow_mut().baidu_rx = Some(rx);
            }
            let hwnd_raw = hwnd.0 as usize;
            let _ = thread::Builder::new()
                .name("mpt-web-baidu-init".to_owned())
                .spawn(move || {
                    let result = Url::parse(BAIDU_OPENLIST_REQUEST_URL)
                        .map_err(|_| HostError::cloud_login("Invalid OpenList request URL."))
                        .and_then(|req_url| {
                            winhttp_get_no_redirect(
                                &req_url,
                                BAIDU_HTTP_TIMEOUT,
                                MAX_OPENLIST_RESPONSE_BYTES,
                            )
                        })
                        .and_then(|body| parse_baidu_login_url_from_openlist(&body));
                    if tx.send(result).is_ok() {
                        unsafe {
                            let _ = PostMessageW(
                                HWND(hwnd_raw as *mut c_void),
                                WM_APP_BAIDU_READY,
                                WPARAM(0),
                                LPARAM(0),
                            );
                        }
                    }
                });
        }
    }

    run_message_loop();

    let mut boxed = unsafe { Box::from_raw(state_ptr) };
    let result = {
        let st = boxed.get_mut();
        st.close_controller();
        if let Some(mut profile) = st.profile.take() {
            profile.cleanup_now();
        }
        st.result.take()
    };
    Ok(result)
}

fn connect_quark_cookies(state_ptr: *const RefCell<CloudLoginState>) {
    let webview = {
        let st = unsafe { (*state_ptr).borrow() };
        st.webview.clone()
    };
    let Some(wv) = webview else { return };
    let Ok(wv2) = wv.cast::<ICoreWebView2_2>() else {
        return;
    };
    let Ok(cm) = (unsafe { wv2.CookieManager() }) else {
        return;
    };
    let state_addr = state_ptr as usize;
    let url_h = HSTRING::from("https://pan.quark.cn");
    let handler = GetCookiesCompletedHandler::create(Box::new(move |res, list| {
        let st = unsafe { &*(state_addr as *const RefCell<CloudLoginState>) };
        if res.is_err() {
            st.borrow()
                .set_status("无法取得登录结果，请关闭窗口后重试。");
            return Ok(());
        }
        let Some(list) = list else {
            st.borrow()
                .set_status("请先在夸克页面完成登录，再连接此账号。");
            return Ok(());
        };
        let mut count = 0u32;
        let _ = unsafe { list.Count(&mut count) };
        let mut cookies = Vec::with_capacity(count as usize);
        for i in 0..count {
            if let Ok(c) = unsafe { list.GetValueAtIndex(i) } {
                let mut n = PWSTR::null();
                let mut v = PWSTR::null();
                if unsafe { c.Name(&mut n) }.is_ok() && unsafe { c.Value(&mut v) }.is_ok() {
                    cookies.push((take_pwstr(n), take_pwstr(v)));
                }
            }
        }
        match extract_quark_cookie(&cookies) {
            Some(header) => match CloudAuthorizationResult::new(CloudProvider::Quark, header) {
                Ok(result) => st.borrow_mut().complete(result),
                Err(_) => st
                    .borrow()
                    .set_status("无法取得登录结果，请关闭窗口后重试。"),
            },
            None => st
                .borrow()
                .set_status("请先在夸克页面完成登录，再连接此账号。"),
        }
        Ok(())
    }));
    unsafe {
        let _ = cm.GetCookies(PCWSTR::from_raw(url_h.as_ptr()), &handler);
    }
}

fn register_window_class(
    class_name: PCWSTR,
    hinstance: HINSTANCE,
    wndproc: unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT,
) -> Result<(), HostError> {
    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(wndproc),
        hInstance: hinstance,
        hCursor: unsafe { LoadCursorW(HINSTANCE::default(), IDC_ARROW).unwrap_or_default() },
        hbrBackground: unsafe { GetSysColorBrush(COLOR_WINDOW) },
        lpszClassName: class_name,
        ..Default::default()
    };
    let atom = unsafe { RegisterClassExW(&wc) };
    if atom == 0 {
        // Class may already be registered in the same process.
    }
    Ok(())
}

fn run_message_loop() {
    let mut msg = MSG::default();
    loop {
        let status = unsafe { GetMessageW(&mut msg, HWND::default(), 0, 0) };
        if status.0 <= 0 {
            break;
        }
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

fn pump_until(done: &Cell<bool>, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    let mut msg = MSG::default();
    while !done.get() && Instant::now() < deadline {
        while unsafe { PeekMessageW(&mut msg, HWND::default(), 0, 0, PM_REMOVE) }.as_bool() {
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        if done.get() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    done.get()
}

unsafe extern "system" fn surface_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const RefCell<SurfaceStateInner>;
    match msg {
        WM_SIZE if !ptr.is_null() => {
            unsafe { (*ptr).borrow().update_controller_bounds() };
            LRESULT(0)
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = unsafe { BeginPaint(hwnd, &mut ps) };
            let brush = unsafe { GetSysColorBrush(COLOR_WINDOW) };
            unsafe {
                let _ = FillRect(hdc, &ps.rcPaint, brush);
                let _ = EndPaint(hwnd, &ps);
            }
            LRESULT(0)
        }
        WM_APP_COMMAND if !ptr.is_null() => {
            unsafe { (*ptr).borrow_mut().drain_commands() };
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == IDLE_TIMER_ID && !ptr.is_null() => {
            unsafe { (*ptr).borrow_mut().on_idle_timer() };
            LRESULT(0)
        }
        WM_APP_PARENT_EXIT | WM_APP_CLOSE_SELF => {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            if !ptr.is_null() {
                unsafe { (*ptr).borrow_mut().close_controller() };
                unsafe {
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                }
            }
            unsafe {
                PostQuitMessage(0);
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

unsafe extern "system" fn cloud_login_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const RefCell<CloudLoginState>;
    match msg {
        WM_SIZE if !ptr.is_null() => {
            unsafe { (*ptr).borrow().layout_children() };
            LRESULT(0)
        }
        WM_APP_BAIDU_READY if !ptr.is_null() => {
            let (rx, webview, provider) = {
                let mut st = unsafe { (*ptr).borrow_mut() };
                (st.baidu_rx.take(), st.webview.clone(), st.provider)
            };
            if let (Some(rx), Some(webview)) = (rx, webview) {
                match rx.try_recv() {
                    Ok(Ok(login_url)) => {
                        if let Ok(wv2) = webview.cast::<ICoreWebView2_2>() {
                            if let Ok(cm) = unsafe { wv2.CookieManager() } {
                                for seed in provider.initial_cookies() {
                                    let name_h = HSTRING::from(seed.name.as_str());
                                    let val_h = HSTRING::from(seed.value.as_str());
                                    let dom_h = HSTRING::from(seed.domain.as_str());
                                    let path_h = HSTRING::from(seed.path.as_str());
                                    if let Ok(cookie) = unsafe {
                                        cm.CreateCookie(
                                            PCWSTR::from_raw(name_h.as_ptr()),
                                            PCWSTR::from_raw(val_h.as_ptr()),
                                            PCWSTR::from_raw(dom_h.as_ptr()),
                                            PCWSTR::from_raw(path_h.as_ptr()),
                                        )
                                    } {
                                        unsafe {
                                            let _ = cookie.SetIsSecure(seed.secure);
                                            let _ = cm.AddOrUpdateCookie(&cookie);
                                        }
                                    }
                                }
                            }
                        }
                        unsafe {
                            (*ptr)
                                .borrow()
                                .set_status("请确认百度授权页面的应用及权限。授权由 OpenList 提供。");
                        }
                        let h = HSTRING::from(login_url.as_str());
                        unsafe {
                            let _ = webview.Navigate(PCWSTR::from_raw(h.as_ptr()));
                        }
                    }
                    _ => unsafe {
                        (*ptr)
                            .borrow()
                            .set_status("无法打开网盘登录，请关闭窗口后重试。");
                    },
                }
            }
            LRESULT(0)
        }
        WM_COMMAND if !ptr.is_null() && (wparam.0 & 0xffff) == QUARK_CONNECT_BUTTON_ID => {
            connect_quark_cookies(ptr);
            LRESULT(0)
        }
        WM_CLOSE => {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            if !ptr.is_null() {
                unsafe { (*ptr).borrow_mut().close_controller() };
                unsafe {
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                }
            }
            unsafe {
                PostQuitMessage(0);
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}
