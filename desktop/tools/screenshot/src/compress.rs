//! Local image compressor matching `Screenshot.Surface.Services.ScreenshotImageCompressor`.
//!
//! Pure Rust (using `image` 0.25 with `png`, `jpeg`, `webp`, `bmp`):
//! - Rejects files <= 0 or > 128 MB, dimensions > 64 MP, and animated PNG/WebP before decoding.
//! - Applies EXIF orientation (1..=8) before resizing/encoding.
//! - Resizes longest edge without upscaling (0 preserves original dimensions).
//! - Preserves alpha for WebP/PNG; flattens onto white for JPEG.
//! - Strips metadata by encoding fresh pixel buffers.
//! - Writes collision-safe `name-compressed[-N].ext` beside the original; skips if >= original.
//! - WebP uses lossless pure-Rust encoding (no C `libwebp` toolchain required).

use anyhow::{Result, anyhow};
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::{CompressionType as PngCompressionType, FilterType as PngFilterType, PngEncoder};
use image::codecs::webp::WebPEncoder;
use image::imageops::{self, FilterType};
use image::{ExtendedColorType, ImageEncoder, ImageFormat, ImageReader, RgbImage, RgbaImage};
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::io::{Cursor, Write};
use std::path::Path;
use tokio_util::sync::CancellationToken;

pub const MAX_INPUT_BYTES: u64 = 128 * 1024 * 1024;
pub const MAX_PIXELS: u64 = 64_000_000;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImageCompressionOptions {
    #[serde(default = "default_format")]
    pub format: String,
    #[serde(default = "default_quality")]
    pub quality: i32,
    #[serde(default)]
    pub maximum_edge: i32,
}

fn default_format() -> String {
    "webp".to_string()
}

fn default_quality() -> i32 {
    85
}

impl Default for ImageCompressionOptions {
    fn default() -> Self {
        Self {
            format: default_format(),
            quality: default_quality(),
            maximum_edge: 0,
        }
    }
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ImageCompressionResult {
    pub source: String,
    pub output: Option<String>,
    pub before_bytes: u64,
    pub after_bytes: u64,
    pub width: u32,
    pub height: u32,
}

pub fn compress_image(
    source_path: &Path,
    options: &ImageCompressionOptions,
    cancel: &CancellationToken,
) -> Result<ImageCompressionResult> {
    let fmt = options.format.trim().to_ascii_lowercase();
    if !matches!(fmt.as_str(), "webp" | "jpeg" | "png")
        || !(1..=100).contains(&options.quality)
        || !(0..=16384).contains(&options.maximum_edge)
    {
        return Err(anyhow!("格式、质量或最长边设置无效。"));
    }

    if cancel.is_cancelled() {
        return Err(anyhow!("[MPT_COMMAND_CANCELLED] 已取消压缩。"));
    }

    let source = std::fs::canonicalize(source_path).unwrap_or_else(|_| source_path.to_path_buf());
    let meta = std::fs::metadata(&source)?;
    let before = meta.len();
    if before == 0 || before > MAX_INPUT_BYTES {
        return Err(anyhow!("图片须在 128 MB 以内。"));
    }

    let raw_bytes = std::fs::read(&source)?;
    if cancel.is_cancelled() {
        return Err(anyhow!("[MPT_COMMAND_CANCELLED] 已取消压缩。"));
    }

    let guessed = ImageReader::new(Cursor::new(&raw_bytes))
        .with_guessed_format()
        .map_err(|_| anyhow!("无法读取图片。"))?;
    let Some(input_format) = guessed.format() else {
        return Err(anyhow!("无法读取图片。"));
    };
    if !matches!(
        input_format,
        ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::WebP | ImageFormat::Bmp
    ) {
        return Err(anyhow!("支持 PNG、JPEG、WebP 和 BMP 图片。"));
    }

    if (input_format == ImageFormat::Png && is_animated_png(&raw_bytes))
        || (input_format == ImageFormat::WebP && is_animated_webp(&raw_bytes))
    {
        return Err(anyhow!("动画图片暂不支持压缩，以免丢失帧。"));
    }

    let (raw_w, raw_h) = guessed
        .into_dimensions()
        .map_err(|_| anyhow!("无法读取图片。"))?;
    if raw_w == 0 || raw_h == 0 || u64::from(raw_w) * u64::from(raw_h) > MAX_PIXELS {
        return Err(anyhow!("图片尺寸超过 6400 万像素限制。"));
    }

    let decoded = ImageReader::new(Cursor::new(&raw_bytes))
        .with_guessed_format()
        .map_err(|_| anyhow!("无法读取图片。"))?
        .decode()
        .map_err(|_| anyhow!("图片数据不完整或已损坏。"))?;

    if cancel.is_cancelled() {
        return Err(anyhow!("[MPT_COMMAND_CANCELLED] 已取消压缩。"));
    }

    let orientation = if input_format == ImageFormat::Jpeg {
        read_jpeg_exif_orientation(&raw_bytes).unwrap_or(1)
    } else {
        1
    };
    let oriented = apply_exif_orientation(decoded.into_rgba8(), orientation);
    let (width, height) = (oriented.width(), oriented.height());

    let scale = if options.maximum_edge == 0 {
        1.0_f64
    } else {
        (f64::from(options.maximum_edge) / f64::from(width.max(height))).min(1.0)
    };
    let out_w = (f64::from(width) * scale).round().max(1.0) as u32;
    let out_h = (f64::from(height) * scale).round().max(1.0) as u32;

    let final_rgba = if out_w == width && out_h == height {
        oriented
    } else {
        imageops::resize(&oriented, out_w, out_h, FilterType::Triangle)
    };

    if cancel.is_cancelled() {
        return Err(anyhow!("[MPT_COMMAND_CANCELLED] 已取消压缩。"));
    }

    let mut encoded = Vec::new();
    match fmt.as_str() {
        "jpeg" => {
            let rgb = flatten_onto_white(&final_rgba);
            let encoder = JpegEncoder::new_with_quality(&mut encoded, options.quality as u8);
            encoder
                .write_image(rgb.as_raw(), out_w, out_h, ExtendedColorType::Rgb8)
                .map_err(|e| anyhow!("图片编码失败：{e}"))?;
        }
        "png" => {
            let compression = if options.quality <= 50 {
                PngCompressionType::Best
            } else if options.quality >= 95 {
                PngCompressionType::Fast
            } else {
                PngCompressionType::Best
            };
            let encoder =
                PngEncoder::new_with_quality(&mut encoded, compression, PngFilterType::Adaptive);
            encoder
                .write_image(
                    final_rgba.as_raw(),
                    out_w,
                    out_h,
                    ExtendedColorType::Rgba8,
                )
                .map_err(|e| anyhow!("图片编码失败：{e}"))?;
        }
        _ => {
            let encoder = WebPEncoder::new_lossless(&mut encoded);
            encoder
                .write_image(
                    final_rgba.as_raw(),
                    out_w,
                    out_h,
                    ExtendedColorType::Rgba8,
                )
                .map_err(|e| anyhow!("图片编码失败：{e}"))?;
        }
    }

    if cancel.is_cancelled() {
        return Err(anyhow!("[MPT_COMMAND_CANCELLED] 已取消压缩。"));
    }

    let after_bytes = encoded.len() as u64;
    if after_bytes >= before {
        return Ok(ImageCompressionResult {
            source: source.display().to_string(),
            output: None,
            before_bytes: before,
            after_bytes: before,
            width,
            height,
        });
    }

    let extension = if fmt == "jpeg" { "jpg" } else { fmt.as_str() };
    let parent = source
        .parent()
        .ok_or_else(|| anyhow!("无法确定图片所在目录。"))?;
    let stem = source
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("image");

    let mut suffix = 0u32;
    loop {
        if cancel.is_cancelled() {
            return Err(anyhow!("[MPT_COMMAND_CANCELLED] 已取消压缩。"));
        }
        let file_name = if suffix == 0 {
            format!("{stem}-compressed.{extension}")
        } else {
            format!("{stem}-compressed-{suffix}.{extension}")
        };
        let out_path = parent.join(file_name);
        let mut file: File = match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&out_path)
        {
            Ok(f) => f,
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                suffix += 1;
                continue;
            }
            Err(err) => return Err(err.into()),
        };

        let write_res = (|| -> Result<()> {
            file.write_all(&encoded)?;
            file.flush()?;
            if cancel.is_cancelled() {
                return Err(anyhow!("[MPT_COMMAND_CANCELLED] 已取消压缩。"));
            }
            Ok(())
        })();
        drop(file);
        if let Err(err) = write_res {
            let _ = std::fs::remove_file(&out_path);
            return Err(err);
        }

        return Ok(ImageCompressionResult {
            source: source.display().to_string(),
            output: Some(out_path.display().to_string()),
            before_bytes: before,
            after_bytes,
            width: out_w,
            height: out_h,
        });
    }
}

fn flatten_onto_white(rgba: &RgbaImage) -> RgbImage {
    let (w, h) = (rgba.width(), rgba.height());
    let mut rgb = RgbImage::new(w, h);
    for (x, y, px) in rgba.enumerate_pixels() {
        let a = f32::from(px[3]) / 255.0;
        let inv = 1.0 - a;
        let r = (f32::from(px[0]) * a + 255.0 * inv).round().clamp(0.0, 255.0) as u8;
        let g = (f32::from(px[1]) * a + 255.0 * inv).round().clamp(0.0, 255.0) as u8;
        let b = (f32::from(px[2]) * a + 255.0 * inv).round().clamp(0.0, 255.0) as u8;
        rgb.put_pixel(x, y, image::Rgb([r, g, b]));
    }
    rgb
}

fn is_animated_png(bytes: &[u8]) -> bool {
    if bytes.len() < 8 || &bytes[..8] != b"\x89PNG\r\n\x1a\n" {
        return false;
    }
    let mut pos = 8usize;
    while pos + 12 <= bytes.len() {
        let len = u32::from_be_bytes([bytes[pos], bytes[pos + 1], bytes[pos + 2], bytes[pos + 3]])
            as usize;
        let kind = &bytes[pos + 4..pos + 8];
        if kind == b"acTL" {
            return true;
        }
        if kind == b"IDAT" || kind == b"IEND" {
            return false;
        }
        let Some(next) = pos.checked_add(12).and_then(|p| p.checked_add(len)) else {
            return false;
        };
        pos = next;
    }
    false
}

fn is_animated_webp(bytes: &[u8]) -> bool {
    if bytes.len() < 12 || &bytes[..4] != b"RIFF" || &bytes[8..12] != b"WEBP" {
        return false;
    }
    let mut pos = 12usize;
    while pos + 8 <= bytes.len() {
        let kind = &bytes[pos..pos + 4];
        let size = u32::from_le_bytes([bytes[pos + 4], bytes[pos + 5], bytes[pos + 6], bytes[pos + 7]])
            as usize;
        let data_start = pos + 8;
        if kind == b"ANIM" {
            return true;
        }
        if kind == b"VP8X" && data_start < bytes.len() && (bytes[data_start] & 0x02) != 0 {
            return true;
        }
        let padded = size.saturating_add(size & 1);
        let Some(next) = data_start.checked_add(padded) else {
            return false;
        };
        pos = next;
    }
    false
}

/// Parses EXIF Orientation tag (0x0112) from JPEG APP1 segments.
pub fn read_jpeg_exif_orientation(bytes: &[u8]) -> Option<u16> {
    if bytes.len() < 4 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return None;
    }
    let mut pos = 2usize;
    while pos + 2 <= bytes.len() {
        if bytes[pos] != 0xFF {
            return None;
        }
        while pos + 1 < bytes.len() && bytes[pos + 1] == 0xFF {
            pos += 1;
        }
        if pos + 2 > bytes.len() {
            return None;
        }
        let marker = bytes[pos + 1];
        if marker == 0xDA || marker == 0xD9 {
            return None;
        }
        if marker == 0x00 || marker == 0x01 || (0xD0..=0xD7).contains(&marker) {
            pos += 2;
            continue;
        }
        if pos + 4 > bytes.len() {
            return None;
        }
        let seg_len = u16::from_be_bytes([bytes[pos + 2], bytes[pos + 3]]) as usize;
        if seg_len < 2 || pos + 2 + seg_len > bytes.len() {
            return None;
        }
        let seg = &bytes[pos + 4..pos + 2 + seg_len];
        if marker == 0xE1 && seg.len() >= 14 && &seg[..6] == b"Exif\0\0" {
            let tiff = &seg[6..];
            let le = match &tiff[..2] {
                b"II" => true,
                b"MM" => false,
                _ => continue,
            };
            let read_u16 = |off: usize| -> Option<u16> {
                let s = tiff.get(off..off + 2)?;
                Some(if le {
                    u16::from_le_bytes([s[0], s[1]])
                } else {
                    u16::from_be_bytes([s[0], s[1]])
                })
            };
            let read_u32 = |off: usize| -> Option<u32> {
                let s = tiff.get(off..off + 4)?;
                Some(if le {
                    u32::from_le_bytes([s[0], s[1], s[2], s[3]])
                } else {
                    u32::from_be_bytes([s[0], s[1], s[2], s[3]])
                })
            };
            if read_u16(2)? != 42 {
                continue;
            }
            let ifd_off = read_u32(4)? as usize;
            let count = read_u16(ifd_off)? as usize;
            for i in 0..count {
                let entry_off = ifd_off + 2 + i * 12;
                let tag = read_u16(entry_off)?;
                if tag == 0x0112 {
                    return read_u16(entry_off + 8);
                }
            }
        }
        pos += 2 + seg_len;
    }
    None
}

/// Applies EXIF orientation (1..=8) to an RGBA image buffer.
pub fn apply_exif_orientation(img: RgbaImage, orientation: u16) -> RgbaImage {
    match orientation {
        2 => imageops::flip_horizontal(&img),
        3 => imageops::rotate180(&img),
        4 => imageops::flip_vertical(&img),
        5 => imageops::flip_horizontal(&imageops::rotate90(&img)),
        6 => imageops::rotate90(&img),
        7 => imageops::flip_horizontal(&imageops::rotate270(&img)),
        8 => imageops::rotate270(&img),
        _ => img,
    }
}
