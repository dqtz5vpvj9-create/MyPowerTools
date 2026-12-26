use cpui::{IconName, Key, Shortcut, Tone, Ui};
use serde_json::{Value, json};

use crate::model::{
    CMD_CANCEL, CMD_COMMANDS_SAVE, CMD_COMMANDS_VALIDATE, CMD_EXTERNAL_EDITOR_OPEN,
    CMD_HISTORY_CLEAR, CMD_HISTORY_OPEN, CMD_OUTPUT_POLL, CMD_RERUN, CMD_RUN, CMD_SETTINGS_SAVE,
    CMD_WORKSPACE_LOAD, MAX_HISTORY_RETENTION, MIN_HISTORY_RETENTION, RemoteCommandDefinition,
    RemoteCommandHistoryItem, RemoteCommandsSettings, is_valid_host, matches_history_command,
    parse_known_hosts, push_unique_host, read_bool_ci, read_str_ci,
};

const CONFIRM_RUN_DIALOG: &str = "rc_confirm_run";
const CLEAR_HISTORY_DIALOG: &str = "rc_clear_history";
const MISSING_HOST_NOTICE: &str = "请先添加并保存至少一个 SSH 主机。";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tab {
    Workspace,
    Yaml,
    Settings,
}

#[derive(Debug, Clone)]
struct LastRunView {
    command_id: String,
    label: String,
    command: String,
    command_type: String,
    host: String,
    input1: String,
    input2: String,
    second_input_enabled: bool,
    summary: String,
}

impl LastRunView {
    fn from_json(value: &Value) -> Option<Self> {
        let obj = value.as_object()?;
        let command_id = read_str_ci(obj, &["commandId"])?.to_owned();
        if command_id.is_empty() {
            return None;
        }
        let label = read_str_ci(obj, &["label"]).unwrap_or(&command_id).to_owned();
        let command = read_str_ci(obj, &["command"]).unwrap_or("").to_owned();
        let command_type = read_str_ci(obj, &["type"]).unwrap_or("shell").to_owned();
        let host = read_str_ci(obj, &["host"]).unwrap_or("").to_owned();
        let input1 = read_str_ci(obj, &["input1"]).unwrap_or("").to_owned();
        let input2 = read_str_ci(obj, &["input2"]).unwrap_or("").to_owned();
        let second_input_enabled = read_bool_ci(obj, &["secondInputEnabled"]).unwrap_or(false);
        let summary = read_str_ci(obj, &["summary"])
            .map(str::to_owned)
            .unwrap_or_else(|| {
                let target = if host.is_empty() || command_type.eq_ignore_ascii_case("py") {
                    "本地"
                } else {
                    host.as_str()
                };
                format!("重跑 {label} · {target} · 使用上次输入")
            });
        Some(Self {
            command_id,
            label,
            command,
            command_type,
            host,
            input1,
            input2,
            second_input_enabled,
            summary,
        })
    }
}

#[derive(Debug, Clone)]
struct PendingRunConfirm {
    is_rerun: bool,
    command_id: String,
    label: String,
    command_text: String,
    host: String,
    input1: String,
    input2: String,
    second_input_enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SettingsSaveDraft {
    hosts: Vec<String>,
    default_host: String,
    external_editor: String,
    history_retention: i64,
    two_pane: bool,
}

enum UiAction {
    Emit(String, Value),
    RequestRunSelected,
    RequestRerun,
    ClearOutput,
    CopyOutput,
    OpenClearHistoryDialog,
    OpenYamlTab,
    OpenSettingsTab,
    LoadHistoryItem(usize),
    RunHistoryItem(usize),
    AddHost,
    RemoveHost(usize),
    SetDefaultHost(String),
    SaveSettings,
    ResetSettingsDraft,
    ValidateYaml,
    SaveYaml,
    RevertYaml,
}

pub struct Page {
    initial_query_sent: bool,
    last_snapshot: Value,
    active_tab: Tab,
    history_pane_width: f32,

    commands: Vec<RemoteCommandDefinition>,
    commands_yaml_source: String,
    host_options: Vec<String>,
    selected_command_id: String,
    host: String,
    last_user_host: String,

    input1: String,
    input2: String,
    second_input_visible: bool,
    output: String,
    output_truncated: bool,
    output_exit_code: Option<i64>,
    output_duration_ms: u64,

    status_kind: String,
    status_text: String,
    busy: bool,
    active_job_id: String,
    host_error: Option<String>,
    local_notice: Option<String>,

    history: Vec<RemoteCommandHistoryItem>,
    history_search: String,
    history_load_failed: bool,
    history_error: Option<String>,

    last_run: Option<LastRunView>,
    pending_confirm: Option<PendingRunConfirm>,
    open_confirm_dialog: bool,
    open_clear_dialog: bool,

    yaml_snapshot: String,
    yaml_draft: String,
    yaml_dirty: bool,
    yaml_error: Option<String>,
    yaml_valid_message: Option<String>,
    pending_yaml_save: Option<String>,
    pending_yaml_validate: Option<String>,

    settings_snapshot: RemoteCommandsSettings,
    settings_initialized: bool,
    settings_load_failed: bool,
    settings_error: Option<String>,
    settings_hosts: Vec<String>,
    settings_default_host: String,
    settings_editor: String,
    settings_retention: String,
    settings_two_pane: bool,
    new_host_input: String,
    settings_dirty: bool,
    settings_validation_error: Option<String>,
    pending_settings_save: Option<SettingsSaveDraft>,
}

impl Default for Page {
    fn default() -> Self {
        Self {
            initial_query_sent: false,
            last_snapshot: Value::Null,
            active_tab: Tab::Workspace,
            history_pane_width: 340.0,
            commands: Vec::new(),
            commands_yaml_source: String::new(),
            host_options: Vec::new(),
            selected_command_id: String::new(),
            host: String::new(),
            last_user_host: String::new(),
            input1: String::new(),
            input2: String::new(),
            second_input_visible: false,
            output: String::new(),
            output_truncated: false,
            output_exit_code: None,
            output_duration_ms: 0,
            status_kind: "idle".to_owned(),
            status_text: "空闲".to_owned(),
            busy: false,
            active_job_id: String::new(),
            host_error: None,
            local_notice: None,
            history: Vec::new(),
            history_search: String::new(),
            history_load_failed: false,
            history_error: None,
            last_run: None,
            pending_confirm: None,
            open_confirm_dialog: false,
            open_clear_dialog: false,
            yaml_snapshot: String::new(),
            yaml_draft: String::new(),
            yaml_dirty: false,
            yaml_error: None,
            yaml_valid_message: None,
            pending_yaml_save: None,
            pending_yaml_validate: None,
            settings_snapshot: RemoteCommandsSettings {
                default_host: String::new(),
                external_editor: String::new(),
                two_pane: false,
                history_retention: 500,
                last_host: String::new(),
                last_command_index: 0,
                known_hosts: String::new(),
            },
            settings_initialized: false,
            settings_load_failed: false,
            settings_error: None,
            settings_hosts: Vec::new(),
            settings_default_host: String::new(),
            settings_editor: String::new(),
            settings_retention: "500".to_owned(),
            settings_two_pane: false,
            new_host_input: String::new(),
            settings_dirty: false,
            settings_validation_error: None,
            pending_settings_save: None,
        }
    }
}

impl Page {
    pub fn show(
        &mut self,
        ui: &mut Ui<'_>,
        snapshot: &serde_json::Value,
    ) -> Option<(String, serde_json::Value)> {
        if self.last_snapshot != *snapshot {
            self.sync_from_snapshot(snapshot);
            self.last_snapshot = snapshot.clone();
        }

        let mut pending_emit: Option<(String, Value)> = None;
        if !self.initial_query_sent && snapshot_is_initial_empty(snapshot) {
            self.initial_query_sent = true;
            pending_emit = Some((CMD_WORKSPACE_LOAD.to_owned(), json!({})));
        }

        if self.open_confirm_dialog {
            self.open_confirm_dialog = false;
            ui.open_dialog(CONFIRM_RUN_DIALOG);
        }
        if self.open_clear_dialog {
            self.open_clear_dialog = false;
            ui.open_dialog(CLEAR_HISTORY_DIALOG);
        }

        let dialogs_open = ui.is_dialog_open(CONFIRM_RUN_DIALOG)
            || ui.is_dialog_open(CLEAR_HISTORY_DIALOG);
        let mut actions: Vec<UiAction> = Vec::new();

        if !dialogs_open {
            if ui.shortcut_pressed(Shortcut::command(Key::Enter).shift()) {
                actions.push(UiAction::RequestRerun);
            } else if ui.shortcut_pressed(Shortcut::command(Key::Enter)) {
                actions.push(UiAction::RequestRunSelected);
            } else if ui.shortcut_pressed(Shortcut::command(Key::Escape)) && self.busy {
                actions.push(UiAction::Emit(CMD_CANCEL.to_owned(), json!({})));
            }
        }

        let selected_cmd = self.selected_command().cloned();
        let uses_remote_host = selected_cmd
            .as_ref()
            .is_some_and(RemoteCommandDefinition::uses_remote_host);
        let fixed_host = selected_cmd
            .as_ref()
            .map(|c| c.host.trim().to_owned())
            .filter(|h| !h.is_empty());
        let host_hint = if !uses_remote_host {
            "本地文本转换，不使用 SSH".to_owned()
        } else if let Some(ref fh) = fixed_host {
            format!("固定主机：{fh}")
        } else {
            "仅支持选择已在「主机与设置」中配置的 SSH 主机".to_owned()
        };

        let command_options: Vec<(String, String)> = self
            .commands
            .iter()
            .map(|c| {
                let tag = if c.uses_remote_host() { "SSH" } else { "本地" };
                (c.id.clone(), format!("[{tag}] {}", c.label))
            })
            .collect();
        let host_options: Vec<(String, String)> = self
            .host_options
            .iter()
            .map(|h| (h.clone(), h.clone()))
            .collect();

        let previous_cmd_id = self.selected_command_id.clone();
        let previous_host = self.host.clone();
        let can_run = !self.busy && selected_cmd.is_some();
        let can_rerun = !self.busy && self.last_run.is_some();
        let rerun_tooltip = self
            .last_run
            .as_ref()
            .map(|l| l.summary.clone())
            .unwrap_or_else(|| "尚未运行命令".to_owned());

        let tabs: [(Tab, &str); 3] = [
            (Tab::Workspace, "工作台"),
            (Tab::Yaml, "YAML 编辑"),
            (Tab::Settings, "主机与设置"),
        ];

        ui.column().fill().p(10).gap(8).children(|ui| {
            // Compact toolbar row 1: primary selection & execution controls.
            ui.row().w_fill().gap(8).items_center().children(|ui| {
                ui.text("命令").text_sm().muted();
                if command_options.is_empty() {
                    ui.text("暂无命令").text_sm().muted().w(220);
                } else {
                    let cmd_tip = selected_cmd
                        .as_ref()
                        .map(|c| c.description.as_str())
                        .unwrap_or("");
                    ui.select(&mut self.selected_command_id, &command_options)
                        .w(280)
                        .small()
                        .disabled(self.busy)
                        .when(!cmd_tip.is_empty(), |el| el.tooltip(cmd_tip));
                }

                ui.text("主机").text_sm().muted();
                if !uses_remote_host {
                    ui.badge("本地执行").tone(Tone::Neutral);
                } else if let Some(ref fh) = fixed_host {
                    ui.badge(format!("固定: {fh}")).tone(Tone::Neutral);
                } else if !host_options.is_empty() {
                    ui.select(&mut self.host, &host_options)
                        .w(150)
                        .small()
                        .disabled(self.busy)
                        .tooltip(&host_hint);
                } else if ui
                    .button("配置主机")
                    .outline()
                    .small()
                    .tooltip("前往「主机与设置」添加 SSH 主机")
                    .clicked()
                {
                    actions.push(UiAction::OpenSettingsTab);
                }

                if ui
                    .button("运行")
                    .primary()
                    .small()
                    .loading(self.busy)
                    .disabled(!can_run)
                    .tooltip("执行当前命令 (Ctrl/Cmd+Enter)")
                    .clicked()
                {
                    actions.push(UiAction::RequestRunSelected);
                }

                if ui
                    .button("取消")
                    .danger()
                    .small()
                    .disabled(!self.busy)
                    .tooltip("取消正在执行的命令 (Ctrl/Cmd+Esc)")
                    .clicked()
                {
                    actions.push(UiAction::Emit(CMD_CANCEL.to_owned(), json!({})));
                }

                ui.spacer();

                if ui
                    .button("刷新")
                    .icon(IconName::Refresh)
                    .ghost()
                    .small()
                    .disabled(self.busy)
                    .tooltip("从本地数据目录重新读取目录、设置与历史")
                    .clicked()
                {
                    actions.push(UiAction::Emit(CMD_WORKSPACE_LOAD.to_owned(), json!({})));
                }
            });

            // Compact toolbar row 2: secondary actions, mode tabs & status pill.
            ui.row().w_fill().gap(8).items_center().children(|ui| {
                ui.tabs(&mut self.active_tab, &tabs).line();
                ui.spacer();

                if ui
                    .button("重跑")
                    .outline()
                    .small()
                    .disabled(!can_rerun)
                    .tooltip(&rerun_tooltip)
                    .clicked()
                {
                    actions.push(UiAction::RequestRerun);
                }
                if ui
                    .button("复制输出")
                    .outline()
                    .small()
                    .disabled(self.output.is_empty())
                    .clicked()
                {
                    actions.push(UiAction::CopyOutput);
                }
                if ui
                    .button("清空输出")
                    .ghost()
                    .small()
                    .disabled(self.busy || self.output.is_empty())
                    .clicked()
                {
                    actions.push(UiAction::ClearOutput);
                }
                if ui.button("编辑 YAML").ghost().small().clicked() {
                    actions.push(UiAction::OpenYamlTab);
                }
                if ui.button("主机与设置").ghost().small().clicked() {
                    actions.push(UiAction::OpenSettingsTab);
                }

                if self.busy {
                    ui.spinner();
                }
                let badge_text = match self.status_kind.as_str() {
                    "running" => "执行中",
                    "complete" => "已完成",
                    "error" => "异常",
                    _ => "空闲",
                };
                match self.status_kind.as_str() {
                    "running" => {
                        ui.badge(badge_text).primary();
                    }
                    "complete" => {
                        ui.badge(badge_text).success();
                    }
                    "error" => {
                        ui.badge(badge_text).danger();
                    }
                    _ => {
                        ui.badge(badge_text).tone(Tone::Neutral);
                    }
                }
            });

            if let Some(ref err) = self.host_error {
                ui.alert(err.as_str()).danger().title("操作失败");
            } else if let Some(ref notice) = self.local_notice {
                ui.alert(notice.as_str()).warning();
            }

            // Main tab body.
            match self.active_tab {
                Tab::Workspace => {
                    let input1_label = selected_cmd
                        .as_ref()
                        .map(|c| c.input1_label.as_str())
                        .unwrap_or("主输入");
                    let input1_placeholder = selected_cmd
                        .as_ref()
                        .map(|c| c.input1_placeholder.as_str())
                        .unwrap_or("粘贴或输入命令内容...");
                    let input2_label = selected_cmd
                        .as_ref()
                        .map(|c| c.input2_label.as_str())
                        .unwrap_or("附加输入");
                    let input2_placeholder = selected_cmd
                        .as_ref()
                        .map(|c| c.input2_placeholder.as_str())
                        .unwrap_or("可选的第二输入...");

                    let needle = self.history_search.trim().to_ascii_lowercase();
                    let filtered_indices: Vec<usize> = self
                        .history
                        .iter()
                        .enumerate()
                        .filter(|(_, item)| {
                            if needle.is_empty() {
                                return true;
                            }
                            item.label.to_ascii_lowercase().contains(&needle)
                                || item.command.to_ascii_lowercase().contains(&needle)
                                || item.output.to_ascii_lowercase().contains(&needle)
                                || item.host.to_ascii_lowercase().contains(&needle)
                        })
                        .map(|(idx, _)| idx)
                        .collect();

                    let mut history_width = self.history_pane_width;
                    let history_count = self.history.len();
                    let filtered_len = filtered_indices.len();
                    let busy = self.busy;
                    let history_load_failed = self.history_load_failed;
                    let history_error = self.history_error.clone();
                    let output_truncated = self.output_truncated;
                    let output_exit_code = self.output_exit_code;
                    let output_duration_ms = self.output_duration_ms;
                    let active_job_id = self.active_job_id.clone();

                    ui.resizable(&mut history_width)
                        .size_second()
                        .min(260)
                        .max(460)
                        .first(|ui| {
                            ui.card().h_fill().p(10).gap(6).children(|ui| {
                                ui.row().w_fill().gap(10).items_center().children(|ui| {
                                    ui.text(input1_label).text_sm().font_medium();
                                    ui.checkbox(&mut self.second_input_visible, "第二输入");
                                    ui.spacer();
                                    if ui
                                        .button("外部编辑器")
                                        .ghost()
                                        .small()
                                        .disabled(busy)
                                        .tooltip("使用设置中的外部编辑器打开 commands.yaml")
                                        .clicked()
                                    {
                                        actions.push(UiAction::Emit(
                                            CMD_EXTERNAL_EDITOR_OPEN.to_owned(),
                                            json!({ "approved": true }),
                                        ));
                                    }
                                });

                                ui.textarea(&mut self.input1)
                                    .multiline(5)
                                    .mono()
                                    .w_fill()
                                    .placeholder(input1_placeholder);

                                if self.second_input_visible {
                                    ui.text(input2_label).text_sm().muted();
                                    ui.textarea(&mut self.input2)
                                        .multiline(3)
                                        .mono()
                                        .w_fill()
                                        .placeholder(input2_placeholder);
                                }

                                ui.row().w_fill().gap(8).items_center().children(|ui| {
                                    ui.text("命令输出").text_sm().font_medium();
                                    if output_truncated {
                                        ui.badge("输出已截断").warning();
                                    }
                                    if let Some(code) = output_exit_code {
                                        if code == 0 {
                                            ui.badge("退出码 0").success();
                                        } else {
                                            ui.badge(format!("退出码 {code}")).danger();
                                        }
                                    }
                                    if output_duration_ms > 0 {
                                        ui.text(format!("{output_duration_ms} ms"))
                                            .text_sm()
                                            .muted();
                                    }
                                    ui.spacer();
                                    if busy && !active_job_id.is_empty() && ui
                                        .button("获取输出")
                                        .ghost()
                                        .small()
                                        .clicked()
                                    {
                                        actions.push(UiAction::Emit(
                                            CMD_OUTPUT_POLL.to_owned(),
                                            json!({}),
                                        ));
                                    }
                                    if ui
                                        .button("复制")
                                        .ghost()
                                        .small()
                                        .disabled(self.output.is_empty())
                                        .clicked()
                                    {
                                        actions.push(UiAction::CopyOutput);
                                    }
                                });

                                ui.textarea(&mut self.output)
                                    .multiline(8)
                                    .mono()
                                    .no_wrap()
                                    .read_only()
                                    .w_fill()
                                    .h_fill()
                                    .placeholder("命令输出将显示在这里...");
                            });
                        })
                        .second(|ui| {
                            ui.card().h_fill().p(10).gap(6).children(|ui| {
                                ui.row().w_fill().gap(6).items_center().children(|ui| {
                                    ui.text("执行历史").font_semibold();
                                    ui.badge(format!("{filtered_len}/{history_count}"))
                                        .tone(Tone::Neutral);
                                    ui.spacer();
                                });

                                ui.text_input(&mut self.history_search)
                                    .placeholder("搜索历史（名称 / 命令 / 主机 / 输出）")
                                    .icon(IconName::Search)
                                    .clearable()
                                    .small()
                                    .w_fill();

                                if history_load_failed {
                                    let msg = history_error.as_deref().unwrap_or(
                                        "history.json 无法读取，原文件已保留，清空前不会覆盖。",
                                    );
                                    ui.alert(msg).warning();
                                }

                                if filtered_indices.is_empty() {
                                    let title = if history_count == 0 {
                                        "暂无执行历史"
                                    } else {
                                        "没有匹配的历史记录"
                                    };
                                    let desc = if history_count == 0 {
                                        "成功运行的命令会自动记录在此处。"
                                    } else {
                                        "请尝试调整搜索关键词。"
                                    };
                                    ui.empty(title)
                                        .icon(IconName::Folder)
                                        .description(desc);
                                } else {
                                    let history_ref = &self.history;
                                    ui.list(filtered_indices.len())
                                        .estimated_row_height(74)
                                        .h_fill()
                                        .row_key(|row| filtered_indices[row])
                                        .show(|ui, row| {
                                            let idx = filtered_indices[row];
                                            let item = &history_ref[idx];
                                            ui.column()
                                                .w_fill()
                                                .p(8)
                                                .gap(4)
                                                .bordered()
                                                .rounded_md()
                                                .bg_surface()
                                                .children(|ui| {
                                                    ui.row()
                                                        .w_fill()
                                                        .gap(6)
                                                        .items_center()
                                                        .children(|ui| {
                                                            ui.text(&item.timestamp)
                                                                .text_sm()
                                                                .muted();
                                                            if !item.host.is_empty()
                                                                && !item
                                                                    .command_type
                                                                    .eq_ignore_ascii_case("py")
                                                            {
                                                                ui.badge(&item.host)
                                                                    .tone(Tone::Neutral);
                                                            } else {
                                                                ui.badge("本地")
                                                                    .tone(Tone::Neutral);
                                                            }
                                                            ui.spacer();
                                                            if ui
                                                                .button("载入")
                                                                .outline()
                                                                .small()
                                                                .tooltip("恢复命令、主机与输入")
                                                                .clicked()
                                                            {
                                                                actions.push(
                                                                    UiAction::LoadHistoryItem(idx),
                                                                );
                                                            }
                                                            if ui
                                                                .button("运行")
                                                                .primary()
                                                                .small()
                                                                .disabled(busy)
                                                                .tooltip("恢复并运行该历史记录")
                                                                .clicked()
                                                            {
                                                                actions.push(
                                                                    UiAction::RunHistoryItem(idx),
                                                                );
                                                            }
                                                        });
                                                    ui.text(&item.label)
                                                        .font_semibold()
                                                        .truncate()
                                                        .w_fill();
                                                    if !item.output.is_empty() {
                                                        ui.text(&item.output)
                                                            .text_sm()
                                                            .muted()
                                                            .line_clamp(2)
                                                            .w_fill();
                                                    }
                                                });
                                        });
                                }

                                if ui
                                    .button("清空历史")
                                    .icon(IconName::Trash)
                                    .outline()
                                    .small()
                                    .w_fill()
                                    .disabled(history_count == 0 && !history_load_failed)
                                    .clicked()
                                {
                                    actions.push(UiAction::OpenClearHistoryDialog);
                                }
                            });
                        });
                    self.history_pane_width = history_width;
                }
                Tab::Yaml => {
                    ui.card().fill().p(12).gap(8).children(|ui| {
                        ui.row().w_fill().gap(8).items_center().children(|ui| {
                            ui.text("commands.yaml 编辑器").font_semibold();
                            if !self.commands_yaml_source.is_empty() {
                                ui.badge(&self.commands_yaml_source).tone(Tone::Neutral);
                            }
                            if self.yaml_dirty {
                                ui.badge("未保存").warning();
                            } else {
                                ui.badge("已同步").success();
                            }
                            ui.spacer();
                            if ui.button("校验").outline().small().clicked() {
                                actions.push(UiAction::ValidateYaml);
                            }
                            if ui
                                .button("放弃修改")
                                .ghost()
                                .small()
                                .disabled(!self.yaml_dirty)
                                .clicked()
                            {
                                actions.push(UiAction::RevertYaml);
                            }
                            if ui
                                .button("保存 YAML")
                                .icon(IconName::Check)
                                .primary()
                                .small()
                                .disabled(self.busy)
                                .clicked()
                            {
                                actions.push(UiAction::SaveYaml);
                            }
                        });

                        ui.text(
                            "必填：id、label、command、type（shell 或 py）。可选：host、description、input1_label、input1_placeholder、input2_label、input2_placeholder、show_second_input。",
                        )
                        .text_sm()
                        .muted();

                        if let Some(ref err) = self.yaml_error {
                            ui.alert(err.as_str()).danger().title("YAML 校验未通过");
                        } else if let Some(ref msg) = self.yaml_valid_message {
                            ui.alert(msg.as_str()).success();
                        }

                        if ui
                            .textarea(&mut self.yaml_draft)
                            .multiline(18)
                            .mono()
                            .no_wrap()
                            .w_fill()
                            .h_fill()
                            .changed()
                        {
                            self.yaml_dirty = self.yaml_draft != self.yaml_snapshot;
                            self.yaml_valid_message = None;
                        }
                    });
                }
                Tab::Settings => {
                    let settings_host_options: Vec<(String, String)> = self
                        .settings_hosts
                        .iter()
                        .map(|h| (h.clone(), h.clone()))
                        .collect();

                    ui.scroll().fill().gap(10).children(|ui| {
                        if self.settings_load_failed {
                            let msg = self.settings_error.as_deref().unwrap_or(
                                "settings.json 无法读取，当前仅使用默认值，保存设置前不会覆盖原文件。",
                            );
                            ui.alert(msg).warning();
                        }

                        ui.card().p(12).gap(8).children(|ui| {
                            ui.text("已配置 SSH 主机").font_semibold();
                            ui.text(
                                "在此维护 OpenSSH 主机别名或 user@host。运行时仅允许连接此处或 commands.yaml 中已配置的主机。",
                            )
                            .text_sm()
                            .muted();

                            ui.row().w_fill().gap(8).items_center().children(|ui| {
                                let input = ui
                                    .text_input(&mut self.new_host_input)
                                    .placeholder("例如 r743 或 user@hostname")
                                    .w_fill();
                                if input.submitted() {
                                    actions.push(UiAction::AddHost);
                                }
                                if ui
                                    .button("添加主机")
                                    .icon(IconName::Plus)
                                    .outline()
                                    .small()
                                    .clicked()
                                {
                                    actions.push(UiAction::AddHost);
                                }
                            });

                            if self.settings_hosts.is_empty() {
                                ui.text("尚未添加 SSH 主机。").text_sm().muted();
                            } else {
                                let default_host = self.settings_default_host.clone();
                                let count = self.settings_hosts.len();
                                for (idx, host) in self.settings_hosts.iter().enumerate() {
                                    let is_default = host.eq_ignore_ascii_case(&default_host);
                                    ui.key(idx, |ui| {
                                        ui.row()
                                            .w_fill()
                                            .px(8)
                                            .py(6)
                                            .gap(8)
                                            .items_center()
                                            .bordered()
                                            .rounded_md()
                                            .bg_surface()
                                            .children(|ui| {
                                                ui.text(host).mono().w_fill();
                                                if is_default {
                                                    ui.badge("默认").primary();
                                                } else if ui
                                                    .button("设为默认")
                                                    .ghost()
                                                    .small()
                                                    .clicked()
                                                {
                                                    actions.push(UiAction::SetDefaultHost(
                                                        host.clone(),
                                                    ));
                                                }
                                                if ui
                                                    .button("移除")
                                                    .icon(IconName::Close)
                                                    .ghost()
                                                    .small()
                                                    .disabled(count <= 1)
                                                    .clicked()
                                                {
                                                    actions.push(UiAction::RemoveHost(idx));
                                                }
                                            });
                                    });
                                }
                            }
                        });

                        ui.card().p(12).gap(10).children(|ui| {
                            ui.text("常规设置").font_semibold();

                            ui.row().w_fill().gap(10).items_center().children(|ui| {
                                ui.text("默认 SSH 主机").w(120).text_sm().muted();
                                if !settings_host_options.is_empty()
                                    && ui
                                        .select(
                                            &mut self.settings_default_host,
                                            &settings_host_options,
                                        )
                                        .w(240)
                                        .changed()
                                {
                                    self.settings_dirty = true;
                                }
                            });

                            ui.row().w_fill().gap(10).items_center().children(|ui| {
                                ui.text("外部编辑器").w(120).text_sm().muted();
                                if ui
                                    .text_input(&mut self.settings_editor)
                                    .placeholder("code")
                                    .w(240)
                                    .changed()
                                {
                                    self.settings_dirty = true;
                                }
                            });

                            ui.row().w_fill().gap(10).items_center().children(|ui| {
                                ui.text("历史保留条数").w(120).text_sm().muted();
                                if ui
                                    .text_input(&mut self.settings_retention)
                                    .placeholder("500")
                                    .w(120)
                                    .changed()
                                {
                                    self.settings_dirty = true;
                                }
                                ui.text(format!(
                                    "范围 {MIN_HISTORY_RETENTION}–{MAX_HISTORY_RETENTION}"
                                ))
                                .text_sm()
                                .muted();
                            });

                            if ui
                                .checkbox(&mut self.settings_two_pane, "默认显示第二个输入栏")
                                .changed()
                            {
                                self.settings_dirty = true;
                            }
                        });

                        if let Some(ref err) = self.settings_validation_error {
                            ui.alert(err.as_str()).danger().title("设置无效");
                        }

                        ui.row().w_fill().gap(8).justify_end().children(|ui| {
                            if ui
                                .button("还原修改")
                                .outline()
                                .disabled(!self.settings_dirty)
                                .clicked()
                            {
                                actions.push(UiAction::ResetSettingsDraft);
                            }
                            if ui
                                .button("保存设置")
                                .icon(IconName::Check)
                                .primary()
                                .disabled(self.busy)
                                .clicked()
                            {
                                actions.push(UiAction::SaveSettings);
                            }
                        });
                    });
                }
            }

            // Compact footer status bar.
            ui.separator();
            ui.row().w_fill().gap(8).items_center().children(|ui| {
                ui.text(&self.status_text).text_sm().muted();
                ui.spacer();
                if let Some(ref cmd) = selected_cmd {
                    if !cmd.description.is_empty() {
                        ui.text(&cmd.description).text_sm().muted().truncate();
                    }
                }
            });
        });

        // Apply command/host selection transitions cleanly outside widget closures.
        if self.selected_command_id != previous_cmd_id {
            self.on_selected_command_changed(&previous_host);
        } else if self.host != previous_host
            && fixed_host.is_none()
            && is_valid_host(&self.host)
        {
            self.last_user_host = self.host.clone();
        }

        // User-approved SSH confirmation dialog.
        if let Some(confirm) = self.pending_confirm.clone() {
            let decision = ui
                .dialog(CONFIRM_RUN_DIALOG)
                .title(if confirm.is_rerun {
                    "确认重跑远程 SSH 命令"
                } else {
                    "确认执行远程 SSH 命令"
                })
                .children(|ui| {
                    let mut chosen: Option<bool> = None;
                    ui.column().w_fill().gap(8).children(|ui| {
                        ui.alert("将通过 OpenSSH 向已配置主机上传临时输入文件并执行以下命令。")
                            .warning();
                        ui.row().w_fill().gap(8).children(|ui| {
                            ui.text("命令").w(72).text_sm().muted();
                            ui.text(&confirm.label).font_semibold();
                        });
                        ui.row().w_fill().gap(8).children(|ui| {
                            ui.text("目标主机").w(72).text_sm().muted();
                            ui.badge(&confirm.host).primary();
                        });
                        ui.text("远端命令").text_sm().muted();
                        ui.text(&confirm.command_text).mono().selectable().w_fill();
                        ui.row().w_fill().gap(12).children(|ui| {
                            ui.text(format!("输入 1：{} 字符", confirm.input1.chars().count()))
                                .text_sm()
                                .muted();
                            if confirm.second_input_enabled || !confirm.input2.is_empty() {
                                ui.text(format!(
                                    "输入 2：{} 字符",
                                    confirm.input2.chars().count()
                                ))
                                .text_sm()
                                .muted();
                            }
                        });
                        ui.row().w_fill().gap(8).justify_end().children(|ui| {
                            if ui.button("取消").outline().clicked() {
                                chosen = Some(false);
                            }
                            if ui.button("确认运行").primary().clicked() {
                                chosen = Some(true);
                            }
                        });
                    });
                    chosen
                });
            match decision {
                Some(Some(true)) => {
                    ui.close_dialog(CONFIRM_RUN_DIALOG);
                    self.pending_confirm = None;
                    let cmd_name = if confirm.is_rerun { CMD_RERUN } else { CMD_RUN };
                    let payload = if confirm.is_rerun {
                        json!({ "approved": true })
                    } else {
                        json!({
                            "commandId": confirm.command_id,
                            "host": confirm.host,
                            "input1": confirm.input1,
                            "input2": confirm.input2,
                            "secondInputEnabled": confirm.second_input_enabled,
                            "approved": true,
                        })
                    };
                    pending_emit = Some((cmd_name.to_owned(), payload));
                }
                Some(Some(false)) => {
                    ui.close_dialog(CONFIRM_RUN_DIALOG);
                    self.pending_confirm = None;
                }
                _ => {}
            }
        }

        // Clear history confirmation alert dialog.
        if ui
            .alert_dialog(CLEAR_HISTORY_DIALOG, "清空执行历史？")
            .description("将删除本机保存的全部执行历史记录，且无法撤销。")
            .cancel("取消")
            .confirm("清空")
            .danger()
            .confirmed()
        {
            pending_emit = Some((CMD_HISTORY_CLEAR.to_owned(), json!({})));
        }

        for action in actions {
            if let Some(emitted) = self.apply_action(ui, action) {
                pending_emit = Some(emitted);
            }
        }

        pending_emit
    }

    fn apply_action(&mut self, ui: &mut Ui<'_>, action: UiAction) -> Option<(String, Value)> {
        match action {
            UiAction::Emit(cmd, args) => Some((cmd, args)),
            UiAction::RequestRunSelected => self.request_run_selected(),
            UiAction::RequestRerun => self.request_rerun(),
            UiAction::ClearOutput => {
                self.output.clear();
                self.output_truncated = false;
                self.output_exit_code = None;
                self.output_duration_ms = 0;
                self.local_notice = None;
                self.status_kind = "idle".to_owned();
                self.status_text = "空闲".to_owned();
                None
            }
            UiAction::CopyOutput => {
                if !self.output.is_empty() {
                    ui.copy_text(&self.output);
                    self.local_notice = Some("输出已复制到剪贴板。".to_owned());
                }
                None
            }
            UiAction::OpenClearHistoryDialog => {
                self.open_clear_dialog = true;
                None
            }
            UiAction::OpenYamlTab => {
                self.active_tab = Tab::Yaml;
                None
            }
            UiAction::OpenSettingsTab => {
                self.active_tab = Tab::Settings;
                None
            }
            UiAction::LoadHistoryItem(idx) => {
                self.restore_history_item(idx);
                None
            }
            UiAction::RunHistoryItem(idx) => {
                if self.restore_history_item(idx) {
                    self.request_run_selected()
                } else {
                    None
                }
            }
            UiAction::AddHost => {
                let candidate = self.new_host_input.trim().to_owned();
                if !is_valid_host(&candidate) {
                    self.settings_validation_error = Some(
                        "主机必须是合法的 OpenSSH 别名或地址，不能包含空白字符或以 '-' 开头。"
                            .to_owned(),
                    );
                    return None;
                }
                if !self
                    .settings_hosts
                    .iter()
                    .any(|h| h.eq_ignore_ascii_case(&candidate))
                {
                    self.settings_hosts.push(candidate.clone());
                }
                if self.settings_default_host.is_empty() {
                    self.settings_default_host = candidate;
                }
                self.new_host_input.clear();
                self.settings_dirty = true;
                self.settings_validation_error = None;
                None
            }
            UiAction::RemoveHost(idx) => {
                if self.settings_hosts.len() <= 1 || idx >= self.settings_hosts.len() {
                    self.settings_validation_error =
                        Some("至少需要保留一个已配置的 SSH 主机。".to_owned());
                    return None;
                }
                let removed = self.settings_hosts.remove(idx);
                if self
                    .settings_default_host
                    .eq_ignore_ascii_case(&removed)
                {
                    self.settings_default_host = self.settings_hosts[0].clone();
                }
                self.settings_dirty = true;
                self.settings_validation_error = None;
                None
            }
            UiAction::SetDefaultHost(host) => {
                self.settings_default_host = host;
                self.settings_dirty = true;
                self.settings_validation_error = None;
                None
            }
            UiAction::SaveSettings => self.build_save_settings_command(),
            UiAction::ResetSettingsDraft => {
                self.pending_settings_save = None;
                self.reset_settings_draft_from_snapshot();
                None
            }
            UiAction::ValidateYaml => Some(self.build_validate_yaml_command()),
            UiAction::SaveYaml => Some(self.build_save_yaml_command()),
            UiAction::RevertYaml => {
                self.yaml_draft = self.yaml_snapshot.clone();
                self.yaml_dirty = false;
                self.yaml_error = None;
                self.yaml_valid_message = None;
                self.pending_yaml_save = None;
                self.pending_yaml_validate = None;
                None
            }
        }
    }

    fn request_run_selected(&mut self) -> Option<(String, Value)> {
        if self.busy {
            return None;
        }
        let cmd = self.selected_command()?.clone();
        let resolved_host = if !cmd.host.trim().is_empty() {
            cmd.host.trim().to_owned()
        } else if let Some(selected) = find_host_option(&self.host_options, &self.host) {
            selected.to_owned()
        } else if let Some(fallback) = self.preferred_configured_host() {
            fallback.to_owned()
        } else if !cmd.uses_remote_host() {
            self.host.trim().to_owned()
        } else {
            String::new()
        };

        if cmd.uses_remote_host() {
            if !is_valid_host(&resolved_host) {
                self.active_tab = Tab::Settings;
                self.local_notice = Some(MISSING_HOST_NOTICE.to_owned());
                return None;
            }
            self.pending_confirm = Some(PendingRunConfirm {
                is_rerun: false,
                command_id: cmd.id,
                label: cmd.label,
                command_text: cmd.command,
                host: resolved_host,
                input1: self.input1.clone(),
                input2: self.input2.clone(),
                second_input_enabled: self.second_input_visible,
            });
            self.open_confirm_dialog = true;
            return None;
        }

        self.local_notice = None;
        Some((
            CMD_RUN.to_owned(),
            json!({
                "commandId": cmd.id,
                "host": resolved_host,
                "input1": self.input1,
                "input2": self.input2,
                "secondInputEnabled": self.second_input_visible,
                "approved": false,
            }),
        ))
    }

    fn request_rerun(&mut self) -> Option<(String, Value)> {
        if self.busy {
            return None;
        }
        let last = self.last_run.clone()?;
        if !last.command_type.eq_ignore_ascii_case("py") {
            self.pending_confirm = Some(PendingRunConfirm {
                is_rerun: true,
                command_id: last.command_id,
                label: last.label,
                command_text: last.command,
                host: last.host,
                input1: last.input1,
                input2: last.input2,
                second_input_enabled: last.second_input_enabled,
            });
            self.open_confirm_dialog = true;
            return None;
        }
        self.local_notice = None;
        Some((CMD_RERUN.to_owned(), json!({})))
    }

    fn restore_history_item(&mut self, idx: usize) -> bool {
        let Some(item) = self.history.get(idx).cloned() else {
            return false;
        };
        let matched = self.commands.iter().find(|cmd| {
            matches_history_command(
                &cmd.label,
                &cmd.command,
                &cmd.command_type,
                &item.label,
                &item.command,
                &item.command_type,
            )
        });
        let found = if let Some(cmd) = matched {
            self.selected_command_id = cmd.id.clone();
            self.local_notice = None;
            true
        } else {
            self.local_notice = Some("该命令已不存在。".to_owned());
            self.status_kind = "error".to_owned();
            self.status_text = "该命令已不存在".to_owned();
            false
        };
        self.input1 = item.input1;
        self.second_input_visible = item.second_input_enabled || !item.input2.is_empty();
        self.input2 = item.input2;
        self.output = item.output;
        if !item.host.trim().is_empty() {
            self.host = item.host;
        }
        self.active_tab = Tab::Workspace;
        found
    }

    fn build_validate_yaml_command(&mut self) -> (String, Value) {
        self.pending_yaml_validate = Some(self.yaml_draft.clone());
        (
            CMD_COMMANDS_VALIDATE.to_owned(),
            json!({ "yaml": self.yaml_draft }),
        )
    }

    fn build_save_yaml_command(&mut self) -> (String, Value) {
        self.yaml_error = None;
        self.yaml_valid_message = None;
        self.pending_yaml_save = Some(self.yaml_draft.clone());
        (
            CMD_COMMANDS_SAVE.to_owned(),
            json!({ "yaml": self.yaml_draft }),
        )
    }

    fn current_settings_save_draft(&self) -> Option<SettingsSaveDraft> {
        if !self.new_host_input.trim().is_empty() || self.settings_hosts.is_empty() {
            return None;
        }
        let default_host = self.settings_default_host.trim().to_owned();
        if !is_valid_host(&default_host) {
            return None;
        }
        let retention: i64 = self.settings_retention.trim().parse().ok()?;
        if !(MIN_HISTORY_RETENTION as i64..=MAX_HISTORY_RETENTION as i64).contains(&retention) {
            return None;
        }
        let editor = if self.settings_editor.trim().is_empty() {
            "code"
        } else {
            self.settings_editor.trim()
        };
        Some(SettingsSaveDraft {
            hosts: self.settings_hosts.clone(),
            default_host,
            external_editor: editor.to_owned(),
            history_retention: retention,
            two_pane: self.settings_two_pane,
        })
    }

    fn settings_matches_current_draft(&self, parsed: &RemoteCommandsSettings) -> bool {
        self.current_settings_save_draft()
            .is_some_and(|draft| settings_matches_draft(parsed, &draft))
    }

    fn build_save_settings_command(&mut self) -> Option<(String, Value)> {
        if !self.new_host_input.trim().is_empty() {
            let candidate = self.new_host_input.trim().to_owned();
            if !is_valid_host(&candidate) {
                self.settings_validation_error = Some(
                    "主机必须是合法的 OpenSSH 别名或地址，不能包含空白字符或以 '-' 开头。"
                        .to_owned(),
                );
                return None;
            }
            if !self
                .settings_hosts
                .iter()
                .any(|h| h.eq_ignore_ascii_case(&candidate))
            {
                self.settings_hosts.push(candidate);
                self.settings_dirty = true;
            }
            self.new_host_input.clear();
        }

        if self.settings_hosts.is_empty() {
            self.settings_validation_error = Some("请至少添加一个 SSH 主机。".to_owned());
            return None;
        }

        let default_host = self.settings_default_host.trim().to_owned();
        if !is_valid_host(&default_host) {
            self.settings_validation_error = Some("请选择有效的默认 SSH 主机。".to_owned());
            return None;
        }

        let retention: i64 = match self.settings_retention.trim().parse() {
            Ok(n) if (MIN_HISTORY_RETENTION as i64..=MAX_HISTORY_RETENTION as i64).contains(&n) => {
                n
            }
            _ => {
                self.settings_validation_error = Some(format!(
                    "历史保留条数必须是 {MIN_HISTORY_RETENTION} 到 {MAX_HISTORY_RETENTION} 之间的整数。"
                ));
                return None;
            }
        };

        let editor = if self.settings_editor.trim().is_empty() {
            "code"
        } else {
            self.settings_editor.trim()
        };

        self.settings_validation_error = None;
        self.pending_settings_save = Some(SettingsSaveDraft {
            hosts: self.settings_hosts.clone(),
            default_host: default_host.clone(),
            external_editor: editor.to_owned(),
            history_retention: retention,
            two_pane: self.settings_two_pane,
        });
        Some((
            CMD_SETTINGS_SAVE.to_owned(),
            json!({
                "defaultHost": default_host,
                "hosts": self.settings_hosts,
                "knownHosts": self.settings_hosts.join("\n"),
                "externalEditor": editor,
                "historyRetention": retention,
                "twoPane": self.settings_two_pane,
            }),
        ))
    }

    fn selected_command(&self) -> Option<&RemoteCommandDefinition> {
        self.commands
            .iter()
            .find(|c| c.id.eq_ignore_ascii_case(&self.selected_command_id))
            .or_else(|| self.commands.first())
    }

    fn preferred_configured_host(&self) -> Option<&str> {
        [
            self.last_user_host.as_str(),
            self.settings_snapshot.last_host.as_str(),
            self.settings_snapshot.default_host.as_str(),
        ]
        .into_iter()
        .find_map(|candidate| find_host_option(&self.host_options, candidate))
        .or_else(|| self.host_options.first().map(String::as_str))
    }

    fn sync_selected_host(&mut self) {
        if self.host_options.is_empty() {
            self.host.clear();
            self.last_user_host.clear();
            return;
        }
        if let Some(matched) = find_host_option(&self.host_options, &self.host) {
            let canonical = matched.to_owned();
            if self.host != canonical {
                self.host = canonical.clone();
            }
            if self.last_user_host.is_empty()
                || find_host_option(&self.host_options, &self.last_user_host).is_none()
            {
                self.last_user_host = canonical;
            }
            return;
        }
        let chosen = self.preferred_configured_host().unwrap_or("").to_owned();
        self.host = chosen.clone();
        if self.last_user_host.is_empty()
            || find_host_option(&self.host_options, &self.last_user_host).is_none()
        {
            self.last_user_host = chosen;
        }
    }

    fn on_selected_command_changed(&mut self, previous_host: &str) {
        if self.last_user_host.is_empty() {
            if let Some(canonical) = find_host_option(&self.host_options, previous_host) {
                self.last_user_host = canonical.to_owned();
            }
        }
        if let Some(cmd) = self.selected_command().cloned() {
            self.second_input_visible = cmd.show_second_input || self.settings_snapshot.two_pane;
            if !cmd.host.trim().is_empty() && is_valid_host(&cmd.host) {
                self.host = cmd.host.trim().to_owned();
            } else if cmd.uses_remote_host() {
                self.host = self.preferred_configured_host().unwrap_or("").to_owned();
            }
        }
    }

    fn reset_settings_draft_from_snapshot(&mut self) {
        let mut hosts = parse_known_hosts(&self.settings_snapshot.known_hosts);
        if is_valid_host(&self.settings_snapshot.default_host)
            && !hosts
                .iter()
                .any(|h| h.eq_ignore_ascii_case(&self.settings_snapshot.default_host))
        {
            hosts.insert(0, self.settings_snapshot.default_host.clone());
        }
        self.settings_hosts = hosts;
        self.settings_default_host = self.settings_snapshot.default_host.clone();
        self.settings_editor = self.settings_snapshot.external_editor.clone();
        self.settings_retention = self.settings_snapshot.history_retention.to_string();
        self.settings_two_pane = self.settings_snapshot.two_pane;
        self.new_host_input.clear();
        self.settings_dirty = false;
        self.settings_validation_error = None;
    }

    fn sync_from_snapshot(&mut self, snapshot: &Value) {
        let Some(obj) = snapshot.as_object() else {
            return;
        };

        let incoming_host_error = read_str_ci(obj, &["_error"])
            .filter(|s| !s.trim().is_empty())
            .map(str::to_owned);
        let host_busy = read_bool_ci(obj, &["_busy"]).unwrap_or(false);
        let host_command = read_str_ci(obj, &["_command"]).unwrap_or("");
        let host_route = read_str_ci(obj, &["_route"]).unwrap_or("");

        // Reject stale save success responses before mutating error banners, drafts, or snapshots.
        let yaml_save_cmd = host_command == CMD_COMMANDS_SAVE;
        let yaml_valid_field = read_bool_ci(obj, &["valid"]);
        let yaml_save_failed =
            yaml_save_cmd && (incoming_host_error.is_some() || yaml_valid_field == Some(false));
        let incoming_yaml = read_str_ci(obj, &["commandsYaml"]);
        let stale_yaml_save = yaml_save_cmd
            && !yaml_save_failed
            && match (&self.pending_yaml_save, incoming_yaml) {
                (Some(submitted), Some(raw_yaml)) => raw_yaml != submitted.as_str(),
                (Some(_), None) => true,
                (None, Some(raw_yaml)) => self.yaml_dirty && raw_yaml != self.yaml_draft.as_str(),
                (None, None) => true,
            };

        let settings_save_cmd = host_command == CMD_SETTINGS_SAVE;
        let settings_save_failed = settings_save_cmd && incoming_host_error.is_some();
        let parsed_settings = obj
            .get("settings")
            .and_then(RemoteCommandsSettings::from_json_value);
        let stale_settings_save = settings_save_cmd
            && !settings_save_failed
            && match (&self.pending_settings_save, &parsed_settings) {
                (Some(submitted), Some(parsed)) => !settings_matches_draft(parsed, submitted),
                (Some(_), None) => true,
                (None, Some(parsed)) => {
                    self.settings_dirty && !self.settings_matches_current_draft(parsed)
                }
                (None, None) => true,
            };

        if stale_yaml_save || stale_settings_save {
            return;
        }

        self.host_error = incoming_host_error;

        if yaml_save_failed {
            self.pending_yaml_save = None;
            self.yaml_valid_message = None;
            if let Some(err) = read_str_ci(obj, &["error"]) {
                self.yaml_error = Some(err.to_owned());
            }
        }
        if settings_save_failed {
            self.pending_settings_save = None;
        }

        if host_command == CMD_HISTORY_OPEN || host_route.eq_ignore_ascii_case("history") {
            self.active_tab = Tab::Workspace;
        }

        // Validation response for YAML editor.
        if let Some(valid) = yaml_valid_field {
            let matches_draft = if host_command == CMD_COMMANDS_VALIDATE {
                self.pending_yaml_validate
                    .take()
                    .is_none_or(|submitted| submitted == self.yaml_draft)
            } else {
                !yaml_save_cmd
            };
            if matches_draft {
                if valid && self.host_error.is_none() {
                    let count = obj.get("count").and_then(Value::as_u64).unwrap_or(0);
                    self.yaml_error = None;
                    self.yaml_valid_message = Some(format!("校验通过，共 {count} 条命令定义。"));
                } else {
                    self.yaml_valid_message = None;
                    if let Some(err) = read_str_ci(obj, &["error"]) {
                        self.yaml_error = Some(err.to_owned());
                    } else if !valid {
                        self.yaml_error = None;
                    }
                }
            }
        }

        // Settings.
        let mut settings_first_load = false;
        let raw_settings = obj.get("settings");
        let raw_settings_hosts = raw_settings.and_then(extract_raw_settings_hosts);
        if let Some(parsed) = parsed_settings {
            if settings_save_failed {
                // Keep the dirty draft intact when saving settings fails.
            } else if settings_save_cmd {
                let submitted = self.pending_settings_save.take();
                let draft_still_matches = match submitted {
                    Some(ref expected) => {
                        self.current_settings_save_draft().as_ref() == Some(expected)
                    }
                    None => !self.settings_dirty || self.settings_matches_current_draft(&parsed),
                };
                self.settings_snapshot = parsed;
                self.settings_initialized = true;
                if draft_still_matches {
                    self.reset_settings_draft_from_snapshot();
                }
            } else {
                let first_load = !self.settings_initialized;
                self.settings_snapshot = parsed;
                if !self.settings_dirty {
                    self.reset_settings_draft_from_snapshot();
                    settings_first_load = first_load;
                    self.settings_initialized = true;
                }
            }
        }
        if let Some(failed) = read_bool_ci(obj, &["settingsLoadFailed"]) {
            self.settings_load_failed = failed;
        }
        if let Some(err) = read_str_ci(obj, &["settingsError"]) {
            self.settings_error = Some(err.to_owned());
        } else if obj.contains_key("settingsError") {
            self.settings_error = None;
        }

        // Commands catalog.
        if let Some(arr) = obj.get("commands").and_then(Value::as_array) {
            let parsed: Vec<RemoteCommandDefinition> = arr
                .iter()
                .filter_map(RemoteCommandDefinition::from_wire_json)
                .collect();
            self.commands = parsed;
            if let Some(src) = read_str_ci(obj, &["commandsYamlSource"]) {
                self.commands_yaml_source = src.to_owned();
            }
            if !self
                .commands
                .iter()
                .any(|c| c.id.eq_ignore_ascii_case(&self.selected_command_id))
            {
                let fallback_idx = self.settings_snapshot.last_command_index;
                let picked = self
                    .commands
                    .get(fallback_idx)
                    .or_else(|| self.commands.first());
                if let Some(cmd) = picked {
                    self.selected_command_id = cmd.id.clone();
                }
            }
        }

        if settings_first_load {
            self.second_input_visible = self
                .selected_command()
                .is_some_and(|cmd| cmd.show_second_input)
                || self.settings_snapshot.two_pane;
        }

        // YAML text.
        if let Some(raw_yaml) = incoming_yaml {
            if yaml_save_failed {
                self.yaml_valid_message = None;
            } else if yaml_save_cmd {
                let submitted = self.pending_yaml_save.take();
                let draft_still_matches = match submitted {
                    Some(ref expected) => self.yaml_draft.as_str() == expected.as_str(),
                    None => !self.yaml_dirty || self.yaml_draft.as_str() == raw_yaml,
                };
                self.yaml_snapshot = raw_yaml.to_owned();
                if draft_still_matches {
                    self.yaml_draft = raw_yaml.to_owned();
                    self.yaml_dirty = false;
                    self.yaml_error = None;
                    self.yaml_valid_message = Some("commands.yaml 已保存并重新载入。".to_owned());
                } else {
                    self.yaml_dirty = true;
                    self.yaml_valid_message = None;
                }
            } else if !self.yaml_dirty {
                self.yaml_snapshot = raw_yaml.to_owned();
                self.yaml_draft = raw_yaml.to_owned();
                self.yaml_dirty = false;
            } else if self.yaml_snapshot.is_empty() {
                self.yaml_snapshot = raw_yaml.to_owned();
            }
        }

        // Host options.
        let next_host_options = if let Some(arr) = obj.get("hostOptions").and_then(Value::as_array) {
            let mut hosts = Vec::new();
            for host in arr.iter().filter_map(Value::as_str) {
                push_unique_host(&mut hosts, host);
            }
            Some(hosts)
        } else if !settings_save_failed && !yaml_save_failed {
            raw_settings.and_then(|rs| derive_host_options_from_snapshot(rs, &self.commands))
        } else {
            None
        };
        if let Some(hosts) = next_host_options {
            self.host_options = hosts;
            if self.host_options.is_empty()
                && !settings_save_cmd
                && !settings_save_failed
                && !self.settings_dirty
                && raw_settings_hosts.as_ref().is_some_and(Vec::is_empty)
            {
                self.settings_snapshot.default_host.clear();
                self.settings_snapshot.known_hosts.clear();
                self.settings_hosts.clear();
                self.settings_default_host.clear();
            }
            self.sync_selected_host();
            if settings_save_cmd
                && !settings_save_failed
                && !self.host_options.is_empty()
                && self.local_notice.as_deref() == Some(MISSING_HOST_NOTICE)
            {
                self.local_notice = None;
            }
        }

        // History.
        if let Some(arr) = obj.get("history").and_then(Value::as_array) {
            self.history = arr
                .iter()
                .filter_map(RemoteCommandHistoryItem::from_json_strict)
                .collect();
        }
        if let Some(failed) = read_bool_ci(obj, &["historyLoadFailed"]) {
            self.history_load_failed = failed;
        }
        if let Some(err) = read_str_ci(obj, &["historyError"]) {
            self.history_error = Some(err.to_owned());
        } else if obj.contains_key("historyError") {
            self.history_error = None;
        }

        // Active run / output snapshot (works for both workspace snapshot and output.poll).
        let run_obj = obj.get("activeRun").and_then(Value::as_object).or_else(|| {
            if obj.contains_key("running") && obj.contains_key("output") {
                Some(obj)
            } else {
                None
            }
        });
        if let Some(run) = run_obj {
            let running = read_bool_ci(run, &["running"]).unwrap_or(false);
            self.busy = host_busy || running;
            let incoming_job_id = read_str_ci(run, &["jobId"]);
            let job_changed =
                incoming_job_id.is_some_and(|id| !id.is_empty() && id != self.active_job_id);
            if let Some(job_id) = incoming_job_id {
                self.active_job_id = job_id.to_owned();
            }
            if let Some(out) = read_str_ci(run, &["output"]) {
                if !out.is_empty()
                    || job_changed
                    || host_command == CMD_RUN
                    || host_command == CMD_RERUN
                {
                    self.output = out.to_owned();
                }
            }
            self.output_truncated = read_bool_ci(run, &["truncated"]).unwrap_or(false);
            self.output_exit_code = run.get("exitCode").and_then(Value::as_i64);
            self.output_duration_ms = run.get("durationMs").and_then(Value::as_u64).unwrap_or(0);
            if let Some(kind) = read_str_ci(run, &["statusKind"]) {
                self.status_kind = kind.to_owned();
            }
            if let Some(text) = read_str_ci(run, &["statusText"]) {
                self.status_text = text.to_owned();
            }
        } else {
            self.busy = host_busy;
        }

        if let Some(last_val) = obj.get("lastRun") {
            self.last_run = LastRunView::from_json(last_val);
        }

        if let Some(run_err) = read_str_ci(obj, &["runError"]) {
            self.local_notice = Some(run_err.to_owned());
        } else if read_bool_ci(obj, &["runSucceeded"]) == Some(true) {
            self.local_notice = None;
        }

        if host_command == CMD_EXTERNAL_EDITOR_OPEN
            && self.host_error.is_none()
            && read_bool_ci(obj, &["opened"]) == Some(true)
        {
            let editor = read_str_ci(obj, &["editor"]).unwrap_or("外部编辑器");
            let path = read_str_ci(obj, &["path"]).unwrap_or("commands.yaml");
            self.local_notice = Some(format!("已使用 {editor} 打开 {path}"));
        }

        if host_command == CMD_CANCEL {
            if read_bool_ci(obj, &["cancelled"]) == Some(true) && run_obj.is_none() {
                self.busy = true;
            }
            if let Some(kind) = read_str_ci(obj, &["statusKind"]) {
                self.status_kind = kind.to_owned();
            }
            if let Some(text) = read_str_ci(obj, &["statusText"]) {
                self.status_text = text.to_owned();
            }
        }
    }
}

fn find_host_option<'a>(host_options: &'a [String], candidate: &str) -> Option<&'a str> {
    let trimmed = candidate.trim();
    if !is_valid_host(trimmed) {
        return None;
    }
    host_options
        .iter()
        .find(|h| h.eq_ignore_ascii_case(trimmed))
        .map(String::as_str)
}

fn find_field_ci<'a>(
    obj: &'a serde_json::Map<String, Value>,
    names: &[&str],
) -> Option<&'a Value> {
    for name in names {
        if let Some(value) = obj.get(*name) {
            return Some(value);
        }
    }
    for (key, value) in obj {
        if names.iter().any(|name| key.eq_ignore_ascii_case(name)) {
            return Some(value);
        }
    }
    None
}

fn extract_raw_settings_hosts(raw_settings: &Value) -> Option<Vec<String>> {
    let obj = raw_settings.as_object()?;
    let default_field = find_field_ci(obj, &["defaultHost", "DefaultHost"]);
    let known_field = find_field_ci(obj, &["knownHosts", "KnownHosts"]);
    let last_field = find_field_ci(obj, &["lastHost", "LastHost"]);
    if default_field.is_none() && known_field.is_none() && last_field.is_none() {
        return None;
    }
    let mut hosts = Vec::new();
    if let Some(default_host) = default_field.and_then(Value::as_str) {
        push_unique_host(&mut hosts, default_host);
    }
    if let Some(known_hosts) = known_field.and_then(Value::as_str) {
        for host in parse_known_hosts(known_hosts) {
            push_unique_host(&mut hosts, &host);
        }
    }
    if let Some(last_host) = last_field.and_then(Value::as_str) {
        push_unique_host(&mut hosts, last_host);
    }
    Some(hosts)
}

fn derive_host_options_from_snapshot(
    raw_settings: &Value,
    commands: &[RemoteCommandDefinition],
) -> Option<Vec<String>> {
    let mut hosts = extract_raw_settings_hosts(raw_settings)?;
    for cmd in commands {
        push_unique_host(&mut hosts, &cmd.host);
    }
    Some(hosts)
}

fn settings_matches_draft(parsed: &RemoteCommandsSettings, draft: &SettingsSaveDraft) -> bool {
    if !parsed.default_host.eq_ignore_ascii_case(&draft.default_host)
        || parsed.external_editor != draft.external_editor
        || parsed.history_retention != draft.history_retention as usize
        || parsed.two_pane != draft.two_pane
    {
        return false;
    }
    let parsed_hosts = parse_known_hosts(&parsed.known_hosts);
    draft.hosts.iter().all(|h| {
        parsed_hosts
            .iter()
            .any(|ph| ph.eq_ignore_ascii_case(h))
    }) && parsed_hosts.iter().all(|ph| {
        draft.hosts.iter().any(|h| h.eq_ignore_ascii_case(ph))
            || ph.eq_ignore_ascii_case(&parsed.default_host)
            || (!parsed.last_host.is_empty() && ph.eq_ignore_ascii_case(&parsed.last_host))
    })
}

fn snapshot_is_initial_empty(snapshot: &Value) -> bool {
    match snapshot.as_object() {
        None => true,
        Some(map) => {
            !map.contains_key("commands")
                && !map.contains_key("_command")
                && !map.contains_key("_error")
                && !read_bool_ci(map, &["_busy"]).unwrap_or(false)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initial_empty_snapshot_detection() {
        assert!(snapshot_is_initial_empty(&json!({})));
        assert!(snapshot_is_initial_empty(&Value::Null));
        assert!(!snapshot_is_initial_empty(&json!({ "_busy": true })));
        assert!(!snapshot_is_initial_empty(&json!({ "_error": "boom" })));
        assert!(!snapshot_is_initial_empty(&json!({ "commands": [] })));
    }

    #[test]
    fn ssh_run_requires_confirmation_dialog_while_py_emits_directly() {
        let mut page = Page::default();
        let snapshot = json!({
            "commands": [
                {
                    "id": "ssh_cmd",
                    "label": "Remote",
                    "command": "/bin/echo",
                    "type": "shell"
                },
                {
                    "id": "py_cmd",
                    "label": "Local",
                    "command": "replace_host_directory",
                    "type": "py"
                }
            ],
            "settings": {
                "defaultHost": "lab-01",
                "externalEditor": "code",
                "twoPane": false,
                "historyRetention": 100,
                "lastHost": "lab-01",
                "lastCommandIndex": 0,
                "knownHosts": "lab-01"
            },
            "hostOptions": ["lab-01"],
            "history": []
        });
        page.sync_from_snapshot(&snapshot);

        assert!(page.request_run_selected().is_none());
        assert!(page.open_confirm_dialog);
        assert!(page.pending_confirm.is_some());

        page.selected_command_id = "py_cmd".to_owned();
        let (cmd, args) = page.request_run_selected().unwrap();
        assert_eq!(cmd, CMD_RUN);
        assert_eq!(args["commandId"], "py_cmd");
        assert_eq!(args["approved"], false);
    }

    #[test]
    fn settings_validation_rejects_invalid_host_and_retention() {
        let mut page = Page::default();
        page.settings_hosts = vec!["lab-01".to_owned()];
        page.settings_default_host = "lab-01".to_owned();
        page.settings_retention = "5".to_owned();
        assert!(page.build_save_settings_command().is_none());
        assert!(page.settings_validation_error.is_some());

        page.settings_retention = "100".to_owned();
        page.new_host_input = "-oUnsafe=1".to_owned();
        assert!(page.build_save_settings_command().is_none());
        assert!(page.settings_validation_error.is_some());

        page.new_host_input.clear();
        let (cmd, args) = page.build_save_settings_command().unwrap();
        assert_eq!(cmd, CMD_SETTINGS_SAVE);
        assert_eq!(args["defaultHost"], "lab-01");
        assert_eq!(args["historyRetention"], 100);
    }

    #[test]
    fn restore_history_item_flags_missing_command() {
        let mut page = Page::default();
        page.commands = vec![RemoteCommandDefinition {
            id: "a".to_owned(),
            label: "Alpha".to_owned(),
            command: "echo a".to_owned(),
            description: String::new(),
            command_type: "shell".to_owned(),
            host: String::new(),
            input1_label: "Input".to_owned(),
            input1_placeholder: String::new(),
            input2_label: "Input 2".to_owned(),
            input2_placeholder: String::new(),
            show_second_input: false,
        }];
        page.history = vec![RemoteCommandHistoryItem {
            timestamp: "2026-12-26 12:00:00".to_owned(),
            label: "Missing".to_owned(),
            command: "echo missing".to_owned(),
            command_type: "shell".to_owned(),
            host: "lab-01".to_owned(),
            input1: "in1".to_owned(),
            input2: "in2".to_owned(),
            second_input_enabled: true,
            output: "out".to_owned(),
        }];

        assert!(!page.restore_history_item(0));
        assert_eq!(page.input1, "in1");
        assert_eq!(page.input2, "in2");
        assert!(page.second_input_visible);
        assert_eq!(page.output, "out");
        assert_eq!(page.status_kind, "error");
    }

    #[test]
    fn failed_saves_preserve_dirty_drafts_without_success_banner() {
        let mut page = Page::default();
        page.yaml_snapshot = "commands:\n  - id: a\n    command: echo\n".to_owned();
        page.yaml_draft = "commands:\n  - id: edited\n    command: ls\n".to_owned();
        page.yaml_dirty = true;
        page.settings_dirty = true;
        page.settings_editor = "custom-ed".to_owned();

        let failed_yaml = json!({
            "_command": CMD_COMMANDS_SAVE,
            "_error": "MPT_VALIDATION_FAILED: bad yaml",
            "commandsYaml": page.yaml_snapshot,
        });
        page.sync_from_snapshot(&failed_yaml);
        assert!(page.yaml_dirty);
        assert!(page.yaml_draft.contains("edited"));
        assert!(page.yaml_valid_message.is_none());
        assert!(page.host_error.as_deref().unwrap().contains("bad yaml"));

        let failed_settings = json!({
            "_command": CMD_SETTINGS_SAVE,
            "_error": "MPT_VALIDATION_FAILED: bad host",
            "settings": {
                "defaultHost": "r743",
                "externalEditor": "code",
                "twoPane": false,
                "historyRetention": 500,
                "lastHost": "",
                "lastCommandIndex": 0,
                "knownHosts": "r743"
            }
        });
        page.sync_from_snapshot(&failed_settings);
        assert!(page.settings_dirty);
        assert_eq!(page.settings_editor, "custom-ed");
    }

    #[test]
    fn save_drafts_reject_stale_success_and_preserve_real_success() {
        let mut page = Page::default();
        page.yaml_draft = "commands:\n  - id: v1\n    command: echo 1\n".to_owned();
        page.yaml_dirty = true;
        page.yaml_valid_message = Some("校验通过，共 1 条命令定义。".to_owned());

        // Failed YAML save on an initially empty snapshot with a conflicting valid=true flag
        // must keep the dirty draft and clear any success banner.
        let (yaml_cmd, _) = page.build_save_yaml_command();
        assert_eq!(yaml_cmd, CMD_COMMANDS_SAVE);
        let failed_yaml = json!({
            "_command": CMD_COMMANDS_SAVE,
            "_error": "MPT_VALIDATION_FAILED: bad yaml",
            "valid": true,
            "count": 1,
            "commandsYaml": "",
        });
        page.sync_from_snapshot(&failed_yaml);
        assert!(page.yaml_dirty);
        assert!(page.yaml_draft.contains("v1"));
        assert!(page.yaml_valid_message.is_none());
        assert!(page.host_error.as_deref().unwrap().contains("bad yaml"));

        // Non-pending stale YAML success cannot clobber the dirty draft or clear host_error.
        let stale_yaml_untracked = json!({
            "_command": CMD_COMMANDS_SAVE,
            "commandsYaml": "commands:\n  - id: old\n    command: pwd\n",
        });
        page.sync_from_snapshot(&stale_yaml_untracked);
        assert!(page.yaml_dirty);
        assert!(page.yaml_draft.contains("v1"));
        assert!(page.yaml_valid_message.is_none());
        assert!(page.host_error.as_deref().unwrap().contains("bad yaml"));

        // Superseded YAML save v1 arriving after v2 was submitted is rejected.
        let v1 = "commands:\n  - id: v1\n    command: echo 1\n".to_owned();
        let v2 = "commands:\n  - id: v2\n    command: echo 2\n".to_owned();
        page.yaml_draft = v1.clone();
        let _ = page.build_save_yaml_command();
        page.yaml_draft = v2.clone();
        let _ = page.build_save_yaml_command();
        page.sync_from_snapshot(&json!({
            "_command": CMD_COMMANDS_SAVE,
            "commandsYaml": v1,
        }));
        assert!(page.yaml_dirty);
        assert_eq!(page.yaml_draft, v2);
        assert!(page.yaml_valid_message.is_none());
        assert!(page.host_error.as_deref().unwrap().contains("bad yaml"));

        // Real YAML save v2 succeeds, clears dirty, and shows the saved banner.
        page.sync_from_snapshot(&json!({
            "_command": CMD_COMMANDS_SAVE,
            "commandsYaml": v2,
        }));
        assert!(!page.yaml_dirty);
        assert_eq!(page.yaml_snapshot, v2);
        assert_eq!(page.yaml_draft, v2);
        assert!(page.host_error.is_none());
        assert!(
            page.yaml_valid_message
                .as_deref()
                .is_some_and(|m| m.contains("已保存"))
        );

        // In-flight YAML save v2 completing after draft changed to v3 keeps v3 dirty without banner.
        let v3 = "commands:\n  - id: v3\n    command: echo 3\n".to_owned();
        let _ = page.build_save_yaml_command();
        page.yaml_draft = v3.clone();
        page.yaml_dirty = true;
        page.sync_from_snapshot(&json!({
            "_command": CMD_COMMANDS_SAVE,
            "commandsYaml": v2,
        }));
        assert!(page.yaml_dirty);
        assert_eq!(page.yaml_snapshot, v2);
        assert_eq!(page.yaml_draft, v3);
        assert!(page.yaml_valid_message.is_none());

        // Stale YAML validation success after draft changes sets no success banner.
        let _ = page.build_validate_yaml_command();
        page.yaml_draft = "commands:\n  - id: v4\n    command: echo 4\n".to_owned();
        page.sync_from_snapshot(&json!({
            "_command": CMD_COMMANDS_VALIDATE,
            "valid": true,
            "count": 1,
        }));
        assert!(page.yaml_valid_message.is_none());

        // Settings save submission keeps settings_dirty=true until backend confirms success.
        page.settings_hosts = vec!["r743".to_owned(), "lab-02".to_owned()];
        page.settings_default_host = "lab-02".to_owned();
        page.settings_editor = "hx".to_owned();
        page.settings_retention = "120".to_owned();
        page.settings_two_pane = true;
        page.settings_dirty = true;

        let (settings_cmd, _) = page.build_save_settings_command().unwrap();
        assert_eq!(settings_cmd, CMD_SETTINGS_SAVE);
        assert!(page.settings_dirty);

        // Failed settings save keeps dirty draft and rejects stale success while error is shown.
        page.sync_from_snapshot(&json!({
            "_command": CMD_SETTINGS_SAVE,
            "_error": "MPT_VALIDATION_FAILED: bad host",
            "settings": {
                "defaultHost": "r743",
                "externalEditor": "code",
                "twoPane": false,
                "historyRetention": 500,
                "lastHost": "old-last",
                "lastCommandIndex": 0,
                "knownHosts": "r743\nold-last"
            }
        }));
        assert!(page.settings_dirty);
        assert_eq!(page.settings_editor, "hx");
        assert!(page.host_error.as_deref().unwrap().contains("bad host"));

        let s1_payload = json!({
            "defaultHost": "r743",
            "externalEditor": "code",
            "twoPane": false,
            "historyRetention": 500,
            "lastHost": "old-last",
            "lastCommandIndex": 0,
            "knownHosts": "r743\nold-last"
        });
        page.sync_from_snapshot(&json!({
            "_command": CMD_SETTINGS_SAVE,
            "settings": s1_payload
        }));
        assert!(page.settings_dirty);
        assert_eq!(page.settings_editor, "hx");
        assert!(page.host_error.as_deref().unwrap().contains("bad host"));

        // Superseded settings save s1 arriving after s2 was submitted is rejected.
        let _ = page.build_save_settings_command().unwrap();
        page.settings_editor = "nvim".to_owned();
        let _ = page.build_save_settings_command().unwrap();
        page.sync_from_snapshot(&json!({
            "_command": CMD_SETTINGS_SAVE,
            "settings": {
                "defaultHost": "lab-02",
                "externalEditor": "hx",
                "twoPane": true,
                "historyRetention": 120,
                "lastHost": "old-last",
                "lastCommandIndex": 0,
                "knownHosts": "lab-02\nr743\nold-last"
            }
        }));
        assert!(page.settings_dirty);
        assert_eq!(page.settings_editor, "nvim");
        assert!(page.host_error.as_deref().unwrap().contains("bad host"));

        // Real settings save s2 succeeds (including normalized lastHost in knownHosts).
        page.sync_from_snapshot(&json!({
            "_command": CMD_SETTINGS_SAVE,
            "settings": {
                "defaultHost": "lab-02",
                "externalEditor": "nvim",
                "twoPane": true,
                "historyRetention": 120,
                "lastHost": "old-last",
                "lastCommandIndex": 0,
                "knownHosts": "lab-02\nr743\nold-last"
            }
        }));
        assert!(!page.settings_dirty);
        assert_eq!(page.settings_editor, "nvim");
        assert_eq!(page.settings_default_host, "lab-02");
        assert_eq!(page.settings_retention, "120");
        assert!(page.settings_two_pane);
        assert!(page.host_error.is_none());

        // Direct non-pending YAML and settings success snapshots matching current drafts succeed.
        let v5 = "commands:\n  - id: v5\n    command: echo 5\n".to_owned();
        page.yaml_draft = v5.clone();
        page.yaml_dirty = true;
        page.sync_from_snapshot(&json!({
            "_command": CMD_COMMANDS_SAVE,
            "commandsYaml": v5,
        }));
        assert!(!page.yaml_dirty);
        assert_eq!(page.yaml_snapshot, v5);
        assert!(
            page.yaml_valid_message
                .as_deref()
                .is_some_and(|m| m.contains("已保存"))
        );

        page.settings_editor = "zed".to_owned();
        page.settings_dirty = true;
        page.sync_from_snapshot(&json!({
            "_command": CMD_SETTINGS_SAVE,
            "settings": {
                "defaultHost": "lab-02",
                "externalEditor": "zed",
                "twoPane": true,
                "historyRetention": 120,
                "lastHost": "old-last",
                "lastCommandIndex": 0,
                "knownHosts": "lab-02\nr743\nold-last"
            }
        }));
        assert!(!page.settings_dirty);
        assert_eq!(page.settings_editor, "zed");
    }

    struct TestApp {
        page: Page,
        snapshot: Value,
        emitted: Vec<(String, Value)>,
    }

    impl TestApp {
        fn new(snapshot: Value) -> Self {
            Self {
                page: Page::default(),
                snapshot,
                emitted: Vec::new(),
            }
        }
    }

    impl cpui::App for TestApp {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            if let Some(cmd) = self.page.show(ui, &self.snapshot) {
                self.emitted.push(cmd);
            }
        }
    }

    fn find_button(
        tree: &cpui::accesskit::TreeUpdate,
        label: &str,
    ) -> Option<(cpui::accesskit::NodeId, bool)> {
        tree.nodes
            .iter()
            .find(|(_, node)| {
                node.role() == cpui::accesskit::Role::Button && node.label() == Some(label)
            })
            .map(|(id, node)| (*id, node.is_disabled()))
    }

    fn click_button(
        ctx: &mut cpui::Context,
        target: &mut cpui::Offscreen,
        app: &mut TestApp,
        label: &str,
    ) {
        let tree = ctx.accessibility();
        let (node_id, disabled) = find_button(&tree, label)
            .unwrap_or_else(|| panic!("button '{label}' not found in accessibility tree"));
        assert!(!disabled, "button '{label}' should be enabled");
        let request = cpui::accesskit::ActionRequest {
            action: cpui::accesskit::Action::Click,
            target_tree: cpui::accesskit::TreeId::ROOT,
            target_node: node_id,
            data: None,
        };
        assert!(ctx.accessibility_action(request));
        ctx.frame(target, app);
    }

    fn tree_contains_text(tree: &cpui::accesskit::TreeUpdate, needle: &str) -> bool {
        tree.nodes.iter().any(|(_, node)| {
            node.label().is_some_and(|s| s.contains(needle))
                || node.value().is_some_and(|s| s.contains(needle))
        })
    }

    fn sample_workspace_snapshot() -> Value {
        json!({
            "commands": [
                {
                    "id": "decode_stack",
                    "label": "Decode Kernel Stack",
                    "command": "/home/lixr/.local/bin/decode_kernel_stack",
                    "description": "Decodes kernel stack",
                    "type": "shell",
                    "host": ""
                },
                {
                    "id": "replace_host",
                    "label": "Replace Host Directory",
                    "command": "replace_host_directory",
                    "description": "Rewrites host dir",
                    "type": "py",
                    "host": ""
                }
            ],
            "commandsYaml": "commands:\n  - id: decode_stack\n    label: Decode Kernel Stack\n    command: /home/lixr/.local/bin/decode_kernel_stack\n    type: shell\n",
            "commandsYamlSource": "mpt-shared-data",
            "settings": {
                "defaultHost": "r743",
                "externalEditor": "\"/opt/Fake Editor/ed\" --wait",
                "twoPane": false,
                "historyRetention": 200,
                "lastHost": "r743",
                "lastCommandIndex": 0,
                "knownHosts": "r743\nlab-02"
            },
            "hostOptions": ["r743", "lab-02"],
            "history": [],
            "activeRun": {
                "jobId": "",
                "commandId": "",
                "label": "",
                "host": "",
                "running": false,
                "output": "",
                "truncated": false,
                "exitCode": Value::Null,
                "durationMs": 0,
                "statusKind": "idle",
                "statusText": "空闲"
            },
            "lastRun": Value::Null
        })
    }

    #[test]
    fn offscreen_initial_load_and_refresh_have_no_idle_polling() {
        let mut target = cpui::Offscreen::new(1180.0, 760.0, 1.0).unwrap();
        let mut ctx = cpui::Context::new(cpui::Theme::light());
        let mut app = TestApp::new(json!({}));

        ctx.frame(&mut target, &mut app);
        assert_eq!(app.emitted.len(), 1);
        assert_eq!(app.emitted[0].0, CMD_WORKSPACE_LOAD);

        let snap = target.snapshot();
        assert_eq!((snap.width, snap.height), (1180, 760));
        assert_eq!(snap.pixels.len(), 1180 * 760);

        // Repeated frames while still idle must not poll again.
        app.emitted.clear();
        for _ in 0..3 {
            let output = ctx.frame(&mut target, &mut app);
            assert!(output.wake.is_none());
            assert!(app.emitted.is_empty());
        }

        // Loading the snapshot and staying idle emits nothing.
        app.snapshot = sample_workspace_snapshot();
        for _ in 0..3 {
            ctx.frame(&mut target, &mut app);
            assert!(app.emitted.is_empty());
        }

        // Manual refresh emits exactly one workspace load.
        click_button(&mut ctx, &mut target, &mut app, "刷新");
        assert_eq!(app.emitted.len(), 1);
        assert_eq!(app.emitted[0].0, CMD_WORKSPACE_LOAD);

        app.emitted.clear();
        ctx.frame(&mut target, &mut app);
        assert!(app.emitted.is_empty());
    }

    #[test]
    fn offscreen_ssh_confirmation_failure_visibility_cancel_and_editor_actions() {
        let mut target = cpui::Offscreen::new(1180.0, 760.0, 1.0).unwrap();
        let mut ctx = cpui::Context::new(cpui::Theme::light());
        let mut app = TestApp::new(sample_workspace_snapshot());
        ctx.frame(&mut target, &mut app);

        // Initially idle: Run enabled, Cancel disabled.
        let tree = ctx.accessibility();
        assert_eq!(find_button(&tree, "运行").map(|(_, d)| d), Some(false));
        assert_eq!(find_button(&tree, "取消").map(|(_, d)| d), Some(true));

        // Clicking Run for SSH command opens confirmation modal instead of executing directly.
        click_button(&mut ctx, &mut target, &mut app, "运行");
        assert!(app.emitted.is_empty());
        let dialog_tree = ctx.accessibility();
        assert!(tree_contains_text(&dialog_tree, "确认执行远程 SSH 命令"));
        assert!(find_button(&dialog_tree, "确认运行").is_some());

        // Confirming emits CMD_RUN with explicit approval.
        click_button(&mut ctx, &mut target, &mut app, "确认运行");
        assert_eq!(app.emitted.len(), 1);
        assert_eq!(app.emitted[0].0, CMD_RUN);
        assert_eq!(app.emitted[0].1["commandId"], "decode_stack");
        assert_eq!(app.emitted[0].1["host"], "r743");
        assert_eq!(app.emitted[0].1["approved"], true);
        app.emitted.clear();

        // While running: Run disabled, Cancel enabled, live output visible.
        app.snapshot = sample_workspace_snapshot();
        app.snapshot["activeRun"] = json!({
            "jobId": "job-1",
            "commandId": "decode_stack",
            "label": "Decode Kernel Stack",
            "host": "r743",
            "running": true,
            "output": "Uploading input files...\nstreaming line 1\n",
            "truncated": false,
            "exitCode": Value::Null,
            "durationMs": 40,
            "statusKind": "running",
            "statusText": "执行中..."
        });
        ctx.frame(&mut target, &mut app);
        let running_tree = ctx.accessibility();
        assert_eq!(find_button(&running_tree, "运行").map(|(_, d)| d), Some(true));
        assert_eq!(find_button(&running_tree, "取消").map(|(_, d)| d), Some(false));
        assert!(tree_contains_text(&running_tree, "streaming line 1"));

        // Clicking Cancel emits CMD_CANCEL and a cancelling reply without activeRun stays busy.
        click_button(&mut ctx, &mut target, &mut app, "取消");
        assert_eq!(app.emitted.len(), 1);
        assert_eq!(app.emitted[0].0, CMD_CANCEL);
        app.emitted.clear();

        app.snapshot = json!({
            "_command": CMD_CANCEL,
            "cancelled": true,
            "jobId": "job-1",
            "statusKind": "error",
            "statusText": "正在取消..."
        });
        ctx.frame(&mut target, &mut app);
        assert!(app.page.busy);
        assert_eq!(app.page.status_text, "正在取消...");
        assert!(app.page.output.contains("streaming line 1"));

        // Remote failure snapshot releases busy state and displays exit code 17 in output & badge.
        app.snapshot = sample_workspace_snapshot();
        app.snapshot["_command"] = json!(CMD_RUN);
        app.snapshot["runSucceeded"] = json!(false);
        app.snapshot["runError"] =
            json!("MPT_RUNTIME_UNAVAILABLE: Remote command failed (exit code 17).");
        app.snapshot["activeRun"] = json!({
            "jobId": "job-1",
            "commandId": "decode_stack",
            "label": "Decode Kernel Stack",
            "host": "r743",
            "running": false,
            "output": "streaming line 1\nMPT_RUNTIME_UNAVAILABLE: Remote command failed (exit code 17).\n",
            "truncated": false,
            "exitCode": 17,
            "durationMs": 55,
            "statusKind": "error",
            "statusText": "执行失败（退出码 17）"
        });
        ctx.frame(&mut target, &mut app);
        let failed_tree = ctx.accessibility();
        assert_eq!(find_button(&failed_tree, "运行").map(|(_, d)| d), Some(false));
        assert_eq!(find_button(&failed_tree, "取消").map(|(_, d)| d), Some(true));
        assert!(tree_contains_text(&failed_tree, "退出码 17"));
        assert!(tree_contains_text(&failed_tree, "exit code 17"));
        assert!(tree_contains_text(&failed_tree, "异常"));

        // External editor button emits approved open command and displays returned path notice.
        click_button(&mut ctx, &mut target, &mut app, "外部编辑器");
        assert_eq!(app.emitted.len(), 1);
        assert_eq!(app.emitted[0].0, CMD_EXTERNAL_EDITOR_OPEN);
        assert_eq!(app.emitted[0].1["approved"], true);

        app.snapshot = json!({
            "_command": CMD_EXTERNAL_EDITOR_OPEN,
            "opened": true,
            "editor": "\"/opt/Fake Editor/ed\" --wait",
            "path": "/tmp/fake/commands.yaml"
        });
        ctx.frame(&mut target, &mut app);
        assert!(
            app.page
                .local_notice
                .as_deref()
                .unwrap()
                .contains("/tmp/fake/commands.yaml")
        );
    }

    #[test]
    fn workspace_first_load_host_choices() {
        let combobox_values = |tree: &cpui::accesskit::TreeUpdate| -> Vec<String> {
            tree.nodes
                .iter()
                .filter(|(_, node)| node.role() == cpui::accesskit::Role::ComboBox)
                .filter_map(|(_, node)| node.value().map(str::to_owned))
                .collect()
        };

        let commands = json!([
            {
                "id": "cmd_a",
                "label": "Alpha Check",
                "command": "/bin/echo alpha",
                "type": "shell",
                "host": ""
            },
            {
                "id": "cmd_b",
                "label": "Beta Check",
                "command": "/bin/echo beta",
                "type": "shell",
                "host": "",
                "showSecondInput": true
            },
            {
                "id": "cmd_fixed",
                "label": "Fixed Check",
                "command": "/bin/echo fixed",
                "type": "shell",
                "host": "gpu-fixed"
            }
        ]);

        // 1. Configured first load preserves saved command/host selections, sanitizes options,
        // canonicalizes host casing for the selector, honors showSecondInput, and requires
        // explicit confirmation without automatic execution.
        let mut target = cpui::Offscreen::new(1180.0, 760.0, 1.0).unwrap();
        let mut ctx = cpui::Context::new(cpui::Theme::light());
        let mut app = TestApp::new(json!({
            "commands": commands.clone(),
            "settings": {
                "defaultHost": "prod-a",
                "externalEditor": "code",
                "twoPane": false,
                "historyRetention": 200,
                "lastHost": "PROD-B",
                "LastCommandIndex": 1,
                "knownHosts": "prod-a\nprod-b\ngpu-fixed"
            },
            "hostOptions": ["  prod-a  ", "-oBad=1", "", "PROD-A", "prod-b", "gpu-fixed"],
            "history": []
        }));
        ctx.frame(&mut target, &mut app);
        assert!(app.emitted.is_empty());
        assert_eq!(app.page.selected_command_id, "cmd_b");
        assert!(app.page.second_input_visible);
        assert_eq!(app.page.host_options, vec!["prod-a", "prod-b", "gpu-fixed"]);
        assert_eq!(app.page.host, "prod-b");
        assert_eq!(app.page.last_user_host, "prod-b");
        assert_eq!(
            combobox_values(&ctx.accessibility()),
            vec!["[SSH] Beta Check", "prod-b"]
        );

        click_button(&mut ctx, &mut target, &mut app, "运行");
        assert!(app.emitted.is_empty());
        let dialog_tree = ctx.accessibility();
        assert!(tree_contains_text(&dialog_tree, "确认执行远程 SSH 命令"));
        assert!(tree_contains_text(&dialog_tree, "prod-b"));
        assert!(tree_contains_text(&dialog_tree, "Beta Check"));
        click_button(&mut ctx, &mut target, &mut app, "取消");
        assert!(app.emitted.is_empty());
        assert!(app.page.pending_confirm.is_none());

        // Switching to a fixed-host command and back keeps the user's saved host choice.
        app.page.selected_command_id = "cmd_fixed".to_owned();
        app.page.on_selected_command_changed("prod-b");
        ctx.frame(&mut target, &mut app);
        assert_eq!(app.page.host, "gpu-fixed");
        assert_eq!(app.page.last_user_host, "prod-b");
        assert!(tree_contains_text(&ctx.accessibility(), "固定: gpu-fixed"));

        app.page.selected_command_id = "cmd_a".to_owned();
        app.page.on_selected_command_changed("gpu-fixed");
        ctx.frame(&mut target, &mut app);
        assert_eq!(app.page.host, "prod-b");
        assert_eq!(
            combobox_values(&ctx.accessibility()),
            vec!["[SSH] Alpha Check", "prod-b"]
        );

        // 2. A stale lastHost outside hostOptions falls back to configured defaultHost.
        let mut stale_ctx = cpui::Context::new(cpui::Theme::light());
        let mut stale_app = TestApp::new(json!({
            "commands": [commands[0].clone()],
            "settings": {
                "defaultHost": "prod-a",
                "externalEditor": "code",
                "twoPane": false,
                "historyRetention": 200,
                "lastHost": "removed-host",
                "lastCommandIndex": 0,
                "knownHosts": "prod-a\nprod-b"
            },
            "hostOptions": ["prod-a", "prod-b"],
            "history": []
        }));
        stale_ctx.frame(&mut target, &mut stale_app);
        assert!(stale_app.emitted.is_empty());
        assert_eq!(stale_app.page.host, "prod-a");
        assert_eq!(stale_app.page.last_user_host, "prod-a");
        assert_eq!(
            combobox_values(&stale_ctx.accessibility()),
            vec!["[SSH] Alpha Check", "prod-a"]
        );

        // 3. When hostOptions is omitted on first load, derive choices from settings and commands.
        let mut derived_ctx = cpui::Context::new(cpui::Theme::light());
        let mut derived_app = TestApp::new(json!({
            "commands": [commands[0].clone(), commands[2].clone()],
            "settings": {
                "defaultHost": "lab-a",
                "externalEditor": "code",
                "twoPane": false,
                "historyRetention": 200,
                "lastHost": "lab-b",
                "lastCommandIndex": 0,
                "knownHosts": "lab-a\nlab-b"
            },
            "history": []
        }));
        derived_ctx.frame(&mut target, &mut derived_app);
        assert!(derived_app.emitted.is_empty());
        assert_eq!(
            derived_app.page.host_options,
            vec!["lab-a", "lab-b", "gpu-fixed"]
        );
        assert_eq!(derived_app.page.host, "lab-b");
        assert_eq!(
            combobox_values(&derived_ctx.accessibility()),
            vec!["[SSH] Alpha Check", "lab-b"]
        );

        // 4. Missing hosts lead directly to existing host setup controls without dead ends,
        // fabricated default hosts, or automatic execution.
        let mut missing_ctx = cpui::Context::new(cpui::Theme::light());
        let mut missing_app = TestApp::new(json!({
            "commands": [commands[0].clone()],
            "settings": {
                "defaultHost": "",
                "externalEditor": "code",
                "twoPane": false,
                "historyRetention": 500,
                "lastHost": "",
                "lastCommandIndex": 0,
                "knownHosts": ""
            },
            "hostOptions": [],
            "history": []
        }));
        missing_ctx.frame(&mut target, &mut missing_app);
        assert!(missing_app.emitted.is_empty());
        assert!(missing_app.page.host_options.is_empty());
        assert!(missing_app.page.host.is_empty());
        assert!(missing_app.page.last_user_host.is_empty());
        assert!(missing_app.page.settings_hosts.is_empty());
        assert!(missing_app.page.settings_default_host.is_empty());
        let missing_tree = missing_ctx.accessibility();
        assert!(!tree_contains_text(&missing_tree, "未配置主机"));
        assert_eq!(find_button(&missing_tree, "配置主机").map(|(_, d)| d), Some(false));

        click_button(&mut missing_ctx, &mut target, &mut missing_app, "配置主机");
        missing_ctx.frame(&mut target, &mut missing_app);
        assert_eq!(missing_app.page.active_tab, Tab::Settings);
        let settings_tree = missing_ctx.accessibility();
        assert!(tree_contains_text(&settings_tree, "已配置 SSH 主机"));
        assert_eq!(find_button(&settings_tree, "添加主机").map(|(_, d)| d), Some(false));
        assert_eq!(find_button(&settings_tree, "保存设置").map(|(_, d)| d), Some(false));

        missing_app.page.active_tab = Tab::Workspace;
        missing_ctx.frame(&mut target, &mut missing_app);
        click_button(&mut missing_ctx, &mut target, &mut missing_app, "运行");
        missing_ctx.frame(&mut target, &mut missing_app);
        assert!(missing_app.emitted.is_empty());
        assert!(missing_app.page.pending_confirm.is_none());
        assert_eq!(missing_app.page.active_tab, Tab::Settings);
        assert_eq!(
            missing_app.page.local_notice.as_deref(),
            Some(MISSING_HOST_NOTICE)
        );
        assert!(tree_contains_text(
            &missing_ctx.accessibility(),
            MISSING_HOST_NOTICE
        ));

        // Saving a host clears the missing-host prompt and restores confirmation-gated selection.
        missing_app.page.settings_hosts = vec!["office-pc".to_owned()];
        missing_app.page.settings_default_host = "office-pc".to_owned();
        missing_app.page.settings_dirty = true;
        let _ = missing_app.page.build_save_settings_command().unwrap();
        missing_app.snapshot = json!({
            "_command": CMD_SETTINGS_SAVE,
            "commands": [commands[0].clone()],
            "settings": {
                "defaultHost": "office-pc",
                "externalEditor": "code",
                "twoPane": false,
                "historyRetention": 500,
                "lastHost": "",
                "lastCommandIndex": 0,
                "knownHosts": "office-pc"
            },
            "hostOptions": ["office-pc"],
            "history": []
        });
        missing_app.page.active_tab = Tab::Workspace;
        missing_ctx.frame(&mut target, &mut missing_app);
        assert_eq!(missing_app.page.host_options, vec!["office-pc"]);
        assert_eq!(missing_app.page.host, "office-pc");
        assert!(missing_app.page.local_notice.is_none());
        assert_eq!(
            combobox_values(&missing_ctx.accessibility()),
            vec!["[SSH] Alpha Check", "office-pc"]
        );
        click_button(&mut missing_ctx, &mut target, &mut missing_app, "运行");
        assert!(missing_app.emitted.is_empty());
        assert!(tree_contains_text(
            &missing_ctx.accessibility(),
            "确认执行远程 SSH 命令"
        ));

        // 5. Explicitly empty hostOptions must not leak a normalized default host ("r743").
        let mut empty_list_ctx = cpui::Context::new(cpui::Theme::light());
        let mut empty_list_app = TestApp::new(json!({
            "commands": [commands[0].clone()],
            "settings": {
                "defaultHost": "r743",
                "externalEditor": "code",
                "twoPane": false,
                "historyRetention": 200,
                "lastHost": "",
                "lastCommandIndex": 0,
                "knownHosts": "r743"
            },
            "hostOptions": [],
            "history": []
        }));
        empty_list_ctx.frame(&mut target, &mut empty_list_app);
        assert!(empty_list_app.page.host_options.is_empty());
        assert!(empty_list_app.page.host.is_empty());
        assert!(empty_list_app.page.last_user_host.is_empty());
        click_button(&mut empty_list_ctx, &mut target, &mut empty_list_app, "运行");
        empty_list_ctx.frame(&mut target, &mut empty_list_app);
        assert!(empty_list_app.emitted.is_empty());
        assert!(empty_list_app.page.pending_confirm.is_none());
        assert_eq!(empty_list_app.page.active_tab, Tab::Settings);
        assert_eq!(
            empty_list_app.page.local_notice.as_deref(),
            Some(MISSING_HOST_NOTICE)
        );
    }

    #[cfg(feature = "backend")]
    #[tokio::test]
    async fn offscreen_end_to_end_with_fake_backend_fixtures() {
        use std::path::{Path, PathBuf};
        use std::sync::{Arc, Mutex};

        use crate::executor::{BoxFuture, OutputCallback, ProcessRunner};
        use crate::service::{EditorLauncher, execute_with_deps};
        use crate::store::unique_token_hex;

        struct FakeRunner;
        impl ProcessRunner for FakeRunner {
            fn run<'a>(
                &'a self,
                _program: &'a str,
                args: &'a [String],
                on_output: Option<OutputCallback>,
                cancel: tokio_util::sync::CancellationToken,
            ) -> BoxFuture<'a, anyhow::Result<i32>> {
                let owned = args.to_vec();
                Box::pin(async move {
                    if owned.len() == 3 {
                        return Ok(0);
                    }
                    if owned.len() == 2 && owned[1].starts_with("rm -f") {
                        assert!(!cancel.is_cancelled());
                        return Ok(0);
                    }
                    if let Some(cb) = on_output {
                        cb("fixture output token=supersecret99");
                    }
                    Ok(17)
                })
            }
        }

        #[derive(Default)]
        struct FakeLauncher {
            launched: Arc<Mutex<Vec<(PathBuf, Vec<String>, PathBuf)>>>,
        }
        impl EditorLauncher for FakeLauncher {
            fn launch(
                &self,
                program: &Path,
                extra_args: &[String],
                file_path: &Path,
            ) -> anyhow::Result<()> {
                self.launched.lock().unwrap().push((
                    program.to_path_buf(),
                    extra_args.to_vec(),
                    file_path.to_path_buf(),
                ));
                Ok(())
            }
        }

        let root = std::env::temp_dir().join(format!("mpt-rc-ui-e2e-{}", unique_token_hex()));
        let custom_cfg = root.join("custom").join("commands.yaml");
        tokio::fs::create_dir_all(custom_cfg.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(&custom_cfg, crate::yaml::DEFAULT_COMMANDS_YAML)
            .await
            .unwrap();

        let runner = Arc::new(FakeRunner);
        let launcher = Arc::new(FakeLauncher::default());
        let launched = Arc::clone(&launcher.launched);

        let _ = execute_with_deps(
            &root,
            CMD_SETTINGS_SAVE,
            json!({
                "defaultHost": "r743",
                "knownHosts": "r743",
                "externalEditor": "\"/opt/Local Editor/ed\" --wait",
                "historyRetention": 50
            }),
            runner.clone(),
            launcher.clone(),
        )
        .await
        .unwrap();
        let _ = execute_with_deps(
            &root,
            crate::model::CMD_MODULE_SETTINGS_APPLY,
            json!({ "values": { "commandsYamlPath": custom_cfg.to_string_lossy() } }),
            runner.clone(),
            launcher.clone(),
        )
        .await
        .unwrap();

        let mut target = cpui::Offscreen::new(1180.0, 760.0, 1.0).unwrap();
        let mut ctx = cpui::Context::new(cpui::Theme::light());
        let mut app = TestApp::new(json!({}));

        // Initial load emitted by UI and served by backend.
        ctx.frame(&mut target, &mut app);
        let (init_cmd, init_args) = app.emitted.pop().unwrap();
        assert_eq!(init_cmd, CMD_WORKSPACE_LOAD);
        app.snapshot = execute_with_deps(&root, &init_cmd, init_args, runner.clone(), launcher.clone())
            .await
            .unwrap();
        ctx.frame(&mut target, &mut app);

        // Run -> Confirm -> Backend returns exit code 17 -> UI shows error & redacted output.
        click_button(&mut ctx, &mut target, &mut app, "运行");
        click_button(&mut ctx, &mut target, &mut app, "确认运行");
        let (run_cmd, run_args) = app.emitted.pop().unwrap();
        let mut run_snap =
            execute_with_deps(&root, &run_cmd, run_args, runner.clone(), launcher.clone())
                .await
                .unwrap();
        run_snap["_command"] = json!(run_cmd);
        app.snapshot = run_snap;
        ctx.frame(&mut target, &mut app);

        let tree = ctx.accessibility();
        assert!(!app.page.busy);
        assert!(app.page.output.contains("exit code 17"));
        assert!(app.page.output.contains("fixture output token=****"));
        assert!(!app.page.output.contains("supersecret99"));
        assert!(tree_contains_text(&tree, "退出码 17"));
        assert!(app.snapshot["history"].as_array().unwrap().is_empty());

        // External editor click opens configured custom commands.yaml with parsed args.
        click_button(&mut ctx, &mut target, &mut app, "外部编辑器");
        let (ed_cmd, ed_args) = app.emitted.pop().unwrap();
        let mut ed_snap = execute_with_deps(&root, &ed_cmd, ed_args, runner, launcher)
            .await
            .unwrap();
        ed_snap["_command"] = json!(ed_cmd);
        app.snapshot = ed_snap;
        ctx.frame(&mut target, &mut app);

        let recorded = launched.lock().unwrap();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].0, PathBuf::from("/opt/Local Editor/ed"));
        assert_eq!(recorded[0].1, vec!["--wait"]);
        assert_eq!(recorded[0].2, custom_cfg);
        drop(recorded);

        let _ = tokio::fs::remove_dir_all(&root).await;
    }
}
