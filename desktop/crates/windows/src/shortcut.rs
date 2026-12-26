//! Foreground keyboard shortcut synthesis via Win32 `SendInput`.
//!
//! Direct parity with `src/MyPowerTools.Platform.Windows/WindowsKeyboardShortcutService.cs`.

use crate::error::PlatformError;
use crate::hotkey::{HotkeyGesture, MOD_ALT, MOD_CONTROL, MOD_SHIFT, MOD_WIN};

#[cfg_attr(not(windows), allow(dead_code))]
const VK_SHIFT: u16 = 0x10;
#[cfg_attr(not(windows), allow(dead_code))]
const VK_CONTROL: u16 = 0x11;
#[cfg_attr(not(windows), allow(dead_code))]
const VK_MENU: u16 = 0x12;
#[cfg_attr(not(windows), allow(dead_code))]
const VK_LWIN: u16 = 0x5B;

/// Pure description of one synthesized keyboard event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyEventSpec {
    pub virtual_key: u16,
    pub key_up: bool,
    pub extended: bool,
}

/// Returns `true` when Win32 requires `KEYEVENTF_EXTENDEDKEY` for `virtual_key`.
pub fn is_extended_key(virtual_key: u32) -> bool {
    matches!(virtual_key, 0x21..=0x28 | 0x2D | 0x2E)
}

/// Builds the ordered key-down / key-up sequence matching `WindowsKeyboardShortcutService.BuildInputs`.
pub fn build_shortcut_events(gesture: &HotkeyGesture) -> Vec<KeyEventSpec> {
    let mut events = Vec::with_capacity(10);
    let mods = [
        (MOD_CONTROL, VK_CONTROL),
        (MOD_ALT, VK_MENU),
        (MOD_SHIFT, VK_SHIFT),
        (MOD_WIN, VK_LWIN),
    ];

    for (flag, vk) in mods {
        if (gesture.modifiers & flag) != 0 {
            events.push(KeyEventSpec {
                virtual_key: vk,
                key_up: false,
                extended: false,
            });
        }
    }

    let key_vk = gesture.virtual_key as u16;
    let ext = is_extended_key(gesture.virtual_key);
    events.push(KeyEventSpec {
        virtual_key: key_vk,
        key_up: false,
        extended: ext,
    });
    events.push(KeyEventSpec {
        virtual_key: key_vk,
        key_up: true,
        extended: ext,
    });

    for (flag, vk) in mods.into_iter().rev() {
        if (gesture.modifiers & flag) != 0 {
            events.push(KeyEventSpec {
                virtual_key: vk,
                key_up: true,
                extended: false,
            });
        }
    }

    events
}

/// Sends a keyboard shortcut to the current foreground window via `SendInput`.
///
/// Returns the normalized gesture string on success.
#[cfg(windows)]
pub fn send_shortcut(gesture: &str) -> Result<String, PlatformError> {
    use std::mem::size_of;
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP,
        MapVirtualKeyW, SendInput,
    };

    let parsed = HotkeyGesture::parse_with_options(gesture, false)?;
    let specs = build_shortcut_events(&parsed);
    let inputs: Vec<INPUT> = specs
        .into_iter()
        .map(|spec| {
            let mut flags = if spec.key_up { KEYEVENTF_KEYUP } else { 0 };
            if spec.extended {
                flags |= KEYEVENTF_EXTENDEDKEY;
            }
            let scan_code = unsafe { MapVirtualKeyW(u32::from(spec.virtual_key), 0) as u16 };
            INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: spec.virtual_key,
                        wScan: scan_code,
                        dwFlags: flags,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            }
        })
        .collect();

    let inserted = unsafe {
        SendInput(
            inputs.len() as u32,
            inputs.as_ptr(),
            size_of::<INPUT>() as i32,
        )
    };
    if inserted != inputs.len() as u32 {
        return Err(PlatformError::os("SendInput", unsafe { GetLastError() }));
    }
    Ok(parsed.normalized)
}

/// Non-Windows stub returning [`PlatformError::Unsupported`].
#[cfg(not(windows))]
pub fn send_shortcut(gesture: &str) -> Result<String, PlatformError> {
    let _ = HotkeyGesture::parse_with_options(gesture, false)?;
    Err(PlatformError::Unsupported(
        "Windows SendInput shortcut injection requires Windows.",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_shortcut_events_orders_modifiers_and_flags_extended_keys() {
        let g = HotkeyGesture::parse_with_options("Ctrl+Shift+Delete", false).expect("parses");
        let events = build_shortcut_events(&g);
        assert_eq!(
            events,
            vec![
                KeyEventSpec { virtual_key: VK_CONTROL, key_up: false, extended: false },
                KeyEventSpec { virtual_key: VK_SHIFT, key_up: false, extended: false },
                KeyEventSpec { virtual_key: 0x2E, key_up: false, extended: true },
                KeyEventSpec { virtual_key: 0x2E, key_up: true, extended: true },
                KeyEventSpec { virtual_key: VK_SHIFT, key_up: true, extended: false },
                KeyEventSpec { virtual_key: VK_CONTROL, key_up: true, extended: false },
            ]
        );
    }
}
