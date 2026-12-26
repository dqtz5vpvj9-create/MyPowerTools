//! MyPowerTools system management pages rendered with pure CPUI 0.4.3.
//!
//! Host integration calls [`Page::show`] from its workspace render closure, passing the latest
//! JSON snapshot and forwarding any returned `(command, args)` tuple to the runtime controller.

#[cfg(windows)]
pub mod ddns;
mod confirm;
mod model;
mod settings;
mod theme;
mod views;

use cpui::Ui;
use serde_json::Value;

use crate::confirm::{ConfirmAction, PendingConfirm};
use crate::model::{Route, SnapshotData};
use crate::settings::{SaveRetryInfo, SettingsState};
use crate::views::{
    AuditFilter, FailedAttemptBanner, HeaderAction, ModuleFilter, PackageFilter,
    ServiceStateFilter,
};

#[derive(Debug, Clone)]
struct LastAttempt {
    label: String,
    command: String,
    args: Value,
    confirm_action: Option<ConfirmAction>,
    saw_busy: bool,
    failed: bool,
    error_message: String,
}

impl LastAttempt {
    fn from_confirmed(confirmed: PendingConfirm, command: String, args: Value) -> Self {
        Self {
            label: confirmed.action.short_label(),
            command,
            args,
            confirm_action: Some(confirmed.action),
            saw_busy: false,
            failed: false,
            error_message: String::new(),
        }
    }

    fn from_direct(command: String, args: Value) -> Option<Self> {
        let label = match command.as_str() {
            "module.enable" => {
                let id = args.get("id").and_then(Value::as_str).unwrap_or("");
                let enabled = args.get("enabled").and_then(Value::as_bool).unwrap_or(true);
                if enabled {
                    format!("启用组件“{id}”")
                } else {
                    format!("停用组件“{id}”")
                }
            }
            "service.start" => {
                let id = args.get("id").and_then(Value::as_str).unwrap_or("");
                format!("启动服务“{id}”")
            }
            "desktop.autostart" => {
                let id = args.get("id").and_then(Value::as_str).unwrap_or("");
                let enabled = args.get("enabled").and_then(Value::as_bool).unwrap_or(false);
                if enabled {
                    format!("开启服务“{id}”开机自启")
                } else {
                    format!("关闭服务“{id}”开机自启")
                }
            }
            "settings.save" => {
                let id = args.get("id").and_then(Value::as_str).unwrap_or("");
                format!("保存组件“{id}”设置")
            }
            "settings.load" => {
                let id = args.get("id").and_then(Value::as_str).unwrap_or("");
                format!("加载组件“{id}”设置")
            }
            "ota.check" => "检查更新".to_owned(),
            _ => return None,
        };
        Some(Self {
            label,
            command,
            args,
            confirm_action: None,
            saw_busy: false,
            failed: false,
            error_message: String::new(),
        })
    }

    fn failed_save_module(&self) -> Option<&str> {
        if self.failed && self.command == "settings.save" {
            self.args.get("id").and_then(Value::as_str)
        } else {
            None
        }
    }
}

/// Stateful UI controller for the management center routes (`system`, `settings`, `modules`,
/// `services`, `packages`, and `permissions`).
#[derive(Debug, Default)]
pub struct Page {
    settings: SettingsState,
    modules_search: String,
    modules_filter: ModuleFilter,
    services_search: String,
    services_filter: ServiceStateFilter,
    packages_search: String,
    packages_filter: PackageFilter,
    audit_search: String,
    audit_filter: AuditFilter,
    pending_confirm: Option<PendingConfirm>,
    last_attempt: Option<LastAttempt>,
}

impl Page {
    /// Renders the active route described by `snapshot["_route"]` and returns at most one
    /// `(command, args)` action requested by the user during this frame.
    pub fn show(&mut self, ui: &mut Ui<'_>, snapshot: &Value) -> Option<(String, Value)> {
        let data = SnapshotData::from_value(snapshot);
        self.reconcile_attempt(&data);
        let themed = theme::page_theme(ui.theme(), &data.theme);

        ui.with_theme(themed, |ui| {
            let t = ui.theme();
            let had_confirm = self.pending_confirm.is_some();
            let mut retry_triggered = false;
            let mut dismiss_failed = false;

            let failed_banner = self.last_attempt.as_ref().filter(|a| a.failed).map(|a| {
                FailedAttemptBanner {
                    label: &a.label,
                    error: if a.error_message.is_empty() {
                        &data.error
                    } else {
                        &a.error_message
                    },
                    requires_confirm: a.confirm_action.is_some(),
                }
            });

            let failed_save = self.last_attempt.as_ref().and_then(|a| {
                a.failed_save_module().map(|module_id| SaveRetryInfo {
                    module_id,
                    error: if a.error_message.is_empty() {
                        &data.error
                    } else {
                        &a.error_message
                    },
                })
            });

            let page_cmd = ui
                .scroll()
                .fill()
                .bg(t.background)
                .children(|ui| {
                    ui.column()
                        .w_fill()
                        .p(20)
                        .items_center()
                        .children(|ui| {
                            ui.column()
                                .w_fill()
                                .max_w(1360)
                                .gap(14)
                                .children(|ui| {
                                    let nav_cmd = match views::show_header(ui, &data, failed_banner) {
                                        Some(HeaderAction::Command(cmd, args)) => Some((cmd, args)),
                                        Some(HeaderAction::RetryFailed) => {
                                            retry_triggered = true;
                                            None
                                        }
                                        Some(HeaderAction::DismissFailed) => {
                                            dismiss_failed = true;
                                            None
                                        }
                                        None => None,
                                    };

                                    let mut open_settings_module = None;
                                    let body_cmd = match data.route {
                                        Route::System => views::show_system_hub(ui, &data),
                                        Route::Settings => {
                                            settings::show(ui, &mut self.settings, &data, failed_save.as_ref())
                                        }
                                        Route::Modules => views::show_modules(
                                            ui,
                                            &data,
                                            &mut self.modules_search,
                                            &mut self.modules_filter,
                                            &mut open_settings_module,
                                            &mut self.pending_confirm,
                                        ),
                                        Route::Services => views::show_services(
                                            ui,
                                            &data,
                                            &mut self.services_search,
                                            &mut self.services_filter,
                                            &mut self.pending_confirm,
                                        ),
                                        Route::Packages => views::show_packages(
                                            ui,
                                            &data,
                                            &mut self.packages_search,
                                            &mut self.packages_filter,
                                            &mut open_settings_module,
                                            &mut self.pending_confirm,
                                        ),
                                        Route::Permissions => {
                                            views::show_permissions(
                                                ui,
                                                &data,
                                                &mut self.audit_search,
                                                &mut self.audit_filter,
                                            );
                                            None
                                        }
                                    };
                                    if let Some(module_id) = open_settings_module {
                                        self.settings.select_module(module_id);
                                    }
                                    nav_cmd.or(body_cmd)
                                })
                        })
                });

            let mut direct_retry_cmd = None;
            if dismiss_failed {
                self.last_attempt = None;
            } else if retry_triggered
                && let Some(attempt) = self.last_attempt.as_ref()
            {
                if let Some(action) = attempt.confirm_action.clone() {
                    self.pending_confirm = Some(PendingConfirm::retry(
                        action,
                        if attempt.error_message.is_empty() {
                            data.error.clone()
                        } else {
                            attempt.error_message.clone()
                        },
                    ));
                } else {
                    direct_retry_cmd = Some((attempt.command.clone(), attempt.args.clone()));
                }
            }

            if !had_confirm && self.pending_confirm.is_some() {
                ui.open_dialog(confirm::CONFIRM_DIALOG_KEY);
            }

            let ota_stale_reason = self.pending_confirm.as_ref().and_then(|pending| {
                match &pending.action {
                    ConfirmAction::OtaApply { channel, consent } => {
                        data.ota_apply_stale_reason(channel, consent)
                    }
                    _ => None,
                }
            });

            if let Some(confirmed) =
                confirm::show_dialog(ui, &mut self.pending_confirm, data.busy, ota_stale_reason)
            {
                let (cmd, args) = confirmed.action.clone().into_command();
                self.last_attempt = Some(LastAttempt::from_confirmed(
                    confirmed,
                    cmd.clone(),
                    args.clone(),
                ));
                return Some((cmd, args));
            }

            let emitted = direct_retry_cmd.or(page_cmd);
            if let Some((cmd, args)) = &emitted
                && let Some(attempt) = LastAttempt::from_direct(cmd.clone(), args.clone())
            {
                self.last_attempt = Some(attempt);
            }
            emitted
        })
    }

    fn reconcile_attempt(&mut self, data: &SnapshotData) {
        let mut clear = false;
        if let Some(attempt) = self.last_attempt.as_mut() {
            if data.busy {
                attempt.saw_busy = true;
                attempt.failed = false;
            } else if !data.error.is_empty() {
                attempt.failed = true;
                attempt.error_message = data.error.clone();
            } else if attempt.saw_busy {
                clear = true;
            }
        }
        if clear {
            self.last_attempt = None;
        }
    }
}
