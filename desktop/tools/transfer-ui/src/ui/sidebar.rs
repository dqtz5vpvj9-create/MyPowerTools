//! Conversation and contacts sidebar mirroring `AssistantView.Navigation.cs`.

use cpui::{IconName, Ui};
use serde_json::json;

use crate::commands;
use crate::model::format_short_time;

use super::{DirectoryTab, Page, SheetKind};

pub(super) fn show(page: &mut Page, ui: &mut Ui<'_>, full_width: bool) {
    let t = ui.theme();
    let busy = page.state.meta.busy;

    // Header: section label + add device + refresh (no global app navigation/title).
    ui.column().w_fill().p(10).gap(8).children(|ui| {
        ui.row().w_fill().items_center().gap(6).children(|ui| {
            let title = match page.directory_tab {
                DirectoryTab::Chats => "会话",
                DirectoryTab::Contacts => "通讯录",
            };
            ui.text(title).font_semibold().text_size(15);
            if busy {
                ui.spinner();
            }
            ui.spacer();
            if ui
                .button("刷新")
                .icon(IconName::Refresh)
                .ghost()
                .small()
                .icon_only()
                .tooltip("刷新会话与状态")
                .clicked()
            {
                page.emit(commands::ASSISTANT_INSPECT, json!({}));
            }
            if ui
                .button("添加设备")
                .icon(IconName::Plus)
                .outline()
                .small()
                .icon_only()
                .tooltip("添加设备或导入连接码")
                .clicked()
            {
                page.open_sheet(ui, SheetKind::Pair);
            }
        });

        let placeholder = match page.directory_tab {
            DirectoryTab::Chats => "搜索会话",
            DirectoryTab::Contacts => "搜索设备",
        };
        ui.text_input(&mut page.forms.search_query)
            .placeholder(placeholder)
            .icon(IconName::Search)
            .clearable()
            .small()
            .w_fill();
    });

    ui.separator();

    // Scrollable conversation / contacts list.
    let query = page.forms.search_query.trim().to_ascii_lowercase();
    let active_key = page.active_conversation_key.clone();
    let active_draft = page.forms.composer_text.clone();
    let mut pick_conversation: Option<(String, Option<String>, String)> = None;
    let mut pick_contact: Option<String> = None;
    let mut open_pair = false;

    ui.scroll().fill().px(6).py(6).gap(4).children(|ui| {
        match page.directory_tab {
            DirectoryTab::Chats => {
                let entries = page.state.conversation_entries(&active_key, &active_draft);
                let filtered: Vec<_> = entries
                    .into_iter()
                    .filter(|e| {
                        query.is_empty()
                            || e.name.to_ascii_lowercase().contains(&query)
                            || e.preview.to_ascii_lowercase().contains(&query)
                    })
                    .collect();

                if filtered.is_empty() {
                    ui.empty("没有匹配的会话")
                        .icon(IconName::Search)
                        .description("换个关键词试试，或添加设备开始私聊。");
                }

                for entry in filtered {
                    let selected = entry.key == active_key && (!full_width || page.narrow_chat_open);
                    let row_bg = if selected {
                        t.accent.alpha(0.12)
                    } else {
                        t.surface.alpha(0.0)
                    };
                    let icon = if entry.is_archive {
                        IconName::History
                    } else if entry.device_id.is_none() {
                        IconName::Users
                    } else {
                        IconName::Monitor
                    };
                    let icon_color = if selected {
                        t.accent
                    } else if entry.is_archive {
                        t.muted_foreground
                    } else {
                        t.foreground
                    };
                    let time_label = format_short_time(&entry.updated_at);
                    let unread = entry.unread;
                    let key_id = entry.key.clone();
                    let name = entry.name.clone();
                    let preview = entry.preview.clone();
                    let device_id = entry.device_id.clone();

                    ui.key(("conv", key_id.clone()), |ui| {
                        let (_, resp) = ui
                            .row()
                            .w_fill()
                            .px(8)
                            .py(8)
                            .gap(8)
                            .bg(row_bg)
                            .rounded_md()
                            .items_center()
                            .hover(|s| s.bg(if selected { t.accent.alpha(0.16) } else { t.muted }))
                            .children_with_response(|ui| {
                                ui.row()
                                    .size(34, 34)
                                    .rounded_md()
                                    .bg(if selected { t.accent.alpha(0.18) } else { t.muted })
                                    .center()
                                    .children(|ui| {
                                        ui.icon(icon).size(16).text_color(icon_color);
                                    });
                                ui.column().w_fill().gap(2).children(|ui| {
                                    ui.row().w_fill().items_center().gap(6).children(|ui| {
                                        ui.text(&name)
                                            .font_semibold()
                                            .text_sm()
                                            .truncate()
                                            .w_fill();
                                        if !time_label.is_empty() {
                                            ui.text(time_label).text_size(11).muted();
                                        }
                                    });
                                    ui.row().w_fill().items_center().gap(6).children(|ui| {
                                        ui.text(&preview).text_size(12).muted().truncate().w_fill();
                                        if unread > 0 {
                                            let badge_txt = if unread > 99 {
                                                "99+".to_owned()
                                            } else {
                                                unread.to_string()
                                            };
                                            ui.badge(badge_txt).primary();
                                        }
                                    });
                                });
                            });
                        if resp.clicked() {
                            pick_conversation = Some((key_id, device_id, name));
                        }
                    });
                }
            }
            DirectoryTab::Contacts => {
                let peers = page.state.remembered_devices();
                let filtered: Vec<_> = peers
                    .into_iter()
                    .filter(|p| {
                        query.is_empty()
                            || p.name.to_ascii_lowercase().contains(&query)
                            || p.device_id.to_ascii_lowercase().contains(&query)
                    })
                    .collect();

                if filtered.is_empty() {
                    ui.empty(if query.is_empty() {
                        "还没有添加设备"
                    } else {
                        "没有匹配的设备"
                    })
                    .icon(IconName::Smartphone)
                    .description(if query.is_empty() {
                        "添加一次，以后可从通讯录发起私聊或直传。"
                    } else {
                        "换个关键词试试，或直接添加新设备。"
                    })
                    .children(|ui| {
                        if ui.button("添加设备").outline().small().clicked() {
                            open_pair = true;
                        }
                    });
                } else {
                    for peer in filtered {
                        let icon = if peer.platform == "android" {
                            IconName::Smartphone
                        } else {
                            IconName::Monitor
                        };
                        let status = if peer.available {
                            "在线 · 文件互传"
                        } else {
                            "已添加 · 文件互传"
                        };
                        let id = peer.device_id.clone();
                        let name = peer.name.clone();
                        ui.key(("peer", id.clone()), |ui| {
                            let (_, resp) = ui
                                .row()
                                .w_fill()
                                .px(8)
                                .py(8)
                                .gap(8)
                                .rounded_md()
                                .items_center()
                                .hover(|s| s.bg(t.muted))
                                .children_with_response(|ui| {
                                    ui.row()
                                        .size(34, 34)
                                        .rounded_md()
                                        .bg(t.success.alpha(0.14))
                                        .center()
                                        .children(|ui| {
                                            ui.icon(icon).size(16).text_color(t.success);
                                        });
                                    ui.column().w_fill().gap(2).children(|ui| {
                                        ui.text(&name).font_semibold().text_sm().truncate();
                                        ui.text(status).text_size(11).muted().truncate();
                                    });
                                    ui.icon(IconName::ChevronRight)
                                        .size(14)
                                        .text_color(t.muted_foreground);
                                });
                            if resp.clicked() {
                                pick_contact = Some(id);
                            }
                        });
                    }
                }
            }
        }
    });

    if let Some((key, dev_id, name)) = pick_conversation {
        page.select_conversation(key, dev_id, Some(name));
    }
    if let Some(id) = pick_contact {
        page.forms.contact_device_id = id;
        page.open_sheet(ui, SheetKind::DeviceCard);
    }
    if open_pair {
        page.open_sheet(ui, SheetKind::Pair);
    }

    ui.separator();

    // Bottom compact tab/tool bar.
    ui.column().w_fill().p(8).gap(6).children(|ui| {
        if ui
            .segmented(&mut page.directory_tab)
            .small()
            .w_fill()
            .children(|group| {
                group.item(DirectoryTab::Chats, "会话");
                group.item(DirectoryTab::Contacts, "通讯录");
            })
        {
            page.forms.search_query.clear();
        }
        ui.row().w_fill().gap(4).justify_between().children(|ui| {
            if ui
                .button("直下")
                .icon(IconName::Link)
                .ghost()
                .small()
                .tooltip("浏览器直下链接")
                .clicked()
            {
                page.open_sheet(ui, SheetKind::WebDrop);
                page.emit(commands::DROP_LIST, json!({}));
            }
            if ui
                .button("网盘")
                .icon(IconName::Cloud)
                .ghost()
                .small()
                .tooltip("我的网盘账号")
                .clicked()
            {
                page.open_sheet(ui, SheetKind::CloudAccounts);
                page.emit(commands::CLOUD_ACCOUNTS_INSPECT, json!({}));
            }
            if ui
                .button("设置")
                .icon(IconName::Settings)
                .ghost()
                .small()
                .tooltip("连接与接收设置")
                .clicked()
            {
                page.open_sheet(ui, SheetKind::Setup);
            }
        });
    });
}
