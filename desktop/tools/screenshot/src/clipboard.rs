//! Native clipboard image and text I/O for `screenshot`.
//!
//! Includes pure-Rust `CF_DIB` / `CF_DIBV5` encoding & decoding plus direct Win32 and
//! macOS `NSPasteboard` bindings (zero shell scripts, PowerShell, or .NET).

use crate::annotate::RgbaBuffer;
use anyhow::{Result, anyhow};

pub const MAX_CLIPBOARD_BYTES: usize = 268_435_456;

const BI_RGB: u32 = 0;
const BI_BITFIELDS: u32 = 3;
const BI_ALPHABITFIELDS: u32 = 6;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardImageData {
    pub png_bytes: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub used_native_png: bool,
}

/// Injectable clipboard boundary so backend commands can be tested without touching the desktop.
pub trait ClipboardSink: Send + Sync {
    fn is_available(&self) -> bool;
    fn write_png(&self, png_bytes: &[u8], rgba: &RgbaBuffer) -> Result<()>;
    fn write_text(&self, text: &str) -> Result<()>;
}

#[derive(Default)]
pub struct SystemClipboardSink;

impl ClipboardSink for SystemClipboardSink {
    fn is_available(&self) -> bool {
        cfg!(any(windows, target_os = "macos"))
    }

    fn write_png(&self, png_bytes: &[u8], rgba: &RgbaBuffer) -> Result<()> {
        write_clipboard_png(png_bytes, rgba)
    }

    fn write_text(&self, text: &str) -> Result<()> {
        write_clipboard_text(text)
    }
}

pub fn has_png_signature(bytes: &[u8]) -> bool {
    bytes.len() >= 24
        && bytes[..8] == [137, 80, 78, 71, 13, 10, 26, 10]
        && &bytes[12..16] == b"IHDR"
}

pub fn read_png_dimensions(bytes: &[u8]) -> Result<(u32, u32)> {
    if !has_png_signature(bytes) {
        return Err(anyhow!("The clipboard PNG payload is invalid."));
    }
    let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    if width == 0 || height == 0 {
        return Err(anyhow!("The clipboard PNG dimensions are invalid."));
    }
    Ok((width, height))
}

/// Encodes non-premultiplied RGBA8 rows (top row first) as a `CF_DIBV5` payload with alpha.
pub fn rgba_to_dib_v5(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>> {
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(4))
        .filter(|&n| n > 0 && n <= MAX_CLIPBOARD_BYTES)
        .ok_or_else(|| anyhow!("Invalid RGBA dimensions for DIBV5 encoding."))?;
    if rgba.len() != expected {
        return Err(anyhow!("RGBA buffer length does not match dimensions."));
    }

    let mut dib = Vec::with_capacity(124 + expected);
    for word in [124u32, width, height] {
        dib.extend_from_slice(&word.to_le_bytes());
    }
    dib.extend_from_slice(&[1, 0, 32, 0]);
    for word in [BI_BITFIELDS, expected as u32, 0, 0, 0, 0] {
        dib.extend_from_slice(&word.to_le_bytes());
    }
    for word in [0x00ff_0000u32, 0x0000_ff00, 0x0000_00ff, 0xff00_0000, 0x7352_4742] {
        dib.extend_from_slice(&word.to_le_bytes());
    }
    dib.resize(dib.len() + 48, 0);
    for word in [4u32, 0, 0, 0] {
        dib.extend_from_slice(&word.to_le_bytes());
    }
    for row in rgba.chunks_exact(width as usize * 4).rev() {
        for px in row.chunks_exact(4) {
            dib.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
        }
    }
    Ok(dib)
}

/// Decodes a Windows `CF_DIB` / `CF_DIBV5` buffer into non-premultiplied top-down RGBA8.
pub fn dib_to_rgba(dib: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    let u16_at = |at: usize| -> Option<u16> {
        let s = dib.get(at..at + 2)?;
        Some(u16::from_le_bytes([s[0], s[1]]))
    };
    let u32_at = |at: usize| -> Option<u32> {
        let s = dib.get(at..at + 4)?;
        Some(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
    };

    let header = u32_at(0)? as usize;
    let (width_i, height_i, bits, compression, used) = match header {
        12 => (
            i32::from(u16_at(4)?),
            i32::from(u16_at(6)?),
            u16_at(10)?,
            BI_RGB,
            0u32,
        ),
        40.. => (
            u32_at(4)? as i32,
            u32_at(8)? as i32,
            u16_at(14)?,
            u32_at(16)?,
            u32_at(32)?,
        ),
        _ => return None,
    };

    let top_down = height_i < 0;
    let width = u32::try_from(width_i).ok()?;
    let height = height_i.unsigned_abs();
    if width == 0
        || height == 0
        || (u64::from(width))
            .checked_mul(u64::from(height))
            .and_then(|p| p.checked_mul(4))
            .is_none_or(|b| b > MAX_CLIPBOARD_BYTES as u64)
    {
        return None;
    }

    let mut masks_after = 0usize;
    let masks = match (compression, bits) {
        (BI_RGB, 32) => [0x00ff_0000u32, 0x0000_ff00, 0x0000_00ff, 0xff00_0000],
        (BI_RGB, 16) => [0x7c00, 0x03e0, 0x001f, 0],
        (BI_RGB, 1 | 4 | 8 | 24) => [0; 4],
        (BI_BITFIELDS | BI_ALPHABITFIELDS, 16 | 32) => {
            let with_alpha = header >= 56 || compression == BI_ALPHABITFIELDS;
            let alpha = if with_alpha { u32_at(52)? } else { 0 };
            let m = [u32_at(40)?, u32_at(44)?, u32_at(48)?, alpha];
            if m[0] == 0 || m[1] == 0 || m[2] == 0 {
                return None;
            }
            let repeated = (0..3).all(|i| u32_at(header + 4 * i) == Some(m[i]));
            if header == 40 {
                masks_after = if with_alpha { 16 } else { 12 };
            } else if repeated {
                masks_after = 12;
            }
            m
        }
        _ => return None,
    };

    let colors = match bits {
        1 | 4 | 8 if used == 0 || used > (1 << bits) => 1usize << bits,
        1 | 4 | 8 => used as usize,
        _ => 0,
    };
    let entry_size = if header == 12 { 3usize } else { 4usize };
    let palette_at = header.checked_add(masks_after)?;
    let palette_len = colors.checked_mul(entry_size)?;
    let palette = dib.get(palette_at..palette_at.checked_add(palette_len)?)?;
    let stride = (width as usize).checked_mul(usize::from(bits))?.div_ceil(32) * 4;
    let pixels_at = palette_at.checked_add(palette_len)?;
    let pixels_len = stride.checked_mul(height as usize)?;
    let pixels = dib.get(pixels_at..pixels_at.checked_add(pixels_len)?)?;

    let channel = |value: u32, mask: u32| -> u8 {
        let shift = mask.trailing_zeros();
        let max = u64::from(mask >> shift);
        if max == 0 {
            return 0;
        }
        let v = u64::from((value & mask) >> shift);
        ((v * 255 + max / 2) / max).min(255) as u8
    };

    let mut rgba = Vec::with_capacity(width as usize * height as usize * 4);
    for y in 0..height as usize {
        let row_idx = if top_down { y } else { height as usize - 1 - y };
        let row = &pixels[row_idx * stride..][..stride];
        for x in 0..width as usize {
            let px = match bits {
                16 | 32 => {
                    let val = if bits == 16 {
                        u32::from(u16::from_le_bytes([row[x * 2], row[x * 2 + 1]]))
                    } else {
                        u32::from_le_bytes([
                            row[x * 4],
                            row[x * 4 + 1],
                            row[x * 4 + 2],
                            row[x * 4 + 3],
                        ])
                    };
                    let r = channel(val, masks[0]);
                    let g = channel(val, masks[1]);
                    let b = channel(val, masks[2]);
                    let a = if masks[3] != 0 {
                        channel(val, masks[3])
                    } else {
                        255
                    };
                    [r, g, b, a]
                }
                24 => [row[x * 3 + 2], row[x * 3 + 1], row[x * 3], 255],
                _ => {
                    let bit = x * usize::from(bits);
                    let shift = 8 - usize::from(bits) - (bit % 8);
                    let idx = ((row[bit / 8] >> shift) as usize) & ((1 << bits) - 1);
                    let c = palette.get(idx * entry_size..idx * entry_size + 3)?;
                    [c[2], c[1], c[0], 255]
                }
            };
            rgba.extend_from_slice(&px);
        }
    }

    if bits == 32 && rgba.chunks_exact(4).all(|p| p[3] == 0) {
        for p in rgba.chunks_exact_mut(4) {
            p[3] = 255;
        }
    }
    Some((width, height, rgba))
}

pub fn write_clipboard_png(png_bytes: &[u8], rgba: &RgbaBuffer) -> Result<()> {
    if !has_png_signature(png_bytes) {
        return Err(anyhow!("Cannot write invalid PNG bytes to clipboard."));
    }
    write_png_platform(png_bytes, rgba)
}

pub fn write_clipboard_text(text: &str) -> Result<()> {
    write_text_platform(text)
}

#[cfg(windows)]
fn open_clipboard_with_retry() -> Result<()> {
    #[link(name = "user32")]
    unsafe extern "system" {
        fn OpenClipboard(h_wnd_new_owner: *mut std::ffi::c_void) -> i32;
    }

    for attempt in 1..=8u32 {
        if unsafe { OpenClipboard(std::ptr::null_mut()) } != 0 {
            return Ok(());
        }
        if attempt < 8 {
            std::thread::sleep(std::time::Duration::from_millis(1u64 << attempt));
        }
    }
    Err(anyhow!(
        "Could not open the clipboard: {}",
        std::io::Error::last_os_error()
    ))
}

#[cfg(windows)]
fn set_clipboard_bytes(format: u32, data: &[u8]) -> Result<()> {
    use std::ffi::c_void;

    const GMEM_MOVEABLE: u32 = 0x0002;

    #[link(name = "user32")]
    unsafe extern "system" {
        fn SetClipboardData(u_format: u32, h_mem: *mut c_void) -> *mut c_void;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GlobalAlloc(u_flags: u32, dw_bytes: usize) -> *mut c_void;
        fn GlobalLock(h_mem: *mut c_void) -> *mut c_void;
        fn GlobalUnlock(h_mem: *mut c_void) -> i32;
        fn GlobalFree(h_mem: *mut c_void) -> *mut c_void;
    }

    unsafe {
        let mem = GlobalAlloc(GMEM_MOVEABLE, data.len());
        if mem.is_null() {
            return Err(anyhow!(
                "Could not allocate clipboard memory: {}",
                std::io::Error::last_os_error()
            ));
        }
        let dst = GlobalLock(mem) as *mut u8;
        if dst.is_null() {
            GlobalFree(mem);
            return Err(anyhow!(
                "Could not lock clipboard memory: {}",
                std::io::Error::last_os_error()
            ));
        }
        std::ptr::copy_nonoverlapping(data.as_ptr(), dst, data.len());
        GlobalUnlock(mem);
        if SetClipboardData(format, mem).is_null() {
            GlobalFree(mem);
            return Err(anyhow!(
                "Could not write clipboard format {format}: {}",
                std::io::Error::last_os_error()
            ));
        }
    }
    Ok(())
}

#[cfg(windows)]
fn write_png_platform(png_bytes: &[u8], rgba: &RgbaBuffer) -> Result<()> {
    const CF_DIBV5: u32 = 17;

    #[link(name = "user32")]
    unsafe extern "system" {
        fn CloseClipboard() -> i32;
        fn EmptyClipboard() -> i32;
        fn RegisterClipboardFormatW(lpsz_format: *const u16) -> u32;
    }

    let dib = rgba_to_dib_v5(rgba.width, rgba.height, &rgba.pixels)?;
    let png_name: Vec<u16> = "PNG\0".encode_utf16().collect();
    open_clipboard_with_retry()?;

    let res = unsafe {
        if EmptyClipboard() == 0 {
            Err(anyhow!(
                "Could not clear clipboard: {}",
                std::io::Error::last_os_error()
            ))
        } else {
            let png_fmt = RegisterClipboardFormatW(png_name.as_ptr());
            let mut written = false;
            if png_fmt != 0 && set_clipboard_bytes(png_fmt, png_bytes).is_ok() {
                written = true;
            }
            let dib_res = set_clipboard_bytes(CF_DIBV5, &dib);
            if dib_res.is_ok() {
                written = true;
            }
            if written {
                Ok(())
            } else {
                dib_res
            }
        }
    };
    unsafe { CloseClipboard() };
    res
}

#[cfg(windows)]
fn write_text_platform(text: &str) -> Result<()> {
    const CF_UNICODETEXT: u32 = 13;

    #[link(name = "user32")]
    unsafe extern "system" {
        fn CloseClipboard() -> i32;
        fn EmptyClipboard() -> i32;
    }

    let utf16: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let bytes = unsafe {
        std::slice::from_raw_parts(utf16.as_ptr().cast::<u8>(), utf16.len() * 2)
    };

    open_clipboard_with_retry()?;
    let res = unsafe {
        if EmptyClipboard() == 0 {
            Err(anyhow!(
                "Could not clear clipboard: {}",
                std::io::Error::last_os_error()
            ))
        } else {
            set_clipboard_bytes(CF_UNICODETEXT, bytes)
        }
    };
    unsafe { CloseClipboard() };
    res
}

#[cfg(target_os = "macos")]
mod mac_pb {
    use std::ffi::{CString, c_char, c_void};

    #[link(name = "objc")]
    unsafe extern "C" {
        pub fn objc_autoreleasePoolPush() -> *mut c_void;
        pub fn objc_autoreleasePoolPop(pool: *mut c_void);
        pub fn objc_getClass(name: *const c_char) -> *mut c_void;
        pub fn sel_registerName(name: *const c_char) -> *mut c_void;
        pub fn objc_msgSend();
    }

    #[link(name = "AppKit", kind = "framework")]
    unsafe extern "C" {
        pub static NSPasteboardTypePNG: *mut c_void;
        pub static NSPasteboardTypeString: *mut c_void;
    }

    pub struct AutoreleasePool(*mut c_void);
    impl AutoreleasePool {
        pub fn new() -> Self {
            Self(unsafe { objc_autoreleasePoolPush() })
        }
    }
    impl Drop for AutoreleasePool {
        fn drop(&mut self) {
            unsafe { objc_autoreleasePoolPop(self.0) };
        }
    }

    pub unsafe fn class(name: &str) -> *mut c_void {
        let c = CString::new(name).expect("valid class name");
        unsafe { objc_getClass(c.as_ptr()) }
    }

    pub unsafe fn sel(name: &str) -> *mut c_void {
        let c = CString::new(name).expect("valid selector name");
        unsafe { sel_registerName(c.as_ptr()) }
    }

    pub unsafe fn msg0_ptr(obj: *mut c_void, selector: *mut c_void) -> *mut c_void {
        let f: unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
            unsafe { std::mem::transmute::<unsafe extern "C" fn(), _>(objc_msgSend) };
        unsafe { f(obj, selector) }
    }

    pub unsafe fn msg0_isize(obj: *mut c_void, selector: *mut c_void) -> isize {
        let f: unsafe extern "C" fn(*mut c_void, *mut c_void) -> isize =
            unsafe { std::mem::transmute::<unsafe extern "C" fn(), _>(objc_msgSend) };
        unsafe { f(obj, selector) }
    }

    pub unsafe fn msg1_cstr(
        obj: *mut c_void,
        selector: *mut c_void,
        arg: *const c_char,
    ) -> *mut c_void {
        let f: unsafe extern "C" fn(*mut c_void, *mut c_void, *const c_char) -> *mut c_void =
            unsafe { std::mem::transmute::<unsafe extern "C" fn(), _>(objc_msgSend) };
        unsafe { f(obj, selector, arg) }
    }

    pub unsafe fn msg2_bytes_usize(
        obj: *mut c_void,
        selector: *mut c_void,
        bytes: *const u8,
        len: usize,
    ) -> *mut c_void {
        let f: unsafe extern "C" fn(*mut c_void, *mut c_void, *const u8, usize) -> *mut c_void =
            unsafe { std::mem::transmute::<unsafe extern "C" fn(), _>(objc_msgSend) };
        unsafe { f(obj, selector, bytes, len) }
    }

    pub unsafe fn msg2_ptr_bool(
        obj: *mut c_void,
        selector: *mut c_void,
        a: *mut c_void,
        b: *mut c_void,
    ) -> bool {
        let f: unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void, *mut c_void) -> bool =
            unsafe { std::mem::transmute::<unsafe extern "C" fn(), _>(objc_msgSend) };
        unsafe { f(obj, selector, a, b) }
    }
}

#[cfg(target_os = "macos")]
fn write_png_platform(png_bytes: &[u8], _rgba: &RgbaBuffer) -> Result<()> {
    unsafe {
        let _pool = mac_pb::AutoreleasePool::new();
        let pb = mac_pb::msg0_ptr(
            mac_pb::class("NSPasteboard"),
            mac_pb::sel("generalPasteboard"),
        );
        if pb.is_null() {
            return Err(anyhow!("NSPasteboard.generalPasteboard is unavailable."));
        }
        let data = mac_pb::msg2_bytes_usize(
            mac_pb::class("NSData"),
            mac_pb::sel("dataWithBytes:length:"),
            png_bytes.as_ptr(),
            png_bytes.len(),
        );
        if data.is_null() {
            return Err(anyhow!("Could not allocate NSData for PNG clipboard write."));
        }
        let _ = mac_pb::msg0_isize(pb, mac_pb::sel("clearContents"));
        let ok = mac_pb::msg2_ptr_bool(
            pb,
            mac_pb::sel("setData:forType:"),
            data,
            mac_pb::NSPasteboardTypePNG,
        );
        if !ok {
            return Err(anyhow!("NSPasteboard PNG write failed."));
        }
        Ok(())
    }
}

#[cfg(target_os = "macos")]
fn write_text_platform(text: &str) -> Result<()> {
    use std::ffi::CString;

    let cstr = CString::new(text).map_err(|_| anyhow!("Clipboard text contains null byte."))?;
    unsafe {
        let _pool = mac_pb::AutoreleasePool::new();
        let pb = mac_pb::msg0_ptr(
            mac_pb::class("NSPasteboard"),
            mac_pb::sel("generalPasteboard"),
        );
        if pb.is_null() {
            return Err(anyhow!("NSPasteboard.generalPasteboard is unavailable."));
        }
        let ns_str = mac_pb::msg1_cstr(
            mac_pb::class("NSString"),
            mac_pb::sel("stringWithUTF8String:"),
            cstr.as_ptr(),
        );
        if ns_str.is_null() {
            return Err(anyhow!("Could not create NSString for clipboard write."));
        }
        let _ = mac_pb::msg0_isize(pb, mac_pb::sel("clearContents"));
        let ok = mac_pb::msg2_ptr_bool(
            pb,
            mac_pb::sel("setString:forType:"),
            ns_str,
            mac_pb::NSPasteboardTypeString,
        );
        if !ok {
            return Err(anyhow!("NSPasteboard text write failed."));
        }
        Ok(())
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
fn write_png_platform(_png_bytes: &[u8], _rgba: &RgbaBuffer) -> Result<()> {
    Err(anyhow!(
        "[MPT_RUNTIME_UNAVAILABLE] 当前平台暂不支持原生写入图片到剪贴板。"
    ))
}

#[cfg(not(any(windows, target_os = "macos")))]
fn write_text_platform(_text: &str) -> Result<()> {
    Err(anyhow!(
        "[MPT_RUNTIME_UNAVAILABLE] 当前平台暂不支持原生写入文本到剪贴板。"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dib_v5_roundtrip_preserves_dimensions_and_alpha() {
        let rgba = vec![
            255, 0, 0, 255, 0, 255, 0, 128, 0, 0, 255, 255, 20, 40, 60, 0,
        ];
        let dib = rgba_to_dib_v5(2, 2, &rgba).unwrap();
        assert_eq!(dib.len(), 124 + 16);
        let (w, h, out) = dib_to_rgba(&dib).unwrap();
        assert_eq!((w, h), (2, 2));
        assert_eq!(out, rgba);
    }

    #[test]
    fn dib_decodes_24bit_and_rejects_corrupt_headers() {
        let mut dib = Vec::new();
        for w in [40u32, 2, 1] {
            dib.extend_from_slice(&w.to_le_bytes());
        }
        dib.extend_from_slice(&[1, 0, 24, 0]);
        for _ in 0..6 {
            dib.extend_from_slice(&0u32.to_le_bytes());
        }
        // Row stride for 2x24bpp is 8 bytes (6 bytes BGR + 2 pad bytes).
        dib.extend_from_slice(&[10, 20, 30, 40, 50, 60, 0, 0]);
        let (w, h, rgba) = dib_to_rgba(&dib).unwrap();
        assert_eq!((w, h), (2, 1));
        assert_eq!(rgba, vec![30, 20, 10, 255, 60, 50, 40, 255]);

        assert!(dib_to_rgba(&[]).is_none());
        assert!(dib_to_rgba(&[99, 0, 0, 0]).is_none());
        assert!(rgba_to_dib_v5(0, 1, &[]).is_err());
    }

    #[test]
    fn png_signature_validation_matches_header() {
        const ONE_BY_ONE_PNG: &[u8] = &[
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, b'I', b'H',
            b'D', b'R', 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00,
            0x00, 0x90, 0x77, 0x53, 0xDE,
        ];
        assert!(has_png_signature(ONE_BY_ONE_PNG));
        assert_eq!(read_png_dimensions(ONE_BY_ONE_PNG).unwrap(), (1, 1));
        assert!(!has_png_signature(b"invalid"));
        assert!(read_png_dimensions(b"invalid").is_err());
    }
}
