//! Native CPUI monitoring and control page for the MyPowerTools DDNS service.
//!
//! Host integration calls [`Page::show`] with the latest `ddns.status`, `ddns.list`, or
//! `ddns.update` result object (or a combined envelope containing `_busy`, `_error`, `theme`,
//! `status`, `list`, and `update`). The page is read-only by default, never echoes credentials,
//! and requires explicit confirmation before emitting `ddns.update`.
//!
//! Field schemas follow `tools/ddns/ddns.ps1` (the canonical DDNS implementation present in this
//! checkout; `tools/ddns/src/service.rs` is not present in this checkout), with `snake_case`
//! aliases accepted alongside `camelCase`.

use cpui::{IconName, Style, Tone, Ui};
use serde_json::{Map, Value, json};

use crate::theme;

const UPDATE_CONFIRM_DIALOG_KEY: &str = "mpt-ddns-update-confirm";
const REDACTED: &str = "[已隐藏]";
const MAX_SCAN_DEPTH: usize = 16;

/// Normalized credential keys (ASCII lowercase, `_` and `-` stripped).
const SECRET_KEY_NAMES: &[&str] = &[
    "secretid",
    "secrettoken",
    "logintoken",
    "secret",
    "token",
    "password",
    "passwd",
    "apikey",
    "accesskey",
    "accesskeyid",
    "accesskeysecret",
    "secretkey",
    "clientsecret",
    "authtoken",
    "dnspodtoken",
    "bearertoken",
    "authorization",
    "proxyauthorization",
    "cookie",
    "setcookie",
    "credential",
    "credentials",
    "privatekey",
];

/// Inline key prefixes redacted in free-form diagnostic strings (ordered longest-first).
const SECRET_INLINE_KEYS: &[&str] = &[
    "proxy-authorization",
    "proxy_authorization",
    "access_key_secret",
    "accesskeysecret",
    "access_key_id",
    "accesskeyid",
    "client_secret",
    "clientsecret",
    "authorization",
    "dnspod_token",
    "dnspodtoken",
    "bearer_token",
    "bearertoken",
    "secret_token",
    "secrettoken",
    "login_token",
    "logintoken",
    "secret_key",
    "secretkey",
    "auth_token",
    "authtoken",
    "secret_id",
    "secretid",
    "access_key",
    "accesskey",
    "api_key",
    "apikey",
    "password",
    "passwd",
    "secret",
    "token",
];

#[derive(Debug, Clone, PartialEq, Eq)]
enum AttemptKind {
    Status,
    List,
    Update,
}

impl AttemptKind {
    fn label(&self) -> &'static str {
        match self {
            AttemptKind::Status => "刷新 DDNS 状态",
            AttemptKind::List => "查询 DNS 记录列表",
            AttemptKind::Update => "执行 DDNS 更新",
        }
    }

    fn requires_confirm(&self) -> bool {
        matches!(self, AttemptKind::Update)
    }

    fn into_command(self) -> (String, Value) {
        let name = match self {
            AttemptKind::Status => "ddns.status",
            AttemptKind::List => "ddns.list",
            AttemptKind::Update => "ddns.update",
        };
        (name.to_owned(), json!({}))
    }
}

#[derive(Debug, Clone)]
struct LastAttempt {
    kind: AttemptKind,
    saw_busy: bool,
    failed: bool,
    error_message: String,
}

impl LastAttempt {
    fn new(kind: AttemptKind) -> Self {
        Self {
            kind,
            saw_busy: false,
            failed: false,
            error_message: String::new(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct DdnsStatus {
    schema_version: Option<u64>,
    provider: Option<String>,
    configured: Option<bool>,
    checked_at: Option<String>,
    checked_at_utc: Option<String>,
    wan_ip: Option<String>,
    domain_ip: Option<String>,
    record: Option<String>,
    record_id: Option<String>,
    updated: Option<bool>,
    message: Option<String>,
}

impl DdnsStatus {
    fn has_any_value(&self) -> bool {
        self.schema_version.is_some()
            || self.provider.is_some()
            || self.configured.is_some()
            || self.checked_at.is_some()
            || self.checked_at_utc.is_some()
            || self.wan_ip.is_some()
            || self.domain_ip.is_some()
            || self.record.is_some()
            || self.record_id.is_some()
            || self.updated.is_some()
            || self.message.is_some()
    }

    fn ip_matches(&self) -> Option<bool> {
        match (self.wan_ip.as_deref(), self.domain_ip.as_deref()) {
            (Some(wan), Some(dom)) => Some(wan == dom),
            _ => None,
        }
    }

    fn summary_badge(&self) -> (&'static str, Tone) {
        if self.configured == Some(false) {
            return ("未配置", Tone::Warning);
        }
        if self.updated == Some(true) {
            return ("已更新", Tone::Success);
        }
        if let Some(matches) = self.ip_matches() {
            if matches {
                return ("IP 已一致", Tone::Success);
            }
            return ("IP 不一致", Tone::Warning);
        }
        if self.wan_ip.is_none() && self.checked_at.is_none() && self.checked_at_utc.is_none() {
            return ("尚未运行", Tone::Neutral);
        }
        if self.updated == Some(false) {
            return ("无需更新", Tone::Neutral);
        }
        ("已就绪", Tone::Accent)
    }

    fn display_time(&self) -> Option<&str> {
        self.checked_at.as_deref().or(self.checked_at_utc.as_deref())
    }

    /// Returns `true` when `domain_ip` reflects the record value observed *before* a write
    /// (`ddns.ps1` records the pre-write `domainIp` alongside `updated: true`).
    fn domain_ip_is_previous(&self) -> bool {
        self.updated == Some(true) && self.ip_matches() == Some(false)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct DdnsRecord {
    id: Option<String>,
    name: Option<String>,
    domain: Option<String>,
    record_type: Option<String>,
    line: Option<String>,
    value: Option<String>,
    ttl: Option<String>,
    enabled: Option<bool>,
    status_text: Option<String>,
    updated_on: Option<String>,
    remark: Option<String>,
}

impl DdnsRecord {
    fn display_name(&self) -> String {
        match (self.name.as_deref(), self.domain.as_deref()) {
            (Some("@"), Some(domain)) => domain.to_owned(),
            (Some(name), Some(domain)) => {
                let suffix = format!(".{domain}");
                if name.eq_ignore_ascii_case(domain)
                    || name
                        .to_ascii_lowercase()
                        .ends_with(&suffix.to_ascii_lowercase())
                {
                    name.to_owned()
                } else {
                    format!("{name}.{domain}")
                }
            }
            (Some(name), None) => name.to_owned(),
            (None, Some(domain)) => domain.to_owned(),
            (None, None) => "—".to_owned(),
        }
    }

    fn is_a_record(&self) -> bool {
        self.record_type
            .as_deref()
            .is_some_and(|t| t.eq_ignore_ascii_case("A"))
    }
}

#[derive(Debug, Clone, Default)]
struct DdnsSnapshot {
    busy: bool,
    error: String,
    theme: String,
    command: Option<String>,
    status: Option<DdnsStatus>,
    last_update: Option<DdnsStatus>,
    records: Option<Vec<DdnsRecord>>,
    has_hidden_credentials: bool,
}

impl DdnsSnapshot {
    fn from_value(data: &Value) -> Self {
        let mut secrets = Vec::new();
        let has_hidden_credentials = collect_secret_values(data, &mut secrets, 0);

        let mut snap = Self {
            has_hidden_credentials,
            theme: "system".to_owned(),
            ..Default::default()
        };

        let Some(root) = data.as_object() else {
            if data.is_array() {
                snap.records = parse_records_array(data, &secrets);
            }
            return snap;
        };

        snap.busy = get_opt_bool_any(root, &["_busy", "busy"]).unwrap_or(false);
        snap.theme = get_opt_str(root, "theme").unwrap_or_else(|| "system".to_owned());
        snap.command = get_opt_str_any(root, &["_command", "command"]);
        if let Some(err) = get_opt_str_any(root, &["_error", "error"]) {
            snap.error = sanitize_text(&err, &secrets);
        }

        // Unwrap RPC result envelopes (`{ command, result }` / `{ ok, data }`) when the top level
        // does not already hold direct status or nested DDNS sections.
        let payload = resolve_payload_object(root, data);
        if payload.is_array() {
            snap.records = parse_records_array(payload, &secrets);
            return snap;
        }

        let Some(obj) = payload.as_object() else {
            return snap;
        };

        // Check nested envelope sections first (`status`, `list`/`records`, `update`).
        let nested_status = find_object_any(obj, &["status", "ddnsStatus", "ddns.status"]);
        if let Some(st_val) = nested_status
            && is_status_object(st_val)
        {
            snap.status = parse_status_value(st_val, &secrets);
        }

        let nested_update = find_object_any(obj, &["update", "ddnsUpdate", "ddns.update"]);
        if let Some(up_val) = nested_update
            && is_status_object(up_val)
        {
            snap.last_update = parse_status_value(up_val, &secrets);
        }

        if let Some(list_val) = find_value_any(obj, &["list", "ddnsList", "ddns.list", "records"])
            && !list_val.is_null()
        {
            snap.records = parse_list_value(list_val, &secrets);
        }

        // Fall back to parsing the payload itself as a single direct command result.
        if snap.status.is_none() && is_status_object(payload) {
            snap.status = parse_status_value(payload, &secrets);
        } else if snap.records.is_none() && is_record_object(obj) {
            if let Some(rec) = parse_record_object(obj, &secrets) {
                snap.records = Some(vec![rec]);
            }
        }

        snap
    }

    fn effective_configured(&self) -> Option<bool> {
        self.status
            .as_ref()
            .and_then(|s| s.configured)
            .or_else(|| self.last_update.as_ref().and_then(|s| s.configured))
    }

    fn primary_status(&self) -> Option<&DdnsStatus> {
        self.status.as_ref().or(self.last_update.as_ref())
    }

    fn current_wan_ip(&self) -> Option<&str> {
        self.last_update
            .as_ref()
            .and_then(|u| u.wan_ip.as_deref())
            .or_else(|| self.status.as_ref().and_then(|s| s.wan_ip.as_deref()))
    }

    fn is_update_only_result(&self) -> bool {
        self.status.is_some()
            && self.last_update.is_none()
            && self
                .command
                .as_deref()
                .is_some_and(|c| c.eq_ignore_ascii_case("ddns.update"))
    }
}

/// Stateful UI controller for the compact DDNS monitoring and control page.
#[derive(Debug, Default)]
pub struct Page {
    pending_update_confirm: bool,
    retry_error: Option<String>,
    last_attempt: Option<LastAttempt>,
}

impl Page {
    /// Renders the DDNS monitoring and control page from the latest `ddns.status`, `ddns.list`,
    /// or `ddns.update` result object and returns at most one `(command, args)` action emitted
    /// by explicit user interaction during this frame.
    pub fn show(&mut self, ui: &mut Ui<'_>, data: &Value) -> Option<(String, Value)> {
        let snap = DdnsSnapshot::from_value(data);
        self.reconcile_attempt(&snap);
        let themed = theme::page_theme(ui.theme(), &snap.theme);

        ui.with_theme(themed, |ui| {
            let t = ui.theme();
            let had_confirm = self.pending_update_confirm;
            let configured = snap.effective_configured();
            let can_update = configured != Some(false);

            let mut request_update_confirm = false;
            let mut retry_triggered = false;
            let mut dismiss_failed = false;
            let mut direct_cmd: Option<AttemptKind> = None;

            let failed_attempt = self.last_attempt.as_ref().filter(|a| a.failed).map(|a| {
                let err = if a.error_message.is_empty() {
                    snap.error.as_str()
                } else {
                    a.error_message.as_str()
                };
                (a.kind.label(), err, a.kind.requires_confirm())
            });

            let page_cmd = ui.scroll().fill().bg(t.background).children(|ui| {
                ui.column()
                    .w_fill()
                    .max_w(1020)
                    .p(16)
                    .gap(12)
                    .children(|ui| {
                        let mut emitted: Option<(String, Value)> = None;

                        // Header row with title, static busy/read-only badges, and back button.
                        ui.row()
                            .w_fill()
                            .justify_between()
                            .items_center()
                            .gap(12)
                            .children(|ui| {
                                ui.row().gap(8).items_center().children(|ui| {
                                    ui.icon(IconName::Server).size(18).text_color(t.accent);
                                    ui.column().gap(1).children(|ui| {
                                        ui.flow().gap(6).children(|ui| {
                                            ui.heading("DDNS 管理");
                                            ui.badge("默认只读").icon(IconName::Lock);
                                            if snap.busy {
                                                // Static indicator avoids idle repaint loops.
                                                ui.badge("执行中").primary().icon(IconName::Loader);
                                            }
                                        });
                                        ui.text(
                                            "查看域名解析同步状态与 A 记录，更新需二次确认，不回显凭据。",
                                        )
                                        .text_sm()
                                        .muted();
                                    });
                                });
                                if ui
                                    .button("返回系统状态")
                                    .icon(IconName::ChevronLeft)
                                    .outline()
                                    .small()
                                    .clicked()
                                    && emitted.is_none()
                                {
                                    emitted = Some((
                                        "navigate".to_owned(),
                                        json!({ "id": "system" }),
                                    ));
                                }
                            });

                        // Action toolbar: read-only status/list immediate, update confirmation-gated.
                        ui.flow().w_fill().gap(8).children(|ui| {
                            if ui
                                .button("刷新状态")
                                .icon(IconName::Refresh)
                                .outline()
                                .small()
                                .disabled(snap.busy)
                                .clicked()
                                && emitted.is_none()
                                && direct_cmd.is_none()
                            {
                                direct_cmd = Some(AttemptKind::Status);
                            }
                            if ui
                                .button("查看记录")
                                .icon(IconName::FileText)
                                .outline()
                                .small()
                                .disabled(snap.busy)
                                .clicked()
                                && emitted.is_none()
                                && direct_cmd.is_none()
                            {
                                direct_cmd = Some(AttemptKind::List);
                            }
                            if ui
                                .button("执行更新")
                                .icon(IconName::Play)
                                .primary()
                                .small()
                                .disabled(snap.busy || !can_update)
                                .clicked()
                            {
                                request_update_confirm = true;
                            }
                        });

                        ui.separator();

                        if snap.busy {
                            ui.alert("正在等待宿主完成 DDNS 操作，操作控件已暂时锁定。")
                                .primary()
                                .icon(IconName::Info);
                        }

                        if snap.has_hidden_credentials {
                            ui.alert("检测到敏感凭据字段，已按安全策略隐藏，不在界面回显。")
                                .icon(IconName::Lock);
                        }

                        if !snap.error.is_empty() {
                            if let Some((label, err, requires_confirm)) = failed_attempt {
                                show_failed_banner(
                                    ui,
                                    label,
                                    err,
                                    requires_confirm,
                                    snap.busy,
                                    &mut retry_triggered,
                                    &mut dismiss_failed,
                                );
                            } else {
                                ui.alert(&snap.error).title("操作失败").danger();
                            }
                        }

                        if configured == Some(false) {
                            ui.alert(
                                "DDNS 尚未完成配置，已禁用更新操作。请先在本机配置文件中补全域名与密钥。",
                            )
                            .title("未配置")
                            .warning();
                        }

                        if let Some(primary) = snap.primary_status() {
                            show_metric_grid(ui, primary);
                        }

                        if let Some(status) = &snap.status {
                            let heading = if snap.is_update_only_result() {
                                "最近更新结果"
                            } else {
                                "当前状态"
                            };
                            show_status_card(ui, heading, status);
                        }

                        if let Some(update) = &snap.last_update {
                            show_status_card(ui, "最近更新结果", update);
                        }

                        if snap.status.is_none()
                            && snap.last_update.is_none()
                            && snap.records.is_none()
                        {
                            ui.empty("暂无 DDNS 状态数据")
                                .icon(IconName::Server)
                                .description(
                                    "点击“刷新状态”查询同步状态，或点击“查看记录”只读列出 DNS 记录。",
                                );
                        } else if snap.status.is_none() && snap.last_update.is_none() {
                            ui.row()
                                .w_fill()
                                .px(12)
                                .py(9)
                                .gap(8)
                                .items_center()
                                .bg_surface()
                                .border(1, t.border)
                                .rounded_lg()
                                .children(|ui| {
                                    ui.icon(IconName::Info)
                                        .size(15)
                                        .text_color(t.muted_foreground);
                                    ui.text("当前未包含 ddns.status 状态快照，可点击“刷新状态”获取。")
                                        .text_sm()
                                        .muted();
                                });
                        }

                        if let Some(records) = &snap.records {
                            show_records_panel(ui, records, snap.current_wan_ip());
                        } else if snap.status.is_some() || snap.last_update.is_some() {
                            ui.row()
                                .w_fill()
                                .px(12)
                                .py(9)
                                .gap(8)
                                .items_center()
                                .bg_surface()
                                .border(1, t.border)
                                .rounded_lg()
                                .children(|ui| {
                                    ui.icon(IconName::FileText)
                                        .size(15)
                                        .text_color(t.muted_foreground);
                                    ui.text("尚未加载 DNS 记录列表，可点击“查看记录”进行只读查询。")
                                        .text_sm()
                                        .muted();
                                });
                        }

                        emitted
                    })
            });

            if dismiss_failed {
                self.last_attempt = None;
            } else if retry_triggered
                && let Some(attempt) = self.last_attempt.as_ref()
            {
                if attempt.kind.requires_confirm() {
                    let err = if attempt.error_message.is_empty() {
                        snap.error.clone()
                    } else {
                        attempt.error_message.clone()
                    };
                    self.retry_error = (!err.is_empty()).then_some(err);
                    self.pending_update_confirm = true;
                } else {
                    let kind = attempt.kind.clone();
                    self.last_attempt = Some(LastAttempt::new(kind.clone()));
                    return Some(kind.into_command());
                }
            } else if let Some(kind) = direct_cmd.take() {
                self.last_attempt = Some(LastAttempt::new(kind.clone()));
                return Some(kind.into_command());
            } else if request_update_confirm && can_update && !snap.busy {
                self.retry_error = None;
                self.pending_update_confirm = true;
            }

            if !had_confirm && self.pending_update_confirm {
                ui.open_dialog(UPDATE_CONFIRM_DIALOG_KEY);
            }

            if self.show_update_confirm_dialog(ui, &snap, can_update) {
                self.last_attempt = Some(LastAttempt::new(AttemptKind::Update));
                return Some(AttemptKind::Update.into_command());
            }

            page_cmd
        })
    }

    fn reconcile_attempt(&mut self, snap: &DdnsSnapshot) {
        let mut clear = false;
        if let Some(attempt) = self.last_attempt.as_mut() {
            if snap.busy {
                attempt.saw_busy = true;
                attempt.failed = false;
            } else if !snap.error.is_empty() {
                attempt.failed = true;
                attempt.error_message = snap.error.clone();
            } else if attempt.saw_busy {
                clear = true;
            }
        }
        if clear {
            self.last_attempt = None;
        }
    }

    fn show_update_confirm_dialog(
        &mut self,
        ui: &mut Ui<'_>,
        snap: &DdnsSnapshot,
        can_update: bool,
    ) -> bool {
        if !self.pending_update_confirm {
            return false;
        }

        let retry_error = self.retry_error.clone();
        let target = snap.primary_status();
        let confirm_disabled = snap.busy || !can_update;

        let outcome = ui
            .dialog(UPDATE_CONFIRM_DIALOG_KEY)
            .title("确认执行 DDNS 更新？")
            .children(|ui| {
                ui.column().w_fill().gap(10).children(|ui| {
                    if let Some(err) = &retry_error {
                        ui.alert(format_args!("上次尝试失败：{err}。请确认是否重试。"))
                            .title("需要重新确认")
                            .danger();
                    }

                    if !can_update {
                        ui.alert("DDNS 尚未完成配置，当前无法执行更新。")
                            .warning();
                    }

                    ui.text(
                        "将读取当前 IP 并调用 DNS 服务商接口创建或修改目标 A 记录。若宿主配置启用了清理同名多余记录，写入时可能删除多余的同名 A 记录。",
                    )
                    .w_fill();

                    if let Some(st) = target
                        && (st.provider.is_some()
                            || st.record.is_some()
                            || st.wan_ip.is_some()
                            || st.domain_ip.is_some())
                    {
                        ui.description_list().children(|list| {
                            if let Some(provider) = &st.provider {
                                list.item("服务提供商").text(provider);
                            }
                            if let Some(record) = &st.record {
                                list.item("目标记录").children(|ui| {
                                    ui.text(record).mono();
                                });
                            }
                            if let Some(wan) = &st.wan_ip {
                                list.item("当前探测 IP").children(|ui| {
                                    ui.text(wan).mono().tabular_nums(true);
                                });
                            }
                            if let Some(dom) = &st.domain_ip {
                                let label = if st.domain_ip_is_previous() {
                                    "更新前 DNS IP"
                                } else {
                                    "当前 DNS IP"
                                };
                                list.item(label).children(|ui| {
                                    ui.text(dom).mono().tabular_nums(true);
                                });
                            }
                        });
                    }

                    if target.is_some_and(|st| {
                        st.ip_matches() == Some(true) && st.updated != Some(true)
                    }) {
                        ui.alert("当前记录已与探测 IP 一致，通常不会写入变更。")
                            .icon(IconName::Info);
                    }

                    let (cancel_resp, confirmed) =
                        ui.row().w_fill().gap(8).justify_end().children(|ui| {
                            let cancel = ui.button("取消").outline().response();
                            let confirm = ui
                                .button("确认更新")
                                .primary()
                                .disabled(confirm_disabled)
                                .clicked();
                            (cancel, confirm)
                        });
                    ui.focus_on_open(&cancel_resp);
                    (cancel_resp.clicked(), confirmed)
                })
            });

        if let Some((cancel_clicked, confirm_clicked)) = outcome {
            if confirm_clicked && !confirm_disabled {
                ui.close_dialog(UPDATE_CONFIRM_DIALOG_KEY);
                self.pending_update_confirm = false;
                self.retry_error = None;
                return true;
            }
            if cancel_clicked {
                ui.close_dialog(UPDATE_CONFIRM_DIALOG_KEY);
                self.pending_update_confirm = false;
                self.retry_error = None;
                return false;
            }
        }
        if ui.dialog_dismissed(UPDATE_CONFIRM_DIALOG_KEY) {
            self.pending_update_confirm = false;
            self.retry_error = None;
        }
        false
    }
}

fn show_failed_banner(
    ui: &mut Ui<'_>,
    label: &str,
    error: &str,
    requires_confirm: bool,
    busy: bool,
    retry_triggered: &mut bool,
    dismiss_failed: &mut bool,
) {
    let t = ui.theme();
    ui.row()
        .w_fill()
        .px(12)
        .py(10)
        .justify_between()
        .items_start()
        .gap(12)
        .bg(t.danger.alpha(0.08))
        .border(1, t.danger.alpha(0.45))
        .rounded_md()
        .children(|ui| {
            ui.row().gap(8).items_start().w_fill().children(|ui| {
                ui.icon(IconName::Error).size(16).text_color(t.danger);
                ui.column().w_fill().gap(2).children(|ui| {
                    ui.text(format_args!("上次操作失败：{label}"))
                        .font_semibold()
                        .text_color(t.danger);
                    ui.text(error).text_sm().w_fill();
                });
            });
            ui.flow().gap(6).children(|ui| {
                let retry_label = if requires_confirm {
                    "重新确认并重试"
                } else {
                    "重试操作"
                };
                if ui
                    .button(retry_label)
                    .icon(if requires_confirm {
                        IconName::RotateCcw
                    } else {
                        IconName::Refresh
                    })
                    .danger()
                    .small()
                    .disabled(busy)
                    .clicked()
                {
                    *retry_triggered = true;
                }
                if ui.button("忽略").ghost().small().clicked() {
                    *dismiss_failed = true;
                }
            });
        });
}

fn show_metric_grid(ui: &mut Ui<'_>, status: &DdnsStatus) {
    let (state_text, state_tone) = status.summary_badge();
    let warn_state = state_tone == Tone::Warning;
    let domain_label = if status.domain_ip_is_previous() {
        "更新前 DNS IP"
    } else {
        "DNS 记录 IP"
    };

    ui.grid(140).w_fill().gap(10).children(|ui| {
        metric_tile(
            ui,
            "同步状态",
            state_text,
            if warn_state {
                IconName::Warning
            } else {
                IconName::Check
            },
            warn_state,
            false,
        );
        metric_tile(
            ui,
            "公网 / 网卡 IP",
            status.wan_ip.as_deref().unwrap_or("—"),
            IconName::Server,
            false,
            true,
        );
        metric_tile(
            ui,
            domain_label,
            status.domain_ip.as_deref().unwrap_or("—"),
            IconName::ShieldCheck,
            status.ip_matches() == Some(false) && status.updated != Some(true),
            true,
        );
        metric_tile(
            ui,
            "目标记录",
            status.record.as_deref().unwrap_or("—"),
            IconName::FileText,
            false,
            true,
        );
    });
}

fn show_status_card(ui: &mut Ui<'_>, heading: &str, status: &DdnsStatus) {
    let t = ui.theme();
    let (badge_text, badge_tone) = status.summary_badge();

    ui.column()
        .w_fill()
        .p(12)
        .gap(10)
        .bg_surface()
        .border(1, t.border)
        .rounded_lg()
        .children(|ui| {
            ui.row()
                .w_fill()
                .justify_between()
                .items_center()
                .gap(8)
                .children(|ui| {
                    ui.flow().gap(6).children(|ui| {
                        ui.icon(IconName::Server).size(15).text_color(t.accent);
                        ui.text(heading).font_semibold();
                        ui.badge(badge_text).tone(badge_tone);
                    });
                    if let Some(time) = status.display_time() {
                        ui.text(time).text_sm().mono().tabular_nums(true).muted();
                    }
                });

            if !status.has_any_value() {
                ui.text("暂无可用状态字段。").text_sm().muted();
                return;
            }

            ui.description_list().children(|list| {
                if let Some(provider) = &status.provider {
                    list.item("服务提供商").text(provider);
                }
                if let Some(configured) = status.configured {
                    list.item("配置状态").children(|ui| {
                        if configured {
                            ui.badge("已配置").success();
                        } else {
                            ui.badge("未配置").warning();
                        }
                    });
                }
                if let Some(record) = &status.record {
                    list.item("记录名称").children(|ui| {
                        ui.text(record).mono().selectable().w_fill();
                    });
                }
                if let Some(record_id) = &status.record_id {
                    list.item("记录 ID").children(|ui| {
                        ui.text(record_id).mono().tabular_nums(true).selectable();
                    });
                }
                if let Some(wan) = &status.wan_ip {
                    list.item("公网 / 网卡 IP").children(|ui| {
                        ui.text(wan).mono().tabular_nums(true).selectable();
                    });
                }
                if let Some(dom) = &status.domain_ip {
                    let label = if status.domain_ip_is_previous() {
                        "更新前 DNS IP"
                    } else {
                        "DNS 记录 IP"
                    };
                    list.item(label).children(|ui| {
                        ui.text(dom).mono().tabular_nums(true).selectable();
                    });
                }
                if let Some(updated) = status.updated {
                    list.item("是否写入变更").children(|ui| {
                        if updated {
                            ui.badge("已写入变更").success();
                        } else {
                            ui.badge("未变更");
                        }
                    });
                }
                if let Some(time) = status.display_time() {
                    list.item("最近检查时间").children(|ui| {
                        ui.text(time).mono().tabular_nums(true);
                    });
                }
                if let Some(ver) = status.schema_version {
                    list.item("状态版本").text(format!("v{ver}"));
                }
                if let Some(msg) = &status.message {
                    list.item("状态说明").children(|ui| {
                        ui.text(msg).selectable().w_fill();
                    });
                }
            });
        });
}

fn show_records_panel(ui: &mut Ui<'_>, records: &[DdnsRecord], current_wan_ip: Option<&str>) {
    let t = ui.theme();
    let duplicate_a_count = count_duplicate_a_records(records);

    ui.column()
        .w_fill()
        .bg_surface()
        .border(1, t.border)
        .rounded_lg()
        .children(|ui| {
            ui.row()
                .w_fill()
                .px(14)
                .py(10)
                .justify_between()
                .items_center()
                .gap(8)
                .children(|ui| {
                    ui.flow().gap(6).children(|ui| {
                        ui.icon(IconName::FileText).size(15).text_color(t.accent);
                        ui.text("DNS 记录列表").font_semibold();
                        ui.badge(format_args!("{} 条", records.len()));
                        if duplicate_a_count > 1 {
                            ui.badge("存在多条同名 A 记录")
                                .warning()
                                .icon(IconName::Warning);
                        }
                    });
                    ui.text("只读").text_sm().muted();
                });

            if records.is_empty() {
                ui.container(Style::default().w_fill().h(1).bg(t.border));
                ui.column().w_fill().px(14).py(12).children(|ui| {
                    ui.text("当前未查询到匹配的 DNS 记录。").text_sm().muted();
                });
                return;
            }

            for (idx, record) in records.iter().enumerate() {
                ui.container(Style::default().w_fill().h(1).bg(t.border));
                let key = record
                    .id
                    .clone()
                    .unwrap_or_else(|| format!("record-{idx}"));
                let matches_wan = current_wan_ip
                    .zip(record.value.as_deref())
                    .is_some_and(|(wan, val)| wan == val);

                ui.key(key, |ui| {
                    ui.column().w_fill().px(14).py(10).gap(4).children(|ui| {
                        ui.row()
                            .w_fill()
                            .justify_between()
                            .items_center()
                            .gap(12)
                            .children(|ui| {
                                ui.flow().gap(6).children(|ui| {
                                    ui.text(record.display_name()).font_semibold().mono();
                                    if let Some(record_type) = &record.record_type {
                                        ui.badge(record_type);
                                    }
                                    match record.enabled {
                                        Some(true) => {
                                            ui.badge("已启用").success();
                                        }
                                        Some(false) => {
                                            ui.badge("已停用").warning();
                                        }
                                        None => {
                                            if let Some(st) = &record.status_text {
                                                ui.badge(st);
                                            }
                                        }
                                    }
                                    if matches_wan {
                                        ui.badge("匹配当前 IP").success();
                                    }
                                });
                                ui.text(record.value.as_deref().unwrap_or("—"))
                                    .font_medium()
                                    .mono()
                                    .tabular_nums(true)
                                    .selectable();
                            });

                        let has_meta = record.id.is_some()
                            || record.line.is_some()
                            || record.ttl.is_some()
                            || record.updated_on.is_some();
                        if has_meta {
                            ui.flow().gap(14).tabular_nums(true).children(|ui| {
                                if let Some(id) = &record.id {
                                    inline_metric(ui, "ID", id);
                                }
                                if let Some(line) = &record.line {
                                    inline_metric(ui, "线路", line);
                                }
                                if let Some(ttl) = &record.ttl {
                                    inline_metric(ui, "TTL", &format!("{ttl}s"));
                                }
                                if let Some(updated_on) = &record.updated_on {
                                    inline_metric(ui, "更新时间", updated_on);
                                }
                            });
                        }

                        if let Some(remark) = &record.remark {
                            ui.text(format_args!("备注：{remark}"))
                                .text_sm()
                                .muted()
                                .w_fill();
                        }
                    });
                });
            }
        });
}

fn metric_tile(
    ui: &mut Ui<'_>,
    label: &str,
    value: &str,
    icon: IconName,
    warn: bool,
    mono: bool,
) {
    let t = ui.theme();
    ui.column()
        .w_fill()
        .px(12)
        .py(10)
        .gap(4)
        .bg_surface()
        .border(1, if warn { t.warning } else { t.border })
        .rounded_lg()
        .children(|ui| {
            ui.row().gap(6).items_center().children(|ui| {
                ui.icon(icon)
                    .size(14)
                    .text_color(if warn { t.warning } else { t.muted_foreground });
                ui.text(label).text_sm().muted();
            });
            ui.text(value)
                .text_size(15)
                .font_semibold()
                .tabular_nums(true)
                .text_color(if warn { t.warning } else { t.foreground })
                .w_fill()
                .when(mono, |el| el.mono());
        });
}

fn inline_metric(ui: &mut Ui<'_>, label: &str, value: &str) {
    ui.row().gap(4).items_center().children(|ui| {
        ui.text(format_args!("{label}：")).text_sm().muted();
        ui.text(value).text_sm().mono();
    });
}

fn count_duplicate_a_records(records: &[DdnsRecord]) -> usize {
    let mut best = 0;
    for (idx, record) in records.iter().enumerate() {
        if !record.is_a_record() && record.record_type.is_some() {
            continue;
        }
        if record.name.is_none() && record.domain.is_none() {
            continue;
        }
        let name = record.display_name().to_ascii_lowercase();
        let count = records[idx..]
            .iter()
            .filter(|other| {
                (other.is_a_record() || other.record_type.is_none())
                    && other.display_name().to_ascii_lowercase() == name
            })
            .count();
        if count > best {
            best = count;
        }
    }
    best
}

fn resolve_payload_object<'a>(root: &'a Map<String, Value>, fallback: &'a Value) -> &'a Value {
    let has_direct_ddns = has_any_key(
        root,
        &[
            "status",
            "ddnsStatus",
            "ddns.status",
            "update",
            "ddnsUpdate",
            "ddns.update",
            "list",
            "ddnsList",
            "ddns.list",
            "records",
            "wanIp",
            "wan_ip",
            "domainIp",
            "domain_ip",
            "checkedAt",
            "checked_at",
            "configured",
            "schemaVersion",
            "schema_version",
        ],
    );
    if !has_direct_ddns {
        for key in ["result", "data"] {
            if let Some(inner) = root.get(key)
                && (inner.is_object() || inner.is_array())
            {
                return inner;
            }
        }
    }
    fallback
}

fn find_value_any<'a>(map: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a Value> {
    keys.iter().find_map(|key| map.get(*key))
}

fn find_object_any<'a>(map: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a Value> {
    keys.iter()
        .find_map(|key| map.get(*key).filter(|v| v.is_object()))
}

fn has_any_key(map: &Map<String, Value>, keys: &[&str]) -> bool {
    keys.iter().any(|key| map.contains_key(*key))
}

fn is_status_object(value: &Value) -> bool {
    let Some(map) = value.as_object() else {
        return false;
    };
    has_any_key(
        map,
        &[
            "wanIp",
            "wan_ip",
            "domainIp",
            "domain_ip",
            "checkedAt",
            "checked_at",
            "checkedAtUtc",
            "checked_at_utc",
            "updated",
            "configured",
            "schemaVersion",
            "schema_version",
            "recordId",
            "record_id",
            "record",
        ],
    ) || (has_any_key(map, &["provider", "message"]) && !map.contains_key("value"))
}

fn is_record_object(map: &Map<String, Value>) -> bool {
    has_any_key(map, &["value", "ip", "address"])
        && !has_any_key(
            map,
            &[
                "wanIp",
                "wan_ip",
                "domainIp",
                "domain_ip",
                "checkedAt",
                "checked_at",
                "updated",
                "configured",
                "schemaVersion",
                "schema_version",
            ],
        )
}

fn parse_status_value(value: &Value, secrets: &[String]) -> Option<DdnsStatus> {
    let map = value.as_object()?;
    let status = DdnsStatus {
        schema_version: get_opt_u64_any(map, &["schemaVersion", "schema_version"]),
        provider: get_opt_str(map, "provider").map(|s| sanitize_text(&s, secrets)),
        configured: get_opt_bool_any(map, &["configured"]),
        checked_at: get_opt_str_any(map, &["checkedAt", "checked_at"]),
        checked_at_utc: get_opt_str_any(map, &["checkedAtUtc", "checked_at_utc"]),
        wan_ip: get_opt_str_any(map, &["wanIp", "wan_ip"]),
        domain_ip: get_opt_str_any(map, &["domainIp", "domain_ip"]),
        record: get_opt_str(map, "record").map(|s| sanitize_text(&s, secrets)),
        record_id: get_opt_id_any(map, &["recordId", "record_id"]),
        updated: get_opt_bool_any(map, &["updated"]),
        message: get_opt_str(map, "message").map(|s| sanitize_text(&s, secrets)),
    };
    status.has_any_value().then_some(status)
}

fn parse_list_value(value: &Value, secrets: &[String]) -> Option<Vec<DdnsRecord>> {
    match value {
        Value::Array(_) => parse_records_array(value, secrets),
        Value::Object(map) => {
            if let Some(records) = map.get("records") {
                return parse_list_value(records, secrets);
            }
            if is_record_object(map) {
                return parse_record_object(map, secrets).map(|r| vec![r]);
            }
            None
        }
        _ => None,
    }
}

fn parse_records_array(value: &Value, secrets: &[String]) -> Option<Vec<DdnsRecord>> {
    let items = value.as_array()?;
    let parsed = items
        .iter()
        .filter_map(Value::as_object)
        .filter_map(|obj| parse_record_object(obj, secrets))
        .collect();
    Some(parsed)
}

fn parse_record_object(map: &Map<String, Value>, secrets: &[String]) -> Option<DdnsRecord> {
    let id = get_opt_id_any(map, &["id", "recordId", "record_id"]);
    let name = get_opt_str_any(map, &["name", "sub_domain", "subDomain", "record"])
        .map(|s| sanitize_text(&s, secrets));
    let domain = get_opt_str_any(map, &["domain", "mainDomain", "main_domain"])
        .map(|s| sanitize_text(&s, secrets));
    let record_type = get_opt_str_any(map, &["type", "record_type", "recordType"]);
    let line = get_opt_str_any(map, &["line", "record_line", "recordLine"]);
    let value = get_opt_str_any(map, &["value", "ip", "address"]);
    let ttl = get_opt_id_any(map, &["ttl", "ttlSeconds", "ttl_seconds"]);

    let raw_status = get_opt_str(map, "status");
    let mut enabled = parse_opt_enabled(map.get("enabled"));
    let mut status_text = None;
    if let Some(st) = raw_status {
        match st.to_ascii_lowercase().as_str() {
            "enable" | "enabled" | "active" => {
                if enabled.is_none() {
                    enabled = Some(true);
                }
            }
            "disable" | "disabled" | "inactive" => {
                if enabled.is_none() {
                    enabled = Some(false);
                }
            }
            _ => status_text = Some(sanitize_text(&st, secrets)),
        }
    }

    let updated_on = get_opt_str_any(map, &["updated_on", "updatedOn", "updatedAt", "updated_at"]);
    let remark = get_opt_str_any(map, &["remark", "note", "comment"])
        .map(|s| sanitize_text(&s, secrets));

    if id.is_none()
        && name.is_none()
        && domain.is_none()
        && value.is_none()
        && record_type.is_none()
    {
        return None;
    }

    Some(DdnsRecord {
        id,
        name,
        domain,
        record_type,
        line,
        value,
        ttl,
        enabled,
        status_text,
        updated_on,
        remark,
    })
}

fn parse_opt_enabled(value: Option<&Value>) -> Option<bool> {
    match value? {
        Value::Bool(b) => Some(*b),
        Value::Number(n) => n.as_i64().and_then(|v| match v {
            1 => Some(true),
            0 => Some(false),
            _ => None,
        }),
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "enable" | "enabled" | "yes" => Some(true),
            "0" | "false" | "disable" | "disabled" | "no" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

fn get_opt_str(map: &Map<String, Value>, key: &str) -> Option<String> {
    map.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn get_opt_str_any(map: &Map<String, Value>, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| get_opt_str(map, key))
}

fn get_opt_id_any(map: &Map<String, Value>, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| match map.get(*key)? {
        Value::String(s) => {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        }
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    })
}

fn get_opt_bool_any(map: &Map<String, Value>, keys: &[&str]) -> Option<bool> {
    keys.iter()
        .find_map(|key| map.get(*key).and_then(Value::as_bool))
}

fn get_opt_u64_any(map: &Map<String, Value>, keys: &[&str]) -> Option<u64> {
    keys.iter().find_map(|key| match map.get(*key)? {
        Value::Number(n) => n
            .as_u64()
            .or_else(|| n.as_i64().filter(|v| *v >= 0).map(|v| v as u64)),
        Value::String(s) => s.trim().parse::<u64>().ok(),
        _ => None,
    })
}

fn is_secret_key(key: &str) -> bool {
    let normalized: String = key
        .chars()
        .filter(|ch| *ch != '_' && *ch != '-')
        .map(|ch| ch.to_ascii_lowercase())
        .collect();
    SECRET_KEY_NAMES.contains(&normalized.as_str())
}

fn collect_secret_values(value: &Value, secrets: &mut Vec<String>, depth: usize) -> bool {
    if depth >= MAX_SCAN_DEPTH {
        return false;
    }
    let mut found = false;
    match value {
        Value::Object(map) => {
            for (k, v) in map {
                if is_secret_key(k) {
                    if collect_non_empty_secret_leaves(v, secrets, depth + 1) {
                        found = true;
                    }
                } else if collect_secret_values(v, secrets, depth + 1) {
                    found = true;
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                if collect_secret_values(item, secrets, depth + 1) {
                    found = true;
                }
            }
        }
        _ => {}
    }
    found
}

fn collect_non_empty_secret_leaves(
    value: &Value,
    secrets: &mut Vec<String>,
    depth: usize,
) -> bool {
    if depth >= MAX_SCAN_DEPTH {
        return false;
    }
    match value {
        Value::Null => false,
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return false;
            }
            if trimmed.chars().count() >= 4
                && !matches!(
                    trimmed.to_ascii_lowercase().as_str(),
                    "true" | "false" | "null" | "none"
                )
                && !secrets.iter().any(|existing| existing == trimmed)
            {
                secrets.push(trimmed.to_owned());
            }
            true
        }
        Value::Number(n) => {
            let text = n.to_string();
            if text.len() >= 4 && !secrets.iter().any(|existing| existing == &text) {
                secrets.push(text);
            }
            true
        }
        Value::Bool(_) => true,
        Value::Array(items) => {
            let mut any = false;
            for item in items {
                if collect_non_empty_secret_leaves(item, secrets, depth + 1) {
                    any = true;
                }
            }
            any
        }
        Value::Object(map) => {
            let mut any = false;
            for item in map.values() {
                if collect_non_empty_secret_leaves(item, secrets, depth + 1) {
                    any = true;
                }
            }
            any
        }
    }
}

/// Redacts inline credentials (`login_token=...`, `secretId=...`, `secretToken=...`,
/// `Bearer ...`, `Basic ...`, JSON secret fields) and any exact secret values extracted from the
/// payload without panicking on multi-byte UTF-8 text.
fn sanitize_text(input: &str, known_secrets: &[String]) -> String {
    let mut out = redact_inline_patterns(input);
    // Replace longest known secret first to avoid partial prefix leftovers.
    let mut ordered: Vec<&str> = known_secrets.iter().map(String::as_str).collect();
    ordered.sort_by_key(|s| std::cmp::Reverse(s.len()));
    for secret in ordered {
        if !secret.is_empty() && out.contains(secret) {
            out = out.replace(secret, REDACTED);
        }
    }
    out
}

fn redact_inline_patterns(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut pos = 0;

    while pos < input.len() {
        let prev_char = input[..pos].chars().next_back();
        let at_boundary = prev_char.is_none_or(|c| !(c.is_ascii_alphanumeric() || c == '_'));

        if at_boundary {
            if let Some(after) = match_auth_scheme(input, pos) {
                out.push_str(&input[pos..after]);
                let rest = &input[after..];
                let ws_len = rest
                    .char_indices()
                    .find(|(_, c)| !c.is_whitespace())
                    .map_or(rest.len(), |(idx, _)| idx);
                out.push_str(&rest[..ws_len]);
                let val_start = after + ws_len;
                let val_end = scan_unquoted_end(input, val_start, false);
                if val_end > val_start {
                    out.push_str(REDACTED);
                    pos = val_end;
                } else {
                    pos = val_start;
                }
                continue;
            }

            if let Some((key, key_end)) = match_secret_inline_key(bytes, pos) {
                let is_login_token = matches!(key, "login_token" | "logintoken");
                let is_auth_header = matches!(key, "authorization" | "proxy-authorization");
                if let Some((val_start, val_end)) =
                    scan_separator_and_value(input, key_end, is_login_token, is_auth_header)
                {
                    out.push_str(&input[pos..val_start]);
                    out.push_str(REDACTED);
                    pos = val_end;
                    continue;
                }
            }
        }

        let Some(ch) = input[pos..].chars().next() else {
            break;
        };
        out.push(ch);
        pos += ch.len_utf8();
    }

    out
}

fn match_auth_scheme(input: &str, pos: usize) -> Option<usize> {
    let bytes = input.as_bytes();
    for scheme in ["bearer", "basic"] {
        let len = scheme.len();
        if bytes.len() - pos > len
            && bytes[pos..pos + len].eq_ignore_ascii_case(scheme.as_bytes())
        {
            let next = input[pos + len..].chars().next()?;
            if next.is_whitespace() {
                return Some(pos + len);
            }
        }
    }
    None
}

fn match_secret_inline_key(bytes: &[u8], pos: usize) -> Option<(&'static str, usize)> {
    for &key in SECRET_INLINE_KEYS {
        let len = key.len();
        if bytes.len() - pos >= len && bytes[pos..pos + len].eq_ignore_ascii_case(key.as_bytes()) {
            return Some((key, pos + len));
        }
    }
    None
}

fn scan_separator_and_value(
    input: &str,
    after_key: usize,
    allow_comma: bool,
    allow_auth_scheme: bool,
) -> Option<(usize, usize)> {
    let bytes = input.as_bytes();
    let mut cursor = after_key;

    // Optional closing quote when scanning JSON fragments such as `"secretToken": "..."`.
    if cursor < bytes.len() && matches!(bytes[cursor], b'"' | b'\'') {
        cursor += 1;
    }

    while cursor < input.len() {
        let ch = input[cursor..].chars().next()?;
        if ch == ' ' || ch == '\t' {
            cursor += ch.len_utf8();
        } else {
            break;
        }
    }

    if cursor >= bytes.len() {
        return None;
    }

    if matches!(bytes[cursor], b'=' | b':') {
        cursor += 1;
    } else if bytes.len() - cursor >= 3
        && (bytes[cursor..cursor + 3].eq_ignore_ascii_case(b"%3d")
            || bytes[cursor..cursor + 3].eq_ignore_ascii_case(b"%3a"))
    {
        cursor += 3;
    } else {
        return None;
    }

    while cursor < input.len() {
        let ch = input[cursor..].chars().next()?;
        if ch == ' ' || ch == '\t' {
            cursor += ch.len_utf8();
        } else {
            break;
        }
    }

    if cursor >= input.len() {
        return None;
    }

    // Quoted value (`"..."` or `'...'`).
    let first = bytes[cursor];
    if first == b'"' || first == b'\'' {
        let val_start = cursor + 1;
        let mut val_end = val_start;
        let mut escaped = false;
        while val_end < input.len() {
            let ch = input[val_end..].chars().next()?;
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == first as char {
                break;
            }
            val_end += ch.len_utf8();
        }
        return (val_end > val_start).then_some((val_start, val_end));
    }

    let mut val_end = scan_unquoted_end(input, cursor, allow_comma);
    if allow_auth_scheme && let Some(scheme_end) = match_auth_scheme(input, cursor) {
        let rest = &input[scheme_end..];
        let ws_len = rest
            .char_indices()
            .find(|(_, c)| !c.is_whitespace())
            .map_or(rest.len(), |(idx, _)| idx);
        let token_start = scheme_end + ws_len;
        let token_end = scan_unquoted_end(input, token_start, allow_comma);
        if token_end > token_start {
            val_end = token_end;
        }
    }

    (val_end > cursor).then_some((cursor, val_end))
}

fn scan_unquoted_end(input: &str, start: usize, allow_comma: bool) -> usize {
    for (offset, ch) in input[start..].char_indices() {
        let is_stop = ch.is_whitespace()
            || matches!(
                ch,
                '&' | ';' | '；' | ')' | '}' | ']' | '"' | '\'' | '，' | '。'
            )
            || (!allow_comma && ch == ',');
        if is_stop {
            return start + offset;
        }
    }
    input.len()
}

#[cfg(test)]
mod tests {
    use cpui::accesskit::{Action, ActionRequest, NodeId, Role, TreeId};
    use cpui::{App, Context, Key, Offscreen, Theme, Ui};
    use serde_json::{Value, json};

    use super::*;

    struct Harness {
        page: Page,
        data: Value,
        commands: Vec<(String, Value)>,
    }

    impl Harness {
        fn new(data: Value) -> Self {
            Self {
                page: Page::default(),
                data,
                commands: Vec::new(),
            }
        }

        fn take_command(&mut self) -> Option<(String, Value)> {
            self.commands.drain(..).next()
        }
    }

    impl App for Harness {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            if let Some(cmd) = self.page.show(ui, &self.data) {
                self.commands.push(cmd);
            }
        }
    }

    fn new_ctx(dark: bool) -> Context {
        let base = if dark { Theme::dark() } else { Theme::light() };
        Context::new(Theme {
            motion: 0.0,
            ..base
        })
    }

    fn render(ctx: &mut Context, target: &mut Offscreen, app: &mut Harness) {
        ctx.frame(target, app);
    }

    fn find_node(ctx: &Context, role: Role, label_contains: &str) -> Option<NodeId> {
        let tree = ctx.accessibility();
        tree.nodes.iter().find_map(|(id, node)| {
            if node.role() != role {
                return None;
            }
            let label = node.label().unwrap_or("");
            let value = node.value().unwrap_or("");
            (label.contains(label_contains) || value.contains(label_contains)).then_some(*id)
        })
    }

    fn all_texts(ctx: &Context) -> Vec<String> {
        let tree = ctx.accessibility();
        let mut out = Vec::new();
        for (_, node) in &tree.nodes {
            if let Some(label) = node.label()
                && !label.is_empty()
            {
                out.push(label.to_owned());
            }
            if let Some(value) = node.value()
                && !value.is_empty()
            {
                out.push(value.to_owned());
            }
        }
        out
    }

    fn click_node(
        ctx: &mut Context,
        target: &mut Offscreen,
        app: &mut Harness,
        id: NodeId,
    ) -> bool {
        let accepted = ctx.accessibility_action(ActionRequest {
            action: Action::Click,
            target_tree: TreeId::ROOT,
            target_node: id,
            data: None,
        });
        if accepted {
            render(ctx, target, app);
        }
        accepted
    }

    fn luminance(pixel: u32) -> f32 {
        let r = ((pixel >> 16) & 0xff) as f32 / 255.0;
        let g = ((pixel >> 8) & 0xff) as f32 / 255.0;
        let b = (pixel & 0xff) as f32 / 255.0;
        0.2126 * r + 0.7152 * g + 0.0722 * b
    }

    /// Representative `ddns.ps1` `Invoke-Update` / `ddns-state.json` output (RFC 5737 test IPs).
    fn sample_status_updated() -> Value {
        json!({
            "schemaVersion": 1,
            "provider": "tencent-dnspod",
            "checkedAt": "2026-12-26 12:30:00",
            "checkedAtUtc": "2026-12-26T04:30:00.0000000Z",
            "wanIp": "203.0.113.10",
            "domainIp": "203.0.113.9",
            "record": "dorm.example.com",
            "recordId": "123456789",
            "updated": true,
            "message": "updated dorm.example.com -> 203.0.113.10"
        })
    }

    /// Representative `ddns.ps1` `status` output when config is missing.
    fn sample_status_unconfigured() -> Value {
        json!({
            "schemaVersion": 1,
            "provider": "tencent-dnspod",
            "configured": false,
            "checkedAt": null,
            "wanIp": null,
            "domainIp": null,
            "updated": false,
            "message": "ddns-config.json was not found."
        })
    }

    /// Representative DNSPod `Record.List` array returned by `ddns.ps1 -Command list`.
    fn sample_records_list() -> Value {
        json!([
            {
                "id": "1001",
                "name": "dorm",
                "type": "A",
                "line": "默认",
                "value": "203.0.113.10",
                "ttl": "600",
                "enabled": "1",
                "updated_on": "2026-12-26 12:30:00",
                "remark": "主宽带出口"
            },
            {
                "id": "1002",
                "name": "dorm",
                "type": "A",
                "line": "默认",
                "value": "203.0.113.9",
                "ttl": "600",
                "enabled": "0",
                "updated_on": "2026-12-25 08:15:00"
            }
        ])
    }

    #[test]
    fn parses_real_ddns_ps1_status_unconfigured_and_never_run_payloads() {
        let updated = DdnsSnapshot::from_value(&sample_status_updated());
        let st = updated.status.as_ref().expect("status parsed");
        assert_eq!(st.schema_version, Some(1));
        assert_eq!(st.provider.as_deref(), Some("tencent-dnspod"));
        assert_eq!(st.wan_ip.as_deref(), Some("203.0.113.10"));
        assert_eq!(st.domain_ip.as_deref(), Some("203.0.113.9"));
        assert_eq!(st.record.as_deref(), Some("dorm.example.com"));
        assert_eq!(st.record_id.as_deref(), Some("123456789"));
        assert_eq!(st.updated, Some(true));
        assert!(st.domain_ip_is_previous());
        assert_eq!(st.summary_badge(), ("已更新", Tone::Success));

        let unconfigured = DdnsSnapshot::from_value(&sample_status_unconfigured());
        assert_eq!(unconfigured.effective_configured(), Some(false));
        assert_eq!(
            unconfigured.status.as_ref().unwrap().summary_badge(),
            ("未配置", Tone::Warning)
        );

        let never_run = DdnsSnapshot::from_value(&json!({
            "schemaVersion": 1,
            "checkedAt": null,
            "wanIp": null,
            "domainIp": null,
            "updated": false,
            "message": "No update has run yet."
        }));
        assert_eq!(
            never_run.status.as_ref().unwrap().summary_badge(),
            ("尚未运行", Tone::Neutral)
        );
    }

    #[test]
    fn parses_list_array_wrapped_records_single_record_and_rpc_envelope() {
        let from_array = DdnsSnapshot::from_value(&sample_records_list());
        assert!(from_array.status.is_none());
        let recs = from_array.records.expect("records array parsed");
        assert_eq!(recs.len(), 2);
        assert_eq!(recs[0].enabled, Some(true));
        assert_eq!(recs[1].enabled, Some(false));
        assert_eq!(count_duplicate_a_records(&recs), 2);

        let from_wrapped = DdnsSnapshot::from_value(&json!({
            "records": [{
                "id": 9001,
                "name": "dorm",
                "domain": "example.com",
                "type": "A",
                "value": "198.51.100.7",
                "ttl": 600,
                "status": "enable"
            }]
        }));
        let wrapped = from_wrapped.records.expect("wrapped records");
        assert_eq!(wrapped.len(), 1);
        assert_eq!(wrapped[0].display_name(), "dorm.example.com");
        assert_eq!(wrapped[0].id.as_deref(), Some("9001"));
        assert_eq!(wrapped[0].enabled, Some(true));

        // PowerShell `ConvertTo-Json` emits a single object instead of a 1-element array.
        let single = DdnsSnapshot::from_value(&json!({
            "id": "42",
            "name": "@",
            "domain": "example.com",
            "type": "A",
            "value": "198.51.100.8",
            "enabled": "1"
        }));
        let single_recs = single.records.expect("single record parsed");
        assert_eq!(single_recs.len(), 1);
        assert_eq!(single_recs[0].display_name(), "example.com");

        // RPC envelope unwraps `result` cleanly.
        let rpc = DdnsSnapshot::from_value(&json!({
            "command": "ddns.update",
            "result": sample_status_updated()
        }));
        assert!(rpc.is_update_only_result());
        assert_eq!(
            rpc.status.as_ref().unwrap().record.as_deref(),
            Some("dorm.example.com")
        );
    }

    #[test]
    fn sanitizes_credentials_across_inline_patterns_utf8_and_exact_secret_values() {
        let secrets = vec!["Z9x8C7v6B5_TEST_SECRET".to_owned()];

        assert_eq!(
            sanitize_text("updated dorm.example.com -> 203.0.113.10", &secrets),
            "updated dorm.example.com -> 203.0.113.10"
        );
        assert_eq!(
            sanitize_text(
                "DNSPod Record.List failed: login_token=123456,abcdef012345 (code 9)",
                &secrets
            ),
            "DNSPod Record.List failed: login_token=[已隐藏] (code 9)"
        );
        assert_eq!(
            sanitize_text(
                "{\"secretId\":\"AKID_FAKE_01\",\"secretToken\":\"TOK_FAKE_02\"}",
                &secrets
            ),
            "{\"secretId\":\"[已隐藏]\",\"secretToken\":\"[已隐藏]\"}"
        );
        assert_eq!(
            sanitize_text(
                "Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.fake.sig; ok=1",
                &secrets
            ),
            "Authorization: [已隐藏]; ok=1"
        );
        assert_eq!(
            sanitize_text("配置出错：secret_token=abc-123；请重试", &secrets),
            "配置出错：secret_token=[已隐藏]；请重试"
        );
        assert_eq!(
            sanitize_text(
                "https://dnsapi.cn/Record.List?format=json&login_token%3D999%2Cdeadbeef&domain=example.com",
                &secrets
            ),
            "https://dnsapi.cn/Record.List?format=json&login_token%3D[已隐藏]&domain=example.com"
        );
        assert_eq!(
            sanitize_text("remote rejected Z9x8C7v6B5_TEST_SECRET now", &secrets),
            "remote rejected [已隐藏] now"
        );
    }

    #[test]
    fn empty_snapshot_renders_cleanly_without_mock_data_or_commands() {
        let mut target = Offscreen::new(960.0, 680.0, 1.0).unwrap();
        let mut ctx = new_ctx(false);
        let mut app = Harness::new(json!({}));
        render(&mut ctx, &mut target, &mut app);

        let texts = all_texts(&ctx);
        assert!(texts.iter().any(|t| t.contains("DDNS 管理")));
        assert!(texts.iter().any(|t| t.contains("默认只读")));
        assert!(texts.iter().any(|t| t.contains("暂无 DDNS 状态数据")));
        assert!(!texts.iter().any(|t| t.contains("203.0.113")));
        assert!(app.commands.is_empty());
    }

    #[test]
    fn back_and_readonly_buttons_emit_expected_commands_and_lock_when_busy() {
        let mut target = Offscreen::new(980.0, 740.0, 1.0).unwrap();
        let mut ctx = new_ctx(false);
        let mut app = Harness::new(sample_status_updated());
        render(&mut ctx, &mut target, &mut app);

        let back = find_node(&ctx, Role::Button, "返回系统状态").expect("back button");
        assert!(click_node(&mut ctx, &mut target, &mut app, back));
        assert_eq!(
            app.take_command(),
            Some(("navigate".to_owned(), json!({ "id": "system" })))
        );

        let refresh = find_node(&ctx, Role::Button, "刷新状态").expect("refresh button");
        assert!(click_node(&mut ctx, &mut target, &mut app, refresh));
        assert_eq!(
            app.take_command(),
            Some(("ddns.status".to_owned(), json!({})))
        );

        let list = find_node(&ctx, Role::Button, "查看记录").expect("list button");
        assert!(click_node(&mut ctx, &mut target, &mut app, list));
        assert_eq!(
            app.take_command(),
            Some(("ddns.list".to_owned(), json!({})))
        );

        // Busy locks query/update controls while keeping navigation available.
        let mut busy_data = sample_status_updated();
        busy_data["_busy"] = json!(true);
        app.data = busy_data;
        render(&mut ctx, &mut target, &mut app);

        let refresh = find_node(&ctx, Role::Button, "刷新状态").expect("busy refresh");
        assert!(!click_node(&mut ctx, &mut target, &mut app, refresh));
        let update = find_node(&ctx, Role::Button, "执行更新").expect("busy update");
        assert!(!click_node(&mut ctx, &mut target, &mut app, update));
        let back = find_node(&ctx, Role::Button, "返回系统状态").expect("busy back");
        assert!(click_node(&mut ctx, &mut target, &mut app, back));
        assert_eq!(
            app.take_command(),
            Some(("navigate".to_owned(), json!({ "id": "system" })))
        );
    }

    #[test]
    fn update_requires_explicit_confirmation_and_supports_cancel_escape_and_retry() {
        let mut target = Offscreen::new(980.0, 760.0, 1.0).unwrap();
        let mut ctx = new_ctx(false);
        let mut app = Harness::new(sample_status_updated());
        render(&mut ctx, &mut target, &mut app);
        assert!(app.commands.is_empty());

        // Clicking update opens dialog without emitting any command.
        let update = find_node(&ctx, Role::Button, "执行更新").expect("update button");
        assert!(click_node(&mut ctx, &mut target, &mut app, update));
        assert!(app.commands.is_empty());
        assert!(find_node(&ctx, Role::Dialog, "确认执行 DDNS 更新").is_some());

        // Escape cancels without emitting.
        ctx.input.push_key(Key::Escape);
        render(&mut ctx, &mut target, &mut app);
        assert!(app.commands.is_empty());
        assert!(find_node(&ctx, Role::Dialog, "确认执行 DDNS 更新").is_none());

        // Cancel button cancels without emitting.
        let update = find_node(&ctx, Role::Button, "执行更新").expect("update button 2");
        assert!(click_node(&mut ctx, &mut target, &mut app, update));
        let cancel = find_node(&ctx, Role::Button, "取消").expect("cancel button");
        assert!(click_node(&mut ctx, &mut target, &mut app, cancel));
        assert!(app.commands.is_empty());

        // Confirm emits exact `ddns.update` command.
        let update = find_node(&ctx, Role::Button, "执行更新").expect("update button 3");
        assert!(click_node(&mut ctx, &mut target, &mut app, update));
        let confirm = find_node(&ctx, Role::Button, "确认更新").expect("confirm button");
        assert!(click_node(&mut ctx, &mut target, &mut app, confirm));
        assert_eq!(
            app.take_command(),
            Some(("ddns.update".to_owned(), json!({})))
        );

        // Host goes busy then fails with inline secret -> banner redacts secret and retry re-confirms.
        app.data["_busy"] = json!(true);
        render(&mut ctx, &mut target, &mut app);
        app.data["_busy"] = json!(false);
        app.data["_error"] = json!("DNSPod failed: login_token=888888,SECRET_ABC_XYZ");
        render(&mut ctx, &mut target, &mut app);

        let texts = all_texts(&ctx);
        assert!(texts.iter().any(|t| t.contains("上次操作失败：执行 DDNS 更新")));
        assert!(texts.iter().any(|t| t.contains("login_token=[已隐藏]")));
        assert!(!texts.iter().any(|t| t.contains("SECRET_ABC_XYZ")));
        assert!(!texts.iter().any(|t| t.contains("888888")));

        let retry = find_node(&ctx, Role::Button, "重新确认并重试").expect("retry update btn");
        assert!(click_node(&mut ctx, &mut target, &mut app, retry));
        assert!(app.commands.is_empty(), "retry must re-confirm before updating");
        assert!(find_node(&ctx, Role::Dialog, "确认执行 DDNS 更新").is_some());
        assert!(all_texts(&ctx).iter().any(|t| t.contains("需要重新确认")));

        let confirm = find_node(&ctx, Role::Button, "确认更新").expect("confirm retry");
        assert!(click_node(&mut ctx, &mut target, &mut app, confirm));
        assert_eq!(
            app.take_command(),
            Some(("ddns.update".to_owned(), json!({})))
        );

        // Busy -> idle success clears the failure banner.
        app.data["_busy"] = json!(true);
        app.data["_error"] = json!("");
        render(&mut ctx, &mut target, &mut app);
        app.data["_busy"] = json!(false);
        render(&mut ctx, &mut target, &mut app);
        assert!(!all_texts(&ctx).iter().any(|t| t.contains("上次操作失败")));
    }

    #[test]
    fn unconfigured_status_disables_update_and_never_echoes_credentials() {
        let mut target = Offscreen::new(980.0, 760.0, 1.0).unwrap();
        let mut ctx = new_ctx(false);
        let secret_id = "FAKE_ID_DO_NOT_ECHO_1234";
        let secret_token = "FAKE_TOKEN_DO_NOT_ECHO_5678";
        let mut data = sample_status_unconfigured();
        data["secretId"] = json!(secret_id);
        data["secretToken"] = json!(secret_token);
        data["message"] = json!(format!(
            "config incomplete near secretToken={secret_token} and {secret_id}"
        ));

        let mut app = Harness::new(data);
        render(&mut ctx, &mut target, &mut app);

        let texts = all_texts(&ctx);
        assert!(texts.iter().any(|t| t.contains("已按安全策略隐藏")));
        assert!(!texts.iter().any(|t| t.contains(secret_id)));
        assert!(!texts.iter().any(|t| t.contains(secret_token)));

        let update = find_node(&ctx, Role::Button, "执行更新").expect("disabled update");
        assert!(!click_node(&mut ctx, &mut target, &mut app, update));
        let back = find_node(&ctx, Role::Button, "返回系统状态").expect("back button");
        assert!(click_node(&mut ctx, &mut target, &mut app, back));
        assert_eq!(
            app.take_command(),
            Some(("navigate".to_owned(), json!({ "id": "system" })))
        );
    }

    #[test]
    fn envelope_with_status_list_and_dark_narrow_viewport_renders_cleanly() {
        let envelope = json!({
            "theme": "dark",
            "status": sample_status_updated(),
            "list": { "records": sample_records_list() }
        });
        let mut target = Offscreen::new(640.0, 820.0, 1.0).unwrap();
        let mut ctx = new_ctx(true);
        let mut app = Harness::new(envelope);
        render(&mut ctx, &mut target, &mut app);

        let bg = target.snapshot().pixels[0];
        assert!(luminance(bg) < 0.15, "expected dark slate background, got {bg:#x}");

        let texts = all_texts(&ctx);
        assert!(texts.iter().any(|t| t.contains("更新前 DNS IP")));
        assert!(texts.iter().any(|t| t.contains("存在多条同名 A 记录")));
        assert!(texts.iter().any(|t| t.contains("匹配当前 IP")));
        assert!(texts.iter().any(|t| t.contains("主宽带出口")));
        assert!(app.commands.is_empty());
    }
}
