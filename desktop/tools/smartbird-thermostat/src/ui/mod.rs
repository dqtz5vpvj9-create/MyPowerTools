//! Native Chinese CPUI 0.4.3 interface for SmartBird Thermostat.
//!
//! Renders no global navigation or page title. Emits `(command, args)` intents to the host;
//! every write or service-control action requires explicit confirmation via `ui.alert_dialog`.
//! Third-party web dashboard access is optional via `("web.open", { "url": ... })`.

mod chart;
mod state;
mod views;

use cpui::{IconName, Ui};
use serde_json::{Value, json};

use crate::common::{MODULE_ID, cooling_label, mode_label};
use state::{PendingConfirm, Tab};

const CONFIRM_DIALOG_KEY: &str = "smartbird-confirm";
const ROUTE_TABS: &[(Tab, &str)] = &[
    (Tab::Overview, "概览与控制"),
    (Tab::Charts, "温度曲线"),
    (Tab::Events, "事件流"),
    (Tab::Config, "环境与配置"),
    (Tab::Logs, "日志与诊断"),
];

#[derive(Default)]
pub struct Page {
    state: state::PageState,
}

impl Page {
    pub fn show(&mut self, ui: &mut Ui<'_>, snapshot: &Value) -> Option<(String, Value)> {
        let busy = snapshot
            .get("_busy")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let host_error = snapshot
            .get("_error")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();

        self.state.sync_snapshot(snapshot);

        let mut emitted: Option<(String, Value)> = None;
        let mut requested_confirm: Option<PendingConfirm> = None;

        ui.column().w_fill().h_fill().gap(10).children(|ui| {
            // Compact status & quick action strip (no global title or navigation chrome).
            self.draw_toolbar(ui, busy, &mut emitted, &mut requested_confirm);

            if !host_error.is_empty() {
                let (display_error, is_warning) = state::present_host_error(host_error.as_str());
                let alert = ui.alert(display_error.as_str());
                if is_warning {
                    alert.title("本机环境待准备").warning();
                } else {
                    alert.title("操作未完成").danger();
                }
            }
            if let Some(msg) = self.state.local_notice.as_deref() {
                let alert = ui.alert(msg);
                if self.state.local_notice_is_error {
                    alert.title("输入检查未通过").warning();
                } else {
                    alert.primary();
                }
            }

            ui.tabs(&mut self.state.tab, ROUTE_TABS).line();

            let theme = ui.theme();
            ui.row().w_fill().h(1).bg(theme.border);

            match self.state.tab {
                Tab::Overview => {
                    views::draw_overview(
                        ui,
                        &mut self.state,
                        busy,
                        &mut emitted,
                        &mut requested_confirm,
                    );
                }
                Tab::Charts => {
                    views::draw_charts(
                        ui,
                        &mut self.state,
                        busy,
                        &mut emitted,
                        &mut requested_confirm,
                    );
                }
                Tab::Events => {
                    views::draw_events(ui, &mut self.state, busy, &mut emitted);
                }
                Tab::Config => {
                    views::draw_config(
                        ui,
                        &mut self.state,
                        busy,
                        &mut emitted,
                        &mut requested_confirm,
                    );
                }
                Tab::Logs => {
                    views::draw_logs(ui, &mut self.state, busy, &mut emitted);
                }
            }
        });

        if let Some(pending) = requested_confirm {
            self.state.pending_confirm = Some(pending);
            ui.open_dialog(CONFIRM_DIALOG_KEY);
        }

        if let Some(pending) = self.state.pending_confirm.clone() {
            let dialog = ui
                .alert_dialog(CONFIRM_DIALOG_KEY, pending.title.as_str())
                .description(pending.description.as_str())
                .cancel("取消")
                .confirm(pending.confirm_label.as_str());
            let confirmed = if pending.danger {
                dialog.danger().confirmed()
            } else {
                dialog.confirmed()
            };
            if confirmed {
                self.state.pending_confirm = None;
                let mut args = pending.args;
                if let Some(obj) = args.as_object_mut() {
                    obj.insert("confirmed".to_string(), Value::Bool(true));
                }
                emitted = Some((pending.command, args));
            } else if ui.dialog_dismissed(CONFIRM_DIALOG_KEY) {
                self.state.pending_confirm = None;
            }
        }

        // First call with `{}`: issue one safe, zero-network, read-only local snapshot query.
        if emitted.is_none()
            && !self.state.initial_query_sent
            && !busy
            && host_error.is_empty()
            && snapshot
                .as_object()
                .is_none_or(|m| m.is_empty())
        {
            self.state.initial_query_sent = true;
            return Some((format!("{MODULE_ID}.snapshot.get"), json!({})));
        }
        if snapshot.get("_command").is_some() {
            self.state.initial_query_sent = true;
        }

        emitted
    }

    fn draw_toolbar(
        &mut self,
        ui: &mut Ui<'_>,
        busy: bool,
        emitted: &mut Option<(String, Value)>,
        _requested_confirm: &mut Option<PendingConfirm>,
    ) {
        let theme = ui.theme();
        ui.flow()
            .w_fill()
            .gap(8)
            .items_center()
            .children(|ui| {
                if busy {
                    ui.badge("正在执行").primary().icon(IconName::Refresh);
                    ui.spinner().size(14);
                } else if self.state.telemetry.online {
                    ui.badge("服务已连接").success().icon(IconName::Success);
                } else if self.state.has_status {
                    ui.badge("服务离线").warning().icon(IconName::Warning);
                } else if self.state.has_snapshot {
                    ui.badge("离线待连接").icon(IconName::Info);
                } else {
                    ui.badge("待查询状态").icon(IconName::Info);
                }

                if self.state.has_status {
                    ui.badge(mode_label(&self.state.telemetry.mode));
                    { let cool_badge = ui.badge(cooling_label(self.state.telemetry.cooling_enabled));
                    match self.state.telemetry.cooling_enabled {
                        Some(true) => {
                            cool_badge.primary();
                        }
                        Some(false) => {
                            cool_badge.success();
                        }
                        None => {}
                    }
                    }
                    if let Some(surface) = self.state.telemetry.surface_c {
                        ui.text(format_args!("表面 {surface:.1} °C"))
                            .text_sm()
                            .tabular_nums(true)
                            .text_color(theme.foreground);
                    }
                    ui.text(format_args!("{} 台设备在线", self.state.telemetry.client_count))
                        .text_sm()
                        .muted();
                    if self.state.is_stale() {
                        ui.badge("数据可能已过期").warning();
                    }
                }

                ui.spacer();

                if ui
                    .button("读取本地")
                    .outline()
                    .small()
                    .disabled(busy)
                    .tooltip("不联网，读取本地配置、日志和缓存状态")
                    .clicked()
                {
                    self.state.clear_notice();
                    *emitted = Some((format!("{MODULE_ID}.snapshot.get"), json!({})));
                }

                if ui
                    .button("刷新")
                    .primary()
                    .small()
                    .icon(IconName::Refresh)
                    .loading(busy)
                    .clicked()
                {
                    self.state.clear_notice();
                    *emitted = Some((format!("{MODULE_ID}.overview.refresh"), json!({})));
                }
            });
    }
}

#[cfg(test)]
mod tests {
    use super::state::PageState;
    use serde_json::json;

    #[test]
    fn snapshot_sync_populates_real_telemetry_and_history_without_clobbering_dirty_draft() {
        let mut s = PageState::default();
        let snap = json!({
            "_command": "smartbird-thermostat.overview.refresh",
            "_route": "overview",
            "dashboardUrl": "http://127.0.0.1:19002/",
            "hasAmapKey": true,
            "hasSmtpPassword": false,
            "localConfig": {
                "baseUrl": "http://127.0.0.1:19002",
                "statusPath": "/api/status",
                "eventsPath": "/api/events",
                "serviceLogPath": "",
                "scheduledTaskName": "SmartBirdThermostat",
                "energyServerBaseUrl": "http://127.0.0.1:18988",
                "energyStatusPath": "/api/energy/status",
                "adbPath": "adb",
                "targetTemperatureC": 45.0,
                "pollIntervalSeconds": 30,
                "eventLimit": 25,
                "notifyOnAlarm": true
            },
            "status": {
                "state": "running",
                "summary": "ok",
                "telemetry": {
                    "online": true,
                    "mode": "dewpoint_protection",
                    "coolingEnabled": false,
                    "surfaceC": 29.3,
                    "dewPointC": 27.1,
                    "offThresholdC": 32.1,
                    "onThresholdC": 36.1,
                    "clientCount": 1,
                    "energyOnline": true,
                    "checkedAt": "2026-12-26T04:00:00Z"
                },
                "checks": [
                    { "id": "smartbird.status", "label": "SmartBird HTTP status", "ok": true, "message": "HTTP 200", "uri": "http://127.0.0.1:19002/api/status", "required": true }
                ]
            },
            "history": [
                { "timestamp": "2026-12-26T04:00:00Z", "surfaceC": 29.3, "dewPointC": 27.1, "offThresholdC": 32.1, "onThresholdC": 36.1, "coolingEnabled": false, "clientCount": 1, "mode": "dewpoint_protection" }
            ]
        });

        s.sync_snapshot(&snap);
        assert!(s.has_status);
        assert!(s.telemetry.online);
        assert_eq!(s.telemetry.surface_c, Some(29.3));
        assert_eq!(s.history.len(), 1);
        assert!(s.has_amap_key);
        assert!(!s.has_smtp_password);

        // User edits target temperature draft locally.
        s.facade_draft.target_temperature_c = "50".to_string();
        s.facade_dirty = true;
        s.sync_snapshot(&json!({
            "_command": "smartbird-thermostat.status.summary",
            "state": "running",
            "telemetry": { "online": true, "mode": "dewpoint_protection", "surfaceC": 30.1, "clientCount": 1 }
        }));
        // Dirty form draft must not be overwritten by status refresh.
        assert_eq!(s.facade_draft.target_temperature_c, "50");
        assert_eq!(s.telemetry.surface_c, Some(30.1));
    }

    #[test]
    fn client_side_validation_blocks_invalid_facade_and_runtime_inputs() {
        let mut s = PageState::default();
        s.facade_draft.status_path = "api/status".to_string();
        assert!(s.build_facade_save_args().is_err());

        s.facade_draft.status_path = "/api/status".to_string();
        s.facade_draft.target_temperature_c = "150".to_string();
        assert!(s.build_facade_save_args().is_err());

        s.facade_draft.target_temperature_c = "45".to_string();
        s.facade_draft.energy_server_base_url = "https://example.com".to_string();
        assert!(s.build_facade_save_args().is_err());

        s.facade_draft.energy_server_base_url = "http://127.0.0.1:18988".to_string();
        assert!(s.build_facade_save_args().is_ok());

        s.runtime_draft.service_host = "192.168.1.5".to_string();
        assert!(s.build_runtime_save_args().is_err());

        s.runtime_draft.service_host = "127.0.0.1".to_string();
        s.runtime_draft.energy_server_enabled = true;
        s.runtime_draft.energy_server_url = "https://example.com/energy".to_string();
        assert!(s.build_runtime_save_args().is_err());

        s.runtime_draft.energy_server_url = "http://127.0.0.1:18988/".to_string();
        assert!(s.build_runtime_save_args().is_ok());
    }

    #[test]
    fn flat_layout_snapshot_populates_runtime_and_sanitizes_raw_dependency_alert() {
        let mut s = PageState::default();
        let snap = json!({
            "_command": "smartbird-thermostat.snapshot.get",
            "networkChecked": false,
            "dashboardUrl": "http://127.0.0.1:19002/",
            "localConfig": {
                "targetTemperatureC": 48.0,
                "pollIntervalSeconds": 60,
                "eventLimit": 25,
                "notifyOnAlarm": true
            },
            "settings": {
                "loopSec": 20,
                "minOnSec": 90,
                "minOffSec": 45,
                "marginC": 6,
                "onSurfaceC": 37,
                "minSurfaceC": 31,
                "weatherRefreshSec": 600,
                "notificationsEnabled": true,
                "notificationMonitorSec": 45
            },
            "runtime": {
                "ready": false,
                "smartBirdReady": true,
                "pythonReady": false,
                "scriptsReady": true,
                "adbBundled": false,
                "adbPath": "adb",
                "smartBirdPath": "release/Runtimes/SmartBird",
                "pythonPath": "",
                "summary": "已识别 SmartBird 目录，可在完成 Python 运行组件准备后重试。"
            },
            "status": null
        });

        s.sync_snapshot(&snap);
        assert!(s.has_snapshot);
        assert!(!s.has_status);
        assert!(s.runtime.known);
        assert!(!s.runtime.ready);
        assert!(s.runtime.smart_bird_ready);
        assert!(!s.runtime.python_ready);
        assert!(s.runtime.scripts_ready);
        assert_eq!(s.facade_draft.target_temperature_c, "48.0");
        assert_eq!(s.runtime_draft.loop_sec, "20");

        let (friendly, is_warn) =
            super::state::present_host_error("adb executable was not found on PATH.");
        assert!(is_warn);
        assert!(!friendly.to_ascii_lowercase().contains("not found"));
        assert!(!friendly.contains("缺失"));
        assert!(!friendly.contains("未安装"));

        let (real_err, is_warn) = super::state::present_host_error("目标温度必须位于 0 到 120 °C。");
        assert!(!is_warn);
        assert_eq!(real_err, "目标温度必须位于 0 到 120 °C。");

        let banner = super::state::present_status_banner(
            "SmartBird HTTP status: error sending request; ADB devices: executable was not found on PATH.",
            "Connect SmartBird hardware services or update settings with reachable endpoints.",
        );
        assert!(!banner.to_ascii_lowercase().contains("not found"));
        assert!(!banner.to_ascii_lowercase().contains("error sending request"));
        assert!(banner.contains("重试连接"));
    }

    #[test]
    fn web_open_url_check_accepts_only_loopback_http() {
        assert!(crate::common::is_supported_dashboard_url("http://127.0.0.1:19002/"));
        assert!(!crate::common::is_supported_dashboard_url("http://localhost:19002/"));
        assert!(!crate::common::is_supported_dashboard_url("https://127.0.0.1:19002/"));
        assert!(!crate::common::is_supported_dashboard_url("http://user:pw@127.0.0.1:19002/"));
        assert!(!crate::common::is_supported_dashboard_url("http://127.0.0.1:18988/"));
        assert!(!crate::common::has_same_dashboard_origin(
            "http://127.0.0.1:19002/",
            "http://127.0.0.1:18988/"
        ));
        assert_eq!(
            crate::common::normalize_dashboard_url("http://127.0.0.1:18988/"),
            "http://127.0.0.1:19002/"
        );
        assert!(crate::common::is_dashboard_origin("http://127.0.0.1:19002/"));
        assert!(crate::common::is_dashboard_origin("http://127.0.0.1:19002/api/status"));
        assert!(!crate::common::is_dashboard_origin("http://127.0.0.1:18988/"));
        assert!(!crate::common::is_dashboard_origin("http://127.0.0.1:19003/"));
        assert!(!crate::common::is_dashboard_origin("http://127.0.0.1/"));
        assert!(!crate::common::is_dashboard_origin("http://localhost:19002/"));
        assert!(!crate::common::is_dashboard_origin("https://127.0.0.1:19002/"));
        assert!(!crate::common::is_dashboard_origin("http://user:pw@127.0.0.1:19002/"));
        assert!(!crate::common::is_supported_dashboard_url("http://127.0.0.1:19002@evil.com/"));
        assert!(!crate::common::is_supported_dashboard_url("http://127.0.0.1:19002\\@evil.com/"));
        assert!(!crate::common::is_supported_dashboard_url("http://127.0.0.1:+19002/"));
        assert!(!crate::common::is_supported_dashboard_url("http://127.0.0.1:019002/"));
        assert!(!crate::common::is_supported_dashboard_url("http://127.0.0.1:19002\r\n/"));
        assert!(!crate::common::is_supported_dashboard_url("中文前缀123456"));
    }
}
