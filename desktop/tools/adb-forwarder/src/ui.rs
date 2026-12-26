//! Native Simplified Chinese CPUI 0.4.3 interface for ADB Forwarder.
//!
//! Covers all 3 host-routed views without rendering global navigation or titles:
//! - `forward`: live wired/Wi-Fi device status, detected USB/wireless devices, adb forward/reverse,
//!   and bounded forwarding workflow (preflight/start/retry/cancel/cleanup).
//! - `settings`: ADB environment path, WakeupPad ID, `devices.ini` wired/Wi-Fi editors, and
//!   broker-only PortProxy mappings with plan preview.
//! - `diagnostics`: runtime checks, current PortProxy rules, pending NetworkBroker approval
//!   requests, USB/device events, and filtered logs.

use std::collections::HashSet;

use cpui::{Align, IconName, TableColumn, Tone, Ui};
use serde_json::{Value, json};

const MAX_FORWARD_PORT: u16 = 50_535;
const INTERNAL_PORT_OFFSET: u16 = 15_000;
const DEFAULT_REMOTE_HOST: &str = "r743";
const DEFAULT_REMOTE_ADB_PATH: &str = "/android/aosp/out/soong/host/linux-x86/bin/adb";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum ConnectionMode {
    #[default]
    Wired,
    Wireless,
}

#[derive(Debug, Clone, Default)]
struct ForwardConfigEditor {
    device_id: String,
    port: String,
}

#[derive(Debug, Clone)]
struct WifiConfigEditor {
    name: String,
    enabled: bool,
    usb_serial: String,
    host: String,
    port: String,
    interval_seconds: String,
}

#[derive(Debug, Clone)]
struct MappingEditor {
    id: String,
    name: String,
    enabled: bool,
    listen_address: String,
    shared_port: String,
    connect_address: String,
    connect_port: String,
}

/// Host-driven CPUI page for `adb-forwarder`.
///
/// The host passes the latest command response object with optional `_command`, `_route`,
/// `_error`, and `_busy` keys. On the first call with `{}`, this page emits a single safe
/// read-only `"state"` query (no network probes, no writes).
pub struct Page {
    initial_query_sent: bool,
    synced_revision: Option<u64>,
    synced_config_sig: String,
    synced_mappings_sig: String,

    // Forward route interaction state
    connection_mode: ConnectionMode,
    selected_device_id: String,
    selected_forward_row: Option<usize>,
    selected_wifi_row: Option<usize>,
    selected_detected_row: Option<usize>,
    local_forward_port: u16,
    shared_port: u16,
    device_port: u16,
    include_ssh: bool,
    remote_host: String,
    remote_adb_path: String,
    show_socket_rules: bool,
    show_workflow_panel: bool,
    new_forward_serial: String,
    new_forward_local: String,
    new_forward_remote: String,
    new_reverse_serial: String,
    new_reverse_remote: String,
    new_reverse_local: String,
    local_notice: String,

    // Settings route draft state
    adb_path: String,
    wakeup_pad_device_id: String,
    config_dirty: bool,
    forward_editors: Vec<ForwardConfigEditor>,
    wifi_editors: Vec<WifiConfigEditor>,
    mappings_dirty: bool,
    mapping_editors: Vec<MappingEditor>,
    broker_reason: String,

    // Diagnostics route state
    log_filter: String,
    show_all_broker_requests: bool,
}

impl Default for Page {
    fn default() -> Self {
        Self {
            initial_query_sent: false,
            synced_revision: None,
            synced_config_sig: String::new(),
            synced_mappings_sig: String::new(),
            connection_mode: ConnectionMode::Wired,
            selected_device_id: String::new(),
            selected_forward_row: None,
            selected_wifi_row: None,
            selected_detected_row: None,
            local_forward_port: 15_556,
            shared_port: 15_557,
            device_port: 5_555,
            include_ssh: false,
            remote_host: DEFAULT_REMOTE_HOST.to_string(),
            remote_adb_path: DEFAULT_REMOTE_ADB_PATH.to_string(),
            show_socket_rules: false,
            show_workflow_panel: false,
            new_forward_serial: String::new(),
            new_forward_local: String::new(),
            new_forward_remote: String::new(),
            new_reverse_serial: String::new(),
            new_reverse_remote: String::new(),
            new_reverse_local: String::new(),
            local_notice: String::new(),
            adb_path: "adb".to_string(),
            wakeup_pad_device_id: String::new(),
            config_dirty: false,
            forward_editors: Vec::new(),
            wifi_editors: Vec::new(),
            mappings_dirty: false,
            mapping_editors: Vec::new(),
            broker_reason: String::new(),
            log_filter: String::new(),
            show_all_broker_requests: false,
        }
    }
}

impl Page {
    /// Renders the active route (`forward`, `settings`, or `diagnostics`) from `snapshot`
    /// and returns an optional `(command, args)` pair for the host to dispatch.
    pub fn show(
        &mut self,
        ui: &mut Ui<'_>,
        snapshot: &Value,
    ) -> Option<(String, Value)> {
        let route = normalize_route(str_at(snapshot, "_route").unwrap_or("forward"));
        let busy = bool_at(snapshot, "_busy").unwrap_or(false);
        let host_error = str_at(snapshot, "_error")
            .unwrap_or("")
            .trim()
            .to_string();

        let host_cmd = str_at(snapshot, "_command").unwrap_or("");
        if host_error.is_empty() && host_cmd == "adb-forwarder.config.save" && bool_at(snapshot, "ok") == Some(true) {
            self.config_dirty = false;
        }
        if host_error.is_empty()
            && (host_cmd == "updateSettings" || host_cmd == "adb-forwarder.mappings.save")
            && bool_at(snapshot, "ok") == Some(true)
        {
            self.mappings_dirty = false;
        }

        let mut emitted: Option<(String, Value)> = None;

        // Safe single read-only initial hydration when host passes empty snapshot `{}`.
        let is_empty_snapshot = snapshot
            .as_object()
            .is_some_and(|map| map.keys().all(|k| k.starts_with('_')));
        if is_empty_snapshot && !self.initial_query_sent && !busy && host_error.is_empty() {
            self.initial_query_sent = true;
            emitted = Some(("state".to_string(), json!({})));
        }

        let parsed = ParsedSnapshot::from_value(snapshot);
        self.sync_drafts_from_snapshot(&parsed);

        ui.scroll().w_fill().h_fill().children(|ui| {
            ui.column().w_fill().p(12).gap(10).children(|ui| {
                if !host_error.is_empty() {
                    ui.alert(host_error.as_str()).danger().title("操作失败");
                }
                if !parsed.config_error.is_empty() {
                    let msg = format!("{}\n{}", parsed.config_error, parsed.config_path);
                    ui.alert(msg.as_str()).warning().title("设备配置需要处理");
                }
                if !parsed.settings_error.is_empty() {
                    ui.alert(parsed.settings_error.as_str())
                        .warning()
                        .title("设置文件需要处理");
                }
                if !self.local_notice.is_empty() {
                    ui.alert(self.local_notice.as_str()).primary();
                }

                match route {
                    "settings" => self.render_settings(ui, &parsed, busy, &mut emitted),
                    "diagnostics" => self.render_diagnostics(ui, &parsed, busy, &mut emitted),
                    _ => self.render_forward(ui, &parsed, busy, &mut emitted),
                }
            });
        });

        emitted
    }

    fn sync_drafts_from_snapshot(&mut self, parsed: &ParsedSnapshot) {
        if !self.config_dirty && parsed.has_config_section {
            let sig = format!(
                "{}|{}|{:?}|{:?}",
                parsed.adb_path,
                parsed.wakeup_pad_device_id,
                parsed.config_forward_entries,
                parsed.config_wifi_entries
            );
            if sig != self.synced_config_sig {
                self.synced_config_sig = sig;
                if !parsed.adb_path.is_empty() {
                    self.adb_path = parsed.adb_path.clone();
                }
                self.wakeup_pad_device_id = parsed.wakeup_pad_device_id.clone();
                self.forward_editors = parsed
                    .config_forward_entries
                    .iter()
                    .map(|(id, port)| ForwardConfigEditor {
                        device_id: id.clone(),
                        port: if *port > 0 {
                            port.to_string()
                        } else {
                            String::new()
                        },
                    })
                    .collect();
                self.wifi_editors = parsed
                    .config_wifi_entries
                    .iter()
                    .map(|item| WifiConfigEditor {
                        name: item.name.clone(),
                        enabled: item.enabled,
                        usb_serial: item.usb_serial.clone(),
                        host: item.host.clone(),
                        port: if item.port > 0 {
                            item.port.to_string()
                        } else {
                            String::new()
                        },
                        interval_seconds: if item.interval_seconds > 0 {
                            item.interval_seconds.to_string()
                        } else {
                            "60".to_string()
                        },
                    })
                    .collect();
            }
        }

        if !self.mappings_dirty && parsed.has_mappings_section {
            let sig = format!("{:?}", parsed.mappings);
            if sig != self.synced_mappings_sig {
                self.synced_mappings_sig = sig;
                self.mapping_editors = parsed
                    .mappings
                    .iter()
                    .map(|m| MappingEditor {
                        id: m.id.clone(),
                        name: m.name.clone(),
                        enabled: m.enabled,
                        listen_address: if m.listen_address.is_empty() {
                            "0.0.0.0".to_string()
                        } else {
                            m.listen_address.clone()
                        },
                        shared_port: if m.listen_port > 0 {
                            m.listen_port.to_string()
                        } else {
                            String::new()
                        },
                        connect_address: if m.connect_address.is_empty() {
                            "127.0.0.1".to_string()
                        } else {
                            m.connect_address.clone()
                        },
                        connect_port: if m.connect_port > 0 {
                            m.connect_port.to_string()
                        } else {
                            String::new()
                        },
                    })
                    .collect();
            }
        }

        if parsed.settings_revision.is_some() {
            self.synced_revision = parsed.settings_revision;
        }

        if self.selected_device_id.is_empty() {
            if let Some(first) = parsed
                .detected_devices
                .iter()
                .find(|d| d.authorized)
                .or_else(|| parsed.detected_devices.first())
            {
                self.selected_device_id = first.id.clone();
                self.connection_mode = if first.is_wireless {
                    ConnectionMode::Wireless
                } else {
                    ConnectionMode::Wired
                };
            }
        }
    }

    // =========================================================================
    // Route: forward
    // =========================================================================
    fn render_forward(
        &mut self,
        ui: &mut Ui<'_>,
        parsed: &ParsedSnapshot,
        busy: bool,
        emitted: &mut Option<(String, Value)>,
    ) {
        let theme = ui.theme();

        // Compact status + action bar (no global title/nav)
        ui.flow().w_fill().gap(8).children(|ui| {
            let (label, tone) = health_badge(&parsed.health);
            ui.badge(label).tone(tone);
            if parsed.workflow_active {
                ui.badge("工作流执行中").tone(Tone::Accent);
            }
            if busy {
                ui.spinner().size(14);
                ui.text("正在处理…").text_sm().muted();
            } else if !parsed.summary.is_empty() {
                ui.text(parsed.summary.as_str()).text_sm().muted();
            } else {
                ui.text("尚未读取服务状态，请点击刷新。").text_sm().muted();
            }
            ui.spacer();
            if parsed.workflow_active
                && ui.button("取消工作流").small().danger().clicked()
            {
                emit_once(emitted, "adb-forwarder.workflow.cancel", json!({}));
            }
            if ui
                .button("读取状态")
                .small()
                .outline()
                .disabled(busy)
                .clicked()
            {
                emit_once(emitted, "state", json!({}));
            }
            if ui
                .button("扫描设备")
                .icon(IconName::Refresh)
                .small()
                .primary()
                .loading(busy)
                .disabled(busy)
                .clicked()
            {
                emit_once(emitted, "refresh", json!({}));
            }
        });

        // Permission-required / pending broker approval / broker unavailability callout
        if parsed.broker_available == Some(false) && !parsed.broker_message.is_empty() {
            ui.alert(parsed.broker_message.as_str())
                .warning()
                .title("管理员 Broker 当前不可用");
        }
        if let Some(msg) = &parsed.permission_required_message {
            let detail = match &parsed.permission_required_token {
                Some(tok) if tok.len() >= 8 => {
                    format!(
                        "{msg}（审批令牌 {}，仅通过 mpt-broker 执行）",
                        tok.get(..8).unwrap_or(tok)
                    )
                }
                _ => format!("{msg}（仅通过 mpt-broker 执行）"),
            };
            ui.alert(detail.as_str())
                .warning()
                .title("等待管理员 Broker 审批");
        } else if !parsed.broker_requests.is_empty() {
            let active_count = parsed.broker_requests.iter().filter(|r| !r.expired).count();
            if active_count > 0 {
                let text = format!(
                    "当前有 {active_count} 条待审批 PortProxy 请求；本工具不会直接提权执行系统命令。"
                );
                ui.alert(text.as_str()).primary().title("存在待处理审批请求");
            }
        }

        // Primary 2-column overview: Wired Forward Devices | Wi-Fi ADB Devices
        ui.grid_cols(2).gap(10).children(|ui| {
            ui.card().p(12).gap(8).children(|ui| {
                ui.row().w_fill().justify_between().items_center().children(|ui| {
                    ui.text("有线转发设备").font_semibold();
                    ui.badge(format!("共 {} 台", parsed.forward_devices.len()));
                });
                if parsed.forward_devices.is_empty() {
                    ui.row().w_fill().py(14).justify_center().children(|ui| {
                        ui.text("暂无已配置的有线转发设备").text_sm().muted();
                    });
                } else {
                    let cols = [
                        TableColumn::new("ADB 序列号").w(150),
                        TableColumn::new("共享端口").w(68).align(Align::End),
                        TableColumn::new("状态").w(76),
                        TableColumn::new("转发").w_fill(),
                        TableColumn::new("最后在线").w(118),
                    ];
                    let row_h = 26;
                    let table_h = ((parsed.forward_devices.len() + 1) * row_h + 6).min(240) as f32;
                    ui.table(&cols, parsed.forward_devices.len())
                        .row_height(row_h)
                        .h(table_h)
                        .selected(&mut self.selected_forward_row)
                        .show(|row, i| {
                            let item = &parsed.forward_devices[i];
                            row.text(item.device_id.as_str()).mono().text_sm().truncate();
                            row.text(item.public_port).mono().text_sm();
                            row.cell(|ui| {
                                let (txt, color) = if item.status == "online" {
                                    ("● 在线", theme.success)
                                } else if item.status == "unauthorized" {
                                    ("● 待授权", theme.warning)
                                } else if item.status == "offline" {
                                    ("● 离线", theme.danger)
                                } else {
                                    ("● 已断开", theme.danger)
                                };
                                ui.text(txt).text_sm().text_color(color);
                            });
                            let fwd_label = if item.status != "online" {
                                "等待设备"
                            } else if item.adb_forward_ready && item.port_proxy_ready {
                                "已就绪"
                            } else if item.adb_forward_ready {
                                "待共享规则"
                            } else {
                                "未建立"
                            };
                            row.text(fwd_label).text_sm().truncate();
                            row.text(compact_timestamp(&item.last_seen_online))
                                .mono()
                                .text_sm()
                                .muted()
                                .truncate();
                        });
                }
            });

            ui.card().p(12).gap(8).children(|ui| {
                ui.row().w_fill().justify_between().items_center().children(|ui| {
                    ui.text("Wi-Fi ADB 设备").font_semibold();
                    ui.badge(format!("共 {} 台", parsed.wifi_devices.len()));
                });
                if parsed.wifi_devices.is_empty() {
                    ui.row().w_fill().py(14).justify_center().children(|ui| {
                        ui.text("暂无已配置的 Wi-Fi ADB 设备").text_sm().muted();
                    });
                } else {
                    let cols = [
                        TableColumn::new("名称").w(88),
                        TableColumn::new("端点").w(122),
                        TableColumn::new("USB 序列号").w(110),
                        TableColumn::new("状态").w(78),
                        TableColumn::new("最后操作").w_fill(),
                    ];
                    let row_h = 26;
                    let table_h = ((parsed.wifi_devices.len() + 1) * row_h + 6).min(240) as f32;
                    ui.table(&cols, parsed.wifi_devices.len())
                        .row_height(row_h)
                        .h(table_h)
                        .selected(&mut self.selected_wifi_row)
                        .show(|row, i| {
                            let item = &parsed.wifi_devices[i];
                            row.text(item.name.as_str()).font_medium().text_sm().truncate();
                            row.text(format!("{}:{}", item.host, item.port))
                                .mono()
                                .text_sm()
                                .truncate();
                            row.text(item.usb_serial.as_str()).mono().text_sm().truncate();
                            row.cell(|ui| {
                                let (txt, color) = wifi_status_label(&item.status, item.enabled, &theme);
                                ui.text(txt).text_sm().text_color(color);
                            });
                            row.text(item.last_action.as_str()).text_sm().muted().truncate();
                        });
                }
            });
        });

        // Detected live ADB devices
        ui.card().p(12).gap(8).children(|ui| {
            ui.row().w_fill().justify_between().items_center().children(|ui| {
                ui.text("已检测到的 ADB 设备").font_semibold();
                ui.row().gap(6).children(|ui| {
                    ui.badge(format!("{} 台", parsed.detected_devices.len()));
                    if ui
                        .button("仅扫描 ADB")
                        .small()
                        .outline()
                        .disabled(busy)
                        .clicked()
                    {
                        emit_once(emitted, "adb-forwarder.devices.scan", json!({}));
                    }
                });
            });
            if parsed.detected_devices.is_empty() {
                ui.row().w_fill().py(10).justify_center().children(|ui| {
                    ui.text("当前未检测到设备。连接 USB 并确认调试授权后点击“扫描设备”。")
                        .text_sm()
                        .muted();
                });
            } else {
                let cols = [
                    TableColumn::new("序列号 / 端点").w(180),
                    TableColumn::new("连接方式").w(70),
                    TableColumn::new("型号").w(130),
                    TableColumn::new("授权状态").w(82),
                    TableColumn::new("产品").w_fill(),
                    TableColumn::new("操作").w(120),
                ];
                let row_h = 30;
                let table_h = ((parsed.detected_devices.len() + 1) * row_h + 6).min(220) as f32;
                let mut select_dev: Option<(String, bool)> = None;
                let mut add_dev: Option<String> = None;
                ui.table(&cols, parsed.detected_devices.len())
                    .row_height(row_h)
                    .h(table_h)
                    .selected(&mut self.selected_detected_row)
                    .show(|row, i| {
                        let dev = &parsed.detected_devices[i];
                        row.text(dev.id.as_str()).mono().text_sm().truncate();
                        row.text(if dev.is_wireless { "无线" } else { "USB" })
                            .text_sm();
                        row.text(dev.model.as_str()).text_sm().truncate();
                        row.cell(|ui| {
                            if dev.authorized {
                                ui.badge("已授权").success();
                            } else if dev.state.eq_ignore_ascii_case("unauthorized") {
                                ui.badge("待授权").warning();
                            } else {
                                ui.badge(dev.state.as_str()).danger();
                            }
                        });
                        row.text(dev.product.as_str()).text_sm().muted().truncate();
                        row.cell(|ui| {
                            ui.row().gap(4).children(|ui| {
                                if ui.button("选定").small().ghost().clicked() {
                                    select_dev = Some((dev.id.clone(), dev.is_wireless));
                                }
                                if !dev.is_wireless && ui.button("加入配置").small().ghost().clicked() {
                                    add_dev = Some(dev.id.clone());
                                }
                            });
                        });
                    });
                if let Some((id, is_wireless)) = select_dev {
                    self.selected_device_id = id.clone();
                    self.connection_mode = if is_wireless {
                        ConnectionMode::Wireless
                    } else {
                        ConnectionMode::Wired
                    };
                    self.new_forward_serial = id.clone();
                    self.new_reverse_serial = id.clone();
                    self.show_workflow_panel = true;
                    self.local_notice = format!("已选定设备 {id}，可在下方执行预检或转发。");
                }
                if let Some(id) = add_dev {
                    self.add_device_to_config_draft(&id);
                }
            }
        });

        // Collapsible ADB forward / reverse manager (non-elevated)
        let socket_title = format!(
            "ADB 端口转发 / 反向转发（forward {} · reverse {}）",
            parsed.forward_rules.len(),
            parsed.reverse_rules.len()
        );
        ui.collapsible(socket_title.as_str())
            .open(&mut self.show_socket_rules)
            .children(|ui| {
                ui.grid_cols(2).gap(10).children(|ui| {
                    // Forward rules
                    ui.card().p(10).gap(6).children(|ui| {
                        ui.row().w_fill().justify_between().items_center().children(|ui| {
                            ui.text("Forward（主机 → 设备）").font_semibold().text_sm();
                            if ui.button("刷新").small().outline().disabled(busy).clicked() {
                                emit_once(emitted, "adb-forwarder.forwards.list", json!({}));
                            }
                        });
                        if parsed.forward_rules.is_empty() {
                            ui.text("暂无 forward 规则").text_sm().muted();
                        } else {
                            let cols = [
                                TableColumn::new("设备").w(120),
                                TableColumn::new("本机").w(90),
                                TableColumn::new("设备端").w(90),
                                TableColumn::new("操作").w(56),
                            ];
                            let h = ((parsed.forward_rules.len() + 1) * 28 + 6).min(150) as f32;
                            ui.table(&cols, parsed.forward_rules.len())
                                .row_height(28)
                                .h(h)
                                .show(|row, i| {
                                    let r = &parsed.forward_rules[i];
                                    row.text(r.serial.as_str()).mono().text_sm().truncate();
                                    row.text(r.local.as_str()).mono().text_sm();
                                    row.text(r.remote.as_str()).mono().text_sm();
                                    row.cell(|ui| {
                                        if ui.button("移除").small().ghost().disabled(busy).clicked() {
                                            emit_once(
                                                emitted,
                                                "adb-forwarder.forward.remove",
                                                json!({ "serial": r.serial, "local": r.local }),
                                            );
                                        }
                                    });
                                });
                        }
                        ui.flow().w_fill().gap(6).children(|ui| {
                            ui.text_input(&mut self.new_forward_serial)
                                .placeholder("序列号（可选）")
                                .small()
                                .mono()
                                .w(110);
                            ui.text_input(&mut self.new_forward_local)
                                .placeholder("tcp:15556")
                                .small()
                                .mono()
                                .w(96);
                            ui.text_input(&mut self.new_forward_remote)
                                .placeholder("tcp:5555")
                                .small()
                                .mono()
                                .w(96);
                            if ui
                                .button("添加")
                                .small()
                                .icon(IconName::Plus)
                                .disabled(busy || self.new_forward_local.trim().is_empty() || self.new_forward_remote.trim().is_empty())
                                .clicked()
                            {
                                emit_once(
                                    emitted,
                                    "adb-forwarder.forward.add",
                                    json!({
                                        "serial": self.new_forward_serial.trim(),
                                        "local": self.new_forward_local.trim(),
                                        "remote": self.new_forward_remote.trim(),
                                    }),
                                );
                            }
                        });
                    });

                    // Reverse rules
                    ui.card().p(10).gap(6).children(|ui| {
                        ui.row().w_fill().justify_between().items_center().children(|ui| {
                            ui.text("Reverse（设备 → 主机）").font_semibold().text_sm();
                            if ui.button("刷新").small().outline().disabled(busy).clicked() {
                                emit_once(emitted, "adb-forwarder.reverses.list", json!({}));
                            }
                        });
                        if parsed.reverse_rules.is_empty() {
                            ui.text("暂无 reverse 规则").text_sm().muted();
                        } else {
                            let cols = [
                                TableColumn::new("设备").w(120),
                                TableColumn::new("设备端").w(90),
                                TableColumn::new("本机").w(90),
                                TableColumn::new("操作").w(56),
                            ];
                            let h = ((parsed.reverse_rules.len() + 1) * 28 + 6).min(150) as f32;
                            ui.table(&cols, parsed.reverse_rules.len())
                                .row_height(28)
                                .h(h)
                                .show(|row, i| {
                                    let r = &parsed.reverse_rules[i];
                                    row.text(r.serial.as_str()).mono().text_sm().truncate();
                                    row.text(r.local.as_str()).mono().text_sm();
                                    row.text(r.remote.as_str()).mono().text_sm();
                                    row.cell(|ui| {
                                        if ui.button("移除").small().ghost().disabled(busy).clicked() {
                                            emit_once(
                                                emitted,
                                                "adb-forwarder.reverse.remove",
                                                json!({ "serial": r.serial, "remote": r.local }),
                                            );
                                        }
                                    });
                                });
                        }
                        ui.flow().w_fill().gap(6).children(|ui| {
                            ui.text_input(&mut self.new_reverse_serial)
                                .placeholder("序列号（可选）")
                                .small()
                                .mono()
                                .w(110);
                            ui.text_input(&mut self.new_reverse_remote)
                                .placeholder("tcp:8080")
                                .small()
                                .mono()
                                .w(96);
                            ui.text_input(&mut self.new_reverse_local)
                                .placeholder("tcp:8080")
                                .small()
                                .mono()
                                .w(96);
                            if ui
                                .button("添加")
                                .small()
                                .icon(IconName::Plus)
                                .disabled(busy || self.new_reverse_remote.trim().is_empty() || self.new_reverse_local.trim().is_empty())
                                .clicked()
                            {
                                emit_once(
                                    emitted,
                                    "adb-forwarder.reverse.add",
                                    json!({
                                        "serial": self.new_reverse_serial.trim(),
                                        "remote": self.new_reverse_remote.trim(),
                                        "local": self.new_reverse_local.trim(),
                                    }),
                                );
                            }
                        });
                    });
                });
            });

        // Collapsible bounded forwarding workflow
        let mut show_workflow_panel=self.show_workflow_panel;
        ui.collapsible("共享转发工作流（预检 / 启动 / 清理）")
            .open(&mut show_workflow_panel)
            .children(|ui| {
                ui.card().p(12).gap(8).children(|ui| {
                    ui.flow().w_fill().gap(10).children(|ui| {
                        ui.segmented(&mut self.connection_mode)
                            .small()
                            .children(|group| {
                                group.item(ConnectionMode::Wired, "USB 有线");
                                group.item(ConnectionMode::Wireless, "Wi-Fi 无线");
                            });
                        let options: Vec<(String, String)> = parsed
                            .detected_devices
                            .iter()
                            .filter(|d| d.is_wireless == (self.connection_mode == ConnectionMode::Wireless))
                            .map(|d| {
                                let label = format!(
                                    "{} ({})",
                                    d.id,
                                    if d.authorized { "可用" } else { d.state.as_str() }
                                );
                                (d.id.clone(), label)
                            })
                            .collect();
                        if !options.is_empty() {
                            if !options.iter().any(|(id, _)| id == &self.selected_device_id) {
                                self.selected_device_id = options[0].0.clone();
                            }
                            ui.select(&mut self.selected_device_id, &options)
                                .small()
                                .w(240);
                        } else {
                            ui.text_input(&mut self.selected_device_id)
                                .placeholder("输入 ADB 设备序列号或 host:port")
                                .small()
                                .mono()
                                .w(240);
                        }
                    });

                    ui.flow().w_fill().gap(12).children(|ui| {
                        ui.row().gap(6).children(|ui| {
                            ui.text("本机直连端口").text_sm().muted();
                            ui.number_input(&mut self.local_forward_port, 1..=65_535_u16)
                                .small()
                                .no_steppers()
                                .w(82);
                        });
                        ui.row().gap(6).children(|ui| {
                            ui.text("共享端口").text_sm().muted();
                            ui.number_input(&mut self.shared_port, 1..=65_535_u16)
                                .small()
                                .no_steppers()
                                .w(82);
                        });
                        ui.row().gap(6).children(|ui| {
                            ui.text("设备端口").text_sm().muted();
                            ui.number_input(&mut self.device_port, 1..=65_535_u16)
                                .small()
                                .no_steppers()
                                .w(82);
                        });
                        ui.checkbox(&mut self.include_ssh, "同时建立 SSH 反向隧道");
                    });

                    if self.include_ssh {
                        ui.flow().w_fill().gap(10).children(|ui| {
                            ui.row().gap(6).children(|ui| {
                                ui.text("远端主机").text_sm().muted();
                                ui.text_input(&mut self.remote_host)
                                    .placeholder("r743")
                                    .small()
                                    .mono()
                                    .w(120);
                            });
                            ui.row().gap(6).children(|ui| {
                                ui.text("远端 ADB 路径").text_sm().muted();
                                ui.text_input(&mut self.remote_adb_path)
                                    .placeholder("/android/aosp/out/soong/host/linux-x86/bin/adb")
                                    .small()
                                    .mono()
                                    .w(300);
                            });
                        });
                    }

                    let req_json = self.build_workflow_request_json();
                    let has_serial = !self.selected_device_id.trim().is_empty();
                    ui.flow().w_fill().gap(6).children(|ui| {
                        if ui
                            .button("预检")
                            .small()
                            .outline()
                            .disabled(busy || !has_serial)
                            .clicked()
                        {
                            emit_once(
                                emitted,
                                "adb-forwarder.workflow.preflight",
                                json!({ "request": req_json.clone() }),
                            );
                        }
                        if ui
                            .button("开始共享")
                            .small()
                            .primary()
                            .disabled(busy || !has_serial)
                            .clicked()
                        {
                            emit_once(
                                emitted,
                                "adb-forwarder.workflow.start",
                                json!({ "request": req_json.clone() }),
                            );
                        }
                        if parsed.workflow_can_retry
                            && ui
                                .button(if parsed.workflow_approval_required {
                                    "批准并重试"
                                } else {
                                    "继续重试"
                                })
                                .small()
                                .disabled(busy || !has_serial)
                                .clicked()
                        {
                            emit_once(
                                emitted,
                                "adb-forwarder.workflow.start",
                                json!({
                                    "request": req_json.clone(),
                                    "retry": true,
                                    "cleanupState": parsed.workflow_cleanup.clone(),
                                }),
                            );
                        }
                        if (busy || parsed.workflow_active)
                            && ui.button("取消").small().danger().clicked()
                        {
                            emit_once(emitted, "adb-forwarder.workflow.cancel", json!({}));
                        }
                        if parsed.workflow_has_cleanup
                            && ui
                                .button("清理资源")
                                .small()
                                .outline()
                                .disabled(busy || !has_serial)
                                .clicked()
                        {
                            emit_once(
                                emitted,
                                "adb-forwarder.workflow.cleanup",
                                json!({
                                    "request": req_json,
                                    "cleanupState": parsed.workflow_cleanup.clone(),
                                }),
                            );
                        }
                    });

                    if !parsed.preflight_checks.is_empty() {
                        ui.separator();
                        ui.text(parsed.preflight_summary.as_str()).text_sm().font_medium();
                        for check in &parsed.preflight_checks {
                            ui.row().w_fill().gap(8).items_center().children(|ui| {
                                let (badge_txt, tone) = match check.state.as_str() {
                                    "passed" => ("通过", Tone::Success),
                                    "warning" => ("提示", Tone::Warning),
                                    "failed" => ("阻塞", Tone::Danger),
                                    _ => ("跳过", Tone::Neutral),
                                };
                                ui.badge(badge_txt).tone(tone);
                                ui.text(check.title.as_str()).text_sm().font_medium();
                                ui.text(check.detail.as_str()).text_sm().muted().truncate();
                            });
                        }
                    }

                    if !parsed.workflow_steps.is_empty() {
                        ui.separator();
                        if !parsed.workflow_message.is_empty() {
                            ui.text(parsed.workflow_message.as_str()).text_sm().font_medium();
                        }
                        let cols = [
                            TableColumn::new("步骤").w(160),
                            TableColumn::new("状态").w(82),
                            TableColumn::new("详情").w_fill(),
                        ];
                        let h = ((parsed.workflow_steps.len() + 1) * 24 + 6).min(240) as f32;
                        ui.table(&cols, parsed.workflow_steps.len())
                            .row_height(24)
                            .h(h)
                            .show(|row, i| {
                                let step = &parsed.workflow_steps[i];
                                row.text(step.title.as_str()).text_sm();
                                row.cell(|ui| {
                                    let (label, tone) = workflow_step_badge(&step.state);
                                    ui.badge(label).tone(tone);
                                });
                                row.text(step.detail.as_str()).text_sm().muted().truncate();
                            });
                    }
                });
            });
        self.show_workflow_panel=show_workflow_panel;
    }

    // =========================================================================
    // Route: settings
    // =========================================================================
    fn render_settings(
        &mut self,
        ui: &mut Ui<'_>,
        parsed: &ParsedSnapshot,
        busy: bool,
        emitted: &mut Option<(String, Value)>,
    ) {
        let theme = ui.theme();
        ui.flow().w_fill().gap(8).children(|ui| {
            if self.config_dirty || self.mappings_dirty {
                ui.badge("有未保存修改").warning();
            } else {
                ui.badge("配置已同步").success();
            }
            if let Some(rev) = self.synced_revision {
                ui.text(format!("设置版本 r{rev}")).text_sm().muted();
            }
            ui.spacer();
            if ui
                .button("重新读取")
                .icon(IconName::Refresh)
                .small()
                .outline()
                .disabled(busy)
                .clicked()
            {
                self.config_dirty = false;
                self.mappings_dirty = false;
                emit_once(emitted, "getSettings", json!({}));
            }
            if ui
                .button("保存环境与设备")
                .icon(IconName::Check)
                .small()
                .primary()
                .disabled(busy || self.adb_path.trim().is_empty())
                .clicked()
            {
                let config_json = self.build_config_json();
                let mut args = json!({
                    "adbPath": self.adb_path.trim(),
                    "config": config_json,
                });
                if let Some(rev) = self.synced_revision {
                    args["expectedRevision"] = json!(rev);
                }
                self.local_notice.clear();
                emit_once(emitted, "adb-forwarder.config.save", args);
            }
        });

        // Environment card
        ui.card().p(12).gap(8).children(|ui| {
            ui.text("运行环境").font_semibold();
            ui.grid_cols(2).gap(12).children(|ui| {
                ui.field("ADB 可执行文件")
                    .description("可填写 PATH 命令名（adb），或完整路径。")
                    .children(|ui| {
                        if ui
                            .text_input(&mut self.adb_path)
                            .placeholder("adb")
                            .mono()
                            .small()
                            .changed()
                        {
                            self.config_dirty = true;
                        }
                    });
                ui.field("设备配置文件（devices.ini）")
                    .description("保存时自动校验并以 UTF-8 原子更新。")
                    .children(|ui| {
                        let path_text = if parsed.config_path.is_empty() {
                            "未加载".to_string()
                        } else {
                            parsed.config_path.clone()
                        };
                        ui.text(path_text).mono().text_sm().selectable();
                    });
            });
            ui.field("WakeupPad 设备 ID（可选）")
                .description("在线时每 30 秒发送一次唤醒按键。")
                .children(|ui| {
                    if ui
                        .text_input(&mut self.wakeup_pad_device_id)
                        .placeholder("留空表示禁用")
                        .mono()
                        .small()
                        .w(320)
                        .changed()
                    {
                        self.config_dirty = true;
                    }
                });
        });

        // Wired forwarding config editor
        ui.card().p(12).gap(8).children(|ui| {
            ui.row().w_fill().justify_between().items_center().children(|ui| {
                ui.column().gap(2).children(|ui| {
                    ui.text("有线设备转发（devices.ini）").font_semibold();
                    ui.text(format!(
                        "共享端口范围 1–{MAX_FORWARD_PORT}，内部 ADB 端口自动为共享端口 + {INTERNAL_PORT_OFFSET}。"
                    ))
                    .text_sm()
                    .muted();
                });
                if ui.button("添加有线设备").small().icon(IconName::Plus).clicked() {
                    self.forward_editors.push(ForwardConfigEditor::default());
                    self.config_dirty = true;
                }
            });

            let mut remove_idx = None;
            if self.forward_editors.is_empty() {
                ui.text("还没有配置有线设备。").text_sm().muted();
            } else {
                for (i, editor) in self.forward_editors.iter_mut().enumerate() {
                    ui.key(i, |ui| {
                        ui.row().w_fill().gap(8).items_center().children(|ui| {
                            if ui
                                .text_input(&mut editor.device_id)
                                .placeholder("USB ADB 序列号")
                                .mono()
                                .small()
                                .w_fill()
                                .changed()
                            {
                                self.config_dirty = true;
                            }
                            if ui
                                .text_input(&mut editor.port)
                                .placeholder("15555")
                                .mono()
                                .small()
                                .w(100)
                                .changed()
                            {
                                self.config_dirty = true;
                            }
                            let port_ok = editor
                                .port
                                .trim()
                                .parse::<u16>()
                                .is_ok_and(|p| p >= 1 && p <= MAX_FORWARD_PORT);
                            if !editor.port.trim().is_empty() && !port_ok {
                                ui.text("端口无效").text_sm().text_color(theme.danger);
                            }
                            if ui
                                .button("移除")
                                .icon(IconName::Trash)
                                .small()
                                .ghost()
                                .clicked()
                            {
                                remove_idx = Some(i);
                            }
                        });
                    });
                }
            }
            if let Some(idx) = remove_idx {
                self.forward_editors.remove(idx);
                self.config_dirty = true;
            }
        });

        // Wi-Fi device config editor
        ui.card().p(12).gap(8).children(|ui| {
            ui.row().w_fill().justify_between().items_center().children(|ui| {
                ui.column().gap(2).children(|ui| {
                    ui.text("Wi-Fi ADB 设备（自动探测与 USB 恢复）").font_semibold();
                    ui.text("失联时将通过配对 USB 设备执行 adb tcpip 恢复网络 ADB。")
                        .text_sm()
                        .muted();
                });
                if ui.button("添加无线设备").small().icon(IconName::Plus).clicked() {
                    let n = self.wifi_editors.len() + 1;
                    self.wifi_editors.push(WifiConfigEditor {
                        name: format!("设备 {n}"),
                        enabled: true,
                        usb_serial: String::new(),
                        host: String::new(),
                        port: "5555".to_string(),
                        interval_seconds: "60".to_string(),
                    });
                    self.config_dirty = true;
                }
            });

            let mut remove_idx = None;
            if self.wifi_editors.is_empty() {
                ui.text("还没有配置 Wi-Fi ADB 设备。").text_sm().muted();
            } else {
                for (i, editor) in self.wifi_editors.iter_mut().enumerate() {
                    ui.key(i, |ui| {
                        ui.column()
                            .w_fill()
                            .p(8)
                            .gap(6)
                            .bg_muted()
                            .rounded_md()
                            .children(|ui| {
                                ui.row().w_fill().gap(8).items_center().children(|ui| {
                                    if ui.switch(&mut editor.enabled, "启用").changed() {
                                        self.config_dirty = true;
                                    }
                                    if ui
                                        .text_input(&mut editor.name)
                                        .placeholder("设备名称")
                                        .small()
                                        .w_fill()
                                        .changed()
                                    {
                                        self.config_dirty = true;
                                    }
                                    if ui
                                        .button("移除")
                                        .icon(IconName::Trash)
                                        .small()
                                        .ghost()
                                        .clicked()
                                    {
                                        remove_idx = Some(i);
                                    }
                                });
                                ui.flow().w_fill().gap(8).children(|ui| {
                                    if ui
                                        .text_input(&mut editor.usb_serial)
                                        .placeholder("恢复用 USB 序列号")
                                        .mono()
                                        .small()
                                        .w(170)
                                        .changed()
                                    {
                                        self.config_dirty = true;
                                    }
                                    if ui
                                        .text_input(&mut editor.host)
                                        .placeholder("主机或 IP")
                                        .mono()
                                        .small()
                                        .w(150)
                                        .changed()
                                    {
                                        self.config_dirty = true;
                                    }
                                    if ui
                                        .text_input(&mut editor.port)
                                        .placeholder("5555")
                                        .mono()
                                        .small()
                                        .w(78)
                                        .changed()
                                    {
                                        self.config_dirty = true;
                                    }
                                    if ui
                                        .text_input(&mut editor.interval_seconds)
                                        .placeholder("间隔秒 (5-86400)")
                                        .mono()
                                        .small()
                                        .w(110)
                                        .changed()
                                    {
                                        self.config_dirty = true;
                                    }
                                });
                            });
                    });
                }
            }
            if let Some(idx) = remove_idx {
                self.wifi_editors.remove(idx);
                self.config_dirty = true;
            }
        });

        // PortProxy mappings (Broker-request only!)
        ui.card().p(12).gap(8).children(|ui| {
            ui.row().w_fill().justify_between().items_center().children(|ui| {
                ui.column().gap(2).children(|ui| {
                    ui.text("PortProxy 共享映射（仅通过 NetworkBroker）").font_semibold();
                    ui.text("应用或还原仅生成 5 分钟有效的一次性审批请求，不会直接执行提权命令。")
                        .text_sm()
                        .muted();
                });
                ui.row().gap(6).children(|ui| {
                    if ui
                        .button("导入当前规则")
                        .small()
                        .outline()
                        .disabled(parsed.portproxy_rules.is_empty())
                        .clicked()
                    {
                        self.import_current_rules(&parsed.portproxy_rules);
                    }
                    if ui.button("添加映射").small().icon(IconName::Plus).clicked() {
                        let idx = self.mapping_editors.len() + 1;
                        self.mapping_editors.push(MappingEditor {
                            id: format!("mapping-{idx}"),
                            name: format!("映射 {idx}"),
                            enabled: true,
                            listen_address: "0.0.0.0".to_string(),
                            shared_port: "15555".to_string(),
                            connect_address: "127.0.0.1".to_string(),
                            connect_port: (15_555 + INTERNAL_PORT_OFFSET).to_string(),
                        });
                        self.mappings_dirty = true;
                    }
                });
            });

            let mut remove_idx = None;
            if self.mapping_editors.is_empty() {
                ui.text("暂无受管 PortProxy 映射。").text_sm().muted();
            } else {
                for (i, editor) in self.mapping_editors.iter_mut().enumerate() {
                    ui.key(i, |ui| {
                        ui.row().w_fill().gap(8).items_center().children(|ui| {
                            if ui.checkbox(&mut editor.enabled, "启用").changed() {
                                self.mappings_dirty = true;
                            }
                            if ui
                                .text_input(&mut editor.name)
                                .placeholder("映射名称")
                                .small()
                                .w_fill()
                                .changed()
                            {
                                self.mappings_dirty = true;
                            }
                            if ui
                                .text_input(&mut editor.shared_port)
                                .placeholder("共享端口")
                                .mono()
                                .small()
                                .w(100)
                                .changed()
                            {
                                self.mappings_dirty = true;
                            }
                            if let Ok(port) = editor.shared_port.trim().parse::<u16>() {
                                let custom_connect = !editor.connect_port.trim().is_empty();
                                if custom_connect {
                                    ui.text(format!(
                                        "{}:{port} → {}:{}",
                                        editor.listen_address,
                                        editor.connect_address,
                                        editor.connect_port.trim()
                                    ))
                                    .mono()
                                    .text_sm()
                                    .muted();
                                } else if port >= 1 && port <= MAX_FORWARD_PORT {
                                    ui.text(format!("→ 127.0.0.1:{}", port + INTERNAL_PORT_OFFSET))
                                        .mono()
                                        .text_sm()
                                        .muted();
                                } else {
                                    ui.text("超出 1–50535").text_sm().text_color(theme.danger);
                                }
                            }
                            if ui
                                .button("移除")
                                .icon(IconName::Trash)
                                .small()
                                .ghost()
                                .clicked()
                            {
                                remove_idx = Some(i);
                            }
                        });
                    });
                }
            }
            if let Some(idx) = remove_idx {
                self.mapping_editors.remove(idx);
                self.mappings_dirty = true;
            }

            if self.mapping_editors.iter().filter(|m| m.enabled).count() > 4 {
                ui.alert("单次 mpt-broker 审批请求最多支持 4 条唯一规则；请分批启用或申请。")
                    .warning();
            }

            ui.text_input(&mut self.broker_reason)
                .placeholder("审批原因（可选，用于 NetworkBroker 审计记录）")
                .small();

            let mappings_json = self.build_mappings_json();
            ui.flow().w_fill().gap(6).children(|ui| {
                if ui
                    .button("保存映射")
                    .small()
                    .outline()
                    .disabled(busy)
                    .clicked()
                {
                    let mut args = json!({
                        "patch": { "mappings": mappings_json.clone() },
                    });
                    if let Some(rev) = self.synced_revision {
                        args["expectedRevision"] = json!(rev);
                    }
                    emit_once(emitted, "updateSettings", args);
                }
                if ui
                    .button("预览变更")
                    .small()
                    .outline()
                    .disabled(busy)
                    .clicked()
                {
                    emit_once(
                        emitted,
                        "adb-forwarder.portproxy.plan",
                        json!({ "mappings": mappings_json.clone() }),
                    );
                }
                if ui
                    .button("申请应用（需 Broker）")
                    .small()
                    .primary()
                    .disabled(busy)
                    .clicked()
                {
                    emit_once(
                        emitted,
                        "adb-forwarder.portproxy.apply",
                        json!({
                            "mappings": mappings_json.clone(),
                            "reason": self.broker_reason.trim(),
                        }),
                    );
                }
                if ui
                    .button("申请还原（需 Broker）")
                    .small()
                    .danger()
                    .disabled(busy)
                    .clicked()
                {
                    emit_once(
                        emitted,
                        "adb-forwarder.portproxy.revert",
                        json!({
                            "mappings": mappings_json,
                            "reason": self.broker_reason.trim(),
                        }),
                    );
                }
            });

            if let Some(plan) = &parsed.plan {
                ui.separator();
                let summary = format!(
                    "计划变更：新增 {} 条 · 移除 {} 条 · 回滚步骤 {} 条",
                    plan.to_apply_count, plan.to_remove_count, plan.rollback_count
                );
                ui.text(summary).text_sm().font_medium();
                for warning in &plan.warnings {
                    ui.text(format!("• {warning}")).text_sm().muted();
                }
            }
        });
    }

    // =========================================================================
    // Route: diagnostics
    // =========================================================================
    fn render_diagnostics(
        &mut self,
        ui: &mut Ui<'_>,
        parsed: &ParsedSnapshot,
        busy: bool,
        emitted: &mut Option<(String, Value)>,
    ) {
        ui.flow().w_fill().gap(6).children(|ui| {
            if ui
                .button("运行诊断")
                .icon(IconName::Search)
                .small()
                .primary()
                .disabled(busy)
                .clicked()
            {
                emit_once(emitted, "adb-forwarder.diagnostics.summary", json!({}));
            }
            if ui
                .button("读取 PortProxy")
                .small()
                .outline()
                .disabled(busy)
                .clicked()
            {
                emit_once(emitted, "adb-forwarder.portproxy.list", json!({}));
            }
            if ui
                .button("刷新审批单")
                .small()
                .outline()
                .disabled(busy)
                .clicked()
            {
                emit_once(emitted, "adb-forwarder.broker.requests.list", json!({}));
            }
            if ui
                .button("刷新事件")
                .small()
                .outline()
                .disabled(busy)
                .clicked()
            {
                emit_once(emitted, "adb-forwarder.events.poll", json!({ "sinceSeq": 0 }));
            }
            if ui
                .button("刷新日志")
                .icon(IconName::Refresh)
                .small()
                .outline()
                .disabled(busy)
                .clicked()
            {
                emit_once(emitted, "adb-forwarder.logs.tail", json!({ "limit": 200 }));
            }
        });

        // Overview diagnostics description list
        ui.card().p(12).gap(8).children(|ui| {
            ui.text("运行诊断概览").font_semibold();
            ui.description_list().children(|list| {
                list.item("服务健康").children(|ui| {
                    let (label, tone) = health_badge(&parsed.health);
                    ui.badge(label).tone(tone);
                });
                if !parsed.platform.is_empty() {
                    list.item("运行平台").text(parsed.platform.as_str());
                }
                list.item("ADB 版本").children(|ui| {
                    let v = if parsed.adb_version.is_empty() {
                        "未采集"
                    } else {
                        parsed.adb_version.as_str()
                    };
                    ui.text(v).mono().text_sm().selectable();
                });
                list.item("PortProxy").text(if parsed.portproxy_available {
                    format!("可用（{} 条规则）", parsed.portproxy_rules.len())
                } else if !parsed.portproxy_message.is_empty() {
                    parsed.portproxy_message.clone()
                } else {
                    "未采集或当前平台不支持".to_string()
                });
                list.item("配置路径").children(|ui| {
                    let p = if parsed.config_path.is_empty() {
                        "未加载"
                    } else {
                        parsed.config_path.as_str()
                    };
                    ui.text(p).mono().text_sm().selectable();
                });
                list.item("Broker 状态").children(|ui| match parsed.broker_available {
                    Some(true) => {
                        ui.badge("已安装").success();
                        if !parsed.broker_executable_name.is_empty() {
                            ui.text(parsed.broker_executable_name.as_str())
                                .mono()
                                .text_sm()
                                .muted();
                        }
                    }
                    Some(false) => {
                        ui.badge("不可用").warning();
                        if !parsed.broker_message.is_empty() {
                            ui.text(parsed.broker_message.as_str())
                                .text_sm()
                                .muted()
                                .truncate();
                        }
                    }
                    None => {
                        ui.text("未检测").text_sm().muted();
                    }
                });
                list.item("刷新统计").text(format!(
                    "累计 {} 次 · 最近耗时 {} ms",
                    parsed.refresh_count, parsed.last_refresh_duration_ms
                ));
                if !parsed.last_error.is_empty() {
                    list.item("最近错误").children(|ui| {
                        ui.text(parsed.last_error.as_str()).text_sm().muted().selectable();
                    });
                }
                list.item("日志存储").children(|ui| {
                    let summary = format!(
                        "{} B · {} 个轮转备份 · 轮转 {} 次",
                        parsed.log_bytes, parsed.rotated_log_count, parsed.log_rotation_count
                    );
                    ui.text(summary).mono().text_sm();
                    if !parsed.last_log_error.is_empty() {
                        ui.badge("写入异常").danger();
                        ui.text(parsed.last_log_error.as_str()).text_sm().muted();
                    }
                });
            });
        });

        // Current PortProxy rules table
        ui.card().p(12).gap(8).children(|ui| {
            ui.row().w_fill().justify_between().items_center().children(|ui| {
                ui.text("当前 PortProxy 规则（只读）").font_semibold();
                ui.badge(format!("{} 条", parsed.portproxy_rules.len()));
            });
            if parsed.portproxy_rules.is_empty() {
                ui.text("当前无 v4tov4 PortProxy 规则，或当前平台为 macOS。")
                    .text_sm()
                    .muted();
            } else {
                let cols = [
                    TableColumn::new("监听地址").w(130),
                    TableColumn::new("监听端口").w(86).align(Align::End),
                    TableColumn::new("目标地址").w(130),
                    TableColumn::new("目标端口").w(86).align(Align::End),
                ];
                let h = ((parsed.portproxy_rules.len() + 1) * 26 + 6).min(180) as f32;
                ui.table(&cols, parsed.portproxy_rules.len())
                    .row_height(26)
                    .h(h)
                    .show(|row, i| {
                        let r = &parsed.portproxy_rules[i];
                        row.text(r.listen_address.as_str()).mono().text_sm();
                        row.text(r.listen_port).mono().text_sm();
                        row.text(r.connect_address.as_str()).mono().text_sm();
                        row.text(r.connect_port).mono().text_sm();
                    });
            }
        });

        // Pending NetworkBroker approval requests
        ui.card().p(12).gap(8).children(|ui| {
            ui.row().w_fill().justify_between().items_center().children(|ui| {
                ui.text("待审批 NetworkBroker 请求").font_semibold();
                ui.checkbox(&mut self.show_all_broker_requests, "包含已过期");
            });
            let visible: Vec<&BrokerReqRow> = parsed
                .broker_requests
                .iter()
                .filter(|r| self.show_all_broker_requests || !r.expired)
                .collect();
            if visible.is_empty() {
                ui.text("暂无待审批请求。").text_sm().muted();
            } else {
                let cols = [
                    TableColumn::new("令牌").w(90),
                    TableColumn::new("动作").w(76),
                    TableColumn::new("范围").w_fill(),
                    TableColumn::new("过期时间").w(135),
                    TableColumn::new("状态").w(86),
                    TableColumn::new("操作").w(128),
                ];
                let h = ((visible.len() + 1) * 28 + 6).min(180) as f32;
                ui.table(&cols, visible.len())
                    .row_height(28)
                    .h(h)
                    .show(|row, i| {
                        let req = visible[i];
                        let short = req.token.get(..8).unwrap_or(req.token.as_str());
                        row.text(short).mono().text_sm();
                        row.text(req.action.as_str()).text_sm();
                        row.text(req.scope.as_str()).mono().text_sm().truncate();
                        row.text(compact_timestamp(&req.expires_at)).mono().text_sm().muted();
                        row.cell(|ui| {
                            if req.expired {
                                ui.badge("已过期").danger();
                            } else if !req.valid_for_broker {
                                ui.badge("格式无效").danger();
                            } else {
                                ui.badge("待审批").warning();
                            }
                        });
                        row.cell(|ui| {
                            ui.row().gap(4).children(|ui| {
                                if !req.expired
                                    && req.valid_for_broker
                                    && ui.button("批准").small().ghost().disabled(busy).clicked()
                                {
                                    let mut args = json!({ "token": req.token });
                                    if !req.digest.is_empty() {
                                        args["expectedDigest"] = json!(req.digest);
                                    }
                                    emit_once(
                                        emitted,
                                        "adb-forwarder.broker.requests.approve",
                                        args,
                                    );
                                }
                                if ui.button("撤销").small().ghost().disabled(busy).clicked() {
                                    emit_once(
                                        emitted,
                                        "adb-forwarder.broker.requests.cancel",
                                        json!({ "token": req.token }),
                                    );
                                }
                            });
                        });
                    });
            }
        });

        // USB / device transition events
        ui.card().p(12).gap(8).children(|ui| {
            ui.row().w_fill().justify_between().items_center().children(|ui| {
                ui.text("USB 与设备事件").font_semibold();
                ui.badge(format!("{} 条", parsed.events.len()));
            });
            if parsed.events.is_empty() {
                ui.text("暂无事件记录。").text_sm().muted();
            } else {
                let cols = [
                    TableColumn::new("序号").w(54).align(Align::End),
                    TableColumn::new("时间").w(125),
                    TableColumn::new("类型").w(130),
                    TableColumn::new("摘要").w_fill(),
                ];
                let h = ((parsed.events.len() + 1) * 24 + 6).min(180) as f32;
                ui.table(&cols, parsed.events.len())
                    .row_height(24)
                    .h(h)
                    .show(|row, i| {
                        let ev = &parsed.events[i];
                        row.text(ev.seq).mono().text_sm();
                        row.text(compact_timestamp(&ev.timestamp)).mono().text_sm().muted();
                        row.text(ev.event_type.as_str()).mono().text_sm();
                        row.text(ev.message.as_str()).text_sm().truncate();
                    });
            }
        });

        // Logs viewer
        ui.card().p(12).gap(8).children(|ui| {
            ui.row().w_fill().justify_between().items_center().children(|ui| {
                ui.text("运行日志（已脱敏）").font_semibold();
                ui.text_input(&mut self.log_filter)
                    .placeholder("按关键字过滤…")
                    .clearable()
                    .small()
                    .w(200);
            });
            let needle = self.log_filter.trim().to_ascii_lowercase();
            let filtered: Vec<&str> = parsed
                .logs
                .iter()
                .map(String::as_str)
                .filter(|line| needle.is_empty() || line.to_ascii_lowercase().contains(&needle))
                .collect();
            if filtered.is_empty() {
                ui.text("暂无匹配的日志记录。").text_sm().muted();
            } else {
                ui.scroll()
                    .w_fill()
                    .h(180)
                    .p(8)
                    .bg_muted()
                    .rounded_md()
                    .gap(3)
                    .children(|ui| {
                        for line in filtered {
                            ui.text(line).mono().text_sm().selectable();
                        }
                    });
            }
        });
    }

    fn add_device_to_config_draft(&mut self, device_id: &str) {
        if self
            .forward_editors
            .iter()
            .any(|e| e.device_id.trim() == device_id)
        {
            self.local_notice = format!("设备 {device_id} 已在有线配置草稿中，请在“设置”页保存。");
            return;
        }
        let used: HashSet<u16> = self
            .forward_editors
            .iter()
            .filter_map(|e| e.port.trim().parse::<u16>().ok())
            .collect();
        let mut port = self.shared_port.clamp(1, MAX_FORWARD_PORT);
        let start = port;
        while used.contains(&port) {
            port = if port == MAX_FORWARD_PORT { 1 } else { port + 1 };
            if port == start {
                self.local_notice = "没有可用的共享端口，请先在“设置”页移除旧条目。".to_string();
                return;
            }
        }
        self.forward_editors.push(ForwardConfigEditor {
            device_id: device_id.to_string(),
            port: port.to_string(),
        });
        self.config_dirty = true;
        self.local_notice = format!(
            "已将 {device_id}（共享端口 {port}）填入配置草稿，请切换到“设置”页确认并保存。"
        );
    }

    fn import_current_rules(&mut self, rules: &[PortProxyRow]) {
        let mut added = 0usize;
        for rule in rules {
            let port_str = rule.listen_port.to_string();
            let listen_addr = if rule.listen_address.is_empty() {
                "0.0.0.0".to_string()
            } else {
                rule.listen_address.clone()
            };
            if self.mapping_editors.iter().any(|m| {
                m.listen_address.eq_ignore_ascii_case(&listen_addr)
                    && m.shared_port.trim() == port_str
            }) {
                continue;
            }
            self.mapping_editors.push(MappingEditor {
                id: format!("imported-{listen_addr}-{}", rule.listen_port),
                name: format!("端口 {}", rule.listen_port),
                enabled: true,
                listen_address: listen_addr,
                shared_port: port_str,
                connect_address: if rule.connect_address.is_empty() {
                    "127.0.0.1".to_string()
                } else {
                    rule.connect_address.clone()
                },
                connect_port: if rule.connect_port > 0 {
                    rule.connect_port.to_string()
                } else {
                    String::new()
                },
            });
            added += 1;
        }
        if added > 0 {
            self.mappings_dirty = true;
            self.local_notice = format!("已导入 {added} 条规则到映射草稿，保存后纳入管理。");
        }
    }

    fn build_workflow_request_json(&self) -> Value {
        json!({
            "deviceSerial": self.selected_device_id.trim(),
            "localForwardPort": self.local_forward_port,
            "sharedPort": self.shared_port,
            "devicePort": self.device_port,
            "includeSsh": self.include_ssh,
            "remoteHost": self.remote_host.trim(),
            "remoteAdbPath": self.remote_adb_path.trim(),
            "connectionMode": match self.connection_mode {
                ConnectionMode::Wired => "wired",
                ConnectionMode::Wireless => "wireless",
            },
        })
    }

    fn build_config_json(&self) -> Value {
        let forward_devices: Vec<Value> = self
            .forward_editors
            .iter()
            .map(|e| {
                json!({
                    "deviceId": e.device_id.trim(),
                    "port": e.port.trim().parse::<u16>().unwrap_or(0),
                })
            })
            .collect();
        let wifi_devices: Vec<Value> = self
            .wifi_editors
            .iter()
            .map(|e| {
                json!({
                    "name": e.name.trim(),
                    "enabled": e.enabled,
                    "usbSerial": e.usb_serial.trim(),
                    "host": e.host.trim(),
                    "port": e.port.trim().parse::<u16>().unwrap_or(0),
                    "intervalSeconds": e.interval_seconds.trim().parse::<u32>().unwrap_or(60),
                })
            })
            .collect();
        json!({
            "forwardDevices": forward_devices,
            "wakeupPadDeviceId": self.wakeup_pad_device_id.trim(),
            "wifiDevices": wifi_devices,
        })
    }

    fn build_mappings_json(&self) -> Value {
        let items: Vec<Value> = self
            .mapping_editors
            .iter()
            .map(|e| {
                let port = e.shared_port.trim().parse::<u16>().unwrap_or(0);
                let listen_address = if e.listen_address.trim().is_empty() {
                    "0.0.0.0"
                } else {
                    e.listen_address.trim()
                };
                let connect_address = if e.connect_address.trim().is_empty() {
                    "127.0.0.1"
                } else {
                    e.connect_address.trim()
                };
                let connect_port = e
                    .connect_port
                    .trim()
                    .parse::<u16>()
                    .ok()
                    .filter(|&p| p >= 1)
                    .unwrap_or_else(|| {
                        if port >= 1 && port <= MAX_FORWARD_PORT {
                            port + INTERNAL_PORT_OFFSET
                        } else {
                            0
                        }
                    });
                json!({
                    "id": e.id.trim(),
                    "name": if e.name.trim().is_empty() {
                        format!("共享端口 {port}")
                    } else {
                        e.name.trim().to_string()
                    },
                    "enabled": e.enabled,
                    "listenAddress": listen_address,
                    "listenPort": port,
                    "connectAddress": connect_address,
                    "connectPort": connect_port,
                })
            })
            .collect();
        Value::Array(items)
    }
}

// =============================================================================
// Snapshot Parsing (strictly safe, never panics on `{}` or partial payloads)
// =============================================================================

#[derive(Default)]
struct ParsedSnapshot {
    health: String,
    summary: String,
    platform: String,
    adb_version: String,
    adb_path: String,
    settings_revision: Option<u64>,
    config_path: String,
    config_error: String,
    settings_error: String,
    wakeup_pad_device_id: String,
    workflow_active: bool,
    broker_available: Option<bool>,
    broker_message: String,
    broker_executable_name: String,
    refresh_count: u64,
    last_refresh_duration_ms: u64,
    last_error: String,
    log_bytes: u64,
    rotated_log_count: usize,
    log_rotation_count: u64,
    last_log_error: String,
    has_config_section: bool,
    config_forward_entries: Vec<(String, u16)>,
    config_wifi_entries: Vec<WifiRow>,
    has_mappings_section: bool,
    mappings: Vec<MappingRow>,
    plan: Option<PlanSummary>,
    forward_devices: Vec<ForwardDeviceRow>,
    wifi_devices: Vec<WifiRow>,
    detected_devices: Vec<DetectedDeviceRow>,
    forward_rules: Vec<SocketRuleRow>,
    reverse_rules: Vec<SocketRuleRow>,
    portproxy_available: bool,
    portproxy_message: String,
    portproxy_rules: Vec<PortProxyRow>,
    broker_requests: Vec<BrokerReqRow>,
    events: Vec<EventRow>,
    logs: Vec<String>,
    preflight_summary: String,
    preflight_checks: Vec<PreflightRow>,
    workflow_message: String,
    workflow_steps: Vec<WorkflowStepRow>,
    workflow_cleanup: Value,
    workflow_can_retry: bool,
    workflow_approval_required: bool,
    workflow_has_cleanup: bool,
    permission_required_message: Option<String>,
    permission_required_token: Option<String>,
}

struct ForwardDeviceRow {
    device_id: String,
    public_port: u16,
    status: String,
    last_seen_online: String,
    port_proxy_ready: bool,
    adb_forward_ready: bool,
}

#[derive(Debug, Clone)]
struct WifiRow {
    name: String,
    enabled: bool,
    usb_serial: String,
    host: String,
    port: u16,
    interval_seconds: u32,
    status: String,
    last_action: String,
}

struct DetectedDeviceRow {
    id: String,
    state: String,
    authorized: bool,
    model: String,
    product: String,
    is_wireless: bool,
}

struct SocketRuleRow {
    serial: String,
    local: String,
    remote: String,
}

struct PortProxyRow {
    listen_address: String,
    listen_port: u16,
    connect_address: String,
    connect_port: u16,
}

#[derive(Debug, Clone)]
struct MappingRow {
    id: String,
    name: String,
    enabled: bool,
    listen_address: String,
    listen_port: u16,
    connect_address: String,
    connect_port: u16,
}

struct PlanSummary {
    to_apply_count: usize,
    to_remove_count: usize,
    rollback_count: usize,
    warnings: Vec<String>,
}

struct BrokerReqRow {
    token: String,
    digest: String,
    action: String,
    scope: String,
    expires_at: String,
    expired: bool,
    valid_for_broker: bool,
}

struct EventRow {
    seq: u64,
    timestamp: String,
    event_type: String,
    message: String,
}

struct PreflightRow {
    title: String,
    state: String,
    detail: String,
}

struct WorkflowStepRow {
    title: String,
    state: String,
    detail: String,
}

impl ParsedSnapshot {
    fn from_value(root: &Value) -> Self {
        let mut out = Self::default();
        let data = root.get("data").filter(|v| v.is_object());
        let state_obj = root
            .get("state")
            .filter(|v| v.is_object())
            .or_else(|| data.and_then(|d| d.get("serviceState")).filter(|v| v.is_object()))
            .or_else(|| data.filter(|d| d.get("forwardDevices").is_some()));

        if let Some(st) = state_obj {
            out.health = str_at(st, "health").unwrap_or("").to_string();
            out.summary = str_at(st, "summary").unwrap_or("").to_string();
            if let Some(p) = str_at(st, "adbPath") {
                out.adb_path = p.to_string();
            }
            if let Some(cp) = str_at(st, "configurationPath") {
                out.config_path = cp.to_string();
            }
            if let Some(wp) = str_at(st, "wakeupPadDeviceId") {
                out.wakeup_pad_device_id = wp.to_string();
            }
            out.forward_devices = parse_forward_devices(st.get("forwardDevices"));
            out.wifi_devices = parse_wifi_rows(st.get("wifiDevices"));
            out.detected_devices = parse_detected_devices(st.get("deviceDetails"));
            if out.detected_devices.is_empty() {
                if let Some(map) = st.get("detectedDevices").and_then(Value::as_object) {
                    for (id, st_val) in map {
                        let state = st_val.as_str().unwrap_or("disconnected").to_string();
                        out.detected_devices.push(DetectedDeviceRow {
                            authorized: state.eq_ignore_ascii_case("device"),
                            is_wireless: is_network_serial(id),
                            id: id.clone(),
                            state,
                            model: String::new(),
                            product: String::new(),
                        });
                    }
                }
            }
            out.forward_rules = parse_socket_rows(st.get("adbForwardRules"));
            out.reverse_rules = parse_socket_rows(st.get("adbReverseRules"));
            out.portproxy_rules = parse_portproxy_rows(st.get("portProxyRules"));
            if let Some(acts) = st.get("recentActivity").and_then(Value::as_array) {
                out.logs = acts
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect();
            }
            out.refresh_count = u64_at(st, "refreshCount").unwrap_or(0);
            out.last_refresh_duration_ms = u64_at(st, "lastRefreshDurationMs").unwrap_or(0);
            out.last_error = str_at(st, "lastError").unwrap_or("").to_string();
            out.log_bytes = u64_at(st, "logFileBytes").unwrap_or(0);
            out.rotated_log_count = u64_at(st, "rotatedLogCount").unwrap_or(0) as usize;
            out.log_rotation_count = u64_at(st, "logRotationCount").unwrap_or(0);
            out.last_log_error = str_at(st, "lastLogError").unwrap_or("").to_string();
            if let Some(avail) = bool_at(st, "brokerAvailable") {
                out.broker_available = Some(avail);
            }
            if let Some(msg) = str_at(st, "brokerMessage").filter(|s| !s.is_empty()) {
                out.broker_message = msg.to_string();
            }
            if let Some(active) = bool_at(st, "workflowActive") {
                out.workflow_active = active;
            }
        }

        // Diagnostics payload overlay
        if let Some(d) = data {
            if let Some(plat) = str_at(d, "platform") {
                out.platform = plat.to_string();
            }
            if let Some(av) = d.get("adbVersion").and_then(|v| str_at(v, "stdout")) {
                out.adb_version = av.lines().next().unwrap_or(av).to_string();
            }
            if let Some(pp) = d.get("portproxy") {
                out.portproxy_available =
                    bool_at(pp, "available").unwrap_or(false) && int_at(pp, "exitCode") == Some(0);
                out.portproxy_message = str_at(pp, "stderr")
                    .filter(|s| !s.is_empty())
                    .or_else(|| str_at(pp, "stdout"))
                    .unwrap_or("")
                    .lines()
                    .next()
                    .unwrap_or("")
                    .to_string();
                let parsed_rules = parse_portproxy_rows(pp.get("rules"));
                if !parsed_rules.is_empty() {
                    out.portproxy_rules = parsed_rules;
                }
            }
            let host_cmd = str_at(root, "_command").unwrap_or("");
            if host_cmd == "adb-forwarder.forwards.list" {
                let rows = parse_socket_rows(d.get("rules"));
                if !rows.is_empty() {
                    out.forward_rules = rows;
                }
            } else if host_cmd == "adb-forwarder.reverses.list" {
                let rows = parse_socket_rows(d.get("rules"));
                if !rows.is_empty() {
                    out.reverse_rules = rows;
                }
            } else if out.portproxy_rules.is_empty() {
                let is_pp = d
                    .get("rules")
                    .and_then(Value::as_array)
                    .and_then(|arr| arr.first())
                    .is_some_and(|item| item.get("listenAddress").is_some());
                if is_pp {
                    let direct_rules = parse_portproxy_rows(d.get("rules"));
                    if !direct_rules.is_empty() {
                        out.portproxy_available = true;
                        out.portproxy_rules = direct_rules;
                    }
                }
            }
            if let Some(details) = d.get("deviceDetails").or_else(|| d.get("devices")).filter(|v| v.is_array()) {
                let rows = parse_detected_devices(Some(details));
                if !rows.is_empty() {
                    out.detected_devices = rows;
                }
            }
            if let Some(fwds) = d.get("forwards") {
                let rows = parse_socket_rows(Some(fwds));
                if !rows.is_empty() {
                    out.forward_rules = rows;
                }
            }
            if let Some(revs) = d.get("reverses") {
                let rows = parse_socket_rows(Some(revs));
                if !rows.is_empty() {
                    out.reverse_rules = rows;
                }
            }
            if let Some(plan_obj) = d.get("plan").or_else(|| root.get("plan")).filter(|v| v.is_object()) {
                out.plan = Some(parse_plan(plan_obj));
            }
            if let Some(logs) = d.get("logs") {
                let lines = parse_logs(Some(logs));
                if !lines.is_empty() {
                    out.logs = lines;
                }
            }
        }
        if out.plan.is_none() {
            if let Some(plan_obj) = root.get("plan").filter(|v| v.is_object()) {
                out.plan = Some(parse_plan(plan_obj));
            }
        }

        // Settings & config
        out.settings_revision = u64_at(root, "settingsRevision")
            .or_else(|| u64_at(root, "revision"))
            .or_else(|| data.and_then(|d| u64_at(d, "revision")));
        if let Some(cp) = str_at(root, "configPath") {
            out.config_path = cp.to_string();
        }
        if let Some(ce) = str_at(root, "configError") {
            out.config_error = ce.to_string();
        }
        if let Some(se) = str_at(root, "settingsError")
            .or_else(|| data.and_then(|d| str_at(d, "settingsError")))
        {
            out.settings_error = se.to_string();
        }
        if let Some(active) = bool_at(root, "workflowActive")
            .or_else(|| data.and_then(|d| bool_at(d, "workflowActive")))
        {
            out.workflow_active = active;
        }
        if let Some(avail) = bool_at(root, "brokerAvailable")
            .or_else(|| data.and_then(|d| bool_at(d, "brokerAvailable")))
        {
            out.broker_available = Some(avail);
        }
        if let Some(msg) = str_at(root, "brokerMessage")
            .or_else(|| data.and_then(|d| str_at(d, "brokerMessage")))
        {
            out.broker_message = msg.to_string();
        }
        if let Some(ba) = root
            .get("brokerAvailability")
            .or_else(|| data.and_then(|d| d.get("brokerAvailability")))
            .filter(|v| v.is_object())
        {
            if let Some(avail) = bool_at(ba, "available") {
                out.broker_available = Some(avail);
            }
            if let Some(msg) = str_at(ba, "message") {
                out.broker_message = msg.to_string();
            }
            if let Some(name) = str_at(ba, "executableName") {
                out.broker_executable_name = name.to_string();
            }
        }
        if let Some(ls) = root
            .get("logStats")
            .or_else(|| data.and_then(|d| d.get("logStats")))
            .filter(|v| v.is_object())
        {
            out.log_bytes = u64_at(ls, "bytes").unwrap_or(out.log_bytes);
            out.rotated_log_count =
                u64_at(ls, "rotatedFiles").unwrap_or(out.rotated_log_count as u64) as usize;
            out.log_rotation_count =
                u64_at(ls, "rotationCount").unwrap_or(out.log_rotation_count);
            if let Some(err) = str_at(ls, "lastError") {
                out.last_log_error = err.to_string();
            }
        }
        let settings_vals = root
            .get("settings")
            .or_else(|| root.get("values"))
            .or_else(|| data.and_then(|d| d.get("values")))
            .and_then(Value::as_object);
        if let Some(sv) = settings_vals {
            if let Some(p) = sv.get("adbPath").and_then(Value::as_str) {
                out.adb_path = p.to_string();
            }
            if let Some(arr) = sv.get("mappings").and_then(Value::as_array) {
                out.has_mappings_section = true;
                out.mappings = arr
                    .iter()
                    .filter_map(|v| {
                        if !v.is_object() {
                            return None;
                        }
                        Some(MappingRow {
                            id: str_at(v, "id").unwrap_or("").to_string(),
                            name: str_at(v, "name").unwrap_or("").to_string(),
                            enabled: bool_at(v, "enabled").unwrap_or(true),
                            listen_address: str_at(v, "listenAddress")
                                .unwrap_or("0.0.0.0")
                                .to_string(),
                            listen_port: u64_at(v, "listenPort").unwrap_or(0) as u16,
                            connect_address: str_at(v, "connectAddress")
                                .unwrap_or("127.0.0.1")
                                .to_string(),
                            connect_port: u64_at(v, "connectPort").unwrap_or(0) as u16,
                        })
                    })
                    .collect();
            }
        }
        if let Some(cfg) = root.get("config").and_then(Value::as_object) {
            out.has_config_section = true;
            if let Some(wp) = cfg.get("wakeupPadDeviceId").and_then(Value::as_str) {
                out.wakeup_pad_device_id = wp.to_string();
            }
            if let Some(arr) = cfg.get("forwardDevices").and_then(Value::as_array) {
                out.config_forward_entries = arr
                    .iter()
                    .filter_map(|v| {
                        let id = str_at(v, "deviceId")?.to_string();
                        let port = u64_at(v, "port").unwrap_or(0) as u16;
                        Some((id, port))
                    })
                    .collect();
            }
            out.config_wifi_entries = parse_wifi_rows(cfg.get("wifiDevices"));
        }

        // Broker requests
        if let Some(arr) = root
            .get("pendingBrokerRequests")
            .or_else(|| data.and_then(|d| d.get("pendingBrokerRequests")))
            .and_then(Value::as_array)
        {
            out.broker_requests = arr
                .iter()
                .map(|v| BrokerReqRow {
                    token: str_at(v, "token").unwrap_or("").to_string(),
                    digest: str_at(v, "digest").unwrap_or("").to_string(),
                    action: str_at(v, "action").unwrap_or("Ensure").to_string(),
                    scope: str_at(v, "scope").unwrap_or("").to_string(),
                    expires_at: str_at(v, "expiresAt").unwrap_or("").to_string(),
                    expired: bool_at(v, "expired").unwrap_or(false),
                    valid_for_broker: bool_at(v, "validForBroker").unwrap_or(true),
                })
                .collect();
        }

        // Permission-required envelope
        if str_at(root, "state") == Some("permission-required") {
            if let Some(err) = root.get("error") {
                out.permission_required_message = str_at(err, "message").map(str::to_string);
                out.permission_required_token = err
                    .get("details")
                    .and_then(|d| str_at(d, "requestToken"))
                    .map(str::to_string);
            }
        }

        // Events
        if let Some(arr) = root.get("events").and_then(Value::as_array) {
            out.events = arr
                .iter()
                .map(|v| {
                    let msg = v
                        .get("payload")
                        .and_then(|p| str_at(p, "message").or_else(|| str_at(p, "title")))
                        .unwrap_or("")
                        .to_string();
                    EventRow {
                        seq: u64_at(v, "seq").unwrap_or(0),
                        timestamp: str_at(v, "timestamp").unwrap_or("").to_string(),
                        event_type: str_at(v, "eventType").unwrap_or("").to_string(),
                        message: msg,
                    }
                })
                .collect();
            out.events.reverse();
        }

        // Logs
        if let Some(arr) = root.get("logs") {
            let lines = parse_logs(Some(arr));
            if !lines.is_empty() {
                out.logs = lines;
            }
        }

        // Preflight & workflow
        if let Some(pf) = root.get("preflight").filter(|v| v.is_object()) {
            out.preflight_summary = str_at(pf, "summary").unwrap_or("").to_string();
            if let Some(checks) = pf.get("checks").and_then(Value::as_array) {
                out.preflight_checks = checks
                    .iter()
                    .map(|c| PreflightRow {
                        title: str_at(c, "title").unwrap_or("").to_string(),
                        state: str_at(c, "state").unwrap_or("").to_string(),
                        detail: str_at(c, "detail").unwrap_or("").to_string(),
                    })
                    .collect();
            }
        }
        if let Some(wf) = root.get("workflow").filter(|v| v.is_object()) {
            out.workflow_message = str_at(wf, "message").unwrap_or("").to_string();
            out.workflow_approval_required = bool_at(wf, "approvalRequired").unwrap_or(false);
            out.workflow_can_retry = !bool_at(wf, "success").unwrap_or(false);
            if let Some(steps) = wf.get("steps").and_then(Value::as_array) {
                out.workflow_steps = steps
                    .iter()
                    .map(|s| WorkflowStepRow {
                        title: str_at(s, "title").unwrap_or("").to_string(),
                        state: str_at(s, "state").unwrap_or("").to_string(),
                        detail: str_at(s, "detail").unwrap_or("").to_string(),
                    })
                    .collect();
            }
            if let Some(c) = wf.get("cleanupState") {
                out.workflow_has_cleanup = cleanup_has_work(c);
                out.workflow_cleanup = c.clone();
            }
        } else if let Some(ws) = root.get("workflowState").filter(|v| v.is_object()) {
            out.workflow_approval_required = bool_at(ws, "approvalRequired").unwrap_or(false);
            out.workflow_can_retry = out.workflow_approval_required;
            if let Some(c) = ws.get("cleanup") {
                out.workflow_has_cleanup = cleanup_has_work(c);
                out.workflow_cleanup = c.clone();
            }
        }

        out
    }
}

fn parse_forward_devices(val: Option<&Value>) -> Vec<ForwardDeviceRow> {
    val.and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|v| ForwardDeviceRow {
                    device_id: str_at(v, "deviceId").unwrap_or("").to_string(),
                    public_port: u64_at(v, "publicPort").unwrap_or(0) as u16,
                    status: str_at(v, "status").unwrap_or("disconnected").to_string(),
                    last_seen_online: str_at(v, "lastSeenOnline").unwrap_or("").to_string(),
                    port_proxy_ready: bool_at(v, "portProxyReady").unwrap_or(false),
                    adb_forward_ready: bool_at(v, "adbForwardReady").unwrap_or(false),
                })
                .collect()
        })
        .unwrap_or_default()
}

fn parse_wifi_rows(val: Option<&Value>) -> Vec<WifiRow> {
    val.and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|v| WifiRow {
                    name: str_at(v, "name").unwrap_or("").to_string(),
                    enabled: bool_at(v, "enabled").unwrap_or(false),
                    usb_serial: str_at(v, "usbSerial").unwrap_or("").to_string(),
                    host: str_at(v, "host").unwrap_or("").to_string(),
                    port: u64_at(v, "port").unwrap_or(5555) as u16,
                    interval_seconds: u64_at(v, "intervalSeconds").unwrap_or(60) as u32,
                    status: str_at(v, "status").unwrap_or("").to_string(),
                    last_action: str_at(v, "lastAction").unwrap_or("").to_string(),
                })
                .collect()
        })
        .unwrap_or_default()
}

fn parse_detected_devices(val: Option<&Value>) -> Vec<DetectedDeviceRow> {
    val.and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| {
                    let id = str_at(v, "id")?.to_string();
                    let state = str_at(v, "state").unwrap_or("unknown").to_string();
                    let authorized = bool_at(v, "authorized")
                        .unwrap_or_else(|| state.eq_ignore_ascii_case("device"));
                    let is_wireless = str_at(v, "connectionType")
                        .map(|t| t.eq_ignore_ascii_case("wireless"))
                        .unwrap_or_else(|| is_network_serial(&id));
                    Some(DetectedDeviceRow {
                        id,
                        state,
                        authorized,
                        model: str_at(v, "model").unwrap_or("").to_string(),
                        product: str_at(v, "product").unwrap_or("").to_string(),
                        is_wireless,
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

fn parse_socket_rows(val: Option<&Value>) -> Vec<SocketRuleRow> {
    val.and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|v| SocketRuleRow {
                    serial: str_at(v, "serial").unwrap_or("").to_string(),
                    local: str_at(v, "local").unwrap_or("").to_string(),
                    remote: str_at(v, "remote").unwrap_or("").to_string(),
                })
                .collect()
        })
        .unwrap_or_default()
}

fn parse_portproxy_rows(val: Option<&Value>) -> Vec<PortProxyRow> {
    val.and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|v| PortProxyRow {
                    listen_address: str_at(v, "listenAddress").unwrap_or("").to_string(),
                    listen_port: u64_at(v, "listenPort").unwrap_or(0) as u16,
                    connect_address: str_at(v, "connectAddress").unwrap_or("").to_string(),
                    connect_port: u64_at(v, "connectPort").unwrap_or(0) as u16,
                })
                .collect()
        })
        .unwrap_or_default()
}

fn parse_plan(obj: &Value) -> PlanSummary {
    let to_apply_count = obj
        .get("toApply")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let to_remove_count = obj
        .get("toRemove")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let rollback_count = obj
        .get("rollback")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let warnings = obj
        .get("warnings")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    PlanSummary {
        to_apply_count,
        to_remove_count,
        rollback_count,
        warnings,
    }
}

fn parse_logs(val: Option<&Value>) -> Vec<String> {
    val.and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|entry| {
                    if let Some(s) = entry.as_str() {
                        s.to_string()
                    } else {
                        let ts = compact_timestamp(str_at(entry, "timestamp").unwrap_or(""));
                        let lvl = str_at(entry, "level").unwrap_or("info");
                        let msg = str_at(entry, "message").unwrap_or("");
                        format!("{ts} [{lvl}] {msg}")
                    }
                })
                .collect()
        })
        .unwrap_or_default()
}

fn cleanup_has_work(val: &Value) -> bool {
    bool_at(val, "deviceTcpChanged").unwrap_or(false)
        || bool_at(val, "adbForwardOwned").unwrap_or(false)
        || bool_at(val, "portProxyRequested").unwrap_or(false)
        || bool_at(val, "portProxyOwned").unwrap_or(false)
        || bool_at(val, "tunnelStarted").unwrap_or(false)
        || val
            .get("tunnelProcessIds")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty())
        || val
            .get("connectedEndpoints")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty())
}

fn normalize_route(route: &str) -> &'static str {
    match route {
        "settings" => "settings",
        "diagnostics" => "diagnostics",
        _ => "forward",
    }
}

fn health_badge(health: &str) -> (&'static str, Tone) {
    match health {
        "active" | "running" => ("运行中", Tone::Success),
        "idle" => ("待机中", Tone::Neutral),
        "starting" => ("初始化", Tone::Accent),
        "degraded" => ("需处理", Tone::Warning),
        _ => ("未连接", Tone::Neutral),
    }
}

fn wifi_status_label(status: &str, enabled: bool, theme: &cpui::Theme) -> (&'static str, cpui::Color) {
    if !enabled {
        return ("○ 已停用", theme.muted_foreground);
    }
    match status {
        "reachable" => ("● 在线", theme.success),
        "recovering" => ("● 恢复中", theme.warning),
        "waiting-usb" => ("● 等待 USB", theme.danger),
        "error" => ("● 错误", theme.danger),
        _ => ("● 待检测", theme.muted_foreground),
    }
}

fn workflow_step_badge(state: &str) -> (&'static str, Tone) {
    match state {
        "running" => ("执行中", Tone::Accent),
        "succeeded" => ("完成", Tone::Success),
        "cleaned" => ("已清理", Tone::Success),
        "failed" => ("失败", Tone::Danger),
        "approvalRequired" => ("待审批", Tone::Warning),
        "canceled" => ("已取消", Tone::Warning),
        "skipped" => ("跳过", Tone::Neutral),
        _ => ("等待", Tone::Neutral),
    }
}

fn emit_once(slot: &mut Option<(String, Value)>, command: &str, args: Value) {
    if slot.is_none() {
        *slot = Some((command.to_string(), args));
    }
}

fn compact_timestamp(ts: &str) -> String {
    if let Some(prefix) = ts.get(..19) {
        prefix.replace('T', " ")
    } else if ts.is_empty() {
        "—".to_string()
    } else {
        ts.to_string()
    }
}

fn is_network_serial(serial: &str) -> bool {
    serial
        .rfind(':')
        .filter(|&pos| pos > 0 && pos < serial.len() - 1)
        .and_then(|pos| serial[pos + 1..].parse::<u16>().ok())
        .is_some_and(|port| port > 0)
}

fn str_at<'a>(val: &'a Value, key: &str) -> Option<&'a str> {
    val.get(key).and_then(Value::as_str)
}

fn bool_at(val: &Value, key: &str) -> Option<bool> {
    val.get(key).and_then(Value::as_bool)
}

fn u64_at(val: &Value, key: &str) -> Option<u64> {
    val.get(key).and_then(Value::as_u64)
}

fn int_at(val: &Value, key: &str) -> Option<i64> {
    val.get(key).and_then(Value::as_i64)
}
