//! Cross-platform hotkey gesture parsing, keycode mapping, tray menu planning,
//! hotkey/tray service abstractions, and pure overlay dispatch/window helpers.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::shared::{
    HOTKEY_DEFINITIONS, hotkey_definition_by_command, hotkey_definition_by_id,
    normalize_color_hex, overlay_alpha_fraction, parse_overlay_rgb, profile_sort_order,
};
use crate::state::{
    OverlaySettings, OverlayState, PHASE_LONG_BREAK, PHASE_PAUSED, PHASE_SHORT_BREAK, PHASE_WORK,
    ScreenEaseState,
};

// Windows virtual-modifier constants (matches `KeyboardShortcutGesture.cs`).
pub const MOD_ALT: u32 = 0x0001;
pub const MOD_CONTROL: u32 = 0x0002;
pub const MOD_SHIFT: u32 = 0x0004;
pub const MOD_WIN: u32 = 0x0008;
pub const MOD_NOREPEAT: u32 = 0x4000;

// macOS Carbon modifier masks from `Events.h` (matches `MacKeyCodes.cs`).
pub const CARBON_CMD_KEY_MASK: u32 = 0x0100;
pub const CARBON_SHIFT_KEY_MASK: u32 = 0x0200;
pub const CARBON_OPTION_KEY_MASK: u32 = 0x0800;
pub const CARBON_CONTROL_KEY_MASK: u32 = 0x1000;

// Shared Win32 window style / message constants exposed for cross-platform tests.
pub const WIN32_WS_EX_LAYERED: u32 = 0x0008_0000;
pub const WIN32_WS_EX_TRANSPARENT: u32 = 0x0000_0020;
pub const WIN32_WS_EX_TOOLWINDOW: u32 = 0x0000_0080;
pub const WIN32_WS_EX_TOPMOST: u32 = 0x0000_0008;
pub const WIN32_WS_EX_NOACTIVATE: u32 = 0x0800_0000;
pub const WIN32_WS_POPUP: u32 = 0x8000_0000;
pub const WIN32_WM_CLOSE: u32 = 0x0010;
pub const WIN32_WM_QUERYENDSESSION: u32 = 0x0011;
pub const WIN32_WM_ENDSESSION: u32 = 0x0016;
pub const WIN32_WM_MOUSEACTIVATE: u32 = 0x0021;
pub const WIN32_WM_DISPLAYCHANGE: u32 = 0x007E;
pub const WIN32_WM_NCHITTEST: u32 = 0x0084;
pub const WIN32_WM_POWERBROADCAST: u32 = 0x0218;
pub const WIN32_PBT_APMRESUMESUSPEND: usize = 7;
pub const WIN32_PBT_APMRESUMEAUTOMATIC: usize = 18;
pub const WIN32_HTTRANSPARENT: isize = -1;
pub const WIN32_MA_NOACTIVATE: isize = 3;

// AppKit overlay window constants (macOS).
pub const MAC_OVERLAY_WINDOW_LEVEL: isize = 1000; // NSScreenSaverWindowLevel
pub const MAC_COLLECTION_JOIN_ALL_SPACES: usize = 1 << 0;
pub const MAC_COLLECTION_STATIONARY: usize = 1 << 4;
pub const MAC_COLLECTION_IGNORES_CYCLE: usize = 1 << 6;
pub const MAC_COLLECTION_FULL_SCREEN_AUXILIARY: usize = 1 << 8;
pub const MAC_OVERLAY_COLLECTION_BEHAVIOR: usize = MAC_COLLECTION_JOIN_ALL_SPACES
    | MAC_COLLECTION_STATIONARY
    | MAC_COLLECTION_IGNORES_CYCLE
    | MAC_COLLECTION_FULL_SCREEN_AUXILIARY;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedHotkeyGesture {
    pub modifiers: u32,
    pub virtual_key: u32,
    pub normalized: String,
}

impl ParsedHotkeyGesture {
    pub fn windows_modifiers(&self) -> u32 {
        self.modifiers | MOD_NOREPEAT
    }

    pub fn carbon_modifiers(&self) -> u32 {
        to_carbon_modifiers(self.modifiers)
    }

    pub fn mac_key_code(&self) -> Option<u16> {
        mac_key_code(self.virtual_key)
    }
}

/// Parses a `Ctrl+Alt+Shift+Win+Key` gesture matching `KeyboardShortcutGesture.TryParse`.
pub fn parse_hotkey_gesture(
    gesture: &str,
    require_modifier: bool,
) -> Result<ParsedHotkeyGesture, String> {
    let trimmed = gesture.trim();
    if trimmed.is_empty() {
        return Err("Keyboard shortcut is required.".to_owned());
    }
    let tokens: Vec<&str> = trimmed
        .split('+')
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .collect();
    if tokens.is_empty() {
        return Err("Keyboard shortcut is required.".to_owned());
    }

    let mut modifiers = 0_u32;
    let mut key_token: Option<&str> = None;
    for token in tokens {
        if let Some(flag) = normalize_modifier_token(token) {
            modifiers |= flag;
            continue;
        }
        if key_token.is_some() {
            return Err(format!(
                "Keyboard shortcut '{gesture}' contains more than one key."
            ));
        }
        key_token = Some(token);
    }

    if require_modifier && modifiers == 0 {
        return Err("Hotkey gesture must include at least one modifier.".to_owned());
    }
    let Some(key_token) = key_token else {
        return Err("Keyboard shortcut must include a key.".to_owned());
    };
    let (virtual_key, normalized_key) = parse_key_token(key_token)?;
    Ok(ParsedHotkeyGesture {
        modifiers,
        virtual_key,
        normalized: format_normalized_gesture(modifiers, &normalized_key),
    })
}

fn normalize_modifier_token(token: &str) -> Option<u32> {
    match token.trim().to_ascii_lowercase().as_str() {
        "ctrl" | "control" => Some(MOD_CONTROL),
        "alt" | "option" | "opt" => Some(MOD_ALT),
        "shift" => Some(MOD_SHIFT),
        "win" | "windows" | "meta" | "cmd" | "command" => Some(MOD_WIN),
        _ => None,
    }
}

fn parse_key_token(token: &str) -> Result<(u32, String), String> {
    let trimmed = token.trim();
    if trimmed.len() == 1 {
        let ch = trimmed.chars().next().unwrap().to_ascii_uppercase();
        if ch.is_ascii_uppercase() || ch.is_ascii_digit() {
            return Ok((u32::from(ch as u8), ch.to_string()));
        }
    }
    if (2..=3).contains(&trimmed.len())
        && trimmed.as_bytes()[0].eq_ignore_ascii_case(&b'f')
        && let Ok(num) = trimmed[1..].parse::<u32>()
        && (1..=24).contains(&num)
    {
        return Ok((0x70 + num - 1, format!("F{num}")));
    }
    let named = match trimmed.to_ascii_lowercase().as_str() {
        "space" => Some((0x20, "Space")),
        "tab" => Some((0x09, "Tab")),
        "enter" | "return" => Some((0x0D, "Enter")),
        "escape" | "esc" => Some((0x1B, "Escape")),
        "backspace" => Some((0x08, "Backspace")),
        "delete" | "del" => Some((0x2E, "Delete")),
        "insert" | "ins" => Some((0x2D, "Insert")),
        "home" => Some((0x24, "Home")),
        "end" => Some((0x23, "End")),
        "pageup" | "pgup" => Some((0x21, "PageUp")),
        "pagedown" | "pgdn" => Some((0x22, "PageDown")),
        "left" => Some((0x25, "Left")),
        "up" => Some((0x26, "Up")),
        "right" => Some((0x27, "Right")),
        "down" => Some((0x28, "Down")),
        "oemcomma" => Some((0xBC, "OemComma")),
        "oemperiod" => Some((0xBE, "OemPeriod")),
        "oemminus" => Some((0xBD, "OemMinus")),
        "oemplus" => Some((0xBB, "OemPlus")),
        "oemopenbrackets" => Some((0xDB, "OemOpenBrackets")),
        "oemclosebrackets" => Some((0xDD, "OemCloseBrackets")),
        "oemsemicolon" => Some((0xBA, "OemSemicolon")),
        "oemquotes" => Some((0xDE, "OemQuotes")),
        "oemquestion" => Some((0xBF, "OemQuestion")),
        "oempipe" => Some((0xDC, "OemPipe")),
        "oemtilde" => Some((0xC0, "OemTilde")),
        _ => None,
    };
    if let Some((vk, canonical)) = named {
        Ok((vk, canonical.to_owned()))
    } else {
        Err(format!("Keyboard shortcut key '{trimmed}' is unsupported."))
    }
}

pub fn format_normalized_gesture(modifiers: u32, key: &str) -> String {
    let mut parts = Vec::with_capacity(5);
    if (modifiers & MOD_CONTROL) == MOD_CONTROL {
        parts.push("Ctrl");
    }
    if (modifiers & MOD_ALT) == MOD_ALT {
        parts.push("Alt");
    }
    if (modifiers & MOD_SHIFT) == MOD_SHIFT {
        parts.push("Shift");
    }
    if (modifiers & MOD_WIN) == MOD_WIN {
        parts.push("Win");
    }
    parts.push(key);
    parts.join("+")
}

/// Converts normalized Windows modifier flags to Carbon `RegisterEventHotKey` flags.
pub fn to_carbon_modifiers(modifiers: u32) -> u32 {
    let mut carbon = 0_u32;
    if (modifiers & MOD_CONTROL) != 0 {
        carbon |= CARBON_CONTROL_KEY_MASK;
    }
    if (modifiers & MOD_ALT) != 0 {
        carbon |= CARBON_OPTION_KEY_MASK;
    }
    if (modifiers & MOD_SHIFT) != 0 {
        carbon |= CARBON_SHIFT_KEY_MASK;
    }
    if (modifiers & MOD_WIN) != 0 {
        carbon |= CARBON_CMD_KEY_MASK;
    }
    carbon
}

/// Translates a Windows virtual key code into the macOS ANSI virtual key code (`MacKeyCodes.cs`).
pub fn mac_key_code(virtual_key: u32) -> Option<u16> {
    let code = match virtual_key {
        // Letters (kVK_ANSI_A ... kVK_ANSI_Z)
        0x41 => 0x00, // A
        0x42 => 0x0B, // B
        0x43 => 0x08, // C
        0x44 => 0x02, // D
        0x45 => 0x0E, // E
        0x46 => 0x03, // F
        0x47 => 0x05, // G
        0x48 => 0x04, // H
        0x49 => 0x22, // I
        0x4A => 0x26, // J
        0x4B => 0x28, // K
        0x4C => 0x25, // L
        0x4D => 0x2E, // M
        0x4E => 0x2D, // N
        0x4F => 0x1F, // O
        0x50 => 0x23, // P
        0x51 => 0x0C, // Q
        0x52 => 0x0F, // R
        0x53 => 0x01, // S
        0x54 => 0x11, // T
        0x55 => 0x20, // U
        0x56 => 0x09, // V
        0x57 => 0x0D, // W
        0x58 => 0x07, // X
        0x59 => 0x10, // Y
        0x5A => 0x06, // Z

        // Digits (kVK_ANSI_0 ... kVK_ANSI_9)
        0x30 => 0x1D,
        0x31 => 0x12,
        0x32 => 0x13,
        0x33 => 0x14,
        0x34 => 0x15,
        0x35 => 0x17,
        0x36 => 0x16,
        0x37 => 0x1A,
        0x38 => 0x1C,
        0x39 => 0x19,

        // Function keys F1..=F20
        0x70 => 0x7A, // F1
        0x71 => 0x78, // F2
        0x72 => 0x63, // F3
        0x73 => 0x76, // F4
        0x74 => 0x60, // F5
        0x75 => 0x61, // F6
        0x76 => 0x62, // F7
        0x77 => 0x64, // F8
        0x78 => 0x65, // F9
        0x79 => 0x6D, // F10
        0x7A => 0x67, // F11
        0x7B => 0x6F, // F12
        0x7C => 0x69, // F13
        0x7D => 0x6B, // F14
        0x7E => 0x71, // F15
        0x7F => 0x6A, // F16
        0x80 => 0x40, // F17
        0x81 => 0x4F, // F18
        0x82 => 0x50, // F19
        0x83 => 0x5A, // F20

        // Named keys
        0x20 => 0x31, // Space
        0x09 => 0x30, // Tab
        0x0D => 0x24, // Enter / Return
        0x1B => 0x35, // Escape
        0x08 => 0x33, // Backspace -> kVK_Delete
        0x2E => 0x75, // Delete -> kVK_ForwardDelete
        0x2D => 0x72, // Insert -> kVK_Help
        0x24 => 0x73, // Home
        0x23 => 0x77, // End
        0x21 => 0x74, // PageUp
        0x22 => 0x79, // PageDown
        0x25 => 0x7B, // Left
        0x26 => 0x7E, // Up
        0x27 => 0x7C, // Right
        0x28 => 0x7D, // Down

        // OEM punctuation
        0xBA => 0x29, // ;
        0xBB => 0x18, // =
        0xBC => 0x2B, // ,
        0xBD => 0x1B, // -
        0xBE => 0x2F, // .
        0xBF => 0x2C, // /
        0xC0 => 0x32, // `
        0xDB => 0x21, // [
        0xDC => 0x2A, // \
        0xDD => 0x1E, // ]
        0xDE => 0x27, // '
        _ => return None,
    };
    Some(code)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HotkeySyncItem {
    pub id: String,
    pub title: String,
    pub command_id: String,
    pub gesture: String,
    pub default_gesture: String,
    pub enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HotkeyDiagnostic {
    pub id: String,
    pub title: String,
    pub command_id: String,
    pub gesture: String,
    pub default_gesture: String,
    pub enabled: bool,
    pub state: String,
    pub message: String,
}

impl HotkeyDiagnostic {
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "title": self.title,
            "commandId": self.command_id,
            "gesture": self.gesture,
            "defaultGesture": self.default_gesture,
            "enabled": self.enabled,
            "state": self.state,
            "message": self.message,
        })
    }
}

pub type HotkeyPressCallback = Arc<dyn Fn(String) + Send + Sync>;

/// Host/OS global hotkey registration adapter.
pub trait HotkeyService: Send + Sync {
    /// Returns `true` when backed by a real host/OS hotkey registrar that should consume
    /// `hotkeys_need_sync`. Safe logical-only fallbacks return `false`.
    fn is_host_backed(&self) -> bool {
        true
    }

    fn apply(&self, bindings: &[HotkeySyncItem]) -> Vec<HotkeyDiagnostic>;

    fn diagnostics(&self) -> Vec<HotkeyDiagnostic>;

    fn set_press_handler(&self, _handler: Option<HotkeyPressCallback>) {}

    fn unregister_all(&self) {}
}

/// Pure in-memory hotkey service used in tests and hosts without OS global hotkeys.
/// Validates gestures and detects conflicts while keeping enabled bindings in `"pending"`.
#[derive(Default)]
pub struct LogicalHotkeyService {
    diagnostics: Mutex<Vec<HotkeyDiagnostic>>,
    handler: Mutex<Option<HotkeyPressCallback>>,
}

impl LogicalHotkeyService {
    pub fn new() -> Self {
        Self::default()
    }

    /// Simulates a hotkey press in tests when a handler is attached.
    pub fn simulate_press(&self, id: &str) -> bool {
        let handler = self
            .handler
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        if let Some(cb) = handler {
            cb(id.to_owned());
            true
        } else {
            false
        }
    }
}

impl HotkeyService for LogicalHotkeyService {
    fn is_host_backed(&self) -> bool {
        false
    }

    fn apply(&self, bindings: &[HotkeySyncItem]) -> Vec<HotkeyDiagnostic> {
        let diags = validate_and_plan_hotkeys(bindings, "pending", "Awaiting host hotkey registration.");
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
        let mut guard = self.diagnostics.lock().unwrap_or_else(|p| p.into_inner());
        for item in guard.iter_mut() {
            if item.enabled {
                item.state = "disabled".to_owned();
                item.message = "Unregistered.".to_owned();
            }
        }
    }
}

/// Validates gestures and detects intra-module duplicate conflicts across enabled bindings.
pub fn validate_and_plan_hotkeys(
    bindings: &[HotkeySyncItem],
    ready_state: &str,
    ready_message: &str,
) -> Vec<HotkeyDiagnostic> {
    let mut seen_gestures: HashMap<String, String> = HashMap::new();
    bindings
        .iter()
        .map(|item| {
            if !item.enabled {
                return HotkeyDiagnostic {
                    id: item.id.clone(),
                    title: item.title.clone(),
                    command_id: item.command_id.clone(),
                    gesture: item.gesture.clone(),
                    default_gesture: item.default_gesture.clone(),
                    enabled: false,
                    state: "disabled".to_owned(),
                    message: "Disabled by module settings.".to_owned(),
                };
            }
            let parsed = match parse_hotkey_gesture(&item.gesture, true) {
                Ok(parsed) => parsed,
                Err(err) => {
                    return HotkeyDiagnostic {
                        id: item.id.clone(),
                        title: item.title.clone(),
                        command_id: item.command_id.clone(),
                        gesture: item.gesture.clone(),
                        default_gesture: item.default_gesture.clone(),
                        enabled: true,
                        state: "failed".to_owned(),
                        message: err,
                    };
                }
            };
            let key = parsed.normalized.to_ascii_lowercase();
            if let Some(existing_id) = seen_gestures.get(&key) {
                return HotkeyDiagnostic {
                    id: item.id.clone(),
                    title: item.title.clone(),
                    command_id: item.command_id.clone(),
                    gesture: parsed.normalized,
                    default_gesture: item.default_gesture.clone(),
                    enabled: true,
                    state: "conflict".to_owned(),
                    message: format!(
                        "Gesture '{}' conflicts with '{}'.",
                        item.gesture, existing_id
                    ),
                };
            }
            seen_gestures.insert(key, item.id.clone());
            HotkeyDiagnostic {
                id: item.id.clone(),
                title: item.title.clone(),
                command_id: item.command_id.clone(),
                gesture: parsed.normalized,
                default_gesture: item.default_gesture.clone(),
                enabled: true,
                state: ready_state.to_owned(),
                message: ready_message.to_owned(),
            }
        })
        .collect()
}

/// Builds the canonical 8-item hotkey sync list from persisted state.
pub fn build_hotkey_sync_items(state: &ScreenEaseState) -> Vec<HotkeySyncItem> {
    let saved = state.hotkeys();
    let by_id: HashMap<String, _> = saved
        .iter()
        .map(|b| (b.id.to_ascii_lowercase(), b))
        .collect();
    HOTKEY_DEFINITIONS
        .iter()
        .map(|def| {
            let entry = by_id.get(&def.id.to_ascii_lowercase());
            let (gesture, enabled) = match entry {
                Some(binding) => (binding.gesture.clone(), binding.enabled),
                None => (def.default_gesture.to_owned(), false),
            };
            HotkeySyncItem {
                id: def.id.to_owned(),
                title: def.title.to_owned(),
                command_id: def.command_id.to_owned(),
                gesture,
                default_gesture: def.default_gesture.to_owned(),
                enabled,
            }
        })
        .collect()
}

/// Combines persisted hotkey items with live diagnostics from `service`.
pub fn build_hotkey_diagnostics(
    state: &ScreenEaseState,
    service: &dyn HotkeyService,
) -> Vec<HotkeyDiagnostic> {
    let items = build_hotkey_sync_items(state);
    let live: HashMap<String, HotkeyDiagnostic> = service
        .diagnostics()
        .into_iter()
        .map(|d| (d.id.to_ascii_lowercase(), d))
        .collect();
    let mut seen_enabled = HashSet::new();
    items
        .into_iter()
        .map(|item| {
            if let Some(diag) = live.get(&item.id.to_ascii_lowercase())
                && diag.enabled == item.enabled
                && diag
                    .gesture
                    .eq_ignore_ascii_case(&item.gesture)
            {
                return diag.clone();
            }
            if !item.enabled {
                return HotkeyDiagnostic {
                    id: item.id,
                    title: item.title,
                    command_id: item.command_id,
                    gesture: item.gesture,
                    default_gesture: item.default_gesture,
                    enabled: false,
                    state: "disabled".to_owned(),
                    message: "Disabled by module settings.".to_owned(),
                };
            }
            match parse_hotkey_gesture(&item.gesture, true) {
                Ok(parsed) => {
                    let norm_key = parsed.normalized.to_ascii_lowercase();
                    if !seen_enabled.insert(norm_key) {
                        HotkeyDiagnostic {
                            id: item.id,
                            title: item.title,
                            command_id: item.command_id,
                            gesture: parsed.normalized,
                            default_gesture: item.default_gesture,
                            enabled: true,
                            state: "conflict".to_owned(),
                            message: "Duplicate hotkey gesture.".to_owned(),
                        }
                    } else {
                        HotkeyDiagnostic {
                            id: item.id,
                            title: item.title,
                            command_id: item.command_id,
                            gesture: parsed.normalized,
                            default_gesture: item.default_gesture,
                            enabled: true,
                            state: "pending".to_owned(),
                            message: "Pending registration.".to_owned(),
                        }
                    }
                }
                Err(err) => HotkeyDiagnostic {
                    id: item.id,
                    title: item.title,
                    command_id: item.command_id,
                    gesture: item.gesture,
                    default_gesture: item.default_gesture,
                    enabled: true,
                    state: "failed".to_owned(),
                    message: err,
                },
            }
        })
        .collect()
}

/// Resolves a hotkey binding ID or command ID to its ScreenEase command ID.
pub fn resolve_hotkey_command(id_or_command: &str) -> Option<&'static str> {
    if let Some(def) = hotkey_definition_by_id(id_or_command) {
        return Some(def.command_id);
    }
    hotkey_definition_by_command(id_or_command).map(|def| def.command_id)
}

/// Creates a lazy native OS global hotkey service when supported (spawns no thread until an
/// enabled binding is registered).
pub fn create_platform_hotkey_service() -> Arc<dyn HotkeyService> {
    #[cfg(windows)]
    {
        return Arc::new(crate::platform_windows::WindowsGlobalHotkeyService::new());
    }
    #[cfg(target_os = "macos")]
    {
        return Arc::new(crate::platform_macos::MacGlobalHotkeyService::new());
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        Arc::new(LogicalHotkeyService::new())
    }
}

// =========================================================================
// Tray menu model & runtime adapter
// =========================================================================

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrayMenuItem {
    pub id: String,
    pub label: String,
    pub command_id: Option<String>,
    pub args: Value,
    pub enabled: bool,
    pub checked: bool,
    pub separator_before: bool,
    pub is_default: bool,
}

impl TrayMenuItem {
    fn separator_item(id: &str, label: impl Into<String>, command_id: Option<&str>) -> Self {
        Self {
            id: id.to_owned(),
            label: label.into(),
            command_id: command_id.map(str::to_owned),
            args: json!({}),
            enabled: command_id.is_some(),
            checked: false,
            separator_before: true,
            is_default: false,
        }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "label": self.label,
            "commandId": self.command_id,
            "args": self.args,
            "enabled": self.enabled,
            "checked": self.checked,
            "separatorBefore": self.separator_before,
            "isDefault": self.is_default,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TraySnapshot {
    pub tooltip: String,
    pub summary: String,
    pub effect_enabled: bool,
    pub overlay_enabled: bool,
    pub reminder_phase: String,
    pub items: Vec<TrayMenuItem>,
}

impl TraySnapshot {
    pub fn to_json(&self) -> Value {
        json!({
            "tooltip": self.tooltip,
            "summary": self.summary,
            "effectEnabled": self.effect_enabled,
            "overlayEnabled": self.overlay_enabled,
            "reminderPhase": self.reminder_phase,
            "items": self.items.iter().map(TrayMenuItem::to_json).collect::<Vec<_>>(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrayStatus {
    pub active: bool,
    pub state: String,
    pub message: String,
}

pub trait TrayService: Send + Sync {
    fn sync_menu(&self, snapshot: &TraySnapshot) -> TrayStatus;
    fn status(&self) -> TrayStatus;
    fn clear(&self) {}
}

/// Safe pure-state tray adapter used in tests and hosts that render the tray centrally.
pub struct LogicalTrayService {
    inner: Mutex<(Option<TraySnapshot>, TrayStatus, usize)>,
}

impl Default for LogicalTrayService {
    fn default() -> Self {
        Self {
            inner: Mutex::new((
                None,
                TrayStatus {
                    active: false,
                    state: "idle".to_owned(),
                    message: "Tray menu snapshot is waiting for host integration.".to_owned(),
                },
                0,
            )),
        }
    }
}

impl LogicalTrayService {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn last_snapshot(&self) -> Option<TraySnapshot> {
        self.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .0
            .clone()
    }

    pub fn sync_count(&self) -> usize {
        self.inner.lock().unwrap_or_else(|p| p.into_inner()).2
    }
}

impl TrayService for LogicalTrayService {
    fn sync_menu(&self, snapshot: &TraySnapshot) -> TrayStatus {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        guard.0 = Some(snapshot.clone());
        guard.2 = guard.2.saturating_add(1);
        let status = TrayStatus {
            active: true,
            state: "logical-only".to_owned(),
            message: format!("Synced {} tray item(s).", snapshot.items.len()),
        };
        guard.1 = status.clone();
        status
    }

    fn status(&self) -> TrayStatus {
        self.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .1
            .clone()
    }

    fn clear(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        guard.1 = TrayStatus {
            active: false,
            state: "cleared".to_owned(),
            message: "Tray menu cleared.".to_owned(),
        };
    }
}

/// Builds a deterministic ScreenEase tray menu snapshot from the persisted state.
pub fn build_tray_snapshot(state: &ScreenEaseState, overlay_runtime: &OverlayState) -> TraySnapshot {
    let effect = state.effect();
    let overlay_cfg = state.overlay();
    let reminder_state = state.reminder_state();
    let active_name = state
        .find_profile(&effect.profile_id)
        .map(|p| p.name.as_str())
        .unwrap_or(effect.profile_id.as_str());
    let summary = if effect.enabled {
        format!(
            "{active_name} · {} K · {}%",
            effect.color_temperature_kelvin, effect.brightness_percent
        )
    } else {
        "护眼已关闭".to_owned()
    };
    let tooltip = format!("ScreenEase · {summary}");

    let mut items = vec![
        TrayMenuItem {
            id: "status".to_owned(),
            label: summary.clone(),
            command_id: None,
            args: json!({}),
            enabled: false,
            checked: false,
            separator_before: false,
            is_default: false,
        },
        TrayMenuItem {
            id: "toggle-enabled".to_owned(),
            label: if effect.enabled {
                "关闭护眼".to_owned()
            } else {
                "开启护眼".to_owned()
            },
            command_id: Some("screenease.effect.toggle".to_owned()),
            args: json!({}),
            enabled: true,
            checked: effect.enabled,
            separator_before: true,
            is_default: false,
        },
        TrayMenuItem {
            id: "toggle-overlay".to_owned(),
            label: if overlay_cfg.enabled || overlay_runtime.enabled {
                "关闭柔光遮罩".to_owned()
            } else {
                "开启柔光遮罩".to_owned()
            },
            command_id: Some("screenease.overlay.toggle".to_owned()),
            args: json!({}),
            enabled: true,
            checked: overlay_cfg.enabled || overlay_runtime.enabled,
            separator_before: false,
            is_default: false,
        },
        TrayMenuItem::separator_item(
            "brightness-up",
            "提高亮度 (+5%)",
            Some("screenease.effect.brightness.increase"),
        ),
        TrayMenuItem {
            id: "brightness-down".to_owned(),
            label: "降低亮度 (-5%)".to_owned(),
            command_id: Some("screenease.effect.brightness.decrease".to_owned()),
            args: json!({}),
            enabled: true,
            checked: false,
            separator_before: false,
            is_default: false,
        },
        TrayMenuItem {
            id: "temperature-up".to_owned(),
            label: "提高色温 (+250 K)".to_owned(),
            command_id: Some("screenease.effect.temperature.increase".to_owned()),
            args: json!({}),
            enabled: true,
            checked: false,
            separator_before: false,
            is_default: false,
        },
        TrayMenuItem {
            id: "temperature-down".to_owned(),
            label: "降低色温 (-250 K)".to_owned(),
            command_id: Some("screenease.effect.temperature.decrease".to_owned()),
            args: json!({}),
            enabled: true,
            checked: false,
            separator_before: false,
            is_default: false,
        },
    ];

    let mut profiles = state.profiles.clone();
    profiles.sort_by(|a, b| {
        profile_sort_order(&a.id)
            .cmp(&profile_sort_order(&b.id))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    for (idx, profile) in profiles.iter().enumerate() {
        items.push(TrayMenuItem {
            id: format!("profile:{}", profile.id),
            label: format!(
                "{} ({} K / {}%)",
                profile.name, profile.color_temperature, profile.brightness
            ),
            command_id: Some("screenease.profile.apply".to_owned()),
            args: json!({ "profileId": profile.id }),
            enabled: true,
            checked: effect.enabled && effect.profile_id.eq_ignore_ascii_case(&profile.id),
            separator_before: idx == 0,
            is_default: false,
        });
    }

    match reminder_state.phase.as_str() {
        PHASE_WORK | PHASE_SHORT_BREAK | PHASE_LONG_BREAK => {
            items.push(TrayMenuItem::separator_item(
                "reminder-pause",
                "暂停休息提醒",
                Some("screenease.reminder.pause"),
            ));
            items.push(TrayMenuItem {
                id: "reminder-reset".to_owned(),
                label: "重置休息提醒".to_owned(),
                command_id: Some("screenease.reminder.reset".to_owned()),
                args: json!({}),
                enabled: true,
                checked: false,
                separator_before: false,
                is_default: false,
            });
        }
        PHASE_PAUSED => {
            items.push(TrayMenuItem::separator_item(
                "reminder-resume",
                "继续休息提醒",
                Some("screenease.reminder.resume"),
            ));
            items.push(TrayMenuItem {
                id: "reminder-reset".to_owned(),
                label: "重置休息提醒".to_owned(),
                command_id: Some("screenease.reminder.reset".to_owned()),
                args: json!({}),
                enabled: true,
                checked: false,
                separator_before: false,
                is_default: false,
            });
        }
        _ => {
            items.push(TrayMenuItem::separator_item(
                "reminder-start",
                "开始专注提醒",
                Some("screenease.reminder.start"),
            ));
        }
    }

    items.push(TrayMenuItem {
        id: "open-settings".to_owned(),
        label: "打开 ScreenEase".to_owned(),
        command_id: Some("screenease.profile.open".to_owned()),
        args: json!({}),
        enabled: true,
        checked: false,
        separator_before: true,
        is_default: true,
    });
    items.push(TrayMenuItem {
        id: "display-reset".to_owned(),
        label: "恢复默认伽马".to_owned(),
        command_id: Some("screenease.display.reset".to_owned()),
        args: json!({}),
        enabled: true,
        checked: false,
        separator_before: false,
        is_default: false,
    });

    TraySnapshot {
        tooltip,
        summary,
        effect_enabled: effect.enabled,
        overlay_enabled: overlay_cfg.enabled || overlay_runtime.enabled,
        reminder_phase: reminder_state.phase,
        items,
    }
}

/// Resolves a tray action ID against the current tray snapshot (or well-known static IDs).
pub fn resolve_tray_action(snapshot: &TraySnapshot, action_id: &str) -> Option<(String, Value)> {
    let trimmed = action_id.trim();
    if let Some(item) = snapshot
        .items
        .iter()
        .find(|item| item.enabled && item.id.eq_ignore_ascii_case(trimmed))
        && let Some(cmd) = item.command_id.clone()
    {
        return Some((cmd, item.args.clone()));
    }
    if let Some(profile_id) = trimmed.strip_prefix("profile:") {
        let id = profile_id.trim();
        if !id.is_empty() {
            return Some((
                "screenease.profile.apply".to_owned(),
                json!({ "profileId": id }),
            ));
        }
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "toggle-enabled" => Some(("screenease.effect.toggle".to_owned(), json!({}))),
        "toggle-overlay" => Some(("screenease.overlay.toggle".to_owned(), json!({}))),
        "brightness-up" => Some(("screenease.effect.brightness.increase".to_owned(), json!({}))),
        "brightness-down" => Some(("screenease.effect.brightness.decrease".to_owned(), json!({}))),
        "temperature-up" => Some((
            "screenease.effect.temperature.increase".to_owned(),
            json!({}),
        )),
        "temperature-down" => Some((
            "screenease.effect.temperature.decrease".to_owned(),
            json!({}),
        )),
        "reminder-start" => Some(("screenease.reminder.start".to_owned(), json!({}))),
        "reminder-pause" => Some(("screenease.reminder.pause".to_owned(), json!({}))),
        "reminder-resume" => Some(("screenease.reminder.resume".to_owned(), json!({}))),
        "reminder-reset" => Some(("screenease.reminder.reset".to_owned(), json!({}))),
        "open-settings" => Some(("screenease.profile.open".to_owned(), json!({}))),
        "display-reset" => Some(("screenease.display.reset".to_owned(), json!({}))),
        _ => None,
    }
}

// =========================================================================
// Pure macOS AppKit & Win32 overlay planning helpers (cross-platform tested)
// =========================================================================

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScreenFrame {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MacOverlayWindowSpec {
    pub frame: ScreenFrame,
    pub red: f64,
    pub green: f64,
    pub blue: f64,
    pub alpha: f64,
    pub window_level: isize,
    pub collection_behavior: usize,
    pub ignores_mouse_events: bool,
    pub hides_on_deactivate: bool,
    pub opaque: bool,
    pub has_shadow: bool,
    pub can_hide: bool,
    pub excluded_from_windows_menu: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MacDispatchPolicy {
    DirectMainThread,
    DispatchToMainQueue,
    UnavailableNoAppKit,
    UnavailableNoDisplays,
}

pub fn decide_mac_dispatch_policy(
    is_main_thread: bool,
    appkit_initialized: bool,
    display_count: usize,
) -> MacDispatchPolicy {
    if display_count == 0 {
        return MacDispatchPolicy::UnavailableNoDisplays;
    }
    if !appkit_initialized {
        return MacDispatchPolicy::UnavailableNoAppKit;
    }
    if is_main_thread {
        MacDispatchPolicy::DirectMainThread
    } else {
        MacDispatchPolicy::DispatchToMainQueue
    }
}

pub fn plan_mac_overlay_windows(
    settings: &OverlaySettings,
    screens: &[ScreenFrame],
) -> Vec<MacOverlayWindowSpec> {
    let normalized = settings.normalized();
    if !normalized.enabled || normalized.opacity_percent <= 0 {
        return Vec::new();
    }
    let hex = normalize_color_hex(Some(&normalized.color_hex));
    let (r, g, b) = parse_overlay_rgb(&hex);
    let alpha = overlay_alpha_fraction(normalized.opacity_percent);
    screens
        .iter()
        .copied()
        .filter(|frame| frame.width > 0.0 && frame.height > 0.0 && frame.width.is_finite() && frame.height.is_finite())
        .map(|frame| MacOverlayWindowSpec {
            frame,
            red: f64::from(r) / 255.0,
            green: f64::from(g) / 255.0,
            blue: f64::from(b) / 255.0,
            alpha,
            window_level: MAC_OVERLAY_WINDOW_LEVEL,
            collection_behavior: MAC_OVERLAY_COLLECTION_BEHAVIOR,
            ignores_mouse_events: true,
            hides_on_deactivate: false,
            opaque: false,
            has_shadow: false,
            can_hide: false,
            excluded_from_windows_menu: true,
        })
        .collect()
}

pub const fn win32_overlay_ex_style() -> u32 {
    WIN32_WS_EX_LAYERED
        | WIN32_WS_EX_TRANSPARENT
        | WIN32_WS_EX_TOOLWINDOW
        | WIN32_WS_EX_TOPMOST
        | WIN32_WS_EX_NOACTIVATE
}

/// Created without `WS_VISIBLE` so `SetLayeredWindowAttributes` runs before first reveal.
pub const fn win32_overlay_create_style() -> u32 {
    WIN32_WS_POPUP
}

pub const fn should_handle_display_message(msg: u32, w_param: usize) -> bool {
    msg == WIN32_WM_DISPLAYCHANGE
        || (msg == WIN32_WM_POWERBROADCAST
            && (w_param == WIN32_PBT_APMRESUMEAUTOMATIC
                || w_param == WIN32_PBT_APMRESUMESUSPEND))
}

pub const fn is_session_ending_message(msg: u32, w_param: usize) -> bool {
    msg == WIN32_WM_ENDSESSION && w_param != 0
}

pub const fn is_valid_overlay_rect(width: i32, height: i32) -> bool {
    width > 0 && height > 0
}

pub const fn is_reminder_phase_running(phase: &str) -> bool {
    matches!(phase.as_bytes(), b"work" | b"short-break" | b"long-break")
}
