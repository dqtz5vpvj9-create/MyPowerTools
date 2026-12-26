use std::collections::HashSet;

use cpui::accesskit::Role;
use cpui::{IconName, Key, Shortcut, Style, Tone, Ui};
use serde_json::json;

use crate::snapshot::{
    AlertEntry, SnapshotView, TaskEntry, ToolEntry, alert_level, resolve_tool_icon, search_score,
    task_status, tool_is_enabled_effective,
};
use crate::theme::WorkspacePalette;
use crate::widgets::{
    FocusSurface, focus_surface, panel_card, progress_bar, section_header, status_pill,
    tone_colors, tone_text_color, tool_icon_tile,
};
use crate::{Workspace, WorkspaceEvent, emit};

const MAX_QUICK_TOOLS: usize = 6;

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
    let categories = enabled_categories(snapshot);

    if let Some(selected) = ws.home_category.as_deref()
        && !categories.iter().any(|c| c.eq_ignore_ascii_case(selected))
    {
        ws.home_category = None;
    }

    let focus_search = ui.shortcut_pressed(Shortcut::command('f'));
    if !ws.home_query.is_empty() && ui.key_pressed(Key::Escape) {
        ws.home_query.clear();
    }

    ui.scroll().fill().bg(t.background).children(|ui| {
        ui.column().w_fill().p(pad).items_center().children(|ui| {
            ui.column()
                .w_fill()
                .max_w(1360)
                .gap(outer_gap)
                .children(|ui| {
                    if let Some(error) = snapshot.service_error.as_deref() {
                        render_service_error_banner(ui, error, snapshot.connected, event);
                    }

                    // Show running tasks and alerts only when something actually needs attention.
                    if !snapshot.tasks.is_empty() {
                        render_tasks_section(ui, snapshot, palette, event);
                    }
                    if !snapshot.alerts.is_empty() {
                        render_alerts_section(ui, snapshot, palette, event);
                    }

                    if snapshot.tools.is_empty() {
                        render_empty_toolbox(ui, snapshot, palette, event);
                        return;
                    }

                    let search_submitted = render_toolbox_toolbar(
                        ws,
                        ui,
                        &categories,
                        palette,
                        compact,
                        focus_search,
                    );

                    let has_filter =
                        !ws.home_query.trim().is_empty() || ws.home_category.is_some();

                    if has_filter {
                        let visible = filtered_home_tools(ws, snapshot);
                        if search_submitted
                            && !ws.home_query.trim().is_empty()
                            && let Some(first) = visible.first()
                        {
                            emit(event, "navigate", json!({ "id": first.id }));
                        }

                        if visible.is_empty() {
                            panel_card(ui, palette, |ui| {
                                ui.empty("未找到匹配的工具")
                                    .icon(IconName::Search)
                                    .description("换个关键词试试，或清除当前筛选条件。")
                                    .children(|ui| {
                                        if ui.button("清除筛选").outline().clicked() {
                                            ws.home_query.clear();
                                            ws.home_category = None;
                                        }
                                    });
                            });
                        } else {
                            render_tool_grid(ui, &visible, ws, compact, true, palette, event);
                        }
                    } else {
                        render_quick_actions_section(ws, ui, snapshot, compact, palette, event);
                        render_categorized_toolbox(ws, ui, snapshot, &categories, compact, palette, event);
                    }
                });
        });
    });
}

fn enabled_categories(snapshot: &SnapshotView) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for tool in &snapshot.tools {
        if !tool_is_enabled_effective(tool) {
            continue;
        }
        let cat = tool.category.trim();
        if !cat.is_empty() && seen.insert(cat.to_ascii_lowercase()) {
            out.push(cat.to_string());
        }
    }
    out
}

fn render_toolbox_toolbar(
    ws: &mut Workspace,
    ui: &mut Ui<'_>,
    categories: &[String],
    palette: &WorkspacePalette,
    compact: bool,
    focus_search: bool,
) -> bool {
    let mut submitted = false;
    ui.column().w_fill().gap(10).children(|ui| {
        ui.row().w_fill().gap(10).items_center().children(|ui| {
            let resp = ui
                .text_input(&mut ws.home_query)
                .placeholder(if compact {
                    "搜索工具…"
                } else {
                    "搜索工具，例如：截图、卡顿清理、文件互传…"
                })
                .aria_label("搜索首页工具")
                .icon(IconName::Search)
                .clearable()
                .w_fill()
                .response();
            if focus_search {
                ui.focus(&resp);
            }
            submitted = resp.submitted();
        });

        if categories.len() >= 2 {
            ui.flow().w_fill().gap(6).children(|ui| {
                let all_active = ws.home_category.is_none();
                if home_category_chip(ui, palette, "全部工具", all_active) {
                    ws.home_category = None;
                }
                for category in categories {
                    let active = ws
                        .home_category
                        .as_deref()
                        .is_some_and(|sel| sel.eq_ignore_ascii_case(category));
                    ui.key(category, |ui| {
                        if home_category_chip(ui, palette, category, active) {
                            ws.home_category = if active {
                                None
                            } else {
                                Some(category.clone())
                            };
                        }
                    });
                }
            });
        }
    });
    submitted
}

fn home_category_chip(
    ui: &mut Ui<'_>,
    palette: &WorkspacePalette,
    label: &str,
    active: bool,
) -> bool {
    let mut state = active;
    ui.with_theme(palette.chip_theme(active), |ui| {
        ui.toggle(&mut state, label).outline().changed()
    })
}

fn filtered_home_tools<'a>(ws: &Workspace, snapshot: &'a SnapshotView) -> Vec<&'a ToolEntry> {
    let mut ranked: Vec<(i32, usize, &'a ToolEntry)> = snapshot
        .tools
        .iter()
        .enumerate()
        .filter(|(_, tool)| tool_is_enabled_effective(tool))
        .filter(|(_, tool)| match ws.home_category.as_deref() {
            Some(category) => tool.category.eq_ignore_ascii_case(category),
            None => true,
        })
        .filter_map(|(idx, tool)| search_score(&ws.home_query, tool).map(|s| (s, idx, tool)))
        .collect();

    ranked.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    ranked.into_iter().map(|(_, _, tool)| tool).collect()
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
            if ui.button("查看系统状态").outline().clicked() {
                emit(event, "navigate", json!({ "id": "system" }));
            }
        });
    });
}

fn render_empty_toolbox(
    ui: &mut Ui<'_>,
    snapshot: &SnapshotView,
    palette: &WorkspacePalette,
    event: &mut Option<WorkspaceEvent>,
) {
    let t = &palette.theme;
    let desc = match snapshot.connected {
        Some(false) => "后台服务未连接，连接后工具会自动显示在这里。",
        Some(true) => "暂无可用工具，可在功能组件中开启需要的工具。",
        None => "正在等待后台服务同步工具列表。",
    };
    panel_card(ui, palette, |ui| {
        ui.row()
            .w_fill()
            .px(18)
            .py(22)
            .gap(14)
            .items_center()
            .children(|ui| {
                tool_icon_tile(ui, palette, IconName::Modules, 36.0, false);
                ui.column().w_fill().gap(3).children(|ui| {
                    ui.text("暂无可用工具")
                        .font_semibold()
                        .text_color(t.foreground);
                    ui.text(desc).text_sm().muted();
                });
                if ui.button("浏览工具").outline().clicked() {
                    emit(event, "navigate", json!({ "id": "tools" }));
                }
            });
    });
}

fn render_tasks_section(
    ui: &mut Ui<'_>,
    snapshot: &SnapshotView,
    palette: &WorkspacePalette,
    event: &mut Option<WorkspaceEvent>,
) {
    ui.column().w_fill().gap(8).children(|ui| {
        let count = Some((snapshot.tasks.len(), Tone::Accent));
        section_header(ui, palette, IconName::Clock, "正在执行", count, None);

        panel_card(ui, palette, |ui| {
            for (idx, task) in snapshot.tasks.iter().enumerate() {
                if idx > 0 {
                    ui.separator();
                }
                ui.key(&task.id, |ui| {
                    render_task_row(ui, task, palette, event);
                });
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
    let pct_width = (42.0 * t.text_scale.max(1.0)).ceil();
    let progress_aria = format!("{} 进度", task.title);

    ui.column().w_fill().px(14).py(12).gap(8).children(|ui| {
        ui.row().w_fill().gap(8).items_center().children(|ui| {
            ui.text(&task.title)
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
        let count = Some((snapshot.alerts.len(), snapshot.highest_alert_tone()));
        section_header(ui, palette, IconName::Warning, "需要关注", count, None);

        panel_card(ui, palette, |ui| {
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
    ui.icon(level_info.icon).size(15).text_color(accent_color);
    ui.column().w_fill().gap(2).children(|ui| {
        ui.row().w_fill().gap(6).items_center().children(|ui| {
            ui.text(title)
                .font_medium()
                .text_color(t.foreground)
                .truncate();
            if !level_info.label.is_empty() {
                ui.row()
                    .px(6)
                    .py(1)
                    .bg(soft_bg)
                    .rounded(t.radius_sm)
                    .children(|ui| {
                        ui.text(level_info.label)
                            .text_sm()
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
            .px(6)
            .py(2)
            .bg(t.muted)
            .rounded(t.radius_sm)
            .children(|ui| {
                ui.text(label)
                    .text_sm()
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
    let quick_tools = snapshot.quick_tools(&ws.pinned_quick_tools, MAX_QUICK_TOOLS);
    if quick_tools.is_empty() {
        return;
    }
    let has_custom_pins = !ws.pinned_quick_tools.is_empty();
    let t = &palette.theme;

    ui.column().w_fill().gap(10).children(|ui| {
        ui.row()
            .w_fill()
            .min_h(26)
            .gap(8)
            .items_center()
            .children(|ui| {
                ui.icon(IconName::Zap).size(16).text_color(palette.cobalt_ink);
                ui.text("常用工具")
                    .font_semibold()
                    .text_color(t.foreground)
                    .truncate();
                ui.spacer();
                if has_custom_pins
                    && ui
                        .button("恢复默认")
                        .ghost()
                        .small()
                        .tooltip("恢复默认常用工具排序")
                        .clicked()
                {
                    ws.clear_quick_pins();
                }
                if ui.button("管理全部").link().small().clicked() {
                    emit(event, "navigate", json!({ "id": "tools" }));
                }
            });

        render_tool_grid(ui, &quick_tools, ws, compact, true, palette, event);
    });
}

fn render_categorized_toolbox(
    ws: &Workspace,
    ui: &mut Ui<'_>,
    snapshot: &SnapshotView,
    categories: &[String],
    compact: bool,
    palette: &WorkspacePalette,
    event: &mut Option<WorkspaceEvent>,
) {
    let quick_ids: HashSet<String> = snapshot
        .quick_tools(&ws.pinned_quick_tools, MAX_QUICK_TOOLS)
        .into_iter()
        .map(|tool| tool.id.to_ascii_lowercase())
        .collect();

    // Only show remaining categorized sections if there are tools beyond the top quick row.
    let remaining_total = snapshot
        .tools
        .iter()
        .filter(|tool| tool_is_enabled_effective(tool))
        .filter(|tool| !quick_ids.contains(&tool.id.to_ascii_lowercase()))
        .count();
    if remaining_total == 0 {
        return;
    }

    for category in categories {
        let tools: Vec<&ToolEntry> = snapshot
            .tools
            .iter()
            .filter(|tool| tool_is_enabled_effective(tool))
            .filter(|tool| tool.category.eq_ignore_ascii_case(category))
            .collect();
        if tools.is_empty() {
            continue;
        }
        ui.key(category, |ui| {
            ui.column().w_fill().gap(10).children(|ui| {
                section_header(
                    ui,
                    palette,
                    category_icon(category),
                    category,
                    Some((tools.len(), Tone::Neutral)),
                    None,
                );
                render_tool_grid(ui, &tools, ws, compact, false, palette, event);
            });
        });
    }

    let uncategorized: Vec<&ToolEntry> = snapshot
        .tools
        .iter()
        .filter(|tool| tool_is_enabled_effective(tool) && tool.category.trim().is_empty())
        .collect();
    if !uncategorized.is_empty() {
        ui.column().w_fill().gap(10).children(|ui| {
            section_header(
                ui,
                palette,
                IconName::Modules,
                "其他工具",
                Some((uncategorized.len(), Tone::Neutral)),
                None,
            );
            render_tool_grid(ui, &uncategorized, ws, compact, false, palette, event);
        });
    }
}

fn category_icon(category: &str) -> IconName {
    match category {
        "文件与图片" | "文件" => IconName::Folder,
        "系统优化" | "系统" => IconName::Wrench,
        "健康与护眼" | "健康" => IconName::Sun,
        "设备与网络" | "通信" => IconName::Globe,
        "效率与AI" | "自动化" | "效率" => IconName::Zap,
        _ => IconName::Modules,
    }
}

fn render_tool_grid(
    ui: &mut Ui<'_>,
    tools: &[&ToolEntry],
    ws: &Workspace,
    compact: bool,
    show_category: bool,
    palette: &WorkspacePalette,
    event: &mut Option<WorkspaceEvent>,
) {
    let min_col = if compact { 196 } else { 248 };
    ui.grid(min_col).gap(12).children(|ui| {
        for tool in tools {
            let pinned = ws.is_quick_pinned(&tool.id);
            ui.key(&tool.id, |ui| {
                render_tool_tile(ui, tool, pinned, show_category, palette, event);
            });
        }
    });
}

fn render_tool_tile(
    ui: &mut Ui<'_>,
    tool: &ToolEntry,
    pinned: bool,
    show_category: bool,
    palette: &WorkspacePalette,
    event: &mut Option<WorkspaceEvent>,
) {
    let t = &palette.theme;
    let enabled = tool_is_enabled_effective(tool);
    let icon = resolve_tool_icon(tool);
    let aria = if enabled {
        format!("打开 {}", tool.title)
    } else {
        format!("{}（已禁用）", tool.title)
    };
    let description = if !enabled {
        Some("该工具已停用".to_string())
    } else if !tool.description.is_empty() {
        Some(tool.description.clone())
    } else {
        None
    };

    let mut outer = Style::stack()
        .w_fill()
        .min_h(98)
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
            inner: Style::column().w_fill().p(14).gap(10),
            hover_bg: palette.subtle_hover,
            active_bg: t.muted,
            hover_border: Some(t.border_strong),
            disabled: !enabled,
            radius: t.radius_lg,
            build: |ui: &mut Ui<'_>| {
                ui.row().w_fill().gap(10).items_center().children(|ui| {
                    tool_icon_tile(ui, palette, icon, 36.0, tool.favorite && enabled);
                    ui.column().w_fill().gap(2).children(|ui| {
                        ui.text(&tool.title)
                            .font_semibold()
                            .text_color(t.foreground)
                            .truncate();
                        if !enabled {
                            ui.text("已停用")
                                .text_sm()
                                .text_color(t.muted_foreground)
                                .truncate();
                        } else if show_category && !tool.category.is_empty() {
                            ui.text(&tool.category)
                                .text_sm()
                                .text_color(t.muted_foreground)
                                .truncate();
                        }
                    });
                    if pinned {
                        ui.icon(IconName::Pin)
                            .size(13)
                            .text_color(palette.cobalt_ink);
                    }
                    if tool.favorite {
                        ui.icon(IconName::Star)
                            .size(13)
                            .text_color(palette.star_active);
                    }
                });
                if !tool.description.is_empty() {
                    ui.text(&tool.description)
                        .text_sm()
                        .text_color(t.muted_foreground)
                        .line_clamp(2);
                }
            },
        },
    );
    if activated {
        emit(event, "navigate", json!({ "id": tool.id }));
    }
}
