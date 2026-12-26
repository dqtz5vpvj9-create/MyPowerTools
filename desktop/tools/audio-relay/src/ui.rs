//! Native Chinese CPUI view for AudioRelay.

use cpui::{IconName, Tone, Ui};
use serde_json::{Value, json};

/// Stateful UI page rendered by the host shell.
#[derive(Default)]
pub struct Page {
    initial_query_sent: bool,
    cached_status: Option<Value>,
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

        let (badge_text, badge_tone, summary_text) = if !has_status {
            (
                if busy { "检测中" } else { "等待查询" },
                Tone::Neutral,
                "尚未读取本机 AudioRelay 状态。",
            )
        } else if !platform_supported {
            (
                "暂不支持",
                Tone::Warning,
                "AudioRelay 桌面管理当前仅支持 Windows 和 macOS。",
            )
        } else if !installed {
            (
                "未安装",
                Tone::Warning,
                "未检测到 AudioRelay 桌面端，请先从官网下载安装。",
            )
        } else if running {
            ("正在运行", Tone::Success, "AudioRelay 桌面端正在运行。")
        } else {
            (
                "未运行",
                Tone::Neutral,
                "AudioRelay 已安装，当前未运行。",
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
                                    && !installed
                                    && ui
                                        .button("下载 AudioRelay")
                                        .primary()
                                        .disabled(busy)
                                        .clicked()
                                {
                                    emitted = Some((
                                        "audio-relay.open-downloads".to_string(),
                                        json!({}),
                                    ));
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
                                }
                            });
                        });
                });

                if let Some(err) = error {
                    ui.alert(err).danger().title("操作失败");
                } else if launched {
                    ui.alert("已启动 AudioRelay。请在 AudioRelay 中选择音频源和接收设备。")
                        .success();
                } else if let Some(url) = opened_url {
                    ui.alert(format!("已在默认浏览器打开：{url}")).success();
                }

                // Compact 2-column content cards.
                ui.grid(260).gap(12).children(|ui| {
                    ui.card().gap(10).children(|ui| {
                        ui.text("桌面端状态").font_semibold();
                        ui.description_list().children(|list| {
                            list.item("运行平台").text(platform_label);
                            list.item("安装版本").text(version);
                            list.item("运行状态").text(badge_text);
                            if !process_ids.is_empty() {
                                list.item("进程 PID")
                                    .children(|ui| {
                                        ui.text(process_ids.join(", ")).mono().selectable();
                                    });
                            }
                            list.item("安装路径").children(|ui| {
                                ui.text(executable_path).mono().selectable().w_fill();
                            });
                        });
                        ui.separator();
                        ui.text(if installed {
                            "MyPowerTools 只负责检测和启动；音频源、手机连接与延迟参数仍由 AudioRelay 管理。"
                        } else {
                            "安装完成后回到这里点击“刷新状态”，MyPowerTools 会自动识别官方安装。"
                        })
                        .text_sm()
                        .muted();
                    });

                    ui.card().gap(10).children(|ui| {
                        ui.text("选择使用方式").font_semibold();
                        ui.text(
                            "AudioRelay 的连接与音频设备选择仍在它自己的界面完成。下方入口会打开对应官方向导。",
                        )
                        .text_sm()
                        .muted();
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
                            .button("打开官网下载页")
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
                        ui.text(
                            "同一局域网即可连接；需要更稳定、低延迟的链路时，可按官方说明使用 USB 网络共享。",
                        )
                        .text_sm()
                        .muted();
                    });
                });
            });
        });

        emitted
    }
}
