//! macOS 13+ OTA feed naming, safety isolation from macOS 12 / Windows clients, and validation.
//!
//! Legacy Windows (`channel-<ch>.json`, `channel-<ch>-web.json`) and legacy macOS 12 .NET
//! (`channel-<ch>-osx-arm64.json`, `channel-<ch>-osx-x64.json`) feed names are deliberately
//! untouched. Rust macOS 13+ builds publish under `channel-<ch>-macos13-<arch>.json`.

use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::constants::{
    FEED_KIND, FEED_SCHEMA_VERSION, LEGACY_MACOS12_ARM64_RID, LEGACY_MACOS12_X64_RID,
    LEGACY_WINDOWS_FEED_INFIX, MACOS13_FEED_PREFIX, MANIFEST_KIND, MIN_MACOS_VERSION,
    PRODUCT_NAME, REPOSITORY,
};

/// Supported macOS CPU architectures for macOS 13+ Rust builds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MacArch {
    #[serde(rename = "arm64")]
    Arm64,
    #[serde(rename = "x64")]
    X64,
}

impl MacArch {
    /// Short architecture suffix (`arm64` or `x64`).
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Arm64 => "arm64",
            Self::X64 => "x64",
        }
    }

    /// Feed platform tag isolating macOS 13+ Rust builds from macOS 12 `.NET` clients.
    pub const fn feed_platform(self) -> &'static str {
        match self {
            Self::Arm64 => "macos13-arm64",
            Self::X64 => "macos13-x64",
        }
    }

    /// Legacy .NET runtime identifier (`osx-arm64` / `osx-x64`), never used for Rust feeds.
    pub const fn legacy_rid(self) -> &'static str {
        match self {
            Self::Arm64 => LEGACY_MACOS12_ARM64_RID,
            Self::X64 => LEGACY_MACOS12_X64_RID,
        }
    }

    /// Rust target triple for this architecture.
    pub const fn rust_target(self) -> &'static str {
        match self {
            Self::Arm64 => "aarch64-apple-darwin",
            Self::X64 => "x86_64-apple-darwin",
        }
    }

    /// Parses `arm64`, `aarch64`, `x64`, `x86_64`, or `macos13-*` tokens.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "arm64" | "aarch64" | "macos13-arm64" | "osx-arm64" => Some(Self::Arm64),
            "x64" | "x86_64" | "amd64" | "macos13-x64" | "osx-x64" => Some(Self::X64),
            _ => None,
        }
    }

    /// Full package archive asset name (`MyPowerTools-macos13-<arch>.zip`).
    pub fn full_package_asset(self) -> String {
        format!("{PRODUCT_NAME}-{}.zip", self.feed_platform())
    }

    /// File manifest asset name (`MyPowerTools-macos13-<arch>.manifest.json`).
    pub fn file_manifest_asset(self) -> String {
        format!("{PRODUCT_NAME}-{}.manifest.json", self.feed_platform())
    }

    /// Standalone online installer archive name (`MyPowerTools-Installer-macos13-<arch>.zip`).
    pub fn installer_archive_asset(self) -> String {
        format!(
            "{PRODUCT_NAME}-Installer-{MACOS13_FEED_PREFIX}-{}.zip",
            self.as_str()
        )
    }

    /// Channel feed asset name (`channel-<channel>-macos13-<arch>.json`).
    pub fn channel_feed_asset(self, channel: &str) -> Result<String, FeedValidationError> {
        let normalized = validate_channel_name(channel)?;
        Ok(format!("channel-{normalized}-{}.json", self.feed_platform()))
    }

    /// Detached Ed25519 signature asset name (`channel-<channel>-macos13-<arch>.json.sig`).
    pub fn channel_signature_asset(self, channel: &str) -> Result<String, FeedValidationError> {
        Ok(format!("{}.sig", self.channel_feed_asset(channel)?))
    }

    /// Public key sidecar asset name (`ota-signing-public-key-<channel>-macos13-<arch>.txt`).
    pub fn public_key_asset(self, channel: &str) -> Result<String, FeedValidationError> {
        let normalized = validate_channel_name(channel)?;
        Ok(format!(
            "ota-signing-public-key-{normalized}-{}.txt",
            self.feed_platform()
        ))
    }

    /// Detects host architecture at compile time (`Arm64` on aarch64, `X64` otherwise).
    pub const fn current() -> Self {
        if cfg!(target_arch = "aarch64") {
            Self::Arm64
        } else {
            Self::X64
        }
    }
}

impl fmt::Display for MacArch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Supported OTA channels for macOS 13+ Rust clients.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OtaChannel {
    Stable,
    Nightly,
    Local,
}

impl OtaChannel {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Stable => "stable",
            Self::Nightly => "nightly",
            Self::Local => "local",
        }
    }

    pub fn parse(value: &str) -> Result<Self, FeedValidationError> {
        match value.trim().to_ascii_lowercase().as_str() {
            "stable" => Ok(Self::Stable),
            "nightly" => Ok(Self::Nightly),
            "local" => Ok(Self::Local),
            other => Err(FeedValidationError::InvalidChannel(other.to_owned())),
        }
    }
}

/// Validated full-package entry from a macOS 13+ OTA channel feed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeedPackage {
    pub version: String,
    pub channel: String,
    pub platform: String,
    pub asset: String,
    pub sha256: String,
    pub size: u64,
    pub manifest_asset: String,
    pub manifest_sha256: String,
    pub signed: bool,
    pub min_os_version: Option<String>,
}

/// Validated metadata header of an OTA file manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileManifest {
    pub version: String,
    pub product: String,
    pub file_count: Option<u64>,
    pub total_bytes: Option<u64>,
}

/// Update decision matching the legacy `MacInstallLogic.DecideUpdate` semantics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UpdateDecision {
    pub available: bool,
    pub reason: &'static str,
}

/// Errors produced when validating feed names, schemas, versions, or manifests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FeedValidationError {
    InvalidChannel(String),
    InvalidVersion(String),
    InvalidJson(String),
    UnsupportedSchema,
    ChannelMismatch { expected: String, actual: String },
    AssetMismatch { expected: String, actual: String },
    ManifestAssetMismatch { expected: String, actual: String },
    LegacyFeedCollision(String),
    InvalidPackageMetadata,
    DeltasForbidden,
    UnsupportedMinOsVersion(String),
    ManifestMismatch(String),
}

impl fmt::Display for FeedValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidChannel(ch) => {
                write!(f, "不支持的更新渠道 '{ch}'，只能是 stable、nightly 或 local。")
            }
            Self::InvalidVersion(ver) => write!(f, "版本号格式无效：'{ver}'。"),
            Self::InvalidJson(msg) => write!(f, "更新源不是有效的 JSON：{msg}"),
            Self::UnsupportedSchema => {
                write!(f, "更新源格式不受支持（schemaVersion/kind 不匹配）。")
            }
            Self::ChannelMismatch { expected, actual } => {
                write!(f, "更新源渠道 '{actual}' 与请求的渠道 '{expected}' 不一致。")
            }
            Self::AssetMismatch { expected, actual } => {
                write!(f, "更新源中的安装包与本机 macOS 13+ 架构不符：应为 {expected}，实际为 {actual}。")
            }
            Self::ManifestAssetMismatch { expected, actual } => {
                write!(f, "更新源中的文件清单与本机 macOS 13+ 架构不符：应为 {expected}，实际为 {actual}。")
            }
            Self::LegacyFeedCollision(name) => {
                write!(f, "拒绝使用旧版 macOS 12 或 Windows 更新源名称：{name}")
            }
            Self::InvalidPackageMetadata => {
                write!(f, "更新源中的安装包元数据无效（sha256/size）。")
            }
            Self::DeltasForbidden => {
                write!(f, "macOS 更新源不得包含增量（delta）安装包。")
            }
            Self::UnsupportedMinOsVersion(min_os) => {
                write!(f, "更新源要求的最低 macOS 版本无效或低于 {MIN_MACOS_VERSION}：{min_os}")
            }
            Self::ManifestMismatch(detail) => {
                write!(f, "下载的文件清单校验失败：{detail}")
            }
        }
    }
}

impl std::error::Error for FeedValidationError {}

/// Returns `true` when `value` is a strict `X.Y.Z` ASCII numeric version.
pub fn is_valid_version(value: &str) -> bool {
    let mut parts = value.split('.');
    let (Some(a), Some(b), Some(c), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    [a, b, c]
        .iter()
        .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
}

/// Returns `true` when `value` is a strict 2-part or 3-part macOS OS version (`13.0`, `13.6.1`).
pub fn is_macos_at_least(value: &str, minimum_major: u64) -> bool {
    let parts: Vec<&str> = value.trim().split('.').collect();
    if !(2..=3).contains(&parts.len()) {
        return false;
    }
    if parts
        .iter()
        .any(|p| p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()))
    {
        return false;
    }
    parts[0]
        .parse::<u64>()
        .is_ok_and(|major| major >= minimum_major)
}

/// Returns `true` when `value` is a 64-character hexadecimal SHA-256 digest.
pub fn is_sha256(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Returns `true` when `value` is a 64-character hexadecimal Ed25519 public key.
pub fn is_public_key_hex(value: &str) -> bool {
    is_sha256(value)
}

/// Compares two strict `X.Y.Z` versions numerically.
pub fn compare_version(left: &str, right: &str) -> Result<std::cmp::Ordering, FeedValidationError> {
    if !is_valid_version(left) {
        return Err(FeedValidationError::InvalidVersion(left.to_owned()));
    }
    if !is_valid_version(right) {
        return Err(FeedValidationError::InvalidVersion(right.to_owned()));
    }
    let parse_tuple = |v: &str| -> [u64; 3] {
        let mut iter = v.split('.').map(|p| p.parse::<u64>().unwrap_or(0));
        [
            iter.next().unwrap_or(0),
            iter.next().unwrap_or(0),
            iter.next().unwrap_or(0),
        ]
    };
    Ok(parse_tuple(left).cmp(&parse_tuple(right)))
}

/// Determines whether an update should be offered or applied.
pub fn decide_update(
    installed: bool,
    current_version: &str,
    latest_version: &str,
    force: bool,
) -> Result<UpdateDecision, FeedValidationError> {
    if !installed {
        return Ok(UpdateDecision {
            available: true,
            reason: "not-installed",
        });
    }
    match compare_version(latest_version, current_version)? {
        std::cmp::Ordering::Greater => Ok(UpdateDecision {
            available: true,
            reason: "update-available",
        }),
        _ if force => Ok(UpdateDecision {
            available: true,
            reason: "forced",
        }),
        std::cmp::Ordering::Equal => Ok(UpdateDecision {
            available: false,
            reason: "up-to-date",
        }),
        std::cmp::Ordering::Less => Ok(UpdateDecision {
            available: false,
            reason: "downgrade-blocked",
        }),
    }
}

/// Ensures a macOS 13+ feed asset name does not collide with legacy Windows or macOS 12 feeds.
pub fn assert_separate_macos13_feed_name(asset_name: &str) -> Result<(), FeedValidationError> {
    let lower = asset_name.trim().to_ascii_lowercase();
    let is_legacy = lower == "channel-stable.json"
        || lower == "channel-nightly.json"
        || lower == "channel-local.json"
        || lower.ends_with("-web.json")
        || lower.contains(LEGACY_WINDOWS_FEED_INFIX)
        || lower.contains(LEGACY_MACOS12_ARM64_RID)
        || lower.contains(LEGACY_MACOS12_X64_RID)
        || lower.contains("-macos-arm64")
        || lower.contains("-macos-x64");
    if is_legacy || !lower.contains(MACOS13_FEED_PREFIX) {
        return Err(FeedValidationError::LegacyFeedCollision(
            asset_name.to_owned(),
        ));
    }
    Ok(())
}

/// Validates a macOS 13+ OTA channel feed JSON payload.
pub fn validate_feed_json(
    bytes: &[u8],
    channel: &str,
    arch: MacArch,
) -> Result<FeedPackage, FeedValidationError> {
    let root: Value = serde_json::from_slice(strip_utf8_bom(bytes))
        .map_err(|err| FeedValidationError::InvalidJson(err.to_string()))?;
    let obj = root
        .as_object()
        .ok_or_else(|| FeedValidationError::InvalidJson("root must be an object".to_owned()))?;

    let schema_version = read_u64(obj.get("schemaVersion"));
    let kind = read_str(obj.get("kind"));
    if schema_version != Some(FEED_SCHEMA_VERSION) || kind != FEED_KIND {
        return Err(FeedValidationError::UnsupportedSchema);
    }

    let feed_channel = read_str(obj.get("channel"));
    if feed_channel != channel {
        return Err(FeedValidationError::ChannelMismatch {
            expected: channel.to_owned(),
            actual: feed_channel.to_owned(),
        });
    }

    let version = read_str(obj.get("version"));
    if !is_valid_version(version) {
        return Err(FeedValidationError::InvalidVersion(version.to_owned()));
    }

    let min_os_version = obj
        .get("minOsVersion")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if let Some(ref min_os) = min_os_version
        && !is_macos_at_least(min_os, 13)
    {
        return Err(FeedValidationError::UnsupportedMinOsVersion(min_os.clone()));
    }

    let full = obj
        .get("full")
        .and_then(Value::as_object)
        .ok_or(FeedValidationError::InvalidPackageMetadata)?;

    let expected_asset = arch.full_package_asset();
    let expected_manifest = arch.file_manifest_asset();
    let asset = read_str(full.get("asset"));
    let manifest_asset = read_str(full.get("manifestAsset"));

    if asset != expected_asset {
        if asset.contains(LEGACY_MACOS12_ARM64_RID)
            || asset.contains(LEGACY_MACOS12_X64_RID)
            || asset.contains(LEGACY_WINDOWS_FEED_INFIX)
        {
            return Err(FeedValidationError::LegacyFeedCollision(asset.to_owned()));
        }
        return Err(FeedValidationError::AssetMismatch {
            expected: expected_asset,
            actual: asset.to_owned(),
        });
    }
    if manifest_asset != expected_manifest {
        if manifest_asset.contains(LEGACY_MACOS12_ARM64_RID)
            || manifest_asset.contains(LEGACY_MACOS12_X64_RID)
            || manifest_asset.contains(LEGACY_WINDOWS_FEED_INFIX)
        {
            return Err(FeedValidationError::LegacyFeedCollision(
                manifest_asset.to_owned(),
            ));
        }
        return Err(FeedValidationError::ManifestAssetMismatch {
            expected: expected_manifest,
            actual: manifest_asset.to_owned(),
        });
    }

    let sha256 = read_str(full.get("sha256"));
    let manifest_sha256 = read_str(full.get("manifestSha256"));
    let size = read_u64(full.get("size")).unwrap_or(0);
    if !is_sha256(sha256) || !is_sha256(manifest_sha256) || size == 0 {
        return Err(FeedValidationError::InvalidPackageMetadata);
    }

    match obj.get("deltas") {
        None | Some(Value::Null) => {}
        Some(Value::Array(items)) if items.is_empty() => {}
        Some(_) => return Err(FeedValidationError::DeltasForbidden),
    }

    let signed = obj
        .get("signing")
        .and_then(Value::as_object)
        .and_then(|s| s.get("signed"))
        .and_then(read_bool)
        .unwrap_or(false);

    Ok(FeedPackage {
        version: version.to_owned(),
        channel: channel.to_owned(),
        platform: arch.feed_platform().to_owned(),
        asset: asset.to_owned(),
        sha256: sha256.to_ascii_lowercase(),
        size,
        manifest_asset: manifest_asset.to_owned(),
        manifest_sha256: manifest_sha256.to_ascii_lowercase(),
        signed,
        min_os_version,
    })
}

/// Validates a downloaded OTA file manifest JSON against the expected release version.
pub fn validate_manifest_json(
    bytes: &[u8],
    expected_version: &str,
) -> Result<FileManifest, FeedValidationError> {
    let root: Value = serde_json::from_slice(strip_utf8_bom(bytes))
        .map_err(|err| FeedValidationError::InvalidJson(err.to_string()))?;
    let obj = root
        .as_object()
        .ok_or_else(|| FeedValidationError::ManifestMismatch("root must be an object".to_owned()))?;
    let schema = read_u64(obj.get("schemaVersion"));
    let kind = read_str(obj.get("kind"));
    let product = read_str(obj.get("product"));
    let version = read_str(obj.get("version"));
    if schema != Some(FEED_SCHEMA_VERSION)
        || kind != MANIFEST_KIND
        || product != PRODUCT_NAME
        || version != expected_version
    {
        return Err(FeedValidationError::ManifestMismatch(format!(
            "kind/product/version 不一致：期望 {PRODUCT_NAME} {expected_version}，实际 {product} {version}"
        )));
    }

    Ok(FileManifest {
        version: version.to_owned(),
        product: product.to_owned(),
        file_count: read_u64(obj.get("fileCount")),
        total_bytes: read_u64(obj.get("totalBytes")),
    })
}

/// Removes a leading UTF-8 BOM if present.
pub fn strip_utf8_bom(bytes: &[u8]) -> &[u8] {
    bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes)
}

/// Maps `lipo -archs` output to a `MacArch`. Returns `None` for universal or unreadable output.
pub fn parse_lipo_arch(output: &str) -> Option<MacArch> {
    let mut has_arm = false;
    let mut has_x64 = false;
    for token in output.split_whitespace() {
        match token {
            "arm64" => has_arm = true,
            "x86_64" => has_x64 = true,
            _ => {}
        }
    }
    match (has_arm, has_x64) {
        (true, false) => Some(MacArch::Arm64),
        (false, true) => Some(MacArch::X64),
        _ => None,
    }
}

/// Maps `sysctl -n hw.optional.arm64` exit status and output to a `MacArch`.
pub fn parse_sysctl_arch(exit_code: i32, output: &str) -> MacArch {
    if exit_code == 0 && output.trim() == "1" {
        MacArch::Arm64
    } else {
        MacArch::X64
    }
}

/// Returns the canonical GitHub Releases URL for the macOS 13+ stable feed.
pub fn stable_feed_url(arch: MacArch) -> String {
    let asset = arch
        .channel_feed_asset("stable")
        .expect("stable is a valid channel name");
    format!("https://github.com/{REPOSITORY}/releases/latest/download/{asset}")
}

/// Returns the directory prefix of a feed URL where sibling release assets live.
pub fn feed_base_url(feed_url: &str) -> &str {
    match feed_url.rfind('/') {
        Some(idx) if idx > 0 => &feed_url[..idx],
        _ => feed_url,
    }
}

/// Locates `asset_name` inside a GitHub Releases API JSON array response.
pub fn find_release_asset_url(releases_json: &Value, asset_name: &str) -> Option<String> {
    let releases = releases_json.as_array()?;
    for release in releases {
        let Some(assets) = release.get("assets").and_then(Value::as_array) else {
            continue;
        };
        for asset in assets {
            if read_str(asset.get("name")) == asset_name {
                let url = read_str(asset.get("browser_download_url"));
                if !url.trim().is_empty() {
                    return Some(url.to_owned());
                }
            }
        }
    }
    None
}

/// Computes a clamped integer percentage (0..=100) for download progress.
pub fn percent(received: u64, total: Option<u64>) -> Option<u8> {
    let total = total.filter(|&v| v > 0)?;
    let pct = (u128::from(received).saturating_mul(100)) / u128::from(total);
    Some(pct.min(100) as u8)
}

/// Builds the `ota-state/installed-release.json` payload compatible with the Shell and updater.
pub fn build_installed_release(
    version: &str,
    channel: &str,
    install_dir: &str,
    data_root: &str,
    manifest_sha256: &str,
    arch: MacArch,
    installed_at_rfc3339: &str,
) -> Value {
    json!({
        "schemaVersion": FEED_SCHEMA_VERSION,
        "product": PRODUCT_NAME,
        "version": version,
        "channel": channel,
        "installedAt": installed_at_rfc3339,
        "installDir": install_dir,
        "dataRoot": data_root,
        "repository": format!("https://github.com/{REPOSITORY}"),
        "manifestPath": "installed-files.manifest.json",
        "manifestSha256": manifest_sha256.to_ascii_lowercase(),
        "packageKind": "full",
        "distributionMode": "full",
        "runtimeIdentifier": arch.feed_platform(),
        "runtime": "rust",
        "minOsVersion": MIN_MACOS_VERSION
    })
}

fn validate_channel_name(channel: &str) -> Result<String, FeedValidationError> {
    let trimmed = channel.trim();
    if trimmed.is_empty()
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(FeedValidationError::InvalidChannel(trimmed.to_owned()));
    }
    Ok(trimmed.to_ascii_lowercase())
}

fn read_str(value: Option<&Value>) -> &str {
    value.and_then(Value::as_str).unwrap_or("")
}

fn read_u64(value: Option<&Value>) -> Option<u64> {
    match value {
        Some(Value::Number(num)) => num.as_u64(),
        Some(Value::String(s)) => s.trim().parse::<u64>().ok(),
        _ => None,
    }
}

fn read_bool(value: &Value) -> Option<bool> {
    match value {
        Value::Bool(flag) => Some(*flag),
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "true" => Some(true),
            "false" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_feed(version: &str, arch: MacArch, signed: bool) -> String {
        let sha_a = "a".repeat(64);
        let sha_c = "c".repeat(64);
        format!(
            r#"{{
              "schemaVersion": 1,
              "kind": "mypowertools-ota-channel-feed",
              "product": "MyPowerTools",
              "channel": "stable",
              "version": "{version}",
              "minOsVersion": "13.0",
              "publishedAtUtc": "2026-12-26T00:00:00Z",
              "full": {{
                "asset": "{}",
                "sha256": "{sha_a}",
                "size": 1234,
                "manifestAsset": "{}",
                "manifestSha256": "{sha_c}"
              }},
              "deltas": [],
              "signing": {{
                "algorithm": "ed25519",
                "signed": {signed},
                "publicKeyHex": "",
                "signatureAsset": ""
              }}
            }}"#,
            arch.full_package_asset(),
            arch.file_manifest_asset()
        )
    }

    #[test]
    fn separates_macos13_rust_feeds_from_legacy_macos12_and_windows() {
        assert_eq!(
            MacArch::Arm64.channel_feed_asset("stable").unwrap(),
            "channel-stable-macos13-arm64.json"
        );
        assert_eq!(
            MacArch::X64.channel_feed_asset("nightly").unwrap(),
            "channel-nightly-macos13-x64.json"
        );
        assert_eq!(
            MacArch::Arm64.full_package_asset(),
            "MyPowerTools-macos13-arm64.zip"
        );
        assert_eq!(
            MacArch::X64.installer_archive_asset(),
            "MyPowerTools-Installer-macos13-x64.zip"
        );
        assert_eq!(
            stable_feed_url(MacArch::Arm64),
            "https://github.com/dqtz5vpvj9-create/MyPowerTools/releases/latest/download/channel-stable-macos13-arm64.json"
        );

        assert!(assert_separate_macos13_feed_name("channel-stable-macos13-arm64.json").is_ok());
        assert!(assert_separate_macos13_feed_name("channel-stable.json").is_err());
        assert!(assert_separate_macos13_feed_name("channel-stable-web.json").is_err());
        assert!(assert_separate_macos13_feed_name("channel-stable-osx-arm64.json").is_err());
        assert!(assert_separate_macos13_feed_name("channel-stable-osx-x64.json").is_err());
        assert!(assert_separate_macos13_feed_name("MyPowerTools-Installer-macos-arm64.zip").is_err());
    }

    #[test]
    fn validates_versions_and_update_decisions() {
        assert_eq!(compare_version("1.2.10", "1.2.9").unwrap(), std::cmp::Ordering::Greater);
        assert_eq!(compare_version("0.9.9", "1.0.0").unwrap(), std::cmp::Ordering::Less);
        assert_eq!(compare_version("2.0.0", "2.0.0").unwrap(), std::cmp::Ordering::Equal);
        assert!(compare_version("v1.0.0", "1.0.0").is_err());
        assert!(compare_version("1.0", "1.0.0").is_err());
        assert!(compare_version("1.0.0-beta", "1.0.0").is_err());

        assert_eq!(
            decide_update(false, "0.0.0", "1.0.0", false).unwrap(),
            UpdateDecision { available: true, reason: "not-installed" }
        );
        assert_eq!(
            decide_update(true, "1.0.0", "1.1.0", false).unwrap(),
            UpdateDecision { available: true, reason: "update-available" }
        );
        assert_eq!(
            decide_update(true, "1.1.0", "1.1.0", false).unwrap(),
            UpdateDecision { available: false, reason: "up-to-date" }
        );
        assert_eq!(
            decide_update(true, "1.2.0", "1.1.0", false).unwrap(),
            UpdateDecision { available: false, reason: "downgrade-blocked" }
        );
        assert_eq!(
            decide_update(true, "1.2.0", "1.1.0", true).unwrap(),
            UpdateDecision { available: true, reason: "forced" }
        );
    }

    #[test]
    fn validates_feed_with_bom_and_rejects_deltas_legacy_assets_and_macos12() {
        let json = sample_feed("0.4.0", MacArch::Arm64, true);
        let mut with_bom = vec![0xEF, 0xBB, 0xBF];
        with_bom.extend_from_slice(json.as_bytes());
        let pkg = validate_feed_json(&with_bom, "stable", MacArch::Arm64).unwrap();
        assert_eq!(pkg.version, "0.4.0");
        assert_eq!(pkg.platform, "macos13-arm64");
        assert!(pkg.signed);
        assert_eq!(pkg.min_os_version.as_deref(), Some("13.0"));

        let legacy_asset = json.replace("MyPowerTools-macos13-arm64.zip", "MyPowerTools-osx-arm64.zip");
        assert_eq!(
            validate_feed_json(legacy_asset.as_bytes(), "stable", MacArch::Arm64),
            Err(FeedValidationError::LegacyFeedCollision("MyPowerTools-osx-arm64.zip".into()))
        );

        let with_delta = json.replace("\"deltas\": []", r#""deltas": [{"asset": "x"}]"#);
        assert_eq!(
            validate_feed_json(with_delta.as_bytes(), "stable", MacArch::Arm64),
            Err(FeedValidationError::DeltasForbidden)
        );

        let mac12 = json.replace("\"minOsVersion\": \"13.0\"", "\"minOsVersion\": \"12.0\"");
        assert_eq!(
            validate_feed_json(mac12.as_bytes(), "stable", MacArch::Arm64),
            Err(FeedValidationError::UnsupportedMinOsVersion("12.0".into()))
        );

        let wrong_arch = validate_feed_json(json.as_bytes(), "stable", MacArch::X64);
        assert!(matches!(wrong_arch, Err(FeedValidationError::AssetMismatch { .. })));
    }

    #[test]
    fn parses_manifest_arch_detection_and_github_releases() {
        let manifest = br#"{"schemaVersion":1,"kind":"mypowertools-ota-file-manifest","product":"MyPowerTools","version":"0.4.0","fileCount":12,"totalBytes":4096}"#;
        let parsed = validate_manifest_json(manifest, "0.4.0").unwrap();
        assert_eq!(parsed.file_count, Some(12));
        assert!(validate_manifest_json(manifest, "0.4.1").is_err());

        assert_eq!(parse_lipo_arch("arm64\n"), Some(MacArch::Arm64));
        assert_eq!(parse_lipo_arch("x86_64"), Some(MacArch::X64));
        assert_eq!(parse_lipo_arch("x86_64 arm64"), None);
        assert_eq!(parse_lipo_arch(""), None);
        assert_eq!(parse_sysctl_arch(0, "1\n"), MacArch::Arm64);
        assert_eq!(parse_sysctl_arch(0, "0\n"), MacArch::X64);
        assert_eq!(parse_sysctl_arch(1, ""), MacArch::X64);

        let releases = json!([
            { "assets": [{ "name": "channel-nightly-macos13-x64.json", "browser_download_url": "https://x/a/channel-nightly-macos13-x64.json" }] },
            { "assets": [{ "name": "channel-nightly-macos13-arm64.json", "browser_download_url": "https://x/b/channel-nightly-macos13-arm64.json" }] }
        ]);
        assert_eq!(
            find_release_asset_url(&releases, "channel-nightly-macos13-arm64.json").as_deref(),
            Some("https://x/b/channel-nightly-macos13-arm64.json")
        );
        assert_eq!(feed_base_url("https://x/b/channel-nightly-macos13-arm64.json"), "https://x/b");
        assert_eq!(percent(50, Some(100)), Some(50));
        assert_eq!(percent(150, Some(100)), Some(100));
        assert_eq!(percent(10, None), None);
    }

    #[test]
    fn installed_release_preserves_legacy_schema_and_marks_rust_macos13() {
        let sha = "b".repeat(64);
        let value = build_installed_release(
            "0.4.0",
            "stable",
            "/Users/me/Applications/MyPowerTools.app",
            "/Users/me/Library/Application Support/MyPowerTools",
            &sha,
            MacArch::Arm64,
            "2026-12-26T00:00:00Z",
        );
        assert_eq!(value["schemaVersion"], 1);
        assert_eq!(value["manifestPath"], "installed-files.manifest.json");
        assert_eq!(value["runtimeIdentifier"], "macos13-arm64");
        assert_eq!(value["runtime"], "rust");
        assert_eq!(value["minOsVersion"], "13.0");
    }
}
