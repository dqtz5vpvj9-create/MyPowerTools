//! Native Win32 Unicode text clipboard helpers (`CF_UNICODETEXT`).
//!
//! Matches the retry/backoff and handle-ownership semantics of
//! `src/MyPowerTools.Platform.Windows/WindowsClipboardImageService.cs`.

use crate::error::PlatformError;
use crate::wide::from_wide_bytes;

#[cfg_attr(not(windows), allow(dead_code))]
const CF_UNICODETEXT: u32 = 13;
#[cfg_attr(not(windows), allow(dead_code))]
const MAX_CLIPBOARD_BYTES: usize = 64 * 1024 * 1024;
#[cfg_attr(not(windows), allow(dead_code))]
const OPEN_RETRY_ATTEMPTS: u32 = 8;

/// Encodes `text` as NUL-terminated UTF-16LE bytes suitable for `CF_UNICODETEXT`.
pub fn encode_clipboard_utf16_bytes(text: &str) -> Vec<u8> {
    let mut bytes = Vec::with_capacity((text.len() + 1) * 2);
    for unit in text.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes.extend_from_slice(&0u16.to_le_bytes());
    bytes
}

/// Decodes raw `CF_UNICODETEXT` bytes up to the first UTF-16 NUL terminator.
pub fn decode_clipboard_utf16_bytes(bytes: &[u8]) -> String {
    from_wide_bytes(bytes)
}

/// Writes Unicode text to the Windows clipboard using `CF_UNICODETEXT`.
#[cfg(windows)]
pub fn write_text(text: &str) -> Result<(), PlatformError> {
    use std::ptr;
    use windows_sys::Win32::Foundation::{GetLastError,GlobalFree};
    use windows_sys::Win32::System::DataExchange::{EmptyClipboard, SetClipboardData};
    use windows_sys::Win32::System::Memory::{
        GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock,
    };

    let _guard = open_clipboard_with_retry()?;

    let ok = unsafe { EmptyClipboard() };
    if ok == 0 {
        return Err(PlatformError::os("EmptyClipboard", unsafe {
            GetLastError()
        }));
    }

    let bytes = encode_clipboard_utf16_bytes(text);
    let mem = unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes.len()) };
    if mem.is_null() {
        return Err(PlatformError::os("GlobalAlloc", unsafe { GetLastError() }));
    }

    let dst = unsafe { GlobalLock(mem) };
    if dst.is_null() {
        let code = unsafe { GetLastError() };
        unsafe {
            GlobalFree(mem);
        }
        return Err(PlatformError::os("GlobalLock", code));
    }

    unsafe {
        ptr::copy_nonoverlapping(bytes.as_ptr(), dst.cast::<u8>(), bytes.len());
        GlobalUnlock(mem);
    }

    let placed = unsafe { SetClipboardData(CF_UNICODETEXT, mem) };
    if placed.is_null() {
        let code = unsafe { GetLastError() };
        unsafe {
            GlobalFree(mem);
        }
        return Err(PlatformError::os("SetClipboardData", code));
    }

    // Ownership transferred to the Windows clipboard; do not call GlobalFree(mem).
    Ok(())
}

/// Non-Windows stub returning [`PlatformError::Unsupported`].
#[cfg(not(windows))]
pub fn write_text(_text: &str) -> Result<(), PlatformError> {
    Err(PlatformError::Unsupported(
        "Windows clipboard text API requires Windows.",
    ))
}

/// Reads Unicode text from the Windows clipboard (`CF_UNICODETEXT`).
///
/// Returns `Ok(None)` when no Unicode text is currently present on the clipboard.
#[cfg(windows)]
pub fn read_text() -> Result<Option<String>, PlatformError> {
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::System::DataExchange::{GetClipboardData, IsClipboardFormatAvailable};
    use windows_sys::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};

    let _guard = open_clipboard_with_retry()?;

    if unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT) } == 0 {
        return Ok(None);
    }

    let handle = unsafe { GetClipboardData(CF_UNICODETEXT) };
    if handle.is_null() {
        return Ok(None);
    }

    let size = unsafe { GlobalSize(handle) };
    if size == 0 {
        return Ok(Some(String::new()));
    }
    if size > MAX_CLIPBOARD_BYTES {
        return Err(PlatformError::Validation(format!(
            "Clipboard text exceeds maximum supported size of {MAX_CLIPBOARD_BYTES} bytes."
        )));
    }

    let ptr = unsafe { GlobalLock(handle) };
    if ptr.is_null() {
        return Err(PlatformError::os("GlobalLock", unsafe { GetLastError() }));
    }

    let bytes = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), size) };
    let text = decode_clipboard_utf16_bytes(bytes);
    unsafe {
        GlobalUnlock(handle);
    }
    // Clipboard owns the returned memory handle; never call GlobalFree on it.
    Ok(Some(text))
}

/// Non-Windows stub returning [`PlatformError::Unsupported`].
#[cfg(not(windows))]
pub fn read_text() -> Result<Option<String>, PlatformError> {
    Err(PlatformError::Unsupported(
        "Windows clipboard text API requires Windows.",
    ))
}

#[cfg(windows)]
struct ClipboardGuard;

#[cfg(windows)]
impl Drop for ClipboardGuard {
    fn drop(&mut self) {
        unsafe {
            windows_sys::Win32::System::DataExchange::CloseClipboard();
        }
    }
}

#[cfg(windows)]
fn open_clipboard_with_retry() -> Result<ClipboardGuard, PlatformError> {
    use std::ptr;
    use std::time::Duration;
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::System::DataExchange::OpenClipboard;

    let mut last_error = 0u32;
    for attempt in 1..=OPEN_RETRY_ATTEMPTS {
        if unsafe { OpenClipboard(ptr::null_mut()) } != 0 {
            return Ok(ClipboardGuard);
        }
        last_error = unsafe { GetLastError() };
        if attempt < OPEN_RETRY_ATTEMPTS {
            std::thread::sleep(Duration::from_millis(1u64 << attempt));
        }
    }
    Err(PlatformError::os("OpenClipboard", last_error))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipboard_utf16_round_trips_empty_ascii_unicode_and_crlf() {
        for sample in ["", "hello", "line1\r\nline2", "中文 剪贴板 🚀"] {
            let encoded = encode_clipboard_utf16_bytes(sample);
            assert!(encoded.len() >= 2);
            assert_eq!(&encoded[encoded.len() - 2..], &[0, 0]);
            assert_eq!(decode_clipboard_utf16_bytes(&encoded), sample);
        }
    }

    #[test]
    fn clipboard_utf16_decode_stops_at_first_nul_and_handles_trailing_odd_byte() {
        let mut raw = encode_clipboard_utf16_bytes("first");
        raw.extend_from_slice(&encode_clipboard_utf16_bytes("second"));
        raw.push(0xAA);
        assert_eq!(decode_clipboard_utf16_bytes(&raw), "first");
    }
}
