//! Pure-Rust image arithmetic, multi-monitor coordinate geometry, window hit-testing,
//! annotation rasterization, and undo/redo document state for `screenshot`.
//!
//! Compiles under either `backend` or `ui` feature without external OS or font dependencies.

use serde_json::{Value, json};

pub const MAX_IMAGE_PIXELS: u64 = 64_000_000;
pub const MAX_IMAGE_BYTES: usize = 256 * 1024 * 1024;

/// Integer rectangle in virtual desktop physical pixels (supports negative monitor origins).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PixelRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl PixelRect {
    pub const fn new(x: i32, y: i32, width: u32, height: u32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    /// Normalizes a drag from `(ax, ay)` to `(bx, by)` into a non-negative rectangle.
    /// Uses inclusive-exclusive bounds: `(0, 0) -> (10, 20)` yields `width = 10, height = 20`.
    pub fn from_points(ax: i32, ay: i32, bx: i32, by: i32) -> Self {
        let min_x = ax.min(bx);
        let min_y = ay.min(by);
        let max_x = ax.max(bx);
        let max_y = ay.max(by);
        let width = max_x.saturating_sub(min_x).max(0) as u32;
        let height = max_y.saturating_sub(min_y).max(0) as u32;
        Self {
            x: min_x,
            y: min_y,
            width,
            height,
        }
    }

    pub const fn is_empty(self) -> bool {
        self.width == 0 || self.height == 0
    }

    pub const fn area(self) -> u64 {
        (self.width as u64).saturating_mul(self.height as u64)
    }

    pub fn right(self) -> i64 {
        i64::from(self.x) + i64::from(self.width)
    }

    pub fn bottom(self) -> i64 {
        i64::from(self.y) + i64::from(self.height)
    }

    pub fn contains(self, px: i32, py: i32) -> bool {
        let x = i64::from(px);
        let y = i64::from(py);
        x >= i64::from(self.x) && x < self.right() && y >= i64::from(self.y) && y < self.bottom()
    }

    pub fn intersect(self, other: Self) -> Self {
        let left = i64::from(self.x).max(i64::from(other.x));
        let top = i64::from(self.y).max(i64::from(other.y));
        let right = self.right().min(other.right());
        let bottom = self.bottom().min(other.bottom());
        if right <= left || bottom <= top {
            return Self::new(0, 0, 0, 0);
        }
        Self {
            x: left.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
            y: top.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
            width: (right - left).min(i64::from(u32::MAX)) as u32,
            height: (bottom - top).min(i64::from(u32::MAX)) as u32,
        }
    }

    pub fn clamp_to(self, bounds: Self) -> Self {
        self.intersect(bounds)
    }

    pub fn translate_clamped(self, dx: i32, dy: i32, bounds: Self) -> Self {
        if self.is_empty() || bounds.is_empty() {
            return Self::default();
        }
        let w = i64::from(self.width.min(bounds.width));
        let h = i64::from(self.height.min(bounds.height));
        let min_x = i64::from(bounds.x);
        let min_y = i64::from(bounds.y);
        let max_x = bounds.right() - w;
        let max_y = bounds.bottom() - h;
        let nx = (i64::from(self.x) + i64::from(dx)).clamp(min_x, max_x.max(min_x));
        let ny = (i64::from(self.y) + i64::from(dy)).clamp(min_y, max_y.max(min_y));
        Self {
            x: nx as i32,
            y: ny as i32,
            width: w as u32,
            height: h as u32,
        }
    }

    pub fn to_json(self) -> Value {
        json!({
            "x": self.x,
            "y": self.y,
            "width": self.width,
            "height": self.height,
        })
    }

    pub fn from_json(value: &Value) -> Result<Self, String> {
        let obj = value
            .as_object()
            .ok_or_else(|| "Region must be a JSON object.".to_string())?;
        let x = obj
            .get("x")
            .and_then(Value::as_i64)
            .and_then(|v| i32::try_from(v).ok())
            .ok_or_else(|| "Region field 'x' must be an integer.".to_string())?;
        let y = obj
            .get("y")
            .and_then(Value::as_i64)
            .and_then(|v| i32::try_from(v).ok())
            .ok_or_else(|| "Region field 'y' must be an integer.".to_string())?;
        let width = obj
            .get("width")
            .or_else(|| obj.get("w"))
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .ok_or_else(|| "Region field 'width' must be a positive integer.".to_string())?;
        let height = obj
            .get("height")
            .or_else(|| obj.get("h"))
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .ok_or_else(|| "Region field 'height' must be a positive integer.".to_string())?;
        if width == 0 || height == 0 {
            return Err("Region width and height must be greater than zero.".to_string());
        }
        Ok(Self {
            x,
            y,
            width,
            height,
        })
    }
}

/// Monitor metadata supporting HiDPI scaling and negative virtual-desktop coordinates.
#[derive(Debug, Clone, PartialEq)]
pub struct DisplayInfo {
    pub id: String,
    pub name: String,
    pub bounds: PixelRect,
    pub work_area: PixelRect,
    pub logical_x: f64,
    pub logical_y: f64,
    pub logical_width: f64,
    pub logical_height: f64,
    pub scale: f64,
    pub primary: bool,
}

impl DisplayInfo {
    pub fn physical_to_logical(&self, px: i32, py: i32) -> (f64, f64) {
        let s = if self.scale.is_finite() && self.scale > 0.0 {
            self.scale
        } else {
            1.0
        };
        let lx = self.logical_x + f64::from(px - self.bounds.x) / s;
        let ly = self.logical_y + f64::from(py - self.bounds.y) / s;
        (lx, ly)
    }

    pub fn logical_to_physical(&self, lx: f64, ly: f64) -> (i32, i32) {
        let s = if self.scale.is_finite() && self.scale > 0.0 {
            self.scale
        } else {
            1.0
        };
        let px = f64::from(self.bounds.x) + (lx - self.logical_x) * s;
        let py = f64::from(self.bounds.y) + (ly - self.logical_y) * s;
        (
            px.round().clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32,
            py.round().clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32,
        )
    }

    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "name": self.name,
            "x": self.bounds.x,
            "y": self.bounds.y,
            "width": self.bounds.width,
            "height": self.bounds.height,
            "workArea": self.work_area.to_json(),
            "logicalX": self.logical_x,
            "logicalY": self.logical_y,
            "logicalWidth": self.logical_width,
            "logicalHeight": self.logical_height,
            "scale": self.scale,
            "primary": self.primary,
        })
    }
}

/// Union bounding box enclosing every display in virtual physical pixel space.
pub fn virtual_desktop_bounds(displays: &[DisplayInfo]) -> Option<PixelRect> {
    let mut iter = displays.iter().filter(|d| !d.bounds.is_empty());
    let first = iter.next()?;
    let mut left = i64::from(first.bounds.x);
    let mut top = i64::from(first.bounds.y);
    let mut right = first.bounds.right();
    let mut bottom = first.bounds.bottom();
    for d in iter {
        left = left.min(i64::from(d.bounds.x));
        top = top.min(i64::from(d.bounds.y));
        right = right.max(d.bounds.right());
        bottom = bottom.max(d.bounds.bottom());
    }
    Some(PixelRect {
        x: left.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
        y: top.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
        width: (right - left).clamp(0, i64::from(u32::MAX)) as u32,
        height: (bottom - top).clamp(0, i64::from(u32::MAX)) as u32,
    })
}

/// Visible top-level window descriptor ordered front-to-back (`z_order = 0` is topmost).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowInfo {
    pub id: u64,
    pub title: String,
    pub owner_name: String,
    pub bounds: PixelRect,
    pub z_order: usize,
    pub is_minimized: bool,
}

impl WindowInfo {
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "title": self.title,
            "ownerName": self.owner_name,
            "x": self.bounds.x,
            "y": self.bounds.y,
            "width": self.bounds.width,
            "height": self.bounds.height,
            "zOrder": self.z_order,
            "isMinimized": self.is_minimized,
        })
    }
}

/// Returns the topmost visible, non-minimized window containing `(px, py)`, ignoring excluded ids.
pub fn hit_test_window<'a>(
    windows: &'a [WindowInfo],
    px: i32,
    py: i32,
    exclude_ids: &[u64],
) -> Option<&'a WindowInfo> {
    windows
        .iter()
        .filter(|w| {
            !w.is_minimized
                && !w.bounds.is_empty()
                && !exclude_ids.contains(&w.id)
                && w.bounds.contains(px, py)
        })
        .min_by_key(|w| w.z_order)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResizeHandle {
    TopLeft,
    Top,
    TopRight,
    Right,
    BottomRight,
    Bottom,
    BottomLeft,
    Left,
    Move,
}

/// Hit-tests the 8 resize handles or interior move area of `region` with pixel `tolerance`.
pub fn hit_test_region_handle(
    region: PixelRect,
    px: i32,
    py: i32,
    tolerance: i32,
) -> Option<ResizeHandle> {
    if region.is_empty() {
        return None;
    }
    let tol = i64::from(tolerance.max(2));
    let x = i64::from(px);
    let y = i64::from(py);
    let l = i64::from(region.x);
    let t = i64::from(region.y);
    let r = region.right();
    let b = region.bottom();

    let near_l = (x - l).abs() <= tol;
    let near_r = (x - r).abs() <= tol;
    let near_t = (y - t).abs() <= tol;
    let near_b = (y - b).abs() <= tol;
    let in_x = x >= l - tol && x <= r + tol;
    let in_y = y >= t - tol && y <= b + tol;

    if near_l && near_t {
        Some(ResizeHandle::TopLeft)
    } else if near_r && near_t {
        Some(ResizeHandle::TopRight)
    } else if near_l && near_b {
        Some(ResizeHandle::BottomLeft)
    } else if near_r && near_b {
        Some(ResizeHandle::BottomRight)
    } else if near_t && in_x {
        Some(ResizeHandle::Top)
    } else if near_b && in_x {
        Some(ResizeHandle::Bottom)
    } else if near_l && in_y {
        Some(ResizeHandle::Left)
    } else if near_r && in_y {
        Some(ResizeHandle::Right)
    } else if region.contains(px, py) {
        Some(ResizeHandle::Move)
    } else {
        None
    }
}

/// Applies a pointer drag delta `(dx, dy)` for the given handle, keeping the rectangle valid
/// (at least 1×1) and clamped to `bounds`.
pub fn apply_resize_handle(
    region: PixelRect,
    handle: ResizeHandle,
    dx: i32,
    dy: i32,
    bounds: PixelRect,
) -> PixelRect {
    if bounds.is_empty() {
        return PixelRect::default();
    }
    if handle == ResizeHandle::Move {
        return region.translate_clamped(dx, dy, bounds);
    }

    let mut l = i64::from(region.x);
    let mut t = i64::from(region.y);
    let mut r = region.right();
    let mut b = region.bottom();
    let min_x = i64::from(bounds.x);
    let min_y = i64::from(bounds.y);
    let max_x = bounds.right();
    let max_y = bounds.bottom();

    match handle {
        ResizeHandle::TopLeft => {
            l = (l + i64::from(dx)).clamp(min_x, r - 1);
            t = (t + i64::from(dy)).clamp(min_y, b - 1);
        }
        ResizeHandle::Top => {
            t = (t + i64::from(dy)).clamp(min_y, b - 1);
        }
        ResizeHandle::TopRight => {
            r = (r + i64::from(dx)).clamp(l + 1, max_x);
            t = (t + i64::from(dy)).clamp(min_y, b - 1);
        }
        ResizeHandle::Right => {
            r = (r + i64::from(dx)).clamp(l + 1, max_x);
        }
        ResizeHandle::BottomRight => {
            r = (r + i64::from(dx)).clamp(l + 1, max_x);
            b = (b + i64::from(dy)).clamp(t + 1, max_y);
        }
        ResizeHandle::Bottom => {
            b = (b + i64::from(dy)).clamp(t + 1, max_y);
        }
        ResizeHandle::BottomLeft => {
            l = (l + i64::from(dx)).clamp(min_x, r - 1);
            b = (b + i64::from(dy)).clamp(t + 1, max_y);
        }
        ResizeHandle::Left => {
            l = (l + i64::from(dx)).clamp(min_x, r - 1);
        }
        ResizeHandle::Move => unreachable!(),
    }

    PixelRect {
        x: l as i32,
        y: t as i32,
        width: (r - l).max(1) as u32,
        height: (b - t).max(1) as u32,
    }
}

/// Non-premultiplied RGBA8 pixel buffer stored top-row first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RgbaBuffer {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

impl RgbaBuffer {
    pub fn new_filled(width: u32, height: u32, fill: [u8; 4]) -> Result<Self, String> {
        let len = validate_buffer_len(width, height)?;
        let mut pixels = Vec::with_capacity(len);
        for _ in 0..(width as usize * height as usize) {
            pixels.extend_from_slice(&fill);
        }
        Ok(Self {
            width,
            height,
            pixels,
        })
    }

    pub fn from_rgba(width: u32, height: u32, pixels: Vec<u8>) -> Result<Self, String> {
        let len = validate_buffer_len(width, height)?;
        if pixels.len() != len {
            return Err(format!(
                "RGBA buffer size mismatch: expected {len} bytes for {width}x{height}, got {}.",
                pixels.len()
            ));
        }
        Ok(Self {
            width,
            height,
            pixels,
        })
    }

    pub fn bounds(&self) -> PixelRect {
        PixelRect::new(0, 0, self.width, self.height)
    }

    pub fn get_pixel(&self, x: i32, y: i32) -> Option<[u8; 4]> {
        if x < 0 || y < 0 || x >= self.width as i32 || y >= self.height as i32 {
            return None;
        }
        let idx = ((y as usize) * (self.width as usize) + (x as usize)) * 4;
        Some([
            self.pixels[idx],
            self.pixels[idx + 1],
            self.pixels[idx + 2],
            self.pixels[idx + 3],
        ])
    }

    pub fn put_pixel(&mut self, x: i32, y: i32, rgba: [u8; 4]) {
        if x < 0 || y < 0 || x >= self.width as i32 || y >= self.height as i32 {
            return;
        }
        let idx = ((y as usize) * (self.width as usize) + (x as usize)) * 4;
        self.pixels[idx..idx + 4].copy_from_slice(&rgba);
    }

    /// Porter-Duff SrcOver blend of non-premultiplied `src` onto `dst` in sRGB integer math.
    pub fn blend_pixel(&mut self, x: i32, y: i32, src: [u8; 4]) {
        if x < 0 || y < 0 || x >= self.width as i32 || y >= self.height as i32 {
            return;
        }
        let sa = u32::from(src[3]);
        if sa == 0 {
            return;
        }
        let idx = ((y as usize) * (self.width as usize) + (x as usize)) * 4;
        if sa == 255 {
            self.pixels[idx..idx + 4].copy_from_slice(&src);
            return;
        }
        let da = u32::from(self.pixels[idx + 3]);
        let inv_sa = 255 - sa;
        let out_a = sa + (da * inv_sa + 127) / 255;
        if out_a == 0 {
            self.pixels[idx..idx + 4].copy_from_slice(&[0, 0, 0, 0]);
            return;
        }
        for c in 0..3 {
            let num = u32::from(src[c]) * sa * 255 + u32::from(self.pixels[idx + c]) * da * inv_sa;
            let denom = out_a * 255;
            self.pixels[idx + c] = ((num + denom / 2) / denom).min(255) as u8;
        }
        self.pixels[idx + 3] = out_a.min(255) as u8;
    }

    /// Crops `rect` clamped to buffer bounds; returns `None` if intersection is empty.
    pub fn crop(&self, rect: PixelRect) -> Option<Self> {
        let clamped = rect.clamp_to(self.bounds());
        if clamped.is_empty() {
            return None;
        }
        let row_bytes = (clamped.width as usize) * 4;
        let src_stride = (self.width as usize) * 4;
        let mut out = vec![0u8; row_bytes * (clamped.height as usize)];
        for row in 0..clamped.height as usize {
            let src_start = (clamped.y as usize + row) * src_stride + (clamped.x as usize) * 4;
            let dst_start = row * row_bytes;
            out[dst_start..dst_start + row_bytes]
                .copy_from_slice(&self.pixels[src_start..src_start + row_bytes]);
        }
        Some(Self {
            width: clamped.width,
            height: clamped.height,
            pixels: out,
        })
    }

    /// Blits `src` onto `self` at `(dst_x, dst_y)` using SrcOver blending.
    pub fn blit(&mut self, src: &Self, dst_x: i32, dst_y: i32) {
        for sy in 0..src.height as i32 {
            let dy = dst_y.saturating_add(sy);
            if dy < 0 || dy >= self.height as i32 {
                continue;
            }
            for sx in 0..src.width as i32 {
                let dx = dst_x.saturating_add(sx);
                if dx < 0 || dx >= self.width as i32 {
                    continue;
                }
                if let Some(px) = src.get_pixel(sx, sy) {
                    self.blend_pixel(dx, dy, px);
                }
            }
        }
    }

    /// Converts packed RGBA8 into opaque RGB8 flattened onto white (`#FFFFFF`).
    pub fn flatten_onto_white(&self) -> Vec<u8> {
        let mut rgb = Vec::with_capacity((self.width as usize) * (self.height as usize) * 3);
        for px in self.pixels.chunks_exact(4) {
            let a = u32::from(px[3]);
            let inv = 255 - a;
            let r = ((u32::from(px[0]) * a + 255 * inv + 127) / 255).min(255) as u8;
            let g = ((u32::from(px[1]) * a + 255 * inv + 127) / 255).min(255) as u8;
            let b = ((u32::from(px[2]) * a + 255 * inv + 127) / 255).min(255) as u8;
            rgb.extend_from_slice(&[r, g, b]);
        }
        rgb
    }

    /// Returns true if every pixel matches `[0, 0, 0, 0]` or identical RGB (e.g. blank GDI read).
    pub fn is_all_zero(&self) -> bool {
        self.pixels.iter().all(|&b| b == 0)
    }
}

fn validate_buffer_len(width: u32, height: u32) -> Result<usize, String> {
    if width == 0 || height == 0 {
        return Err("Image width and height must be greater than zero.".to_string());
    }
    let px = u64::from(width)
        .checked_mul(u64::from(height))
        .ok_or_else(|| "Image dimensions overflow.".to_string())?;
    if px > MAX_IMAGE_PIXELS {
        return Err("Image dimensions exceed 64 MP limit.".to_string());
    }
    let bytes = (px as usize)
        .checked_mul(4)
        .filter(|&n| n <= MAX_IMAGE_BYTES)
        .ok_or_else(|| "Image buffer exceeds 256 MB limit.".to_string())?;
    Ok(bytes)
}

/// Converts BGRA8 bytes to RGBA8 in place, normalizing opaque GDI bitmaps whose alpha byte is
/// zero across every pixel.
pub fn bgra_to_rgba_in_place(bytes: &mut [u8], force_opaque_if_all_zero_alpha: bool) {
    let mut any_nonzero_alpha = false;
    for px in bytes.chunks_exact_mut(4) {
        px.swap(0, 2);
        if px[3] != 0 {
            any_nonzero_alpha = true;
        }
    }
    if force_opaque_if_all_zero_alpha && !any_nonzero_alpha {
        for px in bytes.chunks_exact_mut(4) {
            px[3] = 255;
        }
    }
}

/// Straight RGBA color for annotations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RgbaColor {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl RgbaColor {
    pub const RED: Self = Self::rgb(0xef, 0x44, 0x44);
    pub const ORANGE: Self = Self::rgb(0xf9, 0x73, 0x16);
    pub const YELLOW: Self = Self::rgb(0xea, 0xb3, 0x08);
    pub const GREEN: Self = Self::rgb(0x22, 0xc5, 0x5e);
    pub const BLUE: Self = Self::rgb(0x3b, 0x82, 0xf6);
    pub const WHITE: Self = Self::rgb(0xff, 0xff, 0xff);
    pub const BLACK: Self = Self::rgb(0x18, 0x18, 0x1b);

    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b, a: 255 }
    }

    pub const fn rgba(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }

    pub const fn to_array(self) -> [u8; 4] {
        [self.r, self.g, self.b, self.a]
    }

    pub fn to_hex(self) -> String {
        if self.a == 255 {
            format!("#{:02X}{:02X}{:02X}", self.r, self.g, self.b)
        } else {
            format!("#{:02X}{:02X}{:02X}{:02X}", self.r, self.g, self.b, self.a)
        }
    }

    pub fn from_hex(input: &str) -> Result<Self, String> {
        let s = input.trim().trim_start_matches('#');
        if !s.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!("Invalid hex color '{input}'."));
        }
        match s.len() {
            6 => {
                let v = u32::from_str_radix(s, 16)
                    .map_err(|_| format!("Invalid hex color '{input}'."))?;
                Ok(Self::rgb(
                    ((v >> 16) & 0xff) as u8,
                    ((v >> 8) & 0xff) as u8,
                    (v & 0xff) as u8,
                ))
            }
            8 => {
                let v = u32::from_str_radix(s, 16)
                    .map_err(|_| format!("Invalid hex color '{input}'."))?;
                Ok(Self::rgba(
                    ((v >> 24) & 0xff) as u8,
                    ((v >> 16) & 0xff) as u8,
                    ((v >> 8) & 0xff) as u8,
                    (v & 0xff) as u8,
                ))
            }
            _ => Err(format!("Hex color '{input}' must have 6 or 8 hex digits.")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AnnotationTool {
    #[default]
    Select,
    Rect,
    Ellipse,
    Line,
    Arrow,
    Pen,
    Highlighter,
    Mosaic,
    Blur,
    Step,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Annotation {
    Rect {
        rect: PixelRect,
        color: RgbaColor,
        stroke_width: u32,
        filled: bool,
    },
    Ellipse {
        rect: PixelRect,
        color: RgbaColor,
        stroke_width: u32,
        filled: bool,
    },
    Line {
        x0: i32,
        y0: i32,
        x1: i32,
        y1: i32,
        color: RgbaColor,
        stroke_width: u32,
    },
    Arrow {
        x0: i32,
        y0: i32,
        x1: i32,
        y1: i32,
        color: RgbaColor,
        stroke_width: u32,
    },
    Pen {
        points: Vec<(i32, i32)>,
        color: RgbaColor,
        stroke_width: u32,
    },
    Highlighter {
        points: Vec<(i32, i32)>,
        color: RgbaColor,
        stroke_width: u32,
    },
    Mosaic {
        rect: PixelRect,
        block_size: u32,
    },
    Blur {
        rect: PixelRect,
        radius: u32,
    },
    Step {
        x: i32,
        y: i32,
        number: u32,
        color: RgbaColor,
        radius: u32,
    },
    Text {
        x: i32,
        y: i32,
        text: String,
        color: RgbaColor,
        scale: u32,
    },
}

impl Annotation {
    pub fn to_json(&self) -> Value {
        match self {
            Self::Rect {
                rect,
                color,
                stroke_width,
                filled,
            } => json!({
                "type": "rect",
                "x": rect.x,
                "y": rect.y,
                "width": rect.width,
                "height": rect.height,
                "color": color.to_hex(),
                "strokeWidth": stroke_width,
                "filled": filled,
            }),
            Self::Ellipse {
                rect,
                color,
                stroke_width,
                filled,
            } => json!({
                "type": "ellipse",
                "x": rect.x,
                "y": rect.y,
                "width": rect.width,
                "height": rect.height,
                "color": color.to_hex(),
                "strokeWidth": stroke_width,
                "filled": filled,
            }),
            Self::Line {
                x0,
                y0,
                x1,
                y1,
                color,
                stroke_width,
            } => json!({
                "type": "line",
                "x0": x0,
                "y0": y0,
                "x1": x1,
                "y1": y1,
                "color": color.to_hex(),
                "strokeWidth": stroke_width,
            }),
            Self::Arrow {
                x0,
                y0,
                x1,
                y1,
                color,
                stroke_width,
            } => json!({
                "type": "arrow",
                "x0": x0,
                "y0": y0,
                "x1": x1,
                "y1": y1,
                "color": color.to_hex(),
                "strokeWidth": stroke_width,
            }),
            Self::Pen {
                points,
                color,
                stroke_width,
            } => json!({
                "type": "pen",
                "points": points.iter().map(|(x, y)| json!([x, y])).collect::<Vec<_>>(),
                "color": color.to_hex(),
                "strokeWidth": stroke_width,
            }),
            Self::Highlighter {
                points,
                color,
                stroke_width,
            } => json!({
                "type": "highlighter",
                "points": points.iter().map(|(x, y)| json!([x, y])).collect::<Vec<_>>(),
                "color": color.to_hex(),
                "strokeWidth": stroke_width,
            }),
            Self::Mosaic { rect, block_size } => json!({
                "type": "mosaic",
                "x": rect.x,
                "y": rect.y,
                "width": rect.width,
                "height": rect.height,
                "blockSize": block_size,
            }),
            Self::Blur { rect, radius } => json!({
                "type": "blur",
                "x": rect.x,
                "y": rect.y,
                "width": rect.width,
                "height": rect.height,
                "radius": radius,
            }),
            Self::Step {
                x,
                y,
                number,
                color,
                radius,
            } => json!({
                "type": "step",
                "x": x,
                "y": y,
                "number": number,
                "color": color.to_hex(),
                "radius": radius,
            }),
            Self::Text {
                x,
                y,
                text,
                color,
                scale,
            } => json!({
                "type": "text",
                "x": x,
                "y": y,
                "text": text,
                "color": color.to_hex(),
                "scale": scale,
            }),
        }
    }

    pub fn from_json(value: &Value) -> Result<Self, String> {
        let obj = value
            .as_object()
            .ok_or_else(|| "Annotation entry must be a JSON object.".to_string())?;
        let kind = obj
            .get("type")
            .and_then(Value::as_str)
            .ok_or_else(|| "Annotation missing 'type' field.".to_string())?
            .trim()
            .to_ascii_lowercase();

        let color = match obj.get("color").and_then(Value::as_str) {
            Some(s) => RgbaColor::from_hex(s)?,
            None => RgbaColor::RED,
        };
        let stroke = obj
            .get("strokeWidth")
            .and_then(Value::as_u64)
            .map(|v| v.clamp(1, 64) as u32)
            .unwrap_or(3);
        let filled = obj.get("filled").and_then(Value::as_bool).unwrap_or(false);

        match kind.as_str() {
            "rect" => Ok(Self::Rect {
                rect: PixelRect::from_json(value)?,
                color,
                stroke_width: stroke,
                filled,
            }),
            "ellipse" => Ok(Self::Ellipse {
                rect: PixelRect::from_json(value)?,
                color,
                stroke_width: stroke,
                filled,
            }),
            "line" => Ok(Self::Line {
                x0: req_i32(obj, "x0")?,
                y0: req_i32(obj, "y0")?,
                x1: req_i32(obj, "x1")?,
                y1: req_i32(obj, "y1")?,
                color,
                stroke_width: stroke,
            }),
            "arrow" => Ok(Self::Arrow {
                x0: req_i32(obj, "x0")?,
                y0: req_i32(obj, "y0")?,
                x1: req_i32(obj, "x1")?,
                y1: req_i32(obj, "y1")?,
                color,
                stroke_width: stroke,
            }),
            "pen" => Ok(Self::Pen {
                points: req_points(obj)?,
                color,
                stroke_width: stroke,
            }),
            "highlighter" => {
                let hl_color = if obj.get("color").is_some() {
                    color
                } else {
                    RgbaColor::rgba(0xfe, 0xf0, 0x8a, 110)
                };
                Ok(Self::Highlighter {
                    points: req_points(obj)?,
                    color: hl_color,
                    stroke_width: obj
                        .get("strokeWidth")
                        .and_then(Value::as_u64)
                        .map(|v| v.clamp(2, 96) as u32)
                        .unwrap_or(16),
                })
            }
            "mosaic" => Ok(Self::Mosaic {
                rect: PixelRect::from_json(value)?,
                block_size: obj
                    .get("blockSize")
                    .and_then(Value::as_u64)
                    .map(|v| v.clamp(2, 128) as u32)
                    .unwrap_or(10),
            }),
            "blur" => Ok(Self::Blur {
                rect: PixelRect::from_json(value)?,
                radius: obj
                    .get("radius")
                    .and_then(Value::as_u64)
                    .map(|v| v.clamp(1, 32) as u32)
                    .unwrap_or(6),
            }),
            "step" => Ok(Self::Step {
                x: req_i32(obj, "x")?,
                y: req_i32(obj, "y")?,
                number: obj
                    .get("number")
                    .and_then(Value::as_u64)
                    .map(|v| v.clamp(1, 999) as u32)
                    .unwrap_or(1),
                color,
                radius: obj
                    .get("radius")
                    .and_then(Value::as_u64)
                    .map(|v| v.clamp(8, 64) as u32)
                    .unwrap_or(14),
            }),
            "text" => {
                let text = obj
                    .get("text")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "Text annotation missing 'text' field.".to_string())?
                    .to_string();
                Ok(Self::Text {
                    x: req_i32(obj, "x")?,
                    y: req_i32(obj, "y")?,
                    text,
                    color,
                    scale: obj
                        .get("scale")
                        .and_then(Value::as_u64)
                        .map(|v| v.clamp(1, 8) as u32)
                        .unwrap_or(2),
                })
            }
            other => Err(format!("Unsupported annotation type '{other}'.")),
        }
    }
}

fn req_i32(obj: &serde_json::Map<String, Value>, key: &str) -> Result<i32, String> {
    obj.get(key)
        .and_then(Value::as_i64)
        .and_then(|v| i32::try_from(v).ok())
        .ok_or_else(|| format!("Annotation field '{key}' must be an integer."))
}

fn req_points(obj: &serde_json::Map<String, Value>) -> Result<Vec<(i32, i32)>, String> {
    let arr = obj
        .get("points")
        .and_then(Value::as_array)
        .ok_or_else(|| "Annotation missing 'points' array.".to_string())?;
    let mut out = Vec::with_capacity(arr.len());
    for pt in arr {
        let Some(pair) = pt.as_array() else {
            return Err("Each annotation point must be [x, y].".to_string());
        };
        if pair.len() != 2 {
            return Err("Each annotation point must have 2 coordinates.".to_string());
        }
        let x = pair[0]
            .as_i64()
            .and_then(|v| i32::try_from(v).ok())
            .ok_or_else(|| "Point x must be an integer.".to_string())?;
        let y = pair[1]
            .as_i64()
            .and_then(|v| i32::try_from(v).ok())
            .ok_or_else(|| "Point y must be an integer.".to_string())?;
        out.push((x, y));
    }
    Ok(out)
}

/// Editable capture document with undo/redo stack and lazy monotonically bumped revision.
#[derive(Debug, Clone)]
pub struct AnnotationDocument {
    base: RgbaBuffer,
    selection: Option<PixelRect>,
    annotations: Vec<Annotation>,
    redo_stack: Vec<Annotation>,
    next_step: u32,
    revision: u64,
    paint_revision: u64,
}

impl AnnotationDocument {
    pub fn new(base: RgbaBuffer) -> Self {
        Self {
            base,
            selection: None,
            annotations: Vec::new(),
            redo_stack: Vec::new(),
            next_step: 1,
            revision: 1,
            paint_revision: 1,
        }
    }

    pub fn base(&self) -> &RgbaBuffer {
        &self.base
    }

    pub fn selection(&self) -> Option<PixelRect> {
        self.selection
    }

    pub fn set_selection(&mut self, region: Option<PixelRect>) {
        let clamped = region
            .map(|r| r.clamp_to(self.base.bounds()))
            .filter(|r| !r.is_empty());
        if clamped != self.selection {
            self.selection = clamped;
            self.revision += 1;
        }
    }

    pub fn annotations(&self) -> &[Annotation] {
        &self.annotations
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Monotonically bumped only when annotations change (not when selection moves or resizes),
    /// so UI caches avoid re-cloning large desktop bitmaps during selection drags.
    pub fn paint_revision(&self) -> u64 {
        self.paint_revision
    }

    pub fn next_step_number(&self) -> u32 {
        self.next_step
    }

    pub fn can_undo(&self) -> bool {
        !self.annotations.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo_stack.is_empty()
    }

    pub fn push(&mut self, annotation: Annotation) {
        if let Annotation::Step { number, .. } = &annotation {
            self.next_step = self.next_step.max(number.saturating_add(1));
        }
        self.annotations.push(annotation);
        self.redo_stack.clear();
        self.revision += 1;
        self.paint_revision += 1;
    }

    pub fn undo(&mut self) -> Option<Annotation> {
        let item = self.annotations.pop()?;
        if let Annotation::Step { .. } = &item {
            self.recompute_next_step();
        }
        self.redo_stack.push(item.clone());
        self.revision += 1;
        self.paint_revision += 1;
        Some(item)
    }

    pub fn redo(&mut self) -> Option<Annotation> {
        let item = self.redo_stack.pop()?;
        if let Annotation::Step { number, .. } = &item {
            self.next_step = self.next_step.max(number.saturating_add(1));
        }
        self.annotations.push(item.clone());
        self.revision += 1;
        self.paint_revision += 1;
        Some(item)
    }

    pub fn clear_annotations(&mut self) {
        if !self.annotations.is_empty() || !self.redo_stack.is_empty() {
            self.annotations.clear();
            self.redo_stack.clear();
            self.next_step = 1;
            self.revision += 1;
            self.paint_revision += 1;
        }
    }

    fn recompute_next_step(&mut self) {
        let max_num = self
            .annotations
            .iter()
            .filter_map(|a| match a {
                Annotation::Step { number, .. } => Some(*number),
                _ => None,
            })
            .max()
            .unwrap_or(0);
        self.next_step = max_num.saturating_add(1);
    }

    /// Renders all annotations onto a clone of the full base image.
    pub fn render_full(&self) -> RgbaBuffer {
        let mut out = self.base.clone();
        for ann in &self.annotations {
            apply_annotation(&mut out, ann);
        }
        out
    }

    /// Renders all annotations and crops to the current selection (if set).
    pub fn render_export(&self) -> RgbaBuffer {
        let full = self.render_full();
        if let Some(sel) = self.selection
            && let Some(cropped) = full.crop(sel)
        {
            return cropped;
        }
        full
    }
}

/// Applies one annotation primitive to `buf` in place.
pub fn apply_annotation(buf: &mut RgbaBuffer, annotation: &Annotation) {
    match annotation {
        Annotation::Rect {
            rect,
            color,
            stroke_width,
            filled,
        } => {
            if *filled {
                fill_rect(buf, *rect, color.to_array());
            } else {
                draw_rect_outline(buf, *rect, color.to_array(), *stroke_width);
            }
        }
        Annotation::Ellipse {
            rect,
            color,
            stroke_width,
            filled,
        } => {
            if *filled {
                fill_ellipse(buf, *rect, color.to_array());
            } else {
                draw_ellipse_outline(buf, *rect, color.to_array(), *stroke_width);
            }
        }
        Annotation::Line {
            x0,
            y0,
            x1,
            y1,
            color,
            stroke_width,
        } => {
            draw_thick_line(buf, *x0, *y0, *x1, *y1, *stroke_width, color.to_array());
        }
        Annotation::Arrow {
            x0,
            y0,
            x1,
            y1,
            color,
            stroke_width,
        } => {
            draw_arrow(buf, *x0, *y0, *x1, *y1, *stroke_width, color.to_array());
        }
        Annotation::Pen {
            points,
            color,
            stroke_width,
        } => {
            draw_polyline(buf, points, *stroke_width, color.to_array());
        }
        Annotation::Highlighter {
            points,
            color,
            stroke_width,
        } => {
            let alpha = if color.a == 255 { 110 } else { color.a };
            let hl = RgbaColor::rgba(color.r, color.g, color.b, alpha);
            draw_highlighter_polyline(buf, points, *stroke_width, hl.to_array());
        }
        Annotation::Mosaic { rect, block_size } => {
            apply_mosaic(buf, *rect, *block_size);
        }
        Annotation::Blur { rect, radius } => {
            apply_box_blur(buf, *rect, *radius);
        }
        Annotation::Step {
            x,
            y,
            number,
            color,
            radius,
        } => {
            draw_step_badge(buf, *x, *y, *number, color.to_array(), *radius);
        }
        Annotation::Text {
            x,
            y,
            text,
            color,
            scale,
        } => {
            draw_bitmap_text(buf, *x, *y, text, color.to_array(), *scale);
        }
    }
}

pub fn fill_rect(buf: &mut RgbaBuffer, rect: PixelRect, color: [u8; 4]) {
    let clamped = rect.clamp_to(buf.bounds());
    for y in clamped.y..clamped.y + clamped.height as i32 {
        for x in clamped.x..clamped.x + clamped.width as i32 {
            buf.blend_pixel(x, y, color);
        }
    }
}

pub fn draw_rect_outline(buf: &mut RgbaBuffer, rect: PixelRect, color: [u8; 4], stroke_width: u32) {
    let clamped = rect.clamp_to(buf.bounds());
    if clamped.is_empty() {
        return;
    }
    let t = stroke_width.max(1).min(clamped.width.min(clamped.height));
    let x0 = clamped.x;
    let y0 = clamped.y;
    let w = clamped.width;
    let h = clamped.height;
    let ti = t as i32;
    fill_rect(buf, PixelRect::new(x0, y0, w, t), color);
    if h > t {
        fill_rect(buf, PixelRect::new(x0, y0 + h as i32 - ti, w, t), color);
    }
    if h > t * 2 {
        let mid_h = h - t * 2;
        fill_rect(buf, PixelRect::new(x0, y0 + ti, t, mid_h), color);
        if w > t {
            fill_rect(
                buf,
                PixelRect::new(x0 + w as i32 - ti, y0 + ti, t, mid_h),
                color,
            );
        }
    }
}

pub fn fill_ellipse(buf: &mut RgbaBuffer, rect: PixelRect, color: [u8; 4]) {
    let clamped = rect.clamp_to(buf.bounds());
    if clamped.is_empty() {
        return;
    }
    let cx = f64::from(rect.x) + f64::from(rect.width) / 2.0;
    let cy = f64::from(rect.y) + f64::from(rect.height) / 2.0;
    let rx = (f64::from(rect.width) / 2.0).max(0.5);
    let ry = (f64::from(rect.height) / 2.0).max(0.5);

    for y in clamped.y..clamped.y + clamped.height as i32 {
        let ny = (f64::from(y) + 0.5 - cy) / ry;
        for x in clamped.x..clamped.x + clamped.width as i32 {
            let nx = (f64::from(x) + 0.5 - cx) / rx;
            if nx * nx + ny * ny <= 1.0 {
                buf.blend_pixel(x, y, color);
            }
        }
    }
}

pub fn draw_ellipse_outline(
    buf: &mut RgbaBuffer,
    rect: PixelRect,
    color: [u8; 4],
    stroke_width: u32,
) {
    let clamped = rect.clamp_to(buf.bounds());
    if clamped.is_empty() {
        return;
    }
    let t = f64::from(stroke_width.max(1));
    let cx = f64::from(rect.x) + f64::from(rect.width) / 2.0;
    let cy = f64::from(rect.y) + f64::from(rect.height) / 2.0;
    let outer_rx = (f64::from(rect.width) / 2.0).max(0.5);
    let outer_ry = (f64::from(rect.height) / 2.0).max(0.5);
    let inner_rx = (outer_rx - t).max(0.0);
    let inner_ry = (outer_ry - t).max(0.0);

    for y in clamped.y..clamped.y + clamped.height as i32 {
        let dy = f64::from(y) + 0.5 - cy;
        let o_y = (dy / outer_ry) * (dy / outer_ry);
        let i_y = if inner_ry > 0.0 {
            (dy / inner_ry) * (dy / inner_ry)
        } else {
            2.0
        };
        for x in clamped.x..clamped.x + clamped.width as i32 {
            let dx = f64::from(x) + 0.5 - cx;
            let o_d = (dx / outer_rx) * (dx / outer_rx) + o_y;
            if o_d > 1.0 {
                continue;
            }
            let i_d = if inner_rx > 0.0 && inner_ry > 0.0 {
                (dx / inner_rx) * (dx / inner_rx) + i_y
            } else {
                2.0
            };
            if i_d >= 1.0 {
                buf.blend_pixel(x, y, color);
            }
        }
    }
}

fn fill_disc(buf: &mut RgbaBuffer, cx: i32, cy: i32, radius: f64, color: [u8; 4]) {
    let r_ceil = radius.ceil() as i32;
    let r2 = radius * radius;
    for dy in -r_ceil..=r_ceil {
        for dx in -r_ceil..=r_ceil {
            if f64::from(dx * dx + dy * dy) <= r2 {
                buf.blend_pixel(cx.saturating_add(dx), cy.saturating_add(dy), color);
            }
        }
    }
}

pub fn draw_thick_line(
    buf: &mut RgbaBuffer,
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
    stroke_width: u32,
    color: [u8; 4],
) {
    let radius = (f64::from(stroke_width.max(1)) / 2.0).max(0.5);
    let dx = f64::from(x1) - f64::from(x0);
    let dy = f64::from(y1) - f64::from(y0);
    let steps = dx.abs().max(dy.abs()).ceil() as i32;
    if steps == 0 {
        fill_disc(buf, x0, y0, radius, color);
        return;
    }
    for i in 0..=steps {
        let t = f64::from(i) / f64::from(steps);
        let px = (f64::from(x0) + dx * t).round() as i32;
        let py = (f64::from(y0) + dy * t).round() as i32;
        fill_disc(buf, px, py, radius, color);
    }
}

pub fn draw_polyline(
    buf: &mut RgbaBuffer,
    points: &[(i32, i32)],
    stroke_width: u32,
    color: [u8; 4],
) {
    if points.is_empty() {
        return;
    }
    if points.len() == 1 {
        let (x, y) = points[0];
        draw_thick_line(buf, x, y, x, y, stroke_width, color);
        return;
    }
    for pair in points.windows(2) {
        let (x0, y0) = pair[0];
        let (x1, y1) = pair[1];
        draw_thick_line(buf, x0, y0, x1, y1, stroke_width, color);
    }
}

/// Draws a translucent highlighter polyline using a coverage mask so overlapping discs
/// blend once with uniform alpha rather than compounding darker at every step.
pub fn draw_highlighter_polyline(
    buf: &mut RgbaBuffer,
    points: &[(i32, i32)],
    stroke_width: u32,
    color: [u8; 4],
) {
    if points.is_empty() || color[3] == 0 {
        return;
    }
    let radius = (f64::from(stroke_width.max(2)) / 2.0).max(1.0);
    let pad = radius.ceil() as i32;
    let mut min_x = points[0].0;
    let mut max_x = points[0].0;
    let mut min_y = points[0].1;
    let mut max_y = points[0].1;
    for &(x, y) in &points[1..] {
        min_x = min_x.min(x);
        max_x = max_x.max(x);
        min_y = min_y.min(y);
        max_y = max_y.max(y);
    }
    let bbox = PixelRect::new(
        min_x.saturating_sub(pad),
        min_y.saturating_sub(pad),
        (max_x.saturating_sub(min_x) + pad * 2 + 1).max(0) as u32,
        (max_y.saturating_sub(min_y) + pad * 2 + 1).max(0) as u32,
    )
    .clamp_to(buf.bounds());
    if bbox.is_empty() {
        return;
    }

    let w = bbox.width as usize;
    let h = bbox.height as usize;
    let mut mask = vec![false; w * h];
    let r2 = radius * radius;
    let stamp = |mask: &mut [bool], cx: i32, cy: i32| {
        for dy in -pad..=pad {
            let py = cy.saturating_add(dy);
            if py < bbox.y || py >= bbox.y + bbox.height as i32 {
                continue;
            }
            for dx in -pad..=pad {
                if f64::from(dx * dx + dy * dy) > r2 {
                    continue;
                }
                let px = cx.saturating_add(dx);
                if px < bbox.x || px >= bbox.x + bbox.width as i32 {
                    continue;
                }
                let idx = (py - bbox.y) as usize * w + (px - bbox.x) as usize;
                mask[idx] = true;
            }
        }
    };

    if points.len() == 1 {
        stamp(&mut mask, points[0].0, points[0].1);
    } else {
        for pair in points.windows(2) {
            let (x0, y0) = pair[0];
            let (x1, y1) = pair[1];
            let dx = f64::from(x1 - x0);
            let dy = f64::from(y1 - y0);
            let steps = dx.abs().max(dy.abs()).ceil() as i32;
            if steps == 0 {
                stamp(&mut mask, x0, y0);
            } else {
                for i in 0..=steps {
                    let t = f64::from(i) / f64::from(steps);
                    stamp(
                        &mut mask,
                        (f64::from(x0) + dx * t).round() as i32,
                        (f64::from(y0) + dy * t).round() as i32,
                    );
                }
            }
        }
    }

    for my in 0..h {
        for mx in 0..w {
            if mask[my * w + mx] {
                buf.blend_pixel(bbox.x + mx as i32, bbox.y + my as i32, color);
            }
        }
    }
}

pub fn draw_arrow(
    buf: &mut RgbaBuffer,
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
    stroke_width: u32,
    color: [u8; 4],
) {
    let dx = f64::from(x1) - f64::from(x0);
    let dy = f64::from(y1) - f64::from(y0);
    let len = (dx * dx + dy * dy).sqrt();
    if len < 1.0 {
        draw_thick_line(buf, x0, y0, x1, y1, stroke_width, color);
        return;
    }

    let head_len = (f64::from(stroke_width.max(1)) * 4.2)
        .max(12.0)
        .min(len * 0.65);
    let head_half_width = head_len * 0.55;
    let ux = dx / len;
    let uy = dy / len;
    let px = -uy;
    let py = ux;

    let base_x = f64::from(x1) - ux * head_len;
    let base_y = f64::from(y1) - uy * head_len;
    let shaft_end_x = (base_x + ux * (head_len * 0.2)).round() as i32;
    let shaft_end_y = (base_y + uy * (head_len * 0.2)).round() as i32;
    draw_thick_line(buf, x0, y0, shaft_end_x, shaft_end_y, stroke_width, color);

    let p1 = (f64::from(x1), f64::from(y1));
    let p2 = (base_x + px * head_half_width, base_y + py * head_half_width);
    let p3 = (base_x - px * head_half_width, base_y - py * head_half_width);
    fill_triangle(buf, p1, p2, p3, color);
}

fn fill_triangle(
    buf: &mut RgbaBuffer,
    a: (f64, f64),
    b: (f64, f64),
    c: (f64, f64),
    color: [u8; 4],
) {
    let min_x = a.0.min(b.0).min(c.0).floor().max(0.0) as i32;
    let max_x = a
        .0
        .max(b.0)
        .max(c.0)
        .ceil()
        .min(f64::from(buf.width) - 1.0) as i32;
    let min_y = a.1.min(b.1).min(c.1).floor().max(0.0) as i32;
    let max_y = a
        .1
        .max(b.1)
        .max(c.1)
        .ceil()
        .min(f64::from(buf.height) - 1.0) as i32;

    let edge = |p0: (f64, f64), p1: (f64, f64), p: (f64, f64)| {
        (p.0 - p0.0) * (p1.1 - p0.1) - (p.1 - p0.1) * (p1.0 - p0.0)
    };
    let area = edge(a, b, c);
    if area.abs() < f64::EPSILON {
        return;
    }

    for y in min_y..=max_y {
        for x in min_x..=max_x {
            let p = (f64::from(x) + 0.5, f64::from(y) + 0.5);
            let w0 = edge(b, c, p);
            let w1 = edge(c, a, p);
            let w2 = edge(a, b, p);
            let inside = if area > 0.0 {
                w0 >= 0.0 && w1 >= 0.0 && w2 >= 0.0
            } else {
                w0 <= 0.0 && w1 <= 0.0 && w2 <= 0.0
            };
            if inside {
                buf.blend_pixel(x, y, color);
            }
        }
    }
}

/// Replaces each `block_size × block_size` tile inside `rect` with its mean RGBA value.
pub fn apply_mosaic(buf: &mut RgbaBuffer, rect: PixelRect, block_size: u32) {
    let clamped = rect.clamp_to(buf.bounds());
    if clamped.is_empty() {
        return;
    }
    let step = block_size.max(2) as i32;
    let end_x = clamped.x + clamped.width as i32;
    let end_y = clamped.y + clamped.height as i32;

    let mut by = clamped.y;
    while by < end_y {
        let tile_end_y = (by + step).min(end_y);
        let mut bx = clamped.x;
        while bx < end_x {
            let tile_end_x = (bx + step).min(end_x);
            let mut sums = [0u64; 4];
            let mut count = 0u64;
            for y in by..tile_end_y {
                for x in bx..tile_end_x {
                    if let Some(px) = buf.get_pixel(x, y) {
                        for c in 0..4 {
                            sums[c] += u64::from(px[c]);
                        }
                        count += 1;
                    }
                }
            }
            if count > 0 {
                let avg = [
                    ((sums[0] + count / 2) / count) as u8,
                    ((sums[1] + count / 2) / count) as u8,
                    ((sums[2] + count / 2) / count) as u8,
                    ((sums[3] + count / 2) / count) as u8,
                ];
                for y in by..tile_end_y {
                    for x in bx..tile_end_x {
                        buf.put_pixel(x, y, avg);
                    }
                }
            }
            bx += step;
        }
        by += step;
    }
}

/// Separable horizontal + vertical box blur over `rect` with edge clamping.
pub fn apply_box_blur(buf: &mut RgbaBuffer, rect: PixelRect, radius: u32) {
    let clamped = rect.clamp_to(buf.bounds());
    if clamped.is_empty() || radius == 0 {
        return;
    }
    let w = clamped.width as usize;
    let h = clamped.height as usize;
    let r = radius.min(32) as usize;
    let kernel = (r * 2 + 1) as u64;

    let mut region = vec![0u8; w * h * 4];
    for y in 0..h {
        for x in 0..w {
            let px = buf
                .get_pixel(clamped.x + x as i32, clamped.y + y as i32)
                .unwrap_or([0, 0, 0, 255]);
            let i = (y * w + x) * 4;
            region[i..i + 4].copy_from_slice(&px);
        }
    }

    let mut horiz = vec![0u8; w * h * 4];
    for y in 0..h {
        let row = y * w;
        for x in 0..w {
            let mut sums = [0u64; 4];
            for k in 0..=r * 2 {
                let sx = (x + k).saturating_sub(r).min(w - 1);
                let si = (row + sx) * 4;
                for c in 0..4 {
                    sums[c] += u64::from(region[si + c]);
                }
            }
            let di = (row + x) * 4;
            for c in 0..4 {
                horiz[di + c] = ((sums[c] + kernel / 2) / kernel) as u8;
            }
        }
    }

    for y in 0..h {
        for x in 0..w {
            let mut sums = [0u64; 4];
            for k in 0..=r * 2 {
                let sy = (y + k).saturating_sub(r).min(h - 1);
                let si = (sy * w + x) * 4;
                for c in 0..4 {
                    sums[c] += u64::from(horiz[si + c]);
                }
            }
            let avg = [
                ((sums[0] + kernel / 2) / kernel) as u8,
                ((sums[1] + count_half(kernel)) / kernel) as u8,
                ((sums[2] + kernel / 2) / kernel) as u8,
                ((sums[3] + kernel / 2) / kernel) as u8,
            ];
            buf.put_pixel(clamped.x + x as i32, clamped.y + y as i32, avg);
        }
    }
}

const fn count_half(k: u64) -> u64 {
    k / 2
}

/// Renders a numbered circular callout marker (1..=999) with crisp white bitmap digits.
pub fn draw_step_badge(
    buf: &mut RgbaBuffer,
    cx: i32,
    cy: i32,
    number: u32,
    color: [u8; 4],
    radius: u32,
) {
    let r = radius.clamp(8, 64) as i32;
    let d = (r * 2) as u32;
    let outer = PixelRect::new(cx - r, cy - r, d, d);
    fill_ellipse(buf, outer, [255, 255, 255, 230]);
    let inner_r = (r - 2).max(4);
    let inner = PixelRect::new(cx - inner_r, cy - inner_r, (inner_r * 2) as u32, (inner_r * 2) as u32);
    fill_ellipse(buf, inner, color);

    let label = number.to_string();
    let scale = if label.len() == 1 && r >= 16 {
        2
    } else if r >= 26 {
        2
    } else {
        1
    };
    let text_w = bitmap_text_width(&label, scale) as i32;
    let text_h = (7 * scale) as i32;
    draw_bitmap_text(
        buf,
        cx - text_w / 2,
        cy - text_h / 2,
        &label,
        [255, 255, 255, 255],
        scale,
    );
}

pub fn bitmap_text_width(text: &str, scale: u32) -> u32 {
    let s = scale.max(1);
    let chars = text.chars().count() as u32;
    if chars == 0 {
        0
    } else {
        chars * 6 * s - s
    }
}

pub fn draw_bitmap_text(
    buf: &mut RgbaBuffer,
    x: i32,
    y: i32,
    text: &str,
    color: [u8; 4],
    scale: u32,
) {
    let s = scale.clamp(1, 8) as i32;
    let mut cursor_x = x;
    let mut cursor_y = y;
    for ch in text.chars() {
        if ch == '\n' {
            cursor_x = x;
            cursor_y = cursor_y.saturating_add(9 * s);
            continue;
        }
        let glyph = glyph_5x7(ch);
        for (row, bits) in glyph.iter().enumerate() {
            for col in 0..5 {
                if (bits & (1 << (4 - col))) != 0 {
                    for sy in 0..s {
                        for sx in 0..s {
                            buf.blend_pixel(
                                cursor_x + col * s + sx,
                                cursor_y + row as i32 * s + sy,
                                color,
                            );
                        }
                    }
                }
            }
        }
        cursor_x = cursor_x.saturating_add(6 * s);
    }
}

/// Compact 5×7 monochrome bitmap font for digits, Latin letters, and common symbols.
fn glyph_5x7(ch: char) -> [u8; 7] {
    match ch.to_ascii_uppercase() {
        '0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
        '1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        '2' => [0x0E, 0x11, 0x01, 0x02, 0x04, 0x08, 0x1F],
        '3' => [0x1F, 0x02, 0x04, 0x02, 0x01, 0x11, 0x0E],
        '4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
        '5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
        '6' => [0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x0E],
        '7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        '8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        '9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C],
        'A' => [0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'B' => [0x1E, 0x11, 0x11, 0x1E, 0x11, 0x11, 0x1E],
        'C' => [0x0E, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0E],
        'D' => [0x1C, 0x12, 0x11, 0x11, 0x11, 0x12, 0x1C],
        'E' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F],
        'F' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10],
        'G' => [0x0E, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0F],
        'H' => [0x11, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'I' => [0x0E, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        'J' => [0x07, 0x02, 0x02, 0x02, 0x02, 0x12, 0x0C],
        'K' => [0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11],
        'L' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1F],
        'M' => [0x11, 0x1B, 0x15, 0x15, 0x11, 0x11, 0x11],
        'N' => [0x11, 0x19, 0x15, 0x13, 0x11, 0x11, 0x11],
        'O' => [0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'P' => [0x1E, 0x11, 0x11, 0x1E, 0x10, 0x10, 0x10],
        'Q' => [0x0E, 0x11, 0x11, 0x11, 0x15, 0x12, 0x0D],
        'R' => [0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11],
        'S' => [0x0F, 0x10, 0x10, 0x0E, 0x01, 0x01, 0x1E],
        'T' => [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        'U' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'V' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x0A, 0x04],
        'W' => [0x11, 0x11, 0x11, 0x15, 0x15, 0x1B, 0x11],
        'X' | '×' => [0x11, 0x11, 0x0A, 0x04, 0x0A, 0x11, 0x11],
        'Y' => [0x11, 0x11, 0x0A, 0x04, 0x04, 0x04, 0x04],
        'Z' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1F],
        '-' => [0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00],
        '+' => [0x00, 0x04, 0x04, 0x1F, 0x04, 0x04, 0x00],
        '.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x0C, 0x0C],
        ':' => [0x00, 0x0C, 0x0C, 0x00, 0x0C, 0x0C, 0x00],
        '/' => [0x01, 0x02, 0x02, 0x04, 0x08, 0x08, 0x10],
        '(' => [0x02, 0x04, 0x08, 0x08, 0x08, 0x04, 0x02],
        ')' => [0x08, 0x04, 0x02, 0x02, 0x02, 0x04, 0x08],
        '!' => [0x04, 0x04, 0x04, 0x04, 0x04, 0x00, 0x04],
        '?' => [0x0E, 0x11, 0x01, 0x02, 0x04, 0x00, 0x04],
        ' ' => [0x00; 7],
        _ => [0x1F, 0x11, 0x11, 0x11, 0x11, 0x11, 0x1F],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn region_normalization_clamping_and_multi_monitor_coords() {
        let r = PixelRect::from_points(100, 80, 40, 20);
        assert_eq!(r, PixelRect::new(40, 20, 60, 60));
        assert!(r.contains(40, 20));
        assert!(!r.contains(100, 80));

        let left = DisplayInfo {
            id: "left".to_string(),
            name: "Secondary".to_string(),
            bounds: PixelRect::new(-1920, 0, 1920, 1080),
            work_area: PixelRect::new(-1920, 0, 1920, 1040),
            logical_x: -1920.0,
            logical_y: 0.0,
            logical_width: 1920.0,
            logical_height: 1080.0,
            scale: 1.0,
            primary: false,
        };
        let main = DisplayInfo {
            id: "main".to_string(),
            name: "Primary HiDPI".to_string(),
            bounds: PixelRect::new(0, 0, 3840, 2160),
            work_area: PixelRect::new(0, 0, 3840, 2080),
            logical_x: 0.0,
            logical_y: 0.0,
            logical_width: 1920.0,
            logical_height: 1080.0,
            scale: 2.0,
            primary: true,
        };
        let desktop = virtual_desktop_bounds(&[left.clone(), main.clone()]).unwrap();
        assert_eq!(desktop, PixelRect::new(-1920, 0, 5760, 2160));
        assert_eq!(main.physical_to_logical(1000, 500), (500.0, 250.0));
        assert_eq!(main.logical_to_physical(500.0, 250.0), (1000, 500));
        assert_eq!(left.logical_to_physical(-100.0, 50.0), (-100, 50));

        let moved = PixelRect::new(3700, 2000, 300, 200).translate_clamped(200, 200, main.bounds);
        assert_eq!(moved, PixelRect::new(3540, 1960, 300, 200));
    }

    #[test]
    fn window_hit_test_respects_z_order_minimized_and_exclusions() {
        let windows = vec![
            WindowInfo {
                id: 1,
                title: "Overlay".to_string(),
                owner_name: "mpt-capture".to_string(),
                bounds: PixelRect::new(0, 0, 800, 600),
                z_order: 0,
                is_minimized: false,
            },
            WindowInfo {
                id: 2,
                title: "Minimized".to_string(),
                owner_name: "app".to_string(),
                bounds: PixelRect::new(0, 0, 800, 600),
                z_order: 1,
                is_minimized: true,
            },
            WindowInfo {
                id: 3,
                title: "Front App".to_string(),
                owner_name: "editor".to_string(),
                bounds: PixelRect::new(100, 100, 300, 200),
                z_order: 2,
                is_minimized: false,
            },
            WindowInfo {
                id: 4,
                title: "Back App".to_string(),
                owner_name: "browser".to_string(),
                bounds: PixelRect::new(0, 0, 800, 600),
                z_order: 3,
                is_minimized: false,
            },
        ];

        assert_eq!(hit_test_window(&windows, 150, 150, &[1]).unwrap().id, 3);
        assert_eq!(hit_test_window(&windows, 50, 50, &[1]).unwrap().id, 4);
        assert!(hit_test_window(&windows, 900, 900, &[1]).is_none());
    }

    #[test]
    fn resize_handles_hit_test_and_clamp_properly() {
        let bounds = PixelRect::new(0, 0, 200, 150);
        let region = PixelRect::new(20, 30, 80, 60);
        assert_eq!(
            hit_test_region_handle(region, 20, 30, 6),
            Some(ResizeHandle::TopLeft)
        );
        assert_eq!(
            hit_test_region_handle(region, 100, 90, 6),
            Some(ResizeHandle::BottomRight)
        );
        assert_eq!(
            hit_test_region_handle(region, 60, 30, 6),
            Some(ResizeHandle::Top)
        );
        assert_eq!(
            hit_test_region_handle(region, 60, 60, 6),
            Some(ResizeHandle::Move)
        );
        assert_eq!(hit_test_region_handle(region, 180, 140, 6), None);

        let grown = apply_resize_handle(region, ResizeHandle::BottomRight, 500, 500, bounds);
        assert_eq!(grown, PixelRect::new(20, 30, 180, 120));
        let tiny = apply_resize_handle(region, ResizeHandle::Left, 500, 0, bounds);
        assert_eq!(tiny.width, 1);
    }

    #[test]
    fn porter_duff_blend_crop_mosaic_and_blur_arithmetic() {
        let mut buf = RgbaBuffer::new_filled(8, 8, [0, 0, 0, 255]).unwrap();
        // 50% red over opaque black should be approximately (128, 0, 0, 255).
        buf.blend_pixel(0, 0, [255, 0, 0, 128]);
        let p = buf.get_pixel(0, 0).unwrap();
        assert!((p[0] as i32 - 128).abs() <= 1);
        assert_eq!(p[1], 0);
        assert_eq!(p[2], 0);
        assert_eq!(p[3], 255);

        // Mosaic averages a 4x4 block with two 255-white and two 0-black rows -> 128 gray.
        let mut checker = RgbaBuffer::new_filled(4, 4, [0, 0, 0, 255]).unwrap();
        for y in 0..2 {
            for x in 0..4 {
                checker.put_pixel(x, y, [255, 255, 255, 255]);
            }
        }
        apply_mosaic(&mut checker, PixelRect::new(0, 0, 4, 4), 4);
        let m = checker.get_pixel(2, 2).unwrap();
        assert!((m[0] as i32 - 128).abs() <= 1);
        assert_eq!(m[0], m[1]);
        assert_eq!(m[1], m[2]);

        // Box blur diffuses a single white impulse outward symmetrically.
        let mut impulse = RgbaBuffer::new_filled(9, 9, [0, 0, 0, 255]).unwrap();
        impulse.put_pixel(4, 4, [255, 255, 255, 255]);
        apply_box_blur(&mut impulse, PixelRect::new(0, 0, 9, 9), 1);
        assert!(impulse.get_pixel(4, 4).unwrap()[0] < 255);
        assert!(impulse.get_pixel(3, 4).unwrap()[0] > 0);
        assert_eq!(impulse.get_pixel(3, 4), impulse.get_pixel(5, 4));
        assert_eq!(impulse.get_pixel(4, 3), impulse.get_pixel(4, 5));

        // Crop produces exact sub-region dimensions and pixels.
        let mut grad = RgbaBuffer::new_filled(10, 10, [0, 0, 0, 255]).unwrap();
        grad.put_pixel(5, 6, [12, 34, 56, 255]);
        let cropped = grad.crop(PixelRect::new(4, 5, 3, 4)).unwrap();
        assert_eq!((cropped.width, cropped.height), (3, 4));
        assert_eq!(cropped.get_pixel(1, 1), Some([12, 34, 56, 255]));
    }

    #[test]
    fn highlighter_does_not_compound_alpha_and_doc_undo_redo_works() {
        let base = RgbaBuffer::new_filled(40, 40, [255, 255, 255, 255]).unwrap();
        let mut doc = AnnotationDocument::new(base);
        doc.push(Annotation::Highlighter {
            points: vec![(5, 20), (35, 20), (5, 20)], // retraces exact same path
            color: RgbaColor::rgba(0, 0, 0, 100),
            stroke_width: 8,
        });
        let full = doc.render_full();
        let mid = full.get_pixel(20, 20).unwrap();
        // Expect single-pass blend (~155), NOT double-compounded (~94).
        assert!(mid[0] > 140 && mid[0] < 170, "got {}", mid[0]);

        doc.push(Annotation::Rect {
            rect: PixelRect::new(2, 2, 10, 10),
            color: RgbaColor::RED,
            stroke_width: 2,
            filled: false,
        });
        doc.push(Annotation::Arrow {
            x0: 5,
            y0: 5,
            x1: 30,
            y1: 30,
            color: RgbaColor::BLUE,
            stroke_width: 2,
        });
        doc.push(Annotation::Step {
            x: 20,
            y: 10,
            number: 1,
            color: RgbaColor::GREEN,
            radius: 10,
        });
        doc.set_selection(Some(PixelRect::new(0, 0, 32, 32)));
        let rendered = doc.render_export();
        assert_eq!((rendered.width, rendered.height), (32, 32));
        assert_eq!(rendered.get_pixel(2, 2), Some(RgbaColor::RED.to_array()));
        assert_eq!(rendered.get_pixel(29, 29), Some(RgbaColor::BLUE.to_array()));

        assert!(doc.can_undo());
        assert_eq!(doc.next_step_number(), 2);
        doc.undo();
        assert_eq!(doc.next_step_number(), 1);
        assert!(doc.can_redo());
        doc.redo();
        assert_eq!(doc.next_step_number(), 2);
        doc.clear_annotations();
        assert!(!doc.can_undo());
        assert_eq!(doc.next_step_number(), 1);
    }

    #[test]
    fn annotation_json_roundtrip_and_color_parsing() {
        assert_eq!(RgbaColor::from_hex("#ef4444").unwrap(), RgbaColor::RED);
        assert_eq!(
            RgbaColor::from_hex("11223380").unwrap(),
            RgbaColor::rgba(0x11, 0x22, 0x33, 0x80)
        );
        assert!(RgbaColor::from_hex("#12345").is_err());

        let sample = Annotation::Arrow {
            x0: 1,
            y0: 2,
            x1: 30,
            y1: 40,
            color: RgbaColor::BLUE,
            stroke_width: 4,
        };
        let decoded = Annotation::from_json(&sample.to_json()).unwrap();
        assert_eq!(decoded, sample);

        let text = Annotation::Text {
            x: 10,
            y: 12,
            text: "OK".to_string(),
            color: RgbaColor::WHITE,
            scale: 2,
        };
        assert_eq!(Annotation::from_json(&text.to_json()).unwrap(), text);
        assert_eq!(bitmap_text_width("OK", 2), 22);
    }
}
