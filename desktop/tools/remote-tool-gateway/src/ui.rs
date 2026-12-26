//! Native Chinese CPUI `=0.4.3` page for Remote Tool Gateway.
//!
//! Renders no global navigation or page title, contains no hardcoded mock state, performs no
//! network operations on paint, and emits at most one `(command, args)` action per frame.

use std::collections::HashSet;

use cpui::{IconName, Tone, Ui};
use serde_json::{Value, json};

const CMD_INSPECT: &str = "remote-tool-gateway.inspect";
const CMD_LISTENER_START: &str = "remote-tool-gateway.listener.start";
const CMD_LISTENER_STOP: &str = "remote-tool-gateway.listener.stop";
const CMD_GRANT_CREATE: &str = "remote-tool-gateway.grant.create";
const CMD_GRANT_UPDATE: &str = "remote-tool-gateway.grant.update";
const CMD_GRANT_REVOKE: &str = "remote-tool-gateway.grant.revoke";
const CMD_GRANT_CODE: &str = "remote-tool-gateway.grant.code";
const CMD_CONFIRMATION_CLAIM: &str = "remote-tool-gateway.confirmation.claim";
const CMD_CONFIRMATION_RESOLVE: &str = "remote-tool-gateway.confirmation.resolve";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Tab {
    #[default]
    Overview,
    Grants,
    Pending,
    Activity,
}

/// Host-driven CPUI page for the remote tool gateway.
#[derive(Default)]
pub struct Page {
    tab: Tab,
    initial_query_sent: bool,
    address_draft: String,
    port_draft: String,
    endpoint_edited: bool,
    device_name_draft: String,
    allow_elevated_draft: bool,
    command_filter: String,
    selected_commands: HashSet<String>,
    editing_grant_id: String,
    /// Connection code explicitly requested via `grant.create` / `grant.code`.
    /// Dropped on hide, revocation, or when the owning grant disappears from `inspect`.
    revealed_code: String,
    revealed_grant_id: String,
    revealed_context: String,
    last_code_signature: String,
    last_claimed_notice: String,
    last_claimed_id: String,
}

impl Page {
    /// Draws the gateway page using the latest host `snapshot` and optionally returns a command
    /// invocation `(command_id, args)` to execute.
    pub fn show(&mut self, ui: &mut Ui<'_>, snapshot: &Value) -> Option<(String, Value)> {
        let mut emitted: Option<(String, Value)> = None;
        let view = SnapshotView::parse(snapshot);

        self.sync_from_snapshot(&view);

        // Safe initial read-only query when first mounted with an empty `{}` snapshot.
        // Never performs automatic writes or loops on busy/error states.
        if !self.initial_query_sent
            && !view.has_gateway_data
            && !view.busy
            && view.host_error.is_empty()
        {
            self.initial_query_sent = true;
            emitted = Some((CMD_INSPECT.to_owned(), json!({ "includeCatalog": true })));
        }

        let compact = ui.theme().compact();
        ui.with_theme(compact, |ui| {
            ui.column().fill().p(12).gap(10).children(|ui| {
                self.render_status_bar(ui, &view, &mut emitted);

                if !view.host_error.is_empty() {
                    ui.alert(view.host_error.as_str()).danger().title("操作失败");
                }
                if !view.listener_error.is_empty() {
                    ui.alert(view.listener_error.as_str()).warning().title("监听提示");
                }
                if !view.catalog_error.is_empty() {
                    ui.alert(view.catalog_error.as_str()).warning().title("工具目录不可用");
                }
                if !self.last_claimed_notice.is_empty() {
                    if ui
                        .alert(self.last_claimed_notice.as_str())
                        .primary()
                        .title("已受理待确认调用")
                        .closable()
                        .closed()
                    {
                        self.last_claimed_notice.clear();
                    }
                }

                // Surface pending desktop confirmations prominently on every tab.
                let waiting_count = view.pending.iter().filter(|p| !p.claimed).count();
                if waiting_count > 0 && self.tab != Tab::Pending {
                    let msg = format!(
                        "有 {waiting_count} 条来自手机的敏感操作正在等待电脑确认；点击确认后才会执行。"
                    );
                    ui.row()
                        .w_fill()
                        .px(10)
                        .py(6)
                        .gap(8)
                        .items_center()
                        .bg_muted()
                        .bordered()
                        .rounded_md()
                        .children(|ui| {
                            ui.icon(IconName::Warning).size(15);
                            ui.text(msg).text_sm().w_fill();
                            if ui.button("立即查看").outline().small().clicked() {
                                self.tab = Tab::Pending;
                            }
                        });
                }

                let pending_label = if view.pending.is_empty() {
                    "待确认".to_owned()
                } else {
                    format!("待确认 ({})", view.pending.len())
                };
                let grants_label = if view.grants.is_empty() {
                    "设备授权".to_owned()
                } else {
                    format!("设备授权 ({})", view.grants.len())
                };
                let tabs = [
                    (Tab::Overview, "总览与监听".to_owned()),
                    (Tab::Pending, pending_label),
                    (Tab::Grants, grants_label),
                    (Tab::Activity, "调用与审计".to_owned()),
                ];
                ui.tabs(&mut self.tab, &tabs).line();

                ui.scroll().fill().children(|ui| {
                    ui.column().w_fill().gap(10).pb(8).children(|ui| match self.tab {
                        Tab::Overview => {
                            self.render_listener_card(ui, &view, &mut emitted);
                            self.render_overview_summary(ui, &view);
                        }
                        Tab::Pending => {
                            self.render_pending_section(ui, &view, &mut emitted);
                        }
                        Tab::Grants => {
                            self.render_revealed_code_card(ui);
                            self.render_grants_list_card(ui, &view, &mut emitted);
                            self.render_grant_editor_card(ui, &view, &mut emitted);
                        }
                        Tab::Activity => {
                            self.render_activity_section(ui, &view);
                        }
                    });
                });
            });
        });

        emitted
    }

    fn sync_from_snapshot(&mut self, view: &SnapshotView) {
        if !self.endpoint_edited {
            if !view.listener.address.is_empty() {
                self.address_draft = view.listener.address.clone();
            } else if self.address_draft.is_empty()
                && let Some(first) = view.listener.available_addresses.first()
            {
                self.address_draft = first.clone();
            }

            if view.listener.port > 0 {
                self.port_draft = view.listener.port.to_string();
            } else if view.default_port > 0 && self.port_draft.is_empty() {
                self.port_draft = view.default_port.to_string();
            }
        }

        // Reveal connection code only from an explicit grant.create / grant.code snapshot,
        // deduplicated so clicking "隐藏连接码" is not undone by the same stale snapshot.
        if (view.command == CMD_GRANT_CREATE || view.command == CMD_GRANT_CODE)
            && !view.code_payload.is_empty()
        {
            let sig = format!(
                "{}:{}:{}",
                view.command, view.code_grant_id, view.code_payload
            );
            if sig != self.last_code_signature {
                self.last_code_signature = sig;
                self.revealed_code = view.code_payload.clone();
                self.revealed_grant_id = view.code_grant_id.clone();
                let name = if view.code_device_name.is_empty() {
                    "设备"
                } else {
                    view.code_device_name.as_str()
                };
                self.revealed_context = if view.code_endpoint.is_empty() {
                    name.to_owned()
                } else {
                    format!("{name} · {}", view.code_endpoint)
                };
                self.tab = Tab::Grants;
            }
        }

        // Drop any revealed credential if its grant vanished in a subsequent inspect snapshot.
        if view.command == CMD_INSPECT
            && !self.revealed_grant_id.is_empty()
            && !view
                .grants
                .iter()
                .any(|g| g.grant_id == self.revealed_grant_id)
        {
            self.clear_revealed_code();
        }

        if view.command == CMD_CONFIRMATION_CLAIM
            && !view.claimed_invocation_id.is_empty()
            && view.claimed_invocation_id != self.last_claimed_id
        {
            self.last_claimed_id = view.claimed_invocation_id.clone();
            let summary = if view.claimed_args_summary.is_empty() {
                "无参数".to_owned()
            } else {
                view.claimed_args_summary.clone()
            };
            self.last_claimed_notice = format!(
                "已领取 {}（{} · {}），请由宿主通过原调用编号执行并回报结果。",
                view.claimed_command_id, view.claimed_device_name, summary
            );
        }
    }

    fn clear_revealed_code(&mut self) {
        self.revealed_code.clear();
        self.revealed_grant_id.clear();
        self.revealed_context.clear();
    }

    fn render_status_bar(
        &mut self,
        ui: &mut Ui<'_>,
        view: &SnapshotView,
        emitted: &mut Option<(String, Value)>,
    ) {
        ui.row()
            .w_fill()
            .px(10)
            .py(6)
            .gap(8)
            .items_center()
            .bg_surface()
            .bordered()
            .rounded_md()
            .children(|ui| {
                if view.listener.running {
                    ui.badge("监听中").success().icon(IconName::Wifi);
                } else {
                    ui.badge("未监听").icon(IconName::WifiOff);
                }

                let status_text = if !view.listener.endpoint.is_empty() && view.listener.running {
                    view.listener.endpoint.clone()
                } else if !view.listener.message.is_empty() {
                    view.listener.message.clone()
                } else if view.has_gateway_data {
                    "默认关闭，不会绑定网络地址".to_owned()
                } else {
                    "正在等待宿主返回状态…".to_owned()
                };
                ui.text(status_text).text_sm().truncate().w_fill();

                if view.has_gateway_data {
                    let host_badge = if view.host_reachable {
                        ("宿主在线", Tone::Success)
                    } else {
                        ("宿主未连接", Tone::Neutral)
                    };
                    ui.badge(host_badge.0).tone(host_badge.1);
                }

                if view.busy {
                    ui.spinner().size(14);
                }

                if ui
                    .button("刷新")
                    .outline()
                    .small()
                    .icon(IconName::Refresh)
                    .disabled(view.busy)
                    .clicked()
                {
                    *emitted = Some((CMD_INSPECT.to_owned(), json!({ "includeCatalog": true })));
                }
            });
    }

    fn render_listener_card(
        &mut self,
        ui: &mut Ui<'_>,
        view: &SnapshotView,
        emitted: &mut Option<(String, Value)>,
    ) {
        ui.card().gap(8).p(12).children(|ui| {
            ui.row().w_fill().items_center().gap(8).children(|ui| {
                ui.icon(IconName::ShieldCheck).size(16);
                ui.text("Tailscale 监听设置").font_semibold();
                ui.spacer();
                if view.listener.running {
                    ui.badge("仅限 Tailnet").success();
                } else {
                    ui.badge("默认关闭");
                }
            });
            ui.text("只绑定本机当前的 Tailscale IP（100.64.0.0/10 或 fd7a:115c:a1e0::/48），拒绝公网、普通局域网及通配地址。")
                .text_sm()
                .muted();

            ui.row().w_fill().gap(8).items_center().children(|ui| {
                if ui
                    .text_input(&mut self.address_draft)
                    .placeholder("本机 Tailscale IP")
                    .mono()
                    .small()
                    .w_fill()
                    .changed()
                {
                    self.endpoint_edited = true;
                }
                if ui
                    .text_input(&mut self.port_draft)
                    .placeholder("49541")
                    .mono()
                    .small()
                    .w(104)
                    .changed()
                {
                    self.endpoint_edited = true;
                }
            });

            if !view.listener.available_addresses.is_empty() {
                ui.flow().w_fill().gap(6).items_center().children(|ui| {
                    ui.text("本机可用地址：").text_sm().muted();
                    for addr in &view.listener.available_addresses {
                        let is_selected = self.address_draft.trim() == addr.as_str();
                        let btn = ui.button(addr.as_str()).small();
                        let clicked = if is_selected {
                            btn.primary().clicked()
                        } else {
                            btn.outline().clicked()
                        };
                        if clicked {
                            self.address_draft = addr.clone();
                            self.endpoint_edited = true;
                        }
                    }
                });
            }

            let parsed_port_opt = self.port_draft.trim().parse::<u16>().ok();
            let parsed_port = parsed_port_opt.unwrap_or(view.default_port);
            let port_invalid = if self.port_draft.trim().is_empty() {
                false
            } else {
                match parsed_port_opt {
                    Some(p) => p < 1024 || p == 47165,
                    None => true,
                }
            };
            if port_invalid {
                let danger = ui.theme().danger;
                ui.text("端口必须在 1024–65535 之间，且不能占用文件互传端口 47165。")
                    .text_sm()
                    .text_color(danger);
            }

            ui.row().w_fill().gap(8).children(|ui| {
                if ui
                    .button("开启监听 / 应用地址")
                    .primary()
                    .small()
                    .icon(IconName::Play)
                    .disabled(view.busy || port_invalid)
                    .clicked()
                {
                    *emitted = Some((
                        CMD_LISTENER_START.to_owned(),
                        json!({
                            "address": self.address_draft.trim(),
                            "port": parsed_port,
                        }),
                    ));
                    self.endpoint_edited = false;
                }
                if ui
                    .button("停止监听")
                    .outline()
                    .small()
                    .icon(IconName::Stop)
                    .disabled(view.busy || !view.listener.running)
                    .clicked()
                {
                    *emitted = Some((CMD_LISTENER_STOP.to_owned(), json!({})));
                }
            });
        });
    }

    fn render_overview_summary(&mut self, ui: &mut Ui<'_>, view: &SnapshotView) {
        let wide = ui.available_width() >= 540.0;
        let container_style = if wide {
            cpui::Style::row()
        } else {
            cpui::Style::column()
        };
        ui.container(container_style.w_fill().gap(8)).children(|ui| {
            ui.card().w_fill().p(10).gap(4).children(|ui| {
                ui.text("已授权设备").text_sm().muted();
                ui.heading(format_args!("{}", view.grants.len()));
                ui.text("每台设备独立凭据与命令白名单").text_sm().muted();
            });
            ui.card().w_fill().p(10).gap(4).children(|ui| {
                ui.text("待电脑确认").text_sm().muted();
                ui.heading(format_args!("{}", view.pending.len()));
                ui.text("敏感或提权操作须逐次确认").text_sm().muted();
            });
            ui.card().w_fill().p(10).gap(4).children(|ui| {
                ui.text("可用目录命令").text_sm().muted();
                ui.heading(format_args!("{}", view.catalog.len()));
                ui.text("新装命令不会自动授权").text_sm().muted();
            });
        });
    }

    fn render_pending_section(
        &mut self,
        ui: &mut Ui<'_>,
        view: &SnapshotView,
        emitted: &mut Option<(String, Value)>,
    ) {
        if view.pending.is_empty() {
            ui.card().p(16).children(|ui| {
                ui.empty("没有待确认的操作")
                    .icon(IconName::ShieldCheck)
                    .description("手机发起的敏感、提权或需要权限确认的操作会停在这里，不会自动执行。");
            });
            return;
        }

        for item in &view.pending {
            ui.key(item.invocation_id.as_str(), |ui| {
                ui.card().p(12).gap(6).children(|ui| {
                    ui.row().w_fill().gap(6).items_center().children(|ui| {
                        ui.icon(IconName::Smartphone).size(15);
                        let title = if item.command_title.is_empty() {
                            item.command_id.as_str()
                        } else {
                            item.command_title.as_str()
                        };
                        ui.text(format_args!("{} · {title}", item.device_name))
                            .font_semibold()
                            .w_fill();
                        if item.requires_elevation {
                            ui.badge("需管理员权限").warning().icon(IconName::Lock);
                        }
                        if item.claimed {
                            ui.badge("已受理执行中").primary();
                        } else {
                            ui.badge("等待确认").warning();
                        }
                    });

                    ui.row().w_fill().gap(12).children(|ui| {
                        ui.text(format_args!("命令：{}", item.command_id))
                            .text_sm()
                            .mono()
                            .muted();
                        ui.text(format_args!("调用：{}", item.invocation_id))
                            .text_sm()
                            .mono()
                            .muted();
                    });

                    if !item.args_summary.is_empty() {
                        ui.row()
                            .w_fill()
                            .px(8)
                            .py(4)
                            .bg_muted()
                            .rounded_sm()
                            .children(|ui| {
                                ui.text(format_args!("参数摘要：{}", item.args_summary))
                                    .text_sm()
                                    .mono()
                                    .selectable();
                            });
                    }
                    if !item.reason.is_empty() {
                        ui.text(item.reason.as_str()).text_sm().muted();
                    }

                    if item.claimed {
                        ui.text("已在本机受理并执行中；手机取消会作用在同一次调用上，结果以运行时返回为准。")
                            .text_sm()
                            .muted();
                    } else {
                        ui.row().gap(8).children(|ui| {
                            if ui
                                .button("在本机执行并确认")
                                .primary()
                                .small()
                                .icon(IconName::Check)
                                .disabled(view.busy)
                                .clicked()
                            {
                                *emitted = Some((
                                    CMD_CONFIRMATION_CLAIM.to_owned(),
                                    json!({ "invocationId": item.invocation_id }),
                                ));
                            }
                            if ui
                                .button("拒绝")
                                .danger()
                                .small()
                                .icon(IconName::Close)
                                .disabled(view.busy)
                                .clicked()
                            {
                                *emitted = Some((
                                    CMD_CONFIRMATION_RESOLVE.to_owned(),
                                    json!({
                                        "invocationId": item.invocation_id,
                                        "accepted": false,
                                        "errorMessage": "电脑端用户拒绝了此操作。",
                                    }),
                                ));
                            }
                        });
                    }
                });
            });
        }
    }

    fn render_revealed_code_card(&mut self, ui: &mut Ui<'_>) {
        if self.revealed_code.is_empty() {
            return;
        }
        ui.card().p(12).gap(8).children(|ui| {
            ui.row().w_fill().items_center().gap(6).children(|ui| {
                ui.icon(IconName::Key).size(15);
                ui.text("连接码（仅本机临时显示）").font_semibold();
                ui.spacer();
                ui.badge("含凭据请勿泄露").warning();
            });
            ui.text(format_args!(
                "授权目标：{}。撤销授权、停止监听或离开本页后该连接码失效。",
                self.revealed_context
            ))
            .text_sm()
            .muted();
            ui.row()
                .w_fill()
                .p(8)
                .bg_muted()
                .rounded_sm()
                .children(|ui| {
                    ui.text(self.revealed_code.as_str())
                        .text_sm()
                        .mono()
                        .selectable();
                });
            ui.row().gap(8).children(|ui| {
                if ui
                    .button("复制连接码")
                    .primary()
                    .small()
                    .icon(IconName::Copy)
                    .clicked()
                {
                    ui.copy_text(self.revealed_code.as_str());
                }
                if ui
                    .button("隐藏并清除")
                    .outline()
                    .small()
                    .icon(IconName::EyeOff)
                    .clicked()
                {
                    self.clear_revealed_code();
                }
            });
        });
    }

    fn render_grants_list_card(
        &mut self,
        ui: &mut Ui<'_>,
        view: &SnapshotView,
        emitted: &mut Option<(String, Value)>,
    ) {
        ui.card().p(12).gap(8).children(|ui| {
            ui.row().w_fill().items_center().gap(6).children(|ui| {
                ui.icon(IconName::Smartphone).size(15);
                ui.text("已授权设备").font_semibold();
            });
            if view.grants.is_empty() {
                ui.text("还没有设备授权。请先开启监听，再在下方创建设备授权。")
                    .text_sm()
                    .muted();
            } else {
                for grant in &view.grants {
                    ui.key(grant.grant_id.as_str(), |ui| {
                        ui.column()
                            .w_fill()
                            .p(10)
                            .gap(6)
                            .bordered()
                            .rounded_md()
                            .children(|ui| {
                                ui.row().w_fill().items_center().gap(6).children(|ui| {
                                    ui.text(grant.device_name.as_str()).font_semibold().w_fill();
                                    if grant.allow_elevated {
                                        ui.badge("允许提权").warning();
                                    } else {
                                        ui.badge("禁止提权");
                                    }
                                    if grant.active_invocations > 0 {
                                        ui.badge(format_args!("活动 {}", grant.active_invocations))
                                            .primary();
                                    }
                                });
                                ui.text(format_args!(
                                    "授权编号：{} · 允许命令 {} 个",
                                    grant.grant_id,
                                    grant.command_ids.len()
                                ))
                                .text_sm()
                                .muted();
                                ui.flow().gap(6).children(|ui| {
                                    if ui
                                        .button("显示连接码")
                                        .outline()
                                        .small()
                                        .icon(IconName::Key)
                                        .disabled(view.busy || !view.listener.running)
                                        .clicked()
                                    {
                                        *emitted = Some((
                                            CMD_GRANT_CODE.to_owned(),
                                            json!({ "grantId": grant.grant_id }),
                                        ));
                                    }
                                    if ui
                                        .button("编辑权限")
                                        .outline()
                                        .small()
                                        .icon(IconName::Edit)
                                        .disabled(view.busy)
                                        .clicked()
                                    {
                                        self.editing_grant_id = grant.grant_id.clone();
                                        self.device_name_draft = grant.device_name.clone();
                                        self.allow_elevated_draft = grant.allow_elevated;
                                        self.selected_commands =
                                            grant.command_ids.iter().cloned().collect();
                                        self.command_filter.clear();
                                    }
                                    if ui
                                        .button("撤销授权")
                                        .danger()
                                        .small()
                                        .icon(IconName::Trash)
                                        .disabled(view.busy)
                                        .clicked()
                                    {
                                        if self.revealed_grant_id == grant.grant_id {
                                            self.clear_revealed_code();
                                        }
                                        if self.editing_grant_id == grant.grant_id {
                                            self.editing_grant_id.clear();
                                        }
                                        *emitted = Some((
                                            CMD_GRANT_REVOKE.to_owned(),
                                            json!({ "grantId": grant.grant_id }),
                                        ));
                                    }
                                });
                            });
                    });
                }
            }
        });
    }

    fn render_grant_editor_card(
        &mut self,
        ui: &mut Ui<'_>,
        view: &SnapshotView,
        emitted: &mut Option<(String, Value)>,
    ) {
        let is_editing = !self.editing_grant_id.is_empty();
        ui.card().p(12).gap(8).children(|ui| {
            ui.row().w_fill().items_center().gap(6).children(|ui| {
                ui.icon(if is_editing {
                    IconName::Edit
                } else {
                    IconName::Plus
                })
                .size(15);
                ui.text(if is_editing {
                    "编辑设备授权"
                } else {
                    "新建设备授权"
                })
                .font_semibold();
                ui.spacer();
                if is_editing && ui.button("取消编辑").ghost().small().clicked() {
                    self.editing_grant_id.clear();
                    self.device_name_draft.clear();
                    self.allow_elevated_draft = false;
                    self.selected_commands.clear();
                }
            });

            ui.text_input(&mut self.device_name_draft)
                .placeholder("设备名称，例如：我的手机")
                .small()
                .w_fill();
            ui.checkbox(
                &mut self.allow_elevated_draft,
                "允许请求需要管理员权限的命令（仍需在电脑上逐次确认）",
            );
            ui.text_input(&mut self.command_filter)
                .placeholder("筛选命令编号、名称或模块")
                .icon(IconName::Search)
                .clearable()
                .small()
                .w_fill();

            let filter = self.command_filter.trim().to_ascii_lowercase();
            let filtered: Vec<&CatalogCommandView> = view
                .catalog
                .iter()
                .filter(|cmd| {
                    if filter.is_empty() {
                        return true;
                    }
                    cmd.command_id.to_ascii_lowercase().contains(&filter)
                        || cmd.title.to_ascii_lowercase().contains(&filter)
                        || cmd.module_id.to_ascii_lowercase().contains(&filter)
                })
                .collect();

            ui.scroll()
                .w_fill()
                .h(200)
                .bordered()
                .rounded_sm()
                .p(8)
                .children(|ui| {
                    ui.column().w_fill().gap(4).children(|ui| {
                        if filtered.is_empty() {
                            ui.text(if view.catalog.is_empty() {
                                "尚未获取到宿主命令目录。"
                            } else {
                                "没有匹配的命令。"
                            })
                            .text_sm()
                            .muted();
                        } else {
                            for cmd in filtered {
                                ui.key(cmd.command_id.as_str(), |ui| {
                                    ui.row().w_fill().gap(6).items_center().children(|ui| {
                                        let mut checked = !cmd.manage_only
                                            && self.selected_commands.contains(&cmd.command_id);
                                        let label = format!("{} · {}", cmd.title, cmd.module_id);
                                        if ui
                                            .checkbox(&mut checked, label)
                                            .disabled(cmd.manage_only)
                                            .changed()
                                        {
                                            if checked {
                                                self.selected_commands
                                                    .insert(cmd.command_id.clone());
                                            } else {
                                                self.selected_commands.remove(&cmd.command_id);
                                            }
                                        }
                                        ui.spacer();
                                        if cmd.manage_only {
                                            ui.badge("仅本机管理").danger();
                                        } else if cmd.requires_elevation {
                                            ui.badge("需提权").warning();
                                        }
                                    });
                                });
                            }
                        }
                    });
                });

            let name_ok = !self.device_name_draft.trim().is_empty();
            let can_submit = if is_editing {
                name_ok && !view.busy
            } else {
                name_ok && view.listener.running && !view.busy
            };
            if !is_editing && !view.listener.running {
                ui.text("提示：新建授权并生成连接码前，请先在「总览与监听」中开启监听。")
                    .text_sm()
                    .muted();
            }

            let btn_label = if is_editing {
                "保存授权修改"
            } else {
                "创建授权并生成连接码"
            };
            if ui
                .button(btn_label)
                .primary()
                .small()
                .disabled(!can_submit)
                .clicked()
            {
                let mut cmd_ids: Vec<String> = self.selected_commands.iter().cloned().collect();
                cmd_ids.sort();
                if is_editing {
                    *emitted = Some((
                        CMD_GRANT_UPDATE.to_owned(),
                        json!({
                            "grantId": self.editing_grant_id,
                            "deviceName": self.device_name_draft.trim(),
                            "allowElevated": self.allow_elevated_draft,
                            "commandIds": cmd_ids,
                        }),
                    ));
                    self.editing_grant_id.clear();
                } else {
                    *emitted = Some((
                        CMD_GRANT_CREATE.to_owned(),
                        json!({
                            "deviceName": self.device_name_draft.trim(),
                            "allowElevated": self.allow_elevated_draft,
                            "commandIds": cmd_ids,
                        }),
                    ));
                    self.device_name_draft.clear();
                    self.allow_elevated_draft = false;
                    self.selected_commands.clear();
                }
            }
        });
    }

    fn render_activity_section(&mut self, ui: &mut Ui<'_>, view: &SnapshotView) {
        ui.card().p(12).gap(6).children(|ui| {
            ui.row().w_fill().items_center().gap(6).children(|ui| {
                ui.icon(IconName::Clock).size(15);
                ui.text("最近远程调用").font_semibold();
            });
            if view.invocations.is_empty() {
                ui.text("暂无远程调用记录。").text_sm().muted();
            } else {
                for item in &view.invocations {
                    ui.key(item.invocation_id.as_str(), |ui| {
                        ui.row()
                            .w_fill()
                            .px(8)
                            .py(5)
                            .gap(8)
                            .items_center()
                            .bg_muted()
                            .rounded_sm()
                            .children(|ui| {
                                let tone = state_tone(&item.state);
                                ui.badge(item.state.as_str()).tone(tone);
                                ui.column().w_fill().gap(1).children(|ui| {
                                    ui.text(format_args!(
                                        "{} · {}",
                                        item.command_id, item.device_name
                                    ))
                                    .text_sm()
                                    .font_medium()
                                    .truncate();
                                    if !item.message.is_empty() {
                                        ui.text(item.message.as_str())
                                            .text_sm()
                                            .muted()
                                            .truncate();
                                    }
                                });
                                ui.text(item.invocation_id.as_str())
                                    .text_sm()
                                    .mono()
                                    .muted();
                            });
                    });
                }
            }
        });

        ui.card().p(12).gap(6).children(|ui| {
            ui.row().w_fill().items_center().gap(6).children(|ui| {
                ui.icon(IconName::History).size(15);
                ui.text("本地审计日志（已脱敏）").font_semibold();
            });
            if view.audit.is_empty() {
                ui.text("暂无审计记录。").text_sm().muted();
            } else {
                for (idx, entry) in view.audit.iter().enumerate() {
                    ui.key(idx, |ui| {
                        ui.row()
                            .w_fill()
                            .px(8)
                            .py(4)
                            .gap(8)
                            .items_center()
                            .bordered()
                            .rounded_sm()
                            .children(|ui| {
                                ui.badge(entry.kind.as_str());
                                ui.text(entry.state.as_str()).text_sm().mono().muted();
                                let detail = if entry.command_id.is_empty() {
                                    entry.message.clone()
                                } else {
                                    format!("{} · {}", entry.command_id, entry.message)
                                };
                                ui.text(detail).text_sm().truncate().w_fill();
                            });
                    });
                }
            }
        });
    }
}

fn state_tone(state: &str) -> Tone {
    match state {
        "succeeded" | "running" | "ok" | "created" => Tone::Success,
        "awaiting-confirmation" | "claimed" | "cancelling" | "permission-required" => Tone::Warning,
        "failed" | "rejected" | "unauthorized" => Tone::Danger,
        _ => Tone::Neutral,
    }
}

// ---- Snapshot projection -----------------------------------------------------------------------

struct ListenerView {
    running: bool,
    address: String,
    port: u16,
    endpoint: String,
    message: String,
    available_addresses: Vec<String>,
}

struct GrantView {
    grant_id: String,
    device_name: String,
    allow_elevated: bool,
    command_ids: Vec<String>,
    active_invocations: usize,
}

struct PendingView {
    invocation_id: String,
    device_name: String,
    command_id: String,
    command_title: String,
    reason: String,
    requires_elevation: bool,
    args_summary: String,
    claimed: bool,
}

struct CatalogCommandView {
    command_id: String,
    module_id: String,
    title: String,
    requires_elevation: bool,
    manage_only: bool,
}

struct InvocationView {
    invocation_id: String,
    device_name: String,
    command_id: String,
    state: String,
    message: String,
}

struct AuditView {
    kind: String,
    command_id: String,
    state: String,
    message: String,
}

struct SnapshotView {
    has_gateway_data: bool,
    command: String,
    busy: bool,
    host_error: String,
    host_reachable: bool,
    listener_error: String,
    catalog_error: String,
    default_port: u16,
    listener: ListenerView,
    grants: Vec<GrantView>,
    pending: Vec<PendingView>,
    catalog: Vec<CatalogCommandView>,
    invocations: Vec<InvocationView>,
    audit: Vec<AuditView>,
    code_payload: String,
    code_grant_id: String,
    code_device_name: String,
    code_endpoint: String,
    claimed_invocation_id: String,
    claimed_command_id: String,
    claimed_device_name: String,
    claimed_args_summary: String,
}

impl SnapshotView {
    fn parse(value: &Value) -> Self {
        let obj = value.as_object();
        let get_str = |k: &str| {
            obj.and_then(|m| m.get(k))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned()
        };
        let get_bool = |k: &str| {
            obj.and_then(|m| m.get(k))
                .and_then(Value::as_bool)
                .unwrap_or(false)
        };
        let get_u16 = |k: &str| {
            obj.and_then(|m| m.get(k))
                .and_then(Value::as_u64)
                .and_then(|n| u16::try_from(n).ok())
                .unwrap_or(0)
        };

        let listener_obj = obj.and_then(|m| m.get("listener")).and_then(Value::as_object);
        let listener = ListenerView {
            running: listener_obj
                .and_then(|m| m.get("running"))
                .and_then(Value::as_bool)
                .unwrap_or(false),
            address: listener_obj
                .and_then(|m| m.get("address"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            port: listener_obj
                .and_then(|m| m.get("port"))
                .and_then(Value::as_u64)
                .and_then(|n| u16::try_from(n).ok())
                .unwrap_or(0),
            endpoint: listener_obj
                .and_then(|m| m.get("endpoint"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            message: listener_obj
                .and_then(|m| m.get("message"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            available_addresses: listener_obj
                .and_then(|m| m.get("availableAddresses"))
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default(),
        };

        let grants = obj
            .and_then(|m| m.get("grants"))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_object)
                    .map(|g| GrantView {
                        grant_id: str_of(g, "grantId"),
                        device_name: str_of(g, "deviceName"),
                        allow_elevated: bool_of(g, "allowElevated"),
                        command_ids: g
                            .get("commandIds")
                            .and_then(Value::as_array)
                            .map(|ids| {
                                ids.iter()
                                    .filter_map(Value::as_str)
                                    .map(str::to_owned)
                                    .collect()
                            })
                            .unwrap_or_default(),
                        active_invocations: g
                            .get("activeInvocations")
                            .and_then(Value::as_u64)
                            .unwrap_or(0) as usize,
                    })
                    .collect()
            })
            .unwrap_or_default();

        let pending = obj
            .and_then(|m| m.get("pending"))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_object)
                    .map(|p| PendingView {
                        invocation_id: str_of(p, "invocationId"),
                        device_name: str_of(p, "deviceName"),
                        command_id: str_of(p, "commandId"),
                        command_title: str_of(p, "commandTitle"),
                        reason: str_of(p, "reason"),
                        requires_elevation: bool_of(p, "requiresElevation"),
                        args_summary: str_of(p, "argsSummary"),
                        claimed: bool_of(p, "claimed"),
                    })
                    .collect()
            })
            .unwrap_or_default();

        let catalog = obj
            .and_then(|m| m.get("catalog"))
            .and_then(Value::as_object)
            .and_then(|c| c.get("commands"))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_object)
                    .map(|c| CatalogCommandView {
                        command_id: str_of(c, "commandId"),
                        module_id: str_of(c, "moduleId"),
                        title: str_of(c, "title"),
                        requires_elevation: bool_of(c, "requiresElevation"),
                        manage_only: bool_of(c, "manageOnly"),
                    })
                    .collect()
            })
            .unwrap_or_default();

        let invocations = obj
            .and_then(|m| m.get("invocations"))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_object)
                    .take(20)
                    .map(|i| InvocationView {
                        invocation_id: str_of(i, "invocationId"),
                        device_name: str_of(i, "deviceName"),
                        command_id: str_of(i, "commandId"),
                        state: str_of(i, "state"),
                        message: str_of(i, "message"),
                    })
                    .collect()
            })
            .unwrap_or_default();

        let audit = obj
            .and_then(|m| m.get("audit"))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_object)
                    .take(20)
                    .map(|a| AuditView {
                        kind: str_of(a, "kind"),
                        command_id: str_of(a, "commandId"),
                        state: str_of(a, "state"),
                        message: str_of(a, "message"),
                    })
                    .collect()
            })
            .unwrap_or_default();

        Self {
            has_gateway_data: listener_obj.is_some(),
            command: get_str("_command"),
            busy: get_bool("_busy"),
            host_error: get_str("_error"),
            host_reachable: get_bool("hostReachable"),
            listener_error: get_str("listenerError"),
            catalog_error: get_str("catalogError"),
            default_port: {
                let p = get_u16("defaultPort");
                if p == 0 { 49541 } else { p }
            },
            listener,
            grants,
            pending,
            catalog,
            invocations,
            audit,
            code_payload: get_str("code"),
            code_grant_id: get_str("grantId"),
            code_device_name: get_str("deviceName"),
            code_endpoint: get_str("endpoint"),
            claimed_invocation_id: get_str("invocationId"),
            claimed_command_id: get_str("commandId"),
            claimed_device_name: get_str("deviceName"),
            claimed_args_summary: get_str("argsSummary"),
        }
    }
}

fn str_of(map: &serde_json::Map<String, Value>, key: &str) -> String {
    map.get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned()
}

fn bool_of(map: &serde_json::Map<String, Value>, key: &str) -> bool {
    map.get(key).and_then(Value::as_bool).unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_view_handles_empty_object_without_mock_state() {
        let empty = json!({});
        let view = SnapshotView::parse(&empty);
        assert!(!view.has_gateway_data);
        assert!(!view.listener.running);
        assert!(view.grants.is_empty());
        assert!(view.pending.is_empty());
        assert!(view.catalog.is_empty());
        assert!(view.invocations.is_empty());
        assert!(view.audit.is_empty());
        assert_eq!(view.default_port, 49541);
    }

    #[test]
    fn revealed_code_is_deduped_and_cleared_when_grant_disappears() {
        let mut page = Page::default();
        let code_snapshot = json!({
            "_command": CMD_GRANT_CREATE,
            "grantId": "g-01",
            "deviceName": "测试手机",
            "endpoint": "http://100.64.0.2:49541",
            "code": "mpt://control/fake-test-code-not-a-real-secret"
        });
        let view1 = SnapshotView::parse(&code_snapshot);
        page.sync_from_snapshot(&view1);
        assert_eq!(page.revealed_grant_id, "g-01");
        assert!(!page.revealed_code.is_empty());

        // User hides the code; re-receiving the same stale snapshot must not re-reveal it.
        page.clear_revealed_code();
        page.sync_from_snapshot(&view1);
        assert!(page.revealed_code.is_empty());

        // Re-reveal via grant.code, then simulate inspect without g-01.
        let show_again = json!({
            "_command": CMD_GRANT_CODE,
            "grantId": "g-01",
            "deviceName": "测试手机",
            "endpoint": "http://100.64.0.2:49541",
            "code": "mpt://control/fake-test-code-not-a-real-secret"
        });
        page.sync_from_snapshot(&SnapshotView::parse(&show_again));
        assert!(!page.revealed_code.is_empty());

        let inspect_gone = json!({
            "_command": CMD_INSPECT,
            "listener": { "running": true, "address": "100.64.0.2", "port": 49541 },
            "grants": []
        });
        page.sync_from_snapshot(&SnapshotView::parse(&inspect_gone));
        assert!(page.revealed_code.is_empty());
        assert!(page.revealed_grant_id.is_empty());
    }
}
