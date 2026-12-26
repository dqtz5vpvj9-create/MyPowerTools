//! Pure CPUI views for MyPowerTools notifications, logs, activity history, and diagnostics.
//!
//! The parent workspace owns the event loop, data retrieval, and command execution. It calls
//! [`Page::show`] from its `render_page` closure with the latest JSON snapshot and handles any
//! returned `(command, args)` pair.

mod activity;
mod diagnostics;
mod logs;
mod model;
mod notifications;
mod theme;

use cpui::{IconName, Key, Shortcut, Tone, Ui};
use serde_json::Value;

use crate::activity::ActivityState;
use crate::diagnostics::DiagnosticsState;
use crate::logs::{EXPORT_DIALOG_KEY, LogsState};
use crate::model::{Route, SnapshotData};
use crate::notifications::{CLEAR_DIALOG_KEY, NotificationsState};
use crate::theme::{Palette, emit_navigate, emit_refresh, thin_rule};

const NAV_ROUTES: [(&str, &str, IconName); 4] = [
    ("notifications", "通知", IconName::Bell),
    ("logs", "日志", IconName::FileText),
    ("activity", "活动", IconName::History),
    ("diagnostics", "诊断", IconName::Cpu),
];

/// Stateful UI page component for the `notifications`, `logs`, `activity`, and `diagnostics`
/// routes.
///
/// The parent creates one instance with [`Default::default`] and calls [`Page::show`] once per
/// frame.
#[derive(Debug, Default)]
pub struct Page {
    notifications: NotificationsState,
    logs: LogsState,
    activity: ActivityState,
    diagnostics: DiagnosticsState,
    error_copied: bool,
    last_error: String,
}

impl Page {
    /// Renders the active route described by `snapshot["_route"]` and returns an optional command
    /// `(name, args)` for the parent host to execute.
    ///
    /// Supported snapshot keys:
    /// - `_route`: `"notifications"` | `"logs"` | `"activity"` | `"diagnostics"`
    /// - `_busy`: `bool`
    /// - `_error`: `string`
    /// - `notifications`: array of `{id, module, title, body, level, time, read}`
    /// - `logs`: array of `{id, module, time, message, level, title, state}`
    /// - `activity`: array of `{id, module, time, message, level, title, state}`
    /// - `diagnostics`: `{version, os, uptime, coreMiB, connected, modules: [{id, title, state, summary}]}`
    /// - `brokerAudit` (optional): array of `{time, module, action, reason, result}`
    /// - `processes` (optional, read-only): array of `{name, pid, memoryMiB, cpu}`
    /// - `logsDropped` (optional): integer count of evicted log records
    /// - `notificationsDropped` (optional): integer count of evicted notification records
    ///
    /// Emitted commands:
    /// - `("notifications.mark", {"id": id, "read": bool})`
    /// - `("notifications.clear", {})`
    /// - `("logs.export", {"path": path})`
    /// - `("refresh", {})`
    /// - `("navigate", {"id": id})`
    /// - `("module.restart", {"id": id})`
    pub fn show(&mut self, ui: &mut Ui<'_>, snapshot: &Value) -> Option<(String, Value)> {
        let palette = Palette::from_theme(ui.theme());
        let data = SnapshotData::from_value(snapshot);
        let mut cmd: Option<(String, Value)> = None;

        let modal_open =
            ui.is_dialog_open(CLEAR_DIALOG_KEY) || ui.is_dialog_open(EXPORT_DIALOG_KEY);
        if !modal_open {
            if !data.busy
                && (ui.shortcut_pressed(Shortcut::new(Key::F5))
                    || ui.shortcut_pressed(Shortcut::command('r')))
            {
                emit_refresh(&mut cmd);
            }
            if ui.shortcut_pressed(Shortcut::command('f')) {
                match data.route {
                    Route::Notifications => self.notifications.focus_search = true,
                    Route::Logs => self.logs.focus_search = true,
                    Route::Activity => self.activity.focus_search = true,
                    Route::Diagnostics => self.diagnostics.focus_search = true,
                    Route::Unknown(_) => {}
                }
            }
        }

        let unread_count = data.notifications.iter().filter(|n| !n.read).count();
        let abnormal_count = data.diagnostics.abnormal_count();

        ui.column()
            .fill()
            .p(12)
            .gap(8)
            .bg(palette.theme.background)
            .children(|ui| {
                render_route_bar(
                    ui,
                    palette,
                    &data,
                    unread_count,
                    abnormal_count,
                    &mut cmd,
                );
                thin_rule(ui, palette);

                if !data.error.is_empty() {
                    if self.last_error != data.error {
                        self.last_error.clone_from(&data.error);
                        self.error_copied = false;
                    }
                    render_error_banner(
                        ui,
                        &data.error,
                        data.busy,
                        &mut self.error_copied,
                        &mut cmd,
                    );
                } else {
                    self.last_error.clear();
                    self.error_copied = false;
                }

                match &data.route {
                    Route::Notifications => {
                        notifications::show(ui, palette, &mut self.notifications, &data, &mut cmd);
                    }
                    Route::Logs => {
                        logs::show(ui, palette, &mut self.logs, &data, &mut cmd);
                    }
                    Route::Activity => {
                        activity::show(ui, palette, &mut self.activity, &data, &mut cmd);
                    }
                    Route::Diagnostics => {
                        diagnostics::show(
                            ui,
                            palette,
                            &mut self.diagnostics,
                            &data,
                            snapshot.get("diagnostics"),
                            &mut cmd,
                        );
                    }
                    Route::Unknown(raw) => {
                        render_unknown_route(ui, raw, data.busy, &mut cmd);
                    }
                }
            });

        cmd
    }
}

fn render_route_bar(
    ui: &mut Ui<'_>,
    palette: Palette,
    data: &SnapshotData,
    unread_count: usize,
    abnormal_count: usize,
    cmd: &mut Option<(String, Value)>,
) {
    ui.row()
        .w_fill()
        .gap(6)
        .items_center()
        .flex_wrap()
        .children(|ui| {
            for (route_id, label, icon) in NAV_ROUTES {
                let active = data.route.id() == route_id;
                let text = match route_id {
                    "notifications" if unread_count > 0 => format!("{label} ({unread_count})"),
                    "diagnostics" if abnormal_count > 0 => format!("{label} ({abnormal_count})"),
                    _ => label.to_owned(),
                };
                if ui
                    .button(text)
                    .icon(icon)
                    .small()
                    .when(active, |b| b.primary())
                    .when(!active, |b| b.ghost())
                    .aria_description(format!("切换到{label}页面"))
                    .clicked()
                {
                    emit_navigate(cmd, route_id);
                }
            }

            ui.spacer();

            if data.busy {
                ui.row().gap(6).items_center().children(|ui| {
                    ui.spinner().size(14);
                    ui.text("正在同步…")
                        .text_sm()
                        .text_color(palette.theme.muted_foreground);
                });
            }
        });
}

fn render_error_banner(
    ui: &mut Ui<'_>,
    error: &str,
    busy: bool,
    copied: &mut bool,
    cmd: &mut Option<(String, Value)>,
) {
    ui.row()
        .w_fill()
        .gap(8)
        .items_start()
        .children(|ui| {
            ui.column().w_fill().children(|ui| {
                ui.alert(error).title("数据同步异常").danger();
            });
            ui.row().gap(6).items_center().pt(6).children(|ui| {
                if ui
                    .button(if *copied { "已复制" } else { "复制错误" })
                    .icon(if *copied {
                        IconName::ClipboardCheck
                    } else {
                        IconName::Copy
                    })
                    .outline()
                    .small()
                    .clicked()
                {
                    ui.copy_text(error);
                    *copied = true;
                }
                if ui
                    .button("重试")
                    .icon(IconName::Refresh)
                    .danger()
                    .small()
                    .loading(busy)
                    .clicked()
                {
                    emit_refresh(cmd);
                }
            });
        });
}

fn render_unknown_route(
    ui: &mut Ui<'_>,
    raw_route: &str,
    busy: bool,
    cmd: &mut Option<(String, Value)>,
) {
    let title = if raw_route.is_empty() {
        "未指定页面路由"
    } else {
        "未知页面路由"
    };
    let description = if raw_route.is_empty() {
        "请选择通知、日志、活动或诊断页面。"
    } else {
        "当前路由不受支持，可切换到以下内置视图。"
    };
    ui.empty(title)
        .icon(IconName::Info)
        .description(description)
        .children(|ui| {
            for (route_id, label, icon) in NAV_ROUTES {
                if ui.button(label).icon(icon).outline().small().clicked() {
                    emit_navigate(cmd, route_id);
                }
            }
            if ui
                .button("刷新")
                .icon(IconName::Refresh)
                .primary()
                .small()
                .loading(busy)
                .clicked()
            {
                emit_refresh(cmd);
            }
            if !raw_route.is_empty() {
                ui.badge(raw_route).tone(Tone::Neutral);
            }
        });
}
