use serde_json::{Value, json};

use crate::{CODEX_SOURCE_ID, CODEX_UNIT_ID, MEM_SOURCE_ID, MEM_UNIT_ID};

/// Declarative action emitted by interactive controls in the XBRD page model.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PageAction {
    Emit { command: String, args: Value },
    ReadLocalQuota,
    CancelQuotaRead,
    ArmDelete(String),
    CancelDelete,
    ConfirmDelete(String),
    ToggleSourceDetail(String),
}

/// Declarative UI tree rendered 1:1 by `ui::Page::show` (through verified `cpui::Ui`
/// primitives) and measured deterministically by the CPU offscreen layout engine in tests.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PageNode {
    Heading(String),
    Text {
        content: String,
        muted: bool,
    },
    Button {
        id: String,
        label: String,
        action: PageAction,
    },
    Separator,
    Row {
        gap: u32,
        children: Vec<PageNode>,
    },
    Column {
        fill_width: bool,
        gap: u32,
        padding: u32,
        bordered: bool,
        children: Vec<PageNode>,
    },
}

/// UI interaction state for the XBRD sources, local quota display, and settings page.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PageState {
    pub selected_source: Option<String>,
    pub confirm_delete: Option<String>,
    pub quota_loading: bool,
    pub quota_cancelled: bool,
    pub last_error: Option<String>,
    pub last_notice: Option<String>,
    pub consecutive_failures: u32,
    pub backoff_seconds: u64,
    pub source_log_title: Option<String>,
    pub source_log_lines: Vec<String>,
    pub unit_state_text: Option<String>,
}

impl PageState {
    pub fn set_error(&mut self, raw: &str) {
        self.last_error = Some(redact_ui_text(raw));
        self.quota_loading = false;
    }

    pub fn clear_error(&mut self) {
        self.last_error = None;
    }

    pub fn set_backoff(&mut self, consecutive_failures: u32, backoff_seconds: u64) {
        self.consecutive_failures = consecutive_failures;
        self.backoff_seconds = backoff_seconds;
    }

    pub fn mark_quota_loaded(&mut self) {
        self.quota_loading = false;
        self.quota_cancelled = false;
    }

    /// Applies a button click, updating local UI state and returning any host command to execute.
    pub fn handle_button(&mut self, action: PageAction) -> Option<(String, Value)> {
        match action {
            PageAction::Emit { command, args } => Some((command, args)),
            PageAction::ReadLocalQuota => {
                self.quota_loading = true;
                self.quota_cancelled = false;
                self.last_error = None;
                self.last_notice = Some("正在读取本机配额…".to_string());
                Some(("xbrd.quota.read".to_string(), json!({ "scope": "all" })))
            }
            PageAction::CancelQuotaRead => {
                self.quota_loading = false;
                self.quota_cancelled = true;
                self.last_notice = Some("已取消本机配额读取。".to_string());
                Some(("xbrd.quota.cancel".to_string(), json!({})))
            }
            PageAction::ArmDelete(source_id) => {
                self.confirm_delete = Some(source_id);
                None
            }
            PageAction::CancelDelete => {
                self.confirm_delete = None;
                None
            }
            PageAction::ConfirmDelete(source_id) => {
                self.confirm_delete = None;
                Some((
                    "xbrd.source.delete".to_string(),
                    json!({ "sourceId": source_id }),
                ))
            }
            PageAction::ToggleSourceDetail(source_id) => {
                if self.selected_source.as_deref() == Some(source_id.as_str()) {
                    self.selected_source = None;
                } else {
                    self.selected_source = Some(source_id);
                }
                None
            }
        }
    }

    /// Builds the full declarative page tree for `snapshot`.
    /// All error strings and publisher URLs are redacted before entering any text node.
    pub fn build(&self, snapshot: &Value) -> PageNode {
        let mut root_children = Vec::new();

        root_children.push(PageNode::Heading("XBRD 来源与配额".to_string()));
        root_children.push(PageNode::Text {
            content: "查看面板同步状态、读取本机配额，并管理本机后台服务与数据来源。".to_string(),
            muted: true,
        });

        let mut toolbar = vec![
            emit_btn("toolbar.snapshot", "刷新状态", "xbrd.snapshot", json!({})),
            emit_btn("toolbar.health", "检查连接", "xbrd.health", json!({})),
            emit_btn(
                "toolbar.reload",
                "刷新来源列表",
                "xbrd.sources.reload",
                json!({}),
            ),
            emit_btn(
                "toolbar.open_panel",
                "打开面板",
                "xbrd.open.panel",
                json!({}),
            ),
            PageNode::Button {
                id: "toolbar.read_quota".to_string(),
                label: if self.quota_loading {
                    "读取中…".to_string()
                } else {
                    "读取本机配额".to_string()
                },
                action: PageAction::ReadLocalQuota,
            },
        ];
        if self.quota_loading {
            toolbar.push(PageNode::Button {
                id: "toolbar.cancel_quota".to_string(),
                label: "取消读取".to_string(),
                action: PageAction::CancelQuotaRead,
            });
        }
        root_children.push(PageNode::Row {
            gap: 8,
            children: toolbar,
        });

        // Redacted error / backoff / cancellation banner
        if self.last_error.is_some()
            || self.last_notice.is_some()
            || self.quota_cancelled
            || self.consecutive_failures > 0
        {
            let mut banner = Vec::new();
            if let Some(err) = &self.last_error {
                banner.push(PageNode::Text {
                    content: format!("错误：{}", redact_ui_text(err)),
                    muted: false,
                });
            }
            if self.consecutive_failures > 0 {
                banner.push(PageNode::Text {
                    content: format!(
                        "暂时连接失败：已重试 {} 次 · {} 秒后自动重试",
                        self.consecutive_failures, self.backoff_seconds
                    ),
                    muted: false,
                });
            }
            if self.quota_cancelled {
                banner.push(PageNode::Text {
                    content: "已取消读取本机配额。".to_string(),
                    muted: true,
                });
            } else if let Some(notice) = &self.last_notice {
                banner.push(PageNode::Text {
                    content: redact_ui_text(notice),
                    muted: true,
                });
            }
            root_children.push(PageNode::Column {
                fill_width: true,
                gap: 6,
                padding: 10,
                bordered: true,
                children: banner,
            });
        }

        root_children.push(PageNode::Separator);

        // User-initiated read-only local quota card
        root_children.push(build_local_quota_section(snapshot, self.quota_loading));

        root_children.push(PageNode::Separator);

        // Publisher health
        let health = snapshot.get("health").unwrap_or(&Value::Null);
        let health_ok = health.get("ok").and_then(Value::as_bool).unwrap_or(false);
        let configured_url = configured_publisher_url(snapshot);
        let has_units = has_local_unit_entries(snapshot);
        root_children.push(PageNode::Text {
            content: if health_ok {
                format!(
                    "面板服务：已连接 · 来源 {} · 过期 {} · 异常 {}",
                    health
                        .get("source_count")
                        .and_then(Value::as_u64)
                        .unwrap_or(0),
                    health
                        .get("source_expired_count")
                        .and_then(Value::as_u64)
                        .unwrap_or(0),
                    health
                        .get("source_unhealthy_count")
                        .and_then(Value::as_u64)
                        .unwrap_or(0),
                )
            } else {
                let err = health
                    .get("error")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("等待连接");
                format!("面板服务：未连接（{}）", redact_ui_text(err))
            },
            muted: false,
        });
        if !health_ok && (configured_url.is_some() || has_units) {
            let hint = if configured_url.is_some() {
                "暂未连上面板服务，下方本机服务仍可正常查看和操作；可点击「刷新状态」重试，或点击「打开面板」访问已配置地址。"
            } else {
                "暂未连上面板服务，下方本机服务仍可正常查看和操作；可点击「刷新状态」重试。"
            };
            root_children.push(PageNode::Text {
                content: hint.to_string(),
                muted: true,
            });
        }

        root_children.push(PageNode::Separator);

        // Sources table
        let sources_root = snapshot
            .get("sources")
            .filter(|v| v.is_object())
            .unwrap_or(snapshot);
        let sources = sources_root
            .get("sources")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);

        let has_control_plane = sources.iter().any(|s| s.get("capabilities").is_some());
        if !sources.is_empty() && !has_control_plane {
            root_children.push(PageNode::Text {
                content: "当前面板服务为旧版本，仅支持基础查看和本机操作。".to_string(),
                muted: true,
            });
        }

        root_children.push(PageNode::Heading("来源管理".to_string()));
        if sources.is_empty() {
            let sources_failed = sources_root.get("ok").and_then(Value::as_bool) == Some(false);
            let empty_text = if sources_failed {
                let err = sources_root
                    .get("error")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                match err {
                    Some(msg) => format!(
                        "暂时无法获取来源列表（{}），可先操作下方本机服务，或点击「刷新状态」重试。",
                        redact_ui_text(msg)
                    ),
                    None => {
                        "暂时无法获取来源列表，可先操作下方本机服务，或点击「刷新状态」重试。"
                            .to_string()
                    }
                }
            } else {
                "暂无来源数据。".to_string()
            };
            root_children.push(PageNode::Text {
                content: empty_text,
                muted: true,
            });
        } else {
            for source in sources {
                if let Some(card) = self.build_source_card(source) {
                    root_children.push(card);
                }
            }
        }

        root_children.push(PageNode::Separator);

        // Local Service Units
        root_children.push(PageNode::Heading("本机后台服务".to_string()));
        let units = snapshot.get("units").unwrap_or(&Value::Null);
        for (unit_id, source_id, title) in [
            (MEM_UNIT_ID, MEM_SOURCE_ID, "XBRD 内存监控服务"),
            (CODEX_UNIT_ID, CODEX_SOURCE_ID, "XBRD Codex 配额服务"),
        ] {
            let hb = units.get(unit_id).unwrap_or(&Value::Null);
            let status = hb.get("status").and_then(Value::as_str).unwrap_or("未知");
            let status_label = friendly_status_label(status);
            let interval = hb
                .get("intervalSeconds")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let rev = hb.get("revision").and_then(Value::as_str).unwrap_or("—");
            let stale = hb.get("stale").and_then(Value::as_bool).unwrap_or(false);
            let pending = hb
                .get("triggerPending")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let failures = hb
                .get("consecutiveFailures")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let backoff_s = hb
                .get("backoffSeconds")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let err = hb.get("error").and_then(Value::as_str).unwrap_or("");

            let mut flags = Vec::new();
            if stale {
                flags.push("已过期");
            }
            if pending {
                flags.push("等待同步");
            }
            let suffix = if flags.is_empty() {
                String::new()
            } else {
                format!(" · {}", flags.join(" · "))
            };
            let retry_info = if failures > 0 {
                format!(" · 失败 {failures} 次 · {backoff_s} 秒后重试")
            } else {
                String::new()
            };

            let mut card_children = vec![
                PageNode::Text {
                    content: format!(
                        "{title} · 状态：{status_label} · 每 {interval} 秒更新 · 数据版本：{rev}{suffix}{retry_info}"
                    ),
                    muted: false,
                },
                PageNode::Row {
                    gap: 8,
                    children: vec![
                        emit_btn(
                            &format!("unit.{unit_id}.publish"),
                            "立即同步",
                            "xbrd.unit.publish-now",
                            json!({ "sourceId": source_id }),
                        ),
                        emit_btn(
                            &format!("unit.{unit_id}.state"),
                            "查看详情",
                            "xbrd.unit.state",
                            json!({ "unit": unit_id }),
                        ),
                    ],
                },
            ];
            if !err.is_empty() {
                card_children.push(PageNode::Text {
                    content: format!("错误：{}", redact_ui_text(err)),
                    muted: false,
                });
            }
            root_children.push(PageNode::Column {
                fill_width: true,
                gap: 6,
                padding: 10,
                bordered: true,
                children: card_children,
            });
        }

        // Source log output viewer (from `xbrd.source.log`)
        if let Some(title) = &self.source_log_title {
            root_children.push(PageNode::Separator);
            let mut log_children = vec![PageNode::Heading(format!("来源日志：{title}"))];
            if self.source_log_lines.is_empty() {
                log_children.push(PageNode::Text {
                    content: "（无日志输出）".to_string(),
                    muted: true,
                });
            } else {
                for line in self.source_log_lines.iter().take(40) {
                    log_children.push(PageNode::Text {
                        content: redact_ui_text(line),
                        muted: false,
                    });
                }
            }
            root_children.push(PageNode::Column {
                fill_width: true,
                gap: 4,
                padding: 10,
                bordered: true,
                children: log_children,
            });
        }

        // Unit runtime state output (from `xbrd.unit.state`)
        if let Some(unit_state) = &self.unit_state_text {
            root_children.push(PageNode::Separator);
            root_children.push(PageNode::Column {
                fill_width: true,
                gap: 6,
                padding: 10,
                bordered: true,
                children: vec![
                    PageNode::Heading("服务运行详情".to_string()),
                    PageNode::Text {
                        content: redact_ui_text(unit_state),
                        muted: false,
                    },
                ],
            });
        }

        // UI Quota Worker card (scheduled task status, logs, and local actions)
        if let Some(ui_quota) = snapshot.get("uiQuotaWorker").filter(|v| v.is_object()) {
            root_children.push(PageNode::Separator);
            root_children.push(build_ui_quota_worker_section(ui_quota));
        }

        // Panel preview (status / weather / plan — quota intentionally omitted)
        if let Some(panel) = snapshot.get("panel").filter(|v| v.is_object()) {
            root_children.push(PageNode::Separator);
            root_children.push(PageNode::Heading("面板内容预览".to_string()));
            if panel.get("ok").and_then(Value::as_bool) == Some(true) {
                for (title, key) in [
                    ("状态", "statusFields"),
                    ("天气", "weatherFields"),
                    ("计划", "planFields"),
                ] {
                    if let Some(fields) = panel.get(key).and_then(Value::as_array)
                        && !fields.is_empty()
                    {
                        let summary = fields
                            .iter()
                            .filter_map(|f| {
                                let k = f.get("label").and_then(Value::as_str)?;
                                let v = f.get("value").and_then(Value::as_str)?;
                                Some(format!("{k}：{v}"))
                            })
                            .collect::<Vec<_>>()
                            .join(" · ");
                        root_children.push(PageNode::Text {
                            content: format!("{title}：{summary}"),
                            muted: false,
                        });
                    }
                }
                if let Some(todos) = panel
                    .get("todosText")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    root_children.push(PageNode::Text {
                        content: todos.to_string(),
                        muted: false,
                    });
                }
            } else {
                let err = panel
                    .get("error")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("暂无法获取面板内容，可点击「刷新状态」重试");
                root_children.push(PageNode::Text {
                    content: format!("面板内容暂不可用：{}", redact_ui_text(err)),
                    muted: false,
                });
            }
        }

        // Non-secret settings diagnostics
        if let Some(settings) = snapshot.get("settings").filter(|v| v.is_object()) {
            root_children.push(PageNode::Separator);
            root_children.push(PageNode::Heading("当前连接设置".to_string()));
            let pub_url = settings
                .get("publisherUrl")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("—");
            let mem_on = settings
                .get("enableMemSource")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let codex_on = settings
                .get("enableCodexSource")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            root_children.push(PageNode::Text {
                content: format!(
                    "服务地址：{} · 超时：{} 毫秒 · 内存监控：{}（每 {} 秒）· Codex 配额：{}（每 {} 秒）",
                    redact_ui_text(pub_url),
                    settings
                        .get("connectionTimeoutMs")
                        .and_then(Value::as_u64)
                        .unwrap_or(0),
                    if mem_on { "已开启" } else { "已关闭" },
                    settings
                        .get("memIntervalSeconds")
                        .and_then(Value::as_u64)
                        .unwrap_or(300),
                    if codex_on { "已开启" } else { "已关闭" },
                    settings
                        .get("codexIntervalSeconds")
                        .and_then(Value::as_u64)
                        .unwrap_or(300),
                ),
                muted: false,
            });
            if let Some(err) = settings
                .get("publisherUrlError")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                root_children.push(PageNode::Text {
                    content: format!("配置警告：{}", redact_ui_text(err)),
                    muted: false,
                });
            }
            if let Some(err) = settings
                .get("panelUrlError")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                root_children.push(PageNode::Text {
                    content: format!("配置警告：{}", redact_ui_text(err)),
                    muted: false,
                });
            }
            let token_status = if settings
                .get("routerTokenConfigured")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                "已配置"
            } else {
                "未配置"
            };
            root_children.push(PageNode::Text {
                content: format!("连接密钥：{token_status}（已保存在本机安全存储中）"),
                muted: true,
            });
        }

        PageNode::Column {
            fill_width: true,
            gap: 6,
            padding: 0,
            bordered: false,
            children: root_children,
        }
    }

    fn build_source_card(&self, source: &Value) -> Option<PageNode> {
        let source_id = source.get("source_id").and_then(Value::as_str)?;
        if source_id.is_empty() {
            return None;
        }
        let kind = source
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let status = source
            .get("effective_status")
            .or_else(|| source.get("status"))
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let enabled = source
            .get("enabled")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let expired = source
            .get("expired")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let age_s = source.get("age_s").and_then(Value::as_i64).unwrap_or(0);
        let ttl_s = source.get("ttl_s").and_then(Value::as_i64).unwrap_or(0);
        let error = source.get("error").and_then(Value::as_str).unwrap_or("");
        let caps = CapabilityFlags::from_value(source.get("capabilities"));
        let is_owned = matches!(source_id, MEM_SOURCE_ID | CODEX_SOURCE_ID);

        let ttl_label = if ttl_s <= 0 {
            "无过期限制".to_string()
        } else if ttl_s - age_s > 0 {
            format!("剩余 {} 秒", ttl_s - age_s)
        } else {
            format!("已过期 {} 秒", age_s - ttl_s)
        };
        let state_suffix = match (enabled, expired) {
            (false, true) => " · 已停用 · 已过期",
            (false, false) => " · 已停用",
            (true, true) => " · 已过期",
            (true, false) => "",
        };

        let mut children = vec![PageNode::Text {
            content: format!(
                "{source_id} ({kind}) · {}{state_suffix} · {ttl_label} · {}",
                friendly_status_label(status),
                owner_label(source_id)
            ),
            muted: false,
        }];
        if !error.is_empty() {
            children.push(PageNode::Text {
                content: format!("错误：{}", redact_ui_text(error)),
                muted: false,
            });
        }

        let mut actions = Vec::new();
        if caps.refresh {
            actions.push(emit_btn(
                &format!("source.{source_id}.refresh"),
                "立即刷新",
                "xbrd.source.refresh",
                json!({ "sourceId": source_id }),
            ));
        }
        if caps.disable {
            let label = if enabled { "停用" } else { "启用" };
            let cmd = if enabled {
                "xbrd.source.disable"
            } else {
                "xbrd.source.enable"
            };
            actions.push(emit_btn(
                &format!("source.{source_id}.toggle"),
                label,
                cmd,
                json!({ "sourceId": source_id }),
            ));
        }
        if caps.log {
            actions.push(emit_btn(
                &format!("source.{source_id}.log"),
                "日志",
                "xbrd.source.log",
                json!({ "sourceId": source_id, "lines": 200 }),
            ));
        }
        if caps.delete {
            if self.confirm_delete.as_deref() == Some(source_id) {
                actions.push(PageNode::Button {
                    id: format!("source.{source_id}.delete.confirm"),
                    label: "确认注销".to_string(),
                    action: PageAction::ConfirmDelete(source_id.to_string()),
                });
                actions.push(PageNode::Button {
                    id: format!("source.{source_id}.delete.cancel"),
                    label: "取消".to_string(),
                    action: PageAction::CancelDelete,
                });
            } else {
                actions.push(PageNode::Button {
                    id: format!("source.{source_id}.delete.arm"),
                    label: "注销".to_string(),
                    action: PageAction::ArmDelete(source_id.to_string()),
                });
            }
        }
        if is_owned {
            actions.push(emit_btn(
                &format!("source.{source_id}.publish"),
                "立即同步",
                "xbrd.unit.publish-now",
                json!({ "sourceId": source_id }),
            ));
        }
        let detail_open = self.selected_source.as_deref() == Some(source_id);
        actions.push(PageNode::Button {
            id: format!("source.{source_id}.detail"),
            label: if detail_open {
                "收起详情".to_string()
            } else {
                "查看详情".to_string()
            },
            action: PageAction::ToggleSourceDetail(source_id.to_string()),
        });
        children.push(PageNode::Row {
            gap: 8,
            children: actions,
        });

        if detail_open {
            let rev = source
                .get("revision")
                .and_then(Value::as_str)
                .unwrap_or("—");
            let changed = source
                .get("changed_fields")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default();
            children.push(PageNode::Text {
                content: format!("数据版本：{rev}"),
                muted: true,
            });
            children.push(PageNode::Text {
                content: format!(
                    "最近更新项：{}",
                    if changed.is_empty() { "—" } else { &changed }
                ),
                muted: true,
            });
            if let Some(producer) = source.get("producer").and_then(Value::as_object) {
                let addr = producer
                    .get("remote_addr")
                    .and_then(Value::as_str)
                    .unwrap_or("—");
                let ua = producer
                    .get("user_agent")
                    .and_then(Value::as_str)
                    .unwrap_or("—");
                children.push(PageNode::Text {
                    content: format!("上报来源：{addr} · {ua}"),
                    muted: true,
                });
            }
        }

        Some(PageNode::Column {
            fill_width: true,
            gap: 6,
            padding: 10,
            bordered: true,
            children,
        })
    }
}

fn build_local_quota_section(snapshot: &Value, loading: bool) -> PageNode {
    let mut children = vec![
        PageNode::Heading("本机配额".to_string()),
        PageNode::Text {
            content: "点击「读取本机配额」即可查看当前本机的内存与 Codex 剩余配额。".to_string(),
            muted: true,
        },
    ];

    if loading {
        children.push(PageNode::Text {
            content: "正在读取本机配额… 可随时点击「取消读取」。".to_string(),
            muted: false,
        });
    }

    let Some(local) = snapshot.get("localQuota").filter(|v| v.is_object()) else {
        if !loading {
            children.push(PageNode::Text {
                content: "尚未读取，点击上方「读取本机配额」查看。".to_string(),
                muted: true,
            });
        }
        return PageNode::Column {
            fill_width: true,
            gap: 6,
            padding: 10,
            bordered: true,
            children,
        };
    };

    if let Some(mem) = local.get("mem").filter(|v| v.is_object()) {
        if mem.get("ok").and_then(Value::as_bool) == Some(true) {
            let left = mem.get("left").and_then(Value::as_str).unwrap_or("—");
            let aux = mem.get("aux").and_then(Value::as_str).unwrap_or("—");
            let limit = mem.get("limit").and_then(Value::as_str).unwrap_or("—");
            let qstatus = mem
                .get("quotaStatus")
                .and_then(Value::as_str)
                .unwrap_or("OK");
            children.push(PageNode::Text {
                content: format!(
                    "内存使用 · 已用 {left}G · 虚拟内存 {aux}/{limit}G · 状态：{}",
                    friendly_status_label(qstatus)
                ),
                muted: false,
            });
        } else {
            let err = mem
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("读取失败");
            children.push(PageNode::Text {
                content: format!("内存使用 · 暂不可用（{}）", redact_ui_text(err)),
                muted: false,
            });
        }
    }

    if let Some(codex) = local.get("codex").filter(|v| v.is_object()) {
        let status = codex
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let h5_left = codex.get("h5_left").and_then(Value::as_str).unwrap_or("—");
        let h5_reset = codex.get("h5_reset").and_then(Value::as_str).unwrap_or("—");
        let d7_left = codex.get("d7_left").and_then(Value::as_str).unwrap_or("—");
        let d7_reset = codex.get("d7_reset").and_then(Value::as_str).unwrap_or("—");
        let err = codex.get("error").and_then(Value::as_str).unwrap_or("");
        children.push(PageNode::Text {
            content: format!(
                "Codex 配额 · 5 小时剩余 {h5_left}（{h5_reset} 重置）· 7 天剩余 {d7_left}（{d7_reset} 重置）· 状态：{}",
                friendly_status_label(status)
            ),
            muted: false,
        });
        if !err.is_empty() {
            children.push(PageNode::Text {
                content: format!("Codex 提示：{}", redact_ui_text(err)),
                muted: true,
            });
        }
    }

    PageNode::Column {
        fill_width: true,
        gap: 6,
        padding: 10,
        bordered: true,
        children,
    }
}

fn build_ui_quota_worker_section(ui_quota: &Value) -> PageNode {
    let mut children = vec![PageNode::Heading("界面配额自动采集".to_string())];
    if let Some(task) = ui_quota.get("scheduledTask").and_then(Value::as_object) {
        let queried = task
            .get("queried")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if queried {
            let state = task.get("state").and_then(Value::as_str).unwrap_or("未知");
            let last_run = task
                .get("lastRunTime")
                .and_then(Value::as_str)
                .unwrap_or("—");
            let last_res = task
                .get("lastResult")
                .and_then(Value::as_str)
                .unwrap_or("—");
            let next_run = task
                .get("nextRunTime")
                .and_then(Value::as_str)
                .unwrap_or("—");
            children.push(PageNode::Text {
                content: format!(
                    "计划任务：{state} · 最近运行 {last_run} · 结果 {last_res} · 下次 {next_run}"
                ),
                muted: false,
            });
        } else if let Some(note) = task.get("note").and_then(Value::as_str) {
            children.push(PageNode::Text {
                content: format!("计划任务：{}", redact_ui_text(note)),
                muted: true,
            });
        }
    }
    if let Some(files) = ui_quota.get("logFiles").and_then(Value::as_array) {
        if files.is_empty() {
            children.push(PageNode::Text {
                content: "暂无采集日志。".to_string(),
                muted: true,
            });
        } else {
            let summary = files
                .iter()
                .take(4)
                .filter_map(|f| f.get("name").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join(" · ");
            children.push(PageNode::Text {
                content: format!("最近日志：{summary}"),
                muted: true,
            });
        }
    }
    children.push(PageNode::Row {
        gap: 8,
        children: vec![
            emit_btn(
                "ui_quota.collect",
                "立即采集配额",
                "xbrd.ui-quota.collect",
                json!({}),
            ),
            emit_btn(
                "ui_quota.verify",
                "打开验证窗口",
                "xbrd.ui-quota.open-verification",
                json!({}),
            ),
            emit_btn(
                "ui_quota.logs",
                "打开日志目录",
                "xbrd.ui-quota.open-logs",
                json!({}),
            ),
        ],
    });
    PageNode::Column {
        fill_width: true,
        gap: 6,
        padding: 10,
        bordered: true,
        children,
    }
}

fn configured_publisher_url(snapshot: &Value) -> Option<&str> {
    let settings = snapshot.get("settings")?.as_object()?;
    let has_error = settings
        .get("publisherUrlError")
        .and_then(Value::as_str)
        .map(str::trim)
        .is_some_and(|s| !s.is_empty());
    if has_error {
        return None;
    }
    settings
        .get("publisherUrl")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn has_local_unit_entries(snapshot: &Value) -> bool {
    snapshot
        .get("units")
        .and_then(Value::as_object)
        .is_some_and(|units| {
            units.get(MEM_UNIT_ID).is_some_and(Value::is_object)
                || units.get(CODEX_UNIT_ID).is_some_and(Value::is_object)
        })
}

fn emit_btn(id: &str, label: &str, command: &str, args: Value) -> PageNode {
    PageNode::Button {
        id: id.to_string(),
        label: label.to_string(),
        action: PageAction::Emit {
            command: command.to_string(),
            args,
        },
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct CapabilityFlags {
    refresh: bool,
    disable: bool,
    log: bool,
    delete: bool,
}

impl CapabilityFlags {
    fn from_value(node: Option<&Value>) -> Self {
        let mut flags = Self::default();
        match node {
            Some(Value::Array(arr)) => {
                for item in arr {
                    if let Some(name) = item.as_str() {
                        flags.set_by_name(name);
                    }
                }
            }
            Some(Value::Object(map)) => {
                for (name, val) in map {
                    if val.as_bool() == Some(true) {
                        flags.set_by_name(name);
                    }
                }
            }
            _ => {}
        }
        flags
    }

    fn set_by_name(&mut self, name: &str) {
        if name.eq_ignore_ascii_case("refresh") {
            self.refresh = true;
        } else if name.eq_ignore_ascii_case("disable") {
            self.disable = true;
        } else if name.eq_ignore_ascii_case("log") {
            self.log = true;
        } else if name.eq_ignore_ascii_case("delete") {
            self.delete = true;
        }
    }
}

fn friendly_status_label(raw: &str) -> &str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "ok" | "healthy" => "正常",
        "degraded" => "部分异常",
        "publish-error" => "同步失败",
        "error" | "failed" | "unhealthy" => "异常",
        "running" => "运行中",
        "stopped" => "已停止",
        "unknown" | "" => "未知",
        _ => raw,
    }
}

fn owner_label(source_id: &str) -> &'static str {
    match source_id {
        MEM_SOURCE_ID => "本机内存服务",
        CODEX_SOURCE_ID => "本机 Codex 服务",
        "quota.proxy" | "quota.mes" => "本机界面采集",
        "quota.glm" | "quota.deepseek" | "quota.lab" | "weather.minhang" => "路由器定时任务",
        "plan.smoke" => "测试来源",
        _ => "路由器服务",
    }
}

/// UI-safe credential redaction usable even when the `backend` feature is disabled.
pub fn redact_ui_text(text: &str) -> String {
    let mut out = text.to_string();
    for key in [
        "login_token=",
        "secret_token=",
        "secretToken=",
        "routerToken=",
        "api_key=",
        "password=",
        "token=",
    ] {
        out = scrub_kv(&out, key);
    }
    out = scrub_bearer(&out);
    scrub_userinfo(&out)
}

fn scrub_kv(input: &str, key_eq: &str) -> String {
    let lower = input.to_ascii_lowercase();
    let needle = key_eq.to_ascii_lowercase();
    if !lower.contains(&needle) {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0;
    while let Some(rel) = lower[cursor..].find(&needle) {
        let start = cursor + rel;
        let val_start = start + needle.len();
        out.push_str(&input[cursor..val_start]);
        let rest = &input[val_start..];
        let val_end = rest
            .find(|c: char| {
                matches!(
                    c,
                    '&' | ' ' | '\t' | '\r' | '\n' | '"' | '\'' | ';' | ',' | ')' | ']' | '}'
                )
            })
            .unwrap_or(rest.len());
        if val_end == 0 {
            cursor = val_start;
            continue;
        }
        let end = if needle == "login_token=" && rest.as_bytes().get(val_end) == Some(&b',') {
            let after_comma = &rest[val_end + 1..];
            let second_end = after_comma
                .find(|c: char| {
                    matches!(
                        c,
                        '&' | ' ' | '\t' | '\r' | '\n' | '"' | '\'' | ';' | ')' | ']' | '}'
                    )
                })
                .unwrap_or(after_comma.len());
            val_end + 1 + second_end
        } else {
            val_end
        };
        out.push_str("<redacted>");
        cursor = val_start + end;
    }
    out.push_str(&input[cursor..]);
    out
}

fn scrub_bearer(input: &str) -> String {
    let lower = input.to_ascii_lowercase();
    let needle = "bearer ";
    if !lower.contains(needle) {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0;
    while let Some(rel) = lower[cursor..].find(needle) {
        let start = cursor + rel;
        let val_start = start + needle.len();
        out.push_str(&input[cursor..val_start]);
        let rest = &input[val_start..];
        let val_end = rest
            .find(|c: char| matches!(c, ' ' | '\t' | '\r' | '\n' | '"' | '\'' | ';' | ')' | '}'))
            .unwrap_or(rest.len());
        if val_end > 0 {
            out.push_str("<redacted>");
            cursor = val_start + val_end;
        } else {
            cursor = val_start;
        }
    }
    out.push_str(&input[cursor..]);
    out
}

fn scrub_userinfo(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0;
    while let Some(rel) = input[cursor..].find("://") {
        let scheme_end = cursor + rel + 3;
        out.push_str(&input[cursor..scheme_end]);
        let rest = &input[scheme_end..];
        let authority_end = rest
            .find(|c: char| matches!(c, '/' | '?' | '#' | ' ' | '\t' | '\r' | '\n' | '"' | '\''))
            .unwrap_or(rest.len());
        let authority = &rest[..authority_end];
        if let Some(at_pos) = authority.rfind('@') {
            out.push_str("<redacted>@");
            out.push_str(&authority[at_pos + 1..]);
        } else {
            out.push_str(authority);
        }
        cursor = scheme_end + authority_end;
    }
    out.push_str(&input[cursor..]);
    out
}

// ── Deterministic CPU Offscreen layout engine ─────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    pub fn right(&self) -> f32 {
        self.x + self.w
    }

    pub fn bottom(&self) -> f32 {
        self.y + self.h
    }

    pub fn intersects(&self, other: &Rect) -> bool {
        self.x < other.right()
            && other.x < self.right()
            && self.y < other.bottom()
            && other.y < self.bottom()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct LayoutBox {
    pub kind: &'static str,
    pub label: String,
    pub rect: Rect,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ButtonLayout {
    pub id: String,
    pub label: String,
    pub rect: Rect,
    pub action: PageAction,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LayoutReport {
    pub viewport_width: f32,
    pub total_height: f32,
    pub max_right_edge: f32,
    pub boxes: Vec<LayoutBox>,
    pub buttons: Vec<ButtonLayout>,
    pub texts: Vec<String>,
    pub overlaps: Vec<(String, String)>,
    pub overflows: Vec<String>,
}

/// Computes deterministic CPU offscreen bounding boxes for `root` at `viewport_width`.
/// Checks sibling overlaps within rows/columns and detects any box extending past the viewport.
pub fn layout_tree(root: &PageNode, viewport_width: f32) -> LayoutReport {
    let mut ctx = LayoutCtx {
        viewport_width: viewport_width.max(120.0),
        max_right_edge: 0.0,
        boxes: Vec::new(),
        buttons: Vec::new(),
        texts: Vec::new(),
        overlaps: Vec::new(),
        overflows: Vec::new(),
    };
    let rect = ctx.place(root, 0.0, 0.0, ctx.viewport_width);
    LayoutReport {
        viewport_width: ctx.viewport_width,
        total_height: rect.h,
        max_right_edge: ctx.max_right_edge,
        boxes: ctx.boxes,
        buttons: ctx.buttons,
        texts: ctx.texts,
        overlaps: ctx.overlaps,
        overflows: ctx.overflows,
    }
}

struct LayoutCtx {
    viewport_width: f32,
    max_right_edge: f32,
    boxes: Vec<LayoutBox>,
    buttons: Vec<ButtonLayout>,
    texts: Vec<String>,
    overlaps: Vec<(String, String)>,
    overflows: Vec<String>,
}

impl LayoutCtx {
    fn record_bounds(&mut self, kind: &'static str, label: String, rect: Rect, parent_right: f32) {
        if rect.right() > self.max_right_edge {
            self.max_right_edge = rect.right();
        }
        if rect.right() > parent_right + 0.5 {
            self.overflows.push(format!(
                "{kind}({label}) right={} > limit={parent_right}",
                rect.right()
            ));
        }
        self.boxes.push(LayoutBox { kind, label, rect });
    }

    fn place(&mut self, node: &PageNode, x: f32, y: f32, avail_w: f32) -> Rect {
        let parent_right = x + avail_w;
        match node {
            PageNode::Heading(text) => {
                self.texts.push(text.clone());
                let h = wrapped_text_height(text, avail_w, 18.0, 26.0);
                let rect = Rect {
                    x,
                    y,
                    w: avail_w,
                    h,
                };
                self.record_bounds("heading", text.clone(), rect, parent_right);
                rect
            }
            PageNode::Text { content, .. } => {
                self.texts.push(content.clone());
                let h = wrapped_text_height(content, avail_w, 13.0, 19.0);
                let rect = Rect {
                    x,
                    y,
                    w: avail_w,
                    h,
                };
                self.record_bounds("text", content.clone(), rect, parent_right);
                rect
            }
            PageNode::Button { id, label, action } => {
                self.texts.push(label.clone());
                let natural_w = measure_line_width(label, 13.0) + 20.0;
                let w = natural_w.min(avail_w).max(48.0_f32.min(avail_w));
                let h = 30.0;
                let rect = Rect { x, y, w, h };
                self.record_bounds("button", id.clone(), rect, parent_right);
                self.buttons.push(ButtonLayout {
                    id: id.clone(),
                    label: label.clone(),
                    rect,
                    action: action.clone(),
                });
                rect
            }
            PageNode::Separator => {
                let rect = Rect {
                    x,
                    y,
                    w: avail_w,
                    h: 9.0,
                };
                self.record_bounds("separator", "-".to_string(), rect, parent_right);
                rect
            }
            PageNode::Row { gap, children } => {
                let gap = *gap as f32;
                let mut cx = x;
                let mut cy = y;
                let mut line_h = 0.0_f32;
                let mut placed_siblings: Vec<(String, Rect)> = Vec::new();
                for (idx, child) in children.iter().enumerate() {
                    let est_w = estimate_intrinsic_width(child).min(avail_w);
                    if cx > x && cx + est_w > parent_right + 0.5 {
                        cy += line_h + gap;
                        cx = x;
                        line_h = 0.0;
                    }
                    let child_avail = (parent_right - cx).max(est_w.min(avail_w));
                    let rect = self.place(child, cx, cy, child_avail);
                    let name = format!("row-child-{idx}");
                    for (prev_name, prev_rect) in &placed_siblings {
                        if prev_rect.intersects(&rect) {
                            self.overlaps.push((prev_name.clone(), name.clone()));
                        }
                    }
                    placed_siblings.push((name, rect));
                    cx += rect.w + gap;
                    line_h = line_h.max(rect.h);
                }
                let total_h = if children.is_empty() {
                    0.0
                } else {
                    (cy + line_h) - y
                };
                let rect = Rect {
                    x,
                    y,
                    w: avail_w,
                    h: total_h,
                };
                self.record_bounds("row", children.len().to_string(), rect, parent_right);
                rect
            }
            PageNode::Column {
                fill_width: _,
                gap,
                padding,
                bordered,
                children,
            } => {
                let border = if *bordered { 1.0 } else { 0.0 };
                let pad = *padding as f32 + border;
                let gap = *gap as f32;
                let inner_x = x + pad;
                let inner_w = (avail_w - 2.0 * pad).max(40.0);
                let mut cy = y + pad;
                let mut placed_siblings: Vec<(String, Rect)> = Vec::new();
                for (idx, child) in children.iter().enumerate() {
                    if idx > 0 {
                        cy += gap;
                    }
                    let rect = self.place(child, inner_x, cy, inner_w);
                    let name = format!("col-child-{idx}");
                    for (prev_name, prev_rect) in &placed_siblings {
                        if prev_rect.intersects(&rect) {
                            self.overlaps.push((prev_name.clone(), name.clone()));
                        }
                    }
                    placed_siblings.push((name, rect));
                    cy += rect.h;
                }
                let total_h = (cy + pad) - y;
                let rect = Rect {
                    x,
                    y,
                    w: avail_w,
                    h: total_h,
                };
                self.record_bounds("column", children.len().to_string(), rect, parent_right);
                rect
            }
        }
    }
}

fn estimate_intrinsic_width(node: &PageNode) -> f32 {
    match node {
        PageNode::Button { label, .. } => measure_line_width(label, 13.0) + 20.0,
        PageNode::Text { content, .. } => measure_line_width(content, 13.0),
        PageNode::Heading(text) => measure_line_width(text, 18.0),
        _ => 120.0,
    }
}

fn measure_line_width(text: &str, font_px: f32) -> f32 {
    let mut width = 0.0_f32;
    for ch in text.chars() {
        if ch.is_ascii() {
            width += font_px * 0.56;
        } else {
            width += font_px * 1.0;
        }
    }
    width
}

fn wrapped_text_height(text: &str, max_width: f32, font_px: f32, line_height: f32) -> f32 {
    if text.is_empty() {
        return line_height;
    }
    let avail = max_width.max(font_px);
    let mut lines = 0usize;
    for raw_line in text.split('\n') {
        let line_w = measure_line_width(raw_line, font_px);
        let wrapped = (line_w / avail).ceil() as usize;
        lines += wrapped.max(1);
    }
    lines as f32 * line_height
}

#[cfg(test)]
mod tests {
    use super::*;

    fn find_button<'a>(report: &'a LayoutReport, id: &str) -> &'a ButtonLayout {
        report
            .buttons
            .iter()
            .find(|btn| btn.id == id)
            .unwrap_or_else(|| panic!("missing button '{id}'"))
    }

    #[test]
    fn partial_snapshot_keeps_local_controls() {
        let snapshot = json!({
            "ok": false,
            "health": {
                "ok": false,
                "endpoint": "http://panel.example.test:8080/health",
                "error": "发布器响应超时，请检查连接后重试。Bearer secret-partial-tok"
            },
            "sources": {
                "ok": false,
                "endpoint": "http://panel.example.test:8080/api/v1/sources",
                "sources": [],
                "error": "无法连接发布器：http://alice:pw-partial@router.invalid:8080/api/v1/sources"
            },
            "panel": {
                "ok": false,
                "endpoint": "http://panel.example.test:8080/panel.json",
                "error": "   "
            },
            "units": {
                MEM_UNIT_ID: {
                    "unit": MEM_UNIT_ID,
                    "sourceId": MEM_SOURCE_ID,
                    "installedHeartbeat": true,
                    "status": "ok",
                    "control": "http",
                    "intervalSeconds": 300,
                    "revision": "mem-12.0-24.0-40.0-OK",
                    "stale": false,
                    "triggerPending": false,
                    "consecutiveFailures": 0,
                    "backoffSeconds": 0,
                    "error": ""
                },
                CODEX_UNIT_ID: {
                    "unit": CODEX_UNIT_ID,
                    "sourceId": CODEX_SOURCE_ID,
                    "installedHeartbeat": true,
                    "status": "ok",
                    "control": "trigger-file",
                    "intervalSeconds": 300,
                    "revision": "cdx-80-60",
                    "stale": false,
                    "triggerPending": true,
                    "consecutiveFailures": 0,
                    "backoffSeconds": 0,
                    "error": ""
                }
            },
            "settings": {
                "publisherUrl": "http://panel.example.test:8080",
                "panelUrl": "http://panel.example.test:8080/panel.json",
                "connectionTimeoutMs": 5000,
                "enableMemSource": true,
                "memIntervalSeconds": 300,
                "enableCodexSource": true,
                "codexIntervalSeconds": 300,
                "settingsValid": true,
                "publisherUrlError": null,
                "panelUrlError": null,
                "declaredSecrets": ["routerToken"]
            }
        });

        let mut state = PageState::default();
        let tree = state.build(&snapshot);
        assert_eq!(state, PageState::default());

        let wide = layout_tree(&tree, 960.0);
        let narrow = layout_tree(&tree, 360.0);
        assert!(wide.total_height > 0.0);
        assert!(wide.overlaps.is_empty(), "wide overlaps: {:?}", wide.overlaps);
        assert!(wide.overflows.is_empty(), "wide overflows: {:?}", wide.overflows);
        assert!(narrow.overlaps.is_empty(), "narrow overlaps: {:?}", narrow.overlaps);
        assert!(narrow.overflows.is_empty(), "narrow overflows: {:?}", narrow.overflows);

        let text = wide.texts.join("\n");
        assert!(text.contains("XBRD 来源与配额"));
        assert!(text.contains("暂未连上面板服务"));
        assert!(text.contains("访问已配置地址"));
        assert!(text.contains("暂时无法获取来源列表"));
        assert!(text.contains("XBRD 内存监控服务"));
        assert!(text.contains("mem-12.0-24.0-40.0-OK"));
        assert!(text.contains("XBRD Codex 配额服务"));
        assert!(text.contains("cdx-80-60"));
        assert!(text.contains("等待同步"));
        assert!(text.contains("尚未读取，点击上方「读取本机配额」查看。"));
        assert!(text.contains("面板内容暂不可用：暂无法获取面板内容"));
        assert!(!text.contains("面板内容暂不可用：unknown"));
        assert!(!text.contains("secret-partial-tok"));
        assert!(!text.contains("pw-partial"));
        assert!(!text.contains("缺失"));
        assert!(!text.contains("未安装"));
        assert!(!text.contains("管理员"));
        assert!(!text.contains("UAC"));

        // Opt-in quota button stays idle until clicked.
        assert_eq!(find_button(&wide, "toolbar.read_quota").action, PageAction::ReadLocalQuota);
        assert!(!state.quota_loading);

        // Toolbar and local unit actions remain actionable.
        assert_eq!(
            state.handle_button(find_button(&wide, "toolbar.snapshot").action.clone()),
            Some(("xbrd.snapshot".to_string(), json!({})))
        );
        assert_eq!(
            state.handle_button(find_button(&wide, "toolbar.health").action.clone()),
            Some(("xbrd.health".to_string(), json!({})))
        );
        assert_eq!(
            state.handle_button(find_button(&wide, "toolbar.reload").action.clone()),
            Some(("xbrd.sources.reload".to_string(), json!({})))
        );
        assert_eq!(
            state.handle_button(find_button(&wide, "toolbar.open_panel").action.clone()),
            Some(("xbrd.open.panel".to_string(), json!({})))
        );
        assert_eq!(
            state.handle_button(find_button(&wide, &format!("unit.{MEM_UNIT_ID}.publish")).action.clone()),
            Some((
                "xbrd.unit.publish-now".to_string(),
                json!({ "sourceId": MEM_SOURCE_ID })
            ))
        );
        assert_eq!(
            state.handle_button(find_button(&wide, &format!("unit.{MEM_UNIT_ID}.state")).action.clone()),
            Some(("xbrd.unit.state".to_string(), json!({ "unit": MEM_UNIT_ID })))
        );
        assert_eq!(
            state.handle_button(
                find_button(&wide, &format!("unit.{CODEX_UNIT_ID}.publish"))
                    .action
                    .clone()
            ),
            Some((
                "xbrd.unit.publish-now".to_string(),
                json!({ "sourceId": CODEX_SOURCE_ID })
            ))
        );
        assert_eq!(
            state.handle_button(
                find_button(&wide, &format!("unit.{CODEX_UNIT_ID}.state"))
                    .action
                    .clone()
            ),
            Some((
                "xbrd.unit.state".to_string(),
                json!({ "unit": CODEX_UNIT_ID })
            ))
        );

        // Invalid publisherUrlError suppresses the configured-URL hint while preserving local controls.
        let mut invalid_url_snapshot = snapshot.clone();
        invalid_url_snapshot["settings"]["publisherUrl"] = json!("ftp://bad.example.test");
        invalid_url_snapshot["settings"]["publisherUrlError"] =
            json!("publisherUrl invalid: unsupported scheme 'ftp'");
        invalid_url_snapshot["health"]["error"] = json!("   ");
        let invalid_report = layout_tree(&state.build(&invalid_url_snapshot), 960.0);
        assert!(invalid_report.overlaps.is_empty());
        assert!(invalid_report.overflows.is_empty());
        let invalid_text = invalid_report.texts.join("\n");
        assert!(invalid_text.contains("面板服务：未连接（等待连接）"));
        assert!(!invalid_text.contains("未连接（）"));
        assert!(!invalid_text.contains("访问已配置地址"));
        assert!(invalid_text.contains("配置警告：publisherUrl invalid"));
        assert!(invalid_report.buttons.iter().any(|b| b.id == "toolbar.snapshot"));
        assert!(
            invalid_report
                .buttons
                .iter()
                .any(|b| b.id == format!("unit.{MEM_UNIT_ID}.publish"))
        );
        assert!(
            invalid_report
                .buttons
                .iter()
                .any(|b| b.id == format!("unit.{CODEX_UNIT_ID}.publish"))
        );

        // Healthy empty sources list keeps the plain empty-list wording instead of fetch-error text.
        let mut empty_ok_sources = snapshot;
        empty_ok_sources["sources"] = json!({ "ok": true, "sources": [] });
        let empty_text = layout_tree(&state.build(&empty_ok_sources), 960.0)
            .texts
            .join("\n");
        assert!(empty_text.contains("暂无来源数据。"));
        assert!(!empty_text.contains("暂时无法获取来源列表"));
    }
}
