//! Product tray icon sources, bounds-checked ICO parsing, procedural product icon rendering,
//! and RAII Win32 `HICON` ownership.

use std::path::PathBuf;

use crate::error::PlatformError;

const MAX_RGBA_DIMENSION: u32 = 512;

/// Icon source displayed in the Windows notification area.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum TrayIcon {
    /// Procedural MyPowerTools rounded badge icon rendered directly in Rust.
    #[default]
    ProductDefault,
    /// Standard Windows `IDI_APPLICATION` fallback icon.
    SystemDefault,
    /// `.ico` file loaded from disk via `LoadImageW`.
    File(PathBuf),
    /// In-memory `.ico` container bytes parsed with bounds checks and loaded via
    /// `CreateIconFromResourceEx`.
    IcoBytes(Vec<u8>),
    /// Straight-alpha RGBA8888 pixels (`pixels.len() == width * height * 4`).
    Rgba {
        width: u32,
        height: u32,
        pixels: Vec<u8>,
    },
}

/// Validated image entry parsed from a Windows `.ico` container.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IcoEntry<'a> {
    pub width: u32,
    pub height: u32,
    pub bit_count: u16,
    pub data: &'a [u8],
}

/// Parses all image entries in a Windows `.ico` container without panicking on truncated input.
pub fn parse_ico_entries(bytes: &[u8]) -> Result<Vec<IcoEntry<'_>>, PlatformError> {
    if bytes.len() < 6 {
        return Err(PlatformError::Protocol(
            "ICO header is shorter than 6 bytes.".to_owned(),
        ));
    }
    let reserved = u16::from_le_bytes([bytes[0], bytes[1]]);
    let icon_type = u16::from_le_bytes([bytes[2], bytes[3]]);
    let count = u16::from_le_bytes([bytes[4], bytes[5]]) as usize;
    if reserved != 0 || icon_type != 1 || count == 0 {
        return Err(PlatformError::Protocol(
            "ICO header does not describe a valid icon directory.".to_owned(),
        ));
    }

    let table_end = 6usize
        .checked_add(count.checked_mul(16).ok_or_else(|| {
            PlatformError::Protocol("ICO directory size overflows usize.".to_owned())
        })?)
        .ok_or_else(|| PlatformError::Protocol("ICO directory end overflows usize.".to_owned()))?;
    if bytes.len() < table_end {
        return Err(PlatformError::Protocol(
            "ICO directory entries are truncated.".to_owned(),
        ));
    }

    let mut entries = Vec::with_capacity(count);
    for index in 0..count {
        let base = 6 + index * 16;
        let width = if bytes[base] == 0 {
            256
        } else {
            u32::from(bytes[base])
        };
        let height = if bytes[base + 1] == 0 {
            256
        } else {
            u32::from(bytes[base + 1])
        };
        let bit_count = u16::from_le_bytes([bytes[base + 6], bytes[base + 7]]);
        let size = u32::from_le_bytes([
            bytes[base + 8],
            bytes[base + 9],
            bytes[base + 10],
            bytes[base + 11],
        ]) as usize;
        let offset = u32::from_le_bytes([
            bytes[base + 12],
            bytes[base + 13],
            bytes[base + 14],
            bytes[base + 15],
        ]) as usize;

        if size == 0 {
            return Err(PlatformError::Protocol(
                "ICO entry has zero byte length.".to_owned(),
            ));
        }
        let end = offset
            .checked_add(size)
            .ok_or_else(|| PlatformError::Protocol("ICO entry range overflows usize.".to_owned()))?;
        if end > bytes.len() {
            return Err(PlatformError::Protocol(
                "ICO entry extends past end of buffer.".to_owned(),
            ));
        }

        entries.push(IcoEntry {
            width,
            height,
            bit_count,
            data: &bytes[offset..end],
        });
    }

    Ok(entries)
}

/// Selects the best ICO entry for `target_px`: prefers the smallest size `>= target_px`,
/// falling back to the largest available entry; breaks ties by highest bit depth.
pub fn select_best_ico_entry<'a>(
    entries: &'a [IcoEntry<'a>],
    target_px: u32,
) -> Option<&'a IcoEntry<'a>> {
    entries.iter().max_by_key(|entry| {
        let size = entry.width.max(entry.height);
        if size >= target_px {
            // Prefer entries >= target_px, closest to target_px first.
            (1u8, u32::MAX - (size - target_px), entry.bit_count)
        } else {
            // Otherwise prefer the largest smaller entry.
            (0u8, size, entry.bit_count)
        }
    })
}

/// Validates straight-alpha RGBA dimensions and pixel byte count.
pub fn validate_rgba(width: u32, height: u32, pixels: &[u8]) -> Result<(), PlatformError> {
    if width == 0 || height == 0 || width > MAX_RGBA_DIMENSION || height > MAX_RGBA_DIMENSION {
        return Err(PlatformError::Validation(format!(
            "Tray icon dimensions must be within 1..={MAX_RGBA_DIMENSION} (got {width}x{height})."
        )));
    }
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| PlatformError::Validation("Tray icon byte size overflows.".to_owned()))?;
    if pixels.len() != expected {
        return Err(PlatformError::Validation(format!(
            "Tray icon pixel buffer must contain {expected} RGBA bytes (got {}).",
            pixels.len()
        )));
    }
    Ok(())
}

/// Renders the procedural MyPowerTools product tray icon as straight-alpha RGBA8888 pixels.
///
/// Draws a dark-slate rounded badge with a cyan/blue border highlight and a geometric "M" mark,
/// ensuring a recognizable product icon even when no external `.ico` path is supplied.
pub fn render_product_icon_rgba(size: u32) -> Vec<u8> {
    let size = size.clamp(16, 128);
    let mut pixels = vec![0u8; (size * size * 4) as usize];
    let inv = 1.0f32 / size as f32;

    for y in 0..size {
        for x in 0..size {
            let nx = (x as f32 + 0.5) * inv;
            let ny = (y as f32 + 0.5) * inv;

            let badge_alpha = rounded_rect_coverage(nx, ny, 0.06, 0.06, 0.88, 0.88, 0.22, inv);
            if badge_alpha <= 0.0 {
                continue;
            }

            // Vertical slate gradient with a subtle cyan top accent.
            let t = ny.clamp(0.0, 1.0);
            let mut r = 20.0 + t * 8.0;
            let mut g = 31.0 + t * 14.0;
            let mut b = 48.0 + t * 24.0;

            let inner_alpha = rounded_rect_coverage(nx, ny, 0.11, 0.11, 0.78, 0.78, 0.17, inv);
            let border = (badge_alpha - inner_alpha).clamp(0.0, 1.0);
            if border > 0.0 {
                let mix = (border / badge_alpha).clamp(0.0, 1.0);
                r = r * (1.0 - mix) + 56.0 * mix;
                g = g * (1.0 - mix) + 189.0 * mix;
                b = b * (1.0 - mix) + 248.0 * mix;
            }

            // Crisp geometric "M" monogram composed of four thick rounded capsules.
            let stroke = 0.072;
            let d_left = dist_to_segment(nx, ny, 0.27, 0.72, 0.27, 0.29);
            let d_diag_l = dist_to_segment(nx, ny, 0.27, 0.29, 0.50, 0.56);
            let d_diag_r = dist_to_segment(nx, ny, 0.50, 0.56, 0.73, 0.29);
            let d_right = dist_to_segment(nx, ny, 0.73, 0.29, 0.73, 0.72);
            let d = d_left.min(d_diag_l).min(d_diag_r).min(d_right);
            let glyph_alpha = ((stroke - d) / inv + 0.5).clamp(0.0, 1.0);
            if glyph_alpha > 0.0 {
                let gr = 240.0;
                let gg = 249.0;
                let gb = 255.0;
                r = r * (1.0 - glyph_alpha) + gr * glyph_alpha;
                g = g * (1.0 - glyph_alpha) + gg * glyph_alpha;
                b = b * (1.0 - glyph_alpha) + gb * glyph_alpha;
            }

            let idx = ((y * size + x) * 4) as usize;
            pixels[idx] = r.round().clamp(0.0, 255.0) as u8;
            pixels[idx + 1] = g.round().clamp(0.0, 255.0) as u8;
            pixels[idx + 2] = b.round().clamp(0.0, 255.0) as u8;
            pixels[idx + 3] = (badge_alpha * 255.0).round().clamp(0.0, 255.0) as u8;
        }
    }

    pixels
}

fn rounded_rect_coverage(
    px: f32,
    py: f32,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    radius: f32,
    aa: f32,
) -> f32 {
    let cx = x + w * 0.5;
    let cy = y + h * 0.5;
    let qx = (px - cx).abs() - (w * 0.5 - radius);
    let qy = (py - cy).abs() - (h * 0.5 - radius);
    let ox = qx.max(0.0);
    let oy = qy.max(0.0);
    let outside = (ox * ox + oy * oy).sqrt();
    let inside = qx.max(qy).min(0.0);
    let sdf = outside + inside - radius;
    (0.5 - sdf / aa).clamp(0.0, 1.0)
}

fn dist_to_segment(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let vx = bx - ax;
    let vy = by - ay;
    let wx = px - ax;
    let wy = py - ay;
    let len_sq = vx * vx + vy * vy;
    let t = if len_sq > 0.0 {
        ((wx * vx + wy * vy) / len_sq).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let dx = px - (ax + vx * t);
    let dy = py - (ay + vy * t);
    (dx * dx + dy * dy).sqrt()
}

#[cfg(windows)]
pub(crate) struct OwnedIcon {
    handle: windows_sys::Win32::UI::WindowsAndMessaging::HICON,
    owned: bool,
}

#[cfg(windows)]
impl OwnedIcon {
    pub(crate) fn as_raw(&self) -> windows_sys::Win32::UI::WindowsAndMessaging::HICON {
        self.handle
    }
}

#[cfg(windows)]
impl Drop for OwnedIcon {
    fn drop(&mut self) {
        if self.owned && !self.handle.is_null() {
            unsafe {
                windows_sys::Win32::UI::WindowsAndMessaging::DestroyIcon(self.handle);
            }
        }
    }
}

#[cfg(windows)]
pub(crate) fn create_hicon(icon: &TrayIcon) -> Result<OwnedIcon, PlatformError> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSMICON};

    let system_small = unsafe { GetSystemMetrics(SM_CXSMICON) };
    let target_px = if system_small > 0 {
        (system_small as u32).clamp(16, 64)
    } else {
        32
    };

    match icon {
        TrayIcon::ProductDefault => {
            let pixels = render_product_icon_rgba(target_px);
            create_hicon_from_rgba(target_px, target_px, &pixels).or_else(|_| load_system_default())
        }
        TrayIcon::SystemDefault => load_system_default(),
        TrayIcon::File(path) => load_icon_from_file(path),
        TrayIcon::IcoBytes(bytes) => load_icon_from_bytes(bytes, target_px),
        TrayIcon::Rgba {
            width,
            height,
            pixels,
        } => create_hicon_from_rgba(*width, *height, pixels),
    }
}

#[cfg(windows)]
fn load_system_default() -> Result<OwnedIcon, PlatformError> {
    use std::ptr;
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::UI::WindowsAndMessaging::{IDI_APPLICATION, LoadIconW};

    let handle = unsafe { LoadIconW(ptr::null_mut(), IDI_APPLICATION) };
    if handle.is_null() {
        return Err(PlatformError::os("LoadIconW", unsafe { GetLastError() }));
    }
    Ok(OwnedIcon {
        handle,
        owned: false,
    })
}

#[cfg(windows)]
fn load_icon_from_file(path: &std::path::Path) -> Result<OwnedIcon, PlatformError> {
    use std::ptr;
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        IMAGE_ICON, LR_DEFAULTSIZE, LR_LOADFROMFILE, LoadImageW,
    };
    use crate::wide::{has_interior_nul, to_wide_null};

    let path_str = path.to_str().ok_or_else(|| {
        PlatformError::Validation("Tray icon path contains non-UTF-8 characters.".to_owned())
    })?;
    if path_str.trim().is_empty() || has_interior_nul(path_str) {
        return Err(PlatformError::Validation(
            "Tray icon path is empty or contains NUL characters.".to_owned(),
        ));
    }
    let wide = to_wide_null(path_str);
    let handle = unsafe {
        LoadImageW(
            ptr::null_mut(),
            wide.as_ptr(),
            IMAGE_ICON,
            0,
            0,
            LR_LOADFROMFILE | LR_DEFAULTSIZE,
        )
    };
    if handle.is_null() {
        return Err(PlatformError::os("LoadImageW", unsafe { GetLastError() }));
    }
    Ok(OwnedIcon {
        handle,
        owned: true,
    })
}

#[cfg(windows)]
fn load_icon_from_bytes(bytes: &[u8], target_px: u32) -> Result<OwnedIcon, PlatformError> {
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::UI::WindowsAndMessaging::{CreateIconFromResourceEx, LR_DEFAULTCOLOR};

    let entries = parse_ico_entries(bytes)?;
    let selected = select_best_ico_entry(&entries, target_px).ok_or_else(|| {
        PlatformError::Protocol("ICO container contains no image entries.".to_owned())
    })?;
    let data_len = u32::try_from(selected.data.len())
        .map_err(|_| PlatformError::Protocol("ICO entry exceeds 4 GiB.".to_owned()))?;
    let handle = unsafe {
        CreateIconFromResourceEx(
            selected.data.as_ptr(),
            data_len,
            1,
            0x0003_0000,
            target_px as i32,
            target_px as i32,
            LR_DEFAULTCOLOR,
        )
    };
    if handle.is_null() {
        return Err(PlatformError::os("CreateIconFromResourceEx", unsafe {
            GetLastError()
        }));
    }
    Ok(OwnedIcon {
        handle,
        owned: true,
    })
}

#[cfg(windows)]
fn create_hicon_from_rgba(
    width: u32,
    height: u32,
    pixels: &[u8],
) -> Result<OwnedIcon, PlatformError> {
    use std::ffi::c_void;
    use std::mem::{size_of, zeroed};
    use std::ptr;
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateDIBSection, DIB_RGB_COLORS,
        DeleteObject,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{CreateIconIndirect, ICONINFO};

    validate_rgba(width, height, pixels)?;

    let mut bmi: BITMAPINFO = unsafe { zeroed() };
    bmi.bmiHeader = BITMAPINFOHEADER {
        biSize: size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: width as i32,
        biHeight: -(height as i32), // Top-down scanlines.
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB,
        biSizeImage: (width * height * 4),
        biXPelsPerMeter: 0,
        biYPelsPerMeter: 0,
        biClrUsed: 0,
        biClrImportant: 0,
    };

    let mut bits_ptr: *mut c_void = ptr::null_mut();
    let color_bitmap =
        unsafe { CreateDIBSection(ptr::null_mut(), &bmi, DIB_RGB_COLORS, &mut bits_ptr, ptr::null_mut(), 0) };
    if color_bitmap.is_null() || bits_ptr.is_null() {
        let code = unsafe { GetLastError() };
        if !color_bitmap.is_null() {
            unsafe {
                DeleteObject(color_bitmap);
            }
        }
        return Err(PlatformError::os("CreateDIBSection", code));
    }

    // Copy straight-alpha RGBA into BGRA layout expected by 32-bpp Win32 icons.
    let dst = unsafe { std::slice::from_raw_parts_mut(bits_ptr.cast::<u8>(), pixels.len()) };
    for (src_px, dst_px) in pixels.chunks_exact(4).zip(dst.chunks_exact_mut(4)) {
        dst_px[0] = src_px[2]; // B
        dst_px[1] = src_px[1]; // G
        dst_px[2] = src_px[0]; // R
        dst_px[3] = src_px[3]; // A
    }

    // Monochrome 1-bpp AND mask padded to 16-bit WORD rows; all zeros lets the alpha channel win.
    let mask_stride = ((width + 15) / 16) * 2;
    let mask_bytes = vec![0u8; (mask_stride * height) as usize];
    let mask_bitmap = unsafe {
        CreateBitmap(
            width as i32,
            height as i32,
            1,
            1,
            mask_bytes.as_ptr().cast::<c_void>(),
        )
    };
    if mask_bitmap.is_null() {
        let code = unsafe { GetLastError() };
        unsafe {
            DeleteObject(color_bitmap);
        }
        return Err(PlatformError::os("CreateBitmap", code));
    }

    let info = ICONINFO {
        fIcon: 1,
        xHotspot: 0,
        yHotspot: 0,
        hbmMask: mask_bitmap,
        hbmColor: color_bitmap,
    };
    let hicon = unsafe { CreateIconIndirect(&info) };
    let last_err = if hicon.is_null() {
        unsafe { GetLastError() }
    } else {
        0
    };

    // CreateIconIndirect copies both bitmaps, so release the temporaries unconditionally.
    unsafe {
        DeleteObject(mask_bitmap);
        DeleteObject(color_bitmap);
    }

    if hicon.is_null() {
        return Err(PlatformError::os("CreateIconIndirect", last_err));
    }

    Ok(OwnedIcon {
        handle: hicon,
        owned: true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic_ico(entries: &[(u8, u8, u16, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&0u16.to_le_bytes()); // reserved
        out.extend_from_slice(&1u16.to_le_bytes()); // type = icon
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());

        let mut offset = 6 + entries.len() * 16;
        for &(w, h, bpp, data) in entries {
            out.push(w);
            out.push(h);
            out.push(0); // colors
            out.push(0); // reserved
            out.extend_from_slice(&1u16.to_le_bytes()); // planes
            out.extend_from_slice(&bpp.to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(offset as u32).to_le_bytes());
            offset += data.len();
        }
        for &(_, _, _, data) in entries {
            out.extend_from_slice(data);
        }
        out
    }

    #[test]
    fn parse_ico_selects_best_resolution_and_handles_256() {
        let small = [1u8; 8];
        let med = [2u8; 12];
        let huge = [3u8; 16];
        let ico = synthetic_ico(&[(16, 16, 32, &small), (32, 32, 32, &med), (0, 0, 32, &huge)]);

        let parsed = parse_ico_entries(&ico).expect("valid ICO parses");
        assert_eq!(parsed.len(), 3);
        assert_eq!(parsed[2].width, 256);
        assert_eq!(parsed[2].height, 256);

        let chosen_24 = select_best_ico_entry(&parsed, 24).expect("entry selected");
        assert_eq!(chosen_24.width, 32);
        assert_eq!(chosen_24.data, &med);

        let chosen_64 = select_best_ico_entry(&parsed, 64).expect("entry selected");
        assert_eq!(chosen_64.width, 256);
        assert_eq!(chosen_64.data, &huge);
    }

    #[test]
    fn parse_ico_rejects_truncated_and_invalid_headers() {
        assert!(parse_ico_entries(&[]).is_err());
        assert!(parse_ico_entries(&[0, 0, 2, 0, 1, 0]).is_err()); // cursor, not icon
        let mut truncated = synthetic_ico(&[(16, 16, 32, &[1, 2, 3, 4])]);
        truncated.pop();
        assert!(parse_ico_entries(&truncated).is_err());
    }

    #[test]
    fn procedural_product_icon_has_expected_dimensions_and_visible_glyph() {
        let rgba = render_product_icon_rgba(32);
        assert!(validate_rgba(32, 32, &rgba).is_ok());

        // Corners outside the rounded badge remain transparent.
        assert_eq!(rgba[3], 0);
        // Center/glyph pixels are opaque.
        let center_idx = ((16 * 32 + 16) * 4) as usize;
        assert_eq!(rgba[center_idx + 3], 255);
    }

    #[test]
    fn validate_rgba_rejects_bad_dimensions_and_length() {
        assert!(validate_rgba(0, 16, &[]).is_err());
        assert!(validate_rgba(513, 16, &[]).is_err());
        assert!(validate_rgba(2, 2, &[0u8; 12]).is_err());
        assert!(validate_rgba(2, 2, &[0u8; 16]).is_ok());
    }
}
