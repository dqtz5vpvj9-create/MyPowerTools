//! Keyboard-first command palette overlay, parameter editor, navigation, and safe dry-run/confirm.

use std::cmp::Reverse;

use cpui::{IconName, Key, Response, Shortcut, Style, Ui};
use serde_json::{Value, json};

use crate::model::{
    CommandSpec, ParamDrafts, ShortcutSpec, SnapshotData, ToolSpec, palette_search_shortcuts,
    shortcut_hint_map,
};
use crate::search;
use crate::theme::{hover_row_bg, inset_bg, selected_row_bg, selected_row_border};

const RESULT_ROW_HEIGHT: f32 = 50.0;
const PAGE_JUMP_ROWS: usize = 5;
const MAX_RECENT_ITEMS: usize = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PaletteFilter {
    #[default]
    All,
    Tools,
    Commands,
    Shortcuts,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PaletteItemKind {
    Tool,
    Command,
    Shortcut,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PaletteItemKey {
    kind: PaletteItemKind,
    id_lower: String,
}

#[derive(Debug, Clone)]
struct RecentEntry {
    key: PaletteItemKey,
    raw_id: String,
}

#[derive(Debug, Clone)]
enum PaletteItem {
    Tool {
        tool: ToolSpec,
        score: i32,
        recent_rank: Option<usize>,
    },
    Command {
        command: CommandSpec,
        shortcut_hint: String,
        score: i32,
        recent_rank: Option<usize>,
    },
    Shortcut {
        shortcut: ShortcutSpec,
        display: String,
        score: i32,
        recent_rank: Option<usize>,
    },
}

impl PaletteItem {
    fn item_key(&self) -> PaletteItemKey {
        match self {
            Self::Tool { tool, .. } => PaletteItemKey {
                kind: PaletteItemKind::Tool,
                id_lower: tool.id.to_ascii_lowercase(),
            },
            Self::Command { command, .. } => PaletteItemKey {
                kind: PaletteItemKind::Command,
                id_lower: command.id.to_ascii_lowercase(),
            },
            Self::Shortcut { shortcut, .. } => PaletteItemKey {
                kind: PaletteItemKind::Shortcut,
                id_lower: shortcut.id.to_ascii_lowercase(),
            },
        }
    }

    fn id(&self) -> &str {
        match self {
            Self::Tool { tool, .. } => &tool.id,
            Self::Command { command, .. } => &command.id,
            Self::Shortcut { shortcut, .. } => &shortcut.id,
        }
    }

    fn title(&self) -> &str {
        match self {
            Self::Tool { tool, .. } => &tool.title,
            Self::Command { command, .. } => &command.title,
            Self::Shortcut { shortcut, .. } => &shortcut.title,
        }
    }

    fn subtitle(&self) -> &str {
        match self {
            Self::Tool { tool, .. } => &tool.description,
            Self::Command { command, .. } => &command.subtitle,
            Self::Shortcut { shortcut, .. } => {
                if !shortcut.description.is_empty() {
                    &shortcut.description
                } else {
                    &shortcut.owner
                }
            }
        }
    }

    fn score(&self) -> i32 {
        match self {
            Self::Tool { score, .. }
            | Self::Command { score, .. }
            | Self::Shortcut { score, .. } => *score,
        }
    }

    fn recent_rank(&self) -> Option<usize> {
        match self {
            Self::Tool { recent_rank, .. }
            | Self::Command { recent_rank, .. }
            | Self::Shortcut { recent_rank, .. } => *recent_rank,
        }
    }

    fn rank_group(&self) -> u8 {
        match self {
            Self::Tool { tool, .. } if !tool.disabled => 0,
            Self::Command { command, .. } if !command.is_disabled() && command.is_navigation() => 1,
            Self::Command { command, .. } if !command.is_disabled() => 2,
            Self::Shortcut { .. } => 3,
            Self::Tool { .. } => 4,
            Self::Command { .. } => 5,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct PaletteState {
    pub query: String,
    pub filter: PaletteFilter,
    pub selected: usize,
    pub scroll_to_selected: bool,
    pub active_command_id: Option<String>,
    pub drafts: ParamDrafts,
    pub danger_confirmed: bool,
    pub dry_run_checked: bool,
    pub validation_message: String,
    pub last_query: String,
    pub last_filter: PaletteFilter,
    selected_key: Option<PaletteItemKey>,
    selected_raw_id: Option<String>,
    recent: Vec<RecentEntry>,
    refocus_search: bool,
    select_all_search: bool,
    focus_first_detail_field: bool,
    active_raw_signature: Option<String>,
    active_risk_signature: Option<(bool, bool, bool, bool)>,
    list_status: String,
}

impl PaletteState {
    pub fn selected_id(&self) -> Option<&str> {
        self.selected_raw_id.as_deref()
    }

    pub fn recent_ids(&self) -> Vec<String> {
        self.recent.iter().map(|entry| entry.raw_id.clone()).collect()
    }

    pub fn show(&mut self, ui: &mut Ui<'_>, data: &SnapshotData) -> Option<(String, Value)> {
        let mut emitted: Option<(String, Value)> = None;
        let t = ui.theme();
        let composing = !ui.input().preedit.is_empty();

        // Keep detail state consistent if host refreshed the command list.
        let mut rendered_detail = false;
        if let Some(active_id) = self.active_command_id.clone() {
            if let Some(cmd) = data
                .commands
                .iter()
                .find(|c| c.id.eq_ignore_ascii_case(&active_id))
            {
                if !composing && ui.take_key(Key::Escape) {
                    self.close_detail();
                    ui.request_repaint();
                } else {
                    emitted = self.show_detail(ui, data, cmd, composing);
                    rendered_detail = true;
                }
            } else {
                self.close_detail();
                self.list_status = format!("命令“{active_id}”已不在当前列表中。");
            }
        }

        if rendered_detail {
            return emitted;
        }

        let results = build_results(data, &self.query, self.filter, &self.recent);
        self.sync_selection(&results);
        let showing_recent = self.query.trim().is_empty();

        // Search focus shortcuts honor user overrides/disables for `shell.command-palette.open`
        // while keeping `Ctrl/Cmd+F` and `Ctrl/Cmd+L` available inside the overlay.
        if !composing {
            let search_shortcuts = palette_search_shortcuts(data);
            if search_shortcuts.iter().any(|&sc| ui.shortcut_pressed(sc)) {
                self.refocus_search = true;
                self.select_all_search = true;
            }
        }

        // Intercept navigation keys BEFORE the search input so typing + Chinese IME stay focused
        // while arrows, PageUp/PageDown, Enter, and Escape drive the palette cleanly.
        if !composing {
            if ui.take_key(Key::Escape) {
                emitted = Some(("close".to_owned(), json!({})));
            } else if results.is_empty() {
                let _ = ui.take_key(Key::Down);
                let _ = ui.take_key(Key::Up);
                let _ = ui.take_key(Key::PageDown);
                let _ = ui.take_key(Key::PageUp);
                let _ = ui.take_key(Key::Enter);
            } else if ui.take_key(Key::Down) {
                self.set_selected(&results, (self.selected + 1) % results.len());
            } else if ui.take_key(Key::Up) {
                let next = if self.selected == 0 {
                    results.len() - 1
                } else {
                    self.selected - 1
                };
                self.set_selected(&results, next);
            } else if ui.take_key(Key::PageDown) {
                let next = (self.selected + PAGE_JUMP_ROWS).min(results.len() - 1);
                self.set_selected(&results, next);
            } else if ui.take_key(Key::PageUp) {
                let next = self.selected.saturating_sub(PAGE_JUMP_ROWS);
                self.set_selected(&results, next);
            } else if ui.take_key(Key::Enter)
                && let Some(item) = results.get(self.selected)
            {
                let prev_detail = self.active_command_id.is_some();
                emitted = self.activate_item(item);
                if !prev_detail && self.active_command_id.is_some() {
                    ui.request_repaint();
                }
            }
        }

        // Outer overlay canvas framing the centered palette panel cleanly within any viewport.
        // CPUI collapses clipping fit-height columns to 0 unless given an explicit or max height.
        let (panel_w, panel_max_h, safe_h) = panel_bounds(ui);
        let list_h = (safe_h - 210.0)
            .clamp(160.0, 340.0)
            .min((panel_max_h - 140.0).max(160.0));

        ui.column()
            .fill()
            .items_center()
            .pt(18)
            .px(16)
            .pb(16)
            .bg(t.background)
            .children(|ui| {
                ui.column()
                    .w(panel_w)
                    .max_h(panel_max_h)
                    .bg_surface()
                    .border(1, t.border_strong)
                    .rounded_lg()
                    .shadow_lg()
                    .overflow_hidden()
                    .children(|ui| {
                        // Top search chrome.
                        ui.row()
                            .w_fill()
                            .px(12)
                            .py(10)
                            .gap(8)
                            .items_center()
                            .children(|ui| {
                                let search_resp = ui
                                    .text_input(&mut self.query)
                                    .placeholder("搜索工具、命令或快捷键…")
                                    .icon(IconName::Search)
                                    .clearable()
                                    .autofocus()
                                    .w_fill()
                                    .aria_label("搜索工具和命令")
                                    .response();
                                if search_resp.changed() {
                                    self.list_status.clear();
                                }
                                if self.refocus_search {
                                    ui.focus(&search_resp);
                                    self.refocus_search = false;
                                }
                                if self.select_all_search {
                                    ui.select_text(&search_resp, 0..self.query.len());
                                    self.select_all_search = false;
                                }
                                if ui.button("关闭").ghost().small().clicked() {
                                    emitted = Some(("close".to_owned(), json!({})));
                                }
                            });

                        if !data.error.is_empty() {
                            ui.row().w_fill().px(12).pb(8).children(|ui| {
                                ui.alert(&data.error).danger().title("操作失败");
                            });
                        }
                        if !self.list_status.is_empty() {
                            ui.row().w_fill().px(12).pb(8).children(|ui| {
                                ui.alert(&self.list_status).warning();
                            });
                        }

                        // Compact filter bar.
                        ui.row()
                            .w_fill()
                            .px(12)
                            .pb(8)
                            .gap(8)
                            .items_center()
                            .justify_between()
                            .children(|ui| {
                                ui.segmented(&mut self.filter)
                                    .small()
                                    .aria_label("结果筛选")
                                    .children(|g| {
                                        g.item(PaletteFilter::All, "全部");
                                        g.item(PaletteFilter::Tools, "工具");
                                        g.item(PaletteFilter::Commands, "命令");
                                        g.item(PaletteFilter::Shortcuts, "快捷键");
                                    });
                                ui.row().gap(6).items_center().children(|ui| {
                                    if data.busy {
                                        ui.badge("正在执行…").primary();
                                    }
                                    ui.text(format_args!("{} 项", results.len()))
                                        .text_sm()
                                        .muted();
                                });
                            });

                        ui.separator();

                        // Virtualized results body.
                        if results.is_empty() {
                            let (empty_title, empty_desc) = if data.tools.is_empty()
                                && data.commands.is_empty()
                                && data.shortcuts.is_empty()
                            {
                                ("暂无可用工具或命令", "当前快照尚未提供任何工具或命令项。")
                            } else {
                                ("未找到匹配项", "请尝试工具名称、命令 ID、模块或中文关键词。")
                            };
                            ui.column().w_fill().h(180).children(|ui| {
                                ui.empty(empty_title)
                                    .icon(IconName::Search)
                                    .description(empty_desc);
                            });
                        } else {
                            let list_resp = ui
                                .list(results.len())
                                .row_height(RESULT_ROW_HEIGHT)
                                .h(list_h)
                                .show(|ui, idx| {
                                    let item = &results[idx];
                                    let is_selected = idx == self.selected;
                                    let bg = if is_selected {
                                        selected_row_bg(&t)
                                    } else {
                                        t.surface
                                    };
                                    let border = if is_selected {
                                        selected_row_border(&t)
                                    } else {
                                        t.surface
                                    };
                                    let hover_bg = if is_selected {
                                        selected_row_bg(&t)
                                    } else {
                                        hover_row_bg(&t)
                                    };

                                    let row_style = Style::row()
                                        .w_fill()
                                        .h(RESULT_ROW_HEIGHT - 4.0)
                                        .mx(6)
                                        .my(2)
                                        .px(10)
                                        .gap(10)
                                        .items_center()
                                        .bg(bg)
                                        .border(1, border)
                                        .rounded(t.radius);

                                    let (_, resp) = ui
                                        .container(row_style)
                                        .hover(|s| s.bg(hover_bg))
                                        .children_with_response(|ui| {
                                            render_palette_row(
                                                ui,
                                                item,
                                                is_selected,
                                                showing_recent,
                                            );
                                        });

                                    if resp.clicked() {
                                        self.set_selected(&results, idx);
                                        if let Some(action) = self.activate_item(item) {
                                            emitted = Some(action);
                                        }
                                    }
                                });

                            if self.scroll_to_selected {
                                ui.scroll_to_row(&list_resp, self.selected);
                                self.scroll_to_selected = false;
                            }
                        }

                        ui.separator();

                        // Restrained keyboard hint footer.
                        ui.row()
                            .w_fill()
                            .px(12)
                            .py(7)
                            .justify_between()
                            .items_center()
                            .bg(inset_bg(&t))
                            .children(|ui| {
                                ui.row().gap(10).items_center().children(|ui| {
                                    ui.row().gap(4).items_center().children(|ui| {
                                        ui.kbd("↑↓");
                                        ui.text("选择").text_sm().muted();
                                    });
                                    ui.row().gap(4).items_center().children(|ui| {
                                        ui.kbd("Enter");
                                        ui.text("打开 / 配置参数").text_sm().muted();
                                    });
                                    ui.row().gap(4).items_center().children(|ui| {
                                        ui.kbd("Esc");
                                        ui.text("关闭").text_sm().muted();
                                    });
                                });
                                if composing {
                                    ui.text("IME 组合输入中，已暂停导航按键")
                                        .text_sm()
                                        .muted();
                                } else if !self.query.is_empty() {
                                    ui.text("IME 组合输入期间暂停导航按键")
                                        .text_sm()
                                        .muted();
                                }
                            });
                    });
            });

        emitted
    }

    fn sync_selection(&mut self, results: &[PaletteItem]) {
        if self.query != self.last_query || self.filter != self.last_filter {
            self.selected = 0;
            self.selected_key = results.first().map(PaletteItem::item_key);
            self.selected_raw_id = results.first().map(|item| item.id().to_owned());
            self.scroll_to_selected = true;
            self.last_query = self.query.clone();
            self.last_filter = self.filter;
            return;
        }

        if results.is_empty() {
            self.selected = 0;
            self.selected_key = None;
            self.selected_raw_id = None;
            return;
        }

        if let Some(ref key) = self.selected_key
            && let Some(pos) = results.iter().position(|item| &item.item_key() == key)
        {
            if self.selected != pos {
                self.selected = pos;
                self.scroll_to_selected = true;
            }
            self.selected_raw_id = Some(results[pos].id().to_owned());
            return;
        }

        let clamped = self.selected.min(results.len() - 1);
        self.selected = clamped;
        self.selected_key = Some(results[clamped].item_key());
        self.selected_raw_id = Some(results[clamped].id().to_owned());
        self.scroll_to_selected = true;
    }

    fn set_selected(&mut self, results: &[PaletteItem], index: usize) {
        self.selected = index;
        self.selected_key = results.get(index).map(PaletteItem::item_key);
        self.selected_raw_id = results.get(index).map(|item| item.id().to_owned());
        self.scroll_to_selected = true;
    }

    fn record_recent(&mut self, key: PaletteItemKey, raw_id: &str) {
        self.recent.retain(|entry| entry.key != key);
        self.recent.insert(
            0,
            RecentEntry {
                key,
                raw_id: raw_id.to_owned(),
            },
        );
        self.recent.truncate(MAX_RECENT_ITEMS);
    }

    fn activate_item(&mut self, item: &PaletteItem) -> Option<(String, Value)> {
        match item {
            PaletteItem::Tool { tool, .. } => {
                if tool.disabled {
                    self.list_status = if tool.disabled_reason.is_empty() {
                        format!("工具“{}”当前已禁用，无法打开。", tool.title)
                    } else {
                        format!("工具“{}”当前已禁用：{}。", tool.title, tool.disabled_reason)
                    };
                    return None;
                }
                self.list_status.clear();
                self.record_recent(item.item_key(), &tool.id);
                Some((
                    "navigate".to_owned(),
                    json!({
                        "id": tool.id,
                        "route": tool.route,
                    }),
                ))
            }
            PaletteItem::Command { command, .. } => {
                self.list_status.clear();
                if !command.is_disabled()
                    && command.is_navigation()
                    && command.parameters.is_empty()
                    && !command.requires_confirmation()
                    && !command.requires_dry_run()
                {
                    self.record_recent(item.item_key(), &command.id);
                    return Some((
                        "navigate".to_owned(),
                        json!({
                            "id": command.target_tool_id(),
                            "route": command.route,
                        }),
                    ));
                }
                self.open_detail(command);
                None
            }
            PaletteItem::Shortcut { shortcut, .. } => {
                self.list_status.clear();
                self.record_recent(item.item_key(), &shortcut.id);
                Some((
                    "navigate".to_owned(),
                    json!({
                        "id": "shortcuts",
                        "route": "shortcuts",
                    }),
                ))
            }
        }
    }

    pub fn open_detail(&mut self, command: &CommandSpec) {
        self.active_command_id = Some(command.id.clone());
        self.drafts = ParamDrafts::from_params(&command.parameters);
        self.danger_confirmed = false;
        self.dry_run_checked = false;
        self.validation_message.clear();
        self.focus_first_detail_field = true;
        self.active_raw_signature = Some(self.drafts.build_raw_signature(&command.parameters));
        self.active_risk_signature = Some((
            command.is_disabled(),
            command.danger,
            command.requires_elevation,
            command.requires_dry_run(),
        ));
    }

    pub fn close_detail(&mut self) {
        self.active_command_id = None;
        self.drafts = ParamDrafts::default();
        self.danger_confirmed = false;
        self.dry_run_checked = false;
        self.validation_message.clear();
        self.focus_first_detail_field = false;
        self.active_raw_signature = None;
        self.active_risk_signature = None;
        self.refocus_search = true;
    }

    fn show_detail(
        &mut self,
        ui: &mut Ui<'_>,
        data: &SnapshotData,
        cmd: &CommandSpec,
        composing: bool,
    ) -> Option<(String, Value)> {
        let mut emitted: Option<(String, Value)> = None;
        let t = ui.theme();
        let (panel_w, panel_max_h, safe_h) = panel_bounds(ui);
        let body_max_h = (safe_h - 190.0)
            .clamp(160.0, 420.0)
            .min((panel_max_h - 120.0).max(160.0));

        // Keep parameter drafts synchronized if the host reloaded this command's schema.
        self.drafts.sync_with_params(&cmd.parameters);
        let current_risk_sig = (
            cmd.is_disabled(),
            cmd.danger,
            cmd.requires_elevation,
            cmd.requires_dry_run(),
        );
        if self.active_risk_signature != Some(current_risk_sig) {
            if self.danger_confirmed || self.dry_run_checked {
                self.danger_confirmed = false;
                self.dry_run_checked = false;
                self.validation_message =
                    "命令风险或可用状态已变更，请重新核对并确认。".to_owned();
            }
            self.active_risk_signature = Some(current_risk_sig);
        }

        let needs_confirm = cmd.requires_confirmation();
        let needs_dry_run = cmd.requires_dry_run();
        let disabled = cmd.is_disabled();
        let mut back_requested = false;
        let mut first_focus_resp: Option<Response> = None;

        ui.column()
            .fill()
            .items_center()
            .pt(18)
            .px(16)
            .pb(16)
            .bg(t.background)
            .children(|ui| {
                ui.column()
                    .w(panel_w)
                    .max_h(panel_max_h)
                    .bg_surface()
                    .border(1, t.border_strong)
                    .rounded_lg()
                    .shadow_lg()
                    .overflow_hidden()
                    .children(|ui| {
                        // Header.
                        ui.row()
                            .w_fill()
                            .px(12)
                            .py(10)
                            .gap(8)
                            .items_center()
                            .children(|ui| {
                                if ui
                                    .button("返回")
                                    .ghost()
                                    .small()
                                    .aria_label("返回搜索结果")
                                    .clicked()
                                {
                                    back_requested = true;
                                }
                                ui.column().fill().gap(2).children(|ui| {
                                    ui.text(&cmd.title).font_semibold().truncate();
                                    if !cmd.subtitle.is_empty() {
                                        ui.text(&cmd.subtitle).text_sm().muted().truncate();
                                    }
                                });
                                ui.row().gap(6).items_center().children(|ui| {
                                    if disabled {
                                        ui.badge("已禁用");
                                    }
                                    if cmd.requires_elevation {
                                        ui.badge("需要提权").warning().icon(IconName::Lock);
                                    }
                                    if cmd.danger {
                                        ui.badge("高危").danger().icon(IconName::Warning);
                                    }
                                    if needs_dry_run {
                                        ui.badge("预演确认").primary();
                                    }
                                    if data.busy {
                                        ui.badge("正在执行…").primary();
                                    }
                                });
                            });

                        ui.separator();

                        ui.scroll()
                            .w_fill()
                            .max_h(body_max_h)
                            .p(12)
                            .gap(10)
                            .children(|ui| {
                                if !data.error.is_empty() {
                                    ui.alert(&data.error).danger().title("执行失败");
                                }
                                if disabled {
                                    let reason = if cmd.disabled_reason.is_empty() {
                                        "此命令当前已禁用，无法执行。"
                                    } else {
                                        &cmd.disabled_reason
                                    };
                                    ui.alert(reason).warning().title("命令已禁用");
                                }

                                // Command metadata row.
                                ui.row().w_fill().gap(10).flex_wrap().children(|ui| {
                                    ui.text(format_args!("命令 ID：{}", cmd.id))
                                        .text_sm()
                                        .mono()
                                        .muted();
                                    if !cmd.module.is_empty() {
                                        ui.text(format_args!("模块：{}", cmd.module))
                                            .text_sm()
                                            .muted();
                                    }
                                    if !cmd.execution.is_empty() {
                                        ui.text(format_args!("模式：{}", cmd.execution))
                                            .text_sm()
                                            .muted();
                                    }
                                });

                                // Parameter form.
                                if !cmd.parameters.is_empty() {
                                    ui.column()
                                        .w_fill()
                                        .p(10)
                                        .gap(8)
                                        .bg(inset_bg(&t))
                                        .border(1, t.border)
                                        .rounded(t.radius)
                                        .disabled(data.busy || disabled)
                                        .children(|ui| {
                                            ui.text("参数配置").font_semibold();
                                            for param in &cmd.parameters {
                                                let err = self.drafts.validate_param(param);
                                                ui.key(&param.id, |ui| {
                                                    if param.is_boolean() {
                                                        let val = self
                                                            .drafts
                                                            .bools
                                                            .entry(param.id.clone())
                                                            .or_insert(param.default_bool);
                                                        ui.checkbox(val, &param.label);
                                                    } else {
                                                        let type_hint = if param.is_integer() {
                                                            "整数"
                                                        } else if param.is_number() {
                                                            "数值"
                                                        } else if param.is_password() {
                                                            "敏感输入（预览已隐藏）"
                                                        } else {
                                                            "文本"
                                                        };
                                                        let val = self
                                                            .drafts
                                                            .text
                                                            .entry(param.id.clone())
                                                            .or_insert_with(|| {
                                                                param.default_value.clone()
                                                            });
                                                        ui.field(&param.label)
                                                            .description(type_hint)
                                                            .when(param.required, |f| f.required())
                                                            .when_some(err, |f, msg| f.error(msg))
                                                            .children(|ui| {
                                                                let mut input =
                                                                    ui.text_input(val).w_fill();
                                                                if param.is_integer()
                                                                    || param.is_number()
                                                                {
                                                                    input = input.mono();
                                                                }
                                                                if param.is_password() {
                                                                    input = input
                                                                        .password()
                                                                        .revealable();
                                                                }
                                                                let resp = input.response();
                                                                if first_focus_resp.is_none() {
                                                                    first_focus_resp = Some(resp);
                                                                }
                                                            });
                                                    }
                                                });
                                            }
                                        });
                                }

                                // Invalidate prior dry-run/danger confirmations whenever any
                                // parameter value (including passwords) changes.
                                let raw_sig = self.drafts.build_raw_signature(&cmd.parameters);
                                if self.active_raw_signature.as_deref() != Some(&raw_sig) {
                                    if self.danger_confirmed || self.dry_run_checked {
                                        self.danger_confirmed = false;
                                        self.dry_run_checked = false;
                                        self.validation_message =
                                            "参数已变更，请重新核对预演预览并确认。".to_owned();
                                        ui.request_repaint();
                                    }
                                    self.active_raw_signature = Some(raw_sig);
                                }

                                let validation_errors = self.drafts.validate_all(&cmd.parameters);
                                let has_errors = !validation_errors.is_empty();
                                let preview_args =
                                    self.drafts.build_redacted_preview(&cmd.parameters);
                                let preview_json = serde_json::to_string_pretty(&preview_args)
                                    .unwrap_or_else(|_| "{}".to_owned());

                                // Safe dry-run preview.
                                ui.column()
                                    .w_fill()
                                    .p(10)
                                    .gap(6)
                                    .bg(inset_bg(&t))
                                    .border(1, t.border)
                                    .rounded(t.radius)
                                    .children(|ui| {
                                        ui.row()
                                            .w_fill()
                                            .justify_between()
                                            .items_center()
                                            .children(|ui| {
                                                ui.text("执行预览（安全预演）")
                                                    .text_sm()
                                                    .font_semibold();
                                                if ui
                                                    .button("校验参数")
                                                    .outline()
                                                    .small()
                                                    .disabled(data.busy || disabled)
                                                    .clicked()
                                                {
                                                    if has_errors {
                                                        self.dry_run_checked = false;
                                                        self.validation_message =
                                                            "请先修正上述无效参数后再执行。"
                                                                .to_owned();
                                                    } else {
                                                        self.dry_run_checked = true;
                                                        self.validation_message =
                                                            "参数预演校验通过，可以确认执行。"
                                                                .to_owned();
                                                    }
                                                }
                                            });
                                        ui.text(format_args!("目标命令：{}", cmd.id))
                                            .text_sm()
                                            .mono()
                                            .muted();
                                        ui.text(&preview_json).text_sm().mono().selectable();
                                    });

                                if needs_dry_run {
                                    let resp = ui
                                        .checkbox(
                                            &mut self.dry_run_checked,
                                            "我已核对上方预演参数预览",
                                        )
                                        .disabled(data.busy || disabled || has_errors)
                                        .response();
                                    if first_focus_resp.is_none() {
                                        first_focus_resp = Some(resp);
                                    }
                                }

                                if needs_confirm {
                                    let warning_text = if !cmd.danger_reason.is_empty() {
                                        format!(
                                            "命令 {} 需要确认（{}）。",
                                            cmd.id, cmd.danger_reason
                                        )
                                    } else if cmd.requires_elevation {
                                        format!(
                                            "命令 {} 需要管理员提权并经过 Broker 确认，请仔细核对参数。",
                                            cmd.id
                                        )
                                    } else {
                                        format!(
                                            "命令 {} 属于高危或受控操作，执行前需要显式确认。",
                                            cmd.id
                                        )
                                    };
                                    ui.alert(&warning_text)
                                        .warning()
                                        .title("需要显式确认");
                                    let resp = ui
                                        .checkbox(
                                            &mut self.danger_confirmed,
                                            "我已知晓风险并确认执行此命令",
                                        )
                                        .disabled(data.busy || disabled)
                                        .response();
                                    if first_focus_resp.is_none() {
                                        first_focus_resp = Some(resp);
                                    }
                                }

                                if !self.validation_message.is_empty() {
                                    let color = if has_errors
                                        || (!self.dry_run_checked && needs_dry_run)
                                        || (!self.danger_confirmed && needs_confirm)
                                    {
                                        t.danger
                                    } else {
                                        t.success
                                    };
                                    ui.text(&self.validation_message)
                                        .text_sm()
                                        .text_color(color);
                                }
                            });

                        let validation_errors = self.drafts.validate_all(&cmd.parameters);
                        let has_errors = !validation_errors.is_empty();
                        let can_execute = !data.busy
                            && !disabled
                            && !has_errors
                            && (!needs_confirm || self.danger_confirmed)
                            && (!needs_dry_run || self.dry_run_checked);

                        ui.separator();

                        // Action footer.
                        ui.row()
                            .w_fill()
                            .px(12)
                            .py(8)
                            .justify_between()
                            .items_center()
                            .bg(inset_bg(&t))
                            .children(|ui| {
                                ui.text("Esc 返回列表").text_sm().muted();
                                ui.row().gap(8).items_center().children(|ui| {
                                    if ui
                                        .button("取消")
                                        .outline()
                                        .disabled(data.busy)
                                        .clicked()
                                    {
                                        back_requested = true;
                                    }
                                    let exec_label = if disabled {
                                        "已禁用"
                                    } else if cmd.is_navigation() {
                                        "打开"
                                    } else if data.busy {
                                        "执行中…"
                                    } else {
                                        "确认执行"
                                    };
                                    let btn = ui
                                        .button(exec_label)
                                        .icon(IconName::Play)
                                        .disabled(!can_execute);
                                    let btn = if cmd.danger {
                                        btn.danger()
                                    } else {
                                        btn.primary()
                                    };
                                    let btn_resp = btn.response();
                                    if first_focus_resp.is_none() {
                                        first_focus_resp = Some(btn_resp);
                                    }
                                    let shortcut_submit = !composing
                                        && can_execute
                                        && ui.shortcut_pressed(Shortcut::command(Key::Enter));
                                    if btn_resp.clicked() || shortcut_submit {
                                        match self.drafts.build_args(&cmd.parameters) {
                                            Ok(args) => {
                                                self.validation_message.clear();
                                                self.record_recent(
                                                    PaletteItemKey {
                                                        kind: PaletteItemKind::Command,
                                                        id_lower: cmd.id.to_ascii_lowercase(),
                                                    },
                                                    &cmd.id,
                                                );
                                                emitted = Some((cmd.id.clone(), args));
                                            }
                                            Err(_) => {
                                                self.validation_message =
                                                    "参数校验未通过，请检查标记为错误的字段。"
                                                        .to_owned();
                                            }
                                        }
                                    }
                                });
                            });
                    });
            });

        if self.focus_first_detail_field {
            if !data.busy
                && !disabled
                && let Some(target) = first_focus_resp
            {
                ui.focus(&target);
            }
            self.focus_first_detail_field = false;
        }

        if back_requested {
            self.close_detail();
            ui.request_repaint();
            return None;
        }
        emitted
    }
}

fn panel_bounds(ui: &mut Ui<'_>) -> (f32, f32, f32) {
    let (win_w, win_h) = ui.window_size();
    let avail_w = ui.available_width();
    let content_w = if avail_w.is_finite() && avail_w > 0.0 {
        avail_w
    } else if win_w.is_finite() && win_w > 0.0 {
        win_w
    } else {
        960.0
    };
    let safe_h = if win_h.is_finite() && win_h > 0.0 {
        win_h
    } else {
        640.0
    };
    let panel_w = (content_w - 32.0).clamp(240.0, 680.0);
    let panel_max_h = (safe_h - 34.0).max(240.0);
    (panel_w, panel_max_h, safe_h)
}

fn render_palette_row(ui: &mut Ui<'_>, item: &PaletteItem, is_selected: bool, showing_recent: bool) {
    let t = ui.theme();
    let is_disabled = match item {
        PaletteItem::Tool { tool, .. } => tool.disabled,
        PaletteItem::Command { command, .. } => command.is_disabled(),
        PaletteItem::Shortcut { .. } => false,
    };
    let icon = match item {
        PaletteItem::Tool { .. } => IconName::File,
        PaletteItem::Command { command, .. } if command.is_disabled() => IconName::Lock,
        PaletteItem::Command { command, .. } if command.is_navigation() => IconName::ChevronRight,
        PaletteItem::Command { command, .. } if command.danger => IconName::Warning,
        PaletteItem::Command { command, .. } if command.requires_elevation => IconName::Lock,
        PaletteItem::Command { command, .. }
            if command.id.eq_ignore_ascii_case("shell.shortcuts.open") =>
        {
            IconName::Settings
        }
        PaletteItem::Command { .. } => IconName::Play,
        PaletteItem::Shortcut { .. } => IconName::Settings,
    };

    ui.row()
        .size(28, 28)
        .center()
        .rounded(t.radius_sm)
        .bg(if is_selected { t.surface } else { t.muted })
        .children(|ui| {
            ui.icon(icon).size(15).text_color(if is_disabled {
                t.muted_foreground
            } else if is_selected {
                t.accent
            } else {
                t.muted_foreground
            });
        });

    ui.column().fill().gap(1).children(|ui| {
        let mut title = ui.text(item.title()).font_semibold().truncate();
        if is_disabled {
            title = title.muted();
        }
        drop(title);
        if !item.subtitle().is_empty() {
            ui.text(item.subtitle()).text_sm().muted().truncate();
        }
    });

    ui.row().gap(6).items_center().children(|ui| {
        if showing_recent && item.recent_rank().is_some() {
            ui.badge("最近");
        }
        match item {
            PaletteItem::Tool { tool, .. } => {
                if tool.disabled {
                    ui.badge("已禁用");
                } else {
                    ui.badge("工具");
                }
            }
            PaletteItem::Command {
                command,
                shortcut_hint,
                ..
            } => {
                if !shortcut_hint.is_empty() {
                    ui.kbd(shortcut_hint);
                }
                if command.is_disabled() {
                    ui.badge("已禁用");
                } else if command.danger {
                    ui.badge("高危").danger();
                } else if command.requires_elevation {
                    ui.badge("提权").warning();
                } else if command.requires_dry_run() {
                    ui.badge("预演").primary();
                } else if !command.parameters.is_empty() {
                    ui.badge(format_args!("{} 参数", command.parameters.len()));
                } else if command.is_navigation() {
                    ui.badge("打开").primary();
                }
            }
            PaletteItem::Shortcut { display, .. } => {
                if display != "未绑定" {
                    ui.kbd(display);
                }
                ui.badge("快捷键");
            }
        }
    });
}

fn build_results(
    data: &SnapshotData,
    query: &str,
    filter: PaletteFilter,
    recent: &[RecentEntry],
) -> Vec<PaletteItem> {
    let hints = shortcut_hint_map(data);
    let trimmed_query = query.trim();
    let empty_query = trimmed_query.is_empty();
    let mut items = Vec::with_capacity(data.tools.len() + data.commands.len());

    let recent_rank_for = |kind: PaletteItemKind, id: &str, cmd_id: Option<&str>| -> Option<usize> {
        let id_lower = id.to_ascii_lowercase();
        if let Some(pos) = recent
            .iter()
            .position(|entry| entry.key.kind == kind && entry.key.id_lower == id_lower)
        {
            return Some(pos);
        }
        let host_pos = data.recent.iter().position(|r| {
            r.eq_ignore_ascii_case(id)
                || cmd_id.is_some_and(|cid| r.eq_ignore_ascii_case(cid))
        });
        host_pos.map(|pos| recent.len() + pos)
    };

    if matches!(filter, PaletteFilter::All | PaletteFilter::Tools) {
        for tool in &data.tools {
            if let Some(score) =
                search::score(query, &tool.title, &tool.id, &[&tool.description, "工具 tool"])
            {
                items.push(PaletteItem::Tool {
                    recent_rank: recent_rank_for(PaletteItemKind::Tool, &tool.id, None),
                    tool: tool.clone(),
                    score,
                });
            }
        }
    }

    if matches!(
        filter,
        PaletteFilter::All | PaletteFilter::Commands | PaletteFilter::Shortcuts
    ) {
        for cmd in &data.commands {
            let hint = hints
                .get(&cmd.id.to_ascii_lowercase())
                .cloned()
                .unwrap_or_default();
            if filter == PaletteFilter::Shortcuts
                && hint.is_empty()
                && !cmd.id.to_ascii_lowercase().contains("shortcut")
            {
                continue;
            }
            let alias = if cmd.id.eq_ignore_ascii_case("shell.shortcuts.open") {
                "keyboard shortcuts 键盘 快捷键"
            } else {
                ""
            };
            let meta = [
                cmd.subtitle.as_str(),
                cmd.module.as_str(),
                cmd.kind.as_str(),
                cmd.execution.as_str(),
                hint.as_str(),
                alias,
            ];
            if let Some(score) = search::score(query, &cmd.title, &cmd.id, &meta) {
                items.push(PaletteItem::Command {
                    recent_rank: recent_rank_for(PaletteItemKind::Command, &cmd.id, None),
                    command: cmd.clone(),
                    shortcut_hint: hint,
                    score,
                });
            }
        }
    }

    // Surface unmatched shortcuts under the Shortcuts filter (and during non-empty All searches)
    // so users can jump straight to the shortcut center to inspect or rebind them.
    if filter == PaletteFilter::Shortcuts || (filter == PaletteFilter::All && !empty_query) {
        for shortcut in &data.shortcuts {
            let already_command = data.commands.iter().any(|c| {
                c.id.eq_ignore_ascii_case(&shortcut.id)
                    || c.id.eq_ignore_ascii_case(&shortcut.command_id)
            });
            if already_command {
                continue;
            }
            let display = shortcut.display_bindings(&data.platform);
            let scope_lbl = shortcut.scope_label();
            let meta = [
                shortcut.owner.as_str(),
                shortcut.tool_id.as_str(),
                shortcut.context.as_str(),
                shortcut.command_id.as_str(),
                display.as_str(),
                scope_lbl.as_str(),
                "快捷键 shortcut",
            ];
            if let Some(score) = search::score(query, &shortcut.title, &shortcut.id, &meta) {
                items.push(PaletteItem::Shortcut {
                    recent_rank: recent_rank_for(
                        PaletteItemKind::Shortcut,
                        &shortcut.id,
                        Some(&shortcut.command_id),
                    ),
                    shortcut: shortcut.clone(),
                    display,
                    score,
                });
            }
        }
    }

    if empty_query {
        items.sort_by_key(|item| {
            (
                item.recent_rank().is_none(),
                item.recent_rank().unwrap_or(usize::MAX),
                item.rank_group(),
                item.title().to_ascii_lowercase(),
                item.id().to_ascii_lowercase(),
            )
        });
    } else {
        items.sort_by_key(|item| {
            (
                Reverse(item.score()),
                item.recent_rank().is_none(),
                item.recent_rank().unwrap_or(usize::MAX),
                item.rank_group(),
                item.title().to_ascii_lowercase(),
                item.id().to_ascii_lowercase(),
            )
        });
    }

    items
}
