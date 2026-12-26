//! Native OS screen/monitor/window/region capture using direct Win32 GDI/DWM and macOS
//! CoreGraphics APIs. Never captures automatically and checks OS permissions honestly.

use crate::annotate::{DisplayInfo, PixelRect, RgbaBuffer, WindowInfo, virtual_desktop_bounds};
use anyhow::{Result, anyhow};
use chrono::Utc;
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::PngEncoder;
use image::codecs::webp::WebPEncoder;
use image::{ExtendedColorType, ImageEncoder};
use serde::{Deserialize, Serialize};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CapturePermissions {
    pub screen_capture: bool,
    pub accessibility: bool,
    pub platform: String,
    pub hint: String,
}

/// Injectable OS capture boundary for deterministic tests without reading the user's screen.
pub trait NativeCaptureProvider: Send + Sync {
    fn permissions(&self) -> CapturePermissions;
    fn list_displays(&self) -> Result<Vec<DisplayInfo>>;
    fn list_windows(&self) -> Result<Vec<WindowInfo>>;
    fn capture_rect(&self, rect: PixelRect) -> Result<RgbaBuffer>;
    fn capture_window(&self, window_id: u64) -> Result<RgbaBuffer>;
}

#[derive(Default)]
pub struct SystemCaptureProvider;

impl NativeCaptureProvider for SystemCaptureProvider {
    fn permissions(&self) -> CapturePermissions {
        check_permissions(false)
    }

    fn list_displays(&self) -> Result<Vec<DisplayInfo>> {
        os_list_displays()
    }

    fn list_windows(&self) -> Result<Vec<WindowInfo>> {
        os_list_windows()
    }

    fn capture_rect(&self, rect: PixelRect) -> Result<RgbaBuffer> {
        let perms = self.permissions();
        if !perms.screen_capture {
            return Err(anyhow!("[MPT_PERMISSION_DENIED] {}", perms.hint));
        }
        if rect.is_empty() {
            return Err(anyhow!("Capture region must be non-empty."));
        }
        os_capture_rect(rect)
    }

    fn capture_window(&self, window_id: u64) -> Result<RgbaBuffer> {
        let perms = self.permissions();
        if !perms.screen_capture {
            return Err(anyhow!("[MPT_PERMISSION_DENIED] {}", perms.hint));
        }
        os_capture_window(window_id)
    }
}

/// Returns the platform-appropriate filename for the `mpt-capture` helper binary.
pub const fn capture_binary_name(is_windows: bool) -> &'static str {
    if is_windows {
        "mpt-capture.exe"
    } else {
        "mpt-capture"
    }
}

/// Enumerates candidate `mpt-capture` helper paths for flat, Windows, and macOS native layouts
/// relative to `current_exe`. Does not touch disk, `PATH`, or filesystem roots.
pub fn capture_binary_candidates(current_exe: &Path, is_windows: bool) -> Vec<PathBuf> {
    fn push_unique(out: &mut Vec<PathBuf>, candidate: PathBuf) {
        if !out.contains(&candidate) {
            out.push(candidate);
        }
    }
    fn push_layout(out: &mut Vec<PathBuf>, root: &Path, bin: &str, is_windows: bool) {
        push_unique(out, root.join(bin));
        push_unique(out, root.join("Helpers").join(bin));
        if !is_windows {
            for bundle in ["MyPowerTools Capture.app", "mpt-capture.app"] {
                push_unique(
                    out,
                    root.join("Helpers")
                        .join(bundle)
                        .join("Contents")
                        .join("MacOS")
                        .join(bin),
                );
            }
        }
        push_unique(out, root.join("bin").join(bin));
    }
    fn dir_name(p: &Path) -> String {
        p.file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase()
    }

    let bin = capture_binary_name(is_windows);
    let mut out = Vec::new();
    let Some(exe_dir) = current_exe.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return out;
    };

    push_unique(&mut out, exe_dir.join(bin));
    let cur = dir_name(exe_dir);

    // macOS nested helper bundle: <App>.app/Contents/MacOS/Helpers/<Helper>.app/Contents/MacOS/<exe>
    if !is_windows
        && cur == "macos"
        && let Some(contents) = exe_dir.parent().filter(|p| dir_name(p) == "contents")
        && let Some(helper_app) = contents.parent().filter(|p| dir_name(p).ends_with(".app"))
        && let Some(helpers_dir) = helper_app.parent().filter(|p| dir_name(p) == "helpers")
    {
        push_unique(&mut out, helpers_dir.join(bin));
        for bundle in ["MyPowerTools Capture.app", "mpt-capture.app"] {
            push_unique(
                &mut out,
                helpers_dir.join(bundle).join("Contents").join("MacOS").join(bin),
            );
        }
        if let Some(app_macos) = helpers_dir.parent().filter(|p| p.parent().is_some()) {
            push_layout(&mut out, app_macos, bin, false);
        }
        return out;
    }

    push_layout(&mut out, exe_dir, bin, is_windows);
    if matches!(cur.as_str(), "helpers" | "bin") {
        if cur == "helpers" && !is_windows {
            for bundle in ["MyPowerTools Capture.app", "mpt-capture.app"] {
                push_unique(
                    &mut out,
                    exe_dir.join(bundle).join("Contents").join("MacOS").join(bin),
                );
            }
        }
        if let Some(root) = exe_dir.parent().filter(|p| p.parent().is_some()) {
            push_layout(&mut out, root, bin, is_windows);
        }
    } else if let Some(parent) = exe_dir.parent()
        && matches!(
            dir_name(parent).as_str(),
            "modules" | "service-units" | "serviceunits"
        )
        && let Some(root) = parent.parent().filter(|p| p.parent().is_some())
    {
        push_layout(&mut out, root, bin, is_windows);
    }
    out
}

/// Resolves the first existing `mpt-capture` helper binary relative to `current_exe`.
pub fn locate_capture_binary_from(current_exe: &Path, is_windows: bool) -> Option<PathBuf> {
    capture_binary_candidates(current_exe, is_windows)
        .into_iter()
        .find(|candidate| candidate.is_file())
}

/// Resolves the `mpt-capture` helper binary for the running executable and current platform.
pub fn locate_capture_binary() -> Option<PathBuf> {
    locate_capture_binary_from(&std::env::current_exe().ok()?, cfg!(windows))
}

/// Checks OS capture and input-injection permissions without prompting unless `prompt` is true.
pub fn check_permissions(prompt: bool) -> CapturePermissions {
    #[cfg(windows)]
    {
        let _ = prompt;
        CapturePermissions {
            screen_capture: true,
            accessibility: true,
            platform: "windows".to_string(),
            hint: "Windows 桌面会话可直接使用原生截图；受保护/提权窗口可能受 UIPI 限制。"
                .to_string(),
        }
    }
    #[cfg(target_os = "macos")]
    {
        #[link(name = "CoreGraphics", kind = "framework")]
        unsafe extern "C" {
            fn CGPreflightScreenCaptureAccess() -> bool;
            fn CGRequestScreenCaptureAccess() -> bool;
        }
        #[link(name = "ApplicationServices", kind = "framework")]
        unsafe extern "C" {
            fn AXIsProcessTrusted() -> bool;
        }

        let screen_capture = unsafe {
            if CGPreflightScreenCaptureAccess() {
                true
            } else if prompt {
                CGRequestScreenCaptureAccess()
            } else {
                false
            }
        };
        let accessibility = unsafe { AXIsProcessTrusted() };
        let hint = match (screen_capture, accessibility) {
            (true, true) => "macOS 屏幕录制与辅助功能权限已就绪。".to_string(),
            (false, _) => {
                "请在「系统设置 › 隐私与安全性 › 屏幕录制」中允许 MyPowerTools 后重试。"
                    .to_string()
            }
            (true, false) => {
                "屏幕录制已授权；如需自动粘贴或触发快捷键，请在「系统设置 › 隐私与安全性 › 辅助功能」中授权。"
                    .to_string()
            }
        };
        CapturePermissions {
            screen_capture,
            accessibility,
            platform: "macos".to_string(),
            hint,
        }
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = prompt;
        CapturePermissions {
            screen_capture: false,
            accessibility: false,
            platform: "linux".to_string(),
            hint: "当前 Linux 平台未启用内置抓屏后端，请使用 Flameshot 或桌面截图门户。"
                .to_string(),
        }
    }
}

/// Captures a specific display, or the primary display / entire virtual desktop when omitted.
pub fn capture_display_or_virtual(
    provider: &dyn NativeCaptureProvider,
    display_id: Option<&str>,
) -> Result<(PixelRect, RgbaBuffer)> {
    let displays = provider.list_displays()?;
    let rect = if let Some(id) = display_id.map(str::trim).filter(|s| !s.is_empty()) {
        displays
            .iter()
            .find(|d| d.id == id || d.name.eq_ignore_ascii_case(id))
            .map(|d| d.bounds)
            .ok_or_else(|| anyhow!("[MPT_NOT_FOUND] 未找到显示器 '{id}'。"))?
    } else if let Some(primary) = displays.iter().find(|d| d.primary) {
        primary.bounds
    } else {
        virtual_desktop_bounds(&displays)
            .ok_or_else(|| anyhow!("[MPT_RUNTIME_UNAVAILABLE] 未检测到可用显示器。"))?
    };
    let image = provider.capture_rect(rect)?;
    Ok((rect, image))
}

/// Encodes an RGBA8 pixel buffer into `png`, `jpeg` (white-flattened), or lossless `webp`.
pub fn encode_rgba(buf: &RgbaBuffer, format: &str, quality: u8) -> Result<(Vec<u8>, &'static str)> {
    let fmt = format.trim().to_ascii_lowercase();
    let mut encoded = Vec::new();
    match fmt.as_str() {
        "jpeg" | "jpg" => {
            let rgb = buf.flatten_onto_white();
            let q = quality.clamp(1, 100);
            JpegEncoder::new_with_quality(&mut encoded, q)
                .write_image(&rgb, buf.width, buf.height, ExtendedColorType::Rgb8)
                .map_err(|e| anyhow!("JPEG 编码失败：{e}"))?;
            Ok((encoded, "jpg"))
        }
        "webp" => {
            WebPEncoder::new_lossless(&mut encoded)
                .write_image(&buf.pixels, buf.width, buf.height, ExtendedColorType::Rgba8)
                .map_err(|e| anyhow!("WebP 编码失败：{e}"))?;
            Ok((encoded, "webp"))
        }
        "png" | "" => {
            PngEncoder::new(&mut encoded)
                .write_image(&buf.pixels, buf.width, buf.height, ExtendedColorType::Rgba8)
                .map_err(|e| anyhow!("PNG 编码失败：{e}"))?;
            Ok((encoded, "png"))
        }
        other => Err(anyhow!("[MPT_VALIDATION_FAILED] 不支持的输出格式 '{other}'。")),
    }
}

/// Saves encoded image bytes atomically using `create_new` collision avoidance when only a
/// directory is specified, or atomic temp+rename when an explicit destination path is provided.
pub fn save_capture_file(
    bytes: &[u8],
    explicit_path: Option<&Path>,
    dir: Option<&Path>,
    ext: &str,
) -> Result<PathBuf> {
    if let Some(target) = explicit_path {
        let parent = target
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .ok_or_else(|| anyhow!("Invalid output path '{}'.", target.display()))?;
        std::fs::create_dir_all(parent)?;
        let tmp = parent.join(format!(
            ".{}.{}.tmp",
            target
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("capture"),
            uuid::Uuid::new_v4().simple()
        ));
        let write_res = (|| -> Result<()> {
            std::fs::write(&tmp, bytes)?;
            std::fs::rename(&tmp, target)?;
            Ok(())
        })();
        if write_res.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        write_res?;
        return Ok(target.to_path_buf());
    }

    let target_dir = dir
        .map(PathBuf::from)
        .or_else(default_pictures_dir)
        .ok_or_else(|| anyhow!("无法确定截图保存目录。"))?;
    std::fs::create_dir_all(&target_dir)?;

    let stamp = Utc::now().format("%Y%m%d-%H%M%S");
    let mut suffix = 0u32;
    loop {
        let name = if suffix == 0 {
            format!("screenshot-{stamp}.{ext}")
        } else {
            format!("screenshot-{stamp}-{suffix}.{ext}")
        };
        let candidate = target_dir.join(name);
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(mut f) => {
                if let Err(err) = f.write_all(bytes).and_then(|()| f.flush()) {
                    drop(f);
                    let _ = std::fs::remove_file(&candidate);
                    return Err(err.into());
                }
                return Ok(candidate);
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                suffix = suffix.saturating_add(1);
                continue;
            }
            Err(err) => return Err(err.into()),
        }
    }
}

fn default_pictures_dir() -> Option<PathBuf> {
    if cfg!(windows) {
        std::env::var_os("USERPROFILE")
            .map(PathBuf::from)
            .map(|p| p.join("Pictures").join("MyPowerTools"))
    } else {
        std::env::var_os("HOME")
            .map(PathBuf::from)
            .map(|p| p.join("Pictures").join("MyPowerTools"))
    }
}

#[cfg(windows)]
mod win_capture {
    use crate::annotate::{DisplayInfo, PixelRect, RgbaBuffer, WindowInfo, bgra_to_rgba_in_place};
    use anyhow::{Result, anyhow};
    use std::ffi::c_void;

    const MONITORINFOF_PRIMARY: u32 = 1;
    const DWMWA_EXTENDED_FRAME_BOUNDS: u32 = 9;
    const DWMWA_CLOAKED: u32 = 14;
    const SRCCOPY: u32 = 0x00CC_0020;
    const CAPTUREBLT: u32 = 0x4000_0000;
    const PW_RENDERFULLCONTENT: u32 = 2;
    const BI_RGB: u32 = 0;
    const DIB_RGB_COLORS: u32 = 0;

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct WinRect {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }

    impl WinRect {
        fn to_pixel_rect(self) -> PixelRect {
            let w = self.right.saturating_sub(self.left).max(0) as u32;
            let h = self.bottom.saturating_sub(self.top).max(0) as u32;
            PixelRect::new(self.left, self.top, w, h)
        }
    }

    #[repr(C)]
    struct MonitorInfoExW {
        cb_size: u32,
        rc_monitor: WinRect,
        rc_work: WinRect,
        dw_flags: u32,
        sz_device: [u16; 32],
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
        fn EnumDisplayMonitors(
            hdc: *mut c_void,
            lprc_clip: *const WinRect,
            lpfn_enum: extern "system" fn(*mut c_void, *mut c_void, *mut WinRect, isize) -> i32,
            dw_data: isize,
        ) -> i32;
        fn GetMonitorInfoW(hmonitor: *mut c_void, lpmi: *mut MonitorInfoExW) -> i32;
        fn EnumWindows(
            lp_enum_func: extern "system" fn(*mut c_void, isize) -> i32,
            l_param: isize,
        ) -> i32;
        fn IsWindow(hwnd: *mut c_void) -> i32;
        fn IsWindowVisible(hwnd: *mut c_void) -> i32;
        fn IsIconic(hwnd: *mut c_void) -> i32;
        fn GetWindowRect(hwnd: *mut c_void, lp_rect: *mut WinRect) -> i32;
        fn GetWindowTextLengthW(hwnd: *mut c_void) -> i32;
        fn GetWindowTextW(hwnd: *mut c_void, lp_string: *mut u16, n_max_count: i32) -> i32;
        fn GetWindowThreadProcessId(hwnd: *mut c_void, lpdw_process_id: *mut u32) -> u32;
        fn GetDC(hwnd: *mut c_void) -> *mut c_void;
        fn ReleaseDC(hwnd: *mut c_void, hdc: *mut c_void) -> i32;
        fn PrintWindow(hwnd: *mut c_void, hdc_blt: *mut c_void, n_flags: u32) -> i32;
    }

    #[link(name = "gdi32")]
    unsafe extern "system" {
        fn CreateCompatibleDC(hdc: *mut c_void) -> *mut c_void;
        fn DeleteDC(hdc: *mut c_void) -> i32;
        fn CreateCompatibleBitmap(hdc: *mut c_void, cx: i32, cy: i32) -> *mut c_void;
        fn SelectObject(hdc: *mut c_void, h: *mut c_void) -> *mut c_void;
        fn DeleteObject(ho: *mut c_void) -> i32;
        fn BitBlt(
            hdc: *mut c_void,
            x: i32,
            y: i32,
            cx: i32,
            cy: i32,
            hdc_src: *mut c_void,
            x1: i32,
            y1: i32,
            rop: u32,
        ) -> i32;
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

    #[link(name = "dwmapi")]
    unsafe extern "system" {
        fn DwmGetWindowAttribute(
            hwnd: *mut c_void,
            dw_attribute: u32,
            pv_attribute: *mut c_void,
            cb_attribute: u32,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LoadLibraryW(lp_lib_file_name: *const u16) -> *mut c_void;
        fn GetProcAddress(h_module: *mut c_void, lp_proc_name: *const u8) -> *mut c_void;
        fn OpenProcess(
            dw_desired_access: u32,
            b_inherit_handle: i32,
            dw_process_id: u32,
        ) -> *mut c_void;
        fn QueryFullProcessImageNameW(
            h_process: *mut c_void,
            dw_flags: u32,
            lp_exe_name: *mut u16,
            lpdw_size: *mut u32,
        ) -> i32;
        fn CloseHandle(h_object: *mut c_void) -> i32;
    }

    struct ScreenDc(*mut c_void);
    impl Drop for ScreenDc {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { ReleaseDC(std::ptr::null_mut(), self.0) };
            }
        }
    }

    struct MemDc(*mut c_void);
    impl Drop for MemDc {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { DeleteDC(self.0) };
            }
        }
    }

    struct GdiObj(*mut c_void);
    impl Drop for GdiObj {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { DeleteObject(self.0) };
            }
        }
    }

    fn monitor_scale(hmonitor: *mut c_void) -> f64 {
        use std::sync::LazyLock;

        type GetDpiForMonitorFn =
            unsafe extern "system" fn(*mut c_void, i32, *mut u32, *mut u32) -> i32;

        static GET_DPI_FOR_MONITOR: LazyLock<Option<GetDpiForMonitorFn>> = LazyLock::new(|| {
            let dll: Vec<u16> = "shcore.dll\0".encode_utf16().collect();
            let hmod = unsafe { LoadLibraryW(dll.as_ptr()) };
            if hmod.is_null() {
                return None;
            }
            let proc = unsafe { GetProcAddress(hmod, b"GetDpiForMonitor\0".as_ptr()) };
            if proc.is_null() {
                None
            } else {
                Some(unsafe { std::mem::transmute::<*mut c_void, GetDpiForMonitorFn>(proc) })
            }
        });

        if let Some(func) = *GET_DPI_FOR_MONITOR {
            let mut dpi_x = 96u32;
            let mut dpi_y = 96u32;
            if unsafe { func(hmonitor, 0, &raw mut dpi_x, &raw mut dpi_y) } == 0 && dpi_x > 0 {
                return f64::from(dpi_x) / 96.0;
            }
        }
        1.0
    }

    extern "system" fn enum_monitor_cb(
        hmonitor: *mut c_void,
        _hdc: *mut c_void,
        _rect: *mut WinRect,
        dw_data: isize,
    ) -> i32 {
        let out = unsafe { &mut *(dw_data as *mut Vec<DisplayInfo>) };
        let mut info = MonitorInfoExW {
            cb_size: std::mem::size_of::<MonitorInfoExW>() as u32,
            rc_monitor: WinRect::default(),
            rc_work: WinRect::default(),
            dw_flags: 0,
            sz_device: [0; 32],
        };
        if unsafe { GetMonitorInfoW(hmonitor, &raw mut info) } == 0 {
            return 1;
        }
        let len = info
            .sz_device
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(info.sz_device.len());
        let name = String::from_utf16_lossy(&info.sz_device[..len]);
        let bounds = info.rc_monitor.to_pixel_rect();
        let work_area = info.rc_work.to_pixel_rect();
        let scale = monitor_scale(hmonitor);
        let primary = (info.dw_flags & MONITORINFOF_PRIMARY) != 0;
        let id = if name.is_empty() {
            format!("display-{}", out.len())
        } else {
            name.clone()
        };
        out.push(DisplayInfo {
            id,
            name,
            bounds,
            work_area,
            logical_x: f64::from(bounds.x) / scale,
            logical_y: f64::from(bounds.y) / scale,
            logical_width: f64::from(bounds.width) / scale,
            logical_height: f64::from(bounds.height) / scale,
            scale,
            primary,
        });
        1
    }

    pub fn list_displays() -> Result<Vec<DisplayInfo>> {
        let mut displays: Vec<DisplayInfo> = Vec::new();
        let ok = unsafe {
            EnumDisplayMonitors(
                std::ptr::null_mut(),
                std::ptr::null(),
                enum_monitor_cb,
                (&raw mut displays) as isize,
            )
        };
        if ok == 0 {
            return Err(anyhow!(
                "EnumDisplayMonitors failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        Ok(displays)
    }

    fn process_exe_name(pid: u32) -> String {
        const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
        let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if h.is_null() {
            return String::new();
        }
        let mut buf = vec![0u16; 512];
        let mut len = buf.len() as u32;
        let ok = unsafe { QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &raw mut len) };
        unsafe { CloseHandle(h) };
        if ok == 0 || len == 0 {
            return String::new();
        }
        let full = String::from_utf16_lossy(&buf[..len as usize]);
        std::path::Path::new(&full)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string()
    }

    fn window_bounds(hwnd: *mut c_void) -> PixelRect {
        let mut ext = WinRect::default();
        let hr = unsafe {
            DwmGetWindowAttribute(
                hwnd,
                DWMWA_EXTENDED_FRAME_BOUNDS,
                (&raw mut ext).cast(),
                std::mem::size_of::<WinRect>() as u32,
            )
        };
        if hr == 0 {
            let r = ext.to_pixel_rect();
            if !r.is_empty() {
                return r;
            }
        }
        let mut rect = WinRect::default();
        if unsafe { GetWindowRect(hwnd, &raw mut rect) } != 0 {
            rect.to_pixel_rect()
        } else {
            PixelRect::default()
        }
    }

    struct EnumCtx {
        windows: Vec<WindowInfo>,
        self_pid: u32,
    }

    extern "system" fn enum_window_cb(hwnd: *mut c_void, l_param: isize) -> i32 {
        let ctx = unsafe { &mut *(l_param as *mut EnumCtx) };
        if unsafe { IsWindowVisible(hwnd) } == 0 {
            return 1;
        }
        let mut cloaked = 0u32;
        let hr = unsafe {
            DwmGetWindowAttribute(
                hwnd,
                DWMWA_CLOAKED,
                (&raw mut cloaked).cast(),
                std::mem::size_of::<u32>() as u32,
            )
        };
        if hr == 0 && cloaked != 0 {
            return 1;
        }
        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(hwnd, &raw mut pid) };
        if pid == ctx.self_pid {
            return 1;
        }
        let is_minimized = unsafe { IsIconic(hwnd) } != 0;
        let bounds = window_bounds(hwnd);
        if !is_minimized && (bounds.width < 10 || bounds.height < 10) {
            return 1;
        }
        let title_len = unsafe { GetWindowTextLengthW(hwnd) };
        if title_len <= 0 {
            return 1;
        }
        let mut title_buf = vec![0u16; title_len as usize + 1];
        let copied = unsafe { GetWindowTextW(hwnd, title_buf.as_mut_ptr(), title_buf.len() as i32) };
        if copied <= 0 {
            return 1;
        }
        let title = String::from_utf16_lossy(&title_buf[..copied as usize]);
        let z_order = ctx.windows.len();
        ctx.windows.push(WindowInfo {
            id: hwnd as usize as u64,
            title,
            owner_name: process_exe_name(pid),
            bounds,
            z_order,
            is_minimized,
        });
        1
    }

    pub fn list_windows() -> Result<Vec<WindowInfo>> {
        let mut ctx = EnumCtx {
            windows: Vec::new(),
            self_pid: std::process::id(),
        };
        unsafe { EnumWindows(enum_window_cb, (&raw mut ctx) as isize) };
        Ok(ctx.windows)
    }

    fn read_bitmap_rgba(hdc: *mut c_void, hbm: *mut c_void, w: u32, h: u32) -> Result<RgbaBuffer> {
        let byte_len = (w as usize)
            .checked_mul(h as usize)
            .and_then(|n| n.checked_mul(4))
            .ok_or_else(|| anyhow!("Capture dimensions overflow."))?;
        let mut bmi = BitmapInfo {
            bmi_header: BitmapInfoHeader {
                bi_size: std::mem::size_of::<BitmapInfoHeader>() as u32,
                bi_width: w as i32,
                bi_height: -(h as i32),
                bi_planes: 1,
                bi_bit_count: 32,
                bi_compression: BI_RGB,
                bi_size_image: byte_len as u32,
                bi_x_pels_per_meter: 0,
                bi_y_pels_per_meter: 0,
                bi_clr_used: 0,
                bi_clr_important: 0,
            },
            bmi_colors: [0],
        };
        let mut pixels = vec![0u8; byte_len];
        let lines = unsafe {
            GetDIBits(
                hdc,
                hbm,
                0,
                h,
                pixels.as_mut_ptr().cast(),
                &raw mut bmi,
                DIB_RGB_COLORS,
            )
        };
        if lines == 0 {
            return Err(anyhow!(
                "GetDIBits failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        bgra_to_rgba_in_place(&mut pixels, true);
        RgbaBuffer::from_rgba(w, h, pixels).map_err(|e| anyhow!(e))
    }

    pub fn capture_rect(rect: PixelRect) -> Result<RgbaBuffer> {
        if rect.is_empty() {
            return Err(anyhow!("Capture region is empty."));
        }
        let screen_dc = ScreenDc(unsafe { GetDC(std::ptr::null_mut()) });
        if screen_dc.0.is_null() {
            return Err(anyhow!("GetDC(NULL) returned null."));
        }
        let mem_dc = MemDc(unsafe { CreateCompatibleDC(screen_dc.0) });
        if mem_dc.0.is_null() {
            return Err(anyhow!("CreateCompatibleDC failed."));
        }
        let bmp = GdiObj(unsafe {
            CreateCompatibleBitmap(screen_dc.0, rect.width as i32, rect.height as i32)
        });
        if bmp.0.is_null() {
            return Err(anyhow!("CreateCompatibleBitmap failed."));
        }
        let prev = unsafe { SelectObject(mem_dc.0, bmp.0) };
        let ok = unsafe {
            BitBlt(
                mem_dc.0,
                0,
                0,
                rect.width as i32,
                rect.height as i32,
                screen_dc.0,
                rect.x,
                rect.y,
                SRCCOPY | CAPTUREBLT,
            )
        };
        unsafe { SelectObject(mem_dc.0, prev) };
        if ok == 0 {
            return Err(anyhow!(
                "BitBlt failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        read_bitmap_rgba(screen_dc.0, bmp.0, rect.width, rect.height)
    }

    pub fn capture_window(window_id: u64) -> Result<RgbaBuffer> {
        let hwnd = window_id as usize as *mut c_void;
        if hwnd.is_null() || unsafe { IsWindow(hwnd) } == 0 {
            return Err(anyhow!("[MPT_NOT_FOUND] Window {window_id} no longer exists."));
        }
        if unsafe { IsIconic(hwnd) } != 0 {
            return Err(anyhow!("最小化的窗口无法直接截取，请先恢复窗口。"));
        }
        let bounds = window_bounds(hwnd);
        if bounds.is_empty() {
            return Err(anyhow!("窗口尺寸无效。"));
        }

        let screen_dc = ScreenDc(unsafe { GetDC(std::ptr::null_mut()) });
        if !screen_dc.0.is_null() {
            let mem_dc = MemDc(unsafe { CreateCompatibleDC(screen_dc.0) });
            if !mem_dc.0.is_null() {
                let bmp = GdiObj(unsafe {
                    CreateCompatibleBitmap(screen_dc.0, bounds.width as i32, bounds.height as i32)
                });
                if !bmp.0.is_null() {
                    let prev = unsafe { SelectObject(mem_dc.0, bmp.0) };
                    let printed = unsafe { PrintWindow(hwnd, mem_dc.0, PW_RENDERFULLCONTENT) };
                    unsafe { SelectObject(mem_dc.0, prev) };
                    if printed != 0
                        && let Ok(img) =
                            read_bitmap_rgba(screen_dc.0, bmp.0, bounds.width, bounds.height)
                        && !img.is_all_zero()
                    {
                        return Ok(img);
                    }
                }
            }
        }
        capture_rect(bounds)
    }
}

#[cfg(target_os = "macos")]
mod mac_capture {
    use crate::annotate::{DisplayInfo, PixelRect, RgbaBuffer, WindowInfo};
    use anyhow::{Result, anyhow};
    use std::ffi::{CString, c_void};

    const K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY: u32 = 1 << 0;
    const K_CG_WINDOW_LIST_OPTION_INCLUDING_WINDOW: u32 = 1 << 3;
    const K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS: u32 = 1 << 4;
    const K_CG_WINDOW_IMAGE_BOUNDS_IGNORE_FRAMING: u32 = 1 << 0;
    const K_CG_WINDOW_IMAGE_BEST_RESOLUTION: u32 = 1 << 3;
    const K_CG_IMAGE_ALPHA_PREMULTIPLIED_LAST: u32 = 1;
    const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
    const K_CF_NUMBER_SINT64_TYPE: isize = 4;
    const K_CF_NUMBER_FLOAT64_TYPE: isize = 6;
    const K_CF_NUMBER_INT_TYPE: isize = 9;

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct CGPoint {
        x: f64,
        y: f64,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct CGSize {
        width: f64,
        height: f64,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct CGRect {
        origin: CGPoint,
        size: CGSize,
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGGetActiveDisplayList(
            max_displays: u32,
            active_displays: *mut u32,
            display_count: *mut u32,
        ) -> i32;
        fn CGDisplayBounds(display: u32) -> CGRect;
        fn CGDisplayPixelsWide(display: u32) -> usize;
        fn CGDisplayPixelsHigh(display: u32) -> usize;
        fn CGDisplayIsMain(display: u32) -> i32;
        fn CGWindowListCopyWindowInfo(option: u32, relative_to_window: u32) -> *const c_void;
        fn CGWindowListCreateImage(
            screen_bounds: CGRect,
            list_option: u32,
            window_id: u32,
            image_option: u32,
        ) -> *mut c_void;
        fn CGRectMakeWithDictionaryRepresentation(
            dict: *const c_void,
            rect: *mut CGRect,
        ) -> bool;
        fn CGImageGetWidth(image: *mut c_void) -> usize;
        fn CGImageGetHeight(image: *mut c_void) -> usize;
        fn CGImageRelease(image: *mut c_void);
        fn CGColorSpaceCreateDeviceRGB() -> *mut c_void;
        fn CGColorSpaceRelease(space: *mut c_void);
        fn CGBitmapContextCreate(
            data: *mut c_void,
            width: usize,
            height: usize,
            bits_per_component: usize,
            bytes_per_row: usize,
            space: *mut c_void,
            bitmap_info: u32,
        ) -> *mut c_void;
        fn CGContextDrawImage(ctx: *mut c_void, rect: CGRect, image: *mut c_void);
        fn CGContextRelease(ctx: *mut c_void);
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFRelease(cf: *const c_void);
        fn CFArrayGetCount(array: *const c_void) -> isize;
        fn CFArrayGetValueAtIndex(array: *const c_void, idx: isize) -> *const c_void;
        fn CFDictionaryGetValue(dict: *const c_void, key: *const c_void) -> *const c_void;
        fn CFNumberGetValue(number: *const c_void, kind: isize, value_ptr: *mut c_void) -> bool;
        fn CFStringCreateWithCString(
            alloc: *const c_void,
            c_str: *const i8,
            encoding: u32,
        ) -> *const c_void;
        fn CFStringGetLength(string: *const c_void) -> isize;
        fn CFStringGetMaximumSizeForEncoding(length: isize, encoding: u32) -> isize;
        fn CFStringGetCString(
            string: *const c_void,
            buffer: *mut i8,
            buffer_size: isize,
            encoding: u32,
        ) -> bool;
        fn CFGetTypeID(cf: *const c_void) -> usize;
        fn CFStringGetTypeID() -> usize;
        fn CFNumberGetTypeID() -> usize;
        fn CFDictionaryGetTypeID() -> usize;
    }

    struct CfRef(*const c_void);
    impl Drop for CfRef {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { CFRelease(self.0) };
            }
        }
    }

    fn cf_key(name: &str) -> CfRef {
        let c = CString::new(name).expect("valid key");
        CfRef(unsafe {
            CFStringCreateWithCString(std::ptr::null(), c.as_ptr(), K_CF_STRING_ENCODING_UTF8)
        })
    }

    fn dict_i64(dict: *const c_void, key: &str) -> Option<i64> {
        let k = cf_key(key);
        let val = unsafe { CFDictionaryGetValue(dict, k.0) };
        if val.is_null() || unsafe { CFGetTypeID(val) != CFNumberGetTypeID() } {
            return None;
        }
        let mut out = 0i64;
        unsafe { CFNumberGetValue(val, K_CF_NUMBER_SINT64_TYPE, (&raw mut out).cast()) }
            .then_some(out)
    }

    fn dict_f64(dict: *const c_void, key: &str) -> Option<f64> {
        let k = cf_key(key);
        let val = unsafe { CFDictionaryGetValue(dict, k.0) };
        if val.is_null() || unsafe { CFGetTypeID(val) != CFNumberGetTypeID() } {
            return None;
        }
        let mut out = 0f64;
        unsafe { CFNumberGetValue(val, K_CF_NUMBER_FLOAT64_TYPE, (&raw mut out).cast()) }
            .then_some(out)
    }

    fn dict_i32(dict: *const c_void, key: &str) -> Option<i32> {
        let k = cf_key(key);
        let val = unsafe { CFDictionaryGetValue(dict, k.0) };
        if val.is_null() || unsafe { CFGetTypeID(val) != CFNumberGetTypeID() } {
            return None;
        }
        let mut out = 0i32;
        unsafe { CFNumberGetValue(val, K_CF_NUMBER_INT_TYPE, (&raw mut out).cast()) }
            .then_some(out)
    }

    fn dict_string(dict: *const c_void, key: &str) -> String {
        let k = cf_key(key);
        let val = unsafe { CFDictionaryGetValue(dict, k.0) };
        if val.is_null() || unsafe { CFGetTypeID(val) != CFStringGetTypeID() } {
            return String::new();
        }
        let len = unsafe { CFStringGetLength(val) };
        let max = unsafe { CFStringGetMaximumSizeForEncoding(len, K_CF_STRING_ENCODING_UTF8) } + 1;
        if max <= 1 {
            return String::new();
        }
        let mut buf = vec![0u8; max as usize];
        let ok = unsafe {
            CFStringGetCString(
                val,
                buf.as_mut_ptr().cast(),
                buf.len() as isize,
                K_CF_STRING_ENCODING_UTF8,
            )
        };
        if !ok {
            return String::new();
        }
        let nul = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        String::from_utf8_lossy(&buf[..nul]).into_owned()
    }

    pub fn list_displays() -> Result<Vec<DisplayInfo>> {
        let mut ids = [0u32; 32];
        let mut count = 0u32;
        let err = unsafe { CGGetActiveDisplayList(32, ids.as_mut_ptr(), &raw mut count) };
        if err != 0 {
            return Err(anyhow!("CGGetActiveDisplayList failed with status {err}."));
        }
        let mut out = Vec::with_capacity(count as usize);
        for &id in ids.iter().take(count as usize) {
            let bounds_f = unsafe { CGDisplayBounds(id) };
            let px_w = unsafe { CGDisplayPixelsWide(id) } as u32;
            let px_h = unsafe { CGDisplayPixelsHigh(id) } as u32;
            let scale = if bounds_f.size.width > 0.0 && px_w > 0 {
                f64::from(px_w) / bounds_f.size.width
            } else {
                1.0
            };
            let bounds = PixelRect::new(
                bounds_f.origin.x.round() as i32,
                bounds_f.origin.y.round() as i32,
                bounds_f.size.width.round().max(0.0) as u32,
                bounds_f.size.height.round().max(0.0) as u32,
            );
            out.push(DisplayInfo {
                id: id.to_string(),
                name: format!("Display {id}"),
                bounds,
                work_area: bounds,
                logical_x: bounds_f.origin.x,
                logical_y: bounds_f.origin.y,
                logical_width: bounds_f.size.width,
                logical_height: bounds_f.size.height,
                scale,
                primary: unsafe { CGDisplayIsMain(id) } != 0,
            });
        }
        Ok(out)
    }

    pub fn list_windows() -> Result<Vec<WindowInfo>> {
        let list = CfRef(unsafe {
            CGWindowListCopyWindowInfo(
                K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY | K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS,
                0,
            )
        });
        if list.0.is_null() {
            return Ok(Vec::new());
        }
        let count = unsafe { CFArrayGetCount(list.0) };
        let bounds_key = cf_key("kCGWindowBounds");
        let self_pid = std::process::id() as i64;
        let mut out = Vec::new();
        for idx in 0..count {
            let dict = unsafe { CFArrayGetValueAtIndex(list.0, idx) };
            if dict.is_null() || unsafe { CFGetTypeID(dict) != CFDictionaryGetTypeID() } {
                continue;
            }
            if dict_i32(dict, "kCGWindowLayer").unwrap_or(-1) != 0 {
                continue;
            }
            if dict_f64(dict, "kCGWindowAlpha").unwrap_or(1.0) <= 0.0 {
                continue;
            }
            if dict_i64(dict, "kCGWindowOwnerPID") == Some(self_pid) {
                continue;
            }
            let b_val = unsafe { CFDictionaryGetValue(dict, bounds_key.0) };
            if b_val.is_null() {
                continue;
            }
            let mut cg_rect = CGRect::default();
            if !unsafe { CGRectMakeWithDictionaryRepresentation(b_val, &raw mut cg_rect) } {
                continue;
            }
            let bounds = PixelRect::new(
                cg_rect.origin.x.round() as i32,
                cg_rect.origin.y.round() as i32,
                cg_rect.size.width.round().max(0.0) as u32,
                cg_rect.size.height.round().max(0.0) as u32,
            );
            if bounds.width < 10 || bounds.height < 10 {
                continue;
            }
            let Some(win_id) = dict_i64(dict, "kCGWindowNumber").and_then(|v| u64::try_from(v).ok())
            else {
                continue;
            };
            let title = dict_string(dict, "kCGWindowName");
            let owner_name = dict_string(dict, "kCGWindowOwnerName");
            let z_order = out.len();
            out.push(WindowInfo {
                id: win_id,
                title,
                owner_name,
                bounds,
                z_order,
                is_minimized: false,
            });
        }
        Ok(out)
    }

    fn cgimage_to_rgba(image: *mut c_void) -> Result<RgbaBuffer> {
        let w = unsafe { CGImageGetWidth(image) } as u32;
        let h = unsafe { CGImageGetHeight(image) } as u32;
        if w == 0 || h == 0 {
            return Err(anyhow!("CGImage returned empty dimensions."));
        }
        let stride = (w as usize)
            .checked_mul(4)
            .ok_or_else(|| anyhow!("Image stride overflow."))?;
        let byte_len = stride
            .checked_mul(h as usize)
            .ok_or_else(|| anyhow!("Image size overflow."))?;
        let mut pixels = vec![0u8; byte_len];

        let cs = unsafe { CGColorSpaceCreateDeviceRGB() };
        if cs.is_null() {
            return Err(anyhow!("CGColorSpaceCreateDeviceRGB failed."));
        }
        let ctx = unsafe {
            CGBitmapContextCreate(
                pixels.as_mut_ptr().cast(),
                w as usize,
                h as usize,
                8,
                stride,
                cs,
                K_CG_IMAGE_ALPHA_PREMULTIPLIED_LAST,
            )
        };
        unsafe { CGColorSpaceRelease(cs) };
        if ctx.is_null() {
            return Err(anyhow!("CGBitmapContextCreate failed."));
        }
        let rect = CGRect {
            origin: CGPoint { x: 0.0, y: 0.0 },
            size: CGSize {
                width: f64::from(w),
                height: f64::from(h),
            },
        };
        unsafe {
            CGContextDrawImage(ctx, rect, image);
            CGContextRelease(ctx);
        }
        // Un-premultiply translucent edges (e.g., window corners) back to straight RGBA.
        for px in pixels.chunks_exact_mut(4) {
            let a = px[3];
            if a > 0 && a < 255 {
                let af = u32::from(a);
                for ch in &mut px[..3] {
                    *ch = ((u32::from(*ch) * 255 + af / 2) / af).min(255) as u8;
                }
            }
        }
        RgbaBuffer::from_rgba(w, h, pixels).map_err(|e| anyhow!(e))
    }

    pub fn capture_rect(rect: PixelRect) -> Result<RgbaBuffer> {
        let cg_rect = CGRect {
            origin: CGPoint {
                x: f64::from(rect.x),
                y: f64::from(rect.y),
            },
            size: CGSize {
                width: f64::from(rect.width),
                height: f64::from(rect.height),
            },
        };
        let img = unsafe {
            CGWindowListCreateImage(
                cg_rect,
                K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY,
                0,
                K_CG_WINDOW_IMAGE_BEST_RESOLUTION,
            )
        };
        if img.is_null() {
            return Err(anyhow!(
                "[MPT_PERMISSION_DENIED] CGWindowListCreateImage returned null; check Screen Recording permission."
            ));
        }
        let res = cgimage_to_rgba(img);
        unsafe { CGImageRelease(img) };
        res
    }

    pub fn capture_window(window_id: u64) -> Result<RgbaBuffer> {
        let null_rect = CGRect {
            origin: CGPoint {
                x: f64::INFINITY,
                y: f64::INFINITY,
            },
            size: CGSize {
                width: 0.0,
                height: 0.0,
            },
        };
        let img = unsafe {
            CGWindowListCreateImage(
                null_rect,
                K_CG_WINDOW_LIST_OPTION_INCLUDING_WINDOW,
                window_id as u32,
                K_CG_WINDOW_IMAGE_BOUNDS_IGNORE_FRAMING | K_CG_WINDOW_IMAGE_BEST_RESOLUTION,
            )
        };
        if img.is_null() {
            return Err(anyhow!(
                "[MPT_NOT_FOUND] Could not capture window {window_id}."
            ));
        }
        let res = cgimage_to_rgba(img);
        unsafe { CGImageRelease(img) };
        res
    }
}

#[cfg(windows)]
fn os_list_displays() -> Result<Vec<DisplayInfo>> {
    win_capture::list_displays()
}

#[cfg(windows)]
fn os_list_windows() -> Result<Vec<WindowInfo>> {
    win_capture::list_windows()
}

#[cfg(windows)]
fn os_capture_rect(rect: PixelRect) -> Result<RgbaBuffer> {
    win_capture::capture_rect(rect)
}

#[cfg(windows)]
fn os_capture_window(window_id: u64) -> Result<RgbaBuffer> {
    win_capture::capture_window(window_id)
}

#[cfg(target_os = "macos")]
fn os_list_displays() -> Result<Vec<DisplayInfo>> {
    mac_capture::list_displays()
}

#[cfg(target_os = "macos")]
fn os_list_windows() -> Result<Vec<WindowInfo>> {
    mac_capture::list_windows()
}

#[cfg(target_os = "macos")]
fn os_capture_rect(rect: PixelRect) -> Result<RgbaBuffer> {
    mac_capture::capture_rect(rect)
}

#[cfg(target_os = "macos")]
fn os_capture_window(window_id: u64) -> Result<RgbaBuffer> {
    mac_capture::capture_window(window_id)
}

#[cfg(not(any(windows, target_os = "macos")))]
fn os_list_displays() -> Result<Vec<DisplayInfo>> {
    Ok(Vec::new())
}

#[cfg(not(any(windows, target_os = "macos")))]
fn os_list_windows() -> Result<Vec<WindowInfo>> {
    Ok(Vec::new())
}

#[cfg(not(any(windows, target_os = "macos")))]
fn os_capture_rect(_rect: PixelRect) -> Result<RgbaBuffer> {
    Err(anyhow!(
        "[MPT_RUNTIME_UNAVAILABLE] 当前平台未启用内置抓屏后端，请使用 Flameshot。"
    ))
}

#[cfg(not(any(windows, target_os = "macos")))]
fn os_capture_window(_window_id: u64) -> Result<RgbaBuffer> {
    Err(anyhow!(
        "[MPT_RUNTIME_UNAVAILABLE] 当前平台未启用内置抓屏后端，请使用 Flameshot。"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeProvider {
        perms: CapturePermissions,
        displays: Vec<DisplayInfo>,
        windows: Vec<WindowInfo>,
    }

    impl NativeCaptureProvider for FakeProvider {
        fn permissions(&self) -> CapturePermissions {
            self.perms.clone()
        }
        fn list_displays(&self) -> Result<Vec<DisplayInfo>> {
            Ok(self.displays.clone())
        }
        fn list_windows(&self) -> Result<Vec<WindowInfo>> {
            Ok(self.windows.clone())
        }
        fn capture_rect(&self, rect: PixelRect) -> Result<RgbaBuffer> {
            if !self.perms.screen_capture {
                return Err(anyhow!("[MPT_PERMISSION_DENIED] denied"));
            }
            RgbaBuffer::new_filled(rect.width, rect.height, [10, 20, 30, 128]).map_err(|e| anyhow!(e))
        }
        fn capture_window(&self, window_id: u64) -> Result<RgbaBuffer> {
            let win = self
                .windows
                .iter()
                .find(|w| w.id == window_id)
                .ok_or_else(|| anyhow!("[MPT_NOT_FOUND] missing"))?;
            self.capture_rect(win.bounds)
        }
    }

    #[test]
    fn encode_and_collision_safe_save_roundtrip() {
        let buf = RgbaBuffer::new_filled(16, 12, [100, 150, 200, 0]).unwrap();

        let (png, png_ext) = encode_rgba(&buf, "png", 90).unwrap();
        assert_eq!(png_ext, "png");
        let decoded_png = image::load_from_memory(&png).unwrap().to_rgba8();
        assert_eq!((decoded_png.width(), decoded_png.height()), (16, 12));
        assert_eq!(decoded_png.get_pixel(0, 0)[3], 0);

        let (jpg, jpg_ext) = encode_rgba(&buf, "jpeg", 85).unwrap();
        assert_eq!(jpg_ext, "jpg");
        let decoded_jpg = image::load_from_memory(&jpg).unwrap().to_rgba8();
        assert_eq!(decoded_jpg.get_pixel(0, 0)[3], 255);
        assert!(decoded_jpg.get_pixel(0, 0)[0] > 245);

        let (webp, webp_ext) = encode_rgba(&buf, "webp", 85).unwrap();
        assert_eq!(webp_ext, "webp");
        let decoded_webp = image::load_from_memory(&webp).unwrap().to_rgba8();
        assert_eq!(decoded_webp.get_pixel(0, 0)[3], 0);

        let dir = tempfile::tempdir().unwrap();
        let p1 = save_capture_file(&png, None, Some(dir.path()), "png").unwrap();
        let p2 = save_capture_file(&png, None, Some(dir.path()), "png").unwrap();
        assert_ne!(p1, p2);
        assert_eq!(std::fs::read(&p1).unwrap(), png);
        assert_eq!(std::fs::read(&p2).unwrap(), png);
    }

    #[test]
    fn display_selection_and_permission_denial() {
        let provider = FakeProvider {
            perms: CapturePermissions {
                screen_capture: false,
                accessibility: false,
                platform: "test".to_string(),
                hint: "grant Screen Recording".to_string(),
            },
            displays: vec![DisplayInfo {
                id: "primary".to_string(),
                name: "Main".to_string(),
                bounds: PixelRect::new(0, 0, 32, 24),
                work_area: PixelRect::new(0, 0, 32, 24),
                logical_x: 0.0,
                logical_y: 0.0,
                logical_width: 32.0,
                logical_height: 24.0,
                scale: 1.0,
                primary: true,
            }],
            windows: Vec::new(),
        };
        let err = capture_display_or_virtual(&provider, None).unwrap_err();
        assert!(err.to_string().contains("MPT_PERMISSION_DENIED"));
    }

    #[test]
    fn locates_capture_helper_in_windows_and_macos_native_layouts() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        // Windows flat, Helpers, bin, and service-units layouts.
        let win_helper = root.join("Helpers").join("mpt-capture.exe");
        std::fs::create_dir_all(win_helper.parent().unwrap()).unwrap();
        std::fs::write(&win_helper, b"").unwrap();
        let win_svc = root.join("service-units").join("screenshot").join("svc.exe");
        assert_eq!(
            locate_capture_binary_from(&win_svc, true),
            Some(win_helper.clone())
        );
        let win_bin = root.join("bin").join("runner.exe");
        assert_eq!(locate_capture_binary_from(&win_bin, true), Some(win_helper));
        assert!(
            capture_binary_candidates(Path::new("/bin/runner"), false)
                .iter()
                .all(|p| p != Path::new("/mpt-capture"))
        );

        // macOS nested Helpers/<Runner>.app -> Helpers/<Capture>.app or Contents/MacOS/mpt-capture.
        let app_macos = root.join("MyPowerTools.app").join("Contents").join("MacOS");
        let runner_exe = app_macos
            .join("Helpers")
            .join("MyPowerTools Runner.app")
            .join("Contents")
            .join("MacOS")
            .join("MyPowerTools.Runner");
        let app_helper = app_macos.join("mpt-capture");
        std::fs::create_dir_all(&app_macos).unwrap();
        std::fs::write(&app_helper, b"").unwrap();
        assert_eq!(locate_capture_binary_from(&runner_exe, false), Some(app_helper));

        let bundle_helper = app_macos
            .join("Helpers")
            .join("MyPowerTools Capture.app")
            .join("Contents")
            .join("MacOS")
            .join("mpt-capture");
        std::fs::create_dir_all(bundle_helper.parent().unwrap()).unwrap();
        std::fs::write(&bundle_helper, b"").unwrap();
        assert_eq!(
            locate_capture_binary_from(&runner_exe, false),
            Some(bundle_helper)
        );
        assert_eq!(
            locate_capture_binary_from(&app_macos.join("MyPowerTools"), false),
            Some(app_macos.join("mpt-capture"))
        );
    }
}
