//! Keyboard shortcut parsing, normalization, and native foreground injection.
//!
//! Parity with `MyPowerTools.Platform.Abstractions.KeyboardShortcutGesture`,
//! `WindowsKeyboardShortcutService`, and `MacKeyboardShortcutService` + `MacKeyCodes`.

use anyhow::Result;
use tokio_util::sync::CancellationToken;

pub const MOD_ALT: u32 = 0x0001;
pub const MOD_CONTROL: u32 = 0x0002;
pub const MOD_SHIFT: u32 = 0x0004;
pub const MOD_WIN: u32 = 0x0008;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyboardShortcutGesture {
    pub modifiers: u32,
    pub virtual_key: u32,
    pub normalized: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShortcutResult {
    pub success: bool,
    pub state: String,
    pub message: String,
}

pub trait ShortcutSender: Send + Sync {
    fn is_available(&self) -> bool;
    fn send(&self, gesture: &str, cancel: &CancellationToken) -> Result<ShortcutResult>;
}

pub struct PlatformShortcutSender;

impl ShortcutSender for PlatformShortcutSender {
    fn is_available(&self) -> bool {
        cfg!(any(windows, target_os = "macos"))
    }

    fn send(&self, gesture: &str, cancel: &CancellationToken) -> Result<ShortcutResult> {
        if cancel.is_cancelled() {
            return Ok(ShortcutResult {
                success: false,
                state: "cancelled".to_string(),
                message: "Shortcut injection cancelled.".to_string(),
            });
        }
        send_platform(gesture)
    }
}

impl KeyboardShortcutGesture {
    pub fn parse(gesture: &str, require_modifier: bool) -> std::result::Result<Self, String> {
        let trimmed = gesture.trim();
        if trimmed.is_empty() {
            return Err("Keyboard shortcut is required.".to_string());
        }

        let tokens: Vec<&str> = trimmed
            .split('+')
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .collect();
        if tokens.is_empty() {
            return Err("Keyboard shortcut is required.".to_string());
        }

        let mut modifiers = 0u32;
        let mut key_token: Option<&str> = None;
        for token in tokens {
            if let Some(m) = normalize_modifier(token) {
                modifiers |= m;
                continue;
            }
            if key_token.is_some() {
                return Err(format!(
                    "Keyboard shortcut '{trimmed}' contains more than one key."
                ));
            }
            key_token = Some(token);
        }

        if require_modifier && modifiers == 0 {
            return Err("Hotkey gesture must include at least one modifier.".to_string());
        }

        let key = key_token
            .ok_or_else(|| "Keyboard shortcut must include a key.".to_string())?;
        let (virtual_key, normalized_key) = parse_key(key)
            .ok_or_else(|| format!("Keyboard shortcut key '{key}' is unsupported."))?;

        Ok(Self {
            modifiers,
            virtual_key,
            normalized: normalize_gesture(modifiers, &normalized_key),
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
    let token = token.trim();
    if token.len() == 1 {
        let ch = token.chars().next()?.to_ascii_uppercase();
        if ch.is_ascii_uppercase() || ch.is_ascii_digit() {
            return Some((u32::from(ch), ch.to_string()));
        }
    }

    if (token.len() == 2 || token.len() == 3)
        && (token.starts_with('F') || token.starts_with('f'))
        && let Ok(num) = token[1..].parse::<u32>()
        && (1..=24).contains(&num)
    {
        return Some((0x70 + num - 1, format!("F{num}")));
    }

    const NAMED: &[(&str, u32, &str)] = &[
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

    NAMED
        .iter()
        .find(|(name, _, _)| name.eq_ignore_ascii_case(token))
        .map(|(_, vk, norm)| (*vk, (*norm).to_string()))
}

pub fn normalize_gesture(modifiers: u32, key: &str) -> String {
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

#[cfg(windows)]
fn send_platform(gesture: &str) -> Result<ShortcutResult> {
    let parsed = match KeyboardShortcutGesture::parse(gesture, false) {
        Ok(g) => g,
        Err(msg) => {
            return Ok(ShortcutResult {
                success: false,
                state: "validation-failed".to_string(),
                message: msg,
            });
        }
    };

    const INPUT_KEYBOARD: u32 = 1;
    const KEYEVENTF_EXTENDEDKEY: u32 = 0x0001;
    const KEYEVENTF_KEYUP: u32 = 0x0002;
    const VK_CONTROL: u16 = 0x11;
    const VK_MENU: u16 = 0x12;
    const VK_SHIFT: u16 = 0x10;
    const VK_LWIN: u16 = 0x5B;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct MouseInput {
        dx: i32,
        dy: i32,
        mouse_data: u32,
        dw_flags: u32,
        time: u32,
        dw_extra_info: usize,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct KeybdInput {
        w_vk: u16,
        w_scan: u16,
        dw_flags: u32,
        time: u32,
        dw_extra_info: usize,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct HardwareInput {
        u_msg: u32,
        w_param_l: u16,
        w_param_h: u16,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    union InputUnion {
        ki: KeybdInput,
        mi: MouseInput,
        hi: HardwareInput,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Input {
        kind: u32,
        u: InputUnion,
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn SendInput(c_inputs: u32, p_inputs: *const Input, cb_size: i32) -> u32;
        fn MapVirtualKeyW(u_code: u32, u_map_type: u32) -> u32;
    }

    let make_input = |vk: u16, key_up: bool| -> Input {
        let mut flags = if key_up { KEYEVENTF_KEYUP } else { 0 };
        if matches!(vk, 0x21..=0x28 | 0x2D | 0x2E) {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }
        // SAFETY: MapVirtualKeyW is a pure Win32 lookup function.
        let scan = unsafe { MapVirtualKeyW(u32::from(vk), 0) } as u16;
        Input {
            kind: INPUT_KEYBOARD,
            u: InputUnion {
                ki: KeybdInput {
                    w_vk: vk,
                    w_scan: scan,
                    dw_flags: flags,
                    time: 0,
                    dw_extra_info: 0,
                },
            },
        }
    };

    let mut inputs = Vec::with_capacity(10);
    if (parsed.modifiers & MOD_CONTROL) != 0 {
        inputs.push(make_input(VK_CONTROL, false));
    }
    if (parsed.modifiers & MOD_ALT) != 0 {
        inputs.push(make_input(VK_MENU, false));
    }
    if (parsed.modifiers & MOD_SHIFT) != 0 {
        inputs.push(make_input(VK_SHIFT, false));
    }
    if (parsed.modifiers & MOD_WIN) != 0 {
        inputs.push(make_input(VK_LWIN, false));
    }
    inputs.push(make_input(parsed.virtual_key as u16, false));
    inputs.push(make_input(parsed.virtual_key as u16, true));
    if (parsed.modifiers & MOD_WIN) != 0 {
        inputs.push(make_input(VK_LWIN, true));
    }
    if (parsed.modifiers & MOD_SHIFT) != 0 {
        inputs.push(make_input(VK_SHIFT, true));
    }
    if (parsed.modifiers & MOD_ALT) != 0 {
        inputs.push(make_input(VK_MENU, true));
    }
    if (parsed.modifiers & MOD_CONTROL) != 0 {
        inputs.push(make_input(VK_CONTROL, true));
    }

    // SAFETY: `inputs` points to a contiguous slice of valid INPUT structs matching `cb_size`.
    let inserted = unsafe {
        SendInput(
            inputs.len() as u32,
            inputs.as_ptr(),
            std::mem::size_of::<Input>() as i32,
        )
    };
    if inserted as usize != inputs.len() {
        let err = std::io::Error::last_os_error();
        return Ok(ShortcutResult {
            success: false,
            state: "failed".to_string(),
            message: format!(
                "SendInput inserted {inserted} of {} shortcut events: {err}",
                inputs.len()
            ),
        });
    }

    Ok(ShortcutResult {
        success: true,
        state: "sent".to_string(),
        message: format!("Sent shortcut '{}'.", parsed.normalized),
    })
}

#[cfg(target_os = "macos")]
fn mac_key_code(virtual_key: u32) -> Option<u16> {
    match virtual_key {
        0x41 => Some(0x00), // A
        0x42 => Some(0x0B), // B
        0x43 => Some(0x08), // C
        0x44 => Some(0x02), // D
        0x45 => Some(0x0E), // E
        0x46 => Some(0x03), // F
        0x47 => Some(0x05), // G
        0x48 => Some(0x04), // H
        0x49 => Some(0x22), // I
        0x4A => Some(0x26), // J
        0x4B => Some(0x28), // K
        0x4C => Some(0x25), // L
        0x4D => Some(0x2E), // M
        0x4E => Some(0x2D), // N
        0x4F => Some(0x1F), // O
        0x50 => Some(0x23), // P
        0x51 => Some(0x0C), // Q
        0x52 => Some(0x0F), // R
        0x53 => Some(0x01), // S
        0x54 => Some(0x11), // T
        0x55 => Some(0x20), // U
        0x56 => Some(0x09), // V
        0x57 => Some(0x0D), // W
        0x58 => Some(0x07), // X
        0x59 => Some(0x10), // Y
        0x5A => Some(0x06), // Z
        0x30 => Some(0x1D),
        0x31 => Some(0x12),
        0x32 => Some(0x13),
        0x33 => Some(0x14),
        0x34 => Some(0x15),
        0x35 => Some(0x17),
        0x36 => Some(0x16),
        0x37 => Some(0x1A),
        0x38 => Some(0x1C),
        0x39 => Some(0x19),
        0x70 => Some(0x7A), // F1
        0x71 => Some(0x78), // F2
        0x72 => Some(0x63), // F3
        0x73 => Some(0x76), // F4
        0x74 => Some(0x60), // F5
        0x75 => Some(0x61), // F6
        0x76 => Some(0x62), // F7
        0x77 => Some(0x64), // F8
        0x78 => Some(0x65), // F9
        0x79 => Some(0x6D), // F10
        0x7A => Some(0x67), // F11
        0x7B => Some(0x6F), // F12
        0x7C => Some(0x69), // F13
        0x7D => Some(0x6B), // F14
        0x7E => Some(0x71), // F15
        0x7F => Some(0x6A), // F16
        0x80 => Some(0x40), // F17
        0x81 => Some(0x4F), // F18
        0x82 => Some(0x50), // F19
        0x83 => Some(0x5A), // F20
        0x20 => Some(0x31), // Space
        0x09 => Some(0x30), // Tab
        0x0D => Some(0x24), // Enter
        0x1B => Some(0x35), // Escape
        0x08 => Some(0x33), // Backspace
        0x2E => Some(0x75), // ForwardDelete
        0x2D => Some(0x72), // Insert / Help
        0x24 => Some(0x73), // Home
        0x23 => Some(0x77), // End
        0x21 => Some(0x74), // PageUp
        0x22 => Some(0x79), // PageDown
        0x25 => Some(0x7B), // Left
        0x26 => Some(0x7E), // Up
        0x27 => Some(0x7C), // Right
        0x28 => Some(0x7D), // Down
        0xBA => Some(0x29), // ;
        0xBB => Some(0x18), // =
        0xBC => Some(0x2B), // ,
        0xBD => Some(0x1B), // -
        0xBE => Some(0x2F), // .
        0xBF => Some(0x2C), // /
        0xC0 => Some(0x32), // `
        0xDB => Some(0x21), // [
        0xDC => Some(0x2A), // \
        0xDD => Some(0x1E), // ]
        0xDE => Some(0x27), // '
        _ => None,
    }
}

#[cfg(target_os = "macos")]
fn send_platform(gesture: &str) -> Result<ShortcutResult> {
    use std::ffi::c_void;

    const PERMISSION_HINT: &str = "需要在 系统设置 › 隐私与安全性 › 辅助功能 中授权 MyPowerTools。";
    const EVENT_SOURCE_STATE_PRIVATE: i32 = -1;
    const HID_EVENT_TAP: u32 = 0;
    const FLAG_SHIFT: u64 = 0x0002_0000;
    const FLAG_CONTROL: u64 = 0x0004_0000;
    const FLAG_OPTION: u64 = 0x0008_0000;
    const FLAG_COMMAND: u64 = 0x0010_0000;
    const KEY_COMMAND: u16 = 0x37;
    const KEY_SHIFT: u16 = 0x38;
    const KEY_OPTION: u16 = 0x3A;
    const KEY_CONTROL: u16 = 0x3B;

    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        fn AXIsProcessTrusted() -> bool;
        fn CGEventSourceCreate(state_id: i32) -> *mut c_void;
        fn CGEventCreateKeyboardEvent(
            source: *mut c_void,
            virtual_key: u16,
            key_down: bool,
        ) -> *mut c_void;
        fn CGEventSetFlags(event: *mut c_void, flags: u64);
        fn CGEventPost(tap: u32, event: *mut c_void);
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFRelease(value: *mut c_void);
    }

    let parsed = match KeyboardShortcutGesture::parse(gesture, false) {
        Ok(g) => g,
        Err(msg) => {
            return Ok(ShortcutResult {
                success: false,
                state: "validation-failed".to_string(),
                message: msg,
            });
        }
    };

    let Some(key_code) = mac_key_code(parsed.virtual_key) else {
        return Ok(ShortcutResult {
            success: false,
            state: "validation-failed".to_string(),
            message: format!(
                "Keyboard shortcut '{}' has no macOS virtual key code.",
                parsed.normalized
            ),
        });
    };

    // SAFETY: AXIsProcessTrusted takes no arguments and does not prompt.
    if !unsafe { AXIsProcessTrusted() } {
        return Ok(ShortcutResult {
            success: false,
            state: "permission-required".to_string(),
            message: format!(
                "macOS 拒绝合成按键事件，无法发送 '{}'：{PERMISSION_HINT}",
                parsed.normalized
            ),
        });
    }

    let mut modifiers = Vec::with_capacity(4);
    if (parsed.modifiers & MOD_CONTROL) != 0 {
        modifiers.push((KEY_CONTROL, FLAG_CONTROL));
    }
    if (parsed.modifiers & MOD_ALT) != 0 {
        modifiers.push((KEY_OPTION, FLAG_OPTION));
    }
    if (parsed.modifiers & MOD_SHIFT) != 0 {
        modifiers.push((KEY_SHIFT, FLAG_SHIFT));
    }
    if (parsed.modifiers & MOD_WIN) != 0 {
        modifiers.push((KEY_COMMAND, FLAG_COMMAND));
    }

    let post = |source: *mut c_void, code: u16, down: bool, flags: u64| -> bool {
        // SAFETY: source is either null or a valid CGEventSourceRef; created event is released.
        unsafe {
            let ev = CGEventCreateKeyboardEvent(source, code, down);
            if ev.is_null() {
                return false;
            }
            CGEventSetFlags(ev, flags);
            CGEventPost(HID_EVENT_TAP, ev);
            CFRelease(ev);
            true
        }
    };

    let creation_failed = || ShortcutResult {
        success: false,
        state: "failed".to_string(),
        message: format!(
            "CGEventCreateKeyboardEvent returned null while sending '{}'.",
            parsed.normalized
        ),
    };

    // SAFETY: balanced CFRelease in all paths when source is non-null.
    let source = unsafe { CGEventSourceCreate(EVENT_SOURCE_STATE_PRIVATE) };
    let mut flags = 0u64;
    let mut ok = true;
    for &(code, flag) in &modifiers {
        flags |= flag;
        if !post(source, code, true, flags) {
            ok = false;
            break;
        }
    }
    if ok && (!post(source, key_code, true, flags) || !post(source, key_code, false, flags)) {
        ok = false;
    }
    if ok {
        for &(code, flag) in modifiers.iter().rev() {
            flags &= !flag;
            if !post(source, code, false, flags) {
                ok = false;
                break;
            }
        }
    }
    if !source.is_null() {
        unsafe { CFRelease(source) };
    }

    if !ok {
        return Ok(creation_failed());
    }

    Ok(ShortcutResult {
        success: true,
        state: "sent".to_string(),
        message: format!("Sent shortcut '{}'.", parsed.normalized),
    })
}

#[cfg(not(any(windows, target_os = "macos")))]
fn send_platform(_gesture: &str) -> Result<ShortcutResult> {
    Ok(ShortcutResult {
        success: false,
        state: "unavailable".to_string(),
        message: "The keyboard shortcut capability is unavailable on this platform.".to_string(),
    })
}
