use std::fmt;

use crate::redact::redact_secrets;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostError {
    InvalidArgument(String),
    PolicyViolation(String),
    OriginNotAllowed(String),
    PrivilegeDenied(String),
    ExternalFallbackDenied(String),
    InstanceNotFound(String),
    Unavailable(String),
    Protocol(String),
    CloudLogin(String),
    Process(String),
    Io(String),
}

impl HostError {
    pub fn phase(&self) -> &'static str {
        match self {
            Self::InvalidArgument(_) => "invalid-argument",
            Self::PolicyViolation(_) => "policy-violation",
            Self::OriginNotAllowed(_) => "origin-not-allowed",
            Self::PrivilegeDenied(_) => "privilege-denied",
            Self::ExternalFallbackDenied(_) => "external-fallback-denied",
            Self::InstanceNotFound(_) => "instance-not-found",
            Self::Unavailable(_) => "runtime-missing",
            Self::Protocol(_) => "protocol-error",
            Self::CloudLogin(_) => "cloud-login-failed",
            Self::Process(_) => "process-error",
            Self::Io(_) => "io-error",
        }
    }

    pub fn message(&self) -> String {
        let raw = match self {
            Self::InvalidArgument(msg)
            | Self::PolicyViolation(msg)
            | Self::OriginNotAllowed(msg)
            | Self::PrivilegeDenied(msg)
            | Self::ExternalFallbackDenied(msg)
            | Self::InstanceNotFound(msg)
            | Self::Unavailable(msg)
            | Self::Protocol(msg)
            | Self::CloudLogin(msg)
            | Self::Process(msg)
            | Self::Io(msg) => msg.as_str(),
        };
        bound_message(&redact_secrets(raw), 1024)
    }

    pub fn invalid_argument(msg: impl Into<String>) -> Self {
        Self::InvalidArgument(redact_secrets(&msg.into()))
    }

    pub fn policy_violation(msg: impl Into<String>) -> Self {
        Self::PolicyViolation(redact_secrets(&msg.into()))
    }

    pub fn origin_not_allowed(msg: impl Into<String>) -> Self {
        Self::OriginNotAllowed(redact_secrets(&msg.into()))
    }

    pub fn privilege_denied(msg: impl Into<String>) -> Self {
        Self::PrivilegeDenied(redact_secrets(&msg.into()))
    }

    pub fn external_fallback_denied(msg: impl Into<String>) -> Self {
        Self::ExternalFallbackDenied(redact_secrets(&msg.into()))
    }

    pub fn instance_not_found(msg: impl Into<String>) -> Self {
        Self::InstanceNotFound(redact_secrets(&msg.into()))
    }

    pub fn unavailable(msg: impl Into<String>) -> Self {
        Self::Unavailable(redact_secrets(&msg.into()))
    }

    pub fn protocol(msg: impl Into<String>) -> Self {
        Self::Protocol(redact_secrets(&msg.into()))
    }

    pub fn cloud_login(msg: impl Into<String>) -> Self {
        Self::CloudLogin(redact_secrets(&msg.into()))
    }

    pub fn process(msg: impl Into<String>) -> Self {
        Self::Process(redact_secrets(&msg.into()))
    }
}

impl fmt::Display for HostError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message())
    }
}

impl std::error::Error for HostError {}

impl From<std::io::Error> for HostError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(redact_secrets(&err.to_string()))
    }
}

pub(crate) fn bound_message(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    text.chars().take(max_chars).collect()
}
