//! Verified official Snow Shot downloader and user-scope installer.
//!
//! Never runs automatically: invoked only via explicit `screenshot.install`.
//! Enforces per-asset `.sha256` verification matching the stable alias or final redirected/
//! `Content-Disposition` filename, body-read deadline, zip-slip protection, symlink rejection,
//! user-data preservation across root/bin layouts, and rollback on replacement failure.

use crate::platform::ScreenshotPlatform;
use crate::resolver::SNOW_SHOT_EXECUTABLE;
use anyhow::{Result, anyhow};
use reqwest::header::CONTENT_DISPOSITION;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

pub const SETUP_BASE_URL: &str = "https://snowshot.top/setup/";
pub const MAC_DISK_IMAGE: &str = "snow-shot_macos-arm64.dmg";
pub const WINDOWS_PORTABLE_ARCHIVE: &str = "snow-shot_windows-x64-portable.zip";
pub const WINDOWS_CHECKSUMS: &str = "snow-shot_windows-x64-portable.zip.sha256";
const DEFAULT_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(20 * 60);
const DEFAULT_TOOL_TIMEOUT: Duration = Duration::from_secs(3 * 60);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScreenshotInstallStatus {
    pub state: String,
    pub message: String,
}

impl ScreenshotInstallStatus {
    pub fn idle() -> Self {
        Self {
            state: "idle".to_string(),
            message: String::new(),
        }
    }

    pub fn in_progress(&self) -> bool {
        self.state == "installing"
    }
}

pub struct InstallerConfig {
    pub platform: ScreenshotPlatform,
    pub user_profile: Option<PathBuf>,
    pub local_app_data: Option<PathBuf>,
    pub base_url: String,
    pub download_timeout: Duration,
}

impl InstallerConfig {
    pub fn real() -> Self {
        Self {
            platform: ScreenshotPlatform::detect(),
            user_profile: std::env::var_os("USERPROFILE")
                .or_else(|| std::env::var_os("HOME"))
                .map(PathBuf::from),
            local_app_data: std::env::var_os("LOCALAPPDATA").map(PathBuf::from),
            base_url: SETUP_BASE_URL.to_string(),
            download_timeout: DEFAULT_DOWNLOAD_TIMEOUT,
        }
    }
}

struct InstallerInner {
    status: ScreenshotInstallStatus,
    in_flight: bool,
    cancel: Option<CancellationToken>,
}

pub struct ScreenshotSnowShotInstaller {
    config: InstallerConfig,
    inner: Mutex<InstallerInner>,
}

impl ScreenshotSnowShotInstaller {
    pub fn new(config: InstallerConfig) -> Self {
        Self {
            config,
            inner: Mutex::new(InstallerInner {
                status: ScreenshotInstallStatus::idle(),
                in_flight: false,
                cancel: None,
            }),
        }
    }

    pub fn real() -> Self {
        Self::new(InstallerConfig::real())
    }

    pub fn status(&self) -> ScreenshotInstallStatus {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .status
            .clone()
    }

    pub fn cancel(&self) -> bool {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(tok) = guard.cancel.as_ref() {
            tok.cancel();
            true
        } else {
            false
        }
    }

    pub fn is_supported(&self) -> Result<(), String> {
        match self.config.platform {
            ScreenshotPlatform::MacOs => {
                if is_apple_silicon() {
                    Ok(())
                } else {
                    Err("Snow Shot 目前只发布 Apple 芯片（M 系列）的 Mac 版本，这台 Intel Mac 无法自动安装。".to_string())
                }
            }
            ScreenshotPlatform::Windows => {
                if self
                    .config
                    .local_app_data
                    .as_ref()
                    .is_some_and(|p| !p.as_os_str().is_empty())
                {
                    Ok(())
                } else {
                    Err("找不到当前用户的程序目录，无法自动安装 Snow Shot。".to_string())
                }
            }
            ScreenshotPlatform::Linux => {
                Err("Linux 请用发行版的包管理器安装 flameshot。".to_string())
            }
        }
    }

    /// Starts an installation if none is running. Calls `on_complete` with the final status.
    pub fn try_start_install<F>(self: &Arc<Self>, on_complete: F) -> (bool, ScreenshotInstallStatus)
    where
        F: FnOnce(ScreenshotInstallStatus) + Send + 'static,
    {
        let cancel = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if inner.in_flight {
                return (false, inner.status.clone());
            }
            if let Err(reason) = self.is_supported() {
                inner.status = ScreenshotInstallStatus {
                    state: "unsupported".to_string(),
                    message: reason,
                };
                return (false, inner.status.clone());
            }
            let tok = CancellationToken::new();
            inner.in_flight = true;
            inner.cancel = Some(tok.clone());
            inner.status = ScreenshotInstallStatus {
                state: "installing".to_string(),
                message: "正在下载并安装 Snow Shot，完成后会自动启动。".to_string(),
            };
            tok
        };

        let installer = self.clone();
        let initial = self.status();
        tokio::spawn(async move {
            let result = installer.run_install(cancel).await;
            {
                let mut inner = installer.inner.lock().unwrap_or_else(|e| e.into_inner());
                inner.in_flight = false;
                inner.cancel = None;
                inner.status = result.clone();
            }
            on_complete(result);
        });

        (true, initial)
    }

    async fn run_install(&self, cancel: CancellationToken) -> ScreenshotInstallStatus {
        let work_root = std::env::temp_dir().join(format!("mpt-snowshot-{}", Uuid::new_v4().simple()));
        let outcome = async {
            tokio::fs::create_dir_all(&work_root).await?;
            match self.config.platform {
                ScreenshotPlatform::MacOs => self.install_mac(&work_root, &cancel).await,
                ScreenshotPlatform::Windows => self.install_windows(&work_root, &cancel).await,
                ScreenshotPlatform::Linux => {
                    Err(anyhow!("Linux 请用发行版的包管理器安装 flameshot。"))
                }
            }
        }
        .await;
        let _ = tokio::fs::remove_dir_all(&work_root).await;

        match outcome {
            Ok(installed_path) => ScreenshotInstallStatus {
                state: "installed".to_string(),
                message: format!("Snow Shot 已安装到 {}。", installed_path.display()),
            },
            Err(err) => ScreenshotInstallStatus {
                state: "failed".to_string(),
                message: format!(
                    "自动安装 Snow Shot 失败：{err} 可以稍后在截图页面点「下载并安装 Snow Shot」重试，或从 https://snowshot.top/ 手动安装。"
                ),
            },
        }
    }

    async fn install_windows(&self, work_root: &Path, cancel: &CancellationToken) -> Result<PathBuf> {
        let local_app_data = self
            .config
            .local_app_data
            .clone()
            .ok_or_else(|| anyhow!("找不到当前用户的程序目录。"))?;
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::limited(10))
            .build()?;

        let archive = work_root.join(WINDOWS_PORTABLE_ARCHIVE);
        let asset_url = format!("{}{WINDOWS_PORTABLE_ARCHIVE}", self.config.base_url);
        let checksum_url = format!("{}{WINDOWS_CHECKSUMS}", self.config.base_url);

        let downloaded_name = download_to_file_with_timeout(
            &client,
            &asset_url,
            &archive,
            self.config.download_timeout,
            cancel,
        )
        .await?;
        let checksum_text = download_text_with_timeout(
            &client,
            &checksum_url,
            self.config.download_timeout,
            cancel,
        )
        .await?;
        let expected = parse_checksum(
            &checksum_text,
            WINDOWS_PORTABLE_ARCHIVE,
            Some(&downloaded_name),
        )?;
        verify_sha256_file(&archive, &expected)?;

        let programs = local_app_data.join("Programs");
        tokio::fs::create_dir_all(&programs).await?;
        let extracted =
            programs.join(format!(".snow-shot-mpt-install-{}", Uuid::new_v4().simple()));
        let extract_result = tokio::task::spawn_blocking({
            let archive = archive.clone();
            let extracted = extracted.clone();
            let programs = programs.clone();
            move || {
                extract_zip_safely(&archive, &extracted)?;
                move_windows_payload(&extracted, &programs, &mut |src, dst| {
                    std::fs::rename(src, dst)
                })
            }
        })
        .await
        .map_err(|e| anyhow!("解压安装失败：{e}"))?;

        let _ = tokio::fs::remove_dir_all(&extracted).await;
        extract_result
    }

    async fn install_mac(&self, work_root: &Path, cancel: &CancellationToken) -> Result<PathBuf> {
        let user_profile = self
            .config
            .user_profile
            .clone()
            .ok_or_else(|| anyhow!("找不到当前用户目录。"))?;
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::limited(10))
            .build()?;

        let dmg = work_root.join(MAC_DISK_IMAGE);
        let asset_url = format!("{}{MAC_DISK_IMAGE}", self.config.base_url);
        let checksum_url = format!("{}{MAC_DISK_IMAGE}.sha256", self.config.base_url);

        let downloaded_name = download_to_file_with_timeout(
            &client,
            &asset_url,
            &dmg,
            self.config.download_timeout,
            cancel,
        )
        .await?;
        let checksum_text = download_text_with_timeout(
            &client,
            &checksum_url,
            self.config.download_timeout,
            cancel,
        )
        .await?;
        let expected = parse_checksum(&checksum_text, MAC_DISK_IMAGE, Some(&downloaded_name))?;
        verify_sha256_file(&dmg, &expected)?;

        let mount_point = work_root.join("mount");
        tokio::fs::create_dir_all(&mount_point).await?;

        let dmg_clone = dmg.clone();
        let mount_clone = mount_point.clone();
        tokio::task::spawn_blocking(move || install_mac_dmg(&dmg_clone, &mount_clone, &user_profile))
            .await
            .map_err(|e| anyhow!("安装 DMG 失败：{e}"))?
    }
}

pub async fn download_to_file_with_timeout(
    client: &reqwest::Client,
    url: &str,
    dest: &Path,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<String> {
    let op = async {
        let mut resp = client.get(url).send().await?.error_for_status()?;
        let downloaded_name = extract_download_name(&resp, url);
        let mut file = tokio::fs::File::create(dest).await?;
        while let Some(chunk) = resp.chunk().await? {
            file.write_all(&chunk).await?;
        }
        file.flush().await?;
        Ok::<String, anyhow::Error>(downloaded_name)
    };

    let result = tokio::select! {
        biased;
        () = cancel.cancelled() => Err(anyhow!("下载已取消。")),
        res = tokio::time::timeout(timeout, op) => match res {
            Ok(inner) => inner,
            Err(_) => Err(anyhow!("下载超时。")),
        }
    };
    if result.is_err() {
        let _ = tokio::fs::remove_file(dest).await;
    }
    result
}

pub async fn download_text_with_timeout(
    client: &reqwest::Client,
    url: &str,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<String> {
    let op = async {
        let mut resp = client.get(url).send().await?.error_for_status()?;
        let mut bytes = Vec::new();
        while let Some(chunk) = resp.chunk().await? {
            if bytes.len() + chunk.len() > 1024 * 1024 {
                return Err(anyhow!("校验文件异常过大。"));
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok::<String, anyhow::Error>(String::from_utf8_lossy(&bytes).into_owned())
    };

    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(anyhow!("下载校验文件已取消。")),
        res = tokio::time::timeout(timeout, op) => match res {
            Ok(inner) => inner,
            Err(_) => Err(anyhow!("下载校验文件超时。")),
        }
    }
}

pub fn extract_download_name(resp: &reqwest::Response, fallback_url: &str) -> String {
    if let Some(cd) = resp
        .headers()
        .get(CONTENT_DISPOSITION)
        .and_then(|v| v.to_str().ok())
        && let Some(name) = parse_content_disposition_filename(cd)
    {
        return name;
    }
    let last_segment = resp
        .url()
        .path_segments()
        .and_then(|mut s| s.next_back())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            fallback_url
                .split('/')
                .next_back()
                .map(|s| s.split('?').next().unwrap_or(s))
        })
        .unwrap_or("");
    percent_decode(last_segment)
}

pub fn parse_content_disposition_filename(header: &str) -> Option<String> {
    let mut plain: Option<String> = None;
    for part in header.split(';') {
        let trimmed = part.trim();
        let lower = trimmed.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("filename*=") {
            let _ = rest;
            let value = trimmed.split_once('=').map(|(_, v)| v).unwrap_or("");
            let cleaned = value.trim().trim_matches('"');
            let encoded = cleaned.split("''").nth(1).unwrap_or(cleaned);
            let decoded = percent_decode(encoded);
            if !decoded.is_empty() {
                return Some(decoded);
            }
        } else if lower.starts_with("filename=") {
            let value = trimmed.split_once('=').map(|(_, v)| v).unwrap_or("");
            let cleaned = value.trim().trim_matches('"').to_string();
            if !cleaned.is_empty() {
                plain = Some(cleaned);
            }
        }
    }
    plain
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Reads a lowercase SHA-256 from either a single-hash file or a `"hash  name"` list.
/// When a filename list is given, the entry must match `file_name` or `downloaded_file_name`.
pub fn parse_checksum(
    text: &str,
    file_name: &str,
    downloaded_file_name: Option<&str>,
) -> Result<String> {
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    for line in &lines {
        let mut iter = line.splitn(2, char::is_whitespace);
        let Some(hash) = iter.next().map(str::trim) else {
            continue;
        };
        if !is_sha256(hash) {
            continue;
        }
        let rest = iter.next().map(str::trim).unwrap_or("");
        if rest.is_empty() && lines.len() == 1 {
            return Ok(hash.to_ascii_lowercase());
        }
        if !rest.is_empty() {
            let name = rest.trim_start_matches('*').trim();
            let matches_expected = name.eq_ignore_ascii_case(file_name)
                || name
                    .to_ascii_lowercase()
                    .ends_with(&format!("/{}", file_name.to_ascii_lowercase()));
            let matches_downloaded = downloaded_file_name
                .filter(|d| !d.trim().is_empty())
                .is_some_and(|d| {
                    name.eq_ignore_ascii_case(d)
                        || name
                            .to_ascii_lowercase()
                            .ends_with(&format!("/{}", d.to_ascii_lowercase()))
                });
            if matches_expected || matches_downloaded {
                return Ok(hash.to_ascii_lowercase());
            }
        }
    }
    Err(anyhow!("发布方没有提供 {file_name} 的 SHA-256 校验值。"))
}

fn is_sha256(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

pub fn verify_sha256_file(path: &Path, expected_lower_hex: &str) -> Result<()> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    std::io::copy(&mut file, &mut hasher)?;
    let digest = hasher.finalize();
    let mut actual = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(&mut actual, "{byte:02x}");
    }
    if actual != expected_lower_hex {
        return Err(anyhow!("下载文件的 SHA-256 校验不一致，已放弃安装。"));
    }
    Ok(())
}

pub fn extract_zip_safely(archive_path: &Path, dest: &Path) -> Result<()> {
    let file = std::fs::File::open(archive_path)?;
    let mut archive = zip::ZipArchive::new(file)?;
    std::fs::create_dir_all(dest)?;

    for i in 0..archive.len() {
        let mut entry = archive.by_index(i)?;
        // Reject symlinks inside archives.
        if let Some(mode) = entry.unix_mode()
            && (mode & 0o170000) == 0o120000
        {
            return Err(anyhow!("压缩包包含不支持的符号链接项。"));
        }
        let Some(rel_path) = entry.enclosed_name() else {
            return Err(anyhow!("压缩包包含不安全的路径项。"));
        };
        let out_path = dest.join(rel_path);
        if entry.is_dir() {
            std::fs::create_dir_all(&out_path)?;
        } else {
            if let Some(parent) = out_path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let mut out_file = std::fs::File::create(&out_path)?;
            std::io::copy(&mut entry, &mut out_file)?;
        }
    }
    Ok(())
}

/// Replaces `%LOCALAPPDATA%\Programs\Snow Shot` safely while preserving user portable settings
/// and refusing to follow symlink/reparse points.
pub fn move_windows_payload(
    extracted: &Path,
    programs: &Path,
    move_dir: &mut dyn FnMut(&Path, &Path) -> std::io::Result<()>,
) -> Result<PathBuf> {
    let executable = find_executable_shortest(extracted, SNOW_SHOT_EXECUTABLE)
        .ok_or_else(|| anyhow!("下载的压缩包里没有 {SNOW_SHOT_EXECUTABLE}。"))?;
    let exe_dir = executable
        .parent()
        .ok_or_else(|| anyhow!("无效的解压目录结构。"))?
        .to_path_buf();
    let payload_root = if exe_dir
        .file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("bin"))
    {
        exe_dir
            .parent()
            .ok_or_else(|| anyhow!("无效的 bin 目录结构。"))?
            .to_path_buf()
    } else {
        exe_dir.clone()
    };

    let target = programs.join("Snow Shot");
    preserve_windows_user_data(&target, &payload_root, &exe_dir)?;

    let backup = programs.join(format!(".snow-shot-mpt-backup-{}", Uuid::new_v4().simple()));
    let had_target = target.exists();
    if had_target {
        move_dir(&target, &backup)?;
    }

    if let Err(install_err) = move_dir(&payload_root, &target) {
        if had_target
            && let Err(rollback_err) = move_dir(&backup, &target)
        {
            return Err(anyhow!(
                "安装替换失败，原安装和设置已保留在 {}。（{install_err}; {rollback_err}）",
                backup.display()
            ));
        }
        return Err(install_err.into());
    }

    let _ = std::fs::remove_dir_all(&backup);
    Ok(target)
}

fn find_executable_shortest(root: &Path, name: &str) -> Option<PathBuf> {
    let mut best: Option<PathBuf> = None;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.filter_map(Result::ok) {
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                stack.push(path);
            } else if meta.is_file()
                && path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .is_some_and(|n| n.eq_ignore_ascii_case(name))
            {
                let replace = best
                    .as_ref()
                    .is_none_or(|b| path.as_os_str().len() < b.as_os_str().len());
                if replace {
                    best = Some(path);
                }
            }
        }
    }
    best
}

fn preserve_windows_user_data(
    target: &Path,
    payload_root: &Path,
    executable_dir: &Path,
) -> Result<()> {
    reject_user_data_link(target)?;
    reject_user_data_link(&target.join("bin"))?;

    for relative in [
        Path::new("portable"),
        Path::new("config.json"),
        Path::new("bin/portable"),
        Path::new("bin/config.json"),
    ] {
        copy_user_data(&target.join(relative), &payload_root.join(relative))?;
    }

    let old_bin = target.join("bin");
    let old_exe_dir = if target.join(SNOW_SHOT_EXECUTABLE).is_file() {
        target.to_path_buf()
    } else if old_bin.join(SNOW_SHOT_EXECUTABLE).is_file()
        || old_bin.join("portable").join("config.json").is_file()
        || old_bin.join("config.json").is_file()
    {
        old_bin
    } else {
        target.to_path_buf()
    };

    let old_rel = old_exe_dir.strip_prefix(target).unwrap_or(Path::new(""));
    let new_rel = executable_dir
        .strip_prefix(payload_root)
        .unwrap_or(Path::new(""));
    if old_rel != new_rel {
        let prev_dest = target.join(new_rel);
        for name in ["portable", "config.json"] {
            if !path_exists_no_follow(&prev_dest.join(name)) {
                copy_user_data(&old_exe_dir.join(name), &executable_dir.join(name))?;
            }
        }
    }

    Ok(())
}

fn copy_user_data(src: &Path, dst: &Path) -> Result<()> {
    if !path_exists_no_follow(src) {
        return Ok(());
    }
    reject_user_data_link(src)?;
    let meta = std::fs::symlink_metadata(src)?;
    if meta.is_dir() {
        std::fs::create_dir_all(dst)?;
        for entry in std::fs::read_dir(src)? {
            let entry = entry?;
            copy_user_data(&entry.path(), &dst.join(entry.file_name()))?;
        }
    } else {
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::copy(src, dst)?;
    }
    Ok(())
}

fn path_exists_no_follow(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

fn reject_user_data_link(path: &Path) -> Result<()> {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return Ok(());
    };
    let mut is_link = meta.file_type().is_symlink();
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            is_link = true;
        }
    }
    if is_link {
        return Err(anyhow!(
            "无法安全迁移链接形式的 Snow Shot 设置：{}",
            path.display()
        ));
    }
    Ok(())
}

fn install_mac_dmg(dmg: &Path, mount_point: &Path, user_profile: &Path) -> Result<PathBuf> {
    run_tool(
        "/usr/bin/hdiutil",
        &[
            "attach",
            &dmg.display().to_string(),
            "-nobrowse",
            "-readonly",
            "-noautoopen",
            "-mountpoint",
            &mount_point.display().to_string(),
        ],
    )?;

    struct DetachGuard(PathBuf);
    impl Drop for DetachGuard {
        fn drop(&mut self) {
            let _ = run_tool(
                "/usr/bin/hdiutil",
                &["detach", &self.0.display().to_string(), "-force"],
            );
        }
    }
    let _detach = DetachGuard(mount_point.to_path_buf());

    let mut apps: Vec<PathBuf> = std::fs::read_dir(mount_point)?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            p.is_dir()
                && p.extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("app"))
        })
        .collect();
    apps.sort_by_key(|p| {
        !p.file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case("Snow Shot.app"))
    });
    let source = apps
        .into_iter()
        .next()
        .ok_or_else(|| anyhow!("安装镜像里没有 Snow Shot.app。"))?;

    let applications = user_profile.join("Applications");
    std::fs::create_dir_all(&applications)?;
    let target = applications.join("Snow Shot.app");
    let staging = applications.join(".Snow Shot.app.mpt-install");
    let _ = std::fs::remove_dir_all(&staging);

    run_tool(
        "/usr/bin/ditto",
        &[&source.display().to_string(), &staging.display().to_string()],
    )?;
    let _ = std::fs::remove_dir_all(&target);
    std::fs::rename(&staging, &target)?;
    let _ = run_tool(
        "/usr/bin/xattr",
        &["-dr", "com.apple.quarantine", &target.display().to_string()],
    );
    Ok(target)
}

fn is_apple_silicon() -> bool {
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        return true;
    }
    if cfg!(target_os = "macos") {
        return run_tool("/usr/sbin/sysctl", &["-n", "hw.optional.arm64"])
            .map(|s| s.trim() == "1")
            .unwrap_or(false);
    }
    false
}

fn run_tool(program: &str, args: &[&str]) -> Result<String> {
    use std::io::Read;

    let mut cmd = std::process::Command::new(program);
    cmd.args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let mut child = cmd.spawn().map_err(|e| anyhow!("无法启动 {program}：{e}"))?;
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    let out_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(s) = stdout.as_mut() {
            let _ = s.read_to_end(&mut buf);
        }
        buf
    });
    let err_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(s) = stderr.as_mut() {
            let _ = s.read_to_end(&mut buf);
        }
        buf
    });

    let start = std::time::Instant::now();
    let status = loop {
        match child.try_wait()? {
            Some(status) => break status,
            None if start.elapsed() > DEFAULT_TOOL_TIMEOUT => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = out_thread.join();
                let _ = err_thread.join();
                return Err(anyhow!("{program} 超时。"));
            }
            None => std::thread::sleep(Duration::from_millis(50)),
        }
    };
    let out_bytes = out_thread.join().unwrap_or_default();
    let err_bytes = err_thread.join().unwrap_or_default();
    if !status.success() {
        let stderr_text = String::from_utf8_lossy(&err_bytes);
        return Err(anyhow!(
            "{program} 失败（{}）：{}",
            status.code().unwrap_or(-1),
            stderr_text.trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out_bytes).into_owned())
}
