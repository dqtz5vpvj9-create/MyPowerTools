//! Safety confirmation dialogs for disruptive or irreversible management actions, including rich
//! OTA closure consent details and failure retry context.

use cpui::{IconName, Ui};
use serde_json::{Map, Value, json};

use crate::model::{OtaConsentContext, format_version};

pub(crate) const CONFIRM_DIALOG_KEY: &str = "mpt-system-confirm";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ConfirmAction {
    DisableModule { id: String, title: String },
    ServiceStop { id: String, title: String },
    ServiceRestart { id: String, title: String },
    PackageRepair { id: String, title: String },
    PackageRollback { id: String, title: String },
    PackageRemove { id: String, title: String },
    OtaApply { channel: Option<String>, consent: OtaConsentContext },
}

impl ConfirmAction {
    pub(crate) fn title(&self) -> String {
        match self {
            ConfirmAction::DisableModule { title, .. } => format!("停用组件“{title}”？"),
            ConfirmAction::ServiceStop { title, .. } => format!("停止服务“{title}”？"),
            ConfirmAction::ServiceRestart { title, .. } => format!("重启服务“{title}”？"),
            ConfirmAction::PackageRepair { title, .. } => format!("修复安装包“{title}”？"),
            ConfirmAction::PackageRollback { title, .. } => format!("回滚安装包“{title}”？"),
            ConfirmAction::PackageRemove { title, .. } => format!("卸载安装包“{title}”？"),
            ConfirmAction::OtaApply { .. } => "确认应用产品更新？".to_owned(),
        }
    }

    pub(crate) fn short_label(&self) -> String {
        match self {
            ConfirmAction::DisableModule { title, .. } => format!("停用组件“{title}”"),
            ConfirmAction::ServiceStop { title, .. } => format!("停止服务“{title}”"),
            ConfirmAction::ServiceRestart { title, .. } => format!("重启服务“{title}”"),
            ConfirmAction::PackageRepair { title, .. } => format!("修复安装包“{title}”"),
            ConfirmAction::PackageRollback { title, .. } => format!("回滚安装包“{title}”"),
            ConfirmAction::PackageRemove { title, .. } => format!("卸载安装包“{title}”"),
            ConfirmAction::OtaApply { .. } => "应用产品更新".to_owned(),
        }
    }

    pub(crate) fn description(&self) -> String {
        match self {
            ConfirmAction::DisableModule { id, .. } => format!(
                "停用组件（{id}）会停止其后台任务与观察器，已保存的设置会保留，后续可随时重新启用。"
            ),
            ConfirmAction::ServiceStop { id, .. } => {
                format!("停止后台服务（{id}）会立即中断正在进行的后台处理，直到手动重新启动。")
            }
            ConfirmAction::ServiceRestart { id, .. } => {
                format!("重启后台服务（{id}）会短暂中断当前请求，并重新拉起新的服务代次。")
            }
            ConfirmAction::PackageRepair { id, .. } => {
                format!("将校验并尝试修复安装包（{id}）的完整性问题。")
            }
            ConfirmAction::PackageRollback { id, .. } => {
                format!("将把安装包（{id}）恢复到上一版本并重载相关模块，当前版本的改动可能回退。")
            }
            ConfirmAction::PackageRemove { id, .. } => {
                format!("卸载安装包（{id}）会移除该包及其关联组件文件。确认不再需要后再继续。")
            }
            ConfirmAction::OtaApply { .. } => {
                "应用更新可能会关闭正在使用安装目录的程序并在完成后重新打开。请先保存未完成的工作。"
                    .to_owned()
            }
        }
    }

    pub(crate) fn confirm_label(&self) -> &'static str {
        match self {
            ConfirmAction::DisableModule { .. } => "停用组件",
            ConfirmAction::ServiceStop { .. } => "停止服务",
            ConfirmAction::ServiceRestart { .. } => "立即重启",
            ConfirmAction::PackageRepair { .. } => "开始修复",
            ConfirmAction::PackageRollback { .. } => "确认回滚",
            ConfirmAction::PackageRemove { .. } => "确认卸载",
            ConfirmAction::OtaApply { .. } => "关闭并升级",
        }
    }

    pub(crate) fn is_danger(&self) -> bool {
        matches!(
            self,
            ConfirmAction::DisableModule { .. }
                | ConfirmAction::ServiceStop { .. }
                | ConfirmAction::PackageRollback { .. }
                | ConfirmAction::PackageRemove { .. }
                | ConfirmAction::OtaApply { .. }
        )
    }

    pub(crate) fn into_command(self) -> (String, Value) {
        match self {
            ConfirmAction::DisableModule { id, .. } => (
                "module.enable".to_owned(),
                json!({ "id": id, "enabled": false }),
            ),
            ConfirmAction::ServiceStop { id, .. } => {
                ("service.stop".to_owned(), json!({ "id": id }))
            }
            ConfirmAction::ServiceRestart { id, .. } => {
                ("service.restart".to_owned(), json!({ "id": id }))
            }
            ConfirmAction::PackageRepair { id, .. } => {
                ("package.repair".to_owned(), json!({ "id": id }))
            }
            ConfirmAction::PackageRollback { id, .. } => {
                ("package.rollback".to_owned(), json!({ "id": id }))
            }
            ConfirmAction::PackageRemove { id, .. } => {
                ("package.remove".to_owned(), json!({ "id": id }))
            }
            ConfirmAction::OtaApply { channel, consent } => {
                let mut args = Map::new();
                args.insert("confirmed".to_owned(), Value::Bool(true));
                if let Some(ch) = channel {
                    args.insert("channel".to_owned(), Value::String(ch));
                }
                args.insert("consent".to_owned(), consent.to_json());
                ("ota.apply".to_owned(), Value::Object(args))
            }
        }
    }
}

/// Active confirmation request including optional retry failure message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PendingConfirm {
    pub(crate) action: ConfirmAction,
    pub(crate) retry_error: Option<String>,
}

impl PendingConfirm {
    pub(crate) fn new(action: ConfirmAction) -> Self {
        Self {
            action,
            retry_error: None,
        }
    }

    pub(crate) fn ota(channel: Option<String>, consent: OtaConsentContext) -> Self {
        Self {
            action: ConfirmAction::OtaApply { channel, consent },
            retry_error: None,
        }
    }

    pub(crate) fn retry(action: ConfirmAction, error: String) -> Self {
        Self {
            action,
            retry_error: Some(error),
        }
    }
}

/// Renders the active confirmation dialog if one is pending, returning the confirmed request once
/// the user explicitly confirms so the caller can both emit the command and remember it for retry.
pub(crate) fn show_dialog(
    ui: &mut Ui<'_>,
    pending: &mut Option<PendingConfirm>,
    busy: bool,
    stale_reason: Option<&str>,
) -> Option<PendingConfirm> {
    let Some(current) = pending.as_ref() else {
        return None;
    };

    let ota_view = match &current.action {
        ConfirmAction::OtaApply { channel, consent } => Some((channel.clone(), consent.clone())),
        _ => None,
    };
    let use_rich_dialog =
        ota_view.is_some() || current.retry_error.is_some() || busy || stale_reason.is_some();
    if use_rich_dialog {
        let title = current.action.title();
        let description = current.action.description();
        let confirm_label = current.action.confirm_label();
        let is_danger = current.action.is_danger();
        let retry_error = current.retry_error.clone();
        let confirm_blocked = busy || stale_reason.is_some();

        let outcome = ui.dialog(CONFIRM_DIALOG_KEY).title(title).children(|ui| {
            let t = ui.theme();

            ui.column().w_fill().gap(10).children(|ui| {
                if let Some(reason) = stale_reason {
                    ui.alert(reason).title("更新信息已过期").danger();
                } else if let Some(err) = &retry_error {
                    ui.alert(format_args!("上次尝试失败：{err}。请确认是否重试。"))
                        .title("需要重新确认")
                        .danger();
                }

                if let Some((channel, consent)) = &ota_view {
                    show_ota_consent_body(ui, channel.as_deref(), consent, &description, t.border);
                } else {
                    ui.text(&description).w_fill();
                }

                let (cancel_resp, confirmed) =
                    ui.row().w_fill().gap(8).justify_end().children(|ui| {
                        let cancel = ui.button("取消").outline().response();
                        let confirm_btn = ui.button(confirm_label).disabled(confirm_blocked);
                        let confirm = if is_danger {
                            confirm_btn.danger().clicked()
                        } else {
                            confirm_btn.primary().clicked()
                        };
                        (cancel, confirm)
                    });
                ui.focus_on_open(&cancel_resp);
                (cancel_resp.clicked(), confirmed)
            })
        });

        if let Some((cancel_clicked, confirm_clicked)) = outcome {
            if confirm_clicked && !confirm_blocked {
                ui.close_dialog(CONFIRM_DIALOG_KEY);
                return pending.take();
            }
            if cancel_clicked {
                ui.close_dialog(CONFIRM_DIALOG_KEY);
                *pending = None;
                return None;
            }
        }
        if ui.dialog_dismissed(CONFIRM_DIALOG_KEY) {
            *pending = None;
        }
        return None;
    }

    let mut dialog = ui
        .alert_dialog(CONFIRM_DIALOG_KEY, current.action.title())
        .description(current.action.description())
        .cancel("取消")
        .confirm(current.action.confirm_label());
    if current.action.is_danger() {
        dialog = dialog.danger();
    }
    let confirmed = dialog.confirmed();
    if confirmed {
        return pending.take();
    }
    if ui.dialog_dismissed(CONFIRM_DIALOG_KEY) {
        *pending = None;
    }
    None
}

fn show_ota_consent_body(
    ui: &mut Ui<'_>,
    channel: Option<&str>,
    consent: &OtaConsentContext,
    fallback_description: &str,
    border: cpui::Color,
) {
    let t = ui.theme();
    ui.description_list().children(|list| {
        list.item("当前版本").text(&consent.current_version);
        list.item("目标版本").children(|ui| {
            ui.badge(format_version(&consent.latest_version)).primary();
        });
        if let Some(ch) = channel {
            list.item("更新渠道").children(|ui| {
                ui.text(ch).mono();
            });
        }
        if let Some(installer) = &consent.installer_name {
            list.item("安装器").children(|ui| {
                ui.text(installer).mono();
            });
        }
    });

    if let Some(closure) = &consent.closure {
        if let Some(title) = &closure.title {
            ui.text(title).font_semibold().w_fill();
        }
        let intro = closure.intro.as_deref().unwrap_or(if closure.targets.is_empty() {
            if closure.explicit_empty {
                "没有检测到需要关闭的程序，确认后将直接开始更新。"
            } else {
                fallback_description
            }
        } else {
            "以下程序正在使用需要更新的文件。更新器将关闭它们，并在完成后重新打开："
        });
        ui.text(intro).text_sm().muted().w_fill();

        if !closure.targets.is_empty() {
            ui.column()
                .w_fill()
                .p(8)
                .gap(4)
                .bg_muted()
                .border(1, border)
                .rounded_md()
                .children(|ui| {
                    for target in &closure.targets {
                        ui.key(&target.id, |ui| {
                            ui.row().gap(6).items_center().children(|ui| {
                                ui.icon(IconName::Power).size(13).text_color(t.warning);
                                ui.text(&target.display_name).text_sm().font_medium();
                                if target.id != target.display_name {
                                    ui.text(&target.id).text_sm().mono().muted();
                                }
                            });
                        });
                    }
                });
        }

        if let Some(footnote) = &closure.footnote {
            ui.alert(footnote).warning();
        }
    } else {
        ui.text(fallback_description).w_fill();
    }

    if let Some(overlay) = &consent.overlay_version {
        ui.alert(format_args!(
            "当前为开发覆盖（{overlay}），升级后将切换为发行版，不会自动恢复本地调试覆盖。"
        ))
        .warning();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_every_confirmation_to_exact_command_payload() {
        assert_eq!(
            ConfirmAction::DisableModule {
                id: "ime-manager".into(),
                title: "输入法".into(),
            }
            .into_command(),
            (
                "module.enable".into(),
                json!({"id": "ime-manager", "enabled": false})
            )
        );
        assert_eq!(
            ConfirmAction::ServiceStop {
                id: "svc".into(),
                title: "服务".into(),
            }
            .into_command(),
            ("service.stop".into(), json!({"id": "svc"}))
        );
        assert_eq!(
            ConfirmAction::ServiceRestart {
                id: "svc".into(),
                title: "服务".into(),
            }
            .into_command(),
            ("service.restart".into(), json!({"id": "svc"}))
        );
        assert_eq!(
            ConfirmAction::PackageRepair {
                id: "pkg".into(),
                title: "包".into(),
            }
            .into_command(),
            ("package.repair".into(), json!({"id": "pkg"}))
        );
        assert_eq!(
            ConfirmAction::PackageRollback {
                id: "pkg".into(),
                title: "包".into(),
            }
            .into_command(),
            ("package.rollback".into(), json!({"id": "pkg"}))
        );
        assert_eq!(
            ConfirmAction::PackageRemove {
                id: "pkg".into(),
                title: "包".into(),
            }
            .into_command(),
            ("package.remove".into(), json!({"id": "pkg"}))
        );
        let consent = OtaConsentContext {
            current_version: "1.0.0".into(),
            latest_version: "1.2.0".into(),
            overlay_version: Some("dev-2026".into()),
            closure: Some(crate::model::OtaClosureInfo {
                title: Some("需要关闭以下程序".into()),
                intro: None,
                footnote: Some("完成后将自动重启。".into()),
                targets: vec![crate::model::OtaCloseTarget {
                    id: "shell".into(),
                    display_name: "MyPowerTools".into(),
                }],
                explicit_empty: false,
            }),
            installer_name: Some("MyPowerTools-win-x64.zip".into()),
        };
        assert_eq!(
            ConfirmAction::OtaApply {
                channel: Some("stable".into()),
                consent,
            }
            .into_command(),
            (
                "ota.apply".into(),
                json!({
                    "confirmed": true,
                    "channel": "stable",
                    "consent": {
                        "currentVersion": "1.0.0",
                        "latestVersion": "1.2.0",
                        "overlayVersion": "dev-2026",
                        "installerName": "MyPowerTools-win-x64.zip",
                        "closure": {
                            "title": "需要关闭以下程序",
                            "footnote": "完成后将自动重启。",
                            "targets": [{ "id": "shell", "displayName": "MyPowerTools" }]
                        }
                    }
                })
            )
        );
    }
}
