//! Accessibility (`AXIsProcessTrusted`) probe mirroring
//! `src/MyPowerTools.Platform.Mac/MacAccessibility.cs`.
//!
//! Synthesizing keyboard events via `CGEventPost` is silently refused by macOS until the
//! host process is trusted in System Settings > Privacy & Security > Accessibility.
//! Probing via [`is_trusted`] never displays a system prompt.

/// Localized Chinese permission hint matching legacy `MacAccessibility.PermissionHint`.
pub const PERMISSION_HINT_ZH: &str =
    "需要在 系统设置 › 隐私与安全性 › 辅助功能 中授权 MyPowerTools。";

/// English permission hint for non-Chinese locales.
pub const PERMISSION_HINT_EN: &str = "Grant Accessibility permission to MyPowerTools in System Settings › Privacy & Security › Accessibility.";

/// Returns the locale-appropriate Accessibility permission hint.
pub fn permission_hint(zh_locale: bool) -> &'static str {
    if zh_locale {
        PERMISSION_HINT_ZH
    } else {
        PERMISSION_HINT_EN
    }
}

/// Returns whether the current process is trusted to post synthetic keyboard events.
///
/// Never prompts the user. On non-macOS platforms this always returns `false`.
pub fn is_trusted() -> bool {
    #[cfg(target_os = "macos")]
    {
        // SAFETY: `AXIsProcessTrusted` takes no arguments and performs a read-only TCC check.
        unsafe { ffi::AXIsProcessTrusted() }
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

/// Explicitly checks Accessibility trust, optionally triggering the macOS system prompt.
///
/// Call this only from a direct user action (never in periodic loops or during key sends).
/// On non-macOS platforms this always returns `false` with no side effects.
pub fn check_trust_with_prompt(prompt: bool) -> bool {
    #[cfg(target_os = "macos")]
    {
        if !prompt {
            return is_trusted();
        }
        unsafe {
            let keys = [ffi::kAXTrustedCheckOptionPrompt];
            let values = [ffi::kCFBooleanTrue];
            let dict = ffi::CFDictionaryCreate(
                std::ptr::null(),
                keys.as_ptr(),
                values.as_ptr(),
                1,
                &raw const ffi::kCFTypeDictionaryKeyCallBacks as *const std::ffi::c_void,
                &raw const ffi::kCFTypeDictionaryValueCallBacks as *const std::ffi::c_void,
            );
            if dict.is_null() {
                return ffi::AXIsProcessTrusted();
            }
            let trusted = ffi::AXIsProcessTrustedWithOptions(dict);
            ffi::CFRelease(dict);
            trusted
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = prompt;
        false
    }
}

/// Returns the macOS System Settings deep link for Accessibility permissions.
pub const fn accessibility_settings_url() -> &'static str {
    "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility"
}

/// Abstraction allowing deterministic testing of callers that check Accessibility trust.
pub trait AccessibilityProbe: Send + Sync {
    fn is_trusted(&self) -> bool;
}

/// Live OS Accessibility probe backed by `AXIsProcessTrusted()`.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemAccessibilityProbe;

impl AccessibilityProbe for SystemAccessibilityProbe {
    fn is_trusted(&self) -> bool {
        is_trusted()
    }
}

#[cfg(target_os = "macos")]
mod ffi {
    use std::ffi::c_void;

    #[repr(C)]
    pub struct OpaqueCallback {
        _private: [u8; 0],
    }

    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        pub fn AXIsProcessTrusted() -> bool;
        pub fn AXIsProcessTrustedWithOptions(options: *const c_void) -> bool;
        pub static kAXTrustedCheckOptionPrompt: *const c_void;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        pub static kCFBooleanTrue: *const c_void;
        pub static kCFTypeDictionaryKeyCallBacks: OpaqueCallback;
        pub static kCFTypeDictionaryValueCallBacks: OpaqueCallback;
        pub fn CFDictionaryCreate(
            allocator: *const c_void,
            keys: *const *const c_void,
            values: *const *const c_void,
            num_values: isize,
            key_callbacks: *const c_void,
            value_callbacks: *const c_void,
        ) -> *const c_void;
        pub fn CFRelease(cf: *const c_void);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hints_and_settings_url_are_populated() {
        assert!(permission_hint(true).contains("辅助功能"));
        assert!(permission_hint(false).contains("Accessibility"));
        assert!(accessibility_settings_url().contains("Privacy_Accessibility"));
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn probe_returns_false_off_macos_without_side_effects() {
        assert!(!is_trusted());
        assert!(!check_trust_with_prompt(false));
        assert!(!check_trust_with_prompt(true));
        assert!(!SystemAccessibilityProbe.is_trusted());
    }
}
