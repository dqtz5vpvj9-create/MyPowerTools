#![forbid(unsafe_code)]

//! Native macOS installer/updater GUI and packaging validation logic for MyPowerTools.
//!
//! This crate ports the legacy `MyPowerTools.Installer.Mac` Avalonia UI to CPUI `0.4.3`,
//! delegates OTA check/apply/status operations to the shared `mpt-updater` CLI with explicit
//! arguments, and encodes the macOS 13+ Rust bundle layout, feed separation, LaunchAgent plist,
//! and rollback safety rules so they remain unit-tested on both macOS and Windows.

pub mod app;
pub mod args;
pub mod bundle;
pub mod constants;
pub mod feed;
pub mod model;
pub mod updater;

pub use app::{InstallerApp, launch_product, window_options};
pub use args::{
    InstallerArgs, default_app_bundle_path, default_data_root, default_launch_agents_root,
    default_logs_root, find_enclosing_product_bundle,
};
pub use bundle::{
    AgentPlistSpec, BundleProcess, BundleValidationReport, HELPER_BUNDLE_SPECS, HelperBundleSpec,
    LaunchAgentAction, build_backup_bundle_name, build_launch_agent_plist,
    build_rollback_failed_marker, is_inside, launch_agent_program_arguments, mac_path,
    parse_launchctl_program, plan_launch_agent_action, read_plist_bool,
    read_plist_program_arguments, read_plist_string, read_plist_url_schemes,
    runner_launch_agent_program_arguments, select_bundle_processes, stamp_plist_version,
    validate_bundle_layout, validate_installer_bundle_layout,
    validate_launch_agent_plist_ownership, validate_plist_no_legacy_entitlements,
    validate_user_data_isolation,
};
pub use constants::*;
pub use feed::{
    FeedPackage, FeedValidationError, FileManifest, MacArch, OtaChannel, UpdateDecision,
    build_installed_release, compare_version, decide_update, feed_base_url,
    find_release_asset_url, is_public_key_hex, is_sha256, is_valid_version, parse_lipo_arch,
    parse_sysctl_arch, percent, stable_feed_url, strip_utf8_bom, validate_feed_json,
    validate_manifest_json,
};
pub use model::{
    InstallerController, InstallerEvent, InstallerState, PrimaryAction, ProgressSlot,
    clamp_percent, format_megabytes,
};
pub use updater::{
    ApplyResult, CheckResult, CliUpdaterRunner, ProgressReport, StatusResult, UpdaterCommand,
    UpdaterConfig, UpdaterError, UpdaterRunner, build_updater_args, extract_json_object,
    parse_apply_result, parse_check_result, parse_progress_line, parse_status_result,
    resolve_updater_path,
};
