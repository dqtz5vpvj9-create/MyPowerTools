use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::archive::{ExtractionLimits, build_file_manifest, extract_zip_safely};
use crate::consent::{
    CloseTarget, ConsentPrompt, NoopProcessController, ProcessController, build_consent_prompt,
    find_unapproved_targets, merge_close_targets, resolve_consent, write_reopen_plan,
};
use crate::error::{Result, UpdaterError};
use crate::feed::{
    ChannelFeed, FeedSource, FeedTransport, FileManifest, HealthCheckEntry, HealthCheckReport,
    InstalledRelease, LastCheckReport, LastUpdateReport, LocalOnlyTransport, SelectedPackage,
    SelectedPackageSummary, parse_and_validate_channel_feed, parse_and_validate_file_manifest,
    parse_feed_source, select_package,
};
use crate::hash::{
    constant_time_eq_ascii_ignore_case, is_public_key_hex, sha256_file, verify_file_integrity,
};
use crate::layout::{
    DistributionMode, PRODUCT_NAME, REPOSITORY, WINDOWS_OPTIONAL_RUST_EXECUTABLES,
    WINDOWS_RUST_EXECUTABLES, current_runtime_identifier, resolve_version_pinned_subdir,
    stable_feed_url, validate_channel,
};
use crate::path_guard::{
    normalize_relative_path, resolve_inside_root, validate_install_layout_paths,
    validate_safe_removal_target,
};
use crate::signature::{resolve_public_key, verify_feed_signature};
use crate::time::{format_utc_now, unix_now_secs};
use crate::transaction::{
    DEV_OVERLAY_MARKER, ExistingInstall, RecoveryReport, apply_delta_update, apply_full_install,
    atomic_write_bytes, atomic_write_json, clear_stale_ota_state, detect_existing_install,
    recover_pending_transactions,
};
use crate::version::{OtaVersion, decide_update};

const STALE_TRANSACTION_AGE_SECS: u64 = 7 * 24 * 60 * 60;

/// Progress stage reported during check, install, upgrade, and rollback.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OtaStage {
    Check,
    Download,
    Verify,
    Stage,
    Stop,
    Swap,
    Health,
    Rollback,
    Done,
}

/// Progress event compatible with legacy `download-progress` JSON lines on stderr.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProgressEvent {
    pub stage: OtaStage,
    pub message: String,
    pub asset: Option<String>,
    pub received_bytes: Option<u64>,
    pub total_bytes: Option<u64>,
    pub percent: Option<u8>,
}

impl ProgressEvent {
    pub fn info(stage: OtaStage, message: impl Into<String>) -> Self {
        Self {
            stage,
            message: message.into(),
            asset: None,
            received_bytes: None,
            total_bytes: None,
            percent: None,
        }
    }

    pub fn download(
        asset: impl Into<String>,
        message: impl Into<String>,
        received: u64,
        total: Option<u64>,
    ) -> Self {
        let percent = total
            .filter(|&t| t > 0)
            .map(|t| ((received.saturating_mul(100)) / t).min(100) as u8);
        Self {
            stage: OtaStage::Download,
            message: message.into(),
            asset: Some(asset.into()),
            received_bytes: Some(received),
            total_bytes: total,
            percent,
        }
    }

    /// Renders as the stderr JSON line format consumed by legacy Shells.
    pub fn to_stderr_line(&self) -> String {
        if self.stage == OtaStage::Download
            && let Some(received) = self.received_bytes
        {
            let json = serde_json::json!({
                "event": "download-progress",
                "file": self.asset.as_deref().unwrap_or(""),
                "received": received,
                "total": self.total_bytes,
                "percent": self.percent,
            });
            return json.to_string();
        }
        let stage = format!("{:?}", self.stage).to_ascii_lowercase();
        format!("[{stage}] {}", self.message)
    }
}

/// Paths and platform parameters for an `OtaEngine` instance.
#[derive(Debug, Clone)]
pub struct EngineConfig {
    pub install_root: PathBuf,
    pub data_root: PathBuf,
    pub state_root: PathBuf,
    pub runtime_identifier: String,
    pub distribution_mode: DistributionMode,
    pub protected_roots: Vec<PathBuf>,
}

impl EngineConfig {
    pub fn new(install_root: PathBuf, data_root: PathBuf) -> Self {
        let state_root = data_root.join("ota-state");
        Self {
            install_root,
            data_root,
            state_root,
            runtime_identifier: current_runtime_identifier().to_owned(),
            distribution_mode: DistributionMode::Full,
            protected_roots: default_protected_roots(),
        }
    }
}

/// Parameters for `check` and `apply`.
#[derive(Debug, Clone, Default)]
pub struct UpdateOptions {
    pub channel: Option<String>,
    pub feed_source: Option<String>,
    pub download_base_url: Option<String>,
    pub public_key_hex: Option<String>,
    pub public_key_path: Option<PathBuf>,
    pub current_version_override: Option<String>,
    pub allow_unsigned: bool,
    pub force: bool,
    pub explicit_yes: bool,
    pub is_interactive: bool,
    pub apply_deletes: bool,
    pub keep_backup: bool,
    pub skip_full_recovery_on_health_failure: bool,
}

/// Parameters for installing directly from a local staged/extracted directory.
#[derive(Debug, Clone)]
pub struct LocalInstallOptions {
    pub package_root: PathBuf,
    pub version: String,
    pub channel: String,
    pub force: bool,
    pub dry_run: bool,
    pub keep_backup: bool,
    pub create_desktop_shortcut: bool,
    pub create_start_menu_shortcut: bool,
    pub enable_autostart: bool,
    pub explicit_yes: bool,
    pub is_interactive: bool,
}

/// Parameters for uninstalling while retaining user data by default.
#[derive(Debug, Clone)]
pub struct UninstallOptions {
    pub remove_data: bool,
    pub force_custom_path: bool,
    pub dry_run: bool,
}

/// Status document returned by `OtaEngine::status`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OtaStatus {
    pub schema_version: u32,
    pub platform: String,
    pub mode: String,
    pub existing_install: ExistingInstall,
    pub installed: Option<InstalledRelease>,
    pub last_check: Option<LastCheckReport>,
    pub last_update: Option<LastUpdateReport>,
    pub health: Option<HealthCheckReport>,
}

/// Result of `check`.
#[derive(Debug, Clone)]
pub struct CheckOutcome {
    pub report: LastCheckReport,
    pub feed: ChannelFeed,
    pub selected: Option<SelectedPackage>,
    pub asset_base: crate::feed::FeedAssetBase,
    pub trusted_public_key: Option<String>,
    pub existing_install: ExistingInstall,
    pub has_dev_overlay: bool,
}

/// Result of `install_local_package`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalInstallReport {
    pub success: bool,
    pub dry_run: bool,
    pub install_dir: String,
    pub data_root: String,
    pub version: String,
    pub channel: String,
    pub fresh_install: bool,
    pub legacy_migrated: bool,
    pub legacy_backup_dir: Option<String>,
    pub data_retained: bool,
    pub create_start_menu_shortcut: bool,
    pub create_desktop_shortcut: bool,
    pub enable_autostart: bool,
    pub health: Option<HealthCheckReport>,
}

/// Result of `uninstall`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UninstallReport {
    pub success: bool,
    pub dry_run: bool,
    pub install_dir: String,
    pub data_root: String,
    pub data_removed: bool,
    pub data_retained: bool,
}

/// Core cross-platform OTA & installer engine parameterized over `FeedTransport`.
pub struct OtaEngine<T: FeedTransport = LocalOnlyTransport> {
    config: EngineConfig,
    transport: T,
}

impl OtaEngine<LocalOnlyTransport> {
    pub fn offline(config: EngineConfig) -> Self {
        Self {
            config,
            transport: LocalOnlyTransport,
        }
    }
}

impl<T: FeedTransport> OtaEngine<T> {
    pub fn new(config: EngineConfig, transport: T) -> Self {
        Self { config, transport }
    }

    pub fn config(&self) -> &EngineConfig {
        &self.config
    }

    /// Reads the current installation, OTA state, and last health check.
    pub fn status(&self) -> OtaStatus {
        let installed: Option<InstalledRelease> =
            read_json_opt(&self.config.state_root.join("installed-release.json"));
        let last_check: Option<LastCheckReport> =
            read_json_opt(&self.config.state_root.join("last-check.json"));
        let last_update: Option<LastUpdateReport> =
            read_json_opt(&self.config.state_root.join("last-update.json"));
        let health: Option<HealthCheckReport> =
            read_json_opt(&self.config.state_root.join("health-check.json"));
        let has_dev_overlay = has_dev_overlay_marker(&self.config.install_root);
        let existing_install = detect_existing_install(
            &self.config.install_root,
            &self.config.state_root,
            self.required_executables(),
        );

        OtaStatus {
            schema_version: 1,
            platform: self.config.runtime_identifier.clone(),
            mode: if has_dev_overlay {
                "dev-overlay".to_owned()
            } else {
                "installed".to_owned()
            },
            existing_install,
            installed,
            last_check,
            last_update,
            health,
        }
    }

    /// Checks a feed, validates schema/channel/RID/mode, verifies Ed25519 signature
    /// via `ed25519-dalek`, prevents downgrades unless `force`, and persists `last-check.json`.
    pub fn check(
        &self,
        options: &UpdateOptions,
        on_progress: &mut dyn FnMut(ProgressEvent),
    ) -> Result<CheckOutcome> {
        on_progress(ProgressEvent::info(OtaStage::Check, "正在检查更新…"));
        fs::create_dir_all(&self.config.state_root)?;

        let installed_release: Option<InstalledRelease> =
            read_json_opt(&self.config.state_root.join("installed-release.json"));
        let channel = match options.channel.as_deref() {
            Some(ch) if !ch.trim().is_empty() => validate_channel(ch)?,
            _ => installed_release
                .as_ref()
                .map(|r| r.channel.clone())
                .filter(|c| !c.trim().is_empty())
                .unwrap_or_else(|| "stable".to_owned()),
        };
        if channel == "local"
            && options
                .feed_source
                .as_deref()
                .unwrap_or("")
                .trim()
                .is_empty()
        {
            return Err(UpdaterError::InvalidArgument(
                "channel 'local' requires an explicit --feed / --feed-url path".to_owned(),
            ));
        }

        let existing_install = detect_existing_install(
            &self.config.install_root,
            &self.config.state_root,
            self.required_executables(),
        );
        let installed = existing_install.is_installed();
        let current_version_str = options
            .current_version_override
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| existing_install.version())
            .or_else(|| installed_release.as_ref().map(|r| r.version.as_str()))
            .unwrap_or("0.0.0")
            .to_owned();
        let current_version: OtaVersion = current_version_str.parse()?;

        let feed_raw = match options.feed_source.as_deref() {
            Some(raw) if !raw.trim().is_empty() => raw.to_owned(),
            _ => {
                if channel != "stable" {
                    return Err(UpdaterError::NetworkDisabled(format!(
                        "resolving '{channel}' channel feed requires an explicit local feed path in offline mode"
                    )));
                }
                stable_feed_url(
                    &self.config.runtime_identifier,
                    self.config.distribution_mode,
                )?
            }
        };
        let source = parse_feed_source(&feed_raw)?;
        let fetched = self.transport.fetch_feed(&source)?;

        on_progress(ProgressEvent::info(
            OtaStage::Verify,
            "正在校验更新源格式与签名…",
        ));
        let feed = parse_and_validate_channel_feed(
            &fetched.bytes,
            &channel,
            &self.config.runtime_identifier,
            self.config.distribution_mode,
        )?;

        let trusted_key = if feed.signing.signed {
            let key = resolve_public_key(
                options.public_key_hex.as_deref(),
                options.public_key_path.as_deref(),
                Some(&self.config.state_root),
            )?;
            verify_feed_signature(
                &fetched.bytes,
                fetched.signature_b64.as_deref(),
                &key,
                true,
                options.allow_unsigned,
            )?;
            Some(key)
        } else {
            verify_feed_signature(
                &fetched.bytes,
                fetched.signature_b64.as_deref(),
                "",
                false,
                options.allow_unsigned,
            )?;
            None
        };

        let latest_version: OtaVersion = feed.version.parse()?;
        let decision = decide_update(installed, current_version, latest_version, options.force);

        let installed_manifest_sha = {
            let path = self.config.state_root.join("installed-files.manifest.json");
            if path.is_file() {
                sha256_file(&path).ok().map(|(_, h)| h)
            } else {
                None
            }
        };
        let selected = if decision.available {
            Some(select_package(
                &feed,
                installed_manifest_sha.as_deref(),
                &current_version.to_string(),
                &self.config.runtime_identifier,
            )?)
        } else {
            None
        };

        let has_dev_overlay = has_dev_overlay_marker(&self.config.install_root);
        let report = LastCheckReport {
            checked_at_utc: format_utc_now(),
            channel: channel.clone(),
            platform: self.config.runtime_identifier.clone(),
            mode: if has_dev_overlay {
                "dev-overlay".to_owned()
            } else {
                "installed".to_owned()
            },
            installed,
            current_version: current_version.to_string(),
            latest_version: feed.version.clone(),
            available: decision.available,
            reason: decision.reason.to_owned(),
            signed: feed.signing.signed,
            package: selected.as_ref().map(|pkg| SelectedPackageSummary {
                kind: pkg.kind().to_owned(),
                asset: pkg.asset().to_owned(),
                sha256: pkg.sha256().to_owned(),
                size: pkg.size(),
                from_version: match pkg {
                    SelectedPackage::Delta(d) => Some(d.from_version.clone()),
                    SelectedPackage::Full(_) => None,
                },
                manifest_asset: match pkg {
                    SelectedPackage::Full(f) => Some(f.manifest_asset.clone()),
                    SelectedPackage::Delta(_) => None,
                },
                manifest_sha256: match pkg {
                    SelectedPackage::Full(f) => Some(f.manifest_sha256.clone()),
                    SelectedPackage::Delta(_) => None,
                },
            }),
        };
        atomic_write_json(&self.config.state_root.join("last-check.json"), &report)?;

        let asset_base = match options.download_base_url.as_deref() {
            Some(override_base) if !override_base.trim().is_empty() => {
                match parse_feed_source(override_base)? {
                    FeedSource::LocalFile(p) => crate::feed::FeedAssetBase::LocalDir(p),
                    FeedSource::RemoteHttp(u) => crate::feed::FeedAssetBase::RemoteUrl(u),
                }
            }
            _ => fetched.asset_base,
        };

        let _ = clear_stale_ota_state(
            &self.config.state_root,
            &[&report.current_version, &report.latest_version],
            unix_now_secs(),
            STALE_TRANSACTION_AGE_SECS,
        );

        on_progress(ProgressEvent::info(
            OtaStage::Check,
            if report.available {
                format!("发现可用版本 {}", report.latest_version)
            } else {
                format!("当前版本 {} ({})", report.current_version, report.reason)
            },
        ));

        Ok(CheckOutcome {
            report,
            feed,
            selected,
            asset_base,
            trusted_public_key: trusted_key,
            existing_install,
            has_dev_overlay,
        })
    }

    /// Executes a verified OTA apply using `NoopProcessController` so offline callers
    /// and unit tests never touch unrelated host processes.
    pub fn apply(
        &self,
        options: &UpdateOptions,
        close_targets: Vec<CloseTarget>,
        read_consent_answer: impl FnMut() -> Result<String>,
        on_progress: &mut dyn FnMut(ProgressEvent),
    ) -> Result<LastUpdateReport> {
        let controller = NoopProcessController;
        self.apply_with_controller(
            options,
            close_targets,
            &[],
            &controller,
            read_consent_answer,
            on_progress,
        )
    }

    /// Executes a verified OTA apply with live process scanning/stopping via `controller`.
    ///
    /// After user consent is obtained, re-scans running processes to fail closed if a new
    /// conflicting target appeared, persists `reopen-plan.json`, stops only consented target
    /// IDs (excluding `excluded_pids` and self), and then applies transactionally.
    pub fn apply_with_controller(
        &self,
        options: &UpdateOptions,
        close_targets: Vec<CloseTarget>,
        excluded_pids: &[u32],
        controller: &dyn ProcessController,
        mut read_consent_answer: impl FnMut() -> Result<String>,
        on_progress: &mut dyn FnMut(ProgressEvent),
    ) -> Result<LastUpdateReport> {
        validate_install_layout_paths(&self.config.install_root, &self.config.data_root, None)?;

        let check = self.check(options, on_progress)?;
        if !check.report.available {
            let result = LastUpdateReport {
                success: check.report.reason != "downgrade-blocked",
                channel: check.report.channel.clone(),
                platform: check.report.platform.clone(),
                from_version: check.report.current_version.clone(),
                to_version: Some(check.report.current_version.clone()),
                latest_version: Some(check.report.latest_version.clone()),
                up_to_date: Some(true),
                fresh_install: Some(false),
                reason: Some(check.report.reason.clone()),
                package_kind: None,
                package_sha256: None,
                manifest_sha256: None,
                legacy_backup_dir: None,
                rolled_back: Some(false),
                data_retained: Some(true),
                error: (check.report.reason == "downgrade-blocked").then(|| {
                    UpdaterError::DowngradeBlocked {
                        current: check.report.current_version.clone(),
                        target: check.report.latest_version.clone(),
                    }
                    .to_string()
                }),
                health: None,
                completed_at_utc: format_utc_now(),
            };
            atomic_write_json(&self.config.state_root.join("last-update.json"), &result)?;
            if check.report.reason == "downgrade-blocked" {
                return Err(UpdaterError::DowngradeBlocked {
                    current: check.report.current_version,
                    target: check.report.latest_version,
                });
            }
            return Ok(result);
        }

        let live_targets = controller.scan(&self.config.install_root, excluded_pids);
        let merged_targets = merge_close_targets(close_targets, live_targets);
        let prompt: ConsentPrompt = build_consent_prompt(
            check.has_dev_overlay,
            merged_targets,
            check.existing_install.is_installed(),
        );
        // Only the standard native installation and publisher channel can
        // reuse the first setup decision. Custom roots and dev overlays keep
        // their own explicit consent. Never infer trust from a user JSON file.
        #[cfg(windows)]
        let owner_update = {
            let (install, data, _) = crate::cli::default_roots();
            self.config.install_root == install
                && self.config.data_root == data
                && crate::enrollment::reusable_owner_update(
                    &install,
                    &check,
                    options,
                    &prompt.targets,
                    mpt_maintenance::is_enrolled(),
                )
        };
        #[cfg(not(windows))]
        let owner_update = false;
        resolve_consent(
            options.explicit_yes || owner_update,
            &prompt,
            options.is_interactive,
            || read_consent_answer(),
        )?;

        // Fail closed if a new conflicting process appeared after the prompt list was built.
        let post_consent_targets = controller.scan(&self.config.install_root, excluded_pids);
        let unapproved = find_unapproved_targets(&prompt.targets, &post_consent_targets);
        if !unapproved.is_empty() {
            let names: Vec<&str> = unapproved.iter().map(|t| t.display_name.as_str()).collect();
            return Err(UpdaterError::ConsentDeclined(format!(
                "检测到新的占用进程未获确认：{}，请重新确认后再更新",
                names.join("、")
            )));
        }

        write_reopen_plan(&self.config.state_root, &prompt.targets)?;
        if !prompt.targets.is_empty() {
            on_progress(ProgressEvent::info(
                OtaStage::Stop,
                "正在关闭已确认的占用进程…",
            ));
            controller.stop(&self.config.install_root, &prompt.targets, excluded_pids)?;
        }

        let selected = check.selected.ok_or_else(|| {
            UpdaterError::InvalidFeed("check reported update available without package".to_owned())
        })?;
        let is_legacy = check.existing_install.is_legacy_dotnet();
        let req_exes = self.required_executables();

        let outcome = match &selected {
            SelectedPackage::Delta(delta) => {
                let delta_path = self.fetch_and_verify_asset(
                    &check.asset_base,
                    &delta.asset,
                    &delta.sha256,
                    Some(delta.size),
                    on_progress,
                )?;
                let target_manifest_path =
                    self.config.state_root.join("installed-files.manifest.json");
                let delta_res = apply_delta_update(
                    &delta_path,
                    &delta.sha256,
                    &self.config.install_root,
                    &self.config.data_root,
                    &target_manifest_path,
                    &self.config.state_root,
                    options.apply_deletes,
                    options.keep_backup,
                    check.has_dev_overlay,
                    &["install.manifest.json"],
                    |root| verify_swapped_install(root, &check.feed.version, req_exes, None),
                );
                match delta_res {
                    Ok(done) => {
                        atomic_write_bytes(&target_manifest_path, &done.source_manifest_bytes)?;
                        let (_, manifest_sha) = sha256_file(&target_manifest_path)?;
                        Ok((
                            "delta".to_owned(),
                            delta.sha256.clone(),
                            manifest_sha,
                            None,
                            done.health,
                        ))
                    }
                    Err(err)
                        if !options.skip_full_recovery_on_health_failure
                            && !matches!(
                                err,
                                UpdaterError::Locked(_) | UpdaterError::RollbackFailed { .. }
                            ) =>
                    {
                        on_progress(ProgressEvent::info(
                            OtaStage::Rollback,
                            format!("增量更新失败（{err}），改为使用完整安装包恢复…"),
                        ));
                        self.apply_full_from_feed(
                            &check.asset_base,
                            &check.feed,
                            options.keep_backup,
                            is_legacy,
                            on_progress,
                        )
                        .map(|(sha, msha, backup, health)| {
                            ("full-recovery".to_owned(), sha, msha, backup, health)
                        })
                    }
                    Err(err) => Err(err),
                }
            }
            SelectedPackage::Full(_) => self
                .apply_full_from_feed(
                    &check.asset_base,
                    &check.feed,
                    options.keep_backup,
                    is_legacy,
                    on_progress,
                )
                .map(|(sha, msha, backup, health)| ("full".to_owned(), sha, msha, backup, health)),
        };

        match outcome {
            Ok((package_kind, package_sha256, manifest_sha256, legacy_backup, health)) => {
                if let Some(key) = check.trusted_public_key.as_deref()
                    && is_public_key_hex(key)
                {
                    let _ = atomic_write_bytes(
                        &self.config.state_root.join("ota-signing-public-key.txt"),
                        key.as_bytes(),
                    );
                }

                let installed_release = InstalledRelease {
                    schema_version: 1,
                    product: PRODUCT_NAME.to_owned(),
                    version: check.feed.version.clone(),
                    channel: check.report.channel.clone(),
                    installed_at: format_utc_now(),
                    install_dir: self.config.install_root.display().to_string(),
                    data_root: self.config.data_root.display().to_string(),
                    repository: format!("https://github.com/{REPOSITORY}"),
                    manifest_path: "installed-files.manifest.json".to_owned(),
                    manifest_sha256: manifest_sha256.clone(),
                    package_kind: package_kind.clone(),
                    distribution_mode: self.config.distribution_mode.as_str().to_owned(),
                    runtime_identifier: Some(self.config.runtime_identifier.clone()),
                };
                atomic_write_json(
                    &self.config.state_root.join("installed-release.json"),
                    &installed_release,
                )?;
                atomic_write_json(&self.config.state_root.join("health-check.json"), &health)?;

                let report = LastUpdateReport {
                    success: true,
                    channel: check.report.channel,
                    platform: check.report.platform,
                    from_version: check.report.current_version,
                    to_version: Some(check.feed.version),
                    latest_version: None,
                    up_to_date: Some(false),
                    fresh_install: Some(!check.existing_install.is_installed()),
                    reason: Some(check.report.reason),
                    package_kind: Some(package_kind),
                    package_sha256: Some(package_sha256),
                    manifest_sha256: Some(manifest_sha256),
                    legacy_backup_dir: legacy_backup.map(|p| p.display().to_string()),
                    rolled_back: Some(false),
                    data_retained: Some(true),
                    error: None,
                    health: Some(health),
                    completed_at_utc: format_utc_now(),
                };
                atomic_write_json(&self.config.state_root.join("last-update.json"), &report)?;
                on_progress(ProgressEvent::info(
                    OtaStage::Done,
                    format!(
                        "更新完成：{}",
                        report.to_version.as_deref().unwrap_or_default()
                    ),
                ));
                Ok(report)
            }
            Err(err) => {
                let rolled_back = matches!(err, UpdaterError::RolledBack(_));
                let failure = LastUpdateReport {
                    success: false,
                    channel: check.report.channel,
                    platform: check.report.platform,
                    from_version: check.report.current_version,
                    to_version: None,
                    latest_version: Some(check.feed.version),
                    up_to_date: None,
                    fresh_install: None,
                    reason: None,
                    package_kind: None,
                    package_sha256: None,
                    manifest_sha256: None,
                    legacy_backup_dir: None,
                    rolled_back: Some(rolled_back),
                    data_retained: Some(true),
                    error: Some(err.to_string()),
                    health: None,
                    completed_at_utc: format_utc_now(),
                };
                let _ =
                    atomic_write_json(&self.config.state_root.join("last-update.json"), &failure);
                Err(err)
            }
        }
    }

    fn apply_full_from_feed(
        &self,
        asset_base: &crate::feed::FeedAssetBase,
        feed: &ChannelFeed,
        keep_backup: bool,
        is_legacy_migration: bool,
        on_progress: &mut dyn FnMut(ProgressEvent),
    ) -> Result<(String, String, Option<PathBuf>, HealthCheckReport)> {
        let zip_path = self.fetch_and_verify_asset(
            asset_base,
            &feed.full.asset,
            &feed.full.sha256,
            Some(feed.full.size),
            on_progress,
        )?;
        let manifest_path = self.fetch_and_verify_asset(
            asset_base,
            &feed.full.manifest_asset,
            &feed.full.manifest_sha256,
            None,
            on_progress,
        )?;

        on_progress(ProgressEvent::info(OtaStage::Verify, "正在校验文件清单…"));
        let manifest_bytes = fs::read(&manifest_path)?;
        let manifest = parse_and_validate_file_manifest(&manifest_bytes, Some(&feed.version))?;

        on_progress(ProgressEvent::info(OtaStage::Stage, "正在解压完整安装包…"));
        let extract_dir = self
            .config
            .state_root
            .join("downloads")
            .join(format!("full-{}", feed.version));
        if crate::path_guard::is_symlink_entry(&extract_dir) {
            return Err(UpdaterError::UnsafePath(format!(
                "refusing to use symbolic link staging directory '{}'",
                extract_dir.display()
            )));
        }
        if extract_dir.exists() {
            fs::remove_dir_all(&extract_dir)?;
        }
        if let Err(err) = extract_zip_safely(&zip_path, &extract_dir, ExtractionLimits::default()) {
            let _ = fs::remove_dir_all(&extract_dir);
            return Err(err);
        }

        on_progress(ProgressEvent::info(OtaStage::Swap, "正在安全替换安装目录…"));
        let req_exes = self.required_executables();
        let outcome = apply_full_install(
            &extract_dir,
            &self.config.install_root,
            &self.config.data_root,
            &self.config.state_root,
            &feed.version,
            keep_backup,
            is_legacy_migration,
            |root| verify_swapped_install(root, &feed.version, req_exes, Some(&manifest)),
        );
        let _ = fs::remove_dir_all(&extract_dir);
        let swap = outcome?;

        let installed_manifest = self.config.state_root.join("installed-files.manifest.json");
        atomic_write_bytes(&installed_manifest, &manifest_bytes)?;
        let (_, manifest_sha) = sha256_file(&installed_manifest)?;

        Ok((
            feed.full.sha256.clone(),
            manifest_sha,
            swap.legacy_backup_dir,
            swap.health,
        ))
    }

    fn fetch_and_verify_asset(
        &self,
        asset_base: &crate::feed::FeedAssetBase,
        asset_name: &str,
        expected_sha256: &str,
        expected_size: Option<u64>,
        on_progress: &mut dyn FnMut(ProgressEvent),
    ) -> Result<PathBuf> {
        let downloads = self.config.state_root.join("downloads");
        fs::create_dir_all(&downloads)?;
        let dest = resolve_inside_root(&downloads, asset_name)?;

        if dest.is_file() && verify_file_integrity(&dest, expected_sha256, expected_size).is_ok() {
            let size = fs::metadata(&dest).map(|m| m.len()).unwrap_or(0);
            on_progress(ProgressEvent::download(
                asset_name,
                format!("复用已校验缓存 {asset_name}"),
                size,
                Some(size),
            ));
            return Ok(dest);
        }

        on_progress(ProgressEvent::download(
            asset_name,
            format!("正在准备 {asset_name}"),
            0,
            expected_size,
        ));
        self.transport.fetch_asset(asset_base, asset_name, &dest)?;
        let received = match verify_file_integrity(&dest, expected_sha256, expected_size) {
            Ok(len) => len,
            Err(err) => {
                let _ = fs::remove_file(&dest);
                return Err(err);
            }
        };
        on_progress(ProgressEvent::download(
            asset_name,
            format!("已校验 {asset_name}"),
            received,
            Some(received),
        ));
        Ok(dest)
    }

    /// Direct local Windows/cross-platform installer flow using `NoopProcessController`.
    pub fn install_local_package(
        &self,
        options: &LocalInstallOptions,
        read_consent_answer: impl FnMut() -> Result<String>,
        on_progress: &mut dyn FnMut(ProgressEvent),
    ) -> Result<LocalInstallReport> {
        let controller = NoopProcessController;
        self.install_local_package_with_controller(
            options,
            &[],
            &[],
            &controller,
            read_consent_answer,
            on_progress,
        )
    }

    /// Direct local installer flow with explicit process scanning, re-verification after
    /// consent, `reopen-plan.json` persistence, and consented process shutdown.
    pub fn install_local_package_with_controller(
        &self,
        options: &LocalInstallOptions,
        close_targets: &[CloseTarget],
        excluded_pids: &[u32],
        controller: &dyn ProcessController,
        mut read_consent_answer: impl FnMut() -> Result<String>,
        on_progress: &mut dyn FnMut(ProgressEvent),
    ) -> Result<LocalInstallReport> {
        let target_version: OtaVersion = options.version.parse()?;
        let channel = validate_channel(&options.channel)?;
        validate_install_layout_paths(
            &self.config.install_root,
            &self.config.data_root,
            Some(&options.package_root),
        )?;

        let existing = detect_existing_install(
            &self.config.install_root,
            &self.config.state_root,
            self.required_executables(),
        );
        let current_version = existing
            .version()
            .and_then(|v| v.parse::<OtaVersion>().ok())
            .unwrap_or(OtaVersion::ZERO);
        let decision = decide_update(
            existing.is_installed(),
            current_version,
            target_version,
            options.force,
        );
        if decision.reason == "downgrade-blocked" {
            return Err(UpdaterError::DowngradeBlocked {
                current: current_version.to_string(),
                target: target_version.to_string(),
            });
        }

        let req_exes = self.required_executables();
        let pkg_health = build_health_report(
            &options.package_root,
            &target_version.to_string(),
            req_exes,
            None,
        )?;
        if !pkg_health.ok {
            let missing: Vec<&str> = pkg_health
                .checks
                .iter()
                .filter(|c| !c.ok)
                .map(|c| c.path.as_str())
                .collect();
            return Err(UpdaterError::HealthCheckFailed(format!(
                "package is missing required executable(s): {}",
                missing.join(", ")
            )));
        }

        if options.dry_run {
            return Ok(LocalInstallReport {
                success: true,
                dry_run: true,
                install_dir: self.config.install_root.display().to_string(),
                data_root: self.config.data_root.display().to_string(),
                version: target_version.to_string(),
                channel,
                fresh_install: !existing.is_installed(),
                legacy_migrated: existing.is_legacy_dotnet(),
                legacy_backup_dir: None,
                data_retained: true,
                create_start_menu_shortcut: options.create_start_menu_shortcut,
                create_desktop_shortcut: options.create_desktop_shortcut,
                enable_autostart: options.enable_autostart,
                health: Some(pkg_health),
            });
        }

        let live_targets = controller.scan(&self.config.install_root, excluded_pids);
        let merged_targets = merge_close_targets(close_targets.to_vec(), live_targets);
        let prompt = build_consent_prompt(
            has_dev_overlay_marker(&self.config.install_root),
            merged_targets,
            existing.is_installed(),
        );
        resolve_consent(
            options.explicit_yes,
            &prompt,
            options.is_interactive,
            || read_consent_answer(),
        )?;

        let post_consent_targets = controller.scan(&self.config.install_root, excluded_pids);
        let unapproved = find_unapproved_targets(&prompt.targets, &post_consent_targets);
        if !unapproved.is_empty() {
            let names: Vec<&str> = unapproved.iter().map(|t| t.display_name.as_str()).collect();
            return Err(UpdaterError::ConsentDeclined(format!(
                "检测到新的占用进程未获确认：{}，请重新确认后再安装",
                names.join("、")
            )));
        }

        write_reopen_plan(&self.config.state_root, &prompt.targets)?;
        if !prompt.targets.is_empty() {
            on_progress(ProgressEvent::info(
                OtaStage::Stop,
                "正在关闭已确认的占用进程…",
            ));
            controller.stop(&self.config.install_root, &prompt.targets, excluded_pids)?;
        }

        on_progress(ProgressEvent::info(
            OtaStage::Swap,
            if existing.is_legacy_dotnet() {
                "正在备份旧版 .NET 安装并迁移至 Rust 原生版…"
            } else {
                "正在安装 MyPowerTools…"
            },
        ));

        let swap = apply_full_install(
            &options.package_root,
            &self.config.install_root,
            &self.config.data_root,
            &self.config.state_root,
            &target_version.to_string(),
            options.keep_backup,
            existing.is_legacy_dotnet(),
            |root| verify_swapped_install(root, &target_version.to_string(), req_exes, None),
        )?;

        let install_manifest = serde_json::json!({
            "product": PRODUCT_NAME,
            "version": target_version.to_string(),
            "channel": channel,
            "installedAt": format_utc_now(),
            "installDir": self.config.install_root.display().to_string(),
            "dataRoot": self.config.data_root.display().to_string(),
            "runtime": "rust-native",
            "dotnetRequired": false,
            "distributionMode": self.config.distribution_mode.as_str(),
            "autostart": options.enable_autostart,
            "desktopShortcut": options.create_desktop_shortcut,
            "startMenuShortcut": options.create_start_menu_shortcut,
            "legacyMigrated": existing.is_legacy_dotnet(),
        });
        atomic_write_json(
            &self.config.install_root.join("install.manifest.json"),
            &install_manifest,
        )?;

        let file_manifest = build_file_manifest(
            &self.config.install_root,
            PRODUCT_NAME,
            &target_version.to_string(),
            &["install.manifest.json", "ota-state/*"],
        )?;
        let installed_manifest_path = self.config.state_root.join("installed-files.manifest.json");
        atomic_write_json(&installed_manifest_path, &file_manifest)?;
        let (_, manifest_sha) = sha256_file(&installed_manifest_path)?;

        let installed_release = InstalledRelease {
            schema_version: 1,
            product: PRODUCT_NAME.to_owned(),
            version: target_version.to_string(),
            channel: channel.clone(),
            installed_at: format_utc_now(),
            install_dir: self.config.install_root.display().to_string(),
            data_root: self.config.data_root.display().to_string(),
            repository: format!("https://github.com/{REPOSITORY}"),
            manifest_path: "installed-files.manifest.json".to_owned(),
            manifest_sha256: manifest_sha,
            package_kind: "full".to_owned(),
            distribution_mode: self.config.distribution_mode.as_str().to_owned(),
            runtime_identifier: Some(self.config.runtime_identifier.clone()),
        };
        atomic_write_json(
            &self.config.state_root.join("installed-release.json"),
            &installed_release,
        )?;
        atomic_write_json(
            &self.config.state_root.join("health-check.json"),
            &swap.health,
        )?;

        on_progress(ProgressEvent::info(
            OtaStage::Done,
            format!("安装完成：{target_version}"),
        ));

        Ok(LocalInstallReport {
            success: true,
            dry_run: false,
            install_dir: self.config.install_root.display().to_string(),
            data_root: self.config.data_root.display().to_string(),
            version: target_version.to_string(),
            channel,
            fresh_install: !existing.is_installed(),
            legacy_migrated: existing.is_legacy_dotnet(),
            legacy_backup_dir: swap.legacy_backup_dir.map(|p| p.display().to_string()),
            data_retained: true,
            create_start_menu_shortcut: options.create_start_menu_shortcut,
            create_desktop_shortcut: options.create_desktop_shortcut,
            enable_autostart: options.enable_autostart,
            health: Some(swap.health),
        })
    }

    /// Safely uninstalls `install_root` while retaining `data_root` by default.
    /// Rejects non-absolute, root, symlink, protected, or unexpected-leaf paths.
    pub fn uninstall(&self, options: &UninstallOptions) -> Result<UninstallReport> {
        let safe_install = validate_safe_removal_target(
            &self.config.install_root,
            PRODUCT_NAME,
            &self.config.protected_roots,
            options.force_custom_path,
        )?;

        let safe_data = if options.remove_data {
            Some(validate_safe_removal_target(
                &self.config.data_root,
                PRODUCT_NAME,
                &self.config.protected_roots,
                options.force_custom_path,
            )?)
        } else {
            None
        };

        if options.dry_run {
            return Ok(UninstallReport {
                success: true,
                dry_run: true,
                install_dir: safe_install.display().to_string(),
                data_root: self.config.data_root.display().to_string(),
                data_removed: options.remove_data,
                data_retained: !options.remove_data,
            });
        }

        if safe_install.exists() {
            fs::remove_dir_all(&safe_install)?;
        }
        let mut data_removed = false;
        if let Some(data_path) = safe_data
            && data_path.exists()
        {
            fs::remove_dir_all(&data_path)?;
            data_removed = true;
        }

        Ok(UninstallReport {
            success: true,
            dry_run: false,
            install_dir: safe_install.display().to_string(),
            data_root: self.config.data_root.display().to_string(),
            data_removed,
            data_retained: !data_removed,
        })
    }

    /// Recovers interrupted install/upgrade backups in `ota-state/transactions`.
    pub fn recover(&self) -> Result<RecoveryReport> {
        recover_pending_transactions(&self.config.state_root, &self.config.install_root)
    }

    fn required_executables(&self) -> &'static [&'static str] {
        if self.config.runtime_identifier.starts_with("win-") {
            WINDOWS_RUST_EXECUTABLES
        } else {
            &["mpt-updater"]
        }
    }
}

/// Run only inside a real swap transaction. A staging-only health report or
/// a dry run must never invoke the operating system's maintenance service.
fn verify_swapped_install(
    root: &Path,
    version: &str,
    executables: &[&str],
    manifest: Option<&FileManifest>,
) -> Result<HealthCheckReport> {
    let report = build_health_report(root, version, executables, manifest)?;
    #[cfg(windows)]
    if report.ok
        && root == crate::cli::default_roots().0
        && root.join(mpt_maintenance::policy::UPDATE).is_file()
    {
        // Signature, protected version and user SID are verified again by the
        // maintenance component. Failures roll back the ordinary installation.
        mpt_maintenance::update_enrolled(root).map_err(|err| {
            UpdaterError::HealthCheckFailed(format!("系统组件更新自检失败，保留原版本。{err}"))
        })?;
    }
    Ok(report)
}

/// Verifies all required executables exist as regular non-symlink files, and if
/// `manifest` is provided, verifies every listed file's length and SHA-256 hash.
pub fn build_health_report(
    install_root: &Path,
    expected_version: &str,
    required_executables: &[&str],
    manifest: Option<&FileManifest>,
) -> Result<HealthCheckReport> {
    let manifest_map: BTreeMap<String, (u64, String)> = manifest
        .map(|m| {
            m.files
                .iter()
                .filter_map(|e| {
                    normalize_relative_path(&e.path)
                        .ok()
                        .map(|p| (p.to_ascii_lowercase(), (e.length, e.sha256.clone())))
                })
                .collect()
        })
        .unwrap_or_default();

    let mut checks = Vec::new();
    let mut to_verify: Vec<&str> = required_executables.to_vec();
    // Optional Windows executables (for example `mpt-capture.exe`) are verified strictly
    // only when staged inside the release manifest.
    for &opt_exe in WINDOWS_OPTIONAL_RUST_EXECUTABLES {
        let key = opt_exe.to_ascii_lowercase();
        if manifest_map.contains_key(&key)
            && !to_verify
                .iter()
                .any(|existing| existing.eq_ignore_ascii_case(opt_exe))
        {
            to_verify.push(opt_exe);
        }
    }

    for rel in to_verify {
        let full = match resolve_inside_root(install_root, rel) {
            Ok(p) => p,
            Err(err) => {
                checks.push(HealthCheckEntry {
                    path: rel.to_owned(),
                    ok: false,
                    detail: err.to_string(),
                });
                continue;
            }
        };
        if !full.is_file() {
            checks.push(HealthCheckEntry {
                path: rel.to_owned(),
                ok: false,
                detail: "missing".to_owned(),
            });
            continue;
        }
        let key = rel.replace('\\', "/").to_ascii_lowercase();
        if let Some((expected_len, expected_sha)) = manifest_map.get(&key) {
            match sha256_file(&full) {
                Ok((actual_len, actual_sha))
                    if actual_len == *expected_len
                        && constant_time_eq_ascii_ignore_case(&actual_sha, expected_sha) =>
                {
                    checks.push(HealthCheckEntry {
                        path: rel.to_owned(),
                        ok: true,
                        detail: "hash-ok".to_owned(),
                    });
                }
                Ok(_) => checks.push(HealthCheckEntry {
                    path: rel.to_owned(),
                    ok: false,
                    detail: "hash-mismatch".to_owned(),
                }),
                Err(err) => checks.push(HealthCheckEntry {
                    path: rel.to_owned(),
                    ok: false,
                    detail: err.to_string(),
                }),
            }
        } else {
            checks.push(HealthCheckEntry {
                path: rel.to_owned(),
                ok: true,
                detail: "present".to_owned(),
            });
        }
    }

    let failed_count = checks.iter().filter(|c| !c.ok).count();
    Ok(HealthCheckReport {
        checked_at_utc: format_utc_now(),
        expected_version: expected_version.to_owned(),
        ok: failed_count == 0,
        failed_count,
        checks,
    })
}

pub(crate) fn has_dev_overlay_marker(install_root: &Path) -> bool {
    if install_root.join(DEV_OVERLAY_MARKER).is_file() {
        return true;
    }
    resolve_version_pinned_subdir(install_root)
        .is_some_and(|(_, subdir)| subdir.join(DEV_OVERLAY_MARKER).is_file())
}

fn read_json_opt<T: for<'de> Deserialize<'de>>(path: &Path) -> Option<T> {
    let bytes = fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn default_protected_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    for var in ["USERPROFILE", "LOCALAPPDATA", "APPDATA", "HOME"] {
        if let Some(val) = std::env::var_os(var)
            && !val.is_empty()
        {
            roots.push(PathBuf::from(val));
        }
    }
    roots
}
