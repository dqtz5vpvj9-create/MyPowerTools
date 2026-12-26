//! Native Chinese CPUI (`=0.4.3`) interface for Remote Notifications.
//!
//! Host renders global navigation and page title; this module renders only the
//! tool's compact workspace, emitting `(command, args)` tuples on user action.
//! No network calls or automatic writes are performed during paint.

use std::collections::HashSet;

use cpui::{ButtonVariant, Color, IconName, Key, Shortcut, Sizing, Style, Ui};
use serde_json::{Value, json};

use crate::markdown::{Block, Inline, parse_markdown, to_plain_preview};
use crate::model::{
    CLAUDE_TASK_LABEL, DEFAULT_CHANNEL, DEFAULT_HOST, DEFAULT_POLL_INTERVAL_SECONDS, DEFAULT_PORT,
    DEFAULT_PRIVATE_KEY_PATH, FILTER_ALL, RemoteNotificationRecord, SYSTEM_HEALTH_LABEL_PREFIX,
    build_error_summary_zh, extract_label, format_relative_time_zh, format_timeline_text,
    is_chip_label, parse_timestamp_epoch_ms, strip_leading_quoted_request,
};

const CLEAR_DIALOG_KEY: &str = "rn-clear-confirm";
const PROTOCOL_OPTIONS: [(usize, &str); 2] = [(0, "https"), (1, "http")];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum ViewTab {
    #[default]
    Inbox,
    ClaudeTask,
    Settings,
}

#[derive(Debug, Clone)]
struct MessageItem {
    id: String,
    stable_id: String,
    channel: String,
    has_custom_channel: bool,
    label: String,
    message: String,
    reply_body: String,
    quoted_request: String,
    icon: String,
    timestamp: String,
    server_timestamp: String,
    epoch_ms: Option<i64>,
    session_id: String,
    session_display: String,
    source_client: String,
    is_claude_task: bool,
    is_system_health: bool,
    is_unread: bool,
}

impl MessageItem {
    fn from_json(v: &Value) -> Option<Self> {
        let message = v.get("message").and_then(Value::as_str)?.to_owned();
        let id = v.get("id").and_then(Value::as_str).unwrap_or("").to_owned();
        let stable_id = v
            .get("stableId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(&id)
            .to_owned();
        let channel = v
            .get("channel")
            .and_then(Value::as_str)
            .unwrap_or(DEFAULT_CHANNEL)
            .to_owned();
        let label = v
            .get("label")
            .and_then(Value::as_str)
            .unwrap_or("(unlabeled)")
            .to_owned();
        let reply_body = v
            .get("bodyWithoutLabel")
            .or_else(|| v.get("replyBody"))
            .or_else(|| v.get("displayMessage"))
            .and_then(Value::as_str)
            .unwrap_or(&message)
            .to_owned();
        let quoted_request = v
            .get("quotedRequest")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let timestamp = v
            .get("timestamp")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let server_timestamp = v
            .get("serverTimestamp")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let epoch_ms = v
            .get("epochMs")
            .and_then(Value::as_i64)
            .or_else(|| {
                let ts = if !server_timestamp.is_empty() {
                    &server_timestamp
                } else {
                    &timestamp
                };
                parse_timestamp_epoch_ms(ts)
            });
        Some(Self {
            id,
            stable_id,
            has_custom_channel: v
                .get("hasCustomChannel")
                .and_then(Value::as_bool)
                .unwrap_or_else(|| !channel.is_empty() && channel != DEFAULT_CHANNEL),
            channel,
            label,
            message,
            reply_body,
            quoted_request,
            icon: v
                .get("icon")
                .and_then(Value::as_str)
                .unwrap_or("info")
                .to_owned(),
            timestamp,
            server_timestamp,
            epoch_ms,
            session_id: v
                .get("sessionId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            session_display: v
                .get("sessionDisplay")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            source_client: v
                .get("sourceClient")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            is_claude_task: v
                .get("isClaudeTask")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            is_system_health: v
                .get("isSystemHealth")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            is_unread: v
                .get("isUnread")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        })
    }

    fn matches_search(&self, query: &str) -> bool {
        let q = query.trim().to_lowercase();
        if q.is_empty() {
            return true;
        }
        self.message.to_lowercase().contains(&q)
            || self.label.to_lowercase().contains(&q)
            || self.channel.to_lowercase().contains(&q)
            || self.session_id.to_lowercase().contains(&q)
            || self.session_display.to_lowercase().contains(&q)
            || self.source_client.to_lowercase().contains(&q)
    }

    fn absolute_time(&self) -> &str {
        if !self.server_timestamp.is_empty() {
            &self.server_timestamp
        } else if !self.timestamp.is_empty() {
            &self.timestamp
        } else {
            "未知时间"
        }
    }

    fn relative_time(&self, now_ms: i64) -> String {
        match self.epoch_ms {
            Some(ms) => format_relative_time_zh(ms, now_ms),
            None => self.absolute_time().to_owned(),
        }
    }

    fn to_record(&self) -> RemoteNotificationRecord {
        RemoteNotificationRecord {
            id: self.id.clone(),
            channel: self.channel.clone(),
            message: self.message.clone(),
            icon: self.icon.clone(),
            timestamp: self.timestamp.clone(),
            server_timestamp: self.server_timestamp.clone(),
            session_id: self.session_id.clone(),
            session_name: self.session_display.clone(),
            source_client: self.source_client.clone(),
            ..Default::default()
        }
    }
}

/// Stateful CPUI page for Remote Notifications.
#[derive(Debug, Default)]
pub struct Page {
    initial_query_sent: bool,
    view_tab: ViewTab,
    connection_expanded: bool,
    error_details_expanded: bool,
    search_visible: bool,
    search_query: String,
    search_all: bool,
    selected_detail_id: Option<String>,
    copied_notice: Option<String>,

    // Settings editor draft state (synced once from host snapshot)
    settings_loaded: bool,
    last_settings_fingerprint: String,
    protocol_idx: usize,
    host_draft: String,
    port_draft: String,
    channel_draft: String,
    poll_interval_draft: String,
    private_key_path_draft: String,
    keep_banners_draft: bool,
    last_event_seq: Option<u64>,
    pending_inbox_refresh: bool,
    pending_claude_refresh: bool,
}

impl Page {
    /// Renders the Remote Notifications workspace for the current frame.
    ///
    /// Returns `Some((command, args))` when the user triggers an action or on
    /// the very first empty `{}` snapshot to request a read-only initial load.
    pub fn show(
        &mut self,
        ui: &mut cpui::Ui<'_>,
        snapshot: &Value,
    ) -> Option<(String, Value)> {
        let mut emitted: Option<(String, Value)> = None;

        let host_command = snapshot
            .get("_command")
            .and_then(Value::as_str)
            .unwrap_or("");
        let host_error = snapshot
            .get("_error")
            .and_then(Value::as_str)
            .unwrap_or("");
        let busy = snapshot
            .get("_busy")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let has_data = snapshot.get("messages").is_some()
            || snapshot.get("settings").is_some()
            || !host_command.is_empty();

        self.observe_host_event(snapshot);

        // Safe, read-only, zero-network initial load when host supplies `{}`.
        if !self.initial_query_sent && !has_data {
            self.initial_query_sent = true;
            self.pending_inbox_refresh = false;
            self.pending_claude_refresh = false;
            return Some(("remote-notifications.state".to_owned(), json!({})));
        }
        if has_data {
            self.initial_query_sent = true;
        }

        // Sync settings draft when snapshot brings fresh persisted settings.
        self.sync_settings_draft_if_needed(snapshot);

        // If activation command returned a detail item, open it automatically.
        if (host_command == "remote-notifications.activate"
            || host_command == "remote-notifications.message.detail")
            && let Some(det_id) = snapshot
                .get("detail")
                .and_then(|d| d.get("stableId"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            && self.selected_detail_id.as_deref() != Some(det_id)
        {
            self.selected_detail_id = Some(det_id.to_owned());
        }

        // Keyboard shortcuts matching ui/tool.json
        if ui.shortcut_pressed(Shortcut::command('f')) && self.view_tab != ViewTab::Settings {
            self.search_visible = true;
        }
        if !ui.is_dialog_open(CLEAR_DIALOG_KEY) && ui.key_pressed(Key::Escape) {
            if self.selected_detail_id.is_some() {
                self.selected_detail_id = None;
            } else if self.search_visible {
                self.search_visible = false;
                self.search_query.clear();
                self.search_all = false;
            }
        }

        let messages: Vec<MessageItem> = snapshot
            .get("messages")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(MessageItem::from_json).collect())
            .unwrap_or_default();

        let chip_labels: Vec<String> = snapshot
            .get("chipLabels")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .filter(|l| is_chip_label(l))
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_else(|| {
                snapshot
                    .get("knownLabels")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .filter(|l| is_chip_label(l))
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default()
            });

        let unread_labels: HashSet<String> = snapshot
            .get("unreadLabels")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();

        let filter_label: Option<String> = snapshot
            .get("filterLabel")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != FILTER_ALL)
            .map(str::to_owned);

        let keep_banners = snapshot
            .get("keepWindowsBanners")
            .and_then(Value::as_bool)
            .unwrap_or(self.keep_banners_draft);

        let total_inbox_count = messages.iter().filter(|m| !m.is_system_health).count();
        let visible_messages = self.filter_visible(&messages, filter_label.as_deref());
        let now_ms = current_epoch_ms();

        // Compact root container (no global title or global navigation).
        ui.column().fill().gap(8).p(12).children(|ui| {
            // 1. Compact toolbar
            self.render_toolbar(
                ui,
                snapshot,
                busy,
                keep_banners,
                total_inbox_count,
                visible_messages.len(),
                filter_label.is_some(),
                &visible_messages,
                &mut emitted,
            );

            // 2. Optional connection details drawer
            if self.connection_expanded {
                self.render_connection_details(ui, snapshot);
            }

            // 3. System health banner (CHRS health)
            if let Some(health) = snapshot.get("systemHealth").filter(|v| v.is_object()) {
                let msg = health
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let recovered = health
                    .get("recovered")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if !msg.is_empty() {
                    if recovered {
                        ui.alert(msg).title("系统健康已恢复").success();
                    } else {
                        ui.alert(msg).title("系统健康提醒").warning();
                    }
                }
            }

            // 4. Sync / host error banner with expandable details
            self.render_error_banner(ui, snapshot, host_error, busy, &mut emitted);

            // 5. Transient clipboard notice
            if let Some(notice) = self.copied_notice.clone() {
                if ui.alert(notice).success().closable().closed() {
                    self.copied_notice = None;
                }
            }

            // 6. Active sub-view content
            match self.view_tab {
                ViewTab::Settings => {
                    self.render_settings(ui, snapshot, busy, &mut emitted);
                }
                ViewTab::Inbox | ViewTab::ClaudeTask => {
                    if self.search_visible {
                        self.render_search_bar(ui, visible_messages.len());
                    }

                    if self.view_tab == ViewTab::Inbox && !chip_labels.is_empty() {
                        self.render_label_chips(
                            ui,
                            &chip_labels,
                            filter_label.as_deref(),
                            &unread_labels,
                            &mut emitted,
                        );
                    }

                    // Master-detail split on wide windows, drill-in on narrow windows.
                    let wide = ui.available_width() >= 960.0;
                    if let Some(detail_id) = self.selected_detail_id.clone() {
                        let detail_item = messages
                            .iter()
                            .find(|m| m.stable_id == detail_id || m.id == detail_id);
                        if let Some(item) = detail_item {
                            if wide {
                                ui.row().fill().gap(10).items_stretch().children(|ui| {
                                    ui.column().w(Sizing::Percent(0.44)).h_fill().children(|ui| {
                                        self.render_message_list(
                                            ui,
                                            &visible_messages,
                                            now_ms,
                                            filter_label.as_deref(),
                                            &mut emitted,
                                        );
                                    });
                                    ui.vertical_separator();
                                    ui.column().w(Sizing::FILL).h_fill().children(|ui| {
                                        self.render_detail_panel(
                                            ui,
                                            item,
                                            &messages,
                                            now_ms,
                                            &mut emitted,
                                        );
                                    });
                                });
                            } else {
                                self.render_detail_panel(
                                    ui,
                                    item,
                                    &messages,
                                    now_ms,
                                    &mut emitted,
                                );
                            }
                        } else {
                            if snapshot.get("messages").and_then(Value::as_array).is_some() {
                                self.selected_detail_id = None;
                            }
                            self.render_message_list(
                                ui,
                                &visible_messages,
                                now_ms,
                                filter_label.as_deref(),
                                &mut emitted,
                            );
                        }
                    } else {
                        self.render_message_list(
                            ui,
                            &visible_messages,
                            now_ms,
                            filter_label.as_deref(),
                            &mut emitted,
                        );
                    }
                }
            }
        });

        // Clear confirmation AlertDialog (always declared at root scope).
        let clear_confirmed = ui
            .alert_dialog(CLEAR_DIALOG_KEY, "清空通知记录")
            .description(format!(
                "确定删除全部 {total_inbox_count} 条已保存通知吗？此操作无法撤销。"
            ))
            .cancel("取消")
            .confirm("清空全部")
            .danger()
            .confirmed();
        if clear_confirmed {
            self.selected_detail_id = None;
            emitted = Some((
                "remote-notifications.messages.clear".to_owned(),
                json!({ "confirm": true }),
            ));
        }

        self.apply_pending_event_refresh(busy, &mut emitted);

        emitted
    }

    fn sync_settings_draft_if_needed(&mut self, snapshot: &Value) {
        let Some(settings) = snapshot.get("settings").filter(|v| v.is_object()) else {
            return;
        };
        let fp = settings.to_string();
        if self.settings_loaded && self.last_settings_fingerprint == fp {
            return;
        }
        self.last_settings_fingerprint = fp;
        self.settings_loaded = true;

        let protocol = settings
            .get("protocol")
            .and_then(Value::as_str)
            .unwrap_or("https");
        self.protocol_idx = if protocol.eq_ignore_ascii_case("http") {
            1
        } else {
            0
        };
        self.host_draft = settings
            .get("host")
            .and_then(Value::as_str)
            .unwrap_or(DEFAULT_HOST)
            .to_owned();
        self.port_draft = settings
            .get("port")
            .and_then(Value::as_u64)
            .unwrap_or(u64::from(DEFAULT_PORT))
            .to_string();
        self.channel_draft = settings
            .get("channel")
            .and_then(Value::as_str)
            .unwrap_or(DEFAULT_CHANNEL)
            .to_owned();
        self.poll_interval_draft = settings
            .get("pollIntervalSeconds")
            .and_then(Value::as_u64)
            .unwrap_or(u64::from(DEFAULT_POLL_INTERVAL_SECONDS))
            .to_string();
        self.private_key_path_draft = settings
            .get("privateKeyPath")
            .and_then(Value::as_str)
            .unwrap_or(DEFAULT_PRIVATE_KEY_PATH)
            .to_owned();
        self.keep_banners_draft = settings
            .get("keepWindowsBanners")
            .and_then(Value::as_bool)
            .unwrap_or(false);
    }

    fn filter_visible<'a>(
        &self,
        messages: &'a [MessageItem],
        filter_label: Option<&str>,
    ) -> Vec<&'a MessageItem> {
        let query = self.search_query.trim();
        let is_global = self.search_all && !query.is_empty();
        messages
            .iter()
            .filter(|m| {
                if m.is_system_health {
                    return false;
                }
                if is_global {
                    return m.matches_search(query);
                }
                match self.view_tab {
                    ViewTab::ClaudeTask => m.is_claude_task && m.matches_search(query),
                    ViewTab::Inbox | ViewTab::Settings => {
                        if m.is_claude_task {
                            return false;
                        }
                        if let Some(lbl) = filter_label
                            && m.label != lbl
                        {
                            return false;
                        }
                        m.matches_search(query)
                    }
                }
            })
            .collect()
    }

    #[allow(clippy::too_many_arguments)]
    fn render_toolbar(
        &mut self,
        ui: &mut Ui<'_>,
        snapshot: &Value,
        busy: bool,
        keep_banners: bool,
        total_count: usize,
        visible_count: usize,
        is_filtered: bool,
        visible_messages: &[&MessageItem],
        emitted: &mut Option<(String, Value)>,
    ) {
        let conn_state = snapshot
            .get("service")
            .and_then(|s| s.get("connectionState"))
            .and_then(Value::as_str)
            .unwrap_or("idle");
        let (status_label, status_tone) = match conn_state {
            "running" => ("同步中", "primary"),
            "ok" => ("已连接", "success"),
            "idle" => ("空闲", "neutral"),
            "auth" => ("需鉴权", "danger"),
            "error" => ("异常", "danger"),
            _ => ("启动中", "neutral"),
        };

        let count_text = if is_filtered || !self.search_query.trim().is_empty() {
            format!("{visible_count}/{total_count} 条")
        } else {
            format!("{visible_count} 条")
        };

        ui.flow().w_fill().gap(8).items_center().children(|ui| {
            // Sub-view switcher (tool-local, not global app navigation)
            let tabs = [
                (ViewTab::Inbox, "收件箱"),
                (ViewTab::ClaudeTask, "Claude 任务"),
                (ViewTab::Settings, "设置"),
            ];
            if ui.tabs(&mut self.view_tab, &tabs).line().changed() {
                if self.view_tab == ViewTab::Settings {
                    self.selected_detail_id = None;
                }
            }

            // Status pill & count
            match status_tone {
                "primary" => {
                    ui.badge(status_label).primary();
                }
                "success" => {
                    ui.badge(status_label).success();
                }
                "danger" => {
                    ui.badge(status_label).danger();
                }
                _ => {
                    ui.badge(status_label);
                }
            }
            ui.text(count_text).text_sm().muted();

            // Expand/collapse connection details
            let detail_icon = if self.connection_expanded {
                IconName::ChevronUp
            } else {
                IconName::ChevronDown
            };
            if ui
                .button("连接详情")
                .icon(detail_icon)
                .ghost()
                .small()
                .clicked()
            {
                self.connection_expanded = !self.connection_expanded;
            }

            ui.spacer();

            // Manual reload (local read-only) & sync (signed pull)
            if ui
                .button("刷新")
                .icon(IconName::History)
                .ghost()
                .small()
                .tooltip("重新读取本地历史记录")
                .disabled(busy)
                .clicked()
            {
                *emitted = Some(("remote-notifications.state".to_owned(), json!({})));
            }
            if ui
                .button("立即同步")
                .icon(IconName::Refresh)
                .primary()
                .small()
                .loading(busy)
                .tooltip("立即执行一次签名拉取")
                .clicked()
            {
                *emitted = Some((
                    "android-tools.notifications.sync-now".to_owned(),
                    json!({}),
                ));
            }

            if self.view_tab != ViewTab::Settings {
                let mut banners = keep_banners;
                if ui.switch(&mut banners, "常驻横幅").changed() {
                    *emitted = Some((
                        "remote-notifications.banner.set".to_owned(),
                        json!({ "enabled": banners }),
                    ));
                }

                if ui
                    .button("搜索")
                    .icon(IconName::Search)
                    .outline()
                    .small()
                    .tooltip("搜索通知内容 (Ctrl/Cmd+F)")
                    .clicked()
                {
                    self.search_visible = !self.search_visible;
                    if !self.search_visible {
                        self.search_query.clear();
                        self.search_all = false;
                    }
                }

                if ui
                    .button("已读")
                    .icon(IconName::Check)
                    .outline()
                    .small()
                    .tooltip("清除当前列表未读标记")
                    .disabled(visible_messages.is_empty())
                    .clicked()
                {
                    let labels: Vec<String> = visible_messages
                        .iter()
                        .map(|m| m.label.clone())
                        .collect();
                    *emitted = Some((
                        "remote-notifications.messages.mark-visible-read".to_owned(),
                        json!({ "labels": labels }),
                    ));
                }

                if ui
                    .button("复制时间线")
                    .icon(IconName::Copy)
                    .ghost()
                    .small()
                    .disabled(visible_messages.is_empty())
                    .clicked()
                {
                    let recs: Vec<RemoteNotificationRecord> =
                        visible_messages.iter().map(|m| m.to_record()).collect();
                    let text = format_timeline_text(&recs);
                    ui.copy_text(&text);
                    self.copied_notice = Some(format!("已复制 {} 条通知时间线。", recs.len()));
                }

                if ui
                    .button("清空")
                    .icon(IconName::Trash)
                    .ghost()
                    .small()
                    .tooltip("清空全部已保存通知")
                    .disabled(total_count == 0)
                    .clicked()
                {
                    ui.open_dialog(CLEAR_DIALOG_KEY);
                }
            }
        });
    }

    fn render_connection_details(&self, ui: &mut Ui<'_>, snapshot: &Value) {
        let svc = snapshot.get("service");
        let sub = snapshot.get("subscription");
        let del = snapshot.get("delivery");
        let endpoint = sub
            .and_then(|v| v.get("endpoint"))
            .and_then(Value::as_str)
            .unwrap_or("-");
        let channel = sub
            .and_then(|v| v.get("channel"))
            .and_then(Value::as_str)
            .unwrap_or("-");
        let last_poll = svc
            .and_then(|v| v.get("lastPoll"))
            .and_then(Value::as_str)
            .unwrap_or("尚未同步");
        let latest = svc
            .and_then(|v| v.get("latest"))
            .and_then(Value::as_str)
            .unwrap_or("-");
        let fetched = svc.and_then(|v| v.get("fetched")).and_then(Value::as_u64).unwrap_or(0);
        let shown = svc.and_then(|v| v.get("shown")).and_then(Value::as_u64).unwrap_or(0);
        let interval = svc
            .and_then(|v| v.get("pollIntervalSeconds"))
            .and_then(Value::as_u64)
            .unwrap_or(u64::from(DEFAULT_POLL_INTERVAL_SECONDS));
        let active = svc
            .and_then(|v| v.get("active"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let del_state = del
            .and_then(|v| v.get("state"))
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let del_auth = del
            .and_then(|v| v.get("authorization"))
            .and_then(Value::as_str)
            .unwrap_or("unknown");

        ui.column()
            .w_fill()
            .p(10)
            .gap(6)
            .bg_muted()
            .bordered()
            .rounded_md()
            .children(|ui| {
                ui.flow().w_fill().gap(16).children(|ui| {
                    ui.text(format!("服务地址：{endpoint}")).text_sm().mono();
                    ui.text(format!("频道：{channel}")).text_sm();
                    ui.text(format!("后台服务：{}", if active { "运行中" } else { "未运行" }))
                        .text_sm();
                    ui.text(format!("轮询间隔：{interval} 秒")).text_sm();
                });
                ui.flow().w_fill().gap(16).children(|ui| {
                    ui.text(format!("上次同步：{last_poll}")).text_sm().muted();
                    ui.text(format!("最新消息：{latest}")).text_sm().muted();
                    ui.text(format!("拉取：{fetched} · 新增显示：{shown}"))
                        .text_sm()
                        .muted();
                    ui.text(format!("桌面投递：{del_state}（授权：{del_auth}）"))
                        .text_sm()
                        .muted();
                });
            });
    }

    fn render_error_banner(
        &mut self,
        ui: &mut Ui<'_>,
        snapshot: &Value,
        host_error: &str,
        busy: bool,
        emitted: &mut Option<(String, Value)>,
    ) {
        let conn_state = snapshot
            .get("service")
            .and_then(|s| s.get("connectionState"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let last_error = snapshot
            .get("service")
            .and_then(|s| s.get("lastError"))
            .and_then(Value::as_str)
            .unwrap_or("none");

        let has_sync_err = !host_error.trim().is_empty()
            || conn_state == "error"
            || conn_state == "auth"
            || (!last_error.is_empty() && !last_error.eq_ignore_ascii_case("none"));
        if !has_sync_err {
            return;
        }

        let raw_err = if !host_error.trim().is_empty() {
            host_error
        } else {
            last_error
        };
        let title = if conn_state == "auth" {
            "鉴权失败"
        } else {
            "通知同步异常"
        };
        let summary = build_error_summary_zh(conn_state, raw_err);

        ui.column().w_fill().gap(6).children(|ui| {
            ui.alert(summary).title(title).danger();
            ui.row().w_fill().gap(8).children(|ui| {
                let label = if self.error_details_expanded {
                    "收起详情"
                } else {
                    "查看详情"
                };
                if ui.button(label).ghost().small().clicked() {
                    self.error_details_expanded = !self.error_details_expanded;
                }
                if ui
                    .button("重试同步")
                    .icon(IconName::Refresh)
                    .outline()
                    .small()
                    .disabled(busy)
                    .clicked()
                {
                    *emitted = Some((
                        "android-tools.notifications.sync-now".to_owned(),
                        json!({}),
                    ));
                }
            });
            if self.error_details_expanded {
                let endpoint = snapshot
                    .get("subscription")
                    .and_then(|s| s.get("endpoint"))
                    .and_then(Value::as_str)
                    .unwrap_or("-");
                ui.column()
                    .w_fill()
                    .p(8)
                    .bg_muted()
                    .bordered()
                    .rounded_sm()
                    .children(|ui| {
                        ui.text(format!("地址：{endpoint}\n{raw_err}"))
                            .mono()
                            .text_sm()
                            .selectable();
                    });
            }
        });
    }

    fn render_search_bar(&mut self, ui: &mut Ui<'_>, result_count: usize) {
        ui.column()
            .w_fill()
            .p(8)
            .gap(6)
            .bg_surface()
            .bordered()
            .rounded_md()
            .children(|ui| {
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    ui.text_input(&mut self.search_query)
                        .placeholder("搜索通知内容、标签、频道或会话 ID…")
                        .icon(IconName::Search)
                        .clearable()
                        .small()
                        .w_fill();
                    ui.text(format!("{result_count} 条结果")).text_sm().muted();
                    if ui.button("关闭").icon(IconName::Close).ghost().small().clicked() {
                        self.search_visible = false;
                        self.search_query.clear();
                        self.search_all = false;
                    }
                });
                ui.row().w_fill().gap(10).items_center().children(|ui| {
                    ui.checkbox(&mut self.search_all, "搜索全部标签与 Claude 任务");
                    let scope = if self.search_all && !self.search_query.trim().is_empty() {
                        "范围：全部标签与 Claude 任务"
                    } else {
                        "范围：当前视图"
                    };
                    ui.text(scope).text_sm().muted();
                });
            });
    }

    fn render_label_chips(
        &mut self,
        ui: &mut Ui<'_>,
        chip_labels: &[String],
        filter_label: Option<&str>,
        unread_labels: &HashSet<String>,
        emitted: &mut Option<(String, Value)>,
    ) {
        ui.scroll()
            .flex_row()
            .w_fill()
            .h(36)
            .gap(6)
            .items_center()
            .children(|ui| {
                let all_selected = filter_label.is_none();
                let all_btn = ui.button("全部").small();
                let all_clicked = if all_selected {
                    all_btn.primary().clicked()
                } else {
                    all_btn.outline().clicked()
                };
                if all_clicked && !all_selected {
                    *emitted = Some((
                        "remote-notifications.filter.set".to_owned(),
                        json!({ "label": null }),
                    ));
                }

                for label in chip_labels {
                    let selected = filter_label == Some(label.as_str());
                    let unread = unread_labels.contains(label);
                    let display = if unread && !selected {
                        format!("● {label}")
                    } else {
                        label.clone()
                    };
                    let btn = ui.button(display).small();
                    let clicked = if selected {
                        btn.primary().clicked()
                    } else if unread {
                        btn.variant(ButtonVariant::Secondary).clicked()
                    } else {
                        btn.outline().clicked()
                    };
                    if clicked && !selected {
                        *emitted = Some((
                            "remote-notifications.filter.set".to_owned(),
                            json!({ "label": label }),
                        ));
                    }
                }
            });
    }

    fn render_message_list(
        &mut self,
        ui: &mut Ui<'_>,
        visible: &[&MessageItem],
        now_ms: i64,
        filter_label: Option<&str>,
        emitted: &mut Option<(String, Value)>,
    ) {
        if visible.is_empty() {
            let desc = if !self.search_query.trim().is_empty() {
                format!("没有包含“{}”的通知。", self.search_query.trim())
            } else if let Some(lbl) = filter_label {
                format!("标签“{lbl}”下暂无通知。")
            } else if self.view_tab == ViewTab::ClaudeTask {
                "暂无 Claude 自动任务通知。".to_owned()
            } else {
                "点击“立即同步”拉取远程签名通知，或等待后台服务自动同步。".to_owned()
            };
            ui.empty("暂无通知")
                .icon(IconName::Bell)
                .description(desc)
                .children(|ui| {
                    if ui
                        .button("立即同步")
                        .icon(IconName::Refresh)
                        .primary()
                        .small()
                        .clicked()
                    {
                        *emitted = Some((
                            "android-tools.notifications.sync-now".to_owned(),
                            json!({}),
                        ));
                    }
                });
            return;
        }

        let t = ui.theme();
        let selected_id = self.selected_detail_id.clone();
        let keys: Vec<String> = visible.iter().map(|m| m.stable_id.clone()).collect();
        let mut open_detail: Option<String> = None;
        let mut copy_msg: Option<(String, String)> = None;
        let mut filter_req: Option<String> = None;
        let mut ack_req: Option<String> = None;

        ui.list(visible.len())
            .estimated_row_height(92)
            .fill()
            .scrollbar_gutter()
            .row_key(|idx| keys[idx].clone())
            .show(|ui, idx| {
                let item = visible[idx];
                let is_selected = selected_id.as_deref() == Some(item.stable_id.as_str());
                let (icon_name, icon_color) = icon_visual(&item.icon, &t);
                let preview = to_plain_preview(&item.reply_body);
                let preview_text = if preview.is_empty() {
                    item.reply_body.as_str()
                } else {
                    preview.as_str()
                };

                let mut card = ui
                    .column()
                    .w_fill()
                    .p(10)
                    .mb(6)
                    .gap(6)
                    .bg_surface()
                    .rounded_md();
                card = if is_selected {
                    card.border(1, t.accent)
                } else {
                    card.bordered()
                };
                let (_, card_resp) = card
                    .hover(|s| s.border(1, t.border_strong))
                    .children_with_response(|ui| {
                        ui.row().w_fill().gap(8).items_center().children(|ui| {
                            ui.icon(icon_name).size(16).text_color(icon_color);
                            if item.is_unread {
                                ui.badge("未读").warning();
                            }
                            ui.text(&item.label).font_semibold().truncate();
                            if item.has_custom_channel {
                                ui.badge(&item.channel);
                            }
                            if !item.session_display.is_empty() {
                                ui.badge(&item.session_display).primary();
                            }
                            ui.spacer();
                            ui.text(item.relative_time(now_ms))
                                .text_sm()
                                .muted()
                                .tooltip(item.absolute_time());
                            if ui
                                .button("详情")
                                .icon(IconName::FileText)
                                .ghost()
                                .small()
                                .clicked()
                            {
                                open_detail = Some(item.stable_id.clone());
                            }
                        });

                        ui.text(preview_text).line_clamp(3).w_fill();
                        if !item.quoted_request.is_empty() {
                            let q_preview = item
                                .quoted_request
                                .lines()
                                .next()
                                .unwrap_or("")
                                .trim_start_matches('>')
                                .trim();
                            if !q_preview.is_empty() {
                                ui.text(format!("引用：{q_preview}"))
                                    .text_sm()
                                    .muted()
                                    .truncate()
                                    .w_fill();
                            }
                        }
                    });

                if card_resp.double_clicked() {
                    open_detail = Some(item.stable_id.clone());
                }

                ui.context_menu(&card_resp).children(|ui| {
                    if ui.menu_item("查看详情").icon(IconName::FileText).clicked() {
                        open_detail = Some(item.stable_id.clone());
                    }
                    if ui.menu_item("复制原文").icon(IconName::Copy).clicked() {
                        copy_msg = Some((item.message.clone(), "已复制通知原文。".to_owned()));
                    }
                    if !item.session_id.is_empty()
                        && ui.menu_item("复制会话 ID").icon(IconName::Copy).clicked()
                    {
                        copy_msg = Some((item.session_id.clone(), "已复制会话 ID。".to_owned()));
                    }
                    ui.menu_separator();
                    if is_chip_label(&item.label)
                        && ui.menu_item("按此标签筛选").icon(IconName::Filter).clicked()
                    {
                        filter_req = Some(item.label.clone());
                    }
                    if item.is_unread
                        && ui.menu_item("标为已读").icon(IconName::Check).clicked()
                    {
                        ack_req = Some(item.stable_id.clone());
                    }
                });
            });

        if let Some(id) = open_detail {
            self.selected_detail_id = Some(id.clone());
            *emitted = Some((
                "remote-notifications.messages.ack".to_owned(),
                json!({ "messageId": id }),
            ));
        } else if let Some((text, notice)) = copy_msg {
            ui.copy_text(&text);
            self.copied_notice = Some(notice);
        } else if let Some(lbl) = filter_req {
            *emitted = Some((
                "remote-notifications.filter.set".to_owned(),
                json!({ "label": lbl }),
            ));
        } else if let Some(id) = ack_req {
            *emitted = Some((
                "remote-notifications.messages.ack".to_owned(),
                json!({ "messageId": id }),
            ));
        }
    }

    fn render_detail_panel(
        &mut self,
        ui: &mut Ui<'_>,
        item: &MessageItem,
        all_messages: &[MessageItem],
        now_ms: i64,
        emitted: &mut Option<(String, Value)>,
    ) {
        let t = ui.theme();
        let (icon_name, icon_color) = icon_visual(&item.icon, &t);

        // Session chain (oldest -> newest)
        let chain: Vec<&MessageItem> = if !item.session_id.is_empty() {
            all_messages
                .iter()
                .rev()
                .filter(|m| m.session_id == item.session_id)
                .collect()
        } else {
            Vec::new()
        };
        let chain_idx = chain
            .iter()
            .position(|m| m.stable_id == item.stable_id);
        let prev_id = chain_idx
            .and_then(|i| i.checked_sub(1))
            .and_then(|i| chain.get(i))
            .map(|m| m.stable_id.clone());
        let next_id = chain_idx
            .and_then(|i| chain.get(i + 1))
            .map(|m| m.stable_id.clone());

        if !chain.is_empty() {
            if ui.key_pressed(Key::Left)
                && let Some(ref pid) = prev_id
            {
                self.selected_detail_id = Some(pid.clone());
            }
            if ui.key_pressed(Key::Right)
                && let Some(ref nid) = next_id
            {
                self.selected_detail_id = Some(nid.clone());
            }
        }

        ui.column().fill().gap(8).children(|ui| {
            // Header metadata
            ui.flow().w_fill().gap(8).items_center().children(|ui| {
                ui.icon(icon_name).size(18).text_color(icon_color);
                ui.heading(&item.label);
                if item.has_custom_channel {
                    ui.badge(&item.channel);
                }
                if !item.session_display.is_empty() {
                    ui.badge(&item.session_display)
                        .primary();
                }
                if let Some(idx) = chain_idx {
                    ui.badge(format!("{} / {}", idx + 1, chain.len()));
                }
                ui.spacer();
                ui.text(item.relative_time(now_ms))
                    .text_sm()
                    .muted()
                    .tooltip(item.absolute_time());
            });

            // Scrollable Markdown body + optional quoted request card
            let mut copied_inline: Option<(String, String)> = None;
            ui.scroll()
                .fill()
                .p(12)
                .gap(8)
                .bg_surface()
                .bordered()
                .rounded_md()
                .children(|ui| {
                    let blocks = parse_markdown(&item.reply_body);
                    render_markdown_blocks(ui, &blocks, &mut copied_inline);

                    if !item.quoted_request.is_empty() {
                        ui.separator();
                        ui.column()
                            .w_fill()
                            .p(10)
                            .gap(4)
                            .bg_muted()
                            .rounded_sm()
                            .children(|ui| {
                                ui.text("原文仅供参考").text_sm().font_semibold().muted();
                                let q_blocks = parse_markdown(&item.quoted_request);
                                render_markdown_blocks(ui, &q_blocks, &mut copied_inline);
                            });
                    }
                });
            if let Some((text, notice)) = copied_inline {
                ui.copy_text(&text);
                self.copied_notice = Some(notice);
            }

            // Detail action footer
            ui.flow().w_fill().gap(8).items_center().children(|ui| {
                if !chain.is_empty() {
                    if ui
                        .button("上一条")
                        .icon(IconName::ChevronLeft)
                        .outline()
                        .small()
                        .disabled(prev_id.is_none())
                        .clicked()
                        && let Some(pid) = prev_id
                    {
                        self.selected_detail_id = Some(pid);
                    }
                    if ui
                        .button("下一条")
                        .icon_end(IconName::ChevronRight)
                        .outline()
                        .small()
                        .disabled(next_id.is_none())
                        .clicked()
                        && let Some(nid) = next_id
                    {
                        self.selected_detail_id = Some(nid);
                    }
                }
                ui.spacer();
                if ui
                    .button("复制原文")
                    .icon(IconName::Copy)
                    .primary()
                    .small()
                    .clicked()
                {
                    ui.copy_text(&item.message);
                    self.copied_notice = Some("已复制通知原文。".to_owned());
                }
                if !item.session_id.is_empty()
                    && ui
                        .button("复制会话 ID")
                        .icon(IconName::Copy)
                        .outline()
                        .small()
                        .clicked()
                {
                    ui.copy_text(&item.session_id);
                    self.copied_notice = Some("已复制会话 ID。".to_owned());
                }
                if !item.quoted_request.is_empty()
                    && ui
                        .button("复制引用")
                        .icon(IconName::Copy)
                        .ghost()
                        .small()
                        .clicked()
                {
                    ui.copy_text(&item.quoted_request);
                    self.copied_notice = Some("已复制引用内容。".to_owned());
                }
                if ui
                    .button("关闭")
                    .icon(IconName::Close)
                    .outline()
                    .small()
                    .clicked()
                {
                    self.selected_detail_id = None;
                }
            });

            let _ = emitted;
        });
    }

    fn render_settings(
        &mut self,
        ui: &mut Ui<'_>,
        snapshot: &Value,
        busy: bool,
        emitted: &mut Option<(String, Value)>,
    ) {
        let host_err = self.validate_host_draft();
        let port_err = self.validate_port_draft();
        let channel_err = self.validate_channel_draft();
        let interval_err = self.validate_interval_draft();
        let key_err = self.private_key_path_draft.trim().is_empty().then_some("请输入私钥路径。");
        let draft_valid = host_err.is_none()
            && port_err.is_none()
            && channel_err.is_none()
            && interval_err.is_none()
            && key_err.is_none();

        let key_status = snapshot
            .get("privateKeyStatus")
            .and_then(Value::as_str)
            .unwrap_or("仅保存路径，绝不会读取或显示私钥内容。");
        let key_exists = snapshot
            .get("privateKeyExists")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        ui.scroll().fill().children(|ui| {
            ui.column().w_fill().max_w(760).gap(12).children(|ui| {
                ui.card().children(|ui| {
                    ui.heading("通知源与签名配置");
                    ui.text("配置远程签名拉取地址、频道、轮询间隔与 SSH 私钥路径。保存后后台服务将立即重载。")
                        .text_sm()
                        .muted();

                    ui.form().children(|ui| {
                        ui.field("协议").children(|ui| {
                            ui.select(&mut self.protocol_idx, &PROTOCOL_OPTIONS).w(140);
                        });
                        ui.field("主机")
                            .when_some(host_err, |f, e| f.error(e))
                            .children(|ui| {
                                ui.text_input(&mut self.host_draft)
                                    .placeholder("message.example.com")
                                    .w_fill();
                            });
                        ui.field("端口")
                            .when_some(port_err, |f, e| f.error(e))
                            .children(|ui| {
                                ui.text_input(&mut self.port_draft)
                                    .placeholder("8888")
                                    .w(120);
                            });
                        ui.field("频道")
                            .when_some(channel_err, |f, e| f.error(e))
                            .children(|ui| {
                                ui.text_input(&mut self.channel_draft)
                                    .placeholder("default")
                                    .w_fill();
                            });
                        ui.field("轮询间隔（秒）")
                            .description("允许范围：5–3600 秒。")
                            .when_some(interval_err, |f, e| f.error(e))
                            .children(|ui| {
                                ui.text_input(&mut self.poll_interval_draft)
                                    .placeholder("5")
                                    .w(120);
                            });
                        ui.field("SSH 私钥路径")
                            .description(key_status)
                            .when_some(key_err, |f, e| f.error(e))
                            .children(|ui| {
                                ui.row().w_fill().gap(6).items_center().children(|ui| {
                                    ui.icon(if key_exists {
                                        IconName::Lock
                                    } else {
                                        IconName::Unlock
                                    })
                                    .size(16);
                                    ui.text_input(&mut self.private_key_path_draft)
                                        .mono()
                                        .placeholder("~/.ssh/id_ed25519")
                                        .w_fill();
                                });
                            });
                        ui.field("通知横幅").children(|ui| {
                            ui.switch(
                                &mut self.keep_banners_draft,
                                "常驻 Windows 通知横幅直到手动关闭",
                            );
                        });
                    });

                    // Test result feedback banner
                    if let Some(test) = snapshot.get("settingsTest").filter(|v| v.is_object()) {
                        let ok = test.get("ok").and_then(Value::as_bool).unwrap_or(false);
                        let latency = test.get("latencyMs").and_then(Value::as_u64).unwrap_or(0);
                        let fetched = test.get("fetched").and_then(Value::as_u64).unwrap_or(0);
                        let err = test.get("error").and_then(Value::as_str).unwrap_or("");
                        if ok {
                            ui.alert(format!(
                                "连接与签名校验通过（耗时 {latency} ms，试拉取 {fetched} 条）。"
                            ))
                            .success();
                        } else {
                            ui.alert(format!("测试失败：{err}")).danger();
                        }
                    }

                    ui.flow().w_fill().gap(8).justify_end().children(|ui| {
                        if ui.button("恢复更改").outline().small().disabled(busy).clicked() {
                            self.settings_loaded = false;
                            *emitted = Some((
                                "remote-notifications.settings.reset".to_owned(),
                                json!({ "toDefault": false }),
                            ));
                        }
                        if ui.button("恢复默认").ghost().small().disabled(busy).clicked() {
                            self.settings_loaded = false;
                            *emitted = Some((
                                "remote-notifications.settings.reset".to_owned(),
                                json!({ "toDefault": true }),
                            ));
                        }
                        if ui
                            .button("测试连接与签名")
                            .outline()
                            .small()
                            .loading(busy)
                            .disabled(busy || !draft_valid)
                            .clicked()
                        {
                            *emitted = Some((
                                "remote-notifications.settings.test".to_owned(),
                                self.draft_settings_json(),
                            ));
                        }
                        if ui
                            .button("保存并重启同步")
                            .primary()
                            .small()
                            .loading(busy)
                            .disabled(busy || !draft_valid)
                            .clicked()
                        {
                            *emitted = Some((
                                "remote-notifications.settings.save".to_owned(),
                                self.draft_settings_json(),
                            ));
                        }
                    });
                });

                // Diagnostics card
                ui.card().children(|ui| {
                    ui.heading("服务诊断");
                    if let Some(checks) = snapshot
                        .get("status")
                        .and_then(|s| s.get("checks"))
                        .and_then(Value::as_array)
                    {
                        for check in checks {
                            let healthy = check
                                .get("healthy")
                                .and_then(Value::as_bool)
                                .unwrap_or(false);
                            let title = check.get("title").and_then(Value::as_str).unwrap_or("");
                            let detail = check.get("detail").and_then(Value::as_str).unwrap_or("");
                            ui.row().w_fill().gap(8).items_center().children(|ui| {
                                if healthy {
                                    ui.badge("正常").success();
                                } else {
                                    ui.badge("异常").warning();
                                }
                                ui.text(title).font_medium();
                                ui.text(detail).text_sm().muted().w_fill();
                            });
                        }
                    }
                    ui.flow().w_fill().gap(8).children(|ui| {
                        if ui
                            .button("检查服务状态")
                            .icon(IconName::Info)
                            .outline()
                            .small()
                            .disabled(busy)
                            .clicked()
                        {
                            *emitted = Some((
                                "android-tools.notifications.server.check".to_owned(),
                                json!({}),
                            ));
                        }
                        if ui
                            .button("发送测试通知")
                            .icon(IconName::Bell)
                            .outline()
                            .small()
                            .disabled(busy)
                            .clicked()
                        {
                            *emitted = Some((
                                "android-tools.notifications.test-event".to_owned(),
                                json!({
                                    "title": "Remote Notifications 测试",
                                    "message": "这是一条来自本地设置页面的测试通知。"
                                }),
                            ));
                        }
                    });
                });
            });
        });
    }

    fn draft_settings_json(&self) -> Value {
        let protocol = if self.protocol_idx == 1 {
            "http"
        } else {
            "https"
        };
        let port = self.port_draft.trim().parse::<u16>().unwrap_or(DEFAULT_PORT);
        let poll = self
            .poll_interval_draft
            .trim()
            .parse::<u32>()
            .unwrap_or(DEFAULT_POLL_INTERVAL_SECONDS);
        json!({
            "protocol": protocol,
            "host": self.host_draft.trim(),
            "port": port,
            "channel": self.channel_draft.trim(),
            "pollIntervalSeconds": poll,
            "privateKeyPath": self.private_key_path_draft.trim(),
            "keepWindowsBanners": self.keep_banners_draft,
        })
    }

    fn validate_host_draft(&self) -> Option<&'static str> {
        let h = self.host_draft.trim();
        if h.is_empty() || h.chars().any(char::is_whitespace) || h.contains('/') || h.contains('\\')
        {
            Some("请输入不含协议或路径的主机名/IP。")
        } else {
            None
        }
    }

    fn validate_port_draft(&self) -> Option<&'static str> {
        match self.port_draft.trim().parse::<u16>() {
            Ok(p) if p >= 1 => None,
            _ => Some("端口必须在 1–65535 之间。"),
        }
    }

    fn validate_channel_draft(&self) -> Option<&'static str> {
        let c = self.channel_draft.trim();
        if c.is_empty() || c.chars().count() > 128 || c.chars().any(char::is_control) {
            Some("频道长度须为 1–128 个可打印字符。")
        } else {
            None
        }
    }

    fn validate_interval_draft(&self) -> Option<&'static str> {
        match self.poll_interval_draft.trim().parse::<u32>() {
            Ok(s) if (5..=3600).contains(&s) => None,
            _ => Some("轮询间隔必须在 5–3600 秒之间。"),
        }
    }

    fn observe_host_event(&mut self, snapshot: &Value) {
        let Some(event) = snapshot.get("_event").and_then(Value::as_object) else {
            return;
        };
        let (Some(seq), Some(event_type)) = (
            event.get("seq").and_then(Value::as_u64),
            event.get("type").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()),
        ) else {
            return;
        };
        if self.last_event_seq.is_some_and(|prev| seq <= prev) {
            return;
        }
        self.last_event_seq = Some(seq);
        let payload = event.get("payload").unwrap_or(&Value::Null);
        match event_type {
            "backfill.completed" | "inbox.cleared" => {
                self.pending_inbox_refresh = true;
                self.pending_claude_refresh = true;
            }
            "message.received" if !is_hidden_event_payload(payload) => {
                let is_claude = payload
                    .get("isClaudeTask")
                    .and_then(Value::as_bool)
                    .unwrap_or_else(|| event_payload_label(payload) == CLAUDE_TASK_LABEL);
                if is_claude {
                    self.pending_claude_refresh = true;
                } else {
                    self.pending_inbox_refresh = true;
                }
            }
            _ => {}
        }
    }

    fn apply_pending_event_refresh(&mut self, busy: bool, emitted: &mut Option<(String, Value)>) {
        if let Some((cmd, _)) = emitted.as_ref() {
            if cmd == "remote-notifications.state" {
                self.pending_inbox_refresh = false;
                self.pending_claude_refresh = false;
            }
            return;
        }
        let global_search = self.search_all && !self.search_query.trim().is_empty();
        let relevant = match self.view_tab {
            ViewTab::Inbox => {
                self.pending_inbox_refresh || (global_search && self.pending_claude_refresh)
            }
            ViewTab::ClaudeTask => {
                self.pending_claude_refresh || (global_search && self.pending_inbox_refresh)
            }
            ViewTab::Settings => false,
        };
        if !busy && relevant {
            self.pending_inbox_refresh = false;
            self.pending_claude_refresh = false;
            *emitted = Some(("remote-notifications.state".to_owned(), json!({})));
        }
    }
}

fn event_payload_label(payload: &Value) -> String {
    let get = |k| payload.get(k).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
    get("label")
        .map(str::to_owned)
        .or_else(|| get("message").map(|m| extract_label(&strip_leading_quoted_request(m))))
        .or_else(|| get("title").map(str::to_owned))
        .unwrap_or_default()
}

fn is_hidden_event_payload(payload: &Value) -> bool {
    let kind = payload.get("contentKind").and_then(Value::as_str).unwrap_or("").trim();
    ["agent_internal", "claude_agent_internal", "system_health"]
        .iter()
        .any(|k| kind.eq_ignore_ascii_case(k))
        || payload.get("isSystemHealth").and_then(Value::as_bool) == Some(true)
        || (payload
            .get("sourceClient")
            .and_then(Value::as_str)
            .is_some_and(|s| s.trim().eq_ignore_ascii_case("chris-health"))
            && event_payload_label(payload).starts_with(SYSTEM_HEALTH_LABEL_PREFIX))
}

fn render_markdown_blocks(
    ui: &mut Ui<'_>,
    blocks: &[Block],
    copied_inline: &mut Option<(String, String)>,
) {
    let t = ui.theme();
    for block in blocks {
        match block {
            Block::Heading { level, inlines } => {
                let size = match level {
                    1 => t.font_size_title,
                    2 => t.font_size_heading,
                    _ => t.font_size + 1.0,
                };
                let urls: Vec<String> = collect_urls(inlines);
                let clicked = ui
                    .rich_text(|rt| render_inlines(rt, inlines, true))
                    .text_size(size)
                    .selectable()
                    .w_fill()
                    .clicked_key();
                if let Some(url) = clicked.and_then(|i| urls.get(i)) {
                    *copied_inline = Some((url.clone(), format!("已复制链接：{url}")));
                }
            }
            Block::Paragraph { inlines } => {
                let urls: Vec<String> = collect_urls(inlines);
                let clicked = ui
                    .rich_text(|rt| render_inlines(rt, inlines, false))
                    .selectable()
                    .w_fill()
                    .clicked_key();
                if let Some(url) = clicked.and_then(|i| urls.get(i)) {
                    *copied_inline = Some((url.clone(), format!("已复制链接：{url}")));
                }
            }
            Block::CodeBlock { lang, code } => {
                ui.column()
                    .w_fill()
                    .p(8)
                    .gap(4)
                    .bg_muted()
                    .bordered()
                    .rounded_sm()
                    .children(|ui| {
                        ui.row().w_fill().items_center().children(|ui| {
                            let label = if lang.is_empty() { "code" } else { lang.as_str() };
                            ui.icon(IconName::Code).size(14);
                            ui.text(label).text_sm().muted();
                            ui.spacer();
                            if ui
                                .button("复制代码")
                                .icon(IconName::Copy)
                                .ghost()
                                .small()
                                .clicked()
                            {
                                *copied_inline = Some((code.clone(), "已复制代码块。".to_owned()));
                            }
                        });
                        ui.text(code).mono().text_sm().selectable().w_fill();
                    });
            }
            Block::Quote { blocks: inner } => {
                ui.row().w_fill().gap(8).items_stretch().children(|ui| {
                    ui.container(Style::default().w(3).bg(t.border_strong).rounded(2));
                    ui.column().w_fill().gap(4).muted().children(|ui| {
                        render_markdown_blocks(ui, inner, copied_inline);
                    });
                });
            }
            Block::List { ordered, items } => {
                ui.column().w_fill().gap(3).pl(6).children(|ui| {
                    for (idx, item) in items.iter().enumerate() {
                        let marker = match item.checked {
                            Some(true) => "☑".to_owned(),
                            Some(false) => "☐".to_owned(),
                            None if *ordered => format!("{}.", idx + 1),
                            None => "•".to_owned(),
                        };
                        let urls: Vec<String> = collect_urls(&item.inlines);
                        ui.row().w_fill().gap(6).items_start().children(|ui| {
                            ui.text(marker).muted();
                            let clicked = ui
                                .rich_text(|rt| render_inlines(rt, &item.inlines, false))
                                .selectable()
                                .w_fill()
                                .clicked_key();
                            if let Some(url) = clicked.and_then(|i| urls.get(i)) {
                                *copied_inline = Some((url.clone(), format!("已复制链接：{url}")));
                            }
                        });
                    }
                });
            }
            Block::Table { headers, rows } => {
                ui.column().w_fill().bordered().rounded_sm().children(|ui| {
                    ui.row().w_fill().bg_muted().p(6).gap(8).children(|ui| {
                        for cell in headers {
                            ui.rich_text::<usize>(|rt| render_inlines(rt, cell, true))
                                .w_fill();
                        }
                    });
                    for row in rows {
                        ui.separator();
                        ui.row().w_fill().p(6).gap(8).children(|ui| {
                            for cell in row {
                                ui.rich_text::<usize>(|rt| render_inlines(rt, cell, false))
                                    .selectable()
                                    .w_fill();
                            }
                        });
                    }
                });
            }
            Block::Rule => {
                ui.separator();
            }
        }
    }
}

fn collect_urls(inlines: &[Inline]) -> Vec<String> {
    inlines
        .iter()
        .filter_map(|item| match item {
            Inline::Link { url, .. } => Some(url.clone()),
            _ => None,
        })
        .collect()
}

fn render_inlines(rt: &mut cpui::RichTextUi<'_, '_, usize>, inlines: &[Inline], force_bold: bool) {
    let mut link_idx = 0usize;
    for inline in inlines {
        match inline {
            Inline::Text(s) => {
                let run = rt.text(s);
                if force_bold {
                    run.font_bold();
                }
            }
            Inline::Bold(s) => {
                rt.bold(s);
            }
            Inline::Italic(s) => {
                let run = rt.italic(s);
                if force_bold {
                    run.font_bold();
                }
            }
            Inline::Strike(s) => {
                rt.text(s).line_through();
            }
            Inline::Code(s) => {
                rt.code(s);
            }
            Inline::Link { label, .. } => {
                rt.link(label, link_idx);
                link_idx += 1;
            }
        }
    }
}

fn icon_visual(icon: &str, t: &cpui::Theme) -> (IconName, Color) {
    match icon.to_ascii_lowercase().as_str() {
        "error" | "danger" => (IconName::Error, t.danger),
        "warning" | "warn" => (IconName::Warning, t.warning),
        "success" | "ok" | "check" => (IconName::Success, t.success),
        "claude" | "cursor" | "codex" | "dsh" => (IconName::Bell, t.accent),
        "clock" => (IconName::Clock, t.muted_foreground),
        _ => (IconName::Info, t.accent),
    }
}

fn current_epoch_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_draft_sync_and_validation() {
        let mut page = Page::default();
        let snap = json!({
            "settings": {
                "protocol": "http",
                "host": "127.0.0.1",
                "port": 18080,
                "channel": "team",
                "pollIntervalSeconds": 12,
                "privateKeyPath": "/tmp/test_key",
                "keepWindowsBanners": true
            }
        });
        page.sync_settings_draft_if_needed(&snap);
        assert_eq!(page.protocol_idx, 1);
        assert_eq!(page.host_draft, "127.0.0.1");
        assert_eq!(page.port_draft, "18080");
        assert!(page.keep_banners_draft);
        assert!(page.validate_host_draft().is_none());
        assert!(page.validate_port_draft().is_none());
        assert!(page.validate_channel_draft().is_none());
        assert!(page.validate_interval_draft().is_none());

        page.port_draft = "0".into();
        assert!(page.validate_port_draft().is_some());
        page.poll_interval_draft = "2".into();
        assert!(page.validate_interval_draft().is_some());
        page.host_draft = "bad/host".into();
        assert!(page.validate_host_draft().is_some());
    }

    #[test]
    fn message_filtering_separates_claude_task_and_health() {
        let items: Vec<MessageItem> = [
            json!({
                "id": "1",
                "stableId": "1",
                "label": "Codex",
                "message": "[Codex] build green",
                "isClaudeTask": false,
                "isSystemHealth": false
            }),
            json!({
                "id": "2",
                "stableId": "2",
                "label": "Claude Task",
                "message": "[Claude Task] auto nudge",
                "isClaudeTask": true,
                "isSystemHealth": false
            }),
            json!({
                "id": "3",
                "stableId": "3",
                "label": "CHRS 健康",
                "message": "[CHRS 健康] ok",
                "isClaudeTask": false,
                "isSystemHealth": true
            }),
        ]
        .iter()
        .filter_map(MessageItem::from_json)
        .collect();

        let mut page = Page::default();
        assert_eq!(page.filter_visible(&items, None).len(), 1);
        assert_eq!(page.filter_visible(&items, None)[0].id, "1");

        page.view_tab = ViewTab::ClaudeTask;
        assert_eq!(page.filter_visible(&items, None).len(), 1);
        assert_eq!(page.filter_visible(&items, None)[0].id, "2");

        page.view_tab = ViewTab::Inbox;
        page.search_query = "nudge".into();
        assert!(page.filter_visible(&items, None).is_empty());
        page.search_all = true;
        assert_eq!(page.filter_visible(&items, None).len(), 1);
        assert_eq!(page.filter_visible(&items, None)[0].id, "2");
    }

    fn flush(page: &mut Page, busy: bool) -> Option<String> {
        let mut out = None;
        page.apply_pending_event_refresh(busy, &mut out);
        out.map(|(cmd, args)| {
            assert_eq!(args, json!({}));
            cmd
        })
    }

    fn ev(page: &mut Page, seq: u64, ty: &str, payload: Value, busy: bool) -> Option<String> {
        let ev = json!({ "seq": seq, "type": ty, "payload": payload });
        page.observe_host_event(&json!({ "_event": ev }));
        flush(page, busy)
    }

    #[test]
    fn live_event_refreshes_once_dedups_and_ignores_unrelated() {
        let mut p = Page::default();
        let read = Some("remote-notifications.state".to_owned());
        let msg = json!({ "message": "[Codex] secret" });
        assert_eq!(ev(&mut p, 1, "message.received", msg.clone(), false), read);
        assert_eq!(ev(&mut p, 1, "message.received", msg, false), None);
        assert_eq!(flush(&mut p, false), None);
        assert_eq!(ev(&mut p, 0, "inbox.cleared", json!({}), false), None);
        p.observe_host_event(&json!({ "_event": { "type": "message.received" } }));
        assert_eq!(p.last_event_seq, Some(1));
        assert_eq!(ev(&mut p, 2, "server.connected", json!({}), false), None);
        let hidden = json!({ "contentKind": "agent_internal" });
        assert_eq!(ev(&mut p, 3, "message.received", hidden, false), None);
        let health = json!({ "sourceClient": "chris-health", "message": "[CHRS 健康] ok" });
        assert_eq!(ev(&mut p, 4, "message.received", health, false), None);
        assert_eq!(ev(&mut p, 5, "backfill.completed", json!({}), false), read);
        assert_eq!(ev(&mut p, 6, "inbox.cleared", json!({}), false), read);
        assert!(p.copied_notice.is_none());
    }

    #[test]
    fn live_event_defers_while_busy_or_hidden_tab_and_preserves_state() {
        let mut p = Page::default();
        let read = Some("remote-notifications.state".to_owned());
        let settings = json!({ "settings": { "host": "a.test", "port": 8888 } });
        p.sync_settings_draft_if_needed(&settings);
        p.host_draft = "draft.local".into();
        p.search_query = "keep".into();
        p.selected_detail_id = Some("m1".into());
        assert_eq!(ev(&mut p, 1, "message.received", json!({}), true), None);
        assert_eq!(ev(&mut p, 2, "message.received", json!({}), true), None);
        let mut ack = Some(("remote-notifications.messages.ack".to_owned(), json!({})));
        p.apply_pending_event_refresh(false, &mut ack);
        assert_eq!(ack.unwrap().0, "remote-notifications.messages.ack");
        assert_eq!(flush(&mut p, false), read);
        assert_eq!(flush(&mut p, false), None);
        p.view_tab = ViewTab::Settings;
        assert_eq!(ev(&mut p, 3, "inbox.cleared", json!({}), false), None);
        p.sync_settings_draft_if_needed(&settings);
        assert_eq!(p.host_draft, "draft.local");
        p.view_tab = ViewTab::Inbox;
        assert_eq!(flush(&mut p, false), read);
        let claude = json!({ "message": "> q\n\n[Claude Task] run" });
        assert_eq!(ev(&mut p, 4, "message.received", claude.clone(), false), None);
        p.search_all = true;
        assert_eq!(flush(&mut p, false), read);
        p.search_all = false;
        assert_eq!(ev(&mut p, 5, "message.received", claude, false), None);
        p.view_tab = ViewTab::ClaudeTask;
        assert_eq!(flush(&mut p, false), read);
        let mut manual = Some(("remote-notifications.state".to_owned(), json!({})));
        assert_eq!(ev(&mut p, 6, "inbox.cleared", json!({}), true), None);
        p.apply_pending_event_refresh(false, &mut manual);
        assert_eq!(flush(&mut p, false), None);
        assert_eq!(p.selected_detail_id.as_deref(), Some("m1"));
        assert_eq!(p.search_query, "keep");
        assert!(p.copied_notice.is_none());
    }
}
