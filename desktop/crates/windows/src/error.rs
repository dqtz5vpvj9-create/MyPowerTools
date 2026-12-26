//! Typed errors produced by `mpt-windows` operations.

use std::fmt;

/// Error returned by native Windows platform helpers before conversion into `anyhow::Error`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlatformError {
    /// The requested operation is unavailable on this platform.
    Unsupported(&'static str),
    /// Caller-supplied input failed validation.
    Validation(String),
    /// A hotkey gesture or identifier conflicted with an existing registration.
    Conflict(String),
    /// A Win32 API call failed with an OS error code.
    Os {
        operation: &'static str,
        code: u32,
        message: String,
    },
    /// The underlying worker thread or endpoint is closed.
    Closed(&'static str),
    /// A bounded wait elapsed before the operation completed.
    Timeout(&'static str),
    /// A wire frame or serialized payload was invalid.
    Protocol(String),
}

impl PlatformError {
    /// Constructs a [`PlatformError::Os`] with a deterministic formatted error message.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn os(operation: &'static str, code: u32) -> Self {
        Self::Os {
            operation,
            code,
            message: format!("Win32 error {code} (0x{code:08X})"),
        }
    }

    /// Returns the raw Win32 error code when this error originated from an OS call.
    pub fn os_code(&self) -> Option<u32> {
        match self {
            Self::Os { code, .. } => Some(*code),
            _ => None,
        }
    }
}

impl fmt::Display for PlatformError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported(msg) => f.write_str(msg),
            Self::Validation(msg) => f.write_str(msg),
            Self::Conflict(msg) => f.write_str(msg),
            Self::Os {
                operation, message, ..
            } => write!(f, "{operation} failed: {message}"),
            Self::Closed(msg) => f.write_str(msg),
            Self::Timeout(msg) => f.write_str(msg),
            Self::Protocol(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for PlatformError {}
