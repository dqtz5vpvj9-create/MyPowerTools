//! System-wide global hotkeys backed by Carbon `RegisterEventHotKey`.
//!
//! Direct port of `src/MyPowerTools.Platform.Mac/MacGlobalHotkeyService.cs`.
//! The service owns a dedicated background thread with a Carbon event queue so it works
//! identically in headless Core/Runner mode and alongside an AppKit `NSRunLoop`.
//!
//! The pure [`HotkeyRegistry`] state machine is separated from the Carbon FFI backend so
//! validation, conflict detection, replacement, unregistration, press dispatch, and
//! disposal are deterministically tested on all platforms without touching system hotkeys.

#[cfg(any(target_os = "macos", test))]
use std::cell::RefCell;
use std::collections::HashMap;
#[cfg(any(target_os = "macos", test))]
use std::collections::VecDeque;
#[cfg(any(target_os = "macos", test))]
use std::sync::{Arc, Mutex, mpsc};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::accessibility;
use crate::error::{MacError, OperationResult};
use crate::keycodes::MacHotkeyGesture;

/// Four-char Carbon signature `'MPTH'` identifying hotkeys registered by MyPowerTools.
pub const HOTKEY_SIGNATURE: u32 = 0x4D50_5448;
/// Carbon `eventHotKeyExistsErr`.
pub const EVENT_HOTKEY_EXISTS_ERR: i32 = -9878;
/// Carbon `eventNotHandledErr`.
pub const EVENT_NOT_HANDLED_ERR: i32 = -9874;
/// Carbon `eventLoopQuitErr`.
pub const EVENT_LOOP_QUIT_ERR: i32 = -9868;

/// Request to register a global hotkey.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HotkeyRegistration {
    pub id: String,
    pub gesture: String,
    pub scope: String,
    pub reason: String,
}

impl HotkeyRegistration {
    pub fn new(
        id: impl Into<String>,
        gesture: impl Into<String>,
        scope: impl Into<String>,
        reason: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            gesture: gesture.into(),
            scope: scope.into(),
            reason: reason.into(),
        }
    }

    /// Validates identifier and scope matching legacy `ValidateRegistration`.
    pub fn validate(&self) -> Result<(), MacError> {
        if self.id.trim().is_empty() {
            return Err(MacError::Validation("Hotkey id is required.".to_owned()));
        }
        if !self
            .id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_'))
        {
            return Err(MacError::Validation(
                "Hotkey id must contain only letters, digits, dot, dash, or underscore.".to_owned(),
            ));
        }
        if self.scope.trim().is_empty() {
            return Err(MacError::Validation("Hotkey scope is required.".to_owned()));
        }
        Ok(())
    }
}

/// Event emitted when a registered global hotkey fires.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HotkeyInvocation {
    pub id: String,
    pub gesture: String,
    pub scope: String,
    pub invoked_at_unix_ms: i64,
}

/// Backend operations implemented by Carbon on macOS and fakes in tests.
pub trait HotkeyBackend {
    fn register_native(&mut self, native_id: u32, gesture: &MacHotkeyGesture)
    -> Result<usize, i32>;
    fn unregister_native(&mut self, handle: usize) -> Result<(), i32>;
    fn is_accessibility_trusted(&self) -> bool;
}

struct RegisteredEntry {
    registration: HotkeyRegistration,
    normalized_key: String,
    native_id: u32,
    native_handle: usize,
}

/// Deterministic hotkey registry state machine (case-insensitive IDs and gestures).
pub struct HotkeyRegistry<B: HotkeyBackend> {
    backend: B,
    by_id: HashMap<String, RegisteredEntry>,
    by_native_id: HashMap<u32, String>,
    by_gesture: HashMap<String, String>,
    next_native_id: u32,
}

impl<B: HotkeyBackend> HotkeyRegistry<B> {
    pub fn new(backend: B) -> Self {
        Self {
            backend,
            by_id: HashMap::new(),
            by_native_id: HashMap::new(),
            by_gesture: HashMap::new(),
            next_native_id: 1,
        }
    }

    pub fn len(&self) -> usize {
        self.by_id.len()
    }

    pub fn is_empty(&self) -> bool {
        self.by_id.is_empty()
    }

    pub fn register(&mut self, registration: HotkeyRegistration) -> OperationResult {
        if let Err(err) = registration.validate() {
            return OperationResult::fail(err.state_code(), err.to_string());
        }
        let gesture = match MacHotkeyGesture::parse(&registration.gesture) {
            Ok(g) => g,
            Err(err) => return OperationResult::fail(err.state_code(), err.to_string()),
        };

        let id_key = registration.id.to_ascii_lowercase();
        let gesture_key = gesture.normalized.to_ascii_lowercase();

        if let Some(existing_id) = self.by_gesture.get(&gesture_key)
            && existing_id != &id_key
            && let Some(conflicting) = self.by_id.get(existing_id)
        {
            return OperationResult::fail(
                "conflict",
                format!(
                    "Hotkey '{}' is already registered for '{}'.",
                    gesture.normalized, conflicting.registration.id
                ),
            );
        }

        if self.by_id.contains_key(&id_key) {
            let _ = self.unregister(&registration.id);
        }

        let native_id = self.next_native_id;
        self.next_native_id = self.next_native_id.wrapping_add(1).max(1);

        let native_handle = match self.backend.register_native(native_id, &gesture) {
            Ok(handle) if handle != 0 => handle,
            Ok(_) => {
                return OperationResult::fail(
                    "failed",
                    format!(
                        "RegisterEventHotKey returned a null handle for '{}'.",
                        gesture.normalized
                    ),
                );
            }
            Err(status) => {
                let state = if status == EVENT_HOTKEY_EXISTS_ERR {
                    "conflict"
                } else {
                    "failed"
                };
                return OperationResult::fail(
                    state,
                    format!(
                        "RegisterEventHotKey failed for '{}' with OSStatus {status}.",
                        gesture.normalized
                    ),
                );
            }
        };

        let mut normalized_reg = registration;
        normalized_reg.gesture = gesture.normalized.clone();
        let display_id = normalized_reg.id.clone();

        self.by_native_id.insert(native_id, id_key.clone());
        self.by_gesture.insert(gesture_key.clone(), id_key.clone());
        self.by_id.insert(
            id_key,
            RegisteredEntry {
                registration: normalized_reg,
                normalized_key: gesture_key,
                native_id,
                native_handle,
            },
        );

        let mut message = format!(
            "Registered global hotkey '{}' for '{}'.",
            gesture.normalized, display_id
        );
        if !self.backend.is_accessibility_trusted() {
            message.push(' ');
            message.push_str(&format!(
                "该快捷键触发的按键注入尚不可用：{}",
                accessibility::permission_hint(true)
            ));
        }

        OperationResult::ok("registered", message)
    }

    pub fn unregister(&mut self, id: &str) -> OperationResult {
        if id.trim().is_empty() {
            return OperationResult::fail("validation-failed", "Hotkey id is required.");
        }
        let id_key = id.to_ascii_lowercase();
        let Some(entry) = self.by_id.remove(&id_key) else {
            return OperationResult::ok(
                "not-registered",
                format!("Hotkey '{id}' was not registered."),
            );
        };
        self.by_native_id.remove(&entry.native_id);
        self.by_gesture.remove(&entry.normalized_key);

        match self.backend.unregister_native(entry.native_handle) {
            Ok(()) => OperationResult::ok(
                "unregistered",
                format!(
                    "Unregistered global hotkey '{}' for '{id}'.",
                    entry.registration.gesture
                ),
            ),
            Err(status) => OperationResult::fail(
                "failed",
                format!("UnregisterEventHotKey failed for '{id}' with OSStatus {status}."),
            ),
        }
    }

    /// Resolves a Carbon hotkey ID into a [`HotkeyInvocation`].
    pub fn resolve_press(&self, native_id: u32) -> Option<HotkeyInvocation> {
        let id_key = self.by_native_id.get(&native_id)?;
        let entry = self.by_id.get(id_key)?;
        Some(HotkeyInvocation {
            id: entry.registration.id.clone(),
            gesture: entry.registration.gesture.clone(),
            scope: entry.registration.scope.clone(),
            invoked_at_unix_ms: now_unix_ms(),
        })
    }

    /// Unregisters every active hotkey (called on shutdown / drop).
    pub fn unregister_all(&mut self) {
        let handles: Vec<usize> = self.by_id.values().map(|e| e.native_handle).collect();
        self.by_id.clear();
        self.by_native_id.clear();
        self.by_gesture.clear();
        for handle in handles {
            let _ = self.backend.unregister_native(handle);
        }
    }
}

impl<B: HotkeyBackend> Drop for HotkeyRegistry<B> {
    fn drop(&mut self) {
        self.unregister_all();
    }
}

fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

/// Callback invoked when a global hotkey fires.
pub type HotkeyCallback = std::sync::Arc<dyn Fn(HotkeyInvocation) + Send + Sync + 'static>;

#[cfg(any(target_os = "macos", test))]
pub(crate) enum HotkeyCommand {
    Register {
        registration: HotkeyRegistration,
        reply: mpsc::SyncSender<OperationResult>,
    },
    Unregister {
        id: String,
        reply: mpsc::SyncSender<OperationResult>,
    },
    Dispose {
        reply: mpsc::SyncSender<OperationResult>,
    },
}

/// Shared command-drain and callback-dispatch logic exercised by both the live Carbon
/// event loop and deterministic cross-platform tests.
#[cfg(any(target_os = "macos", test))]
pub(crate) fn drain_hotkey_commands<B: HotkeyBackend>(
    commands: &Arc<Mutex<VecDeque<HotkeyCommand>>>,
    registry: &RefCell<HotkeyRegistry<B>>,
) -> bool {
    while let Some(cmd) = commands.lock().ok().and_then(|mut q| q.pop_front()) {
        match cmd {
            HotkeyCommand::Register {
                registration,
                reply,
            } => {
                let res = registry.borrow_mut().register(registration);
                let _ = reply.send(res);
            }
            HotkeyCommand::Unregister { id, reply } => {
                let res = registry.borrow_mut().unregister(&id);
                let _ = reply.send(res);
            }
            HotkeyCommand::Dispose { reply } => {
                registry.borrow_mut().unregister_all();
                let _ = reply.send(OperationResult::ok(
                    "disposed",
                    "macOS global hotkey service disposed.",
                ));
                // Stop draining immediately so commands queued behind Dispose are
                // rejected by `drain_pending_commands_with_failure` instead of registering.
                return true;
            }
        }
    }
    false
}

/// Resolves `native_id`, drops the `RefCell` borrow before invoking `on_press`, and
/// contains panics so C/Carbon frames are never unwound across.
#[cfg(any(target_os = "macos", test))]
pub(crate) fn dispatch_hotkey_press<B: HotkeyBackend>(
    registry: &RefCell<HotkeyRegistry<B>>,
    on_press: &HotkeyCallback,
    native_id: u32,
) -> bool {
    let invocation: Option<HotkeyInvocation> = registry.borrow().resolve_press(native_id);
    let Some(inv) = invocation else {
        return false;
    };
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        on_press(inv);
    }));
    true
}

#[cfg(any(target_os = "macos", test))]
pub(crate) fn drain_pending_commands_with_failure(
    commands: &Arc<Mutex<VecDeque<HotkeyCommand>>>,
    message: &str,
) {
    if let Ok(mut queue) = commands.lock() {
        while let Some(cmd) = queue.pop_front() {
            match cmd {
                HotkeyCommand::Register { reply, .. }
                | HotkeyCommand::Unregister { reply, .. }
                | HotkeyCommand::Dispose { reply } => {
                    let _ = reply.send(OperationResult::fail("failed", message));
                }
            }
        }
    }
}

/// Live macOS Carbon global hotkey service owning a dedicated event queue thread.
///
/// Off macOS, [`MacGlobalHotkeyService::start`] succeeds in a disabled state and returns
/// `"unsupported"` for registration/unregistration requests without side effects.
pub struct MacGlobalHotkeyService {
    #[cfg(target_os = "macos")]
    inner: macos::CarbonHotkeyService,
    #[cfg(not(target_os = "macos"))]
    disposed: std::sync::atomic::AtomicBool,
}

impl MacGlobalHotkeyService {
    /// Starts the hotkey service and delivers invocations to `on_press`.
    pub fn start<F>(on_press: F) -> Result<Self, MacError>
    where
        F: Fn(HotkeyInvocation) + Send + Sync + 'static,
    {
        #[cfg(target_os = "macos")]
        {
            Ok(Self {
                inner: macos::CarbonHotkeyService::start(std::sync::Arc::new(on_press))?,
            })
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = on_press;
            Ok(Self {
                disposed: std::sync::atomic::AtomicBool::new(false),
            })
        }
    }

    pub fn register(&self, registration: HotkeyRegistration) -> OperationResult {
        #[cfg(target_os = "macos")]
        {
            self.inner.register(registration)
        }
        #[cfg(not(target_os = "macos"))]
        {
            if let Err(err) = registration.validate() {
                return OperationResult::fail(err.state_code(), err.to_string());
            }
            if let Err(err) = MacHotkeyGesture::parse(&registration.gesture) {
                return OperationResult::fail(err.state_code(), err.to_string());
            }
            if self.disposed.load(std::sync::atomic::Ordering::Acquire) {
                return OperationResult::fail(
                    "disposed",
                    "macOS global hotkey service is disposed.",
                );
            }
            OperationResult::fail(
                "unsupported",
                "Carbon RegisterEventHotKey: macOS global hotkeys require macOS.",
            )
        }
    }

    pub fn unregister(&self, id: &str) -> OperationResult {
        #[cfg(target_os = "macos")]
        {
            self.inner.unregister(id)
        }
        #[cfg(not(target_os = "macos"))]
        {
            if id.trim().is_empty() {
                return OperationResult::fail("validation-failed", "Hotkey id is required.");
            }
            if self.disposed.load(std::sync::atomic::Ordering::Acquire) {
                return OperationResult::fail(
                    "disposed",
                    "macOS global hotkey service is disposed.",
                );
            }
            OperationResult::fail(
                "unsupported",
                "Carbon RegisterEventHotKey: macOS global hotkeys require macOS.",
            )
        }
    }

    /// Gracefully unregisters all hotkeys and stops the event queue thread.
    pub fn shutdown(&self) {
        #[cfg(target_os = "macos")]
        {
            self.inner.shutdown();
        }
        #[cfg(not(target_os = "macos"))]
        {
            self.disposed
                .store(true, std::sync::atomic::Ordering::Release);
        }
    }
}

impl Drop for MacGlobalHotkeyService {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex, OnceLock, mpsc};
    use std::thread::{self, JoinHandle, ThreadId};
    use std::time::Duration;

    use super::{
        EVENT_LOOP_QUIT_ERR, EVENT_NOT_HANDLED_ERR, HOTKEY_SIGNATURE, HotkeyBackend,
        HotkeyCallback, HotkeyCommand, HotkeyRegistration, HotkeyRegistry, dispatch_hotkey_press,
        drain_hotkey_commands, drain_pending_commands_with_failure,
    };
    use crate::accessibility;
    use crate::error::{MacError, OperationResult};
    use crate::keycodes::MacHotkeyGesture;

    const EVENT_CLASS_KEYBOARD: u32 = 0x6B65_7962; // 'keyb'
    const EVENT_HOT_KEY_PRESSED: u32 = 5;
    const PARAM_DIRECT_OBJECT: u32 = 0x2D2D_2D2D; // '----'
    const TYPE_EVENT_HOT_KEY_ID: u32 = 0x686B_6964; // 'hkid'
    const EVENT_DURATION_FOREVER: f64 = -1.0;
    const EVENT_PRIORITY_STANDARD: i16 = 1;
    const NO_ERR: i32 = 0;

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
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
            handler: extern "C" fn(*mut c_void, *mut c_void, *mut c_void) -> i32,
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
            allocator: *const c_void,
            event_class: u32,
            kind: u32,
            time: f64,
            attributes: u32,
            the_event: *mut *mut c_void,
        ) -> i32;
        fn PostEventToQueue(queue: *mut c_void, the_event: *mut c_void, priority: i16) -> i32;
        fn ReceiveNextEvent(
            count: usize,
            types: *const EventTypeSpec,
            timeout: f64,
            pull_event: u8,
            next_event: *mut *mut c_void,
        ) -> i32;
        fn SendEventToEventTarget(the_event: *mut c_void, target: *mut c_void) -> i32;
        fn ReleaseEvent(the_event: *mut c_void);
    }

    struct CarbonBackend;

    impl HotkeyBackend for CarbonBackend {
        fn register_native(
            &mut self,
            native_id: u32,
            gesture: &MacHotkeyGesture,
        ) -> Result<usize, i32> {
            let hot_key_id = EventHotKeyID {
                signature: HOTKEY_SIGNATURE,
                id: native_id,
            };
            let mut hot_key_ref: *mut c_void = std::ptr::null_mut();
            // SAFETY: Called only on the Carbon event queue thread after installing the handler.
            let status = unsafe {
                RegisterEventHotKey(
                    u32::from(gesture.mac_key_code),
                    gesture.carbon_modifiers,
                    hot_key_id,
                    GetEventDispatcherTarget(),
                    0,
                    &mut hot_key_ref,
                )
            };
            if status == NO_ERR && !hot_key_ref.is_null() {
                Ok(hot_key_ref as usize)
            } else {
                Err(status)
            }
        }

        fn unregister_native(&mut self, handle: usize) -> Result<(), i32> {
            // SAFETY: `handle` came from a successful `RegisterEventHotKey` call on this thread.
            let status = unsafe { UnregisterEventHotKey(handle as *mut c_void) };
            if status == NO_ERR {
                Ok(())
            } else {
                Err(status)
            }
        }

        fn is_accessibility_trusted(&self) -> bool {
            accessibility::is_trusted()
        }
    }

    struct LoopContext {
        registry: RefCell<HotkeyRegistry<CarbonBackend>>,
        on_press: HotkeyCallback,
    }

    struct RawLoopContextGuard {
        ptr: *mut LoopContext,
        handler_ref: *mut c_void,
    }

    impl Drop for RawLoopContextGuard {
        fn drop(&mut self) {
            if !self.handler_ref.is_null() {
                // SAFETY: Removes the Carbon handler before dropping `LoopContext`.
                unsafe {
                    let _ = RemoveEventHandler(self.handler_ref);
                }
            }
            if !self.ptr.is_null() {
                // SAFETY: `self.ptr` came from `Box::into_raw` and the handler has been removed.
                unsafe {
                    drop(Box::from_raw(self.ptr));
                }
            }
        }
    }

    extern "C" fn on_hotkey_event(
        _handler_call_ref: *mut c_void,
        the_event: *mut c_void,
        user_data: *mut c_void,
    ) -> i32 {
        if user_data.is_null() || the_event.is_null() {
            return EVENT_NOT_HANDLED_ERR;
        }
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut hot_key_id = EventHotKeyID::default();
            // SAFETY: `the_event` is valid for the duration of the handler callback.
            let status = unsafe {
                GetEventParameter(
                    the_event,
                    PARAM_DIRECT_OBJECT,
                    TYPE_EVENT_HOT_KEY_ID,
                    std::ptr::null_mut(),
                    std::mem::size_of::<EventHotKeyID>(),
                    std::ptr::null_mut(),
                    (&raw mut hot_key_id).cast::<c_void>(),
                )
            };
            if status != NO_ERR || hot_key_id.signature != HOTKEY_SIGNATURE {
                return EVENT_NOT_HANDLED_ERR;
            }
            // SAFETY: `user_data` points to `LoopContext` owned by `RawLoopContextGuard`
            // until after `RemoveEventHandler` completes.
            let ctx = unsafe { &*(user_data.cast::<LoopContext>()) };
            let _ = dispatch_hotkey_press(&ctx.registry, &ctx.on_press, hot_key_id.id);
            NO_ERR
        }));
        result.unwrap_or(EVENT_NOT_HANDLED_ERR)
    }

    pub struct CarbonHotkeyService {
        commands: Arc<Mutex<VecDeque<HotkeyCommand>>>,
        event_queue: Arc<AtomicUsize>,
        disposed: Arc<AtomicBool>,
        quit_from_callback: Arc<AtomicBool>,
        loop_thread_id: Arc<OnceLock<ThreadId>>,
        join: Mutex<Option<JoinHandle<()>>>,
    }

    impl CarbonHotkeyService {
        pub fn start(on_press: HotkeyCallback) -> Result<Self, MacError> {
            let commands = Arc::new(Mutex::new(VecDeque::new()));
            let event_queue = Arc::new(AtomicUsize::new(0));
            let disposed = Arc::new(AtomicBool::new(false));
            let quit_from_callback = Arc::new(AtomicBool::new(false));
            let loop_thread_id = Arc::new(OnceLock::new());
            let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), String>>(1);

            let commands_bg = Arc::clone(&commands);
            let queue_bg = Arc::clone(&event_queue);
            let quit_cb_bg = Arc::clone(&quit_from_callback);
            let thread_id_bg = Arc::clone(&loop_thread_id);

            let handle = thread::Builder::new()
                .name("mpt-macos-hotkey-loop".to_owned())
                .spawn(move || {
                    let _ = thread_id_bg.set(thread::current().id());
                    run_event_loop(commands_bg, queue_bg, quit_cb_bg, on_press, ready_tx);
                })
                .map_err(|err| MacError::Io(format!("Failed to start hotkey thread: {err}")))?;

            match ready_rx.recv_timeout(Duration::from_secs(5)) {
                Ok(Ok(())) => Ok(Self {
                    commands,
                    event_queue,
                    disposed,
                    quit_from_callback,
                    loop_thread_id,
                    join: Mutex::new(Some(handle)),
                }),
                Ok(Err(message)) => {
                    let _ = handle.join();
                    Err(MacError::native("InstallEventHandler", message))
                }
                Err(_) => Err(MacError::TimedOut {
                    operation: "hotkey-loop-start",
                    message: "Carbon hotkey loop did not become ready within 5s.".to_owned(),
                }),
            }
        }

        pub fn register(&self, registration: HotkeyRegistration) -> OperationResult {
            let (tx, rx) = mpsc::sync_channel(1);
            self.enqueue(
                HotkeyCommand::Register {
                    registration,
                    reply: tx,
                },
                rx,
            )
        }

        pub fn unregister(&self, id: &str) -> OperationResult {
            let (tx, rx) = mpsc::sync_channel(1);
            self.enqueue(
                HotkeyCommand::Unregister {
                    id: id.to_owned(),
                    reply: tx,
                },
                rx,
            )
        }

        pub fn shutdown(&self) {
            if self.disposed.swap(true, Ordering::AcqRel) {
                return;
            }
            // Avoid self-deadlock when a hotkey callback calls `shutdown()` on the loop thread.
            if self.loop_thread_id.get() == Some(&thread::current().id()) {
                self.quit_from_callback.store(true, Ordering::Release);
                return;
            }
            let (tx, rx) = mpsc::sync_channel(1);
            if let Ok(mut queue) = self.commands.lock() {
                queue.push_back(HotkeyCommand::Dispose { reply: tx });
            }
            if signal_event_queue(self.event_queue.load(Ordering::Acquire)) {
                let _ = rx.recv_timeout(Duration::from_secs(5));
            }
            if let Ok(mut slot) = self.join.lock()
                && let Some(handle) = slot.take()
            {
                let _ = handle.join();
            }
        }

        fn enqueue(
            &self,
            command: HotkeyCommand,
            rx: mpsc::Receiver<OperationResult>,
        ) -> OperationResult {
            if self.disposed.load(Ordering::Acquire) {
                return OperationResult::fail(
                    "disposed",
                    "macOS global hotkey service is disposed.",
                );
            }
            if let Ok(mut queue) = self.commands.lock() {
                queue.push_back(command);
            } else {
                return OperationResult::fail("failed", "Hotkey command queue is poisoned.");
            }
            if !signal_event_queue(self.event_queue.load(Ordering::Acquire)) {
                return OperationResult::fail(
                    "failed",
                    "The macOS hotkey run loop is not accepting commands.",
                );
            }
            rx.recv_timeout(Duration::from_secs(10))
                .unwrap_or_else(|_| {
                    OperationResult::fail(
                        "timed-out",
                        "Timed out waiting for hotkey loop response.",
                    )
                })
        }
    }

    fn signal_event_queue(queue_ptr: usize) -> bool {
        if queue_ptr == 0 {
            return false;
        }
        let mut wake_event: *mut c_void = std::ptr::null_mut();
        // SAFETY: Creates a custom Carbon wake event and posts it to the target thread queue.
        unsafe {
            if CreateEvent(
                std::ptr::null(),
                HOTKEY_SIGNATURE,
                1,
                0.0,
                0,
                &mut wake_event,
            ) != NO_ERR
                || wake_event.is_null()
            {
                return false;
            }
            let status = PostEventToQueue(
                queue_ptr as *mut c_void,
                wake_event,
                EVENT_PRIORITY_STANDARD,
            );
            ReleaseEvent(wake_event);
            status == NO_ERR
        }
    }

    fn run_event_loop(
        commands: Arc<Mutex<VecDeque<HotkeyCommand>>>,
        event_queue_slot: Arc<AtomicUsize>,
        quit_from_callback: Arc<AtomicBool>,
        on_press: HotkeyCallback,
        ready_tx: mpsc::SyncSender<Result<(), String>>,
    ) {
        // Initialize this thread's Carbon event queue before installing the dispatcher handler.
        // SAFETY: Always safe to query the calling thread's event queue and dispatcher target.
        let queue = unsafe { GetCurrentEventQueue() };
        event_queue_slot.store(queue as usize, Ordering::Release);

        let ctx_ptr = Box::into_raw(Box::new(LoopContext {
            registry: RefCell::new(HotkeyRegistry::new(CarbonBackend)),
            on_press,
        }));
        let mut ctx_guard = RawLoopContextGuard {
            ptr: ctx_ptr,
            handler_ref: std::ptr::null_mut(),
        };

        let event_types = [EventTypeSpec {
            event_class: EVENT_CLASS_KEYBOARD,
            event_kind: EVENT_HOT_KEY_PRESSED,
        }];
        let mut handler_ref: *mut c_void = std::ptr::null_mut();
        // SAFETY: `ctx_guard` owns `ctx_ptr` and removes `handler_ref` before freeing `ctx_ptr`.
        let install_status = unsafe {
            InstallEventHandler(
                GetEventDispatcherTarget(),
                on_hotkey_event,
                event_types.len(),
                event_types.as_ptr(),
                ctx_ptr.cast::<c_void>(),
                &mut handler_ref,
            )
        };
        if install_status != NO_ERR {
            event_queue_slot.store(0, Ordering::Release);
            let _ = ready_tx.send(Err(format!(
                "InstallEventHandler failed with OSStatus {install_status}."
            )));
            drain_pending_commands_with_failure(
                &commands,
                "macOS hotkey event loop failed to start.",
            );
            return;
        }
        ctx_guard.handler_ref = handler_ref;

        let _ = ready_tx.send(Ok(()));

        let mut quit_requested = false;
        while !quit_requested {
            let mut next_event: *mut c_void = std::ptr::null_mut();
            // SAFETY: Blocks until the next Carbon event or wake event arrives.
            let status = unsafe {
                ReceiveNextEvent(
                    0,
                    std::ptr::null(),
                    EVENT_DURATION_FOREVER,
                    1,
                    &mut next_event,
                )
            };
            if status == EVENT_LOOP_QUIT_ERR {
                break;
            }
            if status != NO_ERR {
                drain_pending_commands_with_failure(
                    &commands,
                    &format!("ReceiveNextEvent failed with OSStatus {status}."),
                );
                break;
            }

            // SAFETY: `ctx_guard` keeps `ctx_ptr` alive for the entire loop on this thread.
            let ctx = unsafe { &*ctx_ptr };
            if drain_hotkey_commands(&commands, &ctx.registry) {
                quit_requested = true;
            }

            if !next_event.is_null() {
                if !quit_requested {
                    // SAFETY: Dispatches the dequeued event to this thread's event target.
                    unsafe {
                        let _ = SendEventToEventTarget(next_event, GetEventDispatcherTarget());
                    }
                    if quit_from_callback.load(Ordering::Acquire) {
                        quit_requested = true;
                    }
                }
                // SAFETY: Releases the event owned by `ReceiveNextEvent`.
                unsafe {
                    ReleaseEvent(next_event);
                }
            }
        }

        event_queue_slot.store(0, Ordering::Release);
        // SAFETY: `ctx_guard` is still live and removes the handler on drop below.
        unsafe { &*ctx_ptr }.registry.borrow_mut().unregister_all();
        drop(ctx_guard);
        drain_pending_commands_with_failure(&commands, "macOS global hotkey service stopped.");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeBackend {
        next_handle: usize,
        registered: Vec<(u32, u32, u16)>,
        unregistered: Vec<usize>,
        trusted: bool,
        fail_with: Option<i32>,
    }

    impl Default for FakeBackend {
        fn default() -> Self {
            Self {
                next_handle: 100,
                registered: Vec::new(),
                unregistered: Vec::new(),
                trusted: true,
                fail_with: None,
            }
        }
    }

    impl HotkeyBackend for FakeBackend {
        fn register_native(
            &mut self,
            native_id: u32,
            gesture: &MacHotkeyGesture,
        ) -> Result<usize, i32> {
            if let Some(code) = self.fail_with {
                return Err(code);
            }
            self.registered
                .push((native_id, gesture.carbon_modifiers, gesture.mac_key_code));
            let handle = self.next_handle;
            self.next_handle += 1;
            Ok(handle)
        }

        fn unregister_native(&mut self, handle: usize) -> Result<(), i32> {
            self.unregistered.push(handle);
            Ok(())
        }

        fn is_accessibility_trusted(&self) -> bool {
            self.trusted
        }
    }

    #[test]
    fn registers_detects_conflict_replaces_unregisters_and_dispatches() {
        let mut reg = HotkeyRegistry::new(FakeBackend::default());
        let first = HotkeyRegistration::new("test.first", "Ctrl+Alt+F18", "global", "test");
        let ok = reg.register(first.clone());
        assert!(ok.success);
        assert_eq!(ok.state, "registered");
        assert_eq!(reg.len(), 1);

        // Case-insensitive conflict with another id.
        let conflict = reg.register(HotkeyRegistration::new(
            "test.second",
            "control+alt+f18",
            "global",
            "dup",
        ));
        assert!(!conflict.success);
        assert_eq!(conflict.state, "conflict");

        // Re-registering same id replaces its binding cleanly.
        let replaced = reg.register(HotkeyRegistration::new(
            "TEST.FIRST",
            "Cmd+Shift+K",
            "global",
            "replace",
        ));
        assert!(replaced.success);
        assert_eq!(reg.len(), 1);
        assert_eq!(reg.backend.unregistered, vec![100]);

        let inv = reg.resolve_press(2).expect("native id 2 should resolve");
        assert_eq!(inv.id, "TEST.FIRST");
        assert_eq!(inv.gesture, "Shift+Win+K");
        assert!(reg.resolve_press(1).is_none());

        // Old gesture is now free for test.second.
        assert!(
            reg.register(HotkeyRegistration::new(
                "test.second",
                "Ctrl+Alt+F18",
                "global",
                "rebind"
            ))
            .success
        );

        let unreg = reg.unregister("test.first");
        assert!(unreg.success);
        assert_eq!(unreg.state, "unregistered");
        let missing = reg.unregister("test.first");
        assert!(missing.success);
        assert_eq!(missing.state, "not-registered");

        reg.unregister_all();
        assert!(reg.is_empty());
        assert_eq!(reg.backend.unregistered, vec![100, 101, 102]);
    }

    #[test]
    fn validates_inputs_maps_carbon_conflict_and_includes_accessibility_hint() {
        let mut backend = FakeBackend {
            trusted: false,
            ..Default::default()
        };
        backend.fail_with = None;
        let mut reg = HotkeyRegistry::new(backend);

        assert_eq!(
            reg.register(HotkeyRegistration::new("bad id!", "Ctrl+A", "global", ""))
                .state,
            "validation-failed"
        );
        assert_eq!(
            reg.register(HotkeyRegistration::new("ok.id", "A", "global", ""))
                .state,
            "validation-failed"
        );
        assert_eq!(
            reg.register(HotkeyRegistration::new("ok.id", "Ctrl+A", "   ", ""))
                .state,
            "validation-failed"
        );

        let registered = reg.register(HotkeyRegistration::new("ok.id", "Ctrl+A", "global", ""));
        assert!(registered.success);
        assert!(registered.message.contains("辅助功能"));

        reg.backend.fail_with = Some(EVENT_HOTKEY_EXISTS_ERR);
        let os_conflict = reg.register(HotkeyRegistration::new("other.id", "Ctrl+B", "global", ""));
        assert!(!os_conflict.success);
        assert_eq!(os_conflict.state, "conflict");
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn service_wrapper_reports_unsupported_and_disposed_off_macos() {
        let svc = MacGlobalHotkeyService::start(|_| {}).unwrap();
        assert_eq!(
            svc.register(HotkeyRegistration::new("a", "Ctrl+K", "global", ""))
                .state,
            "unsupported"
        );
        svc.shutdown();
        assert_eq!(
            svc.register(HotkeyRegistration::new("a", "Ctrl+K", "global", ""))
                .state,
            "disposed"
        );
    }

    #[test]
    fn command_queue_delivers_press_callbacks_allows_reentrancy_and_contains_panics() {
        let commands = Arc::new(Mutex::new(VecDeque::new()));
        let registry = RefCell::new(HotkeyRegistry::new(FakeBackend::default()));

        let (reg_tx, reg_rx) = mpsc::sync_channel(1);
        commands.lock().unwrap().push_back(HotkeyCommand::Register {
            registration: HotkeyRegistration::new("palette", "Cmd+Shift+Space", "global", "open"),
            reply: reg_tx,
        });
        assert!(!drain_hotkey_commands(&commands, &registry));
        assert_eq!(reg_rx.recv().unwrap().state, "registered");

        // `resolve_press` drops its `RefCell` borrow before invoking `on_press`, and panics are contained.
        let received = Arc::new(Mutex::new(Vec::<HotkeyInvocation>::new()));
        let received_cb = Arc::clone(&received);
        let cb_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls_cb = Arc::clone(&cb_calls);
        let on_press: HotkeyCallback = Arc::new(move |inv| {
            let n = calls_cb.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            received_cb.lock().unwrap().push(inv);
            if n == 0 {
                panic!("subscriber failure must not kill hotkey loop");
            }
        });

        assert!(dispatch_hotkey_press(&registry, &on_press, 1));
        assert!(dispatch_hotkey_press(&registry, &on_press, 1));
        assert!(!dispatch_hotkey_press(&registry, &on_press, 99));
        let seen = received.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0].id, "palette");
        assert_eq!(seen[0].gesture, "Shift+Win+Space");
        assert_eq!(seen[0].scope, "global");
        drop(seen);

        // Dispose unregisters all bindings and stops draining so late commands fail cleanly.
        let (disp_tx, disp_rx) = mpsc::sync_channel(1);
        let (late_tx, late_rx) = mpsc::sync_channel(1);
        {
            let mut q = commands.lock().unwrap();
            q.push_back(HotkeyCommand::Dispose { reply: disp_tx });
            q.push_back(HotkeyCommand::Register {
                registration: HotkeyRegistration::new("late", "Ctrl+K", "global", ""),
                reply: late_tx,
            });
        }
        assert!(drain_hotkey_commands(&commands, &registry));
        assert!(registry.borrow().is_empty());
        assert_eq!(disp_rx.recv().unwrap().state, "disposed");
        // Simulate loop exit draining whatever remains.
        drain_pending_commands_with_failure(&commands, "stopped");
        let late = late_rx.recv().unwrap();
        assert!(!late.success);
        assert_eq!(late.state, "failed");
    }
}
