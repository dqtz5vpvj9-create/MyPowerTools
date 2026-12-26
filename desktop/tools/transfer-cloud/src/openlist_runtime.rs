//! Managed OpenList v4.2.6 runtime lifecycle matching legacy `OpenListRuntime.cs`.
//!
//! Nothing downloads or starts on construction. Only explicit calls to `initialize_admin`,
//! `install`, or `start` interact with the filesystem, network, or child process.

use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::io::AsyncWriteExt;
use tokio::process::{Child, Command};
use tokio_util::sync::CancellationToken;

use crate::http_util::build_no_redirect_client;
use crate::validation::require_private_direct_address;

pub const OPENLIST_VERSION: &str = "v4.2.6";
pub const OPENLIST_PORT: u16 = 15244;
pub const EXECUTABLE_ENV: &str = "MPT_OPENLIST_RUNTIME";
pub const ANDROID_LIBRARY_NAME: &str = "libopenlist.so";

const ANDROID_ABI_DIRS: &[&str] = &[
    "arm64",
    "arm64-v8a",
    "arm",
    "armeabi",
    "armeabi-v7a",
    "x86",
    "x86_64",
];

pub const ANDROID_RUNTIME_MISSING_MESSAGE: &str =
    "Android 版必须使用随 MPT 打包的内嵌 OpenList 运行时（APK 内的 lib/<abi>/libopenlist.so）。Android 10+ 不允许执行应用数据目录中的文件，所以这里不会下载或安装 Linux 可执行文件。请安装包含该运行时的 MPT 版本，或用 MPT_OPENLIST_RUNTIME 指向一个可执行文件。";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenListRuntimeOrigin {
    ReleaseArchive,
    EmbeddedAndroidLibrary,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenListDesktopPlatform {
    Windows,
    MacOS,
    Linux,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenListArch {
    X64,
    Arm64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenListRuntimeTarget {
    pub origin: OpenListRuntimeOrigin,
    pub asset_os: &'static str,
    pub asset_arch: &'static str,
}

impl OpenListRuntimeTarget {
    pub fn is_android(&self) -> bool {
        self.origin == OpenListRuntimeOrigin::EmbeddedAndroidLibrary
    }

    pub fn executable_name(&self) -> &'static str {
        if self.asset_os == "windows" {
            "openlist.exe"
        } else {
            "openlist"
        }
    }

    pub fn archive_suffix(&self) -> &'static str {
        if self.asset_os == "windows" {
            ".zip"
        } else {
            ".tar.gz"
        }
    }

    pub fn asset_name(&self) -> String {
        format!(
            "openlist-{}-{}{}",
            self.asset_os,
            self.asset_arch,
            self.archive_suffix()
        )
    }
}

pub fn describe_target(
    origin: OpenListRuntimeOrigin,
    desktop: OpenListDesktopPlatform,
    arch: OpenListArch,
) -> OpenListRuntimeTarget {
    let asset_arch = match arch {
        OpenListArch::X64 => "amd64",
        OpenListArch::Arm64 => "arm64",
    };
    let asset_os = if origin == OpenListRuntimeOrigin::EmbeddedAndroidLibrary {
        "android"
    } else {
        match desktop {
            OpenListDesktopPlatform::Windows => "windows",
            OpenListDesktopPlatform::MacOS => "darwin",
            OpenListDesktopPlatform::Linux => "linux",
        }
    };
    OpenListRuntimeTarget {
        origin,
        asset_os,
        asset_arch,
    }
}

pub fn detect_target() -> Result<OpenListRuntimeTarget> {
    let origin = if cfg!(target_os = "android") {
        OpenListRuntimeOrigin::EmbeddedAndroidLibrary
    } else {
        OpenListRuntimeOrigin::ReleaseArchive
    };
    let desktop = if cfg!(windows) {
        OpenListDesktopPlatform::Windows
    } else if cfg!(target_os = "macos") {
        OpenListDesktopPlatform::MacOS
    } else {
        OpenListDesktopPlatform::Linux
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" => OpenListArch::X64,
        "aarch64" => OpenListArch::Arm64,
        other => bail!("不支持的处理器架构：{other}。"),
    };
    Ok(describe_target(origin, desktop, arch))
}

pub fn layout_executable(dir: &Path, target: &OpenListRuntimeTarget) -> PathBuf {
    dir.join(OPENLIST_VERSION).join(target.executable_name())
}

pub fn packaged_executable(module_dir: Option<&Path>, target: &OpenListRuntimeTarget) -> Option<PathBuf> {
    let base = module_dir?;
    if base.as_os_str().is_empty() {
        return None;
    }
    Some(
        base.join("runtime")
            .join("openlist")
            .join(OPENLIST_VERSION)
            .join(target.executable_name()),
    )
}

pub fn select_desktop_executable(
    override_path: Option<&Path>,
    packaged_path: Option<&Path>,
    installed_path: &Path,
    file_exists: impl Fn(&Path) -> bool,
) -> PathBuf {
    if let Some(p) = override_path {
        if !p.as_os_str().is_empty() && file_exists(p) {
            return p.to_path_buf();
        }
    }
    if let Some(p) = packaged_path {
        if !p.as_os_str().is_empty() && file_exists(p) {
            return p.to_path_buf();
        }
    }
    installed_path.to_path_buf()
}

pub fn select_android_executable(
    override_path: Option<&Path>,
    native_lib_dir: Option<&Path>,
    file_exists: impl Fn(&Path) -> bool,
) -> Option<PathBuf> {
    if let Some(p) = override_path {
        if !p.as_os_str().is_empty() && file_exists(p) {
            return Some(p.to_path_buf());
        }
    }
    if let Some(dir) = native_lib_dir {
        let candidate = dir.join(ANDROID_LIBRARY_NAME);
        if file_exists(&candidate) {
            return Some(candidate);
        }
    }
    None
}

pub fn require_android_executable(
    override_path: Option<&Path>,
    native_lib_dir: Option<&Path>,
    file_exists: impl Fn(&Path) -> bool,
) -> Result<PathBuf> {
    select_android_executable(override_path, native_lib_dir, file_exists)
        .ok_or_else(|| anyhow::anyhow!("{ANDROID_RUNTIME_MISSING_MESSAGE}"))
}

pub fn mapped_path(line: &str) -> Option<&str> {
    let idx = line.find(" /")?;
    let trimmed = line[idx + 1..].trim_end_matches(['\r', '\n', ' ', '\t']);
    if trimmed.starts_with('/') {
        Some(trimmed)
    } else {
        None
    }
}

pub fn native_library_dir_from_maps(maps: &str) -> Option<PathBuf> {
    for line in maps.lines() {
        let Some(raw_path) = mapped_path(line) else {
            continue;
        };
        if !raw_path.ends_with(".so") {
            continue;
        }
        let path = Path::new(raw_path);
        let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if !file_name.starts_with("lib") {
            continue;
        }
        let Some(parent) = path.parent() else {
            continue;
        };
        let parent_name = parent.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if ANDROID_ABI_DIRS.contains(&parent_name) {
            return Some(parent.to_path_buf());
        }
    }
    None
}

/// Parses OpenList's `admin random` output (`password: <value>`).
pub fn parse_generated_admin_password(stdout: &str) -> Option<String> {
    for line in stdout.lines() {
        if let Some(rest) = line.strip_prefix("password:") {
            let token = rest.split_whitespace().next()?;
            if !token.is_empty() {
                return Some(token.to_string());
            }
        }
    }
    None
}

pub struct OpenListRuntime {
    directory: PathBuf,
    port: u16,
    address: String,
    executable_override: Option<PathBuf>,
    module_dir: Option<PathBuf>,
    child: Option<Child>,
}

impl OpenListRuntime {
    pub fn new(directory: PathBuf) -> Self {
        Self {
            directory,
            port: OPENLIST_PORT,
            address: "127.0.0.1".to_string(),
            executable_override: None,
            module_dir: None,
            child: None,
        }
    }

    pub fn with_port(mut self, port: u16) -> Self {
        self.port = port;
        self
    }

    pub fn with_executable_override(mut self, exe: Option<PathBuf>) -> Self {
        self.executable_override = exe;
        self
    }

    pub fn with_module_dir(mut self, dir: Option<PathBuf>) -> Self {
        self.module_dir = dir;
        self
    }

    pub fn directory(&self) -> &Path {
        &self.directory
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn address(&self) -> &str {
        &self.address
    }

    pub fn admin_url(&self) -> String {
        let host = if self.address.contains(':') && !self.address.starts_with('[') {
            format!("[{}]", self.address)
        } else {
            self.address.clone()
        };
        format!("http://{host}:{}/@manage", self.port)
    }

    pub fn base_url(&self) -> String {
        let host = if self.address.contains(':') && !self.address.starts_with('[') {
            format!("[{}]", self.address)
        } else {
            self.address.clone()
        };
        format!("http://{host}:{}", self.port)
    }

    pub fn is_running(&mut self) -> bool {
        let Some(child) = self.child.as_mut() else {
            return false;
        };
        match child.try_wait() {
            Ok(None) => true,
            _ => {
                self.child = None;
                false
            }
        }
    }

    pub fn env_override(&self) -> Option<PathBuf> {
        if let Some(ref explicit) = self.executable_override {
            return Some(explicit.clone());
        }
        std::env::var_os(EXECUTABLE_ENV)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    }

    pub async fn install(&self, cancel: &CancellationToken) -> Result<PathBuf> {
        let target = detect_target()?;
        if target.is_android() {
            let env_ovr = self.env_override();
            let maps_dir = tokio::fs::read_to_string("/proc/self/maps")
                .await
                .ok()
                .and_then(|s| native_library_dir_from_maps(&s));
            return require_android_executable(
                env_ovr.as_deref(),
                maps_dir.as_deref(),
                |p| p.is_file(),
            );
        }
        let exe = layout_executable(&self.directory, &target);
        if exe.is_file() {
            return Ok(exe);
        }
        download_release(&exe, &target, cancel).await?;
        Ok(exe)
    }

    async fn resolve_executable(&self, cancel: &CancellationToken) -> Result<PathBuf> {
        let target = detect_target()?;
        if target.is_android() {
            let env_ovr = self.env_override();
            let maps_dir = tokio::fs::read_to_string("/proc/self/maps")
                .await
                .ok()
                .and_then(|s| native_library_dir_from_maps(&s));
            return require_android_executable(
                env_ovr.as_deref(),
                maps_dir.as_deref(),
                |p| p.is_file(),
            );
        }
        let env_ovr = self.env_override();
        let pkg = packaged_executable(self.module_dir.as_deref(), &target);
        let installed = layout_executable(&self.directory, &target);
        let chosen = select_desktop_executable(
            env_ovr.as_deref(),
            pkg.as_deref(),
            &installed,
            |p| p.is_file(),
        );
        if !chosen.is_file() {
            return self.install(cancel).await;
        }
        Ok(chosen)
    }

    /// Generates a random admin password on first run (when `data/data.db` does not exist yet).
    pub async fn initialize_admin(&self, cancel: &CancellationToken) -> Result<Option<String>> {
        let exe = self.resolve_executable(cancel).await?;
        let data_dir = self.directory.join("data");
        if data_dir.join("data.db").exists() {
            return Ok(None);
        }
        let mut cmd = hidden_command(&exe);
        cmd.args(["admin", "random", "--data"])
            .arg(&data_dir)
            .env("OPENLIST_LOG_ENABLE", "false")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let output = tokio::select! {
            _ = cancel.cancelled() => bail!("操作已取消。"),
            res = tokio::time::timeout(Duration::from_secs(30), cmd.output()) => {
                match res {
                    Ok(Ok(out)) => out,
                    Ok(Err(e)) => return Err(e).context("启动 OpenList 管理员初始化失败。"),
                    Err(_) => bail!("OpenList 管理员初始化超时。"),
                }
            }
        };
        if !output.status.success() {
            bail!("OpenList 管理员初始化失败。");
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        let password = parse_generated_admin_password(&stdout)
            .ok_or_else(|| anyhow::anyhow!("OpenList 管理员初始化失败。"))?;
        Ok(Some(password))
    }

    pub async fn start(&mut self, address: &str, cancel: &CancellationToken) -> Result<()> {
        if self.is_running() {
            return Ok(());
        }
        if self.child.is_some() {
            self.stop().await;
        }
        let ip: IpAddr = address
            .parse()
            .map_err(|_| anyhow::anyhow!("OpenList 监听地址无效：{address}。"))?;
        require_private_direct_address(ip)?;
        let exe = self.resolve_executable(cancel).await?;
        self.address = address.to_string();
        let data_dir = self.directory.join("data");
        tokio::fs::create_dir_all(&data_dir).await?;

        let mut cmd = hidden_command(&exe);
        cmd.args(["server", "--data"])
            .arg(&data_dir)
            .env("OPENLIST_ADDR", address)
            .env("OPENLIST_HTTP_PORT", self.port.to_string())
            .env("OPENLIST_TLS_INSECURE_SKIP_VERIFY", "false")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if cfg!(target_os = "android") {
            let tmp = self.directory.join("tmp");
            tokio::fs::create_dir_all(&tmp).await?;
            cmd.env("TMPDIR", &tmp).env("TMP", &tmp);
        }
        let child = cmd.spawn().context("无法启动 OpenList。")?;
        self.child = Some(child);

        let ping_url = format!("{}/ping", self.base_url());
        let http = build_no_redirect_client(Duration::from_secs(2), true)?;
        let wait_res: Result<()> = async {
            for _ in 0..60 {
                if cancel.is_cancelled() {
                    bail!("操作已取消。");
                }
                if let Some(child) = self.child.as_mut() {
                    if let Ok(Some(status)) = child.try_wait() {
                        bail!("OpenList 启动失败，退出码 {}。", status.code().unwrap_or(-1));
                    }
                }
                if let Ok(Ok(resp)) = tokio::time::timeout(
                    Duration::from_secs(2),
                    http.get(&ping_url).send(),
                )
                .await
                {
                    if resp.status().is_success() {
                        return Ok(());
                    }
                }
                tokio::select! {
                    _ = cancel.cancelled() => bail!("操作已取消。"),
                    _ = tokio::time::sleep(Duration::from_millis(500)) => {}
                }
            }
            bail!("OpenList 启动超时。");
        }
        .await;
        if wait_res.is_err() {
            self.stop().await;
        }
        wait_res
    }

    pub async fn stop(&mut self) {
        let Some(mut child) = self.child.take() else {
            return;
        };
        if let Ok(Some(_)) = child.try_wait() {
            return;
        }
        #[cfg(unix)]
        {
            if let Some(pid) = child.id() {
                unsafe extern "C" {
                    fn kill(pid: i32, sig: i32) -> i32;
                }
                const SIGTERM: i32 = 15;
                let _ = unsafe { kill(pid as i32, SIGTERM) };
            }
            if tokio::time::timeout(Duration::from_secs(5), child.wait())
                .await
                .is_ok()
            {
                return;
            }
        }
        let _ = child.kill().await;
        let _ = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
    }
}

fn hidden_command(exe: &Path) -> Command {
    let mut cmd = Command::new(exe);
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

async fn download_release(
    executable: &Path,
    target: &OpenListRuntimeTarget,
    cancel: &CancellationToken,
) -> Result<()> {
    let uri = format!(
        "https://github.com/OpenListTeam/OpenList/releases/download/{OPENLIST_VERSION}/{}",
        target.asset_name()
    );
    let target_dir = executable
        .parent()
        .ok_or_else(|| anyhow::anyhow!("OpenList 安装目录无效。"))?;
    tokio::fs::create_dir_all(target_dir).await?;
    let archive = target_dir.join(format!("download{}", target.archive_suffix()));
    let staging = target_dir.join("extract");
    tokio::fs::create_dir_all(&staging).await?;

    let result: Result<()> = async {
        let client = reqwest::Client::builder()
            .user_agent("MyPowerTools-FileTransfer/0.1.0")
            .connect_timeout(Duration::from_secs(30))
            .build()?;
        let mut resp = tokio::select! {
            _ = cancel.cancelled() => bail!("操作已取消。"),
            res = tokio::time::timeout(Duration::from_secs(15 * 60), client.get(&uri).send()) => {
                match res {
                    Ok(Ok(r)) => r.error_for_status()?,
                    Ok(Err(e)) => return Err(e.into()),
                    Err(_) => bail!("下载 OpenList 超时。"),
                }
            }
        };
        let mut out = tokio::fs::File::create(&archive).await?;
        loop {
            let chunk = tokio::select! {
                _ = cancel.cancelled() => bail!("操作已取消。"),
                res = resp.chunk() => res?,
            };
            let Some(bytes) = chunk else {
                break;
            };
            out.write_all(&bytes).await?;
        }
        out.sync_all().await?;
        drop(out);

        let archive_clone = archive.clone();
        let staging_clone = staging.clone();
        let is_zip = target.archive_suffix() == ".zip";
        let exe_name = target.executable_name().to_string();
        let found = tokio::task::spawn_blocking(move || -> Result<PathBuf> {
            if is_zip {
                extract_zip(&archive_clone, &staging_clone)?;
            } else {
                extract_tar_gz(&archive_clone, &staging_clone)?;
            }
            find_single_file(&staging_clone, &exe_name)
        })
        .await??;

        tokio::fs::rename(&found, executable).await?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = tokio::fs::metadata(executable).await?.permissions();
            perms.set_mode(0o700);
            tokio::fs::set_permissions(executable, perms).await?;
        }
        Ok(())
    }
    .await;

    let _ = tokio::fs::remove_file(&archive).await;
    let _ = tokio::fs::remove_dir_all(&staging).await;
    result
}

pub fn extract_zip(archive_path: &Path, dest: &Path) -> Result<()> {
    let file = std::fs::File::open(archive_path)?;
    let mut zip = zip::ZipArchive::new(file)?;
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i)?;
        let Some(rel) = entry.enclosed_name() else {
            bail!("压缩包包含非法路径。");
        };
        let target = dest.join(rel);
        if entry.is_dir() {
            std::fs::create_dir_all(&target)?;
        } else {
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let mut out = std::fs::File::create(&target)?;
            std::io::copy(&mut entry, &mut out)?;
        }
    }
    Ok(())
}

pub fn extract_tar_gz(archive_path: &Path, dest: &Path) -> Result<()> {
    let file = std::fs::File::open(archive_path)?;
    let gz = flate2::read::GzDecoder::new(file);
    let mut archive = tar::Archive::new(gz);
    for entry in archive.entries()? {
        let mut entry = entry?;
        let entry_type = entry.header().entry_type();
        if entry_type.is_symlink() || entry_type.is_hard_link() {
            bail!("归档包包含不受支持的链接条目。");
        }
        let rel = entry.path()?.into_owned();
        if rel.is_absolute()
            || rel
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir | std::path::Component::Prefix(_)))
        {
            bail!("归档包包含非法路径。");
        }
        let target = dest.join(&rel);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        entry.unpack(&target)?;
    }
    Ok(())
}

fn find_single_file(root: &Path, file_name: &str) -> Result<PathBuf> {
    let mut matches = Vec::new();
    collect_files(root, file_name, &mut matches)?;
    if matches.len() != 1 {
        bail!("OpenList 归档中期望恰好 1 个 {file_name}，实际找到 {} 个。", matches.len());
    }
    Ok(matches.pop().unwrap())
}

fn collect_files(dir: &Path, file_name: &str, out: &mut Vec<PathBuf>) -> Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let ft = entry.file_type()?;
        if ft.is_symlink() {
            continue;
        }
        let path = entry.path();
        if ft.is_dir() {
            collect_files(&path, file_name, out)?;
        } else if entry.file_name().to_string_lossy() == file_name {
            out.push(path);
        }
    }
    Ok(())
}
