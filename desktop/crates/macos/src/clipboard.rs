//! macOS `NSPasteboard` clipboard image and text provider.
//!
//! Direct port of `src/MyPowerTools.Platform.Mac/MacPasteboardImageService.cs` and
//! `mpt_pasteboard_*` from `native/macos/MptMacNative/MptMacNative.mm`.

use crate::error::MacError;

const PNG_SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];

/// PNG image read from the system pasteboard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardImagePayload {
    pub png_bytes: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub used_native_png: bool,
}

/// Validates PNG payload bounds matching legacy `MacPasteboardImageService`.
pub fn validate_png_payload(
    png_bytes: Vec<u8>,
    width: isize,
    height: isize,
    used_native_png: bool,
) -> Result<ClipboardImagePayload, MacError> {
    if png_bytes.is_empty()
        || png_bytes.len() > i32::MAX as usize
        || width <= 0
        || width > i32::MAX as isize
        || height <= 0
        || height > i32::MAX as isize
    {
        return Err(MacError::native(
            "NSPasteboard",
            "NSPasteboard returned an invalid PNG payload.",
        ));
    }
    Ok(ClipboardImagePayload {
        png_bytes,
        width: width as u32,
        height: height as u32,
        used_native_png,
    })
}

/// Extracts `(width, height)` from a valid PNG header (`IHDR` chunk), returning `None` if malformed.
pub fn parse_png_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 24 || bytes[..8] != PNG_SIGNATURE || &bytes[12..16] != b"IHDR" {
        return None;
    }
    let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    if width == 0 || height == 0 {
        return None;
    }
    Some((width, height))
}

/// Reads an image from `NSPasteboard.generalPasteboard` as PNG bytes.
///
/// Prefers native `NSPasteboardTypePNG` data and falls back to converting `NSImage`
/// TIFF representations to PNG.
pub fn read_png() -> Result<ClipboardImagePayload, MacError> {
    #[cfg(target_os = "macos")]
    {
        objc2::rc::autoreleasepool(|_| macos::read_png())
    }
    #[cfg(not(target_os = "macos"))]
    {
        Err(MacError::unsupported_platform(
            "clipboard.image",
            "NSPasteboard requires macOS.",
        ))
    }
}

/// Writes UTF-8 text to `NSPasteboard.generalPasteboard`, clearing previous contents.
pub fn write_text(value: &str) -> Result<(), MacError> {
    #[cfg(target_os = "macos")]
    {
        objc2::rc::autoreleasepool(|_| macos::write_text(value))
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = value;
        Err(MacError::unsupported_platform(
            "clipboard.text",
            "NSPasteboard requires macOS.",
        ))
    }
}

/// Reads UTF-8 text from `NSPasteboard.generalPasteboard`, returning `Ok(None)` when absent.
pub fn read_text() -> Result<Option<String>, MacError> {
    #[cfg(target_os = "macos")]
    {
        objc2::rc::autoreleasepool(|_| macos::read_text())
    }
    #[cfg(not(target_os = "macos"))]
    {
        Err(MacError::unsupported_platform(
            "clipboard.text",
            "NSPasteboard requires macOS.",
        ))
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use objc2::AnyThread;
    use objc2_app_kit::{
        NSBitmapImageFileType, NSBitmapImageRep, NSImage, NSPasteboard, NSPasteboardTypePNG,
        NSPasteboardTypeString,
    };
    use objc2_foundation::{NSDictionary, NSString};

    use super::{ClipboardImagePayload, validate_png_payload};
    use crate::error::MacError;

    pub fn read_png() -> Result<ClipboardImagePayload, MacError> {
        let pasteboard = NSPasteboard::generalPasteboard();
        let png_type = unsafe { NSPasteboardTypePNG };

        if let Some(native_png) = pasteboard.dataForType(png_type)
            && !native_png.is_empty()
            && let Some(rep) = NSBitmapImageRep::imageRepWithData(&native_png)
        {
            return validate_png_payload(
                native_png.to_vec(),
                rep.pixelsWide(),
                rep.pixelsHigh(),
                true,
            );
        }

        // Fallback: read any pasteboard image format via NSImage -> TIFF -> PNG.
        let image = NSImage::initWithPasteboard(NSImage::alloc(), &pasteboard)
            .ok_or(MacError::NoClipboardImage)?;
        let tiff = image
            .TIFFRepresentation()
            .ok_or(MacError::NoClipboardImage)?;
        if tiff.is_empty() {
            return Err(MacError::NoClipboardImage);
        }
        let rep = NSBitmapImageRep::imageRepWithData(&tiff).ok_or(MacError::NoClipboardImage)?;
        let empty_props = NSDictionary::new();
        let png = unsafe {
            rep.representationUsingType_properties(NSBitmapImageFileType::PNG, &empty_props)
        }
        .ok_or_else(|| {
            MacError::native("NSPasteboard", "Failed to encode pasteboard image as PNG.")
        })?;
        if png.is_empty() {
            return Err(MacError::NoClipboardImage);
        }
        validate_png_payload(png.to_vec(), rep.pixelsWide(), rep.pixelsHigh(), false)
    }

    pub fn write_text(value: &str) -> Result<(), MacError> {
        let pasteboard = NSPasteboard::generalPasteboard();
        let string_type = unsafe { NSPasteboardTypeString };
        pasteboard.clearContents();
        let ns_value = NSString::from_str(value);
        if pasteboard.setString_forType(&ns_value, string_type) {
            Ok(())
        } else {
            Err(MacError::native(
                "NSPasteboard",
                "setString:forType: returned false.",
            ))
        }
    }

    pub fn read_text() -> Result<Option<String>, MacError> {
        let pasteboard = NSPasteboard::generalPasteboard();
        let string_type = unsafe { NSPasteboardTypeString };
        Ok(pasteboard
            .stringForType(string_type)
            .map(|ns| ns.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn minimal_png_header(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(24);
        bytes.extend_from_slice(&PNG_SIGNATURE);
        bytes.extend_from_slice(&13u32.to_be_bytes());
        bytes.extend_from_slice(b"IHDR");
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.extend_from_slice(&height.to_be_bytes());
        bytes
    }

    #[test]
    fn validates_png_payload_and_dimensions() {
        let header = minimal_png_header(320, 180);
        assert_eq!(parse_png_dimensions(&header), Some((320, 180)));
        assert_eq!(parse_png_dimensions(b"not a png"), None);
        assert_eq!(parse_png_dimensions(&minimal_png_header(0, 10)), None);

        let payload = validate_png_payload(header.clone(), 320, 180, true).unwrap();
        assert_eq!(payload.width, 320);
        assert_eq!(payload.height, 180);
        assert!(payload.used_native_png);
        assert_eq!(payload.png_bytes, header);

        assert!(validate_png_payload(Vec::new(), 10, 10, true).is_err());
        assert!(validate_png_payload(vec![1], 0, 10, true).is_err());
        assert!(validate_png_payload(vec![1], 10, -5, true).is_err());
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn pasteboard_operations_return_unsupported_off_macos() {
        assert_eq!(read_png().unwrap_err().state_code(), "unsupported");
        assert_eq!(write_text("hi").unwrap_err().state_code(), "unsupported");
        assert_eq!(read_text().unwrap_err().state_code(), "unsupported");
    }
}
