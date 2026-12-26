//! Conversation message thread, pending requests, drop hint, and composer.

use cpui::{Align, FileDialog, IconName, Key, Shortcut, Side, Ui};
use serde_json::json;

use crate::commands;
use crate::model::{
    AssistantItem, AssistantItemState, clean_device_label, file_extension_label, format_short_time,
};

use super::{
    FILE_DIALOG_ATTACH_FILES, FILE_DIALOG_ATTACH_IMAGES, Page, SheetKind, draw_attachment_summary,
    draw_file_badge, draw_notice_bar, draw_status_dot,
};

pub(super) fn show(page: &mut Page, ui: &mut Ui<'_>, show_back: bool) {
    let t = ui.theme();
    let shared_key = page.state.assistant.shared_conversation_key().to_owned();
    let active_key = page.active_conversation_key.clone();
    let is_shared = active_key == shared_key;
    let is_private = active_key.starts_with(commands::DEVICE_KEY_PREFIX);
    let is_archive = !is_shared && !is_private;
    let local_id = page.state.assistant.identity.id.clone();
    let pub_state = page.state.assistant.identity.public_state().to_owned();
    let auth_err = page.state.assistant.identity.authorization_error.clone();
    let linked = page.state.assistant.identity.linked;
    let busy = page.state.meta.busy;

    let (header_status, is_live) = if is_archive {
        ("只读历史记录".to_owned(), false)
    } else if let Some(peer_id) = page.active_target_device_id.as_deref() {
        let online = page
            .state
            .remembered_devices()
            .into_iter()
            .find(|p| p.device_id == peer_id)
            .is_some_and(|p| p.available);
        if online {
            ("设备在线 · 可互传文件".to_owned(), true)
        } else {
            ("已添加设备 · 离线时自动暂存".to_owned(), false)
        }
    } else if pub_state.starts_with("public") {
        if !auth_err.is_empty() {
            ("公屏 · 需要授权，点右上角重试".to_owned(), false)
        } else if pub_state == "public" {
            ("公屏 · 已授权".to_owned(), true)
        } else if pub_state == "public-left" {
            ("公屏 · 已退出".to_owned(), false)
        } else {
            ("公屏 · 等待授权".to_owned(), false)
        }
    } else if linked {
        (
            format!(
                "{} · 已连接",
                clean_device_label(page.state.assistant.identity.display_name())
            ),
            true,
        )
    } else {
        ("仅本机保存".to_owned(), false)
    };

    // Compact conversation header.
    let mut header_action: Option<HeaderAction> = None;
    ui.row()
        .w_fill()
        .px(12)
        .py(8)
        .gap(8)
        .bg_surface()
        .items_center()
        .children(|ui| {
            if show_back
                && ui
                    .button("返回")
                    .icon(IconName::ArrowLeft)
                    .ghost()
                    .small()
                    .icon_only()
                    .tooltip("返回会话列表")
                    .clicked()
            {
                header_action = Some(HeaderAction::Back);
            }
            ui.column().w_fill().gap(1).children(|ui| {
                let title = if active_key == "history" {
                    "历史记录"
                } else {
                    page.active_target_name.as_str()
                };
                ui.text(title).font_semibold().text_size(14).truncate();
                ui.row().gap(5).items_center().children(|ui| {
                    draw_status_dot(ui, is_live);
                    ui.text(&header_status).text_size(11).muted().truncate();
                });
            });
            if !is_archive
                && ui
                    .button("同步")
                    .icon(IconName::Sync)
                    .ghost()
                    .small()
                    .loading(busy)
                    .tooltip("同步新消息与接收回执")
                    .clicked()
            {
                header_action = Some(HeaderAction::Sync);
            }
            if ui
                .button("详情")
                .icon(IconName::More)
                .ghost()
                .small()
                .icon_only()
                .tooltip("会话详情与更多设置")
                .clicked()
            {
                header_action = Some(HeaderAction::Details);
            }
        });
    if let Some(action) = header_action {
        match action {
            HeaderAction::Back => page.narrow_chat_open = false,
            HeaderAction::Sync => page.emit(commands::ASSISTANT_SYNC, json!({})),
            HeaderAction::Details => {
                if let Some(peer_id) = page.active_target_device_id.clone() {
                    page.forms.contact_device_id = peer_id;
                    page.open_sheet(ui, SheetKind::DeviceCard);
                } else if pub_state.starts_with("public") {
                    page.open_sheet(ui, SheetKind::PublicRoom);
                } else {
                    page.open_sheet(ui, SheetKind::ConversationDetails);
                }
            }
        }
    }

    ui.separator();

    // Local receive controls remain directly accessible on the initial page
    // without requiring a server setup or paired peer, and never auto-start.
    if !is_archive {
        let receiving = page.is_receiving();
        let tailnet_listener = page.is_tailnet_listener_running();
        let receive_dir_summary = {
            let dir = page.receive_directory_text();
            if dir.is_empty() {
                "默认收件目录".to_owned()
            } else {
                crate::model::file_name_of(dir).to_owned()
            }
        };
        let mut receive_bar_action: Option<ReceiveBarAction> = None;
        ui.row()
            .w_fill()
            .px(12)
            .py(6)
            .gap(8)
            .justify_between()
            .flex_wrap()
            .bg_muted()
            .items_center()
            .children(|ui| {
                ui.row().gap(6).items_center().children(|ui| {
                    draw_status_dot(ui, receiving);
                    let recv_label = if receiving {
                        if tailnet_listener {
                            format!("本机接收：已开启 · 保存到 {receive_dir_summary}")
                        } else {
                            format!("本机接收：已开启（等待直连） · 保存到 {receive_dir_summary}")
                        }
                    } else {
                        format!("本机接收：已暂停 · 保存到 {receive_dir_summary}")
                    };
                    ui.text(recv_label).text_size(12).muted().truncate();
                });
                ui.row().gap(6).items_center().children(|ui| {
                    if ui
                        .button(if receiving { "停止接收" } else { "允许接收" })
                        .icon(if receiving {
                            IconName::Pause
                        } else {
                            IconName::Play
                        })
                        .outline()
                        .small()
                        .disabled(busy)
                        .tooltip(if receiving {
                            "暂停本机接收"
                        } else {
                            "开启本机接收，无需先配置服务器"
                        })
                        .clicked()
                    {
                        receive_bar_action = Some(ReceiveBarAction::Toggle);
                    }
                    if ui
                        .button("接收设置")
                        .icon(IconName::Settings)
                        .ghost()
                        .small()
                        .tooltip("修改收件目录、本机名称和接收上限")
                        .clicked()
                    {
                        receive_bar_action = Some(ReceiveBarAction::OpenSettings);
                    }
                });
            });
        if let Some(action) = receive_bar_action {
            match action {
                ReceiveBarAction::Toggle => {
                    page.emit(
                        if receiving {
                            commands::RECEIVE_STOP
                        } else {
                            commands::RECEIVE_START
                        },
                        json!({}),
                    );
                }
                ReceiveBarAction::OpenSettings => {
                    page.open_sheet(ui, SheetKind::Receive);
                    if !page.state.legacy.loaded {
                        page.emit(commands::INSPECT, json!({}));
                    }
                }
            }
        }
        ui.separator();
    }

    // Drag-and-drop visual cue when files hover over the window.
    if ui.files_hovering() {
        ui.row()
            .w_fill()
            .px(12)
            .py(6)
            .bg(t.accent.alpha(0.1))
            .border(1, t.accent)
            .border_dashed()
            .center()
            .children(|ui| {
                ui.icon(IconName::Upload).size(14).text_color(t.accent);
                ui.text("松开以添加为待发送附件").text_sm().text_color(t.accent);
            });
    }

    // Notice / sanitized error bar.
    if !page.forms.notice_dismissed && !page.state.last_notice.is_empty() {
        let mut dismissed = false;
        let msg = page.state.last_notice.clone();
        let is_err = page.state.last_notice_is_error;
        ui.row().w_fill().px(12).pt(6).children(|ui| {
            draw_notice_bar(ui, &msg, is_err, &mut dismissed);
        });
        if dismissed {
            page.forms.notice_dismissed = true;
        }
    }

    // Thread body.
    let items: Vec<AssistantItem> = page
        .state
        .assistant
        .items
        .iter()
        .filter(|i| i.effective_conversation_key(&shared_key) == active_key)
        .cloned()
        .collect();
    let pending_requests = if is_shared {
        page.state.assistant.pending_requests.clone()
    } else {
        Vec::new()
    };

    let mut deferred_cmd: Option<(String, serde_json::Value)> = None;
    let mut deferred_sheet: Option<SheetKind> = None;
    let mut forward_target: Option<AssistantItem> = None;
    let mut detail_target: Option<AssistantItem> = None;

    ui.scroll()
        .fill()
        .stick_to_end()
        .scrollbar_gutter()
        .px(14)
        .py(10)
        .gap(10)
        .children(|ui| {
            // Inbound first-contact requests (explicit accept/reject + opt-in remember).
            for req in &pending_requests {
                let req_id = req.request_id.clone();
                let mut remember = page.forms.remember_requests.contains(&req_id);
                ui.key(("req", req_id.as_str()), |ui| {
                    ui.card().children(|ui| {
                        ui.text(format!("{} 想发送给你", req.name)).font_semibold();
                        ui.text(req.item_text()).muted().text_sm();
                        if ui.checkbox(&mut remember, "记住这台设备").changed() {
                            if remember {
                                page.forms.remember_requests.insert(req_id.clone());
                            } else {
                                page.forms.remember_requests.remove(&req_id);
                            }
                        }
                        ui.row().gap(8).children(|ui| {
                            if ui.button("接收").primary().small().clicked() {
                                deferred_cmd = Some(commands::cmd(
                                    commands::ASSISTANT_RECEIVE_RESPOND,
                                    commands::receive_respond_args(&req_id, true, remember),
                                ));
                            }
                            if ui.button("拒绝").outline().small().clicked() {
                                deferred_cmd = Some(commands::cmd(
                                    commands::ASSISTANT_RECEIVE_RESPOND,
                                    commands::receive_respond_args(&req_id, false, false),
                                ));
                            }
                        });
                    });
                });
            }

            // Empty-state prompt matching `AssistantView.SyncEmptyState`.
            if items.is_empty() && pending_requests.is_empty() {
                if !page.state.assistant.loaded {
                    let (title, desc) = if page.state.legacy.loaded {
                        if page.state.remembered_devices().is_empty() {
                            (
                                "可先在本机收发准备",
                                "无需先配置服务器即可开启接收或选择要发送的文件。送达其他设备前，需先添加对方设备。",
                            )
                        } else {
                            (
                                "可先在本机收发准备",
                                "无需先配置服务器即可开启接收或选择要发送的文件。刷新会话可读取历史消息与同步状态。",
                            )
                        }
                    } else {
                        ("尚未加载会话", "点击刷新读取本机文件助手状态。")
                    };
                    ui.empty(title)
                        .icon(IconName::Cloud)
                        .description(desc)
                        .children(|ui| {
                            if ui.button("刷新会话").primary().small().clicked() {
                                deferred_cmd = Some(commands::cmd(commands::ASSISTANT_INSPECT, json!({})));
                            }
                        });
                } else if is_shared && pub_state.starts_with("public") {
                    let (title, note, show_join) = if pub_state == "public" {
                        (
                            "文件传输助手",
                            if auth_err.is_empty() {
                                "同一服务的所有已授权用户可见。发送文字或文件，开始交流。"
                            } else {
                                auth_err.as_str()
                            },
                            !auth_err.is_empty(),
                        )
                    } else if pub_state == "public-left" {
                        ("已退出公屏", "点按下方按钮，可在这台设备上重新申请加入。", true)
                    } else {
                        ("加入文件传输助手", "正在向服务器申请公屏授权，无需连接码。", true)
                    };
                    ui.empty(title)
                        .icon(IconName::Globe)
                        .description(note)
                        .children(|ui| {
                            if show_join && ui.button("重新申请加入").primary().small().clicked() {
                                deferred_cmd =
                                    Some(commands::cmd(commands::ASSISTANT_PUBLIC_JOIN, json!({})));
                            }
                        });
                } else if is_shared && !linked {
                    ui.empty("内容保存在这台设备")
                        .icon(IconName::Link)
                        .description("无需先配置服务器，可直接开启本机接收或先选择文件。尚未关联其他设备，内容暂存于本机，送达其他设备需先添加或连接设备。")
                        .children(|ui| {
                            if ui.button("连接我的设备").primary().small().clicked() {
                                deferred_sheet = Some(SheetKind::Link);
                            }
                        });
                } else {
                    ui.empty("还没有消息")
                        .icon(IconName::FileText)
                        .description("写一段文字，或添加文件、图片开始传输。");
                }
            }

            // Message bubbles.
            for item in &items {
                let mine = item.sender_device_id.as_deref() == Some(local_id.as_str());
                let row_key = item.id.clone();
                ui.key(("msg", row_key.as_str()), |ui| {
                    let outcome = draw_message_row(ui, item, mine);
                    match outcome {
                        Some(MsgAction::Open) => {
                            deferred_cmd = Some(commands::cmd(
                                commands::ASSISTANT_OPEN,
                                json!({ "itemId": item.id }),
                            ));
                        }
                        Some(MsgAction::Retry) => {
                            deferred_cmd = Some(commands::cmd(
                                commands::ASSISTANT_RETRY,
                                json!({ "itemId": item.id }),
                            ));
                        }
                        Some(MsgAction::Cancel) => {
                            deferred_cmd = Some(commands::cmd(
                                commands::ASSISTANT_CANCEL,
                                json!({ "itemId": item.id }),
                            ));
                        }
                        Some(MsgAction::Forward) => {
                            forward_target = Some(item.clone());
                        }
                        Some(MsgAction::Detail) => {
                            detail_target = Some(item.clone());
                        }
                        None => {}
                    }
                });
            }
        });

    if let Some((cmd, args)) = deferred_cmd {
        page.emit(&cmd, args);
    }
    if let Some(sheet) = deferred_sheet {
        page.open_sheet(ui, sheet);
    }
    if let Some(item) = forward_target {
        page.forms.forward_item = Some(item);
        page.open_sheet(ui, SheetKind::DevicePicker);
        page.emit(commands::ASSISTANT_DEVICES, json!({}));
    }
    if let Some(item) = detail_target {
        page.forms.detail_item = Some(item);
        page.open_sheet(ui, SheetKind::ItemDetail);
    }

    // Composer (hidden for read-only archive conversations).
    if is_archive {
        return;
    }

    ui.separator();

    let target_needs_pairing = page.target_requires_pairing();
    let can_send_scope = (page.active_target_device_id.is_some() && !target_needs_pairing)
        || pub_state == "public"
        || pub_state == "private";
    let has_content =
        !page.forms.composer_text.trim().is_empty() || !page.forms.attachments.is_empty();
    let send_enabled = can_send_scope && has_content && !busy;
    let delivery_hint: Option<(&str, SheetKind, &str)> = if target_needs_pairing {
        Some((
            "发送给这台设备前，需先完成配对。",
            SheetKind::Pair,
            "去添加设备",
        ))
    } else if is_shared
        && matches!(
            pub_state.as_str(),
            "public-pending" | "public-left" | "public-denied"
        )
    {
        Some((
            "需先加入或重新授权公屏，或先添加目标设备，再发送。",
            SheetKind::PublicRoom,
            "公屏授权",
        ))
    } else if is_shared && !linked {
        let msg = if page.forms.attachments.is_empty() {
            "未连接其他设备：可先选择文件暂存本机，送达对方需先添加设备。"
        } else {
            "已选好文件；未连接其他设备，点“发送”仅暂存本机，送达对方需先添加设备。"
        };
        Some((msg, SheetKind::Pair, "去添加设备"))
    } else {
        None
    };

    let mut trigger_send = ui.shortcut_pressed(Shortcut::command(Key::Enter)) && send_enabled;
    let mut trigger_save_draft = false;
    let mut composer_sheet: Option<SheetKind> = None;

    ui.column()
        .w_fill()
        .px(12)
        .py(8)
        .gap(6)
        .bg_surface()
        .children(|ui| {
            // Missing attachments note from restored draft.
            if let Some(draft) = page.state.drafts.get(&active_key)
                && !draft.missing_attachments.is_empty()
            {
                ui.text(format!(
                    "部分附件已不可用，请重新添加：{}",
                    draft.missing_attachments.join("、")
                ))
                .text_size(11)
                .text_color(t.warning);
            }

            if let Some((hint, sheet, btn_label)) = delivery_hint {
                ui.row().w_fill().gap(6).flex_wrap().items_center().children(|ui| {
                    ui.icon(IconName::Info).size(13).text_color(t.warning);
                    ui.text(hint).text_size(11).text_color(t.warning);
                    if ui.button(btn_label).link().small().clicked() {
                        composer_sheet = Some(sheet);
                    }
                });
            }

            if !page.forms.attachments.is_empty()
                && let Some(idx) = draw_attachment_summary(ui, &page.forms.attachments)
            {
                page.forms.attachments.remove(idx);
                page.forms.draft_dirty = true;
            }

            // Toolbar row above input.
            ui.row().w_fill().gap(4).items_center().children(|ui| {
                if ui
                    .button("文件")
                    .icon(IconName::Paperclip)
                    .ghost()
                    .small()
                    .tooltip("添加文件附件（也可直接拖入窗口）")
                    .clicked()
                {
                    ui.show_file_dialog(
                        FILE_DIALOG_ATTACH_FILES,
                        FileDialog::open_files().title("选择要发送的文件"),
                    );
                }
                if ui
                    .button("图片")
                    .icon(IconName::Image)
                    .ghost()
                    .small()
                    .tooltip("添加图片")
                    .clicked()
                {
                    ui.show_file_dialog(
                        FILE_DIALOG_ATTACH_IMAGES,
                        FileDialog::open_files()
                            .title("选择图片")
                            .filter("图片", &["png", "jpg", "jpeg", "webp", "gif", "bmp"]),
                    );
                }
                if ui
                    .button("粘贴")
                    .icon(IconName::Clipboard)
                    .ghost()
                    .small()
                    .tooltip("从剪贴板粘贴文字")
                    .clicked()
                    && let Some(text) = ui.clipboard_text()
                    && !text.is_empty()
                {
                    page.forms.composer_text.push_str(&text);
                    page.forms.draft_dirty = true;
                }
                ui.spacer();
                if page.forms.draft_dirty {
                    ui.text("草稿未保存").text_size(11).muted();
                }
                if ui
                    .button("存草稿")
                    .ghost()
                    .small()
                    .disabled(busy)
                    .tooltip("显式保存当前会话草稿")
                    .clicked()
                {
                    trigger_save_draft = true;
                }
            });

            // Input + Send button row.
            ui.row().w_fill().gap(8).items_end().children(|ui| {
                let resp = ui
                    .text_input(&mut page.forms.composer_text)
                    .placeholder("写点文字，或拖入文件…（Ctrl/Cmd+Enter 发送）")
                    .multiline(2)
                    .max_rows(5)
                    .w_fill()
                    .response();
                if resp.changed() {
                    page.forms.draft_dirty = true;
                }
                if ui
                    .button("发送")
                    .icon(IconName::Send)
                    .primary()
                    .disabled(!send_enabled)
                    .clicked()
                {
                    trigger_send = true;
                }
            });
        });

    if let Some(sheet) = composer_sheet {
        page.open_sheet(ui, sheet);
    } else if trigger_save_draft {
        let args = commands::preferences_update_args(
            &active_key,
            &page.forms.composer_text,
            &page.forms.attachments,
            page.active_target_device_id.as_deref(),
        );
        page.emit(commands::ASSISTANT_PREFERENCES_UPDATE, args);
    } else if trigger_send {
        let args = commands::assistant_send_args(
            Some(&page.forms.composer_text),
            &page.forms.attachments,
            page.active_target_device_id.as_deref(),
            Some(&active_key),
        );
        page.emit(commands::ASSISTANT_SEND, args);
    }
}

enum ReceiveBarAction {
    Toggle,
    OpenSettings,
}

enum HeaderAction {
    Back,
    Sync,
    Details,
}

enum MsgAction {
    Open,
    Retry,
    Cancel,
    Forward,
    Detail,
}

fn draw_message_row(ui: &mut Ui<'_>, item: &AssistantItem, mine: bool) -> Option<MsgAction> {
    let t = ui.theme();
    let mut action = None;
    let max_bubble_w = (ui.window_size().0 * 0.52).clamp(200.0, 500.0);

    ui.row()
        .w_fill()
        .when(mine, |r| r.justify_end())
        .when(!mine, |r| r.justify_start())
        .children(|ui| {
            ui.column()
                .max_w(max_bubble_w)
                .gap(3)
                .when(mine, |c| c.items_end())
                .when(!mine, |c| c.items_start())
                .children(|ui| {
                    ui.row().gap(4).items_center().children(|ui| {
                        if mine {
                            action = action.take().or_else(|| draw_message_menu(ui, item));
                        }

                        // Bubble container.
                        let (bg, fg, border_color) = if mine && item.is_text() {
                            (t.accent, t.accent_foreground, t.accent)
                        } else if mine {
                            (t.accent.alpha(0.1), t.foreground, t.accent.alpha(0.25))
                        } else {
                            (t.surface, t.foreground, t.border)
                        };

                        ui.column()
                            .max_w(max_bubble_w - 32.0)
                            .px(11)
                            .py(8)
                            .gap(6)
                            .bg(bg)
                            .border(1, border_color)
                            .rounded_lg()
                            .when(mine, |c| c.rounded_br(4))
                            .when(!mine, |c| c.rounded_bl(4))
                            .children(|ui| {
                                if item.is_text() {
                                    ui.text(item.text.as_deref().unwrap_or(item.display_name()))
                                        .text_color(fg)
                                        .selectable();
                                } else {
                                    let ext = file_extension_label(item.display_name(), item.is_image());
                                    let size_text = item.size_text();
                                    let hint = match item.state {
                                        AssistantItemState::Downloading => {
                                            if item.size > 0 {
                                                format!("正在下载 {:.0}%", item.progress_percent())
                                            } else {
                                                "正在下载".to_owned()
                                            }
                                        }
                                        AssistantItemState::Sending => {
                                            if item.size > 0 {
                                                format!("正在发送 {:.0}%", item.progress_percent())
                                            } else {
                                                "正在发送".to_owned()
                                            }
                                        }
                                        AssistantItemState::Queued => "等待传输".to_owned(),
                                        AssistantItemState::Failed => "传输失败 · 可重试".to_owned(),
                                        AssistantItemState::Cancelled => "已取消".to_owned(),
                                        _ if item.needs_download() => "点按下载".to_owned(),
                                        _ => "点按打开".to_owned(),
                                    };
                                    let subtitle = if size_text.is_empty() {
                                        hint
                                    } else {
                                        format!("{size_text} · {hint}")
                                    };

                                    let (_, resp) = ui
                                        .row()
                                        .gap(10)
                                        .items_center()
                                        .children_with_response(|ui| {
                                            draw_file_badge(ui, &ext, item.is_image());
                                            ui.column().gap(2).w_fill().children(|ui| {
                                                ui.text(item.display_name())
                                                    .font_semibold()
                                                    .text_sm()
                                                    .line_clamp(2);
                                                ui.text(subtitle).text_size(11).muted();
                                            });
                                        });
                                    if resp.clicked() {
                                        action = Some(MsgAction::Open);
                                    }
                                    if matches!(
                                        item.state,
                                        AssistantItemState::Sending
                                            | AssistantItemState::Downloading
                                    ) {
                                        ui.progress(item.progress_fraction()).w_fill();
                                    }
                                }
                            });

                        if !mine {
                            action = action.take().or_else(|| draw_message_menu(ui, item));
                        }
                    });

                    // Meta line: sender + honest status + time.
                    let status = item.transfer_state_text();
                    let meta = if mine {
                        status
                    } else {
                        format!("{} · {status}", item.sender_name)
                    };
                    let time_str = format_short_time(&item.created_at);
                    let meta_color = if item.state == AssistantItemState::Failed {
                        t.danger
                    } else {
                        t.muted_foreground
                    };
                    ui.row().gap(6).items_center().children(|ui| {
                        ui.text(meta).text_size(11).text_color(meta_color).truncate();
                        if !time_str.is_empty() {
                            ui.text(time_str).text_size(10).muted();
                        }
                    });
                });
        });

    action
}

fn draw_message_menu(ui: &mut Ui<'_>, item: &AssistantItem) -> Option<MsgAction> {
    let mut chosen = None;
    let more = ui
        .button("操作")
        .icon(IconName::More)
        .ghost()
        .small()
        .icon_only()
        .tooltip("消息操作")
        .response();

    ui.dropdown_menu(&more)
        .side(Side::Bottom)
        .align(Align::End)
        .children(|ui| {
            if item.is_text()
                && ui.menu_item("复制文字").icon(IconName::Copy).clicked()
            {
                ui.copy_text(item.text.as_deref().unwrap_or(""));
            }
            if item.is_file()
                && ui
                    .menu_item(if item.needs_download() {
                        "下载 / 打开"
                    } else {
                        "打开文件"
                    })
                    .icon(if item.needs_download() {
                        IconName::Download
                    } else {
                        IconName::ExternalLink
                    })
                    .clicked()
            {
                chosen = Some(MsgAction::Open);
            }
            if ui.menu_item("转发").icon(IconName::Send).clicked() {
                chosen = Some(MsgAction::Forward);
            }
            if item.can_retry() {
                let label = if item.is_incoming {
                    "重试接收"
                } else {
                    "重试发送"
                };
                if ui.menu_item(label).icon(IconName::RotateCcw).clicked() {
                    chosen = Some(MsgAction::Retry);
                }
            }
            if item.can_cancel() {
                ui.menu_separator();
                let label = if item.is_incoming {
                    "取消接收"
                } else {
                    "取消发送"
                };
                if ui
                    .menu_item(label)
                    .icon(IconName::Close)
                    .danger()
                    .clicked()
                {
                    chosen = Some(MsgAction::Cancel);
                }
            }
            ui.menu_separator();
            if ui.menu_item("查看详情").icon(IconName::Info).clicked() {
                chosen = Some(MsgAction::Detail);
            }
        });

    chosen
}
