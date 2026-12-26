use cpui::accesskit::Role;
use cpui::{IconName, Style, Tone, Ui};
use serde_json::json;

use crate::snapshot::{
    ActivityEntry, AlertEntry, SnapshotView, TaskEntry, ToolEntry, alert_level,
    push_tool_read_state_counts, resolve_tool_icon, task_status, tool_is_enabled_effective,
    tool_read_hint, tool_status_for,
};
use crate::theme::WorkspacePalette;
use crate::widgets::{
    FocusSurface, focus_surface, panel_card, progress_bar, section_header, status_dot, status_pill,
    tone_colors, tone_text_color, tool_icon_tile,
};
use crate::{Workspace, WorkspaceEvent, emit};

const MAX_QUICK_TOOLS: usize = 6;
const MAX_ACTIVITY_ROWS: usize = 10;

pub(crate) fn render_home(
    ws: &mut Workspace,
    ui: &mut Ui<'_>,
    snapshot: &SnapshotView,
    palette: &WorkspacePalette,
    event: &mut Option<WorkspaceEvent>,
) {
    let t = &palette.theme;
    let available = ui.available_width();
    let compact = available < 690.0;
    let pad = if compact { 12.0 } else { 20.0 };
    let outer_gap = if compact { 14.0 } else { 18.0 };
    let section_gap = if compact { 12.0 } else { 16.0 };
    let wide = available >= 760.0;

    ui.scroll().fill().bg(t.background).children(|ui| {
        ui.column().w_fill().p(pad).items_center().children(|ui| {
            ui.column()
                .w_fill()
                .max_w(1120)
                .gap(outer_gap)
                .children(|ui| {
                    render_home_header(ui, snapshot, palette, event);

                    if let Some(error) = snapshot.service_error.as_deref() {
                        render_service_error_banner(ui, error, snapshot.connected, event);
                    }

                    if wide {
                        ui.grid_cols(2)
                            .col_weights(&[1.3, 1.0])
                            .gap(section_gap)
                            .items_start()
                            .children(|ui| {
                                ui.column().w_fill().gap(section_gap).children(|ui| {
                                    render_tasks_section(ui, snapshot, palette, event);
                                    render_quick_actions_section(
                                        ws, ui, snapshot, compact, palette, event,
                                    );
                                });
                                ui.column().w_fill().gap(section_gap).children(|ui| {
                                    render_alerts_section(ui, snapshot, palette, event);
                                    render_activity_section(ui, snapshot, palette, event);
                                });
                            });
                    } else {
                        ui.column().w_fill().gap(section_gap).children(|ui| {
                            render_tasks_section(ui, snapshot, palette, event);
                            render_alerts_section(ui, snapshot, palette, event);
                            render_quick_actions_section(ws, ui, snapshot, compact, palette, event);
                            render_activity_section(ui, snapshot, palette, event);
                        });
                    }
                });
        });
    });
}

fn render_home_header(
    ui: &mut Ui<'_>,
    snapshot: &SnapshotView,
    palette: &WorkspacePalette,
    event: &mut Option<WorkspaceEvent>,
) {
    let t = &palette.theme;
    let subtitle = build_home_subtitle(snapshot);

    ui.row().w_fill().gap(12).items_center().children(|ui| {
        ui.column().w_fill().gap(3).children(|ui| {
            ui.title("工作台");
            ui.text(subtitle)
                .text_sm()
                .text_color(t.muted_foreground)
                .tabular_nums(true)
                .truncate();
        });
        if ui
            .button("全部工具")
            .icon(IconName::Modules)
            .outline()
            .small()
            .clicked()
        {
            emit(event, "navigate", json!({ "id": "tools" }));
        }
    });
}

fn render_service_error_banner(
    ui: &mut Ui<'_>,
    error: &str,
    connected: Option<bool>,
    event: &mut Option<WorkspaceEvent>,
) {
    let partial = connected == Some(true);
    let title = if partial {
        "服务状态部分异常"
    } else {
        "服务连接异常"
    };
    ui.column().w_fill().gap(6).children(|ui| {
        if partial {
            ui.alert(error).warning().title(title);
        } else {
            ui.alert(error).danger().title(title);
        }
        ui.row().w_fill().justify_end().children(|ui| {
            if ui.button("查看系统状态").outline().small().clicked() {
                emit(event, "navigate", json!({ "id": "system" }));
            }
        });
    });
}

fn build_home_subtitle(snapshot: &SnapshotView) -> String {
    if snapshot.tools.is_empty() && snapshot.tasks.is_empty() && snapshot.alerts.is_empty() {
        if snapshot.service_error.is_some() {
            return match snapshot.connected {
                Some(true) => "已连接服务，但获取数据时出现异常。".to_string(),
                _ => "连接服务失败，请查看异常详情或系统状态。".to_string(),
            };
        }
        return match snapshot.connected {
            Some(false) => "服务未连接，连接后将显示实时工具与任务。".to_string(),
            Some(true) => "暂无已安装工具，可在全部工具中查看状态。".to_string(),
            None => "等待服务状态同步。".to_string(),
        };
    }

    let mut parts = Vec::new();
    if !snapshot.tools.is_empty() {
        parts.push(format!("{} 个工具", snapshot.tools.len()));
        push_tool_read_state_counts(snapshot, &mut parts);
    }
    let active_tasks = snapshot.active_task_count();
    if active_tasks > 0 {
        parts.push(format!("{active_tasks} 项任务运行中"));
    }
    let attention_items = snapshot.alerts.len();
    if attention_items > 0 {
        parts.push(format!("{attention_items} 项提醒"));
    } else {
        let attention_tools = snapshot.attention_tool_count();
        if attention_tools > 0 {
            parts.push(format!("{attention_tools} 个工具需关注"));
        }
    }
    parts.join(" · ")
}

fn render_tasks_section(
    ui: &mut Ui<'_>,
    snapshot: &SnapshotView,
    palette: &WorkspacePalette,
    event: &mut Option<WorkspaceEvent>,
) {
    ui.column().w_fill().gap(8).children(|ui| {
        let count = (!snapshot.tasks.is_empty()).then_some((snapshot.tasks.len(), Tone::Accent));
        section_header(ui, palette, IconName::Clock, "实时任务", count, None);

        panel_card(ui, palette, |ui| {
            if snapshot.tasks.is_empty() {
                compact_empty_row(
                    ui,
                    palette,
                    IconName::Check,
                    palette.theme.muted_foreground,
                    "当前没有正在执行的任务",
                );
            } else {
                for (idx, task) in snapshot.tasks.iter().enumerate() {
                    if idx > 0 {
                        ui.separator();
                    }
                    ui.key(&task.id, |ui| {
                        render_task_row(ui, task, palette, event);
                    });
                }
            }
        });
    });
}

fn render_task_row(
    ui: &mut Ui<'_>,
    task: &TaskEntry,
    palette: &WorkspacePalette,
    event: &mut Option<WorkspaceEvent>,
) {
    let t = &palette.theme;
    let info = task_status(&task.state);
    let cancellable = task.is_cancellable();
    let percent = (task.progress.clamp(0.0, 1.0) * 100.0).round() as u32;
    let pct_width = (38.0 * t.text_scale.max(1.0)).ceil();
    let progress_aria = format!("{} 进度", task.title);

    ui.column().w_fill().px(14).py(11).gap(8).children(|ui| {
        ui.row().w_fill().gap(8).items_center().children(|ui| {
            ui.text(&task.title)
                .text_size(13)
                .font_medium()
                .text_color(t.foreground)
                .truncate()
                .w_fill();
            status_pill(ui, palette, &info.label, info.tone);
            ui.text(format!("{percent}%"))
                .text_sm()
                .font_medium()
                .tabular_nums(true)
                .text_color(t.muted_foreground)
                .text_align(cpui::Align::End)
                .w(pct_width);
            let cancel_aria = format!("取消任务 {}", task.title);
            if ui
                .button("取消")
                .ghost()
                .small()
                .disabled(!cancellable)
                .aria_label(&cancel_aria)
                .clicked()
            {
                emit(event, "cancel", json!({ "id": task.id }));
            }
        });
        progress_bar(ui, palette, task.progress, info.tone, &progress_aria);
    });
}

fn render_alerts_section(
    ui: &mut Ui<'_>,
    snapshot: &SnapshotView,
    palette: &WorkspacePalette,
    event: &mut Option<WorkspaceEvent>,
) {
    ui.column().w_fill().gap(8).children(|ui| {
        let count = (!snapshot.alerts.is_empty())
            .then_some((snapshot.alerts.len(), snapshot.highest_alert_tone()));
        section_header(ui, palette, IconName::Warning, "需要关注", count, None);

        panel_card(ui, palette, |ui| {
            if snapshot.alerts.is_empty() {
                compact_empty_row(
                    ui,
                    palette,
                    IconName::Success,
                    palette.theme.success,
                    "运行平稳，暂无待处理提醒",
                );
            } else {
                let total = snapshot.alerts.len();
                for (idx, alert) in snapshot.alerts.iter().enumerate() {
                    if idx > 0 {
                        ui.separator();
                    }
                    let is_first = idx == 0;
                    let is_last = idx + 1 == total;
                    ui.key(idx, |ui| {
                        render_alert_row(ui, alert, snapshot, is_first, is_last, palette, event);
                    });
                }
            }
        });
    });
}

fn render_alert_row(
    ui: &mut Ui<'_>,
    alert: &AlertEntry,
    snapshot: &SnapshotView,
    is_first: bool,
    is_last: bool,
    palette: &WorkspacePalette,
    event: &mut Option<WorkspaceEvent>,
) {
    let t = &palette.theme;
    let level_info = alert_level(&alert.level);
    let has_tool = !alert.tool.is_empty();
    let tool_label = has_tool.then(|| {
        snapshot
            .find_tool(&alert.tool)
            .map(|tool| tool.title.clone())
            .unwrap_or_else(|| alert.tool.clone())
    });

    let title_text = if alert.title.is_empty() {
        if level_info.label.is_empty() {
            "需要关注"
        } else {
            level_info.label
        }
    } else {
        alert.title.as_str()
    };
    let inner_r = (t.radius_lg - 1.0).max(0.0);

    if has_tool {
        let aria = match (level_info.label.is_empty(), &tool_label) {
            (false, Some(label)) => format!("[{}] {title_text}，打开 {label}", level_info.label),
            (true, Some(label)) => format!("{title_text}，打开 {label}"),
            (false, None) => format!("[{}] {title_text}", level_info.label),
            (true, None) => title_text.to_string(),
        };
        let mut outer = Style::stack().w_fill();
        if is_first {
            outer = outer.rounded_t(inner_r);
        }
        if is_last {
            outer = outer.rounded_b(inner_r);
        }
        let activated = focus_surface(
            ui,
            Role::Button,
            &aria,
            (!alert.body.is_empty()).then_some(alert.body.as_str()),
            tool_label.as_deref(),
            FocusSurface {
                outer,
                inner: Style::row()
                    .w_fill()
                    .px(12)
                    .py(10)
                    .gap(10)
                    .items_center(),
                hover_bg: palette.subtle_hover,
                active_bg: t.muted,
                hover_border: None,
                disabled: false,
                radius: inner_r,
                build: |ui: &mut Ui<'_>| {
                    render_alert_row_body(
                        ui,
                        title_text,
                        &alert.body,
                        level_info,
                        tool_label.as_deref(),
                        true,
                        palette,
                    );
                },
            },
        );
        if activated {
            emit(event, "navigate", json!({ "id": alert.tool }));
        }
    } else {
        ui.row()
            .w_fill()
            .px(12)
            .py(10)
            .gap(10)
            .items_center()
            .children(|ui| {
                render_alert_row_body(ui, title_text, &alert.body, level_info, None, false, palette);
            });
    }
}

fn render_alert_row_body(
    ui: &mut Ui<'_>,
    title: &str,
    body: &str,
    level_info: crate::snapshot::AlertLevelInfo,
    tool_label: Option<&str>,
    clickable: bool,
    palette: &WorkspacePalette,
) {
    let t = &palette.theme;
    let (accent_color, soft_bg) = tone_colors(palette, level_info.tone);
    let badge_fg = tone_text_color(palette, level_info.tone);
    ui.row().w(3).h(28).rounded_full().bg(accent_color);
    ui.icon(level_info.icon).size(14).text_color(accent_color);
    ui.column().w_fill().gap(2).children(|ui| {
        ui.row().w_fill().gap(6).items_center().children(|ui| {
            ui.text(title)
                .text_size(13)
                .font_medium()
                .text_color(t.foreground)
                .truncate();
            if !level_info.label.is_empty() {
                ui.row()
                    .px(5)
                    .py(1)
                    .bg(soft_bg)
                    .rounded(t.radius_sm)
                    .children(|ui| {
                        ui.text(level_info.label)
                            .text_size(11)
                            .font_medium()
                            .text_color(badge_fg);
                    });
            }
        });
        if !body.is_empty() {
            ui.text(body)
                .text_sm()
                .text_color(t.muted_foreground)
                .line_clamp(2);
        }
    });
    if let Some(label) = tool_label {
        ui.row()
            .px(5)
            .py(2)
            .bg(t.muted)
            .rounded(t.radius_sm)
            .children(|ui| {
                ui.text(label)
                    .text_size(11)
                    .text_color(t.muted_foreground)
                    .truncate();
            });
    }
    if clickable {
        ui.icon(IconName::ChevronRight)
            .size(14)
            .text_color(t.muted_foreground);
    }
}

fn render_quick_actions_section(
    ws: &mut Workspace,
    ui: &mut Ui<'_>,
    snapshot: &SnapshotView,
    compact: bool,
    palette: &WorkspacePalette,
    event: &mut Option<WorkspaceEvent>,
) {
    let has_custom_pins = !ws.pinned_quick_tools.is_empty();
    let t = &palette.theme;

    ui.column().w_fill().gap(8).children(|ui| {
        ui.row()
            .w_fill()
            .min_h(26)
            .gap(6)
            .items_center()
            .children(|ui| {
                ui.icon(IconName::Zap).size(14).text_color(t.muted_foreground);
                ui.text("快捷操作")
                    .text_size(13)
                    .font_semibold()
                    .text_color(t.foreground)
                    .truncate();
                ui.spacer();
                if has_custom_pins
                    && ui
                        .button("恢复默认")
                        .ghost()
                        .small()
                        .tooltip("清除自定义固定的快捷操作")
                        .clicked()
                {
                    ws.clear_quick_pins();
                }
                if ui.button("查看全部").link().small().clicked() {
                    emit(event, "navigate", json!({ "id": "tools" }));
                }
            });

        let quick_tools = snapshot.quick_tools(&ws.pinned_quick_tools, MAX_QUICK_TOOLS);
        if quick_tools.is_empty() {
            panel_card(ui, palette, |ui| {
                ui.row()
                    .w_fill()
                    .px(16)
                    .py(18)
                    .gap(12)
                    .items_center()
                    .children(|ui| {
                        tool_icon_tile(ui, palette, IconName::Modules, 32.0, false);
                        ui.column().w_fill().gap(2).children(|ui| {
                            ui.text("暂无可用工具")
                                .text_size(13)
                                .font_medium()
                                .text_color(t.foreground);
                            ui.text("已安装并启用的工具将在此处快捷显示。")
                                .text_sm()
                                .muted();
                        });
                        if ui.button("浏览工具").outline().small().clicked() {
                            emit(event, "navigate", json!({ "id": "tools" }));
                        }
                    });
            });
        } else {
            let min_col = if compact { 176 } else { 196 };
            ui.grid(min_col).gap(10).children(|ui| {
                for tool in quick_tools {
                    let pinned = ws.is_quick_pinned(&tool.id);
                    ui.key(&tool.id, |ui| {
                        render_quick_tool_tile(ui, tool, pinned, palette, event);
                    });
                }
            });
        }
    });
}

fn render_quick_tool_tile(
    ui: &mut Ui<'_>,
    tool: &ToolEntry,
    pinned: bool,
    palette: &WorkspacePalette,
    event: &mut Option<WorkspaceEvent>,
) {
    let t = &palette.theme;
    let info = tool_status_for(tool);
    let enabled = tool_is_enabled_effective(tool);
    let read_hint = tool_read_hint(tool);
    let (dot_color, _) = tone_colors(palette, info.tone);
    let icon = resolve_tool_icon(tool);
    let aria = if enabled {
        format!("打开 {}", tool.title)
    } else {
        format!("{}（已禁用）", tool.title)
    };
    let description = if !enabled {
        Some("该工具已禁用".to_string())
    } else if let Some(hint) = read_hint.as_deref() {
        if !tool.description.is_empty() {
            Some(format!("{} · {}：{hint}", tool.description, info.label))
        } else {
            Some(format!("{}：{hint}", info.label))
        }
    } else if !tool.description.is_empty() {
        Some(tool.description.clone())
    } else {
        None
    };

    let mut outer = Style::stack()
        .w_fill()
        .min_h(88)
        .bg(t.surface)
        .border(1, t.border)
        .rounded(t.radius_lg);
    if !palette.is_dark {
        outer = outer.shadow(4, 1, t.shadow);
    }

    let activated = focus_surface(
        ui,
        Role::Button,
        &aria,
        description.as_deref(),
        description.as_deref(),
        FocusSurface {
            outer,
            inner: Style::column().w_fill().p(12).gap(8),
            hover_bg: palette.subtle_hover,
            active_bg: t.muted,
            hover_border: Some(t.border_strong),
            disabled: !enabled,
            radius: t.radius_lg,
            build: |ui: &mut Ui<'_>| {
                ui.row().w_fill().gap(9).items_center().children(|ui| {
                    tool_icon_tile(ui, palette, icon, 30.0, tool.favorite && enabled);
                    ui.column().w_fill().gap(1).children(|ui| {
                        ui.text(&tool.title)
                            .text_size(13)
                            .font_semibold()
                            .text_color(t.foreground)
                            .truncate();
                        let meta = if !enabled {
                            info.label.as_str()
                        } else if !tool.category.is_empty() {
                            tool.category.as_str()
                        } else {
                            info.label.as_str()
                        };
                        ui.text(meta)
                            .text_size(11.5)
                            .text_color(t.muted_foreground)
                            .truncate();
                    });
                    if pinned {
                        ui.icon(IconName::Pin).size(12).text_color(palette.cobalt_ink);
                    }
                    if tool.favorite {
                        ui.icon(IconName::Star)
                            .size(12)
                            .text_color(palette.star_active);
                    }
                    status_dot(ui, dot_color, 6.0);
                });
                if !enabled {
                    ui.text(&info.label)
                        .text_sm()
                        .text_color(t.muted_foreground)
                        .truncate();
                } else if let Some(hint) = read_hint.as_deref() {
                    if !tool.description.is_empty() {
                        ui.text(&tool.description)
                            .text_sm()
                            .text_color(t.muted_foreground)
                            .line_clamp(2);
                    }
                    ui.row().w_fill().gap(6).items_center().children(|ui| {
                        status_pill(ui, palette, &info.label, info.tone);
                        ui.text(hint)
                            .text_size(11.5)
                            .text_color(match info.tone {
                                Tone::Warning | Tone::Danger => {
                                    tone_text_color(palette, info.tone)
                                }
                                _ => t.muted_foreground,
                            })
                            .truncate()
                            .w_fill();
                    });
                } else if !tool.description.is_empty() {
                    ui.text(&tool.description)
                        .text_sm()
                        .text_color(t.muted_foreground)
                        .line_clamp(2);
                } else {
                    ui.text(&info.label)
                        .text_sm()
                        .text_color(t.muted_foreground)
                        .truncate();
                }
            },
        },
    );
    if activated {
        emit(event, "navigate", json!({ "id": tool.id }));
    }
}

fn render_activity_section(
    ui: &mut Ui<'_>,
    snapshot: &SnapshotView,
    palette: &WorkspacePalette,
    event: &mut Option<WorkspaceEvent>,
) {
    ui.column().w_fill().gap(8).children(|ui| {
        section_header(ui, palette, IconName::History, "最近动态", None, None);

        panel_card(ui, palette, |ui| {
            if snapshot.activity.is_empty() {
                compact_empty_row(
                    ui,
                    palette,
                    IconName::History,
                    palette.theme.muted_foreground,
                    "暂无最近动态",
                );
            } else {
                let total = snapshot.activity.len().min(MAX_ACTIVITY_ROWS);
                for (idx, item) in snapshot.activity.iter().take(MAX_ACTIVITY_ROWS).enumerate() {
                    if idx > 0 {
                        ui.separator();
                    }
                    let is_first = idx == 0;
                    let is_last = idx + 1 == total;
                    ui.key(idx, |ui| {
                        render_activity_row(ui, item, snapshot, is_first, is_last, palette, event);
                    });
                }
            }
        });
    });
}

fn render_activity_row(
    ui: &mut Ui<'_>,
    item: &ActivityEntry,
    snapshot: &SnapshotView,
    is_first: bool,
    is_last: bool,
    palette: &WorkspacePalette,
    event: &mut Option<WorkspaceEvent>,
) {
    let t = &palette.theme;
    let has_tool = !item.tool.is_empty();
    let tool_label = has_tool.then(|| {
        snapshot
            .find_tool(&item.tool)
            .map(|tool| tool.title.clone())
            .unwrap_or_else(|| item.tool.clone())
    });
    let inner_r = (t.radius_lg - 1.0).max(0.0);

    if has_tool {
        let aria = match &tool_label {
            Some(label) => format!("{} ({label})", item.title),
            None => item.title.clone(),
        };
        let mut outer = Style::stack().w_fill();
        if is_first {
            outer = outer.rounded_t(inner_r);
        }
        if is_last {
            outer = outer.rounded_b(inner_r);
        }
        let activated = focus_surface(
            ui,
            Role::Button,
            &aria,
            None,
            None,
            FocusSurface {
                outer,
                inner: Style::row().w_fill().px(12).py(9).gap(9).items_center(),
                hover_bg: palette.subtle_hover,
                active_bg: t.muted,
                hover_border: None,
                disabled: false,
                radius: inner_r,
                build: |ui: &mut Ui<'_>| {
                    render_activity_body(ui, item, tool_label.as_deref(), palette);
                },
            },
        );
        if activated {
            emit(event, "navigate", json!({ "id": item.tool }));
        }
    } else {
        ui.row()
            .w_fill()
            .px(12)
            .py(9)
            .gap(9)
            .items_center()
            .children(|ui| {
                render_activity_body(ui, item, None, palette);
            });
    }
}

fn render_activity_body(
    ui: &mut Ui<'_>,
    item: &ActivityEntry,
    tool_label: Option<&str>,
    palette: &WorkspacePalette,
) {
    let t = &palette.theme;
    status_dot(ui, palette.cobalt_ink.alpha(0.75), 5.0);
    ui.column().w_fill().gap(1).children(|ui| {
        ui.text(&item.title)
            .text_size(12.5)
            .text_color(t.foreground)
            .truncate();
        if let Some(label) = tool_label {
            ui.text(label)
                .text_size(11)
                .text_color(t.muted_foreground)
                .truncate();
        }
    });
    if !item.time.is_empty() {
        ui.text(&item.time)
            .text_size(11.5)
            .tabular_nums(true)
            .text_color(t.muted_foreground)
            .truncate();
    }
}

fn compact_empty_row(
    ui: &mut Ui<'_>,
    palette: &WorkspacePalette,
    icon: IconName,
    icon_color: cpui::Color,
    text: &str,
) {
    ui.row()
        .w_fill()
        .px(14)
        .py(16)
        .gap(8)
        .items_center()
        .children(|ui| {
            ui.icon(icon).size(14).text_color(icon_color);
            ui.text(text)
                .text_sm()
                .text_color(palette.theme.muted_foreground);
        });
}
