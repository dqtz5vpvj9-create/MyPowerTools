//! Wire v1 shapes, constants, error codes, and states for `/mpt-control/v1`.
//!
//! Frozen by `docs/mobile-ux/REMOTE_CONTROL_CONTRACT.md` and compatible with Android
//! `MobileToolControlWire`.

use std::net::IpAddr;

use serde_json::{Value, json};

use crate::redaction::bound_text;

pub const MODULE_ID: &str = "remote-tool-gateway";
pub const DEFAULT_PORT: u16 = 49541;
pub const FILE_TRANSFER_PORT: u16 = 47165;

pub const PREFIX: &str = "/mpt-control/v1";
pub const CATALOG_PATH: &str = "/mpt-control/v1/catalog";
pub const INVOCATIONS_PATH: &str = "/mpt-control/v1/invocations";

pub const MAX_REQUEST_BYTES: usize = 64 * 1024;
pub const MAX_HEADER_BYTES: usize = 16 * 1024;
pub const MAX_HEADER_COUNT: usize = 64;
pub const MAX_PATH_LENGTH: usize = 512;
pub const MAX_INVOCATION_ID_LENGTH: usize = 64;
pub const MAX_COMMAND_ID_LENGTH: usize = 200;
pub const MAX_SUMMARY_LENGTH: usize = 4000;
pub const MAX_MESSAGE_LENGTH: usize = 2000;
pub const MAX_ERROR_DETAILS_CHARS: usize = 8000;
pub const MAX_TEXT_LENGTH: usize = 400;
pub const MAX_CATALOG_TOOLS: usize = 500;
pub const MAX_CATALOG_COMMANDS: usize = 2000;
pub const MAX_DEVICE_NAME_LENGTH: usize = 120;
pub const MAX_GRANTS: usize = 64;
pub const MAX_COMMANDS_PER_GRANT: usize = 400;
pub const MAX_INVOCATION_RECORDS: usize = 200;
pub const MAX_AUDIT_ENTRIES: usize = 500;

/// Exact wire v1 error codes.
pub mod error_codes {
    pub const BAD_REQUEST: &str = "bad-request";
    pub const UNAUTHORIZED: &str = "unauthorized";
    pub const FORBIDDEN: &str = "forbidden";
    pub const FORBIDDEN_PEER: &str = "forbidden-peer";
    pub const NOT_FOUND: &str = "not-found";
    pub const METHOD_NOT_ALLOWED: &str = "method-not-allowed";
    pub const COMMAND_NOT_AUTHORIZED: &str = "command-not-authorized";
    pub const COMMAND_NOT_FOUND: &str = "command-not-found";
    pub const ELEVATION_NOT_ALLOWED: &str = "elevation-not-allowed";
    pub const UNSUPPORTED_CONFIRMATION: &str = "unsupported-confirmation";
    pub const INVOCATION_EXISTS: &str = "invocation-exists";
    pub const CONFIRMATION_NOT_CLAIMED: &str = "confirmation-not-claimed";
    pub const CONFIRMATION_ALREADY_CLAIMED: &str = "confirmation-already-claimed";
    pub const CANCEL_UNCONFIRMED: &str = "cancel-unconfirmed";
    pub const HOST_STREAM_ENDED: &str = "host-stream-ended";
    pub const UNSUPPORTED_INVOCATION_SCOPE: &str = "unsupported-invocation-scoped-execution";
    pub const INVOCATION_NOT_CANCELLABLE: &str = "invocation-not-cancellable";
    pub const PAYLOAD_TOO_LARGE: &str = "payload-too-large";
    pub const BUSY: &str = "busy";
    pub const HOST_UNAVAILABLE: &str = "host-unavailable";
    pub const LISTENER_UNAVAILABLE: &str = "listener-unavailable";
    pub const INTERNAL_ERROR: &str = "internal-error";
}

/// Exact wire v1 invocation states.
pub mod states {
    pub const ACCEPTED: &str = "accepted";
    pub const AWAITING_CONFIRMATION: &str = "awaiting-confirmation";
    pub const CLAIMED: &str = "claimed";
    pub const CANCELLING: &str = "cancelling";
    pub const RUNNING: &str = "running";
    pub const SUCCEEDED: &str = "succeeded";
    pub const FAILED: &str = "failed";
    pub const CANCELLED: &str = "cancelled";
    pub const REJECTED: &str = "rejected";
    pub const PERMISSION_REQUIRED: &str = "permission-required";
}

/// Exact local module command IDs from `package/commands.index.json`.
pub mod commands {
    pub const INSPECT: &str = "remote-tool-gateway.inspect";
    pub const LISTENER_START: &str = "remote-tool-gateway.listener.start";
    pub const LISTENER_STOP: &str = "remote-tool-gateway.listener.stop";
    pub const GRANT_CREATE: &str = "remote-tool-gateway.grant.create";
    pub const GRANT_UPDATE: &str = "remote-tool-gateway.grant.update";
    pub const GRANT_REVOKE: &str = "remote-tool-gateway.grant.revoke";
    pub const GRANT_CODE: &str = "remote-tool-gateway.grant.code";
    pub const CONFIRMATION_CLAIM: &str = "remote-tool-gateway.confirmation.claim";
    pub const CONFIRMATION_RESOLVE: &str = "remote-tool-gateway.confirmation.resolve";
}

pub fn error_body(code: &str, message: &str) -> String {
    json!({
        "error": {
            "code": code,
            "message": bound_text(message, MAX_MESSAGE_LENGTH),
        }
    })
    .to_string()
}

pub fn is_safe_id(value: &str, max_len: usize) -> bool {
    !value.is_empty()
        && value.len() <= max_len
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlCommandParameter {
    pub id: String,
    pub label: String,
    pub param_type: String,
    pub required: bool,
    pub default_value: String,
}

impl ControlCommandParameter {
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "label": self.label,
            "type": self.param_type,
            "required": self.required,
            "defaultValue": self.default_value,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlInvocationResult {
    pub invocation_id: String,
    pub state: String,
    pub summary: String,
    pub log_cursor: String,
    pub error_code: String,
    pub error_message: String,
    pub retryable: bool,
    pub error_details: Option<Value>,
}

impl ControlInvocationResult {
    pub fn to_json(&self) -> Value {
        json!({
            "invocationId": self.invocation_id,
            "state": self.state,
            "summary": self.summary,
            "logCursor": self.log_cursor,
            "errorCode": self.error_code,
            "errorMessage": self.error_message,
            "retryable": self.retryable,
            "errorDetails": self.error_details.clone().unwrap_or(Value::Null),
        })
    }

    pub fn to_describe_json(&self) -> Value {
        json!({
            "invocationId": self.invocation_id,
            "state": self.state,
            "summary": self.summary,
            "logCursor": self.log_cursor,
            "errorCode": self.error_code,
            "errorMessage": self.error_message,
            "retryable": self.retryable,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlInvocation {
    pub invocation_id: String,
    pub command_id: String,
    pub state: String,
    pub message: String,
    pub terminal: bool,
    pub result: ControlInvocationResult,
}

impl ControlInvocation {
    pub fn to_json(&self) -> Value {
        json!({
            "invocationId": self.invocation_id,
            "commandId": self.command_id,
            "state": self.state,
            "message": self.message,
            "terminal": self.terminal,
            "result": self.result.to_json(),
        })
    }
}

#[derive(Debug, Clone)]
pub struct ControlRequest {
    pub method: String,
    pub path: String,
    pub authorization: String,
    pub body: String,
    pub remote_address: IpAddr,
}

#[derive(Debug, Clone)]
pub struct ControlResponse {
    pub status_code: u16,
    pub body: String,
}

impl ControlResponse {
    pub fn json(status_code: u16, body: String) -> Self {
        Self { status_code, body }
    }

    pub fn json_value(status_code: u16, value: &Value) -> Self {
        Self {
            status_code,
            body: value.to_string(),
        }
    }

    pub fn error(status_code: u16, code: &str, message: &str) -> Self {
        Self {
            status_code,
            body: error_body(code, message),
        }
    }
}

pub fn normalize_state(state: &str) -> String {
    match state.trim().to_ascii_lowercase().as_str() {
        "succeeded" | "success" | "ready" | "completed" | "ok" => states::SUCCEEDED.to_owned(),
        "cancelled" | "canceled" => states::CANCELLED.to_owned(),
        "permission-required" => states::PERMISSION_REQUIRED.to_owned(),
        "failed" | "error" | "timeout" => states::FAILED.to_owned(),
        "running" | "executing" | "started" => states::RUNNING.to_owned(),
        "accepted" | "pending" | "queued" => states::ACCEPTED.to_owned(),
        "" => states::FAILED.to_owned(),
        other => other.to_owned(),
    }
}

pub fn derived_error_code(state: &str) -> &'static str {
    match normalize_state(state).as_str() {
        states::SUCCEEDED => "",
        states::CANCELLED => "cancelled",
        states::PERMISSION_REQUIRED => "permission-required",
        _ => "command.failed",
    }
}
