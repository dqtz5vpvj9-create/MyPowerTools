//! Appearance settings, schema-driven module settings editor, inline save retry, and per-module
//! hotkey diagnostics linking to the shortcut center.

use std::collections::BTreeMap;

use cpui::{IconName, Style, Ui};
use serde_json::{Map, Value, json};

use crate::model::{
    FieldKind, ModuleSettingsData, SchemaField, SnapshotData, normalize_theme, normalize_ui_scale,
    state_label, state_tone, theme_label, ui_scale_label,
};

#[derive(Debug, Clone)]
pub(crate) struct SaveRetryInfo<'a> {
    pub(crate) module_id: &'a str,
    pub(crate) error: &'a str,
}

#[derive(Debug, Clone)]
pub(crate) struct FieldDraft {
    pub(crate) text: String,
    pub(crate) bool_value: bool,
    orig_text: String,
    orig_bool: bool,
}

impl FieldDraft {
    fn from_schema(field: &SchemaField) -> Self {
        Self {
            text: field.default_text.clone(),
            bool_value: field.default_bool,
            orig_text: field.default_text.clone(),
            orig_bool: field.default_bool,
        }
    }

    pub(crate) fn is_dirty(&self, field: &SchemaField) -> bool {
        if field.read_only {
            return false;
        }
        match field.kind {
            FieldKind::Boolean => self.bool_value != self.orig_bool,
            _ => self.text != self.orig_text,
        }
    }

    fn summary(&self, field: &SchemaField) -> String {
        match field.kind {
            FieldKind::Boolean => format!("{}: {} → {}", field.key, self.orig_bool, self.bool_value),
            _ => format!("{}: {} → {}", field.key, self.orig_text, self.text),
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct SettingsState {
    pub(crate) selected_module: Option<String>,
    draft_module: Option<String>,
    draft_revision: u64,
    draft_fields: BTreeMap<String, FieldDraft>,
    draft_raw_json: String,
    orig_raw_json: String,
    revision_conflict: Option<u64>,
}

impl SettingsState {
    pub(crate) fn select_module(&mut self, module_id: String) {
        if self.selected_module.as_deref() != Some(module_id.as_str()) {
            self.selected_module = Some(module_id);
            self.draft_module = None;
            self.revision_conflict = None;
        }
    }

    fn resolve_selected_module<'a>(&mut self, data: &'a SnapshotData) -> Option<&'a str> {
        if let Some(current) = &self.selected_module
            && let Some(found) = data.settings_modules.iter().find(|id| *id == current)
        {
            return Some(found.as_str());
        }
        // Prefer a module that already has loaded settings so the form is immediately useful.
        let picked = data
            .settings_modules
            .iter()
            .find(|id| data.module_settings.contains_key(*id))
            .or_else(|| data.settings_modules.first())?;
        self.selected_module = Some(picked.clone());
        Some(picked.as_str())
    }

    fn sync_draft(&mut self, module_id: &str, settings: &ModuleSettingsData) {
        let same_module = self.draft_module.as_deref() == Some(module_id);
        let dirty = same_module && self.is_dirty(settings);
        if !same_module {
            self.load_from_snapshot(module_id, settings);
            return;
        }
        if self.draft_revision != settings.revision {
            if dirty {
                self.revision_conflict = Some(settings.revision);
            } else {
                self.load_from_snapshot(module_id, settings);
            }
            return;
        }
        self.revision_conflict = None;
        if !dirty && self.orig_raw_json != settings.raw_json {
            self.load_from_snapshot(module_id, settings);
        }
    }

    fn load_from_snapshot(&mut self, module_id: &str, settings: &ModuleSettingsData) {
        self.draft_module = Some(module_id.to_owned());
        self.draft_revision = settings.revision;
        self.draft_fields.clear();
        for field in &settings.fields {
            self.draft_fields
                .insert(field.key.clone(), FieldDraft::from_schema(field));
        }
        self.draft_raw_json = settings.raw_json.clone();
        self.orig_raw_json = settings.raw_json.clone();
        self.revision_conflict = None;
    }

    fn is_dirty(&self, settings: &ModuleSettingsData) -> bool {
        if settings.fields.is_empty() {
            return self.draft_raw_json.trim() != self.orig_raw_json.trim();
        }
        settings.fields.iter().any(|field| {
            self.draft_fields
                .get(&field.key)
                .is_some_and(|draft| draft.is_dirty(field))
        })
    }

    fn dirty_summaries(&self, settings: &ModuleSettingsData) -> Vec<String> {
        if settings.fields.is_empty() {
            if self.draft_raw_json.trim() != self.orig_raw_json.trim() {
                return vec![format!(
                    "高级设置（{} 字符）已修改",
                    self.draft_raw_json.chars().count()
                )];
            }
            return Vec::new();
        }
        settings
            .fields
            .iter()
            .filter_map(|field| {
                let draft = self.draft_fields.get(&field.key)?;
                draft.is_dirty(field).then(|| draft.summary(field))
            })
            .collect()
    }

    fn build_save_payload(
        &self,
        module_id: &str,
        settings: &ModuleSettingsData,
    ) -> Result<Value, Vec<String>> {
        let patch = build_settings_patch(settings, &self.draft_fields, &self.draft_raw_json)?;
        Ok(json!({
            "id": module_id,
            "revision": self.draft_revision,
            "patch": patch,
        }))
    }
}

pub(crate) fn validate_field(field: &SchemaField, draft: &FieldDraft) -> Option<String> {
    if field.read_only {
        return None;
    }
    if field.required && field.kind != FieldKind::Boolean && draft.text.trim().is_empty() {
        return Some(format!("{}不能为空。", field.label));
    }
    match field.kind {
        FieldKind::Boolean => None,
        FieldKind::Integer => {
            if draft.text.trim().is_empty() && !draft.is_dirty(field) {
                return None;
            }
            let Ok(value) = draft.text.trim().parse::<i64>() else {
                return Some(format!("{}必须是整数。", field.label));
            };
            let numeric = value as f64;
            if let Some(min) = field.minimum
                && numeric < min
            {
                return Some(format!(
                    "{}不能小于 {}。",
                    field.label,
                    crate::model::format_number(min)
                ));
            }
            if let Some(max) = field.maximum
                && numeric > max
            {
                return Some(format!(
                    "{}不能大于 {}。",
                    field.label,
                    crate::model::format_number(max)
                ));
            }
            None
        }
        FieldKind::Number => {
            if draft.text.trim().is_empty() && !draft.is_dirty(field) {
                return None;
            }
            let Ok(value) = draft.text.trim().parse::<f64>() else {
                return Some(format!("{}必须是数值。", field.label));
            };
            if !value.is_finite() {
                return Some(format!("{}必须是有限数值。", field.label));
            }
            if let Some(min) = field.minimum
                && value < min
            {
                return Some(format!(
                    "{}不能小于 {}。",
                    field.label,
                    crate::model::format_number(min)
                ));
            }
            if let Some(max) = field.maximum
                && value > max
            {
                return Some(format!(
                    "{}不能大于 {}。",
                    field.label,
                    crate::model::format_number(max)
                ));
            }
            None
        }
        FieldKind::Object => {
            let trimmed = draft.text.trim();
            let text = if trimmed.is_empty() { "{}" } else { trimmed };
            match serde_json::from_str::<Value>(text) {
                Ok(Value::Object(_)) => None,
                _ => Some(format!("{}格式不正确，请填写有效的配置内容。", field.label)),
            }
        }
        FieldKind::Array => {
            let trimmed = draft.text.trim();
            let text = if trimmed.is_empty() { "[]" } else { trimmed };
            match serde_json::from_str::<Value>(text) {
                Ok(Value::Array(_)) => None,
                _ => Some(format!("{}格式不正确，请填写有效的列表内容。", field.label)),
            }
        }
        FieldKind::Enum => {
            if !field.options.is_empty() && !field.options.contains(&draft.text) {
                Some(format!("{}必须从声明的选项中选择。", field.label))
            } else {
                None
            }
        }
        FieldKind::String => {
            if let Some(constant) = &field.constant_value
                && draft.text != *constant
            {
                return Some(format!("{}固定为 {constant}。", field.label));
            }
            let skip_length = draft.text.is_empty() && !field.required && !draft.is_dirty(field);
            if !skip_length {
                let len = draft.text.chars().count() as u64;
                if let Some(min_len) = field.min_length
                    && len < min_len
                {
                    return Some(format!("{}长度不能少于 {min_len} 个字符。", field.label));
                }
                if let Some(max_len) = field.max_length
                    && len > max_len
                {
                    return Some(format!("{}长度不能超过 {max_len} 个字符。", field.label));
                }
            }
            None
        }
    }
}

pub(crate) fn validate_raw_json(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    match serde_json::from_str::<Value>(trimmed) {
        Ok(Value::Object(_)) => None,
        Ok(_) => Some("高级设置格式不正确，请以 { 开头。".to_owned()),
        Err(err) => Some(format!("格式有误：{err}")),
    }
}

pub(crate) fn build_settings_patch(
    settings: &ModuleSettingsData,
    drafts: &BTreeMap<String, FieldDraft>,
    raw_json: &str,
) -> Result<Value, Vec<String>> {
    if settings.fields.is_empty() {
        if let Some(err) = validate_raw_json(raw_json) {
            return Err(vec![err]);
        }
        let text = if raw_json.trim().is_empty() {
            "{}"
        } else {
            raw_json.trim()
        };
        return match serde_json::from_str::<Value>(text) {
            Ok(val @ Value::Object(_)) => Ok(val),
            _ => Err(vec!["高级设置格式不正确，请以 { 开头。".to_owned()]),
        };
    }

    let mut errors = Vec::new();
    let mut patch = Map::new();
    for field in &settings.fields {
        let Some(draft) = drafts.get(&field.key) else {
            continue;
        };
        if let Some(err) = validate_field(field, draft) {
            errors.push(err);
            continue;
        }
        if !draft.is_dirty(field) {
            continue;
        }
        let value = match field.kind {
            FieldKind::Boolean => Value::Bool(draft.bool_value),
            FieldKind::Integer => match draft.text.trim().parse::<i64>() {
                Ok(n) => Value::from(n),
                Err(_) => continue,
            },
            FieldKind::Number => match draft.text.trim().parse::<f64>() {
                Ok(n) => match serde_json::Number::from_f64(n) {
                    Some(num) => Value::Number(num),
                    None => continue,
                },
                Err(_) => continue,
            },
            FieldKind::Object => {
                let text = if draft.text.trim().is_empty() {
                    "{}"
                } else {
                    draft.text.trim()
                };
                match serde_json::from_str::<Value>(text) {
                    Ok(v) => v,
                    Err(_) => continue,
                }
            }
            FieldKind::Array => {
                let text = if draft.text.trim().is_empty() {
                    "[]"
                } else {
                    draft.text.trim()
                };
                match serde_json::from_str::<Value>(text) {
                    Ok(v) => v,
                    Err(_) => continue,
                }
            }
            FieldKind::Enum | FieldKind::String => Value::String(draft.text.clone()),
        };
        patch.insert(field.key.clone(), value);
    }

    if !errors.is_empty() {
        return Err(errors);
    }
    Ok(Value::Object(patch))
}

fn module_picker_label(data: &SnapshotData, module_id: &str) -> String {
    match data.module_title(module_id) {
        Some(title) => format!("{title} ({module_id})"),
        None => module_id.to_owned(),
    }
}

pub(crate) fn show(
    ui: &mut Ui<'_>,
    state: &mut SettingsState,
    data: &SnapshotData,
    failed_save: Option<&SaveRetryInfo<'_>>,
) -> Option<(String, Value)> {
    let mut cmd: Option<(String, Value)> = None;
    let t = ui.theme();

    // Appearance & display scale section.
    ui.column()
        .w_fill()
        .p(16)
        .gap(12)
        .bg_surface()
        .border(1, t.border)
        .rounded_lg()
        .children(|ui| {
            ui.row()
                .w_fill()
                .justify_between()
                .items_center()
                .gap(12)
                .children(|ui| {
                    ui.row().gap(10).items_center().children(|ui| {
                        ui.icon(IconName::Palette).size(18).text_color(t.accent);
                        ui.column().gap(2).children(|ui| {
                            ui.text("外观主题").font_semibold();
                            ui.text(format_args!(
                                "当前：{}。可切换为浅色、深色或跟随系统。",
                                theme_label(&data.theme)
                            ))
                            .text_sm()
                            .muted();
                        });
                    });
                    let mut current_theme = normalize_theme(&data.theme).to_owned();
                    let changed = ui.row().disabled(data.busy).children(|ui| {
                        ui.segmented(&mut current_theme)
                            .aria_label("外观主题")
                            .children(|group| {
                                group
                                    .item("system".to_owned(), "跟随系统")
                                    .icon(IconName::Monitor);
                                group.item("light".to_owned(), "浅色").icon(IconName::Sun);
                                group.item("dark".to_owned(), "深色").icon(IconName::Moon);
                            })
                    });
                    if changed && cmd.is_none() {
                        cmd = Some(("theme".to_owned(), json!({ "theme": current_theme })));
                    }
                });

            ui.separator();

            ui.row()
                .w_fill()
                .justify_between()
                .items_center()
                .gap(12)
                .children(|ui| {
                    ui.row().gap(10).items_center().children(|ui| {
                        ui.icon(IconName::Monitor).size(18).text_color(t.accent);
                        ui.column().gap(2).children(|ui| {
                            ui.text("界面缩放").font_semibold();
                            ui.text(format_args!(
                                "当前：{}。整体放大或缩小文字与按钮，立即生效。",
                                ui_scale_label(&data.ui_scale)
                            ))
                            .text_sm()
                            .muted();
                        });
                    });
                    let mut current_scale = normalize_ui_scale(&data.ui_scale).to_owned();
                    let scale_changed = ui.row().disabled(data.busy).children(|ui| {
                        ui.segmented(&mut current_scale)
                            .aria_label("界面缩放")
                            .children(|group| {
                                group.item("compact".to_owned(), "紧凑");
                                group.item("standard".to_owned(), "标准");
                                group.item("comfortable".to_owned(), "舒适");
                                group.item("large".to_owned(), "偏大");
                            })
                    });
                    if scale_changed && cmd.is_none() {
                        cmd = Some(("ui-scale".to_owned(), json!({ "uiScale": current_scale })));
                    }
                });
        });

    // Quick links matching GeneralSettingsView.
    ui.flow().w_fill().gap(8).children(|ui| {
        if ui
            .button("管理组件")
            .icon(IconName::Modules)
            .outline()
            .clicked()
            && cmd.is_none()
        {
            cmd = Some(("navigate".to_owned(), json!({ "id": "modules" })));
        }
        if ui
            .button("系统维护")
            .icon(IconName::Wrench)
            .outline()
            .clicked()
            && cmd.is_none()
        {
            cmd = Some(("navigate".to_owned(), json!({ "id": "system" })));
        }
        if ui
            .button("键盘快捷键")
            .icon(IconName::Keyboard)
            .outline()
            .clicked()
            && cmd.is_none()
        {
            cmd = Some(("navigate".to_owned(), json!({ "id": "shortcuts" })));
        }
        if ui
            .button("查看日志")
            .icon(IconName::FileText)
            .outline()
            .clicked()
            && cmd.is_none()
        {
            cmd = Some(("navigate".to_owned(), json!({ "id": "logs" })));
        }
    });

    // Module settings section.
    let selected = state.resolve_selected_module(data).map(ToOwned::to_owned);
    ui.column()
        .w_fill()
        .p(16)
        .gap(12)
        .bg_surface()
        .border(1, t.border)
        .rounded_lg()
        .children(|ui| {
            ui.row()
                .w_fill()
                .justify_between()
                .items_center()
                .gap(8)
                .children(|ui| {
                    ui.row().gap(10).items_center().children(|ui| {
                        ui.icon(IconName::Settings).size(18).text_color(t.accent);
                        ui.text("模块设置").font_semibold();
                    });
                    if let Some(module_id) = &selected
                        && ui
                            .button("加载设置")
                            .icon(IconName::Refresh)
                            .outline()
                            .disabled(data.busy)
                            .clicked()
                        && cmd.is_none()
                    {
                        cmd = Some(("settings.load".to_owned(), json!({ "id": module_id })));
                    }
                });

            if data.settings_modules.is_empty() {
                ui.empty("暂无可配置模块")
                    .icon(IconName::Settings)
                    .description("暂时没有可设置的功能组件。");
                return;
            }

            // Module picker chips.
            ui.flow().w_fill().gap(8).children(|ui| {
                for module_id in &data.settings_modules {
                    let is_selected = selected.as_deref() == Some(module_id.as_str());
                    let label = module_picker_label(data, module_id);
                    let clicked = ui.key(module_id, |ui| {
                        let btn = ui.button(&label).disabled(data.busy);
                        if is_selected {
                            btn.primary().clicked()
                        } else {
                            btn.outline().clicked()
                        }
                    });
                    if clicked && cmd.is_none() {
                        state.select_module(module_id.clone());
                        cmd = Some(("settings.load".to_owned(), json!({ "id": module_id })));
                    }
                }
            });

            ui.separator();

            let Some(module_id) = selected.clone() else {
                return;
            };
            let Some(settings) = data.module_settings.get(&module_id) else {
                ui.row()
                    .w_fill()
                    .justify_between()
                    .items_center()
                    .gap(8)
                    .children(|ui| {
                        ui.text("该组件的设置尚未加载。")
                            .text_sm()
                            .muted();
                        if ui
                            .button("立即加载")
                            .primary()
                            .disabled(data.busy)
                            .clicked()
                            && cmd.is_none()
                        {
                            cmd = Some(("settings.load".to_owned(), json!({ "id": module_id })));
                        }
                    });
                return;
            };

            state.sync_draft(&module_id, settings);

            ui.row()
                .w_fill()
                .justify_between()
                .items_center()
                .gap(8)
                .children(|ui| {
                    ui.flow().gap(8).children(|ui| {
                        if let Some(title) = data.module_title(&module_id) {
                            ui.text(title).font_semibold();
                        }
                        ui.text(&module_id).mono().font_medium().muted();
                        ui.badge(format_args!("版本 v{}", state.draft_revision))
                            .primary();
                        if !settings.fields.is_empty() {
                            ui.badge(format_args!("{} 项设置", settings.fields.len()));
                        } else {
                            ui.badge("高级设置");
                        }
                    });
                    let dirty_count = state.dirty_summaries(settings).len();
                    if dirty_count > 0 {
                        ui.badge(format_args!("{dirty_count} 项未保存")).warning();
                    } else {
                        ui.text("无未保存改动").text_sm().muted();
                    }
                });

            if let Some(latest_rev) = state.revision_conflict {
                ui.row()
                    .w_fill()
                    .justify_between()
                    .items_center()
                    .gap(8)
                    .children(|ui| {
                        ui.alert(format_args!(
                            "该设置已更新为 v{latest_rev}，建议先同步最新内容后再修改。"
                        ))
                        .warning();
                        if ui.button("同步最新").outline().clicked() {
                            state.load_from_snapshot(&module_id, settings);
                        }
                    });
            }

            let mut validation_errors: Vec<String> = Vec::new();
            if settings.fields.is_empty() {
                ui.field("高级设置")
                    .description("该组件支持直接编辑高级配置内容。")
                    .when_some(validate_raw_json(&state.draft_raw_json), |f, err| {
                        validation_errors.push(err.clone());
                        f.error(err)
                    })
                    .children(|ui| {
                        ui.textarea(&mut state.draft_raw_json)
                            .multiline(8)
                            .mono()
                            .no_wrap()
                            .w_fill()
                            .aria_label("高级设置")
                            .disabled(data.busy);
                    });
            } else {
                ui.column().w_fill().gap(10).children(|ui| {
                    for (index, field) in settings.fields.iter().enumerate() {
                        if index > 0 {
                            ui.container(Style::default().w_fill().h(1).bg(t.border));
                        }
                        let draft = state
                            .draft_fields
                            .entry(field.key.clone())
                            .or_insert_with(|| FieldDraft::from_schema(field));
                        let error = validate_field(field, draft);
                        if let Some(err) = &error {
                            validation_errors.push(err.clone());
                        }
                        let constraints = field.constraint_summary();
                        let desc = if !field.description.is_empty() && !constraints.is_empty() {
                            Some(format!("{}（{}）", field.description, constraints))
                        } else if !field.description.is_empty() {
                            Some(field.description.clone())
                        } else if !constraints.is_empty() {
                            Some(constraints)
                        } else {
                            None
                        };

                        ui.key(&field.key, |ui| {
                            ui.row().w_fill().gap(12).items_start().children(|ui| {
                                ui.column().w(210).gap(2).children(|ui| {
                                    ui.flow().gap(6).children(|ui| {
                                        ui.text(&field.label).font_medium();
                                        if field.required {
                                            ui.text("*").font_bold().text_color(t.danger);
                                        }
                                        ui.badge(field.kind.label());
                                    });
                                    ui.text(&field.key).text_sm().mono().muted();
                                    if let Some(d) = &desc {
                                        ui.text(d).text_sm().muted().w_fill();
                                    }
                                    if draft.is_dirty(field) {
                                        ui.text("已修改").text_sm().text_color(t.accent);
                                    }
                                });
                                ui.column().w_fill().gap(4).children(|ui| {
                                    match field.kind {
                                        FieldKind::Boolean => {
                                            let switch_label = if draft.bool_value {
                                                "已开启"
                                            } else {
                                                "已关闭"
                                            };
                                            ui.switch(&mut draft.bool_value, switch_label)
                                                .aria_label(&field.label)
                                                .disabled(field.read_only || data.busy);
                                        }
                                        FieldKind::Enum => {
                                            let options: Vec<(String, String)> = field
                                                .options
                                                .iter()
                                                .map(|opt| (opt.clone(), opt.clone()))
                                                .collect();
                                            ui.select(&mut draft.text, &options)
                                                .w_fill()
                                                .aria_label(&field.label)
                                                .disabled(field.read_only || data.busy);
                                        }
                                        FieldKind::Object | FieldKind::Array => {
                                            ui.textarea(&mut draft.text)
                                                .multiline(4)
                                                .mono()
                                                .no_wrap()
                                                .w_fill()
                                                .aria_label(&field.label)
                                                .when(field.read_only, |i| i.read_only())
                                                .disabled(data.busy);
                                        }
                                        FieldKind::Integer | FieldKind::Number => {
                                            ui.text_input(&mut draft.text)
                                                .mono()
                                                .w_fill()
                                                .aria_label(&field.label)
                                                .when(field.read_only, |i| i.read_only())
                                                .disabled(data.busy);
                                        }
                                        FieldKind::String => {
                                            ui.text_input(&mut draft.text)
                                                .w_fill()
                                                .aria_label(&field.label)
                                                .when(field.read_only, |i| i.read_only())
                                                .disabled(data.busy);
                                        }
                                    }
                                    if let Some(err) = &error {
                                        ui.text(err).text_sm().text_color(t.danger).w_fill();
                                    }
                                });
                            });
                        });
                    }
                });
            }

            ui.separator();

            let summaries = state.dirty_summaries(settings);
            let dirty = !summaries.is_empty();
            let has_errors = !validation_errors.is_empty();

            if let Some(save_err) = failed_save.filter(|f| f.module_id == module_id.as_str()) {
                ui.row()
                    .w_fill()
                    .px(10)
                    .py(8)
                    .justify_between()
                    .items_center()
                    .gap(10)
                    .bg_muted()
                    .border(1, t.danger)
                    .rounded_md()
                    .children(|ui| {
                        ui.row().gap(8).items_start().w_fill().children(|ui| {
                            ui.icon(IconName::Error).size(15).text_color(t.danger);
                            ui.column().w_fill().gap(2).children(|ui| {
                                ui.text("保存失败，你修改的内容已保留")
                                    .text_sm()
                                    .font_semibold()
                                    .text_color(t.danger);
                                ui.text(save_err.error).text_sm().muted().w_fill();
                            });
                        });
                        if ui
                            .button("重试保存")
                            .icon(IconName::Refresh)
                            .danger()
                            .disabled(!dirty || has_errors || data.busy)
                            .clicked()
                            && cmd.is_none()
                            && let Ok(payload) = state.build_save_payload(&module_id, settings)
                        {
                            cmd = Some(("settings.save".to_owned(), payload));
                        }
                    });
            }

            if dirty {
                ui.column()
                    .w_fill()
                    .p(8)
                    .gap(2)
                    .bg_muted()
                    .rounded_md()
                    .children(|ui| {
                        ui.text(format_args!("已修改项（{}）", summaries.len()))
                            .text_sm()
                            .font_medium();
                        for line in &summaries {
                            ui.text(line).text_sm().mono().muted().w_fill();
                        }
                    });
            }

            ui.row()
                .w_fill()
                .justify_between()
                .items_center()
                .gap(8)
                .children(|ui| {
                    if has_errors {
                        ui.text(format_args!(
                            "有 {} 项填写有误，请修改后再保存。",
                            validation_errors.len()
                        ))
                        .text_sm()
                        .text_color(t.danger);
                    } else {
                        ui.text(if dirty {
                            "点击“保存设置”立即生效。"
                        } else {
                            "所有设置均为最新。"
                        })
                        .text_sm()
                        .muted();
                    }
                    ui.row().gap(8).items_center().children(|ui| {
                        if ui
                            .button("放弃修改")
                            .outline()
                            .disabled(!dirty || data.busy)
                            .clicked()
                        {
                            state.load_from_snapshot(&module_id, settings);
                        }
                        if ui
                            .button("保存设置")
                            .icon(IconName::Save)
                            .primary()
                            .disabled(!dirty || has_errors || data.busy)
                            .clicked()
                            && cmd.is_none()
                            && let Ok(payload) = state.build_save_payload(&module_id, settings)
                        {
                            cmd = Some(("settings.save".to_owned(), payload));
                        }
                    });
                });
        });

    // Per-module keyboard shortcuts section (links to shortcut center; displays real entries when provided).
    ui.column()
        .w_fill()
        .p(16)
        .gap(12)
        .bg_surface()
        .border(1, t.border)
        .rounded_lg()
        .children(|ui| {
            ui.row()
                .w_fill()
                .justify_between()
                .items_center()
                .gap(12)
                .children(|ui| {
                    ui.row().gap(10).items_center().children(|ui| {
                        ui.icon(IconName::Keyboard).size(18).text_color(t.accent);
                        ui.column().gap(2).children(|ui| {
                            ui.text("组件快捷键").font_semibold();
                            ui.text("可在快捷键设置中统一查看和修改快捷键。")
                                .text_sm()
                                .muted();
                        });
                    });
                    if ui
                        .button("打开快捷键中心")
                        .icon(IconName::ExternalLink)
                        .outline()
                        .clicked()
                        && cmd.is_none()
                    {
                        cmd = Some(("navigate".to_owned(), json!({ "id": "shortcuts" })));
                    }
                });

            if let Some(module_id) = &selected {
                let hotkeys = data.hotkeys_for_module(module_id);
                if !hotkeys.is_empty() {
                    let has_conflict = hotkeys.iter().any(|h| h.is_conflict() && !h.disabled);
                    if has_conflict {
                        ui.alert("检测到该模块存在冲突快捷键，请前往快捷键中心调整。")
                            .warning();
                    }
                    ui.column()
                        .w_fill()
                        .bg_muted()
                        .rounded_md()
                        .children(|ui| {
                            for (idx, hk) in hotkeys.iter().enumerate() {
                                if idx > 0 {
                                    ui.container(Style::default().w_fill().h(1).bg(t.border));
                                }
                                let key = if hk.id.is_empty() {
                                    hk.command_id.as_str()
                                } else {
                                    hk.id.as_str()
                                };
                                ui.key(key, |ui| {
                                    ui.column().w_fill().px(10).py(7).gap(3).children(|ui| {
                                        ui.row()
                                            .w_fill()
                                            .justify_between()
                                            .items_center()
                                            .gap(8)
                                            .children(|ui| {
                                                ui.flow().gap(6).children(|ui| {
                                                    ui.text(if hk.command_id.is_empty() {
                                                        &hk.id
                                                    } else {
                                                        &hk.command_id
                                                    })
                                                    .text_sm()
                                                    .font_medium()
                                                    .mono();
                                                    if !hk.state.is_empty() {
                                                        ui.badge(state_label(&hk.state))
                                                            .tone(state_tone(&hk.state));
                                                    }
                                                    if hk.disabled {
                                                        ui.badge("已禁用");
                                                    }
                                                    if let Some(scope) = &hk.scope {
                                                        ui.badge(scope);
                                                    }
                                                });
                                                if hk.gesture.is_empty() {
                                                    ui.text("未绑定").text_sm().muted();
                                                } else {
                                                    ui.kbd(&hk.gesture);
                                                }
                                            });
                                        if let Some(msg) = &hk.message {
                                            ui.text(msg).text_sm().muted().w_fill();
                                        }
                                        if let Some(default_gesture) = &hk.default_gesture
                                            && *default_gesture != hk.gesture
                                        {
                                            ui.text(format_args!("默认：{default_gesture}"))
                                                .text_sm()
                                                .muted();
                                        }
                                    });
                                });
                            }
                        });
                }
            }
        });

    cmd
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_settings() -> ModuleSettingsData {
        ModuleSettingsData {
            revision: 4,
            fields: vec![
                SchemaField {
                    key: "enabled".into(),
                    label: "启用".into(),
                    description: String::new(),
                    kind: FieldKind::Boolean,
                    options: Vec::new(),
                    default_text: "false".into(),
                    default_bool: false,
                    read_only: false,
                    required: false,
                    minimum: None,
                    maximum: None,
                    min_length: None,
                    max_length: None,
                    constant_value: None,
                },
                SchemaField {
                    key: "port".into(),
                    label: "端口".into(),
                    description: String::new(),
                    kind: FieldKind::Integer,
                    options: Vec::new(),
                    default_text: "8080".into(),
                    default_bool: false,
                    read_only: false,
                    required: true,
                    minimum: Some(1.0),
                    maximum: Some(65535.0),
                    min_length: None,
                    max_length: None,
                    constant_value: None,
                },
                SchemaField {
                    key: "name".into(),
                    label: "名称".into(),
                    description: String::new(),
                    kind: FieldKind::String,
                    options: Vec::new(),
                    default_text: "default".into(),
                    default_bool: false,
                    read_only: false,
                    required: false,
                    minimum: None,
                    maximum: None,
                    min_length: Some(3),
                    max_length: Some(10),
                    constant_value: None,
                },
            ],
            raw_json: "{}".into(),
        }
    }

    #[test]
    fn builds_minimal_typed_patch_for_dirty_fields_only() {
        let settings = sample_settings();
        let mut drafts = BTreeMap::new();
        for f in &settings.fields {
            drafts.insert(f.key.clone(), FieldDraft::from_schema(f));
        }
        drafts.get_mut("enabled").unwrap().bool_value = true;
        let patch = build_settings_patch(&settings, &drafts, "{}").unwrap();
        assert_eq!(patch, json!({ "enabled": true }));
    }

    #[test]
    fn rejects_out_of_range_integer_length_and_invalid_json() {
        let settings = sample_settings();
        let mut drafts = BTreeMap::new();
        for f in &settings.fields {
            drafts.insert(f.key.clone(), FieldDraft::from_schema(f));
        }
        drafts.get_mut("port").unwrap().text = "70000".into();
        drafts.get_mut("name").unwrap().text = "ab".into();
        let errs = build_settings_patch(&settings, &drafts, "{}").unwrap_err();
        assert!(errs.iter().any(|e| e.contains("不能大于 65535")));
        assert!(errs.iter().any(|e| e.contains("不能少于 3 个字符")));

        drafts.get_mut("port").unwrap().text = "8080".into();
        drafts.get_mut("name").unwrap().text = "abcdefghijk".into();
        let errs = build_settings_patch(&settings, &drafts, "{}").unwrap_err();
        assert!(errs.iter().any(|e| e.contains("不能超过 10 个字符")));

        let raw_settings = ModuleSettingsData {
            revision: 1,
            fields: Vec::new(),
            raw_json: "{}".into(),
        };
        assert!(build_settings_patch(&raw_settings, &BTreeMap::new(), "[1, 2]").is_err());
        assert_eq!(
            build_settings_patch(&raw_settings, &BTreeMap::new(), r#"{"k": 1}"#).unwrap(),
            json!({"k": 1})
        );
    }
}
