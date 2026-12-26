//! Native Windows system tray icon, data-driven context menu, notifications, and
//! non-blocking RAII shutdown.
//!
//! Matches `src/MyPowerTools.Platform.Windows/WindowsTrayService.cs`:
//! - Hidden top-level window (NOT `HWND_MESSAGE`) so `TaskbarCreated`, `WM_QUERYENDSESSION`,
//!   and `WM_ENDSESSION` broadcasts are delivered reliably.
//! - `NOTIFYICON_VERSION_4` with `WM_APP + 0x4D` callback message.
//! - Explorer-restart recovery re-registering the icon on `TaskbarCreated`.
//! - Dedicated action dispatch worker so slow Core handlers never stall the Win32 message pump.
//! - Non-blocking `Drop` (posts `WM_CANCELMODE` + `WM_CLOSE` and never joins on the Core thread).

#[cfg(windows)]
use std::collections::VecDeque;
#[cfg(windows)]
use std::sync::{Arc, Mutex, mpsc};
#[cfg(windows)]
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
#[cfg(windows)]
use std::thread::JoinHandle;
use std::time::Duration;

use crate::error::PlatformError;
use crate::hotkey::{GlobalHotkeyService, HotkeyBinding, HotkeySyncResult};
use crate::icon::TrayIcon;
use crate::menu::{CompiledMenu, TrayMenuItem, default_tray_menu};

#[cfg_attr(not(windows), allow(dead_code))]
pub const MAX_TOOLTIP_UTF16_LEN: usize = 127;
#[cfg_attr(not(windows), allow(dead_code))]
pub const MAX_NOTIFICATION_TITLE_UTF16_LEN: usize = 63;
#[cfg_attr(not(windows), allow(dead_code))]
pub const MAX_NOTIFICATION_BODY_UTF16_LEN: usize = 255;

#[cfg(windows)]
const TRAY_ICON_ID: u32 = 1;
#[cfg(windows)]
const WM_TRAY_CALLBACK: u32 = windows_sys::Win32::UI::WindowsAndMessaging::WM_APP + 0x4D;
#[cfg(windows)]
const WM_TRAY_CONTROL: u32 = windows_sys::Win32::UI::WindowsAndMessaging::WM_APP + 0x4E;
#[cfg(windows)]
const NIN_KEYSELECT: u32 = 0x0401;

/// Configuration used to initialize a [`Tray`] instance.
#[derive(Debug, Clone)]
pub struct TrayOptions {
    /// Window title / application identity.
    pub app_id: String,
    /// Hover tooltip text (truncated cleanly to 127 UTF-16 code units).
    pub tooltip: String,
    /// Icon displayed in the notification area.
    pub icon: TrayIcon,
    /// Initial data-driven context menu items.
    pub menu: Vec<TrayMenuItem>,
}

impl Default for TrayOptions {
    fn default() -> Self {
        Self {
            app_id: "MyPowerTools".to_owned(),
            tooltip: "MyPowerTools".to_owned(),
            icon: TrayIcon::ProductDefault,
            menu: default_tray_menu(),
        }
    }
}

/// Validates a [`TrayIcon`] eagerly on the caller thread before posting to the UI thread.
fn validate_icon_eagerly(icon: &TrayIcon) -> Result<(), PlatformError> {
    match icon {
        TrayIcon::ProductDefault | TrayIcon::SystemDefault => Ok(()),
        TrayIcon::File(path) => {
            let s = path.to_str().ok_or_else(|| {
                PlatformError::Validation("Tray icon path contains non-UTF-8 characters.".to_owned())
            })?;
            if s.trim().is_empty() || crate::wide::has_interior_nul(s) {
                return Err(PlatformError::Validation(
                    "Tray icon path must be non-empty and free of NUL characters.".to_owned(),
                ));
            }
            Ok(())
        }
        TrayIcon::IcoBytes(bytes) => {
            crate::icon::parse_ico_entries(bytes)?;
            Ok(())
        }
        TrayIcon::Rgba {
            width,
            height,
            pixels,
        } => crate::icon::validate_rgba(*width, *height, pixels),
    }
}

/// Normalizes a tooltip string matching `WindowsTrayService.Trim`.
pub fn normalize_tooltip(value: &str) -> String {
    let trimmed = value.trim();
    let effective = if trimmed.is_empty() {
        "MyPowerTools"
    } else {
        trimmed
    };
    crate::wide::truncate_utf16(effective, MAX_TOOLTIP_UTF16_LEN)
}

#[cfg(windows)]
enum TrayControlCommand {
    SetMenu {
        items: Vec<TrayMenuItem>,
        compiled: CompiledMenu,
    },
    SetTooltip(String),
    SetIcon(TrayIcon),
    ShowNotification {
        title: String,
        body: String,
    },
}

/// Handle to a running Windows tray icon and its optional global hotkey service.
///
/// Dropping [`Tray`] triggers non-blocking RAII shutdown so the Core thread is never blocked.
/// Call [`Tray::shutdown_and_wait`] when explicit teardown confirmation is desired.
#[cfg(windows)]
pub struct Tray {
    shared: Arc<TrayShared>,
    ui_thread: Option<JoinHandle<()>>,
    dispatch_thread: Option<JoinHandle<()>>,
    hotkeys: Mutex<Option<GlobalHotkeyService>>,
}

#[cfg(windows)]
struct TrayShared {
    hwnd: Mutex<isize>,
    running: AtomicBool,
    shutting_down: AtomicBool,
    commands: Mutex<VecDeque<TrayControlCommand>>,
    dispatch_tx: Mutex<Option<mpsc::Sender<String>>>,
}

#[cfg(windows)]
impl Tray {
    /// Starts the Windows tray icon with explicit [`TrayOptions`].
    pub fn start(
        options: TrayOptions,
        on_action: impl Fn(String) + Send + Sync + 'static,
    ) -> anyhow::Result<Self> {
        use std::thread;

        let initial_compiled = CompiledMenu::compile(&options.menu)?;
        validate_icon_eagerly(&options.icon)?;

        let (dispatch_tx, dispatch_rx) = mpsc::channel::<String>();
        let shared = Arc::new(TrayShared {
            hwnd: Mutex::new(0),
            running: AtomicBool::new(false),
            shutting_down: AtomicBool::new(false),
            commands: Mutex::new(VecDeque::new()),
            dispatch_tx: Mutex::new(Some(dispatch_tx)),
        });

        let dispatch_shared = Arc::clone(&shared);
        let dispatch_thread = thread::Builder::new()
            .name("mpt-windows-tray-dispatch".to_owned())
            .spawn(move || {
                while let Ok(action_id) = dispatch_rx.recv() {
                    if dispatch_shared.shutting_down.load(Ordering::Acquire) {
                        break;
                    }
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        on_action(action_id);
                    }));
                }
            })?;

        let (ready_tx, ready_rx) = mpsc::channel::<Result<(), PlatformError>>();
        let ui_shared = Arc::clone(&shared);
        let ui_thread = match thread::Builder::new()
            .name("mpt-windows-tray".to_owned())
            .spawn(move || run_tray_loop(options, initial_compiled, ui_shared, ready_tx))
        {
            Ok(handle) => handle,
            Err(err) => {
                // Break the dispatch_tx Arc cycle so dispatch_thread exits cleanly.
                shared.shutting_down.store(true, Ordering::Release);
                if let Ok(mut tx) = shared.dispatch_tx.lock() {
                    *tx = None;
                }
                return Err(err.into());
            }
        };

        match ready_rx.recv_timeout(Duration::from_secs(10)) {
            Ok(Ok(())) => Ok(Self {
                shared,
                ui_thread: Some(ui_thread),
                dispatch_thread: Some(dispatch_thread),
                hotkeys: Mutex::new(None),
            }),
            Ok(Err(err)) => {
                shared.shutting_down.store(true, Ordering::Release);
                if let Ok(mut tx) = shared.dispatch_tx.lock() {
                    *tx = None;
                }
                Err(err.into())
            }
            Err(_) => {
                let tray = Self {
                    shared,
                    ui_thread: Some(ui_thread),
                    dispatch_thread: Some(dispatch_thread),
                    hotkeys: Mutex::new(None),
                };
                tray.request_shutdown();
                Err(PlatformError::Timeout("Windows tray initialization timed out.").into())
            }
        }
    }

    /// Replaces the data-driven tray context menu without blocking the Core thread.
    pub fn set_menu(&self, items: Vec<TrayMenuItem>) -> anyhow::Result<()> {
        let compiled = CompiledMenu::compile(&items)?;
        self.enqueue_control(TrayControlCommand::SetMenu { items, compiled })
    }

    /// Updates the tray tooltip text (truncated to 127 UTF-16 code units).
    pub fn set_tooltip(&self, tooltip: impl Into<String>) -> anyhow::Result<()> {
        self.enqueue_control(TrayControlCommand::SetTooltip(normalize_tooltip(
            &tooltip.into(),
        )))
    }

    /// Updates the tray icon from any supported [`TrayIcon`] source.
    pub fn set_icon(&self, icon: TrayIcon) -> anyhow::Result<()> {
        validate_icon_eagerly(&icon)?;
        self.enqueue_control(TrayControlCommand::SetIcon(icon))
    }

    /// Displays a shell balloon notification attached to the tray icon.
    pub fn show_notification(
        &self,
        title: impl Into<String>,
        body: impl Into<String>,
    ) -> anyhow::Result<()> {
        let title = crate::wide::truncate_utf16(&title.into(), MAX_NOTIFICATION_TITLE_UTF16_LEN);
        let body = crate::wide::truncate_utf16(&body.into(), MAX_NOTIFICATION_BODY_UTF16_LEN);
        self.enqueue_control(TrayControlCommand::ShowNotification { title, body })
    }

    /// Atomically updates global hotkey bindings routed into this tray's action callback.
    ///
    /// Lazily starts a dedicated [`GlobalHotkeyService`] so hotkeys never stall while a popup
    /// menu is open. Each pressed hotkey emits `binding.action` (e.g. `"palette"` or
    /// `"hotkey:<id>"`).
    pub fn sync_hotkeys(&self, bindings: &[HotkeyBinding]) -> anyhow::Result<Vec<HotkeySyncResult>> {
        if self.shared.shutting_down.load(Ordering::Acquire) {
            return Err(PlatformError::Closed("Tray is shutting down.").into());
        }
        let mut guard = self
            .hotkeys
            .lock()
            .map_err(|_| PlatformError::Closed("Tray hotkey slot poisoned."))?;
        // Re-check inside the lock so shutdown cannot miss a lazily created service.
        if self.shared.shutting_down.load(Ordering::Acquire) {
            return Err(PlatformError::Closed("Tray is shutting down.").into());
        }
        if guard.is_none() {
            let shared = Arc::clone(&self.shared);
            let service = GlobalHotkeyService::start(move |invocation| {
                dispatch_action(&shared, invocation.action);
            })?;
            *guard = Some(service);
        }
        if self.shared.shutting_down.load(Ordering::Acquire) {
            if let Some(service) = guard.take() {
                service.request_shutdown();
            }
            return Err(PlatformError::Closed("Tray is shutting down.").into());
        }
        let results = guard.as_ref().expect("hotkey service initialized").sync_bindings(bindings)?;
        Ok(results)
    }

    /// Unregisters all global hotkeys previously registered through [`Tray::sync_hotkeys`].
    pub fn unregister_all_hotkeys(&self) -> anyhow::Result<()> {
        let guard = self
            .hotkeys
            .lock()
            .map_err(|_| PlatformError::Closed("Tray hotkey slot poisoned."))?;
        if let Some(service) = guard.as_ref() {
            service.unregister_all()?;
        }
        Ok(())
    }

    /// Returns `true` while the tray message loop is active and shutdown has not been requested.
    pub fn is_running(&self) -> bool {
        self.shared.running.load(Ordering::Acquire)
            && !self.shared.shutting_down.load(Ordering::Acquire)
    }

    /// Requests non-blocking shutdown of the tray window, callback worker, and hotkey loop.
    pub fn request_shutdown(&self) {
        if self.shared.shutting_down.swap(true, Ordering::AcqRel) {
            return;
        }
        if let Ok(mut tx) = self.shared.dispatch_tx.lock() {
            *tx = None;
        }
        if let Ok(mut guard) = self.hotkeys.lock() {
            if let Some(service) = guard.take() {
                service.request_shutdown();
            }
        }
        if let Ok(hwnd_guard) = self.shared.hwnd.lock() {
            let raw = *hwnd_guard;
            if raw != 0 {
                let hwnd = raw as windows_sys::Win32::Foundation::HWND;
                unsafe {
                    // Dismiss any open popup menu before closing so the loop exits immediately.
                    windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW(
                        hwnd,
                        windows_sys::Win32::UI::WindowsAndMessaging::WM_CANCELMODE,
                        0,
                        0,
                    );
                    windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW(
                        hwnd,
                        windows_sys::Win32::UI::WindowsAndMessaging::WM_CLOSE,
                        0,
                        0,
                    );
                }
            }
        }
    }

    /// Shuts down and waits up to `timeout` for the tray and hotkey threads to finish cleanly.
    pub fn shutdown_and_wait(mut self, timeout: Duration) -> bool {
        use std::time::Instant;

        let hotkeys = self.hotkeys.lock().ok().and_then(|mut guard| guard.take());
        self.request_shutdown();
        if let Some(service) = hotkeys.as_ref() {
            service.request_shutdown();
        }
        let deadline = Instant::now() + timeout;
        let mut exited = true;
        if let Some(handle) = self.ui_thread.take() {
            exited &= join_with_deadline(handle, deadline);
        }
        if let Some(handle) = self.dispatch_thread.take() {
            exited &= join_with_deadline(handle, deadline);
        }
        if let Some(service) = hotkeys {
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .unwrap_or(Duration::ZERO);
            exited &= service.shutdown_and_wait(remaining);
        }
        exited
    }

    fn enqueue_control(&self, command: TrayControlCommand) -> anyhow::Result<()> {
        if self.shared.shutting_down.load(Ordering::Acquire) {
            return Err(PlatformError::Closed("Tray is shutting down.").into());
        }
        let hwnd_raw = *self
            .shared
            .hwnd
            .lock()
            .map_err(|_| PlatformError::Closed("Tray hwnd slot poisoned."))?;
        if hwnd_raw == 0 {
            return Err(PlatformError::Closed("Tray window is not active.").into());
        }
        {
            let mut queue = self
                .shared
                .commands
                .lock()
                .map_err(|_| PlatformError::Closed("Tray control queue poisoned."))?;
            queue.push_back(command);
        }
        let current_hwnd = *self
            .shared
            .hwnd
            .lock()
            .map_err(|_| PlatformError::Closed("Tray hwnd slot poisoned."))?;
        if current_hwnd == 0 {
            if let Ok(mut queue) = self.shared.commands.lock() {
                let _ = queue.pop_back();
            }
            return Err(PlatformError::Closed("Tray window is not active.").into());
        }
        let ok = unsafe {
            windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW(
                current_hwnd as windows_sys::Win32::Foundation::HWND,
                WM_TRAY_CONTROL,
                0,
                0,
            )
        };
        if ok == 0 {
            return Err(PlatformError::os("PostMessageW(WM_TRAY_CONTROL)", unsafe {
                windows_sys::Win32::Foundation::GetLastError()
            })
            .into());
        }
        Ok(())
    }
}

#[cfg(windows)]
impl Drop for Tray {
    fn drop(&mut self) {
        self.request_shutdown();
    }
}

#[cfg(windows)]
fn dispatch_action(shared: &Arc<TrayShared>, action_id: String) {
    if shared.shutting_down.load(Ordering::Acquire) {
        return;
    }
    if let Ok(guard) = shared.dispatch_tx.lock() {
        if let Some(tx) = guard.as_ref() {
            let _ = tx.send(action_id);
        }
    }
}

#[cfg(windows)]
fn join_with_deadline(handle: JoinHandle<()>, deadline: std::time::Instant) -> bool {
    use std::time::Instant;

    while !handle.is_finished() {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let _ = handle.join();
    true
}

#[cfg(windows)]
struct TrayThreadState {
    shared: Arc<TrayShared>,
    hwnd: std::cell::Cell<windows_sys::Win32::Foundation::HWND>,
    icon_added: std::cell::Cell<bool>,
    menu_open: std::cell::Cell<bool>,
    owned_icon: std::cell::RefCell<Option<crate::icon::OwnedIcon>>,
    tooltip: std::cell::RefCell<String>,
    menu: std::cell::RefCell<Vec<TrayMenuItem>>,
    compiled_menu: std::cell::RefCell<CompiledMenu>,
    taskbar_created_msg: u32,
}

#[cfg(windows)]
thread_local! {
    static TRAY_STATE: std::cell::RefCell<Option<std::rc::Rc<TrayThreadState>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(windows)]
static NEXT_CLASS_SEQ: AtomicU64 = AtomicU64::new(1);

#[cfg(windows)]
fn run_tray_loop(
    options: TrayOptions,
    initial_compiled: CompiledMenu,
    shared: Arc<TrayShared>,
    ready_tx: mpsc::Sender<Result<(), PlatformError>>,
) {
    use std::mem::{size_of, zeroed};
    use std::ptr;
    use std::rc::Rc;
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::Shell::{
        NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_SETVERSION, NOTIFYICON_VERSION_4,
        Shell_NotifyIconW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, DispatchMessageW, GetMessageW, MSG, RegisterClassExW,
        RegisterWindowMessageW, TranslateMessage, UnregisterClassW, WNDCLASSEXW,
    };
    use crate::wide::to_wide_null;

    if shared.shutting_down.load(Ordering::Acquire) {
        let _ = ready_tx.send(Err(PlatformError::Closed("Tray is shutting down.")));
        return;
    }

    let instance = unsafe { GetModuleHandleW(ptr::null()) };
    let seq = NEXT_CLASS_SEQ.fetch_add(1, Ordering::Relaxed);
    let class_name = format!("MyPowerToolsTrayWindow_{}_{}", std::process::id(), seq);
    let class_name_wide = to_wide_null(&class_name);
    let window_title_wide = to_wide_null(&options.app_id);
    let taskbar_msg_wide = to_wide_null("TaskbarCreated");
    let taskbar_created_msg = unsafe { RegisterWindowMessageW(taskbar_msg_wide.as_ptr()) };

    let mut wc: WNDCLASSEXW = unsafe { zeroed() };
    wc.cbSize = size_of::<WNDCLASSEXW>() as u32;
    wc.lpfnWndProc = Some(tray_wnd_proc);
    wc.hInstance = instance;
    wc.lpszClassName = class_name_wide.as_ptr();

    let atom = unsafe { RegisterClassExW(&wc) };
    if atom == 0 {
        let _ = ready_tx.send(Err(PlatformError::os("RegisterClassExW", unsafe {
            GetLastError()
        })));
        return;
    }

    let initial_icon = match crate::icon::create_hicon(&options.icon) {
        Ok(icon) => icon,
        Err(err) => {
            unsafe {
                UnregisterClassW(class_name_wide.as_ptr(), instance);
            }
            let _ = ready_tx.send(Err(err));
            return;
        }
    };

    let initial_tooltip = normalize_tooltip(&options.tooltip);
    let state = Rc::new(TrayThreadState {
        shared: Arc::clone(&shared),
        hwnd: std::cell::Cell::new(ptr::null_mut()),
        icon_added: std::cell::Cell::new(false),
        menu_open: std::cell::Cell::new(false),
        owned_icon: std::cell::RefCell::new(Some(initial_icon)),
        tooltip: std::cell::RefCell::new(initial_tooltip.clone()),
        menu: std::cell::RefCell::new(options.menu),
        compiled_menu: std::cell::RefCell::new(initial_compiled),
        taskbar_created_msg,
    });
    TRAY_STATE.with(|slot| {
        *slot.borrow_mut() = Some(Rc::clone(&state));
    });

    // Hidden top-level window (NOT HWND_MESSAGE) so TaskbarCreated and WM_ENDSESSION arrive.
    let hwnd = unsafe {
        CreateWindowExW(
            0,
            class_name_wide.as_ptr(),
            window_title_wide.as_ptr(),
            0,
            0,
            0,
            0,
            0,
            ptr::null_mut(),
            ptr::null_mut(),
            instance,
            ptr::null(),
        )
    };
    if hwnd.is_null() {
        let err = PlatformError::os("CreateWindowExW", unsafe { GetLastError() });
        TRAY_STATE.with(|slot| {
            *slot.borrow_mut() = None;
        });
        unsafe {
            UnregisterClassW(class_name_wide.as_ptr(), instance);
        }
        let _ = ready_tx.send(Err(err));
        return;
    }

    state.hwnd.set(hwnd);
    let aborted_during_start = {
        let Ok(mut guard) = shared.hwnd.lock() else {
            cleanup_tray_state(&state);
            unsafe {
                DestroyWindow(hwnd);
                UnregisterClassW(class_name_wide.as_ptr(), instance);
            }
            TRAY_STATE.with(|slot| {
                *slot.borrow_mut() = None;
            });
            let _ = ready_tx.send(Err(PlatformError::Closed("Tray hwnd slot poisoned.")));
            return;
        };
        if shared.shutting_down.load(Ordering::Acquire) {
            true
        } else {
            *guard = hwnd as isize;
            false
        }
    };
    if aborted_during_start {
        cleanup_tray_state(&state);
        unsafe {
            DestroyWindow(hwnd);
            UnregisterClassW(class_name_wide.as_ptr(), instance);
        }
        TRAY_STATE.with(|slot| {
            *slot.borrow_mut() = None;
        });
        let _ = ready_tx.send(Err(PlatformError::Closed("Tray is shutting down.")));
        return;
    }

    let icon_handle = state
        .owned_icon
        .borrow()
        .as_ref()
        .expect("initial icon present")
        .as_raw();
    let mut nid = make_notify_icon_data(hwnd);
    nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
    nid.uCallbackMessage = WM_TRAY_CALLBACK;
    nid.hIcon = icon_handle;
    nid.szTip = crate::wide::to_wide_fixed(&initial_tooltip);

    if unsafe { Shell_NotifyIconW(NIM_ADD, &mut nid) } == 0 {
        let err = PlatformError::os("Shell_NotifyIconW(NIM_ADD)", unsafe { GetLastError() });
        if let Ok(mut guard) = shared.hwnd.lock() {
            *guard = 0;
        }
        unsafe {
            DestroyWindow(hwnd);
            UnregisterClassW(class_name_wide.as_ptr(), instance);
        }
        TRAY_STATE.with(|slot| {
            *slot.borrow_mut() = None;
        });
        let _ = ready_tx.send(Err(err));
        return;
    }

    nid.Anonymous.uVersion = NOTIFYICON_VERSION_4;
    unsafe {
        Shell_NotifyIconW(NIM_SETVERSION, &mut nid);
    }
    state.icon_added.set(true);
    shared.running.store(true, Ordering::Release);
    let _ = ready_tx.send(Ok(()));

    let mut msg: MSG = unsafe { zeroed() };
    if !shared.shutting_down.load(Ordering::Acquire) {
        while unsafe { GetMessageW(&mut msg, ptr::null_mut(), 0, 0) } > 0 {
            unsafe {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }

    // Defensive cleanup if WM_DESTROY did not already run.
    cleanup_tray_state(&state);
    if let Ok(mut queue) = shared.commands.lock() {
        queue.clear();
    }
    shared.running.store(false, Ordering::Release);
    if let Ok(mut guard) = shared.hwnd.lock() {
        *guard = 0;
    }
    TRAY_STATE.with(|slot| {
        *slot.borrow_mut() = None;
    });
    unsafe {
        UnregisterClassW(class_name_wide.as_ptr(), instance);
    }
}

#[cfg(windows)]
fn make_notify_icon_data(
    hwnd: windows_sys::Win32::Foundation::HWND,
) -> windows_sys::Win32::UI::Shell::NOTIFYICONDATAW {
    use std::mem::{size_of, zeroed};
    use windows_sys::Win32::UI::Shell::NOTIFYICONDATAW;

    let mut data: NOTIFYICONDATAW = unsafe { zeroed() };
    data.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
    data.hWnd = hwnd;
    data.uID = TRAY_ICON_ID;
    data
}

#[cfg(windows)]
fn cleanup_tray_state(state: &TrayThreadState) {
    let hwnd = state.hwnd.get();
    if state.icon_added.replace(false) && !hwnd.is_null() {
        let mut nid = make_notify_icon_data(hwnd);
        unsafe {
            windows_sys::Win32::UI::Shell::Shell_NotifyIconW(
                windows_sys::Win32::UI::Shell::NIM_DELETE,
                &mut nid,
            );
        }
    }
    state.owned_icon.borrow_mut().take();
}

#[cfg(windows)]
fn restore_tray_icon(state: &TrayThreadState) {
    use windows_sys::Win32::UI::Shell::{
        NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_MODIFY, NIM_SETVERSION, NOTIFYICON_VERSION_4,
        Shell_NotifyIconW,
    };

    if state.shared.shutting_down.load(Ordering::Acquire) {
        return;
    }
    let hwnd = state.hwnd.get();
    let Some(icon_handle) = state.owned_icon.borrow().as_ref().map(crate::icon::OwnedIcon::as_raw)
    else {
        return;
    };
    let tooltip = state.tooltip.borrow().clone();

    let mut nid = make_notify_icon_data(hwnd);
    nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
    nid.uCallbackMessage = WM_TRAY_CALLBACK;
    nid.hIcon = icon_handle;
    nid.szTip = crate::wide::to_wide_fixed(&tooltip);

    let mut ok = unsafe { Shell_NotifyIconW(NIM_ADD, &mut nid) } != 0;
    if !ok {
        ok = unsafe { Shell_NotifyIconW(NIM_MODIFY, &mut nid) } != 0;
    }
    if ok {
        nid.Anonymous.uVersion = NOTIFYICON_VERSION_4;
        unsafe {
            Shell_NotifyIconW(NIM_SETVERSION, &mut nid);
        }
        state.icon_added.set(true);
    }
}

#[cfg(windows)]
fn drain_control_commands(state: &TrayThreadState) {
    use windows_sys::Win32::UI::Shell::{
        NIF_ICON, NIF_INFO, NIF_TIP, NIIF_INFO, NIM_MODIFY, Shell_NotifyIconW,
    };

    if state.shared.shutting_down.load(Ordering::Acquire) {
        return;
    }
    let commands: Vec<TrayControlCommand> = match state.shared.commands.lock() {
        Ok(mut queue) => queue.drain(..).collect(),
        Err(_) => return,
    };
    let hwnd = state.hwnd.get();
    if hwnd.is_null() {
        return;
    }

    for cmd in commands {
        if state.shared.shutting_down.load(Ordering::Acquire) {
            break;
        }
        match cmd {
            TrayControlCommand::SetMenu { items, compiled } => {
                *state.menu.borrow_mut() = items;
                *state.compiled_menu.borrow_mut() = compiled;
            }
            TrayControlCommand::SetTooltip(tooltip) => {
                let mut nid = make_notify_icon_data(hwnd);
                nid.uFlags = NIF_TIP;
                nid.szTip = crate::wide::to_wide_fixed(&tooltip);
                if unsafe { Shell_NotifyIconW(NIM_MODIFY, &mut nid) } != 0 {
                    *state.tooltip.borrow_mut() = tooltip;
                }
            }
            TrayControlCommand::SetIcon(icon_spec) => {
                let Ok(new_icon) = crate::icon::create_hicon(&icon_spec) else {
                    continue;
                };
                let mut nid = make_notify_icon_data(hwnd);
                nid.uFlags = NIF_ICON;
                nid.hIcon = new_icon.as_raw();
                if unsafe { Shell_NotifyIconW(NIM_MODIFY, &mut nid) } != 0 {
                    *state.owned_icon.borrow_mut() = Some(new_icon);
                }
                // If NIM_MODIFY failed, `new_icon` drops cleanly and old icon remains live.
            }
            TrayControlCommand::ShowNotification { title, body } => {
                let mut nid = make_notify_icon_data(hwnd);
                nid.uFlags = NIF_INFO;
                nid.szInfoTitle = crate::wide::to_wide_fixed(&title);
                nid.szInfo = crate::wide::to_wide_fixed(&body);
                nid.Anonymous.uTimeout = 5000;
                nid.dwInfoFlags = NIIF_INFO;
                unsafe {
                    Shell_NotifyIconW(NIM_MODIFY, &mut nid);
                }
            }
        }
    }
}

#[cfg(windows)]
struct MenuOpenReset<'a>(&'a std::cell::Cell<bool>);

#[cfg(windows)]
impl Drop for MenuOpenReset<'_> {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

#[cfg(windows)]
fn show_context_menu(state: &TrayThreadState) {
    use std::ptr;
    use windows_sys::Win32::Foundation::POINT;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        DestroyMenu, GetCursorPos, PostMessageW, SetForegroundWindow, TPM_RETURNCMD,
        TPM_RIGHTBUTTON, TrackPopupMenu, WM_NULL,
    };

    if state.shared.shutting_down.load(Ordering::Acquire) {
        return;
    }
    if state.menu_open.replace(true) {
        return;
    }
    let _menu_guard = MenuOpenReset(&state.menu_open);

    let hwnd = state.hwnd.get();
    // Clone menu items and release RefCell borrow BEFORE TrackPopupMenu enters a modal loop.
    let items = state.menu.borrow().clone();
    let Ok((hmenu, compiled)) = crate::menu::build_popup_menu(&items) else {
        return;
    };

    let mut point = POINT { x: 0, y: 0 };
    unsafe {
        SetForegroundWindow(hwnd);
        GetCursorPos(&mut point);
    }
    let selected = unsafe {
        TrackPopupMenu(
            hmenu,
            TPM_RETURNCMD | TPM_RIGHTBUTTON,
            point.x,
            point.y,
            0,
            hwnd,
            ptr::null(),
        )
    };
    unsafe {
        PostMessageW(hwnd, WM_NULL, 0, 0);
        DestroyMenu(hmenu);
    }

    if selected != 0 {
        if let Some(action_id) = compiled.action_for_command(selected as u32) {
            dispatch_action(&state.shared, action_id.to_owned());
        }
    }
}

#[cfg(windows)]
unsafe extern "system" fn tray_wnd_proc(
    hwnd: windows_sys::Win32::Foundation::HWND,
    message: u32,
    wparam: windows_sys::Win32::Foundation::WPARAM,
    lparam: windows_sys::Win32::Foundation::LPARAM,
) -> windows_sys::Win32::Foundation::LRESULT {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        DefWindowProcW, DestroyWindow, PostQuitMessage, WM_CLOSE, WM_COMMAND, WM_CONTEXTMENU,
        WM_DESTROY, WM_ENDSESSION, WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_QUERYENDSESSION,
        WM_RBUTTONUP,
    };

    let state = TRAY_STATE.with(|slot| slot.borrow().clone());
    if let Some(state) = state {
        if state.taskbar_created_msg != 0 && message == state.taskbar_created_msg {
            restore_tray_icon(&state);
            return 0;
        }
        if message == WM_TRAY_CALLBACK {
            let event_code = (lparam as u64 & 0xFFFF) as u32;
            match event_code {
                WM_LBUTTONUP | WM_LBUTTONDBLCLK | NIN_KEYSELECT => {
                    let default_id = state
                        .compiled_menu
                        .borrow()
                        .default_action_id()
                        .map(str::to_owned);
                    if let Some(action_id) = default_id {
                        dispatch_action(&state.shared, action_id);
                    }
                    return 0;
                }
                WM_RBUTTONUP | WM_CONTEXTMENU => {
                    show_context_menu(&state);
                    return 0;
                }
                _ => {}
            }
        }
        if message == WM_TRAY_CONTROL {
            drain_control_commands(&state);
            return 0;
        }
        if message == WM_COMMAND {
            let cmd_id = (wparam as u64 & 0xFFFF) as u32;
            let action = state
                .compiled_menu
                .borrow()
                .action_for_command(cmd_id)
                .map(str::to_owned);
            if let Some(action_id) = action {
                dispatch_action(&state.shared, action_id);
            }
            return 0;
        }
        if message == WM_QUERYENDSESSION {
            return 1;
        }
        if message == WM_ENDSESSION {
            if wparam != 0 {
                state.shared.shutting_down.store(true, Ordering::Release);
                if let Ok(mut tx) = state.shared.dispatch_tx.lock() {
                    *tx = None;
                }
                // Destroy synchronously so NIM_DELETE runs before Windows terminates the process.
                unsafe {
                    DestroyWindow(hwnd);
                }
            }
            return 0;
        }
        if message == WM_CLOSE {
            state.shared.shutting_down.store(true, Ordering::Release);
            if let Ok(mut tx) = state.shared.dispatch_tx.lock() {
                *tx = None;
            }
            unsafe {
                DestroyWindow(hwnd);
            }
            return 0;
        }
        if message == WM_DESTROY {
            cleanup_tray_state(&state);
            state.shared.running.store(false, Ordering::Release);
            if let Ok(mut guard) = state.shared.hwnd.lock() {
                *guard = 0;
            }
            unsafe {
                PostQuitMessage(0);
            }
            return 0;
        }
    }

    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

/// Non-Windows stub keeping downstream code compiling via `cfg`.
#[cfg(not(windows))]
pub struct Tray;

#[cfg(not(windows))]
impl Tray {
    pub fn start(
        options: TrayOptions,
        _on_action: impl Fn(String) + Send + Sync + 'static,
    ) -> anyhow::Result<Self> {
        CompiledMenu::compile(&options.menu)?;
        validate_icon_eagerly(&options.icon)?;
        Err(PlatformError::Unsupported("Windows tray requires Windows.").into())
    }

    pub fn set_menu(&self, items: Vec<TrayMenuItem>) -> anyhow::Result<()> {
        CompiledMenu::compile(&items)?;
        Err(PlatformError::Unsupported("Windows tray requires Windows.").into())
    }

    pub fn set_tooltip(&self, _tooltip: impl Into<String>) -> anyhow::Result<()> {
        Err(PlatformError::Unsupported("Windows tray requires Windows.").into())
    }

    pub fn set_icon(&self, icon: TrayIcon) -> anyhow::Result<()> {
        validate_icon_eagerly(&icon)?;
        Err(PlatformError::Unsupported("Windows tray requires Windows.").into())
    }

    pub fn show_notification(
        &self,
        _title: impl Into<String>,
        _body: impl Into<String>,
    ) -> anyhow::Result<()> {
        Err(PlatformError::Unsupported("Windows tray requires Windows.").into())
    }

    pub fn sync_hotkeys(&self, _bindings: &[HotkeyBinding]) -> anyhow::Result<Vec<HotkeySyncResult>> {
        Err(PlatformError::Unsupported("Windows tray requires Windows.").into())
    }

    pub fn unregister_all_hotkeys(&self) -> anyhow::Result<()> {
        Err(PlatformError::Unsupported("Windows tray requires Windows.").into())
    }

    pub fn is_running(&self) -> bool {
        false
    }

    pub fn request_shutdown(&self) {}

    pub fn shutdown_and_wait(self, _timeout: Duration) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_tray_options_include_product_icon_and_core_menu_events() {
        let options = TrayOptions::default();
        assert_eq!(options.app_id, "MyPowerTools");
        assert_eq!(options.tooltip, "MyPowerTools");
        assert_eq!(options.icon, TrayIcon::ProductDefault);
        let compiled = CompiledMenu::compile(&options.menu).expect("menu compiles");
        assert_eq!(compiled.default_action_id(), Some("show"));
        let actions: Vec<&str> = (0..compiled.command_count())
            .filter_map(|i| compiled.action_for_command(crate::menu::FIRST_MENU_COMMAND_ID + i as u32))
            .collect();
        assert_eq!(actions, vec!["show", "palette", "controls", "quit"]);
    }

    #[test]
    fn tooltip_normalization_defaults_empty_and_truncates_safely() {
        assert_eq!(normalize_tooltip("   "), "MyPowerTools");
        let long = "x".repeat(200);
        let normalized = normalize_tooltip(&long);
        assert_eq!(normalized.encode_utf16().count(), MAX_TOOLTIP_UTF16_LEN);
    }

    #[test]
    fn eager_icon_validation_catches_bad_rgba_and_ico() {
        assert!(validate_icon_eagerly(&TrayIcon::ProductDefault).is_ok());
        assert!(validate_icon_eagerly(&TrayIcon::IcoBytes(vec![1, 2])).is_err());
        assert!(
            validate_icon_eagerly(&TrayIcon::Rgba {
                width: 4,
                height: 4,
                pixels: vec![0u8; 4],
            })
            .is_err()
        );
    }
}
