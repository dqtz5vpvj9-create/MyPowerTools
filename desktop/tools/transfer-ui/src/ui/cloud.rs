//! Cloud accounts management sub-pages mirroring `CloudAccountsView*.cs`.

use cpui::accesskit::Role;
use cpui::{CursorIcon, IconName, Key, Response, Sizing, Ui, Widget};
use serde_json::json;

use crate::commands;

use super::{CloudSubPage, Page, spacer_line_label};

pub(super) fn show(page: &mut Page, ui: &mut Ui<'_>) {
    if page.forms.cloud_page != CloudSubPage::Home
        && ui
            .button("返回我的网盘")
            .icon(IconName::ArrowLeft)
            .ghost()
            .small()
            .clicked()
    {
        if page.forms.cloud_page == CloudSubPage::Authorization
            && let Some(op) = page.state.cloud.active_operation.as_ref()
            && matches!(op.state.as_str(), "waiting" | "preparing")
        {
            page.emit(
                commands::CLOUD_ACCOUNTS_AUTHORIZE_CANCEL,
                json!({ "operationId": op.operation_id }),
            );
        }
        page.forms.cloud_page = CloudSubPage::Home;
    }

    match page.forms.cloud_page {
        CloudSubPage::Home => draw_home(page, ui),
        CloudSubPage::Providers => draw_providers(page, ui),
        CloudSubPage::AuthIntro => draw_auth_intro(page, ui),
        CloudSubPage::Authorization => draw_authorization(page, ui),
        CloudSubPage::Manage => draw_manage(page, ui),
        CloudSubPage::Pause => draw_pause(page, ui),
        CloudSubPage::Disconnect => draw_disconnect(page, ui),
        CloudSubPage::Policy => draw_policy(page, ui),
        CloudSubPage::DefaultAccount => draw_default(page, ui),
        CloudSubPage::Folders => draw_folders(page, ui),
        CloudSubPage::Cleanup => draw_cleanup(page, ui),
        CloudSubPage::Privacy => draw_privacy(ui),
        CloudSubPage::Help => draw_help(page, ui),
    }
}

fn draw_home(page: &mut Page, ui: &mut Ui<'_>) {
    let t = ui.theme();
    ui.row().w_fill().justify_between().items_center().children(|ui| {
        ui.text("从这台设备发送时，按需用网盘中转。").text_sm().muted();
        if ui.button("刷新").icon(IconName::Refresh).ghost().small().clicked() {
            page.emit(commands::CLOUD_ACCOUNTS_INSPECT, json!({}));
        }
    });

    if !page.state.cloud.transfer_available
        && (!page.state.cloud.accounts.is_empty() || page.state.cloud.mode_or_auto() == "cloudOnly")
    {
        ui.alert(&page.state.cloud.transfer_unavailable_reason).warning();
    }
    if page.state.cloud.mode_or_auto() == "cloudOnly" {
        ui.card().children(|ui| {
            ui.text("仅经网盘已开启").font_semibold().text_sm();
            ui.text("网盘不可用时，内容会保留在待发队列，不会改用其他方式。")
                .text_size(11)
                .muted();
            if ui.button("更改使用方式").outline().small().clicked() {
                page.forms.cloud_policy_mode = page.state.cloud.mode_or_auto().to_owned();
                page.forms.cloud_page = CloudSubPage::Policy;
            }
        });
    }

    let accounts = page.state.cloud.accounts.clone();
    if accounts.is_empty() {
        ui.card().children(|ui| {
            ui.text("添加你的网盘").font_semibold();
            ui.text("登录后准备 MPT 专用文件夹。不添加网盘，也可以直接传文件。")
                .text_size(12)
                .muted();
        });
    } else {
        for acc in accounts {
            let provider_name = page.state.cloud.provider_name(&acc.provider_id).to_owned();
            let is_default = page.state.cloud.default_account_id.as_deref() == Some(acc.id.as_str());
            ui.key(("cloud-acc", acc.id.as_str()), |ui| {
                ui.card().gap(4).children(|ui| {
                    ui.row().w_fill().justify_between().items_center().children(|ui| {
                        ui.text(format!("{provider_name} · {}", acc.display_name)).font_semibold();
                        if acc.is_ready() {
                            ui.badge(acc.status_label()).success();
                        } else {
                            ui.badge(acc.status_label()).warning();
                        }
                    });
                    ui.text(format!(
                        "{}仅这台设备",
                        if is_default { "默认中转盘 · " } else { "" }
                    ))
                    .text_size(11)
                    .muted();
                    ui.text(acc.space_label()).text_size(11).muted();
                    if !acc.folder_name.is_empty() {
                        ui.text(format!("存放位置 · {}", acc.folder_name)).text_size(11).muted();
                    }
                    if !acc.is_ready() && !acc.status_message.is_empty() {
                        ui.text(&acc.status_message).text_size(11).text_color(t.warning);
                    }
                    if ui.button("管理账号").outline().small().clicked() {
                        page.forms.cloud_account_id = acc.id.clone();
                        page.forms.cloud_page = CloudSubPage::Manage;
                    }
                });
            });
        }
    }

    let add_label = if page.state.cloud.accounts.is_empty() {
        "添加网盘"
    } else {
        "添加另一个网盘"
    };
    if ui.button(add_label).icon(IconName::Plus).primary().w_fill().clicked() {
        page.forms.cloud_page = CloudSubPage::Providers;
    }

    ui.separator();
    ui.text("使用偏好 · 仅在这台设备生效").font_semibold().text_sm();
    ui.card().gap(4).children(|ui| {
        spacer_line_label(ui, "使用方式", page.state.cloud.mode_label());
        let def_label = page
            .state
            .cloud
            .default_account()
            .map(|a| {
                format!(
                    "{} · {}",
                    page.state.cloud.provider_name(&a.provider_id),
                    a.display_name
                )
            })
            .unwrap_or_else(|| "尚未选择".to_owned());
        spacer_line_label(ui, "默认中转盘", &def_label);
        ui.row().gap(6).children(|ui| {
            if ui.button("使用方式").outline().small().clicked() {
                page.forms.cloud_policy_mode = page.state.cloud.mode_or_auto().to_owned();
                page.forms.cloud_page = CloudSubPage::Policy;
            }
            if ui.button("默认中转盘").outline().small().clicked() {
                page.forms.cloud_default_choice = page
                    .state
                    .cloud
                    .default_account_id
                    .clone()
                    .unwrap_or_default();
                page.forms.cloud_page = CloudSubPage::DefaultAccount;
            }
            if ui.button("清理说明").outline().small().clicked() {
                page.forms.cloud_page = CloudSubPage::Cleanup;
            }
        });
    });

    ui.row().gap(8).children(|ui| {
        if ui.button("账号与设备授权").link().clicked() {
            page.forms.cloud_page = CloudSubPage::Privacy;
        }
        if ui.button("帮助与高级设置").link().clicked() {
            page.forms.cloud_page = CloudSubPage::Help;
        }
    });
}

struct ProviderRow<'a> {
    name: &'a str,
    subtitle: &'a str,
}

impl Widget for ProviderRow<'_> {
    fn show(self, ui: &mut Ui<'_>) -> Response {
        let t = ui.theme();
        let radius = t.radius;
        ui.row()
            .w_fill()
            .px(10)
            .py(10)
            .gap(10)
            .bg_muted()
            .rounded_md()
            .items_center()
            .hover(|s| s.bg(t.secondary))
            .active(|s| s.bg(t.border))
            .children(|ui| {
                ui.icon(IconName::Cloud).size(18);
                ui.column().w_fill().gap(2).children(|ui| {
                    ui.text(self.name).font_semibold().text_sm();
                    ui.text(self.subtitle).text_size(11).muted();
                });
                ui.icon(IconName::ChevronRight).size(14);
                ui.row().absolute().inset(0).children(|ui| {
                    ui.canvas(Sizing::FILL, Sizing::FILL)
                        .focusable()
                        .keys(&[Key::Space, Key::Enter])
                        .rounded(radius)
                        .paint(|_| {})
                })
            })
    }
}

fn draw_providers(page: &mut Page, ui: &mut Ui<'_>) {
    ui.text("选择常用的网盘，登录后由 MPT 准备专用文件夹。")
        .text_sm()
        .muted();
    let providers = page.state.cloud.providers.clone();
    if providers.is_empty() {
        ui.text("暂未获取到可连接的网盘，请重试。").text_sm().muted();
        if ui.button("重试").outline().small().clicked() {
            page.emit(commands::CLOUD_ACCOUNTS_INSPECT, json!({}));
        }
        return;
    }
    let mut selected_provider = None;
    for p in providers {
        let subtitle = if p.authorization_available {
            "登录并确认授权"
        } else {
            "查看连接条件"
        };
        let (hovered, activated) = ui.key(("cloud-provider", p.id.as_str()), |ui| {
            let resp = ui
                .add(ProviderRow {
                    name: &p.name,
                    subtitle,
                })
                .aria_role(Role::Button)
                .aria_label(&p.name)
                .aria_description(subtitle)
                .response();
            let activated = resp.clicked()
                || ui.key_pressed_on(&resp, Key::Space)
                || ui.key_pressed_on(&resp, Key::Enter);
            (resp.hovered(), activated)
        });
        if hovered {
            ui.set_cursor(CursorIcon::Pointer);
        }
        if activated {
            selected_provider = Some(p.id);
        }
    }
    if let Some(provider_id) = selected_provider {
        page.forms.cloud_provider_id = provider_id;
        page.forms.cloud_account_id.clear();
        page.forms.cloud_page = CloudSubPage::AuthIntro;
    }
}

fn draw_auth_intro(page: &mut Page, ui: &mut Ui<'_>) {
    let provider = page
        .state
        .cloud
        .providers
        .iter()
        .find(|p| p.id == page.forms.cloud_provider_id)
        .cloned();
    let name = provider
        .as_ref()
        .map(|p| p.name.as_str())
        .unwrap_or("网盘");
    ui.text(format!("连接 {name}")).font_semibold();
    ui.card().gap(4).children(|ui| {
        ui.text("• 用于这台设备发送文件").text_sm();
        ui.text("• 账号登录信息不会发给其他设备").text_sm();
        ui.text("• 接收方只领取消息中的文件，不需要登录你的网盘")
            .text_sm()
            .muted();
    });
    if let Some(p) = &provider
        && !p.authorization_available
        && !p.unavailable_reason.is_empty()
    {
        ui.alert(&p.unavailable_reason).warning();
    }
    if ui.button("发起授权").primary().w_fill().clicked() {
        let account_id = (!page.forms.cloud_account_id.is_empty())
            .then_some(page.forms.cloud_account_id.as_str());
        let args = commands::cloud_authorize_begin_args(&page.forms.cloud_provider_id, account_id);
        page.emit(commands::CLOUD_ACCOUNTS_AUTHORIZE_BEGIN, args);
    }
}

fn draw_authorization(page: &mut Page, ui: &mut Ui<'_>) {
    let Some(op) = page.state.cloud.active_operation.clone() else {
        ui.text("尚未开始授权流程。").text_sm().muted();
        return;
    };
    let heading = match op.state.as_str() {
        "waiting" => "等待你完成授权",
        "preparing" => "正在准备 MPT 文件夹",
        "ready" => "网盘已连接",
        "cancelled" => "已取消登录",
        "blocked" => "还不能连接这个网盘",
        _ => "这次没有完成连接",
    };
    ui.text(heading).font_semibold();
    if let Some(err) = op.error.as_deref().filter(|s| !s.is_empty()) {
        let safe_err = commands::sanitize_error(commands::CLOUD_ACCOUNTS_AUTHORIZE_STATUS, err);
        ui.alert(safe_err).warning();
    }
    if let Some(rec) = op.recovery.as_deref().filter(|s| !s.is_empty()) {
        let safe_rec = commands::sanitize_error(commands::CLOUD_ACCOUNTS_AUTHORIZE_STATUS, rec);
        ui.text(safe_rec).text_sm().muted();
    }

    if matches!(op.state.as_str(), "waiting" | "preparing") {
        ui.card().gap(4).children(|ui| {
            ui.text(if op.state == "waiting" {
                "请在外部登录窗口中完成授权，无需在 MPT 中填写密码、Cookie 或令牌。"
            } else {
                "正在创建专用目录并确认读写能力。完成前不会把账号标为可用。"
            })
            .text_sm()
            .muted();
            ui.text("桌面宿主会在授权完成后自动回传结果，也可点击下方按钮刷新状态。")
                .text_size(11)
                .muted();
        });
        ui.row().gap(8).children(|ui| {
            if ui.button("检查登录结果").outline().small().clicked() {
                page.emit(
                    commands::CLOUD_ACCOUNTS_AUTHORIZE_STATUS,
                    json!({ "operationId": op.operation_id }),
                );
            }
            if ui.button("取消授权").danger().small().clicked() {
                page.emit(
                    commands::CLOUD_ACCOUNTS_AUTHORIZE_CANCEL,
                    json!({ "operationId": op.operation_id }),
                );
            }
        });
    } else if op.state == "ready" {
        if ui.button("刷新账号列表").primary().w_fill().clicked() {
            page.emit(commands::CLOUD_ACCOUNTS_INSPECT, json!({}));
            page.forms.cloud_page = CloudSubPage::Home;
        }
    } else if ui.button("重新发起授权").primary().w_fill().clicked() {
        let args = commands::cloud_authorize_begin_args(
            &op.provider_id,
            op.account_id.as_deref(),
        );
        page.emit(commands::CLOUD_ACCOUNTS_AUTHORIZE_BEGIN, args);
    }
}

fn draw_manage(page: &mut Page, ui: &mut Ui<'_>) {
    let Some(acc) = page
        .state
        .cloud
        .accounts
        .iter()
        .find(|a| a.id == page.forms.cloud_account_id)
        .cloned()
    else {
        page.forms.cloud_page = CloudSubPage::Home;
        return;
    };
    let is_default = page.state.cloud.default_account_id.as_deref() == Some(acc.id.as_str());
    ui.card().gap(4).children(|ui| {
        ui.text(&acc.display_name).font_semibold();
        ui.text(format!("{} · 仅这台设备", acc.status_label())).text_sm().muted();
        ui.text(acc.space_label()).text_size(11).muted();
        if !acc.folder_name.is_empty() {
            ui.text(format!("存放位置 · {}", acc.folder_name)).text_size(11).muted();
        }
    });

    if ui.button("选择存放位置").icon(IconName::Folder).outline().w_fill().clicked() {
        page.forms.cloud_folder_parent_id.clear();
        page.emit(
            commands::CLOUD_ACCOUNTS_FOLDERS,
            json!({ "accountId": acc.id }),
        );
    }
    if acc.is_ready() && !is_default && ui.button("设为默认中转盘").primary().w_fill().clicked() {
        page.emit(commands::CLOUD_ACCOUNTS_DEFAULT, json!({ "accountId": acc.id }));
        page.forms.cloud_page = CloudSubPage::Home;
    }
    if acc.status != "paused" && ui.button("重新登录").outline().w_fill().clicked() {
        page.forms.cloud_provider_id = acc.provider_id.clone();
        page.forms.cloud_account_id = acc.id.clone();
        page.forms.cloud_page = CloudSubPage::AuthIntro;
    }
    if acc.status == "paused" {
        if ui.button("恢复使用").icon(IconName::Play).primary().w_fill().clicked() {
            page.emit(
                commands::CLOUD_ACCOUNTS_PAUSE,
                json!({ "accountId": acc.id, "paused": false }),
            );
            page.forms.cloud_page = CloudSubPage::Home;
        }
    } else if ui.button("暂停使用").icon(IconName::Pause).outline().w_fill().clicked() {
        page.forms.cloud_page = CloudSubPage::Pause;
    }
    if ui.button("断开连接").icon(IconName::Unlink).danger().w_fill().clicked() {
        page.forms.cloud_page = CloudSubPage::Disconnect;
    }
}

fn draw_pause(page: &mut Page, ui: &mut Ui<'_>) {
    ui.text("暂停这个网盘？").font_semibold();
    ui.text("不会退出账号，也不会删除已有文件。").text_sm();
    if ui.button("确认暂停").primary().w_fill().clicked() {
        page.emit(
            commands::CLOUD_ACCOUNTS_PAUSE,
            json!({ "accountId": page.forms.cloud_account_id, "paused": true }),
        );
        page.forms.cloud_page = CloudSubPage::Home;
    }
}

fn draw_disconnect(page: &mut Page, ui: &mut Ui<'_>) {
    ui.text("断开网盘连接？").font_semibold();
    ui.text("移除这台设备保存的登录信息，网盘里的文件会保留。").text_sm();
    if ui.button("确认断开，保留网盘文件").danger().w_fill().clicked() {
        page.emit(
            commands::CLOUD_ACCOUNTS_DISCONNECT,
            json!({ "accountId": page.forms.cloud_account_id }),
        );
        page.forms.cloud_page = CloudSubPage::Home;
    }
}

fn draw_policy(page: &mut Page, ui: &mut Ui<'_>) {
    ui.text("使用方式").font_semibold();
    ui.card().gap(8).children(|ui| {
        ui.radio(&mut page.forms.cloud_policy_mode, "auto".to_owned(), "自动：优先直连，需要时使用网盘或应用中转");
        ui.radio(&mut page.forms.cloud_policy_mode, "cloudOnly".to_owned(), "仅经网盘：文件只经默认网盘，不可用时保留待发");
        ui.radio(&mut page.forms.cloud_policy_mode, "publicRelay".to_owned(), "应用中转：跳过网盘，使用应用中转");
    });
    if ui.button("保存使用方式").primary().w_fill().clicked() {
        page.emit(
            commands::CLOUD_ACCOUNTS_PREFERENCES,
            json!({ "mode": page.forms.cloud_policy_mode }),
        );
        page.forms.cloud_page = CloudSubPage::Home;
    }
}

fn draw_default(page: &mut Page, ui: &mut Ui<'_>) {
    ui.text("默认中转盘").font_semibold();
    let ready: Vec<_> = page
        .state
        .cloud
        .accounts
        .iter()
        .filter(|a| a.is_ready())
        .cloned()
        .collect();
    if ready.is_empty() {
        ui.text("目前没有可用账号，请先登录或恢复网盘。").text_sm().muted();
        return;
    }
    ui.card().gap(6).children(|ui| {
        for acc in &ready {
            let label = format!(
                "{} · {} ({})",
                page.state.cloud.provider_name(&acc.provider_id),
                acc.display_name,
                acc.folder_name
            );
            ui.radio(&mut page.forms.cloud_default_choice, acc.id.clone(), label);
        }
    });
    if ui
        .button("保存默认中转盘")
        .primary()
        .w_fill()
        .disabled(page.forms.cloud_default_choice.is_empty())
        .clicked()
    {
        page.emit(
            commands::CLOUD_ACCOUNTS_DEFAULT,
            json!({ "accountId": page.forms.cloud_default_choice }),
        );
        page.forms.cloud_page = CloudSubPage::Home;
    }
}

fn draw_folders(page: &mut Page, ui: &mut Ui<'_>) {
    ui.text("选择专用目录所在位置；已有文件不移动。").text_sm().muted();
    if !page.state.cloud.folders_available {
        ui.alert(if page.state.cloud.folders_unavailable_reason.is_empty() {
            "暂时不能读取目录，请恢复连接后重试。"
        } else {
            &page.state.cloud.folders_unavailable_reason
        })
        .warning();
        return;
    }
    if !page.forms.cloud_folder_parent_id.is_empty() {
        ui.row().gap(8).children(|ui| {
            if ui.button("使用此位置").primary().small().clicked() {
                page.emit(
                    commands::CLOUD_ACCOUNTS_DIRECTORY,
                    json!({
                        "accountId": page.forms.cloud_account_id,
                        "folderId": page.forms.cloud_folder_parent_id,
                    }),
                );
                page.forms.cloud_page = CloudSubPage::Home;
            }
            if ui.button("回到根目录").outline().small().clicked() {
                page.forms.cloud_folder_parent_id.clear();
                page.emit(
                    commands::CLOUD_ACCOUNTS_FOLDERS,
                    json!({ "accountId": page.forms.cloud_account_id }),
                );
            }
        });
    }
    for folder in page.state.cloud.folders.clone() {
        if ui
            .button(folder.name)
            .icon(IconName::Folder)
            .outline()
            .w_fill()
            .clicked()
        {
            page.forms.cloud_folder_parent_id = folder.id.clone();
            page.emit(
                commands::CLOUD_ACCOUNTS_FOLDERS,
                json!({
                    "accountId": page.forms.cloud_account_id,
                    "parentId": folder.id,
                }),
            );
        }
    }
    if page.state.cloud.folders.is_empty() {
        ui.text("这里没有其他文件夹。").text_sm().muted();
    }
}

fn draw_cleanup(page: &mut Page, ui: &mut Ui<'_>) {
    ui.text("清理中转文件").font_semibold();
    ui.text(if !page.state.cloud.cleanup_unavailable_reason.is_empty() {
        page.state.cloud.cleanup_unavailable_reason.as_str()
    } else {
        "当前版本还不能安全识别可清理的中转副本，暂不提供自动清理。网盘文件会继续保留。"
    })
    .text_sm()
    .muted();
}

fn draw_privacy(ui: &mut Ui<'_>) {
    ui.text("账号与设备授权").font_semibold();
    ui.card().gap(6).children(|ui| {
        ui.text("• 账号登录信息只保存在这台设备，不随设备配对或共享会话连接码发送。").text_sm();
        ui.text("• 接收方只领取消息中的指定文件，不需要登录发送方的网盘。").text_sm();
        ui.text("• 另一台设备想用这个网盘发送，需要在那台设备单独登录。").text_sm();
        ui.text("• 部分网盘的领取需要发送设备在线更新链接；暂停或断开账号可能影响尚未领取的文件。")
            .text_sm()
            .muted();
    });
}

fn draw_help(page: &mut Page, ui: &mut Ui<'_>) {
    ui.text("帮助与高级设置").font_semibold();
    ui.text("网盘是可选的中转方式。手动 OpenList / WebDAV 配置位于高级批量传输页面。")
        .text_sm()
        .muted();
    if ui.button("打开高级手动配置").icon(IconName::Settings).outline().w_fill().clicked() {
        page.close_sheet(ui);
        page.advanced_mode = true;
        page.emit(commands::INSPECT, json!({}));
    }
}
