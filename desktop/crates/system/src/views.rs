//! Views for system hub, modules, services, packages (with optional OTA details and package trust
//! metadata), and permissions & audit.

use cpui::{CursorIcon, IconName, Style, Ui};
use serde_json::{Value, json};

use crate::confirm::{ConfirmAction, PendingConfirm};
use crate::model::{
    OtaSnapshot, PackageEntry, Route, SnapshotData, format_bytes, format_version,
    ota_status_label, ota_status_tone, state_label, state_tone,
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
                        ui.text(data.route.description()).text_sm().muted();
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
            ui.alert("正在等待宿主完成当前操作，操作控件已暂时锁定。")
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
        metric_tile(
            ui,
            "已安装包",
            data.packages.len().to_string(),
            IconName::Package,
            attention_packages > 0,
        );
        metric_tile(
            ui,
            "审计记录",
            data.audit.len().to_string(),
            IconName::ShieldCheck,
            false,
        );
    });

    if attention_services > 0 {
        ui.row().w_fill().gap(8).items_center().children(|ui| {
            ui.alert(format_args!(
                "有 {attention_services} 个后台服务处于降级、故障或包含错误记录。"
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
            Some(v) => format!("发现新版本 {}，可前往安装包页面查看详情并升级。", format_version(v)),
            None => "发现可用的产品更新，可前往安装包页面查看详情并升级。".to_owned(),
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
                    Route::Packages => Some(format!("{} 个安装包", data.packages.len())),
                    Route::Permissions => Some(format!("{} 条记录", data.audit.len())),
                    Route::Settings => Some(format!("{} 个模块", data.settings_modules.len())),
                    Route::System => None,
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
                                ui.text(route.description()).text_sm().muted().line_clamp(2);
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
                if ui.button("前往安装包").ghost().small().clicked() && cmd.is_none() {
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
            .placeholder("搜索组件名称、ID 或说明")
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
        ui.empty("暂无已注册组件")
            .icon(IconName::Modules)
            .description("宿主尚未报告任何工具或组件。");
        return None;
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
        .filter(|m| {
            query.is_empty()
                || m.title.to_ascii_lowercase().contains(&query)
                || m.id.to_ascii_lowercase().contains(&query)
                || m.description.to_ascii_lowercase().contains(&query)
                || m.tools.iter().any(|tool| {
                    tool.id.to_ascii_lowercase().contains(&query)
                        || tool.title.to_ascii_lowercase().contains(&query)
                })
        })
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
                "有 {attention_count} 个服务出现故障、降级或最近错误记录。"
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
            .placeholder("搜索服务名称、ID 或所属工具")
            .icon(IconName::Search)
            .clearable()
            .small()
            .w_fill();
        let options = [
            (ServiceStateFilter::All, "全部状态"),
            (ServiceStateFilter::Active, "运行中"),
            (ServiceStateFilter::Inactive, "已停止"),
            (ServiceStateFilter::Degraded, "降级"),
            (ServiceStateFilter::Failed, "故障"),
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
            .description("宿主尚未报告任何受管或独立后台服务。");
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
                                    inline_metric(ui, "代次", svc.generation.to_string());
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
            .placeholder("搜索安装包名称、ID、发布者或版本")
            .icon(IconName::Search)
            .clearable()
            .small()
            .w_fill();
        ui.segmented(filter)
            .small()
            .aria_label("安装包信任筛选")
            .children(|group| {
                group.item(PackageFilter::All, "全部");
                group.item(PackageFilter::Trusted, "已信任");
                group.item(PackageFilter::Attention, "需注意");
            });
        if visible.len() == data.packages.len() {
            ui.badge(format_args!("共 {} 个", data.packages.len()));
        } else {
            ui.badge(format_args!("显示 {} / {}", visible.len(), data.packages.len()));
        }
    });

    if data.packages.is_empty() {
        ui.empty("暂无已安装包")
            .icon(IconName::Package)
            .description("宿主尚未报告任何已安装工具包。");
        return cmd;
    }

    if visible.is_empty() {
        ui.empty("没有匹配的安装包")
            .icon(IconName::Search)
            .description("请调整搜索关键字或信任筛选条件。");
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
                                            ui.text(format_args!("发布者：{publisher}"))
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
                                        .button("回滚")
                                        .icon(IconName::Rollback)
                                        .outline()
                                        .small()
                                        .aria_label(format!("回滚 {}", pkg.title))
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
                            let detail_cmd = ui.collapsible("信任与详情").children(|ui| {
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

fn package_attention_summary(pkg: &PackageEntry) -> String {
    if let Some(first_error) = pkg.trust_issues.iter().find(|i| i.is_error()) {
        return format!("信任校验异常：{}", first_error.message);
    }
    if let Some(first_issue) = pkg.trust_issues.first() {
        return format!("信任提示：{}", first_issue.message);
    }
    let issues = pkg.effective_issue_count();
    if issues > 0 {
        return format!("检测到 {issues} 项包完整性或签名校验问题，请展开“信任与详情”查看。");
    }
    if let Some(trust_state) = &pkg.trust_state {
        return format!("当前信任状态：{}。", state_label(trust_state));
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
                list.item("发布者").text(publisher);
            }
            if let Some(policy) = &pkg.trust_policy {
                list.item("信任策略").text(policy);
            }
            if let Some(trust_state) = &pkg.trust_state {
                list.item("信任状态").children(|ui| {
                    ui.badge(state_label(trust_state))
                        .tone(state_tone(trust_state));
                });
            }
            if let Some(hook) = &pkg.signing_hook {
                list.item("签名钩子").text(hook);
            }
            if let Some(count) = pkg.trust_issue_count {
                list.item("问题数量").text(count);
            }
            if let Some(hashes) = &pkg.hashes {
                list.item("哈希清单").children(|ui| {
                    ui.text(hashes).mono().selectable().w_fill();
                });
            }
            if let Some(sig) = &pkg.signature_path {
                list.item("签名路径").children(|ui| {
                    ui.text(sig).mono().selectable().w_fill();
                });
            }
            if let Some(count) = pkg.module_count {
                list.item("模块数量").text(count);
            }
            if let Some(count) = pkg.shared_runtime_count {
                list.item("共享运行时").text(count);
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
                    ui.text("校验问题").text_sm().font_medium();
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
                                ui.text("产品更新 (OTA)").font_semibold();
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
                                        parts.push(format!("开发覆盖 {overlay}"));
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
                                ui.text("请先检查更新以获取版本和签名信息；应用更新前将弹出确认提示。")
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
                            .disabled(actions_locked || apply_ready.is_none())
                            .clicked()
                            && let Some((channel, consent)) = apply_ready
                        {
                            *pending_confirm = Some(PendingConfirm::ota(
                                channel.clone(),
                                consent.clone(),
                            ));
                        }
                    });
                });

            if let Some(reason) = apply_blocked_reason {
                ui.alert(reason).warning();
            }

            if let Some(o) = ota {
                if let Some(overlay) = &o.overlay_version {
                    ui.alert(format_args!(
                        "当前为开发覆盖（{overlay}）。升级后会切换为发行版，不会自动恢复本地调试覆盖。"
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
                    ui.collapsible("更新与安装器详情").children(|ui| {
                        show_ota_metadata(ui, o);
                    });
                }
            }
        });

    cmd
}

fn show_ota_metadata(ui: &mut Ui<'_>, ota: &OtaSnapshot) {
    ui.description_list().children(|list| {
        if let Some(channel) = &ota.channel {
            list.item("更新渠道").text(channel);
        }
        if let Some(mode) = &ota.mode {
            list.item("安装模式").text(mode);
        }
        if let Some(signed) = ota.signed {
            list.item("签名状态").children(|ui| {
                if signed {
                    ui.badge("已签名").success();
                } else {
                    ui.badge("未签名").danger();
                }
            });
        }
        if let Some(source) = &ota.source {
            list.item("更新源").children(|ui| {
                ui.text(source).mono().selectable().w_fill();
            });
        }
        if let Some(has_delta) = ota.has_delta {
            list.item("增量更新").text(if has_delta {
                "支持增量包"
            } else {
                "全量包"
            });
        }
        if let Some(managed) = ota.managed_install {
            list.item("托管安装").text(if managed { "是" } else { "否" });
        }
        if let Some(health_ok) = ota.health_ok {
            list.item("健康检查").children(|ui| {
                if health_ok {
                    ui.badge("通过").success();
                } else {
                    ui.badge("未通过").danger();
                }
            });
        }
        if let Some(msg) = &ota.health_message {
            list.item("健康详情").text(msg);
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
                list.item("安装器").text(name);
            }
            if let Some(kind) = &installer.kind {
                list.item("安装器类型").text(kind);
            }
            if let Some(channel) = &installer.channel {
                list.item("安装器渠道").text(channel);
            }
            if let Some(platform) = &installer.platform {
                list.item("目标平台").children(|ui| {
                    ui.text(platform).mono();
                });
            }
            if let Some(dist) = &installer.distribution {
                list.item("分发模式").text(dist);
            }
            if let Some(source) = &installer.source {
                list.item("安装器来源").children(|ui| {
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
                list.item("SHA-256").children(|ui| {
                    ui.text(sha).mono().selectable().w_fill();
                });
            }
            if let Some(sig) = &installer.signature {
                list.item("签名信息").children(|ui| {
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
                list.item("受管安装器").text(if managed { "是" } else { "否" });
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

    ui.alert("涉及系统服务、安装目录与敏感权限的操作均由宿主 Broker 执行并记录审计日志。")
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
            .placeholder("搜索模块、动作、结果或原因")
            .icon(IconName::Search)
            .clearable()
            .small()
            .w_fill();
        ui.segmented(filter)
            .small()
            .aria_label("审计结果筛选")
            .children(|group| {
                group.item(AuditFilter::All, "全部");
                group.item(AuditFilter::Success, "允许/成功");
                group.item(AuditFilter::Failure, "拒绝/失败");
            });
    });

    if data.audit.is_empty() {
        ui.empty("暂无权限审计记录")
            .icon(IconName::Shield)
            .description("当模块发起特权操作时，执行结果与原因会显示在此处。");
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
        ui.empty("没有匹配的审计记录")
            .icon(IconName::Search)
            .description("请调整搜索关键字或结果筛选。");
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
