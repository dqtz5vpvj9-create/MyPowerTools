use std::path::PathBuf;

use thiserror::Error;

pub type Result<T> = std::result::Result<T, UpdaterError>;

#[derive(Debug, Error)]
pub enum UpdaterError {
    #[error("invalid argument: {0}")]
    InvalidArgument(String),

    #[error("unsafe path rejected: {0}")]
    UnsafePath(String),

    #[error("invalid version '{0}': expected numeric major.minor.patch")]
    InvalidVersion(String),

    #[error("downgrade blocked: installed {current}, target {target} (pass --force to override)")]
    DowngradeBlocked { current: String, target: String },

    #[error("feed validation failed: {0}")]
    InvalidFeed(String),

    #[error("manifest validation failed: {0}")]
    InvalidManifest(String),

    #[error("signature verification failed: {0}")]
    InvalidSignature(String),

    #[error("unsigned feed rejected: {0}")]
    UnsignedFeedRejected(String),

    #[error("integrity check failed for {path}: {detail}")]
    IntegrityMismatch { path: String, detail: String },

    #[error("archive error: {0}")]
    Archive(String),

    #[error("consent rejected: {0}")]
    ConsentDeclined(String),

    #[error("process shutdown failed: {0}")]
    ProcessStopFailed(String),

    #[error("network downloads are disabled in offline updater mode: {0}")]
    NetworkDisabled(String),

    #[error("unsupported feed source: {0}")]
    UnsupportedSource(String),

    #[error("resource not found: {0}")]
    NotFound(PathBuf),

    #[error("another update or install operation holds the lock: {0}")]
    Locked(PathBuf),

    #[error("package trust failed: {0}")]
    UntrustedPackage(String),

    #[error("health check failed: {0}")]
    HealthCheckFailed(String),

    #[error("install/update failed and rolled back cleanly: {0}")]
    RolledBack(String),

    #[error(
        "install/update failed ({cause}) AND rollback failed ({rollback}); manual recovery required using {recovery_hint}"
    )]
    RollbackFailed {
        cause: String,
        rollback: String,
        recovery_hint: String,
    },

    #[error("UI error: {0}")]
    Ui(String),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
}
