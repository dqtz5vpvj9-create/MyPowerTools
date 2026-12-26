//! Windows `WH_KEYBOARD_LL` hook backend using `windows-sys 0.61`.
//!
//! All state touched by the keyboard hook callback lives in thread-local storage owned
//! exclusively by the hook thread, matching Windows' single-threaded hook dispatch model.

use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use windows_sys::Win32::Foundation::{GetLastError, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, SendInput,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GetMessageW, HHOOK, KBDLLHOOKSTRUCT, MSG, PM_NOREMOVE, PeekMessageW,
    PostThreadMessageW, SetWindowsHookExW, UnhookWindowsHookEx, WH_KEYBOARD_LL, WM_QUIT,
};

use crate::RemapError;
use crate::config::is_win_space_shift_enabled_under;
use crate::state::{INJECTED_MARKER, KeyEvent, KeyEventKind, RemapStateMachine, SynthesizedKey};

const CONFIG_POLL_INTERVAL: Duration = Duration::from_millis(250);

type ReadySignal = Arc<(Mutex<Option<Result<(), RemapError>>>, Condvar)>;

struct HookThreadContext {
    hook: HHOOK,
    enabled: Arc<AtomicBool>,
    state: RemapStateMachine,
}

thread_local! {
    static HOOK_CONTEXT: RefCell<Option<HookThreadContext>> = const { RefCell::new(None) };
}

pub(crate) struct WindowsRemapperHandle {
    thread_id: Arc<AtomicU32>,
    stop_signal: Arc<(Mutex<bool>, Condvar)>,
    thread: Option<JoinHandle<Result<(), RemapError>>>,
}

impl WindowsRemapperHandle {
    pub(crate) fn start(data_root: PathBuf, config_path: PathBuf) -> Result<Self, RemapError> {
        let ready = Arc::new((
            Mutex::new(Option::<Result<(), RemapError>>::None),
            Condvar::new(),
        ));
        let thread_id = Arc::new(AtomicU32::new(0));
        let stop_signal = Arc::new((Mutex::new(false), Condvar::new()));

        let ready_worker = Arc::clone(&ready);
        let thread_id_worker = Arc::clone(&thread_id);
        let stop_worker = Arc::clone(&stop_signal);

        let thread = thread::Builder::new()
            .name("mpt-remap-hook".to_owned())
            .spawn(move || {
                run_hook_loop(
                    data_root,
                    config_path,
                    thread_id_worker,
                    stop_worker,
                    Some(ready_worker),
                )
            })
            .map_err(|err| RemapError::ThreadStartFailed(err.to_string()))?;

        let (lock, cvar) = &*ready;
        let guard = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (mut guard, timeout) = cvar
            .wait_timeout_while(guard, Duration::from_secs(2), |state| state.is_none())
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        let handle = Self {
            thread_id,
            stop_signal,
            thread: Some(thread),
        };
        match guard.take() {
            Some(Ok(())) => Ok(handle),
            Some(Err(err)) => {
                drop(guard);
                handle.stop_and_join();
                Err(err)
            }
            None => {
                let _ = timeout;
                drop(guard);
                handle.stop_and_join();
                Err(RemapError::ThreadStartFailed(
                    "hook thread startup timed out".to_owned(),
                ))
            }
        }
    }

    pub(crate) fn stop_and_join(mut self) {
        self.request_stop();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }

    pub(crate) fn join(mut self) -> Result<(), RemapError> {
        if let Some(thread) = self.thread.take() {
            return thread
                .join()
                .map_err(|_| RemapError::ThreadStartFailed("hook thread panicked".to_owned()))?;
        }
        Ok(())
    }

    fn request_stop(&self) {
        let (lock, cvar) = &*self.stop_signal;
        if let Ok(mut stopped) = lock.lock() {
            *stopped = true;
            cvar.notify_all();
        }
        let tid = self.thread_id.load(Ordering::Acquire);
        if tid != 0 {
            // SAFETY: posting WM_QUIT wakes GetMessageW on the hook thread cleanly.
            unsafe {
                let _ = PostThreadMessageW(tid, WM_QUIT, 0, 0);
            }
        }
    }
}

pub(crate) fn run_on_current_thread(
    data_root: PathBuf,
    config_path: PathBuf,
) -> Result<(), RemapError> {
    let thread_id = Arc::new(AtomicU32::new(0));
    let stop_signal = Arc::new((Mutex::new(false), Condvar::new()));
    run_hook_loop(data_root, config_path, thread_id, stop_signal, None)
}

fn run_hook_loop(
    data_root: PathBuf,
    config_path: PathBuf,
    thread_id_out: Arc<AtomicU32>,
    stop_signal: Arc<(Mutex<bool>, Condvar)>,
    ready: Option<ReadySignal>,
) -> Result<(), RemapError> {
    // SAFETY: GetCurrentThreadId has no preconditions.
    let tid = unsafe { GetCurrentThreadId() };
    thread_id_out.store(tid, Ordering::Release);

    let enabled = Arc::new(AtomicBool::new(is_win_space_shift_enabled_under(
        &data_root,
        &config_path,
    )));

    // SAFETY: Force creation of this thread's message queue before signalling readiness so an
    // immediate PostThreadMessageW(WM_QUIT) from stop_and_join is never lost.
    let mut msg: MSG = unsafe { std::mem::zeroed() };
    unsafe {
        let _ = PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_NOREMOVE);
    }

    // SAFETY: NULL asks for the current executable module handle.
    let module = unsafe { GetModuleHandleW(std::ptr::null()) };
    // SAFETY: `keyboard_hook_proc` is a valid extern "system" callback with the exact ABI.
    let hook = unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook_proc), module, 0) };
    if hook.is_null() {
        // SAFETY: called immediately after a failing Win32 call.
        let win32_error = unsafe { GetLastError() };
        let err = RemapError::HookInstallFailed { win32_error };
        notify_ready(&ready, Err(err.clone()));
        return Err(err);
    }

    HOOK_CONTEXT.with(|slot| {
        *slot.borrow_mut() = Some(HookThreadContext {
            hook,
            enabled: Arc::clone(&enabled),
            state: RemapStateMachine::new(),
        });
    });

    notify_ready(&ready, Ok(()));

    let poller_enabled = Arc::clone(&enabled);
    let poller_stop = Arc::clone(&stop_signal);
    let poller = thread::Builder::new()
        .name("mpt-remap-config".to_owned())
        .spawn(move || {
            let (lock, cvar) = &*poller_stop;
            let mut stopped = lock.lock().unwrap_or_else(|p| p.into_inner());
            while !*stopped {
                let (next, _) = cvar
                    .wait_timeout(stopped, CONFIG_POLL_INTERVAL)
                    .unwrap_or_else(|p| p.into_inner());
                stopped = next;
                if *stopped {
                    break;
                }
                poller_enabled.store(
                    is_win_space_shift_enabled_under(&data_root, &config_path),
                    Ordering::Release,
                );
            }
        })
        .ok();

    // SAFETY: `msg` is properly initialized and zeroed; loops until WM_QUIT or error (-1).
    unsafe { while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {} }

    // Stop the poller thread before removing hook context.
    let (lock, cvar) = &*stop_signal;
    if let Ok(mut stopped) = lock.lock() {
        *stopped = true;
        cvar.notify_all();
    }
    if let Some(handle) = poller {
        let _ = handle.join();
    }

    // Release any suppressed unmapped Win key-down and unhook cleanly.
    let pending_release = HOOK_CONTEXT.with(|slot| {
        slot.borrow_mut()
            .take()
            .and_then(|mut ctx| ctx.state.reset_on_shutdown())
    });
    if let Some(key) = pending_release {
        send_key(key);
    }

    // SAFETY: `hook` is a valid HHOOK owned by this thread and unhooked exactly once.
    unsafe {
        let _ = UnhookWindowsHookEx(hook);
    }
    Ok(())
}

fn notify_ready(ready: &Option<ReadySignal>, status: Result<(), RemapError>) {
    if let Some(pair) = ready {
        let (lock, cvar) = &**pair;
        if let Ok(mut slot) = lock.lock() {
            *slot = Some(status);
            cvar.notify_all();
        }
    }
}

unsafe extern "system" fn keyboard_hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if lparam == 0 {
        return unsafe { CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam) };
    }

    // SAFETY: Windows guarantees `lparam` points to a valid `KBDLLHOOKSTRUCT` during
    // `WH_KEYBOARD_LL` callback dispatch when `code >= 0`.
    let info = if code >= 0 {
        Some(unsafe { *(lparam as *const KBDLLHOOKSTRUCT) })
    } else {
        None
    };

    let (hook, decision) = HOOK_CONTEXT.with(|slot| {
        let mut guard = slot.borrow_mut();
        let Some(ctx) = guard.as_mut() else {
            return (std::ptr::null_mut(), None);
        };
        let Some(info) = info else {
            return (ctx.hook, None);
        };
        let event = KeyEvent {
            code,
            vk_code: info.vkCode,
            flags: info.flags,
            extra_info: info.dwExtraInfo,
            kind: KeyEventKind::from_wparam(wparam),
        };
        let enabled = ctx.enabled.load(Ordering::Acquire);
        (ctx.hook, Some(ctx.state.handle(event, enabled)))
    });

    if let Some(decision) = decision {
        for key in decision.emitted() {
            send_key(*key);
        }
        if decision.suppress {
            return 1;
        }
    }

    unsafe { CallNextHookEx(hook, code, wparam, lparam) }
}

fn send_key(key: SynthesizedKey) {
    // SAFETY: INPUT is a plain-old-data C struct; zeroing ensures union padding is initialized.
    let mut input: INPUT = unsafe { std::mem::zeroed() };
    input.r#type = INPUT_KEYBOARD;
    input.Anonymous = INPUT_0 {
        ki: KEYBDINPUT {
            wVk: key.virtual_key,
            wScan: 0,
            dwFlags: if key.down { 0 } else { KEYEVENTF_KEYUP },
            time: 0,
            dwExtraInfo: INJECTED_MARKER,
        },
    };
    // SAFETY: `input` is a valid initialized `INPUT` struct of size `size_of::<INPUT>()`.
    unsafe {
        let _ = SendInput(1, &input, std::mem::size_of::<INPUT>() as i32);
    }
}
