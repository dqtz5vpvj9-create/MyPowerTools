use cpui::accesskit::Role;
use cpui::{IconName, Key, Shortcut, Style, Tone, Ui};
use serde_json::json;

use crate::snapshot::{
    SnapshotView, ToolEntry, ToolReadState, push_tool_read_state_counts, resolve_tool_icon,
    search_score, tool_is_enabled_effective, tool_read_hint, tool_read_state, tool_status_for,
};
use crate::theme::WorkspacePalette;
use crate::widgets::{
    FocusSurface, focus_surface, panel_card, pin_toggle, star_toggle, status_pill,
    tone_text_color, tool_icon_tile,
};
use crate::{CatalogFilter, Workspace, WorkspaceEvent, emit};

pub(crate) fn render_catalog(
    ws: &mut Workspace,
    ui: &mut Ui<'_>,
    snapshot: &SnapshotView,
    palette: &WorkspacePalette,
    event: &mut Option<WorkspaceEvent>,
) {
    let t = &palette.theme;
    let available = ui.available_width();
    let pad = if available < 680.0 { 12.0 } else { 20.0 };
    let narrow = available < 700.0;
    let categories = snapshot.categories();

    // Clear stale category filter if the category disappeared from the snapshot.
    if let Some(selected) = ws.catalog_category.as_deref()
        && !categories.iter().any(|c| c.eq_ignore_ascii_case(selected))
    {
        ws.catalog_category = None;
    }

    let focus_search = ui.shortcut_pressed(Shortcut::command('f'));
    if !ws.catalog_query.is_empty() && ui.key_pressed(Key::Escape) {
        ws.catalog_query.clear();
    }

    let mut toggle_pin: Option<String> = None;

    ui.scroll().fill().bg(t.background).children(|ui| {
        ui.column().w_fill().p(pad).items_center().children(|ui| {
            ui.column()
                .w_fill()
                .max_w(1120)
                .gap(if narrow { 10 } else { 14 })
                .children(|ui| {
                    render_catalog_header(ui, snapshot, palette);

                    if let Some(error) = snapshot.service_error.as_deref() {
                        if snapshot.connected == Some(true) {
                            ui.alert(error).warning().title("服务状态部分异常");
                        } else {
                            ui.alert(error).danger().title("服务连接异常");
                        }
                    }

                    if snapshot.tools.is_empty() {
                        panel_card(ui, palette, |ui| {
                            ui.empty("暂无已安装工具")
                                .icon(IconName::Modules)
                                .description("连接服务后，已安装的工具模块将自动显示在这里。");
                        });
                        return;
                    }

                    let search_submitted = render_toolbar(ws, ui, snapshot, narrow, focus_search);

                    if categories.len() >= 2 {
                        render_category_chips(ws, ui, &categories, palette);
                    }

                    let visible = filtered_tools(ws, snapshot);
                    if search_submitted
                        && !ws.catalog_query.trim().is_empty()
                        && let Some(first_enabled) =
                            visible.iter().find(|tool| tool_is_enabled_effective(tool))
                    {
                        emit(event, "navigate", json!({ "id": first_enabled.id }));
                    }

                    if visible.is_empty() {
                        panel_card(ui, palette, |ui| {
                            ui.empty("未找到匹配的工具")
                                .icon(IconName::Search)
                                .description("尝试更换关键词，或清除当前的筛选条件。")
                                .children(|ui| {
                                    if ui.button("清除筛选").outline().small().clicked() {
                                        ws.catalog_query.clear();
                                        ws.catalog_filter = CatalogFilter::All;
                                        ws.catalog_category = None;
                                    }
                                });
                        });
                    } else {
                        let total = visible.len();
                        panel_card(ui, palette, |ui| {
                            for (idx, tool) in visible.iter().enumerate() {
                                if idx > 0 {
                                    ui.separator();
                                }
                                let is_first = idx == 0;
                                let is_last = idx + 1 == total;
                                let pinned = ws.is_quick_pinned(&tool.id);
                                ui.key(&tool.id, |ui| {
                                    if render_tool_row(
                                        ui, tool, pinned, narrow, is_first, is_last, palette, event,
                                    ) {
                                        toggle_pin = Some(tool.id.clone());
                                    }
                                });
                            }
                        });
                    }
                });
        });
    });

    if let Some(id) = toggle_pin {
        ws.toggle_quick_pin(&id);
    }
}

fn render_catalog_header(ui: &mut Ui<'_>, snapshot: &SnapshotView, palette: &WorkspacePalette) {
    let t = &palette.theme;
    let subtitle = if snapshot.tools.is_empty() {
        "尚未发现可打开的工具模块。".to_string()
    } else {
        let mut parts = vec![format!("共 {} 个工具", snapshot.tools.len())];
        push_tool_read_state_counts(snapshot, &mut parts);
        parts.push(format!("{} 个已收藏", snapshot.favorite_tool_count()));
        parts.join(" · ")
    };
    ui.column().w_fill().gap(3).children(|ui| {
        ui.title("全部工具");
        ui.text(subtitle)
            .text_sm()
            .text_color(t.muted_foreground)
            .tabular_nums(true);
    });
}

fn render_toolbar(
    ws: &mut Workspace,
    ui: &mut Ui<'_>,
    snapshot: &SnapshotView,
    narrow: bool,
    focus_search: bool,
) -> bool {
    let attention_count = snapshot.attention_tool_count();
    let ready_count = snapshot.ready_tool_count();
    let has_read_states = snapshot.has_tool_read_states();

    let render_search = |ws: &mut Workspace, ui: &mut Ui<'_>| {
        let resp = ui
            .text_input(&mut ws.catalog_query)
            .placeholder("按名称、ID、分类或描述筛选…")
            .aria_label("搜索工具")
            .icon(IconName::Search)
            .clearable()
            .small()
            .w_fill()
            .response();
        if focus_search {
            ui.focus(&resp);
        }
        resp.submitted()
    };

    let render_filter = |ws: &mut Workspace, ui: &mut Ui<'_>| {
        ui.segmented(&mut ws.catalog_filter)
            .small()
            .aria_label("工具筛选")
            .children(|group| {
                group.item(CatalogFilter::All, "全部");
                group.item(CatalogFilter::Favorites, "收藏");
                let ready_label = if has_read_states && ready_count > 0 {
                    format!("就绪 {ready_count}")
                } else {
                    "就绪".to_string()
                };
                group.item(CatalogFilter::Ready, ready_label);
                let attention_label = if attention_count > 0 {
                    format!("需关注 {attention_count}")
                } else {
                    "需关注".to_string()
                };
                group.item(CatalogFilter::Attention, attention_label);
            });
    };

    if narrow {
        ui.column().w_fill().gap(8).children(|ui| {
            let submitted = render_search(ws, ui);
            render_filter(ws, ui);
            submitted
        })
    } else {
        ui.row().w_fill().gap(10).items_center().children(|ui| {
            let submitted = render_search(ws, ui);
            render_filter(ws, ui);
            submitted
        })
    }
}

fn render_category_chips(
    ws: &mut Workspace,
    ui: &mut Ui<'_>,
    categories: &[String],
    palette: &WorkspacePalette,
) {
    ui.flow().w_fill().gap(6).children(|ui| {
        let all_active = ws.catalog_category.is_none();
        if category_chip(ui, palette, "全部分类", all_active) {
            ws.catalog_category = None;
        }
        for category in categories {
            let active = ws
                .catalog_category
                .as_deref()
                .is_some_and(|sel| sel.eq_ignore_ascii_case(category));
            ui.key(category, |ui| {
                if category_chip(ui, palette, category, active) {
                    ws.catalog_category = if active {
                        None
                    } else {
                        Some(category.clone())
                    };
                }
            });
        }
    });
}

fn category_chip(ui: &mut Ui<'_>, palette: &WorkspacePalette, label: &str, active: bool) -> bool {
    let mut state = active;
    ui.with_theme(palette.chip_theme(active), |ui| {
        ui.toggle(&mut state, label).outline().small().changed()
    })
}

fn filtered_tools<'a>(ws: &Workspace, snapshot: &'a SnapshotView) -> Vec<&'a ToolEntry> {
    let mut ranked: Vec<(i32, usize, &'a ToolEntry)> = snapshot
        .tools
        .iter()
        .enumerate()
        .filter(|(_, tool)| match ws.catalog_filter {
            CatalogFilter::All => true,
            CatalogFilter::Favorites => tool.favorite,
            CatalogFilter::Ready => tool_status_for(tool).is_ready,
            CatalogFilter::Attention => tool_status_for(tool).needs_attention,
        })
        .filter(|(_, tool)| match ws.catalog_category.as_deref() {
            Some(category) => tool.category.eq_ignore_ascii_case(category),
            None => true,
        })
        .filter_map(|(idx, tool)| search_score(&ws.catalog_query, tool).map(|s| (s, idx, tool)))
        .collect();

    ranked.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    ranked.into_iter().map(|(_, _, tool)| tool).collect()
}

/// Renders one catalog row. Returns `true` when the user toggles the quick-action pin.
///
/// The outer row intentionally has no click handler so clicking or pressing Enter/Space on the
/// star toggle, pin toggle, status pill, or surrounding padding can never trigger row activation.
#[allow(clippy::too_many_arguments)]
fn render_tool_row(
    ui: &mut Ui<'_>,
    tool: &ToolEntry,
    pinned: bool,
    narrow: bool,
    is_first: bool,
    is_last: bool,
    palette: &WorkspacePalette,
    event: &mut Option<WorkspaceEvent>,
) -> bool {
    let t = &palette.theme;
    let info = tool_status_for(tool);
    let enabled = tool_is_enabled_effective(tool);
    let read_hint = tool_read_hint(tool);
    let read_state = tool_read_state(tool).map(|(state, _)| state);
    let icon = resolve_tool_icon(tool);
    let open_label = if enabled && read_state == Some(ToolReadState::Retry) {
        "重试"
    } else {
        "打开"
    };
    let open_aria = if !enabled {
        format!("{}（已禁用）", tool.title)
    } else if read_state == Some(ToolReadState::Retry) {
        format!("打开 {}（重试）", tool.title)
    } else {
        format!("打开 {}", tool.title)
    };
    let row_aria = if !enabled {
        format!("{}（已禁用）", tool.title)
    } else if tool.description.is_empty() {
        tool.title.clone()
    } else {
        format!("{}，{}", tool.title, tool.description)
    };
    let row_desc = if !enabled {
        Some("该工具已禁用".to_string())
    } else if let Some(hint) = read_hint.as_deref() {
        Some(if tool.id.is_empty() {
            format!("{}：{hint}", info.label)
        } else {
            format!("{}：{hint} · {}", info.label, tool.id)
        })
    } else {
        (!tool.id.is_empty()).then(|| tool.id.clone())
    };
    let inner_r = (t.radius_lg - 1.0).max(0.0);
    let mut pin_changed = false;

    ui.row()
        .w_fill()
        .px(if narrow { 12 } else { 14 })
        .py(11)
        .gap(if narrow { 8 } else { 12 })
        .items_center()
        .when(is_first, |c| c.rounded_t(inner_r))
        .when(is_last, |c| c.rounded_b(inner_r))
        .hover(|s| s.bg(palette.subtle_hover))
        .children(|ui| {
            // Left: icon + title + category + description (click or Enter/Space opens the tool).
            let entry_activated = focus_surface(
                ui,
                Role::Button,
                &row_aria,
                row_desc.as_deref(),
                row_desc.as_deref(),
                FocusSurface {
                    outer: Style::stack().w_fill().rounded(t.radius),
                    inner: Style::row().w_fill().gap(11).items_center(),
                    hover_bg: t.surface.alpha(0.0),
                    active_bg: t.surface.alpha(0.0),
                    hover_border: None,
                    disabled: !enabled,
                    radius: t.radius,
                    build: |ui: &mut Ui<'_>| {
                        tool_icon_tile(ui, palette, icon, 32.0, tool.favorite && enabled);
                        ui.column().w_fill().gap(2).children(|ui| {
                            ui.row().w_fill().gap(7).items_center().children(|ui| {
                                ui.text(&tool.title)
                                    .text_size(13.5)
                                    .font_semibold()
                                    .text_color(t.foreground)
                                    .truncate();
                                if !tool.category.is_empty() && !narrow {
                                    ui.row()
                                        .px(6)
                                        .py(1)
                                        .bg(t.muted)
                                        .rounded(t.radius_sm)
                                        .children(|ui| {
                                            ui.text(&tool.category)
                                                .text_size(11)
                                                .text_color(t.muted_foreground)
                                                .truncate();
                                        });
                                }
                            });
                            if !tool.description.is_empty() {
                                ui.text(&tool.description)
                                    .text_sm()
                                    .text_color(t.muted_foreground)
                                    .truncate();
                            }
                            if let Some(hint) = read_hint.as_deref() {
                                ui.text(hint)
                                    .text_size(11.5)
                                    .text_color(match info.tone {
                                        Tone::Warning | Tone::Danger => {
                                            tone_text_color(palette, info.tone)
                                        }
                                        _ => t.muted_foreground,
                                    })
                                    .truncate();
                            }
                        });
                    },
                },
            );
            if entry_activated {
                emit(event, "navigate", json!({ "id": tool.id }));
            }

            // Right: status pill + favorite toggle + quick-action pin toggle + open button.
            ui.row()
                .gap(if narrow { 4 } else { 6 })
                .items_center()
                .children(|ui| {
                    status_pill(ui, palette, &info.label, info.tone);
                    if star_toggle(ui, palette, &tool.title, tool.favorite) {
                        emit(event, "favorite", json!({ "id": tool.id }));
                    }
                    if pin_toggle(ui, palette, &tool.title, pinned) {
                        pin_changed = true;
                    }
                    if !narrow
                        && ui
                            .button(open_label)
                            .outline()
                            .small()
                            .disabled(!enabled)
                            .aria_label(&open_aria)
                            .clicked()
                    {
                        emit(event, "navigate", json!({ "id": tool.id }));
                    }
                });
        });

    pin_changed
}
