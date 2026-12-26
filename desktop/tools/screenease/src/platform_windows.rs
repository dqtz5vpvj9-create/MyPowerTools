//! Native Windows gamma-ramp display driver (`SetDeviceGammaRamp`), click-through layered
//! overlay window worker (`MsgWaitForMultipleObjectsEx`, event-driven display/power/session
//! watch with hardened shutdown), and lazy STA global hotkey service (`RegisterHotKey`).

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::c_void;
use std::mem::size_of;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::display::{
    BrokerOperationResult, DisplayChangeCallback, DisplayProfileIntent, DisplayService,
    DisplaySnapshot, DisplayWriterStatus, OverlayService,
};
use crate::gamma::{GammaRamp, build_gamma_ramp, build_identity_ramp};
use crate::integration::{
    HotkeyDiagnostic, HotkeyPressCallback, HotkeyService, HotkeySyncItem,
    WIN32_HTTRANSPARENT, WIN32_MA_NOACTIVATE, WIN32_WM_CLOSE, WIN32_WM_MOUSEACTIVATE,
    WIN32_WM_NCHITTEST, WIN32_WM_QUERYENDSESSION, is_session_ending_message,
    is_valid_overlay_rect, parse_hotkey_gesture, should_handle_display_message,
    validate_and_plan_hotkeys, win32_overlay_create_style, win32_overlay_ex_style,
};
use crate::shared::{
    MAX_BRIGHTNESS, MAX_KELVIN, MIN_BRIGHTNESS, MIN_KELVIN, overlay_alpha_byte, overlay_color_ref,
};
use crate::state::{OverlaySettings, OverlayState};

const SM_REMOTESESSION: i32 = 0x1000;
const MONITORINFOF_PRIMARY: u32 = 1;
const WS_EX_TOOLWINDOW: u32 = 0x0000_0080;
const WS_POPUP: u32 = 0x8000_0000;
const LWA_ALPHA: u32 = 0x0000_0002;
const SWP_NOACTIVATE: u32 = 0x0010;
const SWP_SHOWWINDOW: u32 = 0x0040;
const PM_NOREMOVE: u32 = 0x0000;
const PM_REMOVE: u32 = 0x0001;
const GWLP_USERDATA: i32 = -21;
const WM_PAINT: u32 = 0x000F;
const WM_ERASEBKGND: u32 = 0x0014;
const WM_HOTKEY: u32 = 0x0312;
const WM_APP_COMMAND: u32 = 0x8001;
const QS_ALLINPUT: u32 = 0x04FF;
const MWMO_INPUTAVAILABLE: u32 = 0x0004;
const WAIT_FAILED: u32 = u32::MAX;
const INFINITE: u32 = u32::MAX;
const HWND_TOPMOST: *mut c_void = (-1_isize) as *mut c_void;
const ERROR_HOTKEY_ALREADY_REGISTERED: u32 = 1409;
const INITIAL_HOTKEY_ID: i32 = 0x4D50;
const OVERLAY_REPLY_TIMEOUT: Duration = Duration::from_secs(3);
const HOTKEY_REPLY_TIMEOUT: Duration = Duration::from_secs(3);

type Hwnd = *mut c_void;
type Hdc = *mut c_void;
type Handle = *mut c_void;
type WndProc = unsafe extern "system" fn(Hwnd, u32, usize, isize) -> isize;
type MonitorEnumProc = unsafe extern "system" fn(Handle, Hdc, *mut Rect, isize) -> i32;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Rect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

#[repr(C)]
struct MonitorInfo {
    cb_size: u32,
    rc_monitor: Rect,
    rc_work: Rect,
    dw_flags: u32,
}

#[repr(C)]
struct MonitorInfoExW {
    cb_size: u32,
    rc_monitor: Rect,
    rc_work: Rect,
    dw_flags: u32,
    sz_device: [u16; 32],
}

#[repr(C)]
struct NativeGammaRamp {
    red: [u16; 256],
    green: [u16; 256],
    blue: [u16; 256],
}

#[repr(C)]
struct WndClassExW {
    cb_size: u32,
    style: u32,
    lpfn_wnd_proc: Option<WndProc>,
    cb_cls_extra: i32,
    cb_wnd_extra: i32,
    h_instance: Handle,
    h_icon: Handle,
    h_cursor: Handle,
    hbr_background: Handle,
    lpsz_menu_name: *const u16,
    lpsz_class_name: *const u16,
    h_icon_sm: Handle,
}

#[repr(C)]
#[derive(Default)]
struct Point {
    x: i32,
    y: i32,
}

#[repr(C)]
#[derive(Default)]
struct Msg {
    hwnd: Hwnd,
    message: u32,
    w_param: usize,
    l_param: isize,
    time: u32,
    pt: Point,
}

#[repr(C)]
struct PaintStruct {
    hdc: Hdc,
    f_erase: i32,
    rc_paint: Rect,
    f_restore: i32,
    f_inc_update: i32,
    rgb_reserved: [u8; 32],
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetModuleHandleW(lp_module_name: *const u16) -> Handle;
    fn GetLastError() -> u32;
    fn GetCurrentThreadId() -> u32;
    fn CreateEventW(
        lp_event_attributes: *mut c_void,
        b_manual_reset: i32,
        b_initial_state: i32,
        lp_name: *const u16,
    ) -> Handle;
    fn SetEvent(h_event: Handle) -> i32;
    fn CloseHandle(h_object: Handle) -> i32;
}

#[link(name = "user32")]
unsafe extern "system" {
    fn EnumDisplayMonitors(
        hdc: Hdc,
        lprc_clip: *const Rect,
        lpfn_enum: MonitorEnumProc,
        dw_data: isize,
    ) -> i32;
    fn GetMonitorInfoW(h_monitor: Handle, lpmi: *mut c_void) -> i32;
    fn GetSystemMetrics(n_index: i32) -> i32;
    fn GetDC(hwnd: Hwnd) -> Hdc;
    fn ReleaseDC(hwnd: Hwnd, hdc: Hdc) -> i32;
    fn RegisterClassExW(lpwcx: *const WndClassExW) -> u16;
    fn UnregisterClassW(lp_class_name: *const u16, h_instance: Handle) -> i32;
    fn CreateWindowExW(
        dw_ex_style: u32,
        lp_class_name: *const u16,
        lp_window_name: *const u16,
        dw_style: u32,
        x: i32,
        y: i32,
        n_width: i32,
        n_height: i32,
        hwnd_parent: Hwnd,
        h_menu: Handle,
        h_instance: Handle,
        lp_param: *mut c_void,
    ) -> Hwnd;
    fn DestroyWindow(hwnd: Hwnd) -> i32;
    fn SetLayeredWindowAttributes(hwnd: Hwnd, cr_key: u32, b_alpha: u8, dw_flags: u32) -> i32;
    fn SetWindowPos(
        hwnd: Hwnd,
        hwnd_insert_after: Hwnd,
        x: i32,
        y: i32,
        cx: i32,
        cy: i32,
        u_flags: u32,
    ) -> i32;
    fn PeekMessageW(
        lp_msg: *mut Msg,
        hwnd: Hwnd,
        w_msg_filter_min: u32,
        w_msg_filter_max: u32,
        w_remove_msg: u32,
    ) -> i32;
    fn GetMessageW(
        lp_msg: *mut Msg,
        hwnd: Hwnd,
        w_msg_filter_min: u32,
        w_msg_filter_max: u32,
    ) -> i32;
    fn PostThreadMessageW(id_thread: u32, msg: u32, w_param: usize, l_param: isize) -> i32;
    fn PostQuitMessage(n_exit_code: i32);
    fn TranslateMessage(lp_msg: *const Msg) -> i32;
    fn DispatchMessageW(lp_msg: *const Msg) -> isize;
    fn DefWindowProcW(hwnd: Hwnd, msg: u32, w_param: usize, l_param: isize) -> isize;
    fn InvalidateRect(hwnd: Hwnd, lp_rect: *const Rect, b_erase: i32) -> i32;
    fn BeginPaint(hwnd: Hwnd, lp_paint: *mut PaintStruct) -> Hdc;
    fn EndPaint(hwnd: Hwnd, lp_paint: *const PaintStruct) -> i32;
    fn GetClientRect(hwnd: Hwnd, lp_rect: *mut Rect) -> i32;
    fn FillRect(hdc: Hdc, lprc: *const Rect, hbr: Handle) -> i32;
    fn MsgWaitForMultipleObjectsEx(
        n_count: u32,
        p_handles: *const Handle,
        dw_milliseconds: u32,
        dw_wake_mask: u32,
        dw_flags: u32,
    ) -> u32;
    fn RegisterHotKey(hwnd: Hwnd, id: i32, fs_modifiers: u32, vk: u32) -> i32;
    fn UnregisterHotKey(hwnd: Hwnd, id: i32) -> i32;
    #[cfg(target_pointer_width = "64")]
    fn SetWindowLongPtrW(hwnd: Hwnd, n_index: i32, dw_new_long: isize) -> isize;
    #[cfg(target_pointer_width = "64")]
    fn GetWindowLongPtrW(hwnd: Hwnd, n_index: i32) -> isize;
    #[cfg(not(target_pointer_width = "64"))]
    fn SetWindowLongW(hwnd: Hwnd, n_index: i32, dw_new_long: i32) -> i32;
    #[cfg(not(target_pointer_width = "64"))]
    fn GetWindowLongW(hwnd: Hwnd, n_index: i32) -> i32;
}

#[link(name = "gdi32")]
unsafe extern "system" {
    fn CreateDCW(
        pwsz_driver: *const u16,
        pwsz_device: *const u16,
        psz_port: *const u16,
        pdm: *const c_void,
    ) -> Hdc;
    fn DeleteDC(hdc: Hdc) -> i32;
    fn SetDeviceGammaRamp(hdc: Hdc, lp_ramp: *const NativeGammaRamp) -> i32;
    fn CreateSolidBrush(color: u32) -> Handle;
    fn DeleteObject(ho: Handle) -> i32;
}

#[cfg(target_pointer_width = "64")]
unsafe fn set_user_data(hwnd: Hwnd, value: isize) {
    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, value);
    }
}

#[cfg(not(target_pointer_width = "64"))]
unsafe fn set_user_data(hwnd: Hwnd, value: isize) {
    unsafe {
        SetWindowLongW(hwnd, GWLP_USERDATA, value as i32);
    }
}

#[cfg(target_pointer_width = "64")]
unsafe fn get_user_data(hwnd: Hwnd) -> isize {
    unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) }
}

#[cfg(not(target_pointer_width = "64"))]
unsafe fn get_user_data(hwnd: Hwnd) -> isize {
    unsafe { GetWindowLongW(hwnd, GWLP_USERDATA) as isize }
}

fn to_wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

fn from_wide_nul(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

#[derive(Debug, Clone)]
struct NativeMonitor {
    device_name: String,
    left: i32,
    top: i32,
    width: i32,
    height: i32,
    primary: bool,
}

unsafe extern "system" fn enum_monitor_ex_cb(
    monitor: Handle,
    _hdc: Hdc,
    _rect: *mut Rect,
    data: isize,
) -> i32 {
    let out = unsafe { &mut *(data as *mut Vec<NativeMonitor>) };
    let mut info = MonitorInfoExW {
        cb_size: size_of::<MonitorInfoExW>() as u32,
        rc_monitor: Rect::default(),
        rc_work: Rect::default(),
        dw_flags: 0,
        sz_device: [0; 32],
    };
    if unsafe { GetMonitorInfoW(monitor, (&raw mut info).cast::<c_void>()) } != 0 {
        let name = from_wide_nul(&info.sz_device);
        if !name.trim().is_empty()
            && !out
                .iter()
                .any(|existing| existing.device_name.eq_ignore_ascii_case(&name))
        {
            out.push(NativeMonitor {
                device_name: name,
                left: info.rc_monitor.left,
                top: info.rc_monitor.top,
                width: info.rc_monitor.right - info.rc_monitor.left,
                height: info.rc_monitor.bottom - info.rc_monitor.top,
                primary: (info.dw_flags & MONITORINFOF_PRIMARY) != 0,
            });
        }
    }
    1
}

fn enumerate_native_monitors() -> Vec<NativeMonitor> {
    let mut monitors: Vec<NativeMonitor> = Vec::new();
    let ptr = (&raw mut monitors) as isize;
    unsafe {
        EnumDisplayMonitors(null_mut(), null(), enum_monitor_ex_cb, ptr);
    }
    monitors
}

unsafe extern "system" fn enum_monitor_rect_cb(
    monitor: Handle,
    _hdc: Hdc,
    _rect: *mut Rect,
    data: isize,
) -> i32 {
    let out = unsafe { &mut *(data as *mut Vec<Rect>) };
    let mut info = MonitorInfo {
        cb_size: size_of::<MonitorInfo>() as u32,
        rc_monitor: Rect::default(),
        rc_work: Rect::default(),
        dw_flags: 0,
    };
    if unsafe { GetMonitorInfoW(monitor, (&raw mut info).cast::<c_void>()) } != 0 {
        out.push(info.rc_monitor);
    }
    1
}

fn enumerate_monitor_rects() -> Vec<Rect> {
    let mut rects: Vec<Rect> = Vec::new();
    let ptr = (&raw mut rects) as isize;
    unsafe {
        EnumDisplayMonitors(null_mut(), null(), enum_monitor_rect_cb, ptr);
    }
    rects
}

fn create_display_dc(device_name: &str, failures: &mut Vec<String>) -> Hdc {
    let driver = to_wide("DISPLAY");
    let device = to_wide(device_name);
    let dc = unsafe { CreateDCW(driver.as_ptr(), device.as_ptr(), null(), null()) };
    if !dc.is_null() {
        return dc;
    }
    let first_err = unsafe { GetLastError() };
    let dc = unsafe { CreateDCW(device.as_ptr(), null(), null(), null()) };
    if dc.is_null() {
        let second_err = unsafe { GetLastError() };
        failures.push(format!(
            "{device_name}: CreateDC(DISPLAY) failed with Win32 error {first_err}; CreateDC(device) failed with Win32 error {second_err}."
        ));
    }
    dc
}

fn to_native_ramp(ramp: &GammaRamp) -> NativeGammaRamp {
    NativeGammaRamp {
        red: ramp.red,
        green: ramp.green,
        blue: ramp.blue,
    }
}

pub struct WindowsGammaDisplayService {
    terminal_offset: AtomicI32,
}

impl WindowsGammaDisplayService {
    pub fn new() -> Self {
        Self {
            terminal_offset: AtomicI32::new(0),
        }
    }

    fn apply_ramp(
        &self,
        display_id: &str,
        ramp: &NativeGammaRamp,
        reset: bool,
    ) -> BrokerOperationResult {
        let monitors = enumerate_native_monitors();
        let targets: Vec<&NativeMonitor> = monitors
            .iter()
            .filter(|m| {
                display_id.eq_ignore_ascii_case("all")
                    || m.device_name.eq_ignore_ascii_case(display_id)
            })
            .collect();

        if targets.is_empty() {
            if display_id.eq_ignore_ascii_case("all") {
                let desktop_dc = unsafe { GetDC(null_mut()) };
                if desktop_dc.is_null() {
                    return BrokerOperationResult {
                        success: false,
                        state: "display-not-found".to_owned(),
                        message: "Windows exposed no monitor target or desktop device context."
                            .to_owned(),
                    };
                }
                let ok = unsafe { SetDeviceGammaRamp(desktop_dc, ramp) } != 0;
                let err = unsafe { GetLastError() };
                unsafe {
                    ReleaseDC(null_mut(), desktop_dc);
                }
                let action = if reset { "reset" } else { "applied" };
                return if ok {
                    BrokerOperationResult {
                        success: true,
                        state: action.to_owned(),
                        message: format!("ScreenEase {action} the Windows desktop gamma ramp."),
                    }
                } else {
                    BrokerOperationResult {
                        success: false,
                        state: "write-failed".to_owned(),
                        message: format!(
                            "SetDeviceGammaRamp failed on the desktop device context with Win32 error {err}."
                        ),
                    }
                };
            }
            return BrokerOperationResult {
                success: false,
                state: "display-not-found".to_owned(),
                message: format!("Display target '{display_id}' was not found."),
            };
        }

        let mut failures = Vec::new();
        let mut success_count = 0usize;
        for target in &targets {
            let dc = create_display_dc(&target.device_name, &mut failures);
            if dc.is_null() {
                continue;
            }
            let ok = unsafe { SetDeviceGammaRamp(dc, ramp) } != 0;
            let err = unsafe { GetLastError() };
            unsafe {
                DeleteDC(dc);
            }
            if ok {
                success_count += 1;
            } else {
                failures.push(format!(
                    "{}: SetDeviceGammaRamp failed with Win32 error {err}.",
                    target.device_name
                ));
            }
        }
        let action = if reset { "reset" } else { "applied" };
        if success_count == targets.len() {
            BrokerOperationResult {
                success: true,
                state: action.to_owned(),
                message: format!(
                    "ScreenEase {action} the Windows gamma ramp on {success_count} display device(s)."
                ),
            }
        } else {
            BrokerOperationResult {
                success: false,
                state: "partial-failure".to_owned(),
                message: format!(
                    "ScreenEase {action} the gamma ramp on {success_count}/{} display device(s). {}",
                    targets.len(),
                    failures.join(" ")
                ),
            }
        }
    }
}

impl DisplayService for WindowsGammaDisplayService {
    fn list_displays(&self) -> Vec<DisplaySnapshot> {
        enumerate_native_monitors()
            .into_iter()
            .map(|m| DisplaySnapshot {
                id: m.device_name.clone(),
                name: m.device_name,
                state: "connected".to_owned(),
                width: m.width,
                height: m.height,
                refresh_rate_hz: 0,
                orientation: if m.width >= m.height {
                    "landscape".to_owned()
                } else {
                    "portrait".to_owned()
                },
                primary: m.primary,
                detail: format!(
                    "Bounds {},{} {}x{}; Windows gamma-ramp target",
                    m.left, m.top, m.width, m.height
                ),
            })
            .collect()
    }

    fn writer_status(&self) -> DisplayWriterStatus {
        if unsafe { GetSystemMetrics(SM_REMOTESESSION) } != 0 {
            return DisplayWriterStatus {
                available: false,
                state: "remote-session".to_owned(),
                message:
                    "Windows gamma-ramp writes are unavailable in the current Remote Desktop session."
                        .to_owned(),
            };
        }
        let displays = enumerate_native_monitors();
        if displays.is_empty() {
            let desktop_dc = unsafe { GetDC(null_mut()) };
            if desktop_dc.is_null() {
                return DisplayWriterStatus {
                    available: false,
                    state: "unavailable".to_owned(),
                    message: "Windows reported no local display device or desktop device context."
                        .to_owned(),
                };
            }
            unsafe {
                ReleaseDC(null_mut(), desktop_dc);
            }
            return DisplayWriterStatus {
                available: true,
                state: "ready".to_owned(),
                message: "Windows gamma-ramp writer can address the desktop device context."
                    .to_owned(),
            };
        }
        let mut writable = 0usize;
        let mut failures = Vec::new();
        for display in &displays {
            let dc = create_display_dc(&display.device_name, &mut failures);
            if dc.is_null() {
                continue;
            }
            writable += 1;
            unsafe {
                DeleteDC(dc);
            }
        }
        if writable > 0 {
            DisplayWriterStatus {
                available: true,
                state: "ready".to_owned(),
                message: format!(
                    "Windows gamma-ramp writer can address {writable} local display device(s)."
                ),
            }
        } else {
            DisplayWriterStatus {
                available: false,
                state: "unavailable".to_owned(),
                message: if failures.is_empty() {
                    "No display device context is available.".to_owned()
                } else {
                    failures.join("; ")
                },
            }
        }
    }

    fn apply_profile(&self, intent: &DisplayProfileIntent) -> BrokerOperationResult {
        if unsafe { GetSystemMetrics(SM_REMOTESESSION) } != 0 {
            return BrokerOperationResult {
                success: false,
                state: "remote-session".to_owned(),
                message: "ScreenEase retained the logical effect; Windows blocked gamma-ramp writes in this Remote Desktop session.".to_owned(),
            };
        }
        let temperature = intent
            .color_temperature
            .unwrap_or(6500)
            .clamp(MIN_KELVIN, MAX_KELVIN);
        let brightness = intent
            .brightness
            .unwrap_or(100)
            .clamp(MIN_BRIGHTNESS, MAX_BRIGHTNESS);
        let offset = self
            .terminal_offset
            .fetch_add(1, Ordering::Relaxed)
            .rem_euclid(3);
        let ramp = to_native_ramp(&build_gamma_ramp(temperature, brightness, offset));
        self.apply_ramp(&intent.display_id, &ramp, false)
    }

    fn reset(&self) -> Option<BrokerOperationResult> {
        if unsafe { GetSystemMetrics(SM_REMOTESESSION) } != 0 {
            return Some(BrokerOperationResult {
                success: true,
                state: "logical-only".to_owned(),
                message: "ScreenEase effect was disabled; the Remote Desktop session exposes no local gamma ramp to reset.".to_owned(),
            });
        }
        let ramp = to_native_ramp(&build_identity_ramp());
        Some(self.apply_ramp("all", &ramp, true))
    }
}

// =========================================================================
// Click-through layered overlay window worker (event-driven, zero polling)
// =========================================================================

thread_local! {
    static WORKER_OVERLAY_WINDOWS: RefCell<Vec<usize>> = const { RefCell::new(Vec::new()) };
    static WORKER_NOTIFICATION_HWND: RefCell<usize> = const { RefCell::new(0) };
    static WORKER_DISPLAY_CALLBACK: RefCell<Option<DisplayChangeCallback>> = const { RefCell::new(None) };
    static WORKER_SESSION_END_CALLBACK: RefCell<Option<DisplayChangeCallback>> = const { RefCell::new(None) };
}

static OVERLAY_CLASS_SEQ: AtomicU64 = AtomicU64::new(1);

/// Reference-counted Win32 event handle so `CloseHandle` can never race with `SetEvent` or
/// `MsgWaitForMultipleObjectsEx` during bounded shutdown.
struct OwnedEvent(Handle);
unsafe impl Send for OwnedEvent {}
unsafe impl Sync for OwnedEvent {}

impl Drop for OwnedEvent {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

enum OverlayCommand {
    Apply {
        settings: OverlaySettings,
        reply: mpsc::Sender<anyhow::Result<OverlayState>>,
    },
    Hide {
        reply: mpsc::Sender<anyhow::Result<OverlayState>>,
    },
    Watch {
        callback: DisplayChangeCallback,
        reply: mpsc::Sender<anyhow::Result<()>>,
    },
    Unwatch {
        reply: mpsc::Sender<()>,
    },
    SetSessionEnd {
        callback: Option<DisplayChangeCallback>,
        reply: mpsc::Sender<()>,
    },
    Shutdown {
        reply: mpsc::Sender<()>,
    },
}

struct WorkerHandle {
    tx: mpsc::Sender<OverlayCommand>,
    wake_event: Arc<OwnedEvent>,
    join: Option<JoinHandle<()>>,
}

pub struct WindowsOverlayService {
    state: Arc<Mutex<OverlayState>>,
    worker: Mutex<Option<WorkerHandle>>,
    session_end_handler: Mutex<Option<DisplayChangeCallback>>,
}

impl WindowsOverlayService {
    pub fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(OverlayState::hidden(
                "#000000",
                "Screen overlay is hidden.",
            ))),
            worker: Mutex::new(None),
            session_end_handler: Mutex::new(None),
        }
    }

    fn reap_finished_locked(guard: &mut Option<WorkerHandle>) {
        let finished = guard
            .as_ref()
            .and_then(|h| h.join.as_ref())
            .is_some_and(JoinHandle::is_finished);
        if finished && let Some(mut dead) = guard.take() {
            if let Some(join) = dead.join.take() {
                let _ = join.join();
            }
        }
    }

    fn send_cmd_locked(
        &self,
        guard: &mut Option<WorkerHandle>,
        cmd: OverlayCommand,
    ) -> anyhow::Result<()> {
        Self::reap_finished_locked(guard);
        if guard.is_none() {
            let event = unsafe { CreateEventW(null_mut(), 0, 0, null()) };
            if event.is_null() {
                anyhow::bail!(
                    "CreateEventW failed for ScreenEase overlay worker (Win32 error {}).",
                    unsafe { GetLastError() }
                );
            }
            let wake_event = Arc::new(OwnedEvent(event));
            let worker_wake = Arc::clone(&wake_event);
            let (tx, rx) = mpsc::channel();
            let state = Arc::clone(&self.state);
            let initial_session_end = self
                .session_end_handler
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone();
            let join = thread::Builder::new()
                .name("mpt-screenease-overlay".to_owned())
                .spawn(move || {
                    overlay_worker_loop(rx, worker_wake, state, initial_session_end);
                })
                .map_err(|e| anyhow::anyhow!("Failed to start ScreenEase overlay thread: {e}"))?;
            *guard = Some(WorkerHandle {
                tx,
                wake_event,
                join: Some(join),
            });
        }
        let worker = guard.as_ref().expect("worker just initialized");
        worker
            .tx
            .send(cmd)
            .map_err(|_| anyhow::anyhow!("ScreenEase overlay worker stopped."))?;
        let signaled = unsafe { SetEvent(worker.wake_event.0) };
        if signaled == 0 {
            let err = unsafe { GetLastError() };
            anyhow::bail!("SetEvent failed for ScreenEase overlay worker (Win32 error {err}).");
        }
        Ok(())
    }

    fn send_cmd(&self, cmd: OverlayCommand) -> anyhow::Result<()> {
        let mut guard = self.worker.lock().unwrap_or_else(|p| p.into_inner());
        self.send_cmd_locked(&mut guard, cmd)
    }

    fn send_cmd_if_running(&self, cmd: OverlayCommand) -> bool {
        let mut guard = self.worker.lock().unwrap_or_else(|p| p.into_inner());
        Self::reap_finished_locked(&mut guard);
        let Some(worker) = guard.as_ref() else {
            return false;
        };
        if worker.tx.send(cmd).is_err() {
            return false;
        }
        unsafe { SetEvent(worker.wake_event.0) != 0 }
    }
}

impl OverlayService for WindowsOverlayService {
    fn get_state(&self) -> OverlayState {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    fn apply(&self, settings: &OverlaySettings) -> anyhow::Result<OverlayState> {
        let normalized = settings.normalized();
        if !normalized.enabled || normalized.opacity_percent <= 0 {
            return self.hide();
        }
        let (reply_tx, reply_rx) = mpsc::channel();
        self.send_cmd(OverlayCommand::Apply {
            settings: normalized,
            reply: reply_tx,
        })?;
        reply_rx.recv_timeout(OVERLAY_REPLY_TIMEOUT).map_err(|_| {
            anyhow::anyhow!("ScreenEase overlay worker timed out or stopped before replying.")
        })?
    }

    fn hide(&self) -> anyhow::Result<OverlayState> {
        let (reply_tx, reply_rx) = mpsc::channel();
        let sent = {
            let mut guard = self.worker.lock().unwrap_or_else(|p| p.into_inner());
            Self::reap_finished_locked(&mut guard);
            if guard.is_none() {
                let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
                let hidden = OverlayState::hidden(&state.color_hex, "Screen overlay is hidden.");
                *state = hidden.clone();
                return Ok(hidden);
            }
            self.send_cmd_locked(&mut guard, OverlayCommand::Hide { reply: reply_tx })
        };
        sent?;
        reply_rx.recv_timeout(OVERLAY_REPLY_TIMEOUT).map_err(|_| {
            anyhow::anyhow!("ScreenEase overlay worker timed out or stopped before replying.")
        })?
    }

    fn watch_displays(&self, callback: DisplayChangeCallback) -> anyhow::Result<()> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.send_cmd(OverlayCommand::Watch {
            callback,
            reply: reply_tx,
        })?;
        reply_rx.recv_timeout(OVERLAY_REPLY_TIMEOUT).map_err(|_| {
            anyhow::anyhow!("ScreenEase overlay worker timed out or stopped before replying.")
        })?
    }

    fn unwatch_displays(&self) {
        let (reply_tx, reply_rx) = mpsc::channel();
        if self.send_cmd_if_running(OverlayCommand::Unwatch { reply: reply_tx }) {
            let _ = reply_rx.recv_timeout(OVERLAY_REPLY_TIMEOUT);
        }
    }

    fn set_session_end_handler(&self, callback: Option<DisplayChangeCallback>) {
        *self
            .session_end_handler
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = callback.clone();
        let (reply_tx, reply_rx) = mpsc::channel();
        if self.send_cmd_if_running(OverlayCommand::SetSessionEnd {
            callback,
            reply: reply_tx,
        }) {
            let _ = reply_rx.recv_timeout(OVERLAY_REPLY_TIMEOUT);
        }
    }

    fn shutdown(&self) {
        let handle = {
            let mut guard = self.worker.lock().unwrap_or_else(|p| p.into_inner());
            Self::reap_finished_locked(&mut guard);
            guard.take()
        };
        if let Some(mut worker) = handle {
            let (reply_tx, reply_rx) = mpsc::channel();
            if worker.tx.send(OverlayCommand::Shutdown { reply: reply_tx }).is_ok() {
                let _ = unsafe { SetEvent(worker.wake_event.0) };
                let acknowledged = reply_rx.recv_timeout(OVERLAY_REPLY_TIMEOUT).is_ok();
                if acknowledged
                    && let Some(join) = worker.join.take()
                {
                    let _ = join.join();
                } else if worker.join.as_ref().is_some_and(JoinHandle::is_finished)
                    && let Some(join) = worker.join.take()
                {
                    let _ = join.join();
                }
            }
        }
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        *state = OverlayState::hidden(&state.color_hex, "Screen overlay is hidden.");
    }
}

impl Drop for WindowsOverlayService {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn destroy_worker_overlay_windows() {
    let hwnds: Vec<usize> = WORKER_OVERLAY_WINDOWS.with(|cell| cell.borrow_mut().drain(..).collect());
    for addr in hwnds {
        if addr != 0 {
            unsafe {
                DestroyWindow(addr as Hwnd);
            }
        }
    }
}

fn remove_worker_overlay_window(hwnd: Hwnd) {
    let addr = hwnd as usize;
    WORKER_OVERLAY_WINDOWS.with(|cell| {
        cell.borrow_mut().retain(|&existing| existing != addr);
    });
}

unsafe extern "system" fn overlay_wnd_proc(
    hwnd: Hwnd,
    msg: u32,
    w_param: usize,
    l_param: isize,
) -> isize {
    let is_notify = WORKER_NOTIFICATION_HWND.with(|cell| *cell.borrow() == hwnd as usize);
    if is_notify && should_handle_display_message(msg, w_param) {
        // Clone Arc out of RefCell before invoking to avoid any re-entrancy borrow panic.
        let callback = WORKER_DISPLAY_CALLBACK.with(|cell| cell.borrow().clone());
        if let Some(cb) = callback {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| cb()));
        }
    }
    if msg == WIN32_WM_QUERYENDSESSION {
        return 1;
    }
    if is_session_ending_message(msg, w_param) {
        destroy_worker_overlay_windows();
        let callback = WORKER_SESSION_END_CALLBACK.with(|cell| cell.borrow().clone());
        if let Some(cb) = callback {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| cb()));
        }
        return 0;
    }
    if !is_notify && msg == WIN32_WM_NCHITTEST {
        return WIN32_HTTRANSPARENT;
    }
    if !is_notify && msg == WIN32_WM_MOUSEACTIVATE {
        return WIN32_MA_NOACTIVATE;
    }
    if msg == WIN32_WM_CLOSE {
        if is_notify {
            WORKER_NOTIFICATION_HWND.with(|cell| *cell.borrow_mut() = 0);
        } else {
            remove_worker_overlay_window(hwnd);
        }
        unsafe {
            DestroyWindow(hwnd);
        }
        return 0;
    }
    match msg {
        WM_ERASEBKGND => {
            paint_overlay(hwnd, w_param as Hdc);
            1
        }
        WM_PAINT => {
            let mut paint = PaintStruct {
                hdc: null_mut(),
                f_erase: 0,
                rc_paint: Rect::default(),
                f_restore: 0,
                f_inc_update: 0,
                rgb_reserved: [0; 32],
            };
            let hdc = unsafe { BeginPaint(hwnd, &raw mut paint) };
            paint_overlay(hwnd, hdc);
            unsafe {
                EndPaint(hwnd, &raw const paint);
            }
            0
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, w_param, l_param) },
    }
}

fn paint_overlay(hwnd: Hwnd, hdc: Hdc) {
    if hdc.is_null() {
        return;
    }
    let mut rect = Rect::default();
    if unsafe { GetClientRect(hwnd, &raw mut rect) } == 0 {
        return;
    }
    let color = unsafe { get_user_data(hwnd) } as u32;
    let brush = unsafe { CreateSolidBrush(color) };
    if brush.is_null() {
        return;
    }
    unsafe {
        FillRect(hdc, &raw const rect, brush);
        DeleteObject(brush);
    }
}

fn destroy_notify_window() {
    let addr = WORKER_NOTIFICATION_HWND.with(|cell| {
        let current = *cell.borrow();
        *cell.borrow_mut() = 0;
        current
    });
    if addr != 0 {
        unsafe {
            DestroyWindow(addr as Hwnd);
        }
    }
}

struct WorkerCleanupGuard<'a> {
    class_name: &'a [u16],
    registered: &'a mut bool,
    instance: &'a mut Handle,
    shared_state: &'a Arc<Mutex<OverlayState>>,
}

impl Drop for WorkerCleanupGuard<'_> {
    fn drop(&mut self) {
        destroy_worker_overlay_windows();
        destroy_notify_window();
        WORKER_DISPLAY_CALLBACK.with(|cell| *cell.borrow_mut() = None);
        WORKER_SESSION_END_CALLBACK.with(|cell| *cell.borrow_mut() = None);
        if *self.registered {
            unsafe {
                UnregisterClassW(self.class_name.as_ptr(), *self.instance);
            }
            *self.registered = false;
            *self.instance = null_mut();
        }
        let mut state = self.shared_state.lock().unwrap_or_else(|p| p.into_inner());
        *state = OverlayState::hidden(&state.color_hex, "Screen overlay is hidden.");
    }
}

fn reject_pending_command(cmd: OverlayCommand, message: &str) {
    match cmd {
        OverlayCommand::Apply { reply, .. } => {
            let _ = reply.send(Err(anyhow::anyhow!("{message}")));
        }
        OverlayCommand::Hide { reply } => {
            let _ = reply.send(Err(anyhow::anyhow!("{message}")));
        }
        OverlayCommand::Watch { reply, .. } => {
            let _ = reply.send(Err(anyhow::anyhow!("{message}")));
        }
        OverlayCommand::Unwatch { reply } => {
            let _ = reply.send(());
        }
        OverlayCommand::SetSessionEnd { reply, .. } => {
            let _ = reply.send(());
        }
        OverlayCommand::Shutdown { reply } => {
            let _ = reply.send(());
        }
    }
}

fn overlay_worker_loop(
    rx: mpsc::Receiver<OverlayCommand>,
    wake_event: Arc<OwnedEvent>,
    shared_state: Arc<Mutex<OverlayState>>,
    initial_session_end: Option<DisplayChangeCallback>,
) {
    let seq = OVERLAY_CLASS_SEQ.fetch_add(1, Ordering::Relaxed);
    let class_name = to_wide(&format!(
        "MyPowerToolsScreenEaseOverlay_{}_{}",
        std::process::id(),
        seq
    ));
    let mut registered = false;
    let mut instance: Handle = null_mut();
    let handles = [wake_event.0];
    let mut shutdown_reply: Option<mpsc::Sender<()>> = None;

    WORKER_SESSION_END_CALLBACK.with(|cell| *cell.borrow_mut() = initial_session_end);

    {
        let mut guard = WorkerCleanupGuard {
            class_name: &class_name,
            registered: &mut registered,
            instance: &mut instance,
            shared_state: &shared_state,
        };

        let ensure_class =
            |registered: &mut bool, instance: &mut Handle| -> anyhow::Result<()> {
                if *registered {
                    return Ok(());
                }
                let hinst = unsafe { GetModuleHandleW(null()) };
                let wc = WndClassExW {
                    cb_size: size_of::<WndClassExW>() as u32,
                    style: 0,
                    lpfn_wnd_proc: Some(overlay_wnd_proc),
                    cb_cls_extra: 0,
                    cb_wnd_extra: 0,
                    h_instance: hinst,
                    h_icon: null_mut(),
                    h_cursor: null_mut(),
                    hbr_background: null_mut(),
                    lpsz_menu_name: null(),
                    lpsz_class_name: class_name.as_ptr(),
                    h_icon_sm: null_mut(),
                };
                let atom = unsafe { RegisterClassExW(&raw const wc) };
                if atom == 0 {
                    anyhow::bail!(
                        "RegisterClassExW failed for ScreenEase overlay (Win32 error {}).",
                        unsafe { GetLastError() }
                    );
                }
                *instance = hinst;
                *registered = true;
                Ok(())
            };

        let mut running = true;
        while running {
            while let Ok(cmd) = rx.try_recv() {
                if !running {
                    reject_pending_command(cmd, "ScreenEase overlay worker is shutting down.");
                    continue;
                }
                match cmd {
                    OverlayCommand::Apply { settings, reply } => {
                        let result = (|| -> anyhow::Result<OverlayState> {
                            if let Err(err) = ensure_class(guard.registered, guard.instance) {
                                let failed = OverlayState {
                                    enabled: settings.enabled,
                                    opacity_percent: settings.opacity_percent,
                                    color_hex: settings.color_hex.clone(),
                                    window_count: 0,
                                    state: "failed".to_owned(),
                                    message: err.to_string(),
                                };
                                *shared_state.lock().unwrap_or_else(|p| p.into_inner()) = failed;
                                return Err(err);
                            }
                            destroy_worker_overlay_windows();
                            let color = overlay_color_ref(&settings.color_hex);
                            let alpha = overlay_alpha_byte(settings.opacity_percent);
                            let monitors: Vec<Rect> = enumerate_monitor_rects()
                                .into_iter()
                                .filter(|m| is_valid_overlay_rect(m.right - m.left, m.bottom - m.top))
                                .collect();
                            let empty = [0_u16; 1];
                            let mut created = Vec::with_capacity(monitors.len());
                            for m in &monitors {
                                let width = m.right - m.left;
                                let height = m.bottom - m.top;
                                // Create hidden (no WS_VISIBLE) so alpha is configured before reveal.
                                let hwnd = unsafe {
                                    CreateWindowExW(
                                        win32_overlay_ex_style(),
                                        guard.class_name.as_ptr(),
                                        empty.as_ptr(),
                                        win32_overlay_create_style(),
                                        m.left,
                                        m.top,
                                        width,
                                        height,
                                        null_mut(),
                                        null_mut(),
                                        *guard.instance,
                                        null_mut(),
                                    )
                                };
                                if hwnd.is_null() {
                                    continue;
                                }
                                unsafe {
                                    set_user_data(hwnd, color as isize);
                                }
                                let layered_ok = unsafe {
                                    SetLayeredWindowAttributes(hwnd, 0, alpha, LWA_ALPHA)
                                } != 0;
                                let pos_ok = unsafe {
                                    SetWindowPos(
                                        hwnd,
                                        HWND_TOPMOST,
                                        m.left,
                                        m.top,
                                        width,
                                        height,
                                        SWP_NOACTIVATE | SWP_SHOWWINDOW,
                                    )
                                } != 0;
                                if !layered_ok || !pos_ok {
                                    unsafe {
                                        DestroyWindow(hwnd);
                                    }
                                    continue;
                                }
                                unsafe {
                                    InvalidateRect(hwnd, null(), 1);
                                }
                                created.push(hwnd as usize);
                            }
                            let count = created.len();
                            WORKER_OVERLAY_WINDOWS.with(|cell| *cell.borrow_mut() = created);
                            let state = OverlayState {
                                enabled: count > 0,
                                opacity_percent: settings.opacity_percent,
                                color_hex: settings.color_hex,
                                window_count: count as i32,
                                state: if count == 0 {
                                    "unavailable".to_owned()
                                } else if count == monitors.len() {
                                    "applied".to_owned()
                                } else {
                                    "partial".to_owned()
                                },
                                message: if count == 0 {
                                    "Windows reported no monitor suitable for an overlay window."
                                        .to_owned()
                                } else {
                                    format!(
                                        "ScreenEase overlay is active on {count} of {} monitor(s).",
                                        monitors.len()
                                    )
                                },
                            };
                            *shared_state.lock().unwrap_or_else(|p| p.into_inner()) = state.clone();
                            Ok(state)
                        })();
                        let _ = reply.send(result);
                    }
                    OverlayCommand::Hide { reply } => {
                        destroy_worker_overlay_windows();
                        let mut st = shared_state.lock().unwrap_or_else(|p| p.into_inner());
                        let hidden = OverlayState::hidden(&st.color_hex, "Screen overlay is hidden.");
                        *st = hidden.clone();
                        let _ = reply.send(Ok(hidden));
                    }
                    OverlayCommand::Watch { callback, reply } => {
                        let result = (|| -> anyhow::Result<()> {
                            ensure_class(guard.registered, guard.instance)?;
                            WORKER_DISPLAY_CALLBACK.with(|cell| {
                                *cell.borrow_mut() = Some(callback);
                            });
                            let has_notify = WORKER_NOTIFICATION_HWND.with(|cell| *cell.borrow() != 0);
                            if !has_notify {
                                let empty = [0_u16; 1];
                                let hwnd = unsafe {
                                    CreateWindowExW(
                                        WS_EX_TOOLWINDOW,
                                        guard.class_name.as_ptr(),
                                        empty.as_ptr(),
                                        WS_POPUP,
                                        0,
                                        0,
                                        0,
                                        0,
                                        null_mut(),
                                        null_mut(),
                                        *guard.instance,
                                        null_mut(),
                                    )
                                };
                                if hwnd.is_null() {
                                    anyhow::bail!(
                                        "CreateWindowExW failed for ScreenEase display watcher (Win32 error {}).",
                                        unsafe { GetLastError() }
                                    );
                                }
                                WORKER_NOTIFICATION_HWND.with(|cell| {
                                    *cell.borrow_mut() = hwnd as usize;
                                });
                            }
                            Ok(())
                        })();
                        let _ = reply.send(result);
                    }
                    OverlayCommand::Unwatch { reply } => {
                        WORKER_DISPLAY_CALLBACK.with(|cell| *cell.borrow_mut() = None);
                        destroy_notify_window();
                        let _ = reply.send(());
                    }
                    OverlayCommand::SetSessionEnd { callback, reply } => {
                        WORKER_SESSION_END_CALLBACK.with(|cell| *cell.borrow_mut() = callback);
                        let _ = reply.send(());
                    }
                    OverlayCommand::Shutdown { reply } => {
                        running = false;
                        shutdown_reply = Some(reply);
                    }
                }
            }

            if !running {
                break;
            }

            let mut msg = Msg::default();
            while unsafe { PeekMessageW(&raw mut msg, null_mut(), 0, 0, PM_REMOVE) } != 0 {
                unsafe {
                    TranslateMessage(&raw const msg);
                    DispatchMessageW(&raw const msg);
                }
            }

            let wait = unsafe {
                MsgWaitForMultipleObjectsEx(
                    handles.len() as u32,
                    handles.as_ptr(),
                    INFINITE,
                    QS_ALLINPUT,
                    MWMO_INPUTAVAILABLE,
                )
            };
            if wait == WAIT_FAILED {
                break;
            }
        }

        while let Ok(cmd) = rx.try_recv() {
            reject_pending_command(cmd, "ScreenEase overlay worker stopped.");
        }
    }

    if let Some(reply) = shutdown_reply {
        let _ = reply.send(());
    }
}

// =========================================================================
// Lazy Windows global hotkey service (`RegisterHotKey` on dedicated STA thread)
// =========================================================================

enum WinHotkeyCommand {
    Apply {
        items: Vec<HotkeySyncItem>,
        reply: mpsc::Sender<Vec<HotkeyDiagnostic>>,
    },
    UnregisterAll {
        reply: mpsc::Sender<()>,
    },
    Shutdown {
        reply: mpsc::Sender<()>,
    },
}

struct WinHotkeyWorker {
    tx: mpsc::Sender<WinHotkeyCommand>,
    thread_id: u32,
    join: Option<JoinHandle<()>>,
}

pub struct WindowsGlobalHotkeyService {
    worker: Mutex<Option<WinHotkeyWorker>>,
    diagnostics: Mutex<Vec<HotkeyDiagnostic>>,
    handler: Arc<Mutex<Option<HotkeyPressCallback>>>,
    stopped: AtomicBool,
}

impl WindowsGlobalHotkeyService {
    pub fn new() -> Self {
        Self {
            worker: Mutex::new(None),
            diagnostics: Mutex::new(Vec::new()),
            handler: Arc::new(Mutex::new(None)),
            stopped: AtomicBool::new(false),
        }
    }

    fn ensure_worker_locked(
        &self,
        guard: &mut Option<WinHotkeyWorker>,
    ) -> Result<(), String> {
        let finished = guard
            .as_ref()
            .and_then(|w| w.join.as_ref())
            .is_some_and(JoinHandle::is_finished);
        if finished && let Some(mut dead) = guard.take() {
            if let Some(join) = dead.join.take() {
                let _ = join.join();
            }
        }
        if guard.is_some() {
            return Ok(());
        }
        let (tx, rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::channel();
        let handler = Arc::clone(&self.handler);
        let join = thread::Builder::new()
            .name("mpt-screenease-hotkeys".to_owned())
            .spawn(move || win_hotkey_loop(rx, ready_tx, handler))
            .map_err(|e| format!("Failed to start Windows hotkey thread: {e}"))?;
        let thread_id = ready_rx
            .recv_timeout(HOTKEY_REPLY_TIMEOUT)
            .map_err(|_| "Windows hotkey thread failed to initialize.".to_owned())??;
        *guard = Some(WinHotkeyWorker {
            tx,
            thread_id,
            join: Some(join),
        });
        Ok(())
    }

    fn stop_worker(&self) {
        let worker = self.worker.lock().unwrap_or_else(|p| p.into_inner()).take();
        if let Some(mut w) = worker {
            let (reply_tx, reply_rx) = mpsc::channel();
            if w.tx.send(WinHotkeyCommand::Shutdown { reply: reply_tx }).is_ok() {
                let _ = unsafe { PostThreadMessageW(w.thread_id, WM_APP_COMMAND, 0, 0) };
                if reply_rx.recv_timeout(HOTKEY_REPLY_TIMEOUT).is_ok()
                    && let Some(join) = w.join.take()
                {
                    let _ = join.join();
                } else if w.join.as_ref().is_some_and(JoinHandle::is_finished)
                    && let Some(join) = w.join.take()
                {
                    let _ = join.join();
                }
            }
        }
    }
}

impl HotkeyService for WindowsGlobalHotkeyService {
    fn apply(&self, bindings: &[HotkeySyncItem]) -> Vec<HotkeyDiagnostic> {
        if self.stopped.load(Ordering::SeqCst) {
            let diags = validate_and_plan_hotkeys(
                bindings,
                "failed",
                "Windows global hotkey service is stopped.",
            );
            *self.diagnostics.lock().unwrap_or_else(|p| p.into_inner()) = diags.clone();
            return diags;
        }
        let has_enabled = bindings.iter().any(|b| b.enabled);
        if !has_enabled {
            self.stop_worker();
            let diags =
                validate_and_plan_hotkeys(bindings, "disabled", "Disabled by module settings.");
            *self.diagnostics.lock().unwrap_or_else(|p| p.into_inner()) = diags.clone();
            return diags;
        }

        let (reply_tx, reply_rx) = mpsc::channel();
        let send_res = {
            let mut guard = self.worker.lock().unwrap_or_else(|p| p.into_inner());
            self.ensure_worker_locked(&mut guard).and_then(|()| {
                let w = guard.as_ref().expect("worker ready");
                w.tx.send(WinHotkeyCommand::Apply {
                    items: bindings.to_vec(),
                    reply: reply_tx,
                })
                .map_err(|_| "Windows hotkey worker stopped.".to_owned())?;
                let posted = unsafe { PostThreadMessageW(w.thread_id, WM_APP_COMMAND, 0, 0) };
                if posted == 0 {
                    let err = unsafe { GetLastError() };
                    return Err(format!("PostThreadMessageW failed (Win32 error {err})."));
                }
                Ok(())
            })
        };

        let diags = match send_res.and_then(|()| {
            reply_rx
                .recv_timeout(HOTKEY_REPLY_TIMEOUT)
                .map_err(|_| "Windows hotkey worker timed out.".to_owned())
        }) {
            Ok(diags) => diags,
            Err(err) => validate_and_plan_hotkeys(bindings, "failed", &err),
        };
        *self.diagnostics.lock().unwrap_or_else(|p| p.into_inner()) = diags.clone();
        diags
    }

    fn diagnostics(&self) -> Vec<HotkeyDiagnostic> {
        self.diagnostics
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    fn set_press_handler(&self, handler: Option<HotkeyPressCallback>) {
        *self.handler.lock().unwrap_or_else(|p| p.into_inner()) = handler;
    }

    fn unregister_all(&self) {
        let worker_info = {
            let guard = self.worker.lock().unwrap_or_else(|p| p.into_inner());
            guard.as_ref().map(|w| (w.tx.clone(), w.thread_id))
        };
        if let Some((tx, thread_id)) = worker_info {
            let (reply_tx, reply_rx) = mpsc::channel();
            if tx
                .send(WinHotkeyCommand::UnregisterAll { reply: reply_tx })
                .is_ok()
            {
                let _ = unsafe { PostThreadMessageW(thread_id, WM_APP_COMMAND, 0, 0) };
                let _ = reply_rx.recv_timeout(HOTKEY_REPLY_TIMEOUT);
            }
        }
        self.stop_worker();
        let mut guard = self.diagnostics.lock().unwrap_or_else(|p| p.into_inner());
        for item in guard.iter_mut() {
            if item.enabled {
                item.state = "disabled".to_owned();
                item.message = "Unregistered.".to_owned();
            }
        }
    }
}

impl Drop for WindowsGlobalHotkeyService {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::SeqCst);
        self.stop_worker();
        *self.handler.lock().unwrap_or_else(|p| p.into_inner()) = None;
    }
}

fn unregister_all_win_hotkeys(by_id: &mut HashMap<String, i32>) {
    for (_, native_id) in by_id.drain() {
        unsafe {
            UnregisterHotKey(null_mut(), native_id);
        }
    }
}

fn win_hotkey_loop(
    rx: mpsc::Receiver<WinHotkeyCommand>,
    ready_tx: mpsc::Sender<Result<u32, String>>,
    handler: Arc<Mutex<Option<HotkeyPressCallback>>>,
) {
    let mut msg = Msg::default();
    // Force creation of this thread's Win32 message queue before publishing thread_id.
    unsafe {
        PeekMessageW(&raw mut msg, null_mut(), 0, 0, PM_NOREMOVE);
    }
    let thread_id = unsafe { GetCurrentThreadId() };
    let _ = ready_tx.send(Ok(thread_id));

    let mut next_native_id = INITIAL_HOTKEY_ID;
    let mut by_id: HashMap<String, i32> = HashMap::new();
    let mut by_native_id: HashMap<i32, String> = HashMap::new();
    let mut by_gesture: HashMap<String, String> = HashMap::new();

    let unregister_all = |by_id: &mut HashMap<String, i32>,
                          by_native_id: &mut HashMap<i32, String>,
                          by_gesture: &mut HashMap<String, String>| {
        unregister_all_win_hotkeys(by_id);
        by_native_id.clear();
        by_gesture.clear();
    };

    loop {
        let status = unsafe { GetMessageW(&raw mut msg, null_mut(), 0, 0) };
        if status <= 0 {
            break;
        }
        if msg.message == WM_HOTKEY {
            let native_id = msg.w_param as i32;
            if let Some(id) = by_native_id.get(&native_id).cloned() {
                let cb = handler.lock().unwrap_or_else(|p| p.into_inner()).clone();
                if let Some(cb) = cb {
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| cb(id)));
                }
            }
            continue;
        }
        if msg.message == WM_APP_COMMAND {
            let mut should_quit = false;
            while let Ok(cmd) = rx.try_recv() {
                match cmd {
                    WinHotkeyCommand::Apply { items, reply } => {
                        unregister_all(&mut by_id, &mut by_native_id, &mut by_gesture);
                        let mut diags = Vec::with_capacity(items.len());
                        for item in items {
                            if !item.enabled {
                                diags.push(HotkeyDiagnostic {
                                    id: item.id,
                                    title: item.title,
                                    command_id: item.command_id,
                                    gesture: item.gesture,
                                    default_gesture: item.default_gesture,
                                    enabled: false,
                                    state: "disabled".to_owned(),
                                    message: "Disabled by module settings.".to_owned(),
                                });
                                continue;
                            }
                            let parsed = match parse_hotkey_gesture(&item.gesture, true) {
                                Ok(parsed) => parsed,
                                Err(err) => {
                                    diags.push(HotkeyDiagnostic {
                                        id: item.id,
                                        title: item.title,
                                        command_id: item.command_id,
                                        gesture: item.gesture,
                                        default_gesture: item.default_gesture,
                                        enabled: true,
                                        state: "failed".to_owned(),
                                        message: err,
                                    });
                                    continue;
                                }
                            };
                            let norm_key = parsed.normalized.to_ascii_lowercase();
                            if let Some(conflict_id) = by_gesture.get(&norm_key) {
                                diags.push(HotkeyDiagnostic {
                                    id: item.id,
                                    title: item.title,
                                    command_id: item.command_id,
                                    gesture: parsed.normalized,
                                    default_gesture: item.default_gesture,
                                    enabled: true,
                                    state: "conflict".to_owned(),
                                    message: format!(
                                        "Gesture conflicts with '{conflict_id}'."
                                    ),
                                });
                                continue;
                            }
                            let native_id = next_native_id;
                            next_native_id = next_native_id.wrapping_add(1);
                            let ok = unsafe {
                                RegisterHotKey(
                                    null_mut(),
                                    native_id,
                                    parsed.windows_modifiers(),
                                    parsed.virtual_key,
                                )
                            } != 0;
                            if !ok {
                                let err = unsafe { GetLastError() };
                                let state = if err == ERROR_HOTKEY_ALREADY_REGISTERED {
                                    "conflict"
                                } else {
                                    "failed"
                                };
                                diags.push(HotkeyDiagnostic {
                                    id: item.id,
                                    title: item.title,
                                    command_id: item.command_id,
                                    gesture: parsed.normalized.clone(),
                                    default_gesture: item.default_gesture,
                                    enabled: true,
                                    state: state.to_owned(),
                                    message: format!(
                                        "RegisterHotKey failed for '{}' (Win32 error {err}).",
                                        parsed.normalized
                                    ),
                                });
                                continue;
                            }
                            let id_key = item.id.to_ascii_lowercase();
                            by_gesture.insert(norm_key, item.id.clone());
                            by_native_id.insert(native_id, item.id.clone());
                            by_id.insert(id_key, native_id);
                            diags.push(HotkeyDiagnostic {
                                id: item.id,
                                title: item.title,
                                command_id: item.command_id,
                                gesture: parsed.normalized.clone(),
                                default_gesture: item.default_gesture,
                                enabled: true,
                                state: "registered".to_owned(),
                                message: format!(
                                    "Registered global hotkey '{}'.",
                                    parsed.normalized
                                ),
                            });
                        }
                        let _ = reply.send(diags);
                    }
                    WinHotkeyCommand::UnregisterAll { reply } => {
                        unregister_all(&mut by_id, &mut by_native_id, &mut by_gesture);
                        let _ = reply.send(());
                    }
                    WinHotkeyCommand::Shutdown { reply } => {
                        unregister_all(&mut by_id, &mut by_native_id, &mut by_gesture);
                        let _ = reply.send(());
                        should_quit = true;
                        break;
                    }
                }
            }
            if should_quit {
                unsafe {
                    PostQuitMessage(0);
                }
                break;
            }
            continue;
        }
        unsafe {
            TranslateMessage(&raw const msg);
            DispatchMessageW(&raw const msg);
        }
    }

    unregister_all(&mut by_id, &mut by_native_id, &mut by_gesture);
}
