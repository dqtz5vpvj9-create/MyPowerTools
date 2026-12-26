//! Shortcut configuration center preserving `hotkeys.json` semantics, conflict detection,
//! per-platform editing, schema-v1 export/import, key recording, and Chinese IME safety.

use std::collections::BTreeMap;

use cpui::{IconName, Key, Shortcut, Style, Ui};
use serde_json::{Value, json};

use crate::gesture::{
    display_gesture, export_overrides_json, from_cpui_key, from_cpui_shortcut,
    normalize_gesture, parse_binding_lines, parse_import_edits, platform_label,
    replace_platform_bindings,
};
use crate::model::{
    ShortcutRow, ShortcutSpec, SnapshotData, build_shortcut_rows, plain_reason_text,
    preview_conflict_resolution,
};
use crate::search;
use crate::theme::{hover_row_bg, inset_bg, selected_row_bg, selected_row_border};

const SHORTCUT_ROW_HEIGHT: f32 = 62.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ShortcutFilter {
    #[default]
    All,
    Modified,
    Conflicts,
    System,
    Unbound,
}

#[derive(Debug, Clone)]
struct PendingApply {
    expected_rev: u64,
    affected_ids: Vec<String>,
    error_before: String,
    saw_busy: bool,
    previous_undo: Option<Vec<Value>>,
    next_undo: Option<Vec<Value>>,
    was_undo: bool,
}

#[derive(Debug, Clone, Default)]
pub struct ShortcutsState {
    pub query: String,
    pub owner_filter: String,
    pub filter: ShortcutFilter,
    pub selected_id: Option<String>,
    pub editor_platform: String,
    pub platform_initialized: bool,
    pub drafts: BTreeMap<(String, String), String>,
    pub recording: bool,
    pub just_armed_recording: bool,
    pub status: String,
    pub show_transfer: bool,
    pub import_text: String,
    pub transfer_message: String,
    pub transfer_is_error: bool,
    pub last_undo_edits: Option<Vec<Value>>,
    pending_apply: Option<PendingApply>,
    refocus_search: bool,
    select_all_search: bool,
}

impl ShortcutsState {
    pub fn cancel_recording(&mut self) {
        self.recording = false;
        self.just_armed_recording = false;
    }

    pub fn show(&mut self, ui: &mut Ui<'_>, data: &SnapshotData) -> Option<(String, Value)> {
        let mut emitted: Option<(String, Value)> = None;
        let t = ui.theme();
        let composing = !ui.input().preedit.is_empty();

        if !self.platform_initialized {
            self.editor_platform = data.platform.clone();
            self.platform_initialized = true;
        }

        // Reconcile pending save/apply result against revision and host error without losing drafts
        // or valid undo payloads.
        self.reconcile_pending_apply(data);

        let rows = build_shortcut_rows(data);

        // Keep selection stable across refreshes.
        if let Some(sel) = &self.selected_id {
            if !rows.iter().any(|r| r.spec.id.eq_ignore_ascii_case(sel)) {
                self.selected_id = rows.first().map(|r| r.spec.id.clone());
                self.cancel_recording();
            }
        } else if let Some(first) = rows.first() {
            self.selected_id = Some(first.spec.id.clone());
        }

        // Snapshot recording state for this frame BEFORE any capture disarms it, so captured
        // keys/shortcuts/text cannot leak into widgets during the capture pass.
        let was_recording = self.recording;
        if was_recording && (rows.is_empty() || self.selected_id.is_none()) {
            self.cancel_recording();
        } else if was_recording {
            if self.just_armed_recording {
                self.just_armed_recording = false;
            } else if !composing && let Some(captured) = capture_gesture(ui) {
                if let Some(id) = self.selected_id.clone()
                    && let Some(row) = rows.iter().find(|r| r.spec.id.eq_ignore_ascii_case(&id))
                {
                    let shown = display_gesture(&captured, &self.editor_platform);
                    let key = draft_key(&row.spec.id, &self.editor_platform);
                    let current = self
                        .drafts
                        .get(&key)
                        .cloned()
                        .unwrap_or_else(|| default_draft_text(&row.spec, &self.editor_platform));
                    let already_present = current.lines().any(|line| {
                        normalize_gesture(line.trim())
                            .is_ok_and(|norm| norm.eq_ignore_ascii_case(&captured))
                    });
                    if already_present {
                        self.status = format!("绑定草稿中已包含：{shown}。");
                    } else {
                        let next = if current.trim().is_empty() {
                            shown.clone()
                        } else {
                            format!("{}\n{}", current.trim_end(), shown)
                        };
                        self.drafts.insert(key, next.clone());
                        let note = match parse_binding_lines(&next) {
                            Ok(gestures) => {
                                let resolution = preview_conflict_resolution(
                                    &data.shortcuts,
                                    &row.spec,
                                    &self.editor_platform,
                                    &gestures,
                                );
                                if let Some(winner) = resolution.overridden_by {
                                    format!(" · 注意：将被“{winner}”覆盖")
                                } else if !resolution.overrides.is_empty() {
                                    format!(
                                        " · 注意：将覆盖 {}",
                                        resolution.overrides.join("、")
                                    )
                                } else {
                                    String::new()
                                }
                            }
                            Err(_) => String::new(),
                        };
                        self.status = format!(
                            "已录制：{shown}（可继续追加备选行或点击“保存绑定”{note}）。"
                        );
                    }
                }
                self.cancel_recording();
                // Consume named keys and repaint so controls re-enable cleanly on the next frame.
                let pressed_keys: Vec<Key> = ui.input().keys.clone();
                for k in pressed_keys {
                    ui.take_key(k);
                }
                ui.request_repaint();
            }
        }

        // Local search focus shortcut inside the shortcut center (paused while recording or IME).
        if !was_recording
            && !composing
            && (ui.shortcut_pressed(Shortcut::command('f'))
                || ui.shortcut_pressed(Shortcut::command('l')))
        {
            self.refocus_search = true;
            self.select_all_search = true;
        }

        // Owner filter options.
        let mut owner_names: Vec<String> = Vec::new();
        for r in &rows {
            if !owner_names
                .iter()
                .any(|o| o.eq_ignore_ascii_case(&r.spec.owner))
            {
                owner_names.push(r.spec.owner.clone());
            }
        }
        owner_names.sort_by_key(|o| o.to_ascii_lowercase());
        let mut owner_options: Vec<(String, String)> = Vec::with_capacity(owner_names.len() + 1);
        owner_options.push((String::new(), "全部工具".to_owned()));
        for name in owner_names {
            owner_options.push((name.clone(), name));
        }
        if !self.owner_filter.is_empty()
            && !owner_options.iter().any(|(v, _)| v == &self.owner_filter)
        {
            self.owner_filter.clear();
        }

        let filtered: Vec<&ShortcutRow> = rows
            .iter()
            .filter(|row| {
                if !self.owner_filter.is_empty()
                    && !row.spec.owner.eq_ignore_ascii_case(&self.owner_filter)
                {
                    return false;
                }
                let matches_state = match self.filter {
                    ShortcutFilter::All => true,
                    ShortcutFilter::Modified => row.is_modified,
                    ShortcutFilter::Conflicts => row.is_conflict,
                    ShortcutFilter::System => row.spec.scope.eq_ignore_ascii_case("system"),
                    ShortcutFilter::Unbound => row.is_unbound,
                };
                if !matches_state {
                    return false;
                }
                let scope_lbl = row.spec.scope_label();
                let meta = [
                    row.spec.owner.as_str(),
                    row.spec.tool_id.as_str(),
                    row.spec.context.as_str(),
                    row.bindings_display.as_str(),
                    scope_lbl.as_str(),
                    row.state_label.as_str(),
                ];
                search::score(&self.query, &row.spec.title, &row.spec.id, &meta).is_some()
            })
            .collect();

        let modified_count = rows.iter().filter(|r| r.is_modified).count();
        let conflict_count = rows.iter().filter(|r| r.is_conflict).count();

        let (win_w, win_h) = ui.window_size();
        let list_area_h = (win_h - 240.0).clamp(180.0, 520.0);
        let wide = win_w >= 860.0;

        ui.column()
            .fill()
            .p(16)
            .gap(10)
            .bg(t.background)
            .children(|ui| {
                // Header.
                ui.row()
                    .w_fill()
                    .justify_between()
                    .items_start()
                    .gap(12)
                    .children(|ui| {
                        ui.column().fill().gap(3).children(|ui| {
                            ui.heading("快捷键设置");
                            ui.text("统一管理后台全局、应用内与工具级快捷键；默认配置与用户覆盖分离存储，hotkeys.json 由 Runner 独占写入。")
                                .text_sm()
                                .muted();
                        });
                        ui.row().gap(6).items_center().children(|ui| {
                            if data.busy {
                                ui.badge("正在应用…").primary();
                            }
                            ui.badge(format_args!("r{}", data.revision));
                            ui.badge(platform_label(&data.platform));
                            if ui
                                .button("返回命令面板")
                                .outline()
                                .small()
                                .disabled(was_recording)
                                .clicked()
                            {
                                self.cancel_recording();
                                emitted = Some((
                                    "navigate".to_owned(),
                                    json!({ "id": "palette", "route": "palette" }),
                                ));
                            }
                        });
                    });

                // Summary bar.
                ui.row()
                    .w_fill()
                    .gap(10)
                    .flex_wrap()
                    .items_center()
                    .children(|ui| {
                        ui.text(format_args!(
                            "{} 项操作 · {} 项已修改 · {} 项冲突",
                            rows.len(),
                            modified_count,
                            conflict_count
                        ))
                        .text_sm()
                        .muted();
                        if conflict_count > 0 {
                            ui.badge(format_args!("{conflict_count} 处冲突"))
                                .danger()
                                .icon(IconName::Warning);
                        }
                        if !data.system_status.is_empty() {
                            ui.text(&data.system_status).text_sm().muted();
                        }
                    });

                if !data.error.is_empty() {
                    let err_text = plain_reason_text(&data.error);
                    ui.alert(&err_text).danger().title("配置错误");
                }

                // Filter & actions toolbar.
                ui.flow()
                    .w_fill()
                    .gap(8)
                    .items_center()
                    .disabled(was_recording)
                    .children(|ui| {
                        let search_resp = ui
                            .text_input(&mut self.query)
                            .placeholder("搜索操作、工具、上下文或组合键…")
                            .icon(IconName::Search)
                            .clearable()
                            .w(260)
                            .aria_label("搜索快捷键")
                            .response();
                        if self.refocus_search {
                            ui.focus(&search_resp);
                            self.refocus_search = false;
                        }
                        if self.select_all_search {
                            ui.select_text(&search_resp, 0..self.query.len());
                            self.select_all_search = false;
                        }
                        ui.select(&mut self.owner_filter, &owner_options)
                            .w(150)
                            .small()
                            .aria_label("按工具筛选");
                        ui.segmented(&mut self.filter)
                            .small()
                            .aria_label("按状态筛选")
                            .children(|g| {
                                g.item(ShortcutFilter::All, "全部");
                                g.item(ShortcutFilter::Modified, "已修改");
                                g.item(ShortcutFilter::Conflicts, "冲突");
                                g.item(ShortcutFilter::System, "系统");
                                g.item(ShortcutFilter::Unbound, "未绑定");
                            });
                        let undo_disabled =
                            data.busy || self.pending_apply.is_some() || self.last_undo_edits.is_none();
                        if ui
                            .button("撤销上次修改")
                            .icon(IconName::Undo)
                            .outline()
                            .small()
                            .disabled(undo_disabled)
                            .clicked()
                            && let Some(edits) = self.last_undo_edits.clone()
                        {
                            let affected: Vec<String> = edits
                                .iter()
                                .filter_map(|e| {
                                    e.get("id").and_then(Value::as_str).map(str::to_owned)
                                })
                                .collect();
                            self.pending_apply = Some(PendingApply {
                                expected_rev: data.revision,
                                affected_ids: affected,
                                error_before: data.error.clone(),
                                saw_busy: data.busy,
                                previous_undo: Some(edits.clone()),
                                next_undo: None,
                                was_undo: true,
                            });
                            self.status = format!(
                                "已提交撤销请求（基于版本 r{}），等待宿主确认。",
                                data.revision
                            );
                            emitted = Some((
                                "shortcuts.apply".to_owned(),
                                json!({
                                    "revision": data.revision,
                                    "edits": edits,
                                }),
                            ));
                        }
                        let transfer_label = if self.show_transfer {
                            "收起导入/导出"
                        } else {
                            "导入 / 导出"
                        };
                        if ui
                            .button(transfer_label)
                            .icon(IconName::Download)
                            .outline()
                            .small()
                            .disabled(data.busy)
                            .clicked()
                        {
                            self.show_transfer = !self.show_transfer;
                            self.transfer_message.clear();
                            self.transfer_is_error = false;
                        }
                    });

                // Optional inline schema-v1 export/import panel (no OS file dialog dependency).
                if self.show_transfer {
                    let export_payload = self.build_export_json(data);
                    let mut export_view = export_payload.clone();
                    ui.column()
                        .w_fill()
                        .p(12)
                        .gap(8)
                        .bg_surface()
                        .border(1, t.border)
                        .rounded(t.radius)
                        .disabled(was_recording)
                        .children(|ui| {
                            ui.row()
                                .w_fill()
                                .justify_between()
                                .items_center()
                                .children(|ui| {
                                    ui.text("导出 / 导入快捷键配置（schemaVersion: 1，仅含按键绑定，不含参数与凭据）")
                                        .text_sm()
                                        .font_semibold();
                                    if ui
                                        .button("复制导出 JSON")
                                        .icon(IconName::Copy)
                                        .outline()
                                        .small()
                                        .clicked()
                                    {
                                        ui.copy_text(&export_payload);
                                        self.transfer_message = "已复制导出 JSON。".to_owned();
                                        self.transfer_is_error = false;
                                    }
                                });
                            ui.textarea(&mut export_view)
                                .multiline(3)
                                .mono()
                                .read_only()
                                .w_fill()
                                .aria_label("导出 JSON");
                            ui.textarea(&mut self.import_text)
                                .placeholder("粘贴 schemaVersion: 1 的 JSON 内容进行校验并导入…")
                                .multiline(3)
                                .mono()
                                .w_fill()
                                .aria_label("导入 JSON");
                            ui.row()
                                .w_fill()
                                .justify_between()
                                .items_center()
                                .children(|ui| {
                                    if !self.transfer_message.is_empty() {
                                        let color = if self.transfer_is_error {
                                            t.danger
                                        } else {
                                            t.success
                                        };
                                        ui.text(&self.transfer_message).text_sm().text_color(color);
                                    } else {
                                        ui.text("未知工具的操作 ID 将在导入时安全保留。")
                                            .text_sm()
                                            .muted();
                                    }
                                    if ui
                                        .button("校验并导入")
                                        .primary()
                                        .small()
                                        .disabled(data.busy || self.import_text.trim().is_empty())
                                        .clicked()
                                    {
                                        match parse_import_edits(&self.import_text) {
                                            Ok(edits) => {
                                                let count = edits.len();
                                                let affected: Vec<String> = edits
                                                    .iter()
                                                    .filter_map(|e| {
                                                        e.get("id")
                                                            .and_then(Value::as_str)
                                                            .map(str::to_owned)
                                                    })
                                                    .collect();
                                                let next_undo =
                                                    build_undo_edits(&data.shortcuts, &affected);
                                                self.pending_apply = Some(PendingApply {
                                                    expected_rev: data.revision,
                                                    affected_ids: affected,
                                                    error_before: data.error.clone(),
                                                    saw_busy: data.busy,
                                                    previous_undo: self.last_undo_edits.clone(),
                                                    next_undo: Some(next_undo),
                                                    was_undo: false,
                                                });
                                                self.transfer_message = format!(
                                                    "已校验通过 {count} 项绑定并提交应用请求。"
                                                );
                                                self.transfer_is_error = false;
                                                self.status = format!(
                                                    "已提交导入（{count} 项，基于版本 r{}）。",
                                                    data.revision
                                                );
                                                emitted = Some((
                                                    "shortcuts.apply".to_owned(),
                                                    json!({
                                                        "revision": data.revision,
                                                        "edits": edits,
                                                    }),
                                                ));
                                            }
                                            Err(err) => {
                                                self.transfer_message = err;
                                                self.transfer_is_error = true;
                                            }
                                        }
                                    }
                                });
                        });
                }

                // Main split workspace: action list + binding editor.
                let split_container = if wide { ui.row() } else { ui.column() };
                split_container
                    .w_fill()
                    .fill()
                    .gap(12)
                    .items_start()
                    .children(|ui| {
                        // Left pane: virtualized shortcut list.
                        ui.column()
                            .w_fill()
                            .bg_surface()
                            .border(1, t.border)
                            .rounded(t.radius)
                            .overflow_hidden()
                            .disabled(was_recording)
                            .children(|ui| {
                                if filtered.is_empty() {
                                    ui.column().w_fill().h(200).children(|ui| {
                                        let (title, desc) = if data.shortcuts.is_empty() {
                                            ("暂无可配置快捷键", "当前快照未包含任何快捷键声明。")
                                        } else {
                                            ("没有匹配的快捷键", "请调整搜索关键词、工具或状态筛选条件。")
                                        };
                                        ui.empty(title).icon(IconName::Search).description(desc);
                                    });
                                } else {
                                    let list_h = if wide {
                                        list_area_h
                                    } else {
                                        list_area_h.min(240.0)
                                    };
                                    ui.list(filtered.len())
                                        .row_height(SHORTCUT_ROW_HEIGHT)
                                        .h(list_h)
                                        .show(|ui, idx| {
                                            let row = filtered[idx];
                                            let is_sel = self
                                                .selected_id
                                                .as_deref()
                                                .is_some_and(|id| {
                                                    id.eq_ignore_ascii_case(&row.spec.id)
                                                });
                                            let bg = if is_sel {
                                                selected_row_bg(&t)
                                            } else {
                                                t.surface
                                            };
                                            let hover_bg = if is_sel {
                                                selected_row_bg(&t)
                                            } else {
                                                hover_row_bg(&t)
                                            };
                                            let border = if is_sel {
                                                selected_row_border(&t)
                                            } else {
                                                t.border
                                            };
                                            let style = Style::column()
                                                .w_fill()
                                                .h(SHORTCUT_ROW_HEIGHT - 4.0)
                                                .mx(6)
                                                .my(2)
                                                .px(10)
                                                .py(6)
                                                .gap(3)
                                                .bg(bg)
                                                .border(1, border)
                                                .rounded(t.radius);
                                            let (_, resp) = ui
                                                .container(style)
                                                .hover(|s| s.bg(hover_bg))
                                                .children_with_response(|ui| {
                                                    ui.row()
                                                        .w_fill()
                                                        .justify_between()
                                                        .items_center()
                                                        .gap(8)
                                                        .children(|ui| {
                                                            ui.text(&row.spec.title)
                                                                .font_semibold()
                                                                .truncate()
                                                                .w_fill();
                                                            ui.kbd(&row.bindings_display);
                                                        });
                                                    ui.row()
                                                        .w_fill()
                                                        .justify_between()
                                                        .items_center()
                                                        .gap(8)
                                                        .children(|ui| {
                                                            ui.text(format_args!(
                                                                "{} · {} · {}",
                                                                row.spec.owner,
                                                                row.spec.scope_label(),
                                                                row.source_label
                                                            ))
                                                            .text_sm()
                                                            .muted()
                                                            .truncate()
                                                            .w_fill();
                                                            render_state_badge(ui, row);
                                                        });
                                                });
                                            if resp.clicked() {
                                                self.select_row(&row.spec.id);
                                            }
                                        });
                                }
                            });

                        // Right pane: binding editor.
                        let editor = if wide {
                            ui.column().w(390.0)
                        } else {
                            ui.column().w_fill()
                        };
                        let selected_row = self.selected_id.as_deref().and_then(|id| {
                            rows.iter().find(|r| r.spec.id.eq_ignore_ascii_case(id))
                        });
                        editor
                            .p(14)
                            .gap(10)
                            .bg_surface()
                            .border(1, t.border)
                            .rounded(t.radius)
                            .children(|ui| {
                                if let Some(row) = selected_row {
                                    if let Some(action) =
                                        self.render_editor(ui, data, row, was_recording)
                                    {
                                        emitted = Some(action);
                                    }
                                } else {
                                    ui.empty("选择一项快捷键")
                                        .icon(IconName::Edit)
                                        .description("从左侧列表选择操作以查看详情、检测冲突或修改按键绑定。");
                                }
                            });
                    });

                // Status line.
                if !self.status.is_empty() {
                    ui.separator();
                    ui.text(&self.status).text_sm().muted();
                }
            });

        emitted
    }

    fn reconcile_pending_apply(&mut self, data: &SnapshotData) {
        let Some(ref mut pending) = self.pending_apply else {
            return;
        };
        if data.busy {
            pending.saw_busy = true;
        }
        if data.revision > pending.expected_rev {
            let resolved = self.pending_apply.take().expect("checked above");
            for id in resolved.affected_ids {
                for plat in ["windows", "macos", "linux"] {
                    self.drafts.remove(&(id.to_ascii_lowercase(), plat.to_owned()));
                }
            }
            if resolved.was_undo {
                self.last_undo_edits = None;
                self.status =
                    "已撤销上次修改（版本已更新）。应用快捷键立即生效，系统级快捷键请查看列表结果。"
                        .to_owned();
            } else {
                self.last_undo_edits = resolved.next_undo;
                self.status =
                    "已保存（版本已更新）。应用快捷键立即生效，系统级快捷键请查看列表中注册结果。"
                        .to_owned();
            }
        } else if !data.error.is_empty()
            && (data.error != pending.error_before || (pending.saw_busy && !data.busy))
        {
            let resolved = self.pending_apply.take().expect("checked above");
            self.last_undo_edits = resolved.previous_undo;
            self.status = if resolved.was_undo {
                "撤销未确认：请查看上方错误或刷新最新配置；可重试撤销。".to_owned()
            } else {
                "保存未确认：请查看上方错误或刷新最新配置；已保留您输入的草稿。".to_owned()
            };
        }
    }

    fn select_row(&mut self, id: &str) {
        if self
            .selected_id
            .as_deref()
            .is_some_and(|cur| cur.eq_ignore_ascii_case(id))
        {
            return;
        }
        self.selected_id = Some(id.to_owned());
        self.cancel_recording();
    }

    fn render_editor(
        &mut self,
        ui: &mut Ui<'_>,
        data: &SnapshotData,
        row: &ShortcutRow,
        was_recording: bool,
    ) -> Option<(String, Value)> {
        let mut emitted: Option<(String, Value)> = None;
        let t = ui.theme();
        let spec = &row.spec;
        let disabled = spec.effective_disabled();

        // Title & metadata.
        ui.column().w_fill().gap(2).children(|ui| {
            ui.row()
                .w_fill()
                .justify_between()
                .items_center()
                .gap(8)
                .children(|ui| {
                    ui.text(&spec.title).font_semibold().w_fill();
                    render_state_badge(ui, row);
                });
            ui.text(&spec.id).text_sm().mono().muted();
            if !spec.description.is_empty() {
                let desc = plain_reason_text(&spec.description);
                ui.text(&desc).text_sm().muted();
            }
            ui.row().gap(6).flex_wrap().children(|ui| {
                ui.badge(spec.scope_label());
                if spec.allow_in_text_input {
                    ui.badge("允许在文本框中触发").primary();
                }
                if !spec.available {
                    ui.badge("暂不可用 · 可重绑").warning();
                }
            });
        });

        // Native registration feedback, invalid bindings, unregister failure, and precedence.
        if !spec.available {
            ui.alert("此快捷键对应的操作当前暂不可用，原有绑定已保留。可点击“录制按键”重新绑定，或点击“恢复默认”清理该覆盖。")
                .warning()
                .title("暂不可用 · 可修复");
        }
        if row.unregister_failed {
            ui.alert("旧快捷键注销失败，操作系统中可能仍保留原有绑定。")
                .danger()
                .title("注销失败");
        }
        if !row.invalid_bindings.is_empty() {
            ui.alert(format_args!(
                "当前平台存在无法识别的绑定记录：{}。请重新录入或恢复默认。",
                row.invalid_bindings.join("、")
            ))
            .warning()
            .title("无效绑定");
        }
        for note in &row.registration_notes {
            ui.text(note).text_sm().muted();
        }
        if let Some(winner) = &row.overridden_by {
            ui.alert(format_args!(
                "当前平台与同作用域操作存在冲突，且已被更高优先级的“{winner}”覆盖（用户覆盖优先于默认配置，其次按操作 ID 排序）。"
            ))
            .warning()
            .title("已被覆盖");
        } else if !row.overrides.is_empty() {
            ui.alert(format_args!(
                "当前操作在同作用域中优先覆盖：{}。",
                row.overrides.join("、")
            ))
            .warning()
            .title("正在覆盖其他操作");
        }

        ui.separator();

        // Platform selector + Record button.
        let mut edit_platform = self.editor_platform.clone();
        ui.row()
            .w_fill()
            .justify_between()
            .items_center()
            .gap(8)
            .children(|ui| {
                ui.column().gap(4).disabled(was_recording).children(|ui| {
                    ui.text("编辑目标平台").text_sm().muted();
                    ui.segmented(&mut edit_platform)
                        .small()
                        .aria_label("编辑目标平台")
                        .children(|g| {
                            g.item("windows".to_owned(), "Windows");
                            g.item("macos".to_owned(), "macOS");
                            g.item("linux".to_owned(), "Linux");
                        });
                });
                let record_btn = if was_recording {
                    ui.button("停止录制").danger().small().disabled(!self.recording)
                } else {
                    ui.button("录制按键")
                        .outline()
                        .small()
                        .disabled(data.busy)
                };
                if record_btn.clicked() {
                    if self.recording {
                        self.cancel_recording();
                        self.status = "已取消按键录制。".to_owned();
                    } else {
                        self.recording = true;
                        self.just_armed_recording = true;
                        self.status =
                            "正在录制：请按下新的组合键（Escape 也会被录制；点击“停止录制”取消）。"
                                .to_owned();
                    }
                }
            });
        if edit_platform != self.editor_platform {
            self.editor_platform = edit_platform;
        }

        // Draft binding editor (each line is one alternative binding, NOT a chord).
        // Key by `(id, platform)` so caret, scroll, and undo history never bleed across shortcuts.
        // Only store entries in `self.drafts` when the user edits the value, so pristine snapshot
        // values are never materialized as unsaved drafts (especially after a successful apply).
        let key = draft_key(&spec.id, &self.editor_platform);
        let initial = default_draft_text(spec, &self.editor_platform);
        let prev_draft = self
            .drafts
            .get(&key)
            .cloned()
            .unwrap_or_else(|| initial.clone());
        let mut draft = prev_draft.clone();
        let initial_parsed = parse_binding_lines(&draft);

        ui.column()
            .w_fill()
            .gap(4)
            .disabled(data.busy || was_recording)
            .children(|ui| {
                ui.key((spec.id.as_str(), self.editor_platform.as_str()), |ui| {
                    ui.field("按键绑定（每行一个备选组合键，非多步连击）")
                        .when_some(initial_parsed.as_ref().err().cloned(), |f, err| f.error(err))
                        .children(|ui| {
                            ui.textarea(&mut draft)
                                .placeholder("例如：\nCtrl+Shift+K\nF5")
                                .multiline(4)
                                .mono()
                                .w_fill()
                                .aria_label("快捷键绑定，每行一个组合键");
                        });
                });
            });

        let parsed = if draft != prev_draft {
            let next_parsed = parse_binding_lines(&draft);
            if draft == initial {
                self.drafts.remove(&key);
            } else {
                self.drafts.insert(key.clone(), draft);
            }
            ui.request_repaint();
            next_parsed
        } else {
            initial_parsed
        };

        let has_syntax_error = parsed.is_err();
        if let Ok(ref gestures) = parsed {
            let resolution =
                preview_conflict_resolution(&data.shortcuts, spec, &self.editor_platform, gestures);
            ui.column()
                .w_fill()
                .p(8)
                .gap(4)
                .bg(inset_bg(&t))
                .border(1, t.border)
                .rounded(t.radius_sm)
                .children(|ui| {
                    if let Some(winner) = &resolution.overridden_by {
                        ui.text(format_args!(
                            "预览冲突：保存后将被“{winner}”覆盖（同作用域重叠，对方同为用户覆盖且操作 ID 更靠前）。"
                        ))
                        .text_sm()
                        .text_color(t.warning);
                    } else if !resolution.overrides.is_empty() {
                        ui.text(format_args!(
                            "预览冲突：保存后将覆盖 {}（不同非活动工具可共用同一按键）。",
                            resolution.overrides.join("、")
                        ))
                        .text_sm()
                        .text_color(t.warning);
                    } else if gestures.is_empty() {
                        ui.text("此平台未绑定快捷键；工具按钮与菜单仍可正常触发。")
                            .text_sm()
                            .muted();
                    } else {
                        let shown: Vec<String> = gestures
                            .iter()
                            .map(|g| display_gesture(g, &self.editor_platform))
                            .collect();
                        ui.text(format_args!(
                            "预览（{}）：{} · 保存时将保留其他平台的现有绑定。",
                            platform_label(&self.editor_platform),
                            shown.join(" / ")
                        ))
                        .text_sm()
                        .muted();
                    }
                });
        }

        // Action buttons.
        ui.flow()
            .w_fill()
            .gap(8)
            .disabled(was_recording)
            .children(|ui| {
                if ui
                    .button("保存绑定")
                    .primary()
                    .small()
                    .disabled(data.busy || has_syntax_error)
                    .clicked()
                    && let Ok(gestures) = parsed
                {
                    let merged =
                        replace_platform_bindings(&spec.bindings, &self.editor_platform, &gestures);
                    let edit = json!({
                        "id": spec.id,
                        "bindings": merged.iter().map(|b| b.to_json()).collect::<Vec<_>>(),
                        "disabled": disabled,
                        "reset": false,
                    });
                    let next_undo =
                        build_undo_edits(&data.shortcuts, std::slice::from_ref(&spec.id));
                    self.pending_apply = Some(PendingApply {
                        expected_rev: data.revision,
                        affected_ids: vec![spec.id.clone()],
                        error_before: data.error.clone(),
                        saw_busy: data.busy,
                        previous_undo: self.last_undo_edits.clone(),
                        next_undo: Some(next_undo),
                        was_undo: false,
                    });
                    self.status = format!(
                        "已提交“{}”的绑定变更（基于版本 r{}）。",
                        spec.title, data.revision
                    );
                    emitted = Some((
                        "shortcuts.apply".to_owned(),
                        json!({
                            "revision": data.revision,
                            "edits": [edit],
                        }),
                    ));
                }

                let toggle_label = if disabled { "启用快捷键" } else { "禁用快捷键" };
                if ui
                    .button(toggle_label)
                    .outline()
                    .small()
                    .disabled(data.busy)
                    .clicked()
                {
                    let edit = json!({
                        "id": spec.id,
                        "bindings": spec.bindings.iter().map(|b| b.to_json()).collect::<Vec<_>>(),
                        "disabled": !disabled,
                        "reset": false,
                    });
                    let next_undo =
                        build_undo_edits(&data.shortcuts, std::slice::from_ref(&spec.id));
                    self.pending_apply = Some(PendingApply {
                        expected_rev: data.revision,
                        affected_ids: vec![spec.id.clone()],
                        error_before: data.error.clone(),
                        saw_busy: data.busy,
                        previous_undo: self.last_undo_edits.clone(),
                        next_undo: Some(next_undo),
                        was_undo: false,
                    });
                    self.status = format!(
                        "已提交{}“{}”（基于版本 r{}）。",
                        if disabled { "启用" } else { "禁用" },
                        spec.title,
                        data.revision
                    );
                    emitted = Some((
                        "shortcuts.apply".to_owned(),
                        json!({
                            "revision": data.revision,
                            "edits": [edit],
                        }),
                    ));
                }

                if ui
                    .button("恢复默认")
                    .outline()
                    .small()
                    .disabled(data.busy)
                    .clicked()
                {
                    let edit = json!({
                        "id": spec.id,
                        "bindings": [],
                        "disabled": false,
                        "reset": true,
                    });
                    let next_undo =
                        build_undo_edits(&data.shortcuts, std::slice::from_ref(&spec.id));
                    self.pending_apply = Some(PendingApply {
                        expected_rev: data.revision,
                        affected_ids: vec![spec.id.clone()],
                        error_before: data.error.clone(),
                        saw_busy: data.busy,
                        previous_undo: self.last_undo_edits.clone(),
                        next_undo: Some(next_undo),
                        was_undo: false,
                    });
                    self.status = format!(
                        "已提交恢复默认（保留遗留命令参数，基于版本 r{}）。",
                        data.revision
                    );
                    emitted = Some((
                        "shortcuts.apply".to_owned(),
                        json!({
                            "revision": data.revision,
                            "edits": [edit],
                        }),
                    ));
                }

                if ui
                    .button("重置草稿")
                    .ghost()
                    .small()
                    .disabled(data.busy)
                    .clicked()
                {
                    self.drafts.remove(&key);
                    self.status = "已还原当前平台的编辑草稿。".to_owned();
                }
            });

        emitted
    }

    fn build_export_json(&self, data: &SnapshotData) -> String {
        let overrides: Vec<_> = data
            .shortcuts
            .iter()
            .filter(|s| s.is_user)
            .map(|s| (s.id.clone(), s.bindings.clone(), s.effective_disabled()))
            .collect();
        export_overrides_json(&overrides)
    }
}

fn render_state_badge(ui: &mut Ui<'_>, row: &ShortcutRow) {
    if row.unregister_failed {
        ui.badge("注销失败").danger();
    } else if !row.spec.available {
        ui.badge("已保留").warning();
    } else if row.spec.effective_disabled() {
        ui.badge("已禁用");
    } else if !row.invalid_bindings.is_empty() && row.effective_gestures.is_empty() {
        ui.badge("无效绑定").danger();
    } else if row.is_conflict {
        if row.overridden_by.is_some() {
            ui.badge("被覆盖").danger().icon(IconName::Warning);
        } else {
            ui.badge("冲突").danger().icon(IconName::Warning);
        }
    } else if row.is_unbound {
        ui.badge("未绑定");
    } else if row.is_modified {
        ui.badge("已修改").primary();
    } else {
        ui.badge("生效中").success();
    }
}

fn draft_key(id: &str, platform: &str) -> (String, String) {
    (id.to_ascii_lowercase(), platform.to_ascii_lowercase())
}

fn default_draft_text(spec: &ShortcutSpec, platform: &str) -> String {
    spec.bindings_for_platform(platform)
        .into_iter()
        .map(|g| display_gesture(&g, platform))
        .collect::<Vec<_>>()
        .join("\n")
}

fn build_undo_edits(shortcuts: &[ShortcutSpec], affected_ids: &[String]) -> Vec<Value> {
    affected_ids
        .iter()
        .map(|id| {
            if let Some(existing) = shortcuts
                .iter()
                .find(|s| s.id.eq_ignore_ascii_case(id) && s.is_user)
            {
                json!({
                    "id": existing.id,
                    "bindings": existing.bindings.iter().map(|b| b.to_json()).collect::<Vec<_>>(),
                    "disabled": existing.effective_disabled(),
                    "reset": false,
                })
            } else {
                json!({
                    "id": id,
                    "bindings": [],
                    "disabled": false,
                    "reset": true,
                })
            }
        })
        .collect()
}

fn capture_gesture(ui: &Ui<'_>) -> Option<String> {
    let input = ui.input();
    for &shortcut in &input.shortcuts {
        if let Some(gesture) = from_cpui_shortcut(shortcut) {
            return Some(gesture);
        }
    }
    let cmd = cfg!(target_os = "macos") && input.command;
    let ctrl = !cfg!(target_os = "macos") && input.command;
    for &key in &input.keys {
        if let Some(gesture) = from_cpui_key(key, ctrl, false, input.shift, cmd) {
            return Some(gesture);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use cpui::{App, Context, Offscreen, Theme, Ui};

    use super::*;
    use crate::model::parse_snapshot;

    struct TestApp {
        state: ShortcutsState,
        data: SnapshotData,
    }

    impl App for TestApp {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            let _ = self.state.show(ui, &self.data);
        }
    }

    fn sample_snapshot(revision: u64, error: &str) -> SnapshotData {
        parse_snapshot(&json!({
            "_route": "shortcuts",
            "_busy": false,
            "_error": error,
            "platform": "windows",
            "revision": revision,
            "shortcuts": [
                {
                    "id": "shell.command-palette.open",
                    "title": "打开命令面板",
                    "owner": "MyPowerTools",
                    "scope": "application",
                    "bindings": [
                        { "gesture": "Ctrl+K", "platform": "windows" },
                        { "gesture": "Cmd+K", "platform": "macos" }
                    ],
                    "isUser": false,
                    "disabled": false,
                    "available": true
                }
            ]
        }))
    }

    fn render(
        ctx: &mut Context,
        target: &mut Offscreen,
        state: &mut ShortcutsState,
        data: &SnapshotData,
    ) {
        let mut app = TestApp {
            state: std::mem::take(state),
            data: data.clone(),
        };
        ctx.frame(target, &mut app);
        *state = app.state;
    }

    #[test]
    fn recording_survives_ime_until_key_and_respects_later_cancel() {
        let data = sample_snapshot(7, "");
        let mut target = Offscreen::new(1120.0, 720.0, 1.0).unwrap();
        let mut ctx = Context::new(Theme::light());
        let mut state = ShortcutsState::default();

        state.selected_id = Some("shell.command-palette.open".to_owned());
        state.editor_platform = "windows".to_owned();
        state.platform_initialized = true;
        state.cancel_recording();
        state.recording = true;
        // Initial binding leaves an already armed shortcut editor alone.

        ctx.input.preedit = "zhongwen".to_owned();
        ctx.input.push_shortcut(Shortcut::new('j').ctrl().shift());
        render(&mut ctx, &mut target, &mut state, &data);
        assert!(state.recording);

        ctx.input.preedit.clear();
        ctx.input.push_shortcut(Shortcut::new('j').ctrl().shift());
        render(&mut ctx, &mut target, &mut state, &data);
        assert!(!state.recording);
        let key = draft_key("shell.command-palette.open", "windows");
        assert_eq!(
            state.drafts.get(&key).map(String::as_str),
            Some("Ctrl+K\nCtrl+Shift+J")
        );

        // Once rendered, any later `cancel_recording` disarms permanently.
        state.recording = true;
        state.cancel_recording();
        render(&mut ctx, &mut target, &mut state, &data);
        assert!(!state.recording);
    }

    #[test]
    fn second_cancel_before_first_show_stays_cancelled() {
        let data = sample_snapshot(7, "");
        let mut target = Offscreen::new(1120.0, 720.0, 1.0).unwrap();
        let mut ctx = Context::new(Theme::light());
        let mut state = ShortcutsState::default();

        state.selected_id = Some("shell.command-palette.open".to_owned());
        state.editor_platform = "windows".to_owned();
        state.platform_initialized = true;
        state.recording = true;
        state.cancel_recording();
        state.cancel_recording();

        render(&mut ctx, &mut target, &mut state, &data);
        assert!(!state.recording);
    }

    #[test]
    fn pristine_values_and_applied_drafts_do_not_populate_drafts() {
        let mut target = Offscreen::new(1120.0, 720.0, 1.0).unwrap();
        let mut ctx = Context::new(Theme::light());
        let mut state = ShortcutsState::default();
        let key = draft_key("shell.command-palette.open", "windows");

        state.selected_id = Some("shell.command-palette.open".to_owned());
        state.editor_platform = "windows".to_owned();
        state.platform_initialized = true;

        render(&mut ctx, &mut target, &mut state, &sample_snapshot(7, ""));
        assert!(state.drafts.get(&key).is_none());

        state.drafts.insert(key.clone(), "Ctrl+Shift+O".to_owned());
        state.pending_apply = Some(PendingApply {
            expected_rev: 7,
            affected_ids: vec!["shell.command-palette.open".to_owned()],
            error_before: String::new(),
            saw_busy: false,
            previous_undo: None,
            next_undo: Some(vec![json!({
                "id": "shell.command-palette.open",
                "bindings": [],
                "disabled": false,
                "reset": true,
            })]),
            was_undo: false,
        });

        render(
            &mut ctx,
            &mut target,
            &mut state,
            &sample_snapshot(7, "revision conflict"),
        );
        assert_eq!(state.drafts.get(&key).map(String::as_str), Some("Ctrl+Shift+O"));
        assert!(state.last_undo_edits.is_none());

        state.pending_apply = Some(PendingApply {
            expected_rev: 7,
            affected_ids: vec!["shell.command-palette.open".to_owned()],
            error_before: String::new(),
            saw_busy: false,
            previous_undo: None,
            next_undo: Some(vec![json!({
                "id": "shell.command-palette.open",
                "bindings": [],
                "disabled": false,
                "reset": true,
            })]),
            was_undo: false,
        });
        render(&mut ctx, &mut target, &mut state, &sample_snapshot(8, ""));
        assert!(state.drafts.get(&key).is_none());
        assert!(state.last_undo_edits.is_some());
    }
}
