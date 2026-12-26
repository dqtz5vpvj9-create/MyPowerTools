//! Screenshot backend discovery matching `ScreenshotBackendResolver`,
//! `ScreenshotKuaikaBackend`, and `ScreenshotCaptureHelp`.

use crate::platform::{ScreenshotEnvironment, ScreenshotPlatform};
use std::path::{Path, PathBuf};

pub const SNOW_SHOT_EXECUTABLE: &str = "snow_shot.exe";
pub const SNOW_SHOT_LEGACY_EXECUTABLE: &str = "snowshot.exe";
pub const SNOW_SHOT_BINARY: &str = "snow_shot";
pub const SNOW_SHOT_LEGACY_BINARY: &str = "snowshot";
pub const FLAMESHOT_EXECUTABLE: &str = "flameshot";
pub const MPT_CAPTURE_EXECUTABLE: &str = "mpt-capture.exe";
pub const MPT_CAPTURE_BINARY: &str = "mpt-capture";
pub const NATIVE_DISPLAY_NAME: &str = "内置原生截图";
pub const NATIVE_READY_HINT: &str = "内置原生截图已就绪，支持区域 / 窗口 / 全屏抓屏与标注。";
pub const NATIVE_HOTKEY_NOTE: &str = "内置原生截图仅在用户操作时抓屏，不会后台常驻或自动截屏。";
pub const KUAIKA_WEBSITE: &str = "https://www.kuaika.app/";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScreenshotBackend {
    pub installed: bool,
    pub backend_id: String,
    pub display_name: String,
    pub executable_path: Option<String>,
    pub process_name: String,
    pub capture_arguments: Vec<String>,
    pub install_hint: String,
    pub hotkey_note: String,
}

impl ScreenshotBackend {
    pub fn supports_capture_command(&self) -> bool {
        !self.capture_arguments.is_empty()
    }
}

pub fn parse_capture_help(help: Option<&str>) -> Vec<String> {
    let Some(help) = help.filter(|s| !s.trim().is_empty()) else {
        return Vec::new();
    };
    let has_capture = help
        .split_whitespace()
        .any(|tok| tok.eq_ignore_ascii_case("--capture"));
    if has_capture {
        return vec!["--capture".to_string()];
    }
    for line in help.lines() {
        if let Some(first) = line.split_whitespace().next()
            && first.eq_ignore_ascii_case("gui")
        {
            return vec!["gui".to_string()];
        }
    }
    Vec::new()
}

pub fn resolve_backend(
    env: &dyn ScreenshotEnvironment,
    executable_override: Option<&str>,
    backend_id: &str,
) -> ScreenshotBackend {
    let platform = env.platform();
    if backend_id == "native" {
        return builtin_capture(env, platform, None).unwrap_or_else(|| ScreenshotBackend {
            installed: false,
            backend_id: "native".to_string(),
            display_name: NATIVE_DISPLAY_NAME.to_string(),
            executable_path: None,
            process_name: MPT_CAPTURE_BINARY.to_string(),
            capture_arguments: Vec::new(),
            install_hint: "未找到内置截图组件，可直接使用「全屏截图」，或刷新后重试。"
                .to_string(),
            hotkey_note: NATIVE_HOTKEY_NOTE.to_string(),
        });
    }
    if backend_id == "kuaika" {
        let resolved = resolve_kuaika(env, executable_override);
        if resolved.installed {
            return resolved;
        }
        return builtin_capture(
            env,
            platform,
            Some("未找到已安装的快咔，已自动改用内置原生截图；如需使用快咔，可在设置中安装或填写程序路径。"),
        )
        .unwrap_or(resolved);
    }

    if backend_id == "snow-shot" {
        return match normalize_override(env, platform, executable_override) {
            Ok(Some(path)) => found(env, platform, &path),
            Ok(None) => {
                let discovered = match platform {
                    ScreenshotPlatform::Windows => find_windows(env),
                    ScreenshotPlatform::MacOs => find_mac(env),
                    ScreenshotPlatform::Linux => find_linux(env),
                };
                match discovered {
                    Some(path) => found(env, platform, &path),
                    None => missing(platform, install_hint_for(platform)),
                }
            }
            Err(err) => missing(platform, &err),
        };
    }

    match normalize_override(env, platform, executable_override) {
        Ok(Some(path)) => found(env, platform, &path),
        Ok(None) => {
            let discovered = match platform {
                ScreenshotPlatform::Windows => find_windows(env),
                ScreenshotPlatform::MacOs => find_mac(env),
                ScreenshotPlatform::Linux => find_linux(env),
            };
            match discovered {
                Some(path) => found(env, platform, &path),
                None => builtin_capture(env, platform, None)
                    .unwrap_or_else(|| missing(platform, install_hint_for(platform))),
            }
        }
        Err(err) => builtin_capture(
            env,
            platform,
            Some("原设置的截图程序路径已失效，已自动改用内置原生截图；如需使用其他工具，可在设置中重新选择或留空自动查找。"),
        )
        .unwrap_or_else(|| missing(platform, &err)),
    }
}

/// Validates and returns the shipped `mpt-capture` helper binary for the current environment.
pub fn resolve_builtin_capture(env: &dyn ScreenshotEnvironment) -> Option<PathBuf> {
    let platform = env.platform();
    let candidate = env.builtin_capture_binary()?;
    let path_str = candidate.display().to_string();
    if path_str.trim().is_empty()
        || !is_absolute_for(platform, &path_str)
        || !is_accepted_builtin_capture(platform, &path_str)
        || !env.file_exists(&candidate)
    {
        return None;
    }
    Some(candidate)
}

pub fn is_accepted_builtin_capture(platform: ScreenshotPlatform, path: &str) -> bool {
    let name = file_name_for(platform, path);
    if platform == ScreenshotPlatform::Windows {
        name.eq_ignore_ascii_case(MPT_CAPTURE_EXECUTABLE)
    } else {
        name.eq_ignore_ascii_case(MPT_CAPTURE_BINARY)
    }
}

fn file_name_for(platform: ScreenshotPlatform, path: &str) -> &str {
    match platform {
        ScreenshotPlatform::Windows => path.rsplit(['/', '\\']).next().unwrap_or(path),
        ScreenshotPlatform::MacOs | ScreenshotPlatform::Linux => {
            path.rsplit('/').next().unwrap_or(path)
        }
    }
}

fn builtin_capture(
    env: &dyn ScreenshotEnvironment,
    _platform: ScreenshotPlatform,
    fallback_note: Option<&str>,
) -> Option<ScreenshotBackend> {
    let path = resolve_builtin_capture(env)?;
    Some(ScreenshotBackend {
        installed: true,
        backend_id: "native".to_string(),
        display_name: NATIVE_DISPLAY_NAME.to_string(),
        executable_path: Some(path.display().to_string()),
        process_name: MPT_CAPTURE_BINARY.to_string(),
        capture_arguments: vec!["--mode".to_string(), "region".to_string()],
        install_hint: fallback_note.unwrap_or(NATIVE_READY_HINT).to_string(),
        hotkey_note: NATIVE_HOTKEY_NOTE.to_string(),
    })
}

pub fn is_accepted_executable(platform: ScreenshotPlatform, path: &str) -> bool {
    let name = Path::new(path)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    if platform == ScreenshotPlatform::Linux {
        name.eq_ignore_ascii_case(FLAMESHOT_EXECUTABLE)
            || name.eq_ignore_ascii_case(&format!("{FLAMESHOT_EXECUTABLE}.exe"))
    } else {
        name.eq_ignore_ascii_case(SNOW_SHOT_BINARY)
            || name.eq_ignore_ascii_case(SNOW_SHOT_LEGACY_BINARY)
            || name.eq_ignore_ascii_case(SNOW_SHOT_EXECUTABLE)
            || name.eq_ignore_ascii_case(SNOW_SHOT_LEGACY_EXECUTABLE)
    }
}

pub fn accepts_kuaika(platform: ScreenshotPlatform, path: &str) -> bool {
    let name = Path::new(path)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    let names: &[&str] = if platform == ScreenshotPlatform::Windows {
        &["kuaika.exe", "快咔.exe"]
    } else {
        &["kuaika", "快咔"]
    };
    if names.iter().any(|n| name.eq_ignore_ascii_case(n)) {
        return true;
    }
    platform == ScreenshotPlatform::Linux
        && name.to_ascii_lowercase().starts_with("kuaika-")
        && name.to_ascii_lowercase().ends_with(".appimage")
}

pub fn resolve_kuaika(
    env: &dyn ScreenshotEnvironment,
    executable_override: Option<&str>,
) -> ScreenshotBackend {
    let platform = env.platform();
    let names: &[&str] = if platform == ScreenshotPlatform::Windows {
        &["kuaika.exe", "快咔.exe"]
    } else {
        &["kuaika", "快咔"]
    };

    let mut path: Option<String> = None;
    let mut error: Option<String> = None;

    if let Some(raw) = executable_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let mut candidate = raw.trim_matches('"').to_string();
        if platform == ScreenshotPlatform::MacOs
            && candidate.to_ascii_lowercase().ends_with(".app")
        {
            let dir = join_segments(platform, Path::new(&candidate), &["Contents", "MacOS"]);
            candidate = find_first_in_dirs(env, platform, &[dir], names)
                .map(|p| p.display().to_string())
                .unwrap_or_default();
        }
        let p = Path::new(&candidate);
        if candidate.is_empty()
            || !is_absolute_for(platform, &candidate)
            || !env.file_exists(p)
            || !accepts_kuaika(platform, &candidate)
        {
            error = Some("请填写已安装的快咔可执行文件的绝对路径（macOS 可选择 .app）。".to_string());
        } else {
            path = Some(candidate);
        }
    } else {
        let mut dirs: Vec<PathBuf> = Vec::new();
        match platform {
            ScreenshotPlatform::Windows => {
                for loc in env.windows_install_locations() {
                    dirs.push(PathBuf::from(loc));
                }
                let local_programs = env
                    .local_app_data()
                    .map(|l| Path::new(&l).join("Programs").display().to_string());
                for root in [
                    env.program_files(),
                    env.program_files_x86(),
                    local_programs,
                    env.local_app_data(),
                ]
                .into_iter()
                .flatten()
                {
                    if !root.trim().is_empty() {
                        dirs.push(Path::new(&root).join("kuaika"));
                        dirs.push(Path::new(&root).join("快咔"));
                    }
                }
            }
            ScreenshotPlatform::MacOs => {
                let mut roots = vec![PathBuf::from("/Applications")];
                if let Some(profile) = env.user_profile()
                    && !profile.trim().is_empty()
                {
                    roots.push(join_path(platform, Path::new(&profile), "Applications"));
                }
                for root in roots {
                    for bundle in ["快咔.app", "kuaika.app", "Kuaika.app"] {
                        dirs.push(join_segments(
                            platform,
                            &root,
                            &[bundle, "Contents", "MacOS"],
                        ));
                    }
                }
            }
            ScreenshotPlatform::Linux => {
                if let Some(path_env) = env.path_env() {
                    for entry in std::env::split_paths(&path_env) {
                        dirs.push(entry);
                    }
                }
            }
        }
        path = find_first_in_dirs(env, platform, &dirs, names).map(|p| p.display().to_string());
    }

    let process_name = path
        .as_deref()
        .and_then(|p| Path::new(p).file_stem().and_then(|s| s.to_str()))
        .unwrap_or("kuaika")
        .to_string();

    ScreenshotBackend {
        installed: path.is_some(),
        backend_id: "kuaika".to_string(),
        display_name: "快咔".to_string(),
        executable_path: path,
        process_name,
        capture_arguments: vec!["gui".to_string()],
        install_hint: error.unwrap_or_else(|| {
            format!("请从 {KUAIKA_WEBSITE} 下载并安装快咔，然后刷新；便携版可填写程序路径。")
        }),
        hotkey_note: "通过快咔的 gui 命令打开截图选区；全局快捷键由快咔管理。".to_string(),
    }
}

fn find_first_in_dirs(
    env: &dyn ScreenshotEnvironment,
    platform: ScreenshotPlatform,
    dirs: &[PathBuf],
    names: &[&str],
) -> Option<PathBuf> {
    for dir in dirs {
        for name in names {
            let candidate = join_path(platform, dir, name);
            if env.file_exists(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

fn is_absolute_for(platform: ScreenshotPlatform, path: &str) -> bool {
    match platform {
        ScreenshotPlatform::MacOs | ScreenshotPlatform::Linux => path.starts_with('/'),
        ScreenshotPlatform::Windows => {
            if cfg!(windows) {
                Path::new(path).is_absolute()
            } else {
                let bytes = path.as_bytes();
                let has_drive_root = bytes.len() >= 3
                    && bytes[0].is_ascii_alphabetic()
                    && bytes[1] == b':'
                    && matches!(bytes[2], b'\\' | b'/');
                has_drive_root || path.starts_with(r"\\")
            }
        }
    }
}

fn join_path(platform: ScreenshotPlatform, base: &Path, child: &str) -> PathBuf {
    match platform {
        ScreenshotPlatform::Windows => base.join(child),
        ScreenshotPlatform::MacOs | ScreenshotPlatform::Linux => {
            if child.starts_with('/') {
                return PathBuf::from(child);
            }
            let base_str = base.to_string_lossy();
            if base_str.is_empty() {
                return PathBuf::from(child);
            }
            if base_str.ends_with('/') {
                PathBuf::from(format!("{base_str}{child}"))
            } else {
                PathBuf::from(format!("{base_str}/{child}"))
            }
        }
    }
}

fn join_segments(platform: ScreenshotPlatform, base: &Path, segments: &[&str]) -> PathBuf {
    let mut path = base.to_path_buf();
    for segment in segments {
        path = join_path(platform, &path, segment);
    }
    path
}

fn normalize_override(
    env: &dyn ScreenshotEnvironment,
    platform: ScreenshotPlatform,
    executable_override: Option<&str>,
) -> Result<Option<PathBuf>, String> {
    let Some(raw) = executable_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Ok(None);
    };

    let clean = raw.trim_matches('"');
    let mut path = PathBuf::from(clean);
    if !is_absolute_for(platform, clean) {
        return Err("截图程序路径必须是绝对路径。".to_string());
    }

    if platform == ScreenshotPlatform::MacOs
        && clean.to_ascii_lowercase().ends_with(".app")
    {
        let primary = join_segments(platform, &path, &["Contents", "MacOS", SNOW_SHOT_BINARY]);
        if env.file_exists(&primary) {
            path = primary;
        } else {
            path = join_segments(
                platform,
                &path,
                &["Contents", "MacOS", SNOW_SHOT_LEGACY_BINARY],
            );
        }
    }

    if !env.file_exists(&path) {
        return Err("设置中的截图程序路径不存在。".to_string());
    }
    let path_str = path.display().to_string();
    if !is_accepted_executable(platform, &path_str) {
        return Err(if platform == ScreenshotPlatform::Linux {
            format!("Linux 上的路径必须指向 {FLAMESHOT_EXECUTABLE}。")
        } else {
            "路径必须指向 snow_shot 或 snowshot。".to_string()
        });
    }
    Ok(Some(path))
}

fn find_windows(env: &dyn ScreenshotEnvironment) -> Option<PathBuf> {
    const NAMES: &[&str] = &[SNOW_SHOT_EXECUTABLE, SNOW_SHOT_LEGACY_EXECUTABLE];

    for loc in env.windows_install_locations() {
        if let Some(found) = first_existing_with_bin(
            env,
            ScreenshotPlatform::Windows,
            Path::new(&loc),
            NAMES,
        ) {
            return Some(found);
        }
    }
    for root in [env.program_files(), env.program_files_x86()]
        .into_iter()
        .flatten()
    {
        if !root.trim().is_empty()
            && let Some(found) = first_existing_with_bin(
                env,
                ScreenshotPlatform::Windows,
                &Path::new(&root).join("Snow Shot"),
                NAMES,
            )
        {
            return Some(found);
        }
    }
    if let Some(local) = env.local_app_data().filter(|s| !s.trim().is_empty()) {
        let programs = Path::new(&local).join("Programs");
        if let Some(found) = first_existing_with_bin(
            env,
            ScreenshotPlatform::Windows,
            &programs.join("Snow Shot"),
            NAMES,
        ) {
            return Some(found);
        }
        for dir in env.enumerate_directories(&programs) {
            let name = dir
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if name.contains("snow")
                && let Some(found) =
                    first_existing_with_bin(env, ScreenshotPlatform::Windows, &dir, NAMES)
            {
                return Some(found);
            }
        }

        let winget = Path::new(&local)
            .join("Microsoft")
            .join("WinGet")
            .join("Packages");
        for pkg in env.enumerate_directories(&winget) {
            let name = pkg
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if !name.starts_with("mg-chao.snow-shot") {
                continue;
            }
            if let Some(found) =
                first_existing_with_bin(env, ScreenshotPlatform::Windows, &pkg, NAMES)
            {
                return Some(found);
            }
            for child in env.enumerate_directories(&pkg) {
                if let Some(found) =
                    first_existing_with_bin(env, ScreenshotPlatform::Windows, &child, NAMES)
                {
                    return Some(found);
                }
            }
        }
    }
    None
}

fn find_mac(env: &dyn ScreenshotEnvironment) -> Option<PathBuf> {
    const NAMES: &[&str] = &[SNOW_SHOT_BINARY, SNOW_SHOT_LEGACY_BINARY];
    let mut roots = vec![PathBuf::from("/Applications")];
    if let Some(profile) = env.user_profile().filter(|s| !s.trim().is_empty()) {
        roots.push(join_path(
            ScreenshotPlatform::MacOs,
            Path::new(&profile),
            "Applications",
        ));
    }
    for root in roots {
        for bundle in ["Snow Shot.app", "snow_shot.app"] {
            let macos = join_segments(
                ScreenshotPlatform::MacOs,
                &root,
                &[bundle, "Contents", "MacOS"],
            );
            if let Some(found) =
                first_existing_with_bin(env, ScreenshotPlatform::MacOs, &macos, NAMES)
            {
                return Some(found);
            }
        }
    }
    None
}

fn find_linux(env: &dyn ScreenshotEnvironment) -> Option<PathBuf> {
    if let Some(path_env) = env.path_env() {
        for entry in std::env::split_paths(&path_env) {
            let candidate = join_path(ScreenshotPlatform::Linux, &entry, FLAMESHOT_EXECUTABLE);
            if env.file_exists(&candidate) {
                return Some(candidate);
            }
        }
    }
    for fallback in [
        "/usr/bin/flameshot",
        "/usr/local/bin/flameshot",
        "/snap/bin/flameshot",
    ] {
        let p = PathBuf::from(fallback);
        if env.file_exists(&p) {
            return Some(p);
        }
    }
    None
}

fn first_existing_with_bin(
    env: &dyn ScreenshotEnvironment,
    platform: ScreenshotPlatform,
    dir: &Path,
    names: &[&str],
) -> Option<PathBuf> {
    for name in names {
        let direct = join_path(platform, dir, name);
        if env.file_exists(&direct) {
            return Some(direct);
        }
        let nested = join_segments(platform, dir, &["bin", name]);
        if env.file_exists(&nested) {
            return Some(nested);
        }
    }
    None
}

fn found(
    env: &dyn ScreenshotEnvironment,
    platform: ScreenshotPlatform,
    path: &Path,
) -> ScreenshotBackend {
    let mut capture_args = parse_capture_help(env.read_launch_help(path).as_deref());
    if platform == ScreenshotPlatform::Linux && capture_args.is_empty() {
        capture_args.push("gui".to_string());
    }
    let snow_shot = platform != ScreenshotPlatform::Linux;
    let process_name = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(if snow_shot {
            SNOW_SHOT_BINARY
        } else {
            FLAMESHOT_EXECUTABLE
        })
        .to_string();

    ScreenshotBackend {
        installed: true,
        backend_id: if snow_shot { "snow-shot" } else { "flameshot" }.to_string(),
        display_name: if snow_shot { "Snow Shot" } else { "Flameshot" }.to_string(),
        executable_path: Some(path.display().to_string()),
        process_name,
        capture_arguments: capture_args,
        install_hint: install_hint_for(platform).to_string(),
        hotkey_note: hotkey_note_for(platform).to_string(),
    }
}

fn missing(platform: ScreenshotPlatform, hint: &str) -> ScreenshotBackend {
    let snow_shot = platform != ScreenshotPlatform::Linux;
    ScreenshotBackend {
        installed: false,
        backend_id: if snow_shot { "snow-shot" } else { "flameshot" }.to_string(),
        display_name: if snow_shot { "Snow Shot" } else { "Flameshot" }.to_string(),
        executable_path: None,
        process_name: if snow_shot {
            SNOW_SHOT_BINARY
        } else {
            FLAMESHOT_EXECUTABLE
        }
        .to_string(),
        capture_arguments: if platform == ScreenshotPlatform::Linux {
            vec!["gui".to_string()]
        } else {
            Vec::new()
        },
        install_hint: hint.to_string(),
        hotkey_note: hotkey_note_for(platform).to_string(),
    }
}

fn install_hint_for(platform: ScreenshotPlatform) -> &'static str {
    match platform {
        ScreenshotPlatform::Windows => {
            "未找到外部截图程序，也没有检测到内置截图组件。你可以直接点击「全屏截图」，或在设置中指定已有程序路径并刷新。"
        }
        ScreenshotPlatform::MacOs => {
            "未找到 Snow Shot。请从 https://snowshot.top/ 安装，或在设置里填写 Snow Shot.app 内 snow_shot 的绝对路径。"
        }
        ScreenshotPlatform::Linux => {
            "未找到 Flameshot。请用发行版的包管理器安装 flameshot，或在设置里填写可执行文件的绝对路径。"
        }
    }
}

fn hotkey_note_for(platform: ScreenshotPlatform) -> &'static str {
    match platform {
        ScreenshotPlatform::Linux => {
            "截图快捷键由 Flameshot 或桌面环境注册。MyPowerTools 的 Linux 全局热键尚未实现，不会再注册一组。"
        }
        ScreenshotPlatform::MacOs => {
            "截图快捷键由 Snow Shot 自己注册。MyPowerTools 不会再占用一组全局热键；「立即截图」需要在「系统设置 › 隐私与安全性 › 辅助功能」中授权 MyPowerTools。"
        }
        ScreenshotPlatform::Windows => {
            "截图快捷键由 Snow Shot 自己注册。MyPowerTools 不会再占用一组全局热键。"
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use tokio_util::sync::CancellationToken;

    struct StrictEnv {
        platform: ScreenshotPlatform,
        files: Vec<String>,
        user_profile: Option<String>,
        path_env: Option<String>,
        probed: Mutex<Vec<String>>,
    }

    impl StrictEnv {
        fn new(platform: ScreenshotPlatform, files: Vec<&str>) -> Self {
            Self {
                platform,
                files: files.into_iter().map(str::to_string).collect(),
                user_profile: None,
                path_env: None,
                probed: Mutex::new(Vec::new()),
            }
        }

        fn probed(&self) -> Vec<String> {
            self.probed.lock().unwrap_or_else(|e| e.into_inner()).clone()
        }
    }

    impl ScreenshotEnvironment for StrictEnv {
        fn platform(&self) -> ScreenshotPlatform {
            self.platform
        }
        fn program_files(&self) -> Option<String> {
            None
        }
        fn program_files_x86(&self) -> Option<String> {
            None
        }
        fn local_app_data(&self) -> Option<String> {
            None
        }
        fn user_profile(&self) -> Option<String> {
            self.user_profile.clone()
        }
        fn path_env(&self) -> Option<String> {
            self.path_env.clone()
        }
        fn file_exists(&self, path: &Path) -> bool {
            let exact = path.display().to_string();
            self.probed
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(exact.clone());
            self.files.iter().any(|f| f == &exact)
        }
        fn read_all_text(&self, _path: &Path) -> Option<String> {
            None
        }
        fn enumerate_directories(&self, _dir: &Path) -> Vec<PathBuf> {
            Vec::new()
        }
        fn windows_install_locations(&self) -> Vec<String> {
            Vec::new()
        }
        fn read_configured_screenshot_hotkey(&self, _exe_path: &Path) -> Option<String> {
            None
        }
        fn try_send_shortcut(
            &self,
            _gesture: &str,
            _cancel: &CancellationToken,
        ) -> Result<(), String> {
            Ok(())
        }
        fn wait_after_resident_start(&self) {}
        fn is_process_running(&self, _process_name: &str) -> bool {
            false
        }
        fn try_get_live_process_identity(&self, _pid: u32) -> Option<(String, Option<String>)> {
            None
        }
        fn start_process(&self, _exe_path: &Path, _args: &[String]) -> anyhow::Result<u32> {
            anyhow::bail!("unexpected start_process in resolver test")
        }
        fn kill_process(&self, _pid: u32) {}
    }

    #[test]
    fn mac_bundle_joins_the_requested_platform_path() {
        let kuaika_bin = "/Applications/快咔.app/Contents/MacOS/快咔";
        let mac_env = StrictEnv::new(ScreenshotPlatform::MacOs, vec![kuaika_bin]);
        let resolved = resolve_kuaika(&mac_env, Some("/Applications/快咔.app"));
        assert!(resolved.installed);
        assert_eq!(resolved.executable_path.as_deref(), Some(kuaika_bin));
        assert_eq!(resolved.process_name, "快咔");
        assert!(mac_env.probed().iter().all(|p| !p.contains('\\')));

        // Discovery honors macOS separator joining under user_profile too.
        let user_kuaika = "/Users/alice/Applications/Kuaika.app/Contents/MacOS/kuaika";
        let mut discovery_env = StrictEnv::new(ScreenshotPlatform::MacOs, vec![user_kuaika]);
        discovery_env.user_profile = Some("/Users/alice".to_string());
        let discovered = resolve_kuaika(&discovery_env, None);
        assert!(discovered.installed);
        assert_eq!(discovered.executable_path.as_deref(), Some(user_kuaika));
        assert!(discovery_env.probed().iter().all(|p| !p.contains('\\')));

        // Relative .app bundle and Windows-rooted path remain rejected on macOS.
        let rel_env = StrictEnv::new(
            ScreenshotPlatform::MacOs,
            vec!["Applications/快咔.app/Contents/MacOS/快咔"],
        );
        assert!(!resolve_kuaika(&rel_env, Some("Applications/快咔.app")).installed);
        assert!(!resolve_kuaika(&mac_env, Some(r"C:\Temp\Snow Shot\snow_shot.exe")).installed);

        // Snow Shot .app override and Linux PATH join also use POSIX separators.
        let snow_bin = "/Applications/Snow Shot.app/Contents/MacOS/snow_shot";
        let snow_env = StrictEnv::new(ScreenshotPlatform::MacOs, vec![snow_bin]);
        let snow = resolve_backend(&snow_env, Some("/Applications/Snow Shot.app"), "auto");
        assert!(snow.installed);
        assert_eq!(snow.executable_path.as_deref(), Some(snow_bin));
        assert!(snow_env.probed().iter().all(|p| !p.contains('\\')));

        let flameshot_bin = "/opt/flameshot/bin/flameshot";
        let mut linux_env = StrictEnv::new(ScreenshotPlatform::Linux, vec![flameshot_bin]);
        linux_env.path_env = Some("/opt/flameshot/bin".to_string());
        let linux = resolve_backend(&linux_env, None, "auto");
        assert!(linux.installed);
        assert_eq!(linux.executable_path.as_deref(), Some(flameshot_bin));
        assert!(linux_env.probed().iter().all(|p| !p.contains('\\')));
    }
}
