//! Protocol, filename, identifier, address, and URL validation rules matching legacy FileTransfer.Core.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::{Component, Path, PathBuf};

use anyhow::{Result, bail};
use url::Url;

pub const TRANSFER_PORT: u16 = 47165;
pub const PARTIAL_PREFIX: &str = ".mpt-";
pub const PARTIAL_SUFFIX: &str = ".part";
pub const TRUSTED_TAIL_HOST: &str = "mpt-relay.tail.lixinrui000.cn";

pub const MAX_TEXT_CHARACTERS: usize = 8192;
pub const MAX_SENDER_NAME_CHARS: usize = 100;
pub const MAX_FILE_NAME_CHARS: usize = 180;
pub const MAX_PAYLOAD_BYTES: i64 = 16i64 << 30;
pub const MAX_RECEIPTS_PER_ITEM: usize = 64;
pub const MAX_ATTACHMENT_PATHS: usize = 1000;
pub const AUTOMATIC_DOWNLOAD_LIMIT: i64 = 15 * 1024 * 1024;

pub const IMAGE_EXTENSIONS: &[&str] = &[
    ".png", ".jpg", ".jpeg", ".gif", ".webp", ".bmp", ".heic", ".heif", ".avif", ".tif", ".tiff",
];

pub const WINDOWS_RESERVED_STEMS: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

pub fn normalize_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(IpAddr::V6(v6)),
        v4 => v4,
    }
}

/// Tailscale CGNAT IPv4 (`100.64.0.0/10`) or ULA IPv6 (`fd7a:115c:a1e0::/48`).
pub fn is_tail_address(raw: IpAddr) -> bool {
    match normalize_ip(raw) {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            o[0] == 100 && (64..=127).contains(&o[1])
        }
        IpAddr::V6(v6) => {
            let o = v6.octets();
            o[0] == 0xFD && o[1] == 0x7A && o[2] == 0x11 && o[3] == 0x5C && o[4] == 0xA1 && o[5] == 0xE0
        }
    }
}

pub fn is_rfc1918(v4: Ipv4Addr) -> bool {
    let o = v4.octets();
    o[0] == 10 || (o[0] == 172 && (16..=31).contains(&o[1])) || (o[0] == 192 && o[1] == 168)
}

pub fn is_loopback(raw: IpAddr) -> bool {
    match normalize_ip(raw) {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => v6.is_loopback(),
    }
}

pub fn is_lan_address(raw: IpAddr) -> bool {
    let ip = normalize_ip(raw);
    match ip {
        IpAddr::V4(v4) => {
            if v4 == Ipv4Addr::UNSPECIFIED || v4 == Ipv4Addr::BROADCAST || v4.is_multicast() {
                return false;
            }
            let o = v4.octets();
            is_rfc1918(v4) || (o[0] == 169 && o[1] == 254)
        }
        IpAddr::V6(v6) => {
            if v6 == Ipv6Addr::UNSPECIFIED || v6.is_multicast() {
                return false;
            }
            let o = v6.octets();
            (o[0] & 0xFE) == 0xFC || (o[0] == 0xFE && (o[1] & 0xC0) == 0x80)
        }
    }
}

pub fn is_private_direct_address(raw: IpAddr) -> bool {
    let ip = normalize_ip(raw);
    is_tail_address(ip) || is_lan_address(ip) || is_loopback(ip)
}

pub fn require_private_direct_address(raw: IpAddr) -> Result<()> {
    if !is_private_direct_address(raw) {
        bail!("直传仅支持局域网或 Tailscale 私网地址，禁止使用公网地址。");
    }
    Ok(())
}

pub fn is_allowed_device_address(raw: IpAddr) -> bool {
    let ip = normalize_ip(raw);
    if is_loopback(ip) || is_tail_address(ip) {
        return true;
    }
    match ip {
        IpAddr::V4(v4) => is_rfc1918(v4),
        IpAddr::V6(v6) => {
            let o = v6.octets();
            (o[0] == 0xFE && (o[1] & 0xC0) == 0x80) || (o[0] & 0xFE) == 0xFC
        }
    }
}

pub fn is_trusted_tail_http(url: &Url) -> bool {
    url.scheme() == "http"
        && url.username().is_empty()
        && url.password().is_none()
        && url
            .host_str()
            .is_some_and(|h| h.eq_ignore_ascii_case(TRUSTED_TAIL_HOST))
        && url.port_or_known_default() == Some(80)
}

pub fn is_url_loopback(url: &Url) -> bool {
    match url.host() {
        Some(url::Host::Ipv4(v4)) => v4.is_loopback(),
        Some(url::Host::Ipv6(v6)) => v6.is_loopback(),
        Some(url::Host::Domain(d)) => d.eq_ignore_ascii_case("localhost"),
        None => false,
    }
}

/// Validates a WebDAV relay URL: no userinfo/query/fragment; HTTPS, trusted Tail HTTP,
/// or HTTP on loopback / Tailscale IP.
pub fn validate_webdav_url(raw: &str) -> Result<Url> {
    let url = Url::parse(raw).map_err(|_| anyhow::anyhow!("WebDAV 地址格式无效。"))?;
    validate_webdav_parsed_url(&url)?;
    Ok(url)
}

pub fn validate_webdav_parsed_url(url: &Url) -> Result<()> {
    if !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        bail!("WebDAV 地址不能包含账号、查询参数或片段。");
    }
    if url.scheme() == "https" {
        return Ok(());
    }
    if is_trusted_tail_http(url) {
        return Ok(());
    }
    if url.scheme() == "http" {
        if let Some(host) = url.host_str() {
            let clean = host.trim_start_matches('[').trim_end_matches(']');
            if let Ok(ip) = clean.parse::<IpAddr>() {
                if is_loopback(ip) || is_tail_address(ip) {
                    return Ok(());
                }
            }
        }
    }
    bail!("OpenList 请使用 HTTPS，或 Tailscale IP 上的 HTTP 地址。");
}

pub fn validate_inbox_base_url(url: &Url) -> Result<()> {
    if url.scheme() == "https" {
        return Ok(());
    }
    if url.scheme() == "http" && (is_url_loopback(url) || is_trusted_tail_http(url)) {
        return Ok(());
    }
    bail!("投递凭据只允许通过 HTTPS 或内置的可信 Tail relay 传输。");
}

pub fn validate_device_id(value: &str) -> Result<String> {
    let len = value.len();
    if !(1..=64).contains(&len)
        || !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        bail!("设备收件箱名称请使用 1–64 位英文字母、数字、短横线或下划线。");
    }
    Ok(value.to_string())
}

pub fn validate_hex_key_64(value: &str, message: &str) -> Result<()> {
    if value.len() != 64 || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("{message}");
    }
    Ok(())
}

pub fn is_lower_hex_32(value: &str) -> bool {
    value.len() == 32
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub fn is_any_hex_32(value: &str) -> bool {
    value.len() == 32 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

pub fn validate_item_id(value: &str) -> Result<String> {
    if !is_any_hex_32(value) {
        bail!("助手条目 id 无效。");
    }
    Ok(value.to_string())
}

pub fn validate_file_name(name: &str) -> Result<String> {
    let char_count = name.chars().count();
    if name.trim().is_empty()
        || char_count > MAX_FILE_NAME_CHARS
        || name == "."
        || name == ".."
        || name
            .chars()
            .any(|c| (c as u32) < 32 || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*'))
        || name.ends_with('.')
        || name.ends_with(' ')
    {
        bail!("文件名含不支持的字符，或超过 180 个字符。");
    }
    let stem = name.split('.').next().unwrap_or("").to_ascii_uppercase();
    if WINDOWS_RESERVED_STEMS.contains(&stem.as_str()) {
        bail!("文件名是 Windows 保留名称。");
    }
    Ok(name.to_string())
}

pub fn validate_sender_name(value: &str) -> Result<String> {
    let count = value.chars().count();
    if !(1..=MAX_SENDER_NAME_CHARS).contains(&count) || value.chars().any(char::is_control) {
        bail!("助手设备名称无效。");
    }
    Ok(value.to_string())
}

pub fn validate_optional_sender_name(value: Option<&str>) -> Result<()> {
    if let Some(name) = value {
        let count = name.chars().count();
        if !(1..=MAX_SENDER_NAME_CHARS).contains(&count) || name.chars().any(|c| (c as u32) < 32) {
            bail!("发送设备名必须是 1–{MAX_SENDER_NAME_CHARS} 个字符且不含控制字符。");
        }
    }
    Ok(())
}

pub fn validate_message_text(value: &str) -> Result<String> {
    if value.trim().is_empty() {
        bail!("要发送的文字不能为空。");
    }
    if value.chars().count() > MAX_TEXT_CHARACTERS {
        bail!("文字不能超过 {MAX_TEXT_CHARACTERS} 个字符。");
    }
    if value
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
    {
        bail!("文字包含不支持的控制字符。");
    }
    Ok(value.to_string())
}

pub fn validate_draft_text(value: &str) -> Result<Option<String>> {
    if value.is_empty() {
        return Ok(None);
    }
    if value.chars().count() > MAX_TEXT_CHARACTERS {
        bail!("草稿不能超过 {MAX_TEXT_CHARACTERS} 个字符。");
    }
    if value
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
    {
        bail!("草稿包含不支持的控制字符。");
    }
    Ok(Some(value.to_string()))
}

pub fn validate_mount_path(mount: &str, path: &str) -> Result<()> {
    let valid_prefix = path == mount
        || path
            .strip_prefix(mount)
            .is_some_and(|rest| rest.starts_with('/'));
    if !valid_prefix
        || path.split('/').any(|seg| seg == "." || seg == "..")
        || path.contains('\\')
        || path.chars().any(char::is_control)
    {
        bail!("目录必须位于此账号中。");
    }
    Ok(())
}

pub fn validate_conversation_key(key: &str) -> Result<String> {
    if key == "history" {
        return Ok(key.to_string());
    }
    if let Some(id) = key.strip_prefix("shared:") {
        return Ok(format!("shared:{}", validate_device_id(id)?));
    }
    if let Some(id) = key.strip_prefix("device:") {
        return Ok(format!("device:{}", validate_device_id(id)?));
    }
    bail!("会话标识无效。");
}

pub fn is_absolute_path(path: &str) -> bool {
    let p = Path::new(path);
    if !p.is_absolute() {
        return false;
    }
    // On Windows reject drive-relative paths like `C:foo` or rooted `\foo`.
    #[cfg(windows)]
    {
        let mut comps = p.components();
        matches!(
            (comps.next(), comps.next()),
            (Some(Component::Prefix(_)), Some(Component::RootDir))
        )
    }
    #[cfg(not(windows))]
    {
        matches!(p.components().next(), Some(Component::RootDir))
    }
}

pub fn partial_path(dir: &Path) -> Result<PathBuf> {
    let id = crate::redact::new_id_hex_32()?;
    Ok(dir.join(format!("{PARTIAL_PREFIX}{id}{PARTIAL_SUFFIX}")))
}

/// Removes `.mpt-*.part` files inside `dir` (non-recursive).
pub fn sweep_partials(dir: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(PARTIAL_PREFIX)
            && name.ends_with(PARTIAL_SUFFIX)
            && std::fs::remove_file(entry.path()).is_ok()
        {
            removed += 1;
        }
    }
    removed
}

/// Removes `.mpt-*.part` files recursively under `dir`.
pub fn sweep_partials_recursive(dir: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            continue;
        }
        if ft.is_dir() {
            removed += sweep_partials_recursive(&path);
        } else {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with(PARTIAL_PREFIX)
                && name.ends_with(PARTIAL_SUFFIX)
                && std::fs::remove_file(&path).is_ok()
            {
                removed += 1;
            }
        }
    }
    removed
}

/// Atomically commits `temporary` into `dir/name`, appending ` (n)` on collision.
pub fn commit_file(temporary: &Path, dir: &Path, name: &str) -> Result<PathBuf> {
    validate_file_name(name)?;
    let (stem, ext) = split_stem_ext(name);
    for n in 0usize.. {
        let candidate_name = if n == 0 {
            name.to_string()
        } else {
            format!("{stem} ({n}){ext}")
        };
        let candidate = dir.join(candidate_name);
        if candidate.exists() {
            continue;
        }
        match std::fs::hard_link(temporary, &candidate) {
            Ok(()) => {
                let _ = std::fs::remove_file(temporary);
                return Ok(candidate);
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => {
                // Fallback when hard_link is unsupported on the filesystem.
                if !candidate.exists() {
                    std::fs::rename(temporary, &candidate)?;
                    return Ok(candidate);
                }
            }
        }
    }
    unreachable!()
}

fn split_stem_ext(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(idx) if idx > 0 => (&name[..idx], &name[idx..]),
        _ => (name, ""),
    }
}

pub fn same_authority(left: &Url, right: &Url) -> bool {
    left.port_or_known_default() == right.port_or_known_default()
        && match (left.host_str(), right.host_str()) {
            (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
            _ => false,
        }
}

pub fn url_authority(url: &Url) -> String {
    let scheme = url.scheme();
    let host = url.host_str().unwrap_or("");
    let port = url.port();
    match port {
        Some(p) => format!("{scheme}://{host}:{p}"),
        None => format!("{scheme}://{host}"),
    }
}

pub fn is_image_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    IMAGE_EXTENSIONS.iter().any(|ext| lower.ends_with(ext))
}

pub fn display_file_name(path: &str) -> String {
    Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(path)
        .to_string()
}

pub fn is_valid_token(token: &str) -> bool {
    (24..=512).contains(&token.len()) && token.bytes().all(|b| (0x21..=0x7e).contains(&b))
}

pub fn parse_batch_paths(args: &serde_json::Value) -> Result<Vec<String>> {
    let raw = args.get("paths").or_else(|| args.get("path"));
    let Some(raw) = raw else {
        return Ok(Vec::new());
    };
    if raw.is_null() {
        return Ok(Vec::new());
    }
    let mut paths = Vec::new();
    match raw {
        serde_json::Value::Array(arr) => {
            for item in arr {
                if item.is_null() {
                    continue;
                }
                let s = item
                    .as_str()
                    .ok_or_else(|| anyhow::anyhow!("路径数组元素必须是字符串。"))?;
                if !s.trim().is_empty() {
                    paths.push(s.to_string());
                }
            }
        }
        serde_json::Value::String(single) => {
            if !single.is_empty() {
                paths.push(single.clone());
            }
        }
        _ => bail!("请选择文件；路径必须是字符串或字符串数组。"),
    }
    if paths.len() > MAX_ATTACHMENT_PATHS {
        bail!("一次最多发送 {MAX_ATTACHMENT_PATHS} 个文件。");
    }
    for path in &paths {
        if !is_absolute_path(path) {
            bail!("请选择文件；路径必须是绝对路径。");
        }
    }
    Ok(paths)
}
