//! Synthetic keyboard shortcut sender backed by CoreGraphics `CGEvent`.
//!
//! Direct port of `src/MyPowerTools.Platform.Mac/MacKeyboardShortcutService.cs`.
//! Modifiers are pressed in order accumulating `CGEventFlags`, the key is tapped down/up,
//! and modifiers are released in reverse order while clearing each flag.

use crate::accessibility::{self, AccessibilityProbe, SystemAccessibilityProbe};
use crate::error::{MacError, OperationResult};
use crate::keycodes::{KeyboardShortcutGesture, modifier_sequence, try_map_key};

/// One synthetic keyboard event generated when sending a shortcut.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyEvent {
    pub mac_key_code: u16,
    pub key_down: bool,
    pub flags: u64,
}

/// Sink interface allowing deterministic testing without posting OS input events.
pub trait KeyboardEventSink {
    fn post_sequence(&mut self, events: &[KeyEvent]) -> Result<(), MacError>;
}

/// Builds the exact ordered sequence of modifier-down, key-tap, and modifier-up events.
pub fn build_shortcut_events(modifiers: u32, mac_key_code: u16) -> Vec<KeyEvent> {
    let mod_seq = modifier_sequence(modifiers);
    let mut events = Vec::with_capacity(mod_seq.len() * 2 + 2);
    let mut flags = 0u64;

    for &(key_code, flag) in &mod_seq {
        flags |= flag;
        events.push(KeyEvent {
            mac_key_code: key_code,
            key_down: true,
            flags,
        });
    }

    events.push(KeyEvent {
        mac_key_code,
        key_down: true,
        flags,
    });
    events.push(KeyEvent {
        mac_key_code,
        key_down: false,
        flags,
    });

    for &(key_code, flag) in mod_seq.iter().rev() {
        flags &= !flag;
        events.push(KeyEvent {
            mac_key_code: key_code,
            key_down: false,
            flags,
        });
    }

    events
}

/// Validates, checks Accessibility trust, builds, and dispatches a shortcut sequence.
pub fn send_shortcut_with(
    gesture: &str,
    probe: &dyn AccessibilityProbe,
    sink: &mut dyn KeyboardEventSink,
) -> OperationResult {
    let parsed = match KeyboardShortcutGesture::parse(gesture) {
        Ok(parsed) => parsed,
        Err(err) => return OperationResult::fail(err.state_code(), err.to_string()),
    };

    let Some(mac_key_code) = try_map_key(parsed.virtual_key) else {
        return OperationResult::fail(
            "validation-failed",
            format!(
                "Keyboard shortcut '{}' has no macOS virtual key code.",
                parsed.normalized
            ),
        );
    };

    if !probe.is_trusted() {
        return OperationResult::fail(
            "permission-required",
            format!(
                "macOS 拒绝合成按键事件，无法发送 '{}'：{}",
                parsed.normalized,
                accessibility::permission_hint(true)
            ),
        );
    }

    let events = build_shortcut_events(parsed.modifiers, mac_key_code);
    match sink.post_sequence(&events) {
        Ok(()) => OperationResult::ok("sent", format!("Sent shortcut '{}'.", parsed.normalized)),
        Err(err) => OperationResult::fail(err.state_code(), err.to_string()),
    }
}

/// Sends a shortcut gesture to the frontmost application using CoreGraphics `CGEvent`.
///
/// Off macOS, returns an `"unsupported"` [`OperationResult`] without side effects.
pub fn send_shortcut(gesture: &str) -> OperationResult {
    #[cfg(target_os = "macos")]
    {
        let mut sink = CoreGraphicsEventSink;
        send_shortcut_with(gesture, &SystemAccessibilityProbe, &mut sink)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (gesture, SystemAccessibilityProbe);
        OperationResult::fail(
            "unsupported",
            "CoreGraphics CGEvent: macOS shortcut injection requires the ApplicationServices framework.",
        )
    }
}

#[cfg(target_os = "macos")]
struct CoreGraphicsEventSink;

#[cfg(target_os = "macos")]
impl KeyboardEventSink for CoreGraphicsEventSink {
    fn post_sequence(&mut self, events: &[KeyEvent]) -> Result<(), MacError> {
        use std::ffi::c_void;

        const EVENT_SOURCE_STATE_PRIVATE: i32 = -1;
        const HID_EVENT_TAP: u32 = 0;

        struct CfGuard(*mut c_void);
        impl Drop for CfGuard {
            fn drop(&mut self) {
                if !self.0.is_null() {
                    // SAFETY: `self.0` was created by a CoreGraphics/CoreFoundation Create function.
                    unsafe { ffi::CFRelease(self.0) };
                }
            }
        }

        // SAFETY: Passing `-1` creates a private event source owned by the caller.
        let source = CfGuard(unsafe { ffi::CGEventSourceCreate(EVENT_SOURCE_STATE_PRIVATE) });
        for ev in events {
            // SAFETY: `source.0` is either null (allowed by Apple) or a live CGEventSourceRef.
            let kb_event = CfGuard(unsafe {
                ffi::CGEventCreateKeyboardEvent(source.0, ev.mac_key_code, ev.key_down)
            });
            if kb_event.0.is_null() {
                return Err(MacError::native(
                    "CGEventCreateKeyboardEvent",
                    format!(
                        "returned null for virtual key 0x{:02X} (key_down={})",
                        ev.mac_key_code, ev.key_down
                    ),
                ));
            }
            // SAFETY: `kb_event.0` is verified non-null and uniquely owned here.
            unsafe {
                ffi::CGEventSetFlags(kb_event.0, ev.flags);
                ffi::CGEventPost(HID_EVENT_TAP, kb_event.0);
            }
        }
        Ok(())
    }
}

#[cfg(target_os = "macos")]
mod ffi {
    use std::ffi::c_void;

    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        pub fn CGEventSourceCreate(state_id: i32) -> *mut c_void;
        pub fn CGEventCreateKeyboardEvent(
            source: *mut c_void,
            virtual_key: u16,
            key_down: bool,
        ) -> *mut c_void;
        pub fn CGEventSetFlags(keyboard_event: *mut c_void, flags: u64);
        pub fn CGEventPost(tap: u32, keyboard_event: *mut c_void);
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        pub fn CFRelease(value: *const c_void);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keycodes::{
        CG_FLAG_COMMAND, CG_FLAG_CONTROL, CG_FLAG_OPTION, KVK_COMMAND, KVK_CONTROL, KVK_OPTION,
    };

    struct FixedProbe(bool);
    impl AccessibilityProbe for FixedProbe {
        fn is_trusted(&self) -> bool {
            self.0
        }
    }

    #[derive(Default)]
    struct RecordingSink {
        events: Vec<KeyEvent>,
        fail: bool,
    }
    impl KeyboardEventSink for RecordingSink {
        fn post_sequence(&mut self, events: &[KeyEvent]) -> Result<(), MacError> {
            if self.fail {
                return Err(MacError::native("CGEventCreateKeyboardEvent", "null event"));
            }
            self.events.extend_from_slice(events);
            Ok(())
        }
    }

    #[test]
    fn builds_press_tap_and_reverse_release_sequence() {
        let mut sink = RecordingSink::default();
        let res = send_shortcut_with("Ctrl+Alt+Cmd+C", &FixedProbe(true), &mut sink);
        assert!(res.success);
        assert_eq!(res.state, "sent");
        assert_eq!(res.message, "Sent shortcut 'Ctrl+Alt+Win+C'.");

        let all_flags = CG_FLAG_CONTROL | CG_FLAG_OPTION | CG_FLAG_COMMAND;
        assert_eq!(
            sink.events,
            vec![
                KeyEvent {
                    mac_key_code: KVK_CONTROL,
                    key_down: true,
                    flags: CG_FLAG_CONTROL
                },
                KeyEvent {
                    mac_key_code: KVK_OPTION,
                    key_down: true,
                    flags: CG_FLAG_CONTROL | CG_FLAG_OPTION
                },
                KeyEvent {
                    mac_key_code: KVK_COMMAND,
                    key_down: true,
                    flags: all_flags
                },
                KeyEvent {
                    mac_key_code: 0x08,
                    key_down: true,
                    flags: all_flags
                }, // C
                KeyEvent {
                    mac_key_code: 0x08,
                    key_down: false,
                    flags: all_flags
                },
                KeyEvent {
                    mac_key_code: KVK_COMMAND,
                    key_down: false,
                    flags: CG_FLAG_CONTROL | CG_FLAG_OPTION
                },
                KeyEvent {
                    mac_key_code: KVK_OPTION,
                    key_down: false,
                    flags: CG_FLAG_CONTROL
                },
                KeyEvent {
                    mac_key_code: KVK_CONTROL,
                    key_down: false,
                    flags: 0
                },
            ]
        );
    }

    #[test]
    fn refuses_untrusted_process_without_posting_events() {
        let mut sink = RecordingSink::default();
        let res = send_shortcut_with("Cmd+V", &FixedProbe(false), &mut sink);
        assert!(!res.success);
        assert_eq!(res.state, "permission-required");
        assert!(sink.events.is_empty());
        assert!(res.message.contains("辅助功能"));
    }

    #[test]
    fn rejects_invalid_or_unmapped_shortcuts_and_propagates_sink_failure() {
        let mut sink = RecordingSink::default();
        assert_eq!(
            send_shortcut_with("", &FixedProbe(true), &mut sink).state,
            "validation-failed"
        );
        assert_eq!(
            send_shortcut_with("Ctrl+F22", &FixedProbe(true), &mut sink).state,
            "validation-failed"
        );
        sink.fail = true;
        let failed = send_shortcut_with("Space", &FixedProbe(true), &mut sink);
        assert!(!failed.success);
        assert_eq!(failed.state, "failed");
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn send_shortcut_reports_unsupported_off_macos() {
        let res = send_shortcut("Cmd+C");
        assert!(!res.success);
        assert_eq!(res.state, "unsupported");
    }
}
