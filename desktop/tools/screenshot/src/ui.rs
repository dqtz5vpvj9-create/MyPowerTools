//! Native Chinese CPUI (`=0.4.3`) page for `screenshot`.
//!
//! Covers program status, capture/open/install flows, settings, and local image compression.
//! No global navigation/title rendered, no network work on paint, no hardcoded mock state.

use cpui::{FileDialog, FileDialogOutcome, Tone, Ui};
use serde_json::{Value, json};
use std::time::{Duration, Instant};

const KUAIKA_WEBSITE: &str = "https://www.kuaika.app/";
const COMPRESS_PICKER_KEY: &str = "screenshot-compress-files";
const EXE_PICKER_KEY: &str = "screenshot-exe-path";

#[derive(Debug, Clone, Default)]
struct CompressionRow {
    ok: bool,
    name: String,
    output: Option<String>,
    before_bytes: u64,
    after_bytes: u64,
    error: String,
}

pub struct Page {
    initial_status_sent: bool,
    initial_settings_sent: bool,
    last_snapshot_sig: String,

    loaded: bool,
    installed: bool,
    backend_id: String,
    display_name: String,
    executable_path: String,
    running: bool,
    owned_by_module: bool,
    hotkey_note: String,
    install_hint: String,
    summary: String,
    install_state: String,
    install_message: String,
    can_install: bool,
    last_install_poll: Option<Instant>,

    feedback_tone: Tone,
    feedback_text: String,

    // Settings draft (persisted only when user clicks 保存设置).
    draft_backend_index: usize,
    draft_exe_path: String,
    draft_launch_with_mpt: bool,

    // Compression controls & results.
    compress_format_index: usize,
    compress_quality: i32,
    compress_max_edge: i32,
    compress_cancelled: bool,
    compress_results: Vec<CompressionRow>,
}

impl Default for Page {
    fn default() -> Self {
        Self {
            initial_status_sent: false,
            initial_settings_sent: false,
            last_snapshot_sig: String::new(),

            loaded: false,
            installed: false,
            backend_id: String::new(),
            display_name: String::new(),
            executable_path: String::new(),
            running: false,
            owned_by_module: false,
            hotkey_note: String::new(),
            install_hint: String::new(),
            summary: String::new(),
            install_state: "idle".to_string(),
            install_message: String::new(),
            can_install: false,
            last_install_poll: None,

            feedback_tone: Tone::Neutral,
            feedback_text: String::new(),

            draft_backend_index: 0,
            draft_exe_path: String::new(),
            draft_launch_with_mpt: true,

            compress_format_index: 0,
            compress_quality: 85,
            compress_max_edge: 0,
            compress_cancelled: false,
            compress_results: Vec::new(),
        }
    }
}

impl Page {
    /// Renders the Screenshot page and emits at most one host command per frame.
    pub fn show(&mut self, ui: &mut Ui<'_>, snapshot: &Value) -> Option<(String, Value)> {
        let mut emitted: Option<(String, Value)> = None;
        let busy = snapshot
            .get("_busy")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let active_cmd = snapshot
            .get("_command")
            .and_then(Value::as_str)
            .unwrap_or("");
        let error_text = read_error(snapshot);

        self.ingest_snapshot(snapshot, &error_text);

        if !busy {
            if !self.initial_status_sent {
                self.initial_status_sent = true;
                emit(&mut emitted, "screenshot.status", json!({}));
            } else if !self.initial_settings_sent && self.loaded {
                self.initial_settings_sent = true;
                emit(&mut emitted, "screenshot.settings.get", json!({}));
            }
        }

        // Only poll status periodically while an explicit install is actively running.
        if self.install_state == "installing" {
            let due = self
                .last_install_poll
                .is_none_or(|t| t.elapsed() >= Duration::from_secs(2));
            if !busy && due {
                self.last_install_poll = Some(Instant::now());
                emit(&mut emitted, "screenshot.status", json!({}));
            }
            ui.request_repaint_after(Duration::from_secs(2));
        } else {
            self.last_install_poll = None;
        }

        // Poll async file dialogs opened by user clicks.
        if let Some(outcome) = ui.file_dialog_outcome(EXE_PICKER_KEY) {
            if let FileDialogOutcome::Chosen(paths) = outcome
                && let Some(first) = paths.first()
            {
                self.draft_exe_path = first.display().to_string();
            }
        }
        if let Some(outcome) = ui.file_dialog_outcome(COMPRESS_PICKER_KEY) {
            match outcome {
                FileDialogOutcome::Chosen(paths) if !paths.is_empty() => {
                    let format = match self.compress_format_index {
                        1 => "jpeg",
                        2 => "png",
                        _ => "webp",
                    };
                    let list: Vec<String> = paths.iter().map(|p| p.display().to_string()).collect();
                    emit(
                        &mut emitted,
                        "screenshot.compress",
                        json!({
                            "paths": list,
                            "format": format,
                            "quality": self.compress_quality.clamp(1, 100),
                            "maximumEdge": self.compress_max_edge.clamp(0, 16384),
                        }),
                    );
                }
                FileDialogOutcome::Unavailable => {
                    self.feedback_tone = Tone::Warning;
                    self.feedback_text = "当前系统无法打开文件选择器。".to_string();
                }
                _ => {}
            }
        }

        let wide = ui.available_width() >= 680.0;
        let is_compressing = busy && active_cmd == "screenshot.compress";

        ui.scroll().w_fill().h_fill().children(|ui| {
            ui.column().w_fill().p(16).gap(12).children(|ui| {
                // Status summary strip (no page title / global nav).
                self.render_status_cards(ui, wide);

                // Main action bar.
                self.render_actions(ui, busy, &mut emitted);

                if busy || self.install_state == "installing" {
                    ui.progress(None).w_fill();
                }

                // Install card when backend missing or installing.
                if self.loaded && (!self.installed || self.install_state == "installing") {
                    self.render_install_card(ui, busy, &mut emitted);
                }

                // Feedback / error banner.
                if !error_text.is_empty() {
                    ui.alert(&error_text).title("操作失败").danger();
                } else if !self.feedback_text.is_empty() {
                    ui.alert(&self.feedback_text).tone(self.feedback_tone);
                }

                // Settings card.
                self.render_settings_card(ui, busy, &mut emitted);

                // Local image compression card.
                self.render_compression_card(ui, busy, is_compressing, &mut emitted);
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
            "screenshot.status" => {
                self.apply_inspection(snapshot);
            }
            "screenshot.capture" | "screenshot.open" | "screenshot.install" => {
                if let Some(insp) = snapshot.get("inspection") {
                    self.apply_inspection(insp);
                }
                if let Some(msg) = snapshot.get("message").and_then(Value::as_str) {
                    let ok = snapshot
                        .get("success")
                        .and_then(Value::as_bool)
                        .unwrap_or(true);
                    self.feedback_tone = if ok { Tone::Success } else { Tone::Warning };
                    self.feedback_text = msg.to_string();
                }
            }
            "screenshot.install.cancel" => {
                if let Some(insp) = snapshot.get("inspection") {
                    self.apply_inspection(insp);
                }
                self.feedback_tone = Tone::Warning;
                self.feedback_text = "已请求取消安装。".to_string();
            }
            "screenshot.capture.native" | "screenshot.capture.interactive" => {
                if let Some(insp) = snapshot.get("inspection") {
                    self.apply_inspection(insp);
                }
                if let Some(msg) = snapshot.get("message").and_then(Value::as_str) {
                    let ok = snapshot
                        .get("success")
                        .and_then(Value::as_bool)
                        .unwrap_or(true);
                    self.feedback_tone = if ok { Tone::Success } else { Tone::Warning };
                    self.feedback_text = msg.to_string();
                }
            }
            "screenshot.permissions" => {
                let sc = snapshot
                    .get("screenCapture")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let ax = snapshot
                    .get("accessibility")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let hint = snapshot
                    .get("hint")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                self.feedback_tone = if sc && ax {
                    Tone::Success
                } else {
                    Tone::Warning
                };
                self.feedback_text = format!(
                    "屏幕录制：{} · 辅助功能：{}{}",
                    if sc { "已授权" } else { "未授权" },
                    if ax { "已授权" } else { "未授权" },
                    if hint.is_empty() {
                        String::new()
                    } else {
                        format!("（{hint}）")
                    }
                );
            }
            "screenshot.paste" => {
                let ok = snapshot
                    .get("success")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                self.feedback_tone = if ok { Tone::Success } else { Tone::Warning };
                self.feedback_text = if ok {
                    "已自动粘贴到当前窗口。".to_string()
                } else {
                    snapshot
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("自动粘贴失败。")
                        .to_string()
                };
            }
            "screenshot.settings.get" | "screenshot.settings.set" => {
                if let Some(values) = snapshot.get("values") {
                    let backend = values
                        .get("backend")
                        .and_then(Value::as_str)
                        .unwrap_or("auto");
                    self.draft_backend_index = match backend {
                        "snow-shot" => 1,
                        "kuaika" => 2,
                        "native" => 3,
                        _ => 0,
                    };
                    self.draft_exe_path = values
                        .get("executablePath")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    self.draft_launch_with_mpt = values
                        .get("launchWithMyPowerTools")
                        .and_then(Value::as_bool)
                        .unwrap_or(true);
                }
                if let Some(insp) = snapshot.get("inspection") {
                    self.apply_inspection(insp);
                }
                if cmd == "screenshot.settings.set" {
                    self.feedback_tone = Tone::Success;
                    self.feedback_text = snapshot
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("设置已保存。")
                        .to_string();
                }
            }
            "screenshot.compress" => {
                self.compress_cancelled = snapshot
                    .get("cancelled")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if let Some(arr) = snapshot.get("items").and_then(Value::as_array) {
                    self.compress_results = arr
                        .iter()
                        .map(|item| CompressionRow {
                            ok: item.get("ok").and_then(Value::as_bool).unwrap_or(false),
                            name: item
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string(),
                            output: item
                                .get("output")
                                .and_then(Value::as_str)
                                .map(ToString::to_string),
                            before_bytes: item
                                .get("beforeBytes")
                                .and_then(Value::as_u64)
                                .unwrap_or(0),
                            after_bytes: item
                                .get("afterBytes")
                                .and_then(Value::as_u64)
                                .unwrap_or(0),
                            error: item
                                .get("error")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string(),
                        })
                        .collect();
                }
            }
            _ => {}
        }
    }

    fn apply_inspection(&mut self, v: &Value) {
        self.loaded = true;
        self.installed = v.get("installed").and_then(Value::as_bool).unwrap_or(false);
        self.backend_id = v
            .get("backendId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        self.display_name = v
            .get("displayName")
            .and_then(Value::as_str)
            .unwrap_or("截图程序")
            .to_string();
        self.executable_path = v
            .get("executablePath")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        self.running = v.get("running").and_then(Value::as_bool).unwrap_or(false);
        self.owned_by_module = v
            .get("ownedByModule")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        self.hotkey_note = v
            .get("hotkeyNote")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        self.install_hint = v
            .get("installHint")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        self.summary = v
            .get("summary")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let prev_install_state = self.install_state.clone();
        self.install_state = v
            .get("installState")
            .and_then(Value::as_str)
            .unwrap_or("idle")
            .to_string();
        if self.install_state == "installing" && prev_install_state != "installing" {
            self.last_install_poll = Some(Instant::now());
        } else if self.install_state != "installing" {
            self.last_install_poll = None;
        }
        self.install_message = v
            .get("installMessage")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        self.can_install = v
            .get("canInstall")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if self.feedback_text.is_empty() && !self.summary.is_empty() {
            self.feedback_tone = if self.installed {
                Tone::Neutral
            } else {
                Tone::Warning
            };
            self.feedback_text = self.summary.clone();
        }
    }

    fn render_status_cards(&mut self, ui: &mut Ui<'_>, wide: bool) {
        let name = if self.loaded {
            self.display_name.clone()
        } else {
            "正在查询…".to_string()
        };
        let exe = if !self.loaded {
            "等待查询状态".to_string()
        } else if self.executable_path.is_empty() && self.backend_id == "native" && self.installed {
            "内置截图功能".to_string()
        } else if self.executable_path.is_empty() {
            "可直接点击上方按钮开始截图".to_string()
        } else {
            self.executable_path.clone()
        };
        let status_label = if !self.loaded {
            "检查中"
        } else if self.installed {
            "已就绪"
        } else if self.backend_id == "native" {
            "需授权"
        } else {
            "待准备"
        };
        let status_tone = if !self.loaded {
            Tone::Neutral
        } else if self.installed {
            Tone::Success
        } else {
            Tone::Warning
        };
        let run_label = if !self.loaded {
            "检查中"
        } else if self.backend_id == "native" {
            "按需启动"
        } else if self.running {
            "运行中"
        } else {
            "未运行"
        };
        let run_tone = if self.running {
            Tone::Success
        } else {
            Tone::Neutral
        };
        let owner_text = if self.backend_id == "native" {
            "点按截图时自动打开"
        } else if self.running && self.owned_by_module {
            "截图程序运行中"
        } else if self.running {
            "截图程序运行中"
        } else {
            "截图程序未运行"
        };
        let hotkey_note = if self.hotkey_note.is_empty() {
            "截图快捷键以所选软件设置为准。".to_string()
        } else {
            self.hotkey_note.clone()
        };

        let render_backend = |ui: &mut Ui<'_>| {
            ui.card().p(14).gap(8).children(|ui| {
                ui.row().w_fill().justify_between().items_center().children(|ui| {
                    ui.text("当前程序").text_sm().muted();
                    ui.badge(status_label).tone(status_tone);
                });
                ui.text(&name).font_semibold();
                ui.text(&exe).text_sm().mono().muted().truncate().w_fill();
            });
        };
        let render_process = |ui: &mut Ui<'_>| {
            ui.card().p(14).gap(8).children(|ui| {
                ui.row().w_fill().justify_between().items_center().children(|ui| {
                    ui.text("运行状态").text_sm().muted();
                    ui.badge(run_label).tone(run_tone);
                });
                ui.text(owner_text).font_medium();
                ui.text(&hotkey_note).text_sm().muted().line_clamp(2).w_fill();
            });
        };

        if wide {
            ui.grid_cols(2).gap(12).children(|ui| {
                render_backend(ui);
                render_process(ui);
            });
        } else {
            render_backend(ui);
            render_process(ui);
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
                .button("区域/窗口截图")
                .primary()
                .disabled(busy)
                .clicked()
            {
                emit(
                    emitted,
                    "screenshot.capture.interactive",
                    json!({ "mode": "region" }),
                );
            }
            if ui
                .button("全屏截图")
                .outline()
                .disabled(busy)
                .clicked()
            {
                emit(
                    emitted,
                    "screenshot.capture.native",
                    json!({ "mode": "fullscreen", "copyToClipboard": true }),
                );
            }
            if ui
                .button("立即截图")
                .outline()
                .disabled(busy || !self.installed)
                .clicked()
            {
                emit(emitted, "screenshot.capture", json!({}));
            }
            if ui
                .button("打开截图工具")
                .outline()
                .disabled(busy || !self.installed)
                .clicked()
            {
                emit(emitted, "screenshot.open", json!({}));
            }
            if ui.button("检查权限").ghost().disabled(busy).clicked() {
                emit(emitted, "screenshot.permissions", json!({}));
            }
            if ui.button("刷新").outline().disabled(busy).clicked() {
                emit(emitted, "screenshot.status", json!({}));
            }
        });
    }

    fn render_install_card(
        &mut self,
        ui: &mut Ui<'_>,
        busy: bool,
        emitted: &mut Option<(String, Value)>,
    ) {
        let installing = self.install_state == "installing";
        let needs_permission = self.backend_id == "native" && !self.installed && !installing;
        ui.card().p(14).gap(8).children(|ui| {
            ui.text(if installing {
                "正在安装 Snow Shot"
            } else if needs_permission {
                "开启截图权限"
            } else {
                "开始使用截图"
            })
            .font_semibold();
            let hint = if !self.install_hint.is_empty() {
                self.install_hint.clone()
            } else if needs_permission {
                "请在系统设置中允许屏幕录制后重试。".to_string()
            } else {
                "可以直接使用全屏截图；如需其他截图程序，可在下方设置中选择或刷新。".to_string()
            };
            ui.text(&hint).text_sm().muted();
            ui.row().gap(8).children(|ui| {
                if needs_permission {
                    if ui.button("检查权限").primary().disabled(busy).clicked() {
                        emit(emitted, "screenshot.permissions", json!({}));
                    }
                } else if !installing {
                    if ui.button("全屏截图").primary().disabled(busy).clicked() {
                        emit(
                            emitted,
                            "screenshot.capture.native",
                            json!({ "mode": "fullscreen", "copyToClipboard": true }),
                        );
                    }
                    if self.can_install
                        && ui
                            .button("下载并安装 Snow Shot")
                            .outline()
                            .disabled(busy)
                            .clicked()
                    {
                        emit(emitted, "screenshot.install", json!({}));
                    }
                }
                if installing && ui.button("取消安装").danger().small().clicked() {
                    emit(emitted, "screenshot.install.cancel", json!({}));
                }
                if installing && ui.button("刷新安装状态").outline().small().clicked() {
                    emit(emitted, "screenshot.status", json!({}));
                }
            });
            if self.install_state != "idle" && !self.install_message.is_empty() {
                ui.text(&self.install_message).text_sm().muted();
            }
        });
    }

    fn render_settings_card(
        &mut self,
        ui: &mut Ui<'_>,
        busy: bool,
        emitted: &mut Option<(String, Value)>,
    ) {
        const BACKEND_OPTIONS: [(usize, &str); 4] = [
            (0, "自动选择（推荐）"),
            (1, "Snow Shot"),
            (2, "快咔"),
            (3, "内置截图（区域 / 窗口 / 全屏 / 标注）"),
        ];

        ui.card().p(14).gap(10).children(|ui| {
            ui.row().w_fill().justify_between().items_center().children(|ui| {
                ui.text("设置").font_semibold();
                if ui.button("重新读取").ghost().small().disabled(busy).clicked() {
                    emit(emitted, "screenshot.settings.get", json!({}));
                }
            });
            ui.text("路径留空将自动查找；未安装外部软件时会自动使用内置截图。")
                .text_sm()
                .muted();
            ui.separator();

            ui.field("截图程序").children(|ui| {
                if ui
                    .select(&mut self.draft_backend_index, &BACKEND_OPTIONS)
                    .w_fill()
                    .changed()
                {
                    self.draft_exe_path.clear();
                }
            });

            if self.draft_backend_index == 2 {
                ui.row().gap(8).items_center().children(|ui| {
                    ui.text(format!("快咔官网：{KUAIKA_WEBSITE}"))
                        .text_sm()
                        .muted();
                    if ui.button("复制官网地址").outline().small().clicked() {
                        ui.copy_text(KUAIKA_WEBSITE);
                        self.feedback_tone = Tone::Success;
                        self.feedback_text = format!("已复制官网地址：{KUAIKA_WEBSITE}");
                    }
                });
            }

            ui.field("截图程序路径").children(|ui| {
                ui.row().w_fill().gap(8).children(|ui| {
                    ui.text_input(&mut self.draft_exe_path)
                        .placeholder("留空则自动查找")
                        .mono()
                        .clearable()
                        .w_fill();
                    if ui.button("浏览…").outline().disabled(busy).clicked() {
                        ui.show_file_dialog(
                            EXE_PICKER_KEY,
                            FileDialog::open_file().title("选择截图程序"),
                        );
                    }
                });
            });

            ui.switch(&mut self.draft_launch_with_mpt, "随 MyPowerTools 启动");
            ui.text("关闭后不会随主程序自动打开截图工具；快捷键以所选软件为准。")
                .text_sm()
                .muted();

            ui.row().gap(8).children(|ui| {
                if ui.button("保存设置").primary().disabled(busy).clicked() {
                    let backend = match self.draft_backend_index {
                        1 => "snow-shot",
                        2 => "kuaika",
                        3 => "native",
                        _ => "auto",
                    };
                    emit(
                        emitted,
                        "screenshot.settings.set",
                        json!({
                            "values": {
                                "backend": backend,
                                "executablePath": self.draft_exe_path.trim(),
                                "launchWithMyPowerTools": self.draft_launch_with_mpt,
                            }
                        }),
                    );
                }
            });
        });
    }

    fn render_compression_card(
        &mut self,
        ui: &mut Ui<'_>,
        busy: bool,
        is_compressing: bool,
        emitted: &mut Option<(String, Value)>,
    ) {
        const FORMAT_OPTIONS: [(usize, &str); 3] = [
            (0, "WebP（无损推荐）"),
            (1, "JPEG（白底）"),
            (2, "PNG（无损）"),
        ];

        ui.card().p(14).gap(10).children(|ui| {
            ui.text("本地图片压缩").font_semibold();
            ui.text("支持多选 PNG、JPEG、WebP、BMP；压缩后会在原目录保存 -compressed 副本，体积未变小时自动跳过。WebP 默认使用无损压缩，质量设置仅对 JPEG 生效。")
                .text_sm()
                .muted();

            ui.grid_cols(3).gap(10).disabled(is_compressing).children(|ui| {
                ui.field("输出格式").children(|ui| {
                    ui.select(&mut self.compress_format_index, &FORMAT_OPTIONS)
                        .w_fill();
                });
                ui.field("质量（1–100）").children(|ui| {
                    ui.number_input(&mut self.compress_quality, 1..=100)
                        .step(5)
                        .w_fill();
                });
                ui.field("最长边（0 保持尺寸）").children(|ui| {
                    ui.number_input(&mut self.compress_max_edge, 0..=16384)
                        .step(100)
                        .w_fill();
                });
            });

            ui.row().gap(8).children(|ui| {
                if ui
                    .button("选择图片并压缩")
                    .primary()
                    .disabled(busy)
                    .clicked()
                {
                    let dialog = FileDialog::open_files()
                        .title("选择要压缩的图片")
                        .filter("图片", &["png", "jpg", "jpeg", "webp", "bmp"]);
                    ui.show_file_dialog(COMPRESS_PICKER_KEY, dialog);
                }
                if is_compressing && ui.button("取消").danger().clicked() {
                    emit(emitted, "screenshot.compress.cancel", json!({}));
                }
            });

            if self.compress_cancelled {
                ui.badge("已取消，已完成副本保留").warning();
            }

            if self.compress_results.is_empty() {
                ui.text("选择图片后在此显示压缩前后的体积与输出路径。")
                    .text_sm()
                    .muted();
            } else {
                ui.column().w_fill().gap(6).children(|ui| {
                    for (idx, row) in self.compress_results.iter().enumerate() {
                        ui.key(idx, |ui| {
                            let t = ui.theme();
                            ui.row()
                                .w_fill()
                                .p(8)
                                .gap(8)
                                .bg_muted()
                                .rounded_md()
                                .border(1, t.border)
                                .items_center()
                                .children(|ui| {
                                    if !row.ok {
                                        ui.badge("失败").danger();
                                        ui.text(format!("{}：{}", row.name, row.error))
                                            .text_sm()
                                            .w_fill();
                                    } else if let Some(out) = &row.output {
                                        let pct = if row.before_bytes > 0 {
                                            100.0
                                                * (row.before_bytes.saturating_sub(row.after_bytes)
                                                    as f64)
                                                / (row.before_bytes as f64)
                                        } else {
                                            0.0
                                        };
                                        ui.badge("已压缩").success();
                                        ui.column().w_fill().gap(2).children(|ui| {
                                            ui.text(format!(
                                                "{}：{} → {}（减少 {:.1}%）",
                                                row.name,
                                                format_bytes(row.before_bytes),
                                                format_bytes(row.after_bytes),
                                                pct
                                            ))
                                            .text_sm();
                                            ui.text(out)
                                                .text_sm()
                                                .mono()
                                                .muted()
                                                .truncate()
                                                .w_fill();
                                        });
                                        if ui.button("复制路径").outline().small().clicked() {
                                            ui.copy_text(out);
                                        }
                                    } else {
                                        ui.badge("跳过").tone(Tone::Neutral);
                                        ui.text(format!(
                                            "{}：{}，已足够小，跳过。",
                                            row.name,
                                            format_bytes(row.before_bytes)
                                        ))
                                        .text_sm()
                                        .muted()
                                        .w_fill();
                                    }
                                });
                        });
                    }
                });
            }
        });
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

fn format_bytes(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.2} MB", bytes as f64 / (1024.0 * 1024.0))
    } else {
        format!("{:.1} KB", bytes as f64 / 1024.0)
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
    fn screenshot_page_emits_initial_commands_and_ingests_native_snapshots() {
        let mut harness = PageHarness {
            page: Page::default(),
            snapshot: json!({}),
            emitted: Vec::new(),
        };
        let mut target = Offscreen::new(900.0, 700.0, 1.0).unwrap();
        let mut ctx = Context::new(Theme::light());

        ctx.frame(&mut target, &mut harness);
        assert_eq!(harness.emitted.len(), 1);
        assert_eq!(harness.emitted[0].0, "screenshot.status");

        harness.snapshot = json!({
            "_command": "screenshot.status",
            "installed": true,
            "backendId": "native",
            "displayName": "内置原生截图",
            "executablePath": "",
            "running": false,
            "ownedByModule": false,
            "hotkeyNote": "按需启动",
            "installHint": "",
            "summary": "内置原生截图已就绪",
            "installState": "idle",
            "installMessage": "",
            "canInstall": false
        });
        ctx.frame(&mut target, &mut harness);
        assert!(harness.page.loaded);
        assert_eq!(harness.page.backend_id, "native");
        assert_eq!(harness.emitted.last().unwrap().0, "screenshot.settings.get");

        harness.snapshot = json!({
            "_command": "screenshot.settings.get",
            "values": {
                "backend": "native",
                "executablePath": "",
                "launchWithMyPowerTools": false
            }
        });
        ctx.frame(&mut target, &mut harness);
        assert_eq!(harness.page.draft_backend_index, 3);
        assert!(!harness.page.draft_launch_with_mpt);

        harness.snapshot = json!({
            "_command": "screenshot.permissions",
            "screenCapture": false,
            "accessibility": true,
            "hint": "请在系统设置中授权屏幕录制"
        });
        ctx.frame(&mut target, &mut harness);
        assert_eq!(harness.page.feedback_tone, Tone::Warning);
        assert!(harness.page.feedback_text.contains("未授权"));

        harness.snapshot = json!({
            "_command": "screenshot.compress",
            "cancelled": false,
            "items": [
                {
                    "ok": true,
                    "name": "shot.bmp",
                    "output": "/tmp/shot-compressed.webp",
                    "beforeBytes": 10000,
                    "afterBytes": 2000
                }
            ]
        });
        let mut target_narrow = Offscreen::new(480.0, 800.0, 1.0).unwrap();
        ctx.frame(&mut target_narrow, &mut harness);
        assert_eq!(harness.page.compress_results.len(), 1);
        assert_eq!(harness.page.compress_results[0].name, "shot.bmp");
    }
}
