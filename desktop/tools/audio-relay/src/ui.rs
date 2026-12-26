//! Native Chinese CPUI view for AudioRelay.

use cpui::{IconName, Tone, Ui};
use serde_json::{Value, json};
use std::time::{Duration, Instant};

const RUNNING_POLL_INTERVAL: Duration = Duration::from_secs(3);

/// Stateful UI page rendered by the host shell.
#[derive(Default)]
pub struct Page {
    initial_query_sent: bool,
    cached_status: Option<Value>,
    last_revision: Option<u64>,
    last_status_poll: Option<Instant>,
}

impl Page {
    /// Renders the AudioRelay tool surface and optionally emits a command for the host to execute.
    pub fn show(
        &mut self,
        ui: &mut Ui<'_>,
        snapshot: &Value,
    ) -> Option<(String, Value)> {
        let busy = snapshot.get("_busy").and_then(Value::as_bool).unwrap_or(false);
        let error = snapshot
            .get("_error")
            .and_then(Value::as_str)
            .filter(|text| !text.trim().is_empty());
        let last_command = snapshot.get("_command").and_then(Value::as_str);
        let revision = snapshot.get("_revision").and_then(Value::as_u64);
        let revision_changed = revision.is_some() && revision != self.last_revision;
        if revision_changed {
            self.last_revision = revision;
        }

        if snapshot.get("platform").is_some() || snapshot.get("installed").is_some() {
            self.cached_status = Some(snapshot.clone());
        }

        let mut emitted: Option<(String, Value)> = None;

        // Safe initial read-only query when the host passes `{}` on first render.
        if !self.initial_query_sent
            && !busy
            && error.is_none()
            && self.cached_status.is_none()
            && last_command.is_none()
        {
            self.initial_query_sent = true;
            emitted = Some(("audio-relay.snapshot".to_string(), json!({})));
        }

        let status_source = self.cached_status.as_ref().unwrap_or(snapshot);
        let has_status =
            status_source.get("platform").is_some() || status_source.get("installed").is_some();
        let platform = status_source
            .get("platform")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let platform_supported = matches!(platform, "windows" | "macos");
        let local_settings_supported = status_source
            .get("localAudioSettingsSupported")
            .and_then(Value::as_bool)
            .unwrap_or(platform == "windows");
        let installed = status_source
            .get("installed")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let running = status_source
            .get("running")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let version = status_source
            .get("version")
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty())
            .unwrap_or("—");
        let executable_path = status_source
            .get("executablePath")
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty())
            .unwrap_or("—");
        let install_source_label = match status_source.get("installSource").and_then(Value::as_str)
        {
            Some("bundled-runtime") => "内置组件",
            Some("per-user") => "当前用户目录",
            Some("portable") => "便携目录",
            Some("standard") => "标准安装目录",
            Some("registered") => "已安装程序",
            _ => "自动识别",
        };
        let process_ids: Vec<String> = status_source
            .get("processIds")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_u64)
                    .map(|pid| pid.to_string())
                    .collect()
            })
            .unwrap_or_default();
        let opened_url = snapshot
            .get("openedUrl")
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty());
        let launched = snapshot
            .get("launched")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        // Automatically detect AudioRelay exit while running (or immediately after launch)
        // so closing AudioRelay updates the UI without requiring a manual refresh click.
        if running || launched {
            if revision_changed || self.last_status_poll.is_none() {
                self.last_status_poll = Some(Instant::now());
            }
            if !busy
                && emitted.is_none()
                && self
                    .last_status_poll
                    .is_some_and(|t| t.elapsed() >= RUNNING_POLL_INTERVAL)
            {
                self.last_status_poll = Some(Instant::now());
                emitted = Some(("audio-relay.snapshot".to_string(), json!({})));
            }
            ui.request_repaint_after(RUNNING_POLL_INTERVAL);
        } else {
            self.last_status_poll = None;
        }

        let (badge_text, badge_tone, summary_text) = if !has_status {
            (
                if busy { "检测中" } else { "等待查询" },
                Tone::Neutral,
                "正在读取本机音频与可选组件状态。",
            )
        } else if !platform_supported {
            (
                "暂不支持",
                Tone::Warning,
                "AudioRelay 桌面管理当前仅支持 Windows 和 macOS。",
            )
        } else if !installed && local_settings_supported {
            (
                "本机音频可用",
                Tone::Success,
                "可直接打开 Windows 声音输出或蓝牙配对设置；需要电脑与手机互传声音时，可安装并启动 AudioRelay。",
            )
        } else if !installed {
            (
                "未检测到",
                Tone::Neutral,
                "安装 AudioRelay 后，点击“刷新状态”即可自动识别并启动。",
            )
        } else if running {
            (
                "正在运行",
                Tone::Success,
                "AudioRelay 正在运行，可在其界面选择音频源与接收设备。",
            )
        } else {
            (
                "已就绪",
                Tone::Neutral,
                "已找到本机 AudioRelay，点击即可启动。",
            )
        };

        let platform_label = match platform {
            "windows" => "Windows",
            "macos" => "macOS",
            "unsupported" => "不支持的平台",
            _ => "—",
        };

        let t = ui.theme();
        ui.scroll().w_fill().h_fill().children(|ui| {
            ui.column().w_fill().p(16).gap(12).children(|ui| {
                // Status summary & primary actions bar (no global page title/navigation).
                ui.card().gap(10).children(|ui| {
                    ui.row()
                        .w_fill()
                        .justify_between()
                        .items_center()
                        .gap(12)
                        .flex_wrap()
                        .children(|ui| {
                            ui.column().gap(4).children(|ui| {
                                ui.row().gap(8).items_center().children(|ui| {
                                    ui.badge(badge_text).tone(badge_tone);
                                    if busy {
                                        ui.spinner().size(t.font_size);
                                        ui.text("正在处理…").text_sm().muted();
                                    }
                                });
                                ui.text(summary_text).text_sm().muted();
                            });

                            ui.flow().gap(8).children(|ui| {
                                if ui
                                    .button("刷新状态")
                                    .icon(IconName::Refresh)
                                    .outline()
                                    .disabled(busy)
                                    .clicked()
                                {
                                    emitted =
                                        Some(("audio-relay.snapshot".to_string(), json!({})));
                                }
                                if has_status
                                    && platform_supported
                                    && installed
                                    && ui
                                        .button("启动 AudioRelay")
                                        .primary()
                                        .disabled(busy)
                                        .clicked()
                                {
                                    emitted =
                                        Some(("audio-relay.launch".to_string(), json!({})));
                                } else if has_status && !installed && local_settings_supported {
                                    if ui
                                        .button("打开声音输出设置")
                                        .primary()
                                        .disabled(busy)
                                        .clicked()
                                    {
                                        emitted = Some((
                                            "audio-relay.open-sound-settings".to_string(),
                                            json!({}),
                                        ));
                                    }
                                    if ui
                                        .button("打开蓝牙配对设置")
                                        .outline()
                                        .disabled(busy)
                                        .clicked()
                                    {
                                        emitted = Some((
                                            "audio-relay.open-bluetooth-settings".to_string(),
                                            json!({}),
                                        ));
                                    }
                                }
                            });
                        });
                });

                if let Some(err) = error {
                    ui.alert(err).danger().title("操作未完成");
                } else if launched {
                    ui.alert("已启动 AudioRelay。请在 AudioRelay 中选择音频源和接收设备。")
                        .success();
                } else if let Some(url) = opened_url {
                    let message = if url == crate::WINDOWS_SOUND_SETTINGS_URI {
                        "已打开 Windows 声音输出设置，可直接切换扬声器、耳机或录音设备。"
                            .to_string()
                    } else if url == crate::WINDOWS_BLUETOOTH_SETTINGS_URI {
                        "已打开 Windows 蓝牙配对设置，可添加或连接蓝牙音频设备。".to_string()
                    } else {
                        format!("已在默认浏览器打开：{url}")
                    };
                    ui.alert(message).success();
                }

                // Compact 2-column content cards.
                ui.grid(260).gap(12).children(|ui| {
                    ui.card().gap(10).children(|ui| {
                        ui.text(if local_settings_supported {
                            "本机音频与状态"
                        } else {
                            "桌面端状态"
                        })
                        .font_semibold();
                        ui.description_list().children(|list| {
                            list.item("运行平台").text(platform_label);
                            if installed {
                                list.item("识别来源").text(install_source_label);
                                list.item("应用版本").text(version);
                                list.item("运行状态").text(badge_text);
                                if !process_ids.is_empty() {
                                    list.item("进程 PID").children(|ui| {
                                        ui.text(process_ids.join(", ")).mono().selectable();
                                    });
                                }
                                list.item("应用路径").children(|ui| {
                                    ui.text(executable_path).mono().selectable().w_fill();
                                });
                            } else if local_settings_supported {
                                list.item("本机音频").text("系统自带，可直接使用");
                                list.item("无线传声").text("未检测到 AudioRelay");
                            } else {
                                list.item("无线传声").text("未检测到 AudioRelay");
                            }
                        });
                        if local_settings_supported {
                            if ui
                                .button("打开声音输出设置")
                                .outline()
                                .w_fill()
                                .icon_end(IconName::ChevronRight)
                                .disabled(busy)
                                .clicked()
                            {
                                emitted = Some((
                                    "audio-relay.open-sound-settings".to_string(),
                                    json!({}),
                                ));
                            }
                            if ui
                                .button("打开蓝牙配对设置")
                                .outline()
                                .w_fill()
                                .icon_end(IconName::ChevronRight)
                                .disabled(busy)
                                .clicked()
                            {
                                emitted = Some((
                                    "audio-relay.open-bluetooth-settings".to_string(),
                                    json!({}),
                                ));
                            }
                            ui.text(
                                "可直接打开系统设置切换扬声器、耳机，或连接蓝牙音频设备。",
                            )
                            .text_sm()
                            .muted();
                        }
                        if installed {
                            ui.separator();
                            ui.text(
                                "音频源、手机连接与延迟等参数可在 AudioRelay 界面中直接调整。",
                            )
                            .text_sm()
                            .muted();
                        }
                    });

                    ui.card().gap(10).children(|ui| {
                        ui.text("无线音频互通：AudioRelay").font_semibold();
                        ui.text(
                            "用于把电脑声音传到手机，或把手机当作电脑麦克风使用。",
                        )
                        .text_sm()
                        .muted();
                        if !installed {
                            ui.text(
                                "安装后点击“刷新状态”，会自动找到本机 AudioRelay 并支持一键启动。",
                            )
                            .text_sm()
                            .muted();
                        }
                        if ui
                            .button("电脑声音传到手机")
                            .outline()
                            .w_fill()
                            .icon_end(IconName::ChevronRight)
                            .disabled(busy)
                            .clicked()
                        {
                            emitted = Some((
                                "audio-relay.open-send-audio-guide".to_string(),
                                json!({}),
                            ));
                        }
                        if ui
                            .button("手机作为电脑麦克风")
                            .outline()
                            .w_fill()
                            .icon_end(IconName::ChevronRight)
                            .disabled(busy)
                            .clicked()
                        {
                            emitted = Some((
                                "audio-relay.open-microphone-guide".to_string(),
                                json!({}),
                            ));
                        }
                        if ui
                            .button("查看官网说明与获取方式")
                            .ghost()
                            .w_fill()
                            .disabled(busy)
                            .clicked()
                        {
                            emitted = Some((
                                "audio-relay.open-downloads".to_string(),
                                json!({}),
                            ));
                        }
                        ui.separator();
                        ui.text(if local_settings_supported {
                            "如需卸载，可在 Windows“设置 → 应用”中直接卸载（便携版删除对应文件夹即可）。"
                        } else {
                            "如需移除，直接删除对应应用或文件夹即可。"
                        })
                        .text_sm()
                        .muted();
                    });
                });
            });
        });

        emitted
    }
}
