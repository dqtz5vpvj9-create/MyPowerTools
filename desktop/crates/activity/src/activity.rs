//! Activity history page (`_route == "activity"`).

use cpui::{CursorIcon, IconName, Key, Style, Tone, Ui};
use serde_json::Value;

use crate::model::{
    ActivityEntry, LevelFilter, Severity, SnapshotData, collect_distinct_states,
    collect_module_counts, display_state_text, fallback, filter_records,
    format_record_detail_copy, resolve_selected_index,
};
use crate::theme::{
    Palette, copy_with_status, emit_module_restart, emit_navigate, emit_refresh, is_wide_layout,
    render_error_empty, render_module_chips, render_severity_badge, render_stale_cache_note,
    render_state_badge, render_status_strip, row_accent_strip, stacked_detail_height, thin_rule,
};

const ROW_HEIGHT: f32 = 52.0;

#[derive(Debug, Default)]
pub struct ActivityState {
    pub search: String,
    pub level_filter: LevelFilter,
    pub module_filter: String,
    pub state_filter: String,
    pub selected_key: Option<String>,
    pub status: String,
    pub focus_search: bool,
    pub search_focused: bool,
}

impl ActivityState {
    pub fn has_active_filters(&self) -> bool {
        !self.search.trim().is_empty()
            || self.level_filter != LevelFilter::All
            || !self.module_filter.trim().is_empty()
            || !self.state_filter.trim().is_empty()
    }

    pub fn reset_filters(&mut self) {
        self.search.clear();
        self.level_filter = LevelFilter::All;
        self.module_filter.clear();
        self.state_filter.clear();
    }
}

pub fn show(
    ui: &mut Ui<'_>,
    palette: Palette,
    state: &mut ActivityState,
    data: &SnapshotData,
    cmd: &mut Option<(String, Value)>,
) {
    let items = &data.activity;
    let total = items.len();
    let has_debug = items.iter().any(|a| a.severity == Severity::Debug)
        || state.level_filter == LevelFilter::Debug;
    let module_counts = collect_module_counts(items.iter().map(|a| a.module.as_str()));
    let states = collect_distinct_states(items.iter().map(|a| a.state.as_str()));

    let filtered = filter_records(
        items,
        &state.search,
        state.level_filter,
        &state.module_filter,
        &state.state_filter,
    );
    let mut selected_pos =
        resolve_selected_index(items, &filtered, state.selected_key.as_deref(), |a| {
            a.row_key.as_str()
        });

    let mut scroll_target: Option<usize> = None;
    if !state.search_focused && !filtered.is_empty() {
        let last = filtered.len() - 1;
        if ui.key_pressed(Key::Down) {
            let next = selected_pos.map_or(0, |p| (p + 1).min(last));
            selected_pos = Some(next);
            scroll_target = Some(next);
        } else if ui.key_pressed(Key::Up) {
            let next = selected_pos.map_or(0, |p| p.saturating_sub(1));
            selected_pos = Some(next);
            scroll_target = Some(next);
        } else if ui.key_pressed(Key::Home) {
            selected_pos = Some(0);
            scroll_target = Some(0);
        } else if ui.key_pressed(Key::End) {
            selected_pos = Some(last);
            scroll_target = Some(last);
        }
    }

    if let Some(pos) = selected_pos
        && let Some(item) = items.get(filtered[pos])
    {
        state.selected_key = Some(item.row_key.clone());
    }

    let mut copy_req: Option<(&'static str, String)> = None;

    // Header
    ui.row()
        .w_fill()
        .gap(8)
        .items_center()
        .flex_wrap()
        .children(|ui| {
            ui.row().gap(6).items_center().children(|ui| {
                ui.icon(IconName::History)
                    .size(16)
                    .text_color(palette.accent);
                ui.heading("活动历史");
                ui.badge(format!("{}/{total} 条", filtered.len()))
                    .tone(Tone::Neutral);
            });
            ui.spacer();
            ui.row().gap(6).items_center().children(|ui| {
                if ui
                    .button("复制当前")
                    .icon(IconName::Copy)
                    .outline()
                    .small()
                    .disabled(filtered.is_empty())
                    .clicked()
                {
                    let mut out = String::new();
                    for (pos, &idx) in filtered.iter().enumerate() {
                        if pos > 0 {
                            out.push_str("\n---\n");
                        }
                        if let Some(entry) = items.get(idx) {
                            out.push_str(format_record_detail_copy(entry).trim_end());
                        }
                    }
                    copy_req = Some(("筛选活动记录", out));
                }
                if ui
                    .button("刷新")
                    .icon(IconName::Refresh)
                    .outline()
                    .small()
                    .loading(data.busy)
                    .clicked()
                {
                    emit_refresh(cmd);
                }
            });
        });

    render_status_strip(ui, palette, &mut state.status);

    if total > 0 && !data.error.is_empty() {
        render_stale_cache_note(
            ui,
            palette,
            "同步异常，当前显示的是上次获取的活动记录。",
        );
    }

    // Filter toolbar
    ui.row()
        .w_fill()
        .gap(8)
        .items_center()
        .flex_wrap()
        .children(|ui| {
            let search_resp = ui
                .text_input(&mut state.search)
                .placeholder("搜索活动标题、内容、模块或状态…")
                .icon(IconName::Search)
                .clearable()
                .small()
                .w(280)
                .response();
            state.search_focused = search_resp.focused();
            if state.focus_search {
                ui.focus(&search_resp);
                state.focus_search = false;
                state.search_focused = true;
            }

            ui.segmented(&mut state.level_filter)
                .small()
                .aria_label("活动级别筛选")
                .children(|group| {
                    group.item(LevelFilter::All, "全部");
                    group.item(LevelFilter::Info, "信息");
                    group.item(LevelFilter::Warning, "警告");
                    group.item(LevelFilter::Error, "错误");
                    if has_debug {
                        group.item(LevelFilter::Debug, "调试");
                    }
                });

            if state.has_active_filters()
                && ui
                    .button("清除筛选")
                    .icon(IconName::Close)
                    .ghost()
                    .small()
                    .clicked()
            {
                state.reset_filters();
            }
        });

    if !states.is_empty() {
        ui.flow().w_fill().gap(4).items_center().children(|ui| {
            ui.text("状态：").text_sm().muted();
            let all_active = state.state_filter.is_empty();
            if ui
                .button("全部")
                .small()
                .when(all_active, |b| b.primary())
                .when(!all_active, |b| b.ghost())
                .clicked()
            {
                state.state_filter.clear();
            }
            for st in &states {
                let active = state.state_filter.eq_ignore_ascii_case(st);
                ui.key(st.as_str(), |ui| {
                    if ui
                        .button(display_state_text(st))
                        .small()
                        .when(active, |b| b.primary())
                        .when(!active, |b| b.outline())
                        .clicked()
                    {
                        if active {
                            state.state_filter.clear();
                        } else {
                            state.state_filter.clone_from(st);
                        }
                    }
                });
            }
        });
    }

    if module_counts.len() > 1 {
        render_module_chips(ui, "模块：", &module_counts, &mut state.module_filter);
    }

    thin_rule(ui, palette);

    // Body
    let mut clicked_key: Option<String> = None;
    let mut nav_req: Option<String> = None;
    let mut restart_req: Option<String> = None;

    if total == 0 {
        if !data.error.is_empty() {
            render_error_empty(ui, "活动历史暂不可用", &data.error, data.busy, cmd);
        } else {
            ui.empty("暂无活动记录")
                .icon(IconName::History)
                .description("命令执行、模块状态变化与系统事件会记录在这里。")
                .children(|ui| {
                    if ui
                        .button("刷新")
                        .icon(IconName::Refresh)
                        .primary()
                        .small()
                        .loading(data.busy)
                        .clicked()
                    {
                        emit_refresh(cmd);
                    }
                });
        }
    } else if filtered.is_empty() {
        ui.empty("没有匹配筛选条件的活动记录")
            .icon(IconName::ClearResults)
            .description("请调整搜索关键词、级别、状态或模块筛选。")
            .children(|ui| {
                if ui
                    .button("清除筛选")
                    .icon(IconName::Close)
                    .outline()
                    .small()
                    .clicked()
                {
                    state.reset_filters();
                }
            });
    } else {
        let wide = is_wide_layout(ui);
        let row_keys: Vec<&str> = filtered
            .iter()
            .map(|&idx| items[idx].row_key.as_str())
            .collect();
        let selected_ref = selected_pos.and_then(|p| row_keys.get(p).copied());
        let selected_detail =
            selected_pos.and_then(|p| filtered.get(p)).and_then(|&idx| items.get(idx));

        let mut render_list = |ui: &mut Ui<'_>| {
            let list_resp = ui
                .list(filtered.len())
                .row_height(ROW_HEIGHT)
                .fill()
                .scrollbar_gutter()
                .row_key(|row| row_keys[row])
                .show(|ui, row| {
                    let item = &items[filtered[row]];
                    let is_selected = selected_ref == Some(item.row_key.as_str());
                    render_activity_row(ui, palette, row, item, is_selected, &mut clicked_key);
                });
            if let Some(pos) = scroll_target {
                ui.scroll_to_row(&list_resp, pos);
            }
        };

        if wide {
            ui.row().fill().gap(10).items_stretch().children(|ui| {
                ui.column().fill().children(|ui| render_list(ui));
                ui.vertical_separator();
                ui.column().w(360).h_fill().children(|ui| {
                    render_activity_detail(
                        ui,
                        palette,
                        selected_detail,
                        &mut nav_req,
                        &mut restart_req,
                        &mut copy_req,
                    );
                });
            });
        } else {
            let detail_h = stacked_detail_height(ui);
            ui.column().fill().gap(8).children(|ui| {
                ui.column().fill().children(|ui| render_list(ui));
                thin_rule(ui, palette);
                ui.column().w_fill().h(detail_h).children(|ui| {
                    render_activity_detail(
                        ui,
                        palette,
                        selected_detail,
                        &mut nav_req,
                        &mut restart_req,
                        &mut copy_req,
                    );
                });
            });
        }
    }

    if let Some(key) = clicked_key {
        state.selected_key = Some(key);
    }
    if let Some(id) = nav_req {
        emit_navigate(cmd, &id);
    }
    if let Some(id) = restart_req {
        emit_module_restart(cmd, &id);
    }
    if let Some((label, text)) = copy_req {
        copy_with_status(ui, &mut state.status, label, text);
    }
}

fn render_activity_row(
    ui: &mut Ui<'_>,
    palette: Palette,
    row_index: usize,
    item: &ActivityEntry,
    is_selected: bool,
    clicked_key: &mut Option<String>,
) {
    let bg = if is_selected {
        palette.row_selected
    } else if row_index % 2 == 1 {
        palette.row_alt
    } else {
        palette.theme.background
    };
    let bar = palette.severity_bar(item.severity);

    let ((), resp) = ui
        .row()
        .fill()
        .bg(bg)
        .hover(|s| s.bg(if is_selected { palette.row_selected } else { palette.row_hover }))
        .items_stretch()
        .children_with_response(|ui| {
            row_accent_strip(ui, bar);
            ui.column()
                .fill()
                .px(10)
                .py(5)
                .gap(2)
                .justify_center()
                .children(|ui| {
                    ui.row().w_fill().gap(6).items_center().children(|ui| {
                        ui.text(item.display_title())
                            .font_medium()
                            .truncate()
                            .w_fill();
                        if !item.state.is_empty() {
                            render_state_badge(ui, &item.state);
                        }
                        render_severity_badge(ui, item.severity, false);
                        if ui
                            .button("详情")
                            .ghost()
                            .small()
                            .aria_label(format!("查看活动详情：{}", item.display_title()))
                            .clicked()
                        {
                            *clicked_key = Some(item.row_key.clone());
                        }
                    });
                    ui.row().w_fill().gap(8).items_center().children(|ui| {
                        ui.text(fallback(&item.module, "系统"))
                            .text_sm()
                            .mono()
                            .muted()
                            .truncate();
                        ui.text(fallback(&item.time, "—"))
                            .text_sm()
                            .tabular_nums(true)
                            .muted();
                        if !item.message.is_empty() && item.message != item.display_title() {
                            ui.text(&item.message)
                                .text_sm()
                                .muted()
                                .truncate()
                                .w_fill();
                        } else {
                            ui.spacer();
                        }
                    });
                });
        });

    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    if resp.clicked() {
        *clicked_key = Some(item.row_key.clone());
    }
    ui.container(
        Style::default()
            .h(1)
            .absolute()
            .bottom(0)
            .inset_x(0)
            .bg(palette.divider),
    );
}

fn render_activity_detail(
    ui: &mut Ui<'_>,
    palette: Palette,
    selected: Option<&ActivityEntry>,
    nav_req: &mut Option<String>,
    restart_req: &mut Option<String>,
    copy_req: &mut Option<(&'static str, String)>,
) {
    let Some(item) = selected else {
        ui.empty("选择一条活动记录查看详情")
            .icon(IconName::Info)
            .description("点击左侧活动行，查看完整说明、执行状态和恢复操作。");
        return;
    };

    ui.scroll()
        .fill()
        .px(10)
        .py(6)
        .gap(10)
        .scrollbar_gutter()
        .children(|ui| {
            ui.row().w_fill().gap(6).items_center().flex_wrap().children(|ui| {
                render_severity_badge(ui, item.severity, true);
                if !item.state.is_empty() {
                    render_state_badge(ui, &item.state);
                }
            });

            ui.text(item.display_title())
                .font_semibold()
                .text_size(15)
                .w_fill()
                .selectable();

            ui.flow().w_fill().gap(6).children(|ui| {
                if ui
                    .button("复制详情")
                    .icon(IconName::Copy)
                    .primary()
                    .small()
                    .clicked()
                {
                    *copy_req = Some(("活动详情", format_record_detail_copy(item)));
                }
                if !item.module.is_empty() {
                    if ui
                        .button("打开模块")
                        .icon(IconName::ExternalLink)
                        .outline()
                        .small()
                        .clicked()
                    {
                        *nav_req = Some(item.module.clone());
                    }
                    let is_err = matches!(item.severity, Severity::Error | Severity::Warning);
                    if ui
                        .button("重启模块")
                        .icon(IconName::Rollback)
                        .when(is_err, |b| b.danger())
                        .when(!is_err, |b| b.outline())
                        .small()
                        .clicked()
                    {
                        *restart_req = Some(item.module.clone());
                    }
                }
            });

            thin_rule(ui, palette);

            ui.description_list().vertical().children(|list| {
                list.item("记录 ID").children(|ui| {
                    ui.text(fallback(&item.id, "—"))
                        .text_sm()
                        .mono()
                        .selectable()
                        .w_fill();
                });
                list.item("模块").children(|ui| {
                    ui.text(fallback(&item.module, "系统"))
                        .text_sm()
                        .mono()
                        .selectable()
                        .w_fill();
                });
                list.item("时间").children(|ui| {
                    ui.text(fallback(&item.time, "—"))
                        .text_sm()
                        .tabular_nums(true)
                        .selectable()
                        .w_fill();
                });
                list.item("级别").text(if item.level_raw.is_empty() {
                    item.severity.label_zh().to_owned()
                } else {
                    format!("{} ({})", item.severity.label_zh(), item.level_raw)
                });
                if !item.state.is_empty() {
                    list.item("状态").text(format!(
                        "{} ({})",
                        display_state_text(&item.state),
                        item.state
                    ));
                }
            });

            thin_rule(ui, palette);

            ui.text("详细说明").text_sm().font_medium().muted();
            ui.container(
                Style::column()
                    .w_fill()
                    .p(10)
                    .bg(palette.subtle_bg)
                    .rounded(palette.theme.radius),
            )
            .children(|ui| {
                ui.text(fallback(&item.message, "（无附加说明）"))
                    .w_fill()
                    .selectable();
            });
        });
}
