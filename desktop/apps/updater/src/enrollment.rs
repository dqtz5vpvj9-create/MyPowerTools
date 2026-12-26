use std::fs;
use std::path::{Component, Path, Prefix};

use crate::consent::CloseTarget;
use crate::engine::{CheckOutcome, UpdateOptions, has_dev_overlay_marker};
use crate::feed::{FEED_KIND, FeedAssetBase, SelectedPackage};
use crate::hash::{constant_time_eq_ascii_ignore_case, is_public_key_hex};
use crate::layout::{DistributionMode, PRODUCT_NAME, full_package_asset, validate_channel};
use crate::path_guard::{is_filesystem_root, lexical_normalize};
use crate::signature::EMBEDDED_PUBLIC_KEY_HEX;
use crate::transaction::ExistingInstall;
use crate::version::OtaVersion;

const DEFAULT_CHANNEL: &str = "stable";
const WINDOWS_RUNTIME_IDS: &[&str] = &["win-x64", "win-arm64", "win-x86"];

/// Close targets that map strictly to the owned Rust-native Windows executables
/// (`WINDOWS_RUST_EXECUTABLES` and `WINDOWS_OPTIONAL_RUST_EXECUTABLES`, excluding
/// `mpt-updater.exe` which is never closed). Legacy .NET binaries, tool sidecars,
/// system `adb`, `other:*`, and `host:*` processes require explicit user consent.
const OWNED_NATIVE_TARGET_IDS: &[&str] = &[
    "shell",
    "core",
    "broker",
    "remap",
    "transfer-mcp",
    "web",
    "capture",
    "cli",
];

/// Returns `true` only when a previous verified owner enrollment may be reused for
/// an ordinary, strictly newer, Ed25519-signed Windows upgrade of an existing native
/// Rust installation without re-prompting for install consent.
///
/// This policy is pure and fails closed on any missing proof, override, overlay,
/// noncanonical install root, non-Windows platform, channel change, untrusted or
/// non-embedded signing key, downgrade/non-strict version, incomplete/legacy install,
/// or foreign/unknown close target. Explicit user click intent (`options.explicit_yes`
/// and `options.is_interactive`) is neither required nor rejected here so callers
/// preserve it for app-controlled shutdown.
pub(crate) fn reusable_owner_update(
    install_root: &Path,
    check: &CheckOutcome,
    options: &UpdateOptions,
    targets: &[CloseTarget],
    verified_enrollment: bool,
) -> bool {
    if !verified_enrollment {
        return false;
    }

    if !is_canonical_install_root(install_root) {
        return false;
    }

    if !is_supported_windows_platform(&check.report.platform) {
        return false;
    }

    if !has_no_manual_overrides(options) {
        return false;
    }

    if check.has_dev_overlay
        || check.report.mode != "installed"
        || has_dev_overlay_marker(install_root)
    {
        return false;
    }

    if !is_ordinary_stable_channel(check, options) {
        return false;
    }

    if !is_trusted_embedded_signature(check) {
        return false;
    }

    if !is_valid_newer_native_upgrade(check) {
        return false;
    }

    if !is_allowed_asset_base(&check.asset_base) {
        return false;
    }

    targets.iter().all(is_owned_native_target)
}

fn is_canonical_install_root(install_root: &Path) -> bool {
    if install_root.as_os_str().is_empty() || !install_root.is_absolute() {
        return false;
    }
    let Some(raw) = install_root.to_str() else {
        return false;
    };
    if raw.contains('\0') || is_filesystem_root(install_root) {
        return false;
    }

    for component in install_root.components() {
        match component {
            Component::CurDir | Component::ParentDir => return false,
            Component::Prefix(prefix) => {
                if !matches!(
                    prefix.kind(),
                    Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) if drive.is_ascii_uppercase()
                ) {
                    return false;
                }
            }
            Component::Normal(segment) => {
                let Some(text) = segment.to_str() else {
                    return false;
                };
                if text.is_empty() || text.ends_with('.') || text.ends_with(' ') {
                    return false;
                }
            }
            Component::RootDir => {}
        }
    }

    if install_root.as_os_str() != lexical_normalize(install_root).as_os_str() {
        return false;
    }

    match fs::symlink_metadata(install_root) {
        Ok(meta) => {
            if !meta.file_type().is_dir() || is_symlink_or_reparse(&meta) {
                return false;
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return false,
    }

    #[cfg(windows)]
    {
        let mut cursor = install_root.parent();
        while let Some(ancestor) = cursor {
            if is_filesystem_root(ancestor) {
                break;
            }
            if crate::path_guard::is_symlink_entry(ancestor) {
                return false;
            }
            cursor = ancestor.parent();
        }
    }

    true
}

fn is_symlink_or_reparse(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        meta.file_type().is_symlink()
            || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}

fn is_supported_windows_platform(platform: &str) -> bool {
    WINDOWS_RUNTIME_IDS.contains(&platform)
}

fn has_no_manual_overrides(options: &UpdateOptions) -> bool {
    options.feed_source.is_none()
        && options.download_base_url.is_none()
        && options.public_key_hex.is_none()
        && options.public_key_path.is_none()
        && options.current_version_override.is_none()
        && !options.allow_unsigned
        && !options.force
}

fn is_ordinary_stable_channel(check: &CheckOutcome, options: &UpdateOptions) -> bool {
    if check.report.channel != DEFAULT_CHANNEL || check.feed.channel != DEFAULT_CHANNEL {
        return false;
    }
    match options.channel.as_deref() {
        None => true,
        Some(channel) => validate_channel(channel).is_ok_and(|ch| ch == DEFAULT_CHANNEL),
    }
}

fn is_trusted_embedded_signature(check: &CheckOutcome) -> bool {
    if !check.report.signed || !check.feed.signing.signed {
        return false;
    }

    let algorithm = check.feed.signing.algorithm.as_str();
    if !algorithm.is_empty() && !algorithm.eq_ignore_ascii_case("ed25519") {
        return false;
    }

    let Some(trusted_key) = check.trusted_public_key.as_deref() else {
        return false;
    };
    if !is_public_key_hex(trusted_key)
        || !constant_time_eq_ascii_ignore_case(trusted_key, EMBEDDED_PUBLIC_KEY_HEX)
    {
        return false;
    }

    let feed_key = check.feed.signing.public_key_hex.trim();
    if !feed_key.is_empty()
        && (!is_public_key_hex(feed_key)
            || !constant_time_eq_ascii_ignore_case(feed_key, EMBEDDED_PUBLIC_KEY_HEX))
    {
        return false;
    }

    true
}

fn is_valid_newer_native_upgrade(check: &CheckOutcome) -> bool {
    if check.feed.schema_version != 1 || check.feed.kind != FEED_KIND {
        return false;
    }
    if !check.feed.product.is_empty() && !check.feed.product.eq_ignore_ascii_case(PRODUCT_NAME) {
        return false;
    }

    let full_asset_matches = full_package_asset(&check.report.platform, DistributionMode::Full)
        .is_ok_and(|expected| check.feed.full.asset == expected)
        || full_package_asset(&check.report.platform, DistributionMode::Web)
            .is_ok_and(|expected| check.feed.full.asset == expected);
    if !full_asset_matches {
        return false;
    }

    if !check.report.installed
        || !check.report.available
        || check.report.reason != "update-available"
    {
        return false;
    }

    let ExistingInstall::Rust {
        version: Some(installed_version),
        missing_executables,
    } = &check.existing_install
    else {
        return false;
    };
    if !missing_executables.is_empty() {
        return false;
    }

    let (Some(installed_ver), Some(current_ver), Some(latest_ver), Some(feed_ver)) = (
        parse_strict_version(installed_version),
        parse_strict_version(&check.report.current_version),
        parse_strict_version(&check.report.latest_version),
        parse_strict_version(&check.feed.version),
    ) else {
        return false;
    };

    if installed_ver == OtaVersion::ZERO
        || installed_ver != current_ver
        || latest_ver != feed_ver
        || latest_ver <= current_ver
    {
        return false;
    }

    let Some(selected) = check.selected.as_ref() else {
        return false;
    };
    if let SelectedPackage::Delta(delta) = selected
        && parse_strict_version(&delta.from_version) != Some(current_ver)
    {
        return false;
    }
    if let Some(summary) = check.report.package.as_ref()
        && (summary.kind != selected.kind()
            || summary.asset != selected.asset()
            || !constant_time_eq_ascii_ignore_case(&summary.sha256, selected.sha256())
            || summary.size != selected.size())
    {
        return false;
    }

    true
}

fn parse_strict_version(value: &str) -> Option<OtaVersion> {
    let parsed = value.parse::<OtaVersion>().ok()?;
    (parsed.to_string() == value).then_some(parsed)
}

fn is_allowed_asset_base(asset_base: &FeedAssetBase) -> bool {
    match asset_base {
        FeedAssetBase::LocalDir(_) => true,
        FeedAssetBase::RemoteUrl(url) => {
            url.len() > 8
                && url
                    .get(..8)
                    .is_some_and(|s| s.eq_ignore_ascii_case("https://"))
        }
    }
}

fn is_owned_native_target(target: &CloseTarget) -> bool {
    OWNED_NATIVE_TARGET_IDS.contains(&target.id.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::feed::{
        ChannelFeed, DeltaAsset, FullAsset, LastCheckReport, SelectedPackageSummary, SigningInfo,
    };
    use crate::transaction::DEV_OVERLAY_MARKER;

    fn target(id: &str, display_name: &str) -> CloseTarget {
        CloseTarget {
            id: id.to_owned(),
            display_name: display_name.to_owned(),
        }
    }

    fn baseline_check() -> CheckOutcome {
        let pkg_sha = "aa".repeat(32);
        let manifest_sha = "bb".repeat(32);
        let full = FullAsset {
            asset: "MyPowerTools-win-x64.zip".to_owned(),
            sha256: pkg_sha.clone(),
            size: 1024,
            manifest_asset: "MyPowerTools-win-x64.manifest.json".to_owned(),
            manifest_sha256: manifest_sha.clone(),
        };
        let feed = ChannelFeed {
            schema_version: 1,
            kind: FEED_KIND.to_owned(),
            product: PRODUCT_NAME.to_owned(),
            channel: "stable".to_owned(),
            version: "1.1.0".to_owned(),
            published_at_utc: "2026-12-26T00:00:00Z".to_owned(),
            full: full.clone(),
            deltas: Vec::new(),
            signing: SigningInfo {
                algorithm: "ed25519".to_owned(),
                signed: true,
                public_key_hex: EMBEDDED_PUBLIC_KEY_HEX.to_owned(),
                signature_asset: "channel-stable.json.sig".to_owned(),
            },
        };
        let report = LastCheckReport {
            checked_at_utc: "2026-12-26T00:00:00Z".to_owned(),
            channel: "stable".to_owned(),
            platform: "win-x64".to_owned(),
            mode: "installed".to_owned(),
            installed: true,
            current_version: "1.0.0".to_owned(),
            latest_version: "1.1.0".to_owned(),
            available: true,
            reason: "update-available".to_owned(),
            signed: true,
            package: Some(SelectedPackageSummary {
                kind: "full".to_owned(),
                asset: full.asset.clone(),
                sha256: pkg_sha,
                size: full.size,
                from_version: None,
                manifest_asset: Some(full.manifest_asset.clone()),
                manifest_sha256: Some(manifest_sha),
            }),
        };
        CheckOutcome {
            report,
            feed,
            selected: Some(SelectedPackage::Full(full)),
            asset_base: FeedAssetBase::RemoteUrl(
                "https://github.com/dqtz5vpvj9-create/MyPowerTools/releases/latest/download"
                    .to_owned(),
            ),
            trusted_public_key: Some(EMBEDDED_PUBLIC_KEY_HEX.to_owned()),
            existing_install: ExistingInstall::Rust {
                version: Some("1.0.0".to_owned()),
                missing_executables: Vec::new(),
            },
            has_dev_overlay: false,
        }
    }

    #[test]
    fn reusable_update_requires_publisher_scope_and_owned_targets() {
        let temp = tempfile::tempdir().expect("tempdir");
        let install_root = temp.path().join("Programs").join("MyPowerTools");
        fs::create_dir_all(&install_root).expect("create install root");

        let base_check = baseline_check();
        let base_opts = UpdateOptions::default();
        let owned_targets = vec![
            target("shell", "MyPowerTools"),
            target("core", "MyPowerTools Core (mpt-core)"),
            target("broker", "MyPowerTools Broker"),
            target("remap", "MyPowerTools Input Remap"),
            target("transfer-mcp", "MyPowerTools Transfer MCP"),
            target("web", "MyPowerTools Web Host"),
            target("capture", "MyPowerTools Capture (mpt-capture)"),
            target("cli", "MyPowerTools CLI"),
        ];

        // Valid baseline cases.
        assert!(reusable_owner_update(
            &install_root,
            &base_check,
            &base_opts,
            &[],
            true,
        ));
        assert!(reusable_owner_update(
            &install_root,
            &base_check,
            &base_opts,
            &owned_targets,
            true,
        ));

        let mut stable_opts = base_opts.clone();
        stable_opts.channel = Some("stable".to_owned());
        stable_opts.explicit_yes = true;
        stable_opts.is_interactive = true;
        assert!(reusable_owner_update(
            &install_root,
            &base_check,
            &stable_opts,
            &owned_targets,
            true,
        ));

        // Uppercase embedded key hex and omitted feed publicKeyHex remain valid when trusted key matches.
        let mut upper_key_check = base_check.clone();
        upper_key_check.trusted_public_key = Some(EMBEDDED_PUBLIC_KEY_HEX.to_ascii_uppercase());
        upper_key_check.feed.signing.public_key_hex.clear();
        assert!(reusable_owner_update(
            &install_root,
            &upper_key_check,
            &base_opts,
            &owned_targets,
            true,
        ));

        // Valid delta upgrade matching current version.
        let mut delta_check = base_check.clone();
        let delta = DeltaAsset {
            from_version: "1.0.0".to_owned(),
            from_manifest_sha256: "cc".repeat(32),
            asset: "MyPowerTools-delta-1.0.0-to-1.1.0.zip".to_owned(),
            sha256: "dd".repeat(32),
            size: 256,
            source_manifest_sha256: "ee".repeat(32),
        };
        delta_check.report.package = Some(SelectedPackageSummary {
            kind: "delta".to_owned(),
            asset: delta.asset.clone(),
            sha256: delta.sha256.clone(),
            size: delta.size,
            from_version: Some(delta.from_version.clone()),
            manifest_asset: None,
            manifest_sha256: None,
        });
        delta_check.selected = Some(SelectedPackage::Delta(delta));
        assert!(reusable_owner_update(
            &install_root,
            &delta_check,
            &base_opts,
            &owned_targets,
            true,
        ));

        // Valid win-x64 Web distribution asset and win-arm64 full asset.
        let mut web_check = base_check.clone();
        web_check.feed.full.asset = "MyPowerTools-core-win-x64.zip".to_owned();
        if let Some(SelectedPackage::Full(full)) = web_check.selected.as_mut() {
            full.asset = "MyPowerTools-core-win-x64.zip".to_owned();
        }
        if let Some(summary) = web_check.report.package.as_mut() {
            summary.asset = "MyPowerTools-core-win-x64.zip".to_owned();
        }
        assert!(reusable_owner_update(
            &install_root,
            &web_check,
            &base_opts,
            &owned_targets,
            true,
        ));

        let mut arm64_check = base_check.clone();
        arm64_check.report.platform = "win-arm64".to_owned();
        arm64_check.feed.full.asset = "MyPowerTools-win-arm64.zip".to_owned();
        if let Some(SelectedPackage::Full(full)) = arm64_check.selected.as_mut() {
            full.asset = "MyPowerTools-win-arm64.zip".to_owned();
        }
        if let Some(summary) = arm64_check.report.package.as_mut() {
            summary.asset = "MyPowerTools-win-arm64.zip".to_owned();
        }
        assert!(reusable_owner_update(
            &install_root,
            &arm64_check,
            &base_opts,
            &owned_targets,
            true,
        ));

        // 1. Missing verified enrollment flag.
        assert!(!reusable_owner_update(
            &install_root,
            &base_check,
            &base_opts,
            &owned_targets,
            false,
        ));

        // 2. Noncanonical install roots.
        let fs_root = install_root.ancestors().last().expect("filesystem root");
        let trailing_sep = Path::new(&format!(
            "{}{}",
            install_root.display(),
            std::path::MAIN_SEPARATOR
        ))
        .to_path_buf();
        let file_root = temp.path().join("not-a-dir");
        fs::write(&file_root, b"x").expect("write file root");
        for bad_root in [
            Path::new("").to_path_buf(),
            Path::new("Programs/MyPowerTools").to_path_buf(),
            install_root.join("..").join("MyPowerTools"),
            install_root.join("."),
            fs_root.to_path_buf(),
            trailing_sep,
            file_root,
        ] {
            assert!(
                !reusable_owner_update(&bad_root, &base_check, &base_opts, &owned_targets, true),
                "expected noncanonical root rejection for {}",
                bad_root.display()
            );
        }
        #[cfg(unix)]
        {
            let link_root = temp.path().join("link-install");
            std::os::unix::fs::symlink(&install_root, &link_root).expect("symlink");
            assert!(!reusable_owner_update(
                &link_root,
                &base_check,
                &base_opts,
                &owned_targets,
                true,
            ));
        }
        #[cfg(windows)]
        {
            let forward_slash =
                Path::new(&install_root.display().to_string().replace('\\', "/")).to_path_buf();
            assert!(!reusable_owner_update(
                &forward_slash,
                &base_check,
                &base_opts,
                &owned_targets,
                true,
            ));
            assert!(!reusable_owner_update(
                Path::new(r"\\server\share\MyPowerTools"),
                &base_check,
                &base_opts,
                &owned_targets,
                true,
            ));
        }

        // 3. Dev overlay flag, mode, or on-disk marker.
        let mut overlay_flag = base_check.clone();
        overlay_flag.has_dev_overlay = true;
        assert!(!reusable_owner_update(
            &install_root,
            &overlay_flag,
            &base_opts,
            &owned_targets,
            true,
        ));
        let mut overlay_mode = base_check.clone();
        overlay_mode.report.mode = "dev-overlay".to_owned();
        assert!(!reusable_owner_update(
            &install_root,
            &overlay_mode,
            &base_opts,
            &owned_targets,
            true,
        ));
        let overlay_root = temp.path().join("OverlayInstall");
        fs::create_dir_all(&overlay_root).expect("create overlay root");
        fs::write(overlay_root.join(DEV_OVERLAY_MARKER), b"{}").expect("write marker");
        assert!(!reusable_owner_update(
            &overlay_root,
            &base_check,
            &base_opts,
            &owned_targets,
            true,
        ));

        // 4. Custom feed, download base, public key, version override, unsigned, and force flags.
        let bad_options = [
            UpdateOptions {
                feed_source: Some("https://example.invalid/channel-stable.json".to_owned()),
                ..UpdateOptions::default()
            },
            UpdateOptions {
                feed_source: Some(String::new()),
                ..UpdateOptions::default()
            },
            UpdateOptions {
                download_base_url: Some("https://example.invalid/assets".to_owned()),
                ..UpdateOptions::default()
            },
            UpdateOptions {
                public_key_hex: Some(EMBEDDED_PUBLIC_KEY_HEX.to_owned()),
                ..UpdateOptions::default()
            },
            UpdateOptions {
                public_key_path: Some(temp.path().join("key.txt")),
                ..UpdateOptions::default()
            },
            UpdateOptions {
                current_version_override: Some("1.0.0".to_owned()),
                ..UpdateOptions::default()
            },
            UpdateOptions {
                allow_unsigned: true,
                ..UpdateOptions::default()
            },
            UpdateOptions {
                force: true,
                ..UpdateOptions::default()
            },
        ];
        for bad in &bad_options {
            assert!(!reusable_owner_update(
                &install_root,
                &base_check,
                bad,
                &owned_targets,
                true,
            ));
        }

        // 5. Changed channel.
        for bad_ch in ["nightly", "local", ""] {
            let mut ch_opts = base_opts.clone();
            ch_opts.channel = Some(bad_ch.to_owned());
            assert!(!reusable_owner_update(
                &install_root,
                &base_check,
                &ch_opts,
                &owned_targets,
                true,
            ));
        }
        let mut feed_ch_check = base_check.clone();
        feed_ch_check.feed.channel = "nightly".to_owned();
        assert!(!reusable_owner_update(
            &install_root,
            &feed_ch_check,
            &base_opts,
            &owned_targets,
            true,
        ));
        let mut report_ch_check = base_check.clone();
        report_ch_check.report.channel = "nightly".to_owned();
        assert!(!reusable_owner_update(
            &install_root,
            &report_ch_check,
            &base_opts,
            &owned_targets,
            true,
        ));
        let mut all_nightly = base_check.clone();
        all_nightly.report.channel = "nightly".to_owned();
        all_nightly.feed.channel = "nightly".to_owned();
        let mut nightly_opts = base_opts.clone();
        nightly_opts.channel = Some("nightly".to_owned());
        assert!(!reusable_owner_update(
            &install_root,
            &all_nightly,
            &nightly_opts,
            &owned_targets,
            true,
        ));

        // 6. Foreign, legacy, sidecar, and unknown close targets.
        for bad_id in [
            "adb",
            "host:powershell",
            "other:custom",
            "runner",
            "service-manager",
            "ddns",
            "adb-forwarder",
            "smartbird",
            "energy",
            "doubao",
            "screenease",
            "notifications",
            "unknown",
            "",
            "SHELL",
        ] {
            let targets = vec![target("shell", "MyPowerTools"), target(bad_id, bad_id)];
            assert!(
                !reusable_owner_update(&install_root, &base_check, &base_opts, &targets, true),
                "expected target rejection for {bad_id:?}"
            );
        }

        // 7. Non-Windows or unnormalized platform.
        for bad_platform in [
            "osx-arm64",
            "osx-x64",
            "linux-x64",
            "linux-arm64",
            "unknown",
            "WIN-X64",
            "",
        ] {
            let mut plat_check = base_check.clone();
            plat_check.report.platform = bad_platform.to_owned();
            assert!(
                !reusable_owner_update(
                    &install_root,
                    &plat_check,
                    &base_opts,
                    &owned_targets,
                    true,
                ),
                "expected platform rejection for {bad_platform:?}"
            );
        }

        // 8. Missing, legacy, partial, or incomplete existing native install.
        let mut not_installed = base_check.clone();
        not_installed.report.installed = false;
        assert!(!reusable_owner_update(
            &install_root,
            &not_installed,
            &base_opts,
            &owned_targets,
            true,
        ));
        for bad_existing in [
            ExistingInstall::Fresh,
            ExistingInstall::LegacyDotNet {
                version: Some("1.0.0".to_owned()),
                markers: vec!["Shell/MyPowerTools.Shell.Avalonia.exe".to_owned()],
            },
            ExistingInstall::Partial {
                reason: "incomplete".to_owned(),
            },
            ExistingInstall::Rust {
                version: None,
                missing_executables: Vec::new(),
            },
            ExistingInstall::Rust {
                version: Some("1.0.0".to_owned()),
                missing_executables: vec!["mpt-core.exe".to_owned()],
            },
            ExistingInstall::Rust {
                version: Some("0.9.0".to_owned()),
                missing_executables: Vec::new(),
            },
        ] {
            let mut ex_check = base_check.clone();
            ex_check.existing_install = bad_existing;
            assert!(!reusable_owner_update(
                &install_root,
                &ex_check,
                &base_opts,
                &owned_targets,
                true,
            ));
        }
        let mut zero_ver_check = base_check.clone();
        zero_ver_check.report.current_version = "0.0.0".to_owned();
        zero_ver_check.existing_install = ExistingInstall::Rust {
            version: Some("0.0.0".to_owned()),
            missing_executables: Vec::new(),
        };
        assert!(!reusable_owner_update(
            &install_root,
            &zero_ver_check,
            &base_opts,
            &owned_targets,
            true,
        ));

        // 9. Unsigned feeds and detached/feed keys differing from embedded.
        let other_key = "11".repeat(32);
        assert!(is_public_key_hex(&other_key));
        let mut unsigned_report = base_check.clone();
        unsigned_report.report.signed = false;
        assert!(!reusable_owner_update(
            &install_root,
            &unsigned_report,
            &base_opts,
            &owned_targets,
            true,
        ));
        let mut unsigned_feed = base_check.clone();
        unsigned_feed.feed.signing.signed = false;
        assert!(!reusable_owner_update(
            &install_root,
            &unsigned_feed,
            &base_opts,
            &owned_targets,
            true,
        ));
        let mut wrong_alg = base_check.clone();
        wrong_alg.feed.signing.algorithm = "rsa".to_owned();
        assert!(!reusable_owner_update(
            &install_root,
            &wrong_alg,
            &base_opts,
            &owned_targets,
            true,
        ));
        for bad_trusted in [None, Some(other_key.clone()), Some("not-hex".to_owned())] {
            let mut key_check = base_check.clone();
            key_check.trusted_public_key = bad_trusted;
            assert!(!reusable_owner_update(
                &install_root,
                &key_check,
                &base_opts,
                &owned_targets,
                true,
            ));
        }
        let mut bad_feed_key = base_check.clone();
        bad_feed_key.feed.signing.public_key_hex = other_key;
        assert!(!reusable_owner_update(
            &install_root,
            &bad_feed_key,
            &base_opts,
            &owned_targets,
            true,
        ));

        // 10. Non-available, non-ordinary, downgrade, equal, or non-strict versions.
        let mut unavailable = base_check.clone();
        unavailable.report.available = false;
        assert!(!reusable_owner_update(
            &install_root,
            &unavailable,
            &base_opts,
            &owned_targets,
            true,
        ));
        for bad_reason in ["forced", "not-installed", "up-to-date", "downgrade-blocked"] {
            let mut reason_check = base_check.clone();
            reason_check.report.reason = bad_reason.to_owned();
            assert!(!reusable_owner_update(
                &install_root,
                &reason_check,
                &base_opts,
                &owned_targets,
                true,
            ));
        }
        for bad_target in [
            "1.0.0",
            "0.9.9",
            "1.1.0-rc1",
            "v1.1.0",
            "01.1.0",
            "1.1",
            "1.1.0.0",
        ] {
            let mut ver_check = base_check.clone();
            ver_check.report.latest_version = bad_target.to_owned();
            ver_check.feed.version = bad_target.to_owned();
            assert!(
                !reusable_owner_update(&install_root, &ver_check, &base_opts, &owned_targets, true,),
                "expected version rejection for {bad_target:?}"
            );
        }
        let mut non_strict_cur = base_check.clone();
        non_strict_cur.report.current_version = "01.0.0".to_owned();
        non_strict_cur.existing_install = ExistingInstall::Rust {
            version: Some("01.0.0".to_owned()),
            missing_executables: Vec::new(),
        };
        assert!(!reusable_owner_update(
            &install_root,
            &non_strict_cur,
            &base_opts,
            &owned_targets,
            true,
        ));
        let mut mismatched_latest = base_check.clone();
        mismatched_latest.feed.version = "1.2.0".to_owned();
        assert!(!reusable_owner_update(
            &install_root,
            &mismatched_latest,
            &base_opts,
            &owned_targets,
            true,
        ));
        let mut mismatched_delta = delta_check.clone();
        if let Some(SelectedPackage::Delta(d)) = mismatched_delta.selected.as_mut() {
            d.from_version = "0.9.0".to_owned();
        }
        assert!(!reusable_owner_update(
            &install_root,
            &mismatched_delta,
            &base_opts,
            &owned_targets,
            true,
        ));

        // 11. Missing/mismatched package, feed metadata, asset, or insecure remote URL.
        let mut no_selected = base_check.clone();
        no_selected.selected = None;
        assert!(!reusable_owner_update(
            &install_root,
            &no_selected,
            &base_opts,
            &owned_targets,
            true,
        ));
        let mut bad_summary = base_check.clone();
        if let Some(summary) = bad_summary.report.package.as_mut() {
            summary.sha256 = "ff".repeat(32);
        }
        assert!(!reusable_owner_update(
            &install_root,
            &bad_summary,
            &base_opts,
            &owned_targets,
            true,
        ));
        let mut bad_schema = base_check.clone();
        bad_schema.feed.schema_version = 2;
        assert!(!reusable_owner_update(
            &install_root,
            &bad_schema,
            &base_opts,
            &owned_targets,
            true,
        ));
        let mut bad_kind = base_check.clone();
        bad_kind.feed.kind = "other".to_owned();
        assert!(!reusable_owner_update(
            &install_root,
            &bad_kind,
            &base_opts,
            &owned_targets,
            true,
        ));
        let mut bad_product = base_check.clone();
        bad_product.feed.product = "OtherProduct".to_owned();
        assert!(!reusable_owner_update(
            &install_root,
            &bad_product,
            &base_opts,
            &owned_targets,
            true,
        ));
        let mut bad_asset = base_check.clone();
        bad_asset.feed.full.asset = "MyPowerTools-osx-arm64.zip".to_owned();
        assert!(!reusable_owner_update(
            &install_root,
            &bad_asset,
            &base_opts,
            &owned_targets,
            true,
        ));
        let mut bad_arm_web = arm64_check.clone();
        bad_arm_web.feed.full.asset = "MyPowerTools-core-win-arm64.zip".to_owned();
        assert!(!reusable_owner_update(
            &install_root,
            &bad_arm_web,
            &base_opts,
            &owned_targets,
            true,
        ));
        let mut insecure_url = base_check;
        insecure_url.asset_base =
            FeedAssetBase::RemoteUrl("http://example.invalid/releases".to_owned());
        assert!(!reusable_owner_update(
            &install_root,
            &insecure_url,
            &base_opts,
            &owned_targets,
            true,
        ));
    }
}
