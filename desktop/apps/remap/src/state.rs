//! Pure, allocation-free state machine translating Win+Space into a Left-Shift tap.

pub const WM_KEYDOWN: u32 = 0x0100;
pub const WM_KEYUP: u32 = 0x0101;
pub const WM_SYSKEYDOWN: u32 = 0x0104;
pub const WM_SYSKEYUP: u32 = 0x0105;

pub const VK_SPACE: u32 = 0x20;
pub const VK_LWIN: u32 = 0x5B;
pub const VK_RWIN: u32 = 0x5C;
pub const VK_LSHIFT: u32 = 0xA0;

pub const LLKHF_INJECTED: u32 = 0x0000_0010;
/// Marker stored in `KBDLLHOOKSTRUCT.dwExtraInfo` and `KEYBDINPUT.dwExtraInfo` (`"MPTW"`).
pub const INJECTED_MARKER: usize = 0x4D50_5457;

/// Keyboard transition derived from a Windows hook `wParam`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyEventKind {
    Down,
    Up,
    Other,
}

impl KeyEventKind {
    pub const fn from_wparam(wparam: usize) -> Self {
        match wparam as u32 {
            WM_KEYDOWN | WM_SYSKEYDOWN => Self::Down,
            WM_KEYUP | WM_SYSKEYUP => Self::Up,
            _ => Self::Other,
        }
    }
}

/// Normalized low-level keyboard event fed to [`RemapStateMachine`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyEvent {
    pub code: i32,
    pub vk_code: u32,
    pub flags: u32,
    pub extra_info: usize,
    pub kind: KeyEventKind,
}

/// Synthesized keyboard event to emit via `SendInput`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SynthesizedKey {
    pub virtual_key: u16,
    pub down: bool,
}

/// Decision returned for a single low-level keyboard event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RemapDecision {
    pub suppress: bool,
    emitted: [SynthesizedKey; 2],
    emitted_len: u8,
}

impl RemapDecision {
    const fn pass_through() -> Self {
        Self {
            suppress: false,
            emitted: [SynthesizedKey {
                virtual_key: 0,
                down: false,
            }; 2],
            emitted_len: 0,
        }
    }

    const fn suppress_only() -> Self {
        Self {
            suppress: true,
            emitted: [SynthesizedKey {
                virtual_key: 0,
                down: false,
            }; 2],
            emitted_len: 0,
        }
    }

    const fn pass_with_one(first: SynthesizedKey) -> Self {
        Self {
            suppress: false,
            emitted: [
                first,
                SynthesizedKey {
                    virtual_key: 0,
                    down: false,
                },
            ],
            emitted_len: 1,
        }
    }

    const fn suppress_with_tap(virtual_key: u32) -> Self {
        Self {
            suppress: true,
            emitted: [
                SynthesizedKey {
                    virtual_key: virtual_key as u16,
                    down: true,
                },
                SynthesizedKey {
                    virtual_key: virtual_key as u16,
                    down: false,
                },
            ],
            emitted_len: 2,
        }
    }

    const fn with_tap(suppress: bool, virtual_key: u32) -> Self {
        Self {
            suppress,
            emitted: [
                SynthesizedKey {
                    virtual_key: virtual_key as u16,
                    down: true,
                },
                SynthesizedKey {
                    virtual_key: virtual_key as u16,
                    down: false,
                },
            ],
            emitted_len: 2,
        }
    }

    /// Synthesized keys that must be emitted before returning from the hook callback.
    pub fn emitted(&self) -> &[SynthesizedKey] {
        &self.emitted[..self.emitted_len as usize]
    }
}

/// Deterministic Win+Space -> Left-Shift state machine with zero heap allocations.
#[derive(Debug, Default, Clone)]
pub struct RemapStateMachine {
    win_down: bool,
    win_forwarded: bool,
    mapped: bool,
    shift_emitted: bool,
    win_virtual_key: u32,
}

impl RemapStateMachine {
    pub const fn new() -> Self {
        Self {
            win_down: false,
            win_forwarded: false,
            mapped: false,
            shift_emitted: false,
            win_virtual_key: 0,
        }
    }

    /// Processes a single keyboard hook event according to whether remapping is `enabled`.
    pub fn handle(&mut self, event: KeyEvent, enabled: bool) -> RemapDecision {
        if event.code < 0 {
            return RemapDecision::pass_through();
        }
        if (event.flags & LLKHF_INJECTED) != 0 || event.extra_info == INJECTED_MARKER {
            return RemapDecision::pass_through();
        }
        if event.kind == KeyEventKind::Other {
            return RemapDecision::pass_through();
        }

        if !enabled {
            return self.release_if_disabled();
        }

        let vk = event.vk_code;
        if vk == VK_LWIN || vk == VK_RWIN {
            if event.kind == KeyEventKind::Down {
                if !self.win_down {
                    self.win_down = true;
                    self.win_virtual_key = vk;
                    self.win_forwarded = false;
                    self.mapped = false;
                    self.shift_emitted = false;
                    return RemapDecision::suppress_only();
                }
                if vk == self.win_virtual_key && !self.win_forwarded {
                    // Suppress OS key auto-repeat while Win is held so Win+Space is not
                    // misinterpreted as a chord that forwards Win down.
                    return RemapDecision::suppress_only();
                }
            }

            if event.kind == KeyEventKind::Up && self.win_down && vk == self.win_virtual_key {
                let forwarded = self.win_forwarded;
                let mapped = self.mapped;
                let emit_shift = mapped && !self.shift_emitted;
                let win_vk = self.win_virtual_key;

                self.win_down = false;
                self.win_forwarded = false;
                self.mapped = false;
                if emit_shift {
                    self.shift_emitted = true;
                    return RemapDecision::with_tap(!forwarded, VK_LSHIFT);
                }
                if !forwarded && !mapped {
                    return RemapDecision::suppress_with_tap(win_vk);
                }
                return if forwarded {
                    RemapDecision::pass_through()
                } else {
                    RemapDecision::suppress_only()
                };
            }
        }

        if self.win_down && vk == VK_SPACE {
            if event.kind == KeyEventKind::Down && !self.mapped {
                self.mapped = true;
                return RemapDecision::suppress_only();
            }
            if event.kind == KeyEventKind::Up && self.mapped && !self.shift_emitted {
                self.shift_emitted = true;
                return RemapDecision::suppress_with_tap(VK_LSHIFT);
            }
            return RemapDecision::suppress_only();
        }

        if self.win_down && event.kind == KeyEventKind::Down && !self.win_forwarded && !self.mapped
        {
            self.win_forwarded = true;
            return RemapDecision::pass_with_one(SynthesizedKey {
                virtual_key: self.win_virtual_key as u16,
                down: true,
            });
        }

        RemapDecision::pass_through()
    }

    /// Resets held state when remapping shuts down, returning a key-down if a physical
    /// Win press was suppressed without being forwarded or mapped.
    pub fn reset_on_shutdown(&mut self) -> Option<SynthesizedKey> {
        let decision = self.release_if_disabled();
        decision.emitted().first().copied()
    }

    fn release_if_disabled(&mut self) -> RemapDecision {
        if !self.win_down {
            return RemapDecision::pass_through();
        }
        let should_forward_down = !self.win_forwarded && !self.mapped;
        let win_vk = self.win_virtual_key;
        self.win_down = false;
        self.win_forwarded = false;
        self.mapped = false;
        self.shift_emitted = false;
        if should_forward_down {
            RemapDecision::pass_with_one(SynthesizedKey {
                virtual_key: win_vk as u16,
                down: true,
            })
        } else {
            RemapDecision::pass_through()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(vk_code: u32, kind: KeyEventKind) -> KeyEvent {
        KeyEvent {
            code: 0,
            vk_code,
            flags: 0,
            extra_info: 0,
            kind,
        }
    }

    #[test]
    fn disabled_passes_keys_through_unchanged() {
        let mut sm = RemapStateMachine::new();
        let d = sm.handle(key(VK_LWIN, KeyEventKind::Down), false);
        assert!(!d.suppress);
        assert!(d.emitted().is_empty());

        let d = sm.handle(key(VK_SPACE, KeyEventKind::Down), false);
        assert!(!d.suppress);
        assert!(d.emitted().is_empty());
    }

    #[test]
    fn lone_win_tap_is_replayed_on_release() {
        let mut sm = RemapStateMachine::new();
        let down = sm.handle(key(VK_LWIN, KeyEventKind::Down), true);
        assert!(down.suppress);
        assert!(down.emitted().is_empty());

        let up = sm.handle(key(VK_LWIN, KeyEventKind::Up), true);
        assert!(up.suppress);
        assert_eq!(
            up.emitted(),
            &[
                SynthesizedKey {
                    virtual_key: VK_LWIN as u16,
                    down: true
                },
                SynthesizedKey {
                    virtual_key: VK_LWIN as u16,
                    down: false
                },
            ]
        );
    }

    #[test]
    fn win_space_emits_single_left_shift_tap_on_space_up() {
        let mut sm = RemapStateMachine::new();
        assert!(sm.handle(key(VK_LWIN, KeyEventKind::Down), true).suppress);
        assert!(sm.handle(key(VK_SPACE, KeyEventKind::Down), true).suppress);

        let space_up = sm.handle(key(VK_SPACE, KeyEventKind::Up), true);
        assert!(space_up.suppress);
        assert_eq!(
            space_up.emitted(),
            &[
                SynthesizedKey {
                    virtual_key: VK_LSHIFT as u16,
                    down: true
                },
                SynthesizedKey {
                    virtual_key: VK_LSHIFT as u16,
                    down: false
                },
            ]
        );

        let win_up = sm.handle(key(VK_LWIN, KeyEventKind::Up), true);
        assert!(win_up.suppress);
        assert!(win_up.emitted().is_empty());
    }

    #[test]
    fn win_released_before_space_emits_shift_once_on_win_up() {
        let mut sm = RemapStateMachine::new();
        assert!(sm.handle(key(VK_RWIN, KeyEventKind::Down), true).suppress);
        assert!(sm.handle(key(VK_SPACE, KeyEventKind::Down), true).suppress);

        let win_up = sm.handle(key(VK_RWIN, KeyEventKind::Up), true);
        assert!(win_up.suppress);
        assert_eq!(
            win_up.emitted(),
            &[
                SynthesizedKey {
                    virtual_key: VK_LSHIFT as u16,
                    down: true
                },
                SynthesizedKey {
                    virtual_key: VK_LSHIFT as u16,
                    down: false
                },
            ]
        );

        // Space up arrives after Win was released and passes through cleanly.
        let space_up = sm.handle(key(VK_SPACE, KeyEventKind::Up), true);
        assert!(!space_up.suppress);
        assert!(space_up.emitted().is_empty());
    }

    #[test]
    fn win_chord_forwards_win_down_and_passes_through_release() {
        const VK_E: u32 = 0x45;
        let mut sm = RemapStateMachine::new();
        assert!(sm.handle(key(VK_LWIN, KeyEventKind::Down), true).suppress);

        let e_down = sm.handle(key(VK_E, KeyEventKind::Down), true);
        assert!(!e_down.suppress);
        assert_eq!(
            e_down.emitted(),
            &[SynthesizedKey {
                virtual_key: VK_LWIN as u16,
                down: true
            }]
        );

        let e_up = sm.handle(key(VK_E, KeyEventKind::Up), true);
        assert!(!e_up.suppress);
        assert!(e_up.emitted().is_empty());

        let win_up = sm.handle(key(VK_LWIN, KeyEventKind::Up), true);
        assert!(!win_up.suppress);
        assert!(win_up.emitted().is_empty());
    }

    #[test]
    fn mismatched_win_release_does_not_clear_tracked_key() {
        let mut sm = RemapStateMachine::new();
        assert!(sm.handle(key(VK_RWIN, KeyEventKind::Down), true).suppress);

        let wrong_up = sm.handle(key(VK_LWIN, KeyEventKind::Up), true);
        assert!(!wrong_up.suppress);
        assert!(wrong_up.emitted().is_empty());

        assert!(sm.handle(key(VK_SPACE, KeyEventKind::Down), true).suppress);
        let space_up = sm.handle(key(VK_SPACE, KeyEventKind::Up), true);
        assert!(space_up.suppress);
        assert_eq!(space_up.emitted().len(), 2);
    }

    #[test]
    fn injected_and_negative_code_events_always_pass_through() {
        let mut sm = RemapStateMachine::new();
        let injected_flag = KeyEvent {
            code: 0,
            vk_code: VK_LWIN,
            flags: LLKHF_INJECTED,
            extra_info: 0,
            kind: KeyEventKind::Down,
        };
        assert!(!sm.handle(injected_flag, true).suppress);

        let injected_marker = KeyEvent {
            code: 0,
            vk_code: VK_LWIN,
            flags: 0,
            extra_info: INJECTED_MARKER,
            kind: KeyEventKind::Down,
        };
        assert!(!sm.handle(injected_marker, true).suppress);

        let neg_code = KeyEvent {
            code: -1,
            vk_code: VK_LWIN,
            flags: 0,
            extra_info: 0,
            kind: KeyEventKind::Down,
        };
        assert!(!sm.handle(neg_code, true).suppress);
    }

    #[test]
    fn disabling_mid_press_releases_only_unforwarded_unmapped_win_key() {
        let mut sm = RemapStateMachine::new();
        assert!(sm.handle(key(VK_LWIN, KeyEventKind::Down), true).suppress);
        let released = sm.handle(key(VK_SPACE, KeyEventKind::Down), false);
        assert!(!released.suppress);
        assert_eq!(
            released.emitted(),
            &[SynthesizedKey {
                virtual_key: VK_LWIN as u16,
                down: true
            }]
        );

        // If already mapped, disabling mid-chord does not inject a stray Win key-down.
        assert!(sm.handle(key(VK_LWIN, KeyEventKind::Down), true).suppress);
        assert!(sm.handle(key(VK_SPACE, KeyEventKind::Down), true).suppress);
        let released = sm.handle(key(VK_SPACE, KeyEventKind::Up), false);
        assert!(!released.suppress);
        assert!(released.emitted().is_empty());

        // Shutdown reset behaves identically.
        assert!(sm.handle(key(VK_RWIN, KeyEventKind::Down), true).suppress);
        assert_eq!(
            sm.reset_on_shutdown(),
            Some(SynthesizedKey {
                virtual_key: VK_RWIN as u16,
                down: true
            })
        );
    }

    #[test]
    fn held_win_auto_repeat_does_not_forward_win_or_break_win_space() {
        let mut sm = RemapStateMachine::new();
        assert!(sm.handle(key(VK_LWIN, KeyEventKind::Down), true).suppress);

        // Simulated OS auto-repeat while LWin is held before Space.
        let repeat = sm.handle(key(VK_LWIN, KeyEventKind::Down), true);
        assert!(repeat.suppress);
        assert!(repeat.emitted().is_empty());

        // Space still remaps cleanly to a single Left-Shift tap.
        assert!(sm.handle(key(VK_SPACE, KeyEventKind::Down), true).suppress);
        let space_up = sm.handle(key(VK_SPACE, KeyEventKind::Up), true);
        assert!(space_up.suppress);
        assert_eq!(
            space_up.emitted(),
            &[
                SynthesizedKey {
                    virtual_key: VK_LSHIFT as u16,
                    down: true
                },
                SynthesizedKey {
                    virtual_key: VK_LSHIFT as u16,
                    down: false
                },
            ]
        );
        let win_up = sm.handle(key(VK_LWIN, KeyEventKind::Up), true);
        assert!(win_up.suppress);
        assert!(win_up.emitted().is_empty());
    }

    #[test]
    fn repeated_space_while_win_remains_held_emits_only_one_shift_tap() {
        let mut sm = RemapStateMachine::new();
        assert!(sm.handle(key(VK_LWIN, KeyEventKind::Down), true).suppress);
        assert!(sm.handle(key(VK_SPACE, KeyEventKind::Down), true).suppress);
        assert!(sm.handle(key(VK_SPACE, KeyEventKind::Down), true).suppress);
        let first_up = sm.handle(key(VK_SPACE, KeyEventKind::Up), true);
        assert_eq!(first_up.emitted().len(), 2);

        let second_down = sm.handle(key(VK_SPACE, KeyEventKind::Down), true);
        assert!(second_down.suppress);
        assert!(second_down.emitted().is_empty());
        let second_up = sm.handle(key(VK_SPACE, KeyEventKind::Up), true);
        assert!(second_up.suppress);
        assert!(second_up.emitted().is_empty());
    }
}
