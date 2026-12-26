//! Shared keyboard shortcut gesture parser and macOS Carbon / CoreGraphics keycode mapping.
//!
//! Direct port of `src/MyPowerTools.Platform.Abstractions/KeyboardShortcuts.cs`,
//! `src/MyPowerTools.Platform.Mac/MacKeyCodes.cs`, and
//! `src/MyPowerTools.Platform.Mac/MacHotkeyGesture.cs`.
//!
//! Modifier mapping stays literal so a rebound gesture means on macOS exactly what it says:
//! - `Ctrl` / `Control` -> Control key
//! - `Alt` -> Option key
//! - `Shift` -> Shift key
//! - `Win` / `Windows` / `Meta` / `Cmd` / `Command` -> Command key

use crate::error::MacError;

// Shared modifier bitmask matching legacy `KeyboardShortcutGesture`.
pub const MOD_ALT: u32 = 0x0001;
pub const MOD_CONTROL: u32 = 0x0002;
pub const MOD_SHIFT: u32 = 0x0004;
pub const MOD_WIN: u32 = 0x0008;

// Carbon modifier masks from `<Carbon/HIToolbox/Events.h>`, used by `RegisterEventHotKey`.
pub const CARBON_CMD_KEY_MASK: u32 = 0x0100;
pub const CARBON_SHIFT_KEY_MASK: u32 = 0x0200;
pub const CARBON_OPTION_KEY_MASK: u32 = 0x0800;
pub const CARBON_CONTROL_KEY_MASK: u32 = 0x1000;

// `CGEventFlags` from `<CoreGraphics/CGEventTypes.h>`, used when synthesizing key events.
pub const CG_FLAG_SHIFT: u64 = 0x0002_0000;
pub const CG_FLAG_CONTROL: u64 = 0x0004_0000;
pub const CG_FLAG_OPTION: u64 = 0x0008_0000;
pub const CG_FLAG_COMMAND: u64 = 0x0010_0000;

// Virtual key codes for modifier keys themselves (`kVK_Command`, etc.).
pub const KVK_COMMAND: u16 = 0x37;
pub const KVK_SHIFT: u16 = 0x38;
pub const KVK_OPTION: u16 = 0x3A;
pub const KVK_CONTROL: u16 = 0x3B;

/// Parsed, normalized keyboard shortcut using Windows-compatible virtual key codes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyboardShortcutGesture {
    pub modifiers: u32,
    pub virtual_key: u32,
    pub normalized: String,
}

impl KeyboardShortcutGesture {
    /// Parses a gesture string without requiring a modifier key (for shortcut synthesis).
    pub fn parse(gesture: &str) -> Result<Self, MacError> {
        Self::parse_with_policy(gesture, false)
    }

    /// Parses a gesture string, optionally requiring at least one modifier (for global hotkeys).
    pub fn parse_with_policy(gesture: &str, require_modifier: bool) -> Result<Self, MacError> {
        if gesture.trim().is_empty() {
            return Err(MacError::Validation(
                "Keyboard shortcut is required.".to_owned(),
            ));
        }

        let tokens: Vec<&str> = gesture
            .split('+')
            .map(str::trim)
            .filter(|token| !token.is_empty())
            .collect();

        if tokens.is_empty() {
            return Err(MacError::Validation(
                "Keyboard shortcut is required.".to_owned(),
            ));
        }

        let mut modifiers = 0u32;
        let mut key_token: Option<&str> = None;

        for token in tokens {
            if let Some(mod_flag) = normalize_modifier(token) {
                modifiers |= mod_flag;
                continue;
            }
            if key_token.is_some() {
                return Err(MacError::Validation(format!(
                    "Keyboard shortcut '{gesture}' contains more than one key."
                )));
            }
            key_token = Some(token);
        }

        if require_modifier && modifiers == 0 {
            return Err(MacError::Validation(
                "Hotkey gesture must include at least one modifier.".to_owned(),
            ));
        }

        let Some(key_token) = key_token else {
            return Err(MacError::Validation(
                "Keyboard shortcut must include a key.".to_owned(),
            ));
        };

        let Some((virtual_key, normalized_key)) = parse_key(key_token) else {
            return Err(MacError::Validation(format!(
                "Keyboard shortcut key '{key_token}' is unsupported."
            )));
        };

        Ok(Self {
            modifiers,
            virtual_key,
            normalized: normalize_gesture(modifiers, &normalized_key),
        })
    }
}

/// Gesture resolved into Carbon modifier flags and macOS ANSI virtual key code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MacHotkeyGesture {
    pub carbon_modifiers: u32,
    pub mac_key_code: u16,
    pub normalized: String,
}

impl MacHotkeyGesture {
    /// Parses a global hotkey gesture (requires at least one modifier and a macOS key code).
    pub fn parse(gesture: &str) -> Result<Self, MacError> {
        let parsed = KeyboardShortcutGesture::parse_with_policy(gesture, true)?;
        let mac_key_code = try_map_key(parsed.virtual_key).ok_or_else(|| {
            MacError::Validation(format!(
                "Hotkey gesture '{}' has no macOS virtual key code.",
                parsed.normalized
            ))
        })?;
        Ok(Self {
            carbon_modifiers: to_carbon_modifiers(parsed.modifiers),
            mac_key_code,
            normalized: parsed.normalized,
        })
    }
}

/// Formats modifiers and canonical key name in canonical order `Ctrl+Alt+Shift+Win+<Key>`.
pub fn normalize_gesture(modifiers: u32, key: &str) -> String {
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

/// Converts shared modifier flags into Carbon `RegisterEventHotKey` modifier masks.
pub fn to_carbon_modifiers(modifiers: u32) -> u32 {
    let mut carbon = 0u32;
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

/// Returns `(mac_key_code, cg_event_flag)` pairs in press order.
/// Releasing modifiers walks the returned slice in reverse.
pub fn modifier_sequence(modifiers: u32) -> Vec<(u16, u64)> {
    let mut sequence = Vec::with_capacity(4);
    if (modifiers & MOD_CONTROL) != 0 {
        sequence.push((KVK_CONTROL, CG_FLAG_CONTROL));
    }
    if (modifiers & MOD_ALT) != 0 {
        sequence.push((KVK_OPTION, CG_FLAG_OPTION));
    }
    if (modifiers & MOD_SHIFT) != 0 {
        sequence.push((KVK_SHIFT, CG_FLAG_SHIFT));
    }
    if (modifiers & MOD_WIN) != 0 {
        sequence.push((KVK_COMMAND, CG_FLAG_COMMAND));
    }
    sequence
}

/// Maps a shared Windows virtual key code to the macOS ANSI virtual key code (`kVK_*`).
pub fn try_map_key(virtual_key: u32) -> Option<u16> {
    let code = match virtual_key {
        // Letters (kVK_ANSI_A ... kVK_ANSI_Z); ANSI layout order is not alphabetical.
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

        // Digits (kVK_ANSI_0 ... kVK_ANSI_9).
        0x30 => 0x1D, // 0
        0x31 => 0x12, // 1
        0x32 => 0x13, // 2
        0x33 => 0x14, // 3
        0x34 => 0x15, // 4
        0x35 => 0x17, // 5
        0x36 => 0x16, // 6
        0x37 => 0x1A, // 7
        0x38 => 0x1C, // 8
        0x39 => 0x19, // 9

        // Function keys. macOS defines kVK_F1 through kVK_F20 only.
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

        // Named keys accepted by KeyboardShortcutGesture.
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

        // Punctuation keyed by Windows OEM virtual key codes.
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

fn normalize_modifier(token: &str) -> Option<u32> {
    let trimmed = token.trim();
    if trimmed.eq_ignore_ascii_case("ctrl") || trimmed.eq_ignore_ascii_case("control") {
        Some(MOD_CONTROL)
    } else if trimmed.eq_ignore_ascii_case("alt") {
        Some(MOD_ALT)
    } else if trimmed.eq_ignore_ascii_case("shift") {
        Some(MOD_SHIFT)
    } else if trimmed.eq_ignore_ascii_case("win")
        || trimmed.eq_ignore_ascii_case("windows")
        || trimmed.eq_ignore_ascii_case("meta")
        || trimmed.eq_ignore_ascii_case("cmd")
        || trimmed.eq_ignore_ascii_case("command")
    {
        Some(MOD_WIN)
    } else {
        None
    }
}

const NAMED_KEYS: &[(&str, u32)] = &[
    ("Space", 0x20),
    ("Tab", 0x09),
    ("Enter", 0x0D),
    ("Escape", 0x1B),
    ("Backspace", 0x08),
    ("Delete", 0x2E),
    ("Insert", 0x2D),
    ("Home", 0x24),
    ("End", 0x23),
    ("PageUp", 0x21),
    ("PageDown", 0x22),
    ("Left", 0x25),
    ("Up", 0x26),
    ("Right", 0x27),
    ("Down", 0x28),
    ("OemComma", 0xBC),
    ("OemPeriod", 0xBE),
    ("OemMinus", 0xBD),
    ("OemPlus", 0xBB),
    ("OemOpenBrackets", 0xDB),
    ("OemCloseBrackets", 0xDD),
    ("OemSemicolon", 0xBA),
    ("OemQuotes", 0xDE),
    ("OemQuestion", 0xBF),
    ("OemPipe", 0xDC),
    ("OemTilde", 0xC0),
];

fn parse_key(token: &str) -> Option<(u32, String)> {
    let trimmed = token.trim();
    if trimmed.len() == 1 {
        let ch = trimmed.as_bytes()[0].to_ascii_uppercase();
        if ch.is_ascii_uppercase() || ch.is_ascii_digit() {
            return Some((u32::from(ch), (ch as char).to_string()));
        }
    }

    if (2..=3).contains(&trimmed.len())
        && (trimmed.starts_with('F') || trimmed.starts_with('f'))
        && trimmed[1..].bytes().all(|b| b.is_ascii_digit())
        && let Ok(num) = trimmed[1..].parse::<u32>()
        && (1..=24).contains(&num)
    {
        return Some((0x70 + num - 1, format!("F{num}")));
    }

    if trimmed.eq_ignore_ascii_case("esc") {
        return Some((0x1B, "Escape".to_owned()));
    }
    if trimmed.eq_ignore_ascii_case("return") {
        return Some((0x0D, "Enter".to_owned()));
    }
    if trimmed.eq_ignore_ascii_case("del") {
        return Some((0x2E, "Delete".to_owned()));
    }
    if trimmed.eq_ignore_ascii_case("ins") {
        return Some((0x2D, "Insert".to_owned()));
    }
    if trimmed.eq_ignore_ascii_case("pgup") {
        return Some((0x21, "PageUp".to_owned()));
    }
    if trimmed.eq_ignore_ascii_case("pgdn") {
        return Some((0x22, "PageDown".to_owned()));
    }

    NAMED_KEYS
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(trimmed))
        .map(|(canonical, vk)| (*vk, (*canonical).to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_normalizes_modifiers_and_aliases() {
        let parsed = MacHotkeyGesture::parse("cmd + shift + control + alt + return").unwrap();
        assert_eq!(parsed.normalized, "Ctrl+Alt+Shift+Win+Enter");
        assert_eq!(
            parsed.carbon_modifiers,
            CARBON_CONTROL_KEY_MASK
                | CARBON_OPTION_KEY_MASK
                | CARBON_SHIFT_KEY_MASK
                | CARBON_CMD_KEY_MASK
        );
        assert_eq!(parsed.mac_key_code, 0x24);

        let f18 = MacHotkeyGesture::parse("Ctrl+Alt+F18").unwrap();
        assert_eq!(f18.mac_key_code, 0x4F);
        assert_eq!(f18.normalized, "Ctrl+Alt+F18");
    }

    #[test]
    fn modifier_policy_and_unmapped_function_keys() {
        assert!(KeyboardShortcutGesture::parse("space").is_ok());
        assert_eq!(
            MacHotkeyGesture::parse("space").unwrap_err().state_code(),
            "validation-failed"
        );
        assert!(KeyboardShortcutGesture::parse("Ctrl+F21").is_ok());
        let err = MacHotkeyGesture::parse("Ctrl+F21").unwrap_err();
        assert_eq!(err.state_code(), "validation-failed");
        assert!(err.to_string().contains("no macOS virtual key code"));
        assert!(KeyboardShortcutGesture::parse("Ctrl+A+B").is_err());
        assert!(KeyboardShortcutGesture::parse("Ctrl+Alt").is_err());
        assert!(KeyboardShortcutGesture::parse("   ").is_err());
        assert!(KeyboardShortcutGesture::parse("Ctrl+UnknownKey").is_err());
    }

    #[test]
    fn alias_keys_and_modifier_sequence_order() {
        assert_eq!(
            KeyboardShortcutGesture::parse("esc").unwrap().normalized,
            "Escape"
        );
        assert_eq!(
            KeyboardShortcutGesture::parse("del").unwrap().normalized,
            "Delete"
        );
        assert_eq!(
            KeyboardShortcutGesture::parse("ins").unwrap().normalized,
            "Insert"
        );
        assert_eq!(
            KeyboardShortcutGesture::parse("pgup").unwrap().normalized,
            "PageUp"
        );
        assert_eq!(
            KeyboardShortcutGesture::parse("pgdn").unwrap().normalized,
            "PageDown"
        );
        assert_eq!(
            modifier_sequence(MOD_WIN | MOD_SHIFT | MOD_ALT | MOD_CONTROL),
            vec![
                (KVK_CONTROL, CG_FLAG_CONTROL),
                (KVK_OPTION, CG_FLAG_OPTION),
                (KVK_SHIFT, CG_FLAG_SHIFT),
                (KVK_COMMAND, CG_FLAG_COMMAND),
            ]
        );
    }

    #[test]
    fn maps_every_letter_digit_f1_to_f20_named_and_oem_key() {
        for vk in 0x41u32..=0x5A {
            assert!(try_map_key(vk).is_some(), "missing letter vk 0x{vk:02X}");
        }
        for vk in 0x30u32..=0x39 {
            assert!(try_map_key(vk).is_some(), "missing digit vk 0x{vk:02X}");
        }
        for vk in 0x70u32..=0x83 {
            assert!(try_map_key(vk).is_some(), "missing F-key vk 0x{vk:02X}");
        }
        assert!(try_map_key(0x84).is_none()); // F21 unsupported on macOS
        for &(_, vk) in NAMED_KEYS {
            assert!(try_map_key(vk).is_some(), "missing named vk 0x{vk:02X}");
        }
        // Spot-check non-alphabetical ANSI mappings.
        assert_eq!(try_map_key(0x41), Some(0x00)); // A
        assert_eq!(try_map_key(0x5A), Some(0x06)); // Z
        assert_eq!(try_map_key(0x30), Some(0x1D)); // 0
        assert_eq!(try_map_key(0x2E), Some(0x75)); // ForwardDelete
        assert_eq!(try_map_key(0x08), Some(0x33)); // Backspace
    }
}
