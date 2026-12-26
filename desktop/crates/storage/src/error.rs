//! Error types and protocol error codes for `mpt-storage`.

use std::fmt;
use std::io;
use std::path::PathBuf;

/// Error code matching `MyPowerTools.Protocol.MptErrorCodes.SettingsConflict`.
pub const ERROR_CODE_SETTINGS_CONFLICT: &str = "MPT_SETTINGS_CONFLICT";
/// Error code matching `MyPowerTools.Protocol.MptErrorCodes.ValidationFailed`.
pub const ERROR_CODE_VALIDATION_FAILED: &str = "MPT_VALIDATION_FAILED";
/// Error code matching `MyPowerTools.Protocol.MptErrorCodes.NotFound`.
pub const ERROR_CODE_NOT_FOUND: &str = "MPT_NOT_FOUND";

/// Convenience result alias for storage operations.
pub type Result<T> = std::result::Result<T, StorageError>;

/// Errors returned by synchronous storage operations.
#[derive(Debug)]
pub enum StorageError {
    /// Underlying filesystem error.
    Io {
        path: Option<PathBuf>,
        source: io::Error,
    },
    /// JSON serialization or deserialization error.
    Json {
        path: Option<PathBuf>,
        source: serde_json::Error,
    },
    /// Structurally invalid persisted or caller-supplied data.
    InvalidData {
        path: Option<PathBuf>,
        message: String,
    },
    /// Optimistic concurrency conflict matching `SettingsConflictException`.
    SettingsConflict {
        module_id: String,
        current_revision: u64,
        expected_revision: u64,
    },
    /// Requested rollback backup file or directory does not exist.
    BackupNotFound { path: PathBuf },
    /// Existing file could not be parsed; its original bytes were left untouched
    /// (and optionally copied to `preserved_to`).
    CorruptData {
        path: PathBuf,
        preserved_to: Option<PathBuf>,
        message: String,
    },
    /// Parameter is outside its valid bounds.
    OutOfRange { message: String },
    /// Migration failed; `rolled_back` reports whether the pre-migration backup
    /// was cleanly restored.
    Migration {
        backup_id: String,
        rolled_back: bool,
        message: String,
    },
}

impl StorageError {
    /// Construct an I/O error associated with a path.
    pub fn io(path: impl Into<PathBuf>, source: io::Error) -> Self {
        Self::Io {
            path: Some(path.into()),
            source,
        }
    }

    /// Construct a JSON error associated with a path.
    pub fn json(path: impl Into<PathBuf>, source: serde_json::Error) -> Self {
        Self::Json {
            path: Some(path.into()),
            source,
        }
    }

    /// Construct an `InvalidData` error associated with a path.
    pub fn invalid_data(path: impl Into<PathBuf>, message: impl Into<String>) -> Self {
        Self::InvalidData {
            path: Some(path.into()),
            message: message.into(),
        }
    }

    /// Construct an `InvalidData` error without a specific path.
    pub fn invalid_input(message: impl Into<String>) -> Self {
        Self::InvalidData {
            path: None,
            message: message.into(),
        }
    }

    /// Return the corresponding MyPowerTools protocol error code, if any.
    pub fn error_code(&self) -> Option<&'static str> {
        match self {
            Self::SettingsConflict { .. } => Some(ERROR_CODE_SETTINGS_CONFLICT),
            Self::InvalidData { .. } | Self::OutOfRange { .. } => {
                Some(ERROR_CODE_VALIDATION_FAILED)
            }
            Self::BackupNotFound { .. } => Some(ERROR_CODE_NOT_FOUND),
            Self::Io { .. }
            | Self::Json { .. }
            | Self::CorruptData { .. }
            | Self::Migration { .. } => None,
        }
    }
}

impl fmt::Display for StorageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io {
                path: Some(path),
                source,
            } => write!(f, "I/O error at '{}': {source}", path.display()),
            Self::Io { path: None, source } => write!(f, "I/O error: {source}"),
            Self::Json {
                path: Some(path),
                source,
            } => write!(f, "JSON error at '{}': {source}", path.display()),
            Self::Json { path: None, source } => write!(f, "JSON error: {source}"),
            Self::InvalidData {
                path: Some(path),
                message,
            } => write!(f, "invalid data at '{}': {message}", path.display()),
            Self::InvalidData {
                path: None,
                message,
            } => write!(f, "invalid data: {message}"),
            Self::SettingsConflict {
                module_id,
                current_revision,
                expected_revision,
            } => write!(
                f,
                "{ERROR_CODE_SETTINGS_CONFLICT}: {module_id} current revision is {current_revision}, expected {expected_revision}."
            ),
            Self::BackupNotFound { path } => {
                write!(f, "backup was not found at '{}'.", path.display())
            }
            Self::CorruptData {
                path,
                preserved_to,
                message,
            } => match preserved_to {
                Some(copy) => write!(
                    f,
                    "corrupt data at '{}' (preserved copy at '{}'): {message}",
                    path.display(),
                    copy.display()
                ),
                None => write!(
                    f,
                    "corrupt data at '{}' (bytes left untouched): {message}",
                    path.display()
                ),
            },
            Self::OutOfRange { message } => write!(f, "argument out of range: {message}"),
            Self::Migration {
                backup_id,
                rolled_back,
                message,
            } => write!(
                f,
                "migration failed (backup '{backup_id}', rolled_back={rolled_back}): {message}"
            ),
        }
    }
}

impl std::error::Error for StorageError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Json { source, .. } => Some(source),
            Self::InvalidData { .. }
            | Self::SettingsConflict { .. }
            | Self::BackupNotFound { .. }
            | Self::CorruptData { .. }
            | Self::OutOfRange { .. }
            | Self::Migration { .. } => None,
        }
    }
}

impl From<io::Error> for StorageError {
    fn from(source: io::Error) -> Self {
        Self::Io { path: None, source }
    }
}

impl From<serde_json::Error> for StorageError {
    fn from(source: serde_json::Error) -> Self {
        Self::Json { path: None, source }
    }
}
