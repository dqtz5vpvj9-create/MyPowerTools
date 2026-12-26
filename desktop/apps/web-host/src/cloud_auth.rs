//! Protected cloud provider sign-in contract matching `CloudAuthorization.cs`
//! and `CloudLoginWindow.cs`.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering, compiler_fence};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use url::Url;

use crate::error::HostError;

pub const BAIDU_OPENLIST_REQUEST_URL: &str =
    "https://api.oplist.org/baiduyun/requests?server_use=true&driver_txt=baiduyun_go";
pub const QUARK_LOGIN_URL: &str = "https://pan.quark.cn/";
pub const BAIDU_CALLBACK_HOST: &str = "api.oplist.org";
pub const BAIDU_DRIVER_TXT: &str = "baiduyun_go";
pub const BAIDU_HTTP_TIMEOUT: Duration = Duration::from_secs(30);
pub const MAX_OPENLIST_RESPONSE_BYTES: usize = 64 * 1024;

static EPHEMERAL_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Supported cloud storage authorization providers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CloudProvider {
    Quark,
    Baidu,
}

impl CloudProvider {
    pub fn parse(raw: &str) -> Result<Self, HostError> {
        match raw {
            "quark" => Ok(Self::Quark),
            "baidu" => Ok(Self::Baidu),
            _ => Err(HostError::invalid_argument(
                "Cloud login provider must be 'quark' or 'baidu'.",
            )),
        }
    }

    pub const fn id(self) -> &'static str {
        match self {
            Self::Quark => "quark",
            Self::Baidu => "baidu",
        }
    }

    pub const fn expected_credential_kind(self) -> &'static str {
        match self {
            Self::Quark => "cookie",
            Self::Baidu => "refreshToken",
        }
    }

    pub const fn window_title(self) -> &'static str {
        match self {
            Self::Quark => "连接夸克网盘 · MyPowerTools",
            Self::Baidu => "连接百度网盘 · MyPowerTools",
        }
    }

    pub fn initial_cookies(self) -> Vec<CloudCookieSeed> {
        match self {
            Self::Quark => Vec::new(),
            Self::Baidu => vec![
                CloudCookieSeed {
                    name: "server_use".to_owned(),
                    value: "true".to_owned(),
                    domain: BAIDU_CALLBACK_HOST.to_owned(),
                    path: "/".to_owned(),
                    secure: true,
                },
                CloudCookieSeed {
                    name: "driver_txt".to_owned(),
                    value: BAIDU_DRIVER_TXT.to_owned(),
                    domain: BAIDU_CALLBACK_HOST.to_owned(),
                    path: "/".to_owned(),
                    secure: true,
                },
            ],
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloudCookieSeed {
    pub name: String,
    pub value: String,
    pub domain: String,
    pub path: String,
    pub secure: bool,
}

/// In-memory cloud authorization result matching `MptCloudAuthorizationResult`.
///
/// Serializes with PascalCase keys (`ProviderId`, `CredentialKind`, `Credential`) for
/// exact wire compatibility with `MyPowerTools.AvaloniaSdk.MptCloudAuthorizationResult`.
/// `Debug` and `Display` always hide the credential, and `Drop` zeroizes its buffer.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudAuthorizationResult {
    #[serde(rename = "ProviderId")]
    provider_id: String,
    #[serde(rename = "CredentialKind")]
    credential_kind: String,
    #[serde(rename = "Credential")]
    credential: String,
}

impl CloudAuthorizationResult {
    pub fn new(provider: CloudProvider, credential: String) -> Result<Self, HostError> {
        if credential.trim().is_empty() {
            return Err(HostError::cloud_login("Authorization credential is empty."));
        }
        Ok(Self {
            provider_id: provider.id().to_owned(),
            credential_kind: provider.expected_credential_kind().to_owned(),
            credential,
        })
    }

    pub fn provider_id(&self) -> &str {
        &self.provider_id
    }

    pub fn credential_kind(&self) -> &str {
        &self.credential_kind
    }

    pub fn credential(&self) -> &str {
        &self.credential
    }

    /// Validates that a deserialized callback payload matches the expected provider and kind.
    pub fn validate_for(&self, expected: CloudProvider) -> Result<(), HostError> {
        if self.provider_id != expected.id()
            || self.credential_kind != expected.expected_credential_kind()
            || self.credential.trim().is_empty()
        {
            return Err(HostError::cloud_login(
                "Cloud authorization result did not match the requested provider.",
            ));
        }
        Ok(())
    }

    /// Serializes to the single-line stdout JSON expected by parent processes.
    pub fn to_stdout_json(&self) -> Result<String, HostError> {
        serde_json::to_string(self)
            .map_err(|_| HostError::cloud_login("Could not serialize authorization result."))
    }

    /// Formats a cancelled/dismissed login stdout payload (`null`).
    pub const fn cancelled_stdout_line() -> &'static str {
        "null"
    }
}

impl fmt::Debug for CloudAuthorizationResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Cloud authorization: {}, credential hidden",
            self.provider_id
        )
    }
}

impl fmt::Display for CloudAuthorizationResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Cloud authorization: {}, credential hidden",
            self.provider_id
        )
    }
}

impl Drop for CloudAuthorizationResult {
    fn drop(&mut self) {
        zeroize_string(&mut self.credential);
    }
}

fn zeroize_string(secret: &mut String) {
    // SAFETY: We write zero bytes over initialized UTF-8 storage and immediately clear
    // the string length to 0 (valid UTF-8). `compiler_fence` prevents dead-store removal.
    unsafe {
        let bytes = secret.as_bytes_mut();
        for b in bytes {
            std::ptr::write_volatile(b, 0);
        }
    }
    compiler_fence(Ordering::SeqCst);
    secret.clear();
}

/// Extracts the Baidu `refresh_token` from an OpenList callback URL.
///
/// Exact parity with `CloudAuthorizationCallback.BaiduRefreshToken`:
/// - Scheme must be `https`
/// - Host must be exactly `api.oplist.org`
/// - Port must be default (443)
/// - Path must be `/`
/// - No embedded userinfo
/// - Fragment must be percent-decoded strict base64 JSON containing
///   `{"driver_txt":"baiduyun_go","refresh_token":"<non-whitespace>"}`
///
/// Neither URLs nor tokens ever appear in errors because failures return `None`.
pub fn baidu_refresh_token(raw_url: &str) -> Option<String> {
    let url = Url::parse(raw_url).ok()?;
    if url.scheme() != "https" {
        return None;
    }
    if url.host_str()? != BAIDU_CALLBACK_HOST {
        return None;
    }
    if url.port().is_some() {
        return None;
    }
    if url.path() != "/" {
        return None;
    }
    if !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    let fragment = url.fragment()?;
    if fragment.is_empty() {
        return None;
    }
    let unescaped = percent_decode_utf8(fragment)?;
    let decoded = base64_decode_strict(&unescaped)?;
    let payload: Value = serde_json::from_slice(&decoded).ok()?;
    let obj = payload.as_object()?;
    if obj.get("driver_txt").and_then(Value::as_str) != Some(BAIDU_DRIVER_TXT) {
        return None;
    }
    let token = obj.get("refresh_token").and_then(Value::as_str)?;
    if token.trim().is_empty() {
        return None;
    }
    Some(token.to_owned())
}

/// Builds a Quark cookie header string from cookies retrieved for `https://pan.quark.cn`.
///
/// Requires a non-empty `__puus` cookie and rejects header-injection characters.
pub fn extract_quark_cookie(cookies: &[(String, String)]) -> Option<String> {
    let mut has_puus = false;
    let mut parts = Vec::with_capacity(cookies.len());
    for (name, value) in cookies {
        if name.is_empty()
            || name.contains([';', '\r', '\n', '='])
            || value.contains([';', '\r', '\n'])
        {
            return None;
        }
        if name == "__puus" && !value.trim().is_empty() {
            has_puus = true;
        }
        parts.push(format!("{name}={value}"));
    }
    if !has_puus {
        return None;
    }
    Some(parts.join("; "))
}

/// Parses and validates the OpenList Baidu authorization request JSON response
/// and appends `qrcode=1` while preserving existing query parameters.
pub fn parse_baidu_login_url_from_openlist(response_body: &[u8]) -> Result<Url, HostError> {
    if response_body.len() > MAX_OPENLIST_RESPONSE_BYTES {
        return Err(HostError::cloud_login(
            "Provider authorization response exceeded the safety limit.",
        ));
    }
    let data: Value = serde_json::from_slice(response_body)
        .map_err(|_| HostError::cloud_login("Provider authorization response was invalid JSON."))?;
    let raw_login = data
        .get("text")
        .and_then(Value::as_str)
        .ok_or_else(|| HostError::cloud_login("Provider authorization URL was missing."))?;
    validate_and_decorate_baidu_login_url(raw_login)
}

/// Validates a Baidu authorization URL returned by OpenList and attaches `qrcode=1`.
pub fn validate_and_decorate_baidu_login_url(raw_url: &str) -> Result<Url, HostError> {
    let mut url = Url::parse(raw_url)
        .map_err(|_| HostError::cloud_login("Provider authorization URL was invalid."))?;
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
        || !matches!(url.host_str(), Some("openapi.baidu.com" | "passport.baidu.com"))
    {
        return Err(HostError::cloud_login(
            "Provider authorization URL host or scheme is not allowed.",
        ));
    }
    let existing_pairs: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(k, _)| k != "qrcode")
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    {
        let mut pairs = url.query_pairs_mut();
        pairs.clear();
        for (k, v) in existing_pairs {
            pairs.append_pair(&k, &v);
        }
        pairs.append_pair("qrcode", "1");
    }
    Ok(url)
}

/// Navigation action for the isolated cloud login WebView.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CloudNavigationAction {
    Allow,
    Cancel,
    Complete(CloudAuthorizationResult),
    Failed(&'static str),
}

/// Evaluates a navigation attempt inside the protected cloud login window.
///
/// Blocks every non-HTTPS URL and any URL with embedded credentials. For Baidu,
/// intercepts the `https://api.oplist.org/#...` callback and never renders it.
pub fn classify_cloud_navigation(provider: CloudProvider, raw_url: &str) -> CloudNavigationAction {
    let Ok(url) = Url::parse(raw_url) else {
        return CloudNavigationAction::Cancel;
    };
    if url.scheme() != "https" || !url.username().is_empty() || url.password().is_some() {
        return CloudNavigationAction::Cancel;
    }
    if provider == CloudProvider::Baidu
        && url.host_str() == Some(BAIDU_CALLBACK_HOST)
        && url.port().is_none()
        && url.path() == "/"
        && url.fragment().is_some_and(|f| !f.is_empty())
    {
        return match baidu_refresh_token(raw_url) {
            Some(token) => match CloudAuthorizationResult::new(CloudProvider::Baidu, token) {
                Ok(result) => CloudNavigationAction::Complete(result),
                Err(_) => {
                    CloudNavigationAction::Failed("百度授权未完成，请关闭窗口后重试。")
                }
            },
            None => CloudNavigationAction::Failed("百度授权未完成，请关闭窗口后重试。"),
        };
    }
    CloudNavigationAction::Allow
}

/// Parses a single stdout line produced by `--cloud-login <provider>`.
pub fn parse_cloud_login_stdout(
    provider: CloudProvider,
    line: &str,
) -> Result<Option<CloudAuthorizationResult>, HostError> {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed == "null" {
        return Ok(None);
    }
    let result: CloudAuthorizationResult = serde_json::from_str(trimmed)
        .map_err(|_| HostError::cloud_login("Cloud login returned an invalid payload."))?;
    result.validate_for(provider)?;
    Ok(Some(result))
}

/// RAII guard for an isolated, ephemeral login profile directory.
///
/// Removed recursively on drop without relaxing filesystem permissions.
#[derive(Debug)]
pub struct EphemeralProfileGuard {
    path: PathBuf,
    cleanup_enabled: bool,
}

impl EphemeralProfileGuard {
    pub fn create_under(base_dir: &Path) -> Result<Self, HostError> {
        let id = generate_ephemeral_id();
        let path = base_dir.join("CloudLogin").join(id);
        create_private_dir_all(&path)?;
        Ok(Self {
            path,
            cleanup_enabled: true,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Manually attempt cleanup now (e.g. from `BrowserProcessExited`).
    pub fn cleanup_now(&mut self) {
        if !self.cleanup_enabled {
            return;
        }
        if self.path.exists() {
            // Do not weaken filesystem permissions if a handle lingers transiently.
            let _ = fs::remove_dir_all(&self.path);
        }
        if !self.path.exists() {
            self.cleanup_enabled = false;
        }
    }
}

impl Drop for EphemeralProfileGuard {
    fn drop(&mut self) {
        self.cleanup_now();
    }
}

fn generate_ephemeral_id() -> String {
    let seq = EPHEMERAL_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    #[cfg(unix)]
    {
        if let Ok(mut file) = fs::File::open("/dev/urandom") {
            use std::io::Read;
            let mut buf = [0u8; 16];
            if file.read_exact(&mut buf).is_ok() {
                let mut hex = String::with_capacity(32);
                for byte in buf {
                    hex.push_str(&format!("{byte:02x}"));
                }
                return hex;
            }
        }
    }
    format!("{pid:08x}{seq:08x}{nanos:016x}")
}

fn create_private_dir_all(path: &Path) -> Result<(), HostError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)?;
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(path)?;
    }
    Ok(())
}

fn percent_decode_utf8(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = from_hex(bytes[i + 1])?;
            let lo = from_hex(bytes[i + 2])?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn from_hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Strict RFC 4648 base64 decoder (rejects whitespace, invalid alphabet, and bad padding).
pub(crate) fn base64_decode_strict(input: &str) -> Option<Vec<u8>> {
    let bytes = input.as_bytes();
    if bytes.is_empty() || bytes.len() % 4 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
    let mut idx = 0;
    while idx < bytes.len() {
        let a = b64_val(bytes[idx])?;
        let b = b64_val(bytes[idx + 1])?;
        let c_byte = bytes[idx + 2];
        let d_byte = bytes[idx + 3];
        let is_last = idx + 4 == bytes.len();

        match (c_byte, d_byte) {
            (b'=', b'=') => {
                if !is_last || (b & 0x0f) != 0 {
                    return None;
                }
                out.push((a << 2) | (b >> 4));
            }
            (_, b'=') => {
                if !is_last {
                    return None;
                }
                let c = b64_val(c_byte)?;
                if (c & 0x03) != 0 {
                    return None;
                }
                out.push((a << 2) | (b >> 4));
                out.push((b << 4) | (c >> 2));
            }
            (b'=', _) => return None,
            _ => {
                let c = b64_val(c_byte)?;
                let d = b64_val(d_byte)?;
                out.push((a << 2) | (b >> 4));
                out.push((b << 4) | (c >> 2));
                out.push((c << 6) | d);
            }
        }
        idx += 4;
    }
    Some(out)
}

fn b64_val(b: u8) -> Option<u8> {
    match b {
        b'A'..=b'Z' => Some(b - b'A'),
        b'a'..=b'z' => Some(b - b'a' + 26),
        b'0'..=b'9' => Some(b - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}
