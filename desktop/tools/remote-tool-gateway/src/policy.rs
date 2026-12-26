//! Command elevation, desktop confirmation, and gateway management classification.
//!
//! Mirrors `RemoteToolGateway.Core.CommandPolicy` exactly and fails closed on unknown approval kinds.

use serde_json::{Map, Value};

use crate::dispatcher::HostCommandDescriptor;

const SUPPORTED_APPROVAL_KINDS: &[&str] = &["none", "desktop", "danger", "elevated", "broker"];
const FORBIDDEN_EXECUTION_TYPES: &[&str] = &[
    "shell",
    "cmd",
    "powershell",
    "pwsh",
    "bash",
    "sh",
    "elevate",
    "elevated",
    "sudo",
    "runas",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfirmationRequirement {
    None,
    Desktop,
    Unsupported,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfirmationDecision {
    pub requirement: ConfirmationRequirement,
    pub kind: String,
    pub reason: String,
}

impl ConfirmationDecision {
    pub fn none() -> Self {
        Self {
            requirement: ConfirmationRequirement::None,
            kind: String::new(),
            reason: String::new(),
        }
    }

    pub fn desktop(kind: &str, reason: &str) -> Self {
        Self {
            requirement: ConfirmationRequirement::Desktop,
            kind: kind.to_owned(),
            reason: reason.to_owned(),
        }
    }
}

/// Returns `true` when executing `command` requires elevated rights or broker approval.
pub fn is_elevated(command: &HostCommandDescriptor) -> bool {
    if command.requires_elevation {
        return true;
    }
    if command
        .constraints
        .iter()
        .any(|c| c.eq_ignore_ascii_case("requiresElevatedWrites"))
    {
        return true;
    }
    let Some(execution) = command.execution.as_ref() else {
        return false;
    };
    if read_bool(execution, "requiresElevatedWrites") {
        return true;
    }
    if has_constraint(execution, "requiresElevatedWrites") {
        return true;
    }
    if read_str(execution, "type").eq_ignore_ascii_case("broker.request") {
        return true;
    }
    read_str(execution, "approval").eq_ignore_ascii_case("elevated")
}

/// Returns `true` when a command manifest attempts to invoke a raw shell or direct elevation path.
pub fn is_forbidden_execution_type(command: &HostCommandDescriptor) -> bool {
    let Some(execution) = command.execution.as_ref() else {
        return false;
    };
    let exec_type = read_str(execution, "type").trim().to_ascii_lowercase();
    !exec_type.is_empty() && FORBIDDEN_EXECUTION_TYPES.contains(&exec_type.as_str())
}

/// Evaluates whether a command can run with grant authorization alone, requires explicit desktop
/// confirmation, or declares an unsupported confirmation mechanism (fail closed).
pub fn evaluate(command: &HostCommandDescriptor) -> ConfirmationDecision {
    if is_forbidden_execution_type(command) {
        let exec_type = command
            .execution
            .as_ref()
            .map(|e| read_str(e, "type").trim().to_ascii_lowercase())
            .unwrap_or_default();
        return ConfirmationDecision {
            requirement: ConfirmationRequirement::Unsupported,
            kind: format!("forbidden-execution:{exec_type}"),
            reason: format!("命令声明的执行类型（{exec_type}）不被允许通过远程网关执行。"),
        };
    }

    if let Some(execution) = command.execution.as_ref() {
        let approval = read_str(execution, "approval").trim().to_ascii_lowercase();
        match approval.as_str() {
            "" | "none" => {}
            "desktop" => {
                return ConfirmationDecision::desktop("desktop", "此操作需要在电脑上确认。");
            }
            "danger" => {
                return ConfirmationDecision::desktop(
                    "danger",
                    "此操作被标记为敏感操作，必须在电脑上确认。",
                );
            }
            "elevated" => {
                return ConfirmationDecision::desktop(
                    "elevated",
                    "此操作需要管理员权限，必须在电脑上确认。",
                );
            }
            "broker" => {
                return ConfirmationDecision::desktop("broker", "此操作需要电脑端的权限确认。");
            }
            other => {
                return ConfirmationDecision {
                    requirement: ConfirmationRequirement::Unsupported,
                    kind: format!("unsupported:{other}"),
                    reason: format!(
                        "命令声明的确认方式（{other}）无法由本机网关转发，已拒绝执行。"
                    ),
                };
            }
        }

        if read_str(execution, "type").eq_ignore_ascii_case("broker.request")
            || read_bool(execution, "brokerApprovalOnly")
        {
            return ConfirmationDecision::desktop("broker", "此操作需要电脑端的权限确认。");
        }
    }

    if is_elevated(command) {
        return ConfirmationDecision::desktop(
            "elevated",
            "此操作需要管理员权限，必须在电脑上确认。",
        );
    }

    if is_dangerous(&command.danger_level) {
        return ConfirmationDecision::desktop("danger", "此操作被标记为敏感操作，必须在电脑上确认。");
    }

    ConfirmationDecision::none()
}

pub fn is_supported_approval_kind(approval: &str) -> bool {
    approval.is_empty()
        || SUPPORTED_APPROVAL_KINDS
            .iter()
            .any(|k| k.eq_ignore_ascii_case(approval))
}

pub fn is_dangerous(danger_level: &str) -> bool {
    let lower = danger_level.to_ascii_lowercase();
    lower.contains("danger") || lower.contains("elevated") || lower.contains("sensitive")
}

/// The gateway's own authorization/management commands are strictly local-only.
pub fn is_gateway_management_command(
    command_id: &str,
    module_id: &str,
    gateway_module_id: &str,
) -> bool {
    if module_id.eq_ignore_ascii_case(gateway_module_id) {
        return true;
    }
    let prefix = format!("{gateway_module_id}.");
    command_id.len() >= prefix.len()
        && command_id.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
}

fn read_str(obj: &Map<String, Value>, key: &str) -> String {
    match obj.get(key) {
        Some(Value::String(s)) => s.clone(),
        _ => String::new(),
    }
}

fn read_bool(obj: &Map<String, Value>, key: &str) -> bool {
    match obj.get(key) {
        Some(Value::Bool(b)) => *b,
        _ => false,
    }
}

fn has_constraint(obj: &Map<String, Value>, name: &str) -> bool {
    match obj.get("constraints") {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .any(|item| item.eq_ignore_ascii_case(name)),
        _ => false,
    }
}
