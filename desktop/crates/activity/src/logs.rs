//! Log viewer page (`_route == "logs"`).

use cpui::{CursorIcon, IconName, Key, Style, Tone, Ui};
use serde_json::{Value, json};

use crate::model::{
    LevelFilter, LogEntry, Severity, SnapshotData, collect_module_counts, display_state_text,
    fallback, filter_records, format_dropped_logs_notice, format_log_line, format_logs_copy,
    resolve_selected_index, validate_export_path,
};
use crate::theme::{
    Palette, copy_with_status, emit_cmd, emit_module_restart, emit_navigate, emit_refresh,
    is_wide_layout, render_dropped_notice, render_error_empty, render_module_chips,
    render_severity_badge, render_stale_cache_note, render_state_badge, render_status_strip,
    row_accent_strip, stacked_detail_height, thin_rule,
};

pub const EXPORT_DIALOG_KEY: &str = "mpt-activity-logs-export";
const ROW_HEIGHT_SINGLE: f32 = 30.0;
const ROW_HEIGHT_WRAP_EST: f32 = 34.0;
const DEFAULT_EXPORT_PATH: &str = "logs-export.txt";

#[derive(Debug)]
pub struct LogsState {
    pub search: String,
    pub level_filter: LevelFilter,
    pub module_filter: String,
    pub wrap_lines: bool,
    pub selected_key: Option<String>,
    pub export_path: String,
    pub export_error: String,
    pub status: String,
    pub focus_search: bool,
    pub search_focused: bool,
}

impl Default for LogsState {
    fn default() -> Self {
        Self {
            search: String::new(),
            level_filter: LevelFilter::All,
            module_filter: String::new(),
            wrap_lines: true,
            selected_key: None,
            export_path: DEFAULT_EXPORT_PATH.to_owned(),
            export_error: String::new(),
            status: String::new(),
            focus_search: false,
            search_focused: false,
        }
    }
}

impl LogsState {
    pub fn has_active_filters(&self) -> bool {
        !self.search.trim().is_empty()
            || self.level_filter != LevelFilter::All
            || !self.module_filter.trim().is_empty()
    }

    pub fn reset_filters(&mut self) {
        self.search.clear();
        self.level_filter = LevelFilter::All;
        self.module_filter.clear();
    }
}

pub fn show(
    ui: &mut Ui<'_>,
    palette: Palette,
    state: &mut LogsState,
    data: &SnapshotData,
    cmd: &mut Option<(String, Value)>,
) {
    let items = &data.logs;
    let total = items.len();
    let error_count = items.iter().filter(|l| l.severity == Severity::Error).count();
    let warn_count = items
        .iter()
        .filter(|l| l.severity == Severity::Warning)
        .count();
    let dropped = data.logs_dropped.filter(|&n| n > 0);
    let module_counts = collect_module_counts(items.iter().map(|l| l.module.as_str()));

    let filtered = filter_records(items, &state.search, state.level_filter, &state.module_filter, "");
    let mut selected_pos =
        resolve_selected_index(items, &filtered, state.selected_key.as_deref(), |l| {
            l.row_key.as_str()
        });

    let mut scroll_target: Option<usize> = None;
    let modal_open = ui.is_dialog_open(EXPORT_DIALOG_KEY);
    if !modal_open && !state.search_focused && !filtered.is_empty() {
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
            ui.row().gap(6).items_center().flex_wrap().children(|ui| {
                ui.icon(IconName::FileText)
                    .size(16)
                    .text_color(palette.accent);
                ui.heading("运行日志");
                ui.badge(format!("{}/{total} 行", filtered.len()))
                    .tone(Tone::Neutral);
                if error_count > 0 {
                    ui.badge(format!("{error_count} 错误")).danger();
                }
                if warn_count > 0 {
                    ui.badge(format!("{warn_count} 警告")).warning();
                }
                if let Some(n) = dropped {
                    ui.badge(format!("已淘汰 {n} 条")).warning();
                }
            });
            ui.spacer();
            ui.row().gap(6).items_center().children(|ui| {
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
                if ui
                    .button("复制当前")
                    .icon(IconName::Copy)
                    .outline()
                    .small()
                    .disabled(filtered.is_empty())
                    .clicked()
                {
                    copy_req = Some(("筛选日志", format_logs_copy(items, &filtered)));
                }
                if ui
                    .button("导出日志")
                    .icon(IconName::Download)
                    .primary()
                    .small()
                    .clicked()
                {
                    if state.export_path.trim().is_empty() {
                        state.export_path = DEFAULT_EXPORT_PATH.to_owned();
                    }
                    state.export_error.clear();
                    ui.open_dialog(EXPORT_DIALOG_KEY);
                }
            });
        });

    render_status_strip(ui, palette, &mut state.status);

    if let Some(n) = dropped {
        render_dropped_notice(ui, &format_dropped_logs_notice(n, total));
    }

    if total > 0 && !data.error.is_empty() {
        render_stale_cache_note(
            ui,
            palette,
            "同步异常，当前显示的是上次获取的日志记录。",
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
                .placeholder("搜索日志消息、模块、状态或时间…")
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
                .aria_label("日志级别筛选")
                .children(|group| {
                    group.item(LevelFilter::All, "全部");
                    group.item(LevelFilter::Info, "信息");
                    group.item(LevelFilter::Warning, "警告");
                    group.item(LevelFilter::Error, "错误");
                    group.item(LevelFilter::Debug, "调试");
                });

            let wrap_label = if state.wrap_lines {
                "换行：开"
            } else {
                "换行：关"
            };
            if ui
                .button(wrap_label)
                .small()
                .when(state.wrap_lines, |b| b.outline())
                .when(!state.wrap_lines, |b| b.ghost())
                .clicked()
            {
                state.wrap_lines = !state.wrap_lines;
            }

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

    if !module_counts.is_empty() {
        render_module_chips(ui, "工具 / 模块：", &module_counts, &mut state.module_filter);
    }

    thin_rule(ui, palette);

    // Body
    let mut clicked_key: Option<String> = None;
    let mut nav_req: Option<String> = None;
    let mut restart_req: Option<String> = None;

    if total == 0 {
        if !data.error.is_empty() {
            render_error_empty(ui, "日志源不可用", &data.error, data.busy, cmd);
        } else {
            ui.empty("暂无日志")
                .icon(IconName::FileText)
                .description("核心与模块产生的运行日志会在此处实时汇聚。")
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
        ui.empty("没有匹配筛选条件的日志")
            .icon(IconName::ClearResults)
            .description("请尝试清除搜索关键词或切换日志级别与模块筛选。")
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
        let wrap = state.wrap_lines;
        let row_keys: Vec<&str> = filtered
            .iter()
            .map(|&idx| items[idx].row_key.as_str())
            .collect();
        let selected_ref = selected_pos.and_then(|p| row_keys.get(p).copied());
        let selected_detail =
            selected_pos.and_then(|p| filtered.get(p)).and_then(|&idx| items.get(idx));

        let mut render_list = |ui: &mut Ui<'_>| {
            let list_resp = if wrap {
                ui.list(filtered.len())
                    .estimated_row_height(ROW_HEIGHT_WRAP_EST)
                    .fill()
                    .scrollbar_gutter()
                    .row_key(|row| row_keys[row])
                    .show(|ui, row| {
                        let item = &items[filtered[row]];
                        let is_selected = selected_ref == Some(item.row_key.as_str());
                        render_log_row(
                            ui,
                            palette,
                            row,
                            item,
                            is_selected,
                            true,
                            &mut clicked_key,
                        );
                    })
            } else {
                ui.list(filtered.len())
                    .row_height(ROW_HEIGHT_SINGLE)
                    .fill()
                    .scrollbar_gutter()
                    .row_key(|row| row_keys[row])
                    .show(|ui, row| {
                        let item = &items[filtered[row]];
                        let is_selected = selected_ref == Some(item.row_key.as_str());
                        render_log_row(
                            ui,
                            palette,
                            row,
                            item,
                            is_selected,
                            false,
                            &mut clicked_key,
                        );
                    })
            };
            if let Some(pos) = scroll_target {
                ui.scroll_to_row(&list_resp, pos);
            }
        };

        if wide {
            ui.row().fill().gap(10).items_stretch().children(|ui| {
                ui.column().fill().children(|ui| render_list(ui));
                ui.vertical_separator();
                ui.column().w(360).h_fill().children(|ui| {
                    render_log_detail(
                        ui,
                        palette,
                        selected_detail,
                        items,
                        &filtered,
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
                    render_log_detail(
                        ui,
                        palette,
                        selected_detail,
                        items,
                        &filtered,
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

    render_export_dialog(ui, palette, state, filtered.len(), total, dropped, cmd);
}

fn render_log_row(
    ui: &mut Ui<'_>,
    palette: Palette,
    row_index: usize,
    item: &LogEntry,
    is_selected: bool,
    wrap_lines: bool,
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
        .w_fill()
        .when(!wrap_lines, |c| c.h_fill())
        .min_h(ROW_HEIGHT_SINGLE)
        .bg(bg)
        .hover(|s| s.bg(if is_selected { palette.row_selected } else { palette.row_hover }))
        .items_stretch()
        .children_with_response(|ui| {
            row_accent_strip(ui, bar);
            ui.row()
                .w_fill()
                .px(8)
                .py(4)
                .gap(8)
                .when(wrap_lines, |c| c.items_start())
                .when(!wrap_lines, |c| c.items_center())
                .children(|ui| {
                    ui.text(fallback(&item.time, "—"))
                        .text_sm()
                        .mono()
                        .tabular_nums(true)
                        .muted()
                        .w(128)
                        .truncate();
                    render_severity_badge(ui, item.severity, false);
                    ui.text(fallback(&item.module, "core"))
                        .text_sm()
                        .mono()
                        .muted()
                        .w(96)
                        .truncate();
                    let msg = ui
                        .text(if !item.message.is_empty() {
                            item.message.as_str()
                        } else {
                            item.display_title()
                        })
                        .text_sm()
                        .mono()
                        .w_fill();
                    let _ = if wrap_lines { msg } else { msg.truncate() };
                    if ui
                        .button("详情")
                        .ghost()
                        .small()
                        .aria_label(format!("查看日志详情：{}", item.display_title()))
                        .clicked()
                    {
                        *clicked_key = Some(item.row_key.clone());
                    }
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

#[allow(clippy::too_many_arguments)]
fn render_log_detail(
    ui: &mut Ui<'_>,
    palette: Palette,
    selected: Option<&LogEntry>,
    items: &[LogEntry],
    filtered: &[usize],
    nav_req: &mut Option<String>,
    restart_req: &mut Option<String>,
    copy_req: &mut Option<(&'static str, String)>,
) {
    let Some(item) = selected else {
        ui.empty("选择一条日志查看详情")
            .icon(IconName::Info)
            .description("点击左侧日志行可查看完整消息、状态和模块恢复操作。");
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

            if !item.title.is_empty() {
                ui.text(&item.title)
                    .font_semibold()
                    .text_size(15)
                    .w_fill()
                    .selectable();
            }

            ui.flow().w_fill().gap(6).children(|ui| {
                if ui
                    .button("复制本条")
                    .icon(IconName::Copy)
                    .primary()
                    .small()
                    .clicked()
                {
                    *copy_req = Some(("日志条目", format_log_line(item)));
                }
                if ui
                    .button("复制全部")
                    .icon(IconName::Copy)
                    .outline()
                    .small()
                    .disabled(filtered.is_empty())
                    .clicked()
                {
                    *copy_req = Some(("筛选日志", format_logs_copy(items, filtered)));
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
                list.item("日志 ID").children(|ui| {
                    ui.text(fallback(&item.id, "—"))
                        .text_sm()
                        .mono()
                        .selectable()
                        .w_fill();
                });
                list.item("时间").children(|ui| {
                    ui.text(fallback(&item.time, "—"))
                        .text_sm()
                        .mono()
                        .tabular_nums(true)
                        .selectable()
                        .w_fill();
                });
                list.item("模块").children(|ui| {
                    ui.text(fallback(&item.module, "core"))
                        .text_sm()
                        .mono()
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

            ui.text("完整消息").text_sm().font_medium().muted();
            ui.container(
                Style::column()
                    .w_fill()
                    .p(10)
                    .bg(palette.subtle_bg)
                    .rounded(palette.theme.radius),
            )
            .children(|ui| {
                ui.text(fallback(&item.message, "（空消息）"))
                    .text_sm()
                    .mono()
                    .w_fill()
                    .selectable();
            });
        });
}

fn render_export_dialog(
    ui: &mut Ui<'_>,
    palette: Palette,
    state: &mut LogsState,
    filtered_count: usize,
    total_count: usize,
    dropped: Option<u64>,
    cmd: &mut Option<(String, Value)>,
) {
    let description = match dropped {
        Some(n) => format!(
            "将请求导出当前筛选结果（{filtered_count} / {total_count} 行）到指定文件路径。另有 {n} 条较早日志已淘汰，不包含在导出结果中。"
        ),
        None => format!(
            "将请求导出当前筛选结果（{filtered_count} / {total_count} 行）到指定文件路径。"
        ),
    };
    let outcome = ui
        .dialog(EXPORT_DIALOG_KEY)
        .title("导出日志")
        .children(|ui| {
            ui.text(description).text_sm().muted().w_fill();

            ui.column().w_fill().gap(4).children(|ui| {
                ui.text("目标路径").text_sm().font_medium();
                let resp = ui
                    .text_input(&mut state.export_path)
                    .placeholder("例如：logs-export.txt")
                    .mono()
                    .autofocus()
                    .w_fill()
                    .response();
                let submitted = resp.submitted();
                if !state.export_error.is_empty() {
                    ui.text(&state.export_error)
                        .text_sm()
                        .text_color(palette.theme.danger)
                        .w_fill();
                }
                let mut cancel = false;
                let mut confirm = submitted;
                ui.row().w_fill().gap(8).justify_end().children(|ui| {
                    cancel = ui.button("取消").outline().clicked();
                    confirm |= ui.button("确认导出").primary().clicked();
                });
                (cancel, confirm)
            })
        });

    if let Some((cancel, confirm)) = outcome {
        if cancel {
            state.export_error.clear();
            ui.close_dialog(EXPORT_DIALOG_KEY);
        } else if confirm {
            match validate_export_path(&state.export_path) {
                Ok(path) => {
                    emit_cmd(cmd, "logs.export", json!({ "path": path }));
                    state.status = format!("已请求导出至 {path}");
                    state.export_error.clear();
                    ui.close_dialog(EXPORT_DIALOG_KEY);
                }
                Err(msg) => {
                    state.export_error = msg.to_owned();
                }
            }
        }
    }

    if ui.dialog_dismissed(EXPORT_DIALOG_KEY) {
        state.export_error.clear();
    }
}
