//! Tab views for Overview & Controls, Charts, Events, Configuration, and Logs & Diagnostics.

use cpui::{Align, IconName, TableColumn, Ui};
use serde_json::{Value, json};

use crate::common::{CANONICAL_SCHEDULED_TASK_NAME, MODULE_ID, cooling_label, mode_label};
use super::chart::draw_temperature_chart;
use super::state::{
    CheckItem, ConfigSection, LogViewMode, PageState, PendingConfirm, Tab, format_uptime,
    present_status_banner,
};

const CONFIG_SECTIONS: &[(ConfigSection, &str)] = &[
    (ConfigSection::Runtime, "运行时环境 (settings.json)"),
    (ConfigSection::Facade, "门面策略 (smartbird-settings.json)"),
];
const LOG_MODES: &[(LogViewMode, &str)] = &[
    (LogViewMode::Service, "原始服务日志"),
    (LogViewMode::Module, "模块运行日志"),
];
const ENERGY_BACKENDS: &[(&str, &str)] = &[("hid", "HID"), ("uia", "UIA")];
const METER_SELECTORS: &[(&str, &str)] = &[
    ("auto", "自动"),
    ("serial", "序列号"),
    ("path", "路径"),
    ("title", "窗口标题"),
];

pub fn draw_overview(
    ui: &mut Ui<'_>,
    state: &mut PageState,
    busy: bool,
    emitted: &mut Option<(String, Value)>,
    requested_confirm: &mut Option<PendingConfirm>,
) {
    ui.scroll().w_fill().h_fill().gap(10).children(|ui| {
        if !state.has_status {
            let runtime_known = state.runtime.known;
            let runtime_ready = state.runtime.ready;
            let runtime_summary = state.runtime.summary.clone();
            let offline_desc = if runtime_ready {
                "打开页面不会主动联网或启动后台服务。您可先查看下方已保存的温控计划与设置，或点击“重试连接”检查实时状态。"
                    .to_string()
            } else if !runtime_summary.is_empty() {
                runtime_summary
            } else {
                "打开页面不会主动联网或启动后台服务。您现在即可查看和调整温控计划与环境设置，准备就绪后点击“重试连接”。"
                    .to_string()
            };

            ui.card().children(|ui| {
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    ui.text("本地离线概览").font_bold();
                    if runtime_ready {
                        ui.badge("运行组件已就绪").success().icon(IconName::Success);
                    } else if runtime_known {
                        ui.badge("运行组件待准备").warning().icon(IconName::Info);
                    } else {
                        ui.badge("正在读取本地信息").icon(IconName::Info);
                    }
                });
                ui.text(&offline_desc).text_sm().muted();
                ui.flow().w_fill().gap(8).items_center().children(|ui| {
                    if ui
                        .button("重试连接")
                        .primary()
                        .small()
                        .disabled(busy)
                        .clicked()
                    {
                        state.clear_notice();
                        *emitted = Some((format!("{MODULE_ID}.overview.refresh"), json!({})));
                    }
                    if ui
                        .button("前往环境设置")
                        .outline()
                        .small()
                        .disabled(busy)
                        .clicked()
                    {
                        state.clear_notice();
                        state.tab = Tab::Config;
                    }
                    if ui
                        .button("读取本地快照")
                        .outline()
                        .small()
                        .disabled(busy)
                        .clicked()
                    {
                        state.clear_notice();
                        *emitted = Some((format!("{MODULE_ID}.snapshot.get"), json!({})));
                    }
                });
            });
        } else {
            // Summary banner when degraded.
            if state.status_state != "running" {
                let text = present_status_banner(&state.status_summary, &state.status_next_action);
                ui.alert(text).title("服务暂未连接").warning();
                ui.flow().w_fill().gap(8).items_center().children(|ui| {
                    if ui
                        .button("重试连接")
                        .primary()
                        .small()
                        .disabled(busy)
                        .clicked()
                    {
                        state.clear_notice();
                        *emitted = Some((format!("{MODULE_ID}.overview.refresh"), json!({})));
                    }
                    if ui
                        .button("前往环境设置")
                        .outline()
                        .small()
                        .disabled(busy)
                        .clicked()
                    {
                        state.clear_notice();
                        state.tab = Tab::Config;
                    }
                });
            }

            // KPI grid.
            ui.grid(165).gap(8).children(|ui| {
                metric_card(
                    ui,
                    "表面温度",
                    state
                        .telemetry
                        .surface_c
                        .map(|v| format!("{v:.1} °C"))
                        .unwrap_or_else(|| "待确认".to_string()),
                    format!("模式：{}", mode_label(&state.telemetry.mode)),
                );
                metric_card(
                    ui,
                    "露点温度",
                    state
                        .telemetry
                        .dew_point_c
                        .map(|v| format!("{v:.1} °C"))
                        .unwrap_or_else(|| "待确认".to_string()),
                    format!(
                        "阈值关/开：{} / {}",
                        opt_temp(state.telemetry.off_threshold_c),
                        opt_temp(state.telemetry.on_threshold_c)
                    ),
                );
                metric_card(
                    ui,
                    "制冷状态",
                    cooling_label(state.telemetry.cooling_enabled).to_string(),
                    format!("在线设备：{} 台", state.telemetry.client_count),
                );
                metric_card(
                    ui,
                    "Energy Server",
                    match state.telemetry.energy_online {
                        Some(true) => "在线".to_string(),
                        Some(false) => "离线".to_string(),
                        None => "未探测".to_string(),
                    },
                    if state.telemetry.uptime_sec.is_some() {
                        format!(
                            "运行时长：{}",
                            format_uptime(state.telemetry.uptime_sec.unwrap_or(0.0))
                        )
                    } else {
                        "无运行时长数据".to_string()
                    },
                );
            });
        }

        // Extra status metadata line when available.
        let mut meta_parts = Vec::new();
        if let Some(amb) = state.telemetry.ambient_c {
            meta_parts.push(format!("环境 {amb:.1} °C"));
        }
        if let Some(rh) = state.telemetry.humidity_rh {
            meta_parts.push(format!("湿度 {rh:.0}%"));
        }
        if !state.telemetry.energy_url.is_empty() {
            meta_parts.push(format!("Energy {}", state.telemetry.energy_url));
        }
        if !state.telemetry.checked_at.is_empty() {
            meta_parts.push(format!("采集时间 {}", state.telemetry.checked_at));
        }
        if !meta_parts.is_empty() {
            ui.text(meta_parts.join(" · "))
                .text_sm()
                .muted()
                .selectable();
        }

        if !state.telemetry.online {
            draw_saved_schedules_card(ui, state, busy);
            draw_runtime_readiness_card(ui, state);
        }

        // Native controls card.
        ui.card().children(|ui| {
            ui.text("原生控制与操作").font_bold();
            ui.flow().w_fill().gap(8).items_center().children(|ui| {
                if ui
                    .button("探测状态")
                    .outline()
                    .small()
                    .disabled(busy)
                    .clicked()
                {
                    state.clear_notice();
                    *emitted = Some((format!("{MODULE_ID}.status.fetch"), json!({})));
                }
                if ui
                    .button("硬件诊断")
                    .outline()
                    .small()
                    .disabled(busy)
                    .clicked()
                {
                    state.clear_notice();
                    *emitted = Some((format!("{MODULE_ID}.hardware.diagnostics"), json!({})));
                }
                if ui
                    .button("门面自检")
                    .outline()
                    .small()
                    .disabled(busy)
                    .clicked()
                {
                    state.clear_notice();
                    *emitted = Some((format!("{MODULE_ID}.self-test"), json!({})));
                }
                if ui
                    .button("启动后台服务")
                    .outline()
                    .small()
                    .disabled(busy)
                    .clicked()
                {
                    *requested_confirm = Some(PendingConfirm {
                        command: format!("{MODULE_ID}.service.start"),
                        args: json!({}),
                        title: "确认启动 SmartBird 后台服务？".to_string(),
                        description: format!(
                            "将通过 Windows 计划任务 {CANONICAL_SCHEDULED_TASK_NAME} 启动本机温控服务。"
                        ),
                        confirm_label: "启动服务".to_string(),
                        danger: false,
                    });
                }
                if ui
                    .button("启动 Energy Server")
                    .outline()
                    .small()
                    .disabled(busy)
                    .clicked()
                {
                    *requested_confirm = Some(PendingConfirm {
                        command: format!("{MODULE_ID}.energy.start"),
                        args: json!({}),
                        title: "确认启动 Energy Server？".to_string(),
                        description: "将调用已发布的 Energy Server 后台任务脚本启动采样服务。"
                            .to_string(),
                        confirm_label: "启动".to_string(),
                        danger: false,
                    });
                }
                if ui
                    .button("停止 Energy Server")
                    .outline()
                    .small()
                    .disabled(busy)
                    .clicked()
                {
                    *requested_confirm = Some(PendingConfirm {
                        command: format!("{MODULE_ID}.energy.stop"),
                        args: json!({}),
                        title: "确认停止 Energy Server？".to_string(),
                        description: "停止后能耗会话采样将中断。".to_string(),
                        confirm_label: "停止".to_string(),
                        danger: true,
                    });
                }
                if ui
                    .button("在浏览器中打开控制台")
                    .link()
                    .small()
                    .disabled(busy)
                    .tooltip("可选：交由主程序打开受信任的回环网页控制台")
                    .clicked()
                {
                    match state.validate_browser_url() {
                        Some(url) => {
                            state.clear_notice();
                            *emitted = Some(("web.open".to_string(), json!({ "url": url })));
                        }
                        None => {
                            state.set_notice(
                                "控制台地址不是合法的 http://127.0.0.1:<port>/ 回环地址，已拒绝打开。",
                                true,
                            );
                        }
                    }
                }
            });

            // Explicit scheduled-task restart row with reason.
            ui.row().w_fill().gap(8).items_center().children(|ui| {
                ui.text("重启原因").text_sm().muted();
                ui.text_input(&mut state.restart_reason)
                    .small()
                    .placeholder("输入计划任务重启原因")
                    .w_fill();
                if ui
                    .button("重启计划任务")
                    .danger()
                    .small()
                    .disabled(busy)
                    .clicked()
                {
                    let reason = state.restart_reason.trim().to_string();
                    *requested_confirm = Some(PendingConfirm {
                        command: format!("{MODULE_ID}.service.restart"),
                        args: json!({ "reason": reason }),
                        title: "确认重启 SmartBird 计划任务？".to_string(),
                        description: format!(
                            "将结束并重新运行当前用户的 {CANONICAL_SCHEDULED_TASK_NAME} 计划任务。原因：{reason}"
                        ),
                        confirm_label: "确认重启".to_string(),
                        danger: true,
                    });
                }
            });
        });

        // Dependency checks table.
        if !state.checks.is_empty() {
            ui.card().children(|ui| {
                ui.text("健康与依赖检查").font_bold();
                draw_checks_list(ui, &state.checks);
            });
        }

        // Data sources card.
        ui.card().children(|ui| {
            ui.text("数据源与端点").font_bold();
            kv_row(ui, "控制台地址", &state.dashboard_url);
            kv_row(ui, "状态接口", &state.source_runtime.status);
            kv_row(ui, "事件接口", &state.source_runtime.events);
            kv_row(ui, "Energy 状态", &state.source_runtime.energy_status);
            kv_row(ui, "Energy Server", &state.source_runtime.energy_server);
            kv_row(ui, "计划任务", &state.source_runtime.scheduled_task_name);
            kv_row(ui, "服务日志", &state.source_runtime.service_log_path);
        });
    });
}

pub fn draw_charts(
    ui: &mut Ui<'_>,
    state: &mut PageState,
    busy: bool,
    emitted: &mut Option<(String, Value)>,
    requested_confirm: &mut Option<PendingConfirm>,
) {
    ui.scroll().w_fill().h_fill().gap(10).children(|ui| {
        ui.card().children(|ui| {
            ui.flow().w_fill().gap(12).items_center().children(|ui| {
                ui.text("温度与露点保护曲线").font_bold();
                ui.badge(format!("{} 个真实采样点", state.history.len()));
                ui.spacer();
                if ui
                    .button("采集新采样")
                    .primary()
                    .small()
                    .disabled(busy)
                    .clicked()
                {
                    *emitted = Some((format!("{MODULE_ID}.status.fetch"), json!({})));
                }
                if ui
                    .button("清空曲线")
                    .outline()
                    .small()
                    .icon(IconName::Trash)
                    .disabled(busy || state.history.is_empty())
                    .clicked()
                {
                    *requested_confirm = Some(PendingConfirm {
                        command: format!("{MODULE_ID}.history.clear"),
                        args: json!({}),
                        title: "确认清空当前采样曲线？".to_string(),
                        description: "仅清空内存中的历史采样点，不会删除设备数据或修改配置。"
                            .to_string(),
                        confirm_label: "清空".to_string(),
                        danger: true,
                    });
                }
            });

            if state.history.is_empty() {
                ui.empty("暂无温度采样数据")
                    .icon(IconName::Info)
                    .description("每次点击“刷新”或“采集新采样”时，将从本机 SmartBird 服务记录真实温度、露点与制冷状态。");
            } else {
                ui.flow().gap(14).items_center().children(|ui| {
                    ui.checkbox(&mut state.show_surface, "表面温度");
                    ui.checkbox(&mut state.show_dew_point, "露点温度");
                    ui.checkbox(&mut state.show_off_threshold, "关闭阈值");
                    ui.checkbox(&mut state.show_on_threshold, "开启阈值");
                    ui.checkbox(&mut state.show_cooling, "制冷状态带");
                });
                draw_temperature_chart(ui, state);
            }
        });

        if !state.history.is_empty() {
            let surfaces: Vec<f64> = state.history.iter().filter_map(|p| p.surface_c).collect();
            let dews: Vec<f64> = state.history.iter().filter_map(|p| p.dew_point_c).collect();
            let known_cooling = state
                .history
                .iter()
                .filter_map(|p| p.cooling_enabled)
                .collect::<Vec<_>>();
            let duty = if known_cooling.is_empty() {
                None
            } else {
                let on_cnt = known_cooling.iter().filter(|&&b| b).count();
                Some(on_cnt as f64 * 100.0 / known_cooling.len() as f64)
            };

            ui.grid(165).gap(8).children(|ui| {
                metric_card(
                    ui,
                    "表面最高 / 最低",
                    if surfaces.is_empty() {
                        "—".to_string()
                    } else {
                        let min_s = surfaces.iter().copied().fold(f64::INFINITY, f64::min);
                        let max_s = surfaces.iter().copied().fold(f64::NEG_INFINITY, f64::max);
                        format!("{max_s:.1} / {min_s:.1} °C")
                    },
                    format!("共 {} 个温度点", surfaces.len()),
                );
                metric_card(
                    ui,
                    "表面均值",
                    if surfaces.is_empty() {
                        "—".to_string()
                    } else {
                        let avg = surfaces.iter().sum::<f64>() / surfaces.len() as f64;
                        format!("{avg:.1} °C")
                    },
                    "基于当前已采集样本".to_string(),
                );
                metric_card(
                    ui,
                    "露点均值",
                    if dews.is_empty() {
                        "—".to_string()
                    } else {
                        let avg = dews.iter().sum::<f64>() / dews.len() as f64;
                        format!("{avg:.1} °C")
                    },
                    format!("共 {} 个露点", dews.len()),
                );
                metric_card(
                    ui,
                    "制冷开启占比",
                    duty.map(|d| format!("{d:.0}%"))
                        .unwrap_or_else(|| "—".to_string()),
                    format!("含制冷状态的样本：{}", known_cooling.len()),
                );
            });
        }
    });
}

pub fn draw_events(
    ui: &mut Ui<'_>,
    state: &mut PageState,
    busy: bool,
    emitted: &mut Option<(String, Value)>,
) {
    ui.column().w_fill().h_fill().gap(10).children(|ui| {
        ui.flow().w_fill().gap(8).items_center().children(|ui| {
            if state.has_events {
                if state.events_source_ok {
                    ui.badge("事件源就绪").success();
                } else {
                    ui.badge(format!("降级 HTTP {}", state.events_source_code))
                        .warning();
                }
                ui.badge(format!(
                    "显示 {} / 共 {}",
                    state.events.len(),
                    state.events_total
                ));
                if state.events_truncated {
                    ui.badge(format!("按上限 {} 截断", state.events_limit))
                        .warning();
                }
            }
            ui.text_input(&mut state.events_filter)
                .small()
                .placeholder("按关键字过滤事件")
                .w(220);
            ui.spacer();
            if ui
                .button("刷新事件")
                .primary()
                .small()
                .icon(IconName::Refresh)
                .disabled(busy)
                .clicked()
            {
                *emitted = Some((format!("{MODULE_ID}.events.list"), json!({})));
            }
        });

        if state.has_events && !state.events_source_ok {
            let detail = format!(
                "{}\n{}\n{}",
                state.events_source_uri, state.events_source_message, state.events_next_action
            );
            ui.alert(detail).title("事件源当前不可用（降级模式）").warning();
        }

        let needle = state.events_filter.trim().to_ascii_lowercase();
        let filtered_indices: Vec<usize> = state
            .events
            .iter()
            .enumerate()
            .filter(|(_, ev)| {
                needle.is_empty()
                    || ev.time.to_ascii_lowercase().contains(&needle)
                    || ev.level.to_ascii_lowercase().contains(&needle)
                    || ev.kind.to_ascii_lowercase().contains(&needle)
                    || ev.summary.to_ascii_lowercase().contains(&needle)
            })
            .map(|(i, _)| i)
            .collect();

        if filtered_indices.is_empty() {
            ui.empty(if state.has_events {
                "没有匹配的事件"
            } else {
                "尚未读取事件流"
            })
            .icon(IconName::List)
            .description("点击“刷新事件”调用 smartbird-thermostat.events.list。")
            .children(|ui| {
                if ui.button("读取事件").outline().disabled(busy).clicked() {
                    *emitted = Some((format!("{MODULE_ID}.events.list"), json!({})));
                }
            });
        } else {
            let columns = [
                TableColumn::new("时间").w(86),
                TableColumn::new("级别").w(72),
                TableColumn::new("类型").w(140),
                TableColumn::new("摘要").w_fill(),
            ];
            let mut table_sel = state
                .selected_event
                .and_then(|raw_idx| filtered_indices.iter().position(|&i| i == raw_idx));
            let rows_snapshot = state.events.clone();
            ui.table(&columns, filtered_indices.len())
                .h(220)
                .selected(&mut table_sel)
                .show(|row, pos| {
                    let ev = &rows_snapshot[filtered_indices[pos]];
                    row.text(&ev.time);
                    row.text(&ev.level);
                    row.text(&ev.kind).truncate();
                    row.text(&ev.summary).truncate();
                });
            state.selected_event = table_sel.map(|pos| filtered_indices[pos]);

            if let Some(ev) = state
                .selected_event
                .and_then(|idx| state.events.get(idx))
            {
                ui.card().children(|ui| {
                    ui.text("选中事件详情").font_bold();
                    let mut raw = ev.raw_pretty.clone();
                    ui.text_input(&mut raw)
                        .mono()
                        .multiline(6)
                        .no_wrap()
                        .read_only()
                        .w_fill();
                });
            }
        }
    });
}

pub fn draw_config(
    ui: &mut Ui<'_>,
    state: &mut PageState,
    busy: bool,
    emitted: &mut Option<(String, Value)>,
    requested_confirm: &mut Option<PendingConfirm>,
) {
    ui.scroll().w_fill().h_fill().gap(10).children(|ui| {
        ui.flow().w_fill().gap(8).items_center().children(|ui| {
            ui.tabs(&mut state.config_section, CONFIG_SECTIONS).line();
            ui.spacer();
            if ui
                .button("重新读取")
                .outline()
                .small()
                .disabled(busy)
                .clicked()
            {
                let cmd = match state.config_section {
                    ConfigSection::Runtime => format!("{MODULE_ID}.settings.get"),
                    ConfigSection::Facade => format!("{MODULE_ID}.config.get"),
                };
                state.clear_notice();
                *emitted = Some((cmd, json!({})));
            }
        });

        match state.config_section {
            ConfigSection::Facade => {
                draw_facade_config(ui, state, busy, requested_confirm);
            }
            ConfigSection::Runtime => {
                draw_runtime_config(ui, state, busy, emitted, requested_confirm);
            }
        }
    });
}

fn draw_facade_config(
    ui: &mut Ui<'_>,
    state: &mut PageState,
    busy: bool,
    requested_confirm: &mut Option<PendingConfirm>,
) {
    ui.card().children(|ui| {
        ui.row().w_fill().gap(8).items_center().children(|ui| {
            ui.text("SmartBird 门面策略").font_bold();
            ui.badge("baseUrl / 计划任务为固定只读项").primary();
            ui.spacer();
            if ui
                .button("保存门面策略")
                .primary()
                .small()
                .disabled(busy)
                .clicked()
            {
                match state.build_facade_save_args() {
                    Ok(args) => {
                        state.clear_notice();
                        let desc = format!(
                            "目标温度：{} °C · 轮询周期：{} 秒 · 事件上限：{} 条 · 告警通知：{}",
                            state.facade_draft.target_temperature_c,
                            state.facade_draft.poll_interval_seconds,
                            state.facade_draft.event_limit,
                            if state.facade_draft.notify_on_alarm {
                                "开启"
                            } else {
                                "关闭"
                            }
                        );
                        *requested_confirm = Some(PendingConfirm {
                            command: format!("{MODULE_ID}.config.save"),
                            args,
                            title: "确认保存门面策略？".to_string(),
                            description: desc,
                            confirm_label: "保存".to_string(),
                            danger: false,
                        });
                    }
                    Err(msg) => state.set_notice(msg, true),
                }
            }
        });

        let d = &mut state.facade_draft;
        ui.grid_cols(2).gap(10).children(|ui| {
            ui.field("Base URL（固定只读）").children(|ui| {
                ui.text_input(&mut d.base_url).mono().small().read_only();
            });
            ui.field("计划任务名（固定只读）").children(|ui| {
                ui.text_input(&mut d.scheduled_task_name)
                    .mono()
                    .small()
                    .read_only();
            });
            ui.field("状态路径").children(|ui| {
                if ui.text_input(&mut d.status_path).mono().small().changed() {
                    state.facade_dirty = true;
                }
            });
            ui.field("事件路径").children(|ui| {
                if ui.text_input(&mut d.events_path).mono().small().changed() {
                    state.facade_dirty = true;
                }
            });
            ui.field("Energy Server 基础 URL（仅回环 HTTP）")
                .children(|ui| {
                    if ui
                        .text_input(&mut d.energy_server_base_url)
                        .mono()
                        .small()
                        .changed()
                    {
                        state.facade_dirty = true;
                    }
                });
            ui.field("Energy 状态路径").children(|ui| {
                if ui
                    .text_input(&mut d.energy_status_path)
                    .mono()
                    .small()
                    .changed()
                {
                    state.facade_dirty = true;
                }
            });
            ui.field("ADB 路径").children(|ui| {
                if ui.text_input(&mut d.adb_path).mono().small().changed() {
                    state.facade_dirty = true;
                }
            });
            ui.field("原始服务日志路径（留空自动解析）")
                .children(|ui| {
                    if ui
                        .text_input(&mut d.service_log_path)
                        .mono()
                        .small()
                        .changed()
                    {
                        state.facade_dirty = true;
                    }
                });
        });

        ui.grid_cols(3).gap(10).children(|ui| {
            ui.field("目标温度 (°C, 0–120)").children(|ui| {
                if ui
                    .text_input(&mut d.target_temperature_c)
                    .small()
                    .changed()
                {
                    state.facade_dirty = true;
                }
            });
            ui.field("轮询周期 (秒, 5–3600)").children(|ui| {
                if ui
                    .text_input(&mut d.poll_interval_seconds)
                    .small()
                    .changed()
                {
                    state.facade_dirty = true;
                }
            });
            ui.field("事件上限 (1–500)").children(|ui| {
                if ui.text_input(&mut d.event_limit).small().changed() {
                    state.facade_dirty = true;
                }
            });
        });

        if ui.switch(&mut d.notify_on_alarm, "告警时推送通知").changed() {
            state.facade_dirty = true;
        }
    });
}

fn draw_runtime_config(
    ui: &mut Ui<'_>,
    state: &mut PageState,
    busy: bool,
    emitted: &mut Option<(String, Value)>,
    requested_confirm: &mut Option<PendingConfirm>,
) {
    ui.card().children(|ui| {
        ui.flow().w_fill().gap(8).items_center().children(|ui| {
            ui.text("运行时环境设置").font_bold();
            ui.spacer();
            if ui
                .button("测试环境")
                .outline()
                .small()
                .disabled(busy)
                .clicked()
            {
                match state.build_runtime_save_args() {
                    Ok(args) => {
                        state.clear_notice();
                        *emitted = Some((format!("{MODULE_ID}.settings.test"), args));
                    }
                    Err(msg) => state.set_notice(msg, true),
                }
            }
            if ui
                .button("仅保存")
                .outline()
                .small()
                .disabled(busy)
                .tooltip("仅写入配置文件，不重启正在运行的温控任务")
                .clicked()
            {
                match state.build_runtime_save_args() {
                    Ok(args) => {
                        state.clear_notice();
                        let secret_note = state.secret_change_summary();
                        *requested_confirm = Some(PendingConfirm {
                            command: format!("{MODULE_ID}.settings.save"),
                            args,
                            title: "确认仅保存运行时配置？".to_string(),
                            description: format!(
                                "将原子更新 settings.json 与 notification_config.json（不重启服务）。密钥变更：{secret_note}。"
                            ),
                            confirm_label: "确认保存".to_string(),
                            danger: false,
                        });
                    }
                    Err(msg) => state.set_notice(msg, true),
                }
            }
            if ui
                .button("保存并重启服务")
                .primary()
                .small()
                .disabled(busy)
                .clicked()
            {
                match state.build_runtime_save_args() {
                    Ok(args) => {
                        state.clear_notice();
                        let secret_note = state.secret_change_summary();
                        *requested_confirm = Some(PendingConfirm {
                            command: format!("{MODULE_ID}.settings.apply"),
                            args,
                            title: "确认保存并重启温控服务？".to_string(),
                            description: format!(
                                "将写入配置并重启 SmartBirdThermostat；按开关状态启停 Energy Server。密钥变更：{secret_note}。"
                            ),
                            confirm_label: "保存并重启".to_string(),
                            danger: true,
                        });
                    }
                    Err(msg) => state.set_notice(msg, true),
                }
            }
        });

        if !state.settings_status.is_empty() {
            ui.text(&state.settings_status).text_sm().muted();
        }
        if !state.settings_path.is_empty() {
            ui.text(&state.settings_path)
                .text_sm()
                .mono()
                .muted()
                .selectable();
        }
        if !state.test_checks.is_empty() {
            draw_checks_list(ui, &state.test_checks);
        }
    });

    // Section 1: Service & Devices.
    ui.card().children(|ui| {
        ui.text("服务与设备").font_bold();
        let d = &mut state.runtime_draft;
        ui.grid_cols(4).gap(8).children(|ui| {
            labeled_input(ui, "控制台监听地址", &mut d.service_host, &mut state.runtime_dirty, false);
            labeled_input(ui, "控制台端口", &mut d.service_port, &mut state.runtime_dirty, false);
            labeled_input(ui, "SmartBird TCP 地址", &mut d.smart_bird_host, &mut state.runtime_dirty, false);
            labeled_input(ui, "SmartBird TCP 端口", &mut d.smart_bird_port, &mut state.runtime_dirty, false);
        });
        ui.field("ADB serial 列表（逗号分隔）").children(|ui| {
            if ui
                .text_input(&mut d.adb_serials)
                .small()
                .mono()
                .placeholder("例如 host:5555,device-serial")
                .changed()
            {
                state.runtime_dirty = true;
            }
        });
    });

    // Section 2: Thermostat policy.
    ui.card().children(|ui| {
        ui.text("温控策略").font_bold();
        let d = &mut state.runtime_draft;
        ui.grid_cols(4).gap(8).children(|ui| {
            labeled_input(ui, "循环周期（秒）", &mut d.loop_sec, &mut state.runtime_dirty, false);
            labeled_input(ui, "最短开启（秒）", &mut d.min_on_sec, &mut state.runtime_dirty, false);
            labeled_input(ui, "最短关闭（秒）", &mut d.min_off_sec, &mut state.runtime_dirty, false);
            labeled_input(ui, "露点余量（°C）", &mut d.margin_c, &mut state.runtime_dirty, false);
            labeled_input(ui, "最低表面温度（°C）", &mut d.min_surface_c, &mut state.runtime_dirty, false);
            labeled_input(ui, "开启表面温度（°C）", &mut d.on_surface_c, &mut state.runtime_dirty, false);
            labeled_input(ui, "温控滞回（°C）", &mut d.hysteresis_c, &mut state.runtime_dirty, false);
            labeled_input(ui, "冷凝保护差值（°C）", &mut d.condensation_guard_c, &mut state.runtime_dirty, false);
        });
    });

    // Section 3: Weather & fallback.
    ui.card().children(|ui| {
        ui.text("天气与备用环境").font_bold();
        let d = &mut state.runtime_draft;
        ui.grid_cols(5).gap(8).children(|ui| {
            labeled_input(ui, "备用温度（°C）", &mut d.default_ambient_c, &mut state.runtime_dirty, false);
            labeled_input(ui, "备用湿度（%）", &mut d.default_rh, &mut state.runtime_dirty, false);
            labeled_input(ui, "高德城市代码", &mut d.amap_city, &mut state.runtime_dirty, false);
            labeled_input(ui, "请求超时（秒）", &mut d.amap_timeout_sec, &mut state.runtime_dirty, false);
            labeled_input(ui, "刷新周期（秒）", &mut d.weather_refresh_sec, &mut state.runtime_dirty, false);
        });
        let amap_placeholder = if state.has_amap_key {
            "已有密钥；留空将继续使用"
        } else {
            "尚未保存密钥"
        };
        ui.row().w_fill().gap(10).items_end().children(|ui| {
            ui.column().w_fill().children(|ui| {
                ui.field("高德 API Key（保存在本机受限密钥库，不写入配置文件）")
                    .children(|ui| {
                        ui.text_input(&mut state.amap_key_input)
                            .password()
                            .revealable()
                            .small()
                            .placeholder(amap_placeholder);
                    });
            });
            ui.checkbox(&mut state.remove_amap_key, "删除已保存密钥");
        });
    });

    // Section 4: Energy Server & USB Meter.
    ui.card().children(|ui| {
        ui.text("Energy Server 与 USB Meter").font_bold();
        if ui
            .checkbox(
                &mut state.runtime_draft.energy_server_enabled,
                "随 SmartBird 注册并启动 Energy Server",
            )
            .changed()
        {
            state.runtime_dirty = true;
        }
        ui.text("启用本机任务时，URL 必须使用 http://127.0.0.1:<port>/。")
            .text_sm()
            .muted();
        let mut backend: &'static str = match state.runtime_draft.energy_backend.as_str() {
            "uia" => "uia",
            _ => "hid",
        };
        let mut selector_mode: &'static str =
            match state.runtime_draft.usb_meter_selector_mode.as_str() {
                "serial" => "serial",
                "path" => "path",
                "title" => "title",
                _ => "auto",
            };
        let draft = &mut state.runtime_draft;
        let dirty = &mut state.runtime_dirty;
        ui.grid_cols(4).gap(8).children(|ui| {
            labeled_input(ui, "Energy Server URL", &mut draft.energy_server_url, dirty, true);
            ui.field("后端").children(|ui| {
                if ui.select(&mut backend, ENERGY_BACKENDS).small().w_fill().changed() {
                    *dirty = true;
                }
            });
            ui.field("选择方式").children(|ui| {
                if ui
                    .select(&mut selector_mode, METER_SELECTORS)
                    .small()
                    .w_fill()
                    .changed()
                {
                    *dirty = true;
                }
            });
            labeled_input(ui, "USB Meter selector", &mut draft.usb_meter_selector, dirty, true);
        });
        draft.energy_backend = backend.to_string();
        draft.usb_meter_selector_mode = selector_mode.to_string();
        if ui
            .checkbox(
                &mut draft.energy_allow_unsafe_control,
                "允许 Energy Server 执行创建、开始、暂停和停止会话操作",
            )
            .changed()
        {
            *dirty = true;
        }
    });

    // Section 5: Notifications.
    ui.card().children(|ui| {
        ui.text("邮件通知").font_bold();
        let d = &mut state.runtime_draft;
        if ui
            .checkbox(&mut d.notifications_enabled, "启用异常和恢复邮件")
            .changed()
        {
            state.runtime_dirty = true;
        }
        ui.grid_cols(4).gap(8).children(|ui| {
            labeled_input(ui, "SMTP 主机", &mut d.smtp_host, &mut state.runtime_dirty, false);
            labeled_input(ui, "端口", &mut d.smtp_port, &mut state.runtime_dirty, false);
            labeled_input(ui, "用户名", &mut d.smtp_username, &mut state.runtime_dirty, false);
            labeled_input(ui, "发件人", &mut d.smtp_sender, &mut state.runtime_dirty, false);
        });
        let smtp_placeholder = if state.has_smtp_password {
            "已有密码；留空将继续使用"
        } else {
            "尚未保存密码"
        };
        ui.grid_cols(2).gap(8).children(|ui| {
            labeled_input(
                ui,
                "收件人（逗号分隔）",
                &mut d.smtp_recipients,
                &mut state.runtime_dirty,
                false,
            );
            ui.field("SMTP 密码（不写入 notification_config.json）")
                .children(|ui| {
                    ui.text_input(&mut state.smtp_password_input)
                        .password()
                        .revealable()
                        .small()
                        .placeholder(smtp_placeholder);
                });
        });
        ui.grid_cols(3).gap(8).children(|ui| {
            labeled_input(ui, "检查周期（秒）", &mut d.notification_monitor_sec, &mut state.runtime_dirty, false);
            labeled_input(ui, "冷却时间（秒）", &mut d.notification_cooldown_sec, &mut state.runtime_dirty, false);
            labeled_input(ui, "期望最少设备", &mut d.notification_expected_min_devices, &mut state.runtime_dirty, false);
        });
        ui.flow().gap(14).items_center().children(|ui| {
            if ui.checkbox(&mut d.smtp_ssl, "SSL").changed() {
                state.runtime_dirty = true;
            }
            if ui.checkbox(&mut d.smtp_start_tls, "STARTTLS").changed() {
                state.runtime_dirty = true;
            }
            if ui
                .checkbox(&mut d.notification_send_recovery, "发送恢复通知")
                .changed()
            {
                state.runtime_dirty = true;
            }
            ui.checkbox(&mut state.remove_smtp_password, "删除已保存密码");
        });
    });
}

pub fn draw_logs(
    ui: &mut Ui<'_>,
    state: &mut PageState,
    busy: bool,
    emitted: &mut Option<(String, Value)>,
) {
    ui.scroll().w_fill().h_fill().gap(10).children(|ui| {
        ui.flow().w_fill().gap(8).items_center().children(|ui| {
            ui.tabs(&mut state.log_view_mode, LOG_MODES).line();
            ui.text_input(&mut state.log_filter)
                .small()
                .placeholder("过滤日志行")
                .w(200);
            ui.spacer();
            if ui
                .button("刷新日志")
                .outline()
                .small()
                .icon(IconName::Refresh)
                .disabled(busy)
                .clicked()
            {
                *emitted = Some((format!("{MODULE_ID}.logs.summary"), json!({})));
            }
            if ui
                .button("硬件诊断")
                .outline()
                .small()
                .disabled(busy)
                .clicked()
            {
                *emitted = Some((format!("{MODULE_ID}.hardware.diagnostics"), json!({})));
            }
            if ui
                .button("门面自检")
                .primary()
                .small()
                .disabled(busy)
                .clicked()
            {
                *emitted = Some((format!("{MODULE_ID}.self-test"), json!({})));
            }
        });

        ui.card().children(|ui| {
            ui.row().w_fill().gap(8).items_center().children(|ui| {
                ui.text("日志文件摘要").font_bold();
                if state.logs.state == "ready" {
                    ui.badge("就绪").success();
                } else if !state.logs.state.is_empty() {
                    ui.badge("暂无日志").warning();
                }
                ui.text(format!("{} 个模块日志", state.logs.file_count))
                    .text_sm()
                    .muted();
            });
            kv_row(ui, "日志目录", &state.logs.log_directory);
            kv_row(
                ui,
                "原始服务日志",
                &format!(
                    "{} ({}{})",
                    state.logs.service_log_path,
                    if state.logs.service_log_exists {
                        format!("{} B", state.logs.service_log_length)
                    } else {
                        "尚未生成".to_string()
                    },
                    if state.logs.service_log_updated_at.is_empty() {
                        String::new()
                    } else {
                        format!(", 更新于 {}", state.logs.service_log_updated_at)
                    }
                ),
            );
            if !state.logs.next_action.is_empty() {
                ui.alert(&state.logs.next_action).warning();
            }
            if !state.logs.files.is_empty() {
                let columns = [
                    TableColumn::new("文件名").w_fill(),
                    TableColumn::new("大小").w(90).align(Align::End),
                    TableColumn::new("更新时间").w(180),
                ];
                let files = state.logs.files.clone();
                ui.table(&columns, files.len())
                    .h(120)
                    .show(|row, i| {
                        row.text(&files[i].name);
                        row.text(format!("{} B", files[i].length));
                        row.text(&files[i].updated_at).truncate();
                    });
            }
        });

        ui.card().children(|ui| {
            let source_text = match state.log_view_mode {
                LogViewMode::Service => &state.logs.service_log_tail,
                LogViewMode::Module => &state.logs.module_log_tail,
            };
            let filter = state.log_filter.trim().to_ascii_lowercase();
            let mut filtered = if filter.is_empty() {
                source_text.clone()
            } else {
                source_text
                    .lines()
                    .filter(|l| l.to_ascii_lowercase().contains(&filter))
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            ui.text(match state.log_view_mode {
                LogViewMode::Service => "原始服务日志尾部（最多 40 行，已脱敏）",
                LogViewMode::Module => "模块日志尾部（最多 40 行，已脱敏）",
            })
            .font_bold();
            if filtered.trim().is_empty() {
                ui.text("当前暂无日志内容。")
                    .text_sm()
                    .muted();
            } else {
                ui.text_input(&mut filtered)
                    .mono()
                    .multiline(10)
                    .no_wrap()
                    .read_only()
                    .w_fill();
            }
        });

        if !state.diagnostics.is_empty() {
            ui.card().children(|ui| {
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    ui.text("硬件依赖诊断").font_bold();
                    if state.diagnostics_state == "ready" {
                        ui.badge("全部可达").success();
                    } else {
                        ui.badge("降级").warning();
                    }
                });
                draw_checks_list(ui, &state.diagnostics);
            });
        }

        if let Some(ref st) = state.self_test {
            ui.card().children(|ui| {
                ui.text("门面自检报告").font_bold();
                let mut text = serde_json::to_string_pretty(st).unwrap_or_else(|_| st.to_string());
                ui.text_input(&mut text)
                    .mono()
                    .multiline(8)
                    .no_wrap()
                    .read_only()
                    .w_fill();
            });
        }
    });
}

fn draw_saved_schedules_card(ui: &mut Ui<'_>, state: &mut PageState, busy: bool) {
    let target_value = format!("{} °C", state.facade_draft.target_temperature_c);
    let target_sub = format!(
        "开启 {} °C · 最低 {} °C",
        state.runtime_draft.on_surface_c, state.runtime_draft.min_surface_c
    );
    let loop_value = format!("{} 秒", state.runtime_draft.loop_sec);
    let loop_sub = format!(
        "界面轮询 {} 秒 · 最短开/关 {}/{} 秒",
        state.facade_draft.poll_interval_seconds,
        state.runtime_draft.min_on_sec,
        state.runtime_draft.min_off_sec
    );
    let margin_value = format!("{} °C", state.runtime_draft.margin_c);
    let margin_sub = format!(
        "滞回 {} °C · 冷凝保护 {} °C",
        state.runtime_draft.hysteresis_c, state.runtime_draft.condensation_guard_c
    );
    let weather_value = format!("天气 {} 秒", state.runtime_draft.weather_refresh_sec);
    let weather_sub = format!(
        "告警通知：{} · 检查 {} 秒",
        if state.runtime_draft.notifications_enabled {
            "开启"
        } else {
            "关闭"
        },
        state.runtime_draft.notification_monitor_sec
    );
    let summary_line = format!(
        "备用环境 {} °C / {}% · Energy Server：{} · 高德密钥：{} · 邮件密码：{}",
        state.runtime_draft.default_ambient_c,
        state.runtime_draft.default_rh,
        if state.runtime_draft.energy_server_enabled {
            "随服务启用"
        } else {
            "未启用"
        },
        if state.has_amap_key {
            "已配置"
        } else {
            "未填写"
        },
        if state.has_smtp_password {
            "已配置"
        } else {
            "未填写"
        }
    );

    ui.card().children(|ui| {
        ui.flow().w_fill().gap(8).items_center().children(|ui| {
            ui.text("已保存的温控计划与策略").font_bold();
            ui.spacer();
            if ui
                .button("调整计划")
                .outline()
                .small()
                .disabled(busy)
                .clicked()
            {
                state.clear_notice();
                state.tab = Tab::Config;
            }
        });
        ui.grid(165).gap(8).children(|ui| {
            metric_card(ui, "目标温度", target_value, target_sub);
            metric_card(ui, "巡检与控制周期", loop_value, loop_sub);
            metric_card(ui, "露点保护余量", margin_value, margin_sub);
            metric_card(ui, "天气与通知计划", weather_value, weather_sub);
        });
        ui.text(summary_line).text_sm().muted();
    });
}

fn draw_runtime_readiness_card(ui: &mut Ui<'_>, state: &PageState) {
    let rt = &state.runtime;
    let status_text = |ready: bool| -> &'static str {
        if !rt.known {
            "待读取"
        } else if ready {
            "已就绪"
        } else {
            "待准备"
        }
    };
    let adb_label = if !rt.known {
        "待读取"
    } else if rt.adb_bundled {
        "已内置"
    } else {
        "使用系统路径"
    };

    ui.card().children(|ui| {
        ui.flow().w_fill().gap(8).items_center().children(|ui| {
            ui.text("本机组件与连接准备").font_bold();
            if rt.known && rt.ready {
                ui.badge("已就绪").success();
            } else if rt.known {
                ui.badge("待准备").warning();
            } else {
                ui.badge("待读取");
            }
        });
        ui.grid(165).gap(8).children(|ui| {
            metric_card(
                ui,
                "SmartBird 目录",
                status_text(rt.smart_bird_ready).to_string(),
                "随发行目录自动识别".to_string(),
            );
            metric_card(
                ui,
                "Python 环境",
                status_text(rt.python_ready).to_string(),
                "随发行目录内置".to_string(),
            );
            metric_card(
                ui,
                "任务脚本",
                status_text(rt.scripts_ready).to_string(),
                "按需由用户确认后启动".to_string(),
            );
            metric_card(
                ui,
                "ADB 工具",
                adb_label.to_string(),
                "可在环境设置中调整".to_string(),
            );
        });
        if !rt.smart_bird_path.is_empty() {
            kv_row(ui, "SmartBird 路径", &rt.smart_bird_path);
        }
        if !rt.python_path.is_empty() {
            kv_row(ui, "Python 路径", &rt.python_path);
        }
        if !rt.adb_path.is_empty() {
            kv_row(ui, "ADB 路径", &rt.adb_path);
        }
        ui.text("所有配置均保存在当前用户目录，日常查看和保存无需管理员权限。")
            .text_sm()
            .muted();
    });
}

fn metric_card(ui: &mut Ui<'_>, label: &str, value: String, subtitle: String) {
    let theme = ui.theme();
    ui.column()
        .p(12)
        .gap(4)
        .bg_surface()
        .bordered()
        .rounded_lg()
        .children(|ui| {
            ui.text(label).text_sm().muted();
            ui.text(value)
                .text_size(20)
                .font_bold()
                .tabular_nums(true)
                .text_color(theme.foreground);
            ui.text(subtitle).text_sm().muted().truncate();
        });
}

fn draw_checks_list(ui: &mut Ui<'_>, checks: &[CheckItem]) {
    ui.column().w_fill().gap(6).children(|ui| {
        for c in checks {
            ui.row()
                .w_fill()
                .p(8)
                .gap(8)
                .items_center()
                .bg_muted()
                .rounded_md()
                .children(|ui| {
                    if c.ok {
                        ui.badge("正常").success().icon(IconName::Check);
                    } else if c.required {
                        ui.badge("异常").danger().icon(IconName::Error);
                    } else {
                        ui.badge("提示").warning().icon(IconName::Warning);
                    }
                    ui.text(&c.label).font_medium();
                    ui.text(&c.message).text_sm().muted().truncate().w_fill();
                    if !c.uri.is_empty() {
                        ui.text(&c.uri).text_sm().mono().muted().truncate();
                    }
                });
        }
    });
}

fn kv_row(ui: &mut Ui<'_>, label: &str, value: &str) {
    ui.row().w_fill().gap(8).items_center().children(|ui| {
        ui.text(label).text_sm().muted().w(120);
        ui.text(if value.is_empty() { "—" } else { value })
            .text_sm()
            .mono()
            .selectable()
            .w_fill();
    });
}

fn labeled_input(
    ui: &mut Ui<'_>,
    label: &str,
    value: &mut String,
    dirty: &mut bool,
    mono: bool,
) {
    ui.field(label).children(|ui| {
        let input = ui.text_input(value).small();
        let resp = if mono {
            input.mono().response()
        } else {
            input.response()
        };
        if resp.changed() {
            *dirty = true;
        }
    });
}

fn opt_temp(v: Option<f64>) -> String {
    v.map(|x| format!("{x:.1} °C"))
        .unwrap_or_else(|| "—".to_string())
}
