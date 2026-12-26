//! Global hotkey gesture parsing, atomic binding synchronization, and native Win32
//! `RegisterHotKey` loop.
//!
//! Matches `src/MyPowerTools.Platform.Abstractions/KeyboardShortcuts.cs`,
//! `src/MyPowerTools.Platform.Windows/WindowsGlobalHotkeyService.cs`, and
//! `src/MyPowerTools.Runner/RunnerHotkeySynchronizer.cs`.

use std::collections::{HashMap, HashSet};
#[cfg(windows)]
use std::collections::VecDeque;
#[cfg(windows)]
use std::sync::{Arc, Mutex, mpsc};
#[cfg(windows)]
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
#[cfg(windows)]
use std::thread::JoinHandle;
use std::time::Duration;

use crate::error::PlatformError;

pub const MOD_ALT: u32 = 0x0001;
pub const MOD_CONTROL: u32 = 0x0002;
pub const MOD_SHIFT: u32 = 0x0004;
pub const MOD_WIN: u32 = 0x0008;
#[cfg_attr(not(windows), allow(dead_code))]
pub const MOD_NOREPEAT: u32 = 0x4000;

const INITIAL_HOTKEY_ID: i32 = 0x4D50;
#[cfg(windows)]
const WM_HOTKEY_COMMAND: u32 = windows_sys::Win32::UI::WindowsAndMessaging::WM_APP + 0x4F;
#[cfg(windows)]
const ERROR_HOTKEY_ALREADY_REGISTERED: u32 = 1409;

/// Parsed keyboard shortcut matching `KeyboardShortcutGesture`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HotkeyGesture {
    pub modifiers: u32,
    pub virtual_key: u32,
    pub normalized: String,
}

impl HotkeyGesture {
    /// Parses a global hotkey gesture requiring at least one modifier key.
    pub fn parse(gesture: &str) -> Result<Self, PlatformError> {
        Self::parse_with_options(gesture, true)
    }

    /// Parses a shortcut gesture, optionally allowing modifier-less keys (for `SendInput`).
    pub fn parse_with_options(gesture: &str, require_modifier: bool) -> Result<Self, PlatformError> {
        if gesture.trim().is_empty() {
            return Err(PlatformError::Validation(
                "Keyboard shortcut is required.".to_owned(),
            ));
        }

        let tokens: Vec<&str> = gesture
            .split('+')
            .map(str::trim)
            .filter(|token| !token.is_empty())
            .collect();
        if tokens.is_empty() {
            return Err(PlatformError::Validation(
                "Keyboard shortcut is required.".to_owned(),
            ));
        }

        let mut modifiers = 0u32;
        let mut key_token: Option<&str> = None;
        for token in tokens {
            if let Some(flag) = normalize_modifier(token) {
                modifiers |= flag;
                continue;
            }
            if key_token.is_some() {
                return Err(PlatformError::Validation(format!(
                    "Keyboard shortcut '{gesture}' contains more than one key."
                )));
            }
            key_token = Some(token);
        }

        if require_modifier && modifiers == 0 {
            return Err(PlatformError::Validation(
                "Hotkey gesture must include at least one modifier.".to_owned(),
            ));
        }

        let Some(key_token) = key_token else {
            return Err(PlatformError::Validation(
                "Keyboard shortcut must include a key.".to_owned(),
            ));
        };

        let (virtual_key, normalized_key) = parse_key(key_token).ok_or_else(|| {
            PlatformError::Validation(format!("Keyboard shortcut key '{key_token}' is unsupported."))
        })?;

        Ok(Self {
            modifiers,
            virtual_key,
            normalized: format_gesture(modifiers, &normalized_key),
        })
    }
}

fn normalize_modifier(token: &str) -> Option<u32> {
    if token.eq_ignore_ascii_case("ctrl") || token.eq_ignore_ascii_case("control") {
        Some(MOD_CONTROL)
    } else if token.eq_ignore_ascii_case("alt") {
        Some(MOD_ALT)
    } else if token.eq_ignore_ascii_case("shift") {
        Some(MOD_SHIFT)
    } else if token.eq_ignore_ascii_case("win")
        || token.eq_ignore_ascii_case("windows")
        || token.eq_ignore_ascii_case("meta")
        || token.eq_ignore_ascii_case("cmd")
        || token.eq_ignore_ascii_case("command")
    {
        Some(MOD_WIN)
    } else {
        None
    }
}

fn parse_key(token: &str) -> Option<(u32, String)> {
    if token.len() == 1 {
        let ch = token.as_bytes()[0].to_ascii_uppercase();
        if ch.is_ascii_uppercase() || ch.is_ascii_digit() {
            return Some((u32::from(ch), (ch as char).to_string()));
        }
    }

    if (2..=3).contains(&token.len())
        && token.as_bytes()[0].eq_ignore_ascii_case(&b'F')
        && token[1..].bytes().all(|b| b.is_ascii_digit())
    {
        if let Ok(num) = token[1..].parse::<u32>() {
            if (1..=24).contains(&num) {
                return Some((0x70 + num - 1, format!("F{num}")));
            }
        }
    }

    const NAMED_KEYS: &[(&str, u32, &str)] = &[
        ("Space", 0x20, "Space"),
        ("Tab", 0x09, "Tab"),
        ("Enter", 0x0D, "Enter"),
        ("Return", 0x0D, "Enter"),
        ("Escape", 0x1B, "Escape"),
        ("Esc", 0x1B, "Escape"),
        ("Backspace", 0x08, "Backspace"),
        ("Delete", 0x2E, "Delete"),
        ("Del", 0x2E, "Delete"),
        ("Insert", 0x2D, "Insert"),
        ("Ins", 0x2D, "Insert"),
        ("Home", 0x24, "Home"),
        ("End", 0x23, "End"),
        ("PageUp", 0x21, "PageUp"),
        ("PgUp", 0x21, "PageUp"),
        ("PageDown", 0x22, "PageDown"),
        ("PgDn", 0x22, "PageDown"),
        ("Left", 0x25, "Left"),
        ("Up", 0x26, "Up"),
        ("Right", 0x27, "Right"),
        ("Down", 0x28, "Down"),
        ("OemComma", 0xBC, "OemComma"),
        ("OemPeriod", 0xBE, "OemPeriod"),
        ("OemMinus", 0xBD, "OemMinus"),
        ("OemPlus", 0xBB, "OemPlus"),
        ("OemOpenBrackets", 0xDB, "OemOpenBrackets"),
        ("OemCloseBrackets", 0xDD, "OemCloseBrackets"),
        ("OemSemicolon", 0xBA, "OemSemicolon"),
        ("OemQuotes", 0xDE, "OemQuotes"),
        ("OemQuestion", 0xBF, "OemQuestion"),
        ("OemPipe", 0xDC, "OemPipe"),
        ("OemTilde", 0xC0, "OemTilde"),
    ];

    for &(alias, vk, canonical) in NAMED_KEYS {
        if token.eq_ignore_ascii_case(alias) {
            return Some((vk, canonical.to_owned()));
        }
    }
    None
}

fn format_gesture(modifiers: u32, key: &str) -> String {
    let mut parts = Vec::with_capacity(5);
    if (modifiers & MOD_CONTROL) != 0 {
        parts.push("Ctrl");
    }
    if (modifiers & MOD_ALT) != 0 {
        parts.push("Alt");
    }
    if (modifiers & MOD_SHIFT) != 0 {
        parts.push("Shift");
    }
    if (modifiers & MOD_WIN) != 0 {
        parts.push("Win");
    }
    parts.push(key);
    parts.join("+")
}

/// Validates a hotkey registration identifier (matches `WindowsGlobalHotkeyService.ValidateRegistration`).
pub fn validate_hotkey_id(id: &str) -> Result<(), PlatformError> {
    if id.trim().is_empty() {
        return Err(PlatformError::Validation("Hotkey id is required.".to_owned()));
    }
    if !id
        .chars()
        .all(|ch| ch.is_alphanumeric() || matches!(ch, '.' | '-' | '_'))
    {
        return Err(PlatformError::Validation(
            "Hotkey id must contain only letters, digits, dot, dash, or underscore.".to_owned(),
        ));
    }
    Ok(())
}

/// Declarative global hotkey binding pushed by the Rust core.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HotkeyBinding {
    pub id: String,
    pub gesture: String,
    pub scope: String,
    pub reason: String,
    /// Event string emitted to the callback when this hotkey fires.
    pub action: String,
}

impl HotkeyBinding {
    /// Creates a binding whose callback event defaults to `hotkey:<id>`.
    pub fn new(
        id: impl Into<String>,
        gesture: impl Into<String>,
        scope: impl Into<String>,
        reason: impl Into<String>,
    ) -> Self {
        let id = id.into();
        let action = format!("hotkey:{id}");
        Self {
            id,
            gesture: gesture.into(),
            scope: scope.into(),
            reason: reason.into(),
            action,
        }
    }

    /// Overrides the event string emitted when the hotkey is pressed (for example `"palette"`).
    pub fn with_action(mut self, action: impl Into<String>) -> Self {
        self.action = action.into();
        self
    }
}

/// Payload delivered when a registered global hotkey fires.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HotkeyInvocation {
    pub id: String,
    pub gesture: String,
    pub scope: String,
    pub action: String,
}

/// Outcome category for one binding during [`GlobalHotkeyService::sync_bindings`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeySyncState {
    Active,
    Unregistered,
    NotRegistered,
    Conflict,
    ValidationFailed,
    Failed,
    KeptPrevious,
    UnregisterFailed,
}

/// Per-binding report produced by [`sync_bindings_with`] and [`GlobalHotkeyService::sync_bindings`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HotkeySyncResult {
    pub id: String,
    pub state: HotkeySyncState,
    pub requested_gesture: String,
    pub active_gesture: Option<String>,
    pub success: bool,
    pub message: String,
}

/// Internal record of one active hotkey registration tracked by [`HotkeyTable`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ActiveHotkey {
    pub(crate) binding: HotkeyBinding,
    pub(crate) normalized_gesture: String,
    pub(crate) native_id: i32,
}

/// Tracks active registrations and reconciles binding updates atomically.
///
/// Mirrors `RunnerHotkeySynchronizer`: when an existing binding changes gesture, the new
/// gesture is registered **before** the old gesture is unregistered so failures keep the prior
/// binding alive.
#[derive(Debug, Default)]
pub struct HotkeyTable {
    by_id: HashMap<String, ActiveHotkey>,
    by_native_id: HashMap<i32, String>,
    next_native_id: i32,
}

impl HotkeyTable {
    /// Creates an empty registration table starting native IDs at `0x4D50`.
    pub fn new() -> Self {
        Self {
            by_id: HashMap::new(),
            by_native_id: HashMap::new(),
            next_native_id: INITIAL_HOTKEY_ID,
        }
    }

    fn alloc_native_id(&mut self) -> i32 {
        loop {
            if self.next_native_id <= 0 {
                self.next_native_id = INITIAL_HOTKEY_ID;
            }
            let candidate = self.next_native_id;
            self.next_native_id = self.next_native_id.wrapping_add(1);
            if !self.by_native_id.contains_key(&candidate) {
                return candidate;
            }
        }
    }

    /// Looks up the invocation metadata for a fired Win32 `WM_HOTKEY` identifier.
    pub fn invocation_for_native_id(&self, native_id: i32) -> Option<HotkeyInvocation> {
        let key = self.by_native_id.get(&native_id)?;
        let entry = self.by_id.get(key)?;
        Some(HotkeyInvocation {
            id: entry.binding.id.clone(),
            gesture: entry.normalized_gesture.clone(),
            scope: entry.binding.scope.clone(),
            action: entry.binding.action.clone(),
        })
    }

    /// Returns all currently active native IDs for teardown.
    pub fn active_native_ids(&self) -> Vec<i32> {
        self.by_native_id.keys().copied().collect()
    }

    /// Clears internal bookkeeping after unregistering all native hotkeys.
    pub fn clear(&mut self) {
        self.by_id.clear();
        self.by_native_id.clear();
    }

    /// Reconciles `desired` against the active table using `register_fn` and `unregister_fn`.
    pub fn reconcile<R, U>(
        &mut self,
        desired: &[HotkeyBinding],
        mut register_fn: R,
        mut unregister_fn: U,
    ) -> Vec<HotkeySyncResult>
    where
        R: FnMut(i32, &HotkeyGesture) -> Result<(), PlatformError>,
        U: FnMut(i32) -> Result<(), PlatformError>,
    {
        let mut results = Vec::new();
        let mut winners: Vec<(String, HotkeyBinding, HotkeyGesture)> = Vec::new();
        let mut winner_keys: HashSet<String> = HashSet::new();
        let mut seen_gestures: HashMap<String, String> = HashMap::new();
        let mut seen_ids: HashSet<String> = HashSet::new();

        for binding in desired {
            if let Err(err) = validate_hotkey_id(&binding.id) {
                results.push(HotkeySyncResult {
                    id: binding.id.clone(),
                    state: HotkeySyncState::ValidationFailed,
                    requested_gesture: binding.gesture.clone(),
                    active_gesture: None,
                    success: false,
                    message: err.to_string(),
                });
                continue;
            }
            let id_key = binding.id.to_ascii_lowercase();
            if !seen_ids.insert(id_key.clone()) {
                results.push(HotkeySyncResult {
                    id: binding.id.clone(),
                    state: HotkeySyncState::Conflict,
                    requested_gesture: binding.gesture.clone(),
                    active_gesture: self
                        .by_id
                        .get(&id_key)
                        .map(|entry| entry.normalized_gesture.clone()),
                    success: false,
                    message: format!("Duplicate hotkey id '{}'.", binding.id),
                });
                continue;
            }
            if binding.scope.trim().is_empty() {
                let active = self
                    .by_id
                    .get(&id_key)
                    .map(|entry| entry.normalized_gesture.clone());
                results.push(HotkeySyncResult {
                    id: binding.id.clone(),
                    state: if active.is_some() {
                        HotkeySyncState::KeptPrevious
                    } else {
                        HotkeySyncState::ValidationFailed
                    },
                    requested_gesture: binding.gesture.clone(),
                    active_gesture: active,
                    success: false,
                    message: "Hotkey scope is required.".to_owned(),
                });
                continue;
            }
            let parsed = match HotkeyGesture::parse(&binding.gesture) {
                Ok(g) => g,
                Err(err) => {
                    let active = self
                        .by_id
                        .get(&id_key)
                        .map(|entry| entry.normalized_gesture.clone());
                    results.push(HotkeySyncResult {
                        id: binding.id.clone(),
                        state: if active.is_some() {
                            HotkeySyncState::KeptPrevious
                        } else {
                            HotkeySyncState::ValidationFailed
                        },
                        requested_gesture: binding.gesture.clone(),
                        active_gesture: active,
                        success: false,
                        message: err.to_string(),
                    });
                    continue;
                }
            };
            let gesture_key = parsed.normalized.to_ascii_lowercase();
            if let Some(winner_id) = seen_gestures.get(&gesture_key) {
                let active = self
                    .by_id
                    .get(&id_key)
                    .map(|entry| entry.normalized_gesture.clone());
                results.push(HotkeySyncResult {
                    id: binding.id.clone(),
                    state: HotkeySyncState::Conflict,
                    requested_gesture: parsed.normalized,
                    active_gesture: active,
                    success: false,
                    message: format!(
                        "Same gesture as {winner_id}; only that binding is registered."
                    ),
                });
                continue;
            }
            seen_gestures.insert(gesture_key, binding.id.clone());
            winner_keys.insert(id_key.clone());
            winners.push((id_key, binding.clone(), parsed));
        }

        // Remove bindings that are no longer desired (skip ones that failed validation so callers
        // keep their previous gesture alive until fixed or removed).
        let to_remove: Vec<String> = self
            .by_id
            .keys()
            .filter(|id_key| !winner_keys.contains(*id_key) && !seen_ids.contains(*id_key))
            .cloned()
            .collect();
        for id_key in to_remove {
            if let Some(old) = self.by_id.get(&id_key).cloned() {
                match unregister_fn(old.native_id) {
                    Ok(()) => {
                        self.by_id.remove(&id_key);
                        self.by_native_id.remove(&old.native_id);
                        results.push(HotkeySyncResult {
                            id: old.binding.id,
                            state: HotkeySyncState::Unregistered,
                            requested_gesture: old.normalized_gesture.clone(),
                            active_gesture: None,
                            success: true,
                            message: format!(
                                "Unregistered global hotkey '{}'.",
                                old.normalized_gesture
                            ),
                        });
                    }
                    Err(err) => {
                        results.push(HotkeySyncResult {
                            id: old.binding.id,
                            state: HotkeySyncState::UnregisterFailed,
                            requested_gesture: old.normalized_gesture.clone(),
                            active_gesture: Some(old.normalized_gesture),
                            success: false,
                            message: err.to_string(),
                        });
                    }
                }
            }
        }

        // Apply additions and gesture changes (register-new before unregister-old).
        for (id_key, binding, gesture) in winners {
            if let Some(existing) = self.by_id.get(&id_key).cloned() {
                if existing
                    .normalized_gesture
                    .eq_ignore_ascii_case(&gesture.normalized)
                {
                    let updated = ActiveHotkey {
                        binding: binding.clone(),
                        normalized_gesture: gesture.normalized.clone(),
                        native_id: existing.native_id,
                    };
                    self.by_id.insert(id_key, updated);
                    results.push(HotkeySyncResult {
                        id: binding.id,
                        state: HotkeySyncState::Active,
                        requested_gesture: gesture.normalized.clone(),
                        active_gesture: Some(gesture.normalized),
                        success: true,
                        message: "Registered by the operating system.".to_owned(),
                    });
                    continue;
                }

                let new_native_id = self.alloc_native_id();
                if let Err(err) = register_fn(new_native_id, &gesture) {
                    results.push(HotkeySyncResult {
                        id: binding.id,
                        state: HotkeySyncState::KeptPrevious,
                        requested_gesture: gesture.normalized,
                        active_gesture: Some(existing.normalized_gesture),
                        success: false,
                        message: format!("{err} The previous gesture is still active."),
                    });
                    continue;
                }

                if let Err(err) = unregister_fn(existing.native_id) {
                    let _ = unregister_fn(new_native_id);
                    results.push(HotkeySyncResult {
                        id: binding.id,
                        state: HotkeySyncState::KeptPrevious,
                        requested_gesture: gesture.normalized,
                        active_gesture: Some(existing.normalized_gesture),
                        success: false,
                        message: err.to_string(),
                    });
                    continue;
                }

                self.by_native_id.remove(&existing.native_id);
                self.by_native_id.insert(new_native_id, id_key.clone());
                self.by_id.insert(
                    id_key,
                    ActiveHotkey {
                        binding: binding.clone(),
                        normalized_gesture: gesture.normalized.clone(),
                        native_id: new_native_id,
                    },
                );
                results.push(HotkeySyncResult {
                    id: binding.id,
                    state: HotkeySyncState::Active,
                    requested_gesture: gesture.normalized.clone(),
                    active_gesture: Some(gesture.normalized),
                    success: true,
                    message: "Updated global hotkey binding.".to_owned(),
                });
                continue;
            }

            let native_id = self.alloc_native_id();
            match register_fn(native_id, &gesture) {
                Ok(()) => {
                    self.by_native_id.insert(native_id, id_key.clone());
                    self.by_id.insert(
                        id_key,
                        ActiveHotkey {
                            binding: binding.clone(),
                            normalized_gesture: gesture.normalized.clone(),
                            native_id,
                        },
                    );
                    results.push(HotkeySyncResult {
                        id: binding.id,
                        state: HotkeySyncState::Active,
                        requested_gesture: gesture.normalized.clone(),
                        active_gesture: Some(gesture.normalized),
                        success: true,
                        message: "Registered by the operating system.".to_owned(),
                    });
                }
                Err(err) => {
                    let state = if matches!(err, PlatformError::Conflict(_)) {
                        HotkeySyncState::Conflict
                    } else {
                        HotkeySyncState::Failed
                    };
                    results.push(HotkeySyncResult {
                        id: binding.id,
                        state,
                        requested_gesture: gesture.normalized,
                        active_gesture: None,
                        success: false,
                        message: err.to_string(),
                    });
                }
            }
        }

        results
    }
}

/// Native Windows global hotkey service running `RegisterHotKey` on a dedicated message thread.
///
/// Dropping [`GlobalHotkeyService`] requests shutdown non-blockingly without joining the thread.
#[cfg(windows)]
pub struct GlobalHotkeyService {
    shared: Arc<HotkeyShared>,
    loop_thread: Option<JoinHandle<()>>,
    dispatch_thread: Option<JoinHandle<()>>,
}

#[cfg(windows)]
struct HotkeyShared {
    thread_id: AtomicU32,
    shutting_down: AtomicBool,
    commands: Mutex<VecDeque<HotkeyCommand>>,
    dispatch_tx: Mutex<Option<mpsc::Sender<HotkeyInvocation>>>,
}

#[cfg(windows)]
enum HotkeyCommand {
    Sync {
        bindings: Vec<HotkeyBinding>,
        reply: mpsc::Sender<Vec<HotkeySyncResult>>,
    },
    Unregister {
        id: String,
        reply: mpsc::Sender<HotkeySyncResult>,
    },
    UnregisterAll {
        reply: mpsc::Sender<()>,
    },
    Dispose,
}

#[cfg(windows)]
impl GlobalHotkeyService {
    /// Starts the dedicated Win32 hotkey message loop and ordered invocation worker.
    pub fn start(
        on_pressed: impl Fn(HotkeyInvocation) + Send + Sync + 'static,
    ) -> anyhow::Result<Self> {
        use std::thread;

        let (dispatch_tx, dispatch_rx) = mpsc::channel::<HotkeyInvocation>();
        let shared = Arc::new(HotkeyShared {
            thread_id: AtomicU32::new(0),
            shutting_down: AtomicBool::new(false),
            commands: Mutex::new(VecDeque::new()),
            dispatch_tx: Mutex::new(Some(dispatch_tx)),
        });

        let dispatch_shared = Arc::clone(&shared);
        let dispatch_thread = thread::Builder::new()
            .name("mpt-windows-hotkey-dispatch".to_owned())
            .spawn(move || {
                while let Ok(invocation) = dispatch_rx.recv() {
                    if dispatch_shared.shutting_down.load(Ordering::Acquire) {
                        break;
                    }
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        on_pressed(invocation);
                    }));
                }
            })?;

        let (ready_tx, ready_rx) = mpsc::channel::<Result<(), PlatformError>>();
        let loop_shared = Arc::clone(&shared);
        let loop_thread = match thread::Builder::new()
            .name("mpt-windows-hotkeys".to_owned())
            .spawn(move || run_hotkey_loop(loop_shared, ready_tx))
        {
            Ok(handle) => handle,
            Err(err) => {
                signal_hotkey_shutdown(&shared);
                return Err(err.into());
            }
        };

        match ready_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => Ok(Self {
                shared,
                loop_thread: Some(loop_thread),
                dispatch_thread: Some(dispatch_thread),
            }),
            Ok(Err(err)) => {
                signal_hotkey_shutdown(&shared);
                Err(err.into())
            }
            Err(_) => {
                signal_hotkey_shutdown(&shared);
                Err(PlatformError::Timeout("Hotkey message loop did not start in time.").into())
            }
        }
    }

    /// Atomically reconciles the OS global hotkey registrations to match `bindings`.
    pub fn sync_bindings(
        &self,
        bindings: &[HotkeyBinding],
    ) -> Result<Vec<HotkeySyncResult>, PlatformError> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.enqueue(HotkeyCommand::Sync {
            bindings: bindings.to_vec(),
            reply: reply_tx,
        })?;
        reply_rx
            .recv_timeout(Duration::from_secs(5))
            .map_err(|err| match err {
                mpsc::RecvTimeoutError::Timeout => {
                    PlatformError::Timeout("Hotkey binding sync timed out.")
                }
                mpsc::RecvTimeoutError::Disconnected => {
                    PlatformError::Closed("Hotkey service is shutting down.")
                }
            })
    }

    /// Unregisters a single hotkey by binding ID.
    pub fn unregister(&self, id: &str) -> Result<HotkeySyncResult, PlatformError> {
        validate_hotkey_id(id)?;
        let (reply_tx, reply_rx) = mpsc::channel();
        self.enqueue(HotkeyCommand::Unregister {
            id: id.to_owned(),
            reply: reply_tx,
        })?;
        reply_rx
            .recv_timeout(Duration::from_secs(5))
            .map_err(|err| match err {
                mpsc::RecvTimeoutError::Timeout => {
                    PlatformError::Timeout("Hotkey unregister timed out.")
                }
                mpsc::RecvTimeoutError::Disconnected => {
                    PlatformError::Closed("Hotkey service is shutting down.")
                }
            })
    }

    /// Unregisters all currently registered hotkeys.
    pub fn unregister_all(&self) -> Result<(), PlatformError> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.enqueue(HotkeyCommand::UnregisterAll { reply: reply_tx })?;
        reply_rx
            .recv_timeout(Duration::from_secs(5))
            .map_err(|err| match err {
                mpsc::RecvTimeoutError::Timeout => {
                    PlatformError::Timeout("Hotkey unregister_all timed out.")
                }
                mpsc::RecvTimeoutError::Disconnected => {
                    PlatformError::Closed("Hotkey service is shutting down.")
                }
            })
    }

    /// Signals non-blocking shutdown without joining background threads.
    pub fn request_shutdown(&self) {
        signal_hotkey_shutdown(&self.shared);
    }

    /// Explicitly shuts down and waits up to `timeout` for the background threads to exit.
    pub fn shutdown_and_wait(mut self, timeout: Duration) -> bool {
        use std::time::Instant;

        self.request_shutdown();
        let deadline = Instant::now() + timeout;
        let mut exited = true;
        if let Some(handle) = self.loop_thread.take() {
            exited &= join_with_deadline(handle, deadline);
        }
        if let Some(handle) = self.dispatch_thread.take() {
            exited &= join_with_deadline(handle, deadline);
        }
        exited
    }

    fn enqueue(&self, command: HotkeyCommand) -> Result<(), PlatformError> {
        if self.shared.shutting_down.load(Ordering::Acquire) {
            return Err(PlatformError::Closed("Hotkey service is shutting down."));
        }
        let thread_id = self.shared.thread_id.load(Ordering::Acquire);
        if thread_id == 0 {
            return Err(PlatformError::Closed("Hotkey message loop is not running."));
        }
        {
            let mut queue = self
                .shared
                .commands
                .lock()
                .map_err(|_| PlatformError::Closed("Hotkey command queue poisoned."))?;
            queue.push_back(command);
        }
        let ok = unsafe {
            windows_sys::Win32::UI::WindowsAndMessaging::PostThreadMessageW(
                thread_id,
                WM_HOTKEY_COMMAND,
                0,
                0,
            )
        };
        if ok == 0 {
            return Err(PlatformError::os("PostThreadMessageW", unsafe {
                windows_sys::Win32::Foundation::GetLastError()
            }));
        }
        Ok(())
    }
}

#[cfg(windows)]
impl Drop for GlobalHotkeyService {
    fn drop(&mut self) {
        self.request_shutdown();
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
fn signal_hotkey_shutdown(shared: &HotkeyShared) {
    if shared.shutting_down.swap(true, Ordering::AcqRel) {
        return;
    }
    if let Ok(mut tx) = shared.dispatch_tx.lock() {
        *tx = None;
    }
    if let Ok(mut queue) = shared.commands.lock() {
        queue.push_back(HotkeyCommand::Dispose);
    }
    let thread_id = shared.thread_id.load(Ordering::Acquire);
    if thread_id != 0 {
        unsafe {
            windows_sys::Win32::UI::WindowsAndMessaging::PostThreadMessageW(
                thread_id,
                WM_HOTKEY_COMMAND,
                0,
                0,
            );
        }
    }
}

#[cfg(windows)]
struct ThreadIdResetGuard<'a>(&'a AtomicU32);

#[cfg(windows)]
impl Drop for ThreadIdResetGuard<'_> {
    fn drop(&mut self) {
        self.0.store(0, Ordering::Release);
    }
}

#[cfg(windows)]
fn run_hotkey_loop(shared: Arc<HotkeyShared>, ready_tx: mpsc::Sender<Result<(), PlatformError>>) {
    use std::mem::zeroed;
    use std::ptr;
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::System::Threading::GetCurrentThreadId;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{RegisterHotKey, UnregisterHotKey};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, GetMessageW, MSG, PM_NOREMOVE, PeekMessageW, PostQuitMessage,
        TranslateMessage, WM_HOTKEY,
    };

    let mut msg: MSG = unsafe { zeroed() };
    // Force creation of the thread message queue before publishing thread_id.
    unsafe {
        PeekMessageW(&mut msg, ptr::null_mut(), 0, 0, PM_NOREMOVE);
    }
    shared
        .thread_id
        .store(unsafe { GetCurrentThreadId() }, Ordering::Release);
    let _thread_id_guard = ThreadIdResetGuard(&shared.thread_id);
    if shared.shutting_down.load(Ordering::Acquire) {
        let _ = ready_tx.send(Err(PlatformError::Closed(
            "Hotkey service is shutting down.",
        )));
        return;
    }
    let _ = ready_tx.send(Ok(()));

    let mut table = HotkeyTable::new();
    let register_os = |native_id: i32, gesture: &HotkeyGesture| -> Result<(), PlatformError> {
        let ok = unsafe {
            RegisterHotKey(
                ptr::null_mut(),
                native_id,
                gesture.modifiers | MOD_NOREPEAT,
                gesture.virtual_key,
            )
        };
        if ok != 0 {
            return Ok(());
        }
        let code = unsafe { GetLastError() };
        if code == ERROR_HOTKEY_ALREADY_REGISTERED {
            Err(PlatformError::Conflict(format!(
                "Hotkey '{}' is already registered by another application.",
                gesture.normalized
            )))
        } else {
            Err(PlatformError::os("RegisterHotKey", code))
        }
    };
    let unregister_os = |native_id: i32| -> Result<(), PlatformError> {
        let ok = unsafe { UnregisterHotKey(ptr::null_mut(), native_id) };
        if ok != 0 {
            Ok(())
        } else {
            Err(PlatformError::os("UnregisterHotKey", unsafe {
                GetLastError()
            }))
        }
    };

    let mut exiting = false;
    while !exiting {
        let status = unsafe { GetMessageW(&mut msg, ptr::null_mut(), 0, 0) };
        if status <= 0 {
            break;
        }
        if msg.message == WM_HOTKEY {
            let native_id = msg.wParam as i32;
            if let Some(invocation) = table.invocation_for_native_id(native_id) {
                if !shared.shutting_down.load(Ordering::Acquire) {
                    if let Ok(guard) = shared.dispatch_tx.lock() {
                        if let Some(tx) = guard.as_ref() {
                            let _ = tx.send(invocation);
                        }
                    }
                }
            }
            continue;
        }
        if msg.message == WM_HOTKEY_COMMAND {
            let pending: Vec<HotkeyCommand> = match shared.commands.lock() {
                Ok(mut queue) => queue.drain(..).collect(),
                Err(_) => break,
            };
            for cmd in pending {
                match cmd {
                    HotkeyCommand::Sync { bindings, reply } => {
                        if shared.shutting_down.load(Ordering::Acquire) {
                            drop(reply);
                            continue;
                        }
                        let results = table.reconcile(&bindings, register_os, unregister_os);
                        let _ = reply.send(results);
                    }
                    HotkeyCommand::Unregister { id, reply } => {
                        let key = id.to_ascii_lowercase();
                        let res = if let Some(existing) = table.by_id.get(&key).cloned() {
                            match unregister_os(existing.native_id) {
                                Ok(()) => {
                                    table.by_id.remove(&key);
                                    table.by_native_id.remove(&existing.native_id);
                                    HotkeySyncResult {
                                        id,
                                        state: HotkeySyncState::Unregistered,
                                        requested_gesture: existing.normalized_gesture,
                                        active_gesture: None,
                                        success: true,
                                        message: "Unregistered global hotkey.".to_owned(),
                                    }
                                }
                                Err(err) => HotkeySyncResult {
                                    id,
                                    state: HotkeySyncState::UnregisterFailed,
                                    requested_gesture: existing.normalized_gesture.clone(),
                                    active_gesture: Some(existing.normalized_gesture),
                                    success: false,
                                    message: err.to_string(),
                                },
                            }
                        } else {
                            HotkeySyncResult {
                                id,
                                state: HotkeySyncState::NotRegistered,
                                requested_gesture: String::new(),
                                active_gesture: None,
                                success: true,
                                message: "Hotkey was not registered.".to_owned(),
                            }
                        };
                        let _ = reply.send(res);
                    }
                    HotkeyCommand::UnregisterAll { reply } => {
                        for native_id in table.active_native_ids() {
                            let _ = unregister_os(native_id);
                        }
                        table.clear();
                        let _ = reply.send(());
                    }
                    HotkeyCommand::Dispose => {
                        for native_id in table.active_native_ids() {
                            let _ = unregister_os(native_id);
                        }
                        table.clear();
                        exiting = true;
                        unsafe {
                            PostQuitMessage(0);
                        }
                        break;
                    }
                }
            }
            continue;
        }

        unsafe {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    for native_id in table.active_native_ids() {
        let _ = unregister_os(native_id);
    }
    table.clear();
    if let Ok(mut queue) = shared.commands.lock() {
        queue.clear();
    }
}

/// Non-Windows stub keeping downstream code compiling via `cfg`.
#[cfg(not(windows))]
pub struct GlobalHotkeyService;

#[cfg(not(windows))]
impl GlobalHotkeyService {
    pub fn start(
        _on_pressed: impl Fn(HotkeyInvocation) + Send + Sync + 'static,
    ) -> anyhow::Result<Self> {
        Err(PlatformError::Unsupported("Windows global hotkeys require Windows.").into())
    }

    pub fn sync_bindings(
        &self,
        _bindings: &[HotkeyBinding],
    ) -> Result<Vec<HotkeySyncResult>, PlatformError> {
        Err(PlatformError::Unsupported(
            "Windows global hotkeys require Windows.",
        ))
    }

    pub fn unregister(&self, _id: &str) -> Result<HotkeySyncResult, PlatformError> {
        Err(PlatformError::Unsupported(
            "Windows global hotkeys require Windows.",
        ))
    }

    pub fn unregister_all(&self) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported(
            "Windows global hotkeys require Windows.",
        ))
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
    fn gesture_parser_normalizes_modifiers_aliases_and_named_keys() {
        let g = HotkeyGesture::parse("shift + cmd + control + alt + pgdn").expect("parses");
        assert_eq!(g.modifiers, MOD_CONTROL | MOD_ALT | MOD_SHIFT | MOD_WIN);
        assert_eq!(g.virtual_key, 0x22);
        assert_eq!(g.normalized, "Ctrl+Alt+Shift+Win+PageDown");

        let f12 = HotkeyGesture::parse("ctrl+f12").expect("parses");
        assert_eq!(f12.virtual_key, 0x7B);
        assert_eq!(f12.normalized, "Ctrl+F12");

        let bare = HotkeyGesture::parse_with_options("esc", false).expect("parses");
        assert_eq!(bare.modifiers, 0);
        assert_eq!(bare.virtual_key, 0x1B);
        assert_eq!(bare.normalized, "Escape");
    }

    #[test]
    fn gesture_parser_rejects_invalid_inputs() {
        assert!(HotkeyGesture::parse("Space").is_err());
        assert!(HotkeyGesture::parse("Ctrl+Alt").is_err());
        assert!(HotkeyGesture::parse("Ctrl+A+B").is_err());
        assert!(HotkeyGesture::parse("Ctrl+F25").is_err());
        assert!(HotkeyGesture::parse("Ctrl+UnknownKey").is_err());
        assert!(HotkeyGesture::parse("   ").is_err());
    }

    #[test]
    fn hotkey_table_updates_atomically_and_keeps_previous_on_conflict() {
        let mut table = HotkeyTable::new();
        let os_active = std::cell::RefCell::new(HashMap::<i32, u32>::new());
        let mut blocked_vk: Option<u32> = None;

        let b1 = vec![
            HotkeyBinding::new("shell.palette", "Alt+Space", "global", "Open palette")
                .with_action("palette"),
            HotkeyBinding::new("dup.palette", "alt+space", "global", "Duplicate"),
        ];

        let r1 = table.reconcile(
            &b1,
            |native_id, g| {
                if Some(g.virtual_key) == blocked_vk {
                    return Err(PlatformError::Conflict("busy".to_owned()));
                }
                os_active.borrow_mut().insert(native_id, g.virtual_key);
                Ok(())
            },
            |native_id| {
                os_active.borrow_mut().remove(&native_id);
                Ok(())
            },
        );
        assert_eq!(r1.len(), 2);
        assert!(r1.iter().any(|r| r.id == "shell.palette" && r.state == HotkeySyncState::Active));
        assert!(r1.iter().any(|r| r.id == "dup.palette" && r.state == HotkeySyncState::Conflict));
        assert_eq!(os_active.borrow().len(), 1);
        let original_native = *os_active.borrow().keys().next().unwrap();

        // Update gesture to a conflicting key: old gesture MUST stay registered.
        blocked_vk = Some(b'K' as u32);
        let b2 = vec![
            HotkeyBinding::new("shell.palette", "Ctrl+K", "global", "Open palette")
                .with_action("palette"),
        ];
        let r2 = table.reconcile(
            &b2,
            |native_id, g| {
                if Some(g.virtual_key) == blocked_vk {
                    return Err(PlatformError::Conflict("busy".to_owned()));
                }
                os_active.borrow_mut().insert(native_id, g.virtual_key);
                Ok(())
            },
            |native_id| {
                os_active.borrow_mut().remove(&native_id);
                Ok(())
            },
        );
        assert_eq!(r2[0].state, HotkeySyncState::KeptPrevious);
        assert_eq!(r2[0].active_gesture.as_deref(), Some("Alt+Space"));
        assert!(os_active.borrow().contains_key(&original_native));

        // Now unblock Ctrl+K: new registers first, old unregisters cleanly.
        let r3 = table.reconcile(
            &b2,
            |native_id, g| {
                os_active.borrow_mut().insert(native_id, g.virtual_key);
                Ok(())
            },
            |native_id| {
                os_active.borrow_mut().remove(&native_id);
                Ok(())
            },
        );
        assert_eq!(r3[0].state, HotkeySyncState::Active);
        assert_eq!(r3[0].active_gesture.as_deref(), Some("Ctrl+K"));
        assert_eq!(os_active.borrow().len(), 1);
        let new_native = *os_active.borrow().keys().next().unwrap();
        assert_ne!(new_native, original_native);
        assert_eq!(
            table.invocation_for_native_id(new_native).unwrap().action,
            "palette"
        );

        // Removing all bindings unregisters the OS hotkey.
        let r4 = table.reconcile(
            &[],
            |_id, _g| Ok(()),
            |native_id| {
                os_active.borrow_mut().remove(&native_id);
                Ok(())
            },
        );
        assert_eq!(r4[0].state, HotkeySyncState::Unregistered);
        assert!(os_active.borrow().is_empty());
    }

    #[test]
    fn reconcile_empty_scope_preserves_existing_binding_without_duplicate_results() {
        let mut table = HotkeyTable::new();
        let active = vec![HotkeyBinding::new(
            "shell.palette",
            "Alt+Space",
            "global",
            "Open palette",
        )];
        let r1 = table.reconcile(&active, |_id, _g| Ok(()), |_id| Ok(()));
        assert_eq!(r1.len(), 1);
        assert_eq!(r1[0].state, HotkeySyncState::Active);

        let invalid_scope = vec![HotkeyBinding::new(
            "shell.palette",
            "Ctrl+K",
            "   ",
            "Missing scope",
        )];
        let mut unreg_calls = 0usize;
        let r2 = table.reconcile(
            &invalid_scope,
            |_id, _g| Ok(()),
            |_id| {
                unreg_calls += 1;
                Ok(())
            },
        );
        assert_eq!(unreg_calls, 0);
        assert_eq!(r2.len(), 1);
        assert_eq!(r2[0].id, "shell.palette");
        assert_eq!(r2[0].state, HotkeySyncState::KeptPrevious);
        assert_eq!(r2[0].active_gesture.as_deref(), Some("Alt+Space"));
    }
}
