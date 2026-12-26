//! Typed errors and shared status codes for `mpt-macos`.
//!
//! Notification status codes mirror legacy `MptMacNative.mm` / `MacNative.cs` so callers
//! moving from the .NET platform layer keep identical classification semantics.

use std::fmt;

/// Native notification status codes matching legacy `MptMacNative.mm`.
pub mod notification_code {
    pub const OK: i32 = 0;
    pub const OS_UNSUPPORTED: i32 = -1;
    pub const NO_BUNDLE: i32 = 2;
    pub const UNAVAILABLE: i32 = 3;
    pub const PERMISSION_DENIED: i32 = 4;
    pub const DELIVERY_FAILED: i32 = 5;
    pub const TIMED_OUT: i32 = 6;
}

/// Errors produced by `mpt-macos` operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MacError {
    /// Operation requires macOS (13.0+) and was invoked on another OS.
    UnsupportedPlatform {
        feature: &'static str,
        message: String,
    },
    /// Running macOS version is older than the minimum supported 13.0.
    UnsupportedOsVersion {
        found: (usize, usize, usize),
        minimum: (usize, usize, usize),
    },
    /// Caller supplied invalid input (gesture, label, URI, payload, etc.).
    Validation(String),
    /// Conflicting resource (for example a global hotkey gesture already bound).
    Conflict(String),
    /// Service or handle has already been disposed / stopped.
    Disposed(String),
    /// Required macOS permission (Accessibility or Notifications) is not granted.
    PermissionRequired {
        permission: &'static str,
        message: String,
    },
    /// Calling process lacks an application bundle identifier (`Info.plist`).
    NoBundleIdentity(String),
    /// Requested clipboard image is absent.
    NoClipboardImage,
    /// Native framework call returned an unexpected status or null object.
    NativeFailure {
        operation: &'static str,
        code: Option<i32>,
        message: String,
    },
    /// Asynchronous operation exceeded its deadline.
    TimedOut {
        operation: &'static str,
        message: String,
    },
    /// Process execution or filesystem operation failed.
    Io(String),
    /// JSON parsing or serialization failed.
    Serialization(String),
}

impl MacError {
    /// Creates an [`MacError::UnsupportedPlatform`] for the given capability name.
    pub fn unsupported_platform(feature: &'static str, message: impl Into<String>) -> Self {
        Self::UnsupportedPlatform {
            feature,
            message: message.into(),
        }
    }

    /// Creates a [`MacError::NativeFailure`] without an OSStatus code.
    pub fn native(operation: &'static str, message: impl Into<String>) -> Self {
        Self::NativeFailure {
            operation,
            code: None,
            message: message.into(),
        }
    }

    /// Creates a [`MacError::NativeFailure`] with an explicit OSStatus or native code.
    pub fn native_code(operation: &'static str, code: i32, message: impl Into<String>) -> Self {
        Self::NativeFailure {
            operation,
            code: Some(code),
            message: message.into(),
        }
    }

    /// Machine-readable state string matching legacy `MyPowerTools.Platform.Mac` results.
    pub fn state_code(&self) -> &'static str {
        match self {
            Self::UnsupportedPlatform { .. } | Self::UnsupportedOsVersion { .. } => "unsupported",
            Self::Validation(_) => "validation-failed",
            Self::Conflict(_) => "conflict",
            Self::Disposed(_) => "disposed",
            Self::PermissionRequired { .. } => "permission-required",
            Self::NoBundleIdentity(_) => "no-bundle",
            Self::NoClipboardImage => "no-image",
            Self::NativeFailure { .. } => "failed",
            Self::TimedOut { .. } => "timed-out",
            Self::Io(_) | Self::Serialization(_) => "failed",
        }
    }
}

impl fmt::Display for MacError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedPlatform { feature, message } => {
                write!(f, "{feature}: {message}")
            }
            Self::UnsupportedOsVersion { found, minimum } => write!(
                f,
                "macOS {}.{}.{} is below the minimum supported version {}.{}.{}",
                found.0, found.1, found.2, minimum.0, minimum.1, minimum.2
            ),
            Self::Validation(msg)
            | Self::Conflict(msg)
            | Self::Disposed(msg)
            | Self::NoBundleIdentity(msg)
            | Self::Io(msg)
            | Self::Serialization(msg) => f.write_str(msg),
            Self::PermissionRequired {
                permission,
                message,
            } => write!(f, "{permission} permission required: {message}"),
            Self::NoClipboardImage => f.write_str("No image is available in the clipboard."),
            Self::NativeFailure {
                operation,
                code: Some(code),
                message,
            } => write!(f, "{operation} failed (code {code}): {message}"),
            Self::NativeFailure {
                operation,
                code: None,
                message,
            } => write!(f, "{operation} failed: {message}"),
            Self::TimedOut { operation, message } => {
                write!(f, "{operation} timed out: {message}")
            }
        }
    }
}

impl std::error::Error for MacError {}

impl From<std::io::Error> for MacError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err.to_string())
    }
}

impl From<serde_json::Error> for MacError {
    fn from(err: serde_json::Error) -> Self {
        Self::Serialization(err.to_string())
    }
}

/// Standard operation result returned by launchd and broker-style services.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct OperationResult {
    pub success: bool,
    pub state: String,
    pub message: String,
    pub rollback_id: Option<String>,
}

impl OperationResult {
    pub fn ok(state: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            success: true,
            state: state.into(),
            message: message.into(),
            rollback_id: None,
        }
    }

    pub fn fail(state: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            success: false,
            state: state.into(),
            message: message.into(),
            rollback_id: None,
        }
    }
}

/// Standard status record for launchd autostart entries and managed agents.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ServiceStatus {
    pub name: String,
    pub state: String,
    pub detail: String,
}

impl ServiceStatus {
    pub fn new(
        name: impl Into<String>,
        state: impl Into<String>,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            state: state.into(),
            detail: detail.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_state_codes_match_legacy_contract() {
        assert_eq!(
            MacError::unsupported_platform("tray", "requires macOS").state_code(),
            "unsupported"
        );
        assert_eq!(
            MacError::Validation("bad".into()).state_code(),
            "validation-failed"
        );
        assert_eq!(MacError::Conflict("dup".into()).state_code(), "conflict");
        assert_eq!(MacError::Disposed("closed".into()).state_code(), "disposed");
        assert_eq!(
            MacError::PermissionRequired {
                permission: "accessibility",
                message: "denied".into()
            }
            .state_code(),
            "permission-required"
        );
        assert_eq!(MacError::NoClipboardImage.state_code(), "no-image");
        assert_eq!(
            MacError::native_code("RegisterEventHotKey", -9878, "exists").state_code(),
            "failed"
        );
        assert_eq!(
            MacError::TimedOut {
                operation: "notify",
                message: "deadline".into()
            }
            .state_code(),
            "timed-out"
        );
    }

    #[test]
    fn error_display_includes_code_and_versions() {
        let ver = MacError::UnsupportedOsVersion {
            found: (12, 6, 1),
            minimum: (13, 0, 0),
        };
        assert_eq!(
            ver.to_string(),
            "macOS 12.6.1 is below the minimum supported version 13.0.0"
        );
        let native = MacError::native_code("RegisterEventHotKey", -9878, "already bound");
        assert_eq!(
            native.to_string(),
            "RegisterEventHotKey failed (code -9878): already bound"
        );
    }
}
