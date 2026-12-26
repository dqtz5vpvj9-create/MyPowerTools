//! Runtime diagnostics page (`_route == "diagnostics"`).
//!
//! Hosts the default module diagnostics tab plus read-only process snapshot and broker audit tabs.
//! All data arrives through the parent snapshot; this view performs no polling or OS inspection.

use cpui::{CursorIcon, IconName, Key, Style, Tone, Ui};
use serde_json::Value;

use crate::model::{
    BrokerAuditEntry, BrokerAuditResult, BrokerAuditResultFilter, DiagStateFilter,
    DiagnosticModule, DiagnosticsTab, ModuleHealth, ProcessEntry, ProcessSort, SnapshotData,
    collect_module_counts, display_audit_result, display_state_text, fallback,
    filter_and_sort_processes, filter_broker_audit, filter_diagnostic_modules,
    format_broker_audit_copy, format_broker_audit_list_copy, format_module_copy,
    format_process_copy, format_processes_copy, resolve_selected_index, total_process_cpu,
    total_process_memory_mib,
};
use crate::theme::{
    Palette, copy_with_status, emit_module_restart, emit_navigate, emit_refresh, is_wide_layout,
    render_audit_result_badge, render_error_empty, render_module_chips, render_stale_cache_note,
    render_state_badge, render_status_strip, row_accent_strip, stacked_detail_height, thin_rule,
};

const MODULE_ROW_HEIGHT: f32 = 56.0;
const PROCESS_ROW_HEIGHT: f32 = 46.0;
const AUDIT_ROW_HEIGHT: f32 = 58.0;

#[derive(Debug, Default)]
pub struct DiagnosticsState {
    pub tab: DiagnosticsTab,
    pub search: String,
    pub state_filter: DiagStateFilter,
    pub selected_key: Option<String>,
    pub process_search: String,
    pub process_sort: ProcessSort,
    pub selected_process_key: Option<String>,
    pub audit_search: String,
    pub audit_result_filter: BrokerAuditResultFilter,
    pub audit_module_filter: String,
    pub selected_audit_key: Option<String>,
    pub show_raw_json: bool,
    pub status: String,
    pub focus_search: bool,
    pub search_focused: bool,
}

impl DiagnosticsState {
    pub fn has_active_module_filters(&self) -> bool {
        !self.search.trim().is_empty() || self.state_filter != DiagStateFilter::All
    }

    pub fn reset_module_filters(&mut self) {
        self.search.clear();
        self.state_filter = DiagStateFilter::All;
    }

    pub fn has_active_process_filters(&self) -> bool {
        !self.process_search.trim().is_empty() || self.process_sort != ProcessSort::Default
    }

    pub fn reset_process_filters(&mut self) {
        self.process_search.clear();
        self.process_sort = ProcessSort::Default;
    }

    pub fn has_active_audit_filters(&self) -> bool {
        !self.audit_search.trim().is_empty()
            || self.audit_result_filter != BrokerAuditResultFilter::All
            || !self.audit_module_filter.trim().is_empty()
    }

    pub fn reset_audit_filters(&mut self) {
        self.audit_search.clear();
        self.audit_result_filter = BrokerAuditResultFilter::All;
        self.audit_module_filter.clear();
    }
}

pub fn show(
    ui: &mut Ui<'_>,
    palette: Palette,
    state: &mut DiagnosticsState,
    data: &SnapshotData,
    raw_diagnostics: Option<&Value>,
    cmd: &mut Option<(String, Value)>,
) {
    let diag = &data.diagnostics;
    let module_total = diag.modules.len();
    let abnormal = diag.abnormal_count();
    let proc_total = data.processes.len();
    let audit_total = data.broker_audit.len();
    let audit_issue_count = data
        .broker_audit
        .iter()
        .filter(|e| matches!(e.result_kind, BrokerAuditResult::Denied | BrokerAuditResult::Error))
        .count();

    let mut copy_req: Option<(&'static str, String)> = None;
    let raw_json_text = format_raw_diagnostics_json(raw_diagnostics);

    // Header
    ui.row()
        .w_fill()
        .gap(8)
        .items_center()
        .flex_wrap()
        .children(|ui| {
            ui.row().gap(6).items_center().flex_wrap().children(|ui| {
                ui.icon(IconName::Cpu)
                    .size(16)
                    .text_color(palette.accent);
                ui.heading("系统诊断");
                match diag.connected {
                    Some(true) => {
                        ui.badge("核心已连接").success().icon(IconName::Success);
                    }
                    Some(false) => {
                        ui.badge("核心未连接").danger().icon(IconName::Error);
                    }
                    None => {
                        ui.badge("连接状态未知").tone(Tone::Neutral);
                    }
                }
                if abnormal > 0 {
                    ui.badge(format!("{abnormal} 异常模块")).danger();
                }
                if audit_issue_count > 0 {
                    ui.badge(format!("{audit_issue_count} 审计异常")).warning();
                }
            });
            ui.spacer();
            ui.row().gap(6).items_center().children(|ui| {
                if ui
                    .button(if state.show_raw_json {
                        "隐藏 JSON"
                    } else {
                        "查看 JSON"
                    })
                    .icon(IconName::Code)
                    .when(state.show_raw_json, |b| b.primary())
                    .when(!state.show_raw_json, |b| b.outline())
                    .small()
                    .disabled(raw_json_text.is_empty())
                    .clicked()
                {
                    state.show_raw_json = !state.show_raw_json;
                }
                if ui
                    .button("复制诊断 JSON")
                    .icon(IconName::Copy)
                    .outline()
                    .small()
                    .disabled(raw_json_text.is_empty())
                    .clicked()
                {
                    copy_req = Some(("诊断 JSON", raw_json_text.clone()));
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

    // Recovery alert when core connection is lost
    if diag.connected == Some(false) {
        ui.row()
            .w_fill()
            .gap(8)
            .items_center()
            .children(|ui| {
                ui.column().w_fill().children(|ui| {
                    ui.alert("未能连接到后台核心进程，模块状态可能不是最新结果。")
                        .title("核心连接已断开")
                        .danger();
                });
                if ui
                    .button("重试连接")
                    .icon(IconName::Refresh)
                    .danger()
                    .small()
                    .loading(data.busy)
                    .clicked()
                {
                    emit_refresh(cmd);
                }
            });
    }

    // Compact KPI strip
    ui.grid(140.0).gap(8).children(|ui| {
        metric_tile(ui, palette, "核心版本", fallback(&diag.version, "—"), None);
        metric_tile(ui, palette, "操作系统", fallback(&diag.os, "—"), None);
        metric_tile(ui, palette, "运行时长", fallback(&diag.uptime, "—"), None);
        metric_tile(ui, palette, "核心内存", fallback(&diag.core_mib, "—"), None);
        let (conn_text, conn_tone) = match diag.connected {
            Some(true) => ("已连接", Some(Tone::Success)),
            Some(false) => ("未连接", Some(Tone::Danger)),
            None => ("未知", None),
        };
        metric_tile(ui, palette, "IPC 状态", conn_text, conn_tone);
        let abnormal_text = format!("{abnormal} / {module_total}");
        let abnormal_tone = if abnormal > 0 {
            Some(Tone::Danger)
        } else if module_total > 0 {
            Some(Tone::Success)
        } else {
            None
        };
        metric_tile(ui, palette, "异常模块", &abnormal_text, abnormal_tone);

        if data.has_processes_field || proc_total > 0 {
            let proc_text = proc_total.to_string();
            metric_tile(ui, palette, "进程数", &proc_text, None);
        }
        if data.has_broker_audit_field || audit_total > 0 {
            let audit_text = if audit_issue_count > 0 {
                format!("{audit_total}（{audit_issue_count} 异常）")
            } else {
                audit_total.to_string()
            };
            let audit_tone = (audit_issue_count > 0).then_some(Tone::Warning);
            metric_tile(ui, palette, "提权审计", &audit_text, audit_tone);
        }
        if let Some(dropped_logs) = data.logs_dropped {
            let text = dropped_logs.to_string();
            let tone = (dropped_logs > 0).then_some(Tone::Warning);
            metric_tile(ui, palette, "已淘汰日志", &text, tone);
        }
        if let Some(dropped_notifs) = data.notifications_dropped {
            let text = dropped_notifs.to_string();
            let tone = (dropped_notifs > 0).then_some(Tone::Warning);
            metric_tile(ui, palette, "已淘汰通知", &text, tone);
        }
    });

    // Optional raw JSON preview
    if state.show_raw_json && !raw_json_text.is_empty() {
        ui.column()
            .w_fill()
            .h(160)
            .p(8)
            .gap(6)
            .bg(palette.subtle_bg)
            .rounded(palette.theme.radius)
            .bordered()
            .children(|ui| {
                ui.row().w_fill().items_center().children(|ui| {
                    ui.text("原始诊断 JSON").text_sm().font_medium().muted();
                    ui.spacer();
                    if ui
                        .button("复制 JSON")
                        .icon(IconName::Copy)
                        .ghost()
                        .small()
                        .clicked()
                    {
                        copy_req = Some(("诊断 JSON", raw_json_text.clone()));
                    }
                });
                ui.scroll().fill().scrollbar_gutter().children(|ui| {
                    ui.text(&raw_json_text)
                        .text_sm()
                        .mono()
                        .w_fill()
                        .selectable();
                });
            });
    }

    // Section tabs
    let audit_label = if audit_issue_count > 0 {
        format!("提权审计 ({audit_total} · {audit_issue_count} 异常)")
    } else {
        format!("提权审计 ({audit_total})")
    };
    let tabs = [
        (DiagnosticsTab::Modules, format!("模块 ({module_total})")),
        (DiagnosticsTab::Processes, format!("进程 ({proc_total})")),
        (DiagnosticsTab::BrokerAudit, audit_label),
    ];
    let prev_tab = state.tab;
    ui.tabs(&mut state.tab, &tabs).line();
    if state.tab != prev_tab {
        state.search_focused = false;
    }

    match state.tab {
        DiagnosticsTab::Modules => {
            show_modules_tab(ui, palette, state, data, &mut copy_req, cmd);
        }
        DiagnosticsTab::Processes => {
            show_processes_tab(ui, palette, state, data, &mut copy_req, cmd);
        }
        DiagnosticsTab::BrokerAudit => {
            show_broker_audit_tab(ui, palette, state, data, &mut copy_req, cmd);
        }
    }

    if let Some((label, text)) = copy_req {
        copy_with_status(ui, &mut state.status, label, text);
    }
}

fn show_modules_tab(
    ui: &mut Ui<'_>,
    palette: Palette,
    state: &mut DiagnosticsState,
    data: &SnapshotData,
    copy_req: &mut Option<(&'static str, String)>,
    cmd: &mut Option<(String, Value)>,
) {
    let diag = &data.diagnostics;
    let modules = &diag.modules;
    let total = modules.len();
    let abnormal = diag.abnormal_count();
    let healthy = diag.healthy_count();
    let stopped = diag.stopped_count();

    let filtered = filter_diagnostic_modules(modules, &state.search, state.state_filter);
    let mut selected_pos =
        resolve_selected_index(modules, &filtered, state.selected_key.as_deref(), |m| {
            m.row_key.as_str()
        });

    let mut scroll_target: Option<usize> = None;
    if !state.search_focused && !filtered.is_empty() {
        apply_list_keyboard_nav(ui, filtered.len(), &mut selected_pos, &mut scroll_target);
    }

    if let Some(pos) = selected_pos
        && let Some(module) = modules.get(filtered[pos])
    {
        state.selected_key = Some(module.row_key.clone());
    }

    if total > 0 && !data.error.is_empty() {
        render_stale_cache_note(
            ui,
            palette,
            "同步异常，当前显示的是上次获取的模块诊断信息。",
        );
    }

    // Module filter toolbar
    ui.row()
        .w_fill()
        .gap(8)
        .items_center()
        .flex_wrap()
        .children(|ui| {
            let search_resp = ui
                .text_input(&mut state.search)
                .placeholder("搜索模块名称、ID、状态或摘要…")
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

            ui.segmented(&mut state.state_filter)
                .small()
                .aria_label("模块健康状态筛选")
                .children(|group| {
                    group.item(DiagStateFilter::All, format!("全部 ({total})"));
                    group.item(DiagStateFilter::Healthy, format!("正常 ({healthy})"));
                    group.item(DiagStateFilter::Abnormal, format!("异常 ({abnormal})"));
                    group.item(DiagStateFilter::Stopped, format!("已停止 ({stopped})"));
                });

            if state.has_active_module_filters()
                && ui
                    .button("清除筛选")
                    .icon(IconName::Close)
                    .ghost()
                    .small()
                    .clicked()
            {
                state.reset_module_filters();
            }
        });

    thin_rule(ui, palette);

    let mut clicked_key: Option<String> = None;
    let mut nav_req: Option<String> = None;
    let mut restart_req: Option<String> = None;

    if total == 0 {
        if !data.error.is_empty() {
            render_error_empty(ui, "诊断数据暂不可用", &data.error, data.busy, cmd);
        } else {
            ui.empty("暂无模块诊断信息")
                .icon(IconName::Modules)
                .description("核心返回模块清单后，这里将展示运行状态、摘要与重启控制。")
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
        ui.empty("没有匹配筛选条件的模块")
            .icon(IconName::ClearResults)
            .description("请调整搜索关键词或健康状态筛选。")
            .children(|ui| {
                if ui
                    .button("清除筛选")
                    .icon(IconName::Close)
                    .outline()
                    .small()
                    .clicked()
                {
                    state.reset_module_filters();
                }
            });
    } else {
        let wide = is_wide_layout(ui);
        let row_keys: Vec<&str> = filtered
            .iter()
            .map(|&idx| modules[idx].row_key.as_str())
            .collect();
        let selected_ref = selected_pos.and_then(|p| row_keys.get(p).copied());
        let selected_detail = selected_pos
            .and_then(|p| filtered.get(p))
            .and_then(|&idx| modules.get(idx));

        let mut render_list = |ui: &mut Ui<'_>,
                               nav_req: &mut Option<String>,
                               restart_req: &mut Option<String>| {
            let list_resp = ui
                .list(filtered.len())
                .row_height(MODULE_ROW_HEIGHT)
                .fill()
                .scrollbar_gutter()
                .row_key(|row| row_keys[row])
                .show(|ui, row| {
                    let module = &modules[filtered[row]];
                    let is_selected = selected_ref == Some(module.row_key.as_str());
                    render_module_row(
                        ui,
                        palette,
                        row,
                        module,
                        is_selected,
                        &mut clicked_key,
                        nav_req,
                        restart_req,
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
                    .children(|ui| render_list(ui, &mut nav_req, &mut restart_req));
                ui.vertical_separator();
                ui.column().w(360).h_fill().children(|ui| {
                    render_module_detail(
                        ui,
                        palette,
                        selected_detail,
                        &mut nav_req,
                        &mut restart_req,
                        copy_req,
                    );
                });
            });
        } else {
            let detail_h = stacked_detail_height(ui);
            ui.column().fill().gap(8).children(|ui| {
                ui.column()
                    .fill()
                    .children(|ui| render_list(ui, &mut nav_req, &mut restart_req));
                thin_rule(ui, palette);
                ui.column().w_fill().h(detail_h).children(|ui| {
                    render_module_detail(
                        ui,
                        palette,
                        selected_detail,
                        &mut nav_req,
                        &mut restart_req,
                        copy_req,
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
}

fn show_processes_tab(
    ui: &mut Ui<'_>,
    palette: Palette,
    state: &mut DiagnosticsState,
    data: &SnapshotData,
    copy_req: &mut Option<(&'static str, String)>,
    cmd: &mut Option<(String, Value)>,
) {
    let items = &data.processes;
    let total = items.len();
    let filtered = filter_and_sort_processes(items, &state.process_search, state.process_sort);
    let mut selected_pos =
        resolve_selected_index(items, &filtered, state.selected_process_key.as_deref(), |p| {
            p.row_key.as_str()
        });

    let mut scroll_target: Option<usize> = None;
    if !state.search_focused && !filtered.is_empty() {
        apply_list_keyboard_nav(ui, filtered.len(), &mut selected_pos, &mut scroll_target);
    }

    if let Some(pos) = selected_pos
        && let Some(proc_entry) = items.get(filtered[pos])
    {
        state.selected_process_key = Some(proc_entry.row_key.clone());
    }

    if total > 0 && !data.error.is_empty() {
        render_stale_cache_note(
            ui,
            palette,
            "同步异常，当前显示的是上次获取的进程快照。",
        );
    }

    let total_mem = total_process_memory_mib(items);
    let total_cpu = total_process_cpu(items);

    // Filter toolbar
    ui.row()
        .w_fill()
        .gap(8)
        .items_center()
        .flex_wrap()
        .children(|ui| {
            let search_resp = ui
                .text_input(&mut state.process_search)
                .placeholder("搜索进程名称或 PID…")
                .icon(IconName::Search)
                .clearable()
                .small()
                .w(240)
                .response();
            state.search_focused = search_resp.focused();
            if state.focus_search {
                ui.focus(&search_resp);
                state.focus_search = false;
                state.search_focused = true;
            }

            ui.segmented(&mut state.process_sort)
                .small()
                .aria_label("进程排序方式")
                .children(|group| {
                    group.item(ProcessSort::Default, "默认");
                    group.item(ProcessSort::MemoryDesc, "按内存");
                    group.item(ProcessSort::CpuDesc, "按 CPU");
                    group.item(ProcessSort::PidAsc, "按 PID");
                    group.item(ProcessSort::NameAsc, "按名称");
                });

            ui.badge("只读视图").tone(Tone::Neutral);

            if state.has_active_process_filters()
                && ui
                    .button("清除筛选")
                    .icon(IconName::Close)
                    .ghost()
                    .small()
                    .clicked()
            {
                state.reset_process_filters();
            }

            ui.spacer();

            if ui
                .button("复制进程列表")
                .icon(IconName::Copy)
                .outline()
                .small()
                .disabled(filtered.is_empty())
                .clicked()
            {
                *copy_req = Some(("进程列表", format_processes_copy(items, &filtered)));
            }
        });

    if total > 0 {
        let mem_text = total_mem.map_or_else(|| "—".to_owned(), format_mib_total);
        let cpu_text = total_cpu.map_or_else(|| "—".to_owned(), |v| format!("{v:.1}%"));
        ui.text(format!(
            "显示 {}/{total} 个进程 · 内存合计 {mem_text} · CPU 合计 {cpu_text}（来自快照，不启用后台轮询）",
            filtered.len()
        ))
        .text_sm()
        .muted()
        .tabular_nums(true)
        .w_fill();
    }

    thin_rule(ui, palette);

    let mut clicked_key: Option<String> = None;

    if total == 0 {
        if !data.error.is_empty() {
            render_error_empty(ui, "进程快照暂不可用", &data.error, data.busy, cmd);
        } else {
            ui.empty("暂无进程列表")
                .icon(IconName::Cpu)
                .description("当前快照未包含进程数据。禁用进程监控时不会启动额外轮询。")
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
        ui.empty("没有匹配的进程")
            .icon(IconName::ClearResults)
            .description("请调整搜索关键词。")
            .children(|ui| {
                if ui
                    .button("清除筛选")
                    .icon(IconName::Close)
                    .outline()
                    .small()
                    .clicked()
                {
                    state.reset_process_filters();
                }
            });
    } else {
        let wide = is_wide_layout(ui);
        let row_keys: Vec<&str> = filtered
            .iter()
            .map(|&idx| items[idx].row_key.as_str())
            .collect();
        let selected_ref = selected_pos.and_then(|p| row_keys.get(p).copied());
        let selected_detail = selected_pos
            .and_then(|p| filtered.get(p))
            .and_then(|&idx| items.get(idx));

        let mut render_list = |ui: &mut Ui<'_>| {
            let list_resp = ui
                .list(filtered.len())
                .row_height(PROCESS_ROW_HEIGHT)
                .fill()
                .scrollbar_gutter()
                .row_key(|row| row_keys[row])
                .show(|ui, row| {
                    let proc_entry = &items[filtered[row]];
                    let is_selected = selected_ref == Some(proc_entry.row_key.as_str());
                    render_process_row(ui, palette, row, proc_entry, is_selected, &mut clicked_key);
                });
            if let Some(pos) = scroll_target {
                ui.scroll_to_row(&list_resp, pos);
            }
        };

        if wide {
            ui.row().fill().gap(10).items_stretch().children(|ui| {
                ui.column().fill().children(|ui| render_list(ui));
                ui.vertical_separator();
                ui.column().w(340).h_fill().children(|ui| {
                    render_process_detail(ui, palette, selected_detail, items, &filtered, copy_req);
                });
            });
        } else {
            let detail_h = stacked_detail_height(ui);
            ui.column().fill().gap(8).children(|ui| {
                ui.column().fill().children(|ui| render_list(ui));
                thin_rule(ui, palette);
                ui.column().w_fill().h(detail_h).children(|ui| {
                    render_process_detail(ui, palette, selected_detail, items, &filtered, copy_req);
                });
            });
        }
    }

    if let Some(key) = clicked_key {
        state.selected_process_key = Some(key);
    }
}

fn show_broker_audit_tab(
    ui: &mut Ui<'_>,
    palette: Palette,
    state: &mut DiagnosticsState,
    data: &SnapshotData,
    copy_req: &mut Option<(&'static str, String)>,
    cmd: &mut Option<(String, Value)>,
) {
    let items = &data.broker_audit;
    let total = items.len();
    let allowed_count = items
        .iter()
        .filter(|e| e.result_kind == BrokerAuditResult::Allowed)
        .count();
    let denied_count = items
        .iter()
        .filter(|e| e.result_kind == BrokerAuditResult::Denied)
        .count();
    let error_count = items
        .iter()
        .filter(|e| e.result_kind == BrokerAuditResult::Error)
        .count();
    let module_counts = collect_module_counts(items.iter().map(|e| e.module.as_str()));

    let filtered = filter_broker_audit(
        items,
        &state.audit_search,
        state.audit_result_filter,
        &state.audit_module_filter,
    );
    let mut selected_pos =
        resolve_selected_index(items, &filtered, state.selected_audit_key.as_deref(), |e| {
            e.row_key.as_str()
        });

    let mut scroll_target: Option<usize> = None;
    if !state.search_focused && !filtered.is_empty() {
        apply_list_keyboard_nav(ui, filtered.len(), &mut selected_pos, &mut scroll_target);
    }

    if let Some(pos) = selected_pos
        && let Some(entry) = items.get(filtered[pos])
    {
        state.selected_audit_key = Some(entry.row_key.clone());
    }

    if total > 0 && !data.error.is_empty() {
        render_stale_cache_note(
            ui,
            palette,
            "同步异常，当前显示的是上次获取的提权审计记录。",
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
                .text_input(&mut state.audit_search)
                .placeholder("搜索模块、操作、原因或结果…")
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

            ui.segmented(&mut state.audit_result_filter)
                .small()
                .aria_label("审计结果筛选")
                .children(|group| {
                    group.item(BrokerAuditResultFilter::All, format!("全部 ({total})"));
                    group.item(
                        BrokerAuditResultFilter::Allowed,
                        format!("允许 ({allowed_count})"),
                    );
                    group.item(
                        BrokerAuditResultFilter::Denied,
                        format!("拒绝 ({denied_count})"),
                    );
                    group.item(
                        BrokerAuditResultFilter::Error,
                        format!("错误 ({error_count})"),
                    );
                });

            if state.has_active_audit_filters()
                && ui
                    .button("清除筛选")
                    .icon(IconName::Close)
                    .ghost()
                    .small()
                    .clicked()
            {
                state.reset_audit_filters();
            }

            ui.spacer();

            if ui
                .button("复制审计记录")
                .icon(IconName::Copy)
                .outline()
                .small()
                .disabled(filtered.is_empty())
                .clicked()
            {
                *copy_req = Some((
                    "提权审计记录",
                    format_broker_audit_list_copy(items, &filtered),
                ));
            }
        });

    if module_counts.len() > 1 {
        render_module_chips(ui, "模块：", &module_counts, &mut state.audit_module_filter);
    }

    thin_rule(ui, palette);

    let mut clicked_key: Option<String> = None;
    let mut nav_req: Option<String> = None;

    if total == 0 {
        if !data.error.is_empty() {
            render_error_empty(ui, "提权审计暂不可用", &data.error, data.busy, cmd);
        } else {
            ui.empty("暂无提权审计记录")
                .icon(IconName::History)
                .description("核心提权代理产生的操作审计记录会显示在这里。")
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
        ui.empty("没有匹配筛选条件的审计记录")
            .icon(IconName::ClearResults)
            .description("请调整搜索关键词、结果或模块筛选。")
            .children(|ui| {
                if ui
                    .button("清除筛选")
                    .icon(IconName::Close)
                    .outline()
                    .small()
                    .clicked()
                {
                    state.reset_audit_filters();
                }
            });
    } else {
        let wide = is_wide_layout(ui);
        let row_keys: Vec<&str> = filtered
            .iter()
            .map(|&idx| items[idx].row_key.as_str())
            .collect();
        let selected_ref = selected_pos.and_then(|p| row_keys.get(p).copied());
        let selected_detail = selected_pos
            .and_then(|p| filtered.get(p))
            .and_then(|&idx| items.get(idx));

        let mut render_list = |ui: &mut Ui<'_>| {
            let list_resp = ui
                .list(filtered.len())
                .row_height(AUDIT_ROW_HEIGHT)
                .fill()
                .scrollbar_gutter()
                .row_key(|row| row_keys[row])
                .show(|ui, row| {
                    let entry = &items[filtered[row]];
                    let is_selected = selected_ref == Some(entry.row_key.as_str());
                    render_audit_row(ui, palette, row, entry, is_selected, &mut clicked_key);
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
                    render_audit_detail(ui, palette, selected_detail, &mut nav_req, copy_req);
                });
            });
        } else {
            let detail_h = stacked_detail_height(ui);
            ui.column().fill().gap(8).children(|ui| {
                ui.column().fill().children(|ui| render_list(ui));
                thin_rule(ui, palette);
                ui.column().w_fill().h(detail_h).children(|ui| {
                    render_audit_detail(ui, palette, selected_detail, &mut nav_req, copy_req);
                });
            });
        }
    }

    if let Some(key) = clicked_key {
        state.selected_audit_key = Some(key);
    }
    if let Some(id) = nav_req {
        emit_navigate(cmd, &id);
    }
}

fn apply_list_keyboard_nav(
    ui: &Ui<'_>,
    len: usize,
    selected_pos: &mut Option<usize>,
    scroll_target: &mut Option<usize>,
) {
    let last = len - 1;
    if ui.key_pressed(Key::Down) {
        let next = selected_pos.map_or(0, |p| (p + 1).min(last));
        *selected_pos = Some(next);
        *scroll_target = Some(next);
    } else if ui.key_pressed(Key::Up) {
        let next = selected_pos.map_or(0, |p| p.saturating_sub(1));
        *selected_pos = Some(next);
        *scroll_target = Some(next);
    } else if ui.key_pressed(Key::Home) {
        *selected_pos = Some(0);
        *scroll_target = Some(0);
    } else if ui.key_pressed(Key::End) {
        *selected_pos = Some(last);
        *scroll_target = Some(last);
    }
}

fn format_mib_total(mib: f64) -> String {
    if (mib - mib.round()).abs() < 0.05 {
        format!("{:.0} MiB", mib.round())
    } else {
        format!("{mib:.1} MiB")
    }
}

fn metric_tile(
    ui: &mut Ui<'_>,
    palette: Palette,
    label: &str,
    value: &str,
    tone: Option<Tone>,
) {
    let value_color = match tone {
        Some(Tone::Success) => palette.theme.success,
        Some(Tone::Danger) => palette.theme.danger,
        Some(Tone::Warning) => palette.theme.warning,
        Some(Tone::Accent) => palette.accent,
        _ => palette.theme.foreground,
    };
    ui.column()
        .w_fill()
        .px(10)
        .py(8)
        .gap(2)
        .bg(palette.panel_bg)
        .bordered()
        .rounded(palette.theme.radius)
        .children(|ui| {
            ui.text(label).text_sm().muted().truncate();
            ui.text(value)
                .font_semibold()
                .tabular_nums(true)
                .text_color(value_color)
                .truncate()
                .w_fill();
        });
}

#[allow(clippy::too_many_arguments)]
fn render_module_row(
    ui: &mut Ui<'_>,
    palette: Palette,
    row_index: usize,
    module: &DiagnosticModule,
    is_selected: bool,
    clicked_key: &mut Option<String>,
    nav_req: &mut Option<String>,
    restart_req: &mut Option<String>,
) {
    let health = module.health_bucket();
    let bg = if is_selected {
        palette.row_selected
    } else if row_index % 2 == 1 {
        palette.row_alt
    } else {
        palette.theme.background
    };
    let bar = match health {
        ModuleHealth::Abnormal => Some(palette.error_bar),
        ModuleHealth::Healthy => Some(palette.theme.success),
        ModuleHealth::Stopped => None,
    };

    let ((), resp) = ui
        .row()
        .fill()
        .bg(bg)
        .hover(|s| {
            s.bg(if is_selected {
                palette.row_selected
            } else {
                palette.row_hover
            })
        })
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
                        ui.text(module.display_title())
                            .font_medium()
                            .truncate()
                            .w_fill();
                        render_state_badge(ui, &module.state);
                        if !module.id.is_empty() {
                            if ui
                                .button("打开")
                                .ghost()
                                .small()
                                .aria_label(format!("打开模块：{}", module.display_title()))
                                .clicked()
                            {
                                *nav_req = Some(module.id.clone());
                            }
                            if ui
                                .button("重启")
                                .icon(IconName::Rollback)
                                .small()
                                .when(health == ModuleHealth::Abnormal, |b| b.danger())
                                .when(health != ModuleHealth::Abnormal, |b| b.outline())
                                .aria_label(format!("重启模块：{}", module.display_title()))
                                .clicked()
                            {
                                *restart_req = Some(module.id.clone());
                            }
                        }
                        if ui
                            .button("详情")
                            .ghost()
                            .small()
                            .aria_label(format!("查看模块详情：{}", module.display_title()))
                            .clicked()
                        {
                            *clicked_key = Some(module.row_key.clone());
                        }
                    });
                    ui.row().w_fill().gap(8).items_center().children(|ui| {
                        ui.text(fallback(&module.id, "—"))
                            .text_sm()
                            .mono()
                            .muted()
                            .truncate();
                        if !module.summary.is_empty() {
                            ui.text(&module.summary)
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
        *clicked_key = Some(module.row_key.clone());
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

fn render_module_detail(
    ui: &mut Ui<'_>,
    palette: Palette,
    selected: Option<&DiagnosticModule>,
    nav_req: &mut Option<String>,
    restart_req: &mut Option<String>,
    copy_req: &mut Option<(&'static str, String)>,
) {
    let Some(module) = selected else {
        ui.empty("选择一个模块查看诊断详情")
            .icon(IconName::Info)
            .description("点击左侧模块行可查看状态摘要并执行重启或跳转操作。");
        return;
    };

    let abnormal = module.health_bucket() == ModuleHealth::Abnormal;

    ui.scroll()
        .fill()
        .px(10)
        .py(6)
        .gap(10)
        .scrollbar_gutter()
        .children(|ui| {
            ui.row()
                .w_fill()
                .gap(6)
                .items_center()
                .flex_wrap()
                .children(|ui| {
                    render_state_badge(ui, &module.state);
                });

            ui.text(module.display_title())
                .font_semibold()
                .text_size(15)
                .w_fill()
                .selectable();

            ui.flow().w_fill().gap(6).children(|ui| {
                if !module.id.is_empty() {
                    if ui
                        .button("重启模块")
                        .icon(IconName::Rollback)
                        .when(abnormal, |b| b.danger())
                        .when(!abnormal, |b| b.primary())
                        .small()
                        .clicked()
                    {
                        *restart_req = Some(module.id.clone());
                    }
                    if ui
                        .button("打开模块")
                        .icon(IconName::ExternalLink)
                        .outline()
                        .small()
                        .clicked()
                    {
                        *nav_req = Some(module.id.clone());
                    }
                }
                if ui
                    .button("复制信息")
                    .icon(IconName::Copy)
                    .outline()
                    .small()
                    .clicked()
                {
                    *copy_req = Some(("模块诊断信息", format_module_copy(module)));
                }
            });

            thin_rule(ui, palette);

            ui.description_list().vertical().children(|list| {
                list.item("模块 ID").children(|ui| {
                    ui.text(fallback(&module.id, "—"))
                        .text_sm()
                        .mono()
                        .selectable()
                        .w_fill();
                });
                list.item("当前状态").text(format!(
                    "{} ({})",
                    display_state_text(&module.state),
                    fallback(&module.state, "—")
                ));
            });

            thin_rule(ui, palette);

            ui.text("诊断摘要").text_sm().font_medium().muted();
            ui.container(
                Style::column()
                    .w_fill()
                    .p(10)
                    .bg(palette.subtle_bg)
                    .rounded(palette.theme.radius),
            )
            .children(|ui| {
                ui.text(fallback(&module.summary, "（暂无摘要说明）"))
                    .w_fill()
                    .selectable();
            });
        });
}

fn render_process_row(
    ui: &mut Ui<'_>,
    palette: Palette,
    row_index: usize,
    entry: &ProcessEntry,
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

    let ((), resp) = ui
        .row()
        .fill()
        .bg(bg)
        .hover(|s| {
            s.bg(if is_selected {
                palette.row_selected
            } else {
                palette.row_hover
            })
        })
        .items_center()
        .children_with_response(|ui| {
            ui.row()
                .w_fill()
                .px(10)
                .py(6)
                .gap(8)
                .items_center()
                .children(|ui| {
                    ui.text(entry.display_name())
                        .font_medium()
                        .mono()
                        .truncate()
                        .w_fill();
                    ui.text(format!("PID {}", entry.display_pid()))
                        .text_sm()
                        .mono()
                        .tabular_nums(true)
                        .muted()
                        .w(92)
                        .truncate();
                    ui.text(fallback(&entry.memory_mib_display, "—"))
                        .text_sm()
                        .tabular_nums(true)
                        .w(88)
                        .truncate();
                    ui.text(fallback(&entry.cpu_display, "—"))
                        .text_sm()
                        .tabular_nums(true)
                        .muted()
                        .w(60)
                        .truncate();
                    if ui
                        .button("详情")
                        .ghost()
                        .small()
                        .aria_label(format!("查看进程详情：{}", entry.display_name()))
                        .clicked()
                    {
                        *clicked_key = Some(entry.row_key.clone());
                    }
                });
        });

    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    if resp.clicked() {
        *clicked_key = Some(entry.row_key.clone());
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

fn render_process_detail(
    ui: &mut Ui<'_>,
    palette: Palette,
    selected: Option<&ProcessEntry>,
    items: &[ProcessEntry],
    filtered: &[usize],
    copy_req: &mut Option<(&'static str, String)>,
) {
    let Some(entry) = selected else {
        ui.empty("选择一个进程查看详情")
            .icon(IconName::Info)
            .description("点击左侧进程行可查看 PID、内存与 CPU 快照信息。");
        return;
    };

    ui.scroll()
        .fill()
        .px(10)
        .py(6)
        .gap(10)
        .scrollbar_gutter()
        .children(|ui| {
            ui.row()
                .w_fill()
                .gap(6)
                .items_center()
                .flex_wrap()
                .children(|ui| {
                    ui.badge("只读快照").tone(Tone::Neutral);
                });

            ui.text(entry.display_name())
                .font_semibold()
                .mono()
                .text_size(15)
                .w_fill()
                .selectable();

            ui.flow().w_fill().gap(6).children(|ui| {
                if ui
                    .button("复制信息")
                    .icon(IconName::Copy)
                    .primary()
                    .small()
                    .clicked()
                {
                    *copy_req = Some(("进程信息", format_process_copy(entry)));
                }
                if ui
                    .button("复制全部")
                    .icon(IconName::Copy)
                    .outline()
                    .small()
                    .disabled(filtered.is_empty())
                    .clicked()
                {
                    *copy_req = Some(("进程列表", format_processes_copy(items, filtered)));
                }
            });

            thin_rule(ui, palette);

            ui.description_list().vertical().children(|list| {
                list.item("进程名称").children(|ui| {
                    ui.text(entry.display_name())
                        .text_sm()
                        .mono()
                        .selectable()
                        .w_fill();
                });
                list.item("PID").children(|ui| {
                    ui.text(entry.display_pid())
                        .text_sm()
                        .mono()
                        .tabular_nums(true)
                        .selectable()
                        .w_fill();
                });
                list.item("内存占用").text(fallback(&entry.memory_mib_display, "—"));
                list.item("CPU 占用").text(fallback(&entry.cpu_display, "—"));
            });

            thin_rule(ui, palette);

            ui.text("此列表为只读快照，不提供终止进程操作，也不会在未启用监控时启动轮询。")
                .text_sm()
                .muted()
                .w_fill();
        });
}

fn render_audit_row(
    ui: &mut Ui<'_>,
    palette: Palette,
    row_index: usize,
    entry: &BrokerAuditEntry,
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
    let bar = match entry.result_kind {
        BrokerAuditResult::Error => Some(palette.error_bar),
        BrokerAuditResult::Denied => Some(palette.warn_bar),
        BrokerAuditResult::Allowed => Some(palette.theme.success),
        BrokerAuditResult::Other => None,
    };

    let ((), resp) = ui
        .row()
        .fill()
        .bg(bg)
        .hover(|s| {
            s.bg(if is_selected {
                palette.row_selected
            } else {
                palette.row_hover
            })
        })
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
                        ui.text(entry.display_title())
                            .font_medium()
                            .truncate()
                            .w_fill();
                        render_audit_result_badge(ui, &entry.result);
                        if ui
                            .button("详情")
                            .ghost()
                            .small()
                            .aria_label(format!("查看审计详情：{}", entry.display_title()))
                            .clicked()
                        {
                            *clicked_key = Some(entry.row_key.clone());
                        }
                    });
                    ui.row().w_fill().gap(8).items_center().children(|ui| {
                        ui.text(fallback(&entry.module, "broker"))
                            .text_sm()
                            .mono()
                            .muted()
                            .truncate();
                        ui.text(fallback(&entry.time, "—"))
                            .text_sm()
                            .tabular_nums(true)
                            .muted();
                        if !entry.reason.is_empty() && entry.reason != entry.display_title() {
                            ui.text(&entry.reason)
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
        *clicked_key = Some(entry.row_key.clone());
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

fn render_audit_detail(
    ui: &mut Ui<'_>,
    palette: Palette,
    selected: Option<&BrokerAuditEntry>,
    nav_req: &mut Option<String>,
    copy_req: &mut Option<(&'static str, String)>,
) {
    let Some(entry) = selected else {
        ui.empty("选择一条审计记录查看详情")
            .icon(IconName::Info)
            .description("点击左侧审计行可查看来源模块、判定结果与完整原因。");
        return;
    };

    ui.scroll()
        .fill()
        .px(10)
        .py(6)
        .gap(10)
        .scrollbar_gutter()
        .children(|ui| {
            ui.row()
                .w_fill()
                .gap(6)
                .items_center()
                .flex_wrap()
                .children(|ui| {
                    render_audit_result_badge(ui, &entry.result);
                });

            ui.text(entry.display_title())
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
                    *copy_req = Some(("审计详情", format_broker_audit_copy(entry)));
                }
                if !entry.module.is_empty()
                    && ui
                        .button("打开模块")
                        .icon(IconName::ExternalLink)
                        .outline()
                        .small()
                        .clicked()
                {
                    *nav_req = Some(entry.module.clone());
                }
            });

            thin_rule(ui, palette);

            ui.description_list().vertical().children(|list| {
                list.item("时间").children(|ui| {
                    ui.text(fallback(&entry.time, "—"))
                        .text_sm()
                        .mono()
                        .tabular_nums(true)
                        .selectable()
                        .w_fill();
                });
                list.item("来源模块").children(|ui| {
                    ui.text(fallback(&entry.module, "broker"))
                        .text_sm()
                        .mono()
                        .selectable()
                        .w_fill();
                });
                list.item("操作").children(|ui| {
                    ui.text(fallback(&entry.action, "—"))
                        .text_sm()
                        .mono()
                        .selectable()
                        .w_fill();
                });
                list.item("结果").text(if entry.result.is_empty() {
                    "未知".to_owned()
                } else {
                    format!("{} ({})", display_audit_result(&entry.result), entry.result)
                });
            });

            thin_rule(ui, palette);

            ui.text("判定原因").text_sm().font_medium().muted();
            ui.container(
                Style::column()
                    .w_fill()
                    .p(10)
                    .bg(palette.subtle_bg)
                    .rounded(palette.theme.radius),
            )
            .children(|ui| {
                ui.text(fallback(&entry.reason, "（无附加说明）"))
                    .w_fill()
                    .selectable();
            });
        });
}

fn format_raw_diagnostics_json(raw_diagnostics: Option<&Value>) -> String {
    raw_diagnostics
        .filter(|v| !v.is_null())
        .map(|v| redact_json_value(v, false))
        .and_then(|v| serde_json::to_string_pretty(&v).ok())
        .unwrap_or_default()
}

/// Redacts secrets from diagnostics JSON values.
///
/// Masking contract:
/// - Object keys are redacted inline first via `redact_secrets`.
/// - A post-redaction key whose suffix matches `is_secret_key` is treated as a structured
///   secret field name and forces recursive redaction of its value (non-empty strings and
///   numbers become `"****"`; empty strings, booleans, and nulls remain unchanged).
/// - A key whose embedded inline secret was redacted (e.g. `"access_key=****"` or
///   `"mpt://connection/****"`) is not treated as a structured secret field name unless its
///   post-redaction suffix still matches `is_secret_key` (e.g. `"access_key=****;secret"`)
///   or an enclosing field already forced redaction; its value is still recursively scanned.
/// - If distinct source keys in the same object collapse to the same redacted key, fail closed
///   by replacing that entry's value with `"****"` regardless of order or value type.
fn redact_json_value(value: &Value, force_redact: bool) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = serde_json::Map::with_capacity(map.len());
            for (k, v) in map {
                let redacted_key = redact_secrets(k);
                if let Some(existing) = out.get_mut(&redacted_key) {
                    *existing = Value::String("****".to_owned());
                } else {
                    let key_is_secret = force_redact || is_secret_key(redacted_key.as_bytes());
                    out.insert(redacted_key, redact_json_value(v, key_is_secret));
                }
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| redact_json_value(item, force_redact))
                .collect(),
        ),
        Value::String(s) => {
            if force_redact && !s.is_empty() {
                Value::String("****".to_owned())
            } else {
                Value::String(redact_secrets(s))
            }
        }
        Value::Number(_) if force_redact => Value::String("****".to_owned()),
        other => other.clone(),
    }
}

fn is_ident(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')
}

fn is_secret_key(key: &[u8]) -> bool {
    const WORDS: &[&[u8]] = &[
        b"token",
        b"secret",
        b"password",
        b"passwd",
        b"cookie",
        b"authorization",
        b"api-key",
        b"api_key",
        b"apikey",
        b"access-key",
        b"access_key",
        b"accesskey",
        b"secret-key",
        b"secret_key",
        b"secretkey",
    ];
    WORDS
        .iter()
        .any(|&w| key.len() >= w.len() && key[key.len() - w.len()..].eq_ignore_ascii_case(w))
}

fn redact_secrets(value: &str) -> String {
    let b = value.as_bytes();
    let (mut i, mut start, mut out) = (0, 0, String::new());
    let ws = |mut p: usize| {
        while p < b.len() && b[p].is_ascii_whitespace() {
            p += 1;
        }
        p
    };
    while i < b.len() {
        if let Some(p) = [b"mpt://pair/".as_slice(), b"mpt://cloud/".as_slice()]
            .into_iter()
            .find(|p| b.get(i..i + p.len()).is_some_and(|s| s.eq_ignore_ascii_case(p)))
        {
            let mut end = i + p.len();
            while end < b.len() && is_ident(b[end]) {
                end += 1;
            }
            if end > i + p.len() {
                out.push_str(&value[start..i]);
                out.push_str("mpt://connection/****");
                (i, start) = (end, end);
                continue;
            }
        }
        if !is_ident(b[i]) {
            i += 1;
            continue;
        }
        let mut key_end = i;
        while key_end < b.len() && is_ident(b[key_end]) {
            key_end += 1;
        }
        if is_secret_key(&b[i..key_end]) {
            let quoted_end = if i > 0 && b[i - 1] == b'"' && b.get(key_end) == Some(&b'"') {
                key_end + 1
            } else if i > 1
                && b.get(i - 2..i) == Some(b"\\\"")
                && b.get(key_end..key_end + 2) == Some(b"\\\"")
            {
                key_end + 2
            } else {
                key_end
            };
            let mut p = ws(quoted_end);
            if b.get(p).is_some_and(|c| matches!(c, b'=' | b':')) {
                p = ws(p + 1);
                if matches!(b.get(p), Some(b'"' | b'\'')) {
                    let quote = b[p];
                    let mut v = p + 1;
                    while v < b.len() && b[v] != quote {
                        v += if b[v] == b'\\' && b.get(v + 1).is_some_and(u8::is_ascii) {
                            2
                        } else {
                            1
                        };
                    }
                    if v > p + 1 {
                        out.push_str(&value[start..=p]);
                        out.push_str("****");
                        if v < b.len() {
                            out.push(char::from(quote));
                            (i, start) = (v + 1, v + 1);
                        } else {
                            (i, start) = (v, v);
                        }
                        continue;
                    }
                } else if b.get(p..p + 2) == Some(b"\\\"") {
                    let mut v = p + 2;
                    while v < b.len() && b.get(v..v + 2) != Some(b"\\\"") {
                        v += 1;
                    }
                    if v > p + 2 {
                        out.push_str(&value[start..p + 2]);
                        out.push_str("****");
                        if b.get(v..v + 2) == Some(b"\\\"") {
                            out.push_str("\\\"");
                            (i, start) = (v + 2, v + 2);
                        } else {
                            (i, start) = (v, v);
                        }
                        continue;
                    }
                } else {
                    if b.get(p..p + 6)
                        .is_some_and(|s| s.eq_ignore_ascii_case(b"bearer"))
                        && b.get(p + 6).is_some_and(u8::is_ascii_whitespace)
                    {
                        p = ws(p + 6);
                    }
                    let mut v = p;
                    while v < b.len()
                        && !b[v].is_ascii_whitespace()
                        && !matches!(b[v], b';' | b',' | b'&' | b'"' | b'\'' | b'}' | b']')
                    {
                        v += 1;
                    }
                    if v > p {
                        out.push_str(&value[start..p]);
                        out.push_str("****");
                        (i, start) = (v, v);
                        continue;
                    }
                }
            }
        }
        i = key_end;
    }
    if start == 0 {
        value.to_owned()
    } else {
        out + &value[start..]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cpui::accesskit::{Action, ActionRequest, Role, TreeId};
    use cpui::{App, BaseColor, Color, Context, FrameOutput, Offscreen, Theme};
    use serde_json::json;

    struct DiagHarness {
        state: DiagnosticsState,
        snapshot: Value,
    }

    impl App for DiagHarness {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            let palette = Palette::from_theme(ui.theme());
            let data = SnapshotData::from_value(&self.snapshot);
            let mut cmd = None;
            show(
                ui,
                palette,
                &mut self.state,
                &data,
                self.snapshot.get("diagnostics"),
                &mut cmd,
            );
        }
    }

    fn dark_slate_theme() -> Theme {
        Theme {
            motion: 0.0,
            ..Theme::dark()
                .with_base_color(BaseColor::Slate)
                .with_accent(Color::hex(0x3b82f6))
        }
    }

    fn click_button(
        ctx: &mut Context,
        target: &mut Offscreen,
        app: &mut DiagHarness,
        label: &str,
    ) -> FrameOutput {
        let node_id = ctx
            .accessibility()
            .nodes
            .iter()
            .find(|(_, node)| node.role() == Role::Button && node.label() == Some(label))
            .map(|(id, _)| *id)
            .unwrap_or_else(|| panic!("button not found in access tree: {label}"));
        let accepted = ctx.accessibility_action(ActionRequest {
            action: Action::Click,
            target_tree: TreeId::ROOT,
            target_node: node_id,
            data: None,
        });
        assert!(accepted, "accessibility click rejected for: {label}");
        ctx.frame(target, app)
    }

    #[test]
    fn raw_diagnostics_json_redacts_nested_secrets() {
        let snapshot = json!({
            "_route": "diagnostics",
            "diagnostics": {
                "version": "2.0.0",
                "connected": true,
                "access_key": "top-secret-val",
                "tokenCount": 7,
                "emptyToken": "",
                "use_token": true,
                "access_key=key-embedded-secret": "ok",
                "secret": {
                    "primary": "obj-secret-val",
                    "backup": ["arr-obj-secret-val"]
                },
                "nested": {
                    "api-key": "nested-api-val",
                    "secretKey": "nested-sk-val",
                    "credentials": {
                        "authorization": "Bearer nested-bearer-val",
                        "password": "nested-password-val",
                        "token": 123456
                    },
                    "note": "access_key='single-secret' token=\"double-secret\" mpt://pair/pairSecret99"
                },
                "history": [
                    "cookie=arr-cookie-val",
                    {
                        "refresh_token": "arr-refresh-val",
                        "detail": "{\"secret\":\"escaped-json-secret\"}",
                        "raw": r#"\"api_key\":\"double-escaped-secret\""#
                    }
                ],
                "modules": [
                    {
                        "id": "paste-image",
                        "title": "粘贴图片",
                        "state": "running",
                        "summary": "failed with access_key=diag-secret"
                    }
                ]
            }
        });

        let secrets = [
            "diag-secret",
            "top-secret-val",
            "key-embedded-secret",
            "obj-secret-val",
            "arr-obj-secret-val",
            "nested-api-val",
            "nested-sk-val",
            "nested-bearer-val",
            "nested-password-val",
            "123456",
            "single-secret",
            "double-secret",
            "pairSecret99",
            "arr-cookie-val",
            "arr-refresh-val",
            "escaped-json-secret",
            "double-escaped-secret",
        ];

        assert!(format_raw_diagnostics_json(None).is_empty());
        assert!(format_raw_diagnostics_json(Some(&Value::Null)).is_empty());

        let formatted = format_raw_diagnostics_json(snapshot.get("diagnostics"));
        let parsed: Value =
            serde_json::from_str(&formatted).expect("redacted diagnostics JSON must be valid");
        assert_eq!(parsed["version"], "2.0.0");
        assert_eq!(parsed["tokenCount"], 7);
        assert_eq!(parsed["emptyToken"], "");
        assert_eq!(parsed["use_token"], true);
        assert_eq!(parsed["access_key"], "****");
        assert_eq!(parsed["access_key=****"], "ok");
        assert_eq!(parsed["secret"]["primary"], "****");
        assert_eq!(parsed["secret"]["backup"][0], "****");
        assert_eq!(parsed["nested"]["api-key"], "****");
        assert_eq!(parsed["nested"]["secretKey"], "****");
        assert_eq!(parsed["nested"]["credentials"]["authorization"], "****");
        assert_eq!(parsed["nested"]["credentials"]["password"], "****");
        assert_eq!(parsed["nested"]["credentials"]["token"], "****");
        assert_eq!(
            parsed["nested"]["note"],
            "access_key='****' token=\"****\" mpt://connection/****"
        );
        assert_eq!(parsed["history"][0], "cookie=****");
        assert_eq!(parsed["history"][1]["refresh_token"], "****");
        assert_eq!(parsed["history"][1]["detail"], "{\"secret\":\"****\"}");
        assert_eq!(parsed["history"][1]["raw"], r#"\"api_key\":\"****\""#);
        assert_eq!(
            parsed["modules"][0]["summary"],
            "failed with access_key=****"
        );
        for secret in secrets {
            assert!(
                !formatted.contains(secret),
                "formatted JSON leaked secret: {secret}"
            );
        }

        let mut target = Offscreen::new(1120.0, 720.0, 1.0).expect("offscreen target");
        let mut ctx = Context::new(dark_slate_theme());
        let mut app = DiagHarness {
            state: DiagnosticsState::default(),
            snapshot,
        };
        ctx.frame(&mut target, &mut app);

        let header_copy = click_button(&mut ctx, &mut target, &mut app, "复制诊断 JSON")
            .clipboard
            .expect("header copy should populate clipboard");
        assert_eq!(header_copy, formatted);
        for secret in secrets {
            assert!(
                !header_copy.contains(secret),
                "header copy leaked secret: {secret}"
            );
        }

        click_button(&mut ctx, &mut target, &mut app, "查看 JSON");
        let tree = ctx.accessibility();
        let saw_redacted_preview = tree.nodes.iter().any(|(_, node)| {
            node.label()
                .is_some_and(|s| s.contains("\"version\": \"2.0.0\""))
                || node
                    .value()
                    .is_some_and(|s| s.contains("\"version\": \"2.0.0\""))
        });
        assert!(saw_redacted_preview, "raw JSON preview should be rendered");
        for (_, node) in tree.nodes.iter() {
            for text in [node.label(), node.value()].into_iter().flatten() {
                for secret in secrets {
                    assert!(
                        !text.contains(secret),
                        "accessibility tree leaked secret: {secret}"
                    );
                }
            }
        }

        let preview_copy = click_button(&mut ctx, &mut target, &mut app, "复制 JSON")
            .clipboard
            .expect("preview copy should populate clipboard");
        assert_eq!(preview_copy, formatted);
        for secret in secrets {
            assert!(
                !preview_copy.contains(secret),
                "preview copy leaked secret: {secret}"
            );
        }
    }

    #[test]
    fn diagnostic_key_collision_does_not_leak() {
        let diagnostics = json!({
            "access_key=****": "collided-public",
            "access_key=key-embedded-secret": "collided-secret",
            "token=first-inline-token": "first-token-val",
            "token=second-inline-token": "second-token-val",
            "access_key=inline-a;password": "trailing-val-a",
            "access_key=inline-b;password": "trailing-val-b",
            "mpt://pair/pair-coll-a": "pair-val-a",
            "mpt://cloud/cloud-coll-b": "cloud-val-b",
            "access_key=single-inline;secret": "single-trailing-val",
            "api_key=****": {
                "status": "ok",
                "password": "sub-password",
                "note": "cookie=sub-cookie"
            },
            "secret": {
                "access_key=nested-key-secret": "under-secret-val"
            },
            "prefix=secret": "prefix-secret-val",
            "uri_collision": {
                "mpt://connection/****": "safe-looking",
                "mpt://pair/uri-token": "uri-secret-val"
            }
        });

        let formatted = format_raw_diagnostics_json(Some(&diagnostics));
        let parsed: Value =
            serde_json::from_str(&formatted).expect("redacted diagnostics JSON must be valid");

        assert_eq!(parsed["access_key=****"], "****");
        assert_eq!(parsed["token=****"], "****");
        assert_eq!(parsed["access_key=****;password"], "****");
        assert_eq!(parsed["mpt://connection/****"], "****");
        assert_eq!(parsed["access_key=****;secret"], "****");
        assert_eq!(parsed["api_key=****"]["status"], "ok");
        assert_eq!(parsed["api_key=****"]["password"], "****");
        assert_eq!(parsed["api_key=****"]["note"], "cookie=****");
        assert_eq!(parsed["secret"]["access_key=****"], "****");
        assert_eq!(parsed["prefix=secret"], "****");
        assert_eq!(parsed["uri_collision"]["mpt://connection/****"], "****");

        let forbidden = [
            "collided-public",
            "key-embedded-secret",
            "collided-secret",
            "first-inline-token",
            "first-token-val",
            "second-inline-token",
            "second-token-val",
            "inline-a",
            "trailing-val-a",
            "inline-b",
            "trailing-val-b",
            "pair-coll-a",
            "pair-val-a",
            "cloud-coll-b",
            "cloud-val-b",
            "single-inline",
            "single-trailing-val",
            "sub-password",
            "sub-cookie",
            "nested-key-secret",
            "under-secret-val",
            "prefix-secret-val",
            "safe-looking",
            "uri-token",
            "uri-secret-val",
        ];
        for secret in forbidden {
            assert!(
                !formatted.contains(secret),
                "formatted JSON leaked colliding or nested secret: {secret}"
            );
        }
    }
}
