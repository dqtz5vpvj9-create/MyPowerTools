//! Cross-platform MyPowerTools packaging, OTA update engine, and Windows CPUI installer.
//!
//! Safety guarantees:
//! - Strict Ed25519 signature verification via `ed25519-dalek` (`verify_strict`).
//! - Safe ZIP extraction rejecting zip-slip, symlinks, duplicate collisions, and zip bombs.
//! - Path constraints rejecting overlapping install/data roots, symlinks, roots, and traversal.
//! - Strict numeric `major.minor.patch` version ordering preventing downgrades unless forced.
//! - Explicit user consent before mutating an installation.
//! - Atomic staging, timestamped backups, automatic rollback, and `ROLLBACK-FAILED.txt` markers.
//! - Legacy `.NET` install detection and backup migration while retaining user data.

pub mod archive;
pub mod cli;
pub mod consent;
pub mod engine;
#[cfg(any(windows, test))]
mod enrollment;
pub mod error;
pub mod feed;
mod handoff;
pub mod hash;
pub mod layout;
pub mod package_store;
pub mod path_guard;
mod reopen;
pub mod signature;
pub mod time;
pub mod transaction;
pub mod version;
pub mod windows_ui;

pub use archive::{RawZipEntryInfo, inspect_zip_entry_attributes};
pub use cli::run_cli_with_controller;
pub use consent::{
    CloseTarget, ConsentPrompt, NoopProcessController, ProcessController, ReopenPlan,
    SystemProcessController, find_unapproved_targets, merge_close_targets, scan_close_targets,
    stop_close_targets,
};
pub use engine::{
    CheckOutcome, EngineConfig, LocalInstallOptions, LocalInstallReport, OtaEngine, OtaStage,
    OtaStatus, ProgressEvent, UninstallOptions, UninstallReport, UpdateOptions,
};
pub use error::{Result, UpdaterError};
pub use feed::{
    ChannelFeed, DeltaAsset, DeltaPlan, FeedAssetBase, FeedSource, FeedTransport, FileManifest,
    FullAsset, HealthCheckReport, InstalledRelease, LastCheckReport, LastUpdateReport,
    LocalOnlyTransport, SelectedPackage,
};
pub use layout::{
    ACTIVE_VERSION_POINTER_FILE, DistributionMode, WINDOWS_LEGACY_DOTNET_MARKERS,
    WINDOWS_OPTIONAL_RUST_EXECUTABLES, WINDOWS_RUST_EXECUTABLES, resolve_version_pinned_subdir,
};
pub use package_store::{
    PackageInstallResult, PackageStore, PackageTrustPolicy, PackageTrustReport, ValidationIssue,
};
pub use signature::EMBEDDED_PUBLIC_KEY_HEX;
pub use transaction::{DeltaBackupRecord, ExistingInstall, RecoveryReport, UpdateLock};
pub use version::{OtaVersion, UpdateDecision};
pub use windows_ui::{
    InstallerApp, InstallerUiConfig, InstallerUiOptions, InstallerViewState, WizardPhase,
    run_windows_ui, run_windows_ui_with_options,
};
