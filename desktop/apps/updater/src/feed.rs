use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{Result, UpdaterError};
use crate::hash::{constant_time_eq_ascii_ignore_case, is_sha256_hex};
use crate::layout::{
    DistributionMode, PRODUCT_NAME, file_manifest_asset, full_package_asset,
    supports_delta_packages, validate_channel,
};
use crate::path_guard::{normalize_relative_path, resolve_inside_root, validate_asset_filename};
use crate::signature::strip_utf8_bom;
use crate::version::OtaVersion;

pub const FEED_KIND: &str = "mypowertools-ota-channel-feed";
pub const FILE_MANIFEST_KIND: &str = "mypowertools-ota-file-manifest";
pub const DELTA_PLAN_KIND: &str = "mypowertools-ota-delta-plan";
pub const PACKAGE_FEED_KIND: &str = "mypowertools-ota-package-feed";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChannelFeed {
    pub schema_version: u32,
    pub kind: String,
    #[serde(default)]
    pub product: String,
    pub channel: String,
    pub version: String,
    #[serde(default)]
    pub published_at_utc: String,
    pub full: FullAsset,
    #[serde(default)]
    pub deltas: Vec<DeltaAsset>,
    #[serde(default)]
    pub signing: SigningInfo,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FullAsset {
    pub asset: String,
    pub sha256: String,
    pub size: u64,
    pub manifest_asset: String,
    pub manifest_sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeltaAsset {
    pub from_version: String,
    pub from_manifest_sha256: String,
    pub asset: String,
    pub sha256: String,
    pub size: u64,
    #[serde(default)]
    pub source_manifest_sha256: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SigningInfo {
    #[serde(default)]
    pub algorithm: String,
    #[serde(default)]
    pub signed: bool,
    #[serde(default)]
    pub public_key_hex: String,
    #[serde(default)]
    pub signature_asset: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileManifest {
    pub schema_version: u32,
    pub kind: String,
    pub product: String,
    pub version: String,
    #[serde(default)]
    pub generated_at_utc: String,
    #[serde(default)]
    pub file_count: usize,
    #[serde(default)]
    pub total_bytes: u64,
    pub files: Vec<FileManifestEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileManifestEntry {
    pub path: String,
    pub length: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeltaPlan {
    pub schema_version: u32,
    pub kind: String,
    pub product: String,
    pub source_version: String,
    pub target_version: String,
    #[serde(default)]
    pub created_at_utc: String,
    pub source_manifest_sha256: String,
    pub target_manifest_sha256: String,
    #[serde(default)]
    pub unchanged_count: usize,
    #[serde(default)]
    pub copy_count: usize,
    #[serde(default)]
    pub delete_count: usize,
    #[serde(default)]
    pub changed_bytes: u64,
    #[serde(default)]
    pub copy: Vec<DeltaCopyEntry>,
    #[serde(default)]
    pub delete: Vec<DeltaDeleteEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeltaCopyEntry {
    #[serde(default)]
    pub operation: String,
    pub path: String,
    pub length: u64,
    pub sha256: String,
    #[serde(default)]
    pub target_length: Option<u64>,
    #[serde(default)]
    pub target_sha256: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeltaDeleteEntry {
    pub path: String,
    pub target_length: u64,
    pub target_sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstalledRelease {
    pub schema_version: u32,
    pub product: String,
    pub version: String,
    pub channel: String,
    pub installed_at: String,
    pub install_dir: String,
    pub data_root: String,
    #[serde(default)]
    pub repository: String,
    pub manifest_path: String,
    pub manifest_sha256: String,
    pub package_kind: String,
    pub distribution_mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_identifier: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SelectedPackageSummary {
    pub kind: String,
    pub asset: String,
    pub sha256: String,
    pub size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest_asset: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest_sha256: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LastCheckReport {
    pub checked_at_utc: String,
    pub channel: String,
    pub platform: String,
    pub mode: String,
    pub installed: bool,
    pub current_version: String,
    pub latest_version: String,
    pub available: bool,
    pub reason: String,
    pub signed: bool,
    pub package: Option<SelectedPackageSummary>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HealthCheckEntry {
    pub path: String,
    pub ok: bool,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HealthCheckReport {
    pub checked_at_utc: String,
    pub expected_version: String,
    pub ok: bool,
    pub failed_count: usize,
    pub checks: Vec<HealthCheckEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LastUpdateReport {
    pub success: bool,
    pub channel: String,
    pub platform: String,
    pub from_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub up_to_date: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fresh_install: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub legacy_backup_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rolled_back: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_retained: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health: Option<HealthCheckReport>,
    pub completed_at_utc: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SelectedPackage {
    Delta(DeltaAsset),
    Full(FullAsset),
}

impl SelectedPackage {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Delta(_) => "delta",
            Self::Full(_) => "full",
        }
    }

    pub fn asset(&self) -> &str {
        match self {
            Self::Delta(d) => &d.asset,
            Self::Full(f) => &f.asset,
        }
    }

    pub fn sha256(&self) -> &str {
        match self {
            Self::Delta(d) => &d.sha256,
            Self::Full(f) => &f.sha256,
        }
    }

    pub fn size(&self) -> u64 {
        match self {
            Self::Delta(d) => d.size,
            Self::Full(f) => f.size,
        }
    }
}

/// Parses and strictly validates a channel feed JSON document against the
/// requested `channel`, `runtime_identifier`, and `mode`.
pub fn parse_and_validate_channel_feed(
    bytes: &[u8],
    channel: &str,
    runtime_identifier: &str,
    mode: DistributionMode,
) -> Result<ChannelFeed> {
    let expected_channel = validate_channel(channel)?;
    let expected_full = full_package_asset(runtime_identifier, mode)?;
    let expected_manifest = file_manifest_asset(runtime_identifier, mode)?;
    let deltas_allowed = supports_delta_packages(runtime_identifier)?;

    let text = std::str::from_utf8(strip_utf8_bom(bytes))
        .map_err(|err| UpdaterError::InvalidFeed(format!("feed is not valid UTF-8: {err}")))?;
    let raw: Value = serde_json::from_str(text)
        .map_err(|err| UpdaterError::InvalidFeed(format!("feed is not valid JSON: {err}")))?;
    let obj = raw
        .as_object()
        .ok_or_else(|| UpdaterError::InvalidFeed("feed root must be a JSON object".to_owned()))?;

    let schema_version = obj
        .get("schemaVersion")
        .and_then(Value::as_u64)
        .ok_or_else(|| UpdaterError::InvalidFeed("missing integer schemaVersion".to_owned()))?;
    if schema_version != 1 {
        return Err(UpdaterError::InvalidFeed(format!(
            "unsupported schemaVersion {schema_version}"
        )));
    }

    let kind = obj
        .get("kind")
        .and_then(Value::as_str)
        .ok_or_else(|| UpdaterError::InvalidFeed("missing string kind".to_owned()))?;
    if kind != FEED_KIND {
        return Err(UpdaterError::InvalidFeed(format!(
            "unsupported feed kind '{kind}', expected '{FEED_KIND}'"
        )));
    }

    let feed_channel = obj
        .get("channel")
        .and_then(Value::as_str)
        .ok_or_else(|| UpdaterError::InvalidFeed("missing string channel".to_owned()))?;
    if feed_channel != expected_channel {
        return Err(UpdaterError::InvalidFeed(format!(
            "feed channel '{feed_channel}' does not match requested channel '{expected_channel}'"
        )));
    }

    let product = obj
        .get("product")
        .and_then(Value::as_str)
        .unwrap_or(PRODUCT_NAME);
    if !product.is_empty() && !product.eq_ignore_ascii_case(PRODUCT_NAME) {
        return Err(UpdaterError::InvalidFeed(format!(
            "unexpected product '{product}', expected '{PRODUCT_NAME}'"
        )));
    }

    let version = obj
        .get("version")
        .and_then(Value::as_str)
        .ok_or_else(|| UpdaterError::InvalidFeed("missing string version".to_owned()))?;
    let _parsed_version: OtaVersion = version.parse()?;

    let full_obj = obj
        .get("full")
        .and_then(Value::as_object)
        .ok_or_else(|| UpdaterError::InvalidFeed("missing 'full' package object".to_owned()))?;
    let asset = read_required_str(full_obj, "full.asset", "asset")?;
    let manifest_asset = read_required_str(full_obj, "full.manifestAsset", "manifestAsset")?;
    let sha256 = read_required_str(full_obj, "full.sha256", "sha256")?;
    let manifest_sha256 = read_required_str(full_obj, "full.manifestSha256", "manifestSha256")?;
    let size = full_obj
        .get("size")
        .and_then(Value::as_u64)
        .ok_or_else(|| UpdaterError::InvalidFeed("missing integer full.size".to_owned()))?;

    validate_asset_filename(asset)?;
    validate_asset_filename(manifest_asset)?;
    if asset != expected_full {
        return Err(UpdaterError::InvalidFeed(format!(
            "full asset '{asset}' does not match expected '{expected_full}' for {runtime_identifier}"
        )));
    }
    if manifest_asset != expected_manifest {
        return Err(UpdaterError::InvalidFeed(format!(
            "manifest asset '{manifest_asset}' does not match expected '{expected_manifest}' for {runtime_identifier}"
        )));
    }
    if !is_sha256_hex(sha256) || !is_sha256_hex(manifest_sha256) || size == 0 {
        return Err(UpdaterError::InvalidFeed(
            "full package metadata has invalid sha256 or zero size".to_owned(),
        ));
    }

    let mut deltas = Vec::new();
    match obj.get("deltas") {
        None | Some(Value::Null) => {}
        Some(Value::Array(items)) => {
            if !deltas_allowed && !items.is_empty() {
                return Err(UpdaterError::InvalidFeed(format!(
                    "delta packages are not allowed for {runtime_identifier}"
                )));
            }
            for item in items {
                let d: DeltaAsset = serde_json::from_value(item.clone()).map_err(|err| {
                    UpdaterError::InvalidFeed(format!("invalid delta entry: {err}"))
                })?;
                let _: OtaVersion = d.from_version.parse()?;
                validate_asset_filename(&d.asset)?;
                if !is_sha256_hex(&d.sha256)
                    || !is_sha256_hex(&d.from_manifest_sha256)
                    || d.size == 0
                {
                    return Err(UpdaterError::InvalidFeed(format!(
                        "delta entry '{}' has invalid hash or zero size",
                        d.asset
                    )));
                }
                if !d.source_manifest_sha256.is_empty()
                    && !is_sha256_hex(&d.source_manifest_sha256)
                {
                    return Err(UpdaterError::InvalidFeed(format!(
                        "delta entry '{}' has invalid sourceManifestSha256",
                        d.asset
                    )));
                }
                deltas.push(DeltaAsset {
                    from_version: d.from_version,
                    from_manifest_sha256: d.from_manifest_sha256.to_ascii_lowercase(),
                    asset: d.asset,
                    sha256: d.sha256.to_ascii_lowercase(),
                    size: d.size,
                    source_manifest_sha256: d.source_manifest_sha256.to_ascii_lowercase(),
                });
            }
        }
        Some(_) => {
            return Err(UpdaterError::InvalidFeed(
                "feed 'deltas' field must be an array or null".to_owned(),
            ));
        }
    }

    let signing = match obj.get("signing") {
        None | Some(Value::Null) => SigningInfo::default(),
        Some(val) => serde_json::from_value::<SigningInfo>(val.clone())
            .map_err(|err| UpdaterError::InvalidFeed(format!("invalid signing object: {err}")))?,
    };
    if signing.signed
        && !signing.algorithm.is_empty()
        && !signing.algorithm.eq_ignore_ascii_case("ed25519")
    {
        return Err(UpdaterError::InvalidFeed(format!(
            "unsupported signing algorithm '{}', expected 'ed25519'",
            signing.algorithm
        )));
    }

    Ok(ChannelFeed {
        schema_version: 1,
        kind: FEED_KIND.to_owned(),
        product: product.to_owned(),
        channel: feed_channel.to_owned(),
        version: version.to_owned(),
        published_at_utc: obj
            .get("publishedAtUtc")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        full: FullAsset {
            asset: asset.to_owned(),
            sha256: sha256.to_ascii_lowercase(),
            size,
            manifest_asset: manifest_asset.to_owned(),
            manifest_sha256: manifest_sha256.to_ascii_lowercase(),
        },
        deltas,
        signing,
    })
}

fn read_required_str<'a>(
    obj: &'a serde_json::Map<String, Value>,
    label: &str,
    key: &str,
) -> Result<&'a str> {
    obj.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| UpdaterError::InvalidFeed(format!("missing string {label}")))
}

/// Validates a downloaded or generated OTA file manifest.
pub fn parse_and_validate_file_manifest(
    bytes: &[u8],
    expected_version: Option<&str>,
) -> Result<FileManifest> {
    let text = std::str::from_utf8(strip_utf8_bom(bytes)).map_err(|err| {
        UpdaterError::InvalidManifest(format!("manifest is not valid UTF-8: {err}"))
    })?;
    let manifest: FileManifest = serde_json::from_str(text).map_err(|err| {
        UpdaterError::InvalidManifest(format!("manifest is not valid JSON: {err}"))
    })?;
    validate_file_manifest(&manifest, expected_version)?;
    Ok(manifest)
}

pub fn validate_file_manifest(
    manifest: &FileManifest,
    expected_version: Option<&str>,
) -> Result<()> {
    if manifest.schema_version != 1 {
        return Err(UpdaterError::InvalidManifest(format!(
            "unsupported schemaVersion {}",
            manifest.schema_version
        )));
    }
    if manifest.kind != FILE_MANIFEST_KIND {
        return Err(UpdaterError::InvalidManifest(format!(
            "unsupported manifest kind '{}'",
            manifest.kind
        )));
    }
    if manifest.product != PRODUCT_NAME {
        return Err(UpdaterError::InvalidManifest(format!(
            "manifest product '{}' does not match '{PRODUCT_NAME}'",
            manifest.product
        )));
    }
    if let Some(expected) = expected_version
        && manifest.version != expected
    {
        return Err(UpdaterError::InvalidManifest(format!(
            "manifest version '{}' does not match expected '{expected}'",
            manifest.version
        )));
    }

    let mut seen = BTreeSet::new();
    for entry in &manifest.files {
        let safe = normalize_relative_path(&entry.path)?;
        if !seen.insert(safe.to_ascii_lowercase()) {
            return Err(UpdaterError::InvalidManifest(format!(
                "manifest contains duplicate path '{safe}'"
            )));
        }
        if !is_sha256_hex(&entry.sha256) {
            return Err(UpdaterError::InvalidManifest(format!(
                "manifest entry '{safe}' has invalid sha256"
            )));
        }
    }

    Ok(())
}

/// Selects a delta package when supported and matching the installed manifest hash
/// (preferring exact `(fromVersion, fromManifestSha256)` match), otherwise full.
pub fn select_package(
    feed: &ChannelFeed,
    installed_manifest_sha256: Option<&str>,
    current_version: &str,
    runtime_identifier: &str,
) -> Result<SelectedPackage> {
    if supports_delta_packages(runtime_identifier)?
        && let Some(installed_sha) = installed_manifest_sha256.filter(|s| is_sha256_hex(s))
    {
        if let Some(exact) = feed.deltas.iter().find(|d| {
            d.from_version == current_version
                && constant_time_eq_ascii_ignore_case(&d.from_manifest_sha256, installed_sha)
        }) {
            return Ok(SelectedPackage::Delta(exact.clone()));
        }
        if let Some(by_hash) = feed
            .deltas
            .iter()
            .find(|d| constant_time_eq_ascii_ignore_case(&d.from_manifest_sha256, installed_sha))
        {
            return Ok(SelectedPackage::Delta(by_hash.clone()));
        }
    }

    Ok(SelectedPackage::Full(feed.full.clone()))
}

/// Finds the download URL of `asset_name` in a GitHub releases API JSON array.
pub fn find_release_asset_url(releases_json: &Value, asset_name: &str) -> Option<String> {
    let releases = releases_json.as_array()?;
    for release in releases {
        let Some(assets) = release.get("assets").and_then(Value::as_array) else {
            continue;
        };
        for asset in assets {
            if asset.get("name").and_then(Value::as_str) == Some(asset_name)
                && let Some(url) = asset
                    .get("browser_download_url")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
            {
                return Some(url.to_owned());
            }
        }
    }
    None
}

/// Returns the parent URL prefix of a feed URL where release assets reside.
pub fn feed_base_url(feed_url: &str) -> &str {
    match feed_url.rfind('/') {
        Some(idx) if idx > 0 => &feed_url[..idx],
        _ => feed_url,
    }
}

/// Parsed feed source location.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FeedSource {
    LocalFile(PathBuf),
    RemoteHttp(String),
}

/// Parses a feed path or URL. Rejects unsupported schemes such as `ftp://`.
pub fn parse_feed_source(raw: &str) -> Result<FeedSource> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(UpdaterError::UnsupportedSource(
            "feed source must not be empty".to_owned(),
        ));
    }

    if let Some(rest) = trimmed
        .strip_prefix("file:///")
        .or_else(|| trimmed.strip_prefix("FILE:///"))
    {
        let decoded = percent_decode_utf8(rest)?;
        let path = if cfg!(windows) {
            PathBuf::from(decoded.replace('/', "\\"))
        } else {
            PathBuf::from(format!("/{decoded}"))
        };
        return Ok(FeedSource::LocalFile(path));
    }

    if let Some(pos) = trimmed.find("://") {
        let scheme = &trimmed[..pos];
        if scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https") {
            return Ok(FeedSource::RemoteHttp(trimmed.to_owned()));
        }
        return Err(UpdaterError::UnsupportedSource(format!(
            "unsupported feed URL scheme '{scheme}'; expected HTTP(S), file://, or local path"
        )));
    }

    let path = PathBuf::from(trimmed);
    Ok(FeedSource::LocalFile(path))
}

fn percent_decode_utf8(input: &str) -> Result<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err(UpdaterError::UnsupportedSource(format!(
                    "truncated percent-encoding in file URI '{input}'"
                )));
            }
            let hex_pair = std::str::from_utf8(&bytes[i + 1..i + 3]).map_err(|_| {
                UpdaterError::UnsupportedSource(format!("invalid percent-encoding in '{input}'"))
            })?;
            let val = u8::from_str_radix(hex_pair, 16).map_err(|_| {
                UpdaterError::UnsupportedSource(format!("invalid percent-encoding in '{input}'"))
            })?;
            out.push(val);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| {
        UpdaterError::UnsupportedSource(format!("file URI '{input}' is not valid UTF-8"))
    })
}

/// Fetched feed payload along with its optional detached signature and asset base.
#[derive(Debug, Clone)]
pub struct FetchedFeed {
    pub bytes: Vec<u8>,
    pub signature_b64: Option<String>,
    pub asset_base: FeedAssetBase,
}

#[derive(Debug, Clone)]
pub enum FeedAssetBase {
    LocalDir(PathBuf),
    RemoteUrl(String),
}

/// Abstraction over reading feeds and release assets so core update logic stays
/// completely decoupled from live network access.
pub trait FeedTransport {
    fn fetch_feed(&self, source: &FeedSource) -> Result<FetchedFeed>;
    fn fetch_asset(&self, base: &FeedAssetBase, asset_name: &str, dest: &Path) -> Result<()>;
}

/// Offline-only transport that serves local files / `file://` URIs and refuses
/// live HTTP(S) network downloads explicitly.
#[derive(Debug, Default)]
pub struct LocalOnlyTransport;

impl FeedTransport for LocalOnlyTransport {
    fn fetch_feed(&self, source: &FeedSource) -> Result<FetchedFeed> {
        match source {
            FeedSource::RemoteHttp(url) => Err(UpdaterError::NetworkDisabled(url.clone())),
            FeedSource::LocalFile(path) => {
                if !path.is_file() {
                    return Err(UpdaterError::NotFound(path.clone()));
                }
                let bytes = std::fs::read(path)?;
                let mut sig_os = path.as_os_str().to_os_string();
                sig_os.push(".sig");
                let sig_path = PathBuf::from(sig_os);
                let signature_b64 = if sig_path.is_file() {
                    Some(std::fs::read_to_string(&sig_path)?.trim().to_owned())
                } else {
                    None
                };
                let parent = path
                    .parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| PathBuf::from("."));
                Ok(FetchedFeed {
                    bytes,
                    signature_b64,
                    asset_base: FeedAssetBase::LocalDir(parent),
                })
            }
        }
    }

    fn fetch_asset(&self, base: &FeedAssetBase, asset_name: &str, dest: &Path) -> Result<()> {
        let safe_name = validate_asset_filename(asset_name)?;
        match base {
            FeedAssetBase::RemoteUrl(url) => Err(UpdaterError::NetworkDisabled(format!(
                "{}/{safe_name}",
                url.trim_end_matches('/')
            ))),
            FeedAssetBase::LocalDir(dir) => {
                let src = resolve_inside_root(dir, &safe_name)?;
                if !src.is_file() {
                    return Err(UpdaterError::NotFound(src));
                }
                if let Some(parent) = dest.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                let partial = dest.with_extension("partial");
                if let Err(err) = std::fs::copy(&src, &partial) {
                    let _ = std::fs::remove_file(&partial);
                    return Err(UpdaterError::Io(err));
                }
                if dest.exists() {
                    let _ = std::fs::remove_file(dest);
                }
                std::fs::rename(&partial, dest)?;
                Ok(())
            }
        }
    }
}
