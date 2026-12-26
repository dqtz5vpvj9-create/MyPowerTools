//! Native macOS CoreGraphics gamma transfer-table display driver, AppKit click-through
//! overlay service with main-thread safety, CoreGraphics display reconfiguration watcher,
//! and lazy Carbon global hotkey service (`RegisterEventHotKey`).

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::{c_char, c_void};
use std::mem::{size_of, transmute};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::display::{
    BrokerOperationResult, DisplayChangeCallback, DisplayProfileIntent, DisplayService,
    DisplaySnapshot, DisplayWriterStatus, OverlayService,
};
use crate::gamma::{
    RAMP_LENGTH, GammaRamp, build_gamma_ramp, build_identity_ramp, to_transfer_table,
};
use crate::integration::{
    HotkeyDiagnostic, HotkeyPressCallback, HotkeyService, HotkeySyncItem, MacDispatchPolicy,
    ScreenFrame, decide_mac_dispatch_policy, parse_hotkey_gesture, plan_mac_overlay_windows,
    validate_and_plan_hotkeys,
};
use crate::shared::{MAX_BRIGHTNESS, MAX_KELVIN, MIN_BRIGHTNESS, MIN_KELVIN};
use crate::state::{OverlaySettings, OverlayState};

const CG_ERROR_SUCCESS: i32 = 0;
const K_CG_DISPLAY_BEGIN_CONFIGURATION_FLAG: u32 = 1 << 0;
const NS_WINDOW_STYLE_MASK_BORDERLESS: usize = 0;
const NS_BACKING_STORE_BUFFERED: usize = 2;
const MAIN_QUEUE_TIMEOUT: Duration = Duration::from_secs(2);
const HOTKEY_REPLY_TIMEOUT: Duration = Duration::from_secs(3);

// Carbon constants (matches `MacGlobalHotkeyService.cs`).
const HOTKEY_SIGNATURE: u32 = 0x4D50_5448; // 'MPTH'
const EVENT_CLASS_KEYBOARD: u32 = 0x6B65_7962; // 'keyb'
const EVENT_HOT_KEY_PRESSED: u32 = 5;
const PARAM_DIRECT_OBJECT: u32 = 0x2D2D_2D2D; // '----'
const TYPE_EVENT_HOT_KEY_ID: u32 = 0x686B_6964; // 'hkid'
const NO_ERR: i32 = 0;
const EVENT_NOT_HANDLED_ERR: i32 = -9874;
const EVENT_HOT_KEY_EXISTS_ERR: i32 = -9878;
const INITIAL_HOTKEY_ID: u32 = 1;

type Id = *mut c_void;
type Class = *mut c_void;
type Sel = *mut c_void;
type CGDisplayReconfigCallback = extern "C" fn(display: u32, flags: u32, user_info: *mut c_void);
type CarbonEventCallback =
    extern "C" fn(handler_call_ref: *mut c_void, the_event: *mut c_void, user_data: *mut c_void) -> i32;

#[repr(C)]
#[derive(Clone, Copy)]
struct CGPoint {
    x: f64,
    y: f64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CGSize {
    width: f64,
    height: f64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CGRect {
    origin: CGPoint,
    size: CGSize,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct EventHotKeyID {
    signature: u32,
    id: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct EventTypeSpec {
    event_class: u32,
    event_kind: u32,
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGGetActiveDisplayList(
        max_displays: u32,
        active_displays: *mut u32,
        display_count: *mut u32,
    ) -> i32;
    fn CGDisplayBounds(display: u32) -> CGRect;
    fn CGDisplayIsMain(display: u32) -> i32;
    fn CGDisplayIsBuiltin(display: u32) -> i32;
    fn CGDisplayCopyDisplayMode(display: u32) -> *mut c_void;
    fn CGDisplayModeGetRefreshRate(mode: *const c_void) -> f64;
    fn CGDisplayModeRelease(mode: *mut c_void);
    fn CGDisplayGammaTableCapacity(display: u32) -> u32;
    fn CGSetDisplayTransferByTable(
        display: u32,
        table_size: u32,
        red_table: *const f32,
        green_table: *const f32,
        blue_table: *const f32,
    ) -> i32;
    fn CGDisplayRestoreColorSyncSettings();
    fn CGDisplayRegisterReconfigurationCallback(
        callback: CGDisplayReconfigCallback,
        user_info: *mut c_void,
    ) -> i32;
    fn CGDisplayRemoveReconfigurationCallback(
        callback: CGDisplayReconfigCallback,
        user_info: *mut c_void,
    ) -> i32;
}

#[link(name = "objc")]
unsafe extern "C" {
    fn objc_getClass(name: *const c_char) -> Class;
    fn sel_registerName(name: *const c_char) -> Sel;
    fn objc_msgSend();
    #[cfg(target_arch = "x86_64")]
    fn objc_msgSend_stret();
    fn objc_autoreleasePoolPush() -> *mut c_void;
    fn objc_autoreleasePoolPop(pool: *mut c_void);
}

#[link(name = "AppKit", kind = "framework")]
unsafe extern "C" {
    static NSApp: Id;
}

unsafe extern "C" {
    static _dispatch_main_q: c_void;
    fn dispatch_async_f(
        queue: *const c_void,
        context: *mut c_void,
        work: extern "C" fn(*mut c_void),
    );
}

#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
    fn RegisterEventHotKey(
        hot_key_code: u32,
        hot_key_modifiers: u32,
        hot_key_id: EventHotKeyID,
        target: *mut c_void,
        options: u32,
        hot_key_ref: *mut *mut c_void,
    ) -> i32;
    fn UnregisterEventHotKey(hot_key_ref: *mut c_void) -> i32;
    fn GetEventDispatcherTarget() -> *mut c_void;
    fn GetCurrentEventQueue() -> *mut c_void;
    fn InstallEventHandler(
        target: *mut c_void,
        handler: CarbonEventCallback,
        num_types: usize,
        type_list: *const EventTypeSpec,
        user_data: *mut c_void,
        handler_ref: *mut *mut c_void,
    ) -> i32;
    fn RemoveEventHandler(handler_ref: *mut c_void) -> i32;
    fn GetEventParameter(
        the_event: *mut c_void,
        name: u32,
        desired_type: u32,
        actual_type: *mut u32,
        buffer_size: usize,
        actual_size: *mut usize,
        data: *mut c_void,
    ) -> i32;
    fn CreateEvent(
        allocator: *mut c_void,
        event_class: u32,
        kind: u32,
        time: f64,
        attributes: u32,
        the_event: *mut *mut c_void,
    ) -> i32;
    fn PostEventToQueue(queue: *mut c_void, the_event: *mut c_void, priority: i16) -> i32;
    fn ReceiveNextEvent(
        count: u32,
        types: *const EventTypeSpec,
        timeout: f64,
        pull_event: u8,
        next_event: *mut *mut c_void,
    ) -> i32;
    fn SendEventToEventTarget(the_event: *mut c_void, target: *mut c_void) -> i32;
    fn ReleaseEvent(the_event: *mut c_void);
}

// =========================================================================
// CoreGraphics display gamma driver
// =========================================================================

struct NativeDisplay {
    display_id: u32,
    id: String,
    name: String,
    left: i32,
    top: i32,
    width: i32,
    height: i32,
    refresh_rate_hz: i32,
    primary: bool,
    gamma_capacity: u32,
}

fn read_refresh_rate(display_id: u32) -> i32 {
    let mode = unsafe { CGDisplayCopyDisplayMode(display_id) };
    if mode.is_null() {
        return 0;
    }
    let hz = unsafe { CGDisplayModeGetRefreshRate(mode) };
    unsafe {
        CGDisplayModeRelease(mode);
    }
    hz.round() as i32
}

fn active_display_count() -> usize {
    let mut available: u32 = 0;
    let status = unsafe { CGGetActiveDisplayList(0, null_mut(), &raw mut available) };
    if status != CG_ERROR_SUCCESS {
        0
    } else {
        available as usize
    }
}

fn enumerate_native_displays() -> Vec<NativeDisplay> {
    let mut available: u32 = 0;
    let status = unsafe { CGGetActiveDisplayList(0, null_mut(), &raw mut available) };
    if status != CG_ERROR_SUCCESS || available == 0 {
        return Vec::new();
    }
    let mut ids = vec![0_u32; available as usize];
    let mut count: u32 = 0;
    let status = unsafe { CGGetActiveDisplayList(available, ids.as_mut_ptr(), &raw mut count) };
    if status != CG_ERROR_SUCCESS {
        return Vec::new();
    }
    ids.truncate(count as usize);
    ids.into_iter()
        .enumerate()
        .map(|(index, display_id)| {
            let bounds = unsafe { CGDisplayBounds(display_id) };
            let built_in = unsafe { CGDisplayIsBuiltin(display_id) } != 0;
            NativeDisplay {
                display_id,
                id: display_id.to_string(),
                name: if built_in {
                    "Built-in Display".to_owned()
                } else {
                    format!("Display {}", index + 1)
                },
                left: bounds.origin.x as i32,
                top: bounds.origin.y as i32,
                width: bounds.size.width as i32,
                height: bounds.size.height as i32,
                refresh_rate_hz: read_refresh_rate(display_id),
                primary: unsafe { CGDisplayIsMain(display_id) } != 0,
                gamma_capacity: unsafe { CGDisplayGammaTableCapacity(display_id) },
            }
        })
        .collect()
}

pub struct MacGammaDisplayService {
    terminal_offset: AtomicI32,
}

impl MacGammaDisplayService {
    pub fn new() -> Self {
        Self {
            terminal_offset: AtomicI32::new(0),
        }
    }

    fn apply_ramp(display_id: &str, ramp: &GammaRamp, reset: bool) -> BrokerOperationResult {
        let displays = enumerate_native_displays();
        let targets: Vec<&NativeDisplay> = displays
            .iter()
            .filter(|d| {
                display_id.eq_ignore_ascii_case("all") || d.id.eq_ignore_ascii_case(display_id)
            })
            .collect();
        if targets.is_empty() {
            return if display_id.eq_ignore_ascii_case("all") {
                BrokerOperationResult {
                    success: false,
                    state: "display-not-found".to_owned(),
                    message: "CoreGraphics exposed no active display target.".to_owned(),
                }
            } else {
                BrokerOperationResult {
                    success: false,
                    state: "display-not-found".to_owned(),
                    message: format!("Display target '{display_id}' was not found."),
                }
            };
        }

        let mut failures = Vec::new();
        let mut success_count = 0usize;
        for target in &targets {
            if target.gamma_capacity == 0 {
                failures.push(format!(
                    "{}: CGDisplayGammaTableCapacity reported no writable gamma table.",
                    target.id
                ));
                continue;
            }
            let table_size = (target.gamma_capacity as usize).min(RAMP_LENGTH);
            let red = to_transfer_table(&ramp.red, table_size);
            let green = to_transfer_table(&ramp.green, table_size);
            let blue = to_transfer_table(&ramp.blue, table_size);
            let error = unsafe {
                CGSetDisplayTransferByTable(
                    target.display_id,
                    table_size as u32,
                    red.as_ptr(),
                    green.as_ptr(),
                    blue.as_ptr(),
                )
            };
            if error == CG_ERROR_SUCCESS {
                success_count += 1;
            } else {
                failures.push(format!(
                    "{}: CGSetDisplayTransferByTable failed with CGError {error}.",
                    target.id
                ));
            }
        }

        if success_count == targets.len() {
            if reset {
                BrokerOperationResult {
                    success: true,
                    state: "reset".to_owned(),
                    message: format!(
                        "ScreenEase reset the macOS gamma ramp on {success_count} display device(s) and returned them to ColorSync."
                    ),
                }
            } else {
                BrokerOperationResult {
                    success: true,
                    state: "applied".to_owned(),
                    message: format!(
                        "ScreenEase applied the macOS gamma ramp on {success_count} display device(s)."
                    ),
                }
            }
        } else {
            let action = if reset { "reset" } else { "applied" };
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

impl DisplayService for MacGammaDisplayService {
    fn list_displays(&self) -> Vec<DisplaySnapshot> {
        enumerate_native_displays()
            .into_iter()
            .map(|d| DisplaySnapshot {
                id: d.id,
                name: d.name,
                state: "connected".to_owned(),
                width: d.width,
                height: d.height,
                refresh_rate_hz: d.refresh_rate_hz,
                orientation: if d.width >= d.height {
                    "landscape".to_owned()
                } else {
                    "portrait".to_owned()
                },
                primary: d.primary,
                detail: format!(
                    "Bounds {},{} {}x{}; CoreGraphics gamma-ramp target with a {}-entry transfer table",
                    d.left, d.top, d.width, d.height, d.gamma_capacity
                ),
            })
            .collect()
    }

    fn writer_status(&self) -> DisplayWriterStatus {
        let displays = enumerate_native_displays();
        if displays.is_empty() {
            return DisplayWriterStatus {
                available: false,
                state: "unavailable".to_owned(),
                message: "CoreGraphics reported no active display device.".to_owned(),
            };
        }
        let mut writable = 0usize;
        let mut failures = Vec::new();
        for display in &displays {
            if display.gamma_capacity > 0 {
                writable += 1;
            } else {
                failures.push(format!(
                    "{}: CGDisplayGammaTableCapacity reported no writable gamma table.",
                    display.id
                ));
            }
        }
        if writable > 0 {
            DisplayWriterStatus {
                available: true,
                state: "ready".to_owned(),
                message: format!(
                    "CoreGraphics gamma-ramp writer can address {writable} local display device(s)."
                ),
            }
        } else {
            DisplayWriterStatus {
                available: false,
                state: "unavailable".to_owned(),
                message: failures.join("; "),
            }
        }
    }

    fn apply_profile(&self, intent: &DisplayProfileIntent) -> BrokerOperationResult {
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
        let ramp = build_gamma_ramp(temperature, brightness, offset);
        Self::apply_ramp(&intent.display_id, &ramp, false)
    }

    fn reset(&self) -> Option<BrokerOperationResult> {
        let result = Self::apply_ramp("all", &build_identity_ramp(), true);
        unsafe {
            CGDisplayRestoreColorSyncSettings();
        }
        Some(result)
    }
}

// =========================================================================
// Native AppKit click-through overlay service (main-thread safe)
// =========================================================================

static MAC_OVERLAY_INSTANCE_SEQ: AtomicU64 = AtomicU64::new(1);

// Every NSWindow pointer inside this map is created, shown, hidden, and released exclusively
// on the AppKit main thread.
thread_local! {
    static MAC_OVERLAY_WINDOWS: RefCell<HashMap<u64, Vec<usize>>> = RefCell::new(HashMap::new());
}

struct DisplayWatchBox {
    callback: Mutex<Option<DisplayChangeCallback>>,
}

struct MacDisplayWatch {
    ptr: *const DisplayWatchBox,
}

unsafe impl Send for MacDisplayWatch {}
unsafe impl Sync for MacDisplayWatch {}

extern "C" fn cg_display_reconfig_cb(_display: u32, flags: u32, user_info: *mut c_void) {
    if (flags & K_CG_DISPLAY_BEGIN_CONFIGURATION_FLAG) != 0 || user_info.is_null() {
        return;
    }
    let watch = unsafe { &*(user_info as *const DisplayWatchBox) };
    let cb = watch
        .callback
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    if let Some(cb) = cb {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| cb()));
    }
}

#[inline]
unsafe fn msg_send_ptr() -> *const c_void {
    objc_msgSend as *const c_void
}

#[cfg(target_arch = "aarch64")]
#[inline]
unsafe fn send_rect(obj: Id, sel: Sel) -> CGRect {
    let f: unsafe extern "C" fn(Id, Sel) -> CGRect = unsafe { transmute(msg_send_ptr()) };
    unsafe { f(obj, sel) }
}

#[cfg(target_arch = "x86_64")]
#[inline]
unsafe fn send_rect(obj: Id, sel: Sel) -> CGRect {
    let f: unsafe extern "C" fn(Id, Sel) -> CGRect =
        unsafe { transmute(objc_msgSend_stret as *const c_void) };
    unsafe { f(obj, sel) }
}

#[inline]
unsafe fn send_id_0(obj: Id, sel: Sel) -> Id {
    let f: unsafe extern "C" fn(Id, Sel) -> Id = unsafe { transmute(msg_send_ptr()) };
    unsafe { f(obj, sel) }
}

#[inline]
unsafe fn send_bool_0(obj: Id, sel: Sel) -> bool {
    let f: unsafe extern "C" fn(Id, Sel) -> i8 = unsafe { transmute(msg_send_ptr()) };
    unsafe { f(obj, sel) != 0 }
}

#[inline]
unsafe fn send_usize_0(obj: Id, sel: Sel) -> usize {
    let f: unsafe extern "C" fn(Id, Sel) -> usize = unsafe { transmute(msg_send_ptr()) };
    unsafe { f(obj, sel) }
}

#[inline]
unsafe fn send_id_usize(obj: Id, sel: Sel, arg: usize) -> Id {
    let f: unsafe extern "C" fn(Id, Sel, usize) -> Id = unsafe { transmute(msg_send_ptr()) };
    unsafe { f(obj, sel, arg) }
}

#[inline]
unsafe fn send_void_0(obj: Id, sel: Sel) {
    let f: unsafe extern "C" fn(Id, Sel) = unsafe { transmute(msg_send_ptr()) };
    unsafe { f(obj, sel) };
}

#[inline]
unsafe fn send_void_id(obj: Id, sel: Sel, arg: Id) {
    let f: unsafe extern "C" fn(Id, Sel, Id) = unsafe { transmute(msg_send_ptr()) };
    unsafe { f(obj, sel, arg) };
}

#[inline]
unsafe fn send_void_bool(obj: Id, sel: Sel, arg: bool) {
    let f: unsafe extern "C" fn(Id, Sel, i8) = unsafe { transmute(msg_send_ptr()) };
    unsafe { f(obj, sel, i8::from(arg)) };
}

#[inline]
unsafe fn send_void_isize(obj: Id, sel: Sel, arg: isize) {
    let f: unsafe extern "C" fn(Id, Sel, isize) = unsafe { transmute(msg_send_ptr()) };
    unsafe { f(obj, sel, arg) };
}

#[inline]
unsafe fn send_void_usize(obj: Id, sel: Sel, arg: usize) {
    let f: unsafe extern "C" fn(Id, Sel, usize) = unsafe { transmute(msg_send_ptr()) };
    unsafe { f(obj, sel, arg) };
}

#[inline]
unsafe fn send_init_window(obj: Id, sel: Sel, rect: CGRect) -> Id {
    let f: unsafe extern "C" fn(Id, Sel, CGRect, usize, usize, i8) -> Id =
        unsafe { transmute(msg_send_ptr()) };
    unsafe { f(obj, sel, rect, NS_WINDOW_STYLE_MASK_BORDERLESS, NS_BACKING_STORE_BUFFERED, 0) }
}

#[inline]
unsafe fn send_srgb_color(cls: Class, sel: Sel, r: f64, g: f64, b: f64, a: f64) -> Id {
    let f: unsafe extern "C" fn(Class, Sel, f64, f64, f64, f64) -> Id =
        unsafe { transmute(msg_send_ptr()) };
    unsafe { f(cls, sel, r, g, b, a) }
}

fn is_main_thread() -> bool {
    let cls = unsafe { objc_getClass(c"NSThread".as_ptr()) };
    if cls.is_null() {
        return false;
    }
    let sel = unsafe { sel_registerName(c"isMainThread".as_ptr()) };
    unsafe { send_bool_0(cls, sel) }
}

fn is_appkit_initialized() -> bool {
    let ns_app = unsafe { NSApp };
    !ns_app.is_null()
}

struct MainQueueJob {
    work: Box<dyn FnOnce() -> Result<OverlayState, String> + Send>,
    reply: mpsc::Sender<Result<OverlayState, String>>,
}

extern "C" fn run_main_queue_job(context: *mut c_void) {
    if context.is_null() {
        return;
    }
    let job = unsafe { Box::from_raw(context as *mut MainQueueJob) };
    let pool = unsafe { objc_autoreleasePoolPush() };
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job.work))
        .unwrap_or_else(|_| Err("AppKit overlay main-thread task panicked.".to_owned()));
    unsafe {
        objc_autoreleasePoolPop(pool);
    }
    let _ = job.reply.send(result);
}

fn dispatch_on_appkit_main<F>(work: F) -> Result<OverlayState, String>
where
    F: FnOnce() -> Result<OverlayState, String> + Send + 'static,
{
    let policy = decide_mac_dispatch_policy(
        is_main_thread(),
        is_appkit_initialized(),
        active_display_count(),
    );
    match policy {
        MacDispatchPolicy::UnavailableNoDisplays => Err("no-displays".to_owned()),
        MacDispatchPolicy::UnavailableNoAppKit => Err("no-appkit".to_owned()),
        MacDispatchPolicy::DirectMainThread => {
            let pool = unsafe { objc_autoreleasePoolPush() };
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work))
                .unwrap_or_else(|_| Err("AppKit overlay operation panicked.".to_owned()));
            unsafe {
                objc_autoreleasePoolPop(pool);
            }
            result
        }
        MacDispatchPolicy::DispatchToMainQueue => {
            let (reply_tx, reply_rx) = mpsc::channel();
            let job = Box::new(MainQueueJob {
                work: Box::new(work),
                reply: reply_tx,
            });
            unsafe {
                dispatch_async_f(
                    &raw const _dispatch_main_q,
                    Box::into_raw(job).cast::<c_void>(),
                    run_main_queue_job,
                );
            }
            reply_rx
                .recv_timeout(MAIN_QUEUE_TIMEOUT)
                .map_err(|_| "Timed out waiting for AppKit main thread.".to_owned())?
        }
    }
}

fn destroy_mac_overlay_windows_on_main(instance_id: u64) {
    let windows = MAC_OVERLAY_WINDOWS.with(|cell| {
        cell.borrow_mut()
            .remove(&instance_id)
            .unwrap_or_default()
    });
    if windows.is_empty() {
        return;
    }
    let sel_order_out = unsafe { sel_registerName(c"orderOut:".as_ptr()) };
    let sel_close = unsafe { sel_registerName(c"close".as_ptr()) };
    let sel_release = unsafe { sel_registerName(c"release".as_ptr()) };
    for addr in windows {
        let win = addr as Id;
        if !win.is_null() {
            unsafe {
                send_void_id(win, sel_order_out, null_mut());
                send_void_0(win, sel_close);
                send_void_0(win, sel_release);
            }
        }
    }
}

fn apply_mac_overlay_on_main(
    instance_id: u64,
    has_windows: Arc<AtomicBool>,
    settings: OverlaySettings,
) -> Result<OverlayState, String> {
    destroy_mac_overlay_windows_on_main(instance_id);
    has_windows.store(false, Ordering::SeqCst);

    let ns_screen_cls = unsafe { objc_getClass(c"NSScreen".as_ptr()) };
    let ns_window_cls = unsafe { objc_getClass(c"NSWindow".as_ptr()) };
    let ns_color_cls = unsafe { objc_getClass(c"NSColor".as_ptr()) };
    if ns_screen_cls.is_null() || ns_window_cls.is_null() || ns_color_cls.is_null() {
        return Err("AppKit classes (NSScreen/NSWindow/NSColor) are unavailable.".to_owned());
    }

    let sel_screens = unsafe { sel_registerName(c"screens".as_ptr()) };
    let sel_count = unsafe { sel_registerName(c"count".as_ptr()) };
    let sel_object_at = unsafe { sel_registerName(c"objectAtIndex:".as_ptr()) };
    let sel_frame = unsafe { sel_registerName(c"frame".as_ptr()) };
    let screens_arr = unsafe { send_id_0(ns_screen_cls, sel_screens) };
    if screens_arr.is_null() {
        return Ok(OverlayState {
            enabled: false,
            opacity_percent: settings.opacity_percent,
            color_hex: settings.color_hex,
            window_count: 0,
            state: "unavailable".to_owned(),
            message: "AppKit exposed no active NSScreen entries.".to_owned(),
        });
    }

    let count = unsafe { send_usize_0(screens_arr, sel_count) };
    let mut frames = Vec::with_capacity(count);
    for idx in 0..count {
        let screen = unsafe { send_id_usize(screens_arr, sel_object_at, idx) };
        if screen.is_null() {
            continue;
        }
        let rect = unsafe { send_rect(screen, sel_frame) };
        frames.push(ScreenFrame {
            x: rect.origin.x,
            y: rect.origin.y,
            width: rect.size.width,
            height: rect.size.height,
        });
    }

    let specs = plan_mac_overlay_windows(&settings, &frames);
    if specs.is_empty() {
        return Ok(OverlayState {
            enabled: false,
            opacity_percent: settings.opacity_percent,
            color_hex: settings.color_hex,
            window_count: 0,
            state: "unavailable".to_owned(),
            message: "macOS reported no display suitable for an overlay window.".to_owned(),
        });
    }

    let sel_alloc = unsafe { sel_registerName(c"alloc".as_ptr()) };
    let sel_init = unsafe { sel_registerName(c"initWithContentRect:styleMask:backing:defer:".as_ptr()) };
    let sel_released_when_closed = unsafe { sel_registerName(c"setReleasedWhenClosed:".as_ptr()) };
    let sel_opaque = unsafe { sel_registerName(c"setOpaque:".as_ptr()) };
    let sel_has_shadow = unsafe { sel_registerName(c"setHasShadow:".as_ptr()) };
    let sel_ignores_mouse = unsafe { sel_registerName(c"setIgnoresMouseEvents:".as_ptr()) };
    let sel_can_hide = unsafe { sel_registerName(c"setCanHide:".as_ptr()) };
    let sel_hides_on_deact = unsafe { sel_registerName(c"setHidesOnDeactivate:".as_ptr()) };
    let sel_excl_menu = unsafe { sel_registerName(c"setExcludedFromWindowsMenu:".as_ptr()) };
    let sel_accepts_move = unsafe { sel_registerName(c"setAcceptsMouseMovedEvents:".as_ptr()) };
    let sel_level = unsafe { sel_registerName(c"setLevel:".as_ptr()) };
    let sel_behavior = unsafe { sel_registerName(c"setCollectionBehavior:".as_ptr()) };
    let sel_srgb = unsafe { sel_registerName(c"colorWithSRGBRed:green:blue:alpha:".as_ptr()) };
    let sel_bg = unsafe { sel_registerName(c"setBackgroundColor:".as_ptr()) };
    let sel_order_front = unsafe { sel_registerName(c"orderFrontRegardless".as_ptr()) };

    let mut created = Vec::with_capacity(specs.len());
    for spec in &specs {
        let color =
            unsafe { send_srgb_color(ns_color_cls, sel_srgb, spec.red, spec.green, spec.blue, spec.alpha) };
        if color.is_null() {
            continue;
        }
        let alloc = unsafe { send_id_0(ns_window_cls, sel_alloc) };
        if alloc.is_null() {
            continue;
        }
        let rect = CGRect {
            origin: CGPoint {
                x: spec.frame.x,
                y: spec.frame.y,
            },
            size: CGSize {
                width: spec.frame.width,
                height: spec.frame.height,
            },
        };
        let window = unsafe { send_init_window(alloc, sel_init, rect) };
        if window.is_null() {
            continue;
        }
        unsafe {
            send_void_bool(window, sel_released_when_closed, false);
            send_void_bool(window, sel_opaque, spec.opaque);
            send_void_bool(window, sel_has_shadow, spec.has_shadow);
            send_void_bool(window, sel_ignores_mouse, spec.ignores_mouse_events);
            send_void_bool(window, sel_can_hide, spec.can_hide);
            send_void_bool(window, sel_hides_on_deact, spec.hides_on_deactivate);
            send_void_bool(window, sel_excl_menu, spec.excluded_from_windows_menu);
            send_void_bool(window, sel_accepts_move, false);
            send_void_isize(window, sel_level, spec.window_level);
            send_void_usize(window, sel_behavior, spec.collection_behavior);
            send_void_id(window, sel_bg, color);
            send_void_0(window, sel_order_front);
        }
        created.push(window as usize);
    }

    let window_count = created.len();
    MAC_OVERLAY_WINDOWS.with(|cell| {
        if window_count > 0 {
            cell.borrow_mut().insert(instance_id, created);
        }
    });
    has_windows.store(window_count > 0, Ordering::SeqCst);

    Ok(OverlayState {
        enabled: window_count > 0,
        opacity_percent: settings.opacity_percent,
        color_hex: settings.color_hex,
        window_count: window_count as i32,
        state: if window_count == 0 {
            "unavailable".to_owned()
        } else if window_count == specs.len() {
            "applied".to_owned()
        } else {
            "partial".to_owned()
        },
        message: if window_count == 0 {
            "AppKit could not create any overlay window.".to_owned()
        } else {
            format!(
                "ScreenEase macOS overlay is active on {window_count} of {} display(s).",
                specs.len()
            )
        },
    })
}

pub struct MacOverlayService {
    instance_id: u64,
    state: Mutex<OverlayState>,
    has_windows: Arc<AtomicBool>,
    display_watch: Mutex<Option<MacDisplayWatch>>,
}

impl MacOverlayService {
    pub fn new() -> Self {
        Self {
            instance_id: MAC_OVERLAY_INSTANCE_SEQ.fetch_add(1, Ordering::Relaxed),
            state: Mutex::new(OverlayState::hidden(
                "#000000",
                "Screen overlay is hidden.",
            )),
            has_windows: Arc::new(AtomicBool::new(false)),
            display_watch: Mutex::new(None),
        }
    }

    fn clear_windows(&self) -> Result<(), String> {
        if !self.has_windows.load(Ordering::SeqCst) {
            return Ok(());
        }
        let instance_id = self.instance_id;
        let has_windows = Arc::clone(&self.has_windows);
        if is_main_thread() {
            let pool = unsafe { objc_autoreleasePoolPush() };
            destroy_mac_overlay_windows_on_main(instance_id);
            has_windows.store(false, Ordering::SeqCst);
            unsafe {
                objc_autoreleasePoolPop(pool);
            }
            Ok(())
        } else if is_appkit_initialized() {
            let (reply_tx, reply_rx) = mpsc::channel();
            let job = Box::new(MainQueueJob {
                work: Box::new(move || {
                    destroy_mac_overlay_windows_on_main(instance_id);
                    has_windows.store(false, Ordering::SeqCst);
                    Ok(OverlayState::hidden("#000000", "Screen overlay is hidden."))
                }),
                reply: reply_tx,
            });
            unsafe {
                dispatch_async_f(
                    &raw const _dispatch_main_q,
                    Box::into_raw(job).cast::<c_void>(),
                    run_main_queue_job,
                );
            }
            reply_rx
                .recv_timeout(MAIN_QUEUE_TIMEOUT)
                .map_err(|_| "Timed out destroying AppKit overlay windows.".to_owned())?
                .map(|_| ())
        } else {
            has_windows.store(false, Ordering::SeqCst);
            Ok(())
        }
    }
}

impl OverlayService for MacOverlayService {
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
        let instance_id = self.instance_id;
        let has_windows = Arc::clone(&self.has_windows);
        let work_settings = normalized.clone();
        match dispatch_on_appkit_main(move || {
            apply_mac_overlay_on_main(instance_id, has_windows, work_settings)
        }) {
            Ok(next) => {
                *self.state.lock().unwrap_or_else(|p| p.into_inner()) = next.clone();
                Ok(next)
            }
            Err(reason) if reason == "no-appkit" => {
                let next = OverlayState {
                    enabled: true,
                    opacity_percent: normalized.opacity_percent,
                    color_hex: normalized.color_hex,
                    window_count: 0,
                    state: "logical-only".to_owned(),
                    message: "Overlay settings were saved; AppKit main-thread event loop is unavailable in this process.".to_owned(),
                };
                *self.state.lock().unwrap_or_else(|p| p.into_inner()) = next.clone();
                Ok(next)
            }
            Err(reason) if reason == "no-displays" => {
                let next = OverlayState {
                    enabled: false,
                    opacity_percent: normalized.opacity_percent,
                    color_hex: normalized.color_hex,
                    window_count: 0,
                    state: "unavailable".to_owned(),
                    message: "CoreGraphics reported no active display for a macOS overlay window.".to_owned(),
                };
                *self.state.lock().unwrap_or_else(|p| p.into_inner()) = next.clone();
                Ok(next)
            }
            Err(err) => {
                let failed = OverlayState {
                    enabled: normalized.enabled,
                    opacity_percent: normalized.opacity_percent,
                    color_hex: normalized.color_hex,
                    window_count: 0,
                    state: "failed".to_owned(),
                    message: err.clone(),
                };
                *self.state.lock().unwrap_or_else(|p| p.into_inner()) = failed;
                anyhow::bail!("{err}")
            }
        }
    }

    fn hide(&self) -> anyhow::Result<OverlayState> {
        let clear = self.clear_windows();
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let hidden = OverlayState::hidden(&guard.color_hex, "Screen overlay is hidden.");
        *guard = hidden.clone();
        if let Err(err) = clear {
            anyhow::bail!("{err}");
        }
        Ok(hidden)
    }

    fn watch_displays(&self, callback: DisplayChangeCallback) -> anyhow::Result<()> {
        let mut guard = self
            .display_watch
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if let Some(existing) = guard.as_ref() {
            let box_ref = unsafe { &*existing.ptr };
            *box_ref.callback.lock().unwrap_or_else(|p| p.into_inner()) = Some(callback);
            return Ok(());
        }
        let watch_box = Arc::new(DisplayWatchBox {
            callback: Mutex::new(Some(callback)),
        });
        let raw = Arc::into_raw(watch_box);
        let status = unsafe {
            CGDisplayRegisterReconfigurationCallback(
                cg_display_reconfig_cb,
                raw.cast::<c_void>().cast_mut(),
            )
        };
        if status != CG_ERROR_SUCCESS {
            unsafe {
                drop(Arc::from_raw(raw));
            }
            anyhow::bail!("CGDisplayRegisterReconfigurationCallback failed with CGError {status}.");
        }
        *guard = Some(MacDisplayWatch { ptr: raw });
        Ok(())
    }

    fn unwatch_displays(&self) {
        let watch = self
            .display_watch
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        if let Some(watch) = watch {
            let box_ref = unsafe { &*watch.ptr };
            *box_ref.callback.lock().unwrap_or_else(|p| p.into_inner()) = None;
            unsafe {
                CGDisplayRemoveReconfigurationCallback(
                    cg_display_reconfig_cb,
                    watch.ptr.cast::<c_void>().cast_mut(),
                );
                drop(Arc::from_raw(watch.ptr));
            }
        }
    }

    fn shutdown(&self) {
        self.unwatch_displays();
        let _ = self.clear_windows();
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        *guard = OverlayState::hidden(&guard.color_hex, "Screen overlay is hidden.");
    }
}

impl Drop for MacOverlayService {
    fn drop(&mut self) {
        self.shutdown();
    }
}

// =========================================================================
// Lazy macOS Carbon global hotkey service (`RegisterEventHotKey`)
// =========================================================================

struct MacHotkeyShared {
    native_to_id: Mutex<HashMap<u32, String>>,
    handler: Mutex<Option<HotkeyPressCallback>>,
}

enum MacHotkeyCommand {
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

struct MacHotkeyWorker {
    tx: mpsc::Sender<MacHotkeyCommand>,
    event_queue: Arc<Mutex<usize>>,
    join: Option<JoinHandle<()>>,
}

extern "C" fn mac_hotkey_event_cb(
    _handler_call_ref: *mut c_void,
    the_event: *mut c_void,
    user_data: *mut c_void,
) -> i32 {
    if user_data.is_null() || the_event.is_null() {
        return EVENT_NOT_HANDLED_ERR;
    }
    let mut hotkey_id = EventHotKeyID {
        signature: 0,
        id: 0,
    };
    let status = unsafe {
        GetEventParameter(
            the_event,
            PARAM_DIRECT_OBJECT,
            TYPE_EVENT_HOT_KEY_ID,
            null_mut(),
            size_of::<EventHotKeyID>(),
            null_mut(),
            (&raw mut hotkey_id).cast::<c_void>(),
        )
    };
    if status != NO_ERR || hotkey_id.signature != HOTKEY_SIGNATURE {
        return EVENT_NOT_HANDLED_ERR;
    }
    let shared = unsafe { &*(user_data as *const MacHotkeyShared) };
    let id = shared
        .native_to_id
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(&hotkey_id.id)
        .cloned();
    if let Some(id) = id {
        let cb = shared
            .handler
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        if let Some(cb) = cb {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| cb(id)));
        }
    }
    NO_ERR
}

fn post_carbon_wake(event_queue: &Mutex<usize>) -> bool {
    let queue_addr = *event_queue.lock().unwrap_or_else(|p| p.into_inner());
    if queue_addr == 0 {
        return false;
    }
    let mut wake_event: *mut c_void = null_mut();
    let status = unsafe { CreateEvent(null_mut(), HOTKEY_SIGNATURE, 1, 0.0, 0, &raw mut wake_event) };
    if status != NO_ERR || wake_event.is_null() {
        return false;
    }
    let posted = unsafe { PostEventToQueue(queue_addr as *mut c_void, wake_event, 1) } == NO_ERR;
    unsafe {
        ReleaseEvent(wake_event);
    }
    posted
}

fn unregister_all_mac_hotkeys(
    registered: &mut HashMap<String, *mut c_void>,
    by_gesture: &mut HashMap<String, String>,
    shared: &MacHotkeyShared,
) {
    for (_, hotkey_ref) in registered.drain() {
        if !hotkey_ref.is_null() {
            unsafe {
                UnregisterEventHotKey(hotkey_ref);
            }
        }
    }
    by_gesture.clear();
    shared
        .native_to_id
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clear();
}

fn mac_hotkey_loop(
    rx: mpsc::Receiver<MacHotkeyCommand>,
    ready_tx: mpsc::Sender<Result<(), String>>,
    shared: Arc<MacHotkeyShared>,
    event_queue: Arc<Mutex<usize>>,
) {
    let queue = unsafe { GetCurrentEventQueue() };
    let event_types = [EventTypeSpec {
        event_class: EVENT_CLASS_KEYBOARD,
        event_kind: EVENT_HOT_KEY_PRESSED,
    }];
    let raw_shared = Arc::into_raw(Arc::clone(&shared));
    let mut handler_ref: *mut c_void = null_mut();
    let install_status = unsafe {
        InstallEventHandler(
            GetEventDispatcherTarget(),
            mac_hotkey_event_cb,
            event_types.len(),
            event_types.as_ptr(),
            raw_shared.cast::<c_void>().cast_mut(),
            &raw mut handler_ref,
        )
    };
    if install_status != NO_ERR {
        unsafe {
            drop(Arc::from_raw(raw_shared));
        }
        let _ = ready_tx.send(Err(format!(
            "InstallEventHandler failed with OSStatus {install_status}."
        )));
        return;
    }

    *event_queue.lock().unwrap_or_else(|p| p.into_inner()) = queue as usize;
    let _ = ready_tx.send(Ok(()));

    let mut next_native_id = INITIAL_HOTKEY_ID;
    let mut registered: HashMap<String, *mut c_void> = HashMap::new();
    let mut by_gesture: HashMap<String, String> = HashMap::new();
    let mut quit = false;

    while !quit {
        let mut next_event: *mut c_void = null_mut();
        let status = unsafe { ReceiveNextEvent(0, null(), -1.0, 1, &raw mut next_event) };
        if status != NO_ERR {
            break;
        }
        while let Ok(cmd) = rx.try_recv() {
            match cmd {
                MacHotkeyCommand::Apply { items, reply } => {
                    unregister_all_mac_hotkeys(&mut registered, &mut by_gesture, &shared);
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
                            Ok(p) => p,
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
                        let Some(key_code) = parsed.mac_key_code() else {
                            diags.push(HotkeyDiagnostic {
                                id: item.id,
                                title: item.title,
                                command_id: item.command_id,
                                gesture: parsed.normalized.clone(),
                                default_gesture: item.default_gesture,
                                enabled: true,
                                state: "failed".to_owned(),
                                message: format!(
                                    "Hotkey gesture '{}' has no macOS virtual key code.",
                                    parsed.normalized
                                ),
                            });
                            continue;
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
                                message: format!("Gesture conflicts with '{conflict_id}'."),
                            });
                            continue;
                        }
                        let native_id = next_native_id;
                        next_native_id = next_native_id.wrapping_add(1).max(1);
                        let hotkey_id = EventHotKeyID {
                            signature: HOTKEY_SIGNATURE,
                            id: native_id,
                        };
                        let mut hotkey_ref: *mut c_void = null_mut();
                        let status = unsafe {
                            RegisterEventHotKey(
                                u32::from(key_code),
                                parsed.carbon_modifiers(),
                                hotkey_id,
                                GetEventDispatcherTarget(),
                                0,
                                &raw mut hotkey_ref,
                            )
                        };
                        if status != NO_ERR || hotkey_ref.is_null() {
                            let state = if status == EVENT_HOT_KEY_EXISTS_ERR {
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
                                    "RegisterEventHotKey failed for '{}' with OSStatus {status}.",
                                    parsed.normalized
                                ),
                            });
                            continue;
                        }
                        by_gesture.insert(norm_key, item.id.clone());
                        shared
                            .native_to_id
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .insert(native_id, item.id.clone());
                        registered.insert(item.id.to_ascii_lowercase(), hotkey_ref);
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
                MacHotkeyCommand::UnregisterAll { reply } => {
                    unregister_all_mac_hotkeys(&mut registered, &mut by_gesture, &shared);
                    let _ = reply.send(());
                }
                MacHotkeyCommand::Shutdown { reply } => {
                    unregister_all_mac_hotkeys(&mut registered, &mut by_gesture, &shared);
                    let _ = reply.send(());
                    quit = true;
                    break;
                }
            }
        }
        if !next_event.is_null() {
            if !quit {
                unsafe {
                    SendEventToEventTarget(next_event, GetEventDispatcherTarget());
                }
            }
            unsafe {
                ReleaseEvent(next_event);
            }
        }
    }

    *event_queue.lock().unwrap_or_else(|p| p.into_inner()) = 0;
    unregister_all_mac_hotkeys(&mut registered, &mut by_gesture, &shared);
    if !handler_ref.is_null() {
        unsafe {
            RemoveEventHandler(handler_ref);
        }
    }
    unsafe {
        drop(Arc::from_raw(raw_shared));
    }
}

pub struct MacGlobalHotkeyService {
    worker: Mutex<Option<MacHotkeyWorker>>,
    diagnostics: Mutex<Vec<HotkeyDiagnostic>>,
    shared: Arc<MacHotkeyShared>,
    stopped: AtomicBool,
}

impl MacGlobalHotkeyService {
    pub fn new() -> Self {
        Self {
            worker: Mutex::new(None),
            diagnostics: Mutex::new(Vec::new()),
            shared: Arc::new(MacHotkeyShared {
                native_to_id: Mutex::new(HashMap::new()),
                handler: Mutex::new(None),
            }),
            stopped: AtomicBool::new(false),
        }
    }

    fn ensure_worker_locked(&self, guard: &mut Option<MacHotkeyWorker>) -> Result<(), String> {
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
        let shared = Arc::clone(&self.shared);
        let event_queue = Arc::new(Mutex::new(0_usize));
        let worker_queue = Arc::clone(&event_queue);
        let join = thread::Builder::new()
            .name("mpt-screenease-mac-hotkeys".to_owned())
            .spawn(move || mac_hotkey_loop(rx, ready_tx, shared, worker_queue))
            .map_err(|e| format!("Failed to start macOS hotkey thread: {e}"))?;
        ready_rx
            .recv_timeout(HOTKEY_REPLY_TIMEOUT)
            .map_err(|_| "macOS hotkey thread failed to initialize.".to_owned())??;
        *guard = Some(MacHotkeyWorker {
            tx,
            event_queue,
            join: Some(join),
        });
        Ok(())
    }

    fn stop_worker(&self) {
        let worker = self.worker.lock().unwrap_or_else(|p| p.into_inner()).take();
        if let Some(mut w) = worker {
            let (reply_tx, reply_rx) = mpsc::channel();
            if w.tx
                .send(MacHotkeyCommand::Shutdown { reply: reply_tx })
                .is_ok()
            {
                let _ = post_carbon_wake(&w.event_queue);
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

impl HotkeyService for MacGlobalHotkeyService {
    fn apply(&self, bindings: &[HotkeySyncItem]) -> Vec<HotkeyDiagnostic> {
        if self.stopped.load(Ordering::SeqCst) {
            let diags = validate_and_plan_hotkeys(
                bindings,
                "failed",
                "macOS global hotkey service is stopped.",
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
                w.tx.send(MacHotkeyCommand::Apply {
                    items: bindings.to_vec(),
                    reply: reply_tx,
                })
                .map_err(|_| "macOS hotkey worker stopped.".to_owned())?;
                if !post_carbon_wake(&w.event_queue) {
                    return Err("macOS hotkey run loop is not accepting commands.".to_owned());
                }
                Ok(())
            })
        };

        let diags = match send_res.and_then(|()| {
            reply_rx
                .recv_timeout(HOTKEY_REPLY_TIMEOUT)
                .map_err(|_| "macOS hotkey worker timed out.".to_owned())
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
        *self.shared.handler.lock().unwrap_or_else(|p| p.into_inner()) = handler;
    }

    fn unregister_all(&self) {
        let worker_info = {
            let guard = self.worker.lock().unwrap_or_else(|p| p.into_inner());
            guard
                .as_ref()
                .map(|w| (w.tx.clone(), Arc::clone(&w.event_queue)))
        };
        if let Some((tx, event_queue)) = worker_info {
            let (reply_tx, reply_rx) = mpsc::channel();
            if tx
                .send(MacHotkeyCommand::UnregisterAll { reply: reply_tx })
                .is_ok()
            {
                let _ = post_carbon_wake(&event_queue);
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

impl Drop for MacGlobalHotkeyService {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::SeqCst);
        self.stop_worker();
        *self.shared.handler.lock().unwrap_or_else(|p| p.into_inner()) = None;
    }
}
