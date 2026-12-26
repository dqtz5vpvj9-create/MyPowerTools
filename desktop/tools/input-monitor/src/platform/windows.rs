//! Windows native display enumeration, foreground app tracking, low-level input capture,
//! and completion sound playback.

use std::collections::BTreeSet;
use std::ffi::c_void;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use tokio::sync::mpsc::UnboundedSender;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::Result;
use chrono::Local;
use tokio_util::sync::CancellationToken;

use crate::categories::AppCategoryMap;
use crate::models::{FrontAppSession, InputEventKind, InputEventRecord, ScreenBounds};
use crate::sampler::EventSampler;

use super::{PlatformBackend, PlatformEvent, RestCompletionSound};

const MONITORINFOF_PRIMARY: u32 = 1;
const WH_KEYBOARD_LL: i32 = 13;
const WH_MOUSE_LL: i32 = 14;
const WM_QUIT: u32 = 0x0012;
const WM_KEYDOWN: usize = 0x0100;
const WM_KEYUP: usize = 0x0101;
const WM_SYSKEYDOWN: usize = 0x0104;
const WM_SYSKEYUP: usize = 0x0105;
const WM_LBUTTONDOWN: usize = 0x0201;
const WM_RBUTTONDOWN: usize = 0x0204;
const WM_MOUSEWHEEL: usize = 0x020A;
const WM_MOUSEHWHEEL: usize = 0x020E;
const REATTACH_MESSAGE: u32 = 0x8001;
const WHEEL_DELTA: i16 = 120;
const ACTIVE_CURSOR_POLL_MS: u64 = 33;
const IDLE_CURSOR_POLL_MS: u64 = 250;
const IDLE_CURSOR_THRESHOLD_TICKS: u32 = 15;
const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
const EVENT_SYSTEM_DESKTOPSWITCH: u32 = 0x0020;
const PBT_APMRESUMEAUTOMATIC: u32 = 18;
const DEVICE_NOTIFY_CALLBACK: u32 = 2;
const GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS: u32 = 0x0000_0004;
const GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT: u32 = 0x0000_0002;
const SND_ALIAS: u32 = 0x0001_0000;
const SND_ASYNC: u32 = 0x0001;
const SND_NODEFAULT: u32 = 0x0002;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Point {
    x: i32,
    y: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Rect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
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
struct Msg {
    hwnd: isize,
    message: u32,
    w_param: usize,
    l_param: isize,
    time: u32,
    pt: Point,
    l_private: u32,
}

#[repr(C)]
struct KbdLlHookStruct {
    vk_code: u32,
    scan_code: u32,
    flags: u32,
    time: u32,
    dw_extra_info: usize,
}

#[repr(C)]
struct MsLlHookStruct {
    pt: Point,
    mouse_data: u32,
    flags: u32,
    time: u32,
    dw_extra_info: usize,
}

#[repr(C)]
struct DeviceNotifySubscribeParameters {
    callback: Option<unsafe extern "system" fn(*const c_void, u32, *const c_void) -> u32>,
    context: *mut c_void,
}

type MonitorEnumProc = Option<unsafe extern "system" fn(isize, isize, *mut Rect, isize) -> i32>;
type LowLevelHookProc = Option<unsafe extern "system" fn(i32, usize, isize) -> isize>;
type WinEventProc =
    Option<unsafe extern "system" fn(isize, u32, isize, i32, i32, u32, u32)>;

#[link(name = "user32")]
unsafe extern "system" {
    fn EnumDisplayMonitors(hdc: isize, clip: *const Rect, callback: MonitorEnumProc, data: isize) -> i32;
    fn GetMonitorInfoW(hmonitor: isize, info: *mut MonitorInfoExW) -> i32;
    fn SetWindowsHookExW(id_hook: i32, lpfn: LowLevelHookProc, hmod: isize, thread_id: u32) -> isize;
    fn UnhookWindowsHookEx(hhk: isize) -> i32;
    fn CallNextHookEx(hhk: isize, n_code: i32, w_param: usize, l_param: isize) -> isize;
    fn GetMessageW(msg: *mut Msg, hwnd: isize, min: u32, max: u32) -> i32;
    fn PeekMessageW(msg: *mut Msg, hwnd: isize, min: u32, max: u32, remove: u32) -> i32;
    fn TranslateMessage(msg: *const Msg) -> i32;
    fn DispatchMessageW(msg: *const Msg) -> isize;
    fn PostThreadMessageW(thread_id: u32, msg: u32, w_param: usize, l_param: isize) -> i32;
    fn GetCursorPos(point: *mut Point) -> i32;
    fn SetWinEventHook(
        event_min: u32,
        event_max: u32,
        hmod: isize,
        callback: WinEventProc,
        id_process: u32,
        id_thread: u32,
        dw_flags: u32,
    ) -> isize;
    fn UnhookWinEvent(hook: isize) -> i32;
    fn GetForegroundWindow() -> isize;
    fn GetWindowThreadProcessId(hwnd: isize, pid: *mut u32) -> u32;
    fn GetWindowTextW(hwnd: isize, lp_string: *mut u16, n_max_count: i32) -> i32;
    fn InternalGetWindowText(hwnd: isize, lp_string: *mut u16, cch_max_count: i32) -> i32;
    fn GetKeyboardState(lp_key_state: *mut u8) -> i32;
    fn GetAsyncKeyState(vkey: i32) -> i16;
    fn ToUnicode(
        w_virt_key: u32,
        w_scan_code: u32,
        lp_key_state: *const u8,
        pwsz_buff: *mut u16,
        cch_buff: i32,
        w_flags: u32,
    ) -> i32;
    fn GetKeyNameTextW(l_param: i32, lp_string: *mut u16, cch_size: i32) -> i32;
    fn OpenInputDesktop(flags: u32, inherit: i32, desired_access: u32) -> isize;
    fn CloseDesktop(desktop: isize) -> i32;
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetCurrentThreadId() -> u32;
    fn GetModuleHandleExW(flags: u32, addr: *const c_void, module: *mut isize) -> i32;
    fn GetModuleHandleW(name: *const u16) -> isize;
    fn OpenProcess(access: u32, inherit: i32, pid: u32) -> isize;
    fn CloseHandle(handle: isize) -> i32;
    fn QueryFullProcessImageNameW(
        process: isize,
        flags: u32,
        exe_name: *mut u16,
        size: *mut u32,
    ) -> i32;
}

#[link(name = "powrprof")]
unsafe extern "system" {
    fn PowerRegisterSuspendResumeNotification(
        flags: u32,
        recipient: *const DeviceNotifySubscribeParameters,
        registration: *mut isize,
    ) -> u32;
    fn PowerUnregisterSuspendResumeNotification(registration: isize) -> u32;
}

#[link(name = "winmm")]
unsafe extern "system" {
    fn PlaySoundW(sound: *const u16, hmod: isize, flags: u32) -> i32;
}

pub fn enumerate_displays() -> Vec<ScreenBounds> {
    let mut screens: Vec<ScreenBounds> = Vec::new();
    let ptr = (&mut screens as *mut Vec<ScreenBounds>) as isize;
    unsafe {
        EnumDisplayMonitors(0, std::ptr::null(), Some(enum_monitor_cb), ptr);
    }
    if screens.is_empty() {
        return vec![ScreenBounds::default_primary()];
    }
    screens.sort_by(|a, b| {
        b.is_primary
            .cmp(&a.is_primary)
            .then_with(|| a.origin_x.cmp(&b.origin_x))
            .then_with(|| a.origin_y.cmp(&b.origin_y))
    });
    for (idx, screen) in screens.iter_mut().enumerate() {
        screen.name = if screen.is_primary {
            "主屏".to_string()
        } else {
            format!("显示器 {}", idx + 1)
        };
    }
    screens
}

unsafe extern "system" fn enum_monitor_cb(
    hmonitor: isize,
    _hdc: isize,
    _rect: *mut Rect,
    data: isize,
) -> i32 {
    if data == 0 {
        return 1;
    }
    let mut info = MonitorInfoExW {
        cb_size: std::mem::size_of::<MonitorInfoExW>() as u32,
        rc_monitor: Rect::default(),
        rc_work: Rect::default(),
        dw_flags: 0,
        sz_device: [0; 32],
    };
    let ok = unsafe { GetMonitorInfoW(hmonitor, &mut info) };
    if ok == 0 {
        return 1;
    }
    let width = info.rc_monitor.right - info.rc_monitor.left;
    let height = info.rc_monitor.bottom - info.rc_monitor.top;
    if width <= 0 || height <= 0 {
        return 1;
    }
    let screens = unsafe { &mut *(data as *mut Vec<ScreenBounds>) };
    screens.push(ScreenBounds {
        origin_x: info.rc_monitor.left,
        origin_y: info.rc_monitor.top,
        width,
        height,
        is_primary: (info.dw_flags & MONITORINFOF_PRIMARY) != 0,
        name: String::new(),
    });
    1
}

pub fn play_completion_sound(sound: &RestCompletionSound) {
    let trimmed = sound.name.trim();
    let alias = if trimmed.is_empty() {
        "SystemAsterisk".to_string()
    } else if trimmed.len() >= 6 && trimmed[..6].eq_ignore_ascii_case("System") {
        trimmed.to_string()
    } else {
        match trimmed.to_ascii_lowercase().as_str() {
            "exclamation" => "SystemExclamation".to_string(),
            "hand" | "critical" | "error" => "SystemHand".to_string(),
            "question" => "SystemQuestion".to_string(),
            "beep" | "default" => "SystemDefault".to_string(),
            _ => "SystemAsterisk".to_string(),
        }
    };
    let mut wide: Vec<u16> = alias.encode_utf16().collect();
    wide.push(0);
    unsafe {
        PlaySoundW(wide.as_ptr(), 0, SND_ALIAS | SND_ASYNC | SND_NODEFAULT);
    }
}

pub fn create_backend(
    categories: AppCategoryMap,
    sample_distance: f64,
    heartbeat_seconds: f64,
) -> Option<Box<dyn PlatformBackend>> {
    Some(Box::new(WindowsBackend::new(
        categories,
        sample_distance,
        heartbeat_seconds,
    )))
}

struct HookContext {
    tx: Mutex<Option<UnboundedSender<PlatformEvent>>>,
    keys_down: Mutex<BTreeSet<i64>>,
    hook_thread_id: AtomicU32,
    running: AtomicBool,
    hook_failed: AtomicBool,
    reattach_seq: AtomicU64,
    keyboard_hook: Mutex<isize>,
    mouse_hook: Mutex<isize>,
    epoch: Instant,
}

fn hook_context() -> &'static HookContext {
    static CTX: OnceLock<HookContext> = OnceLock::new();
    CTX.get_or_init(|| HookContext {
        tx: Mutex::new(None),
        keys_down: Mutex::new(BTreeSet::new()),
        hook_thread_id: AtomicU32::new(0),
        running: AtomicBool::new(false),
        hook_failed: AtomicBool::new(false),
        reattach_seq: AtomicU64::new(0),
        keyboard_hook: Mutex::new(0),
        mouse_hook: Mutex::new(0),
        epoch: Instant::now(),
    })
}

fn now_ns() -> u64 {
    hook_context().epoch.elapsed().as_nanos() as u64
}

fn publish_event(event: PlatformEvent) {
    let guard = hook_context().tx.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(sender) = guard.as_ref() {
        let _ = sender.send(event);
    }
}

fn request_reattach() {
    let ctx = hook_context();
    let tid = ctx.hook_thread_id.load(Ordering::Acquire);
    if tid != 0 && ctx.running.load(Ordering::Acquire) {
        unsafe {
            PostThreadMessageW(tid, REATTACH_MESSAGE, 0, 0);
        }
    }
}

fn hook_module_handle(proc_ptr: *const c_void) -> isize {
    let mut handle: isize = 0;
    let ok = unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            proc_ptr,
            &mut handle,
        )
    };
    if ok != 0 && handle != 0 {
        handle
    } else {
        unsafe { GetModuleHandleW(std::ptr::null()) }
    }
}

fn translate_key(vk: u32, scan: u32, flags: u32) -> Option<String> {
    let mut state = [0u8; 256];
    let got_state = unsafe { GetKeyboardState(state.as_mut_ptr()) } != 0;
    if got_state {
        // Sync live modifier state for low-level hook thread so shifted characters translate accurately.
        for mod_vk in [0x10_i32, 0x11, 0x12, 0xA0, 0xA1, 0xA2, 0xA3, 0xA4, 0xA5] {
            if (unsafe { GetAsyncKeyState(mod_vk) } as u16 & 0x8000) != 0 {
                state[mod_vk as usize] |= 0x80;
            }
        }
        let mut buf = [0u16; 8];
        // Bit 2 (0x04): do not modify keyboard dead-key state (Windows 10 1607+).
        let written = unsafe {
            ToUnicode(
                vk,
                scan,
                state.as_ptr(),
                buf.as_mut_ptr(),
                buf.len() as i32,
                0x0000_0004,
            )
        };
        if written > 0 {
            let text = String::from_utf16_lossy(&buf[..written as usize]);
            if !text.is_empty() && !text.chars().all(char::is_control) {
                return Some(text);
            }
        }
    }

    // Fallback to readable Win32 key name for function, navigation, and modifier keys.
    let mut l_param = ((scan & 0xFF) << 16) as i32;
    if (flags & 0x01) != 0 {
        l_param |= 1 << 24;
    }
    let mut name_buf = [0u16; 64];
    let len = unsafe { GetKeyNameTextW(l_param, name_buf.as_mut_ptr(), name_buf.len() as i32) };
    if len > 0 {
        let name = String::from_utf16_lossy(&name_buf[..len as usize]);
        let trimmed = name.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    None
}

unsafe extern "system" fn keyboard_hook_proc(code: i32, w_param: usize, l_param: isize) -> isize {
    if code >= 0 && l_param != 0 {
        let info = unsafe { &*(l_param as *const KbdLlHookStruct) };
        let down = w_param == WM_KEYDOWN || w_param == WM_SYSKEYDOWN;
        let up = w_param == WM_KEYUP || w_param == WM_SYSKEYUP;
        if down || up {
            let vk = info.vk_code as i64;
            let auto_repeat = {
                let mut set = hook_context()
                    .keys_down
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if down {
                    !set.insert(vk)
                } else {
                    set.remove(&vk);
                    false
                }
            };
            let characters = if down && !auto_repeat {
                translate_key(info.vk_code, info.scan_code, info.flags)
            } else {
                None
            };
            let mut record = InputEventRecord::new(
                if down {
                    InputEventKind::KeyDown
                } else {
                    InputEventKind::KeyUp
                },
                now_ns(),
                Local::now().fixed_offset(),
            );
            record.key_code = Some(vk);
            record.characters = characters;
            record.modifiers = info.flags as u64;
            record.is_auto_repeat = auto_repeat;
            publish_event(PlatformEvent::Input(record));
        }
    }
    let next = *hook_context()
        .keyboard_hook
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    unsafe { CallNextHookEx(next, code, w_param, l_param) }
}

unsafe extern "system" fn mouse_hook_proc(code: i32, w_param: usize, l_param: isize) -> isize {
    if code >= 0 && l_param != 0 {
        let info = unsafe { &*(l_param as *const MsLlHookStruct) };
        let wall = Local::now().fixed_offset();
        match w_param {
            WM_LBUTTONDOWN | WM_RBUTTONDOWN => {
                let mut record = InputEventRecord::new(
                    if w_param == WM_LBUTTONDOWN {
                        InputEventKind::LeftClick
                    } else {
                        InputEventKind::RightClick
                    },
                    now_ns(),
                    wall,
                );
                record.x = Some(info.pt.x as f64);
                record.y = Some(info.pt.y as f64);
                publish_event(PlatformEvent::Input(record));
            }
            WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
                let notches = ((info.mouse_data >> 16) & 0xFFFF) as i16;
                let mut lines = (notches / WHEEL_DELTA) as i64;
                if lines == 0 {
                    lines = if notches >= 0 { 1 } else { -1 };
                }
                let mut record = InputEventRecord::new(InputEventKind::Scroll, now_ns(), wall);
                record.x = Some(info.pt.x as f64);
                record.y = Some(info.pt.y as f64);
                record.scroll_delta = lines;
                publish_event(PlatformEvent::Input(record));
            }
            _ => {}
        }
    }
    let next = *hook_context()
        .mouse_hook
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    unsafe { CallNextHookEx(next, code, w_param, l_param) }
}

unsafe extern "system" fn desktop_switch_proc(
    _hook: isize,
    _event: u32,
    _hwnd: isize,
    _object_id: i32,
    _child_id: i32,
    _thread: u32,
    _time: u32,
) {
    request_reattach();
}

unsafe extern "system" fn power_callback_proc(
    _context: *const c_void,
    event_type: u32,
    _setting: *const c_void,
) -> u32 {
    if event_type == PBT_APMRESUMEAUTOMATIC {
        request_reattach();
        publish_event(PlatformEvent::SystemResumed(Local::now().fixed_offset()));
    }
    0
}

fn install_hooks() {
    remove_hooks();
    hook_context()
        .keys_down
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
    hook_context().reattach_seq.fetch_add(1, Ordering::AcqRel);
    let module = hook_module_handle(keyboard_hook_proc as usize as *const c_void);
    let kbd = unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook_proc), module, 0) };
    let mouse = unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook_proc), module, 0) };
    *hook_context()
        .keyboard_hook
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = kbd;
    *hook_context()
        .mouse_hook
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = mouse;
    hook_context()
        .hook_failed
        .store(kbd == 0 || mouse == 0, Ordering::Release);
}

fn remove_hooks() {
    let kbd = std::mem::replace(
        &mut *hook_context()
            .keyboard_hook
            .lock()
            .unwrap_or_else(|e| e.into_inner()),
        0,
    );
    let mouse = std::mem::replace(
        &mut *hook_context()
            .mouse_hook
            .lock()
            .unwrap_or_else(|e| e.into_inner()),
        0,
    );
    unsafe {
        if kbd != 0 {
            UnhookWindowsHookEx(kbd);
        }
        if mouse != 0 {
            UnhookWindowsHookEx(mouse);
        }
    }
}

fn is_workstation_locked() -> bool {
    let desktop = unsafe { OpenInputDesktop(0, 0, 0x0001) };
    if desktop == 0 {
        return true;
    }
    unsafe {
        CloseDesktop(desktop);
    }
    false
}

fn probe_foreground_process() -> (String, String, Option<String>) {
    let hwnd = unsafe { GetForegroundWindow() };
    if hwnd == 0 {
        return ("unknown".to_string(), "Unknown".to_string(), None);
    }
    let mut pid: u32 = 0;
    unsafe {
        GetWindowThreadProcessId(hwnd, &mut pid);
    }
    let mut title_buf = [0u16; 1024];
    let title_len = unsafe {
        if pid == std::process::id() {
            InternalGetWindowText(hwnd, title_buf.as_mut_ptr(), title_buf.len() as i32)
        } else {
            GetWindowTextW(hwnd, title_buf.as_mut_ptr(), title_buf.len() as i32)
        }
    };
    let window_title = if title_len > 0 {
        let text = String::from_utf16_lossy(&title_buf[..title_len as usize]);
        if text.is_empty() { None } else { Some(text) }
    } else {
        None
    };

    if pid == 0 {
        return ("unknown".to_string(), "Unknown".to_string(), window_title);
    }
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle == 0 {
        return ("unknown".to_string(), "Unknown".to_string(), window_title);
    }
    let mut buf = vec![0u16; 1024];
    let mut len = buf.len() as u32;
    let ok = unsafe { QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut len) };
    unsafe {
        CloseHandle(handle);
    }
    if ok == 0 || len == 0 {
        return ("unknown".to_string(), "Unknown".to_string(), window_title);
    }
    let full = String::from_utf16_lossy(&buf[..len as usize]);
    let file_name = Path::new(&full)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("unknown");
    let stem = Path::new(file_name)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(file_name);
    (file_name.to_lowercase(), stem.to_string(), window_title)
}

struct WakeSignal {
    stopped: Mutex<bool>,
    cvar: Condvar,
}

impl WakeSignal {
    fn new() -> Self {
        Self {
            stopped: Mutex::new(false),
            cvar: Condvar::new(),
        }
    }

    fn reset(&self) {
        let mut g = self.stopped.lock().unwrap_or_else(|e| e.into_inner());
        *g = false;
    }

    fn stop(&self) {
        let mut g = self.stopped.lock().unwrap_or_else(|e| e.into_inner());
        *g = true;
        self.cvar.notify_all();
    }

    fn wait_timeout(&self, duration: Duration) -> bool {
        let guard = self.stopped.lock().unwrap_or_else(|e| e.into_inner());
        if *guard {
            return true;
        }
        let (guard, _) = self
            .cvar
            .wait_timeout(guard, duration)
            .unwrap_or_else(|e| e.into_inner());
        *guard
    }
}

pub struct WindowsBackend {
    categories: AppCategoryMap,
    sample_distance_bits: Arc<AtomicU64>,
    heartbeat_ms: Arc<AtomicU64>,
    screen_locked: Arc<AtomicBool>,
    current_app: Arc<Mutex<Option<String>>>,
    wake: Arc<WakeSignal>,
    hook_thread: Option<JoinHandle<()>>,
    cursor_thread: Option<JoinHandle<()>>,
    app_thread: Option<JoinHandle<()>>,
}

impl WindowsBackend {
    fn new(categories: AppCategoryMap, sample_distance: f64, heartbeat_seconds: f64) -> Self {
        Self {
            categories,
            sample_distance_bits: Arc::new(AtomicU64::new(sample_distance.to_bits())),
            heartbeat_ms: Arc::new(AtomicU64::new((heartbeat_seconds * 1000.0).max(5000.0) as u64)),
            screen_locked: Arc::new(AtomicBool::new(false)),
            current_app: Arc::new(Mutex::new(None)),
            wake: Arc::new(WakeSignal::new()),
            hook_thread: None,
            cursor_thread: None,
            app_thread: None,
        }
    }
}

impl PlatformBackend for WindowsBackend {
    fn is_capture_running(&self) -> bool {
        let ctx = hook_context();
        ctx.running.load(Ordering::Acquire) && !ctx.hook_failed.load(Ordering::Acquire)
    }

    fn is_screen_locked(&self) -> bool {
        self.screen_locked.load(Ordering::Acquire)
    }

    fn current_app_name(&self) -> Option<String> {
        self.current_app
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn start(
        &mut self,
        tx: UnboundedSender<PlatformEvent>,
        cancel: CancellationToken,
    ) -> Result<()> {
        if cancel.is_cancelled() {
            return Ok(());
        }
        if self.hook_thread.is_some() {
            if hook_context().hook_failed.load(Ordering::Acquire) {
                request_reattach();
            }
            return Ok(());
        }
        self.wake.reset();
        let ctx = hook_context();
        *ctx.tx.lock().unwrap_or_else(|e| e.into_inner()) = Some(tx.clone());
        ctx.running.store(true, Ordering::Release);
        ctx.hook_failed.store(false, Ordering::Release);

        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let hook_cancel = cancel.clone();
        let hook_thread = thread::Builder::new()
            .name("InputMonitor.Hooks".into())
            .spawn(move || {
                if hook_cancel.is_cancelled() {
                    hook_context().running.store(false, Ordering::Release);
                    let _ = ready_tx.send(());
                    return;
                }
                let mut dummy = Msg {
                    hwnd: 0,
                    message: 0,
                    w_param: 0,
                    l_param: 0,
                    time: 0,
                    pt: Point::default(),
                    l_private: 0,
                };
                unsafe {
                    PeekMessageW(&mut dummy, 0, 0, 0, 0);
                }
                let tid = unsafe { GetCurrentThreadId() };
                hook_context().hook_thread_id.store(tid, Ordering::Release);
                let desktop_hook = unsafe {
                    SetWinEventHook(
                        EVENT_SYSTEM_DESKTOPSWITCH,
                        EVENT_SYSTEM_DESKTOPSWITCH,
                        0,
                        Some(desktop_switch_proc),
                        0,
                        0,
                        0,
                    )
                };
                let params = DeviceNotifySubscribeParameters {
                    callback: Some(power_callback_proc),
                    context: std::ptr::null_mut(),
                };
                let mut power_reg: isize = 0;
                unsafe {
                    PowerRegisterSuspendResumeNotification(
                        DEVICE_NOTIFY_CALLBACK,
                        &params,
                        &mut power_reg,
                    );
                }
                install_hooks();
                let _ = ready_tx.send(());

                while hook_context().running.load(Ordering::Acquire)
                    && !hook_cancel.is_cancelled()
                {
                    let ret = unsafe { GetMessageW(&mut dummy, 0, 0, 0) };
                    if ret <= 0 {
                        break;
                    }
                    if dummy.message == REATTACH_MESSAGE {
                        install_hooks();
                        continue;
                    }
                    unsafe {
                        TranslateMessage(&dummy);
                        DispatchMessageW(&dummy);
                    }
                }

                hook_context().running.store(false, Ordering::Release);
                hook_context().hook_thread_id.store(0, Ordering::Release);
                remove_hooks();
                unsafe {
                    if desktop_hook != 0 {
                        UnhookWinEvent(desktop_hook);
                    }
                    if power_reg != 0 {
                        PowerUnregisterSuspendResumeNotification(power_reg);
                    }
                }
            });
        match hook_thread {
            Ok(handle) => {
                self.hook_thread = Some(handle);
            }
            Err(err) => {
                ctx.running.store(false, Ordering::Release);
                *ctx.tx.lock().unwrap_or_else(|e| e.into_inner()) = None;
                return Err(err.into());
            }
        }
        let _ = ready_rx.recv_timeout(Duration::from_secs(2));

        let wake_cursor = Arc::clone(&self.wake);
        let dist_bits = Arc::clone(&self.sample_distance_bits);
        let cursor_cancel = cancel.clone();
        let cursor_thread = thread::Builder::new()
            .name("InputMonitor.Cursor".into())
            .spawn(move || {
                let mut sampler =
                    EventSampler::new(f64::from_bits(dist_bits.load(Ordering::Acquire)), 50_000_000);
                let mut seen_reattach = hook_context().reattach_seq.load(Ordering::Acquire);
                let mut last_x = i32::MIN;
                let mut last_y = i32::MIN;
                let mut idle_ticks = 0u32;
                let mut slow = false;
                loop {
                    let wait = if slow {
                        Duration::from_millis(IDLE_CURSOR_POLL_MS)
                    } else {
                        Duration::from_millis(ACTIVE_CURSOR_POLL_MS)
                    };
                    if wake_cursor.wait_timeout(wait) || cursor_cancel.is_cancelled() {
                        break;
                    }
                    if !hook_context().running.load(Ordering::Acquire) {
                        break;
                    }
                    let current_reattach = hook_context().reattach_seq.load(Ordering::Acquire);
                    if current_reattach != seen_reattach {
                        seen_reattach = current_reattach;
                        sampler.reset();
                        last_x = i32::MIN;
                        last_y = i32::MIN;
                        idle_ticks = 0;
                        slow = false;
                    }
                    sampler.min_distance = f64::from_bits(dist_bits.load(Ordering::Acquire));
                    let mut pt = Point::default();
                    if unsafe { GetCursorPos(&mut pt) } == 0 {
                        continue;
                    }
                    if pt.x == last_x && pt.y == last_y {
                        if !slow {
                            idle_ticks = idle_ticks.saturating_add(1);
                            if idle_ticks >= IDLE_CURSOR_THRESHOLD_TICKS {
                                slow = true;
                            }
                        }
                        continue;
                    }
                    last_x = pt.x;
                    last_y = pt.y;
                    idle_ticks = 0;
                    slow = false;
                    let ts = now_ns();
                    let (sampled, delta) = sampler.feed(pt.x as f64, pt.y as f64, ts);
                    if sampled {
                        let mut record = InputEventRecord::new(
                            InputEventKind::MouseMoveSample,
                            ts,
                            Local::now().fixed_offset(),
                        );
                        record.x = Some(pt.x as f64);
                        record.y = Some(pt.y as f64);
                        record.move_delta = delta;
                        publish_event(PlatformEvent::Input(record));
                    }
                }
            });
        match cursor_thread {
            Ok(handle) => {
                self.cursor_thread = Some(handle);
            }
            Err(err) => {
                self.stop();
                return Err(err.into());
            }
        }

        let wake_app = Arc::clone(&self.wake);
        let heartbeat_ms = Arc::clone(&self.heartbeat_ms);
        let locked_flag = Arc::clone(&self.screen_locked);
        let current_app = Arc::clone(&self.current_app);
        let categories = self.categories.clone();
        let app_cancel = cancel;
        let app_thread = thread::Builder::new()
            .name("InputMonitor.FrontApp".into())
            .spawn(move || {
                let mut current: Option<FrontAppSession> = None;
                let init_locked = is_workstation_locked();
                locked_flag.store(init_locked, Ordering::Release);
                if !init_locked && !app_cancel.is_cancelled() {
                    let (bundle_id, app_name, window_title) = probe_foreground_process();
                    let category = categories.category_for(&bundle_id);
                    *current_app.lock().unwrap_or_else(|e| e.into_inner()) =
                        Some(app_name.clone());
                    current = Some(FrontAppSession {
                        bundle_id,
                        app_name,
                        window_title,
                        start: Local::now().fixed_offset(),
                        end: None,
                        category,
                    });
                }
                loop {
                    let interval =
                        Duration::from_millis(heartbeat_ms.load(Ordering::Acquire).max(5000));
                    if wake_app.wait_timeout(interval) || app_cancel.is_cancelled() {
                        break;
                    }
                    let now = Local::now().fixed_offset();
                    let locked = is_workstation_locked();
                    let was_locked = locked_flag.swap(locked, Ordering::AcqRel);
                    if locked {
                        if !was_locked
                            && let Some(mut session) = current.take()
                        {
                            session.end = Some(now);
                            if session.duration_seconds().unwrap_or(0.0) >= 1.0 {
                                let _ = tx.send(PlatformEvent::SessionCompleted(session));
                            }
                            *current_app.lock().unwrap_or_else(|e| e.into_inner()) = None;
                        }
                        continue;
                    }
                    let (bundle_id, app_name, window_title) = probe_foreground_process();
                    let switched = current.as_ref().is_none_or(|s| {
                        !s.bundle_id.eq_ignore_ascii_case(&bundle_id)
                            || (window_title.is_some() && s.window_title != window_title)
                    });
                    if switched {
                        if let Some(mut prev) = current.take() {
                            prev.end = Some(now);
                            if prev.duration_seconds().unwrap_or(0.0) >= 1.0 {
                                let _ = tx.send(PlatformEvent::SessionCompleted(prev));
                            }
                        }
                        let category = categories.category_for(&bundle_id);
                        *current_app.lock().unwrap_or_else(|e| e.into_inner()) =
                            Some(app_name.clone());
                        current = Some(FrontAppSession {
                            bundle_id,
                            app_name,
                            window_title,
                            start: now,
                            end: None,
                            category,
                        });
                    } else {
                        let _ = tx.send(PlatformEvent::Heartbeat(now, false));
                    }
                }
                if let Some(mut prev) = current.take() {
                    prev.end = Some(Local::now().fixed_offset());
                    if prev.duration_seconds().unwrap_or(0.0) >= 1.0 {
                        let _ = tx.send(PlatformEvent::SessionCompleted(prev));
                    }
                }
                *current_app.lock().unwrap_or_else(|e| e.into_inner()) = None;
            });
        match app_thread {
            Ok(handle) => {
                self.app_thread = Some(handle);
            }
            Err(err) => {
                self.stop();
                return Err(err.into());
            }
        }
        Ok(())
    }

    fn stop(&mut self) {
        self.wake.stop();
        let ctx = hook_context();
        ctx.running.store(false, Ordering::Release);
        let tid = ctx.hook_thread_id.load(Ordering::Acquire);
        if tid != 0 {
            unsafe {
                PostThreadMessageW(tid, WM_QUIT, 0, 0);
            }
        }
        if let Some(handle) = self.hook_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.cursor_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.app_thread.take() {
            let _ = handle.join();
        }
        *ctx.tx.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    fn update_track_sample_distance(&mut self, pixels: f64) {
        self.sample_distance_bits
            .store(pixels.clamp(5.0, 200.0).to_bits(), Ordering::Release);
    }

    fn update_heartbeat_interval_secs(&mut self, seconds: f64) {
        self.heartbeat_ms
            .store((seconds.clamp(5.0, 120.0) * 1000.0) as u64, Ordering::Release);
    }
}

impl Drop for WindowsBackend {
    fn drop(&mut self) {
        self.stop();
    }
}
