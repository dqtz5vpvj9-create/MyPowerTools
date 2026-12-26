//! Secret redaction, CSPRNG generation, encoding, timestamps, and atomic file helpers.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use base64::Engine as _;
use chrono::{DateTime, SecondsFormat, Utc};
use tokio::io::AsyncWriteExt;

const CREDENTIAL_WORDS: &[&str] = &[
    "confirmation-token",
    "confirmation_token",
    "confirmationtoken",
    "refresh-token",
    "refresh_token",
    "refreshtoken",
    "peer-token",
    "peer_token",
    "peertoken",
    "api-key",
    "api_key",
    "apikey",
    "access-key",
    "access_key",
    "accesskey",
    "secret-key",
    "secret_key",
    "secretkey",
    "authorization",
    "password",
    "passwd",
    "secret",
    "cookie",
    "token",
];

const LINK_PREFIXES: &[&str] = &["mpt://pair/", "mpt://cloud/", "mpt://assistant/", "mpt://link/", "mpt://inbox/"];

/// Generates `N` cryptographically strong random bytes using OS CSPRNG.
pub fn random_bytes<const N: usize>() -> Result<[u8; N]> {
    let mut buf = [0u8; N];
    fill_random(&mut buf)?;
    Ok(buf)
}

#[cfg(windows)]
fn fill_random(buf: &mut [u8]) -> Result<()> {
    #[link(name = "bcrypt")]
    unsafe extern "C" {
        fn BCryptGenRandom(
            algorithm: *mut std::ffi::c_void,
            buffer: *mut u8,
            count: u32,
            flags: u32,
        ) -> i32;
    }

    const BCRYPT_USE_SYSTEM_PREFERRED_RNG: u32 = 0x0000_0002;
    let len = u32::try_from(buf.len()).context("random buffer length exceeds u32")?;
    let status = unsafe {
        BCryptGenRandom(
            std::ptr::null_mut(),
            buf.as_mut_ptr(),
            len,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    };
    if status != 0 {
        bail!("操作系统随机数生成失败（BCryptGenRandom: 0x{status:08x}）。");
    }
    Ok(())
}

#[cfg(unix)]
fn fill_random(buf: &mut [u8]) -> Result<()> {
    use std::io::Read;
    let mut file = std::fs::File::open("/dev/urandom").context("无法打开 /dev/urandom。")?;
    file.read_exact(buf).context("读取系统随机源失败。")?;
    Ok(())
}

#[cfg(not(any(windows, unix)))]
fn fill_random(_buf: &mut [u8]) -> Result<()> {
    bail!("当前平台缺少安全随机源。")
}

pub fn hex_encode_lower(bytes: &[u8]) -> String {
    const TABLE: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(TABLE[(b >> 4) as usize] as char);
        out.push(TABLE[(b & 0x0f) as usize] as char);
    }
    out
}

pub fn hex_encode_upper(bytes: &[u8]) -> String {
    const TABLE: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(TABLE[(b >> 4) as usize] as char);
        out.push(TABLE[(b & 0x0f) as usize] as char);
    }
    out
}

pub fn new_item_id() -> Result<String> {
    Ok(hex_encode_lower(&random_bytes::<16>()?))
}

pub fn new_hex_key() -> Result<String> {
    Ok(hex_encode_lower(&random_bytes::<32>()?))
}

pub fn new_inbox_id() -> Result<String> {
    Ok(format!("inbox-{}", hex_encode_lower(&random_bytes::<16>()?)))
}

pub fn new_conversation_id() -> Result<String> {
    Ok(format!("self-{}", &hex_encode_lower(&random_bytes::<4>()?)))
}

pub fn new_managed_username() -> Result<String> {
    Ok(format!("mpt-{}", &hex_encode_lower(&random_bytes::<6>()?)))
}

pub fn new_relay_password() -> Result<String> {
    Ok(hex_encode_upper(&random_bytes::<24>()?))
}

pub fn new_id_hex_32() -> Result<String> {
    Ok(hex_encode_lower(&random_bytes::<16>()?))
}

pub fn base64_standard_encode(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

pub fn base64_url_encode_nopad(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

pub fn base64_url_decode(input: &str) -> Result<Vec<u8>> {
    let trimmed = input.trim().trim_end_matches('=');
    let normalized = trimmed.replace('-', "+").replace('_', "/");
    base64::engine::general_purpose::STANDARD_NO_PAD
        .decode(normalized.as_bytes())
        .context("Base64 内容无法解码。")
}

pub fn format_iso_utc(dt: DateTime<Utc>) -> String {
    dt.to_rfc3339_opts(SecondsFormat::Millis, true)
}

pub fn format_rfc3339_o(dt: DateTime<Utc>) -> String {
    dt.to_rfc3339_opts(SecondsFormat::Nanos, true)
}

pub fn parse_iso_timestamp(input: &str) -> Option<DateTime<Utc>> {
    let trimmed = input.trim();
    if trimmed.is_empty() || trimmed.len() > 64 {
        return None;
    }
    DateTime::parse_from_rfc3339(trimmed)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
}

pub fn parse_http_date(input: &str) -> Option<DateTime<Utc>> {
    let trimmed = input.trim();
    if let Some(stripped) = trimmed.strip_suffix(" GMT") {
        let candidate = format!("{stripped} +0000");
        if let Ok(dt) = DateTime::parse_from_rfc2822(&candidate) {
            return Some(dt.with_timezone(&Utc));
        }
    }
    if let Ok(dt) = DateTime::parse_from_rfc2822(trimmed) {
        return Some(dt.with_timezone(&Utc));
    }
    parse_iso_timestamp(trimmed)
}

/// Redacts credentials, tokens, cookies, authorization headers, JSON secret fields,
/// and `mpt://` connection codes from diagnostic/error messages.
pub fn redact_secrets(value: &str) -> String {
    let json_redacted = redact_json_secrets(value);
    let kv_redacted = redact_kv_secrets(&json_redacted);
    redact_connection_links(&kv_redacted)
}

fn ends_with_credential_word(ident: &str) -> bool {
    let lower = ident.to_ascii_lowercase();
    for &word in CREDENTIAL_WORDS {
        if lower.ends_with(word) {
            let prefix_len = lower.len() - word.len();
            if prefix_len == 0 {
                return true;
            }
            let prev = lower.as_bytes()[prefix_len - 1];
            if prev.is_ascii_alphanumeric() || prev == b'_' || prev == b'-' {
                return true;
            }
        }
    }
    false
}

fn redact_json_secrets(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'"' {
            if let Some(key_end) = find_string_end(bytes, i + 1) {
                let key = &input[i + 1..key_end];
                let mut j = key_end + 1;
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j < bytes.len() && bytes[j] == b':' {
                    j += 1;
                    while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                        j += 1;
                    }
                    if j < bytes.len() && bytes[j] == b'"' && ends_with_credential_word(key) {
                        if let Some(val_end) = find_string_end(bytes, j + 1) {
                            out.push_str(&input[i..=j]);
                            out.push_str("****\"");
                            i = val_end + 1;
                            continue;
                        }
                    }
                }
                out.push_str(&input[i..=key_end]);
                i = key_end + 1;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn find_string_end(bytes: &[u8], start: usize) -> Option<usize> {
    let mut i = start;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i += 2;
            continue;
        }
        if bytes[i] == b'"' {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

fn redact_kv_secrets(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        if is_ident_byte(bytes[i]) {
            let start = i;
            while i < bytes.len() && is_ident_byte(bytes[i]) {
                i += 1;
            }
            let ident = &input[start..i];
            if ends_with_credential_word(ident) {
                let mut j = i;
                if j < bytes.len() && bytes[j] == b'"' {
                    j += 1;
                }
                let after_quote = j;
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j < bytes.len() && (bytes[j] == b'=' || bytes[j] == b':') {
                    j += 1;
                    while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                        j += 1;
                    }
                    // Skip optional "bearer " prefix (case-insensitive)
                    let mut val_start = j;
                    if j + 7 <= bytes.len()
                        && input[j..j + 7].eq_ignore_ascii_case("bearer ")
                    {
                        val_start = j + 7;
                    } else if j + 6 <= bytes.len()
                        && input[j..j + 6].eq_ignore_ascii_case("basic ")
                    {
                        val_start = j + 6;
                    }
                    let mut val_end = val_start;
                    while val_end < bytes.len() {
                        let b = bytes[val_end];
                        if b.is_ascii_whitespace()
                            || matches!(b, b';' | b',' | b'&' | b'"' | b'\'' | b'}' | b']')
                        {
                            break;
                        }
                        val_end += 1;
                    }
                    if val_end > val_start {
                        out.push_str(ident);
                        out.push_str(&input[i..after_quote]);
                        out.push_str(&input[after_quote..val_start]);
                        out.push_str("****");
                        i = val_end;
                        continue;
                    }
                }
            }
            out.push_str(ident);
            continue;
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn redact_connection_links(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while !rest.is_empty() {
        let earliest = LINK_PREFIXES
            .iter()
            .filter_map(|prefix| rest.find(prefix).map(|pos| (pos, *prefix)))
            .min_by_key(|(pos, _)| *pos);
        let Some((pos, prefix)) = earliest else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..pos]);
        let after = &rest[pos + prefix.len()..];
        let token_len = after
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || *b == b'-' || *b == b'_')
            .count();
        if token_len > 0 {
            out.push_str("mpt://connection/****");
            rest = &after[token_len..];
        } else {
            out.push_str(prefix);
            rest = after;
        }
    }
    out
}

/// Writes `bytes` atomically using a sibling temporary file, fsync, and rename.
pub async fn write_file_atomic(path: &Path, suffix: &str, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .with_context(|| format!("无法创建目录：{}", parent.display()))?;
    }
    let tmp = PathBuf::from(format!("{}{}", path.display(), suffix));
    let write_res: Result<()> = async {
        let mut file = tokio::fs::File::create(&tmp)
            .await
            .with_context(|| format!("无法创建临时文件：{}", tmp.display()))?;
        file.write_all(bytes)
            .await
            .with_context(|| format!("写入临时文件失败：{}", tmp.display()))?;
        file.sync_all()
            .await
            .with_context(|| format!("刷盘临时文件失败：{}", tmp.display()))?;
        drop(file);
        replace_file_atomic(&tmp, path).await?;
        Ok(())
    }
    .await;
    if write_res.is_err() {
        let _ = tokio::fs::remove_file(&tmp).await;
    }
    write_res
}

async fn replace_file_atomic(from: &Path, to: &Path) -> Result<()> {
    tokio::fs::rename(from, to)
        .await
        .with_context(|| format!("无法原子替换文件：{} -> {}", from.display(), to.display()))
}

/// Percent-encodes UTF-8 bytes outside RFC 3986 unreserved `A-Za-z0-9-_.~`.
pub fn percent_encode_strict(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for &b in value.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push('%');
            const HEX: &[u8; 16] = b"0123456789ABCDEF";
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
    out
}

/// Strict inverse of [`percent_encode_strict`]; rejects malformed escapes, raw non-ASCII, and invalid UTF-8.
pub fn percent_decode_strict(value: &str) -> Result<String> {
    let raw = value.as_bytes();
    let mut bytes = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        let b = raw[i];
        if b == b'%' {
            if i + 2 >= raw.len() {
                bail!("收件箱元信息头不是合法的百分号编码。");
            }
            let hi = from_hex(raw[i + 1]).context("收件箱元信息头不是合法的百分号编码。")?;
            let lo = from_hex(raw[i + 2]).context("收件箱元信息头不是合法的百分号编码。")?;
            bytes.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        if b > 0x7f {
            bail!("收件箱元信息头包含未编码的非 ASCII 字符。");
        }
        bytes.push(b);
        i += 1;
    }
    String::from_utf8(bytes).context("收件箱元信息头不是合法的 UTF-8。")
}

fn from_hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Constant-time byte comparison for tokens and credentials.
pub fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&a, &b) in left.iter().zip(right.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

/// Stable FNV-1a 64-bit hash used only for non-cryptographic namespacing of OS credential targets.
pub fn fnv1a_64_hex(input: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in input.as_bytes() {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// Percent-encodes a single URL path segment safely (matching C# `Uri.EscapeDataString`).
pub fn encode_path_segment(segment: &str) -> String {
    percent_encode_strict(segment)
}
