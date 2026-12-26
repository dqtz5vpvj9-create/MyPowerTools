use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{Result, UpdaterError};
use crate::path_guard::{is_symlink_entry, normalize_relative_path, resolve_inside_root};
use crate::version::OtaVersion;

pub const REPOSITORY: &str = "dqtz5vpvj9-create/MyPowerTools";
pub const PRODUCT_NAME: &str = "MyPowerTools";
pub const WINDOWS_X64: &str = "win-x64";
pub const OSX_ARM64: &str = "osx-arm64";
pub const OSX_X64: &str = "osx-x64";
pub const LINUX_X64: &str = "linux-x64";

/// Exact root executable layout for the Rust-native Windows release.
/// Zero .NET runtime binaries or managed assemblies are permitted.
pub const WINDOWS_RUST_EXECUTABLES: &[&str] = &[
    "MyPowerTools.exe",
    "mpt-core.exe",
    "mpt.exe",
    "mpt-broker.exe",
    "mpt-remap.exe",
    "mpt-transfer-mcp.exe",
    "mpt-web.exe",
    "mpt-updater.exe",
    "mpt-maintenance.exe",
    "mpt-capture.exe",
];

/// Optional Windows executables staged only when present in the build output.
/// Empty now that all ten canonical Windows executables are required.
pub const WINDOWS_OPTIONAL_RUST_EXECUTABLES: &[&str] = &[];

/// Pointer file written at `install_root` for Rust-only version-pinned dev layouts.
pub const ACTIVE_VERSION_POINTER_FILE: &str = "active-version.json";

/// Prefix for version-pinned application subdirectories (for example `app-0.1.0`).
pub const VERSION_PINNED_SUBDIR_PREFIX: &str = "app-";

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ActiveVersionPointer {
    #[serde(default)]
    app_subdir: String,
    #[serde(default)]
    version: Option<String>,
}

/// Resolves the active version-pinned app subdirectory under `install_root`, if any.
///
/// Checks `active-version.json` first (validating the relative path stays strictly inside
/// `install_root` and traverses no symlinks), then falls back to the highest valid
/// `app-<major>.<minor>.<patch>` child directory containing at least one file.
pub fn resolve_version_pinned_subdir(install_root: &Path) -> Option<(Option<String>, PathBuf)> {
    if !install_root.is_dir() || is_symlink_entry(install_root) {
        return None;
    }

    let pointer_path = install_root.join(ACTIVE_VERSION_POINTER_FILE);
    if pointer_path.is_file()
        && !is_symlink_entry(&pointer_path)
        && let Ok(bytes) = fs::read(&pointer_path)
        && let Ok(pointer) = serde_json::from_slice::<ActiveVersionPointer>(&bytes)
        && let Ok(rel) = normalize_relative_path(pointer.app_subdir.trim())
        && let Ok(candidate) = resolve_inside_root(install_root, &rel)
        && candidate.is_dir()
        && !is_symlink_entry(&candidate)
    {
        let version = pointer
            .version
            .map(|v| v.trim().to_owned())
            .filter(|v| OtaVersion::is_valid(v))
            .or_else(|| version_from_subdir_name(&rel));
        return Some((version, candidate));
    }

    let mut best: Option<(OtaVersion, PathBuf)> = None;
    let entries = fs::read_dir(install_root).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if is_symlink_entry(&path) || !path.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(ver_text) = name.strip_prefix(VERSION_PINNED_SUBDIR_PREFIX) else {
            continue;
        };
        let Ok(ver) = ver_text.parse::<OtaVersion>() else {
            continue;
        };
        match &best {
            Some((current, _)) if ver <= *current => {}
            _ => best = Some((ver, path)),
        }
    }

    best.map(|(ver, path)| (Some(ver.to_string()), path))
}

fn version_from_subdir_name(rel: &str) -> Option<String> {
    let leaf = rel.rsplit('/').next().unwrap_or(rel);
    let ver = leaf.strip_prefix(VERSION_PINNED_SUBDIR_PREFIX)?;
    OtaVersion::is_valid(ver).then(|| ver.to_owned())
}

/// Relative marker paths identifying a legacy .NET Windows installation.
pub const WINDOWS_LEGACY_DOTNET_MARKERS: &[&str] = &[
    "Shell/MyPowerTools.Shell.Avalonia.exe",
    "Runner/MyPowerTools.Runner.exe",
    "Cli/MyPowerTools.Cli.exe",
    "ServiceManager/MyPowerTools.ServiceManager.exe",
    "Broker/MyPowerTools.ElevatedBroker.exe",
    "Runtime/dotnet",
];

/// How a MyPowerTools installation receives its core update.
/// `Web` exists only for `win-x64`, matching `OtaFeedLayout.cs`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DistributionMode {
    #[default]
    Full,
    Web,
}

impl DistributionMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Web => "web",
        }
    }

    pub fn parse(value: &str) -> Result<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "full" => Ok(Self::Full),
            "web" => Ok(Self::Web),
            other => Err(UpdaterError::InvalidArgument(format!(
                "unsupported distribution mode '{other}', expected 'full' or 'web'"
            ))),
        }
    }
}

/// Returns the normalized runtime identifier for the running binary.
pub fn current_runtime_identifier() -> &'static str {
    runtime_identifier_for(std::env::consts::OS, std::env::consts::ARCH)
}

/// Maps Rust `std::env::consts::{OS, ARCH}` names to .NET-compatible RID spelling.
pub fn runtime_identifier_for(os: &str, arch: &str) -> &'static str {
    match (os, arch) {
        ("windows", "x86_64") => WINDOWS_X64,
        ("windows", "aarch64") => "win-arm64",
        ("windows", "x86") => "win-x86",
        ("macos", "aarch64") => OSX_ARM64,
        ("macos", "x86_64") => OSX_X64,
        ("linux", "x86_64") => LINUX_X64,
        ("linux", "aarch64") => "linux-arm64",
        _ => "unknown",
    }
}

pub fn normalize_rid(runtime_identifier: &str) -> Result<String> {
    let rid = runtime_identifier.trim().to_ascii_lowercase();
    if rid.is_empty() {
        return Err(UpdaterError::InvalidArgument(
            "a runtime identifier is required".to_owned(),
        ));
    }
    Ok(rid)
}

pub fn validate_channel(channel: &str) -> Result<String> {
    let ch = channel.trim().to_ascii_lowercase();
    if ch.is_empty() {
        return Err(UpdaterError::InvalidArgument(
            "a channel name is required".to_owned(),
        ));
    }
    if !ch
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(UpdaterError::InvalidArgument(format!(
            "invalid channel name '{channel}'"
        )));
    }
    Ok(ch)
}

fn product_infix(runtime_identifier: &str, mode: DistributionMode) -> Result<String> {
    let rid = normalize_rid(runtime_identifier)?;
    if mode == DistributionMode::Web {
        require_web_is_windows(&rid)?;
        return Ok(format!("core-{rid}"));
    }
    Ok(rid)
}

fn require_web_is_windows(rid: &str) -> Result<()> {
    if rid != WINDOWS_X64 {
        return Err(UpdaterError::InvalidArgument(format!(
            "the Web distribution is published for {WINDOWS_X64} only, not {rid}"
        )));
    }
    Ok(())
}

/// Full package archive name, e.g. `MyPowerTools-win-x64.zip` or `MyPowerTools-core-win-x64.zip`.
pub fn full_package_asset(runtime_identifier: &str, mode: DistributionMode) -> Result<String> {
    Ok(format!(
        "MyPowerTools-{}.zip",
        product_infix(runtime_identifier, mode)?
    ))
}

/// File manifest asset name matching the full package archive.
pub fn file_manifest_asset(runtime_identifier: &str, mode: DistributionMode) -> Result<String> {
    Ok(format!(
        "MyPowerTools-{}.manifest.json",
        product_infix(runtime_identifier, mode)?
    ))
}

/// Signed channel feed asset name. `win-x64` keeps legacy unsuffixed names;
/// other platforms append `-<rid>`.
pub fn channel_feed_asset(
    channel: &str,
    runtime_identifier: &str,
    mode: DistributionMode,
) -> Result<String> {
    let ch = validate_channel(channel)?;
    let rid = normalize_rid(runtime_identifier)?;
    if rid == WINDOWS_X64 {
        return Ok(if mode == DistributionMode::Web {
            format!("channel-{ch}-web.json")
        } else {
            format!("channel-{ch}.json")
        });
    }
    if mode == DistributionMode::Web {
        require_web_is_windows(&rid)?;
    }
    Ok(format!("channel-{ch}-{rid}.json"))
}

/// Detached Ed25519 signature asset name accompanying a channel feed.
pub fn channel_signature_asset(
    channel: &str,
    runtime_identifier: &str,
    mode: DistributionMode,
) -> Result<String> {
    Ok(format!(
        "{}.sig",
        channel_feed_asset(channel, runtime_identifier, mode)?
    ))
}

/// Whether file-level delta packages are published for `runtime_identifier`.
/// macOS ships signed full `.app` bundles only.
pub fn supports_delta_packages(runtime_identifier: &str) -> Result<bool> {
    let rid = normalize_rid(runtime_identifier)?;
    Ok(!rid.starts_with("osx-"))
}

/// GitHub releases latest download URL for the `stable` channel feed.
pub fn stable_feed_url(runtime_identifier: &str, mode: DistributionMode) -> Result<String> {
    let asset = channel_feed_asset("stable", runtime_identifier, mode)?;
    Ok(format!(
        "https://github.com/{REPOSITORY}/releases/latest/download/{asset}"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_legacy_feed_asset_names() {
        assert_eq!(
            full_package_asset(WINDOWS_X64, DistributionMode::Full).unwrap(),
            "MyPowerTools-win-x64.zip"
        );
        assert_eq!(
            full_package_asset(WINDOWS_X64, DistributionMode::Web).unwrap(),
            "MyPowerTools-core-win-x64.zip"
        );
        assert_eq!(
            file_manifest_asset(OSX_ARM64, DistributionMode::Full).unwrap(),
            "MyPowerTools-osx-arm64.manifest.json"
        );
        assert_eq!(
            channel_feed_asset("stable", WINDOWS_X64, DistributionMode::Full).unwrap(),
            "channel-stable.json"
        );
        assert_eq!(
            channel_feed_asset("stable", WINDOWS_X64, DistributionMode::Web).unwrap(),
            "channel-stable-web.json"
        );
        assert_eq!(
            channel_feed_asset("nightly", OSX_X64, DistributionMode::Full).unwrap(),
            "channel-nightly-osx-x64.json"
        );
        assert_eq!(
            channel_signature_asset("stable", "WIN-X64", DistributionMode::Full).unwrap(),
            "channel-stable.json.sig"
        );
        assert_eq!(
            channel_signature_asset("stable", "OSX-ARM64", DistributionMode::Full).unwrap(),
            "channel-stable-osx-arm64.json.sig"
        );
    }

    #[test]
    fn rejects_web_on_non_windows_and_disables_mac_deltas() {
        assert!(full_package_asset(OSX_ARM64, DistributionMode::Web).is_err());
        assert!(channel_feed_asset("stable", OSX_ARM64, DistributionMode::Web).is_err());
        assert!(supports_delta_packages(WINDOWS_X64).unwrap());
        assert!(!supports_delta_packages(OSX_ARM64).unwrap());
        assert!(!supports_delta_packages(OSX_X64).unwrap());
    }

    #[test]
    fn windows_rust_layout_contains_all_ten_executables() {
        assert_eq!(WINDOWS_RUST_EXECUTABLES.len(), 10);
        for name in [
            "MyPowerTools.exe",
            "mpt-core.exe",
            "mpt.exe",
            "mpt-broker.exe",
            "mpt-remap.exe",
            "mpt-transfer-mcp.exe",
            "mpt-web.exe",
            "mpt-updater.exe",
            "mpt-maintenance.exe",
            "mpt-capture.exe",
        ] {
            assert!(WINDOWS_RUST_EXECUTABLES.contains(&name));
        }
        assert!(WINDOWS_OPTIONAL_RUST_EXECUTABLES.is_empty());
    }

    #[test]
    fn required_windows_payload_has_maintenance_and_capture() {
        use std::collections::BTreeSet;

        use crate::engine::{EngineConfig, LocalInstallOptions, OtaEngine, build_health_report};
        use crate::error::UpdaterError;
        use crate::transaction::{ExistingInstall, detect_existing_install};

        const PREVIOUS_EIGHT: &[&str] = &[
            "MyPowerTools.exe",
            "mpt-core.exe",
            "mpt.exe",
            "mpt-broker.exe",
            "mpt-remap.exe",
            "mpt-transfer-mcp.exe",
            "mpt-web.exe",
            "mpt-updater.exe",
        ];

        assert_eq!(WINDOWS_RUST_EXECUTABLES.len(), 10);
        let unique: BTreeSet<&str> = WINDOWS_RUST_EXECUTABLES.iter().copied().collect();
        assert_eq!(unique.len(), 10);
        assert!(WINDOWS_RUST_EXECUTABLES.contains(&"mpt-maintenance.exe"));
        assert!(WINDOWS_RUST_EXECUTABLES.contains(&"mpt-capture.exe"));
        assert!(WINDOWS_OPTIONAL_RUST_EXECUTABLES.is_empty());

        for marker in WINDOWS_LEGACY_DOTNET_MARKERS {
            let leaf = marker.rsplit('/').next().unwrap_or(*marker);
            assert!(
                !WINDOWS_RUST_EXECUTABLES
                    .iter()
                    .any(|exe| exe.eq_ignore_ascii_case(leaf)),
                "legacy .NET marker '{marker}' must not match native executable '{leaf}'"
            );
        }

        let root = tempfile::tempdir().expect("tempdir");
        let empty_state = root.path().join("empty-state");

        // An earlier eight-file Rust installation is recognized as native Rust, not .NET.
        let install_root = root.path().join("install");
        fs::create_dir_all(&install_root).unwrap();
        for name in PREVIOUS_EIGHT {
            fs::write(install_root.join(name), b"rust-v1").unwrap();
        }
        fs::write(
            install_root.join("install.manifest.json"),
            r#"{"version":"1.0.0"}"#,
        )
        .unwrap();

        let existing =
            detect_existing_install(&install_root, &empty_state, WINDOWS_RUST_EXECUTABLES);
        assert_eq!(
            existing,
            ExistingInstall::Rust {
                version: Some("1.0.0".to_owned()),
                missing_executables: vec![
                    "mpt-maintenance.exe".to_owned(),
                    "mpt-capture.exe".to_owned(),
                ],
            }
        );
        assert!(!existing.is_legacy_dotnet());

        // Version-pinned eight-file Rust layouts are also recognized as native Rust.
        let pinned_root = root.path().join("pinned-legacy");
        let pinned_app = pinned_root.join("app-1.0.0");
        fs::create_dir_all(&pinned_app).unwrap();
        for name in PREVIOUS_EIGHT {
            fs::write(pinned_app.join(name), b"rust-v1").unwrap();
        }
        let detected_pinned =
            detect_existing_install(&pinned_root, &empty_state, WINDOWS_RUST_EXECUTABLES);
        assert_eq!(
            detected_pinned,
            ExistingInstall::Rust {
                version: Some("1.0.0".to_owned()),
                missing_executables: vec![
                    "mpt-maintenance.exe".to_owned(),
                    "mpt-capture.exe".to_owned(),
                ],
            }
        );
        assert!(!detected_pinned.is_legacy_dotnet());

        // Native CLI alias alone without legacy host markers is not classified as .NET.
        let alias_only = root.path().join("alias-only");
        fs::create_dir_all(&alias_only).unwrap();
        fs::write(alias_only.join("mpt.exe"), b"native-cli").unwrap();
        let detected_alias =
            detect_existing_install(&alias_only, &empty_state, WINDOWS_RUST_EXECUTABLES);
        assert!(matches!(detected_alias, ExistingInstall::Rust { .. }));
        assert!(!detected_alias.is_legacy_dotnet());

        // Actual legacy .NET host markers continue to classify as LegacyDotNet.
        let legacy_dotnet = root.path().join("legacy-dotnet");
        let legacy_shell = legacy_dotnet.join("Shell");
        fs::create_dir_all(&legacy_shell).unwrap();
        fs::write(
            legacy_shell.join("MyPowerTools.Shell.Avalonia.exe"),
            b"dotnet-host",
        )
        .unwrap();
        let detected_dotnet =
            detect_existing_install(&legacy_dotnet, &empty_state, WINDOWS_RUST_EXECUTABLES);
        assert!(detected_dotnet.is_legacy_dotnet());

        // Nine-file payloads missing either new required executable fail health checks.
        for missing in ["mpt-maintenance.exe", "mpt-capture.exe"] {
            let pkg_incomplete = root.path().join(format!("pkg-missing-{missing}"));
            fs::create_dir_all(&pkg_incomplete).unwrap();
            for &name in WINDOWS_RUST_EXECUTABLES {
                if name != missing {
                    fs::write(pkg_incomplete.join(name), b"rust-v2").unwrap();
                }
            }
            let report =
                build_health_report(&pkg_incomplete, "1.1.0", WINDOWS_RUST_EXECUTABLES, None)
                    .expect("health report");
            assert!(!report.ok);
            assert_eq!(report.failed_count, 1);
            assert!(
                report
                    .checks
                    .iter()
                    .any(|check| check.path == missing && !check.ok)
            );
        }

        // Updating from an eight-file native Rust install to a ten-file package succeeds
        // without flagging legacy .NET migration.
        let data_root = root.path().join("data");
        let pkg_full = root.path().join("pkg-1.1.0");
        fs::create_dir_all(&pkg_full).unwrap();
        for &name in WINDOWS_RUST_EXECUTABLES {
            fs::write(pkg_full.join(name), b"rust-v2").unwrap();
        }

        let mut cfg = EngineConfig::new(install_root.clone(), data_root);
        cfg.runtime_identifier = WINDOWS_X64.to_owned();
        let state_root = cfg.state_root.clone();
        let engine = OtaEngine::offline(cfg);

        let upgrade = engine
            .install_local_package(
                &LocalInstallOptions {
                    package_root: pkg_full,
                    version: "1.1.0".to_owned(),
                    channel: "stable".to_owned(),
                    force: false,
                    dry_run: false,
                    keep_backup: false,
                    create_desktop_shortcut: false,
                    create_start_menu_shortcut: false,
                    enable_autostart: false,
                    explicit_yes: true,
                    is_interactive: false,
                },
                || Ok("y".to_owned()),
                &mut |_ev| {},
            )
            .expect("upgrade from 8-file native install to 10-file payload");
        assert!(upgrade.success);
        assert!(!upgrade.fresh_install);
        assert!(!upgrade.legacy_migrated);
        assert_eq!(upgrade.version, "1.1.0");
        let health = upgrade.health.expect("health report");
        assert!(health.ok);
        assert_eq!(health.checks.len(), 10);

        let upgraded =
            detect_existing_install(&install_root, &state_root, WINDOWS_RUST_EXECUTABLES);
        assert_eq!(
            upgraded,
            ExistingInstall::Rust {
                version: Some("1.1.0".to_owned()),
                missing_executables: Vec::new(),
            }
        );

        // An eight-file payload is rejected as a new target package.
        let pkg_eight = root.path().join("pkg-1.2.0-eight");
        fs::create_dir_all(&pkg_eight).unwrap();
        for name in PREVIOUS_EIGHT {
            fs::write(pkg_eight.join(name), b"rust-v3").unwrap();
        }
        let rejected = engine.install_local_package(
            &LocalInstallOptions {
                package_root: pkg_eight,
                version: "1.2.0".to_owned(),
                channel: "stable".to_owned(),
                force: false,
                dry_run: false,
                keep_backup: false,
                create_desktop_shortcut: false,
                create_start_menu_shortcut: false,
                enable_autostart: false,
                explicit_yes: true,
                is_interactive: false,
            },
            || Ok("y".to_owned()),
            &mut |_ev| {},
        );
        assert!(matches!(rejected, Err(UpdaterError::HealthCheckFailed(_))));
    }

    #[test]
    fn resolves_version_pinned_subdir_and_rejects_traversal() {
        let dir = tempfile::tempdir().expect("tempdir");
        let app_v1 = dir.path().join("app-1.0.0");
        let app_v2 = dir.path().join("app-1.2.0");
        fs::create_dir_all(&app_v1).unwrap();
        fs::create_dir_all(&app_v2).unwrap();

        // Without pointer, picks the highest valid app-<version>.
        let (ver, path) = resolve_version_pinned_subdir(dir.path()).expect("found");
        assert_eq!(ver.as_deref(), Some("1.2.0"));
        assert_eq!(path, app_v2);

        // Pointer selects an explicit version-pinned subdirectory.
        fs::write(
            dir.path().join(ACTIVE_VERSION_POINTER_FILE),
            r#"{"appSubdir":"app-1.0.0","version":"1.0.0"}"#,
        )
        .unwrap();
        let (ver, path) = resolve_version_pinned_subdir(dir.path()).expect("pointer");
        assert_eq!(ver.as_deref(), Some("1.0.0"));
        assert_eq!(path, app_v1);

        // Traversal in pointer is ignored rather than escaping install_root.
        fs::write(
            dir.path().join(ACTIVE_VERSION_POINTER_FILE),
            r#"{"appSubdir":"../outside","version":"9.9.9"}"#,
        )
        .unwrap();
        let (ver, path) = resolve_version_pinned_subdir(dir.path()).expect("fallback");
        assert_eq!(ver.as_deref(), Some("1.2.0"));
        assert_eq!(path, app_v2);
    }
}
