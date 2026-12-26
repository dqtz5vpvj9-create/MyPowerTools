use std::time::{Duration, Instant};

use cpui::Ui;
use serde_json::{Map, Value, json};

use crate::ui_model::{PageAction, PageNode, PageState, redact_ui_text};

const AUTO_REFRESH_INTERVAL: Duration = Duration::from_secs(60);

/// Native CPUI 0.4.3 management surface for XBRD sources, read-only local quota display,
/// service units, panel preview, and redacted settings diagnostics.
///
/// Renders `ui_model::PageState::build` 1:1 through verified `cpui::Ui` primitives so the
/// exact same declarative tree is exercised by deterministic CPU offscreen layout tests.
#[derive(Default)]
pub struct Page {
    state: PageState,
    cached_snapshot: Value,
    initial_snapshot_sent: bool,
    last_snapshot_sig: String,
    last_refresh_at: Option<Instant>,
}

impl Page {
    pub fn state(&self) -> &PageState {
        &self.state
    }

    pub fn state_mut(&mut self) -> &mut PageState {
        &mut self.state
    }

    pub fn show(&mut self, ui: &mut Ui<'_>, snapshot: &Value) -> Option<(String, Value)> {
        let busy = snapshot
            .get("_busy")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let error_text = snapshot
            .get("_error")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let cmd = snapshot
            .get("_command")
            .and_then(Value::as_str)
            .unwrap_or("");

        self.ingest_snapshot(snapshot, cmd, error_text);

        let mut auto_cmd: Option<(String, Value)> = None;
        if !busy {
            if !self.initial_snapshot_sent && cmd.is_empty() && error_text.is_empty() {
                let has_data = self.cached_snapshot.get("health").is_some()
                    || self.cached_snapshot.get("sources").is_some()
                    || self.cached_snapshot.get("units").is_some();
                if !has_data {
                    self.initial_snapshot_sent = true;
                    self.last_refresh_at = Some(Instant::now());
                    auto_cmd = Some(("xbrd.snapshot".to_string(), json!({})));
                }
            }
            let auto_refresh = self
                .cached_snapshot
                .get("settings")
                .and_then(|s| s.get("autoRefresh"))
                .and_then(Value::as_bool)
                .unwrap_or(true);
            if auto_refresh && self.initial_snapshot_sent {
                if auto_cmd.is_none()
                    && self
                        .last_refresh_at
                        .is_some_and(|t| t.elapsed() >= AUTO_REFRESH_INTERVAL)
                {
                    self.last_refresh_at = Some(Instant::now());
                    auto_cmd = Some(("xbrd.snapshot".to_string(), json!({})));
                }
                ui.request_repaint_after(AUTO_REFRESH_INTERVAL);
            }
        }

        let effective = if self.cached_snapshot.is_object() {
            &self.cached_snapshot
        } else {
            snapshot
        };
        let tree = self.state.build(effective);
        let mut clicked: Option<PageAction> = None;
        ui.scroll().w_fill().h_fill().children(|ui| {
            ui.column().w_fill().p(16).gap(6).children(|ui| {
                render_node(ui, &tree, &mut clicked);
            });
        });
        if let Some(action) = clicked {
            if let Some(emitted) = self.state.handle_button(action) {
                if emitted.0 == "xbrd.snapshot" {
                    self.last_refresh_at = Some(Instant::now());
                }
                return Some(emitted);
            }
        }
        auto_cmd
    }

    fn ingest_snapshot(&mut self, snapshot: &Value, cmd: &str, error_text: &str) {
        let sig = serde_json::to_string(snapshot).unwrap_or_default();
        if sig == self.last_snapshot_sig {
            return;
        }
        self.last_snapshot_sig = sig;

        if !error_text.is_empty() {
            self.state.set_error(error_text);
            return;
        }

        if !self.cached_snapshot.is_object() {
            self.cached_snapshot = Value::Object(Map::new());
        }
        let Some(cache) = self.cached_snapshot.as_object_mut() else {
            return;
        };

        match cmd {
            "" => {
                // Direct full snapshot injected without `_command` (e.g. initial host payload).
                if let Some(obj) = snapshot.as_object() {
                    for key in [
                        "ok",
                        "health",
                        "sources",
                        "panel",
                        "units",
                        "uiQuotaWorker",
                        "localQuota",
                        "settings",
                    ] {
                        if let Some(v) = obj.get(key) {
                            cache.insert(key.to_string(), v.clone());
                        }
                    }
                }
            }
            "xbrd.snapshot" => {
                self.state.clear_error();
                self.initial_snapshot_sent = true;
                self.last_refresh_at = Some(Instant::now());
                if let Some(obj) = snapshot.as_object() {
                    for key in [
                        "ok",
                        "health",
                        "sources",
                        "panel",
                        "units",
                        "uiQuotaWorker",
                        "localQuota",
                        "settings",
                    ] {
                        if let Some(v) = obj.get(key) {
                            cache.insert(key.to_string(), v.clone());
                        }
                    }
                }
            }
            "xbrd.health" => {
                self.state.clear_error();
                cache.insert("health".to_string(), snapshot.clone());
            }
            "xbrd.sources.reload" => {
                self.state.clear_error();
                cache.insert("sources".to_string(), snapshot.clone());
            }
            "xbrd.panel.read" => {
                self.state.clear_error();
                cache.insert("panel".to_string(), snapshot.clone());
            }
            "xbrd.local.status" => {
                self.state.clear_error();
                if let Some(units) = snapshot.get("units") {
                    cache.insert("units".to_string(), units.clone());
                }
                if let Some(worker) = snapshot.get("uiQuotaWorker") {
                    cache.insert("uiQuotaWorker".to_string(), worker.clone());
                }
            }
            "xbrd.settings.get" | "xbrd.settings.set" => {
                self.state.clear_error();
                cache.insert("settings".to_string(), snapshot.clone());
            }
            "xbrd.quota.read" => {
                self.state.clear_error();
                self.state.mark_quota_loaded();
                if snapshot.get("cancelled").and_then(Value::as_bool) == Some(true) {
                    self.state.quota_cancelled = true;
                    self.state.last_notice = Some("本机配额读取已取消。".to_string());
                } else {
                    self.state.last_notice = Some("本机配额已更新。".to_string());
                    cache.insert("localQuota".to_string(), snapshot.clone());
                }
                if let Some(units) = snapshot.get("localUnits") {
                    cache.insert("units".to_string(), units.clone());
                }
            }
            "xbrd.quota.cancel" => {
                self.state.quota_loading = false;
                self.state.quota_cancelled = true;
                self.state.last_notice = Some("已取消本机配额读取。".to_string());
            }
            "xbrd.source.log" => {
                self.state.clear_error();
                let source_id = snapshot
                    .get("sourceId")
                    .or_else(|| snapshot.get("source_id"))
                    .and_then(Value::as_str)
                    .unwrap_or("来源")
                    .to_string();
                let lines = snapshot
                    .get("lines")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(redact_ui_text)
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_else(|| {
                        snapshot
                            .get("error")
                            .and_then(Value::as_str)
                            .map(|e| vec![redact_ui_text(e)])
                            .unwrap_or_default()
                    });
                self.state.source_log_title = Some(source_id);
                self.state.source_log_lines = lines;
            }
            "xbrd.unit.state" => {
                self.state.clear_error();
                let pretty = serde_json::to_string_pretty(snapshot)
                    .unwrap_or_else(|_| snapshot.to_string());
                self.state.unit_state_text = Some(redact_ui_text(&pretty));
            }
            "xbrd.unit.publish-now" => {
                self.state.clear_error();
                let status = snapshot
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                let msg = snapshot
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                self.state.last_notice = Some(if msg.is_empty() {
                    format!("立即同步结果：{status}")
                } else {
                    format!("立即同步（{status}）：{}", redact_ui_text(msg))
                });
            }
            "xbrd.ui-quota.collect"
            | "xbrd.ui-quota.open-verification"
            | "xbrd.ui-quota.open-logs" => {
                self.state.clear_error();
                let summary = snapshot
                    .get("summary")
                    .and_then(Value::as_str)
                    .unwrap_or("操作已完成");
                let output = snapshot
                    .get("output")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("");
                self.state.last_notice = Some(if output.is_empty() {
                    redact_ui_text(summary)
                } else {
                    format!("{}：{}", redact_ui_text(summary), redact_ui_text(output))
                });
            }
            "xbrd.source.refresh"
            | "xbrd.source.disable"
            | "xbrd.source.enable"
            | "xbrd.source.delete" => {
                self.state.clear_error();
                let ok = snapshot.get("ok").and_then(Value::as_bool).unwrap_or(true);
                let msg = snapshot
                    .get("message")
                    .or_else(|| snapshot.get("error"))
                    .and_then(Value::as_str)
                    .unwrap_or(if ok { "操作已完成" } else { "操作失败" });
                self.state.last_notice = Some(redact_ui_text(msg));
            }
            _ => {}
        }
    }
}

fn render_node(ui: &mut Ui<'_>, node: &PageNode, clicked: &mut Option<PageAction>) {
    match node {
        PageNode::Heading(text) => {
            ui.heading(text.as_str());
        }
        PageNode::Text {
            content,
            muted: true,
        } => {
            ui.text(content.as_str()).muted();
        }
        PageNode::Text {
            content,
            muted: false,
        } => {
            ui.text(content.as_str());
        }
        PageNode::Button { label, action, .. } => {
            if ui.button(label.as_str()).clicked() {
                *clicked = Some(action.clone());
            }
        }
        PageNode::Separator => {
            ui.separator();
        }
        PageNode::Row { children, .. } => {
            ui.row().gap(8).children(|ui| {
                for child in children {
                    render_node(ui, child, clicked);
                }
            });
        }
        PageNode::Column {
            bordered: true,
            children,
            ..
        } => {
            ui.column().w_fill().gap(6).p(10).bordered().children(|ui| {
                for child in children {
                    render_node(ui, child, clicked);
                }
            });
        }
        PageNode::Column {
            bordered: false,
            children,
            ..
        } => {
            ui.column().w_fill().gap(6).children(|ui| {
                for child in children {
                    render_node(ui, child, clicked);
                }
            });
        }
    }
}
