//! OpenSSH discovery and structured stdin upload with hidden console window on Windows.

use crate::redact::redact;
use anyhow::{Result, anyhow};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::time::Instant;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};
use tokio_util::sync::CancellationToken;

pub type BoxFuture<'a, T> = Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;

#[derive(Debug, Clone)]
pub struct SshTransferProfile {
    pub process_started_ms: f64,
    pub stdin_written_ms: f64,
    pub process_exited_ms: f64,
}

pub struct SshUploadRequest<'a> {
    pub ssh_path: &'a Path,
    pub host: &'a str,
    pub remote_directory: &'a str,
    pub remote_path: &'a str,
    pub png_bytes: &'a [u8],
    pub timeout_seconds: i64,
}

pub trait SshTransport: Send + Sync {
    fn find_executable(&self) -> Option<PathBuf>;
    fn upload(
        &self,
        ssh_path: PathBuf,
        host: String,
        remote_directory: String,
        remote_path: String,
        png_bytes: Vec<u8>,
        timeout_seconds: i64,
        profile_start: Instant,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<SshTransferProfile>>;
}

pub struct SystemSshTransport;

impl SshTransport for SystemSshTransport {
    fn find_executable(&self) -> Option<PathBuf> {
        find_openssh_executable()
    }

    fn upload(
        &self,
        ssh_path: PathBuf,
        host: String,
        remote_directory: String,
        remote_path: String,
        png_bytes: Vec<u8>,
        timeout_seconds: i64,
        profile_start: Instant,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<SshTransferProfile>> {
        Box::pin(async move {
            let req = SshUploadRequest {
                ssh_path: &ssh_path,
                host: &host,
                remote_directory: &remote_directory,
                remote_path: &remote_path,
                png_bytes: &png_bytes,
                timeout_seconds,
            };
            upload_png_via_ssh(&req, profile_start, &cancel).await
        })
    }
}

/// Validates that `path` exists as a regular file and is not a symlink/reparse point.
pub fn validate_openssh_path(path: &Path) -> Option<PathBuf> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return None;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return None;
        }
    }
    Some(path.to_path_buf())
}

pub fn find_openssh_executable() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        let system_dir = windows_system_directory()
            .or_else(|| std::env::var_os("SystemRoot").map(|r| PathBuf::from(r).join("System32")))
            .or_else(|| std::env::var_os("WINDIR").map(|r| PathBuf::from(r).join("System32")))?;
        validate_openssh_path(&system_dir.join("OpenSSH").join("ssh.exe"))
    }
    #[cfg(not(windows))]
    {
        validate_openssh_path(Path::new("/usr/bin/ssh"))
    }
}

#[cfg(windows)]
fn windows_system_directory() -> Option<PathBuf> {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetSystemDirectoryW(lp_buffer: *mut u16, u_size: u32) -> u32;
    }
    let mut buf = vec![0u16; 260];
    // SAFETY: valid writable buffer with matching length.
    let len = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32) };
    if len == 0 {
        return None;
    }
    if len as usize >= buf.len() {
        buf.resize(len as usize + 1, 0);
        let len2 = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32) };
        if len2 == 0 || len2 as usize >= buf.len() {
            return None;
        }
        return Some(PathBuf::from(String::from_utf16_lossy(&buf[..len2 as usize])));
    }
    Some(PathBuf::from(String::from_utf16_lossy(&buf[..len as usize])))
}

pub fn build_ssh_args(
    host: &str,
    remote_directory: &str,
    remote_path: &str,
    timeout_seconds: i64,
) -> Vec<String> {
    let connect_timeout = timeout_seconds.clamp(1, 30);
    vec![
        "-T".to_string(),
        "-o".to_string(),
        "BatchMode=yes".to_string(),
        "-o".to_string(),
        format!("ConnectTimeout={connect_timeout}"),
        "-o".to_string(),
        "ClearAllForwardings=yes".to_string(),
        "-o".to_string(),
        "LogLevel=ERROR".to_string(),
        host.to_string(),
        format!("mkdir -p -- {remote_directory} && cat > {remote_path}"),
    ]
}

pub async fn upload_png_via_ssh(
    request: &SshUploadRequest<'_>,
    profile_start: Instant,
    cancel: &CancellationToken,
) -> Result<SshTransferProfile> {
    let mut cmd = Command::new(request.ssh_path);
    cmd.args(build_ssh_args(
        request.host,
        request.remote_directory,
        request.remote_path,
        request.timeout_seconds,
    ))
    .stdin(Stdio::piped())
    .stdout(Stdio::null())
    .stderr(Stdio::piped())
    .kill_on_drop(true);

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.as_std_mut().creation_flags(CREATE_NO_WINDOW);
    }

    let child = cmd
        .spawn()
        .map_err(|e| anyhow!("Could not start ssh: {e}"))?;
    transfer_process(child, request.png_bytes.to_vec(), profile_start, cancel).await
}

/// Transfers `png_bytes` to `child`'s stdin, draining stderr concurrently, and kills the
/// child immediately when `cancel` fires (unblocking Windows anonymous-pipe writes).
pub async fn transfer_process(
    mut child: Child,
    png_bytes: Vec<u8>,
    profile_start: Instant,
    cancel: &CancellationToken,
) -> Result<SshTransferProfile> {
    let process_started_ms = profile_start.elapsed().as_secs_f64() * 1000.0;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| anyhow!("Could not open ssh stdin pipe."))?;
    let mut stderr = child
        .stderr
        .take()
        .ok_or_else(|| anyhow!("Could not open ssh stderr pipe."))?;

    let stderr_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        let _ = stderr.read_to_end(&mut buf).await;
        String::from_utf8_lossy(&buf).into_owned()
    });

    let stdin_task = tokio::spawn(async move {
        let res = stdin.write_all(&png_bytes).await;
        if res.is_ok() {
            let _ = stdin.flush().await;
        }
        drop(stdin);
        let written_ms = profile_start.elapsed().as_secs_f64() * 1000.0;
        (res, written_ms)
    });

    let stderr_abort = stderr_task.abort_handle();
    let stdin_abort = stdin_task.abort_handle();

    let (stdin_res, stdin_written_ms, status) = tokio::select! {
        biased;
        () = cancel.cancelled() => {
            let _ = child.start_kill();
            let _ = child.wait().await;
            stdin_abort.abort();
            stderr_abort.abort();
            return Err(anyhow!("[MPT_COMMAND_CANCELLED] ssh upload cancelled."));
        }
        res = async {
            let (write_res, written_ms) = stdin_task.await
                .map_err(|e| anyhow!("ssh stdin task failed: {e}"))?;
            let status = child.wait().await
                .map_err(|e| anyhow!("Failed waiting for ssh: {e}"))?;
            Ok::<_, anyhow::Error>((write_res, written_ms, status))
        } => {
            match res {
                Ok(v) => v,
                Err(err) => {
                    let _ = child.start_kill();
                    let _ = child.wait().await;
                    stderr_abort.abort();
                    return Err(err);
                }
            }
        }
    };

    let stderr_text = tokio::select! {
        biased;
        () = cancel.cancelled() => {
            stderr_abort.abort();
            return Err(anyhow!("[MPT_COMMAND_CANCELLED] ssh upload cancelled."));
        }
        out = stderr_task => out.unwrap_or_default(),
    };
    let redacted_stderr = redact(stderr_text.trim());

    if !status.success() {
        let code = status.code().unwrap_or(-1);
        return Err(anyhow!("ssh exited with code {code}: {redacted_stderr}"));
    }

    if let Err(err) = stdin_res {
        return Err(anyhow!("Failed writing PNG data to ssh stdin: {err}"));
    }

    let process_exited_ms = profile_start.elapsed().as_secs_f64() * 1000.0;
    Ok(SshTransferProfile {
        process_started_ms,
        stdin_written_ms,
        process_exited_ms,
    })
}
