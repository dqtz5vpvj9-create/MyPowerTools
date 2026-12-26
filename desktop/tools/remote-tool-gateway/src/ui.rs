//! Native Chinese CPUI `=0.4.3` page for Remote Tool Gateway.
//!
//! Renders no global navigation or page title, contains no hardcoded mock state, performs no
//! network operations on paint, and emits at most one `(command, args)` action per frame.

use std::collections::HashSet;

use cpui::{Color, IconName, Rect, Tone, Ui};
use serde_json::{Value, json};

use crate::qr;

const CMD_INSPECT: &str = "remote-tool-gateway.inspect";
const CMD_LISTENER_START: &str = "remote-tool-gateway.listener.start";
const CMD_LISTENER_STOP: &str = "remote-tool-gateway.listener.stop";
const CMD_GRANT_CREATE: &str = "remote-tool-gateway.grant.create";
const CMD_GRANT_UPDATE: &str = "remote-tool-gateway.grant.update";
const CMD_GRANT_REVOKE: &str = "remote-tool-gateway.grant.revoke";
const CMD_GRANT_CODE: &str = "remote-tool-gateway.grant.code";
const CMD_CONFIRMATION_CLAIM: &str = "remote-tool-gateway.confirmation.claim";
const CMD_CONFIRMATION_RESOLVE: &str = "remote-tool-gateway.confirmation.resolve";

const CATALOG_RECOVERY_TITLE: &str = "工具列表暂未更新";
const CATALOG_REFRESH_LABEL: &str = "重新获取列表";
const OPERATION_REFRESH_LABEL: &str = "刷新操作列表";
const PAIRING_CARD_TITLE: &str = "连接你的手机";
const PAIRING_NAV_LABEL: &str = "前往设备配对";
const PAIRING_READY_NAV_LABEL: &str = "立即配对设备";
const START_LISTENER_NOW_LABEL: &str = "开启本机监听";
const OPEN_LISTENER_NAV_LABEL: &str = "前往开启监听";
const PENDING_HIGH_IMPACT_BADGE: &str = "需本机重点确认";
const GRANT_HIGH_IMPACT_BADGE: &str = "允许高影响操作";
const GRANT_STANDARD_BADGE: &str = "仅常规操作";
const CATALOG_HIGH_IMPACT_BADGE: &str = "需重点确认";
const GRANT_ALLOW_HIGH_IMPACT_LABEL: &str =
    "允许该设备请求影响较大的操作（仍需你在电脑上逐次确认）";
const EMPTY_CATALOG_HINT: &str = "暂时还没有可勾选的操作，请点击下方按钮重新获取。";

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
            emitted = Some(inspect_with_catalog_command());
        }

        let compact = ui.theme().compact();
        ui.with_theme(compact, |ui| {
            ui.column().fill().p(12).gap(10).children(|ui| {
                self.render_status_bar(ui, &view, &mut emitted);

                if !view.host_error.is_empty() {
                    let msg = plain_user_message(
                        &view.host_error,
                        "暂时没能完成这次操作，请点击刷新后重试。",
                    );
                    ui.alert(msg).danger().title("操作失败");
                }
                if !view.listener_error.is_empty() {
                    let msg = plain_user_message(
                        &view.listener_error,
                        "当前没能开启连接监听，请检查网络地址和端口后重试。",
                    );
                    ui.alert(msg).warning().title("监听提示");
                }
                if !view.catalog_error.is_empty()
                    || (view.has_gateway_data && view.catalog.is_empty())
                {
                    self.render_catalog_recovery_banner(ui, &view, &mut emitted);
                }
                if !self.last_claimed_notice.is_empty() {
                    if ui
                        .alert(self.last_claimed_notice.as_str())
                        .primary()
                        .title("已同意执行")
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
                    (Tab::Activity, "操作记录".to_owned()),
                ];
                ui.tabs(&mut self.tab, &tabs).line();

                ui.scroll().fill().children(|ui| {
                    ui.column().w_fill().gap(10).pb(8).children(|ui| match self.tab {
                        Tab::Overview => {
                            if view.grants.is_empty() {
                                self.render_first_use_pairing_card(ui, &view, &mut emitted);
                            }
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
                "已同意执行 {}（{} · {}），正在本机运行并返回结果。",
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
                    "未开启，需要时可手动开启连接".to_owned()
                } else {
                    "正在准备本机状态…".to_owned()
                };
                ui.text(status_text).text_sm().truncate().w_fill();

                if view.has_gateway_data {
                    let host_badge = if view.host_reachable {
                        ("本机就绪", Tone::Success)
                    } else {
                        ("暂未就绪", Tone::Neutral)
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
                    *emitted = Some(inspect_with_catalog_command());
                }
            });
    }

    fn port_draft_state(&self, view: &SnapshotView) -> (u16, bool) {
        let trimmed = self.port_draft.trim();
        if trimmed.is_empty() {
            return (view.default_port, false);
        }
        match trimmed.parse::<u16>() {
            Ok(port) => (port, port < 1024 || port == 47165),
            Err(_) => (view.default_port, true),
        }
    }

    fn render_catalog_recovery_banner(
        &mut self,
        ui: &mut Ui<'_>,
        view: &SnapshotView,
        emitted: &mut Option<(String, Value)>,
    ) {
        let warning = ui.theme().warning;
        let message = if !view.catalog_error.is_empty() {
            plain_catalog_error(&view.catalog_error)
        } else {
            "暂时还没有可授权的操作列表，已有设备授权不受影响。请点击「重新获取列表」重试。"
                .to_owned()
        };
        ui.row()
            .w_fill()
            .px(10)
            .py(8)
            .gap(8)
            .items_center()
            .bg_muted()
            .bordered()
            .rounded_md()
            .children(|ui| {
                ui.icon(IconName::Warning).size(16).text_color(warning);
                ui.column().w_fill().gap(2).children(|ui| {
                    ui.text(CATALOG_RECOVERY_TITLE).text_sm().font_semibold();
                    ui.text(message).text_sm().muted().w_fill();
                });
                if ui
                    .button(CATALOG_REFRESH_LABEL)
                    .outline()
                    .small()
                    .icon(IconName::Refresh)
                    .disabled(view.busy)
                    .clicked()
                {
                    *emitted = Some(inspect_with_catalog_command());
                }
            });
    }

    fn render_first_use_pairing_card(
        &mut self,
        ui: &mut Ui<'_>,
        view: &SnapshotView,
        emitted: &mut Option<(String, Value)>,
    ) {
        let (parsed_port, port_invalid) = self.port_draft_state(view);
        let can_start_now =
            !view.listener.running && !self.address_draft.trim().is_empty() && !port_invalid;
        ui.card().gap(8).p(12).children(|ui| {
            ui.row().w_fill().items_center().gap(8).children(|ui| {
                ui.icon(IconName::Smartphone).size(16);
                ui.text(PAIRING_CARD_TITLE).font_semibold();
                ui.spacer();
                if view.listener.running {
                    ui.badge("已开启监听").success();
                } else {
                    ui.badge("首次使用");
                }
            });
            let guidance = if view.listener.running {
                "本机监听已开启。前往设备配对填写手机名称并勾选允许的操作，即可生成连接码。敏感操作仍需你在电脑上亲自确认。"
            } else {
                "先开启本机监听，再前往设备配对生成连接码。每台手机单独配对，重要操作需你在电脑上亲自确认。"
            };
            ui.text(guidance).text_sm().muted();
            ui.flow().w_fill().gap(8).items_center().children(|ui| {
                let nav_label = if view.listener.running {
                    PAIRING_READY_NAV_LABEL
                } else {
                    PAIRING_NAV_LABEL
                };
                if ui
                    .button(nav_label)
                    .primary()
                    .small()
                    .icon(IconName::Key)
                    .clicked()
                {
                    self.tab = Tab::Grants;
                }
                if can_start_now
                    && ui
                        .button(START_LISTENER_NOW_LABEL)
                        .outline()
                        .small()
                        .icon(IconName::Play)
                        .disabled(view.busy)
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
                if !view.has_gateway_data
                    && view.catalog.is_empty()
                    && ui
                        .button(OPERATION_REFRESH_LABEL)
                        .outline()
                        .small()
                        .icon(IconName::Refresh)
                        .disabled(view.busy)
                        .clicked()
                {
                    *emitted = Some(inspect_with_catalog_command());
                }
            });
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
                ui.text("手机连接监听设置").font_semibold();
                ui.spacer();
                if view.listener.running {
                    ui.badge("内网安全连接").success();
                } else {
                    ui.badge("未开启");
                }
            });
            ui.text("仅使用本机 Tailscale 专属内网地址连接，不对外网开放。")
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

            let (parsed_port, port_invalid) = self.port_draft_state(view);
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
                ui.text("每台设备单独配对并可自定义权限").text_sm().muted();
            });
            ui.card().w_fill().p(10).gap(4).children(|ui| {
                ui.text("待电脑确认").text_sm().muted();
                ui.heading(format_args!("{}", view.pending.len()));
                ui.text("敏感或高影响操作须逐次确认").text_sm().muted();
            });
            ui.card().w_fill().p(10).gap(4).children(|ui| {
                ui.text("可授权操作").text_sm().muted();
                ui.heading(format_args!("{}", view.catalog.len()));
                ui.text("可自由勾选允许手机使用的功能").text_sm().muted();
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
                    .description("手机发起的敏感或涉及系统设置的操作会停在这里，只有你亲自确认后才会执行。");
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
                            ui.badge(PENDING_HIGH_IMPACT_BADGE)
                                .warning()
                                .icon(IconName::Lock);
                        }
                        if item.claimed {
                            ui.badge("执行中").primary();
                        } else {
                            ui.badge("等待确认").warning();
                        }
                    });

                    ui.row().w_fill().gap(12).children(|ui| {
                        ui.text(format_args!("操作：{}", item.command_id))
                            .text_sm()
                            .mono()
                            .muted();
                        ui.text(format_args!("编号：{}", item.invocation_id))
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
                    let explanation = plain_pending_reason(&item.reason, item.requires_elevation);
                    ui.text(explanation).text_sm().muted();

                    if item.claimed {
                        ui.text("正在本机执行，完成后结果会自动返回到手机。")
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
                ui.text("配对连接码").font_semibold();
                ui.spacer();
                ui.badge("请勿泄露给他人").warning();
            });
            ui.text(format_args!(
                "配对设备：{}。用手机扫码或复制连接码即可连接；撤销授权后立即失效。",
                self.revealed_context
            ))
            .text_sm()
            .muted();
            draw_qr_code(ui, self.revealed_code.as_str(), 210.0);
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
                ui.flow().w_fill().gap(8).items_center().children(|ui| {
                    ui.text("还没有设备授权。请先开启本机监听，再在下方创建设备授权。")
                        .text_sm()
                        .muted();
                    if !view.listener.running
                        && ui
                            .button(OPEN_LISTENER_NAV_LABEL)
                            .outline()
                            .small()
                            .clicked()
                    {
                        self.tab = Tab::Overview;
                    }
                });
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
                                        ui.badge(GRANT_HIGH_IMPACT_BADGE).warning();
                                    } else {
                                        ui.badge(GRANT_STANDARD_BADGE);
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
            ui.checkbox(&mut self.allow_elevated_draft, GRANT_ALLOW_HIGH_IMPACT_LABEL);
            ui.text_input(&mut self.command_filter)
                .placeholder("筛选操作名称、编号或模块")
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
                            if view.catalog.is_empty() {
                                ui.column().gap(6).children(|ui| {
                                    ui.text(EMPTY_CATALOG_HINT).text_sm().muted();
                                    if ui
                                        .button(OPERATION_REFRESH_LABEL)
                                        .outline()
                                        .small()
                                        .icon(IconName::Refresh)
                                        .disabled(view.busy)
                                        .clicked()
                                    {
                                        *emitted = Some(inspect_with_catalog_command());
                                    }
                                });
                            } else {
                                ui.text("没有匹配的操作。").text_sm().muted();
                            }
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
                                            ui.badge(CATALOG_HIGH_IMPACT_BADGE).warning();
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
                ui.flow().w_fill().gap(8).items_center().children(|ui| {
                    ui.text("提示：新建配对并生成连接码前，请先开启本机监听。")
                        .text_sm()
                        .muted();
                    if ui
                        .button(OPEN_LISTENER_NAV_LABEL)
                        .outline()
                        .small()
                        .clicked()
                    {
                        self.tab = Tab::Overview;
                    }
                });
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
                ui.text("最近远程操作").font_semibold();
            });
            if view.invocations.is_empty() {
                ui.text("暂无远程操作记录。").text_sm().muted();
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
                                ui.badge(state_label(&item.state)).tone(tone);
                                ui.column().w_fill().gap(1).children(|ui| {
                                    ui.text(format_args!(
                                        "{} · {}",
                                        item.command_id, item.device_name
                                    ))
                                    .text_sm()
                                    .font_medium()
                                    .truncate();
                                    if !item.message.is_empty() {
                                        let msg = plain_user_message(
                                            &item.message,
                                            "这次操作暂未完成，请刷新后重试。",
                                        );
                                        ui.text(msg).text_sm().muted().truncate();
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
                ui.text("安全操作记录").font_semibold();
            });
            if view.audit.is_empty() {
                ui.text("暂无操作记录。").text_sm().muted();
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
                                ui.badge(audit_kind_label(entry.kind.as_str()));
                                ui.text(state_label(&entry.state)).text_sm().mono().muted();
                                let clean_message =
                                    plain_user_message(&entry.message, "状态已更新。");
                                let detail = if entry.command_id.is_empty() {
                                    clean_message
                                } else {
                                    format!("{} · {}", entry.command_id, clean_message)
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

fn state_label(state: &str) -> &str {
    match state {
        "succeeded" => "已完成",
        "running" => "执行中",
        "ok" => "正常",
        "created" => "已创建",
        "updated" => "已更新",
        "revoked" => "已撤销",
        "stopped" => "已停止",
        "starting" => "启动中",
        "accepted" => "已接收",
        "awaiting-confirmation" => "等待确认",
        "claimed" => "执行中",
        "cancelling" => "取消中",
        "cancelled" => "已取消",
        "permission-required" => "待本机确认",
        "elevation-not-allowed" => "未获授权",
        "failed" => "未完成",
        "rejected" => "已拒绝",
        "unauthorized" => "未授权",
        other => other,
    }
}

fn audit_kind_label(kind: &str) -> &str {
    match kind {
        "listener-started" => "开启监听",
        "listener-stopped" => "停止监听",
        "grant-created" => "新增设备",
        "grant-updated" => "修改权限",
        "grant-revoked" => "撤销设备",
        "invocation-started" => "发起操作",
        "invocation-succeeded" => "操作完成",
        "invocation-failed" => "操作失败",
        "invocation-rejected" => "操作被拒",
        "invocation-cancelled" => "操作取消",
        "confirmation-claimed" => "确认执行",
        "confirmation-rejected" => "拒绝执行",
        other => other,
    }
}

fn inspect_with_catalog_command() -> (String, Value) {
    (CMD_INSPECT.to_owned(), json!({ "includeCatalog": true }))
}

fn contains_any_jargon(text: &str, needles: &[&str]) -> bool {
    let lower = text.to_ascii_lowercase();
    needles.iter().any(|needle| lower.contains(needle))
}

fn plain_catalog_error(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if contains_any_jargon(trimmed, &["超时", "timeout"]) {
        return "获取可授权操作列表超时，已有设备授权不受影响。请点击「重新获取列表」重试。"
            .to_owned();
    }
    if contains_any_jargon(
        trimmed,
        &[
            "工具目录",
            "目录不可用",
            "运行时",
            "宿主",
            "未安装",
            "缺少",
            "缺失",
            "组件",
            "uac",
            "broker",
            "管理员",
            "提权",
            "elevat",
            "不可用",
        ],
    ) {
        return "暂时没能更新可授权操作列表，已有设备授权不受影响。请点击「重新获取列表」重试。"
            .to_owned();
    }
    trimmed.to_owned()
}

fn plain_user_message(raw: &str, fallback: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if contains_any_jargon(trimmed, &["缺少访问凭据"]) {
        return "这份设备配对信息已失效，请撤销后重新创建配对。".to_owned();
    }
    if contains_any_jargon(trimmed, &["未允许提权", "不允许提权", "授权未允许"]) {
        return "这台设备尚未获准发起此类高影响操作，请在「设备授权」中检查权限设置。".to_owned();
    }
    if contains_any_jargon(trimmed, &["broker", "uac", "管理员", "提权", "elevat"]) {
        return "这项操作影响较大，需要你在电脑上亲自确认后才能继续。".to_owned();
    }
    if contains_any_jargon(
        trimmed,
        &[
            "工具目录",
            "目录不可用",
            "运行时",
            "宿主",
            "未安装",
            "缺少",
            "缺失",
            "组件",
            "不可用",
        ],
    ) {
        return fallback.to_owned();
    }
    trimmed.to_owned()
}

fn plain_pending_reason(raw: &str, requires_elevation: bool) -> String {
    let trimmed = raw.trim();
    if !trimmed.is_empty() {
        return plain_user_message(trimmed, "这项操作需要你在电脑上确认来源设备和参数后再继续。");
    }
    if requires_elevation {
        "这项操作会影响电脑上的重要设置，请确认来源设备和参数无误后再继续。".to_owned()
    } else {
        "这项操作需要你在电脑上亲自确认后才会继续。".to_owned()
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

fn draw_qr_code(ui: &mut Ui<'_>, code: &str, max_px: f32) {
    let Some(matrix) = qr::encode_bytes(code.as_bytes()) else {
        ui.alert("连接码较长，暂不生成二维码，请直接复制文本。")
            .warning();
        return;
    };
    let quiet = 3usize;
    let total = matrix.size + quiet * 2;
    let side = max_px.clamp(160.0, 240.0);
    let cell = (side / total as f32).floor().max(2.0);
    let canvas_px = cell * total as f32;
    let white = Color::hex(0xffffff);
    let black = Color::hex(0x000000);

    ui.row()
        .p(8)
        .bg(white)
        .bordered()
        .rounded_lg()
        .center()
        .children(|ui| {
            ui.canvas(canvas_px, canvas_px).paint(|p| {
                let (w, h) = p.size();
                p.rect(Rect::new(0.0, 0.0, w, h), white);
                for y in 0..matrix.size {
                    for x in 0..matrix.size {
                        if matrix.get(x, y) {
                            let rx = (x + quiet) as f32 * cell;
                            let ry = (y + quiet) as f32 * cell;
                            p.rect(Rect::new(rx, ry, cell, cell), black);
                        }
                    }
                }
            });
        });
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

    struct TestHost {
        page: Page,
        snapshot: Value,
        emitted: Vec<(String, Value)>,
    }

    impl TestHost {
        fn new(snapshot: Value) -> Self {
            Self {
                page: Page::default(),
                snapshot,
                emitted: Vec::new(),
            }
        }
    }

    impl cpui::App for TestHost {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            if let Some(cmd) = self.page.show(ui, &self.snapshot) {
                self.emitted.push(cmd);
            }
        }
    }

    fn collect_accessibility_text(ctx: &cpui::Context) -> String {
        let tree = ctx.accessibility();
        let mut parts = Vec::new();
        for (_, node) in &tree.nodes {
            if let Some(label) = node.label() {
                parts.push(label.to_owned());
            }
            if let Some(value) = node.value() {
                parts.push(value.to_owned());
            }
            if let Some(desc) = node.description() {
                parts.push(desc.to_owned());
            }
        }
        parts.join("\n")
    }

    fn assert_no_jargon(text: &str, context: &str) {
        const FORBIDDEN: &[&str] = &[
            "需管理员权限",
            "管理员权限",
            "管理员",
            "工具目录不可用",
            "工具目录",
            "UAC",
            "Broker",
            "宿主",
            "运行时",
            "未安装",
            "缺失",
            "缺少",
            "提权",
            "不可用",
        ];
        for needle in FORBIDDEN {
            assert!(
                !text.contains(needle),
                "{context} exposed forbidden jargon {needle:?}:\n{text}"
            );
        }
    }

    fn click_button(
        ctx: &mut cpui::Context,
        target: &mut cpui::Offscreen,
        host: &mut TestHost,
        label: &str,
    ) {
        let tree = ctx.accessibility();
        let (node_id, _) = tree
            .nodes
            .iter()
            .find(|(_, node)| {
                node.role() == cpui::accesskit::Role::Button && node.label() == Some(label)
            })
            .unwrap_or_else(|| panic!("button not found: {label}"));
        let request = cpui::accesskit::ActionRequest {
            action: cpui::accesskit::Action::Click,
            target_tree: cpui::accesskit::TreeId::ROOT,
            target_node: *node_id,
            data: None,
        };
        assert!(ctx.accessibility_action(request), "click rejected: {label}");
        ctx.frame(target, host);
        ctx.frame(target, host);
    }

    #[test]
    fn gateway_first_use_has_pairing_and_recovery() {
        // Direct wording checks for host errors and catalog timeout recovery.
        assert_eq!(
            plain_user_message("该授权缺少访问凭据，请撤销后重新创建。", "fallback"),
            "这份设备配对信息已失效，请撤销后重新创建配对。"
        );
        let timeout_msg = plain_catalog_error("工具目录读取超时。");
        assert!(timeout_msg.contains("重新获取列表"));
        assert_no_jargon(&timeout_msg, "catalog timeout");

        // Empty initial mount: emits read-only inspect only, never auto-starts listening.
        let mut empty_target = cpui::Offscreen::new(960.0, 800.0, 1.0).expect("offscreen target");
        let mut empty_ctx = cpui::Context::new(cpui::Theme::light());
        let mut empty_host = TestHost::new(json!({}));
        empty_ctx.frame(&mut empty_target, &mut empty_host);
        assert_eq!(
            empty_host.emitted,
            vec![(CMD_INSPECT.to_owned(), json!({ "includeCatalog": true }))]
        );
        let empty_text = collect_accessibility_text(&empty_ctx);
        assert!(empty_text.contains(PAIRING_CARD_TITLE));
        assert!(empty_text.contains(PAIRING_NAV_LABEL));
        assert!(empty_text.contains(OPERATION_REFRESH_LABEL));
        assert_no_jargon(&empty_text, "empty initial mount");

        // First use with missing catalog and raw backend jargon.
        let first_use_snapshot = json!({
            "_command": CMD_INSPECT,
            "_busy": false,
            "hostReachable": false,
            "listener": {
                "enabled": false,
                "running": false,
                "address": "",
                "port": 0,
                "endpoint": "",
                "message": "监听未开启；默认不绑定任何网络地址。",
                "availableAddresses": ["100.64.0.10"]
            },
            "grants": [],
            "pending": [],
            "catalogError": "无法读取本机运行时的工具目录：Broker/UAC 不可用"
        });
        let mut target = cpui::Offscreen::new(960.0, 800.0, 1.0).expect("offscreen target");
        let mut ctx = cpui::Context::new(cpui::Theme::light());
        let mut host = TestHost::new(first_use_snapshot);
        ctx.frame(&mut target, &mut host);
        assert!(
            host.emitted.is_empty(),
            "first use must not auto-start network or emit commands"
        );
        let overview_text = collect_accessibility_text(&ctx);
        assert!(overview_text.contains(PAIRING_CARD_TITLE));
        assert!(overview_text.contains(PAIRING_NAV_LABEL));
        assert!(overview_text.contains(START_LISTENER_NOW_LABEL));
        assert!(overview_text.contains(CATALOG_RECOVERY_TITLE));
        assert!(overview_text.contains(CATALOG_REFRESH_LABEL));
        assert_no_jargon(&overview_text, "first use overview");

        // Recovery refresh button re-requests inspect with includeCatalog=true.
        click_button(&mut ctx, &mut target, &mut host, CATALOG_REFRESH_LABEL);
        assert_eq!(
            host.emitted,
            vec![(CMD_INSPECT.to_owned(), json!({ "includeCatalog": true }))]
        );

        // First-use pairing CTA navigates directly to the Grants tab.
        host.emitted.clear();
        click_button(&mut ctx, &mut target, &mut host, PAIRING_NAV_LABEL);
        assert_eq!(host.page.tab, Tab::Grants);
        assert!(host.emitted.is_empty());
        let grants_text = collect_accessibility_text(&ctx);
        assert!(grants_text.contains(EMPTY_CATALOG_HINT));
        assert!(grants_text.contains(OPERATION_REFRESH_LABEL));
        assert!(grants_text.contains(OPEN_LISTENER_NAV_LABEL));
        assert!(grants_text.contains(GRANT_ALLOW_HIGH_IMPACT_LABEL));
        assert_no_jargon(&grants_text, "first use grants");

        // Grant editor recovery refresh also triggers inspect with includeCatalog=true.
        click_button(&mut ctx, &mut target, &mut host, OPERATION_REFRESH_LABEL);
        assert_eq!(
            host.emitted,
            vec![(CMD_INSPECT.to_owned(), json!({ "includeCatalog": true }))]
        );

        // Navigation back to listener settings works without dead ends.
        host.emitted.clear();
        click_button(&mut ctx, &mut target, &mut host, OPEN_LISTENER_NAV_LABEL);
        assert_eq!(host.page.tab, Tab::Overview);
        assert!(host.emitted.is_empty());

        // Pending confirmation, grant badges, and activity rewrite raw admin/UAC jargon.
        let pending_snapshot = json!({
            "_command": CMD_INSPECT,
            "_busy": false,
            "hostReachable": true,
            "listener": {
                "enabled": true,
                "running": true,
                "address": "100.64.0.10",
                "port": 49541,
                "endpoint": "http://100.64.0.10:49541",
                "message": "正在等待已授权的手机。",
                "availableAddresses": ["100.64.0.10"]
            },
            "grants": [{
                "grantId": "g-1",
                "deviceName": "我的手机",
                "allowElevated": true,
                "commandIds": ["demo.apply"],
                "activeInvocations": 1
            }],
            "pending": [{
                "invocationId": "inv-1",
                "deviceName": "我的手机",
                "commandId": "demo.apply",
                "commandTitle": "调整系统设置",
                "reason": "此操作需要管理员权限，必须在电脑上确认。",
                "requiresElevation": true,
                "argsSummary": "target=demo",
                "claimed": false
            }],
            "catalog": {
                "commands": [{
                    "commandId": "demo.apply",
                    "moduleId": "demo",
                    "title": "调整系统设置",
                    "requiresElevation": true,
                    "manageOnly": false
                }]
            },
            "invocations": [{
                "invocationId": "inv-0",
                "deviceName": "我的手机",
                "commandId": "demo.old",
                "state": "permission-required",
                "message": "电脑端仍需要进一步授权（Broker/UAC）；请在电脑上完成授权后从手机重新发起。"
            }],
            "audit": [{
                "kind": "invocation-rejected",
                "commandId": "demo.old",
                "state": "elevation-not-allowed",
                "message": "该命令需要管理员权限，而这台设备的授权未允许提权。"
            }]
        });
        let mut active_host = TestHost::new(pending_snapshot);
        active_host.page.tab = Tab::Pending;
        ctx.frame(&mut target, &mut active_host);
        let pending_text = collect_accessibility_text(&ctx);
        assert!(pending_text.contains(PENDING_HIGH_IMPACT_BADGE));
        assert!(pending_text.contains("在本机执行并确认"));
        assert!(pending_text.contains("拒绝"));
        assert!(pending_text.contains("这项操作影响较大"));
        assert_no_jargon(&pending_text, "pending confirmation tab");

        active_host.page.tab = Tab::Grants;
        ctx.frame(&mut target, &mut active_host);
        let active_grants_text = collect_accessibility_text(&ctx);
        assert!(active_grants_text.contains(GRANT_HIGH_IMPACT_BADGE));
        assert!(active_grants_text.contains(CATALOG_HIGH_IMPACT_BADGE));
        assert_no_jargon(&active_grants_text, "active grants tab");

        active_host.page.tab = Tab::Activity;
        ctx.frame(&mut target, &mut active_host);
        let activity_text = collect_accessibility_text(&ctx);
        assert!(activity_text.contains("待本机确认"));
        assert!(activity_text.contains("未获授权"));
        assert!(activity_text.contains("这台设备尚未获准发起此类高影响操作"));
        assert_no_jargon(&activity_text, "activity tab");
    }
}
