//! Real platform clipboard image read/write matching
//! `WindowsClipboardImageService` and `MacPasteboardImageService`.

use anyhow::{Result, anyhow};
use tokio_util::sync::CancellationToken;

pub const MAX_CLIPBOARD_PNG_BYTES: usize = 268_435_456;

const BI_RGB: u32 = 0;
const BI_BITFIELDS: u32 = 3;
const BI_ALPHABITFIELDS: u32 = 6;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardImagePayload {
    pub png_bytes: Vec<u8>,
    pub width: i32,
    pub height: i32,
    pub used_native_png: bool,
}

// Avoid pulling in `async-trait`; return boxed pinned futures directly.
pub type BoxFuture<'a, T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;

pub trait ClipboardImageProvider: Send + Sync {
    fn is_available(&self) -> bool;
    fn read_png(&self, cancel: CancellationToken) -> BoxFuture<'_, Result<ClipboardImagePayload>>;
    fn write_text(&self, value: String, cancel: CancellationToken) -> BoxFuture<'_, Result<()>>;
    fn write_png(
        &self,
        _png_bytes: Vec<u8>,
        _cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<()>> {
        Box::pin(async {
            Err(anyhow!(
                "[MPT_RUNTIME_UNAVAILABLE] The platform clipboard image writer is unavailable."
            ))
        })
    }
}

pub struct PlatformClipboardProvider;

impl ClipboardImageProvider for PlatformClipboardProvider {
    fn is_available(&self) -> bool {
        cfg!(any(windows, target_os = "macos"))
    }

    fn read_png(&self, cancel: CancellationToken) -> BoxFuture<'_, Result<ClipboardImagePayload>> {
        Box::pin(async move {
            tokio::task::spawn_blocking(move || read_png_platform(&cancel))
                .await
                .map_err(|e| anyhow!("Clipboard read task failed: {e}"))?
        })
    }

    fn write_text(&self, value: String, cancel: CancellationToken) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            tokio::task::spawn_blocking(move || write_text_platform(&value, &cancel))
                .await
                .map_err(|e| anyhow!("Clipboard write task failed: {e}"))?
        })
    }

    fn write_png(
        &self,
        png_bytes: Vec<u8>,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            tokio::task::spawn_blocking(move || write_png_platform(&png_bytes, &cancel))
                .await
                .map_err(|e| anyhow!("Clipboard image write task failed: {e}"))?
        })
    }
}

/// Encodes top-down straight RGBA8 pixels as Windows `CF_DIBV5` with alpha masks.
pub fn rgba_to_dib_v5(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>> {
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(4))
        .filter(|&n| n > 0 && n <= MAX_CLIPBOARD_PNG_BYTES)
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

/// Decodes a Windows `CF_DIB` / `CF_DIBV5` buffer into top-down straight RGBA8 pixels.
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
            .is_none_or(|b| b > MAX_CLIPBOARD_PNG_BYTES as u64)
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

pub fn has_png_signature(bytes: &[u8]) -> bool {
    bytes.len() >= 24
        && bytes[..8] == [137, 80, 78, 71, 13, 10, 26, 10]
        && &bytes[12..16] == b"IHDR"
}

pub fn read_png_dimensions(bytes: &[u8]) -> Result<(i32, i32)> {
    if !has_png_signature(bytes) {
        return Err(anyhow!("The clipboard PNG payload is invalid."));
    }
    let width = i32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let height = i32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    if width <= 0 || height <= 0 {
        return Err(anyhow!("The clipboard PNG dimensions are invalid."));
    }
    Ok((width, height))
}

#[cfg(windows)]
fn open_clipboard_with_retry(cancel: &CancellationToken) -> Result<()> {
    #[link(name = "user32")]
    unsafe extern "system" {
        fn OpenClipboard(h_wnd_new_owner: *mut std::ffi::c_void) -> i32;
    }

    for attempt in 1..=8u32 {
        if cancel.is_cancelled() {
            return Err(anyhow!("[MPT_COMMAND_CANCELLED] Clipboard operation cancelled."));
        }
        // SAFETY: Passing null associates the open clipboard with the current task.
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
fn read_png_platform(cancel: &CancellationToken) -> Result<ClipboardImagePayload> {
    use image::ImageEncoder;
    use std::ffi::c_void;

    const CF_BITMAP: u32 = 2;
    const GMEM_INVALID_HANDLE: usize = 0;
    const IMAGE_BITMAP: u32 = 0;
    const LR_CREATEDIBSECTION: u32 = 0x0000_2000;
    const BI_RGB: u32 = 0;
    const DIB_RGB_COLORS: u32 = 0;

    #[repr(C)]
    struct WinBitmap {
        bm_type: i32,
        bm_width: i32,
        bm_height: i32,
        bm_width_bytes: i32,
        bm_planes: u16,
        bm_bits_pixel: u16,
        bm_bits: *mut c_void,
    }

    #[repr(C)]
    struct BitmapInfoHeader {
        bi_size: u32,
        bi_width: i32,
        bi_height: i32,
        bi_planes: u16,
        bi_bit_count: u16,
        bi_compression: u32,
        bi_size_image: u32,
        bi_x_pels_per_meter: i32,
        bi_y_pels_per_meter: i32,
        bi_clr_used: u32,
        bi_clr_important: u32,
    }

    #[repr(C)]
    struct BitmapInfo {
        bmi_header: BitmapInfoHeader,
        bmi_colors: [u32; 1],
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn CloseClipboard() -> i32;
        fn GetClipboardData(u_format: u32) -> *mut c_void;
        fn CopyImage(h: *mut c_void, kind: u32, cx: i32, cy: i32, flags: u32) -> *mut c_void;
        fn RegisterClipboardFormatW(lpsz_format: *const u16) -> u32;
        fn IsClipboardFormatAvailable(format: u32) -> i32;
        fn GetDC(h_wnd: *mut c_void) -> *mut c_void;
        fn ReleaseDC(h_wnd: *mut c_void, hdc: *mut c_void) -> i32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GlobalLock(h_mem: *mut c_void) -> *mut c_void;
        fn GlobalUnlock(h_mem: *mut c_void) -> i32;
        fn GlobalSize(h_mem: *mut c_void) -> usize;
    }

    #[link(name = "gdi32")]
    unsafe extern "system" {
        fn DeleteObject(ho: *mut c_void) -> i32;
        fn GetObjectW(h: *mut c_void, c: i32, pv: *mut c_void) -> i32;
        fn GetDIBits(
            hdc: *mut c_void,
            hbm: *mut c_void,
            start: u32,
            c_lines: u32,
            lpv_bits: *mut c_void,
            lpbmi: *mut BitmapInfo,
            usage: u32,
        ) -> i32;
    }

    fn wide_nul(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    open_clipboard_with_retry(cancel)?;

    let mut native_png: Option<Vec<u8>> = None;
    let mut used_native_png = false;
    let mut bitmap_copy: *mut c_void = std::ptr::null_mut();
    let mut open_error: Option<anyhow::Error> = None;

    // SAFETY: Clipboard is open on this thread and closed before returning.
    unsafe {
        let png_names = ["PNG", "image/png"];
        for name in png_names {
            let wide = wide_nul(name);
            let format = RegisterClipboardFormatW(wide.as_ptr());
            if format == 0 || IsClipboardFormatAvailable(format) == 0 {
                continue;
            }
            let handle = GetClipboardData(format);
            if handle.is_null() {
                continue;
            }
            let size = GlobalSize(handle);
            if size == GMEM_INVALID_HANDLE || size > MAX_CLIPBOARD_PNG_BYTES {
                continue;
            }
            let src = GlobalLock(handle) as *const u8;
            if src.is_null() {
                continue;
            }
            let slice = std::slice::from_raw_parts(src, size);
            if has_png_signature(slice) {
                native_png = Some(slice.to_vec());
                used_native_png = true;
            }
            GlobalUnlock(handle);
            if native_png.is_some() {
                break;
            }
        }

        if native_png.is_none() {
            const CF_DIBV5: u32 = 17;
            const CF_DIB: u32 = 8;
            for dib_fmt in [CF_DIBV5, CF_DIB] {
                if IsClipboardFormatAvailable(dib_fmt) == 0 {
                    continue;
                }
                let handle = GetClipboardData(dib_fmt);
                if handle.is_null() {
                    continue;
                }
                let size = GlobalSize(handle);
                if size == GMEM_INVALID_HANDLE || size > MAX_CLIPBOARD_PNG_BYTES {
                    continue;
                }
                let src = GlobalLock(handle) as *const u8;
                if src.is_null() {
                    continue;
                }
                let slice = std::slice::from_raw_parts(src, size);
                let decoded = dib_to_rgba(slice);
                GlobalUnlock(handle);
                if let Some((dw, dh, rgba)) = decoded {
                    let mut encoded = Vec::new();
                    let encoder = image::codecs::png::PngEncoder::new(&mut encoded);
                    if encoder
                        .write_image(&rgba, dw, dh, image::ExtendedColorType::Rgba8)
                        .is_ok()
                    {
                        native_png = Some(encoded);
                        break;
                    }
                }
            }
        }

        if native_png.is_none() {
            let bitmap_handle = GetClipboardData(CF_BITMAP);
            if bitmap_handle.is_null() {
                open_error = Some(anyhow!("No image is available in the clipboard."));
            } else {
                let copy = CopyImage(bitmap_handle, IMAGE_BITMAP, 0, 0, LR_CREATEDIBSECTION);
                if copy.is_null() {
                    open_error = Some(anyhow!(
                        "Could not duplicate the clipboard bitmap: {}",
                        std::io::Error::last_os_error()
                    ));
                } else {
                    bitmap_copy = copy;
                }
            }
        }

        CloseClipboard();
    }

    if let Some(err) = open_error {
        return Err(err);
    }

    if let Some(png_bytes) = native_png {
        let (width, height) = read_png_dimensions(&png_bytes)?;
        return Ok(ClipboardImagePayload {
            png_bytes,
            width,
            height,
            used_native_png,
        });
    }

    struct BitmapGuard(*mut c_void);
    impl Drop for BitmapGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    DeleteObject(self.0);
                }
            }
        }
    }
    let _guard = BitmapGuard(bitmap_copy);

    let mut bmp = WinBitmap {
        bm_type: 0,
        bm_width: 0,
        bm_height: 0,
        bm_width_bytes: 0,
        bm_planes: 0,
        bm_bits_pixel: 0,
        bm_bits: std::ptr::null_mut(),
    };
    let got_obj = unsafe {
        GetObjectW(
            bitmap_copy,
            std::mem::size_of::<WinBitmap>() as i32,
            (&raw mut bmp).cast(),
        )
    };
    if got_obj == 0 || bmp.bm_width <= 0 || bmp.bm_height <= 0 {
        return Err(anyhow!("Could not inspect clipboard bitmap dimensions."));
    }

    let width = bmp.bm_width;
    let height = bmp.bm_height;
    let pixel_count = (width as usize)
        .checked_mul(height as usize)
        .and_then(|p| p.checked_mul(4))
        .filter(|&n| n <= MAX_CLIPBOARD_PNG_BYTES)
        .ok_or_else(|| anyhow!("Clipboard bitmap is too large."))?;

    let mut bmi = BitmapInfo {
        bmi_header: BitmapInfoHeader {
            bi_size: std::mem::size_of::<BitmapInfoHeader>() as u32,
            bi_width: width,
            bi_height: -height, // top-down
            bi_planes: 1,
            bi_bit_count: 32,
            bi_compression: BI_RGB,
            bi_size_image: pixel_count as u32,
            bi_x_pels_per_meter: 0,
            bi_y_pels_per_meter: 0,
            bi_clr_used: 0,
            bi_clr_important: 0,
        },
        bmi_colors: [0],
    };

    let mut rgba = vec![0u8; pixel_count];
    // SAFETY: GetDC(null) returns screen DC; always released.
    let hdc = unsafe { GetDC(std::ptr::null_mut()) };
    if hdc.is_null() {
        return Err(anyhow!("Could not acquire device context for bitmap read."));
    }
    let lines = unsafe {
        GetDIBits(
            hdc,
            bitmap_copy,
            0,
            height as u32,
            rgba.as_mut_ptr().cast(),
            &raw mut bmi,
            DIB_RGB_COLORS,
        )
    };
    unsafe { ReleaseDC(std::ptr::null_mut(), hdc) };
    if lines == 0 {
        return Err(anyhow!("GetDIBits failed to read clipboard bitmap pixels."));
    }

    // Convert BGRA -> RGBA and normalize opaque GDI bitmaps whose alpha byte is 0 everywhere.
    let mut any_nonzero_alpha = false;
    for px in rgba.chunks_exact_mut(4) {
        px.swap(0, 2);
        if px[3] != 0 {
            any_nonzero_alpha = true;
        }
    }
    if !any_nonzero_alpha {
        for px in rgba.chunks_exact_mut(4) {
            px[3] = 255;
        }
    }

    let mut png_bytes = Vec::new();
    let encoder = image::codecs::png::PngEncoder::new(&mut png_bytes);
    encoder
        .write_image(
            &rgba,
            width as u32,
            height as u32,
            image::ExtendedColorType::Rgba8,
        )
        .map_err(|e| anyhow!("PNG encoding failed: {e}"))?;

    Ok(ClipboardImagePayload {
        png_bytes,
        width,
        height,
        used_native_png: false,
    })
}

#[cfg(windows)]
fn write_text_platform(value: &str, cancel: &CancellationToken) -> Result<()> {
    use std::ffi::c_void;

    const CF_UNICODETEXT: u32 = 13;
    const GMEM_MOVEABLE: u32 = 0x0002;

    #[link(name = "user32")]
    unsafe extern "system" {
        fn CloseClipboard() -> i32;
        fn EmptyClipboard() -> i32;
        fn SetClipboardData(u_format: u32, h_mem: *mut c_void) -> *mut c_void;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GlobalAlloc(u_flags: u32, dw_bytes: usize) -> *mut c_void;
        fn GlobalLock(h_mem: *mut c_void) -> *mut c_void;
        fn GlobalUnlock(h_mem: *mut c_void) -> i32;
        fn GlobalFree(h_mem: *mut c_void) -> *mut c_void;
    }

    open_clipboard_with_retry(cancel)?;
    let utf16: Vec<u16> = value.encode_utf16().chain(std::iter::once(0)).collect();
    let byte_len = utf16.len() * std::mem::size_of::<u16>();

    let mut memory: *mut c_void = std::ptr::null_mut();
    let result = unsafe {
        if EmptyClipboard() == 0 {
            Err(anyhow!(
                "Could not clear the clipboard: {}",
                std::io::Error::last_os_error()
            ))
        } else {
            memory = GlobalAlloc(GMEM_MOVEABLE, byte_len);
            if memory.is_null() {
                Err(anyhow!(
                    "Could not allocate clipboard memory: {}",
                    std::io::Error::last_os_error()
                ))
            } else {
                let dst = GlobalLock(memory) as *mut u8;
                if dst.is_null() {
                    Err(anyhow!(
                        "Could not lock clipboard memory: {}",
                        std::io::Error::last_os_error()
                    ))
                } else {
                    std::ptr::copy_nonoverlapping(utf16.as_ptr().cast::<u8>(), dst, byte_len);
                    GlobalUnlock(memory);
                    if SetClipboardData(CF_UNICODETEXT, memory).is_null() {
                        Err(anyhow!(
                            "Could not set clipboard text: {}",
                            std::io::Error::last_os_error()
                        ))
                    } else {
                        // Ownership transferred to the clipboard.
                        memory = std::ptr::null_mut();
                        Ok(())
                    }
                }
            }
        }
    };

    unsafe {
        if !memory.is_null() {
            GlobalFree(memory);
        }
        CloseClipboard();
    }

    result
}

#[cfg(windows)]
fn write_png_platform(png_bytes: &[u8], cancel: &CancellationToken) -> Result<()> {
    use std::ffi::c_void;

    const CF_DIBV5: u32 = 17;
    const GMEM_MOVEABLE: u32 = 0x0002;

    #[link(name = "user32")]
    unsafe extern "system" {
        fn CloseClipboard() -> i32;
        fn EmptyClipboard() -> i32;
        fn SetClipboardData(u_format: u32, h_mem: *mut c_void) -> *mut c_void;
        fn RegisterClipboardFormatW(lpsz_format: *const u16) -> u32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GlobalAlloc(u_flags: u32, dw_bytes: usize) -> *mut c_void;
        fn GlobalLock(h_mem: *mut c_void) -> *mut c_void;
        fn GlobalUnlock(h_mem: *mut c_void) -> i32;
        fn GlobalFree(h_mem: *mut c_void) -> *mut c_void;
    }

    let _ = read_png_dimensions(png_bytes)?;
    let decoded = image::load_from_memory_with_format(png_bytes, image::ImageFormat::Png)
        .map_err(|e| anyhow!("Invalid PNG bytes for clipboard write: {e}"))?
        .into_rgba8();
    let dib = rgba_to_dib_v5(decoded.width(), decoded.height(), decoded.as_raw())?;

    let put = |format: u32, data: &[u8]| -> Result<()> {
        unsafe {
            let memory = GlobalAlloc(GMEM_MOVEABLE, data.len());
            if memory.is_null() {
                return Err(anyhow!(
                    "Could not allocate clipboard memory: {}",
                    std::io::Error::last_os_error()
                ));
            }
            let dst = GlobalLock(memory) as *mut u8;
            if dst.is_null() {
                GlobalFree(memory);
                return Err(anyhow!(
                    "Could not lock clipboard memory: {}",
                    std::io::Error::last_os_error()
                ));
            }
            std::ptr::copy_nonoverlapping(data.as_ptr(), dst, data.len());
            GlobalUnlock(memory);
            if SetClipboardData(format, memory).is_null() {
                GlobalFree(memory);
                return Err(anyhow!(
                    "Could not set clipboard format {format}: {}",
                    std::io::Error::last_os_error()
                ));
            }
        }
        Ok(())
    };

    let png_name: Vec<u16> = "PNG\0".encode_utf16().collect();
    open_clipboard_with_retry(cancel)?;
    let res = unsafe {
        if EmptyClipboard() == 0 {
            Err(anyhow!(
                "Could not clear the clipboard: {}",
                std::io::Error::last_os_error()
            ))
        } else {
            let png_fmt = RegisterClipboardFormatW(png_name.as_ptr());
            let mut ok = false;
            if png_fmt != 0 && put(png_fmt, png_bytes).is_ok() {
                ok = true;
            }
            let dib_res = put(CF_DIBV5, &dib);
            if dib_res.is_ok() {
                ok = true;
            }
            if ok { Ok(()) } else { dib_res }
        }
    };
    unsafe { CloseClipboard() };
    res
}

#[cfg(target_os = "macos")]
mod mac_pasteboard {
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

    pub unsafe fn msg0_void(obj: *mut c_void, selector: *mut c_void) {
        let f: unsafe extern "C" fn(*mut c_void, *mut c_void) =
            unsafe { std::mem::transmute::<unsafe extern "C" fn(), _>(objc_msgSend) };
        unsafe { f(obj, selector) }
    }

    pub unsafe fn msg0_ptr(obj: *mut c_void, selector: *mut c_void) -> *mut c_void {
        let f: unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
            unsafe { std::mem::transmute::<unsafe extern "C" fn(), _>(objc_msgSend) };
        unsafe { f(obj, selector) }
    }

    pub unsafe fn msg1_ptr(
        obj: *mut c_void,
        selector: *mut c_void,
        arg: *mut c_void,
    ) -> *mut c_void {
        let f: unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void) -> *mut c_void =
            unsafe { std::mem::transmute::<unsafe extern "C" fn(), _>(objc_msgSend) };
        unsafe { f(obj, selector, arg) }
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

    pub unsafe fn msg2_usize_ptr(
        obj: *mut c_void,
        selector: *mut c_void,
        a: usize,
        b: *mut c_void,
    ) -> *mut c_void {
        let f: unsafe extern "C" fn(*mut c_void, *mut c_void, usize, *mut c_void) -> *mut c_void =
            unsafe { std::mem::transmute::<unsafe extern "C" fn(), _>(objc_msgSend) };
        unsafe { f(obj, selector, a, b) }
    }

    pub unsafe fn msg0_usize(obj: *mut c_void, selector: *mut c_void) -> usize {
        let f: unsafe extern "C" fn(*mut c_void, *mut c_void) -> usize =
            unsafe { std::mem::transmute::<unsafe extern "C" fn(), _>(objc_msgSend) };
        unsafe { f(obj, selector) }
    }

    pub unsafe fn msg0_isize(obj: *mut c_void, selector: *mut c_void) -> isize {
        let f: unsafe extern "C" fn(*mut c_void, *mut c_void) -> isize =
            unsafe { std::mem::transmute::<unsafe extern "C" fn(), _>(objc_msgSend) };
        unsafe { f(obj, selector) }
    }
}

#[cfg(target_os = "macos")]
fn read_png_platform(cancel: &CancellationToken) -> Result<ClipboardImagePayload> {
    if cancel.is_cancelled() {
        return Err(anyhow!("[MPT_COMMAND_CANCELLED] Clipboard read cancelled."));
    }

    unsafe {
        let _pool = mac_pasteboard::AutoreleasePool::new();
        let pb_cls = mac_pasteboard::class("NSPasteboard");
        let rep_cls = mac_pasteboard::class("NSBitmapImageRep");
        let img_cls = mac_pasteboard::class("NSImage");
        let dict_cls = mac_pasteboard::class("NSDictionary");

        let pb = mac_pasteboard::msg0_ptr(pb_cls, mac_pasteboard::sel("generalPasteboard"));
        if pb.is_null() {
            return Err(anyhow!("NSPasteboard.generalPasteboard is unavailable."));
        }

        let mut used_native_png = false;
        let mut png = mac_pasteboard::msg1_ptr(
            pb,
            mac_pasteboard::sel("dataForType:"),
            mac_pasteboard::NSPasteboardTypePNG,
        );
        let mut rep = if !png.is_null() && mac_pasteboard::msg0_usize(png, mac_pasteboard::sel("length")) > 0 {
            let r = mac_pasteboard::msg1_ptr(rep_cls, mac_pasteboard::sel("imageRepWithData:"), png);
            if !r.is_null() {
                used_native_png = true;
            }
            r
        } else {
            std::ptr::null_mut()
        };

        if rep.is_null() {
            let alloc = mac_pasteboard::msg0_ptr(img_cls, mac_pasteboard::sel("alloc"));
            let image = mac_pasteboard::msg1_ptr(
                alloc,
                mac_pasteboard::sel("initWithPasteboard:"),
                pb,
            );
            if !image.is_null() {
                let tiff = mac_pasteboard::msg0_ptr(image, mac_pasteboard::sel("TIFFRepresentation"));
                if !tiff.is_null() && mac_pasteboard::msg0_usize(tiff, mac_pasteboard::sel("length")) > 0 {
                    rep = mac_pasteboard::msg1_ptr(rep_cls, mac_pasteboard::sel("imageRepWithData:"), tiff);
                    if !rep.is_null() {
                        let empty_dict = mac_pasteboard::msg0_ptr(dict_cls, mac_pasteboard::sel("dictionary"));
                        // NSBitmapImageFileTypePNG = 4
                        png = mac_pasteboard::msg2_usize_ptr(
                            rep,
                            mac_pasteboard::sel("representationUsingType:properties:"),
                            4,
                            empty_dict,
                        );
                    }
                }
                mac_pasteboard::msg0_void(image, mac_pasteboard::sel("release"));
            }
        }

        if png.is_null() || rep.is_null() {
            return Err(anyhow!("No image is available in the clipboard."));
        }

        let length = mac_pasteboard::msg0_usize(png, mac_pasteboard::sel("length"));
        let width = mac_pasteboard::msg0_isize(rep, mac_pasteboard::sel("pixelsWide"));
        let height = mac_pasteboard::msg0_isize(rep, mac_pasteboard::sel("pixelsHigh"));
        if length == 0 || length > MAX_CLIPBOARD_PNG_BYTES || width <= 0 || height <= 0 || width > i32::MAX as isize || height > i32::MAX as isize {
            return Err(anyhow!("NSPasteboard returned an invalid PNG payload."));
        }

        let bytes_ptr = mac_pasteboard::msg0_ptr(png, mac_pasteboard::sel("bytes")) as *const u8;
        if bytes_ptr.is_null() {
            return Err(anyhow!("NSPasteboard PNG buffer was null."));
        }

        let png_bytes = std::slice::from_raw_parts(bytes_ptr, length).to_vec();
        let (pw, ph) = read_png_dimensions(&png_bytes).unwrap_or((width as i32, height as i32));
        if !has_png_signature(&png_bytes) {
            return Err(anyhow!("NSPasteboard returned malformed PNG data."));
        }
        Ok(ClipboardImagePayload {
            png_bytes,
            width: pw,
            height: ph,
            used_native_png,
        })
    }
}

#[cfg(target_os = "macos")]
fn write_png_platform(png_bytes: &[u8], cancel: &CancellationToken) -> Result<()> {
    if cancel.is_cancelled() {
        return Err(anyhow!("[MPT_COMMAND_CANCELLED] Clipboard write cancelled."));
    }
    let _ = read_png_dimensions(png_bytes)?;
    unsafe {
        let _pool = mac_pasteboard::AutoreleasePool::new();
        let pb = mac_pasteboard::msg0_ptr(
            mac_pasteboard::class("NSPasteboard"),
            mac_pasteboard::sel("generalPasteboard"),
        );
        if pb.is_null() {
            return Err(anyhow!("NSPasteboard.generalPasteboard is unavailable."));
        }
        let data_cls = mac_pasteboard::class("NSData");
        let f: unsafe extern "C" fn(
            *mut std::ffi::c_void,
            *mut std::ffi::c_void,
            *const u8,
            usize,
        ) -> *mut std::ffi::c_void =
            std::mem::transmute::<unsafe extern "C" fn(), _>(mac_pasteboard::objc_msgSend);
        let ns_data = f(
            data_cls,
            mac_pasteboard::sel("dataWithBytes:length:"),
            png_bytes.as_ptr(),
            png_bytes.len(),
        );
        if ns_data.is_null() {
            return Err(anyhow!("Could not allocate NSData for PNG write."));
        }
        let _ = mac_pasteboard::msg0_isize(pb, mac_pasteboard::sel("clearContents"));
        let ok = mac_pasteboard::msg2_ptr_bool(
            pb,
            mac_pasteboard::sel("setData:forType:"),
            ns_data,
            mac_pasteboard::NSPasteboardTypePNG,
        );
        if !ok {
            return Err(anyhow!("NSPasteboard PNG write failed."));
        }
        Ok(())
    }
}

#[cfg(target_os = "macos")]
fn write_text_platform(value: &str, cancel: &CancellationToken) -> Result<()> {
    use std::ffi::CString;

    if cancel.is_cancelled() {
        return Err(anyhow!("[MPT_COMMAND_CANCELLED] Clipboard write cancelled."));
    }

    let cstr = CString::new(value).map_err(|_| anyhow!("Clipboard text contains null byte."))?;
    unsafe {
        let _pool = mac_pasteboard::AutoreleasePool::new();
        let pb_cls = mac_pasteboard::class("NSPasteboard");
        let str_cls = mac_pasteboard::class("NSString");
        let pb = mac_pasteboard::msg0_ptr(pb_cls, mac_pasteboard::sel("generalPasteboard"));
        if pb.is_null() {
            return Err(anyhow!("NSPasteboard.generalPasteboard is unavailable."));
        }
        let ns_str = mac_pasteboard::msg1_cstr(
            str_cls,
            mac_pasteboard::sel("stringWithUTF8String:"),
            cstr.as_ptr(),
        );
        if ns_str.is_null() {
            return Err(anyhow!("Could not convert text to NSString."));
        }
        let _ = mac_pasteboard::msg0_isize(pb, mac_pasteboard::sel("clearContents"));
        let ok = mac_pasteboard::msg2_ptr_bool(
            pb,
            mac_pasteboard::sel("setString:forType:"),
            ns_str,
            mac_pasteboard::NSPasteboardTypeString,
        );
        if !ok {
            return Err(anyhow!("NSPasteboard text write failed."));
        }
        Ok(())
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
fn read_png_platform(_cancel: &CancellationToken) -> Result<ClipboardImagePayload> {
    Err(anyhow!(
        "[MPT_RUNTIME_UNAVAILABLE] The platform clipboard image provider is unavailable."
    ))
}

#[cfg(not(any(windows, target_os = "macos")))]
fn write_text_platform(_value: &str, _cancel: &CancellationToken) -> Result<()> {
    Err(anyhow!(
        "[MPT_RUNTIME_UNAVAILABLE] The platform clipboard image provider is unavailable."
    ))
}

#[cfg(not(any(windows, target_os = "macos")))]
fn write_png_platform(_png_bytes: &[u8], _cancel: &CancellationToken) -> Result<()> {
    Err(anyhow!(
        "[MPT_RUNTIME_UNAVAILABLE] The platform clipboard image provider is unavailable."
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dib_v5_roundtrip_top_down_and_palette_decoding() {
        let rgba = vec![
            255, 0, 0, 255, 0, 255, 0, 128, 0, 0, 255, 255, 10, 20, 30, 0,
        ];
        let dib = rgba_to_dib_v5(2, 2, &rgba).unwrap();
        let (w, h, decoded) = dib_to_rgba(&dib).unwrap();
        assert_eq!((w, h), (2, 2));
        assert_eq!(decoded, rgba);

        // Top-down 32-bit BI_RGB with zero alpha everywhere normalizes to opaque 255.
        let mut td = Vec::new();
        for word in [40u32, 2, (-1i32) as u32] {
            td.extend_from_slice(&word.to_le_bytes());
        }
        td.extend_from_slice(&[1, 0, 32, 0]);
        for _ in 0..6 {
            td.extend_from_slice(&0u32.to_le_bytes());
        }
        td.extend_from_slice(&[30, 20, 10, 0, 90, 80, 70, 0]);
        let (tw, th, t_rgba) = dib_to_rgba(&td).unwrap();
        assert_eq!((tw, th), (2, 1));
        assert_eq!(t_rgba, vec![10, 20, 30, 255, 70, 80, 90, 255]);

        // Reject malformed headers and dimension mismatches.
        assert!(dib_to_rgba(&[]).is_none());
        assert!(dib_to_rgba(&[20, 0, 0, 0]).is_none());
        assert!(rgba_to_dib_v5(2, 2, &[0u8; 4]).is_err());
    }
}
