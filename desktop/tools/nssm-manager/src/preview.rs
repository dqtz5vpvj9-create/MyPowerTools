//! Deterministic change preview, risk classification, and two-step approval key
//! computation matching `NssmManager.Tool/NssmManagerViewModel.cs`.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::crypto::sha256_hex_upper;
use crate::models::NssmServiceConfiguration;
use crate::validation::validate_configuration_detailed;

/// Fields whose modification requires explicit impact confirmation before submission.
/// Matches `NssmManagerViewModel.RiskConfirmationFields` (camelCase JSON wire names).
pub const RISK_CONFIRMATION_FIELDS: &[&str] = &[
    "application",
    "appParameters",
    "appDirectory",
    "serviceAccount",
    "interactive",
    "startupType",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FieldDiff {
    pub field: String,
    pub before: String,
    pub after: String,
    pub high_risk: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ValidationPreview {
    pub valid: bool,
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
    pub requires_risk_confirmation: bool,
    pub changes: Vec<FieldDiff>,
    pub impact_text: String,
    pub approval_key: String,
}

/// Returns true when the draft changes the account, ImagePath inputs, startup/type, or rotates password.
pub fn requires_risk_confirmation(
    before: Option<&NssmServiceConfiguration>,
    after: &NssmServiceConfiguration,
    rotates_password: bool,
) -> bool {
    if rotates_password {
        return true;
    }
    let default_cfg = NssmServiceConfiguration::default();
    let baseline = before.unwrap_or(&default_cfg);
    let old_val = serde_json::to_value(baseline).unwrap_or(Value::Null);
    let new_val = serde_json::to_value(after).unwrap_or(Value::Null);
    RISK_CONFIRMATION_FIELDS.iter().any(|field| {
        let old_json = old_val
            .get(*field)
            .map(Value::to_string)
            .unwrap_or_else(|| "null".to_string());
        let new_json = new_val
            .get(*field)
            .map(Value::to_string)
            .unwrap_or_else(|| "null".to_string());
        old_json != new_json
    })
}

/// Computes field-by-field JSON differences in wire format.
pub fn configuration_diff(
    before: &NssmServiceConfiguration,
    after: &NssmServiceConfiguration,
) -> Vec<FieldDiff> {
    let old_val = serde_json::to_value(before).unwrap_or(Value::Null);
    let new_val = serde_json::to_value(after).unwrap_or(Value::Null);
    let (Some(old_map), Some(new_map)) = (old_val.as_object(), new_val.as_object()) else {
        return Vec::new();
    };
    let mut diffs = Vec::new();
    for (key, after_v) in new_map {
        let before_s = old_map
            .get(key)
            .map(Value::to_string)
            .unwrap_or_else(|| "null".to_string());
        let after_s = after_v.to_string();
        if before_s != after_s {
            diffs.push(FieldDiff {
                high_risk: RISK_CONFIRMATION_FIELDS.iter().any(|f| f == key),
                field: key.clone(),
                before: before_s,
                after: after_s,
            });
        }
    }
    diffs
}

pub fn format_configuration_diff(
    before: &NssmServiceConfiguration,
    after: &NssmServiceConfiguration,
) -> String {
    let diffs = configuration_diff(before, after);
    if diffs.is_empty() {
        return "草稿与当前配置一致。".to_string();
    }
    diffs
        .iter()
        .map(|d| {
            let tag = if d.high_risk { " [高风险]" } else { "" };
            format!("{}{tag}: {} → {}", d.field, d.before, d.after)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Computes the uppercase SHA-256 approval key binding an operation to the exact draft/service name.
/// Matches `NssmManagerViewModel.ApprovalKey`.
pub fn approval_key(
    operation: &str,
    service_name: &str,
    draft: Option<&NssmServiceConfiguration>,
) -> String {
    let payload = match draft {
        Some(cfg) => {
            let serialized = serde_json::to_string(cfg).unwrap_or_default();
            format!("{operation}\n{serialized}")
        }
        None => format!("{operation}\n{service_name}"),
    };
    sha256_hex_upper(payload.as_bytes())
}

/// Formats the Chinese impact preview for high-risk operations.
pub fn prepare_impact(
    operation: &str,
    service_name: &str,
    current_image_path: Option<&str>,
    before: Option<&NssmServiceConfiguration>,
    draft: Option<&NssmServiceConfiguration>,
    rotates_password: bool,
) -> String {
    match operation {
        "delete" | "nssm-manager.remove" => format!(
            "删除服务：{service_name}\n受影响服务：{service_name}\n将删除：SCM 服务定义与 HKLM\\SYSTEM\\CurrentControlSet\\Services\\{service_name}\\Parameters 子树（含全部 NSSM 配置）。\n可回滚：否。界面不提供撤销入口，删除后只能手工重建服务与配置。"
        ),
        "migrate" | "nssm-manager.migrate" => format!(
            "迁移服务：{service_name}\n受影响服务：{service_name}\n当前 ImagePath：{}\n目标宿主：nssm-manager.exe\n将改动：SCM ImagePath 与宿主；执行前保存 SCM 配置、完整 Parameters 树和服务状态快照。\n可回滚：是。失败时自动回滚，也可随时点击「恢复迁移快照」。",
            current_image_path.unwrap_or("（未知）")
        ),
        "rollback" | "nssm-manager.rollback" => format!(
            "回滚服务：{service_name}\n受影响服务：{service_name}\n将恢复：迁移快照中的 SCM 配置、ImagePath、完整 Parameters 树及迁移前服务状态。\n可回滚：回滚本身把宿主恢复为迁移前状态；再次迁移需要重新确认。"
        ),
        _ => {
            let default_cfg = NssmServiceConfiguration::default();
            let base = before.unwrap_or(&default_cfg);
            let mut text = match draft {
                Some(after) => format_configuration_diff(base, after),
                None => "草稿与当前配置一致。".to_string(),
            };
            if rotates_password {
                text.push_str(
                    "\n服务账户密码将被更新（密码不进入预览、状态、日志、命令行或临时文件，仅通过受保护管道传递）。",
                );
            }
            text
        }
    }
}

/// Runs validation and builds a full preview against an optional baseline configuration.
pub fn validate_and_preview(
    operation: &str,
    before: Option<&NssmServiceConfiguration>,
    after: &NssmServiceConfiguration,
    rotates_password: bool,
) -> ValidationPreview {
    let (errors, warnings) = validate_configuration_detailed(after);
    let default_cfg = NssmServiceConfiguration::default();
    let baseline = before.unwrap_or(&default_cfg);
    let changes = configuration_diff(baseline, after);
    let needs_confirm = requires_risk_confirmation(before, after, rotates_password);
    let impact_text = prepare_impact(
        operation,
        &after.name,
        None,
        before,
        Some(after),
        rotates_password,
    );
    let key = approval_key(operation, &after.name, Some(after));
    ValidationPreview {
        valid: errors.is_empty(),
        errors,
        warnings,
        requires_risk_confirmation: needs_confirm,
        changes,
        impact_text,
        approval_key: key,
    }
}
