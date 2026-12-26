//! Modal sheets for setup, pairing, linking, public room, contacts, device picker,
//! receive settings, diagnostics, storage cleanup, WebDrop, cloud accounts, and details.

use cpui::{FileDialog, IconName, Ui};
use serde_json::json;

use crate::commands;
use crate::model::{
    AssistantDiscoveryState, clean_device_label, format_date_time, format_size, format_storage_size,
};
use crate::preview::{self, CodeKind};

use super::{
    FILE_DIALOG_DROP_FILE, Page, SHEET_ID, SheetKind, cloud, copy_code_button, draw_notice_bar,
    draw_qr_code, sheet_side, spacer_line_label,
};

pub(super) fn show(page: &mut Page, ui: &mut Ui<'_>) {
    if page.sheet == SheetKind::None {
        return;
    }

    let title = match page.sheet {
        SheetKind::None => "",
        SheetKind::Setup => "连接与接收",
        SheetKind::Pair => "添加设备",
        SheetKind::Link => "连接我的设备",
        SheetKind::PublicRoom => "公屏与授权",
        SheetKind::DeviceCard => "设备名片",
        SheetKind::ConversationDetails => "共享会话成员",
        SheetKind::DevicePicker => {
            if page.forms.forward_item.is_some() {
                "选择转发目标"
            } else {
                "发给谁"
            }
        }
        SheetKind::ForwardConfirm => "确认转发",
        SheetKind::Receive => "接收文件",
        SheetKind::Diagnostics => "连接检查",
        SheetKind::Storage => "空间管理",
        SheetKind::WebDrop => "浏览器直下链接",
        SheetKind::CloudAccounts => "我的网盘",
        SheetKind::ItemDetail => "消息详情",
        SheetKind::OpenedText => page.forms.opened_text_title.as_str(),
    }
    .to_owned();

    let side = sheet_side(ui);
    let sheet_size = if page.sheet == SheetKind::WebDrop || page.sheet == SheetKind::CloudAccounts {
        440.0
    } else {
        400.0
    };

    ui.sheet(SHEET_ID)
        .title(title)
        .side(side)
        .size(sheet_size)
        .children(|ui| {
            if !page.sheet_feedback.is_empty() {
                let msg = page.sheet_feedback.clone();
                let warn = page.sheet_feedback_warning;
                let mut dismissed = false;
                draw_notice_bar(ui, &msg, warn, &mut dismissed);
                if dismissed {
                    page.clear_sheet_feedback();
                }
            }

            ui.scroll().fill().gap(10).children(|ui| match page.sheet {
                SheetKind::None => {}
                SheetKind::Setup => draw_setup(page, ui),
                SheetKind::Pair => draw_pair(page, ui),
                SheetKind::Link => draw_link(page, ui),
                SheetKind::PublicRoom => draw_public_room(page, ui),
                SheetKind::DeviceCard => draw_device_card(page, ui),
                SheetKind::ConversationDetails => draw_conversation_details(page, ui),
                SheetKind::DevicePicker => draw_device_picker(page, ui),
                SheetKind::ForwardConfirm => draw_forward_confirm(page, ui),
                SheetKind::Receive => draw_receive(page, ui),
                SheetKind::Diagnostics => draw_diagnostics(page, ui),
                SheetKind::Storage => draw_storage(page, ui),
                SheetKind::WebDrop => draw_webdrop(page, ui),
                SheetKind::CloudAccounts => cloud::show(page, ui),
                SheetKind::ItemDetail => draw_item_detail(page, ui),
                SheetKind::OpenedText => {
                    ui.text(&page.forms.opened_text_body).selectable();
                }
            });

            ui.row().w_fill().justify_end().gap(8).children(|ui| {
                if ui.button("关闭").outline().small().clicked() {
                    page.close_sheet(ui);
                }
            });
        });

    if ui.dialog_dismissed(SHEET_ID) {
        page.sheet = SheetKind::None;
        page.clear_sheet_feedback();
        page.forms.forward_item = None;
        page.forms.confirm_remove_peer = false;
    }
}

fn draw_setup(page: &mut Page, ui: &mut Ui<'_>) {
    let rows = [
        (IconName::Globe, "公屏与授权", "加入文件传输助手、查看授权状态", SetupNav::PublicRoom),
        (IconName::HardDrive, "空间管理", "清理已接收的文件副本，保留聊天记录", SetupNav::Storage),
        (IconName::Cloud, "我的网盘", "连接夸克/百度网盘与设置中转策略", SetupNav::Cloud),
        (IconName::Link, "连接我的设备", "用连接码把另一台设备加入私人共享会话", SetupNav::Link),
        (IconName::Download, "接收文件", "开关自动接收、修改保存目录", SetupNav::Receive),
        (IconName::Send, "设备私聊", "查看附近/已配对设备", SetupNav::DevicePicker),
        (IconName::Link, "浏览器直下链接", "生成限时下载链接，对方用浏览器即可下载", SetupNav::WebDrop),
        (IconName::ShieldCheck, "连接检查", "检查中转服务、接收和设备连接状态", SetupNav::Diagnostics),
    ];

    let muted = ui.theme().muted;
    let mut chosen = None;
    ui.card().gap(4).p(8).children(|ui| {
        for (icon, title, desc, nav) in rows {
            let (_, resp) = ui
                .row()
                .w_fill()
                .px(8)
                .py(8)
                .gap(10)
                .rounded_md()
                .items_center()
                .hover(|s| s.bg(muted))
                .children_with_response(|ui| {
                    ui.icon(icon).size(18);
                    ui.column().w_fill().gap(1).children(|ui| {
                        ui.text(title).font_semibold().text_sm();
                        ui.text(desc).text_size(11).muted();
                    });
                    ui.icon(IconName::ChevronRight).size(14);
                });
            if resp.clicked() {
                chosen = Some(nav);
            }
        }
    });

    if ui
        .button("经典批量传输 / OpenList（高级）")
        .icon(IconName::Settings)
        .outline()
        .w_fill()
        .clicked()
    {
        page.close_sheet(ui);
        page.advanced_mode = true;
        page.emit(commands::INSPECT, json!({}));
    }

    if let Some(nav) = chosen {
        match nav {
            SetupNav::PublicRoom => page.open_sheet(ui, SheetKind::PublicRoom),
            SetupNav::Storage => {
                page.open_sheet(ui, SheetKind::Storage);
                page.emit(commands::ASSISTANT_STORAGE_INSPECT, json!({}));
            }
            SetupNav::Cloud => {
                page.open_sheet(ui, SheetKind::CloudAccounts);
                page.emit(commands::CLOUD_ACCOUNTS_INSPECT, json!({}));
            }
            SetupNav::Link => {
                if page.state.assistant.identity.is_public_mode() {
                    page.open_sheet(ui, SheetKind::PublicRoom);
                } else {
                    page.open_sheet(ui, SheetKind::Link);
                }
            }
            SetupNav::Receive => {
                page.open_sheet(ui, SheetKind::Receive);
                if !page.state.legacy.loaded {
                    page.emit(commands::INSPECT, json!({}));
                }
            }
            SetupNav::DevicePicker => {
                page.open_sheet(ui, SheetKind::DevicePicker);
                page.emit(commands::ASSISTANT_DEVICES, json!({}));
            }
            SetupNav::WebDrop => {
                page.open_sheet(ui, SheetKind::WebDrop);
                page.emit(commands::DROP_LIST, json!({}));
            }
            SetupNav::Diagnostics => page.open_sheet(ui, SheetKind::Diagnostics),
        }
    }
}

enum SetupNav {
    PublicRoom,
    Storage,
    Cloud,
    Link,
    Receive,
    DevicePicker,
    WebDrop,
    Diagnostics,
}

fn draw_pair(page: &mut Page, ui: &mut Ui<'_>) {
    let t = ui.theme();
    ui.text("仅允许文件互传，不共享自己的会话或电脑控制权限。")
        .text_sm()
        .muted();

    let local_preview = preview::describe(&page.forms.pair_code_input);
    ui.card().children(|ui| {
        ui.text("对方设备的连接码").font_semibold().text_sm();
        ui.text_input(&mut page.forms.pair_code_input)
            .placeholder("粘贴 mpt://pair/... 或 mpt://assistant/...")
            .mono()
            .w_fill();
        if let Some(prev) = &local_preview {
            let color = if prev.valid { t.success } else { t.danger };
            ui.text(&prev.message).text_size(12).text_color(color);
        }
        if let Some(backend) = page.state.legacy.last_pair_preview.as_deref() {
            ui.text(backend).text_size(12).muted();
        }
        let code_trimmed = page.forms.pair_code_input.trim().to_owned();
        let can_preview = !code_trimmed.is_empty();
        let can_import = local_preview.as_ref().is_some_and(|p| p.valid)
            && matches!(
                preview::detect_code_kind(&code_trimmed),
                Some(CodeKind::Pair | CodeKind::AssistantLink)
            );

        ui.row().gap(8).children(|ui| {
            if ui.button("粘贴").icon(IconName::Clipboard).outline().small().clicked()
                && let Some(clip) = ui.clipboard_text()
            {
                page.forms.pair_code_input = clip.trim().to_owned();
            }
            if ui
                .button("查看设备信息")
                .outline()
                .small()
                .disabled(!can_preview)
                .clicked()
            {
                if preview::detect_code_kind(&code_trimmed) == Some(CodeKind::AssistantLink) {
                    page.emit(commands::ASSISTANT_LINK_PREVIEW, json!({ "code": code_trimmed }));
                } else {
                    page.emit(commands::PAIR_PREVIEW, json!({ "code": code_trimmed }));
                }
            }
            if ui
                .button("确认添加")
                .primary()
                .small()
                .disabled(!can_import)
                .clicked()
            {
                if preview::detect_code_kind(&code_trimmed) == Some(CodeKind::AssistantLink) {
                    page.emit(commands::ASSISTANT_LINK_IMPORT, json!({ "code": code_trimmed }));
                } else {
                    page.emit(commands::PAIR_IMPORT, json!({ "code": code_trimmed }));
                }
            }
        });
    });

    ui.separator();

    ui.text("我的文件互传码").font_semibold().text_sm();
    if let Some(code) = page.state.legacy.last_pair_code.clone() {
        draw_qr_code(ui, &code, 210.0);
        ui.row().gap(8).children(|ui| {
            if copy_code_button(ui, "复制连接码", &code) {
                page.set_sheet_feedback("文件互传码已复制。", false);
            }
            if ui.button("重新生成").outline().small().clicked() {
                page.emit(commands::PAIRING, json!({}));
            }
            if ui.button("清空").ghost().small().clicked() {
                page.state.legacy.last_pair_code = None;
                page.state.legacy.last_pair_preview = None;
                page.forms.pair_code_input.clear();
            }
        });
    } else if ui
        .button("显示我的文件互传码")
        .icon(IconName::Key)
        .outline()
        .w_fill()
        .clicked()
    {
        page.emit(commands::PAIRING, json!({}));
    }
}

fn draw_link(page: &mut Page, ui: &mut Ui<'_>) {
    let t = ui.theme();
    ui.text("加入后可查看此共享会话的历史和后续文字、文件。请只邀请你信任的设备。")
        .text_sm()
        .muted();

    let status = if page.state.assistant.identity.linked {
        format!(
            "已连接：{}",
            clean_device_label(page.state.assistant.identity.display_name())
        )
    } else {
        "尚未关联其他设备，生成连接码后在另一台设备导入。".to_owned()
    };
    ui.text(status).text_sm();

    if let Some(code) = page.state.legacy.last_link_code.clone() {
        draw_qr_code(ui, &code, 210.0);
        ui.row().gap(8).children(|ui| {
            if copy_code_button(ui, "复制连接码", &code) {
                page.set_sheet_feedback("共享会话连接码已复制。", false);
            }
            if ui.button("刷新连接码").icon(IconName::Refresh).outline().small().clicked() {
                page.emit(commands::ASSISTANT_LINK_EXPORT, json!({}));
            }
            if ui.button("清空").ghost().small().clicked() {
                page.state.legacy.last_link_code = None;
                page.state.legacy.last_link_preview = None;
                page.forms.link_code_input.clear();
            }
        });
    } else if ui
        .button("生成本机共享连接码")
        .icon(IconName::Link)
        .primary()
        .w_fill()
        .clicked()
    {
        page.emit(commands::ASSISTANT_LINK_EXPORT, json!({}));
    }

    ui.separator();

    let local_preview = preview::describe(&page.forms.link_code_input);
    ui.text("加入对方的共享会话").font_semibold().text_sm();
    ui.text_input(&mut page.forms.link_code_input)
        .placeholder("粘贴对方 mpt://assistant/... 连接码")
        .mono()
        .w_fill();
    if let Some(prev) = &local_preview {
        ui.text(&prev.message)
            .text_size(12)
            .text_color(if prev.valid { t.success } else { t.danger });
    }
    if let Some(backend) = page.state.legacy.last_link_preview.as_deref() {
        ui.text(backend).text_size(12).muted();
    }
    let trimmed = page.forms.link_code_input.trim().to_owned();
    let valid = local_preview.as_ref().is_some_and(|p| p.valid)
        && matches!(
            preview::detect_code_kind(&trimmed),
            Some(CodeKind::AssistantLink | CodeKind::Pair)
        );
    ui.row().gap(8).children(|ui| {
        if ui.button("查看内容").outline().small().disabled(trimmed.is_empty()).clicked() {
            page.emit(commands::ASSISTANT_LINK_PREVIEW, json!({ "code": trimmed }));
        }
        if ui.button("加入这台设备").primary().small().disabled(!valid).clicked() {
            if preview::detect_code_kind(&trimmed) == Some(CodeKind::Pair) {
                page.emit(commands::PAIR_IMPORT, json!({ "code": trimmed }));
            } else {
                page.emit(commands::ASSISTANT_LINK_IMPORT, json!({ "code": trimmed }));
            }
        }
    });
}

fn draw_public_room(page: &mut Page, ui: &mut Ui<'_>) {
    let pub_state = page.state.assistant.identity.public_state().to_owned();
    let auth_err = page.state.assistant.identity.authorization_error.clone();
    let has_private = page.state.assistant.identity.has_private_conversation;
    let authorized = pub_state == "public" && auth_err.is_empty();

    ui.card().children(|ui| {
        ui.row().w_fill().justify_between().items_center().children(|ui| {
            ui.text("文件传输助手（公屏）").font_semibold();
            if authorized {
                ui.badge("已授权").success();
            } else if pub_state == "public-left" {
                ui.badge("已退出").warning();
            } else {
                ui.badge("未加入");
            }
        });
        spacer_line_label(
            ui,
            "授权状态",
            if pub_state == "public" {
                "已取得服务器授权"
            } else if pub_state == "public-left" {
                "已退出公屏"
            } else {
                "尚未加入公屏"
            },
        );
        ui.text("同一服务的所有已授权用户可见。授权在本机完成，无需另一台设备或连接码。")
            .text_size(11)
            .muted();
    });

    if !auth_err.is_empty() {
        ui.alert(auth_err).warning();
    }

    if !authorized {
        if ui.button("申请加入公屏").primary().w_fill().clicked() {
            page.emit(commands::ASSISTANT_PUBLIC_JOIN, json!({}));
        }
        if has_private && ui.button("返回原私人共享会话").outline().w_fill().clicked() {
            page.emit(commands::ASSISTANT_PUBLIC_PRIVATE, json!({}));
        }
    } else {
        if has_private && ui.button("返回原私人共享会话").outline().w_fill().clicked() {
            page.emit(commands::ASSISTANT_PUBLIC_PRIVATE, json!({}));
        }
        if ui.button("退出公屏").danger().w_fill().clicked() {
            page.emit(commands::ASSISTANT_PUBLIC_LEAVE, json!({}));
        }
    }
}

fn draw_device_card(page: &mut Page, ui: &mut Ui<'_>) {
    let target_id = page.forms.contact_device_id.clone();
    let Some(peer) = page
        .state
        .remembered_devices()
        .into_iter()
        .find(|p| p.device_id == target_id)
    else {
        ui.alert("未找到该设备，请刷新或重新导入连接码。").warning();
        return;
    };

    ui.card().children(|ui| {
        ui.row().w_fill().items_center().gap(10).children(|ui| {
            ui.icon(if peer.platform == "android" {
                IconName::Smartphone
            } else {
                IconName::Monitor
            })
            .size(22);
            ui.column().w_fill().gap(2).children(|ui| {
                ui.text(&peer.name).font_semibold();
                ui.text(peer.platform_text()).text_size(11).muted();
            });
            if peer.available {
                ui.badge("在线").success();
            } else if peer.paired {
                ui.badge("已添加");
            } else {
                ui.badge("未添加").warning();
            }
        });
        spacer_line_label(ui, "状态", peer.state_text());
        spacer_line_label(
            ui,
            "权限",
            if peer.requires_pairing || !peer.can_private_message {
                "需先添加设备"
            } else {
                "允许文字和文件互传"
            },
        );
        ui.text(format!("设备标识 · {}", peer.device_id))
            .text_size(11)
            .mono()
            .muted()
            .selectable();
        if !peer.message.is_empty() {
            ui.text(&peer.message).text_size(12).muted();
        }
    });

    if ui.button("发消息").icon(IconName::Send).primary().w_fill().clicked() {
        let key = format!("{}{}", commands::DEVICE_KEY_PREFIX, peer.device_id);
        page.select_conversation(key, Some(peer.device_id.clone()), Some(peer.name.clone()));
        page.close_sheet(ui);
    }
    if ui.button("检查设备连接").icon(IconName::Sync).outline().w_fill().clicked() {
        page.emit(commands::PEER_CHECK, json!({ "deviceId": peer.device_id }));
    }
    if ui.button("邀请加入文件传输助手").icon(IconName::Link).outline().w_fill().clicked() {
        page.open_sheet(ui, SheetKind::Link);
    }

    if !page.forms.confirm_remove_peer {
        if ui.button("移除此设备").icon(IconName::Trash).danger().w_fill().clicked() {
            page.forms.confirm_remove_peer = true;
        }
    } else {
        ui.alert("移除后需要重新配对才能互传，已有聊天记录会保留。")
            .warning();
        ui.row().gap(8).children(|ui| {
            if ui.button("确认移除").danger().small().clicked() {
                page.emit(commands::PEERS_REMOVE, json!({ "deviceId": peer.device_id }));
                page.close_sheet(ui);
            }
            if ui.button("取消").outline().small().clicked() {
                page.forms.confirm_remove_peer = false;
            }
        });
    }
}

fn draw_conversation_details(page: &mut Page, ui: &mut Ui<'_>) {
    ui.card().gap(8).children(|ui| {
        ui.row().w_fill().justify_between().items_center().children(|ui| {
            ui.column().gap(2).children(|ui| {
                ui.text(clean_device_label(page.state.assistant.identity.display_name()))
                    .font_semibold();
                ui.text("当前设备").text_size(11).muted();
            });
            ui.badge("本机").primary();
        });
        for member in &page.state.assistant.members {
            if member.device_id == page.state.assistant.identity.id {
                continue;
            }
            ui.separator();
            ui.row().w_fill().justify_between().items_center().children(|ui| {
                ui.column().gap(2).children(|ui| {
                    ui.text(&member.name).font_medium().text_sm();
                    ui.text("已加入共享会话").text_size(11).muted();
                });
                ui.text(member.platform_text()).text_size(11).muted();
            });
        }
    });

    ui.text("只有明确加入的设备可见此会话。普通配对不会自动加入。")
        .text_sm()
        .muted();

    if ui.button("邀请设备加入").icon(IconName::Link).primary().w_fill().clicked() {
        page.open_sheet(ui, SheetKind::Link);
    }
}

fn draw_device_picker(page: &mut Page, ui: &mut Ui<'_>) {
    let is_forward = page.forms.forward_item.is_some();
    if ui.button("重新查找附近设备").icon(IconName::Refresh).outline().small().clicked() {
        page.emit(commands::ASSISTANT_DEVICES, json!({}));
    }
    if !page.state.assistant.discovery_message.is_empty() {
        ui.text(&page.state.assistant.discovery_message).text_sm().muted();
    }

    let shared_key = page.state.assistant.shared_conversation_key().to_owned();
    let entries = page
        .state
        .conversation_entries(&page.active_conversation_key, &page.forms.composer_text);
    let mut picked: Option<(String, Option<String>, String)> = None;

    for entry in entries.into_iter().filter(|e| !e.is_archive) {
        let key_id = entry.key.clone();
        let name = entry.name.clone();
        let dev_id = entry.device_id.clone();
        let preview = entry.preview.clone();
        let (_, resp) = ui
            .row()
            .w_fill()
            .px(10)
            .py(8)
            .gap(10)
            .bg_muted()
            .rounded_md()
            .items_center()
            .children_with_response(|ui| {
                ui.icon(if key_id == shared_key {
                    IconName::Users
                } else {
                    IconName::Monitor
                })
                .size(16);
                ui.column().w_fill().gap(1).children(|ui| {
                    ui.text(&name).font_semibold().text_sm();
                    ui.text(&preview).text_size(11).muted().truncate();
                });
            });
        if resp.clicked() {
            picked = Some((key_id, dev_id, name));
        }
    }

    if let Some((key, dev_id, name)) = picked {
        if is_forward {
            page.select_conversation(key, dev_id, Some(name));
            page.open_sheet(ui, SheetKind::ForwardConfirm);
        } else {
            page.select_conversation(key, dev_id, Some(name));
            page.close_sheet(ui);
        }
    }
}

fn draw_forward_confirm(page: &mut Page, ui: &mut Ui<'_>) {
    let Some(item) = page.forms.forward_item.clone() else {
        page.close_sheet(ui);
        return;
    };
    ui.text(format!("转发给：{}", page.active_target_name))
        .font_semibold();
    ui.card().children(|ui| {
        ui.text(item.display_name()).text_sm();
        if item.is_file() {
            ui.text(item.size_text()).text_size(11).muted();
        }
    });
    ui.text("转发不会携带当前输入框中的草稿内容。")
        .text_size(11)
        .muted();

    if ui.button("确认转发").icon(IconName::Send).primary().w_fill().clicked() {
        if item.is_text() {
            let args = commands::assistant_send_args(
                item.text.as_deref(),
                &[],
                page.active_target_device_id.as_deref(),
                Some(&page.active_conversation_key),
            );
            page.emit(commands::ASSISTANT_SEND, args);
        } else if let Some(path) = item.local_path.as_deref().filter(|p| !p.is_empty()) {
            let args = commands::assistant_send_args(
                None,
                &[path.to_owned()],
                page.active_target_device_id.as_deref(),
                Some(&page.active_conversation_key),
            );
            page.emit(commands::ASSISTANT_SEND, args);
        } else {
            page.emit(commands::ASSISTANT_OPEN, json!({ "itemId": item.id }));
            page.set_sheet_feedback("文件尚未下载到本地，已请求下载，完成后可再次转发。", true);
            return;
        }
        page.forms.forward_item = None;
        page.close_sheet(ui);
    }
}

fn draw_receive(page: &mut Page, ui: &mut Ui<'_>) {
    let receiving = page.is_receiving();
    let tailnet_listener = page.is_tailnet_listener_running();
    ui.text("开启后会自动接收消息和 15 MB 以内的文件；更大的文件点击后再下载。")
        .text_sm()
        .muted();
    ui.card().children(|ui| {
        spacer_line_label(ui, "接收状态", if receiving { "已开启" } else { "已暂停" });
        spacer_line_label(
            ui,
            "局域网直连",
            if tailnet_listener {
                "运行中"
            } else if receiving {
                "等待网络直连（中转仍可接收）"
            } else {
                "未启动"
            },
        );
        if !page.state.assistant.receiving_note.is_empty() {
            ui.text(&page.state.assistant.receiving_note).text_size(11).muted();
        }
    });

    if ui
        .button(if receiving { "停止接收" } else { "允许接收" })
        .icon(if receiving { IconName::Pause } else { IconName::Play })
        .primary()
        .w_fill()
        .disabled(page.state.meta.busy)
        .clicked()
    {
        page.emit(
            if receiving {
                commands::RECEIVE_STOP
            } else {
                commands::RECEIVE_START
            },
            json!({}),
        );
    }

    ui.card().gap(8).children(|ui| {
        ui.text("保存位置与接收限制").font_semibold().text_sm();
        super::draw_receive_settings_fields(page, ui, true);
    });

    if ui
        .button("显示我的文件互传码")
        .icon(IconName::Key)
        .outline()
        .w_fill()
        .clicked()
    {
        page.open_sheet(ui, SheetKind::Pair);
        page.emit(commands::PAIRING, json!({}));
    }
}

fn draw_diagnostics(page: &mut Page, ui: &mut Ui<'_>) {
    let identity = &page.state.assistant.identity;
    let mode_text = match identity.public_state() {
        "public" => "公屏（已授权）",
        "public-left" => "公屏（已退出）",
        s if s.starts_with("public") => "公屏（等待授权）",
        _ if identity.linked => "私人共享会话（已关联）",
        _ => "仅本机保存",
    };
    let discovery_text = if !page.state.assistant.discovery_message.is_empty() {
        page.state.assistant.discovery_message.as_str()
    } else {
        match page.state.assistant.discovery {
            AssistantDiscoveryState::Searching => "正在查找附近设备…",
            AssistantDiscoveryState::Completed => "附近设备查找完成",
            AssistantDiscoveryState::Partial => "已找到部分附近设备",
            AssistantDiscoveryState::Unsupported => "当前设备不支持自动查找附近设备",
            AssistantDiscoveryState::Failed => "查找附近设备未完成",
            AssistantDiscoveryState::Idle => "尚未查找附近设备",
        }
    };

    ui.card().children(|ui| {
        spacer_line_label(ui, "本机设备", &clean_device_label(identity.display_name()));
        spacer_line_label(ui, "当前模式", mode_text);
        spacer_line_label(ui, "中转状态", &page.state.assistant.relay_text());
        spacer_line_label(
            ui,
            "自动接收",
            if page.state.assistant.receiving { "已开启" } else { "已暂停" },
        );
        spacer_line_label(ui, "附近设备", discovery_text);
        if !page.state.meta.route.is_empty() {
            spacer_line_label(ui, "当前页面", &page.state.meta.route);
        }
    });

    if !page.state.assistant.relay_message.is_empty() {
        ui.alert(format!("中转详情：{}", page.state.assistant.relay_message))
            .warning();
    }
    if !identity.authorization_error.is_empty() {
        ui.alert(format!("授权异常：{}", identity.authorization_error))
            .warning();
    }
    ui.row().gap(8).children(|ui| {
        if ui.button("立即检查连接").icon(IconName::Sync).primary().small().clicked() {
            page.emit(commands::ASSISTANT_SYNC, json!({}));
        }
        if ui.button("查找设备").icon(IconName::Search).outline().small().clicked() {
            page.emit(commands::ASSISTANT_DEVICES, json!({}));
        }
    });
}

fn draw_storage(page: &mut Page, ui: &mut Ui<'_>) {
    let t = ui.theme();
    let total_bytes: i64 = page.state.storage.files.iter().map(|f| f.bytes).sum();
    ui.card().children(|ui| {
        ui.text(format!(
            "已下载 {} 个文件 · {}",
            page.state.storage.files.len(),
            format_storage_size(total_bytes)
        ))
        .font_semibold();
        ui.text("清理只会删除软件里的临时副本，聊天记录和已保存到本地的文件都不会受影响。")
            .text_size(11)
            .muted();
    });

    if ui.button("刷新空间统计").icon(IconName::Refresh).outline().small().clicked() {
        page.emit(commands::ASSISTANT_STORAGE_INSPECT, json!({}));
    }

    if let Some(freed) = page.state.storage.last_freed_bytes {
        ui.alert(format!("已释放 {}", format_storage_size(freed))).success();
        if !page.state.storage.last_errors.is_empty() {
            ui.text(page.state.storage.last_errors.join("\n"))
                .text_size(11)
                .text_color(t.warning);
        }
    }

    let files = page.state.storage.files.clone();
    if !files.is_empty() {
        ui.card().gap(6).children(|ui| {
            for f in &files {
                let mut checked = page.forms.storage_selected.contains(&f.item_id);
                let label = format!("{} · {}", f.name, format_storage_size(f.bytes));
                ui.key(("store", f.item_id.as_str()), |ui| {
                    if ui.checkbox(&mut checked, label).changed() {
                        if checked {
                            page.forms.storage_selected.insert(f.item_id.clone());
                        } else {
                            page.forms.storage_selected.remove(&f.item_id);
                        }
                    }
                });
            }
        });

        let selected_bytes: i64 = files
            .iter()
            .filter(|f| page.forms.storage_selected.contains(&f.item_id))
            .map(|f| f.bytes)
            .sum();
        let selected_count = page.forms.storage_selected.len();
        let btn_label = if selected_count == 0 {
            "选择要清理的文件".to_owned()
        } else {
            format!("确认清理 {selected_count} 个文件 · {}", format_storage_size(selected_bytes))
        };
        if ui
            .button(btn_label)
            .icon(IconName::Trash)
            .danger()
            .w_fill()
            .disabled(selected_count == 0)
            .clicked()
        {
            let ids: Vec<String> = page.forms.storage_selected.iter().cloned().collect();
            page.emit(commands::ASSISTANT_STORAGE_CLEAN, json!({ "itemIds": ids }));
        }
    }
}

fn draw_webdrop(page: &mut Page, ui: &mut Ui<'_>) {
    ui.text("生成限时下载链接，对方用浏览器就能直接下载，无需安装软件。")
        .text_sm()
        .muted();

    ui.card().gap(8).children(|ui| {
        ui.text("创建直下链接").font_semibold().text_sm();
        ui.row().w_fill().gap(6).children(|ui| {
            ui.text_input(&mut page.forms.drop_file_path)
                .placeholder("选择或输入本机文件路径")
                .w_fill();
            if ui.button("选文件").icon(IconName::FolderOpen).outline().small().clicked() {
                ui.show_file_dialog(
                    FILE_DIALOG_DROP_FILE,
                    FileDialog::open_file().title("选择要共享的文件"),
                );
            }
        });
        ui.row().w_fill().gap(8).children(|ui| {
            ui.field("有效期（秒，60-86400）").children(|ui| {
                ui.text_input(&mut page.forms.drop_ttl_text).w(120);
            });
            ui.field("下载上限（0 不限）").children(|ui| {
                ui.text_input(&mut page.forms.drop_max_downloads_text).w(120);
            });
        });

        let ttl_ok = page
            .forms
            .drop_ttl_text
            .trim()
            .parse::<i64>()
            .ok()
            .filter(|v| (60..=86400).contains(v));
        let max_ok = page
            .forms
            .drop_max_downloads_text
            .trim()
            .parse::<i64>()
            .ok()
            .filter(|v| *v >= 0);
        let can_create = !page.forms.drop_file_path.trim().is_empty() && ttl_ok.is_some() && max_ok.is_some();

        if ui
            .button("生成直下链接")
            .icon(IconName::Link)
            .primary()
            .w_fill()
            .disabled(!can_create)
            .clicked()
            && let (Some(ttl), Some(max_dl)) = (ttl_ok, max_ok)
        {
            let args = commands::drop_create_args(&page.forms.drop_file_path, ttl, max_dl);
            page.emit(commands::DROP_CREATE, args);
        }
    });

    ui.row().w_fill().justify_between().items_center().children(|ui| {
        ui.text(if page.state.webdrop.listening {
            format!("有效链接（端口 {}）", page.state.webdrop.port)
        } else {
            "有效链接".to_owned()
        })
        .font_semibold()
        .text_sm();
        if ui.button("刷新列表").icon(IconName::Refresh).ghost().small().clicked() {
            page.emit(commands::DROP_LIST, json!({}));
        }
    });

    let drops = page.state.webdrop.drops.clone();
    if drops.is_empty() {
        ui.text("当前没有有效的直下链接。").text_sm().muted();
    }
    for drop_item in drops {
        ui.key(("drop", drop_item.id.as_str()), |ui| {
            ui.card().gap(4).children(|ui| {
                ui.row().w_fill().justify_between().items_center().children(|ui| {
                    ui.text(&drop_item.file_name).font_semibold().text_sm().truncate();
                    if drop_item.active && !drop_item.revoked {
                        ui.badge("有效").success();
                    } else {
                        ui.badge("已失效").warning();
                    }
                });
                let limit_txt = if drop_item.max_downloads == 0 {
                    format!("已下载 {} 次（不限）", drop_item.download_count)
                } else {
                    format!("已下载 {} / {} 次", drop_item.download_count, drop_item.max_downloads)
                };
                ui.text(format!(
                    "{} · {limit_txt} · 过期 {}",
                    format_size(drop_item.size_bytes),
                    format_date_time(&drop_item.expires_at)
                ))
                .text_size(11)
                .muted();
                if !drop_item.primary_url.is_empty() {
                    ui.text(&drop_item.primary_url).text_size(11).mono().selectable();
                }
                ui.row().gap(6).children(|ui| {
                    if !drop_item.primary_url.is_empty()
                        && copy_code_button(ui, "复制地址", &drop_item.primary_url)
                    {
                        page.set_sheet_feedback("直下地址已复制。", false);
                    }
                    if !drop_item.download_url.is_empty()
                        && copy_code_button(ui, "复制直链", &drop_item.download_url)
                    {
                        page.set_sheet_feedback("下载直链已复制。", false);
                    }
                    if drop_item.active
                        && !drop_item.revoked
                        && ui.button("撤销").icon(IconName::Trash).danger().small().clicked()
                    {
                        page.emit(commands::DROP_REVOKE, json!({ "id": drop_item.id }));
                    }
                });
            });
        });
    }
}

fn draw_item_detail(page: &mut Page, ui: &mut Ui<'_>) {
    let Some(item) = page.forms.detail_item.clone() else {
        return;
    };
    ui.card().children(|ui| {
        ui.text(item.display_name()).font_semibold();
        spacer_line_label(ui, "状态", &item.transfer_state_text());
        if !item.size_text().is_empty() {
            spacer_line_label(ui, "大小", &item.size_text());
        }
        if !item.created_at.is_empty() {
            spacer_line_label(ui, "时间", &format_date_time(&item.created_at));
        }
        let receipt_txt = item.receipt_text();
        spacer_line_label(
            ui,
            "接收回执",
            if receipt_txt.is_empty() {
                "尚无其他设备接收回执"
            } else {
                receipt_txt.as_str()
            },
        );
    });
    let explanation = item.error_explanation();
    if !explanation.is_empty() {
        ui.alert(explanation).warning();
    }
}
