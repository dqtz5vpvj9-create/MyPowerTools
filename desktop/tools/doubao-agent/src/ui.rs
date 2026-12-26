//! Native Chinese CPUI view for Doubao Computer Use.

use crate::constants::{
    DEFAULT_OVERLAY_DURATION_MS, MAX_INSTRUCTION_CHARS, MAX_OVERLAY_DURATION_MS,
    MAX_OVERLAY_RADIUS, MAX_SECRET_CHARS, MAX_SYSTEM_PROMPT_CHARS, MIN_OVERLAY_DURATION_MS,
    MIN_OVERLAY_RADIUS,
};
use cpui::{Bitmap, IconName, Tone, Ui};
use serde_json::{Value, json};

const TABS: [(usize, &str); 4] = [
    (0, "任务与画面"),
    (1, "服务与标记"),
    (2, "连接与密钥"),
    (3, "进程与日志"),
];

/// Stateful UI page rendered by the host shell.
pub struct Page {
    active_tab: usize,
    initial_query_sent: bool,
    synced_revision: Option<u64>,
    cached_status: Option<Value>,
    selected_model: String,
    instruction: String,
    system_prompt: String,
    show_system_prompt: bool,
    auto_start_enabled: bool,
    persisted_auto_start: bool,
    pending_task_approval: bool,
    pending_auto_start_approval: bool,
    overlay_x: i32,
    overlay_y: i32,
    overlay_duration_ms: i32,
    overlay_radius: i32,
    planner_api_base_url: String,
    ark_api_key_input: String,
    auth_key_input: String,
    auth_api_key_input: String,
    selected_trace_index: Option<usize>,
    cached_screenshot_key: String,
    cached_screenshot: Option<Bitmap>,
    report_text: String,
    log_tail_file: String,
    log_tail_text: String,
    self_test_summary: String,
    controller_status_text: String,
    notification_result: String,
    notification_published: bool,
    notification_event_id: String,
    module_settings_feedback: String,
    redact_sensitive_output: bool,
}

impl Default for Page {
    fn default() -> Self {
        Self {
            active_tab: 0,
            initial_query_sent: false,
            synced_revision: None,
            cached_status: None,
            selected_model: String::new(),
            instruction: String::new(),
            system_prompt: String::new(),
            show_system_prompt: false,
            auto_start_enabled: false,
            persisted_auto_start: false,
            pending_task_approval: false,
            pending_auto_start_approval: false,
            overlay_x: 0,
            overlay_y: 0,
            overlay_duration_ms: DEFAULT_OVERLAY_DURATION_MS,
            overlay_radius: 34,
            planner_api_base_url: String::new(),
            ark_api_key_input: String::new(),
            auth_key_input: String::new(),
            auth_api_key_input: String::new(),
            selected_trace_index: None,
            cached_screenshot_key: String::new(),
            cached_screenshot: None,
            report_text: String::new(),
            log_tail_file: String::new(),
            log_tail_text: String::new(),
            self_test_summary: String::new(),
            controller_status_text: String::new(),
            notification_result: String::new(),
            notification_published: false,
            notification_event_id: String::new(),
            module_settings_feedback: String::new(),
            redact_sensitive_output: true,
        }
    }
}

impl Page {
    /// Renders the Doubao Computer Use surface and optionally emits a command for the host.
    pub fn show(&mut self, ui: &mut Ui<'_>, snapshot: &Value) -> Option<(String, Value)> {
        let busy = snapshot.get("_busy").and_then(Value::as_bool).unwrap_or(false);
        let error = snapshot
            .get("_error")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty());
        let last_command = snapshot.get("_command").and_then(Value::as_str);

        self.ingest_snapshot(snapshot, last_command);

        let mut emitted: Option<(String, Value)> = None;
        // Safe read-only local query on initial empty snapshot (no network, no writes).
        if !self.initial_query_sent
            && !busy
            && error.is_none()
            && self.cached_status.is_none()
            && last_command.is_none()
        {
            self.initial_query_sent = true;
            emitted = Some(("doubao-agent.snapshot.local".to_string(), json!({})));
        }

        let snapshot_data = self.cached_status.as_ref().unwrap_or(snapshot).clone();
        let source = &snapshot_data;
        let has_snapshot = source.get("services").is_some();
        let runtime_installed = source
            .get("runtimeInstalled")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let runtime_root = source
            .get("runtimeRoot")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("待读取");
        let runtime_source = source
            .get("runtimeSource")
            .and_then(Value::as_str)
            .unwrap_or("");
        let runtime_protected = source
            .get("runtimeProtected")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let bundled_python_home = source
            .get("bundledPythonHome")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty());
        let python_executable = source
            .get("pythonExecutable")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty());
        let python_path_valid = source
            .get("pythonPathValid")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let python_path_detail = source
            .get("pythonPathDetail")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("");
        let secret_configured = source
            .get("secretConfigured")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let all_online = source
            .get("allServicesOnline")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let any_online = source
            .get("anyServiceOnline")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let has_owned = source
            .get("hasOwnedProcesses")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let restart_exhausted = source
            .get("restartExhausted")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let task_running = source
            .get("taskRunning")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let security_safe = source
            .get("security")
            .and_then(|s| s.get("isSafe"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let security_checked = source
            .get("security")
            .and_then(|s| s.get("inspectionAvailable"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let security_detail = source
            .get("security")
            .and_then(|s| s.get("detail"))
            .and_then(Value::as_str)
            .unwrap_or("尚未读取本机服务端口状态。");
        let online_count = source
            .get("onlineServiceCount")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let total_services = source
            .get("services")
            .and_then(Value::as_array)
            .map(|a| a.len())
            .unwrap_or(3);
        let raw_checked_at = source
            .get("checkedAt")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let has_checked_once = raw_checked_at.is_some();
        let checked_at = raw_checked_at.unwrap_or("尚未探测");
        let action_message = snapshot
            .get("actionMessage")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let has_action_error = snapshot
            .get("hasActionError")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let banner = compute_runtime_banner(RuntimeBannerInput {
            has_snapshot,
            busy,
            runtime_installed,
            secret_configured,
            all_online,
            any_online,
            restart_exhausted,
            security_safe,
            security_checked,
            has_checked_once,
            security_detail,
            python_path_detail,
        });
        let can_start =
            can_one_click_start(runtime_installed, any_online, busy, task_running);
        let primary_start_label = if restart_exhausted
            || has_action_error
            || (has_checked_once && !security_safe)
        {
            "重试启动"
        } else {
            "启动本地服务"
        };
        let can_stop = has_owned && !busy && !task_running;
        let can_restart = runtime_installed && security_safe && has_owned && !busy && !task_running;
        let tool_online = source
            .get("services")
            .and_then(Value::as_array)
            .and_then(|arr| arr.iter().find(|s| s.get("id").and_then(Value::as_str) == Some("tool")))
            .and_then(|s| s.get("isOnline"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let can_run_task = runtime_installed
            && secret_configured
            && security_safe
            && !busy
            && !task_running
            && !self.selected_model.trim().is_empty()
            && !self.instruction.trim().is_empty()
            && (all_online || self.auto_start_enabled);
        let can_use_overlay = runtime_installed
            && secret_configured
            && security_safe
            && !busy
            && !task_running
            && tool_online;

        let t = ui.theme();
        ui.scroll().w_fill().h_fill().children(|ui| {
            ui.column().w_fill().p(16).gap(12).children(|ui| {
                // Compact runtime control card (no global navigation or title header).
                ui.card().gap(8).children(|ui| {
                    ui.row()
                        .w_fill()
                        .justify_between()
                        .items_center()
                        .gap(12)
                        .flex_wrap()
                        .children(|ui| {
                            ui.column().gap(4).children(|ui| {
                                ui.row().gap(8).items_center().flex_wrap().children(|ui| {
                                    ui.badge(banner.status_text).tone(banner.status_tone);
                                    ui.badge(format!("{online_count} / {total_services} 在线"))
                                        .tone(if all_online {
                                            Tone::Success
                                        } else {
                                            Tone::Neutral
                                        });
                                    if busy || task_running {
                                        ui.spinner().size(t.font_size);
                                        ui.text(if task_running {
                                            "任务执行中…"
                                        } else {
                                            "处理中…"
                                        })
                                        .text_sm()
                                        .muted();
                                    }
                                });
                                ui.text(banner.status_detail).text_sm().muted();
                                ui.text(format!("上次探测：{checked_at}")).text_sm().muted();
                            });

                            ui.flow().gap(8).children(|ui| {
                                if ui
                                    .button(if has_checked_once && !security_safe {
                                        "重试检查"
                                    } else {
                                        "刷新状态"
                                    })
                                    .icon(IconName::Refresh)
                                    .outline()
                                    .disabled(busy || task_running)
                                    .clicked()
                                {
                                    emitted = Some(("doubao-agent.refresh".to_string(), json!({})));
                                }
                                if !runtime_installed {
                                    if ui
                                        .button("重新检查")
                                        .primary()
                                        .disabled(busy || task_running)
                                        .clicked()
                                    {
                                        emitted =
                                            Some(("doubao-agent.refresh".to_string(), json!({})));
                                    }
                                } else if ui
                                    .button(primary_start_label)
                                    .primary()
                                    .disabled(!can_start)
                                    .clicked()
                                {
                                    emitted = Some((
                                        "doubao-agent.runtime.start".to_string(),
                                        json!({ "userApproved": true }),
                                    ));
                                }
                                if ui
                                    .button("停止")
                                    .outline()
                                    .disabled(!can_stop)
                                    .clicked()
                                {
                                    self.pending_task_approval = false;
                                    emitted = Some((
                                        "doubao-agent.runtime.stop".to_string(),
                                        json!({ "userApproved": true }),
                                    ));
                                }
                                if ui
                                    .button("重新启动")
                                    .outline()
                                    .disabled(!can_restart)
                                    .clicked()
                                {
                                    self.pending_task_approval = false;
                                    emitted = Some((
                                        "doubao-agent.runtime.restart".to_string(),
                                        json!({ "userApproved": true }),
                                    ));
                                }
                            });
                        });
                });

                if let Some(err) = error {
                    ui.alert(err).danger().title("操作失败");
                } else if let Some(msg) = action_message {
                    if has_action_error {
                        ui.alert(msg).warning();
                    } else {
                        ui.alert(msg).success();
                    }
                }

                if has_snapshot && !runtime_installed {
                    ui.alert("当前还无法直接启动本地运行环境。可先在下方查看并保存本地设置，点击“重新检查”再次识别随附组件。")
                        .warning();
                    ui.flow().gap(8).children(|ui| {
                        if ui
                            .button("重新检查")
                            .small()
                            .outline()
                            .disabled(busy || task_running)
                            .clicked()
                        {
                            emitted = Some(("doubao-agent.refresh".to_string(), json!({})));
                        }
                        if ui.button("查看本地设置").small().outline().clicked() {
                            self.active_tab = 2;
                        }
                    });
                }
                if has_snapshot && !secret_configured {
                    ui.alert("尚未填写模型密钥。可先一键启动本地服务或调整下方本地设置；执行任务前请在“连接与密钥”填写 ARK_API_KEY（已保存密钥不会回显）。")
                        .warning();
                    ui.flow().gap(8).children(|ui| {
                        if ui.button("配置模型密钥").small().outline().clicked() {
                            self.active_tab = 2;
                        }
                    });
                }

                if has_snapshot && !all_online {
                    let cfg = source.get("configuration");
                    let auth_configured = cfg
                        .and_then(|c| c.get("authKeyConfigured"))
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let settings_path = cfg
                        .and_then(|c| c.get("settingsFilePath"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or("用户数据目录/settings.json");
                    let source_label = runtime_source_label(runtime_source);
                    let python_summary = format_python_summary(
                        python_executable,
                        bundled_python_home,
                        python_path_valid,
                        python_path_detail,
                        runtime_protected,
                    );
                    let api_base = if self.planner_api_base_url.trim().is_empty() {
                        crate::constants::DEFAULT_PLANNER_API_BASE_URL
                    } else {
                        self.planner_api_base_url.trim()
                    };
                    ui.card().gap(8).children(|ui| {
                        ui.row()
                            .w_fill()
                            .justify_between()
                            .items_center()
                            .gap(8)
                            .flex_wrap()
                            .children(|ui| {
                                ui.text("本地运行与常用设置").font_semibold();
                                ui.flow().gap(8).children(|ui| {
                                    if ui.button("连接与密钥").small().outline().clicked() {
                                        self.active_tab = 2;
                                    }
                                    if ui.button("服务与端口").small().outline().clicked() {
                                        self.active_tab = 1;
                                    }
                                });
                            });
                        ui.description_list().children(|list| {
                            list.item("运行目录")
                                .text(format!("{runtime_root}（{source_label}）"));
                            list.item("Python 环境").text(python_summary);
                            list.item("本地地址")
                                .text("127.0.0.1:38189 / 38102 / 38080（仅本机回环，无需管理员权限）");
                            list.item("模型接口").text(api_base);
                            list.item("密钥状态").text(format!(
                                "ARK_API_KEY：{}；本地鉴权：{}",
                                if secret_configured { "已配置" } else { "待填写" },
                                if auth_configured { "已配置" } else { "默认继承" }
                            ));
                            list.item("偏好文件").text(settings_path);
                        });
                    });
                }

                ui.tabs(&mut self.active_tab, &TABS).line();

                match self.active_tab {
                    0 => {
                        if let Some(cmd) =
                            self.show_task_tab(ui, &snapshot_data, busy, task_running, can_run_task)
                        {
                            emitted = Some(cmd);
                        }
                    }
                    1 => {
                        if let Some(cmd) =
                            self.show_services_tab(ui, &snapshot_data, busy, can_use_overlay)
                        {
                            emitted = Some(cmd);
                        }
                    }
                    2 => {
                        if let Some(cmd) =
                            self.show_settings_tab(ui, &snapshot_data, busy, task_running, secret_configured)
                        {
                            emitted = Some(cmd);
                        }
                    }
                    _ => {
                        if let Some(cmd) = self.show_logs_tab(ui, &snapshot_data, busy) {
                            emitted = Some(cmd);
                        }
                    }
                }
            });
        });

        emitted
    }

    fn ingest_snapshot(&mut self, snapshot: &Value, last_command: Option<&str>) {
        if let Some(text) = snapshot.get("text").and_then(Value::as_str)
            && last_command == Some("doubao-agent.report.get")
        {
            self.report_text = text.to_string();
        }
        if last_command == Some("doubao-agent.logs.tail")
            && let Some(content) = snapshot.get("content").and_then(Value::as_str)
        {
            self.log_tail_file = snapshot
                .get("file")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            self.log_tail_text = content.to_string();
        }
        if last_command == Some("doubao-agent.self-test")
            && snapshot.get("settingsSchema").is_some()
        {
            self.self_test_summary =
                serde_json::to_string_pretty(snapshot).unwrap_or_default();
        }
        if last_command == Some("doubao-agent.controller.status")
            && snapshot.get("unitId").is_some()
        {
            self.controller_status_text =
                serde_json::to_string_pretty(snapshot).unwrap_or_default();
        }
        if last_command == Some("doubao-agent.notification.test")
            && let Some(msg) = snapshot.get("message").and_then(Value::as_str)
        {
            self.notification_result = msg.to_string();
            self.notification_published = snapshot
                .get("published")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            self.notification_event_id = snapshot
                .get("eventId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
        }
        if last_command == Some("doubao-agent.module.settings.apply")
            && let Some(values) = snapshot.get("values")
            && let Some(redact) = values.get("redactSensitiveOutput").and_then(Value::as_bool)
        {
            self.redact_sensitive_output = redact;
            self.module_settings_feedback = "模块脱敏设置已应用并保存。".to_string();
            if let Some(cached) = self.cached_status.as_mut()
                && let Some(map) = cached.as_object_mut()
            {
                map.insert("moduleSettings".to_string(), values.clone());
            }
        }

        if snapshot.get("services").is_some() {
            let rev = snapshot.get("revision").and_then(Value::as_u64).unwrap_or(0);
            let is_initial = self.synced_revision.is_none();
            let rev_changed = self.synced_revision != Some(rev);
            let should_rehydrate_session = is_initial
                || (rev_changed
                    && matches!(
                        last_command,
                        Some(
                            "doubao-agent.session.save"
                                | "doubao-agent.config.save"
                                | "doubao-agent.snapshot.local"
                        )
                    ));
            if snapshot
                .get("taskRunning")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                self.pending_task_approval = false;
            }
            if is_initial || rev_changed {
                if should_rehydrate_session && let Some(session) = snapshot.get("session") {
                    self.selected_model = session
                        .get("selectedModelName")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    self.instruction = session
                        .get("instruction")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    self.system_prompt = session
                        .get("systemPrompt")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    self.show_system_prompt = session
                        .get("showSystemPrompt")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let saved_auto_start = session
                        .get("autoStartEnabled")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    self.auto_start_enabled = saved_auto_start;
                    self.persisted_auto_start = saved_auto_start;
                    self.pending_auto_start_approval = false;
                    self.overlay_x = session
                        .get("overlayX")
                        .and_then(Value::as_i64)
                        .unwrap_or(0) as i32;
                    self.overlay_y = session
                        .get("overlayY")
                        .and_then(Value::as_i64)
                        .unwrap_or(0) as i32;
                    self.overlay_duration_ms = session
                        .get("overlayDurationMs")
                        .and_then(Value::as_i64)
                        .unwrap_or(DEFAULT_OVERLAY_DURATION_MS as i64)
                        as i32;
                    self.overlay_radius = session
                        .get("overlayRadius")
                        .and_then(Value::as_i64)
                        .unwrap_or(34) as i32;
                    self.planner_api_base_url = session
                        .get("plannerApiBaseUrl")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                }
                if let Some(ms) = snapshot.get("moduleSettings")
                    && let Some(redact) = ms.get("redactSensitiveOutput").and_then(Value::as_bool)
                {
                    self.redact_sensitive_output = redact;
                }
                self.synced_revision = Some(rev);
            }

            let data_url = snapshot
                .get("latestScreenshotDataUrl")
                .and_then(Value::as_str)
                .unwrap_or("");
            if data_url.is_empty() {
                self.cached_screenshot_key.clear();
                self.cached_screenshot = None;
            } else if data_url != self.cached_screenshot_key {
                self.cached_screenshot = decode_png_data_url(data_url);
                self.cached_screenshot_key = data_url.to_string();
            }

            self.cached_status = Some(snapshot.clone());
        }
    }

    fn show_task_tab(
        &mut self,
        ui: &mut Ui<'_>,
        source: &Value,
        busy: bool,
        task_running: bool,
        can_run_task: bool,
    ) -> Option<(String, Value)> {
        let mut emitted = None;
        let screenshot_count = source
            .get("screenshotCount")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let action_count = source
            .get("actionCount")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let grounding_count = source
            .get("groundingCount")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let duration_secs = source
            .get("taskDurationSecs")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let has_report = source
            .get("hasRunReport")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let model_options: Vec<(String, String)> = source
            .get("models")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|m| {
                        let name = m.get("name").and_then(Value::as_str)?;
                        let display = m
                            .get("displayName")
                            .and_then(Value::as_str)
                            .unwrap_or(name);
                        Some((name.to_string(), display.to_string()))
                    })
                    .collect()
            })
            .unwrap_or_default();

        if self.selected_model.is_empty()
            && let Some((first_name, _)) = model_options.first()
        {
            self.selected_model = first_name.clone();
        }

        ui.grid_cols(4).gap(10).children(|ui| {
            metric_tile(ui, "截图", screenshot_count.to_string());
            metric_tile(ui, "动作", action_count.to_string());
            metric_tile(ui, "Grounding", grounding_count.to_string());
            metric_tile(ui, "用时", format!("{duration_secs} 秒"));
        });

        let traces: Vec<Value> = source
            .get("trace")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if self.selected_trace_index.is_none() && !traces.is_empty() {
            self.selected_trace_index = Some(0);
        }
        if let Some(idx) = self.selected_trace_index
            && idx >= traces.len()
        {
            self.selected_trace_index = if traces.is_empty() { None } else { Some(0) };
        }

        ui.grid(320).gap(12).children(|ui| {
            // Left: Task composer
            ui.card().gap(10).children(|ui| {
                ui.text("运行任务").font_semibold();
                ui.field("模型").children(|ui| {
                    if !model_options.is_empty() {
                        ui.select(&mut self.selected_model, &model_options).w_fill();
                    } else {
                        ui.text("尚未获取模型列表").text_sm().muted();
                    }
                });
                ui.field("任务描述").children(|ui| {
                    ui.textarea(&mut self.instruction)
                        .placeholder("描述你希望代理在电脑上完成的操作")
                        .multiline(4)
                        .max_length(MAX_INSTRUCTION_CHARS);
                });
                ui.checkbox(&mut self.auto_start_enabled, "打开时自动启动本地服务（需显式保存）");
                ui.collapsible("高级指令")
                    .open(&mut self.show_system_prompt)
                    .children(|ui| {
                        ui.textarea(&mut self.system_prompt)
                            .multiline(4)
                            .max_length(MAX_SYSTEM_PROMPT_CHARS);
                    });

                ui.flow().gap(8).children(|ui| {
                    if ui
                        .button("运行任务")
                        .primary()
                        .disabled(!can_run_task)
                        .clicked()
                    {
                        self.pending_task_approval = true;
                    }
                    if ui
                        .button("停止任务")
                        .danger()
                        .disabled(!task_running)
                        .clicked()
                    {
                        self.pending_task_approval = false;
                        emitted = Some(("doubao-agent.task.stop".to_string(), json!({})));
                    }
                    if ui
                        .button("清空记录")
                        .outline()
                        .disabled(traces.is_empty() && self.cached_screenshot.is_none())
                        .clicked()
                    {
                        self.report_text.clear();
                        self.selected_trace_index = None;
                        self.pending_task_approval = false;
                        emitted = Some(("doubao-agent.trace.clear".to_string(), json!({})));
                    }
                    if ui
                        .button("保存偏好")
                        .outline()
                        .disabled(busy)
                        .clicked()
                    {
                        if self.auto_start_enabled && !self.persisted_auto_start {
                            self.pending_auto_start_approval = true;
                        } else {
                            self.pending_auto_start_approval = false;
                            emitted = Some((
                                "doubao-agent.session.save".to_string(),
                                json!({
                                    "autoStartEnabled": self.auto_start_enabled,
                                    "selectedModelName": self.selected_model,
                                    "instruction": self.instruction,
                                    "systemPrompt": self.system_prompt,
                                    "showSystemPrompt": self.show_system_prompt,
                                    "overlayX": self.overlay_x,
                                    "overlayY": self.overlay_y,
                                    "overlayDurationMs": self.overlay_duration_ms,
                                    "overlayRadius": self.overlay_radius,
                                    "plannerApiBaseUrl": self.planner_api_base_url,
                                }),
                            ));
                        }
                    }
                    if ui
                        .button("加载报告")
                        .ghost()
                        .disabled(!has_report || busy)
                        .clicked()
                    {
                        emitted = Some(("doubao-agent.report.get".to_string(), json!({})));
                    }
                });

                if self.pending_task_approval && can_run_task {
                    ui.card().gap(8).children(|ui| {
                        ui.badge("等待明确确认").tone(Tone::Warning);
                        ui.text(format!("即将使用模型 {} 观察屏幕并执行本机任务。遇到账户、安全、支付、验证码、删除或安装器确认时将请求用户介入。", self.selected_model))
                            .text_sm();
                        ui.flow().gap(8).children(|ui| {
                            if ui
                                .button("确认执行")
                                .primary()
                                .disabled(busy)
                                .clicked()
                            {
                                self.pending_task_approval = false;
                                emitted = Some((
                                    "doubao-agent.task.run".to_string(),
                                    json!({
                                        "instruction": self.instruction,
                                        "modelName": self.selected_model,
                                        "systemPrompt": self.system_prompt,
                                        "userApproved": true,
                                    }),
                                ));
                            }
                            if ui.button("取消").outline().clicked() {
                                self.pending_task_approval = false;
                            }
                        });
                    });
                }

                if self.pending_auto_start_approval {
                    ui.card().gap(8).children(|ui| {
                        ui.badge("确认自动启动").tone(Tone::Warning);
                        ui.text("启用后，在执行任务且本地服务未就绪时将允许自动启动受控运行时。")
                            .text_sm();
                        ui.flow().gap(8).children(|ui| {
                            if ui
                                .button("确认启用并保存")
                                .primary()
                                .disabled(busy)
                                .clicked()
                            {
                                self.pending_auto_start_approval = false;
                                emitted = Some((
                                    "doubao-agent.session.save".to_string(),
                                    json!({
                                        "autoStartEnabled": true,
                                        "selectedModelName": self.selected_model,
                                        "instruction": self.instruction,
                                        "systemPrompt": self.system_prompt,
                                        "showSystemPrompt": self.show_system_prompt,
                                        "overlayX": self.overlay_x,
                                        "overlayY": self.overlay_y,
                                        "overlayDurationMs": self.overlay_duration_ms,
                                        "overlayRadius": self.overlay_radius,
                                        "plannerApiBaseUrl": self.planner_api_base_url,
                                        "userApproved": true,
                                    }),
                                ));
                            }
                            if ui.button("取消").outline().clicked() {
                                self.pending_auto_start_approval = false;
                                self.auto_start_enabled = self.persisted_auto_start;
                            }
                        });
                    });
                }

                if !self.report_text.is_empty() {
                    ui.separator();
                    ui.row().w_fill().justify_between().items_center().children(|ui| {
                        ui.text("任务报告").font_semibold();
                        if ui.button("复制报告").small().outline().clicked() {
                            ui.copy_text(&self.report_text);
                        }
                    });
                    let mut report_ro = self.report_text.clone();
                    ui.textarea(&mut report_ro)
                        .multiline(6)
                        .mono()
                        .no_wrap()
                        .read_only();
                }
            });

            // Right: Screenshot preview + Trace list & detail
            ui.column().w_fill().gap(12).children(|ui| {
                ui.card().gap(8).children(|ui| {
                    ui.text("截图预览").font_semibold();
                    if let Some(bmp) = &self.cached_screenshot {
                        ui.image(bmp).size(320, 220);
                    } else {
                        ui.column()
                            .w_fill()
                            .h(140)
                            .bg_muted()
                            .rounded_md()
                            .center()
                            .gap(4)
                            .children(|ui| {
                                ui.text("等待画面").font_medium();
                                ui.text("运行任务后显示最新截图").text_sm().muted();
                            });
                    }
                });

                ui.card().gap(8).children(|ui| {
                    ui.text("运行记录").font_semibold();
                    if traces.is_empty() {
                        ui.text("等待任务提交。").text_sm().muted();
                    } else {
                        ui.scroll().w_fill().h(200).gap(4).children(|ui| {
                            for (idx, item) in traces.iter().enumerate() {
                                let title = item
                                    .get("title")
                                    .and_then(Value::as_str)
                                    .unwrap_or("运行消息");
                                let time = item
                                    .get("receivedAt")
                                    .and_then(Value::as_str)
                                    .unwrap_or("");
                                let is_error = item
                                    .get("isError")
                                    .and_then(Value::as_bool)
                                    .unwrap_or(false);
                                let selected = self.selected_trace_index == Some(idx);
                                ui.key(idx, |ui| {
                                    let btn_label = if is_error {
                                        format!("[异常] {title}")
                                    } else {
                                        title.to_string()
                                    };
                                    let clicked = ui
                                        .row()
                                        .w_fill()
                                        .justify_between()
                                        .items_center()
                                        .gap(8)
                                        .children(|ui| {
                                            let b = if selected {
                                                ui.button(&btn_label).primary().small().w_fill()
                                            } else {
                                                ui.button(&btn_label).ghost().small().w_fill()
                                            };
                                            let c = b.clicked();
                                            let short_time = time.get(11..19).unwrap_or(time);
                                            ui.text(short_time).text_sm().muted();
                                            c
                                        });
                                    if clicked {
                                        self.selected_trace_index = Some(idx);
                                    }
                                });
                            }
                        });

                        if let Some(sel) = self
                            .selected_trace_index
                            .and_then(|idx| traces.get(idx))
                        {
                            ui.separator();
                            let detail_text = sel
                                .get("detail")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                                .unwrap_or("这条记录没有附加说明");
                            let mut detail_ro = detail_text.to_string();
                            ui.text("记录详情").text_sm().font_semibold();
                            ui.textarea(&mut detail_ro).multiline(4).read_only();
                            let raw_json = sel
                                .get("rawJson")
                                .and_then(Value::as_str)
                                .unwrap_or("{}");
                            ui.collapsible("原始数据").children(|ui| {
                                let mut raw_ro = raw_json.to_string();
                                ui.textarea(&mut raw_ro)
                                    .multiline(6)
                                    .mono()
                                    .no_wrap()
                                    .read_only();
                            });
                        }
                    }
                });
            });
        });

        emitted
    }

    fn show_services_tab(
        &mut self,
        ui: &mut Ui<'_>,
        source: &Value,
        busy: bool,
        can_use_overlay: bool,
    ) -> Option<(String, Value)> {
        let mut emitted = None;
        ui.grid(300).gap(12).children(|ui| {
            ui.card().gap(10).children(|ui| {
                ui.row().w_fill().justify_between().items_center().children(|ui| {
                    ui.text("本地服务与端口").font_semibold();
                    if ui
                        .button("检查端口状态")
                        .small()
                        .outline()
                        .disabled(busy)
                        .clicked()
                    {
                        emitted = Some(("doubao-agent.runtime.inspect".to_string(), json!({})));
                    }
                });
                if let Some(services) = source.get("services").and_then(Value::as_array) {
                    for service in services {
                        let name = service
                            .get("displayName")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let endpoint = service
                            .get("endpoint")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let online = service
                            .get("isOnline")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        let detail = service
                            .get("detail")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        ui.row().w_fill().justify_between().items_center().gap(8).children(|ui| {
                            ui.column().gap(2).children(|ui| {
                                ui.text(name).font_medium();
                                ui.text(endpoint).text_sm().mono().muted();
                            });
                            ui.column().items_end().gap(2).children(|ui| {
                                ui.badge(if online { "已连接" } else { "未连接" }).tone(
                                    if online {
                                        Tone::Success
                                    } else {
                                        Tone::Neutral
                                    },
                                );
                                ui.text(detail).text_sm().muted();
                            });
                        });
                        ui.separator();
                    }
                }

                let listeners = source
                    .get("security")
                    .and_then(|s| s.get("listeners"))
                    .and_then(Value::as_array);
                if let Some(list) = listeners
                    && !list.is_empty()
                {
                    ui.text("监听进程").text_sm().font_semibold();
                    for l in list {
                        let addr = l.get("address").and_then(Value::as_str).unwrap_or("");
                        let port = l.get("port").and_then(Value::as_u64).unwrap_or(0);
                        let pid = l.get("processId").and_then(Value::as_u64).unwrap_or(0);
                        ui.text(format!("{addr}:{port} / PID {pid}"))
                            .text_sm()
                            .mono()
                            .muted();
                    }
                }

                ui.row().w_fill().justify_between().items_center().children(|ui| {
                    let unit = source
                        .get("controllerUnitId")
                        .and_then(Value::as_str)
                        .unwrap_or("doubao-agent.controller.service");
                    ui.text(unit).text_sm().mono().muted();
                    if ui
                        .button("查询控制服务")
                        .small()
                        .outline()
                        .disabled(busy)
                        .clicked()
                    {
                        emitted = Some(("doubao-agent.controller.status".to_string(), json!({})));
                    }
                });
                if !self.controller_status_text.is_empty() {
                    let mut text_ro = self.controller_status_text.clone();
                    ui.textarea(&mut text_ro)
                        .multiline(5)
                        .mono()
                        .no_wrap()
                        .read_only();
                }
            });

            ui.card().gap(10).children(|ui| {
                ui.text("屏幕标记调试（Overlay）").font_semibold();
                let overlay = source.get("overlay");
                let running = overlay
                    .and_then(|o| o.get("isRunning"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let visible = overlay
                    .and_then(|o| o.get("isVisible"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let ready = overlay
                    .and_then(|o| o.get("isReady"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let method = overlay
                    .and_then(|o| o.get("exclusionMethod"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("未报告");
                ui.description_list().children(|list| {
                    list.item("状态").text(if visible {
                        "正在显示"
                    } else if running && ready {
                        "已就绪"
                    } else if running {
                        "正在启动"
                    } else {
                        "未运行"
                    });
                    list.item("捕获排除").text(method);
                });

                ui.grid_cols(2).gap(8).children(|ui| {
                    ui.field("X 坐标").children(|ui| {
                        ui.number_input(&mut self.overlay_x, 0..=32768).w_fill();
                    });
                    ui.field("Y 坐标").children(|ui| {
                        ui.number_input(&mut self.overlay_y, 0..=32768).w_fill();
                    });
                    ui.field("持续时间（毫秒）").children(|ui| {
                        ui.number_input(
                            &mut self.overlay_duration_ms,
                            MIN_OVERLAY_DURATION_MS..=MAX_OVERLAY_DURATION_MS,
                        )
                        .w_fill();
                    });
                    ui.field("标记半径").children(|ui| {
                        ui.number_input(
                            &mut self.overlay_radius,
                            MIN_OVERLAY_RADIUS..=MAX_OVERLAY_RADIUS,
                        )
                        .w_fill();
                    });
                });

                ui.flow().gap(8).children(|ui| {
                    let overlay_args = |cmd: &str, x: i32, y: i32, d: i32, r: i32| {
                        json!({
                            "command": cmd,
                            "x": x,
                            "y": y,
                            "durationMs": d,
                            "radius": r,
                            "userApproved": true,
                        })
                    };
                    if ui
                        .button("显示标记")
                        .primary()
                        .disabled(!can_use_overlay)
                        .clicked()
                    {
                        emitted = Some((
                            "doubao-agent.overlay.action".to_string(),
                            overlay_args(
                                "show",
                                self.overlay_x,
                                self.overlay_y,
                                self.overlay_duration_ms,
                                self.overlay_radius,
                            ),
                        ));
                    }
                    if ui
                        .button("隐藏标记")
                        .outline()
                        .disabled(!can_use_overlay)
                        .clicked()
                    {
                        emitted = Some((
                            "doubao-agent.overlay.action".to_string(),
                            overlay_args(
                                "hide",
                                self.overlay_x,
                                self.overlay_y,
                                self.overlay_duration_ms,
                                self.overlay_radius,
                            ),
                        ));
                    }
                    if ui
                        .button("自检")
                        .outline()
                        .disabled(!can_use_overlay)
                        .clicked()
                    {
                        emitted = Some((
                            "doubao-agent.overlay.action".to_string(),
                            overlay_args(
                                "self-test",
                                self.overlay_x,
                                self.overlay_y,
                                self.overlay_duration_ms,
                                self.overlay_radius,
                            ),
                        ));
                    }
                    if ui
                        .button("刷新标记状态")
                        .ghost()
                        .disabled(busy)
                        .clicked()
                    {
                        emitted = Some((
                            "doubao-agent.overlay.action".to_string(),
                            json!({ "command": "status" }),
                        ));
                    }
                });
            });
        });
        emitted
    }

    fn show_settings_tab(
        &mut self,
        ui: &mut Ui<'_>,
        source: &Value,
        busy: bool,
        task_running: bool,
        ark_configured: bool,
    ) -> Option<(String, Value)> {
        let mut emitted = None;
        let cfg = source.get("configuration");
        let auth_configured = cfg
            .and_then(|c| c.get("authKeyConfigured"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let auth_api_configured = cfg
            .and_then(|c| c.get("authApiKeyConfigured"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let secret_path = cfg
            .and_then(|c| c.get("secretFilePath"))
            .and_then(Value::as_str)
            .unwrap_or("—");
        let runtime_root = source
            .get("runtimeRoot")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("—");
        let runtime_protected = source
            .get("runtimeProtected")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let python_summary = format_python_summary(
            source
                .get("pythonExecutable")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty()),
            source
                .get("bundledPythonHome")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty()),
            source
                .get("pythonPathValid")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            source
                .get("pythonPathDetail")
                .and_then(Value::as_str)
                .unwrap_or(""),
            runtime_protected,
        );

        ui.grid(320).gap(12).children(|ui| {
            ui.card().gap(10).children(|ui| {
                ui.text("连接与密钥").font_semibold();
                ui.text("密钥保存在隔离数据目录的私有环境文件中。留空保留已有值，页面永远不会回显已保存密钥。")
                    .text_sm()
                    .muted();

                ui.field(format!(
                    "ARK_API_KEY（{}）",
                    if ark_configured { "已配置" } else { "未配置" }
                ))
                .children(|ui| {
                    ui.text_input(&mut self.ark_api_key_input)
                        .password()
                        .revealable()
                        .max_length(MAX_SECRET_CHARS)
                        .placeholder("输入新密钥；留空保留");
                });
                ui.field(format!(
                    "AUTH_KEY · Tool Server（{}）",
                    if auth_configured { "已配置" } else { "未配置" }
                ))
                .children(|ui| {
                    ui.text_input(&mut self.auth_key_input)
                        .password()
                        .revealable()
                        .max_length(MAX_SECRET_CHARS)
                        .placeholder("输入新密钥；留空保留");
                });
                ui.field(format!(
                    "AUTH_API_KEY · MCP Server（{}）",
                    if auth_api_configured { "已配置" } else { "未配置" }
                ))
                .children(|ui| {
                    ui.text_input(&mut self.auth_api_key_input)
                        .password()
                        .revealable()
                        .max_length(MAX_SECRET_CHARS)
                        .placeholder("输入新密钥；留空保留");
                });
                ui.field("模型 API Base URL").children(|ui| {
                    ui.text_input(&mut self.planner_api_base_url)
                        .placeholder("https://ark.cn-beijing.volces.com/api/v3")
                        .max_length(2048);
                });
                ui.text(format!("运行目录：{runtime_root}"))
                    .text_sm()
                    .mono()
                    .muted();
                ui.text(format!("Python 环境：{python_summary}"))
                    .text_sm()
                    .muted();
                ui.text(format!("密钥文件：{secret_path}"))
                    .text_sm()
                    .mono()
                    .muted();

                ui.flow().gap(8).children(|ui| {
                    if ui
                        .button("保存并应用")
                        .primary()
                        .disabled(busy || task_running)
                        .clicked()
                    {
                        let payload = json!({
                            "arkApiKey": self.ark_api_key_input,
                            "authKey": self.auth_key_input,
                            "authApiKey": self.auth_api_key_input,
                            "plannerApiBaseUrl": self.planner_api_base_url,
                            "restartIfOwned": true,
                            "userApproved": true,
                        });
                        // Clear plaintext secrets from UI memory immediately upon submit.
                        self.ark_api_key_input.clear();
                        self.auth_key_input.clear();
                        self.auth_api_key_input.clear();
                        emitted = Some(("doubao-agent.config.save".to_string(), payload));
                    }
                    if ui
                        .button("测试连接")
                        .outline()
                        .disabled(busy || task_running || !ark_configured)
                        .clicked()
                    {
                        emitted = Some(("doubao-agent.config.test".to_string(), json!({})));
                    }
                });
            });

            ui.card().gap(10).children(|ui| {
                ui.text("固定本地端点策略（只读）").font_semibold();
                ui.description_list().children(|list| {
                    list.item("Planner").text("http://127.0.0.1:38189/health");
                    list.item("Tool Server").text("http://127.0.0.1:38102/config");
                    list.item("MCP Server").text("http://127.0.0.1:38080/sse");
                });
                ui.separator();
                ui.checkbox(&mut self.redact_sensitive_output, "对敏感输出执行脱敏");
                if ui
                    .button("应用模块脱敏设置")
                    .outline()
                    .disabled(busy)
                    .clicked()
                {
                    emitted = Some((
                        "doubao-agent.module.settings.apply".to_string(),
                        json!({
                            "values": {
                                "redactSensitiveOutput": self.redact_sensitive_output,
                            }
                        }),
                    ));
                }
                if !self.module_settings_feedback.is_empty() {
                    ui.alert(&self.module_settings_feedback).success();
                }
            });
        });

        emitted
    }

    fn show_logs_tab(
        &mut self,
        ui: &mut Ui<'_>,
        source: &Value,
        busy: bool,
    ) -> Option<(String, Value)> {
        let mut emitted = None;
        ui.card().gap(10).children(|ui| {
            ui.row().w_fill().justify_between().items_center().flex_wrap().gap(8).children(|ui| {
                ui.text("受控进程与诊断").font_semibold();
                ui.flow().gap(8).children(|ui| {
                    if ui
                        .button("运行自检")
                        .outline()
                        .small()
                        .disabled(busy)
                        .clicked()
                    {
                        emitted = Some(("doubao-agent.self-test".to_string(), json!({})));
                    }
                    if ui
                        .button("刷新日志摘要")
                        .outline()
                        .small()
                        .disabled(busy)
                        .clicked()
                    {
                        emitted = Some(("doubao-agent.logs.summary".to_string(), json!({})));
                    }
                    if ui
                        .button("测试通知")
                        .ghost()
                        .small()
                        .disabled(busy)
                        .clicked()
                    {
                        emitted = Some(("doubao-agent.notification.test".to_string(), json!({})));
                    }
                });
            });

            if !self.notification_result.is_empty() {
                if self.notification_published {
                    ui.alert(&self.notification_result).success();
                } else {
                    ui.card().gap(6).children(|ui| {
                        ui.row().gap(8).items_center().flex_wrap().children(|ui| {
                            ui.badge("待宿主发布").tone(Tone::Neutral);
                            if !self.notification_event_id.is_empty() {
                                ui.text(&self.notification_event_id)
                                    .text_sm()
                                    .mono()
                                    .muted();
                            }
                        });
                        ui.text(&self.notification_result).text_sm();
                    });
                }
            }

            let processes = source
                .get("runtime")
                .and_then(|r| r.get("processes"))
                .and_then(Value::as_array);
            if let Some(list) = processes
                && !list.is_empty()
            {
                for proc_item in list {
                    let name = proc_item
                        .get("displayName")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let pid = proc_item
                        .get("processId")
                        .and_then(Value::as_u64)
                        .map(|p| format!("PID {p}"))
                        .unwrap_or_else(|| "PID —".to_string());
                    let port = proc_item
                        .get("port")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    let state_text = proc_item
                        .get("stateText")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    ui.row().w_fill().justify_between().gap(8).children(|ui| {
                        ui.text(name).font_medium();
                        ui.text(format!("{pid} · Port {port}")).text_sm().mono().muted();
                        ui.text(state_text).text_sm();
                    });
                }
            } else {
                ui.text("没有已通过身份验证的 MyPowerTools 进程。外部或旧启动链进程仅显示在服务监听状态中。")
                    .text_sm()
                    .muted();
            }

            if !self.self_test_summary.is_empty() {
                ui.separator();
                ui.text("最近自检结果").text_sm().font_semibold();
                let mut ro = self.self_test_summary.clone();
                ui.textarea(&mut ro)
                    .multiline(6)
                    .mono()
                    .no_wrap()
                    .read_only();
            }
        });

        ui.card().gap(10).children(|ui| {
            ui.text("最近日志").font_semibold();
            let logs = source.get("logs").and_then(Value::as_array);
            if let Some(list) = logs
                && !list.is_empty()
            {
                for entry in list {
                    let name = entry.get("name").and_then(Value::as_str).unwrap_or("");
                    let size = entry.get("sizeText").and_then(Value::as_str).unwrap_or("");
                    let updated = entry
                        .get("updatedAt")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    ui.row().w_fill().justify_between().items_center().gap(8).children(|ui| {
                        ui.text(name).mono().w_fill();
                        ui.text(size).text_sm().muted();
                        ui.text(updated).text_sm().muted();
                        if ui
                            .button("查看尾部")
                            .small()
                            .outline()
                            .disabled(busy)
                            .clicked()
                        {
                            emitted = Some((
                                "doubao-agent.logs.tail".to_string(),
                                json!({ "file": name, "lines": 120 }),
                            ));
                        }
                    });
                }
            } else {
                ui.text("运行时尚未生成日志。").text_sm().muted();
            }

            if !self.log_tail_text.is_empty() {
                ui.separator();
                ui.text(format!("日志尾部：{}", self.log_tail_file))
                    .text_sm()
                    .font_semibold();
                let mut ro = self.log_tail_text.clone();
                ui.textarea(&mut ro)
                    .multiline(8)
                    .mono()
                    .no_wrap()
                    .read_only();
            }

            if let Some(diag) = source
                .get("lastOperationDiagnostic")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                ui.collapsible("运行时诊断").children(|ui| {
                    let mut ro = diag.to_string();
                    ui.textarea(&mut ro).multiline(5).mono().read_only();
                });
            }
        });

        emitted
    }
}

struct RuntimeBannerInput<'a> {
    has_snapshot: bool,
    busy: bool,
    runtime_installed: bool,
    secret_configured: bool,
    all_online: bool,
    any_online: bool,
    restart_exhausted: bool,
    security_safe: bool,
    security_checked: bool,
    has_checked_once: bool,
    security_detail: &'a str,
    python_path_detail: &'a str,
}

struct RuntimeBanner<'a> {
    status_text: &'static str,
    status_tone: Tone,
    status_detail: &'a str,
}

fn can_one_click_start(
    runtime_installed: bool,
    any_online: bool,
    busy: bool,
    task_running: bool,
) -> bool {
    runtime_installed && !any_online && !busy && !task_running
}

fn compute_runtime_banner<'a>(input: RuntimeBannerInput<'a>) -> RuntimeBanner<'a> {
    if !input.has_snapshot {
        return RuntimeBanner {
            status_text: if input.busy { "读取中" } else { "等待查询" },
            status_tone: Tone::Neutral,
            status_detail: "正在读取本地设置与运行环境。",
        };
    }
    if input.has_checked_once && !input.security_safe {
        return RuntimeBanner {
            status_text: "端口待重试",
            status_tone: Tone::Warning,
            status_detail: input.security_detail,
        };
    }
    if !input.runtime_installed {
        return RuntimeBanner {
            status_text: "待准备环境",
            status_tone: Tone::Warning,
            status_detail: if !input.python_path_detail.is_empty() {
                input.python_path_detail
            } else {
                "随附运行组件尚未就绪，可点击“重新检查”重试，并在下方查看本地目录与设置。"
            },
        };
    }
    if input.all_online && input.secret_configured {
        return RuntimeBanner {
            status_text: "可以执行任务",
            status_tone: Tone::Success,
            status_detail: "Planner、Tool Server 与 MCP Server 均已连接。",
        };
    }
    if input.all_online {
        return RuntimeBanner {
            status_text: "等待填写密钥",
            status_tone: Tone::Warning,
            status_detail: "本地服务已连接，请在“连接与密钥”中填写 ARK_API_KEY。",
        };
    }
    if input.restart_exhausted {
        return RuntimeBanner {
            status_text: "需要手动重试",
            status_tone: Tone::Danger,
            status_detail: "自动恢复已停止，可点击“重试启动”手动恢复。",
        };
    }
    if input.any_online {
        return RuntimeBanner {
            status_text: "部分服务未连接",
            status_tone: Tone::Warning,
            status_detail: "当前仅部分本地服务在线，可点击“重新启动”恢复。",
        };
    }
    if !input.has_checked_once && !input.security_checked {
        return RuntimeBanner {
            status_text: "可一键启动",
            status_tone: Tone::Accent,
            status_detail: "已识别随附本地运行环境，点击“启动本地服务”即可完成检查并启动（无需管理员权限）。",
        };
    }
    RuntimeBanner {
        status_text: "服务已停止",
        status_tone: Tone::Neutral,
        status_detail: "点击“启动本地服务”即可在本地启动（无需管理员权限）。",
    }
}

fn runtime_source_label(source: &str) -> &'static str {
    match source {
        "bundled" => "随附目录（自动识别）",
        "data-root" => "用户数据目录",
        "env" => "环境变量指定",
        "custom" => "自定义目录",
        _ => "默认目录",
    }
}

fn format_python_summary(
    python_executable: Option<&str>,
    bundled_python_home: Option<&str>,
    python_path_valid: bool,
    python_path_detail: &str,
    runtime_protected: bool,
) -> String {
    let target = python_executable.or(bundled_python_home);
    let mut text = if let Some(path) = target {
        if python_path_valid {
            path.to_string()
        } else if !python_path_detail.is_empty() {
            format!("{path}（{python_path_detail}）")
        } else {
            format!("{path}（待校验）")
        }
    } else if !python_path_detail.is_empty() {
        python_path_detail.to_string()
    } else {
        "待识别随附 Runtimes/Python312".to_string()
    };
    if runtime_protected && python_path_valid {
        text.push_str("（只读保护，不修改安装目录）");
    }
    text
}

fn metric_tile(ui: &mut Ui<'_>, label: &str, value: String) {
    ui.card().gap(4).children(|ui| {
        ui.text(label).text_sm().muted();
        ui.text(value).font_semibold();
    });
}

fn decode_png_data_url(data_url: &str) -> Option<Bitmap> {
    let payload = match data_url.find(',') {
        Some(idx) => data_url[idx + 1..].trim(),
        None => data_url.trim(),
    };
    if payload.is_empty() || payload.len() > 28_000_000 {
        return None;
    }
    let bytes = decode_base64(payload)?;
    Bitmap::from_png(&bytes).ok()
}

/// Minimal inline base64 decoder so the UI-only build needs zero extra dependencies.
fn decode_base64(input: &str) -> Option<Vec<u8>> {
    let mut table = [255u8; 256];
    for (i, b) in b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/"
        .iter()
        .enumerate()
    {
        table[*b as usize] = i as u8;
    }

    let clean: Vec<u8> = input
        .bytes()
        .filter(|b| !matches!(b, b' ' | b'\r' | b'\n' | b'\t'))
        .collect();
    if clean.len() % 4 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(clean.len() / 4 * 3);
    for chunk in clean.chunks_exact(4) {
        let a = table[chunk[0] as usize];
        let b = table[chunk[1] as usize];
        if a == 255 || b == 255 {
            return None;
        }
        let c = if chunk[2] == b'=' {
            64
        } else {
            let v = table[chunk[2] as usize];
            if v == 255 {
                return None;
            }
            v
        };
        let d = if chunk[3] == b'=' {
            64
        } else {
            let v = table[chunk[3] as usize];
            if v == 255 {
                return None;
            }
            v
        };

        out.push((a << 2) | (b >> 4));
        if c != 64 {
            out.push(((b & 0x0f) << 4) | (c >> 2));
            if d != 64 {
                out.push(((c & 0x03) << 6) | d);
            }
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ingest_snapshot_rehydrates_after_save_settings_and_notification_test() {
        let mut page = Page::default();
        let initial = json!({
            "revision": 1,
            "services": [],
            "session": {
                "selectedModelName": "model-a",
                "instruction": "initial",
                "systemPrompt": "sys-a",
                "showSystemPrompt": false,
                "autoStartEnabled": false,
                "overlayX": 100,
                "overlayY": 200,
                "overlayDurationMs": 1800,
                "overlayRadius": 34,
                "plannerApiBaseUrl": "https://ark.example.test/api/v3"
            },
            "moduleSettings": {
                "redactSensitiveOutput": true
            }
        });
        page.ingest_snapshot(&initial, Some("doubao-agent.snapshot.local"));
        assert_eq!(page.selected_model, "model-a");
        assert_eq!(page.overlay_duration_ms, 1800);
        assert!(!page.persisted_auto_start);

        // Simulate user typing unsaved local edits; unrelated refresh must not clobber them.
        page.instruction = "local draft".to_string();
        let refreshed = json!({
            "revision": 2,
            "services": [],
            "session": {
                "selectedModelName": "model-a",
                "instruction": "initial",
                "overlayDurationMs": 1800
            },
            "moduleSettings": {
                "redactSensitiveOutput": true
            }
        });
        page.ingest_snapshot(&refreshed, Some("doubao-agent.refresh"));
        assert_eq!(page.instruction, "local draft");

        // After session.save returns normalized/clamped values with a new revision, UI rehydrates.
        let saved = json!({
            "revision": 3,
            "services": [],
            "session": {
                "selectedModelName": "model-b",
                "instruction": "saved-normalized",
                "systemPrompt": "sys-b",
                "showSystemPrompt": true,
                "autoStartEnabled": true,
                "overlayX": 0,
                "overlayY": 0,
                "overlayDurationMs": 200,
                "overlayRadius": 8,
                "plannerApiBaseUrl": "https://ark.example.test/api/v3"
            }
        });
        page.ingest_snapshot(&saved, Some("doubao-agent.session.save"));
        assert_eq!(page.selected_model, "model-b");
        assert_eq!(page.instruction, "saved-normalized");
        assert_eq!(page.overlay_duration_ms, 200);
        assert_eq!(page.overlay_radius, 8);
        assert!(page.auto_start_enabled);
        assert!(page.persisted_auto_start);
        assert!(!page.pending_auto_start_approval);

        // After module.settings.apply returns { values }, redact_sensitive_output rehydrates.
        let applied = json!({
            "moduleId": "doubao-agent",
            "revision": 2,
            "values": {
                "redactSensitiveOutput": false
            }
        });
        page.ingest_snapshot(&applied, Some("doubao-agent.module.settings.apply"));
        assert!(!page.redact_sensitive_output);
        assert_eq!(
            page.cached_status.as_ref().unwrap()["moduleSettings"]["redactSensitiveOutput"],
            false
        );

        // notification.test tracks honest unpublished host publication state.
        let notif = json!({
            "moduleId": "doubao-agent",
            "event": "notification.test",
            "eventId": "doubao-agent-notification-test-1",
            "published": false,
            "requiresHostPublication": true,
            "message": "待宿主发布测试通知"
        });
        page.ingest_snapshot(&notif, Some("doubao-agent.notification.test"));
        assert!(!page.notification_published);
        assert_eq!(page.notification_event_id, "doubao-agent-notification-test-1");
        assert_eq!(page.notification_result, "待宿主发布测试通知");
    }

    #[test]
    fn initial_local_snapshot_allows_one_click_start_without_dead_end_copy() {
        let banner = compute_runtime_banner(RuntimeBannerInput {
            has_snapshot: true,
            busy: false,
            runtime_installed: true,
            secret_configured: false,
            all_online: false,
            any_online: false,
            restart_exhausted: false,
            security_safe: false,
            security_checked: false,
            has_checked_once: false,
            security_detail: "尚未读取本机服务端口状态。",
            python_path_detail: "已启用随附 Runtimes/Python312（未写入安装目录）。",
        });
        assert_eq!(banner.status_text, "可一键启动");
        assert!(!banner.status_text.contains("未安装"));
        assert!(!banner.status_detail.contains("缺少"));
        assert!(can_one_click_start(true, false, false, false));

        let unready = compute_runtime_banner(RuntimeBannerInput {
            has_snapshot: true,
            busy: false,
            runtime_installed: false,
            secret_configured: false,
            all_online: false,
            any_online: false,
            restart_exhausted: false,
            security_safe: false,
            security_checked: false,
            has_checked_once: false,
            security_detail: "尚未读取本机服务端口状态。",
            python_path_detail: "Python 目录中尚未包含可验证的解释器文件。",
        });
        assert_eq!(unready.status_text, "待准备环境");
        assert!(!unready.status_text.contains("未安装"));
        assert!(!unready.status_detail.contains("missing"));
        assert!(!can_one_click_start(false, false, false, false));
        assert!(format_python_summary(
            Some(r"C:\Programs\MyPowerTools\Runtimes\Python312\python.exe"),
            Some(r"C:\Programs\MyPowerTools\Runtimes\Python312"),
            true,
            "ok",
            true,
        )
        .contains("只读保护"));
    }
}
