//! Views for system hub, modules, services, packages (with optional OTA details and package trust
//! metadata), and permissions & audit.

use cpui::{CursorIcon, IconName, Style, Ui};
use serde_json::{Value, json};

use crate::confirm::{ConfirmAction, PendingConfirm};
use crate::model::{
    ModuleEntry, OtaConsentContext, OtaSnapshot, PackageEntry, Route, SnapshotData, channel_label,
    format_bytes, format_version, install_mode_label, ota_status_label, ota_status_tone,
    state_label, state_tone,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum ModuleFilter {
    #[default]
    All,
    Enabled,
    Disabled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum ServiceStateFilter {
    #[default]
    All,
    Active,
    Inactive,
    Degraded,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum PackageFilter {
    #[default]
    All,
    Trusted,
    Attention,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum AuditFilter {
    #[default]
    All,
    Success,
    Failure,
}

pub(crate) struct FailedAttemptBanner<'a> {
    pub(crate) label: &'a str,
    pub(crate) error: &'a str,
    pub(crate) requires_confirm: bool,
}

pub(crate) enum HeaderAction {
    Command(String, Value),
    RetryFailed,
    DismissFailed,
}

/// Renders the shared compact management header, route navigation strip, busy state, and
/// retryable failure banner.
pub(crate) fn show_header(
    ui: &mut Ui<'_>,
    data: &SnapshotData,
    failed: Option<FailedAttemptBanner<'_>>,
) -> Option<HeaderAction> {
    let t = ui.theme();
    let mut action = None;

    ui.column().w_fill().gap(8).children(|ui| {
        ui.row()
            .w_fill()
            .justify_between()
            .items_center()
            .gap(12)
            .children(|ui| {
                ui.row().gap(8).items_center().children(|ui| {
                    ui.icon(data.route.icon()).size(18).text_color(t.accent);
                    ui.column().gap(1).children(|ui| {
                        ui.heading(data.route.label());
                        let description =
                            if data.route == Route::Packages && data.packages.is_empty() {
                                "检查并应用主程序更新，查看已随主程序内置的工具组件（无需单独安装）。"
                            } else {
                                data.route.description()
                            };
                        ui.text(description).text_sm().muted();
                    });
                });
                if data.busy {
                    // Static indicator avoids continuous repainting on idle/low-power devices.
                    ui.badge("执行中").primary().icon(IconName::Loader);
                }
            });

        ui.flow().w_fill().gap(4).children(|ui| {
            for route in Route::ALL {
                let active = route == data.route;
                let clicked = ui.key(route.as_str(), |ui| {
                    let btn = ui.button(route.label()).small().icon(route.icon());
                    if active {
                        btn.primary().aria_description("当前页面").clicked()
                    } else {
                        btn.ghost().clicked()
                    }
                });
                if clicked && !active && action.is_none() {
                    action = Some(HeaderAction::Command(
                        "navigate".to_owned(),
                        json!({ "id": route.as_str() }),
                    ));
                }
            }
        });

        ui.separator();

        if data.busy {
            ui.alert("正在处理中，请稍候…")
                .primary()
                .icon(IconName::Info);
        }

        if !data.error.is_empty() {
            if let Some(banner) = failed {
                ui.row()
                    .w_fill()
                    .px(12)
                    .py(10)
                    .justify_between()
                    .items_start()
                    .gap(12)
                    .bg(t.danger.alpha(0.08))
                    .border(1, t.danger.alpha(0.45))
                    .rounded_md()
                    .children(|ui| {
                        ui.row().gap(8).items_start().w_fill().children(|ui| {
                            ui.icon(IconName::Error).size(16).text_color(t.danger);
                            ui.column().w_fill().gap(2).children(|ui| {
                                ui.text(format_args!("上次操作失败：{}", banner.label))
                                    .font_semibold()
                                    .text_color(t.danger);
                                ui.text(banner.error).text_sm().w_fill();
                            });
                        });
                        ui.flow().gap(6).children(|ui| {
                            let retry_label = if banner.requires_confirm {
                                "重新确认并重试"
                            } else {
                                "重试操作"
                            };
                            if ui
                                .button(retry_label)
                                .icon(if banner.requires_confirm {
                                    IconName::RotateCcw
                                } else {
                                    IconName::Refresh
                                })
                                .danger()
                                .small()
                                .disabled(data.busy)
                                .clicked()
                                && action.is_none()
                            {
                                action = Some(HeaderAction::RetryFailed);
                            }
                            if ui.button("忽略").ghost().small().clicked() && action.is_none() {
                                action = Some(HeaderAction::DismissFailed);
                            }
                        });
                    });
            } else {
                ui.alert(&data.error).title("操作失败").danger();
            }
        }
    });

    action
}

/// System hub overview page.
pub(crate) fn show_system_hub(ui: &mut Ui<'_>, data: &SnapshotData) -> Option<(String, Value)> {
    let t = ui.theme();
    let mut cmd = None;

    let enabled_modules = data.modules.iter().filter(|m| m.enabled).count();
    let builtin_tool_count = builtin_tools_count(data);
    let active_services = data.services.iter().filter(|s| s.is_healthy()).count();
    let attention_services = data.services.iter().filter(|s| s.needs_attention()).count();
    let attention_packages = data.packages.iter().filter(|p| p.needs_attention()).count();

    ui.grid(140).w_fill().gap(10).children(|ui| {
        metric_tile(
            ui,
            "已启用组件",
            format!("{enabled_modules} / {}", data.modules.len()),
            IconName::Modules,
            false,
        );
        metric_tile(
            ui,
            "运行中服务",
            format!("{active_services} / {}", data.services.len()),
            IconName::Server,
            attention_services > 0,
        );
        if data.packages.is_empty() {
            metric_tile(
                ui,
                "内置工具",
                builtin_tool_count.to_string(),
                IconName::Package,
                false,
            );
        } else {
            metric_tile(
                ui,
                "已安装包",
                data.packages.len().to_string(),
                IconName::Package,
                attention_packages > 0,
            );
        }
        metric_tile(
            ui,
            "权限记录",
            data.audit.len().to_string(),
            IconName::ShieldCheck,
            false,
        );
    });

    if attention_services > 0 {
        ui.row().w_fill().gap(8).items_center().children(|ui| {
            ui.alert(format_args!(
                "有 {attention_services} 个后台服务运行异常，建议前往查看。"
            ))
            .warning();
            if ui.button("查看服务").outline().small().clicked() && cmd.is_none() {
                cmd = Some(("navigate".to_owned(), json!({ "id": "services" })));
            }
        });
    }

    if let Some(ota) = &data.ota
        && ota.available == Some(true)
    {
        let label = match &ota.latest_version {
            Some(v) => format!("发现新版本 {}，点击前往升级。", format_version(v)),
            None => "发现新版本，点击前往升级。".to_owned(),
        };
        ui.row().w_fill().gap(8).items_center().children(|ui| {
            ui.alert(label).primary().icon(IconName::Download);
            if ui.button("前往更新").outline().small().clicked() && cmd.is_none() {
                cmd = Some(("navigate".to_owned(), json!({ "id": "packages" })));
            }
        });
    }

    // Navigation destinations panel with hairline dividers.
    ui.column()
        .w_fill()
        .bg_surface()
        .border(1, t.border)
        .rounded_lg()
        .children(|ui| {
            for (idx, route) in Route::HUB_DESTINATIONS.iter().copied().enumerate() {
                if idx > 0 {
                    ui.container(Style::default().w_fill().h(1).bg(t.border));
                }
                let count_badge = match route {
                    Route::Modules => Some(format!("{} 个组件", data.modules.len())),
                    Route::Services => Some(format!("{} 个服务", data.services.len())),
                    Route::Packages if data.packages.is_empty() => {
                        if builtin_tool_count > 0 {
                            Some(format!("内置 {builtin_tool_count} 项工具"))
                        } else {
                            Some("随主程序内置".to_owned())
                        }
                    }
                    Route::Packages => Some(format!("{} 个安装包", data.packages.len())),
                    Route::Permissions => Some(format!("{} 条记录", data.audit.len())),
                    Route::Settings => Some(format!("{} 个模块", data.settings_modules.len())),
                    Route::System => None,
                };
                let route_description = if route == Route::Packages && data.packages.is_empty() {
                    "检查主程序更新，查看已内置的工具组件，无需单独安装。"
                } else {
                    route.description()
                };
                let (btn_clicked, row_resp) = ui.key(route.as_str(), |ui| {
                    ui.row()
                        .w_fill()
                        .px(14)
                        .py(11)
                        .gap(12)
                        .items_center()
                        .hover(|s| s.bg(t.muted))
                        .children_with_response(|ui| {
                            ui.row()
                                .size(30, 30)
                                .center()
                                .bg_muted()
                                .rounded_md()
                                .children(|ui| {
                                    ui.icon(route.icon()).size(16).text_color(t.accent);
                                });
                            ui.column().w_fill().gap(2).children(|ui| {
                                ui.text(route.label()).font_semibold();
                                ui.text(route_description).text_sm().muted().line_clamp(2);
                            });
                            if let Some(badge) = count_badge {
                                ui.badge(badge);
                            }
                            ui.button("打开")
                                .outline()
                                .small()
                                .icon_end(IconName::ChevronRight)
                                .aria_label(format!("打开{}", route.label()))
                                .clicked()
                        })
                });
                if row_resp.hovered() {
                    ui.set_cursor(CursorIcon::Pointer);
                }
                if (btn_clicked || row_resp.clicked()) && cmd.is_none() {
                    cmd = Some(("navigate".to_owned(), json!({ "id": route.as_str() })));
                }
            }
        });

    // Quick maintenance row with OTA, logs, and shortcuts links.
    ui.row()
        .w_fill()
        .px(14)
        .py(10)
        .justify_between()
        .items_center()
        .gap(12)
        .bg_surface()
        .border(1, t.border)
        .rounded_lg()
        .children(|ui| {
            ui.row().gap(8).items_center().children(|ui| {
                ui.icon(IconName::Wrench)
                    .size(16)
                    .text_color(t.muted_foreground);
                ui.text("快捷维护").font_medium();
            });
            ui.flow().gap(6).children(|ui| {
                if ui
                    .button("检查更新")
                    .icon(IconName::Refresh)
                    .outline()
                    .small()
                    .disabled(data.busy)
                    .clicked()
                    && cmd.is_none()
                {
                    cmd = Some(("ota.check".to_owned(), json!({})));
                }
                if ui
                    .button("查看日志")
                    .icon(IconName::FileText)
                    .ghost()
                    .small()
                    .clicked()
                    && cmd.is_none()
                {
                    cmd = Some(("navigate".to_owned(), json!({ "id": "logs" })));
                }
                if ui
                    .button("键盘快捷键")
                    .icon(IconName::Keyboard)
                    .ghost()
                    .small()
                    .clicked()
                    && cmd.is_none()
                {
                    cmd = Some(("navigate".to_owned(), json!({ "id": "shortcuts" })));
                }
                let packages_btn_label = if data.packages.is_empty() {
                    "更新与内置工具"
                } else {
                    "前往安装包"
                };
                if ui.button(packages_btn_label).ghost().small().clicked() && cmd.is_none() {
                    cmd = Some(("navigate".to_owned(), json!({ "id": "packages" })));
                }
            });
        });

    cmd
}

/// Modules management page.
pub(crate) fn show_modules(
    ui: &mut Ui<'_>,
    data: &SnapshotData,
    search: &mut String,
    filter: &mut ModuleFilter,
    on_open_settings: &mut Option<String>,
    pending_confirm: &mut Option<PendingConfirm>,
) -> Option<(String, Value)> {
    let t = ui.theme();
    let mut cmd = None;

    ui.row().w_fill().gap(8).items_center().children(|ui| {
        ui.text_input(search)
            .placeholder("搜索组件名称或说明")
            .icon(IconName::Search)
            .clearable()
            .small()
            .w_fill();
        ui.segmented(filter)
            .small()
            .aria_label("组件状态筛选")
            .children(|group| {
                group.item(ModuleFilter::All, "全部");
                group.item(ModuleFilter::Enabled, "已启用");
                group.item(ModuleFilter::Disabled, "已停用");
            });
    });

    if data.modules.is_empty() {
        return ui
            .empty("暂无已注册组件")
            .icon(IconName::Modules)
            .description(
                "所有工具均已随主程序内置，无需单独安装；当前尚未加载到组件列表，可先查看服务状态或日志。",
            )
            .children(|ui| {
                let mut inner = None;
                if ui
                    .button("查看服务")
                    .icon(IconName::Server)
                    .primary()
                    .small()
                    .clicked()
                {
                    inner = Some(("navigate".to_owned(), json!({ "id": "services" })));
                }
                if ui
                    .button("查看日志")
                    .icon(IconName::FileText)
                    .outline()
                    .small()
                    .clicked()
                    && inner.is_none()
                {
                    inner = Some(("navigate".to_owned(), json!({ "id": "logs" })));
                }
                inner
            });
    }

    let query = search.trim().to_ascii_lowercase();
    let visible: Vec<_> = data
        .modules
        .iter()
        .filter(|m| match filter {
            ModuleFilter::All => true,
            ModuleFilter::Enabled => m.enabled,
            ModuleFilter::Disabled => !m.enabled,
        })
        .filter(|m| module_matches_query(m, &query))
        .collect();

    if visible.is_empty() {
        ui.empty("没有匹配的组件")
            .icon(IconName::Search)
            .description("请调整搜索关键字或筛选条件。");
        return None;
    }

    ui.column()
        .w_fill()
        .bg_surface()
        .border(1, t.border)
        .rounded_lg()
        .children(|ui| {
            for (idx, module) in visible.iter().enumerate() {
                if idx > 0 {
                    ui.container(Style::default().w_fill().h(1).bg(t.border));
                }
                let hotkeys = data.hotkeys_for_module(&module.id);
                let related_services = data.services_for_module(module);
                ui.key(&module.id, |ui| {
                    ui.column().w_fill().px(14).py(11).gap(8).children(|ui| {
                        ui.row()
                            .w_fill()
                            .justify_between()
                            .items_start()
                            .gap(12)
                            .children(|ui| {
                                ui.column().w_fill().gap(3).children(|ui| {
                                    ui.flow().gap(8).children(|ui| {
                                        ui.text(&module.title).font_semibold();
                                        ui.badge(state_label(&module.state))
                                            .tone(state_tone(&module.state));
                                        ui.text(&module.id).text_sm().mono().muted();
                                        if hotkeys.iter().any(|h| h.is_conflict() && !h.disabled) {
                                            ui.badge("快捷键冲突")
                                                .danger()
                                                .icon(IconName::Keyboard);
                                        }
                                    });
                                    if !module.description.is_empty() {
                                        ui.text(&module.description).text_sm().muted().line_clamp(2);
                                    }
                                });
                                let mut enabled = module.enabled;
                                let label = if enabled { "已启用" } else { "已停用" };
                                let changed = ui
                                    .switch(&mut enabled, label)
                                    .aria_label(format!("切换组件 {} 启用状态", module.title))
                                    .disabled(data.busy)
                                    .changed();
                                if changed && cmd.is_none() {
                                    if enabled {
                                        cmd = Some((
                                            "module.enable".to_owned(),
                                            json!({ "id": module.id, "enabled": true }),
                                        ));
                                    } else {
                                        *pending_confirm = Some(PendingConfirm::new(
                                            ConfirmAction::DisableModule {
                                                id: module.id.clone(),
                                                title: module.title.clone(),
                                            },
                                        ));
                                    }
                                }
                            });

                        let detail_cmd = ui.collapsible("详情与操作").children(|ui| {
                            let mut inner_cmd = None;
                            ui.column().w_fill().gap(6).pt(4).children(|ui| {
                                for tool in &module.tools {
                                    ui.row()
                                        .w_fill()
                                        .justify_between()
                                        .items_center()
                                        .gap(8)
                                        .px(8)
                                        .py(5)
                                        .bg_muted()
                                        .rounded_sm()
                                        .children(|ui| {
                                            ui.column().w_fill().gap(1).children(|ui| {
                                                ui.flow().gap(6).children(|ui| {
                                                    ui.text(&tool.title).text_sm().font_medium();
                                                    ui.text(&tool.id).text_sm().mono().muted();
                                                });
                                                if !tool.description.is_empty() {
                                                    ui.text(&tool.description).text_sm().muted();
                                                }
                                            });
                                            ui.badge(state_label(&tool.state))
                                                .tone(state_tone(&tool.state));
                                        });
                                }

                                if !related_services.is_empty() {
                                    ui.flow().gap(6).children(|ui| {
                                        ui.text("关联服务：").text_sm().muted();
                                        for svc in &related_services {
                                            ui.badge(format_args!(
                                                "{} · {}",
                                                svc.title,
                                                state_label(&svc.state)
                                            ))
                                            .tone(state_tone(&svc.state));
                                        }
                                    });
                                }

                                if !hotkeys.is_empty() {
                                    ui.flow().gap(6).children(|ui| {
                                        ui.text("快捷键：").text_sm().muted();
                                        for hk in &hotkeys {
                                            if !hk.gesture.is_empty() {
                                                ui.kbd(&hk.gesture);
                                            }
                                            if hk.is_conflict() {
                                                ui.badge("冲突").danger();
                                            }
                                        }
                                    });
                                }

                                ui.flow().gap(6).children(|ui| {
                                    if ui
                                        .button("模块设置")
                                        .icon(IconName::Settings)
                                        .outline()
                                        .small()
                                        .aria_label(format!("{} 模块设置", module.title))
                                        .clicked()
                                        && inner_cmd.is_none()
                                    {
                                        *on_open_settings = Some(module.id.clone());
                                        inner_cmd = Some((
                                            "navigate".to_owned(),
                                            json!({ "id": "settings" }),
                                        ));
                                    }
                                    if ui
                                        .button("快捷键")
                                        .icon(IconName::Keyboard)
                                        .outline()
                                        .small()
                                        .aria_label(format!("{} 快捷键", module.title))
                                        .clicked()
                                        && inner_cmd.is_none()
                                    {
                                        inner_cmd = Some((
                                            "navigate".to_owned(),
                                            json!({ "id": "shortcuts" }),
                                        ));
                                    }
                                    if ui
                                        .button("查看日志")
                                        .icon(IconName::FileText)
                                        .ghost()
                                        .small()
                                        .aria_label(format!("查看 {} 日志", module.title))
                                        .clicked()
                                        && inner_cmd.is_none()
                                    {
                                        inner_cmd =
                                            Some(("navigate".to_owned(), json!({ "id": "logs" })));
                                    }
                                });
                            });
                            inner_cmd
                        });
                        if let Some(Some(action)) = detail_cmd
                            && cmd.is_none()
                        {
                            cmd = Some(action);
                        }
                    });
                });
            }
        });

    cmd
}

/// Services supervision page.
pub(crate) fn show_services(
    ui: &mut Ui<'_>,
    data: &SnapshotData,
    search: &mut String,
    filter: &mut ServiceStateFilter,
    pending_confirm: &mut Option<PendingConfirm>,
) -> Option<(String, Value)> {
    let t = ui.theme();
    let mut cmd = None;

    let active_count = data.services.iter().filter(|s| s.is_healthy()).count();
    let attention_count = data.services.iter().filter(|s| s.needs_attention()).count();
    let inactive_count = data
        .services
        .iter()
        .filter(|s| matches!(s.normalized_state().as_str(), "inactive" | "stopped" | ""))
        .count();

    ui.grid(130).w_fill().gap(10).children(|ui| {
        metric_tile(
            ui,
            "服务总数",
            data.services.len().to_string(),
            IconName::Server,
            false,
        );
        metric_tile(ui, "运行中", active_count.to_string(), IconName::Check, false);
        metric_tile(
            ui,
            "需关注",
            attention_count.to_string(),
            IconName::Warning,
            attention_count > 0,
        );
        metric_tile(ui, "已停止", inactive_count.to_string(), IconName::Stop, false);
    });

    if attention_count > 0 {
        let has_failed = data
            .services
            .iter()
            .any(|s| matches!(s.normalized_state().as_str(), "failed" | "error"));
        ui.row().w_fill().gap(8).items_center().children(|ui| {
            ui.alert(format_args!(
                "有 {attention_count} 个后台服务运行异常，请点击查看。"
            ))
            .warning();
            if ui.button("筛选异常").outline().small().clicked() {
                *filter = if has_failed {
                    ServiceStateFilter::Failed
                } else {
                    ServiceStateFilter::Degraded
                };
            }
        });
    }

    ui.row().w_fill().gap(8).items_center().children(|ui| {
        ui.text_input(search)
            .placeholder("搜索服务名称或所属工具")
            .icon(IconName::Search)
            .clearable()
            .small()
            .w_fill();
        let options = [
            (ServiceStateFilter::All, "全部状态"),
            (ServiceStateFilter::Active, "运行中"),
            (ServiceStateFilter::Inactive, "已停止"),
            (ServiceStateFilter::Degraded, "部分异常"),
            (ServiceStateFilter::Failed, "异常"),
        ];
        ui.select(filter, &options)
            .small()
            .w(120)
            .aria_label("服务状态筛选");
        if !data.services.is_empty() {
            let shown = data
                .services
                .iter()
                .filter(|svc| service_matches_filter(svc, *filter))
                .filter(|svc| service_matches_query(svc, &search.trim().to_ascii_lowercase()))
                .count();
            ui.badge(format_args!("显示 {shown} / {}", data.services.len()));
        }
    });

    if data.services.is_empty() {
        ui.empty("暂无已注册后台服务")
            .icon(IconName::Server)
            .description("当前没有运行中的后台服务。");
        return None;
    }

    let query = search.trim().to_ascii_lowercase();
    let visible: Vec<_> = data
        .services
        .iter()
        .filter(|svc| service_matches_filter(svc, *filter))
        .filter(|svc| service_matches_query(svc, &query))
        .collect();

    if visible.is_empty() {
        ui.empty("没有匹配的服务")
            .icon(IconName::Search)
            .description("请调整搜索关键字或状态筛选条件。");
        return None;
    }

    ui.column()
        .w_fill()
        .bg_surface()
        .border(1, t.border)
        .rounded_lg()
        .children(|ui| {
            for (idx, svc) in visible.iter().enumerate() {
                if idx > 0 {
                    ui.container(Style::default().w_fill().h(1).bg(t.border));
                }
                let mode_label = svc.execution_mode_label();
                ui.key(&svc.id, |ui| {
                    ui.column().w_fill().px(14).py(11).gap(8).children(|ui| {
                        ui.row()
                            .w_fill()
                            .justify_between()
                            .items_start()
                            .gap(12)
                            .children(|ui| {
                                ui.column().w_fill().gap(3).children(|ui| {
                                    ui.flow().gap(6).children(|ui| {
                                        ui.text(&svc.title).font_semibold();
                                        ui.badge(state_label(&svc.state))
                                            .tone(state_tone(&svc.state));
                                        if !mode_label.is_empty() {
                                            ui.badge(&mode_label);
                                        }
                                        if let Some(version) = &svc.version {
                                            ui.badge(format_version(version));
                                        }
                                        if let Some(ready) = svc.ready {
                                            if ready && state_label(&svc.state) != "已就绪" {
                                                ui.badge("已就绪").success();
                                            } else if !ready {
                                                ui.badge("未就绪").warning();
                                            }
                                        }
                                    });
                                    ui.flow().gap(8).children(|ui| {
                                        ui.text(&svc.id).text_sm().mono().muted();
                                        if !svc.tool_id.is_empty() {
                                            ui.text(format_args!("所属工具：{}", svc.tool_id))
                                                .text_sm()
                                                .muted();
                                        }
                                        if let Some(msg) = &svc.readiness_message {
                                            ui.text(msg).text_sm().muted();
                                        }
                                    });
                                });

                                ui.flow().gap(6).children(|ui| {
                                    if svc.can_start()
                                        && ui
                                            .button("启动")
                                            .icon(IconName::Play)
                                            .primary()
                                            .small()
                                            .aria_label(format!("启动 {}", svc.title))
                                            .disabled(data.busy)
                                            .clicked()
                                        && cmd.is_none()
                                    {
                                        cmd = Some((
                                            "service.start".to_owned(),
                                            json!({ "id": svc.id }),
                                        ));
                                    }
                                    if svc.can_stop()
                                        && ui
                                            .button("停止")
                                            .icon(IconName::Stop)
                                            .outline()
                                            .small()
                                            .aria_label(format!("停止 {}", svc.title))
                                            .disabled(data.busy)
                                            .clicked()
                                    {
                                        *pending_confirm = Some(PendingConfirm::new(
                                            ConfirmAction::ServiceStop {
                                                id: svc.id.clone(),
                                                title: svc.title.clone(),
                                            },
                                        ));
                                    }
                                    if ui
                                        .button("重启")
                                        .icon(IconName::RotateCcw)
                                        .outline()
                                        .small()
                                        .aria_label(format!("重启 {}", svc.title))
                                        .disabled(data.busy)
                                        .clicked()
                                    {
                                        *pending_confirm = Some(PendingConfirm::new(
                                            ConfirmAction::ServiceRestart {
                                                id: svc.id.clone(),
                                                title: svc.title.clone(),
                                            },
                                        ));
                                    }
                                    if ui
                                        .button("日志")
                                        .icon(IconName::FileText)
                                        .ghost()
                                        .small()
                                        .aria_label(format!("查看 {} 日志", svc.title))
                                        .clicked()
                                        && cmd.is_none()
                                    {
                                        cmd =
                                            Some(("navigate".to_owned(), json!({ "id": "logs" })));
                                    }
                                    if !svc.tool_id.is_empty()
                                        && ui
                                            .button("打开工具")
                                            .icon(IconName::ExternalLink)
                                            .ghost()
                                            .small()
                                            .aria_label(format!("打开工具 {}", svc.title))
                                            .clicked()
                                        && cmd.is_none()
                                    {
                                        cmd = Some((
                                            "navigate".to_owned(),
                                            json!({ "id": svc.tool_id }),
                                        ));
                                    }
                                });
                            });

                        ui.row()
                            .w_fill()
                            .justify_between()
                            .items_center()
                            .gap(12)
                            .children(|ui| {
                                ui.flow().gap(16).tabular_nums(true).children(|ui| {
                                    inline_metric(
                                        ui,
                                        "PID",
                                        if svc.pid > 0 {
                                            svc.pid.to_string()
                                        } else {
                                            "—".to_owned()
                                        },
                                    );
                                    inline_metric(ui, "运行序号", svc.generation.to_string());
                                    inline_metric(ui, "运行时长", svc.uptime.clone());
                                    inline_metric(ui, "重启次数", svc.restart_count.to_string());
                                    if let Some(code) = svc.exit_code {
                                        inline_metric(ui, "退出码", code.to_string());
                                    }
                                    if let Some(policy) = &svc.restart_policy {
                                        inline_metric(ui, "重启策略", policy.clone());
                                    }
                                });

                                // Only render autostart when the snapshot supplies a real boolean.
                                if let Some(current_autostart) = svc.autostart {
                                    let mut enabled = current_autostart;
                                    let label = if enabled {
                                        "开机自启：开"
                                    } else {
                                        "开机自启：关"
                                    };
                                    let changed = ui
                                        .switch(&mut enabled, label)
                                        .aria_label(format!("切换服务 {} 开机自启", svc.title))
                                        .disabled(data.busy)
                                        .changed();
                                    if changed && cmd.is_none() {
                                        cmd = Some((
                                            "desktop.autostart".to_owned(),
                                            json!({ "id": svc.id, "enabled": enabled }),
                                        ));
                                    }
                                }
                            });

                        if !svc.last_error.is_empty() {
                            ui.row()
                                .w_fill()
                                .px(10)
                                .py(7)
                                .justify_between()
                                .items_start()
                                .gap(8)
                                .bg(t.danger.alpha(0.08))
                                .border(1, t.danger.alpha(0.35))
                                .rounded_sm()
                                .children(|ui| {
                                    ui.row().gap(6).items_start().w_fill().children(|ui| {
                                        ui.icon(IconName::Error).size(14).text_color(t.danger);
                                        ui.text(format_args!("最近错误：{}", svc.last_error))
                                            .text_sm()
                                            .text_color(t.danger)
                                            .w_fill();
                                    });
                                    if ui
                                        .button("打开日志")
                                        .icon(IconName::FileText)
                                        .ghost()
                                        .small()
                                        .aria_label(format!("打开 {} 错误日志", svc.title))
                                        .clicked()
                                        && cmd.is_none()
                                    {
                                        cmd =
                                            Some(("navigate".to_owned(), json!({ "id": "logs" })));
                                    }
                                });
                        }
                    });
                });
            }
        });

    cmd
}

/// Package management & OTA updates page.
pub(crate) fn show_packages(
    ui: &mut Ui<'_>,
    data: &SnapshotData,
    search: &mut String,
    filter: &mut PackageFilter,
    on_open_settings: &mut Option<String>,
    pending_confirm: &mut Option<PendingConfirm>,
) -> Option<(String, Value)> {
    let t = ui.theme();
    let mut cmd = show_ota_card(ui, data, pending_confirm);

    if data.packages.is_empty() {
        let fallback_cmd = if data.modules.is_empty() {
            ui.empty("暂无已安装包")
                .icon(IconName::Package)
                .description(
                    "所有工具均已随主程序内置，无需单独下载或安装工具包；当前尚未加载到工具列表，可前往组件页查看或检查上方应用更新。",
                )
                .children(|ui| {
                    let mut inner = None;
                    if ui
                        .button("前往组件")
                        .icon(IconName::Modules)
                        .primary()
                        .small()
                        .clicked()
                    {
                        inner = Some(("navigate".to_owned(), json!({ "id": "modules" })));
                    }
                    if ui
                        .button("返回总览")
                        .icon(IconName::Wrench)
                        .outline()
                        .small()
                        .clicked()
                        && inner.is_none()
                    {
                        inner = Some(("navigate".to_owned(), json!({ "id": "system" })));
                    }
                    inner
                })
        } else {
            show_builtin_tools_section(ui, data, search, on_open_settings)
        };
        return cmd.or(fallback_cmd);
    }

    let query = search.trim().to_ascii_lowercase();
    let visible: Vec<_> = data
        .packages
        .iter()
        .filter(|pkg| match filter {
            PackageFilter::All => true,
            PackageFilter::Trusted => pkg.is_trusted(),
            PackageFilter::Attention => pkg.needs_attention(),
        })
        .filter(|pkg| {
            query.is_empty()
                || pkg.id.to_ascii_lowercase().contains(&query)
                || pkg.title.to_ascii_lowercase().contains(&query)
                || pkg.version.to_ascii_lowercase().contains(&query)
                || pkg
                    .publisher
                    .as_deref()
                    .is_some_and(|p| p.to_ascii_lowercase().contains(&query))
                || pkg
                    .trust_state
                    .as_deref()
                    .is_some_and(|s| s.to_ascii_lowercase().contains(&query))
        })
        .collect();

    ui.row().w_fill().gap(8).items_center().children(|ui| {
        ui.text_input(search)
            .placeholder("搜索安装包名称、来源或版本")
            .icon(IconName::Search)
            .clearable()
            .small()
            .w_fill();
        ui.segmented(filter)
            .small()
            .aria_label("安装包安全状态筛选")
            .children(|group| {
                group.item(PackageFilter::All, "全部");
                group.item(PackageFilter::Trusted, "安全可信");
                group.item(PackageFilter::Attention, "需注意");
            });
        if visible.len() == data.packages.len() {
            ui.badge(format_args!("共 {} 个", data.packages.len()));
        } else {
            ui.badge(format_args!("显示 {} / {}", visible.len(), data.packages.len()));
        }
    });

    if visible.is_empty() {
        ui.empty("没有匹配的安装包")
            .icon(IconName::Search)
            .description("请调整搜索关键字或筛选条件。");
        return cmd;
    }

    ui.column()
        .w_fill()
        .bg_surface()
        .border(1, t.border)
        .rounded_lg()
        .children(|ui| {
            for (idx, pkg) in visible.iter().enumerate() {
                if idx > 0 {
                    ui.container(Style::default().w_fill().h(1).bg(t.border));
                }
                let state_text = state_label(&pkg.state);
                let issue_count = pkg.effective_issue_count();
                ui.key(&pkg.id, |ui| {
                    ui.column().w_fill().px(14).py(11).gap(8).children(|ui| {
                        ui.row()
                            .w_fill()
                            .justify_between()
                            .items_start()
                            .gap(12)
                            .children(|ui| {
                                ui.column().w_fill().gap(3).children(|ui| {
                                    ui.flow().gap(6).children(|ui| {
                                        ui.text(&pkg.title).font_semibold();
                                        if !pkg.version.is_empty() {
                                            ui.badge(format_version(&pkg.version));
                                        }
                                        ui.badge(&state_text).tone(state_tone(&pkg.state));
                                        if let Some(trust_state) = &pkg.trust_state {
                                            let trust_text = state_label(trust_state);
                                            if trust_text != state_text {
                                                ui.badge(&trust_text)
                                                    .tone(state_tone(trust_state))
                                                    .icon(IconName::ShieldCheck);
                                            }
                                        }
                                        if issue_count > 0 {
                                            ui.badge(format_args!("{issue_count} 项问题"))
                                                .warning()
                                                .icon(IconName::Warning);
                                        }
                                    });
                                    ui.flow().gap(8).children(|ui| {
                                        ui.text(&pkg.id).text_sm().mono().muted();
                                        if let Some(publisher) = &pkg.publisher {
                                            ui.text(format_args!("来源：{publisher}"))
                                                .text_sm()
                                                .muted();
                                        }
                                    });
                                });

                                ui.flow().gap(6).children(|ui| {
                                    if ui
                                        .button("修复")
                                        .outline()
                                        .small()
                                        .aria_label(format!("修复 {}", pkg.title))
                                        .disabled(data.busy)
                                        .clicked()
                                    {
                                        *pending_confirm = Some(PendingConfirm::new(
                                            ConfirmAction::PackageRepair {
                                                id: pkg.id.clone(),
                                                title: pkg.title.clone(),
                                            },
                                        ));
                                    }
                                    if ui
                                        .button("恢复上一版")
                                        .icon(IconName::Rollback)
                                        .outline()
                                        .small()
                                        .aria_label(format!("恢复 {} 到上一版本", pkg.title))
                                        .disabled(data.busy)
                                        .clicked()
                                    {
                                        *pending_confirm = Some(PendingConfirm::new(
                                            ConfirmAction::PackageRollback {
                                                id: pkg.id.clone(),
                                                title: pkg.title.clone(),
                                            },
                                        ));
                                    }
                                    if ui
                                        .button("卸载")
                                        .icon(IconName::Trash)
                                        .danger()
                                        .small()
                                        .aria_label(format!("卸载 {}", pkg.title))
                                        .disabled(data.busy)
                                        .clicked()
                                    {
                                        *pending_confirm = Some(PendingConfirm::new(
                                            ConfirmAction::PackageRemove {
                                                id: pkg.id.clone(),
                                                title: pkg.title.clone(),
                                            },
                                        ));
                                    }
                                });
                            });

                        if pkg.needs_attention() {
                            let summary = package_attention_summary(pkg);
                            if pkg.trust_issues.iter().any(|i| i.is_error()) {
                                ui.alert(summary).danger();
                            } else {
                                ui.alert(summary).warning();
                            }
                        }

                        if pkg.has_metadata() {
                            let detail_cmd = ui.collapsible("安全校验与详情").children(|ui| {
                                show_package_metadata(ui, pkg, on_open_settings)
                            });
                            if let Some(Some(action)) = detail_cmd
                                && cmd.is_none()
                            {
                                cmd = Some(action);
                            }
                        }
                    });
                });
            }
        });

    cmd
}

fn show_builtin_tools_section(
    ui: &mut Ui<'_>,
    data: &SnapshotData,
    search: &mut String,
    on_open_settings: &mut Option<String>,
) -> Option<(String, Value)> {
    let t = ui.theme();
    let mut cmd = None;
    let module_count = data.modules.len();
    let tool_count = builtin_tools_count(data);
    let enabled_count = data.modules.iter().filter(|m| m.enabled).count();
    let summary_badge = if tool_count == module_count {
        format!("已内置 {tool_count} 项工具")
    } else {
        format!("{module_count} 个组件 · {tool_count} 项工具")
    };

    ui.column()
        .w_fill()
        .p(12)
        .gap(10)
        .bg_surface()
        .border(1, t.border)
        .rounded_lg()
        .children(|ui| {
            ui.row()
                .w_fill()
                .justify_between()
                .items_start()
                .gap(12)
                .children(|ui| {
                    ui.row().gap(8).items_start().w_fill().children(|ui| {
                        ui.icon(IconName::Modules).size(16).text_color(t.accent);
                        ui.column().w_fill().gap(3).children(|ui| {
                            ui.flow().gap(6).children(|ui| {
                                ui.text("内置工具").font_semibold();
                                ui.badge(&summary_badge).success();
                                ui.badge(format_args!("已启用 {enabled_count} / {module_count}"))
                                    .primary();
                            });
                            ui.text(
                                "当前版本已将所有工具内置在主程序中，无需单独下载或安装工具包。可在“组件”页启用、停用或查看详情。",
                            )
                            .text_sm()
                            .muted()
                            .w_fill();
                        });
                    });

                    ui.flow().gap(6).children(|ui| {
                        if ui
                            .button("管理组件")
                            .icon(IconName::Modules)
                            .primary()
                            .small()
                            .clicked()
                            && cmd.is_none()
                        {
                            cmd = Some(("navigate".to_owned(), json!({ "id": "modules" })));
                        }
                        if !data.services.is_empty()
                            && ui
                                .button("查看服务")
                                .icon(IconName::Server)
                                .outline()
                                .small()
                                .clicked()
                                && cmd.is_none()
                        {
                            cmd = Some(("navigate".to_owned(), json!({ "id": "services" })));
                        }
                    });
                });
        });

    let query = search.trim().to_ascii_lowercase();
    let visible: Vec<_> = data
        .modules
        .iter()
        .filter(|m| module_matches_query(m, &query))
        .collect();

    ui.row().w_fill().gap(8).items_center().children(|ui| {
        ui.text_input(search)
            .placeholder("搜索内置工具名称、ID 或说明")
            .aria_label("搜索内置工具")
            .icon(IconName::Search)
            .clearable()
            .small()
            .w_fill();
        if visible.len() == module_count {
            ui.badge(format_args!("共 {module_count} 个组件"));
        } else {
            ui.badge(format_args!("显示 {} / {module_count}", visible.len()));
        }
    });

    if visible.is_empty() {
        ui.empty("没有匹配的内置工具")
            .icon(IconName::Search)
            .description("请调整搜索关键字。");
        return cmd;
    }

    ui.column()
        .w_fill()
        .bg_surface()
        .border(1, t.border)
        .rounded_lg()
        .children(|ui| {
            for (idx, module) in visible.iter().enumerate() {
                if idx > 0 {
                    ui.container(Style::default().w_fill().h(1).bg(t.border));
                }
                let related_services = data.services_for_module(module);
                ui.key(&module.id, |ui| {
                    ui.row()
                        .w_fill()
                        .px(14)
                        .py(11)
                        .justify_between()
                        .items_start()
                        .gap(12)
                        .children(|ui| {
                            ui.column().w_fill().gap(3).children(|ui| {
                                ui.flow().gap(6).children(|ui| {
                                    ui.text(&module.title).font_semibold();
                                    ui.badge(state_label(&module.state))
                                        .tone(state_tone(&module.state));
                                    ui.badge("随主程序内置");
                                    if module.tools.len() > 1 {
                                        ui.badge(format_args!("{} 项工具", module.tools.len()));
                                    }
                                });
                                ui.flow().gap(8).children(|ui| {
                                    ui.text(&module.id).text_sm().mono().muted();
                                    if !related_services.is_empty() {
                                        ui.text(format_args!(
                                            "关联 {} 个服务",
                                            related_services.len()
                                        ))
                                        .text_sm()
                                        .muted();
                                    }
                                });
                                if !module.description.is_empty() {
                                    ui.text(&module.description)
                                        .text_sm()
                                        .muted()
                                        .line_clamp(2);
                                }
                                if module.tools.len() > 1 {
                                    let tool_names = module
                                        .tools
                                        .iter()
                                        .map(|tool| tool.title.as_str())
                                        .collect::<Vec<_>>()
                                        .join("、");
                                    ui.text(format_args!("包含：{tool_names}"))
                                        .text_sm()
                                        .muted()
                                        .line_clamp(2);
                                }
                            });

                            if ui
                                .button("设置")
                                .icon(IconName::Settings)
                                .outline()
                                .small()
                                .aria_label(format!("配置 {}", module.title))
                                .clicked()
                                && cmd.is_none()
                            {
                                *on_open_settings = Some(module.id.clone());
                                cmd = Some(("navigate".to_owned(), json!({ "id": "settings" })));
                            }
                        });
                });
            }
        });

    cmd
}

fn builtin_tools_count(data: &SnapshotData) -> usize {
    data.modules.iter().map(|m| m.tools.len()).sum()
}

fn module_matches_query(module: &ModuleEntry, query: &str) -> bool {
    query.is_empty()
        || module.title.to_ascii_lowercase().contains(query)
        || module.id.to_ascii_lowercase().contains(query)
        || module.description.to_ascii_lowercase().contains(query)
        || module.tools.iter().any(|tool| {
            tool.id.to_ascii_lowercase().contains(query)
                || tool.title.to_ascii_lowercase().contains(query)
        })
}

fn package_attention_summary(pkg: &PackageEntry) -> String {
    if let Some(first_error) = pkg.trust_issues.iter().find(|i| i.is_error()) {
        return format!("安全检查异常：{}", first_error.message);
    }
    if let Some(first_issue) = pkg.trust_issues.first() {
        return format!("安全提示：{}", first_issue.message);
    }
    let issues = pkg.effective_issue_count();
    if issues > 0 {
        return format!("检测到 {issues} 项安全检查提示，请展开“安全校验与详情”查看。");
    }
    if let Some(trust_state) = &pkg.trust_state {
        return format!("当前安全状态：{}。", state_label(trust_state));
    }
    format!("当前包状态：{}。", state_label(&pkg.state))
}

fn show_package_metadata(
    ui: &mut Ui<'_>,
    pkg: &PackageEntry,
    on_open_settings: &mut Option<String>,
) -> Option<(String, Value)> {
    let t = ui.theme();
    let mut cmd = None;

    ui.column().w_fill().gap(8).pt(4).children(|ui| {
        ui.description_list().children(|list| {
            if let Some(publisher) = &pkg.publisher {
                list.item("来源").text(publisher);
            }
            if let Some(policy) = &pkg.trust_policy {
                list.item("安全策略").text(policy);
            }
            if let Some(trust_state) = &pkg.trust_state {
                list.item("安全状态").children(|ui| {
                    ui.badge(state_label(trust_state))
                        .tone(state_tone(trust_state));
                });
            }
            if let Some(hook) = &pkg.signing_hook {
                list.item("安全校验方式").text(hook);
            }
            if let Some(count) = pkg.trust_issue_count {
                list.item("提示数量").text(count);
            }
            if let Some(hashes) = &pkg.hashes {
                list.item("文件校验清单").children(|ui| {
                    ui.text(hashes).mono().selectable().w_fill();
                });
            }
            if let Some(sig) = &pkg.signature_path {
                list.item("安全校验文件").children(|ui| {
                    ui.text(sig).mono().selectable().w_fill();
                });
            }
            if let Some(count) = pkg.module_count {
                list.item("组件数量").text(count);
            }
            if let Some(count) = pkg.shared_runtime_count {
                list.item("共享组件").text(count);
            }
            if let Some(dir) = &pkg.directory {
                list.item("安装目录").children(|ui| {
                    ui.text(dir).mono().selectable().w_fill();
                });
            }
        });

        if !pkg.trust_issues.is_empty() {
            ui.column()
                .w_fill()
                .p(8)
                .gap(4)
                .bg_muted()
                .rounded_sm()
                .children(|ui| {
                    ui.text("安全检查提示").text_sm().font_medium();
                    for (idx, issue) in pkg.trust_issues.iter().enumerate() {
                        ui.key(idx, |ui| {
                            ui.row().gap(6).items_start().children(|ui| {
                                let is_err = issue.is_error();
                                ui.icon(if is_err {
                                    IconName::Error
                                } else {
                                    IconName::Warning
                                })
                                .size(13)
                                .text_color(if is_err { t.danger } else { t.warning });
                                ui.column().w_fill().gap(1).children(|ui| {
                                    ui.text(&issue.message).text_sm().w_fill();
                                    if let Some(path) = &issue.path {
                                        ui.text(path).text_sm().mono().muted().w_fill();
                                    }
                                });
                            });
                        });
                    }
                });
        }

        if !pkg.module_ids.is_empty() {
            ui.flow().gap(6).children(|ui| {
                ui.text("包含模块：").text_sm().muted();
                for module_id in &pkg.module_ids {
                    let clicked = ui.key(module_id, |ui| {
                        ui.button(format!("配置 {module_id}"))
                            .icon(IconName::Settings)
                            .outline()
                            .small()
                            .clicked()
                    });
                    if clicked && cmd.is_none() {
                        *on_open_settings = Some(module_id.clone());
                        cmd = Some(("navigate".to_owned(), json!({ "id": "settings" })));
                    }
                }
            });
        }
    });

    cmd
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TrustedOtaFingerprint {
    channel: String,
    consent: OtaConsentContext,
    source: Option<String>,
    checked_at: Option<String>,
    package_sha256: Option<String>,
}

#[derive(Debug, Default)]
struct TrustedOtaState {
    armed: Option<TrustedOtaFingerprint>,
    dispatched: Option<TrustedOtaFingerprint>,
    saw_busy: bool,
}

fn show_ota_card(
    ui: &mut Ui<'_>,
    data: &SnapshotData,
    pending_confirm: &mut Option<PendingConfirm>,
) -> Option<(String, Value)> {
    let t = ui.theme();
    let mut cmd = None;
    let ota = data.ota.as_ref();
    let ota_busy = ota.is_some_and(OtaSnapshot::is_busy);
    let actions_locked = data.busy || ota_busy;
    let has_error = !data.error.is_empty() || ota.is_some_and(|o| o.error.is_some());
    let up_to_date = ota.is_some_and(|o| o.available == Some(false) && o.error.is_none());
    let apply_target = ota.map(OtaSnapshot::validated_apply_target);
    let apply_ready = match &apply_target {
        Some(Ok(target)) => Some(target),
        _ => None,
    };
    let apply_blocked_reason = match &apply_target {
        Some(Err(reason)) if !up_to_date && !ota_busy && ota.is_some_and(|o| o.error.is_none()) => {
            Some(*reason)
        }
        _ => None,
    };
    let direct_fp = (data.maintenance_enrolled && !has_error)
        .then(|| {
            ota.and_then(|o| {
                o.direct_apply_target()
                    .map(|(channel, consent)| TrustedOtaFingerprint {
                        channel,
                        consent,
                        source: o.source.clone(),
                        checked_at: o.checked_at.clone(),
                        package_sha256: o.installer.as_ref().and_then(|i| i.sha256.clone()),
                    })
            })
        })
        .flatten();
    let (was_armed_for_current, already_dispatched) = ui.local_mut(
        "trusted-ota-state",
        TrustedOtaState::default,
        |state| {
            if actions_locked {
                if state.dispatched.is_some() {
                    state.saw_busy = true;
                }
            } else if state.dispatched.is_some()
                && (state.saw_busy || has_error || state.dispatched.as_ref() != direct_fp.as_ref())
            {
                state.dispatched = None;
                state.saw_busy = false;
            }
            let armed_match = direct_fp.is_some() && state.armed == direct_fp;
            let dispatched_match = direct_fp.is_some() && state.dispatched == direct_fp;
            (armed_match, dispatched_match)
        },
    );
    let mut mark_dispatched = false;

    ui.column()
        .w_fill()
        .p(12)
        .gap(10)
        .bg_surface()
        .border(1, t.border)
        .rounded_lg()
        .children(|ui| {
            ui.row()
                .w_fill()
                .justify_between()
                .items_start()
                .gap(12)
                .children(|ui| {
                    ui.row().gap(8).items_start().w_fill().children(|ui| {
                        ui.icon(IconName::Download).size(16).text_color(t.accent);
                        ui.column().w_fill().gap(3).children(|ui| {
                            ui.flow().gap(6).children(|ui| {
                                ui.text("在线更新").font_semibold();
                                if let Some(o) = ota {
                                    if o.error.is_some() {
                                        ui.badge("更新失败").danger();
                                    } else if let Some(status) = &o.status {
                                        ui.badge(ota_status_label(status))
                                            .tone(ota_status_tone(status));
                                    } else if o.available == Some(true) {
                                        ui.badge("发现新版本").primary();
                                    } else if o.available == Some(false) {
                                        ui.badge("已是最新版本").success();
                                    }
                                }
                            });
                            if let Some(o) = ota {
                                if o.has_version_info() {
                                    let mut parts = Vec::new();
                                    if let Some(cur) = &o.current_version {
                                        parts.push(format!("当前版本 {}", format_version(cur)));
                                    }
                                    if let Some(overlay) = &o.overlay_version {
                                        parts.push(format!("测试覆盖 {overlay}"));
                                    }
                                    if let Some(latest) = &o.latest_version {
                                        parts.push(format!("最新版本 {}", format_version(latest)));
                                    }
                                    ui.text(parts.join(" · "))
                                        .text_sm()
                                        .tabular_nums(true)
                                        .muted();
                                }
                                let status_line = o
                                    .message
                                    .as_deref()
                                    .or(o.reason.as_deref())
                                    .unwrap_or("");
                                if !status_line.is_empty() {
                                    ui.text(status_line).text_sm().w_fill();
                                }
                            } else {
                                ui.text("点击“检查更新”查看是否有新版本可用。")
                                    .text_sm()
                                    .muted();
                            }
                        });
                    });

                    ui.flow().gap(6).children(|ui| {
                        if ui
                            .button("检查更新")
                            .icon(IconName::Refresh)
                            .outline()
                            .small()
                            .disabled(actions_locked)
                            .clicked()
                            && cmd.is_none()
                        {
                            cmd = Some(("ota.check".to_owned(), json!({})));
                        }
                        if ui
                            .button("应用更新")
                            .icon(IconName::Download)
                            .primary()
                            .small()
                            .disabled(actions_locked || apply_ready.is_none() || already_dispatched)
                            .clicked()
                            && !actions_locked
                            && pending_confirm.is_none()
                            && cmd.is_none()
                            && let Some((channel, consent)) = apply_ready
                        {
                            if was_armed_for_current
                                && !already_dispatched
                                && let Some(ref current_fp) = direct_fp
                            {
                                mark_dispatched = true;
                                cmd = Some(
                                    ConfirmAction::OtaApply {
                                        channel: Some(current_fp.channel.clone()),
                                        consent: current_fp.consent.clone(),
                                    }
                                    .into_command(),
                                );
                            } else {
                                *pending_confirm = Some(PendingConfirm::ota(
                                    channel.clone(),
                                    consent.clone(),
                                ));
                            }
                        }
                    });
                });

            if let Some(reason) = apply_blocked_reason {
                ui.alert(reason).warning();
            }

            if let Some(o) = ota {
                if let Some(overlay) = &o.overlay_version {
                    ui.alert(format_args!(
                        "当前为测试覆盖版本（{overlay}），升级后会切回正式版。"
                    ))
                    .warning();
                }

                if let Some(progress) = &o.progress {
                    ui.column()
                        .w_fill()
                        .p(8)
                        .gap(6)
                        .bg_muted()
                        .rounded_md()
                        .children(|ui| {
                            ui.row()
                                .w_fill()
                                .justify_between()
                                .items_center()
                                .gap(8)
                                .children(|ui| {
                                    ui.flow().gap(6).children(|ui| {
                                        if let Some(stage) = &progress.stage {
                                            ui.badge(ota_status_label(stage)).primary();
                                        }
                                        if let Some(file) = &progress.file {
                                            ui.text(file).text_sm().mono();
                                        }
                                    });
                                    let summary = progress.summary_text();
                                    if !summary.is_empty() {
                                        ui.text(summary).text_sm().tabular_nums(true).muted();
                                    }
                                });
                            // Only draw determinate progress bar to avoid continuous repaint loops.
                            if let Some(ratio) = progress.ratio() {
                                ui.progress(Some(ratio)).w_fill();
                            }
                        });
                }

                if let Some(closure) = &o.closure
                    && !closure.targets.is_empty()
                {
                    let names = closure
                        .targets
                        .iter()
                        .map(|item| item.display_name.as_str())
                        .collect::<Vec<_>>()
                        .join("、");
                    ui.row()
                        .w_fill()
                        .px(10)
                        .py(6)
                        .gap(6)
                        .items_start()
                        .bg_muted()
                        .rounded_sm()
                        .children(|ui| {
                            ui.icon(IconName::Power).size(14).text_color(t.warning);
                            ui.text(format_args!("升级时将关闭并重启：{names}"))
                                .text_sm()
                                .muted()
                                .w_fill();
                        });
                }

                if let Some(err) = &o.error {
                    ui.row()
                        .w_fill()
                        .px(10)
                        .py(7)
                        .justify_between()
                        .items_start()
                        .gap(10)
                        .bg(t.danger.alpha(0.08))
                        .border(1, t.danger.alpha(0.35))
                        .rounded_sm()
                        .children(|ui| {
                            ui.row().gap(6).items_start().w_fill().children(|ui| {
                                ui.icon(IconName::Error).size(14).text_color(t.danger);
                                ui.text(format_args!("更新错误：{err}"))
                                    .text_sm()
                                    .text_color(t.danger)
                                    .w_fill();
                            });
                            if ui
                                .button("重试检查")
                                .icon(IconName::Refresh)
                                .outline()
                                .small()
                                .disabled(actions_locked)
                                .clicked()
                                && cmd.is_none()
                            {
                                cmd = Some(("ota.check".to_owned(), json!({})));
                            }
                        });
                }

                if o.has_metadata() {
                    ui.collapsible("更新详情").children(|ui| {
                        show_ota_metadata(ui, o);
                    });
                }
            }
        });

    let dialog_open = pending_confirm.is_some();
    let triggered_check = cmd.as_ref().is_some_and(|(name, _)| name == "ota.check");
    ui.local_mut(
        "trusted-ota-state",
        TrustedOtaState::default,
        |state| {
            if triggered_check {
                state.armed = None;
                state.dispatched = None;
                state.saw_busy = false;
            } else {
                if mark_dispatched {
                    state.dispatched = direct_fp.clone();
                    state.saw_busy = false;
                }
                if dialog_open || actions_locked || has_error {
                    state.armed = None;
                } else if !mark_dispatched {
                    state.armed = direct_fp;
                }
            }
        },
    );

    cmd
}

fn show_ota_metadata(ui: &mut Ui<'_>, ota: &OtaSnapshot) {
    ui.description_list().children(|list| {
        if let Some(channel) = &ota.channel {
            list.item("更新通道").text(channel_label(channel));
        }
        if let Some(mode) = &ota.mode {
            list.item("安装方式").text(install_mode_label(mode));
        }
        if let Some(signed) = ota.signed {
            list.item("安全校验").children(|ui| {
                if signed {
                    ui.badge("已通过").success();
                } else {
                    ui.badge("未通过").danger();
                }
            });
        }
        if let Some(source) = &ota.source {
            list.item("更新地址").children(|ui| {
                ui.text(source).mono().selectable().w_fill();
            });
        }
        if let Some(has_delta) = ota.has_delta {
            list.item("更新方式").text(if has_delta {
                "增量更新"
            } else {
                "完整安装包"
            });
        }
        if let Some(managed) = ota.managed_install {
            list.item("自动更新支持").text(if managed { "支持" } else { "不支持" });
        }
        if let Some(health_ok) = ota.health_ok {
            list.item("状态检查").children(|ui| {
                if health_ok {
                    ui.badge("正常").success();
                } else {
                    ui.badge("异常").danger();
                }
            });
        }
        if let Some(msg) = &ota.health_message {
            list.item("检查详情").text(msg);
        }
        if let Some(checked_at) = &ota.checked_at {
            list.item("上次检查").children(|ui| {
                ui.text(checked_at).mono().tabular_nums(true);
            });
        }
        if let Some(state_file) = &ota.state_file {
            list.item("状态文件").children(|ui| {
                ui.text(state_file).mono().selectable().w_fill();
            });
        }
        if let Some(installer) = &ota.installer {
            if let Some(name) = &installer.name {
                list.item("安装程序").text(name);
            }
            if let Some(kind) = &installer.kind {
                list.item("安装方式").text(kind);
            }
            if let Some(channel) = &installer.channel {
                list.item("安装包通道").text(channel_label(channel));
            }
            if let Some(platform) = &installer.platform {
                list.item("适用系统").children(|ui| {
                    ui.text(platform).mono();
                });
            }
            if let Some(dist) = &installer.distribution {
                list.item("安装类型").text(dist);
            }
            if let Some(source) = &installer.source {
                list.item("下载来源").children(|ui| {
                    ui.text(source).mono().selectable().w_fill();
                });
            }
            if let Some(file_name) = &installer.file_name {
                list.item("安装包文件").children(|ui| {
                    ui.text(file_name).mono().selectable().w_fill();
                });
            }
            if let Some(version) = &installer.version {
                list.item("安装包版本").text(version);
            }
            if let Some(size) = installer.size_bytes {
                list.item("安装包大小").text(format_bytes(size));
            }
            if let Some(sha) = &installer.sha256 {
                list.item("安全校验码").children(|ui| {
                    ui.text(sha).mono().selectable().w_fill();
                });
            }
            if let Some(sig) = &installer.signature {
                list.item("安全校验信息").children(|ui| {
                    ui.text(sig).mono().selectable().w_fill();
                });
            }
            if let Some(path) = &installer.path {
                list.item("本地路径").children(|ui| {
                    ui.text(path).mono().selectable().w_fill();
                });
            }
            if let Some(url) = &installer.url {
                list.item("下载地址").children(|ui| {
                    ui.text(url).mono().selectable().w_fill();
                });
            }
            if let Some(managed) = installer.managed {
                list.item("自动更新支持").text(if managed { "支持" } else { "不支持" });
            }
        }
    });
}

/// Permissions & Broker audit trail page.
pub(crate) fn show_permissions(
    ui: &mut Ui<'_>,
    data: &SnapshotData,
    search: &mut String,
    filter: &mut AuditFilter,
) {
    let t = ui.theme();

    ui.alert("涉及系统服务和重要设置的操作都会记录在这里，方便你随时查看。")
        .icon(IconName::Lock);

    let success_count = data.audit.iter().filter(|a| a.is_success()).count();
    let failure_count = data.audit.iter().filter(|a| a.is_failure()).count();
    ui.grid(140).w_fill().gap(10).children(|ui| {
        metric_tile(
            ui,
            "记录总数",
            data.audit.len().to_string(),
            IconName::ShieldCheck,
            false,
        );
        metric_tile(
            ui,
            "允许/成功",
            success_count.to_string(),
            IconName::Check,
            false,
        );
        metric_tile(
            ui,
            "拒绝/失败",
            failure_count.to_string(),
            IconName::Error,
            failure_count > 0,
        );
    });

    ui.row().w_fill().gap(8).items_center().children(|ui| {
        ui.text_input(search)
            .placeholder("搜索工具、操作、结果或说明")
            .icon(IconName::Search)
            .clearable()
            .small()
            .w_fill();
        ui.segmented(filter)
            .small()
            .aria_label("结果筛选")
            .children(|group| {
                group.item(AuditFilter::All, "全部");
                group.item(AuditFilter::Success, "允许/成功");
                group.item(AuditFilter::Failure, "拒绝/失败");
            });
    });

    if data.audit.is_empty() {
        ui.empty("暂无权限操作记录")
            .icon(IconName::Shield)
            .description("当工具执行需要系统权限的操作时，结果会显示在这里。");
        return;
    }

    let query = search.trim().to_ascii_lowercase();
    let visible: Vec<_> = data
        .audit
        .iter()
        .enumerate()
        .filter(|(_, entry)| match filter {
            AuditFilter::All => true,
            AuditFilter::Success => entry.is_success(),
            AuditFilter::Failure => entry.is_failure(),
        })
        .filter(|(_, entry)| {
            query.is_empty()
                || entry.module.to_ascii_lowercase().contains(&query)
                || entry.action.to_ascii_lowercase().contains(&query)
                || entry.result.to_ascii_lowercase().contains(&query)
                || entry.reason.to_ascii_lowercase().contains(&query)
                || entry.time.to_ascii_lowercase().contains(&query)
        })
        .collect();

    if visible.is_empty() {
        ui.empty("没有匹配的权限记录")
            .icon(IconName::Search)
            .description("请调整搜索关键字或筛选条件。");
        return;
    }

    ui.column()
        .w_fill()
        .bg_surface()
        .border(1, t.border)
        .rounded_lg()
        .children(|ui| {
            for (row_idx, (orig_idx, entry)) in visible.iter().enumerate() {
                if row_idx > 0 {
                    ui.container(Style::default().w_fill().h(1).bg(t.border));
                }
                ui.key(*orig_idx, |ui| {
                    ui.column().w_fill().px(14).py(9).gap(4).children(|ui| {
                        ui.row()
                            .w_fill()
                            .justify_between()
                            .items_center()
                            .gap(12)
                            .children(|ui| {
                                ui.flow().gap(8).children(|ui| {
                                    ui.badge(state_label(&entry.result))
                                        .tone(state_tone(&entry.result));
                                    ui.text(if entry.action.is_empty() {
                                        "—"
                                    } else {
                                        &entry.action
                                    })
                                    .font_semibold()
                                    .mono();
                                    if !entry.module.is_empty() {
                                        ui.badge(&entry.module);
                                    }
                                });
                                ui.text(if entry.time.is_empty() {
                                    "—"
                                } else {
                                    &entry.time
                                })
                                .text_sm()
                                .mono()
                                .tabular_nums(true)
                                .muted();
                            });
                        if !entry.reason.is_empty() {
                            ui.text(&entry.reason).text_sm().muted().w_fill();
                        }
                    });
                });
            }
        });
}

fn service_matches_filter(svc: &crate::model::ServiceEntry, filter: ServiceStateFilter) -> bool {
    let st = svc.normalized_state();
    match filter {
        ServiceStateFilter::All => true,
        ServiceStateFilter::Active => matches!(st.as_str(), "active" | "running"),
        ServiceStateFilter::Inactive => matches!(st.as_str(), "inactive" | "stopped" | ""),
        ServiceStateFilter::Degraded => st == "degraded",
        ServiceStateFilter::Failed => matches!(st.as_str(), "failed" | "error"),
    }
}

fn service_matches_query(svc: &crate::model::ServiceEntry, query: &str) -> bool {
    query.is_empty()
        || svc.id.to_ascii_lowercase().contains(query)
        || svc.title.to_ascii_lowercase().contains(query)
        || svc.tool_id.to_ascii_lowercase().contains(query)
        || svc.execution_mode.to_ascii_lowercase().contains(query)
        || svc.last_error.to_ascii_lowercase().contains(query)
}

fn metric_tile(ui: &mut Ui<'_>, label: &str, value: String, icon: IconName, warn: bool) {
    let t = ui.theme();
    ui.column()
        .w_fill()
        .px(12)
        .py(10)
        .gap(4)
        .bg_surface()
        .border(1, if warn { t.warning } else { t.border })
        .rounded_lg()
        .children(|ui| {
            ui.row().gap(6).items_center().children(|ui| {
                ui.icon(icon)
                    .size(14)
                    .text_color(if warn { t.warning } else { t.muted_foreground });
                ui.text(label).text_sm().muted();
            });
            ui.text(value)
                .text_size(18)
                .font_semibold()
                .tabular_nums(true)
                .text_color(if warn { t.warning } else { t.foreground });
        });
}

fn inline_metric(ui: &mut Ui<'_>, label: &str, value: String) {
    ui.column().gap(1).children(|ui| {
        ui.text(label).text_sm().muted();
        ui.text(value).text_sm().font_medium().mono();
    });
}

#[cfg(test)]
mod tests {
    use cpui::accesskit::{Action, ActionData, ActionRequest, NodeId, Role, TreeId};
    use cpui::{App, Context, Offscreen, Theme, Ui};
    use serde_json::{Value, json};

    use crate::Page;

    struct ViewsHarness {
        page: Page,
        snapshot: Value,
        commands: Vec<(String, Value)>,
    }

    impl ViewsHarness {
        fn new(snapshot: Value) -> Self {
            Self {
                page: Page::default(),
                snapshot,
                commands: Vec::new(),
            }
        }

        fn take_command(&mut self) -> Option<(String, Value)> {
            self.commands.drain(..).next()
        }
    }

    impl App for ViewsHarness {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            if let Some(cmd) = self.page.show(ui, &self.snapshot) {
                self.commands.push(cmd);
            }
        }
    }

    fn new_ctx() -> Context {
        Context::new(Theme {
            motion: 0.0,
            ..Theme::light()
        })
    }

    fn find_node(ctx: &Context, role: Role, label_contains: &str) -> Option<NodeId> {
        let tree = ctx.accessibility();
        tree.nodes.iter().find_map(|(id, node)| {
            if node.role() != role {
                return None;
            }
            let label = node.label().unwrap_or("");
            let value = node.value().unwrap_or("");
            (label.contains(label_contains) || value.contains(label_contains)).then_some(*id)
        })
    }

    fn all_texts(ctx: &Context) -> Vec<String> {
        let tree = ctx.accessibility();
        let mut out = Vec::new();
        for (_, node) in &tree.nodes {
            if let Some(label) = node.label()
                && !label.is_empty()
            {
                out.push(label.to_owned());
            }
            if let Some(value) = node.value()
                && !value.is_empty()
            {
                out.push(value.to_owned());
            }
        }
        out
    }

    fn click_node(
        ctx: &mut Context,
        target: &mut Offscreen,
        app: &mut ViewsHarness,
        id: NodeId,
    ) -> bool {
        let accepted = ctx.accessibility_action(ActionRequest {
            action: Action::Click,
            target_tree: TreeId::ROOT,
            target_node: id,
            data: None,
        });
        if accepted {
            ctx.frame(target, app);
        }
        accepted
    }

    fn set_value(
        ctx: &mut Context,
        target: &mut Offscreen,
        app: &mut ViewsHarness,
        id: NodeId,
        text: &str,
    ) -> bool {
        let accepted = ctx.accessibility_action(ActionRequest {
            action: Action::SetValue,
            target_tree: TreeId::ROOT,
            target_node: id,
            data: Some(ActionData::Value(text.into())),
        });
        if accepted {
            ctx.frame(target, app);
        }
        accepted
    }

    #[test]
    fn builtin_tools_replace_empty_package_wall() {
        let base_snapshot = json!({
            "_route": "packages",
            "packages": [],
            "tools": [
                {
                    "id": "paste-capture",
                    "title": "粘贴图片",
                    "description": "将剪贴板图片保存为文件。",
                    "state": "ready",
                    "enabled": true,
                    "module": "paste-image"
                },
                {
                    "id": "paste-preview",
                    "title": "图片预览",
                    "description": "预览已保存的图片。",
                    "state": "disabled",
                    "enabled": false,
                    "module": "paste-image"
                },
                {
                    "id": "ime-manager",
                    "title": "输入法管理",
                    "description": "按应用自动切换输入法。",
                    "state": "disabled",
                    "enabled": false,
                    "module": "ime-manager"
                }
            ],
            "services": [
                {
                    "id": "svc-notify",
                    "title": "通知同步服务",
                    "state": "active",
                    "executionMode": "managed",
                    "generation": 1,
                    "pid": 1234,
                    "lastError": "",
                    "uptime": 120,
                    "restartCount": 0,
                    "toolId": "paste-image"
                }
            ]
        });

        let mut target = Offscreen::new(1020.0, 820.0, 1.0).unwrap();
        let mut ctx = new_ctx();
        let mut app = ViewsHarness::new(base_snapshot.clone());
        ctx.frame(&mut target, &mut app);

        assert!(app.commands.is_empty(), "passive render must emit no commands");
        let texts = all_texts(&ctx);
        for forbidden in [
            "暂无已安装包",
            "宿主尚未报告任何已安装工具包",
            "共 0 个",
            "未安装",
            "缺失",
            "修复",
            "回滚",
            "卸载",
        ] {
            assert!(
                !texts.iter().any(|t| t.contains(forbidden)),
                "unexpected misleading text '{forbidden}' in {texts:?}"
            );
        }
        assert!(find_node(&ctx, Role::RadioButton, "安全可信").is_none());
        assert!(find_node(&ctx, Role::RadioButton, "需注意").is_none());

        for expected in [
            "内置工具",
            "2 个组件 · 3 项工具",
            "已启用 1 / 2",
            "无需单独下载或安装工具包",
            "随主程序内置",
            "粘贴图片",
            "图片预览",
            "输入法管理",
            "关联 1 个服务",
        ] {
            assert!(
                texts.iter().any(|t| t.contains(expected)),
                "missing built-in info '{expected}' in {texts:?}"
            );
        }

        let manage_btn = find_node(&ctx, Role::Button, "管理组件").expect("manage modules button");
        assert!(click_node(&mut ctx, &mut target, &mut app, manage_btn));
        assert_eq!(
            app.take_command(),
            Some(("navigate".to_owned(), json!({ "id": "modules" })))
        );

        let services_btn = find_node(&ctx, Role::Button, "查看服务").expect("view services button");
        assert!(click_node(&mut ctx, &mut target, &mut app, services_btn));
        assert_eq!(
            app.take_command(),
            Some(("navigate".to_owned(), json!({ "id": "services" })))
        );

        let cfg_ime = find_node(&ctx, Role::Button, "配置 输入法管理").expect("configure ime");
        assert!(click_node(&mut ctx, &mut target, &mut app, cfg_ime));
        assert_eq!(
            app.take_command(),
            Some(("navigate".to_owned(), json!({ "id": "settings" })))
        );
        assert_eq!(
            app.page.settings.selected_module.as_deref(),
            Some("ime-manager")
        );

        // Search filters live built-in modules cleanly.
        let search_input =
            find_node(&ctx, Role::TextInput, "搜索内置工具").expect("builtin search input");
        assert!(set_value(
            &mut ctx,
            &mut target,
            &mut app,
            search_input,
            "输入法"
        ));
        let filtered = all_texts(&ctx);
        assert!(filtered.iter().any(|t| t.contains("输入法管理")));
        assert!(!filtered.iter().any(|t| t.contains("图片预览")));
        assert!(filtered.iter().any(|t| t.contains("显示 1 / 2")));

        // System hub uses live built-in counts instead of "0 个安装包".
        app.snapshot = base_snapshot;
        app.snapshot["_route"] = json!("system");
        ctx.frame(&mut target, &mut app);
        let hub_texts = all_texts(&ctx);
        assert!(!hub_texts.iter().any(|t| t.contains("0 个安装包")));
        assert!(!hub_texts.iter().any(|t| t.contains("已安装包")));
        assert!(hub_texts.iter().any(|t| t.contains("内置工具")));
        assert!(hub_texts.iter().any(|t| t.contains("内置 3 项工具")));
        let hub_pkg_btn =
            find_node(&ctx, Role::Button, "更新与内置工具").expect("hub builtin tools button");
        assert!(click_node(&mut ctx, &mut target, &mut app, hub_pkg_btn));
        assert_eq!(
            app.take_command(),
            Some(("navigate".to_owned(), json!({ "id": "packages" })))
        );

        // Empty modules route keeps empty heading without dead-end wording.
        app.snapshot = json!({ "_route": "modules", "tools": [] });
        ctx.frame(&mut target, &mut app);
        let empty_mod_texts = all_texts(&ctx);
        assert!(empty_mod_texts.iter().any(|t| t.contains("暂无已注册组件")));
        assert!(empty_mod_texts.iter().any(|t| t.contains("无需单独安装")));
        assert!(!empty_mod_texts.iter().any(|t| t.contains("宿主尚未报告")));
        let mod_services =
            find_node(&ctx, Role::Button, "查看服务").expect("empty modules services button");
        assert!(click_node(&mut ctx, &mut target, &mut app, mod_services));
        assert_eq!(
            app.take_command(),
            Some(("navigate".to_owned(), json!({ "id": "services" })))
        );

        // Empty packages + empty modules keeps existing contract text with guided navigation.
        app.snapshot = json!({ "_route": "packages", "packages": [], "tools": [] });
        ctx.frame(&mut target, &mut app);
        let empty_pkg_texts = all_texts(&ctx);
        assert!(empty_pkg_texts.iter().any(|t| t.contains("暂无已安装包")));
        assert!(
            empty_pkg_texts
                .iter()
                .any(|t| t.contains("无需单独下载或安装工具包"))
        );
        assert!(!empty_pkg_texts.iter().any(|t| t.contains("共 0 个")));
        assert!(!empty_pkg_texts.iter().any(|t| t.contains("宿主尚未报告")));
        let go_modules =
            find_node(&ctx, Role::Button, "前往组件").expect("empty packages modules button");
        assert!(click_node(&mut ctx, &mut target, &mut app, go_modules));
        assert_eq!(
            app.take_command(),
            Some(("navigate".to_owned(), json!({ "id": "modules" })))
        );
    }

    fn enrolled_ota_snapshot() -> Value {
        json!({
            "_route": "packages",
            "maintenanceEnrolled": true,
            "packages": [],
            "tools": [],
            "ota": {
                "checkedAtUtc": "2026-12-26T04:55:00Z",
                "channel": "stable",
                "platform": "win-x64",
                "mode": "installed",
                "installed": true,
                "currentVersion": "1.0.0",
                "latestVersion": "1.2.0",
                "available": true,
                "signed": true,
                "source": "https://github.com/dqtz5vpvj9-create/MyPowerTools",
                "package": {
                    "kind": "full",
                    "asset": "MyPowerTools-win-x64.zip",
                    "sha256": "abc123",
                    "size": 2048
                },
                "closure": {
                    "targets": [{ "id": "shell", "displayName": "MyPowerTools" }]
                }
            }
        })
    }

    #[test]
    fn enrolled_user_click_applies_signed_update_once() {
        let mut target = Offscreen::new(1020.0, 820.0, 1.0).unwrap();
        let mut ctx = new_ctx();
        let mut app = ViewsHarness::new(enrolled_ota_snapshot());

        // Passive render must never emit ota.apply automatically or open a dialog.
        ctx.frame(&mut target, &mut app);
        assert!(app.commands.is_empty(), "passive render must emit no commands");
        assert!(app.page.pending_confirm.is_none());
        assert!(find_node(&ctx, Role::Button, "关闭并升级").is_none());

        // A single intentional click emits ota.apply immediately with exact validated consent.
        let apply_btn = find_node(&ctx, Role::Button, "应用更新").expect("apply button");
        assert!(click_node(&mut ctx, &mut target, &mut app, apply_btn));
        assert_eq!(
            app.commands,
            vec![(
                "ota.apply".to_owned(),
                json!({
                    "confirmed": true,
                    "channel": "stable",
                    "consent": {
                        "currentVersion": "1.0.0",
                        "latestVersion": "1.2.0",
                        "installerName": "MyPowerTools-win-x64.zip",
                        "closure": {
                            "targets": [{ "id": "shell", "displayName": "MyPowerTools" }]
                        }
                    }
                })
            )]
        );
        assert!(app.page.pending_confirm.is_none());
        assert!(find_node(&ctx, Role::Button, "关闭并升级").is_none());

        // Subsequent renders and repeated clicks before host enters busy emit no second command.
        app.commands.clear();
        ctx.frame(&mut target, &mut app);
        assert!(app.commands.is_empty());
        let apply_btn_again = find_node(&ctx, Role::Button, "应用更新").expect("apply button");
        let _ = click_node(&mut ctx, &mut target, &mut app, apply_btn_again);
        assert!(app.commands.is_empty());
        assert!(app.page.pending_confirm.is_none());
    }

    #[test]
    fn untrusted_or_changed_ota_never_bypasses_confirmation() {
        // Un-enrolled, nested marker, custom/dev installs, missing channel, and installer mismatch
        // must keep using the second confirmation dialog.
        let mut nested_marker = enrolled_ota_snapshot();
        nested_marker.as_object_mut().unwrap().remove("maintenanceEnrolled");
        nested_marker["ota"]["maintenanceEnrolled"] = json!(true);

        let mut string_marker = enrolled_ota_snapshot();
        string_marker["maintenanceEnrolled"] = json!("true");

        let mut un_enrolled = enrolled_ota_snapshot();
        un_enrolled["maintenanceEnrolled"] = json!(false);

        let mut missing_marker = enrolled_ota_snapshot();
        missing_marker.as_object_mut().unwrap().remove("maintenanceEnrolled");

        let mut dev_overlay = enrolled_ota_snapshot();
        dev_overlay["ota"]["mode"] = json!("dev-overlay");

        let mut custom_mode = enrolled_ota_snapshot();
        custom_mode["ota"]["mode"] = json!("custom");

        let mut missing_mode = enrolled_ota_snapshot();
        missing_mode["ota"].as_object_mut().unwrap().remove("mode");

        let mut not_installed = enrolled_ota_snapshot();
        not_installed["ota"]["installed"] = json!(false);

        let mut unmanaged = enrolled_ota_snapshot();
        unmanaged["ota"]["isVelopackManagedInstall"] = json!(false);

        let mut missing_channel = enrolled_ota_snapshot();
        missing_channel["ota"].as_object_mut().unwrap().remove("channel");

        let mut mismatched_installer_channel = enrolled_ota_snapshot();
        mismatched_installer_channel["ota"]["installer"] = json!({
            "kind": "velopack",
            "channel": "nightly"
        });

        for (case, snap) in [
            ("missing_marker", missing_marker),
            ("un_enrolled", un_enrolled.clone()),
            ("nested_marker", nested_marker),
            ("string_marker", string_marker),
            ("dev_overlay", dev_overlay),
            ("custom_mode", custom_mode),
            ("missing_mode", missing_mode),
            ("not_installed", not_installed),
            ("unmanaged", unmanaged),
            ("missing_channel", missing_channel),
            ("mismatched_installer_channel", mismatched_installer_channel),
        ] {
            let mut target = Offscreen::new(1020.0, 820.0, 1.0).unwrap();
            let mut ctx = new_ctx();
            let mut app = ViewsHarness::new(snap);
            ctx.frame(&mut target, &mut app);
            assert!(app.commands.is_empty(), "{case}: passive render emitted command");
            let apply_btn = find_node(&ctx, Role::Button, "应用更新").expect("apply button");
            assert!(click_node(&mut ctx, &mut target, &mut app, apply_btn));
            assert!(app.commands.is_empty(), "{case}: bypassed confirmation");
            assert!(app.page.pending_confirm.is_some(), "{case}: missing confirm dialog");
            assert!(
                find_node(&ctx, Role::Button, "关闭并升级").is_some(),
                "{case}: confirm button missing"
            );
        }

        // Verify the un-enrolled consent path still emits ota.apply after explicit confirmation.
        let mut target = Offscreen::new(1020.0, 820.0, 1.0).unwrap();
        let mut ctx = new_ctx();
        let mut app = ViewsHarness::new(un_enrolled);
        ctx.frame(&mut target, &mut app);
        let apply_btn = find_node(&ctx, Role::Button, "应用更新").expect("apply button");
        assert!(click_node(&mut ctx, &mut target, &mut app, apply_btn));
        let confirm_btn = find_node(&ctx, Role::Button, "关闭并升级").expect("confirm button");
        assert!(click_node(&mut ctx, &mut target, &mut app, confirm_btn));
        assert_eq!(app.commands.len(), 1);
        assert_eq!(app.commands[0].0, "ota.apply");

        // Unsigned, downgrade, same-version, and local channel stay blocked completely.
        let mut unsigned = enrolled_ota_snapshot();
        unsigned["ota"]["signed"] = json!(false);
        let mut downgrade = enrolled_ota_snapshot();
        downgrade["ota"]["currentVersion"] = json!("1.3.0");
        let mut same_version = enrolled_ota_snapshot();
        same_version["ota"]["latestVersion"] = json!("1.0.0");
        let mut local_channel = enrolled_ota_snapshot();
        local_channel["ota"]["channel"] = json!("local");
        for (case, snap) in [
            ("unsigned", unsigned),
            ("downgrade", downgrade),
            ("same_version", same_version),
            ("local_channel", local_channel),
        ] {
            let mut target = Offscreen::new(1020.0, 820.0, 1.0).unwrap();
            let mut ctx = new_ctx();
            let mut app = ViewsHarness::new(snap);
            ctx.frame(&mut target, &mut app);
            let apply_btn = find_node(&ctx, Role::Button, "应用更新").expect("apply button");
            let _ = click_node(&mut ctx, &mut target, &mut app, apply_btn);
            assert!(app.commands.is_empty(), "{case}: must not emit ota.apply");
            assert!(app.page.pending_confirm.is_none(), "{case}: must not open confirm dialog");
        }

        // Changed channel, changed version, newly appeared closure target, or newly flipped
        // enrollment marker between render and click must fall back to confirmation.
        let mutations: [(&str, Box<dyn Fn(&mut Value)>); 4] = [
            ("changed_channel", Box::new(|v| v["ota"]["channel"] = json!("nightly"))),
            ("new_version", Box::new(|v| v["ota"]["latestVersion"] = json!("1.3.0"))),
            (
                "new_closure_target",
                Box::new(|v| {
                    v["ota"]["closure"]["targets"] = json!([
                        { "id": "shell", "displayName": "MyPowerTools" },
                        { "id": "runner", "displayName": "MyPowerTools Runner" }
                    ]);
                }),
            ),
            (
                "newly_enrolled",
                Box::new(|v| v["maintenanceEnrolled"] = json!(true)),
            ),
        ];
        for (case, mutate) in mutations {
            let mut initial = enrolled_ota_snapshot();
            if case == "newly_enrolled" {
                initial["maintenanceEnrolled"] = json!(false);
            }
            let mut target = Offscreen::new(1020.0, 820.0, 1.0).unwrap();
            let mut ctx = new_ctx();
            let mut app = ViewsHarness::new(initial);
            ctx.frame(&mut target, &mut app);
            let apply_btn = find_node(&ctx, Role::Button, "应用更新").expect("apply button");
            mutate(&mut app.snapshot);
            assert!(click_node(&mut ctx, &mut target, &mut app, apply_btn));
            assert!(app.commands.is_empty(), "{case}: bypassed confirmation on click change");
            assert!(app.page.pending_confirm.is_some(), "{case}: missing confirm dialog");
            assert!(
                find_node(&ctx, Role::Button, "关闭并升级").is_some(),
                "{case}: confirm button missing"
            );
        }
    }
}
