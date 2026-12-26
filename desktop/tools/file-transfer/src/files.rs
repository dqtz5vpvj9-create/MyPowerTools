use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::encoding::new_uuid_n;

pub const PORT: u16 = 47165;
pub const PARTIAL_PREFIX: &str = ".mpt-";
pub const PARTIAL_SUFFIX: &str = ".part";
pub const COPY_BUFFER_BYTES: usize = 128 * 1024;
pub const DEFAULT_COPY_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
pub const DIRECT_TRANSFER_IDLE_TIMEOUT: Duration = Duration::from_secs(120);

pub fn unmap_ipv4(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(v6),
        },
        IpAddr::V4(v4) => IpAddr::V4(v4),
    }
}

/// Tailscale CGNAT IPv4 (`100.64.0.0/10`) or Tailscale ULA IPv6 (`fd7a:115c:a1e0::/48`).
pub fn is_tail_address(address: IpAddr) -> bool {
    match unmap_ipv4(address) {
        IpAddr::V4(v4) => {
            let b = v4.octets();
            b[0] == 100 && (64..=127).contains(&b[1])
        }
        IpAddr::V6(v6) => {
            let b = v6.octets();
            b[0] == 0xfd
                && b[1] == 0x7a
                && b[2] == 0x11
                && b[3] == 0x5c
                && b[4] == 0xa1
                && b[5] == 0xe0
        }
    }
}

fn is_rfc1918_v4(v4: Ipv4Addr) -> bool {
    let b = v4.octets();
    b[0] == 10
        || (b[0] == 172 && (16..=31).contains(&b[1]))
        || (b[0] == 192 && b[1] == 168)
}

/// Private LAN address (RFC1918, IPv4 link-local 169.254/16, IPv6 ULA fc00::/7, IPv6 link-local fe80::/10).
/// Excludes public internet, unspecified, loopback, multicast, and broadcast addresses.
pub fn is_lan_address(address: IpAddr) -> bool {
    match unmap_ipv4(address) {
        IpAddr::V4(v4) => {
            if v4.is_unspecified() || v4.is_broadcast() || v4.is_multicast() {
                return false;
            }
            let b = v4.octets();
            is_rfc1918_v4(v4) || (b[0] == 169 && b[1] == 254)
        }
        IpAddr::V6(v6) => {
            if v6.is_unspecified() || v6.is_multicast() {
                return false;
            }
            let b = v6.octets();
            if (b[0] & 0xfe) == 0xfc {
                return true;
            }
            b[0] == 0xfe && (b[1] & 0xc0) == 0x80
        }
    }
}

/// Any address permitted on the direct TCP/UDP transfer path: Tailscale, private LAN, or loopback.
pub fn is_private_direct_address(address: IpAddr) -> bool {
    let ip = unmap_ipv4(address);
    is_tail_address(ip) || is_lan_address(ip) || ip.is_loopback()
}

/// Settings validation policy matching `FileTransferModule.IsAllowedDeviceAddress`.
/// Allows loopback, Tailscale, RFC1918, IPv6 link-local, and IPv6 ULA (excludes 169.254/16).
pub fn is_allowed_device_address(address: IpAddr) -> bool {
    let ip = unmap_ipv4(address);
    if ip.is_loopback() || is_tail_address(ip) {
        return true;
    }
    match ip {
        IpAddr::V4(v4) => is_rfc1918_v4(v4),
        IpAddr::V6(v6) => {
            let b = v6.octets();
            (b[0] == 0xfe && (b[1] & 0xc0) == 0x80) || (b[0] & 0xfe) == 0xfc
        }
    }
}

pub fn require_private_direct_address(ip: IpAddr) -> anyhow::Result<()> {
    if !is_private_direct_address(ip) {
        bail!("直传仅支持局域网或 Tailscale 私网地址，禁止使用公网地址。");
    }
    Ok(())
}

/// Orders usable local direct addresses: Tailscale IPv4, RFC1918 LAN IPv4, then Tailscale IPv6.
pub fn order_local_addresses(addresses: impl IntoIterator<Item = IpAddr>) -> Vec<String> {
    let mut tail_v4 = Vec::new();
    let mut lan_v4 = Vec::new();
    let mut tail_v6 = Vec::new();
    let mut seen = HashSet::new();

    for raw in addresses {
        let ip = unmap_ipv4(raw);
        if ip.is_loopback() {
            continue;
        }
        match ip {
            IpAddr::V4(v4) => {
                if is_tail_address(ip) {
                    let s = v4.to_string();
                    if seen.insert(s.to_ascii_lowercase()) {
                        tail_v4.push(s);
                    }
                } else if is_rfc1918_v4(v4) {
                    let s = v4.to_string();
                    if seen.insert(s.to_ascii_lowercase()) {
                        lan_v4.push(s);
                    }
                }
            }
            IpAddr::V6(v6) if is_tail_address(ip) => {
                let s = v6.to_string();
                if seen.insert(s.to_ascii_lowercase()) {
                    tail_v6.push(s);
                }
            }
            IpAddr::V6(_) => {}
        }
    }

    tail_v4.extend(lan_v4);
    tail_v4.extend(tail_v6);
    tail_v4
}

/// Best-effort local interface address discovery without external crates or spawning daemons.
/// Uses the OS routing table via unconnected UDP sockets to avoid sending any packets.
pub fn enumerate_local_addresses() -> Vec<String> {
    let mut found = Vec::new();
    // Connecting an unconnected UDP socket only queries the kernel routing table; no packets are sent.
    for probe in [
        "100.100.100.100:80",
        "192.168.1.1:80",
        "10.0.0.1:80",
        "172.16.0.1:80",
    ] {
        if let Ok(sock) = std::net::UdpSocket::bind("0.0.0.0:0") {
            if sock.connect(probe).is_ok() {
                if let Ok(local) = sock.local_addr() {
                    found.push(local.ip());
                }
            }
        }
    }
    order_local_addresses(found)
}

/// Validates a single file name matching legacy `TransferFiles.FileName`.
pub fn validate_file_name(name: &str) -> anyhow::Result<String> {
    let char_count = name.chars().count();
    if name.trim().is_empty()
        || char_count > 180
        || name == "."
        || name == ".."
        || name
            .chars()
            .any(|c| (c as u32) < 32 || "<>:\"/\\|?*".contains(c))
        || name.ends_with('.')
        || name.ends_with(' ')
    {
        bail!("文件名含不支持的字符，或超过 180 个字符。");
    }
    let stem = name.split('.').next().unwrap_or("").to_ascii_uppercase();
    let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.as_bytes()[3].is_ascii_digit());
    if reserved {
        bail!("文件名是 Windows 保留名称。");
    }
    Ok(name.to_string())
}

/// Validates a device/conversation id matching legacy `TransferFiles.DeviceId`.
pub fn validate_device_id(name: &str) -> anyhow::Result<String> {
    if name.is_empty()
        || name.len() > 64
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        bail!("设备收件箱名称请使用 1–64 位英文字母、数字、短横线或下划线。");
    }
    Ok(name.to_string())
}

/// Splits a file name like .NET `Path.GetFileNameWithoutExtension` + `Path.GetExtension`.
pub fn split_stem_ext(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(idx) => (&name[..idx], &name[idx..]),
        None => (name, ""),
    }
}

/// Atomically moves `temporary` into `directory` under `name`, adding ` (1)`, ` (2)`, ... before
/// the extension if a file with that name already exists. Never overwrites an existing file.
pub fn commit_file(temporary: &Path, directory: &Path, name: &str) -> anyhow::Result<PathBuf> {
    validate_file_name(name)?;
    std::fs::create_dir_all(directory)
        .with_context(|| format!("failed to create directory {}", directory.display()))?;
    let (stem, ext) = split_stem_ext(name);

    for n in 0usize.. {
        let candidate_name = if n == 0 {
            name.to_string()
        } else {
            format!("{stem} ({n}){ext}")
        };
        let candidate = directory.join(&candidate_name);

        // `hard_link` fails atomically with `AlreadyExists` on both POSIX and Windows NTFS,
        // unlike `rename` which silently overwrites on POSIX.
        match std::fs::hard_link(temporary, &candidate) {
            Ok(()) => {
                let _ = std::fs::remove_file(temporary);
                return Ok(candidate);
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) if err.kind() == std::io::ErrorKind::Unsupported => {
                // Fallback for filesystems that do not support hard links: atomically reserve a
                // placeholder with create_new, then replace our own placeholder via rename.
                match std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&candidate)
                {
                    Ok(marker) => {
                        drop(marker);
                        if let Err(rename_err) = std::fs::rename(temporary, &candidate) {
                            let _ = std::fs::remove_file(&candidate);
                            return Err(rename_err).with_context(|| {
                                format!("failed to commit file to {}", candidate.display())
                            });
                        }
                        return Ok(candidate);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(e) => {
                        return Err(e).with_context(|| {
                            format!("failed to reserve target file {}", candidate.display())
                        });
                    }
                }
            }
            Err(err) => {
                return Err(err).with_context(|| {
                    format!("failed to commit file to {}", candidate.display())
                });
            }
        }
    }
    unreachable!()
}

pub fn partial_path(directory: &Path) -> anyhow::Result<PathBuf> {
    Ok(directory.join(format!("{PARTIAL_PREFIX}{}{PARTIAL_SUFFIX}", new_uuid_n()?)))
}

/// Removes `.mpt-*.part` files directly inside `directory`. Never touches user files.
pub fn sweep_partials(directory: &Path) -> usize {
    if !directory.exists() {
        return 0;
    }
    let mut removed = 0usize;
    let Ok(entries) = std::fs::read_dir(directory) else {
        return 0;
    };
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_file() {
            continue;
        }
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str.starts_with(PARTIAL_PREFIX)
            && name_str.ends_with(PARTIAL_SUFFIX)
            && std::fs::remove_file(entry.path()).is_ok()
        {
            removed += 1;
        }
    }
    removed
}

/// Recursively removes `.mpt-*.part` files beneath `directory`.
pub fn sweep_partials_recursive(directory: &Path) -> usize {
    if !directory.exists() {
        return 0;
    }
    let mut removed = 0usize;
    let mut stack = vec![directory.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_dir() && !ft.is_symlink() {
                stack.push(entry.path());
            } else if ft.is_file() {
                let name = entry.file_name();
                let name_str = name.to_string_lossy();
                if name_str.starts_with(PARTIAL_PREFIX)
                    && name_str.ends_with(PARTIAL_SUFFIX)
                    && std::fs::remove_file(entry.path()).is_ok()
                {
                    removed += 1;
                }
            }
        }
    }
    removed
}

/// Atomically replaces `target` with `contents` via a sibling `.tmp` file.
pub fn write_atomic(target: &Path, contents: &[u8]) -> anyhow::Result<()> {
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create directory {}", parent.display()))?;
    }
    let mut tmp_name = target.file_name().unwrap_or_default().to_os_string();
    tmp_name.push(".tmp");
    let tmp = target.with_file_name(tmp_name);
    write_and_rename_temp(target, &tmp, contents)
}

pub fn write_and_rename_temp(target: &Path, tmp: &Path, contents: &[u8]) -> anyhow::Result<()> {
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create directory {}", parent.display()))?;
    }
    let res = (|| -> anyhow::Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(tmp)
            .with_context(|| format!("failed to create temp file {}", tmp.display()))?;
        std::io::Write::write_all(&mut file, contents)?;
        std::io::Write::flush(&mut file)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(tmp, target).with_context(|| {
            format!(
                "failed to replace {} from {}",
                target.display(),
                tmp.display()
            )
        })?;
        Ok(())
    })();
    if res.is_err() && tmp.is_file() {
        let _ = std::fs::remove_file(tmp);
    }
    res
}

/// Stream-copies exactly `size` bytes with a renewable inactivity timeout.
/// Progress callback is throttled to ~4 Hz (250ms), always emitting the final tick.
pub async fn copy_exact_with_idle<R, W, F>(
    reader: &mut R,
    writer: &mut W,
    size: u64,
    idle_timeout: Duration,
    mut on_progress: F,
) -> anyhow::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
    F: FnMut(u64, u64),
{
    let mut buf = vec![0u8; COPY_BUFFER_BYTES];
    let mut done = 0u64;
    let mut last_update = Instant::now();

    while done < size {
        let to_read = ((size - done) as usize).min(buf.len());
        let read = tokio::time::timeout(idle_timeout, reader.read(&mut buf[..to_read]))
            .await
            .map_err(|_| anyhow::anyhow!("传输长时间没有进展，请检查网络连接。"))?
            .context("读取传输数据失败。")?;
        if read == 0 {
            bail!("传输中断，文件尚未接收完整。");
        }
        tokio::time::timeout(idle_timeout, writer.write_all(&buf[..read]))
            .await
            .map_err(|_| anyhow::anyhow!("传输长时间没有进展，请检查网络连接。"))?
            .context("写入传输数据失败。")?;
        done += read as u64;
        if last_update.elapsed() >= Duration::from_millis(250) {
            on_progress(done, size);
            last_update = Instant::now();
        }
    }
    on_progress(done, size);
    Ok(())
}

/// Returns true if `path` is a symlink (Unix/Windows) or a Windows reparse point.
pub fn is_reparse_or_symlink(path: &Path) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return true;
        }
    }
    false
}
