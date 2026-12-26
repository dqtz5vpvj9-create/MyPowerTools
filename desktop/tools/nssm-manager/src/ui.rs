//! Native Chinese compact CPUI (`=0.4.3`) surface for `mpt-nssm-manager`.
//!
//! Host contract:
//! - `pub struct Page: Default`
//! - `pub fn show(&mut self, ui: &mut cpui::Ui<'_>, snapshot: &Value) -> Option<(String, Value)>`
//! - `snapshot` carries the latest successful command payload plus host metadata
//!   keys `_command`, `_route`, `_error`, and `_busy`.
//! - Renders no global navigation or page title.
//! - Uses no hardcoded mock state. First render with `{}` emits one safe read-only
//!   `nssm-manager.list` query (with `includeNative: true` so ordinary native
//!   Windows services are visible when no custom NSSM services exist); never emits
//!   automatic writes.

use cpui::{IconName, Tone, Ui};
use serde_json::{Value, json};

use crate::models::{
    HOOK_EVENTS, NssmExitAction, NssmHook, NssmServiceConfiguration, NssmServiceSnapshot,
    NssmServiceState, NssmStartupType, PRIORITY_CLASSES,
};
use crate::preview::{
    approval_key, format_configuration_diff, prepare_impact, requires_risk_confirmation,
};
use crate::settings::hook_actions_for_event;
use crate::validation::{
    format_exit_rules_text, format_hooks_text, parse_exit_rules_text, parse_hooks_text,
    parse_lines, validate_configuration_detailed,
};

const TABS: &[(usize, &str)] = &[
    (0, "应用"),
    (1, "服务"),
    (2, "输入输出"),
    (3, "日志轮转"),
    (4, "退出与停止"),
    (5, "事件脚本"),
    (6, "迁移与预览"),
];

const STARTUP_OPTIONS: &[(NssmStartupType, &str)] = &[
    (NssmStartupType::Automatic, "自动启动"),
    (NssmStartupType::DelayedAutomatic, "延迟自动启动"),
    (NssmStartupType::Manual, "手动启动"),
    (NssmStartupType::Disabled, "已禁用"),
];

const EXIT_ACTION_OPTIONS: &[(NssmExitAction, &str)] = &[
    (NssmExitAction::Restart, "自动重启"),
    (NssmExitAction::Ignore, "忽略"),
    (NssmExitAction::Exit, "停止服务"),
    (NssmExitAction::Suicide, "强制退出"),
];

const PRIORITY_OPTIONS: &[(usize, &str)] = &[
    (0, "实时"),
    (1, "高"),
    (2, "高于正常"),
    (3, "正常"),
    (4, "低于正常"),
    (5, "低（空闲）"),
];

const HOOK_EVENT_OPTIONS: &[(usize, &str)] = &[
    (0, "启动"),
    (1, "停止"),
    (2, "退出"),
    (3, "电源"),
    (4, "日志轮转"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum ServiceStateFilter {
    #[default]
    All,
    Running,
    Stopped,
    Paused,
    Pending,
    Unknown,
}

const STATE_FILTER_OPTIONS: &[(ServiceStateFilter, &str)] = &[
    (ServiceStateFilter::All, "全部状态"),
    (ServiceStateFilter::Running, "运行中"),
    (ServiceStateFilter::Stopped, "已停止"),
    (ServiceStateFilter::Paused, "已暂停"),
    (ServiceStateFilter::Pending, "切换中"),
    (ServiceStateFilter::Unknown, "未知"),
];

impl ServiceStateFilter {
    fn matches(self, state: NssmServiceState) -> bool {
        match self {
            Self::All => true,
            Self::Running => state == NssmServiceState::Running,
            Self::Stopped => state == NssmServiceState::Stopped,
            Self::Paused => state == NssmServiceState::Paused,
            Self::Pending => matches!(
                state,
                NssmServiceState::StartPending
                    | NssmServiceState::StopPending
                    | NssmServiceState::ContinuePending
                    | NssmServiceState::PausePending
            ),
            Self::Unknown => state == NssmServiceState::Unknown,
        }
    }
}

const DEFAULT_STATUS_MESSAGE: &str = "正在加载 Windows 服务列表，也可点击「刷新」。";
const DEFAULT_COMPAT_NOTE: &str = "选择服务后查看运行状态与基本信息。";
const NATIVE_SERVICE_NOTE: &str = "这是 Windows 系统服务，可直接查看运行状态与基本信息。";
const LIST_GUIDANCE_NOTE: &str =
    "可按名称、路径或状态筛选；修改或删除前会先展示影响预览。";
const FOOTER_GUIDANCE_NOTE: &str = "保存修改前会先展示影响预览，确认后再执行。";
const EMPTY_LIST_TITLE: &str = "暂无可显示服务";
const EMPTY_LIST_DESC: &str =
    "点击「刷新」获取本机服务列表，也可点击「新建服务」创建服务。";

#[derive(Debug, Clone)]
struct EditorDraft {
    name: String,
    display_name: String,
    description: String,
    application: String,
    app_parameters: String,
    app_directory: String,
    service_account: String,
    service_password: String,
    startup_type: NssmStartupType,
    interactive: bool,
    depend_on_service_text: String,
    depend_on_group_text: String,
    service_env_text: String,
    env_replace_text: String,
    env_extra_text: String,
    priority_index: usize,
    affinity_all: bool,
    affinity: String,
    app_stdin: String,
    app_stdout: String,
    app_stderr: String,
    app_stdin_share: u32,
    app_stdout_share: u32,
    app_stderr_share: u32,
    app_stdin_disposition: u32,
    app_stdout_disposition: u32,
    app_stderr_disposition: u32,
    app_stdin_flags: u32,
    app_stdout_flags: u32,
    app_stderr_flags: u32,
    stdout_copy_and_truncate: bool,
    stderr_copy_and_truncate: bool,
    no_console: bool,
    rotate_files: bool,
    rotate_online: bool,
    timestamp_log: bool,
    rotate_bytes: u64,
    rotate_seconds: u32,
    rotate_delay_ms: u32,
    default_exit_action: NssmExitAction,
    exit_rules_text: String,
    restart_delay_ms: u32,
    throttle_delay_ms: u32,
    stop_method_skip: u32,
    stop_console_ms: u32,
    stop_window_ms: u32,
    stop_threads_ms: u32,
    kill_process_tree: bool,
    hooks_text: String,
    redirect_hook_output: bool,
}

impl Default for EditorDraft {
    fn default() -> Self {
        Self::from_config(&NssmServiceConfiguration::default())
    }
}

impl EditorDraft {
    fn from_config(cfg: &NssmServiceConfiguration) -> Self {
        let priority_index = PRIORITY_CLASSES
            .iter()
            .position(|p| p.eq_ignore_ascii_case(&cfg.priority))
            .unwrap_or(3);
        let affinity_all = cfg.affinity.trim().is_empty()
            || cfg.affinity.eq_ignore_ascii_case("All")
            || cfg.affinity.eq_ignore_ascii_case("Default");
        Self {
            name: cfg.name.clone(),
            display_name: cfg.display_name.clone(),
            description: cfg.description.clone(),
            application: cfg.application.clone(),
            app_parameters: cfg.app_parameters.clone(),
            app_directory: cfg.app_directory.clone(),
            service_account: cfg.service_account.clone(),
            service_password: String::new(),
            startup_type: cfg.startup_type,
            interactive: cfg.interactive,
            depend_on_service_text: cfg.depend_on_service.join("\n"),
            depend_on_group_text: cfg.depend_on_group.join("\n"),
            service_env_text: cfg.service_environment.join("\n"),
            env_replace_text: cfg.environment.join("\n"),
            env_extra_text: cfg.environment_extra.join("\n"),
            priority_index,
            affinity_all,
            affinity: if affinity_all {
                "All".to_string()
            } else {
                cfg.affinity.clone()
            },
            app_stdin: cfg.app_stdin.clone(),
            app_stdout: cfg.app_stdout.clone(),
            app_stderr: cfg.app_stderr.clone(),
            app_stdin_share: cfg.app_stdin_share_mode,
            app_stdout_share: cfg.app_stdout_share_mode,
            app_stderr_share: cfg.app_stderr_share_mode,
            app_stdin_disposition: cfg.app_stdin_creation_disposition,
            app_stdout_disposition: cfg.app_stdout_creation_disposition,
            app_stderr_disposition: cfg.app_stderr_creation_disposition,
            app_stdin_flags: cfg.app_stdin_flags_and_attributes,
            app_stdout_flags: cfg.app_stdout_flags_and_attributes,
            app_stderr_flags: cfg.app_stderr_flags_and_attributes,
            stdout_copy_and_truncate: cfg.app_stdout_copy_and_truncate,
            stderr_copy_and_truncate: cfg.app_stderr_copy_and_truncate,
            no_console: cfg.no_console,
            rotate_files: cfg.rotate_files,
            rotate_online: cfg.rotate_online,
            timestamp_log: cfg.timestamp_log,
            rotate_bytes: cfg.rotate_bytes,
            rotate_seconds: cfg.rotate_seconds,
            rotate_delay_ms: cfg.rotate_delay_milliseconds,
            default_exit_action: cfg.default_exit_action,
            exit_rules_text: format_exit_rules_text(&cfg.exit_rules),
            restart_delay_ms: cfg.restart_delay_milliseconds,
            throttle_delay_ms: cfg.throttle_delay_milliseconds,
            stop_method_skip: cfg.stop_method_skip,
            stop_console_ms: cfg.stop_method_console_milliseconds,
            stop_window_ms: cfg.stop_method_window_milliseconds,
            stop_threads_ms: cfg.stop_method_threads_milliseconds,
            kill_process_tree: cfg.kill_process_tree,
            hooks_text: format_hooks_text(&cfg.hooks),
            redirect_hook_output: cfg.redirect_hook_output,
        }
    }

    fn build_config(&self) -> Result<NssmServiceConfiguration, String> {
        let exit_rules = parse_exit_rules_text(&self.exit_rules_text)?;
        let hooks = parse_hooks_text(&self.hooks_text)?;
        let priority = PRIORITY_CLASSES
            .get(self.priority_index)
            .copied()
            .unwrap_or("NORMAL_PRIORITY_CLASS")
            .to_string();
        let affinity = if self.affinity_all {
            "All".to_string()
        } else {
            self.affinity.trim().to_string()
        };
        Ok(NssmServiceConfiguration {
            name: self.name.trim().to_string(),
            display_name: self.display_name.clone(),
            description: self.description.clone(),
            application: self.application.clone(),
            app_parameters: self.app_parameters.clone(),
            app_directory: self.app_directory.clone(),
            service_account: if self.service_account.trim().is_empty() {
                "LocalSystem".to_string()
            } else {
                self.service_account.trim().to_string()
            },
            startup_type: self.startup_type,
            interactive: self.interactive,
            depend_on_service: parse_lines(&self.depend_on_service_text),
            depend_on_group: parse_lines(&self.depend_on_group_text),
            service_environment: parse_lines(&self.service_env_text),
            environment: parse_lines(&self.env_replace_text),
            environment_extra: parse_lines(&self.env_extra_text),
            app_stdin: self.app_stdin.clone(),
            app_stdout: self.app_stdout.clone(),
            app_stderr: self.app_stderr.clone(),
            app_stdin_share_mode: self.app_stdin_share,
            app_stdout_share_mode: self.app_stdout_share,
            app_stderr_share_mode: self.app_stderr_share,
            app_stdin_creation_disposition: self.app_stdin_disposition,
            app_stdout_creation_disposition: self.app_stdout_disposition,
            app_stderr_creation_disposition: self.app_stderr_disposition,
            app_stdin_flags_and_attributes: self.app_stdin_flags,
            app_stdout_flags_and_attributes: self.app_stdout_flags,
            app_stderr_flags_and_attributes: self.app_stderr_flags,
            app_stdout_copy_and_truncate: self.stdout_copy_and_truncate,
            app_stderr_copy_and_truncate: self.stderr_copy_and_truncate,
            redirect_hook_output: self.redirect_hook_output,
            rotate_files: self.rotate_files,
            rotate_online: self.rotate_online,
            rotate_seconds: self.rotate_seconds,
            rotate_bytes: self.rotate_bytes,
            rotate_delay_milliseconds: self.rotate_delay_ms,
            timestamp_log: self.timestamp_log,
            restart_delay_milliseconds: self.restart_delay_ms,
            throttle_delay_milliseconds: self.throttle_delay_ms,
            stop_method_skip: self.stop_method_skip,
            stop_method_console_milliseconds: self.stop_console_ms,
            stop_method_window_milliseconds: self.stop_window_ms,
            stop_method_threads_milliseconds: self.stop_threads_ms,
            kill_process_tree: self.kill_process_tree,
            no_console: self.no_console,
            priority,
            affinity,
            default_exit_action: self.default_exit_action,
            exit_rules,
            hooks,
        })
    }

    fn hook_command(&self, event: &str, action: &str) -> String {
        parse_hooks_text(&self.hooks_text)
            .ok()
            .and_then(|hooks| {
                hooks
                    .into_iter()
                    .find(|h| {
                        h.event.eq_ignore_ascii_case(event)
                            && h.action.eq_ignore_ascii_case(action)
                    })
                    .map(|h| h.command)
            })
            .unwrap_or_default()
    }

    fn set_hook_command(&mut self, event: &str, action: &str, command: &str) {
        let mut hooks = parse_hooks_text(&self.hooks_text).unwrap_or_default();
        hooks.retain(|h| {
            !(h.event.eq_ignore_ascii_case(event) && h.action.eq_ignore_ascii_case(action))
        });
        let trimmed = command.trim();
        if !trimmed.is_empty() {
            hooks.push(NssmHook {
                event: event.to_string(),
                action: action.to_string(),
                command: trimmed.to_string(),
            });
        }
        self.hooks_text = format_hooks_text(&hooks);
    }
}

pub struct Page {
    initialized: bool,
    last_snapshot: Value,
    services: Vec<NssmServiceSnapshot>,
    search_text: String,
    state_filter: ServiceStateFilter,
    requested_include_native: bool,
    pending_native_fallback: bool,
    selected_service_name: Option<String>,
    loaded: Option<NssmServiceConfiguration>,
    is_new: bool,
    draft: EditorDraft,
    selected_tab: usize,
    selected_hook_event: usize,
    selected_hook_action: usize,
    selected_hook_command: String,
    status_message: String,
    local_error: Option<String>,
    compatibility_note: String,
    impact_text: String,
    impact_confirmed: bool,
    pending_approval_key: Option<String>,
    pending_approval_op: Option<String>,
    pending_approval_service: Option<String>,
    pending_expected_image_path: Option<String>,
    platform_label: Option<String>,
    elevated_known: Option<bool>,
    supported_platform: Option<bool>,
    migration_snapshots: Vec<String>,
    pending_refresh_after_write: bool,
    pending_get_after_refresh: Option<String>,
}

impl Default for Page {
    fn default() -> Self {
        Self {
            initialized: false,
            last_snapshot: Value::Null,
            services: Vec::new(),
            search_text: String::new(),
            state_filter: ServiceStateFilter::All,
            requested_include_native: false,
            pending_native_fallback: false,
            selected_service_name: None,
            loaded: None,
            is_new: false,
            draft: EditorDraft::default(),
            selected_tab: 0,
            selected_hook_event: 0,
            selected_hook_action: 0,
            selected_hook_command: String::new(),
            status_message: DEFAULT_STATUS_MESSAGE.to_string(),
            local_error: None,
            compatibility_note: DEFAULT_COMPAT_NOTE.to_string(),
            impact_text: "尚未生成变更预览。".to_string(),
            impact_confirmed: false,
            pending_approval_key: None,
            pending_approval_op: None,
            pending_approval_service: None,
            pending_expected_image_path: None,
            platform_label: None,
            elevated_known: None,
            supported_platform: None,
            migration_snapshots: Vec::new(),
            pending_refresh_after_write: false,
            pending_get_after_refresh: None,
        }
    }
}

impl Page {
    /// Renders the compact Chinese NSSM manager page and returns at most one host command.
    pub fn show(
        &mut self,
        ui: &mut Ui<'_>,
        snapshot: &Value,
    ) -> Option<(String, Value)> {
        let mut emitted: Option<(String, Value)> = None;
        let busy = snapshot
            .get("_busy")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let host_error = snapshot
            .get("_error")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);

        self.ingest_snapshot(snapshot, busy, host_error.as_deref());

        // Safe initial read-only query when mounted with empty `{}`. Never emits automatic writes.
        if !self.initialized {
            self.initialized = true;
            if !busy
                && snapshot
                    .get("_command")
                    .and_then(Value::as_str)
                    .is_none()
            {
                self.emit_list(&mut emitted);
            }
        }
        if emitted.is_none() && !busy && host_error.is_none() {
            if self.pending_refresh_after_write {
                self.pending_refresh_after_write = false;
                self.emit_list(&mut emitted);
            } else if self.pending_native_fallback {
                self.pending_native_fallback = false;
                self.emit_list(&mut emitted);
            } else if let Some(target) = self.pending_get_after_refresh.take() {
                emit(
                    &mut emitted,
                    "nssm-manager.get",
                    json!({ "serviceName": target }),
                );
            }
        }

        let wide = ui.available_width() >= 760.0;

        ui.column().fill().gap(10).children(|ui| {
            // Compact toolbar (no global page title or navigation bar).
            self.render_toolbar(ui, busy, &mut emitted);

            if let Some(err) = host_error.as_deref() {
                ui.alert(err).danger().title("操作失败");
            }
            if let Some(err) = self.local_error.clone() {
                ui.alert(err).warning().title("配置校验提示");
            }

            if wide {
                ui.row().w_fill().h_fill().gap(10).items_stretch().children(|ui| {
                    ui.column().w(260).h_fill().children(|ui| {
                        self.render_service_list(ui, busy, &mut emitted);
                    });
                    ui.column().w_fill().h_fill().gap(10).children(|ui| {
                        self.render_detail_panel(ui, busy, &mut emitted);
                    });
                });
            } else {
                ui.scroll().fill().gap(10).children(|ui| {
                    ui.column().w_fill().max_h(260).children(|ui| {
                        self.render_service_list(ui, busy, &mut emitted);
                    });
                    self.render_detail_panel(ui, busy, &mut emitted);
                });
            }
        });

        emitted
    }

    fn ingest_snapshot(&mut self, snapshot: &Value, busy: bool, host_error: Option<&str>) {
        if snapshot == &self.last_snapshot {
            if !busy
                && host_error.is_none()
                && snapshot.get("_command").and_then(Value::as_str) == Some("nssm-manager.list")
                && self.invalidate_pending_if_drifted(None)
            {
                self.status_message =
                    "服务启动路径已变化，待确认操作已失效，请重新预览并确认。".to_string();
            }
            return;
        }
        self.last_snapshot = snapshot.clone();
        if busy {
            return;
        }
        let Some(command) = snapshot.get("_command").and_then(Value::as_str) else {
            return;
        };

        if let Some(err) = host_error {
            self.pending_refresh_after_write = false;
            self.pending_native_fallback = false;
            self.pending_get_after_refresh = None;
            if command == "nssm-manager.get" {
                self.loaded = None;
                self.reset_confirmation();
            }
            if is_uac_cancelled(err) {
                self.status_message = "已取消系统权限确认，服务未发生更改。".to_string();
            } else {
                self.status_message = format!("操作失败：{err}");
            }
            return;
        }

        match command {
            "nssm-manager.health" => {
                let body = strip_host_meta(snapshot);
                self.platform_label = body
                    .get("platform")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned);
                self.elevated_known = body.get("elevated").and_then(Value::as_bool);
                self.supported_platform = body.get("supported").and_then(Value::as_bool);
                if let Some(arr) = body.get("migrationSnapshots").and_then(Value::as_array) {
                    self.migration_snapshots = arr
                        .iter()
                        .filter_map(Value::as_str)
                        .map(ToOwned::to_owned)
                        .collect();
                }
                let plat = self.platform_label.as_deref().unwrap_or("unknown");
                self.status_message = if self.supported_platform == Some(false) {
                    format!("当前系统：{plat} · 仅支持查看，暂不支持管理 Windows 服务。")
                } else {
                    format!("当前系统：{plat} · 可正常管理 Windows 服务。")
                };
            }
            "nssm-manager.list" => {
                if let Ok(mut list) =
                    serde_json::from_value::<Vec<NssmServiceSnapshot>>(strip_host_meta(snapshot))
                {
                    list.sort_by_key(|s| !s.is_nssm_compatible);
                    let prev_image = self.selected_snapshot().map(|s| s.image_path.clone());
                    self.services = list;
                    let mut drifted_image = false;
                    if self.services.is_empty() && !self.requested_include_native {
                        self.pending_native_fallback = true;
                    } else {
                        self.pending_native_fallback = false;
                    }
                    if let Some(sel) = self.selected_service_name.clone() {
                        if let Some(cur) = self
                            .services
                            .iter()
                            .find(|s| s.name.eq_ignore_ascii_case(&sel))
                            .cloned()
                        {
                            if !cur.is_nssm_compatible {
                                self.loaded = None;
                                self.pending_get_after_refresh = None;
                                self.reset_confirmation();
                                self.compatibility_note = NATIVE_SERVICE_NOTE.to_string();
                            } else {
                                drifted_image =
                                    self.invalidate_pending_if_drifted(prev_image.as_deref());
                            }
                        } else if !self.is_new {
                            self.selected_service_name = None;
                            self.loaded = None;
                            self.pending_get_after_refresh = None;
                            self.reset_confirmation();
                        }
                    } else if !self.is_new {
                        if self.pending_approval_key.is_some() {
                            self.reset_confirmation();
                        }
                        if let Some(first) = self.services.first() {
                            self.selected_service_name = Some(first.name.clone());
                            if !first.is_nssm_compatible {
                                self.compatibility_note = NATIVE_SERVICE_NOTE.to_string();
                            }
                        }
                    }
                    if let Some(target) = self.pending_get_after_refresh.as_deref()
                        && !self
                            .services
                            .iter()
                            .any(|s| s.name.eq_ignore_ascii_case(target) && s.is_nssm_compatible)
                    {
                        self.pending_get_after_refresh = None;
                    }
                    let compat_count = self
                        .services
                        .iter()
                        .filter(|s| s.is_nssm_compatible)
                        .count();
                    let native_count = self.services.len() - compat_count;
                    self.status_message = if drifted_image {
                        "服务启动路径已变化，待确认操作已失效，请重新预览并确认。".to_string()
                    } else if self.services.is_empty() {
                        "当前未发现可显示的服务，可点击「刷新」重试。".to_string()
                    } else if compat_count > 0 && native_count > 0 {
                        format!(
                            "已加载 {} 个服务（{} 个自定义托管，{} 个系统服务）。",
                            self.services.len(),
                            compat_count,
                            native_count
                        )
                    } else if native_count > 0 {
                        format!("当前没有自定义服务，已显示 {native_count} 个系统服务。")
                    } else {
                        format!("已发现 {compat_count} 个托管服务。")
                    };
                }
            }
            "nssm-manager.get" => {
                if let Ok(cfg) =
                    serde_json::from_value::<NssmServiceConfiguration>(strip_host_meta(snapshot))
                {
                    let name = cfg.name.clone();
                    self.selected_service_name = Some(name.clone());
                    self.is_new = false;
                    self.draft = EditorDraft::from_config(&cfg);
                    self.reload_selected_hook_command();
                    self.compatibility_note = match self.selected_snapshot() {
                        Some(svc) if svc.is_managed_by_c_sharp => {
                            "当前服务已由本工具托管。".to_string()
                        }
                        Some(svc) => format!(
                            "当前启动路径：{}\n可先检查配置，再迁移到本工具托管（会自动保留恢复备份）。",
                            svc.image_path
                        ),
                        None => "已加载服务配置。".to_string(),
                    };
                    self.loaded = Some(cfg);
                    self.local_error = None;
                    self.clear_impact();
                    self.status_message = format!("已读取服务 {name}。");
                }
            }
            "nssm-manager.validate" => {
                let body = strip_host_meta(snapshot);
                let valid = body
                    .get("valid")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if let Some(text) = body
                    .get("preview")
                    .and_then(|p| p.get("impactText"))
                    .and_then(Value::as_str)
                {
                    self.impact_text = text.to_string();
                }
                let warn_count = body
                    .get("warnings")
                    .and_then(Value::as_array)
                    .map(Vec::len)
                    .unwrap_or(0);
                if valid {
                    self.local_error = None;
                    self.status_message = if warn_count > 0 {
                        format!("配置检查通过（含 {warn_count} 条建议提示）。")
                    } else {
                        "配置检查通过。".to_string()
                    };
                }
            }
            "nssm-manager.install" => {
                let installed_name = self.draft.name.trim().to_string();
                if !installed_name.is_empty() {
                    self.selected_service_name = Some(installed_name.clone());
                    self.pending_get_after_refresh = Some(installed_name);
                }
                self.draft.service_password.clear();
                self.is_new = false;
                self.clear_impact();
                self.status_message = "服务创建已完成。".to_string();
                self.pending_refresh_after_write = true;
            }
            "nssm-manager.apply" => {
                self.draft.service_password.clear();
                self.pending_get_after_refresh = self.current_service_name();
                self.clear_impact();
                self.status_message = "服务配置已更新。".to_string();
                self.pending_refresh_after_write = true;
            }
            "nssm-manager.remove" => {
                self.selected_service_name = None;
                self.loaded = None;
                self.is_new = false;
                self.pending_get_after_refresh = None;
                self.clear_impact();
                self.status_message = "服务已删除。".to_string();
                self.pending_refresh_after_write = true;
            }
            "nssm-manager.control" => {
                self.status_message = "服务状态已更新。".to_string();
                self.pending_refresh_after_write = true;
            }
            "nssm-manager.migrate" => {
                self.pending_get_after_refresh = self.current_service_name();
                self.clear_impact();
                self.status_message = "迁移完成，服务已由本工具托管。".to_string();
                self.pending_refresh_after_write = true;
            }
            "nssm-manager.rollback" => {
                self.pending_get_after_refresh = self.current_service_name();
                self.clear_impact();
                self.status_message = "已恢复迁移前的配置与服务状态。".to_string();
                self.pending_refresh_after_write = true;
            }
            _ => {}
        }
    }

    fn render_toolbar(
        &mut self,
        ui: &mut Ui<'_>,
        busy: bool,
        emitted: &mut Option<(String, Value)>,
    ) {
        ui.row()
            .w_fill()
            .px(12)
            .py(8)
            .gap(8)
            .items_center()
            .bg_muted()
            .bordered()
            .rounded_md()
            .children(|ui| {
                if busy {
                    ui.spinner();
                    ui.badge("处理中").primary();
                } else if self.supported_platform == Some(false) {
                    ui.badge("仅查看").warning();
                } else if !self.services.is_empty() {
                    ui.badge("已就绪").success();
                } else {
                    ui.badge("服务列表").primary();
                }
                ui.text(self.status_message.as_str())
                    .text_sm()
                    .muted()
                    .truncate()
                    .w_fill();
                if ui
                    .button("刷新")
                    .icon(IconName::Refresh)
                    .primary()
                    .small()
                    .disabled(busy)
                    .clicked()
                {
                    self.emit_list(emitted);
                }
                let read_only_platform = self.supported_platform == Some(false);
                if ui
                    .button("新建服务")
                    .icon(IconName::Plus)
                    .outline()
                    .small()
                    .disabled(busy || read_only_platform)
                    .clicked()
                {
                    self.start_new_service();
                }
                if ui
                    .button("检查环境")
                    .icon(IconName::Info)
                    .outline()
                    .small()
                    .disabled(busy)
                    .clicked()
                {
                    emit(emitted, "nssm-manager.health", json!({}));
                }
            });
    }

    fn render_service_list(
        &mut self,
        ui: &mut Ui<'_>,
        busy: bool,
        emitted: &mut Option<(String, Value)>,
    ) {
        let t = ui.theme();
        let filtered = self.filtered_services();
        let has_filters = self.has_active_filters();

        let count_text = if !has_filters {
            format!("共 {} 项", self.services.len())
        } else {
            format!("显示 {} / {}", filtered.len(), self.services.len())
        };

        ui.column()
            .fill()
            .p(10)
            .gap(8)
            .bg_surface()
            .bordered()
            .rounded_lg()
            .children(|ui| {
                ui.row().w_fill().justify_between().items_center().children(|ui| {
                    ui.text("服务列表").font_semibold();
                    ui.text(count_text).text_sm().muted();
                });
                ui.text_input(&mut self.search_text)
                    .placeholder("搜索名称、显示名或程序路径")
                    .icon(IconName::Search)
                    .clearable()
                    .small()
                    .w_fill();
                ui.row().w_fill().gap(6).items_center().children(|ui| {
                    ui.text("状态").text_sm().muted();
                    ui.select(&mut self.state_filter, STATE_FILTER_OPTIONS)
                        .small()
                        .w_fill();
                    if has_filters && ui.button("重置").ghost().small().clicked() {
                        self.search_text.clear();
                        self.state_filter = ServiceStateFilter::All;
                    }
                });

                if filtered.is_empty() {
                    if self.services.is_empty() {
                        ui.empty(EMPTY_LIST_TITLE)
                            .icon(IconName::Server)
                            .description(EMPTY_LIST_DESC)
                            .children(|ui| {
                                if ui
                                    .button("刷新")
                                    .icon(IconName::Refresh)
                                    .primary()
                                    .small()
                                    .disabled(busy)
                                    .clicked()
                                {
                                    self.emit_list(emitted);
                                }
                            });
                    } else {
                        ui.empty("无匹配服务")
                            .icon(IconName::Search)
                            .description("没有匹配当前搜索或状态筛选的服务。")
                            .children(|ui| {
                                if ui.button("清除筛选").outline().small().clicked() {
                                    self.search_text.clear();
                                    self.state_filter = ServiceStateFilter::All;
                                }
                            });
                    }
                } else {
                    let mut clicked_name: Option<String> = None;
                    let selected_name = self.selected_service_name.clone();
                    ui.scroll().w_fill().h_fill().gap(6).children(|ui| {
                        for svc in &filtered {
                            let is_selected = selected_name
                                .as_deref()
                                .is_some_and(|sel| sel.eq_ignore_ascii_case(&svc.name));
                            let border_color = if is_selected { t.accent } else { t.border };
                            let bg_color = if is_selected { t.muted } else { t.surface };
                            let tone = state_tone(svc.state);
                            let kind_label = if !svc.is_nssm_compatible {
                                "系统"
                            } else if svc.is_managed_by_c_sharp {
                                "已托管"
                            } else {
                                "可迁移"
                            };
                            let path_preview = if !svc.application.is_empty() {
                                svc.application.as_str()
                            } else {
                                svc.image_path.as_str()
                            };
                            let (_, card_resp) = ui.key(svc.name.as_str(), |ui| {
                                ui.column()
                                    .w_fill()
                                    .p(8)
                                    .gap(3)
                                    .bg(bg_color)
                                    .border(1, border_color)
                                    .rounded_md()
                                    .hover(|s| s.border(1, t.border_strong))
                                    .children_with_response(|ui| {
                                        ui.row()
                                            .w_fill()
                                            .justify_between()
                                            .items_center()
                                            .gap(6)
                                            .children(|ui| {
                                                ui.text(if svc.display_name.is_empty() {
                                                    svc.name.as_str()
                                                } else {
                                                    svc.display_name.as_str()
                                                })
                                                .font_semibold()
                                                .truncate()
                                                .w_fill();
                                                ui.badge(svc.state.label_zh()).tone(tone);
                                            });
                                        ui.row()
                                            .w_fill()
                                            .gap(6)
                                            .items_center()
                                            .children(|ui| {
                                                ui.text(svc.name.as_str())
                                                    .text_sm()
                                                    .muted()
                                                    .truncate()
                                                    .w_fill();
                                                ui.text(kind_label).text_sm().muted();
                                            });
                                        if !path_preview.is_empty() {
                                            ui.text(path_preview)
                                                .text_sm()
                                                .muted()
                                                .mono()
                                                .truncate();
                                        }
                                    })
                            });
                            if card_resp.clicked() && !busy {
                                clicked_name = Some(svc.name.clone());
                            }
                        }
                    });
                    if let Some(name) = clicked_name
                        && let Some(svc) = self
                            .services
                            .iter()
                            .find(|s| s.name.eq_ignore_ascii_case(&name))
                            .cloned()
                    {
                        self.selected_service_name = Some(svc.name.clone());
                        self.is_new = false;
                        self.local_error = None;
                        self.reset_confirmation();
                        if svc.is_nssm_compatible {
                            emit(
                                emitted,
                                "nssm-manager.get",
                                json!({ "serviceName": svc.name }),
                            );
                        } else {
                            self.loaded = None;
                            self.pending_get_after_refresh = None;
                            self.compatibility_note = NATIVE_SERVICE_NOTE.to_string();
                            let display = if svc.display_name.is_empty() {
                                svc.name.as_str()
                            } else {
                                svc.display_name.as_str()
                            };
                            self.status_message = format!("已选择系统服务 {display}。");
                        }
                    }
                }

                ui.row()
                    .w_fill()
                    .p(8)
                    .bg_muted()
                    .border(1, t.border)
                    .rounded_sm()
                    .children(|ui| {
                        ui.text(LIST_GUIDANCE_NOTE).text_sm().muted();
                    });
            });
    }

    fn render_detail_panel(
        &mut self,
        ui: &mut Ui<'_>,
        busy: bool,
        emitted: &mut Option<(String, Value)>,
    ) {
        let t = ui.theme();
        let selected = self.selected_snapshot().cloned();
        let is_native_selected =
            selected.as_ref().is_some_and(|s| !s.is_nssm_compatible) && !self.is_new;
        let is_existing = self.loaded.is_some() && !self.is_new;
        let can_edit = !busy && self.loaded.is_some();

        let title = if self.is_new {
            "新建 Windows 服务".to_string()
        } else if let Some(svc) = &selected {
            if svc.display_name.is_empty() {
                svc.name.clone()
            } else {
                svc.display_name.clone()
            }
        } else if let Some(cfg) = &self.loaded {
            cfg.name.clone()
        } else {
            "请选择一个服务".to_string()
        };

        let subtitle = if self.is_new {
            "填写服务名和程序路径，保存前会先展示影响预览。".to_string()
        } else if let Some(svc) = &selected {
            if svc.is_nssm_compatible {
                format!("{} · {}", svc.name, svc.startup_type.label_zh())
            } else {
                format!("{} · Windows 系统服务", svc.name)
            }
        } else {
            "从左侧选择服务，或点击上方「新建服务」。".to_string()
        };

        let state = selected.as_ref().map(|s| s.state).unwrap_or(NssmServiceState::Unknown);
        let pid_text = match &selected {
            Some(svc) if svc.process_id > 0 => format!("PID {}", svc.process_id),
            Some(_) => "未运行".to_string(),
            None => String::new(),
        };
        let host_text = if self.is_new {
            "将由本工具托管".to_string()
        } else if selected.as_ref().is_some_and(|s| s.is_managed_by_c_sharp) {
            "本工具托管".to_string()
        } else if selected.as_ref().is_some_and(|s| !s.is_nssm_compatible) {
            "Windows 系统服务".to_string()
        } else if selected.is_some() {
            "外部 NSSM 托管".to_string()
        } else {
            "—".to_string()
        };

        let read_only_platform = self.supported_platform == Some(false);
        let controls_ready = !busy && !read_only_platform && is_existing;
        let can_start = controls_ready && matches!(state, NssmServiceState::Stopped);
        let can_stop = controls_ready
            && matches!(
                state,
                NssmServiceState::Running
                    | NssmServiceState::Paused
                    | NssmServiceState::StartPending
                    | NssmServiceState::PausePending
                    | NssmServiceState::ContinuePending
            );
        let can_pause = controls_ready && matches!(state, NssmServiceState::Running);
        let can_continue = controls_ready && matches!(state, NssmServiceState::Paused);
        let can_restart = controls_ready
            && matches!(state, NssmServiceState::Running | NssmServiceState::Paused);
        let can_rotate = controls_ready && matches!(state, NssmServiceState::Running);

        // Header + Control card
        ui.column()
            .w_fill()
            .p(12)
            .gap(8)
            .bg_surface()
            .bordered()
            .rounded_lg()
            .children(|ui| {
                ui.row().w_fill().justify_between().items_center().gap(8).children(|ui| {
                    ui.column().w_fill().gap(2).children(|ui| {
                        ui.heading(title);
                        ui.text(subtitle).text_sm().muted().truncate();
                    });
                    ui.row().gap(6).items_center().children(|ui| {
                        if self.is_new {
                            ui.badge("新建草稿").warning();
                        } else if selected.is_some() {
                            ui.badge(state.label_zh()).tone(state_tone(state));
                        }
                        if !pid_text.is_empty() {
                            ui.text(pid_text).text_sm().muted().mono();
                        }
                    });
                });
                ui.row().w_fill().gap(6).items_center().children(|ui| {
                    ui.text("托管方式：").text_sm().muted();
                    ui.text(host_text).text_sm().font_semibold().truncate().w_fill();
                    if let Some(sel) = &selected {
                        if !sel.image_path.is_empty() {
                            ui.text(sel.image_path.as_str())
                                .text_sm()
                                .muted()
                                .mono()
                                .truncate();
                        }
                    }
                });
                if is_native_selected {
                    ui.text("这是 Windows 系统服务，可在此查看运行状态与路径；如需托管自定义程序，可点击「新建服务」。")
                        .text_sm()
                        .muted();
                } else {
                    ui.flow().gap(6).children(|ui| {
                        let control_btns: &[(&str, &str, IconName, bool)] = &[
                            ("启动", "start", IconName::Play, can_start),
                            ("停止", "stop", IconName::Stop, can_stop),
                            ("暂停", "pause", IconName::Pause, can_pause),
                            ("继续", "continue", IconName::Play, can_continue),
                            ("重启", "restart", IconName::Refresh, can_restart),
                            ("轮转日志", "rotate", IconName::Rollback, can_rotate),
                        ];
                        for &(label, action, icon, enabled) in control_btns {
                            if ui
                                .button(label)
                                .icon(icon)
                                .outline()
                                .small()
                                .disabled(!enabled)
                                .tooltip("变更当前服务运行状态，执行后自动刷新列表。")
                                .clicked()
                            {
                                if let Some(name) = self.current_service_name() {
                                    let mut args = json!({
                                        "serviceName": name,
                                        "action": action,
                                    });
                                    if let Some(img) = selected.as_ref().map(|s| s.image_path.as_str()) {
                                        if !img.is_empty() {
                                            args["expectedImagePath"] = Value::String(img.to_string());
                                        }
                                    }
                                    emit(emitted, "nssm-manager.control", args);
                                }
                            }
                        }
                    });
                }
            });

        // Native read-only detail card or editable NSSM configuration card.
        if let Some(svc) = selected.as_ref().filter(|s| !s.is_nssm_compatible && !self.is_new) {
            self.render_native_service_detail(ui, svc);
        } else {
            ui.column()
                .fill()
                .p(12)
                .gap(8)
                .bg_surface()
                .bordered()
                .rounded_lg()
                .disabled(!can_edit)
                .children(|ui| {
                    if self.loaded.is_none() {
                        ui.empty("选择服务查看详情")
                            .icon(IconName::Settings)
                            .description("从左侧选择服务查看状态或配置，也可点击「刷新」更新列表。");
                    } else {
                        ui.tabs(&mut self.selected_tab, TABS).line();
                        ui.row().w_fill().h(1).bg(t.border);

                        ui.scroll().w_fill().h_fill().gap(8).children(|ui| match self.selected_tab {
                            0 => self.render_tab_app(ui),
                            1 => self.render_tab_service(ui, is_existing),
                            2 => self.render_tab_io(ui),
                            3 => self.render_tab_rotation(ui),
                            4 => self.render_tab_exit_stop(ui),
                            5 => self.render_tab_hooks(ui),
                            _ => self.render_tab_compat(ui, busy, is_existing, selected.as_ref(), emitted),
                        });

                        // Two-step confirmation banner (always bound to current pending operation).
                        if self.pending_approval_key.is_some() {
                            self.render_confirmation_banner(ui, busy, selected.as_ref(), emitted);
                        }

                        ui.row().w_fill().h(1).bg(t.border);
                        self.render_editor_footer(ui, busy, is_existing, selected.as_ref(), emitted);
                    }
                });
        }
    }

    fn render_native_service_detail(&self, ui: &mut Ui<'_>, svc: &NssmServiceSnapshot) {
        let t = ui.theme();
        let display = if svc.display_name.is_empty() {
            svc.name.as_str()
        } else {
            svc.display_name.as_str()
        };
        let pid_label = if svc.process_id > 0 {
            format!("PID {}", svc.process_id)
        } else {
            "当前未运行".to_string()
        };
        let image_label = if svc.image_path.is_empty() {
            "未提供路径信息"
        } else {
            svc.image_path.as_str()
        };

        ui.column()
            .fill()
            .p(12)
            .gap(10)
            .bg_surface()
            .bordered()
            .rounded_lg()
            .children(|ui| {
                ui.row().w_fill().justify_between().items_center().children(|ui| {
                    ui.text("服务基本信息").font_semibold();
                    ui.badge("系统服务").tone(Tone::Neutral);
                });
                ui.row().w_fill().h(1).bg(t.border);
                ui.column()
                    .w_fill()
                    .p(10)
                    .gap(8)
                    .bg_muted()
                    .border(1, t.border)
                    .rounded_md()
                    .children(|ui| {
                        ui.grid_cols(2).gap(10).children(|ui| {
                            ui.column().gap(2).children(|ui| {
                                ui.text("服务名称").text_sm().muted();
                                ui.text(svc.name.as_str()).mono().truncate();
                            });
                            ui.column().gap(2).children(|ui| {
                                ui.text("显示名称").text_sm().muted();
                                ui.text(display).truncate();
                            });
                            ui.column().gap(2).children(|ui| {
                                ui.text("当前状态").text_sm().muted();
                                ui.badge(svc.state.label_zh()).tone(state_tone(svc.state));
                            });
                            ui.column().gap(2).children(|ui| {
                                ui.text("进程信息").text_sm().muted();
                                ui.text(pid_label).mono();
                            });
                        });
                        ui.column().gap(2).children(|ui| {
                            ui.text("可执行路径").text_sm().muted();
                            ui.text(image_label).text_sm().mono();
                        });
                    });
                ui.text("这是 Windows 系统服务，可在此查看状态；如需托管自定义程序，可点击上方「新建服务」。")
                    .text_sm()
                    .muted();
            });
    }

    fn render_tab_app(&mut self, ui: &mut Ui<'_>) {
        ui.field("程序路径").required().children(|ui| {
            ui.text_input(&mut self.draft.application)
                .placeholder(r"C:\path\application.exe")
                .mono()
                .small()
                .w_fill();
        });
        ui.field("启动参数").children(|ui| {
            ui.textarea(&mut self.draft.app_parameters)
                .placeholder("可选命令行参数")
                .mono()
                .multiline(2)
                .w_fill();
        });
        ui.field("工作目录").children(|ui| {
            ui.text_input(&mut self.draft.app_directory)
                .placeholder("留空默认取程序所在目录")
                .mono()
                .small()
                .w_fill();
        });
        ui.grid_cols(2).gap(10).children(|ui| {
            ui.field("进程优先级").children(|ui| {
                ui.select(&mut self.draft.priority_index, PRIORITY_OPTIONS)
                    .small()
                    .w_fill();
            });
            ui.field("CPU 核心限制").children(|ui| {
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    if ui.checkbox(&mut self.draft.affinity_all, "全部 CPU").changed()
                        && self.draft.affinity_all
                    {
                        self.draft.affinity = "All".to_string();
                    }
                    ui.text_input(&mut self.draft.affinity)
                        .placeholder("0-3,6")
                        .mono()
                        .small()
                        .w_fill()
                        .disabled(self.draft.affinity_all);
                });
            });
        });
        ui.collapsible("环境变量").children(|ui| {
            ui.field("替换全部环境变量").children(|ui| {
                ui.textarea(&mut self.draft.env_replace_text)
                    .placeholder("每行一项 KEY=VALUE")
                    .mono()
                    .multiline(3)
                    .w_fill();
            });
            ui.field("追加环境变量").children(|ui| {
                ui.textarea(&mut self.draft.env_extra_text)
                    .placeholder("每行一项 KEY=VALUE")
                    .mono()
                    .multiline(3)
                    .w_fill();
            });
        });
    }

    fn render_tab_service(&mut self, ui: &mut Ui<'_>, is_existing: bool) {
        ui.grid_cols(2).gap(10).children(|ui| {
            ui.field("服务名").required().children(|ui| {
                ui.text_input(&mut self.draft.name)
                    .placeholder("my-service")
                    .mono()
                    .small()
                    .when(is_existing, |i| i.read_only())
                    .w_fill();
            });
            ui.field("启动类型").children(|ui| {
                ui.select(&mut self.draft.startup_type, STARTUP_OPTIONS)
                    .small()
                    .w_fill();
            });
        });
        ui.field("显示名").children(|ui| {
            ui.text_input(&mut self.draft.display_name)
                .placeholder("可选显示名称")
                .small()
                .w_fill();
        });
        ui.field("服务描述").children(|ui| {
            ui.textarea(&mut self.draft.description)
                .placeholder("描述服务用途")
                .multiline(2)
                .w_fill();
        });
        let is_local_system = self.draft.service_account.trim().is_empty()
            || self
                .draft
                .service_account
                .trim()
                .eq_ignore_ascii_case("LocalSystem");
        ui.field("登录账户")
            .description("自定义账户密码会通过系统安全通道加密传递，不会明文保存或显示。")
            .children(|ui| {
                ui.text_input(&mut self.draft.service_account)
                    .placeholder(r"LocalSystem 或 DOMAIN\User")
                    .mono()
                    .small()
                    .w_fill();
            });
        if is_local_system {
            if !self.draft.service_password.is_empty() {
                self.draft.service_password.clear();
            }
        } else {
            ui.field("账户密码")
                .description("输入该账户的登录密码，留空则保持原密码不变。")
                .children(|ui| {
                    ui.text_input(&mut self.draft.service_password)
                        .password()
                        .placeholder("输入自定义账户密码（留空则不修改）")
                        .small()
                        .w_fill();
                });
        }
        ui.checkbox(&mut self.draft.interactive, "允许与桌面交互（仅 LocalSystem 账户）")
            .disabled(!is_local_system);
        if !is_local_system && self.draft.interactive {
            self.draft.interactive = false;
        }
        ui.collapsible("服务依赖与环境").children(|ui| {
            ui.field("依赖的服务").children(|ui| {
                ui.textarea(&mut self.draft.depend_on_service_text)
                    .placeholder("每行一个服务名")
                    .mono()
                    .multiline(2)
                    .w_fill();
            });
            ui.field("依赖的服务组").children(|ui| {
                ui.textarea(&mut self.draft.depend_on_group_text)
                    .placeholder("每行一个组名")
                    .mono()
                    .multiline(2)
                    .w_fill();
            });
            ui.field("系统服务环境变量").children(|ui| {
                ui.textarea(&mut self.draft.service_env_text)
                    .placeholder("每行一项 KEY=VALUE")
                    .mono()
                    .multiline(2)
                    .w_fill();
            });
        });
    }

    fn render_tab_io(&mut self, ui: &mut Ui<'_>) {
        ui.field("标准输入文件").children(|ui| {
            ui.text_input(&mut self.draft.app_stdin)
                .placeholder(r"可选，如 C:\logs\in.txt")
                .mono()
                .small()
                .w_fill();
        });
        ui.field("标准输出日志文件").children(|ui| {
            ui.text_input(&mut self.draft.app_stdout)
                .placeholder(r"C:\logs\stdout.log")
                .mono()
                .small()
                .w_fill();
        });
        ui.checkbox(
            &mut self.draft.stdout_copy_and_truncate,
            "输出日志切分时先复制再清空原文件",
        );
        ui.field("错误输出日志文件").children(|ui| {
            ui.text_input(&mut self.draft.app_stderr)
                .placeholder(r"C:\logs\stderr.log")
                .mono()
                .small()
                .w_fill();
        });
        ui.checkbox(
            &mut self.draft.stderr_copy_and_truncate,
            "错误日志切分时先复制再清空原文件",
        );
        ui.checkbox(&mut self.draft.no_console, "隐藏命令行窗口运行");

        ui.collapsible("高级文件参数").children(|ui| {
            ui.text("一般保持默认即可，无需修改。").text_sm().muted();
            ui.grid_cols(4).gap(8).children(|ui| {
                ui.text("文件流").text_sm().font_semibold();
                ui.text("共享方式").text_sm().muted();
                ui.text("打开方式").text_sm().muted();
                ui.text("属性标记").text_sm().muted();

                ui.text("标准输入").text_sm();
                ui.number_input(&mut self.draft.app_stdin_share, 0..=7).small().w_fill();
                ui.number_input(&mut self.draft.app_stdin_disposition, 1..=5).small().w_fill();
                ui.number_input(&mut self.draft.app_stdin_flags, 0..=u32::MAX)
                    .no_steppers()
                    .small()
                    .w_fill();

                ui.text("标准输出").text_sm();
                ui.number_input(&mut self.draft.app_stdout_share, 0..=7).small().w_fill();
                ui.number_input(&mut self.draft.app_stdout_disposition, 1..=5).small().w_fill();
                ui.number_input(&mut self.draft.app_stdout_flags, 0..=u32::MAX)
                    .no_steppers()
                    .small()
                    .w_fill();

                ui.text("错误输出").text_sm();
                ui.number_input(&mut self.draft.app_stderr_share, 0..=7).small().w_fill();
                ui.number_input(&mut self.draft.app_stderr_disposition, 1..=5).small().w_fill();
                ui.number_input(&mut self.draft.app_stderr_flags, 0..=u32::MAX)
                    .no_steppers()
                    .small()
                    .w_fill();
            });
        });
    }

    fn render_tab_rotation(&mut self, ui: &mut Ui<'_>) {
        ui.checkbox(&mut self.draft.rotate_files, "启动前自动切分旧日志");
        ui.checkbox(&mut self.draft.rotate_online, "运行期间自动切分日志")
            .disabled(!self.draft.rotate_files);
        ui.checkbox(&mut self.draft.timestamp_log, "为每行日志加上时间");
        ui.grid_cols(3).gap(10).children(|ui| {
            ui.field("触发切分的最小体积（字节）").children(|ui| {
                ui.number_input(&mut self.draft.rotate_bytes, 0..=u64::MAX)
                    .no_steppers()
                    .small()
                    .w_fill()
                    .disabled(!self.draft.rotate_files);
            });
            ui.field("触发切分的最短时长（秒）").children(|ui| {
                ui.number_input(&mut self.draft.rotate_seconds, 0..=u32::MAX)
                    .no_steppers()
                    .small()
                    .w_fill()
                    .disabled(!self.draft.rotate_files);
            });
            ui.field("切分后等待时间（毫秒）").children(|ui| {
                ui.number_input(&mut self.draft.rotate_delay_ms, 0..=u32::MAX)
                    .no_steppers()
                    .small()
                    .w_fill();
            });
        });
    }

    fn render_tab_exit_stop(&mut self, ui: &mut Ui<'_>) {
        ui.field("默认退出动作").children(|ui| {
            ui.select(&mut self.draft.default_exit_action, EXIT_ACTION_OPTIONS)
                .small()
                .w(220);
        });
        ui.field("按退出码设置动作（每行如 0=Exit）").children(|ui| {
            ui.textarea(&mut self.draft.exit_rules_text)
                .placeholder("例如：0=Exit\n1=Restart")
                .mono()
                .multiline(3)
                .w_fill();
        });
        ui.grid_cols(2).gap(10).children(|ui| {
            ui.field("重启延迟（毫秒）").children(|ui| {
                ui.number_input(&mut self.draft.restart_delay_ms, 0..=u32::MAX)
                    .no_steppers()
                    .small()
                    .w_fill();
            });
            ui.field("频繁重启保护间隔（毫秒）").children(|ui| {
                ui.number_input(&mut self.draft.throttle_delay_ms, 0..=u32::MAX)
                    .no_steppers()
                    .small()
                    .w_fill();
            });
        });
        ui.field("跳过停止方式（掩码值）").children(|ui| {
            ui.number_input(&mut self.draft.stop_method_skip, 0..=15)
                .small()
                .w(140);
        });
        let skip = self.draft.stop_method_skip;
        ui.grid_cols(3).gap(10).children(|ui| {
            ui.field("控制台退出等待（毫秒）").children(|ui| {
                ui.number_input(&mut self.draft.stop_console_ms, 0..=u32::MAX)
                    .no_steppers()
                    .small()
                    .w_fill()
                    .disabled((skip & 1) != 0);
            });
            ui.field("窗口关闭等待（毫秒）").children(|ui| {
                ui.number_input(&mut self.draft.stop_window_ms, 0..=u32::MAX)
                    .no_steppers()
                    .small()
                    .w_fill()
                    .disabled((skip & 2) != 0);
            });
            ui.field("线程退出等待（毫秒）").children(|ui| {
                ui.number_input(&mut self.draft.stop_threads_ms, 0..=u32::MAX)
                    .no_steppers()
                    .small()
                    .w_fill()
                    .disabled((skip & 4) != 0);
            });
        });
        ui.checkbox(&mut self.draft.kill_process_tree, "停止时一并结束所有子进程");
    }

    fn render_tab_hooks(&mut self, ui: &mut Ui<'_>) {
        let event_name = HOOK_EVENTS
            .get(self.selected_hook_event)
            .copied()
            .unwrap_or("Start");
        let valid_actions = hook_actions_for_event(event_name);
        if self.selected_hook_action >= valid_actions.len() {
            self.selected_hook_action = 0;
        }
        let action_options: Vec<(usize, &str)> = valid_actions.iter().copied().enumerate().collect();
        let action_name = valid_actions
            .get(self.selected_hook_action)
            .copied()
            .unwrap_or("Pre");

        ui.grid_cols(2).gap(10).children(|ui| {
            ui.field("事件").children(|ui| {
                if ui
                    .select(&mut self.selected_hook_event, HOOK_EVENT_OPTIONS)
                    .small()
                    .w_fill()
                    .changed()
                {
                    self.selected_hook_action = 0;
                    self.reload_selected_hook_command();
                }
            });
            ui.field("动作").children(|ui| {
                if ui
                    .select(&mut self.selected_hook_action, &action_options)
                    .small()
                    .w_fill()
                    .changed()
                {
                    self.reload_selected_hook_command();
                }
            });
        });

        ui.field(format!("事件脚本（{event_name}/{action_name}）")).children(|ui| {
            ui.row().w_fill().gap(6).items_center().children(|ui| {
                ui.text_input(&mut self.selected_hook_command)
                    .placeholder(r"C:\scripts\hook.cmd")
                    .mono()
                    .small()
                    .w_fill();
                if ui.button("写入").outline().small().clicked() {
                    self.draft
                        .set_hook_command(event_name, action_name, &self.selected_hook_command);
                    self.status_message = "已更新事件脚本。".to_string();
                }
                if ui.button("清除").ghost().small().clicked() {
                    self.selected_hook_command.clear();
                    self.draft.set_hook_command(event_name, action_name, "");
                    self.status_message = "已清除事件脚本。".to_string();
                }
            });
        });

        ui.checkbox(
            &mut self.draft.redirect_hook_output,
            "将脚本输出一并写入服务日志",
        );

        ui.collapsible("查看全部脚本规则").children(|ui| {
            ui.field("每行一条规则（事件/时机=命令）").children(|ui| {
                if ui
                    .textarea(&mut self.draft.hooks_text)
                    .placeholder(r"Start/Pre=C:\scripts\prepare.cmd")
                    .mono()
                    .multiline(4)
                    .w_fill()
                    .changed()
                {
                    self.reload_selected_hook_command();
                }
            });
        });
    }

    fn render_tab_compat(
        &mut self,
        ui: &mut Ui<'_>,
        busy: bool,
        is_existing: bool,
        selected: Option<&NssmServiceSnapshot>,
        emitted: &mut Option<(String, Value)>,
    ) {
        let read_only_platform = self.supported_platform == Some(false);
        let can_migrate = !busy
            && !read_only_platform
            && is_existing
            && selected.is_some_and(|s| !s.is_managed_by_c_sharp);
        let has_snapshot = self.current_service_name().is_some_and(|name| {
            self.migration_snapshots
                .iter()
                .any(|s| s.eq_ignore_ascii_case(&name))
        });
        let can_rollback = !busy
            && !read_only_platform
            && is_existing
            && (selected.is_some_and(|s| s.is_managed_by_c_sharp) || has_snapshot);

        ui.column()
            .w_fill()
            .p(8)
            .bg_muted()
            .bordered()
            .rounded_sm()
            .children(|ui| {
                ui.text(self.compatibility_note.as_str()).text_sm().muted();
            });
        ui.flow().gap(8).children(|ui| {
            if ui
                .button("迁移到本工具托管")
                .outline()
                .small()
                .disabled(!can_migrate)
                .tooltip("先预览变更，确认后再迁移并自动保留恢复备份。")
                .clicked()
            {
                self.arm_approval("migrate", None, selected);
            }
            if ui
                .button("还原迁移前配置")
                .icon(IconName::Rollback)
                .outline()
                .small()
                .disabled(!can_rollback)
                .tooltip("先预览变更，确认后再还原为迁移前的配置。")
                .clicked()
            {
                self.arm_approval("rollback", None, selected);
            }
            if ui
                .button("检查配置")
                .icon(IconName::Check)
                .outline()
                .small()
                .disabled(busy)
                .clicked()
            {
                self.emit_validate(selected, emitted);
            }
            if ui
                .button("刷新预览")
                .icon(IconName::Refresh)
                .outline()
                .small()
                .disabled(busy)
                .clicked()
            {
                self.refresh_preview(selected);
            }
        });
        ui.field("变更与影响预览").children(|ui| {
            ui.textarea(&mut self.impact_text)
                .mono()
                .read_only()
                .multiline(6)
                .w_fill();
        });
        ui.text("删除、迁移、还原以及修改账户、程序路径或启动类型前，需勾选确认后再执行。")
            .text_sm()
            .muted();
    }

    fn render_confirmation_banner(
        &mut self,
        ui: &mut Ui<'_>,
        busy: bool,
        selected: Option<&NssmServiceSnapshot>,
        emitted: &mut Option<(String, Value)>,
    ) {
        let t = ui.theme();
        let op = self.pending_approval_op.as_deref().unwrap_or("save");
        let (title, action_label) = match op {
            "delete" => ("确认删除服务", "确认并删除服务"),
            "migrate" => ("确认迁移服务", "确认并迁移"),
            "rollback" => ("确认还原迁移前配置", "确认并还原"),
            _ => ("确认重要变更", "确认并保存配置"),
        };

        ui.column()
            .w_fill()
            .p(10)
            .gap(6)
            .bg_muted()
            .border(1, t.warning)
            .rounded_md()
            .children(|ui| {
                ui.row().w_fill().gap(6).items_center().children(|ui| {
                    ui.icon(IconName::Warning).text_color(t.warning);
                    ui.text(title).font_semibold();
                });
                ui.textarea(&mut self.impact_text)
                    .mono()
                    .read_only()
                    .multiline(4)
                    .w_fill();
                ui.checkbox(&mut self.impact_confirmed, "我已阅读并确认上述影响范围");
                ui.row().gap(8).items_center().children(|ui| {
                    let ready = self.impact_confirmed && !busy;
                    if ui
                        .button(action_label)
                        .danger()
                        .small()
                        .disabled(!ready)
                        .clicked()
                    {
                        self.submit_confirmed(selected, emitted);
                    }
                    if ui.button("取消").ghost().small().clicked() {
                        self.reset_confirmation();
                        self.status_message = "已取消待确认操作。".to_string();
                    }
                });
            });
    }

    fn render_editor_footer(
        &mut self,
        ui: &mut Ui<'_>,
        busy: bool,
        is_existing: bool,
        selected: Option<&NssmServiceSnapshot>,
        emitted: &mut Option<(String, Value)>,
    ) {
        let save_label = if self.is_new {
            "创建服务"
        } else {
            "应用更改"
        };
        ui.row()
            .w_fill()
            .justify_between()
            .items_center()
            .gap(8)
            .children(|ui| {
                ui.text(FOOTER_GUIDANCE_NOTE)
                    .text_sm()
                    .muted()
                    .truncate()
                    .w_fill();
                ui.row().gap(8).children(|ui| {
                    if ui
                        .button("删除服务")
                        .icon(IconName::Trash)
                        .danger()
                        .small()
                        .disabled(busy || !is_existing || self.supported_platform == Some(false))
                        .clicked()
                    {
                        self.arm_approval("delete", None, selected);
                    }
                    if ui
                        .button(save_label)
                        .primary()
                        .small()
                        .disabled(busy || self.supported_platform == Some(false))
                        .clicked()
                    {
                        self.on_save_clicked(selected, emitted);
                    }
                });
            });
    }

    fn start_new_service(&mut self) {
        self.selected_service_name = None;
        self.is_new = true;
        let fresh = NssmServiceConfiguration::default();
        self.draft = EditorDraft::from_config(&fresh);
        self.loaded = Some(fresh);
        self.local_error = None;
        self.selected_hook_command.clear();
        self.compatibility_note = "新服务将由本工具托管。".to_string();
        self.clear_impact();
        self.selected_tab = 1;
        self.status_message = "填写服务名与应用路径后点击「创建服务」，提交前可查看影响预览。".to_string();
    }

    fn on_save_clicked(
        &mut self,
        selected: Option<&NssmServiceSnapshot>,
        emitted: &mut Option<(String, Value)>,
    ) {
        let config = match self.draft.build_config() {
            Ok(cfg) => cfg,
            Err(err) => {
                self.local_error = Some(err);
                return;
            }
        };
        let (errors, warnings) = validate_configuration_detailed(&config);
        if !errors.is_empty() {
            self.local_error = Some(errors.join("；"));
            return;
        }
        self.local_error = None;
        if !warnings.is_empty() {
            self.status_message = format!("提示：{}", warnings.join("；"));
        }

        let baseline = if self.is_new {
            None
        } else {
            self.loaded.as_ref()
        };
        let password_supplied = !self.draft.service_password.is_empty();
        if requires_risk_confirmation(baseline, &config, password_supplied) {
            let key = approval_key("save", &config.name, Some(&config));
            let current_image = selected
                .map(|s| s.image_path.as_str())
                .filter(|s| !s.is_empty());
            let selected_matches = if self.is_new {
                true
            } else {
                selected.is_none_or(|s| s.name.eq_ignore_ascii_case(&config.name))
            };
            if !selected_matches {
                self.reset_confirmation();
                self.status_message =
                    "目标服务与当前草稿不一致，待确认操作已失效，请重新选择服务。".to_string();
                return;
            }
            let op_matches = self.pending_approval_op.as_deref() == Some("save");
            let service_matches = self
                .pending_approval_service
                .as_deref()
                .is_some_and(|p| p.eq_ignore_ascii_case(&config.name));
            let image_matches = if self.is_new {
                true
            } else {
                self.pending_expected_image_path.as_deref() == current_image
            };
            if self.impact_confirmed
                && op_matches
                && service_matches
                && image_matches
                && self.pending_approval_key.as_deref() == Some(key.as_str())
            {
                self.reset_confirmation();
                self.emit_save(&config, selected, emitted);
            } else {
                self.arm_approval("save", Some(&config), selected);
                self.status_message = "本次修改涉及重要配置，请先确认影响范围后再保存。".to_string();
            }
            return;
        }
        self.reset_confirmation();
        self.emit_save(&config, selected, emitted);
    }

    fn submit_confirmed(
        &mut self,
        selected: Option<&NssmServiceSnapshot>,
        emitted: &mut Option<(String, Value)>,
    ) {
        if !self.impact_confirmed {
            return;
        }
        let Some(op) = self.pending_approval_op.clone() else {
            self.reset_confirmation();
            return;
        };
        let current_image = selected
            .map(|s| s.image_path.as_str())
            .filter(|s| !s.is_empty());
        match op.as_str() {
            "delete" | "migrate" | "rollback" => {
                if self.is_new {
                    self.reset_confirmation();
                    return;
                }
                let Some(name) = self.current_service_name() else {
                    self.reset_confirmation();
                    return;
                };
                let selected_matches =
                    selected.is_none_or(|s| s.name.eq_ignore_ascii_case(&name));
                if !selected_matches {
                    self.reset_confirmation();
                    self.status_message =
                        "目标服务或启动路径已变化，请重新确认最新影响范围。".to_string();
                    return;
                }
                let service_matches = self
                    .pending_approval_service
                    .as_deref()
                    .is_some_and(|p| p.eq_ignore_ascii_case(&name));
                let key_matches = self.pending_approval_key.as_deref()
                    == Some(approval_key(&op, &name, None).as_str());
                let image_matches = self.pending_expected_image_path.as_deref() == current_image;
                if !service_matches || !key_matches || !image_matches {
                    self.arm_approval(&op, None, selected);
                    self.status_message =
                        "目标服务或启动路径已变化，请重新确认最新影响范围。".to_string();
                    return;
                }
                let mut args = json!({ "serviceName": name });
                if let Some(img) = current_image {
                    args["expectedImagePath"] = Value::String(img.to_string());
                }
                let cmd = match op.as_str() {
                    "delete" => "nssm-manager.remove",
                    "migrate" => "nssm-manager.migrate",
                    _ => "nssm-manager.rollback",
                };
                self.reset_confirmation();
                emit(emitted, cmd, args);
            }
            "save" => {
                let config = match self.draft.build_config() {
                    Ok(cfg) => cfg,
                    Err(err) => {
                        self.reset_confirmation();
                        self.local_error = Some(err);
                        return;
                    }
                };
                let selected_matches = if self.is_new {
                    true
                } else {
                    selected.is_none_or(|s| s.name.eq_ignore_ascii_case(&config.name))
                };
                if !selected_matches {
                    self.reset_confirmation();
                    self.status_message =
                        "配置或启动路径已修改，请重新确认最新影响范围。".to_string();
                    return;
                }
                let expected = approval_key("save", &config.name, Some(&config));
                let service_matches = self
                    .pending_approval_service
                    .as_deref()
                    .is_some_and(|p| p.eq_ignore_ascii_case(&config.name));
                let image_matches = if self.is_new {
                    true
                } else {
                    self.pending_expected_image_path.as_deref() == current_image
                };
                if !service_matches
                    || self.pending_approval_key.as_deref() != Some(expected.as_str())
                    || !image_matches
                {
                    self.arm_approval("save", Some(&config), selected);
                    self.status_message =
                        "配置或启动路径已修改，请重新确认最新影响范围。".to_string();
                    return;
                }
                self.reset_confirmation();
                self.emit_save(&config, selected, emitted);
            }
            _ => {
                self.reset_confirmation();
            }
        }
    }

    fn emit_save(
        &mut self,
        config: &NssmServiceConfiguration,
        selected: Option<&NssmServiceSnapshot>,
        emitted: &mut Option<(String, Value)>,
    ) {
        let cmd = if self.is_new {
            "nssm-manager.install"
        } else {
            "nssm-manager.apply"
        };
        let mut args = json!({ "configuration": config });
        if !self.draft.service_password.is_empty() {
            args["password"] = Value::String(self.draft.service_password.clone());
        }
        if !self.is_new {
            if let Some(img) = selected.map(|s| s.image_path.as_str()) {
                if !img.is_empty() {
                    args["expectedImagePath"] = Value::String(img.to_string());
                }
            }
        }
        emit(emitted, cmd, args);
    }

    fn emit_validate(
        &mut self,
        _selected: Option<&NssmServiceSnapshot>,
        emitted: &mut Option<(String, Value)>,
    ) {
        match self.draft.build_config() {
            Ok(config) => {
                self.local_error = None;
                let mut args = json!({ "configuration": config });
                if !self.is_new {
                    if let Some(base) = &self.loaded {
                        args["baseline"] = serde_json::to_value(base).unwrap_or(Value::Null);
                    }
                }
                emit(emitted, "nssm-manager.validate", args);
            }
            Err(err) => self.local_error = Some(err),
        }
    }

    fn refresh_preview(&mut self, selected: Option<&NssmServiceSnapshot>) {
        match self.draft.build_config() {
            Ok(draft_cfg) => {
                self.local_error = None;
                let baseline = if self.is_new {
                    None
                } else {
                    self.loaded.as_ref()
                };
                if requires_risk_confirmation(
                    baseline,
                    &draft_cfg,
                    !self.draft.service_password.is_empty(),
                ) {
                    self.arm_approval("save", Some(&draft_cfg), selected);
                    self.status_message = "影响范围已重新生成；勾选确认后才会提交。".to_string();
                } else {
                    let default_cfg = NssmServiceConfiguration::default();
                    let changes=format_configuration_diff(baseline.unwrap_or(&default_cfg), &draft_cfg);
                    self.reset_confirmation();
                    self.impact_text=changes;
                    self.status_message = "变更预览已更新；当前变更不需要额外确认。".to_string();
                }
            }
            Err(err) => self.local_error = Some(err),
        }
    }

    fn arm_approval(
        &mut self,
        operation: &str,
        draft: Option<&NssmServiceConfiguration>,
        selected: Option<&NssmServiceSnapshot>,
    ) {
        let svc_name = draft
            .map(|d| d.name.clone())
            .or_else(|| self.current_service_name())
            .unwrap_or_default();
        self.impact_confirmed = false;
        self.pending_approval_key = Some(approval_key(operation, &svc_name, draft));
        self.pending_approval_op = Some(operation.to_string());
        self.pending_approval_service = if svc_name.is_empty() {
            None
        } else {
            Some(svc_name.clone())
        };
        self.pending_expected_image_path = if self.is_new {
            None
        } else {
            selected
                .map(|s| s.image_path.clone())
                .filter(|p| !p.is_empty())
        };
        self.impact_text = prepare_impact(
            operation,
            &svc_name,
            selected.map(|s| s.image_path.as_str()),
            if self.is_new {
                None
            } else {
                self.loaded.as_ref()
            },
            draft,
            !self.draft.service_password.is_empty(),
        );
    }

    fn clear_impact(&mut self) {
        self.impact_text = "尚未生成变更预览。".to_string();
        self.reset_confirmation();
    }

    fn invalidate_pending_if_drifted(&mut self, prev_image: Option<&str>) -> bool {
        if self.pending_approval_key.is_none() || self.is_new {
            return false;
        }
        let drifted = if let Some(target) = self.pending_approval_service.as_deref() {
            if self
                .selected_service_name
                .as_deref()
                .is_some_and(|sel| !sel.eq_ignore_ascii_case(target))
            {
                true
            } else if let Some(cur) = self
                .services
                .iter()
                .find(|s| s.name.eq_ignore_ascii_case(target))
            {
                let expected = self
                    .pending_expected_image_path
                    .as_deref()
                    .or_else(|| prev_image.filter(|p| !p.is_empty()));
                let cur_image = (!cur.image_path.is_empty()).then_some(cur.image_path.as_str());
                expected != cur_image
            } else {
                true
            }
        } else {
            true
        };
        if drifted {
            self.reset_confirmation();
            return true;
        }
        false
    }

    fn reset_confirmation(&mut self) {
        self.pending_approval_key = None;
        self.pending_approval_op = None;
        self.pending_approval_service = None;
        self.pending_expected_image_path = None;
        self.impact_confirmed = false;
    }

    fn reload_selected_hook_command(&mut self) {
        let event_name = HOOK_EVENTS
            .get(self.selected_hook_event)
            .copied()
            .unwrap_or("Start");
        let valid_actions = hook_actions_for_event(event_name);
        let action_name = valid_actions
            .get(self.selected_hook_action)
            .copied()
            .unwrap_or("Pre");
        self.selected_hook_command = self.draft.hook_command(event_name, action_name);
    }

    fn current_service_name(&self) -> Option<String> {
        self.loaded
            .as_ref()
            .map(|c| c.name.clone())
            .filter(|n| !n.is_empty())
            .or_else(|| self.selected_service_name.clone())
    }

    fn emit_list(&mut self, emitted: &mut Option<(String, Value)>) {
        if emitted.is_none() {
            self.requested_include_native = true;
            emit(
                emitted,
                "nssm-manager.list",
                json!({ "includeNative": true }),
            );
        }
    }

    fn has_active_filters(&self) -> bool {
        self.state_filter != ServiceStateFilter::All || !self.search_text.trim().is_empty()
    }

    fn filtered_services(&self) -> Vec<NssmServiceSnapshot> {
        let needle = self.search_text.trim().to_ascii_lowercase();
        self.services
            .iter()
            .filter(|svc| self.state_filter.matches(svc.state))
            .filter(|svc| {
                needle.is_empty()
                    || svc.name.to_ascii_lowercase().contains(&needle)
                    || svc.display_name.to_ascii_lowercase().contains(&needle)
                    || svc.application.to_ascii_lowercase().contains(&needle)
                    || svc.image_path.to_ascii_lowercase().contains(&needle)
            })
            .cloned()
            .collect()
    }

    fn selected_snapshot(&self) -> Option<&NssmServiceSnapshot> {
        let sel = self.selected_service_name.as_deref()?;
        self.services
            .iter()
            .find(|s| s.name.eq_ignore_ascii_case(sel))
    }
}

fn state_tone(state: NssmServiceState) -> Tone {
    match state {
        NssmServiceState::Running => Tone::Success,
        NssmServiceState::Paused | NssmServiceState::StartPending | NssmServiceState::StopPending => {
            Tone::Warning
        }
        NssmServiceState::Stopped => Tone::Neutral,
        NssmServiceState::ContinuePending | NssmServiceState::PausePending => Tone::Accent,
        NssmServiceState::Unknown => Tone::Neutral,
    }
}

fn emit(slot: &mut Option<(String, Value)>, command: &str, args: Value) {
    if slot.is_none() {
        *slot = Some((command.to_string(), args));
    }
}

fn is_uac_cancelled(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    lower.contains("permission.cancelled")
        || (lower.contains("uac") && (lower.contains("cancel") || error.contains("取消")))
}

fn strip_host_meta(snapshot: &Value) -> Value {
    for key in ["payload", "items", "data", "value"] {
        if let Some(inner) = snapshot.get(key) {
            if !inner.is_null() {
                return inner.clone();
            }
        }
    }
    match snapshot {
        Value::Object(map) => {
            let mut clean = map.clone();
            clean.remove("_command");
            clean.remove("_route");
            clean.remove("_error");
            clean.remove("_busy");
            Value::Object(clean)
        }
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cpui::{App, Context, Offscreen, Theme};

    const EXPECTED_TOOL_COMMANDS: &[&str] = &[
        "nssm-manager.health",
        "nssm-manager.list",
        "nssm-manager.get",
        "nssm-manager.validate",
        "nssm-manager.install",
        "nssm-manager.apply",
        "nssm-manager.remove",
        "nssm-manager.control",
        "nssm-manager.migrate",
        "nssm-manager.rollback",
    ];

    struct Harness {
        page: Page,
        snapshot: Value,
        emitted: Vec<(String, Value)>,
    }

    impl App for Harness {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            if let Some(cmd) = self.page.show(ui, &self.snapshot) {
                self.emitted.push(cmd);
            }
        }
    }

    fn distinct_colors(pixels: &[u32]) -> usize {
        let mut set = std::collections::BTreeSet::new();
        for &p in pixels {
            set.insert(p);
            if set.len() > 8 {
                break;
            }
        }
        set.len()
    }

    fn sample_snapshot(name: &str, state: NssmServiceState, managed: bool) -> NssmServiceSnapshot {
        NssmServiceSnapshot {
            name: name.to_string(),
            display_name: format!("{name} Display"),
            description: "Test service".to_string(),
            application: r"C:\demo\app.exe".to_string(),
            image_path: if managed {
                r"C:\ProgramData\MyPowerTools\bin\nssm-manager\2.24.101\nssm-manager.exe".to_string()
            } else {
                r"C:\nssm\nssm.exe".to_string()
            },
            state,
            startup_type: NssmStartupType::Automatic,
            process_id: if state == NssmServiceState::Running { 42 } else { 0 },
            is_nssm_compatible: true,
            is_managed_by_c_sharp: managed,
        }
    }

    #[test]
    fn default_page_has_no_mock_state() {
        let page = Page::default();
        assert!(page.services.is_empty());
        assert!(page.loaded.is_none());
        assert!(!page.initialized);
    }

    #[test]
    fn ingest_get_and_list_snapshots_and_error_invalidation() {
        let mut page = Page::default();
        let list_snap = json!({
            "_command": "nssm-manager.list",
            "_busy": false,
            "payload": [{
                "name": "DemoSvc",
                "displayName": "Demo Service",
                "description": "",
                "application": "C:\\demo.exe",
                "imagePath": "C:\\host\\nssm-manager.exe",
                "state": 4,
                "startupType": 0,
                "processId": 42,
                "isNssmCompatible": true,
                "isManagedByCsharp": true
            }]
        });
        page.ingest_snapshot(&list_snap, false, None);
        assert_eq!(page.services.len(), 1);
        assert!(page.services[0].is_managed_by_c_sharp);
        assert_eq!(page.selected_service_name.as_deref(), Some("DemoSvc"));

        let get_snap = json!({
            "_command": "nssm-manager.get",
            "_busy": false,
            "name": "DemoSvc",
            "displayName": "Demo Service",
            "application": "C:\\demo.exe",
            "startupType": 0,
            "serviceAccount": "LocalSystem"
        });
        page.ingest_snapshot(&get_snap, false, None);
        assert!(page.loaded.is_some());
        assert_eq!(page.draft.application, "C:\\demo.exe");

        // Error on `get` invalidates loaded editor cleanly.
        let err_snap = json!({
            "_command": "nssm-manager.get",
            "_busy": false,
            "_error": "Service missing"
        });
        page.ingest_snapshot(&err_snap, false, Some("Service missing"));
        assert!(page.loaded.is_none());

        // UAC cancellation error surfaces explicit localized status.
        let cancel_snap = json!({
            "_command": "nssm-manager.control",
            "_busy": false,
            "_error": "permission.cancelled: Windows UAC confirmation was cancelled."
        });
        page.ingest_snapshot(
            &cancel_snap,
            false,
            Some("permission.cancelled: Windows UAC confirmation was cancelled."),
        );
        assert!(page.status_message.contains("已取消系统权限确认"));
    }

    #[test]
    fn health_and_validate_unwrap_payload_envelope_and_post_write_reloads() {
        let mut page = Page::default();
        let health_snap = json!({
            "_command": "nssm-manager.health",
            "_busy": false,
            "payload": {
                "platform": "macos",
                "elevated": false,
                "supported": false,
                "migrationSnapshots": ["LegacySvc"]
            }
        });
        page.ingest_snapshot(&health_snap, false, None);
        assert_eq!(page.platform_label.as_deref(), Some("macos"));
        assert_eq!(page.supported_platform, Some(false));
        assert_eq!(page.elevated_known, Some(false));
        assert_eq!(page.migration_snapshots, vec!["LegacySvc"]);

        let validate_snap = json!({
            "_command": "nssm-manager.validate",
            "_busy": false,
            "payload": {
                "valid": true,
                "warnings": ["hint"],
                "preview": { "impactText": "application: a -> b" }
            }
        });
        page.ingest_snapshot(&validate_snap, false, None);
        assert_eq!(page.impact_text, "application: a -> b");
        assert!(page.status_message.contains("1 条建议提示"));

        // Rollback sets pending refresh and pending get reload.
        page.selected_service_name = Some("DemoSvc".to_string());
        page.services = vec![sample_snapshot("DemoSvc", NssmServiceState::Running, true)];
        let rb_snap = json!({
            "_command": "nssm-manager.rollback",
            "_busy": false,
            "payload": { "ok": true }
        });
        page.ingest_snapshot(&rb_snap, false, None);
        assert!(page.pending_refresh_after_write);
        assert_eq!(page.pending_get_after_refresh.as_deref(), Some("DemoSvc"));

        // After list completes, pending_get_after_refresh survives iff target still exists.
        let list_snap = json!({
            "_command": "nssm-manager.list",
            "_busy": false,
            "payload": [sample_snapshot("DemoSvc", NssmServiceState::Stopped, false)]
        });
        page.ingest_snapshot(&list_snap, false, None);
        assert_eq!(page.pending_get_after_refresh.as_deref(), Some("DemoSvc"));
    }

    #[test]
    fn high_risk_save_and_destructive_ops_require_matching_confirmation() {
        let mut page = Page::default();
        let svc = sample_snapshot("SvcA", NssmServiceState::Running, false);
        let base = NssmServiceConfiguration {
            name: "SvcA".to_string(),
            application: "C:\\a.exe".to_string(),
            ..Default::default()
        };
        page.services = vec![svc.clone()];
        page.draft = EditorDraft::from_config(&base);
        page.loaded = Some(base);
        page.is_new = false;
        page.selected_service_name = Some("SvcA".to_string());

        // Non-risky edit emits immediately without confirmation banner.
        page.draft.description = "Updated note".to_string();
        let mut emitted = None;
        page.on_save_clicked(Some(&svc), &mut emitted);
        assert_eq!(
            emitted.as_ref().map(|(c, _)| c.as_str()),
            Some("nssm-manager.apply")
        );
        assert!(page.pending_approval_key.is_none());

        // Risky edit (application change) arms gate first and emits nothing.
        page.draft.application = "C:\\b.exe".to_string();
        let mut emitted = None;
        page.on_save_clicked(Some(&svc), &mut emitted);
        assert!(emitted.is_none());
        assert!(page.pending_approval_key.is_some());
        assert!(!page.impact_confirmed);

        // Calling submit_confirmed without checkbox stays blocked.
        let mut emitted = None;
        page.submit_confirmed(Some(&svc), &mut emitted);
        assert!(emitted.is_none());

        // ImagePath drift invalidates confirmation and re-arms.
        page.impact_confirmed = true;
        let mut drifted = svc.clone();
        drifted.image_path = r"C:\tampered\other.exe".to_string();
        let mut emitted = None;
        page.submit_confirmed(Some(&drifted), &mut emitted);
        assert!(emitted.is_none());
        assert!(!page.impact_confirmed);
        assert!(page.status_message.contains("启动路径"));

        // Confirming with matching draft and image emits `nssm-manager.apply`.
        page.impact_confirmed = true;
        let mut emitted = None;
        page.submit_confirmed(Some(&drifted), &mut emitted);
        assert_eq!(
            emitted.as_ref().map(|(c, _)| c.as_str()),
            Some("nssm-manager.apply")
        );

        // Delete, migrate, rollback all require two-step confirmation and reset on list drift.
        for (op, expected_cmd) in [
            ("delete", "nssm-manager.remove"),
            ("migrate", "nssm-manager.migrate"),
            ("rollback", "nssm-manager.rollback"),
        ] {
            page.arm_approval(op, None, Some(&svc));
            assert!(page.pending_approval_key.is_some());
            let mut emitted = None;
            page.submit_confirmed(Some(&svc), &mut emitted);
            assert!(emitted.is_none());

            // Refresh changing ImagePath disarms pending confirmation.
            let mut changed_list = svc.clone();
            changed_list.image_path = r"C:\new\nssm.exe".to_string();
            page.ingest_snapshot(
                &json!({
                    "_command": "nssm-manager.list",
                    "_busy": false,
                    "payload": [changed_list]
                }),
                false,
                None,
            );
            assert!(page.pending_approval_key.is_none());

            page.arm_approval(op, None, Some(&svc));
            page.impact_confirmed = true;
            let mut emitted = None;
            page.submit_confirmed(Some(&svc), &mut emitted);
            let (cmd, args) = emitted.expect("confirmed destructive command");
            assert_eq!(cmd, expected_cmd);
            assert!(EXPECTED_TOOL_COMMANDS.contains(&cmd.as_str()));
            assert_eq!(args["serviceName"], "SvcA");
            assert_eq!(args["expectedImagePath"], svc.image_path);
        }
    }

    #[test]
    fn confirmation_is_one_shot_action_specific_and_invalidates_on_drift() {
        let mut page = Page::default();
        let svc = sample_snapshot("SvcA", NssmServiceState::Running, false);
        let base = NssmServiceConfiguration {
            name: "SvcA".to_string(),
            application: "C:\\a.exe".to_string(),
            ..Default::default()
        };
        page.services = vec![svc.clone()];
        page.draft = EditorDraft::from_config(&base);
        page.loaded = Some(base);
        page.is_new = false;
        page.selected_service_name = Some("SvcA".to_string());

        // High-risk save confirmation via on_save_clicked is strictly one-shot.
        page.draft.application = "C:\\b.exe".to_string();
        let mut emitted = None;
        page.on_save_clicked(Some(&svc), &mut emitted);
        assert!(emitted.is_none());
        page.impact_confirmed = true;
        let mut emitted = None;
        page.on_save_clicked(Some(&svc), &mut emitted);
        assert_eq!(
            emitted.as_ref().map(|(c, _)| c.as_str()),
            Some("nssm-manager.apply")
        );
        assert!(page.pending_approval_key.is_none());
        assert!(!page.impact_confirmed);

        // Repeating on_save_clicked after consumption re-arms and emits nothing.
        let mut emitted = None;
        page.on_save_clicked(Some(&svc), &mut emitted);
        assert!(emitted.is_none());
        assert!(page.pending_approval_key.is_some());
        assert!(!page.impact_confirmed);

        // Changing draft parameters invalidates confirmed high-risk save.
        page.impact_confirmed = true;
        page.draft.app_parameters = "--port 8080".to_string();
        let mut emitted = None;
        page.submit_confirmed(Some(&svc), &mut emitted);
        assert!(emitted.is_none());
        assert!(!page.impact_confirmed);

        // Confirmed delete cannot authorize a risky save.
        page.arm_approval("delete", None, Some(&svc));
        page.impact_confirmed = true;
        let mut emitted = None;
        page.on_save_clicked(Some(&svc), &mut emitted);
        assert!(emitted.is_none());
        assert_eq!(page.pending_approval_op.as_deref(), Some("save"));
        assert!(!page.impact_confirmed);

        // Non-risky save clears stale pending destructive confirmation.
        page.draft.application = "C:\\a.exe".to_string();
        page.draft.app_parameters.clear();
        page.draft.description = "Safe note".to_string();
        page.arm_approval("delete", None, Some(&svc));
        page.impact_confirmed = true;
        let mut emitted = None;
        page.on_save_clicked(Some(&svc), &mut emitted);
        assert_eq!(
            emitted.as_ref().map(|(c, _)| c.as_str()),
            Some("nssm-manager.apply")
        );
        assert!(page.pending_approval_key.is_none());
        assert!(!page.impact_confirmed);

        // Mismatched service snapshot resets confirmation without emitting.
        let other_svc = sample_snapshot("SvcB", NssmServiceState::Running, false);
        page.arm_approval("delete", None, Some(&svc));
        page.impact_confirmed = true;
        let mut emitted = None;
        page.submit_confirmed(Some(&other_svc), &mut emitted);
        assert!(emitted.is_none());
        assert!(page.pending_approval_key.is_none());
        assert!(!page.impact_confirmed);

        // Identical list snapshot still invalidates newly armed stale ImagePath.
        let mut changed_list = svc.clone();
        changed_list.image_path = r"C:\new\nssm.exe".to_string();
        let list_snap = json!({
            "_command": "nssm-manager.list",
            "_busy": false,
            "payload": [changed_list]
        });
        page.ingest_snapshot(&list_snap, false, None);
        page.arm_approval("migrate", None, Some(&svc));
        assert!(page.pending_approval_key.is_some());
        page.ingest_snapshot(&list_snap, false, None);
        assert!(page.pending_approval_key.is_none());
        assert!(!page.impact_confirmed);
    }

    #[cfg(feature = "backend")]
    #[test]
    fn ui_command_set_matches_backend_commands_exactly() {
        assert_eq!(EXPECTED_TOOL_COMMANDS, crate::backend::COMMANDS);
    }

    #[test]
    fn offscreen_first_render_emits_list_once_and_renders_states_deterministically() {
        let mut target = match Offscreen::new(1024.0, 720.0, 1.0) {
            Ok(t) => t,
            Err(_) => return, // Skip pixel assertion only on fontless environments.
        };
        let mut ctx = Context::new(Theme::light());
        let mut app = Harness {
            page: Page::default(),
            snapshot: json!({}),
            emitted: Vec::new(),
        };

        // First render emits exactly one read-only list query and paints real pixels.
        let out1 = ctx.frame(&mut target, &mut app);
        assert!(out1.drawn);
        assert_eq!(app.emitted.len(), 1);
        assert_eq!(app.emitted[0].0, "nssm-manager.list");
        assert!(EXPECTED_TOOL_COMMANDS.contains(&app.emitted[0].0.as_str()));
        let empty_pixels = target.snapshot().pixels.clone();
        assert_eq!(target.snapshot().width, 1024);
        assert_eq!(target.snapshot().height, 720);
        assert!(distinct_colors(&empty_pixels) > 2);

        // Unchanged second frame is idle-stable with zero emitted writes.
        let out2 = ctx.frame(&mut target, &mut app);
        assert_eq!(out2.damaged, 0.0);
        assert_eq!(app.emitted.len(), 1);

        // Populate list + loaded service and verify every tab renders cleanly.
        let svc = sample_snapshot("SvcOffscreen", NssmServiceState::Running, false);
        app.snapshot = json!({
            "_command": "nssm-manager.list",
            "_busy": false,
            "payload": [svc]
        });
        ctx.frame(&mut target, &mut app);
        app.snapshot = json!({
            "_command": "nssm-manager.get",
            "_busy": false,
            "name": "SvcOffscreen",
            "displayName": "SvcOffscreen Display",
            "application": "C:\\demo\\app.exe",
            "startupType": 0,
            "serviceAccount": "LocalSystem"
        });
        ctx.frame(&mut target, &mut app);
        let populated_pixels = target.snapshot().pixels.clone();
        assert_ne!(populated_pixels, empty_pixels);

        for tab in 0..TABS.len() {
            app.page.selected_tab = tab;
            ctx.frame(&mut target, &mut app);
            assert!(distinct_colors(&target.snapshot().pixels) > 2);
        }

        // Confirmation banner renders visibly distinct pixels.
        let sel = app.page.selected_snapshot().cloned();
        app.page.arm_approval("migrate", None, sel.as_ref());
        ctx.frame(&mut target, &mut app);
        let confirm_pixels = target.snapshot().pixels.clone();
        assert_ne!(confirm_pixels, populated_pixels);

        // Error alert renders visibly distinct pixels.
        app.snapshot = json!({
            "_command": "nssm-manager.migrate",
            "_busy": false,
            "_error": "permission.cancelled: UAC cancelled"
        });
        ctx.frame(&mut target, &mut app);
        let err_pixels = target.snapshot().pixels.clone();
        assert_ne!(err_pixels, confirm_pixels);

        // Narrow viewport layout renders without panicking.
        let mut narrow = Offscreen::new(560.0, 720.0, 1.0).unwrap();
        let mut narrow_ctx = Context::new(Theme::light());
        narrow_ctx.frame(&mut narrow, &mut app);
        assert_eq!(narrow.snapshot().width, 560);
        assert!(distinct_colors(&narrow.snapshot().pixels) > 2);
    }

    #[test]
    fn service_list_guides_standard_user() {
        let native_snapshot = |name: &str, display: &str, state: NssmServiceState, pid: u32, image: &str| {
            NssmServiceSnapshot {
                name: name.to_string(),
                display_name: display.to_string(),
                description: String::new(),
                application: String::new(),
                image_path: image.to_string(),
                state,
                startup_type: NssmStartupType::Manual,
                process_id: pid,
                is_nssm_compatible: false,
                is_managed_by_c_sharp: false,
            }
        };

        // 1. Default copy avoids admin/Broker/prerequisite wording while retaining preview guidance.
        let forbidden = ["Broker", "管理员", "审批", "提权", "未安装", "缺失"];
        for copy in [
            DEFAULT_STATUS_MESSAGE,
            DEFAULT_COMPAT_NOTE,
            NATIVE_SERVICE_NOTE,
            LIST_GUIDANCE_NOTE,
            FOOTER_GUIDANCE_NOTE,
            EMPTY_LIST_TITLE,
            EMPTY_LIST_DESC,
        ] {
            for word in forbidden {
                assert!(
                    !copy.contains(word),
                    "unexpected user-facing wording '{word}' in '{copy}'"
                );
            }
        }
        assert!(DEFAULT_STATUS_MESSAGE.contains("刷新"));
        assert!(EMPTY_LIST_DESC.contains("刷新"));
        assert!(LIST_GUIDANCE_NOTE.contains("预览"));
        assert!(FOOTER_GUIDANCE_NOTE.contains("预览"));

        // 2. Explicit refresh emits read-only includeNative=true list request and never loops on empty.
        let mut page = Page::default();
        let empty_list = json!({
            "_command": "nssm-manager.list",
            "_busy": false,
            "payload": []
        });
        page.ingest_snapshot(&empty_list, false, None);
        assert!(page.pending_native_fallback);
        let mut emitted = None;
        page.emit_list(&mut emitted);
        assert_eq!(
            emitted,
            Some((
                "nssm-manager.list".to_string(),
                json!({ "includeNative": true })
            ))
        );
        assert!(page.requested_include_native);
        page.pending_native_fallback = false;
        let second_empty = json!({
            "_command": "nssm-manager.list",
            "_busy": false,
            "payload": [],
            "_route": "refresh"
        });
        page.ingest_snapshot(&second_empty, false, None);
        assert!(!page.pending_native_fallback);
        assert!(page.status_message.contains("刷新"));

        // 3. Machine without custom NSSM services shows ordinary native services directly.
        let spooler = native_snapshot(
            "Spooler",
            "Print Spooler",
            NssmServiceState::Running,
            1200,
            r"C:\Windows\System32\spoolsv.exe",
        );
        let wuauserv = native_snapshot(
            "wuauserv",
            "Windows Update",
            NssmServiceState::Stopped,
            0,
            r"C:\Windows\system32\svchost.exe -k netsvcs",
        );
        let paused_svc = native_snapshot(
            "BitsPaused",
            "Background Transfer",
            NssmServiceState::Paused,
            2400,
            r"C:\Windows\system32\svchost.exe -k netsvcs",
        );
        let pending_svc = native_snapshot(
            "UpdatingSvc",
            "Updater",
            NssmServiceState::StartPending,
            3100,
            r"C:\Windows\system32\updater.exe",
        );
        let unknown_svc = native_snapshot(
            "UnknownSvc",
            "Legacy Probe",
            NssmServiceState::Unknown,
            0,
            "",
        );
        page.pending_get_after_refresh = Some("Spooler".to_string());
        page.ingest_snapshot(
            &json!({
                "_command": "nssm-manager.list",
                "_busy": false,
                "payload": [spooler.clone(), wuauserv.clone(), paused_svc, pending_svc, unknown_svc]
            }),
            false,
            None,
        );
        assert_eq!(page.services.len(), 5);
        assert_eq!(page.selected_service_name.as_deref(), Some("Spooler"));
        assert!(page.loaded.is_none());
        assert!(page.pending_get_after_refresh.is_none());
        assert!(page.status_message.contains("系统服务"));
        assert_eq!(page.compatibility_note, NATIVE_SERVICE_NOTE);
        for word in forbidden {
            assert!(!page.status_message.contains(word));
        }

        // 4. Status filters cover every state and combine cleanly with search text (including image_path).
        let names = |p: &Page| -> Vec<String> {
            p.filtered_services().into_iter().map(|s| s.name).collect()
        };
        assert_eq!(names(&page).len(), 5);
        page.state_filter = ServiceStateFilter::Running;
        assert_eq!(names(&page), vec!["Spooler"]);
        page.state_filter = ServiceStateFilter::Stopped;
        assert_eq!(names(&page), vec!["wuauserv"]);
        page.state_filter = ServiceStateFilter::Paused;
        assert_eq!(names(&page), vec!["BitsPaused"]);
        page.state_filter = ServiceStateFilter::Pending;
        assert_eq!(names(&page), vec!["UpdatingSvc"]);
        page.state_filter = ServiceStateFilter::Unknown;
        assert_eq!(names(&page), vec!["UnknownSvc"]);
        page.state_filter = ServiceStateFilter::All;
        assert!(ServiceStateFilter::Pending.matches(NssmServiceState::StopPending));
        assert!(ServiceStateFilter::Pending.matches(NssmServiceState::ContinuePending));
        assert!(ServiceStateFilter::Pending.matches(NssmServiceState::PausePending));

        page.search_text = "svchost".to_string();
        assert_eq!(names(&page), vec!["wuauserv", "BitsPaused"]);
        page.state_filter = ServiceStateFilter::Stopped;
        assert_eq!(names(&page), vec!["wuauserv"]);
        page.search_text.clear();
        page.state_filter = ServiceStateFilter::All;

        // 5. Mixed list sorts NSSM-compatible services ahead of native services while keeping both.
        let compat = sample_snapshot("CustomApp", NssmServiceState::Running, true);
        page.ingest_snapshot(
            &json!({
                "_command": "nssm-manager.list",
                "_busy": false,
                "payload": [wuauserv, compat]
            }),
            false,
            None,
        );
        assert_eq!(names(&page), vec!["CustomApp", "wuauserv"]);
        assert!(page.status_message.contains("1 个自定义托管"));
        assert!(page.status_message.contains("1 个系统服务"));

        // 6. Health message stays plain Chinese without asking for elevation.
        page.ingest_snapshot(
            &json!({
                "_command": "nssm-manager.health",
                "_busy": false,
                "payload": {
                    "platform": "windows",
                    "elevated": false,
                    "supported": true,
                    "migrationSnapshots": []
                }
            }),
            false,
            None,
        );
        for word in forbidden {
            assert!(!page.status_message.contains(word));
        }

        // 7. Offscreen first render emits list(includeNative=true) once, is idle-stable,
        //    and renders empty, native-only, and filtered states cleanly when fonts exist.
        if let Ok(mut target) = Offscreen::new(1024.0, 720.0, 1.0) {
            let mut ctx = Context::new(Theme::light());
            let mut app = Harness {
                page: Page::default(),
                snapshot: json!({}),
                emitted: Vec::new(),
            };
            ctx.frame(&mut target, &mut app);
            assert_eq!(
                app.emitted,
                vec![(
                    "nssm-manager.list".to_string(),
                    json!({ "includeNative": true })
                )]
            );
            let initial_pixels = target.snapshot().pixels.clone();

            let idle_out = ctx.frame(&mut target, &mut app);
            assert_eq!(idle_out.damaged, 0.0);
            assert_eq!(app.emitted.len(), 1);

            app.snapshot = json!({
                "_command": "nssm-manager.list",
                "_busy": false,
                "payload": [spooler]
            });
            ctx.frame(&mut target, &mut app);
            assert_eq!(app.emitted.len(), 1);
            assert!(app.page.loaded.is_none());
            let native_pixels = target.snapshot().pixels.clone();
            assert_ne!(native_pixels, initial_pixels);

            app.page.state_filter = ServiceStateFilter::Stopped;
            ctx.frame(&mut target, &mut app);
            let filtered_pixels = target.snapshot().pixels.clone();
            assert_ne!(filtered_pixels, native_pixels);
            assert!(distinct_colors(&filtered_pixels) > 2);
        }

        // 8. Pre-loaded empty list on first render triggers a single read-only fallback query.
        if let Ok(mut target) = Offscreen::new(960.0, 640.0, 1.0) {
            let mut ctx = Context::new(Theme::light());
            let mut app = Harness {
                page: Page::default(),
                snapshot: json!({
                    "_command": "nssm-manager.list",
                    "_busy": false,
                    "payload": []
                }),
                emitted: Vec::new(),
            };
            ctx.frame(&mut target, &mut app);
            assert_eq!(
                app.emitted,
                vec![(
                    "nssm-manager.list".to_string(),
                    json!({ "includeNative": true })
                )]
            );
            ctx.frame(&mut target, &mut app);
            assert_eq!(app.emitted.len(), 1);
        }
    }
}
