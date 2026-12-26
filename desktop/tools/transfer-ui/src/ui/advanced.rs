//! Classic batch transfer, OpenList runtime, WebDAV, pairing, cloud inbox, and history view.

use cpui::{FileDialog, IconName, Ui};
use serde_json::json;

use crate::commands;
use crate::model::format_size;
use crate::preview;

use super::{
    FILE_DIALOG_ADVANCED_FILES, FILE_DIALOG_RECEIVE_DIR, LegacyRoute, Page, copy_code_button,
    draw_attachment_summary, draw_notice_bar, spacer_line_label,
};

pub(super) fn show(page: &mut Page, ui: &mut Ui<'_>) {
    let busy = page.state.legacy.busy || page.state.meta.busy;

    // Top bar returning to primary conversation screen.
    ui.row()
        .w_fill()
        .px(12)
        .py(8)
        .gap(8)
        .bg_surface()
        .items_center()
        .children(|ui| {
            if ui.button("返回会话").icon(IconName::ArrowLeft).ghost().small().clicked() {
                page.forms.adv_webdav_pass.clear();
                page.forms.adv_pair_input.clear();
                page.forms.adv_cloud_code_input.clear();
                page.advanced_mode = false;
            }
            ui.text("经典批量传输 / OpenList / 高级设置").font_semibold();
            ui.spacer();
            if busy {
                ui.spinner();
            }
            if ui.button("刷新").icon(IconName::Refresh).outline().small().clicked() {
                page.emit(commands::INSPECT, json!({}));
            }
        });
    ui.separator();

    if !page.forms.notice_dismissed && !page.state.last_notice.is_empty() {
        let mut dismissed = false;
        let msg = page.state.last_notice.clone();
        let is_err = page.state.last_notice_is_error;
        ui.row().w_fill().px(14).pt(8).children(|ui| {
            draw_notice_bar(ui, &msg, is_err, &mut dismissed);
        });
        if dismissed {
            page.forms.notice_dismissed = true;
        }
    }

    ui.scroll().fill().px(14).py(12).gap(12).children(|ui| {
        draw_batch_send(page, ui, busy);
        draw_receive_and_settings(page, ui);
        draw_pairing_section(page, ui);
        draw_openlist_section(page, ui);
        draw_cloud_inbox(page, ui);
        draw_history(page, ui);
    });
}

fn draw_batch_send(page: &mut Page, ui: &mut Ui<'_>, busy: bool) {
    let t = ui.theme();
    ui.card().gap(8).children(|ui| {
        ui.row().w_fill().justify_between().items_center().children(|ui| {
            ui.text("批量发送").font_semibold();
            ui.row().gap(6).children(|ui| {
                if ui.button("选择文件").icon(IconName::FolderOpen).outline().small().clicked() {
                    ui.show_file_dialog(
                        FILE_DIALOG_ADVANCED_FILES,
                        FileDialog::open_files().title("选择要发送的文件"),
                    );
                }
                if ui
                    .button("清空")
                    .ghost()
                    .small()
                    .disabled(page.forms.adv_files.is_empty())
                    .clicked()
                {
                    page.forms.adv_files.clear();
                }
            });
        });

        if page.forms.adv_files.is_empty() {
            ui.text("把文件拖到这里，或点击“选择文件”（可多选）。").text_sm().muted();
        } else if let Some(idx) = draw_attachment_summary(ui, &page.forms.adv_files) {
            page.forms.adv_files.remove(idx);
        }

        let peer_options: Vec<(String, String)> = page
            .state
            .legacy
            .peers
            .iter()
            .map(|p| {
                let label = if p.address.is_empty() {
                    format!("{} ({})", p.name, p.state_label())
                } else {
                    format!("{} · {} ({})", p.name, p.address, p.state_label())
                };
                (p.device_id.clone(), label)
            })
            .collect();

        ui.row().w_fill().gap(10).items_center().children(|ui| {
            if peer_options.is_empty() {
                ui.text("尚未配对设备，请在下方导入设备连接码。").text_sm().muted();
            } else {
                ui.select(&mut page.forms.adv_peer_id, &peer_options).w(280);
            }
            ui.segmented(&mut page.forms.adv_route).small().children(|g| {
                g.item(LegacyRoute::Direct, "Tailscale 直传");
                g.item(LegacyRoute::Relay, "网盘中转");
            });
        });

        let relay_blocked =
            page.forms.adv_route == LegacyRoute::Relay && !page.state.legacy.cloud_configured;
        if relay_blocked {
            ui.text("网盘中转尚未配置，请先在下方连接 OpenList / WebDAV。")
                .text_size(11)
                .text_color(t.warning);
        }

        let can_send = !busy
            && !page.forms.adv_files.is_empty()
            && !page.forms.adv_peer_id.is_empty()
            && !relay_blocked;

        ui.row().gap(8).children(|ui| {
            if ui.button("发送").icon(IconName::Send).primary().small().disabled(!can_send).clicked() {
                page.forms.adv_batch_counter += 1;
                let batch_id = format!("cpui-batch-{}", page.forms.adv_batch_counter);
                let cmd_id = if page.forms.adv_route == LegacyRoute::Relay {
                    commands::SEND_CLOUD
                } else {
                    commands::SEND_DIRECT
                };
                let args = commands::legacy_send_args(
                    &page.forms.adv_files,
                    &page.forms.adv_peer_id,
                    &batch_id,
                );
                page.emit(cmd_id, args);
            }
            if ui.button("取消传输").icon(IconName::Close).danger().small().disabled(!busy).clicked() {
                page.emit(commands::CANCEL, json!({}));
            }
        });

        if busy && page.state.legacy.progress_total > 0 {
            let frac = (page.state.legacy.progress_done as f64
                / page.state.legacy.progress_total as f64)
                .clamp(0.0, 1.0);
            ui.progress(frac).w_fill();
            ui.text(format!(
                "{} · {} / {}",
                page.state.legacy.progress_name,
                format_size(page.state.legacy.progress_done),
                format_size(page.state.legacy.progress_total)
            ))
            .text_size(11)
            .muted();
        }

        if !page.state.legacy.last_batch_outcomes.is_empty() {
            ui.separator();
            ui.text("最近批量结果").font_semibold().text_sm();
            for row in &page.state.legacy.last_batch_outcomes {
                spacer_line_label(ui, &row.name, row.state_text());
            }
        }
    });
}

fn draw_receive_and_settings(page: &mut Page, ui: &mut Ui<'_>) {
    let receiving = page.state.legacy.receiving;
    ui.collapsible("接收与基础设置").default_open(false).children(|ui| {
        ui.card().gap(8).children(|ui| {
            ui.row().gap(8).items_center().children(|ui| {
                if ui
                    .button(if receiving { "停止接收" } else { "开启接收" })
                    .icon(if receiving { IconName::Pause } else { IconName::Play })
                    .outline()
                    .small()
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
                ui.text(if receiving {
                    "接收已开启"
                } else {
                    "接收未开启"
                })
                .text_sm()
                .muted();
            });
            ui.row().w_fill().gap(6).children(|ui| {
                ui.field("收件 / 下载保存路径").children(|ui| {
                    ui.text_input(&mut page.forms.adv_receive_dir).w_fill();
                });
                if ui.button("选目录").outline().small().clicked() {
                    ui.show_file_dialog(
                        FILE_DIALOG_RECEIVE_DIR,
                        FileDialog::open_folder().title("选择接收文件夹"),
                    );
                }
            });
            ui.row().w_fill().gap(8).children(|ui| {
                ui.field("本机收件箱名称").children(|ui| {
                    ui.text_input(&mut page.forms.adv_device_id).w(180);
                });
                ui.field("本机 Tailscale IP").children(|ui| {
                    ui.text_input(&mut page.forms.adv_listen_ip).w(180);
                });
                ui.field("接收上限 (GiB)").children(|ui| {
                    ui.text_input(&mut page.forms.adv_max_gib_text).w(90);
                });
            });
            if ui.button("保存设置").primary().small().clicked() {
                let mut args = serde_json::Map::new();
                let device_id = page.forms.adv_device_id.trim();
                if !device_id.is_empty() {
                    args.insert("deviceId".to_owned(), json!(device_id));
                }
                let receive_dir = page.forms.adv_receive_dir.trim();
                if !receive_dir.is_empty() {
                    args.insert("receiveDirectory".to_owned(), json!(receive_dir));
                }
                args.insert(
                    "listenAddress".to_owned(),
                    json!(page.forms.adv_listen_ip.trim()),
                );
                if let Ok(gib) = page.forms.adv_max_gib_text.trim().parse::<i64>()
                    && (1..=1024).contains(&gib)
                {
                    args.insert("maxReceiveGiB".to_owned(), json!(gib));
                }
                page.emit(commands::CONFIGURE, serde_json::Value::Object(args));
            }
        });
    });
}

fn draw_pairing_section(page: &mut Page, ui: &mut Ui<'_>) {
    let t = ui.theme();
    ui.collapsible("连接新设备（配对码）").children(|ui| {
        ui.card().gap(8).children(|ui| {
            if ui.button("生成 / 刷新本机连接码").outline().small().clicked() {
                page.emit(commands::PAIRING, json!({}));
            }
            if let Some(code) = page.state.legacy.last_pair_code.clone() {
                ui.row().gap(6).items_center().children(|ui| {
                    ui.text("本机连接码已就绪").text_sm();
                    if copy_code_button(ui, "复制本机连接码", &code) {
                        page.set_notice("连接码已复制。", false);
                    }
                });
            }
            ui.text_input(&mut page.forms.adv_pair_input)
                .placeholder("粘贴另一台设备的 mpt://pair/... 连接码")
                .mono()
                .w_fill();
            let pair_preview = preview::describe(&page.forms.adv_pair_input);
            if let Some(prev) = &pair_preview {
                ui.text(&prev.message)
                    .text_size(12)
                    .text_color(if prev.valid { t.success } else { t.danger });
            }
            let can_pair_import = pair_preview
                .as_ref()
                .is_some_and(|p| p.valid && p.kind == Some(preview::CodeKind::Pair));
            if ui
                .button("添加设备")
                .primary()
                .small()
                .disabled(!can_pair_import)
                .clicked()
            {
                let code = page.forms.adv_pair_input.trim().to_owned();
                page.emit(commands::PAIR_IMPORT, json!({ "code": code }));
                page.forms.adv_pair_input.clear();
            }
        });
    });
}

fn draw_openlist_section(page: &mut Page, ui: &mut Ui<'_>) {
    let t = ui.theme();
    let running = page.state.legacy.open_list_running;
    ui.collapsible("OpenList 与 WebDAV 中转设置").children(|ui| {
        ui.card().gap(8).children(|ui| {
            spacer_line_label(
                ui,
                "本机 OpenList",
                if running { "运行中" } else { "未启动" },
            );
            if !page.state.legacy.admin_url.is_empty() {
                spacer_line_label(ui, "管理地址", &page.state.legacy.admin_url);
            }
            ui.row().gap(6).children(|ui| {
                if !running {
                    if ui.button("启用本机 OpenList").primary().small().clicked() {
                        page.emit(commands::OPENLIST_START, json!({}));
                    }
                } else {
                    if !page.state.legacy.admin_url.is_empty()
                        && copy_code_button(ui, "复制管理地址", &page.state.legacy.admin_url)
                    {
                        page.set_notice("OpenList 管理地址已复制。", false);
                    }
                    if let Some(pw) = page.state.legacy.open_list_password.clone()
                        && copy_code_button(ui, "复制管理员密码", &pw)
                    {
                        page.set_notice("管理员密码已复制（用户名 admin）。", false);
                    }
                    if ui.button("停止 OpenList").danger().small().clicked() {
                        page.emit(commands::OPENLIST_STOP, json!({}));
                    }
                }
            });

            ui.separator();

            ui.field("互传目录（WebDAV URL）").children(|ui| {
                ui.text_input(&mut page.forms.adv_webdav_url)
                    .placeholder("https://.../dav/网盘名/互传文件夹")
                    .w_fill();
            });
            ui.row().w_fill().gap(8).children(|ui| {
                ui.field("用户名（留空自动创建）").children(|ui| {
                    ui.text_input(&mut page.forms.adv_webdav_user).w(180);
                });
                ui.field("密码（留空保留已保存）").children(|ui| {
                    ui.text_input(&mut page.forms.adv_webdav_pass)
                        .password()
                        .revealable()
                        .w(180);
                });
            });
            ui.row().gap(6).children(|ui| {
                if running
                    && ui
                        .button("连接本机 OpenList 目录")
                        .outline()
                        .small()
                        .disabled(page.forms.adv_webdav_url.trim().is_empty())
                        .clicked()
                {
                    page.emit(
                        commands::OPENLIST_CONNECT,
                        json!({ "url": page.forms.adv_webdav_url.trim() }),
                    );
                }
                if ui.button("保存手动配置").primary().small().clicked() {
                    let mut args = json!({
                        "webDavUrl": page.forms.adv_webdav_url.trim(),
                    });
                    if !page.forms.adv_webdav_user.trim().is_empty() {
                        args["username"] = json!(page.forms.adv_webdav_user.trim());
                    }
                    if !page.forms.adv_webdav_pass.is_empty() {
                        args["password"] = json!(page.forms.adv_webdav_pass);
                    }
                    page.emit(commands::CONFIGURE, args);
                }
                if ui.button("测试连接").outline().small().clicked() {
                    page.emit(commands::CLOUD_CHECK, json!({}));
                }
            });

            if let Some(reachable) = page.state.legacy.cloud_reachable {
                ui.text(if reachable {
                    "中转网盘可达"
                } else {
                    "中转网盘暂不可达"
                })
                .text_size(11)
                .text_color(if reachable { t.success } else { t.warning });
            }

            ui.separator();

            ui.text_input(&mut page.forms.adv_cloud_code_input)
                .placeholder("粘贴 mpt://cloud/... 网盘连接码")
                .mono()
                .w_fill();
            let cloud_preview = preview::describe(&page.forms.adv_cloud_code_input);
            if let Some(prev) = &cloud_preview {
                ui.text(&prev.message)
                    .text_size(12)
                    .text_color(if prev.valid { t.success } else { t.danger });
            }
            let can_cloud_import = cloud_preview
                .as_ref()
                .is_some_and(|p| p.valid && p.kind == Some(preview::CodeKind::Cloud));
            ui.row().gap(6).children(|ui| {
                if ui
                    .button("导入网盘连接码")
                    .primary()
                    .small()
                    .disabled(!can_cloud_import)
                    .clicked()
                {
                    page.emit(
                        commands::CLOUD_IMPORT,
                        json!({ "code": page.forms.adv_cloud_code_input.trim() }),
                    );
                }
                if ui.button("生成本机网盘连接码").outline().small().clicked() {
                    page.emit(commands::CLOUD_EXPORT, json!({}));
                }
                if let Some(code) = page.state.legacy.last_cloud_code.clone()
                    && copy_code_button(ui, "复制网盘码", &code)
                {
                    page.set_notice("网盘连接码已复制。", false);
                }
            });
        });
    });
}

fn draw_cloud_inbox(page: &mut Page, ui: &mut Ui<'_>) {
    ui.card().gap(6).children(|ui| {
        ui.row().w_fill().justify_between().items_center().children(|ui| {
            ui.text("网盘收件箱").font_semibold();
            if ui.button("刷新收件箱").icon(IconName::Refresh).outline().small().clicked() {
                page.emit(commands::CLOUD_LIST, json!({}));
            }
        });
        let inbox = page.state.legacy.cloud_inbox.clone();
        if inbox.is_empty() {
            ui.text("还没有网盘来件。").text_sm().muted();
        } else {
            for (idx, file) in inbox.iter().enumerate() {
                let name = file
                    .get("name")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("来件");
                let size = file
                    .get("size")
                    .and_then(serde_json::Value::as_i64)
                    .unwrap_or(0);
                let sender = file
                    .get("sender")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                let detail = if sender.is_empty() {
                    format!("{name} · {}", format_size(size))
                } else {
                    format!("{name} · {} · 来自 {sender}", format_size(size))
                };
                ui.key(("inbox", idx), |ui| {
                    ui.row().w_fill().justify_between().items_center().children(|ui| {
                        ui.text(detail).text_sm().truncate().w_fill();
                        if ui.button("下载").icon(IconName::Download).outline().small().clicked() {
                            page.emit(commands::CLOUD_DOWNLOAD, json!({ "file": file }));
                        }
                    });
                });
            }
        }
    });
}

fn draw_history(page: &mut Page, ui: &mut Ui<'_>) {
    ui.card().gap(4).children(|ui| {
        ui.text("最近传输").font_semibold();
        if page.state.legacy.history.is_empty() {
            ui.text("还没有传输记录。").text_sm().muted();
        } else {
            for entry in &page.state.legacy.history {
                ui.text(entry.describe()).text_size(12).muted();
            }
        }
    });
}
