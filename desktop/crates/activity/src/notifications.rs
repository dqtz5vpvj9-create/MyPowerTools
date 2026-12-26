//! Notification center view (`_route == "notifications"`).

use cpui::{Align, CursorIcon, IconName, Key, Style, Tone, Ui};
use serde_json::{Value, json};

use crate::model::{
    LevelFilter, NotificationEntry, ReadFilter, Severity, SnapshotData, collect_module_counts,
    fallback, filter_notifications, format_dropped_notifications_notice, format_notification_copy,
    resolve_selected_index,
};
use crate::theme::{
    Palette, copy_with_status, emit_cmd, emit_module_restart, emit_navigate, emit_refresh,
    is_wide_layout, render_dropped_notice, render_error_empty, render_module_chips,
    render_severity_badge, render_stale_cache_note, render_status_strip, row_accent_strip,
    stacked_detail_height, thin_rule,
};

pub const CLEAR_DIALOG_KEY: &str = "mpt-activity-notifications-clear";
const ROW_HEIGHT: f32 = 60.0;

#[derive(Debug, Default)]
pub struct NotificationsState {
    pub search: String,
    pub read_filter: ReadFilter,
    pub level_filter: LevelFilter,
    pub module_filter: String,
    pub selected_key: Option<String>,
    pub status: String,
    pub focus_search: bool,
    pub search_focused: bool,
}

impl NotificationsState {
    pub fn has_active_filters(&self) -> bool {
        !self.search.trim().is_empty()
            || self.read_filter != ReadFilter::All
            || self.level_filter != LevelFilter::All
            || !self.module_filter.trim().is_empty()
    }

    pub fn reset_filters(&mut self) {
        self.search.clear();
        self.read_filter = ReadFilter::All;
        self.level_filter = LevelFilter::All;
        self.module_filter.clear();
    }
}

pub fn show(
    ui: &mut Ui<'_>,
    palette: Palette,
    state: &mut NotificationsState,
    data: &SnapshotData,
    cmd: &mut Option<(String, Value)>,
) {
    let items = &data.notifications;
    let total = items.len();
    let unread_total = items.iter().filter(|n| !n.read).count();
    let has_debug = items.iter().any(|n| n.severity == Severity::Debug)
        || state.level_filter == LevelFilter::Debug;
    let dropped = data.notifications_dropped.filter(|&n| n > 0);
    let module_counts = collect_module_counts(items.iter().map(|n| n.module.as_str()));

    let filtered = filter_notifications(
        items,
        &state.search,
        state.read_filter,
        state.level_filter,
        &state.module_filter,
    );
    let mut selected_pos =
        resolve_selected_index(items, &filtered, state.selected_key.as_deref(), |n| {
            n.row_key.as_str()
        });

    let mut scroll_target: Option<usize> = None;
    let modal_open = ui.is_dialog_open(CLEAR_DIALOG_KEY);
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

    let selected_item = selected_pos
        .and_then(|pos| filtered.get(pos))
        .and_then(|&i| items.get(i));

    // Header
    ui.row()
        .w_fill()
        .gap(8)
        .items_center()
        .flex_wrap()
        .children(|ui| {
            ui.row().gap(6).items_center().flex_wrap().children(|ui| {
                ui.icon(IconName::Bell)
                    .size(16)
                    .text_color(palette.accent);
                ui.heading("通知中心");
                ui.badge(format!("共 {total} 条")).tone(Tone::Neutral);
                if unread_total > 0 {
                    ui.badge(format!("{unread_total} 未读")).primary();
                }
                if let Some(n) = dropped {
                    ui.badge(format!("已淘汰 {n} 条")).warning();
                }
                if filtered.len() != total {
                    ui.badge(format!("筛选 {} 条", filtered.len()))
                        .tone(Tone::Neutral);
                }
            });
            ui.spacer();
            ui.row().gap(6).items_center().children(|ui| {
                if let Some(item) = selected_item {
                    let target_read = !item.read;
                    let label = if target_read {
                        "标记已读"
                    } else {
                        "标记未读"
                    };
                    let btn = ui
                        .button(label)
                        .icon(if target_read {
                            IconName::Check
                        } else {
                            IconName::EyeOff
                        })
                        .outline()
                        .small()
                        .disabled(item.id.is_empty());
                    if btn.clicked() {
                        emit_cmd(
                            cmd,
                            "notifications.mark",
                            json!({ "id": item.id, "read": target_read }),
                        );
                    }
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
                let clear_btn = ui
                    .button("清空通知")
                    .icon(IconName::Trash)
                    .danger()
                    .small()
                    .disabled(total == 0);
                if clear_btn.clicked() {
                    ui.open_dialog(CLEAR_DIALOG_KEY);
                }
            });
        });

    render_status_strip(ui, palette, &mut state.status);

    if let Some(n) = dropped {
        render_dropped_notice(ui, &format_dropped_notifications_notice(n, total));
    }

    if total > 0 && !data.error.is_empty() {
        render_stale_cache_note(
            ui,
            palette,
            "同步异常，当前显示的是上次获取的通知记录。",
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
                .placeholder("搜索标题、正文、模块或时间…")
                .icon(IconName::Search)
                .clearable()
                .small()
                .w(260)
                .response();
            state.search_focused = search_resp.focused();
            if state.focus_search {
                ui.focus(&search_resp);
                state.focus_search = false;
                state.search_focused = true;
            }

            ui.segmented(&mut state.read_filter)
                .small()
                .aria_label("已读状态筛选")
                .children(|group| {
                    group.item(ReadFilter::All, "全部");
                    group.item(ReadFilter::Unread, "未读");
                    group.item(ReadFilter::Read, "已读");
                });

            ui.segmented(&mut state.level_filter)
                .small()
                .aria_label("通知级别筛选")
                .children(|group| {
                    group.item(LevelFilter::All, "全部级别");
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

    if module_counts.len() > 1 {
        render_module_chips(ui, "模块：", &module_counts, &mut state.module_filter);
    }

    thin_rule(ui, palette);

    // Body
    let mut clicked_key: Option<String> = None;
    let mut mark_req: Option<(String, bool)> = None;
    let mut nav_req: Option<String> = None;
    let mut restart_req: Option<String> = None;
    let mut copy_req: Option<(&'static str, String)> = None;

    if total == 0 {
        if !data.error.is_empty() {
            render_error_empty(ui, "通知中心暂不可用", &data.error, data.busy, cmd);
        } else {
            ui.empty("暂无通知")
                .icon(IconName::Inbox)
                .description("运行中的模块事件与系统提醒会显示在这里。")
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
        ui.empty("没有匹配筛选条件的通知")
            .icon(IconName::ClearResults)
            .description("请调整搜索关键词、已读状态或级别筛选。")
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

        let mut render_list = |ui: &mut Ui<'_>, mark_req: &mut Option<(String, bool)>| {
            let list_resp = ui
                .list(filtered.len())
                .row_height(ROW_HEIGHT)
                .fill()
                .scrollbar_gutter()
                .row_key(|row| row_keys[row])
                .show(|ui, row| {
                    let item = &items[filtered[row]];
                    let is_selected = selected_ref == Some(item.row_key.as_str());
                    render_notification_row(
                        ui,
                        palette,
                        row,
                        item,
                        is_selected,
                        &mut clicked_key,
                        mark_req,
                    );
                });
            if let Some(pos) = scroll_target {
                ui.scroll_to_row(&list_resp, pos);
            }
        };

        if wide {
            ui.row().fill().gap(10).items_stretch().children(|ui| {
                ui.column()
                    .fill()
                    .children(|ui| render_list(ui, &mut mark_req));
                ui.vertical_separator();
                ui.column().w(360).h_fill().children(|ui| {
                    render_notification_detail(
                        ui,
                        palette,
                        selected_detail,
                        &mut mark_req,
                        &mut nav_req,
                        &mut restart_req,
                        &mut copy_req,
                    );
                });
            });
        } else {
            let detail_h = stacked_detail_height(ui);
            ui.column().fill().gap(8).children(|ui| {
                ui.column()
                    .fill()
                    .children(|ui| render_list(ui, &mut mark_req));
                thin_rule(ui, palette);
                ui.column().w_fill().h(detail_h).children(|ui| {
                    render_notification_detail(
                        ui,
                        palette,
                        selected_detail,
                        &mut mark_req,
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
    if let Some((id, read)) = mark_req {
        emit_cmd(cmd, "notifications.mark", json!({ "id": id, "read": read }));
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

    // Clear confirmation dialog
    let clear_desc = match dropped {
        Some(n) => format!(
            "将移除当前保留的 {total} 条通知（另有 {n} 条较早通知已淘汰），此操作无法撤销。"
        ),
        None => format!("将移除当前保存的 {total} 条通知，此操作无法撤销。"),
    };
    let confirmed = ui
        .alert_dialog(CLEAR_DIALOG_KEY, "清空全部通知？")
        .description(clear_desc)
        .cancel("取消")
        .confirm("确认清空")
        .danger()
        .confirmed();
    if confirmed {
        emit_cmd(cmd, "notifications.clear", json!({}));
        state.selected_key = None;
        state.status = "已提交清空通知请求".to_owned();
    }
}

fn render_notification_row(
    ui: &mut Ui<'_>,
    palette: Palette,
    row_index: usize,
    item: &NotificationEntry,
    is_selected: bool,
    clicked_key: &mut Option<String>,
    mark_req: &mut Option<(String, bool)>,
) {
    let bg = if is_selected {
        palette.row_selected
    } else if row_index % 2 == 1 {
        palette.row_alt
    } else {
        palette.theme.background
    };
    let bar = palette
        .severity_bar(item.severity)
        .or_else(|| (!item.read).then_some(palette.unread_bar));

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
                .py(6)
                .gap(3)
                .justify_center()
                .children(|ui| {
                    ui.row().w_fill().gap(6).items_center().children(|ui| {
                        if !item.read {
                            ui.container(
                                Style::default()
                                    .size(6, 6)
                                    .rounded(3)
                                    .bg(palette.unread_bar),
                            );
                        }
                        let title = ui.text(item.display_title()).truncate().w_fill();
                        let _ = if item.read {
                            title.font_normal()
                        } else {
                            title.font_semibold()
                        };
                        render_severity_badge(ui, item.severity, false);
                        let toggle_label = if item.read { "标为未读" } else { "标为已读" };
                        let toggle_btn = ui
                            .button(toggle_label)
                            .small()
                            .when(!item.read, |b| b.outline())
                            .when(item.read, |b| b.ghost())
                            .disabled(item.id.is_empty())
                            .aria_label(format!("{toggle_label}：{}", item.display_title()));
                        if toggle_btn.clicked() {
                            *mark_req = Some((item.id.clone(), !item.read));
                        }
                        if ui
                            .button("详情")
                            .ghost()
                            .small()
                            .aria_label(format!("查看通知详情：{}", item.display_title()))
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
                        if !item.body.is_empty() {
                            ui.text(&item.body)
                                .text_sm()
                                .muted()
                                .truncate()
                                .w_fill()
                                .text_align(Align::Start);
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

fn render_notification_detail(
    ui: &mut Ui<'_>,
    palette: Palette,
    selected: Option<&NotificationEntry>,
    mark_req: &mut Option<(String, bool)>,
    nav_req: &mut Option<String>,
    restart_req: &mut Option<String>,
    copy_req: &mut Option<(&'static str, String)>,
) {
    let Some(item) = selected else {
        ui.empty("选择一条通知查看详情")
            .icon(IconName::Info)
            .description("左侧列表中点击任意通知，即可查看完整正文、元数据和恢复操作。");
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
                ui.badge(if item.read { "已读" } else { "未读" })
                    .tone(if item.read {
                        Tone::Neutral
                    } else {
                        Tone::Accent
                    });
            });

            ui.text(item.display_title())
                .font_semibold()
                .text_size(15)
                .w_fill()
                .selectable();

            ui.flow().w_fill().gap(6).children(|ui| {
                let target_read = !item.read;
                let mark_label = if target_read {
                    "标记为已读"
                } else {
                    "标记为未读"
                };
                if ui
                    .button(mark_label)
                    .icon(if target_read {
                        IconName::Check
                    } else {
                        IconName::EyeOff
                    })
                    .when(target_read, |b| b.primary())
                    .when(!target_read, |b| b.outline())
                    .small()
                    .disabled(item.id.is_empty())
                    .clicked()
                {
                    *mark_req = Some((item.id.clone(), target_read));
                }
                if ui
                    .button("复制详情")
                    .icon(IconName::Copy)
                    .outline()
                    .small()
                    .clicked()
                {
                    *copy_req = Some(("通知详情", format_notification_copy(item)));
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
                    let is_urgent = matches!(
                        item.severity,
                        crate::model::Severity::Error | crate::model::Severity::Warning
                    );
                    if ui
                        .button("重启模块")
                        .icon(IconName::Rollback)
                        .when(is_urgent, |b| b.danger())
                        .when(!is_urgent, |b| b.outline())
                        .small()
                        .clicked()
                    {
                        *restart_req = Some(item.module.clone());
                    }
                }
            });

            thin_rule(ui, palette);

            ui.description_list().vertical().children(|list| {
                list.item("通知 ID").children(|ui| {
                    ui.text(fallback(&item.id, "—"))
                        .text_sm()
                        .mono()
                        .selectable()
                        .w_fill();
                });
                list.item("来源模块").children(|ui| {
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
            });

            thin_rule(ui, palette);

            ui.text("正文内容").text_sm().font_medium().muted();
            if item.body.is_empty() {
                ui.text("该通知未附带额外正文。").text_sm().muted();
            } else {
                ui.container(
                    Style::column()
                        .w_fill()
                        .p(10)
                        .bg(palette.subtle_bg)
                        .rounded(palette.theme.radius),
                )
                .children(|ui| {
                    ui.text(&item.body).w_fill().selectable();
                });
            }
        });
}
