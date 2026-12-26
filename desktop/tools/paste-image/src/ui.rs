//! Native Chinese CPUI (`=0.4.3`) page for `paste-image`.
//!
//! Does not render global navigation/title, performs no network work on paint, holds no
//! hardcoded mock state, and only writes settings when the user clicks 保存设置.

use cpui::{Bitmap, ClipboardImage, FileDialog, FileDialogOutcome, Tone, Ui};
use serde_json::{Value, json};
use std::fs::OpenOptions;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

const MAX_PREVIEW_FILE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_VISIBLE_HISTORY: usize = 20;
const MAX_SAVE_IMAGE_BYTES: usize = 64 * 1024 * 1024;
const MAX_SAVE_IMAGE_DECODED_BYTES: u64 = 256 * 1024 * 1024;
const LOCAL_SAVE_DIALOG_KEY: &str = "paste-image.local-save";
const DEFAULT_LOCAL_SAVE_NAME: &str = "paste-image.png";

#[derive(Debug, Clone, Default)]
struct HistoryItem {
    remote_path: String,
    local_preview_path: String,
    uploaded_at: String,
    width: i64,
    height: i64,
    size_bytes: i64,
}

#[derive(Debug, Clone, Default)]
struct CheckRow {
    label: String,
    ok: bool,
    message: String,
}

pub struct Page {
    initial_inspect_sent: bool,
    initial_history_sent: bool,
    initial_settings_sent: bool,
    last_snapshot_sig: String,

    ready: bool,
    status_summary: String,
    destination_host: String,
    destination_dir: String,
    upload_shortcut: String,
    after_upload_shortcut: String,
    timeout_seconds: i64,
    enabled: bool,
    checks: Vec<CheckRow>,

    feedback_tone: Tone,
    feedback_text: String,
    last_uploaded_path: String,
    pending_local_save: Option<ClipboardImage>,
    local_save_feedback: Option<(Tone, String)>,

    history: Vec<HistoryItem>,
    selected_index: usize,
    preview_cache: Option<(String, Result<Bitmap, String>)>,

    show_settings: bool,
    draft_host: String,
    draft_dir: String,
    draft_timeout: i64,
    draft_upload_shortcut: String,
    draft_after_shortcut: String,
    draft_enabled: bool,
    settings_loaded: bool,
}

impl Default for Page {
    fn default() -> Self {
        Self {
            initial_inspect_sent: false,
            initial_history_sent: false,
            initial_settings_sent: false,
            last_snapshot_sig: String::new(),

            ready: false,
            status_summary: String::new(),
            destination_host: String::new(),
            destination_dir: String::new(),
            upload_shortcut: String::new(),
            after_upload_shortcut: String::new(),
            timeout_seconds: 30,
            enabled: true,
            checks: Vec::new(),

            feedback_tone: Tone::Neutral,
            feedback_text: String::new(),
            last_uploaded_path: String::new(),
            pending_local_save: None,
            local_save_feedback: None,

            history: Vec::new(),
            selected_index: 0,
            preview_cache: None,

            show_settings: false,
            draft_host: String::new(),
            draft_dir: String::new(),
            draft_timeout: 30,
            draft_upload_shortcut: String::new(),
            draft_after_shortcut: String::new(),
            draft_enabled: true,
            settings_loaded: false,
        }
    }
}

impl Page {
    /// Renders the Paste Image page and emits at most one host command per frame.
    pub fn show(&mut self, ui: &mut Ui<'_>, snapshot: &Value) -> Option<(String, Value)> {
        let mut emitted: Option<(String, Value)> = None;
        let busy = snapshot
            .get("_busy")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let error_text = read_error(snapshot);

        self.ingest_snapshot(snapshot, &error_text);
        self.handle_local_save_dialog(ui);

        if !busy {
            if !self.initial_inspect_sent {
                self.initial_inspect_sent = true;
                emit(&mut emitted, "paste-image.inspect", json!({}));
            } else if !self.initial_history_sent && !self.status_summary.is_empty() {
                self.initial_history_sent = true;
                emit(&mut emitted, "paste-image.history", json!({}));
            }
        }

        let wide = ui.available_width() >= 680.0;

        ui.scroll().w_fill().h_fill().children(|ui| {
            ui.column().w_fill().p(16).gap(12).children(|ui| {
                // Top compact status cards (no page title / global nav).
                self.render_status_cards(ui, wide, busy);

                // Action bar.
                self.render_actions(ui, busy, &mut emitted);

                if busy {
                    ui.progress(None).w_fill();
                }

                // Feedback / error banner.
                if !error_text.is_empty() {
                    ui.alert(&error_text).title("操作失败").danger();
                } else if !self.feedback_text.is_empty() {
                    let text = self.feedback_text.clone();
                    let tone = self.feedback_tone;
                    let copy_path = self.last_uploaded_path.clone();
                    ui.column().w_fill().gap(6).children(|ui| {
                        ui.alert(&text).tone(tone);
                        if !copy_path.is_empty() && tone == Tone::Success {
                            ui.flow().gap(8).items_center().children(|ui| {
                                if ui.button("复制路径").outline().small().clicked() {
                                    ui.copy_text(&copy_path);
                                }
                                if ui
                                    .button("粘贴到前台")
                                    .outline()
                                    .small()
                                    .disabled(busy)
                                    .clicked()
                                {
                                    emit(
                                        &mut emitted,
                                        "paste-image.paste",
                                        json!({ "text": copy_path }),
                                    );
                                }
                            });
                        }
                    });
                }
                if let Some((tone, text)) = &self.local_save_feedback {
                    ui.alert(text).tone(*tone);
                }

                // Collapsible settings panel (user explicitly opens & clicks save).
                if self.show_settings {
                    self.render_settings_card(ui, busy, &mut emitted);
                }

                // Preview + history split layout.
                if wide {
                    ui.grid_cols(2).gap(12).children(|ui| {
                        self.render_preview_card(ui);
                        self.render_history_card(ui, &mut emitted);
                    });
                } else {
                    self.render_preview_card(ui);
                    self.render_history_card(ui, &mut emitted);
                }

                // Environment checks footer.
                if !self.checks.is_empty() {
                    self.render_checks_card(ui);
                }
            });
        });

        emitted
    }

    fn ingest_snapshot(&mut self, snapshot: &Value, error_text: &str) {
        let sig = serde_json::to_string(snapshot).unwrap_or_default();
        if sig == self.last_snapshot_sig {
            return;
        }
        self.last_snapshot_sig = sig;

        if !error_text.is_empty() {
            return;
        }

        let cmd = snapshot
            .get("_command")
            .and_then(Value::as_str)
            .unwrap_or("");
        match cmd {
            "paste-image.inspect" => {
                let state = snapshot.get("State").and_then(Value::as_str).unwrap_or("");
                self.ready = state.eq_ignore_ascii_case("running");
                self.status_summary = snapshot
                    .get("Summary")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                self.destination_host = snapshot
                    .get("remoteHost")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                self.destination_dir = snapshot
                    .get("remoteDirectory")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                self.upload_shortcut = snapshot
                    .get("uploadShortcut")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                self.after_upload_shortcut = snapshot
                    .get("afterUploadShortcut")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if let Some(t) = snapshot.get("uploadTimeoutSeconds").and_then(Value::as_i64) {
                    self.timeout_seconds = t;
                }
                if let Some(e) = snapshot.get("enabled").and_then(Value::as_bool) {
                    self.enabled = e;
                }
                if let Some(arr) = snapshot.get("checks").and_then(Value::as_array) {
                    self.checks = arr
                        .iter()
                        .map(|c| CheckRow {
                            label: c
                                .get("Label")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string(),
                            ok: c.get("Ok").and_then(Value::as_bool).unwrap_or(false),
                            message: c
                                .get("Message")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string(),
                        })
                        .collect();
                }
                if !self.settings_loaded {
                    self.sync_draft_from_inspect();
                }
            }
            "paste-image.history" => {
                if let Some(arr) = snapshot.get("items").and_then(Value::as_array) {
                    self.history = arr
                        .iter()
                        .take(MAX_VISIBLE_HISTORY)
                        .map(parse_history_item)
                        .collect();
                    if self.selected_index >= self.history.len() {
                        self.selected_index = 0;
                    }
                    self.ensure_selected_preview();
                }
                if snapshot
                    .get("historyReadError")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                {
                    self.feedback_tone = Tone::Warning;
                    self.feedback_text =
                        "上传历史文件无法解析，已保留原文件未被覆盖。".to_string();
                }
            }
            "paste-image.upload" => {
                let item = parse_history_item(snapshot);
                let total_ms = snapshot
                    .get("totalMilliseconds")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0);
                let shortcut_note = snapshot
                    .get("afterUploadShortcutState")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let timing_text = if total_ms > 0.0 {
                    format!("（{total_ms:.0} ms）")
                } else {
                    String::new()
                };
                let paste_note = match shortcut_note {
                    "sent" => "，已发送粘贴快捷键。",
                    "disabled" => "，自动粘贴已禁用。",
                    "permission-required" => "，自动粘贴需要辅助功能授权。",
                    "unavailable" => "，当前平台不支持自动粘贴。",
                    "failed" => "，自动粘贴发送失败。",
                    _ => "。",
                };
                self.feedback_tone = Tone::Success;
                self.last_uploaded_path = item.remote_path.clone();
                self.feedback_text = format!(
                    "上传成功{timing_text}，远端路径已复制：{}{paste_note}",
                    item.remote_path
                );
                if !item.remote_path.is_empty() {
                    self.history
                        .retain(|existing| existing.remote_path != item.remote_path);
                    self.history.insert(0, item);
                    if self.history.len() > MAX_VISIBLE_HISTORY {
                        self.history.truncate(MAX_VISIBLE_HISTORY);
                    }
                    self.selected_index = 0;
                    self.ensure_selected_preview();
                }
            }
            "paste-image.clipboard.probe" => {
                let w = snapshot.get("Width").and_then(Value::as_i64).unwrap_or(0);
                let h = snapshot.get("Height").and_then(Value::as_i64).unwrap_or(0);
                let size = snapshot
                    .get("SizeBytes")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let native = snapshot
                    .get("UsedNativePng")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let source = if native { "原生 PNG" } else { "转换 PNG" };
                self.feedback_tone = Tone::Accent;
                self.last_uploaded_path.clear();
                self.feedback_text =
                    format!("剪贴板图片：{w} × {h} · {}（{source}）", format_bytes(size));
            }
            "paste-image.notification.test" => {
                self.feedback_tone = Tone::Success;
                self.last_uploaded_path.clear();
                self.feedback_text = "系统通知已发送。".to_string();
            }
            "paste-image.settings.get" | "paste-image.settings.set" => {
                if let Some(values) = snapshot.get("values") {
                    self.draft_host = values
                        .get("remoteHost")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    self.draft_dir = values
                        .get("remoteDirectory")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    self.draft_timeout = values
                        .get("uploadTimeoutSeconds")
                        .and_then(Value::as_i64)
                        .unwrap_or(30)
                        .clamp(5, 300);
                    self.draft_upload_shortcut = values
                        .get("uploadShortcut")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    self.draft_after_shortcut = values
                        .get("afterUploadShortcut")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    self.draft_enabled = values
                        .get("enabled")
                        .and_then(Value::as_bool)
                        .unwrap_or(true);
                    self.settings_loaded = true;
                    self.destination_host = self.draft_host.clone();
                    self.destination_dir = self.draft_dir.clone();
                    self.timeout_seconds = self.draft_timeout;
                    self.upload_shortcut = self.draft_upload_shortcut.clone();
                    self.after_upload_shortcut = self.draft_after_shortcut.clone();
                    self.enabled = self.draft_enabled;
                }
                if cmd == "paste-image.settings.set" {
                    self.feedback_tone = Tone::Success;
                    self.last_uploaded_path.clear();
                    self.feedback_text = "设置已保存。".to_string();
                }
            }
            "paste-image.clipboard.copy" => {
                self.feedback_tone = Tone::Success;
                self.feedback_text = "路径已写入剪贴板。".to_string();
            }
            "paste-image.paste" => {
                let sent = snapshot
                    .get("sent")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let state_str = snapshot
                    .get("state")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                self.feedback_tone = if sent { Tone::Success } else { Tone::Warning };
                self.feedback_text = match state_str {
                    "sent" => "已将路径写入剪贴板并发送粘贴快捷键。".to_string(),
                    "disabled" => "自动粘贴快捷键已禁用（可在设置中配置）。".to_string(),
                    "permission-required" => {
                        "需要系统辅助功能授权才能发送粘贴快捷键。".to_string()
                    }
                    _ => snapshot
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("发送粘贴快捷键失败。")
                        .to_string(),
                };
            }
            "paste-image.cancel" => {
                self.feedback_tone = Tone::Warning;
                self.last_uploaded_path.clear();
                self.feedback_text = "已请求取消当前上传。".to_string();
            }
            _ => {}
        }

        if matches!(
            cmd,
            "paste-image.upload"
                | "paste-image.clipboard.probe"
                | "paste-image.notification.test"
                | "paste-image.settings.set"
                | "paste-image.clipboard.copy"
                | "paste-image.paste"
                | "paste-image.cancel"
        ) || (cmd == "paste-image.history"
            && snapshot
                .get("historyReadError")
                .and_then(Value::as_bool)
                .unwrap_or(false))
        {
            self.local_save_feedback = None;
        }
    }

    fn request_local_save(&mut self, ui: &mut Ui<'_>) {
        let Some(image) = ui.clipboard_image() else {
            self.pending_local_save = None;
            self.set_local_save_feedback(
                Tone::Warning,
                "剪贴板中没有可保存的图片，请先复制一张图片。".to_string(),
            );
            return;
        };
        match validate_save_image(image) {
            Ok(validated) => {
                self.pending_local_save = Some(validated);
                self.local_save_feedback = None;
                ui.show_file_dialog(
                    LOCAL_SAVE_DIALOG_KEY,
                    FileDialog::save_file()
                        .title("保存剪贴板图片")
                        .file_name(DEFAULT_LOCAL_SAVE_NAME)
                        .filter("PNG 图片", &["png"]),
                );
            }
            Err(reason) => {
                self.pending_local_save = None;
                self.set_local_save_feedback(Tone::Warning, reason);
            }
        }
    }

    fn handle_local_save_dialog(&mut self, ui: &Ui<'_>) {
        let Some(outcome) = ui.file_dialog_outcome(LOCAL_SAVE_DIALOG_KEY) else {
            return;
        };
        match outcome {
            FileDialogOutcome::Chosen([path]) => {
                let Some(image) = self.pending_local_save.take() else {
                    self.set_local_save_feedback(
                        Tone::Warning,
                        "没有待保存的图片，请重新点击保存。".to_string(),
                    );
                    return;
                };
                match write_png_exclusively(path, &image) {
                    Ok(saved_path) => {
                        let (width, height) = image.size();
                        self.set_local_save_feedback(
                            Tone::Success,
                            format!(
                                "已保存到本地：{}（{width} × {height} · {}）",
                                saved_path.display(),
                                format_bytes(image.png().len() as i64)
                            ),
                        );
                    }
                    Err(reason) => {
                        self.set_local_save_feedback(Tone::Warning, reason);
                    }
                }
            }
            FileDialogOutcome::Chosen(_) => {
                self.pending_local_save = None;
                self.set_local_save_feedback(
                    Tone::Warning,
                    "保存路径无效，请选择单个文件。".to_string(),
                );
            }
            FileDialogOutcome::Cancelled => {
                self.pending_local_save = None;
                self.set_local_save_feedback(Tone::Neutral, "已取消本地保存。".to_string());
            }
            FileDialogOutcome::Unavailable => {
                self.pending_local_save = None;
                self.set_local_save_feedback(
                    Tone::Warning,
                    "当前系统无法打开保存对话框，未写入文件。".to_string(),
                );
            }
            _ => {
                self.pending_local_save = None;
            }
        }
    }

    fn set_local_save_feedback(&mut self, tone: Tone, text: String) {
        self.feedback_text.clear();
        self.last_uploaded_path.clear();
        self.local_save_feedback = Some((tone, text));
    }

    fn sync_draft_from_inspect(&mut self) {
        self.draft_host = self.destination_host.clone();
        self.draft_dir = self.destination_dir.clone();
        self.draft_timeout = self.timeout_seconds.clamp(5, 300);
        self.draft_upload_shortcut = self.upload_shortcut.clone();
        self.draft_after_shortcut = self.after_upload_shortcut.clone();
        self.draft_enabled = self.enabled;
    }

    fn render_status_cards(&mut self, ui: &mut Ui<'_>, wide: bool, busy: bool) {
        let dest_text = if !self.initial_inspect_sent || self.status_summary.is_empty() {
            "等待查询状态…".to_string()
        } else if self.destination_host.trim().is_empty() {
            format!("未配置远程主机（{}）", self.destination_dir)
        } else {
            format!("{}:{}", self.destination_host, self.destination_dir)
        };
        let badge_label = if busy {
            "执行中"
        } else if self.status_summary.is_empty() {
            "未检查"
        } else if self.ready {
            "已就绪"
        } else {
            "需要检查"
        };
        let badge_tone = if busy {
            Tone::Accent
        } else if self.status_summary.is_empty() {
            Tone::Neutral
        } else if self.ready {
            Tone::Success
        } else {
            Tone::Warning
        };
        let shortcut_display = if self.upload_shortcut.is_empty() {
            "未读取".to_string()
        } else {
            self.upload_shortcut.clone()
        };
        let after_display = if self.after_upload_shortcut.is_empty() {
            "已禁用".to_string()
        } else {
            self.after_upload_shortcut.clone()
        };
        let summary = if self.status_summary.is_empty() {
            "点击“刷新状态”检查 OpenSSH、剪贴板与远程目标配置。".to_string()
        } else {
            self.status_summary.clone()
        };

        let render_dest = |ui: &mut Ui<'_>| {
            ui.card().p(14).gap(8).children(|ui| {
                ui.row().w_fill().justify_between().items_center().children(|ui| {
                    ui.text("上传目标").text_sm().muted();
                    ui.kbd(&shortcut_display);
                });
                ui.text(&dest_text).font_semibold().mono().truncate().w_fill();
                ui.text(format!(
                    "超时 {} 秒 · 上传后粘贴：{}",
                    self.timeout_seconds, after_display
                ))
                .text_sm()
                .muted();
            });
        };

        let render_health = |ui: &mut Ui<'_>| {
            ui.card().p(14).gap(8).children(|ui| {
                ui.row().w_fill().justify_between().items_center().children(|ui| {
                    ui.text("连接状态").text_sm().muted();
                    ui.badge(badge_label).tone(badge_tone);
                });
                ui.text(&summary).line_clamp(2).w_fill();
                if !self.enabled {
                    ui.badge("插件已禁用").warning();
                }
            });
        };

        if wide {
            ui.grid_cols(2).gap(12).children(|ui| {
                render_dest(ui);
                render_health(ui);
            });
        } else {
            render_dest(ui);
            render_health(ui);
        }
    }

    fn render_actions(
        &mut self,
        ui: &mut Ui<'_>,
        busy: bool,
        emitted: &mut Option<(String, Value)>,
    ) {
        ui.flow().w_fill().gap(8).items_center().children(|ui| {
            if ui
                .button("上传剪贴板图片")
                .primary()
                .disabled(busy || !self.enabled)
                .clicked()
            {
                emit(emitted, "paste-image.upload", json!({}));
            }
            if ui
                .button("保存剪贴板图片")
                .outline()
                .tooltip("仅在点击时读取剪贴板，通过系统保存对话框导出 PNG")
                .clicked()
            {
                self.request_local_save(ui);
            }
            if ui.button("探测剪贴板").outline().disabled(busy).clicked() {
                emit(emitted, "paste-image.clipboard.probe", json!({}));
            }
            if ui.button("刷新状态").outline().disabled(busy).clicked() {
                emit(emitted, "paste-image.inspect", json!({}));
            }
            if ui.button("刷新记录").outline().disabled(busy).clicked() {
                emit(emitted, "paste-image.history", json!({}));
            }
            if ui.button("测试通知").ghost().disabled(busy).clicked() {
                emit(emitted, "paste-image.notification.test", json!({}));
            }
            if busy && ui.button("取消").danger().clicked() {
                emit(emitted, "paste-image.cancel", json!({}));
            }
            let settings_label = if self.show_settings {
                "收起设置"
            } else {
                "设置"
            };
            if ui.button(settings_label).outline().clicked() {
                self.show_settings = !self.show_settings;
                if self.show_settings && !self.initial_settings_sent {
                    self.initial_settings_sent = true;
                    emit(emitted, "paste-image.settings.get", json!({}));
                }
            }
        });
    }

    fn render_settings_card(
        &mut self,
        ui: &mut Ui<'_>,
        busy: bool,
        emitted: &mut Option<(String, Value)>,
    ) {
        ui.card().p(14).gap(10).children(|ui| {
            ui.row().w_fill().justify_between().items_center().children(|ui| {
                ui.text("设置").font_semibold();
                if ui.button("重新读取").ghost().small().disabled(busy).clicked() {
                    emit(emitted, "paste-image.settings.get", json!({}));
                }
            });
            ui.text("OpenSSH 认证沿用本机 SSH 配置，自动以 BatchMode 上传；自动粘贴留空即禁用。")
                .text_sm()
                .muted();
            ui.separator();

            ui.field("SSH 主机")
                .description("OpenSSH 配置别名、主机名或 user@host")
                .children(|ui| {
                    ui.text_input(&mut self.draft_host)
                        .placeholder("chris")
                        .mono()
                        .w_fill();
                });

            ui.field("远端目录")
                .description("绝对 POSIX 路径，不含 .. 或空格")
                .children(|ui| {
                    ui.text_input(&mut self.draft_dir)
                        .placeholder("/tmp")
                        .mono()
                        .w_fill();
                });

            ui.grid_cols(2).gap(10).children(|ui| {
                ui.field("上传超时（秒）").children(|ui| {
                    ui.number_input(&mut self.draft_timeout, 5..=300)
                        .step(5)
                        .w_fill();
                });
                ui.field("启用状态").children(|ui| {
                    ui.switch(&mut self.draft_enabled, "允许上传剪贴板图片");
                });
            });

            ui.grid_cols(2).gap(10).children(|ui| {
                ui.field("上传快捷键")
                    .description("由宿主注册全局热键")
                    .children(|ui| {
                        ui.text_input(&mut self.draft_upload_shortcut)
                            .placeholder("Ctrl+Alt+V")
                            .mono()
                            .w_fill();
                    });
                ui.field("上传后粘贴快捷键")
                    .description("macOS 通常使用 Win+V（Cmd+V）")
                    .children(|ui| {
                        ui.text_input(&mut self.draft_after_shortcut)
                            .placeholder("留空禁用")
                            .mono()
                            .w_fill();
                    });
            });

            ui.row().gap(8).children(|ui| {
                if ui.button("保存设置").primary().disabled(busy).clicked() {
                    emit(
                        emitted,
                        "paste-image.settings.set",
                        json!({
                            "values": {
                                "remoteHost": self.draft_host.trim(),
                                "remoteDirectory": self.draft_dir.trim(),
                                "uploadTimeoutSeconds": self.draft_timeout,
                                "uploadShortcut": self.draft_upload_shortcut.trim(),
                                "afterUploadShortcut": self.draft_after_shortcut.trim(),
                                "enabled": self.draft_enabled,
                            }
                        }),
                    );
                }
            });
        });
    }

    fn render_preview_card(&mut self, ui: &mut Ui<'_>) {
        self.ensure_selected_preview();
        let selected = self.history.get(self.selected_index).cloned();

        ui.card().p(14).gap(8).children(|ui| {
            ui.text("图片预览").font_semibold();
            ui.text("默认显示最近一次上传，点击右侧记录可切换")
                .text_sm()
                .muted();

            let t = ui.theme();
            ui.column()
                .w_fill()
                .h(240)
                .center()
                .bg_muted()
                .rounded_md()
                .border(1, t.border)
                .children(|ui| match (&selected, &self.preview_cache) {
                    (Some(_), Some((_, Ok(bitmap)))) => {
                        let (bw, bh) = bitmap.size();
                        let (dw, dh) = fit_box(bw, bh, 380.0, 220.0);
                        ui.image(bitmap).size(dw, dh).alt("最近上传图片预览");
                    }
                    (Some(_), Some((_, Err(reason)))) => {
                        ui.text(reason).text_sm().muted();
                    }
                    _ => {
                        ui.text("暂无可显示的本地预览。").text_sm().muted();
                    }
                });

            if let Some(item) = selected {
                ui.text(format!(
                    "{} × {}  ·  {}",
                    item.width,
                    item.height,
                    format_bytes(item.size_bytes)
                ))
                .text_sm()
                .muted();
                ui.text(&item.remote_path).text_sm().mono().selectable().truncate().w_fill();
            }
        });
    }

    fn render_history_card(
        &mut self,
        ui: &mut Ui<'_>,
        emitted: &mut Option<(String, Value)>,
    ) {
        ui.card().p(14).gap(8).children(|ui| {
            ui.row().w_fill().justify_between().items_center().children(|ui| {
                ui.text("最近上传记录").font_semibold();
                if ui.button("刷新").ghost().small().clicked() {
                    emit(emitted, "paste-image.history", json!({}));
                }
            });

            if self.history.is_empty() {
                ui.text("暂无上传记录").text_sm().muted();
                return;
            }

            let selected_idx = self.selected_index;
            let items = self.history.clone();
            let mut next_selected = selected_idx;

            ui.scroll().w_fill().h(260).gap(4).children(|ui| {
                for (idx, item) in items.iter().enumerate() {
                    let is_selected = idx == selected_idx;
                    ui.key(idx, |ui| {
                        let t = ui.theme();
                        let bg = if is_selected { t.muted } else { t.surface };
                        ui.row()
                            .w_fill()
                            .p(8)
                            .gap(8)
                            .bg(bg)
                            .rounded_md()
                            .border(1, if is_selected { t.border_strong } else { t.border })
                            .items_center()
                            .children(|ui| {
                                ui.column().w_fill().gap(2).children(|ui| {
                                    let label = short_remote_label(&item.remote_path);
                                    if ui
                                        .button(label)
                                        .ghost()
                                        .small()
                                        .w_fill()
                                        .tooltip(&item.remote_path)
                                        .clicked()
                                    {
                                        next_selected = idx;
                                    }
                                    ui.text(format!(
                                        "{}  ·  {} × {}  ·  {}",
                                        short_timestamp(&item.uploaded_at),
                                        item.width,
                                        item.height,
                                        format_bytes(item.size_bytes)
                                    ))
                                    .text_sm()
                                    .muted();
                                });
                                if ui.button("复制").outline().small().clicked() {
                                    ui.copy_text(&item.remote_path);
                                    self.local_save_feedback = None;
                                    self.feedback_tone = Tone::Success;
                                    self.last_uploaded_path = item.remote_path.clone();
                                    self.feedback_text = format!("路径已复制：{}", item.remote_path);
                                }
                            });
                    });
                }
            });

            if next_selected != self.selected_index {
                self.selected_index = next_selected;
                self.ensure_selected_preview();
            }
        });
    }

    fn render_checks_card(&mut self, ui: &mut Ui<'_>) {
        ui.card().p(14).gap(6).children(|ui| {
            ui.text("环境检查").font_semibold();
            for check in &self.checks {
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    ui.badge(if check.ok { "正常" } else { "异常" })
                        .tone(if check.ok { Tone::Success } else { Tone::Warning });
                    ui.text(&check.label).font_medium();
                    ui.text(&check.message).text_sm().muted().truncate().w_fill();
                });
            }
        });
    }

    fn ensure_selected_preview(&mut self) {
        let Some(item) = self.history.get(self.selected_index) else {
            self.preview_cache = None;
            return;
        };
        let path = &item.local_preview_path;
        if path.is_empty() {
            self.preview_cache = Some((
                String::new(),
                Err("这条记录没有本地预览路径。".to_string()),
            ));
            return;
        }
        if let Some((cached_path, _)) = &self.preview_cache
            && cached_path == path
        {
            return;
        }
        let result = load_local_png_preview(path);
        self.preview_cache = Some((path.clone(), result));
    }
}

fn validate_save_image(image: ClipboardImage) -> Result<ClipboardImage, String> {
    check_save_image_bounds(image.size(), image.png().len())?;
    let validated = ClipboardImage::from_png(image.into_png())
        .ok_or_else(|| "剪贴板图片不是有效的 PNG 数据，无法保存。".to_string())?;
    check_save_image_bounds(validated.size(), validated.png().len())?;
    Ok(validated)
}

fn check_save_image_bounds((width, height): (u32, u32), png_len: usize) -> Result<(), String> {
    if width == 0 || height == 0 {
        return Err("剪贴板图片尺寸无效，无法保存。".to_string());
    }
    let decoded_bytes = u64::from(width)
        .checked_mul(u64::from(height))
        .and_then(|px| px.checked_mul(4));
    if decoded_bytes.is_none_or(|bytes| bytes > MAX_SAVE_IMAGE_DECODED_BYTES) {
        return Err("剪贴板图片分辨率过大，无法保存。".to_string());
    }
    if png_len == 0 || png_len > MAX_SAVE_IMAGE_BYTES {
        return Err("剪贴板图片为空或超过 64 MB 限制，无法保存。".to_string());
    }
    Ok(())
}

fn normalize_png_save_path(path: &Path) -> Result<PathBuf, String> {
    if path.as_os_str().is_empty() || path.file_name().is_none() {
        return Err("保存路径无效，未写入文件。".to_string());
    }
    if path.is_dir() {
        return Err("保存路径是文件夹，未写入文件。".to_string());
    }
    let has_png_ext = path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("png"))
        || path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.eq_ignore_ascii_case(".png"));
    if has_png_ext {
        return Ok(path.to_path_buf());
    }
    let mut normalized = path.as_os_str().to_os_string();
    normalized.push(".png");
    let target = PathBuf::from(normalized);
    if target.is_dir() {
        return Err("保存路径是文件夹，未写入文件。".to_string());
    }
    Ok(target)
}

fn write_png_exclusively(path: &Path, image: &ClipboardImage) -> Result<PathBuf, String> {
    check_save_image_bounds(image.size(), image.png().len())?;
    let target = normalize_png_save_path(path)?;
    let mut file = match OpenOptions::new().write(true).create_new(true).open(&target) {
        Ok(file) => file,
        Err(err) if err.kind() == ErrorKind::AlreadyExists => {
            return Err("目标文件已存在，未覆盖原文件，请选择新的文件名。".to_string());
        }
        Err(err) if err.kind() == ErrorKind::NotFound => {
            return Err("保存目录不存在，未写入文件。".to_string());
        }
        Err(err) if err.kind() == ErrorKind::PermissionDenied => {
            return Err("没有写入该位置的权限，未写入文件。".to_string());
        }
        Err(err) => return Err(format!("无法创建文件：{err}")),
    };
    if let Err(err) = file.write_all(image.png()).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = std::fs::remove_file(&target);
        return Err(format!("写入 PNG 文件失败：{err}"));
    }
    Ok(target)
}

fn load_local_png_preview(path: &str) -> Result<Bitmap, String> {
    let p = Path::new(path);
    let meta = std::fs::metadata(p).map_err(|_| "这张图片的本地预览已经不在，无法显示。".to_string())?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_PREVIEW_FILE_BYTES {
        return Err("本地预览文件无效或过大，无法显示。".to_string());
    }
    let bytes = std::fs::read(p).map_err(|_| "无法读取本地预览文件。".to_string())?;
    Bitmap::from_png(&bytes).map_err(|_| "本地预览文件不是有效的 PNG 图片。".to_string())
}

fn fit_box(width: u32, height: u32, max_w: f32, max_h: f32) -> (f32, f32) {
    if width == 0 || height == 0 {
        return (1.0, 1.0);
    }
    let (wf, hf) = (width as f32, height as f32);
    let scale = (max_w / wf).min(max_h / hf).min(1.0).max(0.01);
    (wf * scale, hf * scale)
}

fn parse_history_item(val: &Value) -> HistoryItem {
    let get_str = |a: &str, b: &str| {
        val.get(a)
            .or_else(|| val.get(b))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    };
    let get_i64 = |a: &str, b: &str| {
        val.get(a)
            .or_else(|| val.get(b))
            .and_then(Value::as_i64)
            .unwrap_or(0)
    };
    HistoryItem {
        remote_path: get_str("RemotePath", "remotePath"),
        local_preview_path: get_str("LocalPreviewPath", "localPreviewPath"),
        uploaded_at: get_str("UploadedAt", "uploadedAt"),
        width: get_i64("Width", "width"),
        height: get_i64("Height", "height"),
        size_bytes: get_i64("SizeBytes", "sizeBytes"),
    }
}

fn read_error(snapshot: &Value) -> String {
    match snapshot.get("_error") {
        Some(Value::String(s)) => s.trim().to_string(),
        Some(Value::Object(obj)) => obj
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string(),
        _ => String::new(),
    }
}

fn emit(slot: &mut Option<(String, Value)>, command: &str, args: Value) {
    if slot.is_none() {
        *slot = Some((command.to_string(), args));
    }
}

fn short_remote_label(path: &str) -> &str {
    path.rsplit('/').next().filter(|s| !s.is_empty()).unwrap_or(path)
}

fn short_timestamp(raw: &str) -> String {
    raw.replace('T', " ")
        .chars()
        .take(19)
        .collect()
}

fn format_bytes(bytes: i64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.0} KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cpui::{App, Context, Offscreen, Theme};

    struct PageHarness {
        page: Page,
        snapshot: Value,
        emitted: Vec<(String, Value)>,
    }

    impl App for PageHarness {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            if let Some(cmd) = self.page.show(ui, &self.snapshot) {
                self.emitted.push(cmd);
            }
        }
    }

    #[test]
    fn paste_image_page_emits_initial_flow_and_renders_upload_and_paste_states() {
        let mut harness = PageHarness {
            page: Page::default(),
            snapshot: json!({}),
            emitted: Vec::new(),
        };
        let mut target = Offscreen::new(900.0, 700.0, 1.0).unwrap();
        let mut ctx = Context::new(Theme::light());

        ctx.frame(&mut target, &mut harness);
        assert_eq!(harness.emitted.len(), 1);
        assert_eq!(harness.emitted[0].0, "paste-image.inspect");

        harness.snapshot = json!({
            "_command": "paste-image.inspect",
            "State": "running",
            "Summary": "Ready to upload clipboard images to chris:/tmp.",
            "remoteHost": "chris",
            "remoteDirectory": "/tmp",
            "uploadTimeoutSeconds": 30,
            "uploadShortcut": "Ctrl+Alt+V",
            "afterUploadShortcut": "Ctrl+Shift+V",
            "enabled": true,
            "checks": [
                { "Label": "OpenSSH ssh", "Ok": true, "Message": "Available." },
                { "Label": "Native clipboard", "Ok": true, "Message": "Available." }
            ]
        });
        ctx.frame(&mut target, &mut harness);
        assert!(harness.page.ready);
        assert_eq!(harness.emitted.last().unwrap().0, "paste-image.history");

        harness.snapshot = json!({
            "_command": "paste-image.upload",
            "RemotePath": "/tmp/paste-image-1.png",
            "LocalPreviewPath": "",
            "UploadedAt": "2026-12-26T04:00:00Z",
            "Width": 640,
            "Height": 480,
            "SizeBytes": 2048,
            "totalMilliseconds": 142.5,
            "afterUploadShortcutState": "sent"
        });
        ctx.frame(&mut target, &mut harness);
        assert_eq!(harness.page.history.len(), 1);
        assert_eq!(harness.page.last_uploaded_path, "/tmp/paste-image-1.png");
        assert!(harness.page.feedback_text.contains("已发送粘贴快捷键"));

        harness.snapshot = json!({
            "_command": "paste-image.paste",
            "sent": false,
            "state": "permission-required"
        });
        let mut target_narrow = Offscreen::new(480.0, 800.0, 1.0).unwrap();
        ctx.frame(&mut target_narrow, &mut harness);
        assert_eq!(harness.page.feedback_tone, Tone::Warning);
        assert!(harness.page.feedback_text.contains("辅助功能"));
    }

    const ONE_BY_ONE_PNG: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, b'I', b'H', b'D',
        b'R', 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90,
        0x77, 0x53, 0xDE, 0x00, 0x00, 0x00, 0x0C, b'I', b'D', b'A', b'T', 0x78, 0x9C, 0x63, 0xF8,
        0xCF, 0xC0, 0x00, 0x00, 0x03, 0x01, 0x01, 0x00, 0xC9, 0xFE, 0x92, 0xEF, 0x00, 0x00, 0x00,
        0x00, b'I', b'E', b'N', b'D', 0xAE, 0x42, 0x60, 0x82,
    ];

    #[derive(Clone)]
    enum StagedClipboard {
        Image(ClipboardImage),
        Text(&'static str),
    }

    struct LocalSaveHarness {
        page: Page,
        snapshot: Value,
        staged_clipboard: StagedClipboard,
        emitted: Vec<(String, Value)>,
    }

    impl App for LocalSaveHarness {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            match &self.staged_clipboard {
                StagedClipboard::Image(image) => ui.copy_image(image.clone()),
                StagedClipboard::Text(text) => ui.copy_text(text),
            }
            if let Some(cmd) = self.page.show(ui, &self.snapshot) {
                self.emitted.push(cmd);
            }
        }
    }

    fn click_button(
        ctx: &mut Context,
        target: &mut Offscreen,
        harness: &mut LocalSaveHarness,
        label: &str,
    ) -> cpui::FrameOutput {
        use cpui::accesskit::{Action, ActionRequest, Role, TreeId};

        let tree = ctx.accessibility();
        let (node_id, _) = tree
            .nodes
            .iter()
            .find(|(_, node)| node.role() == Role::Button && node.label() == Some(label))
            .unwrap_or_else(|| panic!("missing button: {label}"));
        assert!(ctx.accessibility_action(ActionRequest {
            action: Action::Click,
            target_tree: TreeId::ROOT,
            target_node: *node_id,
            data: None,
        }));
        ctx.frame(target, harness)
    }

    #[test]
    fn paste_image_local_save_is_explicit() {
        let dir = tempfile::tempdir().unwrap();
        let sample = ClipboardImage::from_png(ONE_BY_ONE_PNG).unwrap();
        assert!(check_save_image_bounds((1, 1), ONE_BY_ONE_PNG.len()).is_ok());
        assert!(check_save_image_bounds((0, 1), ONE_BY_ONE_PNG.len()).is_err());
        assert!(check_save_image_bounds((u32::MAX, u32::MAX), ONE_BY_ONE_PNG.len()).is_err());
        assert!(check_save_image_bounds((1, 1), 0).is_err());
        assert!(check_save_image_bounds((1, 1), MAX_SAVE_IMAGE_BYTES + 1).is_err());
        assert!(write_png_exclusively(dir.path(), &sample).is_err());

        let mut harness = LocalSaveHarness {
            page: Page::default(),
            snapshot: json!({}),
            staged_clipboard: StagedClipboard::Image(sample.clone()),
            emitted: Vec::new(),
        };
        let mut target = Offscreen::new(900.0, 700.0, 1.0).unwrap();
        let mut ctx = Context::new(Theme::light());

        // First render must never read the clipboard or open a save dialog.
        let output = ctx.frame(&mut target, &mut harness);
        assert!(output.file_dialog.is_none());
        assert!(harness.page.pending_local_save.is_none());
        assert!(harness.page.local_save_feedback.is_none());
        assert_eq!(harness.emitted.len(), 1);
        assert_eq!(harness.emitted[0].0, "paste-image.inspect");

        // No remote host configured and upload disabled: still no automatic save/read.
        harness.snapshot = json!({
            "_command": "paste-image.inspect",
            "State": "degraded",
            "Summary": "未配置远程主机",
            "remoteHost": "",
            "remoteDirectory": "/tmp",
            "uploadTimeoutSeconds": 30,
            "enabled": false,
            "checks": []
        });
        let output = ctx.frame(&mut target, &mut harness);
        assert!(!harness.page.ready);
        assert!(harness.page.destination_host.is_empty());
        assert!(output.file_dialog.is_none());
        assert!(harness.page.pending_local_save.is_none());
        assert!(harness.page.local_save_feedback.is_none());
        assert_eq!(harness.emitted.len(), 2);
        assert_eq!(harness.emitted[1].0, "paste-image.history");
        let emitted_before = harness.emitted.len();

        // Explicit click with no image in clipboard warns and does not open a dialog.
        harness.staged_clipboard = StagedClipboard::Text("not-an-image");
        let output = click_button(&mut ctx, &mut target, &mut harness, "保存剪贴板图片");
        assert!(output.file_dialog.is_none());
        assert!(harness.page.pending_local_save.is_none());
        let Some((tone, msg)) = &harness.page.local_save_feedback else {
            panic!("expected missing-image warning");
        };
        assert_eq!(*tone, Tone::Warning);
        assert!(msg.contains("没有可保存的图片"));
        assert_eq!(harness.emitted.len(), emitted_before);

        // Explicit click with an image opens native save_file picker without host/network calls.
        harness.staged_clipboard = StagedClipboard::Image(sample);
        let output = click_button(&mut ctx, &mut target, &mut harness, "保存剪贴板图片");
        assert_eq!(harness.emitted.len(), emitted_before);
        let (dialog_id, dialog) = output.file_dialog.expect("save dialog should open");
        assert_eq!(dialog.kind, cpui::FileDialogKind::SaveFile);
        assert_eq!(dialog.title.as_deref(), Some("保存剪贴板图片"));
        assert_eq!(dialog.file_name.as_deref(), Some(DEFAULT_LOCAL_SAVE_NAME));
        assert_eq!(dialog.filters.len(), 1);
        assert_eq!(dialog.filters[0].extensions, ["png"]);
        assert!(harness.page.pending_local_save.is_some());
        assert!(harness.page.local_save_feedback.is_none());

        // Cancelling the dialog clears pending state and writes no file.
        ctx.input.file_dialog = Some((dialog_id, Vec::new()));
        ctx.frame(&mut target, &mut harness);
        assert!(harness.page.pending_local_save.is_none());
        let Some((tone, msg)) = &harness.page.local_save_feedback else {
            panic!("expected cancel feedback");
        };
        assert_eq!(*tone, Tone::Neutral);
        assert!(msg.contains("已取消"));
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);

        // Existing file is never silently overwritten.
        let existing = dir.path().join("existing.png");
        std::fs::write(&existing, b"keep-me").unwrap();
        let (dialog_id, _) = click_button(&mut ctx, &mut target, &mut harness, "保存剪贴板图片")
            .file_dialog
            .expect("save dialog should open for overwrite check");
        ctx.input.file_dialog = Some((dialog_id, vec![existing.clone()]));
        ctx.frame(&mut target, &mut harness);
        assert_eq!(std::fs::read(&existing).unwrap(), b"keep-me");
        assert!(harness.page.pending_local_save.is_none());
        let Some((tone, msg)) = &harness.page.local_save_feedback else {
            panic!("expected overwrite refusal feedback");
        };
        assert_eq!(*tone, Tone::Warning);
        assert!(msg.contains("未覆盖原文件"));

        // Unavailable dialog reports failure without writing.
        let (dialog_id, _) = click_button(&mut ctx, &mut target, &mut harness, "保存剪贴板图片")
            .file_dialog
            .expect("save dialog should open for unavailable check");
        ctx.input.file_dialog_unavailable = Some(dialog_id);
        ctx.frame(&mut target, &mut harness);
        assert!(harness.page.pending_local_save.is_none());
        let Some((tone, msg)) = &harness.page.local_save_feedback else {
            panic!("expected unavailable dialog feedback");
        };
        assert_eq!(*tone, Tone::Warning);
        assert!(msg.contains("无法打开保存对话框"));

        // New path without .png extension writes valid PNG and stays visible alongside host error.
        harness.snapshot = json!({
            "_command": "paste-image.upload",
            "_error": "remote host missing"
        });
        let (dialog_id, _) = click_button(&mut ctx, &mut target, &mut harness, "保存剪贴板图片")
            .file_dialog
            .expect("save dialog should open for export");
        let chosen = dir.path().join("exported");
        let expected_saved = dir.path().join("exported.png");
        ctx.input.file_dialog = Some((dialog_id, vec![chosen]));
        ctx.frame(&mut target, &mut harness);
        assert_eq!(std::fs::read(&expected_saved).unwrap(), ONE_BY_ONE_PNG);
        assert!(harness.page.pending_local_save.is_none());
        assert!(harness.page.history.is_empty());
        assert_eq!(harness.emitted.len(), emitted_before);
        let Some((tone, msg)) = &harness.page.local_save_feedback else {
            panic!("expected success feedback");
        };
        assert_eq!(*tone, Tone::Success);
        assert!(msg.contains("已保存到本地"));
        assert!(msg.contains("exported.png"));
    }
}
